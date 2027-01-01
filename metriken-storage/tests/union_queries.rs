//! Queries over process groups (S1 to S9 of
//! `docs/journal/2026-10-19-recording-identity-and-views.md`), through the
//! entry points a consumer uses: `.dendro` fixtures written with
//! `ArchiveWriter` (copies sharing a uuid made with
//! `support::copy_keeping_uuids`, as dendro 0.7 and earlier wrote hindsight's
//! dumps and rezolus's `combine` beside their originals), opened through
//! `DendroCatalog` → `ArchiveReader::from_catalog` → `flatten`, and queried
//! as a `MetricsSource`. Each assertion runs on the batched rate path
//! (`QueryOptions::default()`), the per-series path
//! (`with_per_series_rates(true)`) and the display path at full resolution.
#![cfg(feature = "write")]

mod support;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::time::{Duration, SystemTime};

use dendro::archive::ArchiveMut;
use dendro::rewrite::CopySpec;
use dendro::seal::SealPolicy;
use metriken_exposition::{Counter, Gauge, Snapshot, SnapshotV2};
use metriken_query::{DisplayOptions, DisplayResult, MetricsSource, QueryOptions, QueryResult};
use metriken_storage::labeled::RECORDING_LABEL;
use metriken_storage::{ArchiveReader, ArchiveWriter, BufferPool, DendroCatalog, WriterConfig};

const MS: u64 = 1_000_000;
const S: u64 = 1_000 * MS;
const MIN: u64 = 60 * S;
/// 2023-11-14 22:13:20 UTC.
const BASE: u64 = 1_700_000_000 * S;

/// `hh:mm:ss` after `BASE` as a timestamp.
const fn at(h: u64, m: u64, s: u64) -> u64 {
    BASE + (h * 60 + m) * MIN + s * S
}

/// `BASE` plus `ms` milliseconds; the S9 fixtures' clock ("1000 s").
fn sec(ms: u64) -> u64 {
    BASE + ms * MS
}

fn rows(from: u64, to: u64, every: u64) -> Vec<u64> {
    (0..)
        .map(|k| from + k * every)
        .take_while(|t| *t <= to)
        .collect()
}

/// What a source reads at a row: counters and gauges by name, and the
/// width of each read's acquisition window, ending at the stamp.
struct Read {
    counters: Vec<(&'static str, u64)>,
    gauges: Vec<(&'static str, i64)>,
    /// Cumulative observations at 1000 and at 50,000.
    histograms: Vec<(&'static str, u64, u64)>,
    window: u64,
}

/// One source to write: labels, producer epochs (each with the `from_ts` it
/// starts at), row stamps, and what it reads at each.
struct Spec {
    labels: Vec<(&'static str, &'static str)>,
    epochs: Vec<(&'static str, u64)>,
    rows: Vec<u64>,
    read: Box<dyn Fn(u64) -> Read>,
}

fn spec(
    labels: &[(&'static str, &'static str)],
    epochs: &[(&'static str, u64)],
    rows: Vec<u64>,
    read: impl Fn(u64) -> Read + 'static,
) -> Spec {
    Spec {
        labels: labels.to_vec(),
        epochs: epochs.to_vec(),
        rows,
        read: Box::new(read),
    }
}

/// `cpu_cycles` growing 1000/s from `BASE`, read at the stamp, 1 ms
/// windows, a gauge `g` holding the row's second, and a histogram
/// `latency` observing 9 values of 1000 and one of 50,000 a second.
fn cycles(ts: u64) -> Read {
    let s = (ts - BASE) / S;
    Read {
        counters: vec![("cpu_cycles", (ts - BASE) / MS)],
        gauges: vec![("g", s as i64)],
        histograms: vec![("latency", 9 * s, s)],
        window: MS,
    }
}

fn snapshot(ts: u64, read: &Read) -> Snapshot {
    let meta = |name: &str| -> HashMap<String, String> {
        [("metric", name), ("sampler", "cpu")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    };
    let window = Some(metriken::Window::new(ts - read.window, ts));
    Snapshot::V2(SnapshotV2 {
        systemtime: SystemTime::UNIX_EPOCH + Duration::from_nanos(ts),
        duration: Duration::ZERO,
        metadata: HashMap::new(),
        counters: read
            .counters
            .iter()
            .map(|(n, v)| {
                // A name may carry one label: `cpu_cycles/cpu=1`.
                let (n, label) = n.split_once('/').map_or((*n, None), |(n, l)| (n, Some(l)));
                let mut m = meta(n);
                if let Some((k, v)) = label.and_then(|l| l.split_once('=')) {
                    m.insert(k.to_string(), v.to_string());
                }
                Counter::new(n.to_string(), *v, m).with_window(window)
            })
            .collect(),
        gauges: read
            .gauges
            .iter()
            .map(|(n, v)| Gauge::new(n.to_string(), *v, meta(n)).with_window(window))
            .collect(),
        histograms: read
            .histograms
            .iter()
            .map(|(n, low, high)| {
                let mut h = histogram::Histogram::new(4, 20).unwrap();
                h.add(1000, *low).unwrap();
                h.add(50_000, *high).unwrap();
                let mut m = meta(n);
                m.insert("grouping_power".to_string(), "4".to_string());
                m.insert("max_value_power".to_string(), "20".to_string());
                metriken_exposition::Histogram::new(n.to_string(), h, m).with_window(window)
            })
            .collect(),
        gauge_histograms: Vec::new(),
    })
}

/// Write `specs` as the sources of a new archive at `path`, each with a
/// fresh uuid, in segments of 50 rows.
fn write(path: &Path, specs: &[Spec]) {
    write_sealed(path, specs, 50);
}

/// `write` in segments of `max_rows` rows.
fn write_sealed(path: &Path, specs: &[Spec], max_rows: u64) {
    let config = WriterConfig {
        seal: SealPolicy {
            max_rows: max_rows as _,
            ..SealPolicy::default()
        },
        ..WriterConfig::default()
    };
    let mut writer = ArchiveWriter::create(path, config).unwrap();
    for spec in specs {
        let labels: BTreeMap<String, String> = spec
            .labels
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let mut metadata = BTreeMap::new();
        match spec.epochs.as_slice() {
            [] => {}
            [(epoch, _)] => {
                metadata.insert("producer_epoch".to_string(), epoch.to_string());
            }
            several => {
                let list: Vec<String> = several
                    .iter()
                    .map(|(e, from)| format!(r#"{{"epoch":"{e}","from_ts":{from}}}"#))
                    .collect();
                metadata.insert(
                    "producer_epochs".to_string(),
                    format!("[{}]", list.join(",")),
                );
                metadata.insert(
                    "producer_epoch".to_string(),
                    several.last().unwrap().0.to_string(),
                );
            }
        }
        let mut source = writer.add_source(labels, metadata, BASE).unwrap();
        for &ts in &spec.rows {
            let staged = source
                .stage(&snapshot(ts, &(spec.read)(ts)), ts, 0)
                .unwrap();
            writer.commit(vec![staged]).unwrap();
            source.maybe_seal().unwrap();
        }
        source.finalize((*spec.rows.last().unwrap(), 0)).unwrap();
    }
    writer.join().unwrap();
}

/// Copy every source of `from` into the archive at `into`, keeping each
/// uuid; `range` narrows the copy to rows in it (whole segments, as a hindsight dump).
fn copy(from: &Path, into: &Path, range: Option<(u64, u64)>) {
    let spec = match range {
        Some((start, end)) => CopySpec {
            start: start as i64,
            end: end as i64,
            ..CopySpec::everything()
        },
        None => CopySpec::everything(),
    };
    support::copy_keeping_uuids(from, into, &spec);
}

/// An archive at `into` holding a copy of each of `from` (with `range`).
fn combine(into: &Path, from: &[(&Path, Option<(u64, u64)>)]) {
    drop(ArchiveMut::create(into).unwrap());
    for (path, range) in from {
        copy(path, into, *range);
    }
}

fn open(path: &Path) -> ArchiveReader {
    let catalog = DendroCatalog::open(path).unwrap();
    let recordings =
        ArchiveReader::from_catalog(Box::new(catalog), None, BufferPool::new(64 << 20), None)
            .unwrap();
    ArchiveReader::flatten(recordings.into_iter().map(|(_, r)| r).collect(), None)
}

type Labels = BTreeMap<String, String>;

/// One result series: labels (no `__name__`), points `(t, v)`, and each
/// point's band.
#[derive(Debug, Clone, PartialEq)]
struct Series {
    labels: Labels,
    points: Vec<(f64, f64)>,
    bands: Vec<Option<(f64, f64)>>,
}

fn from_matrix(result: QueryResult) -> Vec<Series> {
    let QueryResult::Matrix { result, .. } = result else {
        panic!("not a matrix: {result:?}");
    };
    let mut out: Vec<Series> = result
        .into_iter()
        .map(|m| {
            let bands = m
                .bands
                .clone()
                .unwrap_or_else(|| vec![None; m.values.len()]);
            Series {
                labels: m
                    .metric
                    .into_iter()
                    .filter(|(k, _)| k != "__name__")
                    .collect(),
                points: m.values,
                bands,
            }
        })
        .collect();
    out.sort_by(|a, b| a.labels.cmp(&b.labels));
    out
}

/// The paths a range query can take: the batched rate path, the per-series
/// path, and the display path at full resolution (its median is the value).
#[derive(Clone, Copy, Debug)]
enum Path_ {
    Batched,
    PerSeries,
    Display,
}

const PATHS: [Path_; 3] = [Path_::Batched, Path_::PerSeries, Path_::Display];

fn range(
    reader: &ArchiveReader,
    query: &str,
    (start, end, step): (u64, u64, f64),
    path: Path_,
) -> Vec<Series> {
    let (start, end) = (start as f64 / 1e9, end as f64 / 1e9);
    let ctx = |e: metriken_query::QueryError| format!("{query} ({path:?}): {e}");
    match path {
        Path_::Batched => from_matrix(
            reader
                .query_range_opts(query, start, end, step, &QueryOptions::default())
                .unwrap_or_else(|e| panic!("{}", ctx(e))),
        ),
        Path_::PerSeries => from_matrix(
            reader
                .query_range_opts(
                    query,
                    start,
                    end,
                    step,
                    &QueryOptions::default().with_per_series_rates(true),
                )
                .unwrap_or_else(|e| panic!("{}", ctx(e))),
        ),
        Path_::Display => {
            let opts = DisplayOptions {
                budget: 0,
                ..DisplayOptions::default()
            };
            let result = reader
                .query_range_display_opts(query, start, end, step, &opts, &QueryOptions::default())
                .unwrap_or_else(|e| panic!("{}", ctx(e)));
            let DisplayResult::Series { result, .. } = result else {
                panic!("{query}: not series");
            };
            let mut out: Vec<Series> = result
                .into_iter()
                .map(|s| Series {
                    labels: s
                        .metric
                        .into_iter()
                        .filter(|(k, _)| k != "__name__")
                        .collect(),
                    points: s.points.iter().map(|p| (p.t, p.median)).collect(),
                    bands: s.points.iter().map(|p| p.unc_lo.zip(p.unc_hi)).collect(),
                })
                .collect();
            out.sort_by(|a, b| a.labels.cmp(&b.labels));
            out
        }
    }
}

/// `query`'s one series on every path, checked to agree in time and value.
fn one_series(reader: &ArchiveReader, query: &str, window: (u64, u64, f64)) -> Series {
    let mut first: Option<Series> = None;
    for path in PATHS {
        let got = range(reader, query, window, path);
        assert_eq!(got.len(), 1, "{query} ({path:?}): {:?}", labels_of(&got));
        let got = got.into_iter().next().unwrap();
        if let Some(f) = &first {
            assert_eq!(f.points.len(), got.points.len(), "{query} ({path:?})");
            for (a, b) in f.points.iter().zip(&got.points) {
                assert!(
                    (a.0 - b.0).abs() < 1e-9 && (a.1 - b.1).abs() <= 1e-9 * a.1.abs().max(1.0),
                    "{query} ({path:?}): {a:?} against {b:?}"
                );
            }
        } else {
            first = Some(got);
        }
    }
    first.unwrap()
}

fn labels_of(series: &[Series]) -> Vec<&Labels> {
    series.iter().map(|s| &s.labels).collect()
}

fn ns(t: f64) -> u64 {
    (t * 1e9).round() as u64
}

/// S1: an archive holding a source and its dendro copy answers
/// `sum(rate(cpu_cycles[1m]))` as the source alone does. Upstream it was
/// twice that.
#[test]
fn a_source_and_its_copy_count_once() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.dendro");
    write(
        &a,
        &[spec(
            &[("host", "a"), ("source", "rezolus")],
            &[("e", at(10, 0, 0))],
            rows(at(10, 0, 0), at(10, 10, 0), S),
            cycles,
        )],
    );
    let both = dir.path().join("both.dendro");
    combine(&both, &[(&a, None), (&a, None)]);
    let (alone, union) = (open(&a), open(&both));
    assert_eq!(union.sources().len(), 2);
    let window = (at(10, 2, 0), at(10, 8, 0), 1.0);
    for query in [
        "sum(rate(cpu_cycles[1m]))",
        "rate(cpu_cycles[1m])",
        "sum(irate(cpu_cycles[5s]))",
        "sum(g)",
    ] {
        let want = one_series(&alone, query, window);
        let got = one_series(&union, query, window);
        assert_eq!(got.labels, want.labels, "{query}");
        assert_eq!(got.points, want.points, "{query}");
    }
    let sum = one_series(&union, "sum(rate(cpu_cycles[1m]))", window);
    assert!(sum.points.iter().all(|p| (p.1 - 1000.0).abs() < 1e-6));
    // Histograms combine per source in their rows, so they count once too.
    for query in [
        "histogram_count(latency)",
        "histogram_count(latency, 10)",
        "histogram_quantiles([0.5, 0.99], latency)",
    ] {
        let want = from_matrix(
            alone
                .query_range(query, window.0 as f64 / 1e9, window.1 as f64 / 1e9, 1.0)
                .unwrap(),
        );
        let got = from_matrix(
            union
                .query_range(query, window.0 as f64 / 1e9, window.1 as f64 / 1e9, 1.0)
                .unwrap(),
        );
        assert_eq!(got, want, "{query}");
        assert!(!want.is_empty());
    }
    // Raw placement: each source's own rows, so the copy adds nothing.
    for query in ["rate(cpu_cycles[1m])", "irate(cpu_cycles[5s])", "g"] {
        let raw = QueryOptions::with_rate_mode(metriken_query::RateMode::Raw);
        let (s, e) = (window.0 as f64 / 1e9, window.1 as f64 / 1e9);
        let want = from_matrix(alone.query_range_opts(query, s, e, 1.0, &raw).unwrap());
        let got = from_matrix(union.query_range_opts(query, s, e, 1.0, &raw).unwrap());
        assert_eq!(got, want, "raw {query}");
    }
    // An instant query too.
    let QueryResult::Vector { result, .. } = union
        .query("sum(rate(cpu_cycles[1m]))", Some(at(10, 5, 0) as f64 / 1e9))
        .unwrap()
    else {
        panic!("not a vector");
    };
    assert_eq!(result.len(), 1);
    assert!((result[0].value.1 - 1000.0).abs() < 1e-6, "{result:?}");
}

/// S2: two copies with equal label sets are one series set: no
/// `__recording__`, one series per label set in a query and in the listing,
/// and `count` counts one copy's.
#[test]
fn copies_are_one_series_set() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.dendro");
    write(
        &a,
        &[spec(
            &[("host", "a"), ("source", "rezolus")],
            &[("e", at(10, 0, 0))],
            rows(at(10, 0, 0), at(10, 5, 0), S),
            cycles,
        )],
    );
    let both = dir.path().join("both.dendro");
    combine(&both, &[(&a, None), (&a, None)]);
    let (alone, union) = (open(&a), open(&both));
    let window = (at(10, 1, 0), at(10, 4, 0), 1.0);
    for query in ["count(rate(cpu_cycles[1m]))", "count(g)"] {
        assert_eq!(
            one_series(&union, query, window).points,
            one_series(&alone, query, window).points,
            "{query}"
        );
    }
    let series = range(&union, "rate(cpu_cycles[1m])", window, Path_::Batched);
    assert_eq!(series.len(), 1);
    assert!(!series[0].labels.contains_key(RECORDING_LABEL));
    for listing in [union.counter_labels("cpu_cycles"), union.gauge_labels("g")] {
        assert_eq!(listing.len(), 1, "{listing:?}");
        assert!(!listing[0].contains_key(RECORDING_LABEL));
    }
    assert_eq!(
        union.counter_labels("cpu_cycles"),
        alone.counter_labels("cpu_cycles")
    );
    // Each recording's series labels are the group's, without
    // `__recording__`.
    assert_eq!(union.read_groups().len(), 1);
}

/// Two processes recorded with equal labels (different epochs, so two
/// process groups) stay apart, as before, by `__recording__`.
#[test]
fn twins_of_two_processes_stay_apart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("twins.dendro");
    write(
        &path,
        &[
            spec(
                &[("host", "a")],
                &[("e1", at(10, 0, 0))],
                rows(at(10, 0, 0), at(10, 5, 0), S),
                cycles,
            ),
            spec(
                &[("host", "a")],
                &[("e2", at(10, 0, 0))],
                rows(at(10, 0, 0), at(10, 5, 0), S),
                cycles,
            ),
        ],
    );
    let reader = open(&path);
    let window = (at(10, 1, 0), at(10, 4, 0), 1.0);
    let series = range(&reader, "rate(cpu_cycles[1m])", window, Path_::Batched);
    assert_eq!(series.len(), 2);
    assert!(series
        .iter()
        .all(|s| s.labels.contains_key(RECORDING_LABEL)));
    let sum = one_series(&reader, "sum(rate(cpu_cycles[1m]))", window);
    assert!(sum.points.iter().all(|p| (p.1 - 2000.0).abs() < 1e-6));
}

/// Which source answered a point: the fine source reads with 1 ms windows,
/// the coarse one with 10 ms windows, so a `rate`'s band is ten times wider
/// from the coarse one.
fn band_width(s: &Series, i: usize) -> f64 {
    let (lo, hi) = s.bands[i].expect("a band");
    hi - lo
}

/// S3: a 1 s source over 10:00 to 10:10 and a 100 ms source over 10:04 to
/// 10:05; `rate(c[10s])` at a 100 ms step takes the 100 ms source's results
/// from 10:04:10 (the first point whose window starts at or after its first
/// row) to 10:05, and the 1 s source's elsewhere.
#[test]
fn the_finest_source_answers_where_it_covers_the_window() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s3.dendro");
    let read = |window: u64| {
        move |ts: u64| Read {
            counters: vec![("c", (ts - BASE) / MS)],
            gauges: Vec::new(),
            histograms: Vec::new(),
            window,
        }
    };
    write(
        &path,
        &[
            spec(
                &[("host", "a")],
                &[("e", at(10, 0, 0))],
                rows(at(10, 0, 0), at(10, 10, 0), S),
                read(10 * MS),
            ),
            spec(
                &[("host", "a")],
                &[("e", at(10, 0, 0))],
                rows(at(10, 4, 0), at(10, 5, 0), 100 * MS),
                read(MS),
            ),
        ],
    );
    let reader = open(&path);
    assert_eq!(reader.read_groups().len(), 1);
    let window = (at(10, 3, 0), at(10, 6, 0), 0.1);
    for path in [Path_::Batched, Path_::PerSeries] {
        let got = range(&reader, "rate(c[10s])", window, path);
        assert_eq!(got.len(), 1, "{path:?}");
        let s = &got[0];
        assert_eq!(s.points.len(), 1801, "{path:?}: one point per 100 ms");
        for (i, &(t, v)) in s.points.iter().enumerate() {
            assert!((v - 1000.0).abs() < 1e-6, "{path:?} at {t}: {v}");
            let fine = (at(10, 4, 10)..=at(10, 5, 0)).contains(&ns(t));
            let w = band_width(s, i);
            // 0.2 from the fine source, 2.0 from the coarse one.
            if fine {
                assert!(w < 1.0, "{path:?} at {t}: band {w}, want the fine source's");
            } else {
                assert!(
                    w > 1.0,
                    "{path:?} at {t}: band {w}, want the coarse source's"
                );
            }
        }
    }
}

/// S3 and S5: a 1 s source with one 5 s gap, beside its copy: the gap is a
/// hole (5 s against a 2 s threshold), so no point falls in it beyond one
/// interval past the last row, though the source alone gives a rate there.
#[test]
fn a_gap_in_every_member_is_a_hole() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.dendro");
    let mut stamps = rows(at(10, 0, 0), at(10, 1, 0), S);
    stamps.extend(rows(at(10, 1, 5), at(10, 2, 0), S));
    write(
        &a,
        &[spec(
            &[("host", "a")],
            &[("e", at(10, 0, 0))],
            stamps,
            cycles,
        )],
    );
    let both = dir.path().join("both.dendro");
    combine(&both, &[(&a, None), (&a, None)]);
    let window = (at(10, 0, 30), at(10, 1, 30), 1.0);
    let alone = range(&open(&a), "rate(cpu_cycles[10s])", window, Path_::Batched);
    let union = one_series(&open(&both), "rate(cpu_cycles[10s])", window);
    let inside = |t: f64| (at(10, 1, 2)..at(10, 1, 5)).contains(&ns(t));
    assert!(
        alone[0].points.iter().any(|p| inside(p.0)),
        "the source alone gives a rate inside the gap"
    );
    assert!(
        !union.points.iter().any(|p| inside(p.0)),
        "{:?}",
        union.points
    );
    // Outside the hole the union is the source.
    let outside: Vec<_> = alone[0]
        .points
        .iter()
        .copied()
        .filter(|p| !inside(p.0))
        .collect();
    assert_eq!(union.points, outside);
}

/// S9's interleaved fixture: a coarse source with rows every 1 s from 1000
/// to 1180 s, read 80 ms before its stamps, and a fine source with rows
/// every 100 ms from 1060.05 to 1119.95 s, read at its stamps, of one
/// process. `irate(c[5s])` at step 0.1 and `rate(c[10s])` read 1000/s within
/// 1e-3 everywhere, junctions included.
fn s9_fixture(dir: &Path) -> std::path::PathBuf {
    let path = dir.join("s9.dendro");
    // The true counters: `c` 1000/s; `c2` 1000/s, 3000/s from 1060 to
    // 1120 s, then 1000/s (both in ms since BASE, so every read is an
    // integer).
    fn c2(ms: u64) -> u64 {
        let (a, b) = (1_060_000, 1_120_000);
        if ms <= a {
            ms
        } else if ms <= b {
            a + 3 * (ms - a)
        } else {
            a + 3 * (b - a) + (ms - b)
        }
    }
    let read = |stale_ms: u64| {
        move |ts: u64| {
            let ms = (ts - BASE) / MS - stale_ms;
            Read {
                counters: vec![("c", ms), ("c2", c2(ms))],
                gauges: Vec::new(),
                histograms: Vec::new(),
                window: MS,
            }
        }
    };
    write(
        &path,
        &[
            spec(
                &[("host", "a")],
                &[("e", sec(0))],
                rows(sec(1_000_000), sec(1_180_000), S),
                read(80),
            ),
            spec(
                &[("host", "a")],
                &[("e", sec(0))],
                rows(sec(1_060_050), sec(1_119_950), 100 * MS),
                read(0),
            ),
        ],
    );
    path
}

#[test]
fn interleaved_sources_read_the_true_rate_at_every_point() {
    let dir = tempfile::tempdir().unwrap();
    let reader = open(&s9_fixture(dir.path()));
    assert_eq!(reader.read_groups().len(), 1);
    let window = (sec(1_010_000), sec(1_170_000), 0.1);
    for query in ["irate(c[5s])", "rate(c[10s])"] {
        let s = one_series(&reader, query, window);
        assert_eq!(s.points.len(), 1601, "{query}");
        for &(t, v) in &s.points {
            assert!((v - 1000.0).abs() < 1e-3, "{query} at {t}: {v}");
        }
        // Raw placement: the points at each source's own rows.
        let raw = QueryOptions::with_rate_mode(metriken_query::RateMode::Raw);
        let got = from_matrix(
            reader
                .query_range_opts(
                    query,
                    window.0 as f64 / 1e9,
                    window.1 as f64 / 1e9,
                    0.1,
                    &raw,
                )
                .unwrap(),
        );
        assert_eq!(got.len(), 1);
        assert!(
            got[0].points.len() > 600,
            "raw {query}: {}",
            got[0].points.len()
        );
        for &(t, v) in &got[0].points {
            assert!((v - 1000.0).abs() < 1e-3, "raw {query} at {t}: {v}");
        }
    }
}

/// S9's `c2` test: the fine source's result from 1070.1 s (the first point
/// whose window starts at or after its first row, 1060.05 s) to 1119.9 s
/// (its last point), and the coarse source's elsewhere; the reference is the
/// rows of the source used, interpolated at `t - 10 s` and `t`.
#[test]
fn each_point_is_one_sources_rate() {
    let dir = tempfile::tempdir().unwrap();
    let reader = open(&s9_fixture(dir.path()));
    // A source's rows as (stamp s, value): the true counter at the stamp
    // less the source's staleness.
    let c2 = |ms: f64| {
        let (a, b) = (1_060_000.0, 1_120_000.0);
        if ms <= a {
            ms
        } else if ms <= b {
            a + 3.0 * (ms - a)
        } else {
            a + 3.0 * (b - a) + (ms - b)
        }
    };
    let coarse: Vec<(f64, f64)> = (1000..=1180)
        .map(|s| (s as f64, c2(s as f64 * 1000.0 - 80.0)))
        .collect();
    let fine: Vec<(f64, f64)> = (0..600)
        .map(|k| {
            let t = 1060.05 + k as f64 * 0.1;
            (t, c2((t * 1000.0).round()))
        })
        .collect();
    let interp = |rows: &[(f64, f64)], t: f64| -> f64 {
        let i = rows.partition_point(|r| r.0 <= t + 1e-9);
        let (a, b) = (rows[i - 1], rows[i.min(rows.len() - 1)]);
        if (b.0 - a.0).abs() < 1e-12 {
            return a.1;
        }
        a.1 + (b.1 - a.1) * (t - a.0) / (b.0 - a.0)
    };
    let rate = |rows: &[(f64, f64)], t: f64| (interp(rows, t) - interp(rows, t - 10.0)) / 10.0;
    let window = (sec(1_010_000), sec(1_170_000), 0.1);
    let s = one_series(&reader, "rate(c2[10s])", window);
    assert_eq!(s.points.len(), 1601);
    for &(t, v) in &s.points {
        let rel = (ns(t) - BASE) as f64 / 1e9;
        let fine_span = (1070.1 - 1e-6..=1119.9 + 1e-6).contains(&rel);
        let want = if fine_span {
            rate(&fine, rel)
        } else {
            rate(&coarse, rel)
        };
        assert!(
            (v - want).abs() < 1e-6,
            "at {rel:.1} s: {v} against {want} ({})",
            if fine_span { "fine" } else { "coarse" }
        );
        if (rel - 1065.0).abs() < 1e-6 {
            assert!((v - 1984.0).abs() < 1e-6, "the worked point: {v}");
        }
        if fine_span {
            assert!((v - 3000.0).abs() < 1e-6, "at {rel:.1} s: {v}");
        }
    }
}

/// One source of `cpu_cycles{host="a"}` counting 1000/s, rows each second
/// from 10:00 to 10:10, whose producer restarts at 10:05 (epochs `e1` and
/// `e2`): the counter is rebased from about 10e9 to 5e9 there. Returns the
/// reader and the restart's time.
fn restart_fixture(dir: &Path) -> (ArchiveReader, u64) {
    let path = dir.join("restart.dendro");
    let restart = at(10, 5, 0);
    // Before the restart the counter has counted for a long time; after it,
    // the new process's counter starts at half that, which a reset taken as
    // an increase would read as a rate of millions.
    let read = move |ts: u64| {
        let ms = (ts - BASE) / MS;
        let value = if ts < restart {
            10_000_000_000 + ms
        } else {
            5_000_000_000 + (ts - restart) / MS
        };
        Read {
            counters: vec![("cpu_cycles", value)],
            gauges: Vec::new(),
            histograms: Vec::new(),
            window: MS,
        }
    };
    write(
        &path,
        &[spec(
            &[("host", "a")],
            &[("e1", at(10, 0, 0)), ("e2", restart)],
            rows(at(10, 0, 0), at(10, 10, 0), S),
            read,
        )],
    );
    (open(&path), restart)
}

/// Case 1: one source spanning a restart (two producer epochs). Each epoch's
/// `from_ts` starts a new run of rows, so no increase is taken across it:
/// `rate(cpu_cycles[1m])` has no spike at the restart, whatever value the
/// counter restarts at.
#[test]
fn a_restart_is_a_counter_reset_without_a_spike() {
    let dir = tempfile::tempdir().unwrap();
    let (reader, restart) = restart_fixture(dir.path());
    let window = (at(10, 2, 0), at(10, 8, 0), 1.0);
    for query in ["rate(cpu_cycles[1m])", "irate(cpu_cycles[5s])"] {
        let s = one_series(&reader, query, window);
        assert!(!s.points.is_empty(), "{query}");
        for &(t, v) in &s.points {
            assert!(
                (v - 1000.0).abs() < 1e-6,
                "{query} at {}: {v}",
                t - BASE as f64 / 1e9
            );
        }
    }
    // `deriv` reads the counter's values as they are (no reset handling),
    // as Prometheus does, and reads the source's rows across its epochs: a
    // window holding rows on both sides of the restart (a point from 10:05
    // to 10:05:29) has the drop in its slope; every other window's slope is
    // the counter's 1000/s.
    let s = one_series(&reader, "deriv(cpu_cycles[30s])", window);
    assert_eq!(s.points.len(), 361);
    for &(t, v) in &s.points {
        let t = ns(t);
        if (restart..restart + 30 * S).contains(&t) {
            assert!(v < -1e6, "deriv at {}: {v}", (t - BASE) / S);
        } else {
            assert!(
                (v - 1000.0).abs() < 1e-6,
                "deriv at {}: {v}",
                (t - BASE) / S
            );
        }
    }
}

/// `rate` and `irate` of a subquery of a counter whose producer restarts
/// read one increase so far across the restart, which rises by nothing
/// there: on the restart fixture, at the multiples of the subquery's step,
/// `rate(cpu_cycles[1m:5s])` and `irate(cpu_cycles[1m:5s])` are
/// `rate(cpu_cycles[1m])`, or up to 1/60 less while the window spans the
/// restart, with no spike from the rebase; every point
/// of those and of `increase(cpu_cycles[1m:5s])` is within 1e6 (the rebase
/// as an increase would be 5e9). At the restart, where the selector has no
/// point, the subquery's `rate` has one: the counter's increase so far
/// runs on across it, rising by nothing between the epochs, so the rate
/// there is no more than the counter's 1000/s.
#[test]
fn a_restart_inside_a_subquery_adds_no_increase() {
    let dir = tempfile::tempdir().unwrap();
    let (reader, restart) = restart_fixture(dir.path());
    let window = (at(10, 2, 0), at(10, 8, 0), 1.0);
    let rate = one_series(&reader, "rate(cpu_cycles[1m])", window);
    for query in [
        "rate(cpu_cycles[1m:5s])",
        "increase(cpu_cycles[1m:5s])",
        "irate(cpu_cycles[1m:5s])",
    ] {
        let s = one_series(&reader, query, window);
        for &(t, v) in &s.points {
            assert!(v.abs() < 1e6, "{query} at {}: {v}", (ns(t) - BASE) / S);
        }
        if let Some(p) = s.points.iter().find(|p| ns(p.0) == restart) {
            assert!(
                query.starts_with("increase") || p.1 <= 1000.0 + 1e-6,
                "{query} at the restart: {}",
                p.1
            );
        }
        if query.starts_with("increase") {
            continue;
        }
        let mut compared = 0;
        for &(t, want) in &rate.points {
            if !(ns(t) - BASE).is_multiple_of(5 * S) {
                continue;
            }
            let got = s.points.iter().find(|p| p.0 == t).map(|p| p.1);
            let got = got.unwrap_or_else(|| panic!("{query}: no point at {}", (ns(t) - BASE) / S));
            // A `rate` window spanning the restart misses the second
            // between the epochs' rows, as the selector's `increase` does
            // (59000 over a minute); the selector's `rate` takes one
            // epoch's.
            let spans = query.starts_with("rate") && ns(t) > restart && ns(t) <= restart + 60 * S;
            let lo = if spans { want * (59.0 / 60.0) } else { want };
            assert!(
                got >= lo - 1e-6 * want.abs() && got <= want + 1e-6 * want.abs(),
                "{query} at {}: {got}, the selector {want}",
                (ns(t) - BASE) / S
            );
            compared += 1;
        }
        // Every multiple of 5 s from 10:02 to 10:08 but the restart.
        assert_eq!(compared, 72, "{query}");
    }
}

/// The count after `ns` nanoseconds of a counter whose rate varies, 1e6 +
/// 6e5·sin(2π·s/97 + `phase`) a second.
fn varying(ns: u64, phase: f64) -> u64 {
    let s = ns as f64 / 1e9;
    let w = 2.0 * std::f64::consts::PI / 97.0;
    (1e6 * s + 6e5 / w * (phase.cos() - (w * s + phase).cos())).round() as u64
}

/// A source of `cpu_cycles{host}` counting at a varying rate ([`varying`],
/// `phase`) with rows each second from 10:00 to 10:10, less those inside
/// `skip` (both ends excluded), whose producer restarts at each of
/// `restarts` (up to two): the counter starts again from 5e12 (then 2.5e12),
/// below the 1e13 it counted from before.
fn varying_spec(
    host: &'static str,
    phase: f64,
    restarts: &[u64],
    skip: Option<(u64, u64)>,
) -> Spec {
    const NAMES: [&str; 3] = ["e1", "e2", "e3"];
    let mut epochs = vec![(NAMES[0], at(10, 0, 0))];
    for (k, r) in restarts.iter().enumerate() {
        epochs.push((NAMES[k + 1], *r));
    }
    let starts: Vec<u64> = restarts.to_vec();
    let read = move |ts: u64| {
        let k = starts.partition_point(|r| *r <= ts);
        let value = match k {
            0 => 10_000_000_000_000 + varying(ts - BASE, phase),
            k => 10_000_000_000_000 / (2 * k as u64) + varying(ts - starts[k - 1], phase),
        };
        Read {
            counters: vec![("cpu_cycles", value)],
            gauges: Vec::new(),
            histograms: Vec::new(),
            window: MS,
        }
    };
    let rows = rows(at(10, 0, 0), at(10, 10, 0), S)
        .into_iter()
        .filter(|t| skip.is_none_or(|(a, b)| *t <= a || *t >= b))
        .collect();
    spec(&[("host", host)], &epochs, rows, read)
}

/// An archive of `specs`, as `name` under `dir`.
fn archive(dir: &Path, name: &str, specs: &[Spec]) -> ArchiveReader {
    let path = dir.join(format!("{name}.dendro"));
    write(&path, specs);
    open(&path)
}

/// `query` on `reader`'s one series gives the same points whichever start
/// and end the range has, around `hot` (each start and end within 70 s of
/// one, each second), and an instant query at each second there gives the
/// range's point, or none where it has none.
fn assert_start_and_end_independent(reader: &ArchiveReader, query: &str, hot: &[u64]) {
    let (first, last) = (at(10, 2, 0), at(10, 9, 0));
    let full = one_series(reader, query, (first, last, 1.0));
    let want = |from: u64, to: u64| -> Vec<(f64, f64)> {
        full.points
            .iter()
            .copied()
            .filter(|p| ns(p.0) >= from && ns(p.0) <= to)
            .collect()
    };
    let check = |from: u64, to: u64| {
        let got = range(reader, query, (from, to, 1.0), Path_::PerSeries);
        let got: Vec<(f64, f64)> = got.into_iter().flat_map(|s| s.points).collect();
        let want = want(from, to);
        let mmss = |t: u64| format!("{}:{:02}", (t - at(10, 0, 0)) / MIN, (t / S) % 60);
        assert_eq!(
            got.len(),
            want.len(),
            "{query} over [{}, {}]: {got:?} against {want:?}",
            mmss(from),
            mmss(to)
        );
        for (g, w) in got.iter().zip(&want) {
            assert!(
                g.0 == w.0 && (g.1 - w.1).abs() <= 1e-9 * w.1.abs().max(1.0),
                "{query} over [{}, {}]: {g:?} against {w:?}",
                mmss(from),
                mmss(to)
            );
        }
    };
    let mut times: BTreeSet<u64> = BTreeSet::new();
    for h in hot {
        for k in 0..=140 {
            times.insert(h - 70 * S + k * S);
        }
    }
    for &t in &times {
        check(t, last);
        check(first, t);
        let instant = reader
            .query(query, Some(t as f64 / 1e9))
            .unwrap_or_else(|e| panic!("{query} at {t}: {e}"));
        let QueryResult::Vector { result, .. } = instant else {
            panic!("{query}: not a vector");
        };
        let got: Vec<f64> = result.iter().map(|s| s.value.1).collect();
        let want: Vec<f64> = want(t, t).iter().map(|p| p.1).collect();
        assert_eq!(
            got.len(),
            want.len(),
            "{query} at {t}: {got:?} against {want:?}"
        );
        for (g, w) in got.iter().zip(&want) {
            assert!(
                (g - w).abs() <= 1e-9 * w.abs().max(1.0),
                "{query} at {t}: {g} against {w}"
            );
        }
    }
}

/// The subqueries of a counter the restart tests read: `rate`, `increase`
/// and `irate` over steps that divide the range and steps that do not.
const RESTART_SPECS: [&str; 4] = ["1m:5s", "1m:7s", "90s:20s", "1m:25s"];

/// Across a producer restart, at a multiple of the step and of a counter
/// whose rate varies, a point of `rate`, `increase` or `irate` of a
/// subquery (and of `rate` of a nested subquery) does not depend on where
/// the query starts or ends.
#[test]
fn a_restart_inside_a_subquery_leaves_a_point_where_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let restart = at(10, 5, 0);
    let reader = archive(
        dir.path(),
        "aligned",
        &[varying_spec("a", 0.0, &[restart], None)],
    );
    for spec in RESTART_SPECS {
        for f in ["rate", "increase", "irate"] {
            let query = format!("{f}(cpu_cycles[{spec}])");
            assert_start_and_end_independent(&reader, &query, &[restart]);
        }
    }
    assert_start_and_end_independent(&reader, "rate(rate(cpu_cycles[1m])[1m:5s])", &[restart]);
}

/// An epoch whose first row comes after its `from_ts`: the counter's
/// increase so far rises by nothing from the old epoch's last row to the
/// new one's first, so no reset is read there. `rate` and
/// `irate` stay within the counter's rate (at most 1.6e6/s) and `increase`
/// within that times the range, with the first row 3 s and 12 s late,
/// whatever the step.
#[test]
fn a_late_first_row_after_a_restart_is_no_reset() {
    let dir = tempfile::tempdir().unwrap();
    let restart = at(10, 5, 0);
    for late in [3, 12] {
        let reader = archive(
            dir.path(),
            &format!("late{late}"),
            &[varying_spec(
                "a",
                0.0,
                &[restart],
                Some((restart - S, restart + late * S)),
            )],
        );
        for (spec, range_s) in [("1m:5s", 60.0), ("90s:20s", 90.0), ("1m:25s", 60.0)] {
            for (f, limit) in [("rate", 2e6), ("irate", 2e6), ("increase", 2e6 * range_s)] {
                let query = format!("{f}(cpu_cycles[{spec}])");
                let s = one_series(&reader, &query, (at(10, 2, 0), at(10, 9, 0), 1.0));
                assert!(!s.points.is_empty(), "{query}");
                for &(t, v) in &s.points {
                    assert!(
                        v.abs() < limit,
                        "{query}, first row {late} s late, at {}: {v}",
                        (ns(t) - BASE) / S
                    );
                }
            }
        }
        assert_start_and_end_independent(&reader, "rate(cpu_cycles[1m:5s])", &[restart]);
        assert_start_and_end_independent(&reader, "increase(cpu_cycles[1m:5s])", &[restart]);
    }
}

/// A source holding two series of the counter, one of which (`cpu="1"`)
/// has its first row after a restart 3 s or 12 s after the other's: each
/// series' increase so far rises by nothing from its last row in the old
/// epoch to its own first row in the new one, so no reset is read there.
/// `rate` and
/// `irate` stay within the counter's rate (at most 1.6e6/s) and `increase`
/// within that times the range, for both series, whatever the step.
#[test]
fn a_series_with_a_late_first_row_after_a_restart_reads_no_reset() {
    let dir = tempfile::tempdir().unwrap();
    let restart = at(10, 5, 0);
    for late in [3, 12] {
        let read = move |ts: u64| {
            let value = |phase: f64| {
                if ts < restart {
                    10_000_000_000_000 + varying(ts - BASE, phase)
                } else {
                    5_000_000_000_000 + varying(ts - restart, phase)
                }
            };
            let mut counters = vec![("cpu_cycles/cpu=0", value(0.0))];
            if !(restart - S < ts && ts < restart + late * S) {
                counters.push(("cpu_cycles/cpu=1", value(1.3)));
            }
            Read {
                counters,
                gauges: Vec::new(),
                histograms: Vec::new(),
                window: MS,
            }
        };
        let reader = archive(
            dir.path(),
            &format!("two{late}"),
            &[spec(
                &[("host", "a")],
                &[("e1", at(10, 0, 0)), ("e2", restart)],
                rows(at(10, 0, 0), at(10, 10, 0), S),
                read,
            )],
        );
        for (spec, range_s) in [("1m:5s", 60.0), ("90s:20s", 90.0), ("1m:25s", 60.0)] {
            for (f, limit) in [("rate", 2e6), ("irate", 2e6), ("increase", 2e6 * range_s)] {
                let query = format!("{f}(cpu_cycles[{spec}])");
                let all = range(
                    &reader,
                    &query,
                    (at(10, 2, 0), at(10, 9, 0), 1.0),
                    Path_::PerSeries,
                );
                assert_eq!(all.len(), 2, "{query}");
                for s in &all {
                    assert!(!s.points.is_empty(), "{query}");
                    for &(t, v) in &s.points {
                        assert!(
                            v.abs() < limit,
                            "{query} {:?}, first row {late} s late, at {}: {v}",
                            s.labels.get("cpu"),
                            (ns(t) - BASE) / S
                        );
                    }
                }
            }
        }
    }
}

/// One source restarting and another running on: the other's series of
/// `rate`, `increase` and `irate` of a subquery are what they are with it
/// alone in the archive, exactly, whether the query selects it or not.
#[test]
fn a_restart_in_one_source_leaves_anothers_series_alone() {
    let dir = tempfile::tempdir().unwrap();
    let restart = at(10, 5, 0);
    let b = || varying_spec("b", 1.3, &[], None);
    let both = archive(
        dir.path(),
        "both",
        &[varying_spec("a", 0.0, &[restart], None), b()],
    );
    let alone = archive(dir.path(), "alone", &[b()]);
    let window = (at(10, 2, 0), at(10, 9, 0), 1.0);
    for spec in RESTART_SPECS {
        for f in ["rate", "increase", "irate"] {
            let query = format!("{f}(cpu_cycles[{spec}])");
            let want = one_series(&alone, &query, window);
            let selected = one_series(
                &both,
                &format!("{f}(cpu_cycles{{host=\"b\"}}[{spec}])"),
                window,
            );
            let all = range(&both, &query, window, Path_::PerSeries);
            let of_b = all
                .into_iter()
                .find(|s| s.labels.get("host").map(String::as_str) == Some("b"))
                .unwrap_or_else(|| panic!("{query}: no host=b"));
            for got in [&selected.points, &of_b.points] {
                assert_eq!(got, &want.points, "{query}");
            }
        }
    }
}

/// One source restarting (host a, 10:05) and two running on (b and c),
/// with the inner expression rewriting labels: a restart adds nothing to
/// a series of `rate`, `increase` or `irate` of a subquery whatever its
/// labels. `host="h-a"`, which `label_replace` renamed from a, reads a's
/// restart as `host="a"` does with a alone in the archive; and the `k="b"`
/// of `sum by (k)` over a label `label_replace` adds is what it is with b
/// and c alone.
#[test]
fn a_restart_adds_nothing_to_the_series_its_source_feeds_whatever_their_labels() {
    let dir = tempfile::tempdir().unwrap();
    let restart = at(10, 5, 0);
    let a = || varying_spec("a", 0.0, &[restart], None);
    let b = || varying_spec("b", 1.3, &[], None);
    let c = || varying_spec("c", 2.1, &[], None);
    let all = archive(dir.path(), "abc", &[a(), b(), c()]);
    let only_a = archive(dir.path(), "a", &[a()]);
    let only_bc = archive(dir.path(), "bc", &[b(), c()]);
    let window = (at(10, 2, 0), at(10, 9, 0), 1.0);
    let find = |series: Vec<Series>, key: &str, value: &str, query: &str| {
        series
            .into_iter()
            .find(|s| s.labels.get(key).map(String::as_str) == Some(value))
            .unwrap_or_else(|| panic!("{query}: no {key}={value}"))
            .points
    };
    for spec in RESTART_SPECS {
        for f in ["rate", "increase", "irate"] {
            for path in [Path_::Batched, Path_::PerSeries] {
                let renamed = format!(
                    "{f}(label_replace(cpu_cycles, \"host\", \"h-$1\", \"host\", \"(.*)\")[{spec}])"
                );
                let want = one_series(&only_a, &format!("{f}(cpu_cycles[{spec}])"), window);
                let got = find(range(&all, &renamed, window, path), "host", "h-a", &renamed);
                assert_eq!(got, want.points, "{renamed} ({path:?})");

                let by = format!(
                    "{f}(sum by (k) (label_replace(cpu_cycles, \"k\", \"$1\", \"host\", \"(.*)\"))[{spec}])"
                );
                let want = find(range(&only_bc, &by, window, path), "k", "b", &by);
                let got = find(range(&all, &by, window, path), "k", "b", &by);
                assert_eq!(got, want, "{by} ({path:?})");
            }
        }
    }
}

/// One source restarting (host a, 10:05) and two running on (b and c),
/// written as one archive.
struct Joined {
    _dir: tempfile::TempDir,
    all: ArchiveReader,
}

fn joined() -> Joined {
    let dir = tempfile::tempdir().unwrap();
    let restart = at(10, 5, 0);
    let a = || varying_spec("a", 0.0, &[restart], None);
    let b = || varying_spec("b", 1.3, &[], None);
    let c = || varying_spec("c", 2.1, &[], None);
    Joined {
        all: archive(dir.path(), "abc", &[a(), b(), c()]),
        _dir: dir,
    }
}

const JOINED_WINDOW: (u64, u64, f64) = (at(10, 2, 0), at(10, 9, 0), 1.0);

/// A restart of either source (host a, 10:05) adds nothing to a series a
/// binary operation joins from two sources' sums: `sum(a) + sum(b)` is
/// `sum(cpu_cycles{host=~"a|b"})`, which takes the same values.
#[test]
fn a_restart_adds_nothing_to_a_sum_of_two_sources_sums() {
    let j = joined();
    for spec in RESTART_SPECS {
        for f in ["rate", "increase", "irate"] {
            let want = one_series(
                &j.all,
                &format!("{f}(sum(cpu_cycles{{host=~\"a|b\"}})[{spec}])"),
                JOINED_WINDOW,
            );
            let query = format!(
                "{f}((sum(cpu_cycles{{host=\"a\"}}) + sum(cpu_cycles{{host=\"b\"}}))[{spec}])"
            );
            assert_eq!(
                one_series(&j.all, &query, JOINED_WINDOW).points,
                want.points,
                "{query}"
            );
        }
    }
}

/// A source whose new epoch holds no series of the counter adds nothing to
/// the series it fed before: a's `cpu_cycles{cpu="1"}` (restarting at
/// 10:05) runs only before the restart, and b's runs on, so
/// `sum(cpu_cycles{cpu="1"})` drops by a's count there. Whether a holds
/// nothing after the restart or an unrelated `cpu="0"` series, `rate`,
/// `increase` and `irate` of the subquery give the same points, with no
/// spike: never above 4e6 a second (b's rate is at most 1.6e6).
#[test]
fn a_restart_with_no_series_after_it_adds_nothing_to_what_it_fed() {
    let dir = tempfile::tempdir().unwrap();
    let restart = at(10, 5, 0);
    let epochs = [("e1", at(10, 0, 0)), ("e2", restart)];
    let a = |after: bool| {
        spec(
            &[("host", "a")],
            &epochs,
            rows(at(10, 0, 0), at(10, 10, 0), S),
            move |ts| Read {
                counters: match (ts < restart, after) {
                    (true, _) => vec![(
                        "cpu_cycles/cpu=1",
                        10_000_000_000_000 + varying(ts - BASE, 0.0),
                    )],
                    (false, true) => vec![("cpu_cycles/cpu=0", varying(ts - restart, 0.4))],
                    (false, false) => Vec::new(),
                },
                gauges: vec![("g", 1)],
                histograms: Vec::new(),
                window: MS,
            },
        )
    };
    let b = || {
        spec(
            &[("host", "b")],
            &[("e1", at(10, 0, 0))],
            rows(at(10, 0, 0), at(10, 10, 0), S),
            |ts| Read {
                counters: vec![("cpu_cycles/cpu=1", varying(ts - BASE, 1.3))],
                gauges: Vec::new(),
                histograms: Vec::new(),
                window: MS,
            },
        )
    };
    let none = archive(dir.path(), "none", &[a(false), b()]);
    let other = archive(dir.path(), "other", &[a(true), b()]);
    let window = (at(10, 2, 0), at(10, 9, 0), 1.0);
    for spec in RESTART_SPECS {
        for f in ["rate", "increase", "irate"] {
            let query = format!("{f}(sum(cpu_cycles{{cpu=\"1\"}})[{spec}])");
            for path in [Path_::Batched, Path_::PerSeries] {
                let want = range(&other, &query, window, path);
                let got = range(&none, &query, window, path);
                assert_eq!(labels_of(&got), labels_of(&want), "{query} ({path:?})");
                let [got] = &got[..] else {
                    panic!("{query} ({path:?}): {} series", got.len());
                };
                assert_eq!(got.points, want[0].points, "{query} ({path:?})");
                let range_s = match f {
                    "increase" => 90.0,
                    _ => 1.0,
                };
                for p in &got.points {
                    assert!(
                        p.1 <= 4e6 * range_s,
                        "{query} ({path:?}) at {}: {}",
                        p.0,
                        p.1
                    );
                }
            }
        }
    }
}

/// A span of time, both ends excluded, or none.
type Gap = Option<(u64, u64)>;

/// A source of `cpu_cycles{host}` (one series counting at [`varying`]'s
/// rate, `phase`) and a gauge `g`, with rows each second from `from` to
/// `to`, whose producer restarts at each of `restarts` (up to two): the
/// counter starts again from 5e12 (then 2.5e12), below the 1e13 it counted
/// from before. Inside `quiet` (both ends excluded) the counter has no rows
/// and `g` goes on; inside `down` there are no rows at all.
fn host_spec(
    host: &'static str,
    phase: f64,
    (from, to): (u64, u64),
    restarts: &[u64],
    (quiet, down): (Gap, Gap),
) -> Spec {
    const NAMES: [&str; 3] = ["e1", "e2", "e3"];
    let mut epochs = vec![(NAMES[0], from)];
    for (k, r) in restarts.iter().enumerate() {
        epochs.push((NAMES[k + 1], *r));
    }
    let starts: Vec<u64> = restarts.to_vec();
    let inside = |span: Option<(u64, u64)>, t: u64| span.is_some_and(|(a, b)| a < t && t < b);
    let read = move |ts: u64| {
        let k = starts.partition_point(|r| *r <= ts);
        let value = match k {
            0 => 10_000_000_000_000 + varying(ts - from, phase),
            k => 10_000_000_000_000 / (2 * k as u64) + varying(ts - starts[k - 1], phase),
        };
        Read {
            counters: match inside(quiet, ts) {
                true => Vec::new(),
                false => vec![("cpu_cycles", value)],
            },
            gauges: vec![("g", 1)],
            histograms: Vec::new(),
            window: MS,
        }
    };
    let rows = rows(from, to, S)
        .into_iter()
        .filter(|t| !inside(down, *t))
        .collect();
    spec(&[("host", host)], &epochs, rows, read)
}

/// Each series of `query` over `window` on `path`, by labels.
fn by_labels(
    reader: &ArchiveReader,
    query: &str,
    window: (u64, u64, f64),
    path: Path_,
) -> BTreeMap<Labels, Vec<(f64, f64)>> {
    range(reader, query, window, path)
        .into_iter()
        .map(|s| (s.labels, s.points))
        .collect()
}

/// Each series of `query` at the instant `t`, by labels.
fn instant_by_labels(reader: &ArchiveReader, query: &str, t: u64) -> BTreeMap<Labels, (f64, f64)> {
    let result = reader
        .query(query, Some(t as f64 / 1e9))
        .unwrap_or_else(|e| panic!("{query} at {t}: {e}"));
    let QueryResult::Vector { result, .. } = result else {
        panic!("{query}: not a vector");
    };
    result
        .into_iter()
        .map(|s| {
            let labels = s
                .metric
                .into_iter()
                .filter(|(k, _)| k != "__name__")
                .collect();
            (labels, s.value)
        })
        .collect()
}

/// `query` over 10:02 to 10:09 at 1 s gives, on the batched and the
/// per-series path, the same points as instant queries every `every`
/// seconds from `instants.0` to `instants.1`, and as ranges of `len`
/// seconds starting every 30 s from `ranges.0` to `ranges.1`: each point
/// the same, none missing and none extra. Returns the full range's points.
fn assert_shorter_queries_agree(
    reader: &ArchiveReader,
    query: &str,
    (instants, every): ((u64, u64), u64),
    (ranges, len): ((u64, u64), u64),
) -> BTreeMap<Labels, Vec<(f64, f64)>> {
    let full_window = (at(10, 2, 0), at(10, 9, 0), 1.0);
    let full = by_labels(reader, query, full_window, Path_::Batched);
    assert_eq!(
        by_labels(reader, query, full_window, Path_::PerSeries),
        full,
        "{query}: the per-series path against the batched"
    );
    let mmss = |t: u64| format!("{}:{:02}", (t - at(10, 0, 0)) / MIN, (t / S) % 60);
    let close = |g: f64, w: f64| (g - w).abs() <= 1e-9 * w.abs().max(1.0);
    let within = |from: u64, to: u64| -> BTreeMap<Labels, Vec<(f64, f64)>> {
        full.iter()
            .map(|(l, pts)| {
                let pts: Vec<(f64, f64)> = pts
                    .iter()
                    .copied()
                    .filter(|p| ns(p.0) >= from && ns(p.0) <= to)
                    .collect();
                (l.clone(), pts)
            })
            .filter(|(_, pts)| !pts.is_empty())
            .collect()
    };
    let mut t = instants.0;
    while t <= instants.1 {
        let got = instant_by_labels(reader, query, t);
        let want = within(t, t);
        assert_eq!(
            got.keys().collect::<Vec<_>>(),
            want.keys().collect::<Vec<_>>(),
            "{query} at {}",
            mmss(t)
        );
        for (labels, (_, g)) in &got {
            let w = want[labels][0].1;
            assert!(
                close(*g, w),
                "{query} {labels:?} at {}: {g} against {w}",
                mmss(t)
            );
        }
        t += every * S;
    }
    let mut a = ranges.0;
    while a <= ranges.1 {
        let b = a + len * S;
        for path in [Path_::Batched, Path_::PerSeries] {
            let got = by_labels(reader, query, (a, b, 1.0), path);
            let want = within(a, b);
            assert_eq!(
                got.keys().collect::<Vec<_>>(),
                want.keys().collect::<Vec<_>>(),
                "{query} over [{}, {}] ({path:?})",
                mmss(a),
                mmss(b)
            );
            for (labels, pts) in &got {
                let w = &want[labels];
                assert_eq!(
                    pts.len(),
                    w.len(),
                    "{query} {labels:?} over [{}, {}] ({path:?})",
                    mmss(a),
                    mmss(b)
                );
                for (g, w) in pts.iter().zip(w) {
                    assert!(
                        g.0 == w.0 && close(g.1, w.1),
                        "{query} {labels:?} over [{}, {}] ({path:?}): {g:?} against {w:?}",
                        mmss(a),
                        mmss(b)
                    );
                }
            }
        }
        a += 30 * S;
    }
    full
}

/// The largest value among `series`' points.
fn peak(series: &BTreeMap<Labels, Vec<(f64, f64)>>) -> (f64, f64) {
    series
        .values()
        .flatten()
        .copied()
        .fold((0.0, f64::MIN), |a, p| if p.1 > a.1 { p } else { a })
}

/// A restart whose new epoch's first row comes 13 s after the old epoch's
/// last (no rows between: more than twice the counter's 1 s interval, so a
/// hole, though within the join limit of the range in whole steps plus one
/// step, 65 s): `sum(cpu_cycles)` of hosts a and b drops where a's rows
/// stop, and that drop is no reset: a's increase so far stays flat from its
/// last row to its new epoch's first, so `rate`, `increase` and `irate` of
/// the subquery stay within the sum's rate (at most 3.2e6/s; `increase`
/// that times the range), and instants and short ranges give the range's
/// points, as they do for two shapes with a subquery nested inside.
#[test]
fn a_restart_with_downtime_reads_no_reset_where_the_rows_stop() {
    let dir = tempfile::tempdir().unwrap();
    let restart = at(10, 5, 0);
    let span = (at(10, 0, 0), at(10, 10, 0));
    let down = Some((restart - S, restart + 12 * S));
    let reader = archive(
        dir.path(),
        "down",
        &[
            host_spec("a", 0.0, span, &[restart], (None, down)),
            host_spec("b", 1.3, span, &[], (None, None)),
        ],
    );
    let near = ((restart - 30 * S, restart + 45 * S), 1);
    let ranges = ((restart - 90 * S, restart + 30 * S), 30);
    for (f, limit) in [("rate", 4e6), ("irate", 4e6), ("increase", 4e6 * 60.0)] {
        let query = format!("{f}(sum(cpu_cycles)[1m:5s])");
        let full = assert_shorter_queries_agree(&reader, &query, near, ranges);
        let (t, v) = peak(&full);
        assert!(v <= limit, "{query}: {v} at {}", (ns(t) - at(10, 0, 0)) / S);
        // The points through the downtime: before a's rows stop, b's alone,
        // and after a's new epoch's first row.
        let points = &full[&Labels::new()];
        assert!(points.iter().any(|p| ns(p.0) == restart + 5 * S), "{query}");
    }
    // A subquery nested in the inner expression looks ahead within each
    // evaluation, and gives the same points whatever its span.
    for query in [
        "rate(sum(rate(cpu_cycles[30s:5s]))[1m:5s])",
        "irate(max_over_time(rate(cpu_cycles[1m])[30s:5s])[1m:5s])",
    ] {
        assert_shorter_queries_agree(&reader, query, near, ranges);
    }
}

/// A producer restart of a [`spaced_spec`] source.
#[derive(Clone, Copy)]
struct Restart {
    /// When the producer restarts.
    at: u64,
    /// Seconds from `at` with no rows.
    down: u64,
    /// Whether the new epoch's `from_ts` is its first row, as the recorder
    /// writes it, rather than `at`.
    from_first_row: bool,
    /// A span after the restart with no rows ([`Gap`]).
    hole: Gap,
}

/// A source of `cpu_cycles{host}` counting at a varying rate ([`varying`],
/// `phase`) with rows every `every` seconds from `offset_ms` past 10:00 to
/// 10:10, whose producer restarts as `restart` says (when given): the
/// counter starts again from 5e12, below the 1e13 it counted from before.
fn spaced_spec(
    host: &'static str,
    phase: f64,
    (every, offset_ms): (u64, u64),
    restart: Option<Restart>,
) -> Spec {
    let from = at(10, 0, 0) + offset_ms * MS;
    let rows: Vec<u64> = rows(from, at(10, 10, 0), every * S)
        .into_iter()
        .filter(|t| {
            restart.is_none_or(|r| {
                (*t < r.at || *t >= r.at + r.down * S)
                    && r.hole.is_none_or(|(a, b)| *t <= a || *t >= b)
            })
        })
        .collect();
    let mut epochs = vec![("e1", from)];
    if let Some(r) = restart {
        let first = rows.iter().copied().find(|t| *t >= r.at).unwrap();
        epochs.push(("e2", if r.from_first_row { first } else { r.at }));
    }
    let read = move |ts: u64| {
        let value = match restart {
            Some(r) if ts >= r.at => 5_000_000_000_000 + varying(ts - r.at, phase),
            _ => 10_000_000_000_000 + varying(ts - from, phase),
        };
        Read {
            counters: vec![("cpu_cycles", value)],
            gauges: Vec::new(),
            histograms: Vec::new(),
            window: MS,
        }
    };
    spec(&[("host", host)], &epochs, rows, read)
}

/// Near a producer restart, an instant `rate`, `irate` or `increase` of a
/// selector, or a `sum` of `rate`, has a value for exactly the series a
/// range has a point for at that time, and a range has the same points
/// whichever start and end it has. Host a restarts at 10:05 and host b
/// does not, with rows every second on the second, every 7 s, every second
/// 370 ms past it (with no downtime, 12 s or 60 s), every 5 s 370 ms past
/// it, and every 5 s 370 ms past it with 130 s down and the new epoch
/// starting at its first row, as the recorder writes it. A series is not held past its last row before the restart, as
/// it would be at the end of a recording: a range that ends long after
/// the restart reads that row as the epoch's last. After the restart,
/// `irate`'s window, one step long (an instant's is the source's interval),
/// starts no earlier than the new epoch's first row. An instant's `rate`
/// and `increase` are the range's points up to rounding; its `irate` is
/// over its own step, so only where it has a point is compared.
#[test]
fn an_instant_rate_by_a_restart_has_the_series_a_range_has() {
    let dir = tempfile::tempdir().unwrap();
    let restart = at(10, 5, 0);
    let mmss = |t: u64| {
        let s = (t - at(10, 0, 0)) / S;
        format!("10:{:02}:{:02}", s / 60, s % 60)
    };
    let close = |g: f64, w: f64| (g - w).abs() <= 1e-6 * w.abs().max(1.0);
    for (every, offset_ms, down, from_first_row) in [
        (1, 0, 12, false),
        (7, 0, 12, false),
        (1, 370, 0, false),
        (1, 370, 12, false),
        (1, 370, 60, false),
        (5, 370, 0, false),
        (5, 370, 130, true),
    ] {
        let a = Restart {
            at: restart,
            down,
            from_first_row,
            hole: None,
        };
        let reader = archive(
            dir.path(),
            &format!("spaced-{every}-{offset_ms}-{down}-{from_first_row}"),
            &[
                spaced_spec("a", 0.0, (every, offset_ms), Some(a)),
                spaced_spec("b", 1.3, (every, offset_ms), None),
            ],
        );
        let fixture = format!(
            "rows every {every} s, {offset_ms} ms past, down {down} s, \
             epoch from its first row {from_first_row}"
        );
        // The ranges compared: from 90 s before the restart to a minute
        // after the last instant, or later.
        let (first, last) = (restart - 90 * S, restart + (down.max(30) + 60) * S);
        // Around the restart, and around the new epoch's first row when
        // that is later.
        let mut instants: Vec<u64> = (restart - 20 * S..=restart + 30 * S)
            .step_by(S as usize)
            .collect();
        if down > 30 {
            instants.extend((restart + down * S..=restart + (down + 30) * S).step_by(S as usize));
        }
        for query in [
            "rate(cpu_cycles[1m])",
            "irate(cpu_cycles[1m])",
            "increase(cpu_cycles[1m])",
            "sum(rate(cpu_cycles[1m]))",
        ] {
            let full = by_labels(&reader, query, (first, last, 1.0), Path_::Batched);
            let agree = |got: &BTreeMap<Labels, Vec<(f64, f64)>>,
                         want: &BTreeMap<Labels, Vec<(f64, f64)>>,
                         span: &str| {
                assert_eq!(
                    got.keys().collect::<Vec<_>>(),
                    want.keys().collect::<Vec<_>>(),
                    "{query} {span}"
                );
                for (labels, pts) in got {
                    let w = &want[labels];
                    let times = |p: &[(f64, f64)]| p.iter().map(|p| ns(p.0)).collect::<Vec<_>>();
                    assert_eq!(times(pts), times(w), "{query} {labels:?} {span}");
                    for (g, w) in pts.iter().zip(w) {
                        assert!(
                            close(g.1, w.1),
                            "{query} {labels:?} {span}: {g:?} against {w:?}"
                        );
                    }
                }
            };
            agree(
                &by_labels(&reader, query, (first, last, 1.0), Path_::PerSeries),
                &full,
                &format!("on the per-series path against the batched, {fixture}"),
            );
            let within = |from: u64, to: u64| -> BTreeMap<Labels, Vec<(f64, f64)>> {
                full.iter()
                    .map(|(l, pts)| {
                        let pts: Vec<(f64, f64)> = pts
                            .iter()
                            .copied()
                            .filter(|p| ns(p.0) >= from && ns(p.0) <= to)
                            .collect();
                        (l.clone(), pts)
                    })
                    .filter(|(_, pts)| !pts.is_empty())
                    .collect()
            };
            for &t in &instants {
                let got = instant_by_labels(&reader, query, t);
                let want = within(t, t);
                assert_eq!(
                    got.keys().collect::<Vec<_>>(),
                    want.keys().collect::<Vec<_>>(),
                    "{query} at {}, {fixture}",
                    mmss(t)
                );
                if !query.starts_with("irate") {
                    for (labels, (_, g)) in &got {
                        let w = want[labels][0].1;
                        assert!(
                            close(*g, w),
                            "{query} {labels:?} at {}, {fixture}: {g} against {w}",
                            mmss(t)
                        );
                    }
                }
                // Ranges that start or end at every other instant, the even
                // seconds from the restart: a fault they catch shows over
                // more than one second, except with rows every second 370
                // ms past it, where the hold's fault shows at 10:05:00
                // only, an even second.
                if !((t - (restart - 20 * S)) / S).is_multiple_of(2) {
                    continue;
                }
                for (a, b) in [(t, last), (first, t)] {
                    for path in [Path_::Batched, Path_::PerSeries] {
                        let span = format!("over [{}, {}] ({path:?}), {fixture}", mmss(a), mmss(b));
                        agree(
                            &by_labels(&reader, query, (a, b, 1.0), path),
                            &within(a, b),
                            &span,
                        );
                    }
                }
            }
        }
    }
}

/// After a restart at 10:05, host a's rows every 5 s (370 ms past the
/// second) stop from 10:05:31 to 10:06:30, two reaches (two intervals each,
/// 20 s) after the new epoch's start or later, or from 10:05:01 to
/// 10:05:24, so that the first row after the hole, 10:05:25.37, is 25 s
/// after the epoch's start: more than two reaches, less than three. A range
/// `irate` over one minute or 5 s that starts in the epoch's first two
/// minutes (the first minute for the early hole), before, inside or after
/// the hole, has points, and gives each point it has the value the range
/// from 10:02 gives there: a window is moved to the series' first row in
/// the epoch only when that row is near the epoch's start, not to the first
/// row after the hole. A range that starts inside a hole, or up to the
/// first point after it (10:06:31 or 10:05:26), can lack that point, which
/// the long one has, because it does not read the row before the hole; so
/// only the points it has are compared.
#[test]
fn an_irate_after_a_hole_early_in_a_new_epoch_has_the_long_ranges_values() {
    let dir = tempfile::tempdir().unwrap();
    let restart = at(10, 5, 0);
    let close = |g: f64, w: f64| (g - w).abs() <= 1e-6 * w.abs().max(1.0);
    let end = restart + 130 * S;
    for (hole, starts) in [((31, 90), 120), ((1, 24), 60)] {
        let a = Restart {
            at: restart,
            down: 0,
            from_first_row: true,
            hole: Some((restart + hole.0 * S, restart + hole.1 * S)),
        };
        let reader = archive(
            dir.path(),
            &format!("hole-{}-{}", hole.0, hole.1),
            &[spaced_spec("a", 0.0, (5, 370), Some(a))],
        );
        for query in ["irate(cpu_cycles[1m])", "irate(cpu_cycles[5s])"] {
            let full = by_labels(&reader, query, (at(10, 2, 0), end, 1.0), Path_::Batched);
            let [(_, want)] = &full.into_iter().collect::<Vec<_>>()[..] else {
                panic!("{query}: not one series");
            };
            for from in (restart..restart + starts * S).step_by(S as usize) {
                for path in [Path_::Batched, Path_::PerSeries] {
                    let what = format!(
                        "{query} with a hole from +{} s to +{} s, from +{} s ({path:?})",
                        hole.0,
                        hole.1,
                        (from - restart) / S
                    );
                    let got = by_labels(&reader, query, (from, end, 1.0), path);
                    let [(_, got)] = &got.into_iter().collect::<Vec<_>>()[..] else {
                        panic!("{what}: not one series");
                    };
                    assert!(!got.is_empty(), "{what}: no points");
                    for g in got {
                        let w = want.iter().find(|w| w.0 == g.0);
                        assert!(
                            w.is_some_and(|w| close(g.1, w.1)),
                            "{what} at +{} s: {} against {w:?}",
                            (ns(g.0) - restart) / S,
                            g.1
                        );
                    }
                }
            }
        }
    }
}

/// Two hosts with rows every 5 s (370 ms past the second) to 10:09:55.37,
/// as one source whose host a restarts at 10:05 with its new epoch from its
/// first row, and as two copies of one recording with no restart (a group
/// of two members of one epoch): from 1 to 4 s after the last row, an
/// instant `rate`, `irate` or `increase` has a value for both hosts, and a
/// range ending there at a 1 s step, on the batched and the per-series
/// path, has a point for both hosts after the last row. A's last epoch
/// follows the restart and no epoch follows it, so its series is held past
/// its last row at the recording's end, as b's is, and as each copy's is.
/// A held `increase` is the held `rate` times the minute.
#[test]
fn a_rate_after_the_last_row_keeps_every_host() {
    let dir = tempfile::tempdir().unwrap();
    let a = Restart {
        at: at(10, 5, 0),
        down: 0,
        from_first_row: true,
        hole: None,
    };
    let two = |restart| {
        [
            spaced_spec("a", 0.0, (5, 370), restart),
            spaced_spec("b", 1.3, (5, 370), None),
        ]
    };
    let restarted = archive(dir.path(), "end", &two(Some(a)));
    let one = dir.path().join("one.dendro");
    write(&one, &two(None));
    let both = dir.path().join("both.dendro");
    combine(&both, &[(&one, None), (&one, None)]);
    let copies = open(&both);
    let last = at(10, 9, 55) + 370 * MS;
    let close = |g: f64, w: f64| (g - w).abs() <= 1e-6 * w.abs().max(1.0);
    let hosts_of = |labels: Vec<&Labels>| -> Vec<String> {
        labels.into_iter().map(|l| l["host"].clone()).collect()
    };
    for (fixture, reader) in [("restarted", &restarted), ("two copies", &copies)] {
        for k in 1..=4 {
            let t = last + k * S;
            let mut instants = BTreeMap::new();
            for query in [
                "rate(cpu_cycles[1m])",
                "irate(cpu_cycles[1m])",
                "increase(cpu_cycles[1m])",
            ] {
                let what = format!("{fixture}: {query} {k} s after the last row");
                let got = instant_by_labels(reader, query, t);
                assert_eq!(hosts_of(got.keys().collect()), ["a", "b"], "{what}");
                for path in [Path_::Batched, Path_::PerSeries] {
                    let got = by_labels(reader, query, (last - MIN, t, 1.0), path);
                    assert_eq!(
                        hosts_of(got.keys().collect()),
                        ["a", "b"],
                        "{what} ({path:?})"
                    );
                    for (labels, points) in &got {
                        let end = points.last().map(|p| ns(p.0));
                        assert!(
                            end.is_some_and(|e| e > last),
                            "{what} ({path:?}) {labels:?}: last point at {end:?}"
                        );
                    }
                }
                instants.insert(query, got);
            }
            for (labels, rate) in &instants["rate(cpu_cycles[1m])"] {
                let increase = instants["increase(cpu_cycles[1m])"][labels].1;
                assert!(
                    close(increase, rate.1 * 60.0),
                    "{fixture} {labels:?} {k} s after the last row: increase {increase} \
                     against rate {} times 60",
                    rate.1
                );
            }
        }
    }
}

/// Past a group's last row, a grid `increase` has a point exactly where a
/// `rate` has one, on the batched and the per-series path and at instants,
/// for ranges starting a minute before the last row at a 1 s step and
/// ending every 500 ms to 6 s after it, so that some end between two grid
/// times. The groups: host a restarted at 10:05 beside host b, two copies
/// of a recording with no restart (both with rows every 5 s 370 ms past
/// the second), and one process recorded by two sources of one epoch,
/// every second to 10:09:57 and every 5 s to 10:09:55. In the last, the
/// finer member ends last and is held only to its own spacing past it;
/// the coarser one is held for 5 s past its last row, and the series with
/// it, as its `rate` is. A held instant's `increase` is the one at the
/// group's last row.
#[test]
fn an_increase_after_a_groups_last_row_has_the_points_a_rate_has() {
    let dir = tempfile::tempdir().unwrap();
    let a = Restart {
        at: at(10, 5, 0),
        down: 0,
        from_first_row: true,
        hole: None,
    };
    let two = |restart| {
        [
            spaced_spec("a", 0.0, (5, 370), restart),
            spaced_spec("b", 1.3, (5, 370), None),
        ]
    };
    let restarted = archive(dir.path(), "end", &two(Some(a)));
    let one = dir.path().join("one.dendro");
    write(&one, &two(None));
    let both = dir.path().join("both.dendro");
    combine(&both, &[(&one, None), (&one, None)]);
    let copies = open(&both);
    let counter = |every: u64, to: u64| {
        spec(
            &[("host", "a")],
            &[("e1", at(10, 0, 0))],
            rows(at(10, 0, 0), to, every * S),
            |ts| Read {
                counters: vec![("cpu_cycles", 10_000_000_000_000 + varying(ts - BASE, 0.0))],
                gauges: Vec::new(),
                histograms: Vec::new(),
                window: MS,
            },
        )
    };
    let finer_last = archive(
        dir.path(),
        "finer_last",
        &[counter(1, at(10, 9, 57)), counter(5, at(10, 9, 55))],
    );
    let last5 = at(10, 9, 55) + 370 * MS;
    let fixtures = [
        ("restarted", &restarted, last5, ["a", "b"].as_slice()),
        ("two copies", &copies, last5, ["a", "b"].as_slice()),
        (
            "finer member last",
            &finer_last,
            at(10, 9, 57),
            ["a"].as_slice(),
        ),
    ];
    let times = |series: &BTreeMap<Labels, Vec<(f64, f64)>>| -> BTreeMap<Labels, Vec<u64>> {
        series
            .iter()
            .map(|(l, p)| (l.clone(), p.iter().map(|p| ns(p.0)).collect()))
            .collect()
    };
    let close = |g: f64, w: f64| (g - w).abs() <= 1e-9 * w.abs().max(1.0);
    for (fixture, reader, last, hosts) in fixtures {
        let mut held = 0;
        let at_last = instant_by_labels(reader, "increase(cpu_cycles[1m])", last);
        for k in 1..=12 {
            let end = last + k * 500 * MS;
            let what = format!("{fixture}: {} ms after the last row", k * 500);
            let rate = instant_by_labels(reader, "rate(cpu_cycles[1m])", end);
            let increase = instant_by_labels(reader, "increase(cpu_cycles[1m])", end);
            assert_eq!(
                increase.keys().collect::<Vec<_>>(),
                rate.keys().collect::<Vec<_>>(),
                "{what}: instant"
            );
            for (labels, (_, v)) in &increase {
                let want = at_last[labels].1;
                assert!(
                    close(*v, want),
                    "{what}: {v} against {want} at the last row"
                );
            }
            held += increase.len();
            for path in [Path_::Batched, Path_::PerSeries] {
                let window = (last - MIN, end, 1.0);
                let rate = by_labels(reader, "rate(cpu_cycles[1m])", window, path);
                let increase = by_labels(reader, "increase(cpu_cycles[1m])", window, path);
                assert_eq!(times(&increase), times(&rate), "{what} ({path:?})");
            }
        }
        // Every host is held at some of these instants.
        assert!(held >= hosts.len(), "{fixture}: {held} held points");
    }
}

/// Two copies of a source whose `cpu_cycles` is in every 4th of its rows,
/// which are a second apart: past the last row, the copies' `increase` is
/// held for the series' spacing of 4 s, not the source's interval of 1 s,
/// as the source's own `increase` is: the same points on the batched and
/// the per-series path and at instants. (Their values differ before the
/// last row too: a group sums the window's pieces.)
#[test]
fn an_increase_over_copies_is_held_for_the_series_spacing() {
    let dir = tempfile::tempdir().unwrap();
    let sparse = || {
        spec(
            &[("host", "a")],
            &[("e1", at(10, 0, 0))],
            rows(at(10, 0, 0), at(10, 10, 0), S),
            |ts| Read {
                counters: match (ts - at(10, 0, 0)) / S % 4 {
                    0 => vec![("cpu_cycles", 10_000_000_000_000 + varying(ts - BASE, 0.0))],
                    _ => Vec::new(),
                },
                gauges: vec![("g", 1)],
                histograms: Vec::new(),
                window: MS,
            },
        )
    };
    let one = dir.path().join("one.dendro");
    write(&one, &[sparse()]);
    let single = open(&one);
    let both = dir.path().join("both.dendro");
    combine(&both, &[(&one, None), (&one, None)]);
    let copies = open(&both);
    let last = at(10, 10, 0);
    let query = "increase(cpu_cycles[1m])";
    let mut held = Vec::new();
    for k in 1..=10 {
        let end = last + k * 500 * MS;
        let what = format!("{} ms after the last row", k * 500);
        let want = instant_by_labels(&single, query, end);
        let got = instant_by_labels(&copies, query, end);
        assert_eq!(
            got.keys().collect::<Vec<_>>(),
            want.keys().collect::<Vec<_>>(),
            "{what}"
        );
        if !got.is_empty() {
            held.push(k);
        }
        for path in [Path_::Batched, Path_::PerSeries] {
            let window = (last - MIN, end, 1.0);
            let want = by_labels(&single, query, window, path);
            let got = by_labels(&copies, query, window, path);
            assert_eq!(
                got.keys().collect::<Vec<_>>(),
                want.keys().collect::<Vec<_>>(),
                "{what} ({path:?})"
            );
            for (labels, w) in &want {
                let times = |p: &[(f64, f64)]| p.iter().map(|p| ns(p.0)).collect::<Vec<_>>();
                assert_eq!(times(&got[labels]), times(w), "{what} ({path:?})");
            }
        }
    }
    // Held at the instants 0.5 to 3.5 s past the last row, as the source
    // is, where held for an interval it would end at 1 s.
    assert_eq!(held, (1..=7).collect::<Vec<_>>(), "held instants");
}

/// Two copies of a source whose `cpu_cycles` is in every 4th of its rows,
/// which are a second apart, hold `rate`, `irate` and `increase` past the
/// last row for the series' spacing of 4 s, as the source alone does, not
/// for the source's interval of 1 s: the same points at instants and in
/// ranges to each of them on the batched and the per-series path, with
/// the source's values for `rate` and `irate`.
#[test]
fn a_rate_over_copies_is_held_for_the_series_spacing() {
    let dir = tempfile::tempdir().unwrap();
    let one = dir.path().join("one.dendro");
    write(
        &one,
        &[spec(
            &[("host", "a")],
            &[("e1", at(10, 0, 0))],
            rows(at(10, 0, 0), at(10, 10, 0), S),
            |ts| Read {
                counters: match (ts - at(10, 0, 0)) / S % 4 {
                    0 => vec![("cpu_cycles", 10_000_000_000_000 + varying(ts - BASE, 0.0))],
                    _ => Vec::new(),
                },
                gauges: vec![("g", 1)],
                histograms: Vec::new(),
                window: MS,
            },
        )],
    );
    let single = open(&one);
    let both = dir.path().join("both.dendro");
    combine(&both, &[(&one, None), (&one, None)]);
    let copies = open(&both);
    let last = at(10, 10, 0);
    let close = |g: f64, w: f64| (g - w).abs() <= 1e-9 * w.abs().max(1.0);
    for query in [
        "rate(cpu_cycles[1m])",
        "irate(cpu_cycles[1m])",
        "increase(cpu_cycles[1m])",
    ] {
        let values = !query.starts_with("increase");
        let mut held = Vec::new();
        for k in 1..=10 {
            let end = last + k * 500 * MS;
            let what = format!("{query}, {} ms after the last row", k * 500);
            let want = instant_by_labels(&single, query, end);
            let got = instant_by_labels(&copies, query, end);
            assert_eq!(
                got.keys().collect::<Vec<_>>(),
                want.keys().collect::<Vec<_>>(),
                "{what}"
            );
            for (labels, (_, w)) in want.iter().filter(|_| values) {
                assert!(close(got[labels].1, *w), "{what}: {got:?} against {want:?}");
            }
            if !got.is_empty() {
                held.push(k);
            }
            for path in [Path_::Batched, Path_::PerSeries] {
                let window = (last - MIN, end, 1.0);
                let want = by_labels(&single, query, window, path);
                let got = by_labels(&copies, query, window, path);
                assert_eq!(
                    got.keys().collect::<Vec<_>>(),
                    want.keys().collect::<Vec<_>>(),
                    "{what} ({path:?})"
                );
                for (labels, w) in &want {
                    let g = &got[labels];
                    let times = |p: &[(f64, f64)]| p.iter().map(|p| ns(p.0)).collect::<Vec<_>>();
                    assert_eq!(times(g), times(w), "{what} ({path:?})");
                    for (g, w) in g.iter().zip(w).filter(|_| values) {
                        assert!(close(g.1, w.1), "{what} ({path:?}): {g:?} against {w:?}");
                    }
                }
            }
        }
        // Held at the instants 0.5 to 3.5 s past the last row, as the
        // source is.
        assert_eq!(held, (1..=7).collect::<Vec<_>>(), "{query}: held instants");
    }
}

/// A grid `increase` over a group counts the stretch from one member's
/// last row to another member's lone row after a hole. A counter rising
/// 1000 a second, of one process recorded by one source every 5 s to
/// 10:05:00 and another every 5 s to 10:04:00 and once more at 10:05:04,
/// has `increase(c[1m])` 60000 at 10:05:04, as its `rate` of 1000 a
/// second gives, and at the instants held after it: at instants, and in a
/// range from 10:02 at a 1 s step to each of those instants, on the
/// batched and the per-series path, where every point is 60000.
#[test]
fn a_group_increase_at_a_lone_row_after_a_hole_counts_the_stretch_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let z = at(10, 0, 0);
    let member = |rows: Vec<u64>| spec(&[("host", "a")], &[("e1", z)], rows, cycles);
    let mut lone = rows(z, at(10, 4, 0), 5 * S);
    lone.push(at(10, 5, 4));
    let reader = archive(
        dir.path(),
        "lone",
        &[member(rows(z, at(10, 5, 0), 5 * S)), member(lone)],
    );
    let (query, last) = ("increase(cpu_cycles[1m])", at(10, 5, 4));
    let rate = instant_by_labels(&reader, "rate(cpu_cycles[1m])", last);
    assert_eq!(rate.values().map(|v| v.1).collect::<Vec<_>>(), [1000.0]);
    let mut held = 0;
    for k in 0..=12 {
        let end = last + k * 500 * MS;
        let what = format!("{} ms after the lone row", k * 500);
        let instant = instant_by_labels(&reader, query, end);
        if k == 0 {
            assert_eq!(instant.len(), 1, "{what}: instant");
        }
        for (_, v) in instant.values() {
            assert_eq!(*v, 60000.0, "{what}: instant");
        }
        held += instant.len();
        for path in [Path_::Batched, Path_::PerSeries] {
            let got = by_labels(&reader, query, (at(10, 2, 0), end, 1.0), path);
            let points = got.values().next().expect("a series");
            assert!(
                points.iter().any(|p| ns(p.0) == last),
                "{what} ({path:?}): no point at the lone row"
            );
            for p in points {
                assert_eq!(p.1, 60000.0, "{what} ({path:?}): at {}", p.0);
            }
        }
    }
    assert!(held > 1, "{held} held instants");
}

/// The stretch a grid `increase` over a group bridges to a member's lone
/// row starts no earlier than the window. A counter rising 1000 a second,
/// of one process recorded by one source every minute to 10:05:00 and
/// another every 5 s to 10:04:00 and once more (at 10:05:30, 10:05:59 or
/// 10:06:01), has `increase(c[20s])` 20000 at that row, as its `rate` of
/// 1000 a second gives where it has one, and at the instants held after it
/// (none after 10:06:01): at instants, and in a range from 10:05:00 at a
/// 1 s step to each of those instants, on the batched and the per-series
/// path. The minutely source, held past its last row, reads back to
/// 10:05:00, before the window.
#[test]
fn a_group_increase_bridged_to_a_lone_row_starts_no_earlier_than_the_window() {
    let dir = tempfile::tempdir().unwrap();
    let z = at(10, 0, 0);
    let member = |rows: Vec<u64>| spec(&[("host", "a")], &[("e1", z)], rows, cycles);
    let query = "increase(cpu_cycles[20s])";
    for last in [at(10, 5, 30), at(10, 5, 59), at(10, 6, 1)] {
        let mut lone = rows(z, at(10, 4, 0), 5 * S);
        lone.push(last);
        let reader = archive(
            dir.path(),
            &format!("lone{}", (last - z) / S),
            &[member(rows(z, at(10, 5, 0), MIN)), member(lone)],
        );
        let rate = instant_by_labels(&reader, "rate(cpu_cycles[20s])", last);
        // No `rate` at 10:06:01, where the minutely source's last row is
        // more than an interval before and the other has one row in reach.
        let want: &[f64] = if last < at(10, 6, 0) { &[1000.0] } else { &[] };
        assert_eq!(
            rate.values().map(|v| v.1).collect::<Vec<_>>(),
            want,
            "rate at {last}"
        );
        let mut held = 0;
        for k in 0..=12 {
            let end = last + k * 500 * MS;
            let what = format!("{} ms after the lone row at {last}", k * 500);
            let instant = instant_by_labels(&reader, query, end);
            if k == 0 {
                assert_eq!(instant.len(), 1, "{what}: instant");
            }
            for (_, v) in instant.values() {
                assert_eq!(*v, 20000.0, "{what}: instant");
            }
            held += instant.len();
            for path in [Path_::Batched, Path_::PerSeries] {
                let got = by_labels(&reader, query, (at(10, 5, 0), end, 1.0), path);
                let points = got.values().next().expect("a series");
                assert!(
                    points.iter().any(|p| ns(p.0) == last),
                    "{what} ({path:?}): no point at the lone row"
                );
                for p in points.iter().filter(|p| ns(p.0) >= last) {
                    assert_eq!(p.1, 20000.0, "{what} ({path:?}): at {}", p.0);
                }
            }
        }
        // Not held after 10:06:01: an instant there reads one row of the
        // finer source, and the minutely one is past its interval.
        assert_eq!(
            held > 1,
            last < at(10, 6, 0),
            "{held} held instants after {last}"
        );
    }
}

/// A grid `increase` over a group, held past the group's last row, is the
/// increase over the window ending at that row however long after the row
/// it is evaluated: at instants and at the same time in a range starting a
/// minute before the row, on the batched and the per-series path. A
/// counter rising 1000 a second, of one process recorded by one source
/// every second to 10:09:05 and another every minute to 10:09:00 (from
/// 10:00, or from 10:07), has `increase(c[5m])` 300000 at the last row and
/// 5, 20 and 50 s after it, where the minutely source holds the series;
/// and with a counter rising at a varying rate ([`varying`]), the two
/// sources from 10:00 have the same `increase(c[1m])` at the last row and
/// 5, 20 and 50 s after it. Two copies of a source with the counter in
/// every 16th of its rows, a second apart, to 10:09:52, have
/// `increase(c[1m])` 60000 at the last row and 1, 5 and 15 s after it.
#[test]
fn a_held_group_increase_is_the_increase_at_the_last_row() {
    let dir = tempfile::tempdir().unwrap();
    let z = at(10, 0, 0);
    let counter = |rows: Vec<u64>, every: u64, linear: bool| {
        spec(&[("host", "a")], &[("e1", z)], rows, move |ts| Read {
            counters: match (ts - z) / S % every {
                0 if linear => vec![("cpu_cycles", (ts - BASE) / MS)],
                0 => vec![("cpu_cycles", 10_000_000_000_000 + varying(ts - BASE, 0.0))],
                _ => Vec::new(),
            },
            gauges: vec![("g", 1)],
            histograms: Vec::new(),
            window: MS,
        })
    };
    let linear = |rows: Vec<u64>, every: u64| counter(rows, every, true);
    let fine_to = at(10, 9, 5);
    let coarse = archive(
        dir.path(),
        "coarse",
        &[
            linear(rows(z, fine_to, S), 1),
            linear(rows(z, at(10, 9, 0), MIN), 1),
        ],
    );
    let coarse_varying = archive(
        dir.path(),
        "coarse_varying",
        &[
            counter(rows(z, fine_to, S), 1, false),
            counter(rows(z, at(10, 9, 0), MIN), 1, false),
        ],
    );
    let coarse_late = archive(
        dir.path(),
        "coarse_late",
        &[
            linear(rows(z, fine_to, S), 1),
            linear(rows(at(10, 7, 0), at(10, 9, 0), MIN), 1),
        ],
    );
    let sparse_to = at(10, 9, 52);
    let one = dir.path().join("sparse.dendro");
    write(&one, &[linear(rows(z, sparse_to, S), 16)]);
    let both = dir.path().join("sparse_copies.dendro");
    combine(&both, &[(&one, None), (&one, None)]);
    let copies = open(&both);
    let close = |g: f64, w: f64| (g - w).abs() <= 1e-9 * w.abs().max(1.0);
    let cases = [
        (
            "1 s and 60 s",
            &coarse,
            fine_to,
            "5m",
            Some(300_000.0),
            [5, 20, 50],
        ),
        (
            "1 s and 60 s, varying",
            &coarse_varying,
            fine_to,
            "1m",
            None,
            [5, 20, 50],
        ),
        (
            "1 s and 60 s from 10:07",
            &coarse_late,
            fine_to,
            "5m",
            Some(300_000.0),
            [5, 20, 50],
        ),
        (
            "sparse copies",
            &copies,
            sparse_to,
            "1m",
            Some(60_000.0),
            [1, 5, 15],
        ),
    ];
    for (fixture, reader, last, r, known, after) in cases {
        let query = format!("increase(cpu_cycles[{r}])");
        let at_last = instant_by_labels(reader, &query, last);
        let [(labels, (_, v))] = &at_last.into_iter().collect::<Vec<_>>()[..] else {
            panic!("{fixture}: {query} at the last row: not one series");
        };
        let want = *v;
        assert!(
            known.is_none_or(|k| close(want, k)),
            "{fixture}: {query} at the last row: {want}"
        );
        for k in after {
            let t = last + k * S;
            let what = format!("{fixture}: {query} {k} s after the last row");
            let got = instant_by_labels(reader, &query, t);
            let v = got.get(labels).map(|p| p.1);
            assert!(v.is_some_and(|v| close(v, want)), "{what}: instant {v:?}");
            for path in [Path_::Batched, Path_::PerSeries] {
                for (how, start) in [("instant", t), ("range", last - MIN)] {
                    let got = by_labels(reader, &query, (start, t, 1.0), path);
                    let v = got
                        .get(labels)
                        .and_then(|p| p.last())
                        .filter(|p| ns(p.0) == t)
                        .map(|p| p.1);
                    assert!(
                        v.is_some_and(|v| close(v, want)),
                        "{what} ({path:?}, {how}): {v:?}"
                    );
                }
            }
        }
    }
}

/// Two series of one group held at one instant, past last rows of their
/// own: each held `increase` is the one at its own last row. Two copies of
/// a source with rows a second apart to 10:10:00 and a counter rising 1000
/// a second, in every 16th row for `cpu=0` (to 10:09:52) and every 4th for
/// `cpu=1` (to 10:10:00), have `increase(c[1m])` 60000 for each at 10:10:02,
/// where both are held, as at each one's last row: at the instant, and in a
/// range from 10:09 at a 1 s step, on the batched and the per-series path.
#[test]
fn series_held_past_different_rows_each_hold_their_own_increase() {
    let dir = tempfile::tempdir().unwrap();
    let z = at(10, 0, 0);
    let one = dir.path().join("one.dendro");
    write(
        &one,
        &[spec(
            &[("host", "a")],
            &[("e1", z)],
            rows(z, at(10, 10, 0), S),
            move |ts| {
                let k = (ts - z) / S;
                let mut counters = Vec::new();
                if k.is_multiple_of(16) {
                    counters.push(("cpu_cycles/cpu=0", (ts - BASE) / MS));
                }
                if k.is_multiple_of(4) {
                    counters.push(("cpu_cycles/cpu=1", (ts - BASE) / MS));
                }
                Read {
                    counters,
                    gauges: vec![("g", 1)],
                    histograms: Vec::new(),
                    window: MS,
                }
            },
        )],
    );
    let both = dir.path().join("both.dendro");
    combine(&both, &[(&one, None), (&one, None)]);
    let copies = open(&both);
    let query = "increase(cpu_cycles[1m])";
    let close = |g: f64, w: f64| (g - w).abs() <= 1e-9 * w.abs().max(1.0);
    let cpu = |labels: &Labels| labels.get("cpu").cloned().unwrap_or_default();
    let mut own = BTreeMap::new();
    for (c, last) in [("0", at(10, 9, 52)), ("1", at(10, 10, 0))] {
        let at_last = instant_by_labels(&copies, query, last);
        let (_, v) = at_last
            .iter()
            .find(|(l, _)| cpu(l) == c)
            .unwrap_or_else(|| panic!("cpu={c}: no {query} at its last row"));
        assert!(close(v.1, 60_000.0), "cpu={c}: {v:?} at its last row");
        own.insert(c.to_string(), v.1);
    }
    let t = at(10, 10, 2);
    let got = instant_by_labels(&copies, query, t);
    let got: BTreeMap<String, f64> = got.iter().map(|(l, v)| (cpu(l), v.1)).collect();
    assert_eq!(
        got.keys().collect::<Vec<_>>(),
        own.keys().collect::<Vec<_>>()
    );
    for (c, v) in &got {
        assert!(close(*v, own[c]), "cpu={c}: instant {v} against {}", own[c]);
    }
    for path in [Path_::Batched, Path_::PerSeries] {
        for (how, start) in [("instant", t), ("range", at(10, 9, 0))] {
            let got = by_labels(&copies, query, (start, t, 1.0), path);
            for (c, want) in &own {
                let v = got
                    .iter()
                    .find(|(l, _)| cpu(l) == *c)
                    .and_then(|(_, p)| p.last())
                    .filter(|p| ns(p.0) == t)
                    .map(|p| p.1);
                assert!(
                    v.is_some_and(|v| close(v, *want)),
                    "cpu={c} ({path:?}, {how}): {v:?} against {want}"
                );
            }
        }
    }
}

/// One process recorded by two sources with rows every 5 s: a to 10:05:00
/// and b to 10:04:00 and again from 10:05:20. From 0.5 to 3.5 s after
/// 10:05:00, an instant has a `rate` and an `increase`, held at a's last
/// row though b reads on after the range's end: the `increase` there is
/// the one at 10:05:00, and the held `rate` times the minute. A range
/// ending there, on the batched and the per-series path, has the same
/// points for both, the last past 10:05:00 once a grid time is. With a
/// ending at 10:04:10 instead, too far from the range's end to be held,
/// neither has a point past 10:05:00.
#[test]
fn an_increase_is_held_where_another_member_has_a_hole_over_the_end() {
    let dir = tempfile::tempdir().unwrap();
    let z = at(10, 0, 0);
    let source = |rows: Vec<u64>| {
        spec(&[("host", "a")], &[("e1", z)], rows, |ts| Read {
            counters: vec![("cpu_cycles", 10_000_000_000_000 + varying(ts - BASE, 0.0))],
            gauges: Vec::new(),
            histograms: Vec::new(),
            window: MS,
        })
    };
    let b = || {
        let mut rows = rows(z, at(10, 4, 0), 5 * S);
        rows.extend(crate::rows(at(10, 5, 20), at(10, 10, 0), 5 * S));
        source(rows)
    };
    let close = |g: f64, w: f64| (g - w).abs() <= 1e-6 * w.abs().max(1.0);
    let rate = "rate(cpu_cycles[1m])";
    let increase = "increase(cpu_cycles[1m])";
    let last = at(10, 5, 0);
    for (a_to, held) in [(last, true), (at(10, 4, 10), false)] {
        let reader = archive(
            dir.path(),
            &format!("hole{held}"),
            &[source(rows(z, a_to, 5 * S)), b()],
        );
        let at_last = instant_by_labels(&reader, increase, last);
        for k in 1..=7 {
            let t = last + k * 500 * MS;
            let what = format!("a to {a_to}: {} ms after 10:05:00", k * 500);
            let r = instant_by_labels(&reader, rate, t);
            let i = instant_by_labels(&reader, increase, t);
            assert_eq!(r.len(), usize::from(held), "{what}: {rate} {r:?}");
            assert_eq!(i.len(), usize::from(held), "{what}: {increase} {i:?}");
            for (labels, (_, v)) in &i {
                let want = at_last[labels].1;
                assert!(close(*v, want), "{what}: {v} against {want} at 10:05:00");
                let r = r[labels].1;
                assert!(close(*v, r * 60.0), "{what}: {v} against rate {r} times 60");
            }
            // A range at a 1 s step: its grid times are whole seconds.
            for path in [Path_::Batched, Path_::PerSeries] {
                let times = |query| -> Vec<Vec<u64>> {
                    by_labels(&reader, query, (t - MIN, t, 1.0), path)
                        .values()
                        .map(|p| p.iter().map(|p| ns(p.0)).collect())
                        .collect()
                };
                let (r, i) = (times(rate), times(increase));
                assert_eq!(i, r, "{what} ({path:?}): point times");
                let past = r.iter().any(|p| p.last().is_some_and(|e| *e > last));
                assert_eq!(past, held && k >= 2, "{what} ({path:?}): {r:?}");
            }
        }
    }
}

/// A series whose first row in an epoch that follows a restart is exactly
/// two reaches (20 s, at rows every 5 s) after the epoch's start: host a
/// restarts at 10:05, its rows every 5 s 370 ms past the second, its new
/// epoch from its first row (10:05:00.37, `cpu="0"`'s), and `cpu="1"`
/// first read at 10:05:20.37. An `irate`'s one-step window that reaches
/// before that row starts at it, so a range at a 1 s step, on the batched
/// and the per-series path, and instant queries both have `cpu="1"`'s
/// first point after the restart at 10:05:21, not a step or an interval
/// later.
#[test]
fn an_irate_whose_first_row_is_two_reaches_into_the_epoch_starts_there() {
    let dir = tempfile::tempdir().unwrap();
    let restart = at(10, 5, 0);
    let first = restart + 370 * MS;
    let late = first + 20 * S;
    let read = move |ts: u64| {
        let value = |phase: f64| {
            if ts < restart {
                10_000_000_000_000 + varying(ts - BASE, phase)
            } else {
                5_000_000_000_000 + varying(ts - restart, phase)
            }
        };
        let mut counters = vec![("cpu_cycles/cpu=0", value(0.0))];
        if !(restart..late).contains(&ts) {
            counters.push(("cpu_cycles/cpu=1", value(1.3)));
        }
        Read {
            counters,
            gauges: Vec::new(),
            histograms: Vec::new(),
            window: MS,
        }
    };
    let reader = archive(
        dir.path(),
        "bound",
        &[spec(
            &[("host", "a")],
            &[("e1", at(10, 0, 0) + 370 * MS), ("e2", first)],
            rows(at(10, 0, 0) + 370 * MS, at(10, 10, 0), 5 * S),
            read,
        )],
    );
    let query = r#"irate(cpu_cycles{cpu="1"}[1m])"#;
    for path in [Path_::Batched, Path_::PerSeries] {
        let got = by_labels(&reader, query, (restart - 30 * S, restart + MIN, 1.0), path);
        let [(_, points)] = &got.into_iter().collect::<Vec<_>>()[..] else {
            panic!("{query} ({path:?}): not one series");
        };
        let first = points.iter().map(|p| ns(p.0)).find(|t| *t >= restart);
        assert_eq!(first, Some(restart + 21 * S), "{query} ({path:?})");
    }
    let first = (0..=40u64)
        .map(|k| restart + k * S)
        .find(|t| !instant_by_labels(&reader, query, *t).is_empty());
    assert_eq!(first, Some(restart + 21 * S), "{query} instants");
}

/// Two hosts with rows every 5 s from 10:00:00.37, host a restarting at
/// 10:05 with its new epoch from its first row, and host b not: a range
/// `irate` at a 1 s step from 10:00 has no point at 10:00:01 for either host,
/// whose one-step window starts before its first row and so has nothing to
/// read at its start; but it has one for host a at 10:05:01, where the
/// window is moved to the first row of the epoch that follows the restart.
/// A window is moved only in an epoch that follows another.
#[test]
fn an_irate_in_a_sources_first_epoch_keeps_its_window() {
    let dir = tempfile::tempdir().unwrap();
    let restart = at(10, 5, 0);
    let a = Restart {
        at: restart,
        down: 0,
        from_first_row: true,
        hole: None,
    };
    let reader = archive(
        dir.path(),
        "first-step",
        &[
            spaced_spec("a", 0.0, (5, 370), Some(a)),
            spaced_spec("b", 1.3, (5, 370), None),
        ],
    );
    let query = "irate(cpu_cycles[1m])";
    for path in [Path_::Batched, Path_::PerSeries] {
        let got = by_labels(&reader, query, (at(10, 0, 0), at(10, 6, 0), 1.0), path);
        let hosts: Vec<&str> = got.keys().map(|l| l["host"].as_str()).collect();
        assert_eq!(hosts, ["a", "b"], "{query} ({path:?})");
        for (labels, points) in &got {
            let first = points.first().map(|p| ns(p.0));
            assert!(
                first.is_some_and(|t| t > at(10, 0, 1)),
                "{query} {labels:?} ({path:?}): first point at {first:?}"
            );
        }
        let a = &got.iter().find(|(l, _)| l["host"] == "a").unwrap().1;
        assert!(
            a.iter().any(|p| ns(p.0) == restart + S),
            "{query} host a ({path:?}): no point at 10:05:01"
        );
    }
}

/// At explicit timestamps, an `irate`'s window (the gap from the preceding
/// timestamp) is not moved to the series' first row in a new epoch: with
/// rows every 5 s from 370 ms past the second and a restart at 10:05,
/// timestamps 3 s before it, 2 s after and 7 s after give a point at 7 s
/// only. The one at 2 s reaches back before the epoch's first row and has
/// nothing to read there; the one 3 s before reads past the old epoch's
/// last row, which is not held when another epoch follows.
#[test]
fn an_irate_at_explicit_timestamps_keeps_its_window_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let restart = at(10, 5, 0);
    let a = Restart {
        at: restart,
        down: 0,
        from_first_row: true,
        hole: None,
    };
    let reader = archive(
        dir.path(),
        "explicit",
        &[spaced_spec("a", 0.0, (5, 370), Some(a))],
    );
    let query = "irate(cpu_cycles[1m])";
    let ts = [restart - 3 * S, restart + 2 * S, restart + 7 * S];
    let opts = QueryOptions::default().with_eval_timestamps(Some(ts.to_vec().into()));
    for per_series in [false, true] {
        let result = reader
            .query_range_opts(
                query,
                ts[0] as f64 / 1e9,
                ts[2] as f64 / 1e9,
                1.0,
                &opts.clone().with_per_series_rates(per_series),
            )
            .unwrap();
        let [series] = &from_matrix(result)[..] else {
            panic!("{query} (per series {per_series}): not one series");
        };
        let times: Vec<u64> = series.points.iter().map(|p| ns(p.0)).collect();
        assert_eq!(times, [ts[2]], "{query} (per series {per_series})");
    }
}

/// A restart whose new epoch's first row follows the old epoch's last
/// within the join limit (rows stop at 10:04:59 and resume at 10:05:03,
/// more than twice the counter's 1 s interval but less than the range in
/// whole steps plus one step, 65 s): up to 10:04:55, `rate` and `increase` of
/// `cpu_cycles{host="a"}[1m:5s]` and `sum(cpu_cycles)[1m:5s]` at the
/// multiples of 5 s give what they give over the same rows with no
/// restart. At 10:05:00 they give less, by no more than a's increase over
/// the second after its last row: with no restart the gap of 4 s adds a's
/// increase across it, interpolated, a quarter of it by 10:05:00; across
/// the restart a's increase so far rises by nothing.
#[test]
fn a_first_row_within_the_join_limit_leaves_the_point_before_it_in_the_old_epoch() {
    let dir = tempfile::tempdir().unwrap();
    let r = at(10, 5, 0);
    let whole = (at(10, 0, 0), at(10, 10, 0));
    let down = Some((r - S, r + 3 * S));
    let b = || host_spec("b", 1.3, whole, &[], (None, None));
    let restarted = archive(
        dir.path(),
        "restarted",
        &[host_spec("a", 0.0, whole, &[r], (None, down)), b()],
    );
    let running = archive(
        dir.path(),
        "running",
        &[host_spec("a", 0.0, whole, &[], (None, down)), b()],
    );
    let window = (at(10, 2, 0), r, 1.0);
    for f in ["rate", "increase"] {
        for inner in ["cpu_cycles{host=\"a\"}", "sum(cpu_cycles)"] {
            let query = format!("{f}({inner}[1m:5s])");
            for path in [Path_::Batched, Path_::PerSeries] {
                let on_steps = |reader: &ArchiveReader| -> Vec<(f64, f64)> {
                    let all = by_labels(reader, &query, window, path);
                    let [(_, points)] = &all.into_iter().collect::<Vec<_>>()[..] else {
                        panic!("{query} ({path:?}): not one series");
                    };
                    points
                        .iter()
                        .copied()
                        .filter(|p| (ns(p.0) / S).is_multiple_of(5))
                        .collect()
                };
                let want = on_steps(&running);
                assert_eq!(want.last().map(|p| ns(p.0)), Some(r), "{query} ({path:?})");
                let got = on_steps(&restarted);
                assert_eq!(got.len(), want.len(), "{query} ({path:?})");
                let n = got.len() - 1;
                assert_eq!(got[..n], want[..n], "{query} ({path:?})");
                let (g, w) = (got[n].1, want[n].1);
                assert!(g <= w && g >= 0.95 * w, "{query} ({path:?}): {g} vs {w}");
            }
        }
    }
}

/// A restart whose new epoch holds no counter row until 10:07, two minutes
/// on, while its gauge rows go on: a point near the restart has the same
/// value in a range ending before 10:07 (where the new epoch's first row is
/// past the query's end and its lookahead), in a longer one, and as an
/// instant, with no spike.
#[test]
fn a_late_first_row_past_the_query_end_does_not_move_a_point() {
    let dir = tempfile::tempdir().unwrap();
    let restart = at(10, 5, 0);
    let span = (at(10, 0, 0), at(10, 10, 0));
    let quiet = Some((restart - S, at(10, 7, 0)));
    let reader = archive(
        dir.path(),
        "late",
        &[
            host_spec("a", 0.0, span, &[restart], (quiet, None)),
            host_spec("b", 1.3, span, &[], (None, None)),
        ],
    );
    let near = ((restart, restart + 40 * S), 5);
    let ranges = ((restart - 60 * S, restart + 60 * S), 30);
    for (f, limit) in [("rate", 4e6), ("irate", 4e6), ("increase", 4e6 * 60.0)] {
        let query = format!("{f}(sum(cpu_cycles)[1m:5s])");
        let full = assert_shorter_queries_agree(&reader, &query, near, ranges);
        let (t, v) = peak(&full);
        assert!(v <= limit, "{query}: {v} at {}", (ns(t) - at(10, 0, 0)) / S);
    }
}

/// An epoch that holds no counter row changes nothing: a source
/// whose epoch e2 (10:05:00 to 10:05:05, gauge rows only) sits between e1
/// and e3 gives the same points of `rate`, `increase` and `irate` of
/// `cpu_cycles[1m:7s]` and of `sum(cpu_cycles)[1m:5s]` as the same rows
/// with e2's span in e1. The inner point at 10:05:03 (a multiple of 7 s)
/// reads e1's last row, which e3's first row follows 6 s later, within the
/// join limit (the range in whole steps plus one step: 70 s at `[1m:7s]`,
/// 65 s at `[1m:5s]`).
#[test]
fn an_epoch_with_no_counter_row_keeps_the_points_that_read_the_one_before() {
    let dir = tempfile::tempdir().unwrap();
    let restart = at(10, 5, 0);
    let resume = restart + 5 * S;
    // Inner points of `[1m:7s]` are at absolute multiples of 7 s.
    assert_eq!((restart / S + 3) % 7, 0);
    let read = move |ts: u64| Read {
        counters: match ts {
            t if t < restart => vec![("cpu_cycles", 10_000_000_000_000 + varying(t - BASE, 0.0))],
            t if t < resume => Vec::new(),
            t => vec![("cpu_cycles", 5_000_000_000_000 + varying(t - resume, 0.0))],
        },
        gauges: vec![("g", 1)],
        histograms: Vec::new(),
        window: MS,
    };
    let rows = || rows(at(10, 0, 0), at(10, 10, 0), S);
    let b = || host_spec("b", 1.3, (at(10, 0, 0), at(10, 10, 0)), &[], (None, None));
    let three = archive(
        dir.path(),
        "three",
        &[
            spec(
                &[("host", "a")],
                &[("e1", at(10, 0, 0)), ("e2", restart), ("e3", resume)],
                rows(),
                read,
            ),
            b(),
        ],
    );
    let two = archive(
        dir.path(),
        "two",
        &[
            spec(
                &[("host", "a")],
                &[("e1", at(10, 0, 0)), ("e3", resume)],
                rows(),
                read,
            ),
            b(),
        ],
    );
    let window = (at(10, 2, 0), at(10, 9, 0), 1.0);
    for f in ["rate", "increase", "irate"] {
        for inner in ["cpu_cycles{host=\"a\"}[1m:7s]", "sum(cpu_cycles)[1m:5s]"] {
            let query = format!("{f}({inner})");
            for path in [Path_::Batched, Path_::PerSeries] {
                let want = by_labels(&two, &query, window, path);
                assert!(!want.is_empty(), "{query}");
                assert_eq!(
                    by_labels(&three, &query, window, path),
                    want,
                    "{query} ({path:?})"
                );
            }
        }
    }
}

/// A source whose rows end at 10:05 with no later epoch (host b leaving),
/// beside a that runs on: `sum(cpu_cycles)` drops by b's count there, and
/// that drop is no reset. Whether or not another source (c) restarts, so
/// that the sources form a process group, `rate`, `increase` and `irate` of
/// `sum(cpu_cycles)[1m:5s]` stay within the sum's rate and instants and
/// short ranges give the range's points.
#[test]
fn a_source_that_leaves_reads_no_reset() {
    let dir = tempfile::tempdir().unwrap();
    let r = at(10, 5, 0);
    let whole = (at(10, 0, 0), at(10, 10, 0));
    let a = || host_spec("a", 0.0, whole, &[], (None, None));
    let b = || host_spec("b", 1.3, (at(10, 0, 0), r), &[], (None, None));
    let c = || host_spec("c", 2.1, whole, &[at(10, 3, 0)], (None, None));
    for (name, specs, limit) in [
        ("alone", vec![a(), b()], 4e6),
        ("grouped", vec![a(), b(), c()], 6e6),
    ] {
        let reader = archive(dir.path(), name, &specs);
        for (f, scale) in [("rate", 1.0), ("irate", 1.0), ("increase", 60.0)] {
            let query = format!("{f}(sum(cpu_cycles)[1m:5s])");
            let full = assert_shorter_queries_agree(
                &reader,
                &query,
                ((r - 20 * S, r + 40 * S), 5),
                ((r - 60 * S, r + 30 * S), 30),
            );
            let (t, v) = peak(&full);
            assert!(
                v <= limit * scale,
                "{name}: {query}: {v} at {}",
                (ns(t) - at(10, 0, 0)) / S
            );
        }
    }
}

/// A source whose first row is at 10:05 (host b joining), beside a that has
/// run from 10:00: `sum(cpu_cycles)` rises by b's count there, and that
/// rise is no increase. Whether or not another source (c) restarts, `rate`,
/// `increase` and `irate` of `sum(cpu_cycles)[1m:5s]` stay within the sum's
/// rate and instants and short ranges give the range's points.
#[test]
fn a_source_that_joins_adds_nothing_at_its_first_row() {
    let dir = tempfile::tempdir().unwrap();
    let r = at(10, 5, 0);
    let whole = (at(10, 0, 0), at(10, 10, 0));
    let a = || host_spec("a", 0.0, whole, &[], (None, None));
    let b = || host_spec("b", 1.3, (r, at(10, 10, 0)), &[], (None, None));
    let c = || host_spec("c", 2.1, whole, &[at(10, 3, 0)], (None, None));
    for (name, specs, limit) in [
        ("alone", vec![a(), b()], 4e6),
        ("grouped", vec![a(), b(), c()], 6e6),
    ] {
        let reader = archive(dir.path(), name, &specs);
        for (f, scale) in [("rate", 1.0), ("irate", 1.0), ("increase", 60.0)] {
            let query = format!("{f}(sum(cpu_cycles)[1m:5s])");
            let full = assert_shorter_queries_agree(
                &reader,
                &query,
                ((r - 20 * S, r + 40 * S), 5),
                ((r - 60 * S, r + 30 * S), 30),
            );
            let (t, v) = peak(&full);
            assert!(
                v <= limit * scale,
                "{name}: {query}: {v} at {}",
                (ns(t) - at(10, 0, 0)) / S
            );
        }
    }
}

/// Two restarts of one source 210 s apart (10:03:30 and 10:07:00): each
/// adds nothing to the series its source feeds, so `rate`, `increase` and
/// `irate` of `cpu_cycles[1m:5s]` and of `sum(cpu_cycles)[1m:5s]` stay
/// within the counters' rate.
#[test]
fn two_restarts_far_apart_each_add_nothing_to_what_they_feed() {
    let dir = tempfile::tempdir().unwrap();
    let whole = (at(10, 0, 0), at(10, 10, 0));
    let reader = archive(
        dir.path(),
        "twice",
        &[
            host_spec(
                "a",
                0.0,
                whole,
                &[at(10, 3, 30), at(10, 7, 0)],
                (None, None),
            ),
            host_spec("b", 1.3, whole, &[], (None, None)),
        ],
    );
    let window = (at(10, 2, 0), at(10, 9, 0), 1.0);
    for (f, scale) in [("rate", 1.0), ("irate", 1.0), ("increase", 60.0)] {
        for (inner, limit) in [("cpu_cycles", 2e6), ("sum(cpu_cycles)", 4e6)] {
            let query = format!("{f}({inner}[1m:5s])");
            for path in [Path_::Batched, Path_::PerSeries] {
                let got = by_labels(&reader, &query, window, path);
                assert!(!got.is_empty(), "{query}");
                let (t, v) = peak(&got);
                assert!(
                    v <= limit * scale,
                    "{query} ({path:?}): {v} at {}",
                    (ns(t) - at(10, 0, 0)) / S
                );
            }
        }
    }
}

/// Neither a gap inside one producer epoch nor the end of a partial copy
/// of a source is where its rows stop: with host a's rows missing for 12 s
/// at 10:05 inside its one epoch, `rate`, `increase` and `irate` of
/// `cpu_cycles{host="a"}[1m:5s]` give the points they give over a alone;
/// with each source beside a copy of its rows from 10:03 to 10:07 (listed
/// after the whole, or before it), those of `cpu_cycles{host="b"}`,
/// and `sum(cpu_cycles)` give the points they give over the sources
/// without the copies.
#[test]
fn a_gap_inside_an_epoch_and_a_copys_end_are_no_stop() {
    let dir = tempfile::tempdir().unwrap();
    let r = at(10, 5, 0);
    let whole = (at(10, 0, 0), at(10, 10, 0));
    let gappy = || host_spec("a", 0.0, whole, &[], (None, Some((r - S, r + 12 * S))));
    let b = || host_spec("b", 1.3, whole, &[at(10, 4, 0)], (None, None));
    let alone = archive(dir.path(), "alone", &[gappy()]);
    let beside = archive(dir.path(), "beside", &[gappy(), b()]);
    let window = (at(10, 2, 0), at(10, 9, 0), 1.0);
    for f in ["rate", "increase", "irate"] {
        let query = format!("{f}(cpu_cycles{{host=\"a\"}}[1m:5s])");
        for path in [Path_::Batched, Path_::PerSeries] {
            let want = by_labels(&alone, &query, window, path);
            assert!(!want.is_empty(), "{query}");
            assert_eq!(
                by_labels(&beside, &query, window, path),
                want,
                "{query} ({path:?})"
            );
        }
    }
    let plain = dir.path().join("plain.dendro");
    write(
        &plain,
        &[host_spec("a", 0.0, whole, &[r], (None, None)), b()],
    );
    // The partial copy after the whole, and before it.
    let part = Some((at(10, 3, 0), at(10, 7, 0)));
    let after = dir.path().join("after.dendro");
    combine(&after, &[(&plain, None), (&plain, part)]);
    let before = dir.path().join("before.dendro");
    combine(&before, &[(&plain, part), (&plain, None)]);
    let plain = open(&plain);
    for copied in [open(&after), open(&before)] {
        for f in ["rate", "increase", "irate"] {
            for inner in ["cpu_cycles{host=\"b\"}", "sum(cpu_cycles)"] {
                let query = format!("{f}({inner}[1m:5s])");
                for path in [Path_::Batched, Path_::PerSeries] {
                    let want = by_labels(&plain, &query, window, path);
                    assert!(!want.is_empty(), "{query}");
                    assert_eq!(
                        by_labels(&copied, &query, window, path),
                        want,
                        "{query} ({path:?})"
                    );
                }
            }
        }
    }
}

/// A row of an epoch followed by the next within twice the counter's
/// interval is no stop, when the rows are further apart than a step and
/// the range: with rows every 150 s (the counter's interval, so rows up to
/// 300 s apart are no hole), host a's from 10:00:00 and host b's from
/// 10:00:30, so that the hosts' last rows differ, `rate`, `increase` and
/// `irate` of `cpu_cycles[1m:5s]` and `sum(cpu_cycles)[1m:5s]` give the
/// 7-minute range's points as instants every 5 s and as 30 s ranges: a
/// short query reads rows up to the range and a step, or twice the
/// counter's interval if longer, plus twice the interval, past its ends.
#[test]
fn rows_further_apart_than_the_range_are_no_stop() {
    let dir = tempfile::tempdir().unwrap();
    let sparse = |host: &'static str, phase: f64, first: u64| {
        let mut s = host_spec(host, phase, (first, at(10, 10, 0)), &[], (None, None));
        s.rows = rows(first, at(10, 10, 0), 150 * S);
        s
    };
    let reader = archive(
        dir.path(),
        "sparse",
        &[
            sparse("a", 0.0, at(10, 0, 0)),
            sparse("b", 1.3, at(10, 0, 30)),
        ],
    );
    for f in ["rate", "increase", "irate"] {
        for inner in ["cpu_cycles", "sum(cpu_cycles)"] {
            let query = format!("{f}({inner}[1m:5s])");
            let full = assert_shorter_queries_agree(
                &reader,
                &query,
                ((at(10, 3, 0), at(10, 6, 0)), 5),
                ((at(10, 3, 0), at(10, 6, 0)), 30),
            );
            assert!(!full.is_empty(), "{query}");
        }
    }
}

/// A source of `cpu_cycles{host, cpu}` (`cpu` 0 and 1) counting at varying
/// rates ([`varying`], `phase`), with rows every `every` from `offset`
/// past 10:00 to 10:10. With `restart`, `(r, down, late)`: its producer
/// restarts at `r`, its rows stop from `r` to `r + down`, and `cpu="1"` has
/// no row from `r` to `r + late` (at least `down`). The counters start
/// again from 5e12 and 1.67e12, below the 1e13 and 3.3e12 before.
fn cpu_host_spec(
    host: &'static str,
    phase: f64,
    (offset, every): (u64, u64),
    restart: Option<(u64, u64, u64)>,
) -> Spec {
    let from = at(10, 0, 0) + offset;
    let mut epochs = vec![("e1", from)];
    if let Some((r, ..)) = restart {
        epochs.push(("e2", r));
    }
    let read = move |ts: u64| {
        let (base, start) = match restart {
            Some((r, ..)) if ts >= r => (5_000_000_000_000, r),
            _ => (10_000_000_000_000, from),
        };
        let mut counters = vec![("cpu_cycles/cpu=0", base + varying(ts - start, phase))];
        if restart.is_none_or(|(r, _, late)| ts < r || ts >= r + late) {
            counters.push((
                "cpu_cycles/cpu=1",
                base / 3 + varying(ts - start, phase + 0.7),
            ));
        }
        Read {
            counters,
            gauges: vec![("g", 1)],
            histograms: Vec::new(),
            window: MS,
        }
    };
    let rows = rows(from, at(10, 10, 0), every)
        .into_iter()
        .filter(|t| restart.is_none_or(|(r, down, _)| *t < r || *t >= r + down))
        .collect();
    spec(&[("host", host)], &epochs, rows, read)
}

/// `series`' points of host `host`.
fn of_host(series: &BTreeMap<Labels, Vec<(f64, f64)>>, host: &str) -> Vec<(f64, f64)> {
    let mut of = series
        .iter()
        .filter(|(l, _)| l.get("host").is_some_and(|h| h == host));
    let (_, points) = of
        .next()
        .unwrap_or_else(|| panic!("no series of host {host}"));
    assert!(of.next().is_none(), "two series of host {host}");
    points.clone()
}

/// `got` and `want` have points at the same times, of the same values to
/// within 1e-9 of each.
fn assert_points_close(got: &[(f64, f64)], want: &[(f64, f64)], what: &str) {
    let close = |g: f64, w: f64| (g - w).abs() <= 1e-9 * w.abs().max(1.0);
    let at_s = |t: f64| (ns(t) - at(10, 0, 0)) / S;
    for (g, w) in got.iter().zip(want) {
        assert!(
            g.0 == w.0 && close(g.1, w.1),
            "{what}: {:?} at +{}s against {:?} at +{}s",
            g.1,
            at_s(g.0),
            w.1,
            at_s(w.0)
        );
    }
    assert_eq!(got.len(), want.len(), "{what}: the number of points");
}

/// Hosts a, b and c with rows off the step grid (every 7 s from 10:00, and
/// every second at 370 ms past it); a restarts at 10:05:00 and c at
/// 10:06:30, each with its rows stopped for 12 s, and b never restarts.
/// Host b's series of `rate` and `irate` of `sum by (host) (...)[1m:5s]`
/// is the same as over the same archive with no restart, and each instant
/// from 10:04 to 10:08:20 gives the 10:02 to 10:09 range's point.
#[test]
fn a_restart_leaves_another_hosts_series_alone_with_rows_off_the_grid() {
    let dir = tempfile::tempdir().unwrap();
    let (ra, rc) = (at(10, 5, 0), at(10, 6, 30));
    let window = (at(10, 2, 0), at(10, 9, 0), 1.0);
    for (name, rows) in [("seven", (0, 7 * S)), ("offset", (370 * MS, S))] {
        let specs = |restarts: bool| {
            vec![
                cpu_host_spec("a", 0.0, rows, restarts.then_some((ra, 12 * S, 12 * S))),
                cpu_host_spec("b", 1.0, rows, None),
                cpu_host_spec("c", 2.0, rows, restarts.then_some((rc, 12 * S, 12 * S))),
            ]
        };
        let with = archive(dir.path(), &format!("{name}-with"), &specs(true));
        let without = archive(dir.path(), &format!("{name}-without"), &specs(false));
        for query in [
            "rate(sum by (host) (rate(cpu_cycles[1m]))[1m:5s])",
            "irate(sum by (host) (rate(cpu_cycles[1m]))[1m:5s])",
            "rate(sum by (host) (irate(cpu_cycles[10s]))[1m:5s])",
        ] {
            for path in [Path_::Batched, Path_::PerSeries] {
                let got = of_host(&by_labels(&with, query, window, path), "b");
                let want = of_host(&by_labels(&without, query, window, path), "b");
                assert!(!want.is_empty(), "{name}: {query}");
                assert_points_close(
                    &got,
                    &want,
                    &format!("{name}: {query} ({path:?}), host b with and without restarts"),
                );
            }
            let full = of_host(&by_labels(&with, query, window, Path_::Batched), "b");
            let mut t = at(10, 4, 0);
            while t <= at(10, 8, 20) {
                let got: Vec<(f64, f64)> = instant_by_labels(&with, query, t)
                    .into_iter()
                    .filter(|(l, _)| l.get("host").is_some_and(|h| h == "b"))
                    .map(|(_, p)| p)
                    .collect();
                let want: Vec<(f64, f64)> = full.iter().copied().filter(|p| ns(p.0) == t).collect();
                assert_points_close(
                    &got,
                    &want,
                    &format!("{name}: {query}, host b at +{}s", (t - at(10, 0, 0)) / S),
                );
                t += S;
            }
        }
    }
}

/// A restart of host a at 10:05:00 after which `cpu="0"` is back at
/// 10:05:03 and `cpu="1"` only at 10:07:10. Each series' first row in the
/// new epoch is read within the epoch whatever the query's end, so
/// `cpu="1"`'s series of
/// `irate(max_over_time(rate(cpu_cycles[1m])[30s:5s])[1m:5s])` gives the
/// 10:02 to 10:09 range's points in instants and short ranges too.
#[test]
fn a_late_series_first_row_does_not_depend_on_the_query_end() {
    let dir = tempfile::tempdir().unwrap();
    let r = at(10, 5, 0);
    let reader = archive(
        dir.path(),
        "late",
        &[
            cpu_host_spec("a", 0.0, (0, S), Some((r, 3 * S, 130 * S))),
            cpu_host_spec("b", 1.0, (0, S), None),
        ],
    );
    assert_shorter_queries_agree(
        &reader,
        "irate(max_over_time(rate(cpu_cycles[1m])[30s:5s])[1m:5s])",
        ((r - 5 * S, r + 60 * S), 1),
        ((r - 60 * S, r + 60 * S), 30),
    );
}

/// A restart after which one series' first row (`cpu="1"`, 8 s on) is
/// after the other's: `rate`, `increase` and `irate` of
/// `cpu_cycles[1m:5s]` over ranges starting from 55 s to 75 s after the
/// restart give the 7-minute range's points.
#[test]
fn a_late_series_after_a_restart_gives_the_same_points_in_a_query_starting_there() {
    let dir = tempfile::tempdir().unwrap();
    let restart = at(10, 5, 0);
    let late = 8;
    let read = move |ts: u64| {
        let value = |phase: f64| {
            if ts < restart {
                10_000_000_000_000 + varying(ts - BASE, phase)
            } else {
                5_000_000_000_000 + varying(ts - restart, phase)
            }
        };
        let mut counters = vec![("cpu_cycles/cpu=0", value(0.0))];
        if !(restart - S < ts && ts < restart + late * S) {
            counters.push(("cpu_cycles/cpu=1", value(1.3)));
        }
        Read {
            counters,
            gauges: Vec::new(),
            histograms: Vec::new(),
            window: MS,
        }
    };
    let reader = archive(
        dir.path(),
        "late_series",
        &[spec(
            &[("host", "a")],
            &[("e1", at(10, 0, 0)), ("e2", restart)],
            rows(at(10, 0, 0), at(10, 10, 0), S),
            read,
        )],
    );
    for (f, inner) in [
        ("rate", "cpu_cycles"),
        ("increase", "cpu_cycles"),
        ("irate", "cpu_cycles"),
    ] {
        let query = format!("{f}({inner}[1m:5s])");
        let full = by_labels(
            &reader,
            &query,
            (at(10, 2, 0), at(10, 9, 0), 1.0),
            Path_::Batched,
        );
        for start in (restart + 55 * S..=restart + 75 * S).step_by(S as usize) {
            let end = start + 30 * S;
            for path in [Path_::Batched, Path_::PerSeries] {
                let got = by_labels(&reader, &query, (start, end, 1.0), path);
                for (labels, pts) in &got {
                    let want: Vec<(f64, f64)> = full[labels]
                        .iter()
                        .copied()
                        .filter(|p| ns(p.0) >= start && ns(p.0) <= end)
                        .collect();
                    assert_eq!(
                        pts.len(),
                        want.len(),
                        "{query} {labels:?} from {} ({path:?})",
                        (start - restart) / S
                    );
                    for (g, w) in pts.iter().zip(&want) {
                        assert!(
                            g.0 == w.0 && (g.1 - w.1).abs() <= 1e-9 * w.1.abs().max(1.0),
                            "{query} {labels:?} from {} ({path:?}): {g:?} against {w:?}",
                            (start - restart) / S
                        );
                    }
                }
            }
        }
    }
}

/// 40 sources restarting 3 s apart from 10:04: `rate`, `increase` and
/// `irate` of `cpu_cycles[1m:5s]` and `rate` of `sum by (zone)
/// (cpu_cycles)[1m:5s]` give the 7-minute range's points as instants every
/// 5 s and as 30 s ranges.
#[test]
fn many_restarts_give_the_same_points_whatever_the_query_length() {
    let dir = tempfile::tempdir().unwrap();
    let whole = (at(10, 0, 0), at(10, 10, 0));
    const HOSTS: [&str; 40] = [
        "h00", "h01", "h02", "h03", "h04", "h05", "h06", "h07", "h08", "h09", "h10", "h11", "h12",
        "h13", "h14", "h15", "h16", "h17", "h18", "h19", "h20", "h21", "h22", "h23", "h24", "h25",
        "h26", "h27", "h28", "h29", "h30", "h31", "h32", "h33", "h34", "h35", "h36", "h37", "h38",
        "h39",
    ];
    let specs: Vec<Spec> = HOSTS
        .iter()
        .enumerate()
        .map(|(i, host)| {
            let mut s = host_spec(
                host,
                i as f64 * 0.37,
                whole,
                &[at(10, 4, 0) + i as u64 * 3 * S],
                (None, None),
            );
            s.labels.push(("zone", ["z0", "z1"][i % 2]));
            s
        })
        .collect();
    let reader = archive(dir.path(), "forty", &specs);
    for query in [
        "rate(cpu_cycles[1m:5s])",
        "increase(cpu_cycles[1m:5s])",
        "irate(cpu_cycles[1m:5s])",
        "rate(sum by (zone) (cpu_cycles)[1m:5s])",
    ] {
        let full = assert_shorter_queries_agree(
            &reader,
            query,
            ((at(10, 3, 0), at(10, 8, 0)), 5),
            ((at(10, 3, 0), at(10, 7, 30)), 30),
        );
        assert_eq!(
            full.len(),
            if query.contains("zone") { 2 } else { 40 },
            "{query}"
        );
    }
}

/// `increase` of a subquery after a restart counts the old epoch's increase
/// up to its last row, as the selector's `increase` sums each epoch's
/// part: inside the subquery the counter reads its own increase so far,
/// which rises by nothing across the restart. On the restart fixture
/// (1000/s, restarting at 10:05), at 10:05:05 `increase(cpu_cycles[1m:5s])`
/// is 59000, as `increase(cpu_cycles[1m])` and `[1m:1s]` are.
#[test]
fn increase_of_a_subquery_after_a_restart_counts_from_inner_point_to_inner_point() {
    let dir = tempfile::tempdir().unwrap();
    let (reader, restart) = restart_fixture(dir.path());
    let t = restart + 5 * S;
    let window = (t, t, 1.0);
    for (query, want) in [
        ("increase(cpu_cycles[1m:5s])", 59000.0),
        ("increase(cpu_cycles[1m:1s])", 59000.0),
        ("increase(cpu_cycles[1m])", 59000.0),
    ] {
        let s = one_series(&reader, query, window);
        assert_eq!(s.points.len(), 1, "{query}");
        let got = s.points[0].1;
        assert!((got - want).abs() < 1e-6, "{query}: {got}");
    }
}

/// `increase` of a subquery across a restart sums each epoch's own
/// increase within the window, as `increase` of the selector sums each
/// epoch's: with an inner point at each row (`[1m:1s]`), of a counter
/// whose rate varies, the two agree at every second.
#[test]
fn increase_of_a_subquery_across_a_restart_agrees_with_the_selector() {
    let dir = tempfile::tempdir().unwrap();
    let restart = at(10, 5, 0);
    let reader = archive(
        dir.path(),
        "sum",
        &[varying_spec("a", 0.0, &[restart], None)],
    );
    let window = (restart - 30 * S, restart + 90 * S, 1.0);
    let selector = one_series(&reader, "increase(cpu_cycles[1m])", window);
    let subquery = one_series(&reader, "increase(cpu_cycles[1m:1s])", window);
    let mut compared = 0;
    for &(t, want) in &selector.points {
        let Some(got) = subquery.points.iter().find(|p| p.0 == t).map(|p| p.1) else {
            panic!("no point at {}", (ns(t) - BASE) / S);
        };
        assert!(
            (got - want).abs() <= 1e-9 * want.abs(),
            "at {}: {got}, the selector {want}",
            (ns(t) - BASE) / S
        );
        compared += 1;
    }
    assert!(compared > 100, "{compared}");
}

/// `irate` of a subquery, at an instant query whose inner points end
/// before a restart, does not take the next epoch's first inner point past
/// them for the data going on, so it gives what a range query gives there:
/// nothing from a step past the last inner point. This holds with a gap of
/// 50 s spanning the restart (rows from 10:04:35 to 10:05:25 missing) and
/// with an epoch of one row between two restarts (10:05 and 10:05:30, no
/// rows between).
#[test]
fn irate_of_a_subquery_does_not_look_ahead_into_a_later_epoch() {
    let dir = tempfile::tempdir().unwrap();
    let restart = at(10, 5, 0);
    let gap = archive(
        dir.path(),
        "gap",
        &[varying_spec(
            "a",
            0.0,
            &[restart],
            Some((restart - 25 * S, restart + 25 * S)),
        )],
    );
    for f in ["irate", "rate", "increase"] {
        let query = format!("{f}(cpu_cycles[1m:5s])");
        assert_start_and_end_independent(&gap, &query, &[restart - 25 * S, restart + 25 * S]);
    }
    let reader = archive(
        dir.path(),
        "one_row",
        &[varying_spec(
            "a",
            0.0,
            &[restart, restart + 30 * S],
            Some((restart, restart + 30 * S)),
        )],
    );
    for f in ["irate", "rate", "increase"] {
        let query = format!("{f}(cpu_cycles[1m:5s])");
        assert_start_and_end_independent(&reader, &query, &[restart, restart + 30 * S]);
    }
}

/// Case 3: a recording of agent A and a hindsight buffer's recording of
/// part of it (two uuids, one epoch): `sum(rate(cpu_cycles[1m]))` equals
/// the record's alone.
#[test]
fn a_record_and_a_dump_count_once() {
    let dir = tempfile::tempdir().unwrap();
    let record = dir.path().join("record.dendro");
    write(
        &record,
        &[spec(
            &[("host", "a"), ("source", "rezolus")],
            &[("e", at(10, 0, 0))],
            rows(at(10, 0, 0), at(10, 30, 0), S),
            cycles,
        )],
    );
    let buffer = dir.path().join("buffer.dendro");
    write(
        &buffer,
        &[spec(
            &[("host", "a"), ("source", "rezolus")],
            &[("e", at(10, 0, 0))],
            rows(at(10, 5, 0), at(10, 20, 0), S),
            cycles,
        )],
    );
    let both = dir.path().join("both.dendro");
    combine(
        &both,
        &[
            (&record, None),
            (&buffer, Some((at(10, 8, 0), at(10, 12, 0)))),
        ],
    );
    let union = open(&both);
    assert_eq!(union.sources().len(), 2);
    assert_eq!(union.read_groups().len(), 1);
    let window = (at(10, 2, 0), at(10, 28, 0), 1.0);
    let want = one_series(&open(&record), "sum(rate(cpu_cycles[1m]))", window);
    let got = one_series(&union, "sum(rate(cpu_cycles[1m]))", window);
    assert_eq!(got.points, want.points);
}

/// Case 3: two dumps of one hindsight buffer (one uuid) covering 10:00 to
/// 10:05 and 10:20 to 10:25 are one recording with a gap between them.
#[test]
fn two_dumps_of_one_buffer_are_one_recording_with_a_gap() {
    let dir = tempfile::tempdir().unwrap();
    let buffer = dir.path().join("buffer.dendro");
    write(
        &buffer,
        &[spec(
            &[("host", "a")],
            &[("e", at(10, 0, 0))],
            rows(at(10, 0, 0), at(10, 30, 0), S),
            cycles,
        )],
    );
    let dumps = dir.path().join("dumps.dendro");
    combine(
        &dumps,
        &[
            (&buffer, Some((at(10, 0, 0), at(10, 5, 0)))),
            (&buffer, Some((at(10, 20, 0), at(10, 25, 0)))),
        ],
    );
    let reader = open(&dumps);
    assert_eq!(reader.read_groups().len(), 1);
    let window = (at(10, 0, 0), at(10, 28, 0), 1.0);
    let s = one_series(&reader, "rate(cpu_cycles[1m])", window);
    let spans: Vec<(u64, u64)> = reader
        .sources()
        .iter()
        .map(|s| s.span_ns.unwrap())
        .collect();
    // Points only where a dump holds rows, and every one at the true rate.
    for &(t, v) in &s.points {
        let t = ns(t);
        assert!(
            spans.iter().any(|&(a, b)| a <= t && t <= b + S),
            "a point at {t} in the gap"
        );
        assert!((v - 1000.0).abs() < 1e-6);
    }
    assert!(s.points.iter().any(|p| ns(p.0) < at(10, 10, 0)));
    assert!(s.points.iter().any(|p| ns(p.0) > at(10, 20, 0)));
    assert!(!s
        .points
        .iter()
        .any(|p| (at(10, 12, 0)..at(10, 18, 0)).contains(&ns(p.0))));
}

/// `increase` over a process group sums its members' parts of the window:
/// across a restart (a source with two producer epochs, one member each) a
/// counter at 1000/s restarted at 10:05 gives, at 10:05:20, the 39,000 the
/// first epoch read from 10:04:20 to its last row at 10:04:59 and the 20,000
/// the second read from 10:05 (the second between them, across the
/// restart, neither read), and 60,000 once the window is past the restart.
/// Each path gives the same.
#[test]
fn increase_across_a_restart_sums_each_epochs_part() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("restart.dendro");
    let restart = at(10, 5, 0);
    let read = move |ts: u64| {
        let value = if ts < restart {
            10_000_000_000 + (ts - BASE) / MS
        } else {
            5_000_000_000 + (ts - restart) / MS
        };
        Read {
            counters: vec![("cpu_cycles", value)],
            gauges: Vec::new(),
            histograms: Vec::new(),
            window: MS,
        }
    };
    write(
        &path,
        &[spec(
            &[("host", "a")],
            &[("e1", at(10, 0, 0)), ("e2", restart)],
            rows(at(10, 0, 0), at(10, 10, 0), S),
            read,
        )],
    );
    let reader = open(&path);
    let s = one_series(
        &reader,
        "increase(cpu_cycles[1m])",
        (at(10, 5, 20), at(10, 7, 0), 1.0),
    );
    let value = |t: u64| s.points.iter().find(|p| ns(p.0) == t).map(|p| p.1);
    assert_eq!(value(at(10, 5, 20)), Some(59_000.0));
    assert_eq!(value(at(10, 7, 0)), Some(60_000.0));
}

/// A record and a dump of one process (two sources of one producer epoch),
/// for `increase`.
fn record_and_dump(dir: &Path, record_rows: Vec<u64>, dump_rows: Vec<u64>) -> ArchiveReader {
    record_and_dump_of(dir, record_rows, dump_rows, cycles)
}

/// [`record_and_dump`] with each row from `read`.
fn record_and_dump_of(
    dir: &Path,
    record_rows: Vec<u64>,
    dump_rows: Vec<u64>,
    read: fn(u64) -> Read,
) -> ArchiveReader {
    let record = dir.join("record.dendro");
    let one = |path: &Path, rows: Vec<u64>| {
        write(
            path,
            &[spec(
                &[("host", "a"), ("source", "rezolus")],
                &[("e", at(10, 0, 0))],
                rows,
                read,
            )],
        )
    };
    one(&record, record_rows);
    let buffer = dir.join("buffer.dendro");
    one(&buffer, dump_rows);
    let both = dir.join("both.dendro");
    combine(&both, &[(&record, None), (&buffer, None)]);
    let union = open(&both);
    assert_eq!(union.read_groups().len(), 1);
    union
}

/// Over a record to 10:10 and a dump from 10:05 to 10:20 of one process,
/// `increase` counts the whole window where the record's rows end and the
/// dump answers: a counter at 1000/s gives 60,000 at every point.
#[test]
fn increase_over_a_record_and_a_dump_counts_the_whole_window() {
    let dir = tempfile::tempdir().unwrap();
    let union = record_and_dump(
        dir.path(),
        rows(at(10, 0, 0), at(10, 10, 0), S),
        rows(at(10, 5, 0), at(10, 20, 0), S),
    );
    let s = one_series(
        &union,
        "increase(cpu_cycles[1m])",
        (at(10, 8, 0), at(10, 15, 0), 1.0),
    );
    assert!(s.points.iter().any(|p| ns(p.0) == at(10, 10, 30)));
    for &(t, v) in &s.points {
        assert!(
            (v - 60_000.0).abs() < 1e-6,
            "at {}: {v}",
            t - BASE as f64 / 1e9
        );
    }
}

/// Over a record to 10:10 and a dump from 10:05 to 10:20 of one process,
/// the range functions read each member as `deriv` does: where the record's
/// rows end the dump answers, so over 10 s of the gauge `g` (the row's
/// second, a row a second) every point from 10:08 to 10:15 has 11 rows:
/// 10 changes, a `delta` of 10, no reset, and a line predicting 60 more a
/// minute on. At 10:10:01, an interval past the record's last row, the dump
/// covers the window and has a later row, so it answers, as one recording
/// of the same rows does. The finest source alone (the record) would give
/// no point after 10:10:10. Raw mode
/// gives 10 changes at the rows raw `deriv` has points at (each member's
/// own rows where it is the one chosen), which run to 10:15.
#[test]
fn range_functions_over_a_record_and_a_dump_read_each_member() {
    let dir = tempfile::tempdir().unwrap();
    let union = record_and_dump(
        dir.path(),
        rows(at(10, 0, 0), at(10, 10, 0), S),
        rows(at(10, 5, 0), at(10, 20, 0), S),
    );
    let (from, to) = (at(10, 8, 0), at(10, 15, 0));
    let second = |t: u64| ((t - BASE) / S) as f64;
    for (query, want) in [
        ("changes(g[10s])", (|_| 10.0) as fn(f64) -> f64),
        ("delta(g[10s])", |_| 10.0),
        ("resets(g[10s])", |_| 0.0),
        ("resets(cpu_cycles[10s])", |_| 0.0),
        ("predict_linear(g[10s], 60)", |s| s + 60.0),
    ] {
        let s = one_series(&union, query, (from, to, 1.0));
        let times: Vec<u64> = s.points.iter().map(|p| ns(p.0)).collect();
        assert_eq!(times, rows(from, to, S), "{query}");
        for &(t, v) in &s.points {
            let w = want(second(ns(t)));
            assert!((v - w).abs() < 1e-6, "{query} at {t}: {v}, expected {w}");
        }
        // `from_matrix` drops `__name__`, so the result is read as it comes.
        for opts in [
            QueryOptions::default(),
            QueryOptions::with_rate_mode(metriken_query::RateMode::Raw),
        ] {
            let QueryResult::Matrix { result, .. } = union
                .query_range_opts(query, from as f64 / 1e9, to as f64 / 1e9, 1.0, &opts)
                .unwrap()
            else {
                panic!("{query}: not a matrix");
            };
            assert_eq!(result.len(), 1, "{query}");
            assert!(
                !result[0].metric.contains_key("__name__"),
                "{query} {opts:?}: {:?}",
                result[0].metric
            );
        }
    }
    let raw = QueryOptions::with_rate_mode(metriken_query::RateMode::Raw);
    let raw_times = |query: &str| -> Vec<(u64, f64)> {
        let got = from_matrix(
            union
                .query_range_opts(query, from as f64 / 1e9, to as f64 / 1e9, 1.0, &raw)
                .unwrap(),
        );
        assert_eq!(got.len(), 1, "{query}");
        got[0].points.iter().map(|p| (ns(p.0), p.1)).collect()
    };
    let changes = raw_times("changes(g[10s])");
    let deriv: Vec<u64> = raw_times("deriv(g[10s])").iter().map(|p| p.0).collect();
    assert_eq!(changes.iter().map(|p| p.0).collect::<Vec<_>>(), deriv);
    assert_eq!(changes.last().map(|p| p.0), Some(to));
    assert!(changes.iter().all(|p| p.1 == 10.0), "{changes:?}");
}

/// A restart inside one recording (one source, producer epochs e1 and e2
/// at 10:05) is inside the windows that span it for `resets`, `changes`,
/// `delta` and `predict_linear`: they read the source's rows across its
/// epochs, as the same rows with one epoch are read. The counter drops
/// from about 1e10 to 5e9 and the gauge `g` from 100 to 0 at the restart,
/// so at 10:05:30 over `[1m]` there is one reset, one change and a `delta`
/// of -100.
#[test]
fn range_functions_see_a_restart_inside_one_recording() {
    let dir = tempfile::tempdir().unwrap();
    let restart = at(10, 5, 0);
    let read = move |ts: u64| {
        let (value, g) = if ts < restart {
            (10_000_000_000 + (ts - BASE) / MS, 100)
        } else {
            (5_000_000_000 + (ts - restart) / MS, 0)
        };
        Read {
            counters: vec![("cpu_cycles", value)],
            gauges: vec![("g", g)],
            histograms: Vec::new(),
            window: MS,
        }
    };
    let epochs = dir.path().join("epochs.dendro");
    write(
        &epochs,
        &[spec(
            &[("host", "a")],
            &[("e1", at(10, 0, 0)), ("e2", restart)],
            rows(at(10, 0, 0), at(10, 10, 0), S),
            read,
        )],
    );
    let one = dir.path().join("one.dendro");
    write(
        &one,
        &[spec(
            &[("host", "a")],
            &[("e1", at(10, 0, 0))],
            rows(at(10, 0, 0), at(10, 10, 0), S),
            read,
        )],
    );
    // A dump of the same process from 10:04 to 10:06 (another source,
    // the same two epochs) beside the recording: a group of two sources of
    // two epochs each. Each source's epochs are read as one member, and
    // the sources are members apart.
    let dump = dir.path().join("dump.dendro");
    write(
        &dump,
        &[spec(
            &[("host", "a")],
            &[("e1", at(10, 0, 0)), ("e2", restart)],
            rows(at(10, 4, 0), at(10, 6, 0), S),
            read,
        )],
    );
    let both = dir.path().join("both.dendro");
    combine(&both, &[(&epochs, None), (&dump, None)]);
    let (epochs, one, both) = (open(&epochs), open(&one), open(&both));
    assert_eq!(epochs.read_groups().len(), 1);
    assert_eq!(both.sources().len(), 2);
    assert_eq!(both.read_groups().len(), 1);
    let at_restart = (at(10, 5, 30), at(10, 5, 30), 1.0);
    for (query, want) in [
        ("resets(cpu_cycles[1m])", 1.0),
        ("changes(g[1m])", 1.0),
        ("delta(g[1m])", -100.0),
    ] {
        let s = one_series(&epochs, query, at_restart);
        assert_eq!(s.points.len(), 1, "{query}");
        assert_eq!(s.points[0].1, want, "{query}");
    }
    let window = (at(10, 3, 0), at(10, 7, 0), 1.0);
    for query in [
        "resets(cpu_cycles[1m])",
        "changes(g[1m])",
        "delta(g[1m])",
        "delta(cpu_cycles[1m])",
        "predict_linear(g[1m], 60)",
    ] {
        let want = one_series(&one, query, window);
        let raw = QueryOptions::with_rate_mode(metriken_query::RateMode::Raw);
        let raw_points = |reader: &ArchiveReader| {
            let got = from_matrix(
                reader
                    .query_range_opts(
                        query,
                        window.0 as f64 / 1e9,
                        window.1 as f64 / 1e9,
                        1.0,
                        &raw,
                    )
                    .unwrap(),
            );
            assert_eq!(got.len(), 1, "{query} raw");
            got.into_iter().next().unwrap().points
        };
        let raw_want = raw_points(&one);
        for (got, want, what) in [
            (
                one_series(&epochs, query, window).points,
                &want.points,
                "epochs",
            ),
            (
                one_series(&both, query, window).points,
                &want.points,
                "record and dump",
            ),
            (raw_points(&epochs), &raw_want, "epochs, raw"),
            (raw_points(&both), &raw_want, "record and dump, raw"),
        ] {
            assert_eq!(got.len(), want.len(), "{query} ({what})");
            for (a, b) in got.iter().zip(want) {
                assert!(
                    a.0 == b.0 && (a.1 - b.1).abs() <= 1e-9 * b.1.abs().max(1.0),
                    "{query} ({what}): {a:?} against one epoch's {b:?}"
                );
            }
        }
    }
}

/// A restart inside one recording (one source, producer epochs e1 and e2
/// at 10:05) is inside the windows that span it for `deriv`, `idelta` and
/// each `*_over_time` over a gauge: they read the source's rows across its
/// epochs, so each gives what the same rows written as one epoch give, in
/// grid and raw mode and as an instant query. The gauge `g` steps from
/// about 100 down to about 50 at the restart (varying a little within each
/// epoch, so `last`, `stddev` and the quantile have something to read).
#[test]
fn gauge_range_functions_read_across_a_restart_inside_one_recording() {
    let dir = tempfile::tempdir().unwrap();
    let restart = at(10, 5, 0);
    let read = move |ts: u64| {
        let s = ((ts - BASE) / S) as i64;
        let g = if ts < restart {
            100 + s % 5
        } else {
            50 + s % 3
        };
        Read {
            counters: Vec::new(),
            gauges: vec![("g", g)],
            histograms: Vec::new(),
            window: MS,
        }
    };
    let epochs = dir.path().join("epochs.dendro");
    write(
        &epochs,
        &[spec(
            &[("host", "a")],
            &[("e1", at(10, 0, 0)), ("e2", restart)],
            rows(at(10, 0, 0), at(10, 10, 0), S),
            read,
        )],
    );
    let one = dir.path().join("one.dendro");
    write(
        &one,
        &[spec(
            &[("host", "a")],
            &[("e1", at(10, 0, 0))],
            rows(at(10, 0, 0), at(10, 10, 0), S),
            read,
        )],
    );
    let (epochs, one) = (open(&epochs), open(&one));
    assert_eq!(epochs.read_groups().len(), 1);
    let window = (at(10, 3, 0), at(10, 7, 0), 1.0);
    let raw = QueryOptions::with_rate_mode(metriken_query::RateMode::Raw);
    let raw_points = |reader: &ArchiveReader, query: &str| {
        let got = from_matrix(
            reader
                .query_range_opts(
                    query,
                    window.0 as f64 / 1e9,
                    window.1 as f64 / 1e9,
                    1.0,
                    &raw,
                )
                .unwrap(),
        );
        assert_eq!(got.len(), 1, "{query} raw");
        got.into_iter().next().unwrap().points
    };
    let instant = |reader: &ArchiveReader, query: &str, t: u64| -> Vec<f64> {
        let QueryResult::Vector { result, .. } = reader.query(query, Some(t as f64 / 1e9)).unwrap()
        else {
            panic!("{query}: not a vector");
        };
        result.iter().map(|s| s.value.1).collect()
    };
    let close =
        |a: f64, b: f64| (a.is_nan() && b.is_nan()) || (a - b).abs() <= 1e-9 * b.abs().max(1.0);
    // Every function is checked before failing, so a run names each one
    // that reads one side of the restart.
    let mut wrong: Vec<String> = Vec::new();
    for query in [
        "deriv(g[1m])",
        "idelta(g[5s])",
        "avg_over_time(g[1m])",
        "min_over_time(g[1m])",
        "max_over_time(g[1m])",
        "sum_over_time(g[1m])",
        "count_over_time(g[1m])",
        "last_over_time(g[1m])",
        "present_over_time(g[1m])",
        "stddev_over_time(g[1m])",
        "stdvar_over_time(g[1m])",
        "quantile_over_time(0.5, g[1m])",
    ] {
        let mut check = |got: &[(f64, f64)], want: &[(f64, f64)], what: &str| {
            let same = got.len() == want.len()
                && got
                    .iter()
                    .zip(want)
                    .all(|(a, b)| a.0 == b.0 && close(a.1, b.1));
            if !same {
                let first = got
                    .iter()
                    .zip(want)
                    .find(|(a, b)| !(a.0 == b.0 && close(a.1, b.1)));
                wrong.push(format!(
                    "{query} ({what}): {} points against one epoch's {}, first difference {first:?}",
                    got.len(),
                    want.len()
                ));
            }
        };
        check(
            &one_series(&epochs, query, window).points,
            &one_series(&one, query, window).points,
            "grid",
        );
        check(&raw_points(&epochs, query), &raw_points(&one, query), "raw");
        for t in [restart, at(10, 5, 2), at(10, 5, 30)] {
            let (got, want) = (instant(&epochs, query, t), instant(&one, query, t));
            if got.len() != want.len() || !got.iter().zip(&want).all(|(a, b)| close(*a, *b)) {
                wrong.push(format!(
                    "{query} (instant at {}): {got:?} against one epoch's {want:?}",
                    (t - BASE) / S
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // At 10:05:30 over `[1m]` the window holds e1's rows from 10:04:30, so
    // its maximum is e1's 104, and `deriv` equals `predict_linear`'s slope.
    let at_30 = at(10, 5, 30);
    assert_eq!(instant(&epochs, "max_over_time(g[1m])", at_30), vec![104.0]);
    let slope = instant(&epochs, "deriv(g[1m])", at_30)[0];
    let line = instant(
        &epochs,
        "predict_linear(g[1m], 1) - predict_linear(g[1m], 0)",
        at_30,
    )[0];
    assert!(slope < -1.0 && close(slope, line), "{slope} against {line}");
}

/// `absent_over_time` over two dumps of one buffer (10:00 to 10:05 and
/// 10:20 to 10:25): 1 exactly where neither dump holds a row in the 5 s
/// before the point, in grid and raw mode.
#[test]
fn absent_over_time_over_a_group_is_one_in_its_gap() {
    let dir = tempfile::tempdir().unwrap();
    let buffer = dir.path().join("buffer.dendro");
    write(
        &buffer,
        &[spec(
            &[("host", "a")],
            &[("e", at(10, 0, 0))],
            rows(at(10, 0, 0), at(10, 30, 0), S),
            cycles,
        )],
    );
    let dumps = dir.path().join("dumps.dendro");
    combine(
        &dumps,
        &[
            (&buffer, Some((at(10, 0, 0), at(10, 5, 0)))),
            (&buffer, Some((at(10, 20, 0), at(10, 25, 0)))),
        ],
    );
    let reader = open(&dumps);
    assert_eq!(reader.read_groups().len(), 1);
    let spans: Vec<(u64, u64)> = reader
        .sources()
        .iter()
        .map(|s| s.span_ns.unwrap())
        .collect();
    let (from, to) = (at(10, 4, 0), at(10, 22, 0));
    // A row a second within each span.
    let want: Vec<u64> = rows(from, to, S)
        .into_iter()
        .filter(|&t| {
            !spans
                .iter()
                .any(|&(a, b)| a <= t && t.saturating_sub(5 * S) <= b)
        })
        .collect();
    assert!(want.contains(&at(10, 10, 0)) && !want.contains(&at(10, 5, 5)));
    for opts in [
        QueryOptions::default(),
        QueryOptions::with_rate_mode(metriken_query::RateMode::Raw),
    ] {
        for query in [
            r#"absent_over_time(g{host="a"}[5s])"#,
            r#"absent_over_time(cpu_cycles{host="a"}[5s])"#,
        ] {
            let got = from_matrix(
                reader
                    .query_range_opts(query, from as f64 / 1e9, to as f64 / 1e9, 1.0, &opts)
                    .unwrap(),
            );
            assert_eq!(got.len(), 1, "{query} {opts:?}");
            assert_eq!(
                got[0].labels,
                Labels::from([("host".to_string(), "a".to_string())]),
                "{query}"
            );
            let times: Vec<u64> = got[0].points.iter().map(|p| ns(p.0)).collect();
            assert_eq!(times, want, "{query} {opts:?}");
            assert!(got[0].points.iter().all(|p| p.1 == 1.0));
        }
    }
}

/// Across a hole in the record's rows (10:12:00 to 10:12:19) that the dump
/// does not cover, a group's `increase` is the record's alone: the
/// counter's increase between the rows either side of the hole where the
/// window holds both, and from the first row after it where the window
/// starts inside it.
#[test]
fn increase_across_a_hole_no_member_read_is_the_members_own() {
    let dir = tempfile::tempdir().unwrap();
    let hole = at(10, 12, 0)..at(10, 12, 20);
    let record_rows: Vec<u64> = rows(at(10, 0, 0), at(10, 20, 0), S)
        .into_iter()
        .filter(|t| !hole.contains(t))
        .collect();
    let union = record_and_dump(
        dir.path(),
        record_rows.clone(),
        rows(at(10, 5, 0), at(10, 10, 0), S),
    );
    let window = (at(10, 11, 30), at(10, 13, 30), 1.0);
    let group = one_series(&union, "increase(cpu_cycles[1m])", window);
    let alone_path = dir.path().join("alone.dendro");
    write(
        &alone_path,
        &[spec(
            &[("host", "a"), ("source", "rezolus")],
            &[("e", at(10, 0, 0))],
            record_rows,
            cycles,
        )],
    );
    let alone = one_series(&open(&alone_path), "increase(cpu_cycles[1m])", window);
    assert!(group.points.iter().any(|p| ns(p.0) == at(10, 12, 20)));
    for &(t, v) in &group.points {
        let want = alone.points.iter().find(|p| p.0 == t).map(|p| p.1);
        assert!(
            want.is_some_and(|w| (v - w).abs() < 1e-6),
            "at {}: {v} against {want:?}",
            t - BASE as f64 / 1e9
        );
    }
}

/// Two recorders of one agent (one producer epoch) at 1 s and at 100 ms,
/// over a counter that adds 1000 at 0.9 s past each second: where the
/// recorders hand over, `increase(cpu_cycles[10s])` stays within one step
/// of the counter's 10,000, as the coarse recorder's interpolated value at
/// the handover is lower than the fine one's (a disagreement between two
/// reads, not a reset).
#[test]
fn increase_over_two_recorders_at_different_intervals_counts_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("two.dendro");
    let read = |window: u64| {
        move |ts: u64| Read {
            counters: vec![("cpu_cycles", 1000 * ((ts - BASE + 100 * MS) / S))],
            gauges: Vec::new(),
            histograms: Vec::new(),
            window,
        }
    };
    write(
        &path,
        &[
            spec(
                &[("host", "a")],
                &[("e", at(10, 0, 0))],
                rows(at(10, 0, 0), at(10, 4, 0), S),
                read(10 * MS),
            ),
            spec(
                &[("host", "a")],
                &[("e", at(10, 0, 0))],
                rows(at(10, 1, 0) + 550 * MS, at(10, 2, 0), 100 * MS),
                read(MS),
            ),
        ],
    );
    let reader = open(&path);
    let s = one_series(
        &reader,
        "increase(cpu_cycles[10s])",
        (at(10, 1, 30), at(10, 3, 0), 1.0),
    );
    assert!(!s.points.is_empty());
    for &(t, v) in &s.points {
        assert!(
            (v - 10_000.0).abs() <= 1000.0,
            "at {}: {v}",
            t - BASE as f64 / 1e9
        );
    }
}

/// Two copies of one process whose values disagree: the first, at 500 ms
/// and so ranked first, ends at 10:02 and the second answers after it.
/// `increase` adds nothing for the disagreement where they hand over: with
/// the second reading 1000 more it counts 30,000, not 31,000, and with the
/// first reading 10^9 more it takes the second's lower value for no reset.
#[test]
fn increase_over_disagreeing_copies_adds_nothing_at_the_handover() {
    for (first_more, second_more) in [(0u64, 1000u64), (1_000_000_000, 0)] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("copies.dendro");
        let read = move |more: u64| {
            move |ts: u64| {
                let mut read = cycles(ts);
                read.counters = vec![("cpu_cycles", (ts - BASE) / MS + more)];
                read
            }
        };
        write(
            &path,
            &[
                spec(
                    &[("host", "a")],
                    &[("e", at(10, 0, 0))],
                    rows(at(10, 0, 0), at(10, 2, 0), 500 * MS),
                    read(first_more),
                ),
                spec(
                    &[("host", "a")],
                    &[("e", at(10, 0, 0))],
                    rows(at(10, 0, 0), at(10, 5, 0), S),
                    read(second_more),
                ),
            ],
        );
        let reader = open(&path);
        let s = one_series(
            &reader,
            "increase(cpu_cycles[30s])",
            (at(10, 1, 40), at(10, 3, 0), 1.0),
        );
        assert!(s.points.iter().any(|p| ns(p.0) > at(10, 2, 0)));
        for &(t, v) in &s.points {
            assert!(
                (v - 30_000.0).abs() < 1e-6,
                "first +{first_more}, second +{second_more}: at {}: {v}",
                t - BASE as f64 / 1e9
            );
        }
    }
}

/// With `offset`, a group's `increase` is the sum over the shifted window:
/// at 10:06:20 with `offset 1m` it is the 59,000 the restart test reads at
/// 10:05:20. And a group's points end where its `rate`'s do, at the
/// recording's last row.
#[test]
fn increase_over_a_group_with_offset_and_at_the_recordings_end() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("restart.dendro");
    let restart = at(10, 5, 0);
    let read = move |ts: u64| {
        let value = if ts < restart {
            10_000_000_000 + (ts - BASE) / MS
        } else {
            5_000_000_000 + (ts - restart) / MS
        };
        Read {
            counters: vec![("cpu_cycles", value)],
            gauges: Vec::new(),
            histograms: Vec::new(),
            window: MS,
        }
    };
    write(
        &path,
        &[spec(
            &[("host", "a")],
            &[("e1", at(10, 0, 0)), ("e2", restart)],
            rows(at(10, 0, 0), at(10, 10, 0), S),
            read,
        )],
    );
    let reader = open(&path);
    let shifted = one_series(
        &reader,
        "increase(cpu_cycles[1m] offset 1m)",
        (at(10, 6, 20), at(10, 6, 20), 1.0),
    );
    assert_eq!(
        shifted.points.iter().map(|p| p.1).collect::<Vec<_>>(),
        vec![59_000.0]
    );
    let end = (at(10, 9, 50), at(10, 10, 10), 0.25);
    let times = |q: &str| -> Vec<f64> {
        one_series(&reader, q, end)
            .points
            .iter()
            .map(|p| p.0)
            .collect()
    };
    assert_eq!(
        times("increase(cpu_cycles[1m])"),
        times("rate(cpu_cycles[1m])")
    );
}

/// Case 3: two recorders of one agent at once, at 1 s and 100 ms:
/// `irate(cpu_cycles[5s])` at step 0.1 gives the 100 ms recording's points
/// (1 ms windows; the 1 s recorder's are 10 ms) over its span.
#[test]
fn two_recorders_give_the_fine_points_over_the_fine_span() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("two.dendro");
    let read = |window: u64| {
        move |ts: u64| Read {
            counters: vec![("cpu_cycles", (ts - BASE) / MS)],
            gauges: Vec::new(),
            histograms: Vec::new(),
            window,
        }
    };
    write(
        &path,
        &[
            spec(
                &[("host", "a")],
                &[("e", at(10, 0, 0))],
                rows(at(10, 0, 0), at(10, 4, 0), S),
                read(10 * MS),
            ),
            spec(
                &[("host", "a")],
                &[("e", at(10, 0, 0))],
                rows(at(10, 1, 0), at(10, 2, 0), 100 * MS),
                read(MS),
            ),
        ],
    );
    let reader = open(&path);
    let window = (at(10, 0, 30), at(10, 3, 0), 0.1);
    for path in [Path_::Batched, Path_::PerSeries] {
        let got = range(&reader, "irate(cpu_cycles[5s])", window, path);
        assert_eq!(got.len(), 1);
        let s = &got[0];
        for (i, &(t, v)) in s.points.iter().enumerate() {
            assert!((v - 1000.0).abs() < 1e-6, "{path:?} at {t}: {v}");
            // An irate's window is one step: the fine recording covers it
            // from its first row plus a step to its last row.
            let fine = (at(10, 1, 0) + 100 * MS..=at(10, 2, 0)).contains(&ns(t));
            if fine {
                let w = band_width(s, i);
                assert!(w < 25.0, "{path:?} at {t}: band {w}");
            }
        }
    }
    // The coarse recorder alone gives no band this narrow anywhere.
    let coarse = dir.path().join("coarse.dendro");
    write(
        &coarse,
        &[spec(
            &[("host", "a")],
            &[("e", at(10, 0, 0))],
            rows(at(10, 0, 0), at(10, 4, 0), S),
            read(10 * MS),
        )],
    );
    let alone = range(
        &open(&coarse),
        "irate(cpu_cycles[5s])",
        window,
        Path_::Batched,
    );
    assert!((0..alone[0].points.len())
        .filter(|&i| alone[0].bands[i].is_some())
        .all(|i| band_width(&alone[0], i) >= 25.0));
}

/// Case 3: dumps D1 (10:00 to 10:05) and D2 (10:20 to 10:25) of one buffer
/// and a copy L of the live buffer (09:50 to 10:30), one uuid: one recording
/// with all of L's rows; with a record R of the same agent (09:00 to 11:00,
/// another uuid, one epoch), one recording from 09:00 to 11:00.
#[test]
fn copies_of_one_buffer_with_a_record_are_one_recording() {
    let dir = tempfile::tempdir().unwrap();
    let buffer = dir.path().join("buffer.dendro");
    write(
        &buffer,
        &[spec(
            &[("host", "a")],
            &[("e", at(9, 0, 0))],
            rows(at(9, 50, 0), at(10, 30, 0), S),
            cycles,
        )],
    );
    let copies = dir.path().join("copies.dendro");
    combine(
        &copies,
        &[
            (&buffer, Some((at(10, 0, 0), at(10, 5, 0)))),
            (&buffer, Some((at(10, 20, 0), at(10, 25, 0)))),
            (&buffer, None),
        ],
    );
    let reader = open(&copies);
    assert_eq!(reader.read_groups().len(), 1);
    let window = (at(9, 51, 0), at(10, 30, 0), 1.0);
    let alone = one_series(&open(&buffer), "sum(rate(cpu_cycles[1m]))", window);
    assert_eq!(
        one_series(&reader, "sum(rate(cpu_cycles[1m]))", window).points,
        alone.points
    );

    let record = dir.path().join("record.dendro");
    write(
        &record,
        &[spec(
            &[("host", "a")],
            &[("e", at(9, 0, 0))],
            rows(at(9, 0, 0), at(11, 0, 0), S),
            cycles,
        )],
    );
    let all = dir.path().join("all.dendro");
    combine(
        &all,
        &[
            (&buffer, Some((at(10, 0, 0), at(10, 5, 0)))),
            (&buffer, Some((at(10, 20, 0), at(10, 25, 0)))),
            (&buffer, None),
            (&record, None),
        ],
    );
    let reader = open(&all);
    assert_eq!(reader.read_groups().len(), 1);
    let window = (at(9, 1, 0), at(11, 0, 0), 1.0);
    let s = one_series(&reader, "sum(rate(cpu_cycles[1m]))", window);
    assert_eq!(
        s.points.len(),
        7141,
        "one point per second from 09:01 to 11:00"
    );
    assert!(s.points.iter().all(|p| (p.1 - 1000.0).abs() < 1e-6));
}

/// Case 3's epoch chain: A holds e1 then e2 (a restart), B holds e2 only,
/// overlapping A in e2 (a dump taken after the restart). One process group
/// through e2; e1's span comes from A alone, and no increase is taken across
/// e2's `from_ts`, so the counter's restart value never enters a rate.
#[test]
fn an_epoch_chain_resets_at_the_shared_epochs_start() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chain.dendro");
    let restart = at(10, 5, 0);
    let read = move |ts: u64| {
        let value = if ts < restart {
            10_000_000_000 + (ts - BASE) / MS
        } else {
            (ts - restart) / MS + 7
        };
        Read {
            counters: vec![("cpu_cycles", value)],
            gauges: Vec::new(),
            histograms: Vec::new(),
            window: MS,
        }
    };
    write(
        &path,
        &[
            spec(
                &[("host", "a")],
                &[("e1", at(10, 0, 0)), ("e2", restart)],
                rows(at(10, 0, 0), at(10, 10, 0), S),
                read,
            ),
            spec(
                &[("host", "a")],
                &[("e2", restart)],
                rows(at(10, 6, 0), at(10, 9, 0), S),
                read,
            ),
        ],
    );
    let reader = open(&path);
    assert_eq!(reader.read_groups().len(), 1);
    let window = (at(10, 2, 0), at(10, 9, 30), 1.0);
    for query in ["sum(rate(cpu_cycles[1m]))", "rate(cpu_cycles[30s])"] {
        let s = one_series(&reader, query, window);
        for &(t, v) in &s.points {
            assert!((v - 1000.0).abs() < 1e-6, "{query} at {t}: {v}");
        }
    }
}

/// A source spanning a restart, and a second source holding only the later
/// epoch, overlapping the first after the restart, are read by the batched
/// rate path: one scan per member, a member clipped to its epoch's rows. So
/// is a member clipped by a query scope's span. Each agrees with the
/// per-series path over windows across the restart, before it and after it.
/// The counter grows as the square of the seconds since its epoch started
/// (about 72,000 a second before the restart, at most 1,200 after), so a
/// point read from the wrong rows differs, and the restart's drop taken as
/// an increase would read as tens of millions a second or more.
#[test]
fn rates_across_a_restart_take_the_batch_path() {
    use metriken_query::{Scope, ScopedSource, SourceRef};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("restart-batched.dendro");
    // Inside a segment (rows are sealed 50 to a segment), so the segment
    // holding the restart has rows of both epochs.
    let restart = at(10, 5, 20);
    let read = move |ts: u64| {
        let value = if ts < restart {
            let s = (ts - BASE) / S;
            10_000_000_000 + s * s
        } else {
            let s = (ts - restart) / S;
            5_000_000_000 + s * s
        };
        Read {
            counters: vec![("cpu_cycles", value)],
            gauges: Vec::new(),
            histograms: Vec::new(),
            window: MS,
        }
    };
    write(
        &path,
        &[
            spec(
                &[("host", "a")],
                &[("e1", at(10, 0, 0)), ("e2", restart)],
                rows(at(10, 0, 0), at(10, 10, 0), S),
                read,
            ),
            spec(
                &[("host", "a")],
                &[("e2", restart)],
                rows(at(10, 6, 0), at(10, 9, 0), S),
                read,
            ),
        ],
    );
    let reader = open(&path);
    let queries = [
        "rate(cpu_cycles[1m])",
        "irate(cpu_cycles[5s])",
        "sum(rate(cpu_cycles[30s]))",
        "sum(irate(cpu_cycles[5s]))",
    ];
    // The union stage runs only when the group is scanned as a whole; the
    // per-member path scans an unclipped member alone, which the batch
    // counter would also count.
    let batched = |query: &str, (s, e, step): (u64, u64, f64), opts: &QueryOptions| {
        metriken_query::fixtures::take_union_held_peak();
        let got = from_matrix(
            reader
                .query_range_opts(query, s as f64 / 1e9, e as f64 / 1e9, step, opts)
                .unwrap(),
        );
        assert!(
            metriken_query::fixtures::take_union_held_peak() > 0,
            "{query} over {s}..{e}: the group's batched scan"
        );
        got
    };
    for window in [
        (at(10, 2, 0), at(10, 9, 30), 1.0),
        (at(10, 1, 0), at(10, 4, 0), 1.0),
        (at(10, 6, 0), at(10, 9, 30), 2.0),
    ] {
        for query in queries {
            batched(query, window, &QueryOptions::default());
            let s = one_series(&reader, query, window);
            assert!(!s.points.is_empty(), "{query} over {window:?}");
            for &(t, v) in &s.points {
                assert!(
                    v.abs() < 1_000_000.0,
                    "{query} at {}: {v}",
                    t - BASE as f64 / 1e9
                );
            }
        }
    }
    // The first source clipped by a scope to a span ending inside the later
    // source's rows, and the later source to one starting before the
    // first's span ends.
    let scope = Scope::new(vec![
        ScopedSource::new(SourceRef::Position(0), Some((at(10, 0, 0), at(10, 7, 10)))),
        ScopedSource::new(SourceRef::Position(1), Some((at(10, 6, 30), at(10, 9, 0)))),
    ])
    .unwrap();
    let scoped = QueryOptions::default().with_scope(Some(std::sync::Arc::new(scope)));
    let window = (at(10, 2, 0), at(10, 9, 30), 1.0);
    for query in queries {
        let fast = batched(query, window, &scoped);
        let slow = from_matrix(
            reader
                .query_range_opts(
                    query,
                    window.0 as f64 / 1e9,
                    window.1 as f64 / 1e9,
                    window.2,
                    &scoped.clone().with_per_series_rates(true),
                )
                .unwrap(),
        );
        assert_eq!(fast.len(), slow.len(), "scoped {query}");
        for (f, w) in fast.iter().zip(&slow) {
            assert_eq!(f.labels, w.labels, "scoped {query}");
            assert_eq!(f.points.len(), w.points.len(), "scoped {query}");
            for (a, b) in f.points.iter().zip(&w.points) {
                assert!(
                    (a.0 - b.0).abs() < 1e-9 && (a.1 - b.1).abs() <= 1e-9 * b.1.abs().max(1.0),
                    "scoped {query}: {a:?} against {b:?}"
                );
            }
        }
    }
}

/// Recordings whose sources form no group of more than one answer as they
/// did: two hosts, and one source.
#[test]
fn sources_of_different_processes_are_read_as_before() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hosts.dendro");
    write(
        &path,
        &[
            spec(
                &[("host", "a")],
                &[("e1", at(10, 0, 0))],
                rows(at(10, 0, 0), at(10, 5, 0), S),
                cycles,
            ),
            spec(
                &[("host", "b")],
                &[("e2", at(10, 0, 0))],
                rows(at(10, 0, 0), at(10, 5, 0), S),
                cycles,
            ),
        ],
    );
    let reader = open(&path);
    assert_eq!(reader.read_groups().len(), 2);
    let window = (at(10, 1, 0), at(10, 4, 0), 1.0);
    let s = one_series(&reader, "sum(rate(cpu_cycles[1m]))", window);
    assert!(s.points.iter().all(|p| (p.1 - 2000.0).abs() < 1e-6));
    let by_host = range(&reader, "rate(cpu_cycles[1m])", window, Path_::Batched);
    assert_eq!(by_host.len(), 2);
}

/// A source of a group carrying a label the others lack gives the group
/// that label; a group whose sources carry two values of a label is read as
/// two recordings, one per value.
#[test]
fn labels_of_a_group() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("labels.dendro");
    write(
        &path,
        &[
            spec(
                &[("host", "a"), ("arm", "x")],
                &[("e", at(10, 0, 0))],
                rows(at(10, 0, 0), at(10, 5, 0), S),
                cycles,
            ),
            spec(
                &[("host", "a")],
                &[("e", at(10, 0, 0))],
                rows(at(10, 1, 0), at(10, 4, 0), 100 * MS),
                cycles,
            ),
        ],
    );
    let reader = open(&path);
    let window = (at(10, 1, 30), at(10, 3, 0), 1.0);
    let s = one_series(&reader, "rate(cpu_cycles[1m])", window);
    assert_eq!(s.labels.get("arm").map(String::as_str), Some("x"));
    assert_eq!(
        one_series(&reader, r#"sum(rate(cpu_cycles{arm="x"}[1m]))"#, window).points,
        s.points
    );

    let split = dir.path().join("split.dendro");
    write(
        &split,
        &[
            spec(
                &[("host", "a"), ("arm", "x")],
                &[("e", at(10, 0, 0))],
                rows(at(10, 0, 0), at(10, 5, 0), S),
                cycles,
            ),
            spec(
                &[("host", "a"), ("arm", "y")],
                &[("e", at(10, 0, 0))],
                rows(at(10, 1, 0), at(10, 4, 0), S),
                cycles,
            ),
        ],
    );
    let reader = open(&split);
    assert_eq!(reader.read_groups().len(), 2);
    let arms: Vec<_> = range(&reader, "rate(cpu_cycles[1m])", window, Path_::Batched)
        .into_iter()
        .map(|s| s.labels["arm"].clone())
        .collect();
    assert_eq!(arms, ["x", "y"]);
}

/// A filtered copy holds fewer metrics: a metric only one source of a group
/// holds is that source's, read by the group's rules, so a hole in it is a
/// gap (S5) as it is for a metric both hold.
#[test]
fn a_metric_one_source_holds_is_read_by_the_group_rules() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("filtered.dendro");
    let both = |ts: u64| Read {
        counters: vec![("c", (ts - BASE) / MS), ("d", 2 * (ts - BASE) / MS)],
        gauges: Vec::new(),
        histograms: Vec::new(),
        window: MS,
    };
    let only_c = |ts: u64| Read {
        counters: vec![("c", (ts - BASE) / MS)],
        gauges: Vec::new(),
        histograms: Vec::new(),
        window: MS,
    };
    let mut gapped = rows(at(10, 0, 0), at(10, 1, 0), S);
    gapped.extend(rows(at(10, 1, 5), at(10, 2, 0), S));
    write(
        &path,
        &[
            spec(
                &[("host", "a")],
                &[("e", at(10, 0, 0))],
                gapped.clone(),
                both,
            ),
            spec(
                &[("host", "a")],
                &[("e", at(10, 0, 0))],
                rows(at(10, 0, 0), at(10, 2, 0), S),
                only_c,
            ),
        ],
    );
    let alone = dir.path().join("alone.dendro");
    write(
        &alone,
        &[spec(&[("host", "a")], &[("e", at(10, 0, 0))], gapped, both)],
    );
    let reader = open(&path);
    assert_eq!(reader.read_groups().len(), 1);
    let window = (at(10, 0, 30), at(10, 1, 50), 1.0);
    let inside = |t: f64| (at(10, 1, 2)..at(10, 1, 5)).contains(&ns(t));
    // `c`: the gap-free source answers through the gap.
    let c = one_series(&reader, "rate(c[10s])", window);
    assert!(c.points.iter().any(|p| inside(p.0)));
    assert!(c.points.iter().all(|p| (p.1 - 1000.0).abs() < 1e-6));
    // `d`: only the gapped source holds it, and its gap is a hole.
    let d = one_series(&reader, "rate(d[10s])", window);
    let d_alone = one_series(&open(&alone), "rate(d[10s])", window);
    assert!(d_alone.points.iter().any(|p| inside(p.0)));
    assert!(!d.points.iter().any(|p| inside(p.0)), "{:?}", d.points);
    let outside: Vec<_> = d_alone
        .points
        .iter()
        .copied()
        .filter(|p| !inside(p.0))
        .collect();
    assert_eq!(d.points, outside);
}

/// A series' labels and points.
type Points = (Labels, Vec<(f64, f64)>);

fn two_metrics(ts: u64) -> Read {
    Read {
        counters: vec![("c", (ts - BASE) / MS), ("d", 2 * (ts - BASE) / MS)],
        gauges: vec![("g", ((ts - BASE) / S) as i64)],
        histograms: Vec::new(),
        window: MS,
    }
}

fn c_only(ts: u64) -> Read {
    Read {
        counters: vec![("c", (ts - BASE) / MS)],
        gauges: Vec::new(),
        histograms: Vec::new(),
        window: MS,
    }
}

/// The series of `query` on the batched and the per-series path, unsorted
/// (as the engine orders them), or the error.
fn as_ordered(
    reader: &ArchiveReader,
    query: &str,
    (start, end, step): (u64, u64, f64),
    per_series: bool,
) -> Result<Vec<Points>, String> {
    let opts = QueryOptions::default().with_per_series_rates(per_series);
    match reader.query_range_opts(query, start as f64 / 1e9, end as f64 / 1e9, step, &opts) {
        Ok(QueryResult::Matrix { result, .. }) => Ok(result
            .into_iter()
            .map(|m| {
                let labels = m
                    .metric
                    .into_iter()
                    .filter(|(k, _)| k != "__name__")
                    .collect();
                (labels, m.values)
            })
            .collect()),
        Ok(other) => Err(format!("not a matrix: {other:?}")),
        Err(e) => Err(e.to_string()),
    }
}

/// A recording that does not hold a metric a query names adds no series and
/// no error, beside a process group as beside a single source: a source of
/// host a and its copy, and a source of host b holding `c` only.
#[test]
fn a_recording_lacking_a_metric_is_left_out_of_its_leaf() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.dendro");
    write(
        &a,
        &[spec(
            &[("host", "a")],
            &[("e1", at(10, 0, 0))],
            rows(at(10, 0, 0), at(10, 5, 0), S),
            two_metrics,
        )],
    );
    let b = dir.path().join("b.dendro");
    write(
        &b,
        &[spec(
            &[("host", "b")],
            &[("e2", at(10, 0, 0))],
            rows(at(10, 0, 0), at(10, 5, 0), S),
            c_only,
        )],
    );
    let with_copy = dir.path().join("with_copy.dendro");
    combine(&with_copy, &[(&a, None), (&a, None), (&b, None)]);
    let without = dir.path().join("without.dendro");
    combine(&without, &[(&a, None), (&b, None)]);
    let (with_copy, without) = (open(&with_copy), open(&without));
    assert_eq!(with_copy.read_groups().len(), 2);
    let window = (at(10, 1, 0), at(10, 4, 0), 1.0);
    for query in [
        "sum(rate(d[1m])) + sum(rate(c[1m]))",
        "rate(d[1m])",
        "sum(rate(c[1m]))",
        "g",
    ] {
        for per_series in [false, true] {
            let want = as_ordered(&without, query, window, per_series);
            let got = as_ordered(&with_copy, query, window, per_series);
            assert!(want.is_ok(), "{query}: {want:?}");
            assert_eq!(got, want, "{query} (per series {per_series})");
        }
        assert_eq!(
            one_series_or_none(&with_copy, query, window),
            one_series_or_none(&without, query, window),
            "{query} (display)"
        );
    }
    let sum = as_ordered(
        &with_copy,
        "sum(rate(d[1m])) + sum(rate(c[1m]))",
        window,
        false,
    )
    .unwrap();
    assert!(
        sum[0].1.iter().all(|p| (p.1 - 4000.0).abs() < 1e-6),
        "{sum:?}"
    );
}

/// The display path's series, sorted by labels, as `(labels, points)`.
fn one_series_or_none(reader: &ArchiveReader, query: &str, window: (u64, u64, f64)) -> Vec<Points> {
    range(reader, query, window, Path_::Display)
        .into_iter()
        .map(|s| (s.labels, s.points))
        .collect()
}

/// A process group whose filtered copy lacks `d` and `g` answers binary
/// queries over them as the source alone does.
#[test]
fn a_filtered_copy_lacking_a_metric_leaves_binary_queries_whole() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("filtered.dendro");
    write(
        &path,
        &[
            spec(
                &[("host", "a")],
                &[("e", at(10, 0, 0))],
                rows(at(10, 0, 0), at(10, 5, 0), S),
                two_metrics,
            ),
            spec(
                &[("host", "a")],
                &[("e", at(10, 0, 0))],
                rows(at(10, 0, 0), at(10, 5, 0), S),
                c_only,
            ),
        ],
    );
    let alone = dir.path().join("alone.dendro");
    write(
        &alone,
        &[spec(
            &[("host", "a")],
            &[("e", at(10, 0, 0))],
            rows(at(10, 0, 0), at(10, 5, 0), S),
            two_metrics,
        )],
    );
    let (union, alone) = (open(&path), open(&alone));
    assert_eq!(union.read_groups().len(), 1);
    let window = (at(10, 1, 0), at(10, 4, 0), 1.0);
    for query in [
        "rate(d[1m]) / rate(c[1m])",
        "sum(rate(d[1m])) / sum(rate(c[1m]))",
        "g + rate(c[1m])",
    ] {
        for per_series in [false, true] {
            let want = as_ordered(&alone, query, window, per_series);
            assert!(
                want.as_ref().is_ok_and(|w| !w.is_empty()),
                "{query}: {want:?}"
            );
            assert_eq!(
                as_ordered(&union, query, window, per_series),
                want,
                "{query} (per series {per_series})"
            );
        }
        assert_eq!(
            one_series_or_none(&union, query, window),
            one_series_or_none(&alone, query, window),
            "{query} (display)"
        );
    }
}

/// Series come in catalog order whether or not a recording is a group:
/// host a (with a copy) before host b.
#[test]
fn series_keep_catalog_order_beside_a_group() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.dendro");
    write(
        &a,
        &[spec(
            &[("host", "a")],
            &[("e1", at(10, 0, 0))],
            rows(at(10, 0, 0), at(10, 5, 0), S),
            cycles,
        )],
    );
    let b = dir.path().join("b.dendro");
    write(
        &b,
        &[spec(
            &[("host", "b")],
            &[("e2", at(10, 0, 0))],
            rows(at(10, 0, 0), at(10, 5, 0), S),
            cycles,
        )],
    );
    let with_copy = dir.path().join("with_copy.dendro");
    combine(
        &with_copy,
        &[
            (&a, None),
            (&a, Some((at(10, 1, 0), at(10, 3, 0)))),
            (&b, None),
        ],
    );
    let without = dir.path().join("without.dendro");
    combine(&without, &[(&a, None), (&b, None)]);
    let (with_copy, without) = (open(&with_copy), open(&without));
    let window = (at(10, 1, 0), at(10, 4, 0), 1.0);
    for query in ["rate(cpu_cycles[1m])", "g", "irate(cpu_cycles[5s]) * 2"] {
        for per_series in [false, true] {
            let got = as_ordered(&with_copy, query, window, per_series).unwrap();
            let hosts: Vec<&str> = got.iter().map(|(l, _)| l["host"].as_str()).collect();
            assert_eq!(hosts, ["a", "b"], "{query}");
            assert_eq!(
                got,
                as_ordered(&without, query, window, per_series).unwrap(),
                "{query}"
            );
        }
    }
}

/// A group's histogram combines its sources per span: a record over 10:00
/// to 11:00 and a dump of another recording of the process over 10:20 to
/// 10:25, holding the same observations, give the record's every point,
/// whichever uuid sorts first and so answers for 10:20 to 10:25.
#[test]
fn a_groups_histogram_reads_the_source_covering_the_range() {
    let dir = tempfile::tempdir().unwrap();
    let record = dir.path().join("record.dendro");
    write(
        &record,
        &[spec(
            &[("host", "a")],
            &[("e", at(10, 0, 0))],
            rows(at(10, 0, 0), at(11, 0, 0), S),
            cycles,
        )],
    );
    let buffer = dir.path().join("buffer.dendro");
    write(
        &buffer,
        &[spec(
            &[("host", "a")],
            &[("e", at(10, 0, 0))],
            rows(at(10, 15, 0), at(10, 30, 0), S),
            cycles,
        )],
    );
    let window = (at(10, 0, 0), at(11, 0, 0), 1.0);
    let want_alone = open(&record);
    // Both catalog orders, so the uuid tie cannot pick the record by luck.
    for order in [[0, 1], [1, 0]] {
        let path = dir
            .path()
            .join(format!("rd{}{}.dendro", order[0], order[1]));
        let inputs: [(&Path, Option<(u64, u64)>); 2] = [
            (&record, None),
            (&buffer, Some((at(10, 20, 0), at(10, 25, 0)))),
        ];
        combine(&path, &[inputs[order[0]], inputs[order[1]]]);
        let union = open(&path);
        assert_eq!(union.read_groups().len(), 1);
        for query in [
            "histogram_count(latency)",
            "histogram_quantiles([0.5, 0.99], latency)",
            "histogram_count(latency, 10)",
            "histogram_irate(latency)",
        ] {
            let (s, e) = (window.0 as f64 / 1e9, window.1 as f64 / 1e9);
            let want = from_matrix(want_alone.query_range(query, s, e, 1.0).unwrap());
            let got = from_matrix(union.query_range(query, s, e, 1.0).unwrap());
            assert!(
                want[0].points.len() >= 360,
                "{query}: {}",
                want[0].points.len()
            );
            assert_eq!(got, want, "{query} order {order:?}");
        }
    }
}

/// A group's histogram combines its sources per span (S9): two sources of
/// one process over 10:00 to 10:10 and 10:05 to 10:15 give one count a
/// second over the whole 10:00 to 10:15, each of the ten observations a
/// second once, where reading one source left five minutes out; a stride
/// counts each window's observations once.
#[test]
fn a_groups_histogram_combines_its_sources() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("overlap.dendro");
    write(
        &path,
        &[
            spec(
                &[("host", "a")],
                &[("e", at(10, 0, 0))],
                rows(at(10, 0, 0), at(10, 10, 0), S),
                cycles,
            ),
            spec(
                &[("host", "a")],
                &[("e", at(10, 0, 0))],
                rows(at(10, 5, 0), at(10, 15, 0), S),
                cycles,
            ),
        ],
    );
    let union = open(&path);
    assert_eq!(union.read_groups().len(), 1);
    let (s, e) = (at(10, 0, 0) as f64 / 1e9, at(10, 15, 0) as f64 / 1e9);
    let per_row = from_matrix(
        union
            .query_range("histogram_count(latency)", s, e, 1.0)
            .unwrap(),
    );
    assert_eq!(per_row.len(), 1);
    let points = &per_row[0].points;
    // One point a row from 10:00:01 to 10:15:00, each ten observations.
    assert_eq!(points.len(), 900, "{}", points.len());
    assert!(points.iter().all(|p| p.1 == 10.0), "{points:?}");
    let strided = from_matrix(
        union
            .query_range("histogram_count(latency, 60)", s, e, 60.0)
            .unwrap(),
    );
    let windows = &strided[0].points;
    assert!(windows.len() >= 14, "{windows:?}");
    assert!(windows.iter().all(|p| p.1 <= 600.0), "{windows:?}");
    assert!(
        windows.iter().filter(|p| p.1 == 600.0).count() >= 13,
        "{windows:?}"
    );
}

/// A fine source beside a coarse one of the same process: the fine source
/// answers where its rows run (its rows' points, a second apart), the coarse
/// one elsewhere, and a coarse pair straddling the fine run's edge is taken
/// in place of the fine pairs it overlaps, so a minute window loses less
/// than one fine interval's observations and counts none twice; a rate has
/// no point at the row a junction resumes from.
#[test]
fn a_fine_source_answers_inside_a_coarse_ones_span() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fine_coarse.dendro");
    write(
        &path,
        &[
            spec(
                &[("host", "a")],
                &[("e", at(10, 0, 0))],
                rows(at(10, 0, 5), at(10, 15, 5), 10 * S),
                cycles,
            ),
            // Half a second out of phase with the coarse rows, so each
            // junction resumes from a row of the other source.
            spec(
                &[("host", "a")],
                &[("e", at(10, 0, 0))],
                rows(at(10, 4, 0) + S / 2, at(10, 5, 0), S),
                cycles,
            ),
        ],
    );
    let union = open(&path);
    assert_eq!(union.read_groups().len(), 1);
    let (s, e) = (at(10, 1, 0) as f64 / 1e9, at(10, 15, 0) as f64 / 1e9);
    let strided = from_matrix(
        union
            .query_range("histogram_count(latency, 60)", s, e, 60.0)
            .unwrap(),
    );
    // The whole minutes (the last window is the range's partial one).
    let windows = &strided[0].points;
    let whole = &windows[..windows.len() - 1];
    assert!(whole.len() >= 13, "{windows:?}");
    assert!(
        whole.iter().all(|p| (590.0..=600.0).contains(&p.1)),
        "{windows:?}"
    );
    // Inside the fine run its rows answer, a second apart.
    let per_row = from_matrix(
        union
            .query_range("histogram_count(latency)", s, e, 1.0)
            .unwrap(),
    );
    let fine: Vec<_> = per_row[0]
        .points
        .iter()
        .filter(|p| (at(10, 4, 10) as f64 / 1e9..=at(10, 4, 50) as f64 / 1e9).contains(&p.0))
        .collect();
    assert_eq!(fine.len(), 40, "{fine:?}");
    assert!(fine.iter().all(|p| p.1 == 10.0), "{fine:?}");
    let irate = from_matrix(
        union
            .query_range("histogram_irate(latency)", s, e, 1.0)
            .unwrap(),
    );
    assert!(!irate[0].points.is_empty());
    assert!(
        irate[0].points.iter().all(|p| (p.1 - 10.0).abs() < 1e-9),
        "{:?}",
        irate[0].points
    );
}

/// Where a read ends does not move a junction: a 1 s source on the half
/// second beside a 10 s source on the second, read to 10:10:00 (on a coarse
/// row, half a second after a fine one), ends on the fine source's rows;
/// and a 2 s source beside a 3 s one, out of phase, gives the same points
/// up to each of several ends as one read past them all.
#[test]
fn a_reads_end_does_not_move_a_junction() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("end.dendro");
    write(
        &path,
        &[
            spec(
                &[("host", "a")],
                &[("e", at(10, 0, 0))],
                rows(at(10, 0, 0), at(10, 15, 0), 10 * S),
                cycles,
            ),
            spec(
                &[("host", "a")],
                &[("e", at(10, 0, 0))],
                rows(at(10, 0, 0) + S / 2, at(10, 15, 0), S),
                cycles,
            ),
        ],
    );
    let union = open(&path);
    let (s, e) = (at(10, 5, 0) as f64 / 1e9, at(10, 10, 0) as f64 / 1e9);
    let per_row = from_matrix(
        union
            .query_range("histogram_count(latency)", s, e, 1.0)
            .unwrap(),
    );
    let points = &per_row[0].points;
    let tail = &points[points.len() - 10..];
    assert!(tail.iter().all(|p| p.1 == 10.0), "{tail:?}");
    assert!(
        tail.windows(2)
            .all(|w| (w[1].0 - w[0].0 - 1.0).abs() < 1e-9),
        "{tail:?}"
    );

    let path = dir.path().join("end23.dendro");
    let at_s = |s: u64| at(10, 0, 0) + s * S;
    write(
        &path,
        &[
            spec(
                &[("host", "a")],
                &[("e", at(10, 0, 0))],
                rows(at_s(60) + S / 4, at_s(200), 2 * S),
                cycles,
            ),
            spec(
                &[("host", "a")],
                &[("e", at(10, 0, 0))],
                rows(at_s(10) + S / 2, at_s(200), 3 * S),
                cycles,
            ),
        ],
    );
    let union = open(&path);
    let start = at_s(55) as f64 / 1e9;
    let read = |end: f64| {
        from_matrix(
            union
                .query_range("histogram_count(latency)", start, end, 1.0)
                .unwrap(),
        )[0]
        .points
        .clone()
    };
    let long = read(at_s(100) as f64 / 1e9);
    for end_ms in [68_312u64, 69_000, 70_400, 71_750, 74_100] {
        let end = (at_s(0) + end_ms * MS) as f64 / 1e9;
        let want: Vec<_> = long.iter().copied().filter(|p| p.0 <= end).collect();
        assert_eq!(read(end), want, "end at {end_ms} ms");
    }
}

/// A finer run too short for its pairs to fit between the coarse pairs that
/// straddle its edges: the coarse pair inside it covers that time, so the
/// group counts every observation the coarse source alone does.
#[test]
fn a_short_finer_run_inside_a_coarse_one_loses_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("short.dendro");
    let at_s = |s: u64| at(10, 0, 0) + s * S;
    write(
        &path,
        &[
            spec(
                &[("host", "a")],
                &[("e", at(10, 0, 0))],
                rows(at_s(20) + S / 4, at_s(28) + S / 4, 2 * S),
                cycles,
            ),
            spec(
                &[("host", "a")],
                &[("e", at(10, 0, 0))],
                rows(at_s(20), at_s(59), 3 * S),
                cycles,
            ),
        ],
    );
    let union = open(&path);
    assert_eq!(union.read_groups().len(), 1);
    let (s, e) = (at_s(20) as f64 / 1e9, at_s(59) as f64 / 1e9);
    let points = from_matrix(
        union
            .query_range("histogram_count(latency)", s, e, 1.0)
            .unwrap(),
    );
    let total: f64 = points[0].points.iter().map(|p| p.1).sum();
    assert_eq!(total, 390.0, "{:?}", points[0].points);
}

/// Three members, 1 s, 5 s and 10 s, whose runs end near each other: the
/// 10 s source takes over from the 1 s one without a gap left by a 5 s pair
/// it overlaps, and every 10 s window holds at most 100 observations and at
/// least 50.
#[test]
fn three_members_hand_over_without_a_cascade_gap() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("three.dendro");
    let at_s = |s: u64| at(10, 0, 0) + s * S;
    write(
        &path,
        &[
            spec(
                &[("host", "a")],
                &[("e", at(10, 0, 0))],
                rows(at_s(100), at_s(200), S),
                cycles,
            ),
            spec(
                &[("host", "a")],
                &[("e", at(10, 0, 0))],
                rows(at_s(52), at_s(202), 5 * S),
                cycles,
            ),
            spec(
                &[("host", "a")],
                &[("e", at(10, 0, 0))],
                rows(at_s(9), at_s(599), 10 * S),
                cycles,
            ),
        ],
    );
    let union = open(&path);
    assert_eq!(union.read_groups().len(), 1);
    let (s, e) = (at_s(60) as f64 / 1e9, at_s(300) as f64 / 1e9);
    let per_row = from_matrix(
        union
            .query_range("histogram_count(latency)", s, e, 1.0)
            .unwrap(),
    );
    let points = &per_row[0].points;
    // A's rows answer up to its run's end, a second apart, before C takes
    // over: no gap of two seconds or more inside A's run.
    let in_a: Vec<f64> = points
        .iter()
        .map(|p| p.0)
        .filter(|t| (at_s(101) as f64 / 1e9..=at_s(199) as f64 / 1e9).contains(t))
        .collect();
    assert!(in_a.windows(2).all(|w| w[1] - w[0] < 1.5), "{in_a:?}");
    // C's pair straddling B's run end takes over from A at 199, so A's rows
    // answer up to it, not to where B's straddling pair began.
    assert!(
        in_a.last().is_some_and(|&t| t >= at_s(199) as f64 / 1e9),
        "{in_a:?}"
    );
    let strided = from_matrix(
        union
            .query_range("histogram_count(latency, 10)", s, e, 10.0)
            .unwrap(),
    );
    let windows = &strided[0].points;
    let whole = &windows[..windows.len() - 1];
    assert!(
        whole.iter().all(|p| (50.0..=100.0).contains(&p.1)),
        "{windows:?}"
    );
}

/// [`cycles`], with the counter, the gauge and the histogram's high bucket
/// one higher at 10:01:30: a copy with one row edited.
fn cycles_edited(ts: u64) -> Read {
    let mut read = cycles(ts);
    if ts == at(10, 1, 30) {
        read.counters[0].1 += 1;
        read.gauges[0].1 += 1;
        read.histograms[0].2 += 1;
    }
    read
}

/// `cycles_edited` with the edited row's acquisition window twice as long.
fn cycles_rewindowed(ts: u64) -> Read {
    let mut read = cycles_edited(ts);
    if ts == at(10, 1, 30) {
        read.window = 2 * MS;
    }
    read
}

/// Two sources of one process over 10:00 to 10:02 and 10:01 to 10:03, the
/// second's rows from `read`, written until the second (later-starting)
/// source has the lower uuid, so the lowest-uuid tie rule would choose it
/// and only Q16's rule chooses the first.
fn conflict_archive(dir: &Path, name: &str, read: fn(u64) -> Read) -> ArchiveReader {
    for attempt in 0..40 {
        let path = dir.join(format!("{attempt}-{name}"));
        write_conflict(&path, read);
        let reader = open(&path);
        let uuid = |i: usize| reader.sources()[i].uuid.clone();
        if uuid(1) < uuid(0) {
            return reader;
        }
    }
    panic!("no layout with the later source's uuid lower");
}

fn write_conflict(path: &Path, read: fn(u64) -> Read) {
    write(
        path,
        &[
            spec(
                &[("host", "a")],
                &[("e", at(10, 0, 0))],
                rows(at(10, 0, 0), at(10, 2, 0), S),
                cycles,
            ),
            spec(
                &[("host", "a")],
                &[("e", at(10, 0, 0))],
                rows(at(10, 1, 0), at(10, 3, 0), S),
                read,
            ),
        ],
    );
}

/// S4: two sources of one process holding one row of a series at one time
/// with one acquisition window and different values give one conflict
/// notice, naming both sources by uuid, the series, the time and the count;
/// the value at the conflict is the earlier-starting source's (Q16), so the
/// result is the unedited archive's. An instant query and the display form
/// carry the notice; the unedited archive gives none.
#[test]
fn a_conflict_is_reported_and_the_earlier_source_answers() {
    let dir = tempfile::tempdir().unwrap();
    let edited = conflict_archive(dir.path(), "edited.dendro", cycles_edited);
    let plain = conflict_archive(dir.path(), "plain.dendro", cycles);
    assert_eq!(edited.read_groups().len(), 1);
    let uuids: BTreeSet<String> = edited
        .sources()
        .iter()
        .map(|s| s.uuid.clone().expect("a dendro source has a uuid"))
        .collect();
    let (s, e) = (at(10, 0, 0) as f64 / 1e9, at(10, 3, 0) as f64 / 1e9);
    for (query, metric) in [
        ("rate(cpu_cycles[3s])", "cpu_cycles"),
        ("sum(rate(cpu_cycles[3s]))", "cpu_cycles"),
        ("rate(cpu_cycles[3s]) + rate(cpu_cycles[10s])", "cpu_cycles"),
        ("g", "g"),
        ("avg_over_time(g[3s])", "g"),
        ("histogram_count(latency)", "latency"),
        ("histogram_quantile(0.5, latency)", "latency"),
    ] {
        let got = edited.query_range(query, s, e, 1.0).unwrap();
        let want = plain.query_range(query, s, e, 1.0).unwrap();
        assert!(want.notices().is_empty(), "{query}: {:?}", want.notices());
        assert_eq!(from_matrix(got.clone()), from_matrix(want), "{query}");
        let [notice] = got.notices() else {
            panic!("{query}: {:?}", got.notices());
        };
        let metriken_query::Notice::Conflict {
            series,
            sources,
            first,
            count,
            ..
        } = notice
        else {
            panic!("{query}: {notice:?}");
        };
        assert_eq!(
            series.get("__name__").map(String::as_str),
            Some(metric),
            "{query}"
        );
        assert_eq!(*first, at(10, 1, 30) as f64 / 1e9, "{query}");
        assert_eq!(*count, 1, "{query}");
        assert_eq!(
            sources.iter().cloned().collect::<BTreeSet<_>>(),
            uuids,
            "{query}"
        );
    }
    let instant = edited.query("g", Some(at(10, 1, 30) as f64 / 1e9)).unwrap();
    assert_eq!(instant.notices().len(), 1, "{:?}", instant.notices());
    for query in ["g", "rate(cpu_cycles[3s])", "sum(rate(cpu_cycles[3s]))"] {
        let display = edited
            .query_range_display_opts(
                query,
                s,
                e,
                1.0,
                &DisplayOptions::default(),
                &QueryOptions::default(),
            )
            .unwrap();
        assert_eq!(
            display.notices().len(),
            1,
            "{query}: {:?}",
            display.notices()
        );
    }
}

/// A selector with `or` gives a conflict notice only for a series one of its
/// branches selects: no branch selecting the conflicting series gives none,
/// for counters, gauges and histograms, and a branch selecting it gives the
/// notice a selector without `or` gives.
#[test]
fn a_conflict_in_a_series_no_branch_selects_gives_no_notice() {
    let dir = tempfile::tempdir().unwrap();
    let edited = conflict_archive(dir.path(), "edited.dendro", cycles_edited);
    let (s, e) = (at(10, 0, 0) as f64 / 1e9, at(10, 3, 0) as f64 / 1e9);
    for query in [
        r#"g{zz="x" or zz="y"}"#,
        r#"avg_over_time(g{zz="x" or zz="y"}[3s])"#,
        r#"idelta(g{zz="x" or zz="y"}[3s])"#,
        r#"deriv(g{zz="x" or zz="y"}[3s])"#,
        r#"deriv(cpu_cycles{zz="x" or zz="y"}[3s])"#,
        r#"rate(cpu_cycles{zz="x" or zz="y"}[3s])"#,
        r#"histogram_count(latency{zz="x" or zz="y"})"#,
        r#"histogram_quantile(0.5, latency{zz="x" or zz="y"})"#,
    ] {
        let got = edited.query_range(query, s, e, 1.0).unwrap();
        assert!(from_matrix(got.clone()).is_empty(), "{query}");
        assert!(got.notices().is_empty(), "{query}: {:?}", got.notices());
    }
    for query in [
        r#"g{zz="x" or host="a"}"#,
        r#"rate(cpu_cycles{zz="x" or host="a"}[3s])"#,
        r#"histogram_count(latency{zz="x" or host="a"})"#,
    ] {
        let got = edited.query_range(query, s, e, 1.0).unwrap();
        assert_eq!(got.notices().len(), 1, "{query}: {:?}", got.notices());
    }
}

/// A conflict outside what a query answers gives no notice: a range ending
/// two seconds before it (the histogram combine reads three intervals past
/// the end, and S3's context reads ten), one starting ten seconds after it
/// at a 1 s step (a longer step's staleness window would reach it),
/// instant queries before it, and a scope clipping the later source to
/// before it. Nor do rows at one time with different windows.
#[test]
fn a_conflict_outside_the_answer_gives_no_notice() {
    use metriken_query::{Scope, ScopedSource, SourceRef};
    let dir = tempfile::tempdir().unwrap();
    let edited = conflict_archive(dir.path(), "edited.dendro", cycles_edited);
    let secs = |ns: u64| ns as f64 / 1e9;
    let queries = [
        "g",
        "rate(cpu_cycles[3s])",
        "sum(rate(cpu_cycles[3s]))",
        "histogram_count(latency)",
    ];
    let ranges = [(at(10, 0, 0), at(10, 1, 28)), (at(10, 1, 40), at(10, 3, 0))];
    for query in queries {
        for (s, e) in ranges {
            let got = edited.query_range(query, secs(s), secs(e), 1.0).unwrap();
            assert!(
                got.notices().is_empty(),
                "{query} {s} {e}: {:?}",
                got.notices()
            );
        }
    }
    for (query, t) in [("g", at(10, 1, 0)), ("rate(cpu_cycles[3s])", at(10, 1, 10))] {
        let got = edited.query(query, Some(secs(t))).unwrap();
        assert!(got.notices().is_empty(), "{query}: {:?}", got.notices());
    }
    let scope = Scope::new(vec![
        ScopedSource::new(SourceRef::Position(0), None),
        ScopedSource::new(SourceRef::Position(1), Some((at(10, 1, 0), at(10, 1, 20)))),
    ])
    .unwrap();
    let options = QueryOptions::default().with_scope(Some(std::sync::Arc::new(scope)));
    // Rows at one time with different windows are not compared (the
    // histogram's rows carry no window, so it is left out).
    let rewindowed = conflict_archive(dir.path(), "rewindowed.dendro", cycles_rewindowed);
    for query in &queries[..3] {
        let got = rewindowed
            .query_range(query, secs(at(10, 0, 0)), secs(at(10, 3, 0)), 1.0)
            .unwrap();
        assert!(
            got.notices().is_empty(),
            "rewindowed {query}: {:?}",
            got.notices()
        );
    }
    for query in queries {
        let got = edited
            .query_range_opts(query, secs(at(10, 0, 0)), secs(at(10, 3, 0)), 1.0, &options)
            .unwrap();
        assert!(
            got.notices().is_empty(),
            "scoped {query}: {:?}",
            got.notices()
        );
    }
}

/// A source with two producer epochs is one member per epoch, and a
/// conflict with another source of its group is reported beside the
/// restart.
#[test]
fn a_conflict_beside_a_restart_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("epochs.dendro");
    write(
        &path,
        &[
            spec(
                &[("host", "a")],
                &[("e", at(10, 0, 0))],
                rows(at(10, 0, 0), at(10, 2, 0), S),
                cycles,
            ),
            spec(
                &[("host", "a")],
                &[("e", at(10, 0, 0)), ("f", at(10, 1, 50))],
                rows(at(10, 1, 0), at(10, 3, 0), S),
                cycles_edited,
            ),
        ],
    );
    let reader = open(&path);
    assert_eq!(reader.read_groups().len(), 1);
    let (s, e) = (at(10, 0, 0) as f64 / 1e9, at(10, 3, 0) as f64 / 1e9);
    for query in ["rate(cpu_cycles[3s])", "sum(rate(cpu_cycles[3s]))", "g"] {
        let got = reader.query_range(query, s, e, 1.0).unwrap();
        let [metriken_query::Notice::Conflict { first, count, .. }] = got.notices() else {
            panic!("{query}: {:?}", got.notices());
        };
        assert_eq!((*first, *count), (at(10, 1, 30) as f64 / 1e9, 1), "{query}");
    }
}

/// Seeded groups of two or three sources of one producer epoch, each over a
/// random span, most with a hole, in segments of 2 to 13 rows (so a scan
/// reads many chunks), with `cpu_cycles` edited at random rows: the notices of
/// `rate`, `sum(irate)` and an offset `rate`, batched, per series and for
/// display, are one per pair of sources whose rows at a time differ, with
/// the first such time and their count. The batched scan drops a held row
/// once no unread segment starts before it (`read_to`); dropping one too
/// early loses a conflict here.
#[test]
fn conflicts_match_the_edited_rows() {
    let dir = tempfile::tempdir().unwrap();
    let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut next = move |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    let secs = |ns: u64| ns as f64 / 1e9;
    let edit = |t: u64| 1 + t % 7;
    let mut compared = 0;
    for case in 0..60 {
        let sources = 2 + next(2) as usize;
        let max_rows = 2 + next(12);
        let mut specs = Vec::new();
        let mut rows_of: Vec<BTreeSet<u64>> = Vec::new();
        let mut edits_of: Vec<BTreeSet<u64>> = Vec::new();
        for _ in 0..sources {
            let a = next(200);
            let b = a + 50 + next(300);
            let hole = (next(400), next(30));
            let rows: Vec<u64> = (a..b)
                .filter(|s| !(hole.0..hole.0 + hole.1).contains(s))
                .map(|s| BASE + s * S)
                .collect();
            let edits: BTreeSet<u64> = rows.iter().copied().filter(|_| next(25) == 0).collect();
            rows_of.push(rows.iter().copied().collect());
            edits_of.push(edits.clone());
            specs.push(spec(&[("host", "a")], &[("e", BASE)], rows, move |ts| {
                let mut read = cycles(ts);
                if edits.contains(&ts) {
                    read.counters[0].1 += edit(ts);
                }
                read
            }));
        }
        let path = dir.path().join(format!("{case}.dendro"));
        write_sealed(&path, &specs, max_rows);
        let reader = open(&path);
        // Sources whose rows do not overlap are not one process group.
        if reader.read_groups().len() != 1 {
            continue;
        }
        let uuid: Vec<String> = reader
            .sources()
            .iter()
            .map(|s| s.uuid.clone().expect("a dendro source has a uuid"))
            .collect();
        // Per pair of uuids (ordered), the first conflicting time and the
        // count.
        let mut want: BTreeMap<(String, String), (f64, u64)> = BTreeMap::new();
        for i in 0..sources {
            for j in i + 1..sources {
                let times: Vec<u64> = rows_of[i]
                    .intersection(&rows_of[j])
                    .copied()
                    .filter(|t| {
                        edits_of[i].contains(t).then(|| edit(*t))
                            != edits_of[j].contains(t).then(|| edit(*t))
                    })
                    .collect();
                if let Some(first) = times.first() {
                    let mut pair = [uuid[i].clone(), uuid[j].clone()];
                    pair.sort();
                    let [a, b] = pair;
                    want.insert((a, b), (secs(*first), times.len() as u64));
                }
            }
        }
        let got = |notices: &[metriken_query::Notice]| -> BTreeMap<(String, String), (f64, u64)> {
            let pairs: BTreeMap<_, _> = notices
                .iter()
                .map(|n| match n {
                    metriken_query::Notice::Conflict {
                        sources,
                        first,
                        count,
                        ..
                    } => ((sources[0].clone(), sources[1].clone()), (*first, *count)),
                    other => panic!("{other:?}"),
                })
                .collect();
            assert_eq!(
                pairs.len(),
                notices.len(),
                "two notices for a pair: {notices:?}"
            );
            pairs
        };
        let (s, e) = (secs(BASE - 60 * S), secs(BASE + 700 * S));
        for query in [
            "rate(cpu_cycles[3s])",
            "sum(irate(cpu_cycles[5s]))",
            "rate(cpu_cycles[3s] offset 2s)",
        ] {
            for per_series in [false, true] {
                let options = QueryOptions::default().with_per_series_rates(per_series);
                let result = reader.query_range_opts(query, s, e, 1.0, &options).unwrap();
                assert_eq!(
                    got(result.notices()),
                    want,
                    "case {case} {query} per series {per_series}"
                );
            }
            let display = DisplayOptions {
                budget: 0,
                ..DisplayOptions::default()
            };
            let result = reader
                .query_range_display_opts(query, s, e, 1.0, &display, &QueryOptions::default())
                .unwrap();
            assert_eq!(got(result.notices()), want, "case {case} {query} display");
        }
        compared += usize::from(!want.is_empty());
    }
    assert!(compared > 40, "{compared} cases with a conflict");
}

/// Under `series_labels`, a source whose series carry their own `sampler`
/// (`cpu`) beside a recording label `sampler=agent` reads with the series'
/// value, and a source and its copy are one read group, so the union adds
/// no `__recording__` and reads as the source alone.
#[test]
fn series_labels_over_a_copy_add_no_mark() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.dendro");
    write(
        &a,
        &[spec(
            &[("host", "a"), ("sampler", "agent")],
            &[("e", at(10, 0, 0))],
            rows(at(10, 0, 0), at(10, 2, 0), S),
            cycles,
        )],
    );
    let both = dir.path().join("both.dendro");
    combine(&both, &[(&a, None), (&a, None)]);
    let options = QueryOptions::default().with_series_labels(true);
    let (s, e) = (at(10, 0, 0) as f64 / 1e9, at(10, 2, 0) as f64 / 1e9);
    for query in ["rate(cpu_cycles[3s])", "g"] {
        type Read = Vec<(BTreeMap<String, String>, Vec<(f64, f64)>)>;
        let read = |path: &Path| -> Read {
            let reader = open(path);
            let result = reader.query_range_opts(query, s, e, 1.0, &options).unwrap();
            let QueryResult::Matrix { result, .. } = result else {
                panic!("{query}: not a matrix");
            };
            result
                .into_iter()
                .map(|m| (m.metric.into_iter().collect(), m.values))
                .collect()
        };
        let alone = read(&a);
        assert_eq!(alone.len(), 1, "{query}: {alone:?}");
        assert!(!alone[0].1.is_empty(), "{query}");
        assert_eq!(
            alone[0].0.get("sampler").map(String::as_str),
            Some("cpu"),
            "{query}"
        );
        assert_eq!(read(&both), alone, "{query}");
    }
}

/// A recording that is a group of one, read beside a process group, is its
/// own answers as they are: a rate across a gap in it (which a group's
/// rules would leave empty) is the recording's alone, on the batched scan
/// of every recording at once.
#[test]
fn a_single_beside_a_group_keeps_its_own_answers() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.dendro");
    write(
        &a,
        &[spec(
            &[("host", "a")],
            &[("e1", at(10, 0, 0))],
            rows(at(10, 0, 0), at(10, 2, 0), S),
            cycles,
        )],
    );
    let mut gapped = rows(at(10, 0, 0), at(10, 1, 0), S);
    gapped.extend(rows(at(10, 1, 5), at(10, 2, 0), S));
    let b = dir.path().join("b.dendro");
    write(
        &b,
        &[spec(
            &[("host", "b")],
            &[("e2", at(10, 0, 0))],
            gapped,
            cycles,
        )],
    );
    let all = dir.path().join("all.dendro");
    combine(&all, &[(&a, None), (&a, None), (&b, None)]);
    let union = open(&all);
    assert_eq!(union.read_groups().len(), 2);
    let window = (at(10, 0, 30), at(10, 1, 30), 1.0);
    let alone = one_series(&open(&b), "rate(cpu_cycles[10s])", window);
    let got = range(
        &union,
        r#"rate(cpu_cycles{host="b"}[10s])"#,
        window,
        Path_::Batched,
    );
    let inside = |t: f64| (at(10, 1, 2)..at(10, 1, 5)).contains(&ns(t));
    assert!(alone.points.iter().any(|p| inside(p.0)));
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].points, alone.points);
    // And through the scan of both recordings: the sum over both hosts.
    let sum = range(
        &union,
        "sum by (host) (rate(cpu_cycles[10s]))",
        window,
        Path_::Batched,
    );
    let b_sum = sum
        .iter()
        .find(|s| s.labels.get("host").map(String::as_str) == Some("b"))
        .unwrap();
    assert_eq!(b_sum.points, alone.points);
}

/// `cycles` with the counter's rate rising 2/s every second, so a window
/// ending at a later row reads a different rate.
fn curved(ts: u64) -> Read {
    let s = (ts - BASE) / S;
    let mut read = cycles(ts);
    read.counters[0].1 += s * s;
    read
}

/// A record from 10:00 to 10:06 and a dump from 10:04 to 10:10 of one
/// process, each with a row every 5 s (`curved`), and one recording of the
/// same rows.
fn record_ending_inside_a_dump(dir: &Path) -> (ArchiveReader, ArchiveReader) {
    let union = record_and_dump_of(
        dir,
        rows(at(10, 0, 0), at(10, 6, 0), 5 * S),
        rows(at(10, 4, 0), at(10, 10, 0), 5 * S),
        curved,
    );
    let single = dir.join("single.dendro");
    write(
        &single,
        &[spec(
            &[("host", "a"), ("source", "rezolus")],
            &[("e", at(10, 0, 0))],
            rows(at(10, 0, 0), at(10, 10, 0), 5 * S),
            curved,
        )],
    );
    (union, open(&single))
}

/// Where a member's rows end inside another member's, a gauge read takes
/// the newest row the group holds, as one recording of the same rows
/// gives: past the record's last row (10:06:00) the dump's 10:06:05 row
/// answers, not the record's held 10:06:00 value.
#[test]
fn a_gauge_reads_the_newest_row_after_a_member_ends() {
    let dir = tempfile::tempdir().unwrap();
    let (union, single) = record_ending_inside_a_dump(dir.path());
    let window = (at(10, 5, 0), at(10, 8, 0), 1.0);
    let want = one_series(&single, "g", window);
    assert!(want
        .points
        .iter()
        .any(|p| ns(p.0) == at(10, 6, 5) && p.1 == 36_365.0));
    let got = one_series(&union, "g", window);
    assert_eq!(got.points, want.points);
    for t in rows(at(10, 5, 50), at(10, 6, 20), S) {
        let value = |reader: &ArchiveReader| {
            let QueryResult::Vector { result, .. } =
                reader.query("g", Some(t as f64 / 1e9)).unwrap()
            else {
                panic!("not a vector");
            };
            assert_eq!(result.len(), 1, "at {t}");
            result[0].value.1
        };
        assert_eq!(
            value(&union),
            value(&single),
            "instant g at {}",
            (t - BASE) / S
        );
    }
}

/// Past the record's last row (10:06:00), a range function reads the
/// window from the dump, which covers it and has a later row, as one
/// recording of the same rows does: `last_over_time(g[5s])` at 10:06:05 is
/// the dump's 10:06:05 row, not the record's 10:06:00 one, and `rate` and
/// the rest read the dump's window there. On the grid and in raw mode, as
/// range and instant queries.
#[test]
fn range_functions_read_the_newest_rows_after_a_member_ends() {
    let dir = tempfile::tempdir().unwrap();
    let (union, single) = record_ending_inside_a_dump(dir.path());
    let window = (at(10, 5, 0), at(10, 8, 0), 1.0);
    let close = |a: f64, b: f64| (a - b).abs() <= 1e-9 * a.abs().max(1.0);
    let raw = QueryOptions::with_rate_mode(metriken_query::RateMode::Raw);
    for query in [
        "last_over_time(g[5s])",
        "max_over_time(g[5s])",
        "changes(g[10s])",
        "delta(g[10s])",
        "rate(cpu_cycles[5s])",
        "rate(cpu_cycles[10s])",
        "irate(cpu_cycles[10s])",
        "increase(cpu_cycles[10s])",
        "sum(rate(cpu_cycles[10s]))",
        "timestamp(g)",
    ] {
        let want = one_series(&single, query, window);
        let got = one_series(&union, query, window);
        assert_eq!(got.points.len(), want.points.len(), "{query}");
        for (a, b) in got.points.iter().zip(&want.points) {
            assert!(
                a.0 == b.0 && close(a.1, b.1),
                "{query} at {}: {} against {}",
                (ns(a.0) - BASE) / S,
                a.1,
                b.1
            );
        }
        let raw_points = |reader: &ArchiveReader| {
            let got = from_matrix(
                reader
                    .query_range_opts(
                        query,
                        window.0 as f64 / 1e9,
                        window.1 as f64 / 1e9,
                        1.0,
                        &raw,
                    )
                    .unwrap(),
            );
            assert_eq!(got.len(), 1, "{query}");
            got[0].points.clone()
        };
        let (got, want) = (raw_points(&union), raw_points(&single));
        assert_eq!(
            got.len(),
            want.len(),
            "raw {query}: {got:?} against {want:?}"
        );
        for (a, b) in got.iter().zip(&want) {
            assert!(
                a.0 == b.0 && close(a.1, b.1),
                "raw {query}: {a:?} against {b:?}"
            );
        }
        // The counter's rate takes the batched path's union stage; a range
        // ending at 10:06:01 to 10:06:04 has its last point where the
        // record's run is held past its last row and the dump shares that
        // row, settled as the stage finishes.
        let batched = query.contains("rate(");
        for end in rows(at(10, 6, 1), at(10, 6, 4), S)
            .into_iter()
            .chain([window.1])
        {
            let read = |reader: &ArchiveReader| {
                metriken_query::fixtures::take_union_held_peak();
                let got = range(reader, query, (window.0, end, 1.0), Path_::Batched);
                (got, metriken_query::fixtures::take_union_held_peak())
            };
            let ((got, held), (want, _)) = (read(&union), read(&single));
            if batched {
                assert!(held > 0, "{query} to {end}: the group's batched scan");
            }
            assert_eq!(got.len(), 1, "{query}");
            assert_eq!(got[0].points.len(), want[0].points.len(), "{query}");
            for (a, b) in got[0].points.iter().zip(&want[0].points) {
                assert!(
                    a.0 == b.0 && close(a.1, b.1),
                    "batched {query} to {}, at {}: {} against {}",
                    (end - BASE) / S,
                    (ns(a.0) - BASE) / S,
                    a.1,
                    b.1
                );
            }
        }
        for t in rows(at(10, 5, 55), at(10, 6, 15), S) {
            let value = |reader: &ArchiveReader| {
                let QueryResult::Vector { result, .. } =
                    reader.query(query, Some(t as f64 / 1e9)).unwrap()
                else {
                    panic!("not a vector");
                };
                assert_eq!(result.len(), 1, "{query} at {t}");
                result[0].value.1
            };
            let (a, b) = (value(&union), value(&single));
            assert!(
                close(a, b),
                "instant {query} at {}: {a} against {b}",
                (t - BASE) / S
            );
        }
    }
}

/// `curved` with the gauge 1000 higher: a dump whose `g` disagrees with
/// the record's at every row they share.
fn curved_conflicting(ts: u64) -> Read {
    let mut read = curved(ts);
    read.gauges[0].1 += 1000;
    read
}

/// Where the record (to 10:06:00) and the dump (from 10:04:00) disagree at
/// every row they share, the record answers by rank at its last row, and a
/// read of the value goes on giving that row until the dump has a later
/// one: `g` at 10:06:00 to 10:06:04 is the record's 10:06:00 value, the
/// dump's row first answering at 10:06:05. That the dump's run goes on past
/// the shared row does not make its value there win. (A range function
/// such as `last_over_time(g[5s])` still takes the dump's window there, as
/// a rate must; the journal records it.)
#[test]
fn a_value_read_after_a_member_ends_takes_only_a_later_row() {
    let dir = tempfile::tempdir().unwrap();
    let record = dir.path().join("record.dendro");
    let buffer = dir.path().join("buffer.dendro");
    for (path, rows, read) in [
        (
            &record,
            rows(at(10, 0, 0), at(10, 6, 0), 5 * S),
            curved as fn(u64) -> Read,
        ),
        (
            &buffer,
            rows(at(10, 4, 0), at(10, 10, 0), 5 * S),
            curved_conflicting,
        ),
    ] {
        write(
            path,
            &[spec(
                &[("host", "a"), ("source", "rezolus")],
                &[("e", at(10, 0, 0))],
                rows,
                read,
            )],
        );
    }
    let both = dir.path().join("both.dendro");
    combine(&both, &[(&record, None), (&buffer, None)]);
    let union = open(&both);
    assert_eq!(union.read_groups().len(), 1);
    // The record's value at its last row, and the dump's at its next.
    let (held, next) = (36_360.0, 37_365.0);
    {
        let query = "g";
        let want = |t: u64| if t < at(10, 6, 5) { held } else { next };
        for t in rows(at(10, 6, 0), at(10, 6, 5), S) {
            let QueryResult::Vector { result, .. } =
                union.query(query, Some(t as f64 / 1e9)).unwrap()
            else {
                panic!("not a vector");
            };
            assert_eq!(result.len(), 1, "{query} at {t}");
            assert_eq!(
                result[0].value.1,
                want(t),
                "instant {query} at {}",
                (t - BASE) / S
            );
        }
        let got = one_series(&union, query, (at(10, 6, 0), at(10, 6, 5), 1.0));
        for (t, v) in &got.points {
            assert_eq!(*v, want(ns(*t)), "{query} at {}", (ns(*t) - BASE) / S);
        }
        assert_eq!(got.points.len(), 6, "{query}");
    }
}

/// In raw mode a gauge's points fall at its rows: the dump's row at
/// 10:06:05, an interval past the record's last, is a point, as it is in
/// one recording of the same rows.
#[test]
fn a_raw_gauge_keeps_the_row_after_a_member_ends() {
    let dir = tempfile::tempdir().unwrap();
    let (union, single) = record_ending_inside_a_dump(dir.path());
    let raw = QueryOptions::with_rate_mode(metriken_query::RateMode::Raw);
    let points = |reader: &ArchiveReader| {
        let got = from_matrix(
            reader
                .query_range_opts(
                    "g",
                    at(10, 5, 0) as f64 / 1e9,
                    at(10, 8, 0) as f64 / 1e9,
                    1.0,
                    &raw,
                )
                .unwrap(),
        );
        assert_eq!(got.len(), 1);
        got[0].points.clone()
    };
    assert_eq!(points(&union), points(&single));
}

/// `cpu_cycles` at a rate rising 2/s every second (1000 + 2s per second,
/// `s` seconds after `BASE`), so a shifted window reads a different rate.
fn rising(ts: u64) -> Read {
    let s = (ts - BASE) / S;
    Read {
        counters: vec![("cpu_cycles", (ts - BASE) / MS + s * s)],
        gauges: Vec::new(),
        histograms: Vec::new(),
        window: MS,
    }
}

/// `offset` and `@` on a range selector shift a group's window as they do
/// a single source's: over a source and its copy, and over a record and a
/// dump of one process, every path gives the single source's answer, the
/// rate over the shifted window.
#[test]
fn offset_and_at_over_a_group_read_the_shifted_window() {
    let dir = tempfile::tempdir().unwrap();
    let one = |path: &Path, rows: Vec<u64>| {
        write(
            path,
            &[spec(
                &[("host", "a"), ("source", "rezolus")],
                &[("e", at(10, 0, 0))],
                rows,
                rising,
            )],
        )
    };
    let a = dir.path().join("a.dendro");
    one(&a, rows(at(10, 0, 0), at(10, 10, 0), S));
    let copies = dir.path().join("copies.dendro");
    combine(&copies, &[(&a, None), (&a, None)]);
    let record = dir.path().join("record.dendro");
    one(&record, rows(at(10, 0, 0), at(10, 6, 0), S));
    let buffer = dir.path().join("buffer.dendro");
    one(&buffer, rows(at(10, 4, 0), at(10, 10, 0), S));
    let dump = dir.path().join("dump.dendro");
    combine(&dump, &[(&record, None), (&buffer, None)]);
    let alone = open(&a);
    let window = (at(10, 3, 0), at(10, 8, 0), 1.0);
    let at_s = at(10, 5, 0) / S;
    // The rate over `[t - 1m, t]` is the rate at its middle.
    let rate_at = |t: f64| 1000.0 + 2.0 * (t - BASE as f64 / 1e9 - 30.0);
    // A query and its value at each point's time.
    type Want = Box<dyn Fn(f64) -> f64>;
    let cases: Vec<(String, Want)> = vec![
        ("rate(cpu_cycles[1m])".into(), Box::new(rate_at)),
        (
            "rate(cpu_cycles[1m] offset 30s)".into(),
            Box::new(move |t| rate_at(t - 30.0)),
        ),
        (
            "rate(cpu_cycles[1m] offset -4s)".into(),
            Box::new(move |t| rate_at(t + 4.0)),
        ),
        (
            format!("rate(cpu_cycles[1m] @ {at_s})"),
            Box::new(move |_| rate_at(at_s as f64)),
        ),
        (
            format!("rate(cpu_cycles[1m] @ {at_s} offset 30s)"),
            Box::new(move |_| rate_at(at_s as f64 - 30.0)),
        ),
        (
            "increase(cpu_cycles[1m] offset 30s)".into(),
            Box::new(move |t| 60.0 * rate_at(t - 30.0)),
        ),
        (
            "sum(rate(cpu_cycles[1m] offset 30s))".into(),
            Box::new(move |t| rate_at(t - 30.0)),
        ),
    ];
    for union in [open(&copies), open(&dump)] {
        assert_eq!(union.read_groups().len(), 1);
        assert_eq!(union.sources().len(), 2);
        for (query, want) in &cases {
            let alone = one_series(&alone, query, window);
            let got = one_series(&union, query, window);
            assert_eq!(got.points, alone.points, "{query}");
            assert_eq!(got.points.len(), 301, "{query}");
            for &(t, v) in &got.points {
                assert!(
                    (v - want(t)).abs() < 1e-6,
                    "{query} at {t}: {v}, want {}",
                    want(t)
                );
            }
        }
    }
}

/// `timestamp` of a gauge over a group is the time of the sample read, as
/// over one source, with or without `offset`: rows every 5 s read at every
/// second give the row's time, not the evaluation time. The record ends
/// after the window: a gauge at the handover from a record to a dump is
/// another matter.
#[test]
fn timestamp_over_a_group_is_the_sample_time() {
    let dir = tempfile::tempdir().unwrap();
    let one = |path: &Path, rows: Vec<u64>| {
        write(
            path,
            &[spec(
                &[("host", "a"), ("source", "rezolus")],
                &[("e", at(10, 0, 0))],
                rows,
                cycles,
            )],
        )
    };
    let a = dir.path().join("a.dendro");
    one(&a, rows(at(10, 0, 0), at(10, 10, 0), 5 * S));
    let copies = dir.path().join("copies.dendro");
    combine(&copies, &[(&a, None), (&a, None)]);
    let record = dir.path().join("record.dendro");
    one(&record, rows(at(10, 0, 0), at(10, 9, 0), 5 * S));
    let buffer = dir.path().join("buffer.dendro");
    one(&buffer, rows(at(10, 4, 0), at(10, 10, 0), 5 * S));
    let dump = dir.path().join("dump.dendro");
    combine(&dump, &[(&record, None), (&buffer, None)]);
    let alone = open(&a);
    let window = (at(10, 3, 0), at(10, 8, 0), 1.0);
    // The last row at or before `t`, in seconds.
    let row_at = |t: f64| (t / 5.0).floor() * 5.0;
    type Want = Box<dyn Fn(f64) -> f64>;
    let cases: Vec<(&str, Want)> = vec![
        ("timestamp(g)", Box::new(row_at)),
        (
            "timestamp(g offset 30s)",
            Box::new(move |t| row_at(t - 30.0)),
        ),
    ];
    for union in [open(&copies), open(&dump)] {
        assert_eq!(union.read_groups().len(), 1);
        for (query, want) in &cases {
            let alone = one_series(&alone, query, window);
            let got = one_series(&union, query, window);
            assert_eq!(got.points, alone.points, "{query}");
            assert_eq!(got.points.len(), 301, "{query}");
            for &(t, v) in &got.points {
                assert_eq!(v, want(t), "{query} at {t}");
            }
        }
    }
}

/// Host a restarting at 10:05:00 after 3, 6, 12 or 60 s with no rows, or
/// leaving then, beside host b; and a with rows every 7 s, restarting after
/// 12 or 60 s or leaving. The inner expression is evaluated past
/// its last point (a step, or the counter's interval when longer), so an
/// instant's last inner point is what it is in a longer query: instants
/// and short ranges of `rate` of a subquery of `rate`, `irate` or
/// `sum by (host) (rate(...))` give the 10:02 to 10:09 range's points just
/// before the restart or the leave too.
#[test]
fn instants_equal_the_range_just_before_a_restart_or_a_leave() {
    let dir = tempfile::tempdir().unwrap();
    let r = at(10, 5, 0);
    let whole = (at(10, 0, 0), at(10, 10, 0));
    let b = || host_spec("b", 1.3, whole, &[], (None, None));
    let mut readers = Vec::new();
    for down in [3, 6, 12, 60] {
        let a = host_spec("a", 0.0, whole, &[r], (None, Some((r - S, r + down * S))));
        readers.push((
            format!("down {down} s"),
            archive(dir.path(), &format!("down{down}"), &[a, b()]),
        ));
    }
    let a = host_spec("a", 0.0, (at(10, 0, 0), r - S), &[], (None, None));
    readers.push((
        "leaves".to_string(),
        archive(dir.path(), "leaves", &[a, b()]),
    ));
    // Rows every 7 s, longer than the step: the inner expression is
    // evaluated the counter's interval past its last point.
    for down in [12, 60] {
        let mut a = host_spec("a", 0.0, whole, &[r], (None, Some((r - S, r + down * S))));
        a.rows.retain(|t| (t - whole.0).is_multiple_of(7 * S));
        readers.push((
            format!("rows every 7 s, down {down} s"),
            archive(dir.path(), &format!("seven{down}"), &[a, b()]),
        ));
    }
    let mut a = host_spec("a", 0.0, (at(10, 0, 0), r - S), &[], (None, None));
    a.rows.retain(|t| (t - whole.0).is_multiple_of(7 * S));
    readers.push((
        "rows every 7 s, leaves".to_string(),
        archive(dir.path(), "sevenleaves", &[a, b()]),
    ));
    for (name, reader) in &readers {
        for query in [
            "rate(rate(cpu_cycles[1m])[1m:5s])",
            "rate(irate(cpu_cycles[10s])[1m:5s])",
            "rate(sum by (host) (rate(cpu_cycles[1m]))[1m:5s])",
        ] {
            eprintln!("{name}: {query}");
            assert_shorter_queries_agree(
                reader,
                query,
                ((r - 10 * S, r + 70 * S), 1),
                ((r - 60 * S, r + 60 * S), 30),
            );
        }
    }
}

/// Eight hosts restarting 2 s apart from 10:04:50, each with its rows
/// stopped for 12 s, beside host b: instants give the 10:02 to 10:09
/// range's points on the batched and the per-series path.
#[test]
fn restarts_two_seconds_apart_give_the_ranges_points() {
    let dir = tempfile::tempdir().unwrap();
    let whole = (at(10, 0, 0), at(10, 10, 0));
    const HOSTS: [&str; 8] = ["a", "c", "d", "e", "f", "g", "h", "i"];
    let mut specs: Vec<Spec> = (0..8u64)
        .map(|i| {
            let ri = at(10, 4, 50) + 2 * i * S;
            host_spec(
                HOSTS[i as usize],
                i as f64 * 0.4,
                whole,
                &[ri],
                (None, Some((ri - S, ri + 12 * S))),
            )
        })
        .collect();
    specs.push(host_spec("b", 1.3, whole, &[], (None, None)));
    let reader = archive(dir.path(), "many", &specs);
    let query = "rate(sum(rate(cpu_cycles[1m]))[1m:5s])";
    let close = |g: f64, w: f64| (g - w).abs() <= 1e-9 * w.abs().max(1.0);
    for (path, t) in [Path_::Batched, Path_::PerSeries]
        .into_iter()
        .flat_map(|p| {
            (at(10, 4, 45)..=at(10, 5, 30))
                .step_by(S as usize)
                .map(move |t| (p, t))
        })
    {
        let full = by_labels(&reader, query, (at(10, 2, 0), at(10, 9, 0), 1.0), path);
        let got = instant_by_labels(&reader, query, t);
        let want: BTreeMap<&Labels, f64> = full
            .iter()
            .filter_map(|(l, pts)| pts.iter().find(|p| ns(p.0) == t).map(|p| (l, p.1)))
            .collect();
        let at_s = (t - at(10, 0, 0)) / S;
        assert_eq!(
            got.keys().collect::<Vec<_>>(),
            want.keys().copied().collect::<Vec<_>>(),
            "{query} at +{at_s}s ({path:?})"
        );
        for (labels, (_, g)) in &got {
            assert!(
                close(*g, want[labels]),
                "{query} at +{at_s}s ({path:?}): {g} against {}",
                want[labels]
            );
        }
    }
}

/// A source of `cpu_cycles{host, cpu}` for cpus 0 and 1, each counting at
/// [`varying`]'s rate (`phase`, and `phase + 0.7` for cpu 1) with rows each
/// second from 10:00 to 10:10 where `row` says, whose producer restarts at
/// each of `restarts`, starting both counters again below where they were.
/// Cpu 1 has a value only where `cpu1` says.
fn two_cpu_spec(
    host: &'static str,
    phase: f64,
    restarts: &[u64],
    row: impl Fn(u64) -> bool,
    cpu1: impl Fn(u64) -> bool + Send + Sync + 'static,
) -> Spec {
    const NAMES: [&str; 3] = ["e1", "e2", "e3"];
    let from = at(10, 0, 0);
    let mut epochs = vec![(NAMES[0], from)];
    for (k, r) in restarts.iter().enumerate() {
        epochs.push((NAMES[k + 1], *r));
    }
    let starts: Vec<u64> = restarts.to_vec();
    let read = move |ts: u64| {
        let k = starts.partition_point(|r| *r <= ts);
        let (base, start) = match k {
            0 => (10_000_000_000_000u64, from),
            k => (10_000_000_000_000 / (2 * k as u64), starts[k - 1]),
        };
        let mut counters = vec![("cpu_cycles/cpu=0", base + varying(ts - start, phase))];
        if cpu1(ts) {
            counters.push((
                "cpu_cycles/cpu=1",
                base / 3 + varying(ts - start, phase + 0.7),
            ));
        }
        Read {
            counters,
            gauges: vec![("g", 1)],
            histograms: Vec::new(),
            window: MS,
        }
    };
    let rows = rows(from, at(10, 10, 0), S)
        .into_iter()
        .filter(|t| row(*t))
        .collect();
    let labels: &'static [(&'static str, &'static str)] =
        Box::leak(vec![("host", host)].into_boxed_slice());
    spec(labels, &epochs, rows, read)
}

/// `rate`, `increase` and `irate` of `sum(cpu_cycles)[1m:5s]` over two
/// hosts, one of which restarts (with and without downtime), joins,
/// leaves, loses a series at a restart, has a series stop inside an epoch,
/// or has a gap of 20 s inside an epoch in one series or in all its rows:
/// inside the subquery each counter reads its own increase so far, so no
/// point is above the selector's `sum(rate(cpu_cycles[1m]))` (or `[5s]`,
/// or `increase`) at its highest over the query, as a drop read as a reset
/// would be (by up to 1e7 times); with a gap no longer than the range, the
/// sum is within 1% of the same hosts' with no gap, its counters' increase
/// across the gap added; and every point is the same in shorter ranges and
/// as an instant.
#[test]
fn a_sum_of_counters_in_a_subquery_reads_each_ones_increase_so_far() {
    let dir = tempfile::tempdir().unwrap();
    let r = at(10, 5, 0);
    let b = || two_cpu_spec("b", 1.3, &[], |_| true, |_| true);
    let unbroken = archive(
        dir.path(),
        "unbroken",
        &[two_cpu_spec("a", 0.0, &[], |_| true, |_| true), b()],
    );
    type Case = (&'static str, Spec, bool);
    let cases: Vec<Case> = vec![
        (
            "restart",
            two_cpu_spec("a", 0.0, &[r], |_| true, |_| true),
            false,
        ),
        (
            "restart down 12 s",
            two_cpu_spec("a", 0.0, &[r], move |t| t < r || t >= r + 12 * S, |_| true),
            false,
        ),
        (
            "leave",
            two_cpu_spec("a", 0.0, &[], move |t| t < r, |_| true),
            false,
        ),
        (
            "join",
            two_cpu_spec("a", 0.0, &[], move |t| t >= r, |_| true),
            false,
        ),
        (
            "cpu 1 lost at the restart",
            two_cpu_spec("a", 0.0, &[r], |_| true, move |t| t < r),
            false,
        ),
        (
            "cpu 1 stops inside an epoch",
            two_cpu_spec("a", 0.0, &[], |_| true, move |t| t < r),
            false,
        ),
        (
            "cpu 1 gap of 20 s",
            two_cpu_spec("a", 0.0, &[], |_| true, move |t| t < r || t >= r + 20 * S),
            true,
        ),
        (
            "rows gap of 20 s",
            two_cpu_spec("a", 0.0, &[], move |t| t < r || t >= r + 20 * S, |_| true),
            true,
        ),
    ];
    let window = (at(10, 2, 0), at(10, 9, 0), 5.0);
    let peak = |reader: &ArchiveReader, q: &str| -> f64 {
        range(reader, q, window, Path_::Batched)
            .iter()
            .flat_map(|s| s.points.iter().map(|p| p.1))
            .fold(0.0, f64::max)
    };
    for (k, (name, a, gap)) in cases.into_iter().enumerate() {
        let reader = archive(dir.path(), &format!("case{k}"), &[a, b()]);
        for (query, selector) in [
            ("rate(sum(cpu_cycles)[1m:5s])", "sum(rate(cpu_cycles[1m]))"),
            (
                "increase(sum(cpu_cycles)[1m:5s])",
                "sum(increase(cpu_cycles[1m]))",
            ),
            ("irate(sum(cpu_cycles)[1m:5s])", "sum(rate(cpu_cycles[5s]))"),
        ] {
            let got = one_series(&reader, query, window);
            let bound = peak(&reader, selector);
            for &(t, v) in &got.points {
                assert!(
                    v <= bound * 1.01,
                    "[{name}] {query} at +{}s: {v}, the selector's peak {bound}",
                    (ns(t) - at(10, 0, 0)) / S
                );
            }
            if gap && !query.starts_with("irate") {
                let want = one_series(&unbroken, query, window);
                assert_eq!(got.points.len(), want.points.len(), "[{name}] {query}");
                for (g, w) in got.points.iter().zip(&want.points) {
                    assert!(
                        (g.1 - w.1).abs() <= 0.01 * w.1,
                        "[{name}] {query} at +{}s: {} against {} with no gap",
                        (ns(g.0) - at(10, 0, 0)) / S,
                        g.1,
                        w.1
                    );
                }
            }
            assert_shorter_queries_agree(
                &reader,
                query,
                ((at(10, 4, 30), at(10, 6, 30)), 5),
                ((at(10, 3, 0), at(10, 7, 0)), 30),
            );
        }
    }
}

/// Copies of one process (one producer epoch) inside a subquery count
/// once, and a series runs on where one copy stops and another goes on. A
/// record to 10:10 and a dump of the same process that holds 10:00 to
/// 10:00:30 and then 10:05 on, or 10:10:01 on: the subquery's points run to
/// the query's end at 10:15, and across 10:10, where neither one's rows
/// span the second from the record's last row to the dump's first (each
/// one's rows there are further apart than the range), the dump takes over
/// from the record's value. So `rate(sum(cpu_cycles)[1m:5s])` and
/// `increase(sum(cpu_cycles)[2m:5s])` stay at the counter's 1000 a second.
/// And a recorder at 100 ms beside one at 1 s, over a counter that adds
/// 1000 at 0.9 s past each second: the finer answers, so `irate` of a
/// subquery at 100 ms reads the step (500 between two inner points, 5000 a
/// second), not the coarse recorder's line between its rows (1000 a
/// second).
#[test]
fn copies_of_one_process_in_a_subquery_count_once_and_the_finer_answers() {
    for dump_from in [at(10, 5, 0), at(10, 10, 1)] {
        let dir = tempfile::tempdir().unwrap();
        let dump = rows(at(10, 0, 0), at(10, 0, 30), S)
            .into_iter()
            .chain(rows(dump_from, at(10, 20, 0), S))
            .collect();
        let union = record_and_dump(dir.path(), rows(at(10, 0, 0), at(10, 10, 0), S), dump);
        for (query, want) in [
            ("rate(sum(cpu_cycles)[1m:5s])", 1000.0),
            ("increase(sum(cpu_cycles)[2m:5s])", 120_000.0),
        ] {
            let s = one_series(&union, query, (at(10, 8, 0), at(10, 15, 0), 5.0));
            assert_eq!(s.points.len(), 85, "{query}");
            for &(t, v) in &s.points {
                assert!(
                    (v - want).abs() < 1e-6,
                    "dump from {}: {query} at {}: {v}",
                    dump_from - BASE,
                    t - BASE as f64 / 1e9
                );
            }
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("two.dendro");
    let read = |window: u64| {
        move |ts: u64| Read {
            counters: vec![("cpu_cycles", 1000 * ((ts - BASE + 100 * MS) / S))],
            gauges: Vec::new(),
            histograms: Vec::new(),
            window,
        }
    };
    write(
        &path,
        &[
            spec(
                &[("host", "a")],
                &[("e", at(10, 0, 0))],
                rows(at(10, 0, 0), at(10, 4, 0), S),
                read(10 * MS),
            ),
            spec(
                &[("host", "a")],
                &[("e", at(10, 0, 0))],
                rows(at(10, 1, 0) + 550 * MS, at(10, 2, 0), 100 * MS),
                read(MS),
            ),
        ],
    );
    let s = one_series(
        &open(&path),
        "irate(sum(cpu_cycles)[2s:100ms])",
        (at(10, 1, 10), at(10, 1, 50), 1.0),
    );
    assert_eq!(s.points.len(), 41);
    for &(t, v) in &s.points {
        assert!(
            (v - 5000.0).abs() < 1e-6,
            "finer: at {}: {v}",
            t - BASE as f64 / 1e9
        );
    }
}

/// A source of `cpu_cycles{host}` reading `count(ns since BASE)` at each
/// of `rows`, in producer epochs `epochs`.
fn counting(
    host: &'static str,
    epochs: &[(&'static str, u64)],
    rows: Vec<u64>,
    count: impl Fn(u64) -> u64 + 'static,
) -> Spec {
    let labels: &'static [(&'static str, &'static str)] =
        Box::leak(vec![("host", host)].into_boxed_slice());
    spec(labels, epochs, rows, move |ts| Read {
        counters: vec![("cpu_cycles", count(ts - BASE))],
        gauges: Vec::new(),
        histograms: Vec::new(),
        window: MS,
    })
}

/// Every point of `query` over `window` on `reader` is `want`, to within
/// 1e-9 of it, and there are `points` of them.
fn assert_all(
    reader: &ArchiveReader,
    query: &str,
    window: (u64, u64, f64),
    want: f64,
    points: usize,
) {
    let s = one_series(reader, query, window);
    assert_eq!(s.points.len(), points, "{query}: {:?}", s.points);
    for &(t, v) in &s.points {
        assert!(
            (v - want).abs() <= 1e-9 * want,
            "{query} at +{}s: {v}, want {want}",
            (ns(t) - at(10, 0, 0)) / S
        );
    }
}

/// `n` row times every `every` from `from`, each 0 to 10 ms late.
fn late_rows(from: u64, n: u64, every: u64) -> Vec<u64> {
    (0..n)
        .map(|k| from + k * every + (k * 7919 % 11) * MS)
        .collect()
}

/// A counter whose rows are further apart than a subquery's range (60 s
/// rows, `[30s:5s]`) is read across them: two rows a normal step apart are
/// no gap, whatever the range. Alone, at 1000 a second, `rate` and `irate`
/// of `sum(cpu_cycles)[30s:5s]` are 1000 and `increase` 30,000; beside a
/// host with rows each second at 100 a second the sum's `rate` is 1100.
/// And each point is the same in
/// shorter ranges and as an instant, so the rows before and after a short
/// query are read far enough to decide, also where a row is missing.
#[test]
fn rows_further_apart_than_the_range_add_their_increase() {
    let dir = tempfile::tempdir().unwrap();
    let slow = || {
        counting(
            "slow",
            &[("s", at(10, 0, 0))],
            rows(at(10, 0, 0), at(10, 10, 0), MIN),
            |ns| ns / MS,
        )
    };
    let fast = counting(
        "fast",
        &[("f", at(10, 0, 0))],
        rows(at(10, 0, 0), at(10, 10, 0), S),
        |ns| ns / (10 * MS),
    );
    let alone = archive(dir.path(), "alone", &[slow()]);
    let beside = archive(dir.path(), "beside", &[slow(), fast]);
    let window = (at(10, 2, 0), at(10, 8, 0), 5.0);
    for (reader, rate) in [(&alone, 1000.0), (&beside, 1100.0)] {
        assert_all(reader, "rate(sum(cpu_cycles)[30s:5s])", window, rate, 73);
        assert_all(reader, "irate(sum(cpu_cycles)[30s:5s])", window, rate, 73);
        assert_all(
            reader,
            "increase(sum(cpu_cycles)[30s:5s])",
            window,
            30.0 * rate,
            73,
        );
    }
    for query in [
        "rate(sum(cpu_cycles)[30s:5s])",
        "rate(sum(cpu_cycles)[10s:5s])",
    ] {
        assert_shorter_queries_agree(
            &alone,
            query,
            ((at(10, 4, 0), at(10, 6, 0)), 5),
            ((at(10, 3, 0), at(10, 7, 0)), 30),
        );
    }
    // Without the row at 10:04 the rows either side, two minutes apart, are
    // still no hole apart, and a short query reads the one before it.
    let mut missing = slow();
    missing.rows.retain(|t| *t != at(10, 4, 0));
    let missing = archive(dir.path(), "missing", &[missing]);
    assert_all(
        &missing,
        "rate(sum(cpu_cycles)[10s:5s])",
        window,
        1000.0,
        73,
    );
    assert_shorter_queries_agree(
        &missing,
        "rate(sum(cpu_cycles)[10s:5s])",
        ((at(10, 4, 0), at(10, 6, 0)), 5),
        ((at(10, 3, 0), at(10, 7, 0)), 30),
    );
}

/// Rows a minute apart and up to 10 ms late are no gap for a subquery of a
/// minute: `increase(cpu_cycles[1m:5s])` of a counter at 1000 a second is
/// 60,000 at every point, and `rate` of the sum 1000. Over two copies of
/// one process, a record to 10:05 and a dump on from the next row, both
/// late, the hand-over between them is no gap either.
#[test]
fn late_rows_are_no_gap() {
    let dir = tempfile::tempdir().unwrap();
    let one = archive(
        dir.path(),
        "late",
        &[counting(
            "a",
            &[("e", at(10, 0, 0))],
            late_rows(at(10, 0, 0), 11, MIN),
            |ns| ns / MS,
        )],
    );
    let window = (at(10, 2, 0), at(10, 9, 0), 5.0);
    assert_all(&one, "increase(cpu_cycles[1m:5s])", window, 60_000.0, 85);
    assert_all(&one, "rate(sum(cpu_cycles)[1m:5s])", window, 1000.0, 85);
    let path = dir.path().join("copies.dendro");
    let all = late_rows(at(10, 0, 0), 11, MIN);
    write(
        &path,
        &[
            counting("a", &[("e", at(10, 0, 0))], all[..6].to_vec(), |ns| ns / MS),
            counting(
                "a",
                &[("e", at(10, 0, 0))],
                // The dump also holds the record's first row, which makes
                // the two copies of one process.
                [&all[..1], &all[6..]].concat(),
                |ns| ns / MS,
            ),
        ],
    );
    let copies = open(&path);
    assert_eq!(copies.read_groups().len(), 1);
    assert_all(
        &copies,
        "increase(sum(cpu_cycles)[1m:5s])",
        window,
        60_000.0,
        85,
    );
    assert_all(&copies, "rate(sum(cpu_cycles)[1m:5s])", window, 1000.0, 85);
}

/// A restart whose new epoch starts higher than the old one ended (from
/// 10^12 where the old one reached 300,000) adds nothing across it, as one
/// that starts lower: `rate(sum(cpu_cycles)[1m:5s])` stays within the
/// counter's 1000 a second, less the second across the restart.
#[test]
fn a_restart_that_starts_higher_adds_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let r = at(10, 5, 0);
    let reader = archive(
        dir.path(),
        "higher",
        &[counting(
            "a",
            &[("e1", at(10, 0, 0)), ("e2", r)],
            rows(at(10, 0, 0), at(10, 10, 0), S),
            move |ns| match BASE + ns < r {
                true => ns / MS,
                false => 1_000_000_000_000 + (BASE + ns - r) / MS,
            },
        )],
    );
    for (query, want) in [
        ("rate(sum(cpu_cycles)[1m:5s])", 1000.0),
        ("increase(sum(cpu_cycles)[1m:5s])", 60_000.0),
    ] {
        let s = one_series(&reader, query, (at(10, 2, 0), at(10, 9, 0), 5.0));
        assert_eq!(s.points.len(), 85, "{query}");
        for &(t, v) in &s.points {
            assert!(
                v <= want * (1.0 + 1e-9) && v >= want * 59.0 / 60.0 - 1e-6,
                "{query} at +{}s: {v}",
                (ns(t) - at(10, 0, 0)) / S
            );
        }
    }
}

/// Two copies of one process (the second also holds the first 30 s) that
/// hand over across a gap longer than the range and than a normal step
/// (rows each second to 10:03, then from 10:06) leave the gap empty: the subquery's points end a step past the
/// first copy's last inner point and resume a range past the second's
/// first row, at the counter's 1000 a second.
#[test]
fn copies_that_hand_over_across_a_long_gap_leave_it_empty() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gap.dendro");
    write(
        &path,
        &[
            counting(
                "a",
                &[("e", at(10, 0, 0))],
                rows(at(10, 0, 0), at(10, 3, 0), S),
                |ns| ns / MS,
            ),
            counting(
                "a",
                &[("e", at(10, 0, 0))],
                [
                    rows(at(10, 0, 0), at(10, 0, 30), S),
                    rows(at(10, 6, 0), at(10, 10, 0), S),
                ]
                .concat(),
                |ns| ns / MS,
            ),
        ],
    );
    let reader = open(&path);
    assert_eq!(reader.read_groups().len(), 1);
    let s = one_series(
        &reader,
        "rate(sum(cpu_cycles)[1m:5s])",
        (at(10, 1, 0), at(10, 9, 0), 5.0),
    );
    for &(t, v) in &s.points {
        let t = ns(t);
        assert!(
            t <= at(10, 3, 0) || t > at(10, 6, 0),
            "a point in the gap at +{}s: {v}",
            (t - at(10, 0, 0)) / S
        );
        assert!(
            (v - 1000.0).abs() < 1e-6,
            "at +{}s: {v}",
            (t - at(10, 0, 0)) / S
        );
    }
    assert!(s.points.iter().any(|p| ns(p.0) > at(10, 7, 0)));
}

/// Two copies of one process that hand over with no rows of one spanning
/// the other's (a record to 10:02, then a dump from the next second, which
/// also holds the first 30 s) and
/// read differently: where the later one reads 10^9 less, `rate` and
/// `increase` of the subquery count nothing for the drop, and every later
/// point is the counter's own, not held down until the later copy counts
/// back up.
#[test]
fn copies_that_hand_over_lower_lose_nothing_after() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lower.dendro");
    write(
        &path,
        &[
            counting(
                "a",
                &[("e", at(10, 0, 0))],
                rows(at(10, 0, 0), at(10, 2, 0), S),
                |ns| 1_000_000_000 + ns / MS,
            ),
            counting(
                "a",
                &[("e", at(10, 0, 0))],
                [
                    rows(at(10, 0, 0), at(10, 0, 30), S),
                    rows(at(10, 2, 1), at(10, 10, 0), S),
                ]
                .concat(),
                |ns| ns / MS,
            ),
        ],
    );
    let reader = open(&path);
    assert_eq!(reader.read_groups().len(), 1);
    let s = one_series(
        &reader,
        "increase(sum(cpu_cycles)[1m:5s])",
        (at(10, 1, 0), at(10, 9, 0), 5.0),
    );
    for &(t, v) in &s.points {
        let t = ns(t);
        let want = if t < at(10, 2, 0) || t > at(10, 3, 1) {
            60_000.0
        } else {
            59_000.0
        };
        assert!(
            (v - want).abs() < 1e-6
                || (t >= at(10, 2, 0) && t <= at(10, 3, 1) && (59_000.0..=60_000.0).contains(&v)),
            "at +{}s: {v}",
            (t - at(10, 0, 0)) / S
        );
    }
}

/// Two copies of one process that overlap and read differently (the
/// second 10^9 more, with rows every 700 ms where the first has them each
/// second): the finer copy's rows answer where it has them, so `deriv` of
/// a subquery of the counter, which reads its values as they are, is the
/// counter's 1000 a second, not a swing between the copies.
#[test]
fn overlapping_copies_give_one_copys_values() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("overlap.dendro");
    write(
        &path,
        &[
            counting(
                "a",
                &[("e", at(10, 0, 0))],
                rows(at(10, 0, 0), at(10, 10, 0), S),
                |ns| ns / MS,
            ),
            counting(
                "a",
                &[("e", at(10, 0, 0))],
                rows(at(10, 0, 0) + 500 * MS, at(10, 10, 0), 700 * MS),
                |ns| 1_000_000_000 + ns / MS,
            ),
        ],
    );
    let reader = open(&path);
    assert_eq!(reader.read_groups().len(), 1);
    // `deriv` reads the values as they are, the last row's at each inner
    // point, so it is within a few per mille of the counter's rate.
    let s = one_series(
        &reader,
        "deriv(sum(cpu_cycles)[1m:5s])",
        (at(10, 2, 0), at(10, 8, 0), 5.0),
    );
    assert_eq!(s.points.len(), 73);
    for &(t, v) in &s.points {
        assert!((v - 1000.0).abs() < 10.0, "deriv at {t}: {v}");
    }
    assert_all(
        &reader,
        "rate(sum(cpu_cycles)[1m:5s])",
        (at(10, 2, 0), at(10, 8, 0), 5.0),
        1000.0,
        73,
    );
}

/// A finer copy with a hole of 20 s (no longer than the range) where a
/// coarser copy has rows: the coarser copy's rows answer inside the hole,
/// so the increase there is where the counter made it (1000 a second, then
/// 5000 for the hole's last 10 s), not spread across the hole.
/// `rate(sum(cpu_cycles)[30s:1s])` 10 s into the hole is 1000.
#[test]
fn a_coarser_copy_answers_inside_a_finer_ones_hole() {
    let dir = tempfile::tempdir().unwrap();
    let (h0, h1) = (at(10, 5, 0), at(10, 5, 20));
    let count = move |ns: u64| {
        let t = BASE + ns;
        let fast_from = h0 + 10 * S;
        if t <= fast_from {
            ns / MS
        } else {
            (fast_from - BASE) / MS + (t - fast_from) / MS * 5
        }
    };
    let path = dir.path().join("hole.dendro");
    let fine: Vec<u64> = rows(at(10, 0, 0), at(10, 10, 0), 500 * MS)
        .into_iter()
        .filter(|t| *t <= h0 || *t >= h1)
        .collect();
    write(
        &path,
        &[
            counting("a", &[("e", at(10, 0, 0))], fine, count),
            counting(
                "a",
                &[("e", at(10, 0, 0))],
                rows(at(10, 0, 0), at(10, 10, 0), S),
                count,
            ),
        ],
    );
    let reader = open(&path);
    assert_eq!(reader.read_groups().len(), 1);
    let t = h0 + 10 * S;
    let s = one_series(&reader, "rate(sum(cpu_cycles)[30s:1s])", (t, t, 1.0));
    assert_eq!(s.points.len(), 1);
    assert!((s.points[0].1 - 1000.0).abs() < 1e-6, "{:?}", s.points);
}

/// Two copies of one process with rows each second for 3 hours, half a
/// second apart: `rate(sum(cpu_cycles)[1m:5s])` and `deriv` of the
/// subquery count them once, 1000 a second at every point. (That taking a
/// copy's rows is linear in rows is `per_source`'s
/// `copies_with_many_holes_are_taken_linear_in_rows`.)
#[test]
fn copies_of_a_long_recording_count_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("long.dendro");
    let end = at(13, 0, 0);
    write_sealed(
        &path,
        &[
            counting(
                "a",
                &[("e", at(10, 0, 0))],
                rows(at(10, 0, 0), end, S),
                |ns| ns / MS,
            ),
            counting(
                "a",
                &[("e", at(10, 0, 0))],
                rows(at(10, 0, 0) + 500 * MS, end, S),
                |ns| ns / MS,
            ),
        ],
        5000,
    );
    let reader = open(&path);
    assert_eq!(reader.read_groups().len(), 1);
    for query in [
        "rate(sum(cpu_cycles)[1m:5s])",
        "deriv(sum(cpu_cycles)[1m:5s])",
    ] {
        let s = one_series(&reader, query, (at(10, 1, 0), end, 60.0));
        assert_eq!(s.points.len(), 180, "{query}");
        for p in &s.points {
            assert!((p.1 - 1000.0).abs() < 1e-6, "{query}: {p:?}");
        }
    }
}

/// Every point of `query` over 10:02 to 10:09 on `reader` is `want`, to
/// within 1e-9 of it, there is at least one, and the points do not depend
/// on the range's start or end, nor differ from instants, around `hot`.
fn assert_window_independent_at(reader: &ArchiveReader, query: &str, want: f64, hot: &[u64]) {
    let s = one_series(reader, query, (at(10, 2, 0), at(10, 9, 0), 1.0));
    assert!(!s.points.is_empty(), "{query}: no points");
    for &(t, v) in &s.points {
        assert!(
            (v - want).abs() <= 1e-9 * want,
            "{query} at +{}s: {v}, want {want}",
            (ns(t) - at(10, 0, 0)) / S
        );
    }
    assert_start_and_end_independent(reader, query, hot);
}

/// A counter whose rows go from each second to each minute at 10:05, or
/// from each minute to each second: each decision about two rows reads only
/// rows a bounded time from them, so `rate`, `increase` and `irate` of the
/// subquery give the same points as ranges of any start and end and as
/// instants, and every point is the counter's 1000 a second. Rows a minute
/// apart are further apart than `[30s:5s]` joins (35 s) and twice the
/// counter's interval (about 1 s), so that subquery has no points among
/// them.
#[test]
fn a_change_of_row_interval_gives_the_same_points_in_every_window() {
    let dir = tempfile::tempdir().unwrap();
    let (mid, end) = (at(10, 5, 0), at(10, 12, 0));
    let cat = |a: Vec<u64>, b: Vec<u64>| -> Vec<u64> { a.into_iter().chain(b).collect() };
    let cases = [
        (
            "fine_then_coarse",
            cat(rows(at(10, 0, 0), mid, S), rows(mid + MIN, end, MIN)),
        ),
        (
            "coarse_then_fine",
            cat(rows(at(10, 0, 0), mid, MIN), rows(mid + S, end, S)),
        ),
    ];
    for (name, rw) in cases {
        let reader = archive(
            dir.path(),
            name,
            &[counting("a", &[("e", at(10, 0, 0))], rw, |ns| ns / MS)],
        );
        let hot = [mid, mid + MIN];
        for (query, want) in [
            ("rate(sum(cpu_cycles)[30s:5s])", 1000.0),
            ("rate(sum(cpu_cycles)[1m:5s])", 1000.0),
            ("increase(cpu_cycles[2m:10s])", 120_000.0),
            ("irate(sum(cpu_cycles)[1m:5s])", 1000.0),
        ] {
            assert_window_independent_at(&reader, query, want, &hot);
        }
    }
    // Rows each second to 10:00, then each 5 minutes: under `[1m:5s]` rows
    // 300 s apart are neither within twice the interval nor joined, so the
    // subquery has no point among them, in a range of any window and as
    // instants alike; under `[5m:15s]` they are joined.
    let reader = archive(
        dir.path(),
        "fine_then_rare",
        &[counting(
            "a",
            &[("e", at(9, 50, 0))],
            cat(
                rows(at(9, 50, 0), at(10, 0, 0), S),
                rows(at(10, 5, 0), at(10, 30, 0), 5 * MIN),
            ),
            |ns| ns / MS,
        )],
    );
    let query = "rate(sum(cpu_cycles)[1m:5s])";
    for (from, to) in [
        (at(10, 2, 0), at(10, 9, 0)),
        (at(10, 4, 0), at(10, 11, 0)),
        (at(10, 5, 0), at(10, 5, 0)),
    ] {
        let got = range(&reader, query, (from, to, 1.0), Path_::PerSeries);
        assert!(got.iter().all(|s| s.points.is_empty()), "{query}: {got:?}");
    }
    for t in rows(at(10, 2, 0), at(10, 11, 0), 5 * S) {
        let QueryResult::Vector { result, .. } = reader.query(query, Some(t as f64 / 1e9)).unwrap()
        else {
            panic!("{query}: not a vector");
        };
        assert!(result.is_empty(), "{query} at {t}: {result:?}");
    }
    assert_window_independent_at(
        &reader,
        "rate(sum(cpu_cycles)[5m:15s])",
        1000.0,
        &[at(10, 5, 0)],
    );
}

/// A series with a row each 120 s in a table with a row each second (the
/// counter's interval): under `[30s:5s]` its rows are neither within twice
/// the interval nor within the join (35 s) of each other, so it adds
/// nothing and the sum is the other series' 10 a second; under `[3m:15s]`
/// they are joined and the sum is 1010. Either way the points do not depend
/// on the window.
#[test]
fn a_series_rarer_than_its_tables_rows_gives_the_same_points_in_every_window() {
    let dir = tempfile::tempdir().unwrap();
    let read = |ts: u64| {
        let s = (ts - BASE) / S;
        let mut counters = vec![("cpu_cycles/cpu=0", 1_000_000 + s * 10)];
        if s.is_multiple_of(120) {
            counters.push(("cpu_cycles/cpu=1", 1_000_000 + s * 1000));
        }
        Read {
            counters,
            gauges: Vec::new(),
            histograms: Vec::new(),
            window: MS,
        }
    };
    let reader = archive(
        dir.path(),
        "sparse",
        &[spec(
            &[("host", "a")],
            &[("e", at(10, 0, 0))],
            rows(at(10, 0, 0), at(10, 14, 0), S),
            read,
        )],
    );
    let hot = [at(10, 4, 0), at(10, 6, 0)];
    assert_window_independent_at(&reader, "rate(sum(cpu_cycles)[30s:5s])", 10.0, &hot);
    assert_window_independent_at(&reader, "rate(sum(cpu_cycles)[3m:15s])", 1010.0, &hot);
}

/// Three copies of one process: the first with rows each second to 10:05,
/// the second with a row at 10:00 and rows each second from 10:05:10, the
/// third with a row each minute, 5 s before it. One copy at a time reads a
/// billion ahead of the others. The hand-over from the first to the second
/// lies inside the third's rows, which give the increase across it, so
/// `rate(sum(cpu_cycles)[1m:5s])` is 1000 at every point, ranges and
/// instants alike, whichever copy is ahead.
#[test]
fn three_copies_that_disagree_read_the_true_rate_in_every_window() {
    let dir = tempfile::tempdir().unwrap();
    let (seam, end) = (at(10, 5, 0), at(10, 12, 0));
    for ahead in 0..3usize {
        let count = move |copy: usize| {
            let offset = if copy == ahead { 1_000_000_000 } else { 0 };
            move |ns: u64| ns / MS + offset
        };
        let epoch = [("e", at(10, 0, 0))];
        let third: Vec<u64> = std::iter::once(at(10, 0, 0))
            .chain(rows(at(10, 1, 0), end, MIN).into_iter().map(|t| t - 5 * S))
            .collect();
        let reader = archive(
            dir.path(),
            &format!("three{ahead}"),
            &[
                counting("a", &epoch, rows(at(10, 0, 0), seam, S), count(0)),
                counting(
                    "a",
                    &epoch,
                    std::iter::once(at(10, 0, 0))
                        .chain(rows(seam + 10 * S, end, S))
                        .collect(),
                    count(1),
                ),
                counting("a", &epoch, third, count(2)),
            ],
        );
        assert_eq!(reader.read_groups().len(), 1);
        for (query, want) in [
            ("rate(sum(cpu_cycles)[1m:5s])", 1000.0),
            ("increase(sum(cpu_cycles)[1m:5s])", 60_000.0),
        ] {
            assert_window_independent_at(&reader, query, want, &[seam + 5 * S]);
        }
    }
}

/// A conflict between two copies of one process (one row of a counter with
/// different values in each) is reported by the subqueries of `rate`,
/// `increase`, `irate` and `deriv` over the counter as by
/// `sum(rate(cpu_cycles[3s]))`: one notice, at the row, from the rows the
/// raw evaluation reads up to the query's end. A query ending before the
/// row gives none, though the subquery reads past its end. The rows are
/// kept from a row interval before the subquery's first inner point, so a
/// query of `[30s:5s]` starting 40 s after the row gives none, as the
/// selector's `rate` over 30 s does, and one starting 30 s after it gives
/// the notice. Rows whose windows differ give none.
#[test]
fn a_subquery_of_a_counter_reports_a_conflict() {
    let dir = tempfile::tempdir().unwrap();
    let edited = conflict_archive(dir.path(), "edited.dendro", cycles_edited);
    let (s, e) = (at(10, 0, 30) as f64 / 1e9, at(10, 3, 0) as f64 / 1e9);
    let notices_from = |query: &str, start: f64, end: f64| {
        let r = edited
            .query_range(query, start, end, 1.0)
            .unwrap_or_else(|e| panic!("{query}: {e}"));
        r.notices()
            .iter()
            .map(|n| match n {
                metriken_query::Notice::Conflict { first, count, .. } => (*first, *count),
                other => panic!("{query}: {other:?}"),
            })
            .collect::<Vec<_>>()
    };
    let notices = |query: &str, end: f64| notices_from(query, s, end);
    let want = notices("sum(rate(cpu_cycles[3s]))", e);
    assert_eq!(want, vec![(at(10, 1, 30) as f64 / 1e9, 1)]);
    for query in [
        "rate(sum(cpu_cycles)[1m:5s])",
        "increase(cpu_cycles[1m:5s])",
        "irate(sum(cpu_cycles)[1m:5s])",
        "deriv(cpu_cycles[1m:5s])",
    ] {
        assert_eq!(notices(query, e), want, "{query}");
        assert_eq!(
            notices(query, at(10, 1, 20) as f64 / 1e9),
            vec![],
            "{query}"
        );
    }
    let after = |secs: u64| (at(10, 1, 30) + secs * S) as f64 / 1e9;
    for query in [
        "rate(sum(cpu_cycles)[30s:5s])",
        "sum(rate(cpu_cycles[30s]))",
    ] {
        assert_eq!(notices_from(query, after(40), e), vec![], "{query}");
        assert_eq!(notices_from(query, after(30), e), want, "{query}");
    }
    // Rows at one time with different acquisition windows are two reads,
    // not a conflict, as for the selector.
    let rewindowed = conflict_archive(dir.path(), "rewindowed.dendro", cycles_rewindowed);
    for query in [
        "sum(rate(cpu_cycles[3s]))",
        "rate(sum(cpu_cycles)[1m:5s])",
        "deriv(cpu_cycles[1m:5s])",
    ] {
        let got = rewindowed
            .query_range(query, s, e, 1.0)
            .unwrap_or_else(|e| panic!("{query}: {e}"));
        assert!(got.notices().is_empty(), "{query}: {:?}", got.notices());
    }
}

/// Two copies of one recording with no producer epoch, one holding its rows
/// to 10:04:59 and the other from 10:05: across the hand-over between them
/// `increase` of a subquery adds nothing, as the selector's `increase` over
/// the group does: with no epoch, nothing says the two count on from one
/// another. Every point is the selector's.
#[test]
fn copies_with_no_epoch_hand_over_as_the_selectors_increase() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("plain.dendro");
    write(
        &p,
        &[counting(
            "a",
            &[],
            rows(at(10, 0, 0), at(10, 10, 0), S),
            |ns| ns / MS,
        )],
    );
    let both = dir.path().join("both.dendro");
    combine(
        &both,
        &[
            (&p, Some((at(10, 0, 0), at(10, 4, 59)))),
            (&p, Some((at(10, 5, 0), at(10, 10, 0)))),
        ],
    );
    let reader = open(&both);
    assert_eq!(reader.read_groups().len(), 1);
    let window = (at(10, 3, 0), at(10, 8, 0), 5.0);
    let got = one_series(&reader, "increase(sum(cpu_cycles)[1m:5s])", window);
    let want = one_series(&reader, "sum(increase(cpu_cycles[1m]))", window);
    assert_points_close(&got.points, &want.points, "increase");
}

/// Two copies of one process whose values disagree, the first (at 500 ms,
/// ranked first) ending at 10:02 inside the second's rows: where the first
/// stops, the second's own rows span the seam and give the increase across
/// it, so `increase` of a subquery adds nothing for the disagreement, with
/// the second reading 1000 or 10^9 more, or the first 10^9 more.
#[test]
fn a_subquery_over_disagreeing_copies_adds_nothing_where_one_stops() {
    for (first_more, second_more) in [(0u64, 1000u64), (0, 1_000_000_000), (1_000_000_000, 0)] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("copies.dendro");
        write(
            &path,
            &[
                counting(
                    "a",
                    &[("e", at(10, 0, 0))],
                    rows(at(10, 0, 0), at(10, 2, 0), 500 * MS),
                    move |ns| ns / MS + first_more,
                ),
                counting(
                    "a",
                    &[("e", at(10, 0, 0))],
                    rows(at(10, 0, 0), at(10, 5, 0), S),
                    move |ns| ns / MS + second_more,
                ),
            ],
        );
        let reader = open(&path);
        assert_eq!(reader.read_groups().len(), 1);
        for (query, want) in [
            ("increase(sum(cpu_cycles)[30s:5s])", 30_000.0),
            ("rate(sum(cpu_cycles)[30s:5s])", 1000.0),
        ] {
            let s = one_series(&reader, query, (at(10, 1, 0), at(10, 4, 0), 5.0));
            assert_eq!(s.points.len(), 37, "{query}");
            for &(t, v) in &s.points {
                assert!(
                    (v - want).abs() < 1e-6,
                    "first +{first_more}, second +{second_more}: {query} at +{}s: {v}",
                    (ns(t) - at(10, 0, 0)) / S
                );
            }
        }
    }
}

/// Host a holds its counter in two tables: sampler x every second, none
/// from 400 s to 900 s, and sampler y every 300 s, both counting 1000 a
/// second. With a copy of host a (a process group whose member merges its
/// streams of one label set), each series is judged by its own table's
/// interval, not the longest of the member's: in x's outage
/// `rate(sum(c)[1m:5s])` is y's 1000, and x has no series there.
#[test]
fn a_counter_in_two_tables_of_a_copied_host_is_judged_by_each_tables_interval() {
    let dir = tempfile::tempdir().unwrap();
    let s = |n: u64| at(10, 0, 0) + n * S;
    let read = move |ts: u64| {
        let n = (ts - s(0)) / S;
        let v = (ts - BASE) / MS;
        let mut counters = Vec::new();
        if n <= 400 || n >= 900 {
            counters.push(("cpu_cycles/sampler=x", v));
        }
        if n.is_multiple_of(300) {
            counters.push(("cpu_cycles/sampler=y", v));
        }
        Read {
            counters,
            gauges: vec![],
            histograms: vec![],
            window: MS,
        }
    };
    let a = || {
        let stamps: Vec<u64> = rows(s(0), s(1500), S)
            .into_iter()
            .filter(|t| {
                let n = (t - s(0)) / S;
                n <= 400 || n >= 900 || n.is_multiple_of(300)
            })
            .collect();
        spec(&[("host", "a")], &[("e", s(0))], stamps, read)
    };
    let outage = (s(465), s(895), 5.0);
    let reader = archive(dir.path(), "two-tables", &[a(), a()]);
    let got = one_series(&reader, "rate(sum(cpu_cycles)[1m:5s])", outage);
    assert_eq!(got.points.len(), 87);
    for &(t, v) in &got.points {
        assert!((v - 1000.0).abs() < 1e-6, "at {}s: {v}", (ns(t) - s(0)) / S);
    }
    let per_sampler = by_labels(&reader, "rate(cpu_cycles[1m:5s])", outage, Path_::Batched);
    assert!(
        per_sampler
            .keys()
            .all(|l| l.get("sampler").is_none_or(|x| x != "x")),
        "a series of sampler x in its outage: {per_sampler:?}"
    );
}

/// Host a writes a row every second and none from 400 s to 900 s; host b a
/// row every 300 s; both count 1000 a second. Each series' holes are
/// judged by its own recording's interval, not the longest of the
/// reader's: in a's outage `rate(sum(c)[1m:5s])` is b's 1000 and
/// `increase` 60,000, a has no series of its own there, and a reads the
/// same beside b as alone. With and without producer epochs.
#[test]
fn each_hosts_holes_are_judged_by_its_own_interval() {
    let dir = tempfile::tempdir().unwrap();
    let s = |n: u64| at(10, 0, 0) + n * S;
    for epochs in [true, false] {
        let e: &[(&'static str, u64)] = if epochs { &[("e", BASE)] } else { &[] };
        let a = || {
            let mut fine = rows(s(1), s(400), S);
            fine.extend(rows(s(900), s(1500), S));
            spec(&[("host", "a")], e, fine, cycles)
        };
        let b = spec(&[("host", "b")], e, rows(s(0), s(1500), 300 * S), cycles);
        let name = if epochs { "epochs" } else { "none" };
        let both = archive(dir.path(), &format!("both-{name}"), &[a(), b]);
        let alone = archive(dir.path(), &format!("alone-{name}"), &[a()]);
        let outage = (s(465), s(895), 5.0);
        for (query, want) in [
            ("rate(sum(cpu_cycles)[1m:5s])", 1000.0),
            ("increase(sum(cpu_cycles)[1m:5s])", 60_000.0),
        ] {
            let got = one_series(&both, query, outage);
            assert_eq!(got.points.len(), 87, "epochs {epochs}: {query}");
            for &(t, v) in &got.points {
                assert!(
                    (v - want).abs() < 1e-6,
                    "epochs {epochs}: {query} at {}s: {v}",
                    (ns(t) - s(0)) / S
                );
            }
        }
        let per_host = by_labels(&both, "rate(cpu_cycles[1m:5s])", outage, Path_::Batched);
        assert!(
            per_host
                .keys()
                .all(|l| l.get("host").is_none_or(|h| h != "a")),
            "epochs {epochs}: a series of host a in its outage: {per_host:?}"
        );
        let whole = (s(0), s(1500), 5.0);
        for query in [
            "rate(cpu_cycles{host=\"a\"}[1m:5s])",
            "deriv(cpu_cycles{host=\"a\"}[30s:5s])",
        ] {
            assert_eq!(
                by_labels(&both, query, whole, Path_::Batched),
                by_labels(&alone, query, whole, Path_::Batched),
                "epochs {epochs}: {query}"
            );
        }
    }
}

/// Host x's counter in two archives composed under one label set with
/// `ParquetBuilder::source_labeled`: rows every second to 400 s with none
/// from 200 s to 250 s, then rows every 30 s from 500 s. Host z has rows
/// every second throughout; both count 1000 a second. The gap in x's first
/// archive is a hole by its own 1 s interval, not by the second archive's
/// 30 s, whether or not the read reaches the second's rows: `rate`,
/// `increase` and `deriv` of `sum(cpu_cycles)[30s:5s]` and `rate` of x's
/// own series give the same points in a query from 180 s to 300 s as in
/// longer ones, with the archives given in either order. At 230 s, in x's
/// gap, the sum's rate is z's 1000 and its increase 30,000.
#[test]
fn composed_archives_of_one_label_set_are_each_judged_by_their_own_interval() {
    let dir = tempfile::tempdir().unwrap();
    let s = |n: u64| at(10, 0, 0) + n * S;
    let mut first = rows(s(0), s(200), S);
    first.extend(rows(s(250), s(400), S));
    let open_one = |name: &str, spec: Spec| {
        let path = dir.path().join(format!("{name}.dendro"));
        write_sealed(&path, &[spec], 100);
        open(&path)
    };
    let x1 = open_one("x1", spec(&[("host", "x")], &[("e1", s(0))], first, cycles));
    let x2 = open_one(
        "x2",
        spec(
            &[("host", "x")],
            &[("e2", s(500))],
            rows(s(500), s(1800), 30 * S),
            cycles,
        ),
    );
    let z = open_one(
        "z",
        spec(
            &[("host", "z")],
            &[("e3", s(0))],
            rows(s(0), s(1800), S),
            cycles,
        ),
    );
    let query = |reader: &metriken_query::ParquetReader, q: &str, end: u64| {
        let result = reader
            .query_range(q, s(180) as f64 / 1e9, s(end) as f64 / 1e9, 10.0)
            .unwrap_or_else(|e| panic!("{q} to {end}s: {e}"));
        let mut points: BTreeMap<(Labels, u64), f64> = BTreeMap::new();
        for series in from_matrix(result) {
            for (t, v) in series.points {
                let n = (ns(t) - s(0)) / S;
                if n <= 300 {
                    points.insert((series.labels.clone(), n), v);
                }
            }
        }
        points
    };
    for reversed in [false, true] {
        let mut xs = [&x1, &x2];
        if reversed {
            xs.reverse();
        }
        let mut builder = metriken_query::ParquetBuilder::new();
        for (reader, arm) in [(xs[0], "x"), (xs[1], "x"), (&z, "z")] {
            for source in reader.composition_sources().unwrap() {
                builder = builder
                    .source_labeled(source, metriken_query::Labels::from(&[("arm", arm)][..]));
            }
        }
        let reader = builder.build().unwrap();
        for q in [
            "rate(sum(cpu_cycles)[30s:5s])",
            "increase(sum(cpu_cycles)[30s:5s])",
            "deriv(sum(cpu_cycles)[30s:5s])",
            "rate(cpu_cycles{arm=\"x\"}[30s:5s])",
        ] {
            let short = query(&reader, q, 300);
            assert!(!short.is_empty(), "reversed {reversed}: {q}");
            for end in [450, 1000, 1800] {
                let long = query(&reader, q, end);
                assert_eq!(
                    short, long,
                    "reversed {reversed}: {q} to 300s and to {end}s"
                );
            }
        }
        for (q, want) in [
            ("rate(sum(cpu_cycles)[30s:5s])", 1000.0),
            ("increase(sum(cpu_cycles)[30s:5s])", 30_000.0),
        ] {
            let points = query(&reader, q, 300);
            let got = points[&(Labels::new(), 230)];
            assert!(
                (got - want).abs() < 1e-6,
                "reversed {reversed}: {q} at 230s: {got}"
            );
        }
    }
}
