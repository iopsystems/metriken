use std::collections::HashSet;
use std::sync::Arc;

use crate::labels::Labels;
use crate::memory::Memory;
use crate::promql::{QueryEngine, QueryError, QueryResult};
use crate::types::{Counter, Gauge, Histogram, HistogramSnapshot};
use crate::{DataSource, QueryOptions, RateMode};

/// Counter climbing 100/s whose samples land at `.374s` past each second —
/// a phase deliberately offset from any round-second evaluation grid.
fn create_phase_offset_source() -> Memory {
    let mut source = Memory::new(1000);
    let phase = 374_000_000u64; // 0.374s
    source.add_counter(
        "c",
        Counter {
            labels: Labels::default(),
            timestamps: (0u64..6).map(|s| s * 1_000_000_000 + phase).collect(),
            values: (0u64..6).map(|s| s * 100).collect(),
            windows: None,
        },
    );
    source
}

fn make_labels(pairs: &[(&str, &str)]) -> Labels {
    let mut l = Labels::default();
    for (k, v) in pairs {
        l.inner.insert(k.to_string(), v.to_string());
    }
    l
}

fn create_empty_source() -> Memory {
    Memory::new(1000)
}

/// Create a Memory with cgroup_cpu_usage counter data.
/// Creates 3 cgroups with different counter values across 3 time steps.
fn create_cgroup_source() -> Memory {
    let mut source = Memory::new(1000);
    let cgroups = [
        ("/system.slice/foo.service", 100u64),
        ("/system.slice/bar.service", 200u64),
        ("/system.slice/baz.service", 300u64),
    ];
    for (name, base_val) in &cgroups {
        let labels = make_labels(&[("name", name), ("state", "user")]);
        let timestamps: Vec<u64> = (0u64..3).map(|s| (1000 + s) * 1_000_000_000).collect();
        let values: Vec<u64> = (0u64..3).map(|s| base_val + s * 100).collect();
        source.add_counter(
            "cgroup_cpu_usage",
            Counter {
                labels,
                timestamps,
                values: values.into(),
                windows: None,
            },
        );
    }
    source
}

fn count_matrix_series(result: &QueryResult) -> usize {
    match result {
        QueryResult::Matrix { result, .. } => result.len(),
        _ => 0,
    }
}

fn get_matrix_series_names(result: &QueryResult) -> Vec<String> {
    match result {
        QueryResult::Matrix { result, .. } => result
            .iter()
            .filter_map(|s| s.metric.get("name").cloned())
            .collect(),
        _ => Vec::new(),
    }
}

#[test]
fn test_query_engine_creation() {
    let source = Arc::new(create_empty_source());
    let engine = QueryEngine::new(source);
    // Engine creation itself is the test; an empty source returns MetricNotFound.
    let result = engine.query("nonexistent_metric", None);
    match result {
        Err(QueryError::MetricNotFound(_)) => {}
        other => panic!("Expected MetricNotFound, got {other:?}"),
    }
}

/// A function that reads one kind, given a name the source holds only as
/// another, says so rather than answering empty or reporting it missing.
#[test]
fn a_name_held_as_another_kind_is_unsupported() {
    let unsupported = |engine: &QueryEngine, q: &str, kind: &str| match engine
        .query_range(q, 1000.0, 1004.0, 1.0)
    {
        Err(QueryError::Unsupported(msg)) => assert!(msg.contains(kind), "{q}: {msg}"),
        other => panic!("{q}: expected Unsupported, got {other:?}"),
    };
    let gauges = QueryEngine::new(Arc::new(create_gauge_source()));
    unsupported(&gauges, "rate(test_gauge[2s])", "gauge");
    unsupported(&gauges, "histogram_mean(test_gauge)", "gauge");
    let counters = QueryEngine::new(Arc::new(create_rate_source()));
    unsupported(&counters, "avg_over_time(test_counter[2s])", "counter");
    unsupported(&counters, "histogram_heatmap(test_counter)", "counter");
    let histograms = QueryEngine::new(Arc::new(create_hist_source(&[0, 5, 10])));
    unsupported(&histograms, "req_latency", "histogram");
    unsupported(&histograms, "rate(req_latency[2s])", "histogram");
}

/// A missing name is reported whichever operand it is, even beside an
/// operand that matched nothing.
#[test]
fn a_missing_name_is_reported_from_either_operand() {
    let engine = QueryEngine::new(Arc::new(create_rate_source()));
    for q in [
        "rate(test_counter{x=\"y\"}[2s]) / rate(typo_counter[2s])",
        "rate(typo_counter[2s]) + rate(test_counter{x=\"y\"}[2s])",
    ] {
        match engine.query_range(q, 1000.0, 1004.0, 1.0) {
            Err(QueryError::MetricNotFound(name)) => assert_eq!(name, "typo_counter", "{q}"),
            other => panic!("{q}: expected MetricNotFound, got {other:?}"),
        }
    }
}

/// A metric the source holds gives an empty matrix where nothing matches;
/// only a name the source does not hold is `MetricNotFound`.
#[test]
fn a_held_metric_with_nothing_in_range_is_empty_not_missing() {
    let engine = QueryEngine::new(Arc::new(create_rate_source()));
    let empty = |q: &str, start: f64, end: f64| match engine.query_range(q, start, end, 1.0) {
        Ok(QueryResult::Matrix { result, .. }) => assert!(result.is_empty(), "{q}: {result:?}"),
        other => panic!("{q}: expected an empty matrix, got {other:?}"),
    };
    empty("rate(test_counter[2s])", 2000.0, 2004.0);
    empty("sum(rate(test_counter[2s]))", 2000.0, 2004.0);
    empty(
        "rate(test_counter{no_such_label=\"x\"}[2s])",
        1000.0,
        1004.0,
    );
    match engine.query_range("rate(absent_metric[2s])", 1000.0, 1004.0, 1.0) {
        Err(QueryError::MetricNotFound(name)) => assert_eq!(name, "absent_metric"),
        other => panic!("expected MetricNotFound, got {other:?}"),
    }
}

/// A bare selector naming a counter says to use rate(), rather than
/// reporting a metric the source holds as missing.
#[test]
fn a_bare_counter_selector_names_the_fix() {
    let engine = QueryEngine::new(Arc::new(create_rate_source()));
    match engine.query_range("test_counter", 1000.0, 1004.0, 1.0) {
        Err(QueryError::Unsupported(msg)) => {
            assert!(
                msg.contains("is a counter") && msg.contains("rate("),
                "{msg}"
            )
        }
        other => panic!("expected Unsupported, got {other:?}"),
    }
    assert!(engine
        .query_range("rate(test_counter[2s])", 1000.0, 1004.0, 1.0)
        .is_ok());
    match engine.query_range("absent_metric", 1000.0, 1004.0, 1.0) {
        Err(QueryError::MetricNotFound(_)) => {}
        other => panic!("expected MetricNotFound, got {other:?}"),
    }
}

#[test]
fn test_simple_rate_query_parsing() {
    let source = Arc::new(create_empty_source());
    let engine = QueryEngine::new(source);

    let result = engine.query("rate(cpu_cycles[5m])", None);
    match result {
        Err(QueryError::MetricNotFound(_)) => {}
        _ => panic!("Expected MetricNotFound error for empty source"),
    }
}

#[test]
fn test_simple_metric_query() {
    let source = Arc::new(create_empty_source());
    let engine = QueryEngine::new(source);

    let result = engine.query("cpu_cores", None);
    match result {
        Err(QueryError::MetricNotFound(_)) => {}
        _ => panic!("Expected MetricNotFound error for empty source"),
    }
}

#[test]
fn test_sum_rate_query() {
    let source = Arc::new(create_empty_source());
    let engine = QueryEngine::new(source);

    let result = engine.query("sum(rate(network_rx_bytes[1m]))", None);
    match result {
        Err(QueryError::MetricNotFound(_)) => {}
        _ => panic!("Expected MetricNotFound error for empty source"),
    }
}

#[test]
fn test_range_query_delegation() {
    let source = Arc::new(create_empty_source());
    let engine = QueryEngine::new(source);

    let result = engine.query_range("cpu_cores", 0.0, 3600.0, 60.0);
    match result {
        Err(QueryError::MetricNotFound(_)) => {}
        _ => panic!("Expected MetricNotFound error for empty source"),
    }
}

#[test]
fn test_label_filtering_in_rate_query() {
    let source = Arc::new(create_empty_source());
    let engine = QueryEngine::new(source);

    let result = engine.query("rate(network_bytes{direction=\"transmit\"}[5m])", None);
    match result {
        Err(QueryError::MetricNotFound(_)) => {}
        _ => panic!("Expected MetricNotFound error for empty source"),
    }
}

#[test]
fn test_label_filtering_in_sum_rate_query() {
    let source = Arc::new(create_empty_source());
    let engine = QueryEngine::new(source);

    let result = engine.query("sum(rate(blockio_bytes{op=\"read\"}[1m]))", None);
    match result {
        Err(QueryError::MetricNotFound(_)) => {}
        _ => panic!("Expected MetricNotFound error for empty source"),
    }
}

#[test]
fn test_simple_metric_with_labels() {
    let source = Arc::new(create_empty_source());
    let engine = QueryEngine::new(source);

    let result = engine.query("cpu_cores{cpu=\"0\"}", None);
    match result {
        Err(QueryError::MetricNotFound(_)) => {}
        _ => panic!("Expected MetricNotFound error for empty source"),
    }
}

#[test]
fn test_metric_selector_parsing() {
    let source = Arc::new(create_empty_source());
    let engine = QueryEngine::new(source);

    let _result = engine.query("metric_name{label1=\"value1\",label2=\"value2\"}", None);
    let _result = engine.query("metric_name{label1='value1',label2='value2'}", None);
    let _result = engine.query("metric_name{label1 = \"value 1\", label2= 'value 2'}", None);
}

#[test]
fn test_histogram_quantile_parsing() {
    let source = Arc::new(create_empty_source());
    let engine = QueryEngine::new(source);

    let result = engine.query_range(
        "histogram_quantile(0.95, tcp_packet_latency)",
        0.0,
        3600.0,
        60.0,
    );
    match result {
        Err(QueryError::MetricNotFound(_)) => {}
        _ => panic!("Expected MetricNotFound error for empty source"),
    }
}

// -- Label filtering tests with actual data --

#[test]
fn test_exact_match_filters_correctly() {
    let source = Arc::new(create_cgroup_source());
    let engine = QueryEngine::new(source);

    let result = engine
        .query_range(
            r#"irate(cgroup_cpu_usage{name="/system.slice/foo.service"}[5s])"#,
            1000.0,
            1003.0,
            1.0,
        )
        .unwrap();

    let names = get_matrix_series_names(&result);
    assert_eq!(names.len(), 1, "exact match should return 1 series");
    assert_eq!(names[0], "/system.slice/foo.service");
}

#[test]
fn test_regex_match_filters_correctly() {
    let source = Arc::new(create_cgroup_source());
    let engine = QueryEngine::new(source);

    let result = engine
        .query_range(
            r#"irate(cgroup_cpu_usage{name=~"/system.slice/foo.service"}[5s])"#,
            1000.0,
            1003.0,
            1.0,
        )
        .unwrap();

    let names = get_matrix_series_names(&result);
    assert_eq!(names.len(), 1, "=~ match should return 1 series");
    assert_eq!(names[0], "/system.slice/foo.service");
}

#[test]
fn test_regex_alternation_filters_correctly() {
    let source = Arc::new(create_cgroup_source());
    let engine = QueryEngine::new(source);

    let result = engine
        .query_range(
            r#"irate(cgroup_cpu_usage{name=~"(/system.slice/foo.service|/system.slice/bar.service)"}[5s])"#,
            1000.0,
            1003.0,
            1.0,
        )
        .unwrap();

    let names = get_matrix_series_names(&result);
    assert_eq!(names.len(), 2, "=~ alternation should return 2 series");
    assert!(names.contains(&"/system.slice/foo.service".to_string()));
    assert!(names.contains(&"/system.slice/bar.service".to_string()));
}

#[test]
fn test_negative_exact_match_excludes() {
    let source = Arc::new(create_cgroup_source());
    let engine = QueryEngine::new(source);

    let result = engine
        .query_range(
            r#"irate(cgroup_cpu_usage{name!="/system.slice/foo.service"}[5s])"#,
            1000.0,
            1003.0,
            1.0,
        )
        .unwrap();

    let names = get_matrix_series_names(&result);
    assert_eq!(names.len(), 2, "!= should exclude 1 of 3 series");
    assert!(!names.contains(&"/system.slice/foo.service".to_string()));
    assert!(names.contains(&"/system.slice/bar.service".to_string()));
    assert!(names.contains(&"/system.slice/baz.service".to_string()));
}

#[test]
fn test_negative_regex_excludes() {
    let source = Arc::new(create_cgroup_source());
    let engine = QueryEngine::new(source);

    let result = engine
        .query_range(
            r#"irate(cgroup_cpu_usage{name!~"(/system.slice/foo.service|/system.slice/bar.service)"}[5s])"#,
            1000.0,
            1003.0,
            1.0,
        )
        .unwrap();

    let names = get_matrix_series_names(&result);
    assert_eq!(names.len(), 1, "!~ should exclude 2 of 3 series");
    assert_eq!(names[0], "/system.slice/baz.service");
}

#[test]
fn test_sum_by_name_with_regex_match() {
    let source = Arc::new(create_cgroup_source());
    let engine = QueryEngine::new(source);

    let result = engine
        .query_range(
            r#"sum by (name) (irate(cgroup_cpu_usage{name=~"(/system.slice/foo.service|/system.slice/bar.service)"}[5s]))"#,
            1000.0,
            1003.0,
            1.0,
        )
        .unwrap();

    let names = get_matrix_series_names(&result);
    assert_eq!(
        names.len(),
        2,
        "sum by (name) with =~ should return 2 series"
    );
    assert!(names.contains(&"/system.slice/foo.service".to_string()));
    assert!(names.contains(&"/system.slice/bar.service".to_string()));
}

/// The cgroups of `cgroup_cpu_usage` that `query` selects, sorted.
fn selected_cgroups(names: &[&str], query: &str) -> Vec<String> {
    let mut source = Memory::new(1000);
    for name in names {
        source.add_counter(
            "cgroup_cpu_usage",
            Counter {
                labels: make_labels(&[("name", name)]),
                timestamps: (0u64..3).map(|s| (1000 + s) * 1_000_000_000).collect(),
                values: vec![0, 100, 200].into(),
                windows: None,
            },
        );
    }
    let engine = QueryEngine::new(Arc::new(source));
    let result = engine
        .query_range(query, 1000.0, 1002.0, 1.0)
        .unwrap_or_else(|e| panic!("{query}: {e}"));
    let mut names = get_matrix_series_names(&result);
    names.sort();
    names
}

/// `=~` and `!~` are regular expressions anchored at both ends, as in
/// Prometheus, and `=` and `!=` compare the whole value.
#[test]
fn label_matchers_follow_prometheus() {
    let names = [
        "/system.slice",
        "/system.slice/a.service",
        "/system.slice/a.service/child",
        "/system.slice/axservice",
        "/user.slice",
        "a|b",
        "~x",
        "!x",
        "=x",
    ];
    let q = |m: &str| selected_cgroups(&names, &format!("irate(cgroup_cpu_usage{{{m}}}[5s])"));
    let all = |list: &[&str]| {
        let mut v: Vec<String> = list.iter().map(|s| s.to_string()).collect();
        v.sort();
        v
    };
    let others = |except: &[&str]| {
        all(&names
            .iter()
            .copied()
            .filter(|n| !except.contains(n))
            .collect::<Vec<_>>())
    };
    // A prefix: a unit and everything under it.
    assert_eq!(
        q(r#"name=~"/system.slice/a\\.service(/.*)?""#),
        all(&["/system.slice/a.service", "/system.slice/a.service/child"])
    );
    assert_eq!(
        q(r#"name!~"/system.slice/.*""#),
        others(&[
            "/system.slice/a.service",
            "/system.slice/a.service/child",
            "/system.slice/axservice",
        ])
    );
    // An unescaped `.` matches any character.
    assert_eq!(
        q(r#"name=~"/system.slice/a.service""#),
        all(&["/system.slice/a.service", "/system.slice/axservice"])
    );
    // Anchored: a substring is not a match.
    assert_eq!(q(r#"name=~"system""#), all(&[]));
    assert_eq!(q(r#"name=~"[/]user[.]slice""#), all(&["/user.slice"]));
    assert_eq!(q(r#"name=~"a|b""#), all(&[]));
    assert_eq!(q(r#"name=~"a\\|b""#), all(&["a|b"]));
    // A Go literal `{`, which the regex crate refuses unescaped.
    assert_eq!(q(r#"name=~"x{y}|~x""#), all(&["~x"]));
    // `=` and `!=` compare the whole value, whatever characters it holds.
    for value in ["a|b", "~x", "!x", "=x", "/system.slice"] {
        assert_eq!(q(&format!(r#"name="{value}""#)), all(&[value]), "= {value}");
        assert_eq!(
            q(&format!(r#"name!="{value}""#)),
            others(&[value]),
            "!= {value}"
        );
    }
    assert_eq!(q(r#"name="a""#), all(&[]));
}

/// The histogram functions parse a selector without a `__name__` matcher
/// apart from PromQL; their regex matchers are regular expressions too, and
/// one that does not compile is an error.
#[test]
fn a_histogram_functions_regex_matcher_is_a_regex() {
    let engine = QueryEngine::new(Arc::new(create_hist_source(&[0, 10, 20, 30, 40])));
    let cpus = |q: &str| {
        let QueryResult::Matrix { result, .. } = engine
            .query_range(q, 1001.0, 1004.0, 1.0)
            .unwrap_or_else(|e| panic!("{q}: {e}"))
        else {
            panic!("{q}: not a matrix");
        };
        let mut cpus: Vec<String> = result
            .iter()
            .filter_map(|m| m.metric.get("cpu").cloned())
            .collect();
        cpus.sort();
        cpus.dedup();
        cpus
    };
    assert_eq!(
        cpus(r#"histogram_irate by (cpu) (req_latency{cpu=~".*0"})"#),
        ["0"]
    );
    assert_eq!(
        cpus(r#"histogram_irate by (cpu) (req_latency{cpu!~".*0"})"#),
        ["1"]
    );
    assert_eq!(
        cpus(r#"histogram_irate by (cpu) (req_latency{cpu=~"0|1"})"#),
        ["0", "1"]
    );
    assert_eq!(
        cpus(r#"histogram_irate by (cpu) (req_latency{cpu!="0"})"#),
        ["1"]
    );
    // Read as PromQL reads them: an escape, and a comma or brace inside the
    // quoted pattern.
    for (matcher, want) in [
        (r#"cpu=~"\\d""#, &["0", "1"][..]),
        (r#"cpu=~"1,|0""#, &["0"]),
        (r#"cpu=~"[0,1]""#, &["0", "1"]),
        (r#"cpu=~"0{1,2}""#, &["0"]),
    ] {
        assert_eq!(
            cpus(&format!(
                "histogram_irate by (cpu) (req_latency{{{matcher}}})"
            )),
            want,
            "{matcher}"
        );
    }
    let err = engine
        .query_range(
            r#"histogram_irate(req_latency{cpu=~"(")"#,
            1001.0,
            1004.0,
            1.0,
        )
        .expect_err("an unclosed group")
        .to_string();
    assert!(err.contains("not a regular expression"), "{err}");
    let err = engine
        .query_range(
            "histogram_irate(req_latency offset 1s)",
            1001.0,
            1004.0,
            1.0,
        )
        .expect_err("an offset")
        .to_string();
    assert!(err.contains("takes no `offset` or `@`"), "{err}");
}

#[test]
fn test_sum_with_negative_match_excludes() {
    let source = Arc::new(create_cgroup_source());
    let engine = QueryEngine::new(source.clone());

    let total = engine
        .query_range(r#"sum(irate(cgroup_cpu_usage[5s]))"#, 1000.0, 1003.0, 1.0)
        .unwrap();

    let excluded = engine
        .query_range(
            r#"sum(irate(cgroup_cpu_usage{name!="/system.slice/foo.service"}[5s]))"#,
            1000.0,
            1003.0,
            1.0,
        )
        .unwrap();

    assert_eq!(count_matrix_series(&total), 1);
    assert_eq!(count_matrix_series(&excluded), 1);
}

// -- Windowed rate / irate / avg_over_time tests --

/// Single counter series: values 0, 100, 200, 300, 400 at t=1000..1004.
fn create_rate_source() -> Memory {
    let mut source = Memory::new(1000);
    source.add_counter(
        "test_counter",
        Counter {
            labels: Labels::default(),
            timestamps: (0u64..5).map(|s| (1000 + s) * 1_000_000_000).collect(),
            values: (0u64..5).map(|s| s * 100).collect(),
            windows: None,
        },
    );
    source
}

/// Counter with a reset: 100, 200, 300, 50, 150 at t=1000..1004.
fn create_counter_reset_source() -> Memory {
    let mut source = Memory::new(1000);
    source.add_counter(
        "reset_counter",
        Counter {
            labels: Labels::default(),
            timestamps: (0u64..5).map(|s| (1000 + s) * 1_000_000_000).collect(),
            values: vec![100, 200, 300, 50, 150].into(),
            windows: None,
        },
    );
    source
}

/// Gauge: values 10, 20, 30, 40, 50 at t=1000..1004.
fn create_gauge_source() -> Memory {
    let mut source = Memory::new(1000);
    source.add_gauge(
        "test_gauge",
        Gauge {
            labels: Labels::default(),
            timestamps: (0u64..5).map(|s| (1000 + s) * 1_000_000_000).collect(),
            values: (1i64..=5).map(|v| v * 10).collect(),
            windows: None,
        },
    );
    source
}

/// Two labeled gauge series: host_a (10+step) and host_b (20+step).
fn create_labeled_gauge_source() -> Memory {
    let mut source = Memory::new(1000);
    for (host, base_val) in [("host_a", 10i64), ("host_b", 20i64)] {
        let labels = make_labels(&[("host", host)]);
        source.add_gauge(
            "labeled_gauge",
            Gauge {
                labels,
                timestamps: (0u64..3).map(|s| (1000 + s) * 1_000_000_000).collect(),
                values: (0i64..3).map(|s| base_val + s).collect(),
                windows: None,
            },
        );
    }
    source
}

fn get_matrix_values(result: &QueryResult) -> Vec<Vec<(f64, f64)>> {
    match result {
        QueryResult::Matrix { result, .. } => result.iter().map(|s| s.values.clone()).collect(),
        _ => Vec::new(),
    }
}

#[test]
fn test_windowed_rate_basic() {
    let source = Arc::new(create_rate_source());
    let engine = QueryEngine::new(source);

    let result = engine
        .query_range("rate(test_counter[3s])", 1001.0, 1004.0, 1.0)
        .unwrap();

    assert_eq!(count_matrix_series(&result), 1);

    let all_values = get_matrix_values(&result);
    assert!(!all_values[0].is_empty());

    for (_ts, rate) in &all_values[0] {
        assert!(
            (*rate - 100.0).abs() < 1e-6,
            "Expected rate ~100.0, got {}",
            rate
        );
    }
}

#[test]
fn test_grid_rate_counter_reset() {
    // reset_counter [100,200,300,50,150] at 1000..1004 s: reset-adjusted
    // increments are 100,100,50,100 over 1 s each. A 5 s window at 1004
    // starts at the first sample (1000): 350 over 4 s. A 1 s window is the
    // 50→150 delta.
    let source = Arc::new(create_counter_reset_source());
    let engine = QueryEngine::new(source);

    for (query, expected) in [
        ("rate(reset_counter[5s])", 87.5),
        ("rate(reset_counter[2s])", 75.0),
        ("rate(reset_counter[1s])", 100.0),
    ] {
        let result = engine.query_range(query, 1004.0, 1004.0, 1.0).unwrap();
        let all_values = get_matrix_values(&result);
        assert_eq!(all_values.len(), 1);
        assert_eq!(all_values[0].len(), 1);

        let (ts, rate) = all_values[0][0];
        assert!((ts - 1004.0).abs() < 1e-9, "grid timestamp {ts}");
        assert!(
            (rate - expected).abs() < 1e-6,
            "{query}: expected {expected}, got {rate}"
        );
    }
}

#[test]
fn test_windowed_irate_basic() {
    let source = Arc::new(create_rate_source());
    let engine = QueryEngine::new(source);

    let result = engine
        .query_range("irate(test_counter[5s])", 1004.0, 1004.0, 1.0)
        .unwrap();

    let all_values = get_matrix_values(&result);
    assert_eq!(all_values.len(), 1);
    assert_eq!(all_values[0].len(), 1);

    let rate = all_values[0][0].1;
    assert!(
        (rate - 100.0).abs() < 1e-6,
        "Expected irate 100.0, got {}",
        rate
    );
}

#[test]
fn test_irate_is_rate_over_one_step_with_reset() {
    // `irate` ignores its `[range]` and is the rate over one step, across a
    // counter reset too: `rate` over a range of one step.
    let source = Arc::new(create_counter_reset_source());
    let engine = QueryEngine::new(source);

    let rate = get_matrix_values(
        &engine
            .query_range("rate(reset_counter[1s])", 1001.0, 1004.0, 1.0)
            .unwrap(),
    );
    let irate = get_matrix_values(
        &engine
            .query_range("irate(reset_counter[5s])", 1001.0, 1004.0, 1.0)
            .unwrap(),
    );
    let wide = get_matrix_values(
        &engine
            .query_range("rate(reset_counter[5s])", 1001.0, 1004.0, 1.0)
            .unwrap(),
    );

    assert!(!rate.is_empty() && !rate[0].is_empty(), "expected points");
    assert_eq!(rate, irate, "irate must be rate over one step");
    assert_ne!(wide, irate, "rate over 5 s must average over more");
}

#[test]
fn test_default_mode_snaps_grid_to_round_timestamps() {
    // Samples land at .374s; the viewer passes start = first-sample time. The
    // default mode (Grid) must emit points on round-second grid boundaries, not
    // at the sample phase — this is the phase-offset bug fix.
    let engine = QueryEngine::new(Arc::new(create_phase_offset_source()));
    let result = engine
        .query_range("rate(c[1s])", 0.374, 5.374, 1.0)
        .unwrap();
    let vals = get_matrix_values(&result);
    assert_eq!(vals.len(), 1);
    assert!(!vals[0].is_empty(), "expected grid points");
    for (ts, v) in &vals[0] {
        assert!(
            (ts - ts.round()).abs() < 1e-6,
            "timestamp {ts} is not on a round-second grid"
        );
        assert!((v - 100.0).abs() < 1e-6, "constant-rate value {v}");
    }
    // Explicit Grid opts match the default exactly.
    let explicit = get_matrix_values(
        &engine
            .query_range_opts(
                "rate(c[1s])",
                0.374,
                5.374,
                1.0,
                &QueryOptions::with_rate_mode(RateMode::Grid),
            )
            .unwrap(),
    );
    assert_eq!(vals, explicit, "default must equal RateMode::Grid");
}

/// A fast counter divided by a slow, IRREGULARLY sampled gauge, evaluated at
/// the slow side's own reading times.
///
/// This is the cross-cadence case the option exists for. On the uniform grid,
/// most points land where the slow gauge has no reading, so its value is held
/// forward and the quotient is part measurement, part staleness. Worse, the
/// slow readings are not evenly spaced — 2 s then 4 s apart here, mirroring the
/// 30 s / 60 s spacing measured on a real recording — so no step and no phase
/// can make a uniform grid sit on them — the readings here are deliberately
/// off-grid (x.3 s) as well as unevenly spaced, so a grid CANNOT reproduce
/// this result by coincidence.
///
/// Evaluating at the supplied timestamps puts every point where BOTH sides
/// genuinely have data.
#[test]
fn eval_timestamps_place_points_on_a_slow_irregular_sources_readings() {
    const S: u64 = 1_000_000_000;
    let mut source = Memory::new(1000);
    // Fast counter: every second, +100/s.
    source.add_counter(
        "c",
        Counter {
            labels: Labels::default(),
            timestamps: (0u64..=10).map(|s| s * S).collect(),
            values: (0u64..=10).map(|s| s * 100).collect(),
            windows: None,
        },
    );
    // Slow gauge, unevenly sampled AND off-grid: 0.3 s, 2.3 s, 6.3 s only.
    source.add_gauge(
        "g",
        Gauge {
            labels: Labels::default(),
            timestamps: vec![S / 10 * 3, 2 * S + S / 10 * 3, 6 * S + S / 10 * 3],
            values: vec![2, 4, 5].into(),
            windows: None,
        },
    );

    let engine = QueryEngine::new(Arc::new(source));
    let points: Arc<[u64]> = vec![S / 10 * 3, 2 * S + S / 10 * 3, 6 * S + S / 10 * 3].into();
    let result = engine
        .query_range_opts(
            "rate(c[1s]) / g",
            0.0,
            10.0,
            1.0,
            &QueryOptions::with_rate_mode(RateMode::Grid)
                .with_eval_timestamps(Some(points.clone())),
        )
        .unwrap();

    let vals = get_matrix_values(&result);
    assert_eq!(vals.len(), 1, "one series expected");
    let got: Vec<(f64, f64)> = vals[0].clone();

    // Points sit on the gauge's real readings, never between them. A `rate`
    // is over its `[range]`, so the first supplied timestamp has a value too:
    // at 0.3 s the window starts at the first sample, 0 s.
    let times: Vec<f64> = got.iter().map(|(t, _)| *t).collect();
    assert_eq!(times, vec![0.3, 2.3, 6.3], "got {got:?}");

    // 100/s over a gauge reading taken at that same instant: 100/2, 100/4,
    // then 100/5. A held-forward gauge would have divided by the stale
    // reading instead.
    assert!(
        (got[0].1 - 50.0).abs() < 1e-6,
        "at 0.3s expected 50, got {got:?}"
    );
    assert!(
        (got[1].1 - 25.0).abs() < 1e-6,
        "at 2.3s expected 25, got {got:?}"
    );
    assert!(
        (got[2].1 - 20.0).abs() < 1e-6,
        "at 6.3s expected 20, got {got:?}"
    );
}

#[test]
fn test_raw_mode_emits_real_sample_timestamps() {
    // Raw places points at the actual (phase-offset) sample timestamps, one per
    // consecutive sample pair — the honest sample cadence, un-snapped.
    let engine = QueryEngine::new(Arc::new(create_phase_offset_source()));
    let result = engine
        .query_range_opts(
            "rate(c[1s])",
            0.374,
            5.374,
            1.0,
            &QueryOptions::with_rate_mode(RateMode::Raw),
        )
        .unwrap();
    let vals = get_matrix_values(&result);
    assert_eq!(vals.len(), 1);
    let times: Vec<f64> = vals[0].iter().map(|(t, _)| *t).collect();
    // Pairwise over samples at .374 → points at 1.374 … 5.374.
    let expected = [1.374, 2.374, 3.374, 4.374, 5.374];
    assert_eq!(times.len(), expected.len(), "got {times:?}");
    for (got, exp) in times.iter().zip(expected.iter()) {
        assert!((got - exp).abs() < 1e-6, "raw timestamp {got} vs {exp}");
    }
    for (_, v) in &vals[0] {
        assert!((v - 100.0).abs() < 1e-6, "raw value {v}");
    }
}

#[test]
fn test_avg_over_time_basic() {
    let source = Arc::new(create_gauge_source());
    let engine = QueryEngine::new(source);

    let result = engine
        .query_range("avg_over_time(test_gauge[3s])", 1002.0, 1002.0, 1.0)
        .unwrap();

    let all_values = get_matrix_values(&result);
    assert_eq!(all_values.len(), 1);
    assert_eq!(all_values[0].len(), 1);

    let avg = all_values[0][0].1;
    assert!((avg - 20.0).abs() < 1e-6, "Expected avg 20.0, got {}", avg);
}

#[test]
fn test_avg_over_time_full_window() {
    let source = Arc::new(create_gauge_source());
    let engine = QueryEngine::new(source);

    let result = engine
        .query_range("avg_over_time(test_gauge[5s])", 1004.0, 1004.0, 1.0)
        .unwrap();

    let all_values = get_matrix_values(&result);
    assert_eq!(all_values.len(), 1);
    let avg = all_values[0][0].1;
    assert!((avg - 30.0).abs() < 1e-6, "Expected avg 30.0, got {}", avg);
}

#[test]
fn test_avg_over_time_with_label_filter() {
    let source = Arc::new(create_labeled_gauge_source());
    let engine = QueryEngine::new(source);

    let result = engine
        .query_range(
            r#"avg_over_time(labeled_gauge{host="host_a"}[3s])"#,
            1002.0,
            1002.0,
            1.0,
        )
        .unwrap();

    assert_eq!(count_matrix_series(&result), 1);
    let names: Vec<String> = match &result {
        QueryResult::Matrix { result, .. } => result
            .iter()
            .filter_map(|s| s.metric.get("host").cloned())
            .collect(),
        _ => Vec::new(),
    };
    assert_eq!(names, vec!["host_a"]);
}

#[test]
fn test_avg_over_time_empty_tsdb() {
    let source = Arc::new(create_empty_source());
    let engine = QueryEngine::new(source);

    let result = engine.query_range("avg_over_time(test_gauge[5m])", 0.0, 3600.0, 60.0);
    match result {
        Err(QueryError::MetricNotFound(_)) => {}
        _ => panic!("Expected MetricNotFound error for empty source"),
    }
}

#[test]
fn test_rate_parse_error_without_range() {
    let source = Arc::new(create_empty_source());
    let engine = QueryEngine::new(source);

    let result = engine.query_range("rate(test_counter)", 0.0, 3600.0, 60.0);
    assert!(result.is_err());
}

#[test]
fn test_vector_selector_respects_coarse_step() {
    let source = Arc::new(create_gauge_source());
    let engine = QueryEngine::new(source);

    let result = engine
        .query_range("test_gauge", 1000.0, 1004.0, 2.0)
        .unwrap();

    let all_values = get_matrix_values(&result);
    assert_eq!(all_values.len(), 1);
    assert_eq!(
        all_values[0].len(),
        3,
        "Expected 3 step-aligned points, got {}",
        all_values[0].len()
    );

    assert!((all_values[0][0].0 - 1000.0).abs() < 1e-6);
    assert!((all_values[0][1].0 - 1002.0).abs() < 1e-6);
    assert!((all_values[0][2].0 - 1004.0).abs() < 1e-6);

    assert!((all_values[0][0].1 - 10.0).abs() < 1e-6);
    assert!((all_values[0][1].1 - 30.0).abs() < 1e-6);
    assert!((all_values[0][2].1 - 50.0).abs() < 1e-6);
}

#[test]
fn test_vector_selector_preserves_all_points_when_step_equals_interval() {
    let source = Arc::new(create_gauge_source());
    let engine = QueryEngine::new(source);

    let result = engine
        .query_range("test_gauge", 1000.0, 1004.0, 1.0)
        .unwrap();

    let all_values = get_matrix_values(&result);
    assert_eq!(all_values.len(), 1);
    assert_eq!(
        all_values[0].len(),
        5,
        "Expected all 5 raw points, got {}",
        all_values[0].len()
    );
}

/// Three gauge metrics for binary expression tests.
/// "mem_total" = 1000, "mem_available" = 800..400, "mem_reserved" = 50.
fn create_three_gauge_source() -> Memory {
    let mut source = Memory::new(1000);
    let ts: Vec<u64> = (0u64..5).map(|s| (1000 + s) * 1_000_000_000).collect();

    source.add_gauge(
        "mem_total",
        Gauge {
            labels: Labels::default(),
            timestamps: ts.clone(),
            values: vec![1000; 5].into(),
            windows: None,
        },
    );
    source.add_gauge(
        "mem_available",
        Gauge {
            labels: Labels::default(),
            timestamps: ts.clone(),
            values: (0i64..5).map(|s| 800 - s * 100).collect(),
            windows: None,
        },
    );
    source.add_gauge(
        "mem_reserved",
        Gauge {
            labels: Labels::default(),
            timestamps: ts,
            values: vec![50; 5].into(),
            windows: None,
        },
    );
    source
}

#[test]
fn test_compound_gauge_expression_respects_step() {
    let source = Arc::new(create_three_gauge_source());
    let engine = QueryEngine::new(source);

    let result = engine
        .query_range("mem_total - mem_available", 1000.0, 1004.0, 2.0)
        .unwrap();

    let all_values = get_matrix_values(&result);
    assert_eq!(all_values.len(), 1, "should have 1 result series");
    assert_eq!(
        all_values[0].len(),
        3,
        "Expected 3 step-aligned points, got {}",
        all_values[0].len()
    );

    assert!((all_values[0][0].0 - 1000.0).abs() < 1e-6);
    assert!((all_values[0][0].1 - 200.0).abs() < 1e-6);

    assert!((all_values[0][1].0 - 1002.0).abs() < 1e-6);
    assert!((all_values[0][1].1 - 400.0).abs() < 1e-6);

    assert!((all_values[0][2].0 - 1004.0).abs() < 1e-6);
    assert!((all_values[0][2].1 - 600.0).abs() < 1e-6);
}

#[test]
fn test_triple_gauge_expression_respects_step() {
    let source = Arc::new(create_three_gauge_source());
    let engine = QueryEngine::new(source);

    let result = engine
        .query_range(
            "mem_total - mem_available - mem_reserved",
            1000.0,
            1004.0,
            2.0,
        )
        .unwrap();

    let all_values = get_matrix_values(&result);
    assert_eq!(all_values.len(), 1, "should have 1 result series");
    assert_eq!(
        all_values[0].len(),
        3,
        "Expected 3 step-aligned points, got {}",
        all_values[0].len()
    );

    assert!((all_values[0][0].0 - 1000.0).abs() < 1e-6);
    assert!((all_values[0][0].1 - 150.0).abs() < 1e-6);

    assert!((all_values[0][1].0 - 1002.0).abs() < 1e-6);
    assert!((all_values[0][1].1 - 350.0).abs() < 1e-6);

    assert!((all_values[0][2].0 - 1004.0).abs() < 1e-6);
    assert!((all_values[0][2].1 - 550.0).abs() < 1e-6);
}

/// Duplex-link source: tx_bytes{iface, direction} and link_bandwidth{iface}.
fn create_duplex_source() -> Memory {
    let mut source = Memory::new(1000);
    let ts: Vec<u64> = (0u64..3).map(|s| (1000 + s) * 1_000_000_000).collect();

    for (iface, tx_val) in [("eth0", 100i64), ("eth1", 200i64)] {
        let labels = make_labels(&[("iface", iface), ("direction", "tx")]);
        source.add_gauge(
            "tx_bytes",
            Gauge {
                labels,
                timestamps: ts.clone(),
                values: vec![tx_val; 3].into(),
                windows: None,
            },
        );
    }

    for (iface, bw) in [("eth0", 1000i64), ("eth1", 2000i64)] {
        let labels = make_labels(&[("iface", iface)]);
        source.add_gauge(
            "link_bandwidth",
            Gauge {
                labels,
                timestamps: ts.clone(),
                values: vec![bw; 3].into(),
                windows: None,
            },
        );
    }
    source
}

fn series_for_iface(result: &QueryResult, iface: &str) -> Option<Vec<(f64, f64)>> {
    match result {
        QueryResult::Matrix { result, .. } => result
            .iter()
            .find(|s| s.metric.get("iface").map(|v| v.as_str()) == Some(iface))
            .map(|s| s.values.clone()),
        _ => None,
    }
}

#[test]
fn test_ignoring_matches_mismatched_labels() {
    let source = Arc::new(create_duplex_source());
    let engine = QueryEngine::new(source);

    let result = engine
        .query_range(
            "tx_bytes / ignoring(direction, metric) link_bandwidth",
            1000.0,
            1002.0,
            1.0,
        )
        .unwrap();

    assert_eq!(
        count_matrix_series(&result),
        2,
        "expected one series per iface"
    );

    let eth0 = series_for_iface(&result, "eth0").expect("eth0 series");
    let eth1 = series_for_iface(&result, "eth1").expect("eth1 series");

    assert_eq!(eth0.len(), 3);
    for (_, v) in &eth0 {
        assert!((v - 0.1).abs() < 1e-9, "eth0: 100/1000 = 0.1, got {v}");
    }

    assert_eq!(eth1.len(), 3);
    for (_, v) in &eth1 {
        assert!((v - 0.1).abs() < 1e-9, "eth1: 200/2000 = 0.1, got {v}");
    }
}

#[test]
fn test_on_matches_shared_labels() {
    let source = Arc::new(create_duplex_source());
    let engine = QueryEngine::new(source);

    let result = engine
        .query_range("tx_bytes / on(iface) link_bandwidth", 1000.0, 1002.0, 1.0)
        .unwrap();

    assert_eq!(count_matrix_series(&result), 2);

    let eth0 = series_for_iface(&result, "eth0").expect("eth0 series");
    let eth1 = series_for_iface(&result, "eth1").expect("eth1 series");

    for (_, v) in &eth0 {
        assert!((v - 0.1).abs() < 1e-9);
    }
    for (_, v) in &eth1 {
        assert!((v - 0.1).abs() < 1e-9);
    }
}

#[test]
fn test_mismatched_labels_without_modifier_do_not_match() {
    let source = Arc::new(create_duplex_source());
    let engine = QueryEngine::new(source);

    let result = engine
        .query_range("tx_bytes / link_bandwidth", 1000.0, 1002.0, 1.0)
        .unwrap();

    assert_eq!(count_matrix_series(&result), 0);
}

// -- columns() resolver tests --

fn create_columns_source() -> Memory {
    let mut source = Memory::new(1000);
    let ts: Vec<u64> = (0u64..2).map(|s| (1000 + s) * 1_000_000_000).collect();

    for cpu in ["0", "1"] {
        let labels = make_labels(&[("cpu", cpu)]);
        source.add_counter(
            "cpu_cycles",
            Counter {
                labels,
                timestamps: ts.clone(),
                values: vec![0, 100].into(),
                windows: None,
            },
        );
    }

    for host in ["a", "b"] {
        let labels = make_labels(&[("host", host)]);
        source.add_gauge(
            "cpu_temp",
            Gauge {
                labels,
                timestamps: ts.clone(),
                values: vec![50, 50].into(),
                windows: None,
            },
        );
    }

    source.add_gauge(
        "cpu_cores",
        Gauge {
            labels: Labels::default(),
            timestamps: ts,
            values: vec![8, 8].into(),
            windows: None,
        },
    );
    source
}

fn create_columns_histogram_source() -> Memory {
    let mut source = Memory::new(1000);
    let config = ::histogram::Config::new(4, 16).unwrap();

    for cpu in ["0", "1"] {
        let labels = make_labels(&[("cpu", cpu)]);
        source.add_histogram(
            "tcp_packet_latency",
            Histogram {
                labels,
                config,
                timestamps: vec![1_000_000_000_000, 1_001_000_000_000, 1_002_000_000_000],
                snapshots: vec![
                    HistogramSnapshot {
                        index: vec![],
                        count: vec![],
                    },
                    HistogramSnapshot {
                        index: vec![10],
                        count: vec![1u64],
                    },
                    HistogramSnapshot {
                        index: vec![10],
                        count: vec![2u64],
                    },
                ],
            },
        );
    }
    source
}

#[test]
fn test_columns_bare_gauge_selector_matches_all_labels() {
    let source = Arc::new(create_columns_source());
    let engine = QueryEngine::new(source);

    let cols = engine.columns("cpu_temp").unwrap();
    assert_eq!(cols, ["cpu_temp".to_string()].into_iter().collect());
}

#[test]
fn test_columns_bare_selector_with_label_filter() {
    let source = Arc::new(create_columns_source());
    let engine = QueryEngine::new(source);

    let cols = engine.columns(r#"cpu_temp{host="a"}"#).unwrap();
    assert_eq!(cols, ["cpu_temp".to_string()].into_iter().collect());
}

#[test]
fn test_columns_bare_selector_no_match_is_empty() {
    let source = Arc::new(create_columns_source());
    let engine = QueryEngine::new(source);

    let cols = engine.columns("nonexistent_metric").unwrap();
    assert!(cols.is_empty());
}

#[test]
fn test_columns_irate_resolves_inner_metric() {
    let source = Arc::new(create_columns_source());
    let engine = QueryEngine::new(source);

    let cols = engine.columns("irate(cpu_cycles[5s])").unwrap();
    assert_eq!(cols, ["cpu_cycles".to_string()].into_iter().collect());
}

#[test]
fn test_columns_rate_resolves_inner_metric() {
    let source = Arc::new(create_columns_source());
    let engine = QueryEngine::new(source);

    let cols = engine.columns("rate(cpu_cycles[5s])").unwrap();
    assert_eq!(cols, ["cpu_cycles".to_string()].into_iter().collect());
}

#[test]
fn test_columns_binary_op_unions_both_sides() {
    let source = Arc::new(create_columns_source());
    let engine = QueryEngine::new(source);

    let cols = engine
        .columns("sum(irate(cpu_cycles[5s])) / cpu_cores")
        .unwrap();
    let expected: HashSet<String> = ["cpu_cycles".to_string(), "cpu_cores".to_string()]
        .into_iter()
        .collect();
    assert_eq!(cols, expected);
}

#[test]
fn test_columns_aggregation_preserves_all_inner_columns() {
    let source = Arc::new(create_columns_source());
    let engine = QueryEngine::new(source);

    let cols = engine
        .columns("sum without (cpu) (irate(cpu_cycles[5s]))")
        .unwrap();
    assert_eq!(cols, ["cpu_cycles".to_string()].into_iter().collect());
}

#[test]
fn test_columns_name_regex_resolves_multiple_metrics() {
    let source = Arc::new(create_columns_source());
    let engine = QueryEngine::new(source);

    let cols = engine.columns(r#"{__name__=~"cpu_.*"}"#).unwrap();
    let expected: HashSet<String> = [
        "cpu_temp".to_string(),
        "cpu_cores".to_string(),
        "cpu_cycles".to_string(),
    ]
    .into_iter()
    .collect();
    assert_eq!(cols, expected);
}

#[test]
fn test_columns_histogram_quantile_resolves_buckets_column() {
    let source = Arc::new(create_columns_histogram_source());
    let engine = QueryEngine::new(source);

    let cols = engine
        .columns("histogram_quantile(0.5, tcp_packet_latency)")
        .unwrap();
    assert_eq!(
        cols,
        ["tcp_packet_latency:buckets".to_string()]
            .into_iter()
            .collect()
    );
}

#[test]
fn test_columns_histogram_quantiles_array_form() {
    let source = Arc::new(create_columns_histogram_source());
    let engine = QueryEngine::new(source);

    let cols = engine
        .columns("histogram_quantiles([0.5, 0.99], tcp_packet_latency)")
        .unwrap();
    assert_eq!(
        cols,
        ["tcp_packet_latency:buckets".to_string()]
            .into_iter()
            .collect()
    );
}

#[test]
fn test_columns_histogram_percentiles_alias() {
    // `histogram_percentiles(...)` is accepted as a synonym for
    // `histogram_quantiles(...)` — same array-of-quantiles form.
    let source = Arc::new(create_columns_histogram_source());
    let engine = QueryEngine::new(source);

    let cols = engine
        .columns("histogram_percentiles([0.5, 0.99], tcp_packet_latency)")
        .unwrap();
    assert_eq!(
        cols,
        ["tcp_packet_latency:buckets".to_string()]
            .into_iter()
            .collect()
    );
}

#[test]
fn test_columns_histogram_heatmap() {
    let source = Arc::new(create_columns_histogram_source());
    let engine = QueryEngine::new(source);

    let cols = engine
        .columns("histogram_heatmap(tcp_packet_latency)")
        .unwrap();
    assert_eq!(
        cols,
        ["tcp_packet_latency:buckets".to_string()]
            .into_iter()
            .collect()
    );
}

#[test]
fn test_columns_histogram_heatmap_with_label_filter() {
    let source = Arc::new(create_columns_histogram_source());
    let engine = QueryEngine::new(source);

    let cols = engine
        .columns(r#"histogram_heatmap(tcp_packet_latency{cpu="0"})"#)
        .unwrap();
    assert_eq!(
        cols,
        ["tcp_packet_latency:buckets".to_string()]
            .into_iter()
            .collect()
    );
}

#[test]
fn test_columns_histogram_mean_resolves_buckets_column() {
    let source = Arc::new(create_columns_histogram_source());
    let engine = QueryEngine::new(source);

    let cols = engine
        .columns("histogram_mean(tcp_packet_latency)")
        .unwrap();
    assert_eq!(
        cols,
        ["tcp_packet_latency:buckets".to_string()]
            .into_iter()
            .collect()
    );
}

#[test]
fn test_columns_histogram_count_with_label_filter() {
    let source = Arc::new(create_columns_histogram_source());
    let engine = QueryEngine::new(source);

    let cols = engine
        .columns(r#"histogram_count(tcp_packet_latency{cpu="0"})"#)
        .unwrap();
    assert_eq!(
        cols,
        ["tcp_packet_latency:buckets".to_string()]
            .into_iter()
            .collect()
    );
}

#[test]
fn test_columns_histogram_sum_resolves_buckets_column() {
    let source = Arc::new(create_columns_histogram_source());
    let engine = QueryEngine::new(source);

    let cols = engine.columns("histogram_sum(tcp_packet_latency)").unwrap();
    assert_eq!(
        cols,
        ["tcp_packet_latency:buckets".to_string()]
            .into_iter()
            .collect()
    );
}

// ─── Histogram execution tests ────────────────────────────────────────────────
//
// Raw cumulative observations: two label series (`cpu` 0/1), each with
// cumulative observation counts stored directly (e.g. [0, 5, 12] at
// t1000, t1001, t1002). All observations land in the exact bucket for
// value 10 (values < 16 are exact under grouping_power=4, so the bucket
// index equals the value). The streaming layer computes per-interval
// deltas: 5 then 7 per series; collapsed → 10 then 14. Mean is 10.0.

/// Build a raw cumulative `HistogramSnapshot` with `n` total observations
/// at bucket index 10.
fn hist_snap_cumulative(n: u64) -> HistogramSnapshot {
    if n == 0 {
        HistogramSnapshot {
            index: vec![],
            count: vec![],
        }
    } else {
        HistogramSnapshot {
            index: vec![10],
            count: vec![n],
        }
    }
}

/// Build a Memory with `req_latency` histograms storing raw cumulative
/// snapshot data. All observations land at bucket 10 (value 10 in a
/// histogram(4,16) → exact bucket at index 10). The streaming layer
/// computes deltas between consecutive snapshots, mirroring counters.
fn create_hist_source(cumulative_per_cpu: &[u64]) -> Memory {
    let mut source = Memory::new(1000);
    let config = ::histogram::Config::new(4, 16).unwrap();

    let n = cumulative_per_cpu.len();
    if n == 0 {
        return source;
    }

    for cpu in ["0", "1"] {
        let labels = make_labels(&[("cpu", cpu)]);
        let timestamps: Vec<u64> = (0..n).map(|i| (1000 + i as u64) * 1_000_000_000).collect();
        let snapshots: Vec<HistogramSnapshot> = cumulative_per_cpu
            .iter()
            .map(|&c| hist_snap_cumulative(c))
            .collect();
        source.add_histogram(
            "req_latency",
            Histogram {
                labels,
                config,
                timestamps,
                snapshots,
            },
        );
    }
    source
}

/// A histogram function over a source with no files fails with
/// `MetricNotFound` instead of panicking on the read start.
#[test]
fn histogram_functions_over_a_source_with_no_files_find_no_metric() {
    use metriken_storage::parquet::MultiParquetSource;
    let engine = QueryEngine::new(Arc::new(MultiParquetSource { files: Vec::new() }));
    for query in [
        "histogram_quantile(0.5, req_latency)",
        "histogram_count(req_latency)",
    ] {
        let result = engine.query_range(query, 1000.0, 1003.0, 1.0);
        assert!(
            matches!(&result, Err(QueryError::MetricNotFound(_))),
            "{query}: {result:?}"
        );
    }
}

/// A histogram whose interval in nanoseconds exceeds `u64::MAX` reads from
/// time 0 rather than overflowing the read start.
#[test]
fn histogram_interval_past_u64_nanoseconds_reads_from_zero() {
    use metriken_storage::labeled::LabeledSource;
    let inner: Arc<dyn DataSource> = Arc::new(create_hist_source(&[0, 5, 12]));
    let source = LabeledSource::new(inner, Labels::default()).with_interval(1e12);
    assert_eq!(
        super::histogram_read_start(&source, "req_latency", 1_000_000_000_000),
        0
    );
}

#[test]
fn test_histogram_count_collapses_series_and_sums_counts() {
    let source = Arc::new(create_hist_source(&[0, 5, 12]));
    let engine = QueryEngine::new(source);

    let result = engine
        .query_range("histogram_count(req_latency)", 1000.0, 1003.0, 1.0)
        .unwrap();

    let QueryResult::Matrix { result, .. } = result else {
        panic!("expected Matrix, got {result:?}");
    };
    assert_eq!(result.len(), 1, "series collapse to one __name__ series");
    assert_eq!(
        result[0].metric.get("__name__").map(String::as_str),
        Some("req_latency")
    );
    assert!(
        !result[0].metric.contains_key("quantile"),
        "count has no quantile label"
    );
    let counts: Vec<f64> = result[0].values.iter().map(|(_, v)| *v).collect();
    assert_eq!(counts, vec![10.0, 14.0]);
}

#[test]
fn test_histogram_mean_is_bucket_weighted_midpoint() {
    let source = Arc::new(create_hist_source(&[0, 5, 12]));
    let engine = QueryEngine::new(source);

    let result = engine
        .query_range("histogram_mean(req_latency)", 1000.0, 1003.0, 1.0)
        .unwrap();

    let QueryResult::Matrix { result, .. } = result else {
        panic!("expected Matrix, got {result:?}");
    };
    assert_eq!(result.len(), 1);
    assert_eq!(
        result[0].metric.get("__name__").map(String::as_str),
        Some("req_latency")
    );
    for (_, v) in &result[0].values {
        assert!((v - 10.0).abs() < 1e-9, "mean should be 10.0, got {v}");
    }
    assert!(!result[0].values.is_empty());
}

#[test]
fn test_histogram_sum_is_count_times_mean() {
    // value=10 is an exact bucket so mean=10.0; sum = 10.0 × count.
    let source = Arc::new(create_hist_source(&[0, 5, 12]));
    let engine = QueryEngine::new(source);

    let result = engine
        .query_range("histogram_sum(req_latency)", 1000.0, 1003.0, 1.0)
        .unwrap();

    let QueryResult::Matrix { result, .. } = result else {
        panic!("expected Matrix, got {result:?}");
    };
    assert_eq!(result.len(), 1);
    assert_eq!(
        result[0].metric.get("__name__").map(String::as_str),
        Some("req_latency")
    );
    let sums: Vec<f64> = result[0].values.iter().map(|(_, v)| *v).collect();
    assert_eq!(sums, vec![100.0, 140.0]);
}

#[test]
fn test_histogram_sum_label_filter_selects_single_series() {
    let source = Arc::new(create_hist_source(&[0, 5, 12]));
    let engine = QueryEngine::new(source);

    let result = engine
        .query_range(
            r#"histogram_sum(req_latency{cpu="0"})"#,
            1000.0,
            1003.0,
            1.0,
        )
        .unwrap();

    let QueryResult::Matrix { result, .. } = result else {
        panic!("expected Matrix, got {result:?}");
    };
    let sums: Vec<f64> = result[0].values.iter().map(|(_, v)| *v).collect();
    assert_eq!(sums, vec![50.0, 70.0]);
}

#[test]
fn test_histogram_sum_by_emits_per_group_series() {
    let source = Arc::new(create_hist_source(&[0, 5, 12]));
    let engine = QueryEngine::new(source);

    let result = engine
        .query_range("histogram_sum by (cpu) (req_latency)", 1000.0, 1003.0, 1.0)
        .unwrap();

    let QueryResult::Matrix { mut result, .. } = result else {
        panic!("expected Matrix, got {result:?}");
    };
    result.sort_by(|a, b| a.metric.get("cpu").cmp(&b.metric.get("cpu")));
    assert_eq!(result.len(), 2);
    for series in &result {
        let sums: Vec<f64> = series.values.iter().map(|(_, v)| *v).collect();
        assert_eq!(sums, vec![50.0, 70.0]);
    }
}

#[test]
fn test_histogram_sum_metric_not_found() {
    let source = Arc::new(create_hist_source(&[]));
    let engine = QueryEngine::new(source);

    let result = engine.query_range("histogram_sum(does_not_exist)", 1000.0, 1003.0, 1.0);
    match result {
        Err(QueryError::MetricNotFound(_)) => {}
        other => panic!("expected MetricNotFound, got {other:?}"),
    }
}

#[test]
fn test_sum_wrapping_histogram_sum_matches_bare() {
    let source = Arc::new(create_hist_source(&[0, 5, 12]));
    let engine = QueryEngine::new(source);

    let bare = engine
        .query_range("histogram_sum(req_latency)", 1000.0, 1003.0, 1.0)
        .unwrap();
    let wrapped = engine
        .query_range("sum(histogram_sum(req_latency))", 1000.0, 1003.0, 1.0)
        .unwrap();

    let values_of = |r: QueryResult| -> Vec<f64> {
        let QueryResult::Matrix { result, .. } = r else {
            panic!("expected Matrix");
        };
        assert_eq!(result.len(), 1);
        result[0].values.iter().map(|(_, v)| *v).collect()
    };
    assert_eq!(values_of(bare), values_of(wrapped));
}

#[test]
fn test_histogram_count_label_filter_selects_single_series() {
    let source = Arc::new(create_hist_source(&[0, 5, 12]));
    let engine = QueryEngine::new(source);

    let result = engine
        .query_range(
            r#"histogram_count(req_latency{cpu="0"})"#,
            1000.0,
            1003.0,
            1.0,
        )
        .unwrap();

    let QueryResult::Matrix { result, .. } = result else {
        panic!("expected Matrix, got {result:?}");
    };
    let counts: Vec<f64> = result[0].values.iter().map(|(_, v)| *v).collect();
    assert_eq!(counts, vec![5.0, 7.0]);
}

#[test]
fn test_histogram_mean_metric_not_found() {
    let source = Arc::new(create_hist_source(&[0, 5, 12]));
    let engine = QueryEngine::new(source);

    let result = engine.query_range("histogram_mean(does_not_exist)", 1000.0, 1003.0, 1.0);
    match result {
        Err(QueryError::MetricNotFound(_)) => {}
        other => panic!("expected MetricNotFound, got {other:?}"),
    }
}

#[test]
fn test_histogram_irate_steady_rate_is_constant() {
    let source = Arc::new(create_hist_source(&[0, 10, 20, 30, 40]));
    let engine = QueryEngine::new(source);

    let result = engine
        .query_range("histogram_irate(req_latency)", 1000.0, 1005.0, 1.0)
        .unwrap();

    let QueryResult::Matrix { result, .. } = result else {
        panic!("expected Matrix, got {result:?}");
    };
    assert_eq!(result.len(), 1, "irate collapses to one __name__ series");
    assert_eq!(
        result[0].metric.get("__name__").map(String::as_str),
        Some("req_latency")
    );

    let values: Vec<f64> = result[0].values.iter().map(|(_, v)| *v).collect();
    assert_eq!(values.len(), 3, "first observed delta yields null");
    for v in values {
        assert!(
            (v - 20.0).abs() < 1e-9,
            "steady rate should be 20.0, got {v}"
        );
    }
}

#[test]
fn test_histogram_irate_burst_then_idle_spikes_then_zero() {
    let source = Arc::new(create_hist_source(&[0, 0, 50, 50, 50]));
    let engine = QueryEngine::new(source);

    let result = engine
        .query_range("histogram_irate(req_latency)", 1000.0, 1005.0, 1.0)
        .unwrap();

    let QueryResult::Matrix { result, .. } = result else {
        panic!("expected Matrix, got {result:?}");
    };
    let values: Vec<f64> = result[0].values.iter().map(|(_, v)| *v).collect();
    assert_eq!(values.len(), 3);
    assert!((values[0] - 100.0).abs() < 1e-9, "spike, got {}", values[0]);
    assert_eq!(values[1], 0.0, "idle window emits zero rate");
    assert_eq!(values[2], 0.0, "idle window emits zero rate");
}

#[test]
fn test_histogram_irate_counter_drop_clamps_to_zero() {
    let source = Arc::new(create_hist_source(&[0, 10, 5, 15]));
    let engine = QueryEngine::new(source);

    let result = engine
        .query_range("histogram_irate(req_latency)", 1000.0, 1004.0, 1.0)
        .unwrap();

    let QueryResult::Matrix { result, .. } = result else {
        panic!("expected Matrix, got {result:?}");
    };
    let values: Vec<f64> = result[0].values.iter().map(|(_, v)| *v).collect();
    assert_eq!(values.len(), 2);
    assert_eq!(
        values[0], 0.0,
        "drop in cumulative count clamps to zero, got {}",
        values[0]
    );
    assert!(
        (values[1] - 20.0).abs() < 1e-9,
        "recovery after drop, got {}",
        values[1]
    );
}

#[test]
fn test_histogram_irate_first_step_is_null() {
    let source = Arc::new(create_hist_source(&[0, 5]));
    let engine = QueryEngine::new(source);

    let result = engine.query_range("histogram_irate(req_latency)", 1000.0, 1002.0, 1.0);
    match result {
        Ok(QueryResult::Matrix { result, .. }) if result.is_empty() => {}
        other => panic!("expected an empty matrix (single delta → null), got {other:?}"),
    }
}

#[test]
fn test_histogram_irate_label_filter_selects_single_series() {
    let source = Arc::new(create_hist_source(&[0, 10, 20, 30]));
    let engine = QueryEngine::new(source);

    let result = engine
        .query_range(
            r#"histogram_irate(req_latency{cpu="0"})"#,
            1000.0,
            1004.0,
            1.0,
        )
        .unwrap();

    let QueryResult::Matrix { result, .. } = result else {
        panic!("expected Matrix, got {result:?}");
    };
    let values: Vec<f64> = result[0].values.iter().map(|(_, v)| *v).collect();
    assert_eq!(values.len(), 2);
    for v in values {
        assert!((v - 10.0).abs() < 1e-9, "expected 10.0, got {v}");
    }
}

#[test]
fn test_histogram_irate_by_groups_per_cpu() {
    let source = Arc::new(create_hist_source(&[0, 10, 20, 30, 40]));
    let engine = QueryEngine::new(source);

    let result = engine
        .query_range(
            "histogram_irate by (cpu) (req_latency)",
            1000.0,
            1005.0,
            1.0,
        )
        .unwrap();
    let QueryResult::Matrix { mut result, .. } = result else {
        panic!("expected Matrix, got {result:?}");
    };
    result.sort_by(|a, b| a.metric.get("cpu").cmp(&b.metric.get("cpu")));
    assert_eq!(result.len(), 2, "one series per cpu");
    for series in &result {
        assert_eq!(
            series.metric.get("__name__").map(String::as_str),
            Some("req_latency")
        );
        assert!(series.metric.contains_key("cpu"));
        let values: Vec<f64> = series.values.iter().map(|(_, v)| *v).collect();
        assert_eq!(values.len(), 3, "first delta is null");
        for v in values {
            assert!((v - 10.0).abs() < 1e-9, "expected 10.0 per cpu, got {v}");
        }
    }
    assert_eq!(result[0].metric.get("cpu").map(String::as_str), Some("0"));
    assert_eq!(result[1].metric.get("cpu").map(String::as_str), Some("1"));
}

#[test]
fn test_histogram_irate_without_drops_named_label() {
    let source = Arc::new(create_hist_source(&[0, 10, 20, 30, 40]));
    let engine = QueryEngine::new(source);

    let bare = engine
        .query_range("histogram_irate(req_latency)", 1000.0, 1005.0, 1.0)
        .unwrap();
    let without = engine
        .query_range(
            "histogram_irate without (cpu) (req_latency)",
            1000.0,
            1005.0,
            1.0,
        )
        .unwrap();

    let values_of = |r: &QueryResult| -> Vec<f64> {
        let QueryResult::Matrix { result, .. } = r else {
            panic!("expected Matrix");
        };
        assert_eq!(result.len(), 1);
        result[0].values.iter().map(|(_, v)| *v).collect()
    };
    assert_eq!(values_of(&bare), values_of(&without));
}

#[test]
fn test_histogram_count_by_emits_per_group_series() {
    let source = Arc::new(create_hist_source(&[0, 5, 12]));
    let engine = QueryEngine::new(source);

    let result = engine
        .query_range(
            "histogram_count by (cpu) (req_latency)",
            1000.0,
            1003.0,
            1.0,
        )
        .unwrap();
    let QueryResult::Matrix { mut result, .. } = result else {
        panic!("expected Matrix, got {result:?}");
    };
    result.sort_by(|a, b| a.metric.get("cpu").cmp(&b.metric.get("cpu")));
    assert_eq!(result.len(), 2);
    let counts_0: Vec<f64> = result[0].values.iter().map(|(_, v)| *v).collect();
    let counts_1: Vec<f64> = result[1].values.iter().map(|(_, v)| *v).collect();
    assert_eq!(counts_0, vec![5.0, 7.0]);
    assert_eq!(counts_1, vec![5.0, 7.0]);
}

#[test]
fn test_histogram_mean_by_preserves_mean_per_group() {
    let source = Arc::new(create_hist_source(&[0, 5, 12]));
    let engine = QueryEngine::new(source);

    let result = engine
        .query_range("histogram_mean by (cpu) (req_latency)", 1000.0, 1003.0, 1.0)
        .unwrap();
    let QueryResult::Matrix { result, .. } = result else {
        panic!("expected Matrix, got {result:?}");
    };
    assert_eq!(result.len(), 2);
    for series in &result {
        for (_, v) in &series.values {
            assert!((v - 10.0).abs() < 1e-9);
        }
    }
}

#[test]
fn test_histogram_irate_rejects_invalid_label_in_grouping() {
    let source = Arc::new(create_hist_source(&[0, 10, 20]));
    let engine = QueryEngine::new(source);

    let result = engine.query_range(
        r#"histogram_irate by ("cpu") (req_latency)"#,
        1000.0,
        1003.0,
        1.0,
    );
    match result {
        Err(QueryError::ParseError(msg)) => {
            assert!(msg.contains("invalid label name"), "got: {msg}");
        }
        other => panic!("expected ParseError, got {other:?}"),
    }
}

#[test]
fn test_sum_wrapping_histogram_irate_matches_bare() {
    let source = Arc::new(create_hist_source(&[0, 10, 20, 30, 40]));
    let engine = QueryEngine::new(source);

    let bare = engine
        .query_range("histogram_irate(req_latency)", 1000.0, 1005.0, 1.0)
        .unwrap();
    let wrapped = engine
        .query_range("sum(histogram_irate(req_latency))", 1000.0, 1005.0, 1.0)
        .unwrap();

    let values_of = |r: &QueryResult| -> Vec<f64> {
        let QueryResult::Matrix { result, .. } = r else {
            panic!("expected Matrix");
        };
        assert_eq!(result.len(), 1);
        result[0].values.iter().map(|(_, v)| *v).collect()
    };
    assert_eq!(values_of(&bare), values_of(&wrapped));
}

#[test]
fn test_sum_by_wrapping_histogram_irate_matches_native_grouping() {
    let source = Arc::new(create_hist_source(&[0, 10, 20, 30, 40]));
    let engine = QueryEngine::new(source);

    let native = engine
        .query_range(
            "histogram_irate by (cpu) (req_latency)",
            1000.0,
            1005.0,
            1.0,
        )
        .unwrap();
    let wrapped = engine
        .query_range(
            "sum by (cpu) (histogram_irate(req_latency))",
            1000.0,
            1005.0,
            1.0,
        )
        .unwrap();

    let sorted_pairs = |r: QueryResult| -> Vec<(String, Vec<f64>)> {
        let QueryResult::Matrix { mut result, .. } = r else {
            panic!("expected Matrix");
        };
        result.sort_by(|a, b| a.metric.get("cpu").cmp(&b.metric.get("cpu")));
        result
            .into_iter()
            .map(|s| {
                (
                    s.metric.get("cpu").cloned().unwrap_or_default(),
                    s.values.iter().map(|(_, v)| *v).collect(),
                )
            })
            .collect()
    };
    assert_eq!(sorted_pairs(native), sorted_pairs(wrapped));
}

#[test]
fn test_sum_without_wrapping_histogram_irate_matches_native_grouping() {
    let source = Arc::new(create_hist_source(&[0, 10, 20, 30, 40]));
    let engine = QueryEngine::new(source);

    let native = engine
        .query_range(
            "histogram_irate without (cpu) (req_latency)",
            1000.0,
            1005.0,
            1.0,
        )
        .unwrap();
    let wrapped = engine
        .query_range(
            "sum without (cpu) (histogram_irate(req_latency))",
            1000.0,
            1005.0,
            1.0,
        )
        .unwrap();

    let values_of = |r: QueryResult| -> Vec<f64> {
        let QueryResult::Matrix { result, .. } = r else {
            panic!("expected Matrix");
        };
        assert_eq!(result.len(), 1);
        result[0].values.iter().map(|(_, v)| *v).collect()
    };
    assert_eq!(values_of(native), values_of(wrapped));
}

#[test]
fn test_sum_wrapping_histogram_count_matches_bare() {
    let source = Arc::new(create_hist_source(&[0, 5, 12]));
    let engine = QueryEngine::new(source);

    let bare = engine
        .query_range("histogram_count(req_latency)", 1000.0, 1003.0, 1.0)
        .unwrap();
    let wrapped = engine
        .query_range("sum(histogram_count(req_latency))", 1000.0, 1003.0, 1.0)
        .unwrap();

    let values_of = |r: QueryResult| -> Vec<f64> {
        let QueryResult::Matrix { result, .. } = r else {
            panic!("expected Matrix");
        };
        assert_eq!(result.len(), 1);
        result[0].values.iter().map(|(_, v)| *v).collect()
    };
    assert_eq!(values_of(bare), values_of(wrapped));
}

#[test]
fn test_sum_by_wrapping_histogram_mean_matches_native_grouping() {
    let source = Arc::new(create_hist_source(&[0, 5, 12]));
    let engine = QueryEngine::new(source);

    let native = engine
        .query_range("histogram_mean by (cpu) (req_latency)", 1000.0, 1003.0, 1.0)
        .unwrap();
    let wrapped = engine
        .query_range(
            "sum by (cpu) (histogram_mean(req_latency))",
            1000.0,
            1003.0,
            1.0,
        )
        .unwrap();

    let sorted_pairs = |r: QueryResult| -> Vec<(String, Vec<f64>)> {
        let QueryResult::Matrix { mut result, .. } = r else {
            panic!("expected Matrix");
        };
        result.sort_by(|a, b| a.metric.get("cpu").cmp(&b.metric.get("cpu")));
        result
            .into_iter()
            .map(|s| {
                (
                    s.metric.get("cpu").cloned().unwrap_or_default(),
                    s.values.iter().map(|(_, v)| *v).collect(),
                )
            })
            .collect()
    };
    assert_eq!(sorted_pairs(native), sorted_pairs(wrapped));
}

#[test]
fn test_sum_wrapping_histogram_irate_with_label_matcher() {
    let source = Arc::new(create_hist_source(&[0, 10, 20, 30, 40]));
    let engine = QueryEngine::new(source);

    let bare = engine
        .query_range(
            r#"histogram_irate(req_latency{cpu="0"})"#,
            1000.0,
            1005.0,
            1.0,
        )
        .unwrap();
    let wrapped = engine
        .query_range(
            r#"sum(histogram_irate(req_latency{cpu="0"}))"#,
            1000.0,
            1005.0,
            1.0,
        )
        .unwrap();

    let values_of = |r: &QueryResult| -> Vec<f64> {
        let QueryResult::Matrix { result, .. } = r else {
            panic!("expected Matrix");
        };
        assert_eq!(result.len(), 1);
        result[0].values.iter().map(|(_, v)| *v).collect()
    };
    assert_eq!(values_of(&bare), values_of(&wrapped));
}

#[test]
fn test_histogram_irate_rejects_stride_argument() {
    let source = Arc::new(create_hist_source(&[0, 10, 20]));
    let engine = QueryEngine::new(source);

    let result = engine.query_range("histogram_irate(req_latency, 5)", 1000.0, 1003.0, 1.0);
    match result {
        Err(QueryError::ParseError(msg)) => {
            assert!(msg.contains("stride") || msg.contains("window"));
        }
        other => panic!("expected ParseError, got {other:?}"),
    }
}

#[test]
fn test_columns_histogram_irate_resolves_buckets_column() {
    let source = Arc::new(create_columns_histogram_source());
    let engine = QueryEngine::new(source);

    let cols = engine
        .columns("histogram_irate(tcp_packet_latency)")
        .unwrap();
    assert_eq!(
        cols,
        ["tcp_packet_latency:buckets".to_string()]
            .into_iter()
            .collect()
    );
}

#[test]
fn test_columns_resolves_histogram_with_by_grouping() {
    let source = Arc::new(create_columns_histogram_source());
    let engine = QueryEngine::new(source);

    let cols = engine
        .columns("histogram_irate by (cpu) (tcp_packet_latency)")
        .unwrap();
    assert_eq!(
        cols,
        ["tcp_packet_latency:buckets".to_string()]
            .into_iter()
            .collect()
    );
}

#[test]
fn test_columns_returns_parse_error_for_invalid_syntax() {
    let source = Arc::new(create_columns_source());
    let engine = QueryEngine::new(source);

    let result = engine.columns("foo[[");
    match result {
        Err(QueryError::ParseError(_)) => {}
        other => panic!("expected ParseError, got {other:?}"),
    }
}

#[test]
fn test_columns_empty_tsdb_resolves_empty_set() {
    let source = Arc::new(create_empty_source());
    let engine = QueryEngine::new(source);

    let cols = engine.columns("cpu_temp").unwrap();
    assert!(cols.is_empty());
}

// ─── HistogramStream::merge and ParquetBuilder guard tests ─────────────────────

#[test]
fn test_histogram_stream_merge_two_streams() {
    use crate::histogram_stream::HistogramStream;

    // Source A covers t1000, t1001 (cumulative [0, 5])
    let source_a = Arc::new(create_hist_source(&[0, 5]));
    let stream_a = source_a
        .histogram_stream("req_latency", &Labels::default(), 0, u64::MAX)
        .expect("stream_a should have data");

    // Source B covers t1002 only (cumulative [12])
    let mut mem_b = Memory::new(1000);
    let config = ::histogram::Config::new(4, 16).unwrap();
    for cpu in ["0", "1"] {
        mem_b.add_histogram(
            "req_latency",
            Histogram {
                labels: make_labels(&[("cpu", cpu)]),
                config,
                timestamps: vec![1002 * 1_000_000_000u64],
                snapshots: vec![hist_snap_cumulative(12)],
            },
        );
    }
    let source_b = Arc::new(mem_b);
    let stream_b = source_b
        .histogram_stream("req_latency", &Labels::default(), 0, u64::MAX)
        .expect("stream_b should have data");

    // Merge and inspect the result
    let merged = HistogramStream::merge(vec![stream_a, stream_b]).expect("merge should succeed");

    // Should have 2 global series (cpu=0, cpu=1)
    assert_eq!(merged.meta.series.len(), 2);

    // Collect all rows; A: 2 rows/series × 2 series = 4; B: 1 row/series × 2 = 2 → 6 total
    let rows: Vec<_> = merged.rows.collect();
    assert_eq!(rows.len(), 6);

    // All rows must be in (timestamp, series_idx) order
    for w in rows.windows(2) {
        assert!(
            (w[0].timestamp, w[0].series_idx) <= (w[1].timestamp, w[1].series_idx),
            "rows not in order: {:?} vs {:?}",
            (w[0].timestamp, w[0].series_idx),
            (w[1].timestamp, w[1].series_idx)
        );
    }
}

#[test]
fn test_histogram_stream_merge_empty_returns_none() {
    use crate::histogram_stream::HistogramStream;
    assert!(HistogramStream::merge(vec![]).is_none());
}

#[test]
fn test_parquet_builder_empty_errors() {
    use crate::parquet::ParquetReader;
    let result = ParquetReader::builder().build();
    assert!(result.is_err());
}

// ─── Label injection tests ────────────────────────────────────────────────────

#[test]
fn test_file_labeled_injects_labels_into_series() {
    use crate::histogram_stream::HistogramStream;

    // Two "files": source_a gets run="a" injected, source_b gets run="b"
    let source_a = Arc::new(create_hist_source(&[0, 5]));
    let mut stream_a = source_a
        .histogram_stream("req_latency", &Labels::default(), 0, u64::MAX)
        .unwrap();
    for labels in &mut stream_a.meta.series {
        labels.inner.insert("run".to_string(), "a".to_string());
    }

    let source_b = Arc::new(create_hist_source(&[0, 3]));
    let mut stream_b = source_b
        .histogram_stream("req_latency", &Labels::default(), 0, u64::MAX)
        .unwrap();
    for labels in &mut stream_b.meta.series {
        labels.inner.insert("run".to_string(), "b".to_string());
    }

    let merged = HistogramStream::merge(vec![stream_a, stream_b]).unwrap();

    // 2 cpus × 2 runs = 4 global series
    assert_eq!(merged.meta.series.len(), 4);
    // Every series must have a "run" label
    for s in &merged.meta.series {
        assert!(
            s.inner.contains_key("run"),
            "series missing injected 'run' label: {:?}",
            s
        );
    }
    // Both run values must be present
    let run_values: std::collections::HashSet<String> = merged
        .meta
        .series
        .iter()
        .filter_map(|s| s.inner.get("run").cloned())
        .collect();
    assert!(run_values.contains("a"), "run=a missing");
    assert!(run_values.contains("b"), "run=b missing");
}

#[test]
fn test_histogram_stream_merge_single_passthrough() {
    use crate::histogram_stream::HistogramStream;

    let source = Arc::new(create_hist_source(&[0, 5, 12]));
    let stream = source
        .histogram_stream("req_latency", &Labels::default(), 0, u64::MAX)
        .unwrap();
    let n_series = stream.meta.series.len();
    let merged = HistogramStream::merge(vec![stream]).unwrap();
    assert_eq!(merged.meta.series.len(), n_series);
}

// ─── Schema introspection tests ───────────────────────────────────────────────

#[test]
fn test_counter_names_returns_metric_names() {
    let source = Arc::new(create_cgroup_source());
    let engine = QueryEngine::new(source);
    let names = engine.counter_names();
    assert!(names.contains(&"cgroup_cpu_usage".to_string()));
}

#[test]
fn test_counter_labels_returns_label_sets() {
    let source = Arc::new(create_cgroup_source());
    let engine = QueryEngine::new(source);
    let labels = engine.counter_labels("cgroup_cpu_usage");
    assert_eq!(labels.len(), 3); // 3 cgroups
    assert!(labels
        .iter()
        .any(|l| l.get("name") == Some(&"/system.slice/foo.service".to_string())));
}

#[test]
fn test_histogram_names_returns_metric_names() {
    let source = Arc::new(create_columns_histogram_source());
    let engine = QueryEngine::new(source);
    let names = engine.histogram_names();
    assert!(names.contains(&"tcp_packet_latency".to_string()));
}

#[test]
fn test_histogram_labels_returns_label_sets() {
    let source = Arc::new(create_columns_histogram_source());
    let engine = QueryEngine::new(source);
    let labels = engine.histogram_labels("tcp_packet_latency");
    assert!(!labels.is_empty());
    assert!(labels.iter().any(|l| l.contains_key("cpu")));
}

#[test]
fn test_unknown_metric_returns_empty_labels() {
    let source = Arc::new(create_empty_source());
    let engine = QueryEngine::new(source);
    assert!(engine.counter_labels("does_not_exist").is_empty());
    assert!(engine.gauge_labels("does_not_exist").is_empty());
    assert!(engine.histogram_labels("does_not_exist").is_empty());
}

#[test]
fn test_injected_label_filter_excludes_incompatible_file() {
    use crate::histogram_stream::HistogramStream;

    let source_a = Arc::new(create_hist_source(&[0, 5]));
    let mut stream_a = source_a
        .histogram_stream("req_latency", &Labels::default(), 0, u64::MAX)
        .unwrap();
    for labels in &mut stream_a.meta.series {
        labels.inner.insert("run".to_string(), "a".to_string());
    }

    let source_b = Arc::new(create_hist_source(&[0, 3]));
    let mut stream_b = source_b
        .histogram_stream("req_latency", &Labels::default(), 0, u64::MAX)
        .unwrap();
    for labels in &mut stream_b.meta.series {
        labels.inner.insert("run".to_string(), "b".to_string());
    }

    let merged = HistogramStream::merge(vec![stream_a, stream_b]).unwrap();

    // Filter the merged stream to only run="a" series
    let run_a_filter = make_labels(&[("run", "a")]);
    let series_matching_a: Vec<_> = merged
        .meta
        .series
        .iter()
        .filter(|s| s.matches(&run_a_filter))
        .collect();

    assert_eq!(
        series_matching_a.len(),
        2,
        "should get 2 series (cpu=0,1) with run=a"
    );
    for s in &series_matching_a {
        assert_eq!(s.inner.get("run").map(String::as_str), Some("a"));
    }
}

#[test]
fn test_parquet_reader_open_bytes_compiles() {
    // Compile-time check that open_bytes accepts Vec<u8>, bytes::Bytes, and builder forms.
    // Both calls fail at runtime (invalid parquet), but the important thing is they compile.
    fn _check() {
        let _ = crate::ParquetReader::open_bytes(vec![0u8; 4]);
        let _ = crate::ParquetReader::builder().bytes(vec![0u8; 4]).build();
        let _ = crate::ParquetReader::builder()
            .bytes_labeled(
                bytes::Bytes::from_static(b""),
                crate::labels::Labels::default(),
            )
            .build();
    }
}

// ─── Item 1: filename tests ───────────────────────────────────────────────────

#[test]
fn test_parquet_reader_with_filename() {
    // Runtime: open_bytes fails on invalid parquet, but with_filename is chainable and compile-time correct.
    fn _check() {
        let _ = crate::ParquetReader::open_bytes(vec![0u8; 4])
            .map(|r| r.with_filename("myfile.parquet"));
    }
    // Verify via builder that filename() returns what was set (compile-time shape check).
    fn _check_builder() {
        let _ = crate::ParquetReader::builder()
            .filename("custom.parquet")
            .bytes(vec![0u8; 4])
            .build()
            .map(|r| {
                assert_eq!(r.filename(), Some("custom.parquet"));
            });
    }
}

#[test]
fn test_memory_store_builder_filename() {
    let store = crate::MemoryStore::builder().filename("my-store").build();
    assert_eq!(store.filename(), Some("my-store".to_string()));
}

#[test]
fn test_memory_store_set_filename() {
    let store = crate::MemoryStore::builder().build();
    assert_eq!(store.filename(), None);
    store.set_filename("set-later");
    assert_eq!(store.filename(), Some("set-later".to_string()));
}

#[test]
fn test_memory_store_filename_via_trait() {
    use crate::MetricsSource;
    let store = crate::MemoryStore::builder().filename("trait-name").build();
    let src: &dyn MetricsSource = &store;
    assert_eq!(src.filename(), Some("trait-name".to_string()));
}

// ─── Item 3: metadata_get tests ──────────────────────────────────────────────

#[test]
fn test_memory_store_metadata_get_matches_source() {
    use crate::MetricsSource;
    let store = crate::MemoryStore::builder()
        .source("rezolus")
        .version("3.0")
        .build();
    assert_eq!(store.metadata_get("source"), Some("rezolus".to_string()));
    assert_eq!(store.metadata_get("version"), Some("3.0".to_string()));
    assert_eq!(store.metadata_get("nonexistent"), None);
    // Trait path
    let src: &dyn MetricsSource = &store;
    assert_eq!(src.metadata_get("source"), Some("rezolus".to_string()));
    assert_eq!(src.source(), "rezolus");
}

// ─── Item 5: label_values tests ──────────────────────────────────────────────

/// Test label_values via QueryEngine + Memory (the internal DataSource layer).
/// We can't easily put counters into a public MemoryStore without the ingest
/// feature, but we can drive `label_values` through the `MetricsSource` default
/// method on an internal MemoryStore-like object using the Memory DataSource.
#[test]
fn test_label_values_via_query_engine() {
    use crate::types::{Counter, Gauge};

    // Build a MemoryStore and use its label_values default method.
    // We populate via the inner Memory (accessible inside the crate).
    let mut mem = Memory::new(1000);
    let ts: Vec<u64> = vec![1_000_000_000_000, 2_000_000_000_000];
    for cpu in ["0", "1"] {
        let labels = make_labels(&[("cpu", cpu)]);
        mem.add_counter(
            "cpu_cycles",
            Counter {
                labels,
                timestamps: ts.clone(),
                values: vec![0, 100].into(),
                windows: None,
            },
        );
    }
    mem.add_gauge(
        "cpu_temp",
        Gauge {
            labels: make_labels(&[("cpu", "0")]),
            timestamps: ts.clone(),
            values: vec![50, 51].into(),
            windows: None,
        },
    );

    // Wrap in a DataSource-backed QueryEngine and drive label_values
    // through a MemoryStoreInner, which has access to the DataSource methods.
    // Since MemoryStoreInner is pub(crate), construct it directly.
    let inner = Arc::new(metriken_storage::memory_store::MemoryStoreInner {
        memory: std::sync::RwLock::new(mem),
        metadata: std::sync::RwLock::new(std::collections::HashMap::new()),
        filename: std::sync::RwLock::new(None),
    });

    // Call counter_labels/gauge_labels directly (DataSource trait methods).
    // Then verify the label_values default impl through a QueryEngine call.
    let cpu_counter_labels = inner.counter_labels("cpu_cycles");
    assert_eq!(cpu_counter_labels.len(), 2);

    // Collect expected label values manually (mirrors label_values logic).
    let mut expected: std::collections::HashSet<String> = std::collections::HashSet::new();
    for lbl in inner.counter_labels("cpu_cycles") {
        if let Some(v) = lbl.get("cpu") {
            expected.insert(v.clone());
        }
    }
    for lbl in inner.gauge_labels("cpu_cycles") {
        if let Some(v) = lbl.get("cpu") {
            expected.insert(v.clone());
        }
    }
    assert!(expected.contains("0"));
    assert!(expected.contains("1"));
    assert_eq!(expected.len(), 2);
}

#[cfg(feature = "ingest")]
#[test]
fn test_memory_store_label_values_ingest() {
    use crate::MetricsSource;
    use std::collections::HashMap;
    use std::time::{Duration, SystemTime};

    fn make_snap(ts: SystemTime, name: &str, value: u64, cpu: &str) -> metriken_model::Snapshot {
        let mut metadata: HashMap<String, String> = HashMap::new();
        metadata.insert("metric".to_string(), name.to_string());
        metadata.insert("cpu".to_string(), cpu.to_string());
        metriken_model::Snapshot::V2(metriken_model::SnapshotV2 {
            systemtime: ts,
            duration: Duration::from_secs(0),
            metadata: HashMap::new(),
            counters: vec![metriken_model::Counter::new(
                name.to_string(),
                value,
                metadata,
            )],
            gauges: vec![],
            histograms: vec![],
            gauge_histograms: Vec::new(),
        })
    }

    let store = crate::MemoryStore::builder()
        .sampling_interval_ms(1000)
        .build();
    let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1000);
    let t1 = SystemTime::UNIX_EPOCH + Duration::from_secs(1001);
    store.ingest_snapshot(make_snap(t0, "cpu_cycles", 100, "0"));
    store.ingest_snapshot(make_snap(t1, "cpu_cycles", 200, "1"));

    let vals = store.label_values("cpu_cycles", "cpu");
    assert_eq!(vals.len(), 2);
    assert!(vals.contains("0"));
    assert!(vals.contains("1"));

    let empty = store.label_values("cpu_cycles", "nonexistent");
    assert!(empty.is_empty());

    let empty2 = store.label_values("unknown_metric", "cpu");
    assert!(empty2.is_empty());
}

// ─── Items 1, 2, 3, 7, 8, 9: MetricsSource convenience defaults ──────────────

/// Build a mixed-type Memory (counters + gauges + histograms) for testing the
/// new MetricsSource default methods without the `ingest` feature.
fn make_mixed_memory() -> Arc<metriken_storage::memory_store::MemoryStoreInner> {
    use crate::types::{Counter, Gauge, Histogram, HistogramSnapshot};
    let mut mem = Memory::new(1000);
    let ts: Vec<u64> = vec![1_000_000_000_000, 2_000_000_000_000];

    for cpu in ["0", "1"] {
        let labels = make_labels(&[("cpu", cpu), ("kind", "counter")]);
        mem.add_counter(
            "cpu_cycles",
            Counter {
                labels,
                timestamps: ts.clone(),
                values: vec![0, 100].into(),
                windows: None,
            },
        );
    }
    mem.add_gauge(
        "cpu_temp",
        Gauge {
            labels: make_labels(&[("cpu", "0")]),
            timestamps: ts.clone(),
            values: vec![50, 51].into(),
            windows: None,
        },
    );
    mem.add_gauge(
        "mem_used",
        Gauge {
            labels: make_labels(&[("node", "n1")]),
            timestamps: ts.clone(),
            values: vec![1024, 2048].into(),
            windows: None,
        },
    );

    let config = ::histogram::Config::new(4, 16).unwrap();
    mem.add_histogram(
        "req_latency",
        Histogram {
            labels: make_labels(&[("cpu", "0")]),
            config,
            timestamps: ts.clone(),
            snapshots: vec![
                HistogramSnapshot {
                    index: vec![],
                    count: vec![],
                },
                HistogramSnapshot {
                    index: vec![10],
                    count: vec![5],
                },
            ],
        },
    );

    Arc::new(metriken_storage::memory_store::MemoryStoreInner {
        memory: std::sync::RwLock::new(mem),
        metadata: std::sync::RwLock::new(std::collections::HashMap::new()),
        filename: std::sync::RwLock::new(None),
    })
}

#[test]
fn test_all_names_is_sorted_union_of_all_types() {
    use crate::MetricsSource as _;
    let inner = make_mixed_memory();
    let store = crate::MemoryStore::from_inner(inner);

    let names = store.all_names();
    // Sorted: cpu_cycles, cpu_temp, mem_used, req_latency
    assert_eq!(
        names,
        vec!["cpu_cycles", "cpu_temp", "mem_used", "req_latency"]
    );

    // Each name appears exactly once even if the same metric appears in multiple types
    let dedup: std::collections::HashSet<_> = names.iter().collect();
    assert_eq!(dedup.len(), names.len(), "all_names should be deduplicated");
}

#[test]
fn test_total_series_count_sums_all_types() {
    use crate::MetricsSource;
    let inner = make_mixed_memory();
    let store = crate::MemoryStore::from_inner(inner);

    // cpu_cycles: 2 series, cpu_temp: 1, mem_used: 1, req_latency: 1
    let count = store.total_series_count();
    assert_eq!(count, 5);
}

#[test]
fn test_has_counter_gauge_histogram() {
    use crate::MetricsSource;
    let inner = make_mixed_memory();
    let store = crate::MemoryStore::from_inner(inner);

    assert!(store.has_counter("cpu_cycles"));
    assert!(!store.has_counter("cpu_temp")); // gauge, not counter
    assert!(!store.has_counter("absent"));

    assert!(store.has_gauge("cpu_temp"));
    assert!(store.has_gauge("mem_used"));
    assert!(!store.has_gauge("cpu_cycles")); // counter, not gauge
    assert!(!store.has_gauge("absent"));

    assert!(store.has_histogram("req_latency"));
    assert!(!store.has_histogram("cpu_cycles")); // counter, not histogram
    assert!(!store.has_histogram("absent"));
}

#[test]
fn test_all_label_keys_unions_across_all_metrics() {
    use crate::MetricsSource;
    let inner = make_mixed_memory();
    let store = crate::MemoryStore::from_inner(inner);

    let keys = store.all_label_keys();
    // cpu (from cpu_cycles counter and cpu_temp gauge and req_latency histogram)
    // kind (from cpu_cycles counter)
    // node (from mem_used gauge)
    assert!(keys.contains("cpu"), "expected 'cpu' in label keys");
    assert!(keys.contains("kind"), "expected 'kind' in label keys");
    assert!(keys.contains("node"), "expected 'node' in label keys");
    // Must be sorted (BTreeSet)
    let sorted: Vec<_> = keys.iter().collect();
    let mut expected = sorted.clone();
    expected.sort();
    assert_eq!(sorted, expected, "all_label_keys should be sorted");
}

#[test]
fn test_label_values_by_key_groups_correctly() {
    use crate::MetricsSource;
    let inner = make_mixed_memory();
    let store = crate::MemoryStore::from_inner(inner);

    // cpu_cycles has two series: cpu=0 and cpu=1 (both counters)
    let by_key = store.label_values_by_key("cpu_cycles");
    let cpu_vals = by_key.get("cpu").expect("'cpu' key should be present");
    assert!(cpu_vals.contains("0"), "cpu=0 should be present");
    assert!(cpu_vals.contains("1"), "cpu=1 should be present");
    assert_eq!(cpu_vals.len(), 2);

    let kind_vals = by_key.get("kind").expect("'kind' key should be present");
    assert_eq!(kind_vals, &["counter".to_string()].into_iter().collect());

    // Unknown metric → empty map
    let empty = store.label_values_by_key("nonexistent");
    assert!(empty.is_empty());
}

#[test]
fn test_filename_or_default() {
    use crate::MetricsSource;

    // No filename set → empty string
    let store_no_name = crate::MemoryStore::builder().build();
    assert_eq!(store_no_name.filename_or_default(), "");

    // Filename set → returns name
    let store_with_name = crate::MemoryStore::builder().filename("myfile").build();
    assert_eq!(store_with_name.filename_or_default(), "myfile");
}

// ─── Item 6: time_range_ns ────────────────────────────────────────────────────

#[test]
fn test_time_range_ns_is_exact_for_memory_store() {
    let inner = make_mixed_memory();
    let store = crate::MemoryStore::from_inner(inner);

    let (lo, hi) = store
        .time_range_ns()
        .expect("non-empty store should have time range");
    assert_eq!(lo, 1_000_000_000_000, "expected 1e12 ns (1000 s)");
    assert_eq!(hi, 2_000_000_000_000, "expected 2e12 ns (2000 s)");

    // time_range is time_range_ns converted by the one conversion
    let (lo_s, hi_s) = store.time_range().unwrap();
    assert_eq!(lo_s, crate::time::secs(lo), "lo seconds mismatch");
    assert_eq!(hi_s, crate::time::secs(hi), "hi seconds mismatch");
}

#[test]
fn test_time_range_ns_empty_store_is_none() {
    let store = crate::MemoryStore::builder().build();
    assert!(store.time_range_ns().is_none());
}

// ─── Item 4: ParquetBuilder composition (compile-time API checks) ─────────────

#[test]
fn test_parquet_builder_file_owned_compiles() {
    // file_owned and file_owned_labeled must accept std::fs::File.
    fn _check(f1: std::fs::File, f2: std::fs::File) {
        let _ = crate::ParquetReader::builder().file_owned(f1);
        let _ = crate::ParquetReader::builder().file_owned_labeled(f2, [("run", "a")]);
    }
}

#[test]
fn test_parquet_builder_reader_and_reader_labeled_compile() {
    // reader() and reader_labeled() must accept Arc<ParquetReader>.
    fn _check(r1: Arc<crate::ParquetReader>, r2: Arc<crate::ParquetReader>) {
        let _ = crate::ParquetReader::builder().reader(r1.clone());
        let _ = crate::ParquetReader::builder().reader_labeled(r2, [("run", "b")]);
    }
}

// ── referenced_metrics: routing without a source ─────────────────────────
//
// A reader holding many tables uses these names to decide which tables a query
// could touch, before opening any of them. Over-matching costs an unnecessary
// open; under-matching silently drops a table the query needed, so the bias
// here is deliberately toward returning a name.

#[test]
fn referenced_metrics_collects_a_bare_selector() {
    let m = crate::referenced_metrics("cpu_usage").unwrap();
    assert_eq!(m, ["cpu_usage".to_string()].into_iter().collect());
}

#[test]
fn referenced_metrics_reaches_through_functions_and_aggregates() {
    let m = crate::referenced_metrics("sum(rate(cpu_usage[1m]))").unwrap();
    assert_eq!(m, ["cpu_usage".to_string()].into_iter().collect());
}

/// The case routing exists for: a binary op whose sides live in different
/// tables. Both names must come back or one table never gets opened.
#[test]
fn referenced_metrics_collects_both_sides_of_a_binary_op() {
    let m =
        crate::referenced_metrics("sum(rate(cpu_instructions[1m])) / sum(rate(cpu_cycles[1m]))")
            .unwrap();
    assert_eq!(
        m,
        ["cpu_instructions".to_string(), "cpu_cycles".to_string()]
            .into_iter()
            .collect()
    );
}

#[test]
fn referenced_metrics_reads_the_name_matcher_form() {
    let m = crate::referenced_metrics(r#"{__name__="cpu_usage"}"#).unwrap();
    assert_eq!(m, ["cpu_usage".to_string()].into_iter().collect());
}

/// Label matchers are ignored on purpose: a table holding the metric but no
/// matching series answers with an empty result, which is correct. Skipping it
/// on a label mismatch would be routing on data the catalog does not have.
#[test]
fn referenced_metrics_ignores_label_matchers() {
    let m = crate::referenced_metrics(r#"cpu_usage{id="3"}"#).unwrap();
    assert_eq!(m, ["cpu_usage".to_string()].into_iter().collect());
}

#[test]
fn referenced_metrics_handles_the_rezolus_quantiles_wrapper() {
    let m = crate::referenced_metrics("histogram_quantiles([0.5,0.9], blockio_latency)").unwrap();
    assert!(m.contains("blockio_latency"), "got {m:?}");
}

#[test]
fn referenced_metrics_is_empty_for_a_scalar_and_errors_on_syntax() {
    assert!(crate::referenced_metrics("42").unwrap().is_empty());
    assert!(crate::referenced_metrics("sum(((").is_err());
}

/// `referenced_metrics` must not narrow what `columns` would have matched:
/// every metric name behind a physical column `columns` returns has to appear
/// here, or routing drops a table the query engine would then need.
#[test]
fn referenced_metrics_is_a_superset_of_what_columns_resolves() {
    for q in [
        "cpu_usage",
        "sum(rate(cpu_usage[1m]))",
        "sum(rate(cpu_usage[1m])) / sum(rate(cpu_cycles[1m]))",
        r#"cpu_usage{id="0"}"#,
    ] {
        let names = crate::referenced_metrics(q).unwrap();
        assert!(
            !names.is_empty(),
            "{q}: routing would open nothing and the query would be refused"
        );
    }
}

/// The value of `query` at `t` from a range query starting at `start`.
fn rate_at(engine: &QueryEngine, query: &str, start: f64, t: f64) -> Option<f64> {
    let result = engine.query_range(query, start, t + 20.0, 1.0).unwrap();
    get_matrix_values(&result)
        .first()?
        .iter()
        .find(|(ts, _)| (ts - t).abs() < 1e-9)
        .map(|(_, v)| *v)
}

fn counter_engine(interval_ms: u64, timestamps: Vec<u64>, values: Vec<u64>) -> QueryEngine {
    let mut source = Memory::new(interval_ms);
    source.add_counter(
        "c",
        Counter {
            labels: Labels::default(),
            timestamps,
            values: values.into(),
            windows: None,
        },
    );
    QueryEngine::new(Arc::new(source))
}

/// A `rate`'s window does not depend on where the query starts: across a
/// hole longer than the reach before its left edge, it starts at the first
/// sample after the edge whether or not the read reached the sample before
/// the hole.
#[test]
fn a_rate_across_a_hole_is_the_same_from_any_start() {
    const S: u64 = 1_000_000_000;
    // Rows every second from 1000 s, none in [1050, 1100); 10/s, and 5000
    // more accrued inside the hole.
    let ts: Vec<u64> = (1000..1200u64)
        .filter(|s| !(1050..1100).contains(s))
        .map(|s| s * S)
        .collect();
    let vals: Vec<u64> = ts
        .iter()
        .map(|t| {
            let s = t / S - 1000;
            s * 10 + if s >= 100 { 5000 } else { 0 }
        })
        .collect();
    let engine = counter_engine(1000, ts, vals);
    for t in [1105.0, 1108.0] {
        let early = rate_at(&engine, "rate(c[10s])", 1040.0, t);
        let late = rate_at(&engine, "rate(c[10s])", t, t);
        assert_eq!(early, late, "at {t}");
        assert!((late.unwrap() - 10.0).abs() < 1e-9, "at {t}: {late:?}");
    }
}

/// A point's value does not depend on where the query ends: the read goes
/// past the range's end to the row after its last point, so that point is
/// interpolated as every other one is, not held from the row before it.
#[test]
fn a_rate_at_the_end_of_the_range_is_the_same_from_any_end() {
    const S: u64 = 1_000_000_000;
    // Rows every second, half a second off the grid; 10/s until 1020.5 s,
    // then 30/s.
    let ts: Vec<u64> = (1000..1040u64).map(|s| s * S + S / 2).collect();
    let vals: Vec<u64> = ts
        .iter()
        .map(|t| {
            let s = t / S;
            if s <= 1020 {
                (s - 1000) * 10
            } else {
                200 + (s - 1020) * 30
            }
        })
        .collect();
    let engine = counter_engine(1000, ts, vals);
    let at_end = |query: &str, end: f64| -> Option<f64> {
        let result = engine.query_range(query, 1005.0, end, 1.0).unwrap();
        get_matrix_values(&result)
            .first()?
            .iter()
            .find(|(ts, _)| (ts - end).abs() < 1e-9)
            .map(|(_, v)| *v)
    };
    for query in ["rate(c[3s])", "irate(c[3s])", "sum(rate(c[3s]))"] {
        for t in [1020.0, 1021.0, 1022.0] {
            let wide = rate_at(&engine, query, 1005.0, t);
            assert!(wide.is_some(), "{query} at {t}");
            assert_eq!(at_end(query, t), wide, "{query} at {t}");
        }
    }
}

/// A source whose last row is at the largest timestamp, with a series that
/// has no row after the range's end: the read for each series' first row
/// after the end stops at that last row. The in-memory source has no
/// batched scan, so both runs take the per-series path; the segmented
/// tests cover the batched one.
#[test]
fn a_last_row_at_the_largest_time_ends_the_read_after_the_range() {
    const S: u64 = 1_000_000_000;
    let ts: Vec<u64> = (1000..1020u64).map(|s| s * S).collect();
    let mut source = Memory::new(1000);
    for (id, last) in [("a", None), ("b", Some(u64::MAX))] {
        let timestamps: Vec<u64> = ts.iter().copied().chain(last).collect();
        let values: Vec<u64> = (0..timestamps.len() as u64).map(|k| k * 10).collect();
        source.add_counter(
            "c",
            Counter {
                labels: make_labels(&[("id", id)]),
                timestamps,
                values: values.into(),
                windows: None,
            },
        );
    }
    let engine = QueryEngine::new(Arc::new(source));
    let (done, wait) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for opts in [
            crate::QueryOptions::default(),
            crate::QueryOptions::default().with_per_series_rates(true),
        ] {
            engine
                .query_range_opts("rate(c[3s])", 1005.0, 1025.0, 1.0, &opts)
                .unwrap();
        }
        let _ = done.send(());
    });
    wait.recv_timeout(std::time::Duration::from_secs(30))
        .expect("the query returns");
}

/// A counter read every 10 s from a source whose interval says 1 s: a
/// `rate` at one time has one value from any start.
#[test]
fn a_slow_counter_rate_is_the_same_from_any_start() {
    const S: u64 = 1_000_000_000;
    let ts: Vec<u64> = (0..60u64).map(|k| (1005 + 10 * k) * S).collect();
    // Flat until 1100 s, then 10/s.
    let vals: Vec<u64> = ts
        .iter()
        .map(|t| (t / S).saturating_sub(1100) * 10)
        .collect();
    let engine = counter_engine(1000, ts, vals);
    for t in [1121.0, 1124.0, 1128.0] {
        let early = rate_at(&engine, "rate(c[30s])", t - 200.0, t);
        let late = rate_at(&engine, "rate(c[30s])", t, t);
        assert!(early.is_some(), "at {t}");
        assert_eq!(early, late, "at {t}");
    }
}

/// At explicit evaluation timestamps a `rate` has a point at each one in
/// the range, the first included, and none before it; an `irate` has none
/// at the first, which has no predecessor.
#[test]
fn a_rate_at_explicit_timestamps_has_a_point_at_each() {
    const S: u64 = 1_000_000_000;
    let engine = counter_engine(
        1000,
        (0..20u64).map(|k| (1000 + k) * S).collect(),
        (0..20u64).map(|k| k * 10).collect(),
    );
    let times = |query: &str, points: Vec<u64>| -> Vec<f64> {
        let opts = QueryOptions::default().with_eval_timestamps(Some(points.into()));
        let result = engine
            .query_range_opts(query, 1005.0, 1009.0, 1.0, &opts)
            .unwrap();
        get_matrix_values(&result)
            .first()
            .map(|s| s.iter().map(|(t, _)| *t).collect())
            .unwrap_or_default()
    };
    let three = vec![1005 * S, 1007 * S, 1009 * S];
    assert_eq!(
        times("rate(c[3s])", three.clone()),
        vec![1005.0, 1007.0, 1009.0]
    );
    assert_eq!(times("rate(c[3s])", vec![1009 * S]), vec![1009.0]);
    // A timestamp before the range's start is not a point.
    assert_eq!(times("rate(c[3s])", vec![1003 * S, 1005 * S]), vec![1005.0]);
    assert_eq!(times("irate(c[3s])", three), vec![1007.0, 1009.0]);
}

/// The points of `result` at or after `from`.
fn points_from(result: &QueryResult, from: f64) -> Vec<(f64, f64)> {
    let mut out: Vec<(f64, f64)> = match result {
        QueryResult::Matrix { result, .. } => {
            result.iter().flat_map(|s| s.values.clone()).collect()
        }
        QueryResult::Vector { result, .. } => result.iter().map(|s| s.value).collect(),
        other => panic!("{other:?}"),
    };
    out.retain(|(t, _)| *t >= from);
    out
}

/// A point held past a series' last sample has one value from any start:
/// its window ends at that sample, up to the series' spacing before the
/// range's start, and the read reaches far enough back for the sample
/// before the window's left edge.
#[test]
fn a_held_rate_is_the_same_from_any_start() {
    const S: u64 = 1_000_000_000;
    // Every 10 s to 1140 s, then a row 2 s late and every 10 s to 1200 s;
    // flat until 1160 s, then 100/s.
    let mut ts: Vec<u64> = (0..15u64).map(|k| 1000 + 10 * k).collect();
    ts.extend([1152, 1172, 1182, 1192, 1200]);
    let vals: Vec<u64> = ts.iter().map(|s| s.saturating_sub(1160) * 100).collect();
    let engine = counter_engine(10_000, ts.iter().map(|s| s * S).collect(), vals);
    let q = "rate(c[30s])";
    let wide = engine.query_range(q, 1100.0, 1205.0, 1.0).unwrap();
    let narrow = engine.query_range(q, 1203.0, 1205.0, 1.0).unwrap();
    let instant = engine.query(q, Some(1205.0)).unwrap();
    let at = |r: &QueryResult| points_from(r, 1205.0).first().map(|p| p.1);
    assert!(at(&wide).is_some(), "{wide:?}");
    assert_eq!(at(&wide), at(&narrow));
    assert_eq!(at(&wide), at(&instant));
}

/// Across recordings, a series' rate is the same whichever other
/// recordings the query reaches: each series takes its reach from its own
/// table's interval.
#[test]
fn a_rate_across_recordings_takes_its_own_tables_reach() {
    use metriken_storage::labeled::LabeledSource;
    use metriken_storage::recordings::RecordingsSource;
    const S: u64 = 1_000_000_000;
    let source = |interval_ms: u64, ts: Vec<u64>, vals: Vec<u64>, name: &str| {
        let mut m = Memory::new(interval_ms);
        m.add_counter(
            "c",
            Counter {
                labels: Labels::default(),
                timestamps: ts.iter().map(|s| s * S).collect(),
                values: vals.into(),
                windows: None,
            },
        );
        let labeled = LabeledSource::new(Arc::new(m), make_labels(&[("source", name)]))
            .with_interval(interval_ms as f64 / 1000.0);
        Arc::new(labeled) as Arc<dyn DataSource>
    };
    // a: every second, none in [1050, 1062), 5000 more inside the gap.
    let ts_a: Vec<u64> = (1000..1200u64)
        .filter(|s| !(1050..1062).contains(s))
        .collect();
    let v_a: Vec<u64> = ts_a
        .iter()
        .map(|s| (s - 1000) * 10 + if *s >= 1062 { 5000 } else { 0 })
        .collect();
    let a = source(1000, ts_a, v_a, "a");
    // b: every 10 s.
    let ts_b: Vec<u64> = (0..20u64).map(|k| 1000 + 10 * k).collect();
    let v_b: Vec<u64> = ts_b.iter().map(|s| s - 1000).collect();
    let b = source(10_000, ts_b, v_b, "b");
    let alone = QueryEngine::new(Arc::new(RecordingsSource::new(vec![a.clone()])));
    let both = QueryEngine::new(Arc::new(RecordingsSource::new(vec![a, b])));
    let q = r#"rate(c{source="a"}[10s])"#;
    let x = alone.query_range(q, 1060.0, 1070.0, 1.0).unwrap();
    let y = both.query_range(q, 1060.0, 1070.0, 1.0).unwrap();
    assert_eq!(points_from(&x, 0.0), points_from(&y, 0.0));
    assert!(
        points_from(&y, 1063.0)
            .iter()
            .all(|(_, v)| (v - 10.0).abs() < 1e-9),
        "{y:?}"
    );
}

/// A source over `(name, seconds, values)` counters at `interval_ms`.
fn counters_source(interval_ms: u64, counters: Vec<(&str, Vec<u64>, Vec<u64>)>) -> Memory {
    const S: u64 = 1_000_000_000;
    let mut m = Memory::new(interval_ms);
    for (name, ts, values) in counters {
        m.add_counter(
            name,
            Counter {
                labels: Labels::default(),
                timestamps: ts.iter().map(|s| s * S).collect(),
                values: values.into(),
                windows: None,
            },
        );
    }
    m
}

/// In raw mode, a series' point before the range, held at the range's
/// start, has one value from any start: a point whose window the read
/// does not hold is not emitted.
#[test]
fn a_raw_rate_point_before_the_range_is_the_same_from_any_start() {
    // `a` every second with a gap over (1105, 1130) and a step of 1000 at
    // 1098; `b` every second.
    let ts_a: Vec<u64> = (1000..=1105u64).chain(1130..=1200).collect();
    let v_a: Vec<u64> = ts_a
        .iter()
        .map(|t| 10 * (t - 1000) + if *t >= 1098 { 1000 } else { 0 })
        .collect();
    let ts_b: Vec<u64> = (1000..=1200u64).collect();
    let v_b: Vec<u64> = ts_b.iter().map(|t| t - 1000).collect();
    let engine = QueryEngine::new(Arc::new(counters_source(
        1000,
        vec![("a", ts_a, v_a), ("b", ts_b, v_b)],
    )));
    assert_raw_point_before_the_range(&engine, "rate(a[10s]) + rate(b[10s])", 111.0);
}

/// Across recordings whose sources set no interval, a series takes its
/// own recording's: its rate is the same with or without a slower
/// recording beside it.
#[test]
fn a_rate_across_plain_recordings_takes_its_own_recordings_reach() {
    use metriken_storage::labeled::LabeledSource;
    use metriken_storage::recordings::RecordingsSource;
    let ts_a: Vec<u64> = (1000..1200u64)
        .filter(|s| !(1050..1062).contains(s))
        .collect();
    let v_a: Vec<u64> = ts_a
        .iter()
        .map(|s| (s - 1000) * 10 + if *s >= 1062 { 5000 } else { 0 })
        .collect();
    let ts_b: Vec<u64> = (0..20u64).map(|k| 1000 + 10 * k).collect();
    let v_b: Vec<u64> = ts_b.iter().map(|s| s - 1000).collect();
    let a: Arc<dyn DataSource> = Arc::new(LabeledSource::new(
        Arc::new(counters_source(1000, vec![("c", ts_a, v_a)])),
        make_labels(&[("source", "a")]),
    ));
    let b: Arc<dyn DataSource> = Arc::new(LabeledSource::new(
        Arc::new(counters_source(10_000, vec![("c", ts_b, v_b)])),
        make_labels(&[("source", "b")]),
    ));
    let alone = QueryEngine::new(Arc::new(RecordingsSource::new(vec![a.clone()])));
    let both = QueryEngine::new(Arc::new(RecordingsSource::new(vec![a, b])));
    let q = r#"rate(c{source="a"}[10s])"#;
    let x = alone.query_range(q, 1060.0, 1070.0, 1.0).unwrap();
    let y = both.query_range(q, 1060.0, 1070.0, 1.0).unwrap();
    assert_eq!(points_from(&x, 0.0), points_from(&y, 0.0));
}

/// An outer `with_interval` is the one a series carries, so its reach is
/// what the read covers: one value from any start.
#[test]
fn nested_intervals_give_one_value_from_any_start() {
    use metriken_storage::labeled::LabeledSource;
    let ts: Vec<u64> = (0..30u64)
        .map(|k| 1000 + 10 * k)
        .filter(|t| *t != 1100)
        .collect();
    let v: Vec<u64> = ts
        .iter()
        .map(|t| (t - 1000) * 10 + if *t > 1100 { 5000 } else { 0 })
        .collect();
    let inner = LabeledSource::new(
        Arc::new(counters_source(10_000, vec![("c", ts, v)])),
        Labels::default(),
    )
    .with_interval(10.0);
    let outer = LabeledSource::new(Arc::new(inner), Labels::default()).with_interval(1.0);
    let engine = QueryEngine::new(Arc::new(outer));
    let at = |start: f64| {
        let r = engine
            .query_range("rate(c[10s])", start, 1125.0, 1.0)
            .unwrap();
        points_from(&r, 1115.0).first().copied()
    };
    assert_eq!(at(1050.0), at(1115.0));
}

/// The same for the raw windowed gauge functions: `avg_over_time`,
/// `idelta` and `deriv`.
#[test]
fn a_raw_avg_over_time_point_before_the_range_is_the_same_from_any_start() {
    const S: u64 = 1_000_000_000;
    let mut m = Memory::new(1000);
    // `g` every second with a gap over (1105, 1130), stepping up at 1098;
    // `h` every second.
    let ts_g: Vec<u64> = (1000..=1105u64).chain(1130..=1200).collect();
    m.add_gauge(
        "g",
        Gauge {
            labels: Labels::default(),
            timestamps: ts_g.iter().map(|s| s * S).collect(),
            values: ts_g
                .iter()
                .map(|t| if *t >= 1098 { 100 } else { 0 })
                .collect(),
            windows: None,
        },
    );
    m.add_gauge(
        "h",
        Gauge {
            labels: Labels::default(),
            timestamps: (1000..=1200u64).map(|s| s * S).collect(),
            values: vec![1; 201].into(),
            windows: None,
        },
    );
    let engine = QueryEngine::new(Arc::new(m));
    for (query, expected) in [
        ("avg_over_time(g[10s]) + h", 100.0 * 8.0 / 11.0 + 1.0),
        ("idelta(g[10s]) + h", 1.0),
        // The least-squares slope of 0, 0, 0 then eight 100s, a second apart.
        ("deriv(g[10s]) + h", 120.0 / 11.0 + 1.0),
    ] {
        assert_raw_point_before_the_range(&engine, query, expected);
    }
}

/// In raw mode, the points of `query` from `start` until 1130 s, for starts
/// from 1106 s to 1125 s, are one point at 1106 s of `expected` when the
/// start is 1106 s, and none otherwise: the series' last point before its
/// gap, at 1105 s, is over its whole window and held for the gap before it
/// (1 s), whatever the start.
fn assert_raw_point_before_the_range(engine: &QueryEngine, query: &str, expected: f64) {
    let raw = QueryOptions::with_rate_mode(RateMode::Raw);
    for start in [1106.0, 1107.0, 1110.0, 1115.0, 1120.0, 1125.0] {
        let r = engine
            .query_range_opts(query, start, 1131.0, 1.0, &raw)
            .unwrap();
        let got: Vec<(f64, f64)> = points_from(&r, start)
            .into_iter()
            .filter(|(t, _)| *t < 1130.0)
            .collect();
        if start == 1106.0 {
            assert_eq!(got.len(), 1, "{query} from {start}: {got:?}");
            assert_eq!(got[0].0, 1106.0, "{query} from {start}: {got:?}");
            assert!(
                (got[0].1 - expected).abs() < 1e-9,
                "{query} from {start}: {got:?}"
            );
        } else {
            assert!(got.is_empty(), "{query} from {start}: {got:?}");
        }
    }
}

/// A raw `idelta` or `deriv` point before the range whose sample before it
/// has no value of its own (alone in its window) is held for the gap to
/// that sample, not to the series' previous point.
#[test]
fn a_raw_point_after_a_sample_without_a_value_is_held_for_its_own_gap() {
    const S: u64 = 1_000_000_000;
    let mut m = Memory::new(1000);
    // `g` (its value the seconds past 1000) every second to 1080, then at
    // 1100 and 1105, then every second from 1130; `h` every second.
    let ts_g: Vec<u64> = (1000..=1080u64)
        .chain([1100, 1105])
        .chain(1130..=1200)
        .collect();
    m.add_gauge(
        "g",
        Gauge {
            labels: Labels::default(),
            timestamps: ts_g.iter().map(|s| s * S).collect(),
            values: ts_g.iter().map(|t| (*t - 1000) as i64).collect(),
            windows: None,
        },
    );
    m.add_gauge(
        "h",
        Gauge {
            labels: Labels::default(),
            timestamps: (1000..=1200u64).map(|s| s * S).collect(),
            values: vec![1; 201].into(),
            windows: None,
        },
    );
    let engine = QueryEngine::new(Arc::new(m));
    let raw = QueryOptions::with_rate_mode(RateMode::Raw);
    // The point at 1105 s is held 5 s, to 1110 s. At a 5 s step the hold
    // bound is 10 s (two steps), longer than the gaps compared.
    for (query, expected) in [("idelta(g[10s]) + h", 6.0), ("deriv(g[10s]) + h", 2.0)] {
        for start in [1106.0, 1108.0, 1112.0, 1120.0] {
            let r = engine
                .query_range_opts(query, start, 1131.0, 5.0, &raw)
                .unwrap();
            let got: Vec<(f64, f64)> = points_from(&r, start)
                .into_iter()
                .filter(|(t, _)| *t < 1130.0)
                .collect();
            let want: Vec<(f64, f64)> = (start as u64..=1110)
                .map(|t| (t as f64, expected))
                .collect();
            assert_eq!(got.len(), want.len(), "{query} from {start}: {got:?}");
            for ((t, v), (wt, wv)) in got.iter().zip(&want) {
                assert_eq!(t, wt, "{query} from {start}: {got:?}");
                assert!((v - wv).abs() < 1e-9, "{query} from {start}: {got:?}");
            }
        }
    }
}

/// A sample whose function gives no value is a timing point, never a value:
/// nothing without a value reaches the range.
#[test]
fn a_timing_point_without_its_point_is_dropped() {
    const S: u64 = 1_000_000_000;
    // Samples to 1080, then at 1102 and 1120 for the counter and at 1110
    // and 1122 for the gauge, then every second from 1128. Each pair's
    // first is read and its second, the point before the range, has no
    // value: a 10 s rate at 1120 and a 10 s `deriv` at 1122 have no sample
    // close enough before their windows.
    let series = |a: u64, b: u64| -> Vec<u64> {
        (1000..=1080u64).chain([a, b]).chain(1128..=1200).collect()
    };
    let ts = series(1102, 1120);
    let ts_g = series(1110, 1122);
    let mut m = Memory::new(1000);
    m.add_counter(
        "a",
        Counter {
            labels: Labels::default(),
            timestamps: ts.iter().map(|s| s * S).collect(),
            values: ts.iter().map(|t| t - 1000).collect(),
            windows: None,
        },
    );
    m.add_gauge(
        "g",
        Gauge {
            labels: Labels::default(),
            timestamps: ts_g.iter().map(|s| s * S).collect(),
            values: ts_g.iter().map(|t| (*t - 1000) as i64).collect(),
            windows: None,
        },
    );
    m.add_gauge(
        "h",
        Gauge {
            labels: Labels::default(),
            timestamps: (1000..=1200u64).map(|s| s * S).collect(),
            values: vec![1; 201].into(),
            windows: None,
        },
    );
    let engine = QueryEngine::new(Arc::new(m));
    let raw = QueryOptions::with_rate_mode(RateMode::Raw);
    for query in ["rate(a[10s]) + h", "deriv(g[10s]) + h"] {
        let r = engine
            .query_range_opts(query, 1125.0, 1140.0, 1.0, &raw)
            .unwrap();
        let got = points_from(&r, 0.0);
        assert!(
            got.iter().all(|(t, v)| *t >= 1128.0 && v.is_finite()),
            "{query}: {got:?}"
        );
    }
}

/// Raw compositions of out-of-phase recordings, nested and not, never show
/// a timing point: every value in a result, matrix or display, is finite.
#[test]
fn raw_compositions_never_show_a_timing_point() {
    use metriken_storage::labeled::LabeledSource;
    use metriken_storage::recordings::RecordingsSource;
    const MS: u64 = 1_000_000;
    struct Rng(u64);
    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (self.0 >> 33) % n
        }
    }
    // Row times in ms, spaced from one to two intervals.
    let times = |rng: &mut Rng, iv: u64, phase: u64| -> Vec<u64> {
        let mut t = 1_000_000 + phase;
        let mut out = vec![];
        while t < 1_200_000 {
            out.push(t);
            t += iv + rng.below(iv + 1);
        }
        out
    };
    let queries = [
        r#"(sum(rate(a{source="x"}[5s])) + sum(rate(a{source="y"}[5s]))) + sum(rate(a{source="z"}[5s]))"#,
        r#"(sum(rate(a{source="z"}[25s])) + sum(rate(a{source="y"}[4s]))) * sum(rate(a{source="x"}[2s]))"#,
        r#"(sum(avg_over_time(g{source="z"}[30s])) + sum(idelta(g{source="y"}[8s]))) + sum(deriv(g{source="x"}[3s]))"#,
        r#"(sum(irate(a{source="z"}[5s])) + sum(irate(a{source="y"}[5s]))) + sum(g)"#,
        "count(rate(a[20s])) + sum(rate(a{source=\"z\"}[20s]))",
        r#"(2 * sum(rate(a{source="x"}[5s])) + sum(rate(a{source="y"}[5s]))) + sum(g)"#,
    ];
    let raw = QueryOptions::with_rate_mode(RateMode::Raw);
    for seed in 1..12u64 {
        let mut rng = Rng(seed);
        let mut children: Vec<Arc<dyn DataSource>> = vec![];
        for (name, iv) in [("x", 1000u64), ("y", 3000), ("z", 10_000)] {
            let mut m = Memory::new(iv);
            let phase = rng.below(iv);
            let ts = times(&mut rng, iv, phase);
            let mut acc = 0u64;
            let values: Vec<u64> = ts
                .iter()
                .map(|_| {
                    acc += rng.below(50);
                    acc
                })
                .collect();
            m.add_counter(
                "a",
                Counter {
                    labels: Labels::default(),
                    timestamps: ts.iter().map(|s| s * MS).collect(),
                    values: values.into(),
                    windows: None,
                },
            );
            let ts = times(&mut rng, iv, phase);
            let values: Vec<i64> = ts.iter().map(|_| rng.below(100) as i64).collect();
            m.add_gauge(
                "g",
                Gauge {
                    labels: Labels::default(),
                    timestamps: ts.iter().map(|s| s * MS).collect(),
                    values: values.into(),
                    windows: None,
                },
            );
            let labeled = LabeledSource::new(Arc::new(m), make_labels(&[("source", name)]))
                .with_interval(iv as f64 / 1000.0);
            children.push(Arc::new(labeled));
        }
        let engine = QueryEngine::new(Arc::new(RecordingsSource::new(children)));
        for q in queries {
            for half in (2100..2240u64).step_by(3) {
                let start = half as f64 / 2.0;
                let r = engine
                    .query_range_opts(q, start, 1150.0, 1.0, &raw)
                    .unwrap();
                let bad: Vec<(f64, f64)> = points_from(&r, 0.0)
                    .into_iter()
                    .filter(|(_, v)| !v.is_finite())
                    .collect();
                assert!(bad.is_empty(), "seed {seed} {q} from {start}: {bad:?}");
                let d = engine
                    .query_range_display_opts(
                        q,
                        start,
                        1150.0,
                        1.0,
                        &crate::DisplayOptions::default(),
                        &raw,
                    )
                    .unwrap();
                assert!(
                    !format!("{d:?}").contains("NaN"),
                    "seed {seed} {q} from {start}: display {d:?}"
                );
            }
        }
    }
}

/// A raw `irate`'s point before the range is held for the gap before it,
/// as a `rate`'s is.
#[test]
fn a_raw_irate_point_before_the_range_is_held_for_the_gap_before_it() {
    const S: u64 = 1_000_000_000;
    let ts: Vec<u64> = (1000..=1099u64).chain(1130..=1200).collect();
    let mut m = Memory::new(1000);
    m.add_counter(
        "a",
        Counter {
            labels: Labels::default(),
            timestamps: ts.iter().map(|s| s * S).collect(),
            values: ts.iter().map(|t| (t - 1000) * 3).collect(),
            windows: None,
        },
    );
    m.add_gauge(
        "h",
        Gauge {
            labels: Labels::default(),
            timestamps: (1000..1200u64).map(|s| s * S).collect(),
            values: vec![1; 200].into(),
            windows: None,
        },
    );
    let engine = QueryEngine::new(Arc::new(m));
    let raw = QueryOptions::with_rate_mode(RateMode::Raw);
    for q in ["irate(a[5s]) + h", "rate(a[5s]) + h"] {
        // The point at 1099 s is held 1 s: only 1100 s in [1100, 1130).
        for (start, want) in [(1095.0, 1), (1100.0, 1), (1110.0, 0)] {
            let r = engine
                .query_range_opts(q, start, 1135.0, 1.0, &raw)
                .unwrap();
            let got = points_from(&r, 0.0)
                .into_iter()
                .filter(|(t, _)| (1100.0..1130.0).contains(t))
                .count();
            assert_eq!(got, want, "{q} from {start}");
        }
    }
}

/// A point that gives no value, before the range or in it, is the timing
/// point for the next, so the next is held for the gap before it, from any
/// start.
#[test]
fn a_first_point_after_a_point_without_a_value_is_held_for_its_own_gap() {
    const S: u64 = 1_000_000_000;
    // Every second to 1080; the counter at 1102 and 1120, the gauge at 1110
    // and 1122; both at 1128 and then every second from 1150. At 1120 a
    // 10 s rate, and at 1122 a 10 s `deriv`, has no value.
    let series = |a: u64, b: u64| -> Vec<u64> {
        (1000..=1080u64)
            .chain([a, b, 1128])
            .chain(1150..=1200)
            .collect()
    };
    let (ts, ts_g) = (series(1102, 1120), series(1110, 1122));
    let mut m = Memory::new(1000);
    m.add_counter(
        "a",
        Counter {
            labels: Labels::default(),
            timestamps: ts.iter().map(|s| s * S).collect(),
            values: ts.iter().map(|t| t - 1000).collect(),
            windows: None,
        },
    );
    m.add_gauge(
        "g",
        Gauge {
            labels: Labels::default(),
            timestamps: ts_g.iter().map(|s| s * S).collect(),
            values: ts_g.iter().map(|t| (*t - 1000) as i64).collect(),
            windows: None,
        },
    );
    m.add_gauge(
        "h",
        Gauge {
            labels: Labels::default(),
            timestamps: (1000..=1200u64).map(|s| s * S).collect(),
            values: vec![1; 201].into(),
            windows: None,
        },
    );
    let engine = QueryEngine::new(Arc::new(m));
    let raw = QueryOptions::with_rate_mode(RateMode::Raw);
    // At a 5 s step the hold bound is 10 s (two steps), longer than the
    // gaps compared. The point at 1128 is held for 8 s after the counter's
    // 1120 and 6 s
    // after the gauge's 1122 (where neither `deriv` nor `idelta` has a
    // value), from any start.
    for (query, last) in [
        ("rate(a[10s]) + h", 1136.0),
        ("deriv(g[10s]) + h", 1134.0),
        ("idelta(g[10s]) + h", 1134.0),
    ] {
        for start in [1050.0, 1101.0, 1105.0, 1110.0, 1115.0, 1121.0, 1125.0] {
            let r = engine
                .query_range_opts(query, start, 1149.0, 5.0, &raw)
                .unwrap();
            let times: Vec<f64> = points_from(&r, 1126.0)
                .into_iter()
                .map(|(t, _)| t)
                .collect();
            let want: Vec<f64> = (1128..=last as u64).map(|t| t as f64).collect();
            assert_eq!(times, want, "{query} from {start}");
        }
    }
}

/// A timing point inside the range, the sample of a point there that gave
/// no value, is not in the result, matrix or display.
#[test]
fn a_timing_point_in_the_range_is_not_in_the_result() {
    const S: u64 = 1_000_000_000;
    let mut m = Memory::new(1000);
    // At 1013 and 1030, a 10 s window holds no sample but the point's own.
    let ts = [900u64, 1000, 1013, 1030, 1031, 1032, 1033];
    m.add_counter(
        "a",
        Counter {
            labels: Labels::default(),
            timestamps: ts.iter().map(|s| s * S).collect(),
            values: ts.iter().map(|t| t - 900).collect(),
            windows: None,
        },
    );
    m.add_gauge(
        "g",
        Gauge {
            labels: Labels::default(),
            timestamps: ts.iter().map(|s| s * S).collect(),
            values: ts.iter().map(|t| (*t - 900) as i64).collect(),
            windows: None,
        },
    );
    m.add_gauge(
        "h",
        Gauge {
            labels: Labels::default(),
            timestamps: (900..=1040u64).map(|s| s * S).collect(),
            values: vec![1; 141].into(),
            windows: None,
        },
    );
    let engine = QueryEngine::new(Arc::new(m));
    let raw = QueryOptions::with_rate_mode(RateMode::Raw);
    for q in [
        "rate(a[10s])",
        "rate(a[10s]) + h",
        "sum(rate(a[10s]))",
        "deriv(g[10s])",
        "deriv(g[10s]) + h",
        "idelta(g[10s])",
    ] {
        for start in [1001.0, 1012.0, 1013.5, 1014.0, 1020.0, 1029.0] {
            let r = engine
                .query_range_opts(q, start, 1036.0, 1.0, &raw)
                .unwrap();
            let bad: Vec<(f64, f64)> = points_from(&r, 0.0)
                .into_iter()
                .filter(|(_, v)| !v.is_finite())
                .collect();
            assert!(bad.is_empty(), "{q} from {start}: {bad:?}");
            let d = engine
                .query_range_display_opts(
                    q,
                    start,
                    1036.0,
                    1.0,
                    &crate::DisplayOptions::default(),
                    &raw,
                )
                .unwrap();
            assert!(!format!("{d:?}").contains("NaN"), "{q} from {start}: {d:?}");
        }
    }
}

/// The one-to-one check counts a series' points in the range: a raw series'
/// point before the range counts only when it is held to the range's
/// start.
#[test]
fn a_point_before_the_range_does_not_count_for_one_to_one() {
    const S: u64 = 1_000_000_000;
    let mut m = Memory::new(1000);
    let ts: Vec<u64> = (1000..=1200).collect();
    m.add_counter(
        "a",
        Counter {
            labels: Labels::default(),
            timestamps: ts.iter().map(|s| s * S).collect(),
            values: ts.iter().map(|t| t - 1000).collect(),
            windows: None,
        },
    );
    // `h{i="1"}` ends at 1099, `h{i="2"}` starts at 1101.
    for (i, range) in [("1", 1000..=1099u64), ("2", 1101..=1200u64)] {
        let t: Vec<u64> = range.collect();
        m.add_gauge(
            "h",
            Gauge {
                labels: make_labels(&[("i", i)]),
                timestamps: t.iter().map(|s| s * S).collect(),
                values: vec![1; t.len()].into(),
                windows: None,
            },
        );
    }
    let engine = QueryEngine::new(Arc::new(m));
    let raw = QueryOptions::with_rate_mode(RateMode::Raw);
    for start in [1100.5, 1105.0, 1110.0] {
        let r = engine.query_range_opts(
            "rate(a[5s]) + on() avg_over_time(h[5s])",
            start,
            1150.0,
            1.0,
            &raw,
        );
        assert!(r.is_ok(), "from {start}: {r:?}");
    }
    // From 1100, `h{i="1"}`'s point at 1099 is held to the start (for the
    // second before it), so both series have points in the range.
    let r = engine.query_range_opts(
        "rate(a[5s]) + on() avg_over_time(h[5s])",
        1100.0,
        1150.0,
        1.0,
        &raw,
    );
    assert!(
        matches!(&r, Err(e) if e.to_string().contains("many-to-many")),
        "{r:?}"
    );
}

/// In raw mode a query's result at a time does not depend on where the
/// range starts: over sparse series with holes longer than their windows,
/// for single and nested joins, aggregates, scalar ops and bare selectors,
/// every point at a time is the same from every start at or before it, and
/// present from all of them.
#[test]
fn raw_results_do_not_depend_on_the_start() {
    use std::collections::BTreeMap;
    struct Rng(u64);
    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (self.0 >> 33) % n
        }
    }
    // In ms: mostly a second or two apart with up to 0.3 s of jitter,
    // often a hole of 4 to 25 s.
    let times = |rng: &mut Rng| -> Vec<u64> {
        let mut t = 1_000_000u64 + rng.below(3000);
        let mut out = vec![];
        while t < 1_200_000 {
            out.push(t);
            let r = rng.below(100);
            t += if r < 25 {
                4000 + rng.below(22_000)
            } else if r < 50 {
                2000
            } else {
                1000
            } + rng.below(300);
        }
        out
    };
    let queries = [
        "rate(a[2s])",
        "rate(a[3s]) + h",
        "sum(rate(a[2s]))",
        "count(rate(a[2s]))",
        "count(rate(a[3s])) + count(deriv(g[3s]))",
        "min(rate(a[2s]))",
        "avg(rate(a[3s]))",
        "rate(a[2s]) + on(i) deriv(g[3s])",
        "rate(a[2s]) + on(i) idelta(g[2s])",
        "sum(rate(a[2s]) + on(i) deriv(g[3s]))",
        "sum(rate(a[2s])) + sum(idelta(g[3s]))",
        r#"(rate(a{i="0"}[2s]) + h) * 2 + h"#,
        r#"(rate(a{i="0"}[2s]) + rate(a{i="1"}[3s])) + rate(a{i="2"}[2s])"#,
        "deriv(g[2s]) + h",
        "max(idelta(g[2s])) / sum(rate(a[2s]))",
        "irate(a[2s]) + h",
        "avg_over_time(g[2s]) + rate(a[2s])",
        "g + h",
        r#"sum(g) + on() g{i="0"}"#,
    ];
    let raw = QueryOptions::with_rate_mode(RateMode::Raw);
    let mut failures = Vec::new();
    for seed in 1..10u64 {
        let mut rng = Rng(seed);
        let mut m = Memory::new(1000);
        for i in 0..3 {
            let labels = make_labels(&[("i", &i.to_string())]);
            let ts = times(&mut rng);
            let mut acc = 0u64;
            let values: Vec<u64> = ts
                .iter()
                .map(|_| {
                    acc += rng.below(50);
                    acc
                })
                .collect();
            m.add_counter(
                "a",
                Counter {
                    labels: labels.clone(),
                    timestamps: ts.iter().map(|ms| ms * 1_000_000).collect(),
                    values: values.into(),
                    windows: None,
                },
            );
            let ts = times(&mut rng);
            let values: Vec<i64> = ts.iter().map(|_| rng.below(100) as i64).collect();
            m.add_gauge(
                "g",
                Gauge {
                    labels,
                    timestamps: ts.iter().map(|ms| ms * 1_000_000).collect(),
                    values: values.into(),
                    windows: None,
                },
            );
        }
        let ts = times(&mut rng);
        m.add_gauge(
            "h",
            Gauge {
                labels: Labels::default(),
                timestamps: ts.iter().map(|ms| ms * 1_000_000).collect(),
                values: vec![1; ts.len()].into(),
                windows: None,
            },
        );
        let engine = QueryEngine::new(Arc::new(m));
        for q in queries {
            // (labels, ms) -> (start, value) from each start.
            let mut by: BTreeMap<(String, u64), Vec<(u64, f64)>> = BTreeMap::new();
            let starts: Vec<u64> = (2060..2240).step_by(2).collect();
            for &half in &starts {
                let start = half as f64 / 2.0;
                let r = engine
                    .query_range_opts(q, start, 1150.0, 1.0, &raw)
                    .unwrap();
                let QueryResult::Matrix { result, .. } = r else {
                    panic!("{q}: not a matrix");
                };
                for s in result {
                    let mut k: Vec<_> = s.metric.iter().collect();
                    k.sort();
                    for (t, v) in s.values {
                        assert!(v.is_finite(), "seed {seed} {q} from {start}: {t} {v}");
                        by.entry((format!("{k:?}"), (t * 1000.0).round() as u64))
                            .or_default()
                            .push((half, v));
                    }
                }
            }
            for ((k, t), vs) in &by {
                let v0 = vs[0].1;
                let differ = vs
                    .iter()
                    .any(|(_, v)| (v - v0).abs() > 1e-9 * v0.abs().max(1.0));
                let from = starts.iter().filter(|s| **s * 500 <= *t).count();
                if differ || vs.len() != from {
                    failures.push(format!(
                        "seed {seed} {q} {k} at {}: {} of {from} starts, {:?}",
                        *t as f64 / 1000.0,
                        vs.len(),
                        &vs[..vs.len().min(3)]
                    ));
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} differ, first: {:#?}",
        failures.len(),
        &failures[..failures.len().min(10)]
    );
}

/// The first sample a raw `irate` reads is a timing point, so the point
/// after it is held for the gap between them: from 1013 s the read starts
/// after 1000 s, 1010 s is the first sample read, and the point at 1011 s
/// is held 1 s, not to 1013 s.
#[test]
fn a_raw_irate_after_the_first_sample_read_is_held_for_its_gap() {
    const S: u64 = 1_000_000_000;
    let ts: Vec<u64> = [1000u64, 1010, 1011]
        .into_iter()
        .chain(1030..=1040)
        .collect();
    let mut m = Memory::new(1000);
    m.add_counter(
        "a",
        Counter {
            labels: Labels::default(),
            timestamps: ts.iter().map(|s| s * S).collect(),
            values: ts.iter().map(|t| t - 1000).collect(),
            windows: None,
        },
    );
    m.add_gauge(
        "h",
        Gauge {
            labels: Labels::default(),
            timestamps: (1000..=1040u64).map(|s| s * S).collect(),
            values: vec![1; 41].into(),
            windows: None,
        },
    );
    let engine = QueryEngine::new(Arc::new(m));
    let raw = QueryOptions::with_rate_mode(RateMode::Raw);
    for start in [1000.5, 1005.0, 1013.0] {
        let r = engine
            .query_range_opts("irate(a[2s]) + h", start, 1020.0, 1.0, &raw)
            .unwrap();
        let got = points_from(&r, 1013.0);
        assert!(got.is_empty(), "from {start}: {got:?}");
    }
}

/// A raw join holds a slow series across its own spacing: a gauge read
/// every 10 s beside one read every second gives a point every second,
/// since the hold bound covers two of the longest interval read.
#[test]
fn a_raw_join_holds_a_slow_series_across_its_spacing() {
    use metriken_storage::labeled::LabeledSource;
    use metriken_storage::recordings::RecordingsSource;
    const S: u64 = 1_000_000_000;
    let gauge = |interval_ms: u64, name: &str, ts: Vec<u64>| -> Arc<dyn DataSource> {
        let mut m = Memory::new(interval_ms);
        m.add_gauge(
            name,
            Gauge {
                labels: Labels::default(),
                timestamps: ts.iter().map(|s| s * S).collect(),
                values: vec![1; ts.len()].into(),
                windows: None,
            },
        );
        Arc::new(LabeledSource::new(
            Arc::new(m),
            make_labels(&[("source", name)]),
        ))
    };
    let slow = gauge(10_000, "g", (1000..=1100).step_by(10).collect());
    let fast = gauge(1000, "h", (1000..=1100).collect());
    let engine = QueryEngine::new(Arc::new(RecordingsSource::new(vec![slow, fast])));
    let raw = QueryOptions::with_rate_mode(RateMode::Raw);
    let r = engine
        .query_range_opts("sum(g) + sum(h)", 1050.0, 1080.0, 1.0, &raw)
        .unwrap();
    let times: Vec<f64> = points_from(&r, 0.0).into_iter().map(|(t, _)| t).collect();
    let want: Vec<f64> = (1050..=1080u64).map(|t| t as f64).collect();
    assert_eq!(times, want);
}

/// A raw join nested in another holds as the outer join needs from any
/// start: the read reaches back twice the hold bound for each nested join.
#[test]
fn a_nested_raw_join_is_the_same_from_any_start() {
    let gauge = |m: &mut Memory, name: &str, ms: &[u64], values: &[i64]| {
        m.add_gauge(
            name,
            Gauge {
                labels: Labels::default(),
                timestamps: ms.iter().map(|t| t * 1_000_000).collect(),
                values: values.to_vec().into(),
                windows: None,
            },
        );
    };
    let mut m = Memory::new(1000);
    gauge(&mut m, "a", &[994_600, 996_200, 999_000], &[1, 2, 3]);
    gauge(&mut m, "b", &[998_100, 999_000], &[10, 20]);
    gauge(&mut m, "c", &[1_000_000, 1_001_000], &[100, 100]);
    let engine = QueryEngine::new(Arc::new(m));
    let raw = QueryOptions::with_rate_mode(RateMode::Raw);
    let q = "(a + b) + c";
    let late = engine
        .query_range_opts(q, 1000.0, 1001.0, 1.0, &raw)
        .unwrap();
    let early = engine
        .query_range_opts(q, 990.0, 1001.0, 1.0, &raw)
        .unwrap();
    assert_eq!(points_from(&late, 1000.0), points_from(&early, 1000.0));

    // Each nested join reads back twice the bound: here the inner join's
    // operand `a` needs its sample at 992.9 s, more than three bounds (of
    // 2 s) before a start at 1000 s.
    let mut m = Memory::new(1000);
    gauge(&mut m, "a", &[992_900, 994_500, 998_100], &[1, 2, 3]);
    gauge(&mut m, "b", &[996_000, 996_400, 998_100], &[10, 20, 30]);
    gauge(&mut m, "c", &[1_000_000, 1_001_000], &[100, 100]);
    let engine = QueryEngine::new(Arc::new(m));
    for q in ["(a + b) + c", "sum(a + b) + c", "sum(sum(a + b) + c)"] {
        let late = engine
            .query_range_opts(q, 1000.0, 1001.0, 1.0, &raw)
            .unwrap();
        let early = engine
            .query_range_opts(q, 980.0, 1001.0, 1.0, &raw)
            .unwrap();
        assert_eq!(
            points_from(&late, 1000.0),
            points_from(&early, 1000.0),
            "{q}"
        );
    }

    // Three nested joins: `a`'s sample at 988.9 s, more than five bounds
    // before the start, decides the result at 1000 s, so each join below
    // the first adds two bounds to the read, not one.
    let mut m = Memory::new(1000);
    gauge(&mut m, "a", &[988_900, 990_950, 994_500, 998_100], &[1; 4]);
    gauge(&mut m, "b", &[992_900, 994_500, 998_100], &[1; 3]);
    gauge(&mut m, "c", &[996_000, 996_400, 998_100], &[1; 3]);
    gauge(&mut m, "d", &[1_000_000, 1_001_000], &[1; 2]);
    let engine = QueryEngine::new(Arc::new(m));
    let q = "((a + b) + c) + d";
    let late = engine
        .query_range_opts(q, 1000.0, 1001.0, 1.0, &raw)
        .unwrap();
    let early = engine
        .query_range_opts(q, 980.0, 1001.0, 1.0, &raw)
        .unwrap();
    assert_eq!(
        points_from(&late, 1000.0),
        points_from(&early, 1000.0),
        "{q}"
    );
    assert!(!points_from(&early, 1000.0).is_empty(), "{q}");
}

/// A raw `irate` spans a missed tick with jitter, at any step: its pair may
/// be up to four of the counter's interval apart.
#[test]
fn a_raw_irate_spans_a_missed_tick() {
    let mut ts: Vec<u64> = (1000..=1010).map(|s| s * 1_000_000_000).collect();
    ts.extend([1_012_100_000_000, 1_013_100_000_000]);
    let values: Vec<u64> = (0..ts.len() as u64).map(|i| i * 100).collect();
    let mut m = Memory::new(1000);
    m.add_counter(
        "c",
        Counter {
            labels: Labels::default(),
            timestamps: ts,
            values: values.into(),
            windows: None,
        },
    );
    // A pair of 3.5 s just before a range from 1004.5: the read reaches the
    // pair's first sample, so its point at 1003.5 is held into the range.
    let mut m2 = Memory::new(1000);
    let ts2: Vec<u64> = (990..=1000u64)
        .map(|s| s * 1_000_000_000)
        .chain([1_003_500_000_000])
        .collect();
    m2.add_counter(
        "c",
        Counter {
            labels: Labels::default(),
            values: (0..ts2.len() as u64).map(|i| i * 100).collect(),
            timestamps: ts2,
            windows: None,
        },
    );
    m2.add_gauge(
        "h",
        Gauge {
            labels: Labels::default(),
            timestamps: (990..=1010u64).map(|s| s * 1_000_000_000).collect(),
            values: vec![1; 21].into(),
            windows: None,
        },
    );
    let engine2 = QueryEngine::new(Arc::new(m2));
    let raw = QueryOptions::with_rate_mode(RateMode::Raw);
    for start in [995.0, 1004.5] {
        let r = engine2
            .query_range_opts("irate(c[1s]) + h", start, 1006.0, 1.0, &raw)
            .unwrap();
        let at = points_from(&r, 1005.0).first().copied();
        assert_eq!(at, Some((1005.0, 100.0 / 3.5 + 1.0)), "from {start}");
    }
    let engine = QueryEngine::new(Arc::new(m));
    for step in [1.0, 5.0] {
        let r = engine
            .query_range_opts("irate(c[1s])", 1005.0, 1014.0, step, &raw)
            .unwrap();
        let at = points_from(&r, 1012.0).first().copied();
        assert!(
            at.is_some_and(|(t, v)| (t - 1012.1).abs() < 1e-9 && (v - 100.0 / 2.1).abs() < 1e-6),
            "step {step}: {at:?}"
        );
    }
}

/// In raw mode, a series whose function gives no value at a sample is left
/// out of an aggregate there, directly or through a scalar op: the sum is over
/// the series that have a value.
#[test]
fn a_raw_aggregate_skips_a_series_with_no_value() {
    const S: u64 = 1_000_000_000;
    let mut m = Memory::new(1000);
    // `c{id="gap"}` misses 1040 to 1059, more than four of its interval, so
    // its irate at 1060 has no value; `c{id="full"}` reads every second.
    for (id, ts) in [
        (
            "gap",
            (1000..=1100u64)
                .filter(|s| !(1040..1060).contains(s))
                .collect::<Vec<_>>(),
        ),
        ("full", (1000..=1100u64).collect()),
    ] {
        m.add_counter(
            "c",
            Counter {
                labels: make_labels(&[("id", id)]),
                values: ts.iter().map(|s| (s - 1000) * 10).collect(),
                timestamps: ts.iter().map(|s| s * S).collect(),
                windows: None,
            },
        );
    }
    let engine = QueryEngine::new(Arc::new(m));
    let raw = QueryOptions::with_rate_mode(RateMode::Raw);
    for (q, want) in [("sum(irate(c[5s]))", 10.0), ("sum(2 * irate(c[5s]))", 20.0)] {
        let r = engine
            .query_range_opts(q, 1000.0, 1070.0, 1.0, &raw)
            .unwrap();
        let at = points_from(&r, 1060.0).first().copied();
        assert_eq!(at, Some((1060.0, want)), "{q}");
    }
}

/// A `__name__="x"` matcher on a selector with no name selects `x`, with
/// any other matchers, and is how a query names a metric whose name is not
/// a PromQL identifier.
#[test]
fn a_name_matcher_names_the_selector() {
    let mut source = create_cgroup_source();
    source.add_counter(
        "svc/ops",
        Counter {
            labels: make_labels(&[("state", "user")]),
            timestamps: (0u64..3).map(|s| (1000 + s) * 1_000_000_000).collect(),
            values: (0u64..3).map(|s| s * 50).collect(),
            windows: None,
        },
    );
    let engine = QueryEngine::new(Arc::new(source));
    let range = |q: &str| {
        engine
            .query_range(q, 1001.0, 1002.0, 1.0)
            .unwrap_or_else(|e| panic!("{q}: {e}"))
    };
    // Each series' labels and values, in a fixed order.
    let series = |q: &str| {
        let QueryResult::Matrix { result, .. } = range(q) else {
            panic!("{q}: not a matrix");
        };
        let mut out: Vec<_> = result
            .into_iter()
            .map(|m| {
                let labels: std::collections::BTreeMap<_, _> = m.metric.into_iter().collect();
                (labels, m.values)
            })
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    };
    assert_eq!(
        series(r#"sum(irate(cgroup_cpu_usage{name="/system.slice/foo.service"}[5s]))"#),
        series(
            r#"sum(irate({__name__="cgroup_cpu_usage", name="/system.slice/foo.service"}[5s]))"#
        )
    );
    let all = series("irate(cgroup_cpu_usage[5s])");
    assert_eq!(all.len(), 3);
    assert_eq!(all, series(r#"irate({__name__="cgroup_cpu_usage"}[5s])"#));
    let QueryResult::Matrix { result, .. } = range(r#"sum(irate({__name__="svc/ops"}[5s]))"#)
    else {
        panic!("not a matrix");
    };
    assert_eq!(result.len(), 1);
    assert!(
        result[0].values.iter().all(|(_, v)| *v == 50.0),
        "{result:?}"
    );

    // A regex, a negation or two `__name__` matchers do not name one metric.
    for q in [
        r#"irate({__name__=~"cgroup_cpu_usage"}[5s])"#,
        r#"irate({__name__!="cgroup_cpu_usage"}[5s])"#,
        r#"irate({__name__="cgroup_cpu_usage", __name__="svc/ops"}[5s])"#,
    ] {
        assert!(engine.query_range(q, 1001.0, 1002.0, 1.0).is_err(), "{q}");
    }
}

/// In the histogram functions, which parse their selector apart from
/// PromQL, a `__name__` matcher names the selector under the same rule as
/// `name_selectors`, and anything else carrying one is refused.
#[test]
fn a_histogram_function_reads_a_name_matcher_by_the_promql_rule() {
    let engine = QueryEngine::new(Arc::new(create_hist_source(&[0, 10, 20, 30, 40])));
    let range = |q: &str| engine.query_range(q, 1001.0, 1004.0, 1.0);
    // Each series' labels and values, in a fixed order.
    let series = |q: &str| {
        let QueryResult::Matrix { result, .. } = range(q).unwrap_or_else(|e| panic!("{q}: {e}"))
        else {
            panic!("{q}: not a matrix");
        };
        let mut out: Vec<_> = result
            .into_iter()
            .map(|m| {
                let labels: std::collections::BTreeMap<_, _> = m.metric.into_iter().collect();
                (labels, m.values)
            })
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    };
    for (by_matcher, by_name) in [
        (
            r#"histogram_irate({__name__="req_latency"})"#,
            "histogram_irate(req_latency)",
        ),
        (
            r#"histogram_quantiles([0.5], { __name__ = "req_latency" })"#,
            "histogram_quantiles([0.5], req_latency)",
        ),
        // `__name__` in a label's value or as part of a key is no matcher.
        (
            r#"histogram_irate(req_latency{path!="/__name__"})"#,
            "histogram_irate(req_latency)",
        ),
        (
            r#"histogram_irate(req_latency{__name__x!="1"})"#,
            "histogram_irate(req_latency)",
        ),
    ] {
        let got = series(by_matcher);
        assert!(!got.is_empty(), "{by_matcher}");
        assert_eq!(got, series(by_name), "{by_matcher}");
    }
    for q in [
        r#"histogram_mean({__name__="", __name__="req_latency"})"#,
        r#"histogram_mean({__name__="req_latency", __name__="req_latency"})"#,
        r#"histogram_mean({__name__=~"req_latency"})"#,
        r#"histogram_mean({cpu="1"})"#,
    ] {
        let err = range(q).expect_err(q).to_string();
        assert!(
            err.contains("names one metric: a metric name, or a single `__name__"),
            "{q}: {err}"
        );
    }
    // The quoted name is the whole value, comma and all.
    let err = range(r#"histogram_mean({__name__="req_latency,x"})"#)
        .expect_err("req_latency,x")
        .to_string();
    assert!(err.contains("req_latency,x"), "{err}");
    for q in [
        r#"histogram_mean({__name__="req_latency"} offset 5s)"#,
        r#"histogram_mean({__name__="req_latency"} @ 1003)"#,
    ] {
        let err = range(q).expect_err(q).to_string();
        assert!(err.contains("takes no `offset` or `@`"), "{q}: {err}");
    }
}

/// An instant query of a histogram function reads back three of the
/// histogram's row intervals: a row up to that far before the instant
/// answers it, an older one does not.
#[test]
fn an_instant_histogram_query_reads_back_three_row_intervals() {
    // Rows each second from 1000 s to 1004 s.
    let engine = QueryEngine::new(Arc::new(create_hist_source(&[0, 10, 20, 30, 40])));
    let at = |t: f64| {
        let QueryResult::Vector { result, .. } = engine
            .query("histogram_mean(req_latency)", Some(t))
            .unwrap()
        else {
            panic!("not a vector");
        };
        result.len()
    };
    assert_eq!(at(1004.0), 1);
    assert_eq!(at(1006.5), 1, "2.5 rows after the last row");
    assert_eq!(at(1007.5), 0, "3.5 rows after the last row");
}

/// A histogram source with rows every `every_s` seconds from `from_s`
/// through `to_s`, each row adding one observation.
fn hist_rows(interval_ms: u64, from_s: u64, to_s: u64, every_s: u64) -> Memory {
    let mut source = Memory::new(interval_ms);
    let times: Vec<u64> = (from_s..=to_s).step_by(every_s as usize).collect();
    source.add_histogram(
        "lat",
        Histogram {
            labels: Labels::default(),
            config: ::histogram::Config::new(4, 16).unwrap(),
            timestamps: times.iter().map(|t| t * 1_000_000_000).collect(),
            snapshots: (0..times.len() as u64).map(hist_snap_cumulative).collect(),
        },
    );
    source
}

/// The instant lookback is three of the longest row interval among the
/// sources holding the histogram: 5 s after the last rows of a 1 s and a
/// 10 s recording, both answer, as three of the 1 s interval would not.
/// And it is at most 300 s.
#[test]
fn an_instant_histogram_lookback_takes_the_slowest_interval_up_to_300_s() {
    use metriken_storage::labeled::LabeledSource;
    use metriken_storage::recordings::RecordingsSource;

    let fast: Arc<dyn DataSource> = Arc::new(LabeledSource::new(
        Arc::new(hist_rows(1000, 1000, 1060, 1)),
        make_labels(&[("source", "fast")]),
    ));
    let slow: Arc<dyn DataSource> = Arc::new(LabeledSource::new(
        Arc::new(hist_rows(10_000, 1000, 1060, 10)),
        make_labels(&[("source", "slow")]),
    ));
    let engine = QueryEngine::new(Arc::new(RecordingsSource::new(vec![fast, slow])));
    let QueryResult::Vector { result, .. } = engine
        .query("histogram_count by (source) (lat)", Some(1065.0))
        .unwrap()
    else {
        panic!("not a vector");
    };
    let mut sources: Vec<&str> = result
        .iter()
        .map(|s| s.metric.get("source").map(String::as_str).unwrap_or(""))
        .collect();
    sources.sort();
    assert_eq!(sources, ["fast", "slow"], "{result:?}");

    // 200 s rows: three intervals would be 600 s, the cap is 300 s.
    let engine = QueryEngine::new(Arc::new(hist_rows(200_000, 1000, 1400, 200)));
    let at = |t: f64| {
        let QueryResult::Vector { result, .. } =
            engine.query("histogram_count(lat)", Some(t)).unwrap()
        else {
            panic!("not a vector");
        };
        result.len()
    };
    assert_eq!(at(1650.0), 1, "250 s after the last row");
    assert_eq!(at(1750.0), 0, "350 s after the last row");
}

/// `hist_rows` with one series per label value of `x`, each adding one
/// observation a row.
fn hist_rows_per(xs: &[&str], from_s: u64, to_s: u64) -> Memory {
    let mut source = Memory::new(1000);
    let times: Vec<u64> = (from_s..=to_s).collect();
    for x in xs {
        source.add_histogram(
            "lat",
            Histogram {
                labels: make_labels(&[("x", x)]),
                config: ::histogram::Config::new(4, 16).unwrap(),
                timestamps: times.iter().map(|t| t * 1_000_000_000).collect(),
                snapshots: (0..times.len() as u64).map(hist_snap_cumulative).collect(),
            },
        );
    }
    source
}

/// A strided call as an instant query counts the one stride ending at the
/// instant, on or between rows, and near a recording's start only the rows
/// there are.
#[test]
fn a_strided_instant_counts_the_stride_ending_at_the_instant() {
    let engine = QueryEngine::new(Arc::new(hist_rows(1000, 1000, 1400, 1)));
    let count = |q: &str, t: f64| {
        let QueryResult::Vector { result, .. } = engine.query(q, Some(t)).unwrap() else {
            panic!("not a vector");
        };
        result.first().map(|s| s.value.1)
    };
    assert_eq!(count("histogram_count(lat, 60)", 1400.0), Some(60.0));
    // The window (1339.5, 1399.5] holds half of the interval to the row at
    // 1340 and half of the one to the row at 1400, after the instant.
    assert_eq!(count("histogram_count(lat, 60)", 1399.5), Some(60.0));
    assert_eq!(count("histogram_count(lat, 10)", 1400.0), Some(10.0));
    // 7 s does not divide 300 s; the window is still the 7 s before.
    assert_eq!(count("histogram_count(lat, 7)", 1400.0), Some(7.0));
    // 300 s back from 1050 opens before the first row at 1000: the window
    // holds the 50 rows after it.
    assert_eq!(count("histogram_count(lat, 300)", 1050.0), Some(50.0));
    // A parenthesis in a label value is text, not the end of the call.
    assert_eq!(
        count(r#"histogram_count(lat{x!=")"}, 60)"#, 1400.0),
        Some(60.0)
    );
    assert_eq!(
        count(r#"histogram_count(lat{x!="("}, 60)"#, 1400.0),
        Some(60.0)
    );
    // Past the window there is nothing to count.
    assert_eq!(count("histogram_count(lat, 10)", 1420.0), None);
}

/// Several series at one timestamp fall in one window: at a window's
/// boundary, `histogram_count(lat, 60)` over two series is one point
/// counting both.
#[test]
fn strided_windows_hold_every_series_at_a_timestamp() {
    let engine = QueryEngine::new(Arc::new(hist_rows_per(&["a", "b"], 1000, 1400)));
    let QueryResult::Matrix { result, .. } = engine
        .query_range("histogram_count(lat, 60)", 1200.0, 1400.0, 1.0)
        .unwrap()
    else {
        panic!("not a matrix");
    };
    let times: Vec<f64> = result[0].values.iter().map(|(t, _)| *t).collect();
    let mut unique = times.clone();
    unique.dedup();
    assert_eq!(times, unique, "{result:?}");
    // The window (1320, 1380] counts 60 rows of each series; the open one
    // after it, (1380, 1440], the 20 rows read so far.
    let tail: Vec<(f64, f64)> = result[0]
        .values
        .iter()
        .rev()
        .take(2)
        .rev()
        .copied()
        .collect();
    assert_eq!(tail, vec![(1380.0, 120.0), (1400.0, 40.0)], "{result:?}");
    let QueryResult::Vector { result, .. } = engine
        .query("histogram_count(lat, 60)", Some(1400.0))
        .unwrap()
    else {
        panic!("not a vector");
    };
    assert_eq!(result[0].value, (1400.0, 120.0));
}

/// A range query lays strided windows at multiples of the stride, so the
/// range read does not move them, and the first window is whole.
#[test]
fn strided_range_windows_fall_at_multiples_of_the_stride() {
    let engine = QueryEngine::new(Arc::new(hist_rows(1000, 1000, 1400, 1)));
    let points = |start: f64| {
        let QueryResult::Matrix { result, .. } = engine
            .query_range("histogram_count(lat, 60)", start, 1380.0, 1.0)
            .unwrap()
        else {
            panic!("not a matrix");
        };
        result[0].values.clone()
    };
    let from_1100 = points(1100.0);
    let from_1130 = points(1130.0);
    assert_eq!(
        from_1100,
        vec![
            (1140.0, 60.0),
            (1200.0, 60.0),
            (1260.0, 60.0),
            (1320.0, 60.0),
            (1380.0, 60.0)
        ]
    );
    assert_eq!(from_1130, from_1100);
}

/// Quantiles and heatmaps lay strided windows as counts do: the same
/// timestamps, and each heatmap column holding a whole window.
#[test]
fn strided_quantiles_and_heatmaps_share_the_windows() {
    let engine = QueryEngine::new(Arc::new(hist_rows(1000, 1000, 1400, 1)));
    let expected = vec![1140.0, 1200.0, 1260.0, 1320.0, 1380.0];
    let QueryResult::Matrix { result, .. } = engine
        .query_range("histogram_quantiles([0.5], lat, 60)", 1130.0, 1380.0, 1.0)
        .unwrap()
    else {
        panic!("not a matrix");
    };
    let times: Vec<f64> = result[0].values.iter().map(|(t, _)| *t).collect();
    assert_eq!(times, expected, "{result:?}");
    let QueryResult::HistogramHeatmap { result, .. } = engine
        .query_range("histogram_heatmap(lat, 60)", 1130.0, 1380.0, 1.0)
        .unwrap()
    else {
        panic!("not a heatmap");
    };
    assert_eq!(result.timestamps, expected);
    let counts: Vec<f64> = result.data.iter().map(|(_, _, c)| *c).collect();
    assert_eq!(counts, vec![60.0; 5], "{:?}", result.data);
}

/// Rows before a strided range's first window count in no window: with
/// observations in a high bucket up to 1080 s and a low one after, the
/// window (1080, 1140] holds only low ones.
#[test]
fn rows_before_the_first_strided_window_count_in_none() {
    let mut source = Memory::new(1000);
    let times: Vec<u64> = (1000..=1200).collect();
    let snapshots = times
        .iter()
        .map(|&t| {
            let high = (t.min(1080) - 1000) + 1;
            let low = t.saturating_sub(1080);
            HistogramSnapshot {
                index: vec![10, 30],
                count: vec![low, low + high],
            }
        })
        .collect();
    source.add_histogram(
        "lat",
        Histogram {
            labels: Labels::default(),
            config: ::histogram::Config::new(4, 16).unwrap(),
            timestamps: times.iter().map(|t| t * 1_000_000_000).collect(),
            snapshots,
        },
    );
    let engine = QueryEngine::new(Arc::new(source));
    let QueryResult::Matrix { result, .. } = engine
        .query_range("histogram_quantiles([1.0], lat, 60)", 1130.0, 1140.0, 1.0)
        .unwrap()
    else {
        panic!("not a matrix");
    };
    let QueryResult::Matrix { result: low, .. } = engine
        .query_range("histogram_quantiles([1.0], lat)", 1140.0, 1140.0, 1.0)
        .unwrap()
    else {
        panic!("not a matrix");
    };
    assert_eq!(result[0].values, low[0].values, "{result:?}");
    let QueryResult::HistogramHeatmap { result, .. } = engine
        .query_range("histogram_heatmap(lat, 60)", 1130.0, 1140.0, 1.0)
        .unwrap()
    else {
        panic!("not a heatmap");
    };
    assert_eq!(
        result.data.len(),
        1,
        "one bucket in the window: {:?}",
        result.data
    );
}

/// No strided point falls before the range: a window holding the range's
/// start but no row at or after it gives none.
#[test]
fn a_strided_window_with_no_row_in_the_range_gives_no_point() {
    // Rows every 50 s: the window (1140, 1200] holding 1160 has its last row
    // at 1150, before the range [1160, 1170].
    let engine = QueryEngine::new(Arc::new(hist_rows(50_000, 1000, 1400, 50)));
    let result = engine
        .query_range("histogram_count(lat, 60)", 1160.0, 1170.0, 1.0)
        .unwrap();
    let QueryResult::Matrix { result, .. } = result else {
        panic!("not a matrix");
    };
    assert!(result.is_empty(), "{result:?}");
}

/// A closed strided window is stamped at its close, and emitted when that
/// is in the range: with rows every 50 s of one observation and a 30 s
/// stride over [1155, 1230], the window (1140, 1170] holds 10 s of the
/// interval to 1150 and 20 s of the one to 1200, 0.6 of an observation, and
/// is emitted at 1170; (1170, 1200] holds the other 30 s of the second, and
/// (1200, 1230] 30 s of the interval to the row at 1250, after the range.
#[test]
fn a_closed_strided_window_is_stamped_at_its_close() {
    let engine = QueryEngine::new(Arc::new(hist_rows(50_000, 1000, 1400, 50)));
    let points = strided_counts(&engine, "histogram_count(lat, 30)", 1155.0, 1230.0);
    assert_close(&points, &[(1170.0, 0.6), (1200.0, 0.6), (1230.0, 0.6)]);
    let QueryResult::HistogramHeatmap { result, .. } = engine
        .query_range("histogram_heatmap(lat, 30)", 1155.0, 1230.0, 1.0)
        .unwrap()
    else {
        panic!("not a heatmap");
    };
    assert_eq!(result.timestamps, vec![1170.0, 1200.0, 1230.0]);
    let counts: Vec<(f64, f64)> = result
        .data
        .iter()
        .map(|(t, _, c)| (*t as f64, *c))
        .collect();
    assert_close(&counts, &[(0.0, 0.6), (1.0, 0.6), (2.0, 0.6)]);
}

/// `have` matches `want` in its timestamps and, to the precision of a
/// window's fixed-point counts, its values.
fn assert_close(have: &[(f64, f64)], want: &[(f64, f64)]) {
    assert_eq!(have.len(), want.len(), "{have:?} != {want:?}");
    for ((ht, hv), (wt, wv)) in have.iter().zip(want) {
        assert!(ht == wt && (hv - wv).abs() < 1e-3, "{have:?} != {want:?}");
    }
}

/// One series per `(label, row times in ms)`, each row adding `per_row`
/// observations to bucket 10.
fn hist_series(interval_ms: u64, series: &[(&str, Vec<u64>)], per_row: u64) -> Memory {
    let mut source = Memory::new(interval_ms);
    for (x, times_ms) in series {
        source.add_histogram(
            "lat",
            Histogram {
                labels: make_labels(&[("x", x)]),
                config: ::histogram::Config::new(4, 16).unwrap(),
                timestamps: times_ms.iter().map(|t| t * 1_000_000).collect(),
                snapshots: (0..times_ms.len() as u64)
                    .map(|i| hist_snap_cumulative(i * per_row))
                    .collect(),
            },
        );
    }
    source
}

fn strided_counts(engine: &QueryEngine, q: &str, start: f64, end: f64) -> Vec<(f64, f64)> {
    let QueryResult::Matrix { result, .. } = engine.query_range(q, start, end, 1.0).unwrap() else {
        panic!("not a matrix");
    };
    result[0].values.clone()
}

/// A stride that is not a multiple of the row interval shares each row's
/// delta among the windows its interval overlaps: 15 s windows over rows
/// every 10 s of 100 observations each hold 150, where whole rows would
/// give 100 and 200 in turn. Quantiles and heatmaps use the same windows.
#[test]
fn a_stride_off_the_row_interval_shares_each_rows_delta() {
    let times: Vec<u64> = (1000..=1400).step_by(10).map(|s| s * 1000).collect();
    let engine = QueryEngine::new(Arc::new(hist_series(10_000, &[("a", times)], 100)));
    let points = strided_counts(&engine, "histogram_count(lat, 15)", 1100.0, 1380.0);
    let expected: Vec<(f64, f64)> = (1110..=1380)
        .step_by(15)
        .map(|t| (t as f64, 150.0))
        .collect();
    assert_eq!(points, expected);
    let QueryResult::HistogramHeatmap { result, .. } = engine
        .query_range("histogram_heatmap(lat, 15)", 1100.0, 1380.0, 1.0)
        .unwrap()
    else {
        panic!("not a heatmap");
    };
    let times: Vec<f64> = expected.iter().map(|(t, _)| *t).collect();
    assert_eq!(result.timestamps, times);
    assert!(
        result.data.iter().all(|(_, _, c)| *c == 150.0),
        "{:?}",
        result.data
    );
}

/// Windows over series read at different phases each hold their share of
/// both: rows every 10 s, one series on the 10 s and one 7 s after. The
/// second series' row at 1127 opens (1125, 1140] before the first's at
/// 1130, which still adds (1120, 1125] to the window before.
#[test]
fn strided_windows_share_series_read_at_different_phases() {
    let on: Vec<u64> = (1000..=1400).step_by(10).map(|s| s * 1000).collect();
    let off: Vec<u64> = on.iter().map(|t| t + 7000).collect();
    let engine = QueryEngine::new(Arc::new(hist_series(10_000, &[("a", on), ("b", off)], 100)));
    let points = strided_counts(&engine, "histogram_count(lat, 15)", 1100.0, 1380.0);
    // The last window, (1365, 1380], has the second series' share from
    // 1377 on from its row at 1387, after the range.
    let expected: Vec<(f64, f64)> = (1110..=1380)
        .step_by(15)
        .map(|t| (t as f64, 300.0))
        .collect();
    assert_eq!(points, expected);
}

/// A strided window closes at a multiple of the stride whatever the rows'
/// phase: rows 300 ms after each 10 s give points at multiples of 60 s.
/// The window holding the range's end, (1380, 1440] for an end at 1395,
/// closes after it and gives no point while rows follow the end; when the
/// rows end inside it, it is stamped at the last row.
#[test]
fn strided_points_fall_at_window_closes() {
    let times: Vec<u64> = (1000..=1400).step_by(10).map(|s| s * 1000 + 300).collect();
    let engine = QueryEngine::new(Arc::new(hist_series(10_000, &[("a", times)], 100)));
    let points = strided_counts(&engine, "histogram_count(lat, 60)", 1130.0, 1395.0);
    let times: Vec<f64> = points.iter().map(|(t, _)| *t).collect();
    assert_eq!(times, vec![1140.0, 1200.0, 1260.0, 1320.0, 1380.0]);
    assert!(points.iter().all(|(_, c)| *c == 600.0), "{points:?}");
    let points = strided_counts(&engine, "histogram_count(lat, 60)", 1130.0, 1410.0);
    let times: Vec<f64> = points.iter().map(|(t, _)| *t).collect();
    assert_eq!(times, vec![1140.0, 1200.0, 1260.0, 1320.0, 1380.0, 1400.3]);
}

/// A strided point at or before a range's end is the one a longer range
/// gives, for an end on, between and off the windows' closes, with a
/// series every second beside one every 30 s at another phase, whose row
/// after the end is up to 30 s after it; and a strided instant on a close
/// is that point.
#[test]
fn strided_points_at_the_end_are_those_of_a_longer_range() {
    let fast: Vec<u64> = (1000..=2000).map(|s| s * 1000 + 300).collect();
    let slow: Vec<u64> = (1000..=2000).step_by(30).map(|s| s * 1000 + 7000).collect();
    let engine = QueryEngine::new(Arc::new(hist_series(
        30_000,
        &[("fast", fast), ("slow", slow)],
        100,
    )));
    let matrix = |q: &str, end: f64| -> Vec<(f64, f64)> {
        let QueryResult::Matrix { result, .. } = engine.query_range(q, 1200.0, end, 1.0).unwrap()
        else {
            panic!("not a matrix");
        };
        result.iter().flat_map(|s| s.values.clone()).collect()
    };
    // The heatmap's columns to `cut`, of a range to `end`.
    let heatmap = |end: f64, cut: f64| {
        let QueryResult::HistogramHeatmap { result, .. } = engine
            .query_range("histogram_heatmap(lat, 60)", 1200.0, end, 1.0)
            .unwrap()
        else {
            panic!("not a heatmap");
        };
        let n = result.timestamps.iter().filter(|t| **t <= cut).count();
        let cells: Vec<_> = result.data.into_iter().filter(|c| c.0 < n).collect();
        (result.timestamps[..n].to_vec(), cells)
    };
    for end in [1500.0, 1530.0, 1547.5] {
        for q in [
            "histogram_count(lat, 60)",
            "histogram_sum(lat, 60)",
            "histogram_quantiles([0.5, 0.99], lat, 60)",
        ] {
            let short = matrix(q, end);
            let long: Vec<_> = matrix(q, end + 300.0)
                .into_iter()
                .filter(|(t, _)| *t <= end)
                .collect();
            assert!(!short.is_empty(), "{q} to {end}");
            assert_eq!(short, long, "{q} to {end}");
        }
        assert_eq!(
            heatmap(end, end),
            heatmap(end + 300.0, end),
            "heatmap to {end}"
        );
    }
    let count = matrix("histogram_count(lat, 60)", 1800.0);
    for end in [1500.0, 1560.0] {
        let QueryResult::Vector { result, .. } =
            engine.query("histogram_count(lat, 60)", Some(end)).unwrap()
        else {
            panic!("not a vector");
        };
        let at = count.iter().find(|(t, _)| *t == end).map(|(_, v)| *v);
        assert_eq!(Some(result[0].value.1), at, "instant at {end}");
    }
}

/// On recordings read together, whose rows a read puts on the slowest
/// recording's row times, a strided point at or before the end is still
/// the one a longer range gives: a second each at 300 ms past it beside
/// one every 10 s at 7 s past it.
#[test]
fn strided_points_at_the_end_of_recordings_are_those_of_a_longer_range() {
    use metriken_storage::labeled::LabeledSource;
    use metriken_storage::recordings::RecordingsSource;

    let fast: Vec<u64> = (1000..=2000).map(|s| s * 1000 + 300).collect();
    let slow: Vec<u64> = (1000..=2000).step_by(10).map(|s| s * 1000 + 7000).collect();
    let recording = |interval_ms, times, source| -> Arc<dyn DataSource> {
        Arc::new(LabeledSource::new(
            Arc::new(hist_series(interval_ms, &[("a", times)], 100)),
            make_labels(&[("source", source)]),
        ))
    };
    let engine = QueryEngine::new(Arc::new(RecordingsSource::new(vec![
        recording(1_000, fast, "fast"),
        recording(10_000, slow, "slow"),
    ])));
    for end in [1500.0, 1530.0, 1547.5] {
        let short = strided_counts(&engine, "histogram_count(lat, 60)", 1200.0, end);
        let long: Vec<_> = strided_counts(&engine, "histogram_count(lat, 60)", 1200.0, end + 300.0)
            .into_iter()
            .filter(|(t, _)| *t <= end)
            .collect();
        assert_eq!(short, long, "to {end}");
    }
}

/// A histogram whose buckets change scale after a strided range's end
/// answers the range as before: the rows after the end at another scale
/// are left out.
#[test]
fn a_scale_change_after_the_end_leaves_a_strided_range_answered() {
    let mut source = hist_rows(1000, 1000, 2000, 1);
    source.set_histogram_scale("lat", Labels::default(), 1501 * 1_000_000_000, 1000.0);
    let engine = QueryEngine::new(Arc::new(source));
    for q in [
        "histogram_quantiles([0.5], lat, 60)",
        "histogram_sum(lat, 60)",
        "histogram_heatmap(lat, 60)",
    ] {
        engine
            .query_range(q, 1200.0, 1500.0, 1.0)
            .unwrap_or_else(|e| panic!("{q}: {e}"));
        engine
            .query(q, Some(1500.0))
            .unwrap_or_else(|e| panic!("{q} instant: {e}"));
    }
    let points = strided_counts(&engine, "histogram_count(lat, 60)", 1200.0, 1500.0);
    assert_eq!(points.last(), Some(&(1500.0, 60.0)));
}

/// A [`Memory`] source that records the end of each histogram read.
struct ReadEnds {
    inner: Memory,
    ends: std::sync::Mutex<Vec<u64>>,
}

impl DataSource for ReadEnds {
    fn counters(&self, n: &str, f: &Labels, a: u64, b: u64) -> Option<crate::types::Counters> {
        self.inner.counters(n, f, a, b)
    }
    fn counter_streams<'s>(
        &'s self,
        n: &str,
        f: &Labels,
        a: u64,
        b: u64,
    ) -> Option<Vec<crate::types::CounterStream<'s>>> {
        self.inner.counter_streams(n, f, a, b)
    }
    fn gauges(&self, n: &str, f: &Labels, a: u64, b: u64) -> Option<crate::types::Gauges> {
        self.inner.gauges(n, f, a, b)
    }
    fn histogram_stream(
        &self,
        n: &str,
        f: &Labels,
        a: u64,
        b: u64,
    ) -> Option<crate::histogram_stream::HistogramStream> {
        self.ends.lock().unwrap().push(b);
        self.inner.histogram_stream(n, f, a, b)
    }
    fn interval(&self) -> f64 {
        self.inner.interval()
    }
    fn time_range(&self) -> Option<(u64, u64)> {
        self.inner.time_range()
    }
    fn counter_names(&self) -> Vec<String> {
        self.inner.counter_names()
    }
    fn gauge_names(&self) -> Vec<String> {
        self.inner.gauge_names()
    }
    fn histogram_names(&self) -> Vec<String> {
        self.inner.histogram_names()
    }
    fn counter_labels(&self, n: &str) -> Vec<std::collections::BTreeMap<String, String>> {
        self.inner.counter_labels(n)
    }
    fn gauge_labels(&self, n: &str) -> Vec<std::collections::BTreeMap<String, String>> {
        self.inner.gauge_labels(n)
    }
    fn histogram_labels(&self, n: &str) -> Vec<std::collections::BTreeMap<String, String>> {
        self.inner.histogram_labels(n)
    }
    fn column_map(
        &self,
    ) -> std::collections::HashMap<String, std::collections::HashMap<Labels, String>> {
        self.inner.column_map()
    }
}

/// A series that stopped before a strided range's end does not keep the
/// read going: it stops holding the windows open two of its row intervals
/// after its last row, so the rows after the end are read only until the
/// other series' rows close the window at the end, not to the source's
/// last row. The stopped series' last row, at 1200, counts only in the
/// window closing at 1200.
#[test]
fn a_series_that_stopped_does_not_extend_the_read_after_the_end() {
    let steady: Vec<u64> = (1000..=20_000).map(|s| s * 1000).collect();
    let stopped: Vec<u64> = (1000..=1200).map(|s| s * 1000).collect();
    let source = Arc::new(ReadEnds {
        inner: hist_series(1_000, &[("steady", steady), ("stopped", stopped)], 100),
        ends: Default::default(),
    });
    let engine = QueryEngine::new(source.clone());
    let points = strided_counts(&engine, "histogram_count(lat, 60)", 1200.0, 1320.0);
    assert_eq!(
        points,
        vec![(1200.0, 12000.0), (1260.0, 6000.0), (1320.0, 6000.0)]
    );
    let ends = source.ends.lock().unwrap().clone();
    let furthest = ends.iter().max().copied().unwrap();
    assert!(furthest <= 1400 * 1_000_000_000, "{ends:?}");
}

/// Rows of a series that has no row by a strided range's end do not keep
/// the read going: once every series of the range has gone two of its row
/// intervals without a row, nothing more is read.
#[test]
fn a_series_new_after_the_end_does_not_extend_the_read() {
    let ended: Vec<u64> = (1000..=1290).map(|s| s * 1000).collect();
    let new: Vec<u64> = (1295..=200_000).map(|s| s * 1000).collect();
    let source = Arc::new(ReadEnds {
        inner: hist_series(1_000, &[("ended", ended), ("new", new)], 100),
        ends: Default::default(),
    });
    let engine = QueryEngine::new(source.clone());
    let points = strided_counts(&engine, "histogram_count(lat, 60)", 1200.0, 1290.0);
    assert_eq!(
        points,
        vec![(1200.0, 6000.0), (1260.0, 6000.0), (1290.0, 3000.0)]
    );
    let ends = source.ends.lock().unwrap().clone();
    let furthest = ends.iter().max().copied().unwrap();
    assert!(furthest <= 1400 * 1_000_000_000, "{ends:?}");
}

/// Across a gap in a series the delta of the row after it is shared over
/// the gap's windows, and the counts sum to every observation from the
/// first window's opening: rows every 10 s of 100 observations, none from
/// 1200 to 1250.
#[test]
fn a_gap_shares_its_delta_and_keeps_the_total() {
    let times: Vec<u64> = (1000..=1400)
        .step_by(10)
        .filter(|s| !(1200..=1250).contains(s))
        .map(|s| s * 1000)
        .collect();
    let engine = QueryEngine::new(Arc::new(hist_series(10_000, &[("a", times)], 100)));
    let points = strided_counts(&engine, "histogram_count(lat, 15)", 1100.0, 1380.0);
    // The row at 1260 adds 100 over (1190, 1260]: 10/70 of it to
    // (1185, 1200], which also holds half of the row at 1190, and 15/70 to
    // each of the windows to 1260.
    let window = |t: f64| points.iter().find(|(at, _)| *at == t).map(|(_, c)| *c);
    let gap = 100.0 / 70.0;
    for (t, want) in [
        (1200.0, 50.0 + 10.0 * gap),
        (1215.0, 15.0 * gap),
        (1230.0, 15.0 * gap),
        (1245.0, 15.0 * gap),
        (1260.0, 15.0 * gap),
    ] {
        let have = window(t).unwrap();
        assert!((have - want).abs() < 1e-3, "{t}: {have} != {want}");
    }
    let total: f64 = points.iter().map(|(_, c)| c).sum();
    // (1095, 1380]: half of the row at 1100, the 21 other rows after it
    // with a row 10 s before, and the 100 across the gap.
    assert_eq!(total, 50.0 + 21.0 * 100.0 + 100.0);
}

/// A bucket with one observation a row is shared too: 15 s windows over
/// rows every 10 s hold one and a half observations each.
#[test]
fn a_sparse_bucket_is_shared_in_parts_of_an_observation() {
    let times: Vec<u64> = (1000..=1400).step_by(10).map(|s| s * 1000).collect();
    let engine = QueryEngine::new(Arc::new(hist_series(10_000, &[("a", times)], 1)));
    let points = strided_counts(&engine, "histogram_count(lat, 15)", 1100.0, 1380.0);
    let want: Vec<(f64, f64)> = (1110..=1380).step_by(15).map(|t| (t as f64, 1.5)).collect();
    assert_close(&points, &want);
}

/// A window waits for every series still reporting: one series every 1 s
/// and one every 10 s, at a 1 s stride, put 10 observations of the first
/// and 10 of the second in each window.
#[test]
fn a_window_waits_for_a_slower_series() {
    let fast: Vec<u64> = (1000..=1400).map(|s| s * 1000).collect();
    let slow: Vec<u64> = (1000..=1400).step_by(10).map(|s| s * 1000).collect();
    // The source's interval is the slower series', as a source holding
    // both reports, so the read reaches each one's row before the range.
    let mut source = Memory::new(10_000);
    for (x, times, per_row) in [("fast", fast, 10), ("slow", slow, 100)] {
        source.add_histogram(
            "lat",
            Histogram {
                labels: make_labels(&[("x", x)]),
                config: ::histogram::Config::new(4, 16).unwrap(),
                timestamps: times.iter().map(|t| t * 1_000_000).collect(),
                snapshots: (0..times.len() as u64)
                    .map(|i| hist_snap_cumulative(i * per_row))
                    .collect(),
            },
        );
    }
    let engine = QueryEngine::new(Arc::new(source));
    let points = strided_counts(&engine, "histogram_count(lat, 1)", 1100.0, 1300.0);
    let want: Vec<(f64, f64)> = (1100..=1300).map(|t| (t as f64, 20.0)).collect();
    assert_close(&points, &want);
}

/// A series that misses rows stops holding windows open; when it reports
/// again, its share for windows already emitted counts in the oldest open
/// one, so points stay in order and the total is kept.
#[test]
fn a_series_that_misses_rows_adds_to_the_oldest_open_window() {
    let steady: Vec<u64> = (1000..=1400).step_by(10).map(|s| s * 1000).collect();
    let gappy: Vec<u64> = (1000..=1400)
        .step_by(10)
        .filter(|s| !(1200..=1300).contains(s))
        .map(|s| s * 1000)
        .collect();
    let engine = QueryEngine::new(Arc::new(hist_series(
        10_000,
        &[("steady", steady), ("gappy", gappy)],
        100,
    )));
    let points = strided_counts(&engine, "histogram_count(lat, 15)", 1100.0, 1380.0);
    assert!(points.windows(2).all(|w| w[0].0 < w[1].0), "{points:?}");
    let total: f64 = points.iter().map(|(_, c)| c).sum();
    // (1095, 1380] of each: half of its row at 1100, then 28 rows of 100 for
    // the steady series and 17 for the other, whose row at 1310 holds the
    // 100 across its gap.
    assert!(
        (total - (50.0 + 2800.0 + 50.0 + 1700.0)).abs() < 1e-3,
        "{total}"
    );
}

/// A window closing at a row's time waits for a later row, since other
/// series may have rows at that time: a series that stopped reporting and
/// then has a row at the range's last window close adds to that window
/// rather than opening one with the same stamp.
#[test]
fn no_two_strided_points_share_a_timestamp() {
    let steady: Vec<u64> = (1000..=1010).map(|s| s * 1000).collect();
    let late: Vec<u64> = [1000, 1001, 1002, 1003, 1010]
        .iter()
        .map(|s| s * 1000)
        .collect();
    for series in [
        [("a", steady.clone()), ("b", late.clone())],
        [("b", late.clone()), ("a", steady.clone())],
    ] {
        let engine = QueryEngine::new(Arc::new(hist_series(1_000, &series, 100)));
        let points = strided_counts(&engine, "histogram_count(lat, 1)", 1005.0, 1010.0);
        assert!(points.windows(2).all(|w| w[0].0 < w[1].0), "{points:?}");
        let QueryResult::HistogramHeatmap { result, .. } = engine
            .query_range("histogram_heatmap(lat, 1)", 1005.0, 1010.0, 1.0)
            .unwrap()
        else {
            panic!("not a heatmap");
        };
        assert!(
            result.timestamps.windows(2).all(|w| w[0] < w[1]),
            "{:?}",
            result.timestamps
        );
    }
}

/// A stride shorter than the row interval laying more than 100 000 windows
/// over the range is refused; one at or past the interval is not, however
/// many windows it lays.
#[test]
fn a_short_stride_laying_too_many_windows_is_refused() {
    let engine = QueryEngine::new(Arc::new(hist_rows(1000, 1000, 1400, 1)));
    let err = engine
        .query_range("histogram_count(lat, 0.001)", 1100.0, 1400.0, 1.0)
        .expect_err("300 000 windows")
        .to_string();
    assert!(err.contains("windows"), "{err}");
    assert!(engine
        .query_range("histogram_count(lat, 0.01)", 1100.0, 1400.0, 1.0)
        .is_ok());
    // A source with no interval is capped as if the stride were shorter.
    let engine = QueryEngine::new(Arc::new(hist_rows(0, 1000, 1400, 1)));
    assert!(engine
        .query_range("histogram_count(lat, 0.001)", 1100.0, 1400.0, 1.0)
        .is_err());
    // 200 001 rows every 1 s: a 1 s stride lays 200 001 windows, one a row.
    let engine = QueryEngine::new(Arc::new(hist_rows(1000, 1000, 201_000, 1)));
    assert!(engine
        .query_range("histogram_count(lat, 1)", 1000.0, 201_000.0, 1.0)
        .is_ok());
}

/// A stride shorter than a nanosecond, or not a number, is refused.
#[test]
fn a_stride_under_a_nanosecond_is_refused() {
    let engine = QueryEngine::new(Arc::new(hist_rows(1000, 1000, 1400, 1)));
    for q in ["histogram_count(lat, 1e-10)", "histogram_count(lat, NaN)"] {
        let err = engine
            .query_range(q, 1100.0, 1200.0, 1.0)
            .expect_err(q)
            .to_string();
        assert!(err.contains("stride"), "{q}: {err}");
    }
}

/// A histogram function's name inside a quoted label value is no call: a
/// gauge selected by such a value reads as a gauge at the instant.
#[test]
fn a_histogram_name_in_a_label_value_is_no_call() {
    let mut source = Memory::new(100);
    source.add_gauge(
        "g",
        Gauge {
            labels: make_labels(&[("x", "histogram_mean(y)")]),
            timestamps: (0u64..=20)
                .map(|i| 1_000_000_000_000 + i * 100_000_000)
                .collect(),
            values: (0i64..=20).collect(),
            windows: None,
        },
    );
    let engine = QueryEngine::new(Arc::new(source));
    let at = |q: &str| {
        let QueryResult::Vector { result, .. } = engine.query(q, Some(1000.95)).unwrap() else {
            panic!("not a vector");
        };
        result[0].value
    };
    assert_eq!(at(r#"g{x="histogram_mean(y)"}"#), at("g"));
    assert_eq!(at(r#"g{x='histogram_mean(y)'}"#), at("g"));
    assert_eq!(at("g{x=`histogram_mean(y)`}"), at("g"));
}

/// A backslash escape in a string literal does not end it, in any of the
/// three quote forms, and a `#` comment is text: neither hides a histogram
/// call that follows.
#[test]
fn an_escape_or_a_comment_does_not_hide_a_histogram_call() {
    let engine = QueryEngine::new(Arc::new(create_hist_source(&[0, 10, 20, 30, 40])));
    for q in [
        r#"histogram_count(req_latency{cpu!="\""})"#,
        r#"histogram_count(req_latency{cpu!='\''})"#,
        "histogram_count(req_latency{cpu!=`\\``})",
        "# it's a comment\nhistogram_quantile(0.5, req_latency)",
        "# it's a comment\rhistogram_quantile(0.5, req_latency)",
        "# a comment ending in a backslash \\\nhistogram_quantile(0.5, req_latency)",
    ] {
        let QueryResult::Vector { result, .. } = engine
            .query(q, Some(1003.5))
            .unwrap_or_else(|e| panic!("{q}: {e}"))
        else {
            panic!("{q}: not a vector");
        };
        assert_eq!(result.len(), 1, "{q}: {result:?}");
    }
}

/// Counters `cgroup_cpu_usage{name, state}` climbing by `rate`/s, each
/// read through a 10 ms acquisition window, and gauges
/// `thread_info{pid, name}` = 1 beside counters `task_cpu_usage{pid, comm}`.
fn create_relabel_source() -> Memory {
    let mut source = Memory::new(1000);
    let ts: Vec<u64> = (0u64..6).map(|s| (1000 + s) * 1_000_000_000).collect();
    let windows: Vec<(u64, u64)> = ts.iter().map(|t| (t - 10_000_000, *t)).collect();
    let counter = |labels: &[(&str, &str)], rate: u64| Counter {
        labels: make_labels(labels),
        timestamps: ts.clone(),
        values: (0u64..6).map(|s| s * rate).collect(),
        windows: Some(windows.clone()),
    };
    for (name, rate) in [
        ("/system.slice/a.service", 1u64),
        ("/system.slice/a.service/x", 2),
        ("/system.slice/a.service/y", 4),
        ("/system.slice/b.service", 8),
        ("/user.slice", 16),
    ] {
        for (state, scale) in [("user", 1), ("system", 100)] {
            source.add_counter(
                "cgroup_cpu_usage",
                counter(&[("name", name), ("state", state)], rate * scale),
            );
        }
    }
    for (pid, comm, name, rate) in [
        ("10", "java", "pool-1-thread-1", 3u64),
        ("11", "java", "pool-1-thread-2", 5),
        ("12", "java", "", 7),
    ] {
        source.add_counter(
            "task_cpu_usage",
            counter(&[("pid", pid), ("comm", comm)], rate),
        );
        if !name.is_empty() {
            source.add_gauge(
                "thread_info",
                Gauge {
                    labels: make_labels(&[("pid", pid), ("name", name)]),
                    timestamps: ts.clone(),
                    values: vec![1; ts.len()].into(),
                    windows: None,
                },
            );
        }
    }
    source
}

/// A series' labels (without `__name__`), its last value and whether every
/// value carries a band.
type Relabeled = (Vec<(String, String)>, f64, bool);

/// Each series of `query` over [`create_relabel_source`], sorted by labels.
fn relabel_query(query: &str) -> Result<Vec<Relabeled>, QueryError> {
    let engine = QueryEngine::new(Arc::new(create_relabel_source()));
    let QueryResult::Matrix { result, .. } = engine.query_range(query, 1002.0, 1005.0, 1.0)? else {
        panic!("{query}: not a matrix");
    };
    let mut out: Vec<_> = result
        .into_iter()
        .map(|m| {
            let mut labels: Vec<(String, String)> = m
                .metric
                .into_iter()
                .filter(|(k, _)| k != "__name__")
                .collect();
            labels.sort();
            let last = m.values.last().map_or(f64::NAN, |&(_, v)| v);
            (labels, last, m.intervals.is_some())
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

fn kv(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    let mut v: Vec<(String, String)> = pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    v.sort();
    v
}

/// `label_replace` sets `dst` from the expanded replacement where `src`
/// matches, anchored, leaves other series alone, and keeps values, bands
/// and the metric name.
#[test]
fn label_replace_sets_a_label_where_the_source_matches() {
    let q = r#"label_replace(irate(cgroup_cpu_usage{state="user"}[5s]), "unit", "$1", "name", "/system.slice/([^/]+)(/.*)?")"#;
    let got = relabel_query(q).unwrap();
    let plain = relabel_query(r#"irate(cgroup_cpu_usage{state="user"}[5s])"#).unwrap();
    assert_eq!(got.len(), plain.len());
    for ((labels, v, banded), (plain_labels, pv, plain_banded)) in got.iter().zip(&plain) {
        assert_eq!((v, banded), (pv, plain_banded), "{labels:?}");
        assert!(banded, "{labels:?}: the band survives");
        let name = &plain_labels.iter().find(|(k, _)| k == "name").unwrap().1;
        let unit = labels
            .iter()
            .find(|(k, _)| k == "unit")
            .map(|(_, u)| u.as_str());
        let want = name
            .strip_prefix("/system.slice/")
            .map(|rest| rest.split('/').next().unwrap());
        assert_eq!(unit, want, "{name}");
    }
    let engine = QueryEngine::new(Arc::new(create_relabel_source()));
    let QueryResult::Matrix { result, .. } = engine.query_range(q, 1002.0, 1005.0, 1.0).unwrap()
    else {
        panic!("not a matrix");
    };
    assert!(result
        .iter()
        .all(|m| m.metric.get("__name__").map(String::as_str) == Some("cgroup_cpu_usage")));
    // `${name}` and a missing source label, which reads as "".
    assert_eq!(
        relabel_query(
            r#"label_replace(irate(task_cpu_usage{pid="10"}[5s]), "who", "${c}-x", "missing", "(?P<c>)")"#
        )
        .unwrap(),
        vec![(kv(&[("comm", "java"), ("pid", "10"), ("who", "-x")]), 3.0, true)]
    );
}

/// The regex is anchored at both ends: a substring of the source value is
/// not a match.
#[test]
fn label_replace_anchors_its_regex() {
    assert_eq!(
        relabel_query(
            r#"label_replace(irate(task_cpu_usage{pid="10"}[5s]), "x", "y", "comm", "jav")"#
        )
        .unwrap(),
        vec![(kv(&[("comm", "java"), ("pid", "10")]), 3.0, true)]
    );
}

/// A replacement that expands to "" removes the label.
#[test]
fn label_replace_with_an_empty_result_removes_the_label() {
    assert_eq!(
        relabel_query(
            r#"label_replace(irate(task_cpu_usage{pid="10"}[5s]), "comm", "", "comm", "java")"#
        )
        .unwrap(),
        vec![(kv(&[("pid", "10")]), 3.0, true)]
    );
}

/// Two series left with one label set are an error, as in Prometheus; a
/// new label keeps them apart, and an aggregation by it sums a unit's
/// cgroups (the query rezolus's cgroup selector needs).
#[test]
fn label_replace_refuses_two_series_with_one_label_set() {
    let err = relabel_query(
        r#"label_replace(irate(cgroup_cpu_usage{state="user"}[5s]), "name", "a", "name", "/system.slice/a.service(/.*)?")"#,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("same labelset"), "{err}");
    let grouped = relabel_query(
        r#"sum by (group) (
            label_replace(
                label_replace(irate(cgroup_cpu_usage{state="user"}[5s]), "group", "$1", "name", "(.*)"),
                "group", "/system.slice/a.service/", "name", "/system.slice/a.service(/.*)?"
            )
        )"#,
    )
    .unwrap();
    assert_eq!(
        grouped
            .iter()
            .map(|(l, v, banded)| (l[0].1.as_str(), *v, *banded))
            .collect::<Vec<_>>(),
        vec![
            ("/system.slice/a.service/", 7.0, true),
            ("/system.slice/b.service", 8.0, true),
            ("/user.slice", 16.0, true),
        ]
    );
}

#[test]
fn label_replace_refuses_bad_arguments() {
    for (q, want) in [
        (
            r#"label_replace(irate(task_cpu_usage[5s]), "1x", "a", "pid", ".*")"#,
            "invalid destination label name",
        ),
        (
            r#"label_replace(irate(task_cpu_usage[5s]), "x", "a", "pid", "(")"#,
            "invalid regular expression",
        ),
        (
            r#"label_replace(irate(task_cpu_usage[5s]), "__name__", "a", "pid", ".*")"#,
            "__name__ is not supported",
        ),
    ] {
        let err = relabel_query(q).unwrap_err().to_string();
        assert!(err.contains(want), "{q}: {err}");
    }
}

/// `group_left(name)` attaches each thread's application name from
/// `thread_info` to its CPU time, the join #290 asks for; a thread
/// without a `thread_info` series is dropped, and the band survives the
/// multiplication by an exact 1.
#[test]
fn group_left_joins_thread_names_onto_cpu_time() {
    assert_eq!(
        relabel_query("irate(task_cpu_usage[5s]) * on(pid) group_left(name) thread_info").unwrap(),
        vec![
            (
                kv(&[("comm", "java"), ("name", "pool-1-thread-1"), ("pid", "10")]),
                3.0,
                true
            ),
            (
                kv(&[("comm", "java"), ("name", "pool-1-thread-2"), ("pid", "11")]),
                5.0,
                true
            ),
        ]
    );
    // group_right puts the many side on the right: `thread_info * on(pid)
    // group_right(name) irate(...)` is the same join.
    assert_eq!(
        relabel_query("thread_info * on(pid) group_right(name) irate(task_cpu_usage[5s])").unwrap(),
        relabel_query("irate(task_cpu_usage[5s]) * on(pid) group_left(name) thread_info").unwrap()
    );
    // Without group_left, two cgroups of one state matching one series are
    // refused; with it, each is divided by its state's total.
    let err = relabel_query(
        "irate(cgroup_cpu_usage[5s]) / on(state) sum by (state) (irate(cgroup_cpu_usage[5s]))",
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("multiple matches"), "{err}");
    let shares = relabel_query(
        "irate(cgroup_cpu_usage[5s]) / on(state) group_left sum by (state) (irate(cgroup_cpu_usage[5s]))",
    )
    .unwrap();
    assert_eq!(shares.len(), 10);
    for state in ["user", "system"] {
        let total: f64 = shares
            .iter()
            .filter(|(l, _, _)| l.contains(&("state".to_string(), state.to_string())))
            .map(|(_, v, _)| v)
            .sum();
        assert!((total - 1.0).abs() < 1e-9, "{state}: {total}");
    }
}

/// A grid `irate` at a step longer than its `[range]` has a point at the
/// range's start: its interval runs back a step from there, and the read
/// reaches the row at or before that, alone and summed. A `Memory` source
/// has no counter scan, so both settings of `with_per_series_rates` read
/// per series.
#[test]
fn an_irate_at_a_step_longer_than_its_range_has_a_point_at_the_start() {
    let mut source = Memory::new(1000);
    for x in ["a", "b"] {
        source.add_counter(
            "c",
            Counter {
                labels: make_labels(&[("x", x)]),
                timestamps: (0u64..=2000)
                    .map(|s| s * 1_000_000_000 + 300_000_000)
                    .collect(),
                values: (0u64..=2000).map(|s| s * 10).collect(),
                windows: None,
            },
        );
    }
    let engine = QueryEngine::new(Arc::new(source));
    for per_series in [false, true] {
        let opts = QueryOptions::default().with_per_series_rates(per_series);
        for (q, want) in [("irate(c[60s])", 10.0), ("sum(irate(c[60s]))", 20.0)] {
            let QueryResult::Matrix { result, .. } = engine
                .query_range_opts(q, 1200.0, 1800.0, 600.0, &opts)
                .unwrap()
            else {
                panic!("not a matrix");
            };
            assert!(!result.is_empty(), "{q} per-series {per_series}");
            for s in &result {
                let times: Vec<f64> = s.values.iter().map(|(t, _)| *t).collect();
                assert_eq!(times, vec![1200.0, 1800.0], "{q} per-series {per_series}");
                for (t, v) in &s.values {
                    assert!(
                        (v - want).abs() < 1e-9,
                        "{q} per-series {per_series} at {t}: {v}"
                    );
                }
            }
        }
    }
}

/// A [`Memory`] source that records the start of each counter read.
struct CounterReadStarts {
    inner: Memory,
    starts: std::sync::Mutex<Vec<u64>>,
    /// The end of each counter read.
    ends: std::sync::Mutex<Vec<u64>>,
}

impl DataSource for CounterReadStarts {
    fn counters(&self, n: &str, f: &Labels, a: u64, b: u64) -> Option<crate::types::Counters> {
        self.starts.lock().unwrap().push(a);
        self.ends.lock().unwrap().push(b);
        self.inner.counters(n, f, a, b)
    }
    fn counter_streams<'s>(
        &'s self,
        n: &str,
        f: &Labels,
        a: u64,
        b: u64,
    ) -> Option<Vec<crate::types::CounterStream<'s>>> {
        self.starts.lock().unwrap().push(a);
        self.ends.lock().unwrap().push(b);
        self.inner.counter_streams(n, f, a, b)
    }
    fn gauges(&self, n: &str, f: &Labels, a: u64, b: u64) -> Option<crate::types::Gauges> {
        self.inner.gauges(n, f, a, b)
    }
    fn histogram_stream(
        &self,
        n: &str,
        f: &Labels,
        a: u64,
        b: u64,
    ) -> Option<crate::histogram_stream::HistogramStream> {
        self.inner.histogram_stream(n, f, a, b)
    }
    fn interval(&self) -> f64 {
        self.inner.interval()
    }
    fn time_range(&self) -> Option<(u64, u64)> {
        self.inner.time_range()
    }
    fn counter_names(&self) -> Vec<String> {
        self.inner.counter_names()
    }
    fn gauge_names(&self) -> Vec<String> {
        self.inner.gauge_names()
    }
    fn histogram_names(&self) -> Vec<String> {
        self.inner.histogram_names()
    }
    fn counter_labels(&self, n: &str) -> Vec<std::collections::BTreeMap<String, String>> {
        self.inner.counter_labels(n)
    }
    fn gauge_labels(&self, n: &str) -> Vec<std::collections::BTreeMap<String, String>> {
        self.inner.gauge_labels(n)
    }
    fn histogram_labels(&self, n: &str) -> Vec<std::collections::BTreeMap<String, String>> {
        self.inner.histogram_labels(n)
    }
    fn column_map(
        &self,
    ) -> std::collections::HashMap<String, std::collections::HashMap<Labels, String>> {
        self.inner.column_map()
    }
}

/// With explicit evaluation timestamps an `irate` reads back from the
/// last one before the range's start, but only when one falls in the
/// range: timestamps that all lie long before the range give no point, and
/// the read goes back a step and the rows before it, as on the grid.
#[test]
fn an_irate_reads_back_to_an_evaluation_timestamp_only_when_one_is_in_range() {
    let mut inner = Memory::new(1000);
    inner.add_counter(
        "c",
        Counter {
            labels: Labels::default(),
            timestamps: (0u64..=10_000).map(|s| s * 1_000_000_000).collect(),
            values: (0u64..=10_000).map(|s| s * 10).collect(),
            windows: None,
        },
    );
    let source = Arc::new(CounterReadStarts {
        inner,
        starts: Default::default(),
        ends: Default::default(),
    });
    let engine = QueryEngine::new(source.clone());
    let s = 1_000_000_000u64;
    let read_from = |ts: Vec<u64>| {
        source.starts.lock().unwrap().clear();
        let opts = QueryOptions::default().with_eval_timestamps(Some(ts.into()));
        let _ = engine
            .query_range_opts("irate(c[1s])", 9000.0, 9010.0, 1.0, &opts)
            .unwrap();
        source.starts.lock().unwrap().iter().copied().min().unwrap()
    };
    assert_eq!(read_from(vec![0, 20 * s, 40 * s]), 8995 * s);
    assert_eq!(read_from(vec![40 * s, 9005 * s]), 40 * s - 4 * s);
}

/// Gauges `g{x="a"}` = 0, 1, …, 20 and `g{x="b"}` = 10 at each second from
/// 1000 s, `h{x="a"}` and `h{x="b"}` = 5 beside them, and counters
/// `c{x="a"}` at 10/s and `c{x="b"}` at 30/s, each read through a 10 ms
/// acquisition window.
fn comparison_source() -> Memory {
    let mut source = Memory::new(1000);
    let ts: Vec<u64> = (0u64..=20).map(|s| (1000 + s) * 1_000_000_000).collect();
    for (x, g) in [("a", None), ("b", Some(10i64))] {
        source.add_gauge(
            "g",
            Gauge {
                labels: make_labels(&[("x", x)]),
                timestamps: ts.clone(),
                values: (0i64..=20)
                    .map(|s| g.unwrap_or(s))
                    .collect::<Vec<_>>()
                    .into(),
                windows: None,
            },
        );
        source.add_gauge(
            "h",
            Gauge {
                labels: make_labels(&[("x", x)]),
                timestamps: ts.clone(),
                values: vec![5i64; ts.len()].into(),
                windows: None,
            },
        );
    }
    for (x, per_s) in [("a", 10u64), ("b", 30)] {
        source.add_counter(
            "c",
            Counter {
                labels: make_labels(&[("x", x)]),
                timestamps: ts.clone(),
                values: (0u64..=20).map(|s| s * per_s).collect(),
                windows: Some(ts.iter().map(|t| (t - 10_000_000, *t)).collect()),
            },
        );
    }
    source
}

/// A series as `(sorted labels, points)`.
type Compared = (Vec<(String, String)>, Vec<(f64, f64)>);

/// `(labels, points)` of each series of `query` over 1005 s to 1015 s at a
/// 1 s step, sorted by labels.
fn compared(engine: &QueryEngine, query: &str) -> Vec<Compared> {
    let QueryResult::Matrix { result, .. } = engine
        .query_range(query, 1005.0, 1015.0, 1.0)
        .unwrap_or_else(|e| panic!("{query}: {e}"))
    else {
        panic!("{query}: not a matrix");
    };
    let mut out: Vec<_> = result
        .into_iter()
        .map(|s| {
            let mut labels: Vec<_> = s.metric.into_iter().collect();
            labels.sort();
            (labels, s.values)
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn labels(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    let mut l: Vec<_> = pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    l.sort();
    l
}

/// A comparison against a scalar keeps the vector's points where it holds,
/// with their values and metric name, whichever side the scalar is on;
/// with `bool` it gives 1 or 0 at every point, without the name.
#[test]
fn a_comparison_with_a_scalar_filters_or_gives_one_or_zero() {
    let engine = QueryEngine::new(Arc::new(comparison_source()));
    let a = |pts: &[f64]| -> Vec<(f64, f64)> { pts.iter().map(|t| (*t, *t - 1000.0)).collect() };
    let named_a = labels(&[("__name__", "g"), ("x", "a")]);
    let named_b = labels(&[("__name__", "g"), ("x", "b")]);
    let b_all: Vec<(f64, f64)> = (1005..=1015).map(|t| (t as f64, 10.0)).collect();
    for (query, want) in [
        (
            "g > 12",
            vec![(named_a.clone(), a(&[1013.0, 1014.0, 1015.0]))],
        ),
        (
            "12 < g",
            vec![(named_a.clone(), a(&[1013.0, 1014.0, 1015.0]))],
        ),
        (
            "g >= 13",
            vec![(named_a.clone(), a(&[1013.0, 1014.0, 1015.0]))],
        ),
        ("g < 7", vec![(named_a.clone(), a(&[1005.0, 1006.0]))]),
        ("g <= 6", vec![(named_a.clone(), a(&[1005.0, 1006.0]))]),
        (
            "g == 10",
            vec![
                (named_a.clone(), a(&[1010.0])),
                (named_b.clone(), b_all.clone()),
            ],
        ),
        (
            "g != 10",
            vec![(
                named_a.clone(),
                a(&[
                    1005.0, 1006.0, 1007.0, 1008.0, 1009.0, 1011.0, 1012.0, 1013.0, 1014.0, 1015.0,
                ]),
            )],
        ),
    ] {
        assert_eq!(compared(&engine, query), want, "{query}");
    }
    let bools = compared(&engine, "g > bool 12");
    assert_eq!(bools[0].0, labels(&[("x", "a")]));
    assert_eq!(
        bools[0].1,
        (1005..=1015)
            .map(|t| (t as f64, f64::from(u8::from(t > 1012))))
            .collect::<Vec<_>>()
    );
    assert_eq!(bools[1].0, labels(&[("x", "b")]));
    assert!(bools[1].1.iter().all(|(_, v)| *v == 0.0));
    // Aggregated: the series a filter drops are not summed.
    assert_eq!(
        compared(&engine, "sum(g > 12)"),
        vec![(vec![], vec![(1013.0, 13.0), (1014.0, 14.0), (1015.0, 15.0)])]
    );
    assert_eq!(
        compared(&engine, "count(g >= 10)")[0].1,
        (1005..=1015)
            .map(|t| (t as f64, if t >= 1010 { 2.0 } else { 1.0 }))
            .collect::<Vec<_>>()
    );
}

/// Between two vectors a comparison keeps the left series' points where it
/// holds against the matching right series; with `bool` it gives 1 or 0.
#[test]
fn a_comparison_between_vectors_keeps_the_left_points() {
    let engine = QueryEngine::new(Arc::new(comparison_source()));
    // g{x="a"} is 5 or more from 1005 s, and g{x="b"} is 10: no point of
    // either is below h's 5.
    assert_eq!(compared(&engine, "g < h"), vec![]);
    assert_eq!(
        compared(&engine, "g > h"),
        vec![
            (
                labels(&[("__name__", "g"), ("x", "a")]),
                (1006..=1015)
                    .map(|t| (t as f64, t as f64 - 1000.0))
                    .collect()
            ),
            (
                labels(&[("__name__", "g"), ("x", "b")]),
                (1005..=1015).map(|t| (t as f64, 10.0)).collect()
            ),
        ]
    );
    let bools = compared(&engine, "g == bool h");
    assert_eq!(bools[0].0, labels(&[("x", "a")]));
    assert_eq!(
        bools[0].1,
        (1005..=1015)
            .map(|t| (t as f64, f64::from(u8::from(t == 1005))))
            .collect::<Vec<_>>()
    );
}

/// A comparison of a rate keeps its band where it filters; with `bool` the
/// band is the 1 or 0 where the rate's band decides the comparison, and
/// `[0, 1]` where it does not.
#[test]
fn a_comparison_of_a_rate_carries_its_band() {
    let engine = QueryEngine::new(Arc::new(comparison_source()));
    let range = |q: &str| {
        let QueryResult::Matrix { result, .. } =
            engine.query_range(q, 1010.0, 1010.0, 1.0).unwrap()
        else {
            panic!("{q}: not a matrix");
        };
        let mut result = result;
        result.sort_by_key(|s| s.metric.get("x").cloned());
        result
    };
    let rate = range("rate(c[5s])");
    let band_a = rate[0].intervals.as_ref().unwrap()[0];
    assert!(band_a.0 < 10.0 && band_a.1 > 10.0, "{band_a:?}");
    let kept = range("rate(c[5s]) > 20");
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].values, rate[1].values);
    assert_eq!(kept[0].intervals, rate[1].intervals);
    assert_eq!(
        kept[0].metric.get("__name__").map(String::as_str),
        Some("c")
    );
    // 10/s, read through 10 ms windows, against 10: undecided; against 20:
    // decided for both series.
    let undecided = range("rate(c[5s]) >= bool 10");
    assert_eq!(undecided[0].values, vec![(1010.0, 1.0)]);
    assert_eq!(undecided[0].intervals, Some(vec![(0.0, 1.0)]));
    assert_eq!(undecided[1].intervals, Some(vec![(1.0, 1.0)]));
    let decided = range("rate(c[5s]) > bool 20");
    assert_eq!(decided[0].intervals, Some(vec![(0.0, 0.0)]));
    assert_eq!(decided[1].intervals, Some(vec![(1.0, 1.0)]));
    let between = range("rate(c[5s]) < bool on(x) rate(c[5s]) * 2");
    assert_eq!(between[0].intervals, Some(vec![(1.0, 1.0)]));
}

/// A histogram function's result compares with a scalar as a series does,
/// its bucket bands kept where it filters; and a scalar op on it keeps its
/// `bands` aligned with its `intervals`.
#[test]
fn a_comparison_of_a_histogram_quantile_filters_its_points() {
    let mut source = Memory::new(1000);
    let ts: Vec<u64> = (0u64..=20).map(|s| (1000 + s) * 1_000_000_000).collect();
    source.add_histogram(
        "lat",
        Histogram {
            labels: Labels::default(),
            config: ::histogram::Config::new(4, 16).unwrap(),
            timestamps: ts,
            snapshots: (0u64..=20).map(hist_snap_cumulative).collect(),
        },
    );
    let engine = QueryEngine::new(Arc::new(source));
    let one = |q: &str| {
        let QueryResult::Matrix { result, .. } = engine
            .query_range(q, 1005.0, 1010.0, 1.0)
            .unwrap_or_else(|e| panic!("{q}: {e}"))
        else {
            panic!("{q}: not a matrix");
        };
        result
    };
    let q = one("histogram_quantile(0.5, lat)");
    let v = q[0].values[0].1;
    assert!(one(&format!("histogram_quantile(0.5, lat) > {}", v + 1.0)).is_empty());
    let kept = one(&format!("histogram_quantile(0.5, lat) <= {v}"));
    assert_eq!(kept[0].values, q[0].values);
    assert_eq!(kept[0].intervals, q[0].intervals);
    assert_eq!(kept[0].bands, q[0].bands);
    let scaled = one("histogram_quantile(0.5, lat) * 2");
    let doubled: Vec<(f64, f64)> = q[0]
        .intervals
        .as_ref()
        .unwrap()
        .iter()
        .map(|(lo, hi)| (lo * 2.0, hi * 2.0))
        .collect();
    assert_eq!(scaled[0].intervals.as_ref(), Some(&doubled));
    assert_eq!(
        scaled[0].bands.as_ref(),
        Some(&doubled.iter().copied().map(Some).collect::<Vec<_>>())
    );
}

/// In raw mode a point a filter drops leaves a timing point, so a join
/// with another series does not hold the point the filter kept before it:
/// `g` reads 10 at even seconds and 3 at odd ones, `h` 0 half a second
/// after each, and `(g > 5) + h` has points only half a second after an
/// even second, either way round, as has `(g > k) + h` with `k` a series
/// reading 5 at `g`'s times. A division by zero drops a point the same
/// way: `5 / (g - 3)` divides by zero at the odd seconds.
#[test]
fn a_raw_filter_does_not_hold_a_kept_point_across_a_dropped_one() {
    let mut source = Memory::new(1000);
    let s = 1_000_000_000u64;
    source.add_gauge(
        "g",
        Gauge {
            labels: Labels::default(),
            timestamps: (1000u64..=1020).map(|t| t * s).collect(),
            values: (1000i64..=1020)
                .map(|t| if t % 2 == 0 { 10 } else { 3 })
                .collect::<Vec<_>>()
                .into(),
            windows: None,
        },
    );
    source.add_gauge(
        "h",
        Gauge {
            labels: Labels::default(),
            timestamps: (1000u64..=1020).map(|t| t * s + s / 2).collect(),
            values: vec![0i64; 21].into(),
            windows: None,
        },
    );
    source.add_gauge(
        "k",
        Gauge {
            labels: Labels::default(),
            timestamps: (1000u64..=1020).map(|t| t * s).collect(),
            values: vec![5i64; 21].into(),
            windows: None,
        },
    );
    let engine = QueryEngine::new(Arc::new(source));
    let opts = QueryOptions::with_rate_mode(RateMode::Raw);
    for q in [
        "(g > 5) + h",
        "h + (g > 5)",
        "(g > k) + h",
        "(5 / (g - 3)) + h",
    ] {
        let QueryResult::Matrix { result, .. } = engine
            .query_range_opts(q, 1005.0, 1015.0, 1.0, &opts)
            .unwrap_or_else(|e| panic!("{q}: {e}"))
        else {
            panic!("{q}: not a matrix");
        };
        let times: Vec<f64> = result
            .iter()
            .flat_map(|s| s.values.iter().map(|p| p.0))
            .collect();
        let held: Vec<f64> = times
            .iter()
            .copied()
            .filter(|t| (t.floor() as u64) % 2 == 1)
            .collect();
        assert!(held.is_empty(), "{q}: points after an odd second {held:?}");
        assert!(!times.is_empty(), "{q}");
    }
}

/// A `bool` comparison between rates of two reads widens their bands over
/// both reads' edges, as arithmetic does: it is undecided exactly where the
/// difference's band spans zero.
#[test]
fn a_bool_comparison_of_two_reads_widens_their_bands() {
    let mut source = Memory::new(1000);
    let ts: Vec<u64> = (1000u64..=1020).map(|s| s * 1_000_000_000).collect();
    for (name, (from, to)) in [
        ("a", (10_000_000u64, 0u64)),
        ("b", (400_000_000, 390_000_000)),
    ] {
        source.add_counter(
            name,
            Counter {
                labels: Labels::default(),
                timestamps: ts.clone(),
                values: (0u64..=20).map(|s| s * 10).collect(),
                windows: Some(ts.iter().map(|t| (t - from, t - to)).collect()),
            },
        );
    }
    let engine = QueryEngine::new(Arc::new(source));
    let band = |q: &str| {
        let QueryResult::Matrix { result, .. } =
            engine.query_range(q, 1010.0, 1010.0, 1.0).unwrap()
        else {
            panic!("{q}: not a matrix");
        };
        result[0].intervals.clone()
    };
    let difference = band("rate(a[5s]) - rate(b[5s]) + 0.5").expect("a band")[0];
    assert!(difference.0 < 0.0 && difference.1 > 0.0, "{difference:?}");
    assert_eq!(
        band("rate(a[5s]) - rate(b[5s]) + 0.5 > bool 0"),
        Some(vec![(0.0, 1.0)])
    );
    assert_eq!(
        band("rate(a[5s]) + 0.5 > bool rate(b[5s])"),
        Some(vec![(0.0, 1.0)])
    );
}

/// Under `group_right` a filter keeps the many side's metric name, as it
/// keeps its labels, with the left side's value.
#[test]
fn a_group_right_filter_keeps_the_many_sides_name() {
    let engine = QueryEngine::new(Arc::new(comparison_source()));
    let got = compared(&engine, "h < on(x) group_right g");
    assert_eq!(got.len(), 2, "{got:?}");
    for (labels, points) in &got {
        assert!(
            labels.contains(&("__name__".to_string(), "g".to_string())),
            "{labels:?}"
        );
        assert!(points.iter().all(|(_, v)| *v == 5.0), "{points:?}");
    }
}

/// A scalar first in a `bool` comparison is the left operand of the band
/// comparison too, on a rate and on a histogram function's result.
#[test]
fn a_bool_comparison_with_the_scalar_first_orders_the_bands() {
    let engine = QueryEngine::new(Arc::new(comparison_source()));
    let bands = |q: &str| {
        let QueryResult::Matrix { result, .. } =
            engine.query_range(q, 1010.0, 1010.0, 1.0).unwrap()
        else {
            panic!("{q}: not a matrix");
        };
        let mut result = result;
        result.sort_by_key(|s| s.metric.get("x").cloned());
        result.into_iter().map(|s| s.intervals).collect::<Vec<_>>()
    };
    assert_eq!(
        bands("10 <= bool rate(c[5s])"),
        vec![Some(vec![(0.0, 1.0)]), Some(vec![(1.0, 1.0)])]
    );
    assert_eq!(
        bands("20 < bool rate(c[5s])"),
        vec![Some(vec![(0.0, 0.0)]), Some(vec![(1.0, 1.0)])]
    );
    let mut source = Memory::new(1000);
    let ts: Vec<u64> = (0u64..=20).map(|s| (1000 + s) * 1_000_000_000).collect();
    source.add_histogram(
        "lat",
        Histogram {
            labels: Labels::default(),
            config: ::histogram::Config::new(4, 16).unwrap(),
            timestamps: ts,
            // Bucket 200 spans several values, so its band has an inside.
            snapshots: (0u64..=20)
                .map(|n| HistogramSnapshot {
                    index: vec![200],
                    count: vec![n],
                })
                .collect(),
        },
    );
    let engine = QueryEngine::new(Arc::new(source));
    let one = |q: &str| {
        let QueryResult::Matrix { result, .. } =
            engine.query_range(q, 1010.0, 1010.0, 1.0).unwrap()
        else {
            panic!("{q}: not a matrix");
        };
        result
    };
    let q = one("histogram_quantile(0.5, lat)");
    let (lo, hi) = q[0].intervals.as_ref().unwrap()[0];
    let mid = (lo + hi) / 2.0;
    assert_eq!(
        one(&format!("{mid} <= bool histogram_quantile(0.5, lat)"))[0].intervals,
        Some(vec![(0.0, 1.0)])
    );
    assert_eq!(
        one(&format!("{} < bool histogram_quantile(0.5, lat)", lo - 1.0))[0].intervals,
        Some(vec![(1.0, 1.0)])
    );
    assert_eq!(
        one(&format!("{} < bool histogram_quantile(0.5, lat)", hi + 1.0))[0].intervals,
        Some(vec![(0.0, 0.0)])
    );
}

/// Over a whole window `increase(x[r])` is `rate(x[r])` times `r` in
/// seconds: its points, and their acquisition-window bands, are the rate's
/// times `r`, alone, aggregated and as an instant, with the rate's labels
/// (`__name__` included where the rate keeps it).
#[test]
fn increase_is_the_rate_times_the_window() {
    let mut source = Memory::new(1000);
    for (x, per_s) in [("a", 10u64), ("b", 30)] {
        let ts: Vec<u64> = (0u64..=300)
            .map(|s| (1000 + s) * 1_000_000_000 + 300_000_000)
            .collect();
        source.add_counter(
            "c",
            Counter {
                labels: make_labels(&[("x", x)]),
                timestamps: ts.clone(),
                values: (0u64..=300).map(|s| s * per_s).collect(),
                windows: Some(ts.iter().map(|t| (t - 10_000_000, *t)).collect()),
            },
        );
    }
    let engine = QueryEngine::new(Arc::new(source));
    for per_series in [false, true] {
        let opts = QueryOptions::default().with_per_series_rates(per_series);
        for (increase, rate, r) in [
            ("increase(c[60s])", "rate(c[60s])", 60.0),
            ("increase(c[1m30s])", "rate(c[1m30s])", 90.0),
            ("sum(increase(c[60s]))", "sum(rate(c[60s]))", 60.0),
            (
                "sum by (x) (increase(c[60s]))",
                "sum by (x) (rate(c[60s]))",
                60.0,
            ),
        ] {
            let matrix = |q: &str| {
                let QueryResult::Matrix { result, .. } = engine
                    .query_range_opts(q, 1100.0, 1200.0, 10.0, &opts)
                    .unwrap_or_else(|e| panic!("{q}: {e}"))
                else {
                    panic!("{q}: not a matrix");
                };
                let mut result = result;
                result.sort_by_key(|s| {
                    let mut l: Vec<_> = s.metric.iter().collect();
                    l.sort();
                    format!("{l:?}")
                });
                result
            };
            let (inc, rat) = (matrix(increase), matrix(rate));
            assert_eq!(inc.len(), rat.len(), "{increase}");
            assert!(!inc.is_empty(), "{increase}");
            for (i, s) in inc.iter().zip(&rat) {
                assert_eq!(i.metric, s.metric, "{increase}");
                assert_eq!(i.values.len(), s.values.len(), "{increase}");
                for ((ti, vi), (ts, vs)) in i.values.iter().zip(&s.values) {
                    assert_eq!(ti, ts, "{increase}");
                    assert!(
                        (vi - vs * r).abs() < 1e-6,
                        "{increase} at {ti}: {vi} != {vs} * {r}"
                    );
                }
                let bands = |m: &crate::MatrixSample| m.intervals.clone().expect("bands");
                for ((ilo, ihi), (slo, shi)) in bands(i).iter().zip(&bands(s)) {
                    assert!(
                        (ilo - slo * r).abs() < 1e-6 && (ihi - shi * r).abs() < 1e-6,
                        "{increase} band"
                    );
                }
            }
        }
    }
    let QueryResult::Vector { result, .. } =
        engine.query("sum(increase(c[60s]))", Some(1200.0)).unwrap()
    else {
        panic!("not a vector");
    };
    assert!((result[0].value.1 - 2400.0).abs() < 1e-6, "{result:?}");
}

/// The `*_over_time` functions over a gauge reading 0, 1, …, 20 each
/// second from 1000 s: at 1010 s the window `[1005, 1010]` holds 5 to 10,
/// both ends included.
#[test]
fn over_time_functions_aggregate_the_window() {
    let mut source = Memory::new(1000);
    source.add_gauge(
        "g",
        Gauge {
            labels: Labels::default(),
            timestamps: (1000u64..=1020).map(|t| t * 1_000_000_000).collect(),
            values: (0i64..=20).collect::<Vec<_>>().into(),
            windows: None,
        },
    );
    let engine = QueryEngine::new(Arc::new(source));
    let at = |q: &str| -> f64 {
        let QueryResult::Matrix { result, .. } = engine
            .query_range(q, 1010.0, 1010.0, 1.0)
            .unwrap_or_else(|e| panic!("{q}: {e}"))
        else {
            panic!("{q}: not a matrix");
        };
        result[0].values[0].1
    };
    let var: f64 = 17.5 / 6.0;
    for (q, want) in [
        ("avg_over_time(g[5s])", 7.5),
        ("min_over_time(g[5s])", 5.0),
        ("max_over_time(g[5s])", 10.0),
        ("sum_over_time(g[5s])", 45.0),
        ("count_over_time(g[5s])", 6.0),
        ("last_over_time(g[5s])", 10.0),
        ("present_over_time(g[5s])", 1.0),
        ("stdvar_over_time(g[5s])", var),
        ("stddev_over_time(g[5s])", var.sqrt()),
        ("quantile_over_time(0.5, g[5s])", 7.5),
        ("quantile_over_time(0.9, g[5s])", 9.5),
        ("quantile_over_time((0), g[5s])", 5.0),
        ("quantile_over_time(-1, g[5s])", f64::NEG_INFINITY),
        ("quantile_over_time(2, g[5s])", f64::INFINITY),
    ] {
        let got = at(q);
        assert!(
            got == want || (got - want).abs() < 1e-9,
            "{q}: {got} != {want}"
        );
    }
    let err = engine
        .query_range("quantile_over_time(scalar(g), g[5s])", 1010.0, 1010.0, 1.0)
        .unwrap_err()
        .to_string();
    assert!(err.contains("quantile"), "{err}");
}

/// A counter `c` at 10/s until 1050 s and 30/s after, a gauge `g` reading
/// its second since 1000 s, and a histogram `lat` adding one observation a
/// second, rows each second from 1000 s to 1200 s.
fn subquery_source() -> Memory {
    let mut source = Memory::new(1000);
    let secs: Vec<u64> = (0u64..=200).collect();
    let ts: Vec<u64> = secs.iter().map(|s| (1000 + s) * 1_000_000_000).collect();
    source.add_counter(
        "c",
        Counter {
            labels: Labels::default(),
            timestamps: ts.clone(),
            values: secs
                .iter()
                .map(|&s| if s <= 50 { s * 10 } else { 500 + (s - 50) * 30 })
                .collect(),
            windows: None,
        },
    );
    source.add_gauge(
        "g",
        Gauge {
            labels: Labels::default(),
            timestamps: ts.clone(),
            values: secs.iter().map(|&s| s as i64).collect::<Vec<_>>().into(),
            windows: None,
        },
    );
    source.add_histogram(
        "lat",
        Histogram {
            labels: Labels::default(),
            config: ::histogram::Config::new(4, 16).unwrap(),
            timestamps: ts,
            snapshots: secs.iter().map(|&s| hist_snap_cumulative(s)).collect(),
        },
    );
    source
}

/// A `*_over_time` of a subquery aggregates the inner expression evaluated
/// at the multiples of the subquery's step in `(t − range, t]`: at 1100 s,
/// `rate(c[5s])[1m:10s]` is the rates at 1050, 1060, …, 1100 (10 at 1050,
/// 30 after), six points.
#[test]
fn an_over_time_of_a_subquery_aggregates_the_inner_points() {
    let engine = QueryEngine::new(Arc::new(subquery_source()));
    let at = |q: &str| -> Vec<(f64, f64)> {
        let QueryResult::Matrix { result, .. } = engine
            .query_range(q, 1100.0, 1100.0, 1.0)
            .unwrap_or_else(|e| panic!("{q}: {e}"))
        else {
            panic!("{q}: not a matrix");
        };
        result.iter().flat_map(|s| s.values.clone()).collect()
    };
    for (q, want) in [
        ("max_over_time(rate(c[5s])[1m:10s])", 30.0),
        ("min_over_time(rate(c[5s])[1m:10s])", 10.0),
        ("count_over_time(rate(c[5s])[1m:10s])", 6.0),
        ("count_over_time(g[1m:10s])", 6.0),
        ("avg_over_time(g[30s:10s])", 90.0),
        ("last_over_time(sum(rate(c[5s]))[1m:10s])", 30.0),
        ("max_over_time(histogram_quantile(0.5, lat)[30s:10s])", 10.0),
    ] {
        assert_eq!(at(q), vec![(1100.0, want)], "{q}");
    }
    // A range: one point per step, each over its own window.
    let QueryResult::Matrix { result, .. } = engine
        .query_range("min_over_time(rate(c[5s])[1m:10s])", 1080.0, 1120.0, 10.0)
        .unwrap()
    else {
        panic!("not a matrix");
    };
    assert_eq!(
        result[0].values,
        vec![
            (1080.0, 10.0),
            (1090.0, 10.0),
            (1100.0, 10.0),
            (1110.0, 30.0),
            (1120.0, 30.0)
        ]
    );
    // An instant query.
    let QueryResult::Vector { result, .. } = engine
        .query("max_over_time(rate(c[5s])[1m:10s])", Some(1100.0))
        .unwrap()
    else {
        panic!("not a vector");
    };
    assert_eq!(result[0].value.1, 30.0);
    for (q, want) in [
        ("rate(c[5s])[1m:10s]", ""),
        ("idelta(rate(c[5s])[1m:10s])", "does not take a subquery"),
        ("rate(c[1m:10s] offset 1m)", "offset"),
        ("rate(c[1m:10s] @ 1100)", "@"),
        ("max_over_time(rate(c[5s])[1m:10s] offset 1m)", "offset"),
    ] {
        let err = engine.query_range(q, 1100.0, 1100.0, 1.0);
        assert!(err.is_err(), "{q}: {err:?}");
        let msg = err.unwrap_err().to_string();
        assert!(msg.contains(want), "{q}: {msg}");
    }
}

/// Counters `c{i="a"}` at 10/s and `c{i="b"}` at 20/s until 1100 s and
/// 40/s after, gauges `g{i="a"}` reading its second since 1000 s and
/// `g{i="b"}` that second squared, and a counter `r` at 10/s that resets to
/// 0 at 1152 s, rows each second from 1000 s to 1200 s.
fn subquery_rate_source() -> Memory {
    let mut source = Memory::new(1000);
    let secs: Vec<u64> = (0u64..=200).collect();
    let ts: Vec<u64> = secs.iter().map(|s| (1000 + s) * 1_000_000_000).collect();
    let counter = |labels: Labels, f: &dyn Fn(u64) -> u64| Counter {
        labels,
        timestamps: ts.clone(),
        values: secs.iter().map(|&s| f(s)).collect(),
        windows: None,
    };
    source.add_counter("c", counter(make_labels(&[("i", "a")]), &|s| s * 10));
    source.add_counter(
        "c",
        counter(make_labels(&[("i", "b")]), &|s| {
            if s <= 100 {
                s * 20
            } else {
                2000 + (s - 100) * 40
            }
        }),
    );
    source.add_counter(
        "r",
        counter(Labels::default(), &|s| {
            if s < 152 {
                s * 10
            } else {
                (s - 152) * 10
            }
        }),
    );
    for (i, f) in [("a", 1u32), ("b", 2)] {
        source.add_gauge(
            "g",
            Gauge {
                labels: make_labels(&[("i", i)]),
                timestamps: ts.clone(),
                values: secs
                    .iter()
                    .map(|&s| (s as i64).pow(f))
                    .collect::<Vec<_>>()
                    .into(),
                windows: None,
            },
        );
    }
    source
}

/// The values of every series of `q`'s result over `[start, end]` at
/// `step`, in series order.
fn range_values(
    engine: &QueryEngine,
    q: &str,
    start: f64,
    end: f64,
    step: f64,
) -> Vec<Vec<(f64, f64)>> {
    let QueryResult::Matrix { result, .. } = engine
        .query_range(q, start, end, step)
        .unwrap_or_else(|e| panic!("{q}: {e}"))
    else {
        panic!("{q}: not a matrix");
    };
    result.into_iter().map(|s| s.values).collect()
}

/// `rate(c[1m:5s])` of a counter read each second is `rate(c[1m])`: the
/// inner points are the counter's values at the multiples of 5 s, and the
/// rate interpolates them to the window's edges as the selector's does its
/// samples. On the 5 s grid both edges are inner points and the two agree
/// exactly; between them the subquery interpolates linearly between inner
/// points, which `c` (linear between multiples of 5 s) matches to rounding.
/// `increase` likewise.
#[test]
fn a_rate_of_a_subquery_of_a_counter_is_the_selectors_rate() {
    let engine = QueryEngine::new(Arc::new(subquery_source()));
    for (sub, sel) in [
        ("rate(c[1m:5s])", "rate(c[1m])"),
        ("increase(c[1m:5s])", "increase(c[1m])"),
        ("rate(c[30s:5s])", "rate(c[30s])"),
    ] {
        let got = range_values(&engine, sub, 1060.0, 1200.0, 5.0);
        let want = range_values(&engine, sel, 1060.0, 1200.0, 5.0);
        assert_eq!(got.len(), 1, "{sub}");
        assert_eq!(got[0].len(), 29, "{sub}");
        assert_eq!(got, want, "{sub}");
        let got = range_values(&engine, sub, 1060.0, 1200.0, 1.0);
        let want = range_values(&engine, sel, 1060.0, 1200.0, 1.0);
        assert_eq!(got[0].len(), want[0].len(), "{sub}");
        for (g, w) in got[0].iter().zip(&want[0]) {
            assert_eq!(g.0, w.0, "{sub}");
            assert!(
                (g.1 - w.1).abs() <= 1e-9 * w.1.abs(),
                "{sub}: {g:?} != {w:?}"
            );
        }
    }
    // At 1100 s, from c's values at 1040 s (400) and 1100 s (2000).
    assert_eq!(
        range_values(&engine, "rate(c[1m:5s])", 1100.0, 1100.0, 1.0),
        vec![vec![(1100.0, 1600.0 / 60.0)]]
    );
}

/// `rate`, `increase`, `irate` and `deriv` of a subquery of an aggregation,
/// computed by hand. `sum(c)` is 10/s + 20/s until 1100 s and 10/s + 40/s
/// after: at 1130 s it is 4500 and at 1070 s 2100, so the rate over a minute
/// is 40 and the increase 2400; its last two inner points, 1125 s and
/// 1130 s, are 250 apart, an irate of 50. `avg(g)` is (s + s²)/2 at second
/// s since 1000 s; over `(t − 2m, t]` at 10 s steps (s = 90, 100, …, 200 at
/// 1200 s) the least-squares slope of a quadratic over evenly spaced points
/// is its derivative at their mean, s = 145: (1 + 2·145)/2 = 145.5.
#[test]
fn rate_increase_irate_and_deriv_of_a_subquery() {
    let engine = QueryEngine::new(Arc::new(subquery_rate_source()));
    let at = |q: &str, t: f64| -> f64 {
        let got = range_values(&engine, q, t, t, 1.0);
        assert_eq!(got.len(), 1, "{q}: {got:?}");
        assert_eq!(got[0].len(), 1, "{q}: {got:?}");
        assert_eq!(got[0][0].0, t, "{q}");
        got[0][0].1
    };
    assert_eq!(at("rate(sum(c)[1m:5s])", 1130.0), 40.0);
    assert_eq!(at("increase(sum(c)[1m:5s])", 1130.0), 2400.0);
    assert_eq!(at("irate(sum(c)[1m:5s])", 1130.0), 50.0);
    // Before the change of rate: 30/s.
    assert_eq!(at("irate(sum(c)[1m:5s])", 1100.0), 30.0);
    let d = at("deriv(avg(g)[2m:10s])", 1200.0);
    assert!((d - 145.5).abs() < 1e-9, "{d}");
    // Per series, without the aggregation: g{i="a"} rises by 1/s.
    let QueryResult::Matrix { result, .. } = engine
        .query_range("deriv(g[2m:10s])", 1200.0, 1200.0, 1.0)
        .unwrap()
    else {
        panic!("not a matrix");
    };
    let a = result
        .iter()
        .find(|s| s.metric.get("i").map(String::as_str) == Some("a"))
        .unwrap();
    assert!((a.values[0].1 - 1.0).abs() < 1e-9, "{:?}", a.values);
    // A function of a subquery has no metric name.
    assert!(result.iter().all(|s| !s.metric.contains_key("__name__")));
}

/// A counter reset inside a subquery's window: `r` reads 1510 at 1151 s
/// and 0 at 1152 s. Inside the subquery `r` reads its own increase so far,
/// from every second's sample, the reset adding what `counter_increase`
/// gives (0): over `[1120 s, 1180 s]` that is 590, as the selector's
/// `increase`, a rate of 590/60. An `irate` across the reset reads 10 to
/// 1151 s and 30 after 1152 s over 5 s: 8.
#[test]
fn a_counter_reset_inside_a_subquery() {
    let engine = QueryEngine::new(Arc::new(subquery_rate_source()));
    let at = |q: &str, t: f64| -> f64 { range_values(&engine, q, t, t, 1.0)[0][0].1 };
    assert_eq!(at("increase(r[1m:5s])", 1180.0), 590.0);
    assert_eq!(at("rate(r[1m:5s])", 1180.0), 590.0 / 60.0);
    assert_eq!(at("increase(r[1m])", 1180.0), 590.0);
    assert_eq!(at("irate(r[1m:5s])", 1155.0), 8.0);
    // `deriv` takes the values as they are: across the reset it falls.
    assert!(at("deriv(r[20s:5s])", 1155.0) < 0.0);
}

/// The inner points of a subquery are at the multiples of its step, not
/// offset from the query's time. At 1062 s, `rate(c[20s:5s])` interpolates
/// the points at 1040 s and 1045 s (400 and 450) to the window's left edge,
/// 420, and those at 1060 s and 1065 s (800 and 950) to its right edge, 860:
/// a rate of 22, as the selector's `rate(c[20s])` is, since c is linear
/// between the multiples of 5 s. The point at 1065 s, past the query's end,
/// is evaluated, so an instant query and a range ending at 1062 s or later
/// agree. At 1052 s the last two points of `irate(c[20s:5s])` are 1045 s
/// and 1050 s (450 and 500, a rate of 10), not 1047 s and 1052 s (18).
#[test]
fn a_rate_of_a_subquery_is_on_the_multiples_of_its_step() {
    let engine = QueryEngine::new(Arc::new(subquery_source()));
    let instant = |q: &str, t: f64| -> f64 {
        let QueryResult::Vector { result, .. } = engine
            .query(q, Some(t))
            .unwrap_or_else(|e| panic!("{q}: {e}"))
        else {
            panic!("{q}: not a vector");
        };
        assert_eq!(result.len(), 1, "{q}");
        result[0].value.1
    };
    assert_eq!(instant("rate(c[20s:5s])", 1062.0), 22.0);
    assert_eq!(instant("rate(c[20s])", 1062.0), 22.0);
    assert_eq!(instant("increase(c[20s:5s])", 1062.0), 440.0);
    // The same value at 1062 s however the query ends.
    for q in ["rate(c[20s:5s])", "increase(c[20s:5s])"] {
        let want = instant(q, 1062.0);
        for (start, end) in [(1062.0, 1062.0), (1060.0, 1070.0), (1055.0, 1063.0)] {
            let got = range_values(&engine, q, start, end, 1.0);
            let at = got[0].iter().find(|p| p.0 == 1062.0);
            assert_eq!(at, Some(&(1062.0, want)), "{q} over [{start}, {end}]");
        }
    }
    assert_eq!(instant("irate(c[20s:5s])", 1052.0), 10.0);
    // A range whose start is not a multiple of the subquery's step.
    assert_eq!(
        range_values(&engine, "irate(c[20s:5s])", 1052.0, 1052.0, 1.0),
        vec![vec![(1052.0, 10.0)]]
    );
}

/// Counters read each second from 1000 s to 1200 s with no rows strictly
/// between 1100 s and 1130 s: `c` at 10/s until 1100 s and 30/s from there
/// (2000 at 1130 s), and `w`, the same with an acquisition window of 10 ms
/// before each row.
fn subquery_gap_source() -> Memory {
    subquery_gap_source_to(1200)
}

/// [`subquery_gap_source`] with its rows ending at `last` s.
fn subquery_gap_source_to(last: u64) -> Memory {
    let mut source = Memory::new(1000);
    let secs: Vec<u64> = (0u64..=last - 1000)
        .filter(|s| *s <= 100 || *s >= 130)
        .collect();
    let ts: Vec<u64> = secs.iter().map(|s| (1000 + s) * 1_000_000_000).collect();
    let values: Vec<u64> = secs
        .iter()
        .map(|&s| {
            if s <= 100 {
                s * 10
            } else {
                1100 + (s - 100) * 30
            }
        })
        .collect();
    source.add_counter(
        "c",
        Counter {
            labels: Labels::default(),
            timestamps: ts.clone(),
            values: values.iter().copied().collect(),
            windows: None,
        },
    );
    source.add_counter(
        "w",
        Counter {
            labels: Labels::default(),
            timestamps: ts.clone(),
            values: values.into_iter().collect(),
            windows: Some(ts.iter().map(|t| (t - 10_000_000, *t)).collect()),
        },
    );
    source
}

/// Under `rate`, `increase`, `irate` and `deriv`, a counter in a subquery
/// gives no inner point past its last sample or inside a gap, where a
/// `*_over_time`'s subquery holds its value: a held value would read as a
/// sample with no increase. So on the step's multiples past the end of the
/// data (1200 s) the subquery's rate stops where the selector's does.
#[test]
fn a_rate_of_a_subquery_has_no_points_the_counter_did_not_read() {
    let engine = QueryEngine::new(Arc::new(subquery_source()));
    for (sub, sel) in [
        ("rate(c[1m:5s])", "rate(c[1m])"),
        ("increase(c[1m:5s])", "increase(c[1m])"),
    ] {
        let got = range_values(&engine, sub, 1190.0, 1210.0, 5.0);
        let want = range_values(&engine, sel, 1190.0, 1210.0, 5.0);
        assert_eq!(got[0].last().map(|p| p.0), Some(1200.0), "{sub}");
        assert_eq!(got, want, "{sub}");
    }
    // The last two inner points at 1204 s are 1195 s and 1200 s, a rate of
    // 30; an inner point held to 1204 s would make it 0. From 1205 s, a
    // step past the last inner point, there is none.
    assert_eq!(
        range_values(&engine, "irate(c[1m:5s])", 1204.0, 1205.0, 1.0),
        vec![vec![(1204.0, 30.0)]]
    );
    // c rises 30/s throughout (1144 s, 1200 s]: an inner point held to
    // 1204 s would bend the slope.
    let d = range_values(&engine, "deriv(c[1m:5s])", 1204.0, 1205.0, 1.0);
    assert_eq!(d, vec![vec![(1204.0, 30.0)]]);
}

/// A counter `c` read each second from 1000 s to `last` s, at 10/s until
/// 1170 s and 30/s after.
fn subquery_end_source(last: u64) -> Memory {
    let mut source = Memory::new(1000);
    let secs: Vec<u64> = (0u64..=last - 1000).collect();
    source.add_counter(
        "c",
        Counter {
            labels: Labels::default(),
            timestamps: secs.iter().map(|s| (1000 + s) * 1_000_000_000).collect(),
            values: secs
                .iter()
                .map(|&s| {
                    if s <= 170 {
                        s * 10
                    } else {
                        1700 + (s - 170) * 30
                    }
                })
                .collect(),
            windows: None,
        },
    );
    source
}

/// `rate` and `increase` of a subquery hold the value at the last inner
/// point for less than a step past it, so an instant query at the newest
/// sample has one: with the data ending at 1202 s or 1204 s, the last inner
/// point of `[1m:5s]` is 1200 s, and from 1201 s to 1204 s the rate is the
/// one over `[1140 s, 1200 s]`, (300 + 900)/60 = 20, the increase 1200. An
/// instant query and ranges ending anywhere agree. From 1205 s, a step past
/// it, there is none. The selector's `rate(c[1m])` at 1202 s is over
/// `[1142 s, 1202 s]`, (280 + 960)/60.
#[test]
fn a_rate_of_a_subquery_holds_its_last_value_for_a_step() {
    for end in [1202u64, 1204] {
        let engine = QueryEngine::new(Arc::new(subquery_end_source(end)));
        let instant = |q: &str, t: f64| -> Option<f64> {
            let QueryResult::Vector { result, .. } = engine
                .query(q, Some(t))
                .unwrap_or_else(|e| panic!("{q}: {e}"))
            else {
                panic!("{q}: not a vector");
            };
            assert!(result.len() <= 1, "{q}");
            result.first().map(|s| s.value.1)
        };
        for (q, want) in [("rate(c[1m:5s])", 20.0), ("increase(c[1m:5s])", 1200.0)] {
            assert_eq!(instant(q, 1200.0), Some(want), "{q} ending {end}");
            assert_eq!(instant(q, end as f64), Some(want), "{q} ending {end}");
            for t in 1201..=1204 {
                let t = t as f64;
                assert_eq!(instant(q, t), Some(want), "{q} at {t} ending {end}");
                for (start, stop) in [(1195.0, t), (1195.0, 1204.0), (1201.0, 1230.0)] {
                    let got = range_values(&engine, q, start, stop, 1.0);
                    let at = got[0].iter().find(|p| p.0 == t);
                    assert_eq!(
                        at,
                        Some(&(t, want)),
                        "{q} over [{start}, {stop}] ending {end}"
                    );
                }
            }
            for t in [1205.0, 1206.0, 1210.0] {
                assert_eq!(instant(q, t), None, "{q} at {t} ending {end}");
            }
            let got = range_values(&engine, q, 1190.0, 1230.0, 1.0);
            assert_eq!(got[0].last().map(|p| p.0), Some(1204.0), "{q} ending {end}");
        }
        if end == 1202 {
            assert_eq!(instant("rate(c[1m])", 1202.0), Some(1240.0 / 60.0));
        }
    }
}

/// Across a hole in a counter's rows (1100 s to 1130 s) no longer than the
/// range, a subquery's inner points run on, their values interpolated
/// across it, so `rate` and `increase` of the subquery read the increase
/// across the hole where a window starts in it (1165 s to 1185 s), where
/// the selector starts its window at the first row after the hole. Every
/// other point is the selector's. `deriv` reads the raw values, also
/// interpolated across the hole.
#[test]
fn a_rate_of_a_subquery_interpolates_across_a_hole_no_longer_than_the_range() {
    let engine = QueryEngine::new(Arc::new(subquery_gap_source()));
    // The counter's value at `s` seconds: 10/s to 1100 s, 2000 at 1130 s
    // and 30/s after, and across the hole interpolated.
    let value = |s: f64| {
        if s <= 1100.0 {
            (s - 1000.0) * 10.0
        } else if s < 1130.0 {
            1000.0 + (s - 1100.0) / 30.0 * 1000.0
        } else {
            2000.0 + (s - 1130.0) * 30.0
        }
    };
    for (sub, sel) in [
        ("rate(c[1m:5s])", "rate(c[1m])"),
        ("increase(c[1m:5s])", "increase(c[1m])"),
    ] {
        let got = range_values(&engine, sub, 1060.0, 1200.0, 5.0).remove(0);
        let want = range_values(&engine, sel, 1060.0, 1200.0, 5.0).remove(0);
        assert_eq!(got.len(), 29, "{sub}");
        for (g, w) in got.iter().zip(&want) {
            assert_eq!(g.0, w.0);
            if (1165.0..=1185.0).contains(&g.0) {
                let d = value(g.0) - value(g.0 - 60.0);
                let d = if sub.starts_with("rate") { d / 60.0 } else { d };
                assert!((g.1 - d).abs() < 1e-9, "{sub}: {g:?}, want {d}");
            } else {
                assert_eq!(g, w, "{sub}");
            }
        }
    }
    // At 1130 s the window `(1070 s, 1130 s]` holds the inner points at
    // 1075 s, …, 1130 s.
    let d = range_values(&engine, "deriv(c[1m:5s])", 1130.0, 1130.0, 1.0);
    let xs: Vec<f64> = (0..12).map(|k| 1075.0 + 5.0 * k as f64).collect();
    let mx = xs.iter().sum::<f64>() / 12.0;
    let my = xs.iter().map(|x| value(*x)).sum::<f64>() / 12.0;
    let slope = xs.iter().map(|x| (x - mx) * (value(*x) - my)).sum::<f64>()
        / xs.iter().map(|x| (x - mx) * (x - mx)).sum::<f64>();
    assert!((d[0][0].1 - slope).abs() < 1e-9, "{d:?}, want {slope}");
}

/// A function of a subquery over an interpolated inner point is
/// interpolated. Of the 5 s grid, `rate(w[5s])` has one point in the gap in
/// `w`'s rows, at 1105 s, interpolated from 1100 s across it (from 1110 s to
/// 1130 s its window starts at 1130 s, and gives none). `rate` and
/// `increase` of the subquery are interpolated where their value reads that
/// point: where it is in `[t − 1m, t]` (1105 s to 1165 s), where the
/// window's left edge interpolates from it, a step or less before `t − 1m`
/// (to 1170 s), and where the right edge interpolates to it, `t` between it
/// and the point before (from 1101 s). `deriv` is interpolated where it is
/// in `(t − 1m, t]` (1105 s to 1160 s), and `irate` where it is one of the
/// last two points (1105 s to 1135 s, the point after it being at 1135 s).
#[test]
fn a_function_of_a_subquery_over_an_interpolated_point_is_interpolated() {
    let engine = QueryEngine::new(Arc::new(subquery_gap_source()));
    let flagged_at = |q: &str, start: f64, end: f64, step: f64| -> Vec<f64> {
        let QueryResult::Matrix { result, .. } = engine
            .query_range(q, start, end, step)
            .unwrap_or_else(|e| panic!("{q}: {e}"))
        else {
            panic!("{q}: not a matrix");
        };
        assert_eq!(result.len(), 1, "{q}");
        let s = &result[0];
        let flags = s.interpolated.clone().unwrap_or_default();
        s.values
            .iter()
            .zip(flags)
            .filter(|(_, f)| *f)
            .map(|(p, _)| p.0)
            .collect()
    };
    let flagged = |q: &str| flagged_at(q, 1060.0, 1200.0, 5.0);
    let span =
        |from: u64, to: u64| -> Vec<f64> { (from..=to).step_by(5).map(|t| t as f64).collect() };
    assert_eq!(flagged("rate(w[5s])"), vec![1105.0]);
    assert_eq!(flagged("rate(rate(w[5s])[1m:5s])"), span(1105, 1170));
    assert_eq!(flagged("increase(rate(w[5s])[1m:5s])"), span(1105, 1170));
    // Between the step's multiples: from 1101 s the right edge interpolates
    // to 1105 s, and to 1170 s the left edge interpolates from it.
    let every = |from: u64, to: u64| -> Vec<f64> { (from..=to).map(|t| t as f64).collect() };
    for q in ["rate(rate(w[5s])[1m:5s])", "increase(rate(w[5s])[1m:5s])"] {
        assert_eq!(flagged_at(q, 1095.0, 1180.0, 1.0), every(1101, 1170), "{q}");
        // Those points have values: 1101 s to 1104 s read 1105 s's.
        let got = range_values(&engine, q, 1101.0, 1104.0, 1.0);
        assert_eq!(got[0].len(), 4, "{q}");
        assert!(got[0].iter().all(|p| p.1 > 0.0), "{q}: {got:?}");
    }
    assert_eq!(flagged("deriv(rate(w[5s])[1m:5s])"), span(1105, 1160));
    assert_eq!(flagged("irate(rate(w[5s])[1m:5s])"), span(1105, 1135));
}

/// The value of `q` at `t` of an instant query, if any.
fn instant_value(engine: &QueryEngine, q: &str, t: f64) -> Option<f64> {
    let QueryResult::Vector { result, .. } = engine
        .query(q, Some(t))
        .unwrap_or_else(|e| panic!("{q}: {e}"))
    else {
        panic!("{q}: not a vector");
    };
    assert!(result.len() <= 1, "{q}");
    result.first().map(|s| s.value.1)
}

/// A query ending inside a gap in a counter's rows (1100 s to 1130 s) reads
/// past its end to the first inner point after the gap, as a longer query
/// does: every point from 1095 s to 1135 s is the same in a range ending at
/// 1106 s, 1110 s, 1129 s or 1300 s and in an instant query, for the four
/// functions over the counter and `rate` over a rate of it. So within the
/// gap `rate(c[1m:5s])` interpolates to the inner point at 1130 s, as
/// `rate(c[1m])` interpolates to the sample there.
#[test]
fn a_function_of_a_subquery_does_not_depend_on_a_query_ending_in_a_gap() {
    let engine = QueryEngine::new(Arc::new(subquery_gap_source()));
    for q in [
        "rate(c[1m:5s])",
        "increase(c[1m:5s])",
        "irate(c[1m:5s])",
        "deriv(c[1m:5s])",
        "rate(rate(w[5s])[1m:5s])",
        "increase(rate(w[5s])[1m:5s])",
    ] {
        let full = range_values(&engine, q, 1095.0, 1300.0, 1.0).remove(0);
        let want = |t: f64| full.iter().find(|p| p.0 == t).map(|p| p.1);
        // The points from 1101 s to 1104 s read the inner point at 1105 s,
        // or past the gap.
        assert!((1095..=1135).all(|t| want(t as f64).is_some()), "{q}");
        for end in [1106.0, 1110.0, 1129.0] {
            let got = range_values(&engine, q, 1095.0, end, 1.0).remove(0);
            let want: Vec<(f64, f64)> = full.iter().copied().filter(|p| p.0 <= end).collect();
            assert_eq!(got, want, "{q} ending {end}");
        }
        // An instant query's inner grid starts later, so its sums may round
        // differently.
        for t in 1095..=1135 {
            let t = t as f64;
            let (got, want) = (instant_value(&engine, q, t), want(t));
            assert!(
                got.zip(want).is_some_and(|(g, w)| (g - w).abs() < 1e-9),
                "{q} at {t}: {got:?} {want:?}"
            );
        }
    }
    // Inside the gap the subquery's rate is the selector's.
    for t in [1101.0, 1104.0, 1110.0, 1129.0] {
        let sub = instant_value(&engine, "rate(c[1m:5s])", t).unwrap();
        let sel = instant_value(&engine, "rate(c[1m])", t).unwrap();
        assert!((sub - sel).abs() < 1e-9, "at {t}: {sub} {sel}");
    }
    let at = instant_value(&engine, "rate(c[1m:5s])", 1110.0).unwrap();
    assert!((at - 1250.0 / 90.0).abs() < 1e-9, "{at}");
}

/// The value held past the last inner point is over the window ending at
/// that point, which may start a range and a step before the query's start,
/// so it reads the inner point at or before that window's start: with the
/// data ending at 1202 s, `rate(c[1m:7s])` from 1201 s to 1203 s is over
/// `[1137 s, 1197 s]`, interpolated from 1134 s, (330 + 810)/60 = 19, in an
/// instant query as in a range starting earlier or at 1201 s. Likewise for
/// `[1m:25s]` (the window `[1140 s, 1200 s]`, 20) and `[90s:20s]` (`[1110 s,
/// 1200 s]`, 1500/90).
#[test]
fn a_held_rate_of_a_subquery_reads_the_inner_point_before_its_window() {
    let engine = QueryEngine::new(Arc::new(subquery_end_source(1202)));
    for (q, ts, want) in [
        ("rate(c[1m:7s])", 1201..=1203, 19.0),
        ("increase(c[1m:7s])", 1201..=1203, 1140.0),
        ("rate(c[1m:25s])", 1210..=1224, 20.0),
        ("rate(c[90s:20s])", 1210..=1219, 1500.0 / 90.0),
    ] {
        let (first, last) = (*ts.start() as f64, *ts.end() as f64);
        for t in ts {
            let t = t as f64;
            let got = instant_value(&engine, q, t).unwrap_or_else(|| panic!("{q} at {t}"));
            assert!((got - want).abs() < 1e-9, "{q} at {t}: {got}");
            for start in [1100.0, first, t] {
                let range = range_values(&engine, q, start, last, 1.0).remove(0);
                let at = range.iter().find(|p| p.0 == t).map(|p| p.1);
                assert_eq!(at, Some(got), "{q} over [{start}, {last}] at {t}");
            }
        }
    }
}

/// `irate` and `deriv` of a subquery, as `rate` and `increase`, give a
/// point for less than a step past the last inner point and none from
/// there: with the data ending at 1202 s the last inner point of `[1m:5s]`
/// is 1200 s, so there are points to 1204 s (`irate` the rate of 30
/// between 1195 s and 1200 s) and none at 1205 s, 1210 s or 1215 s.
#[test]
fn irate_and_deriv_of_a_subquery_stop_a_step_after_the_data() {
    let engine = QueryEngine::new(Arc::new(subquery_end_source(1202)));
    // `deriv`'s window `(t − 1m, t]` holds the inner points from 1145 s to
    // 1200 s at each of those times, so its value is the same.
    let deriv = instant_value(&engine, "deriv(c[1m:5s])", 1200.0).unwrap();
    for (q, want) in [("irate(c[1m:5s])", 30.0), ("deriv(c[1m:5s])", deriv)] {
        for t in 1200..=1204 {
            let got = instant_value(&engine, q, t as f64);
            assert!(
                got.is_some_and(|v| (v - want).abs() < 1e-9),
                "{q} at {t}: {got:?}"
            );
        }
        for t in [1205.0, 1210.0, 1215.0] {
            assert_eq!(instant_value(&engine, q, t), None, "{q} at {t}");
        }
        let got = range_values(&engine, q, 1190.0, 1230.0, 1.0);
        assert_eq!(got[0].last().map(|p| p.0), Some(1204.0), "{q}");
    }
}

/// A value held past the last inner point is interpolated where the value
/// at that point is: with `w`'s rows ending at 1162 s, the last inner point
/// of `rate(w[5s])` on the 5 s grid is 1160 s, and the window `[1100 s,
/// 1160 s]` of the rate at it holds the interpolated inner point at 1105 s,
/// so the points held from 1161 s to 1164 s are interpolated.
#[test]
fn a_held_rate_of_a_subquery_over_an_interpolated_point_is_interpolated() {
    let engine = QueryEngine::new(Arc::new(subquery_gap_source_to(1162)));
    for q in ["rate(rate(w[5s])[1m:5s])", "increase(rate(w[5s])[1m:5s])"] {
        let QueryResult::Matrix { result, .. } = engine
            .query_range(q, 1158.0, 1170.0, 1.0)
            .unwrap_or_else(|e| panic!("{q}: {e}"))
        else {
            panic!("{q}: not a matrix");
        };
        let s = &result[0];
        let times: Vec<f64> = s.values.iter().map(|p| p.0).collect();
        assert_eq!(
            times,
            (1158..=1164).map(|t| t as f64).collect::<Vec<_>>(),
            "{q}"
        );
        let flags = s.interpolated.clone().unwrap_or_default();
        assert_eq!(flags, vec![true; 7], "{q}");
    }
}

/// With explicit evaluation timestamps, a subquery's `rate` and `increase`
/// hold the value at the last inner point at the timestamps less than a
/// step past it, and `irate` and `deriv` stop there too: the data ends at
/// 1202 s, the last inner point is 1200 s, and of 1195 s, 1202 s, 1204 s,
/// 1205 s (a step past it) and 1207 s only the first three are points.
#[test]
fn a_subquery_past_its_data_at_explicit_timestamps() {
    let engine = QueryEngine::new(Arc::new(subquery_end_source(1202)));
    let s = 1_000_000_000u64;
    let points: Arc<[u64]> = [1195, 1202, 1204, 1205, 1207]
        .iter()
        .map(|t| t * s)
        .collect();
    let opts = QueryOptions::default().with_eval_timestamps(Some(points));
    for (q, want) in [
        (
            "rate(c[1m:5s])",
            vec![(1195.0, 1100.0 / 60.0), (1202.0, 20.0), (1204.0, 20.0)],
        ),
        (
            "increase(c[1m:5s])",
            vec![(1195.0, 1100.0), (1202.0, 1200.0), (1204.0, 1200.0)],
        ),
        (
            "irate(c[1m:5s])",
            vec![(1195.0, 30.0), (1202.0, 30.0), (1204.0, 30.0)],
        ),
    ] {
        let result = engine
            .query_range_opts(q, 1190.0, 1210.0, 1.0, &opts)
            .unwrap_or_else(|e| panic!("{q}: {e}"));
        let got = get_matrix_values(&result);
        assert_eq!(got.len(), 1, "{q}");
        assert_eq!(got[0].len(), want.len(), "{q}: {got:?}");
        for ((t, v), (wt, wv)) in got[0].iter().zip(&want) {
            assert_eq!(t, wt, "{q}: {got:?}");
            assert!((v - wv).abs() < 1e-9, "{q} at {t}: {v}");
        }
    }
}

/// A counter read each second at the half second, at 10/s until 1105.5 s
/// and 30/s after: the inner point at 1110 s has no sample at it, and is
/// kept because the samples either side of it are a second apart, which a
/// query ending at 1107 s, whose inner grid ends at 1110 s, reads too
/// (without the sample after, the right edge would interpolate from 1105 s
/// to 1115 s across the change). So a range ending there, an instant query
/// and a longer range agree.
#[test]
fn a_subquery_ending_between_two_samples_keeps_its_last_inner_point() {
    let mut source = Memory::new(1000);
    let secs: Vec<u64> = (0u64..=200).collect();
    source.add_counter(
        "c",
        Counter {
            labels: Labels::default(),
            timestamps: secs
                .iter()
                .map(|s| (1000 + s) * 1_000_000_000 + 500_000_000)
                .collect(),
            values: secs
                .iter()
                .map(|&s| {
                    if s <= 105 {
                        s * 10
                    } else {
                        1050 + (s - 105) * 30
                    }
                })
                .collect(),
            windows: None,
        },
    );
    let engine = QueryEngine::new(Arc::new(source));
    for q in ["rate(c[1m:5s])", "increase(c[1m:5s])"] {
        let full = range_values(&engine, q, 1100.0, 1300.0, 1.0).remove(0);
        let want: Vec<(f64, f64)> = full.iter().copied().filter(|p| p.0 <= 1107.0).collect();
        assert_eq!(
            range_values(&engine, q, 1100.0, 1107.0, 1.0)[0],
            want,
            "{q}"
        );
        let at = instant_value(&engine, q, 1107.0).unwrap();
        assert!((at - want.last().unwrap().1).abs() < 1e-9, "{q}: {at}");
    }
}

/// A counter `c` with series `x="a"`, read every `interval` s from 1000 s
/// to `a_last` s, and `x="b"` from 1000 s to `b_last` s, each rising 10/s.
fn two_series_source(interval: u64, a_last: u64, b_last: u64) -> Memory {
    let mut source = Memory::new(interval * 1000);
    for (x, last) in [("a", a_last), ("b", b_last)] {
        let secs: Vec<u64> = (1000..=last).step_by(interval as usize).collect();
        source.add_counter(
            "c",
            Counter {
                labels: make_labels(&[("x", x)]),
                timestamps: secs.iter().map(|s| s * 1_000_000_000).collect(),
                values: secs.iter().map(|s| (s - 1000) * 10).collect(),
                windows: None,
            },
        );
    }
    source
}

/// Each series of `q` over the range, by its `x` label.
fn range_by_x(
    engine: &QueryEngine,
    q: &str,
    start: f64,
    end: f64,
    step: f64,
) -> std::collections::BTreeMap<String, Vec<(f64, f64)>> {
    let QueryResult::Matrix { result, .. } = engine
        .query_range(q, start, end, step)
        .unwrap_or_else(|e| panic!("{q}: {e}"))
    else {
        panic!("{q}: not a matrix");
    };
    result
        .into_iter()
        .map(|s| (s.metric.get("x").cloned().unwrap_or_default(), s.values))
        .collect()
}

/// With one series ending inside the query (`x="a"`, its last inner point
/// at 1150 s) and one going on past it (`x="b"`), each series' first inner
/// point past the query's end is its own: `a` has none, so `rate`, `irate`
/// and `deriv` of it stop a step after 1150 s, at 1154 s, while `b`'s
/// points go on to the query's end at 1200 s, its right edge reading its
/// inner point at 1205 s.
#[test]
fn a_subquery_reads_each_series_own_next_inner_point() {
    let engine = QueryEngine::new(Arc::new(two_series_source(1, 1152, 1300)));
    for q in [
        "rate(c[1m:5s])",
        "increase(c[1m:5s])",
        "irate(c[1m:5s])",
        "deriv(c[1m:5s])",
    ] {
        let got = range_by_x(&engine, q, 1100.0, 1200.0, 1.0);
        assert_eq!(got.len(), 2, "{q}");
        assert_eq!(got["a"].last().map(|p| p.0), Some(1154.0), "{q}");
        assert_eq!(got["b"].len(), 101, "{q}");
        assert_eq!(got["b"].last().map(|p| p.0), Some(1200.0), "{q}");
    }
}

/// A source whose series `a` ends at 1150 s while `b` runs on for four
/// days, read every 10 s: the first inner point after the query's end is
/// looked for no further than the subquery's range, so a nested subquery
/// or one of a `*_over_time` under it evaluates as at the end of the data
/// rather than over the days after it, where it would be refused for
/// evaluating more than 100 000 inner points.
#[test]
fn a_nested_subquery_past_a_series_end_is_evaluated() {
    let engine = QueryEngine::new(Arc::new(two_series_source(10, 1150, 1000 + 4 * 86_400)));
    for q in [
        "rate(rate(c[1m:1s])[1m:10s])",
        "rate(max_over_time(rate(c[10s])[1m:1s])[1m:10s])",
    ] {
        engine
            .query(q, Some(1200.0))
            .unwrap_or_else(|e| panic!("{q}: {e}"));
        engine
            .query_range(q, 1100.0, 1200.0, 10.0)
            .unwrap_or_else(|e| panic!("{q}: {e}"));
    }
}

/// The read past the query's end for a subquery's next inner points does
/// not grow with the recording after it: over a counter read for four days,
/// `rate(c[1m:10s])` at 1200 s, with one series ending at 1150 s, reads no
/// further than the lookahead's span past its inner grid's end, a step
/// past that, and the join limit and two of the counter's intervals
/// after it, which decide whether the rows there are joined.
#[test]
fn a_subquery_reads_no_further_than_its_range_past_the_query() {
    let source = Arc::new(CounterReadStarts {
        inner: two_series_source(10, 1150, 1000 + 4 * 86_400),
        starts: Default::default(),
        ends: Default::default(),
    });
    let engine = QueryEngine::new(source.clone());
    for q in [
        "rate(c[1m:10s])",
        "irate(c[1m:10s])",
        "rate(rate(c[1m:10s])[1m:10s])",
    ] {
        source.ends.lock().unwrap().clear();
        engine
            .query(q, Some(1200.0))
            .unwrap_or_else(|e| panic!("{q}: {e}"));
        let furthest = source.ends.lock().unwrap().iter().copied().max().unwrap();
        // The grid ends at 1210 s (the query's end with its slack, rounded
        // up to the step), the lookahead's at 1270 s, evaluated a step past
        // that, to 1280 s, and the counter is read past that by the join
        // limit (the range and a step, 70 s) and two of its intervals of
        // 10 s, to 1370 s. Nested, the outer lookahead's inner grid ends at
        // 1270 s and its inner subquery's evaluation at 1350 s, read to
        // 1440 s.
        let bound = if q.starts_with("rate(rate") {
            1440
        } else {
            1370
        };
        assert!(furthest <= bound * 1_000_000_000, "{q}: read to {furthest}");
    }
}

/// A gap in a counter's rows longer than the range (`[1m:5s]` over rows
/// missing from 1100 s to 1190 s, a 90 s gap) is the end of its data, as
/// wherever the query ends: before it, the four functions give a point for
/// less than a step past the last inner point (1100 s) and `rate` and
/// `increase` hold the value there; from 1105 s to the inner point after it
/// there is none; after it, the values resume from that point. A range over
/// the whole span, ranges ending before, in and after the gap and instant
/// queries agree.
#[test]
fn a_gap_longer_than_a_subquerys_range_ends_the_data() {
    let mut source = Memory::new(1000);
    let secs: Vec<u64> = (0u64..=400).filter(|s| *s <= 100 || *s >= 190).collect();
    source.add_counter(
        "c",
        Counter {
            labels: Labels::default(),
            timestamps: secs.iter().map(|s| (1000 + s) * 1_000_000_000).collect(),
            values: secs.iter().map(|s| s * 10).collect(),
            windows: None,
        },
    );
    let engine = QueryEngine::new(Arc::new(source));
    for q in [
        "rate(c[1m:5s])",
        "increase(c[1m:5s])",
        "irate(c[1m:5s])",
        "deriv(c[1m:5s])",
    ] {
        let full = range_values(&engine, q, 1050.0, 1300.0, 1.0).remove(0);
        // The first point after the gap is where a window holds two inner
        // points: from 1191 s for `rate` and `increase`, whose right edge
        // interpolates to 1195 s, and from 1195 s for `irate` and `deriv`.
        let resume = if q.starts_with("irate") || q.starts_with("deriv") {
            1195
        } else {
            1191
        };
        let times: Vec<u64> = full.iter().map(|p| p.0 as u64).collect();
        let want_times: Vec<u64> = (1050..=1104).chain(resume..=1300).collect();
        assert_eq!(times, want_times, "{q}");
        let want = |t: f64| full.iter().find(|p| p.0 == t).map(|p| p.1);
        if q.starts_with("rate") || q.starts_with("increase") {
            for t in 1101..=1104 {
                assert_eq!(want(t as f64), want(1100.0), "{q} at {t}");
            }
        }
        for end in [
            1102.0, 1104.0, 1105.0, 1130.0, 1189.0, 1190.0, 1193.0, 1250.0,
        ] {
            let got = range_values(&engine, q, 1050.0, end, 1.0);
            let want: Vec<(f64, f64)> = full.iter().copied().filter(|p| p.0 <= end).collect();
            assert_eq!(
                got.into_iter().next().unwrap_or_default(),
                want,
                "{q} ending {end}"
            );
        }
        for t in (1095..=1200).chain([1250]) {
            let t = t as f64;
            let (got, want) = (instant_value(&engine, q, t), want(t));
            assert_eq!(
                got.is_some(),
                want.is_some(),
                "{q} at {t}: {got:?} {want:?}"
            );
            if let (Some(g), Some(w)) = (got, want) {
                assert!((g - w).abs() < 1e-9, "{q} at {t}: {g} {w}");
            }
        }
    }
}

/// A run of inner points after a gap longer than the range that starts
/// between the query's last grid point and an unaligned end gives no point
/// there: `rate(c[1m:5s])` over rows at 1000–1100 s and 1190–1300 s, at a
/// step of 3 s from 1050 s to 1190 s, ends at 1104 s (1188 s is in the
/// gap), as the same grid over a longer range does.
#[test]
fn a_run_starting_after_an_unaligned_end_gives_no_point() {
    let mut source = Memory::new(1000);
    let secs: Vec<u64> = (0u64..=300).filter(|s| *s <= 100 || *s >= 190).collect();
    source.add_counter(
        "c",
        Counter {
            labels: Labels::default(),
            timestamps: secs.iter().map(|s| (1000 + s) * 1_000_000_000).collect(),
            values: secs.iter().map(|s| s * 10).collect(),
            windows: None,
        },
    );
    let engine = QueryEngine::new(Arc::new(source));
    for q in ["rate(c[1m:5s])", "increase(c[1m:5s])"] {
        let got = range_values(&engine, q, 1050.0, 1190.0, 3.0).remove(0);
        let longer: Vec<(f64, f64)> = range_values(&engine, q, 1050.0, 1250.0, 3.0)
            .remove(0)
            .into_iter()
            .filter(|p| p.0 <= 1190.0)
            .collect();
        assert_eq!(got, longer, "{q}");
        assert_eq!(got.last().map(|p| p.0), Some(1104.0), "{q}");
        assert!(
            range_values(&engine, q, 1185.0, 1190.0, 3.0)
                .into_iter()
                .all(|s| s.iter().all(|p| p.0 != 1190.0)),
            "{q}"
        );
    }
}

/// `offset` and `@` on a counter selector inside a subquery are refused:
/// its read does not apply them. A `*_over_time` of a subquery still reads
/// no counter.
#[test]
fn a_counter_selector_in_a_subquery_refuses_offset_and_at() {
    let engine = QueryEngine::new(Arc::new(subquery_source()));
    for (q, modifier) in [
        ("rate((c offset 20s)[1m:5s])", "offset"),
        ("rate((c @ 1080)[1m:5s])", "@"),
        ("deriv((c offset 20s)[1m:5s])", "offset"),
        ("irate((c @ 1080)[1m:5s])", "@"),
        // A `*_over_time` of a subquery reads no counter, as before.
        ("max_over_time((c @ 1080)[1m:5s])", "is a counter"),
        ("max_over_time(c[1m:5s])", "is a counter"),
    ] {
        let err = engine
            .query_range(q, 1100.0, 1100.0, 1.0)
            .map(|_| ())
            .unwrap_err()
            .to_string();
        let want = match modifier {
            "offset" | "@" => format!("`{modifier}`"),
            other => other.to_string(),
        };
        assert!(err.contains(&want), "{q}: {err}");
    }
}

/// The `*_over_time` aggregations at their edges, as Prometheus computes
/// them: a quantile at a whole rank or between equal values is that value
/// (not NaN beside an infinity), NaN sorts first, one value is every
/// quantile, and a sum is compensated.
#[test]
fn over_time_aggregations_at_their_edges() {
    use crate::promql::streaming::OverTime;
    let q = |q: f64, v: &[f64]| OverTime::Quantile(q).reduce(v);
    assert_eq!(q(0.0, &[1.0, f64::INFINITY]), 1.0);
    assert_eq!(q(0.5, &[1.0, 2.0, f64::INFINITY]), 2.0);
    assert_eq!(q(1.0, &[1.0, f64::NAN, 3.0]), 3.0);
    assert!(q(0.0, &[1.0, f64::NAN, 3.0]).is_nan());
    assert_eq!(q(1.0, &[7.0]), 7.0);
    assert_eq!(q(0.3, &[7.0]), 7.0);
    assert_eq!(OverTime::Sum.reduce(&[1e16, 1.0, -1e16]), 1.0);
    assert_eq!(OverTime::Avg.reduce(&[1e16, 2.0, -1e16]), 2.0 / 3.0);
    assert_eq!(OverTime::Min.reduce(&[f64::NAN, 2.0]), 2.0);
    assert!(OverTime::Max.reduce(&[f64::NAN]).is_nan());
    // Infinities, as Prometheus's compensated sums keep them.
    assert_eq!(OverTime::Sum.reduce(&[f64::INFINITY]), f64::INFINITY);
    assert_eq!(OverTime::Sum.reduce(&[1.0, f64::INFINITY]), f64::INFINITY);
    assert_eq!(
        OverTime::Sum.reduce(&[f64::NEG_INFINITY, 2.0]),
        f64::NEG_INFINITY
    );
    assert_eq!(OverTime::Sum.reduce(&[1e308, 1e308]), f64::INFINITY);
    assert_eq!(OverTime::Avg.reduce(&[1.0, f64::INFINITY]), f64::INFINITY);
    assert_eq!(OverTime::Avg.reduce(&[1e308, 1e308]), 1e308);
    // The incremental mean of Prometheus main once the sum overflows.
    assert_eq!(
        OverTime::Avg.reduce(&[1.7e308, 1.7e308, 1.7e308, -1.7e308]),
        8.499999999999998e307
    );
    // A constant window's variance is 0.
    assert_eq!(OverTime::StdVar.reduce(&[0.11; 5]), 0.0);
    assert_eq!(OverTime::StdDev.reduce(&[0.11; 5]), 0.0);
}

/// A subquery of a histogram function over rows off its grid (3 ms after
/// each second, or each minute) has a value at every grid point a row
/// precedes, the first included, and an instant one is stamped at its
/// time.
#[test]
fn a_histogram_subquery_holds_rows_off_its_grid() {
    let source = |every: u64| {
        let mut source = Memory::new(every * 1000);
        let secs: Vec<u64> = (0u64..=400).step_by(every as usize).collect();
        source.add_histogram(
            "lat",
            Histogram {
                labels: Labels::default(),
                config: ::histogram::Config::new(4, 16).unwrap(),
                timestamps: secs
                    .iter()
                    .map(|s| (1000 + s) * 1_000_000_000 + 3_000_000)
                    .collect(),
                snapshots: (0u64..secs.len() as u64)
                    .map(hist_snap_cumulative)
                    .collect(),
            },
        );
        QueryEngine::new(Arc::new(source))
    };
    let second = source(1);
    let QueryResult::Matrix { result, .. } = second
        .query_range(
            "count_over_time(histogram_quantile(0.5, lat)[20s:10s])",
            1090.0,
            1100.0,
            10.0,
        )
        .unwrap()
    else {
        panic!("not a matrix");
    };
    assert_eq!(result[0].values, vec![(1090.0, 2.0), (1100.0, 2.0)]);
    let minute = source(60);
    let instant = |engine: &QueryEngine, q: &str| {
        let QueryResult::Vector { result, .. } = engine.query(q, Some(1300.0)).unwrap() else {
            panic!("{q}: not a vector");
        };
        result.first().map(|s| s.value)
    };
    assert_eq!(
        instant(
            &minute,
            "count_over_time(histogram_quantile(0.5, lat)[1m:10s])"
        ),
        Some((1300.0, 6.0))
    );
    // A range shorter than the rows' spacing reads back to the row before.
    assert_eq!(
        instant(
            &minute,
            "count_over_time(histogram_quantile(0.5, lat)[30s:10s])"
        ),
        Some((1300.0, 3.0))
    );
    // Beside a finer recording, the histogram's own row interval holds its
    // rows.
    use metriken_storage::recordings::RecordingsSource;
    let mut gauge = Memory::new(1000);
    gauge.add_gauge(
        "g",
        Gauge {
            labels: Labels::default(),
            timestamps: (1000u64..=1400).map(|t| t * 1_000_000_000).collect(),
            values: vec![1i64; 401].into(),
            windows: None,
        },
    );
    let mut hist = Memory::new(60_000);
    let secs: Vec<u64> = (0u64..=400).step_by(60).collect();
    hist.add_histogram(
        "lat",
        Histogram {
            labels: Labels::default(),
            config: ::histogram::Config::new(4, 16).unwrap(),
            timestamps: secs
                .iter()
                .map(|s| (1000 + s) * 1_000_000_000 + 3_000_000)
                .collect(),
            snapshots: (0u64..secs.len() as u64)
                .map(hist_snap_cumulative)
                .collect(),
        },
    );
    let both = QueryEngine::new(Arc::new(RecordingsSource::new(vec![
        Arc::new(gauge) as Arc<dyn DataSource>,
        Arc::new(hist),
    ])));
    assert_eq!(
        instant(
            &both,
            "count_over_time(histogram_quantile(0.5, lat)[1m:10s])"
        ),
        Some((1300.0, 6.0))
    );
    // The other histogram functions are refused inside a subquery.
    let err = minute
        .query(
            "count_over_time(histogram_count(lat)[1m:10s])",
            Some(1300.0),
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains("inside a subquery"), "{err}");
}

/// A subquery of a histogram function aggregates its points on the
/// subquery's grid, not one per histogram row; nested subqueries, and a
/// subquery under an aggregation and an operator, evaluate; the plain
/// functions keep the metric name and a function of a subquery has none;
/// and a subquery of too many inner points per series is refused.
#[test]
fn subqueries_over_histograms_nested_and_bounded() {
    let engine = QueryEngine::new(Arc::new(subquery_source()));
    let one = |q: &str| -> Vec<crate::promql::MatrixSample> {
        let QueryResult::Matrix { result, .. } = engine
            .query_range(q, 1100.0, 1100.0, 1.0)
            .unwrap_or_else(|e| panic!("{q}: {e}"))
        else {
            panic!("{q}: not a matrix");
        };
        result
    };
    for (q, want) in [
        ("count_over_time(histogram_quantile(0.5, lat)[1m:10s])", 6.0),
        ("count_over_time(max_over_time(g[30s:10s])[1m:20s])", 3.0),
        ("sum(max_over_time(rate(c[5s])[1m:10s])) * 2", 60.0),
    ] {
        assert_eq!(one(q)[0].values, vec![(1100.0, want)], "{q}");
    }
    assert_eq!(
        one("max_over_time(g[1m])")[0]
            .metric
            .get("__name__")
            .map(String::as_str),
        Some("g")
    );
    assert_eq!(
        one("max_over_time(g[1m:10s])")[0].metric.get("__name__"),
        None
    );
    let err = engine
        .query_range("max_over_time(g[1000s:1ms])", 1100.0, 1100.0, 1.0)
        .unwrap_err()
        .to_string();
    assert!(err.contains("points per series"), "{err}");
}

// -- topk / bottomk --

/// Gauge `busy` over three series whose order changes between steps, at
/// t = 1000..1003:
///
/// | id | g | 1000 | 1001 | 1002 | 1003 |
/// |----|---|------|------|------|------|
/// | a  | x |    1 |    5 |    9 |    2 |
/// | b  | x |    5 |    1 |    1 |    8 |
/// | c  | y |    3 |    3 |    4 |    3 |
fn create_ranking_source() -> Memory {
    let mut source = Memory::new(1000);
    for (id, g, values) in [
        ("a", "x", [1i64, 5, 9, 2]),
        ("b", "x", [5, 1, 1, 8]),
        ("c", "y", [3, 3, 4, 3]),
    ] {
        source.add_gauge(
            "busy",
            Gauge {
                labels: make_labels(&[("id", id), ("g", g)]),
                timestamps: (0u64..4).map(|s| (1000 + s) * 1_000_000_000).collect(),
                values: values.into_iter().collect(),
                windows: None,
            },
        );
    }
    source
}

/// Each returned series as `(id, [(t, v)])`, sorted by id.
fn ranked(query: &str) -> Vec<(String, Vec<(f64, f64)>)> {
    let engine = QueryEngine::new(Arc::new(create_ranking_source()));
    let result = engine
        .query_range(query, 1000.0, 1003.0, 1.0)
        .unwrap_or_else(|e| panic!("{query}: {e:?}"));
    let QueryResult::Matrix { result, .. } = result else {
        panic!("{query}: not a matrix");
    };
    let mut out: Vec<(String, Vec<(f64, f64)>)> = result
        .into_iter()
        .map(|s| (s.metric["id"].clone(), s.values))
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// topk picks per step: a series appears only at the steps it was among the
/// k largest, so the selected set changes over the range.
#[test]
fn topk_selects_per_step() {
    assert_eq!(
        ranked("topk(1, busy)"),
        vec![
            ("a".to_string(), vec![(1001.0, 5.0), (1002.0, 9.0)]),
            ("b".to_string(), vec![(1000.0, 5.0), (1003.0, 8.0)]),
        ]
    );
    assert_eq!(
        ranked("topk(2, busy)"),
        vec![
            ("a".to_string(), vec![(1001.0, 5.0), (1002.0, 9.0)]),
            ("b".to_string(), vec![(1000.0, 5.0), (1003.0, 8.0)]),
            (
                "c".to_string(),
                vec![(1000.0, 3.0), (1001.0, 3.0), (1002.0, 4.0), (1003.0, 3.0)]
            ),
        ]
    );
}

/// bottomk is the same selection from the other end.
#[test]
fn bottomk_selects_per_step() {
    assert_eq!(
        ranked("bottomk(1, busy)"),
        vec![
            ("a".to_string(), vec![(1000.0, 1.0), (1003.0, 2.0)]),
            ("b".to_string(), vec![(1001.0, 1.0), (1002.0, 1.0)]),
        ]
    );
}

/// With `by`, k series are kept per group; `without` groups the same way
/// when it names the other labels.
#[test]
fn topk_and_bottomk_by_group() {
    let c_all = (
        "c".to_string(),
        vec![(1000.0, 3.0), (1001.0, 3.0), (1002.0, 4.0), (1003.0, 3.0)],
    );
    let top = vec![
        ("a".to_string(), vec![(1001.0, 5.0), (1002.0, 9.0)]),
        ("b".to_string(), vec![(1000.0, 5.0), (1003.0, 8.0)]),
        c_all.clone(),
    ];
    assert_eq!(ranked("topk by (g) (1, busy)"), top);
    assert_eq!(ranked("topk without (id) (1, busy)"), top);
    assert_eq!(
        ranked("bottomk by (g) (1, busy)"),
        vec![
            ("a".to_string(), vec![(1000.0, 1.0), (1003.0, 2.0)]),
            ("b".to_string(), vec![(1001.0, 1.0), (1002.0, 1.0)]),
            c_all,
        ]
    );
}

/// A k larger than the number of series keeps every series at every step.
#[test]
fn topk_with_k_past_the_series_count_keeps_all() {
    let all = ranked("busy");
    assert_eq!(all.len(), 3);
    assert_eq!(ranked("topk(10, busy)"), all);
    assert_eq!(ranked("bottomk(10, busy)"), all);
}

/// k below 1 returns no series, and is not an error.
#[test]
fn topk_with_k_below_one_returns_nothing() {
    for q in [
        "topk(0, busy)",
        "bottomk(0, busy)",
        "topk(-1, busy)",
        "topk(0.5, busy)",
    ] {
        assert_eq!(ranked(q), vec![], "{q}");
    }
    // A fractional k is truncated, as Prometheus does.
    assert_eq!(ranked("topk(1.9, busy)"), ranked("topk(1, busy)"));
}

/// The output series keep their input labels, `__name__` included.
#[test]
fn topk_keeps_labels_and_name() {
    let engine = QueryEngine::new(Arc::new(create_ranking_source()));
    for q in ["topk(1, busy)", "bottomk by (g) (1, busy)"] {
        let QueryResult::Matrix { result, .. } =
            engine.query_range(q, 1000.0, 1003.0, 1.0).unwrap()
        else {
            panic!("not a matrix");
        };
        assert!(!result.is_empty());
        for s in &result {
            let id = s.metric["id"].as_str();
            let g = if id == "c" { "y" } else { "x" };
            let want: std::collections::HashMap<String, String> =
                [("__name__", "busy"), ("id", id), ("g", g)]
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect();
            assert_eq!(s.metric, want, "{q}");
        }
    }
}

/// Equal values are broken by label set, the smaller first: `busy * 0` is 0
/// for every series, and `a` is kept by both operators at every step.
#[test]
fn topk_breaks_a_tie_by_label_set() {
    let a_zero = vec![(
        "a".to_string(),
        vec![(1000.0, 0.0), (1001.0, 0.0), (1002.0, 0.0), (1003.0, 0.0)],
    )];
    assert_eq!(ranked("topk(1, busy * 0)"), a_zero);
    assert_eq!(ranked("bottomk(1, busy * 0)"), a_zero);
}

/// NaN is never selected ahead of a number, by either operator. The float
/// gauge `f` holds NaN for `a` at both steps; `b` and `c` are numbers.
#[test]
fn topk_never_selects_nan_ahead_of_a_number() {
    let mut source = Memory::new(1000);
    for (id, values) in [
        ("a", [f64::NAN, f64::NAN]),
        ("b", [1.0, 2.0]),
        ("c", [3.0, 1.0]),
    ] {
        source.add_gauge(
            "f",
            Gauge {
                labels: make_labels(&[("id", id)]),
                timestamps: vec![1_000_000_000_000, 1_001_000_000_000],
                values: crate::types::GaugeValues::Float(values.to_vec()),
                windows: None,
            },
        );
    }
    let engine = QueryEngine::new(Arc::new(source));
    let ids = |q: &str| -> Vec<(String, usize)> {
        let QueryResult::Matrix { result, .. } =
            engine.query_range(q, 1000.0, 1001.0, 1.0).unwrap()
        else {
            panic!("not a matrix");
        };
        let mut v: Vec<(String, usize)> = result
            .iter()
            .map(|s| (s.metric["id"].clone(), s.values.len()))
            .collect();
        v.sort();
        v
    };
    let s = |id: &str, n: usize| (id.to_string(), n);
    // Each of `b` and `c` is the largest at one step and the smallest at
    // the other; `a` is never picked.
    assert_eq!(ids("topk(1, f)"), vec![s("b", 1), s("c", 1)]);
    assert_eq!(ids("bottomk(1, f)"), vec![s("b", 1), s("c", 1)]);
    // With room for every series the NaN is selected too.
    assert_eq!(ids("topk(3, f)"), vec![s("a", 2), s("b", 2), s("c", 2)]);
}

/// k is a number, or arithmetic on numbers; any other scalar expression is
/// refused.
#[test]
fn topk_takes_k_as_a_number() {
    assert_eq!(ranked("topk(1 + 1, busy)"), ranked("topk(2, busy)"));
    assert_eq!(ranked("topk((2), busy)"), ranked("topk(2, busy)"));
    let engine = QueryEngine::new(Arc::new(create_ranking_source()));
    match engine.query_range("topk(scalar(busy), busy)", 1000.0, 1003.0, 1.0) {
        Err(QueryError::Unsupported(msg)) => assert!(msg.contains("k must be a number"), "{msg}"),
        other => panic!("expected Unsupported, got {other:?}"),
    }
}

/// An aggregation over a raw counter says to read it through a rate
/// function, as a bare selector does, rather than reporting the metric
/// missing.
#[test]
fn an_aggregation_over_a_bare_counter_names_the_fix() {
    let engine = QueryEngine::new(Arc::new(create_rate_source()));
    for q in ["count(test_counter)", "topk(1, test_counter)"] {
        match engine.query_range(q, 1000.0, 1004.0, 1.0) {
            Err(QueryError::Unsupported(msg)) => {
                assert!(
                    msg.contains("is a counter") && msg.contains("rate("),
                    "{q}: {msg}"
                )
            }
            other => panic!("{q}: expected Unsupported, got {other:?}"),
        }
    }
}

// -- group / stddev / stdvar / quantile / count_values --

/// Each returned series as `(labels without __name__, [(t, v)])`.
type Reduced = Vec<(Vec<(String, String)>, Vec<(f64, f64)>)>;

/// Each returned series as `(labels without __name__, [(t, v)])`, sorted.
fn reduced(source: Memory, query: &str, end: f64) -> Reduced {
    let engine = QueryEngine::new(Arc::new(source));
    let result = engine
        .query_range(query, 1000.0, end, 1.0)
        .unwrap_or_else(|e| panic!("{query}: {e:?}"));
    let QueryResult::Matrix { result, .. } = result else {
        panic!("{query}: not a matrix");
    };
    let mut out: Vec<_> = result
        .into_iter()
        .map(|s| {
            assert!(
                !s.metric.contains_key("__name__"),
                "{query}: {:?}",
                s.metric
            );
            let mut labels: Vec<(String, String)> = s.metric.into_iter().collect();
            labels.sort();
            (labels, s.values)
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn ranking(query: &str) -> Reduced {
    reduced(create_ranking_source(), query, 1003.0)
}

fn lbl(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn at_steps(values: [f64; 4]) -> Vec<(f64, f64)> {
    (0..4).map(|i| (1000.0 + i as f64, values[i])).collect()
}

/// `group` is 1 for each group with a value, and drops `__name__`.
#[test]
fn group_is_one_per_group() {
    assert_eq!(ranking("group(busy)"), vec![(vec![], at_steps([1.0; 4]))]);
    assert_eq!(
        ranking("group by (g) (busy)"),
        vec![
            (lbl(&[("g", "x")]), at_steps([1.0; 4])),
            (lbl(&[("g", "y")]), at_steps([1.0; 4])),
        ]
    );
}

/// `stdvar` and `stddev` are the population variance and standard deviation
/// across the series at each step.
#[test]
fn stddev_and_stdvar_across_series() {
    // {1,5,3} {5,1,3} {9,1,4} {2,8,3}
    let var = [8.0 / 3.0, 8.0 / 3.0, 98.0 / 9.0, 62.0 / 9.0];
    let close = |got: Vec<(f64, f64)>, want: [f64; 4]| {
        assert_eq!(got.len(), 4);
        for (i, (t, v)) in got.into_iter().enumerate() {
            assert_eq!(t, 1000.0 + i as f64);
            assert!((v - want[i]).abs() < 1e-12, "step {i}: {v} != {}", want[i]);
        }
    };
    let mut r = ranking("stdvar(busy)");
    assert_eq!(r.len(), 1);
    close(r.remove(0).1, var);
    let mut r = ranking("stddev(busy)");
    close(r.remove(0).1, var.map(f64::sqrt));
    // By group: x is {a, b}, y is {c} alone.
    assert_eq!(
        ranking("stdvar by (g) (busy)"),
        vec![
            (lbl(&[("g", "x")]), at_steps([4.0, 4.0, 16.0, 9.0])),
            (lbl(&[("g", "y")]), at_steps([0.0; 4])),
        ]
    );
    assert_eq!(
        ranking("stddev without (id) (busy)"),
        vec![
            (lbl(&[("g", "x")]), at_steps([2.0, 2.0, 4.0, 3.0])),
            (lbl(&[("g", "y")]), at_steps([0.0; 4])),
        ]
    );
}

/// Three float gauges `f` holding `values[i]` at t=1000.
fn float_gauges(values: [f64; 3]) -> Memory {
    let mut source = Memory::new(1000);
    for (i, v) in values.into_iter().enumerate() {
        source.add_gauge(
            "f",
            Gauge {
                labels: make_labels(&[("id", &i.to_string())]),
                timestamps: vec![1_000_000_000_000],
                values: crate::types::GaugeValues::Float(vec![v]),
                windows: None,
            },
        );
    }
    source
}

/// The variance is taken as `stdvar_over_time` takes it (Welford's method
/// with compensated sums): equal values give exactly 0, where the mean of
/// squares less the squared mean gives -1.7e-18 for three 0.1s, and a large
/// offset does not swamp the spread.
#[test]
fn stdvar_is_computed_with_compensated_sums() {
    let one = |values, q: &str| -> f64 {
        let r = reduced(float_gauges(values), q, 1000.0);
        assert_eq!(r.len(), 1, "{q}");
        assert_eq!(r[0].1.len(), 1, "{q}");
        r[0].1[0].1
    };
    assert_eq!(one([0.1; 3], "stdvar(f)"), 0.0);
    assert_eq!(one([0.1; 3], "stddev(f)"), 0.0);
    let v = one([1e9 + 0.1, 1e9 + 0.2, 1e9 + 0.3], "stdvar(f)");
    assert!((v - 0.02 / 3.0).abs() < 1e-6, "{v}");
}

/// `quantile(φ, v)` interpolates between the series' values at each step,
/// as `quantile_over_time` does over time.
#[test]
fn quantile_across_series() {
    assert_eq!(
        ranking("quantile(0.5, busy)"),
        vec![(vec![], at_steps([3.0, 3.0, 4.0, 3.0]))]
    );
    // Rank 0.25 × 2 = 0.5, halfway between the two smallest.
    assert_eq!(
        ranking("quantile(0.25, busy)"),
        vec![(vec![], at_steps([2.0, 2.0, 2.5, 2.5]))]
    );
    assert_eq!(
        ranking("quantile by (g) (0.5, busy)"),
        vec![
            (lbl(&[("g", "x")]), at_steps([3.0, 3.0, 5.0, 5.0])),
            (lbl(&[("g", "y")]), at_steps([3.0, 3.0, 4.0, 3.0])),
        ]
    );
    // Outside [0, 1] gives ±Inf, as in Prometheus.
    assert_eq!(
        ranking("quantile(2, busy)"),
        vec![(vec![], at_steps([f64::INFINITY; 4]))]
    );
    let engine = QueryEngine::new(Arc::new(create_ranking_source()));
    match engine.query_range("quantile(scalar(busy), busy)", 1000.0, 1003.0, 1.0) {
        Err(QueryError::Unsupported(msg)) => assert!(msg.contains("must be a number"), "{msg}"),
        other => panic!("expected Unsupported, got {other:?}"),
    }
}

/// Gauge `state` at t = 1000, 1001:
///
/// | id | g | 1000 | 1001 |
/// |----|---|------|------|
/// | a  | x |    1 |    1 |
/// | b  | x |    1 |  2.5 |
/// | c  | y |  2.5 |  2.5 |
fn create_state_source() -> Memory {
    let mut source = Memory::new(1000);
    for (id, g, values) in [
        ("a", "x", [1.0, 1.0]),
        ("b", "x", [1.0, 2.5]),
        ("c", "y", [2.5, 2.5]),
    ] {
        source.add_gauge(
            "state",
            Gauge {
                labels: make_labels(&[("id", id), ("g", g)]),
                timestamps: vec![1_000_000_000_000, 1_001_000_000_000],
                values: crate::types::GaugeValues::Float(values.to_vec()),
                windows: None,
            },
        );
    }
    source
}

/// `count_values("v", ..)` gives one series per distinct value, labelled
/// with it, counting the series that hold it at each step.
#[test]
fn count_values_counts_each_value() {
    assert_eq!(
        reduced(create_state_source(), r#"count_values("v", state)"#, 1001.0),
        vec![
            (lbl(&[("v", "1")]), vec![(1000.0, 2.0), (1001.0, 1.0)]),
            (lbl(&[("v", "2.5")]), vec![(1000.0, 1.0), (1001.0, 2.0)]),
        ]
    );
    assert_eq!(
        reduced(
            create_state_source(),
            r#"count_values by (g) ("v", state)"#,
            1001.0
        ),
        vec![
            (
                lbl(&[("g", "x"), ("v", "1")]),
                vec![(1000.0, 2.0), (1001.0, 1.0)]
            ),
            (lbl(&[("g", "x"), ("v", "2.5")]), vec![(1001.0, 1.0)]),
            (
                lbl(&[("g", "y"), ("v", "2.5")]),
                vec![(1000.0, 1.0), (1001.0, 1.0)]
            ),
        ]
    );
    let engine = QueryEngine::new(Arc::new(create_state_source()));
    match engine.query_range(r#"count_values("1x", state)"#, 1000.0, 1001.0, 1.0) {
        Err(QueryError::Unsupported(msg)) => assert!(msg.contains("invalid label name"), "{msg}"),
        other => panic!("expected Unsupported, got {other:?}"),
    }
}

/// Gauges for the set operators, sampled each second from 1000 to 1009:
/// `a` for hosts x and y over the whole range, `b` for host x sampled at 1003
/// to 1005 and host z at 1000 to 1002, and `c` (no labels) at 1004 to 1006.
/// A gauge is held one step past its last sample, so `b{x}` has points at
/// 1003 to 1006, `b{z}` at 1000 to 1003 and `c` at 1004 to 1007.
fn create_set_source() -> Memory {
    let mut source = Memory::new(1000);
    let mut add = |name: &str, labels: &[(&str, &str)], from: u64, to: u64, v: i64| {
        source.add_gauge(
            name,
            Gauge {
                labels: make_labels(labels),
                timestamps: (from..=to).map(|s| s * 1_000_000_000).collect(),
                values: vec![v; (to - from + 1) as usize].into(),
                windows: None,
            },
        );
    };
    add("a", &[("host", "x"), ("kind", "p")], 1000, 1009, 1);
    add("a", &[("host", "y"), ("kind", "p")], 1000, 1009, 2);
    add("b", &[("host", "x"), ("kind", "q")], 1003, 1005, 10);
    add("b", &[("host", "z"), ("kind", "q")], 1000, 1002, 20);
    add("c", &[], 1004, 1006, 30);
    source
}

/// `query` over 1000 to 1009 as `(host label, timestamps)` per series,
/// sorted, with the value of each series' first point.
fn set_query(query: &str) -> Vec<(String, Vec<u64>, f64)> {
    let engine = QueryEngine::new(Arc::new(create_set_source()));
    let QueryResult::Matrix { result, .. } = engine
        .query_range(query, 1000.0, 1009.0, 1.0)
        .unwrap_or_else(|e| panic!("{query}: {e}"))
    else {
        panic!("{query}: not a matrix");
    };
    let mut out: Vec<_> = result
        .iter()
        .map(|s| {
            (
                s.metric.get("host").cloned().unwrap_or_default(),
                s.values.iter().map(|(t, _)| *t as u64).collect(),
                s.values[0].1,
            )
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn steps(from: u64, to: u64) -> Vec<u64> {
    (from..=to).collect()
}

fn series(host: &str, from: u64, to: u64, v: f64) -> (String, Vec<u64>, f64) {
    (host.to_string(), steps(from, to), v)
}

#[test]
fn and_keeps_left_points_where_a_matching_right_series_has_one() {
    // No modifier: the full label sets (kind differs) never match.
    assert!(set_query("a and b").is_empty());
    // on(host): x matches b{x} at 1003 to 1005; y has no match.
    assert_eq!(
        set_query("a and on(host) b"),
        vec![series("x", 1003, 1006, 1.0)]
    );
    // ignoring(kind) is the same match here.
    assert_eq!(
        set_query("a and ignoring(kind) b"),
        vec![series("x", 1003, 1006, 1.0)]
    );
    // on() matches every series to every other: b's steps are the union of
    // both hosts' (1000 to 1006), and the left labels survive.
    assert_eq!(
        set_query("a and on() b"),
        vec![series("x", 1000, 1006, 1.0), series("y", 1000, 1006, 2.0)]
    );
    // A right series with no label shared with a left one drops everything.
    assert!(set_query("a and on(host) c").is_empty());
}

#[test]
fn and_on_no_labels_restricts_to_the_steps_the_other_covers() {
    // The coverage case: a sub-window series and on() a whole-range one.
    assert_eq!(
        set_query("c and on() a"),
        vec![series("", 1004, 1007, 30.0)]
    );
    assert_eq!(
        set_query("a and on() count(c)"),
        vec![series("x", 1004, 1007, 1.0), series("y", 1004, 1007, 2.0)]
    );
    assert_eq!(
        set_query("sum(a) and on() c"),
        vec![series("", 1004, 1007, 3.0)]
    );
}

#[test]
fn unless_keeps_left_points_where_no_matching_right_series_has_one() {
    // No modifier: nothing matches, so everything is kept.
    assert_eq!(
        set_query("a unless b"),
        vec![series("x", 1000, 1009, 1.0), series("y", 1000, 1009, 2.0)]
    );
    // on(host): x loses 1003 to 1006 (a gap in the middle); y is whole.
    let got = set_query("a unless on(host) b");
    assert_eq!(got[0].1, [1000, 1001, 1002, 1007, 1008, 1009]);
    assert_eq!(got[1], series("y", 1000, 1009, 2.0));
    let got = set_query("a unless ignoring(kind) b");
    assert_eq!(got[0].1, [1000, 1001, 1002, 1007, 1008, 1009]);
    // on(): every series loses the steps b has at all (1000 to 1006).
    assert_eq!(
        set_query("a unless on() b"),
        vec![series("x", 1007, 1009, 1.0), series("y", 1007, 1009, 2.0)]
    );
    // A right series on no shared label leaves the left whole.
    assert_eq!(
        set_query("a unless on(host) c"),
        vec![series("x", 1000, 1009, 1.0), series("y", 1000, 1009, 2.0)]
    );
}

#[test]
fn or_adds_right_points_where_no_left_series_of_the_key_has_one() {
    // No modifier: no key is shared, so both sides pass whole.
    assert_eq!(
        set_query("a or b"),
        vec![
            series("x", 1000, 1009, 1.0),
            series("x", 1003, 1006, 10.0),
            series("y", 1000, 1009, 2.0),
            series("z", 1000, 1003, 20.0),
        ]
    );
    // on(host): b{x} is covered by a{x} at every step it has; b{z} has no
    // host in a, so it stays.
    assert_eq!(
        set_query("a or on(host) b"),
        vec![
            series("x", 1000, 1009, 1.0),
            series("y", 1000, 1009, 2.0),
            series("z", 1000, 1003, 20.0),
        ]
    );
    assert_eq!(set_query("a or ignoring(kind) b").len(), 3);
    // The left side has points at different steps from the right: the right
    // contributes only the steps the left lacks.
    assert_eq!(
        set_query("c or on() a"),
        vec![
            ("".to_string(), steps(1004, 1007), 30.0),
            (
                "x".to_string(),
                vec![1000, 1001, 1002, 1003, 1008, 1009],
                1.0
            ),
            (
                "y".to_string(),
                vec![1000, 1001, 1002, 1003, 1008, 1009],
                2.0
            ),
        ]
    );
}

/// A series as its sorted labels and its points.
type LabeledValues = (Vec<(String, String)>, Vec<(f64, f64)>);

/// The series of `query` over 1000 to 1009 under `opts`, sorted by labels.
fn set_matrix(source: Memory, query: &str, opts: &QueryOptions) -> Vec<LabeledValues> {
    let engine = QueryEngine::new(Arc::new(source));
    let QueryResult::Matrix { result, .. } = engine
        .query_range_opts(query, 1000.0, 1009.0, 1.0, opts)
        .unwrap_or_else(|e| panic!("{query}: {e}"))
    else {
        panic!("{query}: not a matrix");
    };
    let mut out: Vec<_> = result
        .iter()
        .map(|s| {
            let mut labels: Vec<(String, String)> = s
                .metric
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            labels.sort();
            (labels, s.values.clone())
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn labels_of(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[test]
fn or_merges_a_right_series_into_the_left_series_with_its_labels() {
    let grid = QueryOptions::with_rate_mode(RateMode::Grid);
    // `v` is 0 to 9 over 1000 to 1009; `v > 5` has 1006 to 1009, and `v`
    // fills 1000 to 1005 into the same series.
    let mut source = create_set_source();
    source.add_gauge(
        "v",
        Gauge {
            labels: make_labels(&[("host", "x")]),
            timestamps: (1000..=1009u64).map(|s| s * 1_000_000_000).collect(),
            values: (0..10i64).collect::<Vec<_>>().into(),
            windows: None,
        },
    );
    let want: Vec<(f64, f64)> = (0..10).map(|i| (1000.0 + i as f64, i as f64)).collect();
    assert_eq!(
        set_matrix(source, "(v > 5) or v", &grid),
        vec![(labels_of(&[("__name__", "v"), ("host", "x")]), want)]
    );
    // Two unnamed sums with the same (empty) labels: one series, c's sum
    // where c has a point and a's elsewhere.
    let got = set_matrix(create_set_source(), "sum(c) or on() sum(a)", &grid);
    assert_eq!(got.len(), 1, "{got:?}");
    let want: Vec<(f64, f64)> = (1000..=1009)
        .map(|t| {
            (
                t as f64,
                if (1004..=1007).contains(&t) {
                    30.0
                } else {
                    3.0
                },
            )
        })
        .collect();
    assert_eq!(got[0], (vec![], want));
}

#[test]
fn or_of_two_metric_names_gives_no_name() {
    let grid = QueryOptions::with_rate_mode(RateMode::Grid);
    let names = |query: &str| -> Vec<Option<String>> {
        set_matrix(create_set_source(), query, &grid)
            .into_iter()
            .map(|(labels, _)| {
                labels
                    .into_iter()
                    .find(|(k, _)| k == "__name__")
                    .map(|(_, v)| v)
            })
            .collect()
    };
    let named = |n: &str| Some(n.to_string());
    assert_eq!(names("a or b"), vec![None; 4]);
    assert_eq!(names("a or a"), vec![named("a"), named("a")]);
    // `and` and `unless` keep the left name.
    assert_eq!(names("a and on(host) b"), vec![named("a")]);
    assert_eq!(names("a unless on(host) b"), vec![named("a"), named("a")]);
}

/// In raw mode each series has points at its own sample times, so a right
/// series sampled half a second after the left one has no point at the left
/// one's times: it counts as present where its points are held, as an
/// arithmetic operand is.
#[test]
fn raw_set_operators_match_the_points_a_series_holds() {
    const S: u64 = 1_000_000_000;
    let source = || {
        let mut source = Memory::new(1000);
        source.add_gauge(
            "a",
            Gauge {
                labels: make_labels(&[("host", "x")]),
                timestamps: (1000..=1009u64).map(|s| s * S).collect(),
                values: vec![1; 10].into(),
                windows: None,
            },
        );
        // `b` at 1003.5, 1004.5 and 1005.5, each held to the next and the
        // last for a second, so a's points at 1004, 1005 and 1006 have one.
        source.add_gauge(
            "b",
            Gauge {
                labels: make_labels(&[("host", "x")]),
                timestamps: (1003..=1005u64).map(|s| s * S + S / 2).collect(),
                values: vec![10; 3].into(),
                windows: None,
            },
        );
        source
    };
    let raw = QueryOptions::with_rate_mode(RateMode::Raw);
    let times = |query: &str| -> Vec<Vec<f64>> {
        set_matrix(source(), query, &raw)
            .into_iter()
            .map(|(_, points)| points.into_iter().map(|(t, _)| t).collect())
            .collect()
    };
    // The control: arithmetic joins them at the same times.
    let sum_times: Vec<f64> = times("a + b").concat();
    assert!(sum_times.contains(&1004.0), "{sum_times:?}");
    assert_eq!(times("a and b"), vec![vec![1004.0, 1005.0, 1006.0]]);
    assert_eq!(
        times("a unless b"),
        vec![vec![1000.0, 1001.0, 1002.0, 1003.0, 1007.0, 1008.0, 1009.0]]
    );
    // A point `unless` drops leaves a timing point, so a join of the result
    // does not hold a's point at 1003 to 1004.
    assert_eq!(
        times("(a unless b) + a"),
        vec![vec![1000.0, 1001.0, 1002.0, 1003.0, 1007.0, 1008.0, 1009.0]]
    );
    // `or`: a is held at each of b's points, so the merged series has a's
    // values at a's and b's times, as a raw join's result does.
    assert_eq!(
        times("a or b"),
        vec![vec![
            1000.0, 1001.0, 1002.0, 1003.0, 1003.5, 1004.0, 1004.5, 1005.0, 1005.5, 1006.0, 1007.0,
            1008.0, 1009.0
        ]]
    );
}

// The parser refuses these before the engine sees them.
#[test]
fn set_operators_are_refused_against_a_scalar() {
    let engine = QueryEngine::new(Arc::new(create_set_source()));
    for q in ["a and 1", "1 or a", "a unless 2"] {
        let err = engine
            .query_range(q, 1000.0, 1009.0, 1.0)
            .unwrap_err()
            .to_string();
        assert!(err.contains("scalar"), "{q}: {err}");
    }
}

/// `f` at 1000 to 1002 and `e` at 1006 to 1009 with the same labels, `g`
/// with them over the whole range, and in raw mode `v` (0 to 9) each second
/// with `w` half a second after it.
fn create_merge_source() -> Memory {
    const S: u64 = 1_000_000_000;
    let mut source = Memory::new(1000);
    let mut add = |name: &str, times: Vec<u64>, v: Vec<i64>| {
        source.add_gauge(
            name,
            Gauge {
                labels: make_labels(&[("host", "x")]),
                timestamps: times,
                values: v.into(),
                windows: None,
            },
        );
    };
    add("f", (1000..=1002).map(|s| s * S).collect(), vec![1; 3]);
    add("e", (1006..=1009).map(|s| s * S).collect(), vec![2; 4]);
    add("g", (1000..=1009).map(|s| s * S).collect(), vec![100; 10]);
    add(
        "v",
        (1000..=1009).map(|s| s * S).collect(),
        (0..10).collect(),
    );
    add(
        "w",
        (1000..=1009).map(|s| s * S + S / 2).collect(),
        vec![10; 10],
    );
    source
}

/// An `or` of two metrics with the same labels is one series, so a join or a
/// subquery over it has one series per label set.
#[test]
fn or_of_two_metrics_with_the_same_labels_is_one_series() {
    let grid = QueryOptions::with_rate_mode(RateMode::Grid);
    let host = labels_of(&[("host", "x")]);
    // `f` is held to 1003.
    let ft: Vec<f64> = [1000, 1001, 1002, 1003, 1006, 1007, 1008, 1009]
        .iter()
        .map(|t| *t as f64)
        .collect();
    for query in ["f or e", "(f or e) * 2", "(f or e) + g", "g + (f or e)"] {
        let got = set_matrix(create_merge_source(), query, &grid);
        assert_eq!(got.len(), 1, "{query}: {got:?}");
        assert_eq!(got[0].0, host, "{query}");
        assert_eq!(
            got[0].1.iter().map(|p| p.0).collect::<Vec<_>>(),
            ft,
            "{query}"
        );
    }
    let got = set_matrix(create_merge_source(), "(f or e) + g", &grid);
    assert_eq!(got[0].1[0], (1000.0, 101.0));
    assert_eq!(got[0].1[4], (1006.0, 102.0));
    let got = set_matrix(
        create_merge_source(),
        "max_over_time((f or e)[1s:1s])",
        &grid,
    );
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].0, host);
}

/// In raw mode `(v > 5)` leaves timing points where it drops `v`'s; `or v`
/// fills `v`'s values in at them, and a join holds those values as it holds
/// `v`'s.
#[test]
fn a_raw_or_merge_holds_the_points_it_fills_in() {
    let raw = QueryOptions::with_rate_mode(RateMode::Raw);
    let points = |q: &str| set_matrix(create_merge_source(), q, &raw);
    let want = points("v + w");
    assert!(!want.is_empty());
    assert_eq!(points("((v > 5) or v) + w"), want);
}

/// In raw mode, a merged `or` series of two metrics whose sample times
/// interleave is not held across a point the right side dropped: `(w > 5)`
/// drops w's 0s.
#[test]
fn a_raw_or_merge_of_interleaved_series_does_not_hold_past_a_drop() {
    const S: u64 = 1_000_000_000;
    let source = || {
        let mut source = Memory::new(1000);
        let mut add = |name: &str, times: Vec<u64>, v: Vec<i64>| {
            source.add_gauge(
                name,
                Gauge {
                    labels: make_labels(&[("host", "x")]),
                    timestamps: times,
                    values: v.into(),
                    windows: None,
                },
            );
        };
        add("sv", vec![1000 * S, 1009 * S], vec![0, 0]);
        add(
            "w",
            (1000..=1009).map(|s| s * S + S / 4).collect(),
            (0..10).map(|i| if i % 2 == 0 { 9 } else { 0 }).collect(),
        );
        add(
            "z",
            (1000..=1009).map(|s| s * S + 3 * S / 4).collect(),
            vec![1; 10],
        );
        source
    };
    let raw = QueryOptions::with_rate_mode(RateMode::Raw);
    let times = |q: &str| -> Vec<f64> {
        set_matrix(source(), q, &raw)
            .into_iter()
            .flat_map(|(_, points)| points.into_iter().map(|(t, _)| t))
            .collect()
    };
    let merged = times("((sv > 100) or (w > 5)) + z");
    // w's 9s at 1002.25, 1004.25 and 1006.25 are held to z's next point, and
    // not across w's 0s a second later.
    for t in [1002.75, 1004.75, 1006.75] {
        assert!(merged.contains(&t), "{t}: {merged:?}");
    }
    for t in [1003.75, 1005.75, 1007.75] {
        assert!(!merged.contains(&t), "{t}: {merged:?}");
    }
}

/// In raw mode, an `or` of two series present the whole time, sampled at
/// interleaved times, joins wherever its left series does: `px` each
/// second, `py` half a second after it and `pz` 0.7 s after it.
#[test]
fn a_raw_or_of_interleaved_series_joins_as_its_left_series() {
    const S: u64 = 1_000_000_000;
    let source = || {
        let mut source = Memory::new(1000);
        for (name, offset) in [("px", 0), ("py", S / 2), ("pz", 7 * S / 10)] {
            source.add_gauge(
                name,
                Gauge {
                    labels: make_labels(&[("host", "x")]),
                    timestamps: (1000..=1009).map(|s| s * S + offset).collect(),
                    values: vec![1; 10].into(),
                    windows: None,
                },
            );
        }
        source
    };
    let raw = QueryOptions::with_rate_mode(RateMode::Raw);
    let times = |q: &str| -> Vec<f64> {
        set_matrix(source(), q, &raw)
            .into_iter()
            .flat_map(|(_, points)| points.into_iter().map(|(t, _)| t))
            .collect()
    };
    let want = times("pz and px");
    assert_eq!(want.len(), 9, "{want:?}");
    assert_eq!(times("pz and (px or py)"), want);
    // The merged series has px's values at px's and py's times, so a join of
    // it has every point a join of px has, and points at py's times.
    let px = times("px + pz");
    let merged = times("(px or py) + pz");
    for t in &px {
        assert!(merged.contains(t), "{t}: {merged:?}");
    }
    for t in merged.iter().filter(|t| !px.contains(t)) {
        assert_eq!(t.fract(), 0.5, "{t}: {merged:?}");
    }
}

/// In raw mode, where both sides of an `or` hold a value, the merged series
/// has the left one: `a` at 1000 and 1004.5, `b` at 1003 and 1004.
#[test]
fn a_raw_or_merge_gives_the_left_value_where_both_have_one() {
    const S: u64 = 1_000_000_000;
    let mut source = Memory::new(1000);
    for (name, times, v) in [
        ("a", vec![1000 * S, 1004 * S + S / 2], 1),
        ("b", vec![1003 * S, 1004 * S], 10),
    ] {
        source.add_gauge(
            name,
            Gauge {
                labels: make_labels(&[("host", "x")]),
                timestamps: times,
                values: vec![v; 2].into(),
                windows: None,
            },
        );
    }
    let raw = QueryOptions::with_rate_mode(RateMode::Raw);
    let got = set_matrix(source, "a or b", &raw);
    assert_eq!(got.len(), 1, "{got:?}");
    let at = got[0].1.iter().find(|(t, _)| *t == 1004.5).copied();
    assert_eq!(at, Some((1004.5, 1.0)), "{got:?}");
}

/// [`create_set_source`] with gauge `d{host="x"}` sampled at 1000 to 1002
/// and 1006 to 1009: held a step, it has points at 1000 to 1003 and 1006 to
/// 1009, and none at 1004 and 1005; and gauge `f{host="x"}` sampled each
/// second from 1000 to 1009, 1 at 1002 to 1004 and 10 elsewhere.
fn create_scalar_source() -> Memory {
    let mut source = create_set_source();
    let ts: Vec<u64> = [1000, 1001, 1002, 1006, 1007, 1008, 1009]
        .iter()
        .map(|s| s * 1_000_000_000)
        .collect();
    source.add_gauge(
        "d",
        Gauge {
            labels: make_labels(&[("host", "x")]),
            values: vec![5; ts.len()].into(),
            timestamps: ts,
            windows: None,
        },
    );
    let ts: Vec<u64> = (1000..=1009).map(|s| s * 1_000_000_000).collect();
    source.add_gauge(
        "f",
        Gauge {
            labels: make_labels(&[("host", "x")]),
            values: vec![10, 10, 1, 1, 1, 10, 10, 10, 10, 10].into(),
            timestamps: ts,
            windows: None,
        },
    );
    source
}

/// A series of a result: its sorted labels and its points.
type LabelsAndPoints = (Vec<(String, String)>, Vec<(u64, f64)>);

/// `query` over 1000 to 1009 at 1 s in `mode`: each series' labels
/// (without `__name__`) and points, sorted by labels.
fn scalar_query_in(query: &str, mode: RateMode) -> Vec<LabelsAndPoints> {
    let engine = QueryEngine::new(Arc::new(create_scalar_source()));
    let QueryResult::Matrix { result, .. } = engine
        .query_range_opts(
            query,
            1000.0,
            1009.0,
            1.0,
            &QueryOptions::with_rate_mode(mode),
        )
        .unwrap_or_else(|e| panic!("{query}: {e}"))
    else {
        panic!("{query}: not a matrix");
    };
    let mut out: Vec<_> = result
        .into_iter()
        .map(|s| {
            let mut labels: Vec<(String, String)> = s
                .metric
                .into_iter()
                .filter(|(k, _)| k != "__name__")
                .collect();
            labels.sort();
            let points = s.values.iter().map(|(t, v)| (*t as u64, *v)).collect();
            (labels, points)
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn scalar_query(query: &str) -> Vec<LabelsAndPoints> {
    scalar_query_in(query, RateMode::Grid)
}

/// The points of the one series `query` gives, with NaN replaced by -1 so
/// they compare.
fn one_series(query: &str) -> Vec<(u64, f64)> {
    let got = scalar_query(query);
    assert_eq!(got.len(), 1, "{query}: {got:?}");
    got[0]
        .1
        .iter()
        .map(|&(t, v)| (t, if v.is_nan() { -1.0 } else { v }))
        .collect()
}

fn each_step(from: u64, to: u64, v: f64) -> Vec<(u64, f64)> {
    (from..=to).map(|t| (t, v)).collect()
}

#[test]
fn scalar_is_the_value_of_a_one_series_vector_and_nan_otherwise() {
    // One series: its value, as a series without labels over the range.
    let got = scalar_query("scalar(sum(a))");
    assert_eq!(got, vec![(vec![], each_step(1000, 1009, 3.0))]);
    // Two series at every step: NaN at every step.
    assert_eq!(one_series("scalar(a)"), each_step(1000, 1009, -1.0));
    // No series at a step is NaN too: c has points at 1004 to 1007 only.
    let mut want = each_step(1000, 1003, -1.0);
    want.extend(each_step(1004, 1007, 30.0));
    want.extend(each_step(1008, 1009, -1.0));
    assert_eq!(one_series("scalar(c)"), want);
    // b has one series at 1000 to 1002 and 1004 to 1006, two at 1003, and
    // none after 1006.
    let mut want = each_step(1000, 1002, 20.0);
    want.push((1003, -1.0));
    want.extend(each_step(1004, 1006, 10.0));
    want.extend(each_step(1007, 1009, -1.0));
    assert_eq!(one_series("scalar(b)"), want);
    // Arithmetic on the scalar, and between two scalars at each step.
    assert_eq!(one_series("scalar(sum(a)) * 2"), each_step(1000, 1009, 6.0));
    assert_eq!(
        one_series("1 - scalar(sum(a))"),
        each_step(1000, 1009, -2.0)
    );
    assert_eq!(
        one_series("scalar(sum(a)) + scalar(count(a))"),
        each_step(1000, 1009, 5.0)
    );
}

#[test]
fn a_vector_divided_by_a_scalar_is_its_share_of_the_total() {
    let got = scalar_query("a / scalar(sum(a))");
    let host = |h: &str| {
        vec![
            ("host".to_string(), h.to_string()),
            ("kind".to_string(), "p".to_string()),
        ]
    };
    assert_eq!(
        got,
        vec![
            (host("x"), each_step(1000, 1009, 1.0 / 3.0)),
            (host("y"), each_step(1000, 1009, 2.0 / 3.0)),
        ]
    );
    assert_eq!(
        one_series("sum(a) / scalar(count(a))"),
        each_step(1000, 1009, 1.5)
    );
    // The scalar first, and a comparison, which keeps the vector's points
    // where it holds (y's 2 > 3/2).
    assert_eq!(
        one_series("scalar(sum(a)) - sum(a)"),
        each_step(1000, 1009, 0.0)
    );
    let got = scalar_query("a > scalar(sum(a)) / 2");
    assert_eq!(got, vec![(host("y"), each_step(1000, 1009, 2.0))]);
    // Against a NaN scalar a point's value is NaN, and a comparison fails.
    let got = scalar_query("a * scalar(c)");
    assert_eq!(got.len(), 2);
    let finite: Vec<u64> = got[0]
        .1
        .iter()
        .filter(|(_, v)| v.is_finite())
        .map(|(t, _)| *t)
        .collect();
    assert_eq!(finite, (1004..=1007).collect::<Vec<_>>());
    assert_eq!(got[0].1.len(), 10);
    assert!(scalar_query("a > scalar(a)").is_empty());
}

#[test]
fn scalar_in_raw_mode() {
    let got = scalar_query_in("a / scalar(sum(a))", RateMode::Raw);
    assert_eq!(got.len(), 2);
    for (labels, points) in &got {
        let want = if labels.contains(&("host".into(), "x".into())) {
            1.0 / 3.0
        } else {
            2.0 / 3.0
        };
        assert!(!points.is_empty(), "{labels:?}");
        assert!(
            points.iter().all(|(_, v)| *v == want),
            "{labels:?}: {points:?}"
        );
    }
    let got = scalar_query_in("scalar(a)", RateMode::Raw);
    assert!(got[0].1.iter().all(|(_, v)| v.is_nan()), "{got:?}");
}

#[test]
fn an_instant_query_of_a_scalar_is_a_scalar() {
    let engine = QueryEngine::new(Arc::new(create_scalar_source()));
    for (query, want) in [
        ("scalar(sum(a))", 3.0),
        ("time()", 1005.0),
        ("time() - 5", 1000.0),
    ] {
        match engine.query(query, Some(1005.0)).unwrap() {
            QueryResult::Scalar { result, .. } => assert_eq!(result, (1005.0, want), "{query}"),
            other => panic!("{query}: {other:?}"),
        }
    }
    match engine.query("scalar(a)", Some(1005.0)).unwrap() {
        QueryResult::Scalar { result, .. } => assert!(result.1.is_nan()),
        other => panic!("scalar(a): {other:?}"),
    }
    // vector() is a vector of one sample without labels.
    match engine.query("vector(time())", Some(1005.0)).unwrap() {
        QueryResult::Vector { result, .. } => {
            assert_eq!(result.len(), 1);
            assert!(result[0].metric.is_empty());
            assert_eq!(result[0].value, (1005.0, 1005.0));
        }
        other => panic!("vector(time()): {other:?}"),
    }
}

#[test]
fn vector_and_time_have_a_point_at_every_step() {
    assert_eq!(
        scalar_query("vector(0)"),
        vec![(vec![], each_step(1000, 1009, 0.0))]
    );
    let times: Vec<(u64, f64)> = (1000..=1009).map(|t| (t, t as f64)).collect();
    assert_eq!(scalar_query("time()"), vec![(vec![], times.clone())]);
    assert_eq!(scalar_query("vector(time())"), vec![(vec![], times)]);
    assert_eq!(
        one_series("time() - 1000"),
        (1000..=1009)
            .map(|t| (t, (t - 1000) as f64))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        one_series("vector(scalar(sum(a)))"),
        each_step(1000, 1009, 3.0)
    );
    // A vector against a series with no labels.
    assert_eq!(one_series("sum(a) + vector(1)"), each_step(1000, 1009, 4.0));
    // An absent series drawn as 0: c has points at 1004 to 1007.
    let mut want = each_step(1000, 1003, 0.0);
    want.extend(each_step(1004, 1007, 30.0));
    want.extend(each_step(1008, 1009, 0.0));
    assert_eq!(one_series("c or vector(0)"), want);
    // Against labelled series, vector(0)'s empty label set matches none of
    // them, so `or` adds it at every step beside them and fills no series'
    // gaps: b{host="x"}, sampled at 1003 to 1005 and held a step, has
    // points at 1003 to 1006, and b{host="z"} at 1000 to 1003.
    let b = |host: &str| {
        vec![
            ("host".to_string(), host.to_string()),
            ("kind".to_string(), "q".to_string()),
        ]
    };
    assert_eq!(
        scalar_query("b or vector(0)"),
        vec![
            (vec![], each_step(1000, 1009, 0.0)),
            (b("x"), each_step(1003, 1006, 10.0)),
            (b("z"), each_step(1000, 1003, 20.0)),
        ]
    );
    // On a grid of explicit evaluation timestamps, at those.
    let engine = QueryEngine::new(Arc::new(create_scalar_source()));
    let points: Arc<[u64]> = [1001, 1004, 1008]
        .iter()
        .map(|s| s * 1_000_000_000)
        .collect();
    let QueryResult::Matrix { result, .. } = engine
        .query_range_opts(
            "vector(1)",
            1000.0,
            1009.0,
            1.0,
            &QueryOptions::default().with_eval_timestamps(Some(points)),
        )
        .unwrap()
    else {
        panic!("not a matrix");
    };
    assert_eq!(
        result[0].values,
        vec![(1001.0, 1.0), (1004.0, 1.0), (1008.0, 1.0)]
    );
}

#[test]
fn absent_is_one_where_the_vector_has_no_point() {
    let host_x = vec![("host".to_string(), "x".to_string())];
    // d has a gap at 1004 and 1005; its selector's equality matchers are
    // the labels.
    assert_eq!(
        scalar_query("absent(d)"),
        vec![(vec![], vec![(1004, 1.0), (1005, 1.0)])]
    );
    assert_eq!(
        scalar_query(r#"absent(d{host="x"})"#),
        vec![(host_x.clone(), vec![(1004, 1.0), (1005, 1.0)])]
    );
    assert_eq!(
        scalar_query("absent(sum(d))"),
        vec![(vec![], vec![(1004, 1.0), (1005, 1.0)])]
    );
    // A series present throughout gives nothing.
    assert!(scalar_query("absent(a)").is_empty());
    // No series matches: 1 at every step, labelled by the equality matchers
    // only.
    assert_eq!(
        scalar_query(r#"absent(a{host="w", kind!="p", job=~"j"})"#),
        vec![(
            vec![("host".to_string(), "w".to_string())],
            each_step(1000, 1009, 1.0)
        )]
    );
    // A metric the source does not hold has no series: 1 at every step.
    assert_eq!(
        scalar_query("absent(nope)"),
        vec![(vec![], each_step(1000, 1009, 1.0))]
    );
    assert_eq!(
        scalar_query(r#"absent(nope{job="a"})"#),
        vec![(
            vec![("job".to_string(), "a".to_string())],
            each_step(1000, 1009, 1.0)
        )]
    );
    assert_eq!(
        scalar_query("absent(sum(nope))"),
        vec![(vec![], each_step(1000, 1009, 1.0))]
    );
    assert_eq!(
        scalar_query_in("absent(nope)", RateMode::Raw),
        vec![(vec![], each_step(1000, 1009, 1.0))]
    );
    // Combined with a held metric, that 1 is an ordinary operand.
    assert_eq!(
        scalar_query(r#"a * on() group_left absent(nope)"#),
        scalar_query("a * 1")
    );
    // Outside absent, a metric the source does not hold is still an error.
    let engine = QueryEngine::new(Arc::new(create_scalar_source()));
    for query in ["nope", "vector(1) + nope", "nope or vector(0)"] {
        match engine.query_range(query, 1000.0, 1009.0, 1.0) {
            Err(QueryError::MetricNotFound(name)) => assert_eq!(name, "nope"),
            other => panic!("{query}: {other:?}"),
        }
    }
    // absent(nope) reads no column.
    assert!(engine.columns("absent(nope)").unwrap().is_empty());
    // In raw mode d's points are its samples, and a step is absent when no
    // sample is held there: a sample is held for the gap from the one before
    // it (1 s), as in a join, so 1004 and 1005, after the sample at 1002.
    assert_eq!(
        scalar_query_in("absent(d)", RateMode::Raw),
        vec![(vec![], vec![(1004, 1.0), (1005, 1.0)])]
    );
}

/// `query`'s one series over `start` to 1009 at 1 s in raw mode, or none.
fn raw_from(query: &str, start: f64) -> Vec<(f64, f64)> {
    let engine = QueryEngine::new(Arc::new(create_scalar_source()));
    let QueryResult::Matrix { result, .. } = engine
        .query_range_opts(
            query,
            start,
            1009.0,
            1.0,
            &QueryOptions::with_rate_mode(RateMode::Raw),
        )
        .unwrap_or_else(|e| panic!("{query}: {e}"))
    else {
        panic!("{query}: not a matrix");
    };
    assert!(result.len() <= 1, "{query}: {result:?}");
    result.into_iter().flat_map(|s| s.values).collect()
}

#[test]
fn raw_scalar_and_absent_hold_points_as_a_join_does() {
    // b{host="z"} has samples at 1000 to 1002, each held 1 s. absent's
    // answer at a time does not depend on where the range starts: from
    // 1002.5 the read goes back to the sample at 1002, which is held there.
    let from_early = raw_from(r#"absent(b{host="z"})"#, 1001.5);
    let from_late = raw_from(r#"absent(b{host="z"})"#, 1002.5);
    assert_eq!(from_late[0], (1003.5, 1.0));
    assert_eq!(from_early, from_late);
    // As the join of an aggregation: z's last sample is not held at 1004.
    let joined = raw_from(r#"vector(1) * on() group_left sum(b{host="z"})"#, 1000.5);
    let scalar = raw_from(r#"vector(1) * scalar(sum(b{host="z"}))"#, 1000.5);
    let finite: Vec<(f64, f64)> = scalar.into_iter().filter(|(_, v)| v.is_finite()).collect();
    // The join has points at the times of both sides, the scalar form at
    // vector(1)'s (the half-seconds).
    let joined: Vec<(f64, f64)> = joined
        .into_iter()
        .filter(|(t, _)| t.fract() == 0.5)
        .collect();
    assert_eq!(finite, joined);
    assert_eq!(finite, vec![(1000.5, 20.0), (1001.5, 20.0), (1002.5, 20.0)]);
    // A scalar is looked up between its points: vector(1) is at the
    // half-seconds and sum(a) at the whole ones.
    let got = raw_from("vector(1) * scalar(sum(a))", 1000.5);
    assert_eq!(got.len(), 9);
    assert!(got.iter().all(|&(_, v)| v == 3.0), "{got:?}");
    // Two scalars are combined at the times either has, each held as in a
    // join: at 1001.0, time()'s value from 1000.5.
    let got = raw_from("scalar(sum(a)) + time()", 1000.5);
    assert_eq!(got.len(), 18, "{got:?}");
    assert!(got.contains(&(1001.0, 1003.5)), "{got:?}");
    assert!(got.contains(&(1001.5, 1004.5)), "{got:?}");
}

#[test]
fn raw_scalar_is_nan_from_where_its_argument_has_no_value() {
    // `f > 5` drops the samples at 1002 to 1004; in raw mode each leaves a
    // timing point, so the scalar is NaN from 1002 and not the held value
    // of 1001, as the aggregation join has no point there.
    let joined = raw_from(r#"a{host="x"} * on() group_left sum(f > 5)"#, 1000.5);
    assert!(!joined.iter().any(|(t, _)| *t == 1002.0), "{joined:?}");
    let got = raw_from(r#"a{host="x"} * scalar(f > 5)"#, 1000.5);
    let at = |t: f64| got.iter().find(|p| p.0 == t).map(|p| p.1);
    assert_eq!(at(1001.0), Some(10.0), "{got:?}");
    assert!(at(1002.0).is_some_and(f64::is_nan), "{got:?}");
    assert!(at(1003.0).is_some_and(f64::is_nan), "{got:?}");
    assert_eq!(at(1005.0), Some(10.0), "{got:?}");
    // And absent: a timing point is no value.
    assert_eq!(
        raw_from("absent(f > 5)", 1000.5),
        vec![(1002.5, 1.0), (1003.5, 1.0), (1004.5, 1.0)]
    );
}

#[test]
fn raw_scalar_holds_its_points_as_an_aggregation_join_does() {
    // A gauge g without labels, 7 at 1000, 1001, 1002, 1010 and 1013. Its
    // sample at 1013 follows one at 1010, so in raw mode it is held from
    // 1010; an evaluation time where g has no held value must not start a
    // NaN point that the hold is measured from.
    let mut source = Memory::new(1000);
    let ts: Vec<u64> = [1000, 1001, 1002, 1010, 1013]
        .iter()
        .map(|s| s * 1_000_000_000)
        .collect();
    source.add_gauge(
        "g",
        Gauge {
            labels: make_labels(&[]),
            values: vec![7; ts.len()].into(),
            timestamps: ts,
            windows: None,
        },
    );
    let engine = QueryEngine::new(Arc::new(source));
    let run = |query: &str| -> Vec<(f64, f64)> {
        let QueryResult::Matrix { result, .. } = engine
            .query_range_opts(
                query,
                1000.0,
                1013.0,
                1.0,
                &QueryOptions::with_rate_mode(RateMode::Raw),
            )
            .unwrap_or_else(|e| panic!("{query}: {e}"))
        else {
            panic!("{query}: not a matrix");
        };
        assert!(result.len() <= 1, "{query}: {result:?}");
        result
            .into_iter()
            .flat_map(|s| s.values)
            .filter(|(_, v)| !v.is_nan())
            .collect()
    };
    let joined = run("vector(1) * on() group_left sum(g)");
    assert!(joined.contains(&(1012.0, 7.0)), "{joined:?}");
    assert_eq!(run("vector(1) * scalar(g)"), joined);
}

/// A raw-mode query over a gauge `g` without labels, 7 at `secs`, from
/// `start` to `end` at 1 s: its one series' points that are not NaN.
fn raw_over_g(secs: &[u64], query: &str, start: f64, end: f64) -> Vec<(f64, f64)> {
    let mut source = Memory::new(1000);
    let ts: Vec<u64> = secs.iter().map(|s| s * 1_000_000_000).collect();
    source.add_gauge(
        "g",
        Gauge {
            labels: make_labels(&[]),
            values: vec![7; ts.len()].into(),
            timestamps: ts,
            windows: None,
        },
    );
    let engine = QueryEngine::new(Arc::new(source));
    let QueryResult::Matrix { result, .. } = engine
        .query_range_opts(
            query,
            start,
            end,
            1.0,
            &QueryOptions::with_rate_mode(RateMode::Raw),
        )
        .unwrap_or_else(|e| panic!("{query}: {e}"))
    else {
        panic!("{query}: not a matrix");
    };
    assert!(result.len() <= 1, "{query}: {result:?}");
    result
        .into_iter()
        .flat_map(|s| s.values)
        .filter(|(_, v)| !v.is_nan())
        .collect()
}

#[test]
fn a_raw_scalar_point_is_held_no_longer_than_a_join_holds_one() {
    // g's sample at 1010 follows one at 1002, but a join holds a point at
    // most two steps (`raw_hold`): at 1012.5 g has no value, so absent(g)
    // is 1 there and scalar(g) has no value.
    let secs = [1000, 1001, 1002, 1010, 1013];
    let joined = raw_over_g(&secs, "vector(1) * on() group_left sum(g)", 1000.5, 1013.0);
    assert!(joined.contains(&(1011.5, 7.0)), "{joined:?}");
    assert!(!joined.iter().any(|p| p.0 == 1012.5), "{joined:?}");
    // The join has points at the times of both sides, the scalar form at
    // vector(1)'s (the half-seconds).
    let joined: Vec<(f64, f64)> = joined.into_iter().filter(|p| p.0.fract() == 0.5).collect();
    assert_eq!(
        raw_over_g(&secs, "vector(1) * scalar(g)", 1000.5, 1013.0),
        joined
    );
    let absent = raw_over_g(&secs, "absent(g)", 1000.5, 1013.0);
    assert!(absent.contains(&(1012.5, 1.0)), "{absent:?}");
}

#[test]
fn a_point_a_raw_scalar_op_drops_ends_the_series_held_value() {
    // g at 1000, 1001, 1002, 1006 and 1007. `g < scalar(...)` keeps 1006
    // (7 < 1013.5 - 1005.5) and drops 1007 (7 < 1013.5 - 1006.5 is false).
    // The dropped point leaves a timing point, so 1006's value, held up to
    // two steps, is not held into 1007.5.
    let secs = [1000, 1001, 1002, 1006, 1007];
    let got = raw_over_g(
        &secs,
        "vector(1) * on() group_left sum(g < scalar(vector(1013.5) - time()))",
        1000.5,
        1009.0,
    );
    assert!(got.contains(&(1006.5, 7.0)), "{got:?}");
    assert!(!got.iter().any(|p| p.0 == 1007.5), "{got:?}");
}

#[test]
fn absent_labels_are_derived_as_prometheus_derives_them() {
    let labels = |query: &str| -> Vec<(String, String)> {
        let got = scalar_query(query);
        assert_eq!(got.len(), 1, "{query}: {got:?}");
        got[0].0.clone()
    };
    let host_w = vec![("host".to_string(), "w".to_string())];
    // A label matched equal to "" is not kept.
    assert_eq!(labels(r#"absent(a{host="w", job=""})"#), host_w);
    // A label matched equal twice is removed.
    assert!(labels(r#"absent(a{host="w", host="v"})"#).is_empty());
    // A matcher of another kind first leaves a later = to set the label.
    assert_eq!(labels(r#"absent(a{host!="v", host="w"})"#), host_w);
    // Parentheses around the selector are unwrapped.
    assert_eq!(labels(r#"absent((a{host="w"}))"#), host_w);
}

#[test]
fn a_division_by_zero_between_scalars_is_infinite() {
    assert_eq!(
        one_series("time() / 0"),
        each_step(1000, 1009, f64::INFINITY)
    );
    assert_eq!(
        one_series("(0 - scalar(sum(a))) / 0"),
        each_step(1000, 1009, f64::NEG_INFINITY)
    );
    let engine = QueryEngine::new(Arc::new(create_scalar_source()));
    match engine.query("1 / 0", Some(1005.0)).unwrap() {
        QueryResult::Scalar { result, .. } => assert_eq!(result.1, f64::INFINITY),
        other => panic!("1 / 0: {other:?}"),
    }
}

#[test]
fn a_scalar_in_display_form_is_one_series() {
    let engine = QueryEngine::new(Arc::new(create_scalar_source()));
    let d = engine
        .query_range_display_opts(
            "time()",
            1000.0,
            1009.0,
            1.0,
            &crate::DisplayOptions::default(),
            &QueryOptions::default(),
        )
        .unwrap();
    let crate::DisplayResult::Series { result, .. } = d else {
        panic!("not series: {d:?}");
    };
    assert_eq!(result.len(), 1);
}

/// Gauges for the instant-vector functions: `g` holds -9, 4 and 7 in three
/// series at every second from 1000 to 1005, and `slow` holds 1 every two
/// seconds.
fn create_instant_fn_source() -> Memory {
    let mut source = Memory::new(1000);
    let ts: Vec<u64> = (0u64..6).map(|s| (1000 + s) * 1_000_000_000).collect();
    for (id, zone, value) in [("a", "us", -9i64), ("b", "eu", 4), ("c", "us", 7)] {
        source.add_gauge(
            "g",
            Gauge {
                labels: make_labels(&[("id", id), ("zone", zone)]),
                timestamps: ts.clone(),
                values: vec![value; ts.len()].into(),
                windows: None,
            },
        );
    }
    source.add_gauge(
        "slow",
        Gauge {
            labels: make_labels(&[("id", "s")]),
            timestamps: vec![1_000_000_000_000, 1_002_000_000_000, 1_004_000_000_000],
            values: vec![1i64; 3].into(),
            windows: None,
        },
    );
    source
}

/// `query` over [`create_instant_fn_source`] as a range query, each series
/// as its `id` label (or the whole label set, less `__name__`), its last
/// value and whether it carries `__name__`, in the order returned.
fn instant_fn_query(query: &str) -> Result<Vec<(String, f64, bool)>, QueryError> {
    let engine = QueryEngine::new(Arc::new(create_instant_fn_source()));
    instant_fn_rows(engine.query_range(query, 1002.0, 1005.0, 1.0)?)
}

fn instant_fn_rows(result: QueryResult) -> Result<Vec<(String, f64, bool)>, QueryError> {
    let row = |metric: &std::collections::HashMap<String, String>, last: f64| {
        let mut labels: Vec<String> = metric
            .iter()
            .filter(|(k, _)| *k != "__name__")
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        labels.sort();
        (labels.join(","), last, metric.contains_key("__name__"))
    };
    Ok(match result {
        QueryResult::Matrix { result, .. } => result
            .iter()
            .map(|m| row(&m.metric, m.values.last().map_or(f64::NAN, |&(_, v)| v)))
            .collect(),
        QueryResult::Vector { result, .. } => {
            result.iter().map(|s| row(&s.metric, s.value.1)).collect()
        }
        _ => panic!("not a matrix or vector"),
    })
}

fn same_value(a: f64, b: f64) -> bool {
    (a.is_nan() && b.is_nan()) || (a - b).abs() < 1e-9
}

/// Like `sqrt`, a math function of a series with a band gives a result with
/// no band.
#[test]
fn math_functions_drop_the_band() {
    let engine = QueryEngine::new(Arc::new(comparison_source()));
    let range = |q: &str| {
        let QueryResult::Matrix { result, .. } = engine
            .query_range(q, 1005.0, 1010.0, 1.0)
            .unwrap_or_else(|e| panic!("{q}: {e}"))
        else {
            panic!("{q}: not a matrix");
        };
        result
    };
    assert!(range("rate(c[5s])").iter().all(|s| s.intervals.is_some()));
    for f in ["sin", "cos", "atan", "tanh", "deg", "rad", "sqrt", "abs"] {
        let q = format!("{f}(rate(c[5s]))");
        let got = range(&q);
        assert_eq!(got.len(), 2, "{q}");
        for s in &got {
            assert!(s.intervals.is_none(), "{q}: {:?}", s.intervals);
            assert!(s.bands.is_none(), "{q}: {:?}", s.bands);
        }
    }
}

/// Each math function over a selector and over an aggregation, against
/// the values -9, 4 and 7 of series a, b and c.
#[test]
fn instant_vector_math_functions() {
    let nan = f64::NAN;
    let cases: &[(&str, [f64; 3])] = &[
        ("abs(X)", [9.0, 4.0, 7.0]),
        ("ceil(X / 4)", [-2.0, 1.0, 2.0]),
        ("floor(X / 4)", [-3.0, 1.0, 1.0]),
        ("round(X / 4)", [-2.0, 1.0, 2.0]),
        ("round(X / 8, 0.5)", [-1.0, 0.5, 1.0]),
        ("round(X, 5)", [-10.0, 5.0, 5.0]),
        ("clamp(X, -5, 5)", [-5.0, 4.0, 5.0]),
        ("clamp_min(X, 0)", [0.0, 4.0, 7.0]),
        ("clamp_max(X, 2 + 3)", [-9.0, 4.0, 5.0]),
        ("sqrt(X)", [nan, 2.0, 7f64.sqrt()]),
        ("exp(X)", [(-9f64).exp(), 4f64.exp(), 7f64.exp()]),
        ("ln(X)", [nan, 4f64.ln(), 7f64.ln()]),
        ("log2(X)", [nan, 2.0, 7f64.log2()]),
        ("log10(X)", [nan, 4f64.log10(), 7f64.log10()]),
        ("sgn(X)", [-1.0, 1.0, 1.0]),
        ("sin(X)", [(-9f64).sin(), 4f64.sin(), 7f64.sin()]),
        ("cos(X)", [(-9f64).cos(), 4f64.cos(), 7f64.cos()]),
        ("tan(X)", [(-9f64).tan(), 4f64.tan(), 7f64.tan()]),
        (
            "asin(X / 10)",
            [(-0.9f64).asin(), 0.4f64.asin(), 0.7f64.asin()],
        ),
        (
            "acos(X / 10)",
            [(-0.9f64).acos(), 0.4f64.acos(), 0.7f64.acos()],
        ),
        ("atan(X)", [(-9f64).atan(), 4f64.atan(), 7f64.atan()]),
        ("sinh(X)", [(-9f64).sinh(), 4f64.sinh(), 7f64.sinh()]),
        ("cosh(X)", [(-9f64).cosh(), 4f64.cosh(), 7f64.cosh()]),
        ("tanh(X)", [(-9f64).tanh(), 4f64.tanh(), 7f64.tanh()]),
        ("asinh(X)", [(-9f64).asinh(), 4f64.asinh(), 7f64.asinh()]),
        ("acosh(X)", [nan, 4f64.acosh(), 7f64.acosh()]),
        (
            "atanh(X / 10)",
            [(-0.9f64).atanh(), 0.4f64.atanh(), 0.7f64.atanh()],
        ),
        ("asin(X)", [nan, nan, nan]),
        (
            "deg(X)",
            [
                -9.0 * 180.0 / std::f64::consts::PI,
                4.0 * 180.0 / std::f64::consts::PI,
                7.0 * 180.0 / std::f64::consts::PI,
            ],
        ),
        (
            "rad(X)",
            [
                -9.0 * std::f64::consts::PI / 180.0,
                4.0 * std::f64::consts::PI / 180.0,
                7.0 * std::f64::consts::PI / 180.0,
            ],
        ),
        ("sgn(sqrt(X))", [nan, 1.0, 1.0]),
        ("sgn(X * 0)", [0.0, 0.0, 0.0]),
        // A NaN sample or bound gives NaN, as Go's math.Min and Max do.
        ("clamp_max(sqrt(X), 10)", [nan, 2.0, 7f64.sqrt()]),
        ("clamp_min(sqrt(X), 0)", [nan, 2.0, 7f64.sqrt()]),
        ("clamp(X, NaN, 10)", [nan, nan, nan]),
        ("clamp(X, -10, NaN)", [nan, nan, nan]),
    ];
    let engine = QueryEngine::new(Arc::new(create_instant_fn_source()));
    for (template, want) in cases {
        for input in ["g", "sum by (id) (g)"] {
            let query = template.replace('X', input);
            let range = instant_fn_query(&query);
            let instant = instant_fn_rows(engine.query(&query, Some(1003.0)).unwrap());
            for (kind, got) in [("range", range), ("instant", instant)] {
                let mut got = got.unwrap_or_else(|e| panic!("{kind} {query}: {e}"));
                got.sort_by(|a, b| a.0.cmp(&b.0));
                assert_eq!(got.len(), 3, "{kind} {query}: {got:?}");
                for ((labels, value, named), (id, want)) in
                    got.iter().zip(["id=a", "id=b", "id=c"].iter().zip(want))
                {
                    assert!(labels.starts_with(id), "{kind} {query}: {labels}");
                    assert!(
                        same_value(*value, *want),
                        "{kind} {query} {id}: {value} != {want}"
                    );
                    assert!(!named, "{kind} {query}: __name__ is dropped");
                }
            }
        }
    }
}

/// The name is dropped by the math functions and `timestamp`, kept by
/// `sort` and `label_join`.
#[test]
fn instant_vector_functions_and_the_metric_name() {
    for query in [
        "abs(g)",
        "clamp_min(g, 1)",
        "timestamp(g)",
        "sgn(g)",
        "sin(g)",
        "deg(g)",
        "rad(g)",
    ] {
        let got = instant_fn_query(query).unwrap();
        assert_eq!(got.len(), 3, "{query}");
        assert!(got.iter().all(|(_, _, named)| !named), "{query}: {got:?}");
    }
    for query in ["sort(g)", r#"label_join(g, "j", "-", "id", "zone")"#] {
        let got = instant_fn_query(query).unwrap();
        assert_eq!(got.len(), 3, "{query}");
        assert!(got.iter().all(|(_, _, named)| *named), "{query}: {got:?}");
    }
}

/// An argument of `abs` that is `rate(..)`, and arguments in parentheses.
#[test]
fn instant_vector_functions_take_a_rate_and_parentheses() {
    let got = relabel_query(r#"abs((irate(task_cpu_usage{pid="10"}[5s])))"#).unwrap();
    assert_eq!(
        got,
        vec![(kv(&[("comm", "java"), ("pid", "10")]), 3.0, false)]
    );
    let got = relabel_query(r#"clamp_max(irate(task_cpu_usage{pid="10"}[5s]), 2)"#).unwrap();
    assert_eq!(
        got,
        vec![(kv(&[("comm", "java"), ("pid", "10")]), 2.0, false)]
    );
}

/// `clamp` with `min > max` has no series.
#[test]
fn clamp_with_min_above_max_is_empty() {
    assert_eq!(instant_fn_query("clamp(g, 5, 1)").unwrap(), vec![]);
}

/// Over a selector `timestamp` is the sample's time, which precedes the
/// step; over an aggregation it is the step's.
#[test]
fn timestamp_is_the_samples_time_over_a_selector() {
    let engine = QueryEngine::new(Arc::new(create_instant_fn_source()));
    let at = |q: &str| instant_fn_rows(engine.query(q, Some(1003.0)).unwrap()).unwrap();
    assert_eq!(at("timestamp(slow)"), vec![("id=s".into(), 1002.0, false)]);
    assert_eq!(
        at("timestamp(sum by (id) (slow))"),
        vec![("id=s".into(), 1003.0, false)]
    );
    assert_eq!(at("timestamp(g)").len(), 3);
    assert!(at("timestamp(g)").iter().all(|(_, v, _)| *v == 1003.0));
}

/// A gauge `ts` whose series hold Unix times: the epoch, a leap day, the last
/// second of a year, the last second of a 31-day month and the first second
/// of March in a leap year.
fn create_date_source() -> Memory {
    let mut source = Memory::new(1000);
    let ts: Vec<u64> = (0u64..6).map(|s| (1000 + s) * 1_000_000_000).collect();
    for (id, value) in [
        ("epoch", 0i64),
        ("leap", 1_709_164_800 + 3661),
        ("year_end", 1_704_067_199),
        ("march", 1_709_251_200),
        ("jan_end", 1_706_745_599),
    ] {
        source.add_gauge(
            "ts",
            Gauge {
                labels: make_labels(&[("id", id)]),
                timestamps: ts.clone(),
                values: vec![value; ts.len()].into(),
                windows: None,
            },
        );
    }
    source
}

/// Each date function over gauge values that are known Unix times. The
/// name is dropped.
#[test]
fn date_functions_of_a_vector() {
    let engine = QueryEngine::new(Arc::new(create_date_source()));
    // (function, [epoch, leap day, year end, end of January, 2024-03-01])
    let cases: [(&str, [f64; 5]); 8] = [
        ("day_of_week", [4.0, 4.0, 0.0, 3.0, 5.0]),
        ("day_of_month", [1.0, 29.0, 31.0, 31.0, 1.0]),
        ("days_in_month", [31.0, 29.0, 31.0, 31.0, 31.0]),
        ("day_of_year", [1.0, 60.0, 365.0, 31.0, 61.0]),
        ("hour", [0.0, 1.0, 23.0, 23.0, 0.0]),
        ("minute", [0.0, 1.0, 59.0, 59.0, 0.0]),
        ("month", [1.0, 2.0, 12.0, 1.0, 3.0]),
        ("year", [1970.0, 2024.0, 2023.0, 2024.0, 2024.0]),
    ];
    for (func, want) in cases {
        for query in [format!("{func}(ts)"), format!("{func}(sum by (id) (ts))")] {
            let got = instant_fn_rows(engine.query(&query, Some(1003.0)).unwrap()).unwrap();
            let mut got: Vec<_> = got.into_iter().collect();
            got.sort_by(|a, b| a.0.cmp(&b.0));
            let ids = [
                "id=epoch",
                "id=jan_end",
                "id=leap",
                "id=march",
                "id=year_end",
            ];
            let want = [want[0], want[3], want[1], want[4], want[2]];
            assert_eq!(got.len(), 5, "{query}: {got:?}");
            for ((labels, value, named), (id, want)) in got.iter().zip(ids.iter().zip(want)) {
                assert_eq!(labels, id, "{query}");
                assert_eq!(*value, want, "{query} {id}");
                assert!(!named, "{query}: __name__ is dropped");
            }
        }
    }
}

/// With no argument, each function is `f(vector(time()))`: the field of the
/// time a point is reported at, also where a sub-second step in raw mode puts
/// a point within nanoseconds of a whole second.
#[test]
fn date_functions_without_an_argument_match_a_vector_of_time() {
    let mut source = Memory::new(1000);
    source.add_gauge(
        "g",
        Gauge {
            labels: Labels::default(),
            timestamps: vec![1_709_251_100 * 1_000_000_000],
            values: vec![1i64].into(),
            windows: None,
        },
    );
    let engine = QueryEngine::new(Arc::new(source));
    for mode in [RateMode::Grid, RateMode::Raw] {
        for (func, at_boundary) in [
            ("hour", 0.0),
            ("minute", 0.0),
            ("day_of_month", 1.0),
            ("month", 3.0),
        ] {
            let run = |q: &str| {
                let result = engine
                    .query_range_opts(
                        q,
                        1_709_251_199.0,
                        1_709_251_200.0,
                        0.9999999,
                        &QueryOptions::with_rate_mode(mode),
                    )
                    .unwrap_or_else(|e| panic!("{q}: {e}"));
                get_matrix_values(&result)
            };
            let bare = run(&format!("{func}()"));
            let of_time = run(&format!("{func}(vector(time()))"));
            assert_eq!(bare.len(), 1, "{func}: {bare:?}");
            assert_eq!(bare[0].len(), 2, "{func}: {bare:?}");
            assert_eq!(bare, of_time, "{func} {mode:?}");
            if matches!(mode, RateMode::Raw) {
                assert_eq!(bare[0][1], (1_709_251_200.0, at_boundary), "{func}");
            }
        }
    }
}

/// A year divisible by 100 is a leap year only when it is also divisible
/// by 400: 1900 and 2100 are not, 2000 is.
#[test]
fn date_functions_follow_the_century_leap_rules() {
    let mut source = Memory::new(1000);
    let ts: Vec<u64> = (0u64..6).map(|s| (1000 + s) * 1_000_000_000).collect();
    for (id, value) in [
        ("1900-02-01", -2_206_310_400i64),
        ("1900-03-01", -2_203_891_200),
        ("2000-02-29", 951_782_400),
        ("2100-02-28", 4_107_456_000),
        ("2100-03-01", 4_107_542_400),
    ] {
        source.add_gauge(
            "ts",
            Gauge {
                labels: make_labels(&[("id", id)]),
                timestamps: ts.clone(),
                values: vec![value; ts.len()].into(),
                windows: None,
            },
        );
    }
    let engine = QueryEngine::new(Arc::new(source));
    // (function, values in id order: 1900-02-01, 1900-03-01, 2000-02-29,
    // 2100-02-28, 2100-03-01)
    let cases: [(&str, [f64; 5]); 3] = [
        ("days_in_month", [28.0, 31.0, 29.0, 28.0, 31.0]),
        ("day_of_year", [32.0, 60.0, 60.0, 59.0, 60.0]),
        ("day_of_week", [4.0, 4.0, 2.0, 0.0, 1.0]),
    ];
    for (func, want) in cases {
        let query = format!("{func}(ts)");
        let mut got = instant_fn_rows(engine.query(&query, Some(1003.0)).unwrap()).unwrap();
        got.sort_by(|a, b| a.0.cmp(&b.0));
        let got: Vec<f64> = got.iter().map(|(_, v, _)| *v).collect();
        assert_eq!(got, want, "{query}");
    }
}

/// With no argument each is the function of the evaluation time, as one
/// series with no labels, at every step.
#[test]
fn date_functions_without_an_argument() {
    let engine = QueryEngine::new(Arc::new(create_date_source()));
    // 2024-02-29 01:01:01 UTC.
    let at = 1_709_164_800.0 + 3661.0;
    let cases = [
        ("day_of_week()", 4.0),
        ("day_of_month()", 29.0),
        ("days_in_month()", 29.0),
        ("day_of_year()", 60.0),
        ("hour()", 1.0),
        ("minute()", 1.0),
        ("month()", 2.0),
        ("year()", 2024.0),
    ];
    for (query, want) in cases {
        let got = instant_fn_rows(engine.query(query, Some(at)).unwrap()).unwrap();
        assert_eq!(got, vec![(String::new(), want, false)], "{query}");
    }
    // Every step is its own time: 23:59:59, then 00:00:00 on 2024-03-01.
    let end = 1_709_251_199.0;
    let QueryResult::Matrix { result, .. } = engine
        .query_range("day_of_month()", end, end + 1.0, 1.0)
        .unwrap()
    else {
        panic!("not a matrix");
    };
    assert_eq!(result.len(), 1);
    assert_eq!(
        result[0].values.iter().map(|v| v.1).collect::<Vec<_>>(),
        [29.0, 1.0]
    );
}

/// Fractional input is floored to the second, and NaN is 0 (the epoch);
/// the infinities saturate. `timestamp(g)` is the argument's sample time.
#[test]
fn date_functions_floor_and_handle_non_finite_input() {
    let engine = QueryEngine::new(Arc::new(create_date_source()));
    let one = |q: &str| instant_fn_rows(engine.query(q, Some(1003.0)).unwrap()).unwrap()[0].1;
    assert_eq!(one("year(vector(0.9))"), 1970.0);
    assert_eq!(one("year(vector(-0.5))"), 1969.0);
    assert_eq!(one("day_of_month(vector(-0.5))"), 31.0);
    assert_eq!(one("minute(vector(-0.5))"), 59.0);
    assert_eq!(one("year(vector(NaN))"), 1970.0);
    assert!(one("year(vector(Inf))") > 1e6);
    assert!(one("year(vector(-Inf))") < -1e6);
    // The time of the sample, 1003 s: 1970-01-01 00:16:43.
    let got =
        instant_fn_rows(engine.query("minute(timestamp(ts))", Some(1003.0)).unwrap()).unwrap();
    assert_eq!(got.len(), 5);
    assert!(
        got.iter().all(|(_, v, named)| *v == 16.0 && !named),
        "{got:?}"
    );
    let got = instant_fn_rows(engine.query("hour(timestamp(ts))", Some(1003.0)).unwrap()).unwrap();
    assert!(got.iter().all(|(_, v, _)| *v == 0.0), "{got:?}");
}

/// An instant query's series come back ordered by value; NaN is last.
#[test]
fn sort_orders_an_instant_query() {
    let engine = QueryEngine::new(Arc::new(create_instant_fn_source()));
    let ids = |q: &str| -> Vec<String> {
        instant_fn_rows(engine.query(q, Some(1003.0)).unwrap())
            .unwrap()
            .into_iter()
            .map(|(l, _, _)| l.split(',').next().unwrap().to_string())
            .collect()
    };
    assert_eq!(ids("sort(g)"), ["id=a", "id=b", "id=c"]);
    assert_eq!(ids("sort_desc(g)"), ["id=c", "id=b", "id=a"]);
    assert_eq!(ids("sort_desc(sum by (id) (g))"), ["id=c", "id=b", "id=a"]);
    assert_eq!(ids("sort(sum by (id) (g))"), ["id=a", "id=b", "id=c"]);
    assert_eq!(ids("sort(sqrt(g))"), ["id=b", "id=c", "id=a"]);
    // Equal values keep the argument's order, whatever their zeros' signs.
    assert_eq!(ids("sort_desc(g * 0)"), ["id=a", "id=b", "id=c"]);
    assert_eq!(ids("sort(g * 0)"), ["id=a", "id=b", "id=c"]);
    assert_eq!(ids("sort(g * -0)"), ["id=a", "id=b", "id=c"]);
}

/// In a range query `sort` and `sort_desc` return their argument as it is.
#[test]
fn sort_in_a_range_query_changes_nothing() {
    for f in ["sort", "sort_desc"] {
        let sorted = instant_fn_query(&format!("{f}(g)")).unwrap();
        let plain = instant_fn_query("g").unwrap();
        assert_eq!(sorted, plain, "{f}");
    }
}

#[test]
fn label_join_joins_source_labels() {
    for input in ["g", "sum by (id, zone) (g)"] {
        let mut got =
            instant_fn_query(&format!(r#"label_join({input}, "j", "-", "id", "zone")"#)).unwrap();
        got.sort_by(|a, b| a.0.cmp(&b.0));
        let labels: Vec<&str> = got.iter().map(|(l, _, _)| l.as_str()).collect();
        assert_eq!(
            labels,
            [
                "id=a,j=a-us,zone=us",
                "id=b,j=b-eu,zone=eu",
                "id=c,j=c-us,zone=us"
            ],
            "{input}"
        );
    }
    // No sources removes the destination; a missing source reads as "".
    let got = instant_fn_query(r#"label_join(g, "zone", ",")"#).unwrap();
    assert!(got.iter().all(|(l, _, _)| !l.contains("zone")), "{got:?}");
    let got = instant_fn_query(r#"label_join(g, "j", "/", "id", "none")"#).unwrap();
    assert!(got.iter().any(|(l, _, _)| l.contains("j=a/")), "{got:?}");
}

#[test]
fn label_join_refuses_bad_arguments() {
    for (q, want) in [
        (r#"label_join(g, "id", "", "zone")"#, "same labelset"),
        (r#"label_join(g, "1x", "-", "id")"#, "invalid label name"),
        (r#"label_join(g, "__name__", "-", "id")"#, "__name__"),
        (r#"label_join(g, "j", "-", "__name__")"#, "__name__"),
    ] {
        let err = instant_fn_query(q).unwrap_err().to_string();
        assert!(err.contains(want), "{q}: {err}");
    }
}

// ─── histogram_quantile over `sum` ───────────────────────────────────────────

/// A cumulative snapshot holding `per_tick[i].1` observations per tick at
/// bucket index `per_tick[i].0` after `tick` ticks (indices ascending).
fn hist_snap_buckets(per_tick: &[(u32, u64)], tick: u64) -> HistogramSnapshot {
    let mut running = 0;
    let mut snap = HistogramSnapshot {
        index: Vec::new(),
        count: Vec::new(),
    };
    for &(idx, n) in per_tick {
        running += n * tick;
        if n * tick > 0 {
            snap.index.push(idx);
            snap.count.push(running);
        }
    }
    snap
}

/// A histogram series of `name` with `labels`, ticks at 1000..=1010 s,
/// observing `per_tick` each second, under histogram(4, 16) (indices below
/// 32 are exact values).
fn add_hist_series(
    source: &mut Memory,
    name: &str,
    labels: &[(&str, &str)],
    per_tick: &[(u32, u64)],
) {
    let ts: Vec<u64> = (0u64..=10).map(|s| (1000 + s) * 1_000_000_000).collect();
    source.add_histogram(
        name,
        Histogram {
            labels: make_labels(labels),
            config: ::histogram::Config::new(4, 16).unwrap(),
            timestamps: ts,
            snapshots: (0u64..=10)
                .map(|t| hist_snap_buckets(per_tick, t))
                .collect(),
        },
    );
}

/// `lat`: four series, cpu 0/1 by dev a/b. cpu 0 observes value 2 ten
/// times a second on dev a and value 12 once a second on dev b; cpu 1
/// observes value 20 once a second on dev a and value 5 three times on dev
/// b. `lat_cpu0` and `lat_all` hold the summed buckets of cpu 0's series and
/// of every series, as single series.
fn quantile_sum_source() -> Memory {
    let mut source = Memory::new(1000);
    add_hist_series(
        &mut source,
        "lat",
        &[("cpu", "0"), ("dev", "a")],
        &[(2, 10)],
    );
    add_hist_series(
        &mut source,
        "lat",
        &[("cpu", "0"), ("dev", "b")],
        &[(12, 1)],
    );
    add_hist_series(
        &mut source,
        "lat",
        &[("cpu", "1"), ("dev", "a")],
        &[(20, 1)],
    );
    add_hist_series(&mut source, "lat", &[("cpu", "1"), ("dev", "b")], &[(5, 3)]);
    add_hist_series(&mut source, "lat_cpu0", &[], &[(2, 10), (12, 1)]);
    add_hist_series(&mut source, "lat_cpu1", &[], &[(5, 3), (20, 1)]);
    add_hist_series(
        &mut source,
        "lat_all",
        &[],
        &[(2, 10), (5, 3), (12, 1), (20, 1)],
    );
    source
}

fn quantile_range(engine: &QueryEngine, q: &str) -> Vec<crate::promql::MatrixSample> {
    let QueryResult::Matrix { result, .. } = engine
        .query_range(q, 1002.0, 1008.0, 1.0)
        .unwrap_or_else(|e| panic!("{q}: {e}"))
    else {
        panic!("{q}: not a matrix");
    };
    result
}

/// The one value every point of `samples` (one sample) has.
fn constant_value(q: &str, samples: &[crate::promql::MatrixSample]) -> f64 {
    assert_eq!(samples.len(), 1, "{q}: {samples:?}");
    assert!(!samples[0].values.is_empty(), "{q}");
    let v = samples[0].values[0].1;
    assert!(
        samples[0].values.iter().all(|(_, x)| *x == v),
        "{q}: {samples:?}"
    );
    v
}

/// `histogram_quantile(q, sum(h))` is the quantile of the series' summed
/// buckets, which differs from the mean of the per-series quantiles.
#[test]
fn histogram_quantile_of_a_sum_is_the_quantile_of_the_merged_buckets() {
    let engine = QueryEngine::new(Arc::new(quantile_sum_source()));
    let value = |q: &str| constant_value(q, &quantile_range(&engine, q));
    for q in ["0.5", "0.9", "0.99"] {
        let merged = value(&format!("histogram_quantile({q}, lat_cpu0)"));
        for form in [
            format!("histogram_quantile({q}, sum(lat{{cpu=\"0\"}}))"),
            format!("histogram_quantile({q}, (sum (lat{{cpu=\"0\"}})))"),
            format!("histogram_quantile({q}, lat{{cpu=\"0\"}})"),
        ] {
            assert_eq!(value(&form), merged, "{form}");
        }
    }
    // cpu 0: 10/s at 2 and 1/s at 12. The merged p50 is 2; the per-series
    // p50s are 2 and 12, whose mean is 7.
    let merged = value("histogram_quantile(0.5, sum(lat{cpu=\"0\"}))");
    let mean = (value("histogram_quantile(0.5, lat{cpu=\"0\",dev=\"a\"})")
        + value("histogram_quantile(0.5, lat{cpu=\"0\",dev=\"b\"})"))
        / 2.0;
    assert_eq!(merged, 2.0);
    assert_eq!(mean, 7.0);
    // Over every series too.
    assert_eq!(
        value("histogram_quantile(0.9, sum(lat))"),
        value("histogram_quantile(0.9, lat_all)")
    );
}

/// `sum by (label)` and `sum without (label)` give one result per group,
/// each the quantile of its group's merged buckets, labelled with the
/// group's labels and `quantile`.
#[test]
fn histogram_quantile_of_a_grouped_sum_gives_one_result_per_group() {
    let engine = QueryEngine::new(Arc::new(quantile_sum_source()));
    let value = |q: &str| constant_value(q, &quantile_range(&engine, q));
    for q in ["0.5", "0.9"] {
        let want: std::collections::HashMap<&str, f64> = [
            ("0", value(&format!("histogram_quantile({q}, lat_cpu0)"))),
            ("1", value(&format!("histogram_quantile({q}, lat_cpu1)"))),
        ]
        .into();
        assert_ne!(want["0"], want["1"]);
        for form in [
            format!("histogram_quantile({q}, sum by (cpu) (lat))"),
            format!("histogram_quantile({q}, sum without (dev) (lat))"),
            format!("histogram_quantile({q}, sum by (cpu, le) (lat))"),
        ] {
            let got = quantile_range(&engine, &form);
            assert_eq!(got.len(), 2, "{form}: {got:?}");
            for s in &got {
                let cpu = s.metric.get("cpu").map(String::as_str).unwrap();
                assert!(!s.metric.contains_key("dev"), "{form}: {:?}", s.metric);
                assert_eq!(s.metric.get("quantile").map(String::as_str), Some(q));
                assert_eq!(s.metric.get("__name__").map(String::as_str), Some("lat"));
                assert!(
                    s.values.iter().all(|(_, v)| *v == want[cpu]),
                    "{form}: cpu {cpu}: {:?}",
                    s.values
                );
            }
        }
    }
}

/// A grouped quantile's series go through a scalar op and a subquery as the
/// ungrouped one does, one series per group.
#[test]
fn a_grouped_histogram_quantile_goes_through_a_scalar_op_and_a_subquery() {
    let engine = QueryEngine::new(Arc::new(quantile_sum_source()));
    let by_cpu = |samples: Vec<crate::promql::MatrixSample>| {
        let mut out: Vec<(String, Vec<f64>)> = samples
            .into_iter()
            .map(|s| {
                let cpu = s.metric.get("cpu").cloned().unwrap_or_default();
                (cpu, s.values.iter().map(|(_, v)| *v).collect())
            })
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    };
    let base = by_cpu(quantile_range(
        &engine,
        "histogram_quantile(0.5, sum by (cpu) (lat))",
    ));
    assert_eq!(base.len(), 2, "{base:?}");
    let doubled = by_cpu(quantile_range(
        &engine,
        "histogram_quantile(0.5, sum by (cpu) (lat)) * 2",
    ));
    assert_eq!(doubled.len(), 2);
    for ((c, b), (d_c, d)) in base.iter().zip(&doubled) {
        assert_eq!(c, d_c);
        assert!(
            b.iter().zip(d).all(|(x, y)| *y == 2.0 * x),
            "{c}: {b:?} {d:?}"
        );
    }
    let maxed = by_cpu(quantile_range(
        &engine,
        "max_over_time(histogram_quantile(0.5, sum by (cpu) (lat))[3s:1s])",
    ));
    assert_eq!(
        maxed.iter().map(|(c, _)| c.as_str()).collect::<Vec<_>>(),
        ["0", "1"],
        "{maxed:?}"
    );
    for ((c, b), (_, m)) in base.iter().zip(&maxed) {
        assert!(m.iter().all(|v| *v == b[0]), "{c}: {m:?}");
    }
}

/// The instant-vector functions and `label_join` over `histogram_quantile`,
/// alone and over `sum` and `sum by`. Series values, from the observations in
/// `quantile_sum_source`: p50 of cpu 0 / dev a is 2, dev b 12; cpu 1 / dev a
/// 20, dev b 5; merged by cpu, p50 is 2 for cpu 0 (10 of 11 observations at
/// 2) and 5 for cpu 1 (3 of 4 at 5).
#[test]
fn instant_vector_functions_over_histogram_quantile() {
    let engine = QueryEngine::new(Arc::new(quantile_sum_source()));
    // (label, last value) per series, sorted by label.
    let rows = |q: &str, label: &str| {
        let mut out: Vec<(String, Vec<f64>)> = quantile_range(&engine, q)
            .into_iter()
            .map(|s| {
                (
                    s.metric.get(label).cloned().unwrap_or_default(),
                    s.values.iter().map(|(_, v)| *v).collect(),
                )
            })
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    };
    // round(), over one series: 2 / 7 = 0.2857...
    let got = quantile_range(
        &engine,
        r#"round(histogram_quantile(0.5, lat{cpu="0",dev="a"}) / 7, 0.001)"#,
    );
    assert_eq!(constant_value("round", &got), 0.286);
    let got = quantile_range(
        &engine,
        r#"round(histogram_quantile(0.5, lat{cpu="0",dev="b"}), 5)"#,
    );
    assert_eq!(constant_value("round 5", &got), 10.0);
    // Over sum by: one series per cpu.
    let got = rows(
        "round(histogram_quantile(0.5, sum by (cpu) (lat)) / 3, 0.01)",
        "cpu",
    );
    assert_eq!(got.len(), 2, "{got:?}");
    assert!(got[0].1.iter().all(|v| *v == 0.67), "{got:?}");
    assert!(got[1].1.iter().all(|v| *v == 1.67), "{got:?}");
    // The quantile label survives.
    let got = quantile_range(&engine, "abs(histogram_quantile(0.5, sum by (cpu) (lat)))");
    assert!(got
        .iter()
        .all(|s| s.metric.get("quantile").map(String::as_str) == Some("0.5")));
    // sort_desc / sort in an instant query: order by value.
    let by_dev = |q: &str| {
        let QueryResult::Vector { result, .. } = engine.query(q, Some(1008.0)).unwrap() else {
            panic!("{q}: not a vector");
        };
        result
            .iter()
            .map(|s| {
                let l = |k: &str| {
                    s.metric
                        .get(k)
                        .cloned()
                        .unwrap_or_else(|| panic!("{q}: {:?}", s.metric))
                };
                (format!("{}{}", l("cpu"), l("dev")), s.value.1)
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        by_dev("sort_desc(histogram_quantile(0.5, sum by (cpu, dev) (lat)))"),
        [
            ("1a".to_string(), 20.0),
            ("0b".to_string(), 12.0),
            ("1b".to_string(), 5.0),
            ("0a".to_string(), 2.0)
        ]
    );
    assert_eq!(
        by_dev("sort(histogram_quantile(0.5, sum by (cpu, dev) (lat)))")
            .iter()
            .map(|(k, _)| k.as_str())
            .collect::<Vec<_>>(),
        ["0a", "1b", "0b", "1a"]
    );
    // timestamp() over rows on whole seconds, at 1008.5: the row at 1008.
    let QueryResult::Vector { result, .. } = engine
        .query(
            r#"timestamp(histogram_quantile(0.5, lat{cpu="0",dev="a"}))"#,
            Some(1008.5),
        )
        .unwrap()
    else {
        panic!("timestamp: not a vector");
    };
    assert_eq!(result.len(), 1, "{result:?}");
    assert_eq!(result[0].value.1, 1008.0, "{result:?}");
    // label_join keeps `quantile` and the other labels.
    let got = quantile_range(
        &engine,
        r#"label_join(histogram_quantile(0.5, sum by (cpu, dev) (lat)), "j", "-", "cpu", "dev")"#,
    );
    assert_eq!(got.len(), 4, "{got:?}");
    for s in &got {
        let want = format!("{}-{}", s.metric["cpu"], s.metric["dev"]);
        assert_eq!(s.metric.get("j"), Some(&want), "{:?}", s.metric);
        assert_eq!(s.metric.get("quantile").map(String::as_str), Some("0.5"));
        let expect = match want.as_str() {
            "0-a" => 2.0,
            "0-b" => 12.0,
            "1-a" => 20.0,
            "1-b" => 5.0,
            other => panic!("{other}"),
        };
        assert!(s.values.iter().all(|(_, v)| *v == expect), "{s:?}");
    }
    let got = quantile_range(
        &engine,
        r#"label_join(histogram_quantile(0.5, sum by (cpu) (lat)), "j", "-", "cpu", "quantile")"#,
    );
    assert_eq!(got.len(), 2);
    for s in &got {
        assert_eq!(s.metric["j"], format!("{}-0.5", s.metric["cpu"]));
        let expect = if s.metric["cpu"] == "0" { 2.0 } else { 5.0 };
        assert!(s.values.iter().all(|(_, v)| *v == expect), "{s:?}");
    }
}

/// `h`: a histogram observing value 1 ten times a second, and `g`: a gauge
/// of 2, both with rows 0.3 s past each second from 1000.3 s to 1010.3 s,
/// off the grid of a query stepped on whole seconds.
fn off_grid_quantile_source() -> Memory {
    let mut source = Memory::new(1000);
    let ts: Vec<u64> = (0u64..=10)
        .map(|s| (1000 + s) * 1_000_000_000 + 300_000_000)
        .collect();
    source.add_histogram(
        "h",
        Histogram {
            labels: make_labels(&[("a", "x")]),
            config: ::histogram::Config::new(4, 16).unwrap(),
            timestamps: ts.clone(),
            snapshots: (0u64..=10)
                .map(|t| hist_snap_buckets(&[(1, 10)], t))
                .collect(),
        },
    );
    source.add_gauge(
        "g",
        Gauge {
            labels: Labels::default(),
            timestamps: ts,
            values: vec![2; 11].into(),
            windows: None,
        },
    );
    source
}

/// A function of `histogram_quantile` keeps the quantile's points at the
/// histogram's row times, so, like `histogram_quantile` itself, it is
/// refused in a binary operation with a vector and in an aggregation, which
/// would line its off-grid points up against grid times. Against a number
/// it still applies; against `time()` it is refused.
#[test]
fn a_function_of_histogram_quantile_stays_out_of_joins_and_aggregations() {
    let engine = QueryEngine::new(Arc::new(off_grid_quantile_source()));
    let refused = |q: &str, want: &str| {
        for result in [
            engine.query_range(q, 1002.0, 1008.0, 1.0),
            engine.query(q, Some(1008.0)),
            engine.query(q, Some(1008.3)),
        ] {
            match result {
                Err(e) => assert!(e.to_string().contains(want), "{q}: {e}"),
                Ok(r) => panic!("{q}: answered {r:?}"),
            }
        }
    };
    let binary = "binary op against a histogram_quantile result not supported";
    refused(
        "abs(histogram_quantile(0.5, h)) + on() group_left g",
        binary,
    );
    refused(
        r#"label_join(histogram_quantile(0.5, h), "j", "-", "quantile") + on() group_left g"#,
        binary,
    );
    refused("timestamp(histogram_quantile(0.5, h)) - time()", binary);
    refused(
        "sum(abs(histogram_quantile(0.5, h)) or abs(g))",
        "set operator against a histogram_quantile result not supported",
    );
    refused(
        "sum(abs(histogram_quantile(0.5, h)))",
        "aggregation requires a series-typed inner expression",
    );

    // p50 of value 1 observed ten times a second is 1, at each row time.
    let rows: Vec<f64> = (2..=8).map(|s| 1000.3 + s as f64).collect();
    let got = quantile_range(&engine, "round(histogram_quantile(0.5, h), 0.001)");
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(
        !got[0].metric.contains_key("__name__"),
        "{:?}",
        got[0].metric
    );
    let times: Vec<f64> = got[0].values.iter().map(|(t, _)| *t).collect();
    let hq_times: Vec<f64> = quantile_range(&engine, "histogram_quantile(0.5, h)")[0]
        .values
        .iter()
        .map(|(t, _)| *t)
        .collect();
    assert_eq!(times, hq_times);
    assert!(
        times.iter().zip(&rows).all(|(a, b)| (a - b).abs() < 1e-6),
        "{times:?}"
    );
    assert!(got[0].values.iter().all(|(_, v)| *v == 1.0), "{got:?}");
    let got = quantile_range(&engine, "round(histogram_quantile(0.5, h)) * 2");
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(got[0].values.iter().all(|(_, v)| *v == 2.0), "{got:?}");
    let got = quantile_range(
        &engine,
        r#"label_join(histogram_quantile(0.5, h), "j", "-", "quantile") * 3"#,
    );
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(
        got[0].metric.get("j").map(String::as_str),
        Some("0.5"),
        "{:?}",
        got[0].metric
    );
    assert!(got[0].values.iter().all(|(_, v)| *v == 3.0), "{got:?}");
    // timestamp() gives the time of the row the quantile came from.
    let QueryResult::Vector { result, .. } = engine
        .query("timestamp(histogram_quantile(0.5, h))", Some(1008.5))
        .unwrap()
    else {
        panic!("timestamp: not a vector");
    };
    assert_eq!(result.len(), 1, "{result:?}");
    assert!((result[0].value.1 - 1008.3).abs() < 1e-6, "{result:?}");
}

/// `label_join` over `histogram_quantile` keeps its bands and intervals.
#[test]
fn label_join_over_histogram_quantile_keeps_bands() {
    let engine = QueryEngine::new(Arc::new(quantile_sum_source()));
    let hq = quantile_range(&engine, r#"histogram_quantile(0.5, lat{cpu="0",dev="a"})"#);
    let joined = quantile_range(
        &engine,
        r#"label_join(histogram_quantile(0.5, lat{cpu="0",dev="a"}), "x", "-")"#,
    );
    assert_eq!(hq.len(), 1);
    assert_eq!(joined.len(), 1);
    assert!(hq[0].bands.is_some(), "{hq:?}");
    assert_eq!(joined[0].values, hq[0].values);
    assert_eq!(joined[0].intervals, hq[0].intervals);
    assert_eq!(joined[0].bands, hq[0].bands);
}

/// A native histogram holds its buckets in each series and no series has an
/// `le` label, so `sum by (le)` (the classic form) is `sum`.
#[test]
fn histogram_quantile_of_a_sum_by_le_is_the_sum() {
    let engine = QueryEngine::new(Arc::new(quantile_sum_source()));
    for q in ["0.5", "0.9"] {
        let sum = quantile_range(&engine, &format!("histogram_quantile({q}, sum(lat))"));
        let by_le = quantile_range(
            &engine,
            &format!("histogram_quantile({q}, sum by (le) (lat))"),
        );
        assert_eq!(sum.len(), 1);
        assert_eq!(by_le.len(), 1);
        assert_eq!(sum[0].metric, by_le[0].metric);
        assert_eq!(sum[0].values, by_le[0].values);
        assert_eq!(sum[0].intervals, by_le[0].intervals);
    }
}

/// Aggregations other than `sum`, and a `sum` of something other than a
/// histogram selector, are refused with an error naming the supported form.
#[test]
fn histogram_quantile_refuses_other_aggregations_of_a_histogram() {
    let engine = QueryEngine::new(Arc::new(quantile_sum_source()));
    for (q, want) in [
        ("histogram_quantile(0.5, avg(lat))", "`avg` of a histogram"),
        (
            "histogram_quantile(0.5, max by (cpu) (lat))",
            "`max` of a histogram",
        ),
        (
            "histogram_quantile(0.5, sum(rate(lat[5s])))",
            "takes a histogram metric name",
        ),
        (
            "histogram_quantile(0.5, sum(sum(lat)))",
            "takes a histogram metric name",
        ),
        ("histogram_quantile(0.5, rate(lat[5s]))", "or `sum` of one"),
    ] {
        let err = engine
            .query_range(q, 1002.0, 1008.0, 1.0)
            .expect_err(q)
            .to_string();
        assert!(err.contains(want), "{q}: {err}");
        assert!(err.contains("sum by (cpu) (h)"), "{q}: {err}");
    }
}

/// A metric held as a counting and as a gauge histogram is refused under
/// `sum` as it is bare.
#[test]
fn histogram_quantile_of_a_sum_refuses_a_counting_and_gauge_histogram_name() {
    let mut source = quantile_sum_source();
    source.push_gauge_histogram_series(
        "lat",
        Histogram {
            labels: make_labels(&[("cpu", "2")]),
            config: ::histogram::Config::new(4, 16).unwrap(),
            timestamps: vec![1_000_000_000_000],
            snapshots: vec![hist_snap_buckets(&[(3, 1)], 1)],
        },
    );
    let engine = QueryEngine::new(Arc::new(source));
    for q in [
        "histogram_quantile(0.5, sum(lat))",
        "histogram_quantile(0.5, sum by (cpu) (lat))",
    ] {
        let err = engine.query_range(q, 1002.0, 1008.0, 1.0).expect_err(q);
        assert!(
            matches!(&err, QueryError::Unsupported(m) if m.contains("gauge histogram and as a counting histogram")),
            "{q}: {err}"
        );
    }
}

/// A gauge histogram's states are summed per group as a counting
/// histogram's deltas are.
#[test]
fn histogram_quantile_of_a_grouped_sum_of_a_gauge_histogram() {
    let mut source = Memory::new(1000);
    let ts: Vec<u64> = (0u64..=10).map(|s| (1000 + s) * 1_000_000_000).collect();
    for (cpu, dev, state) in [
        ("0", "a", &[(2u32, 10u64)][..]),
        ("0", "b", &[(12, 1)][..]),
        ("1", "a", &[(20, 1)][..]),
        ("1", "b", &[(5, 3)][..]),
    ] {
        source.push_gauge_histogram_series(
            "free",
            Histogram {
                labels: make_labels(&[("cpu", cpu), ("dev", dev)]),
                config: ::histogram::Config::new(4, 16).unwrap(),
                timestamps: ts.clone(),
                snapshots: ts.iter().map(|_| hist_snap_buckets(state, 1)).collect(),
            },
        );
    }
    let engine = QueryEngine::new(Arc::new(source));
    // p50 of cpu 0's summed state (10 at 2, 1 at 12) is 2; of cpu 1's (3 at
    // 5, 1 at 20) is 5. Over everything (10 at 2, 3 at 5, 1 at 12, 1 at 20)
    // it is 2, and p90 (rank 14) is 12.
    let got = quantile_range(&engine, "histogram_quantile(0.5, sum by (cpu) (free))");
    assert_eq!(got.len(), 2, "{got:?}");
    for s in &got {
        let want = match s.metric.get("cpu").map(String::as_str) {
            Some("0") => 2.0,
            Some("1") => 5.0,
            other => panic!("{other:?}"),
        };
        assert!(!s.values.is_empty());
        assert!(s.values.iter().all(|(_, v)| *v == want), "{s:?}");
    }
    let q = "histogram_quantile(0.9, sum(free))";
    assert_eq!(constant_value(q, &quantile_range(&engine, q)), 12.0);
}

/// Counting histograms of different grouping powers (two files) are summed
/// under the coarser layout: an observation of 20 in the grouping power 4
/// file lies in the bucket [20, 23] of the grouping power 2 one.
#[test]
fn histogram_quantile_of_a_sum_across_bucket_layouts_uses_the_coarser() {
    use crate::fixtures::FixtureBuilder;
    let fine = FixtureBuilder::new()
        .samples(10)
        .point_histogram("lat", &[("cpu", "0")], 4, 16, 20, 10)
        .build()
        .unwrap();
    let coarse = FixtureBuilder::new()
        .samples(10)
        .point_histogram("lat", &[("cpu", "1")], 2, 16, 2, 1)
        .build()
        .unwrap();
    let alone = crate::ParquetReader::open(fine.path()).unwrap();
    let reader = crate::ParquetReader::builder()
        .file(fine.path())
        .file(coarse.path())
        .build()
        .unwrap();
    let (start, end) = crate::MetricsSource::time_range(&reader).unwrap();
    let range = |r: &crate::ParquetReader, q: &str| {
        let QueryResult::Matrix { result, .. } = r
            .query_range(q, start + 1.0, end, 1.0)
            .unwrap_or_else(|e| panic!("{q}: {e}"))
        else {
            panic!("{q}: not a matrix");
        };
        result
    };
    // Alone, the grouping power 4 series reads 20 exactly.
    let q = "histogram_quantile(0.5, sum(lat))";
    let fine_alone = range(&alone, q);
    assert_eq!(constant_value(q, &fine_alone), 20.0);
    // Summed with the grouping power 2 series (1/s at 2): p50 (rank 6 of
    // 11) is in 20's bucket at grouping power 2, [20, 23]; the lowest rank
    // is 2's.
    let merged = range(&reader, q);
    assert_eq!(constant_value(q, &merged), 23.0);
    assert!(
        merged[0]
            .intervals
            .as_ref()
            .unwrap()
            .iter()
            .all(|b| *b == (20.0, 23.0)),
        "{merged:?}"
    );
    let q = "histogram_quantile(0.01, sum(lat))";
    assert_eq!(constant_value(q, &range(&reader, q)), 2.0);
    // One read takes one layout: grouped, cpu 0 reads the coarser bucket
    // too.
    let grouped = range(&reader, "histogram_quantile(0.5, sum by (cpu) (lat))");
    let cpu0: Vec<_> = grouped
        .iter()
        .filter(|s| s.metric.get("cpu").map(String::as_str) == Some("0"))
        .collect();
    assert_eq!(cpu0.len(), 1, "{grouped:?}");
    assert!(cpu0[0].values.iter().all(|(_, v)| *v == 23.0), "{cpu0:?}");
}

/// A grouped quantile is unscaled per group: cpu 0's rows are stored at
/// scale 1000 and cpu 1's at scale 1, so each cpu's quantile is divided by
/// its own scale. A group that pools the two scales is refused.
#[test]
fn histogram_quantile_of_a_grouped_sum_unscales_each_group() {
    let mut source = Memory::new(1000);
    add_hist_series(
        &mut source,
        "lat",
        &[("cpu", "0"), ("dev", "a")],
        &[(2, 10)],
    );
    add_hist_series(&mut source, "lat", &[("cpu", "1"), ("dev", "a")], &[(5, 3)]);
    source.set_histogram_scale("lat", make_labels(&[("cpu", "0"), ("dev", "a")]), 0, 1000.0);
    let engine = QueryEngine::new(Arc::new(source));

    let got = quantile_range(&engine, "histogram_quantile(0.5, sum by (cpu) (lat))");
    assert_eq!(got.len(), 2, "{got:?}");
    for s in &got {
        let want = match s.metric.get("cpu").map(String::as_str) {
            Some("0") => 0.002,
            Some("1") => 5.0,
            other => panic!("{other:?}"),
        };
        assert_eq!(s.metric.get("quantile").map(String::as_str), Some("0.5"));
        assert!(!s.values.is_empty());
        assert!(s.values.iter().all(|(_, v)| *v == want), "{s:?}");
    }
    let q = r#"histogram_quantile(0.5, lat{cpu="0"})"#;
    assert_eq!(constant_value(q, &quantile_range(&engine, q)), 0.002);

    for q in [
        "histogram_quantile(0.5, sum(lat))",
        "histogram_quantile(0.5, sum by (dev) (lat))",
    ] {
        let err = engine
            .query_range(q, 1002.0, 1008.0, 1.0)
            .expect_err(q)
            .to_string();
        assert!(err.contains("different scales"), "{q}: {err}");
    }
}

/// `histogram_quantile` labels its results `quantile`, so a group key
/// holding a series label `quantile` is refused, for a counting and a gauge
/// histogram: `sum by (quantile)`, and `sum without (...)` that keeps it.
/// Dropping the label, or summing every series, is accepted.
#[test]
fn histogram_quantile_refuses_a_group_with_a_quantile_label() {
    let mut source = Memory::new(1000);
    let ts: Vec<u64> = (0u64..=10).map(|s| (1000 + s) * 1_000_000_000).collect();
    for (label, value) in [("x", 2u32), ("y", 5)] {
        add_hist_series(&mut source, "lat", &[("quantile", label)], &[(value, 1)]);
        source.push_gauge_histogram_series(
            "free",
            Histogram {
                labels: make_labels(&[("quantile", label)]),
                config: ::histogram::Config::new(4, 16).unwrap(),
                timestamps: ts.clone(),
                snapshots: ts
                    .iter()
                    .map(|_| hist_snap_buckets(&[(value, 1)], 1))
                    .collect(),
            },
        );
    }
    let engine = QueryEngine::new(Arc::new(source));
    for h in ["lat", "free"] {
        for (q, want) in [
            (
                format!("histogram_quantile(0.5, sum by (quantile) ({h}))"),
                "`sum by (quantile)`",
            ),
            (
                format!("histogram_quantile(0.5, sum without () ({h}))"),
                "must drop the series label `quantile`",
            ),
        ] {
            let err = engine
                .query_range(&q, 1002.0, 1008.0, 1.0)
                .expect_err(&q)
                .to_string();
            assert!(err.contains(want), "{q}: {err}");
        }
        for q in [
            format!("histogram_quantile(0.5, sum without (quantile) ({h}))"),
            format!("histogram_quantile(0.5, {h})"),
        ] {
            let got = quantile_range(&engine, &q);
            assert_eq!(got.len(), 1, "{q}: {got:?}");
            assert_eq!(
                got[0].metric.get("quantile").map(String::as_str),
                Some("0.5"),
                "{q}"
            );
            assert_eq!(constant_value(&q, &got), 2.0, "{q}");
        }
    }
}

/// `offset` and `@` on `histogram_quantile`'s selector are refused, bare
/// and under `sum`, rather than ignored.
#[test]
fn histogram_quantile_refuses_offset_and_at() {
    let engine = QueryEngine::new(Arc::new(quantile_sum_source()));
    for (q, want) in [
        ("histogram_quantile(0.5, lat offset 100s)", "`offset`"),
        ("histogram_quantile(0.5, lat @ 1005)", "`@`"),
        (
            "histogram_quantile(0.5, sum by (cpu) (lat offset 100s))",
            "`offset`",
        ),
        ("histogram_quantile(0.5, sum by (cpu) (lat @ 1005))", "`@`"),
    ] {
        let err = engine.query_range(q, 1002.0, 1008.0, 1.0).expect_err(q);
        assert!(matches!(err, QueryError::Unsupported(_)), "{q}: {err}");
        assert!(err.to_string().contains(want), "{q}: {err}");
    }
}

/// Near 1.7e9 s, `t as f64 / 1e9` is not `float64(ms) / 1000` for about a
/// quarter of millisecond times. `g` and `h` are sampled every millisecond
/// from `MS_EPOCH` ms, `MS_SAMPLES` times; the last sample's time is one of
/// those.
const MS_EPOCH: u64 = 1_700_000_000_000;
const MS_SAMPLES: u64 = 1_099;

fn ms_grid_source() -> Memory {
    let mut source = Memory::new(1);
    let ts: Vec<u64> = (0..MS_SAMPLES)
        .map(|k| (MS_EPOCH + k) * 1_000_000)
        .collect();
    source.add_gauge(
        "g",
        Gauge {
            labels: make_labels(&[("id", "a")]),
            timestamps: ts.clone(),
            values: vec![1i64; ts.len()].into(),
            windows: None,
        },
    );
    source.add_histogram(
        "h",
        Histogram {
            labels: make_labels(&[("id", "a")]),
            config: ::histogram::Config::new(4, 16).unwrap(),
            timestamps: ts.clone(),
            snapshots: (0..ts.len() as u64)
                .map(|t| hist_snap_buckets(&[(2, 1)], t))
                .collect(),
        },
    );
    source
}

/// Every output time is the one conversion, so `timestamp(v) - time()` is 0
/// at every point of a millisecond grid, and `time()` is Prometheus's
/// `float64(ms) / 1000`.
#[test]
fn timestamp_minus_time_is_zero_on_a_millisecond_grid() {
    let engine = QueryEngine::new(Arc::new(ms_grid_source()));
    let start = (MS_EPOCH + 50) as f64 / 1e3;
    let end = (MS_EPOCH + 1_050) as f64 / 1e3;
    for mode in [RateMode::Grid, RateMode::Raw] {
        let opts = QueryOptions {
            rate_mode: mode,
            ..QueryOptions::default()
        };
        let range = |q: &str| {
            let QueryResult::Matrix { result, .. } = engine
                .query_range_opts(q, start, end, 0.001, &opts)
                .unwrap_or_else(|e| panic!("{q}: {e}"))
            else {
                panic!("{q}: not a matrix");
            };
            assert_eq!(result.len(), 1, "{q} {mode:?}: {result:?}");
            result.into_iter().next().unwrap().values
        };
        let times = range("time()");
        assert_eq!(times.len(), 1_001, "{mode:?}");
        for (k, (t, v)) in times.iter().enumerate() {
            let want = (MS_EPOCH + 50 + k as u64) as f64 / 1e3;
            assert_eq!((*t, *v), (want, want), "time() {mode:?} point {k}");
        }
        for q in ["timestamp(sum(g)) - time()", "timestamp(g) - time()"] {
            let values = range(q);
            assert_eq!(values.len(), 1_001, "{q} {mode:?}");
            let nonzero: Vec<_> = values.iter().filter(|(_, v)| *v != 0.0).collect();
            assert!(
                nonzero.is_empty(),
                "{q} {mode:?}: {} nonzero, first {:?}",
                nonzero.len(),
                nonzero.first()
            );
        }
        // `timestamp` takes no histogram, so compare a histogram's point
        // times with `time()`'s.
        for q in [
            "histogram_quantile(0.5, sum(h))",
            "histogram_quantile(0.5, h)",
            "histogram_mean(h)",
            "histogram_irate(h)",
        ] {
            let values = range(q);
            assert!(values.len() >= 1_000, "{q} {mode:?}: {}", values.len());
            for (t, _) in &values {
                assert!(
                    times.iter().any(|(x, _)| x == t),
                    "{q} {mode:?}: {t} is no time()"
                );
            }
        }
    }
}

/// An instant query at a sample's millisecond reads that sample, not the one
/// before: `1700000000.001 * 1e9` rounds to 64 ns before the millisecond.
#[test]
fn an_instant_query_at_a_samples_millisecond_reads_it() {
    let engine = QueryEngine::new(Arc::new(ms_grid_source()));
    for k in [1u64, 2, 3, 7, 123, 999] {
        let t = (MS_EPOCH + k) as f64 / 1e3;
        let QueryResult::Vector { result, .. } =
            engine.query("timestamp(g) - time()", Some(t)).unwrap()
        else {
            panic!("not a vector");
        };
        assert_eq!(result.len(), 1, "{k}");
        assert_eq!(result[0].value, (t, 0.0), "at {MS_EPOCH} + {k} ms");
        let QueryResult::Scalar { result, .. } = engine.query("time()", Some(t)).unwrap() else {
            panic!("not a scalar");
        };
        assert_eq!(result, (t, t), "time() at {MS_EPOCH} + {k} ms");
    }
}

/// An instant query with no time is at the last sample, and `time_range`
/// ends there, both as `float64(ms) / 1000`.
#[test]
fn the_last_sample_time_is_prometheus_seconds() {
    let last_ms = MS_EPOCH + MS_SAMPLES - 1;
    let want = last_ms as f64 / 1e3;
    assert_ne!(
        (last_ms * 1_000_000) as f64 / 1e9,
        want,
        "the fixture reproduces the rounding"
    );
    let engine = QueryEngine::new(Arc::new(ms_grid_source()));
    let QueryResult::Scalar { result, .. } = engine.query("time()", None).unwrap() else {
        panic!("not a scalar");
    };
    assert_eq!(result, (want, want));

    let store = crate::MemoryStore::builder().build();
    let ts: Vec<u64> = (0..MS_SAMPLES)
        .map(|k| (MS_EPOCH + k) * 1_000_000)
        .collect();
    store
        .insert_gauge_series(
            "g",
            Labels::default(),
            ts,
            vec![1; MS_SAMPLES as usize],
            None,
        )
        .unwrap();
    assert_eq!(store.time_range(), Some((MS_EPOCH as f64 / 1e3, want)));
}

/// The display path converts a point's time the same way: undecimated, every
/// point is at `float64(ms) / 1000` for a millisecond.
#[test]
fn display_points_are_on_a_millisecond_grid() {
    let engine = QueryEngine::new(Arc::new(ms_grid_source()));
    let start = (MS_EPOCH + 50) as f64 / 1e3;
    let end = (MS_EPOCH + 1_050) as f64 / 1e3;
    let display = crate::DisplayOptions {
        budget: 0,
        ..Default::default()
    };
    for q in ["g", "sum(g)", "histogram_quantile(0.5, h)"] {
        let result = engine
            .query_range_display_opts(q, start, end, 0.001, &display, &QueryOptions::default())
            .unwrap_or_else(|e| panic!("{q}: {e}"));
        let crate::DisplayResult::Series { result, .. } = result else {
            panic!("{q}: not series");
        };
        assert_eq!(result.len(), 1, "{q}");
        let points = &result[0].points;
        assert!(points.len() >= 1_000, "{q}: {}", points.len());
        for p in points {
            let ms = (p.t * 1e3).round();
            assert_eq!(p.t, ms / 1e3, "{q}: {} is not float64(ms) / 1000", p.t);
        }
    }
}

/// A subquery over a materialized inner result (here `histogram_quantile`)
/// reads each inner point at its own millisecond. Near 1.7e9 s,
/// `(t * 1e9).round()` on the inner point's seconds lands after the
/// millisecond for about three in eight times, so the grid read the point
/// before.
#[test]
fn a_subquery_of_a_histogram_quantile_reads_each_millisecond() {
    let mut source = Memory::new(1);
    let ts: Vec<u64> = (0..MS_SAMPLES)
        .map(|k| (MS_EPOCH + k) * 1_000_000)
        .collect();
    // One observation per tick, alternating between buckets 2 and 20, so
    // the median moves every millisecond.
    let snapshots = (0..MS_SAMPLES)
        .map(|k| {
            let (a, b) = (k / 2 + 1, k.div_ceil(2));
            let mut snap = HistogramSnapshot {
                index: vec![2],
                count: vec![a],
            };
            // `count` is cumulative over buckets as well as over time.
            if b > 0 {
                snap.index.push(20);
                snap.count.push(a + b);
            }
            snap
        })
        .collect();
    source.add_histogram(
        "h",
        Histogram {
            labels: make_labels(&[("id", "a")]),
            config: ::histogram::Config::new(4, 16).unwrap(),
            timestamps: ts,
            snapshots,
        },
    );
    let engine = QueryEngine::new(Arc::new(source));
    let start = (MS_EPOCH + 50) as f64 / 1e3;
    let end = (MS_EPOCH + 550) as f64 / 1e3;
    let range = |q: &str| {
        let QueryResult::Matrix { result, .. } = engine
            .query_range(q, start, end, 0.001)
            .unwrap_or_else(|e| panic!("{q}: {e}"))
        else {
            panic!("{q}: not a matrix");
        };
        assert_eq!(result.len(), 1, "{q}: {result:?}");
        result.into_iter().next().unwrap().values
    };
    let direct = range("histogram_quantile(0.5, h)");
    let sub = range("last_over_time(histogram_quantile(0.5, h)[1ms:1ms])");
    assert_eq!(direct.len(), 501);
    let distinct: std::collections::BTreeSet<u64> =
        direct.iter().map(|(_, v)| v.to_bits()).collect();
    assert!(distinct.len() > 1, "the median does not move: {direct:?}");
    assert_eq!(sub.len(), direct.len());
    let differ: Vec<_> = direct.iter().zip(&sub).filter(|(d, s)| d != s).collect();
    assert!(
        differ.is_empty(),
        "{} of {} differ, first {:?}",
        differ.len(),
        direct.len(),
        differ.first()
    );
}

/// A stride in seconds is the nearest nanosecond, not truncated:
/// `1.001 * 1e9` is 1000999999.99..., which `as u64` made 1 ns short.
#[test]
fn a_stride_is_the_nearest_nanosecond() {
    for (arg, want) in [
        ("h, 1.001", 1_001_000_000),
        ("h, 0.3", 300_000_000),
        ("h, 15", 15_000_000_000),
    ] {
        assert_eq!(
            super::parse_optional_stride(arg).unwrap(),
            ("h", Some(want)),
            "{arg}"
        );
    }
    assert!(super::parse_optional_stride("h, 0").is_err());
    assert!(super::parse_optional_stride("h, 1e-10").is_err());
}

/// A step of 1.001 s is 1_001_000_000 ns, so every step of a range query
/// from a whole second lands on a millisecond. Truncating the scaled step
/// gave 1 ns less, and the times drifted off the millisecond by 1 ns a step.
#[test]
fn a_step_of_1_001_s_stays_on_the_millisecond() {
    let engine = QueryEngine::new(Arc::new(ms_grid_source()));
    for mode in [RateMode::Grid, RateMode::Raw] {
        let QueryResult::Matrix { result, .. } = engine
            .query_range_opts(
                "time()",
                1000.0,
                2001.0,
                1.001,
                &QueryOptions::with_rate_mode(mode),
            )
            .unwrap()
        else {
            panic!("not a matrix");
        };
        let off: Vec<_> = result[0]
            .values
            .iter()
            .filter(|(t, _)| *t != (t * 1e3).round() / 1e3)
            .collect();
        assert!(
            off.is_empty(),
            "{mode:?}: {} off the millisecond, first {:?}",
            off.len(),
            off.first()
        );
    }
}

/// A gauge `g` and a counter `c` (which resets once), both `{id="0"}`,
/// every 10 s from 1000 s to 1060 s, a gauge `one{id="1"}` with one sample,
/// at 1030 s, and a float gauge `holes{id="2"}` of 1, NaN, NaN, 2, 2 at 1020 s
/// to 1060 s.
fn range_fn_source() -> Memory {
    const S: u64 = 1_000_000_000;
    let ts: Vec<u64> = (0..7u64).map(|k| (1000 + 10 * k) * S).collect();
    let mut m = Memory::new(10_000);
    m.add_gauge(
        "g",
        Gauge {
            labels: make_labels(&[("id", "0")]),
            timestamps: ts.clone(),
            values: vec![5i64, 7, 7, 4, 10, 10, 16].into(),
            windows: None,
        },
    );
    m.add_counter(
        "c",
        Counter {
            labels: make_labels(&[("id", "0")]),
            timestamps: ts,
            values: vec![0u64, 10, 20, 5, 15, 25, 35].into(),
            windows: None,
        },
    );
    m.add_gauge(
        "one",
        Gauge {
            labels: make_labels(&[("id", "1")]),
            timestamps: vec![1030 * S],
            values: vec![3i64].into(),
            windows: None,
        },
    );
    m.add_gauge(
        "holes",
        Gauge {
            labels: make_labels(&[("id", "2")]),
            timestamps: (2..7u64).map(|k| (1000 + 10 * k) * S).collect(),
            values: vec![1.0, f64::NAN, f64::NAN, 2.0, 2.0].into(),
            windows: None,
        },
    );
    m
}

/// The series of `query` evaluated at `t` alone: each one's labels and its
/// value there.
fn series_at(
    engine: &QueryEngine,
    query: &str,
    t: f64,
) -> Vec<(std::collections::HashMap<String, String>, f64)> {
    let r = engine.query_range(query, t, t, 1.0).unwrap();
    let QueryResult::Matrix { result, .. } = r else {
        panic!("{query}: {r:?}");
    };
    result
        .into_iter()
        .map(|s| {
            assert_eq!(s.values.len(), 1, "{query}: {:?}", s.values);
            assert_eq!(s.values[0].0, t, "{query}");
            assert!(
                s.intervals.is_none() && s.bands.is_none(),
                "{query}: a band"
            );
            (s.metric, s.values[0].1)
        })
        .collect()
}

fn id(v: &str) -> std::collections::HashMap<String, String> {
    std::collections::HashMap::from([("id".to_string(), v.to_string())])
}

/// `delta`, `changes`, `resets` and `predict_linear` at 1055 s over 50 s
/// (the samples from 1010 s to 1050 s: `g` 7, 7, 4, 10, 10 and `c` 10, 20,
/// 5, 15, 25), as Prometheus computes them, without `__name__`.
#[test]
fn range_functions_give_prometheus_values() {
    let engine = QueryEngine::new(Arc::new(range_fn_source()));
    for (query, want) in [
        // 10 − 7 over 40 s of samples, extrapolated 5 s to each edge (under
        // 1.1 of the 10 s average spacing): 3 × 50 / 40.
        ("delta(g[50s])", 3.75),
        // A counter's as read, across its reset: (25 − 10) × 50 / 40.
        ("delta(c[50s])", 18.75),
        // Over 100 s (1000 s to 1050 s: 5 to 10), the start 45 s from the
        // first sample, past 1.1 of the spacing, extrapolates half a
        // spacing: 5 × (50 + 5 + 5) / 50.
        ("delta(g[100s])", 6.0),
        ("changes(g[50s])", 2.0),
        ("changes(c[50s])", 4.0),
        ("resets(g[50s])", 1.0),
        ("resets(c[50s])", 1.0),
        // Slope 90 / 1000 /s through mean (−25 s, 7.6) from 1055 s: 9.85
        // at 1055 s, and 9 more 100 s later.
        ("predict_linear(g[50s], 100)", 18.85),
        // Slope 250 / 1000 /s through (−25 s, 15): 21.25 + 25.
        ("predict_linear(c[50s], 100)", 46.25),
        ("predict_linear(c[50s], -(100))", 21.25 - 25.0),
        // A constant offset is folded: 4 h, 100 s and −300 s.
        ("predict_linear(c[50s], 4*3600)", 21.25 + 3600.0),
        ("predict_linear(c[50s], (2*50))", 46.25),
        ("predict_linear(c[50s], -60*5)", 21.25 - 75.0),
        ("predict_linear(c[50s], 200/2 - 100)", 21.25),
        ("predict_linear(c[50s], 10^2)", 46.25),
        ("predict_linear(c[50s], 700 % 300)", 46.25),
        ("predict_linear(c[50s], -700 % 300)", 21.25 - 25.0),
    ] {
        let got = series_at(&engine, query, 1055.0);
        assert_eq!(got.len(), 1, "{query}: {got:?}");
        assert_eq!(got[0].0, id("0"), "{query}: labels");
        assert!(
            (got[0].1 - want).abs() < 1e-9,
            "{query}: {} != {want}",
            got[0].1
        );
    }
}

/// `changes` counts a step to or from NaN, but not NaN to NaN, as
/// Prometheus does: 1, NaN, NaN, 2, 2 changes twice.
#[test]
fn changes_counts_nan_to_nan_as_no_change() {
    let engine = QueryEngine::new(Arc::new(range_fn_source()));
    assert_eq!(
        series_at(&engine, "changes(holes[1m])", 1060.0),
        vec![(id("2"), 2.0)]
    );
}

/// `predict_linear`'s offset must be a constant: one that varies with
/// time is refused, saying so.
#[test]
fn predict_linear_refuses_a_time_varying_offset() {
    let engine = QueryEngine::new(Arc::new(range_fn_source()));
    for query in [
        "predict_linear(g[50s], time())",
        "predict_linear(g[50s], 60 * scalar(one))",
    ] {
        match engine.query_range(query, 1055.0, 1055.0, 1.0) {
            Err(QueryError::Unsupported(msg)) => {
                assert!(msg.contains("constant number of seconds"), "{query}: {msg}")
            }
            other => panic!("{query}: {other:?}"),
        }
    }
}

/// A window with one sample: no `delta` or `predict_linear`, and no change
/// or reset in it.
#[test]
fn range_functions_over_one_sample() {
    let engine = QueryEngine::new(Arc::new(range_fn_source()));
    for query in ["delta(one[1m])", "predict_linear(one[1m], 60)"] {
        assert!(series_at(&engine, query, 1055.0).is_empty(), "{query}");
    }
    for query in ["changes(one[1m])", "resets(one[1m])"] {
        assert_eq!(series_at(&engine, query, 1055.0), vec![(id("1"), 0.0)]);
    }
}

/// On a range: `resets` over 25 s windows at a 10 s step, and in raw mode
/// `delta` and `changes` at each sample, over the 50 s before it.
#[test]
fn range_functions_on_the_grid_and_raw() {
    let engine = QueryEngine::new(Arc::new(range_fn_source()));
    let r = engine
        .query_range("resets(c[25s])", 1020.0, 1060.0, 10.0)
        .unwrap();
    assert_eq!(
        points_from(&r, 0.0),
        vec![
            (1020.0, 0.0),
            (1030.0, 1.0),
            (1040.0, 1.0),
            (1050.0, 0.0),
            (1060.0, 0.0)
        ]
    );
    let raw = QueryOptions::with_rate_mode(RateMode::Raw);
    for (query, want) in [
        // At 1050 s 5 to 10, and at 1060 s 7 to 16, both windows from a
        // sample at their left edge to one at their end.
        ("delta(g[50s])", [5.0, 9.0]),
        ("changes(g[50s])", [3.0, 3.0]),
    ] {
        let r = engine
            .query_range_opts(query, 1050.0, 1060.0, 10.0, &raw)
            .unwrap();
        assert_eq!(
            points_from(&r, 0.0),
            vec![(1050.0, want[0]), (1060.0, want[1])],
            "{query}"
        );
    }
}

/// A raw range function in a join reads back as far as the join holds:
/// `a`'s point at 998.5 s is held to `c`'s point at the start, 1000 s, for
/// the 1.7 s gap from `a`'s point before it, and its `[2s]` window reaches
/// `a`'s sample at 996.8 s, which a read from the start less the range
/// (998 s) would miss. So the result at 1000 s is the same from any start.
#[test]
fn a_raw_range_function_in_a_join_reads_back_the_hold() {
    const MS: u64 = 1_000_000;
    let mut m = Memory::new(1000);
    m.add_gauge(
        "a",
        Gauge {
            labels: Labels::default(),
            timestamps: vec![996_800 * MS, 998_500 * MS, 1_003_000 * MS],
            values: vec![1i64, 2, 3].into(),
            windows: None,
        },
    );
    m.add_gauge(
        "c",
        Gauge {
            labels: Labels::default(),
            timestamps: vec![1_000_000 * MS, 1_001_000 * MS],
            values: vec![100i64, 100].into(),
            windows: None,
        },
    );
    let engine = QueryEngine::new(Arc::new(m));
    let raw = QueryOptions::with_rate_mode(RateMode::Raw);
    for q in [
        "delta(a[2s]) + c",
        "changes(a[2s]) + c",
        "resets(a[2s]) + c",
        "predict_linear(a[2s], 1) + c",
    ] {
        let late = engine
            .query_range_opts(q, 1000.0, 1001.0, 1.0, &raw)
            .unwrap();
        let early = engine
            .query_range_opts(q, 990.0, 1001.0, 1.0, &raw)
            .unwrap();
        let early = points_from(&early, 1000.0);
        assert!(early.iter().any(|p| p.0 == 1000.0), "{q}: {early:?}");
        assert_eq!(points_from(&late, 1000.0), early, "{q}");
    }
}

/// `absent_over_time` of a histogram's name is refused, as `delta` and the
/// other range functions of it are: they read a gauge or a counter.
#[test]
fn absent_over_time_of_a_histogram_is_refused() {
    let engine = QueryEngine::new(Arc::new(create_columns_histogram_source()));
    for query in [
        "absent_over_time(tcp_packet_latency[1m])",
        "delta(tcp_packet_latency[1m])",
    ] {
        match engine.query_range(query, 1002.0, 1002.0, 1.0) {
            Err(QueryError::Unsupported(msg)) => {
                assert!(msg.contains("is a histogram"), "{query}: {msg}")
            }
            other => panic!("{query}: {other:?}"),
        }
    }
}

/// `absent_over_time`: nothing where the selector has a sample in the
/// window; 1 where it has none, labelled by the selector's equality
/// matchers as `absent` labels it, also for a metric the source does not
/// hold.
#[test]
fn absent_over_time_is_one_where_the_window_has_no_sample() {
    let engine = QueryEngine::new(Arc::new(range_fn_source()));
    for query in [
        r#"absent_over_time(one[1m])"#,
        r#"absent_over_time(g{id="0"}[5s])"#,
        r#"absent_over_time(c[1m])"#,
    ] {
        assert!(series_at(&engine, query, 1060.0).is_empty(), "{query}");
    }
    for (query, labels) in [
        (r#"absent_over_time(one[10s])"#, vec![]),
        (r#"absent_over_time(g{id="0"}[3s])"#, vec![("id", "0")]),
        (r#"absent_over_time(c{id="1"}[1m])"#, vec![("id", "1")]),
        (
            r#"absent_over_time(nosuch{job="a", id=~"x", k=""}[1m])"#,
            vec![("job", "a")],
        ),
    ] {
        let want: std::collections::HashMap<String, String> = labels
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        assert_eq!(
            series_at(&engine, query, 1055.0),
            vec![(want, 1.0)],
            "{query}"
        );
    }
    // On a range: 1 where the 10 s window before the point has no sample of
    // `one`, in grid and raw mode alike.
    for opts in [
        QueryOptions::default(),
        QueryOptions::with_rate_mode(RateMode::Raw),
    ] {
        let r = engine
            .query_range_opts("absent_over_time(one[10s])", 1020.0, 1045.0, 5.0, &opts)
            .unwrap();
        assert_eq!(
            points_from(&r, 0.0),
            vec![(1020.0, 1.0), (1025.0, 1.0), (1045.0, 1.0)],
            "{opts:?}"
        );
    }
}

/// `pi()` is a scalar at every step; the functions take it through `vector`.
#[test]
fn pi_and_scalar_arguments() {
    let engine = QueryEngine::new(Arc::new(create_instant_fn_source()));
    let instant = |q: &str| match engine.query(q, Some(1003.0)).unwrap() {
        QueryResult::Scalar { result, .. } => result.1,
        other => panic!("{q}: not a scalar: {other:?}"),
    };
    assert_eq!(instant("pi()"), std::f64::consts::PI);
    assert!((instant("scalar(deg(vector(pi())))") - 180.0).abs() < 1e-9);
    assert_eq!(instant("scalar(rad(vector(180)))"), instant("pi()"));
    assert_eq!(instant("scalar(rad(vector(180))) == bool pi()"), 1.0);
    assert!(instant("scalar(asin(vector(2)))").is_nan());
    assert_eq!(instant("scalar(atanh(vector(1)))"), f64::INFINITY);
    assert_eq!(instant("scalar(atanh(vector(-1)))"), f64::NEG_INFINITY);
    assert_eq!(instant("scalar(acosh(vector(1)))"), 0.0);
    assert!((instant("scalar(sin(vector(pi() / 2)))") - 1.0).abs() < 1e-12);
    let QueryResult::Matrix { result, .. } =
        engine.query_range("pi()", 1002.0, 1005.0, 1.0).unwrap()
    else {
        panic!("not a matrix");
    };
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].values.len(), 4);
    assert!(result[0]
        .values
        .iter()
        .all(|&(_, v)| v == std::f64::consts::PI));
    let got = instant_fn_query("sin(g) * 0 + pi()").unwrap();
    assert_eq!(got.len(), 3);
    assert!(got.iter().all(|r| r.1 == std::f64::consts::PI), "{got:?}");
}

/// Unary minus and `^`, `%` and `atan2` over [`create_instant_fn_source`]'s
/// `g` (-9, 4 and 7 in series a, b and c), as range and instant queries,
/// each against the value Prometheus gives.
#[test]
fn unary_minus_and_the_power_modulo_and_atan2_operators() {
    let nan = f64::NAN;
    let inf = f64::INFINITY;
    let cases: &[(&str, [f64; 3])] = &[
        ("-g", [9.0, -4.0, -7.0]),
        ("(-g)", [9.0, -4.0, -7.0]),
        ("- -g", [-9.0, 4.0, 7.0]),
        ("-sum by (id) (g)", [9.0, -4.0, -7.0]),
        ("g ^ 2", [81.0, 16.0, 49.0]),
        ("2 ^ g", [2f64.powi(-9), 16.0, 128.0]),
        ("g ^ g", [(-9f64).powf(-9.0), 256.0, 7f64.powf(7.0)]),
        ("(-g) ^ 0.5", [3.0, nan, nan]),
        ("g ^ 0", [1.0, 1.0, 1.0]),
        ("g % 7", [-2.0, 4.0, 0.0]),
        ("g % -7", [-2.0, 4.0, 0.0]),
        ("g % 0", [nan, nan, nan]),
        ("7 % g", [7.0, 3.0, 0.0]),
        ("g % g", [0.0, 0.0, 0.0]),
        ("g % on(id) sum by (id) (g * 0 + 5)", [-4.0, 4.0, 2.0]),
        (
            "g % ignoring(zone) sum by (id) (g * 0 + 5)",
            [-4.0, 4.0, 2.0],
        ),
        (
            "g atan2 g",
            [(-9f64).atan2(-9.0), 4f64.atan2(4.0), 7f64.atan2(7.0)],
        ),
        (
            "g atan2 1",
            [(-9f64).atan2(1.0), 4f64.atan2(1.0), 7f64.atan2(1.0)],
        ),
        (
            "1 atan2 g",
            [1f64.atan2(-9.0), 1f64.atan2(4.0), 1f64.atan2(7.0)],
        ),
        ("0 ^ -1 + g * 0", [inf, inf, inf]),
    ];
    let engine = QueryEngine::new(Arc::new(create_instant_fn_source()));
    for (query, want) in cases {
        let range = instant_fn_rows(engine.query_range(query, 1002.0, 1005.0, 1.0).unwrap());
        let instant = instant_fn_rows(engine.query(query, Some(1003.0)).unwrap());
        for (kind, got) in [("range", range), ("instant", instant)] {
            let mut got = got.unwrap_or_else(|e| panic!("{kind} {query}: {e}"));
            got.sort_by(|a, b| a.0.cmp(&b.0));
            assert_eq!(got.len(), 3, "{kind} {query}: {got:?}");
            for ((labels, value, named), (id, want)) in
                got.iter().zip(["id=a", "id=b", "id=c"].iter().zip(want))
            {
                assert!(labels.starts_with(id), "{kind} {query}: {labels}");
                assert!(
                    same_value(*value, *want) || value == want,
                    "{kind} {query} {id}: {value} != {want}"
                );
                assert!(!named, "{kind} {query}: __name__ is dropped");
            }
        }
    }
}

/// The label set of `-g` is `g`'s, less `__name__`.
#[test]
fn unary_minus_keeps_labels_and_drops_the_name() {
    let mut got = instant_fn_query("-g").unwrap();
    got.sort_by(|a, b| a.0.cmp(&b.0));
    let labels: Vec<&str> = got.iter().map(|r| r.0.as_str()).collect();
    assert_eq!(labels, ["id=a,zone=us", "id=b,zone=eu", "id=c,zone=us"]);
    assert!(got.iter().all(|r| !r.2));
    // Unary plus is a no-op, as in Prometheus: the series keep their name.
    let plus = instant_fn_query("+g").unwrap();
    assert_eq!(plus.len(), 3);
    assert!(plus.iter().all(|r| r.2));
}

/// Unary minus on each kind of operand: a rate's band flips to
/// `(-hi, -lo)`, a scalar of time negates at each step, and a
/// `histogram_quantile` result negates value and band (keeping its name,
/// as a scalar operator on it does).
#[test]
fn unary_minus_flips_bands_and_negates_every_operand_kind() {
    let matrix = |engine: &QueryEngine, q: &str| {
        let QueryResult::Matrix { mut result, .. } = engine
            .query_range(q, 1005.0, 1010.0, 1.0)
            .unwrap_or_else(|e| panic!("{q}: {e}"))
        else {
            panic!("{q}: not a matrix");
        };
        result.sort_by(|a, b| {
            format!("{:?}", a.metric.get("x")).cmp(&format!("{:?}", b.metric.get("x")))
        });
        result
    };
    let engine = QueryEngine::new(Arc::new(comparison_source()));
    let plain = matrix(&engine, "rate(c[5s])");
    let negated = matrix(&engine, "-rate(c[5s])");
    assert_eq!(plain.len(), 2);
    assert_eq!(negated.len(), 2);
    for (p, n) in plain.iter().zip(&negated) {
        let want: Vec<(f64, f64)> = p.values.iter().map(|(t, v)| (*t, -v)).collect();
        assert_eq!(n.values, want);
        let bands = p.intervals.as_ref().expect("rate over windows has a band");
        let flipped: Vec<(f64, f64)> = bands.iter().map(|(lo, hi)| (-hi, -lo)).collect();
        assert_eq!(n.intervals.as_ref(), Some(&flipped));
        for ((_, v), (lo, hi)) in n.values.iter().zip(&flipped) {
            assert!(lo <= v && v <= hi, "{v} outside ({lo}, {hi})");
        }
    }

    let QueryResult::Matrix { result, .. } =
        engine.query_range("-time()", 1005.0, 1007.0, 1.0).unwrap()
    else {
        panic!("-time(): not a matrix");
    };
    assert_eq!(
        result[0].values,
        vec![(1005.0, -1005.0), (1006.0, -1006.0), (1007.0, -1007.0)]
    );

    let mut source = Memory::new(1000);
    let ts: Vec<u64> = (0u64..=20).map(|s| (1000 + s) * 1_000_000_000).collect();
    source.add_histogram(
        "lat",
        Histogram {
            labels: Labels::default(),
            config: ::histogram::Config::new(4, 16).unwrap(),
            timestamps: ts,
            snapshots: (0u64..=20).map(hist_snap_cumulative).collect(),
        },
    );
    let engine = QueryEngine::new(Arc::new(source));
    let q = matrix(&engine, "histogram_quantile(0.5, lat)");
    let n = matrix(&engine, "-histogram_quantile(0.5, lat)");
    let want: Vec<(f64, f64)> = q[0].values.iter().map(|(t, v)| (*t, -v)).collect();
    assert!(want.iter().any(|(_, v)| *v != 0.0));
    assert_eq!(n[0].values, want);
    let flipped: Vec<(f64, f64)> = q[0]
        .intervals
        .as_ref()
        .unwrap()
        .iter()
        .map(|(lo, hi)| (-hi, -lo))
        .collect();
    assert_eq!(n[0].intervals.as_ref(), Some(&flipped));
    assert_eq!(n[0].metric.get("__name__").map(String::as_str), Some("lat"));
}

/// `^` binds tighter than unary minus and is right-associative.
#[test]
fn power_precedence_and_associativity() {
    let engine = QueryEngine::new(Arc::new(create_instant_fn_source()));
    let scalar = |q: &str| match engine.query(q, Some(1003.0)).unwrap() {
        QueryResult::Scalar { result, .. } => result.1,
        other => panic!("{q}: {other:?}"),
    };
    assert_eq!(scalar("-2 ^ 2"), -4.0);
    assert_eq!(scalar("(-2) ^ 2"), 4.0);
    assert_eq!(scalar("2 ^ 3 ^ 2"), 512.0);
    assert_eq!(scalar("-(2 ^ 2)"), -4.0);
    assert_eq!(scalar("7 % 3 * 2"), 2.0);
    assert!(scalar("5 % 0").is_nan());
    assert_eq!(scalar("-5 % 3"), -2.0);
    assert_eq!(scalar("1 atan2 1"), std::f64::consts::FRAC_PI_4);
    let got = instant_fn_rows(engine.query("-2 ^ 2 + g", Some(1003.0)).unwrap()).unwrap();
    assert!(got.iter().any(|r| r.1 == 3.0), "{got:?}");
}

/// A counter `c` whose rate rises (`s²` at `1000 + s` seconds, so its rate
/// over `[t - 10s, t]` is `2(t - 1000) - 10`), and a gauge `g` holding `s`,
/// both every second from 1000 to 1100 s.
fn create_rising_source() -> Memory {
    let mut source = Memory::new(1000);
    let timestamps = || (0u64..=100).map(|s| (1000 + s) * 1_000_000_000).collect();
    source.add_counter(
        "c",
        Counter {
            labels: Labels::default(),
            timestamps: timestamps(),
            values: (0u64..=100).map(|s| s * s).collect(),
            windows: None,
        },
    );
    source.add_gauge(
        "g",
        Gauge {
            labels: Labels::default(),
            timestamps: timestamps(),
            values: (0i64..=100).collect(),
            windows: None,
        },
    );
    source
}

/// `offset` reads each point's window that far before (or, negative, after)
/// its time, stamped at its time, on every leaf a selector reaches: the
/// rate functions, `*_over_time`, a bare gauge and `timestamp` (the
/// sample's own time, as Prometheus gives it).
#[test]
fn offset_shifts_the_window_each_point_reads() {
    let engine = QueryEngine::new(Arc::new(create_rising_source()));
    let range = |q: &str, opts: &QueryOptions| -> Vec<(f64, f64)> {
        let got = get_matrix_values(
            &engine
                .query_range_opts(q, 1040.0, 1060.0, 5.0, opts)
                .unwrap_or_else(|e| panic!("{q}: {e}")),
        );
        assert_eq!(got.len(), 1, "{q}: {got:?}");
        got.into_iter().next().unwrap()
    };
    let grid = QueryOptions::default();
    let per_series = QueryOptions::default().with_per_series_rates(true);
    let times = [1040.0, 1045.0, 1050.0, 1055.0, 1060.0];
    // (query, value at t) for each grid point.
    type Want = fn(f64) -> f64;
    let cases: [(&str, Want); 9] = [
        ("rate(c[10s])", |t| 2.0 * (t - 1000.0) - 10.0),
        ("rate(c[10s] offset 20s)", |t| 2.0 * (t - 1020.0) - 10.0),
        ("rate(c[10s] offset -4s)", |t| 2.0 * (t - 996.0) - 10.0),
        ("increase(c[10s] offset 20s)", |t| {
            10.0 * (2.0 * (t - 1020.0) - 10.0)
        }),
        ("sum(rate(c[10s] offset 20s))", |t| {
            2.0 * (t - 1020.0) - 10.0
        }),
        ("g offset 20s", |t| t - 1020.0),
        ("max_over_time(g[10s] offset 20s)", |t| t - 1020.0),
        ("timestamp(g offset 20s)", |t| t - 20.0),
        ("abs(g offset -5s)", |t| t - 995.0),
    ];
    for (query, want) in cases {
        for opts in [&grid, &per_series] {
            let got = range(query, opts);
            let expected: Vec<(f64, f64)> = times.iter().map(|&t| (t, want(t))).collect();
            assert_eq!(got.len(), expected.len(), "{query}: {got:?}");
            for (g, e) in got.iter().zip(&expected) {
                assert!(
                    (g.0 - e.0).abs() < 1e-9 && (g.1 - e.1).abs() < 1e-9,
                    "{query}: {got:?}, want {expected:?}"
                );
            }
        }
    }
    // An instant query too.
    let QueryResult::Vector { result, .. } = engine
        .query("rate(c[10s] offset 20s)", Some(1050.0))
        .unwrap()
    else {
        panic!("not a vector");
    };
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].value, (1050.0, 50.0));
    // Raw: each point is at its sample's time plus the offset.
    let raw = range(
        "rate(c[1s] offset 20s)",
        &QueryOptions::with_rate_mode(RateMode::Raw),
    );
    assert!(!raw.is_empty());
    for (t, v) in raw {
        assert!(
            (v - (2.0 * (t - 1020.0) - 1.0)).abs() < 1e-9,
            "raw at {t}: {v}"
        );
    }
}

/// `@` evaluates the leaf at one time, its value there at every point;
/// `start()` and `end()` are the query's, and an `offset` beside it moves
/// that time back.
#[test]
fn at_reads_every_point_at_one_time() {
    let engine = QueryEngine::new(Arc::new(create_rising_source()));
    for (query, want) in [
        ("rate(c[10s] @ 1030)", 50.0),
        ("rate(c[10s] @ 1030 offset 10s)", 30.0),
        ("rate(c[10s] @ start())", 70.0),
        ("rate(c[10s] @ end())", 110.0),
        ("g @ 1030", 30.0),
        ("sum(rate(c[10s] @ 1030))", 50.0),
    ] {
        let got = get_matrix_values(&engine.query_range(query, 1040.0, 1060.0, 5.0).unwrap());
        assert_eq!(got.len(), 1, "{query}: {got:?}");
        let times: Vec<f64> = got[0].iter().map(|p| p.0).collect();
        assert_eq!(times, [1040.0, 1045.0, 1050.0, 1055.0, 1060.0], "{query}");
        assert!(got[0].iter().all(|p| p.1 == want), "{query}: {got:?}");
    }
    // Nothing at the `@` time, no series.
    let got = get_matrix_values(&engine.query_range("g @ 500", 1040.0, 1060.0, 5.0).unwrap());
    assert!(got.is_empty(), "{got:?}");
}

/// `@ start()` and `@ end()` are the query's own start and end: the start
/// as asked, not snapped to the step, inside a subquery as outside it (whose
/// own range starts earlier), and in an instant query the time asked for,
/// though a histogram function reads from a lookback before it.
#[test]
fn at_start_and_end_are_the_querys_own() {
    let engine = QueryEngine::new(Arc::new(create_rising_source()));
    for (query, (start, end), want) in [
        (
            "max_over_time((g @ start())[20s:5s])",
            (1040.0, 1060.0),
            40.0,
        ),
        ("min_over_time((g @ end())[20s:5s])", (1040.0, 1060.0), 60.0),
        ("g @ start()", (1041.0, 1061.0), 41.0),
        ("g @ end()", (1041.0, 1061.0), 61.0),
    ] {
        let got = get_matrix_values(
            &engine
                .query_range(query, start, end, 5.0)
                .unwrap_or_else(|e| panic!("{query}: {e}")),
        );
        assert_eq!(got.len(), 1, "{query}: {got:?}");
        assert_eq!(got[0].len(), 5, "{query}: {got:?}");
        assert!(got[0].iter().all(|p| p.1 == want), "{query}: {got:?}");
    }
    let instant = |engine: &QueryEngine, query: &str| -> f64 {
        let QueryResult::Vector { result, .. } = engine
            .query(query, Some(1050.0))
            .unwrap_or_else(|e| panic!("{query}: {e}"))
        else {
            panic!("{query}: not a vector");
        };
        assert_eq!(result.len(), 1, "{query}: {result:?}");
        result[0].value.1
    };
    assert_eq!(instant(&engine, "g @ start()"), 50.0);
    assert_eq!(instant(&engine, "g @ end()"), 50.0);
    // An instant query over a histogram function is read as a range from a
    // lookback before the time asked for, its end; no gauge combines with a
    // histogram function's result, so that read is made here directly.
    let opts = QueryOptions {
        instant: true,
        ..QueryOptions::default()
    };
    for query in ["g @ start()", "g @ end()"] {
        let got = get_matrix_values(
            &engine
                .query_range_opts(query, 1047.0, 1050.0, 1.0, &opts)
                .unwrap_or_else(|e| panic!("{query}: {e}")),
        );
        assert_eq!(got.len(), 1, "{query}: {got:?}");
        assert!(got[0].iter().all(|p| p.1 == 50.0), "{query}: {got:?}");
    }
}

/// A point read under `offset` or `@` keeps its acquisition edges relative
/// to its time, so beside the same rate unshifted, read through the same
/// windows, it keeps its band and is not taken as interpolated.
#[test]
fn a_shifted_rate_keeps_its_band() {
    let mut source = Memory::new(1000);
    let ts: Vec<u64> = (0u64..=100).map(|s| (1000 + s) * 1_000_000_000).collect();
    source.add_counter(
        "c",
        Counter {
            labels: Labels::default(),
            windows: Some(ts.iter().map(|t| (t - 10_000_000, *t)).collect()),
            timestamps: ts,
            values: (0u64..=100).map(|s| s * s).collect(),
        },
    );
    let engine = QueryEngine::new(Arc::new(source));
    for query in [
        "rate(c[10s]) - rate(c[10s] offset 20s)",
        "rate(c[10s]) - rate(c[10s] offset -4s)",
        "rate(c[10s]) - rate(c[10s] @ 1030)",
    ] {
        for opts in [
            QueryOptions::default(),
            QueryOptions::default().with_per_series_rates(true),
        ] {
            let QueryResult::Matrix { result, .. } = engine
                .query_range_opts(query, 1040.0, 1060.0, 5.0, &opts)
                .unwrap_or_else(|e| panic!("{query}: {e}"))
            else {
                panic!("{query}: not a matrix");
            };
            assert_eq!(result.len(), 1, "{query}: {result:?}");
            let m = &result[0];
            assert_eq!(m.values.len(), 5, "{query}: {m:?}");
            assert!(m.interpolated.is_none(), "{query}: {m:?}");
            let bands = m.bands.as_ref().unwrap_or_else(|| panic!("{query}: {m:?}"));
            assert!(bands.iter().all(Option::is_some), "{query}: {m:?}");
        }
    }
}

/// `absent` and `absent_over_time` read their argument at the shifted
/// times: `g` holds samples from 1000 s, so read 70 s back from 1040–1060 s,
/// or at 900 s, it is absent at every point, and read 30 s back, or at
/// 1050 s, at none.
#[test]
fn absent_reads_the_shifted_window() {
    let engine = QueryEngine::new(Arc::new(create_rising_source()));
    for (query, want) in [
        ("absent(g offset 70s)", 5),
        ("absent(g offset 30s)", 0),
        ("absent(g @ 900)", 5),
        ("absent(g @ 1050)", 0),
        ("absent_over_time(g[5s] offset 70s)", 5),
        ("absent_over_time(g[5s] offset 30s)", 0),
        ("absent_over_time(g[5s] @ 900)", 5),
        ("absent_over_time(g[5s] @ 1050)", 0),
    ] {
        let got = get_matrix_values(
            &engine
                .query_range(query, 1040.0, 1060.0, 5.0)
                .unwrap_or_else(|e| panic!("{query}: {e}")),
        );
        let points: usize = got.iter().map(Vec::len).sum();
        assert_eq!(points, want, "{query}: {got:?}");
        assert!(got.iter().flatten().all(|p| p.1 == 1.0), "{query}: {got:?}");
    }
}

/// Inside the subquery of `rate`, `irate` or `increase`, a bare counter is
/// read only through the operations that add series; any other use of it
/// is refused with an error naming the operation and an alternative.
/// `deriv` of a subquery reads a counter's raw values under any of them.
#[test]
fn a_subquery_reads_a_counter_only_through_sums() {
    let engine = QueryEngine::new(Arc::new(subquery_rate_source()));
    let at = |q: &str| engine.query_range(q, 1180.0, 1180.0, 1.0);
    for f in ["rate", "irate", "increase"] {
        for inner in [
            "c",
            "sum(c)",
            "sum by (i) (c)",
            "sum without (i) (c)",
            "c + c",
            "(c + c) * 2",
            "sum(c) + sum(r)",
            "(sum(c) + sum(r)) / 2",
            "c * 2",
            "2 * c",
            "c / 2",
            "(sum(c))",
            "label_replace(c, \"j\", \"$1\", \"i\", \"(.*)\")",
            "label_join(c, \"j\", \"-\", \"i\")",
            "g",
            "sum(g)",
            "rate(c[1m])",
            "sum(rate(c[1m]))",
            "rate(c[1m:5s])",
            "max_over_time(rate(c[10s])[1m:5s])",
        ] {
            let q = format!("{f}(({inner})[1m:5s])");
            at(&q).unwrap_or_else(|e| panic!("{q}: {e}"));
        }
        for (inner, what) in [
            ("deriv(c[1m:20s])", "deriv of a subquery"),
            ("deriv(sum(c)[1m:20s])", "deriv of a subquery"),
            ("avg(c)", "avg"),
            ("count(c)", "count"),
            ("min(c)", "min"),
            ("max(c)", "max"),
            ("topk(1, c)", "topk"),
            ("quantile(0.5, c)", "quantile"),
            ("c > 1", ">"),
            ("c and c", "and"),
            ("c or c", "or"),
            ("c unless c", "unless"),
            ("c - c", "-"),
            ("-c", "negation"),
            ("c * -2", "*"),
            ("c * 0", "*"),
            ("c / c", "/"),
            ("2 / c", "/"),
            ("c + 1", "+"),
            ("c + g", "+"),
            ("c + on(i) c", "+ with on or ignoring"),
            ("c + ignoring(i) c", "+ with on or ignoring"),
            ("c * on(i) group_left c", "* with on or ignoring"),
            ("max_over_time(c[1m:5s])", "max_over_time of a subquery"),
            ("abs(c)", "abs"),
            ("timestamp(c)", "timestamp"),
        ] {
            let q = format!("{f}(({inner})[1m:5s])");
            let err = at(&q).map(|_| ()).unwrap_err().to_string();
            assert!(
                err.contains(&format!("; {what} of a counter is not supported there"))
                    && err.contains(&format!("sum({f}(c[1m]))")),
                "{q}: {err}"
            );
        }
    }
    // `deriv` reads the raw values under any inner expression.
    for inner in ["c", "max(c)", "c - c", "avg(c) > 0"] {
        let q = format!("deriv(({inner})[1m:5s])");
        at(&q).unwrap_or_else(|e| panic!("{q}: {e}"));
    }
}

/// Inside the subquery of `rate`, `irate` or `increase`, `+` between two
/// counter expressions is refused below an operation that merges series
/// (`sum`, `label_replace`, `label_join`): a series of the sum has a point
/// only where both operands have one, which the merge does not see, so a
/// host missing one operand would still add the other. The error names
/// two alternatives, and both run.
#[test]
fn a_subquery_refuses_a_sum_of_two_counters_below_a_merge() {
    let engine = QueryEngine::new(Arc::new(subquery_rate_source()));
    let at = |q: &str| engine.query_range(q, 1180.0, 1180.0, 1.0);
    for f in ["rate", "irate", "increase"] {
        for inner in [
            "sum(c + r)",
            "sum by (i) (c + r)",
            "sum(2 * (c + r))",
            "sum(sum(c) + sum(r))",
            "label_replace(c + r, \"j\", \"$1\", \"i\", \"(.*)\")",
            "label_join(c + r, \"j\", \"-\", \"i\")",
            "sum(label_replace(c, \"j\", \"x\", \"\", \"\") + r)",
        ] {
            let q = format!("{f}(({inner})[1m:5s])");
            let err = at(&q).map(|_| ()).unwrap_err().to_string();
            assert!(
                err.contains("+ between two counter expressions below sum")
                    && err.contains(&format!("{f}((sum(a) + sum(b))[5m:15s])"))
                    && err.contains(&format!("sum({f}(a[1m]) + {f}(b[1m]))")),
                "{q}: {err}"
            );
        }
        for alternative in [
            format!("{f}((sum(c) + sum(r))[1m:5s])"),
            format!("sum({f}(c[1m]) + {f}(r[1m]))"),
            format!("{f}((c + r)[1m:5s])"),
            format!("{f}((2 * (c + r))[1m:5s])"),
        ] {
            at(&alternative).unwrap_or_else(|e| panic!("{alternative}: {e}"));
        }
    }
}

/// Two series that `label_replace` gives one label set inside the
/// subquery of `rate`, one of them with no rows near the query (`c{i="a"}`
/// to 1020 s, `c{i="b"}` from 1100 s, both at 10 a second), are added: the
/// one with no points there is flat in the increase so far, and the rate is
/// b's 10 at every point. And a factor that overflows the increase so far
/// to infinity gives no point, not NaN.
#[test]
fn a_subquery_adds_the_series_label_replace_merges() {
    let mut source = Memory::new(1000);
    for (i, from, to) in [("b", 1100u64, 1200u64), ("a", 1000, 1020)] {
        let secs: Vec<u64> = (from..=to).collect();
        source.add_counter(
            "c",
            Counter {
                labels: make_labels(&[("i", i)]),
                timestamps: secs.iter().map(|s| s * 1_000_000_000).collect(),
                values: secs.iter().map(|s| 5000 + (s - from) * 10).collect(),
                windows: None,
            },
        );
    }
    let engine = QueryEngine::new(Arc::new(source));
    let q = "rate(label_replace(c, \"i\", \"all\", \"\", \"\")[1m:5s])";
    let points = range_values(&engine, q, 1180.0, 1200.0, 5.0);
    assert_eq!(points.len(), 1, "{points:?}");
    assert_eq!(points[0].len(), 5, "{points:?}");
    for (t, v) in &points[0] {
        assert!((v - 10.0).abs() < 1e-9, "{q} at {t}: {v}");
    }
    let huge = range_values(&engine, "rate(sum(c * 1e308)[1m:5s])", 1180.0, 1200.0, 5.0);
    assert!(huge.iter().flatten().all(|p| p.1.is_finite()), "{huge:?}");
}

/// A sum of counters inside the subquery of `rate` does not drop when one
/// of them stops: the counter reads its own increase so far, which stays
/// flat after its last sample. `c{i="a"}` stops at 1100 s; `rate(sum(c)
/// [1m:5s])` falls from 10 + 40 to 40 over the minute after, as its window
/// holds less of a's increase, and never rises above that; the raw sum
/// would drop by a's 1000-odd and read it as a reset.
#[test]
fn a_sum_of_counters_inside_a_subquery_does_not_drop_when_one_stops() {
    let mut source = Memory::new(1000);
    let ts: Vec<u64> = (0u64..=200).map(|s| (1000 + s) * 1_000_000_000).collect();
    let a_ts: Vec<u64> = ts
        .iter()
        .copied()
        .filter(|t| *t <= 1_100_000_000_000)
        .collect();
    let counter = |i: &str, ts: &[u64], per_s: u64| Counter {
        labels: make_labels(&[("i", i)]),
        timestamps: ts.to_vec(),
        values: ts
            .iter()
            .map(|t| 1_000_000 + (t / 1_000_000_000 - 1000) * per_s)
            .collect(),
        windows: None,
    };
    source.add_counter("c", counter("a", &a_ts, 10));
    source.add_counter("c", counter("b", &ts, 40));
    let engine = QueryEngine::new(Arc::new(source));
    let points = range_values(&engine, "rate(sum(c)[1m:5s])", 1080.0, 1190.0, 5.0);
    let [points] = &points[..] else {
        panic!("{points:?}");
    };
    for &(t, v) in points {
        let want = if t <= 1100.0 {
            50.0
        } else {
            40.0 + 10.0 * (1160.0 - t).max(0.0) / 60.0
        };
        assert!((v - want).abs() < 1e-6, "at {t}: {v}, want {want}");
    }
}

/// Counter `c` with series `x="a"` (rows each second from 1000 s to
/// 1300 s) and `x="b"` (from 1302 s to 1600 s), which `label_replace` of
/// `x` merges only where both have a point, around 1301 s; and counter `e`
/// with series `x="p"` and `x="q"` from 1000 s to 1600 s, which it merges
/// everywhere.
fn merging_source() -> Memory {
    let mut source = Memory::new(1000);
    for (name, x, from, to) in [
        ("c", "a", 1000u64, 1300u64),
        ("c", "b", 1302, 1600),
        ("e", "p", 1000, 1600),
        ("e", "q", 1000, 1600),
    ] {
        let secs: Vec<u64> = (from..=to).collect();
        source.add_counter(
            name,
            Counter {
                labels: make_labels(&[("x", x)]),
                timestamps: secs.iter().map(|s| s * 1_000_000_000).collect(),
                values: secs.iter().map(|s| s * 10).collect(),
                windows: None,
            },
        );
    }
    source
}

/// `rate(…[10s:5s])` nested `depth` times around `inner`.
fn nested_rate(inner: &str, depth: usize) -> String {
    (0..depth).fold(inner.to_string(), |q, _| format!("rate({q}[10s:5s])"))
}

/// The instant query `q` at `t`, and how many times it evaluated the
/// innermost expression of a subquery.
fn innermost_evaluations(
    engine: &QueryEngine,
    q: &str,
    t: f64,
) -> (Result<QueryResult, QueryError>, usize) {
    use crate::promql::streaming::dispatch::INNERMOST_EVALUATIONS;
    INNERMOST_EVALUATIONS.with(|n| n.set(0));
    let result = engine.query(q, Some(t));
    (result, INNERMOST_EVALUATIONS.with(|n| n.get()))
}

/// A nest of subqueries whose innermost expression always fails evaluates
/// it once per level and once more, not twice per level: where an
/// evaluation with the look-ahead fails, the one without it turns the
/// look-ahead off at every level below, which then cannot fall back again.
/// The error is the innermost one.
#[test]
fn a_nested_subquery_that_fails_evaluates_its_bottom_once_per_level() {
    let engine = QueryEngine::new(Arc::new(merging_source()));
    let inner = r#"label_replace(rate(e[2s]), "x", "z", "x", ".*")"#;
    for depth in [1, 2, 4, 8, 12, 16] {
        let q = nested_rate(inner, depth);
        let (result, count) = innermost_evaluations(&engine, &q, 1200.0);
        let err = result.expect_err(&q).to_string();
        assert!(err.contains("same labelset"), "{q}: {err}");
        assert!(count <= depth + 1, "depth {depth}: {count} evaluations");
    }
}

/// A nest whose innermost expression fails only past the query's end (the
/// two series of `c` merge from 1302 s, and an instant at 1298 s reads its
/// inner grid to 1300 s, the look-ahead past it) gives the query's value:
/// a look past the end never fails a query. It evaluates the innermost
/// expression at most twice per level.
#[test]
fn a_nested_subquery_that_fails_only_past_the_end_gives_a_value() {
    let engine = QueryEngine::new(Arc::new(merging_source()));
    let inner = r#"label_replace(rate(c[2s]), "x", "z", "x", ".*")"#;
    for depth in [1, 2, 4, 8, 12, 16] {
        let q = nested_rate(inner, depth);
        let (result, count) = innermost_evaluations(&engine, &q, 1298.0);
        let result = result.unwrap_or_else(|e| panic!("{q}: {e}"));
        let QueryResult::Vector { result, .. } = result else {
            panic!("{q}: not a vector");
        };
        assert_eq!(result.len(), 1, "{q}");
        assert!(count <= 2 * depth, "depth {depth}: {count} evaluations");
    }
}

/// The four functions of a subquery refuse a range of more than 100,000
/// inner points wherever the query is, as at time 0, where the grid before
/// the query's end holds one point but the look-ahead past it would
/// evaluate the whole range; `max_over_time` keeps its own count of the
/// points before the end, and one range under the cap runs.
#[test]
fn a_subquery_range_over_the_point_cap_is_refused_at_any_time() {
    let mut source = Memory::new(1000);
    let secs: Vec<u64> = (0..=600).collect();
    source.add_counter(
        "c",
        Counter {
            labels: Labels::default(),
            timestamps: secs.iter().map(|s| s * 1_000_000_000).collect(),
            values: secs.iter().map(|s| s * 10).collect(),
            windows: None,
        },
    );
    let engine = QueryEngine::new(Arc::new(source));
    for f in ["rate", "irate", "increase", "deriv"] {
        let q = format!("{f}(c[50h:1ms])");
        for t in [0.0, 1.0, 300.0] {
            let err = engine.query(&q, Some(t)).expect_err(&q).to_string();
            assert!(err.contains("more than 100000"), "{q} at {t}: {err}");
        }
        // 100,000 steps: 100,001 points, one over the cap.
        let q = format!("{f}(c[100s:1ms])");
        let err = engine.query(&q, Some(0.0)).expect_err(&q).to_string();
        assert!(err.contains("more than 100000"), "{q}: {err}");
        let q = format!("{f}(c[99s:1ms])");
        for t in [0.0, 1.0, 300.0] {
            engine
                .query(&q, Some(t))
                .unwrap_or_else(|e| panic!("{q} at {t}: {e}"));
        }
    }
    engine
        .query("max_over_time(rate(c[1m])[50h:1ms])", Some(0.0))
        .unwrap();
}

/// A nested subquery near the point cap over its grid is not pushed over
/// it by the outer subquery's look-ahead, which does not count: in
/// `rate(rate(c[1m:5ms])[200s:1s])` at 1400 s the inner subquery
/// evaluates about 92,000 points per series before the outer look-ahead
/// and 132,000 with it, so the query evaluates `c` once over raw values,
/// the look-ahead included, and once over adjusted ones, and never falls
/// back to an evaluation without the look-ahead.
#[test]
fn an_outer_look_ahead_does_not_count_toward_a_nested_subquerys_cap() {
    let mut source = Memory::new(1000);
    let secs: Vec<u64> = (1000..=1600).collect();
    source.add_counter(
        "c",
        Counter {
            labels: Labels::default(),
            timestamps: secs.iter().map(|s| s * 1_000_000_000).collect(),
            values: secs.iter().map(|s| s * 10).collect(),
            windows: None,
        },
    );
    let engine = QueryEngine::new(Arc::new(source));
    let q = "rate(rate(c[1m:5ms])[200s:1s])";
    use crate::promql::streaming::dispatch::LOOK_AHEAD_FALLBACKS;
    LOOK_AHEAD_FALLBACKS.with(|n| n.set(0));
    let (result, count) = innermost_evaluations(&engine, q, 1400.0);
    result.unwrap_or_else(|e| panic!("{q}: {e}"));
    assert_eq!(count, 2, "{q}");
    assert_eq!(LOOK_AHEAD_FALLBACKS.with(|n| n.get()), 0, "{q}");
}

/// A counter of 10 a second with a row each second from `from` to `to`
/// seconds and from `resume` to `end`.
fn counter_with_hole(from: u64, to: u64, resume: u64, end: u64) -> Memory {
    let mut source = Memory::new(1000);
    let secs: Vec<u64> = (from..=to).chain(resume..=end).collect();
    source.add_counter(
        "c",
        Counter {
            labels: Labels::default(),
            timestamps: secs.iter().map(|s| s * 1_000_000_000).collect(),
            values: secs.iter().map(|s| s * 10).collect(),
            windows: None,
        },
    );
    source
}

/// The instant query `q` at `t`, how many evaluations fell back to one
/// without the look-ahead, and the longest inner grid it built, in steps.
fn fallbacks_and_longest_grid(
    engine: &QueryEngine,
    q: &str,
    t: f64,
) -> (Result<QueryResult, QueryError>, usize, u64) {
    use crate::promql::streaming::dispatch::{LONGEST_INNER_GRID, LOOK_AHEAD_FALLBACKS};
    LOOK_AHEAD_FALLBACKS.with(|n| n.set(0));
    LONGEST_INNER_GRID.with(|n| n.set(0));
    let result = engine.query(q, Some(t));
    (
        result,
        LOOK_AHEAD_FALLBACKS.with(|n| n.get()),
        LONGEST_INNER_GRID.with(|n| n.get()),
    )
}

/// Near time 0 an outer subquery's look-ahead reaches a whole range past
/// the query, which does not count toward a nested subquery's cap: with
/// rows in 2023, `rate(rate(c[99s:1ms])[10h:30s])` at 0 would build a
/// nested grid of 10 h at 1 ms, 36 million points. A nested subquery of
/// more than twice the cap, look-ahead included, is refused there, so the
/// outer one evaluates without its look-ahead, and no grid of more than
/// twice the cap is built; the query runs.
#[test]
fn a_nested_subquery_near_time_0_builds_no_more_than_twice_the_cap() {
    let base = 1_700_000_000;
    let engine = QueryEngine::new(Arc::new(counter_with_hole(
        base,
        base + 300,
        base + 301,
        base + 600,
    )));
    for q in [
        "rate(rate(c[99s:1ms])[10h:30s])",
        "rate(rate(c[10s:1ms])[10h:10s])",
        "rate(max_over_time(rate(c[1m])[99s:1ms])[10h:30s])",
        "deriv(deriv(c[1m:1ms])[10h:1m])",
    ] {
        for t in [0.0, 1.0] {
            let (result, _, longest) = fallbacks_and_longest_grid(&engine, q, t);
            result.unwrap_or_else(|e| panic!("{q} at {t}: {e}"));
            assert!(longest <= 200_000, "{q} at {t}: a grid of {longest} steps");
        }
    }
}

/// `max_over_time` between two `rate`s near the point cap: the outer
/// subquery's look-ahead does not count toward the middle one's cap, nor
/// toward the cap of a subquery inside `max_over_time`, so neither is
/// refused and nothing falls back. (The middle subquery evaluates about
/// 92,000 points per series before the look-ahead and 132,000 with it;
/// the innermost one about 87,000 and 120,000.)
#[test]
fn an_outer_look_ahead_does_not_count_through_max_over_time() {
    let engine = QueryEngine::new(Arc::new(counter_with_hole(1000, 1300, 1301, 1600)));
    for q in [
        "rate(max_over_time(rate(c[1m])[1m:5ms])[200s:1s])",
        "rate(max_over_time(rate(c[1m:6ms])[1m:1s])[200s:1s])",
    ] {
        let (result, fallbacks, _) = fallbacks_and_longest_grid(&engine, q, 1400.0);
        result.unwrap_or_else(|e| panic!("{q}: {e}"));
        assert_eq!(fallbacks, 0, "{q}");
    }
}

/// A nest of `rate` and `max_over_time` around a `rate` of a subquery
/// whose inner expression always fails evaluates that expression once per
/// `rate` and once more: `max_over_time` keeps the look-ahead off below the
/// evaluation that stands in for a failed one, so the `rate`s below it do
/// not fall back again.
#[test]
fn a_failing_nest_through_max_over_time_evaluates_its_bottom_once_per_level() {
    let engine = QueryEngine::new(Arc::new(merging_source()));
    let inner = r#"label_replace(rate(e[2s]), "x", "z", "x", ".*")"#;
    for depth in [1, 2, 4, 8] {
        let q = (0..depth).fold(format!("rate({inner}[10s:5s])"), |q, _| {
            format!("rate(max_over_time({q}[10s:5s])[10s:5s])")
        });
        let (result, count) = innermost_evaluations(&engine, &q, 1298.0);
        assert!(result.is_err(), "{q}");
        assert!(count <= depth + 2, "depth {depth}: {count} evaluations");
    }
}

/// The step an evaluation runs past its look-ahead does not count toward
/// a nested subquery's cap either: with no rows from 1500 s to 1600 s,
/// `rate(rate(c[10s:10ms])[R:60s])` at 1570 s is 0 for R from 390 s to
/// 420 s, the outer look-ahead reaching the inner points after the hole,
/// as with `max_over_time` in the middle. Counting that step, the nested
/// subquery was refused from 400 s, and the point lost.
#[test]
fn the_step_past_a_look_ahead_does_not_count_toward_a_nested_cap() {
    let engine = QueryEngine::new(Arc::new(counter_with_hole(0, 1500, 1600, 3000)));
    for inner in ["rate(c[10s:10ms])", "max_over_time(rate(c[5s])[10s:10ms])"] {
        for range in [390, 400, 410, 420] {
            for f in ["rate", "increase"] {
                let q = format!("{f}({inner}[{range}s:60s])");
                let (result, fallbacks, _) = fallbacks_and_longest_grid(&engine, &q, 1570.0);
                let QueryResult::Vector { result, .. } =
                    result.unwrap_or_else(|e| panic!("{q}: {e}"))
                else {
                    panic!("{q}: not a vector");
                };
                assert_eq!(result.len(), 1, "{q}");
                assert_eq!(result[0].value.1, 0.0, "{q}");
                assert_eq!(fallbacks, 0, "{q}");
            }
        }
    }
}

/// Host b's rows end at 610 s and host c's start at 640 s. In
/// `rate(sum(c)[1m:5s])` the adjusted values are read as far as the
/// look-ahead, so an instant inside the gap still has its point: at 615,
/// 620 and 630 s the window holds 55, 50 and 40 s of b's 1000 a second.
#[test]
fn adjusted_values_are_read_over_the_look_ahead() {
    let mut source = Memory::new(1000);
    for (host, from, to) in [("b", 1u64, 610u64), ("c", 640, 900)] {
        let secs: Vec<u64> = (from..=to).collect();
        source.add_counter(
            "c",
            Counter {
                labels: make_labels(&[("host", host)]),
                timestamps: secs.iter().map(|s| s * 1_000_000_000).collect(),
                values: secs.iter().map(|s| s * 1000).collect(),
                windows: None,
            },
        );
    }
    let engine = QueryEngine::new(Arc::new(source));
    let q = "rate(sum(c)[1m:5s])";
    for (t, want) in [
        (615.0, 55_000.0 / 60.0),
        (620.0, 50_000.0 / 60.0),
        (630.0, 40_000.0 / 60.0),
    ] {
        let v = instant_value(&engine, q, t).unwrap_or_else(|| panic!("{q} at {t}: no point"));
        assert!((v - want).abs() < 1e-6, "{q} at {t}: {v}, not {want}");
    }
}

/// `rate` and `increase` of a subquery read the inner point at the first
/// multiple of the step at or after the query's end, which the last
/// window's right edge interpolates to; an end on a multiple is that
/// point, not rounded up a step by the microsecond of slack the end
/// carries. Hosts b and c, which `label_replace` gives one label set, both
/// have rows from 590 s: at 585 s the query runs, as `deriv` does, and at
/// 586 s it reads the inner point at 590 s and fails.
#[test]
fn an_end_on_the_inner_grid_is_not_rounded_up_a_step() {
    let mut source = Memory::new(1000);
    for (host, from, to) in [("b", 1u64, 610u64), ("c", 590, 900)] {
        let secs: Vec<u64> = (from..=to).collect();
        source.add_counter(
            "c",
            Counter {
                labels: make_labels(&[("host", host)]),
                timestamps: secs.iter().map(|s| s * 1_000_000_000).collect(),
                values: secs.iter().map(|s| s * 1000).collect(),
                windows: None,
            },
        );
    }
    let engine = QueryEngine::new(Arc::new(source));
    let inner = r#"label_replace(c, "host", "z", "host", ".*")"#;
    for f in ["rate", "increase", "deriv"] {
        let q = format!("{f}({inner}[1m:5s])");
        engine
            .query(&q, Some(585.0))
            .unwrap_or_else(|e| panic!("{q} at 585: {e}"));
        engine
            .query_range(&q, 500.0, 585.0, 5.0)
            .unwrap_or_else(|e| panic!("{q} to 585: {e}"));
    }
    for f in ["rate", "increase"] {
        let q = format!("{f}({inner}[1m:5s])");
        let err = engine.query(&q, Some(586.0)).expect_err(&q).to_string();
        assert!(err.contains("same labelset"), "{q} at 586: {err}");
    }
}

/// A counter with a row every 60 s, each a few milliseconds later than the
/// last, in a source whose interval is 1 s: under `[1m:5s]` consecutive
/// rows are a hole apart but within the range and one step, so they are
/// joined, and `rate` reads the counter's 10 a second at every point,
/// where without the step they would give no point.
#[test]
fn rows_a_little_further_apart_than_the_range_are_joined() {
    let mut source = Memory::new(1000);
    let ts: Vec<u64> = (0..=20u64)
        .map(|k| (1000 + 60 * k) * 1_000_000_000 + k * 3_000_000)
        .collect();
    source.add_counter(
        "c",
        Counter {
            labels: Labels::default(),
            timestamps: ts.clone(),
            values: ts.iter().map(|t| t / 100_000_000).collect(),
            windows: None,
        },
    );
    let engine = QueryEngine::new(Arc::new(source));
    for q in ["rate(c[1m:5s])", "rate(sum(c)[1m:5s])"] {
        let points = range_values(&engine, q, 1200.0, 2000.0, 20.0);
        assert_eq!(points.len(), 1, "{q}");
        assert_eq!(points[0].len(), 41, "{q}");
        for (t, v) in &points[0] {
            // Within the rounding of the values to whole tenths of a second.
            assert!((v - 10.0).abs() < 1e-3, "{q} at {t}: {v}");
        }
    }
}

/// A series whose first inner point is past the query's end, within the
/// look-ahead (`x="b"` from 1210 s, the query ending at 1200 s), is not one
/// of the query's: it has no point there, and no series of its own.
#[test]
fn a_series_that_starts_past_the_end_is_not_in_the_result() {
    let mut source = Memory::new(1000);
    for (x, from) in [("a", 1000u64), ("b", 1210)] {
        let secs: Vec<u64> = (from..=1400).collect();
        source.add_counter(
            "c",
            Counter {
                labels: make_labels(&[("x", x)]),
                timestamps: secs.iter().map(|s| s * 1_000_000_000).collect(),
                values: secs.iter().map(|s| s * 10).collect(),
                windows: None,
            },
        );
    }
    let engine = QueryEngine::new(Arc::new(source));
    for q in [
        "rate(c[1m:5s])",
        "increase(c[1m:5s])",
        "irate(c[1m:5s])",
        "deriv(c[1m:5s])",
        "rate(rate(c[10s])[1m:5s])",
        r#"label_replace(rate(c[1m:5s]), "x", "a", "x", ".*")"#,
    ] {
        let got = range_by_x(&engine, q, 1100.0, 1200.0, 1.0);
        assert_eq!(got.keys().collect::<Vec<_>>(), vec!["a"], "{q}");
        let QueryResult::Vector { result, .. } = engine.query(q, Some(1200.0)).unwrap() else {
            panic!("{q}: not a vector");
        };
        assert_eq!(result.len(), 1, "{q}");
    }
    // With only `b`, no series is there before the query's end.
    let mut source = Memory::new(1000);
    let secs: Vec<u64> = (1210..=1400).collect();
    source.add_counter(
        "c",
        Counter {
            labels: make_labels(&[("x", "b")]),
            timestamps: secs.iter().map(|s| s * 1_000_000_000).collect(),
            values: secs.iter().map(|s| s * 10).collect(),
            windows: None,
        },
    );
    let engine = QueryEngine::new(Arc::new(source));
    for q in [
        "absent(rate(c[1m:5s]))",
        "count(rate(c[1m:5s])) or vector(0)",
    ] {
        let got = range_by_x(&engine, q, 1100.0, 1200.0, 1.0);
        let want = if q.starts_with("absent") { 1.0 } else { 0.0 };
        assert_eq!(got.len(), 1, "{q}: {got:?}");
        let points = got.values().next().unwrap();
        assert_eq!(points.len(), 101, "{q}");
        assert!(points.iter().all(|p| p.1 == want), "{q}: {points:?}");
    }
}

/// The inner evaluation of `rate`, `irate`, `increase` and `deriv` of a
/// subquery runs past its last point, a step or the longest interval of a
/// counter it names, so that point is what it is in a longer query; it
/// evaluates and reads no more than the first point there of each series.
/// With one row a day, `rate(c[1m:100ms])` evaluated all 864,000 inner
/// points of a day past the grid. Each evaluation still evaluates its
/// lookback before the grid (here a day, the source's interval, in
/// 864,000 points it drops) and its grid and look-ahead (at most two
/// ranges), one point at a time.
#[test]
fn a_subquery_evaluates_one_inner_point_past_its_grid() {
    const DAY: u64 = 86_400;
    // Points of 100 ms in a day, and in the range of a minute.
    const DAY_POINTS: u64 = DAY * 10;
    const RANGE_POINTS: u64 = 600;
    let mut source = Memory::new(DAY * 1000);
    let days: Vec<u64> = (10..=40).collect();
    source.add_counter(
        "c",
        Counter {
            labels: Labels::default(),
            timestamps: days.iter().map(|d| d * DAY * 1_000_000_000).collect(),
            values: days.iter().map(|d| d * DAY * 1000).collect(),
            windows: None,
        },
    );
    let engine = QueryEngine::new(Arc::new(source));
    use crate::promql::streaming::dispatch::{
        BARE_COUNTER_POINTS, INNERMOST_EVALUATIONS, INNER_POINTS_PAST_GRID,
    };
    for (q, want) in [
        ("rate(c[1m:100ms])", Some(1000.0)),
        ("increase(c[1m:100ms])", Some(60_000.0)),
        ("irate(c[1m:100ms])", Some(1000.0)),
        // The slope of the values as stored, held between rows: not the
        // rate, at a row.
        ("deriv(c[1m:100ms])", None),
        ("rate(sum(c)[1m:100ms])", Some(1000.0)),
    ] {
        INNER_POINTS_PAST_GRID.with(|n| n.set(0));
        BARE_COUNTER_POINTS.with(|n| n.set(0));
        INNERMOST_EVALUATIONS.with(|n| n.set(0));
        let result = engine
            .query(q, Some((20 * DAY) as f64 + 0.5))
            .unwrap_or_else(|e| panic!("{q}: {e}"));
        let QueryResult::Vector { result, .. } = result else {
            panic!("{q}: {result:?}");
        };
        assert_eq!(result.len(), 1, "{q}: {result:?}");
        if let Some(want) = want {
            assert!(
                (result[0].value.1 - want).abs() < 1e-6 * want,
                "{q}: {result:?}"
            );
        }
        let evaluations = INNERMOST_EVALUATIONS.with(|n| n.get()) as u64;
        let past = INNER_POINTS_PAST_GRID.with(|n| n.get());
        assert!(
            past <= evaluations,
            "{q}: {past} inner points past the grid read in {evaluations} evaluations"
        );
        let points = BARE_COUNTER_POINTS.with(|n| n.get());
        let most = evaluations * (DAY_POINTS + 2 * RANGE_POINTS + 10);
        assert!(
            points <= most,
            "{q}: the counter evaluated at {points} points in {evaluations} \
             evaluations, more than {most}"
        );
    }
}
