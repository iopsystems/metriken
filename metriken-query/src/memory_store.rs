use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, RwLock};

use crate::labels::Labels;
use crate::memory::Memory;
use crate::promql::{QueryEngine, QueryError, QueryResult};
use crate::types::{Counter, Gauge, Histogram, HistogramSnapshot};
use crate::{DataSource, MetricsSource, QueryOptions};

use metriken_storage::memory_store::*;

// ─── Public entry point ───────────────────────────────────────────────────────

/// In-memory queryable metric store. Use this for live ingestion of snapshots
/// (e.g. polling a running rezolus agent).
///
/// Cheaply cloneable via `Arc`. All methods are thread-safe: multiple readers
/// may query concurrently and a single writer may ingest new snapshots.
#[derive(Clone)]
pub struct MemoryStore {
    state: Arc<MemoryStoreInner>,
}

impl MemoryStore {
    /// Create a builder for configuring and constructing a `MemoryStore`.
    pub fn builder() -> MemoryStoreBuilder {
        MemoryStoreBuilder::default()
    }

    /// Test helper: wrap a pre-built `MemoryStoreInner`.
    #[cfg(test)]
    pub(crate) fn from_inner(inner: Arc<MemoryStoreInner>) -> Self {
        Self { state: inner }
    }

    /// This store as a union child's data source.
    pub(crate) fn data_source(&self) -> Arc<dyn DataSource> {
        Arc::clone(&self.state) as Arc<dyn DataSource>
    }

    /// Add a whole counter series.
    ///
    /// For a caller that assembled series itself — a reader that split a
    /// table's columns by occupant, say — rather than one feeding snapshots
    /// through `ingest_snapshot`. `windows` are the per-sample acquisition
    /// windows `(begin_ns, end_ns)` that `rate()`/`irate()` turn into
    /// uncertainty bounds; a source that has them should pass them, since
    /// the engine cannot reconstruct them. `timestamps` must be ascending.
    /// A second series with the same name and labels is a second series;
    /// nothing is merged.
    pub fn insert_counter_series(
        &self,
        name: &str,
        labels: impl Into<Labels>,
        timestamps: Vec<u64>,
        values: Vec<u64>,
        windows: Option<Vec<(u64, u64)>>,
    ) -> Result<(), String> {
        check_series(
            name,
            timestamps.len(),
            values.len(),
            windows.as_ref().map(Vec::len),
        )?;
        self.state.memory.write().unwrap().push_counter_series(
            name,
            Counter {
                labels: labels.into(),
                timestamps,
                values: values.into(),
                windows,
            },
        );
        Ok(())
    }

    /// Add a whole gauge series. See [`insert_counter_series`](Self::insert_counter_series).
    pub fn insert_gauge_series(
        &self,
        name: &str,
        labels: impl Into<Labels>,
        timestamps: Vec<u64>,
        values: Vec<i64>,
        windows: Option<Vec<(u64, u64)>>,
    ) -> Result<(), String> {
        check_series(
            name,
            timestamps.len(),
            values.len(),
            windows.as_ref().map(Vec::len),
        )?;
        self.state.memory.write().unwrap().push_gauge_series(
            name,
            Gauge {
                labels: labels.into(),
                timestamps,
                values: values.into(),
                windows,
            },
        );
        Ok(())
    }

    /// Add a whole histogram series: one cumulative sparse snapshot per
    /// sample, all under one bucket configuration. See
    /// [`insert_counter_series`](Self::insert_counter_series).
    pub fn insert_histogram_series(
        &self,
        name: &str,
        labels: impl Into<Labels>,
        config: ::histogram::Config,
        timestamps: Vec<u64>,
        snapshots: Vec<HistogramSnapshot>,
    ) -> Result<(), String> {
        check_series(name, timestamps.len(), snapshots.len(), None)?;
        self.state.memory.write().unwrap().push_histogram_series(
            name,
            Histogram {
                labels: labels.into(),
                config,
                timestamps,
                snapshots,
            },
        );
        Ok(())
    }

    /// Add a whole gauge histogram series: each snapshot is the state at its
    /// timestamp (cumulative sparse, as a histogram's), read as it is by the
    /// histogram functions, never differenced. See
    /// [`insert_histogram_series`](Self::insert_histogram_series).
    pub fn insert_gauge_histogram_series(
        &self,
        name: &str,
        labels: impl Into<Labels>,
        config: ::histogram::Config,
        timestamps: Vec<u64>,
        snapshots: Vec<HistogramSnapshot>,
    ) -> Result<(), String> {
        check_series(name, timestamps.len(), snapshots.len(), None)?;
        self.state
            .memory
            .write()
            .unwrap()
            .push_gauge_histogram_series(
                name,
                Histogram {
                    labels: labels.into(),
                    config,
                    timestamps,
                    snapshots,
                },
            );
        Ok(())
    }

    /// Declare the row timestamps this store stands for, for a caller that
    /// assembled it from a table and knows its rows. Without this a store
    /// reports the union of its series' timestamps, which cannot include a
    /// row every series skipped.
    pub fn set_sample_timestamps(&self, timestamps: Vec<u64>) {
        self.state
            .memory
            .write()
            .unwrap()
            .set_sample_timestamps(timestamps);
    }

    /// Set or replace the display name.
    pub fn set_filename(&self, name: impl Into<String>) {
        *self.state.filename.write().unwrap() = Some(name.into());
    }

    /// Return the display name, if set.
    pub fn filename(&self) -> Option<String> {
        self.state.filename.read().unwrap().clone()
    }

    /// Set or replace the `source` metadata key.
    pub fn set_source(&self, source: impl Into<String>) {
        self.state
            .metadata
            .write()
            .unwrap()
            .insert("source".to_string(), source.into());
    }

    /// Set or replace the `version` metadata key.
    pub fn set_version(&self, version: impl Into<String>) {
        self.state
            .metadata
            .write()
            .unwrap()
            .insert("version".to_string(), version.into());
    }

    /// Set an arbitrary metadata key.
    pub fn set_metadata(&self, key: impl Into<String>, value: impl Into<String>) {
        self.state
            .metadata
            .write()
            .unwrap()
            .insert(key.into(), value.into());
    }

    /// Update the sampling interval (in milliseconds). Useful when the interval
    /// is discovered after construction (e.g. from an agent banner).
    pub fn set_sampling_interval_ms(&self, ms: u64) {
        self.state.memory.write().unwrap().set_interval_ms(ms);
    }

    fn engine(&self) -> QueryEngine {
        let source: Arc<dyn DataSource> = self.state.clone();
        QueryEngine::new(source)
    }

    // ─── Public query API ─────────────────────────────────────────────────────

    /// Execute a PromQL range query.
    pub fn query_range(
        &self,
        expr: &str,
        start: f64,
        end: f64,
        step: f64,
    ) -> Result<QueryResult, QueryError> {
        self.engine().query_range(expr, start, end, step)
    }

    /// Range query with explicit [`QueryOptions`] (e.g. a non-default
    /// [`crate::RateMode`]).
    pub fn query_range_opts(
        &self,
        expr: &str,
        start: f64,
        end: f64,
        step: f64,
        opts: &QueryOptions,
    ) -> Result<QueryResult, QueryError> {
        self.engine().query_range_opts(expr, start, end, step, opts)
    }

    /// Execute an instant PromQL query at a single timestamp.
    /// Uses the latest available timestamp when `time` is `None`.
    pub fn query(&self, expr: &str, time: Option<f64>) -> Result<QueryResult, QueryError> {
        self.engine().query(expr, time)
    }

    /// Resolve a PromQL query to the set of column names it touches,
    /// without reading any values.
    pub fn columns(&self, query: &str) -> Result<HashSet<String>, QueryError> {
        self.engine().columns(query)
    }

    /// Full time extent of the stored data in seconds, or `None` if empty.
    pub fn time_range(&self) -> Option<(f64, f64)> {
        self.state
            .memory
            .read()
            .unwrap()
            .time_range()
            .map(|(lo, hi)| (crate::time::secs(lo), crate::time::secs(hi)))
    }

    /// Full time extent of the stored data in nanoseconds, or `None` if empty.
    ///
    /// Prefer this over [`time_range()`](Self::time_range) when you need exact
    /// nanosecond timestamps without floating-point precision loss.
    pub fn time_range_ns(&self) -> Option<(u64, u64)> {
        self.state.memory.read().unwrap().time_range()
    }

    /// Sampling interval in seconds.
    pub fn interval(&self) -> f64 {
        self.state.memory.read().unwrap().interval()
    }

    /// Look up a single metadata value by key.
    pub fn metadata_get(&self, key: &str) -> Option<String> {
        self.state.metadata.read().unwrap().get(key).cloned()
    }

    /// Convenience: the `source` key from metadata. Returns an empty string if absent.
    pub fn source(&self) -> String {
        self.metadata_get("source").unwrap_or_default()
    }

    /// Convenience: the `version` key from metadata. Returns an empty string if absent.
    pub fn version(&self) -> String {
        self.metadata_get("version").unwrap_or_default()
    }

    /// Key-value metadata for this store.
    pub fn file_metadata(&self) -> HashMap<String, String> {
        self.state.metadata.read().unwrap().clone()
    }

    /// Names of all counter metrics (sorted, deduplicated).
    pub fn counter_names(&self) -> Vec<String> {
        self.state.memory.read().unwrap().counter_names()
    }

    /// Names of all gauge metrics (sorted, deduplicated).
    pub fn gauge_names(&self) -> Vec<String> {
        self.state.memory.read().unwrap().gauge_names()
    }

    /// Names of all histogram metrics (sorted, deduplicated).
    pub fn histogram_names(&self) -> Vec<String> {
        self.state.memory.read().unwrap().histogram_names()
    }

    /// All label combinations for the named counter metric. Empty if unknown.
    pub fn counter_labels(&self, name: &str) -> Vec<BTreeMap<String, String>> {
        self.state.memory.read().unwrap().counter_labels(name)
    }

    /// All label combinations for the named gauge metric. Empty if unknown.
    pub fn gauge_labels(&self, name: &str) -> Vec<BTreeMap<String, String>> {
        self.state.memory.read().unwrap().gauge_labels(name)
    }

    /// All label combinations for the named histogram metric. Empty if unknown.
    pub fn histogram_labels(&self, name: &str) -> Vec<BTreeMap<String, String>> {
        self.state.memory.read().unwrap().histogram_labels(name)
    }

    /// Samples ingest dropped because their time was before their series'
    /// last sample (a wall clock that stepped back): see
    /// [`ingest_snapshot`](Self::ingest_snapshot). The first is warned of.
    pub fn dropped_samples(&self) -> u64 {
        self.state.memory.read().unwrap().dropped_samples()
    }

    /// Samples ingest put in place of their series' last sample because they
    /// were at its time (a snapshot given twice, or a second value of one
    /// series in one snapshot).
    pub fn replaced_samples(&self) -> u64 {
        self.state.memory.read().unwrap().replaced_samples()
    }

    /// Names of all gauge histogram metrics (sorted, deduplicated).
    pub fn gauge_histogram_names(&self) -> Vec<String> {
        self.state.memory.read().unwrap().gauge_histogram_names()
    }

    /// All label combinations for the named gauge histogram metric. Empty if
    /// unknown.
    pub fn gauge_histogram_labels(&self, name: &str) -> Vec<BTreeMap<String, String>> {
        self.state
            .memory
            .read()
            .unwrap()
            .gauge_histogram_labels(name)
    }
}

// ─── Builder ──────────────────────────────────────────────────────────────────

/// Builder for [`MemoryStore`]. Sets metadata that's known at construction time.
#[derive(Default)]
pub struct MemoryStoreBuilder {
    source: Option<String>,
    version: Option<String>,
    sampling_interval_ms: Option<u64>,
    filename: Option<String>,
}

impl MemoryStoreBuilder {
    /// Set the `source` metadata key (e.g. `"rezolus"`).
    pub fn source(mut self, source: impl Into<String>) -> Self {
        self.source = Some(source.into());
        self
    }

    /// Set the `version` metadata key.
    pub fn version(mut self, version: impl Into<String>) -> Self {
        self.version = Some(version.into());
        self
    }

    /// Set the sampling interval in milliseconds. Defaults to 1000 ms.
    pub fn sampling_interval_ms(mut self, ms: u64) -> Self {
        self.sampling_interval_ms = Some(ms);
        self
    }

    /// Set the display name.
    pub fn filename(mut self, name: impl Into<String>) -> Self {
        self.filename = Some(name.into());
        self
    }

    /// Construct the [`MemoryStore`].
    pub fn build(self) -> MemoryStore {
        let interval_ms = self.sampling_interval_ms.unwrap_or(1000);
        let memory = Memory::new(interval_ms);
        let mut metadata: HashMap<String, String> = HashMap::new();
        if let Some(s) = self.source {
            metadata.insert("source".to_string(), s);
        }
        if let Some(v) = self.version {
            metadata.insert("version".to_string(), v);
        }
        MemoryStore {
            state: Arc::new(MemoryStoreInner {
                memory: RwLock::new(memory),
                metadata: RwLock::new(metadata),
                filename: RwLock::new(self.filename),
            }),
        }
    }
}

// ─── DataSource on inner ──────────────────────────────────────────────────────

/// Implement `DataSource` on the inner so `QueryEngine` can hold
/// `Arc<MemoryStoreInner>` directly, without an extra allocation.
/// A series' parallel vectors must agree in length, or a sample would carry
/// another sample's value. Said at insert, where the caller can act on it,
/// rather than as an index panic inside a query.
fn check_series(
    name: &str,
    timestamps: usize,
    values: usize,
    windows: Option<usize>,
) -> Result<(), String> {
    if timestamps != values {
        return Err(format!(
            "series {name}: {timestamps} timestamps but {values} values"
        ));
    }
    if let Some(w) = windows {
        if w != timestamps {
            return Err(format!(
                "series {name}: {timestamps} timestamps but {w} windows"
            ));
        }
    }
    Ok(())
}

impl MetricsSource for MemoryStore {
    /// The store's sampling interval for every name; the store has one table.
    fn counter_interval(&self, name: &str) -> f64 {
        metriken_storage::DataSource::counter_interval(&*self.state, name)
    }

    /// The selected counter's stored rows, with inclusive range bounds.
    fn counter_rows(
        &self,
        name: &str,
        filter: &metriken_storage::Labels,
        range: Option<(u64, u64)>,
    ) -> Result<Vec<crate::CounterRows>, QueryError> {
        crate::counter_rows::read(&*self.state, name, filter, range)
    }

    fn metric_unit(&self, name: &str) -> Option<String> {
        crate::one_unit(metriken_storage::DataSource::metric_units(
            &*self.state.memory.read().unwrap(),
            name,
        ))
    }

    fn query_range_opts(
        &self,
        expr: &str,
        start_s: f64,
        end_s: f64,
        step_s: f64,
        opts: &QueryOptions,
    ) -> Result<QueryResult, QueryError> {
        MemoryStore::query_range_opts(self, expr, start_s, end_s, step_s, opts)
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
        self.engine()
            .query_range_display_opts(expr, start_s, end_s, step_s, opts, qopts)
    }

    fn query(&self, expr: &str, time: Option<f64>) -> Result<QueryResult, QueryError> {
        MemoryStore::query(self, expr, time)
    }

    fn columns(&self, query: &str) -> Result<HashSet<String>, QueryError> {
        MemoryStore::columns(self, query)
    }

    fn time_range(&self) -> Option<(f64, f64)> {
        MemoryStore::time_range(self)
    }

    fn time_range_ns(&self) -> Option<(u64, u64)> {
        MemoryStore::time_range_ns(self)
    }

    fn interval(&self) -> f64 {
        MemoryStore::interval(self)
    }

    fn source(&self) -> String {
        MemoryStore::source(self)
    }

    fn version(&self) -> String {
        MemoryStore::version(self)
    }

    fn filename(&self) -> Option<String> {
        MemoryStore::filename(self)
    }

    fn metadata_get(&self, key: &str) -> Option<String> {
        MemoryStore::metadata_get(self, key)
    }

    fn file_metadata(&self) -> HashMap<String, String> {
        MemoryStore::file_metadata(self)
    }

    fn sample_timestamps(&self) -> Vec<u64> {
        DataSource::sample_timestamps(&*self.state)
    }

    fn counter_names(&self) -> Vec<String> {
        MemoryStore::counter_names(self)
    }

    fn gauge_names(&self) -> Vec<String> {
        MemoryStore::gauge_names(self)
    }

    fn histogram_names(&self) -> Vec<String> {
        MemoryStore::histogram_names(self)
    }

    fn counter_labels(&self, name: &str) -> Vec<BTreeMap<String, String>> {
        MemoryStore::counter_labels(self, name)
    }

    fn gauge_labels(&self, name: &str) -> Vec<BTreeMap<String, String>> {
        MemoryStore::gauge_labels(self, name)
    }

    fn histogram_labels(&self, name: &str) -> Vec<BTreeMap<String, String>> {
        MemoryStore::histogram_labels(self, name)
    }

    fn gauge_histogram_names(&self) -> Vec<String> {
        MemoryStore::gauge_histogram_names(self)
    }

    fn gauge_histogram_labels(&self, name: &str) -> Vec<BTreeMap<String, String>> {
        MemoryStore::gauge_histogram_labels(self, name)
    }
}

// ─── Ingest feature ──────────────────────────────────────────────────────────

#[cfg(feature = "ingest")]
impl MemoryStore {
    /// Ingest a single snapshot into the store, at the timestamp the snapshot
    /// carries. Each series stays in time order: a value at a series' last
    /// time replaces that value (a snapshot ingested twice; see
    /// [`replaced_samples`](Self::replaced_samples)), and one before it is
    /// dropped (a wall clock that stepped back; see
    /// [`dropped_samples`](Self::dropped_samples)). Every metric in one
    /// snapshot shares that timestamp, so they align by construction; this
    /// used to additionally round it to the store's nominal interval, which
    /// moved readings the producer had already timed exactly.
    ///
    /// Float counters and gauges (`Snapshot::float_counters`,
    /// `Snapshot::float_gauges`) are stored as counters and gauges with `f64`
    /// values.
    ///
    /// For histograms: a `HistogramSnapshot` is stored representing the
    /// cumulative (running) bucket counts. Quantile/rate computations are
    /// performed at query time against pairs of consecutive snapshots. A
    /// snapshot's gauge histograms (`Snapshot::gauge_histograms`) are stored
    /// as gauge histograms, whose snapshots are read one at a time.
    pub fn ingest_snapshot(&self, mut snapshot: metriken_model::Snapshot) {
        use crate::memory::extract_name_labels;

        let raw_ts = snapshot
            .systemtime()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock is earlier than 1970")
            .as_nanos() as u64;

        let mut memory = self.state.memory.write().unwrap();
        let ts = raw_ts;
        // Each kind's (name, labels) taken in this snapshot: a second value
        // of one replaces the first in its series, and the store records it
        // so a query refuses the series (`DataSource::duplicated_series`).
        // A float value counts with an integer one of its kind.
        let mut taken: [std::collections::HashSet<(String, Labels)>; 4] = Default::default();
        // Each series' `unit` storage key is recorded for `metric_unit`.
        let mut take = |memory: &mut crate::memory::Memory,
                        kind: usize,
                        name: &str,
                        labels: &Labels,
                        metadata: &HashMap<String, String>| {
            if !taken[kind].insert((name.to_string(), labels.clone())) {
                memory.mark_duplicated(name, labels);
            }
            memory.set_unit(name, labels, metadata.get("unit").map(String::as_str));
        };

        for counter in snapshot.counters() {
            let (name, labels) = extract_name_labels(&counter.metadata, &counter.name);
            take(&mut memory, 0, &name, &labels, &counter.metadata);
            memory.upsert_counter_sample(&name, labels, ts, counter.value);
        }

        for gauge in snapshot.gauges() {
            let (name, labels) = extract_name_labels(&gauge.metadata, &gauge.name);
            take(&mut memory, 1, &name, &labels, &gauge.metadata);
            memory.upsert_gauge_sample(&name, labels, ts, gauge.value);
        }

        for counter in snapshot.float_counters() {
            let (name, labels) = extract_name_labels(&counter.metadata, &counter.name);
            take(&mut memory, 0, &name, &labels, &counter.metadata);
            memory.upsert_float_counter_sample(&name, labels, ts, counter.value);
        }

        for gauge in snapshot.float_gauges() {
            let (name, labels) = extract_name_labels(&gauge.metadata, &gauge.name);
            take(&mut memory, 1, &name, &labels, &gauge.metadata);
            memory.upsert_float_gauge_sample(&name, labels, ts, gauge.value);
        }

        for histogram in snapshot.histograms() {
            let (name, labels) = extract_name_labels(&histogram.metadata, &histogram.name);
            take(&mut memory, 2, &name, &labels, &histogram.metadata);
            let config = histogram.value.config();
            let snap = histogram_to_snapshot(&histogram.value);
            let overflow = histogram.metadata.get(metriken_storage::OVERFLOW_KEY).zip(
                histogram
                    .metadata
                    .get(metriken_storage::OVERFLOW_BOUND_KEY)
                    .and_then(|b| b.parse::<f64>().ok()),
            );
            let scale = histogram
                .metadata
                .get(metriken_storage::SCALE_KEY)
                .and_then(|s| s.parse::<f64>().ok())
                .filter(|s| s.is_finite() && *s > 0.0)
                .unwrap_or(1.0);
            memory.upsert_histogram_sample(&name, labels.clone(), config, ts, snap);
            // A row the store dropped (its time before the series' last)
            // gets no link, which would otherwise name an overflow for a
            // row the series does not have.
            if memory.histogram_last_timestamp(&name, &labels) == Some(ts) {
                memory.set_histogram_scale(&name, labels.clone(), ts, scale);
                if let Some((counter, bound)) = overflow {
                    memory.set_histogram_overflow(&name, labels, ts, counter, bound);
                }
            }
        }

        for histogram in snapshot.gauge_histograms() {
            let (name, labels) = extract_name_labels(&histogram.metadata, &histogram.name);
            take(&mut memory, 3, &name, &labels, &histogram.metadata);
            let config = histogram.value.config();
            let snap = histogram_to_snapshot(&histogram.value);
            memory.upsert_gauge_histogram_sample(&name, labels, config, ts, snap);
        }
    }
}

#[cfg(feature = "ingest")]
fn histogram_to_snapshot(h: &::histogram::Histogram) -> crate::types::HistogramSnapshot {
    let mut index = Vec::new();
    let mut count = Vec::new();
    let mut running: u64 = 0;
    for (i, bucket) in h.iter().enumerate() {
        let c = bucket.count();
        if c > 0 {
            running = running.saturating_add(c);
            index.push(i as u32);
            count.push(running);
        }
    }
    crate::types::HistogramSnapshot { index, count }
}

// ─── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// A source without its own filtered listing filters its listing.
    #[test]
    fn a_filtered_listing_filters_the_listing() {
        let store = MemoryStore::builder().build();
        for cpu in ["0", "1", "2"] {
            store
                .insert_gauge_series("g", &[("cpu", cpu)][..], vec![1], vec![1], None)
                .unwrap();
        }
        let filter = crate::selector_filter(r#"{cpu!~"0|2"}"#).unwrap();
        let listed = store.gauge_labels_matching("g", &filter);
        assert_eq!(
            listed,
            vec![std::collections::BTreeMap::from([(
                "cpu".to_string(),
                "1".to_string()
            )])]
        );
        let values = store.label_values_matching(
            "g",
            "cpu",
            &crate::selector_filter(r#"{cpu=~"1|2"}"#).unwrap(),
        );
        assert_eq!(values.len(), 2);
    }

    #[test]
    fn test_memory_store_builder_sets_metadata() {
        let store = MemoryStore::builder()
            .source("test-source")
            .version("1.0")
            .sampling_interval_ms(500)
            .build();
        assert_eq!(store.source(), "test-source");
        assert_eq!(store.version(), "1.0");
        assert_eq!(store.interval(), 0.5);
    }

    #[test]
    fn test_memory_store_set_metadata_after_build() {
        let store = MemoryStore::builder().build();
        store.set_source("rezolus");
        store.set_version("2.0");
        store.set_metadata("hostname", "host1");
        assert_eq!(store.source(), "rezolus");
        assert_eq!(store.version(), "2.0");
        let fm = store.file_metadata();
        assert_eq!(fm.get("hostname").map(String::as_str), Some("host1"));
    }

    #[test]
    fn test_memory_store_empty_returns_metric_not_found() {
        let store = MemoryStore::builder().build();
        let result = store.query_range("rate(does_not_exist[5m])", 0.0, 100.0, 1.0);
        assert!(result.is_err());
    }

    #[test]
    fn test_memory_store_implements_metrics_source() {
        fn _assert_metrics_source<T: MetricsSource>(_: &T) {}
        fn _check(s: &MemoryStore) {
            _assert_metrics_source(s);
        }
    }

    #[test]
    fn test_memory_store_clone_shares_state() {
        let store1 = MemoryStore::builder().source("original").build();
        let store2 = store1.clone();
        store1.set_source("updated");
        // Both clones share the same Arc, so store2 sees the update.
        assert_eq!(store2.source(), "updated");
    }

    #[test]
    fn test_memory_store_set_sampling_interval_ms() {
        let store = MemoryStore::builder().sampling_interval_ms(1000).build();
        assert_eq!(store.interval(), 1.0);
        store.set_sampling_interval_ms(250);
        assert_eq!(store.interval(), 0.25);
    }

    #[test]
    fn test_memory_store_empty_time_range_is_none() {
        let store = MemoryStore::builder().build();
        assert!(store.time_range().is_none());
    }

    #[test]
    fn test_memory_store_default_interval_is_one_second() {
        let store = MemoryStore::builder().build();
        assert_eq!(store.interval(), 1.0);
    }
}

#[cfg(test)]
#[cfg(feature = "ingest")]
mod ingest_tests {
    use std::collections::HashMap;
    use std::time::{Duration, SystemTime};

    fn make_counter_snap(
        ts: SystemTime,
        counter_name: &str,
        value: u64,
        labels: &[(&str, &str)],
    ) -> metriken_model::Snapshot {
        let mut metadata: HashMap<String, String> = labels
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        metadata.insert("metric".to_string(), counter_name.to_string());
        metriken_model::Snapshot::V2(metriken_model::SnapshotV2 {
            systemtime: ts,
            duration: Duration::from_secs(0),
            metadata: HashMap::new(),
            counters: vec![metriken_model::Counter::new(
                counter_name.to_string(),
                value,
                metadata,
            )],
            gauges: vec![],
            histograms: vec![],
            gauge_histograms: Vec::new(),
        })
    }

    /// The live path and the recorded path must agree on which keys are
    /// labels. They did not: a histogram ingested from a snapshot kept
    /// `grouping_power` and `max_value_power` as labels, while the same
    /// histogram read from parquet had them stripped, so a recording carried
    /// two extra labels per histogram series when viewed live. Both loaders
    /// now go through `Labels::from_metadata`; this pins the live side.
    #[test]
    fn ingest_does_not_turn_histogram_configuration_into_labels() {
        let store = crate::MemoryStore::builder()
            .sampling_interval_ms(1000)
            .build();
        let mut metadata: HashMap<String, String> = HashMap::new();
        metadata.insert("metric".to_string(), "latency".to_string());
        metadata.insert("metric_type".to_string(), "histogram".to_string());
        metadata.insert("unit".to_string(), "nanoseconds".to_string());
        metadata.insert("grouping_power".to_string(), "7".to_string());
        metadata.insert("max_value_power".to_string(), "64".to_string());
        metadata.insert("scale".to_string(), "10".to_string());
        metadata.insert("op".to_string(), "read".to_string());
        let mut h = ::histogram::Histogram::new(7, 64).unwrap();
        h.increment(1_000).unwrap();
        let snap = metriken_model::Snapshot::V2(metriken_model::SnapshotV2 {
            systemtime: SystemTime::UNIX_EPOCH + Duration::from_secs(1000),
            duration: Duration::from_secs(0),
            metadata: HashMap::new(),
            counters: vec![],
            gauges: vec![],
            histograms: vec![metriken_model::Histogram::new(
                "latency".to_string(),
                h,
                metadata,
            )],
            gauge_histograms: Vec::new(),
        });
        store.ingest_snapshot(snap);

        let labels = store.histogram_labels("latency");
        assert_eq!(labels.len(), 1);
        let only: Vec<(&str, &str)> = labels[0]
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        assert_eq!(
            only,
            vec![("op", "read")],
            "storage keys must not survive as labels: {:?}",
            labels[0]
        );
    }

    /// A histogram row the store drops (its time before the series' last)
    /// does not replace the link of the row already at that time.
    #[test]
    fn a_dropped_histogram_row_leaves_the_kept_rows_link() {
        let store = crate::MemoryStore::builder()
            .sampling_interval_ms(1000)
            .build();
        let snap = |secs: u64, bound: &str| {
            let metadata: HashMap<String, String> = [
                ("metric", "lat"),
                ("grouping_power", "7"),
                ("max_value_power", "64"),
                (metriken_storage::OVERFLOW_KEY, "lat_overflow"),
                (metriken_storage::OVERFLOW_BOUND_KEY, bound),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
            let mut h = ::histogram::Histogram::new(7, 64).unwrap();
            h.increment(1_000).unwrap();
            metriken_model::Snapshot::V2(metriken_model::SnapshotV2 {
                systemtime: SystemTime::UNIX_EPOCH + Duration::from_secs(secs),
                duration: Duration::from_secs(0),
                metadata: HashMap::new(),
                counters: vec![metriken_model::Counter::new(
                    "lat_overflow".to_string(),
                    secs,
                    [("metric".to_string(), "lat_overflow".to_string())].into(),
                )],
                gauges: vec![],
                histograms: vec![metriken_model::Histogram::new(
                    "lat".to_string(),
                    h,
                    metadata,
                )],
                gauge_histograms: Vec::new(),
            })
        };
        store.ingest_snapshot(snap(1000, "100"));
        store.ingest_snapshot(snap(1001, "100"));
        // A clock stepped back to 1000 s: dropped, with its link.
        store.ingest_snapshot(snap(1000, "999"));
        let memory = store.state.memory.read().unwrap();
        // The histogram row and its overflow counter's sample.
        assert_eq!(memory.dropped_samples(), 2);
        let stream = crate::DataSource::histogram_stream(
            &*memory,
            "lat",
            &crate::labels::Labels::default(),
            0,
            u64::MAX,
        )
        .unwrap();
        let bounds: Vec<(u64, Option<f64>)> = stream
            .rows
            .map(|r| (r.timestamp / 1_000_000_000, r.overflow.map(|o| o.bound)))
            .collect();
        assert_eq!(bounds, [(1000, Some(100.0)), (1001, Some(100.0))]);
    }

    #[test]
    fn test_ingest_counter_basic() {
        let store = crate::MemoryStore::builder()
            .sampling_interval_ms(1000)
            .build();
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1000);
        let t1 = SystemTime::UNIX_EPOCH + Duration::from_secs(1001);
        let s0 = make_counter_snap(t0, "cpu_cycles", 100, &[("cpu", "0")]);
        let s1 = make_counter_snap(t1, "cpu_cycles", 200, &[("cpu", "0")]);
        store.ingest_snapshot(s0);
        store.ingest_snapshot(s1);

        assert!(store.counter_names().contains(&"cpu_cycles".to_string()));
        let labels = store.counter_labels("cpu_cycles");
        assert_eq!(labels.len(), 1);
        assert_eq!(labels[0].get("cpu").map(String::as_str), Some("0"));

        // Time range covers both samples in seconds
        let (lo, hi) = store.time_range().unwrap();
        assert!((lo - 1000.0).abs() < 0.01);
        assert!((hi - 1001.0).abs() < 0.01);
    }

    #[test]
    fn test_ingest_two_series_different_labels() {
        let store = crate::MemoryStore::builder()
            .sampling_interval_ms(1000)
            .build();
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1000);
        let s0 = make_counter_snap(t0, "cpu_cycles", 100, &[("cpu", "0")]);
        let s1 = make_counter_snap(t0, "cpu_cycles", 200, &[("cpu", "1")]);
        store.ingest_snapshot(s0);
        store.ingest_snapshot(s1);

        let labels = store.counter_labels("cpu_cycles");
        assert_eq!(labels.len(), 2);
    }

    fn make_gauge_snap(ts: SystemTime, name: &str, value: i64) -> metriken_model::Snapshot {
        let mut metadata: HashMap<String, String> = HashMap::new();
        metadata.insert("metric".to_string(), name.to_string());
        metriken_model::Snapshot::V2(metriken_model::SnapshotV2 {
            systemtime: ts,
            duration: Duration::from_secs(0),
            metadata: HashMap::new(),
            counters: vec![],
            gauges: vec![metriken_model::Gauge::new(
                name.to_string(),
                value,
                metadata,
            )],
            histograms: vec![],
            gauge_histograms: Vec::new(),
        })
    }

    // Ingest a gauge with `n` 1s samples that are flat at `base` except for a
    // single spike to `spike` in the middle.
    fn store_with_spiky_gauge(n: u64, base: i64, spike: i64) -> (crate::MemoryStore, u64, u64) {
        let store = crate::MemoryStore::builder()
            .sampling_interval_ms(1000)
            .build();
        let start = 1000;
        for i in 0..n {
            let ts = SystemTime::UNIX_EPOCH + Duration::from_secs(start + i);
            let v = if i == n / 2 { spike } else { base };
            store.ingest_snapshot(make_gauge_snap(ts, "load", v));
        }
        let _ = store.interval();
        (store, start, start + n - 1)
    }

    #[test]
    fn query_range_display_decimates_matrix_and_preserves_spike() {
        use crate::{DisplayOptions, DisplayResult, MetricsSource, Reducer};
        let (store, lo, hi) = store_with_spiky_gauge(200, 10, 1000);

        let opts = DisplayOptions {
            budget: 10,
            ..Default::default()
        };
        let result = store
            .query_range_display("load", lo as f64, hi as f64, 1.0, &opts)
            .unwrap();

        match result {
            DisplayResult::Series { result, budget, .. } => {
                assert_eq!(budget, 10);
                assert_eq!(result.len(), 1, "one series");
                let s = &result[0];
                assert!(
                    s.points.len() <= 10,
                    "bounded by budget: {}",
                    s.points.len()
                );
                assert_eq!(s.raw_points, 200, "raw sample count recorded");
                assert!(s.decimated, "200 samples -> 10 budget is a downsample");
                assert_eq!(s.native_interval, 1.0);
                assert_eq!(s.reducer, Reducer::Boxplot);
                assert_eq!(s.band, [0.25, 0.75], "default inner band is IQR");
                let max_max = s.points.iter().map(|p| p.max).fold(f64::MIN, f64::max);
                assert_eq!(max_max, 1000.0, "spike survives in max");
                // The spike (1 in 200) never moves a bucket median off baseline.
                for p in &s.points {
                    assert_eq!(p.median, 10.0, "median robust to the spike");
                    assert!(p.min <= p.lo && p.lo <= p.median);
                    assert!(p.median <= p.hi && p.hi <= p.max);
                }
            }
            other => panic!("expected Series, got {other:?}"),
        }
    }

    #[test]
    fn query_range_display_is_identity_when_under_budget() {
        use crate::{DisplayOptions, DisplayResult, MetricsSource};
        let (store, lo, hi) = store_with_spiky_gauge(50, 10, 1000);

        let opts = DisplayOptions {
            budget: 5000,
            ..Default::default()
        };
        let result = store
            .query_range_display("load", lo as f64, hi as f64, 1.0, &opts)
            .unwrap();

        match result {
            DisplayResult::Series { result, .. } => {
                let s = &result[0];
                assert!(
                    !s.decimated,
                    "50 samples under a 5000 budget is not decimated"
                );
                assert_eq!(s.points.len() as u64, s.raw_points);
                for p in &s.points {
                    // Identity: the boxplot of a single sample collapses.
                    assert_eq!((p.min, p.lo, p.median, p.hi, p.max), {
                        let v = p.median;
                        (v, v, v, v, v)
                    });
                }
            }
            other => panic!("expected Series, got {other:?}"),
        }
    }

    /// A display range that fits its budget at its step comes back point by
    /// point through the engine, at steps under a second on epoch
    /// timestamps, for a gauge and for a rate.
    #[test]
    fn a_display_range_that_fits_keeps_every_point_at_epoch_timestamps() {
        use crate::{DisplayOptions, DisplayResult, MetricsSource};
        let opts = DisplayOptions {
            budget: 48,
            ..Default::default()
        };
        for step_ms in [1u64, 2, 100, 250, 3000] {
            for start_ms in [1_790_144_092_000u64, 1_790_144_092_007, 1_700_000_000_123] {
                let start_ms = start_ms / step_ms * step_ms;
                let store = crate::MemoryStore::builder()
                    .sampling_interval_ms(step_ms)
                    .build();
                for i in 0..40u64 {
                    let ts = SystemTime::UNIX_EPOCH + Duration::from_millis(start_ms + i * step_ms);
                    store.ingest_snapshot(make_gauge_snap(ts, "load", i as i64));
                    store.ingest_snapshot(make_counter_snap(ts, "ops", i * i, &[]));
                }
                let lo = start_ms as f64 / 1e3;
                let hi = (start_ms + 39 * step_ms) as f64 / 1e3;
                for q in ["load", "rate(ops[1m])"] {
                    let r = store
                        .query_range_display(q, lo, hi, step_ms as f64 / 1e3, &opts)
                        .unwrap();
                    let DisplayResult::Series { result, .. } = r else {
                        panic!("{q}: series");
                    };
                    for s in &result {
                        assert!(
                            !s.decimated && s.points.len() as u64 == s.raw_points,
                            "{q} step {step_ms} ms start {start_ms}: {} points of {}",
                            s.points.len(),
                            s.raw_points
                        );
                    }
                }
            }
        }
    }

    /// Points denser than the step, as raw rate mode gives them, are
    /// bucketed finer than the step when the budget allows.
    #[test]
    fn points_denser_than_the_step_use_the_budget() {
        use crate::{DisplayOptions, DisplayResult, MetricsSource, QueryOptions, RateMode};
        let store = crate::MemoryStore::builder()
            .sampling_interval_ms(1000)
            .build();
        for i in 0..3600u64 {
            let ts = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000 + i);
            store.ingest_snapshot(make_counter_snap(ts, "ops", i * 3, &[]));
        }
        let opts = DisplayOptions {
            budget: 1000,
            ..Default::default()
        };
        let r = store
            .query_range_display_opts(
                "rate(ops[1m])",
                1_000_000.0,
                1_003_599.0,
                60.0,
                &opts,
                &QueryOptions::with_rate_mode(RateMode::Raw),
            )
            .unwrap();
        let DisplayResult::Series { result, .. } = r else {
            panic!("series");
        };
        let n = result[0].points.len();
        assert!((600..=1001).contains(&n), "{n} points");
    }
}

#[cfg(test)]
mod series_tests {
    use crate::{MetricsSource, QueryResult};

    const S: u64 = 1_000_000_000;

    fn matrix(r: Result<QueryResult, crate::QueryError>) -> Vec<crate::MatrixSample> {
        match r.expect("query resolves") {
            QueryResult::Matrix { result, .. } => result,
            other => panic!("expected a matrix, got {other:?}"),
        }
    }

    /// The point of the series API: windows reach the engine. A counter
    /// series inserted with acquisition windows yields `rate()` bounds; the
    /// same series without them yields none. The ingest path could never do
    /// this, and a reader that assembles series itself must not lose it.
    #[test]
    fn windows_on_an_inserted_series_become_rate_bounds() {
        let with = crate::MemoryStore::builder()
            .sampling_interval_ms(1000)
            .build();
        let without = crate::MemoryStore::builder()
            .sampling_interval_ms(1000)
            .build();
        let ts: Vec<u64> = (0..6).map(|i| 1000 * S + i * S).collect();
        let values: Vec<u64> = (0..6).map(|i| i * 10).collect();
        // Each read took 10 ms, ending at its timestamp.
        let windows: Vec<(u64, u64)> = ts.iter().map(|t| (t - 10_000_000, *t)).collect();
        with.insert_counter_series(
            "ops",
            [("cpu", "0")],
            ts.clone(),
            values.clone(),
            Some(windows),
        )
        .unwrap();
        without
            .insert_counter_series("ops", [("cpu", "0")], ts, values, None)
            .unwrap();

        let q =
            |s: &crate::MemoryStore| matrix(s.query_range("rate(ops[2s])", 1001.0, 1005.0, 1.0));
        let banded = q(&with);
        let bare = q(&without);
        assert_eq!(banded.len(), 1);
        assert!(!banded[0].values.is_empty());
        assert!(
            banded[0].intervals.as_ref().is_some_and(|b| !b.is_empty()),
            "windows must surface as bounds: {:?}",
            banded[0].intervals
        );
        assert!(bare[0].intervals.is_none(), "no windows, no bounds");
        // And the values themselves agree: 10/s either way.
        for (_, v) in &banded[0].values {
            assert!((v - 10.0).abs() < 1e-6, "{v}");
        }
    }

    /// Two series with identical visible labels and different `__uid__`s are
    /// two series — the reader's PID-reuse split — and `without` folds them.
    #[test]
    fn series_that_differ_only_by_an_internal_label_stay_distinct() {
        let store = crate::MemoryStore::builder()
            .sampling_interval_ms(1000)
            .build();
        let ts: Vec<u64> = (0..4).map(|i| 1000 * S + i * S).collect();
        let a: std::collections::BTreeMap<String, String> = [("comm", "redis"), ("__uid__", "a")]
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect();
        let b: std::collections::BTreeMap<String, String> = [("comm", "redis"), ("__uid__", "b")]
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect();
        store
            .insert_gauge_series("rss", a, ts.clone(), vec![1, 1, 1, 1], None)
            .unwrap();
        store
            .insert_gauge_series("rss", b, ts, vec![2, 2, 2, 2], None)
            .unwrap();

        assert_eq!(store.gauge_labels("rss").len(), 2);
        let both = matrix(store.query_range("rss", 1000.0, 1003.0, 1.0));
        assert_eq!(both.len(), 2, "two occupants, two series");
        let summed = matrix(store.query_range("sum without (__uid__) (rss)", 1000.0, 1003.0, 1.0));
        assert_eq!(summed.len(), 1);
        assert!(summed[0]
            .values
            .iter()
            .all(|(_, v)| (*v - 3.0).abs() < 1e-9));
    }

    /// A store assembled from a table declares its rows; one fed sample by
    /// sample reports the union of what it holds. A row every series skipped
    /// exists only in the declaration.
    #[test]
    fn sample_timestamps_are_declared_or_derived() {
        let store = crate::MemoryStore::builder()
            .sampling_interval_ms(1000)
            .build();
        store
            .insert_counter_series("a", [("k", "1")], vec![S, 3 * S], vec![0, 1], None)
            .unwrap();
        store
            .insert_counter_series("b", [("k", "1")], vec![2 * S, 3 * S], vec![0, 1], None)
            .unwrap();
        assert_eq!(
            store.sample_timestamps(),
            vec![S, 2 * S, 3 * S],
            "derived: the union"
        );
        store.set_sample_timestamps(vec![S, 2 * S, 3 * S, 4 * S]);
        assert_eq!(
            store.sample_timestamps().len(),
            4,
            "declared: the table's rows"
        );
    }

    /// Parallel vectors of unequal length are refused at insert, where the
    /// caller can act on it, not as an index panic inside a query.
    #[test]
    fn a_ragged_series_is_refused() {
        let store = crate::MemoryStore::builder().build();
        let err = store
            .insert_counter_series("x", [("k", "1")], vec![1, 2, 3], vec![1, 2], None)
            .expect_err("values short");
        assert!(
            err.contains("x") && err.contains("3") && err.contains("2"),
            "{err}"
        );
        let err = store
            .insert_gauge_series("y", (), vec![1, 2], vec![1, 2], Some(vec![(0, 1)]))
            .expect_err("windows short");
        assert!(err.contains("windows"), "{err}");
        assert!(
            store.counter_names().is_empty() && store.gauge_names().is_empty(),
            "nothing landed"
        );
    }

    /// An assembled store sits beside other children in a union and answers
    /// for its names.
    #[test]
    fn a_memory_store_composes_as_a_union_child() {
        let a = crate::MemoryStore::builder()
            .sampling_interval_ms(1000)
            .build();
        let b = crate::MemoryStore::builder()
            .sampling_interval_ms(1000)
            .build();
        let ts: Vec<u64> = (0..3).map(|i| 1000 * S + i * S).collect();
        a.insert_counter_series("left", [("k", "1")], ts.clone(), vec![0, 1, 2], None)
            .unwrap();
        b.insert_gauge_series("right", [("k", "1")], ts, vec![5, 5, 5], None)
            .unwrap();
        let union = crate::UnionMetricsSource::try_new(vec![
            metriken_storage::UnionChild::from(&a),
            metriken_storage::UnionChild::from(&b),
        ])
        .expect("disjoint names");
        assert_eq!(union.counter_names(), vec!["left".to_string()]);
        assert_eq!(union.gauge_names(), vec!["right".to_string()]);
        let m = matrix(union.query_range("right", 1000.0, 1002.0, 1.0));
        assert_eq!(m.len(), 1);
    }

    /// A range that starts after it ends is empty: no panic on slicing a
    /// series from its start's row back to its end's, no point at the
    /// start for a gauge histogram, and no read from time 0 for an offset
    /// that moves the start past the last nanosecond.
    #[test]
    fn a_range_that_starts_after_it_ends_is_empty() {
        let store = crate::MemoryStore::builder()
            .sampling_interval_ms(1000)
            .build();
        let ts: Vec<u64> = (0..60).map(|i| 1_700_000_000 * S + i * S).collect();
        store
            .insert_gauge_series("g", [("k", "1")], ts.clone(), (0..60).collect(), None)
            .unwrap();
        store
            .insert_counter_series("c", [("k", "1")], ts.clone(), (0..60).collect(), None)
            .unwrap();
        let config = ::histogram::Config::new(0, 16).unwrap();
        let snapshot = metriken_storage::HistogramSnapshot {
            index: vec![1],
            count: vec![5],
        };
        store
            .insert_gauge_histogram_series("gh", [("k", "1")], config, ts, vec![snapshot; 60])
            .unwrap();
        let (start, end) = (1_700_000_060.0, 1_700_000_001.0);
        for q in [
            "g",
            "sum(g)",
            "rate(c[1m])",
            "rate(c[1s])",
            "irate(c[5s])",
            "max_over_time(g[1m])",
            "max_over_time(g[5s])",
            "deriv(g[5s])",
            "histogram_quantile(0.5, gh)",
            "histogram_count(gh)",
        ] {
            assert!(
                matrix(store.query_range(q, start, end, 1.0)).is_empty(),
                "{q}"
            );
            let display = store
                .query_range_display(q, start, end, 1.0, &crate::DisplayOptions::default())
                .expect(q);
            assert!(
                matches!(&display, crate::DisplayResult::Series { result, .. } if result.is_empty()),
                "{q}: {display:?}"
            );
        }
        // A negative offset moves the start past the last nanosecond.
        let q = "deriv(g[580y] offset -1y)";
        assert!(matrix(store.query_range(q, 1e12, 1.7e9, 1e6)).is_empty());
    }

    /// The check for a range that starts after it ends compares the bounds
    /// evaluated: the end is widened by 1 µs, as `f64` seconds are off by up
    /// to that, so a start less than that past the end keeps its point. A
    /// NaN end is time 0, before any start past it. Two bounds that
    /// saturate to one nanosecond (both past the last one, or both before
    /// time 0) are not reversed, and are evaluated as before the check.
    #[test]
    fn a_range_is_reversed_by_the_times_evaluated() {
        let store = crate::MemoryStore::builder()
            .sampling_interval_ms(1000)
            .build();
        let ts: Vec<u64> = (0..60).map(|i| 1_700_000_000 * S + i * S).collect();
        store
            .insert_gauge_series("g", [("k", "1")], ts.clone(), (0..60).collect(), None)
            .unwrap();
        let config = ::histogram::Config::new(0, 16).unwrap();
        let snapshot = metriken_storage::HistogramSnapshot {
            index: vec![1],
            count: vec![5],
        };
        store
            .insert_gauge_histogram_series("gh", [("k", "1")], config, ts, vec![snapshot; 60])
            .unwrap();
        let points = |q: &str, start: f64, end: f64| -> Vec<(f64, f64)> {
            matrix(store.query_range(q, start, end, 1.0))
                .into_iter()
                .flat_map(|m| m.values)
                .collect()
        };
        assert_eq!(
            points("g", 1_700_000_030.000_000_5, 1_700_000_030.0),
            [(1_700_000_030.000_000_5, 30.0)]
        );
        assert!(points("g", 1_700_000_030.000_002, 1_700_000_030.0).is_empty());
        for q in ["g", "histogram_count(gh)", "histogram_quantile(0.5, gh)"] {
            assert!(points(q, 1_700_000_030.0, f64::NAN).is_empty(), "{q}");
        }
        assert_eq!(
            points("time()", 2e12, 1e12),
            [(u64::MAX as f64 / 1e9, u64::MAX as f64 / 1e9)]
        );
        assert_eq!(points("time()", -1.0, -5.0), [(0.0, 0.0)]);
    }

    /// A histogram series inserted whole is queryable like an ingested one.
    #[test]
    fn a_histogram_series_inserted_whole_is_queryable() {
        let store = crate::MemoryStore::builder()
            .sampling_interval_ms(1000)
            .build();
        let config = ::histogram::Config::new(7, 64).unwrap();
        let mut h = ::histogram::Histogram::with_config(&config);
        let mut snapshots = Vec::new();
        let mut ts = Vec::new();
        for i in 0..4u64 {
            h.increment(1_000 * (i + 1)).unwrap();
            snapshots.push(super::histogram_to_snapshot(&h));
            ts.push(1000 * S + i * S);
        }
        store
            .insert_histogram_series("latency", [("op", "read")], config, ts, snapshots)
            .unwrap();
        assert_eq!(store.histogram_names(), vec!["latency".to_string()]);
        assert_eq!(store.histogram_labels("latency").len(), 1);
        let m = matrix(store.query_range("histogram_mean(latency)", 1001.0, 1003.0, 1.0));
        assert!(!m.is_empty() && !m[0].values.is_empty(), "{m:?}");
    }
}
