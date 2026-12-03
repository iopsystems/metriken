//! Display-mode query results: a richer, presentation-oriented response
//! that a PromQL-compliant [`QueryResult`] cannot express.
//!
//! A standard matrix response is a scalar per timestamp per series, so a
//! decimated point cannot carry any distribution information about the
//! bucket it stands in for — you get either full resolution or a lossy
//! scalar, with nothing in between. [`DisplayResult`] breaks that: each
//! decimated [`EnvPoint`] is a per-bucket boxplot `{min, lo, median, hi,
//! max}`. The median is a robust line (a spike does not drag it); `min`/`max`
//! are the hard extremes so a 1-in-N spike survives the downsample; and
//! `lo`/`hi` are a configurable inner band (default the interquartile range)
//! showing the typical spread. Evaluation stays native-resolution (faithful
//! rate/aggregation); only the *response* is decimated, and only for display.
//! Analysis consumers keep using [`QueryResult`].

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::promql::{HistogramHeatmapResult, Notice, Sample};
use crate::QueryResult;

/// One decimated point: a boxplot over the samples in a time-bucket.
///
/// `median` is the representative (line) value — robust, so a spike stays in
/// `max` rather than pulling the line up. `lo`/`hi` are the configurable inner
/// band (the [`DisplaySeries::band`] quantiles) bounding the typical spread;
/// `min`/`max` are the hard extremes so a spike cannot be hidden. A bucket
/// holding one sample gives that sample as its own point, with
/// `min == lo == median == hi == max`, so full-resolution and decimated data
/// share one shape.
///
/// `#[non_exhaustive]`: build with [`EnvPoint::new`] plus
/// [`with_band`](EnvPoint::with_band) / [`with_interpolated`](EnvPoint::with_interpolated),
/// the same shape [`MatrixSample`](crate::MatrixSample) uses. This type gains a
/// field whenever a new per-point property reaches the display path — the
/// `interpolated` flag being the most recent — and each addition was a breaking
/// release only because the struct could be built by literal. It cannot now, so
/// the next one is additive.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct EnvPoint {
    /// Representative timestamp (seconds) — the bucket's epoch-aligned boundary
    /// (a "nice" wall-clock instant), so decimated points snap to the same ticks
    /// the time axis draws. (Native/undecimated points keep their exact time.)
    pub t: f64,
    /// Minimum value over the bucket (lower spike bound).
    #[serde(with = "crate::promql::json_f64::num")]
    pub min: f64,
    /// Inner-band lower edge (quantile `band[0]` — typical-spread bottom).
    #[serde(with = "crate::promql::json_f64::num")]
    pub lo: f64,
    /// Median value over the bucket — the drawn line.
    #[serde(with = "crate::promql::json_f64::num")]
    pub median: f64,
    /// Inner-band upper edge (quantile `band[1]` — typical-spread top).
    #[serde(with = "crate::promql::json_f64::num")]
    pub hi: f64,
    /// Maximum value over the bucket (upper spike bound).
    #[serde(with = "crate::promql::json_f64::num")]
    pub max: f64,
    /// Aggregated measurement-uncertainty band lower edge for the bucket: the
    /// median of the per-sample interval lows (robust, mirroring the `median`
    /// line). `None` when the series carries no acquisition-window uncertainty
    /// (gauges, non-rate queries). At native resolution (each sample its own
    /// bucket) this is exactly that sample's interval low, so zoomed-in and
    /// decimated bands are consistent. Parallel to `unc_hi` — both `Some` or
    /// both `None`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::promql::json_f64::opt_num"
    )]
    pub unc_lo: Option<f64>,
    /// Aggregated measurement-uncertainty band upper edge: the median of the
    /// per-sample interval highs. See [`unc_lo`](Self::unc_lo).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::promql::json_f64::opt_num"
    )]
    pub unc_hi: Option<f64>,
    /// Whether this point covers time the producer did not observe.
    ///
    /// `true` when ANY sample in the bucket was interpolated across a hole —
    /// a decimated bucket is only as observed as its least observed member, so
    /// this ORs rather than votes. At native resolution it is just that
    /// sample's own flag.
    ///
    /// Such a point carries no uncertainty band (`unc_lo`/`unc_hi` are `None`),
    /// because the honest bound on an unobserved interval is not a number —
    /// this is what distinguishes it from a measured point, and what lets a
    /// renderer draw it differently.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub interpolated: bool,
}

impl EnvPoint {
    /// A point with no uncertainty band, not interpolated. Add either with
    /// [`with_band`](Self::with_band) / [`with_interpolated`](Self::with_interpolated).
    ///
    /// The six required values are the boxplot summary: an undecimated point
    /// has all five of `min`/`lo`/`median`/`hi`/`max` equal, so native and
    /// decimated data share one shape.
    pub fn new(t: f64, min: f64, lo: f64, median: f64, hi: f64, max: f64) -> Self {
        Self {
            t,
            min,
            lo,
            median,
            hi,
            max,
            unc_lo: None,
            unc_hi: None,
            interpolated: false,
        }
    }

    /// Attach (or clear) the aggregated measurement-uncertainty band.
    pub fn with_band(mut self, band: Option<(f64, f64)>) -> Self {
        (self.unc_lo, self.unc_hi) = match band {
            Some((lo, hi)) => (Some(lo), Some(hi)),
            None => (None, None),
        };
        self
    }

    /// Mark this point as covering time the producer did not observe.
    pub fn with_interpolated(mut self, interpolated: bool) -> Self {
        self.interpolated = interpolated;
        self
    }
}

/// A decimated series plus the provenance a client needs to decide whether
/// a zoom requires a refetch, label the inner band, and badge "downsampled".
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisplaySeries {
    pub metric: HashMap<String, String>,
    pub points: Vec<EnvPoint>,
    /// Evaluation step in seconds (the native sampling interval the query
    /// was run at).
    #[serde(rename = "nativeInterval")]
    pub native_interval: f64,
    /// Sample count before decimation.
    #[serde(rename = "rawPoints")]
    pub raw_points: u64,
    /// Which reducer produced `points`.
    pub reducer: Reducer,
    /// The inner-band quantile levels that `EnvPoint::lo`/`hi` were computed
    /// at (e.g. `[0.25, 0.75]`). The outer band is always min/max.
    pub band: [f64; 2],
    /// Whether `points` is a downsample of the evaluated series.
    pub decimated: bool,
}

/// Display-mode result. Parallel to [`QueryResult`],
/// which stays the analysis/PromQL-compliant shape. Only `Matrix` is
/// decimated (into `Series`); heatmap/scalar/vector pass through unchanged.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "resultType", rename_all = "camelCase")]
pub enum DisplayResult {
    /// Decimated line/scatter series as per-bucket boxplots.
    #[serde(rename = "series")]
    Series {
        result: Vec<DisplaySeries>,
        /// The requested point budget per series.
        budget: u32,
        /// The query result's notices ([`QueryResult::notices`]).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        notices: Vec<Notice>,
    },

    /// Heatmaps are already resolution-limited server-side; passed through.
    #[serde(rename = "histogram_heatmap")]
    HistogramHeatmap {
        result: HistogramHeatmapResult,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        notices: Vec<Notice>,
    },

    #[serde(rename = "scalar")]
    Scalar {
        /// `(timestamp, value)`; a non-finite value is a string, as in
        /// [`QueryResult`]'s JSON.
        #[serde(with = "crate::promql::json_f64::pair")]
        result: (f64, f64),
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        notices: Vec<Notice>,
    },

    #[serde(rename = "vector")]
    Vector {
        result: Vec<Sample>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        notices: Vec<Notice>,
    },
}

impl DisplayResult {
    /// What the caller should be told about the result.
    pub fn notices(&self) -> &[Notice] {
        match self {
            DisplayResult::Series { notices, .. }
            | DisplayResult::HistogramHeatmap { notices, .. }
            | DisplayResult::Scalar { notices, .. }
            | DisplayResult::Vector { notices, .. } => notices,
        }
    }

    /// The notices, to add to.
    pub fn notices_mut(&mut self) -> &mut Vec<Notice> {
        match self {
            DisplayResult::Series { notices, .. }
            | DisplayResult::HistogramHeatmap { notices, .. }
            | DisplayResult::Scalar { notices, .. }
            | DisplayResult::Vector { notices, .. } => notices,
        }
    }
}

/// Selects the decimation algorithm. `Boxplot` summarizes each time-bucket by
/// its `{min, lo, median, hi, max}` — a robust median line, a configurable
/// inner band, and a hard min/max envelope so a spike cannot be hidden.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Reducer {
    Boxplot,
}

/// Knobs for a display-mode query. Grouped so the query signature stays stable
/// as options are added.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DisplayOptions {
    /// Maximum output points per series. `0` disables decimation (full res).
    pub budget: usize,
    /// Which decimation algorithm to apply.
    pub reducer: Reducer,
    /// Inner-band quantile levels `(lo, hi)` in `[0, 1]`, with `lo <= hi`.
    /// The outer band is always min/max and is not configurable — that is the
    /// invariant that keeps spikes visible.
    pub band: [f64; 2],
}

impl Default for DisplayOptions {
    fn default() -> Self {
        Self {
            budget: 0,
            reducer: Reducer::Boxplot,
            band: [0.25, 0.75],
        }
    }
}

impl Reducer {
    /// Decimate `points` (native `(timestamp_seconds, value)`, ascending by
    /// time, gaps already absent) down to at most `budget` output points,
    /// with the inner band computed at the `band` quantiles.
    ///
    /// `intervals`, when present, is the per-sample measurement-uncertainty band
    /// `(lo, hi)` parallel to `points`; each output bucket carries the median of
    /// its lows/highs in [`EnvPoint::unc_lo`]/[`unc_hi`](EnvPoint::unc_hi). A
    /// length mismatch (or `None`) yields no uncertainty band.
    pub fn reduce(
        &self,
        points: &[(f64, f64)],
        bands: Option<&[Option<(f64, f64)>]>,
        interpolated: Option<&[bool]>,
        budget: usize,
        band: [f64; 2],
    ) -> Vec<EnvPoint> {
        match self {
            Reducer::Boxplot => reduce_boxplot(points, bands, interpolated, budget, band),
        }
    }
}

/// Boxplot decimation: split `[t0, tN]` into `budget` time-uniform buckets and
/// emit one [`EnvPoint`] per non-empty bucket carrying the bucket's
/// `{min, lo, median, hi, max}` and time midpoint, where `lo`/`hi` are the
/// `band` quantiles. Empty buckets emit nothing, so time gaps are preserved.
/// Identity (each sample → its own point, all five values equal) when
/// `budget == 0` or the series fits the budget.
fn reduce_boxplot(
    points: &[(f64, f64)],
    bands: Option<&[Option<(f64, f64)>]>,
    interpolated: Option<&[bool]>,
    budget: usize,
    band: [f64; 2],
) -> Vec<EnvPoint> {
    if points.is_empty() {
        return Vec::new();
    }
    // Only honor arrays that are parallel to `points`; a length mismatch means
    // we can't trust the alignment, so drop them.
    let bands = bands.filter(|b| b.len() == points.len());
    let interpolated = interpolated.filter(|f| f.len() == points.len());
    // No decimation needed: each sample becomes its own degenerate boxplot,
    // carrying its own exact uncertainty interval (so native and decimated
    // bands are the same shape).
    if budget == 0 || points.len() <= budget {
        return points
            .iter()
            .enumerate()
            .map(|(i, &(t, v))| EnvPoint {
                t,
                min: v,
                lo: v,
                median: v,
                hi: v,
                max: v,
                unc_lo: bands.and_then(|b| b[i]).map(|(lo, _)| lo),
                unc_hi: bands.and_then(|b| b[i]).map(|(_, hi)| hi),
                interpolated: interpolated.is_some_and(|f| f[i]),
            })
            .collect();
    }

    // Human-aligned decimation. Pick a "nice" bucket width ≥ the raw target
    // (span/budget), align buckets to epoch multiples of it, and stamp each
    // bucket at its boundary — so snap points land on the same round wall-clock
    // times the axis draws its ticks at (a 20s bucket → :00/:20/:40), instead of
    // the arbitrary sample-midpoint times a range/budget split produces.
    let t0 = points[0].0;
    let tn = points[points.len() - 1].0;
    // Guard the degenerate all-same-timestamp case against divide-by-zero.
    let span = (tn - t0).max(f64::MIN_POSITIVE);
    let bw = nice_bucket_secs(span / budget as f64);
    // Absolute (epoch-aligned) bucket index — floor(t / bw).
    let bucket_of = |t: f64| (t / bw).floor() as i64;

    // Points are time-sorted and buckets are contiguous in time, so each bucket
    // is a contiguous slice. Walk the run of equal bucket indices, summarize it,
    // and stamp the output at the bucket's aligned boundary.
    let mut out: Vec<EnvPoint> = Vec::with_capacity(budget + 1);
    let mut i = 0;
    while i < points.len() {
        let bucket = bucket_of(points[i].0);
        let mut j = i + 1;
        while j < points.len() && bucket_of(points[j].0) == bucket {
            j += 1;
        }
        let unc = bands.map(|b| &b[i..j]);
        let interp = interpolated.map(|f| &f[i..j]);
        let mut ep = boxplot_of(&points[i..j], unc, interp, band);
        ep.t = bucket as f64 * bw;
        out.push(ep);
        i = j;
    }
    out
}

/// Smallest human-friendly bucket width (seconds) ≥ `raw`. Every rung divides
/// evenly into a minute / hour / day, so epoch-aligned multiples land on round
/// wall-clock boundaries — keeping decimated snap points on the same instants
/// the time axis ticks at. It ignores the query step; [`bucket_width`] picks
/// a width that is also a whole multiple of the step.
pub fn nice_bucket_secs(raw: f64) -> f64 {
    const NICE: &[f64] = &[
        1.0, 2.0, 5.0, 10.0, 15.0, 20.0, 30.0, // sub-minute
        60.0, 120.0, 300.0, 600.0, 900.0, 1800.0, // 1m,2m,5m,10m,15m,30m
        3600.0, 7200.0, 10800.0, 21600.0, 43200.0, // 1h,2h,3h,6h,12h
        86400.0, // 1d
    ];
    for &n in NICE {
        if n >= raw {
            return n;
        }
    }
    // Beyond a day, round up to a whole number of days.
    (raw / 86400.0).ceil() * 86400.0
}

/// Summarize a non-empty, time-sorted bucket slice into an [`EnvPoint`], with
/// the inner band at the `band` quantiles and, when `unc` is present, the
/// bucket's aggregated measurement-uncertainty band (median of the per-sample
/// interval lows/highs — robust, like the median line).
fn boxplot_of(
    bucket: &[(f64, f64)],
    unc: Option<&[Option<(f64, f64)>]>,
    interpolated: Option<&[bool]>,
    band: [f64; 2],
) -> EnvPoint {
    debug_assert!(!bucket.is_empty());
    let t = (bucket[0].0 + bucket[bucket.len() - 1].0) / 2.0;

    let mut values: Vec<f64> = bucket.iter().map(|&(_, v)| v).collect();
    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));

    // Samples with no band of their own are skipped rather than counted as
    // zero-width: a bucket mixing observed and unobserved samples reports the
    // band of the observed ones, and a bucket where none had a band reports no
    // band at all.
    let (unc_lo, unc_hi) = match unc {
        Some(iv) if iv.iter().any(Option::is_some) => {
            let mut los: Vec<f64> = iv.iter().filter_map(|b| b.map(|(lo, _)| lo)).collect();
            let mut his: Vec<f64> = iv.iter().filter_map(|b| b.map(|(_, hi)| hi)).collect();
            los.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            his.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            (
                Some(quantile_sorted(&los, 0.5)),
                Some(quantile_sorted(&his, 0.5)),
            )
        }
        _ => (None, None),
    };

    EnvPoint {
        t,
        min: values[0],
        lo: quantile_sorted(&values, band[0]),
        median: quantile_sorted(&values, 0.5),
        hi: quantile_sorted(&values, band[1]),
        max: values[values.len() - 1],
        unc_lo,
        unc_hi,
        // A bucket is only as observed as its least observed member.
        interpolated: interpolated.is_some_and(|f| f.iter().any(|&x| x)),
    }
}

/// Linear-interpolated quantile of an ascending-sorted, non-empty slice
/// (matches numpy's default "linear" / type-7 method). `q` is clamped to
/// `[0, 1]`.
fn quantile_sorted(sorted: &[f64], q: f64) -> f64 {
    let n = sorted.len();
    if n == 1 {
        return sorted[0];
    }
    let q = q.clamp(0.0, 1.0);
    let rank = q * (n - 1) as f64;
    let lo = rank.floor() as usize;
    let frac = rank - lo as f64;
    if lo + 1 < n {
        sorted[lo] + frac * (sorted[lo + 1] - sorted[lo])
    } else {
        sorted[n - 1]
    }
}

/// The bucket width, in seconds, of a display query over `[start_s,
/// end_s]` at `step_s` with `budget` points per series.
///
/// When `(end_s - start_s) / budget > step_s`, let `m` be the smallest whole
/// multiple of `step_s` at least `(end_s - start_s) / budget`. The width is
/// `nice_bucket_secs(m)` if that is also a multiple of `step_s`, and `m`
/// otherwise: a 15 s step with raw 16 s gets 30 s, a 45 s step with raw 50 s
/// gets 90 s (the nice 120 s is not a multiple of 45 s), and a 7 s step with
/// raw 50 s gets 56 s. A whole-multiple width puts the same number of grid
/// points in every bucket, so the min/max envelope does not widen
/// periodically.
///
/// When `(end_s - start_s) / budget <= step_s` the width is the smallest nice
/// width at least that, or `step_s` if that is smaller, so each point on the
/// step grid is alone in its bucket whenever the grid fits the budget.
/// `None`, one bucket per point, when `budget` is 0 or the range is empty.
///
/// The multiple test is made in whole nanoseconds, with `step_s` and the raw
/// width rounded to whole nanoseconds first, because 3 x 0.7 s is
/// 2.0999999999999996 s as f64; the width can therefore be slightly below
/// the raw width (half a nanosecond, or more for widths over 2^53 ns, about
/// 104 days, where f64 cannot hold every nanosecond). When the raw width
/// exceeds `step_s`, a `step_s` that is not positive and finite in whole
/// nanoseconds below `u64::MAX`, or a raw width too large to hold a multiple
/// in `u64` nanoseconds (about 584 years), gives the smallest nice width at
/// least the raw one. A raw width that is not finite gives `None`.
///
/// Every series of the query shares the width, so buckets line up across
/// series. Bucket boundaries are multiples of the width from the epoch, so
/// when the width is a multiple of the step, a series has at most
/// `budget + 1` buckets, grid mode's start snapped back to a multiple of the
/// step included: the snapped start is the last grid point at or before the
/// start, and every bucket boundary is a grid point. When `step_s` is a whole
/// number of nanoseconds and the rounding above leaves the width below the
/// raw width, a series has fewer than
/// `budget * raw / width + 2` buckets, which can exceed `budget + 1`.
pub fn bucket_width(start_s: f64, end_s: f64, step_s: f64, budget: usize) -> Option<f64> {
    let span = end_s - start_s;
    if budget == 0 || span <= 0.0 {
        return None;
    }
    let raw = span / budget as f64;
    if !raw.is_finite() {
        return None;
    }
    if step_s > 0.0 && raw <= step_s {
        // A width up to the step holds at most one grid point per bucket, so
        // it need not be a multiple of the step. Points denser than the step
        // (raw rate mode) are bucketed finer than the step this way.
        return Some(nice_bucket_secs(raw).min(step_s));
    }
    let step_ns = (step_s * 1e9).round();
    if !(step_ns >= 1.0 && step_ns < u64::MAX as f64) {
        return Some(nice_bucket_secs(raw));
    }
    let step_ns = step_ns as u64;
    let is_multiple = |w: f64| {
        let w_ns = (w * 1e9).round();
        w_ns < u64::MAX as f64 && (w_ns as u64).is_multiple_of(step_ns)
    };
    // The smallest multiple of the step at least raw, computed in whole
    // nanoseconds so that 3 x 0.7 s is exactly 2.1 s.
    let raw_ns = (raw * 1e9).round();
    if raw_ns >= u64::MAX as f64 {
        return Some(nice_bucket_secs(raw));
    }
    let Some(multiple_ns) = (raw_ns as u64).div_ceil(step_ns).checked_mul(step_ns) else {
        return Some(nice_bucket_secs(raw));
    };
    let multiple = multiple_ns as f64 / 1e9;
    let nice = nice_bucket_secs(multiple);
    Some(if is_multiple(nice) { nice } else { multiple })
}

/// The bucket holding time `t` for buckets of `width` aligned to its
/// multiples. A time less than `max(1e-4, 1e-15 * t / width)` bucket widths
/// before a boundary is placed in the bucket after it: converting epoch
/// nanoseconds to f64 seconds and dividing by a width such as 0.1 s or 1 ms
/// puts a grid point up to a few ulps of `t / width` below its multiple,
/// which at a 1 ms width is about 3e-4 widths.
fn bucket_of(t: f64, width: f64) -> i64 {
    let q = t / width;
    (q + (q.abs() * 1e-15).max(1e-4)).floor() as i64
}

/// A series reduced point by point, in time order, into buckets of a fixed
/// width: [`reduce_boxplot`]'s per-bucket summary, with only the open
/// bucket's points held. A bucket holding one point gives that point as it
/// is, at its own time.
pub(crate) struct BucketReducer {
    width: Option<f64>,
    band: [f64; 2],
    bucket: i64,
    values: Vec<(f64, f64)>,
    bands: Vec<Option<(f64, f64)>>,
    interpolated: Vec<bool>,
    out: Vec<EnvPoint>,
    raw_points: u64,
}

impl BucketReducer {
    /// Buckets of `width` seconds, aligned to multiples of it; `None` for
    /// one bucket per point.
    pub fn new(width: Option<f64>, band: [f64; 2]) -> Self {
        Self {
            width,
            band,
            bucket: 0,
            values: Vec::new(),
            bands: Vec::new(),
            interpolated: Vec::new(),
            out: Vec::new(),
            raw_points: 0,
        }
    }

    /// Add the point at `t` seconds. Points arrive in increasing time.
    pub fn push(&mut self, t: f64, v: f64, band: Option<(f64, f64)>, interpolated: bool) {
        self.raw_points += 1;
        let Some(width) = self.width else {
            self.out.push(Self::single(t, v, band, interpolated));
            return;
        };
        let bucket = bucket_of(t, width);
        if !self.values.is_empty() && bucket != self.bucket {
            self.close(width);
        }
        self.bucket = bucket;
        self.values.push((t, v));
        self.bands.push(band);
        self.interpolated.push(interpolated);
    }

    /// The point at `t` as its own bucket.
    fn single(t: f64, v: f64, band: Option<(f64, f64)>, interpolated: bool) -> EnvPoint {
        EnvPoint {
            t,
            min: v,
            lo: v,
            median: v,
            hi: v,
            max: v,
            unc_lo: band.map(|(lo, _)| lo),
            unc_hi: band.map(|(_, hi)| hi),
            interpolated,
        }
    }

    fn close(&mut self, width: f64) {
        if let [(t, v)] = self.values[..] {
            self.out
                .push(Self::single(t, v, self.bands[0], self.interpolated[0]));
            self.values.clear();
            self.bands.clear();
            self.interpolated.clear();
            return;
        }
        let bands = self
            .bands
            .iter()
            .any(Option::is_some)
            .then_some(&self.bands[..]);
        let interpolated = self
            .interpolated
            .iter()
            .any(|i| *i)
            .then_some(&self.interpolated[..]);
        let mut ep = boxplot_of(&self.values, bands, interpolated, self.band);
        ep.t = self.bucket as f64 * width;
        self.out.push(ep);
        self.values.clear();
        self.bands.clear();
        self.interpolated.clear();
    }

    /// Whether no point has been added.
    pub fn is_empty(&self) -> bool {
        self.raw_points == 0
    }

    /// The series, with `metric`'s labels.
    pub fn finish(
        mut self,
        metric: HashMap<String, String>,
        step_s: f64,
        opts: &DisplayOptions,
    ) -> DisplaySeries {
        if let (Some(width), false) = (self.width, self.values.is_empty()) {
            self.close(width);
        }
        DisplaySeries {
            decimated: (self.out.len() as u64) < self.raw_points,
            metric,
            points: self.out,
            native_interval: step_s,
            raw_points: self.raw_points,
            reducer: opts.reducer,
            band: opts.band,
        }
    }
}

/// `result`, a query over `[start_s, end_s]` at `step_s`, in display form:
/// each matrix series reduced with a [`BucketReducer`], other results
/// passed through.
pub(crate) fn display_from_result(
    result: QueryResult,
    start_s: f64,
    end_s: f64,
    step_s: f64,
    opts: &DisplayOptions,
) -> DisplayResult {
    let width = bucket_width(start_s, end_s, step_s, opts.budget);
    match result {
        // `bands`, not `intervals`: the legacy field is all-or-nothing and
        // goes absent for the whole series as soon as one point lacks a
        // band, which is exactly what a hole causes; display mode would then
        // show no uncertainty at all for a series that has it almost
        // everywhere.
        QueryResult::Matrix { result, notices } => DisplayResult::Series {
            result: result
                .into_iter()
                .map(|s| {
                    let mut r = BucketReducer::new(width, opts.band);
                    // Only arrays parallel to the values are read.
                    let n = s.values.len();
                    let bands = s.bands.as_ref().filter(|b| b.len() == n);
                    let interpolated = s.interpolated.as_ref().filter(|f| f.len() == n);
                    for (i, (t, v)) in s.values.iter().enumerate() {
                        r.push(
                            *t,
                            *v,
                            bands.and_then(|b| b[i]),
                            interpolated.is_some_and(|f| f[i]),
                        );
                    }
                    r.finish(s.metric, step_s, opts)
                })
                .collect(),
            budget: opts.budget as u32,
            notices,
        },
        QueryResult::HistogramHeatmap { result, notices } => {
            DisplayResult::HistogramHeatmap { result, notices }
        }
        QueryResult::Scalar { result, notices } => DisplayResult::Scalar { result, notices },
        QueryResult::Vector { result, notices } => DisplayResult::Vector { result, notices },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const IQR: [f64; 2] = [0.25, 0.75];

    /// A raw width too large for `u64` nanoseconds falls back instead of
    /// overflowing, and a non-finite one gives no width.
    #[test]
    fn bucket_width_handles_huge_and_non_finite_ranges() {
        assert_eq!(
            bucket_width(0.0, 2e10, 15.0, 1),
            Some(nice_bucket_secs(2e10))
        );
        assert_eq!(
            bucket_width(0.0, 1e12, 86_400.0, 1),
            Some(nice_bucket_secs(1e12))
        );
        // A 1 ns step divides u64::MAX, so a saturated cast would not
        // overflow the multiply; the raw width is checked first.
        assert_eq!(
            bucket_width(0.0, 1e11, 1e-9, 1),
            Some(nice_bucket_secs(1e11))
        );
        assert_eq!(bucket_width(0.0, f64::INFINITY, 15.0, 100), None);
        // A step under half a nanosecond still caps a width at most the step.
        assert_eq!(bucket_width(0.0, 1e-9, 1e-10, 100), Some(1e-10));
        assert_eq!(bucket_width(f64::NAN, 100.0, 15.0, 10), None);
    }

    /// The width stays within a small factor of the raw width: a 45 s step
    /// with raw 50 s gets 90 s, not the 900 s nice rung.
    #[test]
    fn bucket_width_does_not_climb_rungs_for_a_multiple() {
        assert_eq!(bucket_width(0.0, 5000.0, 45.0, 100), Some(90.0));
        assert_eq!(bucket_width(0.0, 2600.0, 25.0, 100), Some(50.0));
        assert_eq!(bucket_width(0.0, 120.0, 0.3, 100), Some(1.2));
    }

    /// A 15 s step gives 15, 30 and 60 s as the range grows, never a width
    /// that is not a multiple of 15 s.
    #[test]
    fn bucket_width_is_a_multiple_of_a_15s_step() {
        for (span, budget, want) in [
            (300.0, 20, 15.0),
            (3600.0, 200, 30.0),
            (3600.0, 100, 60.0),
            (3600.0, 60, 60.0),
            (3600.0, 50, 120.0),
        ] {
            assert_eq!(bucket_width(0.0, span, 15.0, budget), Some(want), "{span}");
        }
        // The old width for raw 16 s was 20 s.
        assert_eq!(bucket_width(0.0, 1600.0, 15.0, 100), Some(30.0));
    }

    /// With no nice width a multiple of the step, the width is the smallest
    /// multiple of the step at least the raw width.
    #[test]
    fn bucket_width_falls_back_to_a_multiple_of_the_step() {
        // raw 50 s: smallest multiple of 7 s is 56 s.
        assert_eq!(bucket_width(0.0, 5000.0, 7.0, 100), Some(56.0));
        // raw exactly a multiple.
        assert_eq!(bucket_width(0.0, 4900.0, 7.0, 100), Some(49.0));
    }

    /// The multiple test is in integer nanoseconds: 3 x 0.7 s is not exactly
    /// 2.1 s as f64.
    #[test]
    fn bucket_width_multiple_test_uses_integer_nanoseconds() {
        let w = bucket_width(0.0, 210.0, 0.7, 100).unwrap();
        let w_ns = (w * 1e9).round() as u64;
        assert_eq!(w_ns, 2_100_000_000);
        assert_eq!(w_ns % 700_000_000, 0);
        let w = bucket_width(0.0, 1000.0, 0.7, 100).unwrap();
        assert_eq!((w * 1e9).round() as u64 % 700_000_000, 0);
    }

    /// Steps that divide every nice width keep the widths they had.
    #[test]
    fn bucket_width_is_unchanged_for_steps_dividing_the_nice_widths() {
        for step in [1.0, 0.5, 0.1] {
            for budget in [1usize, 7, 50, 60, 500, 3600] {
                for span in [0.5, 3.0, 59.0, 600.0, 3599.0, 86_400.0, 400_000.0] {
                    let raw = span / budget as f64;
                    let old = if raw <= step {
                        nice_bucket_secs(raw).min(step)
                    } else {
                        nice_bucket_secs(raw)
                    };
                    assert_eq!(
                        bucket_width(0.0, span, step, budget),
                        Some(old),
                        "step {step} span {span} budget {budget}"
                    );
                }
            }
        }
    }

    /// Every bucket of a 15 s grid with an offset start holds width/step
    /// grid points.
    #[test]
    fn every_bucket_holds_whole_width_over_step_grid_points() {
        let step = 15.0;
        let start = 1_790_144_092.0;
        let end = start + 7200.0;
        let width = bucket_width(start, end, step, 400).unwrap();
        assert_eq!(width % step, 0.0);
        let first = (start / step).floor() * step;
        let mut counts: std::collections::BTreeMap<i64, usize> = Default::default();
        let mut t = first;
        while t <= end {
            *counts.entry(bucket_of(t, width)).or_default() += 1;
            t += step;
        }
        let per = (width / step) as usize;
        let n = counts.len();
        for (k, (b, c)) in counts.iter().enumerate() {
            if k != 0 && k != n - 1 {
                assert_eq!(*c, per, "bucket {b}");
            } else {
                assert!(*c <= per);
            }
        }
        assert!(n <= 401);
    }

    fn pts(vs: &[(f64, f64)]) -> Vec<(f64, f64)> {
        vs.to_vec()
    }

    #[test]
    fn empty_input_yields_empty() {
        assert!(reduce_boxplot(&[], None, None, 100, IQR).is_empty());
    }

    #[test]
    fn under_budget_is_identity() {
        let p = pts(&[(0.0, 1.0), (1.0, 2.0), (2.0, 3.0)]);
        let out = reduce_boxplot(&p, None, None, 100, IQR);
        assert_eq!(out.len(), 3);
        for (i, e) in out.iter().enumerate() {
            assert_eq!(e.t, p[i].0);
            let v = p[i].1;
            assert_eq!((e.min, e.lo, e.median, e.hi, e.max), (v, v, v, v, v));
        }
    }

    #[test]
    fn budget_zero_is_identity() {
        let p = pts(&[(0.0, 5.0), (1.0, 9.0)]);
        let out = reduce_boxplot(&p, None, None, 0, IQR);
        assert_eq!(out.len(), 2);
        assert_eq!(out[1].median, 9.0);
    }

    #[test]
    fn over_budget_is_bounded() {
        let p: Vec<(f64, f64)> = (0..1000).map(|i| (i as f64, i as f64)).collect();
        let out = reduce_boxplot(&p, None, None, 50, IQR);
        assert!(
            out.len() <= 50,
            "output bounded by budget, got {}",
            out.len()
        );
        assert!(!out.is_empty());
    }

    #[test]
    fn spike_stays_in_max_not_median() {
        // 40 flat samples at 1.0, one spike to 100.0. With budget 4 (buckets of
        // 10), the spike's bucket must keep median≈1.0 (robust) but max=100.0.
        let mut p: Vec<(f64, f64)> = (0..40).map(|i| (i as f64, 1.0)).collect();
        p[20].1 = 100.0;
        let out = reduce_boxplot(&p, None, None, 4, IQR);
        assert!(out.len() <= 4);

        let max_max = out.iter().map(|e| e.max).fold(f64::MIN, f64::max);
        assert_eq!(max_max, 100.0, "spike preserved in max");

        // Every bucket's median is the robust baseline — the spike never
        // pulls a median off 1.0.
        for e in &out {
            assert_eq!(e.median, 1.0, "median robust to the spike");
        }
    }

    #[test]
    fn decimation_snaps_bucket_times_to_human_boundaries() {
        // 200 samples at 1s spacing from a phase-offset start (1000.37s …).
        // budget 20 → raw bucket ~10s → nice 10s. Every emitted timestamp must
        // be a multiple of 10s (epoch-aligned, so it lands on the same
        // wall-clock boundaries as the axis ticks) — not the sample-midpoint
        // times (e.g. 1004.87) the old reducer produced.
        let p: Vec<(f64, f64)> = (0..200).map(|i| (1000.37 + i as f64, i as f64)).collect();
        let out = reduce_boxplot(&p, None, None, 20, IQR);
        assert!(out.len() > 1 && out.len() <= 21, "len {}", out.len());
        for e in &out {
            let m = e.t / 10.0;
            assert!(
                (m - m.round()).abs() < 1e-9,
                "t={} not on a 10s boundary",
                e.t
            );
        }
    }

    #[test]
    fn known_quartiles() {
        // One bucket of exactly [10,20,30,40,50] (budget 1 forces one bucket).
        let p = pts(&[
            (0.0, 30.0),
            (1.0, 10.0),
            (2.0, 50.0),
            (3.0, 20.0),
            (4.0, 40.0),
        ]);
        let out = reduce_boxplot(&p, None, None, 1, IQR);
        assert_eq!(out.len(), 1);
        let e = out[0];
        assert_eq!(e.min, 10.0);
        assert_eq!(e.lo, 20.0, "p25");
        assert_eq!(e.median, 30.0);
        assert_eq!(e.hi, 40.0, "p75");
        assert_eq!(e.max, 50.0);
        // Single 5s nice-bucket [0,5) containing [0,4]; stamped at its boundary.
        assert_eq!(e.t, 0.0, "aligned bucket boundary");
    }

    #[test]
    fn custom_band_widens_inner_edges() {
        // Same bucket, but a p10/p90 band pulls lo/hi further out than IQR,
        // while min/max/median are unchanged.
        let p = pts(&[
            (0.0, 30.0),
            (1.0, 10.0),
            (2.0, 50.0),
            (3.0, 20.0),
            (4.0, 40.0),
        ]);
        let iqr = reduce_boxplot(&p, None, None, 1, [0.25, 0.75])[0];
        let wide = reduce_boxplot(&p, None, None, 1, [0.10, 0.90])[0];
        assert_eq!((wide.min, wide.median, wide.max), (10.0, 30.0, 50.0));
        assert!(
            wide.lo < iqr.lo,
            "p10 lower than p25: {} < {}",
            wide.lo,
            iqr.lo
        );
        assert!(
            wide.hi > iqr.hi,
            "p90 higher than p75: {} > {}",
            wide.hi,
            iqr.hi
        );
        // p10 of [10,20,30,40,50]: rank 0.1*4=0.4 -> 10 + 0.4*10 = 14.
        assert_eq!(wide.lo, 14.0);
        assert_eq!(wide.hi, 46.0);
    }

    #[test]
    fn timestamps_ascending_and_within_range() {
        let p: Vec<(f64, f64)> = (0..500).map(|i| (i as f64 * 2.0, (i % 7) as f64)).collect();
        let out = reduce_boxplot(&p, None, None, 30, IQR);
        assert!(out.len() <= 30);
        for w in out.windows(2) {
            assert!(w[1].t > w[0].t, "timestamps strictly ascending");
        }
        assert!(out.first().unwrap().t >= 0.0);
        assert!(out.last().unwrap().t <= 998.0);
    }

    #[test]
    fn quantile_ordering_invariant() {
        let p: Vec<(f64, f64)> = (0..300)
            .map(|i| (i as f64, ((i * 7 % 13) as f64) - 6.0))
            .collect();
        let out = reduce_boxplot(&p, None, None, 20, IQR);
        for e in &out {
            assert!(
                e.min <= e.lo && e.lo <= e.median && e.median <= e.hi && e.hi <= e.max,
                "min <= lo <= median <= hi <= max for {e:?}"
            );
        }
    }

    #[test]
    fn quantile_linear_interpolation_two_points() {
        assert_eq!(quantile_sorted(&[10.0, 20.0], 0.5), 15.0);
        assert_eq!(quantile_sorted(&[10.0, 20.0], 0.25), 12.5);
        assert_eq!(quantile_sorted(&[10.0, 20.0], 0.75), 17.5);
        assert_eq!(quantile_sorted(&[42.0], 0.5), 42.0);
    }

    #[test]
    fn reducer_dispatch_matches_free_fn() {
        let p = pts(&[(0.0, 1.0), (1.0, 2.0), (2.0, 3.0), (3.0, 4.0)]);
        assert_eq!(
            Reducer::Boxplot.reduce(&p, None, None, 2, IQR),
            reduce_boxplot(&p, None, None, 2, IQR)
        );
    }

    #[test]
    fn reducer_serializes_lowercase() {
        assert_eq!(
            serde_json::to_string(&Reducer::Boxplot).unwrap(),
            "\"boxplot\""
        );
    }

    #[test]
    fn default_options_are_iqr_boxplot_full_res() {
        let d = DisplayOptions::default();
        assert_eq!(d.budget, 0);
        assert_eq!(d.reducer, Reducer::Boxplot);
        assert_eq!(d.band, [0.25, 0.75]);
    }

    // ── measurement-uncertainty band aggregation ──────────────────────────────

    #[test]
    fn no_intervals_yields_no_uncertainty_band() {
        let p = pts(&[(0.0, 1.0), (1.0, 2.0), (2.0, 3.0)]);
        for e in reduce_boxplot(&p, None, None, 100, IQR) {
            assert_eq!((e.unc_lo, e.unc_hi), (None, None));
        }
    }

    #[test]
    fn identity_carries_each_samples_exact_interval() {
        // Under budget: every native sample is its own bucket and keeps its own
        // interval verbatim — this is what makes zoomed-in and decimated bands
        // the same shape.
        let p = pts(&[(0.0, 10.0), (1.0, 20.0), (2.0, 30.0)]);
        let iv = vec![Some((9.0, 11.0)), Some((18.0, 22.0)), Some((28.0, 33.0))];
        let out = reduce_boxplot(&p, Some(&iv), None, 100, IQR);
        assert_eq!(out.len(), 3);
        for (i, e) in out.iter().enumerate() {
            assert_eq!(e.unc_lo, iv[i].map(|(lo, _)| lo));
            assert_eq!(e.unc_hi, iv[i].map(|(_, hi)| hi));
        }
    }

    #[test]
    fn decimated_band_is_median_of_interval_edges() {
        // One bucket (budget 1) of 4 samples. The aggregated band is the median
        // of the lows and the median of the highs — robust, like the median line,
        // and independent of the value spread the boxplot already shows.
        let p = pts(&[(0.0, 30.0), (1.0, 10.0), (2.0, 50.0), (3.0, 20.0)]);
        // lows  {9,10,10,11} -> median 10 ; highs {11,13,14,20} -> median 13.5.
        // (Each edge is aggregated independently, so the pairing doesn't matter.)
        let iv = vec![
            Some((9.0, 11.0)),
            Some((10.0, 13.0)),
            Some((10.0, 14.0)),
            Some((11.0, 20.0)),
        ];
        let out = reduce_boxplot(&p, Some(&iv), None, 1, IQR);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].unc_lo, Some(10.0));
        assert_eq!(out[0].unc_hi, Some(13.5));
    }

    #[test]
    fn mismatched_interval_length_is_ignored() {
        // A band that isn't parallel to points can't be trusted to align, so it
        // is dropped rather than mis-attributed.
        let p = pts(&[(0.0, 1.0), (1.0, 2.0), (2.0, 3.0)]);
        let iv = vec![Some((0.5, 1.5))]; // wrong length
        for e in reduce_boxplot(&p, Some(&iv), None, 100, IQR) {
            assert_eq!((e.unc_lo, e.unc_hi), (None, None));
        }
    }

    /// A decimated bucket is only as observed as its least observed member.
    ///
    /// Averaging or voting would let a mostly-observed bucket present as fully
    /// measured, which is the opposite of what the flag is for: it exists so a
    /// renderer can mark what nobody watched.
    #[test]
    fn a_bucket_is_interpolated_if_any_of_its_samples_was() {
        let p = pts(&[(0.0, 1.0), (1.0, 2.0), (2.0, 3.0), (3.0, 4.0)]);

        let none = vec![false, false, false, false];
        let out = reduce_boxplot(&p, None, Some(&none), 1, IQR);
        assert_eq!(out.len(), 1);
        assert!(!out[0].interpolated, "no sample interpolated");

        let one = vec![false, false, true, false];
        let out = reduce_boxplot(&p, None, Some(&one), 1, IQR);
        assert_eq!(out.len(), 1);
        assert!(
            out[0].interpolated,
            "one interpolated sample taints the bucket"
        );
    }

    /// Undecimated, each sample keeps its own flag.
    #[test]
    fn native_resolution_carries_each_sample_own_flag() {
        let p = pts(&[(0.0, 1.0), (1.0, 2.0), (2.0, 3.0)]);
        let flags = vec![false, true, false];
        let out = reduce_boxplot(&p, None, Some(&flags), 0, IQR);
        assert_eq!(
            out.iter().map(|e| e.interpolated).collect::<Vec<_>>(),
            vec![false, true, false],
        );
    }

    /// A bucket mixing banded and band-less samples reports the banded ones.
    ///
    /// Before per-point bands reached this path, one missing band took the
    /// whole series' uncertainty with it — the display path read the
    /// all-or-nothing `intervals`, which goes absent as soon as a single point
    /// lacks a band. Skipping the `None`s keeps the band a bucket has actually
    /// earned; counting them as zero-width would drag it toward the median.
    #[test]
    fn a_bucket_bands_only_the_samples_that_have_one() {
        // Four points spanning 0..3 land in one epoch-aligned bucket (the
        // nice width for that span is 5s), so this is a single-bucket assertion.
        let p = pts(&[(0.0, 10.0), (1.0, 20.0), (2.0, 30.0), (3.0, 40.0)]);
        let bands = vec![Some((9.0, 11.0)), None, Some((29.0, 31.0)), None];
        let out = reduce_boxplot(&p, Some(&bands), None, 1, IQR);
        assert_eq!(out.len(), 1);
        // Medians over the two present edges: lows {9,29}, highs {11,31}.
        assert_eq!(out[0].unc_lo, Some(19.0));
        assert_eq!(out[0].unc_hi, Some(21.0));
    }

    /// A bucket where nothing had a band reports none, rather than a degenerate
    /// zero-width one.
    #[test]
    fn a_bucket_with_no_bands_at_all_reports_none() {
        let p = pts(&[(0.0, 10.0), (1.0, 20.0), (2.0, 30.0), (3.0, 40.0)]);
        let bands = vec![None, None, None, None];
        let out = reduce_boxplot(&p, Some(&bands), None, 1, IQR);
        assert_eq!(out.len(), 1);
        assert_eq!((out[0].unc_lo, out[0].unc_hi), (None, None));
    }

    #[test]
    fn uncertainty_band_serializes_only_when_present() {
        let with = EnvPoint {
            t: 0.0,
            min: 1.0,
            lo: 1.0,
            median: 1.0,
            hi: 1.0,
            max: 1.0,
            unc_lo: Some(0.9),
            unc_hi: Some(1.1),
            interpolated: false,
        };
        let without = EnvPoint {
            t: 0.0,
            min: 1.0,
            lo: 1.0,
            median: 1.0,
            hi: 1.0,
            max: 1.0,
            unc_lo: None,
            unc_hi: None,
            interpolated: false,
        };
        let s_with = serde_json::to_string(&with).unwrap();
        assert!(
            s_with.contains("unc_lo") && s_with.contains("unc_hi"),
            "{s_with}"
        );
        let s_without = serde_json::to_string(&without).unwrap();
        assert!(
            !s_without.contains("unc"),
            "absent band omitted: {s_without}"
        );
    }

    /// A display point's and a scalar's non-finite numbers are the
    /// Prometheus strings in JSON, finite ones numbers, and both read back;
    /// a point written as numbers only, as before, still reads.
    #[test]
    fn non_finite_display_numbers_are_strings_and_read_back() {
        let p = EnvPoint::new(
            1.0,
            f64::NEG_INFINITY,
            0.5,
            f64::INFINITY,
            f64::INFINITY,
            f64::NAN,
        )
        .with_band(Some((2.0, f64::INFINITY)));
        let json = serde_json::to_value(p).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "t": 1.0, "min": "-Inf", "lo": 0.5, "median": "+Inf",
                "hi": "+Inf", "max": "NaN", "unc_lo": 2.0, "unc_hi": "+Inf",
            })
        );
        let back: EnvPoint = serde_json::from_value(json).unwrap();
        assert_eq!(
            (
                back.min,
                back.lo,
                back.median,
                back.hi,
                back.unc_lo,
                back.unc_hi
            ),
            (
                f64::NEG_INFINITY,
                0.5,
                f64::INFINITY,
                f64::INFINITY,
                Some(2.0),
                Some(f64::INFINITY)
            )
        );
        assert!(back.max.is_nan());

        let old: EnvPoint = serde_json::from_str(
            r#"{"t":1,"min":1,"lo":2,"median":3,"hi":4,"max":5,"unc_lo":0.5,"unc_hi":6}"#,
        )
        .unwrap();
        assert_eq!(
            old,
            EnvPoint::new(1.0, 1.0, 2.0, 3.0, 4.0, 5.0).with_band(Some((0.5, 6.0)))
        );

        let scalar = DisplayResult::Scalar {
            result: (1.0, f64::NAN),
            notices: Vec::new(),
        };
        let json = serde_json::to_value(&scalar).unwrap();
        assert_eq!(json["result"], serde_json::json!([1.0, "NaN"]));
        let DisplayResult::Scalar { result, .. } = serde_json::from_value(json).unwrap() else {
            panic!("not a scalar")
        };
        assert!(result.1.is_nan());
    }

    fn reduced(
        points: &[(f64, f64)],
        bands: Option<&[Option<(f64, f64)>]>,
        interpolated: Option<&[bool]>,
        width: Option<f64>,
    ) -> Vec<EnvPoint> {
        let mut r = BucketReducer::new(width, IQR);
        for (i, (t, v)) in points.iter().enumerate() {
            r.push(
                *t,
                *v,
                bands.and_then(|b| b[i]),
                interpolated.is_some_and(|f| f[i]),
            );
        }
        r.finish(HashMap::new(), 1.0, &DisplayOptions::default())
            .points
    }

    /// For a series over the whole range, the streaming reducer gives what
    /// `reduce_boxplot` gives, bands, holes and interpolated points included,
    /// except that a bucket holding one point keeps that point's time.
    #[test]
    fn the_streaming_reducer_matches_reduce_boxplot_over_the_whole_range() {
        let points: Vec<(f64, f64)> = (0..3600u64)
            .filter(|t| !(1000..1100).contains(t))
            .map(|t| (t as f64, ((t * 7919) % 101) as f64))
            .collect();
        let bands: Vec<Option<(f64, f64)>> = points
            .iter()
            .map(|(t, v)| (!(*t as u64).is_multiple_of(13)).then_some((v - 1.0, v + 2.0)))
            .collect();
        let interpolated: Vec<bool> = points
            .iter()
            .map(|(t, _)| (*t as u64).is_multiple_of(17))
            .collect();
        for budget in [0, 50, 500, 3600, 5000] {
            let width = bucket_width(0.0, 3599.0, 1.0, budget);
            for (b, f) in [
                (None, None),
                (Some(&bands[..]), None),
                (Some(&bands[..]), Some(&interpolated[..])),
            ] {
                let mut expected = reduce_boxplot(&points, b, f, budget, IQR);
                if let Some(w) = width.filter(|_| points.len() > budget) {
                    for e in &mut expected {
                        let one: Vec<f64> = points
                            .iter()
                            .map(|(t, _)| *t)
                            .filter(|t| (t / w).floor() * w == e.t)
                            .collect();
                        if let [t] = one[..] {
                            e.t = t;
                        }
                    }
                }
                assert_eq!(reduced(&points, b, f, width), expected, "budget {budget}");
            }
        }
    }

    /// A series over part of the range takes the range's buckets, as every
    /// other series of the query does.
    #[test]
    fn a_short_series_takes_the_ranges_buckets() {
        let width = bucket_width(0.0, 3599.0, 1.0, 60);
        assert_eq!(width, Some(60.0));
        let points: Vec<(f64, f64)> = (600..720u64).map(|t| (t as f64, 1.0)).collect();
        let out = reduced(&points, None, None, width);
        assert_eq!(
            out.iter().map(|p| p.t).collect::<Vec<_>>(),
            vec![600.0, 660.0]
        );
    }

    /// The budget holds for points closer together than the query's step.
    #[test]
    fn points_off_the_step_grid_keep_to_the_budget() {
        let width = bucket_width(1.0, 600.0, 60.0, 50);
        let points: Vec<(f64, f64)> = (1..600u64).map(|t| (t as f64, t as f64)).collect();
        let mut r = BucketReducer::new(width, IQR);
        for (t, v) in &points {
            r.push(*t, *v, None, false);
        }
        let s = r.finish(HashMap::new(), 60.0, &DisplayOptions::default());
        assert!(s.points.len() <= 51, "{} points", s.points.len());
        assert!(s.decimated);
    }

    /// A series sparser than the buckets keeps each point at its own time
    /// and is not marked decimated.
    #[test]
    fn a_point_alone_in_its_bucket_keeps_its_time() {
        let width = bucket_width(0.0, 3600.0, 1.0, 500);
        let points: Vec<(f64, f64)> = (0..360u64).map(|k| ((3 + 10 * k) as f64, 1.0)).collect();
        let mut r = BucketReducer::new(width, IQR);
        for (t, v) in &points {
            r.push(*t, *v, Some((0.5, 1.5)), false);
        }
        let s = r.finish(HashMap::new(), 1.0, &DisplayOptions::default());
        assert!(!s.decimated);
        assert_eq!(
            s.points.iter().map(|p| p.t).collect::<Vec<_>>(),
            points.iter().map(|(t, _)| *t).collect::<Vec<_>>()
        );
        assert_eq!(
            (s.points[0].unc_lo, s.points[0].unc_hi),
            (Some(0.5), Some(1.5))
        );
    }

    /// A range that fits the budget at its step comes back point by point,
    /// for a step under a second at epoch timestamps and for one that is
    /// not among the round widths.
    #[test]
    fn a_range_that_fits_the_budget_keeps_every_point() {
        for (start, step, n, budget) in [
            (1_790_144_092.0, 0.1, 40u64, 48),
            (1_790_144_092.0, 0.25, 400, 400),
            (0.0, 3.0, 49, 50),
        ] {
            let end = start + step * (n - 1) as f64;
            let width = bucket_width(start, end, step, budget);
            let points: Vec<(f64, f64)> = (0..n)
                .map(|k| (((start + step * k as f64) * 1e9).round() / 1e9, k as f64))
                .collect();
            let mut r = BucketReducer::new(width, IQR);
            for (t, v) in &points {
                r.push(*t, *v, None, false);
            }
            let out = r.finish(HashMap::new(), step, &DisplayOptions::default());
            assert!(!out.decimated, "step {step}");
            assert_eq!(
                out.points
                    .iter()
                    .map(|p| (p.t, p.median))
                    .collect::<Vec<_>>(),
                points,
                "step {step}"
            );
        }
    }
}
