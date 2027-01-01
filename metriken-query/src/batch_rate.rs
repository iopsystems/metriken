//! `rate`/`irate` of a counter on the evaluation grid, computed by a source
//! in one pass over its decoded columns rather than one sample stream per
//! series.
//!
//! A source that can decode a segment's columns at once (the segmented
//! reader) hands each sample to [`SeriesRate`], which computes
//! `CounterGridRate`'s points for samples pushed in increasing time order,
//! and writes them to a [`Sink`]: one vector of points per series, or
//! accumulators per group and grid point that reduce as `MergeReduce` does.
//!
//! With a [`UnionPlan`] the scanned series are members of process groups:
//! each group series' points pass through a [`UnionStage`], which answers a
//! point from the member S3 and S9 choose once every member has passed it
//! and the rows after it decide its coverage, so the combination streams
//! with the scan (`streaming::per_source` has the rules).
//!
//! An aggregate's values and bands can differ from the per-series path's in
//! the last bits of a float: they are summed in the order points are
//! computed rather than the order of the series. A grouped display read
//! that ends a series with fewer than nine samples early sums its points
//! earlier than a read that ends it at the last segment, so the two can
//! differ the same way.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use crate::display::BucketReducer;
use crate::labels::Labels;
use crate::promql::streaming::conflicts::{Conflicts, Reading, Row, SourceName};
use crate::promql::streaming::per_source::EpochEdges;
use crate::promql::streaming::{
    derive_group_labels, held_past, scalar_point, typical_spacing, AggOp, BinOp, GroupBy,
    LabeledPoints, Point, RateEdges, SPACING_PROBE,
};
use crate::scan::LaterRows;
use crate::types::CounterValue;

/// A counter column of a decoded batch: `UInt64` for an integer counter,
/// `Float64` for a float counter.
#[derive(Clone, Copy)]
pub(crate) enum CounterColumn<'b> {
    Int(&'b arrow::array::UInt64Array),
    Float(&'b arrow::array::Float64Array),
}

impl<'b> CounterColumn<'b> {
    /// Column `col` (a schema index) of `batch`; `None` when it is neither.
    pub(crate) fn of(
        columns: &metriken_storage::parquet::BatchColumns,
        batch: &'b arrow::record_batch::RecordBatch,
        col: usize,
    ) -> Option<Self> {
        columns
            .u64s(batch, col)
            .map(CounterColumn::Int)
            .or_else(|| columns.f64s(batch, col).map(CounterColumn::Float))
    }

    /// The value at row `r`; `None` when it is null.
    pub(crate) fn get(self, r: usize) -> Option<CounterValue> {
        use arrow::array::Array;
        match self {
            CounterColumn::Int(a) => (!a.is_null(r)).then(|| CounterValue::Int(a.value(r))),
            CounterColumn::Float(a) => (!a.is_null(r)).then(|| CounterValue::Float(a.value(r))),
        }
    }
}

/// What the dispatcher asks a source for.
pub(crate) struct GridRateRequest<'a> {
    /// The first sample time read: the grid's start less its lookback.
    pub data_start: u64,
    /// The first grid point.
    pub start_ns: u64,
    /// The last time a grid point can fall at.
    pub end_ns: u64,
    /// The spacing of the grid points.
    pub step_ns: u64,
    /// The window per point; see `CounterGridRate`.
    pub span_ns: u64,
    /// `rate(x[r])` with `span_ns` as `r`: a window starts as
    /// `CounterGridRate::over_range` says.
    pub range: bool,
    /// `increase(x[r])`: each point is the increase across its window
    /// (`CounterGridRate::over_increase`). Set with `range`.
    pub increase: bool,
    /// The reach of a series' window start (`range_start`), for a series
    /// that does not carry its table's interval.
    pub reach_ns: u64,
    /// Aggregate the series, or `None` for one result per series.
    pub group: Option<(AggOp, GroupBy<'a>)>,
    /// Reduce each series for display as its points are computed, or
    /// `None` for the points.
    pub display: Option<&'a GridDisplay>,
    /// The scanned series as the members of process groups (S9), or `None`
    /// for one result per scanned series.
    pub union: Option<&'a UnionPlan>,
}

/// How a scan of several recordings' series reads as their union: each
/// scanned series is one member's series of a result series (a unit), and a
/// unit of a process group answers each grid point from the member chosen by
/// S3 and S9, as `streaming::per_source::combine` does.
pub(crate) struct UnionPlan {
    /// Per scanned series: its unit.
    pub unit: Vec<usize>,
    pub units: Vec<UnionUnit>,
    /// Per scanned series.
    pub series: Vec<UnionMember>,
    /// The window a point reads, for the coverage rule.
    pub window: UnionWindow,
    /// Where conflicts between the members of a combined unit go (S4), and
    /// the metric they are of.
    pub conflicts: Option<(Arc<Conflicts>, String)>,
}

/// A result series of a [`UnionPlan`].
pub(crate) struct UnionUnit {
    pub labels: Labels,
    /// Whether its members are combined: a process group's series. A
    /// recording that is a group of one is its points as they are.
    pub combine: bool,
}

/// A scanned series of a [`UnionPlan`]: its member's read and rank.
pub(crate) struct UnionMember {
    /// Its member's first sample time read (the grid's start less its
    /// member's lookback).
    pub data_start: u64,
    /// The rows its member holds, `[lo, hi]` inclusive: `(0, u64::MAX)` for
    /// a whole source, else the member's span (one producer epoch of its
    /// source, a query scope's span for the source, or both intersected).
    /// A row of the scan outside it is not this series' row: it is neither
    /// a sample nor a row for the coverage rule.
    pub rows: (u64, u64),
    /// Its member's interval for the counter.
    pub interval_ns: u64,
    /// Its member's place in S3's rank, lowest first.
    pub rank: usize,
    /// Its rows read before and after the scan (`Tap::context_rows`).
    pub before: Vec<u64>,
    pub after: Vec<u64>,
    /// Its source as a conflict names it, and the source's first row; `None`
    /// for a series whose rows are not compared.
    pub source: Option<(SourceName, u64)>,
    /// Where its member, one producer epoch of its source, meets the
    /// source's other epochs ([`SeriesRate::within_epoch`]).
    pub epoch: EpochEdges,
}

/// The window a point at `t` reads: `[t - range, t]` for `rate`, one step
/// for `irate`.
#[derive(Clone, Copy)]
pub(crate) enum UnionWindow {
    Range(u64),
    Step(u64),
}

impl UnionWindow {
    fn ns(self) -> u64 {
        match self {
            UnionWindow::Range(r) | UnionWindow::Step(r) => r,
        }
    }
}

/// Where one partition's points go.
pub(crate) enum PartSink<'d> {
    Series(PerSeries),
    Groups(Grouped<Slot>),
    Display(DisplaySink<'d>),
    GroupsDisplay(Grouped<Compact>),
    Union(Box<UnionStage<'d>>),
}

impl<'d> PartSink<'d> {
    fn sink(&mut self) -> &mut dyn Sink {
        match self {
            PartSink::Series(s) => s,
            PartSink::Groups(g) => g,
            PartSink::Display(d) => d,
            PartSink::GroupsDisplay(g) => g,
            PartSink::Union(u) => &mut **u,
        }
    }

    /// The sink a union's stage passes points to, or this one.
    fn into_inner(self) -> Self {
        match self {
            PartSink::Union(mut u) => std::mem::replace(
                &mut *u.inner,
                PartSink::Series(PerSeries { points: Vec::new() }),
            ),
            other => other,
        }
    }

    fn stage(&mut self) -> Option<&mut UnionStage<'d>> {
        match self {
            PartSink::Union(u) => Some(u),
            _ => None,
        }
    }
}

/// One partition's stage between its members' rates and its sink: each
/// combined unit's points held until every member of it has passed the
/// point and its rows decide the coverage there, then the chosen point
/// passed on.
pub(crate) struct UnionStage<'d> {
    inner: Box<PartSink<'d>>,
    /// Per member series (local to the partition): its unit (local).
    member_unit: Vec<u32>,
    /// Per member series: its place among its unit's members.
    member_slot: Vec<u32>,
    /// Per member series: the coverage of its rows; `None` for a member of
    /// a unit that is not combined.
    tracks: Vec<Option<crate::promql::streaming::per_source::RowTrack>>,
    /// Per member series: the first time its member's rows can be at
    /// (`UnionMember::rows`); it has no point and no row before it.
    firsts: Vec<u64>,
    /// Per unit (local): its members (local) in rank order, and the grid
    /// indices with a member's point, each member's point there.
    units: Vec<StageUnit>,
    window: UnionWindow,
    /// The comparison of combined units' rows across sources (S4).
    compare: Option<StageCompare>,
    /// Points held now, and the most held at once.
    #[cfg(any(test, feature = "fixtures"))]
    held: (usize, usize),
}

/// Rows of a combined unit's members compared as the scan reads them. A
/// row is held until no member of another source can still read a row at
/// its time: each such member has read a later row of the series, has
/// ended, or starts later; or every segment not yet read starts later
/// (`read_to`). At most the rows of the chunks read since the earliest
/// unread segment's start are held.
struct StageCompare {
    conflicts: Arc<Conflicts>,
    metric: String,
    /// Per unit (local): its labels.
    labels: Vec<Labels>,
    /// Per member series (local).
    members: Vec<CompareMember>,
    /// Rows held now, and the most held at once.
    #[cfg(any(test, feature = "fixtures"))]
    held: (usize, usize),
}

struct CompareMember {
    /// Its source and the source's first row (0 when not known); `None`
    /// when not compared.
    source: Option<(SourceName, u64)>,
    /// Its rows held for a later row of another source at the same time:
    /// time, window and value, in time order.
    held: VecDeque<Row>,
    /// The time of its latest row.
    last: Option<u64>,
    ended: bool,
}

impl CompareMember {
    /// Whether it holds no row at `t` that has not been read yet.
    fn passed(&self, t: u64) -> bool {
        self.ended
            || self.source.as_ref().is_some_and(|(_, first)| t < *first)
            || self.last.is_some_and(|l| l > t)
    }
}

impl StageCompare {
    /// Member `m`'s row at `t` of unit `unit`, whose members are `members`:
    /// compared with the other sources' members' held rows at `t`, and held
    /// while one of them can still read a row at `t`.
    fn row(&mut self, unit: usize, members: &[usize], m: usize, row: Row) {
        if self.members[m].source.is_none() {
            return;
        }
        let t = row.0;
        for &o in members {
            if o == m || !self.compared(m, o) {
                continue;
            }
            let held = &self.members[o].held;
            let at = held.partition_point(|r| r.0 < t);
            let differs = held
                .range(at..)
                .take_while(|r| r.0 == t)
                .any(|r| r.1 == row.1 && r.2 != row.2);
            if let (true, Some((a, _)), Some((b, _))) =
                (differs, &self.members[m].source, &self.members[o].source)
            {
                let mut series = self.labels[unit].inner.clone();
                series.insert("__name__".to_string(), self.metric.clone());
                self.conflicts.add(series, a, b, t);
            }
        }
        self.members[m].last = Some(t);
        let open = members
            .iter()
            .any(|&o| o != m && self.compared(m, o) && !self.members[o].passed(t));
        if open {
            self.members[m].held.push_back(row);
            #[cfg(any(test, feature = "fixtures"))]
            {
                self.held.0 += 1;
                self.held.1 = self.held.1.max(self.held.0);
            }
        }
        self.forget(members);
    }

    /// Whether members `a` and `b` are of different sources compared.
    fn compared(&self, a: usize, b: usize) -> bool {
        match (&self.members[a].source, &self.members[b].source) {
            (Some((x, _)), Some((y, _))) => x.position != y.position,
            _ => false,
        }
    }

    /// Drop the held rows of `members` every other source's member has
    /// read past.
    fn forget(&mut self, members: &[usize]) {
        for &m in members {
            while let Some(&(t, _, _)) = self.members[m].held.front() {
                let done = members
                    .iter()
                    .all(|&o| o == m || !self.compared(m, o) || self.members[o].passed(t));
                if !done {
                    break;
                }
                self.members[m].held.pop_front();
                #[cfg(any(test, feature = "fixtures"))]
                {
                    self.held.0 -= 1;
                }
            }
        }
    }

    /// Every segment not yet read starts at `t` or later: drop the rows
    /// held before it, which no row read later can share a time with.
    fn read_to(&mut self, t: u64) {
        for m in &mut self.members {
            while m.held.front().is_some_and(|r| r.0 < t) {
                m.held.pop_front();
                #[cfg(any(test, feature = "fixtures"))]
                {
                    self.held.0 -= 1;
                }
            }
        }
    }
}

struct StageUnit {
    combine: bool,
    members: Vec<usize>,
    /// Per member (in rank order), its points not yet answered, in grid
    /// order: a member's points arrive in increasing time, so each is a
    /// queue, and a member read ahead of another holds only its own points.
    pending: Vec<VecDeque<(usize, Point)>>,
}

impl StageUnit {
    /// The first index a member holds a point at.
    fn first(&self) -> Option<usize> {
        self.pending
            .iter()
            .filter_map(|q| q.front().map(|(i, _)| *i))
            .min()
    }

    /// Member `k`'s point at `index`, the first held, if it has one.
    fn at(&self, k: usize, index: usize) -> Option<&Point> {
        self.pending[k]
            .front()
            .filter(|(i, _)| *i == index)
            .map(|(_, p)| p)
    }

    /// Drop the points at `index`, the first held; how many there were.
    fn drop_first(&mut self, index: usize) -> usize {
        let mut dropped = 0;
        for q in &mut self.pending {
            if q.front().is_some_and(|(i, _)| *i == index) {
                q.pop_front();
                dropped += 1;
            }
        }
        dropped
    }
}

impl UnionStage<'_> {
    /// Member `m`'s series has no more rows: its track decides the rest.
    fn end_member(&mut self, m: usize) {
        if let Some(t) = &mut self.tracks[m] {
            t.finish();
        }
        if let Some(c) = &mut self.compare {
            c.members[m].ended = true;
            let u = self.member_unit[m] as usize;
            c.forget(&self.units[u].members);
        }
    }

    /// The scan has read every row before `t`.
    fn read_to(&mut self, t: u64) {
        if let Some(c) = &mut self.compare {
            c.read_to(t);
        }
    }

    /// A row of member `m`'s series the scan reads for the grid, as its
    /// rate takes it: compared with the other sources' rows (S4).
    fn sample(&mut self, m: usize, ts: u64, window: Option<(u64, u64)>, value: CounterValue) {
        let Some(c) = &mut self.compare else {
            return;
        };
        let u = self.member_unit[m] as usize;
        if !self.units[u].combine {
            return;
        }
        c.row(
            u,
            &self.units[u].members,
            m,
            (ts, window, Reading::counter(value)),
        );
    }

    /// A row of member `m`'s series.
    fn row(&mut self, m: usize, ts: u64) {
        if let Some(t) = &mut self.tracks[m] {
            t.push(ts);
        }
    }

    /// Pass on every held point that can be answered.
    fn settle(&mut self, rates: &[SeriesRate], grid: &Grid) {
        for u in 0..self.units.len() {
            self.settle_unit(u, rates, grid);
        }
    }

    /// Pass on every point of the unit of member series `m` that can be
    /// answered: after a sample of `m`, only its unit can have become
    /// answerable.
    fn settle_member(&mut self, m: usize, rates: &[SeriesRate], grid: &Grid) {
        self.settle_unit(self.member_unit[m] as usize, rates, grid);
    }

    /// Pass on every held point of unit `u` that can be answered.
    fn settle_unit(&mut self, u: usize, rates: &[SeriesRate], grid: &Grid) {
        if !self.units[u].combine {
            return;
        }
        while let Some(index) = self.units[u].first() {
            let t = grid.start_ns + index as u64 * grid.step_ns;
            let unit = &self.units[u];
            // A member whose rows start after `t` (a later producer
            // epoch) has no point and no row at `t`, read or not.
            let ready = unit.members.iter().all(|&m| {
                t < self.firsts[m]
                    || (rates[m].pending_ns().is_none_or(|p| p > t)
                        && self.tracks[m].as_ref().is_some_and(|tr| tr.ready(t)))
            });
            if !ready {
                break;
            }
            let n = unit.members.len();
            let at = |k: usize| unit.at(k, index);
            let covers = |k: usize| {
                let m = unit.members[k];
                let track = self.tracks[m].as_ref().expect("combined");
                track.covers(t, self.window.ns())
            };
            let holds = |k: usize| {
                let m = unit.members[k];
                self.tracks[m].as_ref().expect("combined").holds(t)
            };
            let track = |k: usize| self.tracks[unit.members[k]].as_ref().expect("combined");
            // Past the chosen member's last row, the member with a point at
            // `t` that covers its window and has the latest row at or before
            // `t`, then rows past `t` in the run holding it, answers, as
            // `per_source::combine` decides for a range function (this stage
            // reads only `rate`, `irate` and, over groups of one member,
            // `increase`; never a value); ties to the higher ranked.
            let newer = |k: usize| -> usize {
                let Some((_, last)) = track(k).run_at(t).filter(|&(_, last)| last < t) else {
                    return k;
                };
                let mut best = (k, (last, false));
                for j in 0..n {
                    if at(j).is_none() || !covers(j) {
                        continue;
                    }
                    let Some(row) = track(j).latest(t) else {
                        continue;
                    };
                    let key = (row, track(j).run_at(t).is_some_and(|(_, end)| end > t));
                    if key > best.1 {
                        best = (j, key);
                    }
                }
                best.0
            };
            let pick = (0..n)
                .find(|&k| at(k).is_some() && covers(k))
                .or_else(|| (0..n).find(|&k| at(k).is_some() && holds(k)))
                .map(newer)
                .and_then(|k| at(k).copied());
            let _dropped = self.units[u].drop_first(index);
            #[cfg(any(test, feature = "fixtures"))]
            {
                self.held.0 -= _dropped;
            }
            if let Some(p) = pick {
                self.inner.sink().emit(u, index, p);
            }
            for &m in &self.units[u].members {
                if let Some(tr) = &mut self.tracks[m] {
                    tr.forget_before(t);
                }
            }
        }
    }

    /// No more rows or points: every track finished and every held point
    /// passed on.
    fn finish(&mut self, rates: &[SeriesRate], grid: &Grid) {
        for t in self.tracks.iter_mut().flatten() {
            t.finish();
        }
        self.settle(rates, grid);
    }

    /// The earliest grid point unit `u` still holds.
    fn held_ns(&self, u: usize, grid: &Grid) -> Option<u64> {
        self.units[u]
            .first()
            .map(|i| grid.start_ns + i as u64 * grid.step_ns)
    }
}

impl Sink for UnionStage<'_> {
    fn emit(&mut self, series: usize, index: usize, point: Point) {
        let u = self.member_unit[series] as usize;
        if !self.units[u].combine {
            self.inner.sink().emit(u, index, point);
            return;
        }
        let k = self.member_slot[series] as usize;
        self.units[u].pending[k].push_back((index, point));
        #[cfg(any(test, feature = "fixtures"))]
        {
            self.held.0 += 1;
            self.held.1 = self.held.1.max(self.held.0);
        }
    }
}

#[cfg(any(test, feature = "fixtures"))]
thread_local! {
    /// The most points each union stage dropped on this thread held at once,
    /// summed over the stages: for one batched read, an upper bound on the
    /// points its partitions held together.
    pub(crate) static UNION_HELD_PEAK: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

#[cfg(any(test, feature = "fixtures"))]
thread_local! {
    /// The most rows each union stage dropped on this thread held at once
    /// for comparing sources (S4), summed over the stages.
    pub(crate) static UNION_ROWS_HELD_PEAK: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

#[cfg(any(test, feature = "fixtures"))]
thread_local! {
    /// The most rows each track of each union stage dropped on this thread
    /// kept at once for the latest row at or before a grid point, summed
    /// over the tracks and stages.
    pub(crate) static UNION_RECENT_PEAK: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

#[cfg(any(test, feature = "fixtures"))]
thread_local! {
    /// Batched reads on this thread that gave up because a series ended as
    /// silent was pushed a sample or a row afterwards.
    pub(crate) static BATCH_ABANDONED: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

#[cfg(any(test, feature = "fixtures"))]
impl Drop for UnionStage<'_> {
    fn drop(&mut self) {
        UNION_HELD_PEAK.with(|p| p.set(p.get() + self.held.1));
        let recent: usize = self.tracks.iter().flatten().map(|t| t.recent_peak).sum();
        UNION_RECENT_PEAK.with(|p| p.set(p.get() + recent));
        if let Some(c) = &self.compare {
            UNION_ROWS_HELD_PEAK.with(|p| p.set(p.get() + c.held.1));
        }
    }
}

/// A display reduction applied while rates are computed.
pub(crate) struct GridDisplay {
    /// See [`BucketReducer::new`].
    pub width: Option<f64>,
    pub band: [f64; 2],
    /// Scalar ops applied to each point before it is reduced, innermost
    /// first: `(op, scalar, scalar_first)` as `scalar_point` takes them.
    pub ops: Vec<(BinOp, f64, bool)>,
}

/// What a source computes for a [`GridRateRequest`].
pub(crate) enum GridRates {
    /// Each series' or group's points.
    Points(Vec<LabeledPoints>),
    /// Each series reduced for display, for a request with `display`.
    Display(Vec<(Labels, BucketReducer)>),
}

#[derive(Clone, Copy)]
pub(crate) struct Sample {
    pub ts: u64,
    pub value: CounterValue,
    pub window: Option<(u64, u64)>,
}

#[derive(Clone, Copy)]
struct Kept {
    ts: u64,
    cum: f64,
    window: Option<(u64, u64)>,
}

/// One series' grid rate, fed one sample at a time: `CounterGridRate`'s
/// arithmetic, with the grid advanced when a sample at or past the next point
/// arrives rather than by pulling. Expects samples in increasing time order;
/// out-of-order input gives points that differ from `CounterGridRate`'s.
pub(crate) struct SeriesRate {
    windowed: bool,
    /// The reach of a `rate`'s window start; see `range_start`.
    reach_ns: u64,
    probe: Vec<Sample>,
    settled: bool,
    typical: u64,
    pulled: usize,
    prev_value: Option<CounterValue>,
    acc: f64,
    first_ts: Option<u64>,
    last_ts: Option<u64>,
    kept: VecDeque<Kept>,
    cursor_ns: u64,
    done: bool,
    /// The last edge evaluated: a point's right edge is the next point's
    /// left edge when the span is one step, and its value is reused unless a
    /// later sample has the edge's timestamp.
    last_edge: Option<(u64, Edge)>,
    /// Finished before its samples ran out; see [`end_early`](Self::end_early).
    ended_early: bool,
    /// The series' first sample after the range's end, pushed once its scan
    /// has no more rows ([`take_next`](Self::take_next)).
    next: Option<Sample>,
    /// Where the series' producer epoch meets its source's others
    /// ([`within_epoch`](Self::within_epoch)).
    epoch: EpochEdges,
}

/// An edge's interpolated cumulative and, when real reads describe it, its
/// acquisition window.
#[derive(Clone, Copy)]
struct Edge {
    cum: Option<f64>,
    window: Option<(f64, f64)>,
}

impl SeriesRate {
    pub fn new(windowed: bool, start_ns: u64, reach_ns: u64) -> Self {
        Self {
            windowed,
            reach_ns,
            probe: Vec::new(),
            settled: false,
            typical: 1,
            pulled: 0,
            prev_value: None,
            acc: 0.0,
            first_ts: None,
            last_ts: None,
            kept: VecDeque::new(),
            cursor_ns: start_ns,
            done: false,
            last_edge: None,
            ended_early: false,
            next: None,
            epoch: EpochEdges::default(),
        }
    }

    /// With `next`, the series' first sample after the range's end.
    pub fn with_next(mut self, next: Option<Sample>) -> Self {
        self.next = next;
        self
    }

    /// The series is one producer epoch's, meeting its source's others at
    /// `epoch`, as for `CounterGridRate::within_epoch`.
    pub fn within_epoch(mut self, epoch: EpochEdges) -> Self {
        self.epoch = epoch;
        self
    }

    /// Whether the series has a sample after the range's end not yet taken
    /// ([`take_next`](Self::take_next)).
    pub fn has_next(&self) -> bool {
        self.next.is_some()
    }

    /// The series' first sample after the range's end, once: the caller
    /// pushes it when the scan has no more rows of the series.
    pub fn take_next(&mut self) -> Option<Sample> {
        self.next.take()
    }

    /// The time of the last sample pushed, or `None` before the first.
    pub fn last_ts(&self) -> Option<u64> {
        if self.settled {
            self.last_ts
        } else {
            self.probe.last().map(|s| s.ts)
        }
    }

    /// The time of the earliest grid point this series can still emit, or
    /// `None` once it can emit no more. Points are emitted in increasing
    /// time from here.
    pub fn pending_ns(&self) -> Option<u64> {
        (!self.done).then_some(self.cursor_ns)
    }

    /// Emit what [`finish`](Self::finish) would emit if no more samples
    /// came. A later [`push`](Self::push) is ignored, so the caller checks
    /// [`ended_early`](Self::ended_early) before each push and treats a push
    /// to an ended series as invalidating the result.
    pub fn end_early(&mut self, grid: &Grid, series: usize, sink: &mut dyn Sink) {
        self.finish(grid, series, sink);
        self.ended_early = true;
    }

    /// The spacing of this series' samples: the typical spacing once
    /// settled, the mean spacing of the samples so far while probing, or
    /// `None` with fewer than two.
    pub fn spacing_ns(&self) -> Option<u64> {
        if self.settled {
            return Some(self.typical);
        }
        let (first, last) = (self.probe.first()?, self.probe.last()?);
        (self.probe.len() >= 2).then(|| (last.ts - first.ts) / (self.probe.len() as u64 - 1))
    }

    /// Whether [`end_early`](Self::end_early) finished this series.
    pub fn ended_early(&self) -> bool {
        self.ended_early
    }

    pub fn push(&mut self, s: Sample, grid: &Grid, series: usize, sink: &mut dyn Sink) {
        if self.done {
            return;
        }
        if !self.settled {
            self.probe.push(s);
            if self.probe.len() == SPACING_PROBE {
                self.settle(grid, series, sink);
            }
            return;
        }
        self.ingest(s);
        self.advance(false, grid, series, sink);
    }

    /// The stream has ended: evaluate what the samples cover.
    pub fn finish(&mut self, grid: &Grid, series: usize, sink: &mut dyn Sink) {
        if !self.settled {
            self.settle(grid, series, sink);
        }
        self.advance(true, grid, series, sink);
    }

    fn settle(&mut self, grid: &Grid, series: usize, sink: &mut dyn Sink) {
        self.settled = true;
        self.typical = typical_spacing(
            self.probe
                .windows(2)
                .map(|w| w[1].ts - w[0].ts)
                .take(SPACING_PROBE - 1)
                .collect(),
        );
        if self.probe.len() < 2 || grid.step_ns == 0 {
            self.done = true;
            self.probe = Vec::new();
            return;
        }
        // A point before the first sample has no right edge (`edge` holds
        // no value outside the samples), so it emits nothing: start at the
        // first point at or after that sample.
        let first = self.probe[0].ts;
        #[cfg(test)]
        let skip = !tests::WALK_FROM_START.with(std::cell::Cell::get);
        #[cfg(not(test))]
        let skip = true;
        let skipped = if skip {
            points_before(grid, first) as u64
        } else {
            0
        };
        self.cursor_ns = self.cursor_ns.max(
            grid.start_ns
                .saturating_add(skipped.saturating_mul(grid.step_ns)),
        );
        for s in std::mem::take(&mut self.probe) {
            self.ingest(s);
            self.advance(false, grid, series, sink);
        }
    }

    fn ingest(&mut self, s: Sample) {
        if let Some(prev) = self.prev_value {
            self.acc += crate::promql::streaming::counter_increase(prev, s.value);
        }
        self.prev_value = Some(s.value);
        // A second sample at the cached edge's time is what the edge is
        // evaluated against once the first is trimmed.
        if self.last_edge.is_some_and(|(at, _)| at == s.ts) {
            self.last_edge = None;
        }
        self.first_ts.get_or_insert(s.ts);
        self.last_ts = Some(s.ts);
        self.pulled += 1;
        self.kept.push_back(Kept {
            ts: s.ts,
            cum: self.acc,
            window: s.window,
        });
    }

    fn advance(&mut self, exhausted: bool, grid: &Grid, series: usize, sink: &mut dyn Sink) {
        while !self.done {
            let t = self.cursor_ns;
            if t > grid.end_ns {
                self.done = true;
                return;
            }
            // The point needs a sample at or past it, unless there are no
            // more.
            if !exhausted && self.kept.back().is_none_or(|k| k.ts < t) {
                return;
            }
            match self.cursor_ns.checked_add(grid.step_ns) {
                Some(next) => self.cursor_ns = next,
                None => self.done = true,
            }
            let left = match t.checked_sub(grid.span_ns) {
                Some(left) => left,
                None if grid.range => 0,
                None => continue,
            };
            // Past the last sample, as `CounterGridRate` does: held when that
            // sample is within the typical spacing of the range's end and the
            // series' producer epoch is not followed by another, nothing
            // otherwise.
            let (at, from) = match self.last_ts.filter(|last| exhausted && t > *last) {
                None => (t, left),
                Some(last)
                    if held_past(
                        self.epoch.before_restart,
                        self.pulled,
                        last,
                        grid.end_ns,
                        self.typical,
                    ) =>
                {
                    (last, last.saturating_sub(t - left))
                }
                Some(_) => {
                    self.done = true;
                    return;
                }
            };
            let from = if grid.range {
                match crate::promql::streaming::range_start(
                    &self.kept,
                    |k| k.ts,
                    from,
                    at,
                    self.reach_ns,
                ) {
                    Some(from) => from,
                    None => continue,
                }
            } else {
                crate::promql::streaming::epoch_start(
                    self.epoch,
                    self.first_ts,
                    from,
                    self.reach_ns,
                )
            };
            self.trim(from);
            if let Some(mut p) = self.point(at, from).map(|p| match grid.increase {
                true => crate::promql::streaming::increase_point(p, at - from),
                false => p,
            }) {
                p.t = t;
                sink.emit(series, grid.index(t), p);
            }
        }
    }

    fn trim(&mut self, left: u64) {
        while self.kept.len() >= 2 && self.kept[1].ts <= left {
            self.kept.pop_front();
        }
    }

    fn observed(&self, edge: u64) -> bool {
        match (self.first_ts, self.last_ts) {
            (Some(first), Some(last)) => edge >= first && edge <= last,
            _ => false,
        }
    }

    /// `CounterGridRate::interp` and `sampled_window` at `edge`, from one
    /// search of the kept samples.
    fn edge(&self, edge: u64) -> Edge {
        let none = Edge {
            cum: None,
            window: None,
        };
        if !self.observed(edge) {
            return none;
        }
        let hi = self.kept.partition_point(|k| k.ts < edge);
        let Some(k_hi) = self.kept.get(hi) else {
            return none;
        };
        if k_hi.ts == edge {
            return Edge {
                cum: Some(k_hi.cum),
                window: self
                    .windowed
                    .then_some(k_hi.window)
                    .flatten()
                    .map(|(b, e)| (b as f64, e as f64)),
            };
        }
        let Some(k_lo) = hi.checked_sub(1).and_then(|lo| self.kept.get(lo)) else {
            return none;
        };
        let frac = (edge - k_lo.ts) as f64 / (k_hi.ts - k_lo.ts) as f64;
        let cum = Some(k_lo.cum + frac * (k_hi.cum - k_lo.cum));
        // A hole: the reads either side are further apart than twice the
        // typical spacing, and no read describes the edge.
        let hole = self.pulled >= 2 && k_hi.ts - k_lo.ts > self.typical.saturating_mul(2);
        let window = if !self.windowed || hole {
            None
        } else {
            k_lo.window
                .zip(k_hi.window)
                .map(|((b_lo, e_lo), (b_hi, e_hi))| {
                    (
                        b_lo as f64 + frac * (b_hi as f64 - b_lo as f64),
                        e_lo as f64 + frac * (e_hi as f64 - e_lo as f64),
                    )
                })
        };
        Edge { cum, window }
    }

    fn point(&mut self, t: u64, left: u64) -> Option<Point> {
        let left_edge = match self.last_edge {
            Some((at, e)) if at == left => e,
            _ => self.edge(left),
        };
        let right_edge = self.edge(t);
        self.last_edge = Some((t, right_edge));
        let (v_hi, v_lo) = (right_edge.cum?, left_edge.cum?);
        let step_s = (t - left) as f64 / 1e9;
        if step_s <= 0.0 {
            return None;
        }
        let increase = v_hi - v_lo;
        let v = increase / step_s;
        let window_pair = left_edge.window.zip(right_edge.window);
        let interpolated = window_pair.is_none() && self.windowed;
        let bounds = window_pair
            .and_then(|((b_left, e_left), (b_hi, e_hi))| {
                let elapsed_max = (e_hi - b_left) / 1e9;
                let elapsed_min = (b_hi - e_left) / 1e9;
                (elapsed_min > 0.0 && elapsed_max > 0.0)
                    .then(|| (increase / elapsed_max, increase / elapsed_min))
            })
            .map(|(lo, hi)| (lo.min(v), hi.max(v)));
        let edges = bounds.and_then(|_| {
            window_pair.map(|(left_w, right_w)| RateEdges {
                left: left_w,
                right: right_w,
            })
        });
        Some(Point {
            t,
            v,
            bounds,
            edges,
            interpolated,
            timing: false,
        })
    }
}

/// A `rate`'s reach (`range_start`) for a table read every `interval_s`
/// seconds: two intervals.
pub(crate) fn interval_reach(interval_s: f64) -> u64 {
    ((interval_s * 2e9) as u64).max(1)
}

/// The evaluation grid.
pub(crate) struct Grid {
    pub start_ns: u64,
    pub end_ns: u64,
    pub step_ns: u64,
    pub span_ns: u64,
    /// See [`GridRateRequest::range`].
    pub range: bool,
    /// See [`GridRateRequest::increase`].
    pub increase: bool,
}

impl Grid {
    pub fn from_request(r: &GridRateRequest<'_>) -> Self {
        Self {
            start_ns: r.start_ns,
            end_ns: r.end_ns,
            step_ns: r.step_ns,
            span_ns: r.span_ns.max(1),
            range: r.range,
            increase: r.increase,
        }
    }

    fn index(&self, t: u64) -> usize {
        ((t - self.start_ns) / self.step_ns) as usize
    }

    fn len(&self) -> usize {
        if self.end_ns < self.start_ns || self.step_ns == 0 {
            return 0;
        }
        ((self.end_ns - self.start_ns) / self.step_ns) as usize + 1
    }
}

/// The groups of `series` (their labels, in order) under `group_by`: each
/// group's labels, and each series' group.
pub(crate) fn groups(group_by: GroupBy<'_>, series: &[Labels]) -> (Vec<Labels>, Vec<usize>) {
    let mut labels: Vec<Labels> = Vec::new();
    let mut index: std::collections::HashMap<Labels, usize> = std::collections::HashMap::new();
    let group_of = series
        .iter()
        .map(|l| {
            let g = derive_group_labels(l, group_by);
            *index.entry(g.clone()).or_insert_with(|| {
                labels.push(g);
                labels.len() - 1
            })
        })
        .collect();
    (labels, group_of)
}

/// Where computed points go.
pub(crate) trait Sink {
    fn emit(&mut self, series: usize, index: usize, point: Point);
}

/// One vector of points per series.
pub(crate) struct PerSeries {
    pub points: Vec<Vec<Point>>,
}

impl Sink for PerSeries {
    fn emit(&mut self, series: usize, _index: usize, point: Point) {
        self.points[series].push(point);
    }
}

/// One reducer per series, fed each point after the request's scalar ops.
pub(crate) struct DisplaySink<'d> {
    pub reducers: Vec<BucketReducer>,
    pub display: &'d GridDisplay,
}

impl Sink for DisplaySink<'_> {
    fn emit(&mut self, series: usize, _index: usize, point: Point) {
        let mut point = Some(point);
        for (op, scalar, scalar_first) in &self.display.ops {
            point = point.and_then(|p| scalar_point(p, *op, *scalar, *scalar_first));
        }
        if let Some(p) = point {
            self.reducers[series].push(crate::time::secs(p.t), p.v, p.bounds, p.interpolated);
        }
    }
}

/// What a group accumulates at one grid point, reducing as `MergeReduce`
/// does.
pub(crate) trait Accum: Copy + Default + Send {
    /// Add a member's point.
    fn add(&mut self, op: AggOp, p: &Point);
    /// Fold in `other`, the same grid point's accumulator for other members.
    fn merge(&mut self, op: AggOp, other: &Self);
    /// Members added.
    fn count(&self) -> u32;
    /// The group's point at `t`; only for an accumulator with members.
    fn point(&self, op: AggOp, t: u64) -> Point;
}

/// The value, band and flags `MergeReduce` gives for an accumulated point.
fn group_point(
    op: AggOp,
    t: u64,
    (sum, min, max, count): (f64, f64, f64, u32),
    (lo, hi, any_bounded, any_interpolated): (f64, f64, bool, bool),
    edges: Option<RateEdges>,
) -> Point {
    let v = match op {
        AggOp::Sum => sum,
        AggOp::Avg => sum / count as f64,
        AggOp::Min => min,
        AggOp::Max => max,
        AggOp::Count => count as f64,
    };
    let bounds = if any_bounded && !any_interpolated {
        match op {
            AggOp::Sum => Some((lo, hi)),
            AggOp::Avg => Some((lo / count as f64, hi / count as f64)),
            AggOp::Min | AggOp::Max | AggOp::Count => None,
        }
    } else {
        None
    };
    Point {
        t,
        v,
        bounds,
        edges,
        interpolated: any_interpolated,
        timing: false,
    }
}

/// Everything `MergeReduce` keeps, including the members' window edges, which
/// a binary op against another table needs.
#[derive(Clone, Copy)]
pub(crate) struct Slot {
    sum: f64,
    count: u32,
    min: f64,
    max: f64,
    lo: f64,
    hi: f64,
    any_bounded: bool,
    any_interpolated: bool,
    edges: Option<RateEdges>,
    unanimous: bool,
}

impl Default for Slot {
    fn default() -> Self {
        Self {
            sum: 0.0,
            count: 0,
            min: f64::INFINITY,
            max: f64::NEG_INFINITY,
            lo: 0.0,
            hi: 0.0,
            any_bounded: false,
            any_interpolated: false,
            edges: None,
            unanimous: true,
        }
    }
}

impl Accum for Slot {
    fn add(&mut self, _op: AggOp, p: &Point) {
        let v = p.v;
        if self.count == 0 {
            self.edges = p.edges;
        } else if self.edges != p.edges {
            self.unanimous = false;
        }
        self.sum += v;
        self.count += 1;
        self.min = self.min.min(v);
        self.max = self.max.max(v);
        let (lo, hi) = p.bounds.unwrap_or((v, v));
        self.lo += lo;
        self.hi += hi;
        self.any_bounded |= p.bounds.is_some();
        self.any_interpolated |= p.interpolated;
    }

    fn merge(&mut self, _op: AggOp, b: &Self) {
        if b.count == 0 {
            return;
        }
        if self.count == 0 {
            *self = *b;
            return;
        }
        self.unanimous = self.unanimous && b.unanimous && self.edges == b.edges;
        self.sum += b.sum;
        self.count += b.count;
        self.min = self.min.min(b.min);
        self.max = self.max.max(b.max);
        self.lo += b.lo;
        self.hi += b.hi;
        self.any_bounded |= b.any_bounded;
        self.any_interpolated |= b.any_interpolated;
    }

    fn count(&self) -> u32 {
        self.count
    }

    fn point(&self, op: AggOp, t: u64) -> Point {
        group_point(
            op,
            t,
            (self.sum, self.min, self.max, self.count),
            (self.lo, self.hi, self.any_bounded, self.any_interpolated),
            if self.unanimous { self.edges } else { None },
        )
    }
}

/// What a display needs of a group's point: the op's value, the band and
/// the flags, without the window edges: 32 bytes, against 88 for a
/// [`Slot`].
#[derive(Clone, Copy, Default)]
pub(crate) struct Compact {
    /// The sum for `Sum` and `Avg`, the minimum for `Min`, the maximum for
    /// `Max`; unused for `Count`.
    v: f64,
    lo: f64,
    hi: f64,
    count: u32,
    any_bounded: bool,
    any_interpolated: bool,
}

impl Compact {
    /// `a` and `b` combined as `op` combines values.
    fn combine(op: AggOp, a: f64, b: f64) -> f64 {
        match op {
            AggOp::Sum | AggOp::Avg | AggOp::Count => a + b,
            AggOp::Min => a.min(b),
            AggOp::Max => a.max(b),
        }
    }

    /// `v` before any member, as [`Slot`] starts each of its fields.
    fn empty(op: AggOp) -> f64 {
        match op {
            AggOp::Min => f64::INFINITY,
            AggOp::Max => f64::NEG_INFINITY,
            AggOp::Sum | AggOp::Avg | AggOp::Count => 0.0,
        }
    }
}

impl Accum for Compact {
    fn add(&mut self, op: AggOp, p: &Point) {
        if self.count == 0 {
            self.v = Self::empty(op);
        }
        let v = p.v;
        self.v = Self::combine(op, self.v, v);
        self.count += 1;
        let (lo, hi) = p.bounds.unwrap_or((v, v));
        self.lo += lo;
        self.hi += hi;
        self.any_bounded |= p.bounds.is_some();
        self.any_interpolated |= p.interpolated;
    }

    fn merge(&mut self, op: AggOp, b: &Self) {
        if b.count == 0 {
            return;
        }
        if self.count == 0 {
            *self = *b;
            return;
        }
        self.v = Self::combine(op, self.v, b.v);
        self.count += b.count;
        self.lo += b.lo;
        self.hi += b.hi;
        self.any_bounded |= b.any_bounded;
        self.any_interpolated |= b.any_interpolated;
    }

    fn count(&self) -> u32 {
        self.count
    }

    fn point(&self, op: AggOp, t: u64) -> Point {
        group_point(
            op,
            t,
            (self.v, self.v, self.v, self.count),
            (self.lo, self.hi, self.any_bounded, self.any_interpolated),
            None,
        )
    }
}

/// Grid points per block of accumulators.
pub(crate) const BLOCK: usize = 1024;

/// Accumulators per group and grid point. A group's accumulators are
/// allocated in blocks of [`BLOCK`] grid points, a block when a point first
/// reaches it, so a group with points in a short stretch holds that
/// stretch. Nothing is allocated for the blocks no point reaches, so a grid
/// of many more points than are emitted (a fine step over a long range)
/// costs what its points do.
pub(crate) struct Grouped<A> {
    op: AggOp,
    group_of: Vec<usize>,
    labels: Vec<Labels>,
    blocks: Vec<Blocks<A>>,
    grid_len: usize,
}

/// One group's blocks, by block index.
struct Blocks<A> {
    /// The index of `hot`, the block last written; `usize::MAX`, which no
    /// block has (an index is at most `usize::MAX / BLOCK`), for none.
    hot_at: usize,
    /// The block last written, kept out of `rest` so that the points of one
    /// block, which a group's members emit in turn, find it without a
    /// lookup.
    hot: Box<[A]>,
    rest: BTreeMap<usize, Box<[A]>>,
}

impl<A> Default for Blocks<A> {
    fn default() -> Self {
        Self {
            hot_at: usize::MAX,
            hot: Box::default(),
            rest: BTreeMap::new(),
        }
    }
}

impl<A: Accum> Blocks<A> {
    /// Every block, in `rest`.
    fn settle(&mut self) {
        if self.hot_at != usize::MAX {
            self.rest.insert(
                std::mem::replace(&mut self.hot_at, usize::MAX),
                std::mem::take(&mut self.hot),
            );
        }
    }

    /// Block `b` of a grid of `grid_len` points, made the hot block:
    /// allocated if no point reached it yet. For a block other than the hot
    /// one.
    fn refill(&mut self, b: usize, grid_len: usize) -> &mut [A] {
        self.settle();
        let block = self.rest.remove(&b).unwrap_or_else(|| {
            let len = BLOCK.min(grid_len - b * BLOCK);
            vec![A::default(); len].into_boxed_slice()
        });
        self.hot_at = b;
        self.hot = block;
        &mut self.hot
    }

    /// The blocks in order of index.
    fn into_sorted(mut self) -> BTreeMap<usize, Box<[A]>> {
        self.settle();
        self.rest
    }
}

impl<A: Accum> Grouped<A> {
    /// Accumulators for groups `labels`, where series `s` (an index into
    /// what this sink is fed) belongs to group `group_of[s]`.
    pub fn new(op: AggOp, labels: Vec<Labels>, group_of: Vec<usize>, grid: &Grid) -> Self {
        Self {
            op,
            group_of,
            blocks: (0..labels.len()).map(|_| Blocks::default()).collect(),
            labels,
            grid_len: grid.len(),
        }
    }

    /// Fold `other`, holding the same groups for other series, into this.
    pub fn merge(&mut self, other: Grouped<A>) {
        let op = self.op;
        for (mine, theirs) in self.blocks.iter_mut().zip(other.blocks) {
            mine.settle();
            for (b, theirs) in theirs.into_sorted() {
                match mine.rest.entry(b) {
                    Entry::Vacant(e) => {
                        e.insert(theirs);
                    }
                    Entry::Occupied(mut e) => {
                        for (a, b) in e.get_mut().iter_mut().zip(theirs.iter()) {
                            a.merge(op, b);
                        }
                    }
                }
            }
        }
    }

    /// Blocks of [`BLOCK`] grid points per group.
    pub fn blocks_per_group(&self) -> usize {
        self.grid_len.div_ceil(BLOCK)
    }

    /// The first of group `g`'s blocks at or after block `b` that a point
    /// reached and that was not taken.
    pub fn next_block(&mut self, g: usize, b: usize) -> Option<usize> {
        let blocks = &mut self.blocks[g];
        blocks.settle();
        blocks.rest.range(b..).next().map(|(b, _)| *b)
    }

    /// Group `g`'s block `b`, taken out of this sink.
    pub fn take_block(&mut self, g: usize, b: usize) -> Option<Box<[A]>> {
        let blocks = &mut self.blocks[g];
        blocks.settle();
        blocks.rest.remove(&b)
    }

    /// Each group's points in order, handed to `f` with the group's index;
    /// each block is freed once read.
    fn drain(self, grid: &Grid, mut f: impl FnMut(usize, Point)) -> Vec<Labels> {
        let op = self.op;
        for (g, blocks) in self.blocks.into_iter().enumerate() {
            for (b, block) in blocks.into_sorted() {
                for (i, a) in block.iter().enumerate() {
                    if a.count() > 0 {
                        let k = b * BLOCK + i;
                        f(g, a.point(op, grid.start_ns + k as u64 * grid.step_ns));
                    }
                }
            }
        }
        self.labels
    }

    /// Each group's points, as `MergeReduce` emits them.
    pub fn finish(self, grid: &Grid) -> Vec<(Labels, Vec<Point>)> {
        let mut points: Vec<Vec<Point>> = vec![Vec::new(); self.labels.len()];
        let labels = self.drain(grid, |g, p| points[g].push(p));
        labels.into_iter().zip(points).collect()
    }
}

#[cfg(any(test, feature = "fixtures"))]
thread_local! {
    /// Blocks a grouped display read had fed when its last chunk was read,
    /// on this thread.
    pub(crate) static FED_BEFORE_END: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Each group's display reducer, fed group points block by block in time
/// order as the blocks become final, from the partitions' sinks.
pub(crate) struct GroupFlush<'d> {
    op: AggOp,
    display: &'d GridDisplay,
    reducers: Vec<BucketReducer>,
    /// Per group, the first block not yet fed.
    next: Vec<usize>,
}

impl<'d> GroupFlush<'d> {
    pub fn new(op: AggOp, groups: usize, display: &'d GridDisplay) -> Self {
        Self {
            op,
            display,
            reducers: (0..groups)
                .map(|_| BucketReducer::new(display.width, display.band))
                .collect(),
            next: vec![0; groups],
        }
    }

    /// Feed group `g`'s blocks before block `upto`, each merged across
    /// `parts` in order as [`Grouped::merge`] merges them, and free them.
    pub fn feed(
        &mut self,
        g: usize,
        upto: usize,
        parts: &mut [&mut Grouped<Compact>],
        grid: &Grid,
    ) {
        while self.next[g] < upto {
            // The next block a point reached in any part: the blocks between
            // hold no point, and a fine grid has many more of them than
            // points.
            let Some(b) = parts
                .iter_mut()
                .filter_map(|part| part.next_block(g, self.next[g]))
                .min()
                .filter(|b| *b < upto)
            else {
                self.next[g] = upto;
                break;
            };
            self.next[g] = b + 1;
            let mut merged: Option<Box<[Compact]>> = None;
            for part in parts.iter_mut() {
                let Some(theirs) = part.take_block(g, b) else {
                    continue;
                };
                match &mut merged {
                    None => merged = Some(theirs),
                    Some(mine) => {
                        for (a, t) in mine.iter_mut().zip(theirs.iter()) {
                            a.merge(self.op, t);
                        }
                    }
                }
            }
            let Some(block) = merged else {
                continue;
            };
            for (i, a) in block.iter().enumerate() {
                if a.count() == 0 {
                    continue;
                }
                let k = b * BLOCK + i;
                let mut point = Some(a.point(self.op, grid.start_ns + k as u64 * grid.step_ns));
                for (op, scalar, scalar_first) in &self.display.ops {
                    point = point.and_then(|p| scalar_point(p, *op, *scalar, *scalar_first));
                }
                if let Some(p) = point {
                    self.reducers[g].push(crate::time::secs(p.t), p.v, p.bounds, p.interpolated);
                }
            }
        }
    }

    /// Blocks fed, over all groups.
    #[cfg(any(test, feature = "fixtures"))]
    pub fn fed(&self) -> usize {
        self.next.iter().sum()
    }

    /// The reducers, in group order.
    pub fn into_reducers(self) -> Vec<BucketReducer> {
        self.reducers
    }
}

/// The earliest grid point `rate` can still emit when every sample still to
/// come is at or after `w`: its pending point, or, with no sample yet, a span
/// and a step before `w`. `None` once it can emit no more.
pub(crate) fn earliest_point(rate: &SeriesRate, w: u64, grid: &Grid) -> Option<u64> {
    match rate.last_ts() {
        None => Some(w.saturating_sub(grid.span_ns.saturating_add(grid.step_ns))),
        Some(_) => rate.pending_ns(),
    }
}

/// The number of grid points before `t`.
pub(crate) fn points_before(grid: &Grid, t: u64) -> usize {
    if t <= grid.start_ns || grid.step_ns == 0 {
        return 0;
    }
    (((t - grid.start_ns).div_ceil(grid.step_ns)) as usize).min(grid.len())
}

impl<A: Accum> Sink for Grouped<A> {
    fn emit(&mut self, series: usize, index: usize, p: Point) {
        let op = self.op;
        let (b, i) = (index / BLOCK, index % BLOCK);
        let blocks = &mut self.blocks[self.group_of[series]];
        if blocks.hot_at == b {
            blocks.hot[i].add(op, &p);
        } else {
            blocks.refill(b, self.grid_len)[i].add(op, &p);
        }
    }
}

/// `rate`/`irate` of a scanned counter on `request`'s grid. `None` when a
/// segment cannot be read or an ended series is pushed a sample; the
/// dispatcher then evaluates the query per series.
///
/// `next` holds, per scanned series, its first sample after `end_ns`
/// (`dispatch::next_samples`), which the scan does not read: it is pushed
/// after the series' last scanned row, so a point between that row and the
/// range's end interpolates to it as it would in a longer range.
pub(crate) fn grid_rates(
    mut scan: crate::scan::CounterScan<'_>,
    request: &GridRateRequest<'_>,
    mut next: Vec<Option<Sample>>,
) -> Option<GridRates> {
    use crate::scan::RowSeries;
    let (start, end) = (request.data_start, request.end_ns);
    next.resize(scan.series.len(), None);
    let rates: Vec<SeriesRate> = scan
        .series
        .iter()
        .zip(next)
        .enumerate()
        .map(|(i, (s, next))| {
            let reach = s.interval.map_or(request.reach_ns, interval_reach);
            let epoch = request
                .union
                .map_or_else(EpochEdges::default, |u| u.series[i].epoch);
            SeriesRate::new(s.windowed, request.start_ns, reach)
                .with_next(next)
                .within_epoch(epoch)
        })
        .collect();
    let scanned: Vec<Labels> = std::mem::take(&mut scan.series)
        .into_iter()
        .map(|s| s.labels)
        .collect();
    // The result series: the scanned series, or the units of a union.
    let union = request.union;
    let (labels, unit_of): (Vec<Labels>, Vec<usize>) = match union {
        Some(u) => (
            u.units.iter().map(|x| x.labels.clone()).collect(),
            u.unit.clone(),
        ),
        None => {
            let n = scanned.len();
            (scanned, (0..n).collect())
        }
    };

    let grid = Grid::from_request(request);
    let n = labels.len();

    // Series are split across partitions, each run by one thread with its
    // own sink. Without aggregation, by series. With it, by group, largest
    // first to the partition with the fewest series, so a group's
    // accumulators exist in one partition; except that a group with more
    // than twice a partition's share of the series is spread across all
    // partitions by series, each holding its accumulators, merged at the
    // end. Fewer than half the partition count of groups can be that large.
    let threads = batch_threads();
    let parts = threads.min(n).max(1);
    let groups = request.group.map(|(op, by)| (op, groups(by, &labels)));
    let partition: Vec<usize> = match &groups {
        Some((_, (glabels, group_of))) => {
            let mut size = vec![0usize; glabels.len()];
            for g in group_of {
                size[*g] += 1;
            }
            let spread = |g: usize| size[g] > 2 * n / parts;
            let mut load = vec![0usize; parts];
            for g in (0..glabels.len()).filter(|g| spread(*g)) {
                for l in load.iter_mut() {
                    *l += size[g] / parts;
                }
            }
            let mut by_size: Vec<usize> = (0..glabels.len()).filter(|g| !spread(*g)).collect();
            by_size.sort_unstable_by_key(|g| std::cmp::Reverse(size[*g]));
            let mut part_of = vec![0usize; glabels.len()];
            for g in by_size {
                let p = (0..parts).min_by_key(|p| load[*p]).unwrap_or(0);
                part_of[g] = p;
                load[p] += size[g];
            }
            group_of
                .iter()
                .enumerate()
                .map(|(s, g)| if spread(*g) { s % parts } else { part_of[*g] })
                .collect()
        }
        None => (0..n).map(|s| s % parts).collect(),
    };
    let mut local = vec![0u32; n];
    let mut members: Vec<Vec<usize>> = vec![Vec::new(); parts];
    for (s, p) in partition.iter().enumerate() {
        local[s] = members[*p].len() as u32;
        members[*p].push(s);
    }
    // Each scanned series' partition (its unit's) and place among the
    // partition's rates.
    let mut part_rates: Vec<Vec<SeriesRate>> = (0..parts).map(|_| Vec::new()).collect();
    let mut spart: Vec<usize> = Vec::with_capacity(unit_of.len());
    let mut slocal: Vec<u32> = Vec::with_capacity(unit_of.len());
    let mut rate_unit: Vec<Vec<usize>> = (0..parts).map(|_| Vec::new()).collect();
    // Per partition, each rate's scanned series.
    let mut rate_series: Vec<Vec<u32>> = (0..parts).map(|_| Vec::new()).collect();
    // Which scanned series have no sample after the range's end: a union's
    // member of one is held past its last row for the series' own spacing
    // (`RowTrack::held`).
    let ended: Vec<bool> = rates.iter().map(|r| !r.has_next()).collect();
    for (s, rate) in rates.into_iter().enumerate() {
        let p = partition[unit_of[s]];
        spart.push(p);
        slocal.push(part_rates[p].len() as u32);
        rate_unit[p].push(unit_of[s]);
        rate_series[p].push(s as u32);
        part_rates[p].push(rate);
    }
    let data_start = |s: usize| union.map_or(start, |u| u.series[s].data_start);
    let holds_row = |s: usize, ts: u64| {
        union.is_none_or(|u| {
            let (lo, hi) = u.series[s].rows;
            lo <= ts && ts <= hi
        })
    };

    let mut sinks: Vec<PartSink> = members
        .iter()
        .map(|m| match &groups {
            Some((op, (glabels, group_of))) => {
                let group_of: Vec<usize> = m.iter().map(|s| group_of[*s]).collect();
                match request.display {
                    Some(_) => {
                        PartSink::GroupsDisplay(Grouped::new(*op, glabels.clone(), group_of, &grid))
                    }
                    None => PartSink::Groups(Grouped::new(*op, glabels.clone(), group_of, &grid)),
                }
            }
            None => match request.display {
                Some(display) => PartSink::Display(DisplaySink {
                    reducers: (0..m.len())
                        .map(|_| BucketReducer::new(display.width, display.band))
                        .collect(),
                    display,
                }),
                None => PartSink::Series(PerSeries {
                    points: vec![Vec::new(); m.len()],
                }),
            },
        })
        .collect();

    // A union's members pass their points through a stage per partition.
    if let Some(plan) = union {
        let mut stages: Vec<Vec<(usize, usize)>> = (0..parts).map(|_| Vec::new()).collect();
        for s in 0..unit_of.len() {
            stages[spart[s]].push((s, unit_of[s]));
        }
        sinks = sinks
            .into_iter()
            .enumerate()
            .map(|(p, inner)| {
                let mut units: Vec<StageUnit> = members[p]
                    .iter()
                    .map(|&u| StageUnit {
                        combine: plan.units[u].combine,
                        members: Vec::new(),
                        pending: Vec::new(),
                    })
                    .collect();
                let mut member_unit = Vec::new();
                let mut tracks = Vec::new();
                let mut firsts = Vec::new();
                let mut compared = Vec::new();
                let mut ranked: Vec<(usize, usize, usize)> = Vec::new();
                for &(s, u) in &stages[p] {
                    let ul = local[u] as usize;
                    let m = &plan.series[s];
                    member_unit.push(ul as u32);
                    firsts.push(m.rows.0);
                    tracks.push(plan.units[u].combine.then(|| {
                        crate::promql::streaming::per_source::RowTrack::new(
                            m.interval_ns,
                            m.before.clone(),
                            m.after.clone(),
                            (grid.start_ns, grid.step_ns),
                        )
                        .held(ended[s])
                    }));
                    ranked.push((ul, m.rank, slocal[s] as usize));
                    compared.push(CompareMember {
                        source: m.source.clone(),
                        held: VecDeque::new(),
                        last: None,
                        ended: false,
                    });
                }
                ranked.sort_unstable();
                let mut member_slot = vec![0u32; member_unit.len()];
                for (ul, _, ml) in ranked {
                    member_slot[ml] = units[ul].members.len() as u32;
                    units[ul].members.push(ml);
                    units[ul].pending.push(VecDeque::new());
                }
                PartSink::Union(Box::new(UnionStage {
                    inner: Box::new(inner),
                    member_unit,
                    member_slot,
                    tracks,
                    firsts,
                    units,
                    window: plan.window,
                    compare: plan
                        .conflicts
                        .as_ref()
                        .map(|(conflicts, metric)| StageCompare {
                            conflicts: Arc::clone(conflicts),
                            metric: metric.clone(),
                            labels: members[p]
                                .iter()
                                .map(|&u| plan.units[u].labels.clone())
                                .collect(),
                            members: compared,
                            #[cfg(any(test, feature = "fixtures"))]
                            held: (0, 0),
                        }),
                    #[cfg(any(test, feature = "fixtures"))]
                    held: (0, 0),
                }))
            })
            .collect();
    }

    // A grouped display query feeds each group's points to its reducer once
    // no member can emit before them. After each chunk, a series whose last
    // sample is more than ten times the larger of its spacing and the step
    // before the earliest span start of the unread chunks (silent) is ended
    // early, when the scan says no unread segment holds a row of it; a
    // series without a spacing yet uses the median of the others'. A silent
    // series that can still return is left open: its points across the
    // silence interpolate to its next sample, as the per-series path's do,
    // so it holds back its own group's flush (and its unit's, in a union)
    // until that sample arrives. A scan that does not say ends the series
    // anyway; if it is then pushed a sample, the read returns `None` and the
    // caller evaluates the query per series.
    let mut flush = match (&groups, request.display) {
        (Some((op, (glabels, _))), Some(display)) => {
            Some(GroupFlush::new(*op, glabels.len(), display))
        }
        _ => None,
    };
    let resumed = std::sync::atomic::AtomicBool::new(false);
    // Push the partition's rate `l` its first sample after the range's end,
    // if it has one not pushed yet: after the scan's last row of it. A
    // union's stage compares it with the other sources' rows (S4), but does
    // not take it as a row of the member's coverage: S3 bounds the rows
    // read past a read for that (`UnionMember::after`).
    let push_next = |rates: &mut Vec<SeriesRate>, sink: &mut PartSink, l: usize| {
        let Some(sample) = rates[l].take_next() else {
            return;
        };
        if rates[l].ended_early() {
            resumed.store(true, std::sync::atomic::Ordering::Relaxed);
            return;
        }
        if let Some(stage) = sink.stage() {
            stage.sample(l, sample.ts, sample.window, sample.value);
        }
        rates[l].push(sample, &grid, l, sink.sink());
        if let Some(stage) = sink.stage() {
            stage.settle_member(l, rates, &grid);
        }
    };
    while let Some(chunk) = scan.next_chunk(threads).ok()? {
        let run = |rates: &mut Vec<SeriesRate>, sink: &mut PartSink, part: usize| {
            // A joined scan's series whose scan has ended get no more rows:
            // finish them now, emitting what the scan's end would, so a
            // union's stage need not hold its units' points until then.
            for range in &chunk.ended {
                for s in range.clone() {
                    let s = s as usize;
                    if spart[s] != part {
                        continue;
                    }
                    let l = slocal[s] as usize;
                    push_next(rates, sink, l);
                    rates[l].finish(&grid, l, sink.sink());
                    if let Some(stage) = sink.stage() {
                        stage.end_member(l);
                    }
                }
            }
            let get = |a: Option<&arrow::array::UInt64Array>, r: usize| {
                a.and_then(|a| (!arrow::array::Array::is_null(a, r)).then(|| a.value(r)))
            };
            for rows in &chunk.segments {
                let columns = &rows.columns;
                for (batch, series) in columns.batches.iter().zip(&rows.series) {
                    let Some(ts) = columns.u64s(batch, columns.ts) else {
                        continue;
                    };
                    let duration = columns.duration.and_then(|c| columns.u64s(batch, c));
                    for (col, series) in rows.cols.iter().zip(series) {
                        let Some(values) = CounterColumn::of(columns, batch, col.values) else {
                            continue;
                        };
                        let begin = col.begin.and_then(|c| columns.i64s(batch, c));
                        let width = col.width.and_then(|c| columns.u64s(batch, c));
                        let windowed = (begin.is_some() && width.is_some()) || duration.is_some();
                        let mut push = |r: usize, series: usize| {
                            let (Some(base), Some(value)) = (get(Some(ts), r), values.get(r))
                            else {
                                return;
                            };
                            if !holds_row(series, base) {
                                return;
                            }
                            if let Some(stage) = sink.stage() {
                                let l = slocal[series] as usize;
                                // A row of a series taken as ended (out of
                                // the range or not) ends the read, as a
                                // sample does: its coverage was decided
                                // without it.
                                if rates[l].ended_early() {
                                    resumed.store(true, std::sync::atomic::Ordering::Relaxed);
                                    return;
                                }
                                stage.row(l, base);
                            }
                            if base < data_start(series) || base > end {
                                return;
                            }
                            let window = windowed.then(|| {
                                let bo = begin.and_then(|b| {
                                    (!arrow::array::Array::is_null(b, r)).then(|| b.value(r))
                                });
                                metriken_storage::parquet::resolve_window(
                                    base,
                                    bo,
                                    get(width, r),
                                    get(duration, r),
                                )
                            });
                            let s = slocal[series] as usize;
                            if rates[s].ended_early() {
                                resumed.store(true, std::sync::atomic::Ordering::Relaxed);
                                return;
                            }
                            if let Some(stage) = sink.stage() {
                                stage.sample(s, base, window, value);
                            }
                            rates[s].push(
                                Sample {
                                    ts: base,
                                    value,
                                    window,
                                },
                                &grid,
                                s,
                                sink.sink(),
                            );
                            // Pass on what this sample made answerable in
                            // its unit; the settles after each segment and
                            // chunk catch what rows without a sample make
                            // answerable.
                            if let Some(stage) = sink.stage() {
                                stage.settle_member(s, rates, &grid);
                            }
                        };
                        match series {
                            RowSeries::One(s) => {
                                if spart[*s as usize] == part {
                                    for r in 0..batch.num_rows() {
                                        push(r, *s as usize);
                                    }
                                }
                            }
                            RowSeries::PerRow(v) => {
                                for (r, s) in v.iter().enumerate() {
                                    if *s != u32::MAX && spart[*s as usize] == part {
                                        push(r, *s as usize);
                                    }
                                }
                            }
                        }
                    }
                }
                // Pass on what this segment made answerable rather than
                // waiting for the chunk's other segments.
                if let Some(stage) = sink.stage() {
                    stage.settle(rates, &grid);
                }
            }
            if let Some(stage) = sink.stage() {
                stage.settle(rates, &grid);
                if let Some(t) = chunk.rest_start {
                    stage.read_to(t);
                }
            }
        };
        run_partitions(&mut part_rates, &mut sinks, &run);
        let rest_start = chunk.rest_start;
        drop(chunk);
        if let (Some(flush), Some((_, (_, group_of)))) = (flush.as_mut(), &groups) {
            if resumed.load(std::sync::atomic::Ordering::Relaxed) {
                #[cfg(any(test, feature = "fixtures"))]
                BATCH_ABANDONED.with(|n| n.set(n.get() + 1));
                return None;
            }
            let Some(w) = rest_start else {
                continue;
            };
            // The median spacing of the series that have one.
            let mut spacings: Vec<u64> = part_rates
                .iter()
                .flatten()
                .filter_map(SeriesRate::spacing_ns)
                .collect();
            let median = (!spacings.is_empty()).then(|| {
                let mid = spacings.len() / 2;
                *spacings.select_nth_unstable(mid).1
            });
            // The earliest grid point each group can still be given.
            let mut pending = vec![u64::MAX; group_of.iter().max().map_or(0, |g| g + 1)];
            for (p, (rates, sink)) in part_rates.iter_mut().zip(sinks.iter_mut()).enumerate() {
                for s in 0..rates.len() {
                    let g = group_of[rate_unit[p][s]];
                    if let Some(last) = rates[s].last_ts() {
                        let lag = rates[s]
                            .spacing_ns()
                            .or(median)
                            .map(|sp| sp.max(grid.step_ns).saturating_mul(10));
                        if rates[s].pending_ns().is_some()
                            && lag.is_some_and(|lag| last.saturating_add(lag) < w)
                            && scan.later_rows(rate_series[p][s]) != LaterRows::Possible
                        {
                            // Its first sample after the end follows its
                            // last row, as the scan's end would push it.
                            push_next(rates, sink, s);
                            rates[s].end_early(&grid, s, sink.sink());
                            // Its rows are taken as ended too; a row after
                            // this (only from a scan that cannot say whether
                            // one follows) ends the read (`resumed`), as a
                            // sample does.
                            if let Some(stage) = sink.stage() {
                                stage.end_member(s);
                            }
                        }
                    }
                    if let Some(t) = earliest_point(&rates[s], w, &grid) {
                        pending[g] = pending[g].min(t);
                    }
                }
                if let Some(stage) = sink.stage() {
                    for (ul, &u) in members[p].iter().enumerate() {
                        if let Some(t) = stage.held_ns(ul, &grid) {
                            let g = group_of[u];
                            pending[g] = pending[g].min(t);
                        }
                    }
                }
            }
            let mut parts: Vec<&mut Grouped<Compact>> = sinks
                .iter_mut()
                .map(|s| match s {
                    PartSink::GroupsDisplay(g) => g,
                    PartSink::Union(u) => match &mut *u.inner {
                        PartSink::GroupsDisplay(g) => g,
                        _ => unreachable!("grouped display sinks"),
                    },
                    _ => unreachable!("grouped display sinks"),
                })
                .collect();
            for (g, t) in pending.iter().enumerate() {
                let upto = points_before(&grid, *t) / BLOCK;
                flush.feed(g, upto, &mut parts, &grid);
            }
        }
    }
    let finish = |rates: &mut Vec<SeriesRate>, sink: &mut PartSink, _p: usize| {
        for l in 0..rates.len() {
            push_next(rates, sink, l);
        }
        if resumed.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        for (s, rate) in rates.iter_mut().enumerate() {
            rate.finish(&grid, s, sink.sink());
        }
        if let Some(stage) = sink.stage() {
            stage.finish(rates, &grid);
        }
    };
    if resumed.load(std::sync::atomic::Ordering::Relaxed) {
        #[cfg(any(test, feature = "fixtures"))]
        BATCH_ABANDONED.with(|n| n.set(n.get() + 1));
        return None;
    }
    run_partitions(&mut part_rates, &mut sinks, &finish);
    if resumed.load(std::sync::atomic::Ordering::Relaxed) {
        #[cfg(any(test, feature = "fixtures"))]
        BATCH_ABANDONED.with(|n| n.set(n.get() + 1));
        return None;
    }

    // Each series' result, in the order of `labels`, from the partitions'
    // per-series results.
    fn in_order<T: Default>(
        labels: Vec<Labels>,
        mut parts: Vec<Vec<T>>,
        partition: &[usize],
        local: &[u32],
    ) -> Vec<(Labels, T)> {
        labels
            .into_iter()
            .enumerate()
            .map(|(s, l)| {
                (
                    l,
                    std::mem::take(&mut parts[partition[s]][local[s] as usize]),
                )
            })
            .collect()
    }
    let sinks: Vec<PartSink> = sinks.into_iter().map(PartSink::into_inner).collect();
    Some(match groups {
        Some((_, (glabels, _))) if request.display.is_some() => {
            let mut flush = flush?;
            #[cfg(any(test, feature = "fixtures"))]
            FED_BEFORE_END.with(|n| n.set(flush.fed()));
            let mut parts: Vec<Grouped<Compact>> = sinks
                .into_iter()
                .map(|s| match s {
                    PartSink::GroupsDisplay(g) => g,
                    _ => unreachable!("grouped display sinks"),
                })
                .collect();
            let blocks = parts.first().map_or(0, |p| p.blocks_per_group());
            let mut parts: Vec<&mut Grouped<Compact>> = parts.iter_mut().collect();
            for g in 0..glabels.len() {
                flush.feed(g, blocks, &mut parts, &grid);
            }
            GridRates::Display(glabels.into_iter().zip(flush.into_reducers()).collect())
        }
        Some(_) => {
            let mut sinks = sinks.into_iter().map(|s| match s {
                PartSink::Groups(g) => g,
                _ => unreachable!("grouped sinks"),
            });
            let mut all = sinks.next()?;
            for g in sinks {
                all.merge(g);
            }
            GridRates::Points(all.finish(&grid))
        }
        None if request.display.is_some() => {
            let reducers: Vec<Vec<Option<BucketReducer>>> = sinks
                .into_iter()
                .map(|s| match s {
                    PartSink::Display(d) => d.reducers.into_iter().map(Some).collect(),
                    _ => unreachable!("display sinks"),
                })
                .collect();
            GridRates::Display(
                in_order(labels, reducers, &partition, &local)
                    .into_iter()
                    .map(|(l, r)| (l, r.expect("each series' reducer, once")))
                    .collect(),
            )
        }
        None => {
            let points: Vec<Vec<Vec<Point>>> = sinks
                .into_iter()
                .map(|s| match s {
                    PartSink::Series(p) => p.points,
                    _ => unreachable!("per-series sinks"),
                })
                .collect();
            GridRates::Points(
                in_order(labels, points, &partition, &local)
                    .into_iter()
                    .map(|(l, mut p)| {
                        p.shrink_to_fit();
                        (l, p)
                    })
                    .collect(),
            )
        }
    })
}

/// Threads the batched path uses: segments a chunk decodes at once, and
/// the most partitions. At most 8.
fn batch_threads() -> usize {
    #[cfg(target_arch = "wasm32")]
    {
        1
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        std::thread::available_parallelism().map_or(4, |n| n.get().min(8))
    }
}

/// Run `f` over each partition's series and sink, one thread per partition
/// where threads exist.
fn run_partitions<R, S, F>(rates: &mut [R], sinks: &mut [S], f: &F)
where
    R: Send,
    S: Send,
    F: Fn(&mut R, &mut S, usize) + Sync,
{
    #[cfg(target_arch = "wasm32")]
    {
        for (p, (r, s)) in rates.iter_mut().zip(sinks.iter_mut()).enumerate() {
            f(r, s, p);
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        if rates.len() < 2 {
            for (p, (r, s)) in rates.iter_mut().zip(sinks.iter_mut()).enumerate() {
                f(r, s, p);
            }
            return;
        }
        std::thread::scope(|scope| {
            for (p, (r, s)) in rates.iter_mut().zip(sinks.iter_mut()).enumerate() {
                scope.spawn(move || f(r, s, p));
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::promql::streaming::{aggregate, CounterGridRate, LabeledSeries};

    /// xorshift: deterministic inputs without a dependency.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n.max(1)
        }
    }

    const S: u64 = 1_000_000_000;

    fn batch(samples: &[Sample], windowed: bool, grid: &Grid, reach_ns: u64) -> Vec<Point> {
        let mut sink = PerSeries {
            points: vec![Vec::new()],
        };
        let mut r = SeriesRate::new(windowed, grid.start_ns, reach_ns);
        for s in samples {
            r.push(*s, grid, 0, &mut sink);
        }
        r.finish(grid, 0, &mut sink);
        sink.points.pop().unwrap()
    }

    fn streamed(samples: &[Sample], windowed: bool, grid: &Grid, reach_ns: u64) -> Vec<Point> {
        let stream: Vec<crate::types::CounterSample> = samples
            .iter()
            .map(|s| crate::types::CounterSample {
                ts: s.ts,
                value: s.value,
                window: windowed.then(|| s.window.unwrap()),
            })
            .collect();
        let rate = CounterGridRate::from_stream(
            Box::new(stream.into_iter()),
            windowed,
            grid.start_ns,
            grid.end_ns,
            grid.step_ns,
            grid.span_ns,
        );
        if grid.range {
            rate.over_range(reach_ns).collect()
        } else {
            rate.collect()
        }
    }

    /// Samples in increasing time order, with duplicates, resets and holes
    /// as asked.
    fn samples(
        rng: &mut Rng,
        dups: bool,
        resets: bool,
        holes: bool,
        windowed: bool,
    ) -> Vec<Sample> {
        let n = rng.below(30) as usize;
        let aligned = rng.below(2) == 0;
        let mut ts = S + rng.below(5) * S + if aligned { 0 } else { rng.below(S) };
        let mut v = rng.below(1000);
        let mut out = Vec::new();
        for _ in 0..n {
            let mut gap = if aligned { S } else { S + rng.below(S / 10) };
            if holes && rng.below(6) == 0 {
                gap *= 2 + rng.below(5);
            }
            if dups && rng.below(5) == 0 {
                gap = 0;
            }
            ts += gap;
            if resets && rng.below(7) == 0 {
                v = rng.below(10);
            } else {
                v += rng.below(100);
            }
            let window = (ts - rng.below(1000), ts + rng.below(1_000_000));
            out.push(Sample {
                ts,
                value: CounterValue::Int(v),
                window: windowed.then_some(window),
            });
        }
        out
    }

    /// A float counter's samples: each value scaled by a fraction, from
    /// sample `from` on (an integer series that turns float).
    fn as_floats(samples: &mut [Sample], from: usize) {
        for s in samples.iter_mut().skip(from) {
            if let CounterValue::Int(v) = s.value {
                s.value = CounterValue::Float(v as f64 * 0.37);
            }
        }
    }

    /// For samples in increasing time order, `SeriesRate` gives exactly
    /// `CounterGridRate`'s points: with duplicates at grid points, resets
    /// and holes, windowed or not, on several steps and spans, with and
    /// without a `rate`'s `[range]`, of integer and float counters and of
    /// one that turns float.
    #[test]
    fn series_rate_matches_counter_grid_rate() {
        for (class, dups, resets, holes, floats) in [
            ("plain", false, false, false, None),
            ("resets", false, true, false, None),
            ("holes", false, false, true, None),
            ("duplicates", true, false, false, None),
            ("all", true, true, true, None),
            ("floats", true, true, true, Some(0)),
            ("turns float", true, true, true, Some(5)),
        ] {
            let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
            for case in 0..4000 {
                let windowed = rng.below(2) == 0;
                let mut input = samples(&mut rng, dups, resets, holes, windowed);
                if let Some(from) = floats {
                    as_floats(&mut input, from);
                }
                let step = [S, S / 2, 2 * S, 2_500_000_000][rng.below(4) as usize];
                let span = match rng.below(3) {
                    0 => step,
                    1 => step * (1 + rng.below(3)),
                    _ => 1 + rng.below(step),
                };
                let range = rng.below(2) == 0;
                let reach_ns = [0, S / 2, S, 2 * S, 10 * S][rng.below(5) as usize];
                let start = rng.below(8) * step;
                let grid = Grid {
                    start_ns: start,
                    end_ns: start + rng.below(40) * step,
                    step_ns: step,
                    span_ns: span,
                    range,
                    increase: false,
                };
                assert_eq!(
                    format!("{:?}", batch(&input, windowed, &grid, reach_ns)),
                    format!("{:?}", streamed(&input, windowed, &grid, reach_ns)),
                    "{class} case {case}: step {step} span {span} range {range} reach {reach_ns}"
                );
            }
        }
    }

    fn same(a: &Point, b: &Point) -> bool {
        let close = |x: f64, y: f64| {
            x == y || (x.is_nan() && y.is_nan()) || (x - y).abs() <= 1e-12 * x.abs().max(y.abs())
        };
        a.t == b.t
            && close(a.v, b.v)
            && a.interpolated == b.interpolated
            && a.edges == b.edges
            && match (a.bounds, b.bounds) {
                (Some((x0, x1)), Some((y0, y1))) => close(x0, y0) && close(x1, y1),
                (None, None) => true,
                _ => false,
            }
    }

    /// `Grouped` reduces as `aggregate()` does for every op: exactly when
    /// fed one partition in series order, and to rounding when the series
    /// are split across partitions and merged. Points carry mixed bands,
    /// edges and interpolation, and NaN and infinite values.
    #[test]
    fn grouped_matches_merge_reduce() {
        let mut rng = Rng(0x2545_f491_4f6c_dd1d);
        let grid = Grid {
            start_ns: 0,
            end_ns: 2999 * S,
            step_ns: S,
            span_ns: S,
            range: false,
            increase: false,
        };
        let edges = [
            None,
            Some(RateEdges {
                left: (1.0, 2.0),
                right: (3.0, 4.0),
            }),
            Some(RateEdges {
                left: (1.5, 2.0),
                right: (3.0, 4.5),
            }),
        ];
        for case in 0..300 {
            let n = 1 + rng.below(12) as usize;
            let series: Vec<(Labels, Vec<Point>)> = (0..n)
                .map(|i| {
                    let group = (rng.below(3)).to_string();
                    let labels =
                        Labels::from([("g", group.as_str()), ("i", i.to_string().as_str())]);
                    let mut points = Vec::new();
                    for k in 0..grid.len() {
                        if rng.below(3) == 0 {
                            continue;
                        }
                        let v = match rng.below(50) {
                            0 => f64::NAN,
                            1 => f64::INFINITY,
                            _ => rng.below(1000) as f64 / 7.0,
                        };
                        let interpolated = rng.below(10) == 0;
                        points.push(Point {
                            t: k as u64 * S,
                            v,
                            bounds: (!interpolated && rng.below(2) == 0)
                                .then_some((v - 1.0, v + 1.0)),
                            edges: edges[rng.below(3) as usize],
                            interpolated,
                            timing: false,
                        });
                    }
                    (labels, points)
                })
                .collect();
            let labels: Vec<Labels> = series.iter().map(|(l, _)| l.clone()).collect();
            let by = ["g".to_string()];
            for op in [AggOp::Sum, AggOp::Avg, AggOp::Min, AggOp::Max, AggOp::Count] {
                let expected: Vec<(Labels, Vec<Point>)> = aggregate(
                    series
                        .iter()
                        .map(|(l, p)| LabeledSeries::new(l.clone(), p.clone().into_iter()))
                        .collect(),
                    op,
                    GroupBy::Include(&by),
                    crate::promql::streaming::Join::Exact,
                )
                .into_iter()
                .map(|s| (s.labels, s.iter.collect()))
                .collect();
                let (glabels, group_of) = groups(GroupBy::Include(&by), &labels);
                for parts in [1, 3] {
                    let part: Vec<usize> =
                        (0..n).map(|_| rng.below(parts as u64) as usize).collect();
                    let run = |compact: bool| {
                        let args: ReduceArgs<'_> = (
                            op,
                            &glabels[..],
                            &group_of[..],
                            &part[..],
                            &series[..],
                            &grid,
                        );
                        if compact {
                            reduce_with::<Compact>(parts, args)
                        } else {
                            reduce_with::<Slot>(parts, args)
                        }
                    };
                    let got = run(false);
                    // The compact accumulator gives the same points, without
                    // the window edges it does not keep.
                    let without_edges = |r: &[(Labels, Vec<Point>)]| {
                        r.iter()
                            .map(|(l, p)| {
                                let p: Vec<Point> =
                                    p.iter().map(|p| Point { edges: None, ..*p }).collect();
                                format!("{l:?} {p:?}")
                            })
                            .collect::<Vec<_>>()
                    };
                    assert_eq!(
                        without_edges(&run(true)),
                        without_edges(&got),
                        "case {case} {op:?} parts {parts}"
                    );
                    for (labels, points) in &expected {
                        let (_, mine) = got
                            .iter()
                            .find(|(l, _)| l == labels)
                            .expect("every group present");
                        assert_eq!(mine.len(), points.len(), "case {case} {op:?} parts {parts}");
                        for (a, b) in mine.iter().zip(points) {
                            if parts == 1 {
                                assert_eq!(
                                    format!("{a:?}"),
                                    format!("{b:?}"),
                                    "case {case} {op:?}"
                                );
                            } else {
                                assert!(
                                    same(a, b),
                                    "case {case} {op:?} parts {parts}: {a:?} != {b:?}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    type ReduceArgs<'a> = (
        AggOp,
        &'a [Labels],
        &'a [usize],
        &'a [usize],
        &'a [(Labels, Vec<Point>)],
        &'a Grid,
    );

    /// `series` split across `parts` partitions by `part`, each fed to its
    /// own sink of accumulators `A`, merged in partition order.
    fn reduce_with<A: Accum>(
        parts: usize,
        (op, glabels, group_of, part, series, grid): ReduceArgs<'_>,
    ) -> Vec<(Labels, Vec<Point>)> {
        let n = series.len();
        let mut sinks: Vec<Grouped<A>> = (0..parts)
            .map(|p| {
                let members: Vec<usize> = (0..n).filter(|s| part[*s] == p).collect();
                Grouped::new(
                    op,
                    glabels.to_vec(),
                    members.iter().map(|s| group_of[*s]).collect(),
                    grid,
                )
            })
            .collect();
        let mut local = vec![0usize; parts];
        for (s, (_, points)) in series.iter().enumerate() {
            let p = part[s];
            for point in points {
                sinks[p].emit(local[p], grid.index(point.t), *point);
            }
            local[p] += 1;
        }
        let mut all = sinks.remove(0);
        for g in sinks {
            all.merge(g);
        }
        all.finish(grid)
    }

    /// The grid points before a time, at the boundaries of a block.
    #[test]
    fn points_before_counts_the_grid_points_before_a_time() {
        let grid = Grid {
            start_ns: 1_000,
            end_ns: 1_000 + 3_000 * 10,
            step_ns: 10,
            span_ns: 10,
            range: false,
            increase: false,
        };
        for (t, n) in [
            (0, 0),
            (1_000, 0),
            (1_001, 1),
            (1_010, 1),
            (1_011, 2),
            (1_000 + 1_023 * 10, 1_023),
            (1_000 + 1_023 * 10 + 1, 1_024),
            (1_000 + 1_024 * 10, 1_024),
            (u64::MAX, 3_001),
        ] {
            assert_eq!(points_before(&grid, t), n, "t {t}");
        }
    }

    /// `GroupFlush::feed` merges a group's blocks across partitions in the
    /// order `Grouped::merge` does, so a group's sum is the same float.
    #[test]
    fn feeding_merges_partitions_in_merge_order() {
        let grid = Grid {
            start_ns: 0,
            end_ns: 2 * BLOCK as u64,
            step_ns: 1,
            span_ns: 1,
            range: false,
            increase: false,
        };
        let labels = vec![Labels::default()];
        // One series per partition, all in group 0, whose sum depends on
        // the order: (0.1 + 0.2) + 0.3 != 0.1 + (0.2 + 0.3).
        let point = |v: f64| Point {
            t: 5,
            v,
            bounds: None,
            edges: None,
            interpolated: false,
            timing: false,
        };
        let parts = |values: &[f64]| -> Vec<Grouped<Compact>> {
            values
                .iter()
                .map(|v| {
                    let mut g = Grouped::new(AggOp::Sum, labels.clone(), vec![0], &grid);
                    g.emit(0, 5, point(*v));
                    g
                })
                .collect()
        };
        let display = GridDisplay {
            width: None,
            band: [0.25, 0.75],
            ops: Vec::new(),
        };
        let values = [0.1, 0.2, 0.3];
        let mut merged = parts(&values);
        let mut all = merged.remove(0);
        for g in merged {
            all.merge(g);
        }
        let expected = all.finish(&grid)[0].1[0].v;
        let mut fed = parts(&values);
        let mut refs: Vec<&mut Grouped<Compact>> = fed.iter_mut().collect();
        let mut flush = GroupFlush::new(AggOp::Sum, 1, &display);
        flush.feed(0, 1, &mut refs, &grid);
        let reducer = flush.into_reducers().remove(0);
        let got = reducer
            .finish(Default::default(), 1e-9, &crate::DisplayOptions::default())
            .points[0]
            .median;
        assert_eq!(
            got.to_bits(),
            expected.to_bits(),
            "{got} against {expected}"
        );
        assert_ne!(((0.3 + 0.2) + 0.1f64).to_bits(), expected.to_bits());
    }

    /// `GroupFlush::feed` leaves a block at or after `upto` alone, though it
    /// is the next one a point reached: points are still added to it. The
    /// blocks between are empty, and each part reaches its own.
    #[test]
    fn feeding_stops_at_the_block_it_is_given() {
        let grid = Grid {
            start_ns: 0,
            end_ns: 9 * BLOCK as u64,
            step_ns: 1,
            span_ns: 1,
            range: false,
            increase: false,
        };
        let point = Point {
            t: 0,
            v: 1.0,
            bounds: None,
            edges: None,
            interpolated: false,
            timing: false,
        };
        let display = GridDisplay {
            width: None,
            band: [0.25, 0.75],
            ops: Vec::new(),
        };
        let labels = vec![Labels::default()];
        let new = || Grouped::<Compact>::new(AggOp::Sum, labels.clone(), vec![0], &grid);
        let (mut a, mut b) = (new(), new());
        a.emit(0, 5, point);
        a.emit(0, 4 * BLOCK, point);
        b.emit(0, 6 * BLOCK + 1, point);
        let mut flush = GroupFlush::new(AggOp::Sum, 1, &display);
        for upto in [1, 3, 4] {
            flush.feed(0, upto, &mut [&mut a, &mut b], &grid);
            assert_eq!(flush.fed(), upto);
        }
        b.emit(0, 4 * BLOCK, point);
        a.emit(0, 6 * BLOCK + 1, point);
        flush.feed(0, 10, &mut [&mut a, &mut b], &grid);
        let got: Vec<f64> = flush
            .into_reducers()
            .remove(0)
            .finish(Default::default(), 1e-9, &crate::DisplayOptions::default())
            .points
            .iter()
            .map(|p| p.median)
            .collect();
        assert_eq!(got, [1.0, 2.0, 2.0]);
    }

    thread_local! {
        /// Set by a test to make `SeriesRate::settle` walk from the range's
        /// start, as it did before it started at the first sample.
        pub(super) static WALK_FROM_START: std::cell::Cell<bool> =
            const { std::cell::Cell::new(false) };
    }

    /// Starting a series at its first sample changes nothing it emits or
    /// reports: the points, and after every push its pending point, last
    /// sample, spacing and earliest point, are the same as when it walks
    /// from the range's start. Late starts, `increase`, a `rate`'s
    /// `[range]` and not, windowed and not, steps down to 1 ms, grids that
    /// start off the step, `end_early` and a sample after the range's end.
    #[test]
    fn starting_at_the_first_sample_matches_walking_from_the_start() {
        struct Record(Vec<(usize, Point)>);
        impl Sink for Record {
            fn emit(&mut self, _series: usize, index: usize, point: Point) {
                self.0.push((index, point));
            }
        }
        struct Case<'a> {
            input: &'a [Sample],
            windowed: bool,
            grid: &'a Grid,
            reach_ns: u64,
            end_early_at: Option<usize>,
            next: Option<Sample>,
        }
        fn run(c: &Case<'_>, walk: bool) -> String {
            WALK_FROM_START.with(|w| w.set(walk));
            let mut sink = Record(Vec::new());
            let mut r = SeriesRate::new(c.windowed, c.grid.start_ns, c.reach_ns).with_next(c.next);
            let mut trace = Vec::new();
            for (i, s) in c.input.iter().enumerate() {
                if Some(i) == c.end_early_at {
                    r.end_early(c.grid, 0, &mut sink);
                }
                r.push(*s, c.grid, 0, &mut sink);
                trace.push((
                    r.pending_ns(),
                    r.last_ts(),
                    r.spacing_ns(),
                    earliest_point(&r, s.ts, c.grid),
                    sink.0.len(),
                ));
            }
            if let Some(n) = r.take_next() {
                r.push(n, c.grid, 0, &mut sink);
            }
            r.finish(c.grid, 0, &mut sink);
            trace.push((
                r.pending_ns(),
                r.last_ts(),
                r.spacing_ns(),
                None,
                sink.0.len(),
            ));
            WALK_FROM_START.with(|w| w.set(false));
            format!("{:?} {:?}", sink.0, trace)
        }
        let mut rng = Rng(0x1234_5678_9abc_def1);
        let mut skipped = 0;
        for case in 0..60_000 {
            let windowed = rng.below(2) == 0;
            let mut input = samples(&mut rng, true, true, true, windowed);
            if rng.below(3) == 0 {
                as_floats(&mut input, rng.below(6) as usize);
            }
            let shift = rng.below(4) * 7 * S + rng.below(S);
            for s in input.iter_mut() {
                s.ts += shift;
                if let Some(w) = s.window.as_mut() {
                    w.0 += shift;
                    w.1 += shift;
                }
            }
            let step = [S, S / 2, 2 * S, 2_500_000_000, S / 10, S / 1000][rng.below(6) as usize];
            let span = match rng.below(3) {
                0 => step,
                1 => step * (1 + rng.below(3)),
                _ => 1 + rng.below(step),
            };
            let start = rng.below(8) * step
                + if rng.below(4) == 0 {
                    rng.below(step)
                } else {
                    0
                };
            let grid = Grid {
                start_ns: start,
                end_ns: start + rng.below(60) * step,
                step_ns: step,
                span_ns: span.max(1),
                range: rng.below(2) == 0,
                increase: rng.below(2) == 0,
            };
            let reach_ns = [0, S / 2, S, 2 * S, 10 * S][rng.below(5) as usize];
            let end_early_at = (rng.below(5) == 0 && !input.is_empty())
                .then(|| rng.below(input.len() as u64) as usize);
            let next = if rng.below(3) == 0 {
                input.last().map(|l| {
                    let after = l.ts.max(grid.end_ns);
                    Sample {
                        ts: after + 1 + rng.below(3 * S),
                        value: l.value,
                        window: l.window.map(|_| (after + 1, after + 2)),
                    }
                })
            } else {
                None
            };
            let c = Case {
                input: &input,
                windowed,
                grid: &grid,
                reach_ns,
                end_early_at,
                next,
            };
            // Series that settle with points to skip inside the grid.
            if input.len() >= 2
                && input
                    .first()
                    .is_some_and(|f| points_before(&grid, f.ts) >= 1 && f.ts <= grid.end_ns)
            {
                skipped += 1;
            }
            assert_eq!(run(&c, false), run(&c, true), "case {case}");
        }
        // The cases the change is about: about 22,700 of the 60,000.
        assert!(skipped > 15_000, "{skipped} series skip points");
    }

    /// A series with no sample yet emits nothing before its earliest point
    /// once samples start at the bound's `w`, for spans of one to three
    /// steps, with and without a `rate`'s `[range]`, and either window.
    #[test]
    fn a_series_with_no_sample_emits_nothing_before_its_earliest_point() {
        struct Collect(Vec<u64>);
        impl Sink for Collect {
            fn emit(&mut self, _series: usize, _index: usize, point: Point) {
                self.0.push(point.t);
            }
        }
        let reach_ns = 20;
        for (span, range) in [10, 20, 30]
            .into_iter()
            .flat_map(|s| [(s, false), (s, true)])
        {
            for windowed in [false, true] {
                let grid = Grid {
                    start_ns: 0,
                    end_ns: 10_000,
                    step_ns: 10,
                    span_ns: span,
                    range,
                    increase: false,
                };
                let w = 5_000;
                let mut rate = SeriesRate::new(windowed, grid.start_ns, reach_ns);
                let bound = earliest_point(&rate, w, &grid).unwrap();
                let mut sink = Collect(Vec::new());
                for k in 0..40u64 {
                    let ts = w + k * 10;
                    rate.push(
                        Sample {
                            ts,
                            value: CounterValue::Int(k * 3),
                            window: windowed.then_some((ts - 2, ts)),
                        },
                        &grid,
                        0,
                        &mut sink,
                    );
                }
                rate.finish(&grid, 0, &mut sink);
                assert!(!sink.0.is_empty());
                assert!(
                    sink.0.iter().all(|t| *t >= bound),
                    "span {span}: first point {} before {bound}",
                    sink.0[0]
                );
            }
        }
    }
}
