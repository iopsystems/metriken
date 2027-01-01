//! Two unlabelled files give two series with the same labels. Each must be
//! evaluated from its own samples: a series that has ended must not take the
//! other series' next sample, in either order of the files.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use arrow::array::{ArrayRef, Int64Array, UInt64Array};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;
use metriken_query::{
    Labels, MetricsSource, ParquetBuilder, ParquetReader, QueryResult, SegmentedParquetReader,
    UnionMetricsSource,
};
use metriken_storage::buffer_pool::BufferPool;
use metriken_storage::labeled::LabeledSource;
use metriken_storage::parquet::{CompositionSource, MultiParquetSource};
use metriken_storage::recordings::RecordingsSource;
use metriken_storage::union::UnionChild;
use metriken_storage::DataSource;
use parquet::arrow::ArrowWriter;
use parquet::file::metadata::KeyValue;
use parquet::file::properties::WriterProperties;

const S: u64 = 1_000_000_000;

fn field(name: &str, kind: &str, data_type: DataType) -> Field {
    Field::new(name, data_type, true).with_metadata(HashMap::from([
        ("metric".to_string(), name.to_string()),
        ("metric_type".to_string(), kind.to_string()),
    ]))
}

/// One row a second from `from` to `to` seconds: a counter `c` at
/// `base + slope * t` and a gauge `g` at `7 * t`.
fn table(from: u64, to: u64, base: u64, slope: u64) -> Vec<u8> {
    let schema = Arc::new(Schema::new(vec![
        Field::new("timestamp", DataType::UInt64, false),
        field("c", "counter", DataType::UInt64),
        field("g", "gauge", DataType::Int64),
    ]));
    let columns: Vec<ArrayRef> = vec![
        Arc::new(UInt64Array::from(
            (from..=to).map(|t| t * S).collect::<Vec<_>>(),
        )),
        Arc::new(UInt64Array::from(
            (from..=to).map(|t| base + t * slope).collect::<Vec<_>>(),
        )),
        Arc::new(Int64Array::from(
            (from..=to).map(|t| 7 * t as i64).collect::<Vec<_>>(),
        )),
    ];
    let props = WriterProperties::builder()
        .set_key_value_metadata(Some(vec![KeyValue {
            key: "sampling_interval_ms".into(),
            value: Some("1000".into()),
        }]))
        .build();
    let mut buf = Vec::new();
    let mut writer = ArrowWriter::try_new(&mut buf, schema.clone(), Some(props)).unwrap();
    writer
        .write(&RecordBatch::try_new(schema, columns).unwrap())
        .unwrap();
    writer.close().unwrap();
    buf
}

/// File A counts from 1e6 and ends at 1300 s; file B counts from 1e12 and
/// runs to 1600 s. Without labels (`labelled` false) both give the series
/// `c`; with them, `host="a"` and `host="b"`.
fn reader(swap: bool, labelled: bool) -> ParquetReader {
    let a = (table(1000, 1300, 1_000_000, 100), "a");
    let b = (table(1000, 1600, 1_000_000_000_000, 300), "b");
    let (x, y) = if swap { (b, a) } else { (a, b) };
    let mut builder = ParquetBuilder::new();
    for (bytes, host) in [x, y] {
        builder = if labelled {
            builder.bytes_labeled(bytes, Labels::from(&[("host", host)][..]))
        } else {
            builder.bytes(bytes)
        };
    }
    builder.build().unwrap()
}

const FROM: f64 = 1290.0;
const TO: f64 = 1400.0;

/// For each timestamp of a range query, the values of every series at it,
/// sorted.
fn range(reader: &ParquetReader, query: &str) -> BTreeMap<u64, Vec<f64>> {
    let mut points: BTreeMap<u64, Vec<f64>> = BTreeMap::new();
    match reader.query_range(query, FROM, TO, 1.0).unwrap() {
        QueryResult::Matrix { result, .. } => {
            for series in result {
                for (t, v) in series.values {
                    points.entry(t as u64).or_default().push(v);
                }
            }
        }
        other => panic!("{query}: {other:?}"),
    }
    for values in points.values_mut() {
        values.sort_by(f64::total_cmp);
    }
    points
}

/// The values of every series of an instant query at `t`, sorted.
fn instant(reader: &ParquetReader, query: &str, t: u64) -> Vec<f64> {
    let mut values: Vec<f64> = match reader.query(query, Some(t as f64)).unwrap() {
        QueryResult::Vector { result, .. } => result.into_iter().map(|s| s.value.1).collect(),
        other => panic!("{query}: {other:?}"),
    };
    values.sort_by(f64::total_cmp);
    values
}

#[test]
fn an_ended_series_does_not_take_the_next_sample_of_one_with_its_labels() {
    for swap in [false, true] {
        let duplicate = reader(swap, false);
        let distinct = reader(swap, true);
        for query in ["rate(c[1m])", "irate(c[1m])", "increase(c[1m])"] {
            let expected = range(&distinct, query);
            let ranged = range(&duplicate, query);
            assert_eq!(ranged, expected, "{query} range, swap={swap}");
            for t in FROM as u64..=TO as u64 {
                let want = expected.get(&t).cloned().unwrap_or_default();
                assert_eq!(
                    instant(&duplicate, query, t),
                    want,
                    "{query} at {t}, swap={swap}"
                );
                assert_eq!(
                    instant(&distinct, query, t),
                    want,
                    "{query} at {t} with labels, swap={swap}"
                );
            }
        }
    }
}

/// `*_over_time` of a rate and `deriv` of a subquery of a gauge read each
/// series on its own as well.
#[test]
fn subqueries_of_two_series_with_one_label_set_keep_them_apart() {
    for swap in [false, true] {
        let duplicate = reader(swap, false);
        let distinct = reader(swap, true);
        for query in [
            "max_over_time(rate(c[1m])[5m:15s])",
            "avg_over_time(rate(c[1m])[2m:5s])",
            "deriv(g[1m:5s])",
        ] {
            let expected = range(&distinct, query);
            assert_eq!(
                range(&duplicate, query),
                expected,
                "{query} range, swap={swap}"
            );
            for t in (FROM as u64..=TO as u64).step_by(3) {
                let want = expected.get(&t).cloned().unwrap_or_default();
                assert_eq!(
                    instant(&duplicate, query, t),
                    want,
                    "{query} at {t}, swap={swap}"
                );
            }
        }
    }
}

/// `rate`, `irate`, `increase` and `deriv` of a subquery of a counter refuse
/// two unlabelled files of one label set whose rows overlap in time.
#[test]
fn a_rate_of_a_subquery_refuses_overlapping_files_of_one_label_set() {
    for swap in [false, true] {
        let duplicate = reader(swap, false);
        for query in [
            "rate(c[1m:5s])",
            "irate(c[1m:5s])",
            "increase(c[1m:5s])",
            "deriv(c[1m:5s])",
        ] {
            assert!(
                duplicate.query_range(query, FROM, TO, 5.0).is_err(),
                "{query} range, swap={swap}"
            );
            assert!(
                duplicate.query(query, Some(1330.0)).is_err(),
                "{query} instant, swap={swap}"
            );
        }
    }
}

/// A file of counter `c`: rows every `step` seconds from `from` to `to`,
/// rising unevenly from `base`, and the labels it is given (`None`: none,
/// or `host="<its index>"` where the files are labelled apart).
#[derive(Clone, Copy)]
struct File {
    from: u64,
    to: u64,
    step: u64,
    base: u64,
    labels: Option<&'static str>,
}

const fn file(from: u64, to: u64, step: u64, base: u64) -> File {
    File {
        from,
        to,
        step,
        base,
        labels: None,
    }
}

/// `c` at `t`: rising by 100 a second, plus steps that make neither the
/// slope nor the rows' spacing in value even.
fn uneven(base: u64, t: u64) -> u64 {
    base + 100 * t + 5 * (t % 7) + 20 * ((t / 10) % 3)
}

fn counter_table(f: File) -> Vec<u8> {
    let ts: Vec<u64> = (f.from..=f.to).step_by(f.step as usize).collect();
    let schema = Arc::new(Schema::new(vec![
        Field::new("timestamp", DataType::UInt64, false),
        field("c", "counter", DataType::UInt64),
    ]));
    let columns: Vec<ArrayRef> = vec![
        Arc::new(UInt64Array::from(
            ts.iter().map(|t| t * S).collect::<Vec<_>>(),
        )),
        Arc::new(UInt64Array::from(
            ts.iter().map(|&t| uneven(f.base, t)).collect::<Vec<_>>(),
        )),
    ];
    let props = WriterProperties::builder()
        .set_key_value_metadata(Some(vec![KeyValue {
            key: "sampling_interval_ms".into(),
            value: Some((f.step * 1000).to_string()),
        }]))
        .build();
    let mut buf = Vec::new();
    let mut writer = ArrowWriter::try_new(&mut buf, schema.clone(), Some(props)).unwrap();
    writer
        .write(&RecordBatch::try_new(schema, columns).unwrap())
        .unwrap();
    writer.close().unwrap();
    buf
}

/// How the files are composed into one source.
#[derive(Clone, Copy, Debug)]
enum Shape {
    /// A `MultiParquetSource` of them, as `ParquetBuilder` makes: read per
    /// series.
    Multi,
    /// A `RecordingsSource` of them: read by the batched scan.
    Recordings,
    /// The first file alone and the others in a `MultiParquetSource`, both
    /// in a `RecordingsSource`, under labels of its own.
    Nested,
    /// The first half of the files in one `MultiParquetSource` and the
    /// others in another, both in a `RecordingsSource`: two files inside
    /// one inner child.
    Halves,
}

/// The files composed as `shape`, each unlabelled file given `host="<its
/// index>"` when `apart`.
fn composed(shape: Shape, files: &[File], apart: bool) -> UnionMetricsSource {
    let labels = |i: usize| -> Labels {
        match (files[i].labels, apart) {
            (Some(host), _) => Labels::from(&[("host", host)][..]),
            (None, true) => Labels::from(&[("host", i.to_string().as_str())][..]),
            (None, false) => Labels::default(),
        }
    };
    let leaf = |i: usize| -> Arc<dyn DataSource> {
        let reader = SegmentedParquetReader::open_bytes_with_pool(
            vec![counter_table(files[i])],
            BufferPool::new(16 << 20),
        )
        .unwrap();
        CompositionSource::from(&reader).into_source()
    };
    let multi = |ix: std::ops::Range<usize>| -> Arc<dyn DataSource> {
        Arc::new(MultiParquetSource {
            files: ix.map(|i| (leaf(i), labels(i))).collect(),
        })
    };
    let source: Arc<dyn DataSource> = match shape {
        Shape::Multi => multi(0..files.len()),
        Shape::Recordings => Arc::new(RecordingsSource::new(
            (0..files.len())
                .map(|i| Arc::new(LabeledSource::new(leaf(i), labels(i))) as Arc<dyn DataSource>)
                .collect(),
        )),
        Shape::Nested => Arc::new(LabeledSource::new(
            Arc::new(RecordingsSource::new(vec![
                multi(0..1),
                multi(1..files.len()),
            ])),
            Labels::from(&[("job", "x")][..]),
        )),
        Shape::Halves => Arc::new(RecordingsSource::new(vec![
            multi(0..files.len() / 2),
            multi(files.len() / 2..files.len()),
        ])),
    };
    UnionMetricsSource::new(vec![UnionChild::from_source(source)])
}

/// Every series' value at each time of `result`, the time in tenths of a
/// second, the values sorted.
fn values(result: QueryResult) -> BTreeMap<u64, Vec<f64>> {
    let mut points: BTreeMap<u64, Vec<f64>> = BTreeMap::new();
    let mut at = |t: f64, v: f64| points.entry((t * 10.0).round() as u64).or_default().push(v);
    match result {
        QueryResult::Matrix { result, .. } => {
            for series in result {
                for (t, v) in series.values {
                    at(t, v);
                }
            }
        }
        QueryResult::Vector { result, .. } => {
            for sample in result {
                at(sample.value.0, sample.value.1);
            }
        }
        other => panic!("{other:?}"),
    }
    for v in points.values_mut() {
        v.sort_by(f64::total_cmp);
    }
    points
}

/// A counts from 1e6 to 1300 s, B from 1e12; B is listed second, or first
/// when the order is swapped.
const M: u64 = 1_000_000;
const T: u64 = 1_000_000_000_000;

/// The cases: B beside A, after A, after an instant at 1330 s, after the
/// ranges' ends; rows a second or ten seconds apart; and a file of a label
/// set of its own beside two of one.
fn cases() -> Vec<(&'static str, Vec<File>)> {
    vec![
        (
            "overlapping, 1 s rows",
            vec![file(1000, 1300, 1, M), file(1000, 1600, 1, T)],
        ),
        (
            "overlapping, 10 s rows",
            vec![file(1000, 1300, 10, M), file(1000, 1600, 10, T)],
        ),
        (
            "both run on, 10 s rows",
            vec![file(1000, 1600, 10, M), file(1000, 1600, 10, T)],
        ),
        (
            "B starts after A ends",
            vec![file(1000, 1300, 1, M), file(1310, 1600, 1, T)],
        ),
        (
            "B starts at 1331 s",
            vec![file(1000, 1300, 1, M), file(1331, 1600, 1, T)],
        ),
        (
            "B starts after the ranges",
            vec![file(1000, 1300, 1, M), file(1420, 1600, 1, T)],
        ),
        (
            "a distinct label set beside",
            vec![
                file(1000, 1300, 10, M),
                File {
                    labels: Some("c"),
                    ..file(1000, 1600, 10, 2 * T)
                },
                file(1310, 1600, 10, T),
            ],
        ),
    ]
}

/// Each case of [`cases`] with two files, twice: `A, B, A', B'`, where
/// `A'` and `B'` count from twice `A`'s and `B`'s bases. Composed as
/// [`Shape::Halves`], `A` and `B` share one inner child and `A'` and `B'`
/// the other, so each file's source id needs both its inner child's id and
/// its own index in it.
fn paired_cases() -> Vec<(&'static str, Vec<File>)> {
    cases()
        .into_iter()
        .filter(|(_, files)| files.len() == 2)
        .map(|(case, files)| {
            let again = files.iter().map(|f| File {
                base: 2 * f.base,
                ..*f
            });
            (case, files.iter().copied().chain(again).collect())
        })
        .collect()
}

/// Instants, 1.5 s apart from 1284.5 s (so at 1299.5 s), and at 1291 and
/// 1330 s.
fn instants() -> Vec<f64> {
    let mut at: Vec<f64> = (0..60).map(|i| 1284.5 + 1.5 * i as f64).collect();
    at.extend([1291.0, 1330.0]);
    at
}

/// Ranges that end on a row, between rows, and before and after A's end.
const RANGES: [(f64, f64, f64); 3] = [
    (1290.0, 1400.0, 1.0),
    (1285.0, 1299.0, 1.0),
    (1250.5, 1335.5, 2.5),
];

/// `rate`, `irate` and `increase` over two files of one label set are the
/// points the same files give labelled apart, in both orders.
fn two_series_of_one_label_set_keep_their_own_next_rows(shape: Shape) {
    let compared = compare(shape, cases());
    // Not vacuous: times with points, of 7 cases, 2 orders, 3 functions
    // and 62 instants and 3 ranges each.
    assert!(compared > 7_000, "{compared}");
}

/// How many times with points `shape` over `cases` gave, each equal to the
/// points of the files labelled apart.
fn compare(shape: Shape, cases: Vec<(&'static str, Vec<File>)>) -> usize {
    let mut compared = 0;
    for (case, files) in cases {
        for swap in [false, true] {
            let mut files = files.clone();
            if swap {
                files.reverse();
            }
            let (duplicate, distinct) = (
                composed(shape, &files, false),
                composed(shape, &files, true),
            );
            for query in ["rate(c[1m])", "irate(c[1m])", "increase(c[1m])"] {
                let what = |at: &str| format!("{shape:?}, {case}, swap={swap}: {query} {at}");
                for t in instants() {
                    let want = values(distinct.query(query, Some(t)).unwrap());
                    let got = values(duplicate.query(query, Some(t)).unwrap());
                    assert_eq!(got, want, "{}", what(&format!("at {t}")));
                    compared += want.len();
                }
                for (from, to, step) in RANGES {
                    let want = values(distinct.query_range(query, from, to, step).unwrap());
                    let got = values(duplicate.query_range(query, from, to, step).unwrap());
                    assert_eq!(got, want, "{}", what(&format!("from {from} to {to}")));
                    compared += want.len();
                }
            }
        }
    }
    compared
}

#[test]
fn multi_parquet_source_keeps_the_next_rows_of_one_label_set_apart() {
    two_series_of_one_label_set_keep_their_own_next_rows(Shape::Multi);
}

#[test]
fn recordings_source_scan_keeps_the_next_rows_of_one_label_set_apart() {
    two_series_of_one_label_set_keep_their_own_next_rows(Shape::Recordings);
}

#[test]
fn nested_composition_keeps_the_next_rows_of_one_label_set_apart() {
    two_series_of_one_label_set_keep_their_own_next_rows(Shape::Nested);
}

#[test]
fn two_files_inside_one_inner_child_keep_their_next_rows_apart() {
    let compared = compare(Shape::Halves, paired_cases());
    // Not vacuous: times with points, of 6 cases, 2 orders, 3 functions
    // and 62 instants and 3 ranges each.
    assert!(compared > 6_000, "{compared}");
}
