//! Two unlabelled files give two series with the same labels. Each must be
//! evaluated from its own samples: a series that has ended must not take the
//! other series' next sample, in either order of the files.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use arrow::array::{ArrayRef, Int64Array, UInt64Array};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;
use metriken_query::{Labels, ParquetBuilder, ParquetReader, QueryResult};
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
