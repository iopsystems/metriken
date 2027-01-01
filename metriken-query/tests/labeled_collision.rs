//! A recording's added labels can give two of its series one label set:
//! with `host="H"` added, `c{host="a"}` keeps its own value under
//! `exported_host` and `c{exported_host="a"}` keeps its own, so both are
//! `c{host="H", exported_host="a"}`. The label set is reported as
//! duplicated, and a selector that matches it is refused rather than read
//! as one series; the recording's other series keep their labels and are
//! read as before.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use arrow::array::{ArrayRef, UInt64Array};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;
use metriken_query::{
    Labels, MetricsSource, ParquetBuilder, QueryResult, SegmentedParquetReader, UnionMetricsSource,
};
use metriken_storage::buffer_pool::BufferPool;
use metriken_storage::labeled::LabeledSource;
use metriken_storage::parquet::CompositionSource;
use metriken_storage::recordings::RecordingsSource;
use metriken_storage::union::UnionChild;
use metriken_storage::DataSource;
use parquet::arrow::ArrowWriter;
use parquet::file::metadata::KeyValue;
use parquet::file::properties::WriterProperties;

const S: u64 = 1_000_000_000;

fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// An uneven counter at `t` seconds, so a rate depends on which rows it
/// reads.
fn uneven(t: u64) -> u64 {
    100 * t + 5 * (t % 7) + 20 * ((t / 10) % 3) + (t * t) % 41
}

/// Rows every 10 s from 1000 s to 1600 s of three counter columns of `c`,
/// `c{host="a"}` at `k = uneven(t)`, `c{exported_host="a"}` at `2k` and
/// `c{id="0"}` at `3k`.
fn table() -> Vec<u8> {
    let ts: Vec<u64> = (1000..=1600).step_by(10).collect();
    let cols: [&[(&str, &str)]; 3] = [&[("host", "a")], &[("exported_host", "a")], &[("id", "0")]];
    let mut fields = vec![Field::new("timestamp", DataType::UInt64, false)];
    let mut arrays: Vec<ArrayRef> = vec![Arc::new(UInt64Array::from(
        ts.iter().map(|t| t * S).collect::<Vec<_>>(),
    ))];
    for (i, labels) in cols.iter().enumerate() {
        let mut md = HashMap::from([
            ("metric".to_string(), "c".to_string()),
            ("metric_type".to_string(), "counter".to_string()),
        ]);
        for (k, v) in labels.iter() {
            md.insert(k.to_string(), v.to_string());
        }
        fields.push(Field::new(format!("c{i}"), DataType::UInt64, true).with_metadata(md));
        arrays.push(Arc::new(UInt64Array::from(
            ts.iter()
                .map(|&t| uneven(t) * (i as u64 + 1))
                .collect::<Vec<_>>(),
        )));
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

fn leaf() -> Arc<dyn DataSource> {
    let reader =
        SegmentedParquetReader::open_bytes_with_pool(vec![table()], BufferPool::new(16 << 20))
            .unwrap();
    CompositionSource::from(&reader).into_source()
}

fn engine(source: Arc<dyn DataSource>) -> UnionMetricsSource {
    UnionMetricsSource::new(vec![UnionChild::from_source(source)])
}

/// Each series' labels (without `__name__`) and value of an instant
/// vector, sorted.
fn vector(result: QueryResult) -> Vec<(BTreeMap<String, String>, f64)> {
    let QueryResult::Vector { result, .. } = result else {
        panic!("not a vector");
    };
    let mut out: Vec<_> = result
        .into_iter()
        .map(|s| {
            let mut labels: BTreeMap<String, String> = s.metric.into_iter().collect();
            labels.remove("__name__");
            (labels, s.value.1)
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

#[test]
fn series_that_added_labels_make_one_label_set_are_reported() {
    let labeled = LabeledSource::new(leaf(), Labels::from(&[("host", "H")][..]));
    let collided = map(&[("exported_host", "a"), ("host", "H")]);
    assert_eq!(labeled.duplicated_series("c"), vec![collided.clone()]);
    // The series keep the labels they had: the two that collide, and the
    // one that does not.
    let mut listed = labeled.counter_labels("c");
    listed.sort();
    assert_eq!(
        listed,
        vec![
            collided.clone(),
            collided,
            map(&[("host", "H"), ("id", "0")])
        ]
    );

    let labeled: Arc<dyn DataSource> = Arc::new(labeled);
    let nested: Arc<dyn DataSource> = Arc::new(RecordingsSource::new(vec![labeled.clone()]));
    for source in [labeled, nested] {
        let engine = engine(source);
        // Read, the two gave `irate` at 1304.5 s of 102.3 and 204.6 under
        // one label set (100.5 and 204.6 in metriken-query 0.54.1), where
        // the two read apart give 100.5 and 201.0.
        for query in [
            "irate(c[1m])",
            "c",
            r#"c{exported_host="a"}"#,
            r#"sum by (host) (rate(c[1m]))"#,
        ] {
            let err = engine
                .query(query, Some(1304.5))
                .expect_err(query)
                .to_string();
            assert!(
                err.contains("is two or more stored series with one label set")
                    && err.contains("exported_host=\"a\"")
                    && err.contains("exported_<key>"),
                "{query}: {err}"
            );
        }
        // A series that does not collide is read as before.
        let irate = vector(
            engine
                .query(r#"irate(c{id="0"}[1m])"#, Some(1304.5))
                .unwrap(),
        );
        assert_eq!(irate.len(), 1);
        assert_eq!(irate[0].0, map(&[("host", "H"), ("id", "0")]));
        assert!((irate[0].1 - 301.5).abs() < 1e-9, "{irate:?}");
    }
}

/// A file given `host="H"` by `ParquetBuilder::bytes_labeled` is relabelled
/// the same way, and the collision is reported the same way.
#[test]
fn series_that_a_file_label_makes_one_label_set_are_reported() {
    let reader = ParquetBuilder::new()
        .bytes_labeled(table(), Labels::from(&[("host", "H")][..]))
        .build()
        .unwrap();
    for query in ["irate(c[1m])", r#"c{exported_host="a"}"#] {
        let err = reader
            .query(query, Some(1304.5))
            .expect_err(query)
            .to_string();
        assert!(
            err.contains("is two or more stored series with one label set"),
            "{query}: {err}"
        );
    }
    let irate = vector(
        reader
            .query(r#"irate(c{id="0"}[1m])"#, Some(1304.5))
            .unwrap(),
    );
    assert_eq!(irate.len(), 1);
    assert_eq!(irate[0].0, map(&[("host", "H"), ("id", "0")]));
}

/// Without the added label the two series are apart, and nothing is
/// reported.
#[test]
fn the_same_series_without_added_labels_are_apart() {
    let source = leaf();
    assert!(source.duplicated_series("c").is_empty());
    let engine = engine(source);
    let irate = vector(engine.query("irate(c[1m])", Some(1304.5)).unwrap());
    let labels: Vec<_> = irate.iter().map(|(l, _)| l.clone()).collect();
    assert_eq!(
        labels,
        vec![
            map(&[("exported_host", "a")]),
            map(&[("host", "a")]),
            map(&[("id", "0")]),
        ]
    );
}
