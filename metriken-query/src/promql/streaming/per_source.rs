//! The S9 per-source union: a query over a process group reads each of the
//! group's sources alone and combines the results per series.
//!
//! A process group is the set of sources of one producer process (copies, a
//! recording and a hindsight dump of it, two recorders of one agent at once;
//! metriken-storage's `process` module). Each source is evaluated up to the
//! per-series function (`rate`, `irate`, `increase`, a gauge read, a
//! windowed gauge function) as one recording is evaluated, with its own rows, interval and
//! acquisition windows, and the results are combined per series: at each
//! point the finest source whose rows cover the function's whole window
//! answers, ties going to the source with the earlier first row (Q16), then
//! the lowest uuid and then catalog order; where none covers the window,
//! the finest source holding rows there; where no source holds rows (S3's
//! hole rule), nothing (S5); except within one interval after that
//! source's last row, where a source with a later row answers (see
//! [`combine`]). No value is a
//! difference between rows of two sources, so a counter reset is always
//! within one source's rows. A source holding several producer epochs is
//! one member per epoch, so each epoch's first row starts a new run of rows
//! and no pair of rows spans a restart. The exception is a function that
//! reads a window's values as they are (`resets`, `changes`, `delta`,
//! `predict_linear`, `deriv`, `idelta` and the `*_over_time` functions): it
//! reads each source's epochs as one member
//! ([`join_epochs`]), so a drop at the restart is inside the windows that
//! span it, as it is in Prometheus. Different sources stay members apart.
//!
//! The rules are S1 to S9 of
//! `docs/journal/2026-10-19-recording-identity-and-views.md`. Aggregation
//! and binary operators run on the combined series, so `sum(rate(x[1m]))`
//! counts each process once.
//!
//! A histogram over a group is combined in its rows: each
//! member's per-row deltas are taken per series per span and summed into
//! one cumulative stream ([`GroupSource::histogram_stream`]), which every
//! histogram function then reads as it reads one source's, its `by`
//! aggregation included. A gauge histogram over a group reads the latest
//! row of any source at each time.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::num::NonZeroU64;
use std::sync::{Arc, Mutex};

use super::Point;
use crate::histogram_stream::{HistogramRow, HistogramStream, HistogramStreamMeta, Overflow};
use crate::labels::Labels;
use crate::types::{CounterStream, CounterValue, Counters, Gauges};
use crate::DataSource;

/// One member of a process group: one source, or one producer epoch of one
/// source, with what orders it among the others.
#[derive(Clone)]
pub(crate) struct Member {
    /// The source's series, carrying the group's labels, read through
    /// `Recorded` (S4) where the source's group has several sources.
    pub source: Arc<dyn DataSource>,
    /// `source` without `Recorded`: what reads whose rows are not compared
    /// read (S3's context rows, the batched scan, which compares its rows
    /// itself).
    pub raw: Arc<dyn DataSource>,
    /// The rows this member holds: `[lo, hi]`, both inclusive. The whole
    /// source, or one epoch of it, from its `from_ts` to the next epoch's.
    pub lo: u64,
    pub hi: u64,
    /// The tie rule after the first row: lowest uuid (a source with none
    /// after every source with one), then catalog order, then the position
    /// among the reader's sources (readers joined by `flatten` repeat
    /// catalog indices).
    pub uuid: Option<String>,
    pub catalog_index: usize,
    pub position: usize,
    /// The source's first row, in nanoseconds (`u64::MAX` for a source
    /// with none): S4's tie rule at equal spacing (Q16).
    pub first_ns: u64,
    /// The member's producer epoch, `None` for a source with none: members
    /// of one epoch are copies of one process, whose counters run on from
    /// one to another (`group_increase`).
    pub epoch: Option<String>,
}

/// Where a member that is one producer epoch of its source meets the
/// source's other epochs: a grid `rate`, `irate` or `increase` of its
/// series reads neither edge as a range's end or start.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) struct EpochEdges {
    /// The epoch's start (its member's `lo`), when an earlier epoch
    /// precedes it: no series of it has a row before then.
    pub after_restart: Option<u64>,
    /// Whether a later epoch follows it: each series ends with its last row
    /// in the epoch, for good.
    pub before_restart: bool,
}

impl Member {
    /// The tie rule between two members of equal spacing: the source with
    /// the earlier first row (Q16, so at a conflict the value is the
    /// earlier-starting source's), then the lowest uuid (a source without
    /// one after those with one), then catalog order, then the position
    /// among the reader's sources (S3).
    pub(crate) fn cmp_ties(&self, other: &Member) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        self.first_ns
            .cmp(&other.first_ns)
            .then(match (&self.uuid, &other.uuid) {
                (Some(x), Some(y)) => x.cmp(y),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => Ordering::Equal,
            })
            .then(self.catalog_index.cmp(&other.catalog_index))
            .then(self.position.cmp(&other.position))
    }

    /// Whether `other` is another producer epoch of this member's source,
    /// not another source: members of one source share its position among
    /// the reader's sources, its catalog index, its uuid and its first row
    /// (an epoch member is the source's [`Member`] with `lo`, `hi` and
    /// `epoch` narrowed to the epoch; `source` and `raw` are not compared,
    /// since [`SourceGroups::wrapped`] wraps each member's apart).
    pub(crate) fn same_source(&self, other: &Member) -> bool {
        self.position == other.position
            && self.catalog_index == other.catalog_index
            && self.uuid == other.uuid
            && self.first_ns == other.first_ns
    }

    /// Where this member meets the other producer epochs of its source
    /// among `members` ([`EpochEdges`]).
    pub(crate) fn epoch_edges<'m>(
        &self,
        members: impl IntoIterator<Item = &'m Member>,
    ) -> EpochEdges {
        let mut edges = EpochEdges::default();
        for o in members {
            if self.same_source(o) {
                if o.lo < self.lo {
                    edges.after_restart = Some(self.lo);
                } else if o.lo > self.lo {
                    edges.before_restart = true;
                }
            }
        }
        edges
    }

    /// The source as a conflict names it: its uuid, else its position.
    pub(crate) fn source_name(&self) -> super::conflicts::SourceName {
        super::conflicts::SourceName {
            position: self.position,
            name: self
                .uuid
                .clone()
                .unwrap_or_else(|| format!("source {}", self.position)),
        }
    }
}

/// `members` with each source's producer epochs joined into one member
/// spanning them all (from the first epoch's `lo` to the last's `hi`,
/// `epoch` `None`), in the order of each source's first member. Members of
/// different sources stay apart ([`Member::same_source`]). A function that
/// reads a window's values as they are (`resets`, `changes`, `delta`,
/// `predict_linear`, `deriv`, `idelta`, the `*_over_time` functions) reads
/// one source's rows across its epochs this way, so a window spanning the
/// restart holds the rows on both sides of it.
pub(crate) fn join_epochs(members: &[&Member]) -> Vec<Member> {
    let mut joined: Vec<Member> = Vec::with_capacity(members.len());
    for m in members {
        match joined.iter_mut().find(|j| j.same_source(m)) {
            Some(j) => {
                j.lo = j.lo.min(m.lo);
                j.hi = j.hi.max(m.hi);
                j.epoch = None;
            }
            None => joined.push((*m).clone()),
        }
    }
    joined
}

/// The sources of a query, as the engine reads them when some of them form
/// process groups of more than one member.
pub(crate) struct SourceGroups {
    /// The recordings the query reaches, in catalog order: each a source of
    /// one member, or a process group of several.
    pub parts: Vec<Part>,
    /// The rows the query reads of its groups' sources, and the conflicts
    /// found in them (S4).
    pub conflicts: Arc<super::conflicts::Conflicts>,
}

/// What [`SourceGroups::wrapped`] reads each source through.
pub(crate) type Wrap<'a> = dyn Fn(&Arc<dyn DataSource>) -> Arc<dyn DataSource> + 'a;

impl SourceGroups {
    /// These groups with every source read through `wrap`, sharing the
    /// conflicts.
    pub(crate) fn wrapped(&self, wrap: &Wrap) -> Self {
        let parts = self
            .parts
            .iter()
            .map(|part| match part {
                Part::Single(source) => Part::Single(wrap(source)),
                Part::Group(members) => Part::Group(
                    members
                        .iter()
                        .map(|m| Member {
                            source: wrap(&m.source),
                            raw: wrap(&m.raw),
                            ..m.clone()
                        })
                        .collect(),
                ),
            })
            .collect();
        Self {
            parts,
            conflicts: Arc::clone(&self.conflicts),
        }
    }
}

/// One recording of [`SourceGroups`].
#[cfg_attr(not(feature = "archive"), allow(dead_code))]
pub(crate) enum Part {
    /// A source that is a group of one member, read as before.
    Single(Arc<dyn DataSource>),
    /// The members of a process group.
    Group(Vec<Member>),
}

/// What a leaf's point at `t` reads, for the coverage rule.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Window {
    /// `[t - range, t]`: `rate`, `avg_over_time`, `idelta`, `deriv`,
    /// `delta`, `changes`, `resets`, `predict_linear`.
    Range(u64),
    /// `[t - step, t]`: `irate` on the grid, or the gap from the previous
    /// explicit evaluation timestamp.
    Step,
    /// `[t - s, t]`, `s` the step or the member's interval when that is
    /// longer: a gauge read.
    Stale,
    /// The point itself: `irate` and gauge reads in raw mode, whose value at
    /// a row is that member's own pair or row.
    Point,
}

/// The rows a member's series hold, as runs without a hole (S3), with the
/// member's interval.
#[derive(Clone)]
struct Coverage {
    runs: Vec<(u64, u64)>,
    interval_ns: u64,
    /// Whether the last run holds every time past its last row: for a
    /// `rate`, `irate` or `increase` of a series with no row after the
    /// range's end, whose points past its last row are held, each only
    /// while that row is within the series' typical spacing of the range's
    /// end (`held_past`), as one recording's are.
    held: bool,
    /// Per point of the member's series, the latest row at or before the
    /// point's time.
    latest: Vec<Option<NonZeroU64>>,
}

impl Coverage {
    /// The run holding `t`: from its first row to one interval past its
    /// last, or, for the last run when [`held`](Self::held), to any time.
    fn run_at(&self, t: u64) -> Option<(u64, u64)> {
        let i = self.runs.partition_point(|r| r.0 <= t);
        let run = *self.runs.get(i.checked_sub(1)?)?;
        let held = self.held && i == self.runs.len();
        (held || t <= run.1.saturating_add(self.interval_ns)).then_some(run)
    }

    /// Whether a run holds `t`.
    fn holds(&self, t: u64) -> bool {
        self.run_at(t).is_some()
    }

    /// Whether one run holds the whole window `[t - window, t]`.
    fn covers(&self, t: u64, window: u64) -> bool {
        self.run_at(t)
            .is_some_and(|(first, _)| t.checked_sub(window).is_some_and(|w| w >= first))
    }

    /// The last row of the run holding `t` when that row is before `t`:
    /// `t` is in the interval a run is held past its last row.
    fn ended_before(&self, t: u64) -> Option<u64> {
        self.run_at(t)
            .map(|(_, last)| last)
            .filter(|&last| last < t)
    }

    /// The latest row at or before the time of point `k`.
    fn latest(&self, k: usize) -> Option<u64> {
        self.latest.get(k).copied().flatten().map(NonZeroU64::get)
    }
}

/// [`Coverage`] built as rows arrive, for a member read by the batched scan:
/// the same runs [`runs`] gives for the same rows, decided as soon as the
/// eight gaps after each gap are known (or the rows end), so a point can be
/// answered with no more than nine rows read past it, and keeping only the
/// rows and runs a later answer can still need.
///
/// Rows are offered in increasing time (a scan's rows of one series); the
/// rows read on either side of the scan (`Tap::context_rows`) are merged in
/// order as rows past them arrive, so the rows are those `runs` would be
/// given.
pub(crate) struct RowTrack {
    interval_ns: u64,
    before: VecDeque<u64>,
    after: VecDeque<u64>,
    /// The latest rows accepted; `rows[0]` is row `base`.
    rows: VecDeque<u64>,
    base: usize,
    count: usize,
    /// Gaps decided: gap `k` lies between rows `k` and `k + 1`.
    decided: usize,
    /// The runs of the rows up to the last decided gap's later row; the last
    /// is the run still open.
    runs: VecDeque<(u64, u64)>,
    finished: bool,
    /// Whether the last run, once the rows are finished, holds every time
    /// past its last row ([`Coverage::held`]).
    held: bool,
    /// The smallest gap seen.
    smallest: u64,
    /// The accepted rows from the latest at or before the last
    /// `forget_before` time onward, of those up to each grid point only the
    /// latest, for [`RowTrack::latest`].
    recent: VecDeque<u64>,
    /// The grid `latest` is asked at: its first point and its step.
    grid: (u64, u64),
    /// The most rows `recent` held at once.
    #[cfg(any(test, feature = "fixtures"))]
    pub(crate) recent_peak: usize,
}

impl RowTrack {
    /// A track for rows of a member of `interval_ns`, with the rows read
    /// before (`before`) and after (`after`) its scan, each in increasing
    /// time, asked for [`latest`](Self::latest) rows at the points of
    /// `grid` (first point, step; a step of zero is one point).
    pub(crate) fn new(
        interval_ns: u64,
        before: Vec<u64>,
        after: Vec<u64>,
        grid: (u64, u64),
    ) -> Self {
        Self {
            interval_ns,
            before: before.into(),
            after: after.into(),
            rows: VecDeque::new(),
            base: 0,
            count: 0,
            decided: 0,
            runs: VecDeque::new(),
            finished: false,
            held: false,
            smallest: u64::MAX,
            recent: VecDeque::new(),
            grid,
            #[cfg(any(test, feature = "fixtures"))]
            recent_peak: 0,
        }
    }

    /// With the last run held past its last row, once the rows are
    /// finished, when `held` ([`Coverage::held`]).
    pub(crate) fn held(mut self, held: bool) -> Self {
        self.held = held;
        self
    }

    /// A row of the scan.
    pub(crate) fn push(&mut self, ts: u64) {
        while self.before.front().is_some_and(|&b| b < ts) {
            let b = self.before.pop_front().expect("front");
            self.accept(b);
        }
        while self.after.front().is_some_and(|&a| a < ts) {
            let a = self.after.pop_front().expect("front");
            self.accept(a);
        }
        self.accept(ts);
    }

    /// No more rows: the rest of the rows on either side, and every gap
    /// decided with the gaps there are.
    pub(crate) fn finish(&mut self) {
        while let Some(b) = self.before.pop_front() {
            self.accept(b);
        }
        while let Some(a) = self.after.pop_front() {
            self.accept(a);
        }
        self.finished = true;
        self.decide();
    }

    fn accept(&mut self, ts: u64) {
        if let Some(&last) = self.rows.back() {
            if ts <= last {
                return;
            }
            self.smallest = self.smallest.min(ts - last);
        }
        self.rows.push_back(ts);
        // `latest` is asked only at grid points, so a row is kept only
        // until a later one at or before the next grid point arrives: one
        // row per grid point past the last one forgotten before.
        if self
            .recent
            .back()
            .is_some_and(|&r| ts <= self.next_point(r))
        {
            self.recent.pop_back();
        }
        self.recent.push_back(ts);
        #[cfg(any(test, feature = "fixtures"))]
        {
            self.recent_peak = self.recent_peak.max(self.recent.len());
        }
        self.count += 1;
        if self.count == 1 {
            self.runs.push_back((ts, ts));
        }
        self.decide();
    }

    /// The first grid point at or after `t`; `u64::MAX` past the only
    /// point of a grid with a step of zero.
    fn next_point(&self, t: u64) -> u64 {
        let (start, step) = self.grid;
        if t <= start {
            start
        } else if step == 0 {
            u64::MAX
        } else {
            start.saturating_add((t - start).div_ceil(step).saturating_mul(step))
        }
    }

    fn row(&self, k: usize) -> u64 {
        self.rows[k - self.base]
    }

    fn gap(&self, k: usize) -> u64 {
        self.row(k + 1) - self.row(k)
    }

    fn decide(&mut self) {
        const SIDE: usize = 8;
        let median = |gaps: &mut [u64]| -> Option<u64> {
            if gaps.is_empty() {
                return None;
            }
            gaps.sort_unstable();
            Some(gaps[gaps.len() / 2])
        };
        while self.decided + 1 < self.count {
            let k = self.decided;
            let after_available = self.count - 1 - (k + 1);
            if !self.finished && after_available < SIDE {
                break;
            }
            let gap = self.gap(k);
            // The median of the gaps before is at least the smallest gap
            // seen, so a gap within twice that is no hole.
            if k > 0 && gap <= self.smallest.saturating_mul(2) {
                self.extend_run(k);
                continue;
            }
            let mut before = [0u64; SIDE];
            let nb = k.min(SIDE);
            for (i, g) in before.iter_mut().take(nb).enumerate() {
                *g = self.gap(k - nb + i);
            }
            let mut after = [0u64; SIDE];
            let na = after_available.min(SIDE);
            for (i, g) in after.iter_mut().take(na).enumerate() {
                *g = self.gap(k + 1 + i);
            }
            // Each median is at least its side's smallest gap, so a gap
            // within twice the larger of those is no hole, and most gaps are
            // decided without sorting.
            let low = |g: &[u64]| g.iter().copied().min();
            let bound = low(&before[..nb]).max(low(&after[..na]));
            let hole = match bound {
                Some(b) if gap <= b.saturating_mul(2) => false,
                _ => {
                    let typical = match (median(&mut before[..nb]), median(&mut after[..na])) {
                        (Some(b), Some(a)) => Some(b.max(a)),
                        (Some(x), None) | (None, Some(x)) => Some(x),
                        (None, None) => None,
                    };
                    typical.is_some_and(|t| gap > t.saturating_mul(2))
                }
            };
            if hole {
                let next = self.row(k + 1);
                self.runs.push_back((next, next));
                self.advance();
            } else {
                self.extend_run(k);
            }
        }
    }

    /// Gap `k` is no hole: its later row joins the open run.
    fn extend_run(&mut self, k: usize) {
        let next = self.row(k + 1);
        if let Some(run) = self.runs.back_mut() {
            run.1 = next;
        }
        self.advance();
    }

    fn advance(&mut self) {
        const SIDE: usize = 8;
        self.decided += 1;
        // The rows the next decision's gaps before it need.
        while self.base + SIDE < self.decided {
            self.rows.pop_front();
            self.base += 1;
        }
    }

    /// Whether every row up to the first one after `t` is known, with the
    /// gap before it decided: whether `t` can be answered.
    pub(crate) fn ready(&self, t: u64) -> bool {
        self.finished || (self.count > 0 && t < self.row(self.decided))
    }

    /// Drop the runs that end more than an interval before `t`, and the
    /// rows before the latest one at or before `t`, which no answer at or
    /// after `t` reads.
    pub(crate) fn forget_before(&mut self, t: u64) {
        while self.runs.len() > 1
            && self.runs[0].1.saturating_add(self.interval_ns) < t
            && self.runs[1].0 <= t
        {
            self.runs.pop_front();
        }
        while self.recent.get(1).is_some_and(|&r| r <= t) {
            self.recent.pop_front();
        }
    }

    /// The latest row at or before `t`, for a `t` that is a grid point,
    /// [`ready`](Self::ready), and not before the last `forget_before` time.
    pub(crate) fn latest(&self, t: u64) -> Option<u64> {
        let i = self.recent.partition_point(|&r| r <= t);
        self.recent.get(i.checked_sub(1)?).copied()
    }

    /// The run holding `t`, for a `t` that is [`ready`](Self::ready).
    pub(crate) fn run_at(&self, t: u64) -> Option<(u64, u64)> {
        let i = self.runs.partition_point(|r| r.0 <= t);
        let run = *self.runs.get(i.checked_sub(1)?)?;
        let held = self.held && self.finished && i == self.runs.len();
        (held || t <= run.1.saturating_add(self.interval_ns)).then_some(run)
    }

    /// [`Coverage::holds`], for a `t` that is [`ready`](Self::ready).
    pub(crate) fn holds(&self, t: u64) -> bool {
        self.run_at(t).is_some()
    }

    /// [`Coverage::covers`], for a `t` that is [`ready`](Self::ready).
    pub(crate) fn covers(&self, t: u64, window: u64) -> bool {
        self.run_at(t)
            .is_some_and(|(first, _)| t.checked_sub(window).is_some_and(|w| w >= first))
    }
}

/// The runs of `timestamps` (sorted): a hole is a gap longer than twice the
/// larger of the median of the up to eight gaps before it and the median of
/// the up to eight gaps after it, with only one side's median where the
/// other side has no gap (S3).
pub(crate) fn runs(timestamps: &[u64]) -> Vec<(u64, u64)> {
    const SIDE: usize = 8;
    let Some(&first) = timestamps.first() else {
        return Vec::new();
    };
    let gaps: Vec<u64> = timestamps.windows(2).map(|w| w[1] - w[0]).collect();
    let median = |side: &[u64]| -> Option<u64> {
        if side.is_empty() {
            return None;
        }
        let mut s = [0u64; SIDE];
        let s = &mut s[..side.len()];
        s.copy_from_slice(side);
        s.sort_unstable();
        Some(s[s.len() / 2])
    };
    // Every median is at least the smallest gap, so a gap within twice it
    // is no hole, and most gaps are decided without a median.
    let floor = gaps.iter().copied().min().unwrap_or(0).saturating_mul(2);
    let mut out = Vec::new();
    let mut start = first;
    for (i, &gap) in gaps.iter().enumerate() {
        if gap <= floor {
            continue;
        }
        let before = median(&gaps[i.saturating_sub(SIDE)..i]);
        let after = median(&gaps[(i + 1).min(gaps.len())..(i + 1 + SIDE).min(gaps.len())]);
        let typical = match (before, after) {
            (Some(b), Some(a)) => b.max(a),
            (Some(x), None) | (None, Some(x)) => x,
            (None, None) => continue,
        };
        if gap > typical.saturating_mul(2) {
            out.push((start, timestamps[i]));
            start = timestamps[i + 1];
        }
    }
    out.push((start, *timestamps.last().expect("not empty")));
    out
}

/// One member's evaluated series, with the runs of rows each read.
pub(crate) struct MemberSeries {
    pub series: Vec<(Labels, Vec<Point>)>,
    coverage: HashMap<Labels, Coverage>,
    interval_ns: u64,
}

impl MemberSeries {
    /// `series` with the rows each was read from (`Tap::take_rows`), kept as
    /// runs (S3) and, per point, the latest row at or before it, and the
    /// member's interval. The rows are dropped as each series' coverage is
    /// built.
    pub(crate) fn new(
        series: Vec<(Labels, Vec<Point>)>,
        mut rows: HashMap<Labels, Vec<u64>>,
        interval_ns: u64,
    ) -> Self {
        let coverage = series
            .iter()
            .filter_map(|(labels, points)| {
                let mut ts = rows.remove(labels)?;
                // Rows arrive in time order from one table; a series read
                // from several (a union of group tables) is sorted here.
                if !ts.is_sorted() {
                    ts.sort_unstable();
                }
                ts.dedup();
                let runs = runs(&ts);
                let latest = points
                    .iter()
                    .map(|p| {
                        let i = ts.partition_point(|&r| r <= p.t);
                        NonZeroU64::new(ts[i.checked_sub(1)?])
                    })
                    .collect();
                Some((
                    labels.clone(),
                    Coverage {
                        runs,
                        interval_ns,
                        held: false,
                        latest,
                    },
                ))
            })
            .collect();
        Self {
            series,
            coverage,
            interval_ns,
        }
    }

    /// With the last run of each of `held`'s series held past its last row
    /// ([`Coverage::held`]).
    pub(crate) fn held(mut self, held: &Ended) -> Self {
        let held = held.take();
        for (labels, coverage) in &mut self.coverage {
            coverage.held = held.contains(labels);
        }
        self
    }
}

/// The series a read of a member found no row of after the range's end
/// (`dispatch::next_samples`), noted as the member's `rate`, `irate` or
/// `increase` is built, for [`MemberSeries::held`].
#[derive(Default)]
pub(crate) struct Ended(Mutex<HashSet<Labels>>);

impl Ended {
    /// `labels` has no row after the range's end.
    pub(crate) fn note(&self, labels: &Labels) {
        self.0.lock().expect("not poisoned").insert(labels.clone());
    }

    fn take(&self) -> HashSet<Labels> {
        std::mem::take(&mut *self.0.lock().expect("not poisoned"))
    }
}

/// Combine the members' results per series (S3, S9). `members` are in rank
/// order, finest first. `window(t, interval_ns)` is the length of the window
/// a point at `t` reads; `raw` selects raw placement, where each member's
/// points fall at its own rows and a point is kept where its member is the
/// one chosen at its time.
///
/// Rank decides which member answers, except within one interval after the
/// chosen member's last row. There, another member with a point at `t`
/// answers if its latest row at or before `t` is later, or, for a range
/// function, is the same row and its run continues past `t`, as one
/// recording of the same rows gives. Remaining ties go by rank. That member
/// must hold `t` for a read of the value at `t` (`value_read`: a gauge or
/// its sample times), and cover the window for a range function, so each
/// window is still read whole from one member. Inside overlapping runs,
/// rank decides. A member holds one interval past the last row of each of
/// its runs, and, for a series [`MemberSeries::held`] names, any time past
/// the last row of its last run, where its own points are held only for
/// the series' typical spacing.
pub(crate) fn combine(
    members: Vec<MemberSeries>,
    window: &dyn Fn(u64, u64) -> u64,
    raw: bool,
    value_read: bool,
) -> Vec<(Labels, Vec<Point>)> {
    // Each series' points and coverage per member, in rank order, series in
    // the order they first appear.
    let mut order: Vec<Labels> = Vec::new();
    let mut by_series: HashMap<Labels, Vec<(Vec<Point>, Coverage)>> = HashMap::new();
    for m in members {
        let MemberSeries {
            series,
            mut coverage,
            interval_ns,
        } = m;
        for (labels, points) in series {
            let coverage = coverage.remove(&labels).unwrap_or(Coverage {
                runs: Vec::new(),
                interval_ns,
                held: false,
                latest: Vec::new(),
            });
            let entry = by_series.entry(labels.clone()).or_insert_with(|| {
                order.push(labels.clone());
                Vec::new()
            });
            entry.push((points, coverage));
        }
    }
    order
        .into_iter()
        .map(|labels| {
            let members = by_series.remove(&labels).expect("listed");
            (labels, combine_series(members, window, raw, value_read))
        })
        .collect()
}

fn combine_series(
    mut members: Vec<(Vec<Point>, Coverage)>,
    window: &dyn Fn(u64, u64) -> u64,
    raw: bool,
    value_read: bool,
) -> Vec<Point> {
    // Which member answers each point, by a merge over the members' points
    // in time order; then the answer is built, or, when one member answers
    // every point it holds and no other answers anything, that member's
    // points are the answer as they are.
    let n = members.len();
    let mut cursor = vec![0usize; n];
    let mut at: Vec<Option<usize>> = vec![None; n];
    let mut chosen: Vec<(usize, usize)> = Vec::new();
    while let Some(t) = (0..n)
        .filter_map(|i| members[i].0.get(cursor[i]).map(|p| p.t))
        .min()
    {
        for i in 0..n {
            let points = &members[i].0;
            at[i] = (points.get(cursor[i]).map(|p| p.t) == Some(t)).then_some(cursor[i]);
        }
        let holds = |i: usize| members[i].1.holds(t);
        let covers = |i: usize| {
            let c = &members[i].1;
            c.covers(t, window(t, c.interval_ns))
        };
        // Past the chosen member's last row, the member with a point at `t`
        // that holds `t` (a value read) or covers its window (a range
        // function) and has the latest row at or before `t` answers; for a
        // range function, at the same row, one whose run goes on past `t`
        // (a rate interpolates to the next row). A value read takes only a
        // later row, so where members share a row and disagree, rank still
        // decides. Ties to the higher ranked.
        let newer = |i: usize| -> usize {
            let Some(last) = members[i].1.ended_before(t) else {
                return i;
            };
            let mut best = (i, (last, false));
            for j in 0..n {
                let Some(k) = at[j] else {
                    continue;
                };
                let c = &members[j].1;
                if !(if value_read { holds(j) } else { covers(j) }) {
                    continue;
                }
                let Some(row) = c.latest(k) else {
                    continue;
                };
                let continues = c.run_at(t).is_some_and(|(_, end)| end > t);
                let key = (row, !value_read && continues);
                if key > best.1 {
                    best = (j, key);
                }
            }
            best.0
        };
        let pick = if raw {
            // The member answering at `t`; its point, if it has one there.
            (0..n)
                .find(|&i| covers(i))
                .or_else(|| (0..n).find(|&i| holds(i)))
                .map(newer)
                .filter(|&i| at[i].is_some())
        } else {
            (0..n)
                .find(|&i| at[i].is_some() && covers(i))
                .or_else(|| (0..n).find(|&i| at[i].is_some() && holds(i)))
                .map(newer)
        };
        if let Some(i) = pick {
            chosen.push((i, at[i].expect("has a point")));
        }
        for i in 0..n {
            if at[i].is_some() {
                cursor[i] += 1;
            }
        }
    }
    if let Some(&(only, _)) = chosen.first() {
        if chosen.len() == members[only].0.len() && chosen.iter().all(|&(i, _)| i == only) {
            return std::mem::take(&mut members[only].0);
        }
    }
    chosen.into_iter().map(|(i, k)| members[i].0[k]).collect()
}

/// [`GroupSource::histogram_stream`] over `members`: `None` when their
/// streams cannot be combined (different bucket configurations), else the
/// combined stream, `Some(None)` when no member holds rows.
///
/// Two passes over the members' streams: the first reads each row's time
/// and decides which pairs are taken; the second reads the members again,
/// merged in time, and yields the combined rows as they come. The combine
/// itself holds the row times, the decisions, one snapshot per member and
/// series and the counts per series; each member's stream holds what its
/// source buffers, and the second pass has every member's stream open at
/// once.
#[cfg_attr(not(feature = "archive"), allow(dead_code))]
fn combine_histograms(
    members: &[Member],
    name: &str,
    filter: &Labels,
    start_ns: u64,
    end_ns: u64,
    conflicts: &Arc<super::conflicts::Conflicts>,
) -> Option<Option<HistogramStream>> {
    // The members holding the histogram, in S3's rank: finest histogram
    // interval first, then the tie rule, then the epoch's start.
    let mut ranked: Vec<(u64, &Member)> = members
        .iter()
        .filter(|m| m.source.histogram_names().iter().any(|n| n == name))
        .map(|m| ((m.source.histogram_interval(name) * 1e9) as u64, m))
        .collect();
    ranked.sort_by(|(ia, a), (ib, b)| ia.cmp(ib).then_with(|| a.cmp_ties(b)).then(a.lo.cmp(&b.lo)));
    // Each member read three coarsest intervals past the read's end, so a
    // member's run seldom seems to end at it: a pair ending past `end_ns`
    // decides which pairs before it are taken and is then left out.
    let past = end_ns.saturating_add(
        ranked
            .iter()
            .map(|(i, _)| *i)
            .max()
            .unwrap_or(0)
            .saturating_mul(3),
    );
    let read = |m: &Member| {
        let (lo, hi) = (start_ns.max(m.lo), past.min(m.hi));
        (lo <= hi)
            .then(|| m.source.histogram_stream(name, filter, lo, hi))
            .flatten()
    };
    // The first pass: each member's row times by series, and the series.
    let mut config = None;
    let mut series: Vec<Labels> = Vec::new();
    let mut index: HashMap<Labels, usize> = HashMap::new();
    let mut global = |labels: &[Labels], series: &mut Vec<Labels>| -> Vec<usize> {
        labels
            .iter()
            .map(|l| {
                *index.entry(l.clone()).or_insert_with(|| {
                    series.push(l.clone());
                    series.len() - 1
                })
            })
            .collect()
    };
    let mut times: Vec<Vec<Vec<u64>>> = Vec::with_capacity(ranked.len());
    for (_, m) in &ranked {
        let mut by_series: Vec<Vec<u64>> = Vec::new();
        if let Some(stream) = read(m) {
            match config {
                None => config = Some(stream.meta.config),
                Some(c) if c != stream.meta.config => return None,
                Some(_) => {}
            }
            let local = global(&stream.meta.series, &mut series);
            for row in stream.rows {
                if row.timestamp < m.lo || row.timestamp > m.hi {
                    continue;
                }
                let s = local[row.series_idx];
                if by_series.len() <= s {
                    by_series.resize_with(s + 1, Vec::new);
                }
                by_series[s].push(row.timestamp);
            }
        }
        times.push(by_series);
    }
    let Some(config) = config else {
        return Some(None);
    };
    // What the second pass does at each member's rows: `emits[r][s]`, by
    // the row's index among member `r`'s rows of series `s`, with the row's
    // time.
    let mut emits: Vec<Vec<Vec<(usize, u64, Emit)>>> =
        vec![vec![Vec::new(); series.len()]; ranked.len()];
    for (s, _) in series.iter().enumerate() {
        let of = |r: usize| times[r].get(s).map(Vec::as_slice).unwrap_or(&[]);
        let member_runs: Vec<Vec<(u64, u64)>> = (0..ranked.len()).map(|r| runs(of(r))).collect();
        // The pairs taken, `(prev, t, member, row)`, keyed by `t`; they never
        // overlap, and none taken is later removed. Members are offered
        // coarsest first: a pair inside a run of a member ranked above it is
        // set aside, and a pair overlapping one taken already is not taken,
        // so a coarse pair that straddles a finer run's first or last row is
        // taken and the finer pairs it overlaps are not. The pairs set aside
        // are offered again after every member, and those overlapping
        // nothing taken are taken: where a finer run is too short for its
        // pairs to fit between the straddling pairs, the coarse pair inside
        // it covers that time. A junction between two members loses less
        // than one interval of the coarser one; with three or more it can
        // lose up to two intervals of a member whose pairs on both sides
        // overlap pairs taken.
        let mut taken: BTreeMap<u64, (u64, usize, usize)> = BTreeMap::new();
        let mut aside: Vec<(u64, u64, usize, usize)> = Vec::new();
        let overlaps = |taken: &BTreeMap<u64, (u64, usize, usize)>, p: u64, t: u64| {
            taken
                .range(p.saturating_add(1)..)
                .next()
                .is_some_and(|(_, &(tp, _, _))| tp < t)
        };
        for r in (0..ranked.len()).rev() {
            let own = &member_runs[r];
            for (k, pair) in of(r).windows(2).enumerate() {
                let (p, t) = (pair[0], pair[1]);
                let i = own.partition_point(|run| run.0 <= t);
                let in_run = i
                    .checked_sub(1)
                    .is_some_and(|i| own[i].0 <= p && t <= own[i].1);
                if !in_run {
                    continue;
                }
                let inside = member_runs[..r]
                    .iter()
                    .any(|runs| runs.iter().any(|&(f, l)| f <= p && t <= l));
                if inside {
                    aside.push((p, t, r, k + 1));
                    continue;
                }
                if !overlaps(&taken, p, t) {
                    taken.insert(t, (p, r, k + 1));
                }
            }
        }
        for (p, t, r, k) in aside {
            if !overlaps(&taken, p, t) {
                taken.insert(t, (p, r, k));
            }
        }
        // A snapshot at the start of each taken pair (unless the previous
        // one ended there) and at its end.
        let mut last: Option<u64> = None;
        for (t, (p, r, k)) in taken.into_iter().take_while(|(t, _)| *t <= end_ns) {
            if last != Some(p) {
                // A series' first row is not marked, as with one source's
                // rows; a later start row resumes from another source's
                // rows.
                emits[r][s].push((
                    k - 1,
                    p,
                    Emit::Start {
                        resumes: last.is_some(),
                    },
                ));
            }
            emits[r][s].push((k, t, Emit::End { prev: p }));
            last = Some(t);
        }
    }
    for by_series in &mut emits {
        for e in by_series {
            e.sort_unstable_by_key(|(k, _, _)| *k);
        }
    }
    drop(times);
    // The second pass, lazily.
    let mut streams = Vec::with_capacity(ranked.len());
    for (_, m) in &ranked {
        let (stream, local) = match read(m) {
            Some(stream) => {
                if stream.meta.config != config {
                    return None;
                }
                let local = global(&stream.meta.series, &mut series);
                (Some(stream.rows), local)
            }
            None => (None, Vec::new()),
        };
        streams.push(MemberRows {
            rows: stream,
            local,
            lo: m.lo,
            hi: m.hi,
            head: None,
            member: (*m).clone(),
        });
    }
    let n = series.len();
    let mut combined = Combined {
        cursor: emits
            .iter()
            .map(|by_series| vec![0; by_series.len()])
            .collect(),
        seen: vec![vec![0; n]; streams.len()],
        prev: vec![vec![None; n]; streams.len()],
        prev_overflow: vec![vec![None; n]; streams.len()],
        counts: vec![BTreeMap::new(); n],
        overflows: vec![None; n],
        ready: VecDeque::new(),
        warned: vec![false; streams.len()],
        series: series.clone(),
        metric: name.to_string(),
        end_ns,
        conflicts: Arc::clone(conflicts),
        streams,
        emits,
    };
    for r in 0..combined.streams.len() {
        combined.streams[r].advance();
    }
    Some(Some(HistogramStream {
        meta: HistogramStreamMeta { config, series },
        rows: Box::new(combined),
    }))
}

/// What the combine does at one member row.
#[derive(Clone, Copy)]
enum Emit {
    /// The row starts a pair taken: a snapshot of the counts so far, marked
    /// `resumes` unless it is the series' first.
    Start { resumes: bool },
    /// The row ends a pair taken, whose first row is at `prev`: its change
    /// from the member's previous row is added to the counts, and a
    /// snapshot of them yielded.
    End { prev: u64 },
}

/// One member's stream in the second pass, with its row ahead.
struct MemberRows {
    rows: Option<Box<dyn Iterator<Item = HistogramRow> + Send>>,
    /// The combined series index of each of the stream's series.
    local: Vec<usize>,
    lo: u64,
    hi: u64,
    /// The next row in the member's span, its series index combined.
    head: Option<HistogramRow>,
    /// The member, which a conflict names.
    member: Member,
}

impl MemberRows {
    fn advance(&mut self) {
        self.head = None;
        let Some(rows) = self.rows.as_mut() else {
            return;
        };
        for mut row in rows.by_ref() {
            if row.timestamp < self.lo || row.timestamp > self.hi {
                continue;
            }
            row.series_idx = self.local[row.series_idx];
            self.head = Some(row);
            return;
        }
    }
}

/// The second pass: the members' rows merged in time, each acted on as
/// `emits` says, and yielded in `(time, series)` order. A row is acted on
/// only where its time, and for the end of a pair the time of the member's
/// previous row, are those the first pass decided on: a second read that
/// differs from the first (a sealed segment evicted between them) drops
/// that member's pairs of the series from the first differing row on,
/// since rows are matched by position, with a warning, rather than adding
/// a change twice.
struct Combined {
    streams: Vec<MemberRows>,
    emits: Vec<Vec<Vec<(usize, u64, Emit)>>>,
    /// The next entry of `emits[r][s]`.
    cursor: Vec<Vec<usize>>,
    /// Member `r`'s rows of series `s` read so far.
    seen: Vec<Vec<usize>>,
    /// Member `r`'s previous row of series `s`, with its time.
    prev: Vec<Vec<Option<(u64, crate::types::HistogramSnapshot)>>>,
    /// Member `r`'s previous row's overflow of series `s`.
    prev_overflow: Vec<Vec<Option<Overflow>>>,
    /// The per-bucket counts summed so far, by series.
    counts: Vec<BTreeMap<u32, u64>>,
    /// The overflow summed so far, by series, as the counts are: `None`
    /// until a member row of the series has one.
    overflows: Vec<Option<Overflow>>,
    /// The rows of the time being yielded, sorted by series.
    ready: VecDeque<HistogramRow>,
    /// Whether a member's second read was found to differ from its first.
    warned: Vec<bool>,
    /// The combined series and the metric, which a conflict names.
    series: Vec<Labels>,
    metric: String,
    /// The read's end: rows past it are read for the decisions only.
    end_ns: u64,
    /// Where conflicts go (S4): rows of one series two members of different
    /// sources hold at one time with different counts.
    conflicts: Arc<super::conflicts::Conflicts>,
}

/// The counts as a cumulative snapshot.
fn cumulative(counts: &BTreeMap<u32, u64>) -> crate::types::HistogramSnapshot {
    let mut running = 0u64;
    let mut snap = crate::types::HistogramSnapshot {
        index: Vec::with_capacity(counts.len()),
        count: Vec::with_capacity(counts.len()),
    };
    for (&idx, &c) in counts {
        running += c;
        snap.index.push(idx);
        snap.count.push(running);
    }
    snap
}

impl Combined {
    /// Act on the next member row, returning what it yields.
    fn step(&mut self, r: usize) -> Option<HistogramRow> {
        let row = self.streams[r].head.take().expect("chosen");
        self.streams[r].advance();
        let s = row.series_idx;
        let k = self.seen[r][s];
        self.seen[r][s] += 1;
        let prev_t = self.prev[r][s].as_ref().map(|(t, _)| *t);
        let mut emit = None;
        if let Some(&(at, t, e)) = self.emits[r]
            .get(s)
            .and_then(|e| e.get(self.cursor[r][s]))
            .filter(|(at, _, _)| *at == k)
        {
            self.cursor[r][s] += 1;
            let agrees = t == row.timestamp
                && match e {
                    Emit::End { prev } => prev_t == Some(prev),
                    Emit::Start { .. } => true,
                };
            if agrees {
                emit = Some(e);
            } else if !self.warned[r] {
                self.warned[r] = true;
                tracing::warn!(
                    "a process group member's histogram rows changed between the combine's \
                     two reads (row {at} at {} where {t} was read); its pairs from there are \
                     left out",
                    row.timestamp
                );
            }
        }
        let out = match emit {
            Some(Emit::Start { resumes }) => {
                self.overflows[s] =
                    super::histogram::add_overflow(self.overflows[s], None, row.overflow);
                Some(HistogramRow {
                    series_idx: s,
                    timestamp: row.timestamp,
                    snapshot: cumulative(&self.counts[s]),
                    resumes,
                    overflow: self.overflows[s],
                    scale: row.scale,
                })
            }
            Some(Emit::End { .. }) => {
                let counts = &mut self.counts[s];
                if let Some((_, prev)) = &self.prev[r][s] {
                    super::histogram::delta_walk(prev, &row.snapshot, |idx, d| {
                        *counts.entry(idx).or_insert(0) += d;
                    });
                    self.overflows[s] = super::histogram::add_overflow(
                        self.overflows[s],
                        self.prev_overflow[r][s],
                        row.overflow,
                    );
                }
                Some(HistogramRow {
                    series_idx: s,
                    timestamp: row.timestamp,
                    snapshot: cumulative(counts),
                    resumes: false,
                    overflow: self.overflows[s],
                    scale: row.scale,
                })
            }
            None => None,
        };
        self.prev_overflow[r][s] = row.overflow;
        self.prev[r][s] = Some((row.timestamp, row.snapshot));
        out
    }
}

impl Combined {
    /// Compare the rows at `t` of the members `stepped` read there, per
    /// series, across members of different sources.
    fn compare(&self, t: u64, stepped: &[usize]) {
        let mut members: Vec<usize> = stepped.to_vec();
        members.sort_unstable();
        members.dedup();
        for (i, &a) in members.iter().enumerate() {
            for &b in &members[i + 1..] {
                let (ma, mb) = (&self.streams[a].member, &self.streams[b].member);
                if ma.position == mb.position {
                    continue;
                }
                for s in 0..self.series.len() {
                    let (Some((ta, sa)), Some((tb, sb))) = (
                        self.prev[a].get(s).and_then(Option::as_ref),
                        self.prev[b].get(s).and_then(Option::as_ref),
                    ) else {
                        continue;
                    };
                    if *ta != t || *tb != t {
                        continue;
                    }
                    if sa.index != sb.index || sa.count != sb.count {
                        let mut series = self.series[s].inner.clone();
                        series.insert("__name__".to_string(), self.metric.clone());
                        self.conflicts
                            .add(series, &ma.source_name(), &mb.source_name(), t);
                    }
                }
            }
        }
    }
}

impl Iterator for Combined {
    type Item = HistogramRow;

    fn next(&mut self) -> Option<HistogramRow> {
        loop {
            if let Some(row) = self.ready.pop_front() {
                return Some(row);
            }
            // Every member row of the earliest time ahead, its yields sorted
            // by series: members list their series in their own order.
            let t = self
                .streams
                .iter()
                .filter_map(|m| m.head.as_ref().map(|h| h.timestamp))
                .min()?;
            let mut rows = Vec::new();
            let mut stepped = Vec::new();
            while let Some(r) = (0..self.streams.len()).find(|&r| {
                self.streams[r]
                    .head
                    .as_ref()
                    .is_some_and(|h| h.timestamp == t)
            }) {
                rows.extend(self.step(r));
                stepped.push(r);
            }
            // Members of different sources holding one series at `t` with
            // different counts: a conflict (S4). Each member's row at `t` is
            // its previous row now.
            if t <= self.end_ns {
                self.compare(t, &stepped);
            }
            rows.sort_by_key(|row| row.series_idx);
            self.ready.extend(rows);
        }
    }
}

/// The rows on each side of a read that a member's coverage needs (S3: the
/// medians of up to eight gaps on either side of a gap).
const CONTEXT_ROWS: usize = 9;

/// A member's source as a leaf reads it, or the source a group's histogram
/// reads go to when a scope's span clips it: its rows clipped to `[lo, hi]`, the
/// timestamps of every row it hands out recorded per series, and no batched
/// counter scan (whose rows it could not record), so the per-series path
/// answers.
pub(crate) struct Tap {
    inner: Arc<dyn DataSource>,
    /// What S3's context rows are read from (`context`): `inner`, or
    /// `inner` without `Recorded`, so rows read only to decide coverage are
    /// not compared for conflicts.
    context: Arc<dyn DataSource>,
    lo: u64,
    hi: u64,
    rows: Mutex<HashMap<Labels, Arc<Mutex<Vec<u64>>>>>,
}

impl Tap {
    pub(crate) fn new(inner: Arc<dyn DataSource>, lo: u64, hi: u64) -> Self {
        Self {
            context: Arc::clone(&inner),
            inner,
            lo,
            hi,
            rows: Mutex::new(HashMap::new()),
        }
    }

    /// Read S3's context rows from `context` instead of `inner`.
    pub(crate) fn with_context(mut self, context: Arc<dyn DataSource>) -> Self {
        self.context = context;
        self
    }

    fn sink(&self, labels: &Labels) -> Arc<Mutex<Vec<u64>>> {
        let mut rows = self.rows.lock().expect("not poisoned");
        Arc::clone(rows.entry(labels.clone()).or_default())
    }

    /// For each of `series` (and any other series the read finds), the
    /// timestamps of the nine rows nearest `at` on one side of it:
    /// before it when `before`, else after it. A read starting or ending at
    /// `at` does not return them, and S3's hole test needs the medians of
    /// up to eight gaps on each side of a gap, so without them a series
    /// looks as if its rows start at the read's start or end at its end.
    /// The window read is ten of the metric's own intervals, and `longest`
    /// when a series has fewer than nine rows in that (or the member's rows
    /// end first). The read decodes values as well as timestamps (the
    /// sources have no timestamp-only read per series); only the timestamps
    /// are kept.
    fn context(
        &self,
        counter: bool,
        name: &str,
        filter: &Labels,
        (at, before): (u64, bool),
        series: &[Labels],
        longest: u64,
    ) -> HashMap<Labels, Vec<u64>> {
        let mut out = HashMap::new();
        let Some((first, last)) = self.inner.time_range() else {
            return out;
        };
        let (first, last) = (first.max(self.lo), last.min(self.hi));
        let interval = if counter {
            self.inner.counter_interval(name)
        } else {
            self.inner.gauge_interval(name)
        };
        let mut span = ((interval * 1e9) as u64).max(1).saturating_mul(10);
        loop {
            let (from, to) = if before {
                (at.saturating_sub(span).max(first), at.saturating_sub(1))
            } else {
                (at.saturating_add(1), at.saturating_add(span).min(last))
            };
            if from > to {
                return out;
            }
            let mut rows: HashMap<Labels, Vec<u64>> = HashMap::new();
            let read: Vec<(Labels, Vec<u64>)> = if counter {
                self.context
                    .counters(name, filter, from, to)
                    .map(|c| {
                        c.series
                            .into_iter()
                            .map(|c| (c.labels, c.timestamps))
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                self.context
                    .gauges(name, filter, from, to)
                    .map(|g| {
                        g.series
                            .into_iter()
                            .map(|g| (g.labels, g.timestamps))
                            .collect()
                    })
                    .unwrap_or_default()
            };
            for (labels, ts) in read {
                rows.entry(labels).or_default().extend(
                    ts.into_iter()
                        .filter(|&t| self.keeps(t) && t >= from && t <= to),
                );
            }
            let reached = if before { from <= first } else { to >= last } || span >= longest;
            let enough = |l: &Labels| rows.get(l).is_some_and(|r| r.len() >= CONTEXT_ROWS);
            if reached || series.iter().all(enough) {
                for (labels, mut ts) in rows {
                    ts.sort_unstable();
                    ts.dedup();
                    let keep = ts.len().min(CONTEXT_ROWS);
                    let kept = if before {
                        ts[ts.len() - keep..].to_vec()
                    } else {
                        ts[..keep].to_vec()
                    };
                    out.insert(labels, kept);
                }
                return out;
            }
            span = longest;
        }
    }

    /// [`context`](Self::context) on both sides of a read of `[start_ns,
    /// end_ns]`, recorded with the rows the read hands out.
    fn contexts(
        &self,
        counter: bool,
        name: &str,
        filter: &Labels,
        span: (u64, u64),
        series: &[Labels],
    ) {
        let (before, after) = self.context_rows(counter, name, filter, span, series);
        for (labels, ts) in before.into_iter().chain(after) {
            self.record(&labels, &ts);
        }
    }

    /// [`context`](Self::context) on both sides of a read of `[start_ns,
    /// end_ns]`: the rows before it and the rows after it, per series.
    pub(crate) fn context_rows(
        &self,
        counter: bool,
        name: &str,
        filter: &Labels,
        (start_ns, end_ns): (u64, u64),
        series: &[Labels],
    ) -> (HashMap<Labels, Vec<u64>>, HashMap<Labels, Vec<u64>>) {
        // A series with fewer than nine rows within 64 of the metric's
        // intervals of the read (it ended, or a long hole follows) is taken
        // as having none further.
        let interval = if counter {
            self.inner.counter_interval(name)
        } else {
            self.inner.gauge_interval(name)
        };
        let longest = ((interval * 1e9) as u64).max(1).saturating_mul(64);
        (
            self.context(counter, name, filter, (start_ns, true), series, longest),
            self.context(counter, name, filter, (end_ns, false), series, longest),
        )
    }

    fn record(&self, labels: &Labels, timestamps: &[u64]) {
        self.sink(labels)
            .lock()
            .expect("not poisoned")
            .extend_from_slice(timestamps);
    }

    fn keeps(&self, ts: u64) -> bool {
        self.lo <= ts && ts <= self.hi
    }

    /// Every row handed out, per series.
    pub(crate) fn take_rows(&self) -> HashMap<Labels, Vec<u64>> {
        let rows = std::mem::take(&mut *self.rows.lock().expect("not poisoned"));
        rows.into_iter()
            .map(|(labels, ts)| {
                let ts = std::mem::take(&mut *ts.lock().expect("not poisoned"));
                (labels, ts)
            })
            .collect()
    }

    fn clip_gauges(&self, mut gauges: Gauges) -> Gauges {
        for g in &mut gauges.series {
            if !g.timestamps.iter().all(|&t| self.keeps(t)) {
                let keep: Vec<bool> = g.timestamps.iter().map(|&t| self.keeps(t)).collect();
                retain_by(&keep, &mut g.timestamps);
                match &mut g.values {
                    crate::types::GaugeValues::Int(v) => retain_by(&keep, v),
                    crate::types::GaugeValues::Float(v) => retain_by(&keep, v),
                }
                if let Some(w) = &mut g.windows {
                    retain_by(&keep, w);
                }
            }
            self.record(&g.labels, &g.timestamps);
        }
        gauges
    }
}

/// Keep the elements of `v` whose `keep` is set.
fn retain_by<T>(keep: &[bool], v: &mut Vec<T>) {
    let mut k = keep.iter();
    v.retain(|_| *k.next().unwrap_or(&false));
}

/// A scan's chunk reader that records, per matched series, the stamp of
/// every row holding a value, as the batched rate path will read them.
struct RecordingChunks<'a> {
    inner: Box<dyn crate::scan::ChunkReader + 'a>,
    sinks: Vec<Arc<Mutex<Vec<u64>>>>,
}

impl crate::scan::ChunkReader for RecordingChunks<'_> {
    fn next_chunk(
        &mut self,
        n: usize,
    ) -> Result<Option<crate::scan::ScanChunk>, crate::scan::ScanError> {
        use arrow::array::Array;
        let Some(chunk) = self.inner.next_chunk(n)? else {
            return Ok(None);
        };
        let mut rows: Vec<Vec<u64>> = vec![Vec::new(); self.sinks.len()];
        for seg in &chunk.segments {
            let columns = &seg.columns;
            for (batch, series) in columns.batches.iter().zip(&seg.series) {
                let Some(ts) = columns.u64s(batch, columns.ts) else {
                    continue;
                };
                for (col, series) in seg.cols.iter().zip(series) {
                    let Some(values) =
                        crate::batch_rate::CounterColumn::of(columns, batch, col.values)
                    else {
                        continue;
                    };
                    let mut push = |r: usize, s: usize| {
                        if !ts.is_null(r) && values.get(r).is_some() {
                            if let Some(v) = rows.get_mut(s) {
                                v.push(ts.value(r));
                            }
                        }
                    };
                    match series {
                        crate::scan::RowSeries::One(s) => {
                            for r in 0..batch.num_rows() {
                                push(r, *s as usize);
                            }
                        }
                        crate::scan::RowSeries::PerRow(v) => {
                            for (r, s) in v.iter().enumerate() {
                                if *s != u32::MAX {
                                    push(r, *s as usize);
                                }
                            }
                        }
                    }
                }
            }
        }
        for (sink, mut r) in self.sinks.iter().zip(rows) {
            if !r.is_empty() {
                sink.lock().expect("not poisoned").append(&mut r);
            }
        }
        Ok(Some(chunk))
    }

    fn unread_start(&self) -> Option<u64> {
        self.inner.unread_start()
    }
}

impl DataSource for Tap {
    /// The source's scan, its rows recorded as they are read; `None` when
    /// clipped (to an epoch or a scope's span), since this wrapper does not
    /// drop a scan's rows outside its span, so the per-series path answers.
    /// The group's batched scan (`dispatch::scan_rates`) reads a clipped
    /// member's source directly and drops those rows (`UnionMember::rows`).
    fn counter_scan(
        &self,
        name: &str,
        filter: &Labels,
        start_ns: u64,
        end_ns: u64,
    ) -> Option<crate::scan::CounterScan<'_>> {
        if self.lo != 0 || self.hi != u64::MAX {
            return None;
        }
        let scan = self.inner.counter_scan(name, filter, start_ns, end_ns)?;
        let labels: Vec<Labels> = scan.series.iter().map(|s| s.labels.clone()).collect();
        self.contexts(true, name, filter, (start_ns, end_ns), &labels);
        let sinks: Vec<_> = scan.series.iter().map(|s| self.sink(&s.labels)).collect();
        let (series, reader) = scan.into_parts();
        Some(crate::scan::CounterScan::new(
            series,
            Box::new(RecordingChunks {
                inner: reader,
                sinks,
            }),
        ))
    }

    fn counters(
        &self,
        name: &str,
        filter: &Labels,
        start_ns: u64,
        end_ns: u64,
    ) -> Option<Counters> {
        let mut counters = self.inner.counters(name, filter, start_ns, end_ns)?;
        let labels: Vec<Labels> = counters.series.iter().map(|s| s.labels.clone()).collect();
        self.contexts(true, name, filter, (start_ns, end_ns), &labels);
        for c in &mut counters.series {
            if !c.timestamps.iter().all(|&t| self.keeps(t)) {
                let keep: Vec<bool> = c.timestamps.iter().map(|&t| self.keeps(t)).collect();
                retain_by(&keep, &mut c.timestamps);
                match &mut c.values {
                    crate::types::CounterValues::Int(v) => retain_by(&keep, v),
                    crate::types::CounterValues::Float(v) => retain_by(&keep, v),
                }
                if let Some(w) = &mut c.windows {
                    retain_by(&keep, w);
                }
            }
            self.record(&c.labels, &c.timestamps);
        }
        Some(counters)
    }

    fn counter_streams<'s>(
        &'s self,
        name: &str,
        filter: &Labels,
        start_ns: u64,
        end_ns: u64,
    ) -> Option<Vec<CounterStream<'s>>> {
        let streams = self.inner.counter_streams(name, filter, start_ns, end_ns)?;
        let labels: Vec<Labels> = streams.iter().map(|s| s.labels.clone()).collect();
        self.contexts(true, name, filter, (start_ns, end_ns), &labels);
        let (lo, hi) = (self.lo, self.hi);
        Some(
            streams
                .into_iter()
                .map(|s| {
                    let sink = self.sink(&s.labels);
                    CounterStream {
                        labels: s.labels,
                        windowed: s.windowed,
                        float: s.float,
                        interval: s.interval,
                        source: s.source,
                        samples: Box::new(
                            s.samples
                                .filter(move |x| lo <= x.ts && x.ts <= hi)
                                .inspect(move |x| sink.lock().expect("not poisoned").push(x.ts)),
                        ),
                    }
                })
                .collect(),
        )
    }

    fn gauges(&self, name: &str, filter: &Labels, start_ns: u64, end_ns: u64) -> Option<Gauges> {
        let gauges = self.inner.gauges(name, filter, start_ns, end_ns)?;
        let labels: Vec<Labels> = gauges.series.iter().map(|s| s.labels.clone()).collect();
        self.contexts(false, name, filter, (start_ns, end_ns), &labels);
        Some(self.clip_gauges(gauges))
    }

    fn gauge_parts(
        &self,
        name: &str,
        filter: &Labels,
        start_ns: u64,
        end_ns: u64,
        step_ns: u64,
    ) -> Option<Vec<(Gauges, f64)>> {
        let parts = self
            .inner
            .gauge_parts(name, filter, start_ns, end_ns, step_ns)?;
        let lookback = step_ns.max((self.inner.gauge_interval(name) * 1e9) as u64);
        let labels: Vec<Labels> = parts
            .iter()
            .flat_map(|(g, _)| g.series.iter().map(|s| s.labels.clone()))
            .collect();
        self.contexts(
            false,
            name,
            filter,
            (start_ns.saturating_sub(lookback), end_ns),
            &labels,
        );
        Some(
            parts
                .into_iter()
                .map(|(g, i)| (self.clip_gauges(g), i))
                .collect(),
        )
    }

    fn histogram_stream(
        &self,
        name: &str,
        filter: &Labels,
        start_ns: u64,
        end_ns: u64,
    ) -> Option<HistogramStream> {
        self.inner
            .histogram_stream(name, filter, start_ns.max(self.lo), end_ns.min(self.hi))
    }

    fn gauge_histogram_stream(
        &self,
        name: &str,
        filter: &Labels,
        start_ns: u64,
        end_ns: u64,
    ) -> Option<HistogramStream> {
        self.inner
            .gauge_histogram_stream(name, filter, start_ns.max(self.lo), end_ns.min(self.hi))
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
            .gauge_histogram_parts(name, filter, start_ns.max(self.lo), end_ns.min(self.hi))
    }
    fn gauge_histogram_names(&self) -> Vec<String> {
        self.inner.gauge_histogram_names()
    }
    fn gauge_histogram_labels(&self, name: &str) -> Vec<BTreeMap<String, String>> {
        self.inner.gauge_histogram_labels(name)
    }

    fn interval(&self) -> f64 {
        self.inner.interval()
    }
    fn counter_interval(&self, name: &str) -> f64 {
        self.inner.counter_interval(name)
    }
    fn gauge_interval(&self, name: &str) -> f64 {
        self.inner.gauge_interval(name)
    }
    fn histogram_interval(&self, name: &str) -> f64 {
        self.inner.histogram_interval(name)
    }
    fn time_range(&self) -> Option<(u64, u64)> {
        let (a, b) = self.inner.time_range()?;
        let (a, b) = (a.max(self.lo), b.min(self.hi));
        (a <= b).then_some((a, b))
    }
    fn counter_names(&self) -> Vec<String> {
        self.inner.counter_names()
    }
    fn gauge_names(&self) -> Vec<String> {
        self.inner.gauge_names()
    }
    fn histogram_names(&self) -> Vec<String> {
        self.inner.histogram_names()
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
        let mut ts = self.inner.sample_timestamps();
        ts.retain(|&t| self.keeps(t));
        ts
    }
    fn recording_label_keys(&self) -> Vec<String> {
        self.inner.recording_label_keys()
    }
}

/// A process group as one source, for what a query asks of the whole: its
/// names, label sets, intervals and span; and a histogram read, which
/// combines its members per series per span
/// ([`GroupSource::histogram_stream`]), or, for members of different bucket
/// configurations, reads the source covering the most of the read.
#[cfg_attr(not(feature = "archive"), allow(dead_code))]
pub(crate) struct GroupSource {
    /// One per source of the group, unclipped, in S3's rank order.
    sources: Vec<Arc<dyn DataSource>>,
    /// The group's members, one per source or per producer epoch of one,
    /// which a histogram read combines (S9).
    members: Vec<Member>,
    /// Where a histogram read's conflicts go (S4).
    conflicts: Arc<super::conflicts::Conflicts>,
}

#[cfg_attr(not(feature = "archive"), allow(dead_code))]
impl GroupSource {
    pub(crate) fn new(
        sources: Vec<Arc<dyn DataSource>>,
        members: Vec<Member>,
        conflicts: Arc<super::conflicts::Conflicts>,
    ) -> Self {
        Self {
            sources,
            members,
            conflicts,
        }
    }

    fn names(&self, of: impl Fn(&dyn DataSource) -> Vec<String>) -> Vec<String> {
        let names: std::collections::BTreeSet<String> =
            self.sources.iter().flat_map(|s| of(s.as_ref())).collect();
        names.into_iter().collect()
    }

    fn listing(
        &self,
        of: impl Fn(&dyn DataSource) -> Vec<BTreeMap<String, String>>,
    ) -> Vec<BTreeMap<String, String>> {
        let mut out: Vec<BTreeMap<String, String>> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for s in &self.sources {
            for set in of(s.as_ref()) {
                if seen.insert(set.clone()) {
                    out.push(set);
                }
            }
        }
        out
    }

    /// The finest source holding histogram `name`, else the first.
    fn finest_holding(&self, held: impl Fn(&dyn DataSource) -> bool) -> &dyn DataSource {
        self.sources
            .iter()
            .find(|s| held(s.as_ref()))
            .unwrap_or(&self.sources[0])
            .as_ref()
    }
}

impl DataSource for GroupSource {
    fn counters(
        &self,
        name: &str,
        filter: &Labels,
        start_ns: u64,
        end_ns: u64,
    ) -> Option<Counters> {
        self.finest_holding(|s| s.counter_names().iter().any(|n| n == name))
            .counters(name, filter, start_ns, end_ns)
    }
    fn counter_streams<'s>(
        &'s self,
        name: &str,
        filter: &Labels,
        start_ns: u64,
        end_ns: u64,
    ) -> Option<Vec<CounterStream<'s>>> {
        self.finest_holding(|s| s.counter_names().iter().any(|n| n == name))
            .counter_streams(name, filter, start_ns, end_ns)
    }
    fn resident_counter_streams(
        &self,
        name: &str,
        filter: &Labels,
        start_ns: u64,
        end_ns: u64,
    ) -> Option<Vec<CounterStream<'static>>> {
        self.finest_holding(|s| s.counter_names().iter().any(|n| n == name))
            .resident_counter_streams(name, filter, start_ns, end_ns)
    }
    fn gauges(&self, name: &str, filter: &Labels, start_ns: u64, end_ns: u64) -> Option<Gauges> {
        self.finest_holding(|s| s.gauge_names().iter().any(|n| n == name))
            .gauges(name, filter, start_ns, end_ns)
    }
    fn gauge_parts(
        &self,
        name: &str,
        filter: &Labels,
        start_ns: u64,
        end_ns: u64,
        step_ns: u64,
    ) -> Option<Vec<(Gauges, f64)>> {
        self.finest_holding(|s| s.gauge_names().iter().any(|n| n == name))
            .gauge_parts(name, filter, start_ns, end_ns, step_ns)
    }
    /// The members' rows combined per series per span (S9): each member
    /// read over its own span, and a row's delta from the member's previous
    /// row of the series taken where both rows are in one of the member's
    /// runs (S3) and the pair is not inside a run of a member ranked above
    /// it (finer, then S3's tie rule). Members are offered coarsest first and
    /// a pair overlapping one taken is not taken, so a coarse pair that
    /// straddles a finer run's edge is taken and the finer pairs it overlaps
    /// are not; a pair set aside for lying inside a finer run is offered
    /// again at the end and taken where nothing taken overlaps it. A
    /// junction between two members loses less than one interval of the
    /// coarser one; with three or more it can lose up to two intervals of a
    /// member whose pairs on both sides overlap pairs taken. Members are read
    /// three coarsest intervals past the read's end; where a read starts or
    /// ends can still move a junction near it with three or more members,
    /// or with holes within a member. No two deltas taken overlap in time,
    /// and none is between rows of two sources or across a restart. The
    /// deltas taken are summed per series
    /// into a cumulative stream, with a row marked
    /// [`resumes`](crate::histogram_stream::HistogramRow::resumes) before
    /// each change taken from another source's rows, which every histogram
    /// function reads as it reads one source's. Members of different bucket
    /// configurations are not combined: the stream is then the one source
    /// covering the most of the read.
    fn histogram_stream(
        &self,
        name: &str,
        filter: &Labels,
        start_ns: u64,
        end_ns: u64,
    ) -> Option<HistogramStream> {
        if let Some(combined) = combine_histograms(
            &self.members,
            name,
            filter,
            start_ns,
            end_ns,
            &self.conflicts,
        ) {
            return combined;
        }
        // The source holding the histogram whose span covers the most of
        // the read, ties to the finest, so the group counts once.
        let overlap = |s: &dyn DataSource| {
            s.time_range()
                .map_or(0, |(a, b)| b.min(end_ns).saturating_sub(a.max(start_ns)))
        };
        let mut best: Option<(&dyn DataSource, u64)> = None;
        for s in &self.sources {
            let s = s.as_ref();
            if !s.histogram_names().iter().any(|n| n == name) {
                continue;
            }
            let o = overlap(s);
            if best.is_none_or(|(_, b)| o > b) {
                best = Some((s, o));
            }
        }
        best.map_or(self.sources[0].as_ref(), |(s, _)| s)
            .histogram_stream(name, filter, start_ns, end_ns)
    }
    /// Every source's rows, merged: a series held by several sources is one
    /// series, and a gauge histogram is read as the latest row at each time
    /// (`super::gauge_histogram`), so the group counts once and no value
    /// is a difference between rows of two sources. A reader evaluates
    /// [`gauge_histogram_parts`](DataSource::gauge_histogram_parts), which
    /// holds each source's rows for that source's interval; this merged
    /// stream is for a caller that reads one stream.
    fn gauge_histogram_stream(
        &self,
        name: &str,
        filter: &Labels,
        start_ns: u64,
        end_ns: u64,
    ) -> Option<HistogramStream> {
        HistogramStream::merge(
            self.sources
                .iter()
                .filter_map(|s| s.gauge_histogram_stream(name, filter, start_ns, end_ns))
                .collect(),
        )
    }
    /// Every source's parts, each at its source's own interval: a series
    /// two sources hold is one series, answered at each time by the latest
    /// row of either that its own source still holds
    /// (`super::gauge_histogram`). So a fine source's row is not held past
    /// its own interval into a gap where a coarse source has no row, and a
    /// coarse source's rows reach every step after a fine one ends.
    fn gauge_histogram_parts(
        &self,
        name: &str,
        filter: &Labels,
        start_ns: u64,
        end_ns: u64,
    ) -> Option<Vec<(HistogramStream, f64)>> {
        let parts: Vec<(HistogramStream, f64)> = self
            .sources
            .iter()
            .filter_map(|s| s.gauge_histogram_parts(name, filter, start_ns, end_ns))
            .flatten()
            .collect();
        (!parts.is_empty()).then_some(parts)
    }
    /// The longest interval among the sources holding `name`: how far back
    /// a read of the group's parts starts.
    fn gauge_histogram_interval(&self, name: &str) -> f64 {
        self.sources
            .iter()
            .filter(|s| s.gauge_histogram_names().iter().any(|n| n == name))
            .map(|s| s.gauge_histogram_interval(name))
            .max_by(f64::total_cmp)
            .unwrap_or_else(|| self.interval())
    }
    fn gauge_histogram_names(&self) -> Vec<String> {
        self.names(|s| s.gauge_histogram_names())
    }
    fn gauge_histogram_labels(&self, name: &str) -> Vec<BTreeMap<String, String>> {
        self.listing(|s| s.gauge_histogram_labels(name))
    }
    fn interval(&self) -> f64 {
        self.sources
            .iter()
            .map(|s| s.interval())
            .fold(f64::INFINITY, f64::min)
    }
    fn counter_interval(&self, name: &str) -> f64 {
        self.finest_holding(|s| s.counter_names().iter().any(|n| n == name))
            .counter_interval(name)
    }
    fn gauge_interval(&self, name: &str) -> f64 {
        self.finest_holding(|s| s.gauge_names().iter().any(|n| n == name))
            .gauge_interval(name)
    }
    /// The longest interval of the sources holding histogram `name`, as
    /// `RecordingsSource` answers; `histogram_read_start` reads two of them
    /// back, so a coarse member's first pair is read
    /// ([`GroupSource::histogram_stream`] combines every member).
    fn histogram_interval(&self, name: &str) -> f64 {
        let longest = self
            .sources
            .iter()
            .filter(|s| s.histogram_names().iter().any(|n| n == name))
            .map(|s| s.histogram_interval(name))
            .fold(f64::NAN, f64::max);
        match longest.is_nan() {
            true => self.sources[0].histogram_interval(name),
            false => longest,
        }
    }
    fn time_range(&self) -> Option<(u64, u64)> {
        self.sources
            .iter()
            .filter_map(|s| s.time_range())
            .reduce(|(a0, a1), (b0, b1)| (a0.min(b0), a1.max(b1)))
    }
    fn counter_names(&self) -> Vec<String> {
        self.names(|s| s.counter_names())
    }
    fn gauge_names(&self) -> Vec<String> {
        self.names(|s| s.gauge_names())
    }
    fn histogram_names(&self) -> Vec<String> {
        self.names(|s| s.histogram_names())
    }
    fn counter_labels(&self, name: &str) -> Vec<BTreeMap<String, String>> {
        self.listing(|s| s.counter_labels(name))
    }
    fn gauge_labels(&self, name: &str) -> Vec<BTreeMap<String, String>> {
        self.listing(|s| s.gauge_labels(name))
    }
    fn histogram_labels(&self, name: &str) -> Vec<BTreeMap<String, String>> {
        self.listing(|s| s.histogram_labels(name))
    }
    fn duplicated_series(&self, name: &str) -> Vec<BTreeMap<String, String>> {
        self.listing(|s| s.duplicated_series(name))
    }
    fn metric_units(&self, name: &str) -> Vec<Option<String>> {
        metriken_storage::source::merge_units(self.sources.iter().map(|s| s.metric_units(name)))
    }
    fn file_metadata(&self) -> HashMap<String, String> {
        self.sources[0].file_metadata()
    }
    fn metadata_get(&self, key: &str) -> Option<String> {
        self.sources[0].metadata_get(key)
    }
    fn column_map(&self) -> HashMap<String, HashMap<Labels, String>> {
        self.sources[0].column_map()
    }
    fn recording_label_keys(&self) -> Vec<String> {
        self.names(|s| s.recording_label_keys())
    }
}

/// One member's rows of a counter, for [`counter_series`]: its producer
/// epoch (`None` for a source with none), its counter interval in
/// nanoseconds (`I`, which decides a hole), whether its streams of one
/// label set are one series' rows (a member of a process group, whose
/// tables are read together) or each a series of its own (a source read
/// alone, whose streams of one label set may be the slices of a
/// recording), and its streams' samples in time order.
pub(crate) struct CounterRows {
    pub epoch: Option<String>,
    pub interval_ns: u64,
    pub merge: bool,
    pub series: Vec<(Labels, Option<u64>, Vec<crate::types::CounterSample>)>,
}

/// Why [`counter_series`] refuses a set of members.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CounterSeriesError {
    /// Two series of one label set from one source with no producer epoch
    /// overlap in time: two files of one recording's slices cannot overlap,
    /// so these are two counters given one label set.
    Overlap(Labels),
}

/// One member's rows of one series, as [`counter_series`] reads them.
struct Track {
    epoch: Option<String>,
    /// The index of the member the track is of.
    member: usize,
    /// The member's counter interval, in nanoseconds.
    interval_ns: u64,
    ts: Vec<u64>,
    raw: Vec<crate::types::CounterValue>,
    /// The track's runs without a hole ([`Track::no_hole`]): where its rows
    /// answer by themselves.
    runs: Vec<(u64, u64)>,
}

impl Track {
    fn new(
        (epoch, member, interval_ns): (Option<String>, usize, u64),
        samples: Vec<(u64, CounterValue)>,
    ) -> Self {
        let mut ts: Vec<u64> = Vec::with_capacity(samples.len());
        let mut raw = Vec::with_capacity(samples.len());
        for (t, v) in samples {
            if ts.last().is_some_and(|p| t <= *p) {
                continue;
            }
            ts.push(t);
            raw.push(v);
        }
        let mut track = Self {
            epoch,
            member,
            interval_ns,
            ts,
            raw,
            runs: Vec::new(),
        };
        let mut runs: Vec<(u64, u64)> = Vec::new();
        for (i, &t) in track.ts.iter().enumerate() {
            match runs.last_mut() {
                Some(last) if track.no_hole(i - 1) => last.1 = t,
                _ => runs.push((t, t)),
            }
        }
        track.runs = runs;
        track
    }

    /// The longest step between two rows of the track that is no hole:
    /// twice its member's interval.
    fn no_hole_ns(&self) -> u64 {
        self.interval_ns.saturating_mul(2)
    }

    /// Whether the gap from row `i` to the next is no hole: at most twice
    /// the member's interval.
    fn no_hole(&self, i: usize) -> bool {
        self.ts[i + 1] - self.ts[i] <= self.no_hole_ns()
    }
}

/// One series of a counter as [`counter_series`] takes it from a process
/// group's members: its rows, and between each two the increase so far.
#[derive(Debug, Clone, Default)]
pub(crate) struct CounterSeries {
    ts: Vec<u64>,
    /// Each row's value as stored.
    raw: Vec<f64>,
    /// Per row, whether the series' data runs on to the next row: the two
    /// are no gap apart ([`counter_series`]).
    joined: Vec<bool>,
    /// Per row, whether the next row is a hole apart (S3) but no gap: the
    /// values between them are interpolated.
    hole: Vec<bool>,
    /// The series' own increase so far at each row.
    cum: Vec<f64>,
}

impl CounterSeries {
    /// The index of the last row at or before `t`.
    fn at_or_before(&self, t: u64) -> Option<usize> {
        self.ts.partition_point(|r| *r <= t).checked_sub(1)
    }

    /// The value as stored at `t`, and whether it is interpolated: a row's
    /// at it, else, where the data runs on from the last row before it to
    /// the next, the last row's value, or across a hole the value
    /// interpolated between the two (interpolated); `None` before the first
    /// row, after the last, and in a gap.
    pub(crate) fn raw_at(&self, t: u64) -> Option<(f64, bool)> {
        let k = self.at_or_before(t)?;
        if self.ts[k] == t {
            return Some((self.raw[k], false));
        }
        if !self.joined[k] {
            return None;
        }
        if !self.hole[k] {
            return Some((self.raw[k], false));
        }
        let frac = (t - self.ts[k]) as f64 / (self.ts[k + 1] - self.ts[k]) as f64;
        Some((self.raw[k] + (self.raw[k + 1] - self.raw[k]) * frac, true))
    }

    /// The time of the first row after `t`, if any.
    pub(crate) fn row_after(&self, t: u64) -> Option<u64> {
        self.ts.get(self.ts.partition_point(|r| *r <= t)).copied()
    }

    /// The series' own increase so far at `t`: 0 up to its first row,
    /// interpolated between two rows the data runs on between, flat across a
    /// gap and after the last row.
    pub(crate) fn increase_at(&self, t: u64) -> f64 {
        let Some(k) = self.at_or_before(t) else {
            return 0.0;
        };
        match self.ts.get(k + 1) {
            Some(&next) if self.joined[k] && self.cum[k + 1] > self.cum[k] => {
                let frac = (t - self.ts[k]) as f64 / (next - self.ts[k]) as f64;
                self.cum[k] + (self.cum[k + 1] - self.cum[k]) * frac
            }
            _ => self.cum[k],
        }
    }
}

/// A counter's series over the members of one process group in rank order
/// (finest first, then the tie rule; a source that forms no group is one
/// member), each with its own increase so far ([`CounterSeries`]).
///
/// Each decision is local, made from rows a bounded time apart, so a
/// series reads the same over any window that holds those rows:
///
/// - Two consecutive rows of a member are **no hole** apart when they are
///   at most twice its interval `I` apart; its runs are its rows joined
///   that way. Between two members (a hand-over), the larger `I` counts.
/// - The members' rows of a series are taken in rank order: each member's
///   rows outside the runs of the members before it. So copies of one
///   process count once, and a series runs on where one copy stops and
///   another goes on.
/// - Two consecutive rows taken, at `a` and `b`, are **joined** (the
///   series' data runs on between them) when they are no hole apart, or
///   `b − a` is at most `join_ns`. Joined rows across a hole give
///   interpolated values. Rows not joined give no value between them and
///   add nothing.
///
/// Where the data runs on, the series rises by the counter's increase
/// between the rows (`counter_increase`, a decrease a reset) within one
/// member. Between rows of two members, a member whose own two rows either
/// side of the seam are no hole apart (or, failing one, at most `join_ns`
/// apart), the first such in rank order, gives the increase across it,
/// pro-rated to the seam; otherwise the series rises by the forward
/// difference of the two values, at least 0, between members of one
/// producer epoch (copies of one process, as `group_increase` adds it), by
/// the `counter_increase` between two series of one member with no epoch
/// (the slices of a recording a reader is given as files), and by nothing
/// otherwise: across a producer restart, and between two sources with no
/// epoch. Across rows not joined it rises by nothing.
///
/// A decision about a pair needs the members' rows within `join_ns` or
/// twice the largest `I`, whichever is longer, of the pair, and those
/// within twice the largest `I` of them that say whether a row is taken;
/// [`counter_reach`] gives the sum, which a caller reads past the times it
/// asks about.
///
/// Refused ([`CounterSeriesError::Overlap`]) where two series of one label
/// set from one source with no epoch overlap in time, past sharing a row,
/// among their rows at or before `until_ns` (the query's end: rows past it
/// are read only to look ahead).
pub(crate) fn counter_series(
    members: Vec<CounterRows>,
    join_ns: u64,
    until_ns: u64,
) -> Result<Vec<(Labels, CounterSeries)>, CounterSeriesError> {
    let mut order: Vec<Labels> = Vec::new();
    let mut tracks: HashMap<LabelKey, Vec<Track>> = HashMap::new();
    for (k, m) in members.into_iter().enumerate() {
        let mut add = |labels: Labels, iv: Option<u64>, samples: Vec<(u64, CounterValue)>| {
            let track = Track::new((m.epoch.clone(), k, iv.unwrap_or(m.interval_ns)), samples);
            if track.ts.is_empty() {
                return;
            }
            let key = LabelKey(labels);
            match tracks.get_mut(&key) {
                Some(v) => v.push(track),
                None => {
                    order.push(key.0.clone());
                    tracks.insert(key, vec![track]);
                }
            }
        };
        let samples = |s: Vec<crate::types::CounterSample>| s.into_iter().map(|x| (x.ts, x.value));
        if m.merge {
            // A member's streams of one label set are one series' rows,
            // judged by the longest of their intervals.
            type Merged = (Labels, Option<u64>, Vec<(u64, CounterValue)>);
            let mut by: Vec<Merged> = Vec::new();
            let mut index: HashMap<LabelKey, usize> = HashMap::new();
            for (labels, iv, s) in m.series {
                let key = LabelKey(labels);
                match index.get(&key) {
                    Some(&n) => {
                        by[n].1 = by[n].1.max(iv);
                        by[n].2.extend(samples(s));
                    }
                    None => {
                        by.push((key.0.clone(), iv, samples(s).collect()));
                        index.insert(key, by.len() - 1);
                    }
                }
            }
            for (labels, iv, mut rows) in by {
                rows.sort_by_key(|r| r.0);
                add(labels, iv, rows);
            }
        } else {
            for (labels, iv, s) in m.series {
                add(labels, iv, samples(s).collect());
            }
        }
    }
    order
        .into_iter()
        .map(|labels| {
            let key = LabelKey(labels);
            let mut tracks = tracks.remove(&key).expect("listed");
            // A member's slices with no epoch in the order of their first
            // rows (tracks are in member order already), so that where a
            // later slice is given first and overlaps an earlier one only
            // past `until_ns`, the earlier one's rows are read up to it.
            tracks.sort_by_key(|t| (t.member, t.epoch.is_none().then(|| t.ts[0])));
            let labels = key.0;
            if overlapping_slices(&tracks, until_ns) {
                return Err(CounterSeriesError::Overlap(labels));
            }
            Ok((labels, take_series(&tracks, join_ns)))
        })
        .collect()
}

/// How far past the times it asks about a caller of [`counter_series`]
/// reads, for members whose largest interval is `max_interval_ns`: a pair
/// of rows that is joined is at most `max(join_ns, 2 × I)` apart, so the
/// rows either side of a time and a member's rows spanning the seam
/// between them lie within that of it; whether a row there is taken
/// depends on the rows of the members before it within `2 × I` of it.
pub(crate) fn counter_reach(join_ns: u64, max_interval_ns: u64) -> u64 {
    let no_hole = max_interval_ns.saturating_mul(2);
    join_ns.max(no_hole).saturating_add(no_hole)
}

/// Whether two of one series' tracks of one member with no epoch (the
/// slices of a recording, as a source read alone gives them) overlap in
/// time beyond sharing a row, among their rows at or before `until_ns`.
fn overlapping_slices(tracks: &[Track], until_ns: u64) -> bool {
    let mut spans: Vec<(usize, u64, u64)> = tracks
        .iter()
        .filter(|t| t.epoch.is_none())
        .filter_map(|t| {
            let k = t.ts.partition_point(|ts| *ts <= until_ns);
            (k > 0).then(|| (t.member, t.ts[0], t.ts[k - 1]))
        })
        .collect();
    spans.sort_unstable();
    spans
        .windows(2)
        .any(|w| w[0].0 == w[1].0 && w[1].1 < w[0].2)
}

#[cfg(test)]
thread_local! {
    /// Comparisons of two label sets in [`counter_series`]' maps, and
    /// spans tested by [`in_spans`], on this thread: the tests that guard
    /// against a scan count its work rather than time it.
    static LABEL_COMPARISONS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static SPANS_TESTED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// A label set as a key of [`counter_series`]' maps, whose comparisons a
/// test counts.
struct LabelKey(Labels);

impl std::hash::Hash for LabelKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

impl PartialEq for LabelKey {
    fn eq(&self, other: &Self) -> bool {
        #[cfg(test)]
        LABEL_COMPARISONS.with(|n| n.set(n.get() + 1));
        self.0 == other.0
    }
}

impl Eq for LabelKey {}

/// Whether span `s` ends before `t`, which a test counts.
fn ends_before(s: &(u64, u64), t: u64) -> bool {
    #[cfg(test)]
    SPANS_TESTED.with(|n| n.set(n.get() + 1));
    s.1 < t
}

/// Whether `t` is in one of `spans` (sorted, disjoint, both ends included).
fn in_spans(spans: &[(u64, u64)], t: u64) -> bool {
    let k = spans.partition_point(|s| ends_before(s, t));
    spans.get(k).is_some_and(|s| s.0 <= t)
}

/// The union of two lists of sorted, disjoint spans, sorted and disjoint.
fn union_spans(a: &[(u64, u64)], b: &[(u64, u64)]) -> Vec<(u64, u64)> {
    let mut out: Vec<(u64, u64)> = Vec::with_capacity(a.len() + b.len());
    let (mut i, mut j) = (0, 0);
    while i < a.len() || j < b.len() {
        let next = match (a.get(i), b.get(j)) {
            (Some(x), Some(y)) if x.0 <= y.0 => {
                i += 1;
                *x
            }
            (Some(x), None) => {
                i += 1;
                *x
            }
            (_, Some(y)) => {
                j += 1;
                *y
            }
            (None, None) => unreachable!(),
        };
        match out.last_mut() {
            Some(last) if next.0 <= last.1 => last.1 = last.1.max(next.1),
            _ => out.push(next),
        }
    }
    out
}

/// [`counter_series`] for one series' tracks, in rank order.
fn take_series(tracks: &[Track], join_ns: u64) -> CounterSeries {
    // The rows taken, as (time, track, row), and the runs of the tracks
    // taken so far.
    let mut taken: Vec<(u64, usize, usize)> = Vec::new();
    let mut covered: Vec<(u64, u64)> = Vec::new();
    for (k, track) in tracks.iter().enumerate() {
        let before = taken.len();
        taken.extend(
            track
                .ts
                .iter()
                .enumerate()
                .filter(|(_, t)| !in_spans(&covered, **t))
                .map(|(i, t)| (*t, k, i)),
        );
        if before > 0 && taken.len() > before {
            // Only rows outside the earlier runs were taken, so no two
            // rows share a time.
            taken.sort_unstable_by_key(|r| r.0);
        }
        covered = union_spans(&covered, &track.runs);
    }
    let mut out = CounterSeries {
        ts: Vec::with_capacity(taken.len()),
        raw: Vec::with_capacity(taken.len()),
        joined: Vec::with_capacity(taken.len()),
        hole: Vec::with_capacity(taken.len()),
        cum: Vec::with_capacity(taken.len()),
    };
    let mut sum = 0.0;
    for (n, &(t, k, i)) in taken.iter().enumerate() {
        if let Some(&(a, j, p)) = n.checked_sub(1).map(|m| &taken[m]) {
            let (from, to) = (&tracks[j], &tracks[k]);
            // Two rows of one track taken one after the other are
            // consecutive rows of it: a row of it between them would lie in
            // an earlier track's run, whose first row is taken, or hidden by
            // a still earlier one, down to the first track, whose rows are
            // all taken.
            let (no_hole, rise) = if j == k && from.no_hole(p) {
                (true, super::rate::counter_increase(from.raw[p], to.raw[i]))
            } else if let Some((tr, q, no_hole)) = spanning(tracks, (a, t), join_ns) {
                // A member whose own rows span the seam gives the increase
                // across it, so copies that disagree add nothing there.
                let tr = &tracks[tr];
                let inc = super::rate::counter_increase(tr.raw[q], tr.raw[q + 1]);
                let span = (tr.ts[q + 1] - tr.ts[q]) as f64;
                (no_hole, inc * (t - a) as f64 / span)
            } else {
                let no_hole = t - a <= from.no_hole_ns().max(to.no_hole_ns());
                let rise = match (&from.epoch, &to.epoch) {
                    _ if j == k => super::rate::counter_increase(from.raw[p], to.raw[i]),
                    (Some(x), Some(y)) if x == y => forward(from.raw[p], to.raw[i]),
                    (None, None) if from.member == to.member => {
                        super::rate::counter_increase(from.raw[p], to.raw[i])
                    }
                    _ => 0.0,
                };
                (no_hole, rise)
            };
            let joined = no_hole || t - a <= join_ns;
            out.joined.push(joined);
            out.hole.push(!no_hole);
            if joined {
                sum += rise;
            }
        }
        out.ts.push(t);
        out.raw.push(tracks[k].raw[i].as_f64());
        out.cum.push(sum);
    }
    out.joined.push(false);
    out.hole.push(false);
    out
}

/// Of all the tracks, the first in rank order whose own two consecutive
/// rows either side of a seam from `a` to `t` (the first at or before `a`,
/// the second at or after `t`) are no hole apart, else the first whose are
/// no more than `join_ns` apart: the track, the first of the two rows, and
/// whether they are no hole apart.
fn spanning(tracks: &[Track], (a, t): (u64, u64), join_ns: u64) -> Option<(usize, usize, bool)> {
    let mut joined = None;
    for (tr, track) in tracks.iter().enumerate() {
        let Some(q) = track.ts.partition_point(|r| *r <= a).checked_sub(1) else {
            continue;
        };
        let Some(&next) = track.ts.get(q + 1) else {
            continue;
        };
        if next < t {
            continue;
        }
        if track.no_hole(q) {
            return Some((tr, q, true));
        }
        if joined.is_none() && next - track.ts[q] <= join_ns {
            joined = Some((tr, q, false));
        }
    }
    joined
}

/// The forward difference from `p` to `c`, at least 0: exact between two
/// integers.
fn forward(p: CounterValue, c: CounterValue) -> f64 {
    match (p, c) {
        (CounterValue::Int(p), CounterValue::Int(c)) => c.saturating_sub(p) as f64,
        (p, c) => (c.as_f64() - p.as_f64()).max(0.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: u64 = 1_000_000_000;

    /// The combine as first written, holding every member row: the oracle
    /// the streaming [`combine_histograms`] is checked against.
    fn combine_histograms_materialized(
        members: &[Member],
        name: &str,
        filter: &Labels,
        start_ns: u64,
        end_ns: u64,
    ) -> Option<Option<HistogramStream>> {
        // The members holding the histogram, in S3's rank: finest histogram
        // interval first, then the tie rule, then the epoch's start.
        let mut ranked: Vec<(u64, &Member)> = members
            .iter()
            .filter(|m| m.source.histogram_names().iter().any(|n| n == name))
            .map(|m| ((m.source.histogram_interval(name) * 1e9) as u64, m))
            .collect();
        ranked.sort_by(|(ia, a), (ib, b)| {
            ia.cmp(ib).then_with(|| a.cmp_ties(b)).then(a.lo.cmp(&b.lo))
        });
        // Each member's rows, by series, read three coarsest intervals past
        // the read's end, so a member's run seldom seems to end at it: a pair
        // ending past `end_ns` decides which pairs before it are taken and is
        // then left out.
        let past = end_ns.saturating_add(
            ranked
                .iter()
                .map(|(i, _)| *i)
                .max()
                .unwrap_or(0)
                .saturating_mul(3),
        );
        let mut config = None;
        // The members' rows' scale, NaN when two differ, which a histogram
        // function refuses.
        let mut scale: Option<f64> = None;
        let mut series: Vec<Labels> = Vec::new();
        let mut index: HashMap<Labels, usize> = HashMap::new();
        let mut rows: Vec<Vec<Vec<(u64, crate::types::HistogramSnapshot)>>> = Vec::new();
        for (_, m) in &ranked {
            let (lo, hi) = (start_ns.max(m.lo), past.min(m.hi));
            let mut by_series: Vec<Vec<(u64, crate::types::HistogramSnapshot)>> = Vec::new();
            if lo <= hi {
                if let Some(stream) = m.source.histogram_stream(name, filter, lo, hi) {
                    match config {
                        None => config = Some(stream.meta.config),
                        Some(c) if c != stream.meta.config => return None,
                        Some(_) => {}
                    }
                    let local: Vec<usize> = stream
                        .meta
                        .series
                        .iter()
                        .map(|l| {
                            *index.entry(l.clone()).or_insert_with(|| {
                                series.push(l.clone());
                                series.len() - 1
                            })
                        })
                        .collect();
                    for row in stream.rows {
                        if row.timestamp < m.lo || row.timestamp > m.hi {
                            continue;
                        }
                        scale = match scale {
                            Some(have) if have != row.scale => Some(f64::NAN),
                            Some(have) => Some(have),
                            None => Some(row.scale),
                        };
                        let s = local[row.series_idx];
                        if by_series.len() <= s {
                            by_series.resize_with(s + 1, Vec::new);
                        }
                        by_series[s].push((row.timestamp, row.snapshot));
                    }
                }
            }
            rows.push(by_series);
        }
        let Some(config) = config else {
            return Some(None);
        };
        let mut out: Vec<HistogramRow> = Vec::new();
        for s in 0..series.len() {
            let of = |r: usize| rows[r].get(s).map(Vec::as_slice).unwrap_or(&[]);
            let member_runs: Vec<Vec<(u64, u64)>> = (0..rows.len())
                .map(|r| runs(&of(r).iter().map(|(t, _)| *t).collect::<Vec<_>>()))
                .collect();
            // The pairs taken, `(prev, t, member, row)`, keyed by `t`; they never
            // overlap, and none taken is later removed. Members are offered
            // coarsest first: a pair inside a run of a member ranked above it is
            // set aside, and a pair overlapping one taken already is not taken,
            // so a coarse pair that straddles a finer run's first or last row is
            // taken and the finer pairs it overlaps are not. The pairs set aside
            // are offered again after every member, and those overlapping
            // nothing taken are taken: where a finer run is too short for its
            // pairs to fit between the straddling pairs, the coarse pair inside
            // it covers that time. A junction between two members loses less
            // than one interval of the coarser one; with three or more it can
            // lose up to two intervals of a member whose pairs on both sides
            // overlap pairs taken.
            let mut taken: BTreeMap<u64, (u64, usize, usize)> = BTreeMap::new();
            let mut aside: Vec<(u64, u64, usize, usize)> = Vec::new();
            let overlaps = |taken: &BTreeMap<u64, (u64, usize, usize)>, p: u64, t: u64| {
                taken
                    .range(p.saturating_add(1)..)
                    .next()
                    .is_some_and(|(_, &(tp, _, _))| tp < t)
            };
            for r in (0..rows.len()).rev() {
                let own = &member_runs[r];
                for (k, pair) in of(r).windows(2).enumerate() {
                    let (p, t) = (pair[0].0, pair[1].0);
                    let i = own.partition_point(|run| run.0 <= t);
                    let in_run = i
                        .checked_sub(1)
                        .is_some_and(|i| own[i].0 <= p && t <= own[i].1);
                    if !in_run {
                        continue;
                    }
                    let inside = member_runs[..r]
                        .iter()
                        .any(|runs| runs.iter().any(|&(f, l)| f <= p && t <= l));
                    if inside {
                        aside.push((p, t, r, k + 1));
                        continue;
                    }
                    if !overlaps(&taken, p, t) {
                        taken.insert(t, (p, r, k + 1));
                    }
                }
            }
            for (p, t, r, k) in aside {
                if !overlaps(&taken, p, t) {
                    taken.insert(t, (p, r, k));
                }
            }
            let taken: Vec<(u64, u64, usize, usize)> = taken
                .into_iter()
                .take_while(|(t, _)| *t <= end_ns)
                .map(|(t, (p, r, k))| (p, t, r, k))
                .collect();
            // The running per-bucket counts, emitted as a cumulative snapshot
            // at the start of each taken pair (unless the previous one ended
            // there) and at its end.
            let mut counts: BTreeMap<u32, u64> = BTreeMap::new();
            let snapshot = |counts: &BTreeMap<u32, u64>| {
                let mut running = 0u64;
                let mut snap = crate::types::HistogramSnapshot {
                    index: Vec::with_capacity(counts.len()),
                    count: Vec::with_capacity(counts.len()),
                };
                for (&idx, &c) in counts {
                    running += c;
                    snap.index.push(idx);
                    snap.count.push(running);
                }
                snap
            };
            let mut last: Option<u64> = None;
            for (p, t, r, k) in taken {
                if last != Some(p) {
                    out.push(HistogramRow {
                        series_idx: s,
                        timestamp: p,
                        snapshot: snapshot(&counts),
                        // A series' first row is not marked, as with one
                        // source's rows; a later start row resumes from another
                        // source's rows.
                        resumes: last.is_some(),
                        overflow: None,
                        scale: scale.unwrap_or(1.0),
                    });
                }
                let rs = of(r);
                crate::promql::streaming::histogram::delta_walk(
                    &rs[k - 1].1,
                    &rs[k].1,
                    |idx, d| {
                        *counts.entry(idx).or_insert(0) += d;
                    },
                );
                out.push(HistogramRow {
                    series_idx: s,
                    timestamp: t,
                    snapshot: snapshot(&counts),
                    resumes: false,
                    overflow: None,
                    scale: scale.unwrap_or(1.0),
                });
                last = Some(t);
            }
        }
        out.sort_by_key(|row| (row.timestamp, row.series_idx));
        Some(Some(HistogramStream {
            meta: HistogramStreamMeta { config, series },
            rows: Box::new(out.into_iter()),
        }))
    }

    /// A strided call over a process group reads the interval crossing the
    /// range's end in the read of the range: each member's read starts its
    /// cumulative counts afresh, so a read starting after the end has no
    /// row before it to take that interval's delta from. Over two copies of
    /// one series, rows every second 300 ms past it, a strided count at or
    /// before the end is the one a longer range gives, and a strided instant
    /// is the one source's alone.
    #[test]
    fn a_groups_strided_points_at_the_end_are_those_of_a_longer_range() {
        let cpu0: &[(&str, &str)] = &[("cpu", "0")];
        let rows: Vec<u64> = (1000..=2000).map(|s| s * S + 300_000_000).collect();
        let (a, b) = (
            histogram_source(1, &[(cpu0, rows.clone())]),
            histogram_source(1, &[(cpu0, rows.clone())]),
        );
        let members: Vec<Member> = [a.clone(), b.clone()]
            .into_iter()
            .enumerate()
            .map(|(m, source)| Member {
                raw: Arc::clone(&source),
                source,
                lo: 0,
                hi: u64::MAX,
                uuid: Some(format!("u{m}")),
                catalog_index: m,
                position: m,
                first_ns: u64::MAX,
                epoch: None,
            })
            .collect();
        let group = crate::promql::QueryEngine::new(Arc::new(GroupSource::new(
            vec![a, b],
            members,
            Default::default(),
        )));
        let one = crate::promql::QueryEngine::new(histogram_source(1, &[(cpu0, rows)]));
        let q = "histogram_count(h, 60)";
        let counts = |end: f64| {
            let crate::promql::QueryResult::Matrix { result, .. } =
                group.query_range(q, 1200.0, end, 1.0).unwrap()
            else {
                panic!("not a matrix");
            };
            result[0].values.clone()
        };
        for end in [1500.0, 1530.0, 1547.5, 1560.0] {
            let long: Vec<_> = counts(end + 300.0)
                .into_iter()
                .filter(|(t, _)| *t <= end)
                .collect();
            assert_eq!(counts(end), long, "to {end}");
        }
        let instant = |engine: &crate::promql::QueryEngine, t: f64| {
            let crate::promql::QueryResult::Vector { result, .. } =
                engine.query(q, Some(t)).unwrap()
            else {
                panic!("not a vector");
            };
            result[0].value.1
        };
        for t in [1500.0, 1530.0] {
            assert_eq!(instant(&group, t), instant(&one, t), "instant at {t}");
        }
    }

    /// A series of a test source: its labels and row times.
    type TestSeries<'a> = (&'a [(&'a str, &'a str)], Vec<u64>);

    /// A histogram source of `series` (each `(labels, rows)`), its counts
    /// at a row the cumulative observations up to that time: bucket 1 at
    /// one a second, bucket 3 at one every three seconds.
    fn histogram_source(interval_s: u64, series: &[TestSeries<'_>]) -> Arc<dyn DataSource> {
        let config = ::histogram::Config::new(2, 10).unwrap();
        let mut memory = crate::memory::Memory::new(interval_s * 1000);
        for (labels, rows) in series {
            let snapshots = rows
                .iter()
                .map(|&t| {
                    let (a, b) = (t / S, t / (3 * S));
                    crate::types::HistogramSnapshot {
                        index: vec![1, 3],
                        count: vec![a, a + b],
                    }
                })
                .collect();
            memory.push_histogram_series(
                "h",
                crate::types::Histogram {
                    labels: Labels::from(*labels),
                    config,
                    timestamps: rows.clone(),
                    snapshots,
                },
            );
        }
        Arc::new(memory)
    }

    type Rows = Vec<(Labels, u64, Vec<u32>, Vec<u64>, bool)>;

    fn collect(stream: Option<Option<HistogramStream>>) -> Option<Option<Rows>> {
        stream.map(|s| {
            s.map(|s| {
                let series = s.meta.series;
                s.rows
                    .map(|r| {
                        (
                            series[r.series_idx].clone(),
                            r.timestamp,
                            r.snapshot.index,
                            r.snapshot.count,
                            r.resumes,
                        )
                    })
                    .collect()
            })
        })
    }

    /// A xorshift generator: a value below `n`.
    fn generator(seed: u64) -> impl FnMut(u64) -> u64 {
        let mut state = seed;
        move |n: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % n
        }
    }

    /// A random group of two to four members: intervals of 1 to 10 s, phases
    /// on the millisecond or the second, spans and `[lo, hi]` at random,
    /// holes, a repeated row time, and one to three series listed in each
    /// member's own order.
    fn random_group(next: &mut impl FnMut(u64) -> u64) -> Vec<Member> {
        const CPUS: [&[(&str, &str)]; 3] = [&[("cpu", "0")], &[("cpu", "1")], &[("cpu", "2")]];
        let intervals = [1u64, 2, 3, 5, 9, 10];
        let count = 2 + next(3) as usize;
        let mut members = Vec::new();
        for m in 0..count {
            let interval = intervals[next(intervals.len() as u64) as usize];
            let phase = match next(2) {
                0 => next(interval * 1000) * 1_000_000,
                _ => next(interval) * S,
            };
            let begin = next(300) * S + phase;
            let len = 10 + next(400);
            let mut rows: Vec<u64> = (0..len).map(|k| begin + k * interval * S).collect();
            if next(3) == 0 && rows.len() > 20 {
                let at = 5 + next(rows.len() as u64 - 15) as usize;
                let gap = 3 + next(6) as usize;
                rows.drain(at..(at + gap).min(rows.len()));
            }
            if next(4) == 0 {
                let at = next(rows.len() as u64) as usize;
                rows.insert(at, rows[at]);
            }
            let mut order: Vec<usize> = vec![0, 1, 2];
            for i in (1..order.len()).rev() {
                order.swap(i, next(i as u64 + 1) as usize);
            }
            let keep = 1 + next(3) as usize;
            let series: Vec<TestSeries<'_>> = order[..keep]
                .iter()
                .map(|&c| (CPUS[c], rows.clone()))
                .collect();
            let (lo, hi) = match next(3) {
                0 => (begin + next(len / 2) * interval * S, u64::MAX),
                1 => (0, begin + (len / 2 + next(len / 2)) * interval * S),
                _ => (0, u64::MAX),
            };
            let source = histogram_source(interval, &series);
            members.push(Member {
                raw: Arc::clone(&source),
                source,
                lo,
                hi,
                uuid: Some(format!("u{}", next(1000))),
                catalog_index: m,
                position: m,
                first_ns: u64::MAX,
                epoch: None,
            });
        }
        members
    }

    /// The streaming combine yields the rows the materialized one does, row
    /// for row and in the same order, over random groups (`random_group`)
    /// and random read ranges.
    #[test]
    fn the_streaming_combine_matches_the_materialized_one() {
        let mut next = generator(0x9e37_79b9_7f4a_7c15);
        let mut compared = 0;
        for _ in 0..1000 {
            let members = random_group(&mut next);
            let start = next(500) * S;
            let end = start + (1 + next(400)) * S;
            let want = collect(combine_histograms_materialized(
                &members,
                "h",
                &Labels::default(),
                start,
                end,
            ));
            let got = collect(combine_histograms(
                &members,
                "h",
                &Labels::default(),
                start,
                end,
                &Default::default(),
            ));
            assert!(want == got, "start {start} end {end}");
            if matches!(want, Some(Some(ref rows)) if !rows.is_empty()) {
                compared += 1;
            }
        }
        assert!(compared > 700, "{compared} non-empty comparisons");
    }

    /// Two sources holding series `cpu=0` and `cpu=1` over 0 to 20 s, the
    /// second source's `cpu=1` row at 10 s edited, give one notice naming
    /// that series: every series of the members at a time is compared, not
    /// only the first.
    #[test]
    fn a_conflict_in_a_later_series_is_reported() {
        let cpu0: &[(&str, &str)] = &[("cpu", "0")];
        let cpu1: &[(&str, &str)] = &[("cpu", "1")];
        let rows: Vec<u64> = (0..=20).map(|s| s * S).collect();
        let plain = histogram_source(1, &[(cpu0, rows.clone()), (cpu1, rows.clone())]);
        let config = ::histogram::Config::new(2, 10).unwrap();
        let mut memory = crate::memory::Memory::new(1000);
        for (labels, edit) in [(cpu0, false), (cpu1, true)] {
            let snapshots = rows
                .iter()
                .map(|&t| {
                    let (a, b) = (t / S, t / (3 * S));
                    let a = a + u64::from(edit && t == 10 * S);
                    crate::types::HistogramSnapshot {
                        index: vec![1, 3],
                        count: vec![a, a + b],
                    }
                })
                .collect();
            memory.push_histogram_series(
                "h",
                crate::types::Histogram {
                    labels: Labels::from(labels),
                    config,
                    timestamps: rows.clone(),
                    snapshots,
                },
            );
        }
        let edited: Arc<dyn DataSource> = Arc::new(memory);
        let members: Vec<Member> = [plain, edited]
            .into_iter()
            .enumerate()
            .map(|(m, source)| Member {
                raw: Arc::clone(&source),
                source,
                lo: 0,
                hi: u64::MAX,
                uuid: Some(format!("u{m}")),
                catalog_index: m,
                position: m,
                first_ns: u64::MAX,
                epoch: None,
            })
            .collect();
        let conflicts = Arc::new(super::super::conflicts::Conflicts::default());
        let rows = collect(combine_histograms(
            &members,
            "h",
            &Labels::default(),
            0,
            20 * S,
            &conflicts,
        ));
        assert!(matches!(rows, Some(Some(ref r)) if !r.is_empty()));
        let notices = conflicts.notices();
        let [crate::Notice::Conflict {
            series,
            first,
            count,
            ..
        }] = notices.as_slice()
        else {
            panic!("{notices:?}");
        };
        assert_eq!(series.get("cpu").map(String::as_str), Some("1"));
        assert_eq!(series.get("__name__").map(String::as_str), Some("h"));
        assert_eq!((*first, *count), (10.0, 1));
    }

    /// A member whose histogram interval exceeds `u64::MAX / 3` nanoseconds
    /// is read to its end instead of overflowing the read's end, and the
    /// combine returns the rows the finer member alone gives.
    #[test]
    fn a_histogram_interval_past_a_third_of_u64_nanoseconds_reads_to_the_members_end() {
        let cpu0: &[(&str, &str)] = &[("cpu", "0")];
        let rows: Vec<u64> = (0..=20).map(|s| s * S).collect();
        let fine = histogram_source(1, &[(cpu0, rows.clone())]);
        let coarse = histogram_source(10_000_000_000, &[(cpu0, rows)]);
        let combine = |sources: Vec<Arc<dyn DataSource>>| {
            let members: Vec<Member> = sources
                .into_iter()
                .enumerate()
                .map(|(m, source)| Member {
                    raw: Arc::clone(&source),
                    source,
                    lo: 0,
                    hi: u64::MAX,
                    uuid: Some(format!("u{m}")),
                    catalog_index: m,
                    position: m,
                    first_ns: u64::MAX,
                    epoch: None,
                })
                .collect();
            let conflicts = Arc::new(super::super::conflicts::Conflicts::default());
            collect(combine_histograms(
                &members,
                "h",
                &Labels::default(),
                0,
                20 * S,
                &conflicts,
            ))
        };
        let alone = combine(vec![Arc::clone(&fine)]);
        assert!(matches!(alone, Some(Some(ref r)) if !r.is_empty()));
        assert_eq!(combine(vec![fine, coarse]), alone);
    }

    /// A member whose `cpu=1` rows end at 10 s while its `cpu=0` rows go on
    /// is not compared at 11 s on with its 10 s `cpu=1` row: a series is
    /// compared only where both members hold a row of it at the time.
    #[test]
    fn a_series_that_ended_is_not_compared() {
        let cpu0: &[(&str, &str)] = &[("cpu", "0")];
        let cpu1: &[(&str, &str)] = &[("cpu", "1")];
        let rows: Vec<u64> = (0..=20).map(|s| s * S).collect();
        let full = histogram_source(1, &[(cpu0, rows.clone()), (cpu1, rows.clone())]);
        let ended = histogram_source(1, &[(cpu0, rows.clone()), (cpu1, rows[..=10].to_vec())]);
        let members: Vec<Member> = [full, ended]
            .into_iter()
            .enumerate()
            .map(|(m, source)| Member {
                raw: Arc::clone(&source),
                source,
                lo: 0,
                hi: u64::MAX,
                uuid: Some(format!("u{m}")),
                catalog_index: m,
                position: m,
                first_ns: u64::MAX,
                epoch: None,
            })
            .collect();
        let conflicts = Arc::new(super::super::conflicts::Conflicts::default());
        let rows = collect(combine_histograms(
            &members,
            "h",
            &Labels::default(),
            0,
            20 * S,
            &conflicts,
        ));
        assert!(matches!(rows, Some(Some(ref r)) if !r.is_empty()));
        assert!(conflicts.notices().is_empty());
    }

    /// [`histogram_source`] with every series' rows at `scale`, as a
    /// recorded column's `scale` key gives them.
    fn scaled_source(
        interval_s: u64,
        series: &[TestSeries<'_>],
        scale: f64,
    ) -> Arc<dyn DataSource> {
        let source = histogram_source(interval_s, series);
        let mut memory = crate::memory::Memory::new(interval_s * 1000);
        for (labels, rows) in series {
            let labels = Labels::from(*labels);
            let Some(stream) = source.histogram_stream("h", &labels, 0, u64::MAX) else {
                continue;
            };
            let snapshots: Vec<crate::types::HistogramSnapshot> =
                stream.rows.map(|r| r.snapshot).collect();
            memory.push_histogram_series(
                "h",
                crate::types::Histogram {
                    labels: labels.clone(),
                    config: stream.meta.config,
                    timestamps: rows.clone(),
                    snapshots,
                },
            );
            memory.set_histogram_scale("h", labels, 0, scale);
        }
        Arc::new(memory)
    }

    /// Two members of one process group, a fine one to 10 s and a coarse
    /// one to 20 s, each at `scales[i]`.
    fn scaled_group(scales: [f64; 2]) -> Vec<Member> {
        let cpu0: &[(&str, &str)] = &[("cpu", "0")];
        // The fine member stops at 10 s, so the coarse one's rows answer
        // after it.
        let rows: Vec<u64> = (0..=10).map(|s| s * S).collect();
        let coarse: Vec<u64> = (0..=4).map(|s| s * 5 * S).collect();
        [
            scaled_source(1, &[(cpu0, rows)], scales[0]),
            scaled_source(5, &[(cpu0, coarse)], scales[1]),
        ]
        .into_iter()
        .enumerate()
        .map(|(m, source)| Member {
            raw: Arc::clone(&source),
            source,
            lo: 0,
            hi: u64::MAX,
            uuid: Some(format!("u{m}")),
            catalog_index: m,
            position: m,
            first_ns: u64::MAX,
            epoch: None,
        })
        .collect()
    }

    /// The p90 points of a combined stream, divided by its rows' scale as
    /// `histogram_quantiles` divides them, or the refusal.
    fn p90(stream: Option<Option<HistogramStream>>) -> Result<Vec<f64>, crate::QueryError> {
        use crate::promql::scale::{unscale_samples, Scales};
        use crate::promql::streaming::histogram::HistogramOps;
        let stream = stream.flatten().expect("a combined stream");
        let (stream, scales) = Scales::watch(stream);
        let mut samples = stream.quantiles(&[0.9], 0, 20 * S, None, "h");
        let scale = scales.scale("histogram_quantiles", "h")?;
        unscale_samples(&mut samples, scale);
        Ok(samples
            .into_iter()
            .flat_map(|m| m.values)
            .map(|(_, v)| v)
            .collect())
    }

    /// A process group's combined rows keep their members' scale, in the
    /// streaming combine and the materialized one: members stored ×1000
    /// read a thousandth of what the same members at scale 1 read.
    #[test]
    fn a_combined_histogram_reads_in_its_members_unit() {
        let read = |scales: [f64; 2], streaming: bool| {
            let members = scaled_group(scales);
            let stream = if streaming {
                combine_histograms(
                    &members,
                    "h",
                    &Labels::default(),
                    0,
                    20 * S,
                    &Default::default(),
                )
            } else {
                combine_histograms_materialized(&members, "h", &Labels::default(), 0, 20 * S)
            };
            p90(stream).unwrap()
        };
        for streaming in [true, false] {
            let unit = read([1.0, 1.0], streaming);
            let scaled = read([1000.0, 1000.0], streaming);
            assert!(
                !unit.is_empty() && unit.iter().all(|v| *v > 0.0),
                "{unit:?}"
            );
            let want: Vec<f64> = unit.iter().map(|v| v / 1000.0).collect();
            assert_eq!(scaled, want, "streaming {streaming}");
        }
    }

    /// A process group whose members are stored at two scales is refused
    /// when a function pools their rows, in either combine.
    #[test]
    fn a_combined_histogram_of_two_scales_is_refused() {
        let members = scaled_group([1000.0, 10.0]);
        for stream in [
            combine_histograms(
                &members,
                "h",
                &Labels::default(),
                0,
                20 * S,
                &Default::default(),
            ),
            combine_histograms_materialized(&members, "h", &Labels::default(), 0, 20 * S),
        ] {
            let err = p90(stream).expect_err("two scales").to_string();
            assert!(err.contains("different scales"), "{err}");
        }
    }

    /// A source whose second histogram read is another source's: rows the
    /// first read had are gone or new ones appear, as when a sealed segment
    /// is evicted between the combine's two reads.
    struct TwoReads {
        first: Arc<dyn DataSource>,
        second: Arc<dyn DataSource>,
        reads: std::sync::atomic::AtomicUsize,
    }

    impl DataSource for TwoReads {
        fn counters(&self, n: &str, f: &Labels, a: u64, b: u64) -> Option<Counters> {
            self.first.counters(n, f, a, b)
        }
        fn counter_streams<'s>(
            &'s self,
            n: &str,
            f: &Labels,
            a: u64,
            b: u64,
        ) -> Option<Vec<CounterStream<'s>>> {
            self.first.counter_streams(n, f, a, b)
        }
        fn gauges(&self, n: &str, f: &Labels, a: u64, b: u64) -> Option<Gauges> {
            self.first.gauges(n, f, a, b)
        }
        fn histogram_stream(&self, n: &str, f: &Labels, a: u64, b: u64) -> Option<HistogramStream> {
            match self
                .reads
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            {
                0 => self.first.histogram_stream(n, f, a, b),
                _ => self.second.histogram_stream(n, f, a, b),
            }
        }
        fn interval(&self) -> f64 {
            self.first.interval()
        }
        fn time_range(&self) -> Option<(u64, u64)> {
            self.first.time_range()
        }
        fn counter_names(&self) -> Vec<String> {
            self.first.counter_names()
        }
        fn gauge_names(&self) -> Vec<String> {
            self.first.gauge_names()
        }
        fn histogram_names(&self) -> Vec<String> {
            self.first.histogram_names()
        }
        fn counter_labels(&self, n: &str) -> Vec<BTreeMap<String, String>> {
            self.first.counter_labels(n)
        }
        fn gauge_labels(&self, n: &str) -> Vec<BTreeMap<String, String>> {
            self.first.gauge_labels(n)
        }
        fn histogram_labels(&self, n: &str) -> Vec<BTreeMap<String, String>> {
            self.first.histogram_labels(n)
        }
        fn column_map(&self) -> HashMap<String, HashMap<Labels, String>> {
            self.first.column_map()
        }
    }

    /// The combine of a 1 s member over 20 to 80 s and a 2 s member over 0
    /// to 100 s whose second read has `second` for rows (seconds): its rows
    /// stay in strict time order, none past the read's end, and no row's
    /// bucket-1 count grows by more than the seconds since the row before
    /// it (bucket 1 grows one a second, so a change added twice would).
    fn assert_no_change_twice(second: &[u64]) {
        let cpu0: &[(&str, &str)] = &[("cpu", "0")];
        let fine = histogram_source(1, &[(cpu0, (20..=80).map(|s| s * S).collect())]);
        let coarse: Arc<dyn DataSource> = Arc::new(TwoReads {
            first: histogram_source(2, &[(cpu0, (0..=50).map(|s| 2 * s * S).collect())]),
            second: histogram_source(2, &[(cpu0, second.iter().map(|s| s * S).collect())]),
            reads: std::sync::atomic::AtomicUsize::new(0),
        });
        let members: Vec<Member> = [fine, coarse]
            .into_iter()
            .enumerate()
            .map(|(m, source)| Member {
                raw: Arc::clone(&source),
                source,
                lo: 0,
                hi: u64::MAX,
                uuid: Some(format!("u{m}")),
                catalog_index: m,
                position: m,
                first_ns: u64::MAX,
                epoch: None,
            })
            .collect();
        let end = 90 * S;
        let rows = collect(combine_histograms(
            &members,
            "h",
            &Labels::default(),
            0,
            end,
            &Default::default(),
        ))
        .expect("combined")
        .expect("rows");
        assert!(!rows.is_empty());
        assert!(
            rows.windows(2).all(|w| w[0].1 < w[1].1),
            "{second:?}: {rows:?}"
        );
        assert!(rows.iter().all(|r| r.1 <= end), "{second:?}: {rows:?}");
        let bucket1 =
            |r: &(Labels, u64, Vec<u32>, Vec<u64>, bool)| r.3.first().copied().unwrap_or(0);
        assert!(
            rows.windows(2)
                .all(|w| (bucket1(&w[1]) - bucket1(&w[0])) * S <= w[1].1 - w[0].1),
            "{second:?}: {rows:?}"
        );
    }

    /// A member whose second read differs from its first adds no change
    /// twice: it loses its rows before 10 s (both checks catch it); only its
    /// 20 s row, ending a pair it was chosen for, so the row after 18 s is
    /// 22 s (the row-time check); or its 80 s row while gaining one at 3 s,
    /// so its rows line up again at 82 s with 78 s before it (the
    /// previous-row check).
    #[test]
    fn a_member_whose_second_read_differs_adds_no_change_twice() {
        let coarse: Vec<u64> = (0..=50).map(|s| 2 * s).collect();
        let without = |drop: &[u64]| -> Vec<u64> {
            coarse
                .iter()
                .copied()
                .filter(|t| !drop.contains(t))
                .collect()
        };
        assert_no_change_twice(&without(&[0, 2, 4, 6, 8]));
        assert_no_change_twice(&without(&[20]));
        let mut realigned = without(&[80]);
        realigned.push(3);
        realigned.sort_unstable();
        assert_no_change_twice(&realigned);
    }

    /// S3: a 5 s gap among 1 s rows is a hole (5 s against a 2 s threshold);
    /// a change of spacing is not, because the larger side's median counts.
    #[test]
    fn a_gap_is_a_hole_against_twice_the_larger_median() {
        let mut ts: Vec<u64> = (0..10).map(|i| i * S).collect();
        ts.extend((0..10).map(|i| 14 * S + i * S));
        assert_eq!(runs(&ts), vec![(0, 9 * S), (14 * S, 23 * S)]);

        // 100 ms rows, then 1 s rows: no hole at the change.
        let mut ts: Vec<u64> = (0..20).map(|i| i * S / 10).collect();
        ts.extend((1..10).map(|i| 19 * S / 10 + i * S));
        assert_eq!(runs(&ts).len(), 1);

        // One side only: three rows 1 s apart, then one 3 s later.
        assert_eq!(
            runs(&[0, S, 2 * S, 5 * S]),
            vec![(0, 2 * S), (5 * S, 5 * S)]
        );
        // Two rows: no gap to compare with.
        assert_eq!(runs(&[0, 9 * S]), vec![(0, 9 * S)]);
        assert!(runs(&[]).is_empty());
    }

    fn pt(t: u64, v: f64) -> Point {
        Point::at(t, v)
    }

    fn member(points: Vec<Point>, rows: Vec<u64>, interval_ns: u64) -> MemberSeries {
        let labels = Labels::default();
        MemberSeries::new(
            vec![(labels.clone(), points)],
            [(labels, rows)].into(),
            interval_ns,
        )
    }

    /// The finer member answers where its rows cover the window, the coarser
    /// elsewhere; a point is never taken from a member whose rows start
    /// inside the window while another covers it.
    #[test]
    fn the_finer_member_answers_where_it_covers_the_window() {
        let coarse_rows: Vec<u64> = (0..=60).map(|i| i * S).collect();
        let fine_rows: Vec<u64> = (200..=400).map(|i| i * S / 10).collect();
        let grid: Vec<u64> = (0..=60).map(|i| i * S).collect();
        let coarse = member(grid.iter().map(|&t| pt(t, 1.0)).collect(), coarse_rows, S);
        let fine = member(
            grid.iter()
                .filter(|&&t| (20 * S..=40 * S).contains(&t))
                .map(|&t| pt(t, 2.0))
                .collect(),
            fine_rows,
            S / 10,
        );
        let out = combine(vec![fine, coarse], &|_, _| 5 * S, false, false);
        let values: Vec<(u64, f64)> = out[0].1.iter().map(|p| (p.t / S, p.v)).collect();
        for (t, v) in values {
            let want = if (25..=40).contains(&t) { 2.0 } else { 1.0 };
            assert_eq!(v, want, "at {t} s");
        }
    }

    /// S5: where no member holds rows, there is no point, even where a
    /// member's own evaluation gave one.
    #[test]
    fn a_span_no_member_holds_has_no_point() {
        let rows: Vec<u64> = (0..10).chain(15..25).map(|i| i * S).collect();
        let grid: Vec<u64> = (0..25).map(|i| i * S).collect();
        let a = member(grid.iter().map(|&t| pt(t, 1.0)).collect(), rows.clone(), S);
        let b = member(grid.iter().map(|&t| pt(t, 1.0)).collect(), rows, S);
        let out = combine(vec![a, b], &|_, _| 0, false, false);
        let times: Vec<u64> = out[0].1.iter().map(|p| p.t / S).collect();
        assert_eq!(
            times,
            (0..=10).chain(15..25).collect::<Vec<_>>(),
            "11 to 14 s are in the hole (one interval past the last row is held)"
        );
    }
    /// A read past a member's last row takes another member's newer row at
    /// `t`, not the held value, and a range function also the same row with
    /// rows past `t`; inside the member's rows rank decides. For a range
    /// function the other member must cover the window: over 15 s, the
    /// second member (from 5 s) does not at 15 s, so the first answers.
    #[test]
    fn a_read_past_a_members_last_row_takes_a_newer_row() {
        let grid: Vec<u64> = (0..=20).map(|i| i * S).collect();
        let first_rows: Vec<u64> = (0..=10).step_by(5).map(|i| i * S).collect();
        let second_rows: Vec<u64> = (5..=20).step_by(5).map(|i| i * S).collect();
        // Each member's point at `t` holds its latest row's time.
        let held = |rows: &[u64], t: u64| rows.iter().rev().find(|&&r| r <= t).copied();
        let points = |rows: &[u64], v: f64| -> Vec<Point> {
            grid.iter()
                .filter_map(|&t| held(rows, t).filter(|&r| t - r <= 5 * S).map(|r| (t, r)))
                .map(|(t, r)| pt(t, v + (r / S) as f64))
                .collect()
        };
        let run = |window: u64, value_read: bool| -> Vec<(u64, f64)> {
            let first = member(points(&first_rows, 0.0), first_rows.clone(), 5 * S);
            let second = member(points(&second_rows, 100.0), second_rows.clone(), 5 * S);
            let out = combine(vec![first, second], &|_, _| window, false, value_read);
            out[0].1.iter().map(|p| (p.t / S, p.v)).collect()
        };
        let at = |out: &[(u64, f64)], t: u64| out.iter().find(|p| p.0 == t).map(|p| p.1);
        for (window, value_read) in [(5 * S, true), (5 * S, false), (15 * S, true)] {
            let out = run(window, value_read);
            // Inside the first member's rows it answers; at 11 to 14 s both
            // last rows are 10 s and the second has rows past `t`, so it
            // answers a range function (a rate interpolates to its next
            // row), while a read of the value keeps the first's by rank; at
            // 15 s only the second has a newer row.
            assert_eq!(at(&out, 10), Some(10.0));
            let shared = if value_read { 10.0 } else { 110.0 };
            assert_eq!(at(&out, 14), Some(shared), "{window} {value_read}");
            assert_eq!(at(&out, 15), Some(115.0), "{window} {value_read}");
            assert_eq!(at(&out, 20), Some(120.0));
        }
        // A range function over 15 s: the second member does not cover the
        // window at 15 s, so the first member's held window answers.
        assert_eq!(at(&run(15 * S, false), 15), Some(10.0));
    }

    /// The streaming track answers as the runs of all the rows do, at every
    /// time it calls ready, for rows with holes, cadence changes and
    /// duplicates, offered with rows before and after.
    #[test]
    fn a_row_track_answers_as_the_runs_of_every_row() {
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for _ in 0..300 {
            let mut ts: Vec<u64> = Vec::new();
            let mut t = next(5) * S;
            let mut every = [S / 4, S, 2 * S, 5 * S][next(4) as usize];
            for _ in 0..(5 + next(120)) {
                ts.push(t);
                if next(15) == 0 {
                    every = [S / 4, S, 2 * S, 5 * S][next(4) as usize];
                }
                t += if next(10) == 0 {
                    every * (2 + next(20))
                } else {
                    every
                };
            }
            // Split into rows before, scanned, after, with overlaps.
            let n = ts.len();
            let (a, b) = (
                next(n as u64 / 2 + 1) as usize,
                n - next(n as u64 / 2 + 1) as usize,
            );
            let before: Vec<u64> = ts[..a].to_vec();
            // The rows after can begin inside the scanned rows, as the
            // context rows after a read can repeat its last rows.
            let after: Vec<u64> = ts[b.max(a).saturating_sub(next(3) as usize)..].to_vec();
            let scanned: Vec<u64> = ts[a.saturating_sub(next(3) as usize)..b.max(a)].to_vec();
            let interval = [S / 4, S, 2 * S][next(3) as usize];
            let latest = |t: u64| ts.iter().rev().find(|&&r| r <= t).copied();
            let held = next(2) == 1;
            let want = Coverage {
                runs: runs(&ts),
                interval_ns: interval,
                held,
                latest: Vec::new(),
            };
            let mut track = RowTrack::new(interval, before, after, (0, S / 2)).held(held);
            let window = [0, S, 5 * S, 30 * S][next(4) as usize];
            let probe: Vec<u64> = (0..200).map(|i| i * S / 2).collect();
            let mut asked = 0;
            for &x in &scanned {
                track.push(x);
                while asked < probe.len() && track.ready(probe[asked]) {
                    let t = probe[asked];
                    assert_eq!(track.holds(t), want.holds(t), "holds at {t} of {ts:?}");
                    assert_eq!(
                        track.covers(t, window),
                        want.covers(t, window),
                        "covers at {t}"
                    );
                    assert_eq!(track.latest(t), latest(t), "latest at {t} of {ts:?}");
                    // As the stage does once it has answered `t`.
                    track.forget_before(t);
                    asked += 1;
                }
            }
            track.finish();
            for &t in &probe[asked..] {
                assert!(track.ready(t));
                assert_eq!(track.holds(t), want.holds(t), "holds at {t} of {ts:?}");
                assert_eq!(
                    track.covers(t, window),
                    want.covers(t, window),
                    "covers at {t}"
                );
                assert_eq!(track.latest(t), latest(t), "latest at {t} of {ts:?}");
                track.forget_before(t);
            }
        }
    }

    /// A track not yet asked anything keeps, for `latest`, one row per grid
    /// point its rows reach, not every row: 4800 rows, one a second, against
    /// a 60 s grid keep 80, and each grid point's latest row is still there.
    #[test]
    fn a_row_track_keeps_one_row_per_grid_point() {
        const S: u64 = 1_000_000_000;
        let mut track = RowTrack::new(S, Vec::new(), Vec::new(), (60 * S, 60 * S));
        for k in 0..4800 {
            track.push(k * S + S / 2);
        }
        track.finish();
        // The latest row up to each grid point, the last one's ending at
        // the last row.
        assert_eq!(track.recent_peak, 80);
        for g in 1..=80 {
            assert_eq!(track.latest(g * 60 * S), Some((g * 60 - 1) * S + S / 2));
        }
    }

    /// A row 1 ns after a grid point does not drop the row on that point:
    /// the point's latest row is still the one on it.
    #[test]
    fn a_row_just_past_a_grid_point_keeps_the_row_on_it() {
        const S: u64 = 1_000_000_000;
        let mut track = RowTrack::new(S, Vec::new(), Vec::new(), (60 * S, 60 * S));
        for g in 1..=10 {
            track.push(g * 60 * S);
            track.push(g * 60 * S + 1);
        }
        track.finish();
        for g in 1..=10 {
            assert_eq!(track.latest(g * 60 * S), Some(g * 60 * S));
        }
    }

    /// A member of `counter_series` with one series, no labels, epoch
    /// `epoch`, interval `interval_s` seconds, and rows at the seconds
    /// `rows` with values `value(second)`.
    fn rows_member(
        epoch: Option<&str>,
        interval_s: u64,
        rows: impl IntoIterator<Item = u64>,
        value: impl Fn(u64) -> u64,
    ) -> CounterRows {
        CounterRows {
            epoch: epoch.map(str::to_string),
            interval_ns: interval_s * S,
            merge: true,
            series: vec![(Labels::default(), None, samples(rows, value))],
        }
    }

    fn samples(
        rows: impl IntoIterator<Item = u64>,
        value: impl Fn(u64) -> u64,
    ) -> Vec<crate::types::CounterSample> {
        rows.into_iter()
            .map(|s| crate::types::CounterSample {
                ts: s * S,
                value: CounterValue::Int(value(s)),
                window: None,
            })
            .collect()
    }

    /// The one series of `members`, joined within `join_s` seconds.
    fn one(members: Vec<CounterRows>, join_s: u64) -> CounterSeries {
        let mut all = counter_series(members, join_s * S, u64::MAX).unwrap();
        assert_eq!(all.len(), 1);
        all.remove(0).1
    }

    /// The increase so far from second `a` to second `b`.
    fn rise(cs: &CounterSeries, a: u64, b: u64) -> f64 {
        cs.increase_at(b * S) - cs.increase_at(a * S)
    }

    /// Two rows are no hole apart within twice the member's interval, and
    /// joined within `join_ns` beyond that: a value between rows 2 s apart
    /// at a 1 s interval is the row's, held; between rows 3 s apart it is
    /// interpolated, and flagged so; rows further apart than `join_ns` give
    /// none and add nothing.
    #[test]
    fn a_hole_is_twice_the_interval_and_a_gap_is_past_the_join() {
        let rows = [0, 2, 5, 25];
        let cs = one(vec![rows_member(Some("e"), 1, rows, |s| s * 1000)], 10);
        assert_eq!(cs.raw_at(S), Some((0.0, false)));
        assert_eq!(cs.raw_at(3 * S), Some((3000.0, true)));
        assert_eq!(cs.raw_at(10 * S), None);
        assert_eq!(rise(&cs, 0, 5), 5000.0);
        assert_eq!(rise(&cs, 5, 25), 0.0);
        assert_eq!(cs.increase_at(4 * S), 4000.0);
    }

    /// The decision about two rows reads nothing else: rows 300 s apart
    /// after 1 s rows give no value between them whatever rows come before,
    /// so a short read and a long one agree.
    #[test]
    fn a_pair_of_rare_rows_is_decided_by_themselves() {
        let long = one(
            vec![rows_member(
                Some("e"),
                1,
                (0..=600).chain([900, 1200]),
                |s| s,
            )],
            65,
        );
        let short = one(vec![rows_member(Some("e"), 1, [900, 1200], |s| s)], 65);
        for t in [900, 1000, 1199, 1200] {
            assert_eq!(long.raw_at(t * S), short.raw_at(t * S), "at {t}");
        }
        assert_eq!(long.raw_at(1000 * S), None);
    }

    /// A finer copy's run that holds a coarser copy's run is still the
    /// finer copy's to its end: a third copy's rows inside it are not
    /// taken, so its values, a billion ahead, are never read.
    #[test]
    fn a_run_inside_a_run_keeps_the_outer_one() {
        let cs = one(
            vec![
                rows_member(Some("e"), 1, 0..=600, |s| s * 1000),
                rows_member(Some("e"), 10, (100..=200).step_by(10), |s| s * 1000),
                rows_member(Some("e"), 60, (0..=600).step_by(60), |s| {
                    1_000_000_000 + s * 1000
                }),
            ],
            65,
        );
        assert_eq!(cs.ts.len(), 601);
        for t in 0..=600 {
            assert_eq!(cs.raw_at(t * S), Some(((t * 1000) as f64, false)), "{t}");
        }
    }

    /// A coarser copy's row at a finer copy's first row is not taken.
    #[test]
    fn a_row_at_a_runs_first_row_is_inside_it() {
        let cs = one(
            vec![
                rows_member(Some("e"), 1, 100..=600, |s| s * 1000),
                rows_member(Some("e"), 60, (0..=600).step_by(50), |s| {
                    1_000_000_000 + s * 1000
                }),
            ],
            65,
        );
        assert!(cs.ts.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(cs.raw_at(100 * S), Some((100_000.0, false)));
        assert_eq!(cs.ts.len(), 2 + 501);
    }

    /// Where two coarser copies' rows span a finer copy's hole, the first
    /// in rank gives the increase across it, pro-rated to the hole: 30 of
    /// its 34 s at 1000/s, not the second copy's 2000/s.
    #[test]
    fn the_first_copy_in_rank_spanning_a_hole_gives_its_increase() {
        let cs = one(
            vec![
                rows_member(Some("e"), 1, (0..=600).chain(630..=700), |s| s * 1000),
                rows_member(Some("e"), 20, [598, 632], |s| s * 1000),
                rows_member(Some("e"), 20, [599, 631], |s| s * 2000),
            ],
            65,
        );
        assert_eq!(rise(&cs, 600, 630), 30_000.0);
        assert_eq!(rise(&cs, 0, 700), 700_000.0);
    }

    /// Where no copy's rows span a hand-over no hole apart, the first copy
    /// whose rows span it within `join_ns` gives the increase, so a copy
    /// that is a billion ahead adds nothing at the hand-over.
    #[test]
    fn a_hand_over_takes_a_joined_copys_increase() {
        let cs = one(
            vec![
                rows_member(Some("e"), 1, 0..=600, |s| s * 1000),
                rows_member(Some("e"), 1, 630..=700, |s| 1_000_000_000 + s * 1000),
                rows_member(Some("e"), 1, [590, 640], |s| s * 1000),
            ],
            65,
        );
        assert_eq!(rise(&cs, 600, 630), 30_000.0);
    }

    /// A member's streams of one label set are one series: a reset where
    /// its read is split in two adds the value after it, as within one
    /// stream.
    #[test]
    fn a_members_streams_of_one_label_set_are_one_series() {
        let split = CounterRows {
            epoch: Some("e".to_string()),
            interval_ns: S,
            merge: true,
            series: vec![
                (Labels::default(), None, samples(0..=10, |s| 100 + s)),
                (Labels::default(), None, samples(11..=20, |s| s)),
            ],
        };
        let whole = rows_member(Some("e"), 1, 0..=20, |s| if s <= 10 { 100 + s } else { s });
        assert_eq!(rise(&one(vec![split], 65), 0, 20), 30.0);
        assert_eq!(rise(&one(vec![whole], 65), 0, 20), 30.0);
    }

    /// A member's streams of one label set (a counter in two tables of a
    /// recording) are judged by the longest of the streams' intervals, not
    /// the first's nor the member's: rows 1 s apart to 10 s, then one at
    /// 300 s from a table of 300 s rows, are no hole apart.
    #[test]
    fn a_members_merged_streams_take_their_longest_interval() {
        let member = CounterRows {
            epoch: Some("e".to_string()),
            interval_ns: S,
            merge: true,
            series: vec![
                (Labels::default(), Some(S), samples(0..=10, |s| s)),
                (Labels::default(), Some(300 * S), samples([300], |s| s)),
            ],
        };
        let cs = one(vec![member], 65);
        assert_eq!(cs.raw_at(100 * S), Some((10.0, false)));
        assert_eq!(rise(&cs, 10, 300), 290.0);
    }

    /// Two series of one label set from one source with no epoch are
    /// refused where they overlap in time among the rows up to the query's
    /// end, and read as slices where they only share a row there or overlap
    /// only past it.
    #[test]
    fn overlapping_slices_are_refused() {
        let slices = |second_from: u64| CounterRows {
            epoch: None,
            interval_ns: S,
            merge: false,
            series: vec![
                (Labels::default(), None, samples(0..=100, |s| s)),
                (Labels::default(), None, samples(second_from..=200, |s| s)),
            ],
        };
        assert!(counter_series(vec![slices(100)], 65 * S, u64::MAX).is_ok());
        assert!(counter_series(vec![slices(101)], 65 * S, u64::MAX).is_ok());
        assert_eq!(
            counter_series(vec![slices(99)], 65 * S, u64::MAX).err(),
            Some(CounterSeriesError::Overlap(Labels::default()))
        );
        // The second's first row is at 99 s: up to 99 s they share a row.
        assert!(counter_series(vec![slices(99)], 65 * S, 99 * S).is_ok());
        assert!(counter_series(vec![slices(99)], 65 * S, 98 * S).is_ok());
        assert!(counter_series(vec![slices(99)], 65 * S, 100 * S).is_err());
    }

    /// The read reaches the join or twice the largest interval, whichever
    /// is longer, and twice the interval more.
    #[test]
    fn the_reach_is_the_longest_joined_pair_and_the_rows_that_hide_one() {
        assert_eq!(counter_reach(65 * S, S), 67 * S);
        assert_eq!(counter_reach(65 * S, 60 * S), 240 * S);
    }

    /// Merging a member's streams of one label set is linear in series:
    /// with 2,000 series, each read as two streams, the label sets are
    /// compared a few times per stream, not once per stream and series
    /// before it, as a scan of the label sets would (about 4,000,000).
    #[test]
    fn a_members_streams_are_merged_linear_in_series() {
        let n = 2_000;
        let series = (0..n)
            .flat_map(|k| {
                let labels = Labels::from(&[("cpu", k.to_string().as_str())][..]);
                [
                    (labels.clone(), None, samples(0..=2, |s| s)),
                    (labels, None, samples(3..=5, |s| s)),
                ]
            })
            .collect();
        let member = CounterRows {
            epoch: Some("e".to_string()),
            interval_ns: S,
            merge: true,
            series,
        };
        LABEL_COMPARISONS.with(|c| c.set(0));
        let all = counter_series(vec![member], 65 * S, u64::MAX).unwrap();
        assert_eq!(all.len(), n);
        let compared = LABEL_COMPARISONS.with(|c| c.get());
        assert!(compared <= 8 * n as u64, "{compared} comparisons");
    }

    /// Taking a copy's rows outside another's runs is linear in rows when
    /// the other copy has a hole every few rows: with 40,000 rows each, a
    /// row tests a few dozen spans (a binary search of the runs), not every
    /// run before it, as a scan would (about 100,000,000).
    #[test]
    fn copies_with_many_holes_are_taken_linear_in_rows() {
        let n = 40_000u64;
        // Rows 2 s apart with a 4 s step after every third, so each copy's
        // runs are three rows long.
        let holed = |offset: u64| {
            (0..n)
                .filter(|k| k % 4 != 3)
                .map(move |k| k * 2 + offset)
                .collect::<Vec<_>>()
        };
        let members = vec![
            rows_member(Some("e"), 1, holed(0), |s| s * 1000),
            rows_member(Some("e"), 1, holed(1), |s| s * 1000),
        ];
        SPANS_TESTED.with(|c| c.set(0));
        let cs = one(members, 65);
        assert!(cs.ts.len() as u64 >= n);
        let tested = SPANS_TESTED.with(|c| c.get());
        assert!(tested <= 40 * n, "{tested} spans tested");
    }

    /// Between rows of two copies that no copy's rows span, the larger of
    /// their intervals decides a hole: a copy with 1 s rows to 600 s and one
    /// with 10 s rows from 610 s are no hole apart (within twice 10 s), so a
    /// value between them is the row's, held, and not interpolated.
    #[test]
    fn a_hand_over_takes_the_larger_interval() {
        let cs = one(
            vec![
                rows_member(Some("e"), 1, 0..=600, |s| s * 1000),
                rows_member(Some("e"), 10, (610..=700).step_by(10), |s| s * 1000),
            ],
            65,
        );
        assert_eq!(cs.raw_at(605 * S), Some((600_000.0, false)));
        assert_eq!(rise(&cs, 600, 610), 10_000.0);
    }

    /// Where a finer copy has a hole (1 s rows, none from 101 s to 109 s)
    /// and a coarser copy's own rows span it no hole apart (5 s rows), the
    /// coarser copy's row at 105 s is taken and the values between rows are
    /// the rows', held, not interpolated across a hole.
    #[test]
    fn a_copy_whose_rows_span_a_hole_leaves_no_hole() {
        let cs = one(
            vec![
                rows_member(Some("e"), 1, (0..=100).chain(110..=200), |s| s * 1000),
                rows_member(Some("e"), 5, (0..=200).step_by(5), |s| s * 1000),
            ],
            65,
        );
        assert_eq!(cs.raw_at(102 * S), Some((100_000.0, false)));
        assert_eq!(cs.raw_at(107 * S), Some((105_000.0, false)));
        assert_eq!(rise(&cs, 100, 110), 10_000.0);
    }
}
