//! Exact counter rows shared by the public readers.

use std::collections::BTreeMap;

use metriken_storage::{CounterValues, DataSource, Labels};

#[cfg(any(test, feature = "archive"))]
use crate::MetricsSource;
use crate::QueryError;

/// One counter series' exact stored rows.
#[derive(Clone, Debug)]
pub struct CounterRows {
    /// The series labels, including recording labels added by the source.
    pub labels: BTreeMap<String, String>,
    /// Row times in nanoseconds since the epoch, ascending, as stored (not
    /// rounded to a grid).
    pub timestamps_ns: Vec<u64>,
    /// Exact stored values, as integers or floats.
    pub values: CounterValues,
}

#[cfg(feature = "archive")]
pub(crate) fn missing<S: MetricsSource + ?Sized>(
    source: &S,
    name: &str,
) -> Result<Vec<CounterRows>, QueryError> {
    if source.has_gauge(name)
        || source.has_histogram(name)
        || source.gauge_histogram_names().iter().any(|n| n == name)
    {
        return Err(not_counter(name));
    }
    Ok(Vec::new())
}

fn not_counter(name: &str) -> QueryError {
    QueryError::Unsupported(format!(
        "{name} is not a counter: raw counter rows require a counter"
    ))
}

pub(crate) fn read(
    source: &dyn DataSource,
    name: &str,
    filter: &Labels,
    range: Option<(f64, f64)>,
) -> Result<Vec<CounterRows>, QueryError> {
    if !source.counter_names().iter().any(|n| n == name) {
        if source.gauge_names().iter().any(|n| n == name)
            || source.histogram_names().iter().any(|n| n == name)
            || source.gauge_histogram_names().iter().any(|n| n == name)
        {
            return Err(not_counter(name));
        }
        return Ok(Vec::new());
    }
    let (start, end) = match range {
        Some((start, end)) => {
            if !start.is_finite() || !end.is_finite() || start > end {
                return Err(QueryError::EvaluationError(
                    "raw counter row range requires finite bounds with start <= end".to_string(),
                ));
            }
            if end < 0.0 {
                return Ok(Vec::new());
            }
            (crate::time::nanos(start), crate::time::nanos(end))
        }
        None => (0, u64::MAX),
    };
    Ok(source
        .counters(name, filter, start, end)
        .map(|c| {
            c.series
                .into_iter()
                .map(|s| CounterRows {
                    labels: s.labels.inner,
                    timestamps_ns: s.timestamps,
                    values: s.values,
                })
                .collect()
        })
        .unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use arrow::array::{ArrayRef, Float64Array, Int64Array, UInt64Array};
    use arrow::datatypes::{DataType, Field, Schema};
    use arrow::record_batch::RecordBatch;
    use metriken_storage::{BufferPool, CounterValues};
    use parquet::arrow::ArrowWriter;
    use parquet::file::metadata::KeyValue;
    use parquet::file::properties::WriterProperties;

    use super::*;
    use crate::{MemoryStore, ParquetReader, SegmentedParquetReader, UnionMetricsSource};

    const S: u64 = 1_000_000_000;
    const BIG: u64 = (1 << 60) + 1;

    // Like the archive and segmented reader fixtures, write nullable Arrow
    // columns directly so late starts and missing rows survive the round trip.
    fn table(ticks: &[u64]) -> Vec<u8> {
        let field = |name: &str, kind: &str, data_type| {
            Field::new(name, data_type, true).with_metadata(HashMap::from([
                ("metric".to_string(), name.to_string()),
                ("metric_type".to_string(), kind.to_string()),
                ("host".to_string(), "a".to_string()),
            ]))
        };
        let schema = Arc::new(Schema::new(vec![
            Field::new("timestamp", DataType::UInt64, false),
            field("count", "counter", DataType::UInt64),
            field("fraction", "counter", DataType::Float64),
            field("level", "gauge", DataType::Int64),
        ]));
        let columns: Vec<ArrayRef> = vec![
            Arc::new(UInt64Array::from(
                ticks.iter().map(|t| t * S + 123).collect::<Vec<_>>(),
            )),
            Arc::new(UInt64Array::from(
                ticks
                    .iter()
                    .map(|t| (*t >= 3).then_some(BIG + t))
                    .collect::<Vec<_>>(),
            )),
            Arc::new(Float64Array::from(
                ticks.iter().map(|t| *t as f64 + 0.125).collect::<Vec<_>>(),
            )),
            Arc::new(Int64Array::from(vec![1; ticks.len()])),
        ];
        let props = WriterProperties::builder()
            .set_key_value_metadata(Some(vec![KeyValue {
                key: "sampling_interval_ms".to_string(),
                value: Some("1000".to_string()),
            }]))
            .build();
        let mut bytes = Vec::new();
        let mut writer = ArrowWriter::try_new(&mut bytes, schema.clone(), Some(props)).unwrap();
        writer
            .write(&RecordBatch::try_new(schema, columns).unwrap())
            .unwrap();
        writer.close().unwrap();
        bytes
    }

    fn check_rows(source: &dyn MetricsSource) {
        let filter = Labels::default();
        let rows = source.counter_rows("count", &filter, None).unwrap();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.labels.get("host").map(String::as_str), Some("a"));
        // The first row starts late and the hole exceeds four 1 s intervals.
        assert_eq!(
            row.timestamps_ns,
            [3 * S + 123, 4 * S + 123, 12 * S + 123, 13 * S + 123]
        );
        let CounterValues::Int(values) = &row.values else {
            panic!("integer counter changed type")
        };
        assert_eq!(values, &[BIG + 3, BIG + 4, BIG + 12, BIG + 13]);
        let range = Some((
            crate::time::secs(4 * S + 123),
            crate::time::secs(12 * S + 123),
        ));
        let rows = source.counter_rows("count", &filter, range).unwrap();
        assert_eq!(rows[0].timestamps_ns, [4 * S + 123, 12 * S + 123]);
        let CounterValues::Int(values) = &rows[0].values else {
            panic!("integer counter changed type")
        };
        assert_eq!(values, &[BIG + 4, BIG + 12]);
        let rows = source
            .counter_rows(
                "count",
                &filter,
                Some((
                    crate::time::secs(3 * S + 123),
                    crate::time::secs(3 * S + 123),
                )),
            )
            .unwrap();
        assert_eq!(rows[0].timestamps_ns, [3 * S + 123]);
        assert!(source
            .counter_rows("level", &filter, None)
            .unwrap_err()
            .to_string()
            .contains("not a counter"));
        assert!(source
            .counter_rows("unknown", &filter, None)
            .unwrap()
            .is_empty());
        for selector in ["count{host=~\"a|b\",missing=\"\"}", "count{host!=\"b\"}"] {
            let filter = crate::selector_filter(selector).unwrap();
            assert_eq!(
                source.counter_rows("count", &filter, None).unwrap().len(),
                1
            );
        }
        assert!(source
            .counter_rows("count", &Labels::from([("host", "b")]), None)
            .unwrap()
            .is_empty());
        let rows = source.counter_rows("fraction", &filter, None).unwrap();
        let CounterValues::Float(values) = &rows[0].values else {
            panic!("float counter changed type")
        };
        assert_eq!(values, &[1.125, 2.125, 3.125, 4.125, 12.125, 13.125]);
        assert_eq!(source.counter_interval("count"), 1.0);
    }

    #[test]
    fn parquet_counter_rows_preserve_first_row_and_gap() {
        let reader = ParquetReader::open_bytes(table(&[1, 2, 3, 4, 12, 13])).unwrap();
        check_rows(&reader);
    }

    #[test]
    fn segmented_counter_rows_preserve_first_row_and_gap() {
        let reader = SegmentedParquetReader::open_bytes_with_pool(
            vec![table(&[1, 2, 3, 4]), table(&[12, 13])],
            BufferPool::new(16 << 20),
        )
        .unwrap();
        check_rows(&reader);
    }

    #[test]
    fn memory_counter_rows_preserve_first_row_and_gap() {
        let mut memory = metriken_storage::memory::Memory::new(1000);
        let reader = ParquetReader::open_bytes(table(&[1, 2, 3, 4, 12, 13])).unwrap();
        for name in ["count", "fraction"] {
            for series in reader
                .data_source()
                .counters(name, &Labels::default(), 0, u64::MAX)
                .unwrap()
                .series
            {
                memory.push_counter_series(name, series);
            }
        }
        let store =
            MemoryStore::from_inner(Arc::new(metriken_storage::memory_store::MemoryStoreInner {
                memory: std::sync::RwLock::new(memory),
                metadata: Default::default(),
                filename: Default::default(),
            }));
        store
            .insert_gauge_series("level", (), vec![S], vec![1], None)
            .unwrap();
        check_rows(&store);
    }

    #[test]
    fn union_counter_rows_preserve_first_row_and_gap() {
        let reader = ParquetReader::open_bytes(table(&[1, 2, 3, 4, 12, 13])).unwrap();
        let union = UnionMetricsSource::new(vec![(&reader).into()]);
        check_rows(&union);
    }

    #[cfg(feature = "archive")]
    #[test]
    fn archive_counter_rows_preserve_first_row_and_gap() {
        use metriken_storage::{ArchiveReader, InMemorySource};
        let reader = ArchiveReader::from_in_memory(
            vec![InMemorySource {
                name: "test".to_string(),
                labels: BTreeMap::new(),
                metadata: BTreeMap::new(),
                complete: true,
                tables: vec![(
                    "sampler/group".to_string(),
                    vec![table(&[1, 2, 3, 4]), table(&[12, 13])],
                )],
            }],
            None,
            BufferPool::new(16 << 20),
        )
        .unwrap();
        check_rows(&reader);
    }
}

#[cfg(all(test, feature = "archive", feature = "ingest"))]
mod dendro_tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::time::{Duration, SystemTime};

    use metriken_model::{GroupSchema, GroupSnapshot, MetricDesc, Snapshot, SnapshotV3};
    use metriken_storage::{ArchiveReader, ArchiveWriter, BufferPool, WriterConfig};

    use crate::{Labels, MetricsSource};

    #[test]
    fn dendro_counter_interval_uses_slow_source_table() {
        const S: u64 = 1_000_000_000;
        const BASE: u64 = 1_700_000_000 * S;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cadences.dendro");
        let mut writer = ArchiveWriter::create(&path, WriterConfig::default()).unwrap();
        let labels = |source: &str| BTreeMap::from([("source".to_string(), source.to_string())]);
        let mut fast = writer
            .add_source(labels("fast"), BTreeMap::new(), BASE)
            .unwrap();
        let mut slow = writer
            .add_source(labels("slow"), BTreeMap::new(), BASE)
            .unwrap();
        let snapshot = |name: &str, tick: u64| {
            let schema = Arc::new(GroupSchema {
                counters: vec![MetricDesc {
                    name: "0".to_string(),
                    metadata: [("metric".to_string(), name.to_string())].into(),
                }],
                ..Default::default()
            });
            Snapshot::V3(SnapshotV3 {
                systemtime: SystemTime::UNIX_EPOCH + Duration::from_nanos(BASE + tick * S),
                duration: Duration::from_millis(1),
                metadata: Default::default(),
                groups: vec![GroupSnapshot {
                    name: "sampler/group".to_string(),
                    schema_hash: schema.hash(),
                    schema: Some(schema),
                    window: None,
                    counters: vec![Some(tick)],
                    gauges: vec![],
                    histograms: vec![],
                    gauge_histograms: vec![],
                    float_counters: vec![],
                    float_gauges: vec![],
                }],
            })
        };
        for tick in 0..=174 {
            let mut staged = vec![fast
                .stage(&snapshot("fast_count", tick), BASE + tick * S, 0)
                .unwrap()];
            if tick % 58 == 0 {
                staged.push(
                    slow.stage(&snapshot("slow_count", tick), BASE + tick * S, 0)
                        .unwrap(),
                );
            }
            writer.commit(staged).unwrap();
        }
        fast.finalize((BASE + 174 * S, 0)).unwrap();
        slow.finalize((BASE + 174 * S, 0)).unwrap();
        writer.join().unwrap();
        let recordings = ArchiveReader::from_catalog(
            Box::new(metriken_storage::DendroCatalog::open(&path).unwrap()),
            None,
            BufferPool::new(16 << 20),
            None,
        )
        .unwrap();
        let reader = ArchiveReader::flatten(recordings.into_iter().map(|(_, r)| r).collect(), None);
        assert!((reader.interval() - 1.0).abs() < 0.1);
        assert!((reader.counter_interval("slow_count") - 58.0).abs() < 1.0);
        assert!((reader.counter_interval("fast_count") - 1.0).abs() < 0.1);
        let rows = reader
            .counter_rows("slow_count", &Labels::default(), None)
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].timestamps_ns,
            [BASE, BASE + 58 * S, BASE + 116 * S, BASE + 174 * S]
        );
        assert_eq!(
            rows[0].labels.get("source").map(String::as_str),
            Some("slow")
        );
    }
}
