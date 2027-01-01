//! `increase(x[r])` over a process group of several members (S9).
//!
//! `rate` over a group takes each point from one member: the rate over a
//! member's part of the window is the rate. An increase is not, so a point
//! here is the sum over the window's pieces: `[t - r, t]` is cut at the
//! edges of every member's runs of rows (S3), each piece is answered by the
//! first member in rank order (finest first, then the tie rule) whose rows
//! are on both sides of its middle, or else the first whose run holds it
//! (up to an interval past its last row), and each adds that member's
//! reset-adjusted increase across it, interpolated between its rows, from
//! its run's first row to the member's last row. Where a later piece starts
//! after the earlier one ends, or `t` is after the last piece's end (the
//! window ends past a member's last row, at another member's row after a
//! hole or its first row), the counter's increase between them is added
//! where the counter runs on. It starts at the latest end of any counted
//! piece, or at the window's start if that is later (a member held past a
//! last row before the window clamps there): then only the part in the
//! window is added, from the next piece's member's increase since the
//! window's start where it reaches it (as when the window starts in a
//! stretch nobody answers), or else taking the increase across the
//! stretch as linear in time. The counter runs on within one member
//! (across a hole in its rows, from its reset-adjusted values) and between
//! members of one producer epoch (copies of one process) as the forward
//! difference: a lower value there adds nothing, so a disagreement between
//! two reads is not taken for a reset, and a reset that falls between two
//! members' rows (a counter that wraps, or a sampler that zeroes on read)
//! is not counted either. Nothing is added at the instant one member hands
//! over to another, nor across a restart (members of two epochs): the
//! counter started again, and the counts between the last row before the
//! restart and the first after it were read by neither. A window whose
//! only count is such a stretch to its end, ending at a lower value in
//! another member that does not reach the window's start, has no point:
//! the increase across it is not known.

use std::collections::HashMap;

use crate::labels::Labels;
use crate::types::CounterSample;

use super::per_source::runs;
use super::rate::{counter_increase, held_past, typical_spacing};
use super::{Point, SPACING_PROBE};

/// One member's samples of each series it holds, in rank order among the
/// group's members.
pub(crate) struct MemberRows {
    /// The member's producer epoch, `None` when its source has none.
    pub epoch: Option<String>,
    /// The member's interval for the counter.
    pub interval_ns: u64,
    /// Whether a later producer epoch of its source follows the member
    /// (`EpochEdges::before_restart`): its series end with their last rows.
    pub before_restart: bool,
    /// Each series' samples, in time order, within the member's span.
    pub series: Vec<(Labels, Vec<CounterSample>)>,
}

/// One member's rows of one series.
struct Track {
    /// `(time, raw value, reset-adjusted cumulative increase)` per row.
    rows: Vec<(u64, f64, f64)>,
    runs: Vec<(u64, u64)>,
    interval_ns: u64,
}

/// The times of `samples` in which each is later than the one before.
fn row_times(samples: &[CounterSample]) -> Vec<u64> {
    let mut ts: Vec<u64> = Vec::with_capacity(samples.len());
    for s in samples {
        if ts.last().is_none_or(|&t| s.ts > t) {
            ts.push(s.ts);
        }
    }
    ts
}

/// Per series of `members`, the time a point past its last row is
/// evaluated at, for a series held there in a range ending at `end_ns`:
/// its latest row at or before the end, when some member whose rows all
/// are at or before the end is held past its own last row ([`held_past`]),
/// as that member's `rate` is. A member with a row after the end is not
/// held: it reads across the end, or resumes after it.
pub(crate) fn holds(members: &[MemberRows], end_ns: u64) -> HashMap<Labels, u64> {
    let mut last_row: HashMap<&Labels, (u64, bool)> = HashMap::new();
    for m in members {
        for (labels, samples) in &m.series {
            let ts = row_times(samples);
            let within = ts.partition_point(|&t| t <= end_ns);
            let Some(&last) = ts[..within].last() else {
                continue;
            };
            let held = within == ts.len()
                && held_past(
                    m.before_restart,
                    ts.len(),
                    last,
                    end_ns,
                    typical_spacing(
                        ts.windows(2)
                            .map(|w| w[1] - w[0])
                            .take(SPACING_PROBE - 1)
                            .collect(),
                    ),
                );
            let entry = last_row.entry(labels).or_insert((last, false));
            entry.0 = entry.0.max(last);
            entry.1 |= held;
        }
    }
    last_row
        .into_iter()
        .filter(|(_, (_, held))| *held)
        .map(|(labels, (last, _))| (labels.clone(), last))
        .collect()
}

impl Track {
    fn new(samples: Vec<CounterSample>, interval_ns: u64) -> Self {
        let mut rows: Vec<(u64, f64, f64)> = Vec::with_capacity(samples.len());
        let mut prev: Option<CounterSample> = None;
        let mut cum = 0.0;
        for s in samples {
            if prev.is_some_and(|p| s.ts <= p.ts) {
                continue;
            }
            if let Some(p) = prev {
                cum += counter_increase(p.value, s.value);
            }
            rows.push((s.ts, s.value.as_f64(), cum));
            prev = Some(s);
        }
        let ts: Vec<u64> = rows.iter().map(|r| r.0).collect();
        let runs = if ts.is_empty() { Vec::new() } else { runs(&ts) };
        Self {
            rows,
            runs,
            interval_ns,
        }
    }

    /// The run holding `t`: from its first row to one interval past its
    /// last (`per_source::Coverage::run_at`).
    fn run_at(&self, t: u64) -> Option<(u64, u64)> {
        let i = self.runs.partition_point(|r| r.0 <= t);
        let run = *self.runs.get(i.checked_sub(1)?)?;
        (t <= run.1.saturating_add(self.interval_ns)).then_some(run)
    }

    /// The run whose rows are on both sides of `t`, or at it.
    fn run_within(&self, t: u64) -> Option<(u64, u64)> {
        self.run_at(t).filter(|run| t <= run.1)
    }

    /// `t`, from `run`'s first row to the member's last, and the raw value
    /// and cumulative increase there, interpolated between the rows either
    /// side; and whether `t` is past `run`'s last row, interpolated across
    /// the hole after it, as a `rate` interpolates across one.
    fn at(&self, run: (u64, u64), t: u64) -> (u64, f64, f64, bool) {
        let last = self.rows.last().map_or(run.1, |r| r.0);
        let t = t.clamp(run.0, last.max(run.0));
        let i = self.rows.partition_point(|r| r.0 <= t);
        let (t0, raw0, cum0) = self.rows[i - 1];
        if t0 == t || i == self.rows.len() {
            return (t, raw0, cum0, false);
        }
        let (t1, _, cum1) = self.rows[i];
        let frac = (t - t0) as f64 / (t1 - t0) as f64;
        let added = (cum1 - cum0) * frac;
        (t, raw0 + added, cum0 + added, t > run.1)
    }
}

impl Track {
    /// The cumulative increase at `t` interpolated between the member's
    /// rows either side of it, across a hole too, when one is at or before
    /// `t` no more than a reach (two of the interval) before it, as a
    /// `rate`'s window starts (`range_start`).
    fn reached(&self, t: u64) -> Option<f64> {
        let i = self.rows.partition_point(|r| r.0 <= t);
        let (t0, _, cum0) = *self.rows.get(i.checked_sub(1)?)?;
        if t - t0 > self.interval_ns.saturating_mul(2) {
            return None;
        }
        let Some(&(t1, _, cum1)) = self.rows.get(i) else {
            return (t0 == t).then_some(cum0);
        };
        Some(cum0 + (cum1 - cum0) * (t - t0) as f64 / (t1 - t0) as f64)
    }
}

/// `increase(x[range_ns])` at each of `times` over `members` (in rank
/// order), per series, in the order the series first appear. A series has
/// a point at `t` where a member's run holds `t` and the member has a row
/// at or after it, as a member's `rate` has a point. Where none has, and
/// the series is held ([`holds`], decided from the rows a read for `times`
/// gives), a point past the time it holds at is the increase over the same
/// span ending there, which may be a later member's row than the held
/// member's. The members must have each held series' rows from where an
/// instant at that time reads them. With `only_held`, only held points
/// are given, one at each time past the time a series holds at, whether
/// or not a member reads that time: the caller keeps those where the rows
/// it decides from give no point. A point that crosses a stretch no member
/// read is interpolated; no point carries a band.
pub(crate) fn increase(
    members: Vec<MemberRows>,
    times: &[u64],
    range_ns: u64,
    holds: &HashMap<Labels, u64>,
    only_held: bool,
) -> Vec<(Labels, Vec<Point>)> {
    let n = members.len();
    let epochs: Vec<Option<String>> = members.iter().map(|m| m.epoch.clone()).collect();
    let mut order: Vec<Labels> = Vec::new();
    let mut by_series: HashMap<Labels, Vec<Option<Track>>> = HashMap::new();
    for (i, m) in members.into_iter().enumerate() {
        for (labels, samples) in m.series {
            let tracks = by_series.entry(labels.clone()).or_insert_with(|| {
                order.push(labels.clone());
                (0..n).map(|_| None).collect()
            });
            tracks[i] = Some(Track::new(samples, m.interval_ns));
        }
    }
    // Whether the counter runs on from member `a`'s rows to member `b`'s.
    let continues = |a: usize, b: usize| a == b || (epochs[a].is_some() && epochs[a] == epochs[b]);
    order
        .into_iter()
        .map(|labels| {
            let tracks = by_series.remove(&labels).expect("listed");
            let holder = |t: u64| {
                (0..n).find_map(|i| {
                    let track = tracks[i].as_ref()?;
                    track.run_at(t).map(|run| (i, run))
                })
            };
            // A piece's member: one whose rows are on both sides of it
            // first, so a member that holds it only in the interval after
            // its last row hands it to one that read it.
            let answerer = |t: u64| {
                (0..n)
                    .find_map(|i| {
                        let track = tracks[i].as_ref()?;
                        track.run_within(t).map(|run| (i, run))
                    })
                    .or_else(|| holder(t))
            };
            // The increase from where the last piece ended to where the
            // next starts, `(member, time, raw, cumulative)` each, over the
            // part of it from the window's start `from`. A piece held past
            // its member's last row ends there, which can be before
            // `from`: the stretch then starts at `from`, where the next
            // member reaches it (`cum_from`, its cumulative increase
            // there, as the window starts in a stretch nobody answers),
            // or else with the increase across the stretch taken as linear
            // in time, as between two rows.
            let bridge = |from: u64,
                          (lm, lt, lraw, lcum): (usize, u64, f64, f64),
                          (m, p, raw_p, cum_p): (usize, u64, f64, f64),
                          cum_from: Option<f64>|
             -> Option<f64> {
                if p <= lt.max(from) {
                    return None;
                }
                if lt < from {
                    if let Some(cum_from) = cum_from {
                        return Some(cum_p - cum_from);
                    }
                }
                if !continues(lm, m) {
                    return None;
                }
                let added = if lm == m {
                    cum_p - lcum
                } else {
                    (raw_p - lraw).max(0.0)
                };
                Some(if lt < from {
                    added * (p - from) as f64 / (p - lt) as f64
                } else {
                    added
                })
            };
            // Where a last piece ends before the window, the cumulative
            // increase at the window's start of `track`, if it reaches it.
            let cum_from = |track: &Track, l: (usize, u64, f64, f64), from: u64| {
                (l.1 < from).then(|| track.reached(from)).flatten()
            };
            // Whether a member's run holds `t` and the member has a row at
            // or after it.
            let read_at = |t: u64| {
                tracks.iter().flatten().any(|track| {
                    track.run_at(t).is_some() && track.rows.last().is_some_and(|r| r.0 >= t)
                })
            };
            let hold = holds.get(&labels).copied();
            let mut points = Vec::new();
            for &out in times {
                let t = match hold {
                    Some(last) if out > last && (only_held || !read_at(out)) => last,
                    _ if only_held => continue,
                    _ => out,
                };
                if !read_at(t) {
                    continue;
                }
                let from = t.saturating_sub(range_ns);
                let mut cuts = vec![from, t];
                for track in tracks.iter().flatten() {
                    // The runs touching the window: starting at or before `t`
                    // and held past `from`.
                    let upto = track.runs.partition_point(|r| r.0 <= t);
                    for &(first, last) in track.runs[..upto]
                        .iter()
                        .rev()
                        .take_while(|r| r.1.saturating_add(track.interval_ns) >= from)
                    {
                        cuts.push(first);
                        cuts.push(last);
                        cuts.push(last.saturating_add(track.interval_ns));
                    }
                }
                cuts.retain(|c| (from..=t).contains(c));
                cuts.sort_unstable();
                cuts.dedup();
                let mut total = 0.0;
                let mut read = false;
                let mut interpolated = false;
                // The member, time, raw value and cumulative increase the
                // last piece ended at.
                let mut last: Option<(usize, u64, f64, f64)> = None;
                let mut gap = false;
                for w in cuts.windows(2) {
                    let (x, y) = (w[0], w[1]);
                    let Some((m, run)) = answerer(x + (y - x) / 2) else {
                        gap = true;
                        continue;
                    };
                    let track = tracks[m].as_ref().expect("holds");
                    let (p, raw_p, cum_p, across_p) = track.at(run, x);
                    let (q, raw_q, cum_q, across_q) = track.at(run, y);
                    interpolated |= across_p || across_q;
                    // The window starts in a stretch nobody answers: from
                    // the window's start where this member reaches it, as a
                    // `rate`'s window starts across a hole.
                    if last.is_none() && p > from {
                        if let Some(cum_from) = track.reached(from) {
                            total += cum_p - cum_from;
                            interpolated = true;
                            read = true;
                        }
                    }
                    if let Some(l) = last {
                        let reach = cum_from(track, l, from);
                        if let Some(added) = bridge(from, l, (m, p, raw_p, cum_p), reach) {
                            total += added;
                            interpolated |= gap || l.1 < from;
                        }
                    }
                    if q > p {
                        total += cum_q - cum_p;
                        read = true;
                    }
                    // A piece a coarser member answers can end, clamped to
                    // its last row, before the previous piece did; the next
                    // bridge starts from the later end, so nothing is
                    // counted twice.
                    if last.is_none_or(|l| q >= l.1) {
                        last = Some((m, q, raw_q, cum_q));
                    }
                    gap = false;
                }
                // A window ending after a stretch no member read, or
                // answered only by a member past its last row (which
                // clamps there): the counter's increase across it to the
                // value at `t`, as at another member's lone row after a
                // hole, or its first row. It starts at the last piece's
                // end, or at the window's start if that is later (a
                // member held past a last row before `from` clamps there).
                if last.is_some_and(|l| l.1 < t) {
                    if let (Some(l), Some((m, run))) = (last, answerer(t)) {
                        let track = tracks[m].as_ref().expect("holds");
                        let (p, raw_p, cum_p, _) = track.at(run, t);
                        let reach = cum_from(track, l, from);
                        // A lower value in another member, which does not
                        // reach the window's start itself, is a reset or a
                        // disagreement: the increase across the stretch is
                        // not known, and gives no point on its own.
                        let known = reach.is_some() || l.0 == m || raw_p >= l.2;
                        if let Some(added) =
                            bridge(from, l, (m, p, raw_p, cum_p), reach).filter(|_| known)
                        {
                            total += added;
                            interpolated = true;
                            read = true;
                        }
                    }
                }
                if read {
                    points.push(Point {
                        t: out,
                        v: total,
                        bounds: None,
                        edges: None,
                        interpolated,
                        timing: false,
                    });
                }
            }
            (labels, points)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::CounterValue;

    const S: u64 = 1_000_000_000;

    fn member(epoch: &str, interval_s: u64, rows: &[(u64, u64)]) -> MemberRows {
        MemberRows {
            epoch: Some(epoch.to_string()),
            interval_ns: interval_s * S,
            before_restart: false,
            series: vec![(
                Labels::default(),
                rows.iter()
                    .map(|&(t, v)| CounterSample {
                        ts: t * S,
                        value: CounterValue::Int(v),
                        window: None,
                    })
                    .collect(),
            )],
        }
    }

    fn at(members: Vec<MemberRows>, t: u64, range_s: u64) -> Option<f64> {
        until(members, t, range_s, t)
    }

    /// The point at `t` of a range ending at `end_s`.
    fn until(members: Vec<MemberRows>, t: u64, range_s: u64, end_s: u64) -> Option<f64> {
        let holds = holds(&members, end_s * S);
        increase(members, &[t * S], range_s * S, &holds, false)
            .first()?
            .1
            .first()
            .map(|p| p.v)
    }

    /// Two copies of a counter equal to its second, read each second to
    /// 30 s: past the last row, within the typical spacing of the range's
    /// end, the increase over `[20, 30]` is held, as a `rate` is held.
    #[test]
    fn the_last_increase_is_held_at_the_ranges_end() {
        let rows: Vec<(u64, u64)> = (0..=30).map(|t| (t, t)).collect();
        let copies = || vec![member("e", 1, &rows), member("e", 1, &rows)];
        assert_eq!(at(copies(), 30, 10), Some(10.0));
        assert_eq!(at(copies(), 31, 10), Some(10.0));
        // Not when the range ends further than the typical spacing from
        // the last row.
        assert_eq!(until(copies(), 31, 10, 32), None);
    }

    /// No point past the last row when the member that has it is followed
    /// by a later epoch of its source, or has that row only.
    #[test]
    fn the_last_increase_is_not_held_before_a_restart_or_after_one_row() {
        let rows: Vec<(u64, u64)> = (0..=30).map(|t| (t, t)).collect();
        let mut before = member("e", 1, &rows);
        before.before_restart = true;
        assert_eq!(at(vec![before, member("f", 1, &[(0, 0)])], 31, 10), None);
        let lone = member("e", 1, &[(31, 31)]);
        assert!(at(vec![member("e", 1, &rows), lone], 31, 10).is_some());
        let lone = member("e", 1, &[(31, 31)]);
        assert_eq!(at(vec![member("e", 1, &rows), lone], 32, 10), None);
    }

    /// A member with one row is not held past it, even where the range
    /// ends within the typical spacing that one row gives (1 ns): read
    /// each second to 25 s and once at 31 s, an increase at 31 s and 1 ns
    /// has no point. The member read to 25 s ends 6 s before, too far to
    /// be held itself; a held point would be the increase to 31 s.
    #[test]
    fn a_member_with_one_row_is_not_held() {
        let rows: Vec<(u64, u64)> = (0..=25).map(|t| (t, t)).collect();
        let members = || vec![member("e", 1, &rows), member("e", 1, &[(31, 31)])];
        assert_eq!(at(members(), 31, 10), Some(10.0));
        let end = 31 * S + 1;
        let held = holds(&members(), end);
        assert!(held.is_empty(), "held: {held:?}");
        let got = increase(members(), &[end], 10 * S, &held, false);
        assert!(got.iter().all(|(_, p)| p.is_empty()), "{got:?}");
    }

    /// A coarser member answering a piece after a finer one's run ends
    /// does not take the next bridge back over what the finer one counted:
    /// a counter equal to its second, read each second (with a hole from
    /// 31 s to 39 s) and every 10 s, counts 50 over `[0, 50]`, as the
    /// finer member alone does.
    #[test]
    fn a_coarser_members_piece_does_not_count_a_stretch_twice() {
        let fine: Vec<(u64, u64)> = (0..=30).chain(40..=50).map(|t| (t, t)).collect();
        let coarse = [(5, 5), (15, 15), (25, 25)];
        let both = vec![member("e", 1, &fine), member("e", 10, &coarse)];
        assert_eq!(at(both, 50, 50), Some(50.0));
        assert_eq!(at(vec![member("e", 1, &fine)], 50, 50), Some(50.0));
    }

    /// The stretch from one member's last row to another's lone row after
    /// a hole is counted: a counter equal to its second, read every 5 s to
    /// 60 s and every 5 s to 45 s and at 64 s, counts 60 over `[4, 64]`,
    /// where the first member, held past its last row, clamps there.
    #[test]
    fn a_lone_row_after_a_hole_counts_the_stretch_before_it() {
        let every5 = |to: u64| (0..=to).step_by(5).map(|t| (t, t)).collect::<Vec<_>>();
        let mut lone = every5(45);
        lone.push((64, 64));
        let both = || vec![member("e", 5, &every5(60)), member("e", 5, &lone)];
        assert_eq!(at(both(), 64, 60), Some(60.0));
        // Held past it, the point is the one at the lone row.
        assert_eq!(until(both(), 66, 60, 66), Some(60.0));
    }

    /// The stretch bridged to a lone row starts no earlier than the
    /// window: a counter equal to its second, read every 60 s to 300 s and
    /// every 5 s to 240 s and once more, counts 20 over the 20 s before
    /// that row at 330 s, 359 s and 361 s, where the first member, held
    /// past its last row, clamps to 300 s, before the window.
    #[test]
    fn a_bridge_to_a_lone_row_starts_no_earlier_than_the_window() {
        let rows = |to: u64, every: usize| (0..=to).step_by(every).map(|t| (t, t)).collect();
        for lone in [330, 359, 361] {
            let mut fine: Vec<(u64, u64)> = rows(240, 5);
            fine.push((lone, lone));
            let both = || vec![member("e", 60, &rows(300, 60)), member("e", 5, &fine)];
            assert_eq!(at(both(), lone, 20), Some(20.0), "at {lone} s");
            // Held past it, the point is the one at the lone row.
            assert_eq!(
                until(both(), lone + 2, 20, lone + 2),
                Some(20.0),
                "held past {lone} s"
            );
        }
    }

    /// Where the member after a stretch bridged from before the window
    /// reaches the window's start, the stretch is its own increase from
    /// there: a counter equal to its second to 329 s and rising 10 a second
    /// after, read every 60 s to 300 s and every second to 240 s, at 329 s
    /// and from 350 s, counts 200 over `[330, 350]`, where a stretch from
    /// 300 s taken as linear would count 95.6.
    #[test]
    fn a_bridge_from_before_the_window_starts_where_the_next_member_reaches_it() {
        let c = |t: u64| if t <= 329 { t } else { 329 + 10 * (t - 329) };
        let coarse: Vec<(u64, u64)> = (0..=300).step_by(60).map(|t| (t, c(t))).collect();
        let fine: Vec<(u64, u64)> = (0..=240)
            .chain([329])
            .chain(350..=360)
            .map(|t| (t, c(t)))
            .collect();
        let both = vec![member("e", 60, &coarse), member("e", 1, &fine)];
        assert_eq!(at(both, 350, 20), Some(200.0));
    }

    /// A lone row after a reset, in a member whose rows do not reach the
    /// window's start, gives no point from the stretch before it, whose
    /// increase is not known: a counter at 1000 plus its second, read every
    /// 60 s to 300 s, and every 16 s to 240 s and after a reset at 330 s
    /// (30) at an interval of 1 s, has no increase over `[310, 330]`, where
    /// the lower value would give 0.
    #[test]
    fn a_lower_lone_row_that_does_not_reach_the_window_gives_no_point() {
        let coarse: Vec<(u64, u64)> = (0..=300).step_by(60).map(|t| (t, 1000 + t)).collect();
        let mut sparse: Vec<(u64, u64)> = (0..=240).step_by(16).map(|t| (t, 1000 + t)).collect();
        sparse.push((330, 30));
        let both = vec![member("e", 60, &coarse), member("e", 1, &sparse)];
        assert_eq!(at(both, 330, 20), None);
    }

    /// A reset that falls between two members' rows is not counted: 100 to
    /// 110 over the first member's rows, 5 to 15 over the second's, gives
    /// the 20 the two read, where one member's rows would give 25 (the reset
    /// adding the 5 after it).
    #[test]
    fn a_reset_between_two_members_is_not_counted() {
        let first: Vec<(u64, u64)> = (0..=10).map(|t| (t, 100 + t)).collect();
        let second: Vec<(u64, u64)> = (20..=30).map(|t| (t, t - 15)).collect();
        let both = vec![member("e", 1, &first), member("e", 1, &second)];
        assert_eq!(at(both, 30, 30), Some(20.0));
    }
}
