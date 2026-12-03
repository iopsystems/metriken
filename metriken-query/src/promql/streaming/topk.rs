//! `topk(k, ..)` and `bottomk(k, ..)` with `by | without (..)`.
//!
//! These are not reducing aggregations: the output is a subset of the input
//! series, each keeping its labels (and its `__name__`, which the dispatcher
//! carries beside the label set). They are evaluated at each timestamp
//! separately. At timestamp `t` the input series are grouped by the reduced
//! label set, and in each group the `k` series with the largest (`topk`) or
//! smallest (`bottomk`) value at `t` are selected. A series emits its point
//! at `t` only when it was selected at `t`, so over a range a series is
//! present at the steps where it was among the `k` and absent at the others,
//! and more than `k` series can appear across the whole range. A chart of a
//! range query draws each series as a line with gaps at the steps where it
//! was not selected, and can show more than `k` lines in total.
//!
//! NaN sorts after every number for both operators, so it is selected only
//! when a group has fewer than `k` numbers at `t`. Equal values are ordered
//! by label set (the `BTreeMap` order of the series' labels), smaller first,
//! so the selection is deterministic. A selected point travels unchanged,
//! its band, edges and interpolated flag included.
//!
//! All the input series advance together through time ([`Select`]), as
//! aggregation's groups do. State is one peeked point per input series plus
//! the selected points that have been computed and not yet read. A consumer
//! that reads one output series to its end before the next buffers every
//! other live series' selected points meanwhile: at most `k` points per
//! group per timestamp, so `O(k × groups × steps)` points, whatever the
//! number of input series.
//!
//! Under [`Join::Latest`] (raw mode, where series are read at their own
//! sample times) the candidates at `t` are the series holding a value at `t`
//! ([`Held`]); a selected series emits a point at `t` only when it has a
//! sample at `t`, so the output is a subset of the input points. A timing
//! point is passed on unchanged.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;

use crate::labels::Labels;

use super::aggregate::{derive_group_labels, GroupBy};
use super::{Held, Join, LabeledSeries, Point, SeriesSet};

/// Which end of each group's values to keep.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum Pick {
    /// `topk`: the largest.
    Top,
    /// `bottomk`: the smallest.
    Bottom,
}

/// The `k` series per group with the largest or smallest value, chosen at
/// each timestamp; see the module documentation. `k = 0` gives no series.
pub(crate) fn select_k<'a>(
    input: SeriesSet<'a>,
    k: usize,
    pick: Pick,
    group_by: GroupBy<'_>,
    join: Join,
) -> SeriesSet<'a> {
    if k == 0 || input.is_empty() {
        return Vec::new();
    }
    let mut group_ids: HashMap<Labels, usize> = HashMap::new();
    let mut group_of = Vec::with_capacity(input.len());
    let mut labels = Vec::with_capacity(input.len());
    let mut children = Vec::with_capacity(input.len());
    for ls in input {
        let key = derive_group_labels(&ls.labels, group_by);
        let next = group_ids.len();
        group_of.push(*group_ids.entry(key).or_insert(next));
        children.push(match join {
            Join::Exact => Child::Exact(ls.iter.peekable()),
            Join::Latest(hold) => Child::Latest(Held::new(ls.iter, hold)),
        });
        labels.push(ls.labels);
    }
    // Each series' position in label order, the tie-break.
    let mut order: Vec<usize> = (0..labels.len()).collect();
    order.sort_by(|&a, &b| labels[a].inner.cmp(&labels[b].inner));
    let mut rank = vec![0; labels.len()];
    for (r, &i) in order.iter().enumerate() {
        rank[i] = r;
    }
    let n = children.len();
    let shared = Rc::new(RefCell::new(Select {
        children,
        group_of,
        rank,
        k,
        pick,
        buffers: vec![VecDeque::new(); n],
        live: vec![true; n],
        candidates: Vec::new(),
    }));
    labels
        .into_iter()
        .enumerate()
        .map(|(index, labels)| {
            LabeledSeries::new(
                labels,
                Selected {
                    shared: Rc::clone(&shared),
                    index,
                },
            )
        })
        .collect()
}

enum Child<'a> {
    Exact(std::iter::Peekable<Box<dyn Iterator<Item = Point> + 'a>>),
    Latest(Held<'a>),
}

impl Child<'_> {
    fn peek_t(&mut self) -> Option<u64> {
        match self {
            Child::Exact(c) => c.peek().map(|p| p.t),
            Child::Latest(c) => c.peek_t(),
        }
    }
}

/// Every input series of a `topk`/`bottomk`, advanced together.
struct Select<'a> {
    children: Vec<Child<'a>>,
    /// Each series' group.
    group_of: Vec<usize>,
    /// Each series' position in label order.
    rank: Vec<usize>,
    k: usize,
    pick: Pick,
    /// Selected points computed and not yet read, by series.
    buffers: Vec<VecDeque<Point>>,
    /// Whether the series' reader still exists.
    live: Vec<bool>,
    /// Scratch for one timestamp's candidates: `(series, point)`.
    candidates: Vec<(usize, Point)>,
}

impl Select<'_> {
    /// The next selected point of series `index`.
    fn next(&mut self, index: usize) -> Option<Point> {
        loop {
            if let Some(p) = self.buffers[index].pop_front() {
                return Some(p);
            }
            // With no point left to read, the series cannot be selected again.
            if self.children[index].peek_t().is_none() || !self.step() {
                return None;
            }
        }
    }

    /// Select at the smallest timestamp any series has next. `false` when
    /// every series is exhausted.
    fn step(&mut self) -> bool {
        let Some(t) = self.children.iter_mut().filter_map(Child::peek_t).min() else {
            return false;
        };
        self.candidates.clear();
        for (i, child) in self.children.iter_mut().enumerate() {
            match child {
                Child::Exact(c) => {
                    let Some(p) = c.next_if(|p| p.t == t) else {
                        continue;
                    };
                    if p.timing {
                        if self.live[i] {
                            self.buffers[i].push_back(p);
                        }
                    } else {
                        self.candidates.push((i, p));
                    }
                }
                Child::Latest(c) => {
                    c.advance_to(t);
                    if c.timing_at(t) && self.live[i] {
                        self.buffers[i].push_back(Point::timing_at(t));
                    }
                    if let Some(p) = c.at(t) {
                        self.candidates.push((i, p));
                    }
                }
            }
        }
        let (group_of, rank, pick) = (&self.group_of, &self.rank, self.pick);
        self.candidates.sort_by(|(a, pa), (b, pb)| {
            group_of[*a]
                .cmp(&group_of[*b])
                .then_with(|| by_value(pa.v, pb.v, pick))
                .then_with(|| rank[*a].cmp(&rank[*b]))
        });
        let mut taken = 0;
        let mut group = usize::MAX;
        for &(i, p) in &self.candidates {
            if self.group_of[i] != group {
                group = self.group_of[i];
                taken = 0;
            }
            if taken == self.k {
                continue;
            }
            taken += 1;
            // Under `Join::Latest` a held value competes, but only the
            // series' own sample at `t` is emitted.
            if self.live[i] && p.t == t {
                self.buffers[i].push_back(p);
            }
        }
        true
    }
}

/// The order in which `pick` selects values: NaN after every number,
/// whichever end is picked.
fn by_value(a: f64, b: f64, pick: Pick) -> Ordering {
    match (a.is_nan(), b.is_nan()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => {
            let o = a.partial_cmp(&b).expect("neither is NaN");
            match pick {
                Pick::Top => o.reverse(),
                Pick::Bottom => o,
            }
        }
    }
}

/// One output series of a [`Select`].
struct Selected<'a> {
    shared: Rc<RefCell<Select<'a>>>,
    index: usize,
}

impl Iterator for Selected<'_> {
    type Item = Point;

    fn next(&mut self) -> Option<Point> {
        self.shared.borrow_mut().next(self.index)
    }
}

impl Drop for Selected<'_> {
    fn drop(&mut self) {
        let Ok(mut shared) = self.shared.try_borrow_mut() else {
            return;
        };
        // The series still competes for the others' selection; only its
        // selected points are no longer kept.
        shared.live[self.index] = false;
        shared.buffers[self.index] = VecDeque::new();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn series<'a>(pairs: &[(&str, &str)], points: Vec<(u64, f64)>) -> LabeledSeries<'a> {
        LabeledSeries::new(
            Labels {
                inner: pairs
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            },
            points.into_iter().map(|(t, v)| Point::at(t, v)),
        )
    }

    /// Drain `out` into `(labels, points)` sorted by labels, empty series
    /// left out.
    fn drain(out: SeriesSet<'_>) -> Vec<(Labels, Vec<(u64, f64)>)> {
        let mut v: Vec<_> = out
            .into_iter()
            .map(|ls| {
                let pts: Vec<(u64, f64)> = ls.iter.map(|p| (p.t, p.v)).collect();
                (ls.labels, pts)
            })
            .filter(|(_, p)| !p.is_empty())
            .collect();
        v.sort_by(|a, b| a.0.inner.cmp(&b.0.inner));
        v
    }

    fn ids(out: &[(Labels, Vec<(u64, f64)>)]) -> Vec<String> {
        out.iter().map(|(l, _)| l.inner["id"].clone()).collect()
    }

    /// NaN is never selected ahead of a number, by `topk` or by `bottomk`.
    #[test]
    fn nan_is_selected_last_by_both() {
        for pick in [Pick::Top, Pick::Bottom] {
            let input = vec![
                series(&[("id", "a")], vec![(1, f64::NAN)]),
                series(&[("id", "b")], vec![(1, 5.0)]),
            ];
            let out = drain(select_k(input, 1, pick, GroupBy::Include(&[]), Join::Exact));
            assert_eq!(ids(&out), ["b"], "{pick:?}");
            // With room for both, the NaN is selected too.
            let input = vec![
                series(&[("id", "a")], vec![(1, f64::NAN)]),
                series(&[("id", "b")], vec![(1, 5.0)]),
            ];
            let out = drain(select_k(input, 2, pick, GroupBy::Include(&[]), Join::Exact));
            assert_eq!(ids(&out), ["a", "b"], "{pick:?}");
        }
    }

    /// Equal values are ordered by label set, the smaller first, whichever
    /// order the input series arrive in.
    #[test]
    fn a_tie_is_broken_by_label_set() {
        for pick in [Pick::Top, Pick::Bottom] {
            for reversed in [false, true] {
                let mut input = vec![
                    series(&[("id", "a")], vec![(1, 3.0)]),
                    series(&[("id", "b")], vec![(1, 3.0)]),
                    series(&[("id", "c")], vec![(1, 3.0)]),
                ];
                if reversed {
                    input.reverse();
                }
                let out = drain(select_k(input, 2, pick, GroupBy::Include(&[]), Join::Exact));
                assert_eq!(ids(&out), ["a", "b"], "{pick:?} reversed={reversed}");
            }
        }
    }

    /// A selected point keeps its band, edges and interpolated flag.
    #[test]
    fn a_selected_point_travels_unchanged() {
        let p = Point {
            t: 1,
            v: 2.0,
            bounds: Some((1.0, 3.0)),
            edges: None,
            interpolated: true,
            timing: false,
        };
        let input = vec![LabeledSeries::new(
            Labels::from([("id", "a")]),
            std::iter::once(p),
        )];
        let mut out = select_k(input, 1, Pick::Top, GroupBy::Include(&[]), Join::Exact);
        assert_eq!(out.remove(0).iter.collect::<Vec<_>>(), vec![p]);
    }

    /// Reading one output series to its end, then another, gives each its
    /// own selected points.
    #[test]
    fn series_read_one_after_another() {
        let input = vec![
            series(&[("id", "a")], vec![(1, 1.0), (2, 9.0), (3, 1.0)]),
            series(&[("id", "b")], vec![(1, 9.0), (2, 1.0), (3, 9.0)]),
        ];
        let mut out = select_k(input, 1, Pick::Top, GroupBy::Include(&[]), Join::Exact);
        let b = out.pop().unwrap().iter.collect::<Vec<_>>();
        let a = out.pop().unwrap().iter.collect::<Vec<_>>();
        assert_eq!(a.iter().map(|p| p.t).collect::<Vec<_>>(), [2]);
        assert_eq!(b.iter().map(|p| p.t).collect::<Vec<_>>(), [1, 3]);
    }

    /// A dropped output series still competes: the others' selection is
    /// unchanged.
    #[test]
    fn a_dropped_series_still_competes() {
        let input = vec![
            series(&[("id", "a")], vec![(1, 9.0), (2, 9.0)]),
            series(&[("id", "b")], vec![(1, 1.0), (2, 1.0)]),
        ];
        let mut out = select_k(input, 1, Pick::Top, GroupBy::Include(&[]), Join::Exact);
        let b = out.pop().unwrap();
        drop(out);
        assert_eq!(b.iter.count(), 0);
    }

    /// Under `Join::Latest` a held value competes, and a selected series
    /// emits only at its own samples.
    #[test]
    fn raw_join_emits_only_own_samples() {
        let input = vec![
            series(&[("id", "a")], vec![(10, 5.0), (20, 5.0)]),
            series(&[("id", "b")], vec![(15, 1.0), (25, 9.0)]),
        ];
        let out = drain(select_k(
            input,
            1,
            Pick::Top,
            GroupBy::Include(&[]),
            Join::Latest(100),
        ));
        // At 15 `a` (held 5) beats `b` (1): `a` has no sample at 15, so
        // nothing is emitted there. At 25 `b` (9) beats `a` (held 5).
        assert_eq!(out[0].1, vec![(10, 5.0), (20, 5.0)]);
        assert_eq!(out[1].1, vec![(25, 9.0)]);
    }
}
