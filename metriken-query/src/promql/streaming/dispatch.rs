//! AST → streaming-pipeline dispatcher.
//!
//! This is the only PromQL evaluator in the engine — every shape it
//! doesn't recognise becomes `QueryError::Unsupported`.
//!
//! Recognised AST shapes:
//!
//! * `metric{matchers}` — gauge VectorSelector at step grid.
//! * `rate(metric[range])` — the rate over `[t - range, t]`;
//!   `irate(metric[range])` — the rate over one step, or between consecutive
//!   samples in raw mode.
//! * `avg_over_time(metric[range])` / `idelta(metric[range])` — gauge
//!   producers; `deriv(metric[range])` — the slope of a gauge's or a
//!   counter's values; `delta`, `changes`, `resets` and
//!   `predict_linear(metric[range], s)` — of a gauge's or a counter's values
//!   ([`RangeFn`]); `absent_over_time(metric[range])` — 1 where no series
//!   has a sample in the window.
//! * `histogram_quantile(q, metric)` and `histogram_quantile(q, sum [by |
//!   without (..)] (metric))` — single-quantile histogram extraction, per
//!   group of summed series. Output is `Built::Materialized` since the
//!   streaming histogram pipeline emits ready-made `MatrixSample`s.
//! * `sum/avg/min/max/count/group/stddev/stdvar [by | without (..)] (...)`,
//!   `quantile(φ, ...)` and `count_values("label", ...)` — aggregators over
//!   any series-typed inner.
//! * `topk/bottomk(k, ...) [by | without (..)]` — the `k` series per group
//!   with the largest or smallest value at each step; `k` a number, or
//!   arithmetic on numbers.
//! * `-expr` — every value negated, a band flipped.
//! * `lhs OP rhs` where OP ∈ {`+`, `-`, `*`, `/`, `^`, `%`, `atan2`} — binary ops
//!   between two series sets or between a series set and a number
//!   literal. Honors `on(..)` and `ignoring(..)` matching modifiers.
//!   With no modifier, an unmatched left set is broadcast against a
//!   single unmatched right series (eager-engine parity). `group_left`
//!   and `group_right` match many series of one side to one of the other.
//! * `label_replace(v, dst, replacement, src, regex)` — sets or removes a
//!   label on each series of `v`.
//! * `label_join(v, dst, separator, src...)` — sets `dst` to the `src`
//!   values joined by `separator`.
//! * `abs`, `ceil`, `floor`, `round(v [, to_nearest])`, `clamp`, `clamp_min`,
//!   `clamp_max`, `sqrt`, `exp`, `ln`, `log2`, `log10`, `sgn`, `sin`, `cos`,
//!   `tan`, `asin`, `acos`, `atan`, `sinh`, `cosh`, `tanh`, `asinh`, `acosh`,
//!   `atanh`, `deg`, `rad` — the function of each point of an instant vector,
//!   without `__name__`; `timestamp(v)` — the time in seconds of the sample
//!   behind each point over a selector, else of the point.
//! * `day_of_week`, `day_of_month`, `days_in_month`, `day_of_year`, `hour`,
//!   `minute`, `month`, `year` — the UTC calendar field of each point of an
//!   instant vector of Unix seconds, without `__name__`; with no argument,
//!   of the evaluation time.
//! * `time()` and `pi()` — a scalar at each evaluation time.
//! * `sort(v)` and `sort_desc(v)` — order the series of an instant query by
//!   value; a range query is returned unchanged.
//! * `NumberLiteral` — produces a `Built::Scalar`; usable on either
//!   side of a binary op.
//! * Parenthesised expressions are unwrapped.
//! * `offset` and `@` on a selector, in a range function's argument or bare:
//!   the leaf is read in a context moved to the times it reads and its
//!   points stamped at the query's times ([`build_shifted`]).

use super::histogram::HistogramOps;
use super::per_source::{self, MemberSeries, SourceGroups, Tap, Window};
use promql_parser::parser::{self, Expr};

use crate::promql::streaming::{
    aggregate, braces, collect_to_matrix, count_values, distinct_label_sets, interval_binop,
    matrix_grouped_op, matrix_matrix_op, matrix_scalar_op, matrix_set_op, select_k, AggOp,
    AtPoints, BinOp, CounterGridRate, CounterPairwiseRate, GaugeDeriv, GaugeIdelta, GaugeOverTime,
    GaugeRangeFn, GaugeStepGrid, GroupBy, Join, LabeledSeries, MatchSpec, OneSide, OverTime, Pick,
    Point, RangeFn, Reducer, SeriesSet, SetOp, ValuesIrate,
};
use crate::promql::Selection;
use crate::promql::{nothing_read, MatrixSample, MetricKind, QueryError, QueryResult};
use crate::{DataSource, QueryOptions, RateMode};

/// Evaluate `expr` via the streaming pipeline. Returns
/// `QueryError::Unsupported` for any AST shape the dispatcher doesn't
/// recognise; this is now the only PromQL evaluator in the engine.
pub fn try_streaming(
    source: &dyn DataSource,
    groups: Option<&SourceGroups>,
    expr: &Expr,
    start: f64,
    end: f64,
    step: f64,
    opts: &QueryOptions,
) -> Result<QueryResult, QueryError> {
    let ctx = make_ctx(source, groups, expr, start, end, step, opts);
    let result = match build(&ctx, expr)? {
        Built::Series {
            series,
            metric_name,
            metric_name_for_error,
        } => {
            let collected = collect_to_matrix(clip_raw(&ctx, series), metric_name);
            if collected.is_empty() {
                if let Some(name) = metric_name_for_error {
                    held_somewhere(source, &name)?;
                }
            }
            QueryResult::Matrix {
                result: collected,
                notices: Vec::new(),
            }
        }
        Built::Materialized { result, name } => {
            if result.is_empty() {
                held_somewhere(source, &name)?;
            }
            QueryResult::Matrix {
                result,
                notices: Vec::new(),
            }
        }
        Built::Scalar(v) => QueryResult::Scalar {
            result: (start, v),
            notices: Vec::new(),
        },
        // An instant query gives a scalar, as Prometheus does; a range one
        // gives the scalar's values as one series without labels.
        Built::ScalarAt(points) if opts.instant => QueryResult::Scalar {
            result: points
                .last()
                .map_or((start, f64::NAN), |p| (crate::time::secs(p.t), p.v)),
            notices: Vec::new(),
        },
        Built::ScalarAt(points) => QueryResult::Matrix {
            result: collect_to_matrix(clip_raw(&ctx, scalar_series(points)), None),
            notices: Vec::new(),
        },
    };
    Ok(result)
}

/// A [`Built::ScalarAt`]'s points as one series without labels.
fn scalar_series<'a>(points: Vec<Point>) -> SeriesSet<'a> {
    vec![LabeledSeries::new(
        crate::labels::Labels::default(),
        points.into_iter(),
    )]
}

/// The evaluation context for `[start, end]` at `step`.
fn make_ctx<'a>(
    source: &'a dyn DataSource,
    groups: Option<&'a SourceGroups>,
    expr: &Expr,
    start: f64,
    end: f64,
    step: f64,
    opts: &QueryOptions,
) -> Ctx<'a> {
    let rate_mode = opts.rate_mode;
    let step_ns = crate::time::nanos(step);
    let raw_start_ns = crate::promql::range_start_ns(start);
    // Grid mode fixes the evaluation-grid phase to the step boundary so two
    // recordings on the same step share a grid (A/B alignment) and gauge/rate
    // labels land on round step multiples. Raw keeps the caller's start, and
    // so does a range of one point (an instant query), which is evaluated at
    // the time asked for. Snap once here so every downstream producer
    // inherits the fixed phase.
    let start_ns = match rate_mode {
        RateMode::Grid if step_ns > 0 && end > start => (raw_start_ns / step_ns) * step_ns,
        _ => raw_start_ns,
    };
    Ctx {
        source,
        next_source: None,
        ended: None,
        epoch: per_source::EpochEdges::default(),
        groups,
        start_ns,
        end_ns: crate::promql::range_end_ns(end),
        step_ns,
        rate_mode,
        eval_timestamps: opts.eval_timestamps.clone(),
        per_series_rates: opts.per_series_rates,
        recording_keys: source.recording_label_keys(),
        raw_hold_ns: match rate_mode {
            RateMode::Raw => raw_hold(source, expr, step_ns),
            RateMode::Grid => 0,
        },
        raw_depth: join_depth(expr),
        instant: opts.instant,
        // An instant query over a histogram function is read from a lookback
        // before the time asked for, which is `end`.
        query_bounds_ns: match opts.instant {
            true => (crate::time::nanos(end), crate::time::nanos(end)),
            false => (raw_start_ns, crate::time::nanos(end)),
        },
        counter_values: CounterValues::Refused,
        look_ahead: true,
        ahead_ns: 0,
    }
}

/// The longest a raw join holds a point ([`Join::Latest`]): two steps, or
/// two of the longest interval of a metric the query reads, whichever is
/// longer.
fn raw_hold(source: &dyn DataSource, expr: &Expr, step_ns: u64) -> u64 {
    let interval = metric_names(expr)
        .iter()
        .map(|n| {
            source
                .counter_interval(n)
                .max(source.gauge_interval(n))
                .max(source.histogram_interval(n))
        })
        .fold(source.interval(), f64::max);
    step_ns.saturating_mul(2).max((interval * 2e9) as u64)
}

/// The names of the metrics `expr`'s selectors read.
fn metric_names(expr: &Expr) -> Vec<String> {
    fn walk(expr: &Expr, names: &mut Vec<String>) {
        match expr {
            Expr::Aggregate(a) => walk(&a.expr, names),
            Expr::Unary(u) => walk(&u.expr, names),
            Expr::Binary(b) => {
                walk(&b.lhs, names);
                walk(&b.rhs, names);
            }
            Expr::Paren(p) => walk(&p.expr, names),
            Expr::Call(call) => {
                for arg in &call.args.args {
                    walk(arg, names);
                }
            }
            Expr::VectorSelector(sel) => names.extend(sel.name.clone()),
            Expr::MatrixSelector(sel) => names.extend(sel.vs.name.clone()),
            Expr::Subquery(s) => walk(&s.expr, names),
            Expr::NumberLiteral(_) | Expr::StringLiteral(_) | Expr::Extension(_) => {}
        }
    }
    let mut names = Vec::new();
    walk(expr, &mut names);
    names
}

/// The name of a histogram function other than `histogram_quantile`
/// called in `expr`, which a subquery does not evaluate.
fn histogram_call_besides_quantile(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Call(call) => {
            if call.func.name.starts_with("histogram_") && call.func.name != "histogram_quantile" {
                return Some(call.func.name);
            }
            call.args
                .args
                .iter()
                .find_map(|a| histogram_call_besides_quantile(a))
        }
        Expr::Aggregate(a) => histogram_call_besides_quantile(&a.expr),
        Expr::Unary(u) => histogram_call_besides_quantile(&u.expr),
        Expr::Binary(b) => histogram_call_besides_quantile(&b.lhs)
            .or_else(|| histogram_call_besides_quantile(&b.rhs)),
        Expr::Paren(p) => histogram_call_besides_quantile(&p.expr),
        Expr::Subquery(s) => histogram_call_besides_quantile(&s.expr),
        _ => None,
    }
}

/// How many joins (aggregations and operators between two series sets) are
/// nested in `expr`, at the deepest.
fn join_depth(expr: &Expr) -> u64 {
    match expr {
        Expr::Aggregate(a) => 1 + join_depth(&a.expr),
        Expr::Binary(b) => {
            let (l, r) = (join_depth(&b.lhs), join_depth(&b.rhs));
            fn scalar(e: &Expr) -> bool {
                match e {
                    Expr::NumberLiteral(_) => true,
                    Expr::Paren(p) => scalar(&p.expr),
                    _ => false,
                }
            }
            if scalar(&b.lhs) || scalar(&b.rhs) {
                l.max(r)
            } else {
                1 + l.max(r)
            }
        }
        Expr::Unary(u) => join_depth(&u.expr),
        Expr::Paren(p) => join_depth(&p.expr),
        // `scalar` and `absent` join their argument's series as an
        // aggregation does.
        Expr::Call(call) => {
            u64::from(matches!(call.func.name, "scalar" | "absent"))
                + call
                    .args
                    .args
                    .iter()
                    .map(|a| join_depth(a))
                    .max()
                    .unwrap_or(0)
        }
        Expr::Subquery(s) => join_depth(&s.expr),
        _ => 0,
    }
}

/// How far before the range a raw read starts, for points over `window_ns`:
/// twice the hold bound for each nested join, and the window. A series'
/// value at `t` in a join is its latest point, within the bound before `t`,
/// held for the gap from the point before it, which matters only within the
/// bound again: so a join's points from `t - 2L` need its operands' points
/// from `t - 4L`, and each join below adds `2L` more.
fn raw_read_back(ctx: &Ctx<'_>, window_ns: u64) -> u64 {
    ctx.raw_hold_ns
        .saturating_mul(2 * ctx.raw_depth)
        .saturating_add(window_ns)
}

/// How far before a `rate(name[range])` window's left edge a sample is
/// interpolated from, for a series that does not carry its table's
/// interval: two of `counter_interval`, which no series of the source
/// exceeds (`DataSource::counter_interval`). A window with no sample that
/// close before its left edge starts at the first sample after it
/// (`range_start`).
fn rate_reach(ctx: &Ctx<'_>, name: &str) -> u64 {
    crate::batch_rate::interval_reach(ctx.source.counter_interval(name))
}

/// The first sample after `after_ns` of each of `series` of counter `name`,
/// in its order, read from `source` within `span` (inclusive): what a grid
/// `rate`/`irate`/`increase` point between a series' last row at or before
/// a range's end and that end interpolates to, so that the point has the
/// value it has in a longer range.
///
/// A series is named by its `CounterStream::source` and its labels, as the
/// read that gave it named it: two series of one label set from two
/// children of a composed source (two unlabelled files of a
/// `MultiParquetSource`, two recordings of a `RecordingsSource`) each get
/// their own child's sample, and neither gets a series' that the query's
/// read did not give (one whose first row is after the range's end). Two of
/// `series` that share both get none, as a series with no later row.
///
/// The read is in windows ending 16, 32, 64, ... of the counter's interval
/// after `after_ns`, or after the start of `span` when that is later, each
/// starting after the last, until each of `series` has a sample or a
/// window reaches the span's end or the source's last row; a series with no row
/// before then has none. A series with no row in that part of the
/// span makes the read go to that bound. A window pulls one sample from the
/// stream of each series still without one. `SegmentedSource` opens a series'
/// segments in a window in order until one yields a row, skipping those whose
/// footer statistics say its column is null throughout; a source using the
/// default `counter_streams` reads every row of the matched series in the
/// window.
fn next_samples<'l>(
    source: &dyn DataSource,
    name: &str,
    filter: &crate::labels::Labels,
    (lo, hi): (u64, u64),
    after_ns: u64,
    series: impl ExactSizeIterator<Item = (u64, &'l crate::labels::Labels)>,
) -> Vec<Option<crate::types::CounterSample>> {
    let mut found: Vec<Option<crate::types::CounterSample>> = Vec::new();
    found.resize_with(series.len(), || None);
    let Some((after, until)) = next_bounds(source, (lo, hi), after_ns) else {
        return found;
    };
    // `None`: a source that gives two series one label set and one
    // `CounterStream::source`, which cannot be told apart.
    let mut want: std::collections::HashMap<(u64, &crate::labels::Labels), Option<usize>> =
        std::collections::HashMap::with_capacity(series.len());
    for (i, key) in series.enumerate() {
        want.entry(key)
            .and_modify(|at| *at = None)
            .or_insert(Some(i));
    }
    let mut left = want.values().flatten().count();
    let mut from = after + 1;
    let mut width = ((source.counter_interval(name) * 1e9) as u64)
        .max(1)
        .saturating_mul(16);
    while from <= until && left > 0 {
        let to = after.saturating_add(width).min(until);
        if let Some(streams) = source.counter_streams(name, filter, from, to) {
            for mut stream in streams {
                let Some(&Some(i)) = want.get(&(stream.source, &stream.labels)) else {
                    continue;
                };
                if found[i].is_none() {
                    found[i] = stream.samples.next();
                    left -= usize::from(found[i].is_some());
                }
            }
        }
        if to >= until {
            break;
        }
        from = to + 1;
        width = width.saturating_mul(2);
    }
    found
}

/// The bounds [`next_samples`] reads between: rows after the first and at
/// or before the second. `None` when no row can be there, which is the case
/// for a range that ends at or after the source's last row.
fn next_bounds(source: &dyn DataSource, (lo, hi): (u64, u64), after_ns: u64) -> Option<(u64, u64)> {
    let after = after_ns.max(lo.saturating_sub(1));
    let until = source.time_range().map_or(0, |(_, last)| last.min(hi));
    (after < until).then_some((after, until))
}

/// [`next_samples`] for a scan's series, in its order, as `grid_rates`
/// takes them.
fn next_for_scan(
    scan: &crate::scan::CounterScan<'_>,
    source: &dyn DataSource,
    name: &str,
    filter: &crate::labels::Labels,
    span: (u64, u64),
    after_ns: u64,
) -> Vec<Option<crate::batch_rate::Sample>> {
    // Without this, a range that ends at the source's last row still hashes
    // every series' labels to find nothing.
    if next_bounds(source, span, after_ns).is_none() {
        return vec![None; scan.series.len()];
    }
    let series = scan.series.iter().map(|s| (s.source, &s.labels));
    next_samples(source, name, filter, span, after_ns, series)
        .into_iter()
        .map(|x| {
            x.map(|x| crate::batch_rate::Sample {
                ts: x.ts,
                value: x.value,
                window: x.window,
            })
        })
        .collect()
}

/// How far before a `rate(name[range])` point's time its read starts: the
/// `[range]`, the reach before it ([`rate_reach`]), and one reach more for
/// a point held past a series' last sample, whose window ends at that
/// sample, up to the series' typical spacing before the point.
fn rate_lookback(ctx: &Ctx<'_>, name: &str, range_ns: u64) -> u64 {
    range_ns.saturating_add(rate_reach(ctx, name).saturating_mul(2))
}

/// How far before the range's start a grid `irate(name[range])` reads:
/// [`rate_lookback`] over the span its first point is over (the step, a
/// reach to the row at or before the span's start, and a reach for a point
/// held past a series' last sample), or the `[range]` when that is further.
/// With explicit evaluation timestamps a point is over the gap from the
/// timestamp before it, so the span is from the last timestamp before the
/// range's start, when there is one, a timestamp falls in the range, and it
/// is further back than a step.
fn irate_lookback(ctx: &Ctx<'_>, name: &str, range_ns: u64) -> u64 {
    let before = ctx.eval_timestamps.as_deref().and_then(|ts| {
        let first = ts.partition_point(|t| *t < ctx.start_ns);
        ts.get(first).filter(|t| **t <= ctx.end_ns)?;
        first.checked_sub(1).map(|i| ctx.start_ns - ts[i])
    });
    let span = before.unwrap_or(0).max(ctx.step_ns);
    range_ns.max(rate_lookback(ctx, name, span))
}

/// In raw mode, `series` without the points before the range's start and
/// without timing points.
///
/// Raw producers emit a point at every sample they read, from before the
/// range, so that a join holds each point for the gap before it
/// (`Join::Latest`).
fn clip_raw<'a>(ctx: &Ctx<'_>, series: SeriesSet<'a>) -> SeriesSet<'a> {
    if !matches!(ctx.rate_mode, RateMode::Raw) {
        return series;
    }
    let start = ctx.start_ns;
    series
        .into_iter()
        .map(|ls| {
            LabeledSeries::new(
                ls.labels,
                ls.iter.filter(move |p| p.t >= start && !p.timing),
            )
        })
        .collect()
}

/// [`try_streaming`] in display form: each series is reduced per `display`
/// as it is collected (see `collect_to_display`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn try_streaming_display(
    source: &dyn DataSource,
    groups: Option<&SourceGroups>,
    expr: &Expr,
    start: f64,
    end: f64,
    step: f64,
    opts: &QueryOptions,
    display: &crate::DisplayOptions,
) -> Result<crate::DisplayResult, QueryError> {
    let ctx = make_ctx(source, groups, expr, start, end, step, opts);
    if let Some(result) = batch_display(&ctx, expr, start, end, step, display)? {
        return Ok(result);
    }
    let result = match build(&ctx, expr)? {
        Built::Series {
            series,
            metric_name,
            metric_name_for_error,
        } => {
            let collected = super::collect_to_display(
                clip_raw(&ctx, series),
                metric_name,
                start,
                end,
                step,
                display,
            );
            if collected.is_empty() {
                if let Some(name) = metric_name_for_error {
                    held_somewhere(source, &name)?;
                }
            }
            crate::DisplayResult::Series {
                result: collected,
                budget: display.budget as u32,
                notices: Vec::new(),
            }
        }
        Built::Materialized { result, name } => {
            if result.is_empty() {
                held_somewhere(source, &name)?;
            }
            crate::display::display_from_result(
                QueryResult::Matrix {
                    result,
                    notices: Vec::new(),
                },
                start,
                end,
                step,
                display,
            )
        }
        Built::Scalar(v) => crate::DisplayResult::Scalar {
            result: (start, v),
            notices: Vec::new(),
        },
        Built::ScalarAt(points) => crate::DisplayResult::Series {
            result: super::collect_to_display(
                clip_raw(&ctx, scalar_series(points)),
                None,
                start,
                end,
                step,
                display,
            ),
            budget: display.budget as u32,
            notices: Vec::new(),
        },
    };
    Ok(result)
}

#[derive(Clone)]
struct Ctx<'a> {
    source: &'a dyn DataSource,
    /// Where each series' first sample after the end is read
    /// ([`next_samples`]), and within what span; `None` for `source`, over
    /// all its rows.
    next_source: Option<(&'a dyn DataSource, (u64, u64))>,
    /// Where a grid `rate`, `irate` or `increase` notes each series it
    /// finds no sample after the end for: in the context a group's member
    /// is read in ([`per_source::MemberSeries::held`]), else `None`.
    ended: Option<&'a per_source::Ended>,
    /// Where `source`, one producer epoch of its source, meets the source's
    /// other epochs ([`CounterGridRate::within_epoch`]).
    epoch: per_source::EpochEdges,
    /// The process groups of more than one member among the sources, which
    /// each leaf reads per member and combines ([`per_source`]); `None` when
    /// there are none, and in the context a member is read in.
    groups: Option<&'a SourceGroups>,
    start_ns: u64,
    end_ns: u64,
    step_ns: u64,
    rate_mode: RateMode,
    /// Explicit evaluation timestamps; see [`QueryOptions::eval_timestamps`].
    eval_timestamps: Option<std::sync::Arc<[u64]>>,
    /// See [`QueryOptions::per_series_rates`].
    per_series_rates: bool,
    /// See [`DataSource::recording_label_keys`].
    recording_keys: Vec<String>,
    /// In raw mode, the longest a join holds a point ([`raw_hold`]).
    raw_hold_ns: u64,
    /// How many joins the query nests ([`join_depth`]).
    raw_depth: u64,
    /// An instant query ([`QueryOptions::instant`]): one result per series,
    /// which `sort` and `sort_desc` order.
    instant: bool,
    /// The query's own start and end in nanoseconds, which `@ start()` and
    /// `@ end()` name ([`Shift::at_ns`]): the start as asked, not snapped to
    /// the step, and the end without [`crate::promql::RANGE_SLACK_NS`]; in
    /// an instant query, both the time asked for. A subquery's or an
    /// offset's context keeps them.
    query_bounds_ns: (u64, u64),
    /// How a bare selector of a counter is read: refused, except inside
    /// the subquery of `rate`, `irate`, `increase` or `deriv`.
    counter_values: CounterValues,
    /// Whether the subquery of `rate`, `irate`, `increase` or `deriv` looks
    /// past its grid, for each series' next inner point
    /// ([`evaluate_with_lookahead`]) and a step past its last
    /// ([`InnerOver`]): not inside the evaluation that stands in for one
    /// whose look-ahead failed.
    look_ahead: bool,
    /// How far `end_ns` reaches past the end of what is asked, for a
    /// subquery's look-ahead and the step it evaluates past that, which do
    /// not count toward a nested subquery's [`MAX_SUBQUERY_POINTS`].
    ahead_ns: u64,
}

/// How a bare selector of a counter is read ([`Ctx::counter_values`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CounterValues {
    /// Refused: a counter is read through `rate` and its kin.
    Refused,
    /// Its values as read ([`build_unheld_counter`]), at the points between
    /// two rows that are joined ([`per_source::counter_series`]): inside
    /// the subquery of `deriv`, and the raw evaluation of the subquery of
    /// `rate`, `irate` or `increase`, which says where the inner expression
    /// has points.
    Unheld(CounterRead),
    /// Its own increase so far ([`build_adjusted_counter`]), with gaps, as
    /// for `Unheld`, adding nothing: the evaluation of the subquery of
    /// `rate`, `irate` or `increase` that gives the inner points' values.
    Adjusted(CounterRead),
}

/// How a subquery reads a bare counter inside it ([`CounterValues`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct CounterRead {
    /// The longest gap between two rows that are joined although a hole
    /// apart: the subquery's range rounded up to whole steps, plus a step
    /// for rows that come late ([`per_source::counter_series`]).
    join_ns: u64,
    /// The subquery's first inner point: conflicts are recorded from a row
    /// interval before it.
    first_ns: u64,
}

impl<'a> Ctx<'a> {
    /// This context over `source` alone, which forms no group.
    fn over<'s>(&self, source: &'s dyn DataSource) -> Ctx<'s> {
        Ctx {
            source,
            next_source: None,
            ended: None,
            epoch: per_source::EpochEdges::default(),
            groups: None,
            start_ns: self.start_ns,
            end_ns: self.end_ns,
            step_ns: self.step_ns,
            rate_mode: self.rate_mode,
            eval_timestamps: self.eval_timestamps.clone(),
            per_series_rates: self.per_series_rates,
            recording_keys: source.recording_label_keys(),
            raw_hold_ns: self.raw_hold_ns,
            raw_depth: self.raw_depth,
            instant: self.instant,
            query_bounds_ns: self.query_bounds_ns,
            counter_values: self.counter_values,
            look_ahead: self.look_ahead,
            ahead_ns: self.ahead_ns,
        }
    }

    /// Where each series' first sample after the end is read.
    fn next_from(&self) -> (&'a dyn DataSource, (u64, u64)) {
        self.next_source.unwrap_or((self.source, (0, u64::MAX)))
    }

    /// Apply the caller's explicit evaluation timestamps to a gauge producer,
    /// leaving its default placement alone when there are none.
    ///
    /// Every gauge producer goes through here, because a binary op joins its
    /// sides on timestamp: if one producer moved to the explicit points and
    /// another stayed on the grid, the two would stop intersecting and the
    /// query would return empty rather than wrong.
    fn place<P: AtPoints>(&self, producer: P) -> P {
        match &self.eval_timestamps {
            Some(points) => producer.at_points(points.clone()),
            None => producer,
        }
    }
}

/// `rate`/`irate`/`increase` of a matrix selector on the grid, computed by the source in
/// one pass when it can (see [`crate::batch_rate`]). `None` for any other
/// expression, for raw mode or explicit evaluation timestamps, and for a
/// source that does not compute it: the caller then builds the per-series
/// path.
fn batch_rates<'a>(
    ctx: &Ctx<'a>,
    call: &parser::Call,
    group: Option<(AggOp, GroupBy<'_>)>,
) -> Option<(SeriesSet<'a>, String)> {
    let (name, filter, request) = grid_request(ctx, call, group, None)?;
    let crate::batch_rate::GridRates::Points(results) =
        scan_rates(ctx, call, name, &filter, request)?
    else {
        return None;
    };
    #[cfg(any(test, feature = "fixtures"))]
    BATCH_RATES.with(|n| n.set(n.get() + 1));
    let series = results
        .into_iter()
        .map(|(labels, points)| LabeledSeries::new(labels, points.into_iter()))
        .collect();
    Some((series, name.to_string()))
}

/// `request` computed over the source's scan of `name`; over process groups,
/// over every recording's scan at once, each group's members combined per
/// point (`batch_rate::UnionPlan`). `None` where a scan is not available:
/// the caller then evaluates the query per series, or per member.
fn scan_rates(
    ctx: &Ctx<'_>,
    call: &parser::Call,
    name: &str,
    filter: &crate::labels::Labels,
    request: crate::batch_rate::GridRateRequest<'_>,
) -> Option<crate::batch_rate::GridRates> {
    let Some(groups) = ctx.groups else {
        let scan = ctx
            .source
            .counter_scan(name, filter, request.data_start, request.end_ns)?;
        let (from, span) = ctx.next_from();
        let next = next_for_scan(&scan, from, name, filter, span, request.end_ns);
        if let Some(ended) = ctx.ended {
            for (s, next) in scan.series.iter().zip(&next) {
                if next.is_none() {
                    ended.note(&s.labels);
                }
            }
        }
        return crate::batch_rate::grid_rates(scan, &request, next);
    };
    // An increase over a group of several members sums its members' parts
    // of the window (`group_increase`), which the union of the scan does
    // not.
    if call.func.name == "increase"
        && groups
            .parts
            .iter()
            .any(|p| matches!(p, per_source::Part::Group(m) if m.len() > 1))
    {
        return None;
    }
    let range = matches!(call.func.name, "rate" | "increase");
    let range_ns = match call.args.args.first().map(|a| &**a) {
        Some(Expr::MatrixSelector(sel)) => crate::time::duration_nanos(sel.range),
        _ => return None,
    };
    // What a part's read starts at: as `grid_request` computes it over that
    // part alone.
    let data_start = |source: &dyn DataSource| -> u64 {
        let reach = crate::batch_rate::interval_reach(source.counter_interval(name));
        let lookback = if range {
            range_ns.saturating_add(reach.saturating_mul(2))
        } else {
            range_ns.max(ctx.step_ns.saturating_add(reach.saturating_mul(2)))
        };
        ctx.start_ns.saturating_sub(lookback)
    };
    let holds = |source: &dyn DataSource| source.counter_names().iter().any(|n| n == name);
    let mut scans = Vec::new();
    // Per scanned series, its first sample after the end (`next_samples`).
    let mut next = Vec::new();
    let mut unit = Vec::new();
    let mut units: Vec<crate::batch_rate::UnionUnit> = Vec::new();
    let mut series = Vec::new();
    for part in &groups.parts {
        match part {
            per_source::Part::Single(source) => {
                if !holds(source.as_ref()) {
                    continue;
                }
                let from = data_start(source.as_ref());
                let mut scan = source.counter_scan(name, filter, from, request.end_ns)?;
                next.extend(next_for_scan(
                    &scan,
                    source.as_ref(),
                    name,
                    filter,
                    (0, u64::MAX),
                    request.end_ns,
                ));
                let interval = source.counter_interval(name);
                for s in &mut scan.series {
                    s.interval.get_or_insert(interval);
                    unit.push(units.len());
                    units.push(crate::batch_rate::UnionUnit {
                        labels: s.labels.clone(),
                        combine: false,
                    });
                    series.push(crate::batch_rate::UnionMember {
                        data_start: from,
                        rows: (0, u64::MAX),
                        interval_ns: (interval * 1e9) as u64,
                        rank: 0,
                        before: Vec::new(),
                        after: Vec::new(),
                        source: None,
                        epoch: per_source::EpochEdges::default(),
                    });
                }
                scans.push(scan);
            }
            per_source::Part::Group(members) => {
                let mut ranked: Vec<(u64, &per_source::Member)> = members
                    .iter()
                    .filter(|m| holds(m.source.as_ref()))
                    .map(|m| ((m.source.counter_interval(name) * 1e9) as u64, m))
                    .collect();
                ranked.sort_by(|(ia, a), (ib, b)| {
                    ia.cmp(ib).then_with(|| a.cmp_ties(b)).then(a.lo.cmp(&b.lo))
                });
                // Each group series' unit, by labels.
                let mut unit_of: std::collections::HashMap<crate::labels::Labels, usize> =
                    std::collections::HashMap::new();
                for (rank, (interval_ns, m)) in ranked.into_iter().enumerate() {
                    let from = data_start(m.source.as_ref());
                    // A member clipped to `[m.lo, m.hi]` (one producer
                    // epoch, a scope's span, or both) scans only the segments
                    // its rows can be in; the batch path drops the scan's
                    // rows outside the span (`UnionMember::rows`). When all
                    // its rows lie outside the read, `.max(scan_from)` keeps
                    // the range from inverting: the member scans one instant
                    // and contributes no rows.
                    let scan_from = from.max(m.lo);
                    let scan_to = request.end_ns.min(m.hi).max(scan_from);
                    let mut scan = m.raw.counter_scan(name, filter, scan_from, scan_to)?;
                    // The member's first row after the end, within its span.
                    next.extend(next_for_scan(
                        &scan,
                        m.raw.as_ref(),
                        name,
                        filter,
                        (m.lo, m.hi),
                        request.end_ns,
                    ));
                    let interval = m.source.counter_interval(name);
                    let labels: Vec<crate::labels::Labels> =
                        scan.series.iter().map(|s| s.labels.clone()).collect();
                    let tap = Tap::new(m.raw.clone(), m.lo, m.hi);
                    let epoch = m.epoch_edges(members);
                    let (mut before, mut after) =
                        tap.context_rows(true, name, filter, (from, request.end_ns), &labels);
                    for s in &mut scan.series {
                        s.interval.get_or_insert(interval);
                        let u = *unit_of.entry(s.labels.clone()).or_insert_with(|| {
                            units.push(crate::batch_rate::UnionUnit {
                                labels: s.labels.clone(),
                                combine: true,
                            });
                            units.len() - 1
                        });
                        unit.push(u);
                        series.push(crate::batch_rate::UnionMember {
                            data_start: from,
                            rows: (m.lo, m.hi),
                            interval_ns,
                            rank,
                            before: before.remove(&s.labels).unwrap_or_default(),
                            after: after.remove(&s.labels).unwrap_or_default(),
                            source: Some((
                                m.source_name(),
                                if m.first_ns == u64::MAX {
                                    0
                                } else {
                                    m.first_ns
                                },
                            )),
                            epoch,
                        });
                    }
                    scans.push(scan);
                }
            }
        }
    }
    if scans.is_empty() {
        return None;
    }
    let plan = crate::batch_rate::UnionPlan {
        unit,
        units,
        series,
        window: if range {
            crate::batch_rate::UnionWindow::Range(range_ns)
        } else {
            crate::batch_rate::UnionWindow::Step(ctx.step_ns)
        },
        conflicts: Some((std::sync::Arc::clone(&groups.conflicts), name.to_string())),
    };
    let request = crate::batch_rate::GridRateRequest {
        union: Some(&plan),
        ..request
    };
    crate::batch_rate::grid_rates(metriken_storage::scan::interleave(scans), &request, next)
}

/// The metric, filter and request for a batch `rate`/`irate`/`increase` of `call`, or
/// `None` where the batch path does not apply; see [`batch_rates`].
fn grid_request<'c, 'g>(
    ctx: &Ctx<'_>,
    call: &'c parser::Call,
    group: Option<(AggOp, GroupBy<'g>)>,
    display: Option<&'g crate::batch_rate::GridDisplay>,
) -> Option<(
    &'c str,
    crate::labels::Labels,
    crate::batch_rate::GridRateRequest<'g>,
)> {
    if ctx.per_series_rates
        || ctx.eval_timestamps.is_some()
        || !matches!(ctx.rate_mode, RateMode::Grid)
        || ctx.step_ns == 0
    {
        return None;
    }
    if !matches!(call.func.name, "rate" | "irate" | "increase") || call.args.args.len() != 1 {
        return None;
    }
    let Expr::MatrixSelector(sel) = &*call.args.args[0] else {
        return None;
    };
    if sel.vs.offset.is_some() || sel.vs.at.is_some() {
        return None;
    }
    let name = sel.vs.name.as_deref()?;
    // A scan reads the series its filter matches; the per-series path
    // applies the branches of a selector with `or`.
    let selection = Selection::new(Some(name), &sel.vs.matchers);
    if selection.has_branches() {
        return None;
    }
    let filter = selection.filter;
    let range_ns = crate::time::duration_nanos(sel.range);
    // `rate` and `increase` are over their `[range]`; `irate` over one step.
    let range = matches!(call.func.name, "rate" | "increase");
    let (lookback, span_ns) = if range {
        (rate_lookback(ctx, name, range_ns), range_ns)
    } else {
        (irate_lookback(ctx, name, range_ns), ctx.step_ns)
    };
    let request = crate::batch_rate::GridRateRequest {
        data_start: ctx.start_ns.saturating_sub(lookback),
        start_ns: ctx.start_ns,
        end_ns: ctx.end_ns,
        step_ns: ctx.step_ns,
        span_ns,
        range,
        increase: call.func.name == "increase",
        reach_ns: rate_reach(ctx, name),
        group,
        display,
        union: None,
    };
    Some((name, filter, request))
}

#[cfg(test)]
thread_local! {
    /// Display queries [`batch_display`] answered on this thread.
    pub(crate) static BATCH_DISPLAYS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(any(test, feature = "fixtures"))]
thread_local! {
    /// Queries [`batch_rates`] answered on this thread.
    pub(crate) static BATCH_RATES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
thread_local! {
    /// Evaluations of a subquery's inner expression that holds no subquery
    /// ([`InnerOver::evaluate`]) on this thread.
    pub(crate) static INNERMOST_EVALUATIONS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    /// Evaluations [`evaluate_with_lookahead`] made again without the
    /// look-ahead, on this thread.
    pub(crate) static LOOK_AHEAD_FALLBACKS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    /// The most steps between the start and the end of a subquery's inner
    /// evaluation on this thread: the length of the longest inner grid
    /// built.
    pub(crate) static LONGEST_INNER_GRID: std::cell::Cell<u64> =
        const { std::cell::Cell::new(0) };
    /// The inner points past the last one a subquery's inner evaluation
    /// needs ([`InnerOver::evaluate`]) that it read, on this thread.
    pub(crate) static INNER_POINTS_PAST_GRID: std::cell::Cell<u64> =
        const { std::cell::Cell::new(0) };
    /// The grid points at which a bare counter selector inside a subquery
    /// was evaluated ([`build_unheld_counter`], [`build_adjusted_counter`]),
    /// on this thread.
    pub(crate) static BARE_COUNTER_POINTS: std::cell::Cell<u64> =
        const { std::cell::Cell::new(0) };
}

/// Records an inner evaluation from `start_ns` to `end_ns` at `step_ns`
/// in [`LONGEST_INNER_GRID`].
#[cfg(test)]
fn record_inner_grid(start_ns: u64, end_ns: u64, step_ns: u64) {
    let steps = end_ns.saturating_sub(start_ns) / step_ns.max(1);
    LONGEST_INNER_GRID.with(|n| n.set(n.get().max(steps)));
}

/// Whether `expr` holds a subquery.
#[cfg(test)]
fn holds_subquery(expr: &Expr) -> bool {
    match expr {
        Expr::Subquery(_) => true,
        Expr::Aggregate(a) => holds_subquery(&a.expr),
        Expr::Unary(u) => holds_subquery(&u.expr),
        Expr::Binary(b) => holds_subquery(&b.lhs) || holds_subquery(&b.rhs),
        Expr::Paren(p) => holds_subquery(&p.expr),
        Expr::Call(call) => call.args.args.iter().any(|a| holds_subquery(a)),
        _ => false,
    }
}

/// A display query computed by the source as it reads, holding one bucket
/// per series, or one accumulator per group and grid point for an
/// aggregate: `expr` must be `rate`/`irate` of a selector, or `sum`, `avg`,
/// `min`, `max` or `count` of one, optionally under scalar ops against
/// number literals. `None` for any other expression or where the batch path
/// does not apply; the caller then builds it and reduces each series as it
/// is collected.
fn batch_display(
    ctx: &Ctx<'_>,
    expr: &Expr,
    start: f64,
    end: f64,
    step: f64,
    display: &crate::DisplayOptions,
) -> Result<Option<crate::DisplayResult>, QueryError> {
    let mut ops = Vec::new();
    let mut e = expr;
    let call = loop {
        match e {
            Expr::Paren(p) => e = &p.expr,
            Expr::Binary(bin) if bin.modifier.is_none() => {
                // A comparison keeps or drops points, which the batched
                // display reduction does not.
                let Some(op) =
                    BinOp::from_token(&bin.op, false).filter(|op| !matches!(op, BinOp::Cmp { .. }))
                else {
                    return Ok(None);
                };
                match (&*bin.lhs, &*bin.rhs) {
                    (Expr::NumberLiteral(_), Expr::NumberLiteral(_)) => return Ok(None),
                    (Expr::NumberLiteral(n), other) => {
                        ops.push((op, n.val, true));
                        e = other;
                    }
                    (other, Expr::NumberLiteral(n)) => {
                        ops.push((op, n.val, false));
                        e = other;
                    }
                    _ => return Ok(None),
                }
            }
            Expr::Call(call) => break (call, None),
            Expr::Aggregate(agg) => {
                let op = match agg.op.to_string().as_str() {
                    "sum" => AggOp::Sum,
                    "avg" => AggOp::Avg,
                    "min" => AggOp::Min,
                    "max" => AggOp::Max,
                    "count" => AggOp::Count,
                    _ => return Ok(None),
                };
                let group_by: GroupBy<'_> = match &agg.modifier {
                    None => GroupBy::Include(&[]),
                    Some(parser::LabelModifier::Include(ls)) => {
                        GroupBy::Include(ls.labels.as_slice())
                    }
                    Some(parser::LabelModifier::Exclude(ls)) => {
                        GroupBy::Exclude(ls.labels.as_slice())
                    }
                };
                let mut inner: &Expr = &agg.expr;
                while let Expr::Paren(p) = inner {
                    inner = &p.expr;
                }
                let Expr::Call(call) = inner else {
                    return Ok(None);
                };
                break (call, Some((op, group_by)));
            }
            _ => return Ok(None),
        }
    };
    let (call, group) = call;
    ops.reverse();
    let scaled = !ops.is_empty();
    // As the per-series path names the result: `rate` keeps the metric's
    // name, an aggregation or a scalar op drops it.
    let named = !scaled && group.is_none();
    let grid_display = crate::batch_rate::GridDisplay {
        width: crate::display::bucket_width(start, end, step, display.budget),
        band: display.band,
        ops,
    };
    let Some((name, filter, request)) = grid_request(ctx, call, group, Some(&grid_display)) else {
        return Ok(None);
    };
    let Some(crate::batch_rate::GridRates::Display(results)) =
        scan_rates(ctx, call, name, &filter, request)
    else {
        return Ok(None);
    };
    let series: Vec<crate::DisplaySeries> = results
        .into_iter()
        .filter(|(_, r)| !r.is_empty())
        .map(|(labels, r)| {
            let mut metric: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();
            if named {
                metric.insert("__name__".to_string(), name.to_string());
            }
            for (k, v) in labels.inner {
                metric.insert(k, v);
            }
            r.finish(metric, step, display)
        })
        .collect();
    if series.is_empty() && !scaled {
        held_somewhere(ctx.source, name)?;
    }
    #[cfg(test)]
    BATCH_DISPLAYS.with(|n| n.set(n.get() + 1));
    Ok(Some(crate::DisplayResult::Series {
        result: series,
        budget: display.budget as u32,
        notices: Vec::new(),
    }))
}

/// `MetricNotFound` for a name the source holds as no kind at all. A
/// source whose read of a name it does not hold returns an empty set rather
/// than `None` reaches here with an empty result.
fn held_somewhere(source: &dyn DataSource, name: &str) -> Result<(), QueryError> {
    let held = source.counter_names().iter().any(|n| n == name)
        || source.gauge_names().iter().any(|n| n == name)
        || source.histogram_names().iter().any(|n| n == name)
        || source.gauge_histogram_names().iter().any(|n| n == name);
    if held {
        Ok(())
    } else {
        Err(QueryError::MetricNotFound(name.to_string()))
    }
}

/// One step of recursion.
///
/// * `Series` — lazy iterator chain plus `__name__` plumbing.
/// * `Scalar` — the AST `NumberLiteral` representation; usable on
///   either side of a binary op.
/// * `Materialized` — pre-collected `MatrixSample`s for shapes whose
///   streaming output doesn't fit `SeriesSet` cleanly (currently
///   only `histogram_quantile`, whose pipeline goes through the
///   hand-rolled per-tick loop in `streaming::histogram::quantiles`, and
///   the instant-vector functions and `label_join` over it). Its points are
///   at the histogram's row times, not on the query's grid.
enum Built<'a> {
    Series {
        series: SeriesSet<'a>,
        metric_name: Option<&'a str>,
        metric_name_for_error: Option<String>,
    },
    Scalar(f64),
    /// A scalar with a value of its own at each evaluation time (`scalar(v)`,
    /// `time()`), in time order, without timing points. In grid mode it has
    /// a point at every evaluation time ([`eval_times`]); in raw mode,
    /// `scalar()`'s points are at the times of the points it was computed
    /// from, and `time()`'s at the evaluation times.
    ScalarAt(Vec<Point>),
    Materialized {
        result: Vec<MatrixSample>,
        name: String,
    },
}

/// A materialized result's samples (`histogram_quantile`) as series: each
/// sample's points keep their times, values, bands and interpolated flags,
/// and its labels (the `quantile` label included) minus `__name__`. The
/// points are at the sample's own times (a histogram's row times), not on
/// the query's grid.
fn materialized_to_series<'a>(result: Vec<MatrixSample>) -> SeriesSet<'a> {
    result
        .into_iter()
        .map(|m| {
            let labels = crate::labels::Labels {
                inner: m
                    .metric
                    .into_iter()
                    .filter(|(k, _)| k != "__name__")
                    .collect(),
            };
            let points: Vec<Point> = m
                .values
                .iter()
                .enumerate()
                .map(|(i, &(t, v))| {
                    let mut p = Point::at(crate::time::nanos(t), v);
                    p.bounds = match &m.bands {
                        Some(bands) => bands.get(i).copied().flatten(),
                        None => m.intervals.as_ref().and_then(|iv| iv.get(i)).copied(),
                    };
                    p.interpolated = m
                        .interpolated
                        .as_ref()
                        .is_some_and(|f| f.get(i) == Some(&true));
                    p
                })
                .collect();
            LabeledSeries::new(labels, points.into_iter())
        })
        .collect()
}

/// `build`, with a materialized result converted by
/// [`materialized_to_series`]. The second value is the materialized result's
/// metric name: the caller applies its function to the series and passes the
/// output and that name to [`rematerialize`], whose [`Built::Materialized`]
/// keeps the off-grid points out of joins and aggregations and carries the
/// name the top level reports as not found when no source holds it.
fn build_as_series<'a, 'expr>(
    ctx: &Ctx<'a>,
    expr: &'expr Expr,
) -> Result<(Built<'a>, Option<String>), QueryError>
where
    'expr: 'a,
{
    Ok(match build(ctx, expr)? {
        Built::Materialized { result, name } => (
            Built::Series {
                series: materialized_to_series(result),
                metric_name: None,
                metric_name_for_error: Some(name.clone()),
            },
            Some(name),
        ),
        other => (other, None),
    })
}

/// `built` collected back into a [`Built::Materialized`] named `name`, when
/// [`build_as_series`] converted the argument it was computed from;
/// otherwise unchanged. The output has no `__name__`. A binary operator or an
/// aggregation over it is then refused, as over `histogram_quantile` itself.
/// An operator against a number, or arithmetic on numbers, still applies;
/// one against `time()` or `scalar(...)` is refused.
fn rematerialize(built: Built<'_>, name: Option<String>) -> Built<'_> {
    match (built, name) {
        (Built::Series { series, .. }, Some(name)) => Built::Materialized {
            result: collect_to_matrix(series, None),
            name,
        },
        (built, _) => built,
    }
}

fn build<'a, 'expr>(ctx: &Ctx<'a>, expr: &'expr Expr) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    match expr {
        Expr::Paren(p) => build(ctx, &p.expr),
        Expr::Aggregate(agg) => build_aggregate(ctx, agg),
        Expr::Call(call) => match range_arg(call) {
            Some(Expr::MatrixSelector(sel)) if Shift::of(&sel.vs).is_some() => {
                build_shifted(ctx, Leaf::Call(call), &sel.vs)
            }
            _ => build_call(ctx, call),
        },
        Expr::VectorSelector(sel) if Shift::of(sel).is_some() => {
            build_shifted(ctx, Leaf::Selector(sel), sel)
        }
        Expr::VectorSelector(sel) => build_vector_selector(ctx, sel),
        Expr::Binary(bin) => build_binary(ctx, bin),
        Expr::NumberLiteral(num) => Ok(Built::Scalar(num.val)),
        Expr::MatrixSelector(_) => Err(QueryError::Unsupported(
            "bare matrix selector cannot be evaluated; wrap in rate/irate/etc.".to_string(),
        )),
        Expr::Unary(u) => build_negate(ctx, &u.expr),
        other => Err(QueryError::Unsupported(format!(
            "expression shape not supported: {other:?}"
        ))),
    }
}

/// `-expr`: every value times -1, which flips a band exactly. As for the
/// arithmetic operators, a series loses its metric name; a
/// `histogram_quantile` result keeps it, as it does under `* -1`.
fn build_negate<'a, 'expr>(ctx: &Ctx<'a>, expr: &'expr Expr) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    let raw = matches!(ctx.rate_mode, RateMode::Raw);
    let op = BinOp::Mul;
    Ok(match build(ctx, expr)? {
        Built::Scalar(v) => Built::Scalar(-v),
        Built::ScalarAt(points) => {
            Built::ScalarAt(points.into_iter().map(|p| Point::at(p.t, -p.v)).collect())
        }
        Built::Series { series, .. } => Built::Series {
            series: matrix_scalar_op(series, op, -1.0, false, raw),
            metric_name: None,
            metric_name_for_error: None,
        },
        Built::Materialized { result, name } => Built::Materialized {
            result: scalar_op_matrix(result, op, -1.0, false),
            name,
        },
    })
}

fn build_aggregate<'a, 'expr>(
    ctx: &Ctx<'a>,
    agg: &'expr parser::AggregateExpr,
) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    let group_by: GroupBy<'_> = match &agg.modifier {
        None => GroupBy::Include(&[]),
        Some(parser::LabelModifier::Include(ls)) => GroupBy::Include(ls.labels.as_slice()),
        Some(parser::LabelModifier::Exclude(ls)) => GroupBy::Exclude(ls.labels.as_slice()),
    };

    let op_name = agg.op.to_string();
    let pick = match op_name.as_str() {
        "topk" => Some(Pick::Top),
        "bottomk" => Some(Pick::Bottom),
        _ => None,
    };
    if let Some(pick) = pick {
        return build_select_k(ctx, agg, &op_name, pick, group_by);
    }

    let op: Reducer = match op_name.as_str() {
        "sum" => AggOp::Sum.into(),
        "avg" => AggOp::Avg.into(),
        "min" => AggOp::Min.into(),
        "max" => AggOp::Max.into(),
        "count" => AggOp::Count.into(),
        "group" => Reducer::Group,
        "stddev" => Reducer::StdDev,
        "stdvar" => Reducer::StdVar,
        "quantile" => {
            Reducer::Quantile(number_param(ctx, agg.param.as_deref()).ok_or_else(|| {
                QueryError::Unsupported(
                    "quantile's φ must be a number, or arithmetic on numbers, as in \
                     quantile(0.5, ...)"
                        .to_string(),
                )
            })?)
        }
        "count_values" => return build_count_values(ctx, agg, group_by),
        other => {
            return Err(QueryError::Unsupported(format!(
                "aggregation operator not supported: {other}"
            )))
        }
    };

    let mut inner: &Expr = &agg.expr;
    while let Expr::Paren(p) = inner {
        inner = &p.expr;
    }
    // Over process groups the scan combines each group's members (S9)
    // before the aggregation (`scan_rates`).
    // The batch path computes sum, avg, min, max and count only.
    let batched = match (inner, op) {
        (Expr::Call(call), Reducer::Agg(op)) => batch_rates(ctx, call, Some((op, group_by))),
        _ => None,
    };
    if let Some((series, name)) = batched {
        return Ok(Built::Series {
            series,
            metric_name: None,
            metric_name_for_error: Some(name),
        });
    }

    let Built::Series {
        series: inner_series,
        metric_name_for_error,
        ..
    } = build(ctx, &agg.expr)?
    else {
        return Err(QueryError::Unsupported(
            "aggregation requires a series-typed inner expression".to_string(),
        ));
    };
    let series = aggregate(
        inner_series,
        op,
        group_by,
        Join::for_mode(ctx.rate_mode, ctx.raw_hold_ns),
    );
    Ok(Built::Series {
        series,
        metric_name: None,
        metric_name_for_error,
    })
}

/// `count_values("label", v)`: the number of series holding each value, per
/// group and step ([`count_values`]).
fn build_count_values<'a, 'expr>(
    ctx: &Ctx<'a>,
    agg: &'expr parser::AggregateExpr,
    group_by: GroupBy<'_>,
) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    let mut param = agg.param.as_deref();
    while let Some(Expr::Paren(p)) = param {
        param = Some(&p.expr);
    }
    let Some(Expr::StringLiteral(label)) = param else {
        return Err(QueryError::Unsupported(
            "count_values takes a string literal as its label name, as in \
             count_values(\"value\", ...)"
                .to_string(),
        ));
    };
    let label = label.val.as_str();
    let valid = label
        .chars()
        .enumerate()
        .all(|(i, c)| c == '_' || c.is_ascii_alphabetic() || (i > 0 && c.is_ascii_digit()));
    if label.is_empty() || !valid {
        return Err(QueryError::Unsupported(format!(
            "count_values: invalid label name {label:?}"
        )));
    }
    let Built::Series {
        series,
        metric_name_for_error,
        ..
    } = build(ctx, &agg.expr)?
    else {
        return Err(QueryError::Unsupported(
            "aggregation requires a series-typed inner expression".to_string(),
        ));
    };
    Ok(Built::Series {
        series: count_values(
            series,
            label,
            group_by,
            Join::for_mode(ctx.rate_mode, ctx.raw_hold_ns),
        ),
        metric_name: None,
        metric_name_for_error,
    })
}

/// `topk(k, v)` or `bottomk(k, v)`: the `k` series of each group with the
/// largest or smallest value, chosen at each step ([`select_k`]). The output
/// series keep their labels and the inner expression's `__name__`.
fn build_select_k<'a, 'expr>(
    ctx: &Ctx<'a>,
    agg: &'expr parser::AggregateExpr,
    op_name: &str,
    pick: Pick,
    group_by: GroupBy<'_>,
) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    let k = number_param(ctx, agg.param.as_deref()).ok_or_else(|| {
        QueryError::Unsupported(format!(
            "{op_name}'s k must be a number, or arithmetic on numbers, as in \
             {op_name}(5, ...)"
        ))
    })?;
    if k.is_nan() {
        return Err(QueryError::Unsupported(format!("{op_name}'s k is NaN")));
    }
    // As Prometheus converts it: truncated toward zero, and below 1 selects
    // nothing. The cast saturates, so a k past `usize::MAX` keeps every
    // series.
    let k = if k < 1.0 { 0 } else { k as usize };
    match build(ctx, &agg.expr)? {
        Built::Series {
            series,
            metric_name,
            metric_name_for_error,
        } => Ok(Built::Series {
            series: select_k(
                series,
                k,
                pick,
                group_by,
                Join::for_mode(ctx.rate_mode, ctx.raw_hold_ns),
            ),
            metric_name,
            metric_name_for_error,
        }),
        _ => Err(QueryError::Unsupported(format!(
            "{op_name} over this expression is not supported; its argument must be a \
             series-valued expression other than histogram_quantile"
        ))),
    }
}

/// The value of an aggregation's parameter when it is a number literal or
/// arithmetic on number literals (`5`, `-1`, `2 * 3`); `None` for any other
/// expression, such as `scalar(v)`.
fn number_param(ctx: &Ctx<'_>, param: Option<&Expr>) -> Option<f64> {
    fn literal(expr: &Expr) -> Option<f64> {
        match expr {
            Expr::NumberLiteral(n) => Some(n.val),
            Expr::Paren(p) => literal(&p.expr),
            Expr::Unary(u) => literal(&u.expr).map(|v| -v),
            _ => None,
        }
    }
    fn only_literals(expr: &Expr) -> bool {
        match expr {
            Expr::NumberLiteral(_) => true,
            Expr::Paren(p) => only_literals(&p.expr),
            Expr::Unary(u) => only_literals(&u.expr),
            Expr::Binary(b) => only_literals(&b.lhs) && only_literals(&b.rhs),
            _ => false,
        }
    }
    let param = param?;
    if let Some(v) = literal(param) {
        return Some(v);
    }
    if !only_literals(param) {
        return None;
    }
    match build(ctx, param) {
        Ok(Built::Scalar(v)) => Some(v),
        _ => None,
    }
}

/// `and`, `or` and `unless` between two series sets; see [`matrix_set_op`].
/// The result carries the left side's metric name, except under `or` when
/// the two sides' names differ (one may be none), where it carries none.
/// Under `or` a left and a right series with the same labels are one series.
fn build_set_op<'a, 'expr>(
    ctx: &Ctx<'a>,
    bin: &'expr parser::BinaryExpr,
    op: SetOp,
) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    let spec = match bin.modifier.as_ref().and_then(|m| m.matching.as_ref()) {
        None => MatchSpec::Default,
        Some(parser::LabelModifier::Include(ls)) => MatchSpec::Include(ls.labels.as_slice()),
        Some(parser::LabelModifier::Exclude(ls)) => MatchSpec::Exclude(ls.labels.as_slice()),
    };
    let lhs = build(ctx, &bin.lhs)?;
    let rhs = build(ctx, &bin.rhs)?;
    match (lhs, rhs) {
        (
            Built::Series {
                series: left,
                metric_name: left_name,
                ..
            },
            Built::Series {
                series: right,
                metric_name: right_name,
                ..
            },
        ) => Ok(Built::Series {
            series: matrix_set_op(
                left,
                right,
                op,
                spec,
                Join::for_mode(ctx.rate_mode, ctx.raw_hold_ns),
            ),
            metric_name: match op {
                SetOp::Or if left_name != right_name => None,
                _ => left_name,
            },
            metric_name_for_error: None,
        }),
        (Built::Scalar(_) | Built::ScalarAt(_), _) | (_, Built::Scalar(_) | Built::ScalarAt(_)) => {
            Err(QueryError::Unsupported(
                "set operator not allowed in binary scalar expression".to_string(),
            ))
        }
        _ => Err(QueryError::Unsupported(
            "set operator against a histogram_quantile result not supported".to_string(),
        )),
    }
}

fn build_binary<'a, 'expr>(
    ctx: &Ctx<'a>,
    bin: &'expr parser::BinaryExpr,
) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    if let Some(set_op) = SetOp::from_token(&bin.op) {
        return build_set_op(ctx, bin, set_op);
    }
    let return_bool = bin.modifier.as_ref().is_some_and(|m| m.return_bool);
    let Some(op) = BinOp::from_token(&bin.op, return_bool) else {
        return Err(QueryError::Unsupported(format!(
            "binary operator not supported: {}",
            bin.op
        )));
    };

    let grouped = match bin.modifier.as_ref().map(|m| &m.card) {
        None | Some(parser::VectorMatchCardinality::OneToOne) => None,
        Some(parser::VectorMatchCardinality::ManyToOne(include)) => {
            Some((OneSide::Right, include.labels.as_slice()))
        }
        Some(parser::VectorMatchCardinality::OneToMany(include)) => {
            Some((OneSide::Left, include.labels.as_slice()))
        }
        // The parser gives this only to `and`, `or` and `unless`, which
        // `build_set_op` took above.
        Some(parser::VectorMatchCardinality::ManyToMany) => {
            return Err(QueryError::Unsupported(
                "many-to-many matching (and, or, unless) not supported".to_string(),
            ));
        }
    };

    let spec = match bin.modifier.as_ref().and_then(|m| m.matching.as_ref()) {
        None => MatchSpec::Default,
        Some(parser::LabelModifier::Include(ls)) => MatchSpec::Include(ls.labels.as_slice()),
        Some(parser::LabelModifier::Exclude(ls)) => MatchSpec::Exclude(ls.labels.as_slice()),
    };

    let lhs = build(ctx, &bin.lhs)?;
    let rhs = build(ctx, &bin.rhs)?;

    // A comparison without `bool` passes the vector operand's points on
    // unchanged, so they keep its metric name (Prometheus keeps the name
    // through a comparison too); every other operator gives a value of its
    // own, without one. Between vectors the name is the many side's under
    // `group_right`, as the labels are, and the left side's otherwise.
    let keep_name = |name: Option<&'a str>| if op.is_filter() { name } else { None };
    let raw = matches!(ctx.rate_mode, RateMode::Raw);
    match (lhs, rhs) {
        (
            Built::Series {
                series,
                metric_name,
                ..
            },
            Built::Scalar(s),
        ) => Ok(Built::Series {
            series: matrix_scalar_op(series, op, s, false, raw),
            metric_name: keep_name(metric_name),
            metric_name_for_error: None,
        }),
        (
            Built::Scalar(s),
            Built::Series {
                series,
                metric_name,
                ..
            },
        ) => Ok(Built::Series {
            series: matrix_scalar_op(series, op, s, true, raw),
            metric_name: keep_name(metric_name),
            metric_name_for_error: None,
        }),
        (
            Built::Series {
                series: left_series,
                metric_name: left_name,
                ..
            },
            Built::Series {
                series: right_series,
                metric_name: right_name,
                ..
            },
        ) => Ok(Built::Series {
            series: match grouped {
                None => matrix_matrix_op(
                    left_series,
                    right_series,
                    op,
                    spec,
                    &ctx.recording_keys,
                    Join::for_mode(ctx.rate_mode, ctx.raw_hold_ns),
                    ctx.start_ns,
                )?,
                Some((one_side, include)) => matrix_grouped_op(
                    left_series,
                    right_series,
                    op,
                    spec,
                    one_side,
                    include,
                    Join::for_mode(ctx.rate_mode, ctx.raw_hold_ns),
                    ctx.start_ns,
                )?,
            },
            metric_name: keep_name(match grouped {
                Some((OneSide::Left, _)) => right_name,
                _ => left_name,
            }),
            metric_name_for_error: None,
        }),
        (Built::Scalar(a), Built::Scalar(b)) => Ok(Built::Scalar(scalar_apply(op, a, b))),
        (
            Built::Series {
                series,
                metric_name,
                ..
            },
            Built::ScalarAt(s),
        ) => Ok(Built::Series {
            series: series_scalar_at_op(ctx, series, op, s, false),
            metric_name: keep_name(metric_name),
            metric_name_for_error: None,
        }),
        (
            Built::ScalarAt(s),
            Built::Series {
                series,
                metric_name,
                ..
            },
        ) => Ok(Built::Series {
            series: series_scalar_at_op(ctx, series, op, s, true),
            metric_name: keep_name(metric_name),
            metric_name_for_error: None,
        }),
        (Built::ScalarAt(a), Built::Scalar(b)) => Ok(Built::ScalarAt(
            a.into_iter()
                .map(|p| Point::at(p.t, scalar_apply(op, p.v, b)))
                .collect(),
        )),
        (Built::Scalar(a), Built::ScalarAt(b)) => Ok(Built::ScalarAt(
            b.into_iter()
                .map(|p| Point::at(p.t, scalar_apply(op, a, p.v)))
                .collect(),
        )),
        // At the times either has, where both have a value.
        (Built::ScalarAt(a), Built::ScalarAt(b)) => {
            let mut times: Vec<u64> = a.iter().chain(&b).map(|p| p.t).collect();
            times.sort_unstable();
            times.dedup();
            let at = |points: &[Point], t| scalar_at(points, t, ctx.rate_mode, ctx.raw_hold_ns);
            Ok(Built::ScalarAt(
                times
                    .into_iter()
                    .filter_map(|t| Some(Point::at(t, scalar_apply(op, at(&a, t)?, at(&b, t)?))))
                    .collect(),
            ))
        }
        // A materialized histogram result (e.g. histogram_quantile) against a
        // scalar — the ns→s unit conversion the latency panels use. Scale the
        // values AND the bucket bands so the band survives. (Previously outright
        // unsupported, forcing an eager fallback with no bands.)
        (Built::Materialized { result, name }, Built::Scalar(s)) => Ok(Built::Materialized {
            result: scalar_op_matrix(result, op, s, false),
            name,
        }),
        (Built::Scalar(s), Built::Materialized { result, name }) => Ok(Built::Materialized {
            result: scalar_op_matrix(result, op, s, true),
            name,
        }),
        _ => Err(QueryError::Unsupported(
            "binary op against a histogram_quantile result not supported".to_string(),
        )),
    }
}

/// Apply a scalar op to each materialized `MatrixSample`'s values and their
/// uncertainty bands, keeping `values`, `intervals`, `bands` and
/// `interpolated` aligned point for point. An arithmetic op takes a band
/// through interval arithmetic against the scalar as exact `[scalar,
/// scalar]`, so a spanning-zero denominator under `scalar / value` gives no
/// band instead of a bogus narrow one, and drops a point on division by
/// zero. A comparison keeps or drops each point, or gives 1 or 0 with
/// `bool` (see [`binary`](super::binary)). A series left without points is
/// dropped.
fn scalar_op_matrix(
    mut result: Vec<crate::promql::MatrixSample>,
    op: BinOp,
    scalar: f64,
    scalar_first: bool,
) -> Vec<crate::promql::MatrixSample> {
    let sb = (scalar, scalar);
    let ordered = |x: super::Band| if scalar_first { (sb, x) } else { (x, sb) };
    for sample in &mut result {
        let n = sample.values.len();
        let band_at = |i: usize| -> Option<super::Band> {
            match &sample.bands {
                Some(bands) => bands.get(i).copied().flatten(),
                None => sample.intervals.as_ref().and_then(|iv| iv.get(i)).copied(),
            }
        };
        let interpolated_at = |i: usize| {
            sample
                .interpolated
                .as_ref()
                .is_some_and(|f| f.get(i) == Some(&true))
        };
        let mut values = Vec::with_capacity(n);
        let mut bands: Vec<Option<super::Band>> = Vec::with_capacity(n);
        let mut interpolated = Vec::with_capacity(n);
        for (i, &(t, v)) in sample.values.iter().enumerate() {
            let (l, r) = if scalar_first {
                (scalar, v)
            } else {
                (v, scalar)
            };
            let band = band_at(i);
            let out = match op {
                BinOp::Cmp { cmp, bool: false } => cmp.holds(l, r).then_some((v, band)),
                BinOp::Cmp { cmp, bool: true } => {
                    let holds = cmp.holds(l, r);
                    let band = band.map(|b| {
                        let (lb, rb) = ordered(b);
                        super::binary::compare_band(cmp, lb, rb, holds)
                    });
                    Some((f64::from(u8::from(holds)), band))
                }
                _ => op.apply(l, r).map(|nv| {
                    let band = band.and_then(|b| {
                        let (lb, rb) = ordered(b);
                        interval_binop(op, lb, rb)
                    });
                    (nv, band)
                }),
            };
            let Some((nv, band)) = out else { continue };
            values.push((t, nv));
            bands.push(band);
            interpolated.push(interpolated_at(i));
        }
        let any_band = bands.iter().any(Option::is_some);
        sample.intervals = (any_band && bands.iter().all(Option::is_some))
            .then(|| bands.iter().map(|b| b.unwrap()).collect());
        sample.bands = any_band.then_some(bands);
        sample.interpolated = interpolated.iter().any(|f| *f).then_some(interpolated);
        sample.values = values;
    }
    // A series the op left without points is not in the result, as a
    // streamed series without points is not.
    result.retain(|s| !s.values.is_empty());
    result
}

/// `label_replace(v, dst, replacement, src, regex)`: each series of `v`
/// whose `src` value (`""` where it has none) matches `regex`, anchored at
/// both ends, gets `dst` set to `replacement` with `$1` and `${name}`
/// expanded from the match, or removed where that expands to `""`. Other
/// series pass unchanged, and values and bands are untouched. Two series
/// left with one label set and points anywhere in the range are an error,
/// where Prometheus checks each step. The regex and the expansion are the
/// `regex` crate's: `.` does not match a newline, `\d` and `\w` are
/// Unicode classes, and `$01` is group 1. `dst` or `src` naming `__name__`
/// is not supported.
fn build_label_replace<'a, 'expr>(
    ctx: &Ctx<'a>,
    call: &'expr parser::Call,
) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    let args = &call.args.args;
    let string = |i: usize| match args.get(i).map(|a| &**a) {
        Some(Expr::StringLiteral(s)) => Ok(s.val.as_str()),
        _ => Err(QueryError::ParseError(format!(
            "label_replace takes a vector and four strings; argument {} is not a string",
            i + 1
        ))),
    };
    if args.len() != 5 {
        return Err(QueryError::ParseError(format!(
            "label_replace takes 5 arguments, not {}",
            args.len()
        )));
    }
    let (dst, replacement, src, pattern) = (string(1)?, string(2)?, string(3)?, string(4)?);
    let valid_name = |name: &str| {
        let mut chars = name.chars();
        chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    if !valid_name(dst) {
        return Err(QueryError::ParseError(format!(
            "label_replace: invalid destination label name {dst:?}"
        )));
    }
    if dst == "__name__" || src == "__name__" {
        return Err(QueryError::Unsupported(
            "label_replace reading or writing __name__ is not supported".to_string(),
        ));
    }
    let regex = regex::Regex::new(&format!("^(?:{pattern})$")).map_err(|e| {
        QueryError::ParseError(format!(
            "label_replace: invalid regular expression {pattern:?}: {e}"
        ))
    })?;
    let Built::Series {
        series,
        metric_name,
        metric_name_for_error,
    } = build(ctx, &args[0])?
    else {
        return Err(QueryError::Unsupported(
            "label_replace requires a series-typed first argument".to_string(),
        ));
    };
    let series = series
        .into_iter()
        .map(|mut ls| {
            let value = ls.labels.inner.get(src).map_or("", String::as_str);
            if let Some(captures) = regex.captures(value) {
                let mut expanded = String::new();
                captures.expand(replacement, &mut expanded);
                if expanded.is_empty() {
                    ls.labels.inner.remove(dst);
                } else {
                    ls.labels.inner.insert(dst.to_string(), expanded);
                }
            }
            ls
        })
        .collect();
    let hold = match Join::for_mode(ctx.rate_mode, ctx.raw_hold_ns) {
        Join::Latest(hold) => hold,
        Join::Exact => 0,
    };
    let series = match ctx.counter_values {
        CounterValues::Adjusted(_) => sum_same_labels(series),
        _ => distinct_label_sets(series, ctx.start_ns, hold).map_err(|labels| {
            QueryError::EvaluationError(format!(
                "label_replace: vector cannot contain metrics with the same labelset {}",
                braces(&labels.inner)
            ))
        })?,
    };
    Ok(Built::Series {
        series,
        metric_name,
        metric_name_for_error,
    })
}

/// A function of one instant vector, applied to the value of each point.
#[derive(Clone, Copy, Debug)]
enum InstantFn {
    Abs,
    Ceil,
    Floor,
    Sqrt,
    Exp,
    Ln,
    Log2,
    Log10,
    Sgn,
    Sin,
    Cos,
    Tan,
    Asin,
    Acos,
    Atan,
    Sinh,
    Cosh,
    Tanh,
    Asinh,
    Acosh,
    Atanh,
    /// `deg(v)`: radians to degrees.
    Deg,
    /// `rad(v)`: degrees to radians.
    Rad,
    /// `round(v, to_nearest)`; `to_nearest` is 1 when omitted.
    Round(f64),
    /// `clamp(v, min, max)`, also `clamp_min` (max infinite) and
    /// `clamp_max` (min negative infinite).
    Clamp(f64, f64),
    /// `timestamp(v)`.
    Timestamp,
    /// `day_of_week(v)` and the other date functions.
    Date(DateField),
    /// `sort(v)` (`true` descending for `sort_desc`).
    Sort {
        descending: bool,
    },
}

impl InstantFn {
    /// The function named `name`, with `round`'s and `clamp`'s scalar
    /// arguments at defaults that [`build_instant_fn`] replaces.
    fn of(name: &str) -> Option<Self> {
        Some(match name {
            "abs" => Self::Abs,
            "ceil" => Self::Ceil,
            "floor" => Self::Floor,
            "sqrt" => Self::Sqrt,
            "exp" => Self::Exp,
            "ln" => Self::Ln,
            "log2" => Self::Log2,
            "log10" => Self::Log10,
            "sgn" => Self::Sgn,
            "sin" => Self::Sin,
            "cos" => Self::Cos,
            "tan" => Self::Tan,
            "asin" => Self::Asin,
            "acos" => Self::Acos,
            "atan" => Self::Atan,
            "sinh" => Self::Sinh,
            "cosh" => Self::Cosh,
            "tanh" => Self::Tanh,
            "asinh" => Self::Asinh,
            "acosh" => Self::Acosh,
            "atanh" => Self::Atanh,
            "deg" => Self::Deg,
            "rad" => Self::Rad,
            "round" => Self::Round(1.0),
            "clamp" | "clamp_min" | "clamp_max" => Self::Clamp(f64::NEG_INFINITY, f64::INFINITY),
            "timestamp" => Self::Timestamp,
            "day_of_week" => Self::Date(DateField::DayOfWeek),
            "day_of_month" => Self::Date(DateField::DayOfMonth),
            "days_in_month" => Self::Date(DateField::DaysInMonth),
            "day_of_year" => Self::Date(DateField::DayOfYear),
            "hour" => Self::Date(DateField::Hour),
            "minute" => Self::Date(DateField::Minute),
            "month" => Self::Date(DateField::Month),
            "year" => Self::Date(DateField::Year),
            "sort" => Self::Sort { descending: false },
            "sort_desc" => Self::Sort { descending: true },
            _ => return None,
        })
    }

    /// The function of `v`. As Prometheus does: `round` is
    /// `floor(v * (1 / n) + 0.5) / (1 / n)` and `sgn` of NaN is NaN. `clamp`
    /// is NaN when `v`, `min` or `max` is NaN (Go's `math.Min` and
    /// `math.Max` return NaN, where Rust's `f64::min` and `max` return the
    /// other operand), else `v` limited to `[min, max]`.
    fn apply(self, v: f64) -> f64 {
        match self {
            Self::Abs => v.abs(),
            Self::Ceil => v.ceil(),
            Self::Floor => v.floor(),
            Self::Sqrt => v.sqrt(),
            Self::Exp => v.exp(),
            Self::Ln => v.ln(),
            Self::Log2 => v.log2(),
            Self::Log10 => v.log10(),
            Self::Sin => v.sin(),
            Self::Cos => v.cos(),
            Self::Tan => v.tan(),
            Self::Asin => v.asin(),
            Self::Acos => v.acos(),
            Self::Atan => v.atan(),
            Self::Sinh => v.sinh(),
            Self::Cosh => v.cosh(),
            Self::Tanh => v.tanh(),
            Self::Asinh => v.asinh(),
            Self::Acosh => v.acosh(),
            Self::Atanh => v.atanh(),
            Self::Deg => v * 180.0 / std::f64::consts::PI,
            Self::Rad => v * std::f64::consts::PI / 180.0,
            Self::Sgn => {
                if v < 0.0 {
                    -1.0
                } else if v > 0.0 {
                    1.0
                } else {
                    v
                }
            }
            Self::Round(to_nearest) => {
                let inverse = 1.0 / to_nearest;
                (v * inverse + 0.5).floor() / inverse
            }
            Self::Clamp(min, max) => {
                if v.is_nan() || min.is_nan() || max.is_nan() {
                    f64::NAN
                } else {
                    v.min(max).max(min)
                }
            }
            Self::Date(field) => field.of(v),
            Self::Timestamp | Self::Sort { .. } => v,
        }
    }
}

/// The UTC calendar field a date function (`hour`, `year`, ...) returns.
#[derive(Clone, Copy, Debug)]
enum DateField {
    DayOfWeek,
    DayOfMonth,
    DaysInMonth,
    DayOfYear,
    Hour,
    Minute,
    Month,
    Year,
}

impl DateField {
    /// The field of the Unix time `v`, in seconds. As Prometheus's
    /// `dateWrapper` does: `v` is floored to a whole second (so -0.5 is
    /// 1969-12-31 23:59:59) and converted to an integer. Go leaves that
    /// conversion of NaN and infinities to the platform; here NaN is 0
    /// (1970-01-01 00:00:00) and the infinities are clamped to ±2^55 seconds.
    fn of(self, v: f64) -> f64 {
        // `as` saturates and maps NaN to 0. Bound the day count so the
        // arithmetic below cannot overflow.
        let secs = (v.floor() as i64).clamp(-(1 << 55), 1 << 55);
        let days = secs.div_euclid(86_400);
        let rem = secs.rem_euclid(86_400);
        // Howard Hinnant's civil_from_days.
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097);
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = doy - (153 * mp + 2) / 5 + 1;
        let month = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = yoe + era * 400 + i64::from(month <= 2);
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let dim = match month {
            2 if leap => 29,
            2 => 28,
            4 | 6 | 9 | 11 => 30,
            _ => 31,
        };
        let r = match self {
            Self::DayOfWeek => (days + 4).rem_euclid(7),
            Self::DayOfMonth => day,
            Self::DaysInMonth => dim,
            Self::DayOfYear => {
                const CUM: [i64; 12] = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
                CUM[month as usize - 1] + day + i64::from(leap && month > 2)
            }
            Self::Hour => rem / 3600,
            Self::Minute => rem % 3600 / 60,
            Self::Month => month,
            Self::Year => year,
        };
        r as f64
    }
}

/// A function of one instant vector ([`InstantFn`]): the function of each
/// point's value, from a vector `v` of any shape (a selector, an
/// aggregation, `rate(..)`). The math and date functions and `timestamp` drop
/// the name, as Prometheus does, and do not keep bands or rate edges: a bound on
/// the argument is not one on the result. A point of a series that is
/// interpolated stays so; a timing point passes unchanged.
///
/// `round`'s `to_nearest`, and `clamp`'s bounds, are numbers or arithmetic
/// on numbers; `clamp` with `min > max` has no series, as in Prometheus.
///
/// `timestamp(v)` is the time of the sample behind each point, in seconds.
/// Over a bare selector in grid mode that is the sample's time, which can
/// precede the step; otherwise it is the point's own time, which is the
/// step's (the time of a sample, in raw mode). A selector read per process
/// group ([`SourceGroups`]) gives its samples' times as well. Over
/// `histogram_quantile` it is the time of the histogram row the quantile
/// came from (1008.0 for an instant query at 1008.5 over rows on whole
/// seconds).
///
/// Over `histogram_quantile` the result has no name and its points stay at
/// the histogram's row times; it is returned as a materialized value
/// ([`rematerialize`]), so a binary operator against a vector or an
/// aggregation over it is refused, as over `histogram_quantile` itself.
///
/// `sort` and `sort_desc` order the series of an instant query
/// ([`QueryOptions::instant`]) by their last value, ascending or
/// descending, NaN last (as is a series with no point), and equal values in
/// the order the argument gave them. The result keeps that order.
/// Prometheus ignores both in a range query, where each step would order
/// differently, and so does this: the argument is returned unchanged, with
/// its name, except over `histogram_quantile`, whose result has no name.
fn build_instant_fn<'a, 'expr>(
    ctx: &Ctx<'a>,
    call: &'expr parser::Call,
    mut f: InstantFn,
) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    let name = call.func.name;
    let args = &call.args.args;
    let number = |i: usize| {
        number_param(ctx, args.get(i).map(|a| &**a)).ok_or_else(|| {
            QueryError::Unsupported(format!(
                "{name} takes a number, or arithmetic on numbers, as argument {}",
                i + 1
            ))
        })
    };
    match name {
        "round" if args.len() == 2 => f = InstantFn::Round(number(1)?),
        "clamp" => f = InstantFn::Clamp(number(1)?, number(2)?),
        "clamp_min" => f = InstantFn::Clamp(number(1)?, f64::INFINITY),
        "clamp_max" => f = InstantFn::Clamp(f64::NEG_INFINITY, number(1)?),
        _ => {}
    }
    let arg: &Expr = {
        let mut a: &Expr = &args[0];
        while let Expr::Paren(p) = a {
            a = &p.expr;
        }
        a
    };
    let (built, materialized) = match (f, arg) {
        (InstantFn::Timestamp, Expr::VectorSelector(sel)) if Shift::of(sel).is_some() => {
            (build_shifted(ctx, Leaf::SampleTimes(sel), sel)?, None)
        }
        (InstantFn::Timestamp, Expr::VectorSelector(sel)) => {
            (build_vector_selector_with(ctx, sel, true)?, None)
        }
        _ => build_as_series(ctx, arg)?,
    };
    let Built::Series {
        series,
        metric_name,
        metric_name_for_error,
    } = built
    else {
        return Err(QueryError::Unsupported(format!(
            "{name} requires a series-typed vector argument"
        )));
    };
    Ok(rematerialize(
        apply_instant_fn(ctx, f, arg, series, metric_name, metric_name_for_error),
        materialized,
    ))
}

/// [`build_instant_fn`]'s function `f` applied to the series of its
/// argument `arg`.
fn apply_instant_fn<'a>(
    ctx: &Ctx<'a>,
    f: InstantFn,
    arg: &Expr,
    series: SeriesSet<'a>,
    metric_name: Option<&'a str>,
    metric_name_for_error: Option<String>,
) -> Built<'a> {
    if let InstantFn::Sort { descending } = f {
        if !ctx.instant {
            return Built::Series {
                series,
                metric_name,
                metric_name_for_error,
            };
        }
        let mut keyed: Vec<(f64, LabeledSeries<'a>)> = series
            .into_iter()
            .map(|ls| {
                let points: Vec<Point> = ls.iter.collect();
                let value = points
                    .iter()
                    .rev()
                    .find(|p| !p.timing)
                    .map_or(f64::NAN, |p| p.v);
                (value, LabeledSeries::new(ls.labels, points.into_iter()))
            })
            .collect();
        keyed.sort_by(|(a, _), (b, _)| match (a.is_nan(), b.is_nan()) {
            (true, true) => std::cmp::Ordering::Equal,
            (true, false) => std::cmp::Ordering::Greater,
            (false, true) => std::cmp::Ordering::Less,
            (false, false) if descending => b.partial_cmp(a).unwrap(),
            (false, false) => a.partial_cmp(b).unwrap(),
        });
        return Built::Series {
            series: keyed.into_iter().map(|(_, ls)| ls).collect(),
            metric_name,
            metric_name_for_error,
        };
    }
    if matches!(f, InstantFn::Clamp(min, max) if min > max) {
        return Built::Series {
            series: Vec::new(),
            metric_name: None,
            metric_name_for_error,
        };
    }
    // Over a selector, on one source or a group, the values are already the
    // samples' times; elsewhere the point's own time is the answer.
    let by_selector = matches!(arg, Expr::VectorSelector(_));
    let series = series
        .into_iter()
        .map(|ls| {
            let iter = ls.iter.map(move |mut p| {
                if p.timing {
                    return p;
                }
                p.v = match f {
                    InstantFn::Timestamp if by_selector => p.v,
                    InstantFn::Timestamp => crate::time::secs(p.t),
                    f => f.apply(p.v),
                };
                p.bounds = None;
                p.edges = None;
                p
            });
            LabeledSeries::new(ls.labels, iter)
        })
        .collect();
    Built::Series {
        series,
        metric_name: None,
        metric_name_for_error,
    }
}

/// `label_join(v, dst, separator, src...)`: each series of `v` gets `dst`
/// set to the values of the `src` labels (`""` for one it lacks) joined by
/// `separator`, or removed where that is `""`. With no `src` that is `""`.
/// Values, bands and the metric name are untouched, except over
/// `histogram_quantile`, whose result loses `__name__` and stays a
/// materialized value ([`rematerialize`]). Two series left with
/// one label set are an error, as for [`build_label_replace`], and `dst` or
/// a `src` naming `__name__` is not supported.
fn build_label_join<'a, 'expr>(
    ctx: &Ctx<'a>,
    call: &'expr parser::Call,
) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    let args = &call.args.args;
    if args.len() < 3 {
        return Err(QueryError::ParseError(format!(
            "label_join takes a vector, two strings and any label names; got {} arguments",
            args.len()
        )));
    }
    let strings: Vec<&str> = args[1..]
        .iter()
        .enumerate()
        .map(|(i, a)| match &**a {
            Expr::StringLiteral(s) => Ok(s.val.as_str()),
            _ => Err(QueryError::ParseError(format!(
                "label_join takes strings after the vector; argument {} is not a string",
                i + 2
            ))),
        })
        .collect::<Result<_, _>>()?;
    let (dst, separator, sources) = (strings[0], strings[1], &strings[2..]);
    let valid_name = |name: &str| {
        let mut chars = name.chars();
        chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    for name in sources.iter().chain([&dst]) {
        if !valid_name(name) {
            return Err(QueryError::ParseError(format!(
                "label_join: invalid label name {name:?}"
            )));
        }
    }
    if dst == "__name__" || sources.contains(&"__name__") {
        return Err(QueryError::Unsupported(
            "label_join reading or writing __name__ is not supported".to_string(),
        ));
    }
    let (
        Built::Series {
            series,
            metric_name,
            metric_name_for_error,
        },
        materialized,
    ) = build_as_series(ctx, &args[0])?
    else {
        return Err(QueryError::Unsupported(
            "label_join requires a series-typed first argument".to_string(),
        ));
    };
    let series = series
        .into_iter()
        .map(|mut ls| {
            let joined = sources
                .iter()
                .map(|src| ls.labels.inner.get(*src).map_or("", String::as_str))
                .collect::<Vec<_>>()
                .join(separator);
            if joined.is_empty() {
                ls.labels.inner.remove(dst);
            } else {
                ls.labels.inner.insert(dst.to_string(), joined);
            }
            ls
        })
        .collect();
    let hold = match Join::for_mode(ctx.rate_mode, ctx.raw_hold_ns) {
        Join::Latest(hold) => hold,
        Join::Exact => 0,
    };
    let series = match ctx.counter_values {
        CounterValues::Adjusted(_) => sum_same_labels(series),
        _ => distinct_label_sets(series, ctx.start_ns, hold).map_err(|labels| {
            QueryError::EvaluationError(format!(
                "label_join: vector cannot contain metrics with the same labelset {}",
                braces(&labels.inner)
            ))
        })?,
    };
    Ok(rematerialize(
        Built::Series {
            series,
            metric_name,
            metric_name_for_error,
        },
        materialized,
    ))
}

/// The most inner points one series of a subquery may have.
const MAX_SUBQUERY_POINTS: u64 = 100_000;

/// Refuses a subquery evaluated inside an enclosing subquery's look-ahead
/// ([`Ctx::ahead_ns`]) whose inner points per series, `points`, look-ahead
/// included, are more than twice [`MAX_SUBQUERY_POINTS`]. The look-ahead
/// does not count toward the cap, and near time 0 it can be far longer
/// than what is asked; the enclosing subquery then evaluates without it
/// ([`evaluate_with_lookahead`]), so this fails no query. Outside a
/// look-ahead it refuses nothing.
fn refuse_long_look_ahead(ctx: &Ctx<'_>, points: u64) -> Result<(), QueryError> {
    if ctx.ahead_ns > 0 && points > 2 * MAX_SUBQUERY_POINTS {
        return Err(QueryError::Unsupported(format!(
            "this subquery evaluates {points} points per series past the query's end, \
             more than twice {MAX_SUBQUERY_POINTS}"
        )));
    }
    Ok(())
}

/// A `*_over_time` function of a subquery `expr[range:step]`: `expr`
/// evaluated on the grid at the multiples of `step` from the first after
/// the range's start less `range` to its end, then aggregated at each of the
/// query's points over the inner points in `(t − range, t]`, as Prometheus
/// evaluates one. Without `step` it is the query's step (for an instant,
/// the source's interval, at least a second; Prometheus uses its
/// evaluation interval). A `histogram_quantile`'s points, one per row, are
/// taken onto the inner grid ([`on_grid`]), read from a lookback before it;
/// the other histogram functions are refused inside a subquery.
/// The points carry no band and no metric name (Prometheus keeps the name
/// for `last_over_time` of a subquery whose points carry one); one
/// aggregating an
/// interpolated inner point is interpolated. In raw mode the points are on
/// the grid too. A subquery with `offset` or `@`, of a scalar, or of more
/// than [`MAX_SUBQUERY_POINTS`] inner points per series is refused.
fn build_subquery_over_time<'a, 'expr>(
    ctx: &Ctx<'a>,
    call: &'expr parser::Call,
    sq: &'expr parser::SubqueryExpr,
) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    if sq.offset.is_some() || sq.at.is_some() {
        return Err(QueryError::Unsupported(
            "a subquery with offset or @ is not supported".to_string(),
        ));
    }
    let agg = over_time_agg(call)?;
    let range_ns = crate::time::duration_nanos(sq.range);
    let step_ns = sq
        .step
        .map(crate::time::duration_nanos)
        .filter(|s| *s > 0)
        .unwrap_or(if ctx.step_ns > 0 {
            ctx.step_ns
        } else {
            1_000_000_000
        });
    // The first multiple of the step after the first window's start.
    let inner_start = (ctx.start_ns.saturating_sub(range_ns) / step_ns)
        .saturating_add(1)
        .saturating_mul(step_ns);
    // An enclosing subquery's look-ahead does not count.
    let cap_end = ctx.end_ns.saturating_sub(ctx.ahead_ns);
    let per_series = (cap_end.saturating_sub(inner_start) / step_ns).saturating_add(1);
    if per_series > MAX_SUBQUERY_POINTS {
        return Err(QueryError::Unsupported(format!(
            "this subquery evaluates {per_series} points per series, more than \
             {MAX_SUBQUERY_POINTS}; use a larger subquery step or a shorter range"
        )));
    }
    refuse_long_look_ahead(
        ctx,
        (ctx.end_ns.saturating_sub(inner_start) / step_ns).saturating_add(1),
    )?;
    if let Some(name) = histogram_call_besides_quantile(&sq.expr) {
        return Err(QueryError::Unsupported(format!(
            "{name} is not evaluated inside a subquery; histogram_quantile is"
        )));
    }
    // The inner expression is read from a lookback before the grid's first
    // point (the range, at least a step, and at least the row interval of a
    // histogram it reads, in whole steps), so a histogram's row before it is
    // there to take onto the grid; the points before the grid are dropped.
    let histogram_ns = metric_names(&sq.expr)
        .iter()
        .map(|n| (ctx.source.histogram_interval(n).max(0.0) * 1e9) as u64)
        .max()
        .unwrap_or(0);
    let lookback = range_ns
        .max(step_ns)
        .max(histogram_ns)
        .div_ceil(step_ns)
        .saturating_mul(step_ns);
    let inner = Ctx {
        source: ctx.source,
        next_source: ctx.next_source,
        ended: None,
        epoch: ctx.epoch,
        groups: ctx.groups,
        start_ns: inner_start.saturating_sub(lookback),
        end_ns: ctx.end_ns,
        step_ns,
        rate_mode: RateMode::Grid,
        eval_timestamps: None,
        per_series_rates: ctx.per_series_rates,
        recording_keys: ctx.recording_keys.clone(),
        raw_hold_ns: 0,
        raw_depth: ctx.raw_depth,
        instant: false,
        query_bounds_ns: ctx.query_bounds_ns,
        counter_values: CounterValues::Refused,
        look_ahead: ctx.look_ahead,
        ahead_ns: ctx.ahead_ns,
    };
    /// One inner series: its labels, and its points' times, values and
    /// interpolated flags.
    type Inner = (crate::labels::Labels, Vec<u64>, Vec<f64>, Vec<bool>);
    #[cfg(test)]
    record_inner_grid(inner.start_ns, inner.end_ns, step_ns);
    let series: Vec<Inner> = if inner_start > ctx.end_ns {
        Vec::new()
    } else {
        match build(&inner, &sq.expr)? {
            Built::Series { series, .. } => series
                .into_iter()
                .map(|ls| {
                    let (mut ts, mut vs, mut fs) = (Vec::new(), Vec::new(), Vec::new());
                    for p in ls.iter.filter(|p| !p.timing && p.t >= inner_start) {
                        ts.push(p.t);
                        vs.push(p.v);
                        fs.push(p.interpolated);
                    }
                    (ls.labels, ts, vs, fs)
                })
                .collect(),
            Built::Materialized { result, name } => materialized_to_series(result)
                .into_iter()
                .map(|ls| {
                    let labels = ls.labels;
                    let rows: Vec<(u64, f64)> = ls.iter.map(|p| (p.t, p.v)).collect();
                    let lone = (ctx
                        .source
                        .histogram_interval(&name)
                        .max(ctx.source.interval())
                        .max(0.0)
                        * 1e9) as u64;
                    let (ts, vs) = on_grid(&rows, inner_start, ctx.end_ns, step_ns, lone);
                    let fs = vec![false; ts.len()];
                    (labels, ts, vs, fs)
                })
                .collect(),
            Built::Scalar(_) | Built::ScalarAt(_) => {
                return Err(QueryError::Unsupported(
                    "a subquery of a scalar is not supported".to_string(),
                ))
            }
        }
    };
    let out: SeriesSet<'a> = series
        .into_iter()
        .map(|(labels, timestamps, values, interpolated)| {
            // `(t − range, t]`: a window of `range` less a nanosecond, both
            // ends included.
            let producer = ctx.place(GaugeOverTime::new(
                timestamps,
                values,
                interpolated,
                ctx.start_ns,
                ctx.end_ns,
                ctx.step_ns,
                range_ns.saturating_sub(1),
                false,
                agg,
            ));
            LabeledSeries::new(labels, producer)
        })
        .collect();
    // A function of a subquery has no metric name; the plain functions
    // keep theirs, as `rate` does here.
    Ok(Built::Series {
        series: out,
        metric_name: None,
        metric_name_for_error: None,
    })
}

/// How the subquery of `rate`, `irate` or `increase` reads its inner
/// expression ([`classify`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum InnerKind {
    /// It reads no bare counter: its values as they are, a decrease a
    /// reset.
    Raw,
    /// It reads a bare counter, and only through the operations that add
    /// series: each counter read as its increase so far
    /// ([`CounterValues::Adjusted`]).
    Adjusted,
}

/// The error for an inner expression of `outer`'s subquery that reads a
/// counter through `what`.
fn refused_inner(outer: &str, what: &str) -> QueryError {
    QueryError::Unsupported(format!(
        "{outer} of a subquery reads a bare counter only through sum, + between two \
         such expressions (not below sum, label_replace or label_join), * or / by a \
         positive number, label_replace and label_join; \
         {what} of a counter is not supported there: apply {outer} to the counter \
         first, as in sum({outer}(c[1m]))"
    ))
}

/// Whether `expr` is a positive number, in parentheses or not.
fn positive_number(expr: &Expr) -> bool {
    match expr {
        Expr::Paren(p) => positive_number(&p.expr),
        Expr::NumberLiteral(n) => n.val > 0.0 && n.val.is_finite(),
        _ => false,
    }
}

/// How the subquery of `outer` (`rate`, `irate` or `increase`) reads
/// `expr`: [`InnerKind::Adjusted`] when it reads a bare counter of
/// `source`, which it may do only through a bare selector, `sum` (with `by`
/// or `without`), `+` between two such expressions with no matching
/// modifier and nothing above it that merges series (`sum`,
/// `label_replace`, `label_join`), `*` or `/` by a positive number
/// literal, `label_replace`, `label_join` and parentheses; any other way is
/// refused, as is a counter selector with `offset` or `@`. A function of a
/// range, or `rate`, `irate` or `increase` of a subquery, is evaluated on
/// its own and reads no bare counter here; any other function of a
/// subquery that reads one is refused.
fn classify(source: &dyn DataSource, expr: &Expr, outer: &str) -> Result<InnerKind, QueryError> {
    classify_below(source, expr, outer, false)
}

/// [`classify`], with `merged` saying whether an operation above `expr`
/// merges series (`sum`, `label_replace`, `label_join`).
fn classify_below(
    source: &dyn DataSource,
    expr: &Expr,
    outer: &str,
    merged: bool,
) -> Result<InnerKind, QueryError> {
    use InnerKind::{Adjusted, Raw};
    let kind = |e: &Expr| classify_below(source, e, outer, merged);
    let merging = |e: &Expr| classify_below(source, e, outer, true);
    Ok(match expr {
        Expr::Paren(p) => kind(&p.expr)?,
        Expr::VectorSelector(sel) => match sel.name.as_deref() {
            Some(name) if is_counter(source, name) => {
                refuse_counter_modifiers(sel)?;
                Adjusted
            }
            _ => Raw,
        },
        Expr::Aggregate(agg) => {
            let param = match &agg.param {
                Some(p) => kind(p)?,
                None => Raw,
            };
            match (merging(&agg.expr)?, param) {
                (Raw, Raw) => Raw,
                (Adjusted, Raw) if agg.op.to_string() == "sum" => Adjusted,
                _ => return Err(refused_inner(outer, &agg.op.to_string())),
            }
        }
        Expr::Binary(bin) => {
            let (l, r) = (kind(&bin.lhs)?, kind(&bin.rhs)?);
            if (l, r) == (Raw, Raw) {
                return Ok(Raw);
            }
            let op = bin.op.to_string();
            let what = match &bin.modifier {
                _ if SetOp::from_token(&bin.op).is_some() => op.clone(),
                Some(m) if m.return_bool => format!("{op} bool"),
                Some(m) if m.matching.is_some() => format!("{op} with on or ignoring"),
                Some(m) if !matches!(m.card, parser::VectorMatchCardinality::OneToOne) => {
                    format!("{op} with group_left or group_right")
                }
                _ => op.clone(),
            };
            let plain = what == op
                && bin
                    .modifier
                    .as_ref()
                    .is_none_or(|m| !m.return_bool && m.matching.is_none());
            if plain && op == "+" && (l, r) == (Adjusted, Adjusted) && merged {
                return Err(refused_sum_of_pair(outer));
            }
            let accepted = plain
                && match op.as_str() {
                    "+" => (l, r) == (Adjusted, Adjusted),
                    "*" => {
                        (l == Adjusted && positive_number(&bin.rhs))
                            || (r == Adjusted && positive_number(&bin.lhs))
                    }
                    "/" => l == Adjusted && positive_number(&bin.rhs),
                    _ => false,
                };
            if !accepted {
                return Err(refused_inner(outer, &what));
            }
            Adjusted
        }
        Expr::Unary(u) => match kind(&u.expr)? {
            Raw => Raw,
            Adjusted => return Err(refused_inner(outer, "negation")),
        },
        Expr::Call(call) => {
            if matches!(call.func.name, "label_replace" | "label_join") {
                return match call.args.args.first() {
                    Some(arg) => merging(arg),
                    None => Ok(Raw),
                };
            }
            if let Some(Expr::Subquery(sq)) = range_arg(call) {
                // `rate`, `irate` and `increase` of a subquery read its
                // counters as their own increase so far themselves.
                if matches!(call.func.name, "rate" | "irate" | "increase") {
                    return Ok(Raw);
                }
                if classify(source, &sq.expr, outer)? == Adjusted {
                    return Err(refused_inner(
                        outer,
                        &format!("{} of a subquery", call.func.name),
                    ));
                }
                return Ok(Raw);
            }
            for arg in &call.args.args {
                if kind(arg)? == Adjusted {
                    return Err(refused_inner(outer, call.func.name));
                }
            }
            Raw
        }
        Expr::Subquery(sq) => match kind(&sq.expr)? {
            Raw => Raw,
            Adjusted => return Err(refused_inner(outer, "a subquery")),
        },
        _ => Raw,
    })
}

/// The error for `+` between two expressions that read a bare counter
/// below an operation that merges series, inside the subquery of `outer`:
/// a series of the sum has a point only where both have one, which the
/// merge would not see.
fn refused_sum_of_pair(outer: &str) -> QueryError {
    QueryError::Unsupported(format!(
        "{outer} of a subquery does not read + between two counter expressions below sum, \
         label_replace or label_join: add the sums, as in {outer}((sum(a) + sum(b))[5m:15s]), \
         or apply {outer} to each counter first, as in sum({outer}(a[1m]) + {outer}(b[1m]))"
    ))
}

/// `rate`, `irate`, `increase` or `deriv` of a subquery `expr[range:step]`:
/// `expr` evaluated on the grid at the multiples of `step` from the first
/// after the range's start less `range` to the last at or before its end
/// (for `rate` and `increase`, from the last at or before a step before the
/// first to the first at or after the last), then the function applied at
/// each of the query's points to the inner points as a counter's samples.
/// Without `step` it is the query's step (for an instant, the source's
/// interval, at least a second).
///
/// Where `expr` has a point is where it has one with each bare counter in
/// it read as it is ([`CounterValues::Unheld`]). Under `deriv`, and under
/// the others when `expr` reads no bare counter, that is also its value.
/// Under `rate`, `irate` and `increase`, an `expr` that reads a bare counter
/// ([`classify`]) is evaluated a second time with each counter read as its
/// increase so far ([`CounterValues::Adjusted`]), over the grid and as far
/// as the series' next inner points past it, and each inner point takes
/// its value from there, so a sum of counters never drops when one stops
/// or restarts.
/// A function of those values reads only their differences, so where their
/// zero lies does not matter. A value below the inner point before it (a
/// float's rounding) is raised to it.
///
/// A series' data ends at an inner point with no next inner point within
/// the range, rounded up to whole steps, after it: a function gives a
/// point for less than a step past it and none after, until the next inner
/// point, from which the values resume as for a series starting there.
/// Each series' first inner point past the grid's end is looked for over
/// that span past it ([`evaluate_with_lookahead`]), so a shorter gap
/// spanning the query's end is not the end of the data. The raw evaluation
/// with the look-ahead runs a step past its last point, or the longest
/// interval of a counter it names when that is longer, and drops the
/// points there, so its last point is what it is in a longer one; the
/// adjusted evaluation, and the one that stands in for a failed
/// look-ahead, do not. Of the points there, only each series' first is
/// read ([`InnerOver::evaluate`]).
///
/// - `rate` and `increase` are what they are over a selector
///   ([`CounterGridRate`]): the values interpolated to `t − range` and `t`,
///   a decrease a reset, no extrapolation; a window starts at the first
///   point after `t − range` where there is none a step before it. For less
///   than a step past the last inner point of data that ends, a point holds
///   the value at that inner point.
/// - `irate` is the rate between the last two inner points in
///   `(t − range, t]`, a decrease a reset ([`ValuesIrate`]).
/// - `deriv` is the least-squares slope of the inner points in
///   `(t − range, t]` ([`GaugeDeriv`]), with no reset handling.
///
/// The points carry no band and no metric name; one whose value reads an
/// interpolated inner point is interpolated. A subquery with `offset` or
/// `@`, of a scalar, or of more than [`MAX_SUBQUERY_POINTS`] inner points
/// per series, or in its range alone, is refused; an enclosing subquery's
/// look-ahead does not count toward them.
fn build_subquery_counter<'a, 'expr>(
    ctx: &Ctx<'a>,
    call: &'expr parser::Call,
    sq: &'expr parser::SubqueryExpr,
) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    if sq.offset.is_some() || sq.at.is_some() {
        return Err(QueryError::Unsupported(
            "a subquery with offset or @ is not supported".to_string(),
        ));
    }
    let name = call.func.name;
    let kind = match name {
        "deriv" => InnerKind::Raw,
        _ => classify(ctx.source, &sq.expr, name)?,
    };
    let range_ns = crate::time::duration_nanos(sq.range);
    let step_ns = sq
        .step
        .map(crate::time::duration_nanos)
        .filter(|s| *s > 0)
        .unwrap_or(if ctx.step_ns > 0 {
            ctx.step_ns
        } else {
            1_000_000_000
        });
    // The first multiple of the step after the first window's start; for
    // `rate` and `increase`, the last at or before a step before it: a
    // window's left edge interpolates from the last inner point at or
    // before it, and a value held past the last inner point is over the
    // window ending at that point, up to a step before the query's start.
    let counter_rate = matches!(name, "rate" | "increase");
    let first_window = ctx.start_ns.saturating_sub(range_ns);
    let inner_start = if counter_rate {
        first_window.saturating_sub(step_ns) / step_ns
    } else {
        (first_window / step_ns).saturating_add(1)
    }
    .saturating_mul(step_ns);
    // The last multiple of the step at or before the query's end; for
    // `rate` and `increase`, the first at or after it, which a window's
    // right edge between two multiples interpolates to: the query's end as
    // asked, without [`crate::promql::RANGE_SLACK_NS`], so an end on a
    // multiple is not rounded up a whole step.
    let end_ns = match ctx.end_ns
        == ctx
            .query_bounds_ns
            .1
            .saturating_add(crate::promql::RANGE_SLACK_NS)
    {
        true if counter_rate => ctx.query_bounds_ns.1,
        _ => ctx.end_ns,
    };
    let inner_end_of = |end_ns: u64| {
        if counter_rate {
            end_ns.div_ceil(step_ns).saturating_mul(step_ns)
        } else {
            end_ns
        }
    };
    let inner_end = inner_end_of(end_ns);
    // The points counted toward the cap: not those of an enclosing
    // subquery's look-ahead, and at least those of one range, which this
    // subquery's own look-ahead may evaluate past its grid wherever the
    // query starts (an instant at time 0 has a grid of one point).
    let cap_end = inner_end_of(end_ns.saturating_sub(ctx.ahead_ns));
    let per_series = (cap_end.saturating_sub(inner_start) / step_ns)
        .saturating_add(1)
        .max((range_ns / step_ns).saturating_add(1));
    if per_series > MAX_SUBQUERY_POINTS {
        return Err(QueryError::Unsupported(format!(
            "this subquery evaluates {per_series} points per series, more than \
             {MAX_SUBQUERY_POINTS}; use a larger subquery step or a shorter range"
        )));
    }
    refuse_long_look_ahead(
        ctx,
        (inner_end.saturating_sub(inner_start) / step_ns).saturating_add(1),
    )?;
    if let Some(name) = histogram_call_besides_quantile(&sq.expr) {
        return Err(QueryError::Unsupported(format!(
            "{name} is not evaluated inside a subquery; histogram_quantile is"
        )));
    }
    // The inner expression is read from a lookback before the grid's first
    // point (the range, at least a step, and at least the row interval of a
    // histogram it reads, in whole steps); the points before the grid are
    // dropped.
    let names = metric_names(&sq.expr);
    let histogram_ns = names
        .iter()
        .map(|n| (ctx.source.histogram_interval(n).max(0.0) * 1e9) as u64)
        .max()
        .unwrap_or(0);
    let lookback = range_ns
        .max(step_ns)
        .max(histogram_ns)
        .div_ceil(step_ns)
        .saturating_mul(step_ns);
    // The longest gap between two inner points of a series that is not the
    // end of its data: the range, rounded up to whole steps.
    let gap_ns = range_ns.max(1).div_ceil(step_ns).saturating_mul(step_ns);
    let read = CounterRead {
        join_ns: gap_ns.saturating_add(step_ns),
        first_ns: inner_start,
    };
    let beyond = names
        .iter()
        .map(|n| (ctx.source.counter_interval(n).max(0.0) * 1e9) as u64)
        .fold(step_ns, u64::max)
        .div_ceil(step_ns)
        .saturating_mul(step_ns);
    let raw = InnerOver {
        expr: &sq.expr,
        lookback,
        step_ns,
        counter_values: CounterValues::Unheld(read),
        beyond,
        look_ahead: true,
        cap_end_ns: cap_end,
    };
    let (mut series, mut next) = if ctx.look_ahead {
        evaluate_with_lookahead(ctx, inner_end, step_ns, gap_ns, |to, look_ahead| {
            InnerOver { look_ahead, ..raw }.evaluate(ctx, (inner_start, to))
        })?
    } else {
        let raw = InnerOver {
            look_ahead: false,
            ..raw
        };
        let series = raw.evaluate(ctx, (inner_start, inner_end))?;
        let next = vec![None; series.len()];
        (series, next)
    };
    if kind == InnerKind::Adjusted && !series.is_empty() {
        let adjusted = InnerOver {
            counter_values: CounterValues::Adjusted(read),
            beyond: 0,
            ..raw
        };
        // To the last series' next point, when one has a next point past
        // the grid. The raw evaluation has read the same rows to the
        // query's end and no subquery is evaluated here, so what could
        // fail this has failed the query already: no fallback is needed.
        let to = next.iter().flatten().map(|n| n.0).fold(inner_end, u64::max);
        let values = adjusted.evaluate(ctx, (inner_start, to))?;
        adjust(&mut series, &mut next, values);
    }
    // `(t − range, t]`: a window of `range` less a nanosecond, both ends
    // included.
    let open_range = range_ns.saturating_sub(1);
    // Whether the explicit evaluation timestamps are in order, which lets a
    // stretch of a series between gaps be evaluated over its own span
    // ([`query_span`]).
    let sorted = ctx
        .eval_timestamps
        .as_ref()
        .is_some_and(|p| p.windows(2).all(|w| w[0] < w[1]));
    let out: SeriesSet<'a> = series
        .into_iter()
        .zip(next)
        .map(|((labels, timestamps, values, interpolated), next)| {
            // A next inner point further than `gap_ns` past the last is
            // after the end of the data.
            let next = next.filter(|n| {
                timestamps
                    .last()
                    .is_none_or(|last| n.0.saturating_sub(*last) <= gap_ns)
            });
            let producer: Box<dyn Iterator<Item = Point> + 'a> = match name {
                "irate" | "deriv" => {
                    // The stretches with no point: from a step past each
                    // inner point that ends its data to the next inner point.
                    let dead = dead_stretches(&timestamps, next.is_some(), step_ns, gap_ns);
                    let producer: Box<dyn Iterator<Item = Point> + 'a> = if name == "irate" {
                        Box::new(ctx.place(ValuesIrate::new(
                            timestamps,
                            values,
                            interpolated,
                            ctx.start_ns,
                            ctx.end_ns,
                            ctx.step_ns,
                            open_range,
                        )))
                    } else {
                        Box::new(
                            ctx.place(
                                GaugeDeriv::new(
                                    timestamps,
                                    values,
                                    ctx.start_ns,
                                    ctx.end_ns,
                                    ctx.step_ns,
                                    open_range,
                                    false,
                                )
                                .with_interpolated(interpolated),
                            ),
                        )
                    };
                    Box::new(producer.filter(move |p| !in_stretches(&dead, p.t)))
                }
                // `rate` and `increase`: each run of inner points between
                // two ends of the data is a counter of its own, which holds
                // its last value for less than a step past its last point;
                // the last run's right edge interpolates to the next inner
                // point, when there is one.
                _ => {
                    let increase = name == "increase";
                    let runs = runs(&timestamps, gap_ns);
                    let count = runs.len();
                    let mut out: Vec<Box<dyn Iterator<Item = Point> + 'a>> = Vec::new();
                    for (k, (i, j)) in runs.into_iter().enumerate() {
                        let mut ts = timestamps[i..j].to_vec();
                        let mut vs = values[i..j].to_vec();
                        let mut fs = interpolated[i..j].to_vec();
                        let last = timestamps[j - 1];
                        let hold_end = match (k + 1 == count, next) {
                            (true, Some((t, v, f))) => {
                                ts.push(t);
                                vs.push(v);
                                fs.push(f);
                                None
                            }
                            _ => Some(last.saturating_add(step_ns)),
                        };
                        // A run after the first starts at its first point.
                        let from = if k == 0 { 0 } else { timestamps[i] };
                        let to = hold_end.map_or(u64::MAX, |h| h - 1);
                        out.push(Box::new(subquery_rate(
                            ctx,
                            (ts, vs, fs),
                            (from, to),
                            (range_ns, step_ns),
                            (increase, sorted),
                            hold_end,
                        )));
                    }
                    Box::new(out.into_iter().flatten())
                }
            };
            LabeledSeries::new(labels, producer)
        })
        .collect();
    // A function of a subquery has no metric name.
    Ok(Built::Series {
        series: out,
        metric_name: None,
        metric_name_for_error: None,
    })
}

/// The inner points of `series` (and each one's first past the grid,
/// `next`) with their values taken from `values`, the inner expression's
/// points with each counter read as its increase so far, matched by labels
/// and time: a point with no match, or with an infinite value, is
/// dropped. A value below the one
/// before it is raised to it, so the rounding of a float sum is not read
/// as a reset; a point is interpolated where either evaluation's is.
fn adjust(series: &mut [InnerSeries], next: &mut [Option<InnerPoint>], values: Vec<InnerSeries>) {
    let by: std::collections::HashMap<_, _> = values
        .into_iter()
        .map(|(labels, ts, vs, fs)| (labels, (ts, vs, fs)))
        .collect();
    let at = |labels: &crate::labels::Labels, t: u64| -> Option<(f64, bool)> {
        let (ts, vs, fs) = by.get(labels)?;
        let i = ts.binary_search(&t).ok()?;
        // An infinite value (a factor that overflows) gives no point.
        vs[i].is_finite().then_some((vs[i], fs[i]))
    };
    for ((labels, ts, vs, fs), next) in series.iter_mut().zip(next.iter_mut()) {
        let (mut ts2, mut vs2, mut fs2) = (Vec::new(), Vec::new(), Vec::new());
        let mut floor = f64::NEG_INFINITY;
        for k in 0..ts.len() {
            if let Some((v, f)) = at(labels, ts[k]) {
                floor = floor.max(v);
                ts2.push(ts[k]);
                vs2.push(floor);
                fs2.push(fs[k] || f);
            }
        }
        *ts = ts2;
        *vs = vs2;
        *fs = fs2;
        *next = next.and_then(|(t, _, f)| at(labels, t).map(|(v, g)| (t, v.max(floor), f || g)));
    }
}

/// What a subquery's inner expression is evaluated with: the expression,
/// the lookback read before its first point, its step, how a bare counter
/// in it is read, and how far past its last point it is evaluated, its
/// points there dropped (a step, or the longest interval of a counter it
/// names when that is longer, in whole steps), so an evaluation's last
/// point is what it is in a longer one (each series' points are read up
/// to its first there, so a producer that makes its points as they are
/// read makes no more); whether a subquery nested in it
/// looks past its grid ([`Ctx::look_ahead`]); and the last of its points
/// that counts toward a nested subquery's [`MAX_SUBQUERY_POINTS`], those
/// after it being a look-ahead.
#[derive(Clone, Copy)]
struct InnerOver<'e> {
    expr: &'e Expr,
    lookback: u64,
    step_ns: u64,
    counter_values: CounterValues,
    beyond: u64,
    look_ahead: bool,
    cap_end_ns: u64,
}

impl InnerOver<'_> {
    /// The inner expression's points from `from` to `to`, read from the
    /// lookback before `from`.
    fn evaluate(
        &self,
        ctx: &Ctx<'_>,
        (from, to): (u64, u64),
    ) -> Result<Vec<InnerSeries>, QueryError> {
        if from > to {
            return Ok(Vec::new());
        }
        #[cfg(test)]
        if !holds_subquery(self.expr) {
            INNERMOST_EVALUATIONS.with(|n| n.set(n.get() + 1));
        }
        let end_ns = match self.look_ahead {
            true => to.saturating_add(self.beyond),
            false => to,
        };
        let inner = Ctx {
            source: ctx.source,
            next_source: ctx.next_source,
            ended: None,
            epoch: ctx.epoch,
            groups: ctx.groups,
            start_ns: from.saturating_sub(self.lookback),
            end_ns,
            step_ns: self.step_ns,
            rate_mode: RateMode::Grid,
            eval_timestamps: None,
            per_series_rates: ctx.per_series_rates,
            recording_keys: ctx.recording_keys.clone(),
            raw_hold_ns: 0,
            raw_depth: ctx.raw_depth,
            instant: false,
            query_bounds_ns: ctx.query_bounds_ns,
            counter_values: self.counter_values,
            look_ahead: self.look_ahead,
            // The look-ahead and the step past it ([`InnerOver::beyond`]).
            ahead_ns: end_ns.saturating_sub(self.cap_end_ns),
        };
        #[cfg(test)]
        record_inner_grid(inner.start_ns, inner.end_ns, self.step_ns);
        let points = match build(&inner, self.expr)? {
            Built::Series { series, .. } => series
                .into_iter()
                .filter_map(|ls| {
                    let (mut ts, mut vs, mut fs) = (Vec::new(), Vec::new(), Vec::new());
                    let mut past = false;
                    // The points past `to` are evaluated only so the
                    // points up to it are what they are in a longer
                    // evaluation: the first says the series has points
                    // there, and the rest are not read.
                    for p in ls.iter.filter(|p| !p.timing && p.t >= from) {
                        if p.t > to {
                            #[cfg(test)]
                            INNER_POINTS_PAST_GRID.with(|n| n.set(n.get() + 1));
                            past = true;
                            break;
                        }
                        ts.push(p.t);
                        vs.push(p.v);
                        fs.push(p.interpolated);
                    }
                    // A series with points only past `to` is not one of
                    // this evaluation's.
                    (!past || !ts.is_empty()).then_some((ls.labels, ts, vs, fs))
                })
                .collect(),
            Built::Materialized { result, name } => materialized_to_series(result)
                .into_iter()
                .map(|ls| {
                    let labels = ls.labels;
                    let rows: Vec<(u64, f64)> = ls.iter.map(|p| (p.t, p.v)).collect();
                    let lone = (ctx
                        .source
                        .histogram_interval(&name)
                        .max(ctx.source.interval())
                        .max(0.0)
                        * 1e9) as u64;
                    let first = from.div_ceil(self.step_ns).saturating_mul(self.step_ns);
                    let (ts, vs) = on_grid(&rows, first, to, self.step_ns, lone);
                    let fs = vec![false; ts.len()];
                    (labels, ts, vs, fs)
                })
                .collect(),
            Built::Scalar(_) | Built::ScalarAt(_) => {
                return Err(QueryError::Unsupported(
                    "a subquery of a scalar is not supported".to_string(),
                ))
            }
        };
        Ok(points)
    }
}

/// One inner point: its time, value and interpolated flag.
type InnerPoint = (u64, f64, bool);

/// One inner series of a subquery: its labels, and its points' times,
/// values and interpolated flags.
type InnerSeries = (crate::labels::Labels, Vec<u64>, Vec<f64>, Vec<bool>);

/// The inner points up to `after_ns`, with each series' first inner point
/// after it and within `span_ns` of the last multiple of `step_ns` at or
/// before it (`None` where it has none), as far as the selector's `rate`
/// reads a series' next sample ([`next_bounds`]).
///
/// `evaluate(to, look_ahead)` gives the inner expression's points from the
/// grid's first to `to`, with or without looking past `to` at this level
/// and each one below ([`Ctx::look_ahead`]). One evaluation reads to the
/// end of the look-ahead and is split at `after_ns`, so a subquery nested
/// inside costs one evaluation per level, not two. Where that evaluation
/// fails, the points up to `after_ns` are evaluated once more with no
/// look-ahead at any level, and no series has a next point: a look past
/// the query's end never fails a query, and a nest that fails costs
/// evaluations linear in its depth, not a power of two. An
/// error in that second evaluation is the query's.
fn evaluate_with_lookahead(
    ctx: &Ctx<'_>,
    after_ns: u64,
    step_ns: u64,
    span_ns: u64,
    evaluate: impl Fn(u64, bool) -> Result<Vec<InnerSeries>, QueryError>,
) -> Result<(Vec<InnerSeries>, Vec<Option<InnerPoint>>), QueryError> {
    let (source, span) = ctx.next_from();
    let window = next_bounds(source, span, after_ns)
        .map(|(_, until)| lookahead_window(after_ns, step_ns, span_ns, until))
        .filter(|(from, to)| from <= to);
    let to = window.map_or(after_ns, |(_, to)| to);
    let Ok(all) = evaluate(to, true) else {
        #[cfg(test)]
        LOOK_AHEAD_FALLBACKS.with(|n| n.set(n.get() + 1));
        let series = evaluate(after_ns, false)?;
        let next = vec![None; series.len()];
        return Ok((series, next));
    };
    let (mut series, mut next) = (Vec::with_capacity(all.len()), Vec::new());
    for (labels, mut ts, mut vs, mut fs) in all {
        let k = ts.partition_point(|t| *t <= after_ns);
        // A series with points only past `after_ns` is kept with none: it
        // gives no point.
        let ahead = ts.get(k).map(|t| (*t, vs[k], fs[k]));
        ts.truncate(k);
        vs.truncate(k);
        fs.truncate(k);
        series.push((labels, ts, vs, fs));
        next.push(ahead);
    }
    Ok((series, next))
}

/// The inner points the look-ahead evaluates, from the first multiple of
/// `step_ns` after `after_ns` to `span_ns` past the last at or before it,
/// or to `until`, the last row it may read, if that is earlier.
fn lookahead_window(after_ns: u64, step_ns: u64, span_ns: u64, until: u64) -> (u64, u64) {
    let last_step = after_ns / step_ns * step_ns;
    let from = last_step.saturating_add(step_ns);
    let to = last_step.saturating_add(span_ns).min(until);
    (from, to)
}

/// The runs of `timestamps` (start and end indices, the end exclusive)
/// between gaps longer than `gap_ns`, each the data of a counter that ends
/// at its last point.
fn runs(timestamps: &[u64], gap_ns: u64) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut start = 0;
    for i in 1..timestamps.len() {
        if timestamps[i] - timestamps[i - 1] > gap_ns {
            out.push((start, i));
            start = i;
        }
    }
    if start < timestamps.len() {
        out.push((start, timestamps.len()));
    }
    out
}

/// The stretches of time (from, to, both included) where a function of a
/// subquery gives no point: from a step past each inner point that ends
/// its series' data (one followed by a gap longer than `gap_ns`, or the
/// last, unless `next` says the data goes on) to before the next.
fn dead_stretches(timestamps: &[u64], next: bool, step_ns: u64, gap_ns: u64) -> Vec<(u64, u64)> {
    let mut out: Vec<(u64, u64)> = timestamps
        .windows(2)
        .filter(|w| w[1] - w[0] > gap_ns)
        .map(|w| (w[0].saturating_add(step_ns), w[1] - 1))
        .collect();
    if let (false, Some(last)) = (next, timestamps.last()) {
        out.push((last.saturating_add(step_ns), u64::MAX));
    }
    out
}

/// Whether `t` is in one of `stretches`, which are in order.
fn in_stretches(stretches: &[(u64, u64)], t: u64) -> bool {
    let k = stretches.partition_point(|s| s.1 < t);
    stretches.get(k).is_some_and(|s| s.0 <= t)
}

/// The query's points from `from` to `to` (both included), so a stretch of
/// a series between gaps is not evaluated over the whole query: the grid's first point at
/// or after `from` and its end or `to`, whichever is first (a start past the
/// end where there is none), and explicit timestamps those from `from` to
/// `to` when they are in order (`sorted`), else all of them, for the caller
/// to filter.
fn query_span(
    ctx: &Ctx<'_>,
    (from, to): (u64, u64),
    sorted: bool,
) -> (u64, u64, Option<std::sync::Arc<[u64]>>) {
    let step = ctx.step_ns;
    let (start_ns, end_ns) = match &ctx.eval_timestamps {
        None if step > 0 && from > ctx.start_ns => {
            let k = (from - ctx.start_ns).div_ceil(step);
            let start = ctx.start_ns.saturating_add(k.saturating_mul(step));
            (start, ctx.end_ns.min(to))
        }
        None => (ctx.start_ns, ctx.end_ns.min(to)),
        Some(_) => (ctx.start_ns, ctx.end_ns),
    };
    let points = ctx.eval_timestamps.as_ref().map(|points| {
        if sorted {
            let lo = points.partition_point(|t| *t < from);
            let hi = points.partition_point(|t| *t <= to);
            std::sync::Arc::from(&points[lo..hi.max(lo)])
        } else {
            points.clone()
        }
    });
    (start_ns, end_ns, points)
}

/// `rate` (or `increase`) of a subquery's inner points of one series
/// (times, values, interpolated flags) over `range_ns`, the points
/// `step_ns` apart: the selector's producer ([`CounterGridRate`]) over the
/// points as a float counter's samples with no acquisition windows, so no
/// band, each window starting where [`range_start`] says with a reach of
/// one step.
///
/// Only the query's points from `from` to `to` (both included) are given.
///
/// With `hold_end` (the series' data ends at its last inner point), a
/// point after the last inner point and before `hold_end`, a step past it,
/// holds the value at it, the rate over `[last − range, last]`; from
/// `hold_end` there is none. Without `hold_end`, the last point is the
/// series' first inner point past the grid's end; the right edge reads it
/// and no query point is after it. The selector's producer's own hold
/// past the last sample depends on the query's end, so it is not used.
///
/// A point is interpolated where an inner point its value reads is: one in
/// `[t − range, t]`, the last before `t − range` when it is within a step
/// (the left edge interpolates from it), and the first after `t` (the right
/// edge interpolates to it). A held point is interpolated where the point
/// at the last inner point is.
///
/// [`range_start`]: super::range_start
fn subquery_rate<'a>(
    ctx: &Ctx<'a>,
    (timestamps, values, interpolated): (Vec<u64>, Vec<f64>, Vec<bool>),
    (from, to): (u64, u64),
    (range_ns, step_ns): (u64, u64),
    (increase, sorted): (bool, bool),
    hold_end: Option<u64>,
) -> impl Iterator<Item = Point> + 'a {
    // The times of the interpolated inner points.
    let flagged: Vec<u64> = timestamps
        .iter()
        .zip(&interpolated)
        .filter(|(_, f)| **f)
        .map(|(t, _)| *t)
        .collect();
    let times = timestamps.clone();
    // Whether the value at `t` reads an interpolated inner point.
    let reads_flagged = move |t: u64| -> bool {
        let from = t.saturating_sub(range_ns);
        let i = times.partition_point(|s| *s <= from);
        let lo = match i.checked_sub(1).map(|k| times[k]) {
            Some(s) if from - s <= step_ns => s,
            _ => from,
        };
        let hi = times
            .get(times.partition_point(|s| *s < t))
            .copied()
            .unwrap_or(t);
        let k = flagged.partition_point(|f| *f < lo);
        flagged.get(k).is_some_and(|f| *f <= hi)
    };
    let last = timestamps.last().copied().unwrap_or(0);
    let producer = |timestamps: Vec<u64>, values: Vec<f64>, start_ns, end_ns, step| {
        let samples: super::rate::Samples<'a> =
            Box::new(timestamps.into_iter().zip(values).map(|(ts, v)| {
                crate::types::CounterSample {
                    ts,
                    value: crate::types::CounterValue::Float(v),
                    window: None,
                }
            }));
        let rate = CounterGridRate::from_stream(samples, false, start_ns, end_ns, step, range_ns)
            .over_range(step_ns);
        if increase {
            rate.over_increase()
        } else {
            rate
        }
    };
    // The value at the last inner point, held until `hold_end`.
    let held = hold_end
        .and_then(|_| {
            producer(timestamps.clone(), values.clone(), last, last, 1)
                .at_points(std::sync::Arc::from([last]))
                .next()
        })
        .map(|mut p| {
            p.interpolated |= reads_flagged(last);
            p
        });
    let hold_end = hold_end.unwrap_or(last);
    let in_hold = move |t: u64| t > last && t < hold_end;
    let query_step = ctx.step_ns;
    let (start_ns, end_ns, points) = query_span(ctx, (from, to), sorted);
    // The query's points in the hold, in the order the producer gives them.
    let hold_points: Vec<u64> = match (&held, &points) {
        (None, _) => Vec::new(),
        (Some(_), Some(points)) => {
            let mut out: Vec<u64> = Vec::new();
            for &t in points.iter() {
                if t >= start_ns && t <= end_ns && in_hold(t) && out.last().is_none_or(|p| *p < t) {
                    out.push(t);
                }
            }
            out
        }
        (Some(_), None) => {
            let mut out = Vec::new();
            let mut t = start_ns;
            while t <= end_ns && t < hold_end {
                if in_hold(t) {
                    out.push(t);
                }
                match t.checked_add(query_step) {
                    Some(next) if query_step > 0 => t = next,
                    _ => break,
                }
            }
            out
        }
    };
    let rate = producer(timestamps, values, start_ns, end_ns, query_step);
    let rate = match points {
        Some(points) => rate.at_points(points),
        None => rate,
    };
    let held = hold_points.into_iter().filter_map(move |t| {
        held.map(|mut p| {
            p.t = t;
            p
        })
    });
    rate.take_while(move |p| p.t <= last)
        .map(move |mut p| {
            p.interpolated |= reads_flagged(p.t);
            p
        })
        .chain(held)
        .filter(move |p| p.t >= from && p.t <= to)
}

/// `rows` (time, value), one per histogram row, taken onto the multiples of
/// `step_ns` from `start_ns` to `end_ns`: at each, the latest row at or
/// before it. The last row is held for less than its spacing from the row
/// before it, and a lone row for less than `lone_ns` (the histogram's row
/// interval).
fn on_grid(
    rows: &[(u64, f64)],
    start_ns: u64,
    end_ns: u64,
    step_ns: u64,
    lone_ns: u64,
) -> (Vec<u64>, Vec<f64>) {
    let (mut ts, mut vs) = (Vec::new(), Vec::new());
    if rows.is_empty() {
        return (ts, vs);
    }
    let mut g = start_ns;
    while g <= end_ns {
        let i = rows.partition_point(|r| r.0 <= g);
        if let Some(k) = i.checked_sub(1) {
            let spacing = match (rows.get(k + 1), k.checked_sub(1).map(|j| rows[j])) {
                (Some(next), _) => next.0 - rows[k].0,
                (None, Some(prev)) => rows[k].0 - prev.0,
                (None, None) => lone_ns,
            };
            if g - rows[k].0 < spacing.max(1) {
                ts.push(g);
                vs.push(rows[k].1);
            }
        }
        match g.checked_add(step_ns) {
            Some(next) => g = next,
            None => break,
        }
    }
    (ts, vs)
}

/// Whether `name` is a `*_over_time` function this engine evaluates.
fn is_over_time(name: &str) -> bool {
    name == "quantile_over_time" || OverTime::of(name).is_some()
}

/// The argument of `call` holding its range: the second of
/// `quantile_over_time`, whose first is the quantile, and the first of
/// every other function.
fn range_arg(call: &parser::Call) -> Option<&Expr> {
    let at = usize::from(call.func.name == "quantile_over_time");
    call.args.args.get(at).map(|a| &**a)
}

/// The aggregation of the `*_over_time` call `call`. A
/// `quantile_over_time`'s quantile must be a number.
fn over_time_agg(call: &parser::Call) -> Result<OverTime, QueryError> {
    if let Some(agg) = OverTime::of(call.func.name) {
        return Ok(agg);
    }
    let mut q = call.args.args.first().map(|a| &**a);
    while let Some(Expr::Paren(p)) = q {
        q = Some(&p.expr);
    }
    match q {
        Some(Expr::NumberLiteral(n)) => Ok(OverTime::Quantile(n.val)),
        _ => Err(QueryError::Unsupported(
            "quantile_over_time takes a number as its quantile".to_string(),
        )),
    }
}

fn build_call<'a, 'expr>(ctx: &Ctx<'a>, call: &'expr parser::Call) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    match call.func.name {
        "histogram_quantile" => return build_histogram_quantile(ctx, call),
        "scalar" => return build_scalar(ctx, call),
        "vector" => return build_vector(ctx, call),
        "absent" => return build_absent(ctx, call),
        "absent_over_time" => return build_absent_over_time(ctx, call),
        "pi" => {
            return Ok(Built::ScalarAt(
                eval_times(ctx)
                    .into_iter()
                    .map(|t| Point::at(t, std::f64::consts::PI))
                    .collect(),
            ))
        }
        "time" => {
            return Ok(Built::ScalarAt(
                eval_times(ctx)
                    .into_iter()
                    .map(|t| Point::at(t, crate::time::secs(t)))
                    .collect(),
            ))
        }
        _ => {}
    }
    if call.func.name == "label_replace" {
        return build_label_replace(ctx, call);
    }
    if call.func.name == "label_join" {
        return build_label_join(ctx, call);
    }
    if let (Some(InstantFn::Date(field)), true) =
        (InstantFn::of(call.func.name), call.args.args.is_empty())
    {
        // No argument is `f(vector(time()))`: one series, no labels, and the
        // field of the time each point is reported at.
        let points: Vec<Point> = eval_times(ctx)
            .into_iter()
            .map(|t| Point::at(t, field.of(crate::time::secs(t))))
            .collect();
        return Ok(Built::Series {
            series: vec![LabeledSeries::new(
                crate::labels::Labels::default(),
                points.into_iter(),
            )],
            metric_name: None,
            metric_name_for_error: None,
        });
    }
    if let Some(f) = InstantFn::of(call.func.name) {
        return build_instant_fn(ctx, call, f);
    }
    if let Some(Expr::Subquery(sq)) = range_arg(call) {
        if is_over_time(call.func.name) {
            return build_subquery_over_time(ctx, call, sq);
        }
        if matches!(call.func.name, "rate" | "irate" | "increase" | "deriv") {
            return build_subquery_counter(ctx, call, sq);
        }
        return Err(QueryError::Unsupported(format!(
            "function {} does not take a subquery; rate, irate, increase, deriv \
             and the *_over_time functions do",
            call.func.name
        )));
    }
    if let Some(groups) = ctx.groups {
        if matches!(
            call.func.name,
            "rate" | "irate" | "increase" | "idelta" | "deriv"
        ) || is_over_time(call.func.name)
            || is_range_fn(call.func.name)
        {
            return build_per_source(ctx, groups, Leaf::Call(call));
        }
    }
    if is_range_fn(call.func.name) {
        return build_range_fn(ctx, call, range_fn(call)?);
    }

    let Some(first) = range_arg(call) else {
        return Err(QueryError::Unsupported(format!(
            "function {} requires arguments",
            call.func.name
        )));
    };
    let Expr::MatrixSelector(sel) = first else {
        return Err(QueryError::Unsupported(format!(
            "function {} requires a matrix-selector argument",
            call.func.name
        )));
    };
    let metric_name = sel
        .vs
        .name
        .as_deref()
        .ok_or_else(|| QueryError::ParseError("Matrix selector missing name".to_string()))?;
    let selection = Selection::new(Some(metric_name), &sel.vs.matchers);
    let filter = &selection.filter;
    let range_ns = crate::time::duration_nanos(sel.range);
    // A windowed function's point at `t` reads `[t - range, t]`. Raw reads
    // as `raw_read_back` says.
    let data_start = match ctx.rate_mode {
        RateMode::Grid => ctx.start_ns.saturating_sub(range_ns),
        RateMode::Raw => ctx.start_ns.saturating_sub(raw_read_back(ctx, range_ns)),
    };

    match call.func.name {
        // `rate` is the rate over its `[range]` before each point and
        // `increase` the increase across it; `irate` ignores the `[range]`
        // and is the rate over one step, or between consecutive samples in
        // raw mode (see `RateMode`).
        "rate" | "irate" | "increase" => {
            let range = matches!(call.func.name, "rate" | "increase");
            let increase = call.func.name == "increase";
            if let Some((series, _)) = batch_rates(ctx, call, None) {
                return Ok(Built::Series {
                    series,
                    metric_name: Some(metric_name),
                    metric_name_for_error: Some(metric_name.to_string()),
                });
            }
            // A `rate` reads back its window (`rate_lookback`). An `irate`
            // on the grid reads back its step and two reaches, to bracket
            // the first interval's left edge (`irate_lookback`). Raw reads
            // as `raw_read_back` says: a raw `rate` over its window, a raw
            // `irate` over the pair, no further apart than four of its
            // interval (`max_gap`).
            let lookback = match (ctx.rate_mode, range) {
                (RateMode::Grid, true) => rate_lookback(ctx, metric_name, range_ns),
                (RateMode::Grid, false) => irate_lookback(ctx, metric_name, range_ns),
                (RateMode::Raw, true) => {
                    raw_read_back(ctx, rate_lookback(ctx, metric_name, range_ns))
                }
                (RateMode::Raw, false) => {
                    raw_read_back(ctx, rate_reach(ctx, metric_name).saturating_mul(2))
                }
            };
            let data_start = ctx.start_ns.saturating_sub(lookback);
            let Some(mut streams) =
                ctx.source
                    .counter_streams(metric_name, filter, data_start, ctx.end_ns)
            else {
                nothing_read(ctx.source, metric_name, MetricKind::Counter)?;
                return Ok(Built::Series {
                    series: Vec::new(),
                    metric_name: Some(metric_name),
                    metric_name_for_error: None,
                });
            };
            selection.retain(&mut streams, |s| &s.labels);
            // On the grid each series' stream ends with its first sample
            // after the range (`next_samples`); raw points are at samples, so
            // a raw read ends at the range's end.
            if ctx.rate_mode == RateMode::Grid {
                let (from, span) = ctx.next_from();
                let series = streams.iter().map(|s| (s.source, &s.labels));
                let next = next_samples(from, metric_name, filter, span, ctx.end_ns, series);
                for (stream, after) in streams.iter_mut().zip(next) {
                    if let (None, Some(ended)) = (&after, ctx.ended) {
                        ended.note(&stream.labels);
                    }
                    if let Some(after) = after {
                        let samples =
                            std::mem::replace(&mut stream.samples, Box::new(std::iter::empty()));
                        stream.samples = Box::new(samples.chain(std::iter::once(after)));
                    }
                }
            }
            // Each series is its producer over its own sample stream, pulled
            // by whatever consumes it: an aggregate holds one buffered point
            // per series and each producer one interval's worth of samples,
            // not every series' every sample. Collecting here used to be
            // most of a query's memory on a wide table.
            let default_reach = rate_reach(ctx, metric_name);
            let series: SeriesSet<'a> = streams
                .into_iter()
                .map(|stream| {
                    (
                        stream
                            .interval
                            .map_or(default_reach, crate::batch_rate::interval_reach),
                        stream,
                    )
                })
                .map(|(reach, stream)| match ctx.rate_mode {
                    RateMode::Grid => {
                        let rate = CounterGridRate::from_stream(
                            stream.samples,
                            stream.windowed,
                            ctx.start_ns,
                            ctx.end_ns,
                            ctx.step_ns,
                            if range { range_ns } else { ctx.step_ns },
                        );
                        let rate = if range { rate.over_range(reach) } else { rate };
                        let rate = if increase { rate.over_increase() } else { rate };
                        let rate = rate.within_epoch(ctx.epoch, reach);
                        // Explicit timestamps replace the grid, so a value
                        // lands on a slow source's real reading instead of
                        // being interpolated to a grid point that source
                        // never observed. An `irate`'s window is then the gap
                        // from the preceding timestamp.
                        match &ctx.eval_timestamps {
                            Some(points) => {
                                LabeledSeries::new(stream.labels, rate.at_points(points.clone()))
                            }
                            None => LabeledSeries::new(stream.labels, rate),
                        }
                    }
                    // A point at every sample read, from before the range;
                    // the result is cut at `start` (`clip_raw`).
                    RateMode::Raw if range => {
                        let rate = CounterGridRate::from_stream(
                            stream.samples,
                            stream.windowed,
                            ctx.start_ns,
                            ctx.end_ns,
                            ctx.step_ns,
                            range_ns,
                        )
                        .over_range(reach)
                        .at_samples();
                        let rate = if increase { rate.over_increase() } else { rate };
                        LabeledSeries::new(stream.labels, rate)
                    }
                    RateMode::Raw => LabeledSeries::new(
                        stream.labels,
                        // A pair spans up to four of the series' interval
                        // (two reaches): a missed tick or two with jitter.
                        CounterPairwiseRate::from_stream(stream.samples, ctx.end_ns)
                            .max_gap(reach.saturating_mul(2)),
                    ),
                })
                .collect();
            Ok(Built::Series {
                series,
                metric_name: Some(metric_name),
                metric_name_for_error: Some(metric_name.to_string()),
            })
        }
        name if is_over_time(name) => {
            let agg = over_time_agg(call)?;
            let Some(mut gauges) = ctx
                .source
                .gauges(metric_name, filter, data_start, ctx.end_ns)
            else {
                nothing_read(ctx.source, metric_name, MetricKind::Gauge)?;
                return Ok(Built::Series {
                    series: Vec::new(),
                    metric_name: Some(metric_name),
                    metric_name_for_error: None,
                });
            };
            selection.retain(&mut gauges.series, |g| &g.labels);
            let series: SeriesSet<'a> = gauges
                .series
                .into_iter()
                .map(|g| {
                    let values = GaugeOverTime::gauge_values(&g.values);
                    let producer = ctx.place(GaugeOverTime::new(
                        g.timestamps,
                        values,
                        Vec::new(),
                        ctx.start_ns,
                        ctx.end_ns,
                        ctx.step_ns,
                        range_ns,
                        matches!(ctx.rate_mode, RateMode::Raw),
                        agg,
                    ));
                    LabeledSeries::new(g.labels, producer)
                })
                .collect();
            Ok(Built::Series {
                series,
                metric_name: Some(metric_name),
                metric_name_for_error: Some(metric_name.to_string()),
            })
        }
        "idelta" => {
            let Some(mut gauges) = ctx
                .source
                .gauges(metric_name, filter, data_start, ctx.end_ns)
            else {
                nothing_read(ctx.source, metric_name, MetricKind::Gauge)?;
                return Ok(Built::Series {
                    series: Vec::new(),
                    metric_name: Some(metric_name),
                    metric_name_for_error: None,
                });
            };
            selection.retain(&mut gauges.series, |g| &g.labels);
            let series: SeriesSet<'a> = gauges
                .series
                .into_iter()
                .map(|g| {
                    let producer = ctx.place(GaugeIdelta::new(
                        g.timestamps,
                        g.values,
                        ctx.start_ns,
                        ctx.end_ns,
                        ctx.step_ns,
                        range_ns,
                        matches!(ctx.rate_mode, RateMode::Raw),
                    ));
                    LabeledSeries::new(g.labels, producer)
                })
                .collect();
            Ok(Built::Series {
                series,
                metric_name: Some(metric_name),
                metric_name_for_error: Some(metric_name.to_string()),
            })
        }
        "deriv" => {
            // The slope of the values in `[t - range, t]`: a gauge's, or a
            // counter's as read (no reset handling), as in PromQL.
            let Some(values) = gauge_or_counter_values(ctx, metric_name, &selection, data_start)?
            else {
                return Ok(Built::Series {
                    series: Vec::new(),
                    metric_name: Some(metric_name),
                    metric_name_for_error: None,
                });
            };
            let series: SeriesSet<'a> = values
                .into_iter()
                .map(|(labels, timestamps, values)| {
                    let producer = ctx.place(GaugeDeriv::new(
                        timestamps,
                        values,
                        ctx.start_ns,
                        ctx.end_ns,
                        ctx.step_ns,
                        range_ns,
                        matches!(ctx.rate_mode, RateMode::Raw),
                    ));
                    LabeledSeries::new(labels, producer)
                })
                .collect();
            Ok(Built::Series {
                series,
                metric_name: Some("deriv"),
                metric_name_for_error: Some(metric_name.to_string()),
            })
        }
        other => Err(QueryError::Unsupported(format!(
            "function not supported: {other}"
        ))),
    }
}

/// Each series of `metric_name` that `selection` selects, read from
/// `data_start` to the range's end as a gauge, or as a counter where the
/// source holds no gauge of that name: its labels, timestamps and values as
/// read (no reset handling). `None` where nothing matched and the source
/// holds the name as a gauge or a counter; an error where it holds neither.
#[allow(clippy::type_complexity)]
fn gauge_or_counter_values(
    ctx: &Ctx<'_>,
    metric_name: &str,
    selection: &Selection,
    data_start: u64,
) -> Result<Option<Vec<(crate::labels::Labels, Vec<u64>, Vec<f64>)>>, QueryError> {
    let filter = &selection.filter;
    let mut values: Vec<(crate::labels::Labels, Vec<u64>, Vec<f64>)> = if let Some(gauges) = ctx
        .source
        .gauges(metric_name, filter, data_start, ctx.end_ns)
    {
        gauges
            .series
            .into_iter()
            .map(|g| (g.labels, g.timestamps, g.values.to_f64()))
            .collect()
    } else if let Some(counters) = ctx
        .source
        .counters(metric_name, filter, data_start, ctx.end_ns)
    {
        counters
            .series
            .into_iter()
            .map(|c| (c.labels, c.timestamps, c.values.to_f64()))
            .collect()
    } else {
        // Nothing matched: empty, unless the source holds the name as
        // neither a gauge nor a counter.
        let kind = if ctx.source.counter_names().iter().any(|n| n == metric_name) {
            MetricKind::Counter
        } else {
            MetricKind::Gauge
        };
        nothing_read(ctx.source, metric_name, kind)?;
        return Ok(None);
    };
    selection.retain(&mut values, |(labels, _, _)| labels);
    Ok(Some(values))
}

/// Whether `name` is a range function that reads a source's rows across
/// its producer epochs ([`per_source::join_epochs`]): one that reads a
/// window's values as they are, so a restart's drop is in the windows that
/// span it, as it is in Prometheus. Not `rate`, `irate` or `increase`, for
/// which a restart is a counter reset.
fn joins_epochs(name: &str) -> bool {
    matches!(name, "deriv" | "idelta") || is_over_time(name) || is_range_fn(name)
}

/// Whether `name` is a function [`build_range_fn`] evaluates.
fn is_range_fn(name: &str) -> bool {
    name == "predict_linear" || RangeFn::of(name).is_some()
}

/// The [`RangeFn`] of `call`, one [`is_range_fn`] names. A
/// `predict_linear`'s offset must be a constant ([`constant`]).
fn range_fn(call: &parser::Call) -> Result<RangeFn, QueryError> {
    if let Some(f) = RangeFn::of(call.func.name) {
        return Ok(f);
    }
    match call.args.args.get(1).and_then(|a| constant(a)) {
        Some(secs) => Ok(RangeFn::PredictLinear(secs)),
        None => Err(QueryError::Unsupported(
            "predict_linear takes a constant number of seconds as its second argument: \
             numbers combined with + - * / ^ %, in parentheses or negated, as in \
             predict_linear(x[5m], 600) or predict_linear(x[6h], 4*3600)"
                .to_string(),
        )),
    }
}

/// The value of `e` where it is a constant: numbers combined with `+`,
/// `-`, `*`, `/`, `^` and `%`, in parentheses or negated, with IEEE float
/// arithmetic as PromQL's scalar operators have (`1/0` is `+Inf`). `None`
/// for anything else, a scalar that varies with time (`time()`,
/// `scalar(..)`) included.
fn constant(e: &Expr) -> Option<f64> {
    match e {
        Expr::NumberLiteral(n) => Some(n.val),
        Expr::Paren(p) => constant(&p.expr),
        Expr::Unary(u) => constant(&u.expr).map(|v| -v),
        Expr::Binary(b) => {
            let (l, r) = (constant(&b.lhs)?, constant(&b.rhs)?);
            match b.op.to_string().as_str() {
                "+" => Some(l + r),
                "-" => Some(l - r),
                "*" => Some(l * r),
                "/" => Some(l / r),
                "^" => Some(l.powf(r)),
                "%" => Some(l % r),
                _ => None,
            }
        }
        _ => None,
    }
}

/// `f(name[range])` ([`RangeFn`]) over a gauge, or a counter as read, at
/// each evaluation time (each sample in raw mode), without `__name__`.
fn build_range_fn<'a, 'expr>(
    ctx: &Ctx<'a>,
    call: &'expr parser::Call,
    f: RangeFn,
) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    let Some(first) = range_arg(call) else {
        return Err(QueryError::Unsupported(format!(
            "function {} requires arguments",
            call.func.name
        )));
    };
    let Expr::MatrixSelector(sel) = first else {
        return Err(QueryError::Unsupported(format!(
            "function {} requires a matrix-selector argument",
            call.func.name
        )));
    };
    let metric_name = sel
        .vs
        .name
        .as_deref()
        .ok_or_else(|| QueryError::ParseError("Matrix selector missing name".to_string()))?;
    let selection = Selection::new(Some(metric_name), &sel.vs.matchers);
    let range_ns = crate::time::duration_nanos(sel.range);
    // A point at `t` reads `[t - range, t]`; raw reads as `raw_read_back`
    // says.
    let data_start = match ctx.rate_mode {
        RateMode::Grid => ctx.start_ns.saturating_sub(range_ns),
        RateMode::Raw => ctx.start_ns.saturating_sub(raw_read_back(ctx, range_ns)),
    };
    let values = gauge_or_counter_values(ctx, metric_name, &selection, data_start)?;
    let series: SeriesSet<'a> = values
        .unwrap_or_default()
        .into_iter()
        .map(|(labels, timestamps, values)| {
            let producer = ctx.place(GaugeRangeFn::new(
                timestamps,
                values,
                ctx.start_ns,
                ctx.end_ns,
                ctx.step_ns,
                range_ns,
                matches!(ctx.rate_mode, RateMode::Raw),
                f,
            ));
            LabeledSeries::new(labels, producer)
        })
        .collect();
    Ok(Built::Series {
        series,
        metric_name: None,
        metric_name_for_error: Some(metric_name.to_string()),
    })
}

/// `absent_over_time(sel[range])`: 1 at each evaluation time where no
/// series `sel` selects has a sample in `[t - range, t]`, as one series
/// with the labels [`absent_labels`] derives from `sel`'s matchers, as
/// `absent(sel)` has. Over process groups every source of every group is
/// read alone and their samples pooled: a sample of any copy is a sample,
/// where a value's member choice ([`build_per_source`]) would leave a
/// window with samples empty once it is an interval past a member's rows
/// (S5). A metric the source does not hold has no samples, so the result
/// is 1 at every evaluation time; a name the source holds as a histogram
/// (or a gauge histogram) is a `QueryError::Unsupported` error, as the
/// range functions give for it, since the samples read are a gauge's or a
/// counter's.
fn build_absent_over_time<'a, 'expr>(
    ctx: &Ctx<'a>,
    call: &'expr parser::Call,
) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    let Some(Expr::MatrixSelector(sel)) = only_arg(call) else {
        return Err(QueryError::Unsupported(
            "absent_over_time takes one matrix selector, as in absent_over_time(x[5m])".to_string(),
        ));
    };
    let range_ns = crate::time::duration_nanos(sel.range);
    let sources: Vec<&dyn DataSource> = match ctx.groups {
        None => vec![ctx.source],
        Some(groups) => groups
            .parts
            .iter()
            .flat_map(|part| match part {
                per_source::Part::Single(s) => vec![s.as_ref()],
                per_source::Part::Group(members) => {
                    members.iter().map(|m| m.raw.as_ref()).collect()
                }
            })
            .collect(),
    };
    // The times of each window's sample count ([`RangeFn::Count`]).
    let mut times: Vec<u64> = Vec::new();
    for source in sources {
        let one = ctx.over(source);
        match build_range_fn(&one, call, RangeFn::Count) {
            Ok(Built::Series { series, .. }) => times.extend(
                series
                    .into_iter()
                    .flat_map(|ls| ls.iter.filter(|p| !p.timing).map(|p| p.t)),
            ),
            Ok(_) | Err(QueryError::MetricNotFound(_)) => {}
            Err(e) => return Err(e),
        };
    }
    // A count point is where its window holds a sample: on the grid, the
    // point at `t` is the window ending at `t`; in raw mode each sample
    // has one, so a window holds a sample where a point is in it.
    let raw = matches!(ctx.rate_mode, RateMode::Raw);
    times.sort_unstable();
    times.dedup();
    let points: Vec<Point> = eval_times(ctx)
        .into_iter()
        .filter(|&t| {
            let from = if raw { t.saturating_sub(range_ns) } else { t };
            let i = times.partition_point(|&x| x < from);
            !times.get(i).is_some_and(|&x| x <= t)
        })
        .map(|t| Point::at(t, 1.0))
        .collect();
    let labels = if sel.vs.matchers.or_matchers.is_empty() {
        absent_labels(&sel.vs.matchers.matchers)
    } else {
        crate::labels::Labels::default()
    };
    let series = match points.is_empty() {
        true => Vec::new(),
        false => vec![LabeledSeries::new(labels, points.into_iter())],
    };
    Ok(Built::Series {
        series,
        metric_name: None,
        metric_name_for_error: None,
    })
}

/// The evaluation times of the range: the explicit evaluation timestamps in
/// it when there are any, else `start + k·step`. Empty for a step of 0, as
/// a producer's grid is ([`super::gauge::Placement`]).
fn eval_times(ctx: &Ctx<'_>) -> Vec<u64> {
    if let Some(points) = &ctx.eval_timestamps {
        return points
            .iter()
            .copied()
            .filter(|t| (ctx.start_ns..=ctx.end_ns).contains(t))
            .collect();
    }
    if ctx.step_ns == 0 || ctx.start_ns > ctx.end_ns {
        return Vec::new();
    }
    let mut times = Vec::new();
    let mut t = ctx.start_ns;
    while t <= ctx.end_ns {
        times.push(t);
        let Some(next) = t.checked_add(ctx.step_ns) else {
            break;
        };
        t = next;
    }
    times
}

/// The point of `points` (in time order) that is the series' value at `t`:
/// in grid mode the point at `t`; in raw mode the latest point at or before
/// `t` while `t` is no further past it than the gap from the point before
/// it, and at most `hold_ns` (a series' first point is held `hold_ns`), as a
/// join holds it ([`super::Held`]). A timing point is never the value.
fn held_at(points: &[Point], t: u64, rate_mode: RateMode, hold_ns: u64) -> Option<Point> {
    let i = points.partition_point(|p| p.t <= t).checked_sub(1)?;
    let p = points[i];
    let found = match rate_mode {
        RateMode::Grid => p.t == t,
        RateMode::Raw => {
            let hold = match i.checked_sub(1) {
                Some(j) => (p.t - points[j].t).min(hold_ns),
                None => hold_ns,
            };
            t - p.t <= hold
        }
    };
    (found && !p.timing).then_some(p)
}

/// The value at `t` of a [`Built::ScalarAt`]'s `points` ([`held_at`]).
fn scalar_at(points: &[Point], t: u64, rate_mode: RateMode, hold_ns: u64) -> Option<f64> {
    held_at(points, t, rate_mode, hold_ns).map(|p| p.v)
}

/// `op` between two scalars, as Prometheus computes it: a division by zero
/// is ±Inf or NaN, and a comparison (always with `bool`) is 1 or 0.
fn scalar_apply(op: BinOp, a: f64, b: f64) -> f64 {
    match op {
        BinOp::Div => a / b,
        _ => op.apply(a, b).unwrap_or(f64::NAN),
    }
}

/// The one argument of `call`, unwrapped of parentheses.
fn only_arg(call: &parser::Call) -> Option<&Expr> {
    let [arg] = call.args.args.as_slice() else {
        return None;
    };
    let mut arg: &Expr = arg;
    while let Expr::Paren(p) = arg {
        arg = &p.expr;
    }
    Some(arg)
}

/// `scalar(v)`: at each evaluation time, the value of `v`'s series when it
/// has exactly one with a point there, and NaN otherwise (no series, or more
/// than one). In raw mode the series are joined as an aggregation joins
/// them ([`Join::Latest`]): it has a point at each of the joined result's
/// times, NaN at its timing points, and a lookup between them takes the
/// value before as the join's hold does ([`held_at`]). In grid mode it is
/// NaN at each evaluation time where the result has no point; raw mode adds
/// no point there, since a NaN point at an evaluation time would end the
/// hold of the value before it early.
fn build_scalar<'a, 'expr>(
    ctx: &Ctx<'a>,
    call: &'expr parser::Call,
) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    let unsupported = || {
        QueryError::Unsupported(
            "scalar takes one series-valued argument other than histogram_quantile, as in \
             scalar(sum(x))"
                .to_string(),
        )
    };
    let arg = only_arg(call).ok_or_else(unsupported)?;
    let Built::Series { series, .. } = build(ctx, arg)? else {
        return Err(unsupported());
    };
    // Read once and joined twice: the count says where there is one series,
    // the sum is its value there.
    let read: Vec<(crate::labels::Labels, Vec<Point>)> = series
        .into_iter()
        .map(|ls| (ls.labels, ls.iter.collect()))
        .collect();
    let join = Join::for_mode(ctx.rate_mode, ctx.raw_hold_ns);
    let joined = |op: AggOp| -> Vec<Point> {
        let copy: SeriesSet<'_> = read
            .iter()
            .map(|(labels, points)| LabeledSeries::new(labels.clone(), points.clone().into_iter()))
            .collect();
        aggregate(copy, Reducer::Agg(op), GroupBy::Include(&[]), join)
            .into_iter()
            .flat_map(|ls| ls.iter.collect::<Vec<_>>())
            .collect()
    };
    let counts: std::collections::HashMap<u64, f64> = joined(AggOp::Count)
        .into_iter()
        .filter(|p| !p.timing)
        .map(|p| (p.t, p.v))
        .collect();
    // With its timing points, which a raw hold is measured from.
    let sums = joined(AggOp::Sum);
    let mut out: std::collections::BTreeMap<u64, Point> = sums
        .iter()
        .filter(|p| !p.timing)
        .map(|p| match counts.get(&p.t) {
            Some(n) if *n == 1.0 => (p.t, *p),
            _ => (p.t, Point::at(p.t, f64::NAN)),
        })
        .collect();
    // Where the joined result has only a timing point (raw mode), it has no
    // value: NaN there, so a lookup after it does not hold the point before.
    for p in sums.iter().filter(|p| p.timing) {
        out.entry(p.t).or_insert(Point::at(p.t, f64::NAN));
    }
    if matches!(ctx.rate_mode, RateMode::Grid) {
        for t in eval_times(ctx) {
            if held_at(&sums, t, ctx.rate_mode, ctx.raw_hold_ns).is_none() {
                out.insert(t, Point::at(t, f64::NAN));
            }
        }
    }
    Ok(Built::ScalarAt(out.into_values().collect()))
}

/// `vector(s)`: one series without labels holding `s` at each evaluation
/// time.
fn build_vector<'a, 'expr>(
    ctx: &Ctx<'a>,
    call: &'expr parser::Call,
) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    let points = match only_arg(call).map(|arg| build(ctx, arg)).transpose()? {
        Some(Built::Scalar(v)) => eval_times(ctx)
            .into_iter()
            .map(|t| Point::at(t, v))
            .collect(),
        Some(Built::ScalarAt(points)) => points,
        _ => {
            return Err(QueryError::Unsupported(
                "vector takes one scalar argument, as in vector(1) or vector(time())".to_string(),
            ))
        }
    };
    Ok(Built::Series {
        series: vec![LabeledSeries::new(
            crate::labels::Labels::default(),
            points.into_iter(),
        )],
        metric_name: None,
        metric_name_for_error: None,
    })
}

/// `absent(v)`: 1 at each evaluation time where `v` has no point (in raw
/// mode, where no series of `v` has a held value, [`held_at`]), as one
/// series. Its labels are those [`absent_labels`] derives from the matchers
/// of `v` when `v` is a selector; otherwise it has none. A metric the
/// source does not hold, anywhere in `v`, leaves `v` with no series, so
/// `absent(nosuch)` and `absent(sum(nosuch))` are 1 at every evaluation
/// time, as in Prometheus; outside `absent` such a metric is an error.
/// Combined with a series, that 1 is an ordinary operand:
/// `x * on() group_left absent(nosuch)` is `x`'s points with `x`'s labels
/// (less `__name__`).
fn build_absent<'a, 'expr>(
    ctx: &Ctx<'a>,
    call: &'expr parser::Call,
) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    let unsupported = || {
        QueryError::Unsupported(
            "absent takes one series-valued argument other than histogram_quantile, as in \
             absent(x{id=\"0\"})"
                .to_string(),
        )
    };
    let arg = only_arg(call).ok_or_else(unsupported)?;
    // A metric the source does not hold, anywhere in `v`, leaves `v` with
    // no series. Other errors (a counter read without rate(), a metric of
    // another kind) are kept.
    let series = match build(ctx, arg) {
        Ok(Built::Series { series, .. }) => series,
        Ok(_) => return Err(unsupported()),
        Err(QueryError::MetricNotFound(_)) => Vec::new(),
        Err(e) => return Err(e),
    };
    // Each series with its timing points, which a raw hold is measured from.
    let read: Vec<Vec<Point>> = series.into_iter().map(|ls| ls.iter.collect()).collect();
    let points: Vec<Point> = eval_times(ctx)
        .into_iter()
        .filter(|&t| {
            !read
                .iter()
                .any(|points| held_at(points, t, ctx.rate_mode, ctx.raw_hold_ns).is_some())
        })
        .map(|t| Point::at(t, 1.0))
        .collect();
    let labels = match arg {
        Expr::VectorSelector(sel) if sel.matchers.or_matchers.is_empty() => {
            absent_labels(&sel.matchers.matchers)
        }
        _ => crate::labels::Labels::default(),
    };
    let series = match points.is_empty() {
        true => Vec::new(),
        false => vec![LabeledSeries::new(labels, points.into_iter())],
    };
    Ok(Built::Series {
        series,
        metric_name: None,
        metric_name_for_error: None,
    })
}

/// The labels of `absent(sel)` for the matchers of `sel`, as Prometheus
/// derives them: in order, the first `=` matcher of a label sets it, and a
/// second `=` matcher or any other matcher of it removes it; a label set to
/// `""` is not kept, and `__name__` is skipped.
fn absent_labels(matchers: &[promql_parser::label::Matcher]) -> crate::labels::Labels {
    let mut labels = crate::labels::Labels::default();
    let mut set: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for m in matchers {
        if m.name == "__name__" {
            continue;
        }
        if m.op == promql_parser::label::MatchOp::Equal && set.insert(&m.name) {
            labels.inner.insert(m.name.clone(), m.value.clone());
        } else {
            labels.inner.remove(&m.name);
        }
    }
    labels.inner.retain(|_, v| !v.is_empty());
    labels
}

/// `series OP scalar` (or `scalar OP series` if `scalar_first`) for a scalar
/// with a value at each time ([`Built::ScalarAt`]): each point against the
/// scalar's value at its time ([`scalar_at`]). A point with no scalar value
/// at its time is dropped, and in raw mode, as a point the op drops, leaves
/// a timing point.
fn series_scalar_at_op<'a>(
    ctx: &Ctx<'_>,
    series: SeriesSet<'a>,
    op: BinOp,
    scalar: Vec<Point>,
    scalar_first: bool,
) -> SeriesSet<'a> {
    let scalar: std::sync::Arc<[Point]> = scalar.into();
    let (rate_mode, hold_ns) = (ctx.rate_mode, ctx.raw_hold_ns);
    let raw = matches!(rate_mode, RateMode::Raw);
    series
        .into_iter()
        .map(|ls| {
            let scalar = scalar.clone();
            let iter = ls.iter.filter_map(move |p| {
                if p.timing {
                    return Some(p);
                }
                let out = scalar_at(&scalar, p.t, rate_mode, hold_ns)
                    .and_then(|s| super::binary::scalar_point(p, op, s, scalar_first));
                match out {
                    Some(q) => Some(q),
                    None if raw => Some(Point::timing_at(p.t)),
                    None => None,
                }
            });
            LabeledSeries::new(ls.labels, iter)
        })
        .collect()
}

/// The grouping `histogram_quantile`'s second argument sums a histogram's
/// series by: its labels and whether they are kept (`by`) or dropped
/// (`without`).
struct QuantileGrouping {
    labels: Vec<String>,
    without: bool,
}

impl QuantileGrouping {
    fn group_by(&self) -> GroupBy<'_> {
        if self.without {
            GroupBy::Exclude(&self.labels)
        } else {
            GroupBy::Include(&self.labels)
        }
    }
}

/// An error for `histogram_quantile`'s selector with an `offset` or `@`,
/// which the quantile's read does not apply.
fn refuse_modifiers(sel: &parser::VectorSelector) -> Result<(), QueryError> {
    let modifier = if sel.offset.is_some() {
        "offset"
    } else if sel.at.is_some() {
        "@"
    } else {
        return Ok(());
    };
    Err(QueryError::Unsupported(format!(
        "histogram_quantile does not support `{modifier}` on its selector"
    )))
}

/// An error when a series in `series` keeps a label `quantile` in its
/// group under `group_by`: `histogram_quantile` labels each result with
/// `quantile`, and the group's label would replace it. `sum without (...)`
/// keeps every label it does not name.
fn refuse_quantile_group<'l>(
    series: impl IntoIterator<Item = &'l crate::Labels>,
    group_by: GroupBy<'_>,
) -> Result<(), QueryError> {
    if series.into_iter().any(|l| {
        aggregate::derive_group_labels(l, group_by)
            .inner
            .contains_key("quantile")
    }) {
        return Err(QueryError::Unsupported(
            "histogram_quantile labels each result with `quantile`, so its `sum without (...)` \
             must drop the series label `quantile`, as in `sum without (quantile) (h)`"
                .to_string(),
        ));
    }
    Ok(())
}

/// `histogram_quantile`'s second argument: a histogram selector, or `sum`
/// of one with an optional `by`/`without` clause, parenthesized or not. The
/// selector and the grouping of its series; a bare selector and `sum` with
/// no clause both sum every series into one group.
///
/// The histograms are native: a series holds every bucket, and no series
/// carries an `le` label. Grouping by a label a series lacks puts it in the
/// group without that label, so the classic form `sum by (le) (h)` is
/// `sum(h)`, and `sum by (le, cpu) (h)` is `sum by (cpu) (h)`.
fn quantile_operand(
    expr: &Expr,
) -> Result<(&parser::VectorSelector, QuantileGrouping), QueryError> {
    fn unparen(mut e: &Expr) -> &Expr {
        while let Expr::Paren(p) = e {
            e = &p.expr;
        }
        e
    }
    let all = || QuantileGrouping {
        labels: Vec::new(),
        without: false,
    };
    match unparen(expr) {
        Expr::VectorSelector(sel) => {
            refuse_modifiers(sel)?;
            Ok((sel, all()))
        }
        Expr::Aggregate(agg) => {
            let op = agg.op.to_string();
            if op != "sum" {
                return Err(QueryError::Unsupported(format!(
                    "histogram_quantile takes `sum` of a histogram, which adds the series' \
                     buckets, as in histogram_quantile(0.99, sum by (cpu) (h)); `{op}` of a \
                     histogram is not defined"
                )));
            }
            let Expr::VectorSelector(sel) = unparen(&agg.expr) else {
                return Err(QueryError::ParseError(
                    "histogram_quantile's `sum` takes a histogram metric name, as in \
                     histogram_quantile(0.99, sum by (cpu) (h))"
                        .to_string(),
                ));
            };
            refuse_modifiers(sel)?;
            let grouping = match &agg.modifier {
                None => all(),
                Some(parser::LabelModifier::Include(ls)) => {
                    if ls.labels.iter().any(|l| l == "quantile") {
                        return Err(QueryError::Unsupported(
                            "histogram_quantile labels each result with `quantile`, so its `sum` \
                             cannot group by a series label `quantile`, as in `sum by (quantile)`"
                                .to_string(),
                        ));
                    }
                    QuantileGrouping {
                        labels: ls.labels.clone(),
                        without: false,
                    }
                }
                Some(parser::LabelModifier::Exclude(ls)) => QuantileGrouping {
                    labels: ls.labels.clone(),
                    without: true,
                },
            };
            Ok((sel, grouping))
        }
        _ => Err(QueryError::ParseError(
            "histogram_quantile second argument must be a metric name, or `sum` of one, as in \
             histogram_quantile(0.99, sum by (cpu) (h))"
                .to_string(),
        )),
    }
}

/// `histogram_quantile(q, h)`, `histogram_quantile(q, sum(h))` and
/// `histogram_quantile(q, sum by|without (...) (h))`: the quantile of the
/// summed buckets of each group of `h`'s selected series
/// ([`quantile_operand`]), one result per group, labelled with the group's
/// labels, `__name__` and `quantile`. Every series is summed into one group
/// when there is no clause. Series of different bucket layouts are read
/// rebucketed to the coarsest layout among them (the counting form when its
/// streams merge, the gauge form in `gauge_histogram`), and a group whose
/// rows are stored at two scales is refused ([`Scales::group_scales`]). A
/// metric held both as a counting and a gauge histogram is refused
/// (`reads_gauge_histogram`).
///
/// [`Scales::group_scales`]: crate::promql::scale::Scales::group_scales
fn build_histogram_quantile<'a, 'expr>(
    ctx: &Ctx<'a>,
    call: &'expr parser::Call,
) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    if call.args.args.len() < 2 {
        return Err(QueryError::ParseError(
            "histogram_quantile requires 2 arguments".to_string(),
        ));
    }
    let Expr::NumberLiteral(num) = &*call.args.args[0] else {
        return Err(QueryError::ParseError(
            "histogram_quantile first argument must be a number".to_string(),
        ));
    };
    let quantile = num.val;
    if !(0.0..=1.0).contains(&quantile) {
        return Err(QueryError::ParseError(format!(
            "histogram_quantile quantile must be between 0.0 and 1.0, got {quantile}"
        )));
    }
    let (sel, grouping) = quantile_operand(&call.args.args[1])?;
    let group_by = grouping.group_by();
    let metric_name = sel
        .name
        .as_deref()
        .ok_or_else(|| QueryError::ParseError("Vector selector missing name".to_string()))?;
    let selection = Selection::new(Some(metric_name), &sel.matchers);
    if crate::promql::reads_gauge_histogram(ctx.source, metric_name)? {
        let read = crate::promql::read_gauge_histogram(
            ctx.source,
            metric_name,
            &selection,
            (ctx.start_ns, ctx.end_ns, ctx.step_ns),
            ctx.eval_timestamps.as_deref(),
        );
        let result = match read {
            Some((parts, times)) => {
                refuse_quantile_group(parts.iter().flat_map(|(s, _)| &s.meta.series), group_by)?;
                super::gauge_histogram::quantiles(parts, &[quantile], group_by, &times, metric_name)
            }
            None => {
                nothing_read(ctx.source, metric_name, MetricKind::GaugeHistogram)?;
                Vec::new()
            }
        };
        return Ok(Built::Materialized {
            result,
            name: metric_name.to_string(),
        });
    }
    let Some(stream) = crate::promql::read_histogram(
        ctx.source,
        metric_name,
        &selection,
        crate::promql::histogram_read_start(ctx.source, metric_name, ctx.start_ns),
        ctx.end_ns,
    ) else {
        nothing_read(ctx.source, metric_name, MetricKind::Histogram)?;
        return Ok(Built::Materialized {
            result: Vec::new(),
            name: metric_name.to_string(),
        });
    };
    refuse_quantile_group(&stream.meta.series, group_by)?;
    let (stream, scales) = crate::promql::scale::Scales::watch(stream);
    let mut result =
        stream.quantiles_by(&[quantile], group_by, ctx.start_ns, ctx.end_ns, metric_name);
    let scales = scales.group_scales("histogram_quantile", metric_name, group_by)?;
    crate::promql::scale::unscale_quantile_groups(&mut result, &scales);
    Ok(Built::Materialized {
        result,
        name: metric_name.to_string(),
    })
}

fn build_vector_selector<'a, 'expr>(
    ctx: &Ctx<'a>,
    sel: &'expr parser::VectorSelector,
) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    build_vector_selector_with(ctx, sel, false)
}

/// [`build_vector_selector`], with each point's value the time in seconds
/// of the sample behind it when `sample_times` (for `timestamp`). Over a
/// process group, `sample_times` reads each member as [`Leaf::SampleTimes`].
fn build_vector_selector_with<'a, 'expr>(
    ctx: &Ctx<'a>,
    sel: &'expr parser::VectorSelector,
    sample_times: bool,
) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    if let (Some(name), false) = (sel.name.as_deref(), sample_times) {
        match ctx.counter_values {
            CounterValues::Adjusted(read) if is_counter(ctx.source, name) => {
                return build_adjusted_counter(ctx, sel, name, read);
            }
            CounterValues::Unheld(read) if is_counter(ctx.source, name) => {
                return build_unheld_counter(ctx, sel, name, read);
            }
            _ => {}
        }
    }
    if let Some(groups) = ctx.groups {
        let leaf = match sample_times {
            true => Leaf::SampleTimes(sel),
            false => Leaf::Selector(sel),
        };
        return build_per_source(ctx, groups, leaf);
    }
    let metric_name = sel
        .name
        .as_deref()
        .ok_or_else(|| QueryError::ParseError("Vector selector missing name".to_string()))?;
    let selection = Selection::new(Some(metric_name), &sel.matchers);

    // A gauge is held a step, or its sampling interval when that is longer,
    // past each sample. The interval is the series' own: a source joining
    // recordings of different intervals hands each recording's series over
    // with its interval (`gauge_parts`), so a 10 s recording's gauge is not
    // dropped between its rows beside a 1 s recording's.
    // In raw mode the read starts as `raw_read_back` says.
    let read_start = match ctx.rate_mode {
        RateMode::Grid => ctx.start_ns,
        RateMode::Raw => ctx.start_ns.saturating_sub(raw_read_back(ctx, 0)),
    };
    let Some(mut parts) = ctx.source.gauge_parts(
        metric_name,
        &selection.filter,
        read_start,
        ctx.end_ns,
        ctx.step_ns,
    ) else {
        // A bare selector reads gauges. A counter is read through rate() or
        // irate(), and saying so beats reporting a metric the source holds as
        // missing. Asked only on this path, so a found gauge costs nothing.
        nothing_read(ctx.source, metric_name, MetricKind::Gauge)?;
        return Ok(Built::Series {
            series: Vec::new(),
            metric_name: Some(metric_name),
            metric_name_for_error: None,
        });
    };
    for (gauges, _) in &mut parts {
        selection.retain(&mut gauges.series, |g| &g.labels);
    }

    let series: SeriesSet<'a> = parts
        .into_iter()
        .flat_map(|(gauges, interval_s)| {
            let staleness_ns = ctx.step_ns.max((interval_s * 1e9) as u64);
            gauges.series.into_iter().map(move |g| {
                let grid = GaugeStepGrid::new(
                    g.timestamps,
                    g.values,
                    ctx.start_ns,
                    ctx.end_ns,
                    ctx.step_ns,
                    staleness_ns,
                    matches!(ctx.rate_mode, RateMode::Raw),
                );
                let producer = ctx.place(if sample_times {
                    grid.with_sample_times()
                } else {
                    grid
                });
                LabeledSeries::new(g.labels, producer)
            })
        })
        .collect();
    Ok(Built::Series {
        series,
        metric_name: Some(metric_name),
        metric_name_for_error: Some(metric_name.to_string()),
    })
}

/// `series` with those of one label set summed point by point: in the
/// evaluation of a subquery's inner points that reads each counter as its
/// increase so far ([`CounterValues::Adjusted`]), where every series has a
/// point at every inner point. Two series of one label set with points
/// together are refused by the evaluation that says where the points are,
/// so a sum here adds one series' value and others' that stay flat. The
/// series of a label set are merged as their points are read, each sum
/// taken in the order the series come, and a point is interpolated where
/// one it sums is.
fn sum_same_labels(series: SeriesSet<'_>) -> SeriesSet<'_> {
    let mut order: Vec<crate::labels::Labels> = Vec::new();
    let mut by: std::collections::HashMap<crate::labels::Labels, Vec<_>> =
        std::collections::HashMap::new();
    for ls in series {
        match by.get_mut(&ls.labels) {
            Some(acc) => acc.push(ls.iter.peekable()),
            None => {
                order.push(ls.labels.clone());
                by.insert(ls.labels, vec![ls.iter.peekable()]);
            }
        }
    }
    order
        .into_iter()
        .map(|labels| {
            let mut parts = by.remove(&labels).expect("listed");
            let points = std::iter::from_fn(move || {
                let t = parts
                    .iter_mut()
                    .filter_map(|p| p.peek().map(|q| q.t))
                    .min()?;
                let mut sum: Option<Point> = None;
                for part in &mut parts {
                    let Some(p) = part.next_if(|q| q.t == t) else {
                        continue;
                    };
                    match &mut sum {
                        Some(acc) => {
                            acc.v += p.v;
                            acc.interpolated |= p.interpolated;
                        }
                        None => sum = Some(p),
                    }
                }
                sum
            });
            LabeledSeries::new(labels, points)
        })
        .collect()
}

/// Whether `source` holds `name` as a counter.
fn is_counter(source: &dyn DataSource, name: &str) -> bool {
    source.counter_names().iter().any(|n| n == name)
}

/// A counter selector with `offset` or `@` inside a subquery is refused:
/// its reads there do not apply them.
fn refuse_counter_modifiers(sel: &parser::VectorSelector) -> Result<(), QueryError> {
    if sel.offset.is_some() || sel.at.is_some() {
        let modifier = if sel.offset.is_some() { "offset" } else { "@" };
        return Err(QueryError::Unsupported(format!(
            "a counter selector inside a subquery does not support `{modifier}`; \
             take `rate` of the counter first, as in \
             `rate(sum(rate(c[1m] offset 5m))[1m:5s])`"
        )));
    }
    Ok(())
}

/// A series a counter scan read: its labels, its recording's interval in
/// seconds where the scan knows it, and its rows.
type ScannedSeries = (
    crate::labels::Labels,
    Option<f64>,
    Vec<crate::types::CounterSample>,
);

/// The rows of each of `scan`'s series from `lo` to `hi` (both included),
/// in time order, with their acquisition windows as a [`Recorded`] read
/// keeps them; `None` where a segment cannot be read.
///
/// [`Recorded`]: super::conflicts::Recorded
fn scan_counter_rows(
    mut scan: crate::scan::CounterScan<'_>,
    (lo, hi): (u64, u64),
) -> Option<Vec<ScannedSeries>> {
    use crate::scan::RowSeries;
    let mut rows: Vec<Vec<crate::types::CounterSample>> = vec![Vec::new(); scan.series.len()];
    while let Some(chunk) = scan.next_chunk(4).ok()? {
        for segment in &chunk.segments {
            let columns = &segment.columns;
            for (batch, series) in columns.batches.iter().zip(&segment.series) {
                let Some(ts) = columns.u64s(batch, columns.ts) else {
                    continue;
                };
                let duration = columns.duration.and_then(|c| columns.u64s(batch, c));
                for (col, series) in segment.cols.iter().zip(series) {
                    let Some(values) =
                        crate::batch_rate::CounterColumn::of(columns, batch, col.values)
                    else {
                        continue;
                    };
                    let begin = col.begin.and_then(|c| columns.i64s(batch, c));
                    let width = col.width.and_then(|c| columns.u64s(batch, c));
                    let windowed = (begin.is_some() && width.is_some()) || duration.is_some();
                    let mut push = |r: usize, s: u32| {
                        use arrow::array::Array;
                        if ts.is_null(r) {
                            return;
                        }
                        let t = ts.value(r);
                        if !(lo..=hi).contains(&t) {
                            return;
                        }
                        let (Some(value), Some(out)) = (values.get(r), rows.get_mut(s as usize))
                        else {
                            return;
                        };
                        let window = windowed.then(|| {
                            let begin = begin.and_then(|b| (!b.is_null(r)).then(|| b.value(r)));
                            let get = |a: Option<&arrow::array::UInt64Array>| {
                                a.and_then(|a| (!a.is_null(r)).then(|| a.value(r)))
                            };
                            metriken_storage::parquet::resolve_window(
                                t,
                                begin,
                                get(width),
                                get(duration),
                            )
                        });
                        out.push(crate::types::CounterSample {
                            ts: t,
                            value,
                            window,
                        });
                    };
                    match series {
                        RowSeries::One(s) => (0..batch.num_rows()).for_each(|r| push(r, *s)),
                        RowSeries::PerRow(v) => {
                            for (r, s) in v.iter().enumerate() {
                                if *s != u32::MAX {
                                    push(r, *s);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    Some(
        scan.series
            .into_iter()
            .zip(rows)
            .map(|(s, r)| (s.labels, s.interval, r))
            .collect(),
    )
}

/// Each of `series`' row interval, from the source's `streams` of the same
/// read, for a source that does not give them with its rows
/// ([`DataSource::resident_counter_streams`]). The streams are not drained:
/// draining one stream after another opens every segment again for each
/// series once they do not fit the buffer pool. Both list a label set's
/// series in the same order (a composed source's children in turn), so the
/// k-th series of a label set takes the k-th stream's interval.
///
/// `counters` leaves out a series with no row in `[lo, hi]`; the streams do
/// not. Where a label set's counts differ (two composed archives of one
/// label set, the read reaching rows of only one), its streams with no row
/// in `[lo, hi]` are dropped first, so each series is judged by its own
/// archive's interval, as in a longer read. Only there is a stream pulled,
/// and only to its first row in the read: one that has rows stops there,
/// one that has none fetches only segments that touch the read, which for
/// series whose first rows lie in different segments is up to a segment
/// per series. Both read the same rows, so the counts then agree; if they
/// still do not (a source whose two listings disagree), each series of
/// that label set takes the longest interval of the streams left.
fn stream_intervals(
    streams: Option<Vec<crate::types::CounterStream<'_>>>,
    series: &[crate::types::CounterStream<'_>],
    (lo, hi): (u64, u64),
) -> Vec<Option<f64>> {
    use std::collections::HashMap;
    let mut by: HashMap<crate::labels::Labels, Vec<crate::types::CounterStream<'_>>> =
        HashMap::new();
    for s in streams.into_iter().flatten() {
        by.entry(s.labels.clone()).or_default().push(s);
    }
    let mut count: HashMap<&crate::labels::Labels, usize> = HashMap::new();
    for s in series {
        *count.entry(&s.labels).or_default() += 1;
    }
    for (labels, streams) in &mut by {
        if count.get(labels).is_some_and(|n| *n != streams.len()) {
            // `counters` leaves out a series with no row in the read; drop
            // its stream, found by having no row there.
            streams.retain_mut(|s| s.samples.any(|x| (lo..=hi).contains(&x.ts)));
        }
    }
    let mut taken: HashMap<&crate::labels::Labels, usize> = HashMap::new();
    series
        .iter()
        .map(|s| {
            let streams = by.get(&s.labels)?;
            let k = taken.entry(&s.labels).or_default();
            *k += 1;
            match streams.len() == count[&s.labels] {
                true => streams[*k - 1].interval,
                false => streams.iter().filter_map(|s| s.interval).reduce(f64::max),
            }
        })
        .collect()
}

/// A bare selector of counter `name` inside a subquery, read for
/// [`per_source::counter_series`]: one set of members per part of the
/// source (a process group's members in the rank the per-source combine
/// gives them, finest first, then the tie rule; a source that forms no
/// group alone), each member's rows read from [`per_source::counter_reach`]
/// before the context's start to as far past its end, over the largest
/// counter interval of the set's members, so every decision about a pair
/// of rows there is what it is in any longer read. With `record`, the rows
/// a group's member holds from a row interval before the subquery's first
/// inner point to the query's end are kept for conflicts (S4); rows past
/// the query's end, and those read only to decide a row, are not.
fn counter_sets(
    ctx: &Ctx<'_>,
    sel: &parser::VectorSelector,
    metric_name: &str,
    read: CounterRead,
    record: bool,
) -> Result<Vec<Vec<per_source::CounterRows>>, QueryError> {
    refuse_counter_modifiers(sel)?;
    let selection = Selection::new(Some(metric_name), &sel.matchers);
    let interval_ns =
        |source: &dyn DataSource| (source.counter_interval(metric_name).max(0.0) * 1e9) as u64;
    let window = |max_interval_ns: u64, (lo, hi): (u64, u64)| {
        let margin = per_source::counter_reach(read.join_ns, max_interval_ns);
        let from = ctx.start_ns.saturating_sub(margin).max(lo);
        let to = ctx.end_ns.saturating_add(margin).min(hi);
        (from, to)
    };
    // Read through the source's scan, which decodes each segment once for
    // all the series, as the batched `rate` does; pulling one series' stream
    // after another opens every segment again for each once they do not fit
    // the buffer pool. A source with no scan, or a segment the scan cannot
    // read, is read through `counters`, with each series' interval where the
    // source knows it (`resident_counter_streams`), else matched from its
    // streams. Every row read is kept here anyway.
    let pull = |source: &dyn DataSource, (lo, hi): (u64, u64)| {
        if lo > hi {
            return Vec::new();
        }
        let in_read = |s: crate::types::CounterStream<'_>| {
            let samples = s.samples.filter(|x| (lo..=hi).contains(&x.ts)).collect();
            (s.labels, s.interval, samples)
        };
        let series = source
            .counter_scan(metric_name, &selection.filter, lo, hi)
            .and_then(|scan| scan_counter_rows(scan, (lo, hi)))
            .or_else(|| {
                let streams =
                    source.resident_counter_streams(metric_name, &selection.filter, lo, hi)?;
                Some(streams.into_iter().map(in_read).collect())
            })
            .or_else(|| {
                let counters = source.counters(metric_name, &selection.filter, lo, hi)?;
                let series: Vec<_> = counters
                    .series
                    .into_iter()
                    .map(crate::types::CounterStream::from)
                    .collect();
                let streams = source.counter_streams(metric_name, &selection.filter, lo, hi);
                let intervals = stream_intervals(streams, &series, (lo, hi));
                let series = series.into_iter().zip(intervals).map(|(s, interval)| {
                    let samples = s.samples.filter(|x| (lo..=hi).contains(&x.ts)).collect();
                    (s.labels, interval, samples)
                });
                Some(series.collect())
            })
            .unwrap_or_default();
        series
            .into_iter()
            .filter(|(labels, _, _)| selection.selects(labels))
            .map(|(l, iv, r)| (l, iv.map(|i: f64| (i.max(0.0) * 1e9) as u64), r))
            .collect::<Vec<_>>()
    };
    let alone = |source: &dyn DataSource| {
        let interval_ns = interval_ns(source);
        per_source::CounterRows {
            epoch: None,
            interval_ns,
            merge: false,
            series: pull(source, window(interval_ns, (0, u64::MAX))),
        }
    };
    let mut sets: Vec<Vec<per_source::CounterRows>> = Vec::new();
    let Some(groups) = ctx.groups else {
        sets.push(vec![alone(ctx.source)]);
        return Ok(sets);
    };
    for part in &groups.parts {
        let members = match part {
            per_source::Part::Single(source) => {
                if is_counter(source.as_ref(), metric_name) {
                    sets.push(vec![alone(source.as_ref())]);
                }
                continue;
            }
            per_source::Part::Group(members) => members,
        };
        let interval = |m: &per_source::Member| m.source.counter_interval(metric_name);
        let mut ranked: Vec<&per_source::Member> = members
            .iter()
            .filter(|m| is_counter(m.source.as_ref(), metric_name))
            .collect();
        ranked.sort_by(|a, b| {
            interval(a)
                .total_cmp(&interval(b))
                .then_with(|| a.cmp_ties(b))
                .then(a.lo.cmp(&b.lo))
        });
        // Every member's interval counts toward every member's read: a
        // finer copy's run can hide a coarser copy's row, and a coarser
        // copy's rows can span a finer copy's seam.
        let max_interval_ns = ranked
            .iter()
            .map(|m| interval_ns(m.raw.as_ref()))
            .max()
            .unwrap_or(0);
        let set = ranked
            .into_iter()
            .map(|m| {
                let (lo, hi) = window(max_interval_ns, (m.lo, m.hi));
                let interval_ns = interval_ns(m.raw.as_ref());
                let keep_from = read.first_ns.saturating_sub(interval_ns);
                let keep_to = ctx.query_bounds_ns.1;
                let series = pull(m.raw.as_ref(), (lo, hi));
                if record {
                    // Kept as a read through the member's `Recorded` source
                    // keeps them, but only those from `keep_from` to
                    // `keep_to`: a scan through it would keep every row of
                    // the segments it reads. (`Recorded` also leaves out
                    // the rows before any other member's first row, which no
                    // other member's row can conflict with.)
                    let name = m.source_name();
                    for (labels, _, samples) in &series {
                        let rows = samples
                            .iter()
                            .filter(|x| (keep_from..=keep_to).contains(&x.ts))
                            .map(|x| {
                                let reading = super::conflicts::Reading::counter(x.value);
                                (x.ts, x.window, reading)
                            });
                        groups
                            .conflicts
                            .record_counter(metric_name, labels, &name, rows);
                    }
                }
                per_source::CounterRows {
                    epoch: m.epoch.clone(),
                    interval_ns,
                    merge: true,
                    series,
                }
            })
            .collect();
        sets.push(set);
    }
    Ok(sets)
}

/// [`per_source::counter_series`] of one set from [`counter_sets`], with
/// its refusal as the query's error.
fn series_of(
    ctx: &Ctx<'_>,
    set: Vec<per_source::CounterRows>,
    metric_name: &str,
    read: CounterRead,
) -> Result<Vec<(crate::labels::Labels, per_source::CounterSeries)>, QueryError> {
    per_source::counter_series(set, read.join_ns, ctx.query_bounds_ns.1).map_err(|e| match e {
        per_source::CounterSeriesError::Overlap(labels) => {
            let mut shown: Vec<String> = labels
                .inner
                .iter()
                .filter(|(k, _)| k.as_str() != "__name__")
                .map(|(k, v)| format!("{k}={v:?}"))
                .collect();
            shown.sort();
            QueryError::Unsupported(format!(
                "two files hold the counter {metric_name}{{{}}} with the same labels over \
                 the same time, which a subquery cannot read as one series; give each \
                 file its own labels (ParquetBuilder::bytes_labeled)",
                shown.join(", ")
            ))
        }
    })
}

/// The grid of `ctx`'s points: from its start to its end, a step apart
/// (its start alone for a step of 0). Its points are produced as they are
/// read, so a caller that reads only those up to a time, as a subquery's
/// inner evaluation does past its grid ([`InnerOver`]), evaluates no more.
#[derive(Clone, Copy)]
struct Grid {
    start_ns: u64,
    end_ns: u64,
    step_ns: u64,
}

impl Grid {
    fn of(ctx: &Ctx<'_>) -> Grid {
        Grid {
            start_ns: ctx.start_ns,
            end_ns: ctx.end_ns,
            step_ns: ctx.step_ns,
        }
    }

    /// The grid's first point at or after `t`, if any.
    fn at_or_after(&self, t: u64) -> Option<u64> {
        let point = match (self.step_ns, t.checked_sub(self.start_ns)) {
            (0, d) => return matches!(d, None | Some(0)).then_some(self.start_ns),
            (_, None | Some(0)) => self.start_ns,
            (step, Some(d)) => self
                .start_ns
                .checked_add(d.div_ceil(step).checked_mul(step)?)?,
        };
        (point <= self.end_ns).then_some(point)
    }

    /// The grid's first point after `t`, if any.
    fn after(&self, t: u64) -> Option<u64> {
        self.at_or_after(t.checked_add(1)?)
    }

    /// The grid's points in order.
    fn points(self) -> impl Iterator<Item = u64> {
        std::iter::successors(self.at_or_after(self.start_ns), move |t| self.after(*t))
    }
}

/// A bare selector of counter `name` inside a subquery read as it is
/// ([`CounterValues::Unheld`]): each series' values with no reset handling
/// at each grid point with a row at it or between two rows no gap apart
/// ([`per_source::counter_series`], `read.join_ns` the longest gap still
/// joined across a hole), the last row's value at or before the
/// point; none before the first row, past the last, or in a gap. The
/// members of a process group are taken in rank order, each outside the
/// runs of those before it, so a series runs on where one copy of a
/// process stops and another goes on, and over a run its values are one
/// member's. An integer value above 2^53 is rounded. The points are
/// produced as they are read, and the grid's points before the first row,
/// in a gap or past the last row are skipped, not visited.
fn build_unheld_counter<'a, 'expr>(
    ctx: &Ctx<'a>,
    sel: &'expr parser::VectorSelector,
    metric_name: &'expr str,
    read: CounterRead,
) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    let grid = Grid::of(ctx);
    let mut series: SeriesSet<'a> = Vec::new();
    for set in counter_sets(ctx, sel, metric_name, read, true)? {
        for (labels, cs) in series_of(ctx, set, metric_name, read)? {
            let mut next = grid.at_or_after(grid.start_ns);
            let points = std::iter::from_fn(move || loop {
                let t = next?;
                #[cfg(test)]
                BARE_COUNTER_POINTS.with(|n| n.set(n.get() + 1));
                match cs.raw_at(t) {
                    Some((v, interpolated)) => {
                        next = grid.after(t);
                        return Some(Point {
                            interpolated,
                            ..Point::at(t, v)
                        });
                    }
                    // No value up to the next row: none before the first
                    // row or in a gap, and none at all past the last.
                    None => next = cs.row_after(t).and_then(|r| grid.at_or_after(r)),
                }
            });
            series.push(LabeledSeries::new(labels, points));
        }
    }
    Ok(Built::Series {
        series,
        metric_name: Some(metric_name),
        metric_name_for_error: Some(metric_name.to_string()),
    })
}

/// A bare selector of counter `name` inside the subquery of `rate`, `irate`
/// or `increase` ([`CounterValues::Adjusted`]): each series read as its own
/// increase so far ([`per_source::counter_series`]) at every point of the
/// grid, from the rows [`build_unheld_counter`] reads, so a restart adds
/// nothing and copies of one process count once. Series of one label set
/// from several parts are summed, in the order the parts are read. The
/// points are produced as they are read.
fn build_adjusted_counter<'a, 'expr>(
    ctx: &Ctx<'a>,
    sel: &'expr parser::VectorSelector,
    metric_name: &'expr str,
    read: CounterRead,
) -> Result<Built<'a>, QueryError>
where
    'expr: 'a,
{
    let grid = Grid::of(ctx);
    let mut order: Vec<crate::labels::Labels> = Vec::new();
    let mut parts: std::collections::HashMap<
        crate::labels::Labels,
        Vec<per_source::CounterSeries>,
    > = std::collections::HashMap::new();
    for set in counter_sets(ctx, sel, metric_name, read, false)? {
        for (labels, cs) in series_of(ctx, set, metric_name, read)? {
            match parts.get_mut(&labels) {
                Some(acc) => acc.push(cs),
                None => {
                    order.push(labels.clone());
                    parts.insert(labels, vec![cs]);
                }
            }
        }
    }
    let series: SeriesSet<'a> = order
        .into_iter()
        .map(|labels| {
            let parts = parts.remove(&labels).expect("listed");
            let points = grid.points().map(move |t| {
                #[cfg(test)]
                BARE_COUNTER_POINTS.with(|n| n.set(n.get() + 1));
                let mut parts = parts.iter();
                let first = parts.next().map_or(0.0, |cs| cs.increase_at(t));
                Point::at(t, parts.fold(first, |v, cs| v + cs.increase_at(t)))
            });
            LabeledSeries::new(labels, points)
        })
        .collect();
    Ok(Built::Series {
        series,
        metric_name: Some(metric_name),
        metric_name_for_error: Some(metric_name.to_string()),
    })
}

/// A selector's `offset` and `@`: a leaf with them is evaluated, at each
/// evaluation time `t`, at `t - offset`, or at the `@` time less the
/// offset, and stamped `t` ([`build_shifted`]).
struct Shift {
    /// The offset in nanoseconds, positive looking back.
    offset_ns: i128,
    at: Option<parser::AtModifier>,
}

impl Shift {
    /// `sel`'s modifiers; `None` when it has neither.
    fn of(sel: &parser::VectorSelector) -> Option<Shift> {
        if sel.offset.is_none() && sel.at.is_none() {
            return None;
        }
        let ns = |d: &std::time::Duration| i128::try_from(d.as_nanos()).unwrap_or(i128::MAX);
        let offset_ns = match &sel.offset {
            None => 0,
            Some(parser::Offset::Pos(d)) => ns(d),
            Some(parser::Offset::Neg(d)) => -ns(d),
        };
        Some(Shift {
            offset_ns,
            at: sel.at.clone(),
        })
    }

    /// The `@` time in nanoseconds since the epoch: `start()` and `end()`
    /// are the query's ([`Ctx::query_bounds_ns`]), inside a subquery too.
    fn at_ns(&self, ctx: &Ctx<'_>) -> Option<i128> {
        let (start, end) = ctx.query_bounds_ns;
        Some(match self.at.as_ref()? {
            parser::AtModifier::Start => i128::from(start),
            parser::AtModifier::End => i128::from(end),
            parser::AtModifier::At(t) => match t.duration_since(std::time::UNIX_EPOCH) {
                Ok(d) => i128::try_from(d.as_nanos()).unwrap_or(i128::MAX),
                Err(e) => -i128::try_from(e.duration().as_nanos()).unwrap_or(i128::MAX),
            },
        })
    }
}

/// `p`, read at `p.t`, stamped at `t`: its acquisition edges move with it,
/// so they sit relative to `t` as the read sat relative to `p.t`, and a
/// binary op against an unshifted operand keeps its band.
fn restamp(p: Point, t: u64) -> Point {
    let by = t as f64 - p.t as f64;
    Point {
        t,
        edges: p.edges.map(|e| super::RateEdges {
            left: (e.left.0 + by, e.left.1 + by),
            right: (e.right.0 + by, e.right.1 + by),
        }),
        ..p
    }
}

/// `leaf`, whose selector `sel` has an `offset` or an `@` ([`Shift`]), read
/// in a context moved to the times it reads, its points stamped at the
/// query's times ([`restamp`]). With `offset` alone, the range moves back
/// by the offset and each point forward by it, as it streams. With `@`, the
/// leaf is read as an instant query at the `@` time less the offset, and
/// each series' value there is its value at every evaluation time: the
/// instant read is collected, one point or a few per series, and the
/// evaluation times are shared among the series.
fn build_shifted<'a, 'e>(
    ctx: &Ctx<'a>,
    leaf: Leaf<'e>,
    sel: &parser::VectorSelector,
) -> Result<Built<'a>, QueryError>
where
    'e: 'a,
{
    let shift = Shift::of(sel).expect("build_shifted takes a selector with offset or @");
    let at = shift.at_ns(ctx);
    let ns = |t: i128| u64::try_from(t).ok();
    let mut moved = ctx.clone();
    match at {
        Some(at) => {
            let Some(t) = ns(at - shift.offset_ns) else {
                return Ok(shifted_empty(leaf));
            };
            moved.start_ns = t;
            moved.end_ns = t;
            moved.eval_timestamps = None;
            moved.instant = true;
        }
        None => {
            let back = |t: u64| ns(i128::from(t) - shift.offset_ns);
            let Some(end) = back(ctx.end_ns) else {
                return Ok(shifted_empty(leaf));
            };
            // A start moved before time 0 reads from 0; one moved past the
            // last nanosecond is after the end, which holds no time.
            moved.start_ns = match i128::from(ctx.start_ns) - shift.offset_ns {
                t if t < 0 => 0,
                t => match ns(t) {
                    Some(t) if t <= end => t,
                    _ => return Ok(shifted_empty(leaf)),
                },
            };
            moved.end_ns = end;
            moved.eval_timestamps = ctx
                .eval_timestamps
                .as_ref()
                .map(|points| points.iter().filter_map(|&t| back(t)).collect());
        }
    }
    let built = match leaf {
        Leaf::Call(call) => build_call(&moved, call)?,
        Leaf::Selector(sel) => build_vector_selector_with(&moved, sel, false)?,
        Leaf::SampleTimes(sel) => build_vector_selector_with(&moved, sel, true)?,
    };
    let offset_ns = shift.offset_ns;
    let read_end = moved.end_ns;
    let times: Option<std::sync::Arc<[u64]>> = at.map(|_| eval_times(ctx).into());
    // Each series' points stamped at the query's times: under `@`, its last
    // value at every evaluation time, and none when it has no value there;
    // otherwise each point `offset` later.
    let restamped = |points: Box<dyn Iterator<Item = Point> + 'a>| -> Option<Box<dyn Iterator<Item = Point> + 'a>> {
        match &times {
            Some(times) => {
                let last = points.filter(|p| !p.timing && p.t <= read_end).last()?;
                let times = times.clone();
                Some(Box::new(
                    (0..times.len()).map(move |i| restamp(last, times[i])),
                ))
            }
            None => Some(Box::new(points.filter_map(move |p| {
                let t = u64::try_from(i128::from(p.t) + offset_ns).ok()?;
                Some(restamp(p, t))
            }))),
        }
    };
    Ok(match built {
        Built::Series {
            series,
            metric_name,
            metric_name_for_error,
        } => Built::Series {
            series: series
                .into_iter()
                .filter_map(|ls| {
                    restamped(ls.iter).map(|iter| LabeledSeries {
                        labels: ls.labels,
                        iter,
                    })
                })
                .collect(),
            metric_name,
            metric_name_for_error,
        },
        Built::Scalar(v) => Built::Scalar(v),
        Built::ScalarAt(points) => Built::ScalarAt(
            restamped(Box::new(points.into_iter()))
                .map(Iterator::collect)
                .unwrap_or_default(),
        ),
        Built::Materialized { result, name } => Built::Materialized { result, name },
    })
}

/// [`build_shifted`]'s result where the moved range is before the epoch:
/// no series.
fn shifted_empty<'a>(leaf: Leaf<'a>) -> Built<'a> {
    Built::Series {
        series: Vec::new(),
        metric_name: leaf.metric(),
        metric_name_for_error: None,
    }
}

/// A leaf a process group's members are read for one by one.
#[derive(Clone, Copy)]
enum Leaf<'e> {
    Call(&'e parser::Call),
    Selector(&'e parser::VectorSelector),
    /// A selector whose points' values are their samples' times, for
    /// `timestamp` ([`build_vector_selector_with`]'s `sample_times`).
    SampleTimes(&'e parser::VectorSelector),
}

impl<'e> Leaf<'e> {
    /// The metric the leaf reads.
    fn metric(self) -> Option<&'e str> {
        match self {
            Leaf::Call(call) => match range_arg(call) {
                Some(Expr::MatrixSelector(sel)) => sel.vs.name.as_deref(),
                _ => None,
            },
            Leaf::Selector(sel) | Leaf::SampleTimes(sel) => sel.name.as_deref(),
        }
    }

    /// What a point of the leaf reads (`per_source::Window`).
    fn window(self, mode: RateMode) -> Window {
        let raw = matches!(mode, RateMode::Raw);
        match self {
            Leaf::Call(call) => {
                let range = match range_arg(call) {
                    Some(Expr::MatrixSelector(sel)) => crate::time::duration_nanos(sel.range),
                    _ => 0,
                };
                match (call.func.name, raw) {
                    ("irate", false) => Window::Step,
                    ("irate", true) => Window::Point,
                    _ => Window::Range(range),
                }
            }
            Leaf::Selector(_) | Leaf::SampleTimes(_) if raw => Window::Point,
            Leaf::Selector(_) | Leaf::SampleTimes(_) => Window::Stale,
        }
    }

    /// Whether the leaf reads `name` as a counter in `source`.
    fn reads_counter(self, source: &dyn DataSource, name: &str) -> bool {
        match self {
            Leaf::Call(call) => match call.func.name {
                "rate" | "irate" | "increase" => true,
                "deriv" => source.counter_names().iter().any(|n| n == name),
                // `gauge_or_counter_values` reads a gauge where there is one.
                f if is_range_fn(f) => !source.gauge_names().iter().any(|n| n == name),
                _ => false,
            },
            Leaf::Selector(_) | Leaf::SampleTimes(_) => false,
        }
    }

    /// Whether `source` holds `name` as the kind the leaf reads, so reading
    /// it can give series rather than "not found" or "wrong kind".
    fn held_by(self, source: &dyn DataSource, name: &str) -> bool {
        let counter = || source.counter_names().iter().any(|n| n == name);
        let gauge = || source.gauge_names().iter().any(|n| n == name);
        match self {
            Leaf::Call(call) => match call.func.name {
                "rate" | "irate" | "increase" => counter(),
                "deriv" => counter() || gauge(),
                f if is_range_fn(f) => counter() || gauge(),
                _ => gauge(),
            },
            Leaf::Selector(_) | Leaf::SampleTimes(_) => gauge(),
        }
    }

    fn build<'a>(self, ctx: &Ctx<'a>) -> Result<Built<'a>, QueryError>
    where
        'e: 'a,
    {
        match self {
            Leaf::Call(call) => build_call(ctx, call),
            Leaf::Selector(sel) => build_vector_selector(ctx, sel),
            Leaf::SampleTimes(sel) => build_vector_selector_with(ctx, sel, true),
        }
    }
}

/// `leaf`'s series over sources some of which form process groups: the
/// recordings of one member as one evaluation, and each group's members one
/// by one, combined per series (S9, [`per_source`]).
fn build_per_source<'a, 'e>(
    ctx: &Ctx<'a>,
    groups: &'a SourceGroups,
    leaf: Leaf<'e>,
) -> Result<Built<'a>, QueryError>
where
    'e: 'a,
{
    if let Leaf::Call(call) = leaf {
        if let Some((series, _)) = batch_rates(ctx, call, None) {
            return Ok(Built::Series {
                series,
                metric_name: leaf.metric(),
                metric_name_for_error: leaf.metric().map(str::to_string),
            });
        }
    }
    let Some(name) = leaf.metric() else {
        // The errors the single-source path gives these shapes.
        return Err(match leaf {
            Leaf::Call(call) => match range_arg(call) {
                None => QueryError::Unsupported(format!(
                    "function {} requires arguments",
                    call.func.name
                )),
                Some(Expr::MatrixSelector(_)) => {
                    QueryError::ParseError("Matrix selector missing name".to_string())
                }
                Some(_) => QueryError::Unsupported(format!(
                    "function {} requires a matrix-selector argument",
                    call.func.name
                )),
            },
            Leaf::Selector(_) | Leaf::SampleTimes(_) => {
                QueryError::ParseError("Vector selector missing name".to_string())
            }
        });
    };
    let collect = |built: Built<'_>| -> Vec<(crate::labels::Labels, Vec<super::Point>)> {
        match built {
            Built::Series { series, .. } => series
                .into_iter()
                .map(|ls| (ls.labels, ls.iter.collect()))
                .collect(),
            Built::Scalar(_) | Built::ScalarAt(_) | Built::Materialized { .. } => Vec::new(),
        }
    };
    let mut out: Vec<(crate::labels::Labels, Vec<super::Point>)> = Vec::new();
    // A recording that does not hold the leaf's metric as the kind it reads
    // adds no series and is not read: read alone, it would answer "not
    // found" for a name other recordings hold. When none holds it, the
    // whole source answers, with the error a single source would give.
    let held = |source: &dyn DataSource| leaf.held_by(source, name);
    let any = groups.parts.iter().any(|p| match p {
        per_source::Part::Single(s) => held(s.as_ref()),
        per_source::Part::Group(members) => members.iter().any(|m| held(m.source.as_ref())),
    });
    if !any {
        out.extend(collect(leaf.build(&ctx.over(ctx.source))?));
    }
    let window = leaf.window(ctx.rate_mode);
    let step_ns = ctx.step_ns;
    let eval = ctx.eval_timestamps.clone();
    let window_ns = move |t: u64, interval_ns: u64| -> u64 {
        match window {
            Window::Range(r) => r,
            Window::Step => match &eval {
                Some(points) => {
                    let i = points.partition_point(|&p| p < t);
                    i.checked_sub(1).map_or(step_ns, |j| t - points[j])
                }
                None => step_ns,
            },
            Window::Stale => step_ns.max(interval_ns),
            Window::Point => 0,
        }
    };
    for part in groups.parts.iter().filter(|_| any) {
        let members: Vec<&per_source::Member> = match part {
            per_source::Part::Single(source) => {
                if held(source.as_ref()) {
                    out.extend(collect(leaf.build(&ctx.over(source.as_ref()))?));
                }
                continue;
            }
            per_source::Part::Group(members) => {
                members.iter().filter(|m| held(m.source.as_ref())).collect()
            }
        };
        // A range function that reads a window's values as they are
        // (`resets`, `changes`, `delta`, `predict_linear`, `deriv`, `idelta`
        // and the `*_over_time` functions) reads each source's epochs as one
        // member, so a window spanning a restart holds the rows on both
        // sides of it, as Prometheus reads them. `rate`, `irate` and
        // `increase` keep each epoch apart: a restart is a counter reset.
        // Different sources are still members apart, one answering each
        // point.
        let joined: Vec<per_source::Member>;
        let members: Vec<&per_source::Member> = match leaf {
            Leaf::Call(call) if joins_epochs(call.func.name) => {
                joined = per_source::join_epochs(&members);
                joined.iter().collect()
            }
            _ => members,
        };
        if members.is_empty() {
            continue;
        }
        let interval_ns = |m: &per_source::Member| -> u64 {
            let s = if leaf.reads_counter(m.source.as_ref(), name) {
                m.source.counter_interval(name)
            } else {
                m.source.gauge_interval(name)
            };
            (s * 1e9) as u64
        };
        // S3's rank: finest first, then the tie rule (`Member::cmp_ties`).
        let mut ranked: Vec<(u64, &per_source::Member)> =
            members.iter().map(|m| (interval_ns(m), *m)).collect();
        ranked.sort_by(|(ia, a), (ib, b)| {
            ia.cmp(ib).then_with(|| a.cmp_ties(b)).then(a.lo.cmp(&b.lo))
        });
        if let Some(range_ns) = group_increase_range(ctx, leaf).filter(|_| ranked.len() > 1) {
            let selection = match leaf {
                Leaf::Call(call) => match call.args.args.first().map(|a| &**a) {
                    Some(Expr::MatrixSelector(sel)) => Selection::new(Some(name), &sel.vs.matchers),
                    _ => unreachable!("group_increase_range takes a matrix selector"),
                },
                Leaf::Selector(_) | Leaf::SampleTimes(_) => {
                    unreachable!("group_increase_range takes a call")
                }
            };
            let times: Vec<u64> = match &ctx.eval_timestamps {
                Some(points) => points
                    .iter()
                    .copied()
                    .filter(|t| (ctx.start_ns..=ctx.end_ns).contains(t))
                    .collect(),
                None if ctx.step_ns == 0 => vec![ctx.start_ns],
                None => (ctx.start_ns..=ctx.end_ns)
                    .step_by(usize::try_from(ctx.step_ns).unwrap_or(usize::MAX))
                    .collect(),
            };
            let (Some(&first), Some(&last)) = (times.first(), times.last()) else {
                continue;
            };
            let rows: Vec<super::group_increase::MemberRows> = ranked
                .iter()
                .map(|&(interval_ns, m)| {
                    let mut rows = group_increase_rows(
                        m,
                        name,
                        &selection,
                        (first, last),
                        range_ns,
                        interval_ns,
                    );
                    rows.before_restart = m.epoch_edges(members.iter().copied()).before_restart;
                    rows
                })
                .collect();
            // Whether a series is held is decided from these rows. One
            // held at a row before the first time is evaluated there, so
            // its window starts earlier than these rows: each member reads
            // it again, from where an instant there would, up to where its
            // first read starts. Those rows give only its held points, at
            // the times these rows give no point; its other points come
            // from these rows alone, as without a hold.
            let mut holds = super::group_increase::holds(&rows, ctx.end_ns);
            let early: std::collections::HashMap<crate::labels::Labels, u64> = holds
                .iter()
                .filter(|(_, &at)| at < first)
                .map(|(labels, &at)| (labels.clone(), at))
                .collect();
            holds.retain(|labels, _| !early.contains_key(labels));
            let mut held_rows: Vec<super::group_increase::MemberRows> = Vec::new();
            if let Some(&at) = early.values().min() {
                for (&(interval_ns, m), member) in ranked.iter().zip(rows.iter()) {
                    let mut series: Vec<(crate::labels::Labels, Vec<crate::types::CounterSample>)> =
                        member
                            .series
                            .iter()
                            .filter(|(labels, _)| early.contains_key(labels))
                            .cloned()
                            .collect();
                    let read_from = group_increase_from(m, first, range_ns, interval_ns);
                    let from = group_increase_from(m, at, range_ns, interval_ns);
                    if from < read_from {
                        for (_, labels, mut before) in
                            group_increase_streams(m, name, &selection, from, read_from - 1)
                        {
                            let Some(&held) = early.get(&labels) else {
                                continue;
                            };
                            let start = group_increase_from(m, held, range_ns, interval_ns);
                            before.retain(|x| x.ts >= start);
                            if before.is_empty() {
                                continue;
                            }
                            match series.iter_mut().find(|(l, _)| *l == labels) {
                                Some((_, samples)) => {
                                    before.append(samples);
                                    *samples = before;
                                }
                                None => series.push((labels, before)),
                            }
                        }
                    }
                    held_rows.push(super::group_increase::MemberRows {
                        epoch: member.epoch.clone(),
                        interval_ns: member.interval_ns,
                        before_restart: member.before_restart,
                        series,
                    });
                }
            }
            let mut series = super::group_increase::increase(rows, &times, range_ns, &holds, false);
            if !early.is_empty() {
                let held =
                    super::group_increase::increase(held_rows, &times, range_ns, &early, true);
                for (labels, points) in held.into_iter().filter(|(_, p)| !p.is_empty()) {
                    match series.iter_mut().find(|(l, _)| *l == labels) {
                        Some((_, have)) => {
                            let at: std::collections::HashSet<u64> =
                                have.iter().map(|p| p.t).collect();
                            have.extend(points.into_iter().filter(|p| !at.contains(&p.t)));
                            have.sort_by_key(|p| p.t);
                        }
                        None => series.push((labels, points)),
                    }
                }
            }
            out.extend(series);
            continue;
        }
        // Every member is read over the whole range: a grid point
        // interpolates between rows on either side of its window's edges,
        // however far apart they are, so a narrower read can change a point.
        let mut evaluated = Vec::with_capacity(ranked.len());
        // A grid `rate`, `irate` or `increase` of a series with no row after
        // the end is held past its last row for the series' own spacing, not
        // one interval ([`per_source::MemberSeries::held`]).
        let holds_past = ctx.rate_mode == RateMode::Grid
            && matches!(leaf, Leaf::Call(call) if matches!(call.func.name, "rate" | "irate" | "increase"));
        for (interval_ns, m) in ranked {
            let tap = Tap::new(m.source.clone(), m.lo, m.hi).with_context(m.raw.clone());
            let ended = per_source::Ended::default();
            // Each series' first row after the end is read from the member's
            // source within its span, not through `tap`: S3 bounds the rows
            // past a read that decide coverage, and the tap would take it as
            // one of them.
            let member = Ctx {
                next_source: Some((m.source.as_ref(), (m.lo, m.hi))),
                ended: holds_past.then_some(&ended),
                epoch: m.epoch_edges(members.iter().copied()),
                ..ctx.over(&tap)
            };
            let series = collect(leaf.build(&member)?);
            evaluated.push(MemberSeries::new(series, tap.take_rows(), interval_ns).held(&ended));
        }
        out.extend(per_source::combine(
            evaluated,
            &window_ns,
            matches!(ctx.rate_mode, RateMode::Raw),
            matches!(leaf, Leaf::Selector(_) | Leaf::SampleTimes(_)),
        ));
    }
    let metric_name = match leaf {
        Leaf::Call(call) if call.func.name == "deriv" => Some("deriv"),
        Leaf::Call(call) if is_range_fn(call.func.name) => None,
        _ => Some(name),
    };
    Ok(Built::Series {
        series: out
            .into_iter()
            .map(|(labels, points)| LabeledSeries::new(labels, points.into_iter()))
            .collect(),
        metric_name,
        metric_name_for_error: Some(name.to_string()),
    })
}

/// The `[range]` of `leaf` when it is a grid `increase` of a matrix
/// selector, which over a group of several members is evaluated by
/// [`super::group_increase`]. An `offset` or `@` is applied around it
/// ([`build_shifted`]).
fn group_increase_range(ctx: &Ctx<'_>, leaf: Leaf<'_>) -> Option<u64> {
    let Leaf::Call(call) = leaf else {
        return None;
    };
    if call.func.name != "increase" || !matches!(ctx.rate_mode, RateMode::Grid) {
        return None;
    }
    match call.args.args.first().map(|a| &**a) {
        Some(Expr::MatrixSelector(sel)) => Some(crate::time::duration_nanos(sel.range)),
        _ => None,
    }
}

/// Where member `m`'s rows are read from for a group `increase` over
/// `[range]` at `start_ns` (or from `start_ns` on): the `[range]` and two
/// reaches before it, within its span.
fn group_increase_from(
    m: &per_source::Member,
    start_ns: u64,
    range_ns: u64,
    interval_ns: u64,
) -> u64 {
    let reach = crate::batch_rate::interval_reach(interval_ns as f64 / 1e9);
    start_ns
        .saturating_sub(range_ns.saturating_add(reach.saturating_mul(2)))
        .max(m.lo)
}

/// Member `m`'s samples of each series of counter `name` that `selection`
/// selects, from `from` to `to` and within its span.
fn group_increase_streams(
    m: &per_source::Member,
    name: &str,
    selection: &Selection,
    from: u64,
    to: u64,
) -> Vec<(u64, crate::labels::Labels, Vec<crate::types::CounterSample>)> {
    let to = to.min(m.hi);
    match (from <= to)
        .then(|| m.source.counter_streams(name, &selection.filter, from, to))
        .flatten()
    {
        Some(streams) => streams
            .into_iter()
            .filter(|s| selection.selects(&s.labels))
            .map(|s| {
                let samples = s
                    .samples
                    .filter(|x| (m.lo..=m.hi).contains(&x.ts))
                    .collect();
                (s.source, s.labels, samples)
            })
            .collect(),
        None => Vec::new(),
    }
}

/// Member `m`'s samples of counter `name` for a group `increase` over
/// `[range]` evaluated from `start_ns` to `end_ns`: its rows from
/// [`group_increase_from`] to the end, and each series' first row after
/// the end (`next_samples`). Whether another epoch follows it is set by
/// the caller, which knows the other members.
fn group_increase_rows(
    m: &per_source::Member,
    name: &str,
    selection: &Selection,
    (start_ns, end_ns): (u64, u64),
    range_ns: u64,
    interval_ns: u64,
) -> super::group_increase::MemberRows {
    let from = group_increase_from(m, start_ns, range_ns, interval_ns);
    let mut series = group_increase_streams(m, name, selection, from, end_ns);
    let next = next_samples(
        m.source.as_ref(),
        name,
        &selection.filter,
        (m.lo, m.hi),
        end_ns,
        series.iter().map(|(source, l, _)| (*source, l)),
    );
    for ((_, _, samples), next) in series.iter_mut().zip(next) {
        samples.extend(next);
    }
    super::group_increase::MemberRows {
        epoch: m.epoch.clone(),
        interval_ns,
        before_restart: false,
        series: series.into_iter().map(|(_, l, s)| (l, s)).collect(),
    }
}

#[cfg(test)]
mod depth_tests {
    use super::join_depth;

    /// Aggregations and operators between two series sets count; a scalar
    /// operand and a function do not.
    #[test]
    fn join_depth_counts_nested_joins() {
        for (query, depth) in [
            ("rate(x[1m])", 0),
            ("x * 2", 0),
            ("sum(x)", 1),
            ("a + b", 1),
            ("2 * (a + b)", 1),
            ("(a + b) + c", 2),
            ("sum(a + b) + c", 3),
            ("sum(irate(x[1m])) / sum(irate(y[1m]))", 2),
        ] {
            let expr = promql_parser::parser::parse(query).unwrap();
            assert_eq!(join_depth(&expr), depth, "{query}");
        }
    }
}

#[cfg(test)]
mod adjust_tests {
    use super::adjust;
    use crate::labels::Labels;

    /// A value of the increase so far below the one before it (the
    /// rounding of a float sum) is raised to it, so a function of the
    /// subquery does not read it as a reset; an infinite one gives no
    /// point; a point is interpolated where either evaluation's is.
    #[test]
    fn adjust_raises_a_value_below_the_one_before() {
        let labels = Labels::default();
        let ts = vec![0, 5, 10, 15, 20];
        let mut series = vec![(
            labels.clone(),
            ts.clone(),
            vec![0.0; 5],
            vec![false, true, false, false, false],
        )];
        let mut next = vec![Some((25, 0.0, false))];
        let below = 1e17_f64.next_down();
        let values = vec![(
            labels,
            vec![0, 5, 10, 15, 20, 25],
            vec![1e17, below, 1e17 + 16.0, f64::INFINITY, 1e17 + 32.0, 1e17],
            vec![false, false, true, false, false, false],
        )];
        adjust(&mut series, &mut next, values);
        let (_, ts, vs, fs) = &series[0];
        assert_eq!(ts, &vec![0, 5, 10, 20]);
        assert_eq!(vs, &vec![1e17, 1e17, 1e17 + 16.0, 1e17 + 32.0]);
        assert_eq!(fs, &vec![false, true, true, false]);
        assert_eq!(next[0], Some((25, 1e17 + 32.0, false)));
    }
}

#[cfg(test)]
mod interval_tests {
    use super::stream_intervals;
    use crate::labels::Labels;
    use crate::types::{CounterSample, CounterStream, CounterValue};

    /// A stream of `labels` with `interval` and rows at `ts`.
    fn stream(labels: &Labels, interval: f64, ts: &[u64]) -> CounterStream<'static> {
        let samples: Vec<CounterSample> = ts
            .iter()
            .map(|&ts| CounterSample {
                ts,
                value: CounterValue::Int(ts),
                window: None,
            })
            .collect();
        CounterStream {
            labels: labels.clone(),
            windowed: false,
            float: false,
            interval: Some(interval),
            source: 0,
            samples: Box::new(samples.into_iter()),
        }
    }

    /// Equal counts match by order. Where `counters` leaves out a series
    /// with no row in the read, the streams with no row in `[lo, hi]` (none,
    /// or only outside it) are dropped, so the series takes its own
    /// stream's interval whichever order the streams come in. Where the
    /// counts still differ, each series takes the longest interval left.
    #[test]
    fn a_series_takes_its_own_streams_interval() {
        let x = Labels::from([("arm", "x")]);
        let z = Labels::from([("arm", "z")]);
        let read = (100, 200);
        let series = |sets: &[(&Labels, &[u64])]| -> Vec<CounterStream<'static>> {
            sets.iter().map(|(l, ts)| stream(l, 0.0, ts)).collect()
        };

        // Two of x read, in the streams' order, beside z.
        let got = stream_intervals(
            Some(vec![
                stream(&x, 1.0, &[150]),
                stream(&z, 5.0, &[150]),
                stream(&x, 30.0, &[180]),
            ]),
            &series(&[(&x, &[150]), (&z, &[150]), (&x, &[180])]),
            read,
        );
        assert_eq!(got, vec![Some(1.0), Some(5.0), Some(30.0)]);

        // One of x read: the other stream has no row, or rows only outside
        // the read, in either order.
        for other in [&[][..], &[50, 250][..]] {
            for reversed in [false, true] {
                let mut streams = vec![stream(&x, 1.0, &[150]), stream(&x, 30.0, other)];
                if reversed {
                    streams.reverse();
                }
                let got = stream_intervals(Some(streams), &series(&[(&x, &[150])]), read);
                assert_eq!(got, vec![Some(1.0)], "other {other:?}, reversed {reversed}");
            }
        }

        // A kept stream whose only row is at an edge of the read, beside one
        // whose rows lie just outside it, in either order.
        for edge in [100, 200] {
            for reversed in [false, true] {
                let mut streams = vec![stream(&x, 1.0, &[edge]), stream(&x, 30.0, &[99, 201])];
                if reversed {
                    streams.reverse();
                }
                let got = stream_intervals(Some(streams), &series(&[(&x, &[edge])]), read);
                assert_eq!(got, vec![Some(1.0)], "edge {edge}, reversed {reversed}");
            }
        }

        // Listings that still disagree: the longest left.
        let got = stream_intervals(
            Some(vec![stream(&x, 1.0, &[150]), stream(&x, 30.0, &[160])]),
            &series(&[(&x, &[150])]),
            read,
        );
        assert_eq!(got, vec![Some(30.0)]);
    }
}
