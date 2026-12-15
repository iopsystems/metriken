//! Streaming binary operators (`+`, `-`, `*`, `/`, and the comparisons
//! `==`, `!=`, `>`, `<`, `>=`, `<=`).
//!
//! Three shapes are wired up:
//!
//! * **Matrix × Scalar / Scalar × Matrix** — [`ScalarBroadcast`]
//!   wraps an upstream point iterator and applies the binop with a
//!   constant on the other side. Pure pass-through state.
//! * **Matrix × Matrix** — [`ZipMergeBinary`] pairs one left-side
//!   iterator with one right-side iterator and emits the binop at
//!   timestamps where both have a sample.
//! * **Series-set joining** — [`matrix_matrix_op`] groups the right
//!   side by label-match key (per [`MatchSpec`]) and pairs each
//!   left-side series with its matching right-side series. Series
//!   that don't find a match are dropped. Two right series with points
//!   that share a match key are an error, and so are two left series with
//!   points that match one right series (one-to-one matching).
//!
//! Under default matching, an unmatched left series is paired with the
//! one unmatched right series of its recording, when there is exactly
//! one ([`RightLookupBinary`] or [`Replay`]).
//!
//! * **Grouped joining** — [`matrix_grouped_op`] (`group_left`,
//!   `group_right`) reads each series of the one side into memory once and
//!   replays it against every series of the many side matching it.
//!
//! A comparison without `bool` keeps the vector operand's point (the left
//! one between two vectors) where the comparison of the nominal values
//! holds, with its value, band and edges, and drops it elsewhere. With
//! `bool` it gives 1 or 0 at every point; the result has a band when an
//! operand has one: `[1, 1]` or `[0, 0]` when the comparison holds for
//! every value within the operands' bands or for none, and `[0, 1]` when
//! the bands leave it undecided.
//!
//! The set operators `and`, `or` and `unless` are many-to-many and work
//! point by point: see [`matrix_set_op`].

use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;

use promql_parser::parser::token::TokenType;

use crate::labels::{is_matched_label, Labels};
use crate::promql::QueryError;

use super::{Band, Held, Join, LabeledSeries, Point, RateEdges, SeriesSet};

/// Timestamp → `(value, optional band)` lookup for the right singleton in a
/// single-right broadcast. Aliased to keep the `Rc<HashMap<…>>` readable
/// (clears clippy's `type_complexity`).
/// Materialised right-hand series for the single-right broadcast: value,
/// band, and the acquisition edges the band came from. The edges are carried
/// for the same reason the zip path carries them — without them this path
/// could not tell a same-read combination from a cross-table one.
type RightLookup = HashMap<u64, (f64, Option<Band>, Option<RateEdges>, bool)>;

/// A series' points, not yet pulled.
type PointIter<'a> = Box<dyn Iterator<Item = Point> + 'a>;

/// Subset of PromQL binary operators the streaming pipeline
/// recognises. `from_token` returns `None` for any token outside this
/// set, which the dispatcher reports as unsupported.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    /// `^`: `l` to the power `r` (`powf`, as Go's `math.Pow`).
    Pow,
    /// `%`: the remainder, with the sign of the dividend (Go's `math.Mod`).
    Mod,
    /// `atan2`: the angle of the point `(r, l)`.
    Atan2,
    /// A comparison; `bool` when it has the `bool` modifier.
    Cmp {
        cmp: Cmp,
        bool: bool,
    },
}

/// A set operator.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SetOp {
    And,
    Or,
    Unless,
}

impl SetOp {
    /// The set operator of token `t`, if it is one.
    pub fn from_token(t: &TokenType) -> Option<Self> {
        match t.to_string().as_str() {
            "and" => Some(Self::And),
            "or" => Some(Self::Or),
            "unless" => Some(Self::Unless),
            _ => None,
        }
    }
}

/// A comparison operator.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Cmp {
    Eq,
    Ne,
    Gt,
    Lt,
    Ge,
    Le,
}

impl Cmp {
    /// Whether `l cmp r` holds.
    pub fn holds(self, l: f64, r: f64) -> bool {
        match self {
            Self::Eq => l == r,
            Self::Ne => l != r,
            Self::Gt => l > r,
            Self::Lt => l < r,
            Self::Ge => l >= r,
            Self::Le => l <= r,
        }
    }

    /// Whether `l cmp r` holds for every pair of values within the bands
    /// `l` and `r` (`Some(true)`), for none (`Some(false)`), or for some and
    /// not others (`None`).
    pub fn over(self, l: Band, r: Band) -> Option<bool> {
        let ((a, b), (c, d)) = (l, r);
        let all_eq = a == b && c == d && a == c;
        let none_eq = b < c || d < a;
        match self {
            Self::Gt if a > d => Some(true),
            Self::Gt if b <= c => Some(false),
            Self::Ge if a >= d => Some(true),
            Self::Ge if b < c => Some(false),
            Self::Lt if b < c => Some(true),
            Self::Lt if a >= d => Some(false),
            Self::Le if b <= c => Some(true),
            Self::Le if a > d => Some(false),
            Self::Eq if all_eq => Some(true),
            Self::Eq if none_eq => Some(false),
            Self::Ne if none_eq => Some(true),
            Self::Ne if all_eq => Some(false),
            _ => None,
        }
    }
}

impl BinOp {
    /// The operator of token `t`; `bool` is the binary expression's `bool`
    /// modifier, which only a comparison takes.
    pub fn from_token(t: &TokenType, bool: bool) -> Option<Self> {
        let cmp = |cmp| Some(Self::Cmp { cmp, bool });
        match t.to_string().as_str() {
            "+" => Some(Self::Add),
            "-" => Some(Self::Sub),
            "*" => Some(Self::Mul),
            "/" => Some(Self::Div),
            "^" => Some(Self::Pow),
            "%" => Some(Self::Mod),
            "atan2" => Some(Self::Atan2),
            "==" => cmp(Cmp::Eq),
            "!=" => cmp(Cmp::Ne),
            ">" => cmp(Cmp::Gt),
            "<" => cmp(Cmp::Lt),
            ">=" => cmp(Cmp::Ge),
            "<=" => cmp(Cmp::Le),
            _ => None,
        }
    }

    /// Whether this is a comparison without `bool`, which keeps or drops
    /// the vector operand's point rather than computing a value.
    pub fn is_filter(self) -> bool {
        matches!(self, Self::Cmp { bool: false, .. })
    }

    /// Apply the binop. Returns `None` for a division by zero so
    /// the caller can drop the point — matching the eager engine,
    /// which uses `continue` in the same case — and for a comparison
    /// without `bool` that does not hold; one that holds gives `lhs`.
    pub fn apply(self, lhs: f64, rhs: f64) -> Option<f64> {
        match self {
            Self::Add => Some(lhs + rhs),
            Self::Sub => Some(lhs - rhs),
            Self::Mul => Some(lhs * rhs),
            Self::Div => {
                if rhs != 0.0 {
                    Some(lhs / rhs)
                } else {
                    None
                }
            }
            Self::Pow => Some(lhs.powf(rhs)),
            Self::Mod => Some(lhs % rhs),
            Self::Atan2 => Some(lhs.atan2(rhs)),
            Self::Cmp { cmp, bool: true } => Some(f64::from(u8::from(cmp.holds(lhs, rhs)))),
            Self::Cmp { cmp, bool: false } => cmp.holds(lhs, rhs).then_some(lhs),
        }
    }
}

/// The point of a vector operand `p` against `scalar` for a comparison:
/// `p` where a filter holds, a 1 or 0 point for `bool` (see the module
/// docs for its band), `None` where a filter does not hold.
fn compare_scalar(
    p: Point,
    cmp: Cmp,
    bool: bool,
    scalar: f64,
    scalar_first: bool,
) -> Option<Point> {
    let (l, r) = if scalar_first {
        (scalar, p.v)
    } else {
        (p.v, scalar)
    };
    let holds = cmp.holds(l, r);
    if !bool {
        return holds.then_some(p);
    }
    let bounds = p.bounds.map(|b| {
        let s = (scalar, scalar);
        let (lb, rb) = if scalar_first { (s, b) } else { (b, s) };
        compare_band(cmp, lb, rb, holds)
    });
    Some(Point {
        t: p.t,
        v: f64::from(u8::from(holds)),
        bounds: if p.interpolated { None } else { bounds },
        edges: None,
        interpolated: p.interpolated,
        timing: false,
    })
}

/// A `bool` comparison's band over operand bands `l` and `r`, whose
/// nominal values compare as `holds`.
pub(crate) fn compare_band(cmp: Cmp, l: Band, r: Band, holds: bool) -> Band {
    match cmp.over(l, r) {
        Some(_) => {
            let v = f64::from(u8::from(holds));
            (v, v)
        }
        None => (0.0, 1.0),
    }
}

/// Interval arithmetic for a binary op over two uncertainty bands. The four
/// corner combinations cover every sign case for `*` (and add/sub/div, which are
/// monotone in each operand, land on corners too); `/` returns `None` when the
/// denominator band spans zero (the quotient is unbounded). The nominal
/// `op(v_l, v_r)` always lies inside the returned band, since each operand's
/// value lies inside its own band.
pub(crate) fn interval_binop(op: BinOp, l: (f64, f64), r: (f64, f64)) -> Option<(f64, f64)> {
    let (a, b) = l;
    let (c, d) = r;
    let corners = match op {
        BinOp::Add => [a + c, a + d, b + c, b + d],
        BinOp::Sub => [a - c, a - d, b - c, b - d],
        BinOp::Mul => [a * c, a * d, b * c, b * d],
        BinOp::Div => {
            if c <= 0.0 && d >= 0.0 {
                return None; // denominator band contains 0 → unbounded
            }
            [a / c, a / d, b / c, b / d]
        }
        // None of these is monotone in both operands over every sign, so
        // their results carry no band.
        BinOp::Pow | BinOp::Mod | BinOp::Atan2 => return None,
        // A comparison's band is not interval arithmetic (`compare_band`).
        BinOp::Cmp { .. } => return None,
    };
    if corners.iter().any(|x| !x.is_finite()) {
        return None;
    }
    let lo = corners.iter().copied().fold(f64::INFINITY, f64::min);
    let hi = corners.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    Some((lo, hi))
}

/// Widen a band to the one it would have had over a LONGER admissible span.
///
/// A rate band is `increase / elapsed`, where the elapsed span runs between the
/// interpolated window edges of the range's endpoints — widest edges give the
/// slowest rate, narrowest the fastest. So stretching the edges scales the band
/// by a pure ratio, and that is what is applied here rather than recomputing
/// from a stored numerator.
///
/// Scaling rather than recomputing is what makes this composable. By the time a
/// band reaches a binary op it may have been through `sum` over 32 series, an
/// `avg`, or a scalar multiply; it is no longer any single `increase/elapsed`.
/// But every one of those operations is linear in the increase and shares one
/// elapsed span (they preserve edges only when every contributor came from the
/// same read), so the SAME ratio still applies exactly.
///
/// Never narrows: each endpoint keeps whichever of the two is more
/// conservative, so a degenerate or inverted span can only leave the band
/// alone.
fn widen_band(band: Band, own: &RateEdges, union: &RateEdges, nominal: f64) -> Band {
    let own_max = own.right.1 - own.left.0;
    let own_min = own.right.0 - own.left.1;
    let union_max = union.right.1 - union.left.0;
    let union_min = union.right.0 - union.left.1;
    if own_max <= 0.0 || own_min <= 0.0 || union_max <= 0.0 || union_min <= 0.0 {
        return band;
    }
    // lo = increase/elapsed_max, so a longer max span moves it toward zero;
    // hi = increase/elapsed_min, and a shorter min span moves it away. Which
    // ratio widens an end depends on its sign (a negated rate's band is
    // negative), so each end takes whichever of the two widens it.
    let (shrink, grow) = (own_max / union_max, own_min / union_min);
    let lo = (band.0 * shrink).min(band.0 * grow);
    let hi = (band.1 * shrink).max(band.1 * grow);
    (band.0.min(lo).min(nominal), band.1.max(hi).max(nominal))
}

/// Whether two rate points' reads are too far apart to bound their
/// combination: the union of their edges leaves no time that both spans
/// cover (the later left edge ends after the earlier right edge begins), as
/// for a rate held from a slow series' last read combined with a current
/// one at a range's end.
fn spans_apart(l: &RateEdges, r: &RateEdges) -> bool {
    let left_end = l.left.1.max(r.left.1);
    let right_begin = l.right.0.min(r.right.0);
    right_begin - left_end <= 0.0
}

/// Combine two operands' optional bands for `op`.
///
/// If either side carries a real band, propagate (the bandless side is exact,
/// `[v, v]`); if neither does, the result has no band.
///
/// **Cross-table operands are widened first.** Two points whose acquisition
/// edges differ were read at different instants, and combining them as if
/// simultaneous is an approximation their own bands do not account for. Each
/// side's band is therefore re-derived over the UNION of both sides' edges —
/// the span within which either observation could have happened — before the
/// two are combined. Identical edges mean the same read (an acquisition group
/// is one read with one window), so nothing is widened, which is the common
/// case and stays exactly as tight as before.
fn combine_bounds(
    op: BinOp,
    lv: f64,
    lb: Option<(f64, f64)>,
    le: Option<RateEdges>,
    rv: f64,
    rb: Option<(f64, f64)>,
    re: Option<RateEdges>,
) -> Option<(f64, f64)> {
    if lb.is_none() && rb.is_none() {
        return None;
    }
    let (lb, rb) = widened(lv, lb, le, rv, rb, re);
    interval_binop(op, lb.unwrap_or((lv, lv)), rb.unwrap_or((rv, rv)))
}

/// Two operands' bands, each re-derived over the union of both operands'
/// edges when the edges differ (see [`combine_bounds`]).
fn widened(
    lv: f64,
    lb: Option<Band>,
    le: Option<RateEdges>,
    rv: f64,
    rb: Option<Band>,
    re: Option<RateEdges>,
) -> (Option<Band>, Option<Band>) {
    match (le, re) {
        (Some(l), Some(r)) if l != r => {
            let union = RateEdges {
                left: (l.left.0.min(r.left.0), l.left.1.max(r.left.1)),
                right: (l.right.0.min(r.right.0), l.right.1.max(r.right.1)),
            };
            (
                lb.map(|b| widen_band(b, &l, &union, lv)),
                rb.map(|b| widen_band(b, &r, &union, rv)),
            )
        }
        _ => (lb, rb),
    }
}

/// Wrap an upstream `(t, v)` iterator, applying `op` against a
/// constant scalar on every emitted point.  `scalar_first = true`
/// for `scalar OP matrix`, `false` for `matrix OP scalar` — the
/// distinction matters for non-commutative ops (`-`, `/`).
pub struct ScalarBroadcast<I> {
    upstream: I,
    op: BinOp,
    scalar: f64,
    scalar_first: bool,
    /// Pass a timing point on where the op drops one (raw mode, whose joins
    /// hold a point until the next one, timing or not), rather than
    /// nothing.
    timing_on_drop: bool,
}

impl<I: Iterator<Item = Point>> Iterator for ScalarBroadcast<I> {
    type Item = Point;

    fn next(&mut self) -> Option<Point> {
        let (op, scalar, scalar_first) = (self.op, self.scalar, self.scalar_first);
        let apply = |x: f64| -> Option<f64> {
            if scalar_first {
                op.apply(scalar, x)
            } else {
                op.apply(x, scalar)
            }
        };
        for p in self.upstream.by_ref() {
            if p.timing {
                return Some(p);
            }
            let t = p.t;
            if let BinOp::Cmp { cmp, bool } = op {
                match compare_scalar(p, cmp, bool, scalar, scalar_first) {
                    Some(p) => return Some(p),
                    None if self.timing_on_drop => return Some(Point::timing_at(t)),
                    None => continue,
                }
            }
            if let Some(r) = apply(p.v) {
                // Propagate the uncertainty band through the scalar op via the
                // same interval arithmetic as series-op-series: treat the scalar
                // as an exact band `[scalar, scalar]`. This handles the tricky
                // `scalar / value` case where the value's band spans zero — the
                // reciprocal is non-monotonic and unbounded, so `interval_binop`
                // returns None rather than a bogus narrow interval that would
                // exclude the nominal. `rate(x[1m]) * 8` still carries a scaled
                // band. (Naively mapping the band endpoints was wrong here.)
                let sb = (self.scalar, self.scalar);
                let bounds = p.bounds.and_then(|b| {
                    if scalar_first {
                        interval_binop(op, sb, b)
                    } else {
                        interval_binop(op, b, sb)
                    }
                });
                return Some(Point {
                    t: p.t,
                    v: r,
                    bounds,
                    // Scaling by a constant does not move the observation: the
                    // point still belongs to the read it came from, so a later
                    // cross-table combination can still detect that.
                    edges: p.edges,
                    interpolated: p.interpolated,
                    timing: false,
                });
            }
            // Division by zero drops the point; in raw mode a timing point
            // stands in for it.
            if self.timing_on_drop {
                return Some(Point::timing_at(t));
            }
        }
        None
    }
}

/// One point through `op` against `scalar`, as [`matrix_scalar_op`] applies
/// it; `None` where the op drops the point.
pub(crate) fn scalar_point(p: Point, op: BinOp, scalar: f64, scalar_first: bool) -> Option<Point> {
    ScalarBroadcast {
        upstream: std::iter::once(p),
        op,
        scalar,
        scalar_first,
        timing_on_drop: false,
    }
    .next()
}

/// `series OP scalar` (or `scalar OP series` if `scalar_first`)
/// applied across every input series; `raw` for raw mode, where a point the
/// op drops leaves a timing point.
pub fn matrix_scalar_op<'a>(
    series: SeriesSet<'a>,
    op: BinOp,
    scalar: f64,
    scalar_first: bool,
    raw: bool,
) -> SeriesSet<'a> {
    series
        .into_iter()
        .map(|ls| {
            let iter = ScalarBroadcast {
                upstream: ls.iter,
                op,
                scalar,
                scalar_first,
                timing_on_drop: raw,
            };
            LabeledSeries::new(ls.labels, iter)
        })
        .collect()
}

/// How to derive the label-match key for two-sided binary ops.
///
/// Mirrors the eager `match_key()`, plus PromQL's default rule that
/// the synthetic `__name__` label never participates in matching.
#[derive(Copy, Clone, Debug)]
pub enum MatchSpec<'a> {
    /// No `on()`/`ignoring()` modifier: match on the full label set
    /// minus `__name__`.
    Default,
    /// `on(labels)`: match only on the listed labels.
    Include(&'a [String]),
    /// `ignoring(labels)`: match on every label except the listed
    /// ones (and `__name__`).
    Exclude(&'a [String]),
}

fn match_key(labels: &Labels, spec: MatchSpec<'_>) -> BTreeMap<String, String> {
    let mut k = BTreeMap::new();
    match spec {
        MatchSpec::Default => {
            // Default matching is on the visible label set: internal labels
            // (`__name__`, `__run__`, a reader's `__incarnation__`) are
            // identity within one side, not a key to join the two sides on.
            // `__recording__` is the exception: it is what tells apart two
            // recordings with identical labels (`is_matched_label`).
            for (key, val) in &labels.inner {
                if is_matched_label(key) {
                    k.insert(key.clone(), val.clone());
                }
            }
        }
        MatchSpec::Include(list) => {
            for label_name in list {
                if let Some(v) = labels.inner.get(label_name) {
                    k.insert(label_name.clone(), v.clone());
                }
            }
        }
        MatchSpec::Exclude(list) => {
            for (key, val) in &labels.inner {
                if !is_matched_label(key) || list.iter().any(|x| x == key) {
                    continue;
                }
                k.insert(key.clone(), val.clone());
            }
        }
    }
    k
}

/// `op` over one left and one right point at the left's time; `None` where
/// the op drops the point (a comparison that does not hold, a division by zero).
fn combine_points(op: BinOp, left: Point, right: Point) -> Option<Point> {
    if let BinOp::Cmp { cmp, bool } = op {
        let holds = cmp.holds(left.v, right.v);
        if !bool {
            return holds.then_some(left);
        }
        // As for arithmetic: bands of two reads are widened over the union of
        // their edges, and two reads too far apart give no band.
        let apart = matches!(
            (&left.edges, &right.edges),
            (Some(l), Some(r)) if l != r && spans_apart(l, r)
        );
        let interpolated = left.interpolated || right.interpolated || apart;
        let (lb, rb) = widened(
            left.v,
            left.bounds,
            left.edges,
            right.v,
            right.bounds,
            right.edges,
        );
        let bounds = match (lb, rb) {
            (None, None) => None,
            (lb, rb) => Some(compare_band(
                cmp,
                lb.unwrap_or((left.v, left.v)),
                rb.unwrap_or((right.v, right.v)),
                holds,
            )),
        };
        return Some(Point {
            t: left.t,
            v: f64::from(u8::from(holds)),
            bounds: if interpolated { None } else { bounds },
            edges: None,
            interpolated,
            timing: false,
        });
    }
    let v = op.apply(left.v, right.v)?;
    let bounds = combine_bounds(
        op,
        left.v,
        left.bounds,
        left.edges,
        right.v,
        right.bounds,
        right.edges,
    );
    // The result is a single read only when both operands were: otherwise it
    // belongs to no one window and must not claim one downstream.
    let edges = if left.edges == right.edges {
        left.edges
    } else {
        None
    };
    // Either side spanning an unobserved stretch makes the combination
    // interpolated, with no band. So do two reads too far apart to bound
    // together (`spans_apart`): widened over their union, the band would
    // have no shortest span. `combine_bounds` derives a band from the
    // operand that has one, treating the other as exact, which for an
    // operand that was not observed is a band no read supports. An
    // interpolated point carries no band, through every operator.
    let apart = matches!(
        (&left.edges, &right.edges),
        (Some(l), Some(r)) if l != r && spans_apart(l, r)
    );
    let interpolated = left.interpolated || right.interpolated || apart;
    Some(Point {
        t: left.t,
        v,
        bounds: if interpolated { None } else { bounds },
        edges,
        interpolated,
        timing: false,
    })
}

/// Pairs two point streams that emit at the same step grid (or
/// otherwise have aligned timestamps) and applies a binop pointwise.
/// Timestamps that appear on only one side are dropped.
pub struct ZipMergeBinary<'a> {
    left: std::iter::Peekable<Box<dyn Iterator<Item = Point> + 'a>>,
    right: std::iter::Peekable<Box<dyn Iterator<Item = Point> + 'a>>,
    op: BinOp,
}

impl<'a> Iterator for ZipMergeBinary<'a> {
    type Item = Point;

    fn next(&mut self) -> Option<Point> {
        loop {
            let lt = self.left.peek().map(|p| p.t)?;
            let rt = self.right.peek().map(|p| p.t)?;
            match lt.cmp(&rt) {
                std::cmp::Ordering::Less => {
                    self.left.next();
                }
                std::cmp::Ordering::Greater => {
                    self.right.next();
                }
                std::cmp::Ordering::Equal => {
                    let left = self.left.next().expect("peek matched");
                    let right = self.right.next().expect("peek matched");
                    if let Some(p) = combine_points(self.op, left, right) {
                        return Some(p);
                    }
                }
            }
        }
    }
}

/// [`Join::Latest`]'s pairing: a point at every timestamp either side has,
/// from each side's latest point while it is held ([`Held`]).
pub struct LatestBinary<'a> {
    left: Held<'a>,
    right: Held<'a>,
    op: BinOp,
}

impl<'a> Iterator for LatestBinary<'a> {
    type Item = Point;

    fn next(&mut self) -> Option<Point> {
        loop {
            let t = match (self.left.peek_t(), self.right.peek_t()) {
                (None, None) => return None,
                (l, r) => l.into_iter().chain(r).min()?,
            };
            self.left.advance_to(t);
            self.right.advance_to(t);
            let (Some(mut left), Some(right)) = (self.left.at(t), self.right.at(t)) else {
                // Without a value, a timing point of either side at `t` is
                // passed on, for a join of this result to hold from.
                if self.left.timing_at(t) || self.right.timing_at(t) {
                    return Some(Point::timing_at(t));
                }
                continue;
            };
            left.t = t;
            // Where the op drops the point (a comparison that does not hold,
            // a division by zero), a timing point stands in for it, so a
            // join of this result does not hold the point before across it.
            return Some(combine_points(self.op, left, right).unwrap_or(Point::timing_at(t)));
        }
    }
}

/// A shared, materialised series replayed from the start.
struct Replay {
    points: Rc<[Point]>,
    next: usize,
}

impl Iterator for Replay {
    type Item = Point;

    fn next(&mut self) -> Option<Point> {
        let p = *self.points.get(self.next)?;
        self.next += 1;
        Some(p)
    }
}

/// `left OP right` for one pair, under `join`.
fn pair<'a>(
    left: Box<dyn Iterator<Item = Point> + 'a>,
    right: Box<dyn Iterator<Item = Point> + 'a>,
    op: BinOp,
    join: Join,
) -> Box<dyn Iterator<Item = Point> + 'a> {
    match join {
        Join::Exact => Box::new(ZipMergeBinary {
            left: left.peekable(),
            right: right.peekable(),
            op,
        }),
        Join::Latest(hold) => Box::new(LatestBinary {
            left: Held::new(left, hold),
            right: Held::new(right, hold),
            op,
        }),
    }
}

/// Wrap a left-side `(t, v)` iterator and apply `op` against a
/// pre-materialised right-side timestamp→value lookup.  Used by the
/// single-right broadcast fallback in [`matrix_matrix_op`] — the same
/// `Rc<HashMap<...>>` is shared across every left series, so the right
/// singleton is decoded once regardless of left fan-out.
pub struct RightLookupBinary<'a> {
    upstream: Box<dyn Iterator<Item = Point> + 'a>,
    op: BinOp,
    rhs: Rc<RightLookup>,
}

impl<'a> Iterator for RightLookupBinary<'a> {
    type Item = Point;

    fn next(&mut self) -> Option<Point> {
        for p in self.upstream.by_ref() {
            if let Some(&(rv, rb, re, r_interp)) = self.rhs.get(&p.t) {
                let right = Point {
                    t: p.t,
                    v: rv,
                    bounds: rb,
                    edges: re,
                    interpolated: r_interp,
                    timing: false,
                };
                if let Some(out) = combine_points(self.op, p, right) {
                    return Some(out);
                }
            }
        }
        None
    }
}

/// `left OP right` over two series sets, joining by `spec`-derived
/// match key. Output keeps the left series' labels.
///
/// Matching is one-to-one. Two right series with points in the range that
/// share a match key are an error, and so are two left series with points
/// that match one right series, as in PromQL. A series without points in
/// the range is left out before that check: a raw series' point before the
/// range counts when it is held to the range's start, and a timing point
/// never does. The check covers the whole range, where
/// Prometheus checks each step, so two series that share a key and have
/// points at different times in the range are refused.
///
/// When `spec` is `Default`, an unmatched left series is paired with the one
/// unmatched right series of its recording, when there is exactly one —
/// the common case is `sum(rate(x[..])) / y`, where `sum(...)` strips labels
/// and `y` carries some. Two series are of different recordings when they
/// carry one of `recording_keys` with different values
/// ([`DataSource::recording_label_keys`](crate::DataSource::recording_label_keys)).
/// With no recording keys, every series is of one recording, so a single
/// unmatched right series pairs with every unmatched left one.
pub fn matrix_matrix_op<'a>(
    left_set: SeriesSet<'a>,
    right_set: SeriesSet<'a>,
    op: BinOp,
    spec: MatchSpec<'_>,
    recording_keys: &[String],
    join: Join,
    start_ns: u64,
) -> Result<SeriesSet<'a>, QueryError> {
    // How long a raw join holds a point; a grid join holds none.
    let hold = match join {
        Join::Latest(hold) => hold,
        Join::Exact => 0,
    };
    let right = keyed(right_set, spec);
    let right = unique_by_key(right, start_ns, hold, |_| true).map_err(|(key, a, b)| {
        QueryError::EvaluationError(format!(
            "many-to-many matching not allowed: the right side holds {} and {}, which \
             share the match group {}; matching labels must be unique on one side",
            braces(&a.inner),
            braces(&b.inner),
            braces(&key)
        ))
    })?;
    let mut right_by_key: HashMap<BTreeMap<String, String>, LabeledSeries<'a>> =
        right.into_iter().collect();

    let left = keyed(left_set, spec);
    let left = unique_by_key(left, start_ns, hold, |key| right_by_key.contains_key(key)).map_err(
        |(key, a, b)| {
            QueryError::EvaluationError(format!(
                "multiple matches for labels: the left side holds {} and {}, which share the \
             match group {}; match on more labels, aggregate the left side, or use \
             group_left",
                braces(&a.inner),
                braces(&b.inner),
                braces(&key)
            ))
        },
    )?;

    let mut out: SeriesSet<'a> = Vec::new();
    let mut unmatched_left: Vec<LabeledSeries<'a>> = Vec::new();
    for (lk, left) in left {
        match right_by_key.remove(&lk) {
            Some(right) => {
                let iter = pair(left.iter, right.iter, op, join);
                out.push(LabeledSeries::new(left.labels, iter));
            }
            None => unmatched_left.push(left),
        }
    }

    if unmatched_left.is_empty() || !matches!(spec, MatchSpec::Default) || right_by_key.is_empty() {
        return Ok(out);
    }
    // Broadcast: each unmatched left series against the one unmatched right
    // series of its recording. A right series is materialised the first time
    // a left series pairs with it, and decoded once whatever the left
    // fan-out.
    let mut rights: Vec<(Labels, Option<PointIter<'a>>)> = right_by_key
        .into_values()
        .map(|ls| (ls.labels, Some(ls.iter)))
        .collect();
    let mut shared: Vec<Option<Rc<[Point]>>> = vec![None; rights.len()];
    let mut lookups: Vec<Option<Rc<RightLookup>>> = vec![None; rights.len()];
    for left in unmatched_left {
        let mut candidates = rights
            .iter()
            .enumerate()
            .filter(|(_, (labels, _))| same_recording(&left.labels, labels, recording_keys));
        let (Some((index, _)), None) = (candidates.next(), candidates.next()) else {
            continue;
        };
        let points = shared[index].get_or_insert_with(|| {
            let iter = rights[index].1.take().expect("materialised once");
            iter.collect()
        });
        let iter: Box<dyn Iterator<Item = Point> + 'a> = match join {
            // At the left's timestamps, through a timestamp lookup.
            Join::Exact => Box::new(RightLookupBinary {
                upstream: left.iter,
                op,
                rhs: Rc::clone(lookups[index].get_or_insert_with(|| {
                    Rc::new(
                        points
                            .iter()
                            .map(|p| (p.t, (p.v, p.bounds, p.edges, p.interpolated)))
                            .collect(),
                    )
                })),
            }),
            Join::Latest(_) => pair(
                left.iter,
                Box::new(Replay {
                    points: Rc::clone(points),
                    next: 0,
                }),
                op,
                join,
            ),
        };
        out.push(LabeledSeries::new(left.labels, iter));
    }
    Ok(out)
}

/// The series of one match key on one side, read into memory, for deciding
/// which points of the other side's series of that key are kept.
#[derive(Default)]
struct KeyPoints {
    /// The timestamps at which some series has a value (timing points
    /// excluded).
    times: HashSet<u64>,
    /// Each series' points, for [`Join::Latest`].
    series: Vec<Rc<Vec<Point>>>,
}

/// Whether the series of one key have a value at a timestamp: under
/// [`Join::Exact`] a point at that timestamp, under [`Join::Latest`] a point
/// held to it ([`Held`]). Timestamps are asked in increasing order.
enum Presence<'a> {
    Exact(Rc<KeyPoints>),
    Held(Vec<Held<'a>>),
}

impl<'a> Presence<'a> {
    fn new(points: Rc<KeyPoints>, join: Join) -> Self {
        match join {
            Join::Exact => Presence::Exact(points),
            Join::Latest(hold) => Presence::Held(
                points
                    .series
                    .iter()
                    .map(|s| {
                        let s = Rc::clone(s);
                        let iter: PointIter<'a> = Box::new((0..s.len()).map(move |i| s[i]));
                        Held::new(iter, hold)
                    })
                    .collect(),
            ),
        }
    }

    fn has_value_at(&mut self, t: u64) -> bool {
        match self {
            Presence::Exact(points) => points.times.contains(&t),
            Presence::Held(series) => series.iter_mut().any(|h| {
                h.advance_to(t);
                h.at(t).is_some()
            }),
        }
    }
}

/// A series filtered by the other side's series of its key: a point is kept
/// when `present.has_value_at(t) == keep_when_present`, and `present` of
/// `None` has a value nowhere. In raw mode (`timing_on_drop`) a dropped
/// point leaves a timing point, so a join of the result does not hold the
/// point before across it, and a timing point of the series passes on.
struct SetFilter<'a> {
    upstream: PointIter<'a>,
    present: Option<Presence<'a>>,
    keep_when_present: bool,
    timing_on_drop: bool,
}

impl Iterator for SetFilter<'_> {
    type Item = Point;

    fn next(&mut self) -> Option<Point> {
        for p in self.upstream.by_ref() {
            if p.timing {
                if self.timing_on_drop {
                    return Some(p);
                }
                continue;
            }
            let found = self.present.as_mut().is_some_and(|s| s.has_value_at(p.t));
            if found == self.keep_when_present {
                return Some(p);
            }
            if self.timing_on_drop {
                return Some(Point::timing_at(p.t));
            }
        }
        None
    }
}

/// Two series as one, under [`Join::Exact`]: their points in timestamp
/// order, and at a timestamp both have a point, `a`'s unless it is a timing
/// point and `b`'s is not.
struct MergeByTime<'a> {
    a: std::iter::Peekable<PointIter<'a>>,
    b: std::iter::Peekable<PointIter<'a>>,
}

impl Iterator for MergeByTime<'_> {
    type Item = Point;

    fn next(&mut self) -> Option<Point> {
        match (self.a.peek(), self.b.peek()) {
            (Some(x), Some(y)) if y.t < x.t => self.b.next(),
            (Some(x), Some(y)) if y.t == x.t => {
                if x.timing && !y.timing {
                    self.a.next();
                    self.b.next()
                } else {
                    self.b.next();
                    self.a.next()
                }
            }
            (Some(_), _) => self.a.next(),
            (None, _) => self.b.next(),
        }
    }
}

/// Two series as one, under [`Join::Latest`]: a point at every timestamp
/// either has, with `a`'s held value there ([`Held`]), else `b`'s, else a
/// timing point if either has one there. This is the timeline a raw join
/// gives, so a join of the result holds each point for the gap to the
/// point before it, as it holds a point of an arithmetic result. An `a`
/// value repeated at a `b` time is held from that time, so it can outlast
/// `a`'s own hold.
struct LatestMerge<'a> {
    a: Held<'a>,
    b: Held<'a>,
}

impl Iterator for LatestMerge<'_> {
    type Item = Point;

    fn next(&mut self) -> Option<Point> {
        loop {
            let t = match (self.a.peek_t(), self.b.peek_t()) {
                (None, None) => return None,
                (a, b) => a.into_iter().chain(b).min()?,
            };
            self.a.advance_to(t);
            self.b.advance_to(t);
            if let Some(p) = self.a.at(t).or_else(|| self.b.at(t)) {
                return Some(Point { t, ..p });
            }
            if self.a.timing_at(t) || self.b.timing_at(t) {
                return Some(Point::timing_at(t));
            }
        }
    }
}

/// `a` and `b` as one series, under `join`.
fn merge<'a>(a: PointIter<'a>, b: PointIter<'a>, join: Join) -> PointIter<'a> {
    match join {
        Join::Exact => Box::new(MergeByTime {
            a: a.peekable(),
            b: b.peekable(),
        }),
        Join::Latest(hold) => Box::new(LatestMerge {
            a: Held::new(a, hold),
            b: Held::new(b, hold),
        }),
    }
}

/// The series of `set` whose key `wanted` selects, read into memory per key;
/// every series is returned, those read with their points.
#[allow(clippy::type_complexity)]
fn points_by_key<'a>(
    set: Keyed<'a>,
    wanted: impl Fn(&BTreeMap<String, String>) -> bool,
) -> (Keyed<'a>, HashMap<BTreeMap<String, String>, Rc<KeyPoints>>) {
    let mut by_key: HashMap<BTreeMap<String, String>, KeyPoints> = HashMap::new();
    let mut out = Vec::with_capacity(set.len());
    for (key, ls) in set {
        if !wanted(&key) {
            out.push((key, ls));
            continue;
        }
        let points: Rc<Vec<Point>> = Rc::new(ls.iter.collect());
        let entry = by_key.entry(key.clone()).or_default();
        entry
            .times
            .extend(points.iter().filter(|p| !p.timing).map(|p| p.t));
        entry.series.push(Rc::clone(&points));
        let iter = (0..points.len()).map(move |i| points[i]);
        out.push((key, LabeledSeries::new(ls.labels, iter)));
    }
    (
        out,
        by_key.into_iter().map(|(k, v)| (k, Rc::new(v))).collect(),
    )
}

/// `left OP right` for the set operators, matching series by the
/// `spec`-derived key. The match is many-to-many: a left series is checked
/// against every right series of its key, point by point.
///
/// * `and` keeps a left point where some right series of its key has a value
///   at that timestamp.
/// * `unless` keeps it where none does.
/// * `or` gives every left series, and the points of each right series at
///   timestamps where no left series of its key has a value. A right series
///   with the same labels as a left series is merged into it.
///
/// `and` and `unless` give the left series' labels; `or` gives each series
/// its own. Under [`Join::Exact`] a series has a value at the timestamps of
/// its points; under [`Join::Latest`] at those its points are held to
/// ([`Held`]), and a point left out leaves a timing point.
///
/// For `and` and `unless` the right series of keys a left series has are
/// read into memory, and the left series are streamed. For `or` the left
/// series of keys a right series has are read into memory, and the right
/// series are streamed.
pub fn matrix_set_op<'a>(
    left_set: SeriesSet<'a>,
    right_set: SeriesSet<'a>,
    op: SetOp,
    spec: MatchSpec<'_>,
    join: Join,
) -> SeriesSet<'a> {
    let timing_on_drop = matches!(join, Join::Latest(_));
    let left = keyed(left_set, spec);
    let right = keyed(right_set, spec);
    let keys = |set: &Keyed<'a>| -> HashSet<BTreeMap<String, String>> {
        set.iter().map(|(k, _)| k.clone()).collect()
    };
    let filter =
        |ls: LabeledSeries<'a>, present: Option<&Rc<KeyPoints>>, keep_when_present: bool| {
            LabeledSeries::new(
                ls.labels,
                SetFilter {
                    upstream: ls.iter,
                    present: present.map(|p| Presence::new(Rc::clone(p), join)),
                    keep_when_present,
                    timing_on_drop,
                },
            )
        };
    match op {
        SetOp::And | SetOp::Unless => {
            let left_keys = keys(&left);
            let (right, present) = points_by_key(right, |k| left_keys.contains(k));
            drop(right);
            left.into_iter()
                .map(|(key, ls)| filter(ls, present.get(&key), op == SetOp::And))
                .collect()
        }
        SetOp::Or => {
            let right_keys = keys(&right);
            let (left, present) = points_by_key(left, |k| right_keys.contains(k));
            let mut out: SeriesSet<'a> = left.into_iter().map(|(_, ls)| ls).collect();
            let by_labels: HashMap<Labels, usize> = out
                .iter()
                .enumerate()
                .map(|(i, ls)| (ls.labels.clone(), i))
                .collect();
            for (key, ls) in right {
                let ls = if present.contains_key(&key) {
                    filter(ls, present.get(&key), false)
                } else {
                    ls
                };
                match by_labels.get(&ls.labels) {
                    Some(&i) => {
                        let a = std::mem::replace(&mut out[i].iter, Box::new(std::iter::empty()));
                        out[i].iter = merge(a, ls.iter, join);
                    }
                    None => out.push(ls),
                }
            }
            out
        }
    }
}

/// Which side of a grouped binary op has one series per match group:
/// `group_left` makes it the right side, `group_right` the left.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum OneSide {
    Right,
    Left,
}

/// `left OP right` with `group_left(include)` ([`OneSide::Right`]) or
/// `group_right(include)` ([`OneSide::Left`]), joined by the `spec`-derived
/// match key.
///
/// The one side holds at most one series with points in the range per
/// match key; each series of the other side (the many side) is paired with
/// the one-side series of its key, and a many-side series without one is
/// dropped. The result carries the many-side series' labels, and each label
/// in `include` set to the one-side series' value, or removed where that
/// series does not carry it. Two results with the same labels and points in
/// the range are an error. As in [`matrix_matrix_op`], both checks cover
/// the whole range where Prometheus checks each step.
///
/// Each one-side series is read once, into memory, whatever the number of
/// many-side series paired with it.
#[allow(clippy::too_many_arguments)]
pub fn matrix_grouped_op<'a>(
    left_set: SeriesSet<'a>,
    right_set: SeriesSet<'a>,
    op: BinOp,
    spec: MatchSpec<'_>,
    one_side: OneSide,
    include: &[String],
    join: Join,
    start_ns: u64,
) -> Result<SeriesSet<'a>, QueryError> {
    let hold = match join {
        Join::Latest(hold) => hold,
        Join::Exact => 0,
    };
    let (many_set, one_set, side) = match one_side {
        OneSide::Right => (left_set, right_set, "right"),
        OneSide::Left => (right_set, left_set, "left"),
    };
    let one =
        unique_by_key(keyed(one_set, spec), start_ns, hold, |_| true).map_err(|(key, a, b)| {
            QueryError::EvaluationError(format!(
                "many-to-many matching not allowed: the {side} side holds {} and {}, which \
                 share the match group {}; matching labels must be unique on the {side} side",
                braces(&a.inner),
                braces(&b.inner),
                braces(&key)
            ))
        })?;
    let mut ones: HashMap<BTreeMap<String, String>, (Labels, Option<PointIter<'a>>)> = one
        .into_iter()
        .map(|(key, ls)| (key, (ls.labels, Some(ls.iter))))
        .collect();
    let mut shared: HashMap<BTreeMap<String, String>, Rc<[Point]>> = HashMap::new();

    let mut out: SeriesSet<'a> = Vec::new();
    for (key, many) in keyed(many_set, spec) {
        let Some((one_labels, iter)) = ones.get_mut(&key) else {
            continue;
        };
        let points = shared
            .entry(key)
            .or_insert_with(|| iter.take().expect("read once").collect());
        let replay: PointIter<'a> = Box::new(Replay {
            points: Rc::clone(points),
            next: 0,
        });
        let iter = match one_side {
            OneSide::Right => pair(many.iter, replay, op, join),
            OneSide::Left => pair(replay, many.iter, op, join),
        };
        let mut labels = many.labels;
        for name in include {
            match one_labels.inner.get(name) {
                Some(value) => labels.inner.insert(name.clone(), value.clone()),
                None => labels.inner.remove(name),
            };
        }
        out.push(LabeledSeries::new(labels, iter));
    }
    distinct_label_sets(out, start_ns, hold).map_err(|labels| {
        QueryError::EvaluationError(format!(
            "multiple matches for labels: two results carry {}; grouping labels must \
             ensure unique matches",
            braces(&labels.inner)
        ))
    })
}

/// `set`, or an error naming a label set two of its series carry where both
/// have points in the range from `start_ns` (see [`unique_by_key`]).
pub(crate) fn distinct_label_sets<'a>(
    set: SeriesSet<'a>,
    start_ns: u64,
    hold_ns: u64,
) -> Result<SeriesSet<'a>, Labels> {
    let keyed = set
        .into_iter()
        .map(|ls| (ls.labels.inner.clone(), ls))
        .collect();
    let unique = unique_by_key(keyed, start_ns, hold_ns, |_| true).map_err(|(_, a, _)| a)?;
    Ok(unique.into_iter().map(|(_, ls)| ls).collect())
}

type Keyed<'a> = Vec<(BTreeMap<String, String>, LabeledSeries<'a>)>;

/// Each series with its match key.
fn keyed<'a>(set: SeriesSet<'a>, spec: MatchSpec<'_>) -> Keyed<'a> {
    set.into_iter()
        .map(|ls| (match_key(&ls.labels, spec), ls))
        .collect()
}

/// `series` with no two sharing a key that `checked` selects, in their
/// order. Where several share one, those without points in the range from
/// `start_ns` are dropped; two with points are returned as the error, with
/// their key. Only the series of a shared key are read ahead, to their
/// first point in the range.
#[allow(clippy::type_complexity)]
fn unique_by_key<'a>(
    series: Keyed<'a>,
    start_ns: u64,
    hold_ns: u64,
    checked: impl Fn(&BTreeMap<String, String>) -> bool,
) -> Result<Keyed<'a>, (BTreeMap<String, String>, Labels, Labels)> {
    let mut count: HashMap<&BTreeMap<String, String>, usize> = HashMap::new();
    for (key, _) in &series {
        if checked(key) {
            *count.entry(key).or_default() += 1;
        }
    }
    let shared: Vec<BTreeMap<String, String>> = count
        .into_iter()
        .filter(|(_, n)| *n > 1)
        .map(|(key, _)| key.clone())
        .collect();
    if shared.is_empty() {
        return Ok(series);
    }
    let mut kept: HashMap<BTreeMap<String, String>, Labels> = HashMap::new();
    let mut out = Vec::with_capacity(series.len());
    for (key, ls) in series {
        if !shared.contains(&key) {
            out.push((key, ls));
            continue;
        }
        let Some(ls) = with_points(ls, start_ns, hold_ns) else {
            continue;
        };
        if let Some(first) = kept.get(&key) {
            return Err((key, first.clone(), ls.labels));
        }
        kept.insert(key.clone(), ls.labels.clone());
        out.push((key, ls));
    }
    Ok(out)
}

/// `ls` with the points read put back, or `None` when it has no point in
/// the range from `start_ns`: no point with a value at or after it, and no
/// point before it held to it ([`Held`]: for the gap from the point before
/// it, at most `hold_ns`). A raw series' points before the range, and its
/// timing points, are read but are not points in the range.
fn with_points(
    mut ls: LabeledSeries<'_>,
    start_ns: u64,
    hold_ns: u64,
) -> Option<LabeledSeries<'_>> {
    let mut read = Vec::new();
    let mut in_range = false;
    for p in ls.iter.by_ref() {
        read.push(p);
        if !p.timing && p.t >= start_ns {
            in_range = true;
            break;
        }
    }
    if !in_range {
        // The last point with a value before the range, held to its start.
        let held = read.iter().rposition(|p| !p.timing).is_some_and(|i| {
            let gap = i.checked_sub(1).map_or(hold_ns, |b| read[i].t - read[b].t);
            start_ns - read[i].t <= gap.min(hold_ns)
        });
        if !held {
            return None;
        }
    }
    Some(LabeledSeries::new(
        ls.labels,
        read.into_iter().chain(ls.iter),
    ))
}

/// A label set as PromQL writes one: `{a="1", b="2"}`.
pub(crate) fn braces(labels: &BTreeMap<String, String>) -> String {
    let inner: Vec<String> = labels.iter().map(|(k, v)| format!("{k}={v:?}")).collect();
    format!("{{{}}}", inner.join(", "))
}

/// Whether two series can be of one recording: neither carries a recording
/// key with a value the other contradicts. A key one of them lacks (an
/// aggregation dropped it) contradicts nothing.
fn same_recording(a: &Labels, b: &Labels, recording_keys: &[String]) -> bool {
    recording_keys
        .iter()
        .all(|k| match (a.inner.get(k), b.inner.get(k)) {
            (Some(x), Some(y)) => x == y,
            _ => true,
        })
}

#[cfg(test)]
mod match_key_tests {
    use super::*;

    /// Default matching joins the two sides on their visible labels. An
    /// internal label is identity within one side, and a key that must be
    /// equal on both sides would make `a / b` between a series and its own
    /// aggregate fail whenever the reader had split the series by
    /// incarnation.
    #[test]
    fn default_matching_ignores_internal_labels() {
        let left = Labels::from([("__name__", "a"), ("__incarnation__", "x"), ("cpu", "1")]);
        let right = Labels::from([("__name__", "b"), ("cpu", "1")]);
        assert_eq!(
            match_key(&left, MatchSpec::Default),
            match_key(&right, MatchSpec::Default)
        );
        let excl = ["mode".to_string()];
        assert_eq!(
            match_key(&left, MatchSpec::Exclude(&excl)),
            match_key(&right, MatchSpec::Exclude(&excl))
        );
        // `__recording__` is matched on: it is what tells apart two
        // recordings with identical labels.
        let twin = Labels::from([("__recording__", "1"), ("cpu", "1")]);
        let other = Labels::from([("__recording__", "2"), ("cpu", "1")]);
        assert_ne!(
            match_key(&twin, MatchSpec::Default),
            match_key(&other, MatchSpec::Default)
        );
        assert_ne!(
            match_key(&twin, MatchSpec::Exclude(&excl)),
            match_key(&other, MatchSpec::Exclude(&excl))
        );
        // `on(__incarnation__)` still names it explicitly.
        let on = ["__incarnation__".to_string()];
        assert_ne!(
            match_key(&left, MatchSpec::Include(&on)),
            match_key(&right, MatchSpec::Include(&on))
        );
    }
}

#[cfg(test)]
mod interval_tests {
    use super::*;

    #[test]
    fn interval_binop_div_positive_bounds() {
        // [80,120] / [8,12] = [80/12, 120/8]; nominal 100/10=10 stays inside.
        let (lo, hi) = interval_binop(BinOp::Div, (80.0, 120.0), (8.0, 12.0)).unwrap();
        assert!((lo - 80.0 / 12.0).abs() < 1e-9, "lo {lo}");
        assert!((hi - 120.0 / 8.0).abs() < 1e-9, "hi {hi}");
        assert!(lo <= 10.0 && 10.0 <= hi);
    }

    #[test]
    fn interval_binop_div_denominator_spanning_zero_is_none() {
        assert!(interval_binop(BinOp::Div, (1.0, 2.0), (-1.0, 1.0)).is_none());
    }

    /// Two operands read at DIFFERENT instants must produce a wider band than
    /// the same two read together.
    ///
    /// This is the whole point of carrying acquisition edges. A group is one
    /// read with one window, so operands from the same group carry identical
    /// edges and combine exactly as before — no widening, no regression in
    /// tightness. Operands from different tables were sampled at different
    /// instants, and treating them as simultaneous is an approximation their
    /// own bands do not contain; each is re-derived over the union of both
    /// sides' edges first.
    ///
    /// Without the widening the cross-table band equals the same-table one,
    /// which is the failure this guards: a band that is too NARROW is worse
    /// than no band, because it claims a precision the data cannot support.
    #[test]
    fn cross_table_operands_widen_the_band_and_same_table_ones_do_not() {
        // Two reads 10 ms apart, each a 1 ms window, over a 1 s range.
        const S: f64 = 1e9;
        let a = RateEdges {
            left: (0.0, 1e6),
            right: (S, S + 1e6),
        };
        // Same read: byte-identical edges.
        let same = a;
        // Different table: shifted 10 ms.
        let other = RateEdges {
            left: (10e6, 11e6),
            right: (S + 10e6, S + 11e6),
        };

        let band_of = |l: RateEdges, r: RateEdges| {
            // Nominals chosen to sit inside their own bands.
            combine_bounds(
                BinOp::Div,
                100.0,
                Some((99.0, 101.0)),
                Some(l),
                50.0,
                Some((49.0, 51.0)),
                Some(r),
            )
            .expect("a band is produced")
        };

        let (same_lo, same_hi) = band_of(a, same);
        let (cross_lo, cross_hi) = band_of(a, other);

        assert_eq!(
            (same_lo, same_hi),
            (99.0 / 51.0, 101.0 / 49.0),
            "identical edges mean one read: the band must be exactly the \
             interval-arithmetic combination, untouched"
        );
        assert!(
            cross_hi - cross_lo > same_hi - same_lo,
            "operands read 10 ms apart must yield a WIDER band than the same \
             two read together: same={:?}, cross={:?}",
            (same_lo, same_hi),
            (cross_lo, cross_hi)
        );
        assert!(
            cross_lo <= 100.0 / 50.0 && cross_hi >= 100.0 / 50.0,
            "the widened band must still contain the nominal quotient"
        );
    }

    /// A missing side's edges must not silently disable the widening for the
    /// other — but with only one side known there is no union to take, so the
    /// combination stays as it was rather than inventing a span.
    #[test]
    fn one_sided_edges_leave_the_band_unchanged() {
        let e = RateEdges {
            left: (0.0, 1e6),
            right: (1e9, 1e9 + 1e6),
        };
        let with_one = combine_bounds(
            BinOp::Div,
            100.0,
            Some((99.0, 101.0)),
            Some(e),
            50.0,
            Some((49.0, 51.0)),
            None,
        );
        let with_none = combine_bounds(
            BinOp::Div,
            100.0,
            Some((99.0, 101.0)),
            None,
            50.0,
            Some((49.0, 51.0)),
            None,
        );
        assert_eq!(with_one, with_none);
    }

    /// A negated rate's band widens as the rate's does, mirrored: widening
    /// `[-11, -9]` over a longer span gives the negation of widening
    /// `[9, 11]`.
    #[test]
    fn a_negative_band_widens_like_its_negation() {
        let own = RateEdges {
            left: (0.0, 10.0),
            right: (1000.0, 1010.0),
        };
        let union = RateEdges {
            left: (0.0, 50.0),
            right: (1000.0, 1050.0),
        };
        let (lo, hi) = widen_band((9.0, 11.0), &own, &union, 10.0);
        let (nlo, nhi) = widen_band((-11.0, -9.0), &own, &union, -10.0);
        assert!(lo < 9.0 && hi > 11.0, "[{lo}, {hi}]");
        assert_eq!((nlo, nhi), (-hi, -lo));
    }

    /// Two rates whose spans share no time (one held from a read that ended
    /// before the other's span began) have a value and no band, and the
    /// result is marked interpolated; spans that overlap keep a band.
    #[test]
    fn rates_read_too_far_apart_have_no_band() {
        let point = |left: (f64, f64), right: (f64, f64)| Point {
            t: 0,
            v: 10.0,
            bounds: Some((9.0, 11.0)),
            edges: Some(RateEdges { left, right }),
            interpolated: false,
            timing: false,
        };
        // Held: 79.7 s to 80.7 s. Current: 84 s to 85 s.
        let held = point((79.65e9, 79.7e9), (80.65e9, 80.7e9));
        let current = point((83.98e9, 84.0e9), (84.98e9, 85.0e9));
        let out = combine_points(BinOp::Add, held, current).unwrap();
        assert_eq!(out.v, 20.0);
        assert_eq!(out.bounds, None);
        assert!(out.interpolated);
        // Overlapping: 80 s to 81 s against 80.5 s to 81.5 s.
        let a = point((79.98e9, 80.0e9), (80.98e9, 81.0e9));
        let b = point((80.45e9, 80.5e9), (81.45e9, 81.5e9));
        let out = combine_points(BinOp::Add, a, b).unwrap();
        assert!(out.bounds.is_some());
        assert!(!out.interpolated);
    }

    #[test]
    fn combine_bounds_none_when_both_exact() {
        assert!(combine_bounds(BinOp::Div, 100.0, None, None, 10.0, None, None).is_none());
        // one-sided: exact numerator, banded denominator still propagates
        assert!(
            combine_bounds(BinOp::Div, 100.0, None, None, 10.0, Some((8.0, 12.0)), None).is_some()
        );
    }

    #[test]
    fn zip_merge_propagates_division_band() {
        let l: Box<dyn Iterator<Item = Point>> = Box::new(std::iter::once(Point {
            t: 1,
            v: 100.0,
            bounds: Some((80.0, 120.0)),
            edges: None,
            interpolated: false,
            timing: false,
        }));
        let r: Box<dyn Iterator<Item = Point>> = Box::new(std::iter::once(Point {
            t: 1,
            v: 10.0,
            bounds: Some((8.0, 12.0)),
            edges: None,
            interpolated: false,
            timing: false,
        }));
        let mut z = ZipMergeBinary {
            left: l.peekable(),
            right: r.peekable(),
            op: BinOp::Div,
        };
        let p = z.next().unwrap();
        assert!((p.v - 10.0).abs() < 1e-9);
        let (lo, hi) = p
            .bounds
            .expect("division of two banded series carries a band");
        assert!(lo <= p.v && p.v <= hi);
        assert!((lo - 80.0 / 12.0).abs() < 1e-9 && (hi - 120.0 / 8.0).abs() < 1e-9);
    }

    #[test]
    fn scalar_over_series_div_spanning_zero_drops_band() {
        // `10 / value` where the value's band strictly spans zero: x ↦ 10/x is
        // non-monotonic and unbounded near 0, so applying the op to the band
        // endpoints yields a narrow finite interval that EXCLUDES the nominal.
        // The correct answer is "no finite band" (None). Regression for the
        // ScalarBroadcast reciprocal bug.
        let up: Box<dyn Iterator<Item = Point>> = Box::new(std::iter::once(Point {
            t: 1,
            v: 0.1,
            bounds: Some((-4.0, 4.0)),
            edges: None,
            interpolated: false,
            timing: false,
        }));
        let mut sb = ScalarBroadcast {
            upstream: up,
            op: BinOp::Div,
            scalar: 10.0,
            scalar_first: true,
            timing_on_drop: false,
        };
        let p = sb.next().unwrap();
        assert!((p.v - 100.0).abs() < 1e-9, "nominal 10/0.1 = 100");
        assert!(
            p.bounds.is_none(),
            "spanning-zero denominator ⇒ unbounded ⇒ no band, got {:?}",
            p.bounds
        );
    }

    #[test]
    fn scalar_over_series_div_positive_band_contains_nominal() {
        // Guard the fix doesn't over-drop: `10 / [8,12]`, nominal 10/10 = 1.0,
        // band [10/12, 10/8] still propagates and contains the nominal.
        let up: Box<dyn Iterator<Item = Point>> = Box::new(std::iter::once(Point {
            t: 1,
            v: 10.0,
            bounds: Some((8.0, 12.0)),
            edges: None,
            interpolated: false,
            timing: false,
        }));
        let mut sb = ScalarBroadcast {
            upstream: up,
            op: BinOp::Div,
            scalar: 10.0,
            scalar_first: true,
            timing_on_drop: false,
        };
        let p = sb.next().unwrap();
        let (lo, hi) = p.bounds.expect("positive denominator band propagates");
        assert!(lo <= p.v && p.v <= hi, "nominal {} in [{lo}, {hi}]", p.v);
    }
}

#[cfg(test)]
mod broadcast_tests {
    use super::*;

    fn series<'a>(pairs: &[(&str, &str)], v: f64) -> LabeledSeries<'a> {
        LabeledSeries::new(
            Labels::from(pairs),
            (1..=3u64).map(move |t| Point::at(t, v)),
        )
    }

    fn run(left: SeriesSet<'_>, right: SeriesSet<'_>, keys: &[String]) -> Vec<(Labels, f64)> {
        let mut out: Vec<(Labels, f64)> = matrix_matrix_op(
            left,
            right,
            BinOp::Div,
            MatchSpec::Default,
            keys,
            Join::Exact,
            0,
        )
        .expect("one-to-one")
        .into_iter()
        .map(|ls| {
            let v = ls.iter.last().map(|p| p.v).unwrap_or(f64::NAN);
            (ls.labels, v)
        })
        .collect();
        out.sort_by(|a, b| a.0.inner.cmp(&b.0.inner));
        out
    }

    /// With recording keys, an unmatched left series is paired with the
    /// unmatched right series of its own recording: `x / cores` on two
    /// hosts, each with its own `cores`.
    #[test]
    fn a_broadcast_pairs_within_each_recording() {
        let keys = ["source".to_string()];
        let left = vec![
            series(&[("cpu", "0"), ("source", "a")], 8.0),
            series(&[("cpu", "0"), ("source", "b")], 8.0),
        ];
        let right = vec![
            series(&[("source", "a")], 4.0),
            series(&[("source", "b")], 2.0),
        ];
        let out = run(left, right, &keys);
        assert_eq!(
            out,
            vec![
                (Labels::from([("cpu", "0"), ("source", "a")]), 2.0),
                (Labels::from([("cpu", "0"), ("source", "b")]), 4.0),
            ]
        );
    }

    /// A single right series of another recording is not paired: with `x`
    /// only in recording a and `y` only in b, `x / y` is empty, as in
    /// Prometheus. Without recording keys a single right series pairs with
    /// every left one, so the result has one series.
    #[test]
    fn a_broadcast_never_crosses_recordings() {
        let keys = ["source".to_string()];
        let out = run(
            vec![series(&[("source", "a")], 8.0)],
            vec![series(&[("source", "b")], 2.0)],
            &keys,
        );
        assert!(out.is_empty(), "{out:?}");
        let out = run(
            vec![series(&[("source", "a")], 8.0)],
            vec![series(&[("source", "b")], 2.0)],
            &[],
        );
        assert_eq!(out.len(), 1);
    }

    /// A left series that lost the recording keys (an aggregation dropped
    /// them) is of either recording, so with two candidates it pairs with
    /// neither.
    #[test]
    fn a_series_without_recording_labels_is_ambiguous_between_two() {
        let keys = ["source".to_string()];
        let out = run(
            vec![series(&[], 8.0)],
            vec![
                series(&[("source", "a")], 4.0),
                series(&[("source", "b")], 2.0),
            ],
            &keys,
        );
        assert!(out.is_empty(), "{out:?}");
    }

    fn on<'a>(
        left: SeriesSet<'a>,
        right: SeriesSet<'a>,
        labels: &[String],
    ) -> Result<Vec<(Labels, f64)>, QueryError> {
        let mut out: Vec<(Labels, f64)> = matrix_matrix_op(
            left,
            right,
            BinOp::Div,
            MatchSpec::Include(labels),
            &[],
            Join::Exact,
            0,
        )?
        .into_iter()
        .map(|ls| {
            let v = ls.iter.last().map(|p| p.v).unwrap_or(f64::NAN);
            (ls.labels, v)
        })
        .collect();
        out.sort_by(|a, b| a.0.inner.cmp(&b.0.inner));
        Ok(out)
    }

    fn empty<'a>(pairs: &[(&str, &str)]) -> LabeledSeries<'a> {
        LabeledSeries::new(Labels::from(pairs), std::iter::empty())
    }

    /// `g / on() h` with two `h` series is many-to-many, and refused.
    #[test]
    fn two_right_series_in_one_match_group_are_refused() {
        let err = on(
            vec![series(&[("source", "a")], 8.0)],
            vec![
                series(&[("source", "a")], 4.0),
                series(&[("source", "b")], 2.0),
            ],
            &[],
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("many-to-many matching not allowed"),
            "{err}"
        );
    }

    /// Two left series matching one right series are refused without
    /// `group_left`.
    #[test]
    fn two_left_series_matching_one_right_are_refused() {
        let err = on(
            vec![
                series(&[("cpu", "0"), ("source", "a")], 8.0),
                series(&[("cpu", "1"), ("source", "a")], 6.0),
            ],
            vec![series(&[("source", "a")], 2.0)],
            &["source".to_string()],
        )
        .unwrap_err();
        assert!(err.to_string().contains("multiple matches"), "{err}");
    }

    /// Left series that share a key and match nothing are dropped; only a
    /// match makes them many-to-one.
    #[test]
    fn unmatched_left_series_may_share_a_key() {
        let out = on(
            vec![
                series(&[("cpu", "0"), ("source", "a")], 8.0),
                series(&[("cpu", "1"), ("source", "a")], 6.0),
            ],
            vec![series(&[("source", "b")], 2.0)],
            &["source".to_string()],
        )
        .unwrap();
        assert!(out.is_empty(), "{out:?}");
    }

    /// A series with no points in the range takes no part: one `h` with
    /// points and one without is one-to-one, on both sides.
    #[test]
    fn a_series_without_points_does_not_count() {
        let out = on(
            vec![series(&[("source", "a")], 8.0)],
            vec![empty(&[("source", "b")]), series(&[("source", "a")], 4.0)],
            &[],
        )
        .unwrap();
        assert_eq!(out, vec![(Labels::from([("source", "a")]), 2.0)]);
        let out = on(
            vec![
                empty(&[("cpu", "1"), ("source", "a")]),
                series(&[("cpu", "0"), ("source", "a")], 8.0),
            ],
            vec![series(&[("source", "a")], 2.0)],
            &["source".to_string()],
        )
        .unwrap();
        assert_eq!(
            out,
            vec![(Labels::from([("cpu", "0"), ("source", "a")]), 4.0)]
        );
    }
}

#[cfg(test)]
mod timing_tests {
    use super::*;

    /// A raw join passes on an operand's timing point when it has no value
    /// there, so a join of its result holds the next point for the gap from
    /// it: here the point at 11, held 1 and no further.
    #[test]
    fn a_raw_join_passes_on_a_timing_point() {
        let left: Box<dyn Iterator<Item = Point>> =
            Box::new([Point::timing_at(10), Point::at(11, 1.0), Point::at(30, 1.0)].into_iter());
        let right: Box<dyn Iterator<Item = Point>> =
            Box::new([Point::at(0, 2.0), Point::at(30, 2.0)].into_iter());
        let inner: Vec<Point> = pair(left, right, BinOp::Add, Join::Latest(20)).collect();
        assert!(inner[0].timing && inner[0].t == 10, "{inner:?}");
        let mut held = Held::new(Box::new(inner.into_iter()), 20);
        held.advance_to(11);
        assert!(held.at(11).is_some());
        held.advance_to(13);
        assert!(held.at(13).is_none());
    }
}

#[cfg(test)]
mod grouped_tests {
    use super::*;

    fn series<'a>(pairs: &[(&str, &str)], v: f64) -> LabeledSeries<'a> {
        LabeledSeries::new(
            Labels::from(pairs),
            (1..=3u64).map(move |t| Point::at(t, v)),
        )
    }

    fn run(
        left: SeriesSet<'_>,
        right: SeriesSet<'_>,
        one_side: OneSide,
        include: &[&str],
    ) -> Result<Vec<(Labels, Vec<f64>)>, QueryError> {
        let on = ["source".to_string()];
        let include: Vec<String> = include.iter().map(|s| s.to_string()).collect();
        let mut out: Vec<(Labels, Vec<f64>)> = matrix_grouped_op(
            left,
            right,
            BinOp::Div,
            MatchSpec::Include(&on),
            one_side,
            &include,
            Join::Exact,
            0,
        )?
        .into_iter()
        .map(|ls| (ls.labels, ls.iter.map(|p| p.v).collect()))
        .collect();
        out.sort_by(|a, b| a.0.inner.cmp(&b.0.inner));
        Ok(out)
    }

    /// `group_left(model)`: each left series is divided by the right series
    /// of its group, keeps its labels and takes `model` from the right.
    #[test]
    fn group_left_pairs_many_left_with_one_right() {
        let out = run(
            vec![
                series(&[("cpu", "0"), ("source", "a")], 8.0),
                series(&[("cpu", "1"), ("source", "a")], 6.0),
                series(&[("cpu", "0"), ("source", "b")], 9.0),
            ],
            vec![
                series(&[("source", "a"), ("model", "x")], 2.0),
                series(&[("source", "b"), ("model", "y")], 3.0),
            ],
            OneSide::Right,
            &["model"],
        )
        .unwrap();
        assert_eq!(
            out,
            vec![
                (
                    Labels::from([("cpu", "0"), ("model", "x"), ("source", "a")]),
                    vec![4.0; 3]
                ),
                (
                    Labels::from([("cpu", "0"), ("model", "y"), ("source", "b")]),
                    vec![3.0; 3]
                ),
                (
                    Labels::from([("cpu", "1"), ("model", "x"), ("source", "a")]),
                    vec![3.0; 3]
                ),
            ]
        );
    }

    /// `group_right`: the left side is the one side, the operands keep
    /// their order (`one / many`), and the result carries the right
    /// series' labels.
    #[test]
    fn group_right_keeps_the_operand_order() {
        let out = run(
            vec![series(&[("source", "a"), ("model", "x")], 12.0)],
            vec![
                series(&[("cpu", "0"), ("source", "a")], 4.0),
                series(&[("cpu", "1"), ("source", "a")], 3.0),
            ],
            OneSide::Left,
            &["model"],
        )
        .unwrap();
        assert_eq!(
            out,
            vec![
                (
                    Labels::from([("cpu", "0"), ("model", "x"), ("source", "a")]),
                    vec![3.0; 3]
                ),
                (
                    Labels::from([("cpu", "1"), ("model", "x"), ("source", "a")]),
                    vec![4.0; 3]
                ),
            ]
        );
    }

    /// A listed label the one-side series lacks is removed from the result;
    /// a many-side series with no one-side series is dropped.
    #[test]
    fn a_missing_include_label_is_removed_and_unmatched_are_dropped() {
        let out = run(
            vec![
                series(&[("cpu", "0"), ("model", "old"), ("source", "a")], 8.0),
                series(&[("cpu", "0"), ("source", "c")], 8.0),
            ],
            vec![series(&[("source", "a")], 2.0)],
            OneSide::Right,
            &["model"],
        )
        .unwrap();
        assert_eq!(
            out,
            vec![(Labels::from([("cpu", "0"), ("source", "a")]), vec![4.0; 3])]
        );
    }

    /// Two series of the one side in one group are refused, naming the side.
    #[test]
    fn two_one_side_series_in_a_group_are_refused() {
        for (one_side, side) in [(OneSide::Right, "right"), (OneSide::Left, "left")] {
            let many = vec![series(&[("cpu", "0"), ("source", "a")], 8.0)];
            let one = vec![
                series(&[("source", "a"), ("model", "x")], 2.0),
                series(&[("source", "a"), ("model", "y")], 2.0),
            ];
            let (left, right) = match one_side {
                OneSide::Right => (many, one),
                OneSide::Left => (one, many),
            };
            let err = run(left, right, one_side, &[]).unwrap_err().to_string();
            assert!(err.contains("many-to-many matching not allowed"), "{err}");
            assert!(err.contains(&format!("unique on the {side} side")), "{err}");
        }
    }

    /// A listed label that overwrites what told two many-side series apart
    /// gives two results with one label set, which is refused.
    #[test]
    fn results_with_one_label_set_are_refused() {
        let err = run(
            vec![
                series(&[("model", "p"), ("source", "a")], 8.0),
                series(&[("model", "q"), ("source", "a")], 6.0),
            ],
            vec![series(&[("source", "a"), ("model", "x")], 2.0)],
            OneSide::Right,
            &["model"],
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("grouping labels must ensure unique matches"),
            "{err}"
        );
    }

    /// A one-side series without a point in the range does not count as a
    /// second series of its group.
    #[test]
    fn a_one_side_series_without_points_is_not_a_duplicate() {
        let out = run(
            vec![series(&[("cpu", "0"), ("source", "a")], 8.0)],
            vec![
                series(&[("source", "a"), ("model", "x")], 2.0),
                LabeledSeries::new(
                    Labels::from([("source", "a"), ("model", "y")]),
                    std::iter::empty(),
                ),
            ],
            OneSide::Right,
            &["model"],
        )
        .unwrap();
        assert_eq!(
            out,
            vec![(
                Labels::from([("cpu", "0"), ("model", "x"), ("source", "a")]),
                vec![4.0; 3]
            )]
        );
    }
}
