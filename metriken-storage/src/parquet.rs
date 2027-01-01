// Several nested `Result<Result<…>, _>` types arise naturally from
// `catch_unwind` wrapping fallible decode functions; flattening them through
// type aliases is more confusing than the inline form.
#![allow(clippy::type_complexity)]

use std::collections::HashMap;
use std::error::Error;
use std::fs::File;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use arrow::array::{Float64Array, Int64Array, ListArray, UInt64Array};
use arrow::datatypes::DataType;
use bytes::Bytes;
use parquet::arrow::arrow_reader::{
    ArrowReaderMetadata, ArrowReaderOptions, ParquetRecordBatchReaderBuilder, RowSelection,
    RowSelector,
};
use parquet::arrow::ProjectionMask;
use parquet::file::metadata::RowGroupMetaData;
use parquet::file::statistics::Statistics;

use crate::buffer_pool::{content_source_id, next_source_id, BufferPool, CacheKey};
use crate::histogram_stream::{
    HistKind, HistogramRow, HistogramStream, HistogramStreamMeta, Overflow,
};
use crate::labeled;
use crate::labels::Labels;

use crate::types::{
    Counter, CounterValues, Counters, Gauge, GaugeValues, Gauges, HistogramSnapshot,
};
use crate::DataSource;

/// An already-open source handed to `metriken_query::ParquetBuilder::source_labeled`.
///
/// `metriken-query` builds one from its readers (`From<&ParquetReader>`,
/// `From<&SegmentedParquetReader>`, `From<&MemoryStore>`), which borrow an
/// `Arc` rather than consume the reader, and [`lazy`](Self::lazy) builds one
/// that opens on first use.
pub struct CompositionSource(Arc<dyn DataSource>);

impl CompositionSource {
    /// A composition entry over `source`.
    pub fn from_source(source: Arc<dyn DataSource>) -> Self {
        CompositionSource(source)
    }

    /// The source this entry composes.
    pub fn into_source(self) -> Arc<dyn DataSource> {
        self.0
    }
}

// ─── Multi-file source ────────────────────────────────────────────────────────

/// Several sources presented as one, each contributing its series under its
/// own injected labels. A series that carries a key its child's labels add
/// keeps its own value under `exported_<key>`, as an archive recording's
/// series do ([`labeled`]).
///
/// Children are `Arc<dyn DataSource>`, not `Arc<ParquetSource>`: a `.rez`
/// table is a segmented source whenever its writer sealed more than once, and
/// composing those alongside plain files is what a job-spanning query needs.
pub struct MultiParquetSource {
    pub files: Vec<(Arc<dyn DataSource>, Labels)>,
}

impl DataSource for MultiParquetSource {
    // NOTE: Counter series are naively concatenated across files.
    // Same (metric, label) pairs in multiple files produce duplicate series.
    // Label injection via file_labeled() enables filtering on injected keys.
    fn counters(
        &self,
        name: &str,
        filter: &Labels,
        start_ns: u64,
        end_ns: u64,
    ) -> Option<Counters> {
        let series: Vec<Counter> = self
            .files
            .iter()
            .filter_map(|(pf, extra)| {
                let pq_filter = labeled::translate_filter(extra, filter)?;
                let counters = pf.counters(name, &pq_filter, start_ns, end_ns)?;
                Some((counters.series, extra.clone()))
            })
            .flat_map(|(series, extra)| {
                series.into_iter().filter_map(move |mut c| {
                    labeled::add_labels(&mut c.labels, &extra);
                    labeled::keeps(&c.labels, &extra, filter).then_some(c)
                })
            })
            .collect();
        if series.is_empty() {
            None
        } else {
            Some(Counters { series })
        }
    }

    /// Each child's streams under its injected labels, concatenated the way
    /// `counters` concatenates series. Without this a composed reader fell to
    /// the trait default and materialized every child's every series through
    /// `counters` before a rate could start — the whole table again, which
    /// the segmented reader's streams exist to avoid.
    fn counter_streams<'s>(
        &'s self,
        name: &str,
        filter: &Labels,
        start_ns: u64,
        end_ns: u64,
    ) -> Option<Vec<crate::CounterStream<'s>>> {
        let mut out: Vec<crate::CounterStream<'s>> = Vec::new();
        for (i, (pf, extra)) in self.files.iter().enumerate() {
            let Some(pq_filter) = labeled::translate_filter(extra, filter) else {
                continue;
            };
            let Some(streams) = pf.counter_streams(name, &pq_filter, start_ns, end_ns) else {
                continue;
            };
            let interval = pf.counter_interval(name);
            for mut stream in streams {
                // Which way the file's labels changed the series' own, then
                // which file: two of a file's series that its labels give
                // one label set stay apart.
                let id = labeled::add_labels_from(
                    &mut stream.labels,
                    extra,
                    labeled::Precedence::Recording,
                    stream.source,
                );
                stream.source = crate::types::child_id(id, i, self.files.len());
                stream.interval.get_or_insert(interval);
                if labeled::keeps(&stream.labels, extra, filter) {
                    out.push(stream);
                }
            }
        }
        if out.is_empty() {
            None
        } else {
            Some(out)
        }
    }

    /// Each child's, as [`counter_streams`](DataSource::counter_streams)
    /// gives them; `None` when a child's are not known.
    fn resident_counter_streams(
        &self,
        name: &str,
        filter: &Labels,
        start_ns: u64,
        end_ns: u64,
    ) -> Option<Vec<crate::CounterStream<'static>>> {
        let mut out = Vec::new();
        for (i, (pf, extra)) in self.files.iter().enumerate() {
            let Some(pq_filter) = labeled::translate_filter(extra, filter) else {
                continue;
            };
            let streams = pf.resident_counter_streams(name, &pq_filter, start_ns, end_ns)?;
            if streams.is_empty() {
                continue;
            }
            let interval = pf.counter_interval(name);
            for mut stream in streams {
                // Which way the file's labels changed the series' own, then
                // which file: two of a file's series that its labels give
                // one label set stay apart.
                let id = labeled::add_labels_from(
                    &mut stream.labels,
                    extra,
                    labeled::Precedence::Recording,
                    stream.source,
                );
                stream.source = crate::types::child_id(id, i, self.files.len());
                stream.interval.get_or_insert(interval);
                if labeled::keeps(&stream.labels, extra, filter) {
                    out.push(stream);
                }
            }
        }
        Some(out)
    }

    fn gauges(&self, name: &str, filter: &Labels, start_ns: u64, end_ns: u64) -> Option<Gauges> {
        let series: Vec<Gauge> = self
            .files
            .iter()
            .filter_map(|(pf, extra)| {
                let pq_filter = labeled::translate_filter(extra, filter)?;
                let gauges = pf.gauges(name, &pq_filter, start_ns, end_ns)?;
                Some((gauges.series, extra.clone()))
            })
            .flat_map(|(series, extra)| {
                series.into_iter().filter_map(move |mut g| {
                    labeled::add_labels(&mut g.labels, &extra);
                    labeled::keeps(&g.labels, &extra, filter).then_some(g)
                })
            })
            .collect();
        if series.is_empty() {
            None
        } else {
            Some(Gauges { series })
        }
    }

    fn histogram_stream(
        &self,
        name: &str,
        filter: &Labels,
        start_ns: u64,
        end_ns: u64,
    ) -> Option<HistogramStream> {
        self.merged_histogram_stream(filter, |pf, f| {
            pf.histogram_stream(name, f, start_ns, end_ns)
        })
    }

    fn gauge_histogram_stream(
        &self,
        name: &str,
        filter: &Labels,
        start_ns: u64,
        end_ns: u64,
    ) -> Option<HistogramStream> {
        self.merged_histogram_stream(filter, |pf, f| {
            pf.gauge_histogram_stream(name, f, start_ns, end_ns)
        })
    }

    /// Each child's parts, under its injected labels: a child keeps its own
    /// row interval, so a reader holds each file's rows for that file's
    /// interval rather than the longest file's.
    fn gauge_histogram_parts(
        &self,
        name: &str,
        filter: &Labels,
        start_ns: u64,
        end_ns: u64,
    ) -> Option<Vec<(HistogramStream, f64)>> {
        let mut out = Vec::new();
        for (pf, extra) in &self.files {
            let Some(pq_filter) = labeled::translate_filter(extra, filter) else {
                continue;
            };
            let Some(parts) = pf.gauge_histogram_parts(name, &pq_filter, start_ns, end_ns) else {
                continue;
            };
            for (stream, interval) in parts {
                if let Some(stream) = labeled::relabel_stream(stream, extra, filter) {
                    out.push((stream, interval));
                }
            }
        }
        if out.is_empty() {
            None
        } else {
            Some(out)
        }
    }

    fn file_metadata(&self) -> std::collections::HashMap<String, String> {
        let mut out = std::collections::HashMap::new();
        for (pf, _) in &self.files {
            out.extend(pf.file_metadata());
        }
        out
    }

    fn metadata_get(&self, key: &str) -> Option<String> {
        // Walk files; last value wins (matches file_metadata() merge semantics).
        let mut last: Option<String> = None;
        for (pf, _) in &self.files {
            if let Some(v) = pf.metadata_get(key) {
                last = Some(v);
            }
        }
        last
    }

    /// The shortest of the files' intervals, or 1.0 with no files.
    fn interval(&self) -> f64 {
        self.files
            .iter()
            .map(|(pf, _)| pf.interval())
            .min_by(f64::total_cmp)
            .unwrap_or(1.0)
    }

    /// The longest of the intervals of the files holding `name`.
    fn counter_interval(&self, name: &str) -> f64 {
        self.files
            .iter()
            .filter(|(pf, _)| pf.counter_names().iter().any(|n| n == name))
            .map(|(pf, _)| pf.counter_interval(name))
            .max_by(f64::total_cmp)
            .unwrap_or_else(|| self.interval())
    }

    /// The longest of the intervals of the files holding `name`.
    fn gauge_interval(&self, name: &str) -> f64 {
        self.files
            .iter()
            .filter(|(pf, _)| pf.gauge_names().iter().any(|n| n == name))
            .map(|(pf, _)| pf.gauge_interval(name))
            .max_by(f64::total_cmp)
            .unwrap_or_else(|| self.interval())
    }

    /// The longest of the intervals of the files holding `name`.
    fn histogram_interval(&self, name: &str) -> f64 {
        self.files
            .iter()
            .filter(|(pf, _)| pf.histogram_names().iter().any(|n| n == name))
            .map(|(pf, _)| pf.histogram_interval(name))
            .max_by(f64::total_cmp)
            .unwrap_or_else(|| self.interval())
    }

    /// The longest of the intervals of the files holding `name`.
    fn gauge_histogram_interval(&self, name: &str) -> f64 {
        self.files
            .iter()
            .filter(|(pf, _)| pf.gauge_histogram_names().iter().any(|n| n == name))
            .map(|(pf, _)| pf.gauge_histogram_interval(name))
            .max_by(f64::total_cmp)
            .unwrap_or_else(|| self.interval())
    }

    fn time_range(&self) -> Option<(u64, u64)> {
        let (mut lo, mut hi): (Option<u64>, Option<u64>) = (None, None);
        for (pf, _) in &self.files {
            if let Some((a, b)) = pf.time_range() {
                lo = Some(lo.map_or(a, |m: u64| m.min(a)));
                hi = Some(hi.map_or(b, |m: u64| m.max(b)));
            }
        }
        lo.zip(hi)
    }

    fn counter_names(&self) -> Vec<String> {
        let mut names: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for (pf, _) in &self.files {
            names.extend(pf.counter_names());
        }
        names.into_iter().collect()
    }

    fn gauge_names(&self) -> Vec<String> {
        let mut names: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for (pf, _) in &self.files {
            names.extend(pf.gauge_names());
        }
        names.into_iter().collect()
    }

    fn histogram_names(&self) -> Vec<String> {
        let mut names: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for (pf, _) in &self.files {
            names.extend(pf.histogram_names());
        }
        names.into_iter().collect()
    }

    fn gauge_histogram_names(&self) -> Vec<String> {
        let mut names: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for (pf, _) in &self.files {
            names.extend(pf.gauge_histogram_names());
        }
        names.into_iter().collect()
    }

    fn counter_labels(&self, name: &str) -> Vec<std::collections::BTreeMap<String, String>> {
        self.injected_labels(|pf| pf.counter_labels(name))
    }

    fn gauge_labels(&self, name: &str) -> Vec<std::collections::BTreeMap<String, String>> {
        self.injected_labels(|pf| pf.gauge_labels(name))
    }

    fn histogram_labels(&self, name: &str) -> Vec<std::collections::BTreeMap<String, String>> {
        self.injected_labels(|pf| pf.histogram_labels(name))
    }

    fn gauge_histogram_labels(
        &self,
        name: &str,
    ) -> Vec<std::collections::BTreeMap<String, String>> {
        self.injected_labels(|pf| pf.gauge_histogram_labels(name))
    }

    fn duplicated_series(&self, name: &str) -> Vec<std::collections::BTreeMap<String, String>> {
        self.injected_labels(|pf| pf.duplicated_series(name))
    }

    fn metric_units(&self, name: &str) -> Vec<Option<String>> {
        crate::source::merge_units(self.files.iter().map(|(pf, _)| pf.metric_units(name)))
    }

    fn column_map(
        &self,
    ) -> std::collections::HashMap<String, std::collections::HashMap<Labels, String>> {
        let mut out = std::collections::HashMap::new();
        for (pf, extra) in &self.files {
            for (metric, cols) in pf.column_map() {
                let cols = cols.into_iter().map(|(mut labels, col)| {
                    labeled::add_labels(&mut labels, extra);
                    (labels, col)
                });
                out.entry(metric)
                    .or_insert_with(std::collections::HashMap::new)
                    .extend(cols);
            }
        }
        out
    }

    /// Through the trait as well as the inherent method: a composite holding
    /// this source as a `dyn DataSource` (the segmented reader) got the
    /// trait's empty default here, while `ParquetReader::sample_timestamps`
    /// on the concrete type got the rows.
    fn sample_timestamps(&self) -> Vec<u64> {
        MultiParquetSource::sample_timestamps(self)
    }

    /// The sum of every child's count, less the series that several children
    /// share. Asking each child lets a lazy child answer from its catalog.
    ///
    /// Two children can share a series only if they hold the same metric
    /// name of the same kind and their injected labels agree on every key
    /// they both set. Metric names are free from every child, so only the
    /// names that pass both tests are walked, and only across the children
    /// holding them. For each such name the correction is the per-child label
    /// count less the merged, deduplicated count -- what the full label walk
    /// would have counted once.
    fn series_count(&self) -> usize {
        type Names = fn(&dyn DataSource) -> Vec<String>;
        type LabelSets =
            fn(&dyn DataSource, &str) -> Vec<std::collections::BTreeMap<String, String>>;
        let kinds: [(Names, LabelSets); 4] = [
            (|s| s.counter_names(), |s, n| s.counter_labels(n)),
            (|s| s.gauge_names(), |s, n| s.gauge_labels(n)),
            (|s| s.histogram_names(), |s, n| s.histogram_labels(n)),
            (
                |s| s.gauge_histogram_names(),
                |s, n| s.gauge_histogram_labels(n),
            ),
        ];

        let mut total: usize = self.files.iter().map(|(pf, _)| pf.series_count()).sum();
        for (names, label_sets) in kinds {
            let mut holders: std::collections::BTreeMap<String, Vec<usize>> =
                std::collections::BTreeMap::new();
            for (i, (pf, _)) in self.files.iter().enumerate() {
                for name in names(pf.as_ref()) {
                    holders.entry(name).or_default().push(i);
                }
            }
            for (name, idx) in holders {
                if !self.may_share_series(&idx) {
                    continue;
                }
                let mut merged = std::collections::BTreeSet::new();
                let mut per_child = 0;
                for &i in &idx {
                    let (pf, extra) = &self.files[i];
                    for mut labels in label_sets(pf.as_ref(), &name) {
                        per_child += 1;
                        labeled::add_labels_map(&mut labels, extra);
                        merged.insert(labels);
                    }
                }
                total -= per_child - merged.len();
            }
        }
        total
    }
}

impl MultiParquetSource {
    /// One file from in-memory bytes, with no extra labels, read through
    /// `pool`. Footer only: nothing is decoded.
    pub fn open_bytes_with_pool(
        bytes: impl Into<Bytes>,
        pool: Arc<BufferPool>,
    ) -> Result<Self, Box<dyn Error>> {
        let src = ParquetSource::open_bytes_with_pool(bytes.into(), pool)?;
        Ok(Self {
            files: vec![(
                Arc::new(FileSource(src)) as Arc<dyn DataSource>,
                Labels::default(),
            )],
        })
    }

    /// [`open_bytes_with_pool`](Self::open_bytes_with_pool), with cached
    /// blocks keyed by the bytes' content, so another source opened from the
    /// same bytes on the same pool shares them.
    pub fn open_content_keyed(
        bytes: impl Into<Bytes>,
        pool: Arc<BufferPool>,
    ) -> Result<Self, Box<dyn Error>> {
        Self::open_content_keyed_ref(bytes.into(), PoolRef::Strong(pool))
    }

    /// [`open_content_keyed`](Self::open_content_keyed) for a segment
    /// `pool` will keep: it refers to `pool` weakly, so a pool that holds it
    /// is still freed with its last outside handle. Its reads cache nothing
    /// once the pool is gone.
    pub(crate) fn open_kept_in(
        bytes: impl Into<Bytes>,
        pool: &Arc<BufferPool>,
    ) -> Result<Self, Box<dyn Error>> {
        Self::open_content_keyed_ref(bytes.into(), PoolRef::Weak(Arc::downgrade(pool)))
    }

    fn open_content_keyed_ref(bytes: Bytes, pool: PoolRef) -> Result<Self, Box<dyn Error>> {
        let id = content_source_id(&bytes);
        let src = ParquetSource::open_bytes_with_pool_ref(bytes, pool, id)?;
        Ok(Self {
            files: vec![(
                Arc::new(FileSource(src)) as Arc<dyn DataSource>,
                Labels::default(),
            )],
        })
    }

    /// The counter columns of a single-file reader (a segment), located for
    /// [`counter_column`](Self::counter_column). Empty for a multi-file one.
    pub fn counter_column_refs(&self) -> Vec<crate::CounterColumnRef> {
        match self.files.as_slice() {
            [(f, _)] => f.counter_column_refs(),
            _ => Vec::new(),
        }
    }

    /// One counter column of a single-file reader, read directly.
    pub fn counter_column(
        &self,
        at: &crate::ColumnPosition,
        start_ns: u64,
        end_ns: u64,
        selective: bool,
    ) -> Option<crate::ColumnChunk> {
        match self.files.as_slice() {
            [(f, _)] => f.counter_column(at, start_ns, end_ns, selective),
            _ => None,
        }
    }

    /// Columns of a single-file reader for a batch read; see
    /// [`BatchColumns`].
    pub fn batch_columns(
        &self,
        cols: &[usize],
        start_ns: u64,
        end_ns: u64,
    ) -> Option<BatchColumns> {
        match self.files.as_slice() {
            [(f, _)] => f.batch_columns(cols, start_ns, end_ns),
            _ => None,
        }
    }

    /// What this reader holds in memory while open, estimated: its bytes if
    /// it was opened from bytes, plus a per-column charge for the parsed
    /// footer and column descriptors.
    ///
    /// A footer's parsed form is not measurable cheaply, so it is estimated
    /// from the one thing that scales it, the column count. Measured on a
    /// task table of 159 segments with ~2,500 columns each (4.2 MB of parquet
    /// per segment): a cache budgeted at 500 MB under a 2 KiB-per-column
    /// charge held about 850 MB of process memory, so the parsed footer,
    /// column-chunk metadata and label maps come to roughly 4 KiB per
    /// column, and that is the charge. What this feeds is a cache bound,
    /// where being off by a factor of two costs a cache half as deep, not
    /// correctness.
    pub fn resident_estimate(&self) -> usize {
        const PER_COLUMN: usize = 4096;
        self.files
            .iter()
            .map(|(f, _)| f.resident_bytes() + PER_COLUMN * f.column_count())
            .sum()
    }

    /// Histogram `(grouping_power, max_value_power)` per metric name, read from
    /// parquet **field metadata only** — no row group is touched.
    ///
    /// First column wins for a given name, mirroring how
    /// `ParquetSource::histogram_stream` picks the config it decodes with.
    /// Used by [`SegmentedSource`](crate::segmented::SegmentedSource) to reject segments whose
    /// histogram configs disagree, which would otherwise splice into silently
    /// wrong bucket boundaries.
    pub fn histogram_configs(&self) -> std::collections::BTreeMap<String, (u8, u8)> {
        self.histogram_configs_of(HistKind::Counting)
    }

    /// [`histogram_configs`](Self::histogram_configs) for the histograms of
    /// `kind`.
    pub(crate) fn histogram_configs_of(
        &self,
        kind: HistKind,
    ) -> std::collections::BTreeMap<String, (u8, u8)> {
        let mut out = std::collections::BTreeMap::new();
        self.for_each_column(|col, _| {
            if let Some(config) = col.kind.histogram(kind) {
                if !out.contains_key(&col.name) {
                    out.insert(col.name.clone(), config);
                }
            }
        });
        out
    }

    /// All distinct histogram `(grouping_power, max_value_power)` configs
    /// observed per metric name in this reader, footer-only (no row-group
    /// decode). Unlike [`histogram_configs`](Self::histogram_configs)
    /// (first column wins), this surfaces EVERY distinct config so a caller
    /// can detect a same-file conflict: `ParquetSource::histogram_stream`
    /// groups columns purely by name and decodes every matching column
    /// under the first one's config, so two differently-configured columns
    /// for the same name within one file can never be decoded separately.
    /// Used by [`SegmentedSource`](crate::segmented::SegmentedSource) to reject that case at
    /// open (a cross-*segment* difference is fine — that's handled by
    /// splitting into distinct runs, not rejected).
    pub fn histogram_config_variants(&self) -> std::collections::BTreeMap<String, Vec<(u8, u8)>> {
        self.histogram_config_variants_of(HistKind::Counting)
    }

    /// [`histogram_config_variants`](Self::histogram_config_variants) for
    /// the histograms of `kind`.
    pub(crate) fn histogram_config_variants_of(
        &self,
        kind: HistKind,
    ) -> std::collections::BTreeMap<String, Vec<(u8, u8)>> {
        let mut out: std::collections::BTreeMap<String, Vec<(u8, u8)>> =
            std::collections::BTreeMap::new();
        self.for_each_column(|col, _| {
            if let Some(cfg) = col.kind.histogram(kind) {
                if !out.contains_key(&col.name) {
                    out.insert(col.name.clone(), Vec::new());
                }
                let list = out.get_mut(&col.name).expect("inserted above");
                if !list.contains(&cfg) {
                    list.push(cfg);
                }
            }
        });
        out
    }

    /// `(name, labels)` for every integer counter column, in RAW SCHEMA
    /// order — unlike [`counter_labels`](Self::counter_labels), this does
    /// not sort or dedupe, and leaves out float counter columns
    /// ([`float_counter_columns`](Self::float_counter_columns)).
    /// Footer-only: one pass over the schema, no row-group decode. Used by
    /// [`SegmentedSource`](crate::segmented::SegmentedSource) to build an
    /// open-time identity index that preserves "first appearance across
    /// segments" splicing order without re-scanning the schema per metric
    /// name.
    pub fn counter_columns(&self) -> Vec<(String, Labels)> {
        self.columns_where(|k| matches!(k, ColKind::Counter))
    }

    /// Gauge twin of [`counter_columns`](Self::counter_columns).
    pub fn gauge_columns(&self) -> Vec<(String, Labels)> {
        self.columns_where(|k| matches!(k, ColKind::Gauge))
    }

    /// [`counter_columns`](Self::counter_columns) for the float counter
    /// columns.
    pub fn float_counter_columns(&self) -> Vec<(String, Labels)> {
        self.columns_where(|k| matches!(k, ColKind::FloatCounter))
    }

    /// [`counter_columns`](Self::counter_columns) for the float gauge
    /// columns.
    pub fn float_gauge_columns(&self) -> Vec<(String, Labels)> {
        self.columns_where(|k| matches!(k, ColKind::FloatGauge))
    }

    /// `(name, labels)` of every column whose kind satisfies `want`, in
    /// schema order, with each child's injected labels.
    fn columns_where(&self, want: impl Fn(&ColKind) -> bool) -> Vec<(String, Labels)> {
        let mut out = Vec::new();
        self.for_each_column(|col, extra| {
            if want(&col.kind) {
                let mut labels = col.labels.clone();
                labeled::add_labels(&mut labels, extra);
                out.push((col.name.clone(), labels));
            }
        });
        out
    }

    /// Call `f` with each child's column descriptors, in schema order, and
    /// the labels injected into that child's series. Borrowed where the
    /// child holds them ([`DataSource::columns_desc_ref`]), so only what `f`
    /// keeps is copied.
    fn for_each_column(&self, mut f: impl FnMut(&ColDesc, &Labels)) {
        for (pf, extra) in &self.files {
            match pf.columns_desc_ref() {
                Some(cols) => cols.iter().for_each(|c| f(c, extra)),
                None => pf.columns_desc().iter().for_each(|c| f(c, extra)),
            }
        }
    }

    /// The names of the metrics held in integer counter or gauge columns
    /// (`float` false), or in float ones (`float` true): what a segment's
    /// names index records per kind (`crate::names`).
    #[cfg_attr(not(feature = "archive"), allow(dead_code))]
    pub(crate) fn scalar_names(&self, counter: bool, float: bool) -> Vec<String> {
        let mut names = std::collections::BTreeSet::new();
        self.for_each_column(|col, _| {
            let kind = if counter {
                col.kind.is_counter()
            } else {
                col.kind.is_gauge()
            };
            if kind && col.kind.is_float() == float && !names.contains(&col.name) {
                names.insert(col.name.clone());
            }
        });
        names.into_iter().collect()
    }

    /// Histogram twin of [`counter_columns`](Self::counter_columns).
    pub fn histogram_columns(&self) -> Vec<(String, Labels)> {
        self.histogram_columns_of(HistKind::Counting)
    }

    /// [`histogram_columns`](Self::histogram_columns) for the histograms of
    /// `kind`.
    pub(crate) fn histogram_columns_of(&self, kind: HistKind) -> Vec<(String, Labels)> {
        let mut out = Vec::new();
        self.for_each_column(|col, extra| {
            if col.kind.histogram(kind).is_some() {
                let mut labels = col.labels.clone();
                labeled::add_labels(&mut labels, extra);
                out.push((col.name.clone(), labels));
            }
        });
        out
    }

    /// Each child's histogram stream from `read`, given the query filter
    /// less the child's injected labels, with those labels added to its
    /// series, merged into one stream (rebucketed to the coarsest
    /// configuration among them).
    fn merged_histogram_stream(
        &self,
        filter: &Labels,
        read: impl Fn(&dyn DataSource, &Labels) -> Option<HistogramStream>,
    ) -> Option<HistogramStream> {
        let streams: Vec<HistogramStream> = self
            .files
            .iter()
            .filter_map(|(pf, extra)| {
                let pq_filter = labeled::translate_filter(extra, filter)?;
                let stream = read(pf.as_ref(), &pq_filter)?;
                labeled::relabel_stream(stream, extra, filter)
            })
            .collect();
        HistogramStream::merge(streams)
    }

    /// Each child's label sets from `labels`, with the child's injected
    /// labels added, sorted and deduplicated.
    fn injected_labels(
        &self,
        labels: impl Fn(&dyn DataSource) -> Vec<std::collections::BTreeMap<String, String>>,
    ) -> Vec<std::collections::BTreeMap<String, String>> {
        let mut sets: Vec<std::collections::BTreeMap<String, String>> = Vec::new();
        for (pf, extra) in &self.files {
            for mut set in labels(pf.as_ref()) {
                labeled::add_labels_map(&mut set, extra);
                sets.push(set);
            }
        }
        sets.sort();
        sets.dedup();
        sets
    }

    /// Whether any two of these children could hold the same series. Two
    /// children whose injected labels set one key to different values
    /// cannot: every series of one differs from every series of the other
    /// in that label.
    fn may_share_series(&self, children: &[usize]) -> bool {
        children.iter().enumerate().any(|(n, &a)| {
            children[n + 1..].iter().any(|&b| {
                let (x, y) = (&self.files[a].1.inner, &self.files[b].1.inner);
                x.iter().all(|(k, v)| y.get(k).is_none_or(|w| w == v))
            })
        })
    }

    /// `timestamp` column values across every file, in file-list then
    /// row-group order.
    fn sample_timestamps(&self) -> Vec<u64> {
        let mut out = Vec::new();
        for (pf, _labels) in &self.files {
            out.extend(pf.sample_timestamps());
        }
        out
    }
}

// ─── Private file reader ──────────────────────────────────────────────────────

enum ParquetBacking {
    /// File-backed. We hold the `File` in an `Arc` so that concurrent queries
    /// against the same source share the file descriptor without duplicating
    /// it. Reads go through `PositionalFile`'s `ChunkReader` impl, which uses
    /// positional reads — they do not touch the shared seek offset, so
    /// concurrent reads cannot interleave-corrupt each other.
    File(PositionalFile),
    Bytes(Bytes),
}

/// Positional read into `file` at byte `offset`. Does not touch the shared
/// seek offset on Unix (via `pread`) or Windows (via `seek_read`). On other
/// targets falls back to a non-atomic `seek + read` — those platforms must
/// avoid concurrent reads on the same file handle.
fn pread(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.read_at(buf, offset)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        file.seek_read(buf, offset)
    }
    #[cfg(not(any(unix, windows)))]
    {
        use std::io::{Read, Seek, SeekFrom};
        let mut f: &File = file;
        f.seek(SeekFrom::Start(offset))?;
        f.read(buf)
    }
}

/// Wrapper around `Arc<File>` that implements parquet's `ChunkReader` trait
/// using positional reads. Cloning is cheap (`Arc::clone`). On Unix and
/// Windows, two readers from different threads can read concurrently without
/// interfering because positional reads do not advance the file's current
/// offset.
#[derive(Clone)]
pub struct PositionalFile {
    inner: Arc<File>,
    len: u64,
}

impl PositionalFile {
    fn new(file: File) -> std::io::Result<Self> {
        let len = file.metadata()?.len();
        Ok(Self {
            inner: Arc::new(file),
            len,
        })
    }
}

impl parquet::file::reader::Length for PositionalFile {
    fn len(&self) -> u64 {
        self.len
    }
}

/// `Read` adapter built on `pread` so it does not depend on or modify the
/// file's seek offset.
pub struct PositionalReader {
    file: Arc<File>,
    pos: u64,
    end: u64,
}

impl std::io::Read for PositionalReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.pos >= self.end {
            return Ok(0);
        }
        let remaining = (self.end - self.pos) as usize;
        let to_read = buf.len().min(remaining);
        let n = pread(&self.file, &mut buf[..to_read], self.pos)?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl parquet::file::reader::ChunkReader for PositionalFile {
    type T = PositionalReader;

    fn get_read(&self, start: u64) -> parquet::errors::Result<Self::T> {
        Ok(PositionalReader {
            file: Arc::clone(&self.inner),
            pos: start,
            end: self.len,
        })
    }

    fn get_bytes(&self, start: u64, length: usize) -> parquet::errors::Result<Bytes> {
        let mut buf = vec![0u8; length];
        let mut read_total = 0usize;
        // pread can be a partial read; loop until full or EOF.
        while read_total < length {
            let n = pread(
                &self.inner,
                &mut buf[read_total..],
                start + read_total as u64,
            )?;
            if n == 0 {
                break;
            }
            read_total += n;
        }
        buf.truncate(read_total);
        Ok(Bytes::from(buf))
    }
}

/// How a source refers to its pool. A segment the pool itself keeps (see
/// [`MultiParquetSource::open_kept_in`]) refers to it weakly, so the pool
/// does not keep itself alive through its own entries.
enum PoolRef {
    Strong(Arc<BufferPool>),
    Weak(std::sync::Weak<BufferPool>),
}

pub struct ParquetSource {
    /// Unique numeric identity assigned at construction; used as the `source_id`
    /// component of every `CacheKey` produced by this source.
    id: u64,
    backing: ParquetBacking,
    meta: ArrowReaderMetadata,
    sampling_interval_ms: u64,
    /// Optional shared buffer pool for decoded row-group blocks; read it
    /// with [`pool`](Self::pool).
    pool: Option<PoolRef>,
    /// The parsed schema, computed on first use.
    ///
    /// `parse_schema` walks every field in the file, so re-running it per
    /// lookup makes any "for each metric name" loop O(names x columns). It
    /// depends only on `meta`, which never changes after construction, so
    /// there is nothing to invalidate.
    columns: OnceLock<Vec<ColDesc>>,
    /// [`ParquetSource::duplicated`], computed on first use from `meta`.
    duplicated: OnceLock<Vec<(String, Labels)>>,
    /// Per metric name, its columns' distinct `unit` values
    /// ([`DataSource::metric_units`]), computed on first use from the
    /// columns, so a lookup per name is not a scan of every column.
    units: OnceLock<HashMap<String, Vec<Option<String>>>>,
    /// The `timestamp` and `duration` column positions, resolved once.
    ///
    /// `Schema::index_of` scans the fields by name and, when the name is
    /// absent, formats every field name into its error. A `.rez` segment has
    /// no `duration` column, so asking per column read on a 2,500-column
    /// table formatted 2,500 names a million times over one query — a third
    /// of its CPU, measured.
    fixed_cols: OnceLock<(Option<usize>, Option<usize>)>,
    /// The `occupant` column, if this is a long segment; see
    /// [`ParquetSource::occupant_col`].
    occupant_col: OnceLock<Option<usize>>,
    /// A long segment's metadata with its page index, loaded the first time
    /// a read might prune; see [`ParquetSource::occupant_selection`].
    page_meta: OnceLock<Option<ArrowReaderMetadata>>,
}

/// A pruned read is used only when the pages it keeps are at most this
/// fraction (1/n) of the row group's rows.
const PRUNE_MAX_FRACTION: usize = 4;

/// A read of a long segment prunes only when it wants at most this many
/// occupants. Beyond that the pages approach the whole group, and a query
/// streaming that many series is better served by one decode of each row
/// group, shared through the pool, than by a pruned read per series.
pub const PRUNE_MAX_OCCUPANTS: usize = 64;

/// Which rows of one row group belong to each occupant: `rows` holds every
/// row number, grouped by occupant and ascending within each, and `ranges`
/// maps an occupant to its slice of `rows`.
#[derive(Default)]
struct OccupantRows {
    ranges: HashMap<u64, (u32, u32), foldhash::fast::RandomState>,
    rows: Vec<u32>,
}

impl OccupantRows {
    fn build(occupants: &[Option<u64>]) -> Self {
        // First the count of each occupant's rows, held as its end; then
        // each row is placed at its occupant's cursor.
        let mut ranges: HashMap<u64, (u32, u32), foldhash::fast::RandomState> = HashMap::default();
        for occ in occupants.iter().flatten() {
            ranges.entry(*occ).or_default().1 += 1;
        }
        let mut start = 0u32;
        for range in ranges.values_mut() {
            let n = range.1;
            *range = (start, start);
            start += n;
        }
        let mut rows = vec![0u32; start as usize];
        for (row, occ) in occupants.iter().enumerate() {
            if let Some(occ) = occ {
                let (_, end) = ranges.get_mut(occ).expect("counted");
                rows[*end as usize] = row as u32;
                *end += 1;
            }
        }
        Self { ranges, rows }
    }

    /// Estimated heap size for the pool's budget: 4 bytes per row, plus 24
    /// bytes per map slot (a 16-byte entry, its control byte, and load-factor
    /// slack).
    fn bytes(&self) -> usize {
        self.rows.capacity() * 4 + self.ranges.capacity() * 24
    }

    #[cfg(test)]
    fn get(&self, occupant: &u64) -> Option<&[u32]> {
        let (start, end) = *self.ranges.get(occupant)?;
        Some(&self.rows[start as usize..end as usize])
    }
}

fn parse_sampling_interval(meta: &ArrowReaderMetadata) -> u64 {
    let mut file_metadata: HashMap<String, String> = HashMap::new();
    if let Some(kv) = meta.metadata().file_metadata().key_value_metadata() {
        for entry in kv {
            file_metadata.insert(entry.key.clone(), entry.value.clone().unwrap_or_default());
        }
    }
    file_metadata
        .get("sampling_interval_ms")
        .map(|v| v.parse::<u64>().expect("bad interval"))
        .unwrap_or(1000)
}

/// One parquet file as a `DataSource`, so a composite can hold it beside
/// other sources (a segmented source among plain files).
///
/// A newtype rather than `impl DataSource for ParquetSource` because the
/// inherent `ParquetSource::histogram_stream` takes `self: &Arc<Self>` (it
/// clones the handle into the returned lazy stream), which a `&self` trait
/// method cannot supply. Holding the `Arc` here gives it one.
pub struct FileSource(pub Arc<ParquetSource>);

impl DataSource for FileSource {
    fn counters(
        &self,
        name: &str,
        filter: &Labels,
        start_ns: u64,
        end_ns: u64,
    ) -> Option<Counters> {
        read_counters(&self.0, name, filter, start_ns, end_ns).ok()
    }

    /// Its streams are `counters`'.
    fn resident_counter_streams(
        &self,
        name: &str,
        filter: &Labels,
        start_ns: u64,
        end_ns: u64,
    ) -> Option<Vec<crate::CounterStream<'static>>> {
        Some(crate::types::resident_streams(
            self.counters(name, filter, start_ns, end_ns),
        ))
    }

    fn gauges(&self, name: &str, filter: &Labels, start_ns: u64, end_ns: u64) -> Option<Gauges> {
        read_gauges(&self.0, name, filter, start_ns, end_ns).ok()
    }

    fn histogram_stream(
        &self,
        name: &str,
        filter: &Labels,
        start_ns: u64,
        end_ns: u64,
    ) -> Option<HistogramStream> {
        ParquetSource::histogram_stream_of(
            &self.0,
            HistKind::Counting,
            name,
            filter,
            start_ns,
            end_ns,
        )
    }

    fn gauge_histogram_stream(
        &self,
        name: &str,
        filter: &Labels,
        start_ns: u64,
        end_ns: u64,
    ) -> Option<HistogramStream> {
        ParquetSource::histogram_stream_of(&self.0, HistKind::Gauge, name, filter, start_ns, end_ns)
    }

    fn interval(&self) -> f64 {
        self.0.sampling_interval_ms as f64 / 1000.0
    }

    fn time_range(&self) -> Option<(u64, u64)> {
        self.0.time_range_from_stats()
    }

    fn counter_names(&self) -> Vec<String> {
        self.0.names_of(ColKind::is_counter)
    }

    fn gauge_names(&self) -> Vec<String> {
        self.0.names_of(ColKind::is_gauge)
    }

    fn histogram_names(&self) -> Vec<String> {
        self.0.names_of(|k| matches!(k, ColKind::Histogram { .. }))
    }

    fn gauge_histogram_names(&self) -> Vec<String> {
        self.0
            .names_of(|k| matches!(k, ColKind::GaugeHistogram { .. }))
    }

    fn counter_labels(&self, name: &str) -> Vec<std::collections::BTreeMap<String, String>> {
        self.0.labels_of(name, ColKind::is_counter)
    }

    fn gauge_labels(&self, name: &str) -> Vec<std::collections::BTreeMap<String, String>> {
        self.0.labels_of(name, ColKind::is_gauge)
    }

    fn histogram_labels(&self, name: &str) -> Vec<std::collections::BTreeMap<String, String>> {
        self.0
            .labels_of(name, |k| matches!(k, ColKind::Histogram { .. }))
    }

    fn gauge_histogram_labels(
        &self,
        name: &str,
    ) -> Vec<std::collections::BTreeMap<String, String>> {
        self.0
            .labels_of(name, |k| matches!(k, ColKind::GaugeHistogram { .. }))
    }

    fn duplicated_series(&self, name: &str) -> Vec<std::collections::BTreeMap<String, String>> {
        self.0.duplicated_of(name)
    }

    fn metric_units(&self, name: &str) -> Vec<Option<String>> {
        self.0.units_of(name)
    }

    fn file_metadata(&self) -> std::collections::HashMap<String, String> {
        self.0.read_file_metadata()
    }

    fn metadata_get(&self, key: &str) -> Option<String> {
        self.0.read_file_metadata_value(key)
    }

    fn column_map(
        &self,
    ) -> std::collections::HashMap<String, std::collections::HashMap<Labels, String>> {
        // Fully qualified for the same reason as `histogram_stream` above.
        ParquetSource::column_map(&self.0)
    }

    /// Raw `timestamp` column values in row-group order. This moved down from
    /// `MultiParquetSource`, which used to reach through `Arc<ParquetSource>`
    /// into `meta.schema()` and row groups to gather it -- the one piece of
    /// genuinely file-shaped behavior that blocked the generalization.
    fn sample_timestamps(&self) -> Vec<u64> {
        let Ok(ts_col_idx) = self.0.meta.schema().index_of("timestamp") else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for rg_idx in 0..self.0.meta.metadata().num_row_groups() {
            match read_raw_u64_rg(&self.0, rg_idx, ts_col_idx) {
                Ok(values) => out.extend(values),
                Err(e) => {
                    tracing::warn!(
                        source_id = self.0.id,
                        rg_idx,
                        error = %e,
                        "skipping row group in sample_timestamps",
                    );
                }
            }
        }
        // A long segment has a row per occupant per tick; a sample is a tick.
        if self.0.occupant_col().is_some() {
            out.sort_unstable();
            out.dedup();
        }
        out
    }

    fn columns_desc(&self) -> Vec<ColDesc> {
        self.0.columns().to_vec()
    }

    fn columns_desc_ref(&self) -> Option<&[ColDesc]> {
        Some(self.0.columns())
    }

    fn counter_column_refs(&self) -> Vec<crate::CounterColumnRef> {
        let leaves = self.0.first_leaves();
        self.0
            .columns()
            .iter()
            .filter(|c| c.kind.is_counter())
            .map(|c| crate::CounterColumnRef {
                name: c.name.clone(),
                labels: c.labels.clone(),
                position: crate::ColumnPosition {
                    col_idx: c.col_idx as u32,
                    begin_col: c.begin_col.map(|i| i as u32),
                    width_col: c.width_col.map(|i| i as u32),
                    occupant: c.occupant,
                    holds_values: self
                        .0
                        .column_holds_values(leaves.get(c.col_idx).copied().flatten()),
                    float: c.kind.is_float(),
                },
            })
            .collect()
    }

    fn counter_column(
        &self,
        at: &crate::ColumnPosition,
        start_ns: u64,
        end_ns: u64,
        selective: bool,
    ) -> Option<crate::ColumnChunk> {
        // A position from a segment's names index, not its footer, can name
        // a column the segment does not have; reading it would panic.
        let fields = self.0.meta.schema().fields().len() as u32;
        if [Some(at.col_idx), at.begin_col, at.width_col]
            .into_iter()
            .flatten()
            .any(|c| c >= fields)
        {
            tracing::warn!(
                source_id = self.0.id,
                col_idx = at.col_idx,
                fields,
                "a counter column position past the segment's columns; is its index stale?"
            );
            return None;
        }
        match read_counter_column(&self.0, at, start_ns, end_ns, selective) {
            Ok(c) => Some(c),
            Err(e) => {
                tracing::warn!(
                    source_id = self.0.id,
                    col_idx = at.col_idx,
                    error = %e,
                    "reading a counter column"
                );
                None
            }
        }
    }

    fn batch_columns(&self, cols: &[usize], start_ns: u64, end_ns: u64) -> Option<BatchColumns> {
        let fields = self.0.meta.schema().fields().len();
        if cols.iter().any(|c| *c >= fields) {
            tracing::warn!(
                source_id = self.0.id,
                fields,
                "a batch read of a column past the segment's columns; is its index stale?"
            );
            return None;
        }
        match read_batch_columns(&self.0, cols, start_ns, end_ns) {
            Ok(b) => Some(b),
            Err(e) => {
                tracing::warn!(source_id = self.0.id, error = %e, "reading columns for a batch read");
                None
            }
        }
    }

    fn column_count(&self) -> usize {
        self.0.meta.schema().fields().len()
    }

    fn resident_bytes(&self) -> usize {
        match &self.0.backing {
            ParquetBacking::Bytes(b) => b.len(),
            ParquetBacking::File(_) => 0,
        }
    }
}

impl ParquetSource {
    /// The pool decoded blocks are cached in: `None` without one, or when a
    /// pool held weakly has been dropped.
    fn pool(&self) -> Option<Arc<BufferPool>> {
        match self.pool.as_ref()? {
            PoolRef::Strong(pool) => Some(Arc::clone(pool)),
            PoolRef::Weak(pool) => pool.upgrade(),
        }
    }

    /// The `occupant` column of a [long](crate::long) segment; `None` for
    /// any other file, including one with a column of that name that is
    /// not marked long.
    fn occupant_col(&self) -> Option<usize> {
        *self.occupant_col.get_or_init(|| {
            if self
                .read_file_metadata_value(crate::long::LAYOUT_KEY)
                .as_deref()
                != Some(crate::long::LAYOUT_LONG)
            {
                return None;
            }
            self.meta
                .schema()
                .index_of(crate::long::OCCUPANT_COLUMN)
                .ok()
        })
    }

    /// The rows each occupant has in row group `rg_idx` of a long segment.
    ///
    /// A single-series read of a long segment (`read_counter_column`, which
    /// a stream calls once per series per segment) would otherwise scan
    /// every row of the column for its occupant, and a query streaming every
    /// series would cost rows times series. Built from the `occupant` column
    /// and shared. With a pool it is a pool entry under `usize::MAX - col`,
    /// an index no column reaches: counted against the budget, evicted in LRU
    /// order like a column, and rebuilt from the occupant column after
    /// eviction. An index larger than the whole pool is not cached. Without
    /// a pool it is built on every call; every reader of long segments has
    /// one.
    fn occupant_rows(&self, rg_idx: usize) -> Result<Arc<OccupantRows>, Box<dyn Error>> {
        let col = self.occupant_col().ok_or("not a long segment")?;
        // A pool entry under a column index no column reaches.
        let key = CacheKey {
            source_id: self.id,
            column_idx: usize::MAX - col,
            row_group_idx: rg_idx,
        };
        if let Some(pool) = self.pool() {
            if let Some(index) = pool.get_derived::<OccupantRows>(key) {
                return Ok(index);
            }
        }
        let occupants = read_counter_values_per_rg(self, rg_idx, col)?;
        let index = Arc::new(OccupantRows::build(&occupants));
        if let Some(pool) = self.pool() {
            pool.put_derived(key, Arc::clone(&index), index.bytes());
        }
        Ok(index)
    }

    /// The rows of row group `rg_idx` that can hold any of `occupants`, from
    /// the page index's bounds on the `occupant` column, when reading only
    /// those is worth it; `None` means decode the whole group.
    ///
    /// Worth it means: this is a long segment written with a page index, the
    /// read wants at most [`PRUNE_MAX_OCCUPANTS`], and the kept pages are at
    /// most 1/[`PRUNE_MAX_FRACTION`] of the group. A pruned read bypasses the
    /// pool's per-column cache, which suits a query reading a few series; a
    /// query streaming every series says so (`selective: false` on
    /// `counter_column`) and never gets here. Pruning on page bounds is
    /// correct in any row order and selective when the segment is sorted by
    /// occupant.
    fn occupant_selection(&self, rg_idx: usize, occupants: &[u64]) -> Option<RowSelection> {
        let col = self.occupant_col()?;
        if occupants.is_empty() || occupants.len() > PRUNE_MAX_OCCUPANTS {
            return None;
        }
        let meta = self.page_meta()?;
        let md = meta.metadata();
        let page_index = md.page_index()?;
        let index = page_index.column_index(rg_idx, col)?;
        let locations = page_index.offset_index(rg_idx, col)?.page_locations();
        let parquet::file::page_index::column_index::ColumnIndexMetaData::INT64(bounds) = index
        else {
            return None;
        };
        let rows = md.row_group(rg_idx).num_rows() as usize;
        let mut selectors = Vec::with_capacity(locations.len());
        let mut kept = 0usize;
        for (page, loc) in locations.iter().enumerate() {
            let first = loc.first_row_index as usize;
            let next = locations
                .get(page + 1)
                .map(|l| l.first_row_index as usize)
                .unwrap_or(rows);
            let keep = match (bounds.min_value(page), bounds.max_value(page)) {
                (Some(lo), Some(hi)) => occupants
                    .iter()
                    .any(|o| (*lo as u64) <= *o && *o <= (*hi as u64)),
                _ => true,
            };
            if keep {
                kept += next - first;
                selectors.push(RowSelector::select(next - first));
            } else {
                selectors.push(RowSelector::skip(next - first));
            }
        }
        if kept * PRUNE_MAX_FRACTION > rows {
            return None;
        }
        Some(RowSelection::from(selectors))
    }

    /// The metadata with the page index, for a long segment. Loaded once, and
    /// only here: a wide file's page index is as wide as the file.
    fn page_meta(&self) -> Option<&ArrowReaderMetadata> {
        self.page_meta
            .get_or_init(|| {
                self.occupant_col()?;
                let options = ArrowReaderOptions::new()
                    .with_page_index_policy(parquet::file::metadata::PageIndexPolicy::Optional);
                let loaded = match &self.backing {
                    ParquetBacking::Bytes(b) => ArrowReaderMetadata::load(b, options),
                    ParquetBacking::File(f) => ArrowReaderMetadata::load(f, options),
                };
                match loaded {
                    Ok(m) => Some(m),
                    Err(e) => {
                        tracing::warn!(source_id = self.id, error = %e, "loading a long segment's page index");
                        None
                    }
                }
            })
            .as_ref()
    }

    /// Decode `cols` of row group `rg_idx`, only the rows `selection` keeps.
    fn read_selected(
        &self,
        rg_idx: usize,
        cols: &[usize],
        selection: RowSelection,
    ) -> Result<HashMap<usize, arrow::array::ArrayRef>, Box<dyn Error>> {
        let meta = self.page_meta().ok_or("no page index")?.clone();
        let mut cols: Vec<usize> = cols.to_vec();
        cols.sort_unstable();
        cols.dedup();
        let mask = ProjectionMask::roots(
            meta.metadata().file_metadata().schema_descr(),
            cols.iter().copied(),
        );
        let batches: Vec<arrow::record_batch::RecordBatch> = match &self.backing {
            ParquetBacking::File(f) => {
                ParquetRecordBatchReaderBuilder::new_with_metadata(f.clone(), meta)
                    .with_row_groups(vec![rg_idx])
                    .with_projection(mask)
                    .with_row_selection(selection)
                    .build()?
                    .collect::<Result<_, _>>()?
            }
            ParquetBacking::Bytes(b) => {
                ParquetRecordBatchReaderBuilder::new_with_metadata(b.clone(), meta)
                    .with_row_groups(vec![rg_idx])
                    .with_projection(mask)
                    .with_row_selection(selection)
                    .build()?
                    .collect::<Result<_, _>>()?
            }
        };
        let mut out = HashMap::new();
        for (i, col) in cols.iter().enumerate() {
            let parts: Vec<&dyn arrow::array::Array> =
                batches.iter().map(|b| b.column(i).as_ref()).collect();
            let joined = if parts.is_empty() {
                arrow::array::new_empty_array(self.meta.schema().field(*col).data_type())
            } else {
                arrow::compute::concat(&parts)?
            };
            out.insert(*col, joined);
        }
        Ok(out)
    }

    /// `(timestamp, duration)` column positions, resolved once per source.
    fn fixed_cols(&self) -> (Option<usize>, Option<usize>) {
        *self.fixed_cols.get_or_init(|| {
            let schema = self.meta.schema();
            (
                schema.index_of("timestamp").ok(),
                schema.index_of("duration").ok(),
            )
        })
    }

    /// The parsed schema, parsed once and reused.
    ///
    /// One shared parse serves every caller even though they do *not* derive
    /// `ts_col_idx` the same way. They resolve the same column -- each is
    /// `index_of("timestamp")` -- and differ only in how they treat its
    /// absence: the readers bail (`.ok()?`, `.map_err(..)?`) while the schema
    /// helpers fall back to `usize::MAX`, which is what is cached here.
    /// `parse_schema` spends the index solely on skipping that column, so
    /// where the column exists every caller agrees on the parse, and where it
    /// does not the callers that would have disagreed return before reaching
    /// this cache. See
    /// `a_source_with_no_timestamp_column_still_parses_and_reads_nothing`.
    fn columns(&self) -> &[ColDesc] {
        self.columns.get_or_init(|| {
            let ts = self
                .meta
                .schema()
                .index_of("timestamp")
                .unwrap_or(usize::MAX);
            parse_schema(self, ts)
        })
    }

    /// Per arrow (root) column, its first parquet leaf; `None` for a root
    /// with no leaf. One pass over the schema.
    fn first_leaves(&self) -> Vec<Option<usize>> {
        let descr = self.meta.metadata().file_metadata().schema_descr();
        let mut first = vec![None; descr.root_schema().get_fields().len()];
        for leaf in (0..descr.num_columns()).rev() {
            if let Some(f) = first.get_mut(descr.get_column_root_idx(leaf)) {
                *f = Some(leaf);
            }
        }
        first
    }

    /// Whether parquet leaf `leaf` can hold a non-null cell, from the
    /// footer's statistics: false only when every row group's chunk of it
    /// reports as many nulls as the row group has rows. A chunk without a
    /// null count, or no leaf, answers true.
    fn column_holds_values(&self, leaf: Option<usize>) -> bool {
        let meta = self.meta.metadata();
        let Some(leaf) = leaf else {
            return true;
        };
        (0..meta.num_row_groups()).any(|rg| {
            let rg = meta.row_group(rg);
            rg.column(leaf)
                .statistics()
                .and_then(|s| s.null_count_opt())
                .is_none_or(|nulls| (nulls as i64) < rg.num_rows())
        })
    }

    /// Schema-derived metric names whose column kind satisfies `want`.
    fn names_of(&self, want: impl Fn(&ColKind) -> bool) -> Vec<String> {
        let mut names: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for col in self.columns() {
            if want(&col.kind) {
                names.insert(col.name.clone());
            }
        }
        names.into_iter().collect()
    }

    /// Label sets carried by columns of metric `name` whose kind satisfies
    /// `want`.
    fn labels_of(
        &self,
        name: &str,
        want: impl Fn(&ColKind) -> bool,
    ) -> Vec<std::collections::BTreeMap<String, String>> {
        let mut sets: Vec<std::collections::BTreeMap<String, String>> = Vec::new();
        for col in self.columns() {
            if want(&col.kind) && col.name == name {
                sets.push(col.labels.inner.clone());
            }
        }
        sets.sort();
        sets.dedup();
        sets
    }

    /// Metric `name`'s columns' distinct `unit` values
    /// ([`DataSource::metric_units`]).
    pub(crate) fn units_of(&self, name: &str) -> Vec<Option<String>> {
        self.units
            .get_or_init(|| {
                let mut out: HashMap<String, Vec<Option<String>>> = HashMap::new();
                for col in self.columns() {
                    let units = out.entry(col.name.clone()).or_default();
                    if !units.contains(&col.unit) {
                        units.push(col.unit.clone());
                    }
                }
                for units in out.values_mut() {
                    units.sort();
                }
                out
            })
            .get(name)
            .cloned()
            .unwrap_or_default()
    }

    /// The label sets of metric `name` in [`duplicated`](Self::duplicated).
    fn duplicated_of(&self, name: &str) -> Vec<std::collections::BTreeMap<String, String>> {
        let mut sets: Vec<std::collections::BTreeMap<String, String>> = self
            .duplicated()
            .iter()
            .filter(|(n, _)| n == name)
            .map(|(_, labels)| labels.inner.clone())
            .collect();
        sets.sort();
        sets.dedup();
        sets
    }

    /// Each `(name, labels)` that more than one column of one kind carries
    /// (a counter or gauge column counting with its float twin, as a
    /// listing counts it) where those columns hold values in one row
    /// ([`DataSource::duplicated_series`]).
    ///
    /// Two such columns are legitimate when no row holds both: a series
    /// whose histogram bound or value type changed in the file is two
    /// columns, one before the change and one after. What a row holds is
    /// read from the footer's null counts, so the overlap found is the one
    /// those prove: in some row group, the rows the columns hold add up to
    /// more than the row group's rows. Columns that hold values in fewer
    /// rows than that, but share some, are not found; a chunk without a
    /// null count counts as holding none.
    pub(crate) fn duplicated(&self) -> &[(String, Labels)] {
        self.duplicated.get_or_init(|| {
            let class = |k: &ColKind| match k {
                ColKind::Counter | ColKind::FloatCounter => 0u8,
                ColKind::Gauge | ColKind::FloatGauge => 1,
                ColKind::Histogram { .. } => 2,
                ColKind::GaugeHistogram { .. } => 3,
            };
            let mut by_series: HashMap<(u8, &str, &Labels), Vec<usize>> = HashMap::new();
            for col in self.columns() {
                by_series
                    .entry((class(&col.kind), &col.name, &col.labels))
                    .or_default()
                    .push(col.col_idx);
            }
            let leaves = self.first_leaves();
            let mut out: Vec<(String, Labels)> = Vec::new();
            for ((_, name, labels), mut cols) in by_series {
                // A long segment lists a column once per occupant.
                cols.sort_unstable();
                cols.dedup();
                if cols.len() < 2 {
                    continue;
                }
                let leaves: Vec<Option<usize>> = cols
                    .iter()
                    .map(|&c| leaves.get(c).copied().flatten())
                    .collect();
                if self.rows_overlap(&leaves) {
                    out.push((name.to_string(), labels.clone()));
                }
            }
            out
        })
    }

    /// Whether, in some row group, the rows parquet leaves `leaves` are
    /// shown to hold a cell in add up to more than its rows: a lower bound
    /// on each, its rows less its null count (a list column's null count
    /// is at least its null rows), and none for a chunk without a null
    /// count or a column without a leaf.
    fn rows_overlap(&self, leaves: &[Option<usize>]) -> bool {
        let meta = self.meta.metadata();
        (0..meta.num_row_groups()).any(|rg| {
            let rg = meta.row_group(rg);
            let held: i64 = leaves
                .iter()
                .map(|leaf| {
                    leaf.and_then(|leaf| rg.column(leaf).statistics())
                        .and_then(|s| s.null_count_opt())
                        .map_or(0, |nulls| (rg.num_rows() - nulls as i64).max(0))
                })
                .sum();
            held > rg.num_rows()
        })
    }
}

impl ParquetSource {
    pub fn open(path: &Path) -> Result<Arc<Self>, Box<dyn Error>> {
        let file = File::open(path)?;
        let meta = ArrowReaderMetadata::load(&file, ArrowReaderOptions::default())?;
        crate::format::check(meta.metadata().file_metadata().key_value_metadata())?;
        let sampling_interval_ms = parse_sampling_interval(&meta);
        Ok(Arc::new(Self {
            id: next_source_id(),
            backing: ParquetBacking::File(PositionalFile::new(file)?),
            meta,
            sampling_interval_ms,
            pool: None,
            columns: OnceLock::new(),
            duplicated: OnceLock::new(),
            units: OnceLock::new(),
            fixed_cols: OnceLock::new(),
            occupant_col: OnceLock::new(),
            page_meta: OnceLock::new(),
        }))
    }

    pub fn open_bytes(bytes: Bytes) -> Result<Arc<Self>, Box<dyn Error>> {
        let meta = ArrowReaderMetadata::load(&bytes, ArrowReaderOptions::default())?;
        crate::format::check(meta.metadata().file_metadata().key_value_metadata())?;
        let sampling_interval_ms = parse_sampling_interval(&meta);
        Ok(Arc::new(Self {
            id: next_source_id(),
            backing: ParquetBacking::Bytes(bytes),
            meta,
            sampling_interval_ms,
            pool: None,
            columns: OnceLock::new(),
            duplicated: OnceLock::new(),
            units: OnceLock::new(),
            fixed_cols: OnceLock::new(),
            occupant_col: OnceLock::new(),
            page_meta: OnceLock::new(),
        }))
    }

    pub fn open_file(file: File) -> Result<Arc<Self>, Box<dyn Error>> {
        let meta = ArrowReaderMetadata::load(&file, ArrowReaderOptions::default())?;
        crate::format::check(meta.metadata().file_metadata().key_value_metadata())?;
        let sampling_interval_ms = parse_sampling_interval(&meta);
        Ok(Arc::new(Self {
            id: next_source_id(),
            backing: ParquetBacking::File(PositionalFile::new(file)?),
            meta,
            sampling_interval_ms,
            pool: None,
            columns: OnceLock::new(),
            duplicated: OnceLock::new(),
            units: OnceLock::new(),
            fixed_cols: OnceLock::new(),
            occupant_col: OnceLock::new(),
            page_meta: OnceLock::new(),
        }))
    }

    pub fn open_with_pool(path: &Path, pool: Arc<BufferPool>) -> Result<Arc<Self>, Box<dyn Error>> {
        let file = File::open(path)?;
        let meta = ArrowReaderMetadata::load(&file, ArrowReaderOptions::default())?;
        crate::format::check(meta.metadata().file_metadata().key_value_metadata())?;
        let sampling_interval_ms = parse_sampling_interval(&meta);
        Ok(Arc::new(Self {
            id: next_source_id(),
            backing: ParquetBacking::File(PositionalFile::new(file)?),
            meta,
            sampling_interval_ms,
            pool: Some(PoolRef::Strong(pool)),
            columns: OnceLock::new(),
            duplicated: OnceLock::new(),
            units: OnceLock::new(),
            fixed_cols: OnceLock::new(),
            occupant_col: OnceLock::new(),
            page_meta: OnceLock::new(),
        }))
    }

    pub fn open_bytes_with_pool(
        bytes: Bytes,
        pool: Arc<BufferPool>,
    ) -> Result<Arc<Self>, Box<dyn Error>> {
        Self::open_bytes_with_pool_id(bytes, pool, next_source_id())
    }

    /// [`open_bytes_with_pool`](Self::open_bytes_with_pool) with the cache id
    /// given rather than drawn from the counter.
    pub fn open_bytes_with_pool_id(
        bytes: Bytes,
        pool: Arc<BufferPool>,
        id: u64,
    ) -> Result<Arc<Self>, Box<dyn Error>> {
        Self::open_bytes_with_pool_ref(bytes, PoolRef::Strong(pool), id)
    }

    fn open_bytes_with_pool_ref(
        bytes: Bytes,
        pool: PoolRef,
        id: u64,
    ) -> Result<Arc<Self>, Box<dyn Error>> {
        let meta = ArrowReaderMetadata::load(&bytes, ArrowReaderOptions::default())?;
        crate::format::check(meta.metadata().file_metadata().key_value_metadata())?;
        let sampling_interval_ms = parse_sampling_interval(&meta);
        Ok(Arc::new(Self {
            id,
            backing: ParquetBacking::Bytes(bytes),
            meta,
            sampling_interval_ms,
            pool: Some(pool),
            columns: OnceLock::new(),
            duplicated: OnceLock::new(),
            units: OnceLock::new(),
            fixed_cols: OnceLock::new(),
            occupant_col: OnceLock::new(),
            page_meta: OnceLock::new(),
        }))
    }

    pub fn open_file_with_pool(
        file: File,
        pool: Arc<BufferPool>,
    ) -> Result<Arc<Self>, Box<dyn Error>> {
        let meta = ArrowReaderMetadata::load(&file, ArrowReaderOptions::default())?;
        crate::format::check(meta.metadata().file_metadata().key_value_metadata())?;
        let sampling_interval_ms = parse_sampling_interval(&meta);
        Ok(Arc::new(Self {
            id: next_source_id(),
            backing: ParquetBacking::File(PositionalFile::new(file)?),
            meta,
            sampling_interval_ms,
            pool: Some(PoolRef::Strong(pool)),
            columns: OnceLock::new(),
            duplicated: OnceLock::new(),
            units: OnceLock::new(),
            fixed_cols: OnceLock::new(),
            occupant_col: OnceLock::new(),
            page_meta: OnceLock::new(),
        }))
    }

    fn build_batch_reader(
        &self,
        rg_idx: usize,
        projection: ProjectionMask,
    ) -> Result<parquet::arrow::arrow_reader::ParquetRecordBatchReader, Box<dyn Error>> {
        let reader = match &self.backing {
            ParquetBacking::File(f) => {
                // PositionalFile is Clone (Arc), and ChunkReader, so we don't
                // need (and must not use) try_clone — its positional reads are
                // concurrency-safe across queries against the same source.
                ParquetRecordBatchReaderBuilder::new_with_metadata(f.clone(), self.meta.clone())
                    .with_row_groups(vec![rg_idx])
                    .with_projection(projection)
                    .build()?
            }
            ParquetBacking::Bytes(b) => {
                ParquetRecordBatchReaderBuilder::new_with_metadata(b.clone(), self.meta.clone())
                    .with_row_groups(vec![rg_idx])
                    .with_projection(projection)
                    .build()?
            }
        };
        Ok(reader)
    }

    fn read_file_metadata(&self) -> std::collections::HashMap<String, String> {
        let mut out = std::collections::HashMap::new();
        if let Some(kv) = self.meta.metadata().file_metadata().key_value_metadata() {
            for entry in kv {
                out.insert(entry.key.clone(), entry.value.clone().unwrap_or_default());
            }
        }
        out
    }

    /// Walk key-value metadata entries looking for `key` without building a HashMap.
    fn read_file_metadata_value(&self, key: &str) -> Option<String> {
        self.meta
            .metadata()
            .file_metadata()
            .key_value_metadata()?
            .iter()
            .find(|e| e.key == key)
            .map(|e| e.value.clone().unwrap_or_default())
    }

    fn time_range_from_stats(&self) -> Option<(u64, u64)> {
        let ts_col_idx = self.meta.schema().index_of("timestamp").ok()?;
        let pq_metadata = self.meta.metadata();
        let mut min_ns: Option<u64> = None;
        let mut max_ns: Option<u64> = None;
        for rg_idx in 0..pq_metadata.num_row_groups() {
            let Some(stats) = pq_metadata
                .row_group(rg_idx)
                .column(ts_col_idx)
                .statistics()
            else {
                continue;
            };
            if let Statistics::Int64(s) = stats {
                if let Some(v) = s.min_opt() {
                    let ts = *v as u64;
                    min_ns = Some(min_ns.map_or(ts, |m: u64| m.min(ts)));
                }
                if let Some(v) = s.max_opt() {
                    let ts = *v as u64;
                    max_ns = Some(max_ns.map_or(ts, |m: u64| m.max(ts)));
                }
            }
        }
        min_ns.zip(max_ns)
    }

    /// The rows of the histograms of `kind` named `name`.
    fn histogram_stream_of(
        self: &Arc<Self>,
        kind: HistKind,
        name: &str,
        filter: &Labels,
        start_ns: u64,
        end_ns: u64,
    ) -> Option<HistogramStream> {
        let ts_col_idx = self.meta.schema().index_of("timestamp").ok()?;
        let num_rgs = self.meta.metadata().num_row_groups();

        let col_descs: Vec<ColDesc> = self
            .columns()
            .iter()
            .filter(|c| {
                c.kind.histogram(kind).is_some()
                    && c.name == name
                    && (filter.inner.is_empty() || c.labels.matches(filter))
            })
            .cloned()
            .collect();

        if col_descs.is_empty() {
            return None;
        }

        let config = col_descs.iter().find_map(|c| {
            let (gp, mvp) = c.kind.histogram(kind)?;
            ::histogram::Config::new(gp, mvp).ok()
        })?;

        let series: Vec<Labels> = col_descs.iter().map(|c| c.labels.clone()).collect();

        let rg_queue: std::collections::VecDeque<usize> = (0..num_rgs)
            .filter(|&rg_idx| {
                !matches!(
                    rg_classify(
                        self.meta.metadata().row_group(rg_idx),
                        ts_col_idx,
                        start_ns,
                        end_ns,
                    ),
                    RgClass::Before | RgClass::After,
                )
            })
            .collect();

        // Each counting histogram's overflow series: the counter its column
        // names, with the same labels (and so, in a long segment, the same
        // occupant), read from the same rows. Several histogram columns of
        // one series (its bound changed within the segment) name one
        // counter, which is read once and goes to each of them.
        let mut overflow_descs: Vec<ColDesc> = Vec::new();
        let mut overflow_of: Vec<Vec<(usize, f64)>> = Vec::new();
        if kind == HistKind::Counting {
            for (si, h) in col_descs.iter().enumerate() {
                let Some((overflow_name, bound)) = &h.overflow else {
                    continue;
                };
                let Some(c) = self.columns().iter().find(|c| {
                    c.kind.is_counter() && &c.name == overflow_name && c.labels == h.labels
                }) else {
                    continue;
                };
                match overflow_descs
                    .iter()
                    .position(|d| d.col_idx == c.col_idx && d.occupant == c.occupant)
                {
                    Some(i) => overflow_of[i].push((si, *bound)),
                    None => {
                        overflow_descs.push(c.clone());
                        overflow_of.push(vec![(si, *bound)]);
                    }
                }
            }
        }

        let groups = plan_reads(self, &col_descs);
        let overflow_groups = plan_reads(self, &overflow_descs);
        let wanted = match (
            wanted_occupants(&groups),
            wanted_occupants(&overflow_groups),
        ) {
            (w, _) if overflow_groups.is_empty() => w,
            (w, o) if w.is_empty() || o.is_empty() => Vec::new(),
            (mut w, o) => {
                w.extend(o);
                w.sort_unstable();
                w.dedup();
                w
            }
        };
        let scales: Vec<f64> = col_descs.iter().map(|c| c.scale).collect();
        let cursor = ParquetHistogramCursor {
            pf: Arc::clone(self),
            scales,
            ts_col_idx,
            start_ns,
            end_ns,
            wanted,
            groups,
            overflow_groups,
            overflow_of,
            rg_queue,
            pending: std::collections::VecDeque::new(),
        };

        Some(HistogramStream {
            meta: HistogramStreamMeta { config, series },
            rows: Box::new(cursor),
        })
    }

    fn column_map(&self) -> HashMap<String, HashMap<Labels, String>> {
        let mut out: HashMap<String, HashMap<Labels, String>> = HashMap::new();
        for c in self.columns() {
            out.entry(c.name.clone())
                .or_default()
                .insert(c.labels.clone(), c.column_name.clone());
        }
        out
    }
}

// ─── Row group classification ─────────────────────────────────────────────────

enum RgClass {
    Before,
    Overlaps,
    After,
    Unknown,
}

fn rg_classify(rg: &RowGroupMetaData, ts_col_idx: usize, start_ns: u64, end_ns: u64) -> RgClass {
    let Some(stats) = rg.column(ts_col_idx).statistics() else {
        return RgClass::Unknown;
    };
    let Statistics::Int64(s) = stats else {
        return RgClass::Unknown;
    };
    let (Some(rg_min), Some(rg_max)) = (s.min_opt(), s.max_opt()) else {
        return RgClass::Unknown;
    };
    let (rg_min, rg_max) = (*rg_min as u64, *rg_max as u64);
    if rg_max < start_ns {
        RgClass::Before
    } else if rg_min > end_ns {
        RgClass::After
    } else {
        RgClass::Overlaps
    }
}

// ─── Schema parsing ───────────────────────────────────────────────────────────

#[derive(Clone)]
enum ColKind {
    Counter,
    Gauge,
    /// A `Float64` column whose `metric_type` is `counter`: a counter whose
    /// values are `f64`. Listed and read as a counter.
    FloatCounter,
    /// A `Float64` column whose `metric_type` is `gauge`. Listed and read as
    /// a gauge.
    FloatGauge,
    Histogram {
        grouping_power: u8,
        max_value_power: u8,
    },
    /// A list column whose field metadata has `metric_type =
    /// gauge_histogram`: buckets laid out as a histogram's, read as state.
    GaugeHistogram {
        grouping_power: u8,
        max_value_power: u8,
    },
}

impl ColKind {
    /// Whether this is a counter column, integer or float: what the
    /// counter listings and reads take.
    fn is_counter(&self) -> bool {
        matches!(self, ColKind::Counter | ColKind::FloatCounter)
    }

    /// Whether this is a gauge column, integer or float.
    fn is_gauge(&self) -> bool {
        matches!(self, ColKind::Gauge | ColKind::FloatGauge)
    }

    /// Whether the column's values are `f64`.
    fn is_float(&self) -> bool {
        matches!(self, ColKind::FloatCounter | ColKind::FloatGauge)
    }

    /// The bucket configuration, when this is a histogram of `kind`.
    fn histogram(&self, kind: HistKind) -> Option<(u8, u8)> {
        match (self, kind) {
            (
                ColKind::Histogram {
                    grouping_power,
                    max_value_power,
                },
                HistKind::Counting,
            )
            | (
                ColKind::GaugeHistogram {
                    grouping_power,
                    max_value_power,
                },
                HistKind::Gauge,
            ) => Some((*grouping_power, *max_value_power)),
            _ => None,
        }
    }
}

#[derive(Clone)]
pub struct ColDesc {
    col_idx: usize,
    name: String,
    labels: Labels,
    column_name: String,
    kind: ColKind,
    /// Column index of this metric's acquisition-window begin (Int64 offset
    /// from the raw row timestamp), if present. Resolved atomically with
    /// `width_col` by [`resolve_window_cols`]: the metric's own
    /// `<m>:window_begin` sidecar (only if its `<m>:window_width` twin is
    /// also present), else the table-level bare `:window_begin` column
    /// (only if `:window_width` is also present), else `None`.
    begin_col: Option<usize>,
    /// Column index of this metric's acquisition-window width (UInt64 ns),
    /// if present. Resolved as an atomic pair with `begin_col` — see there.
    width_col: Option<usize>,
    /// In a [long](crate::long) segment, the occupant whose rows of
    /// `col_idx` are this series. `None` when the column is the series.
    occupant: Option<u64>,
    /// A histogram column's overflow series name and highest finite bound
    /// ([`OVERFLOW_KEY`](crate::OVERFLOW_KEY),
    /// [`OVERFLOW_BOUND_KEY`](crate::OVERFLOW_BOUND_KEY)), when it has both
    /// and the bound parses.
    overflow: Option<(String, f64)>,
    /// A histogram column's [`SCALE_KEY`](crate::SCALE_KEY): the factor
    /// its bucket bounds are its values times. 1 when the key is absent,
    /// does not parse, or is not a finite positive number.
    scale: f64,
    /// The column's `unit` storage key, if it has one.
    unit: Option<String>,
}

/// Resolve one metric's acquisition-window sidecar columns as an ATOMIC
/// pair, never mixing one source's begin with another's width (that would
/// fabricate a window describing no real acquisition, and the band math
/// would be silently wrong rather than absent).
///
/// Precedence:
/// 1. The metric's own `<m>:window_begin`/`<m>:window_width` sidecar,
///    only if BOTH are present.
/// 2. Else the table-level bare `:window_begin`/`:window_width` pair,
///    only if BOTH are present.
/// 3. Else neither (`(None, None)`) — including when either source has
///    only one half of its pair (e.g. a bare `:window_begin` with no
///    matching `:window_width`).
fn resolve_window_cols(
    own_begin: Option<usize>,
    own_width: Option<usize>,
    table_begin: Option<usize>,
    table_width: Option<usize>,
) -> (Option<usize>, Option<usize>) {
    match (own_begin, own_width) {
        (Some(b), Some(w)) => (Some(b), Some(w)),
        _ => match (table_begin, table_width) {
            (Some(b), Some(w)) => (Some(b), Some(w)),
            _ => (None, None),
        },
    }
}

fn parse_schema(pf: &ParquetSource, ts_col_idx: usize) -> Vec<ColDesc> {
    let fields = pf.meta.schema().fields();
    let occupant_col = pf.occupant_col();
    // Pass 1: window sidecar column indices, keyed by base column name.
    // A column named exactly `:window_begin` / `:window_width` (no base
    // name — `strip_suffix` yields "") is the table-level pair: one shared
    // acquisition window for every metric in the table, used as the
    // fallback when a metric has no `<m>:window_begin`/`<m>:window_width`
    // sidecar of its own. Both bare names are reserved (see the metric-skip
    // check below) and never surface as metrics themselves.
    let mut win_begin: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut win_width: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for (col_idx, field) in fields.iter().enumerate() {
        let n = field.name();
        if let Some(base) = n.strip_suffix(":window_begin") {
            win_begin.insert(base.to_string(), col_idx);
        } else if let Some(base) = n.strip_suffix(":window_width") {
            win_width.insert(base.to_string(), col_idx);
        }
    }
    let table_begin_col = win_begin.get("").copied();
    let table_width_col = win_width.get("").copied();
    // Pass 2: metric ColDescs, attaching window indices by column name.
    let descs = fields
        .iter()
        .enumerate()
        .filter_map(|(col_idx, field)| {
            if col_idx == ts_col_idx || Some(col_idx) == occupant_col {
                return None;
            }
            let meta = field.metadata().clone();
            let column_name = field.name().to_string();
            // Acquisition-window sidecar columns (`<m>:window_begin` Int64,
            // `<m>:window_width` UInt64 — per-metric; or the bare
            // `:window_begin`/`:window_width` table-level pair) describe an
            // observation window — they are not metrics. Without this skip
            // they would classify by Arrow type as a phantom gauge / counter.
            // The window path reads them for rate/histogram error bars.
            //
            // NOTE: `:window_begin` / `:window_width`, both as a per-metric
            // suffix and as the bare table-level column name, are therefore
            // RESERVED — a real metric literally named `foo:window_begin` (or
            // just `window_begin`, colon-prefixed) would be silently treated
            // as a sidecar and dropped. Acceptable given the recorder never
            // emits such names, but the reservation is intentional.
            if column_name.ends_with(":window_begin") || column_name.ends_with(":window_width") {
                return None;
            }
            // `:wall_offset` is a bare, table-level sidecar (one per table, not
            // one per metric): the raw wall-clock reading at each row's tick,
            // vs. the monotonic-anchored `timestamp` column. It carries no
            // `metric` metadata and would otherwise classify by Arrow type as
            // a phantom gauge. Unlike `:window_begin`/`:window_width`, it is
            // not a per-metric suffix — it has no name prefix — so match it
            // exactly rather than by `ends_with`.
            //
            // NOTE: `:wall_offset` is therefore also a RESERVED column name,
            // alongside the `:window_begin` / `:window_width` suffixes above.
            if column_name == ":wall_offset" {
                return None;
            }
            let name = meta.get("metric").cloned().unwrap_or_else(|| {
                column_name
                    .strip_suffix(":buckets")
                    .unwrap_or(&column_name)
                    .to_string()
            });
            // Read, not removed: `Labels::from_metadata` is what keeps the
            // histogram configuration out of the label set, for this loader
            // and the `ingest` one alike. Removing the keys here too would
            // let this path keep working if the shared list regressed, and
            // then the two loaders could drift again without a test noticing.
            let grouping_power: Option<u8> =
                meta.get("grouping_power").and_then(|v| v.parse().ok());
            let max_value_power: Option<u8> =
                meta.get("max_value_power").and_then(|v| v.parse().ok());
            let labels = Labels::from_metadata(meta.iter());
            let scale = meta
                .get(crate::SCALE_KEY)
                .and_then(|s| s.parse::<f64>().ok())
                .filter(|s| s.is_finite() && *s > 0.0)
                .unwrap_or(1.0);
            let overflow = meta.get(crate::OVERFLOW_KEY).and_then(|n| {
                let bound: f64 = meta.get(crate::OVERFLOW_BOUND_KEY)?.parse().ok()?;
                Some((n.clone(), bound))
            });
            let kind = match field.data_type() {
                DataType::UInt64 => ColKind::Counter,
                DataType::Int64 => ColKind::Gauge,
                // A float scalar, in a format 3 segment, which readers that
                // do not know it refuse (`format.rs`). Its `metric_type`,
                // which the writers stamp, says counter or gauge; a Float64
                // column of any other `metric_type`, or none, is not read.
                DataType::Float64 => {
                    match meta.get(metriken_model::METRIC_TYPE).map(String::as_str) {
                        Some("counter") => ColKind::FloatCounter,
                        Some("gauge") => ColKind::FloatGauge,
                        _ => return None,
                    }
                }
                DataType::List(inner) if inner.data_type() == &DataType::UInt64 => {
                    let (Some(gp), Some(mvp)) = (grouping_power, max_value_power) else {
                        return None;
                    };
                    // `metric_type` is what separates the two histogram
                    // kinds; the buckets are laid out alike. Absent (files
                    // written before the key), `histogram` (written before
                    // 0.5) or `counter_histogram`: counting. `gauge_histogram`:
                    // a state, in a format 2 segment, which readers that do
                    // not know it refuse (`format.rs`). Anything else (the
                    // sparse layout's halves, a kind from a later release) is
                    // not read rather than read as counts.
                    match meta.get(metriken_model::METRIC_TYPE).map(String::as_str) {
                        Some(t) if metriken_model::is_gauge_histogram(t) => {
                            ColKind::GaugeHistogram {
                                grouping_power: gp,
                                max_value_power: mvp,
                            }
                        }
                        None => ColKind::Histogram {
                            grouping_power: gp,
                            max_value_power: mvp,
                        },
                        Some(t) if metriken_model::is_counter_histogram(t) => ColKind::Histogram {
                            grouping_power: gp,
                            max_value_power: mvp,
                        },
                        Some(_) => return None,
                    }
                }
                _ => return None,
            };
            // Precedence, resolved as an atomic pair (see resolve_window_cols):
            // this metric's own sidecar pair, else the table-level bare pair,
            // else no window columns at all. Never mixes one source's begin
            // with another's width.
            let (begin_col, width_col) = resolve_window_cols(
                win_begin.get(&column_name).copied(),
                win_width.get(&column_name).copied(),
                table_begin_col,
                table_width_col,
            );
            Some(ColDesc {
                col_idx,
                name,
                labels,
                column_name,
                kind,
                begin_col,
                width_col,
                occupant: None,
                overflow,
                scale,
                unit: meta.get("unit").cloned(),
            })
        })
        .collect::<Vec<_>>();
    match occupant_col {
        None => descs,
        Some(_) => expand_long(pf, descs),
    }
}

/// A long segment's column descriptions: each metric column once per
/// occupant it has values for, labelled with [`crate::long::OCCUPANT_LABEL`].
///
/// The occupants are the column's own list
/// ([`crate::long::column_occupants_key`]) when the footer has one, else the
/// segment's ([`crate::long::OCCUPANTS_KEY`]): a column with values for
/// every occupant has no list, and neither does any column of a segment
/// written before the per-column list existed. A malformed segment list
/// leaves the segment with no series; a malformed column list falls back to
/// the segment's. Each malformed list is reported with a warning.
fn expand_long(pf: &ParquetSource, descs: Vec<ColDesc>) -> Vec<ColDesc> {
    let rows = pf.meta.metadata().file_metadata().num_rows().max(0) as u64;
    let kv = pf.read_file_metadata();
    let list = kv
        .get(crate::long::OCCUPANTS_KEY)
        .map(String::as_str)
        .unwrap_or_default();
    let occupants = match crate::long::decode_occupant_ranges(list, rows) {
        Ok(o) => o,
        Err(e) => {
            tracing::warn!(source_id = pf.id, error = %e, "long segment has a malformed occupant list; it presents no series");
            return Vec::new();
        }
    };
    let mut out = Vec::with_capacity(descs.len() * occupants.len());
    for desc in descs {
        let own = kv
            .get(&crate::long::column_occupants_key(&desc.column_name))
            .and_then(|l| match crate::long::decode_occupant_ranges(l, rows) {
                Ok(o) => Some(o),
                Err(e) => {
                    tracing::warn!(source_id = pf.id, column = %desc.column_name, error = %e, "long segment column has a malformed occupant list; listing the segment's");
                    None
                }
            });
        for &occ in own.as_deref().unwrap_or(&occupants) {
            let mut d = desc.clone();
            d.labels
                .inner
                .insert(crate::long::OCCUPANT_LABEL.to_string(), occ.to_string());
            d.occupant = Some(occ);
            out.push(d);
        }
    }
    out
}

// ─── Timestamp reader ─────────────────────────────────────────────────────────

/// Run a parquet decode block, catching any panic from the parquet crate so a
/// malformed file (e.g. dictionary pages out of order — apache/arrow-rs has
/// known panics like "Decoder for dict should have been set") doesn't crash
/// the server.
///
/// Also suppresses the global panic hook (e.g. sentry's panic_handler) for
/// the duration of the call so deliberate catches don't pollute the error
/// reporting pipeline. The first call to this function installs a chained
/// panic hook that defers to the previously-installed hook for all panics
/// EXCEPT those that occur inside `catch_decode_panic`.
fn catch_decode_panic<T>(op: impl FnOnce() -> T) -> Result<T, String> {
    ensure_panic_hook_installed();
    SUPPRESS_DECODE_PANIC.with(|f| f.set(true));
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(op));
    SUPPRESS_DECODE_PANIC.with(|f| f.set(false));

    result.map_err(|payload| {
        if let Some(s) = payload.downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = payload.downcast_ref::<String>() {
            s.clone()
        } else {
            "<unknown panic payload>".to_string()
        }
    })
}

std::thread_local! {
    static SUPPRESS_DECODE_PANIC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

static PANIC_HOOK_INSTALL: std::sync::Once = std::sync::Once::new();

/// Install a panic hook (once per process) that chains on top of whatever
/// hook is currently active. When a panic fires while a thread has
/// `SUPPRESS_DECODE_PANIC` set, we skip the upstream hook so the panic
/// doesn't reach reporters like Sentry. All other panics still propagate
/// normally.
fn ensure_panic_hook_installed() {
    PANIC_HOOK_INSTALL.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if SUPPRESS_DECODE_PANIC.with(|f| f.get()) {
                // Suppressed: this panic is caught by catch_decode_panic.
                return;
            }
            previous(info);
        }));
    });
}

/// The `timestamp` column of one row group, as recorded.
///
/// These used to be rounded to a nominal sampling grid derived from the
/// file's `sampling_interval_ms`. That discarded the one thing the file
/// states exactly — when each row was read — in favour of a value it only
/// declares, and a file that declared the wrong one (or, lacking the key,
/// inherited the 1000 ms default) had its rows moved: at a 100 ms cadence all
/// ten rows of a second landed on the same instant and nine of the ten values
/// were lost. A cadence is still useful as a staleness hint, where being
/// approximate costs nothing; it has no business rewriting the data.
fn read_timestamps(
    pf: &ParquetSource,
    rg_idx: usize,
    ts_col_idx: usize,
) -> Result<Arc<Vec<Option<u64>>>, Box<dyn Error>> {
    let key = CacheKey {
        source_id: pf.id,
        column_idx: ts_col_idx,
        row_group_idx: rg_idx,
    };

    if let Some(pool) = pf.pool() {
        if let Some(cached) = pool.get_timestamps(key) {
            return Ok(cached);
        }
    }

    let parquet_schema = pf.meta.metadata().file_metadata().schema_descr_ptr();
    let reader =
        pf.build_batch_reader(rg_idx, ProjectionMask::roots(&parquet_schema, [ts_col_idx]))?;
    let decode_result: Result<Result<Vec<Option<u64>>, Box<dyn Error>>, String> =
        catch_decode_panic(|| {
            let mut out = Vec::new();
            reserve_rows(&mut out, pf.meta.metadata().row_group(rg_idx).num_rows());
            for batch_result in reader {
                let batch = match batch_result {
                    Ok(b) => b,
                    Err(e) => {
                        // BAIL on first error instead of silently retrying via .flatten().
                        // Returning Err repeatedly without advancing internal state has been
                        // observed to spin the reader in production. We log and stop reading
                        // this row group, accepting whatever batches we got so far.
                        tracing::warn!(
                            rg_idx,
                            col_idx = ts_col_idx,
                            source_id = pf.id,
                            error = %e,
                            "aborting timestamp read on parquet error",
                        );
                        break;
                    }
                };
                let arr = batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<UInt64Array>()
                    .ok_or::<Box<dyn Error>>("timestamp column is not UInt64".into())?;
                out.extend(arr.iter());
            }
            Ok(out)
        });
    let out = match decode_result {
        Ok(inner) => inner?,
        Err(panic_msg) => {
            tracing::error!(
                rg_idx,
                col_idx = ts_col_idx,
                source_id = pf.id,
                panic = %panic_msg,
                "parquet decode panic reading timestamps",
            );
            return Err(format!(
                "parquet decode panic reading timestamps (rg={rg_idx}, col={ts_col_idx}): {panic_msg}"
            )
            .into());
        }
    };
    let mut out = out;
    // Capacity equal to length, which is what the pool counts.
    out.shrink_to_fit();
    let result = Arc::new(out);

    if let Some(pool) = pf.pool() {
        pool.put_timestamps(key, Arc::clone(&result));
    }

    Ok(result)
}

/// The most rows [`reserve_rows`] reserves up front.
const RESERVE_ROWS_MAX: usize = 1 << 22;

/// Reserve room for a row group's rows from the footer's count. The count
/// is a hint: a negative one reserves nothing, a larger one than
/// [`RESERVE_ROWS_MAX`] reserves that many, an unallocatable one reserves
/// nothing, and the vector grows past the reservation as rows are decoded.
fn reserve_rows<T>(out: &mut Vec<T>, rows: i64) {
    if let Ok(rows) = usize::try_from(rows) {
        let _ = out.try_reserve_exact(rows.min(RESERVE_ROWS_MAX));
    }
}

/// Read UInt64 values from `col_idx` in a single row group, in row order,
/// dropping nulls. Unlike `read_timestamps` this returns a dense `Vec<u64>`
/// rather than a nullable one and does not go through the buffer pool, which
/// is what a caller reading a column for its own sake (e.g. jitter
/// visualization) wants.
fn read_raw_u64_rg(
    pf: &ParquetSource,
    rg_idx: usize,
    col_idx: usize,
) -> Result<Vec<u64>, Box<dyn Error>> {
    let parquet_schema = pf.meta.metadata().file_metadata().schema_descr_ptr();
    let reader =
        pf.build_batch_reader(rg_idx, ProjectionMask::roots(&parquet_schema, [col_idx]))?;
    let decode_result: Result<Result<Vec<u64>, Box<dyn Error>>, String> =
        catch_decode_panic(|| {
            let mut out = Vec::new();
            for batch_result in reader {
                let batch = match batch_result {
                    Ok(b) => b,
                    Err(e) => {
                        // Same bail-on-first-error rationale as read_timestamps: stop this
                        // row group rather than risk spinning the reader on repeated errors.
                        tracing::warn!(
                            rg_idx,
                            col_idx,
                            source_id = pf.id,
                            error = %e,
                            "aborting raw column read on parquet error",
                        );
                        break;
                    }
                };
                let arr = batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<UInt64Array>()
                    .ok_or::<Box<dyn Error>>("column is not UInt64".into())?;
                out.extend(arr.iter().flatten());
            }
            Ok(out)
        });
    match decode_result {
        Ok(inner) => inner,
        Err(panic_msg) => {
            tracing::error!(
                rg_idx,
                col_idx,
                source_id = pf.id,
                panic = %panic_msg,
                "parquet decode panic reading raw column",
            );
            Err(format!(
                "parquet decode panic reading raw column (rg={rg_idx}, col={col_idx}): {panic_msg}"
            )
            .into())
        }
    }
}

fn read_counter_values_per_rg(
    pf: &ParquetSource,
    rg_idx: usize,
    col_idx: usize,
) -> Result<Arc<Vec<Option<u64>>>, Box<dyn Error>> {
    let key = CacheKey {
        source_id: pf.id,
        column_idx: col_idx,
        row_group_idx: rg_idx,
    };

    if let Some(pool) = pf.pool() {
        if let Some(cached) = pool.get_counter_values(key) {
            return Ok(cached);
        }
    }

    let parquet_schema = pf.meta.metadata().file_metadata().schema_descr_ptr();
    let reader =
        pf.build_batch_reader(rg_idx, ProjectionMask::roots(&parquet_schema, [col_idx]))?;
    let decode_result: Result<Result<Vec<Option<u64>>, Box<dyn Error>>, String> =
        catch_decode_panic(|| {
            let mut out = Vec::new();
            reserve_rows(&mut out, pf.meta.metadata().row_group(rg_idx).num_rows());
            for batch_result in reader {
                let batch = match batch_result {
                    Ok(b) => b,
                    Err(e) => {
                        tracing::warn!(
                            rg_idx,
                            col_idx,
                            source_id = pf.id,
                            error = %e,
                            "aborting counter read on parquet error",
                        );
                        break;
                    }
                };
                let arr = batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<UInt64Array>()
                    .ok_or::<Box<dyn Error>>("counter column is not UInt64".into())?;
                for v in arr.iter() {
                    out.push(v); // preserve None so row indexing stays aligned with timestamps
                }
            }
            Ok(out)
        });
    let out = match decode_result {
        Ok(inner) => inner?,
        Err(panic_msg) => {
            tracing::error!(
                rg_idx,
                col_idx,
                source_id = pf.id,
                panic = %panic_msg,
                "parquet decode panic reading counter",
            );
            return Err(format!(
                "parquet decode panic reading counter (rg={rg_idx}, col={col_idx}): {panic_msg}"
            )
            .into());
        }
    };
    let mut out = out;
    // Capacity equal to length, which is what the pool counts.
    out.shrink_to_fit();
    let result = Arc::new(out);

    if let Some(pool) = pf.pool() {
        pool.put_counter_values(key, Arc::clone(&result));
    }

    Ok(result)
}

fn read_gauge_values_per_rg(
    pf: &ParquetSource,
    rg_idx: usize,
    col_idx: usize,
) -> Result<Arc<Vec<Option<i64>>>, Box<dyn Error>> {
    let key = CacheKey {
        source_id: pf.id,
        column_idx: col_idx,
        row_group_idx: rg_idx,
    };

    if let Some(pool) = pf.pool() {
        if let Some(cached) = pool.get_gauge_values(key) {
            return Ok(cached);
        }
    }

    let parquet_schema = pf.meta.metadata().file_metadata().schema_descr_ptr();
    let reader =
        pf.build_batch_reader(rg_idx, ProjectionMask::roots(&parquet_schema, [col_idx]))?;
    let decode_result: Result<Result<Vec<Option<i64>>, Box<dyn Error>>, String> =
        catch_decode_panic(|| {
            let mut out = Vec::new();
            reserve_rows(&mut out, pf.meta.metadata().row_group(rg_idx).num_rows());
            for batch_result in reader {
                let batch = match batch_result {
                    Ok(b) => b,
                    Err(e) => {
                        tracing::warn!(
                            rg_idx,
                            col_idx,
                            source_id = pf.id,
                            error = %e,
                            "aborting gauge read on parquet error",
                        );
                        break;
                    }
                };
                let arr = batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .ok_or::<Box<dyn Error>>("gauge column is not Int64".into())?;
                for v in arr.iter() {
                    out.push(v); // preserve None for row alignment
                }
            }
            Ok(out)
        });
    let out = match decode_result {
        Ok(inner) => inner?,
        Err(panic_msg) => {
            tracing::error!(
                rg_idx,
                col_idx,
                source_id = pf.id,
                panic = %panic_msg,
                "parquet decode panic reading gauge",
            );
            return Err(format!(
                "parquet decode panic reading gauge (rg={rg_idx}, col={col_idx}): {panic_msg}"
            )
            .into());
        }
    };
    let mut out = out;
    // Capacity equal to length, which is what the pool counts.
    out.shrink_to_fit();
    let result = Arc::new(out);

    if let Some(pool) = pf.pool() {
        pool.put_gauge_values(key, Arc::clone(&result));
    }

    Ok(result)
}

/// A float counter or gauge column's values in one row group, nulls kept
/// for row alignment, as [`read_gauge_values_per_rg`] reads an integer
/// gauge's. Cached in the pool as a derived block.
fn read_float_values_per_rg(
    pf: &ParquetSource,
    rg_idx: usize,
    col_idx: usize,
) -> Result<Arc<Vec<Option<f64>>>, Box<dyn Error>> {
    let key = CacheKey {
        source_id: pf.id,
        column_idx: col_idx,
        row_group_idx: rg_idx,
    };

    if let Some(pool) = pf.pool() {
        if let Some(cached) = pool.get_derived::<Vec<Option<f64>>>(key) {
            return Ok(cached);
        }
    }

    let parquet_schema = pf.meta.metadata().file_metadata().schema_descr_ptr();
    let reader =
        pf.build_batch_reader(rg_idx, ProjectionMask::roots(&parquet_schema, [col_idx]))?;
    let decode_result: Result<Result<Vec<Option<f64>>, Box<dyn Error>>, String> =
        catch_decode_panic(|| {
            let mut out = Vec::new();
            reserve_rows(&mut out, pf.meta.metadata().row_group(rg_idx).num_rows());
            for batch_result in reader {
                let batch = match batch_result {
                    Ok(b) => b,
                    Err(e) => {
                        tracing::warn!(
                            rg_idx,
                            col_idx,
                            source_id = pf.id,
                            error = %e,
                            "aborting float read on parquet error",
                        );
                        break;
                    }
                };
                let arr = batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<Float64Array>()
                    .ok_or::<Box<dyn Error>>("float column is not Float64".into())?;
                out.extend(arr.iter());
            }
            Ok(out)
        });
    let mut out = match decode_result {
        Ok(inner) => inner?,
        Err(panic_msg) => {
            tracing::error!(
                rg_idx,
                col_idx,
                source_id = pf.id,
                panic = %panic_msg,
                "parquet decode panic reading a float column",
            );
            return Err(format!(
                "parquet decode panic reading a float column (rg={rg_idx}, col={col_idx}): \
                 {panic_msg}"
            )
            .into());
        }
    };
    out.shrink_to_fit();
    let size = out.len() * std::mem::size_of::<Option<f64>>();
    let result = Arc::new(out);

    if let Some(pool) = pf.pool() {
        pool.put_derived(key, Arc::clone(&result), size);
    }

    Ok(result)
}

// ─── Counter reader ───────────────────────────────────────────────────────────

/// Resolve one row's acquisition window, `base` being the raw row timestamp.
///
/// Precedence:
/// 1. **Per-observation sidecar** `[base+begin, base+begin+width]` — the tight,
///    per-metric window (`.rez` / live). `begin` may be negative; the start is
///    saturated and clamped to 0 so a corrupt offset can't wrap or overflow.
/// 2. **Fleet fallback** `[base, base+duration]` — when there is no sidecar but a
///    snapshot `duration` is present, synthesize the coarse per-snapshot
///    collection window (same `[begin, begin+elapsed]` shape the agent records).
///    Lets windowless (older/plain-parquet) recordings still carry rate bands.
/// 3. **Degenerate** `[base, base]` — neither sidecar nor duration available.
pub fn resolve_window(
    base: u64,
    begin_off: Option<i64>,
    width: Option<u64>,
    duration: Option<u64>,
) -> (u64, u64) {
    match (begin_off, width) {
        (Some(bo), Some(wd)) => {
            let begin_ns = (base as i64).saturating_add(bo).max(0) as u64;
            (begin_ns, begin_ns.saturating_add(wd))
        }
        _ => match duration {
            Some(dur) => (base, base.saturating_add(dur)),
            None => (base, base),
        },
    }
}

/// One counter column by schema position: the same rows, values and
/// reconstructed windows [`read_counters`] produces for it, without the
/// schema scan that finds it. For a reader that located the column at open
/// and reads it back one segment at a time.
/// Where a read gets one row group's columns: the whole group through the
/// pool's per-column caches, or only the rows a page-index selection kept.
enum RowSource {
    Full,
    Selected(HashMap<usize, arrow::array::ArrayRef>),
}

impl RowSource {
    /// For a long read wanting `occupants`: the pruned rows of `cols` if
    /// [`ParquetSource::occupant_selection`] says pruning is worth it.
    fn for_occupants(
        pf: &ParquetSource,
        rg_idx: usize,
        occupants: &[u64],
        cols: impl IntoIterator<Item = Option<usize>>,
    ) -> Result<Self, Box<dyn Error>> {
        let Some(selection) = pf.occupant_selection(rg_idx, occupants) else {
            return Ok(RowSource::Full);
        };
        let mut want: Vec<usize> = cols.into_iter().flatten().collect();
        want.extend(pf.occupant_col());
        Ok(RowSource::Selected(
            pf.read_selected(rg_idx, &want, selection)?,
        ))
    }

    fn timestamps(
        &self,
        pf: &ParquetSource,
        rg_idx: usize,
        col: usize,
    ) -> Result<Arc<Vec<Option<u64>>>, Box<dyn Error>> {
        match self {
            RowSource::Full => read_timestamps(pf, rg_idx, col),
            RowSource::Selected(_) => self.u64s(pf, rg_idx, col),
        }
    }

    fn u64s(
        &self,
        pf: &ParquetSource,
        rg_idx: usize,
        col: usize,
    ) -> Result<Arc<Vec<Option<u64>>>, Box<dyn Error>> {
        match self {
            RowSource::Full => read_counter_values_per_rg(pf, rg_idx, col),
            RowSource::Selected(cols) => {
                let a = cols.get(&col).ok_or("column not in the pruned read")?;
                let a = a
                    .as_any()
                    .downcast_ref::<UInt64Array>()
                    .ok_or("column is not UInt64")?;
                Ok(Arc::new(a.iter().collect()))
            }
        }
    }

    fn i64s(
        &self,
        pf: &ParquetSource,
        rg_idx: usize,
        col: usize,
    ) -> Result<Arc<Vec<Option<i64>>>, Box<dyn Error>> {
        match self {
            RowSource::Full => read_gauge_values_per_rg(pf, rg_idx, col),
            RowSource::Selected(cols) => {
                let a = cols.get(&col).ok_or("column not in the pruned read")?;
                let a = a
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .ok_or("column is not Int64")?;
                Ok(Arc::new(a.iter().collect()))
            }
        }
    }

    fn f64s(
        &self,
        pf: &ParquetSource,
        rg_idx: usize,
        col: usize,
    ) -> Result<Arc<Vec<Option<f64>>>, Box<dyn Error>> {
        match self {
            RowSource::Full => read_float_values_per_rg(pf, rg_idx, col),
            RowSource::Selected(cols) => {
                let a = cols.get(&col).ok_or("column not in the pruned read")?;
                let a = a
                    .as_any()
                    .downcast_ref::<Float64Array>()
                    .ok_or("column is not Float64")?;
                Ok(Arc::new(a.iter().collect()))
            }
        }
    }

    /// A counter column's values in one row group: `u64`, or `f64` for a
    /// float counter.
    fn counter_values(
        &self,
        pf: &ParquetSource,
        rg_idx: usize,
        col: usize,
        float: bool,
    ) -> Result<RgValues, Box<dyn Error>> {
        Ok(if float {
            RgValues::Float(self.f64s(pf, rg_idx, col)?)
        } else {
            RgValues::Unsigned(self.u64s(pf, rg_idx, col)?)
        })
    }

    /// A gauge column's values in one row group: `i64`, or `f64` for a
    /// float gauge.
    fn gauge_values(
        &self,
        pf: &ParquetSource,
        rg_idx: usize,
        col: usize,
        float: bool,
    ) -> Result<RgValues, Box<dyn Error>> {
        Ok(if float {
            RgValues::Float(self.f64s(pf, rg_idx, col)?)
        } else {
            RgValues::Signed(self.i64s(pf, rg_idx, col)?)
        })
    }

    /// The row group's `occupant` column, when a group routes by occupant.
    fn occupants(
        &self,
        pf: &ParquetSource,
        rg_idx: usize,
        groups: &[ReadGroup],
    ) -> Result<Option<Arc<Vec<Option<u64>>>>, Box<dyn Error>> {
        match groups
            .iter()
            .find(|g| g.single.is_none())
            .and_then(|g| g.occupant_col)
        {
            Some(c) => Ok(Some(self.u64s(pf, rg_idx, c)?)),
            None => Ok(None),
        }
    }
}

/// One value column of one row group, nulls kept for row alignment.
enum RgValues {
    Unsigned(Arc<Vec<Option<u64>>>),
    Signed(Arc<Vec<Option<i64>>>),
    Float(Arc<Vec<Option<f64>>>),
}

impl RgValues {
    fn len(&self) -> usize {
        match self {
            RgValues::Unsigned(v) => v.len(),
            RgValues::Signed(v) => v.len(),
            RgValues::Float(v) => v.len(),
        }
    }

    /// Row `row`'s value as an `f64`, if present.
    fn as_f64(&self, row: usize) -> Option<f64> {
        match self {
            RgValues::Unsigned(v) => v.get(row).copied().flatten().map(|v| v as f64),
            RgValues::Signed(v) => v.get(row).copied().flatten().map(|v| v as f64),
            RgValues::Float(v) => v.get(row).copied().flatten(),
        }
    }

    /// Whether row `row` holds a value.
    fn present(&self, row: usize) -> bool {
        match self {
            RgValues::Unsigned(v) => matches!(v.get(row), Some(Some(_))),
            RgValues::Signed(v) => matches!(v.get(row), Some(Some(_))),
            RgValues::Float(v) => matches!(v.get(row), Some(Some(_))),
        }
    }

    /// Append row `row`'s value, which [`present`](Self::present) says
    /// is there, to a counter series.
    fn push_counter(&self, row: usize, to: &mut CounterValues) {
        match self {
            RgValues::Unsigned(v) => to.push_int(v[row].expect("present")),
            RgValues::Float(v) => to.push_float(v[row].expect("present")),
            RgValues::Signed(_) => unreachable!("a counter column is never Int64"),
        }
    }

    /// Append row `row`'s value, which [`present`](Self::present) says
    /// is there, to a gauge series.
    fn push_gauge(&self, row: usize, to: &mut GaugeValues) {
        match self {
            RgValues::Signed(v) => to.push_int(v[row].expect("present")),
            RgValues::Float(v) => to.push_float(v[row].expect("present")),
            RgValues::Unsigned(_) => unreachable!("a gauge column is never UInt64"),
        }
    }
}

/// The occupants a long read wants, when every group routes by occupant.
fn wanted_occupants(groups: &[ReadGroup]) -> Vec<u64> {
    if groups.is_empty() || groups.iter().any(|g| g.single.is_some()) {
        return Vec::new();
    }
    let mut v: Vec<u64> = groups
        .iter()
        .flat_map(|g| g.by_occupant.keys().copied())
        .collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// Every column a grouped read touches, for a pruned decode.
fn group_columns(groups: &[ReadGroup]) -> Vec<Option<usize>> {
    groups
        .iter()
        .flat_map(|g| [Some(g.col_idx), g.begin_col, g.width_col])
        .collect()
}

/// One physical column a read decodes, and which series its rows belong to.
///
/// In a wide file a column is one series. In a [long](crate::long) segment
/// it is many, one per occupant, and a row belongs to the series of the
/// occupant in the `occupant` column. Grouping by column is what keeps a
/// long read linear in rows: the column is decoded once and each row is
/// routed, rather than every series scanning every row.
struct ReadGroup {
    col_idx: usize,
    /// Whether the column's values are `f64`.
    float: bool,
    begin_col: Option<usize>,
    width_col: Option<usize>,
    /// The series, when the column is one.
    single: Option<usize>,
    /// The series of each occupant, when the column is many.
    by_occupant: HashMap<u64, usize>,
    /// The long segment's `occupant` column.
    occupant_col: Option<usize>,
}

impl ReadGroup {
    /// The series row `row` belongs to, if any.
    fn series(&self, occupants: Option<&[Option<u64>]>, row: usize) -> Option<usize> {
        match self.single {
            Some(i) => Some(i),
            None => {
                let occ = occupants?.get(row).copied().flatten()?;
                self.by_occupant.get(&occ).copied()
            }
        }
    }
}

/// Group `cols` (indices are series positions) by the column they read.
fn plan_reads(pf: &ParquetSource, cols: &[ColDesc]) -> Vec<ReadGroup> {
    let occupant_col = pf.occupant_col();
    let mut groups: Vec<ReadGroup> = Vec::new();
    let mut at: HashMap<usize, usize> = HashMap::new();
    for (i, c) in cols.iter().enumerate() {
        let g = *at.entry(c.col_idx).or_insert_with(|| {
            groups.push(ReadGroup {
                col_idx: c.col_idx,
                float: c.kind.is_float(),
                begin_col: c.begin_col,
                width_col: c.width_col,
                single: None,
                by_occupant: HashMap::new(),
                occupant_col,
            });
            groups.len() - 1
        });
        match c.occupant {
            None => groups[g].single = Some(i),
            Some(occ) => {
                groups[g].by_occupant.insert(occ, i);
            }
        }
    }
    groups
}

fn read_counter_column(
    pf: &ParquetSource,
    at: &crate::ColumnPosition,
    start_ns: u64,
    end_ns: u64,
    selective: bool,
) -> Result<crate::ColumnChunk, Box<dyn Error>> {
    let (ts_col_idx, dur_col_idx) = pf.fixed_cols();
    let ts_col_idx = ts_col_idx.ok_or("missing timestamp")?;
    let col_idx = at.col_idx as usize;
    let begin_col = at.begin_col.map(|i| i as usize);
    let width_col = at.width_col.map(|i| i as usize);
    let num_rgs = pf.meta.metadata().num_row_groups();
    // The column's own type decides how its values read, whatever the
    // position says.
    let float = pf
        .meta
        .schema()
        .fields()
        .get(col_idx)
        .map(|f| f.data_type())
        == Some(&DataType::Float64);
    let mut timestamps: Vec<u64> = Vec::new();
    let mut values = if float {
        CounterValues::Float(Vec::new())
    } else {
        CounterValues::Int(Vec::new())
    };
    let windowed = (begin_col.is_some() && width_col.is_some()) || dur_col_idx.is_some();
    let mut windows: Option<Vec<(u64, u64)>> = windowed.then(Vec::new);

    for rg_idx in 0..num_rgs {
        match rg_classify(
            pf.meta.metadata().row_group(rg_idx),
            ts_col_idx,
            start_ns,
            end_ns,
        ) {
            RgClass::Before | RgClass::After => continue,
            _ => {}
        }
        // In a long segment the column holds many series. Read only the
        // pages that can hold this one's rows when that is worth it, and
        // visit only its rows either way.
        let src = match at.occupant.filter(|_| selective) {
            Some(occ) => RowSource::for_occupants(
                pf,
                rg_idx,
                &[occ],
                [
                    Some(ts_col_idx),
                    Some(col_idx),
                    begin_col,
                    width_col,
                    dur_col_idx,
                ],
            )?,
            None => RowSource::Full,
        };
        let ts = src.timestamps(pf, rg_idx, ts_col_idx)?;
        let vals = src.counter_values(pf, rg_idx, col_idx, float)?;
        let rows: Box<dyn Iterator<Item = usize>> = match (&src, at.occupant) {
            (RowSource::Selected(_), Some(occ)) => {
                let col = pf.occupant_col().ok_or("not a long segment")?;
                let occupants = src.u64s(pf, rg_idx, col)?;
                let mine: Vec<usize> = (0..occupants.len())
                    .filter(|r| occupants[*r] == Some(occ))
                    .collect();
                Box::new(mine.into_iter())
            }
            (RowSource::Full, Some(occ)) => {
                let index = pf.occupant_rows(rg_idx)?;
                let Some(&(start, end)) = index.ranges.get(&occ) else {
                    continue;
                };
                Box::new((start as usize..end as usize).map(move |i| index.rows[i] as usize))
            }
            (_, None) => Box::new(0..ts.len()),
        };
        let durations = dur_col_idx.map(|c| src.u64s(pf, rg_idx, c)).transpose()?;
        let begins = begin_col.map(|c| src.i64s(pf, rg_idx, c)).transpose()?;
        let widths = width_col.map(|c| src.u64s(pf, rg_idx, c)).transpose()?;
        for row in rows {
            let Some(Some(base)) = ts.get(row) else {
                continue;
            };
            if !vals.present(row) {
                continue;
            }
            let base = *base;
            if base < start_ns || base > end_ns {
                continue;
            }
            timestamps.push(base);
            vals.push_counter(row, &mut values);
            if let Some(w) = windows.as_mut() {
                let bo = begins.as_ref().and_then(|b| b.get(row).copied()).flatten();
                let wd = widths.as_ref().and_then(|x| x.get(row).copied()).flatten();
                let dur = durations
                    .as_ref()
                    .and_then(|d| d.get(row).copied())
                    .flatten();
                w.push(resolve_window(base, bo, wd, dur));
            }
        }
    }
    Ok(crate::ColumnChunk {
        timestamps,
        values,
        windows,
    })
}

/// Columns of every row group a range touches, decoded once, for a read of
/// many series at a time (see `crate::batch_rate`). Besides the columns
/// asked for it holds the timestamp column, and the duration and occupant
/// columns where the file has them.
pub struct BatchColumns {
    pub batches: Vec<arrow::record_batch::RecordBatch>,
    /// The schema index of each projected column, in batch order.
    cols: Vec<usize>,
    pub ts: usize,
    pub duration: Option<usize>,
    pub occupant: Option<usize>,
}

impl BatchColumns {
    /// Column `col` (a schema index) of `batch` as `UInt64`.
    pub fn u64s<'b>(
        &self,
        batch: &'b arrow::record_batch::RecordBatch,
        col: usize,
    ) -> Option<&'b UInt64Array> {
        let at = self.cols.binary_search(&col).ok()?;
        batch.column(at).as_any().downcast_ref::<UInt64Array>()
    }

    /// Column `col` (a schema index) of `batch` as `Int64`.
    pub fn i64s<'b>(
        &self,
        batch: &'b arrow::record_batch::RecordBatch,
        col: usize,
    ) -> Option<&'b Int64Array> {
        let at = self.cols.binary_search(&col).ok()?;
        batch.column(at).as_any().downcast_ref::<Int64Array>()
    }

    /// Column `col` (a schema index) of `batch` as `Float64`: a float
    /// counter or gauge, for which [`u64s`](Self::u64s) is `None`.
    pub fn f64s<'b>(
        &self,
        batch: &'b arrow::record_batch::RecordBatch,
        col: usize,
    ) -> Option<&'b Float64Array> {
        let at = self.cols.binary_search(&col).ok()?;
        batch.column(at).as_any().downcast_ref::<Float64Array>()
    }
}

/// Decode `cols` of every row group of `pf` that `[start_ns, end_ns]`
/// touches, with the timestamp, duration and occupant columns. A batch that
/// will not decode is an error: every projected column would lose its rows
/// from there, where a single-column read loses only that column's.
fn read_batch_columns(
    pf: &ParquetSource,
    cols: &[usize],
    start_ns: u64,
    end_ns: u64,
) -> Result<BatchColumns, Box<dyn Error>> {
    let (ts, duration) = pf.fixed_cols();
    let ts = ts.ok_or("missing timestamp")?;
    let occupant = pf.occupant_col();
    let mut all: Vec<usize> = cols.to_vec();
    all.extend([Some(ts), duration, occupant].into_iter().flatten());
    all.sort_unstable();
    all.dedup();
    let schema = pf.meta.metadata().file_metadata().schema_descr_ptr();
    let mut batches = Vec::new();
    for rg_idx in 0..pf.meta.metadata().num_row_groups() {
        match rg_classify(pf.meta.metadata().row_group(rg_idx), ts, start_ns, end_ns) {
            RgClass::Before | RgClass::After => continue,
            _ => {}
        }
        let reader =
            pf.build_batch_reader(rg_idx, ProjectionMask::roots(&schema, all.iter().copied()))?;
        let decoded = catch_decode_panic(|| {
            let mut out = Vec::new();
            let mut failed = None;
            for batch in reader {
                match batch {
                    Ok(b) => out.push(b),
                    Err(e) => {
                        failed = Some(e.to_string());
                        break;
                    }
                }
            }
            (out, failed)
        });
        match decoded {
            Ok((_, Some(e))) => {
                return Err(format!("parquet error in a batch read (rg={rg_idx}): {e}").into())
            }
            Ok((out, None)) => batches.extend(out),
            Err(panic) => {
                return Err(
                    format!("parquet decode panic in a batch read (rg={rg_idx}): {panic}").into(),
                )
            }
        }
    }
    Ok(BatchColumns {
        batches,
        cols: all,
        ts,
        duration,
        occupant,
    })
}

fn read_counters(
    pf: &ParquetSource,
    name: &str,
    filter: &Labels,
    start_ns: u64,
    end_ns: u64,
) -> Result<Counters, Box<dyn Error>> {
    let ts_col_idx = pf
        .meta
        .schema()
        .index_of("timestamp")
        .map_err(|_| "missing timestamp")?;
    // PROTOTYPE (duration fallback): the snapshot-level collection window. When a
    // metric has no per-observation :window_* sidecar, we synthesize a coarse
    // fleet window [timestamp, timestamp + duration] from this column — the same
    // [begin, begin+elapsed] formula the agent uses, just per-snapshot. Lets old
    // (windowless) recordings carry rate() uncertainty.
    let dur_col_idx = pf.meta.schema().index_of("duration").ok();
    let num_rgs = pf.meta.metadata().num_row_groups();

    let cols: Vec<ColDesc> = pf
        .columns()
        .iter()
        .filter(|c| {
            c.kind.is_counter()
                && c.name == name
                && (filter.inner.is_empty() || c.labels.matches(filter))
        })
        .cloned()
        .collect();
    if cols.is_empty() {
        return Ok(Counters { series: vec![] });
    }
    let groups = plan_reads(pf, &cols);
    let wanted = wanted_occupants(&groups);

    let mut ts_acc: Vec<Vec<u64>> = vec![Vec::new(); cols.len()];
    let mut val_acc: Vec<CounterValues> = cols
        .iter()
        .map(|c| match c.kind {
            ColKind::FloatCounter => CounterValues::Float(Vec::new()),
            _ => CounterValues::Int(Vec::new()),
        })
        .collect();
    // Reconstruct windows when a metric carries sidecars OR a duration column
    // exists to synthesize the fleet fallback.
    let mut win_acc: Vec<Option<Vec<(u64, u64)>>> = cols
        .iter()
        .map(|c| {
            if (c.begin_col.is_some() && c.width_col.is_some()) || dur_col_idx.is_some() {
                Some(Vec::new())
            } else {
                None
            }
        })
        .collect();

    for rg_idx in 0..num_rgs {
        match rg_classify(
            pf.meta.metadata().row_group(rg_idx),
            ts_col_idx,
            start_ns,
            end_ns,
        ) {
            RgClass::Before | RgClass::After => continue,
            _ => {}
        }
        let src = RowSource::for_occupants(
            pf,
            rg_idx,
            &wanted,
            group_columns(&groups)
                .into_iter()
                .chain([Some(ts_col_idx), dur_col_idx]),
        )?;
        let timestamps = src.timestamps(pf, rg_idx, ts_col_idx)?;
        // Window offsets were written by the recorder relative to the row's
        // own timestamp, which is what `read_timestamps` now returns — so the
        // column this reconstructs windows against and the column the point is
        // emitted at are the same one. They were not while the read path
        // snapped, which is why this used to decode the column a second time.
        // Per-snapshot collection duration for the fleet fallback window.
        let durations = dur_col_idx.map(|c| src.u64s(pf, rg_idx, c)).transpose()?;
        let occupants = src.occupants(pf, rg_idx, &groups)?;
        for g in &groups {
            let values = src.counter_values(pf, rg_idx, g.col_idx, g.float)?;
            debug_assert_eq!(
                values.len(),
                timestamps.len(),
                "row count mismatch in row group"
            );
            let begins = g.begin_col.map(|c| src.i64s(pf, rg_idx, c)).transpose()?;
            let widths = g.width_col.map(|c| src.u64s(pf, rg_idx, c)).transpose()?;
            for (row, ts_opt) in timestamps.iter().enumerate() {
                if let (Some(ts), true) = (ts_opt, values.present(row)) {
                    let base = *ts;
                    if base >= start_ns && base <= end_ns {
                        let Some(i) = g.series(occupants.as_ref().map(|o| o.as_slice()), row)
                        else {
                            continue;
                        };
                        // One timestamp, both modes: the row's own. `raw`
                        // still selects point PLACEMENT in the streaming
                        // layer (see `Placement`), but there is no longer a
                        // second, rounded timestamp for it to choose between.
                        ts_acc[i].push(base);
                        values.push_counter(row, &mut val_acc[i]);
                        if let Some(w) = win_acc[i].as_mut() {
                            let bo = begins.as_ref().and_then(|b| b.get(row).copied()).flatten();
                            let wd = widths.as_ref().and_then(|x| x.get(row).copied()).flatten();
                            let dur = durations
                                .as_ref()
                                .and_then(|d| d.get(row).copied())
                                .flatten();
                            w.push(resolve_window(base, bo, wd, dur));
                        }
                    }
                }
            }
        }
    }

    Ok(Counters {
        series: cols
            .into_iter()
            .zip(ts_acc)
            .zip(val_acc)
            .zip(win_acc)
            .filter(|(((_, ts), _), _)| !ts.is_empty())
            .map(|(((col, timestamps), values), windows)| Counter {
                labels: col.labels,
                timestamps,
                values,
                windows,
            })
            .collect(),
    })
}

// ─── Gauge reader ─────────────────────────────────────────────────────────────

fn read_gauges(
    pf: &ParquetSource,
    name: &str,
    filter: &Labels,
    start_ns: u64,
    end_ns: u64,
) -> Result<Gauges, Box<dyn Error>> {
    let ts_col_idx = pf
        .meta
        .schema()
        .index_of("timestamp")
        .map_err(|_| "missing timestamp")?;
    // Snapshot collection duration for the fleet fallback window (see read_counters).
    let dur_col_idx = pf.meta.schema().index_of("duration").ok();
    let num_rgs = pf.meta.metadata().num_row_groups();

    let cols: Vec<ColDesc> = pf
        .columns()
        .iter()
        .filter(|c| {
            c.kind.is_gauge()
                && c.name == name
                && (filter.inner.is_empty() || c.labels.matches(filter))
        })
        .cloned()
        .collect();
    if cols.is_empty() {
        return Ok(Gauges { series: vec![] });
    }
    let groups = plan_reads(pf, &cols);
    let wanted = wanted_occupants(&groups);

    let mut ts_acc: Vec<Vec<u64>> = vec![Vec::new(); cols.len()];
    let mut val_acc: Vec<GaugeValues> = cols
        .iter()
        .map(|c| match c.kind {
            ColKind::FloatGauge => GaugeValues::Float(Vec::new()),
            _ => GaugeValues::Int(Vec::new()),
        })
        .collect();
    let mut win_acc: Vec<Option<Vec<(u64, u64)>>> = cols
        .iter()
        .map(|c| {
            if (c.begin_col.is_some() && c.width_col.is_some()) || dur_col_idx.is_some() {
                Some(Vec::new())
            } else {
                None
            }
        })
        .collect();

    for rg_idx in 0..num_rgs {
        match rg_classify(
            pf.meta.metadata().row_group(rg_idx),
            ts_col_idx,
            start_ns,
            end_ns,
        ) {
            RgClass::Before | RgClass::After => continue,
            _ => {}
        }
        let src = RowSource::for_occupants(
            pf,
            rg_idx,
            &wanted,
            group_columns(&groups)
                .into_iter()
                .chain([Some(ts_col_idx), dur_col_idx]),
        )?;
        let timestamps = src.timestamps(pf, rg_idx, ts_col_idx)?;
        // See read_counters: the window anchor and the emitted point are the
        // same timestamp now that nothing rounds it.
        let durations = dur_col_idx.map(|c| src.u64s(pf, rg_idx, c)).transpose()?;
        let occupants = src.occupants(pf, rg_idx, &groups)?;
        for g in &groups {
            let values = src.gauge_values(pf, rg_idx, g.col_idx, g.float)?;
            debug_assert_eq!(
                values.len(),
                timestamps.len(),
                "row count mismatch in row group"
            );
            let begins = g.begin_col.map(|c| src.i64s(pf, rg_idx, c)).transpose()?;
            let widths = g.width_col.map(|c| src.u64s(pf, rg_idx, c)).transpose()?;
            for (row, ts_opt) in timestamps.iter().enumerate() {
                if let (Some(ts), true) = (ts_opt, values.present(row)) {
                    let base = *ts;
                    if base >= start_ns && base <= end_ns {
                        let Some(i) = g.series(occupants.as_ref().map(|o| o.as_slice()), row)
                        else {
                            continue;
                        };
                        // One timestamp, both modes: the row's own. `raw`
                        // still selects point PLACEMENT in the streaming
                        // layer (see `Placement`), but there is no longer a
                        // second, rounded timestamp for it to choose between.
                        ts_acc[i].push(base);
                        values.push_gauge(row, &mut val_acc[i]);
                        if let Some(w) = win_acc[i].as_mut() {
                            let bo = begins.as_ref().and_then(|b| b.get(row).copied()).flatten();
                            let wd = widths.as_ref().and_then(|x| x.get(row).copied()).flatten();
                            let dur = durations
                                .as_ref()
                                .and_then(|d| d.get(row).copied())
                                .flatten();
                            w.push(resolve_window(base, bo, wd, dur));
                        }
                    }
                }
            }
        }
    }

    Ok(Gauges {
        series: cols
            .into_iter()
            .zip(ts_acc)
            .zip(val_acc)
            .zip(win_acc)
            .filter(|(((_, ts), _), _)| !ts.is_empty())
            .map(|(((col, timestamps), values), windows)| Gauge {
                labels: col.labels,
                timestamps,
                values,
                windows,
            })
            .collect(),
    })
}

// ─── Histogram cursor ─────────────────────────────────────────────────────────

/// Streams histogram rows from a parquet file one row group at a time.
/// Assumes row groups appear in chronological timestamp order, which
/// metriken-exposition guarantees. Rows within each row group are sorted
/// by (timestamp, series_idx) before being buffered.
struct ParquetHistogramCursor {
    pf: Arc<ParquetSource>,
    /// Per series (column), its [`HistogramRow::scale`].
    scales: Vec<f64>,
    ts_col_idx: usize,
    start_ns: u64,
    end_ns: u64,
    /// The columns to decode and the series their rows belong to, indexing
    /// the pre-filtered histogram columns for this metric (series order).
    groups: Vec<ReadGroup>,
    /// The overflow counters' columns, their series indexing
    /// `overflow_of`.
    overflow_groups: Vec<ReadGroup>,
    /// Per overflow counter: the histogram series it belongs to, each with
    /// that histogram column's highest finite bound. One series' columns
    /// can be several (one per bound), each read at its own rows.
    overflow_of: Vec<Vec<(usize, f64)>>,
    /// In a long segment, the occupants this stream reads, for pruning.
    wanted: Vec<u64>,
    /// Overlapping row group indices remaining to process.
    rg_queue: std::collections::VecDeque<usize>,
    /// Buffered rows from the current row group (sorted, ready to yield).
    pending: std::collections::VecDeque<HistogramRow>,
}

impl ParquetHistogramCursor {
    /// Load the next overlapping row group into `self.pending`.
    /// Returns false if no more row groups remain.
    fn fill_next_rg(&mut self) -> bool {
        while let Some(rg_idx) = self.rg_queue.pop_front() {
            // A long read of few occupants decodes only their pages.
            let Ok(src) = RowSource::for_occupants(
                &self.pf,
                rg_idx,
                &self.wanted,
                group_columns(&self.groups)
                    .into_iter()
                    .chain(group_columns(&self.overflow_groups))
                    .chain([Some(self.ts_col_idx)]),
            ) else {
                continue;
            };
            let Ok(timestamps) = src.timestamps(&self.pf, rg_idx, self.ts_col_idx) else {
                continue;
            };

            let mut rg_rows: Vec<HistogramRow> = Vec::new();
            let Ok(occupants) = src.occupants(&self.pf, rg_idx, &self.groups) else {
                continue;
            };
            let overflows = self.overflows(&src, rg_idx, occupants.as_ref().map(|o| o.as_slice()));

            for g in &self.groups {
                let key = CacheKey {
                    source_id: self.pf.id,
                    column_idx: g.col_idx,
                    row_group_idx: rg_idx,
                };

                let snapshots: Arc<Vec<Option<HistogramSnapshot>>> =
                    if let RowSource::Selected(cols) = &src {
                        match cols
                            .get(&g.col_idx)
                            .and_then(|a| a.as_any().downcast_ref::<ListArray>())
                        {
                            Some(list) => Arc::new(snapshots_of(list)),
                            None => continue,
                        }
                    } else if let Some(pool) = self.pf.pool() {
                        if let Some(cached) = pool.get_histogram_snapshots(key) {
                            cached
                        } else {
                            let decoded = Arc::new(self.decode_histogram_column(rg_idx, g.col_idx));
                            pool.put_histogram_snapshots(key, Arc::clone(&decoded));
                            decoded
                        }
                    } else {
                        Arc::new(self.decode_histogram_column(rg_idx, g.col_idx))
                    };

                for (row, (ts_opt, snap)) in timestamps.iter().zip(snapshots.iter()).enumerate() {
                    let (Some(ts), Some(snap)) = (ts_opt, snap) else {
                        continue;
                    };
                    if *ts < self.start_ns || *ts > self.end_ns {
                        continue;
                    }
                    let Some(si) = g.series(occupants.as_ref().map(|o| o.as_slice()), row) else {
                        continue;
                    };
                    rg_rows.push(HistogramRow {
                        series_idx: si,
                        timestamp: *ts,
                        resumes: false,
                        snapshot: snap.clone(),
                        overflow: overflows.get(&(row, si)).copied(),
                        scale: self.scales[si],
                    });
                }
            }

            if !rg_rows.is_empty() {
                rg_rows.sort_unstable_by_key(|r| (r.timestamp, r.series_idx));
                self.pending.extend(rg_rows);
                return true;
            }
        }
        false
    }

    /// The overflow of each `(row, histogram series)` in row group
    /// `rg_idx` whose overflow counter has a value there. Empty when no
    /// series has an overflow counter, or one does not read (that row group
    /// then reads as without an overflow).
    fn overflows(
        &self,
        src: &RowSource,
        rg_idx: usize,
        occupants: Option<&[Option<u64>]>,
    ) -> HashMap<(usize, usize), Overflow> {
        let mut out = HashMap::new();
        for g in &self.overflow_groups {
            let Ok(values) = src.counter_values(&self.pf, rg_idx, g.col_idx, g.float) else {
                continue;
            };
            for row in 0..values.len() {
                let (Some(count), Some(i)) = (values.as_f64(row), g.series(occupants, row)) else {
                    continue;
                };
                for &(si, bound) in &self.overflow_of[i] {
                    out.insert((row, si), Overflow { count, bound });
                }
            }
        }
        out
    }

    /// Decode all rows for one histogram column in one row group.
    /// Returns an empty Vec on panic or read error (the streaming operator
    /// will then see no data for that column in that row group).
    fn decode_histogram_column(
        &self,
        rg_idx: usize,
        col_idx: usize,
    ) -> Vec<Option<HistogramSnapshot>> {
        let parquet_schema = self.pf.meta.metadata().file_metadata().schema_descr_ptr();
        let Ok(reader) = self
            .pf
            .build_batch_reader(rg_idx, ProjectionMask::roots(&parquet_schema, [col_idx]))
        else {
            return Vec::new();
        };

        let rg_idx_captured = rg_idx;
        let col_idx_captured = col_idx;
        let source_id_captured = self.pf.id;
        let decode_result = catch_decode_panic(|| {
            let mut out = Vec::new();
            reserve_rows(
                &mut out,
                self.pf.meta.metadata().row_group(rg_idx).num_rows(),
            );
            for batch_result in reader {
                let batch = match batch_result {
                    Ok(b) => b,
                    Err(e) => {
                        tracing::warn!(
                            rg_idx = rg_idx_captured,
                            col_idx = col_idx_captured,
                            source_id = source_id_captured,
                            error = %e,
                            "aborting histogram read on parquet error",
                        );
                        break;
                    }
                };
                let list = batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<ListArray>()
                    .expect("histogram column is not List");
                out.extend(snapshots_of(list));
            }
            out
        });

        match decode_result {
            Ok(mut out) => {
                out.shrink_to_fit();
                out
            }
            Err(panic_msg) => {
                tracing::error!(
                    rg_idx,
                    col_idx,
                    source_id = self.pf.id,
                    panic = %panic_msg,
                    "parquet decode panic reading histogram; returning empty data for this row group",
                );
                Vec::new()
            }
        }
    }
}

impl Iterator for ParquetHistogramCursor {
    type Item = HistogramRow;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(row) = self.pending.pop_front() {
                return Some(row);
            }
            if !self.fill_next_rg() {
                return None;
            }
        }
    }
}

// ─── Histogram snapshot helper ────────────────────────────────────────────────

/// One snapshot per row of a histogram list column; `None` for a null cell.
///
/// A null cell is a row where the series has no value (a wide table's column
/// for a member absent that tick), not a histogram of zeros. Reading it as
/// zeros made the series' next value count as an increase from zero, so a
/// member's first reading was counted in full or not at all depending on
/// whether an earlier row of the same segment held a null for it.
///
/// Each row is read from the list's value offsets straight out of the child
/// buffer. `ListArray::iter` allocates a sliced child array per row; not
/// doing so took 10 to 12% off a histogram query over a 9.6 h recording.
fn snapshots_of(list: &ListArray) -> Vec<Option<HistogramSnapshot>> {
    use arrow::array::Array;
    let Some(values) = list.values().as_any().downcast_ref::<UInt64Array>() else {
        return vec![None; list.len()];
    };
    // `value_offsets()` index into `list.values()`, which slicing the list does
    // not slice; the child's `values()` and `nulls()` are already shifted by the
    // child's own offset. So a sliced list and a sliced child both index correctly.
    let buckets = values.values();
    let bucket_nulls = values.nulls().filter(|n| n.null_count() > 0);
    let offsets = list.value_offsets();
    (0..list.len())
        .map(|row| {
            if list.is_null(row) {
                return None;
            }
            let (start, end) = (offsets[row] as usize, offsets[row + 1] as usize);
            Some(match bucket_nulls {
                None => raw_to_sparse_cumulative(buckets[start..end].iter().copied()),
                Some(nulls) => raw_to_sparse_cumulative((start..end).map(|i| {
                    if nulls.is_valid(i) {
                        buckets[i]
                    } else {
                        0
                    }
                })),
            })
        })
        .collect()
}

/// Convert raw bucket counts (individual counts per bucket) into a sparse
/// cumulative prefix-sum snapshot. Only non-zero buckets are stored; a null
/// bucket counts as zero.
fn raw_to_sparse_cumulative(buckets: impl Iterator<Item = u64>) -> HistogramSnapshot {
    let mut index = Vec::new();
    let mut count = Vec::new();
    let mut running = 0u64;
    for (i, v) in buckets.enumerate() {
        if v > 0 {
            running = running.saturating_add(v);
            index.push(i as u32);
            count.push(running);
        }
    }
    HistogramSnapshot { index, count }
}

#[cfg(test)]
mod snapshots_of_tests {
    use super::*;
    use arrow::array::{Array, ArrayRef, Int64Array};
    use arrow::buffer::{NullBuffer, OffsetBuffer};
    use arrow::datatypes::{DataType, Field};

    /// The conversion as it was, through `ListArray::iter`: the oracle.
    fn reference(list: &ListArray) -> Vec<Option<(Vec<u32>, Vec<u64>)>> {
        list.iter()
            .map(|value| {
                value.and_then(|lv| {
                    lv.as_any().downcast_ref::<UInt64Array>().map(|arr| {
                        let (mut index, mut count, mut running) = (Vec::new(), Vec::new(), 0u64);
                        for (i, v) in arr.iter().enumerate() {
                            let v = v.unwrap_or(0);
                            if v > 0 {
                                running = running.saturating_add(v);
                                index.push(i as u32);
                                count.push(running);
                            }
                        }
                        (index, count)
                    })
                })
            })
            .collect()
    }

    fn converted(list: &ListArray) -> Vec<Option<(Vec<u32>, Vec<u64>)>> {
        snapshots_of(list)
            .into_iter()
            .map(|s| s.map(|s| (s.index, s.count)))
            .collect()
    }

    /// xorshift64*, so the cases are reproducible without a dependency.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    /// A random list column: null rows, empty rows, null and zero buckets,
    /// counts that saturate, a child array sliced from a larger one, and the
    /// list itself sliced at a non-zero offset.
    /// Returns the list and whether its child and the list itself were sliced.
    fn random_list(rng: &mut Rng) -> (ListArray, bool, bool) {
        let rows = rng.below(12) as usize;
        let child_nulls = rng.below(3) == 0;
        let lead = rng.below(4) as usize;
        let mut vals: Vec<Option<u64>> = (0..lead).map(|_| Some(rng.next())).collect();
        let mut offsets = vec![0i32];
        let mut valid = Vec::with_capacity(rows);
        for _ in 0..rows {
            let is_null = rng.below(4) == 0;
            valid.push(!is_null);
            // A null row may still own child values; the reader must skip them.
            let len = if rng.below(5) == 0 {
                0
            } else {
                rng.below(10) as usize
            };
            for _ in 0..len {
                vals.push(match rng.below(8) {
                    0..=2 => Some(0),
                    3 if child_nulls => None,
                    4 => Some(u64::MAX - rng.below(3)),
                    _ => Some(rng.below(1000)),
                });
            }
            offsets.push((vals.len() - lead) as i32);
        }
        let trail = rng.below(4) as usize;
        vals.extend((0..trail).map(|_| Some(rng.next())));
        let child_len = vals.len() - lead - trail;
        // A null bucket's slot holds a non-zero value, as nothing guarantees
        // it is zero.
        let bucket_nulls = vals.iter().map(Option::is_some).collect::<Vec<_>>();
        let raw = vals.iter().map(|v| v.unwrap_or(7)).collect::<Vec<_>>();
        let child: ArrayRef = Arc::new(
            UInt64Array::new(raw.into(), Some(NullBuffer::from(bucket_nulls)))
                .slice(lead, child_len),
        );
        let nulls = (rng.below(2) == 0).then(|| NullBuffer::from(valid));
        let list = ListArray::new(
            Arc::new(Field::new("item", DataType::UInt64, true)),
            OffsetBuffer::new(offsets.into()),
            child,
            nulls,
        );
        let sliced_child = lead + trail > 0;
        if rows > 1 && rng.below(2) == 0 {
            let start = 1 + rng.below(rows as u64 - 1) as usize;
            let len = rng.below((rows - start) as u64 + 1) as usize;
            (list.slice(start, len), sliced_child, true)
        } else {
            (list, sliced_child, false)
        }
    }

    #[test]
    fn matches_the_iterating_conversion() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        // Null rows, empty rows, sliced children, sliced lists.
        let mut seen = [0usize; 4];
        for case in 0..20_000 {
            let (list, sliced_child, sliced_list) = random_list(&mut rng);
            for r in 0..list.len() {
                if list.is_null(r) {
                    seen[0] += 1;
                } else if list.value_length(r) == 0 {
                    seen[1] += 1;
                }
            }
            seen[2] += usize::from(sliced_child);
            seen[3] += usize::from(sliced_list && list.value_offsets()[0] > 0);
            assert_eq!(converted(&list), reference(&list), "case {case}");
        }
        assert!(
            seen.iter().all(|&n| n > 100),
            "cases did not cover {seen:?}"
        );
    }

    #[test]
    fn a_child_that_is_not_u64_reads_as_null_rows() {
        let list = ListArray::new(
            Arc::new(Field::new("item", DataType::Int64, true)),
            OffsetBuffer::new(vec![0i32, 2, 2, 3].into()),
            Arc::new(Int64Array::from(vec![1, 2, 3])),
            None,
        );
        assert_eq!(converted(&list), vec![None, None, None]);
        assert_eq!(converted(&list), reference(&list));
    }
}

#[cfg(test)]
mod occupant_rows_tests {
    use super::*;

    /// Each occupant's rows, ascending, from one flat vector.
    #[test]
    fn rows_are_grouped_by_occupant_in_order() {
        let occupants = [Some(7), Some(3), None, Some(7), Some(3), Some(9), Some(7)];
        let index = OccupantRows::build(&occupants);
        assert_eq!(index.get(&7), Some(&[0u32, 3, 6][..]));
        assert_eq!(index.get(&3), Some(&[1u32, 4][..]));
        assert_eq!(index.get(&9), Some(&[5u32][..]));
        assert_eq!(index.get(&1), None);
        assert_eq!(index.rows.len(), 6);
    }

    /// Without a pool, a long segment's index is built from its occupant
    /// column.
    #[test]
    fn without_a_pool_the_index_is_built() {
        use arrow::array::{ArrayRef, UInt64Array};
        use arrow::datatypes::{DataType, Field, Schema};
        use arrow::record_batch::RecordBatch;
        use parquet::arrow::ArrowWriter;
        use parquet::file::metadata::KeyValue;
        use parquet::file::properties::WriterProperties;
        let schema = Arc::new(Schema::new(vec![
            Field::new("timestamp", DataType::UInt64, false),
            Field::new(crate::long::OCCUPANT_COLUMN, DataType::UInt64, true),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(UInt64Array::from(vec![1u64, 1, 2, 2])) as ArrayRef,
                Arc::new(UInt64Array::from(vec![5u64, 6, 5, 6])) as ArrayRef,
            ],
        )
        .unwrap();
        let props = WriterProperties::builder()
            .set_key_value_metadata(Some(vec![KeyValue::new(
                crate::long::LAYOUT_KEY.to_string(),
                crate::long::LAYOUT_LONG.to_string(),
            )]))
            .build();
        let mut buf = Vec::new();
        let mut w = ArrowWriter::try_new(&mut buf, schema, Some(props)).unwrap();
        w.write(&batch).unwrap();
        w.close().unwrap();
        let src = ParquetSource::open_bytes(buf.into()).unwrap();
        assert!(src.pool.is_none());
        let index = src.occupant_rows(0).unwrap();
        assert_eq!(index.get(&5), Some(&[0u32, 2][..]));
        assert_eq!(index.get(&6), Some(&[1u32, 3][..]));
    }

    /// A footer's row count that is negative or huge reserves at most
    /// `RESERVE_ROWS_MAX` rather than failing.
    #[test]
    fn a_corrupt_row_count_reserves_nothing() {
        for rows in [-1i64, i64::MAX, 1 << 60] {
            let mut v: Vec<Option<u64>> = Vec::new();
            reserve_rows(&mut v, rows);
            assert!(v.capacity() <= RESERVE_ROWS_MAX, "{rows}: {}", v.capacity());
        }
    }

    /// A column decoded for the pool has no spare capacity, whatever the
    /// number of batches it was read in.
    #[test]
    fn a_decoded_column_is_sized_to_its_row_group() {
        use arrow::array::{ArrayRef, UInt64Array};
        use arrow::datatypes::{DataType, Field, Schema};
        use arrow::record_batch::RecordBatch;
        use parquet::arrow::ArrowWriter;
        let schema = Arc::new(Schema::new(vec![Field::new("v", DataType::UInt64, true)]));
        let values: Vec<u64> = (0..20_000).collect();
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(UInt64Array::from(values)) as ArrayRef],
        )
        .unwrap();
        let mut buf = Vec::new();
        let mut w = ArrowWriter::try_new(&mut buf, schema, None).unwrap();
        w.write(&batch).unwrap();
        w.close().unwrap();
        let pool = BufferPool::new(64 << 20);
        let src = ParquetSource::open_bytes_with_pool_id(buf.into(), pool, 1).unwrap();
        let col = read_counter_values_per_rg(&src, 0, 0).unwrap();
        assert_eq!(col.len(), 20_000);
        assert_eq!(col.capacity(), col.len());
    }
}

#[cfg(test)]
mod schema_tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use arrow::array::{ArrayRef, Int64Array};
    use arrow::datatypes::{DataType, Field, Schema};
    use arrow::record_batch::RecordBatch;
    use parquet::arrow::ArrowWriter;
    use parquet::basic::Compression;
    use parquet::file::metadata::KeyValue;
    use parquet::file::properties::WriterProperties;

    use super::*;

    /// Minimal parquet writer for timestamp-jitter tests: a `timestamp`
    /// UInt64 column set to exactly `raw` (no grid alignment) plus one dummy
    /// gauge column, mirroring the schema shape `FixtureBuilder` produces but
    /// without its "timestamp = tick * interval" grid assumption.
    fn build_parquet_with_timestamps(raw: &[u64], sampling_interval_ms: u64) -> Vec<u8> {
        let schema = Arc::new(Schema::new(vec![
            Field::new("timestamp", DataType::UInt64, false),
            Field::new("dummy_gauge", DataType::Int64, true).with_metadata(HashMap::from([
                ("metric".to_string(), "dummy_gauge".to_string()),
                ("metric_type".to_string(), "gauge".to_string()),
            ])),
        ]));

        let kv = vec![KeyValue {
            key: "sampling_interval_ms".to_string(),
            value: Some(sampling_interval_ms.to_string()),
        }];
        let props = WriterProperties::builder()
            .set_compression(Compression::UNCOMPRESSED)
            .set_key_value_metadata(Some(kv))
            .build();

        let mut buf = Vec::new();
        let mut writer = ArrowWriter::try_new(&mut buf, schema.clone(), Some(props)).unwrap();

        let ts_array = Arc::new(UInt64Array::from(raw.to_vec())) as ArrayRef;
        let gauge_array = Arc::new(Int64Array::from(vec![0i64; raw.len()])) as ArrayRef;
        let batch = RecordBatch::try_new(schema, vec![ts_array, gauge_array]).unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();
        buf
    }

    /// The parsed schema is computed once per source and reused.
    ///
    /// Every "for each metric name" loop -- `total_series_count`, `has_metric`,
    /// a dashboard deciding which service templates a recording needs -- goes
    /// through a per-name lookup, and each lookup used to re-walk every field
    /// in the file. That made those loops O(names x columns): ~540ms on a real
    /// 950-column recording, paid per call with nothing memoised.
    ///
    /// Slice identity is the assertion because it proves the parse did not
    /// repeat; a timing budget would be flaky on a loaded machine.
    #[test]
    fn the_parsed_schema_is_parsed_once() {
        let bytes = build_parquet_with_timestamps(&[1_000_000_000, 2_000_000_000], 1000);
        let source = ParquetSource::open_bytes(bytes.into()).expect("fixture parquet is valid");

        let first = source.columns().as_ptr();
        let second = source.columns().as_ptr();
        assert_eq!(
            first, second,
            "columns() re-parsed the schema instead of reusing the cached parse"
        );

        // The cached parse still answers the questions built on it.
        assert_eq!(
            source.names_of(|k| matches!(k, ColKind::Gauge)),
            vec!["dummy_gauge".to_string()]
        );
        assert_eq!(
            source.labels_of("dummy_gauge", |k| matches!(k, ColKind::Gauge)),
            vec![std::collections::BTreeMap::new()]
        );
    }

    /// A parquet with no `timestamp` column at all.
    ///
    /// This is the one case where the call sites disagree. They all resolve
    /// the same column -- `index_of("timestamp")` -- but differ in what they
    /// do when it is missing: the readers bail (`.ok()?`,
    /// `.map_err(..)?`) while the schema helpers fall back to `usize::MAX`.
    /// The cache uses the fallback, and `parse_schema` spends the index
    /// solely on skipping that column, so the sites that would have
    /// disagreed never reach the cached parse -- they return before touching
    /// it. This pins that reasoning.
    #[test]
    fn a_source_with_no_timestamp_column_still_parses_and_reads_nothing() {
        let schema = Arc::new(Schema::new(vec![Field::new(
            "lonely_gauge",
            DataType::Int64,
            true,
        )
        .with_metadata(HashMap::from([
            ("metric".to_string(), "lonely_gauge".to_string()),
            ("metric_type".to_string(), "gauge".to_string()),
        ]))]));

        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![Arc::new(Int64Array::from(vec![1i64, 2])) as ArrayRef],
        )
        .unwrap();

        let mut buf: Vec<u8> = Vec::new();
        let props = WriterProperties::builder()
            .set_compression(Compression::UNCOMPRESSED)
            .build();
        let mut w = ArrowWriter::try_new(&mut buf, schema, Some(props)).unwrap();
        w.write(&batch).unwrap();
        w.close().unwrap();

        let source = ParquetSource::open_bytes(buf.into()).expect("a parquet without a timestamp");

        // The schema helpers see the column, because nothing was skipped.
        assert_eq!(
            source.names_of(|k| matches!(k, ColKind::Gauge)),
            vec!["lonely_gauge".to_string()]
        );
        // And the cache is still a cache.
        assert_eq!(source.columns().as_ptr(), source.columns().as_ptr());

        // The readers bail before they would consult it.
        assert!(read_gauges(&source, "lonely_gauge", &Labels::default(), 0, u64::MAX).is_err());
    }
}

#[cfg(test)]
mod interval_tests {
    use std::sync::Arc;

    use super::MultiParquetSource;
    use crate::labels::Labels;
    use crate::memory::Memory;
    use crate::source::DataSource;
    use crate::types::Counter;

    fn file(interval_ms: u64, name: &str) -> Arc<dyn DataSource> {
        let mut m = Memory::new(interval_ms);
        m.add_counter(
            name,
            Counter {
                labels: Labels::default(),
                timestamps: vec![0, interval_ms * 1_000_000],
                values: vec![0, 1].into(),
                windows: None,
            },
        );
        Arc::new(m)
    }

    /// A counter's interval is that of the slowest file holding it; the
    /// source's own is the finest file's.
    #[test]
    fn counter_interval_is_the_slowest_holding_file() {
        let source = MultiParquetSource {
            files: vec![
                (file(1000, "fast"), Labels::default()),
                (file(10_000, "slow"), Labels::default()),
                (file(5_000, "slow"), Labels::default()),
            ],
        };
        assert_eq!(source.interval(), 1.0);
        assert_eq!(source.counter_interval("slow"), 10.0);
        assert_eq!(source.counter_interval("fast"), 1.0);
        assert_eq!(source.counter_interval("absent"), 1.0);
    }

    /// With no files, the interval is 1.0, as for the other sources holding
    /// no table.
    #[test]
    fn no_files_interval_is_one_second() {
        let source = MultiParquetSource { files: Vec::new() };
        assert_eq!(source.interval(), 1.0);
        assert_eq!(source.histogram_interval("h"), 1.0);
        assert_eq!(source.counter_interval("c"), 1.0);
    }

    /// Each counter series carries its own file's interval.
    #[test]
    fn counter_series_carry_their_files_interval() {
        let source = MultiParquetSource {
            files: vec![
                (file(1000, "c"), Labels::default()),
                (file(10_000, "c"), Labels::default()),
            ],
        };
        let mut got: Vec<Option<f64>> = source
            .counter_streams("c", &Labels::default(), 0, u64::MAX)
            .unwrap()
            .iter()
            .map(|s| s.interval)
            .collect();
        got.sort_by(|a, b| a.partial_cmp(b).unwrap());
        assert_eq!(got, vec![Some(1.0), Some(10.0)]);
    }

    /// A histogram's interval is that of the slowest file holding it.
    #[test]
    fn histogram_interval_is_the_slowest_holding_file() {
        let file = |interval_ms: u64| -> Arc<dyn DataSource> {
            let mut m = Memory::new(interval_ms);
            m.add_histogram(
                "h",
                crate::types::Histogram {
                    labels: Labels::default(),
                    config: ::histogram::Config::new(4, 10).unwrap(),
                    timestamps: Vec::new(),
                    snapshots: Vec::new(),
                },
            );
            Arc::new(m)
        };
        let source = MultiParquetSource {
            files: vec![
                (file(1000), Labels::default()),
                (file(10_000), Labels::default()),
            ],
        };
        assert_eq!(source.histogram_interval("h"), 10.0);
        assert_eq!(source.histogram_interval("absent"), 1.0);
    }
    /// A series that carries a key its file's injected labels add keeps its
    /// own value under `exported_<key>`, on the series, stream and listing
    /// paths, and a matcher on `exported_<key>` is decided on the result.
    #[test]
    fn a_clashing_series_label_moves_to_exported() {
        let pairs = |p: &[(&str, &str)]| Labels {
            inner: p
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        };
        let mut m = Memory::new(1000);
        m.add_counter(
            "c",
            Counter {
                labels: pairs(&[("job", "a")]),
                timestamps: vec![0, 1_000_000_000],
                values: vec![0, 1].into(),
                windows: None,
            },
        );
        let source = MultiParquetSource {
            files: vec![(Arc::new(m) as Arc<dyn DataSource>, pairs(&[("job", "b")]))],
        };
        let moved = pairs(&[("job", "b"), ("exported_job", "a")]);
        let all = Labels::default();
        assert_eq!(
            source.counters("c", &all, 0, u64::MAX).unwrap().series[0].labels,
            moved
        );
        assert_eq!(
            source.counter_streams("c", &all, 0, u64::MAX).unwrap()[0].labels,
            moved
        );
        assert_eq!(source.counter_labels("c"), vec![moved.inner.clone()]);
        let own = pairs(&[("exported_job", "a")]);
        assert_eq!(
            source
                .counters("c", &own, 0, u64::MAX)
                .unwrap()
                .series
                .len(),
            1
        );
        let other = pairs(&[("exported_job", "z")]);
        assert!(source.counters("c", &other, 0, u64::MAX).is_none());
        assert!(source.counter_streams("c", &other, 0, u64::MAX).is_none());

        let mut m = Memory::new(1000);
        m.add_gauge(
            "g",
            crate::types::Gauge {
                labels: pairs(&[("job", "a")]),
                timestamps: vec![0],
                values: vec![1].into(),
                windows: None,
            },
        );
        m.add_histogram(
            "h",
            crate::types::Histogram {
                labels: pairs(&[("job", "a")]),
                config: ::histogram::Config::new(4, 10).unwrap(),
                timestamps: vec![0],
                snapshots: vec![crate::types::HistogramSnapshot {
                    index: vec![1],
                    count: vec![1],
                }],
            },
        );
        let source = MultiParquetSource {
            files: vec![(Arc::new(m) as Arc<dyn DataSource>, pairs(&[("job", "b")]))],
        };
        assert_eq!(
            source.gauges("g", &all, 0, u64::MAX).unwrap().series[0].labels,
            moved
        );
        assert!(source.gauges("g", &other, 0, u64::MAX).is_none());
        assert_eq!(source.gauge_labels("g"), vec![moved.inner.clone()]);
        let stream = source.histogram_stream("h", &all, 0, u64::MAX).unwrap();
        assert_eq!(stream.meta.series, vec![moved.clone()]);
        assert!(source.histogram_stream("h", &other, 0, u64::MAX).is_none());
        assert!(source.column_map()["g"].contains_key(&moved));

        // Two files whose series differ only in the key both inject: the
        // moved values keep them two series.
        let counter = |job: &str| -> Arc<dyn DataSource> {
            let mut m = Memory::new(1000);
            m.add_counter(
                "c",
                Counter {
                    labels: pairs(&[("job", job)]),
                    timestamps: vec![0],
                    values: vec![0].into(),
                    windows: None,
                },
            );
            Arc::new(m)
        };
        let source = MultiParquetSource {
            files: vec![
                (counter("a"), pairs(&[("job", "b")])),
                (counter("b"), pairs(&[("job", "b")])),
            ],
        };
        assert_eq!(source.series_count(), 2);
    }
}

#[cfg(test)]
mod holds_values_tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use arrow::array::{ArrayRef, UInt64Array};
    use arrow::datatypes::{DataType, Field, Schema};
    use arrow::record_batch::RecordBatch;
    use parquet::arrow::ArrowWriter;
    use parquet::file::properties::{EnabledStatistics, WriterProperties};

    use super::MultiParquetSource;
    use crate::buffer_pool::BufferPool;

    /// `holds_values` of counter `c`, written as `cells` (four rows) in row
    /// groups of `rows_per_group`, with or without statistics.
    fn holds_values(cells: [Option<u64>; 4], rows_per_group: usize, stats: bool) -> bool {
        let meta: HashMap<String, String> = [
            ("metric".to_string(), "c".to_string()),
            ("metric_type".to_string(), "counter".to_string()),
        ]
        .into();
        let schema = Arc::new(Schema::new(vec![
            Field::new("timestamp", DataType::UInt64, false),
            Field::new("c", DataType::UInt64, true).with_metadata(meta),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(UInt64Array::from(vec![1u64, 2, 3, 4])) as ArrayRef,
                Arc::new(UInt64Array::from(cells.to_vec())) as ArrayRef,
            ],
        )
        .unwrap();
        let props = WriterProperties::builder()
            .set_max_row_group_row_count(Some(rows_per_group))
            .set_statistics_enabled(if stats {
                EnabledStatistics::Chunk
            } else {
                EnabledStatistics::None
            })
            .build();
        let mut buf = Vec::new();
        let mut w = ArrowWriter::try_new(&mut buf, schema, Some(props)).unwrap();
        w.write(&batch).unwrap();
        w.close().unwrap();
        let src = MultiParquetSource::open_bytes_with_pool(buf, BufferPool::new(1 << 20)).unwrap();
        let refs = src.counter_column_refs();
        assert_eq!(refs.len(), 1, "one counter column");
        refs[0].position.holds_values
    }

    /// `duplicated_series("c")` of a file holding two counter columns of
    /// `c` that differ only by `unit` (a storage key), written as `a` and
    /// `b` (four rows) in row groups of `rows_per_group`, with or without
    /// statistics.
    fn duplicated(
        a: [Option<u64>; 4],
        b: [Option<u64>; 4],
        rows_per_group: usize,
        stats: bool,
    ) -> Vec<std::collections::BTreeMap<String, String>> {
        use crate::DataSource;
        let field = |column: &str, unit: &str| {
            let meta: HashMap<String, String> = [
                ("metric".to_string(), "c".to_string()),
                ("metric_type".to_string(), "counter".to_string()),
                ("unit".to_string(), unit.to_string()),
                ("cpu".to_string(), "0".to_string()),
            ]
            .into();
            Field::new(column, DataType::UInt64, true).with_metadata(meta)
        };
        let schema = Arc::new(Schema::new(vec![
            Field::new("timestamp", DataType::UInt64, false),
            field("0", "a"),
            field("1", "b"),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(UInt64Array::from(vec![1u64, 2, 3, 4])) as ArrayRef,
                Arc::new(UInt64Array::from(a.to_vec())) as ArrayRef,
                Arc::new(UInt64Array::from(b.to_vec())) as ArrayRef,
            ],
        )
        .unwrap();
        let props = WriterProperties::builder()
            .set_max_row_group_row_count(Some(rows_per_group))
            .set_statistics_enabled(if stats {
                EnabledStatistics::Chunk
            } else {
                EnabledStatistics::None
            })
            .build();
        let mut buf = Vec::new();
        let mut w = ArrowWriter::try_new(&mut buf, schema, Some(props)).unwrap();
        w.write(&batch).unwrap();
        w.close().unwrap();
        let src = MultiParquetSource::open_bytes_with_pool(buf, BufferPool::new(1 << 20)).unwrap();
        src.duplicated_series("c")
    }

    /// Two columns of one label set are a duplicate when the null counts
    /// show them holding values in one row: not when one follows the other
    /// (a series whose value type or bound changed), and not for an overlap
    /// the counts do not prove, or without statistics.
    #[test]
    fn columns_of_one_label_set_are_duplicated_where_their_rows_overlap() {
        let cpu = vec![std::collections::BTreeMap::from([(
            "cpu".to_string(),
            "0".to_string(),
        )])];
        let full = [Some(1), Some(2), Some(3), Some(4)];
        assert_eq!(duplicated(full, full, 4, true), cpu, "both in every row");
        assert_eq!(
            duplicated(
                [Some(1), Some(2), Some(3), None],
                [None, None, Some(3), Some(4)],
                4,
                true
            ),
            cpu,
            "five values in four rows"
        );
        let before = [Some(1), Some(2), None, None];
        let after = [None, None, Some(3), Some(4)];
        assert!(
            duplicated(before, after, 4, true).is_empty(),
            "one after the other"
        );
        assert!(
            duplicated(before, after, 2, true).is_empty(),
            "in two row groups"
        );
        assert!(
            duplicated(
                [Some(1), Some(2), None, None],
                [None, Some(2), None, None],
                4,
                true
            )
            .is_empty(),
            "an overlap the counts do not prove"
        );
        assert!(duplicated(full, full, 4, false).is_empty(), "no statistics");
    }

    /// A parquet column's labels follow the clash rule in the column listing
    /// under a file's injected labels.
    #[test]
    fn counter_columns_move_a_clashing_label_to_exported() {
        let meta: HashMap<String, String> = [
            ("metric".to_string(), "c".to_string()),
            ("metric_type".to_string(), "counter".to_string()),
            ("job".to_string(), "a".to_string()),
        ]
        .into();
        let schema = Arc::new(Schema::new(vec![
            Field::new("timestamp", DataType::UInt64, false),
            Field::new("c", DataType::UInt64, true).with_metadata(meta),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(UInt64Array::from(vec![1u64])) as ArrayRef,
                Arc::new(UInt64Array::from(vec![1u64])) as ArrayRef,
            ],
        )
        .unwrap();
        let mut buf = Vec::new();
        let mut w = ArrowWriter::try_new(&mut buf, schema, None).unwrap();
        w.write(&batch).unwrap();
        w.close().unwrap();
        let opened =
            MultiParquetSource::open_bytes_with_pool(buf, BufferPool::new(1 << 20)).unwrap();
        let child = opened.files[0].0.clone();
        let injected = crate::labels::Labels::from([("job", "b")]);
        let source = MultiParquetSource {
            files: vec![(child, injected)],
        };
        let moved = crate::labels::Labels::from([("job", "b"), ("exported_job", "a")]);
        assert_eq!(source.counter_columns()[0].1, moved);
    }

    /// Only a column whose every row group's statistics count all its rows
    /// as null holds no value: without statistics, or with values in a later
    /// row group only, it may.
    #[test]
    fn holds_values_is_false_only_when_statistics_say_every_cell_is_null() {
        assert!(!holds_values([None; 4], 4, true), "all null, one row group");
        assert!(
            !holds_values([None; 4], 2, true),
            "all null, two row groups"
        );
        assert!(holds_values([None; 4], 4, false), "no statistics");
        assert!(
            holds_values([None, None, Some(1), Some(2)], 2, true),
            "values in the second row group only"
        );
        assert!(
            holds_values([Some(1), None, None, None], 4, true),
            "one value"
        );
    }
}
