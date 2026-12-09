//! A V1/V2 snapshot may carry two entries under one name with different
//! metadata: two series of one metric (`cpu_usage{id="0"}` and
//! `cpu_usage{id="1"}`), or rezolus 5.6 to 5.17's external metrics, every
//! one of which it named `""` (the metric name is in the `metric` metadata
//! key). Staged into an archive, directly or by converting a raw recording,
//! every series reads back with its own values (issue #280).
#![cfg(feature = "write")]

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::time::{Duration, SystemTime};

use dendro::seal::SealPolicy;
use metriken_exposition::{Counter, Gauge, Snapshot, SnapshotV2};
use metriken_query::{MetricsSource, QueryResult};
use metriken_storage::{ArchiveReader, ArchiveWriter, BufferPool, DendroCatalog, WriterConfig};

const S: u64 = 1_000_000_000;
const BASE: u64 = 1_700_000_000 * S;
const TICKS: u64 = 6;

fn meta(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn snapshot(t: u64, counters: Vec<Counter>, gauges: Vec<Gauge>) -> Snapshot {
    Snapshot::V2(SnapshotV2 {
        systemtime: SystemTime::UNIX_EPOCH + Duration::from_nanos(BASE + t * S),
        duration: Duration::ZERO,
        metadata: HashMap::new(),
        counters,
        gauges,
        histograms: Vec::new(),
        gauge_histograms: Vec::new(),
    })
}

/// Two series of `cpu_usage`, both named `cpu_usage`, told apart by `id`,
/// and a gauge alongside them.
fn two_series(t: u64) -> Snapshot {
    snapshot(
        t,
        vec![
            Counter::new("cpu_usage".into(), t * 10, meta(&[("id", "0")])),
            Counter::new("cpu_usage".into(), t * 30, meta(&[("id", "1")])),
        ],
        vec![Gauge::new(
            "mem_free".into(),
            100 + t as i64,
            HashMap::new(),
        )],
    )
}

/// A counter and a gauge both named `x`, with the same (empty) metadata.
fn kind_only(t: u64) -> Snapshot {
    snapshot(
        t,
        vec![Counter::new("x".into(), t * 10, HashMap::new())],
        vec![Gauge::new("x".into(), 100 + t as i64, HashMap::new())],
    )
}

/// Rezolus 5.6 to 5.17's external metrics: every entry named `""`, the
/// metric in `metric`, its labels beside it.
fn external(t: u64) -> Snapshot {
    let ext = |metric: &str, extra: &[(&str, &str)]| {
        let mut m = meta(&[("metric", metric), ("source", "external")]);
        m.extend(meta(extra));
        m
    };
    snapshot(
        t,
        vec![
            Counter::new(String::new(), t * 5, ext("requests", &[("path", "/a")])),
            Counter::new(String::new(), t * 7, ext("requests", &[("path", "/b")])),
            Counter::new(String::new(), t * 11, ext("errors", &[])),
        ],
        vec![Gauge::new(
            String::new(),
            40 + t as i64,
            ext("queue_depth", &[]),
        )],
    )
}

/// Write `TICKS` snapshots, two rows a segment, the entries in reverse order
/// on odd ticks (rezolus's external metrics came in an order that changed
/// tick to tick). With `finalize` false the newest rows stay in the WAL and
/// are read from there.
fn write(path: &Path, snapshot: fn(u64) -> Snapshot, finalize: bool) {
    let config = WriterConfig {
        seal: SealPolicy {
            max_rows: 2,
            ..SealPolicy::default()
        },
        ..WriterConfig::default()
    };
    let mut writer = ArchiveWriter::create(path, config).unwrap();
    let labels = [("source".to_string(), "test".to_string())].into();
    let mut source = writer.add_source(labels, BTreeMap::new(), BASE).unwrap();
    for t in 0..TICKS {
        let mut snap = snapshot(t);
        if t % 2 == 1 {
            let Snapshot::V2(v2) = &mut snap else {
                unreachable!()
            };
            v2.counters.reverse();
        }
        let staged = source.stage(&snap, BASE + t * S, 0).unwrap();
        writer.commit(vec![staged]).unwrap();
        if t + 1 < TICKS || finalize {
            source.maybe_seal().unwrap();
        }
    }
    if finalize {
        source.finalize((BASE + (TICKS - 1) * S, 0)).unwrap();
    } else {
        source.sync().unwrap();
        std::mem::forget(source);
    }
    writer.join().unwrap();
}

fn open(path: &Path) -> ArchiveReader {
    let catalog = DendroCatalog::open(path).unwrap();
    let mut recordings =
        ArchiveReader::from_catalog(Box::new(catalog), None, BufferPool::new(64 << 20), None)
            .unwrap();
    assert_eq!(recordings.len(), 1);
    recordings.remove(0).1
}

/// `query` over the recording, as `label=value` lists (`label` the one that
/// tells the series apart) and each series' values.
fn answer(reader: &ArchiveReader, query: &str, label: &str) -> BTreeMap<String, Vec<f64>> {
    let result = reader
        .query_range(
            query,
            BASE as f64 / 1e9,
            (BASE + (TICKS - 1) * S) as f64 / 1e9,
            1.0,
        )
        .unwrap_or_else(|e| panic!("{query}: {e:?}"));
    let QueryResult::Matrix { result, .. } = result else {
        panic!("{query}: not a matrix");
    };
    result
        .into_iter()
        .map(|m| {
            (
                m.metric.get(label).cloned().unwrap_or_default(),
                m.values.iter().map(|(_, v)| *v).collect(),
            )
        })
        .collect()
}

fn ticks(f: impl Fn(u64) -> f64) -> Vec<f64> {
    (0..TICKS).map(f).collect()
}

/// Every value of every series in `got` is its rate in `want`, and each
/// series has values.
fn rates(got: BTreeMap<String, Vec<f64>>, want: &[(&str, f64)]) {
    assert_eq!(
        got.keys().map(String::as_str).collect::<Vec<_>>(),
        want.iter().map(|(k, _)| *k).collect::<Vec<_>>(),
        "{got:?}"
    );
    for (key, rate) in want {
        let values = &got[*key];
        assert!(!values.is_empty(), "{key}: no values");
        assert!(
            values.iter().all(|v| (v - rate).abs() < 1e-9),
            "{key}: {values:?}, want {rate}"
        );
    }
}

fn check_two_series(reader: &ArchiveReader) {
    rates(
        answer(reader, "rate(cpu_usage[2s])", "id"),
        &[("0", 10.0), ("1", 30.0)],
    );
    let free = answer(reader, "mem_free", "id");
    assert_eq!(free[""], ticks(|t| (100 + t) as f64));
}

fn check_external(reader: &ArchiveReader) {
    rates(
        answer(reader, "rate(requests[2s])", "path"),
        &[("/a", 5.0), ("/b", 7.0)],
    );
    rates(answer(reader, "rate(errors[2s])", "path"), &[("", 11.0)]);
    assert_eq!(
        answer(reader, "queue_depth", "path")[""],
        ticks(|t| (40 + t) as f64)
    );
}

#[test]
fn a_counter_and_a_gauge_of_one_name_in_a_v2_snapshot_read_back() {
    for finalize in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kind.dendro");
        write(&path, kind_only, finalize);
        let reader = open(&path);
        rates(answer(&reader, "rate(x[2s])", "id"), &[("", 10.0)]);
        assert_eq!(answer(&reader, "x", "id")[""], ticks(|t| (100 + t) as f64));
    }
}

#[test]
fn two_series_of_one_metric_in_a_v2_snapshot_read_back() {
    for finalize in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("two.dendro");
        write(&path, two_series, finalize);
        check_two_series(&open(&path));
    }
}

#[test]
fn unnamed_external_metrics_in_a_v2_snapshot_read_back() {
    for finalize in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("external.dendro");
        write(&path, external, finalize);
        check_external(&open(&path));
    }
}

/// An entry repeated within one snapshot (same name, kind and metadata) is
/// recorded once, the first in the row kept, and the rest of the snapshot
/// reads back. The repeat carries the same value, as `write` reorders the
/// entries on odd ticks.
#[test]
fn an_entry_repeated_in_a_v2_snapshot_is_recorded_once() {
    fn repeated(t: u64) -> Snapshot {
        let Snapshot::V2(mut v2) = two_series(t) else {
            unreachable!()
        };
        v2.counters.push(Counter::new(
            "cpu_usage".into(),
            t * 10,
            meta(&[("id", "0")]),
        ));
        Snapshot::V2(v2)
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("repeated.dendro");
    write(&path, repeated, true);
    check_two_series(&open(&path));
}

/// The same through `MsgpackToArchive`, which converts a raw recording by
/// staging each snapshot.
#[cfg(feature = "convert")]
#[test]
fn converting_a_raw_recording_with_repeated_names_reads_back() {
    use metriken_storage::convert::MsgpackToArchive;

    for (name, snapshot, check) in [
        (
            "two",
            two_series as fn(u64) -> Snapshot,
            check_two_series as fn(&ArchiveReader),
        ),
        ("external", external, check_external),
    ] {
        let mut msgpack = Vec::new();
        for t in 0..TICKS {
            msgpack.extend(rmp_serde::to_vec(&snapshot(t)).unwrap());
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("{name}.dendro"));
        let written = MsgpackToArchive::new()
            .convert_reader(std::io::Cursor::new(msgpack), &path)
            .unwrap();
        assert_eq!(written, TICKS);
        check(&open(&path));
    }
}

/// An entry whose name is the key a repeated name would take
/// (`cpu_usage#1`) keeps its own column, and so does the repeat.
#[test]
fn a_name_like_a_repeat_key_keeps_its_own_column() {
    fn colliding(t: u64) -> Snapshot {
        let Snapshot::V2(mut v2) = two_series(t) else {
            unreachable!()
        };
        v2.counters.insert(
            0,
            Counter::new("cpu_usage#1".into(), t * 100, HashMap::new()),
        );
        Snapshot::V2(v2)
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("colliding.dendro");
    write(&path, colliding, true);
    let reader = open(&path);
    check_two_series(&reader);
    rates(
        answer(&reader, "rate({__name__=\"cpu_usage#1\"}[2s])", "id"),
        &[("", 100.0)],
    );
}

/// Copy the archive at `src` to `dest`, keeping only `metrics`.
fn trim(src: &Path, dest: &Path, metrics: &[&str]) {
    use std::collections::BTreeSet;

    use dendro::archive::{Archive, ArchiveMut};
    use dendro::rewrite::{copy_sources_into, CopySpec};
    use metriken_storage::writer::Encoder;
    use metriken_storage::{default_compression, segment_props, KeepMetrics};

    let metrics: BTreeSet<String> = metrics.iter().map(|m| m.to_string()).collect();
    let keep = KeepMetrics::new(&metrics);
    let spec = CopySpec {
        keep_columns: Some(&keep),
        writer_props: Some(segment_props(default_compression())),
        ..CopySpec::everything()
    };
    let src = Archive::open(src).unwrap();
    let encoder = Encoder::for_archive(&src).unwrap();
    let mut dst = ArchiveMut::create(dest).unwrap();
    dst.transaction(|tx| copy_sources_into(&src, tx, &spec, &encoder))
        .unwrap();
}

/// Each sealed segment's value columns in the archive at `path`, and
/// whether each has both of its own window sidecars; also any sidecar whose
/// column is not in the segment. A column named `""` has the bare pair,
/// which is the table-level one and always kept, so it is left out.
fn sidecars(path: &Path) -> Vec<(String, bool)> {
    use dendro::archive::Archive;
    use metriken_storage::Catalog;
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

    let id = DendroCatalog::open(path).unwrap().sources().unwrap()[0].id;
    let db = Archive::open(path).unwrap();
    let mut out = Vec::new();
    for stream in db.all_streams(id).unwrap() {
        for (seq, _) in db.read_segment_meta(id, &stream).unwrap() {
            let bytes = db.read_segment_bytes(id, &stream, seq).unwrap().unwrap();
            let builder =
                ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(bytes)).unwrap();
            let names: Vec<String> = builder
                .schema()
                .fields()
                .iter()
                .map(|f| f.name().clone())
                .collect();
            let structural = |n: &str| n == "timestamp" || n.starts_with(':') || n == "occupant";
            for name in &names {
                if structural(name) {
                    continue;
                }
                if let Some(column) = name
                    .strip_suffix(":window_begin")
                    .or_else(|| name.strip_suffix(":window_width"))
                {
                    let buckets = format!("{column}:buckets");
                    if !names.iter().any(|n| n == column || *n == buckets) {
                        out.push((format!("{name} without its column"), false));
                    }
                    continue;
                }
                let column = name.strip_suffix(":buckets").unwrap_or(name);
                let has = |suffix: &str| names.contains(&format!("{column}{suffix}"));
                out.push((
                    format!("{stream}/{name}"),
                    has(":window_begin") && has(":window_width"),
                ));
            }
        }
    }
    out
}

/// Two series of a histogram `latency`, both named `latency`, told apart
/// by `id`, and the two series of `cpu_usage` beside them.
fn two_histograms(t: u64) -> Snapshot {
    let Snapshot::V2(mut v2) = two_series(t) else {
        unreachable!()
    };
    for id in ["0", "1"] {
        let mut h = histogram::Histogram::new(2, 10).unwrap();
        h.add(t + 1, 1).unwrap();
        v2.histograms.push(metriken_exposition::Histogram::new(
            "latency".into(),
            h,
            meta(&[("id", id)]),
        ));
    }
    Snapshot::V2(v2)
}

/// A copy trimmed to a metric keeps the window sidecars of each of its
/// columns, sealed and from the live tail, including a `<name>#<n>` column
/// of a repeated name, a histogram's, and a column whose metric is named
/// only in its `metric` metadata (issue #461).
#[test]
fn a_trimmed_copy_keeps_each_repeated_columns_windows() {
    type Case = (fn(u64) -> Snapshot, &'static [&'static str]);
    let cases: [Case; 4] = [
        (two_series, &["cpu_usage"]),
        (external, &["requests", "queue_depth"]),
        (two_histograms, &["latency"]),
        (kind_only, &["x"]),
    ];
    for (snapshot, metrics) in cases {
        for finalize in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let src = dir.path().join("src.dendro");
            write(&src, snapshot, finalize);
            let dest = dir.path().join("trimmed.dendro");
            trim(&src, &dest, metrics);

            let columns = sidecars(&dest);
            assert!(
                columns.iter().any(|(name, _)| name.contains('#')),
                "{metrics:?}, finalize {finalize}: no repeated column in the copy: {columns:?}"
            );
            let missing: Vec<_> = columns.iter().filter(|(_, ok)| !ok).collect();
            assert!(
                missing.is_empty(),
                "{metrics:?}, finalize {finalize}: {missing:?}"
            );
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.dendro");
    write(&src, external, true);
    let dest = dir.path().join("trimmed.dendro");
    trim(&src, &dest, &["requests"]);
    rates(
        answer(&open(&dest), "rate(requests[2s])", "path"),
        &[("/a", 5.0), ("/b", 7.0)],
    );
}
