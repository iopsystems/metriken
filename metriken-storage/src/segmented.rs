//! [`SegmentedSource`]: an ordered list of parquet segments of one logical
//! table as one [`DataSource`]. Open is footer-only per segment; reads decode
//! only the row groups they touch, spliced in segment order. Same-identity
//! columns across segments are one series (unlike [`MultiParquetSource`], which
//! keeps each file's series apart). `metriken_query::SegmentedParquetReader`
//! queries one.

use std::collections::{BTreeMap, HashMap};
use std::error::Error;
use std::ops::Range;
use std::sync::Arc;

use bytes::Bytes;

use crate::histogram_stream::{HistKind, HistogramStream, HistogramStreamMeta};
use crate::labels::Labels;
use crate::parquet::MultiParquetSource;

use crate::buffer_pool::CacheKey;
use crate::types::{Counter, Counters, Gauge, Gauges};
use crate::{BufferPool, DataSource};

/// Where a segmented table's bytes come from, fetched on demand.
///
/// A reader used to be handed every segment's bytes up front and keep them
/// for its life, plus a parsed footer for each. On a long recording that is
/// the whole table resident before a query has asked for anything: measured
/// at 4.1 GB after building the dashboard of a 1.3 GB, ten-hour archive, of
/// which the segment bytes were 1.27 GB and parsed footers most of the rest.
/// With a store, open reads each segment once to build its catalog and
/// identity indexes and then lets it go; a query fetches the segments its
/// time range touches, and keeps them in the [`BufferPool`] within its budget.
///
/// Segments are in logical (time) order, so `idx` is a position, not an id.
pub trait SegmentStore: Send + Sync {
    /// How many segments the table has.
    fn len(&self) -> usize;

    /// The bytes of segment `idx`.
    ///
    /// `Ok(None)` means the segment no longer exists — a rolling buffer's
    /// retention took it since the store was built — and the reader skips
    /// it. `Err` is a read failure and is reported.
    fn bytes(&self, idx: usize) -> SegmentBytes;

    /// An id for segment `idx` that differs whenever the segment's bytes do,
    /// among this table's segments as the store presents them over time.
    /// `None` (the default) for a segment that can change under one id, such
    /// as one built from a live tail. A reader reopened with
    /// [`SegmentedSource::open_after`] reuses its predecessor's work
    /// for the leading segments whose ids match; only the segments before
    /// the first `None` are reused.
    fn key(&self, idx: usize) -> Option<u64> {
        let _ = idx;
        None
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Each segment's caller index as the container stores it, by position,
    /// for an open to read a segment's parts from without fetching it. A
    /// position past the end, or `None`, has no index, and that segment is
    /// fetched. Empty by default.
    ///
    /// A store may hand its indexes over once, so as not to hold them for
    /// the reader's life: a second call can return empty.
    fn caller_indexes(&self) -> Vec<Option<Arc<[u8]>>> {
        Vec::new()
    }
}

/// What [`SegmentStore::bytes`] returns: the segment, `None` if it is gone,
/// or the read failure.
pub type SegmentBytes = Result<Option<Bytes>, Box<dyn Error + Send + Sync>>;

/// Identity that varies with time: what a column's samples are attributed
/// to depends on when they were taken.
///
/// A table's column is a slot, and a slot changes hands — a task exits and
/// another lands in its place. The column's own labels say what the slot
/// meant when the segment was written, or, once identity leaves column
/// metadata, only which slot it is. The archive knows who held the slot and
/// when; this is how it tells the reader. The reader asks at open what
/// label sets each column can present as (for the identity indexes and the
/// listings), and at query time how to cut a column's samples into runs by
/// occupant. It never sees the index itself.
///
/// The filter question is the subtle one. A query's label filter is applied
/// inside a segment against column labels, and a key the relabelling
/// supplies (`comm`, say) is not on the column, so the segment would match
/// nothing. [`segment_filter`](Self::segment_filter) is where the
/// implementation turns such a filter into one the columns can answer, and
/// the reader applies the original filter to the relabelled runs afterwards.
/// A matcher of any operator on a supplied key must be taken off the
/// segment filter: a column that lacks the key compares as `""`, so a
/// negated matcher left on it, such as `k!=""`, fails every column.
pub trait ColumnRelabel: Send + Sync {
    /// Every label set a column of metric `name` with `labels` presents as
    /// over the recording, in first-appearance order. `None` leaves the
    /// column as it is.
    fn identities(&self, name: &str, labels: &Labels) -> Option<Vec<Labels>>;

    /// Cut a column's samples, taken at ascending `timestamps`, into runs
    /// that each present as one label set. The runs cover every sample, in
    /// order. `None` leaves the column as it is.
    fn split(&self, name: &str, labels: &Labels, timestamps: &[u64]) -> Option<Vec<Run>>;

    /// What one sample of the column presents as. `None` leaves it as it is.
    fn at(&self, name: &str, labels: &Labels, timestamp: u64) -> Option<Labels>;

    /// Whether each column presents as exactly one label set for every one
    /// of its samples, and every instance built over the same table returns
    /// that same set for the columns of a segment with a
    /// [`SegmentStore::key`]. A reader then reads one occupant of a long
    /// column without relabelling it, and a reader reopened with
    /// [`SegmentedSource::open_after`] keeps its predecessor's
    /// identities. Default: false.
    fn identities_are_fixed(&self) -> bool {
        false
    }

    /// The filter to ask a segment with, given the query's. Default: the
    /// query's own.
    fn segment_filter(&self, name: &str, filter: &Labels) -> Labels {
        let _ = name;
        filter.clone()
    }
}

/// One run of a relabelled column: the labels its samples present as, and
/// which samples (a range of indices into the column's own).
pub type Run = (Labels, Range<usize>);

/// A store over bytes already in memory: the tar archive, the tests, and
/// any caller that already holds every segment's bytes.
pub struct InMemorySegments(Vec<Bytes>);

impl InMemorySegments {
    pub fn new(segments: Vec<Vec<u8>>) -> Self {
        Self(segments.into_iter().map(Bytes::from).collect())
    }
}

impl SegmentStore for InMemorySegments {
    fn len(&self) -> usize {
        self.0.len()
    }

    fn bytes(&self, idx: usize) -> SegmentBytes {
        Ok(self.0.get(idx).cloned())
    }
}

/// What one open asks of a relabel and of the identity indexes, kept so
/// each is done once per column rather than once per segment: a relabel's
/// answer depends on the metric and the column's labels, not the segment.
///
/// A column's labels are copied once, into its entry, and the label sets it
/// presents as are shared (`Arc`) with every index built from them.
#[derive(Default)]
struct IdentityMemo {
    /// metric -> column labels -> what is known about the column.
    columns: hashbrown::HashMap<
        String,
        hashbrown::HashMap<Arc<Labels>, ColumnMemo, LabelsHash>,
        LabelsHash,
    >,
}

/// What [`IdentityMemo`] holds for one column of one metric.
struct ColumnMemo {
    /// The column's own labels, shared with the tables that name the column.
    own: Arc<Labels>,
    /// The sets the column presents as, once asked: its own, unless the
    /// relabel says otherwise.
    sets: Option<Arc<[Arc<Labels>]>>,
    /// Per [`Kind`], whether the column has been registered.
    registered: [bool; 3],
    /// The counter positions of its sets, once asked.
    positions: Option<Positions>,
}

/// The counter positions of a column's sets; `None` for a set the index
/// does not hold.
type Positions = Arc<[Option<usize>]>;

#[derive(Clone, Copy)]
enum Kind {
    Counter = 0,
    Gauge = 1,
    ColumnMap = 2,
}

impl IdentityMemo {
    /// The entry for a column of `name` with `labels`, made on first use.
    /// One hash of each key; the labels are copied only when the entry is
    /// made.
    fn column(&mut self, name: &str, labels: &Labels) -> &mut ColumnMemo {
        match self.columns.entry_ref(name).or_default().entry_ref(labels) {
            hashbrown::hash_map::EntryRef::Occupied(e) => e.into_mut(),
            hashbrown::hash_map::EntryRef::Vacant(e) => {
                let own = Arc::new(labels.clone());
                e.insert_with_key(
                    Arc::clone(&own),
                    ColumnMemo {
                        own,
                        sets: None,
                        registered: [false; 3],
                        positions: None,
                    },
                )
            }
        }
    }

    /// The column's own labels, shared.
    fn own(&mut self, name: &str, labels: &Labels) -> Arc<Labels> {
        Arc::clone(&self.column(name, labels).own)
    }

    /// The label sets a column of `name` with `labels` presents as: its
    /// own, unless the relabel says otherwise. Sets `unresolved` for a
    /// column naming an occupant the relabel did not describe.
    fn presents(
        &mut self,
        relabel: Option<&Arc<dyn ColumnRelabel>>,
        name: &str,
        labels: &Labels,
        unresolved: &mut bool,
    ) -> Arc<[Arc<Labels>]> {
        Self::sets_of(self.column(name, labels), relabel, name, unresolved)
    }

    /// [`presents`](Self::presents) for a column already looked up.
    fn sets_of(
        column: &mut ColumnMemo,
        relabel: Option<&Arc<dyn ColumnRelabel>>,
        name: &str,
        unresolved: &mut bool,
    ) -> Arc<[Arc<Labels>]> {
        if let Some(sets) = &column.sets {
            return Arc::clone(sets);
        }
        let labels: &Labels = &column.own;
        let sets: Arc<[Arc<Labels>]> = match relabel.and_then(|r| r.identities(name, labels)) {
            Some(sets) => sets.into_iter().map(Arc::new).collect(),
            None => {
                if relabel.is_some() && labels.inner.contains_key(crate::long::OCCUPANT_LABEL) {
                    *unresolved = true;
                }
                Arc::from([Arc::clone(&column.own)])
            }
        };
        column.sets = Some(Arc::clone(&sets));
        sets
    }

    /// Whether this is the first time `(kind, name, labels)` is seen.
    fn register(&mut self, kind: Kind, name: &str, labels: &Labels) -> bool {
        let seen = &mut self.column(name, labels).registered[kind as usize];
        !std::mem::replace(seen, true)
    }

    /// The positions in `identity` of the sets a counter column presents
    /// as. Ask after registering the column: the answer is kept, and a set
    /// not yet registered has no position.
    fn positions(
        &mut self,
        relabel: Option<&Arc<dyn ColumnRelabel>>,
        identity: &SeriesIdentity,
        name: &str,
        labels: &Labels,
        unresolved: &mut bool,
    ) -> Positions {
        let column = self.column(name, labels);
        if let Some(p) = &column.positions {
            return Arc::clone(p);
        }
        let sets = Self::sets_of(column, relabel, name, unresolved);
        let p: Positions = sets.iter().map(|l| identity.position(name, l)).collect();
        column.positions = Some(Arc::clone(&p));
        p
    }
}

/// One segment's columns as its footer lists them, before any relabel:
/// what a listing of the table folds ([`Listing::fold`]). The names index
/// (`crate::names`) stores it, so a listing can be built without the
/// segment.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct SegmentColumns {
    /// Integer counter columns.
    #[serde(with = "columns_serde")]
    pub counters: Vec<(String, Labels)>,
    /// Integer gauge columns.
    #[serde(with = "columns_serde")]
    pub gauges: Vec<(String, Labels)>,
    #[serde(with = "columns_serde")]
    pub histograms: Vec<(String, Labels)>,
    #[serde(with = "columns_serde")]
    pub gauge_histograms: Vec<(String, Labels)>,
    /// Each histogram's `(grouping_power, max_value_power)`.
    pub histogram_configs: BTreeMap<String, (u8, u8)>,
    pub gauge_histogram_configs: BTreeMap<String, (u8, u8)>,
    /// Float counter columns, listed as counters. Only a format 3 segment
    /// has any, so a reader that does not know this field refuses the
    /// segment before it would list without them.
    #[serde(with = "columns_serde")]
    pub float_counters: Vec<(String, Labels)>,
    /// Float gauge columns, listed as gauges.
    #[serde(with = "columns_serde")]
    pub float_gauges: Vec<(String, Labels)>,
}

impl SegmentColumns {
    /// The `(name, labels)` that more than one column of one kind carries,
    /// once each: a counter column counts with a float counter column, a
    /// gauge with a float gauge, as a listing counts them. Whether those
    /// columns overlap in rows is not known from the lists.
    pub(crate) fn duplicated(&self) -> Vec<(String, Labels)> {
        let kinds: [&[&Vec<(String, Labels)>]; 4] = [
            &[&self.counters, &self.float_counters],
            &[&self.gauges, &self.float_gauges],
            &[&self.histograms],
            &[&self.gauge_histograms],
        ];
        let mut out: Vec<(String, Labels)> = Vec::new();
        for lists in kinds {
            let mut seen: std::collections::HashSet<(&str, &Labels)> =
                std::collections::HashSet::new();
            for (name, labels) in lists.iter().flat_map(|l| l.iter()) {
                if !seen.insert((name, labels))
                    && !out.iter().any(|(n, l)| n == name && l == labels)
                {
                    out.push((name.clone(), labels.clone()));
                }
            }
        }
        out
    }

    /// `seg`'s columns, in its schema order. An error for a segment
    /// holding one histogram under two configs, which the segmented reader
    /// refuses.
    pub(crate) fn of(seg: &MultiParquetSource) -> Result<Self, Box<dyn Error>> {
        check_histogram_configs(seg, HistKind::Counting)?;
        check_histogram_configs(seg, HistKind::Gauge)?;
        Ok(Self {
            counters: seg.counter_columns(),
            gauges: seg.gauge_columns(),
            histograms: seg.histogram_columns_of(HistKind::Counting),
            gauge_histograms: seg.histogram_columns_of(HistKind::Gauge),
            histogram_configs: seg.histogram_configs_of(HistKind::Counting),
            gauge_histogram_configs: seg.histogram_configs_of(HistKind::Gauge),
            float_counters: seg.float_counter_columns(),
            float_gauges: seg.float_gauge_columns(),
        })
    }
}

/// One metric's columns by label set: what [`SegmentOpen::column_map`]
/// holds per metric.
pub(crate) type MetricColumns = Vec<(BTreeMap<String, String>, String)>;

/// What [`OpenState`] takes from one segment's footer besides its
/// [`SegmentColumns`]: the third frame of its names index (`crate::names`),
/// so a table can be opened without fetching its segments. Built from the
/// parsed footer by [`SegmentOpen::of`] on both paths, the writer's and a
/// reader's that has no index, so the two fold the same parts.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct SegmentOpen {
    /// Each counter column, located ([`MultiParquetSource::counter_column_refs`]).
    pub counter_refs: Vec<(String, BTreeMap<String, String>, crate::ColumnPosition)>,
    /// Each metric's columns by label set ([`DataSource::column_map`]),
    /// sorted.
    pub column_map: Vec<(String, MetricColumns)>,
    /// Each metric's units ([`DataSource::metric_units`]).
    pub units: Vec<(String, Vec<Option<String>>)>,
    /// The `(name, labels)` of [`SegmentColumns::duplicated`] whose columns
    /// the footer's statistics show holding values in one row
    /// ([`DataSource::duplicated_series`]).
    pub duplicated: Vec<(String, BTreeMap<String, String>)>,
    /// [`DataSource::file_metadata`], without `ARROW:schema`.
    pub file_metadata: BTreeMap<String, String>,
    /// [`DataSource::time_range`].
    pub span: Option<(u64, u64)>,
    /// [`DataSource::interval`].
    pub interval: f64,
}

impl SegmentOpen {
    /// The parts of `seg`, whose columns are `columns`.
    pub(crate) fn of(seg: &MultiParquetSource, columns: &SegmentColumns) -> Self {
        let names: std::collections::BTreeSet<&String> = [
            &columns.counters,
            &columns.gauges,
            &columns.histograms,
            &columns.gauge_histograms,
            &columns.float_counters,
            &columns.float_gauges,
        ]
        .into_iter()
        .flatten()
        .map(|(name, _)| name)
        .collect();
        let mut duplicated = Vec::new();
        for (name, labels) in columns.duplicated() {
            if seg.duplicated_series(&name).contains(&labels.inner) {
                duplicated.push((name, labels.inner));
            }
        }
        Self {
            counter_refs: seg
                .counter_column_refs()
                .into_iter()
                .map(|c| (c.name, c.labels.inner, c.position))
                .collect(),
            // Sorted, so one segment always gives the same index bytes: the
            // map's own order varies between runs.
            column_map: {
                let mut map: Vec<(String, MetricColumns)> = seg
                    .column_map()
                    .into_iter()
                    .map(|(metric, cols)| {
                        let mut cols: Vec<_> =
                            cols.into_iter().map(|(l, c)| (l.inner, c)).collect();
                        cols.sort();
                        (metric, cols)
                    })
                    .collect();
                map.sort();
                map
            },
            units: names
                .into_iter()
                .map(|name| (name.clone(), seg.metric_units(name)))
                .collect(),
            duplicated,
            // `ARROW:schema` is the whole schema, base64: most of a wide
            // segment's parts, and read by nothing that asks the source.
            file_metadata: seg
                .file_metadata()
                .into_iter()
                .filter(|(key, _)| key != "ARROW:schema")
                .collect(),
            span: seg.time_range(),
            interval: seg.interval(),
        }
    }
}

/// `(metric, labels)` columns, each `Labels` stored as its map.
mod columns_serde {
    use std::collections::BTreeMap;

    use serde::{Deserialize, Deserializer, Serializer};

    use crate::labels::Labels;

    pub fn serialize<S: Serializer>(columns: &[(String, Labels)], s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(columns.iter().map(|(name, labels)| (name, &labels.inner)))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<(String, Labels)>, D::Error> {
        Ok(Vec::<(String, BTreeMap<String, String>)>::deserialize(d)?
            .into_iter()
            .map(|(name, labels)| (name, Labels::from(labels)))
            .collect())
    }
}

/// The series each metric of a table has, folded from its segments'
/// columns in segment order: what answers `*_names` and `*_labels`.
#[derive(Clone, Default)]
pub(crate) struct Listing {
    /// Open-time identity indexes (see [`SeriesIdentity`]) used to splice
    /// counters/gauges/histograms in O(1) per sample instead of scanning
    /// the already-spliced accumulator.
    counter_identity: SeriesIdentity,
    gauge_identity: SeriesIdentity,
    histogram_identity: SeriesIdentity,
    /// Cross-segment histogram config-conflict resolution (see
    /// [`HistogramRunIndex`]).
    histogram_runs: HistogramRunIndex,
    /// The same two for gauge histograms, which are spliced as histograms
    /// are and never listed or read with them.
    gauge_histogram_identity: SeriesIdentity,
    gauge_histogram_runs: HistogramRunIndex,
}

impl Listing {
    /// A listing of `segments`, the columns of each of a table's segments
    /// in order, each column presenting as `relabel` says.
    #[cfg_attr(not(feature = "archive"), allow(dead_code))]
    pub(crate) fn new<'a>(
        segments: impl IntoIterator<Item = &'a SegmentColumns>,
        relabel: Option<&Arc<dyn ColumnRelabel>>,
    ) -> Self {
        let mut listing = Self::default();
        let mut memo = IdentityMemo::default();
        let mut unresolved = false;
        for (idx, columns) in segments.into_iter().enumerate() {
            listing.fold(idx, columns, relabel, &mut memo, &mut unresolved);
        }
        listing
    }

    /// Fold segment `idx`'s columns in. Sets `unresolved` for a column
    /// naming an occupant the relabel did not describe.
    fn fold(
        &mut self,
        idx: usize,
        columns: &SegmentColumns,
        relabel: Option<&Arc<dyn ColumnRelabel>>,
        memo: &mut IdentityMemo,
        unresolved: &mut bool,
    ) {
        // Each counter and gauge column's identities, registered once per
        // open. A float column is a counter or a gauge to a listing, and a
        // series stored as an integer column in one segment and a float
        // column in another is one series.
        for (kind, identity, columns) in [
            (
                Kind::Counter,
                &mut self.counter_identity,
                [&columns.counters, &columns.float_counters],
            ),
            (
                Kind::Gauge,
                &mut self.gauge_identity,
                [&columns.gauges, &columns.float_gauges],
            ),
        ] {
            for (name, labels) in columns.into_iter().flatten() {
                let sets = memo.presents(relabel, name, labels, unresolved);
                if memo.register(kind, name, labels) {
                    identity.extend(name, sets.iter().cloned());
                }
            }
        }
        // Histograms are tracked per segment (their runs), so their sets
        // are listed every time. Gauge histograms the same way, apart.
        for (runs, identity, columns, configs) in [
            (
                &mut self.histogram_runs,
                &mut self.histogram_identity,
                &columns.histograms,
                &columns.histogram_configs,
            ),
            (
                &mut self.gauge_histogram_runs,
                &mut self.gauge_histogram_identity,
                &columns.gauge_histograms,
                &columns.gauge_histogram_configs,
            ),
        ] {
            let histogram_columns: Vec<(&String, Arc<Labels>)> = columns
                .iter()
                .flat_map(|(name, labels)| {
                    let sets = memo.presents(relabel, name, labels, unresolved);
                    sets.iter()
                        .map(|l| (name, Arc::clone(l)))
                        .collect::<Vec<_>>()
                })
                .collect();
            runs.observe(idx, configs.clone());
            runs.observe_labels(idx, &histogram_columns);
            for (name, labels) in histogram_columns {
                identity.extend(name, [labels]);
            }
        }
    }

    /// The run index and series identity of the histograms of `kind`.
    fn histogram_state(&self, kind: HistKind) -> (&HistogramRunIndex, &SeriesIdentity) {
        match kind {
            HistKind::Counting => (&self.histogram_runs, &self.histogram_identity),
            HistKind::Gauge => (&self.gauge_histogram_runs, &self.gauge_histogram_identity),
        }
    }

    pub(crate) fn counter_labels(&self, name: &str) -> Vec<BTreeMap<String, String>> {
        self.counter_identity.labels(name)
    }

    pub(crate) fn gauge_labels(&self, name: &str) -> Vec<BTreeMap<String, String>> {
        self.gauge_identity.labels(name)
    }

    /// The label sets of histogram `name` of `kind`; each run's tagged
    /// `__run__` when its configs conflict.
    pub(crate) fn histogram_labels(
        &self,
        kind: HistKind,
        name: &str,
    ) -> Vec<BTreeMap<String, String>> {
        let (runs, identity) = self.histogram_state(kind);
        if runs.run_count(name) <= 1 {
            return identity.labels(name);
        }
        // Conflict: surface each run's label sets tagged with `__run__` so
        // the split is addressable (`histogram_mean(latency{__run__="1"})`).
        // `__run__` is a RESERVED label name (see `relabel_with_run`) — a
        // real user label with this name would otherwise be silently
        // overwritten below.
        let mut sets: Vec<BTreeMap<String, String>> = Vec::new();
        for (run, labels) in runs.run_labels.get(name).map(Vec::as_slice).unwrap_or(&[]) {
            let mut labels = labels.clone();
            debug_assert!(
                !labels.contains_key("__run__"),
                "'__run__' is a reserved label name; a real label with this name would be \
                 silently overwritten by the run-disambiguation policy"
            );
            labels.insert("__run__".to_string(), run.to_string());
            sets.push(labels);
        }
        sets.sort();
        sets.dedup();
        sets
    }
}

/// What [`SegmentedSource`]'s open builds from a table's segments:
/// the identity indexes, catalog and column locations. Cloned so a reader
/// reopened over the same table starts from the state its predecessor had
/// after the segments both share.
#[derive(Clone, Default)]
struct OpenState {
    /// One entry per segment, in store order.
    catalog: Vec<SegmentCatalog>,
    /// The series each metric has, which is what a listing answers.
    listing: Listing,
    /// Merged across segments at open, last wins.
    file_metadata: HashMap<String, String>,
    /// Built at open from every segment's columns; see `column_map`.
    column_map: HashMap<String, HashMap<Labels, String>>,
    /// name -> per series position, the `(segment, column)` pairs its
    /// samples come from, in segment order. What `counter_streams` reads.
    counter_columns: CounterColumns,
    /// Segments folded in that were present (not gone).
    opened: usize,
    /// Whether a column named an occupant the relabel did not describe.
    unresolved: bool,
    /// name -> the label sets, as presented, that more than one column of
    /// one kind carries within one segment (see
    /// [`DataSource::duplicated_series`]), sorted and deduplicated.
    duplicated: HashMap<String, Vec<BTreeMap<String, String>>>,
    /// name -> the distinct `unit` values of its columns in every segment
    /// folded in ([`DataSource::metric_units`]), sorted.
    units: HashMap<String, Vec<Option<String>>>,
}

impl OpenState {
    /// Fold segment `idx`, opened footer-only as `seg`, into the state.
    fn fold(
        &mut self,
        idx: usize,
        seg: &MultiParquetSource,
        relabel: Option<&Arc<dyn ColumnRelabel>>,
        memo: &mut IdentityMemo,
    ) -> Result<(), Box<dyn Error>> {
        let columns = SegmentColumns::of(seg).map_err(|e| format!("segment {idx}: {e}"))?;
        let open = SegmentOpen::of(seg, &columns);
        self.fold_parts(idx, &columns, open, relabel, memo);
        Ok(())
    }

    /// Fold segment `idx`'s parts into the state: from its parsed footer
    /// ([`fold`](Self::fold)), or from its names index without fetching it.
    fn fold_parts(
        &mut self,
        idx: usize,
        columns: &SegmentColumns,
        open: SegmentOpen,
        relabel: Option<&Arc<dyn ColumnRelabel>>,
        memo: &mut IdentityMemo,
    ) {
        let mut unresolved = false;
        self.listing
            .fold(idx, columns, relabel, memo, &mut unresolved);
        for (name, units) in open.units {
            let held = self.units.entry(name).or_default();
            let merged = crate::source::merge_units([std::mem::take(held), units]);
            *held = merged;
        }
        // A label set two columns carry is a duplicate where the segment's
        // statistics show the columns hold values in one row; a series
        // whose bound or value type changed mid-segment is two columns
        // that do not (see `ParquetSource::duplicated`).
        for (name, labels) in open.duplicated {
            let labels = Labels::from(labels);
            let sets = memo.presents(relabel, &name, &labels, &mut unresolved);
            let held = self.duplicated.entry(name).or_default();
            held.extend(sets.iter().map(|l| l.inner.clone()));
            held.sort();
            held.dedup();
        }
        // Where each counter series' samples are, by segment: the
        // column, located once here so a stream can read it back
        // without a schema scan. A relabelled column feeds every series
        // it can present as.
        for (name, labels, position) in open.counter_refs {
            let labels = Labels::from(labels);
            let positions = memo.positions(
                relabel,
                &self.listing.counter_identity,
                &name,
                &labels,
                &mut unresolved,
            );
            let table = self.counter_columns.entry(name.clone()).or_default();
            // The column's own labels, interned: one copy per distinct
            // set rather than one per segment it appears in.
            let column_labels = match table.labels_index.get(&labels) {
                Some(i) => *i,
                None => {
                    let own = memo.own(&name, &labels);
                    table.labels.push(Arc::clone(&own));
                    table.labels_index.insert(own, table.labels.len() - 1);
                    table.labels.len() - 1
                }
            } as u32;
            for pos in positions.iter().flatten() {
                if table.by_series.len() <= *pos {
                    table.by_series.resize_with(pos + 1, Vec::new);
                }
                table.by_series[*pos].push(Location {
                    segment: idx as u32,
                    column_labels,
                    position,
                });
            }
        }
        for (metric, cols) in open.column_map {
            // Mirror the run tagging `histogram_stream` and
            // `histogram_labels` apply. `QueryEngine::columns` requires
            // every filter key to be PRESENT on the label set, so without
            // `__run__` here a run-qualified selector resolves to no
            // columns at all — and the only production consumer
            // (rezolus' `RezReader`) routes every query through
            // `columns()` first, so it would reject
            // `histogram_mean(latency{__run__="1"})` outright and leave
            // the conflict policy's documented escape hatch unreachable.
            //
            // Tagged for every histogram the run index knows, not just the
            // drifted ones, so `__run__="0"` also addresses a metric that
            // never drifted — matching `histogram_stream`, which accepts
            // run 0 in the single-run case. These labels are routing keys,
            // never user-visible series labels (that is `histogram_labels`,
            // which still only tags an actual conflict).
            let run = self
                .listing
                .histogram_runs
                .segment_run(&metric, idx)
                .or_else(|| self.listing.gauge_histogram_runs.segment_run(&metric, idx));
            let entry = self.column_map.entry(metric.clone()).or_default();
            for (labels, col) in cols {
                let labels = Labels::from(labels);
                let sets = memo.presents(relabel, &metric, &labels, &mut unresolved);
                // Without a run tag a column's entries are the same in
                // every segment, and the first one stays.
                if run.is_none() && !memo.register(Kind::ColumnMap, &metric, &labels) {
                    continue;
                }
                for set in sets.iter() {
                    let mut set = Labels::clone(set);
                    if let Some(run) = run {
                        set.inner.insert("__run__".to_string(), run.to_string());
                    }
                    entry.entry(set).or_insert_with(|| col.clone());
                }
            }
        }
        // Last segment wins on collision.
        self.file_metadata.extend(open.file_metadata);
        self.catalog.push(SegmentCatalog {
            span: open.span,
            interval: open.interval,
            present: true,
        });
        self.opened += 1;
        self.unresolved |= unresolved;
    }
}

/// What open keeps about one segment once its footer has been read and
/// dropped: enough to decide whether a query touches it without fetching it.
#[derive(Clone, Copy, Debug)]
struct SegmentCatalog {
    /// Row-time span from the footer's statistics; `None` when the segment
    /// has no timestamp statistics, which makes it a candidate for every
    /// query.
    span: Option<(u64, u64)>,
    /// Declared sampling interval, seconds.
    interval: f64,
    /// False for a segment the store no longer had at open. Never fetched.
    present: bool,
}

impl SegmentCatalog {
    const GONE: Self = Self {
        span: None,
        interval: f64::MAX,
        present: false,
    };

    /// Whether a query over `[start_ns, end_ns]` can touch this segment.
    fn touches(&self, start_ns: u64, end_ns: u64) -> bool {
        self.present
            && match self.span {
                Some((lo, hi)) => lo <= end_ns && hi >= start_ns,
                None => true,
            }
    }
}

/// The pool column an unkeyed opened segment is kept under, with its reader's
/// own id and its index: `CacheKey { source_id: tail_id, column_idx:
/// SEGMENT_COLUMN, row_group_idx: idx }`. A segment among the leading keyed
/// ones a reader saves state for is kept under the id its readers share and
/// its [`SegmentStore::key`] (see `SegmentedSource::segment_key`). Each
/// entry is charged
/// [`MultiParquetSource::resident_estimate`], its bytes plus what its parsed
/// footer and column descriptors take, which on a wide table is more than the
/// bytes.
const SEGMENT_COLUMN: usize = usize::MAX;

/// Reject a segment whose OWN schema carries two histogram columns for the
/// same metric name under different `grouping_power`/`max_value_power`
/// configs.
///
/// This is a WITHIN-segment check only. `ParquetSource::histogram_stream`
/// resolves a metric purely by name (`c.name == name`) and decodes every
/// matching column under the FIRST one's config — so if one segment's schema
/// holds two differently-configured columns for the same name (label
/// metadata can't rescue this: an unqualified query like
/// `histogram_mean(latency)` has an empty label filter and matches both),
/// their buckets can never be decoded separately. That's the one conflict
/// shape this reader cannot split into distinct series, so it's rejected at
/// open rather than silently misread.
///
/// A DIFFERENT config for the same name in a LATER segment is not an error
/// here — a `.rez` agent restart can retune a sampler's histogram mid
/// recording, and each segment decodes fine under its own config. That case
/// is handled by [`HistogramRunIndex`], which splits it into distinct
/// `__run__`-labeled series instead of rejecting the whole archive.
///
/// Reads parquet field metadata only (via
/// [`MultiParquetSource::histogram_config_variants`]) — no row-group decode.
fn check_histogram_configs(
    segment: &MultiParquetSource,
    kind: HistKind,
) -> Result<(), Box<dyn Error>> {
    for (name, configs) in segment.histogram_config_variants_of(kind) {
        if configs.len() > 1 {
            let detail = configs
                .iter()
                .map(|(gp, mvp)| format!("grouping_power={gp}, max_value_power={mvp}"))
                .collect::<Vec<_>>()
                .join(" and ");
            return Err(format!(
                "metric '{name}' has multiple histogram columns under \
                 different configs ({detail}); ParquetSource::histogram_stream decodes \
                 every column for a metric name under ONE shared config, so these buckets \
                 cannot be separated within a single segment"
            )
            .into());
        }
    }
    Ok(())
}

/// The hasher for maps the reader builds at open and probes per column, keyed
/// by a series' labels or a metric's name: foldhash rather than SipHash, being
/// faster on these keys and still seeded per process.
type LabelsHash = foldhash::fast::RandomState;

/// `(name, labels) -> position` for one metric kind (counter, gauge, or raw
/// per-column histogram identity), built ONCE at open from footer-only
/// column lists (see [`MultiParquetSource::counter_columns`] and its gauge/
/// histogram twins) — no row-group decode.
///
/// Splicing used to find a series' accumulator by scanning the
/// already-spliced `Vec` (`acc.iter_mut().find(...)` / a `Vec::position`
/// equivalent for histograms) for every incoming sample — O(segments ×
/// series) per query, which becomes tens of millions of `Labels`
/// comparisons on a wide archive (many series, many segments). This index
/// turns that into an O(1) lookup: [`SegmentedSource::counters`] /
/// `::gauges` size their accumulator once from [`Self::order`] and use
/// [`Self::position`] to place each incoming sample directly;
/// [`splice_histogram_streams`] does the same for histogram series.
///
/// It is also what answers `*_names` and `*_labels` once the footers are
/// gone: the union of every segment's identity, which is what those used
/// to compute from the footers per call.
///
/// Position order is "first appearance across segments, in segment order" —
/// the same ordering contract splicing has always promised
/// (`two_label_sets_splice_independently_across_three_segments` is the
/// regression test). Built from RAW schema order
/// (`counter_columns`/`gauge_columns`/`histogram_columns`), not the sorted
/// order `counter_labels`/etc. return for display.
#[derive(Clone, Default)]
struct SeriesIdentity {
    /// name -> distinct label sets, index == position.
    order: HashMap<String, Vec<Arc<Labels>>>,
    /// name -> (labels -> position), mirrors `order`; each set is shared
    /// with `order`.
    pos: HashMap<String, HashMap<Arc<Labels>, usize, LabelsHash>>,
}

impl SeriesIdentity {
    /// Fold label sets of `name` in, in order.
    fn extend(&mut self, name: &str, sets: impl IntoIterator<Item = Arc<Labels>>) {
        if !self.order.contains_key(name) {
            self.order.insert(name.to_string(), Vec::new());
            self.pos.insert(name.to_string(), HashMap::default());
        }
        let list = self.order.get_mut(name).expect("inserted above");
        let p = self.pos.get_mut(name).expect("inserted above");
        for labels in sets {
            if !p.contains_key(&labels) {
                p.insert(Arc::clone(&labels), list.len());
                list.push(labels);
            }
        }
    }

    /// Ordered distinct label sets for `name` (empty if `name` is unknown).
    fn order(&self, name: &str) -> &[Arc<Labels>] {
        self.order.get(name).map(Vec::as_slice).unwrap_or(&[])
    }

    /// O(1) position of `labels` within `name`'s series, if known.
    fn position(&self, name: &str, labels: &Labels) -> Option<usize> {
        self.pos.get(name)?.get(labels).copied()
    }

    /// Every name, sorted.
    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.order.keys().cloned().collect();
        names.sort();
        names
    }

    /// The label sets of `name` as the listing surface reports them:
    /// sorted, and deduplicated by construction.
    fn labels(&self, name: &str) -> Vec<BTreeMap<String, String>> {
        let mut sets: Vec<BTreeMap<String, String>> =
            self.order(name).iter().map(|l| l.inner.clone()).collect();
        sets.sort();
        sets
    }
}

/// Per-histogram-metric run assignment, built once at open from field
/// metadata only (via [`MultiParquetSource::histogram_configs`], itself
/// footer-only).
///
/// A `.rez` agent restart can remap a numeric column id to a histogram with
/// different `grouping_power`/`max_value_power` mid-recording.
/// [`splice_histogram_streams`] cannot decode two configs as one series, so
/// each DISTINCT config observed for a name becomes its own "run", numbered
/// by first appearance across segments (in segment order). A name with only
/// one distinct config has a single run (`run_count() == 1`) and is spliced
/// exactly as before — no `__run__` label, no behavior change.
///
/// Safe to key runs purely by config (ignoring per-column labels): this
/// runs AFTER [`check_histogram_configs`], which has already rejected any
/// WITHIN-segment conflict — so within one segment, a metric name has at
/// most one histogram config.
#[derive(Clone, Default)]
struct HistogramRunIndex {
    /// name -> distinct configs, in first-appearance order (index == run).
    runs: HashMap<String, Vec<(u8, u8)>>,
    /// name -> (segment index -> run index).
    segment_run: HashMap<String, HashMap<usize, usize>>,
    /// name -> the label sets seen under each run, for the listing surface
    /// once the footers are gone.
    run_labels: HashMap<String, Vec<RunLabels>>,
}

/// One label set of a histogram, and the run it was seen under.
type RunLabels = (usize, BTreeMap<String, String>);

impl HistogramRunIndex {
    /// Fold one segment's histogram configs in.
    fn observe(&mut self, idx: usize, configs: BTreeMap<String, (u8, u8)>) {
        for (name, config) in configs {
            let list = self.runs.entry(name.clone()).or_default();
            let run = list.iter().position(|c| *c == config).unwrap_or_else(|| {
                list.push(config);
                list.len() - 1
            });
            self.segment_run.entry(name).or_default().insert(idx, run);
        }
    }

    /// Record the label sets a segment carries for its histograms, under the
    /// run that segment belongs to. Called after [`observe`](Self::observe)
    /// for the same segment.
    fn observe_labels(&mut self, idx: usize, columns: &[(&String, Arc<Labels>)]) {
        for (name, labels) in columns {
            let Some(run) = self.segment_run(name, idx) else {
                continue;
            };
            let list = self.run_labels.entry((*name).clone()).or_default();
            if !list.iter().any(|(r, l)| *r == run && *l == labels.inner) {
                list.push((run, labels.inner.clone()));
            }
        }
    }

    /// Split, warn, never coerce: log the conflict ONCE per open (not once
    /// per query) for every name that resolved to more than one run, naming
    /// the metric and each run's config so an operator can tell a genuine
    /// agent restart from a misconfigured recorder.
    fn report(&self) {
        for (name, configs) in &self.runs {
            if configs.len() > 1 {
                let detail = configs
                    .iter()
                    .enumerate()
                    .map(|(run, (gp, mvp))| format!("run {run} = gp={gp}/mvp={mvp}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                tracing::warn!(
                    metric = name,
                    runs = configs.len(),
                    "histogram '{name}' has {} distinct bucket configs across segments \
                     (agent restart mid-recording?); splitting into __run__ series: {detail}",
                    configs.len(),
                );
            }
        }
    }

    /// Number of distinct runs for `name`. `1` (or `0` for an unknown name)
    /// means no conflict: splice all segments as one series, unlabeled.
    fn run_count(&self, name: &str) -> usize {
        self.runs.get(name).map(Vec::len).unwrap_or(1)
    }

    /// Which run segment `idx` belongs to for `name`, if it carries that
    /// metric at all.
    fn segment_run(&self, name: &str, idx: usize) -> Option<usize> {
        self.segment_run.get(name)?.get(&idx).copied()
    }
}

/// The splicing [`DataSource`] the PromQL engine evaluates over: raw
/// per-series samples from each segment, concatenated in segment order,
/// with same-`(name, labels)` series merged into ONE series. Splicing at
/// this seam — below PromQL evaluation — means range functions (`rate()`
/// windows spanning a segment boundary) are computed on the complete
/// timeline, and each segment decodes only the row groups the queried
/// time range touches.
///
/// Timestamps are NOT sorted or deduplicated: a spliced series carries
/// exactly the samples a single-file table with the same rows would.
pub struct SegmentedSource {
    /// Where segment bytes come from when a query needs them.
    store: Arc<dyn SegmentStore>,
    /// Holds the segments queries open, and what is decoded from them.
    pool: Arc<BufferPool>,
    /// The pool id of the keyed segments `sealed` covers, shared with the
    /// reader whose handover this one was opened from. Under it a segment is
    /// found by its key, which names the same bytes in every reader of the
    /// table.
    sealed_id: u64,
    /// The pool id of every other segment, this reader's own; under it a
    /// segment is found by its index.
    tail_id: u64,
    /// Time-varying identity for the columns, if the archive has one.
    relabel: Option<Arc<dyn ColumnRelabel>>,
    /// What open built from every segment.
    state: Arc<OpenState>,
    /// What open built from the leading keyed segments, for a reader
    /// reopened over the same table.
    sealed: Option<Sealed>,
}

/// The open state after a table's leading keyed segments.
#[derive(Clone)]
struct Sealed {
    /// The keys of those segments, in store order.
    keys: Vec<u64>,
    /// Whether the state was built with a relabel.
    relabeled: bool,
    state: Arc<OpenState>,
}

/// name -> where each series' samples are.
type CounterColumns = HashMap<String, ColumnTable>;

/// For one metric: the distinct column label sets, and per series position
/// the columns that feed it, in segment order.
#[derive(Clone, Default)]
struct ColumnTable {
    labels: Vec<Arc<Labels>>,
    labels_index: HashMap<Arc<Labels>, usize, LabelsHash>,
    by_series: Vec<Vec<Location>>,
}

/// One column of one segment. Sixteen bytes, because a wide table has
/// hundreds of thousands of these and they live for the reader.
#[derive(Clone, Copy, Debug)]
struct Location {
    segment: u32,
    /// Index into [`ColumnTable::labels`].
    column_labels: u32,
    position: crate::ColumnPosition,
}

/// What one reader of a table hands the next: see
/// [`SegmentedSource::handover`].
#[derive(Clone)]
pub struct Handover {
    sealed: Sealed,
    /// The pool the keyed segments were opened in.
    pool: Arc<BufferPool>,
    /// Their pool id.
    sealed_id: u64,
}

impl std::fmt::Debug for Handover {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Handover")
            .field("keyed_segments", &self.sealed.keys.len())
            .finish()
    }
}

impl Handover {
    /// This handover. A handover holds no opened segments: they are in the
    /// pool, which keeps or evicts them like any other entry.
    pub fn without_segments(&self) -> Handover {
        self.clone()
    }

    /// The state after the handing reader's keyed segments, and how many
    /// there are, when they are the first of `keys` and were read with a
    /// relabel exactly when `relabeled` says so. A reader with a relabel
    /// and one without never share state.
    fn sealed_prefix(&self, keys: &[u64], relabeled: bool) -> Option<(Arc<OpenState>, usize)> {
        let sealed = &self.sealed;
        let n = sealed.keys.len();
        (sealed.relabeled == relabeled && keys.len() >= n && keys[..n] == sealed.keys[..])
            .then(|| (Arc::clone(&sealed.state), n))
    }
}

impl SegmentedSource {
    /// Open a table whose segments `store` supplies on demand. Reads every
    /// segment's footer once and keeps what answers questions without the
    /// bytes: which series exist, each segment's span and interval, the
    /// histogram run index, the merged file metadata and the column map.
    /// Segments a query opens are kept in `pool`, charged against its budget
    /// alongside the blocks decoded from them; a segment that does not fit in the
    /// budget beside the blocks one series decodes from it is evicted while
    /// a query reads it, and opened again for each series.
    pub fn open_with_pool(
        store: Arc<dyn SegmentStore>,
        pool: Arc<BufferPool>,
    ) -> Result<Arc<Self>, Box<dyn Error>> {
        Self::open(store, pool, None, None, false)
    }

    /// [`open_with_pool`](Self::open_with_pool) with a [`ColumnRelabel`]:
    /// the identity indexes are built from what each column can present as,
    /// and every read cuts its samples by occupant before splicing.
    pub fn open_relabeled_with_pool(
        store: Arc<dyn SegmentStore>,
        pool: Arc<BufferPool>,
        relabel: Arc<dyn ColumnRelabel>,
    ) -> Result<Arc<Self>, Box<dyn Error>> {
        Self::open(store, pool, Some(relabel), None, false)
    }

    /// Open a table that is reopened as new rows arrive: the source saves the
    /// state a later open can start from ([`handover`](Self::handover)), and
    /// starts from `previous`, an earlier open's handover, when there is one.
    /// The leading segments whose [`SegmentStore::key`] matches are not read
    /// again. Reuse needs a relabel whose identities are fixed, or none, and
    /// the earlier open had a relabel exactly when this one has. A handover
    /// from another table, or a store whose keys repeat for different bytes,
    /// gives wrong answers without an error.
    pub fn open_after(
        store: Arc<dyn SegmentStore>,
        pool: Arc<BufferPool>,
        relabel: Option<Arc<dyn ColumnRelabel>>,
        previous: Option<&Handover>,
    ) -> Result<Arc<Self>, Box<dyn Error>> {
        Self::open(store, pool, relabel, previous, true)
    }

    fn open(
        store: Arc<dyn SegmentStore>,
        pool: Arc<BufferPool>,
        relabel: Option<Arc<dyn ColumnRelabel>>,
        previous: Option<&Handover>,
        keep: bool,
    ) -> Result<Arc<Self>, Box<dyn Error>> {
        if store.is_empty() {
            return Err("a segmented table requires at least one segment".into());
        }

        // The leading segments the store can name, whose bytes do not
        // change while their keys stay the same. The state after them is
        // what a later reopen can reuse.
        let keys: Vec<u64> = (0..store.len()).map_while(|i| store.key(i)).collect();
        let relabeled = relabel.is_some();
        // Only a reader opened with `open_after` saves state or starts from it.
        let reusable = keep && relabel.as_ref().is_none_or(|r| r.identities_are_fixed());
        let reused = previous
            .filter(|_| reusable)
            .and_then(|p| p.sealed_prefix(&keys, relabeled));

        // A segment whose index holds its parts is folded from them, without
        // fetching it. Taken whether or not they are used, so a store whose
        // state is reused whole does not keep them.
        #[cfg(feature = "archive")]
        let indexes = store.caller_indexes();
        let (state, sealed) = match &reused {
            // Every segment is one the previous reader read: its state is
            // this reader's, unchanged.
            Some((prev, len)) if *len == store.len() => (Arc::clone(prev), Some(Arc::clone(prev))),
            _ => {
                let (mut state, start) = match &reused {
                    Some((prev, len)) => ((**prev).clone(), *len),
                    None => (OpenState::default(), 0),
                };
                // Taken at the boundary between the keyed segments and the
                // rest; when there is no rest, the full state serves as both.
                let mut sealed = match &reused {
                    Some((prev, len)) if *len == keys.len() => Some(Arc::clone(prev)),
                    _ => None,
                };
                let mut memo = IdentityMemo::default();
                for idx in start..store.len() {
                    if reusable && idx == keys.len() && !keys.is_empty() && sealed.is_none() {
                        sealed = Some(Arc::new(state.clone()));
                    }
                    #[cfg(feature = "archive")]
                    if let Some((columns, open)) = indexes
                        .get(idx)
                        .and_then(Option::as_deref)
                        .and_then(crate::names::parts)
                    {
                        state.fold_parts(idx, &columns, open, relabel.as_ref(), &mut memo);
                        continue;
                    }
                    let Some(bytes) = store.bytes(idx).map_err(|e| e.to_string())? else {
                        // Gone between the store's construction and now. The
                        // catalog keeps its place so indices stay positions.
                        state.catalog.push(SegmentCatalog::GONE);
                        continue;
                    };
                    // Footer only: nothing is decoded into the pool here, so
                    // the segment needs no content-derived id.
                    let seg = MultiParquetSource::open_bytes_with_pool(bytes, Arc::clone(&pool))?;
                    state.fold(idx, &seg, relabel.as_ref(), &mut memo)?;
                }
                if state.opened == 0 {
                    return Err(
                        "every segment of the table was gone by the time it was opened".into(),
                    );
                }
                state.listing.histogram_runs.report();
                state.listing.gauge_histogram_runs.report();
                let state = Arc::new(state);
                if !keys.is_empty() && keys.len() == store.len() {
                    sealed = Some(Arc::clone(&state));
                }
                (state, sealed)
            }
        };
        // A column naming an occupant the relabel did not describe can
        // present differently to a later reader, so nothing is saved.
        let sealed = sealed.filter(|s| reusable && !s.unresolved);

        // The keyed segments the previous reader opened are in the pool under
        // its id and their keys, so a query after a reopen does not fetch
        // and parse them again. A key names the same bytes in every reader
        // of the table, so the id is shared; the rest of this reader's
        // segments get its own.
        let tail_id = crate::buffer_pool::next_source_id();
        let sealed_id = match (previous, &reused) {
            (Some(prev), Some(_)) if Arc::ptr_eq(&prev.pool, &pool) => prev.sealed_id,
            _ => crate::buffer_pool::next_source_id(),
        };

        let source = Arc::new(SegmentedSource {
            store,
            pool,
            sealed_id,
            tail_id,
            relabel,
            state,
            sealed: sealed.map(|state| Sealed {
                keys,
                relabeled,
                state,
            }),
        });
        Ok(source)
    }

    pub fn handover(&self) -> Option<Handover> {
        Some(Handover {
            sealed: self.sealed.clone()?,
            pool: Arc::clone(&self.pool),
            sealed_id: self.sealed_id,
        })
    }

    /// Each segment's catalog span (first and last timestamp), in store
    /// order; `None` for a segment that is gone or has no timestamps.
    pub fn segment_spans(&self) -> Vec<Option<(u64, u64)>> {
        self.state.catalog.iter().map(|c| c.span).collect()
    }

    /// Number of segments backing this source, gone ones included.
    pub fn segment_count(&self) -> usize {
        self.state.catalog.len()
    }

    /// How many of the segments this reader would find in the pool it
    /// holds, and the bytes they are charged. A keyed segment another reader
    /// of the table opened counts.
    pub fn cached_segments(&self) -> (usize, usize) {
        let keyed: std::collections::HashSet<CacheKey> = (0..self.sealed_len())
            .map(|idx| self.segment_key(idx))
            .collect();
        self.pool
            .count_where(|k| k.source_id == self.tail_id || keyed.contains(k))
    }

    /// How many leading segments are kept by key under `sealed_id`.
    fn sealed_len(&self) -> usize {
        self.sealed.as_ref().map_or(0, |s| s.keys.len())
    }

    /// The pool key segment `idx` is kept under. A keyed segment: the shared
    /// id, and its 64-bit key split across the two index fields, so it is
    /// exact where `usize` is 32 bits. Nothing else is kept under that id.
    /// Any other segment: this reader's id and the index.
    fn segment_key(&self, idx: usize) -> CacheKey {
        match self.sealed.as_ref().and_then(|s| s.keys.get(idx)) {
            Some(&key) => CacheKey {
                source_id: self.sealed_id,
                column_idx: (key >> 32) as usize,
                row_group_idx: (key & u64::from(u32::MAX)) as usize,
            },
            None => CacheKey {
                source_id: self.tail_id,
                column_idx: SEGMENT_COLUMN,
                row_group_idx: idx,
            },
        }
    }

    /// See [`DataSource::counter_scan`]. `None` when the relabel's
    /// identities are not fixed, when a series has two locations in one
    /// segment, or when nothing matches; the dispatcher then uses the
    /// per-series path. A float counter's column is scanned as an integer
    /// counter's is: the batches hold it as `Float64`.
    fn scan_counters(
        &self,
        name: &str,
        filter: &Labels,
        start: u64,
        end: u64,
    ) -> Option<crate::scan::CounterScan<'_>> {
        use crate::scan::{CounterScan, ScanSeries};
        if !self
            .relabel
            .as_deref()
            .is_none_or(|r| r.identities_are_fixed())
        {
            return None;
        }
        let order = self.state.listing.counter_identity.order(name);
        let table = self.state.counter_columns.get(name)?;

        // The series read, and per segment which column (and occupant, in a
        // long column) each is.
        let mut series: Vec<ScanSeries> = Vec::new();
        let mut plans: BTreeMap<u32, HashMap<u32, ColPlan>> = BTreeMap::new();
        // Per series, the last planned segment whose column of it can hold
        // a value.
        let mut last_held: Vec<Option<u32>> = Vec::new();
        for (pos, l) in order.iter().enumerate() {
            if !l.matches(filter) {
                continue;
            }
            let Some(locations) = table.by_series.get(pos) else {
                continue;
            };
            let s = series.len();
            let windowed = locations
                .first()
                .is_some_and(|l| l.position.begin_col.is_some() && l.position.width_col.is_some());
            let mut segments = std::collections::HashSet::new();
            let mut held = None;
            for l in locations {
                if !self.state.catalog[l.segment as usize].touches(start, end) {
                    continue;
                }
                if l.position.holds_values {
                    held = held.max(Some(l.segment));
                }
                if !segments.insert(l.segment) {
                    return None;
                }
                let plan = plans
                    .entry(l.segment)
                    .or_default()
                    .entry(l.position.col_idx)
                    .or_insert_with(|| ColPlan {
                        begin: l.position.begin_col,
                        width: l.position.width_col,
                        wide: None,
                        long: HashMap::new(),
                    });
                let duplicate = match l.position.occupant {
                    Some(o) => plan.long.insert(o, s).is_some(),
                    None => plan.wide.replace(s).is_some(),
                };
                if duplicate {
                    return None;
                }
            }
            last_held.push(held);
            series.push(ScanSeries {
                labels: Labels::clone(l),
                windowed,
                interval: None,
                source: 0,
            });
        }
        if series.is_empty() {
            return None;
        }
        let segments: Vec<u32> = plans.keys().copied().collect();
        // The earliest time a sample can have from each segment on; `None`
        // when one of them has no span.
        let mut rest_from: Vec<Option<u64>> = vec![Some(u64::MAX); segments.len() + 1];
        for (i, seg) in segments.iter().enumerate().rev() {
            let span = self.state.catalog[*seg as usize].span.map(|s| s.0);
            rest_from[i] = rest_from[i + 1].zip(span).map(|(a, b)| a.min(b));
        }
        let last_at: Vec<Option<usize>> = last_held
            .iter()
            .map(|seg| seg.and_then(|seg| segments.binary_search(&seg).ok()))
            .collect();
        Some(CounterScan::new(
            series,
            Box::new(SegmentedScan {
                source: self,
                plans,
                segments,
                rest_from,
                last_at,
                next: 0,
                start,
                end,
            }),
        ))
    }

    /// The filter a segment is asked with: the query's own, unless a
    /// relabelling has keys the columns do not carry — see
    /// [`ColumnRelabel::segment_filter`].
    fn segment_filter(&self, name: &str, filter: &Labels) -> Labels {
        match &self.relabel {
            Some(r) => r.segment_filter(name, filter),
            None => filter.clone(),
        }
    }

    /// Segment `idx`, opened footer-only — from the pool, or fetched from
    /// the store and kept in the pool. `None` when the store no longer has
    /// it.
    fn segment(&self, idx: usize) -> Result<Option<Arc<MultiParquetSource>>, Box<dyn Error>> {
        self.segment_kept(idx, true)
    }

    /// Segment `idx` as [`segment`](Self::segment) opens it, kept only
    /// when `keep`. A scan that reads every segment once passes `false`, so
    /// it holds one segment at a time instead of filling the pool with
    /// segments no query asked for.
    fn segment_kept(
        &self,
        idx: usize,
        keep: bool,
    ) -> Result<Option<Arc<MultiParquetSource>>, Box<dyn Error>> {
        let key = self.segment_key(idx);
        if let Some(seg) = self.pool.get_opened::<MultiParquetSource>(key) {
            return Ok(Some(seg));
        }
        // Fetched and parsed outside the lock: two queries racing on one
        // segment open it twice, which costs a parse and nothing else.
        let Some(bytes) = self.store.bytes(idx).map_err(|e| e.to_string())? else {
            return Ok(None);
        };
        let seg = Arc::new(MultiParquetSource::open_kept_in(bytes, &self.pool)?);
        if !keep {
            return Ok(Some(seg));
        }
        let size = seg.resident_estimate();
        self.pool.put_derived(key, Arc::clone(&seg), size);
        Ok(Some(seg))
    }

    /// The segments a query over `[start_ns, end_ns]` touches, opened as
    /// the caller reaches them, in order.
    ///
    /// An iterator and not a `Vec` on purpose: a collected list would hold
    /// every touched segment open at once for the whole query, and the pool's
    /// budget would then bound nothing — a query over a wide table's full
    /// range would have the whole table resident again, which is what this
    /// store exists to avoid. Opened one at a time, a segment lives for its
    /// own decode and then only as long as the pool keeps it.
    ///
    /// A segment the store has lost is skipped; a read failure is logged and
    /// the segment skipped, since a `DataSource` method has no error to
    /// return and a partial answer is what the caller can use.
    fn touched(
        &self,
        start_ns: u64,
        end_ns: u64,
    ) -> impl Iterator<Item = (usize, Arc<MultiParquetSource>)> + '_ {
        self.state
            .catalog
            .iter()
            .enumerate()
            .filter(move |(_, entry)| entry.touches(start_ns, end_ns))
            .filter_map(move |(idx, _)| match self.segment(idx) {
                Ok(Some(seg)) => Some((idx, seg)),
                Ok(None) => None,
                Err(e) => {
                    tracing::warn!(segment = idx, "fetching a segment: {e}");
                    None
                }
            })
    }
}

/// Cut one column's samples from one segment into the runs a relabelling
/// says they present as, keeping only the runs the query's filter accepts.
/// Without a relabelling the series is one run, its own labels, already
/// filtered by the segment.
fn relabel_counter(
    relabel: Option<&dyn ColumnRelabel>,
    name: &str,
    filter: &Labels,
    c: Counter,
) -> Vec<Counter> {
    let Some(r) = relabel else {
        return vec![c];
    };
    let Some(runs) = r.split(name, &c.labels, &c.timestamps) else {
        return if c.labels.matches(filter) {
            vec![c]
        } else {
            Vec::new()
        };
    };
    runs.into_iter()
        .filter(|(labels, _)| labels.matches(filter))
        .map(|(labels, range)| Counter {
            labels,
            timestamps: c.timestamps[range.clone()].to_vec(),
            values: c.values.slice(range.clone()),
            windows: c.windows.as_ref().map(|w| w[range].to_vec()),
        })
        .collect()
}

/// Gauge twin of [`relabel_counter`].
fn relabel_gauge(
    relabel: Option<&dyn ColumnRelabel>,
    name: &str,
    filter: &Labels,
    g: Gauge,
) -> Vec<Gauge> {
    let Some(r) = relabel else {
        return vec![g];
    };
    let Some(runs) = r.split(name, &g.labels, &g.timestamps) else {
        return if g.labels.matches(filter) {
            vec![g]
        } else {
            Vec::new()
        };
    };
    runs.into_iter()
        .filter(|(labels, _)| labels.matches(filter))
        .map(|(labels, range)| Gauge {
            labels,
            timestamps: g.timestamps[range.clone()].to_vec(),
            values: g.values.slice(range.clone()),
            windows: g.windows.as_ref().map(|w| w[range].to_vec()),
        })
        .collect()
}

/// Merge `c`'s samples into the already-accumulated series `a` (same
/// identity; concatenate in arrival order).
///
/// Windows policy: per-point acquisition windows concatenate only when every
/// contributing chunk of a series carries them; a mixed series drops to
/// `None` (no uncertainty band) rather than risk misaligned windows.
///
/// Used by the O(1)-indexed splice path in [`SegmentedSource::counters`];
/// probed directly by [`tests::merge_counter_drops_windows_on_mixed_coverage`].
///
/// A series read as integers from some segments and as floats from others
/// becomes a float series (`CounterValues::extend`).
fn merge_counter(a: &mut Counter, c: Counter) {
    a.timestamps.extend(c.timestamps);
    a.values.extend(c.values);
    a.windows = match (a.windows.take(), c.windows) {
        (Some(mut aw), Some(cw)) => {
            aw.extend(cw);
            Some(aw)
        }
        _ => None,
    };
}

/// Gauge twin of [`merge_counter`].
fn merge_gauge(a: &mut Gauge, g: Gauge) {
    a.timestamps.extend(g.timestamps);
    a.values.extend(g.values);
    a.windows = match (a.windows.take(), g.windows) {
        (Some(mut aw), Some(gw)) => {
            aw.extend(gw);
            Some(aw)
        }
        _ => None,
    };
}

/// Whether the `__run__` matcher `encoded` (as [`MatchOp::encode`] writes
/// it) selects run `run`. `__run__` routes as the run's number, `"0"` for a
/// histogram with one run.
///
/// [`MatchOp::encode`]: crate::MatchOp::encode
fn run_selected(encoded: &str, run: usize) -> bool {
    Labels::from([("__run__", run.to_string().as_str())])
        .matches(&Labels::from([("__run__", encoded)]))
}

/// Add a `__run__` label to every series in `stream`, disambiguating a
/// histogram identity that [`HistogramRunIndex`] found split across
/// incompatible configs.
///
/// `__run__` is therefore a RESERVED label name — an internal label under
/// the `__` rule (`labels::is_internal_label`), like `__name__` — a real user
/// label with that name (e.g. from `record --label __run__=x`) would
/// otherwise be silently overwritten here, which is exactly the
/// silent-coercion class this feature exists to prevent.
fn relabel_with_run(mut stream: HistogramStream, run: usize) -> HistogramStream {
    for labels in &mut stream.meta.series {
        debug_assert!(
            !labels.inner.contains_key("__run__"),
            "'__run__' is a reserved label name; a real label with this name would be \
             silently overwritten by the run-disambiguation policy"
        );
        labels.inner.insert("__run__".to_string(), run.to_string());
    }
    stream
}

/// Relabel one segment's histogram stream row by row: each row's series
/// becomes whatever its column presents as at the row's timestamp, and rows
/// the query's filter does not accept are dropped. Without a relabelling
/// the stream passes through.
///
/// Row by row because a histogram stream is one; the runs `split` gives a
/// counter have no equivalent here. An implementation answering `at` for
/// ascending timestamps of one column can keep its place.
fn relabel_histogram_stream(
    relabel: Option<Arc<dyn ColumnRelabel>>,
    name: &str,
    filter: &Labels,
    stream: HistogramStream,
) -> HistogramStream {
    let Some(relabel) = relabel else {
        return stream;
    };
    let name = name.to_string();
    let filter = filter.clone();
    let base = stream.meta.series.clone();
    // The relabelled series list grows as rows arrive; the meta must be
    // complete before the rows are consumed, so it is built from every
    // identity each column can present as, in column order, and rows map
    // into it.
    //
    // A set is keyed with how many earlier columns carry the column's own
    // labels: a stream's second column of one label set (two columns that
    // differ only by a storage key) presents under indices of its own, as
    // it has in the stream, rather than joining the first's.
    let nth: Vec<usize> = base
        .iter()
        .enumerate()
        .map(|(i, labels)| base[..i].iter().filter(|l| *l == labels).count())
        .collect();
    let mut series: Vec<Labels> = Vec::new();
    let mut position: HashMap<(Labels, usize), usize> = HashMap::default();
    for (labels, k) in base.iter().zip(&nth) {
        let sets = relabel
            .identities(&name, labels)
            .unwrap_or_else(|| vec![labels.clone()]);
        for l in sets {
            if let std::collections::hash_map::Entry::Vacant(e) = position.entry((l.clone(), *k)) {
                e.insert(series.len());
                series.push(l);
            }
        }
    }
    let rows = stream.rows.filter_map(move |mut row| {
        let column = &base[row.series_idx];
        let labels = relabel
            .at(&name, column, row.timestamp)
            .unwrap_or_else(|| column.clone());
        if !labels.matches(&filter) {
            return None;
        }
        row.series_idx = *position.get(&(labels, nth[row.series_idx]))?;
        Some(row)
    });
    HistogramStream {
        meta: HistogramStreamMeta {
            config: stream.meta.config,
            series,
        },
        rows: Box::new(rows),
    }
}

/// Chain per-segment histogram streams (all belonging to the same run — see
/// [`HistogramRunIndex`]) in segment order, remapping each stream's series
/// indices onto a unified series list so the same labels are ONE series
/// across segments. Unlike [`HistogramStream::merge`] (a k-way sort-merge
/// for independent files), this concatenates — preserving single-file
/// row-order semantics for segments of one table.
///
/// `identity` (built once at open, see [`SeriesIdentity`]) gives each
/// label set's position in O(1); the loop below still only materializes
/// entries for labels actually present in `streams` (a label-filtered query
/// may touch only a subset of `identity`'s full order), so it never invents
/// phantom empty series for labels the caller filtered out.
fn splice_histogram_streams(
    name: &str,
    identity: &SeriesIdentity,
    streams: Vec<HistogramStream>,
) -> Option<HistogramStream> {
    if streams.len() <= 1 {
        return streams.into_iter().next();
    }
    let config = streams[0].meta.config;
    // `check_histogram_configs` + `HistogramRunIndex` keep same-run streams
    // config-uniform, so this is belt-and-braces for a source composed some
    // other way. Log in release too: the failure mode is silently wrong
    // bucket boundaries, not a crash.
    if streams.iter().any(|s| s.meta.config != config) {
        tracing::error!(
            metric = name,
            "histogram configs differ across segments within one run; decoding every \
             segment under the first segment's config will produce wrong bucket \
             boundaries (this should have been rejected at open or split into runs)"
        );
    }
    debug_assert!(
        streams.iter().all(|s| s.meta.config == config),
        "segments spliced together must share a histogram config"
    );
    let mut series: Vec<Labels> = Vec::new();
    let mut local_of_global: HashMap<usize, usize> = HashMap::new();
    // Per series a segment holds two or more columns of (columns that
    // differ only by a storage key), a second output index of its labels.
    // A row of one of them at the time of the series' previous row from
    // another of its columns is given that index instead of the series',
    // so the two columns sharing a time stay two indices of one label set,
    // which a reader can refuse (metriken-query's order check). Rows that
    // follow one another (a bound that moved mid-segment) keep one index.
    let mut collision_of_global: HashMap<usize, usize> = HashMap::new();
    let mut parts: Vec<Box<dyn Iterator<Item = crate::histogram_stream::HistogramRow> + Send>> =
        Vec::with_capacity(streams.len());
    for stream in streams {
        let globals: Vec<Option<usize>> = stream
            .meta
            .series
            .iter()
            .map(|labels| identity.position(name, labels))
            .collect();
        let remap: Vec<usize> = stream
            .meta
            .series
            .iter()
            .zip(&globals)
            .map(|(labels, global)| match global {
                Some(global) => *local_of_global.entry(*global).or_insert_with(|| {
                    series.push(labels.clone());
                    series.len() - 1
                }),
                None => {
                    // Shouldn't happen: `identity` was built from the union
                    // of these same segments' histogram columns. Defensive
                    // fallback so a mismatch degrades to an extra series,
                    // not a panic.
                    tracing::warn!(
                        metric = name,
                        ?labels,
                        "histogram series missing from open-time identity index"
                    );
                    series.push(labels.clone());
                    series.len() - 1
                }
            })
            .collect();
        // A series this segment holds under two or more local indices
        // gets its collision index, for each of them.
        let mut count: HashMap<usize, usize> = HashMap::new();
        for global in globals.iter().flatten() {
            *count.entry(*global).or_insert(0) += 1;
        }
        let collision: Vec<Option<usize>> = globals
            .iter()
            .enumerate()
            .map(|(i, global)| {
                let global = (*global).filter(|g| count[g] > 1)?;
                Some(*collision_of_global.entry(global).or_insert_with(|| {
                    series.push(stream.meta.series[i].clone());
                    series.len() - 1
                }))
            })
            .collect();
        // Per output index, the time and local index of its last row.
        let mut last: HashMap<usize, (u64, usize)> = HashMap::new();
        parts.push(Box::new(stream.rows.map(move |mut row| {
            let local = row.series_idx;
            let out = remap[local];
            row.series_idx = out;
            if let Some(alt) = collision[local] {
                if let Some(&(ts, from)) = last.get(&out) {
                    if ts == row.timestamp && from != local {
                        row.series_idx = alt;
                    }
                }
            }
            last.insert(out, (row.timestamp, local));
            row
        })));
    }
    Some(HistogramStream {
        meta: HistogramStreamMeta { config, series },
        rows: Box::new(parts.into_iter().flatten()),
    })
}

impl SegmentedSource {
    /// The run index and series identity of the histograms of `kind`.
    fn histogram_state(&self, kind: HistKind) -> (&HistogramRunIndex, &SeriesIdentity) {
        self.state.listing.histogram_state(kind)
    }

    /// [`DataSource::histogram_stream`] for the histograms of `kind`.
    fn histogram_stream_of(
        &self,
        kind: HistKind,
        name: &str,
        filter: &Labels,
        start_ns: u64,
        end_ns: u64,
    ) -> Option<HistogramStream> {
        let (runs, identity) = self.histogram_state(kind);
        if runs.run_count(name) <= 1 {
            // No conflict, so the segments' own labels carry no `__run__`.
            // `__run__` routes as `"0"` for the one run, as `columns()` sees
            // it, so a matcher is decided against that value. A dashboard
            // can pin `__run__="0"` to keep one query working across an A/B
            // pair where only the other side drifted.
            let mut effective = filter.clone();
            if let Some(v) = effective.inner.remove("__run__") {
                if !run_selected(&v, 0) {
                    return None;
                }
            }
            let seg_filter = self.segment_filter(name, &effective);
            let streams: Vec<HistogramStream> = self
                .touched(start_ns, end_ns)
                .filter_map(|(_, seg)| match kind {
                    HistKind::Counting => seg.histogram_stream(name, &seg_filter, start_ns, end_ns),
                    HistKind::Gauge => {
                        seg.gauge_histogram_stream(name, &seg_filter, start_ns, end_ns)
                    }
                })
                .map(|s| relabel_histogram_stream(self.relabel.clone(), name, &effective, s))
                .collect();
            return splice_histogram_streams(name, identity, streams);
        }

        // Cross-segment histogram config conflict: `name` carries more than
        // one distinct (grouping_power, max_value_power) across segments
        // (a `.rez` agent restart retuned the sampler mid-recording). Each
        // config is its own run, disambiguated by a `__run__` label; an
        // unqualified selector (no explicit `__run__`) resolves to the
        // FIRST run rather than mixing configs — split, warn, never coerce.
        // A `__run__` matcher reads the run it selects. One that selects
        // several reads none: their configs differ, and one stream holds
        // one config.
        let (want_run, inner_filter) = match filter.inner.get("__run__") {
            Some(v) => {
                let selected: Vec<usize> = (0..runs.run_count(name))
                    .filter(|&run| run_selected(v, run))
                    .collect();
                let [want] = selected[..] else {
                    if selected.len() > 1 {
                        tracing::warn!(
                            metric = name,
                            "a __run__ matcher selects runs {selected:?}, whose histogram \
                             configs differ; select one with __run__=\"<n>\""
                        );
                    }
                    return None;
                };
                let mut f = filter.clone();
                f.inner.remove("__run__");
                (want, f)
            }
            None => (0usize, filter.clone()),
        };

        let seg_filter = self.segment_filter(name, &inner_filter);
        let streams: Vec<HistogramStream> = self
            .touched(start_ns, end_ns)
            .filter(|(idx, _)| runs.segment_run(name, *idx) == Some(want_run))
            .filter_map(|(_, seg)| match kind {
                HistKind::Counting => seg.histogram_stream(name, &seg_filter, start_ns, end_ns),
                HistKind::Gauge => seg.gauge_histogram_stream(name, &seg_filter, start_ns, end_ns),
            })
            .map(|s| relabel_histogram_stream(self.relabel.clone(), name, &inner_filter, s))
            .collect();

        let spliced = splice_histogram_streams(name, identity, streams)?;
        Some(relabel_with_run(spliced, want_run))
    }
}

impl DataSource for SegmentedSource {
    fn counter_scan(
        &self,
        name: &str,
        filter: &Labels,
        start_ns: u64,
        end_ns: u64,
    ) -> Option<crate::scan::CounterScan<'_>> {
        self.scan_counters(name, filter, start_ns, end_ns)
    }

    fn counters(
        &self,
        name: &str,
        filter: &Labels,
        start_ns: u64,
        end_ns: u64,
    ) -> Option<Counters> {
        // Slots sized/positioned from the open-time identity index: O(1)
        // per incoming sample instead of the O(series) `Vec` scan splicing
        // used to do (see `SeriesIdentity`). A label-filtered query simply
        // leaves the non-matching slots `None`, dropped by `flatten()`
        // below — same outcome as before, just not by linear search.
        let order = self.state.listing.counter_identity.order(name);
        if order.is_empty() {
            return None;
        }
        let mut slots: Vec<Option<Counter>> = (0..order.len()).map(|_| None).collect();
        let seg_filter = self.segment_filter(name, filter);
        for (_, seg) in self.touched(start_ns, end_ns) {
            let Some(chunk) = seg.counters(name, &seg_filter, start_ns, end_ns) else {
                continue;
            };
            for c in chunk
                .series
                .into_iter()
                .flat_map(|c| relabel_counter(self.relabel.as_deref(), name, filter, c))
            {
                match self
                    .state
                    .listing
                    .counter_identity
                    .position(name, &c.labels)
                {
                    Some(pos) => match &mut slots[pos] {
                        Some(a) => merge_counter(a, c),
                        slot => *slot = Some(c),
                    },
                    None => {
                        tracing::warn!(
                            metric = name,
                            labels = ?c.labels,
                            "counter series missing from open-time identity index; dropping"
                        );
                    }
                }
            }
        }
        let series: Vec<Counter> = slots.into_iter().flatten().collect();
        if series.is_empty() {
            None
        } else {
            Some(Counters { series })
        }
    }

    /// Its streams set neither `interval` nor `source`.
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

    /// One stream per series the filter accepts, each reading its own column
    /// out of each touched segment as it is pulled. What `counters` holds
    /// all at once, this holds one segment's worth of one series at a time;
    /// an aggregate pulling every series in lockstep keeps the segment they
    /// are all reading open and the decoded columns in the pool.
    fn counter_streams<'s>(
        &'s self,
        name: &str,
        filter: &Labels,
        start_ns: u64,
        end_ns: u64,
    ) -> Option<Vec<crate::CounterStream<'s>>> {
        let order = self.state.listing.counter_identity.order(name);
        if order.is_empty() {
            return None;
        }
        let table = self.state.counter_columns.get(name)?;
        let name: Arc<str> = Arc::from(name);
        // Few series: a long segment may decode only each one's pages. Many:
        // each segment decodes a row group once for all of them.
        let selective = order.iter().filter(|l| l.matches(filter)).count()
            <= crate::parquet::PRUNE_MAX_OCCUPANTS;
        let mut out = Vec::new();
        for (pos, labels) in order.iter().enumerate() {
            if !labels.matches(filter) {
                continue;
            }
            let Some(locations) = table.by_series.get(pos) else {
                continue;
            };
            let windowed = locations
                .first()
                .is_some_and(|l| l.position.begin_col.is_some() && l.position.width_col.is_some());
            let float = locations.iter().any(|l| {
                l.position.float && self.state.catalog[l.segment as usize].touches(start_ns, end_ns)
            });
            let series_labels = Arc::clone(labels);
            let labels = Labels::clone(labels);
            let name = Arc::clone(&name);
            // A column whose footer says every cell is null gives no
            // sample, so its segment is not fetched: a read past a series'
            // last row ends without reading the segments after it.
            let samples = locations
                .iter()
                .filter(move |l| {
                    l.position.holds_values
                        && self.state.catalog[l.segment as usize].touches(start_ns, end_ns)
                })
                .filter_map(move |l| {
                    let idx = l.segment as usize;
                    let seg = match self.segment(idx) {
                        Ok(Some(seg)) => seg,
                        Ok(None) => return None,
                        Err(e) => {
                            tracing::warn!(segment = idx, "fetching a segment: {e}");
                            return None;
                        }
                    };
                    let chunk = seg.counter_column(&l.position, start_ns, end_ns, selective)?;
                    // A read of one occupant of a long column holds only that
                    // occupant's samples, which present as this series' labels
                    // throughout when the relabel's identities are fixed, so
                    // relabelling it would only rebuild them.
                    if l.position.occupant.is_some()
                        && self
                            .relabel
                            .as_deref()
                            .is_none_or(|r| r.identities_are_fixed())
                    {
                        return Some(vec![chunk.labeled(Labels::clone(&series_labels))]);
                    }
                    let chunk =
                        chunk.labeled(Labels::clone(&table.labels[l.column_labels as usize]));
                    // A relabelled column carries every occupant's samples;
                    // this stream is one occupant's.
                    let pieces =
                        relabel_counter(self.relabel.as_deref(), &name, &Labels::default(), chunk);
                    let mine: Vec<Counter> = pieces
                        .into_iter()
                        .filter(|c| c.labels == *series_labels)
                        .collect();
                    Some(mine)
                })
                .flatten()
                .flat_map(|c| crate::CounterStream::from(c).samples);
            out.push(crate::CounterStream {
                labels,
                windowed,
                float,
                interval: None,
                source: 0,
                samples: Box::new(samples),
            });
        }
        if out.is_empty() {
            None
        } else {
            Some(out)
        }
    }

    fn gauges(&self, name: &str, filter: &Labels, start_ns: u64, end_ns: u64) -> Option<Gauges> {
        let order = self.state.listing.gauge_identity.order(name);
        if order.is_empty() {
            return None;
        }
        let mut slots: Vec<Option<Gauge>> = (0..order.len()).map(|_| None).collect();
        let seg_filter = self.segment_filter(name, filter);
        for (_, seg) in self.touched(start_ns, end_ns) {
            let Some(chunk) = seg.gauges(name, &seg_filter, start_ns, end_ns) else {
                continue;
            };
            for g in chunk
                .series
                .into_iter()
                .flat_map(|g| relabel_gauge(self.relabel.as_deref(), name, filter, g))
            {
                match self.state.listing.gauge_identity.position(name, &g.labels) {
                    Some(pos) => match &mut slots[pos] {
                        Some(a) => merge_gauge(a, g),
                        slot => *slot = Some(g),
                    },
                    None => {
                        tracing::warn!(
                            metric = name,
                            labels = ?g.labels,
                            "gauge series missing from open-time identity index; dropping"
                        );
                    }
                }
            }
        }
        let series: Vec<Gauge> = slots.into_iter().flatten().collect();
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
        self.histogram_stream_of(HistKind::Counting, name, filter, start_ns, end_ns)
    }

    fn gauge_histogram_stream(
        &self,
        name: &str,
        filter: &Labels,
        start_ns: u64,
        end_ns: u64,
    ) -> Option<HistogramStream> {
        self.histogram_stream_of(HistKind::Gauge, name, filter, start_ns, end_ns)
    }

    /// The shortest of the present segments' intervals, or 1.0 with none.
    fn interval(&self) -> f64 {
        self.state
            .catalog
            .iter()
            .filter(|c| c.present)
            .map(|c| c.interval)
            .min_by(f64::total_cmp)
            .unwrap_or(1.0)
    }

    fn time_range(&self) -> Option<(u64, u64)> {
        self.state
            .catalog
            .iter()
            .filter_map(|c| c.span)
            .fold(None, |acc, (lo, hi)| match acc {
                None => Some((lo, hi)),
                Some((alo, ahi)) => Some((alo.min(lo), ahi.max(hi))),
            })
    }

    fn counter_names(&self) -> Vec<String> {
        self.state.listing.counter_identity.names()
    }

    fn gauge_names(&self) -> Vec<String> {
        self.state.listing.gauge_identity.names()
    }

    fn histogram_names(&self) -> Vec<String> {
        self.state.listing.histogram_identity.names()
    }

    fn gauge_histogram_names(&self) -> Vec<String> {
        self.state.listing.gauge_histogram_identity.names()
    }

    fn counter_labels(&self, name: &str) -> Vec<BTreeMap<String, String>> {
        self.state.listing.counter_labels(name)
    }

    fn gauge_labels(&self, name: &str) -> Vec<BTreeMap<String, String>> {
        self.state.listing.gauge_labels(name)
    }

    fn histogram_labels(&self, name: &str) -> Vec<BTreeMap<String, String>> {
        self.state
            .listing
            .histogram_labels(HistKind::Counting, name)
    }

    fn gauge_histogram_labels(&self, name: &str) -> Vec<BTreeMap<String, String>> {
        self.state.listing.histogram_labels(HistKind::Gauge, name)
    }

    fn duplicated_series(&self, name: &str) -> Vec<BTreeMap<String, String>> {
        self.state.duplicated.get(name).cloned().unwrap_or_default()
    }

    fn metric_units(&self, name: &str) -> Vec<Option<String>> {
        self.state.units.get(name).cloned().unwrap_or_default()
    }

    fn file_metadata(&self) -> HashMap<String, String> {
        self.state.file_metadata.clone()
    }

    fn metadata_get(&self, key: &str) -> Option<String> {
        self.state.file_metadata.get(key).cloned()
    }

    fn column_map(&self) -> HashMap<String, HashMap<Labels, String>> {
        self.state.column_map.clone()
    }

    fn sample_timestamps(&self) -> Vec<u64> {
        // Per-sample timestamps, concatenated in segment order — same splice
        // contract as the query path, no sort/dedup. Reads every segment
        // present at open, and keeps none it opens: a scan of a table's
        // whole range would otherwise fill the pool to its budget.
        let mut out = Vec::new();
        let present = self.state.catalog.iter().enumerate();
        for idx in present.filter(|(_, c)| c.present).map(|(idx, _)| idx) {
            match self.segment_kept(idx, false) {
                Ok(Some(seg)) => out.extend(seg.sample_timestamps()),
                Ok(None) => {}
                Err(e) => tracing::warn!(segment = idx, "fetching a segment: {e}"),
            }
        }
        out
    }
}

/// Per segment, how a read column's rows map to series.
struct ColPlan {
    begin: Option<u32>,
    width: Option<u32>,
    wide: Option<usize>,
    long: HashMap<u64, usize>,
}

/// A segmented source's counter scan: the planned segments, read a chunk at
/// a time, one thread per segment where threads exist.
struct SegmentedScan<'a> {
    source: &'a SegmentedSource,
    plans: BTreeMap<u32, HashMap<u32, ColPlan>>,
    segments: Vec<u32>,
    /// `rest_from[i]`: the earliest catalog start of `segments[i..]`;
    /// `None` when one of them has no span.
    rest_from: Vec<Option<u64>>,
    /// Per series, the last place in `segments` of a segment planned to
    /// read it whose column of it can hold a value (footer statistics);
    /// `None` when there is none.
    last_at: Vec<Option<usize>>,
    next: usize,
    start: u64,
    end: u64,
}

impl SegmentedScan<'_> {
    /// Segment `seg`'s planned columns. `Ok(None)` for a segment the store
    /// no longer has, as the per-series path skips it.
    fn read(&self, seg: u32) -> Result<Option<crate::scan::ScanSegment>, crate::scan::ScanError> {
        use crate::scan::{RowSeries, ScanColumn, ScanError, ScanSegment};
        let reader = match self.source.segment(seg as usize) {
            Ok(Some(r)) => r,
            Ok(None) => return Ok(None),
            Err(e) => {
                tracing::warn!(segment = seg, "fetching a segment: {e}");
                return Err(ScanError);
            }
        };
        // In column order: the rate path sums a grid point's members in the
        // order it receives them, so the order must not change from one read
        // to the next.
        let mut read_cols: Vec<(u32, &ColPlan)> =
            self.plans[&seg].iter().map(|(col, p)| (*col, p)).collect();
        read_cols.sort_unstable_by_key(|(col, _)| *col);
        let mut cols: Vec<usize> = Vec::new();
        for (col, p) in &read_cols {
            cols.push(*col as usize);
            cols.extend(p.begin.map(|c| c as usize));
            cols.extend(p.width.map(|c| c as usize));
        }
        let Some(columns) = reader.batch_columns(&cols, self.start, self.end) else {
            return Err(ScanError);
        };
        let series = columns
            .batches
            .iter()
            .map(|batch| {
                let occupant = columns.occupant.and_then(|c| columns.u64s(batch, c));
                read_cols
                    .iter()
                    .map(|(_, p)| match (p.wide, occupant) {
                        (Some(s), _) if p.long.is_empty() => RowSeries::One(s as u32),
                        (_, Some(occ)) => RowSeries::PerRow(
                            (0..batch.num_rows())
                                .map(|r| {
                                    (!arrow::array::Array::is_null(occ, r))
                                        .then(|| p.long.get(&occ.value(r)))
                                        .flatten()
                                        .map_or(u32::MAX, |s| *s as u32)
                                })
                                .collect(),
                        ),
                        _ => RowSeries::PerRow(Vec::new()),
                    })
                    .collect()
            })
            .collect();
        let cols = read_cols
            .iter()
            .map(|(col, p)| ScanColumn {
                values: *col as usize,
                begin: p.begin.map(|c| c as usize),
                width: p.width.map(|c| c as usize),
            })
            .collect();
        Ok(Some(ScanSegment {
            columns,
            cols,
            series,
        }))
    }
}

impl crate::scan::ChunkReader for SegmentedScan<'_> {
    fn next_chunk(
        &mut self,
        n: usize,
    ) -> Result<Option<crate::scan::ScanChunk>, crate::scan::ScanError> {
        if self.next >= self.segments.len() {
            return Ok(None);
        }
        let to = (self.next + n.max(1)).min(self.segments.len());
        let chunk = &self.segments[self.next..to];
        let this = &*self;
        let segments = read_all(chunk, &|seg| this.read(seg))
            .into_iter()
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .flatten()
            .collect();
        self.next = to;
        let rest_start = if to == self.segments.len() {
            None
        } else {
            self.rest_from[to]
        };
        Ok(Some(crate::scan::ScanChunk {
            segments,
            rest_start,
            ended: Vec::new(),
        }))
    }

    /// From the plan: whether a segment not read yet is planned to read
    /// `series` and its column there can hold a value.
    fn later_rows(&self, series: u32) -> crate::scan::LaterRows {
        use crate::scan::LaterRows;
        match self.last_at.get(series as usize) {
            Some(Some(last)) if *last >= self.next => LaterRows::Possible,
            Some(_) => LaterRows::None,
            None => LaterRows::Unknown,
        }
    }

    /// From the catalog: the earliest start of the segments not read yet;
    /// `None` when none remain.
    fn unread_start(&self) -> Option<u64> {
        if self.next >= self.segments.len() {
            return None;
        }
        self.rest_from[self.next]
    }
}

/// Read `segments`, in parallel where threads exist, in their order. A
/// panic in a read is raised again here.
fn read_all<T, F>(segments: &[u32], read: &F) -> Vec<T>
where
    T: Send,
    F: Fn(u32) -> T + Sync,
{
    #[cfg(target_arch = "wasm32")]
    {
        segments.iter().map(|s| read(*s)).collect()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        if segments.len() < 2 {
            return segments.iter().map(|s| read(*s)).collect();
        }
        std::thread::scope(|scope| {
            let handles: Vec<_> = segments
                .iter()
                .map(|s| scope.spawn(move || read(*s)))
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap_or_else(|p| std::panic::resume_unwind(p)))
                .collect()
        })
    }
}

#[cfg(test)]
mod internal_tests {
    use std::sync::Arc;

    use arrow::array::{ArrayRef, UInt64Array};

    use arrow::datatypes::{DataType, Field, Schema};
    use arrow::record_batch::RecordBatch;
    use parquet::arrow::ArrowWriter;
    use parquet::basic::Compression;
    use parquet::file::metadata::KeyValue;
    use parquet::file::properties::WriterProperties;

    use super::*;
    use crate::parquet::MultiParquetSource;

    /// [`segment_histogram_labeled`] where a row's cell may be null: a
    /// member absent that tick, as a wide table stores it.
    fn segment_histogram_nullable(
        name: &str,
        grouping_power: u8,
        max_value_power: u8,
        labels: &[(&str, &str)],
        rows: &[(u64, Option<Vec<u64>>)],
    ) -> Vec<u8> {
        use arrow::array::ListArray;
        use arrow::buffer::NullBuffer;
        use arrow::buffer::OffsetBuffer;

        let mut meta = HashMap::new();
        meta.insert("metric".to_string(), name.to_string());
        meta.insert("metric_type".to_string(), "histogram".to_string());
        meta.insert("grouping_power".to_string(), grouping_power.to_string());
        meta.insert("max_value_power".to_string(), max_value_power.to_string());
        for (k, v) in labels {
            meta.insert(k.to_string(), v.to_string());
        }

        let item = Arc::new(Field::new("item", DataType::UInt64, true));
        let schema = Arc::new(Schema::new(vec![
            Field::new("timestamp", DataType::UInt64, false),
            Field::new(
                format!("{name}:buckets"),
                DataType::List(item.clone()),
                true,
            )
            .with_metadata(meta),
        ]));

        let kv = vec![KeyValue {
            key: "sampling_interval_ms".to_string(),
            value: Some("1000".to_string()),
        }];
        let props = WriterProperties::builder()
            .set_compression(Compression::UNCOMPRESSED)
            .set_key_value_metadata(Some(kv))
            .build();

        let mut buf = Vec::new();
        let mut writer = ArrowWriter::try_new(&mut buf, schema.clone(), Some(props)).unwrap();

        let ts: Vec<u64> = rows.iter().map(|(t, _)| *t).collect();
        let mut offsets: Vec<i32> = vec![0];
        let mut flat: Vec<u64> = Vec::new();
        for (_, buckets) in rows {
            flat.extend(buckets.iter().flatten());
            offsets.push(flat.len() as i32);
        }
        let valid = NullBuffer::from_iter(rows.iter().map(|(_, b)| b.is_some()));
        let list = ListArray::new(
            item,
            OffsetBuffer::new(offsets.into()),
            Arc::new(UInt64Array::from(flat)),
            Some(valid),
        );
        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(UInt64Array::from(ts)) as ArrayRef,
                Arc::new(list) as ArrayRef,
            ],
        )
        .unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();
        buf
    }

    /// [`segment_histogram`] with labels on the column.
    fn segment_histogram_labeled(
        name: &str,
        grouping_power: u8,
        max_value_power: u8,
        labels: &[(&str, &str)],
        rows: &[(u64, Vec<u64>)],
    ) -> Vec<u8> {
        let rows: Vec<(u64, Option<Vec<u64>>)> =
            rows.iter().map(|(t, b)| (*t, Some(b.clone()))).collect();
        segment_histogram_nullable(name, grouping_power, max_value_power, labels, &rows)
    }

    /// Histogram variant of [`segment`]: one `List<UInt64>` bucket column
    /// carrying the histogram config in field metadata. `rows` is
    /// `(ts, buckets)`; every row must have `config.total_buckets()` entries.
    fn segment_histogram(
        name: &str,
        grouping_power: u8,
        max_value_power: u8,
        rows: &[(u64, Vec<u64>)],
    ) -> Vec<u8> {
        segment_histogram_labeled(name, grouping_power, max_value_power, &[], rows)
    }

    /// A child that holds its column descriptors only as an owned copy
    /// (`columns_desc`, no `columns_desc_ref`), as a source other than a
    /// parquet file may. It answers no reads.
    struct OwnedDescs(Vec<crate::parquet::ColDesc>);

    impl DataSource for OwnedDescs {
        fn counters(&self, _: &str, _: &Labels, _: u64, _: u64) -> Option<Counters> {
            None
        }
        fn gauges(&self, _: &str, _: &Labels, _: u64, _: u64) -> Option<Gauges> {
            None
        }
        fn histogram_stream(&self, _: &str, _: &Labels, _: u64, _: u64) -> Option<HistogramStream> {
            None
        }
        fn interval(&self) -> f64 {
            1.0
        }
        fn time_range(&self) -> Option<(u64, u64)> {
            None
        }
        fn counter_names(&self) -> Vec<String> {
            Vec::new()
        }
        fn gauge_names(&self) -> Vec<String> {
            Vec::new()
        }
        fn histogram_names(&self) -> Vec<String> {
            Vec::new()
        }
        fn counter_labels(&self, _: &str) -> Vec<BTreeMap<String, String>> {
            Vec::new()
        }
        fn gauge_labels(&self, _: &str) -> Vec<BTreeMap<String, String>> {
            Vec::new()
        }
        fn histogram_labels(&self, _: &str) -> Vec<BTreeMap<String, String>> {
            Vec::new()
        }
        fn column_map(&self) -> HashMap<String, HashMap<Labels, String>> {
            HashMap::new()
        }
        fn columns_desc(&self) -> Vec<crate::parquet::ColDesc> {
            self.0.clone()
        }
    }

    /// A segment's column lists carry each child's injected labels and keep
    /// schema order, the same whether the child lends its descriptors
    /// (`columns_desc_ref`) or only copies them out (`columns_desc`).
    #[test]
    fn column_lists_are_the_same_from_borrowed_and_owned_descriptors() {
        let n = ::histogram::Config::new(2, 8).unwrap().total_buckets();
        let open = |name: &str| {
            let bytes = segment_histogram_labeled(
                name,
                2,
                8,
                &[("k", "x")],
                &[(1_000_000_000, vec![0; n])],
            );
            let seg =
                MultiParquetSource::open_bytes_with_pool(bytes, BufferPool::new(1 << 20)).unwrap();
            Arc::clone(&seg.files[0].0)
        };
        let (first, second) = (open("h1"), open("h2"));
        let extra = Labels::from([("job", "b")]);
        let borrowed = MultiParquetSource {
            files: vec![
                (Arc::clone(&first), extra.clone()),
                (Arc::clone(&second), extra.clone()),
            ],
        };
        let mut descs = first.columns_desc();
        descs.extend(second.columns_desc());
        let owned = MultiParquetSource {
            files: vec![(Arc::new(OwnedDescs(descs)) as Arc<dyn DataSource>, extra)],
        };
        assert!(first.columns_desc_ref().is_some());
        let labels = Labels::from([("job", "b"), ("k", "x")]);
        let columns = vec![
            ("h1".to_string(), labels.clone()),
            ("h2".to_string(), labels),
        ];
        let configs = BTreeMap::from([("h1".to_string(), (2, 8)), ("h2".to_string(), (2, 8))]);
        let variants = BTreeMap::from([
            ("h1".to_string(), vec![(2, 8)]),
            ("h2".to_string(), vec![(2, 8)]),
        ]);
        for (how, source) in [("borrowed", &borrowed), ("owned", &owned)] {
            assert_eq!(
                source.histogram_columns_of(HistKind::Counting),
                columns,
                "{how}"
            );
            assert_eq!(
                source.histogram_configs_of(HistKind::Counting),
                configs,
                "{how}"
            );
            assert_eq!(
                source.histogram_config_variants_of(HistKind::Counting),
                variants,
                "{how}"
            );
        }
    }

    /// Direct unit test of the windows policy in [`merge_counter`] /
    /// [`merge_gauge`] — the merge step the O(1)-indexed splice path in
    /// [`SegmentedSource::counters`]/`::gauges` uses for a repeat identity.
    /// The end-to-end query path cannot discriminate here:
    /// `collect_to_matrix` reports `intervals: None` unless every point has a
    /// band, so a splice that kept one segment's (now short and misattributed)
    /// windows looks identical from outside. These assertions read the merged
    /// `windows` field itself. (Every case here operates on a single series
    /// at position 0 — this test is about the windows-merge policy, not
    /// identity matching across multiple series; that's covered by
    /// `two_label_sets_splice_independently_across_three_segments`.)
    #[test]
    fn merge_counter_drops_windows_on_mixed_coverage() {
        let counter = |windows: Option<Vec<(u64, u64)>>| Counter {
            labels: Labels::default(),
            timestamps: vec![1, 2],
            values: vec![10, 20].into(),
            windows,
        };
        let with = || Some(vec![(0u64, 1u64), (1, 2)]);

        // Some then None -> None.
        let mut a = counter(with());
        merge_counter(&mut a, counter(None));
        assert!(
            a.windows.is_none(),
            "a later segment without windows must drop the band, not leave a \
             short window vector misaligned with {} timestamps",
            a.timestamps.len()
        );

        // None then Some -> None (windows must never attach to the wrong samples).
        let mut a = counter(None);
        merge_counter(&mut a, counter(with()));
        assert!(a.windows.is_none());

        // Some then Some -> concatenated, one entry per timestamp.
        let mut a = counter(with());
        merge_counter(&mut a, counter(with()));
        assert_eq!(a.windows.as_ref().map(Vec::len), Some(4));
        assert_eq!(a.timestamps.len(), 4);

        // Gauges follow the same policy.
        let gauge = |windows: Option<Vec<(u64, u64)>>| Gauge {
            labels: Labels::default(),
            timestamps: vec![1, 2],
            values: vec![10, 20].into(),
            windows,
        };
        let mut a = gauge(with());
        merge_gauge(&mut a, gauge(None));
        assert!(a.windows.is_none());

        let mut a = gauge(None);
        merge_gauge(&mut a, gauge(with()));
        assert!(a.windows.is_none());

        let mut a = gauge(with());
        merge_gauge(&mut a, gauge(with()));
        assert_eq!(a.windows.as_ref().map(Vec::len), Some(4));
    }

    #[test]
    fn histogram_run_index_flags_cross_segment_config_drift() {
        // Direct unit test of the split-detection step `histogram_power_drift_splits_series`
        // exercises end-to-end: two segments with different powers for the
        // same name must resolve to two runs, each segment assigned to its
        // own run in first-appearance order. This is also where
        // `HistogramRunIndex::report` logs the "splitting into __run__
        // series" warning (see its doc comment) — once per open, not once
        // per query.
        let n2 = ::histogram::Config::new(2, 8).unwrap().total_buckets();
        let n3 = ::histogram::Config::new(3, 8).unwrap().total_buckets();
        let seg_a = MultiParquetSource::open_bytes_with_pool(
            segment_histogram("latency", 2, 8, &[(1_000_000_000, vec![0u64; n2])]),
            BufferPool::new(64 * 1024 * 1024),
        )
        .unwrap();
        let seg_b = MultiParquetSource::open_bytes_with_pool(
            segment_histogram("latency", 3, 8, &[(2_000_000_000, vec![0u64; n3])]),
            BufferPool::new(64 * 1024 * 1024),
        )
        .unwrap();

        let mut index = HistogramRunIndex::default();
        for (idx, seg) in [seg_a, seg_b].iter().enumerate() {
            index.observe(idx, seg.histogram_configs());
        }
        index.report();
        assert_eq!(
            index.run_count("latency"),
            2,
            "two distinct configs must resolve to two runs"
        );
        assert_eq!(index.segment_run("latency", 0), Some(0));
        assert_eq!(index.segment_run("latency", 1), Some(1));

        // A name with a single config anywhere is not a conflict.
        assert_eq!(index.run_count("no_such_metric"), 1);
    }

    /// A listing of the segments' columns lists a histogram's runs as the
    /// segmented source does.
    #[test]
    fn a_listing_of_segment_columns_tags_runs() {
        let n2 = ::histogram::Config::new(2, 8).unwrap().total_buckets();
        let n3 = ::histogram::Config::new(3, 8).unwrap().total_buckets();
        let segments = vec![
            segment_histogram("latency", 2, 8, &[(1_000_000_000, vec![0u64; n2])]),
            segment_histogram("latency", 3, 8, &[(2_000_000_000, vec![0u64; n3])]),
        ];
        let columns: Vec<SegmentColumns> = segments
            .iter()
            .map(|bytes| {
                let seg = MultiParquetSource::open_bytes_with_pool(
                    bytes.clone(),
                    BufferPool::new(64 * 1024 * 1024),
                )
                .unwrap();
                SegmentColumns::of(&seg).unwrap()
            })
            .collect();
        let listing = Listing::new(&columns, None);
        let source = SegmentedSource::open_with_pool(
            Arc::new(InMemorySegments::new(segments)),
            BufferPool::new(64 * 1024 * 1024),
        )
        .unwrap();
        let listed = listing.histogram_labels(HistKind::Counting, "latency");
        assert_eq!(listed, source.histogram_labels("latency"));
        assert_eq!(listed.len(), 2);
        assert!(listed.iter().all(|l| l.contains_key("__run__")));
    }

    /// A counter segment of `n` wide columns, one per value of label `id`,
    /// in schema order, with `rows` rows a second apart.
    fn segment_wide_counter(name: &str, n: usize, rows: u64) -> Vec<u8> {
        let mut fields = vec![Field::new("timestamp", DataType::UInt64, false)];
        for i in 0..n {
            let mut meta = HashMap::new();
            meta.insert("metric".to_string(), name.to_string());
            meta.insert("metric_type".to_string(), "counter".to_string());
            meta.insert("id".to_string(), i.to_string());
            fields.push(
                Field::new(format!("{name}__{i}"), DataType::UInt64, true).with_metadata(meta),
            );
        }
        let schema = Arc::new(Schema::new(fields));
        let kv = vec![KeyValue {
            key: "sampling_interval_ms".to_string(),
            value: Some("1000".to_string()),
        }];
        let props = WriterProperties::builder()
            .set_compression(Compression::UNCOMPRESSED)
            .set_key_value_metadata(Some(kv))
            .build();
        let mut buf = Vec::new();
        let mut writer = ArrowWriter::try_new(&mut buf, schema.clone(), Some(props)).unwrap();
        let ts: Vec<u64> = (1..=rows).map(|t| t * 1_000_000_000).collect();
        let mut columns: Vec<ArrayRef> = vec![Arc::new(UInt64Array::from(ts)) as ArrayRef];
        for i in 0..n as u64 {
            let values: Vec<u64> = (1..=rows).map(|t| t * (i + 1)).collect();
            columns.push(Arc::new(UInt64Array::from(values)) as ArrayRef);
        }
        let batch = RecordBatch::try_new(schema, columns).unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();
        buf
    }

    /// The counter scan hands a segment's columns over in column order: the
    /// batched rate path sums a grid point's members in the order it
    /// receives them, so an order that changes from one read to the next
    /// changes the last bits of a sum.
    #[test]
    fn the_counter_scan_reads_a_segments_columns_in_column_order() {
        let segments = vec![
            segment_wide_counter("c", 200, 4),
            segment_wide_counter("c", 200, 4),
        ];
        let source = SegmentedSource::open_with_pool(
            Arc::new(InMemorySegments::new(segments)),
            BufferPool::new(1 << 26),
        )
        .unwrap();
        let mut scan = source
            .scan_counters("c", &Labels::default(), 0, u64::MAX)
            .expect("c scans");
        let mut read = 0;
        while let Some(chunk) = scan.next_chunk(1).expect("no read error") {
            for segment in &chunk.segments {
                let values: Vec<usize> = segment.cols.iter().map(|c| c.values).collect();
                assert_eq!(values.len(), 200, "every column is read");
                assert!(
                    values.is_sorted_by(|a, b| a < b),
                    "columns in column order: {values:?}"
                );
                read += 1;
            }
        }
        assert_eq!(read, 2);
    }
}
