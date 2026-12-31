//! Gauge-side streaming producers.
//!
//! All own their sample vectors and emit `f64` values at step-aligned
//! timestamps. State is the cursor plus, for the windowed forms, the indices
//! into the samples — no buffering beyond the input itself.
//!
//! * [`GaugeStepGrid`] — bare `metric{matchers}` selector at each tick,
//!   subject to the staleness rule.
//! * [`GaugeAvgOverTime`] — `avg_over_time(metric[range])`.
//! * [`GaugeIdelta`] — `idelta(metric[range])`, last-two-samples delta.
//! * [`GaugeDeriv`] — `deriv(metric[range])`, least-squares slope of a
//!   gauge's or a counter's values.
//! * [`GaugeRangeFn`] — `delta`, `changes`, `resets` and `predict_linear`
//!   of a gauge's or a counter's values, and a window's sample count.

use super::Point;
use crate::types::GaugeValues;

/// Where a gauge producer places its output points, and how it advances.
///
/// All four gauge producers share this so a query mixing them stays
/// self-consistent: a binary op joins its two sides ON TIMESTAMP, so two
/// producers that place points differently would simply fail to intersect and
/// yield an empty series rather than a wrong one.
///
/// Three modes, in precedence order:
///
/// * `points` — the caller supplied explicit evaluation timestamps
///   ([`crate::QueryOptions::eval_timestamps`]). Used to land values on a slow
///   source's real readings, which are not evenly spaced and so cannot be hit
///   by any uniform grid.
/// * `raw` ([`crate::RateMode::Raw`]) — walk the actual sample timestamps, so
///   gauge output lands on the same instants as counter `rate`/`irate` and
///   series-op-series (e.g. `x / cpu_cores`) aligns.
/// * grid ([`crate::RateMode::Grid`], the PromQL default) — walk
///   `start + k·step`.
pub(crate) struct Placement {
    raw: bool,
    /// The range's start: explicit points before it are not evaluated.
    start_ns: u64,
    cursor_ns: u64,
    pub(crate) step_ns: u64,
    /// The grid's next step would pass the last nanosecond.
    done: bool,
    raw_idx: usize,
    points: Option<(std::sync::Arc<[u64]>, usize)>,
}

impl Placement {
    fn new(raw: bool, start_ns: u64, step_ns: u64) -> Self {
        Self {
            raw,
            start_ns,
            cursor_ns: start_ns,
            step_ns,
            done: false,
            raw_idx: 0,
            points: None,
        }
    }

    fn at_points(mut self, points: std::sync::Arc<[u64]>) -> Self {
        self.points = Some((points, 0));
        self
    }

    /// The next evaluation timestamp, or `None` when exhausted (past `end_ns`,
    /// out of points/samples, or grid with `step_ns == 0` or past the last
    /// nanosecond).
    fn next(&mut self, timestamps: &[u64], end_ns: u64) -> Option<u64> {
        if let Some((points, idx)) = &mut self.points {
            loop {
                let t = *points.get(*idx)?;
                *idx += 1;
                if t >= self.start_ns {
                    return (t <= end_ns).then_some(t);
                }
            }
        }
        if self.raw {
            let t = *timestamps.get(self.raw_idx)?;
            self.raw_idx += 1;
            return (t <= end_ns).then_some(t);
        }
        if self.done || self.step_ns == 0 || self.cursor_ns > end_ns {
            return None;
        }
        let t = self.cursor_ns;
        // An overflow ends the placement: `end_ns` may itself be `u64::MAX`
        // (a query end past the last nanosecond saturates to it), which a
        // saturated cursor would never pass.
        match self.cursor_ns.checked_add(self.step_ns) {
            Some(next) => self.cursor_ns = next,
            None => self.done = true,
        }
        Some(t)
    }
}

/// A producer that can be told where to place its points. Implemented by
/// every gauge producer so the dispatcher can apply the caller's explicit
/// timestamps uniformly, without caring which one it holds. See [`Placement`].
pub(crate) trait AtPoints: Sized {
    fn at_points(self, points: std::sync::Arc<[u64]>) -> Self;
}

macro_rules! impl_at_points {
    ($($t:ident),+ $(,)?) => {$(
        impl AtPoints for $t {
            fn at_points(mut self, points: std::sync::Arc<[u64]>) -> Self {
                self.place = self.place.at_points(points);
                self
            }
        }
    )+};
}

impl_at_points!(
    GaugeStepGrid,
    GaugeOverTime,
    GaugeIdelta,
    GaugeDeriv,
    GaugeRangeFn,
    ValuesIrate
);

/// Value `i` of a gauge series, as an `f64`: an integer gauge's converted,
/// a float gauge's as stored.
fn value_at(values: &GaugeValues, i: usize) -> f64 {
    values
        .get_f64(i)
        .expect("a series has as many values as timestamps")
}

pub struct GaugeStepGrid {
    timestamps: Vec<u64>,
    values: GaugeValues,
    end_ns: u64,
    staleness_ns: u64,
    place: Placement,
    /// Each point's value is the time in seconds of the sample behind it.
    sample_times: bool,
}

impl GaugeStepGrid {
    /// Give each point the time in seconds of the sample behind it as its
    /// value, in place of the sample's value (`timestamp(v)`).
    pub(crate) fn with_sample_times(mut self) -> Self {
        self.sample_times = true;
        self
    }

    pub fn new(
        timestamps: Vec<u64>,
        values: GaugeValues,
        start_ns: u64,
        end_ns: u64,
        step_ns: u64,
        staleness_ns: u64,
        raw: bool,
    ) -> Self {
        Self {
            timestamps,
            values,
            end_ns,
            staleness_ns,
            place: Placement::new(raw, start_ns, step_ns),
            sample_times: false,
        }
    }
}

impl Iterator for GaugeStepGrid {
    type Item = Point;

    fn next(&mut self) -> Option<Point> {
        loop {
            let t = self.place.next(&self.timestamps, self.end_ns)?;

            let hi = self.timestamps.partition_point(|&ts| ts <= t);
            if hi == 0 {
                continue;
            }
            let ts = self.timestamps[hi - 1];
            let val = value_at(&self.values, hi - 1);
            if t.saturating_sub(ts) > self.staleness_ns {
                continue;
            }
            let val = if self.sample_times {
                crate::time::secs(ts)
            } else {
                val
            };
            return Some(Point::at(t, val));
        }
    }
}

/// The aggregation of a `*_over_time` function over the values of a
/// window, as Prometheus defines it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum OverTime {
    Avg,
    Min,
    Max,
    Sum,
    Count,
    Last,
    Present,
    /// Population variance.
    StdVar,
    /// Population standard deviation.
    StdDev,
    /// `quantile_over_time(q, ..)`.
    Quantile(f64),
}

impl OverTime {
    /// The aggregation of the `*_over_time` function `name`, other than
    /// `quantile_over_time`, which takes its quantile as an argument.
    pub(crate) fn of(name: &str) -> Option<Self> {
        Some(match name {
            "avg_over_time" => Self::Avg,
            "min_over_time" => Self::Min,
            "max_over_time" => Self::Max,
            "sum_over_time" => Self::Sum,
            "count_over_time" => Self::Count,
            "last_over_time" => Self::Last,
            "present_over_time" => Self::Present,
            "stdvar_over_time" => Self::StdVar,
            "stddev_over_time" => Self::StdDev,
            _ => return None,
        })
    }

    /// The aggregation of `values`, which is not empty, as Prometheus
    /// computes each: sums, means and variances with its Kahan-Neumaier
    /// compensation (an infinite sum ends the compensation, and a mean
    /// whose sum overflows is taken incrementally), the variance by
    /// Welford's method, so a constant window's is 0. `min` and `max` leave
    /// out NaN unless every value is NaN. A quantile below 0 is -inf, above
    /// 1 +inf, and NaN for a NaN quantile; otherwise it interpolates
    /// linearly between the values either side of rank `q·(n − 1)`, NaN
    /// sorting first, and is the lower value where the rank is whole or the
    /// two are the same.
    pub(crate) fn reduce(self, values: &[f64]) -> f64 {
        let n = values.len() as f64;
        match self {
            Self::Avg => mean(values),
            Self::Min => values.iter().copied().fold(f64::NAN, f64::min),
            Self::Max => values.iter().copied().fold(f64::NAN, f64::max),
            Self::Sum => {
                let (sum, c) = values
                    .iter()
                    .fold((0.0, 0.0), |(sum, c), &v| kahan_inc(v, sum, c));
                if sum.is_infinite() {
                    sum
                } else {
                    sum + c
                }
            }
            Self::Count => n,
            Self::Last => *values.last().expect("not empty"),
            Self::Present => 1.0,
            Self::StdVar | Self::StdDev => {
                let var = variance(values);
                if self == Self::StdDev {
                    var.sqrt()
                } else {
                    var
                }
            }
            Self::Quantile(q) => {
                if q.is_nan() {
                    return f64::NAN;
                }
                if q < 0.0 {
                    return f64::NEG_INFINITY;
                }
                if q > 1.0 {
                    return f64::INFINITY;
                }
                let mut sorted = values.to_vec();
                sorted.sort_by(|a, b| match (a.is_nan(), b.is_nan()) {
                    (true, false) => std::cmp::Ordering::Less,
                    (false, true) => std::cmp::Ordering::Greater,
                    _ => a.total_cmp(b),
                });
                let rank = q * (n - 1.0);
                let lower = rank.floor() as usize;
                let upper = (lower + 1).min(sorted.len() - 1);
                let weight = rank - rank.floor();
                let (lo, hi) = (sorted[lower], sorted[upper]);
                if weight == 0.0 || lo.to_bits() == hi.to_bits() {
                    return lo;
                }
                lo * (1.0 - weight) + hi * weight
            }
        }
    }
}

/// `inc` added to the compensated sum `(sum, c)`: Prometheus's
/// `kahansum.Inc`.
fn kahan_inc(inc: f64, sum: f64, mut c: f64) -> (f64, f64) {
    let t = sum + inc;
    if t.is_infinite() {
        c = 0.0;
    } else if sum.abs() >= inc.abs() {
        c += (sum - t) + inc;
    } else {
        c += (inc - t) + sum;
    }
    (t, c)
}

/// The mean of `values` as Prometheus's `avg_over_time` takes it: a
/// compensated sum over the count, and an incremental mean from the point
/// the sum overflows.
fn mean(values: &[f64]) -> f64 {
    let (mut sum, mut c, mut mean, mut count) = (0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64);
    let mut incremental = false;
    for &f in values {
        count += 1.0;
        if !incremental {
            let (new_sum, new_c) = kahan_inc(f, sum, c);
            if count == 1.0 || !new_sum.is_infinite() {
                (sum, c) = (new_sum, new_c);
                continue;
            }
            incremental = true;
            mean = sum / (count - 1.0);
            c /= count - 1.0;
        }
        let q = (count - 1.0) / count;
        (mean, c) = kahan_inc(f / count, q * mean, q * c);
    }
    if incremental {
        mean + c
    } else {
        sum / count + c / count
    }
}

/// The population variance of `values` as Prometheus's
/// `stdvar_over_time` takes it: Welford's method with compensated sums.
fn variance(values: &[f64]) -> f64 {
    let (mut count, mut mean, mut c_mean, mut aux, mut c_aux) = (0.0, 0.0, 0.0, 0.0, 0.0);
    for &f in values {
        count += 1.0;
        let delta = f - (mean + c_mean);
        (mean, c_mean) = kahan_inc(delta / count, mean, c_mean);
        (aux, c_aux) = kahan_inc(delta * (f - (mean + c_mean)), aux, c_aux);
    }
    (aux + c_aux) / count
}

/// A `*_over_time` function of a series: at each evaluation time `t`, the
/// aggregation of its values stamped in `[t − range, t]`, both ends
/// included, each counted once. A window with no value gives no point; one
/// holding an interpolated value gives an interpolated point.
pub struct GaugeOverTime {
    timestamps: Vec<u64>,
    values: Vec<f64>,
    interpolated: Vec<bool>,
    end_ns: u64,
    range_ns: u64,
    agg: OverTime,
    place: Placement,
}

impl GaugeOverTime {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        timestamps: Vec<u64>,
        values: Vec<f64>,
        interpolated: Vec<bool>,
        start_ns: u64,
        end_ns: u64,
        step_ns: u64,
        range_ns: u64,
        raw: bool,
        agg: OverTime,
    ) -> Self {
        Self {
            timestamps,
            values,
            interpolated,
            end_ns,
            range_ns,
            agg,
            place: Placement::new(raw, start_ns, step_ns),
        }
    }

    /// A gauge's values as `f64`.
    pub(crate) fn gauge_values(values: &GaugeValues) -> Vec<f64> {
        (0..values.len()).map(|i| value_at(values, i)).collect()
    }
}

impl Iterator for GaugeOverTime {
    type Item = Point;

    fn next(&mut self) -> Option<Point> {
        loop {
            let t = self.place.next(&self.timestamps, self.end_ns)?;

            let window_start = t.saturating_sub(self.range_ns);
            let lo = self.timestamps.partition_point(|&ts| ts < window_start);
            let hi = self.timestamps.partition_point(|&ts| ts <= t);
            if hi == lo {
                continue;
            }
            let mut p = Point::at(t, self.agg.reduce(&self.values[lo..hi]));
            p.interpolated = self
                .interpolated
                .get(lo..hi)
                .is_some_and(|f| f.iter().any(|x| *x));
            return Some(p);
        }
    }
}

pub struct GaugeIdelta {
    timestamps: Vec<u64>,
    values: GaugeValues,
    end_ns: u64,
    range_ns: u64,
    place: Placement,
}

impl GaugeIdelta {
    pub fn new(
        timestamps: Vec<u64>,
        values: GaugeValues,
        start_ns: u64,
        end_ns: u64,
        step_ns: u64,
        range_ns: u64,
        raw: bool,
    ) -> Self {
        Self {
            timestamps,
            values,
            end_ns,
            range_ns,
            place: Placement::new(raw, start_ns, step_ns),
        }
    }
}

impl Iterator for GaugeIdelta {
    type Item = Point;

    fn next(&mut self) -> Option<Point> {
        loop {
            let t = self.place.next(&self.timestamps, self.end_ns)?;

            let window_start = t.saturating_sub(self.range_ns);
            let lo = self.timestamps.partition_point(|&ts| ts < window_start);
            let hi = self.timestamps.partition_point(|&ts| ts <= t);
            if hi.saturating_sub(lo) < 2 {
                // In raw mode, a sample with no value is a timing point: a
                // join holds the next point for the gap from it.
                if self.place.raw {
                    return Some(Point::timing_at(t));
                }
                continue;
            }
            let cur = value_at(&self.values, hi - 1);
            let prev = value_at(&self.values, hi - 2);
            return Some(Point::at(t, cur - prev));
        }
    }
}

pub struct GaugeDeriv {
    timestamps: Vec<u64>,
    values: Vec<f64>,
    /// Per value, whether it is interpolated ([`Point::interpolated`]);
    /// empty for none.
    interpolated: Vec<bool>,
    end_ns: u64,
    range_ns: u64,
    place: Placement,
}

impl GaugeDeriv {
    pub fn new(
        timestamps: Vec<u64>,
        values: Vec<f64>,
        start_ns: u64,
        end_ns: u64,
        step_ns: u64,
        range_ns: u64,
        raw: bool,
    ) -> Self {
        Self {
            timestamps,
            values,
            interpolated: Vec::new(),
            end_ns,
            range_ns,
            place: Placement::new(raw, start_ns, step_ns),
        }
    }

    /// Mark a point interpolated where a value in its window is: `flags`
    /// has one per value.
    pub(crate) fn with_interpolated(mut self, flags: Vec<bool>) -> Self {
        self.interpolated = flags;
        self
    }
}

impl Iterator for GaugeDeriv {
    type Item = Point;

    /// The least-squares slope, per second, of the samples in
    /// `[t - range, t]`; no point where there are fewer than two.
    fn next(&mut self) -> Option<Point> {
        loop {
            let t = self.place.next(&self.timestamps, self.end_ns)?;

            let window_start = t.saturating_sub(self.range_ns);
            let lo = self.timestamps.partition_point(|&ts| ts < window_start);
            let hi = self.timestamps.partition_point(|&ts| ts <= t);
            if hi.saturating_sub(lo) < 2 {
                // In raw mode, a sample with no value is a timing point: a
                // join holds the next point for the gap from it.
                if self.place.raw {
                    return Some(Point::timing_at(t));
                }
                continue;
            }

            let n = (hi - lo) as f64;
            let mut sum_x = 0.0_f64;
            let mut sum_y = 0.0_f64;
            let mut sum_xy = 0.0_f64;
            let mut sum_x2 = 0.0_f64;
            // `x` in seconds from `t` and `y` from the first value: from the
            // epoch, `x * x` is near 3e18 and the denominator below cancels
            // to nothing, and a large counter loses the slope the same way.
            let y0 = self.values[lo];
            for i in lo..hi {
                // `ts - t` wrapping, read as signed, which is what a release
                // build of the signed subtraction gave: that panicked in a
                // debug build for a time past `i64::MAX` ns. Where `t - ts`
                // passes 2^63 ns (a range over 292 years) `x` is 2^64 ns too
                // large; when every sample in the window is that far back
                // each `x` moves by the same amount and the slope stays.
                let x = self.timestamps[i].wrapping_sub(t) as i64 as f64 / 1e9;
                let y = self.values[i] - y0;
                sum_x += x;
                sum_y += y;
                sum_xy += x * y;
                sum_x2 += x * x;
            }
            let denom = n * sum_x2 - sum_x * sum_x;
            let slope = if denom.abs() < 1e-10 {
                0.0
            } else {
                (n * sum_xy - sum_x * sum_y) / denom
            };
            let mut p = Point::at(t, slope);
            p.interpolated = self
                .interpolated
                .get(lo..hi)
                .is_some_and(|f| f.iter().any(|x| *x));
            return Some(p);
        }
    }
}

/// `irate` of a series of values taken as a counter's samples (the points
/// of a subquery): at each evaluation time `t`, the rate between the last
/// two values stamped in `[t − range_ns, t]`. A decrease between them is a
/// reset, the later value the increase, as Prometheus's `irate` takes it.
/// No point where the window holds fewer than two values; a point is
/// interpolated where either value is.
pub struct ValuesIrate {
    timestamps: Vec<u64>,
    values: Vec<f64>,
    interpolated: Vec<bool>,
    end_ns: u64,
    range_ns: u64,
    place: Placement,
}

impl ValuesIrate {
    pub(crate) fn new(
        timestamps: Vec<u64>,
        values: Vec<f64>,
        interpolated: Vec<bool>,
        start_ns: u64,
        end_ns: u64,
        step_ns: u64,
        range_ns: u64,
    ) -> Self {
        Self {
            timestamps,
            values,
            interpolated,
            end_ns,
            range_ns,
            place: Placement::new(false, start_ns, step_ns),
        }
    }
}

impl Iterator for ValuesIrate {
    type Item = Point;

    fn next(&mut self) -> Option<Point> {
        loop {
            let t = self.place.next(&self.timestamps, self.end_ns)?;
            let window_start = t.saturating_sub(self.range_ns);
            let lo = self.timestamps.partition_point(|&ts| ts < window_start);
            let hi = self.timestamps.partition_point(|&ts| ts <= t);
            if hi.saturating_sub(lo) < 2 {
                continue;
            }
            let (prev, cur) = (self.values[hi - 2], self.values[hi - 1]);
            let increase = if cur < prev { cur } else { cur - prev };
            let secs = (self.timestamps[hi - 1] - self.timestamps[hi - 2]) as f64 / 1e9;
            let mut p = Point::at(t, increase / secs);
            p.interpolated = self
                .interpolated
                .get(hi - 2..hi)
                .is_some_and(|f| f.iter().any(|x| *x));
            return Some(p);
        }
    }
}

/// A function of the values in a window, read from a gauge or a counter as
/// they are (no reset handling), as PromQL computes it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum RangeFn {
    /// `delta`: the last value less the first, extrapolated to the window's
    /// edges as Prometheus's `extrapolatedRate` does for a gauge.
    Delta,
    /// `changes`: how many times the value differs from the one before it.
    Changes,
    /// `resets`: how many times the value is below the one before it.
    Resets,
    /// `predict_linear(v, s)`: the least-squares line through the window,
    /// evaluated `s` seconds after the point's time.
    PredictLinear(f64),
    /// How many samples the window holds (`absent_over_time` reads it).
    Count,
}

impl RangeFn {
    /// The function `name` names, but for `predict_linear`'s offset and
    /// the count, which have no name of their own.
    pub(crate) fn of(name: &str) -> Option<Self> {
        Some(match name {
            "delta" => Self::Delta,
            "changes" => Self::Changes,
            "resets" => Self::Resets,
            _ => return None,
        })
    }

    /// The fewest samples a window needs for a value: two for a difference
    /// or a line, one for a count.
    fn min_samples(self) -> usize {
        match self {
            Self::Delta | Self::PredictLinear(_) => 2,
            Self::Changes | Self::Resets | Self::Count => 1,
        }
    }

    /// The function over the samples `(ts, vs)` of window `[t - range, t]`,
    /// at least [`Self::min_samples`] of them.
    fn eval(self, ts: &[u64], vs: &[f64], t: u64, range_ns: u64) -> f64 {
        match self {
            Self::Count => vs.len() as f64,
            Self::Changes => vs
                .windows(2)
                .filter(|w| w[1] != w[0] && !(w[1].is_nan() && w[0].is_nan()))
                .count() as f64,
            Self::Resets => vs.windows(2).filter(|w| w[1] < w[0]).count() as f64,
            Self::Delta => {
                // `extrapolatedRate` with `isCounter` and `isRate` false.
                let secs = |ns: u64| ns as f64 / 1e9;
                let (first, last) = (ts[0], ts[ts.len() - 1]);
                let sampled = secs(last - first);
                let delta = vs[vs.len() - 1] - vs[0];
                if sampled == 0.0 {
                    return delta;
                }
                let average = sampled / (vs.len() - 1) as f64;
                let threshold = average * 1.1;
                let to_start = secs(first - t.saturating_sub(range_ns));
                let to_end = secs(t - last);
                let mut interval = sampled;
                interval += if to_start >= threshold {
                    average / 2.0
                } else {
                    to_start
                };
                interval += if to_end >= threshold {
                    average / 2.0
                } else {
                    to_end
                };
                delta * (interval / sampled)
            }
            Self::PredictLinear(secs) => {
                let (slope, intercept) = least_squares(ts, vs, t);
                slope * secs + intercept
            }
        }
    }
}

/// The least-squares line through `(ts, vs)`, two or more samples: its
/// slope per second and its value at `t`, as Prometheus's
/// `linearRegression` gives them (a slope of 0 for a constant window).
fn least_squares(ts: &[u64], vs: &[f64], t: u64) -> (f64, f64) {
    let y0 = vs[0];
    if vs.iter().all(|v| *v == y0) {
        if y0.is_infinite() {
            return (f64::NAN, f64::NAN);
        }
        return (0.0, y0);
    }
    let n = vs.len() as f64;
    let (mut sum_x, mut sum_y, mut sum_xy, mut sum_x2) = (0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64);
    // `x` in seconds from `t` and `y` from the first value, as `GaugeDeriv`
    // takes them, so neither the epoch nor a large counter cancels the fit.
    // `ts - t` wraps and is read as signed, as there, which is what a release
    // build of the signed subtraction gave (a debug build panicked).
    for (&ts, &v) in ts.iter().zip(vs) {
        let x = ts.wrapping_sub(t) as i64 as f64 / 1e9;
        let y = v - y0;
        sum_x += x;
        sum_y += y;
        sum_xy += x * y;
        sum_x2 += x * x;
    }
    let denom = n * sum_x2 - sum_x * sum_x;
    if denom.abs() < 1e-10 {
        return (0.0, y0 + sum_y / n);
    }
    let slope = (n * sum_xy - sum_x * sum_y) / denom;
    let intercept = y0 + (sum_y - slope * sum_x) / n;
    (slope, intercept)
}

/// `delta`, `changes`, `resets`, `predict_linear` and a window's sample
/// count over a gauge's or a counter's values ([`RangeFn`]). Gives no point
/// where the window has fewer samples than the function needs; in raw mode,
/// a timing point there. No point carries a band.
pub struct GaugeRangeFn {
    timestamps: Vec<u64>,
    values: Vec<f64>,
    end_ns: u64,
    range_ns: u64,
    f: RangeFn,
    place: Placement,
}

impl GaugeRangeFn {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        timestamps: Vec<u64>,
        values: Vec<f64>,
        start_ns: u64,
        end_ns: u64,
        step_ns: u64,
        range_ns: u64,
        raw: bool,
        f: RangeFn,
    ) -> Self {
        Self {
            timestamps,
            values,
            end_ns,
            range_ns,
            f,
            place: Placement::new(raw, start_ns, step_ns),
        }
    }
}

impl Iterator for GaugeRangeFn {
    type Item = Point;

    fn next(&mut self) -> Option<Point> {
        loop {
            let t = self.place.next(&self.timestamps, self.end_ns)?;

            let window_start = t.saturating_sub(self.range_ns);
            let lo = self.timestamps.partition_point(|&ts| ts < window_start);
            let hi = self.timestamps.partition_point(|&ts| ts <= t);
            if hi.saturating_sub(lo) < self.f.min_samples() {
                // In raw mode, a sample with no value is a timing point: a
                // join holds the next point for the gap from it.
                if self.place.raw {
                    return Some(Point::timing_at(t));
                }
                continue;
            }
            let v = self.f.eval(
                &self.timestamps[lo..hi],
                &self.values[lo..hi],
                t,
                self.range_ns,
            );
            return Some(Point::at(t, v));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gauge_step_grid_raw_emits_at_sample_timestamps() {
        // Samples phase-offset from the grid. Raw must place points at the real
        // sample times (so a gauge aligns with Raw counter rates on the same
        // rows), not at the synthetic start+k·step grid.
        let ts = [500_000_000u64, 1_500_000_000, 2_500_000_000];
        let vals = [10i64, 20, 30];
        let pts: Vec<Point> = GaugeStepGrid::new(
            ts.to_vec(),
            vals.to_vec().into(),
            0,
            3_000_000_000,
            1_000_000_000,
            5_000_000_000,
            true, // raw
        )
        .collect();
        assert_eq!(
            pts.iter().map(|p| p.t).collect::<Vec<_>>(),
            vec![500_000_000, 1_500_000_000, 2_500_000_000]
        );
        assert_eq!(
            pts.iter().map(|p| p.v).collect::<Vec<_>>(),
            vec![10.0, 20.0, 30.0]
        );
    }

    #[test]
    fn gauge_step_grid_grid_still_walks_the_step_grid() {
        // Grid mode (raw=false) is unchanged: points land on start+k·step.
        let ts = [500_000_000u64, 1_500_000_000, 2_500_000_000];
        let vals = [10i64, 20, 30];
        let pts: Vec<Point> = GaugeStepGrid::new(
            ts.to_vec(),
            vals.to_vec().into(),
            0,
            3_000_000_000,
            1_000_000_000,
            5_000_000_000,
            false,
        )
        .collect();
        // Grid ticks 0,1,2,3s; t=0 has no sample ≤ it → skipped; 1,2,3 carry the
        // last sample ≤ t.
        assert_eq!(
            pts.iter().map(|p| p.t).collect::<Vec<_>>(),
            vec![1_000_000_000, 2_000_000_000, 3_000_000_000]
        );
    }

    /// A grid that reaches the last nanosecond gives each step up to it, the
    /// last included, then ends: the end there is `u64::MAX`, which a cursor
    /// that saturated would never pass.
    #[test]
    fn a_grid_ending_at_the_last_nanosecond_ends() {
        let mut place = Placement::new(false, u64::MAX - 5, 2);
        let times: Vec<u64> = std::iter::from_fn(|| place.next(&[], u64::MAX))
            .take(10)
            .collect();
        assert_eq!(times, vec![u64::MAX - 5, u64::MAX - 3, u64::MAX - 1]);
    }
}
