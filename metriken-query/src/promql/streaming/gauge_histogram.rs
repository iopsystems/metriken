//! Gauge histograms, read as state: at each evaluation time, each series'
//! latest row within its staleness window, summed bucket by bucket across
//! the series a result pools. No value is a difference between two rows.
//!
//! A gauge histogram's row is the distribution of something now (free
//! extents per size, queue lengths across queues), not observations since
//! the previous row, so the counting histograms' per-row and per-stride
//! deltas (`super::histogram`) do not apply. The rules are those of
//! `docs/journal/2026-10-21-gauge-histogram.md`:
//!
//! - evaluation times are a gauge's: the grid `start + k·step` (the start
//!   snapped down to a step boundary in grid mode), the instant itself, or
//!   [`QueryOptions::eval_timestamps`](crate::QueryOptions::eval_timestamps);
//! - a read is parts (`DataSource::gauge_histogram_parts`), each a stream
//!   whose rows share one interval: a row has a value at `t` when it is its
//!   series' latest row in its part at or before `t` and within
//!   `max(step, its part's interval)` of `t`, as a gauge is held. A series in
//!   several parts (one series recorded by several sources of a process
//!   group) takes the latest of its parts' rows that have a value at `t`;
//! - the qualifying series' states are summed bucket by bucket, per group
//!   for `histogram_count`/`sum`/`mean` with `by`/`without`, all together
//!   for the quantiles and the heatmap. Parts of different bucket
//!   configurations are rebucketed to the coarsest common one.
//! - an empty state (series present, no items) is a count and a sum of 0
//!   and has no quantile and no mean.

use ::histogram::{Config, CumulativeROHistogramRef};

use super::histogram::{
    apply_quantiles, assign_group_index, bucket_weighted_sum, build_grouped_output, flush_accum,
    grouped_quantile_samples, quantile_keys, Accum, QuantileRow,
};
use super::{derive_group_labels, GroupBy};
use crate::histogram_stream::{common_config, HistogramRow, HistogramStream};
use crate::labels::Labels;
use crate::promql::{HistogramHeatmapResult, MatrixSample};
use crate::types::HistogramSnapshot;

/// What a call computes from the summed state at each time.
#[derive(Clone, Copy)]
pub(crate) enum Reduce {
    Count,
    Sum,
    Mean,
}

/// The evaluation times of a range: `eval` within `[start_ns, end_ns]`,
/// sorted and without repeats, when given, else `start_ns + k·step_ns` up to
/// `end_ns`, or `start_ns` alone for a zero step or a range of one point. The
/// caller snaps `start_ns` as the gauge grid does.
///
/// A grid is not collected: a range at a step of a nanosecond has more
/// times than memory holds. [`Times::at`] and [`Times::seek`] reach any of
/// them.
pub(crate) fn times(start_ns: u64, end_ns: u64, step_ns: u64, eval: Option<&[u64]>) -> Times {
    if let Some(points) = eval {
        // In order and once each: the walk reads each part's rows forward.
        let mut times: Vec<u64> = points
            .iter()
            .copied()
            .filter(|t| (start_ns..=end_ns).contains(t))
            .collect();
        times.sort_unstable();
        times.dedup();
        return Times::Points(times);
    }
    if step_ns == 0 || end_ns <= start_ns {
        return Times::Grid {
            start_ns,
            step_ns: 1,
            last: 0,
        };
    }
    Times::Grid {
        start_ns,
        step_ns,
        last: (end_ns - start_ns) / step_ns,
    }
}

/// The evaluation times of a read, in order: see [`times`].
pub(crate) enum Times {
    Points(Vec<u64>),
    /// `start_ns + k·step_ns` for `k` in `0..=last`; the last of them is at
    /// most the range's end, so none overflows.
    Grid {
        start_ns: u64,
        step_ns: u64,
        last: u64,
    },
}

impl Times {
    /// The time at position `k`, or `None` past the last.
    pub(crate) fn at(&self, k: u64) -> Option<u64> {
        match self {
            Times::Points(points) => usize::try_from(k).ok().and_then(|k| points.get(k).copied()),
            Times::Grid {
                start_ns,
                step_ns,
                last,
            } => (k <= *last).then(|| start_ns + k * step_ns),
        }
    }

    /// The position of the first time at or after `t`, which may be past
    /// the last.
    fn seek(&self, t: u64) -> u64 {
        match self {
            Times::Points(points) => points.partition_point(|&p| p < t) as u64,
            Times::Grid {
                start_ns, step_ns, ..
            } => t.saturating_sub(*start_ns).div_ceil(*step_ns),
        }
    }

    pub(crate) fn first(&self) -> Option<u64> {
        self.at(0)
    }

    pub(crate) fn last(&self) -> Option<u64> {
        match self {
            Times::Points(points) => points.last().copied(),
            Times::Grid { last, .. } => self.at(*last),
        }
    }
}

/// One part of a read: a stream whose rows share an interval, and how long
/// a row of it is held, in nanoseconds.
pub(crate) type Part = (HistogramStream, u64);

/// A read's parts with their series unified by labels.
struct Merged {
    config: Config,
    /// Every series, by labels, across the parts.
    series: Vec<Labels>,
    parts: Vec<PartState>,
}

struct PartState {
    rows: std::iter::Peekable<Box<dyn Iterator<Item = HistogramRow> + Send>>,
    /// Each of the part's series' position in `Merged::series`.
    global: Vec<usize>,
    staleness_ns: u64,
    latest: Vec<Option<(u64, HistogramSnapshot)>>,
}

fn merged(parts: Vec<Part>) -> Option<Merged> {
    let config = common_config(parts.iter().map(|(s, _)| s.meta.config))?;
    let mut series: Vec<Labels> = Vec::new();
    // By labels, as `merge_streams` does: a linear search per series made a
    // read of n series cost n² comparisons.
    let mut index: std::collections::HashMap<Labels, usize> = std::collections::HashMap::new();
    let mut states = Vec::with_capacity(parts.len());
    for (stream, staleness_ns) in parts {
        let stream = stream.rebucketed(config);
        let global = stream
            .meta
            .series
            .iter()
            .map(|labels| {
                *index.entry(labels.clone()).or_insert_with(|| {
                    series.push(labels.clone());
                    series.len() - 1
                })
            })
            .collect::<Vec<_>>();
        states.push(PartState {
            latest: vec![None; global.len()],
            rows: stream.rows.peekable(),
            global,
            staleness_ns,
        });
    }
    Some(Merged {
        config,
        series,
        parts: states,
    })
}

/// Walk the parts' rows along `times`, keeping each series' latest row per
/// part, and call `at` at each time with the per-group sums of the states
/// of the series with a value there (see the module docs), and which groups
/// had one. The accumulators must be drained by `at`.
fn walk(
    mut m: Merged,
    times: &Times,
    series_group: &[usize],
    groups: usize,
    mut at: impl FnMut(u64, &mut [Accum], &[bool]),
) {
    let mut accums: Vec<Accum> = (0..groups).map(|_| Accum::new(m.config)).collect();
    let mut present = vec![false; groups];
    // Per series: the part and position of its answering row at this time.
    let mut best: Vec<Option<(u64, usize, usize)>> = vec![None; m.series.len()];
    let mut k = 0;
    while let Some(t) = times.at(k) {
        best.fill(None);
        for (pi, part) in m.parts.iter_mut().enumerate() {
            while let Some(row) = part.rows.next_if(|r| r.timestamp <= t) {
                part.latest[row.series_idx] = Some((row.timestamp, row.snapshot));
            }
            for (local, row) in part.latest.iter().enumerate() {
                let Some((ts, _)) = row else { continue };
                if t - ts > part.staleness_ns {
                    continue;
                }
                let g = part.global[local];
                if best[g].is_none_or(|(b, _, _)| *ts > b) {
                    best[g] = Some((*ts, pi, local));
                }
            }
        }
        present.fill(false);
        for (series, chosen) in best.iter().enumerate() {
            let Some((_, pi, local)) = *chosen else {
                continue;
            };
            let (_, snapshot) = m.parts[pi].latest[local].as_ref().expect("chosen above");
            let g = series_group[series];
            present[g] = true;
            add_state(snapshot, &mut accums[g]);
        }
        at(t, &mut accums, &present);
        // A grid of a nanosecond step over every nanosecond ends at
        // `u64::MAX`.
        let Some(after) = k.checked_add(1) else {
            break;
        };
        k = if best.iter().any(Option::is_some) {
            after
        } else {
            // No row is held, and none is until a part's next row: go to
            // the first time at or after it, so a fine step over a long
            // stretch without rows costs nothing.
            let Some(next) = m
                .parts
                .iter_mut()
                .filter_map(|part| part.rows.peek().map(|r| r.timestamp))
                .min()
            else {
                break;
            };
            times.seek(next).max(after)
        };
    }
}

/// Add a state (cumulative sparse buckets) into `accum` as per-bucket
/// counts.
fn add_state(snapshot: &HistogramSnapshot, accum: &mut Accum) {
    let mut below = 0u64;
    for (&idx, &cumulative) in snapshot.index.iter().zip(&snapshot.count) {
        let count = cumulative.saturating_sub(below);
        below = cumulative;
        if count > 0 {
            accum.add(idx, count);
        }
    }
}

/// `quantiles` of the summed state of each group of series `group_by` makes
/// at each of `times`, one `MatrixSample` per group and quantile, labelled
/// as the counting form labels them. `GroupBy::Include(&[])` sums every
/// series into one group with no labels of its own.
pub(crate) fn quantiles(
    parts: Vec<Part>,
    quantiles_in: &[f64],
    group_by: GroupBy<'_>,
    times: &Times,
    metric_name: &str,
) -> Vec<MatrixSample> {
    let Some(m) = merged(parts) else {
        return Vec::new();
    };
    let config = m.config;
    let (keys, floats) = quantile_keys(quantiles_in);
    if keys.is_empty() || m.series.is_empty() {
        return Vec::new();
    }
    let mut group_keys: Vec<Labels> = Vec::new();
    let series_group: Vec<usize> = m
        .series
        .iter()
        .map(|labels| assign_group_index(&mut group_keys, derive_group_labels(labels, group_by)))
        .collect();
    let groups = group_keys.len();
    let mut outputs: Vec<Vec<Vec<QuantileRow>>> =
        vec![vec![Vec::new(); quantiles_in.len()]; groups];
    let (mut idx, mut cnt) = (Vec::new(), Vec::new());
    walk(m, times, &series_group, groups, |t, accums, _| {
        for (accum, out) in accums.iter_mut().zip(outputs.iter_mut()) {
            if flush_accum(accum, &mut idx, &mut cnt) {
                apply_quantiles(config, &idx, &cnt, &floats, &keys, t, out);
            }
        }
    });
    grouped_quantile_samples(quantiles_in, group_keys, outputs, metric_name)
}

/// `histogram_count`, `histogram_sum` or `histogram_mean` of the summed
/// state of each group's series at each of `times`.
pub(crate) fn reduce(
    parts: Vec<Part>,
    reduce: Reduce,
    group_by: GroupBy<'_>,
    times: &Times,
    metric_name: &str,
) -> Vec<MatrixSample> {
    let Some(m) = merged(parts) else {
        return Vec::new();
    };
    let config = m.config;
    let mut group_keys: Vec<Labels> = Vec::new();
    let series_group: Vec<usize> = m
        .series
        .iter()
        .map(|labels| assign_group_index(&mut group_keys, derive_group_labels(labels, group_by)))
        .collect();
    let groups = group_keys.len();
    let mut values: Vec<Vec<(f64, f64)>> = vec![Vec::new(); groups];
    let mut bands: Vec<Vec<Option<(f64, f64)>>> = vec![Vec::new(); groups];
    let (mut idx, mut cnt) = (Vec::new(), Vec::new());
    walk(m, times, &series_group, groups, |t, accums, present| {
        for g in 0..groups {
            let held = flush_accum(&mut accums[g], &mut idx, &mut cnt);
            if !present[g] {
                continue;
            }
            let point = if held {
                let r = CumulativeROHistogramRef::from_parts_unchecked(config, &idx, &cnt);
                value(&r, reduce)
            } else {
                // Present with no items: a count and a sum of zero, and no
                // mean.
                match reduce {
                    Reduce::Count => Some((0.0, None)),
                    Reduce::Sum => Some((0.0, Some((0.0, 0.0)))),
                    Reduce::Mean => None,
                }
            };
            if let Some((v, band)) = point {
                values[g].push((crate::time::secs(t), v));
                bands[g].push(band);
            }
        }
    });
    build_grouped_output(metric_name, group_keys, values, Some(bands))
}

/// One reduction of a non-empty summed state: the value and its bucket
/// band, as the counting form reports them.
fn value(r: &CumulativeROHistogramRef<'_>, reduce: Reduce) -> Option<(f64, Option<(f64, f64)>)> {
    let c = r.total_count();
    match reduce {
        Reduce::Count => Some((c as f64, None)),
        Reduce::Sum => {
            let (lo, hi) = bucket_weighted_sum(r);
            r.mean().map(|m| (c as f64 * m, Some((lo, hi))))
        }
        Reduce::Mean => {
            let (lo, hi) = bucket_weighted_sum(r);
            r.mean()
                .map(|m| (m, (c > 0).then(|| (lo / c as f64, hi / c as f64))))
        }
    }
}

/// The summed state of every series at each of `times`, as a heatmap: a
/// column per time at which any series has a value (an empty state is a
/// column with no cells), a cell per non-empty bucket.
pub(crate) fn heatmap(parts: Vec<Part>, times: &Times) -> Option<HistogramHeatmapResult> {
    let m = merged(parts)?;
    let config: Config = m.config;
    if m.series.is_empty() {
        return None;
    }
    let all_bounds: Vec<u64> =
        ::histogram::Histogram::new(config.grouping_power(), config.max_value_power())
            .ok()?
            .iter()
            .map(|b| b.end())
            .collect();
    let series_group = vec![0; m.series.len()];
    let mut timestamps: Vec<f64> = Vec::new();
    let mut data: Vec<(usize, usize, f64)> = Vec::new();
    let (mut idx, mut cnt) = (Vec::new(), Vec::new());
    walk(m, times, &series_group, 1, |t, accums, present| {
        let held = flush_accum(&mut accums[0], &mut idx, &mut cnt);
        if !present[0] {
            return;
        }
        let column = timestamps.len();
        timestamps.push(crate::time::secs(t));
        if !held {
            return;
        }
        let mut below = 0u64;
        for (&bucket, &cumulative) in idx.iter().zip(&cnt) {
            let count = cumulative - below;
            below = cumulative;
            if count > 0 {
                data.push((column, bucket as usize, count as f64));
            }
        }
    });
    if timestamps.is_empty() {
        return None;
    }
    let min_value = data.iter().map(|d| d.2).fold(f64::MAX, f64::min);
    let max_value = data.iter().map(|d| d.2).fold(f64::MIN, f64::max);
    let lo_bucket = data.iter().map(|d| d.1).min();
    let hi_bucket = data.iter().map(|d| d.1).max();
    let (bucket_bounds, data) = match (lo_bucket, hi_bucket) {
        (Some(lo), Some(hi)) if hi < all_bounds.len() => (
            all_bounds[lo..=hi].to_vec(),
            data.into_iter().map(|(t, b, c)| (t, b - lo, c)).collect(),
        ),
        _ => (all_bounds, data),
    };
    Some(HistogramHeatmapResult {
        timestamps,
        bucket_bounds: bucket_bounds.into_iter().map(|b| b as f64).collect(),
        data,
        min_value: if min_value == f64::MAX {
            0.0
        } else {
            min_value
        },
        max_value: if max_value == f64::MIN {
            0.0
        } else {
            max_value
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::histogram_stream::{HistogramRow, HistogramStreamMeta};

    const S: u64 = 1_000_000_000;

    fn snap(buckets: &[(u32, u64)]) -> HistogramSnapshot {
        let mut running = 0;
        HistogramSnapshot {
            index: buckets.iter().map(|b| b.0).collect(),
            count: buckets
                .iter()
                .map(|b| {
                    running += b.1;
                    running
                })
                .collect(),
        }
    }

    fn stream(rows: Vec<(usize, u64, HistogramSnapshot)>, series: usize) -> HistogramStream {
        HistogramStream {
            meta: HistogramStreamMeta {
                config: Config::new(0, 16).unwrap(),
                series: (0..series)
                    .map(|i| {
                        let mut l = Labels::default();
                        l.inner.insert("dev".to_string(), format!("d{i}"));
                        l
                    })
                    .collect(),
            },
            rows: Box::new(rows.into_iter().map(|(series_idx, timestamp, snapshot)| {
                HistogramRow {
                    series_idx,
                    timestamp,
                    snapshot,
                    resumes: false,
                    overflow: None,
                    scale: 1.0,
                }
            })),
        }
    }

    /// Series are unified across parts by a label index. 20,000 series in
    /// each of two parts take n² label comparisons with a linear search
    /// (several seconds in a debug build) and milliseconds with the index;
    /// the bound is far above either build's linear time.
    #[test]
    fn many_series_unify_in_linear_time() {
        let n = 20_000;
        let mk = || stream((0..n).map(|i| (i, 10 * S, snap(&[(1, 1)]))).collect(), n);
        let t0 = std::time::Instant::now();
        let m = merged(vec![(mk(), S), (mk(), S)]).unwrap();
        let elapsed = t0.elapsed();
        assert_eq!(m.series.len(), n, "the two parts' series are one set");
        assert_eq!(m.parts[0].global, m.parts[1].global);
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "unifying {n} series took {elapsed:?}"
        );
    }

    /// With no row held, the walk resumes at the first time at or after the
    /// earliest next row of any part: nothing is held before 10 s, nor from
    /// 12 s to 19 s, and each row is held a second. Over a grid and over a
    /// list of the same times, so a skip one time too far, a list's seek
    /// that passes a time equal to the row's, or a resume at the latest
    /// part's next row instead of the earliest's each drops a point.
    #[test]
    fn a_gap_resumes_at_the_next_row_of_any_part() {
        let one = |at: u64| (stream(vec![(0, at, snap(&[(1, at / S)]))], 1), S);
        let points: Vec<u64> = (0..=30).map(|t| t * S).collect();
        for eval in [None, Some(&points[..])] {
            let got = reduce(
                vec![one(10 * S), one(20 * S)],
                Reduce::Count,
                GroupBy::Include(&[]),
                &times(0, 30 * S, S, eval),
                "free",
            );
            assert_eq!(
                got[0].values,
                [(10.0, 10.0), (11.0, 10.0), (20.0, 20.0), (21.0, 20.0)],
                "times as a {}",
                if eval.is_some() { "list" } else { "grid" }
            );
        }
    }

    /// Two equal states in a row read as that state twice, not as an empty
    /// delta; a state that shrinks in one bucket and grows in another reads
    /// as the new state, not as the growth alone.
    #[test]
    fn a_count_is_the_state_not_a_difference() {
        let rows = vec![
            (0, 10 * S, snap(&[(1, 100), (3, 10)])),
            (0, 11 * S, snap(&[(1, 100), (3, 10)])),
            (0, 12 * S, snap(&[(1, 90), (3, 15)])),
        ];
        let got = reduce(
            vec![(stream(rows, 1), S)],
            Reduce::Count,
            GroupBy::Include(&[]),
            &times(10 * S, 12 * S, S, None),
            "free",
        );
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].values, [(10.0, 110.0), (11.0, 110.0), (12.0, 105.0)]);
    }

    /// Series sum bucket-wise; a series is held a staleness window past its
    /// latest row and not beyond.
    #[test]
    fn series_sum_and_go_stale() {
        let rows = vec![
            (0, 10 * S, snap(&[(1, 5)])),
            (1, 10 * S, snap(&[(1, 7)])),
            (0, 11 * S, snap(&[(1, 5)])),
            (0, 12 * S, snap(&[(1, 5)])),
        ];
        let got = reduce(
            vec![(stream(rows, 2), S)],
            Reduce::Count,
            GroupBy::Include(&[]),
            &times(10 * S, 13 * S, S, None),
            "free",
        );
        // d1's only row (10 s) is held to 11 s; d0 has no row after 12 s.
        assert_eq!(
            got[0].values,
            [(10.0, 12.0), (11.0, 12.0), (12.0, 5.0), (13.0, 5.0)]
        );
    }

    #[test]
    fn an_empty_state_has_a_count_of_zero_and_no_quantile() {
        let rows = vec![(0, 10 * S, snap(&[]))];
        let s = || stream(vec![(0, 10 * S, snap(&[]))], 1);
        let count = reduce(
            vec![(s(), S)],
            Reduce::Count,
            GroupBy::Include(&[]),
            &times(10 * S, 10 * S, S, None),
            "free",
        );
        assert_eq!(count[0].values, [(10.0, 0.0)]);
        assert!(reduce(
            vec![(s(), S)],
            Reduce::Mean,
            GroupBy::Include(&[]),
            &times(10 * S, 10 * S, S, None),
            "free"
        )
        .is_empty());
        assert!(quantiles(
            vec![(stream(rows, 1), S)],
            &[0.5],
            GroupBy::Include(&[]),
            &times(10 * S, 10 * S, S, None),
            "free"
        )
        .is_empty());
    }

    /// The quantile is the state's, from the bucket it lands in: of 3 items
    /// of size 1 and 1 of size 4 to 7, the median is in bucket 1 and the max
    /// in bucket 3.
    #[test]
    fn quantiles_of_the_summed_state() {
        let rows = vec![
            (0, 10 * S, snap(&[(1, 2)])),
            (1, 10 * S, snap(&[(1, 1), (3, 1)])),
        ];
        let got = quantiles(
            vec![(stream(rows, 2), S)],
            &[0.5, 1.0],
            GroupBy::Include(&[]),
            &times(10 * S, 10 * S, S, None),
            "free",
        );
        let by_q: Vec<(String, f64)> = got
            .iter()
            .map(|m| (m.metric["quantile"].clone(), m.values[0].1))
            .collect();
        assert_eq!(by_q, [("0.5".to_string(), 1.0), ("1".to_string(), 7.0)]);
    }

    #[test]
    fn a_heatmap_column_is_the_state() {
        let rows = vec![
            (0, 10 * S, snap(&[(1, 3), (3, 1)])),
            (0, 11 * S, snap(&[(1, 2), (3, 2)])),
        ];
        let h = heatmap(vec![(stream(rows, 1), S)], &times(10 * S, 11 * S, S, None)).unwrap();
        assert_eq!(h.timestamps, [10.0, 11.0]);
        assert_eq!(h.bucket_bounds, [1.0, 3.0, 7.0]);
        assert_eq!(h.data, [(0, 0, 3.0), (0, 2, 1.0), (1, 0, 2.0), (1, 2, 2.0)]);
    }

    /// A series in two parts takes the latest row either part still holds:
    /// a fine part's row is held for the fine part's interval, not the
    /// coarse part's.
    #[test]
    fn each_part_holds_its_rows_for_its_own_interval() {
        // Fine: rows at 10 and 11 s, held 1 s. Coarse: a row at 0 s, held
        // 20 s. One series (the same labels).
        let fine = stream(
            vec![(0, 10 * S, snap(&[(1, 5)])), (0, 11 * S, snap(&[(1, 6)]))],
            1,
        );
        let coarse = stream(vec![(0, 0, snap(&[(1, 1)]))], 1);
        let got = reduce(
            vec![(fine, S), (coarse, 20 * S)],
            Reduce::Count,
            GroupBy::Include(&[]),
            &times(9 * S, 14 * S, S, None),
            "free",
        );
        assert_eq!(got.len(), 1);
        // 9 s: only the coarse row (0 s, held to 20 s). 10, 11: the fine
        // rows. 12: the fine row at 11 s, held 1 s. 13, 14: the fine row has
        // gone stale, and the coarse row answers again.
        assert_eq!(
            got[0].values,
            [
                (9.0, 1.0),
                (10.0, 5.0),
                (11.0, 6.0),
                (12.0, 6.0),
                (13.0, 1.0),
                (14.0, 1.0)
            ]
        );
    }
}
