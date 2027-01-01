//! Arrow-native PromQL query engine for metriken parquet files.
//!
//! Two metric sources implement the [`MetricsSource`] trait:
//!
//! * [`ParquetReader`] — streams row groups on demand from a parquet
//!   file (open with [`ParquetReader::open`]) or in-memory bytes
//!   ([`ParquetReader::open_bytes`], used by the WASM viewer).
//!   Resident memory is `O(active row group + parquet metadata)`,
//!   not `O(file size)`.
//! * [`MemoryStore`] — in-memory source for live agent polling.
//!   Available with the `ingest` feature flag; ingests
//!   `metriken_model::Snapshot` values.
//!
//! Queries go through the source's [`MetricsSource::query_range`]
//! method, which parses a PromQL expression, dispatches recognised
//! shapes to a streaming iterator pipeline, and returns
//! Prometheus-compatible `MatrixSample` JSON.
//!
//! For multi-file (k-way merge) or per-file label injection, see
//! [`ParquetBuilder`].
//!
//! An optional shared [`BufferPool`](metriken_storage::BufferPool) caches decoded blocks across
//! queries; attach it to any source with `.with_pool(...)`. The pool
//! is process-wide and LRU-evicted by byte budget.
//!
//! # Functions whose values depend on row spacing
//!
//! * `avg_over_time(g[r])` at `t` is the mean of the gauge's samples stamped
//!   in `[t − r, t]`, both ends included (Prometheus 3 leaves out a sample
//!   at exactly `t − r`), each counted once, as in Prometheus. It is not
//!   weighted by how long each value held: over a window holding rows 100 ms
//!   apart and rows 1 s apart, each fine row weighs as much as each coarse
//!   one.
//! * `min_over_time`, `max_over_time`, `sum_over_time`, `count_over_time`,
//!   `last_over_time`, `present_over_time`, `stdvar_over_time`,
//!   `stddev_over_time` and `quantile_over_time(q, g[r])` aggregate the same
//!   samples of a gauge; a counter is refused, as for `avg_over_time`.
//!   Variances are the population's. A quantile's `q` must be a number; it
//!   interpolates linearly between ranks, with NaN values sorting first.
//!   Sums, means and variances are computed as Prometheus computes them.
//!   Each keeps the metric name, as `rate` does here; Prometheus keeps it
//!   only for `last_over_time` (and `first_over_time`, which this engine
//!   does not evaluate).
//! * `delta(v[r])`, `changes(v[r])`, `resets(v[r])` and
//!   `predict_linear(v[r], s)` read the samples of a gauge, or of a counter
//!   as stored (no reset handling), in `[t − r, t]` as `avg_over_time`
//!   does, and drop the metric name. `delta` is the last value less the
//!   first, scaled to the window as Prometheus's `extrapolatedRate` scales
//!   a gauge's: each edge's gap to its sample is added unless it is 1.1
//!   times the mean spacing or more, when half the spacing is added
//!   instead. `predict_linear` evaluates the least-squares line `s` seconds
//!   (a constant: numbers combined with `+ - * / ^ %`) after `t`. Both need two
//!   samples; `changes` and `resets` count over one or more. Over a process
//!   group, a source holding a producer restart is read across it (its
//!   epochs as one member), so a window spanning the restart sees the drop
//!   at it. `deriv`, `idelta` and the `*_over_time` functions read across a
//!   restart the same way; `rate`, `irate` and `increase` do not, and take a
//!   restart as a counter reset. `absent_over_time(v[r])` is 1 where no
//!   series `v` selects has a sample in the window, labelled as
//!   `absent(v)` is; over a process group it pools every source's samples.
//!   None carries a band.
//! * A `*_over_time` function of a subquery, `f(expr[r:s])`, evaluates
//!   `expr` on the grid at the multiples of `s` and aggregates at `t` the
//!   inner points in `(t − r, t]`, as Prometheus does. Without `s` it is
//!   the query's step (for an instant, the source's interval, at least a
//!   second), where Prometheus uses its evaluation interval. A
//!   `histogram_quantile`'s points, one per row, are taken onto that grid;
//!   the other histogram functions are refused inside a subquery. The
//!   points carry no band and no metric name (Prometheus keeps the name for
//!   `last_over_time`), and are on the grid in raw mode too. A subquery with
//!   `offset` or `@`, of a scalar, or of more than 100,000 inner points per
//!   series is refused, as is a function of a subquery other than these and
//!   the four below. The look-ahead of an enclosing `rate`, `irate`,
//!   `increase` or `deriv` of a subquery (below) does not count toward
//!   them; where a subquery would evaluate more than twice as many points
//!   with it, the enclosing one is evaluated without its look-ahead. That
//!   happens near time 0, where the look-ahead is a whole range of the
//!   enclosing subquery, and at any time where the look-ahead, which
//!   reaches the longest interval of a counter named in it past the range,
//!   is long against the nested step (a 1 s host beside a 300 s host in
//!   `rate(rate(c[5s:2ms])[1m:5s])`). Then a point in a gap at the query's
//!   end can be missing where a query that ends later has it.
//! * `rate`, `irate`, `increase` and `deriv` of a subquery take its inner
//!   points as a counter's samples. `rate` and `increase` read them as over
//!   a selector: interpolated to the window `[t − r, t]`, a decrease a
//!   reset, no extrapolation; the inner grid starts at the multiple of `s`
//!   at or before `t − r − s`. `irate` is the rate between the last two
//!   inner points in `(t − r, t]`, and `deriv` their least-squares slope,
//!   with no reset handling. Inner points further apart than `r` (in whole
//!   steps) end a series' data there: a point is held for less than a step
//!   past it, then none until the next. Each series' next inner point is
//!   looked for up to `r` past the query's end, and a counter's rows are
//!   read as far past either side of what is asked as the decisions below
//!   reach, so a point does not depend on where the query starts or ends,
//!   but for an enclosing look-ahead dropped as above.
//!   A subquery nested in the inner expression is evaluated once over its
//!   grid and that look-ahead, unless that fails: then the grid alone is
//!   evaluated once more, with no look-ahead at any level below and no next
//!   inner point, and an error there is the query's. A look past the
//!   query's end never fails a query; for `rate` and `increase`, the inner
//!   point at the first multiple of `s` at or after the query's end, which
//!   the last window's right edge interpolates to, is not such a look but
//!   part of the grid, so an error there (where `label_replace` gives two
//!   series one label set from that point on) fails the query. A range of
//!   more than 100,000 steps is refused wherever the query is, since the
//!   look-ahead may evaluate a whole range.
//!
//!   Inside the subquery of `rate`, `irate` or `increase`, a bare counter
//!   selector reads each series' own increase so far: 0 before its first
//!   row, rising by the counter's increase between rows (a decrease a
//!   reset), flat after its last. A sum of counters therefore never drops
//!   when a host leaves, restarts or loses a series, as it would read the
//!   raw values as a reset. Each decision about two consecutive rows reads
//!   only rows near them. With `I` the counter's interval in the recording
//!   that holds the series' rows, not the longest of the reader's (for an
//!   archive, the row spacing of the table's first segment; for a parquet
//!   file, its declared interval), two rows are no hole apart when they are
//!   at most `2 × I` apart (between two copies, the larger `I`), and
//!   joined when they are no hole apart or at most `r`, rounded up to whole
//!   steps, and one more step apart (room for late rows). Between joined
//!   rows the counter has points and the increase so far rises by its
//!   increase, interpolated, the points across a hole flagged as
//!   interpolated; between rows not joined it has none and rises by
//!   nothing. Rows much further apart than both `2 × I` and `r` therefore
//!   give no point, in a range query and an instant alike. The rows are read
//!   `max(j, 2 × I) + 2 × I` past either side of the span the inner
//!   expression is evaluated over (its grid, the lookback of a range or more
//!   before it and the look-ahead after it), with `j` that join limit and
//!   `I` the largest of the counter's intervals among the reader's
//!   recordings, or a process group's copies. Across a producer restart
//!   the increase so far rises by nothing. Copies of one process (one
//!   process group) count once: each copy's rows are taken outside the runs
//!   of rows no hole apart of finer copies. Across a hand-over from one copy
//!   to another, or a hole in one copy, the first copy whose own two rows
//!   either side are no hole apart (failing that, joined) gives the increase
//!   across it, pro-rated; where no copy does, a hand-over adds the forward
//!   difference of the two copies' values (at least 0) between copies of
//!   one producer epoch, and nothing otherwise. Where a reader has no
//!   producer epochs (a `ParquetBuilder`), files of one label set are read as
//!   the slices of one recording, a decrease from one to the next a reset;
//!   two such files whose rows up to the query's end overlap in time, past
//!   sharing a row, are refused with an error that suggests
//!   `ParquetBuilder::bytes_labeled`.
//!   Where the inner expression has a point is where it has one over the
//!   counters' raw values, read from those rows. Such a counter may be read
//!   only through `sum` (with `by` or `without`), `+` between two such
//!   expressions with no matching modifier and no `sum`, `label_replace` or
//!   `label_join` above it (whose series might not all have the points the
//!   sum has), `*` or `/` by a positive number, `label_replace`,
//!   `label_join` and parentheses; any other use of it (`avg`, `max`, `-`,
//!   comparisons, `and`, `on`, a function of a subquery of it other than
//!   `rate`, `irate` and `increase`, …) is refused, as is `offset` or `@` on
//!   it: take `rate` of the counter first, as in `sum(rate(c[1m]))`. An
//!   inner expression that reads no bare counter (a gauge,
//!   `sum(rate(c[1m]))`, a nested `rate` of a subquery) is read as it is.
//!   `deriv` reads a bare counter's raw values, on the same points. Under
//!   `rate`, `irate` and `increase`, an infinite inner value gives no
//!   point; `deriv` takes the inner values as they are, so a slope over
//!   values that overflow to infinity may be NaN. A conflict between copies
//!   is reported from the rows read from one row interval before the
//!   subquery's first inner point up to the query's end, as for a selector.
//!   The points carry no band and no metric name. These four functions hold
//!   every counter row they read in memory at once: about 2.7 GB for 300
//!   series of 1 s rows over 24 h, against 0.84 GB for `sum(rate(c[5m]))`.
//! * An unstrided histogram function (`histogram_quantile(q, h)`,
//!   `histogram_quantiles([..], h)`, `histogram_count(h)`, `histogram_sum(h)`,
//!   `histogram_mean(h)`, `histogram_irate(h)`, and `histogram_heatmap(h)`,
//!   which returns a heatmap rather than a matrix) gives one point per row
//!   that holds observations since the previous row, at the row's time, from
//!   each series' delta since its previous row; a row with none gives no
//!   point (`histogram_irate` gives 0, and no point for the first row with a
//!   delta). The query's step does not place the points. A count or a sum
//!   per point therefore scales with the rows' spacing: a histogram
//!   observing 110 a second reads 110 per point over rows 1 s apart and 11
//!   per point over rows 100 ms apart. A point is per
//!   distinct timestamp across the series it pools and holds only the
//!   series with a row at that timestamp, so series whose rows are not
//!   aligned, pooled into one result, give alternating points, each holding
//!   only some of them; with `by (…)` each group's points are at its own
//!   series' rows.
//! * A strided form, with the stride in seconds as the trailing argument
//!   (`histogram_count(h, 15)`, `histogram_quantiles([..], h, 15)`,
//!   `histogram_heatmap(h, 15)`), gives one point per stride window that
//!   holds observations, each row's delta shared among the windows its
//!   interval overlaps. Windows end at multiples of the stride and a point
//!   is stamped at its window's end, so with the stride at the step and a
//!   start that is not a multiple of the step, the points are one per step
//!   but at multiples of the step rather than at `start + k·step`. A window
//!   the rows end inside is stamped at its last row. The windows at the
//!   range's end get each series' share of the interval to its next row
//!   after the end, unless the bucket configuration or scale changes after
//!   the end; every series goes two of its row intervals without a row
//!   across it; or, on a process group, a series' next row is more than 16
//!   of the metric's row intervals after the end. While rows follow the
//!   range's end, the window holding an end that is not a multiple of the
//!   stride gives no point.
//!   (`histogram_irate` and `histogram_quantile` take no stride;
//!   `histogram_quantiles([q], h, s)` is the strided quantile.)
//!
//! A chart over rows whose spacing varies, or over several series with
//! unaligned rows, should use the strided form with the stride at its step.
//!
//! A gauge histogram ([`MetricsSource::gauge_histogram_names`]), whose rows
//! are a state rather than counts since start, is read as a gauge is: the
//! unstrided functions above give one point per step, at `start + k·step`
//! (the start snapped down to a step boundary), from each series' latest
//! row at most the step, or its row interval when longer, before the point,
//! summed bucket by bucket across series. An empty state counts 0 and has
//! no quantile or mean. `histogram_irate`, the strided forms, and `rate`,
//! `irate` or a bare selector given a gauge histogram are refused.
//!
//! ```
//! use metriken_query::{MemoryStore, QueryResult};
//! use metriken_storage::{HistogramSnapshot, Labels};
//!
//! // Rows 1 s apart for ten seconds, then 100 ms apart for ten more; one
//! // bucket, 10 observations a second.
//! let s = 1_000_000_000u64;
//! let mut ts: Vec<u64> = (0..10).map(|i| 1000 * s + i * s).collect();
//! ts.extend((0..=100).map(|i| 1010 * s + i * s / 10));
//! let snaps = ts
//!     .iter()
//!     .map(|t| HistogramSnapshot { index: vec![100], count: vec![(t - 1000 * s) / (s / 10)] })
//!     .collect();
//! let store = MemoryStore::builder().sampling_interval_ms(1000).build();
//! let config = histogram::Config::new(3, 64).unwrap();
//! store.insert_histogram_series("h", Labels::default(), config, ts.clone(), snaps).unwrap();
//!
//! let points = |q: &str| match store.query_range(q, 1001.0, 1020.0, 1.0).unwrap() {
//!     QueryResult::Matrix { result, .. } => result[0].values.clone(),
//!     _ => unreachable!(),
//! };
//! // Unstrided: a point per row after the first, 10 per point over the 1 s
//! // rows and 1 per point over the 100 ms rows.
//! let unstrided = points("histogram_count(h)");
//! assert_eq!(unstrided.len(), ts.len() - 1);
//! assert_eq!((unstrided[0].1, unstrided.last().unwrap().1), (10.0, 1.0));
//! // Strided at the step: a point per second, 10 in each.
//! let strided = points("histogram_count(h, 1)");
//! assert_eq!(strided.len(), 20);
//! assert!(strided.iter().all(|(_, v)| *v == 10.0));
//! ```
//!
//! # Example
//!
//! ```no_run
//! use metriken_query::{MetricsSource, ParquetReader};
//!
//! let reader = ParquetReader::open("metrics.parquet").unwrap();
//! let (start, end) = reader.time_range().unwrap();
//! let _matrix = reader
//!     .query_range("rate(cpu_cycles[1m])", start, end, 1.0)
//!     .unwrap();
//! ```

#[cfg(feature = "archive")]
mod archive;
pub(crate) mod batch_rate;
#[cfg(all(test, feature = "archive"))]
mod conformance;
mod counter_rows;
pub mod display;
#[cfg(feature = "archive")]
mod listed;
#[cfg(test)]
mod long;
pub(crate) mod memory_store;
pub mod parquet;
pub(crate) mod promql;
pub mod scope;
pub mod segmented;
pub(crate) mod time;
pub mod union;

#[cfg(any(test, feature = "fixtures"))]
pub mod fixtures;
#[cfg(test)]
mod lazy_tests;

// The column readers are `metriken-storage`'s.
pub(crate) use metriken_storage::DataSource;
pub(crate) use metriken_storage::{buffer_pool, histogram_stream, labels, memory, scan, types};

#[cfg(feature = "archive")]
pub use archive::eval_timestamps_for;
pub use counter_rows::{CounterMember, CounterRows};
pub use display::{
    bucket_width, nice_bucket_secs, DisplayOptions, DisplayResult, DisplaySeries, EnvPoint, Reducer,
};
pub use memory_store::{MemoryStore, MemoryStoreBuilder};
pub use metriken_storage::CounterValues;
/// metriken-storage's label set: the labels `ParquetBuilder`'s `*_labeled`
/// methods take, and the filter the `*_labels_matching` methods take, one
/// matcher per label as `metriken_storage::MatchOp::encode` writes it.
/// [`selector_filter`] builds a filter.
pub use metriken_storage::Labels;
pub use parquet::{ParquetBuilder, ParquetReader};
pub use promql::{
    referenced_metrics, selector_filter, HistogramHeatmapResult, MatrixSample, Notice, QueryError,
    QueryResult, Sample,
};
pub use scope::{Scope, ScopedSource, SourceRef};
pub use segmented::SegmentedParquetReader;
pub use union::UnionMetricsSource;

/// Where `rate()` / `irate()` / `increase()` points are placed in time.
///
/// `rate(x[r])` at `t` is the increase of the reset-adjusted cumulative
/// counter across `[t − r, t]`, interpolated at both ends, divided by the
/// window's length. The value at `t − r` is interpolated from a sample up
/// to two of the series' interval before it: its table's, where the source
/// sets it on the series (`LabeledSource::with_interval`, as an archive
/// does for each table), else the source's `DataSource::counter_interval`.
/// Where the series has no sample that close before `t − r` (it starts
/// later, or has a gap there), the window starts at the first sample after
/// `t − r` and is shorter than `r`, and with no sample in `(t − r, t)` such
/// a window gives no point. `irate(x[r])` ignores `r`: on the grid its
/// window is one step, and in raw mode it is the gap to the previous
/// sample. On the grid, in a source's producer epoch that follows a
/// restart, a window that starts before the series' first sample in the
/// epoch starts at that sample, as a `rate`'s does, when that sample is no
/// more than four of its interval after the epoch's start; so there an
/// instant (whose step is the source's interval) has a point where a range
/// over a shorter step has one. The epoch starts at its recorded `from_ts`,
/// which the recorder and the msgpack converter write as the restarted
/// process's first row, so in their archives how long the producer was down
/// does not matter. For a series whose first sample comes later in the
/// epoch, as at any series' first sample, whether the first step after that
/// sample has a point depends on the step.
/// `increase(x[r])` is the increase across the same window as
/// `rate(x[r])`, interpolated at both ends: the rate times the window's
/// length, which is `r` except where the window is shorter (the series
/// starts inside it, or has a gap at its start). Unlike Prometheus, it does
/// not extrapolate to the window's start. Over a process group of several
/// members (copies, dumps, or a source with several producer epochs) a grid
/// point is the sum over the window's pieces, each answered by one member
/// as S3 ranks them, with the counter's increase across a stretch no member
/// read where the counter runs on (within a member, or between members of
/// one epoch) and none across a restart; such a point has no band, and one
/// that crosses an unread stretch is interpolated. In raw mode, and with
/// `@`, each point over a group is one member's, as for `rate`. It keeps
/// `__name__`, as `rate` does.
///
/// The value at `t` is interpolated from the samples either side of it, so
/// a grid read takes each series' first sample after the range's end,
/// however far after it is: a point between a series' last sample in the
/// range and the range's end has the value it has inside a longer range.
/// When no sample follows the range's end (the recording ends, the series
/// stops for good, or a scope's span ends first), a point past the series'
/// last sample is held only when that sample is within the series' typical
/// spacing of the range's end: the rate (or the increase) over the same
/// span, ending at that sample. The typical spacing is the median gap
/// between the first nine samples the read takes, which starts some way
/// before the range's start (the window and a few of the series' interval
/// for `rate`), so on a series whose spacing changes (a hole before its
/// last sample, rows that quicken or slow), whether a point is held can
/// depend on where the range starts: an instant and a longer range ending
/// at the same time can differ there, and instants after the last sample
/// can be held, then not, then held again. A `rate` or `irate` over a
/// process group of several members is held past a member's last sample
/// as that member alone would be, when it has no sample after the range's
/// end, and is then the held rate of the member with the latest last
/// sample. A member with a hole over the range's end (a sample after it)
/// answers no point more than one interval of its table past its last
/// sample before the hole.
/// An `increase` over a process group of several members is held past the
/// latest sample any member has when any member with no sample after the
/// range's end would be held past its own last sample, even where another
/// member reads on after a hole over the end, and is then the increase
/// over the window ending at the latest sample any member has at or
/// before the range's end. A point after that member's last sample but
/// before the latest sample any member has is not held, where a `rate` can
/// have one; and where the members end at different times (a finer one
/// after a coarser one), a held `increase` is not the held `rate`, which is
/// the coarser member's, times the window's length. A series whose last
/// sample is further from the end has no points past it, so there a point
/// can differ between a range ending just after the last sample and a
/// longer one. A series of a producer epoch that another of
/// its source follows (the producer restarted) is not held past its last
/// sample in the epoch, whatever the range's end: a range that ends after
/// the restart reads that sample as the series' last in the epoch, and an
/// instant or a range that ends before the restart gives what it gives.
///
/// * [`Grid`](RateMode::Grid) (default): points at each grid tick
///   `t = floor(start/step)·step + k·step`. The grid phase is fixed to the
///   step boundary, so two recordings on the same step share a grid and are
///   directly comparable (A/B). `irate`'s value is attributable to the grid
///   interval `[t − step, t]`.
/// * [`Raw`](RateMode::Raw): points at the series' sample timestamps. `irate`
///   is the rate between each sample and the one before it, with no value
///   when they are further apart than four of the counter's interval. The
///   points of two series are not aligned with one another; for
///   jitter/cadence and single-recording analysis. An aggregation or a
///   binary operator over raw series has a point at every time one of them
///   has one, each series contributing its latest point while it is no
///   older than the gap before it, and at most the hold bound: two steps,
///   or two of the longest interval (`DataSource::counter_interval` and its
///   gauge and histogram counterparts) of a metric the query reads,
///   whichever is longer. A series' first point is held for the bound, and
///   so the hold depends on the step. Every raw read starts twice the bound
///   for each join the query nests, and the function's window, before the
///   range, so which points a result has and their values do not depend on
///   where the range starts, up to floating-point rounding. A rate's band
///   and its interpolated flag treat a gap longer than twice the median
///   spacing of the first nine samples read as a hole, so on a series whose
///   spacing changes they can depend on where the range starts.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Default)]
pub enum RateMode {
    /// Fixed-phase grid. Default.
    #[default]
    Grid,
    /// The series' sample timestamps. Not grid-aligned.
    Raw,
}

/// Query-evaluation options threaded into the streaming engine. Additive and
/// `#[non_exhaustive]`: new knobs can be added without breaking callers, and
/// `QueryOptions::default()` reproduces today's default behavior.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct QueryOptions {
    /// Rate/irate time-alignment mode. See [`RateMode`].
    pub rate_mode: RateMode,
    /// Evaluate at these timestamps instead of on a uniform grid.
    ///
    /// The grid is uniform by default: `start`, `start + step`, … Every value
    /// is therefore produced wherever the grid happens to fall, which is
    /// rarely where a slow source actually took a reading — so its value gets
    /// held or interpolated between real observations, and anything combined
    /// with it inherits that as uncertainty.
    ///
    /// A slow source's readings are not evenly spaced either. Measured on a
    /// real recording, one sampler's rows fell 30 s apart and then 60 s apart,
    /// so no uniform grid can sit on them at any step or phase. Supplying the
    /// timestamps explicitly is the only way to evaluate where the data
    /// is.
    ///
    /// When set, an `irate`'s window is the gap to the preceding timestamp,
    /// so the uniform grid is the case where those gaps are all equal; a
    /// `rate`'s window is its `[range]`.
    ///
    /// Give the timestamps in increasing order. Out of order, a gauge (`g`,
    /// `sum(g)`), `time()` and `max_over_time` keep the order given; `rate`
    /// gives no point at a timestamp before one given earlier; a gauge
    /// histogram function sorts them and evaluates each once.
    pub eval_timestamps: Option<std::sync::Arc<[u64]>>,
    /// Compute `rate`/`irate`/`increase` from one sample stream per series rather than
    /// in one pass over a segmented reader's columns. For samples in
    /// increasing time order the two give the same series and timestamps; an
    /// aggregate's values and bands can differ in the last bits, from
    /// summation order. For comparing the two and for diagnosis.
    pub per_series_rates: bool,
    /// Set by an instant query: a strided histogram call's one window is the
    /// stride ending at the range's end, not one of the windows a range query
    /// lays at multiples of the stride.
    pub(crate) instant: bool,
    /// The sources the query reads; `None` reads every source. See
    /// [`scope`]. Only `ArchiveReader` applies a scope; another source
    /// refuses a query that carries one.
    pub scope: Option<std::sync::Arc<Scope>>,
    /// Match a key that a series and its recording both carry against the
    /// series' own value, and leave the recording's value off the series
    /// (for evaluating a dashboard template a producer or the template
    /// registry wrote for those series). A key only the recording carries
    /// is matched against the recording's value, and the scope, not a
    /// label matcher, chooses the
    /// recordings a query reads. The recording's keys are then not what
    /// tells recordings apart: where the scope (else the archive) holds
    /// more than one read group, every series carries `__recording__`,
    /// one value per read group, and operators pair series by it. With
    /// one read group no series carries `__recording__`. `false` (the
    /// default) gives the recording's value precedence, with the series'
    /// own under `exported_<key>`.
    ///
    /// Without a scope, a matcher on a recording label no longer narrows
    /// the recordings read, so a query that selected one recording by label
    /// is evaluated over every recording: it is refused where a metric is
    /// a different kind in two of them, and is not given one recording's
    /// cross-cadence timestamps. Name the recordings with the scope.
    ///
    /// Applied by `ArchiveReader` range and display queries; any other
    /// source refuses a query that sets it, as it refuses a scope. Which
    /// series carry `__recording__` follows the read groups of the scope
    /// (or the archive) when the archive is opened, sources without rows
    /// included, so a live archive's series gain it when a second source
    /// appears and the reader is reopened.
    pub series_labels: bool,
}

impl QueryOptions {
    /// Construct options selecting a specific [`RateMode`].
    pub fn with_rate_mode(rate_mode: RateMode) -> Self {
        Self {
            rate_mode,
            eval_timestamps: None,
            per_series_rates: false,
            instant: false,
            scope: None,
            series_labels: false,
        }
    }

    /// Compute rates from one stream per series. See
    /// [`QueryOptions::per_series_rates`].
    pub fn with_per_series_rates(mut self, per_series: bool) -> Self {
        self.per_series_rates = per_series;
        self
    }

    /// Evaluate at an explicit timestamp list. See
    /// [`QueryOptions::eval_timestamps`].
    pub fn with_eval_timestamps(mut self, ts: Option<std::sync::Arc<[u64]>>) -> Self {
        self.eval_timestamps = ts;
        self
    }

    /// Read only the sources `scope` names. See [`QueryOptions::scope`].
    pub fn with_scope(mut self, scope: Option<std::sync::Arc<Scope>>) -> Self {
        self.scope = scope;
        self
    }

    /// Give a series' own labels precedence over its recording's. See
    /// [`QueryOptions::series_labels`].
    pub fn with_series_labels(mut self, series_labels: bool) -> Self {
        self.series_labels = series_labels;
        self
    }
}

/// The label sets of `sets` that `filter` matches.
fn matching(
    sets: Vec<std::collections::BTreeMap<String, String>>,
    filter: &metriken_storage::Labels,
) -> Vec<std::collections::BTreeMap<String, String>> {
    sets.into_iter()
        .filter(|set| metriken_storage::Labels::from(set.clone()).matches(filter))
        .collect()
}

/// The one unit of `units` ([`DataSource::metric_units`]), as
/// [`MetricsSource::metric_unit`] answers: `Some` only when it is a single
/// `Some`.
pub(crate) fn one_unit(mut units: Vec<Option<String>>) -> Option<String> {
    match units.len() {
        1 => units.pop().flatten(),
        _ => None,
    }
}

/// Public trait expressing the full read-only capability of a metrics source.
///
/// Implement this trait to expose a uniform interface for PromQL queries,
/// schema introspection, and metadata access over any metrics backend.
///
/// # Example
///
/// ```rust,ignore
/// fn describe<S: MetricsSource>(src: &S) {
///     println!("source: {}", src.source());
///     println!("counters: {:?}", src.counter_names());
/// }
/// ```
pub trait MetricsSource: Send + Sync {
    /// Execute a PromQL range query with the default [`QueryOptions`]
    /// (i.e. [`RateMode::Grid`]). Delegates to
    /// [`query_range_opts`](Self::query_range_opts); implementors override that
    /// one, not this.
    fn query_range(
        &self,
        expr: &str,
        start_s: f64,
        end_s: f64,
        step_s: f64,
    ) -> Result<QueryResult, QueryError> {
        self.query_range_opts(expr, start_s, end_s, step_s, &QueryOptions::default())
    }

    /// Execute a PromQL range query with explicit [`QueryOptions`] (e.g. a
    /// non-default [`RateMode`]). This is the method concrete sources implement;
    /// the non-`_opts` and display variants delegate to it.
    ///
    /// A range whose start is more than 1 µs after its end gives an empty
    /// matrix, with the bounds taken as the times evaluated (one before 0
    /// as 0, one past about 1.8446744074e10 s as that time); an archive
    /// still reports what it checks before evaluating: a query that does
    /// not parse or names no metric it holds, or a metric of different
    /// kinds in the recordings it reads.
    fn query_range_opts(
        &self,
        expr: &str,
        start_s: f64,
        end_s: f64,
        step_s: f64,
        opts: &QueryOptions,
    ) -> Result<QueryResult, QueryError>;

    /// Execute a PromQL range query in display mode: evaluate at `step_s`,
    /// then reduce each result series per `opts` (see [`DisplayOptions`])
    /// into per-bucket boxplots: a median line, a configurable inner band,
    /// and a min/max envelope that keeps short spikes visible.
    ///
    /// Every series is cut into buckets of one width, aligned to multiples
    /// of it: [`bucket_width`]'s width for the query; when
    /// `(end_s - start_s) / opts.budget` exceeds `step_s`, a whole multiple
    /// of `step_s` at least that (see [`bucket_width`] for rounding and
    /// fallbacks). When `(end_s - start_s) /
    /// opts.budget` is at most `step_s`, the width is at most `step_s`, so a
    /// series on the step grid is returned point by point. A bucket holding
    /// one point gives that point at its own time. `opts.budget == 0`, or
    /// `end_s <= start_s`, returns full resolution.
    ///
    /// Only `Matrix` results are reduced (into `Series`); heatmap, scalar
    /// and vector results pass through unchanged. Analysis consumers that
    /// recompute on the data should call [`query_range`](Self::query_range)
    /// instead.
    ///
    /// The default implementation reduces the result of
    /// [`query_range_opts`](Self::query_range_opts). The readers in this
    /// crate reduce each series of a streamed expression as it is collected;
    /// histogram functions are evaluated in full and then reduced. A source
    /// that wraps one of them should forward
    /// [`query_range_display_opts`](Self::query_range_display_opts) to it.
    fn query_range_display(
        &self,
        expr: &str,
        start_s: f64,
        end_s: f64,
        step_s: f64,
        opts: &DisplayOptions,
    ) -> Result<DisplayResult, QueryError> {
        self.query_range_display_opts(expr, start_s, end_s, step_s, opts, &QueryOptions::default())
    }

    /// [`query_range_display`](Self::query_range_display) with explicit
    /// [`QueryOptions`].
    fn query_range_display_opts(
        &self,
        expr: &str,
        start_s: f64,
        end_s: f64,
        step_s: f64,
        opts: &DisplayOptions,
        qopts: &QueryOptions,
    ) -> Result<DisplayResult, QueryError> {
        let result = self.query_range_opts(expr, start_s, end_s, step_s, qopts)?;
        Ok(display::display_from_result(
            result, start_s, end_s, step_s, opts,
        ))
    }

    /// Execute an instant PromQL query at a single timestamp (uses the latest
    /// available timestamp when `time` is `None`).
    fn query(&self, expr: &str, time: Option<f64>) -> Result<QueryResult, QueryError>;

    /// Resolve a PromQL query to the set of physical parquet column names it
    /// touches, without reading any values.
    fn columns(&self, query: &str) -> Result<std::collections::HashSet<String>, QueryError>;

    /// Full time extent of the stored data in seconds, or `None` if empty.
    fn time_range(&self) -> Option<(f64, f64)>;

    /// Sampling interval in seconds.
    fn interval(&self) -> f64;

    /// The longest sampling interval in seconds among the tables holding
    /// counter `name`, or [`interval`](Self::interval) when none does.
    /// [`CounterRows::interval`] carries each series' own table interval.
    /// A table is read as having one interval: a reader that splices
    /// segments of one table reports one interval for all of them. The
    /// default returns [`interval`](Self::interval), so a source that wraps
    /// another must forward this method and
    /// [`counter_rows`](Self::counter_rows).
    fn counter_interval(&self, name: &str) -> f64 {
        let _ = name;
        self.interval()
    }

    /// The stored rows of counter `name`, one entry per series, with
    /// each series' own sampling interval in [`CounterRows::interval`].
    /// `range` is in nanoseconds since the epoch, inclusive at both ends,
    /// in the same unit as [`CounterRows::timestamps_ns`]; `None` reads all
    /// rows. Nothing is interpolated, filled, shifted or dropped, including
    /// first rows and rows on either side of a gap. An unbounded read holds
    /// every matching row in memory.
    ///
    /// In an archive, a series read from a process group (several sources
    /// recording one producer process), or from a source whose producer
    /// restarted, has one entry per member, identified by
    /// [`CounterRows::member`] and clipped to that member's span
    /// ([`CounterMember::span_ns`]). Members from different sources with the
    /// same `epoch` recorded the same run of the producer, possibly at
    /// different intervals: use one of them for each time range, and do not
    /// add them. Members of one source with
    /// different `epoch` values are successive runs of the producer that do
    /// not overlap in time, and the counter restarts between them: add
    /// their increases. A PromQL query over a process group uses, at each
    /// point, the finest member whose rows cover the function's window,
    /// except within one interval after that member's last row. There
    /// another member answers if it holds the point (for a range function,
    /// covers the window) and has a later row, or, for a range function,
    /// the same row with its rows continuing past the point.
    ///
    /// `filter` matches as [`counter_labels_matching`](Self::counter_labels_matching)
    /// does. Unknown names return an empty vector. These return an error:
    /// a name held only as another metric kind, reversed bounds, and, in an
    /// archive, every case where a query of the name is refused (for
    /// example, the name held as different kinds in two recordings, or one
    /// series stored in two tables of one recording). The default returns an unsupported error.
    fn counter_rows(
        &self,
        name: &str,
        filter: &metriken_storage::Labels,
        range: Option<(u64, u64)>,
    ) -> Result<Vec<CounterRows>, QueryError> {
        let _ = (name, filter, range);
        Err(QueryError::Unsupported(
            "source does not support raw counter rows".to_string(),
        ))
    }

    /// Convenience: the `source` key from file metadata (e.g. `"rezolus"`).
    /// Returns an empty string if absent.
    fn source(&self) -> String;

    /// Convenience: the `version` key from file metadata.
    /// Returns an empty string if absent.
    fn version(&self) -> String;

    /// Optional display name. For `ParquetReader::open(path)` this defaults to
    /// the path's basename. For bytes-backed or builder-constructed readers it's
    /// `None` unless explicitly set.
    fn filename(&self) -> Option<String>;

    /// Look up a single metadata value by key. Avoids cloning the full
    /// metadata map when callers only need one entry.
    fn metadata_get(&self, key: &str) -> Option<String>;

    /// The unit of metric `name`: the `unit` storage key its columns carry
    /// (`seconds`, `bytes`, `percent`, …; for a Prometheus series, a value
    /// of `metriken_storage::prometheus_units::UNITS`). `Some` only when
    /// every column of `name`, of every series in every recording and
    /// table the source holds, carries the same unit; `None` when the
    /// source does not hold `name`, when a column has no unit, or when two
    /// columns' units differ.
    ///
    /// An `ArchiveReader` answers from a map of each table's names' units,
    /// built on the table's first call and kept: the footers of the
    /// table's parts in order (sealed segments, then the live WAL tail)
    /// until every name it holds is found, usually the first segment
    /// alone, without building the table's reader. A unit that changed in
    /// a later part of one table is not seen. `None` by default, so a
    /// source wrapping another must forward it.
    fn metric_unit(&self, name: &str) -> Option<String> {
        let _ = name;
        None
    }

    /// Key-value metadata from the file footer.
    fn file_metadata(&self) -> std::collections::HashMap<String, String>;

    /// Names of all counter metrics (sorted, deduplicated).
    fn counter_names(&self) -> Vec<String>;

    /// Names of all gauge metrics (sorted, deduplicated).
    fn gauge_names(&self) -> Vec<String>;

    /// Names of all histogram metrics (sorted, deduplicated). Gauge
    /// histograms are listed by
    /// [`gauge_histogram_names`](Self::gauge_histogram_names) instead.
    fn histogram_names(&self) -> Vec<String>;

    /// Names of all gauge histogram metrics (sorted, deduplicated): histograms
    /// whose rows are a state, which the histogram functions read as it is
    /// at each step rather than differencing rows. Empty by default.
    fn gauge_histogram_names(&self) -> Vec<String> {
        Vec::new()
    }

    /// All label combinations for the named counter metric. Empty if unknown.
    fn counter_labels(&self, name: &str) -> Vec<std::collections::BTreeMap<String, String>>;

    /// All label combinations for the named gauge metric. Empty if unknown.
    fn gauge_labels(&self, name: &str) -> Vec<std::collections::BTreeMap<String, String>>;

    /// All label combinations for the named histogram metric. Empty if unknown.
    fn histogram_labels(&self, name: &str) -> Vec<std::collections::BTreeMap<String, String>>;

    /// All label combinations for the named gauge histogram metric. Empty if
    /// unknown, and by default.
    fn gauge_histogram_labels(
        &self,
        name: &str,
    ) -> Vec<std::collections::BTreeMap<String, String>> {
        let _ = name;
        Vec::new()
    }

    /// The label sets of counter `name` that `filter` matches, as this
    /// engine's selector `name{...}` with those matchers selects them
    /// (`Labels::matches`: a regex matcher is anchored at both ends, and a
    /// label a series does not carry has the value `""`, so `k=""` matches
    /// a series without `k`). Build `filter` from a selector with
    /// [`selector_filter`]. The default filters
    /// [`counter_labels`](Self::counter_labels); `ArchiveReader` overrides
    /// it and does not read a recording whose labels `filter` contradicts.
    fn counter_labels_matching(
        &self,
        name: &str,
        filter: &metriken_storage::Labels,
    ) -> Vec<std::collections::BTreeMap<String, String>> {
        matching(self.counter_labels(name), filter)
    }

    /// The label sets of gauge `name` that `filter` matches, as
    /// [`counter_labels_matching`](Self::counter_labels_matching).
    fn gauge_labels_matching(
        &self,
        name: &str,
        filter: &metriken_storage::Labels,
    ) -> Vec<std::collections::BTreeMap<String, String>> {
        matching(self.gauge_labels(name), filter)
    }

    /// The label sets of histogram `name` that `filter` matches, as
    /// [`counter_labels_matching`](Self::counter_labels_matching). In a
    /// segmented archive, a `__run__` matcher that selects several runs of
    /// a histogram lists them all, though a query with it reads none; a
    /// histogram with one run is listed without `__run__`.
    fn histogram_labels_matching(
        &self,
        name: &str,
        filter: &metriken_storage::Labels,
    ) -> Vec<std::collections::BTreeMap<String, String>> {
        matching(self.histogram_labels(name), filter)
    }

    /// The label sets of gauge histogram `name` that `filter` matches, as
    /// [`counter_labels_matching`](Self::counter_labels_matching).
    fn gauge_histogram_labels_matching(
        &self,
        name: &str,
        filter: &metriken_storage::Labels,
    ) -> Vec<std::collections::BTreeMap<String, String>> {
        matching(self.gauge_histogram_labels(name), filter)
    }

    /// [`label_values`](Self::label_values) over the series of `metric`
    /// that `filter` matches.
    fn label_values_matching(
        &self,
        metric: &str,
        key: &str,
        filter: &metriken_storage::Labels,
    ) -> std::collections::HashSet<String> {
        [
            self.counter_labels_matching(metric, filter),
            self.gauge_labels_matching(metric, filter),
            self.histogram_labels_matching(metric, filter),
            self.gauge_histogram_labels_matching(metric, filter),
        ]
        .into_iter()
        .flatten()
        .filter_map(|mut labels| labels.remove(key))
        .collect()
    }

    /// Distinct values of `key` across all series for `metric`. Walks
    /// counter, gauge, histogram and gauge histogram series and returns the
    /// union. Returns empty if the metric is unknown or no series carry the
    /// key.
    fn label_values(&self, metric: &str, key: &str) -> std::collections::HashSet<String> {
        let mut out = std::collections::HashSet::new();
        for labels in self.counter_labels(metric) {
            if let Some(v) = labels.get(key) {
                out.insert(v.clone());
            }
        }
        for labels in self.gauge_labels(metric) {
            if let Some(v) = labels.get(key) {
                out.insert(v.clone());
            }
        }
        for labels in self.histogram_labels(metric) {
            if let Some(v) = labels.get(key) {
                out.insert(v.clone());
            }
        }
        for labels in self.gauge_histogram_labels(metric) {
            if let Some(v) = labels.get(key) {
                out.insert(v.clone());
            }
        }
        out
    }

    /// Sorted union of all counter, gauge, histogram and gauge histogram
    /// metric names.
    fn all_names(&self) -> Vec<String> {
        let mut out: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        out.extend(self.counter_names());
        out.extend(self.gauge_names());
        out.extend(self.histogram_names());
        out.extend(self.gauge_histogram_names());
        out.into_iter().collect()
    }

    /// Total number of distinct time series across all metric types.
    ///
    /// Sums the number of label-set combinations for every counter, gauge,
    /// histogram and gauge histogram metric. Useful for capacity estimates
    /// and UI badges.
    fn total_series_count(&self) -> usize {
        let mut count = 0;
        for name in self.counter_names() {
            count += self.counter_labels(&name).len();
        }
        for name in self.gauge_names() {
            count += self.gauge_labels(&name).len();
        }
        for name in self.histogram_names() {
            count += self.histogram_labels(&name).len();
        }
        for name in self.gauge_histogram_names() {
            count += self.gauge_histogram_labels(&name).len();
        }
        count
    }

    /// Returns `true` if a counter metric with the given name exists.
    fn has_counter(&self, name: &str) -> bool {
        self.counter_names().iter().any(|n| n == name)
    }

    /// Returns `true` if a gauge metric with the given name exists.
    fn has_gauge(&self, name: &str) -> bool {
        self.gauge_names().iter().any(|n| n == name)
    }

    /// Returns `true` if a histogram metric with the given name exists.
    fn has_histogram(&self, name: &str) -> bool {
        self.histogram_names().iter().any(|n| n == name)
    }

    /// Union of all label keys across every series for every metric type.
    /// Useful for answering "what dimensions does this data have?"
    fn all_label_keys(&self) -> std::collections::BTreeSet<String> {
        let mut out = std::collections::BTreeSet::new();
        let mut collect = |labels_list: Vec<std::collections::BTreeMap<String, String>>| {
            for labels in labels_list {
                for k in labels.into_keys() {
                    out.insert(k);
                }
            }
        };
        for name in self.counter_names() {
            collect(self.counter_labels(&name));
        }
        for name in self.gauge_names() {
            collect(self.gauge_labels(&name));
        }
        for name in self.histogram_names() {
            collect(self.histogram_labels(&name));
        }
        for name in self.gauge_histogram_names() {
            collect(self.gauge_histogram_labels(&name));
        }
        out
    }

    /// For a specific metric name, return every label key mapped to the set of
    /// distinct values seen across all series of that metric (counter, gauge,
    /// histogram and gauge histogram series are all included).
    fn label_values_by_key(
        &self,
        metric: &str,
    ) -> std::collections::HashMap<String, std::collections::HashSet<String>> {
        let mut out: std::collections::HashMap<String, std::collections::HashSet<String>> =
            std::collections::HashMap::new();
        let mut collect = |labels_list: Vec<std::collections::BTreeMap<String, String>>| {
            for labels in labels_list {
                for (k, v) in labels {
                    out.entry(k).or_default().insert(v);
                }
            }
        };
        collect(self.counter_labels(metric));
        collect(self.gauge_labels(metric));
        collect(self.histogram_labels(metric));
        collect(self.gauge_histogram_labels(metric));
        out
    }

    /// Returns `self.filename()` or an empty string if no name is set.
    fn filename_or_default(&self) -> String {
        self.filename().unwrap_or_default()
    }

    /// Time range of the data in nanoseconds, or `None` if empty.
    ///
    /// Use this instead of [`time_range()`](Self::time_range) when you need
    /// exact nanosecond timestamps without floating-point precision loss.
    fn time_range_ns(&self) -> Option<(u64, u64)>;

    /// Per-sample collection timestamps (ns since epoch), ascending, in row
    /// order — the `timestamp` column, as recorded. Default empty for sources
    /// that don't track it (e.g. live `MemoryStore`).
    ///
    /// These are the instants the query path reads, so this is also the form
    /// to use when deciding WHERE a series has data — for instance to build
    /// [`QueryOptions::eval_timestamps`]. A parquet source used to round them
    /// to a nominal grid, which is why a `snapped_sample_timestamps` companion
    /// existed; nothing rounds them now.
    fn sample_timestamps(&self) -> Vec<u64> {
        Vec::new()
    }
}

#[cfg(test)]
mod trait_impls {
    use super::*;

    /// Compile-time assertion that `ParquetReader` implements `MetricsSource`.
    fn _assert_parquet_reader_is_metrics_source<T: MetricsSource>(_: &T) {}
    fn _check(_reader: &ParquetReader) {
        _assert_parquet_reader_is_metrics_source(_reader);
    }

    /// Compile-time check: `Arc<dyn MetricsSource>` is Send + Sync via the supertrait.
    #[test]
    fn test_metrics_source_dyn_is_send_sync() {
        fn _assert_send_sync<T: Send + Sync>(_: T) {}
        fn _check(s: std::sync::Arc<dyn MetricsSource>) {
            _assert_send_sync(s);
        }
    }

    /// Compile-time check: `ParquetReader::open_file` accepts a `std::fs::File`.
    #[test]
    fn test_open_file_compiles() {
        fn _check(f: std::fs::File) {
            let _ = ParquetReader::open_file(f);
        }
    }
}
