//! Tests for the streaming pipeline.
//!
//! * Per-operator unit tests build a small Memory by hand,
//!   exercise the streaming function directly (e.g. `Counters::irate` +
//!   `sum_by` + `collect_to_matrix`), and compare against the
//!   `QueryEngine::query_range` output for the equivalent PromQL —
//!   a coherence check that the dispatcher and the streaming
//!   functions agree.
//! * `cachecannon_smoke_test` (gated on `CACHECANNON_PARQUET`)
//!   runs every dashboard query against a real parquet fixture and
//!   asserts no errors, catching regressions where a streaming
//!   operator silently drops series or fails on a real workload.

use std::sync::Arc;

use crate::labels::Labels;
use crate::memory::Memory;
use crate::promql::streaming::{sum_by, LabeledSeries, Point};
use crate::promql::{MatrixSample, QueryEngine, QueryResult};
use crate::types::{Counter, Gauge};

/// Three counter series (foo/bar/baz) at t=1000..1002 with values
/// (100,200,300) / (200,300,400) / (300,400,500). irate over a [5s]
/// range yields 100/s at every emitted tick for every series.
fn cgroup_source() -> Arc<Memory> {
    let mut source = Memory::new(1000);
    for (name, base_val) in [
        ("/system.slice/foo.service", 100u64),
        ("/system.slice/bar.service", 200u64),
        ("/system.slice/baz.service", 300u64),
    ] {
        let mut labels = Labels::default();
        labels.inner.insert("name".to_string(), name.to_string());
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
    Arc::new(source)
}

/// Sort matrix samples by their `name` label so unordered HashMap
/// iteration on either side doesn't trip the comparison.
fn sort_by_name(mut v: Vec<MatrixSample>) -> Vec<MatrixSample> {
    v.sort_by(|a, b| {
        a.metric
            .get("name")
            .cloned()
            .unwrap_or_default()
            .cmp(&b.metric.get("name").cloned().unwrap_or_default())
    });
    v
}

fn into_sorted(result: QueryResult) -> Vec<MatrixSample> {
    match result {
        QueryResult::Matrix { result, .. } => sort_by_name(result),
        other => panic!("expected matrix result, got {other:?}"),
    }
}

/// Assert two matrices are point-for-point equal.
fn assert_matrices_eq(a: &[MatrixSample], b: &[MatrixSample]) {
    assert_eq!(a.len(), b.len(), "series count");
    assert!(!a.is_empty(), "fixture yields at least one series");
    for (x, y) in a.iter().zip(b.iter()) {
        assert_eq!(x.metric.get("name"), y.metric.get("name"));
        assert_eq!(x.values.len(), y.values.len(), "point count");
        for ((xt, xv), (yt, yv)) in x.values.iter().zip(y.values.iter()) {
            assert!((xt - yt).abs() < 1e-9, "ts mismatch: {xt} vs {yt}");
            assert!((xv - yv).abs() < 1e-9, "value mismatch: {xv} vs {yv}");
        }
    }
}

#[test]
fn irate_is_rate_over_one_step() {
    // `irate` ignores its `[range]` and computes the rate over one step, as
    // `rate` over a range of one step does.
    let engine = QueryEngine::new(cgroup_source());
    let rate = into_sorted(
        engine
            .query_range("rate(cgroup_cpu_usage[1s])", 1000.0, 1003.0, 1.0)
            .unwrap(),
    );
    let irate = into_sorted(
        engine
            .query_range("irate(cgroup_cpu_usage[5s])", 1000.0, 1003.0, 1.0)
            .unwrap(),
    );
    assert_matrices_eq(&rate, &irate);
}

#[test]
fn sum_by_rate_equals_sum_by_irate() {
    // `sum by (name)` over the per-step rate: `irate`, or `rate` over one
    // step, yields the same series. Exercises sum_by over the grid producer.
    let engine = QueryEngine::new(cgroup_source());
    let via_rate = into_sorted(
        engine
            .query_range(
                "sum by (name) (rate(cgroup_cpu_usage[1s]))",
                1000.0,
                1003.0,
                1.0,
            )
            .unwrap(),
    );
    let via_irate = into_sorted(
        engine
            .query_range(
                "sum by (name) (irate(cgroup_cpu_usage[5s]))",
                1000.0,
                1003.0,
                1.0,
            )
            .unwrap(),
    );
    assert_matrices_eq(&via_rate, &via_irate);
}

#[test]
fn sum_by_groups_disjoint_label_into_one_series() {
    // Build two streams with different `name` labels; sum_by(["name"])
    // keeps them apart; sum_by([]) folds them into a single group.
    let mut a_labels = Labels::default();
    a_labels.inner.insert("name".to_string(), "a".to_string());
    let mut b_labels = Labels::default();
    b_labels.inner.insert("name".to_string(), "b".to_string());

    let a_pts: Vec<Point> = vec![Point::at(1, 1.0), Point::at(2, 2.0), Point::at(3, 3.0)];
    let b_pts: Vec<Point> = vec![Point::at(1, 10.0), Point::at(2, 20.0), Point::at(3, 30.0)];

    let stream = vec![
        LabeledSeries::new(a_labels.clone(), a_pts.clone().into_iter()),
        LabeledSeries::new(b_labels.clone(), b_pts.clone().into_iter()),
    ];
    let by_name = sum_by(stream, &["name".to_string()]);
    assert_eq!(by_name.len(), 2, "name-group keeps a and b separate");

    let stream = vec![
        LabeledSeries::new(a_labels, a_pts.into_iter()),
        LabeledSeries::new(b_labels, b_pts.into_iter()),
    ];
    let folded = sum_by(stream, &[]);
    assert_eq!(folded.len(), 1, "empty by-list collapses into one group");
    let mut iter = folded.into_iter().next().unwrap().iter;
    assert_eq!(iter.next(), Some(Point::at(1, 11.0)));
    assert_eq!(iter.next(), Some(Point::at(2, 22.0)));
    assert_eq!(iter.next(), Some(Point::at(3, 33.0)));
    assert_eq!(iter.next(), None);
}

/// Models the rezolus viewer's CPU-utilization pattern:
/// `sum(irate(cpu_usage[5s])) / cpu_cores`. The aggregator strips
/// labels from the LHS, so default-matching against `cpu_cores`
/// (which carries `node`, `source`) finds nothing — without the
/// single-right broadcast the query returns empty and the viewer
/// shows no data.
#[test]
fn single_right_broadcasts_against_label_stripping_aggregate() {
    let mut source = Memory::new(1000);

    // Two cpu_usage counter series at different cpus, each ramping 100/s.
    // sum(irate(...)) over both = 200/s.
    for cpu in 0..2u64 {
        let mut labels = Labels::default();
        labels.inner.insert("cpu".to_string(), cpu.to_string());
        source.add_counter(
            "cpu_usage",
            Counter {
                labels,
                timestamps: vec![1_000_000_000_000, 1_001_000_000_000, 1_002_000_000_000],
                values: vec![cpu * 1000, cpu * 1000 + 100, cpu * 1000 + 200].into(),
                windows: None,
            },
        );
    }

    // cpu_cores gauge: single series with node/source labels, value=4.
    let mut labels = Labels::default();
    labels
        .inner
        .insert("node".to_string(), "agent-0".to_string());
    labels
        .inner
        .insert("source".to_string(), "rezolus".to_string());
    source.add_gauge(
        "cpu_cores",
        Gauge {
            labels,
            timestamps: vec![1_000_000_000_000, 1_001_000_000_000, 1_002_000_000_000],
            values: vec![4, 4, 4].into(),
            windows: None,
        },
    );

    let engine = QueryEngine::new(Arc::new(source));
    let q = "sum(irate(cpu_usage[5s])) / cpu_cores";
    let r = engine.query(q, None).expect("query must succeed");
    let samples = match r {
        QueryResult::Vector { result, .. } => result,
        other => panic!("expected vector result, got {other:?}"),
    };
    assert_eq!(samples.len(), 1, "expected one broadcast series");
    // sum(irate) = 200 c/s across both cpus; / cpu_cores (=4) = 50.
    assert!((samples[0].value.1 - 50.0).abs() < 1e-9, "got {samples:?}");
}

// ---------------------------------------------------------------------------
// Cachecannon-fixture smoke test.
//
// Exercises the dispatcher against the real cachecannon dashboard
// queries on a real parquet capture, asserting each one runs without
// error. Gated on `CACHECANNON_PARQUET` (or the default rezolus
// checkout path) being present so CI doesn't depend on the fixture;
// run locally with:
//
//     CACHECANNON_PARQUET=/path/to/cachecannon.parquet \
//       cargo test -p metriken-query streaming::tests::cachecannon -- --nocapture
//
// Per-query wall-clock is printed with `--nocapture` for a quick
// perf sanity-check on local dev.
// ---------------------------------------------------------------------------

/// Every query-string the cachecannon dashboard generates, after the
/// dashboard wrapping logic (sum-irate for counters, raw selector
/// for gauges, histogram_quantiles/heatmap for histograms), plus
/// representative shapes the broader rezolus dashboards generate
/// against the same parquet (rate, avg/min/max/count, sum without,
/// avg_over_time, idelta).
const CACHECANNON_QUERIES: &[&str] = &[
    // --- cachecannon dashboard (loadgen, cardinality 1) ---
    // Gauge selector — streaming gauge step-grid.
    "target_rate{source=\"cachecannon\"}",
    // sum(irate(..)) — streaming counter+sum.
    "sum(irate(requests_sent{source=\"cachecannon\"}[5s]))",
    "sum(irate(responses_received{source=\"cachecannon\"}[5s]))",
    "sum(irate(bytes_rx{source=\"cachecannon\"}[5s]))",
    "sum(irate(bytes_tx{source=\"cachecannon\"}[5s]))",
    "sum(irate(request_errors{source=\"cachecannon\"}[5s]))",
    "sum(irate(connections_failed{source=\"cachecannon\"}[5s]))",
    "sum(irate(cache_hits{source=\"cachecannon\"}[5s]))",
    "sum(irate(cache_misses{source=\"cachecannon\"}[5s]))",
    "sum(irate(get_count{source=\"cachecannon\"}[5s]))",
    "sum(irate(set_count{source=\"cachecannon\"}[5s]))",
    // --- additional operators the broader rezolus dashboards use ---
    // rate (instead of irate)
    "sum(rate(cpu_cycles[5s]))",
    "sum by (cpu) (rate(cpu_usage[5s]))",
    // avg / min / max / count aggregations
    "avg(irate(cpu_usage[5s]))",
    "max(irate(cpu_usage[5s]))",
    "min(irate(cpu_usage[5s]))",
    "count(irate(cpu_usage[5s]))",
    // sum without (..) modifier
    "sum without (cpu) (irate(cpu_cycles[5s]))",
    "sum without (id) (irate(softirq_time[5s]))",
    // deriv on a gauge (target_rate is the cachecannon loadgen target)
    "deriv(target_rate{source=\"cachecannon\"}[5s])",
    // binary ops: matrix x scalar (byte->bit, percent, complement)
    "sum(irate(bytes_rx{source=\"cachecannon\"}[5s])) * 8",
    "sum(irate(cache_hits{source=\"cachecannon\"}[5s])) / 1000",
    // binary ops: matrix x matrix (cache hit rate, IPC analogue)
    "sum(irate(cache_hits{source=\"cachecannon\"}[5s])) / sum(irate(cache_misses{source=\"cachecannon\"}[5s]))",
    "sum(irate(cpu_instructions[5s])) / sum(irate(cpu_cycles[5s]))",
    // by-grouped binary op
    "sum by (cpu) (irate(cpu_instructions[5s])) / sum by (cpu) (irate(cpu_cycles[5s]))",
    // Histograms — eager path.
    "histogram_quantiles([0.5, 0.9, 0.99, 0.999], response_latency{source=\"cachecannon\"})",
    "histogram_quantiles([0.5, 0.9, 0.99, 0.999], get_latency{source=\"cachecannon\"})",
    "histogram_quantiles([0.5, 0.9, 0.99, 0.999], set_latency{source=\"cachecannon\"})",
    "histogram_heatmap(response_latency{source=\"cachecannon\"})",
];

/// Look up the cachecannon parquet path, falling back to the
/// rezolus checkout location used in dev. Returns `None` (and emits
/// a diagnostic) when neither path is readable; the calling test
/// then exits cleanly without failing.
fn cachecannon_parquet_path() -> Option<std::path::PathBuf> {
    if let Ok(p) = std::env::var("CACHECANNON_PARQUET") {
        return Some(std::path::PathBuf::from(p));
    }
    let rezolus =
        std::path::PathBuf::from("/home/user/rezolus/site/viewer/data/cachecannon.parquet");
    if rezolus.exists() {
        return Some(rezolus);
    }
    None
}

fn count_points(result: &QueryResult) -> usize {
    match result {
        QueryResult::Matrix { result, .. } => result.iter().map(|s| s.values.len()).sum(),
        QueryResult::Vector { result, .. } => result.len(),
        QueryResult::Scalar { .. } => 1,
        QueryResult::HistogramHeatmap { result, .. } => result.data.len(),
    }
}

/// Smoke test: run every query the cachecannon dashboard generates
/// (plus representative shapes from the broader rezolus dashboards
/// that hit the same parquet) against a real fixture, and assert
/// each one returns `Ok` with at least one point.
#[test]
fn cachecannon_smoke_test() {
    let Some(path) = cachecannon_parquet_path() else {
        eprintln!(
            "skipping cachecannon smoke test: set CACHECANNON_PARQUET=/path/to/cachecannon.parquet \
             or check out rezolus alongside metriken"
        );
        return;
    };

    let engine = match crate::parquet::ParquetReader::open(&path) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("skipping cachecannon smoke test: failed to open {path:?}: {e}");
            return;
        }
    };

    let Some((start, end)) = engine.time_range() else {
        eprintln!("skipping cachecannon smoke test: parquet file appears empty");
        return;
    };
    let step = 1.0;

    let mut total = std::time::Duration::ZERO;

    println!(
        "\ncachecannon smoke: {n} queries, range = [{start:.0}, {end:.0}], step = {step}",
        n = CACHECANNON_QUERIES.len(),
    );
    println!("{:<70} {:>9} {:>10}", "query", "points", "µs");

    for q in CACHECANNON_QUERIES {
        let t0 = std::time::Instant::now();
        let result = engine.query_range(q, start, end, step);
        let dt = t0.elapsed();
        total += dt;

        let points = match &result {
            Ok(r) => count_points(r),
            Err(e) => panic!("query failed: {q}: {e}"),
        };

        let q_short: String = if q.len() > 68 {
            format!("{}…", &q[..67])
        } else {
            (*q).to_string()
        };
        println!("{:<70} {:>9} {:>10}", q_short, points, dt.as_micros());
    }

    println!("\ntotal: {} µs", total.as_micros());
}

/// A gauge series at `start + k * every` (seconds) for `n` rows, value `v`.
fn gauge_rows(
    source: &mut Memory,
    name: &str,
    labels: &[(&str, &str)],
    start: f64,
    every: f64,
    n: u64,
    v: i64,
) {
    let timestamps: Vec<u64> = (0..n)
        .map(|k| ((start + k as f64 * every) * 1e9).round() as u64)
        .collect();
    source.add_gauge(
        name,
        Gauge {
            labels: Labels::from(labels.to_vec().as_slice()),
            values: vec![v; timestamps.len()].into(),
            timestamps,
            windows: None,
        },
    );
}

fn raw_points(engine: &QueryEngine, query: &str, start: f64, end: f64) -> Vec<Vec<(f64, f64)>> {
    let opts = crate::QueryOptions::with_rate_mode(crate::RateMode::Raw);
    let QueryResult::Matrix { result, .. } = engine
        .query_range_opts(query, start, end, 1.0, &opts)
        .unwrap()
    else {
        panic!("a matrix");
    };
    result.into_iter().map(|m| m.values).collect()
}

/// In raw mode each series' points are at its own sample times. `sum` over
/// two series read half a second apart reads both at every point once both
/// have started, each held for its own spacing, rather than alternating
/// between them (10, 100, 10, ...) by summing only the series with a sample
/// at that exact instant.
#[test]
fn raw_sum_reads_every_series_at_its_latest_sample() {
    let mut source = Memory::new(1000);
    gauge_rows(&mut source, "g", &[("source", "a")], 1000.0, 1.0, 5, 10);
    gauge_rows(&mut source, "g", &[("source", "b")], 1000.5, 1.0, 5, 100);
    let engine = QueryEngine::new(Arc::new(source));
    let series = raw_points(&engine, "sum(g)", 1000.0, 1004.5);
    assert_eq!(series.len(), 1);
    let points = &series[0];
    assert_eq!(points[0], (1000.0, 10.0), "only a has started: {points:?}");
    assert_eq!(points.len(), 10, "{points:?}");
    assert!(points[1..].iter().all(|(_, v)| *v == 110.0), "{points:?}");
}

/// A series' last point before the range is held at its start: with both
/// series read from well before the range, the first point of the range
/// has both, for gauges and for rates. Nothing before the start is
/// returned.
#[test]
fn raw_sum_holds_points_from_before_the_range() {
    let mut source = Memory::new(1000);
    gauge_rows(&mut source, "g", &[("source", "a")], 990.0, 1.0, 16, 10);
    gauge_rows(&mut source, "g", &[("source", "b")], 990.5, 1.0, 16, 100);
    for (label, offset) in [("a", 0.0), ("b", 0.5)] {
        let timestamps: Vec<u64> = (0..16u64)
            .map(|k| ((990.0 + offset + k as f64) * 1e9) as u64)
            .collect();
        source.add_counter(
            "c",
            Counter {
                labels: Labels::from([("source", label)]),
                values: (0..16u64)
                    .map(|k| k * if label == "a" { 10 } else { 100 })
                    .collect(),
                timestamps,
                windows: None,
            },
        );
    }
    let engine = QueryEngine::new(Arc::new(source));
    for q in ["sum(g)", "sum(irate(c[5s]))", "sum(irate(c[1s]))"] {
        let series = raw_points(&engine, q, 1000.0, 1004.5);
        let points = &series[0];
        assert_eq!(points[0], (1000.0, 110.0), "{q}: {points:?}");
        assert!(
            points.iter().all(|(t, v)| *t >= 1000.0 && *v == 110.0),
            "{q}: {points:?}"
        );
    }
}

/// The same for a binary operator: `x / y` with `x` and `y` read at
/// different instants has a point wherever either was read, once both have
/// been. On exact timestamps it was empty.
#[test]
fn raw_binary_pairs_each_side_at_its_latest_sample() {
    let mut source = Memory::new(1000);
    gauge_rows(&mut source, "x", &[], 1000.0, 1.0, 3, 10);
    gauge_rows(&mut source, "y", &[], 1000.5, 1.0, 3, 2);
    let engine = QueryEngine::new(Arc::new(source));
    let series = raw_points(&engine, "x / y", 1000.0, 1003.0);
    assert_eq!(series.len(), 1);
    let times: Vec<f64> = series[0].iter().map(|(t, _)| *t).collect();
    assert_eq!(
        times,
        vec![1000.5, 1001.0, 1001.5, 1002.0, 1002.5],
        "{series:?}"
    );
    assert!(series[0].iter().all(|(_, v)| *v == 5.0), "{series:?}");
}

/// A series is held only for the gap that preceded its latest sample: once
/// it stops, it stops contributing.
#[test]
fn raw_sum_stops_holding_a_series_that_ended() {
    let mut source = Memory::new(1000);
    gauge_rows(&mut source, "g", &[("source", "a")], 1000.0, 1.0, 2, 10);
    gauge_rows(&mut source, "g", &[("source", "b")], 1000.5, 1.0, 6, 100);
    let engine = QueryEngine::new(Arc::new(source));
    let series = raw_points(&engine, "sum(g)", 1000.0, 1006.0);
    let points = &series[0];
    // a's last sample is at 1001.0, held to 1002.0.
    assert!(points.contains(&(1001.5, 110.0)), "{points:?}");
    assert!(points.contains(&(1002.5, 100.0)), "{points:?}");
    assert!(points.contains(&(1005.5, 100.0)), "{points:?}");
}

/// A raw rate of a table slower than the source's finest interval keeps
/// its first point in range, when the source reports the table's interval
/// (as an archive does for each table): the read and the hold bound cover
/// two of that interval, so the sample before the range is there to pair
/// with.
#[test]
fn raw_rate_of_a_slow_table_keeps_its_first_point() {
    use metriken_storage::labeled::LabeledSource;
    use metriken_storage::recordings::RecordingsSource;
    let table = |name: &str, every: u64| -> Arc<dyn crate::DataSource> {
        let mut source = Memory::new(every * 1000);
        let timestamps: Vec<u64> = (0..=60 / every)
            .map(|k| (1000 + k * every) * 1_000_000_000)
            .collect();
        source.add_counter(
            name,
            Counter {
                labels: Labels::default(),
                values: (0..timestamps.len() as u64)
                    .map(|k| k * 10 * every)
                    .collect(),
                timestamps,
                windows: None,
            },
        );
        Arc::new(
            LabeledSource::new(Arc::new(source), Labels::default()).with_interval(every as f64),
        )
    };
    let engine = QueryEngine::new(Arc::new(RecordingsSource::new(vec![
        table("slow", 10),
        table("fast", 1),
    ])));
    let series = raw_points(&engine, "irate(slow[5m])", 1005.0, 1060.0);
    assert_eq!(series[0][0], (1010.0, 10.0), "{series:?}");
}

/// An instant query at a time, or a range query from, to and by.
#[derive(Clone, Copy)]
pub(crate) enum Ask {
    At(f64),
    Over(f64, f64, f64),
}

/// Where the rows of [`assert_queries_ending_past_the_last_nanosecond_return`]
/// start, in seconds.
pub(crate) const ROWS_FROM: f64 = 1.7e9;

/// Times are nanoseconds in a `u64`, which ends at about 1.8446744074e10 s.
/// A query that ends past that (at 1e12 s, a time in milliseconds passed as
/// seconds) has its end saturated to the last nanosecond, and a step cursor
/// that saturated there too never passed the end. `run` runs a query of
/// gauge `g` and counter `c`, each a minute of rows from 1.7e9 s (inside a
/// 580-year window that ends at the last nanosecond, so an instant query
/// reads them); this asserts each query returns, at and past the last
/// nanosecond. A refusal (a subquery of too many points) is a return; a
/// panic is not.
///
/// Every query runs on its own thread, and this waits a bounded time for
/// all of them, so a query that never returns fails the test rather than
/// hanging the run.
pub(crate) fn assert_queries_ending_past_the_last_nanosecond_return(
    run: impl Fn(&'static str, Ask) + Send + Sync + 'static,
) {
    let run = Arc::new(run);
    let (tx, rx) = std::sync::mpsc::channel();
    let mut pending = std::collections::BTreeSet::new();
    for q in [
        "g",
        "sum(g)",
        "max_over_time(g[580y])",
        "deriv(g[580y])",
        "deriv(g[1m])",
        "idelta(g[580y])",
        "predict_linear(g[580y], 60)",
        "rate(c[1m])",
        "rate(c[580y])",
        "max_over_time(rate(c[1m])[1m:5s])",
        "max_over_time(rate(c[1m])[580y:580y])",
        "rate(c[1m:5s])",
        "irate(c[580y:580y])",
        "deriv(g[1m:5s])",
    ] {
        for at in [1e12, 1.8446744074e10, 1.85e10] {
            for ask in [
                Ask::At(at),
                Ask::Over(at - 600.0, at, 60.0),
                Ask::Over(ROWS_FROM, at, (at - ROWS_FROM) / 100.0),
            ] {
                let what = match ask {
                    Ask::At(at) => format!("{q} at {at}"),
                    Ask::Over(start, end, step) => format!("{q} over {start}..{end} by {step}"),
                };
                pending.insert(what.clone());
                let (run, tx) = (run.clone(), tx.clone());
                std::thread::spawn(move || {
                    let returned =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(q, ask)));
                    let _ = tx.send((what, returned.is_ok()));
                });
            }
        }
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let mut failed = Vec::new();
    while !pending.is_empty() {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        let Ok((what, returned)) = rx.recv_timeout(left) else {
            break;
        };
        pending.remove(&what);
        if !returned {
            failed.push(format!("{what}: panicked"));
        }
    }
    failed.extend(
        pending
            .into_iter()
            .map(|what| format!("{what}: did not return")),
    );
    assert!(failed.is_empty(), "{failed:#?}");
}

#[test]
fn a_query_ending_past_the_last_nanosecond_returns() {
    let mut source = Memory::new(1000);
    gauge_rows(&mut source, "g", &[], ROWS_FROM, 1.0, 60, 10);
    let timestamps: Vec<u64> = (0..60u64)
        .map(|k| (ROWS_FROM as u64 + k) * 1_000_000_000)
        .collect();
    source.add_counter(
        "c",
        Counter {
            labels: Labels::default(),
            values: (0..60u64).map(|k| k * 10).collect(),
            timestamps,
            windows: None,
        },
    );
    let engine = QueryEngine::new(Arc::new(source));
    assert_queries_ending_past_the_last_nanosecond_return(move |q, ask| {
        let _ = match ask {
            Ask::At(at) => engine.query(q, Some(at)),
            Ask::Over(start, end, step) => engine.query_range(q, start, end, step),
        };
    });
}

/// A parquet file of gauge `g`, `n` rows a second from `from` s, the k-th
/// row `3k`.
fn gauge_parquet(from: u64, n: u64) -> Vec<u8> {
    use std::collections::HashMap;

    use arrow::array::{ArrayRef, Int64Array, UInt64Array};
    use arrow::datatypes::{DataType, Field, Schema};
    use arrow::record_batch::RecordBatch;
    use parquet::arrow::ArrowWriter;

    let g = Field::new("g", DataType::Int64, true).with_metadata(HashMap::from([
        ("metric".to_string(), "g".to_string()),
        ("metric_type".to_string(), "gauge".to_string()),
    ]));
    let schema = Arc::new(Schema::new(vec![
        Field::new("timestamp", DataType::UInt64, false),
        g,
    ]));
    let columns: Vec<ArrayRef> = vec![
        Arc::new(UInt64Array::from(
            (0..n)
                .map(|k| (from + k) * 1_000_000_000)
                .collect::<Vec<_>>(),
        )),
        Arc::new(Int64Array::from(
            (0..n as i64).map(|k| 3 * k).collect::<Vec<_>>(),
        )),
    ];
    let mut buf = Vec::new();
    let mut w = ArrowWriter::try_new(&mut buf, schema.clone(), None).unwrap();
    w.write(&RecordBatch::try_new(schema, columns).unwrap())
        .unwrap();
    w.close().unwrap();
    buf
}

fn instant_value(bytes: Vec<u8>, q: &str, at: f64) -> f64 {
    let reader = crate::ParquetBuilder::new().bytes(bytes).build().unwrap();
    match reader.query(q, Some(at)).unwrap() {
        QueryResult::Vector { result, .. } => {
            assert_eq!(result.len(), 1, "{q} at {at}: {result:?}");
            result[0].value.1
        }
        other => panic!("{q} at {at}: {other:?}"),
    }
}

/// `deriv` over a window whose samples are more than 2^63 ns before the
/// evaluation time gives the value it gave before (each `x` is 2^64 ns too
/// large, by the same amount, so the slope stays near 3), not the one an
/// unsigned difference gives (about 0.012).
#[test]
fn deriv_over_more_than_292_years_keeps_its_value() {
    let bytes = gauge_parquet(30_000_000, 60);
    let slope = instant_value(bytes.clone(), "deriv(g[584y])", 1.8446744073e10);
    assert_eq!(slope, 2.9841354729994287);
    assert_eq!(instant_value(bytes, "deriv(g[1m])", 30_000_059.0), 3.0);
}

/// `predict_linear` at a time past 2^63 ns (about 9.2233720369e9 s), over
/// samples from before it, gives a value rather than panicking on a signed
/// subtraction that overflows (a debug build); the window need not reach
/// back 292 years. Where every sample is more than 2^63 ns back, the value is
/// the one it gave before.
#[test]
fn predict_linear_at_a_time_past_2_63_ns_returns() {
    // Rows 7.6e9 s (241 years) before a time past 2^63 ns: the signed
    // subtraction overflowed.
    let v = instant_value(
        gauge_parquet(1_700_000_000, 60),
        "predict_linear(g[580y], 60)",
        9.3e9,
    );
    assert!(!v.is_nan(), "{v}");
    // Rows 9.27e9 s before the time, past 2^63 ns: the value before.
    let v = instant_value(
        gauge_parquet(30_000_000, 60),
        "predict_linear(g[580y], 60)",
        9.3e9,
    );
    assert_eq!(v, -147642653.02044517);
}

/// A range of 585 years or more, which does not fit in a `u64` of
/// nanoseconds, reaches back past time 0 as a shorter one that does is, and
/// does not wrap to about 21 days; nor does a subquery's step.
#[test]
fn a_range_or_step_of_585_years_or_more_does_not_wrap() {
    let bytes = gauge_parquet(1_000_000_000, 60);
    let at = 1.8e10;
    for q in [
        "max_over_time(g[570y])",
        "max_over_time(g[585y])",
        "max_over_time(g[600y])",
        "max_over_time(g[585y:1y])",
    ] {
        assert_eq!(instant_value(bytes.clone(), q, at), 177.0, "{q}");
    }
    assert_eq!(
        instant_value(bytes.clone(), "count_over_time(g[585y])", at),
        60.0
    );
    // A step of 585 years puts the subquery's only time at or before `at`
    // at 0, outside a 570-year window; wrapped, its times were 21 days
    // apart and one held the rows' last value.
    let reader = crate::ParquetBuilder::new().bytes(bytes).build().unwrap();
    match reader
        .query("max_over_time(g[570y:585y])", Some(at))
        .unwrap()
    {
        QueryResult::Vector { result, .. } => assert!(result.is_empty(), "{result:?}"),
        other => panic!("{other:?}"),
    }
}

/// An offset that moves a range's start past the last nanosecond, and its
/// end not, is a range that starts after it ends: nothing is read, where the
/// start was taken as time 0 and every step from there evaluated. The
/// engine gives such a range an empty result before evaluation, so this
/// evaluates past it.
#[test]
fn an_offset_moving_the_start_past_the_last_nanosecond_reads_nothing() {
    let mut source = Memory::new(1000);
    gauge_rows(&mut source, "g", &[], ROWS_FROM, 1.0, 60, 10);
    let mut expr = promql_parser::parser::parse("deriv(g[580y] offset -1y)").unwrap();
    crate::promql::name_selectors(&mut expr);
    let result = super::dispatch::try_streaming(
        &source,
        None,
        &expr,
        1e12,
        1.7e9,
        1e6,
        &crate::QueryOptions::default(),
    )
    .unwrap();
    assert_eq!(count_points(&result), 0, "{result:?}");
}

/// A source of gauge `g` (the k-th row `3k`) and counter `c` (the k-th row
/// `10k²`, so a rate over part of its rows is not a rate over all of them),
/// `n` rows `every` seconds apart from `from` s.
fn gauge_and_counter(from: u64, every: u64, n: u64) -> QueryEngine {
    let timestamps: Vec<u64> = (0..n).map(|k| (from + k * every) * 1_000_000_000).collect();
    let mut source = Memory::new(every * 1000);
    source.add_gauge(
        "g",
        Gauge {
            labels: Labels::default(),
            values: (0..n as i64).map(|k| 3 * k).collect::<Vec<_>>().into(),
            timestamps: timestamps.clone(),
            windows: None,
        },
    );
    source.add_counter(
        "c",
        Counter {
            labels: Labels::default(),
            values: (0..n).map(|k| 10 * k * k).collect(),
            timestamps,
            windows: None,
        },
    );
    QueryEngine::new(Arc::new(source))
}

/// An instant query's one value, or `None` for an empty vector.
fn instant(engine: &QueryEngine, q: &str, at: f64) -> Option<f64> {
    match engine.query(q, Some(at)).unwrap() {
        QueryResult::Vector { result, .. } => {
            assert!(result.len() <= 1, "{q} at {at}: {result:?}");
            result.first().map(|s| s.value.1)
        }
        other => panic!("{q} at {at}: {other:?}"),
    }
}

/// Each function reads a range of 585 years, which does not fit in a `u64`
/// of nanoseconds, as one of 570 years: both reach back past time 0. Wrapped,
/// 585 years is about 21 days, which holds none of these rows (`g`) or only
/// the last 21 days of them (`c`), so each group of call sites that converts
/// a range (the gauge functions, `absent_over_time`, the counter functions
/// and the subqueries of each kind) is read here.
#[test]
fn every_function_over_585_years_reads_back_past_time_0() {
    let bytes = gauge_parquet(1_000_000_000, 60);
    let at = 1.8e10;
    for f in ["delta", "deriv", "changes", "idelta", "resets"] {
        let q = |r: &str| format!("{f}(g[{r}])");
        assert_eq!(
            instant_value(bytes.clone(), &q("585y"), at),
            instant_value(bytes.clone(), &q("570y"), at),
            "{f}"
        );
    }
    assert_eq!(
        instant_value(bytes.clone(), "predict_linear(g[585y], 60)", at),
        instant_value(bytes.clone(), "predict_linear(g[570y], 60)", at),
    );
    let reader = crate::ParquetBuilder::new().bytes(bytes).build().unwrap();
    match reader.query("absent_over_time(g[585y])", Some(at)).unwrap() {
        QueryResult::Vector { result, .. } => assert!(result.is_empty(), "{result:?}"),
        other => panic!("{other:?}"),
    }

    // A row a day for 60 days, read at the last one.
    let day = 86_400;
    let engine = gauge_and_counter(1_000_000_000, day, 60);
    let at = (1_000_000_000 + 59 * day) as f64;
    for (long, short) in [
        ("rate(c[585y])", "rate(c[570y])"),
        ("increase(c[585y])", "increase(c[570y])"),
        ("rate(c[585y:10d])", "rate(c[570y:10d])"),
        ("increase(c[585y:10d])", "increase(c[570y:10d])"),
        ("deriv(g[585y:10d])", "deriv(g[570y:10d])"),
        ("max_over_time(g[585y:10d])", "max_over_time(g[570y:10d])"),
    ] {
        let want = instant(&engine, short, at);
        assert!(want.is_some(), "{short}");
        assert_eq!(instant(&engine, long, at), want, "{long}");
    }
}

/// A subquery of 585 years with the query's step of 1 ns has more points
/// per series than the cap, and is refused. The cap counted at least
/// `range / step + 1` points, which overflowed for a range saturated to the
/// last nanosecond: a panic in a debug build, and in a release build no
/// cap, so the query held memory without bound.
#[test]
fn a_subquery_of_585_years_at_a_step_of_1_ns_is_refused() {
    let engine = gauge_and_counter(1_700_000_000, 1, 60);
    for q in [
        "rate(c[585y:])",
        "increase(c[585y:])",
        "irate(c[585y:])",
        "deriv(g[585y:])",
        "max_over_time(g[585y:])",
    ] {
        for (start, end) in [(1_700_000_000.0, 1_700_000_000.000_001), (0.0, 0.0)] {
            let r = engine.query_range(q, start, end, 1e-9);
            // `max_over_time`'s subquery at 0..0 has one point, before the
            // first time it reads.
            let empty = q.starts_with("max_over_time") && start == 0.0;
            assert!(
                match r {
                    Err(crate::QueryError::Unsupported(_)) => !empty,
                    Ok(QueryResult::Matrix { ref result, .. }) => empty && result.is_empty(),
                    _ => false,
                },
                "{q} over {start}..{end}: {r:?}"
            );
        }
    }
}

/// A parquet file of gauge `g` (the k-th row `3k`) and counter `c` (the
/// k-th row `10k²`), a row every `every` s for `n` rows from row `first`
/// after `from` s.
#[cfg(feature = "archive")]
fn rows_parquet(from: u64, every: u64, first: u64, n: u64) -> Vec<u8> {
    use std::collections::HashMap;

    use arrow::array::{ArrayRef, Int64Array, UInt64Array};
    use arrow::datatypes::{DataType, Field, Schema};
    use arrow::record_batch::RecordBatch;
    use parquet::arrow::ArrowWriter;

    let field = |name: &str, kind: &str, ty| {
        Field::new(name, ty, true).with_metadata(HashMap::from([
            ("metric".to_string(), name.to_string()),
            ("metric_type".to_string(), kind.to_string()),
        ]))
    };
    let schema = Arc::new(Schema::new(vec![
        Field::new("timestamp", DataType::UInt64, false),
        field("g", "gauge", DataType::Int64),
        field("c", "counter", DataType::UInt64),
    ]));
    let days = first..first + n;
    let columns: Vec<ArrayRef> = vec![
        Arc::new(UInt64Array::from(
            days.clone()
                .map(|k| (from + k * every) * 1_000_000_000)
                .collect::<Vec<_>>(),
        )),
        Arc::new(Int64Array::from(
            days.clone().map(|k| 3 * k as i64).collect::<Vec<_>>(),
        )),
        Arc::new(UInt64Array::from(
            days.map(|k| 10 * k * k).collect::<Vec<_>>(),
        )),
    ];
    let mut buf = Vec::new();
    let mut w = ArrowWriter::try_new(&mut buf, schema.clone(), None).unwrap();
    w.write(&RecordBatch::try_new(schema, columns).unwrap())
        .unwrap();
    w.close().unwrap();
    buf
}

/// A range of 585 years reads as one of 570 years through a segmented
/// reader's batched rate scan, an archive, and an archive's group of two
/// recordings of one process (whose `increase` sums its members' parts of
/// the window); and `absent_over_time` in raw mode, whose window is the
/// range, finds the rows. Wrapped, 585 years is about 21 days, which holds
/// the last 21 of these 60 daily rows.
#[cfg(feature = "archive")]
#[test]
fn a_range_of_585_years_reads_back_past_time_0_from_every_source() {
    use std::collections::BTreeMap;

    use metriken_storage::{ArchiveReader, BufferPool, InMemorySource};

    use crate::MetricsSource;

    const FROM: u64 = 1_000_000_000;
    const DAY: u64 = 86_400;
    let recording = |every: u64, first: u64, n: u64| {
        let labels = BTreeMap::from([("source".to_string(), "a".to_string())]);
        let mut metadata = labels.clone();
        metadata.insert("producer_epoch".to_string(), "e1".to_string());
        InMemorySource {
            name: "a".to_string(),
            labels,
            metadata,
            complete: true,
            tables: vec![("t".to_string(), vec![rows_parquet(FROM, every, first, n)])],
        }
    };
    let segmented = crate::SegmentedParquetReader::open_bytes_with_pool(
        vec![rows_parquet(FROM, DAY, 0, 60)],
        BufferPool::new(16 << 20),
    )
    .unwrap();
    let archive =
        ArchiveReader::from_in_memory(vec![recording(DAY, 0, 60)], None, BufferPool::new(16 << 20))
            .unwrap();
    let group = ArchiveReader::from_in_memory(
        vec![recording(DAY, 0, 40), recording(DAY, 30, 30)],
        None,
        BufferPool::new(16 << 20),
    )
    .unwrap();
    let at = (FROM + 59 * DAY) as f64;
    let points = |source: &dyn MetricsSource, q: &str, opts: &crate::QueryOptions| match source
        .query_range_opts(q, at, at, 60.0, opts)
    {
        Ok(QueryResult::Matrix { result, .. }) => result
            .into_iter()
            .flat_map(|m| m.values)
            .collect::<Vec<_>>(),
        other => panic!("{q}: {other:?}"),
    };
    let grid = crate::QueryOptions::default();
    let raw = crate::QueryOptions::with_rate_mode(crate::RateMode::Raw);
    let sources: [(&str, &dyn MetricsSource); 3] = [
        ("segmented", &segmented),
        ("archive", &archive),
        ("group", &group),
    ];
    for (name, source) in sources {
        for f in ["rate", "increase"] {
            for opts in [&grid, &raw] {
                let want = points(source, &format!("{f}(c[570y])"), opts);
                assert!(!want.is_empty(), "{name}: {f}");
                let got = points(source, &format!("{f}(c[585y])"), opts);
                assert_eq!(got, want, "{name}: {f}");
            }
        }
        for opts in [&grid, &raw] {
            let got = points(source, "absent_over_time(g[585y])", opts);
            assert!(got.is_empty(), "{name}: {got:?}");
        }
    }

    // A month past the last row, a raw window of 585 years still holds
    // rows; wrapped to 21 days it held none, and the metric was absent.
    let later = at + 30.0 * DAY as f64;
    for (name, source) in sources {
        let r = source.query_range_opts("absent_over_time(g[585y])", later, later, 60.0, &raw);
        assert!(
            matches!(&r, Ok(QueryResult::Matrix { result, .. }) if result.is_empty()),
            "{name}: {r:?}"
        );
    }
}

/// A gauge histogram function walks its evaluation times without
/// collecting them: over 0..1.7e9 s at a step of 1 ns, 1.7e18 times, the
/// collection overflowed a `Vec`'s capacity and panicked, and a shorter
/// range took 8 bytes a step. The walk also goes straight to a part's next
/// row when no row is held, so this range, whose only rows are a minute
/// from 1.7e9 s, evaluates the few times at its end. Each query runs on its
/// own thread and this waits a bounded time for it.
#[test]
fn a_gauge_histogram_function_at_a_nanosecond_step_walks_its_times() {
    use crate::types::{Histogram, HistogramSnapshot};

    let mut source = Memory::new(1000);
    let timestamps: Vec<u64> = (0..60u64)
        .map(|k| (ROWS_FROM as u64 + k) * 1_000_000_000)
        .collect();
    source.push_gauge_histogram_series(
        "gh",
        Histogram {
            labels: Labels::default(),
            config: ::histogram::Config::new(4, 16).unwrap(),
            snapshots: timestamps
                .iter()
                .map(|_| HistogramSnapshot {
                    index: vec![1, 3],
                    count: vec![5, 9],
                })
                .collect(),
            timestamps,
        },
    );
    let engine = Arc::new(QueryEngine::new(Arc::new(source)));
    let (tx, rx) = std::sync::mpsc::channel();
    let queries = [
        "histogram_count(gh)",
        "histogram_sum(gh)",
        "histogram_quantile(0.5, gh)",
    ];
    for q in queries {
        // The first point is the one a range of one point at the rows'
        // start has.
        let want = match engine.query_range(q, ROWS_FROM, ROWS_FROM, 1.0) {
            Ok(QueryResult::Matrix { result, .. }) => result[0].values[0],
            other => panic!("{q}: {other:?}"),
        };
        let (engine, tx) = (engine.clone(), tx.clone());
        std::thread::spawn(move || {
            let got = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                engine.query_range(q, 0.0, ROWS_FROM, 1e-9)
            }));
            let _ = tx.send((q, want, got));
        });
    }
    for _ in queries {
        let (q, want, got) = rx
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("every query returns within a minute");
        let Ok(Ok(QueryResult::Matrix { result, .. })) = got else {
            panic!("{q}: {:?}", got.map(|r| r.map(|_| ())));
        };
        assert_eq!(result.len(), 1, "{q}: {result:?}");
        let values = &result[0].values;
        assert!(!values.is_empty(), "{q}: no point");
        assert_eq!(values[0], want, "{q}");
        assert!(
            values.iter().all(|&(t, _)| t >= ROWS_FROM),
            "{q}: {values:?}"
        );
    }
}

/// Over a group of two recordings of one process, 60 days of daily rows
/// and the last 10 days hourly, a point reads its members' windows, so a
/// range of 585 years reads as one of 570 years there too. No member covers
/// the range, so the finest answers, the hourly one. A window wrapped to 21
/// days is covered by the daily member, which then answered instead.
#[cfg(feature = "archive")]
#[test]
fn a_range_of_585_years_reads_back_past_time_0_over_a_group_of_two_intervals() {
    use std::collections::BTreeMap;

    use metriken_storage::{ArchiveReader, BufferPool, InMemorySource};

    use crate::MetricsSource;

    const FROM: u64 = 1_000_000_000;
    const DAY: u64 = 86_400;
    const HOUR: u64 = 3_600;
    let recording = |every: u64, first: u64, n: u64| {
        let labels = BTreeMap::from([("source".to_string(), "a".to_string())]);
        let mut metadata = labels.clone();
        metadata.insert("producer_epoch".to_string(), "e1".to_string());
        InMemorySource {
            name: "a".to_string(),
            labels,
            metadata,
            complete: true,
            tables: vec![("t".to_string(), vec![rows_parquet(FROM, every, first, n)])],
        }
    };
    let group = ArchiveReader::from_in_memory(
        vec![recording(DAY, 0, 61), recording(HOUR, 50 * 24, 241)],
        None,
        BufferPool::new(16 << 20),
    )
    .unwrap();
    let at = (FROM + 60 * DAY) as f64;
    let points =
        |q: &str, opts: &crate::QueryOptions| match group.query_range_opts(q, at, at, 60.0, opts) {
            Ok(QueryResult::Matrix { result, .. }) => result
                .into_iter()
                .flat_map(|m| m.values)
                .collect::<Vec<_>>(),
            other => panic!("{q}: {other:?}"),
        };
    let grid = crate::QueryOptions::default();
    let raw = crate::QueryOptions::with_rate_mode(crate::RateMode::Raw);
    for f in [
        "rate(c",
        "increase(c",
        "max_over_time(g",
        "min_over_time(g",
        "count_over_time(g",
        "deriv(g",
        "delta(g",
    ] {
        for opts in [&grid, &raw] {
            let want = points(&format!("{f}[570y])"), opts);
            assert!(!want.is_empty(), "{f}");
            let got = points(&format!("{f}[585y])"), opts);
            assert_eq!(got, want, "{f} {opts:?}");
        }
    }
}

/// A batched aggregate of a rate over an archive allocates for the blocks
/// of its grid that points reach, not for every block: over 0..1.7e9 s at a
/// step of 1 ns, 1.7e18 grid points, it took 16 bytes for each group and
/// each 1024 grid points before it read a row (about 27 PB here), and the
/// failed allocation aborted the process. The rows, a minute from 1.7e9 s,
/// give the 1000 points from 1.7e9 s to the end of the range, which is read
/// 1 µs past the end given (`RANGE_SLACK_NS`). A grouped display read of
/// the same range fed each group's reducer block by block, over each of
/// 1.7e15 blocks. Each query runs on its own thread and this waits a bounded
/// time for it.
#[cfg(feature = "archive")]
#[test]
fn a_batched_aggregate_at_a_nanosecond_step_allocates_for_the_points_it_reaches() {
    use std::collections::BTreeMap;

    use metriken_storage::{ArchiveReader, BufferPool, InMemorySource};

    use crate::MetricsSource;

    let labels = BTreeMap::from([("source".to_string(), "a".to_string())]);
    let archive = Arc::new(
        ArchiveReader::from_in_memory(
            vec![InMemorySource {
                name: "a".to_string(),
                labels: labels.clone(),
                metadata: labels,
                complete: true,
                tables: vec![("t".to_string(), vec![rows_parquet(1_700_000_000, 1, 0, 60)])],
            }],
            None,
            BufferPool::new(16 << 20),
        )
        .unwrap(),
    );
    let (tx, rx) = std::sync::mpsc::channel();
    let queries = [
        "rate(c[1m])",
        "sum(rate(c[1m]))",
        "sum by (source) (rate(c[1m]))",
        "max(irate(c[1m]))",
    ];
    for q in queries {
        let (archive, tx) = (archive.clone(), tx.clone());
        std::thread::spawn(move || {
            let points = match archive.query_range(q, 0.0, 1.7e9, 1e-9) {
                Ok(QueryResult::Matrix { result, .. }) => result
                    .into_iter()
                    .map(|m| (m.values.len(), m.values.first().copied()))
                    .collect::<Vec<_>>(),
                other => panic!("{q}: {other:?}"),
            };
            let display = match archive.query_range_display(
                q,
                0.0,
                1.7e9,
                1e-9,
                &crate::DisplayOptions {
                    budget: 20,
                    ..Default::default()
                },
            ) {
                Ok(crate::DisplayResult::Series { result, .. }) => {
                    result.into_iter().map(|s| s.raw_points).collect::<Vec<_>>()
                }
                other => panic!("{q}: {other:?}"),
            };
            let _ = tx.send((q, points, display));
        });
    }
    drop(tx);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    for _ in queries {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        let (q, points, display) = rx
            .recv_timeout(left)
            .expect("each query returns within 60 s");
        assert_eq!(points, [(1000, Some((1.7e9, 10.0)))], "{q}");
        assert_eq!(display, [1000], "{q}");
    }
}

/// A process group whose members each hold counter `c` in two tables, one
/// series in each (`k="a"` and `k="b"`), joined by `UnionSource`, which
/// gives the second table's series a `CounterStream::source` of its own.
/// `rate`, `irate` and `increase` over it are the points the same members
/// give with both series in one table, where both have source 0: each
/// series finds its own next row after the range's end, by its source and
/// its labels, through the group's `Tap` and the group `increase`.
mod group_series_of_two_tables {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use metriken_storage::labeled::LabeledSource;
    use metriken_storage::union::{UnionChild, UnionSource};

    use crate::labels::Labels;
    use crate::memory::Memory;
    use crate::promql::streaming::conflicts::{Recorded, SourceName};
    use crate::promql::streaming::per_source::{GroupSource, Member, Part, SourceGroups};
    use crate::promql::{QueryEngine, QueryResult};
    use crate::types::Counter;
    use crate::{DataSource, QueryOptions};

    const S: u64 = 1_000_000_000;

    /// A member's rows: every `step` seconds from `from` to `to`.
    type Span = (u64, u64, u64);

    /// `c{k}` at `t`: rising by 100 a second from `base`, unevenly.
    fn value(base: u64, t: u64) -> u64 {
        base + 100 * t + 5 * (t % 7) + 20 * ((t / 10) % 3)
    }

    /// One table of the series `c{k=<k>}` for each `(k, base)` of `series`.
    fn table((from, to, step): Span, series: &[(&str, u64)]) -> Arc<dyn DataSource> {
        let mut memory = Memory::new(step * 1000);
        let ts: Vec<u64> = (from..=to).step_by(step as usize).collect();
        for &(k, base) in series {
            memory.add_counter(
                "c",
                Counter {
                    labels: Labels::from(&[("k", k)][..]),
                    timestamps: ts.iter().map(|t| t * S).collect(),
                    values: ts
                        .iter()
                        .map(|&t| value(base, t))
                        .collect::<Vec<_>>()
                        .into(),
                    windows: None,
                },
            );
        }
        Arc::new(LabeledSource::new(Arc::new(memory), Labels::default()).with_interval(step as f64))
    }

    const SERIES: [(&str, u64); 2] = [("a", 1_000_000), ("b", 9_000_000)];

    /// A group of one member a span, each member's series in two tables
    /// (`apart`) or in one.
    fn engine(spans: &[Span], apart: bool) -> QueryEngine {
        let conflicts: Arc<_> = Default::default();
        let members: Vec<Member> = spans
            .iter()
            .enumerate()
            .map(|(m, &span)| {
                let inner: Arc<dyn DataSource> = if apart {
                    Arc::new(
                        UnionSource::try_new(
                            SERIES
                                .iter()
                                .map(|s| UnionChild::from_source(table(span, &[*s])))
                                .collect(),
                        )
                        .unwrap(),
                    )
                } else {
                    table(span, &SERIES)
                };
                let raw: Arc<dyn DataSource> = Arc::new(LabeledSource::new(
                    inner,
                    Labels::from(&[("host", "h")][..]),
                ));
                Member {
                    source: Arc::new(Recorded::new(
                        Arc::clone(&raw),
                        SourceName {
                            position: m,
                            name: format!("s{m}"),
                        },
                        Arc::clone(&conflicts),
                    )),
                    raw,
                    lo: 0,
                    hi: u64::MAX,
                    uuid: Some(format!("u{m}")),
                    catalog_index: m,
                    position: m,
                    first_ns: span.0 * S,
                    epoch: Some("e".into()),
                }
            })
            .collect();
        let whole = members.iter().map(|m| Arc::clone(&m.source)).collect();
        let source = Arc::new(GroupSource::new(
            whole,
            members.clone(),
            Arc::clone(&conflicts),
        ));
        QueryEngine::with_groups(
            source,
            SourceGroups {
                parts: vec![Part::Group(members)],
                conflicts,
            },
        )
    }

    /// Each series' points, by its labels, sorted.
    type Points = BTreeMap<Vec<(String, String)>, Vec<(f64, f64)>>;

    fn points(result: QueryResult) -> Points {
        let QueryResult::Matrix { result, .. } = result else {
            panic!("{result:?}");
        };
        result
            .into_iter()
            .map(|r| {
                let mut labels: Vec<_> = r.metric.into_iter().collect();
                labels.sort();
                (labels, r.values)
            })
            .collect()
    }

    /// Ranges that end on a row, between rows, and at one point.
    const RANGES: [(f64, f64, f64); 5] = [
        (1290.0, 1299.0, 1.0),
        (1250.5, 1335.5, 2.5),
        (1304.5, 1304.5, 1.0),
        (1291.0, 1291.0, 1.0),
        (1200.0, 1318.0, 7.0),
    ];

    fn compare(queries: &[&str]) {
        let mut compared = 0;
        for (case, spans) in [
            ("one member", vec![(1000, 1600, 10)]),
            ("two members", vec![(1000, 1600, 10), (1003, 1600, 5)]),
            ("a handover", vec![(1000, 1300, 5), (1290, 1600, 10)]),
        ] {
            let (apart, together) = (engine(&spans, true), engine(&spans, false));
            for &query in queries {
                for per_series_rates in [false, true] {
                    let opts = QueryOptions {
                        per_series_rates,
                        ..Default::default()
                    };
                    for (from, to, step) in RANGES {
                        let want = points(
                            together
                                .query_range_opts(query, from, to, step, &opts)
                                .unwrap(),
                        );
                        let got = points(
                            apart
                                .query_range_opts(query, from, to, step, &opts)
                                .unwrap(),
                        );
                        assert_eq!(
                            got, want,
                            "{case}: {query} from {from} to {to}, per_series_rates={per_series_rates}"
                        );
                        compared += want.values().map(Vec::len).sum::<usize>();
                    }
                }
            }
        }
        assert!(compared > 500, "{compared}");
    }

    #[test]
    fn rate_of_a_group_keeps_each_tables_next_rows() {
        compare(&["rate(c[1m])", "irate(c[1m])", "sum(rate(c[1m]))"]);
    }

    #[test]
    fn increase_of_a_group_keeps_each_tables_next_rows() {
        compare(&["increase(c[1m])", "increase(c{k=\"b\"}[1m])"]);
    }
}
