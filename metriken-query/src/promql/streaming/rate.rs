//! Counter rate producers.
//!
//! * [`CounterGridRate`] — `rate` and `irate` on the grid or at explicit
//!   points, and `rate` at the series' samples (`RateMode::Raw`): the
//!   reset-adjusted cumulative counter interpolated across each point's
//!   window (see the struct docs).
//! * [`CounterPairwiseRate`] — one point per consecutive sample pair at the
//!   real sample timestamp; `irate` in `RateMode::Raw`.

use std::collections::VecDeque;

use super::per_source::EpochEdges;
use super::{Point, RateEdges};
use crate::types::{CounterSample, CounterValue};

/// The increase of a counter from reading `prev` to reading `cur`. A
/// decrease is a reset: the counter started again from zero, so `cur` is
/// the increase. Two integer readings difference exactly in `u64`; a float
/// reading on either side differences in `f64`, where any decrease, however
/// small, is a reset, and an integer reading above 2^53 is rounded (a
/// series that turns float, read across the change).
pub(crate) fn counter_increase(prev: CounterValue, cur: CounterValue) -> f64 {
    match (prev, cur) {
        (CounterValue::Int(p), CounterValue::Int(c)) => {
            if c >= p {
                (c - p) as f64
            } else {
                c as f64
            }
        }
        (p, c) => {
            let (p, c) = (p.as_f64(), c.as_f64());
            if c >= p {
                c - p
            } else {
                c
            }
        }
    }
}

/// A boxed sample stream a producer consumes; see [`crate::CounterStream`].
pub type Samples<'a> = Box<dyn Iterator<Item = CounterSample> + 'a>;

/// Turn owned sample vectors into a stream, for a test that has the whole
/// series in hand.
#[cfg(test)]
fn stream_of(
    timestamps: Vec<u64>,
    values: Vec<u64>,
    windows: Option<Vec<(u64, u64)>>,
) -> Samples<'static> {
    let n = timestamps.len();
    let windows = windows.unwrap_or_default();
    Box::new((0..n).map(move |i| CounterSample {
        ts: timestamps[i],
        value: crate::types::CounterValue::Int(values[i]),
        window: windows.get(i).copied(),
    }))
}

/// A sample as the pair-wise producer keeps it: stamp, value, window.
type Sample = (u64, CounterValue, Option<(u64, u64)>);

/// Pair-wise rate producer over a counter sample stream, for `irate` in raw
/// mode: one point per sample up to `end_ns`, from the first read, the rate
/// from the sample before it. The first sample read, and a sample further
/// than [`max_gap`](Self::max_gap) from the one before it, is a timing
/// point: a join holds the next point for the gap from it
/// ([`super::Held`]), and the result is cut at the range's start.
///
/// Pulls one sample at a time and remembers the previous: a producer is the
/// series' iterator for the rest of the pipeline, and it holds only what the
/// next point needs.
pub struct CounterPairwiseRate<'a> {
    source: Samples<'a>,
    prev: Option<Sample>,
    end_ns: u64,
    /// The longest gap a pair spans and gives a value.
    max_gap_ns: u64,
}

impl<'a> CounterPairwiseRate<'a> {
    #[cfg(test)]
    pub fn new(timestamps: Vec<u64>, values: Vec<u64>, end_ns: u64) -> Self {
        Self::from_stream(stream_of(timestamps, values, None), end_ns)
    }

    pub fn from_stream(source: Samples<'a>, end_ns: u64) -> Self {
        Self {
            source,
            prev: None,
            end_ns,
            max_gap_ns: u64::MAX,
        }
    }

    /// Give no value for a pair further apart than `gap_ns`: the read
    /// reaches that far back, and the sample before a longer pair may be
    /// before the read's start, so its value would depend on where the read
    /// starts.
    pub(crate) fn max_gap(mut self, gap_ns: u64) -> Self {
        self.max_gap_ns = gap_ns;
        self
    }
}

impl<'a> Iterator for CounterPairwiseRate<'a> {
    type Item = Point;

    fn next(&mut self) -> Option<Point> {
        loop {
            let cur = self.source.next()?;
            let cur = (cur.ts, cur.value, cur.window);
            if cur.0 > self.end_ns {
                return None;
            }
            let Some(prev) = self.prev.replace(cur) else {
                return Some(Point::timing_at(cur.0));
            };
            // A second sample at one time adds no point.
            if cur.0 == prev.0 {
                continue;
            }
            if cur.0 - prev.0 > self.max_gap_ns {
                return Some(Point::timing_at(cur.0));
            }
            if let Some(point) = pair_rate((prev, cur)) {
                return Some(point);
            }
        }
    }
}

/// The rate between two samples of a counter, at the later; `None` for
/// samples at one time. A decrease is a reset: the later value is the
/// increase. With both samples' windows, the band is the increase over the
/// longest and the shortest time the two reads can be apart (the later
/// read's end less the earlier's begin, and its begin less the earlier's
/// end), as on the grid. The point carries no edges: a raw operator joins
/// an operand's point with another's held from an earlier read, and their
/// bands are combined as they are, not over the union of reads that far
/// apart.
fn pair_rate(
    ((ts_prev, v_prev, w_prev), (ts_cur, v_cur, w_cur)): (Sample, Sample),
) -> Option<Point> {
    let delta = counter_increase(v_prev, v_cur);
    let dur_s = (ts_cur.checked_sub(ts_prev)?) as f64 / 1e9;
    if dur_s <= 0.0 {
        return None;
    }
    let v = delta / dur_s;
    let bounds = w_prev
        .zip(w_cur)
        .and_then(|((b_prev, e_prev), (b_cur, e_cur))| {
            let longest = e_cur.checked_sub(b_prev)? as f64 / 1e9;
            let shortest = b_cur.checked_sub(e_prev)? as f64 / 1e9;
            (shortest > 0.0).then(|| ((delta / longest).min(v), (delta / shortest).max(v)))
        });
    Some(Point {
        bounds,
        ..Point::at(ts_cur, v)
    })
}

/// `p`, a rate over a window `window_ns` long, as the increase across it:
/// its value and band times the window's length in seconds. A window is
/// shorter than the `[range]` where the series has no sample within the
/// reach before the window's start (it starts inside the window, or has a
/// gap there), so its increase is over the part of the window it was read.
pub(crate) fn increase_point(mut p: Point, window_ns: u64) -> Point {
    let s = window_ns as f64 / 1e9;
    p.v *= s;
    p.bounds = p.bounds.map(|(lo, hi)| (lo * s, hi * s));
    p
}

/// Where a `rate`'s window `[from, at]` over `kept` (in time order) starts:
/// at `from` when a sample at or before it is no more than `reach_ns` before
/// it, so that the value at `from` interpolates from that sample; otherwise
/// at the first sample after `from`, or `None` when there is none before
/// `at`. The reach is fixed before the read and the read covers it, so the
/// window does not depend on where the read starts.
pub(crate) fn range_start<T>(
    kept: &VecDeque<T>,
    ts: impl Fn(&T) -> u64,
    from: u64,
    at: u64,
    reach_ns: u64,
) -> Option<u64> {
    let i = kept.partition_point(|k| ts(k) <= from);
    if i > 0 && from - ts(&kept[i - 1]) <= reach_ns {
        return Some(from);
    }
    kept.get(i).map(ts).filter(|s| *s < at)
}

/// Where an `irate`'s one-step window from `from` starts in a series of
/// producer epoch `epoch` whose first sample read is at `first_ts`, with
/// `reach_ns` its [`range_start`] reach: at that sample when the window
/// starts before it, another epoch precedes this one
/// (`CounterGridRate::within_epoch`) and the sample is no more than two
/// reaches after the epoch's start; else at `from`. An `irate` reads from
/// at least two reaches before a window's start, so such a window was read
/// from the epoch's start and `first_ts` is the series' first sample in the
/// epoch, whatever the query's range. The epoch's start is its member's
/// `lo`, the epoch's recorded `from_ts`, which the recorder and the msgpack
/// converter write as the new process's first row, so downtime before it
/// does not count; a series that first appears later in the epoch than two
/// reaches after its start keeps its window, and a point in the first step
/// after that series' first sample depends on the step, as at any series'
/// first sample.
pub(crate) fn epoch_start(
    epoch: EpochEdges,
    first_ts: Option<u64>,
    from: u64,
    reach_ns: u64,
) -> u64 {
    match (epoch.after_restart, first_ts) {
        (Some(lo), Some(first))
            if from < first && first.saturating_sub(lo) <= reach_ns.saturating_mul(2) =>
        {
            first
        }
        _ => from,
    }
}

/// One sample as the grid producer keeps it: its stamp, the reset-adjusted
/// cumulative value at it, and its acquisition window.
#[derive(Copy, Clone, Debug)]
struct Kept {
    ts: u64,
    cum: f64,
    window: Option<(u64, u64)>,
}

/// Interpolating rate producer.
///
/// At each point `t`, linearly interpolate the reset-adjusted cumulative
/// counter to `t` and to the window's left edge, and emit the increase over
/// the time between them. The points are the grid ticks `t = start + k·step`,
/// explicit points ([`at_points`](Self::at_points)), or the series' own
/// samples ([`at_samples`](Self::at_samples)). The window is `span_ns` on the
/// grid; on explicit points it is the gap from the preceding point, unless
/// [`over_range`](Self::over_range) makes it `span_ns` there too.
///
/// A point is emitted only when both window edges fall within the observed
/// sample range `[first_ts, last_ts]`; there is no extrapolation beyond
/// observed data. With [`over_range`](Self::over_range), the left edge is
/// placed by [`range_start`].
///
/// Consumes its samples as a stream. The grid advances monotonically, so at
/// any point only the samples bracketing the current interval are needed:
/// those are kept, the ones before the interval's left edge are let go, and
/// the ones after its right edge have not been pulled yet. A series is held
/// one interval's worth at a time rather than whole — see
/// [`CounterPairwiseRate`] for what that used to cost.
pub struct CounterGridRate<'a> {
    source: Samples<'a>,
    exhausted: bool,
    /// The samples bracketing the current interval, oldest first.
    kept: VecDeque<Kept>,
    /// The first and the latest sample stamps pulled: the observed range,
    /// outside which nothing is extrapolated.
    first_ts: Option<u64>,
    last_ts: Option<u64>,
    /// Samples pulled so far.
    pulled: usize,
    /// The previous raw value and the running reset-adjusted cumulative.
    prev_value: Option<CounterValue>,
    acc: f64,
    /// The gaps between the first samples, for the typical spacing that
    /// tells a hole from jitter — see [`Self::sampled_window`].
    spacings: Vec<u64>,
    /// Their median, fixed once the probe is full. Computed per point before,
    /// which was a clone and a sort per emitted point.
    typical: u64,
    /// Whether the samples carry acquisition windows.
    windowed: bool,
    cursor_ns: u64,
    end_ns: u64,
    step_ns: u64,
    /// The window of each point on the grid, and with `range` everywhere.
    span_ns: u64,
    /// `rate(x[r])`: the window is `span_ns` at every placement, and
    /// starts as [`range_start`] says with `reach_ns`.
    range: bool,
    reach_ns: u64,
    /// `increase(x[r])`: each point is the increase across its window
    /// rather than the rate ([`increase_point`]).
    increase: bool,
    /// Where the series' producer epoch meets its source's others
    /// ([`within_epoch`](Self::within_epoch)).
    epoch: EpochEdges,
    /// Emit at each sample time rather than on the grid or at `points`: the
    /// time of the last sample emitted at, or `None` before the first.
    samples: Option<Option<u64>>,

    /// Explicit evaluation timestamps, when the caller supplied them. Without
    /// `range`, each value is then the increase across the gap from the
    /// preceding timestamp, which makes the uniform grid the special case
    /// where every gap is `step_ns`.
    ///
    /// This exists because a slow source's readings are not evenly spaced —
    /// measured 30 s then 60 s apart on a real recording — so no uniform grid
    /// can land on them. Evaluating where the data actually is keeps a
    /// combined value simultaneous with its slow operand instead of
    /// interpolating that operand across the gap.
    points: Option<(std::sync::Arc<[u64]>, usize)>,
    done: bool,
}

/// How many leading samples the typical spacing is taken from.
pub(crate) const SPACING_PROBE: usize = 9;

/// A series' typical spacing: the median of `spacings`, the gaps between
/// its first [`SPACING_PROBE`] samples, and at least 1 ns.
pub(crate) fn typical_spacing(mut spacings: Vec<u64>) -> u64 {
    spacings.sort_unstable();
    spacings
        .get(spacings.len() / 2)
        .copied()
        .unwrap_or(1)
        .max(1)
}

/// Whether a series whose last sample is at `last`, with no sample after
/// it, is held past it in a range ending at `end_ns`: a point past `last`
/// is then the rate (or the increase) over the same span ending at `last`.
/// It is when the series has at least two samples, `last` is within its
/// `typical` spacing of the range's end, and no later producer epoch of
/// its source follows (`before_restart`, [`EpochEdges`]): a series that
/// stops earlier in the range ended, and one whose epoch another follows
/// ended for good.
pub(crate) fn held_past(
    before_restart: bool,
    samples: usize,
    last: u64,
    end_ns: u64,
    typical: u64,
) -> bool {
    !before_restart && samples >= 2 && end_ns.saturating_sub(last) <= typical
}

impl<'a> CounterGridRate<'a> {
    /// From whole vectors; see [`from_stream`](Self::from_stream).
    #[cfg(test)]
    pub fn new(
        timestamps: Vec<u64>,
        values: &[u64],
        start_ns: u64,
        end_ns: u64,
        step_ns: u64,
        // Averaging window per point; see the field of the same name.
        span_ns: u64,
        windows: Option<Vec<(u64, u64)>>,
    ) -> Self {
        let windowed = windows.is_some();
        Self::from_stream(
            stream_of(timestamps, values.to_vec(), windows),
            windowed,
            start_ns,
            end_ns,
            step_ns,
            span_ns,
        )
    }

    /// Over a sample stream. `windowed` says whether the samples carry
    /// acquisition windows, which decides between a band and no band before
    /// the first sample arrives.
    pub fn from_stream(
        source: Samples<'a>,
        windowed: bool,
        start_ns: u64,
        end_ns: u64,
        step_ns: u64,
        span_ns: u64,
    ) -> Self {
        let mut this = Self {
            source,
            exhausted: false,
            kept: VecDeque::new(),
            first_ts: None,
            last_ts: None,
            pulled: 0,
            prev_value: None,
            acc: 0.0,
            spacings: Vec::new(),
            typical: 1,
            windowed,
            cursor_ns: start_ns,
            end_ns,
            step_ns,
            span_ns: span_ns.max(1),
            range: false,
            increase: false,
            epoch: EpochEdges::default(),
            reach_ns: 0,
            samples: None,

            points: None,
            done: step_ns == 0,
        };
        // The typical spacing is taken from the first samples, so they are
        // pulled up front; that is also where a series too short to bracket
        // any interval is found out.
        while this.pulled < SPACING_PROBE && this.pull() {}
        if this.pulled < 2 {
            this.done = true;
        }
        this.typical = typical_spacing(this.spacings.clone());
        this
    }

    /// Pull one more sample into `kept`. False once the stream is exhausted.
    fn pull(&mut self) -> bool {
        if self.exhausted {
            return false;
        }
        let Some(sample) = self.source.next() else {
            self.exhausted = true;
            return false;
        };
        // Reset-adjusted cumulative: a decrease is treated as a fresh
        // counter start, contributing its own value as the increment
        // (`counter_increase`).
        if let Some(prev) = self.prev_value {
            self.acc += counter_increase(prev, sample.value);
        }
        self.prev_value = Some(sample.value);
        if let Some(last) = self.last_ts {
            if self.spacings.len() < SPACING_PROBE - 1 {
                // In time order: a query's sources end a series at a sample
                // that is not, and refuse the query (`order::Ordered`).
                self.spacings.push(sample.ts - last);
            }
        }
        self.first_ts.get_or_insert(sample.ts);
        self.last_ts = Some(sample.ts);
        self.pulled += 1;
        self.kept.push_back(Kept {
            ts: sample.ts,
            cum: self.acc,
            window: sample.window,
        });
        true
    }

    /// Pull until a sample at or past `edge` is kept, or the stream ends.
    fn reach(&mut self, edge: u64) {
        while self.kept.back().is_none_or(|k| k.ts < edge) && self.pull() {}
    }

    /// Let go of the samples before `left` that no interval will need
    /// again: everything but the last sample at or before it, which the
    /// interpolation at `left` brackets against.
    fn trim(&mut self, left: u64) {
        while self.kept.len() >= 2 && self.kept[1].ts <= left {
            self.kept.pop_front();
        }
    }

    /// Position in `kept` of the first sample at or after `edge`, or
    /// `kept.len()` when none.
    fn hi(&self, edge: u64) -> usize {
        self.kept.partition_point(|k| k.ts < edge)
    }

    /// Whether `edge` lies inside the observed sample range.
    fn observed(&self, edge: u64) -> bool {
        match (self.first_ts, self.last_ts) {
            (Some(first), Some(last)) => edge >= first && edge <= last,
            _ => false,
        }
    }

    /// Linearly interpolate the reset-adjusted cumulative value at `edge`.
    /// Returns `None` when `edge` is outside the observed sample range (no
    /// extrapolation). The caller has pulled through `edge` and not trimmed
    /// past it.
    fn interp(&self, edge: u64) -> Option<f64> {
        if !self.observed(edge) {
            return None;
        }
        let hi = self.hi(edge);
        let k_hi = self.kept.get(hi)?;
        if k_hi.ts == edge {
            return Some(k_hi.cum);
        }
        // edge is strictly between hi-1 and hi (hi >= 1 since edge > first).
        let k_lo = self.kept.get(hi.checked_sub(1)?)?;
        let span = (k_hi.ts - k_lo.ts) as f64;
        let frac = (edge - k_lo.ts) as f64 / span;
        Some(k_lo.cum + frac * (k_hi.cum - k_lo.cum))
    }

    /// The acquisition window `(begin, end)` of the read bracketing `edge`,
    /// but only when `edge` is close enough to a real sample for that window to
    /// describe it.
    ///
    /// "Close enough" is the sample spacing either side of `edge`: a grid edge
    /// falling between two adjacent reads is legitimately described by an
    /// interpolation between their windows, which is what
    /// [`Self::interp_window`] does. A grid edge falling inside a HOLE — where
    /// the neighbouring reads are many steps apart because the series was null
    /// between them — is not described by any acquisition at all, and
    /// interpolating one fabricates a read. Returns `None` there, which is what
    /// suppresses the band and raises `Point::interpolated`.
    ///
    /// The threshold is the median sample spacing, doubled: adjacent reads pass
    /// even when the cadence jitters, while a hole spanning several missing
    /// samples does not.
    fn sampled_window(&self, edge: u64) -> Option<(f64, f64)> {
        if self.pulled < 2 {
            return self.interp_window(edge);
        }
        let hi = self.hi(edge);
        // Exactly on a read: that read's own window, no question of holes.
        if self.kept.get(hi).is_some_and(|k| k.ts == edge) {
            return self.interp_window(edge);
        }
        if hi == 0 || hi >= self.kept.len() {
            return None;
        }
        let gap = self.kept[hi].ts - self.kept[hi - 1].ts;
        // Typical spacing, from the first few gaps — enough to characterize a
        // regular cadence without walking the whole series.
        if gap > self.typical.saturating_mul(2) {
            return None;
        }
        self.interp_window(edge)
    }

    /// Interpolate the acquisition-window `(begin, end)` at `edge`, in the
    /// same way as [`Self::interp`] does the value, so the uncertainty band
    /// is attributable to the grid edge rather than the nearest raw sample.
    /// `None` when there are no windows or `edge` is outside the sample range.
    fn interp_window(&self, edge: u64) -> Option<(f64, f64)> {
        if !self.windowed || !self.observed(edge) {
            return None;
        }
        let hi = self.hi(edge);
        let k_hi = self.kept.get(hi)?;
        let (b_hi, e_hi) = k_hi.window?;
        if k_hi.ts == edge {
            return Some((b_hi as f64, e_hi as f64));
        }
        let k_lo = self.kept.get(hi.checked_sub(1)?)?;
        let (b_lo, e_lo) = k_lo.window?;
        let span = (k_hi.ts - k_lo.ts) as f64;
        let frac = (edge - k_lo.ts) as f64 / span;
        let b = b_lo as f64 + frac * (b_hi as f64 - b_lo as f64);
        let e = e_lo as f64 + frac * (e_hi as f64 - e_lo as f64);
        Some((b, e))
    }

    /// Evaluate at `points` rather than on the uniform grid. Without
    /// [`over_range`](Self::over_range), each emitted value covers the gap
    /// from the previous point, so the caller's choice of timestamps sets both
    /// placement and window.
    pub(crate) fn at_points(mut self, points: std::sync::Arc<[u64]>) -> Self {
        self.points = Some((points, 0));
        self
    }

    /// `rate(x[r])` with `span_ns` as `r`: the window is `[t - r, t]` at every
    /// placement, starting at the first sample after `t - r` when no sample
    /// is within `reach_ns` before it ([`range_start`]). The read must start
    /// `reach_ns` before the first window.
    pub(crate) fn over_range(mut self, reach_ns: u64) -> Self {
        self.range = true;
        self.reach_ns = reach_ns;
        self
    }

    /// `increase(x[r])`: each point is the increase across its window,
    /// the rate times the window's length ([`increase_point`]).
    pub(crate) fn over_increase(mut self) -> Self {
        self.increase = true;
        self
    }

    /// The series is one producer epoch's, meeting its source's other
    /// epochs at `epoch`. Where another epoch follows, the series ends with
    /// its last sample, whatever the range's end: no point past that sample
    /// is held, as in a range that ends long after it. Where another epoch
    /// precedes it, an `irate`'s one-step window that reaches before the
    /// epoch's start starts at the series' first sample, as a `rate`'s
    /// window does ([`range_start`]), so whether there is a point does not
    /// depend on the step (an instant's is the source's interval), when that
    /// sample is near the epoch's start ([`epoch_start`]).
    /// `reach_ns` is the reach of a `rate`'s window start, as for
    /// [`over_range`](Self::over_range), which an `irate` takes here.
    pub(crate) fn within_epoch(mut self, epoch: EpochEdges, reach_ns: u64) -> Self {
        self.epoch = epoch;
        self.reach_ns = reach_ns;
        self
    }

    /// Evaluate at each sample's time up to `end_ns`, from the first read,
    /// rather than on the grid: for raw mode, whose joins hold a point for
    /// the gap before it ([`super::Held`]). A sample whose window gives no
    /// value is a timing point, which a join measures that gap from; the
    /// result is cut at the range's start. Used with
    /// [`over_range`](Self::over_range). The points carry no edges: as
    /// [`CounterPairwiseRate`]'s, they are joined with points of other series
    /// held from earlier reads.
    pub(crate) fn at_samples(mut self) -> Self {
        self.samples = Some(None);
        self.done = self.pulled == 0;
        self
    }

    /// The time of the first sample after `after` (any, for `None`), pulling
    /// as needed; `None` when there is none.
    fn sample_after(&mut self, after: Option<u64>) -> Option<u64> {
        loop {
            let i = match after {
                Some(a) => self.kept.partition_point(|k| k.ts <= a),
                None => 0,
            };
            if let Some(k) = self.kept.get(i) {
                return Some(k.ts);
            }
            if !self.pull() {
                return None;
            }
        }
    }
}

impl<'a> Iterator for CounterGridRate<'a> {
    type Item = Point;

    fn next(&mut self) -> Option<Point> {
        while !self.done {
            // Two placements, one body. Explicit points take their window from
            // the preceding point; the uniform grid takes it from `span_ns`.
            let (t, left) = if let Some(last) = self.samples {
                let t = self.sample_after(last)?;
                if t > self.end_ns {
                    self.done = true;
                    return None;
                }
                self.samples = Some(Some(t));
                (t, t.saturating_sub(self.span_ns))
            } else {
                match &mut self.points {
                    Some((points, idx)) if self.range => {
                        let i = *idx;
                        *idx += 1;
                        let &t = points.get(i)?;
                        // Points before the range's start, after its end, or
                        // not after the one before are skipped.
                        let repeated = i > 0 && points[i - 1] >= t;
                        if t > self.end_ns || t < self.cursor_ns || repeated {
                            continue;
                        }
                        (t, t.saturating_sub(self.span_ns))
                    }
                    Some((points, idx)) => {
                        // An `irate`'s value spans one gap, so N points yield
                        // N-1 values: the first has no predecessor to measure
                        // across, the same rule the grid follows at `start`,
                        // which needs a step of lookback before it can emit.
                        let i = *idx;
                        *idx += 1;
                        let (&prev, &t) = (points.get(i)?, points.get(i + 1)?);
                        // A point before the range's start (`cursor_ns`, which
                        // only the grid advances) is a left edge only.
                        if t > self.end_ns || t <= prev || t < self.cursor_ns {
                            continue;
                        }
                        (t, prev)
                    }
                    None => {
                        if self.cursor_ns > self.end_ns {
                            return None;
                        }
                        let t = self.cursor_ns;
                        match self.cursor_ns.checked_add(self.step_ns) {
                            Some(next) => self.cursor_ns = next,
                            None => self.done = true,
                        }
                        // The window, which may be wider than the point
                        // spacing — see `span_ns`. A `rate`'s may reach
                        // before time zero, to be started at the first sample.
                        let left = match t.checked_sub(self.span_ns) {
                            Some(left) => left,
                            None if self.range => 0,
                            None => continue,
                        };
                        (t, left)
                    }
                }
            };
            // Bring the kept samples to this interval: through its right edge,
            // and no further back than the read before its left edge.
            self.reach(t);
            // At the end of the range, the series' latest rate is held: when
            // its last sample is within its typical spacing of the range's
            // end, a point past that sample is the rate over the same span
            // ending at it, as a gauge is held past its last sample. Without
            // it, a series whose rows fall between the grid's points has none
            // at the range's end when no sample follows the end (the
            // dispatcher appends the first one that does), and `sum` across
            // series out of phase with
            // one another (two recordings) drops the ones that read last
            // before the end. A series that stops earlier in the range is not
            // held: it ended; nor is one whose producer epoch is followed by
            // another (`epoch`). Otherwise nothing past the last sample: on the
            // uniform grid every later tick is too, so the grid stops; on
            // explicit points a later one might not be.
            let (at, from) = match self.last_ts.filter(|last| self.exhausted && t > *last) {
                None => (t, left),
                Some(last)
                    if held_past(
                        self.epoch.before_restart,
                        self.pulled,
                        last,
                        self.end_ns,
                        self.typical,
                    ) =>
                {
                    (last, last.saturating_sub(t - left))
                }
                Some(_) => {
                    self.points.as_ref()?;
                    continue;
                }
            };
            // At a sample, a point with no value is a timing point: a join
            // holds the next point for the gap from it (`super::Held`).
            let none = |samples: bool| samples.then(|| Point::timing_at(t));
            let from = if self.range {
                match range_start(&self.kept, |k| k.ts, from, at, self.reach_ns) {
                    Some(from) => from,
                    None => match none(self.samples.is_some()) {
                        Some(p) => return Some(p),
                        None => continue,
                    },
                }
            } else if self.points.is_none() && self.samples.is_none() {
                epoch_start(self.epoch, self.first_ts, from, self.reach_ns)
            } else {
                from
            };
            self.trim(from);
            let (t_eval, left) = (at, from);
            let step_s = (t_eval as f64 - left as f64) / 1e9;
            let (Some(v_hi), Some(v_lo)) = (self.interp(t_eval), self.interp(left)) else {
                match none(self.samples.is_some()) {
                    Some(p) => return Some(p),
                    None => continue,
                }
            };
            if step_s <= 0.0 {
                match none(self.samples.is_some()) {
                    Some(p) => return Some(p),
                    None => continue,
                }
            }
            let increase = v_hi - v_lo;
            let v = increase / step_s;
            // Band from the window edges: the elapsed span between the left
            // edge's begin and the right edge's end (widest → slowest) and
            // between the right edge's begin and the left edge's end
            // (narrowest → fastest). Widen to always contain the nominal, which
            // divides by the exact step rather than the window-derived span.
            //
            // Both edges must land on a REAL acquisition. `interp_window` will
            // happily synthesize a window at any timestamp inside the sample
            // range, which is the right reading when the grid edge merely falls
            // between two adjacent reads — but across a hole (a counter that
            // was null for a stretch) it invents an acquisition at a time when
            // the producer did not read, and the band then claims a precision
            // nobody measured. Where that would happen, the point is emitted
            // with a value and no band, flagged `interpolated`; see `Point`.
            let window_pair = self.sampled_window(left).zip(self.sampled_window(t_eval));
            let interpolated = window_pair.is_none() && self.windowed;
            let bounds = window_pair
                .and_then(|((b_left, e_left), (b_hi, e_hi))| {
                    let elapsed_max = (e_hi - b_left) / 1e9;
                    let elapsed_min = (b_hi - e_left) / 1e9;
                    if elapsed_min > 0.0 && elapsed_max > 0.0 {
                        Some((increase / elapsed_max, increase / elapsed_min))
                    } else {
                        None
                    }
                })
                .map(|(lo, hi)| (lo.min(v), hi.max(v)));
            // Carried so a binary op against a DIFFERENT table can re-derive
            // this band over the union of both operands' edges. Only meaningful
            // alongside a band, so they travel together.
            let edges = bounds.filter(|_| self.samples.is_none()).and_then(|_| {
                window_pair.map(|(left_w, right_w)| RateEdges {
                    left: left_w,
                    right: right_w,
                })
            });
            let point = Point {
                t,
                v,
                bounds,
                edges,
                interpolated,
                timing: false,
            };
            if self.increase {
                return Some(increase_point(point, at - from));
            }
            return Some(point);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A point at every sample read: the first a timing point, then each
    /// the rate from the sample before; a second sample at one time adds
    /// none, and a pair further apart than the gap allowed is a timing
    /// point.
    #[test]
    fn a_point_at_every_sample() {
        const S: u64 = 1_000_000_000;
        let ts = vec![S, 2 * S, 3 * S, 3 * S, 4 * S, 9 * S];
        let vals = vec![0u64, 10, 30, 30, 60, 100];
        let pts: Vec<Point> = CounterPairwiseRate::new(ts, vals, 9 * S)
            .max_gap(2 * S)
            .collect();
        let got: Vec<(u64, bool, f64)> = pts
            .iter()
            .map(|p| (p.t, p.timing, if p.timing { 0.0 } else { p.v }))
            .collect();
        assert_eq!(
            got,
            vec![
                (S, true, 0.0),
                (2 * S, false, 10.0),
                (3 * S, false, 20.0),
                (4 * S, false, 30.0),
                (9 * S, true, 0.0),
            ]
        );
    }

    // ---- Grid producer (RateMode::Grid) ----

    #[test]
    fn grid_rate_constant_counter_yields_constant_rate() {
        // Counter climbing 100/s, samples aligned on the grid.
        let ts = [0u64, 1_000_000_000, 2_000_000_000, 3_000_000_000];
        let vals = [0u64, 100, 200, 300];
        let pts: Vec<Point> = CounterGridRate::new(
            ts.to_vec(),
            &vals,
            0,             // start_ns (already snapped by the caller)
            3_000_000_000, // end_ns
            1_000_000_000, // step_ns
            1_000_000_000, // span_ns (classic: one step per point)
            None,          // windows
        )
        .collect();
        // Grid point t needs both edges (t-step, t) inside the sample range
        // [0, 3s]; t=0 has no left edge, so emit at t=1,2,3s.
        let times: Vec<u64> = pts.iter().map(|p| p.t).collect();
        assert_eq!(times, vec![1_000_000_000, 2_000_000_000, 3_000_000_000]);
        for p in &pts {
            assert!((p.v - 100.0).abs() < 1e-6, "t={} v={}", p.t, p.v);
        }
    }

    /// A hole in the samples: the rate still spans it, but says so.
    ///
    /// Reads at 3s, 4s, 5s, then nothing until 8s and 9s — a counter that went
    /// null for a stretch, which is what a device appearing at runtime or a
    /// partially-populated group produces. The 400 that accrued across the hole
    /// is real and the average over it is knowable, so points are still
    /// emitted; but nobody observed anything at 6s or 7s, so those points carry
    /// no band and are flagged.
    #[test]
    fn grid_rate_across_a_hole_declines_a_band_and_flags_the_points() {
        const S: u64 = 1_000_000_000;
        let ts = [3 * S, 4 * S, 5 * S, 8 * S, 9 * S];
        let vals = [100u64, 200, 300, 700, 800];
        // 50ms acquisition window ending at each sample.
        let windows: Vec<(u64, u64)> = ts.iter().map(|&t| (t - 50_000_000, t)).collect();

        let pts: Vec<Point> = CounterGridRate::new(
            ts.to_vec(),
            &vals,
            3 * S,
            9 * S,
            S,
            S,
            Some(windows.clone()),
        )
        .collect();

        let observed: Vec<(u64, bool, bool)> = pts
            .iter()
            .map(|p| (p.t / S, p.bounds.is_some(), p.interpolated))
            .collect();

        assert_eq!(
            observed,
            vec![
                // Adjacent reads either side: a band, no flag.
                (4, true, false),
                (5, true, false),
                // Inside the hole: value only.
                (6, false, true),
                (7, false, true),
                // t=8 is a real read, but its interval reaches back to 7s,
                // which nobody observed — so it is interpolated too.
                (8, false, true),
                // Both edges real again.
                (9, true, false),
            ],
        );

        // The values are unchanged by any of this: the hole-spanning points
        // still report the true average across it, 400 over 3s.
        let gap: Vec<f64> = pts.iter().filter(|p| p.interpolated).map(|p| p.v).collect();
        for v in gap {
            assert!((v - 400.0 / 3.0).abs() < 1e-6, "v={v}");
        }
    }

    /// A gapped series keeps its bands on the points that have them.
    ///
    /// `intervals` is all-or-nothing by construction and cannot express a
    /// partial set, so it goes `None` here — its documented, unchanged
    /// behaviour. `bands` is the lossless view the renderer reads, and
    /// `interpolated` says which points lost their band and why.
    #[test]
    fn a_hole_does_not_strip_bands_from_the_points_that_have_them() {
        use crate::promql::streaming::collect_to_matrix;
        use crate::promql::streaming::LabeledSeries;

        const S: u64 = 1_000_000_000;
        let ts = [3 * S, 4 * S, 5 * S, 8 * S, 9 * S];
        let vals = [100u64, 200, 300, 700, 800];
        let windows: Vec<(u64, u64)> = ts.iter().map(|&t| (t - 50_000_000, t)).collect();
        let pts: Vec<Point> = CounterGridRate::new(
            ts.to_vec(),
            &vals,
            3 * S,
            9 * S,
            S,
            S,
            Some(windows.clone()),
        )
        .collect();

        let series = vec![LabeledSeries::new(Default::default(), pts.into_iter())];
        let out = collect_to_matrix(series, Some("probe"));
        let m = &out[0];

        assert!(
            m.intervals.is_none(),
            "the legacy all-or-nothing field cannot carry a partial set"
        );
        let bands = m
            .bands
            .as_ref()
            .expect("bands present when any point has one");
        assert_eq!(bands.len(), m.values.len(), "parallel to values");
        let present: Vec<bool> = bands.iter().map(|b| b.is_some()).collect();
        assert_eq!(
            present,
            vec![true, true, false, false, false, true],
            "bands survive on the observed points"
        );
        assert_eq!(
            m.interpolated.as_deref(),
            Some(&[false, false, true, true, true, false][..]),
            "and the gap points say why theirs are missing"
        );
    }

    /// The no-band invariant has to survive the operators.
    ///
    /// Found by rendering a real chart: `sum(irate(a)) / sum(irate(b))` over a
    /// series with a hole drew an uncertainty band straight across it, because
    /// `combine_bounds` derived one from the operand that still had a band and
    /// treated the unobserved one as exact. The flag alone is not enough — a
    /// consumer that trusts `bounds` would have shown a confident band over an
    /// interval nobody watched.
    #[test]
    fn combining_with_an_interpolated_operand_drops_the_band() {
        use crate::promql::streaming::{matrix_matrix_op, BinOp, Join, LabeledSeries, MatchSpec};

        let banded = Point {
            t: 1,
            v: 10.0,
            bounds: Some((9.0, 11.0)),
            edges: None,
            interpolated: false,
            timing: false,
        };
        let hole = Point {
            t: 1,
            v: 2.0,
            bounds: None,
            edges: None,
            interpolated: true,
            timing: false,
        };

        let left: Vec<LabeledSeries<'_>> = vec![LabeledSeries::new(
            Default::default(),
            std::iter::once(banded),
        )];
        let right: Vec<LabeledSeries<'_>> = vec![LabeledSeries::new(
            Default::default(),
            std::iter::once(hole),
        )];

        let out = matrix_matrix_op(
            left,
            right,
            BinOp::Div,
            MatchSpec::Default,
            &[],
            Join::Exact,
            0,
        )
        .expect("one-to-one");
        let pts: Vec<Point> = out.into_iter().next().unwrap().iter.collect();

        assert_eq!(pts.len(), 1);
        assert!(pts[0].interpolated, "the hole taints the combination");
        assert_eq!(
            pts[0].bounds, None,
            "and takes the band with it — a band derived from only the observed \
             operand claims a precision the result does not have"
        );
    }

    /// The strict rule must not disturb the ordinary offset-grid case.
    ///
    /// A grid edge landing between two ADJACENT reads is legitimately described
    /// by an interpolation between their windows — that is not a hole, and
    /// stripping its band would remove uncertainty bands from most queries.
    #[test]
    fn grid_rate_offset_from_the_samples_still_carries_a_band() {
        const S: u64 = 1_000_000_000;
        let ts = [500_000_000u64, 1_500_000_000, 2_500_000_000];
        let vals = [0u64, 100, 200];
        let windows: Vec<(u64, u64)> = ts.iter().map(|&t| (t - 50_000_000, t)).collect();

        let pts: Vec<Point> =
            CounterGridRate::new(ts.to_vec(), &vals, 0, 3 * S, S, S, Some(windows.clone()))
                .collect();

        // t=2s is interior; t=3s is past the last read, held (see
        // `a_rate_is_held_at_the_end_of_the_range`), and carries the last
        // span's real windows.
        assert_eq!(pts.len(), 2);
        for p in &pts {
            assert!(
                p.bounds.is_some(),
                "an edge between adjacent reads is not a hole"
            );
            assert!(!p.interpolated);
        }
    }

    /// At the end of the range, a series whose last sample falls between
    /// the grid's points is held for its spacing: the point past it is the
    /// rate over the same span ending at that sample. A series that stops
    /// earlier in the range is not held.
    #[test]
    fn a_rate_is_held_at_the_end_of_the_range() {
        const S: u64 = 1_000_000_000;
        // 100/s, then 300/s over the last second.
        let ts = [500_000_000u64, 1_500_000_000, 2_500_000_000, 3_500_000_000];
        let vals = [0u64, 100, 200, 500];
        let pts: Vec<(u64, f64)> = CounterGridRate::new(ts.to_vec(), &vals, 0, 4 * S, S, S, None)
            .map(|p| (p.t, p.v))
            .collect();
        // 3.5 s is within a spacing of the end (4 s): the point at 4 s is the
        // rate over [2.5, 3.5].
        assert_eq!(pts.last(), Some(&(4 * S, 300.0)), "{pts:?}");

        // Over a longer range the series stopped: no point past 3.5 s.
        let pts: Vec<u64> = CounterGridRate::new(ts.to_vec(), &vals, 0, 6 * S, S, S, None)
            .map(|p| p.t)
            .collect();
        assert_eq!(pts.last(), Some(&(3 * S)), "{pts:?}");
    }

    #[test]
    fn grid_rate_interpolates_between_offset_samples() {
        // Samples offset 0.5s from the grid; the process is a constant 100/s.
        // Only t=2s has both edges (1s, 2s) inside the sample range [0.5, 2.5],
        // and interpolation must recover 100/s there — the case that
        // distinguishes Grid from a naive per-window sum.
        let ts = [500_000_000u64, 1_500_000_000, 2_500_000_000];
        let vals = [0u64, 100, 200];
        let pts: Vec<Point> = CounterGridRate::new(
            ts.to_vec(),
            &vals,
            0,
            3_000_000_000,
            1_000_000_000,
            1_000_000_000,
            None,
        )
        .collect();
        // t=2s is the interior point; t=3s is held past the last sample, at
        // the end of the range (`a_rate_is_held_at_the_end_of_the_range`).
        assert_eq!(pts.len(), 2, "the interior point and the held one");
        assert_eq!(pts[0].t, 2_000_000_000);
        // V(2s)=150 (interp 1.5→2.5), V(1s)=50 (interp 0.5→1.5) → 100/s.
        assert!((pts[0].v - 100.0).abs() < 1e-6, "v={}", pts[0].v);
    }

    #[test]
    fn grid_rate_handles_counter_reset() {
        // Reset between idx 1 and 2 (100 → 50): reset-adjusted increments are
        // 100, 50, 100 over 1s each.
        let ts = [0u64, 1_000_000_000, 2_000_000_000, 3_000_000_000];
        let vals = [0u64, 100, 50, 150];
        let pts: Vec<Point> = CounterGridRate::new(
            ts.to_vec(),
            &vals,
            0,
            3_000_000_000,
            1_000_000_000,
            1_000_000_000,
            None,
        )
        .collect();
        let vs: Vec<f64> = pts.iter().map(|p| p.v).collect();
        assert_eq!(vs.len(), 3);
        assert!((vs[0] - 100.0).abs() < 1e-6, "{vs:?}");
        assert!((vs[1] - 50.0).abs() < 1e-6, "{vs:?}");
        assert!((vs[2] - 100.0).abs() < 1e-6, "{vs:?}");
    }

    /// The first evaluation point may coincide exactly with the first sample,
    /// and the point that measures across from it must still be emitted.
    ///
    /// This is the normal case when the points come from a series' own rows,
    /// so an interpolation that demanded a strictly-earlier sample would drop
    /// the first value of every such query.
    #[test]
    fn a_first_point_on_the_first_sample_still_yields_the_next_rate() {
        const S: u64 = 1_000_000_000;
        let ts = [1_500_000_000u64, 4_500_000_000, 10_500_000_000];
        let vals = [1u64, 7, 19];
        let points: std::sync::Arc<[u64]> =
            vec![1_500_000_000u64, 4_500_000_000, 10_500_000_000].into();
        let pts: Vec<Point> = CounterGridRate::new(ts.to_vec(), &vals, 0, 14 * S, S, S, None)
            .at_points(points)
            .collect();
        let times: Vec<u64> = pts.iter().map(|p| p.t).collect();
        assert_eq!(times, vec![4_500_000_000, 10_500_000_000], "got {times:?}");
    }

    /// Explicit evaluation points land exactly where asked, even when they
    /// are IRREGULARLY spaced, and each value covers the gap it follows.
    ///
    /// Irregularity is the reason this mode exists. A slow sampler's readings
    /// are not evenly spaced — measured 30 s apart and then 60 s apart on a
    /// real recording — so no uniform grid can sit on them at any step or
    /// phase. Evaluating on the grid instead forces the slow operand to be
    /// held or interpolated between real readings, and whatever it is combined
    /// with inherits that as uncertainty.
    #[test]
    fn explicit_points_are_honoured_including_irregular_spacing() {
        const S: u64 = 1_000_000_000;
        // A counter climbing by 100/s, sampled every second.
        let ts: Vec<u64> = (0..=10).map(|i| i * S).collect();
        let vals: Vec<u64> = (0..=10).map(|i| i * 100).collect();

        // 30 s / 60 s in miniature: gaps of 2 s then 4 s.
        let points: std::sync::Arc<[u64]> = vec![2 * S, 4 * S, 8 * S].into();
        let pts: Vec<Point> = CounterGridRate::new(ts.to_vec(), &vals, 0, 10 * S, S, S, None)
            .at_points(points)
            .collect();

        let times: Vec<u64> = pts.iter().map(|p| p.t).collect();
        assert_eq!(
            times,
            vec![4 * S, 8 * S],
            "values land on the supplied points; the first has no predecessor \
             to measure a rate from, exactly as the grid's start does"
        );

        // The rate is constant, so an uneven gap must not distort it — that is
        // what proves the divisor is the ACTUAL gap and not a fixed span.
        for p in &pts {
            assert!(
                (p.v - 100.0).abs() < 1e-6,
                "a steady 100/s counter must read 100/s over any gap, got {}",
                p.v
            );
        }
    }

    /// A span wider than the step smooths each value without moving the
    /// points.
    #[test]
    fn a_wider_span_smooths_without_moving_the_points() {
        // A deliberately jagged counter: +0, +200, +0, +200 …
        let ts: Vec<u64> = (0..=6).map(|i| i * 1_000_000_000).collect();
        let vals: [u64; 7] = [0, 0, 200, 200, 400, 400, 600];

        let at = |span: u64| -> Vec<Point> {
            CounterGridRate::new(
                ts.to_vec(),
                &vals,
                0,
                6_000_000_000,
                1_000_000_000,
                span,
                None,
            )
            .collect()
        };

        let narrow = at(1_000_000_000);
        let wide = at(2_000_000_000);

        // Points are on the same grid either way — only their VALUES differ.
        let narrow_t: Vec<u64> = narrow.iter().map(|p| p.t).collect();
        let wide_t: Vec<u64> = wide.iter().map(|p| p.t).collect();
        assert_eq!(
            narrow_t.iter().filter(|t| wide_t.contains(t)).count(),
            wide_t.len(),
            "a wider span must not relocate the grid: narrow={narrow_t:?} \
             wide={wide_t:?}"
        );

        let spread = |pts: &[Point]| -> f64 {
            let v: Vec<f64> = pts.iter().map(|p| p.v).collect();
            let mean = v.iter().sum::<f64>() / v.len() as f64;
            (v.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / v.len() as f64).sqrt()
        };

        assert!(
            spread(&wide) < spread(&narrow),
            "a wider span must smooth: narrow spread {:.1}, wide spread {:.1}",
            spread(&narrow),
            spread(&wide)
        );
    }

    #[test]
    fn grid_rate_derives_bounds_from_interpolated_windows() {
        let ts = [1_000_000_000u64, 2_000_000_000, 3_000_000_000];
        let vals = [0u64, 100, 200];
        // Per-sample acquisition windows (begin, end).
        let windows = [
            (1_000_000_000u64, 1_020_000_000u64),
            (1_980_000_000u64, 2_000_000_000u64),
            (2_980_000_000u64, 3_000_000_000u64),
        ];
        let pts: Vec<Point> = CounterGridRate::new(
            ts.to_vec(),
            &vals,
            0,
            3_000_000_000,
            1_000_000_000,
            1_000_000_000,
            Some(windows.to_vec()),
        )
        .collect();
        // t=1s dropped (left edge 0 precedes first sample); emit t=2s, t=3s.
        assert_eq!(
            pts.iter().map(|p| p.t).collect::<Vec<_>>(),
            vec![2_000_000_000, 3_000_000_000]
        );
        let p = pts[0]; // t=2s, interval [1s, 2s]
        assert!((p.v - 100.0).abs() < 1e-6, "nominal {}", p.v);
        let (lo, hi) = p.bounds.expect("grid bounds present");
        // increase=100; elapsed_max=(2.00-1.00)=1.0s → 100;
        // elapsed_min=(1.98-1.02)=0.96s → 104.17. Band widened to contain 100.
        assert!((lo - 100.0).abs() < 0.05, "lo {lo}");
        assert!((hi - 104.1667).abs() < 0.05, "hi {hi}");
        assert!(lo <= p.v && p.v <= hi);
    }

    /// A `rate`'s window reaching before the first sample starts at it:
    /// points from the first grid tick after the first sample, each over the
    /// time it has samples for. Without `over_range`, such points are not
    /// emitted.
    #[test]
    fn a_range_window_starts_at_the_first_sample() {
        const S: u64 = 1_000_000_000;
        let ts: Vec<u64> = (0..=6).map(|i| i * S).collect();
        // 10/s for 4 s, then 20/s.
        let vals = [0u64, 10, 20, 30, 40, 60, 80];
        let rate = || CounterGridRate::new(ts.clone(), &vals, S, 6 * S, S, 3 * S, None);
        let got: Vec<(u64, f64)> = rate().over_range(S).map(|p| (p.t, p.v)).collect();
        let want = [
            (S, 10.0),
            (2 * S, 10.0),
            (3 * S, 10.0),
            (4 * S, 10.0),
            (5 * S, 40.0 / 3.0),
            (6 * S, 50.0 / 3.0),
        ];
        assert_eq!(got.len(), want.len(), "{got:?}");
        for ((t, v), (wt, wv)) in got.iter().zip(want) {
            assert_eq!(*t, wt);
            assert!((v - wv).abs() < 1e-9, "{got:?}");
        }
        let without: Vec<u64> = rate().map(|p| p.t).collect();
        assert_eq!(without, vec![3 * S, 4 * S, 5 * S, 6 * S]);
    }

    /// At samples: a point at every sample read, each the rate over the
    /// `[range]` before it, interpolated at its left edge, with a band and
    /// no edges; the first, whose window holds no other sample, is a timing
    /// point.
    #[test]
    fn at_samples_emits_a_point_at_every_sample() {
        const S: u64 = 1_000_000_000;
        let ts: Vec<u64> = (0..=6).map(|i| i * S).collect();
        let vals = [0u64, 10, 20, 30, 40, 60, 80];
        let windows: Vec<(u64, u64)> = ts.iter().map(|t| (t.saturating_sub(S / 100), *t)).collect();
        let pts: Vec<Point> = CounterGridRate::new(
            ts.clone(),
            &vals,
            3 * S + S / 2,
            6 * S,
            S,
            S + S / 2,
            Some(windows),
        )
        .over_range(S)
        .at_samples()
        .collect();
        assert!(pts[0].timing && pts[0].t == 0, "{pts:?}");
        let pts = &pts[1..];
        let got: Vec<(u64, f64)> = pts.iter().map(|p| (p.t, p.v)).collect();
        // At 1 s the window starts at 0 s; at 5 s: (60 - 35) / 1.5; at 6 s:
        // (80 - 50) / 1.5.
        let want = [
            (S, 10.0),
            (2 * S, 10.0),
            (3 * S, 10.0),
            (4 * S, 10.0),
            (5 * S, 25.0 / 1.5),
            (6 * S, 20.0),
        ];
        assert_eq!(got.len(), want.len(), "{got:?}");
        for ((t, v), (wt, wv)) in got.iter().zip(want) {
            assert_eq!(*t, wt);
            assert!((v - wv).abs() < 1e-9, "{got:?}");
        }
        assert!(
            pts.iter().all(|p| p.bounds.is_some() && p.edges.is_none()),
            "{pts:?}"
        );
    }

    // Note: the interpolated-window bounds convention (Grid) supersedes the old
    // whole-window `CounterRate` bounds tests, which were retired with that
    // producer. `grid_rate_derives_bounds_from_interpolated_windows` above is
    // the replacement coverage.
}
