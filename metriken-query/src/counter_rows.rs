//! Stored counter rows shared by the public readers.

use std::collections::BTreeMap;

use metriken_storage::{CounterValue, CounterValues, DataSource, Labels};

#[cfg(any(test, feature = "archive"))]
use crate::MetricsSource;
use crate::QueryError;

/// One counter series' stored rows from one table or process-group member.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq)]
pub struct CounterRows {
    /// The series labels, including recording labels added by the source.
    pub labels: BTreeMap<String, String>,
    /// Row times in nanoseconds since the epoch, ascending, as stored (not
    /// rounded to a grid).
    pub timestamps_ns: Vec<u64>,
    /// The stored values, as integers or floats. A series whose segments
    /// stored it both ways is `Float`, which is not exact above 2^53.
    pub values: CounterValues,
    /// The sampling interval in seconds of the table producing this series.
    pub interval: f64,
    /// The process-group member producing these rows, or `None` for a series
    /// read from one source of one producer epoch. See [`MetricsSource::counter_rows`](crate::MetricsSource::counter_rows) for how entries of
    /// one series from several members combine.
    pub member: Option<CounterMember>,
}

impl CounterRows {
    /// A series' rows outside a process group (`member` is `None`), for a
    /// [`MetricsSource`](crate::MetricsSource) implemented outside this crate.
    pub fn new(
        labels: BTreeMap<String, String>,
        timestamps_ns: Vec<u64>,
        values: CounterValues,
        interval: f64,
    ) -> Self {
        Self {
            labels,
            timestamps_ns,
            values,
            interval,
            member: None,
        }
    }

    /// These rows as `member`'s.
    pub fn with_member(mut self, member: CounterMember) -> Self {
        self.member = Some(member);
        self
    }
}

/// One member of an archive's process group: a source, or one producer
/// epoch of a source.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq)]
pub struct CounterMember {
    /// The source's uuid, when it has one.
    pub uuid: Option<String>,
    /// The source's index in its archive's catalog.
    pub catalog_index: usize,
    /// The producer epoch, when the source records one.
    pub epoch: Option<String>,
    /// The time span this member's rows are clipped to, in nanoseconds since
    /// the epoch, inclusive at both ends. A whole source is `(0, u64::MAX)`.
    /// A producer epoch runs from its first row (0 for the first epoch) to
    /// the nanosecond before the next epoch's first row (`u64::MAX` for the
    /// last).
    pub span_ns: (u64, u64),
}

impl CounterMember {
    /// A member, for a [`MetricsSource`](crate::MetricsSource) implemented outside this crate.
    pub fn new(
        uuid: Option<String>,
        catalog_index: usize,
        epoch: Option<String>,
        span_ns: (u64, u64),
    ) -> Self {
        Self {
            uuid,
            catalog_index,
            epoch,
            span_ns,
        }
    }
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
    range: Option<(u64, u64)>,
) -> Result<Vec<CounterRows>, QueryError> {
    let (start, end) = bounds(range)?;
    if !source.counter_names().iter().any(|n| n == name) {
        if source.gauge_names().iter().any(|n| n == name)
            || source.histogram_names().iter().any(|n| n == name)
            || source.gauge_histogram_names().iter().any(|n| n == name)
        {
            return Err(not_counter(name));
        }
        return Ok(Vec::new());
    }
    Ok(source
        .counter_streams(name, filter, start, end)
        .unwrap_or_default()
        .into_iter()
        .map(|stream| {
            let mut timestamps_ns = Vec::new();
            let mut values = if stream.float {
                CounterValues::Float(Vec::new())
            } else {
                CounterValues::Int(Vec::new())
            };
            for sample in stream.samples {
                timestamps_ns.push(sample.ts);
                match sample.value {
                    CounterValue::Int(v) => values.push_int(v),
                    CounterValue::Float(v) => values.push_float(v),
                }
            }
            CounterRows {
                labels: stream.labels.inner,
                timestamps_ns,
                values,
                interval: stream.interval.unwrap_or_else(|| source.interval()),
                member: None,
            }
        })
        .collect())
}

pub(crate) fn bounds(range: Option<(u64, u64)>) -> Result<(u64, u64), QueryError> {
    match range {
        Some((start, end)) if start > end => Err(QueryError::EvaluationError(
            "raw counter row range requires start <= end".to_string(),
        )),
        Some(bounds) => Ok(bounds),
        None => Ok((0, u64::MAX)),
    }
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
        cadence_table(ticks, "a", 1000)
    }

    fn cadence_table(ticks: &[u64], host: &str, interval_ms: u64) -> Vec<u8> {
        let field = |name: &str, kind: &str, data_type| {
            Field::new(name, data_type, true).with_metadata(HashMap::from([
                ("metric".to_string(), name.to_string()),
                ("metric_type".to_string(), kind.to_string()),
                ("host".to_string(), host.to_string()),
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
                value: Some(interval_ms.to_string()),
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
        assert_eq!(row.interval, 1.0);
        assert_eq!(row.member, None);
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
        let range = Some((4 * S + 123, 12 * S + 123));
        let rows = source.counter_rows("count", &filter, range).unwrap();
        assert_eq!(rows[0].timestamps_ns, [4 * S + 123, 12 * S + 123]);
        let CounterValues::Int(values) = &rows[0].values else {
            panic!("integer counter changed type")
        };
        assert_eq!(values, &[BIG + 4, BIG + 12]);
        let rows = source
            .counter_rows("count", &filter, Some((3 * S + 123, 3 * S + 123)))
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
        assert_eq!(source.counter_interval("unknown"), source.interval());
        for name in ["count", "unknown"] {
            assert!(source.counter_rows(name, &filter, Some((2, 1))).is_err());
        }
    }

    pub(super) fn check_intervals(source: &dyn MetricsSource) {
        // The source-wide interval differs from the slow table's, so falling
        // back to interval() cannot satisfy these assertions.
        assert!((source.interval() - 1.0).abs() < 0.1);
        let mut rows = source
            .counter_rows("count", &Labels::default(), None)
            .unwrap();
        rows.sort_by(|a, b| a.labels["host"].cmp(&b.labels["host"]));
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].labels["host"], "fast");
        assert!((rows[0].interval - 1.0).abs() < 0.1);
        assert_eq!(rows[1].labels["host"], "slow");
        assert!((rows[1].interval - 58.0).abs() < 0.1);
        assert!(rows.iter().all(|r| r.member.is_none()));
        let filtered = source
            .counter_rows("count", &Labels::from([("host", "fast")]), None)
            .unwrap();
        assert_eq!(filtered, rows[..1]);
        assert!((filtered[0].interval - 1.0).abs() < 0.1);
        assert!((source.counter_interval("count") - 58.0).abs() < 0.1);
        assert_eq!(source.counter_interval("unknown"), source.interval());
    }

    #[test]
    fn parquet_counter_rows_keep_each_files_interval() {
        let reader = ParquetReader::builder()
            .bytes(cadence_table(&[3, 4, 5], "fast", 1000))
            .bytes(cadence_table(&[3, 61, 119], "slow", 58000))
            .build()
            .unwrap();
        check_intervals(&reader);
    }

    #[test]
    fn union_counter_rows_keep_each_childs_interval() {
        let fast = ParquetReader::open_bytes(cadence_table(&[3, 4, 5], "fast", 1000)).unwrap();
        let slow = ParquetReader::open_bytes(cadence_table(&[3, 61, 119], "slow", 58000)).unwrap();
        let union = UnionMetricsSource::try_new(vec![(&fast).into(), (&slow).into()]).unwrap();
        check_intervals(&union);
    }

    #[cfg(feature = "archive")]
    #[test]
    fn archive_counter_rows_keep_each_recordings_interval() {
        use metriken_storage::{ArchiveReader, InMemorySource};
        let sources = [
            ("fast", 1000, vec![3, 4, 5]),
            ("slow", 58000, vec![3, 61, 119]),
        ]
        .into_iter()
        .map(|(host, interval, ticks)| InMemorySource {
            name: host.to_string(),
            labels: [("host".to_string(), host.to_string())].into(),
            metadata: Default::default(),
            complete: true,
            tables: vec![(
                "sampler/group".to_string(),
                vec![cadence_table(&ticks, host, interval)],
            )],
        })
        .collect();
        let reader =
            ArchiveReader::from_in_memory(sources, None, BufferPool::new(16 << 20)).unwrap();
        check_intervals(&reader);
    }

    #[test]
    fn counter_rows_nanosecond_ranges_at_epoch_scale() {
        const TICK: u64 = 1_700_000_004;
        const TS: u64 = TICK * S + 123;
        let bytes = table(&[TICK - 1, TICK, TICK + 1]);
        let reader = ParquetReader::open_bytes(bytes.clone()).unwrap();
        let segmented = SegmentedParquetReader::open_bytes_with_pool(
            vec![bytes.clone()],
            BufferPool::new(16 << 20),
        )
        .unwrap();
        let union = UnionMetricsSource::new(vec![(&reader).into()]);
        let memory = MemoryStore::builder().sampling_interval_ms(1000).build();
        memory
            .insert_counter_series(
                "count",
                [("host", "a")],
                vec![TS - S, TS, TS + S],
                vec![BIG + TICK - 1, BIG + TICK, BIG + TICK + 1],
                None,
            )
            .unwrap();
        #[cfg(feature = "archive")]
        let archive = metriken_storage::ArchiveReader::from_in_memory(
            vec![metriken_storage::InMemorySource {
                name: "test".to_string(),
                labels: Default::default(),
                metadata: Default::default(),
                complete: true,
                tables: vec![("sampler/group".to_string(), vec![bytes])],
            }],
            None,
            BufferPool::new(16 << 20),
        )
        .unwrap();
        let sources: Vec<&dyn MetricsSource> = vec![
            &reader,
            &segmented,
            &union,
            &memory,
            #[cfg(feature = "archive")]
            &archive,
        ];
        for source in sources {
            let rows = source
                .counter_rows("count", &Labels::default(), Some((TS, TS)))
                .unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].timestamps_ns, [TS]);
            assert_eq!(rows[0].values, CounterValues::Int(vec![BIG + TICK]));
            let rows = source
                .counter_rows("count", &Labels::default(), Some((TS, u64::MAX)))
                .unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].timestamps_ns, [TS, TS + S]);
            assert_eq!(
                rows[0].values,
                CounterValues::Int(vec![BIG + TICK, BIG + TICK + 1])
            );
        }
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

    const S: u64 = 1_000_000_000;
    const BASE: u64 = 1_700_000_000 * S;

    fn snapshot(name: &str, tick: u64) -> Snapshot {
        let schema = Arc::new(GroupSchema {
            counters: vec![
                MetricDesc {
                    name: "0".to_string(),
                    metadata: [("metric".to_string(), name.to_string())].into(),
                },
                MetricDesc {
                    name: "1".to_string(),
                    metadata: [("metric".to_string(), "count".to_string())].into(),
                },
            ],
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
                counters: vec![Some(tick), Some(tick)],
                gauges: vec![],
                histograms: vec![],
                gauge_histograms: vec![],
                float_counters: vec![],
                float_gauges: vec![],
            }],
        })
    }

    fn open(path: &std::path::Path) -> ArchiveReader {
        let recordings = ArchiveReader::from_catalog(
            Box::new(metriken_storage::DendroCatalog::open(path).unwrap()),
            None,
            BufferPool::new(16 << 20),
            None,
        )
        .unwrap();
        ArchiveReader::flatten(recordings.into_iter().map(|(_, r)| r).collect(), None)
    }

    #[test]
    fn dendro_counter_rows_return_each_process_group_member() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("members.dendro");
        let mut writer = ArchiveWriter::create(&path, WriterConfig::default()).unwrap();
        // Same process and labels, but the finer member stops long before
        // the coarser member. Reading only the finest loses ticks 70..300.
        for (spacing, last) in [(1, 60), (10, 300)] {
            let mut source = writer
                .add_source(
                    [("host".to_string(), "a".to_string())].into(),
                    [("producer_epoch".to_string(), "e1".to_string())].into(),
                    BASE,
                )
                .unwrap();
            for tick in (0..=last).step_by(spacing) {
                let staged = source
                    .stage(&snapshot("process_count", tick), BASE + tick * S, 0)
                    .unwrap();
                writer.commit(vec![staged]).unwrap();
            }
            source.finalize((BASE + last * S, 0)).unwrap();
        }
        writer.join().unwrap();
        let reader = open(&path);
        assert_eq!(reader.read_groups().len(), 1);
        assert_eq!(reader.read_groups()[0].sources.len(), 2);
        let rows = reader
            .counter_rows("count", &Labels::default(), None)
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].labels, rows[1].labels);
        for (index, (spacing, last)) in [(1, 60), (10, 300)].into_iter().enumerate() {
            let info = &reader.sources()[index];
            assert!(info.uuid.is_some());
            let entry = rows
                .iter()
                .find(|r| r.member.as_ref().unwrap().uuid == info.uuid)
                .unwrap();
            assert_eq!(
                entry.member,
                Some(crate::CounterMember {
                    uuid: info.uuid.clone(),
                    catalog_index: info.catalog_index,
                    epoch: Some("e1".to_string()),
                    span_ns: (0, u64::MAX),
                })
            );
            assert!((entry.interval - spacing as f64).abs() < 0.1);
            let ticks: Vec<_> = (0..=last).step_by(spacing).collect();
            assert_eq!(
                entry.timestamps_ns,
                ticks.iter().map(|t| BASE + t * S).collect::<Vec<_>>()
            );
            assert_eq!(entry.values, crate::CounterValues::Int(ticks));
        }
        assert!((reader.counter_interval("count") - 10.0).abs() < 0.1);
        let bounded = reader
            .counter_rows(
                "count",
                &Labels::default(),
                Some((BASE + 50 * S, BASE + 100 * S)),
            )
            .unwrap();
        assert_eq!(bounded.len(), 2);
        let coarse = bounded
            .iter()
            .find(|r| (r.interval - 10.0).abs() < 0.1)
            .unwrap();
        assert_eq!(
            coarse.timestamps_ns,
            (50..=100)
                .step_by(10)
                .map(|t| BASE + t * S)
                .collect::<Vec<_>>()
        );
        let fine = bounded
            .iter()
            .find(|r| (r.interval - 1.0).abs() < 0.1)
            .unwrap();
        assert_eq!(
            fine.timestamps_ns,
            (50..=60).map(|t| BASE + t * S).collect::<Vec<_>>()
        );
    }

    #[test]
    fn dendro_counter_rows_read_a_group_next_to_a_single_source() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mixed.dendro");
        let mut writer = ArchiveWriter::create(&path, WriterConfig::default()).unwrap();
        // host=a: a process group of two sources at 1 s and 10 s.
        // host=b: one source at 30 s, outside any group.
        for (host, epoch, spacing) in [("a", Some("e1"), 1), ("a", Some("e1"), 10), ("b", None, 30)]
        {
            let mut source = writer
                .add_source(
                    [("host".to_string(), host.to_string())].into(),
                    epoch
                        .map(|e| [("producer_epoch".to_string(), e.to_string())].into())
                        .unwrap_or_default(),
                    BASE,
                )
                .unwrap();
            for tick in (0..=120).step_by(spacing) {
                let staged = source
                    .stage(&snapshot("process_count", tick), BASE + tick * S, 0)
                    .unwrap();
                writer.commit(vec![staged]).unwrap();
            }
            source.finalize((BASE + 120 * S, 0)).unwrap();
        }
        writer.join().unwrap();
        let reader = open(&path);
        let rows = reader
            .counter_rows("count", &Labels::default(), None)
            .unwrap();
        assert_eq!(rows.len(), 3);
        let mut labels: Vec<_> = rows.iter().map(|r| r.labels.clone()).collect();
        labels.sort();
        labels.dedup();
        let mut listed = reader.counter_labels("count");
        listed.sort();
        assert_eq!(labels, listed);
        let single = rows
            .iter()
            .find(|r| r.labels.get("host").map(String::as_str) == Some("b"))
            .unwrap();
        assert_eq!(single.member, None);
        assert!((single.interval - 30.0).abs() < 0.1);
        assert_eq!(
            single.timestamps_ns,
            (0..=120)
                .step_by(30)
                .map(|t| BASE + t * S)
                .collect::<Vec<_>>()
        );
        assert!(rows
            .iter()
            .filter(|r| r.labels.get("host").map(String::as_str) == Some("a"))
            .all(|r| r.member.is_some()));
        // The longest interval across the group's members and the single
        // source.
        assert!((reader.counter_interval("count") - 30.0).abs() < 0.1);
        let a = reader
            .counter_rows("count", &[("host", "a")].into(), None)
            .unwrap();
        assert_eq!(a.len(), 2);
        let b = reader
            .counter_rows("count", &[("host", "b")].into(), None)
            .unwrap();
        assert_eq!(b, vec![single.clone()]);
    }

    #[test]
    fn dendro_counter_rows_clip_members_to_producer_epochs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("epochs.dendro");
        let mut writer = ArchiveWriter::create(&path, WriterConfig::default()).unwrap();
        let mut source = writer
            .add_source(
                [("host".to_string(), "a".to_string())].into(),
                [
                    ("producer_epoch".to_string(), "e2".to_string()),
                    (
                        "producer_epochs".to_string(),
                        format!(
                            r#"[{{"epoch":"e1","from_ts":{BASE}}},{{"epoch":"e2","from_ts":{}}}]"#,
                            BASE + 2 * S,
                        ),
                    ),
                ]
                .into(),
                BASE,
            )
            .unwrap();
        for tick in 0..=4 {
            let staged = source
                .stage(&snapshot("process_count", tick), BASE + tick * S, 0)
                .unwrap();
            writer.commit(vec![staged]).unwrap();
        }
        source.finalize((BASE + 4 * S, 0)).unwrap();
        writer.join().unwrap();
        let reader = open(&path);
        let rows = reader
            .counter_rows("count", &Labels::default(), None)
            .unwrap();
        assert_eq!(rows.len(), 2);
        let info = &reader.sources()[0];
        for (epoch, ticks, span) in [
            ("e1", vec![0, 1], (0, BASE + 2 * S - 1)),
            ("e2", vec![2, 3, 4], (BASE + 2 * S, u64::MAX)),
        ] {
            let entry = rows
                .iter()
                .find(|r| r.member.as_ref().unwrap().epoch.as_deref() == Some(epoch))
                .unwrap();
            assert_eq!(
                entry.member,
                Some(crate::CounterMember {
                    uuid: info.uuid.clone(),
                    catalog_index: info.catalog_index,
                    epoch: Some(epoch.to_string()),
                    span_ns: span,
                })
            );
            assert!((entry.interval - 1.0).abs() < 0.1);
            assert_eq!(
                entry.timestamps_ns,
                ticks.iter().map(|t| BASE + t * S).collect::<Vec<_>>()
            );
            assert_eq!(entry.values, crate::CounterValues::Int(ticks));
        }
        let rows = reader
            .counter_rows(
                "count",
                &Labels::default(),
                Some((BASE + 2 * S, BASE + 2 * S)),
            )
            .unwrap();
        // The earlier member has no stored row in this range. Some readers
        // retain its empty stream; no entry may contain the next epoch's row.
        assert_eq!(
            rows.iter()
                .flat_map(|r| &r.timestamps_ns)
                .copied()
                .collect::<Vec<_>>(),
            [BASE + 2 * S]
        );
        assert!(rows
            .iter()
            .filter(|r| !r.timestamps_ns.is_empty())
            .all(|r| r.member.as_ref().unwrap().epoch.as_deref() == Some("e2")));
    }

    #[test]
    fn dendro_counter_interval_uses_slow_source_table() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cadences.dendro");
        let mut writer = ArchiveWriter::create(&path, WriterConfig::default()).unwrap();
        let labels = |source: &str| {
            BTreeMap::from([
                ("source".to_string(), source.to_string()),
                ("host".to_string(), source.to_string()),
            ])
        };
        let mut fast = writer
            .add_source(labels("fast"), BTreeMap::new(), BASE)
            .unwrap();
        let mut slow = writer
            .add_source(labels("slow"), BTreeMap::new(), BASE)
            .unwrap();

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
        let reader = open(&path);
        super::tests::check_intervals(&reader);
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
