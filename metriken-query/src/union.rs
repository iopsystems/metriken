//! [`UnionMetricsSource`]: presents several readers with DISJOINT
//! series as one logical [`MetricsSource`] — e.g. one sampler's
//! several acquisition-group tables, each holding a different subset of
//! that sampler's metrics (rezolus's `.rez` V3 container tables
//! `<sampler>/<group>`, not `<sampler>`, once a sampler is split).
//!
//! This is the opposite problem from [`crate::ParquetBuilder`]'s multi-file
//! union (`MultiParquetSource`): that type unions the SAME identity across
//! files — the same metric, from several hosts/recordings — and
//! deliberately keeps each file's series distinct (labeled/duplicated), not
//! merged. `UnionMetricsSource` instead unions DIFFERENT identities into
//! one namespace: a per-name accessor call dispatches to the child that
//! holds that name, or with `try_new` to every child holding series of it,
//! so `counters("cpu_cycles", ..)` and `counters("cpu_softirq", ..)` can
//! each resolve from a different child transparently.
//!
//! **No timestamp splicing or join.** Each child keeps its own samples,
//! windows, and cadence exactly as it already reports them. The PromQL
//! engine already aligns two independently-timestamped series onto its
//! evaluation grid whenever a query combines them — `a / b` between two
//! metrics has never required them to share row timestamps, even within
//! one physical table — so a query naming metrics from two different
//! children needs nothing new here beyond routing each name to its owner.
//! One consequence worth being explicit about: each metric's acquisition
//! window still resolves from its OWN child (that child's own table-level
//! or per-metric sidecar), so a `rate()` band is exactly as precise after
//! union as it was before — there is no window fan-out or reconstruction
//! step to lose fidelity in.
//!
//! **Identity must be disjoint across children.** Which readers to compose
//! is a decision the CALLER makes (e.g. rezolus grouping a sampler's group
//! tables) — but which children end up in that decision can still trace
//! back to untrusted wire bytes (rezolus derives its composition set from
//! archive table schemas), so a series present in more than one child can
//! be a real producer/archive bug reaching this type, not merely a
//! caller-code bug. Two constructors, two policies:
//! [`UnionMetricsSource::new`] trusts the caller and silently keeps the
//! first child's series of a name present in several (deterministic, never
//! a panic). [`UnionMetricsSource::try_new`] checks first: a name whose
//! children hold different label sets of it (one metric family read in two
//! groups, each over its own population) is read from every one of them,
//! and one label set of a name in two children returns
//! [`UnionError::NonDisjoint`] instead of building anything. Prefer
//! `try_new` whenever the composition set isn't hand-picked by code that
//! can vouch for disjointness itself.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use crate::parquet::ParquetReader;
use crate::promql::{QueryEngine, QueryError, QueryResult};
use crate::segmented::SegmentedParquetReader;
use crate::{MetricsSource, QueryOptions};

use metriken_storage::union::*;
pub(crate) use metriken_storage::union::{UnionChild, UnionError};

impl From<&ParquetReader> for UnionChild {
    fn from(reader: &ParquetReader) -> Self {
        UnionChild::from_source(reader.data_source())
    }
}

impl From<&SegmentedParquetReader> for UnionChild {
    fn from(reader: &SegmentedParquetReader) -> Self {
        UnionChild::from_source(reader.data_source())
    }
}

/// A store assembled in memory composes like a reader: a `.rez` table whose
/// series were split by occupant through the identity index sits beside the
/// tables read straight from parquet.
impl From<&crate::MemoryStore> for UnionChild {
    fn from(store: &crate::MemoryStore) -> Self {
        UnionChild::from_source(store.data_source())
    }
}

/// A [`MetricsSource`] presenting several readers with disjoint
/// metric-name sets — e.g. one sampler's several acquisition-group tables —
/// as one logical source. See the module docs for the identity/window/
/// interval contract.
pub struct UnionMetricsSource {
    engine: QueryEngine,
}

impl UnionMetricsSource {
    /// Build a union over `children`, trusting the caller's partitioning:
    /// a name present in more than one child silently keeps its FIRST
    /// child's series (see [`UnionSource::new`]) rather than erroring. Order
    /// matters only for that tie-break, which correctly-partitioned input
    /// never triggers.
    ///
    /// Prefer [`try_new`](Self::try_new) whenever the composition set is
    /// derived from untrusted input (e.g. rezolus deriving it from archive
    /// bytes) rather than chosen by code that can vouch for disjointness
    /// directly.
    pub fn new(children: Vec<UnionChild>) -> Self {
        let source = UnionSource::new(children);
        Self {
            engine: QueryEngine::new(Arc::new(source)),
        }
    }

    /// Like [`new`](Self::new), but rejects `children` up front instead of
    /// building a union that would silently drop series: empty input, or
    /// a series (a metric name within one kind, with one label set) present
    /// in more than one child. A name whose children hold different series
    /// of it is read from all of them.
    pub fn try_new(children: Vec<UnionChild>) -> Result<Self, UnionError> {
        let source = UnionSource::try_new(children)?;
        Ok(Self {
            engine: QueryEngine::new(Arc::new(source)),
        })
    }
}

impl MetricsSource for UnionMetricsSource {
    /// The holding child's interval. Disjoint series of one name in several
    /// children use their longest interval; `new` keeps the first child's
    /// interval when a name is repeated.
    fn counter_interval(&self, name: &str) -> f64 {
        metriken_storage::DataSource::counter_interval(&*self.engine.data_source(), name)
    }

    /// The selected counter's stored rows, with inclusive range bounds.
    fn counter_rows(
        &self,
        name: &str,
        filter: &metriken_storage::Labels,
        range: Option<(f64, f64)>,
    ) -> Result<Vec<crate::CounterRows>, QueryError> {
        crate::counter_rows::read(&*self.engine.data_source(), name, filter, range)
    }

    fn metric_unit(&self, name: &str) -> Option<String> {
        crate::one_unit(self.engine.metric_units(name))
    }

    fn query_range_opts(
        &self,
        expr: &str,
        start_s: f64,
        end_s: f64,
        step_s: f64,
        opts: &QueryOptions,
    ) -> Result<QueryResult, QueryError> {
        self.engine
            .query_range_opts(expr, start_s, end_s, step_s, opts)
    }

    fn query_range_display_opts(
        &self,
        expr: &str,
        start_s: f64,
        end_s: f64,
        step_s: f64,
        opts: &crate::DisplayOptions,
        qopts: &QueryOptions,
    ) -> Result<crate::DisplayResult, QueryError> {
        self.engine
            .query_range_display_opts(expr, start_s, end_s, step_s, opts, qopts)
    }

    fn query(&self, expr: &str, time: Option<f64>) -> Result<QueryResult, QueryError> {
        self.engine.query(expr, time)
    }

    fn columns(&self, query: &str) -> Result<std::collections::HashSet<String>, QueryError> {
        self.engine.columns(query)
    }

    fn time_range(&self) -> Option<(f64, f64)> {
        self.engine
            .time_range()
            .map(|(lo, hi)| (crate::time::secs(lo), crate::time::secs(hi)))
    }

    fn time_range_ns(&self) -> Option<(u64, u64)> {
        self.engine.time_range()
    }

    fn interval(&self) -> f64 {
        self.engine.interval()
    }

    /// The union of the children's sample timestamps, ascending, each
    /// instant once.
    fn sample_timestamps(&self) -> Vec<u64> {
        metriken_storage::DataSource::sample_timestamps(&*self.engine.data_source())
    }

    fn source(&self) -> String {
        self.engine.metadata_get("source").unwrap_or_default()
    }

    fn version(&self) -> String {
        self.engine.metadata_get("version").unwrap_or_default()
    }

    fn filename(&self) -> Option<String> {
        // No single-file concept for a union of several tables; the caller
        // (rezolus's `RezReader`) owns naming.
        None
    }

    fn metadata_get(&self, key: &str) -> Option<String> {
        self.engine.metadata_get(key)
    }

    fn file_metadata(&self) -> HashMap<String, String> {
        self.engine.file_metadata()
    }

    fn counter_names(&self) -> Vec<String> {
        self.engine.counter_names()
    }

    fn gauge_names(&self) -> Vec<String> {
        self.engine.gauge_names()
    }

    fn histogram_names(&self) -> Vec<String> {
        self.engine.histogram_names()
    }

    fn counter_labels(&self, name: &str) -> Vec<BTreeMap<String, String>> {
        self.engine.counter_labels(name)
    }

    fn gauge_labels(&self, name: &str) -> Vec<BTreeMap<String, String>> {
        self.engine.gauge_labels(name)
    }

    fn histogram_labels(&self, name: &str) -> Vec<BTreeMap<String, String>> {
        self.engine.histogram_labels(name)
    }

    fn gauge_histogram_names(&self) -> Vec<String> {
        self.engine.gauge_histogram_names()
    }

    fn gauge_histogram_labels(
        &self,
        name: &str,
    ) -> Vec<std::collections::BTreeMap<String, String>> {
        self.engine.gauge_histogram_labels(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer_pool::BufferPool;

    use arrow::array::{ArrayRef, Int64Array, UInt64Array};
    use arrow::datatypes::{DataType, Field, Schema};
    use arrow::record_batch::RecordBatch;
    use parquet::arrow::ArrowWriter;
    use parquet::basic::Compression;
    use parquet::file::properties::WriterProperties;

    fn pool() -> Arc<BufferPool> {
        BufferPool::new(64 * 1024 * 1024)
    }

    fn counter_field(name: &str) -> Field {
        Field::new(name, DataType::UInt64, true).with_metadata(HashMap::from([
            ("metric".to_string(), name.to_string()),
            ("metric_type".to_string(), "counter".to_string()),
        ]))
    }

    /// One counter column's per-metric window sidecar: a 50ms window ending
    /// at each row's own timestamp — narrow enough that a `rate()` query
    /// exercises real acquisition-window math.
    fn window_cols(metric: &str, ts: &[u64]) -> Vec<(Field, ArrayRef)> {
        let begin: Vec<i64> = ts.iter().map(|_| -50_000_000i64).collect();
        let width: Vec<u64> = ts.iter().map(|_| 50_000_000u64).collect();
        vec![
            (
                Field::new(format!("{metric}:window_begin"), DataType::Int64, true),
                Arc::new(Int64Array::from(begin)) as ArrayRef,
            ),
            (
                Field::new(format!("{metric}:window_width"), DataType::UInt64, true),
                Arc::new(UInt64Array::from(width)) as ArrayRef,
            ),
        ]
    }

    fn build_table(field_specs: Vec<(Field, ArrayRef)>) -> Vec<u8> {
        let fields: Vec<Field> = field_specs.iter().map(|(f, _)| f.clone()).collect();
        let arrays: Vec<ArrayRef> = field_specs.into_iter().map(|(_, a)| a).collect();
        let schema = Arc::new(Schema::new(fields));
        let props = WriterProperties::builder()
            .set_compression(Compression::UNCOMPRESSED)
            .build();
        let mut buf = Vec::new();
        let mut writer = ArrowWriter::try_new(&mut buf, schema.clone(), Some(props)).unwrap();
        let batch = RecordBatch::try_new(schema, arrays).unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();
        buf
    }

    /// A single-counter table, one row per second, `n` rows, values `0, 10,
    /// 20, ..`, each with its own 50ms window sidecar ending at the tick.
    fn counter_table_bytes(metric: &str, n: u64) -> Vec<u8> {
        let ts: Vec<u64> = (1..=n).map(|i| i * 1_000_000_000).collect();
        let vals: Vec<u64> = (0..n).map(|i| i * 10).collect();
        let mut fields = vec![(
            Field::new("timestamp", DataType::UInt64, false),
            Arc::new(UInt64Array::from(ts.clone())) as ArrayRef,
        )];
        fields.push((
            counter_field(metric),
            Arc::new(UInt64Array::from(vals)) as ArrayRef,
        ));
        fields.extend(window_cols(metric, &ts));
        build_table(fields)
    }

    /// Two counters in ONE table (the shape a V2-style, never-split sampler
    /// would have) — the reference this crate's union must reproduce.
    fn two_counter_table_bytes(a: &str, b: &str, n: u64) -> Vec<u8> {
        // Same value formula `counter_table_bytes` uses for either name, so
        // this table is byte-for-byte "the same data" as the two single-
        // metric tables `counter_table_bytes(a, n)`/`counter_table_bytes(b,
        // n)` would separately produce — that equivalence is the whole
        // point of the test this fixture feeds.
        let ts: Vec<u64> = (1..=n).map(|i| i * 1_000_000_000).collect();
        let a_vals: Vec<u64> = (0..n).map(|i| i * 10).collect();
        let b_vals: Vec<u64> = (0..n).map(|i| i * 10).collect();
        let mut fields = vec![(
            Field::new("timestamp", DataType::UInt64, false),
            Arc::new(UInt64Array::from(ts.clone())) as ArrayRef,
        )];
        fields.push((
            counter_field(a),
            Arc::new(UInt64Array::from(a_vals)) as ArrayRef,
        ));
        fields.extend(window_cols(a, &ts));
        fields.push((
            counter_field(b),
            Arc::new(UInt64Array::from(b_vals)) as ArrayRef,
        ));
        fields.extend(window_cols(b, &ts));
        build_table(fields)
    }

    /// A single-counter table, one row per second, `n` rows, values `0..n`,
    /// each with a 50ms window ending at the tick — narrow enough that a
    /// `rate()` query exercises real acquisition-window math.
    fn counter_table(metric: &str, n: u64) -> ParquetReader {
        ParquetReader::open_bytes_with_pool(counter_table_bytes(metric, n), pool()).unwrap()
    }

    fn gauge_field(name: &str) -> Field {
        Field::new(name, DataType::Int64, true).with_metadata(HashMap::from([
            ("metric".to_string(), name.to_string()),
            ("metric_type".to_string(), "gauge".to_string()),
        ]))
    }

    /// A single-gauge table, one row per second, `n` rows, values `0, 10,
    /// 20, ..`, each with its own 50ms window sidecar — I4: every other
    /// fixture in this file is counter-only, so nothing yet proves
    /// `UnionSource::gauges`/its index dispatch through a union at all.
    fn gauge_table_bytes(metric: &str, n: u64) -> Vec<u8> {
        let ts: Vec<u64> = (1..=n).map(|i| i * 1_000_000_000).collect();
        let vals: Vec<i64> = (0..n).map(|i| i as i64 * 10).collect();
        let mut fields = vec![(
            Field::new("timestamp", DataType::UInt64, false),
            Arc::new(UInt64Array::from(ts.clone())) as ArrayRef,
        )];
        fields.push((
            gauge_field(metric),
            Arc::new(Int64Array::from(vals)) as ArrayRef,
        ));
        fields.extend(window_cols(metric, &ts));
        build_table(fields)
    }

    fn gauge_table(metric: &str, n: u64) -> ParquetReader {
        ParquetReader::open_bytes_with_pool(gauge_table_bytes(metric, n), pool()).unwrap()
    }

    /// A single-histogram table: one `List<UInt64>` bucket column (H2 config
    /// `grouping_power`/`max_value_power` in field metadata), `n` rows, each
    /// row's total observation count rising so a delta-based histogram
    /// scalar has something to report, each with its own 50ms window
    /// sidecar. I4: rezolus is histogram-heavy and the motivating
    /// cross-group shape is a latency histogram in one group and a counter
    /// in another — this fixture is what exercises that path for real.
    fn histogram_table_bytes(
        metric: &str,
        grouping_power: u8,
        max_value_power: u8,
        n: u64,
    ) -> Vec<u8> {
        use arrow::array::ListArray;
        use arrow::buffer::OffsetBuffer;

        let config = ::histogram::Config::new(grouping_power, max_value_power).unwrap();
        let n_buckets = config.total_buckets();
        let ts: Vec<u64> = (1..=n).map(|i| i * 1_000_000_000).collect();

        let mut meta = HashMap::new();
        meta.insert("metric".to_string(), metric.to_string());
        meta.insert("metric_type".to_string(), "histogram".to_string());
        meta.insert("grouping_power".to_string(), grouping_power.to_string());
        meta.insert("max_value_power".to_string(), max_value_power.to_string());
        let item = Arc::new(Field::new("item", DataType::UInt64, true));
        let bucket_field = Field::new(
            format!("{metric}:buckets"),
            DataType::List(item.clone()),
            true,
        )
        .with_metadata(meta);

        let mut offsets: Vec<i32> = vec![0];
        let mut flat: Vec<u64> = Vec::new();
        for i in 0..n {
            let mut buckets = vec![0u64; n_buckets];
            buckets[5] = i + 1; // rising count in one bucket
            flat.extend(buckets);
            offsets.push(flat.len() as i32);
        }
        let list = ListArray::new(
            item,
            OffsetBuffer::new(offsets.into()),
            Arc::new(UInt64Array::from(flat)),
            None,
        );

        let mut fields = vec![(
            Field::new("timestamp", DataType::UInt64, false),
            Arc::new(UInt64Array::from(ts.clone())) as ArrayRef,
        )];
        fields.push((bucket_field, Arc::new(list) as ArrayRef));
        fields.extend(window_cols(metric, &ts));
        build_table(fields)
    }

    fn histogram_table(metric: &str, gp: u8, mvp: u8, n: u64) -> ParquetReader {
        ParquetReader::open_bytes_with_pool(histogram_table_bytes(metric, gp, mvp, n), pool())
            .unwrap()
    }

    #[test]
    fn gauge_and_histogram_dispatch_resolve_from_the_owning_child_only() {
        // I4: a counter/gauge/histogram child each, one metric apiece —
        // every kind's index must dispatch, not just the counter one every
        // other test in this file exercises.
        let c = counter_table("cpu_cycles", 5);
        let g = gauge_table("frequency", 5);
        let h = histogram_table("latency", 7, 32, 5);
        let union = UnionMetricsSource::try_new(vec![
            UnionChild::from(&c),
            UnionChild::from(&g),
            UnionChild::from(&h),
        ])
        .unwrap();

        assert!(union.gauge_names().contains(&"frequency".to_string()));
        assert!(union.histogram_names().contains(&"latency".to_string()));
        assert!(union.columns("frequency").unwrap().contains("frequency"));
        assert!(union
            .columns("histogram_mean(latency)")
            .unwrap()
            .iter()
            .any(|c| c.contains("latency")));

        let (start, end) = union.time_range().unwrap();
        // A bare gauge selector carries no acquisition-window band (bands
        // are a rate()/irate()/histogram_* thing — see the mcp `query`
        // docs), so only resolution is checked for it.
        assert!(union.query_range("frequency", start, end, 1.0).is_ok());

        // `histogram_mean` DOES resolve through its own acquisition window
        // (mirrors the counter-only `bands_are_preserved_per_child_after_union`
        // test), and it must still do so after union — no fan-out/
        // reconstruction step between the child's own window and the band.
        let r = union
            .query_range("histogram_mean(latency)", start, end, 1.0)
            .unwrap();
        let json = serde_json::to_value(&r).unwrap();
        let intervals = json["result"][0]["intervals"].as_array();
        assert!(
            intervals.is_some_and(|iv| iv.iter().any(|p| p.is_array())),
            "histogram_mean(latency): must carry a resolved band through the union: {json}"
        );
    }

    #[test]
    fn gauge_and_histogram_cross_child_dispatch_is_non_degenerate() {
        // I4: the histogram/gauge equivalent of
        // `a_cross_child_series_op_series_expression_matches_one_table_of_the_same_data`.
        // Histogram functions (`histogram_irate`/`histogram_mean`/...) are
        // top-level-only in this engine's grammar — they can't be embedded
        // in a binary expression the way `rate(a) + rate(b)` can, so the
        // cross-child proof here is that BOTH a counter's rate (one child)
        // and a histogram's irate (a DIFFERENT child) resolve through the
        // SAME union object, each non-degenerately, rather than one
        // combined expression.
        let c = counter_table("cpu_cycles", 6);
        let h = histogram_table("latency", 7, 32, 6);
        let union =
            UnionMetricsSource::try_new(vec![UnionChild::from(&c), UnionChild::from(&h)]).unwrap();
        let (start, end) = union.time_range().unwrap();

        let counter_r = union
            .query_range("rate(cpu_cycles[2s])", start, end, 1.0)
            .unwrap();
        let counter_json = serde_json::to_value(&counter_r).unwrap();
        let counter_values = counter_json["result"][0]["values"].as_array().unwrap();
        assert!(
            counter_values.iter().any(|v| v[1] != "0"),
            "counter child's rate must be non-zero: {counter_json}"
        );

        let hist_r = union.query_range("histogram_irate(latency)", start, end, 1.0);
        assert!(
            hist_r.is_ok(),
            "histogram child must resolve too: {hist_r:?}"
        );
        let hist_json = serde_json::to_value(hist_r.unwrap()).unwrap();
        let hist_values = hist_json["result"][0]["values"].as_array().unwrap();
        assert!(
            hist_values.iter().any(|v| v[1] != "0"),
            "histogram child's irate must be non-zero: {hist_json}"
        );
    }

    #[test]
    fn try_new_rejects_empty_children() {
        let Err(err) = UnionMetricsSource::try_new(Vec::new()) else {
            panic!("empty children must be rejected");
        };
        assert_eq!(err, UnionError::Empty);
    }

    /// A one-column table of `metric` labelled `key=value`, `n` rows, values
    /// `0, step, 2 * step, ..`. A counter when `gauge` is false.
    fn labeled_table(
        metric: &str,
        key: &str,
        value: &str,
        step: u64,
        gauge: bool,
    ) -> ParquetReader {
        let n = 5;
        let ts: Vec<u64> = (1..=n).map(|i| i * 1_000_000_000).collect();
        let column = format!("{metric}/{value}");
        let (kind, data_type, array): (&str, DataType, ArrayRef) = if gauge {
            let vals: Vec<i64> = (0..n).map(|i| (i * step) as i64).collect();
            ("gauge", DataType::Int64, Arc::new(Int64Array::from(vals)))
        } else {
            let vals: Vec<u64> = (0..n).map(|i| i * step).collect();
            (
                "counter",
                DataType::UInt64,
                Arc::new(UInt64Array::from(vals)),
            )
        };
        let field = Field::new(&column, data_type, true).with_metadata(HashMap::from([
            ("metric".to_string(), metric.to_string()),
            ("metric_type".to_string(), kind.to_string()),
            (key.to_string(), value.to_string()),
        ]));
        let mut fields = vec![(
            Field::new("timestamp", DataType::UInt64, false),
            Arc::new(UInt64Array::from(ts.clone())) as ArrayRef,
        )];
        fields.push((field, array));
        fields.extend(window_cols(&column, &ts));
        ParquetReader::open_bytes_with_pool(build_table(fields), pool()).unwrap()
    }

    /// The `storage` label of each result series, with its last value.
    fn last_by_storage(r: &QueryResult) -> BTreeMap<String, f64> {
        let json = serde_json::to_value(r).unwrap();
        json["result"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| {
                let storage = s["metric"]["storage"].as_str().unwrap().to_string();
                let last = s["values"].as_array().unwrap().last().unwrap()[1]
                    .as_f64()
                    .unwrap();
                (storage, last)
            })
            .collect()
    }

    #[test]
    fn try_new_joins_a_name_whose_children_hold_different_series() {
        // One metric family read in two acquisition groups, each over its own
        // population: the same name, told apart by a label.
        let ebs = labeled_table("drive_exceeded_time", "storage", "ebs", 10, false);
        let local = labeled_table(
            "drive_exceeded_time",
            "storage",
            "instance_store",
            30,
            false,
        );
        let union =
            UnionMetricsSource::try_new(vec![UnionChild::from(&ebs), UnionChild::from(&local)])
                .expect("two children holding different series of one name are disjoint");

        assert_eq!(union.counter_names(), ["drive_exceeded_time"]);
        assert_eq!(union.counter_labels("drive_exceeded_time").len(), 2);
        let r = union
            .query_range("rate(drive_exceeded_time[2s])", 2.0, 5.0, 1.0)
            .unwrap();
        assert_eq!(
            last_by_storage(&r),
            BTreeMap::from([
                ("ebs".to_string(), 10.0),
                ("instance_store".to_string(), 30.0)
            ])
        );
        // A selector matching one child's series reads that child alone.
        let r = union
            .query_range(
                "rate(drive_exceeded_time{storage=\"ebs\"}[2s])",
                2.0,
                5.0,
                1.0,
            )
            .unwrap();
        assert_eq!(
            last_by_storage(&r),
            BTreeMap::from([("ebs".to_string(), 10.0)])
        );
    }

    #[test]
    fn try_new_joins_a_gauge_whose_children_hold_different_series() {
        let ebs = labeled_table("drive_queue_length", "storage", "ebs", 1, true);
        let local = labeled_table("drive_queue_length", "storage", "instance_store", 2, true);
        let union =
            UnionMetricsSource::try_new(vec![UnionChild::from(&ebs), UnionChild::from(&local)])
                .expect("two children holding different series of one name are disjoint");
        let r = union
            .query_range("drive_queue_length", 1.0, 5.0, 1.0)
            .unwrap();
        assert_eq!(
            last_by_storage(&r),
            BTreeMap::from([
                ("ebs".to_string(), 4.0),
                ("instance_store".to_string(), 8.0)
            ])
        );
    }

    #[test]
    fn try_new_rejects_one_series_present_in_more_than_one_child() {
        let a = labeled_table("drive_exceeded_time", "storage", "ebs", 10, false);
        let b = labeled_table("drive_exceeded_time", "storage", "ebs", 30, false);
        let Err(err) =
            UnionMetricsSource::try_new(vec![UnionChild::from(&a), UnionChild::from(&b)])
        else {
            panic!("one series in two children must be rejected");
        };
        assert_eq!(
            err,
            UnionError::NonDisjoint {
                duplicates: vec!["drive_exceeded_time".to_string()]
            }
        );
    }

    #[test]
    fn try_new_rejects_an_unlabelled_series_present_in_more_than_one_child() {
        // I2: the checking constructor must catch what `new`'s first-wins
        // policy would otherwise hide — a producer/archive bug that put the
        // same series (here the unlabelled one) in two "disjoint" children.
        let a = counter_table("cpu_cycles", 3);
        let b = counter_table("cpu_cycles", 3); // same name, different child
        let Err(err) =
            UnionMetricsSource::try_new(vec![UnionChild::from(&a), UnionChild::from(&b)])
        else {
            panic!("an unlabelled series present in two children must be rejected");
        };
        assert_eq!(
            err,
            UnionError::NonDisjoint {
                duplicates: vec!["cpu_cycles".to_string()]
            }
        );
        // The infallible constructor, by contrast, silently keeps the first
        // child's series rather than erroring — that's the exact behavior
        // `try_new` exists to replace for untrusted composition sets.
        let lenient = UnionMetricsSource::new(vec![UnionChild::from(&a), UnionChild::from(&b)]);
        assert!(lenient
            .query_range("rate(cpu_cycles[2s])", 0.0, 4.0, 1.0)
            .is_ok());
    }

    #[test]
    fn segmented_child_with_a_run_conflict_relabels_correctly_through_the_union() {
        // I4: a segmented child's OWN `__run__` disambiguation (see
        // `segmented::HistogramRunIndex`) must survive composition — the
        // union only routes by name and hands queries to the child
        // unmodified, so this proves that handoff doesn't disturb the
        // child's own relabeling. Two segments, same histogram name,
        // different H2 configs — the shape `histogram_power_drift_splits_series`
        // (in `segmented.rs`) proves splits into two runs on its own.
        let seg_a = histogram_table_bytes("latency", 2, 8, 2);
        let seg_b = histogram_table_bytes("latency", 3, 8, 2);
        let segmented =
            SegmentedParquetReader::open_bytes_with_pool(vec![seg_a, seg_b], pool()).unwrap();
        let other = counter_table("cpu_cycles", 4);

        let union = UnionMetricsSource::try_new(vec![
            UnionChild::from(&segmented),
            UnionChild::from(&other),
        ])
        .unwrap();

        let labels = union.histogram_labels("latency");
        let runs: Vec<Option<&str>> = labels
            .iter()
            .map(|l| l.get("__run__").map(String::as_str))
            .collect();
        assert!(
            runs.contains(&Some("0")) && runs.contains(&Some("1")),
            "the union must surface the segmented child's own __run__ split: {labels:?}"
        );

        let (start, end) = union.time_range().unwrap();
        for run in ["0", "1"] {
            let r = union.query_range(
                &format!("histogram_mean(latency{{__run__=\"{run}\"}})"),
                start,
                end,
                1.0,
            );
            assert!(r.is_ok(), "run {run} must resolve through the union: {r:?}");
        }
        // The sibling counter, owned by the OTHER child, is unaffected.
        assert!(union
            .query_range("rate(cpu_cycles[2s])", start, end, 1.0)
            .is_ok());
    }

    #[test]
    fn per_name_dispatch_resolves_from_the_owning_child_only() {
        let a = counter_table("cpu_cycles", 5);
        let b = counter_table("cpu_softirq", 5);
        let union = UnionMetricsSource::new(vec![UnionChild::from(&a), UnionChild::from(&b)]);

        assert!(union.columns("cpu_cycles").unwrap().contains("cpu_cycles"));
        assert!(union
            .columns("cpu_softirq")
            .unwrap()
            .contains("cpu_softirq"));
        assert!(union.columns("not_a_real_metric").unwrap().is_empty());

        let (start, end) = union.time_range().unwrap();
        assert!(union
            .query_range("rate(cpu_cycles[2s])", start, end, 1.0)
            .is_ok());
        assert!(union
            .query_range("rate(cpu_softirq[2s])", start, end, 1.0)
            .is_ok());
    }

    #[test]
    fn catalog_and_time_range_are_unioned() {
        let a = counter_table("cpu_cycles", 5);
        let b = counter_table("cpu_softirq", 3);
        let union = UnionMetricsSource::new(vec![UnionChild::from(&a), UnionChild::from(&b)]);

        let mut names = union.counter_names();
        names.sort();
        assert_eq!(
            names,
            vec!["cpu_cycles".to_string(), "cpu_softirq".to_string()]
        );

        // The union's time range spans the WIDER child (5 rows), even though
        // it's asking about a name that only the NARROWER child (3 rows) owns
        // — time_range() is a source-level property, not per-metric.
        assert_eq!(union.time_range(), a.time_range());
    }

    #[test]
    fn a_cross_child_series_op_series_expression_matches_one_table_of_the_same_data() {
        // The whole point: `a / b` combining two metrics that live in
        // DIFFERENT children must answer exactly as it would if both had
        // always lived in one table together.
        let a = counter_table("cpu_cycles", 6);
        let b = counter_table("cpu_softirq", 6);
        let union = UnionMetricsSource::new(vec![UnionChild::from(&a), UnionChild::from(&b)]);

        let combined_bytes = two_counter_table_bytes("cpu_cycles", "cpu_softirq", 6);
        let combined = ParquetReader::open_bytes_with_pool(combined_bytes, pool()).unwrap();

        let (start, end) = combined.time_range().unwrap();
        assert_eq!(union.time_range(), combined.time_range());

        for expr in [
            "rate(cpu_cycles[2s]) + rate(cpu_softirq[2s])",
            "rate(cpu_cycles[3s]) / rate(cpu_softirq[3s])",
        ] {
            let ru = union.query_range(expr, start, end, 1.0).unwrap();
            let rc = combined.query_range(expr, start, end, 1.0).unwrap();
            assert_eq!(
                serde_json::to_value(&ru).unwrap(),
                serde_json::to_value(&rc).unwrap(),
                "cross-child union differs from one combined table for {expr}"
            );
        }
    }

    #[test]
    fn bands_are_preserved_per_child_after_union() {
        // Each child's own table-level/per-metric window still resolves a
        // rate() band after union — no fan-out/reconstruction step to lose
        // precision in.
        let a = counter_table("cpu_cycles", 6);
        let b = counter_table("cpu_softirq", 6);
        let union = UnionMetricsSource::new(vec![UnionChild::from(&a), UnionChild::from(&b)]);
        let (start, end) = union.time_range().unwrap();

        for metric in ["cpu_cycles", "cpu_softirq"] {
            let r = union
                .query_range(&format!("rate({metric}[3s])"), start, end, 1.0)
                .unwrap();
            let json = serde_json::to_value(&r).unwrap();
            let intervals = json["result"][0]["intervals"]
                .as_array()
                .unwrap_or_else(|| {
                    panic!("rate({metric}[..]) through the union must still carry bands: {json}")
                });
            assert!(
                intervals.iter().any(|iv| iv.is_array()),
                "{metric}: at least one point must carry a resolved [lo, hi] band: {json}"
            );
        }
    }

    #[test]
    fn a_name_absent_from_every_child_resolves_to_no_columns() {
        let a = counter_table("cpu_cycles", 3);
        let union = UnionMetricsSource::new(vec![UnionChild::from(&a)]);
        assert!(union.columns("nonexistent").unwrap().is_empty());
        assert!(union.query_range("nonexistent", 0.0, 10.0, 1.0).is_err());
    }

    #[test]
    fn a_segmented_child_composes_the_same_as_a_single_segment_child() {
        // `UnionChild::from(&SegmentedParquetReader)` must work identically
        // to the single-segment case — the union only needs a `DataSource`
        // handle, and a segmented table's splice already resolves one below
        // that handle.
        let bytes = counter_table_bytes("cpu_cycles", 4);
        let single = ParquetReader::open_bytes_with_pool(bytes.clone(), pool()).unwrap();
        let segmented =
            SegmentedParquetReader::open_bytes_with_pool(vec![bytes.clone()], pool()).unwrap();
        let other = counter_table("cpu_softirq", 4);

        let union_single =
            UnionMetricsSource::new(vec![UnionChild::from(&single), UnionChild::from(&other)]);
        let union_segmented =
            UnionMetricsSource::new(vec![UnionChild::from(&segmented), UnionChild::from(&other)]);

        let (start, end) = union_single.time_range().unwrap();
        assert_eq!(union_segmented.time_range(), union_single.time_range());
        let expr = "rate(cpu_cycles[2s]) + rate(cpu_softirq[2s])";
        assert_eq!(
            serde_json::to_value(union_single.query_range(expr, start, end, 1.0).unwrap()).unwrap(),
            serde_json::to_value(union_segmented.query_range(expr, start, end, 1.0).unwrap())
                .unwrap(),
        );
    }

    /// A union's sample timestamps are its children's, ascending, each
    /// instant once: the two tables share seconds 1..=5 and only `b` was
    /// read at 6..=8.
    #[test]
    fn sample_timestamps_are_the_childrens_union() {
        let a = counter_table("a", 5);
        let b = counter_table("b", 8);
        let union = UnionMetricsSource::try_new(vec![(&a).into(), (&b).into()]).unwrap();
        let want: Vec<u64> = (1..=8).map(|i| i * 1_000_000_000).collect();
        assert_eq!(union.sample_timestamps(), want);
        let union = UnionMetricsSource::try_new(vec![(&b).into(), (&a).into()]).unwrap();
        assert_eq!(union.sample_timestamps(), want, "in either child order");
    }
}
