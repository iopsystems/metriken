//! A recording's added labels can give two of its series one label set:
//! with `host="H"` added, `c{host="a"}` keeps its own value under
//! `exported_host` and `c{exported_host="a"}` keeps its own, so both are
//! `c{host="H", exported_host="a"}`. The two are read apart all the same:
//! each series' rate reads its own rows, up to its own first row after the
//! range, so each gives what it gives read without the added label.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use arrow::array::{ArrayRef, Int64Array, UInt64Array};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;
use metriken_query::{
    Labels, MetricsSource, ParquetBuilder, QueryOptions, QueryResult, SegmentedParquetReader,
    UnionMetricsSource,
};
use metriken_storage::buffer_pool::BufferPool;
use metriken_storage::labeled::{LabeledSource, Precedence};
use metriken_storage::parquet::CompositionSource;
use metriken_storage::reader::ArchiveReader;
use metriken_storage::recordings::RecordingsSource;
use metriken_storage::union::UnionChild;
use metriken_storage::{DataSource, InMemorySource};
use parquet::arrow::ArrowWriter;
use parquet::file::metadata::KeyValue;
use parquet::file::properties::WriterProperties;

const S: u64 = 1_000_000_000;

type L<'a> = &'a [(&'a str, &'a str)];

const A: L = &[("host", "a")];
const B: L = &[("exported_host", "a")];
const ID: L = &[("id", "0")];
const NONE: L = &[];
const H: L = &[("host", "H")];

/// An uneven counter at `t` seconds, so a rate depends on which rows it
/// reads.
fn uneven(t: u64) -> u64 {
    100 * t + 5 * (t % 7) + 20 * ((t / 10) % 3) + (t * t) % 41
}

/// Rows every 10 s from 1000 s to 1600 s of metric `name` of `kind`
/// (`counter` or `gauge`), one column per entry of `cols`: its labels and
/// the seconds `[from, to)` it holds rows in. Column `i`'s counter is
/// `(i + 1) * uneven(t)`, its gauge `10 * (i + 1)`.
fn table(name: &str, kind: &str, cols: &[(L, u64, u64)]) -> Vec<u8> {
    let ts: Vec<u64> = (1000..=1600).step_by(10).collect();
    let gauge = kind == "gauge";
    let mut fields = vec![Field::new("timestamp", DataType::UInt64, false)];
    let mut arrays: Vec<ArrayRef> = vec![Arc::new(UInt64Array::from(
        ts.iter().map(|t| t * S).collect::<Vec<_>>(),
    ))];
    for (i, (labels, from, to)) in cols.iter().enumerate() {
        let mut md = HashMap::from([
            ("metric".to_string(), name.to_string()),
            ("metric_type".to_string(), kind.to_string()),
        ]);
        for (k, v) in labels.iter() {
            md.insert(k.to_string(), v.to_string());
        }
        let ty = if gauge {
            DataType::Int64
        } else {
            DataType::UInt64
        };
        fields.push(Field::new(format!("{name}{i}"), ty, true).with_metadata(md));
        let held = |t: u64| (*from..*to).contains(&t);
        let k = i as u64 + 1;
        arrays.push(if gauge {
            Arc::new(Int64Array::from(
                ts.iter()
                    .map(|&t| held(t).then_some(10 * k as i64))
                    .collect::<Vec<_>>(),
            ))
        } else {
            Arc::new(UInt64Array::from(
                ts.iter()
                    .map(|&t| held(t).then_some(uneven(t) * k))
                    .collect::<Vec<_>>(),
            ))
        });
    }
    let schema = Arc::new(Schema::new(fields));
    let props = WriterProperties::builder()
        .set_key_value_metadata(Some(vec![KeyValue {
            key: "sampling_interval_ms".into(),
            value: Some("10000".into()),
        }]))
        .build();
    let mut buf = Vec::new();
    let mut writer = ArrowWriter::try_new(&mut buf, schema.clone(), Some(props)).unwrap();
    writer
        .write(&RecordBatch::try_new(schema, arrays).unwrap())
        .unwrap();
    writer.close().unwrap();
    buf
}

/// Three columns held throughout: `first`, `second` and `c{id="0"}`.
fn three(first: L<'static>, second: L<'static>) -> Vec<(L<'static>, u64, u64)> {
    vec![(first, 0, 9999), (second, 0, 9999), (ID, 0, 9999)]
}

fn leaf(bytes: Vec<u8>) -> Arc<dyn DataSource> {
    let reader =
        SegmentedParquetReader::open_bytes_with_pool(vec![bytes], BufferPool::new(16 << 20))
            .unwrap();
    CompositionSource::from(&reader).into_source()
}

fn engine(source: Arc<dyn DataSource>) -> UnionMetricsSource {
    UnionMetricsSource::new(vec![UnionChild::from_source(source)])
}

fn archive(labels: L, tables: Vec<(&str, Vec<u8>)>) -> ArchiveReader {
    let labels: BTreeMap<String, String> = labels
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    ArchiveReader::from_in_memory(
        vec![InMemorySource {
            name: "r0".into(),
            metadata: labels.clone(),
            labels,
            complete: true,
            tables: tables
                .into_iter()
                .map(|(n, b)| (n.to_string(), vec![b]))
                .collect(),
        }],
        None,
        BufferPool::new(64 << 20),
    )
    .unwrap()
}

/// Each series' labels (without `__name__`) and values of a result, sorted
/// by values then labels.
type Series = (BTreeMap<String, String>, Vec<(u64, f64)>);

fn series(result: QueryResult) -> Vec<Series> {
    let mut out: Vec<Series> = match result {
        QueryResult::Vector { result, .. } => result
            .into_iter()
            .map(|s| {
                (
                    s.metric.into_iter().collect(),
                    vec![((s.value.0 * 1e3) as u64, s.value.1)],
                )
            })
            .collect(),
        QueryResult::Matrix { result, .. } => result
            .into_iter()
            .map(|s| {
                (
                    s.metric.into_iter().collect(),
                    s.values
                        .into_iter()
                        .map(|(t, v)| ((t * 1e3) as u64, v))
                        .collect(),
                )
            })
            .collect(),
        other => panic!("not a vector or matrix: {other:?}"),
    };
    for (labels, _) in &mut out {
        labels.remove("__name__");
    }
    out.sort_by(|a, b| {
        a.1.iter()
            .map(|x| x.1)
            .partial_cmp(b.1.iter().map(|x| x.1))
            .unwrap()
            .then(a.0.cmp(&b.0))
    });
    out
}

/// Only the values of [`series`], for comparing series whose labels differ.
fn values(result: QueryResult) -> Vec<Vec<(u64, f64)>> {
    series(result).into_iter().map(|(_, v)| v).collect()
}

fn close(a: &[Vec<(u64, f64)>], b: &[Vec<(u64, f64)>]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(x, y)| {
            x.len() == y.len()
                && x.iter()
                    .zip(y)
                    .all(|(p, q)| p.0 == q.0 && (p.1 - q.1).abs() <= 1e-9 * q.1.abs().max(1.0))
        })
}

fn map(pairs: L) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

const COUNTER_QUERIES: [&str; 6] = [
    "irate(c[1m])",
    "rate(c[1m])",
    "increase(c[1m])",
    "sum(rate(c[1m]))",
    "sum(irate(c[1m]))",
    r#"rate(c{exported_host="a"}[1m])"#,
];

/// Instant at 1304.5 s, a range from 1300 s to 1320 s, and one from 1000 s
/// to 1604.5 s, each on the batched and the per-series rate path.
fn each_read(
    source: &dyn MetricsSource,
    query: &str,
) -> Vec<(String, Result<QueryResult, String>)> {
    let mut out = vec![(
        "instant".to_string(),
        source.query(query, Some(1304.5)).map_err(|e| e.to_string()),
    )];
    for per_series in [false, true] {
        let opts = QueryOptions::default().with_per_series_rates(per_series);
        for (start, end) in [(1300.0, 1320.0), (1000.0, 1604.5)] {
            out.push((
                format!("{start}-{end} per_series={per_series}"),
                source
                    .query_range_opts(query, start, end, 10.0, &opts)
                    .map_err(|e| e.to_string()),
            ));
        }
    }
    out
}

/// Every counter query gives, through `labelled`, the values it gives
/// through `apart` (the same rows without the added labels).
fn same_values(labelled: &dyn MetricsSource, apart: &dyn MetricsSource, what: &str) {
    same_values_of(labelled, apart, what, &COUNTER_QUERIES);
}

fn same_values_of(
    labelled: &dyn MetricsSource,
    apart: &dyn MetricsSource,
    what: &str,
    queries: &[&str],
) {
    for &query in queries {
        // `c{exported_host="a"}` finds one series apart and both labelled.
        let apart_query = if query.contains("exported_host") {
            r#"rate(c{id!="0"}[1m])"#
        } else {
            query
        };
        for ((how, got), (_, want)) in each_read(labelled, query)
            .into_iter()
            .zip(each_read(apart, apart_query))
        {
            let got = values(got.unwrap_or_else(|e| panic!("{what} {query} {how}: {e}")));
            let want = values(want.unwrap());
            assert!(
                close(&got, &want),
                "{what} {query} {how}:\n got {got:?}\nwant {want:?}"
            );
        }
    }
}

/// The task's example: with 10 s rows and the second counter at twice the
/// first, `irate(c[1m])` at 1304.5 s is 100.5 and 201.0, both under
/// `{host="H", exported_host="a"}`. Before, the two got no row after the
/// range's end and gave 102.3 and 204.6.
#[test]
fn two_series_of_one_label_set_read_their_own_rows() {
    let bytes = table("c", "counter", &three(A, B));
    let labelled: Arc<dyn DataSource> =
        Arc::new(LabeledSource::new(leaf(bytes.clone()), Labels::from(H)));
    let nested: Arc<dyn DataSource> = Arc::new(RecordingsSource::new(vec![labelled.clone()]));
    let apart = engine(leaf(bytes));
    for (what, source) in [("labelled", labelled), ("nested", nested)] {
        let engine = engine(source);
        let irate = series(engine.query("irate(c[1m])", Some(1304.5)).unwrap());
        let collided = map(&[("exported_host", "a"), ("host", "H")]);
        let got: Vec<_> = irate
            .iter()
            .map(|(l, v)| (l.clone(), (v[0].1 * 1e3).round() / 1e3))
            .collect();
        assert_eq!(
            got,
            vec![
                (collided.clone(), 100.5),
                (collided, 201.0),
                (map(&[("host", "H"), ("id", "0")]), 301.5),
            ],
            "{what}"
        );
        same_values(&engine, &apart, what);
    }
}

/// A file given `host="H"` by `ParquetBuilder::bytes_labeled` reads the
/// two apart the same way.
#[test]
fn two_series_that_a_file_label_makes_one_label_set_read_their_own_rows() {
    let bytes = table("c", "counter", &three(A, B));
    let labelled = ParquetBuilder::new()
        .bytes_labeled(bytes.clone(), Labels::from(H))
        .build()
        .unwrap();
    let irate = values(labelled.query("irate(c[1m])", Some(1304.5)).unwrap());
    let got: Vec<f64> = irate.iter().map(|v| (v[0].1 * 1e3).round() / 1e3).collect();
    assert_eq!(got, vec![100.5, 201.0, 301.5]);
    same_values(&labelled, &engine(leaf(bytes)), "bytes_labeled");
}

/// Under `Precedence::Series`, `c{}` is given `host="H"` and `c{host="H"}`
/// keeps its own: the two are read apart too.
#[test]
fn series_precedence_reads_the_two_apart() {
    let bytes = table("c", "counter", &three(NONE, H));
    let labelled = LabeledSource::new(leaf(bytes.clone()), Labels::from(H))
        .with_precedence(Precedence::Series);
    // No series carries `exported_host` here.
    same_values_of(
        &engine(Arc::new(labelled)),
        &engine(leaf(bytes)),
        "series",
        &COUNTER_QUERIES[..5],
    );
}

/// An archive refuses a result that holds both series, as before, and an
/// aggregate over them reads each apart: `sum(rate(c[1m]))` is the sum of
/// the three series read without the added label (599.375 at 1304.5 s; it
/// was 600.838). Gauge aggregates are as they were.
#[test]
fn an_archive_aggregates_the_two_read_apart() {
    let counters = table("c", "counter", &three(A, B));
    let gauges = table("g", "gauge", &three(A, B));
    let reader = archive(H, vec![("t/c", counters.clone()), ("t/g", gauges)]);
    let apart = engine(leaf(counters));
    for query in [
        "sum(rate(c[1m]))",
        "sum(irate(c[1m]))",
        "sum(increase(c[1m]))",
    ] {
        for ((how, got), (_, want)) in each_read(&reader, query)
            .into_iter()
            .zip(each_read(&apart, query))
        {
            let got = values(got.unwrap_or_else(|e| panic!("{query} {how}: {e}")));
            let want = values(want.unwrap());
            assert!(
                close(&got, &want),
                "{query} {how}:\n got {got:?}\nwant {want:?}"
            );
        }
    }
    let sum = values(reader.query("sum(rate(c[1m]))", Some(1304.5)).unwrap());
    assert!((sum[0][0].1 - 599.375).abs() < 1e-9, "{sum:?}");
    for query in ["irate(c[1m])", "g"] {
        let err = reader.query(query, Some(1304.5)).unwrap_err().to_string();
        assert!(
            err.contains("the result holds two series"),
            "{query}: {err}"
        );
    }
    for (query, want) in [("sum(g)", 60.0), ("max(g)", 30.0), ("count(g)", 3.0)] {
        let got = values(reader.query(query, Some(1304.5)).unwrap());
        assert_eq!(got[0][0].1, want, "{query}");
    }
}

/// With `series_labels`, `g{}` up to 1300 s and `g{host="H"}` from then on
/// read as one series of the recording's host, as before.
#[test]
fn series_one_after_the_other_stay_one_series() {
    let rows: Vec<(L, u64, u64)> = vec![(NONE, 0, 1300), (H, 1300, 9999)];
    let reader = archive(
        H,
        vec![
            ("t/c", table("c", "counter", &rows)),
            ("t/g", table("g", "gauge", &rows)),
        ],
    );
    let opts = QueryOptions::default().with_series_labels(true);
    let g = series(
        reader
            .query_range_opts("sum(g)", 1000.0, 1600.0, 10.0, &opts)
            .unwrap(),
    );
    assert_eq!(g.len(), 1);
    // At 1300 s the gauge before the change is still held beside the one
    // after it, as it always was.
    assert!(
        g[0].1
            .iter()
            .all(|&(t, v)| t == 1_300_000 || v == if t < 1_300_000 { 10.0 } else { 20.0 }),
        "{g:?}"
    );
    let rate = series(
        reader
            .query_range_opts("sum(rate(c[1m]))", 1000.0, 1600.0, 10.0, &opts)
            .unwrap(),
    );
    assert_eq!(rate.len(), 1, "{rate:?}");
}
