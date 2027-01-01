//! A source that also lists names it holds no series of ([`Listed`]).

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use crate::histogram_stream::HistogramStream;
use crate::labels::Labels;
use crate::types::{CounterStream, Counters, Gauges};
use crate::DataSource;

/// The names of each kind a [`Listed`] adds to its source's.
#[derive(Clone, Debug, Default)]
pub(crate) struct Names {
    pub(crate) counters: Vec<String>,
    pub(crate) gauges: Vec<String>,
    pub(crate) histograms: Vec<String>,
    pub(crate) gauge_histograms: Vec<String>,
}

impl Names {
    pub(crate) fn is_empty(&self) -> bool {
        self.counters.is_empty()
            && self.gauges.is_empty()
            && self.histograms.is_empty()
            && self.gauge_histograms.is_empty()
    }
}

/// `inner`, whose `*_names()` also list `names`. Every other method is
/// `inner`'s, so a read of a listed name `inner` does not hold finds no
/// series, and `nothing_read` answers it as empty, not `MetricNotFound`. A
/// name listed only as another kind gets that kind's error (`x is a
/// counter`).
///
/// On an archive, a name some recording holds but no recording the query
/// reaches holds is listed. It has no series in that query, as in
/// Prometheus, so `sum(x) or vector(0)` is 0.
pub(crate) struct Listed {
    inner: Arc<dyn DataSource>,
    names: Arc<Names>,
}

impl Listed {
    pub(crate) fn new(inner: Arc<dyn DataSource>, names: Arc<Names>) -> Self {
        Self { inner, names }
    }
}

/// `names` with each of `extra` it does not already hold.
fn with(mut names: Vec<String>, extra: &[String]) -> Vec<String> {
    for n in extra {
        if !names.contains(n) {
            names.push(n.clone());
        }
    }
    names
}

impl DataSource for Listed {
    fn counters(
        &self,
        name: &str,
        filter: &Labels,
        start_ns: u64,
        end_ns: u64,
    ) -> Option<Counters> {
        self.inner.counters(name, filter, start_ns, end_ns)
    }
    fn counter_streams<'s>(
        &'s self,
        name: &str,
        filter: &Labels,
        start_ns: u64,
        end_ns: u64,
    ) -> Option<Vec<CounterStream<'s>>> {
        self.inner.counter_streams(name, filter, start_ns, end_ns)
    }
    fn resident_counter_streams(
        &self,
        name: &str,
        filter: &Labels,
        start_ns: u64,
        end_ns: u64,
    ) -> Option<Vec<CounterStream<'static>>> {
        self.inner
            .resident_counter_streams(name, filter, start_ns, end_ns)
    }
    fn counter_column_refs(&self) -> Vec<metriken_storage::CounterColumnRef> {
        self.inner.counter_column_refs()
    }
    fn counter_column(
        &self,
        at: &metriken_storage::ColumnPosition,
        start_ns: u64,
        end_ns: u64,
        selective: bool,
    ) -> Option<crate::types::ColumnChunk> {
        self.inner.counter_column(at, start_ns, end_ns, selective)
    }
    fn batch_columns(
        &self,
        cols: &[usize],
        start_ns: u64,
        end_ns: u64,
    ) -> Option<metriken_storage::parquet::BatchColumns> {
        self.inner.batch_columns(cols, start_ns, end_ns)
    }
    fn counter_scan(
        &self,
        name: &str,
        filter: &Labels,
        start_ns: u64,
        end_ns: u64,
    ) -> Option<crate::scan::CounterScan<'_>> {
        self.inner.counter_scan(name, filter, start_ns, end_ns)
    }
    fn gauges(&self, name: &str, filter: &Labels, start_ns: u64, end_ns: u64) -> Option<Gauges> {
        self.inner.gauges(name, filter, start_ns, end_ns)
    }
    fn histogram_stream(
        &self,
        name: &str,
        filter: &Labels,
        start_ns: u64,
        end_ns: u64,
    ) -> Option<HistogramStream> {
        self.inner.histogram_stream(name, filter, start_ns, end_ns)
    }
    fn gauge_histogram_stream(
        &self,
        name: &str,
        filter: &Labels,
        start_ns: u64,
        end_ns: u64,
    ) -> Option<HistogramStream> {
        self.inner
            .gauge_histogram_stream(name, filter, start_ns, end_ns)
    }
    fn gauge_histogram_interval(&self, name: &str) -> f64 {
        self.inner.gauge_histogram_interval(name)
    }
    fn gauge_histogram_parts(
        &self,
        name: &str,
        filter: &Labels,
        start_ns: u64,
        end_ns: u64,
    ) -> Option<Vec<(HistogramStream, f64)>> {
        self.inner
            .gauge_histogram_parts(name, filter, start_ns, end_ns)
    }
    fn interval(&self) -> f64 {
        self.inner.interval()
    }
    fn histogram_interval(&self, name: &str) -> f64 {
        self.inner.histogram_interval(name)
    }
    fn counter_interval(&self, name: &str) -> f64 {
        self.inner.counter_interval(name)
    }
    fn gauge_interval(&self, name: &str) -> f64 {
        self.inner.gauge_interval(name)
    }
    fn time_range(&self) -> Option<(u64, u64)> {
        self.inner.time_range()
    }
    fn counter_names(&self) -> Vec<String> {
        with(self.inner.counter_names(), &self.names.counters)
    }
    fn gauge_names(&self) -> Vec<String> {
        with(self.inner.gauge_names(), &self.names.gauges)
    }
    fn histogram_names(&self) -> Vec<String> {
        with(self.inner.histogram_names(), &self.names.histograms)
    }
    fn gauge_histogram_names(&self) -> Vec<String> {
        with(
            self.inner.gauge_histogram_names(),
            &self.names.gauge_histograms,
        )
    }
    fn counter_labels(&self, name: &str) -> Vec<BTreeMap<String, String>> {
        self.inner.counter_labels(name)
    }
    fn gauge_labels(&self, name: &str) -> Vec<BTreeMap<String, String>> {
        self.inner.gauge_labels(name)
    }
    fn histogram_labels(&self, name: &str) -> Vec<BTreeMap<String, String>> {
        self.inner.histogram_labels(name)
    }
    fn gauge_histogram_labels(&self, name: &str) -> Vec<BTreeMap<String, String>> {
        self.inner.gauge_histogram_labels(name)
    }
    fn duplicated_series(&self, name: &str) -> Vec<BTreeMap<String, String>> {
        self.inner.duplicated_series(name)
    }
    fn metric_units(&self, name: &str) -> Vec<Option<String>> {
        self.inner.metric_units(name)
    }
    fn file_metadata(&self) -> HashMap<String, String> {
        self.inner.file_metadata()
    }
    fn metadata_get(&self, key: &str) -> Option<String> {
        self.inner.metadata_get(key)
    }
    fn column_map(&self) -> HashMap<String, HashMap<Labels, String>> {
        self.inner.column_map()
    }
    fn sample_timestamps(&self) -> Vec<u64> {
        self.inner.sample_timestamps()
    }
    fn recording_label_keys(&self) -> Vec<String> {
        self.inner.recording_label_keys()
    }
    fn gauge_parts(
        &self,
        name: &str,
        filter: &Labels,
        start_ns: u64,
        end_ns: u64,
        step_ns: u64,
    ) -> Option<Vec<(Gauges, f64)>> {
        self.inner
            .gauge_parts(name, filter, start_ns, end_ns, step_ns)
    }
    fn columns_desc(&self) -> Vec<metriken_storage::parquet::ColDesc> {
        self.inner.columns_desc()
    }
    fn columns_desc_ref(&self) -> Option<&[metriken_storage::parquet::ColDesc]> {
        self.inner.columns_desc_ref()
    }
    fn column_count(&self) -> usize {
        self.inner.column_count()
    }
    fn resident_bytes(&self) -> usize {
        self.inner.resident_bytes()
    }
    fn series_count(&self) -> usize {
        self.inner.series_count()
    }
}
