# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## Unreleased

### metriken-query (unreleased)

- **Added:** `rate`, `irate`, `increase` and `deriv` of a subquery, as in
  `rate(sum(c)[5m:15s])` and `deriv(avg(g)[10m:1m])`, which were refused
  ("function rate does not take a subquery"). Inside the subquery of
  `rate`, `irate` or `increase`, a bare counter reads each series' own
  increase so far, so a sum of counters does not read a host leaving or
  restarting as a counter reset. Two rows of such a counter are read
  across when they are at most twice the counter's interval in their own
  recording apart, or at most the range and a step apart, late rows
  included; rows further apart than both give no point. Two files of one
  label set from a reader with no producer epochs whose rows up to the
  query's end overlap in time are refused: give each its own labels with
  `ParquetBuilder::bytes_labeled`. A range of more than 100,000 steps is
  refused, and these functions hold every counter row they read in memory
  at once. Such a counter may be read only through `sum`, `+` (not below
  `sum`, `label_replace` or `label_join`: add the sums instead, as in
  `rate((sum(a) + sum(b))[5m:15s])`), `*` or `/` by a positive number,
  `label_replace` and `label_join`; other uses (`avg`, `max`, `-`,
  comparisons, `and`, `on`, a function of a subquery of it other than
  `rate`, `irate` and `increase`, …) are refused, with an error that
  suggests `sum(rate(c[1m]))` instead.
- **Fixed:** near a producer's restart, an instant `rate` or `irate` of a
  selector could have a value for a series that a range query over the
  same time had none for, so a sum such as `sum(rate(c[1m]))` there was
  too high (about 1.8 times the range's value for two similar hosts, one
  of them restarting). Before the restart, the series
  was held past its last row up to the restart, as at the end of a
  recording; it no longer is, in an instant or a range that ends before
  the restart. After the restart, `irate`'s one-step window (an instant's
  step is the source's interval) starts at the series' first row in the
  new epoch when it would start before it, if that row is no more than
  four of its interval after the epoch's start, which in a recorded
  archive is the restarted process's first row, however long it was down.
  This also gives a range `irate` a point in the first step after a
  restart where it had none, so `sum(irate(c[1m]))` and a subquery of
  `irate` can change there. In metriken-query 0.42.0 through 0.54.1.
- **Fixed:** a query that ends at or past about 1.8446744074e10 s (the
  year 2554, where nanoseconds in a `u64` end), such as one given a time
  in milliseconds where seconds are expected, now returns. A range query
  whose steps passed that time, and an instant query of a range function
  whose window held rows (`idelta(g[580y])` at 1e12), ran without end. In
  metriken-query 0.24.0 through 0.54.1 for a gauge (`g`, `sum(g)`),
  `idelta`, `avg_over_time` and `deriv` (an instant `deriv` from 0.37.0);
  in 0.51.0 through 0.54.1 for the other `*_over_time` functions but
  `absent_over_time`, and for a `*_over_time` function of a subquery; in
  0.54.0 and 0.54.1 for `absent_over_time`, `delta`, `changes`, `resets`
  and `predict_linear`.
- **Fixed:** `deriv` and `predict_linear` at a time past 9.2233720369e9 s,
  over samples from before it, no longer panic in a debug build. A release
  build gives the value it gave before.
- **Fixed:** a grid `increase` over a process group of several members
  (copies or dumps of a recording, or a source whose producer restarted)
  is now held past the group's last row as `rate` over one source is:
  while a member with no row after the range's end has its last row
  within its typical spacing of that end, and no later producer epoch of
  its source follows it (another member may read on after a hole over the
  end), at the increase over the window ending at the group's last row
  before the end. An instant
  query just after a recording's last row lost such series, and a range
  ending there had no points after the last row, so
  `sum(increase(c[1m]))` there was too low or empty (for two hosts, one
  of them restarted, it fell to the other host's increase). Results at
  and before a group's last row are unchanged. In metriken-query 0.51.0
  through 0.54.1.
- **Fixed:** a grid `increase` over a process group of several members
  of one producer epoch, at a member's row after a hole in its rows, left
  out the stretch before that row when no member had read it and another
  member's last row was no more than its own interval before it. For a
  counter rising 1000 a second, one member read every 5 s to 10:05:00 and
  another every 5 s to 10:04:00 and once more at 10:05:04,
  `increase(c[1m])` at 10:05:04 was 56000, where `rate(c[1m])` there is
  1000 a second; it is now 60000, as an instant and in a range, and so are
  the points held past that row. Where that last row was before the
  window, the stretch was counted from it, not from the window's start:
  with the first member read every minute instead, and the other's last
  row at 10:06:01, `increase(c[20s])` there was 61000; it is now 20000
  (and 20000 at a last row at 10:05:30 or 10:05:59, where there was no
  point). In metriken-query 0.51.0 through 0.54.1.
- **Fixed:** a range of 585 years or more, longer than nanoseconds in a
  `u64` hold, wrapped to a much shorter one (585 years to 21 days):
  `idelta(g[585y])` and `max_over_time(g[585y])` at 1.8e10 were empty
  where `[570y]` had a value. Such a range now reaches back past time 0. A
  subquery's range and step wrapped the same way: `max_over_time(g[585y:1y])`
  was empty, and `max_over_time(g[570y:585y])` had a value where it has
  none. In metriken-query 0.24.0 through 0.54.1 for a selector's range (in
  0.24.0 as an error that the metric was not found; `max_over_time(g[585y])`
  from 0.51.0, which first has it), and in 0.51.0 through 0.54.1 for a
  subquery.
- **Fixed:** a range query whose start is more than 1 µs after its end is
  empty. The query is not evaluated, so a refusal (`c is a counter: ...`)
  is no longer reported; an archive still reports what it checks before
  evaluating: a query that does not parse or names no metric it holds, or
  a metric of different kinds in the recordings it reads. Over a
  `MemoryStore` such a
  range of a gauge (`g`, `sum(g)`), or of a function whose range does not
  reach back to the end (`rate(c[1s])`, `irate(c[5s])` or `deriv(g[5s])`
  from 1700000050 to 1700000010), panicked, in metriken-query 0.26.0 (the
  earliest run) through 0.54.1 (`max_over_time(g[5s])` from 0.51.0, which
  first has it); a
  gauge histogram function gave a point at the start, in 0.42.0 through
  0.54.1; and a negative `offset` that moved the start past about
  1.8446744074e10 s, as `deriv(g[580y] offset -1y)` from 1e12 to 1.7e9,
  evaluated every step from time 0, in 0.54.0 and 0.54.1.
- **Fixed:** a gauge histogram function at explicit evaluation timestamps
  (`QueryOptions::with_eval_timestamps`) out of order panicked in a debug
  build; a release build gave no value at a time before an earlier one.
  The timestamps are now evaluated in order and once each. In
  metriken-query 0.42.0 through 0.54.1 (a release build run at 0.54.1).
- **Fixed:** `histogram_count`, `histogram_sum`, `histogram_mean`,
  `histogram_quantile`, `histogram_quantiles` and `histogram_heatmap` of a
  gauge histogram over a range at a very fine step, such as 0 to 1.7e9 s
  at a step of 1e-9 s, panicked ("capacity overflow"): every evaluation
  time was collected before a row was read, which for a shorter range took
  8 bytes a step (80 MB for ten seconds at a step of 1 µs). The times are
  now walked one at a time, and a stretch with no row held is skipped to
  the next row, so that range gives its points at 1.7e9 s at once. In
  metriken-query 0.42.0, which first reads a gauge histogram, through
  0.54.1 (both run).
- **Fixed:** a `sum`, `avg`, `min`, `max` or `count` of `rate` or `irate`
  over a segmented reader or an archive at a very fine step, such as
  `sum(rate(c[1m]))` from 0 to 1.7e9 s at a step of 1e-9 s, aborted the
  process ("memory allocation of 26562500000000016 bytes failed"), which
  unlike a panic cannot be caught; `rate(c[1m])` alone returned. It took
  16 bytes for each group and each 1024 grid points before it read a row.
  It now allocates only for the stretches of the grid that its points
  reach, so that query returns at once, as a range query and in
  `query_range_display`. In metriken-query 0.34.3, which first computes
  such an aggregate in one pass, through 0.54.1 (0.34.3, 0.35.0 and 0.54.1
  run; over an archive from 0.35.0, the earliest run with one);
  `increase` too, from 0.51.0, which first has it (0.51.0 and 0.54.1 run),
  except over a process group of several members (copies or dumps of a
  recording, or a source whose producer restarted), where it still
  collects every evaluation time and panics or aborts at such a step.
- **Fixed:** of two series with the same labels from two children of one
  source (two unlabelled files of a `ParquetBuilder`, or two recordings of
  one label set in a `RecordingsSource`), a `rate`, `irate` or `increase`
  on the grid (the default `RateMode`) of each reads that series' own next
  row after the range's end. One could take the other's, in either order
  of the files, and a series that had ended then had points after its last
  row. For example, with one file's counter at 1e6 + 100t ending at 1300 s
  and another's at 1e12 + 300t from 1331 s, `rate(c[1m])` at 1305 s gave
  2688170170.43 for the series of the file that ends, which has no point
  there, in either order of the files; of two series with uneven slopes
  that both run on, with 10 s rows, one gave 100.33 where the files
  labelled apart give 100.07. Expressions of these, such as
  `max_over_time(rate(c[1m])[2m:5s])`, were wrong with them. In
  metriken-query 0.50.2 through 0.54.1 for `rate` and `irate`, and 0.51.0
  (which first evaluates `increase`, and that subquery) through 0.54.1 for
  `increase` and the subquery (run with two files).
- **Fixed:** of two series of one recording that differ only in that one
  carries `host="a"` and the other `exported_host="a"`, with `host="H"`
  added to the recording's series (an archive recording's `host` label, or
  `ParquetBuilder::bytes_labeled`), both got the labels
  `{host="H", exported_host="a"}`, and a query gave two series with that
  label set. In 0.54.1, with 10 s rows and the second counter at twice the
  first, `irate(c[1m])` at 1304.5 s gave 100.5 and 204.6, where the two
  read apart give 100.5 and 201.0. The same holds for any key a recording
  adds. A selector that matches such a label set is now refused with the
  error for two columns of one label set in one table, which now names
  this cause too; the recording's other series, and the labels of every
  series, are unchanged. In metriken-query 0.37.0 through 0.54.1 for an
  archive's labels, and 0.43.0 through 0.54.1 for
  `ParquetBuilder::bytes_labeled` (which, in 0.42.2, panicked on such a
  file in a debug build).

### metriken-storage (unreleased)

- **Breaking:** `CounterStream` and `scan::ScanSeries` have a public field
  `source: u64`, so code that builds one with a struct literal must set it
  (0 for a source of its own). `RecordingsSource` and `MultiParquetSource`
  set it with the new `types::child_id`, so that metriken-query tells their
  children's series of one label set apart. A source outside this crate
  that joins several children's counter series should set it the same way:
  one that leaves it 0 can give a grid `rate`, `irate` or `increase` of a
  series in metriken-query the next row of another child's series of the
  same labels, or, where the read gives both series, give neither a next
  row.
- **Fixed:** `labeled::LabeledSource` and `parquet::MultiParquetSource`
  report, in `duplicated_series`, a label set that two of a source's
  series of one kind get from the labels they add: with `host="H"` added,
  `c{host="a"}` keeps its value as `exported_host` and
  `c{exported_host="a"}` keeps its own, so both are
  `{host="H", exported_host="a"}`. The new `labeled::collisions` finds
  them. The labels of every series are unchanged. In metriken-storage
  0.3.0 through 0.15.3 for `LabeledSource`, and 0.6.0 through 0.15.3 for
  `MultiParquetSource`.
- **Fixed:** `memory::Memory`'s reads (`counters`, `gauges` and the
  histogram reads) of a range whose start is after its end are empty. A
  series with a row between the two panicked on a reversed slice. In
  metriken-storage 0.1.0 through 0.15.3.
- **Fixed:** the batched counter scan of a segmented table hands each
  segment's columns over in column order. The order changed from query to
  query, and metriken-query sums a grid point's members in the order it
  receives them, so a sum or average over many series, such as
  `sum(irate(c[5s]))`, could differ in its last bits each time it was
  evaluated, in one process too (by up to 1.5e-15 of the value, over 5,000
  series). A comparison of two such sums, such as
  `sum(irate(a[5s])) == sum(irate(b[5s]))`, could gain or lose points. The
  values of a single series did not vary. In metriken-storage 0.1.0 through
  0.15.3.
- **Added:** `DataSource::resident_counter_streams`: the series `counters`
  reads, as streams that carry the `interval` and `source` their
  `counter_streams` give them, or `None` (the default) from a source that
  cannot say. `types::resident_streams` answers it for a source whose
  streams set neither. This crate's sources answer it. metriken-query takes
  each series' row interval from it when a subquery's `rate`, `irate` or
  `increase` reads a source that has no batched scan. A source outside this
  crate that wraps others should forward it: otherwise metriken-query
  matches the streams to the rows itself, which can fetch a segment per
  series once the segments do not fit the buffer pool.

### metriken-query 0.54.1

- **Fixed:** over a process group, a read within one interval after a
  member's last row now takes another member's later row there. For a range
  function, that member must hold the whole window, so a window that starts
  before that member's first row is still read from the member that ended.
  In metriken-query 0.42.0 through 0.54.0 for gauge reads, `rate`, `irate`,
  `deriv`, `idelta` and `avg_over_time`, 0.51.0 through 0.54.0 for the other
  `*_over_time` functions, and 0.54.0 for `timestamp`, `delta`, `changes`,
  `resets` and `predict_linear`.

### metriken-query 0.54.0

- **Fixed:** `offset` and `@` on a selector were ignored, so `rate(c[1m]
  offset 30s)`, `rate(c[1m] @ 1700000000)` and `g offset 5m` gave the values
  without the modifier. This affected range, instant and display queries,
  over one recording or a group. Only a grid `increase` over a group of
  several recordings applied `offset`. Each point now reads its window
  `offset` earlier, or later for a negative offset. With `@`, every point is
  the value at the `@` time less any offset. `@ start()` and `@ end()` are the
  query's start and end, not snapped to the step, inside a subquery too.
  `absent` and `absent_over_time` apply both modifiers. A subquery's own
  `offset` or `@`, and a histogram function's selector, are still refused.
  In every released metriken-query through 0.53.2.

- **Fixed:** `timestamp(g)` over a group of recordings gave each point's
  evaluation time. It now gives the time of the sample read, as over one
  recording, with or without `offset`. In metriken-query 0.53.0 through
  0.53.2.

- **Added:** PromQL's date functions `day_of_week`, `day_of_month`,
  `days_in_month`, `day_of_year`, `hour`, `minute`, `month` and `year`. Each
  takes an instant vector of Unix times in seconds and returns the UTC
  calendar field of each value, without `__name__`; a value is floored to a
  whole second, and NaN counts as 0. With no argument each is the field of the
  evaluation time, as one series with no labels.

- **Added:** PromQL unary minus (`-g`, `-sum(g)`, `-rate(c[1m])`) and the
  `^`, `%` and `atan2` binary operators, which were refused as unsupported.
  They evaluate as Prometheus does (`%` takes the dividend's sign and gives
  NaN for a zero divisor; `^` binds tighter than unary minus) and drop
  `__name__`, except on a `histogram_quantile` result, which keeps it as it
  does under `*`. A negated series keeps its uncertainty band, flipped; the
  results of `^`, `%` and `atan2` carry none.

- **Added:** PromQL `sin`, `cos`, `tan`, `asin`, `acos`, `atan`, `sinh`,
  `cosh`, `tanh`, `asinh`, `acosh` and `atanh`, `deg` and `rad`, and the
  scalar `pi()`. An input outside a function's domain, such as 2 for `asin`,
  gives NaN; `atanh` of 1 and -1 gives +Inf and -Inf. Like `sqrt`, the
  functions drop `__name__` and carry no band.

- **Added:** the PromQL range functions `delta`, `changes`, `resets`,
  `absent_over_time` and `predict_linear`, which were refused as
  `function not supported`. They evaluate in grid and raw mode and over
  process groups, and drop `__name__`. `delta`, `changes`, `resets` and
  `predict_linear` read a gauge, or a counter's values as stored (no reset
  handling); over a recording that holds a producer restart they read
  across it, so a drop at the restart is a reset and a change. `delta`
  extrapolates the window's first-to-last difference to its edges as
  Prometheus does for a gauge, except that the window includes a sample
  exactly at its start (`[t - r, t]`), as this crate's other range
  functions' windows do, where Prometheus 3 excludes it.
  `predict_linear` takes its offset in seconds as a constant (`600`,
  `4*3600`); one that varies with time is refused. `absent_over_time` is 1
  where the selector has no sample of a gauge or counter in the window,
  labelled from its equality matchers as `absent` labels its series. No
  result carries an uncertainty band.

- **Fixed:** over a recording whose producer restarted, `deriv`, `idelta`
  and the `*_over_time` functions read only one side of the restart: a
  window spanning it saw only one producer epoch's samples, so
  `max_over_time(g[1m])` just after a gauge fell from 100 to 50 gave 50
  rather than 100, and `deriv` gave a slope without the fall. They now
  read the recording's samples across the restart, as Prometheus does and
  as the same samples recorded without a restart give. `deriv` over a
  counter reads its values as stored, so a window spanning a restart has
  the drop in its slope.
  `rate`, `irate` and `increase` still take a restart as a counter reset.
  In metriken-query 0.42.0 through 0.53.2 for `deriv`, `idelta` and
  `avg_over_time`, and 0.51.0 through 0.53.2 for the other `*_over_time`
  functions.

### metriken-query 0.53.2

- **Added:** `MetricsSource::counter_rows` returns a counter's stored rows for
  each series a label filter matches: nanosecond times, the stored values,
  and the series' sampling interval. The optional range is in nanoseconds
  and inclusive at both ends. Nothing is interpolated or filled. In an
  archive, a series from a process group or from a source whose producer
  restarted has one entry per member.
  `counter_interval` returns the longest interval among the tables holding
  a counter, or `interval()` when none does. Both methods have defaults, so
  existing implementors compile. The default `counter_rows` returns an
  unsupported error and the default `counter_interval` returns
  `interval()`. A source that wraps another must forward both.
  `CounterRows`, `CounterMember` and `CounterValues` are exported
  at the crate root.

### metriken 0.11.8

- **Added:** `RwLockCounterHistogramGroup`, a counting histogram group whose
  entries are written as whole bucket arrays: `update_from(idx, &buckets)`
  replaces one entry under the group's lock, as
  `RwLockCounterHistogram::update_from` does for a single histogram, and
  `clear(idx)` leaves an entry unwritten. An unwritten entry loads as `None`,
  so an exposition lists only the entries written since they were created or
  cleared. It implements `HistogramGroupMetric` and `SlotMetadata`, and
  metriken-exposition sends it as `CounterHistogramGroup` is sent. A use is
  a per-device histogram summed from a BPF map, which `CounterHistogramGroup`
  (incremented one value at a time) cannot hold.

### metriken-query 0.53.1

Requires metriken-storage 0.15.0.

- **Fixed:** in metriken-query 0.53.0 and earlier, a time a query returned
  could differ in the last digit from Prometheus's: near 1.7e9 s about a
  quarter of millisecond times came back as, for example, 1700000000.1230001
  where Prometheus gives 1700000000.123. Every returned time (matrix,
  vector and display points, `time()`, `timestamp()`, `time_range()`) is now
  the nearest `f64` to the nanosecond time, which for a millisecond is
  `float64(ms) / 1000`, so `timestamp(v) - time()` is 0 at every point.
- **Fixed:** in metriken-query 0.53.0 and earlier, an instant query at a
  sample's millisecond time, such as 1700000000.001, could read the sample
  before it, a step or histogram stride such as 1.001 s was read as 1 ns
  short, and a subquery of `histogram_quantile` could read the inner point
  from the millisecond before. A query time, range bound, step or stride
  that is a whole number of milliseconds is now read as that millisecond.
  For example, a 1 ms-step range query from 1700000000.050 to
  1700000000.550 returned 502 points, the first at 1700000000.049, before
  the start; it now returns 501 points from 1700000000.050. A step or
  stride that is not a whole number of milliseconds is rounded to the
  nearest nanosecond, where it was truncated, so a stride of at least
  0.5 ns and under 1 ns, refused in 0.53.0, is now 1 ns.
- **Fixed:** `round`, `clamp`, the other math functions, `sort`, `sort_desc`,
  `timestamp` and `label_join` over `histogram_quantile(...)`, alone or over
  `sum`, `sum by` and `sum without`, failed with "requires a series-typed
  vector argument" in metriken-query 0.53.0. They now apply to each quantile
  series. The result has no `__name__`; `label_join` keeps the `quantile`
  label and the bands. Its points stay at the histogram's row times, so
  `timestamp(histogram_quantile(...))` is the row's time (1008.0 for an
  instant query at 1008.5 over rows on whole seconds). As for
  `histogram_quantile` itself, a binary operator against a vector, `time()`
  or `scalar(...)`, and an aggregation over the result, are refused; one
  against a number applies.

### metriken-query 0.53.0

Requires metriken-storage 0.15.0.

- **Breaking:** takes metriken-storage 0.15 (was 0.14), whose types this
  crate's API takes: `Labels`, re-exported, and `ArchiveReader`, through
  `MetricsSource` and `eval_timestamps_for`.
- **Added:** `histogram_quantile(q, sum(h))`, `histogram_quantile(q, sum by
  (...) (h))` and `sum without (...)`, for counting and gauge histograms.
  Each failed with "second argument must be a metric name". The quantile is
  taken over each group's summed buckets, one result per group labelled with
  the group's labels and `quantile`; `sum(h)` is the same as a bare `h`,
  which already summed every selected series. These are native histograms,
  whose series carry no `le` label, so the classic `sum by (le) (h)` is
  `sum(h)`, and `sum by (le, cpu) (h)` is `sum by (cpu) (h)`. Series of
  different grouping powers are summed under the coarsest one among the
  series read, in every group. Other aggregations (`avg`, `max`, ...) of a
  histogram, and `sum` of anything but a histogram selector, are refused with
  an error naming the `sum` form. `sum by (...)` naming `quantile` is
  refused, and so is `sum without (...)` not naming it when a selected series
  has a `quantile` label, since the result's own `quantile` label would be
  replaced.
- **Fixed:** in metriken-query 0.52.2 and earlier,
  `histogram_quantile(q, h offset d)` and `histogram_quantile(q, h @ t)`
  ignored the modifier and returned the un-shifted values. `offset` and `@`
  on the selector are now refused with an error naming the modifier, bare or
  under `sum`.
- **Added:** functions of an instant vector: `abs`, `ceil`, `floor`,
  `round` (with `to_nearest`), `clamp`, `clamp_min`, `clamp_max`, `sqrt`,
  `exp`, `ln`, `log2`, `log10`, `sgn`, `timestamp`, `sort`, `sort_desc` and
  `label_join`, over a selector, an aggregation or `rate(..)`. Each failed
  with "requires a matrix-selector argument". The math functions and
  `timestamp` drop `__name__` and the uncertainty band, as Prometheus drops
  the name. `timestamp` over a selector is the time of the sample behind each
  point, except in an archive whose sources form process groups, where it is
  the point's time (the step's, on the grid), as it is for any other
  argument. `clamp`, `clamp_min` and `clamp_max` give NaN for a NaN
  sample or bound, as Prometheus does. `sort` and `sort_desc` order an
  instant query's series and leave a range query unchanged, as Prometheus
  does.
- **Fixed:** display queries could pick a bucket width that was not a whole
  multiple of the step, so a 15 s step with a 20 s width put two grid points
  in every third bucket and widened the min/max envelope periodically. When
  `(end - start) / budget` exceeds the step, the width is now the smallest
  multiple of the step at least that, rounded up to the next round width when
  that is also a multiple of the step. Steps that divide every round width
  (1 s, 0.5 s, 0.1 s) are unchanged.
- **Added:** `bucket_width` and `nice_bucket_secs`, re-exported from the
  crate root.
- **Added:** the PromQL aggregations `topk(k, v)` and `bottomk(k, v)`, with
  `by` and `without`. Each step keeps the `k` series of each group with the
  largest (smallest) value, so over a range a series is present only at the
  steps where it was selected, and a chart can show more than `k` series in
  total. The output series keep their labels and `__name__`. NaN is selected
  after every number; equal values go to the smaller label set. `k` is a
  number or arithmetic on numbers, and below 1 selects nothing. Over
  `histogram_quantile` they are not supported yet and return an error.
  Before, both failed with `aggregation operator not supported`.
- **Added:** the PromQL aggregations `group`, `stddev`, `stdvar`,
  `quantile(φ, v)` and `count_values("label", v)`, with `by` and `without`.
  `stddev` and `stdvar` are the population figures, computed as
  `stddev_over_time` computes them (Welford's method with compensated sums),
  so equal values give exactly 0. `quantile` interpolates as
  `quantile_over_time` does, and a φ outside [0, 1] gives ±Inf. `φ` is a
  number or arithmetic on numbers. `count_values` labels each value as
  Prometheus writes it (`2.5`, `+Inf`, `NaN`). Before, each failed with
  `aggregation operator not supported`.
- **Added:** the set operators `and`, `or` and `unless`, with `on(...)` and
  `ignoring(...)` matching. They were refused as unsupported. As in
  Prometheus they are many-to-many, and `group_left` and `group_right` do
  not apply. `and` keeps a left point where a matching right series has a
  value at that step, and `unless` where none does; both keep the left
  series' labels and name. `or` returns the left series, plus each right
  series' points at steps where no matching left series has a value, each
  with its own labels; a right series with the same labels as a left one is
  merged into it. Unlike Prometheus, `foo or bar` gives series with no
  `__name__`, and a `foo` and a `bar` series with the same labels are one
  series. In raw mode a series has a value wherever its last point is held,
  as for an arithmetic operand. A merged `or` series has its points at the
  sample times of both sources, as the result of a raw arithmetic join
  does: at each, the left series' held value, else the right's. With a
  `histogram_quantile` operand they are not supported yet and return an
  error.
- **Added:** the PromQL function `scalar(v)`. At each step it is the value
  of `v` where `v` has exactly one series, and NaN where it has none or
  several (in raw mode, where it has none there is no point).
  `x / scalar(sum(x))` is each series' share of the total. A range query of
  it gives one series without labels; an instant query gives a scalar. In
  raw mode `scalar(v)` takes `v`'s value at a time as an aggregation join
  does, and `x OP scalar(v)` has points at `x`'s times only. With a
  `histogram_quantile` argument it returns an error. Before, it failed with
  `function scalar requires a matrix-selector argument`.
  metriken-query 0.1.1 through 0.9.x had `scalar()` and `vector()`; 0.10.0
  through 0.52.2 refused both.
- **Added:** the PromQL function `vector(s)`: one series without labels
  holding `s` at every step. `sum(x) or vector(0)` draws the steps where `x`
  has no series as 0. Against labelled series, `x or vector(0)` adds a 0
  series without labels beside them and fills none of their gaps.
- **Added:** the PromQL function `time()`: each step's evaluation time in
  seconds. A range query of it gives one series without labels; an instant
  query gives a scalar. Before, it failed with `function time requires
  arguments`.
- **Added:** the PromQL function `absent(v)`: one series that is 1 at the
  steps where `v` has no point. When `v` is a selector, its labels come from
  the selector's `=` matchers as Prometheus derives them; otherwise it has
  none. A metric the source does not hold leaves `v` with no series, so
  `absent(nosuch)` is 1 at every step, as in Prometheus. In raw mode it is 1
  where no series of `v` has a value held at that time, as in an aggregation
  join. With a `histogram_quantile` argument it returns an error. Before, it
  failed with `function absent requires a matrix-selector argument`. As
  elsewhere, a counter is read through `rate()`: `absent(rate(c[1m]))`.
- **Changed:** a `.rez` query with no selector (`vector(1)`, `time()`,
  `1 + 2`) is evaluated over the range and step asked for, and an instant
  one at the archive's end. Before, it failed with `query references no
  metric present in this .rez`. A query whose selectors are all inside
  `absent(...)` and name no metric a recording it reaches holds
  (`absent(nosuch)`) is evaluated the same way. A selector inside `absent`
  whose matchers leave out the recording holding its metric gives no series:
  `absent(x{source="b"})`, with `x` only in recording `a`, is 1. Outside
  `absent`, a selector naming a metric the archive does not hold is still
  refused: `nope` and `nope or vector(0)` with that error, `x + nope` with
  `Metric not found: nope`.
- **Fixed:** in metriken-query 0.37.0 through 0.52.2 (the scope case from
  0.43.0), a `.rez` query with a selector naming a metric that no recording
  it reaches holds, because a label matcher or the query's scope leaves out
  every recording holding it, was empty as a whole. That selector now has
  no series and the rest of the query is evaluated: with `x` only in
  recording `a`, `x{source="b"} or y` gives `y`,
  `sum(x{source="b"}) or vector(0)` is 0, and `x{source="b"} + y` is still
  empty. Scoped to recordings that do not hold `x`, `sum(x) or vector(0)`
  is 0 and a plain `x` is empty. The selector is still read as its kind: a
  bare `x` where `x` is a counter fails with `x is a counter`, as it does
  when a recording the query reaches holds it. A name held as a counting
  histogram in one recording and a gauge histogram in another is read as a
  counting histogram, so `histogram_quantile(0.5, h)` is empty rather than
  refused as both.
- **Fixed:** in metriken-query 0.10.0 through 0.52.2 a division by zero
  between two scalars (`1 / 0`) gave NaN; it is now ±Inf (NaN for `0 / 0`),
  as in Prometheus. This includes `scalar(...)` and `time()` operands, as
  in `scalar(v) / 0`. A division with a vector operand (`x / 0`,
  `x / scalar(y)`, or `x / y` where `y` is 0) still drops the point.

### metriken-query 0.52.2

Requires metriken-storage 0.14.2.

- **Changed:** `ArchiveReader::sample_timestamps` lists the rows of a copy
  kept under a fresh uuid as rows of its origin (metriken-storage's
  `SourceInfo::identity`), as it lists a copy under the origin's uuid.

### metriken-storage 0.15.3

- **Fixed:** in metriken-storage 0.1.0 through 0.15.2 (and the archive
  writer of metriken-archive 0.2.0 through 0.4.0), a long-running
  `SourceRecorder` with retention (`evict_before`) whose long tables'
  occupants come and go grew its memory without bound: it kept every
  occupant it had seen (its identity string, number and hash-table
  entries) after retention had dropped the occupant's rows. `evict_before`
  now forgets the occupants absent since its cutoff. One that returns is
  numbered afresh and its labels written again, so a reader shows its rows
  from before and after as two series that differ only in `__occupant__`.
  Without retention nothing changes.

### metriken-storage 0.15.2

- **Changed:** an identity layer document (`metriken.layer.recorder`,
  `.producer`, `.user`) is stored as its entries alone, without the
  `labels` and `metadata` cache of their fold. A producer whose handshake
  metadata carries a large template had it stored three times in each
  source's metadata, and now twice: a source with a 174,128 B template
  goes from 584,074 B of metadata to 379,230 B. `LayerDoc`'s `Serialize`
  output no longer includes `labels` or `metadata`, so a `LayerDoc` a
  caller serializes and deserializes comes back with them empty.
  `Layers::read` and `read_recorder` rebuild them from the entries and
  ignore a cache stored by metriken-storage 0.6.0 through 0.15.1. Those
  versions read the new form, since they fold the entries too, but a
  `LayerDoc` they read from it has empty `labels` and `metadata`.

### metriken-storage 0.15.1

Requires dendro 0.8.3.

- **Added:** `reindex::reindex_archive` (feature `write`) does what
  `reindex::reindex` does over an `ArchiveMut` the caller already holds
  (from `ArchiveMut::open`, `create` or `create_in_memory`), so a caller
  that is already editing the archive need not drop its handle and reopen
  the file: the reopen is refused as `InUse` while a child process forked
  during the hold has not exec'd or exited, and another process can open
  the file in between. It refuses an archive before schema 5 as `reindex`
  does, with an error that names no path.
- **Changed:** every error `reindex::reindex` returns after opening the
  archive now starts with the archive's path, where only the schema
  refusal did; such an error is now a message and no longer downcasts to
  `dendro::Error`. An error from opening the archive is returned as it was.

### metriken-storage 0.15.0

Requires dendro 0.8.3.

- **Changed:** when a file carries dendro's stamp and SQLite refuses it as
  not a database, `RezDb::is_dendro` calls it dendro and `RezDb::open`
  refuses it as one, where both failed with `failed to read <path>'s
  application_id: file is not a database`. `RezDb::open_bytes` refuses such
  bytes as a dendro archive too, where it failed with `failed to read the
  uploaded file's application_id: file is not a database`. Both path
  functions still read `application_id` through SQLite first, and read the
  header with `dendro::archive::sniff` only when SQLite refuses the file.
  `is_dendro` returns `false`, where it returned an error, for a file of 2
  bytes or more that SQLite refuses as not a database and that carries no
  stamp, including one shorter than the 100-byte header and a dendro format
  v6 file (which dendro 0.8.3's `sniff` does not recognise). On Windows it
  also covers a 1-byte file, which SQLite's Windows file layer refuses and
  its unix one (Linux, macOS) opens as an empty database. `open`'s errors
  for a missing file and for a file that is neither SQLite nor stamped are
  unchanged.
- **Changed:** `ArchiveReader::from_catalog` (and so
  `ArchiveReader::open_read_groups`,
  `ArchiveReader::open_read_groups_overlaid`, `rez::open_recordings` and
  `rez::open_with_pool`) reads every table through the catalog the
  archive was opened with. A file's tables used to reopen it once per
  table on its first query and once per catalog question (occupant
  streams, an identity index, `has_row_in`); the `reopen` argument is no
  longer called. A file renamed over the path after the open is not read:
  queries answer from the file opened, where a table first queried after
  the rename used to fail. Segment fetches and catalog reads of tables
  queried in parallel take one lock, where each table of a file archive
  had its own connection; the cost is not measured.
- **Breaking:** a reader opened by path holds its connection to the file
  from the open until it is dropped, queried or not. This covers
  `ArchiveReader::open_read_groups`,
  `ArchiveReader::open_read_groups_overlaid`, `rez::open_recordings`,
  `rez::open_with_pool`, and `ArchiveReader::from_catalog` over a
  `DendroCatalog::open`. `dendro::archive::ArchiveMut::open` of the file is
  refused as in use while such a reader is held; before, it was refused
  only after a query. Drop every reader of the file before calling
  `dendro::archive::ArchiveMut::open` on it.
- **Added:** `catalog::evicted_error` and `catalog::is_evicted`. The
  reader asks a catalog read again, up to three times in all, when it
  fails with an eviction (rows removed by retention after the read's view
  was taken). dendro 0.8.3 reports no eviction as an error; this is for
  dendro's format v6 `Error::Evicted` and for other `Catalog`
  implementations.
- **Fixed:** a V1/V2 snapshot holding two entries of one name told apart
  by metadata (`cpu_usage{id="0"}` and `cpu_usage{id="1"}`), staged through
  `SourceRecorder::stage`, failed to seal with `failed to encode a <sampler>
  segment: ... all columns in a record batch must have the same length`.
  `MsgpackToArchive` returned that error on a raw recording from rezolus 5.6
  to 5.17 holding two external metrics of one kind, as those releases named
  every external metric `""`. Two entries told apart only by kind (a
  counter and a gauge both named `x`) sealed, but the second kind's entry
  was dropped. Each entry of a repeated name is now written to its own
  column, and every series reads back. Entries told apart only by a key
  that is not a label (`unit`, `metric_type`, ...) still share one label
  set, and a query of that series returns an error (`... is two or more
  stored series with one label set ...`). The first entry of a name keeps
  the name as its column unless another entry's key took it; a later one is
  written as `<name>#<n>` and carries the name as `metric` unless its
  metadata has one. An entry repeating another of its snapshot with the
  same kind and metadata is recorded once. An entry whose kind or metadata
  changes during a recording is written to a new column from that row, so
  its rows carry the new metadata; before, its rows up to the next segment
  carried the old metadata or, for a change of kind, were dropped. Affects
  metriken-storage 0.1.0 through 0.14.2; `MsgpackToArchive` since 0.5.0.

### metriken-recorder 0.17.1

- **Fixed:** a recorder with `retain` ran a retention pass on every tick,
  including ticks before anything was old enough to drop. Each pass costs
  the archive writer several statements per stream and two write
  transactions, and a rolling buffer with a 600 s window and a 1 s
  interval spent most of its CPU on them. A pass now runs once the
  window's start is past the recording's oldest row, and after that each
  time the start has moved a sixtieth of the window, so up to two
  sixtieths of the window more can be kept. Affects metriken-recorder
  0.1.0 through 0.17.0.

### metriken-recorder 0.17.0

Requires metriken-storage 0.15.0.

- **Breaking:** takes metriken-storage 0.15 (was 0.14), whose
  `WriterConfig` this crate re-exports.
- **Fixed:** a `LocalSource` whose snapshot is V1/V2 and holds two entries
  of one name told apart by metadata could not be sealed. In
  metriken-recorder 0.13.1 through 0.16.0 that source stopped with
  `Event::SourceFailed` and its recording was finalized without those
  rows; in 0.1.0 through 0.13.0 the recording failed for every source with
  `Event::Failed`. Two entries told apart only by kind were recorded
  without the second, in 0.1.0 through 0.16.0. Each entry is now recorded
  (metriken-storage 0.15.0).

### metriken-storage 0.14.2

Requires dendro 0.8.3.

- **Changed:** a dendro source copied under a fresh uuid because its
  archive already held the source (dendro's `copy_sources_into_as_copies`)
  is grouped as a copy of that source: process groups take
  `SourceInfo::identity` (dendro's `SourceRow::identity`: the uuid of the
  first source in a chain of copies), so two snapshots or dumps of one
  buffer copied into one archive are one process, gaps and overlap
  included, as two copies under one uuid were. `SourceInfo::uuid` stays the
  source's own uuid, so a `Scope` or an overlay's `SourceSelector::Uuid`
  naming it selects that source alone. `UuidGroup::uuid` is the identity
  its sources share, which can be a uuid no source in the archive carries.
- **Added:** `Catalog::source_identities` (defaulting to each source's
  uuid), `SourceInfo::identity` and `SourceInfo::with_identity`.

### metriken-exposition 0.28.0

Requires dendro 0.8.1.

- **Breaking:** takes dendro 0.8 (was 0.7). `FrameProducer::opening`
  returns `dendro::Result`, so a caller that also depends on dendro moves to
  0.8 with it. The stream is still replication protocol version 1, which
  dendro 0.8 reads.

### metriken-storage 0.14.1

Requires dendro 0.8.2.

- **Changed:** opening a segmented table stores each series' label set
  once, shared by the indexes built at open, where it was copied into
  each. The first query on a table of 161,222 task series takes 1.43 s
  where it took 2.13 s, and leaves 1.47 GB resident where it left 2.27 GB.
  On a 9.6 h recording with a wide task table, it takes 4.07 s where it
  took 4.36 s, with the same resident memory.
- **Changed:** opening a segmented table no longer copies every column
  descriptor of each segment for each list it builds from them, and looks
  each column up in its index once. On the 9.6 h recording's wide task
  table, the first query takes about a third less time: 2.90 s where the
  build before took 4.38 s in the same session, and the single lookup
  takes off a further 5% (2.82 s to 2.67 s).
- **Added:** `DataSource::columns_desc_ref`, the column descriptors
  borrowed, for a source that holds them. `None` by default.
- **Changed:** a sealed segment's names index holds what opening its table
  takes from the segment's footer, and the open reads that instead of
  fetching the segment. On the 9.6 h recording, copied into a current
  archive and re-indexed, the first query on its wide task table takes
  1.31 s by median (1.30–2.14 s over five runs) where the build before
  took 2.45–2.81 s on a copy of the same segments with the earlier
  indexes. A reader of this version opens such an archive
  in about 0.02 s and 11 MB more; a reader before it, which decodes every
  segment's index and keeps the third frame, about 0.05–0.09 s and 29 MB
  more.
  A segment's index gains a third frame and is larger: on a fresh 100 ms
  recording, the
  `syscall_counts_cgroup` table's indexes are 29.9% of its segment bytes,
  against 24.8% before. A segment written by an earlier version is
  fetched and parsed as before. A table whose segment is damaged but whose
  index is intact now opens, and a query over it skips that segment with a
  warning; before, the table did not open.
- **Added:** `reindex::reindex` (feature `write`) rewrites an archive's
  names indexes in place, through dendro's `replace_segment_index`, without
  re-encoding its segments. It refuses an archive before schema 5, where
  reading an index reads its segment; copy such an archive into a current
  one first.
- **Added:** `SegmentStore::caller_indexes`, each segment's stored index,
  for an open to read parts from. Empty by default.
- **Changed:** `SegmentedSource::file_metadata` no longer reports
  `ARROW:schema`.
- **Added:** `ColumnPosition` implements `Serialize` and `Deserialize`.

### metriken-storage 0.14.0

Requires dendro 0.8.1 and metriken-exposition 0.28.0.

- **Breaking:** takes dendro 0.8 (was 0.7). `DendroCatalog` and
  `Encoder::for_archive` carry dendro types, so a caller that also depends
  on dendro moves to 0.8 with it. Archives written through dendro 0.8 hold
  at most one source per uuid: a `copy_sources_into` of a source the
  destination already holds, such as an archive and its own copy or two
  dumps of one buffer, is refused as `Error::DuplicateSource`. An archive
  an earlier dendro wrote with such copies still reads, its copies as one
  read group. Every writing handle leaves an `<archive>-lock` file beside
  the archive; see dendro 0.8.0's notes.
- **Changed:** `to_dendro::convert_path` and the other conversions that
  write at a staging path remove the staging archive's `-lock` file with
  it, so the output they publish has none beside it. `MsgpackToArchive`,
  which writes at the output, removes the `-lock` file with the archive
  after a failure and leaves it after a success.
  `rez::to_dendro::convert_v3_to_dendro` writes at `dest` and leaves
  `<dest>-lock` beside it; a caller that stages and renames removes the
  staging path's. An output in a directory that does not exist is reported
  as a failure to lock `<output>-lock`.
- **Changed:** `SourceRecorder` does not stage a row whose timestamp is at
  or below the newest row it staged for that stream, as when a source's
  clock steps back, and logs the first as a warning naming the source.
  dendro 0.8 drops such a row, and when it was the first of a new schema
  the rows after it were left without one and lost at the next seal; the
  next row staged states the schema. `MsgpackToArchive`'s count of snapshots includes those whose rows
  were not staged.
- **Added:** `SourceRecorder::rows_behind`, the count of rows not staged
  for that reason.

### metriken-query 0.52.1

- **Changed:** a grid `rate`, `irate` or `increase` over many series is
  faster. Each series' points start at its first sample instead of being
  walked from the range's start, and a range that ends at the source's
  last row no longer hashes every series' labels to look up rows after
  it. Results are unchanged. `sum(irate(task_cpu_usage[5m])) / 1e9` over
  161,222 task series at a 100 ms interval, warm: from 0.78–0.85 s to
  0.29 s.

### metriken-query 0.52.0

Requires metriken-storage 0.14.0.

- **Breaking:** takes metriken-storage 0.14 (was 0.13), whose types this
  crate re-exports (`Labels`).

### metriken-recorder 0.16.0

Requires dendro 0.8.1, metriken-exposition 0.28.0 and metriken-storage
0.14.0.

- **Breaking:** takes dendro 0.8 (was 0.7), whose `WalRow` and `Frame` this
  crate re-exports, and metriken-storage 0.14. Through dendro 0.8 a
  recording's archive has an `<archive>-lock` file beside it, left in place
  when the recorder exits, and a second writer on the archive is refused as
  `Error::InUse`. A retention pass keeps live rows older than the cutoff
  until their stream seals; see dendro 0.8.0's notes. Through
  metriken-storage 0.14, a row at or below its stream's newest row, as from
  a producer whose clock stepped back, is not recorded.
- **Changed:** a recording discarded because nothing was recorded removes
  its `-lock` file with the archive.

### metriken-charts (unreleased)

- **Added:** the host's `getTimeZone`, returning `'local'` or `'utc'`, sets
  the zone of a chart's time-axis labels and tooltip timestamps; any other
  value is read as `'local'`. A chart already drawn redraws in the new zone
  on its next `update()`, keeping its zoom. Without it, times are local.
- **Fixed:** a tooltip printed the UTC date with the local time of day, so
  in the hours when the local and UTC dates differ it showed the wrong date.
  In every released metriken-charts through 0.1.8.

### metriken-charts 0.1.8

- **Added:** `time_range`, `[start, end]` in the seconds of the chart's
  time axis. A chart whose spec has one draws its time axis over that
  window instead of over its data's extent, and its zoom percentages, the
  narrowest zoom and the zoomed y-rescale use the window too. A page sets it
  when the data may not cover the window it queried, so charts of one window
  share an axis and the stretches without data are blank at their position.
  A spec without one draws as before, except that a one-sample entity
  heatmap draws a 1 s column instead of filling to the plot's right edge.

### metriken-charts 0.1.7

- **Fixed:** a percentile chart on a log y-axis where every value is 0 showed
  an empty axis of 1 to 10; it now shows "all values are zero" (or "no data"
  when it holds no value it can draw, or "no positive values to draw on a log
  axis" when it holds a negative value and no positive one). On a chart that
  also holds positive values, a value of 0 was left out of the plot (or, with
  ECharts 5.4 as rezolus bundled before metriken-charts, collapsed the whole
  axis to 1 to 10). The axis now starts at the power of ten at or below the
  smallest positive value, and a 0 is drawn there as a clamped point whose
  tooltip shows 0. Applies to the zoomed-out band view and the
  native-resolution dots. `null`, `NaN` and `-Infinity` stay gaps. When a
  log-axis line or multi chart is zoomed, values of 0 or less no longer set
  the axis minimum, and a zoomed window holding only such values keeps the
  previous axis. On a zoomed percentile chart they count at the axis floor.
  Linear-axis charts are unchanged.

### metriken-charts 0.1.6

- **Changed:** a chart tooltip lists its rows by value, largest first,
  within the pinned and unpinned groups. A row clamped to the chart's range
  sorts by its raw value. A line or multi-series row whose value is
  `+Infinity` comes first and one at `-Infinity` after every finite value.
  Rows with no value (`null`, `NaN`) go last. Rows with equal values keep the
  earlier name order. Per-CPU
  (`id=`) rows were listed in id order and now sort by value like the rest,
  and compare-mode rows (baseline, experiment) change places where their
  values cross.

### metriken-charts 0.1.5

Additive (0.1.5): a spec without `format.unit` formats as before, apart
from the two histogram heatmap fixes below.

- **Added:** `format.unit`, the unit a series is stored in (`seconds`,
  `milliseconds`, `microseconds`, `nanoseconds`, `bytes`, `kilobytes`,
  `kibibytes`, `megabytes`, `mebibytes`, `gigabytes`, `gibibytes`, `bits`,
  `percent`, `ratio`, `celsius`, `hertz`, `cores`). `unit` is the unit of
  the values the query returns; set it only when the query has not
  rescaled them. A `unit_system` of another dimension ignores it. Within
  the unit's dimension a chart multiplies each value into its unit
  system's base before scaling and suffixing it: a `seconds` value by 1e9
  for `time`, a `kibibytes` value by 1024 for `bytes` or `datarate`, a
  `percent` value by 0.01 for `percentage`. With no `unit_system` the
  unit's own system is used. `percentage` is read as `percent` (0 to 100):
  rezolus samplers and metriken-recorder 0.12–0.14 write that name. Line,
  multi-series and percentile (dots and decimated bands) axes and
  tooltips, and heatmap and quantile heatmap tooltips and colour legends,
  apply it. A histogram heatmap labels its bucket bounds in the unit, and
  in nanoseconds without one, as before.
- **Added:** `resolveUnit(format)` and `STORED_UNITS` in `util/units.js`;
  `formatWithUnit`, `createAxisLabelFormatter` and `getBaseYAxisOption`
  take an optional factor.
- **Added:** the unit systems `temperature` (°C) and `cores`, and
  `Unit::Temperature` and `Unit::Cores`.
- **Added:** `PlotBuilder::with_stored_unit`, which sets `format.unit`.
- **Added:** `specForSourceMetric` uses a catalog entry's `unit`. A counter
  in a bytes unit is drawn as `datarate` and one in `bits` as `bitrate`,
  with the unit. A counter in a time unit has its rate divided by
  `1e9 / factor` in the query (nothing for `seconds`) and is drawn as
  `percentage`. A `bits` gauge is drawn as a count of bits. Other metrics
  carry the unit. A catalog entry without `unit` gives the spec it gave
  before.
- **Fixed:** a histogram heatmap raised every bucket bound below 1 to 1,
  so a histogram in seconds or a ratio (bounds 0.005, 0.01, ...) drew its
  buckets below 1 with no height and its axis from 1. It now draws them on
  its log axis, with the first bucket starting a decade below the
  smallest positive bound. A histogram whose positive bounds are all at
  least 1 draws as before.
- **Fixed:** a histogram heatmap whose counts were all 0, or all in
  buckets above `range.max`, threw `RangeError: Invalid typed array
  length`. It now draws no data.

### metriken-recorder 0.15.0

Requires metriken-storage 0.13.0 (`prometheus_units`, below).

- **Breaking:** a recording no longer fails when its last source fails or
  is refused. When a source fails (`Event::SourceFailed`) or is refused and
  no source is left `Pending`, `Activating` or `Active`, the recorder emits
  the new `Event::NoneRecording` once, keeps the archive open and keeps
  ticking. `Recorder::finish` then finalizes the archive, including the rows
  committed before the failures, and returns `Ok(Summary)` with each
  source's state. Before, the recorder emitted `Event::Failed` with "no
  source is left recording", stopped ticking, and `finish` returned
  `Error::Archive`. `NoneRecording` also fires when the recorder starts with
  no source `Pending` or `Active` (every endpoint refused at detection, or
  none given). It is not emitted once `finish` has begun. A recording in
  which no source delivered a frame, a scrape or a pass is still removed
  (`Summary::discarded`). `Event::Failed` and `Error::Archive` now mean
  only an archive error: a commit, seal, retention, metadata write or added
  recording that fails, or the writer task stopping, emits `Event::Failed`,
  and `finish` then returns `Error::Archive`, as it does for a finalize or
  join error.
- **Breaking:** a local source whose `pass` panics fails alone
  (`Event::SourceFailed`, "its pass panicked: …"); the other sources keep
  recording. Before, the panic failed the recording (`Event::Failed`) and
  left the archive unfinalized.
- **Breaking:** the Prometheus converter stores every series under the
  name the exporter serves it as, with the value it serves: a
  `_seconds` series in seconds, a `_ms` series in milliseconds, a `_bits`
  series in bits, a `_percent` series in 0 to 100. The `unit` key is the
  unit the name's token or the metric's `# UNIT` line gives, by its name
  in `metriken_storage::prometheus_units::UNITS` (`seconds`,
  `milliseconds`, `bytes`, `percent`, …); a `_count` sample and a
  histogram's overflow series have none. Before, such a series was stored
  in nanoseconds or bytes under a converted name (`rpc_seconds_sum` as
  `rpc_nanoseconds_sum`, `rx_bits_total` as `rx_bytes_total`) with the
  exporter's name in `__prometheus_name__`, and a `_percent` series had
  `unit="percentage"`. A reader querying the converted names, or
  matching `__prometheus_name__`, finds nothing in a new recording; one
  that took a time series' values as nanoseconds reads seconds,
  milliseconds or microseconds, as the `unit` key says.
- **Breaking:** a histogram's bounds are stored as integers: each `le` is
  multiplied by a scale, written as `scale` when it is not 1, and rounded
  (it was truncated, so bounds 0.1, 0.25 and 0.5 stored 0.25 as 2 and read
  a p50 of 0.2). A time unit has a fixed scale, its nanoseconds per unit:
  `seconds` 1e9, `milliseconds` 1e6, `microseconds` 1e3, `nanoseconds` 1,
  so a `_seconds` histogram is stored in nanoseconds whatever its smallest
  bucket, and two endpoints' histograms of one name pool. Any other
  histogram takes the smallest power of 10, at most 1e9, that makes every
  finite bound an integer (0.1, 0.25, 0.5 take 100; 0.0003 takes 10_000).
  The overflow bound takes the same scale. Two bounds that land in one
  bucket of the `histogram` crate add their observations there. A time
  histogram's resolution is 1 ns: a bound below half a nanosecond (a
  `_ns` bound of 0.4, a `_us` bound below 0.0005, a `_ms` bound below
  5e-7) rounds to 0, its observations are counted at 0, and the converter
  logs it at `debug`; so does any bound below 5e-10 at the cap.
  metriken-query divides by `scale`, so the histogram reads in its unit.
  Its `_sum` is in the exporter's unit, unscaled. The overflow series is
  `<exporter name>_overflow` (`rpc_seconds_overflow`).
- **Breaking:** the collision path is removed: two exporter names that
  would have been stored under one name are stored under their own names,
  as every series is. A `# HELP` text is kept under the exporter's name
  only.

### metriken-storage 0.13.2

- **Changed:** `SegmentedSource::counter_streams` no longer fetches
  segments where the series' column is all null.

### metriken-storage 0.13.1

- **Fixed:** `BufferPool::put_histogram_snapshots` charges a block what it
  allocates: a slot for each row, and each snapshot's bucket vectors by
  capacity. It charged the vectors' lengths, so a snapshot with one
  non-zero bucket was charged 12 of the 96 bytes it takes, and a pool of
  sparse histogram blocks held several times its budget. Browsing a 2 h
  recording with a 64 MiB pool, jemalloc's allocated bytes at the peak fell
  from 231 to 184 MiB, and peak RSS from 346–355 to 320–323 MiB. A 12 h
  v3 `.rez` with a 2 GiB pool peaked at 4809–4816 MiB RSS, from 5061–5079
  MiB. A block whose charge now exceeds the whole budget is not cached, as
  for any block (#400).
- **Changed:** A segmented table keeps the segments its queries open in its
  `BufferPool`, charged against the pool's budget with the blocks decoded
  from them. Each table kept its own cache of opened segments, each with a
  budget of the whole pool, so a reader of many tables held many times the
  pool in opened segments, none of it counted by the pool. The budget now
  covers both, so a pool sized for decoded blocks alone keeps fewer of
  them, and `BufferPool::stats` (`entries`, `bytes_used`),
  `current_bytes` and `clear` include the opened segments; hit and miss
  counts do not. A segment that does not fit in the budget beside the
  blocks one series decodes from it is evicted while a query reads it, so
  it is opened again for each series; a table's cache kept at least one.
  `SegmentedSource::cached_segments` counts the segments the reader would
  find in the pool. `Handover::without_segments` returns the handover
  unchanged: a handover holds no opened segments, and a reader reopened
  with `ArchiveReader::reuse_from` finds, while the pool holds them, the
  keyed segments that earlier readers in its chain of handovers opened,
  including when a reader in the chain was never queried. A dashboard
  browse of a 12 h v3 `.rez` with a 2 GiB pool, with jemalloc as the
  allocator, peaked at 5061–5079 MiB RSS before this change and the
  histogram charge above, at 3546–3547 MiB with this change alone, and at
  3319–3356 MiB with both (two runs each; #400).
- **Added:** `ChunkReader::unread_start`, a time no row of a reader's
  unread segments is before, known without reading them (provided;
  `None` by default), and `CounterScan::unread_start`. A segmented
  table's scan gives it from its catalog.
- **Changed:** `scan::interleave` reads a scan not read yet in time order
  with the others when the scan gives `unread_start`. It read every such
  scan before the others; a scan that gives no start still is.

### metriken-storage 0.13.0

- **Breaking:** `prometheus_units` gives a Prometheus series' unit and no
  longer renames or converts. `UNITS` lists each unit token with the
  `unit` value written for it: `seconds`; `milliseconds` (from
  `milliseconds`, `ms`, `msec`); `microseconds` (`microseconds`, `us`);
  `nanoseconds` (`nanoseconds`, `ns`); `bytes`; `kilobytes` (`kilobytes`,
  `kb`); `kibibytes` (`kibibytes`, `kib`); `megabytes` (`megabytes`,
  `mb`); `mebibytes` (`mebibytes`, `mib`); `gigabytes` (`gigabytes`,
  `gb`); `gibibytes` (`gibibytes`, `gib`); `bits`; `percent`; `ratio`;
  `celsius`; `hertz`; `cores`. `unit(name, unit_line)` returns the unit of
  a series served as `name` whose metric's `# UNIT` line is `unit_line`:
  the line's when it is in `UNITS`, else the name's token, and `None` for
  a `_count` or `_bucket` sample. Removed: `PROMETHEUS_NAME_LABEL` (and
  its re-export at the crate root), `normalize`, `Normalized`,
  `fallback_candidates`, `TOKENS`, `Unit`, and
  `SamplerReader::holds_labeled`. `unit_of` returns the `unit` value
  (`Option<&'static str>`) where it returned a `Unit`. `SUFFIXES` and
  `split_suffix` are unchanged.
- **Breaking:** `HistogramRow` gains `scale: f64`, the factor the row's
  bucket bounds and overflow bound are its values times: its column's
  `SCALE_KEY`, 1 for a column without one (or whose value is not a finite
  positive number). The parquet, segmented and memory readers fill it, so
  a struct literal of `HistogramRow` must add the field. `Memory` gains
  `set_histogram_scale(name, labels, ts, scale)`, which sets a series'
  scale from its row at `ts` on.
- **Added:** `DataSource::metric_units(name)`, the distinct values of the
  `unit` storage key on metric `name`'s columns, sorted, `None` for a
  column without one; empty by default and for a name the source does not
  hold. The parquet, segmented, lazy, labeled, recordings and union
  sources and `Memory` answer it, and `source::merge_units` merges several
  sources' answers. A source wrapping others must forward it, or its
  metrics have no unit. `ArchiveReader::metric_units` answers it from a
  map of each table's names' units, built on the first call from its
  parts' footers in order (sealed segments, then the live tail) and kept
  for the reader's life, without building the table's reader; a unit that
  changed in a later part of one table is not seen.
  `Memory::set_unit(name, labels, unit)` records a
  series' unit, the latest call holding.
- **Docs:** `SCALE_KEY` describes what metriken-recorder's converter
  writes (a fixed scale for a time unit, else the power of 10 that makes
  every bound an integer), that it applies to `OVERFLOW_BOUND_KEY` too,
  and which readers divide by it.

### metriken-query 0.51.0

- **Added:** `increase(x[r])`: the counter's increase across the window
  `rate(x[r])` is over. For a series that starts inside the window it is
  the increase since its first row; it is not extrapolated to the window's
  start. Over a process group it sums the members' parts of the window,
  across a restart each epoch's own part.
- **Added:** comparison operators (`==`, `!=`, `>`, `<`, `>=`, `<=`), with
  and without `bool`, between a vector and a scalar and between vectors.
  Without `bool` a comparison keeps the points where it holds; with `bool`
  it gives 1 or 0, with a band of `[0, 1]` where the operands' bands leave
  the comparison undecided.
- **Added:** `min_over_time`, `max_over_time`, `sum_over_time`,
  `count_over_time`, `last_over_time`, `present_over_time`,
  `stdvar_over_time`, `stddev_over_time` and `quantile_over_time`, of a
  gauge (a counter is refused, as for `avg_over_time`).
- **Added:** subqueries (`expr[r:s]`) as the argument of a `*_over_time`
  function.
- **Changed:** a scalar operation that leaves a histogram function's
  series without points drops the series, as the streaming path does.
- **Fixed:** a grid `irate` reads back its step and four of the
  counter's intervals, or its `[range]` when that is longer, so the
  range's first point is no longer missing when the `[range]` did not
  reach the row at or before `start - step` (for example `irate(x[1s])` at
  a 1 s step over rows between grid points). Under cross-cadence
  evaluation, when an evaluation timestamp falls in the range, it reads
  back from the last evaluation timestamp before the range's start.
- **Fixed:** a scalar operation on a histogram function's result scales
  its `bands` as it scales its `intervals`.
- **Fixed:** in raw mode, a point a binary operator drops (a division by
  zero) no longer lets a join hold the point before it across it.

### metriken-query 0.50.3

- **Fixed:** strided histogram functions read each series' rows after the
  end of the range until the windows at the end are closed, instead of
  stopping at the end of the range.
- **Changed:** while rows follow the end of a range, the partial window
  holding an end that is not a multiple of the stride gives no point; it
  was stamped at its last row.

### metriken-query 0.50.2

Requires metriken-storage 0.13.2.

- **Fixed:** `rate`/`irate` read until the next sample of each series (if
  one exists) instead of stopping at the end of the range.

### metriken-query 0.50.1

- **Changed:** `SegmentedParquetReader` keeps the segments its queries
  open in its `BufferPool`, within the pool's budget, and a reader opened
  with `open_after` finds an earlier reader's keyed segments there; see
  metriken-storage's entry. `cached_segments` counts the segments the
  reader would find in the pool. Requires metriken-storage 0.13.1
  (#400).
- **Fixed:** `rate` and `irate` over a source spanning a producer
  restart (a source holding several producer epochs, each a member of
  its process group), and over a source clipped by a query scope's span,
  alone or in a process group, take the batched rate path, one scan per
  member, each clipped to its span's rows. They took the per-series
  path, which evaluates each member's series one at a time and holds
  every series of every member at full resolution before the
  aggregation. On a 12 h recording of 655 cgroups with one agent
  restart, `sum(irate(cgroup_syscall[5m]))` for display, run alone with
  a 512 MiB pool, peaks at 2995–2996 MiB RSS in 2.0 s, from 6817–6844
  MiB in 17.5–17.8 s (two runs a side, on a loaded machine); a dashboard
  browse of 426 queries with the same pool peaked at 4428–4499 MiB, from
  8270–8320 MiB (four runs a side), with every answer the same to 9
  significant digits. These figures are from builds without #406 and
  #407 (metriken-storage, above).
- **Fixed:** the batched rate path holds fewer points while it combines
  a process group's members, notably over a source that spans a producer
  restart. It passes points on after each segment it reads rather than
  after each chunk of up to eight; a member whose span starts later (a
  later producer epoch) no longer holds back the points before its
  start; and scans are interleaved in time order (see metriken-storage's
  `scan::interleave` entry), so a later epoch is not read ahead of an
  earlier one. On a 12 h recording of 655 cgroups with one agent
  restart, a dashboard browse of 426 queries peaked at 1640–1695 MiB RSS
  with a 512 MiB pool, from 3804–3869 MiB, and at 3204–3233 MiB with a 2
  GiB pool, from 5373–5412 MiB. Read from a v3 `.rez` of the same
  recording, which records no restart and so reads as one member with no
  union stage, the peaks were unchanged (1810–1848 against 1837–1839 MiB
  with a 512 MiB pool, 4049–4065 against 4060–4069 MiB with 2 GiB).
  Three runs a side from four interleaved rounds; the first, run while
  other builds loaded the machine, read up to 2807 MiB lower in five of
  its eight cells and is left out; every answer the same to 9
  significant digits.
- **Fixed:** the batched rate path's union stage passes a process
  group's points on as each sample makes them answerable, rather than
  after each segment, so a combined series' point waits only until every
  member of its unit has read the nine rows after it that the coverage
  rule needs (about nine points per series in the restart test). On the
  12 h recording above, a display of `sum(irate(cgroup_syscall[5m]))`
  with a 512 MiB pool peaked at 381–388 MiB RSS, from 858–871 MiB (two
  runs a side), and the 426-query browse at 1440–1456 MiB, from
  1625–1676 MiB with a 512 MiB pool, and at 2940–2957 MiB, from
  3191–3235 MiB with 2 GiB (four runs a side). The same recording as v3
  `.rez`, which has no union stage, peaked at 1831–1854 MiB against
  1821–1846 MiB (and one run at 1621) with 512 MiB, and 4063–4079
  against 4058–4081 MiB with 2 GiB; every answer the same to 9
  significant digits.

### metriken-query 0.50.0

- **Breaking:** a histogram function divides each value it takes from a
  bucket by the rows' `scale` (`HistogramRow::scale`, a column's
  `SCALE_KEY`), so it reads in the histogram's unit: `histogram_quantile`,
  `histogram_quantiles` and their bands and intervals, a quantile's
  overflow band, `histogram_mean`, `histogram_sum` and
  `histogram_heatmap`'s bucket bounds, over an archive, a parquet file or
  a live `MemoryStore` (whose ingest takes `scale` from each snapshot's
  histogram metadata). A histogram stored with `scale` reads in its
  exporter's unit, divided by `scale`. A `_seconds` histogram, which
  metriken-recorder 0.12.0 to 0.14.0 stored ×1e9 as `<name>_nanoseconds`,
  is stored ×1e9 under its own name with `scale` 1e9 and now reads in
  seconds. `histogram_count` and `histogram_irate` count observations and
  are unchanged. `histogram_mean` and `histogram_sum` divide each output
  group by its own rows' scale. A function whose output pools rows of two
  scales (two recordings or endpoints with different bucket layouts of a
  histogram without a time unit, or a series whose layout changed within
  the range; the row before the range's start counts) is refused with an
  `EvaluationError` naming the two scales, since their buckets cannot be
  added. A label matcher that selects series of one scale, a grouping
  that keeps them apart, or a time range within one bucket layout reads
  them. The gauge-histogram functions do not divide.
- **Breaking:** `HistogramHeatmapResult::bucket_bounds` is `Vec<f64>`, in
  the histogram's unit, where it was `Vec<u64>` in its stored units. In
  JSON it is an array of finite numbers (`[0.001, 0.002, …]`; a whole
  number may be written `1000.0`); no bound is infinite.
- **Breaking:** a selector reads only the name it gives. A query naming a
  Prometheus series by its exporter name no longer reads a series stored
  under a converted name with `__prometheus_name__` (metriken-recorder
  0.12.0 to 0.14.0), and answers as a query naming a metric the source
  does not hold when nothing else holds that name; the stored name still
  reads such a series as stored, in its converted unit. The error for one
  exporter name stored under two names is gone. Recordings of the next
  metriken-recorder release store every series under the exporter's name,
  so the exporter's name reads them.
- **Added:** `MetricsSource::metric_unit(name)`, the `unit` storage key of
  metric `name` (for a Prometheus series, a value of
  `metriken_storage::prometheus_units::UNITS`), for a catalog to format a
  metric by. `Some` only when every column of `name`, in every recording
  and table, carries one and the same unit; `None` when the source does
  not hold `name`, a column has none, or two differ. Answered by
  `ArchiveReader` (a per-table map of units, built once),
  `ParquetReader`, `SegmentedParquetReader`, `UnionMetricsSource` and
  `MemoryStore`, whose ingest records each series' unit from its snapshot
  metadata. The default is `None`, so a `MetricsSource` that wraps another
  must forward `metric_unit`.

### metriken-storage 0.12.0

- **Breaking:** `Labels::matches` takes a label the series does not carry
  as `""`, as Prometheus does: `l=""` matches a series without `l`, as do
  `l=~"a|"` and `l!="a"`, and `l!=""` and `l!~".*"` do not. A label the
  series lacked failed `=` and `=~` and passed `!=` and `!~` whatever the
  operand, so `l!~".*"` selected the series without `l`; nothing now tells
  an absent label from an empty value. This applies to every reader's
  filter (parquet, segmented, memory, an archive's recording labels through
  `LabeledSource`), except a segmented histogram's `__run__` (below), and
  to an overlay's `SourceSelector::Matching`, which now selects a source
  without `k` for `k=""`.
- **Changed:** a `__run__` matcher of any operator selects a segmented
  histogram's runs, decided against each run's number (`"0"` for a
  histogram with one run), as `columns()` decides it: `__run__!="1"` and
  `__run__=~"0|"` read the one run, `__run__=""` reads none. A matcher that
  selects several runs, whose configs differ, reads none and logs a
  warning. Before, a query read only `__run__="<n>"`. The filtered listing
  of a histogram with one run still lists it without `__run__`, so takes
  `__run__` as absent.
- **Docs:** `ColumnRelabel` says a matcher of any operator on a key the
  relabelling supplies must be taken off the segment filter.
- **Changed:** in an archive made by `ArchiveWriter::create_isolated`,
  `SourceRecorder::finalize` deletes only a failed stream's rows after its
  newest segment (every row of a stream with no segment), with dendro's
  `discard_live_rows`, and keeps the segments the stream sealed before it
  failed. The stream's table or occupant stream is no longer removed with
  it. Before, the stream and its table or occupant stream lost every
  segment. When the failed stream is an occupant stream, the table's
  series for occupants first described in the deleted rows read without
  their labels. Requires dendro 0.7.1.

### metriken-query 0.49.0

- **Breaking:** a matcher that matches the empty string selects the series
  that lack the label, through every source: `x{l=""}` selects the series
  of `x` without `l`, `x{l=~"a|"}` those with `l="a"` and those without,
  and `x{l!~".*"}` none. Only a selector with `or` did this before. The
  filtered listings (`counter_labels_matching` and its siblings) follow
  the same rule. Requires metriken-storage 0.12.0.
- **Changed:** a selector with `or` selects the same series, and reads
  with every matcher its branches share, including one that matches `""`.
  Its branch filters include those matchers too, so an archive no longer
  reaches a recording whose labels contradict every branch, and a query
  refused as reading a metric of two kinds across recordings can now
  succeed.

### metriken-recorder 0.14.0

- **Breaking:** requires metriken-storage 0.12.0, whose `WriterConfig`
  `RecorderConfig::writer` holds.
- **Changed:** a source whose rows cannot be staged, or whose streamed frame
  cannot be read or decoded, fails alone (`Event::SourceFailed`) at the next
  commit, as a source whose rows cannot be encoded does; before, the whole
  recording failed. The rows it staged before are committed. An error from
  the archive itself still fails the recording.
- **Changed:** a failed source keeps the segments its failed tables sealed
  before the failure (metriken-storage 0.12.0's change above).

### metriken-storage 0.11.2

- **Added:** `ArchiveWriter::create_isolated`: an archive in which a
  stream whose rows the encoder cannot write into a segment (an error or
  a panic) fails only its own source. An encoder result dendro rejects (a
  segment that does not cover its rows) still stops the writer. Such a
  stream gets no segment, its rows stay in the WAL, and the writer keeps
  running; with `ArchiveWriter::create`, dendro stops its writer thread at
  that seal and every source's later commits and syncs return the error,
  as before. `ArchiveWriter::encode_failures` lists a source's failed
  streams (`EncodeFailure`) once the writer thread has run the seal
  (`SourceRecorder::sync` waits for it); a later seal of the stream that
  succeeds takes it off the list. `SourceRecorder::finalize` in such an
  archive discards each failed stream, with its table or occupant stream,
  before it marks the source complete, so a reader of the finalized
  archive meets no rows it cannot decode. Until then, a reader that
  materializes the live WAL tail fails on those rows. dendro's eviction
  deletes a stream's segments and WAL rows older than a cutoff, so the
  unsealed rows cannot be removed without the segments sealed before
  them: a discarded stream's earlier segments go too. A panic in the
  encoder is caught and recorded like an error when it unwinds. Under
  `panic = "abort"`, or with a panic hook that exits the process, it ends
  the process.
- **Fixed:** `MultiParquetSource::interval` with no files, and
  `SegmentedSource::interval` with no segment present, answer 1.0, as
  `RecordingsSource` and `UnionSource` do with no children. They answered
  `f64::MAX`, which a histogram read turned into a multiply overflow panic
  in debug builds.
- **Fixed:** `LabeledSource::with_interval` ignores a non-finite interval,
  as it ignores one at or below zero.
- **Docs:** `DataSource` states the time order a read returns a series'
  samples in, which metriken-query 0.48.1 checks, and that `interval`
  implementations return a finite, non-negative value.

### metriken-query 0.48.2

- **Fixed:** a histogram read whose interval exceeds `u64::MAX / 2`
  nanoseconds starts at time 0 instead of overflowing, which panicked in
  debug builds. A histogram read across recordings whose coarsest interval
  exceeds `u64::MAX / 3` nanoseconds reads each member to its end instead
  of overflowing.
- **Fixed:** a selector with `or` between label matchers
  (`x{job="a" or job="b"}`, promql-parser syntax) read every series of its
  name: promql-parser 0.8 puts all of its matchers in the branches, and
  the readers did not apply them. It now selects a series that satisfies every
  matcher of at least one branch, with a label the series does not carry
  taken as the empty string (a branch `l=""` selects a series without
  `l`); a series two branches select appears once. This covers counters on
  both rate paths, gauges and the range functions, the histogram functions
  (`histogram_quantile`, `histogram_quantiles`, `histogram_heatmap`,
  `histogram_irate`, `histogram_mean`, `histogram_count`, `histogram_sum`)
  and gauge histograms, `columns`, a selector naming a series by its
  exporter name, and the check for a series two columns of one table hold.
  Over an archive the selector reads only the recordings one of its
  branches can match, so a branch on a recording label keeps that
  recording's cross-cadence timestamps, and the exporter-name lookup is
  made over those recordings. A conflict in a metric that only `or`
  selectors name is reported only for a series a branch selects. `rate`
  and `irate` of such a selector use the per-series path.
- **Fixed:** `selector_filter` refuses a selector with `or`, whose
  branches one filter cannot hold, with a `ParseError`. It returned an
  empty filter, which matches every series.

### metriken-recorder 0.13.1

Requires metriken-storage 0.11.2.

- **Fixed:** a source whose rows the encoder cannot write into a segment
  stops recording, and the others record on. Before, the seal's error
  stopped the archive's writer and the recorder failed the recording
  (`Event::Failed`) for every source. The source's failed tables are
  removed from its recording, their earlier segments included, and the
  recording is finalized with its other tables; its tasks are stopped,
  `Event::SourceFailed` names it and each failed table with the encoder's
  error, and its state is `SourceState::Failed`. A failure found at the
  seal `Recorder::finish` makes, or at the seal that ends a recording at a
  producer change (no new recording is then added), is handled the same
  way. A patch to such a source is an `Error::Source`. A V1 or V2
  snapshot from a local source naming one metric of a sampler twice is
  one such input.
- **Changed:** a caller with several sources now gets
  `Event::SourceFailed` for such a source and the recording continues.
  When no source is `Pending`, `Activating` or `Active`, the recording
  fails (`Event::Failed`, after the `SourceFailed`), and
  `Recorder::finish` returns `Error::Archive`. The check runs again when a
  source is refused, so a refusal that leaves none `Pending`, `Activating`
  or `Active` ends it too; the recordings still open then, of sources
  refused on a reconnect, are finalized first. A refusal alone never fails
  the recording.
- **Known limit:** an error staging one source's pass (decoding a
  streamed frame, or `SourceRecorder::stage` and `stage_streamed`) still
  fails the recording for every source, as does any error from the
  archive itself: a commit, a seal's transaction, retention's eviction,
  a finalize or the final join.

### metriken-storage 0.11.1

- **Added:** `DataSource::duplicated_series`: the label sets of a metric's
  series that more than one column of one kind holds within one parquet
  file or segment, where the footer's null counts show the columns holding
  values in one row, which a read joins into one series. Such columns
  differ only by a storage key: metriken-recorder 0.12.0 and earlier
  stored an exporter label named `unit`, `scale` or another key in
  `STORAGE_KEYS` under that key (#394). Columns that follow one another,
  as a series whose value type or histogram bound changed mid-segment
  does, are not reported; nor are overlapping columns whose values the
  null counts do not prove overlap. The default is empty; the sources in
  this crate forward it, and `Memory::mark_duplicated` records a series a
  snapshot gave twice. The listings are unchanged and show such a series
  once.
- **Changed:** `Memory`'s `upsert_*_sample` methods keep each series in
  time order: a sample at the series' last time replaces that sample,
  counted (`Memory::replaced_samples`), and one before it is dropped and
  counted (`Memory::dropped_samples`, warned once). Before, they appended
  in both cases. `Memory::histogram_last_timestamp` is added.
- **Changed:** in a merge of two or more streams,
  `HistogramStream::merge` and `merge_on_clock` put a stream's row of a
  label set at the time of that stream's previous row of it from another
  index (two columns of one series sharing a time) on a second index of
  those labels, decided before re-stamping, so the merged stream's rows of
  two indices of one label set at one time stay on two indices. Every
  other row of a label set is on one index, as before; the series list
  holds a second entry of those labels, which may have no rows. A single
  stream passes through unchanged, its indices included.

### metriken-query 0.48.1

Requires metriken-storage 0.11.1.

- **Fixed:** a selector matching a series that two columns of one table
  hold (`DataSource::duplicated_series`), or that one snapshot gave a
  `MemoryStore` twice, is an `EvaluationError` naming the metric and the
  label set, in PromQL (both rate paths, gauges, `histogram_quantile`)
  and in `histogram_quantiles`, `histogram_heatmap`, `histogram_irate`,
  `histogram_mean`, `histogram_count`, `histogram_sum` and `columns`, a
  selector with `or` matchers included (checked against every series of
  the name, which is what such a selector reads).
  Before, `rate` or `irate` of such a counter panicked with `attempt to
  subtract with overflow` in a debug build, and a gauge or histogram read
  their samples as one series (#394). An archive recorded through
  metriken-recorder 0.12.0 or earlier from an exporter whose series
  differ only by a label named like a storage key gives this error where
  its queries returned such results; a selector that leaves those series
  out reads as before.
- **Fixed:** `MemoryStore::ingest_snapshot` keeps each series in time
  order, as `Memory`'s upserts now do: a snapshot ingested twice at one
  systemtime replaces the first's values, and one from a wall clock that
  stepped back is dropped until the clock passes the series' last sample,
  its histogram overflow link included. `MemoryStore::dropped_samples` and
  `MemoryStore::replaced_samples` count the two. Without it, the order
  check below refused every query over such a point.
- **Fixed:** a query reading a series whose samples step back in time (a
  sample at or before the one before it) is an `EvaluationError` naming the
  metric and the label set, for every evaluator: `rate` and `irate` on both
  paths, `deriv`, `*_over_time`, a gauge read, and a histogram's deltas.
  This is how two columns of one label set read as one series show
  themselves where the footer check above does not find them (columns that
  share fewer rows than its null counts prove, or that alternate). In a
  histogram stream, rows of two columns of one label set at one time count
  as stepping back, in a read of one segment or of several, of a long
  table, and beside other recordings (the segmented reader's splice and
  `HistogramStream`'s merges put such a row on a second index of the
  labels, and a long table's relabelling keeps a column's second index of
  one label set apart, where each joined them under one index); rows of
  one index at one time, as a pooling of recordings onto one clock gives,
  do not. Alternating histogram columns, whose rows are read in time
  order, are not found. Before, such a read gave a wrong rate, or
  panicked in a debug build.
- **Fixed:** the error for an exporter name stored under two names over
  an archive offered `<name>{source="..."}` whatever the recordings'
  labels were (#395). It now offers a recording label the recordings
  holding the candidates carry, with the value of a recording holding the
  first stored name it gives (`jobs_total{alias="other"}`): the first key,
  in order, that every such recording carries and whose values no two
  candidates' recordings share. Internal labels (`__recording__`) are not
  offered. When no key qualifies, or under `QueryOptions::series_labels`
  (where a recording-label matcher does not choose recordings), no
  recording-label matcher is offered. The `__prometheus_name__` form is
  offered first, as before.

### metriken-recorder 0.13.0

- **Changed (breaking):** an exporter label whose key is a storage key
  (`metriken_storage::STORAGE_KEYS`: `metric`, `metric_type`, `unit`,
  `grouping_power`, `max_value_power`, `overflow`, `overflow_bound`,
  `scale`) is stored as `exported_<key>`, and as
  `exported_exported_<key>` (and so on) when the series also carries
  `exported_<key>`, which keeps its value; this is Prometheus's rule for
  an exposed label that collides with a target label. Such a label was
  dropped by every reader before, so two series that differed only by it
  were one series to a query, and `rate` over them panicked in a debug
  build (#394); they are now two series, each with the label. A series
  with such a label carries `exported_<key>` where it carried no label,
  so a query matching the old label set exactly no longer matches it. An
  exporter label `metric` no longer replaces the series' name. The rule
  applies to counters, gauges, untyped samples, histograms and their
  overflow series, and summaries' quantiles.
- **Fixed:** a sample whose stored name and labels another sample of the
  same scrape already has is dropped, the first value stored kept (a NaN
  or infinite sample, or a histogram without a finite bucket, is not
  stored and does not count) (warned once per
  endpoint, then logged at debug): a line the exporter serves twice, or
  `x{exported_unit="a"}` beside `x{unit="a"}`, which the rename above
  stores as `exported_unit="a"`. Before, both were given one column,
  whose segment failed to seal with "all columns in a record batch must
  have the same length", and the recorder failed the recording.

### metriken-charts 0.1.4

- **Fixed:** `STORAGE_KEYS` (`util/labels.js`) adds `overflow`,
  `overflow_bound` and `scale`, so a listing built from raw column
  metadata no longer shows them as labels, matching metriken-storage
  0.11.0's list.

### metriken-charts 0.1.3

- **Fixed:** zooming, or pinning a legend entry on, a percentile chart that
  holds a +Inf value (metriken-query 0.47 returns +Inf for a quantile past a
  histogram's highest finite bucket) set the y-axis minimum to -Infinity.
  ECharts drew that axis as 0 to 1, so every finite point left the chart.
  The rescale now counts only finite values, and on a chart with an OOB
  band it skips values over `range.max`, which are drawn in the band. This
  also stops finite values above `range.max` from widening the zoomed axis
  below the data.
- **Fixed:** without a range bound on that side, a line or multi-series
  chart, a decimated band, an uncertainty band, or a percentile chart
  without `range.max` given ±Infinity drew its y-axis as 0 to 1 at every
  zoom; with one, it drew the infinity clamped at the bound. Each now draws
  ±Infinity as a gap, and an
  uncertainty band with an infinite end is not drawn at that point. A
  percentile chart with `range.max` draws +Inf in its OOB band, as before.
  A quantile heatmap's color scale and `heatmapTriplesMinMax` skip
  ±Infinity; a +Inf cell takes the top color.
- **Fixed:** tooltips and axis labels print ±Infinity as `+Inf` and `-Inf`,
  not `Infinity s` or `Infinity`, with or without a unit system. A line or
  multi-series tooltip gives an infinite gap's value, and a quantile heatmap
  delta no longer reads `++Inf (+Infinity%)`. NaN prints as before.

### metriken-storage 0.11.0

- **Changed (breaking):** `STORAGE_KEYS` adds `scale` (`SCALE_KEY`): the
  factor a histogram's values were stored multiplied by, written by
  metriken-recorder 0.12.0's Prometheus converter when it is not 1. It is
  not a label: an exporter label named `scale` is no longer a label on any
  series, in recordings made before this release too, and series that
  differed only by it now have the same labels. A reader on 0.10.0 or
  earlier shows it as a label on such a histogram. Sealed segments' names
  indexes are written as version 3 (`MNI3`), which 0.10.0 and earlier do
  not take (they read such a segment's footer instead); version 1 and 2
  indexes are still read, their label sets without `scale`.
- **Added:** `prometheus_units`, the unit tokens a Prometheus metric name
  or OpenMetrics `# UNIT` line is matched against, what each is stored as
  (`normalize`), and the names a series served under a given name can be
  stored under (`fallback_candidates`); `PROMETHEUS_NAME_LABEL`
  (`__prometheus_name__`), the internal label holding the name a renamed
  series was served under; `SamplerReader::holds_labeled`.

### metriken-query 0.48.0

Requires metriken-storage 0.11.0.

- **Added:** a selector whose metric name no series it can reach holds
  reads, when there is one, the series a Prometheus exporter served under
  that name and metriken-recorder 0.12.0 stored under a normalized name
  (`rpc_seconds` stored as `rpc_nanoseconds` with
  `__prometheus_name__="rpc_seconds"`). The series are read as stored, in
  the normalized unit, and the result names them by the stored name. A
  name some reachable series holds is always read as itself, so in an
  archive holding an older recording of an endpoint (exporter names) and a
  newer one (stored names), the exporter's name reads the older one and
  the stored name the newer one. What a selector reaches is decided per
  selector: over an archive, the recordings its scope and recording-label
  matchers leave; over any other source, the whole source. This applies to
  PromQL selectors and to the selectors of `histogram_quantiles`,
  `histogram_heatmap`, `histogram_irate`, `histogram_mean`,
  `histogram_count` and `histogram_sum`, and to `columns`. A query that
  was `MetricNotFound` before can now return series. When series served
  under one name are stored under more than one name in reach (two
  endpoints whose `# UNIT` lines differ), the query is an error naming
  them; over an archive a recording-label matcher selects one, and on any
  source the stored name with `__prometheus_name__="<name>"` does.

### metriken-recorder 0.12.0

Requires metriken-storage 0.11.0.

- **Changed (breaking):** a Prometheus series whose name ends in a unit
  token (after `_bucket`, `_sum`, `_count` or `_total`), or whose metric
  has an OpenMetrics `# UNIT` line (which takes precedence), is stored in
  the normalized unit with the `unit` key set: `seconds`, `milliseconds`,
  `ms`, `msec`, `microseconds`, `us`, `nanoseconds`, `ns` in nanoseconds;
  `bytes`, `kilobytes`, `kb`, `kibibytes`, `kib`, `megabytes`, `mb`,
  `mebibytes`, `mib`, `gigabytes`, `gb`, `gibibytes`, `gib` and `bits`
  (divided by 8) in bytes; `percent` (unit `percentage`), `ratio`,
  `celsius`, `hertz` and `cores` unscaled. The series is stored under its
  name with the token replaced (`rpc_ms_sum` as `rpc_nanoseconds_sum`,
  `rx_bits_total` as `rx_bytes_total`; with a `# UNIT` line and no token,
  the stored token is added when the values are scaled) and, when the name
  changed, carries the exporter's name in the internal label
  `__prometheus_name__`. A histogram's buckets, its `_sum`, its overflow
  bound, a summary's quantiles and its `_sum`, and scalars are multiplied
  by one factor; a `_count` is renamed and not scaled. A `_seconds`
  histogram's buckets are stored as before (×1e9) and its `_sum` is now in
  nanoseconds too. An untyped `_bucket` sample (no `# TYPE` histogram
  line) is kept as served. A histogram's overflow series is
  `<stored name>_overflow` (`rpc_nanoseconds_overflow`), so a query for
  `<exporter name>_overflow` (`rpc_seconds_overflow`) written against
  recordings of 0.11.0 does not find it in new recordings; the
  histogram's `overflow` key names it either way.
- **Changed (breaking):** a histogram whose smallest bound is below 1
  after the unit's factor has its bounds multiplied by a power of 10, as a
  histogram without a unit was before, and that power is now written as
  `scale`; a `_ratio` or `_bits` histogram's bounds below 1 no longer
  truncate to 0.
- **Added:** two exporter names stored under one name (`rpc_seconds` and
  `rpc_ms`, or `rpc_seconds` beside an `rpc_nanoseconds` the exporter
  serves) are each stored, with their whole family (`_bucket`, `_sum`,
  `_count`, `_total`), under their own names, unscaled, from the scrape
  the collision appears in for the life of the converter (warned once per
  endpoint, then logged at debug). A collision that first appears mid-run
  moves the renamed series back to its exporter's name, once. A collided
  `_seconds` histogram is stored in seconds × its generic scale, recorded
  in `scale`, where 0.11.0 stored it ×1e9.
- **Added:** `# UNIT` lines are parsed. A `# HELP` text of a renamed
  metric is kept under the stored name as well as the exporter's.

### metriken-storage 0.10.0

- **Added (breaking):** `HistogramRow` gains `overflow: Option<Overflow>`,
  the series' observations above its highest finite bound at that row
  (`Overflow { count, bound }`, cumulative), so a struct literal of it
  must add the field. The parquet reader fills it when a counting
  histogram column names an overflow counter (`OVERFLOW_KEY`) and holds
  its highest finite bound (`OVERFLOW_BOUND_KEY`, an `f64`; a column
  without both, or whose bound does not parse, has no overflow), and that
  counter has a value with the same labels in the same row; merging,
  re-stamping and rebucketing carry it unchanged.
  `Memory::set_histogram_overflow` names a histogram series' overflow
  counter and bound for one row (its timestamp) in the in-memory source,
  as a recorded row's column does; a row it does not name has none. Two
  rows of one series at the same timestamp share one link, the last set.
- **Changed (breaking):** `STORAGE_KEYS` adds `overflow` and
  `overflow_bound` (`OVERFLOW_KEY`, `OVERFLOW_BOUND_KEY`), so neither is a
  label. A reader on metriken-storage 0.9.0 or earlier shows them as two
  labels on a histogram recorded with them. This applies to every column:
  an exporter label named `overflow` or `overflow_bound` is no longer a
  label on any series, in recordings made before this release too, and
  series that differed only by such a label now have the same labels.
  Sealed segments' names indexes are written as version 2 (`MNI2`), which
  0.9.0 and earlier do not take (they read such a segment's footer
  instead); a version 1 index is still read, its label sets without the
  two keys.

### metriken-query 0.47.0

Requires metriken-storage 0.10.0.

- **Changed (breaking):** `histogram_quantile` and `histogram_quantiles`
  count a histogram's overflow, the observations above its highest finite
  bound, in the population, when the histogram names an overflow series
  (a Prometheus histogram recorded by metriken-recorder 0.11.0). A
  quantile that falls in it is `+Inf`, with the band
  `(highest finite bound, +Inf)`; quantiles below it can move, since the
  population is larger. Histograms without one, every one recorded
  before, read as before. `histogram_count`, `histogram_sum`,
  `histogram_mean`, `histogram_irate` and the heatmap do not count the
  overflow. An older metriken-query reading a recording with an overflow
  returns the quantile over the finite buckets only, which is lower than
  this one's, without an error.
- **Changed (breaking):** in a query result's JSON (`Sample`,
  `MatrixSample`, a scalar `QueryResult`) and a display result's
  (`EnvPoint`'s `min`, `lo`, `median`, `hi`, `max`, `unc_lo` and `unc_hi`,
  and `DisplayResult::Scalar`), a non-finite value, interval or band end
  is the string `"+Inf"`, `"-Inf"` or `"NaN"`, as the Prometheus
  HTTP API writes it, where it was `null`; deserialization reads numbers
  and these strings. Finite values are numbers as before.
- **Added:** `MemoryStore::ingest_snapshot` takes a histogram's overflow
  link and bound from each snapshot's metadata for that row, so the live
  path counts the overflow as a recording does, including when the link
  goes away or the bound changes mid-run.

### metriken-recorder 0.11.0

Requires metriken-storage 0.10.0.

- **Added (breaking):** a Prometheus histogram's observations above its
  highest finite bucket, its `+Inf` bucket less that bucket, are recorded
  as the float counter `<histogram>_overflow` with the histogram's labels,
  and the histogram's column names it (`overflow`) and holds the highest
  finite bound in the buckets' units (`overflow_bound`). metriken-query
  0.47.0 counts it in `histogram_quantile`. A reader that does not know it
  lists one more counter per histogram, and returns the quantile over the
  finite buckets, as before. A scrape that has its own sample of that name
  and labels, a histogram's included, keeps it, and that histogram gets no
  overflow series (warned once per endpoint, then logged at debug). A
  histogram without a `+Inf` bucket gets none either.

### metriken-exposition 0.27.1

- **Fixed:** in a long group, a slot whose metadata sets `id`, and a slot
  with no metadata, got a new occupant key, and had its labels sent again,
  on every `build_stream` after any change to the group's slot metadata. The
  check for an unchanged occupant compared the cached `id` with the slot
  number instead of the metadata's `id`, and expected no labels for a slot
  without metadata, which has `id`. Both now keep their key while their own
  metadata is unchanged.

### metriken-exposition 0.27.0

Requires dendro 0.7.0.

- **Breaking:** takes dendro 0.7 (was 0.6). `FrameProducer::opening`
  returns `dendro::Result`, so a caller that also depends on dendro moves to
  0.7 with it. This crate does not link SQLite.

### metriken-storage 0.9.0

Requires dendro 0.7.0 and metriken-exposition 0.27.0.

- **Breaking:** takes dendro 0.7 (was 0.6) and rusqlite 0.41 (was 0.40),
  which clear RUSTSEC-2026-0459. `DendroCatalog` and `Encoder::for_archive`
  carry dendro types, so a caller that also depends on dendro moves to 0.7
  with it. On wasm32-unknown-unknown SQLite comes from sqlite-wasm-rs 0.5
  (SQLite 3.53.0); see dendro 0.7.0's notes.

### metriken-query 0.46.0

Requires metriken-storage 0.9.0.

- **Breaking:** takes metriken-storage 0.9 (was 0.8), whose types this crate
  re-exports (`Labels`).

### metriken-recorder 0.10.0

Requires dendro 0.7.0, metriken-exposition 0.27.0 and metriken-storage
0.9.0.

- **Breaking:** takes dendro 0.7 (was 0.6), whose `WalRow` and `Frame` this
  crate re-exports, and metriken-storage 0.9.

### metriken-model 0.3.0

- **Added (breaking):** `GroupSchema`, `GroupSnapshot`, `WalGroupRow` and
  `LongOccupant` gain two last fields, `float_counters` and `float_gauges`
  (descriptors in the schema, `Option<f64>` slots in the snapshot and
  rows), for counters and gauges whose values are `f64`. Struct literals
  must add them. `Snapshot::float_counters` and `Snapshot::float_gauges`
  read them as `FloatCounter` and `FloatGauge`; `GroupSnapshot::validate`
  checks their arity; `convert::wal_group_row` copies them; the cost meters
  charge a present float slot as a counter or gauge slot.
- **Changed:** the four structs encode `gauge_histograms`,
  `float_counters` and `float_gauges` up to the last non-empty one,
  writing an empty one before it, and leave out the empty ones after it.
  A value without floats encodes byte for byte as in 0.2.2, so schema
  hashes and existing archives are unchanged and 0.2.2 decoders read it.
  A value with floats is a longer array, which 0.2.2 refuses (a schema or
  row with a length error, a snapshot with no matching variant) rather
  than read the floats as gauge histograms.
  `encode_wal_group_row_with_schema` splices rows of 6 to 9 fields.

### metriken-exposition 0.26.0

Requires metriken-model 0.3.0.

- **Breaking:** the re-exported `GroupSchema` and `GroupSnapshot` gain
  `float_counters` and `float_gauges` fields (metriken-model 0.3.0), so
  struct literals of them must add the fields. `GroupBuilder` makes no
  float members. `EncodedGroup::encode` carries a `GroupSnapshot`'s floats
  into its row; `EncodedLongGroup::encode` writes none, since a
  `LongGroupSnapshot` has no float members.

### metriken-storage 0.8.0

Requires metriken-model 0.3.0 and metriken-exposition 0.26.0.

- **Added (breaking):** float counters and float gauges. A group's
  `float_counters` and `float_gauges` are stored as `Float64` columns whose
  `metric_type` is `counter` or `gauge`, stamped by the writers whatever
  the producer's metadata says. They are written by `ArchiveWriter` from
  snapshots and from a replication stream (`StreamDecoder` carries them),
  replayed from the WAL, and kept in the long layout: a group whose
  members carry an `id` is written long with float members too. A NaN or
  infinite float value is dropped when `ArchiveWriter` builds a segment
  (sealed or materialized from the live tail) and by `Memory`'s float
  upserts, so it reads as absent. `write_table_parquet` writes a `Table`'s
  float values as given.
- **Breaking:** the read types carry integer or `f64` values per series:
  `Counter::values` and `ColumnChunk::values` are `CounterValues` (`Int`
  of `u64` or `Float` of `f64`), `Gauge::values` is `GaugeValues` (`Int`
  of `i64` or `Float`), and `CounterSample::value` is `CounterValue`.
  `CounterStream` gains `float`, set when its samples can be floats.
  `ColumnPosition` gains `float`. Struct literals wrap a `Vec<u64>` or
  `Vec<i64>` with `.into()`. A series stored as integers in some segments
  and floats in others reads as one `Float` series, whose integer values
  above 2^53 are rounded. `CounterSample` no longer implements `Eq`.
- **Breaking:** `table::Values` gains `FloatCounter` and `FloatGauge`, so
  an exhaustive match on it must handle them.
- **Added:** the counter and gauge listings (`*_names`, `*_labels`,
  `SamplerReader::holds_counter` and `holds_gauge`) include float columns;
  `MultiParquetSource::float_counter_columns`, `float_gauge_columns` and
  `BatchColumns::f64s`; `GroupTableBuilder::push_group_row` with
  `GroupRowValues`. A `Float64` column of another `metric_type` is not
  read.
- **Changed:** a segment holding a float column is written as segment
  format 3 (`format::FORMAT_FLOAT`; `format::FORMAT_VERSION`, the newest
  format read, is now 3), which metriken-storage 0.7.0 refuses ("segment
  format 3 is newer than this reader, which reads up to 2");
  without the bump it would drop the column without an error. Segments
  without one stay format 1 or 2. A segment's names index records float
  columns in sets of their own, which a reader lists as counters and
  gauges.
- **Added:** `Memory::upsert_float_counter_sample` and
  `upsert_float_gauge_sample` (feature `ingest`). An integer series a float
  sample is appended to becomes a float series; a NaN or infinite sample
  is dropped.
- **Changed:** `DataSource::counter_scan` of a segmented source scans
  float counter columns as it scans integer ones; a `ScanColumn`'s values
  column is `UInt64` or `Float64`.

### metriken-query 0.45.0

Requires metriken-storage 0.8.0 and metriken-model 0.3.0.

- **Added:** float counters and gauges evaluate as counters and gauges in
  every function that reads them (`rate`, `irate`, a bare selector,
  `avg_over_time`, `idelta`, `deriv`), on the batched rate path and per
  series. Integer counters keep exact `u64` differencing; a float counter
  differences in `f64`, and any decrease, however small, is a reset whose
  increase is the value after it, as for integers. A series stored as
  integers and then as floats rates across the change. Gauge values are
  read as `f64` as before, so a float gauge's fractions are returned as
  stored.
- **Added:** `MemoryStore::ingest_snapshot` ingests a snapshot's
  `float_counters` and `float_gauges` as counters and gauges, dropping a
  NaN or infinite value.
- **Changed:** a process group's sources are compared for conflicts by
  number: an integer reading and a float reading of the same number (a
  recording made before its recorder stored floats and one after) are
  not a conflict; different numbers are.
- **Changed:** adapted to metriken-storage 0.8's read types; integer
  counters and gauges evaluate as before.

### metriken-recorder 0.9.0

Requires metriken-model 0.3.0, metriken-exposition 0.26.0 and
metriken-storage 0.8.0.

- **Changed (breaking):** a Prometheus endpoint's scalars are recorded as
  float counters and float gauges, so a fraction is kept: a gauge of 0.25
  reads 0.25 where it read 0, and a counter in seconds moves by its
  fractions where it moved in whole seconds. This covers typed counters
  and gauges, untyped samples (a name ending in `_total`, `_sum` or
  `_count` is a counter, any other a gauge), a summary's quantiles (gauges)
  and a histogram's `_sum` and `_count` (counters), whole-numbered or not.
  A histogram's buckets are a histogram as before, NaN and infinite
  samples are still dropped, and a counter's values are stored as served.
  A scrape whose samples carry an `id` is still written long. A recording
  of a Prometheus endpoint holds segment format 3, which a reader needs
  metriken-storage 0.8.0 to read; metriken-storage 0.7.0 refuses it.
  Recordings of streamed producers and of the process's registry are
  unchanged.

### metriken 0.11.7

- **Changed:** `ShardedCounterHistogram::add` and `increment` skip their
  own range check once the calling thread's shard is allocated;
  `histogram::AtomicHistogram::add` rejects an out-of-range value there
  with the same error. Recorded values, errors and allocation are
  unchanged. In a micro-benchmark on Zen 1, median recording throughput
  ranged from 0.96x to 1.07x of 0.11.6 depending on loop shape and thread
  placement.

### metriken-charts 0.1.2

- **Fixed:** a histogram or entity heatmap first drawn as a heatmap could
  break shared zoom. Its narrowest zoom was computed from its first cell
  instead of `time_data`, so a drag was widened, up to the full range. At
  the full range, from an unzoomed view the chart moved, the other charts
  did not, and a reset had nothing to undo. From an existing zoom the
  other charts went to the full range.
- **Fixed:** a zoomed y-axis stops at `range`'s minimum, as it stopped at
  its maximum, unless a drawn value sits below it or every value in the
  window does. A zoomed window near 0 could draw below 0. A percentile
  chart's OOB band still extends past the maximum.

### metriken-charts 0.1.1

- **Added:** `PlotBuilder::with_min_y_span`, the narrowest y-axis a line,
  multi-series or percentile chart draws, in the units of its values, at
  the default zoom and when zoomed. Values closer together than the span
  are centred on an axis that wide, inside `range` if the chart has one.
  ECharts otherwise draws a flat 100% on 40-160%. A chart that does not
  set it draws as before. A log axis keeps the usual axis, as does a
  percentile chart with values in its OOB band and a window holding a
  band wider than the span. A change smaller than the span draws small:
  with a span of 0.01, an error rate of 0 with a 0.05% spike fills 5% of
  the plot height.

### metriken-recorder 0.8.1

- **Added:** `EndpointSpec::default_metadata` and
  `EndpointSpec::with_default_metadata`: metadata the caller writes into
  the recording's recorder layer, beneath the probe hook's reply there and
  beneath the producer's and the caller's metadata in the merge, for a
  default the caller ships, such as a KPI template for producers that
  send none. `descriptions` is unioned by metric name, as in the other
  layers. `Recorder::start` refuses the keys it refuses in `metadata`,
  and `source`, `events`, `transport` and `sampling_interval_ms`.

### metriken-recorder 0.7.0

Requires histogram 1.6.5 (was 1.6.4).

- **Changed:** the recorder layer's label for the URL a source was
  recorded from is `endpoint`, not `instance`. Its value is unchanged:
  the URL as parsed, without a user name or password. Outside a query
  scope, a series' own `instance` label (a federated target's, for
  example) is no longer moved to `exported_instance` by the recorder's,
  and a series' own `endpoint` is moved to `exported_endpoint`. A
  handshake's or a probe hook's `endpoint` label does not replace the
  recorder's, and their `instance` label is now kept. A label `endpoint`
  given to `EndpointSpec::with_label` replaces the recorded URL, and a
  label `instance` no longer does. Recordings written by 0.6.0 and 0.6.1
  keep `instance`; nothing reads it as `endpoint`.

### metriken-storage 0.7.0

- **Breaking:** for a series that carries the label, a filter's matchers
  (`Labels::matches`) compare as Prometheus's do. `~pattern` and `!pattern`
  are regular expressions (the `regex` crate) anchored at both ends, where
  each was split on `|` and compared literally, so
  `name=~"/system.slice/.*"` matched nothing. A caller building `!value` or
  `~value` by hand escapes the value as a regex (`regex::escape`). A plain
  value is compared whole after one leading `=` is removed, where a value
  containing `|` was read as alternatives: `=x` matches `x`. A label a
  series does not carry fails `=` and `=~` and passes `!=` and `!~`, where
  Prometheus compares a missing label as `""`. A pattern that does not
  compile matches nothing. Each thread keeps up to 256 compiled patterns,
  and a pattern of literals and `|` is decided without a regex.
- **Added:** `MatchOp`, whose `encode` writes a matcher's filter value. An
  `=` operand starting with `!`, `~` or `=` is written after an `=`, which
  `Labels::matches` strips, so it is no longer read as a negation or a
  regex. `!=` is written as the operand escaped as a regex.

### metriken-query 0.44.0

Requires metriken-storage 0.7.0.

- **Breaking:** `=~` and `!~` in a label matcher are regular expressions
  anchored at both ends, as in Prometheus, where each was a list of literal
  alternatives (#323). `{name=~"/system.slice/.*"}` selects every cgroup
  under `/system.slice`, and `{name!~"/system.slice/.*"}` excludes them; a
  `.` in a pattern matches any character. A series without the label is
  still not matched by `=~` and still kept by `!~`. `=` and `!=` compare
  the whole value whatever characters it holds. `selector_filter` and the
  `*_labels_matching` methods take the same matchers, and matching on a
  recording label (`ArchiveReader`) follows the same rules.
- **Fixed:** the histogram functions read a selector that PromQL parses as
  PromQL does, where they split it on `,` and took each quoted value
  without unescaping it, so `cpu=~"\\d"` and `cpu=~"[0,1]"` matched nothing
  or failed. They refuse an `offset` or `@` on it, as they did on a
  `{__name__="x"}` selector, and a selector with neither a metric name nor
  a `__name__` matcher. A selector PromQL does not parse (a metric name
  holding `/`) is still split by hand; there `=~` is a regex, where it was
  read as `=`, and a pattern that does not compile is an error.
- **Added:** `group_left(labels...)` and `group_right(labels...)` (#290).
  Each series of the many side is paired with the series of the other side
  that shares its match key, under `on(...)` or `ignoring(...)`, and keeps
  its labels, with each listed label taken from the one side or removed
  where the one side does not carry it. A many-side series with no match is
  dropped. Two one-side series with points in the range sharing a key are
  "many-to-many matching not allowed", and two results with one label set
  are "multiple matches for labels"; both are checked over the whole range,
  where Prometheus checks each step, as one-to-one matching already is.
  `rate(task_cpu_usage[1m]) * on(pid) group_left(name) thread_info` joins
  an application's thread names onto per-thread CPU time. Each one-side
  series is read into memory once.
- **Added:** `label_replace(v, dst, replacement, src, regex)` (#290),
  following Prometheus's `label_replace`: where a series' `src` value (`""`
  if it has none) matches `regex`, anchored at both ends, `dst` is set to
  `replacement` with `$1` and `${name}` expanded, or removed if that is
  empty. Values and uncertainty bands pass through unchanged. Two series
  left with one label set are an error ("vector cannot contain metrics with
  the same labelset") when both have points anywhere in the range, where
  Prometheus checks each step. The regex and the `$` expansion are the
  `regex` crate's: `.` does not match a newline, `\d` and `\w` are Unicode
  classes, and `$01` is group 1. An invalid `dst` name or regex is an
  error, and `src` or `dst` naming `__name__` is not supported.

### metriken-recorder 0.8.0

Requires metriken-storage 0.7.0.

- **Breaking:** takes metriken-storage 0.7 (was 0.6), whose `WriterConfig`
  this crate re-exports. A caller that also depends on metriken-storage
  moves to 0.7 with it.


### metriken-charts 0.1.0

- **Added:** the crate. It holds the rezolus viewer's chart modules
  (`assets/charts/`) and `assets/charts.css`, copied from rezolus at
  3ca68c43. ECharts 6.1.0 is bundled; NOTICE and LICENSE-d3 carry its
  notices. `ASSETS` embeds `assets/` as an `include_dir` 0.7 `Dir`, and
  `ASSETS_PATH` is the directory on the build machine. The modules import
  nothing outside `assets/charts/`; a page supplies its data layer, theme
  version and events through `charts/host.js`. 26 of rezolus's node test
  files came with them (`node --test metriken-charts/tests/*.mjs`).
- **Added:** `metriken_charts::plot`, which builds the plot spec a chart
  renders, from the types in rezolus's `dashboard` crate. `Plot::gauge`,
  `Plot::counter`, `Plot::histogram` and `Plot::histogram_latency` return
  a `PlotBuilder`, whose `build(query)` returns the `Plot`. `query`,
  `total_query` and `scope` read a `Plot`, and `queries_mut` and
  `set_scope` are for a page that rewrites queries after building. `Unit`,
  `HistogramView` (the `Plot::histogram` view) and `ChartStyle` (for
  `with_style`) name what the chart modules accept; each is
  `#[non_exhaustive]`, so a value added on the JS side is not a breaking
  change. The spec's JSON is the same as rezolus's at 3ca68c43 for the
  fields `Plot` holds; a plot's width in the page grid and the A/B
  experiment query are not part of `Plot`.

### metriken 0.11.6

- **Changed:** the workspace requires `histogram` 1.6.5 (was 1.6.4). On
  x86_64, 1.6.5 computes the bucket index for its atomic histograms with
  the formula used before 1.6.4, which `AtomicCounterHistogram`,
  `CounterHistogramGroup`, `ShardedCounterHistogram` and
  `ShardedCounterHistogramGroup` record through. On AMD Zen 1 and Zen 2,
  1.6.4 had lowered single-thread recording into one shared
  `AtomicCounterHistogram` to 0.88x to 0.97x of 1.6.3; the formula 1.6.5
  uses measured 1.02x to 1.15x of 1.6.4 on those hosts. Other targets, and
  `histogram::Histogram`, are unchanged from 1.6.4. histogram's CHANGELOG
  has the measurements for six hosts.

### metriken 0.11.5

- **Changed:** requires `histogram` 1.6.4 (was 1.4.1). 1.6.2 inlines the
  recording path into callers in other crates: measured with 1.6.1 plus the
  same `#[inline]` attributes on that path, from a downstream crate without
  LTO, a per-thread sharded histogram (the layout of
  `ShardedCounterHistogram`) recorded 1.37x faster on one thread and 1.41x
  on eight. 1.6.4 computes the bucket index with fewer operations and uses
  the bucket slice's bounds check as the range check. Measured against 1.6.3
  on a Ryzen 7 7840HS, from a downstream crate without LTO and with
  `codegen-units = 1`, median of 5 interleaved 2-second runs, threads
  pinned one per core, values drawn from 50,000..150,000, per-thread
  throughput with 1.6.4 divided by 1.6.3:

  | Recording into | 1 thread | 8 threads |
  | --- | --- | --- |
  | `ShardedCounterHistogram` | 1.11x | 1.12x |
  | `ShardedCounterHistogramGroup` (4 entries) | 1.22x | 1.23x |
  | one `AtomicCounterHistogram` shared by all threads | 1.03x | 0.95x |

  A bare `histogram::AtomicHistogram` per thread gained 1.06x in the same
  runs. With values drawn log-uniformly from 1 to 2^40 the sharded types
  gained 1.02x to 1.05x, and the shared `AtomicCounterHistogram` at 8
  threads ran at 0.58x (63 to 37 million values/s per thread; 1.6.3's five
  runs were 45 to 65). With values from 50,000..150,000 both versions
  record 37 to 39 million values/s per thread in that case. In a second set
  of runs with 2 or 4 threads sharing one histogram, 1.6.4 ran at 0.81x to
  0.87x on either value range. We think the shorter index computation puts
  each thread's locked adds closer together, so the threads contend more on
  the shared buckets; added work between increments supported this on the
  wide range and not on the narrow one, so the cause is not confirmed. A
  histogram written from several threads on a hot path should use
  `ShardedCounterHistogram`.
- **Added:** `ShardedCounterHistogram` and `ShardedCounterHistogramGroup`, the
  histogram counterparts to `ShardedCounterGroup`. Each thread records into
  its own shard, and reads merge the shards. A shard's buckets are allocated
  on the first in-range write to it and kept. They are exposed as
  `Value::Histogram` and `Value::HistogramGroup`, which metriken-exposition
  reads with no change. `ShardedCounterHistogramGroup` implements
  `SlotMetadata`.
- **Changed:** `ShardedCounterGroup` holds 256 shards, up from 64, each
  padded to the target's cache line size instead of 64 bytes: 128 on x86_64,
  aarch64 and powerpc64; 32, 16 or 256 on the architectures whose lines are
  that size; 64 otherwise (the values crossbeam-utils' `CachePadded` uses).
  A group of up to 16 counters takes 32 KiB where the padding is 128 bytes
  (4 KiB for up to 8 counters in 0.11.4), and a group of up to 8 takes 16
  KiB where it is 64 bytes. `value()` and `load()` sum 256 shards. On an
  Apple M4 (128-byte lines) two threads writing adjacent shards packed at 64
  bytes shared a line and ran at 0.71x the per-thread rate of 128-byte
  padding, 0.53x at eight threads (5 unpinned runs on a loaded machine, so
  indicative only); on a Ryzen 7 7840HS (64-byte lines) the two paddings
  were within 0.3% at 1, 2 and 8 threads.
- **Changed:** `AtomicCounterHistogram::increment` and `ShardedCounterGroup`'s
  recording path are inlined into callers in other crates. Measured from a
  downstream crate without LTO on a Ryzen 7 7840HS, one thread, median of 5
  interleaved runs: `AtomicCounterHistogram::increment` 425 to 511 million
  values/s, `ShardedCounterGroup::increment` 611 to 636 million/s.
- **Fixed:** a thread that records without calling `set_thread_shard` takes a
  shard from a pool on its first write and returns it when it exits. Threads
  alive at the same time get distinct shards while no more than 256 of them
  have held one at once; a thread that starts while all 256 are leased shares
  a shard for its whole life. Pooled shards are numbered down from 255, away
  from the low ids callers usually pass to `set_thread_shard`. The shard was
  the address of a thread-local modulo the shard count. Measured on Linux
  with glibc 2.41, that address was the same modulo 4096 in every thread, so
  64 threads all wrote one shard; on macOS the addresses were equal modulo
  16, which left 4 of 64 shards in use.

### metriken-core 0.3.5

Requires histogram 1.6.4 (was 1.4.1).

### metriken-model 0.2.2

Requires histogram 1.6.4 (was 1.4.1).

- **Changed:** a snapshot fails to decode as a whole if any histogram in it
  has a config that `histogram::Config::new` rejects, derived config fields
  that differ from what `Config::new` computes, or a bucket count that does
  not match its config. `histogram`'s `Deserialize` validates since 1.6.0.
  With 1.4.1 such a snapshot decoded; `Snapshot::histograms` dropped a
  histogram whose config `Config::new` rejects or whose bucket count is
  wrong, and rebuilt one whose only fault was a derived field. Builds that
  already resolved `histogram` 1.6 behaved this way. Histograms written by `histogram` 0.8.2 through 0.11.3, whose `max`
  differs from the current encoding, decode (histogram 1.6.3).

### metriken-exposition 0.25.2

Requires histogram 1.6.4 (was 1.4.1).

### metriken-storage 0.6.1

Requires histogram 1.6.4 (was 1.4.1).

- **Changed:** `MsgpackToArchive` (feature `convert`) fails on a raw
  recording holding a snapshot with an invalid histogram, which
  `metriken_model::Snapshot` no longer decodes with histogram 1.6 (see
  metriken-model 0.2.2). With histogram 1.4.1 such a snapshot decoded, and
  `Snapshot::histograms` dropped or rebuilt the histogram.
- **Fixed:** `UnionSource::try_new` accepts a metric name present in several
  children when their series of it carry different label sets, and a read
  of that name returns every such child's series. Before, any name in two
  children was `UnionError::NonDisjoint`, so a metric family read in two
  acquisition groups of one sampler, each over its own population and told
  apart by a label, could not be queried. `NonDisjoint` now means one label
  set of a name is in more than one child, or a child holding the name lists
  no label sets for it. `UnionSource::new` is unchanged: the first child's
  series of a name present in several.

### metriken-query 0.43.1

Requires histogram 1.6.4 (was 1.4.1).
Requires metriken-storage 0.6.1.

- **Fixed:** an archive query naming a metric that two group tables of one
  sampler hold under different labels returns both tables' series instead of
  failing with "present in more than one acquisition-group table" (through
  metriken-storage 0.6.1).
- **Changed:** a query whose tables include tables of two samplers holding one
  metric name reads every table's series of it when their labels differ, which
  they do in recordings that carry the `sampler` label on every series (current
  rezolus agents). Before, any such query was refused as ambiguous, including
  `sum by (sampler) (rezolus_bpf_run_count)` and any query reading two BPF
  samplers' tables. A name read from samplers of materially different cadence
  is evaluated at the slower sampler's rows, as a query combining two such
  samplers' metrics already is.
  `sum(gpu_utilization)` on a host running both `gpu_nvidia` and
  `gpu_amd_smi` now sums both vendors' series; `by (vendor)` keeps them apart.
  One series (the same labels) in two tables is still refused. The errors say
  the clash is a series with the same labels; they still list metric names.

### metriken-recorder 0.6.1

Requires histogram 1.6.4 (was 1.4.1).

### metriken-recorder 0.6.0

Requires metriken-storage 0.6.0, metriken-model 0.2.1 and dendro 0.6.1.

- **Changed:** a recording's labels and metadata are written as its
  identity layers (metriken-storage `layers`), each write through
  `layers::append` and dendro's `SourceWriter::set_identity`:
  - the recorder layer: at the add, `instance` (an endpoint's URL, as
    parsed, without a user name or password) as a label, `transport` (`stream`, `prometheus`, `local`),
    `sampling_interval_ms`, and the probe hook's labels and metadata; one
    entry per producer epoch, the opening one with no `from_ts` and each
    restart's from its first row, the newest restart's with the hook's
    reply about its process; a scrape's HELP text as `descriptions`, each
    entry holding the names not described yet; a late hook reply's
    metadata. The hook's labels and metadata now sit
    below the handshake's, where they were above;
  - the producer layer: a stream handshake's labels and metadata, or a
    local source's `SourceIdentity` metadata, at the add and for each
    restart's own handshake, without dendro's keys (`events`, `encoder`,
    `writer_sessions`). A producer identity (`metriken.producer.*`
    handshake keys, or `SourceIdentity::producer`) is written as
    `producer_name`, `version`, `build` and the `host` label; the
    stream's own `metriken.` keys are not stored;
  - the user layer: an endpoint's labels and metadata, a local source's
    labels, and each `Recorder::patch_metadata`. A value set to `""`
    removes the key from the recording, where it was stored as `""`.

  A caller's `events` is stored as given, outside the layers, as before. A
  handshake's or a local source's `instance` label and `transport` and
  `sampling_interval_ms` metadata are left out of its entry, so they do not
  replace the recorder's; a local source's own `sampling_interval_ms`, which
  was kept before, gives way to the recorder's tick. A restart's producer
  entry can change the recording's labels mid-recording (a new handshake's
  `source`, say), as can a late hook reply's `producer_name` or a
  caller's patch, and the identical-labels warning is checked then as at
  the add.
- **Changed:** the recorder writes no `source` of its own: no name
  inferred from the URL, no `local` default, and not the probe hook's
  `source`. A `source` label the caller or the producer gives is kept in
  its layer. The recorder writes no `source` metadata key, which it wrote
  beside the label before; a recording has one only when the caller's or
  the producer's metadata sets it, so metriken-query's
  `MetricsSource::source()` returns `""` otherwise. `Event::Active`'s
  `name` is the `source` label the caller, the producer or the hook gave,
  else the name inferred from an endpoint's URL, else, for a local source,
  `source <id>`, where it was `local`.
- **Changed:** new recordings carry no flat `producer_epoch` or
  `producer_epochs`; their epochs are the recorder layer's entries, which
  metriken-storage's `epoch_spans` reads. `Event::Restarted`'s `version`
  is the new process's, from the probe hook or else its handshake.
- **Changed:** a caller's label or metadata key under `metriken.`, and
  dendro's `encoder` and `writer_sessions`, are refused, at start
  (`StartError::Reserved`) and by `patch_metadata` (`Error::Reserved`), as
  `producer_epoch` and `producer_epochs` are.
- **Added:** a streamed source that reconnects to a different producer (a
  handshake naming another producer identity, else another `source` label)
  gets a new recording. The old producer's restarts that have a row are
  written without the probe hook's reply (the new producer is on the
  port), and its recording is finalized at its last row. A new source is
  added for the endpoint, anchored and timed by the new handshake, with
  the caller's labels, metadata and patches written again, and the probe
  hook is asked about the new producer on the following ticks; the new
  recording carries no label from the hook, and a label it gives arrives
  as `LabelsNotApplied` (a `producer_name` in the reply still adds
  `__producer__` when neither the producer's handshake nor the caller
  sets `producer_name` or `__producer__`; a handshake that names its
  producer only by its `source` label sets neither).
  `Event::ProducerChanged { source, from, to, name }` reports it. A
  handshake that names no producer does not split, and leaves the producer
  on record; a reconnect while no handshake has named a producer does not
  split either. While the recorder stops, a producer change does not
  split: the last rows go into the old recording, as a restart when the
  epoch differs. `Committed`'s `passes_total` and
  `first_ts`, and the `SourceSummary`, count the endpoint across its
  recordings. A recording is not evicted by `retain` after it is finalized. Two
  recordings of one endpoint carry identical labels when no producer name,
  or the same one, is on record (a producer named only by its `source`
  label, which the caller's `source` outranks); readers tell them apart by
  `__recording__`.
- **Changed:** an endpoint URL's user name and password are left out of
  the recorder's own log lines and of `SourceSummary::endpoint`, as #328
  leaves them out of the `instance` label. Messages from detection and
  subscription still name the URL as given.
- **Added:** the probe hook's `enrich` is called for a scraped endpoint
  too, with no epoch: at the start beside the streamed endpoints, and on
  late activation before the endpoint is added (it enters `Activating`, as
  a streamed one does, and is added on the tick after its `enrich`
  returns, one interval later than before, even with `NoProbe`). Its reply is written into the recorder layer; a
  `Retry` or a timeout is asked again on later ticks, and a reply that
  arrives then is a further recorder entry. `Probe::enrich`'s doc covers
  scraped endpoints. A run that ends with a reply still owed, and one whose
  retries ran out, say the recording keeps the labels and metadata it was
  added with.
- **Changed:** the identical-labels warning keeps the set of endpoints
  recording under each label set, so a producer change on one of two
  endpoints sharing labels keeps the warning for the other, and a
  restart, a late hook reply or a caller's patch that changes an
  endpoint's labels moves it, and warns when its new labels equal another
  recording's. Two recordings warned about at the add that both move to
  one new label set are warned about again when the second moves. `finish`
  returns the cause `Event::Failed` reports.
- **Changed:** a recording whose merged layers name a producer (its
  identity, the probe hook's `producer_name`, or a caller's) carries the
  `__producer__` label (metriken-storage's layer merge). A hook reply or
  epoch entry that names it after the recording was added adds the label
  then, so the label set changes mid-recording, as a restart's producer
  entry can change it.
- **Added:** `SourceIdentity::producer` and `with_producer`,
  `RegistrySource::with_producer`, and `ProducerIdentity` re-exported.
- **Removed:** `restart::metadata_patch`, `restart::Restart` and
  `restart::FETCH_ATTEMPTS` (the `restart` module is private).
  `Probe::merge` is no longer called: in each layer the fold takes a key's
  newest value, the higher layer winning, and merges `descriptions` key by
  key.

### metriken-model 0.2.1

- **Added:** `identity::ProducerIdentity` (re-exported at the crate root),
  a producer's name, version, build and hostname, and the metadata keys a
  producer declares it under in its handshake or snapshot:
  `metriken.producer.name`, `metriken.producer.version`,
  `metriken.producer.build` and `metriken.producer.host` (the constants
  `PRODUCER_NAME`, `PRODUCER_VERSION`, `PRODUCER_BUILD`, `PRODUCER_HOST`).
  `to_metadata` writes the name, and each other key that is set and not
  empty; `from_metadata` reads them back, and gives `None` without a name.

### metriken-exposition 0.25.1

Requires metriken-model 0.2.1.

- **Added:** `producer_identity!()`, the calling crate's
  `ProducerIdentity`: `CARGO_PKG_NAME` and `CARGO_PKG_VERSION` where the
  macro expands, and the machine's hostname. A producer adds
  `identity.to_metadata()` to the metadata it passes to
  `FrameProducer::new` or `for_source`, or to a snapshot's metadata.
  Nothing adds it by default. `hostname()` reads the hostname as the OS
  reports it, which may be fully qualified; new dependency `hostname` 0.4
  on unix and windows targets. `ProducerIdentity` is re-exported at the
  crate root.

### metriken-storage 0.6.0

Requires metriken-model 0.2.1. A minor version because metriken-storage
0.5.4 and earlier do not read the names index below, and `HistogramRow` has
a new public field.

- **Changed:** `HistogramRow` has a public field `resumes`: a row whose
  change from the series' previous row is no reading, which only sets the
  counts and time the next change is taken from. A reader of one source's
  rows sets it false; metriken-query's process-group combine marks the row
  before each change it takes from another source's rows, and
  `histogram_irate` gives no point at such a row. A struct literal of
  `HistogramRow` must set it.
- **Added:** `labeled::Precedence`, which value a key gets when a series
  and its recording both carry it: `Recording` (the default and the only
  behaviour before), where the series' own value moves to
  `exported_<key>`, or `Series`, where the series keeps its own value and
  the recording's is not added. `LabeledSource::with_precedence` sets it.
  `LabeledSource::marking` sets `Series` and a label on every series
  (metriken-query uses `__recording__`), which is then the only key
  `recording_label_keys` reports, so operators pair a recording's series
  by it. Under `Series` a filter's matchers on the added keys and the
  mark's are decided on each relabelled series. `add_labels_with`,
  `translate_filter_with` and `keeps_with` are the free functions with a
  precedence.
- **Added:** `overlay`, an open-time label overlay: entries, each a
  selector (a source's uuid, or matchers on its stored labels) and labels to
  set or, with `""`, remove, applied in order where the catalog reports a
  source's labels and never written to the archive.
  `ArchiveReader::open_read_groups_overlaid` and
  `open_read_groups_from_bytes_overlaid` open with one, and
  `LabelOverlay::catalog` wraps a `Catalog` for `from_catalog`; read groups,
  `__recording__`, query routing and listings see the overlaid labels.
  `LabelOverlay::new` refuses an entry that sets or removes `__name__`,
  `__run__`, `__occupant__`, `__uid__`, `__recording__`, an `exported_` key
  or a `metriken.` key.
- **Added:** `ArchiveReader::counter_labels_matching`,
  `gauge_labels_matching`, `histogram_labels_matching` and
  `gauge_histogram_labels_matching`: the label sets of a metric that a
  filter (a selector's matchers, as `Labels::matches` reads them) selects,
  as a query's selector selects them. A recording whose labels no series of
  it can carry under the filter is not read.
- **Added:** `layers`, a source's identity in three layers (recorder,
  producer, user) stored in its dendro metadata under
  `metriken.layer.recorder`, `metriken.layer.producer` and
  `metriken.layer.user`. Each layer is a list of entries (`Entry`: `id`,
  `seq`, `ts`, `by`, `from_ts`, `epoch`, `labels`, `metadata`,
  `unset_labels`, `unset_metadata`) and a cache of their fold.
  `layers::append` writes them: it appends an entry, assigns its `seq`, and
  rewrites the layers' caches, the source's labels (the layers merged
  recorder, producer, user, the last winning) and the metadata keys the
  layers set, removing one they no longer set. It edits the two maps and
  does no I/O, and builds without `write`.
  - A source without layers is first given the layers
    `Layers::derive_legacy` reads from it: its labels as one user entry; its
    metadata, other than `writer_sessions`, `encoder`, `events`, the flat
    epoch keys and `metriken.` keys, in an at-open recorder entry; the
    `producer_name` the caller's `LegacyEvidence` names, in an entry of its
    own, over the at-open entry; and each epoch as a recorder entry, read
    as `epoch_spans` reads the flat keys, in list order. Derived ids are
    built from the source's uuid, the layer, the epoch and its `from_ts`.
  - A label or layered metadata key changed outside `append` since its last
    write is appended as a user entry by `external`, a removal as the key
    set to `""`, by the next `append` that appends an entry. It wins over
    later producer and recorder values of the key until a user entry
    unsets it. A label under `metriken.` written outside `append`, or
    carried by a legacy source, is dropped.
  - A user entry removes a lower layer's key by setting it to `""`, a
    metadata key written outside `append` included; a key whose merged
    value is empty is left out. In the producer and recorder layers an
    empty value removes the key from that layer only. Unsetting a key
    removes it from the entry's layer.
  - A producer entry with the same contents as the one that wins the fold
    appends nothing, as does one with the same contents as the producer
    entry appended last when appending it would change neither the fold
    nor the fold of its epoch's entries. An entry that writes a
    `metriken.` label or metadata key, a flat epoch key, or
    `writer_sessions`, `encoder` or `events` is refused. `descriptions` is
    merged key by key, and a `descriptions` value written outside `append`
    whose keys all hold their merged values is not recorded as a change.
    Fields this build does not know are kept.
- **Changed:** `process::epoch_spans` reads a source's epochs from its
  recorder layer's entries that carry an `epoch`; a damaged user or producer
  layer does not affect it. A source without a recorder layer is read from
  `producer_epochs` and `producer_epoch` as before, as is one whose
  recorder layer does not parse. A legacy source gains a
  recorder layer at its first `append` to any layer, derived from those
  keys.
- **Added:** `layers::PRODUCER_LABEL`, `__producer__`: the merged layers
  give a source this label from its merged `producer_name` (the producer's
  declared name, else the recorder layer's), unless a layer sets the label
  itself; a user entry setting it to `""` removes it. A source whose
  stored labels lack it (written before this) gains it at its next
  `append`. Internal by the `__` rule: listings and legends hide it, and
  default binary matching and `without` drop it.
- **Changed:** `ArchiveReader` finds twin recordings (which get
  `__recording__`) on the labels a query matches on, leaving out internal
  labels other than `__recording__`. Two recordings that differ only in
  `__producer__`, as an endpoint's recordings before and after a producer
  change do, are twins, so `without` and binary operators keep them apart.
  Recordings that differ only in another internal label (a caller's
  `__x`) are twins too, where `without` merged them.
- **Changed:** `MultiParquetSource` (the parquet multi-source path) applies
  the archive's clash rule on every read and listing path, `column_map`
  included: a series that carries a key its file's injected labels add
  keeps its own value under `exported_<key>`, and a matcher on
  `exported_<key>` is decided on the relabelled series. Before, the
  injected value overwrote the series' own, a debug build panicked, and
  `column_map` carried no injected labels.
- **Added:** `labeled::relabel_stream`, a histogram stream relabelled
  under the clash rule, for a source that injects labels.
- **Added:** `SourceRecorder::set_identity(labels, metadata)` (feature
  `write`), dendro 0.6.1's `SourceWriter::set_identity` for a recording
  source. Requires dendro 0.6.1.
- **Changed:** a `descriptions` change made outside `append` is recorded
  in its `external` entry as the names it adds or gives another value,
  where it was the whole value; a later producer or recorder value of
  another name is no longer hidden under it.
- **Added:** `layers::forbidden_metadata`, whether an entry may not carry
  a metadata key, for a writer filtering input it did not choose.
- **Added:** `layers::identity_keys` and the constants `PRODUCER_NAME`,
  `VERSION`, `BUILD` and `HOST`: a producer identity as producer-layer
  keys. `derive_legacy` derives a producer entry from a legacy source's
  `metriken.producer.*` metadata.
- **Changed:** a sealed segment's caller index (dendro's
  `segment_indexes`) is a names index (`MNI1`): the metric names its footer
  holds by kind, and its `sampling_interval_ms`, `metriken.format` and
  `metriken.layout`, msgpack with named fields compressed with zstd. The
  writer stores it at each seal, and the parquet and `.rez` conversions with
  each segment they insert; a segment whose `sampling_interval_ms` is not a
  non-negative integer, or whose footer repeats one of those three keys,
  gets none.
  `ArchiveReader` takes a table's names, and its first segment's interval,
  from these indexes, so opening an archive whose segments all carry one
  fetches no sealed segment. A segment with a names fingerprint (`MNS1`,
  written by 0.5.4 and earlier) is read as before. A later segment with no
  index is fetched when another segment of its table has a names index or
  fingerprint (dendro's compaction drops a merged segment's index), so a
  compacted table costs a
  fetch per merged segment at open. A table with no index on any segment
  (copied with a projection, or compacted so that every segment was
  merged) still lists only its first segment's names and its live tail's.
  An index that does not decode, of an `MNI` version this reader does not
  know, or that decompresses past 4 MiB is fetched. A segment whose bytes
  are damaged now fails the first query that reads it rather than the
  open, when its index lets the open skip it. A reader before this one does not
  read `MNI1` and takes each table's names from its first segment and live
  tail only, so it neither lists nor returns data for a metric that first
  appears in a later segment of an archive written by this one.
- **Changed:** a names index (`MNI1`) holds, after its names frame, a
  second zstd frame with the segment's columns: each column's metric name
  and labels as its footer lists them, and each histogram's config. The
  open decodes only the names frame. For a recording complete at open,
  `ArchiveReader`'s label listings (`counter_labels` and the others) take
  a table's label sets from these frames, relabelled through its occupant
  stream for a long table, without building the table's reader, so without
  fetching its sealed segments; such a table is listed even when its
  reader would fail to build on a damaged segment. A table lists through
  its reader as before when its recording was not complete at open (still
  being written, or stopped before it was finalized), when it is long and
  has a live tail, or when a segment's columns are not known (an index
  without the frame, a segment the open did not fetch, a frame that does
  not decode or decompresses past 64 MiB). A complete recording evicted or
  compacted after the open lists as it was at the open until a query
  builds the table's reader. On a 9.6-hour archive, listing every metric's
  label sets went from about 5.1 s to 0.34 s.

### metriken-query 0.43.0

Requires metriken-storage 0.6.0. A minor version because metriken-query's
public API uses metriken-storage types.

- **Changed:** a query over a process group reports conflicts (S4): where
  two of its sources hold a row of one series at one time, with one
  acquisition window for a counter or gauge, and different values, the
  result's `notices` (range, instant and display queries) hold one
  `Notice::Conflict` per series and pair of sources, with the first time
  and the count. The rows compared are those the query reads, which
  include rows before its range (a range function's window,
  a selector's staleness window, a histogram's previous rows), so a notice
  can name a time no point uses. Gauge histograms are not compared.
  Detection always runs; there is no option to turn it off.
  - The batched `rate`/`irate` scan of a group compares rows as it reads
    them and holds a row until no unread segment starts before it: at most
    a chunk (up to eight segments) of each member. Where an unread segment
    has no timestamp statistics, the scan does not know where the rest
    starts, and a row is held until every other source's member has read
    past its time, ended or starts after it.
  - Other paths (sources with several producer epochs, scopes, `deriv`,
    `idelta`, offsets, instant queries, gauges) keep the counter and gauge
    rows they read, 40 bytes each per read of the metric, from the first
    row of any other source of the group on, until the query ends. A 24 h,
    1 s group of two copies with 768 series read once this way keeps about
    5 GB.
  - On a group of two 40-minute sources overlapping by 20 minutes, 64
    counter and 64 gauge series at 1 s, a 1 h query at a 15 s step,
    `rate(cpu_cycles[1m])` took 5.4 to 5.5 ms against 4.8 to 5.0 ms
    without detection, and `g` 5.9 to 6.0 ms against 4.1 to 4.2 ms
    (medians of 21 runs, two rounds, on a loaded machine).
- **Changed:** where two sources of a process group have equal spacing,
  the one with the earlier first row now answers (Q16), before the lowest
  uuid. At a conflict the value is the earlier-starting source's, and where
  the two sources' rows interleave without conflicting, the rows used can
  differ from before, so a result over them can change.
- **Breaking:** every `QueryResult` and `DisplayResult` variant has a
  field `notices: Vec<Notice>`, what the caller should be told about the
  result, absent from the JSON when empty; `notices()` and `notices_mut()`
  read and extend it, and the display form and an instant query carry the
  result's notices. `Notice::Conflict` (two sources of one process group
  holding a row of one series at one time with different values, S4) is
  the first kind. It is non-exhaustive:
  outside metriken-query build one with `Notice::conflict` and match it
  with `..`. A notice of a kind this version does not know deserializes as
  `Notice::Unknown`. A pattern matching a result variant needs `..`, and a
  construction sets `notices`.
- **Changed:** a histogram over a process group (`histogram_count`,
  `histogram_quantiles` and the others, `by` aggregation and strides
  included) combines the group's sources per span (S9). Each member's
  per-row deltas are taken per series where its own rows cover them and
  the pair is not inside a run of a member ranked above it (finer, then
  the lowest uuid). Members are offered coarsest first and a pair
  overlapping one already taken is not taken, so a coarse pair straddling
  a finer run's edge is taken; a pair set aside for lying inside a finer
  run is taken at the end where nothing taken overlaps it. The deltas
  taken are summed into one cumulative stream. A junction between two
  members loses less than one interval of the coarser one, and with three
  or more up to two intervals of a member. Members are read three coarsest
  intervals past the read's end; where a read starts or ends can still
  move a junction near it with three or more members or with holes within
  a member. Before, a group's histogram read the one source covering the
  most of the range, leaving the others' spans out. Where a finer run sits
  inside a coarse one, the group can count less than the coarse source
  alone. Members of different bucket configurations still read one source.
  The group's histogram interval is its coarsest member's.
- **Added:** `QueryOptions::series_labels` and
  `QueryOptions::with_series_labels`, the template evaluation rule for a
  producer's or the registry's template: an `ArchiveReader` query matches a
  key that a series and its recording both carry against the series' own
  value and leaves the recording's value off the series; a key only the
  recording carries is matched against the recording's value. A matcher on
  a recording label then leaves out no recording, so the scope chooses the
  recordings. The recording's keys are then not what tells recordings
  apart: where the scope (else the archive) holds more than one read
  group, every series carries `__recording__`, numbered over the reader's
  read groups (the catalog index of each group's first source, or its
  position when readers joined by `flatten` share catalog indices), and
  operators pair series by it; with one read group no series carries it,
  a twin's own included, and a source and its copies are one read group.
  Without a scope, a query that selected one recording by a label matcher
  reads every recording: it is refused where a metric is a different kind
  in two of them (the refusal names the scope) and gets no single
  recording's cross-cadence timestamps. Any source other than an
  `ArchiveReader` refuses a query that sets it, as it refuses a scope, and
  an instant query (`query`, which takes no options) cannot set it.
- **Added:** `Scope` and `QueryOptions::with_scope`: the sources a query
  reads, each named by uuid (a source and its copies) or by position among
  the reader's `ArchiveReader::sources`, with an optional span. An
  `ArchiveReader` query reads only the named sources' tables, within each
  process group unions only the named sources, and reads a source's rows
  within its span; a query referencing a metric that only unnamed sources
  hold gives an empty result. A source read over a span follows the
  process-group rules even alone: its points end one interval after its
  last row in the span, and a gap of more than twice its median row
  spacing has no points (S5), where an unscoped read interpolates across
  it. A source named by two entries is refused
  (`QueryError::Unsupported`), and so is a query carrying a scope on any
  source other than an `ArchiveReader`.
- **Added:** `MetricsSource::counter_labels_matching` and its gauge,
  histogram and gauge histogram siblings, and `label_values_matching`: a
  metric's label sets, or one key's values, among the series a filter
  selects. The default filters the full listing; `ArchiveReader` leaves out
  the recordings the filter cannot match without reading them.
  `selector_filter` builds the filter from one vector selector
  (`{source="a"}`, `metric{cpu=~"0|1"}`). metriken-storage's `Labels`, the
  filter type and what the `*_labeled` builders take, is re-exported.
- **Changed:** `ParquetBuilder::file_labeled` and the other labelled
  builders: a series whose own labels carry an injected key keeps its own
  value under `exported_<key>`, where the injected value overwrote it. A
  selector on an injected key now resolves in `columns()`, where it found
  no column.

### metriken-query 0.42.2

Requires metriken-storage 0.5.4. With 0.5.3, `UnionMetricsSource` lists
no sample timestamps and `ArchiveReader`'s list fills every table's
segment cache.

- **Added:** `MetricsSource::sample_timestamps` for `ArchiveReader`
  (feature `archive`), which had the trait's empty default. It lists the
  instants at which the first source with rows, or a copy of it (same
  uuid, same read group), holds a row in any of its tables, ascending,
  each instant once, WAL tail included. Tables of different
  cadence contribute the union of their rows. Other sources are not
  listed, even one in the same read group: a second recorder of one agent
  samples on its own schedule. A reader of several read groups lists the
  group of its first source with rows; open each with
  `ArchiveReader::open_read_groups` for its list. Built from each table's `row_timestamps`, which the reader keeps:
  on a 9.6 h, 49-table recording the first call took 6.6 s and a second
  3.4 ms.
- **Added:** `MetricsSource::sample_timestamps` for `UnionMetricsSource`,
  which had the trait's empty default: the union of the children's,
  ascending, each instant once.

### metriken-storage 0.5.4

- **Added:** `DataSource::sample_timestamps` for `UnionSource`, which had
  the trait's empty default: the union of the children's, ascending, each
  instant once.
- **Changed:** `SegmentedSource`'s `DataSource::sample_timestamps` no
  longer adds the segments it opens to the segment cache; a segment
  already cached is read from it. Each table's cache is charged against
  the whole pool budget, so reading the timestamps of all 49 tables of a
  9.6 h recording peaked at 2.25 GB resident with a 512 MiB pool when the
  scan filled the caches, and peaks at 0.37 GB with pools of 16 and
  512 MiB. The cost: `eval_timestamps_for` reads timestamps through this
  method and no longer leaves the tables it read cached, so the query
  that follows fetches their segments.

### metriken-storage 0.5.3

- **Added:** `ArchiveReader::open_read_groups(path, pool)` and
  `open_read_groups_from_bytes(bytes, pool)` (feature `archive`): a dendro
  archive opened as one `ArchiveReader` per read group, the sources a query
  reads as one recording (a source and its copies, and sources that share a
  producer epoch and overlap in it by a row of each; a group splits where
  its sources carry different values of a label), where `from_catalog`
  gives one per source. Each entry is the group's labels and a reader whose
  `sources()` are the group's sources (`catalog_index`, `uuid`) for a tool
  that edits them, whose `metadata()` is the group's, and whose series
  carry the group's labels. Entries are in order of each group's first
  source within one open. Only a dendro archive opens: a standalone parquet
  file, a v3 `.rez` (SQLite without dendro's stamp) and a v1/v2 tar `.rez`
  are refused by their first bytes, with a message naming `rezolus
  recording upgrade` and `to_dendro::convert_path`. Builds for
  `wasm32-unknown-unknown`.
- **Added:** `ArchiveReader::flatten_read_groups(LabeledRecordings)`
  (feature `archive`), the grouping the opens apply: readers of one source
  joined into one per read group, found as `ArchiveReader::read_groups`
  finds them over the same sources joined. A reader of several sources, or
  of none, is kept as it is.
- **Added:** `process::merge_metadata(&[&BTreeMap<String, String>])` and
  `process::EVENTS` (feature `archive`): a read group's metadata from its
  sources', the rule rezolus applied in its own reader, except that a lone
  parseable payload wins over an earlier one that does not parse. `events`
  is the union of the sources' events, each `id` once (the first source's
  copy), an event without an id once per distinct event, sorted by
  `timestamp` then `id`; a payload that is not a JSON object is skipped,
  and a single payload is kept as written. Every other key is the first
  source's that holds it.
- **Changed:** `file_id` (which file is at a path) is a crate-root module
  under feature `archive`; `rez::file_id` re-exports it.

### metriken-storage 0.5.2

- **Added:** `rez::to_dendro::convert_v3_into(db: &RezDb, out: &mut
  ArchiveMut) -> Result<Converted, to_dendro::Error>` (features `rez` and
  `write`), beside `convert_tar_into`: a v3 `.rez` into an archive the
  caller made. With `RezDb::open_bytes` and `ArchiveMut::create_in_memory`
  it converts with no filesystem and no threads, and runs on
  `wasm32-unknown-unknown`. On an error, what was written before it stays
  in `out`. `convert_v3_to_dendro` and `to_dendro::convert_path`'s v3 arm
  call it; what they write is unchanged. `convert_path` refuses an existing
  output before it reads a v3 input, as it does the other inputs.

### metriken-query 0.42.1

- **Fixed:** `MetricsSource`'s default `all_names`, `total_series_count`,
  `all_label_keys` and `label_values_by_key` include gauge histograms,
  which were queryable and listed by `gauge_histogram_names` but missing
  from these. Every reader here uses the defaults except
  `ParquetReader::total_series_count`, which already counted them.

### metriken-recorder 0.5.1

- **Fixed:** a streamed producer whose probe hook reply (`Probe::enrich`)
  did not arrive within the timeout before its recording was added is asked
  again on later ticks, one ask at a time, up to 5 more times, retry `k`
  bounded by the timeout times `2^k` (at most 60 s); no tick waits on one.
  The metadata of a reply that arrives is written into the recording,
  never over the caller's keys, `source`, `sampling_interval_ms` or
  `producer_epoch`. Its labels are not applied, since a recording's labels
  are fixed when it is added; a warning names them and says to give them
  as the endpoint's labels, and `Event::LabelsNotApplied { source, labels }`
  carries them. A run that ends with a reply still owed warns that the
  recording keeps its handshake's labels and metadata, and a retry about a
  producer that has since restarted is dropped. Before, one ask was
  made, and a reply slowed by load (two recorders reading one agent) left
  the recording without the hook's metadata.

### metriken-storage 0.5.1

- **Added:** converters from the legacy recording formats to `.dendro`,
  so an edit of an old recording can start from an archive.
  `to_dendro::ParquetToArchive` (feature `write`; `label`, `metadata`,
  `writer_config`, `convert_file_path`, and `convert_into` over a `File`
  or `Bytes` into a caller's `ArchiveMut`, which may be
  `ArchiveMut::create_in_memory`) converts a standalone parquet
  recording, combined files included, into one source.
  `rez::to_dendro::convert_tar_to_dendro` and `convert_tar_into`
  (features `rez` and `write`) convert a v1 or v2 tar `.rez`, a source
  per recording with its manifest labels, metadata, clock anchor (else its
  first row), clock offsets and `complete` flag; a tar cut short converts
  what its reader reads. Both return `to_dendro::Written` (sources,
  tables, segments, rows, clock offsets), and every function here errs
  with `to_dendro::Error` (`Box<dyn Error + Send + Sync>`).
  `to_dendro::convert_path(input, output)` picks the converter by content
  (parquet, v3 `.rez`, tar `.rez`; a dendro archive is refused as one
  already) and returns `to_dendro::ConvertedFrom`, which carries what the
  converter wrote. Its errors name the input. Every path form writes to a
  staging path beside the output, refuses to publish an archive whose
  `-wal` still holds frames, and hard-links it into place (or, where
  hard links are not supported, copies it into a file created with
  `create_new`), so a file at the output is never removed or replaced;
  the staging files are removed however the conversion ends, a panic
  included, and errors name the output, not the staging path.
- Tables are re-encoded column for column (labels, per-metric and
  table-level windows, `timestamp`, `duration`, `:wall_offset`) and split
  at the `WriterConfig` seal caps: `max_rows`, and `max_bytes` metered as
  the input's average encoded bytes per row, so a run of rows denser than
  the average overshoots it in proportion. The recorder's writer meters
  resident bytes instead, which bounds a live segment. A copy has nothing
  resident to bound, and each segment carries its own footer (about 3.8
  MB at 5000 columns, about 3 MB of it the arrow schema), so cutting where
  the writer would made wide recordings 10 to 48 times larger. The
  recordings rezolus publishes with its viewer convert to one segment
  each (two for the 17.6 MB one).
- Rows are decoded in batches sized from the schema to about 1 MiB: 8
  bytes a column, and a histogram column all its buckets,
  `((max_value_power - grouping_power + 1) << grouping_power) * 8`
  bytes, since they decode whether or not they hold counts; a list column
  without that configuration is read a row at a time. Rows are encoded into the open
  segment as they are read, and each segment is inserted when it is
  sealed. Peak RSS: 54 MB for 900 rows of two 262,144-bucket histograms
  (a 73 KB file, which 1024-row batches took to 10.4 GB), and 1.46 to
  1.62 GB (two runs) for the 17.6 MB recording of 5028 columns (4.79 GB
  before).
- Counting histograms are written as `counter_histogram`. A parquet
  file's `duration` is also written as the table-level window pair when
  it has none, which keeps the bands the parquet reader derives from it.
  Every parquet segment declares `sampling_interval_ms`: the file's, or
  1000 when it has none, which is what `ParquetReader` takes then. A tar
  table's segments declare the interval the tar's reader reads it at (the
  first segment's declared one, else the median gap of its first rows); a
  tar table of fewer than two rows declares none, and both readers take
  1 s for it. A parquet file's key-value metadata (without `ARROW:schema`
  and `metriken.format`) and a tar recording's metadata are the source's
  metadata, and `version` is also written as `producer_version`.
- The output has no WAL rows. An output that exists, or beside which a
  `-wal`, `-shm` or `-journal` file exists, is refused; on an error the
  archive and its sidecars are removed, and the `ArchiveMut` forms leave
  what they wrote in the caller's archive. A tar table with no rows is not
  written, so its names are not listed; a long segment in a tar is
  refused. Nothing spawns a thread, and the crate still checks for wasm32
  with `rez` and `write`.
- **Changed:** `ArchiveReader` over a catalog takes the interval a table's
  first segment declares as `sampling_interval_ms` over the one it
  measures from the rows, as it already did for segments held in memory.
  Segments the writer seals declare none, so archives written by
  metriken read as before. On a recording with dropped or jittered rows
  the measured interval is off the nominal one (0.994 s, 1.003 s, 1.004 s
  and 1.013 s against 1 s on six of the recordings rezolus publishes with
  its viewer), which moved gauge staleness and instant `irate` for a
  converted parquet file. Answers that differed from `ParquetReader` on
  those six, before and after: 6 and 0 of 238; 648 and 340 of 9132 (two
  recordings); 656 and 340 of 9132; 495 and 229 of 18181; 820 and 260 of
  19479. What remains is the readers' differences below.
- Differences between `ParquetReader` and `ArchiveReader` over the same
  file, which a converted parquet file shows too: columns sharing one
  label set (a producer that dropped a distinguishing label) read as one
  series, not one each, and once the table is split into segments, which
  column that series reads can change at a segment boundary; a metric name
  holding `/` fails with a different error; `rate` at a range's first
  points differs by up to 2.4e-8 relative; and other values by up to
  4.0e-15 relative (summation order).

### metriken-query 0.42.0

- **Changed:** a query over an archive reads each process group (copies of
  one source, a recording and a hindsight dump of it, two recorders of one
  agent; `ArchiveReader::read_groups`) as one recording, so a process counts
  once, except across a bridge (a continuous recording beside separate
  recordings of attempts), which is a recording of its own and still counts
  twice beside them until its pieces join their attempts:
  `sum(rate(cpu_cycles[1m]))` over a source and its copy equals the
  source alone, where it was twice that, and the group's series carry one
  label set, without `__recording__`. Each source of a group, and each
  producer epoch of a source, is evaluated alone up to the per-series
  function (`rate`, `irate`, a gauge read, `avg_over_time`, `idelta`,
  `deriv`), as one recording is, and the results are combined per series:
  at each point the finest source whose rows cover the function's whole
  window answers (ties to the lowest uuid, then catalog order); else the
  finest holding rows there; and where no source holds rows (a gap longer
  than twice the larger of the median spacings before and after it), there
  is no point. No
  value is a difference between rows of two sources, and no increase is
  taken across an epoch's `from_ts`, so a restart is never read as a spike
  (`rate` across one read 83 million per second on a fixture whose counter
  restarted at half its last value; it now reads the true 1000/s).
  Aggregation and binary operators run on the combined series. Rules S1 to
  S9 of `docs/journal/2026-10-19-recording-identity-and-views.md`.
- Cost: `rate` and `irate` on the grid over process groups are computed in
  one batched scan of every recording the query reaches, each group's members
  combined point by point as the scan reads (a point is held until every
  member has passed it and the rows nine past it decide its coverage; a
  member whose recording ends inside the range is finished when its scan
  ends, and in a display aggregation a member series silent for ten times
  the larger of its spacing and the step is ended as one recording's is
  when no unread segment holds a row of it (otherwise it holds its unit
  until it returns; see below), so neither holds the group's points to the
  end), and aggregated or reduced
  for display as the scan reads, as one recording is.
  A member clipped to a producer epoch, raw placement, explicit evaluation
  timestamps, gauges and the per-series rate path read each member alone.
  Measured on the 9.6 h recording with a copy of itself (one uuid), medians
  of three interleaved rounds. A display query of `sum(irate(cpu_usage[5s]))`
  over 9.6 h at a 1 s step, read in one batched scan end to end, takes 32 ms
  against 59 ms with each member read alone and combined after (#306), and
  peaks at 157 MB RSS against 473 MB (one source: 13 ms, 80 MB). On this
  recording a cgroup series that falls silent for ten spacings returns, so
  grouped display queries of `cgroup_cpu_usage` ended the batched read after
  about 9 ms and were evaluated without the flush (before the change below);
  the figures below include that. Against the same archive read twice by
  0.41.0: a display query of
  `sum(irate(cgroup_cpu_usage[5s]))` over 9.6 h at a 1 s step 86 ms against
  56 ms (peak RSS 295 MB against 191 MB; one source 30 ms and 125 MB),
  `rate(cgroup_cpu_usage[1m])` over 1 h at 1 s 13.8 ms against 11.9 ms,
  `sum(irate(cgroup_cpu_usage[5s]))` over 1 h 10.0 ms against 5.8 ms, and
  `sum(rate(cgroup_cpu_usage[1m]))` over 9.6 h at 60 s 39 ms against 33 ms.
  With the copy holding only the first hour, or hours 3 to 4 (a dump's
  shape), the cgroup display query takes 49 to 50 ms and 231 to 239 MB. A
  group of 8000 series in two members: `sum(rate(w[10s]))` 318 to 349 ms
  against 415 to 458 ms read per member. Single-source archives take the
  path they took before (30.9 against 33.2 ms for the 9.6 h cgroup display
  query, 6.05 against 6.28 ms for the 1 h `rate`, spreads overlapping).
  `metriken-storage/tests/union_memory.rs` pins the release, through the
  hidden `fixtures::take_union_held_peak` (`fixtures` feature): with a
  member that ends at a quarter of the range, or whose series fall silent
  there, the stages hold about 340 points per group series at most, against
  about 3000 when the member is waited on to the end.
- Cost: a grouped display read (`sum`, `avg`, `min`, `max` or `count` of
  `rate`/`irate`, reduced for display as the scan reads) no longer gives up
  when a series it ended as silent comes back, which sent the query to the
  path without the flush. A series silent for ten times the larger of its
  spacing and the step is ended only when no unread segment of the scan
  holds a row of it (`scan::ChunkReader::later_rows`, answered from the
  scan's plan and the segment footers' null counts, since a wide table
  keeps a stopped series' column with every cell null). One that can still
  come back stays open and holds back only its own group's flush (over a
  process group, its unit's), because the per-series path interpolates its
  points across the silence to the sample it comes back with, so its
  group's aggregates there are not final until that sample is read. Answers
  are unchanged: on 200 random churn fixtures (243,200 answers, 2046 display
  reads that the flush gave up on before) all but 76 are byte-identical, and
  those 76 differ by at most 3.2e-16 relative (summation order). On the
  9.6 h recording, alone and with a copy, five display queries of
  `cgroup_cpu_usage` (the three below, `sum by (name) (rate(...[1m]))` and
  `count by (name) (irate(...[5s]))`) at full resolution, and the three
  below at a 500-point budget, are identical apart from 98 values that
  differ by at most 3.2e-16 relative, and the batched read gives up on
  none of them. On that recording 10 of 106 `cgroup_cpu_usage` series fall
  silent and come back, 52 times, for 100 s to 8415 s. Display queries over
  9.6 h at a 1 s step, medians of three interleaved rounds against the same
  build without this change (two runs of that build differed by up to 7%):
  `sum by (name) (irate(cgroup_cpu_usage[5s]))` 93 ms against 59 ms, peak
  RSS 379 MB against 86 MB; `sum by (state) (...)` 44 against 36 ms, 151
  against 73 MB; `sum(irate(cgroup_cpu_usage[5s]))` 41 against 35 ms, 110
  against 69 MB. With a copy of the recording (one process group): 165
  against 117 ms and 591 against 231 MB, 110 against 93 ms and 280 against
  212 MB, 106 against 91 ms and 247 against 227 MB. A scan that does not
  say (`LaterRows::Unknown`) keeps the old rule.
- Histogram functions over a group read one of its sources alone, until
  they are combined per source: the one covering the most of the query's
  range, ties to the finest. They count a process once and leave the other
  sources' spans out.
- A recording that does not hold the metric a function reads (a filtered
  copy, another host) adds no series to it, beside a group as beside a
  single source; series come in catalog order.
- Archives whose sources form no group of more than one member, each of
  one producer epoch, answer as before (a differential harness,
  `metriken-storage/tests/answers_dump.rs`): byte for byte on six fixtures
  and one long-table recording, and on a wide-table recording and a 9.6 h
  recording identical apart from last-place differences in summed bands,
  which two runs of 0.41.0 also show. A source holding several producer
  epochs is now read per epoch, which changes its answers only across each
  restart.
- **Added:** gauge histograms (`docs/journal/2026-10-21-gauge-histogram.md`).
  `histogram_quantile`, `histogram_quantiles`/`histogram_percentiles`,
  `histogram_count`, `histogram_sum`, `histogram_mean` (with `by`,
  `without` and `sum by (..)`) and `histogram_heatmap` read a gauge
  histogram as a gauge is read: a point per step at `start + k·step`, from
  each series' latest row within the step or its row interval, summed
  bucket by bucket across series (rebucketed to the coarsest
  configuration), and never a difference between rows. An empty state
  counts 0 and has no quantile or mean. `histogram_irate`, the strided
  forms, and `rate`, `irate` or a bare selector given a gauge histogram
  return `QueryError::Unsupported` naming the metric as a gauge histogram
  and the functions that read it; a name held as both kinds is refused.
  `MetricsSource` gains `gauge_histogram_names` and `gauge_histogram_labels`
  (defaulted to empty; `label_values` includes them), implemented by every
  reader here, and `MemoryStore` gains `insert_gauge_histogram_series`,
  with `ingest_snapshot` storing a snapshot's `gauge_histograms` as gauge
  histograms. Within a process group (and across recordings), each
  source's rows are held for that source's own interval and a series
  several sources hold is one series, answered by the latest of its rows
  still held, so a source and its copy count once.
- **Changed:** takes metriken-model 0.2 (`gauge_histograms` fields on the
  snapshot types `MemoryStore::ingest_snapshot` takes). Parquet files and
  archives written by earlier releases, whose counting histograms say
  `metric_type = histogram`, read as before.

### metriken-recorder 0.5.0

- **Changed:** takes metriken-storage 0.5, whose `WriterConfig` it
  re-exports.
- **Changed:** takes metriken-model 0.2 and metriken-exposition 0.25, whose
  snapshot and WAL row types gained `gauge_histograms` fields.

### metriken-core 0.3.4

- **Added:** `Value::GaugeHistogram`, a histogram whose buckets are current
  state rather than counts since start. `Value` is `#[non_exhaustive]`, so a
  consumer built before the variant reaches its wildcard arm and skips the
  metric instead of exposing it as a counting histogram
  (`docs/journal/2026-10-21-gauge-histogram.md`).

### metriken 0.11.4

- **Added:** `GaugeHistogram`: `set` and `set_with_window` replace every
  bucket, there is no `increment`, and it reports
  `Value::GaugeHistogram`. For distributions of state (free extents per
  size, queue lengths across queues), which readers must not difference.
- **Deprecated:** the counting histograms are renamed for their kind,
  beside `GaugeHistogram`: `AtomicHistogram` is `AtomicCounterHistogram`,
  `RwLockHistogram` is `RwLockCounterHistogram`, `HistogramGroup` is
  `CounterHistogramGroup`. The old names stay as `#[deprecated]` type
  aliases, so existing code builds with a warning. `metriken_core::Value`
  keeps `Histogram` and `HistogramGroup` for the counting kind.

### metriken-model 0.2.0

- **Breaking:** a gauge histogram's kind is on the wire. `GroupSchema`,
  `GroupSnapshot`, `WalGroupRow`, `LongOccupant`, `SnapshotV1` and
  `SnapshotV2` gain a last field, `gauge_histograms`, and `WalValue` a last
  variant, `GaugeHistogram`. A struct literal of these types needs the new
  field. Each field is left out of the encoding when empty, so a row,
  schema or snapshot without a gauge histogram encodes (and a schema
  hashes) exactly as in 0.1.x and 0.1.x decoders read it; one with a gauge
  histogram is one element longer, which 0.1.x decoders refuse
  (rmp-serde's `LengthMismatch`, or no variant of the untagged `Snapshot`
  matching) instead of reading the state as counts.
  `Snapshot::histograms` returns the counting histograms only;
  `Snapshot::gauge_histograms` returns the others.
  This break is deliberate: recording is mostly local, so a producer and
  its recorder are upgraded together. An older recorder (metriken-recorder
  0.4.0, and `rezolus record` and hindsight, which record through it)
  connected to a producer that emits a gauge histogram ends the whole
  recording on the first frame holding one: `StreamDecoder::decode` refuses
  the row, and the recorder fails, aborting every endpoint's task and
  dropping the archive. Reconnecting does not help. Upgrade producers and
  recorders together.
- **Added:** `METRIC_TYPE` (`"metric_type"`), `COUNTER_HISTOGRAM`
  (`"counter_histogram"`), `GAUGE_HISTOGRAM` (`"gauge_histogram"`),
  `LEGACY_HISTOGRAM` (`"histogram"`, the counting kind's string before
  this release), and `is_counter_histogram` (either spelling) and
  `is_gauge_histogram`.

### metriken-exposition 0.25.0

- **Breaking:** takes metriken-model 0.2, whose snapshot types it
  re-exports (new `gauge_histograms` fields).
- **Added:** gauge histograms. `Snapshotter` writes a `GaugeHistogram` to
  the snapshot's `gauge_histograms` list and `GroupBuilder` to the group's
  `gauge_histograms` slots (the schema's `gauge_histograms` descriptors), so
  a consumer built on metriken-model 0.1 refuses the snapshot, frame or row
  rather than reading the state as counts; producers without gauge
  histograms send what they sent before.
  `prometheus_text` writes one as the series Prometheus stores for an
  OpenMetrics `gaugehistogram`, each a `gauge` family: `<name>_bucket{le}`,
  `<name>_gcount` and `<name>_gsum` (with `percentiles`, a `gauge` family
  `<name>{quantile}` in place of the buckets). The 0.0.4 text format has no
  gauge histogram type, and a scrape fails on an unknown `# TYPE`.

### metriken-storage 0.5.0

- **Added:** `scan::LaterRows` (non-exhaustive) and
  `scan::ChunkReader::later_rows` (by default `LaterRows::Unknown`):
  whether a scan's unread segments can hold a row of a series. The
  segmented scan answers from its plan and the footers' null counts, and
  `scan::interleave` from the scan holding the series.
- **Changed:** `ColumnPosition` has a field `holds_values`: false when the
  segment footer's statistics say every cell of the column is null.
- **Added:** `scan::interleave`, several counter scans read as one in time
  order, their series concatenated (what `RecordingsSource` joins its
  recordings' scans with).
- **Changed:** `scan::ScanChunk` has a field `ended`: the series of the
  scans `interleave` joined that have ended since the last chunk (empty for
  a single scan).

- **Changed:** `ArchiveReader::series_labels` labels each source with its
  read group's labels (`read_groups`), so the sources of one process group
  carry one label set and `__recording__` tells apart only read groups whose
  label sets are equal (two processes recorded with the same labels), with
  the catalog index of the group's first source. `counter_labels`,
  `gauge_labels` and `histogram_labels` list a group's series once.
- **Added:** `scan::CounterScan::into_parts`, the matched series and the
  chunk reader, for a caller that wraps the reader.
- **Added:** `ArchiveReader::read_groups`, `read_group_of` and
  `source_position`, and `process::{read_groups, ReadGroup}`: what a query
  reads as one recording, a process group or the part of one whose sources
  agree on every label. A key some sources carry takes the carried value; a
  key carried with two values splits the group by value (a source lacking
  it takes its uuid group's value when that is one value).

- **Added:** process groups. `ArchiveReader::process_groups()` groups an
  archive's sources by producer process, by the rules of
  `docs/journal/2026-10-19-recording-identity-and-views.md`. Sources that
  share a uuid (dendro copies, hindsight dumps of one buffer) are taken as
  one uuid group. A bridge, a uuid group that overlaps two others which do
  not overlap each other, is set aside: an armed group bridges groups of its
  own `arm`, an unarmed one (shared context) bridges armed groups, and a
  group carrying two arms none. The remaining uuid groups join where they
  share a producer epoch and the intersection of their spans in it holds a
  row of each, closed transitively; groups that share no epoch overlap by
  span, from the first row of any member to the last. Each
  `producer_epochs` entry covers its source from its `from_ts` to the next
  entry's, in `from_ts` order. The result names sources by their position
  in `ArchiveReader::sources()`, which gives each one's labels, catalog
  index, uuid, span and epoch spans, says which joins connected each group,
  and carries notices: copies whose `host` differs, two sources of one
  epoch whose spans intersect without a row of each, and pairs whose rows
  could not be read (a pair is known to share no row when either source is
  known to have none in the intersection). The pure rules are
  `process::form`, over `SourceInfo`.
  metriken-query 0.42.0 reads each process group once.
- **Added:** `Catalog::sources_with_uuids`, defaulting to `sources` with no
  uuid; `DendroCatalog` reads the uuid in the same query. A `Catalog`
  wrapper that forwards `sources` and not this method loses the uuids, so
  its copies are not grouped.
- **Added:** `SamplerReader::has_row_in(lo, hi)`, `Some(found)` or `None`
  when it cannot tell (a failed read, a segment gone since open, WAL rows
  sealed or evicted since open). It answers from the catalog's segment
  spans listed at open, reading a segment's timestamp column only when that
  segment starts before the range and ends after it.
- Cost: `process::form` visits only the pairs of uuid groups whose spans
  intersect, plus up to (uuid groups × pairs of one epoch without a shared
  row) for the bridge search those pairs need, and keeps memory linear in
  the uuid groups plus those pairs (1000 sources: 4 ms for a fleet of one
  span and distinct epochs, 14 ms for one epoch recorded 1000 times; 3000
  sources: 32 ms and 120 ms; peak RSS 14 MB for all of them,
  `tests/group_cost.rs` `form_scale`). The worst case is many sources of one
  epoch that intersect pairwise and share no row: nested spans with rows only
  at their ends take 42 ms at 200 sources, 332 ms at 400 and 2.94 s at 800
  with a row check that reads nothing (425 M checks at 800),
  with a notice per pair (`form_nested_apart`). Opening the 9.6 h
  single-source archive is unchanged (median 11.8 to 12.4 ms before, 12.0 to
  12.1 ms after, three sets of 11 opens each), and grouping 64 sources that
  share one epoch takes 0.25 to 0.6 ms beside an open of 335 ms or more.
- **Added:** gauge histograms. A histogram column whose field metadata has
  `metric_type = gauge_histogram` is listed by
  `DataSource::gauge_histogram_names` and read by `gauge_histogram_stream`
  (with `gauge_histogram_labels` and `gauge_histogram_interval`), and never
  by the histogram methods, so a caller that differences histogram rows does
  not see one. The new methods default to empty and `None`; every source in
  the crate forwards them, and `CompositionCatalog::gauge_histograms` names
  a lazy child's. `ArchiveReader` gains `gauge_histogram_names`,
  `gauge_histogram_labels` and `SamplerReader::holds_gauge_histogram`;
  `Memory` gains `push_gauge_histogram_series` and, with `ingest`,
  `upsert_gauge_histogram_sample`. `DataSource::gauge_histogram_parts`
  gives a read as parts of one row interval each, defaulting to one part;
  `MultiParquetSource` gives each file's parts under its injected labels.
  `StreamDecoder::decode` keeps a group row's gauge histogram slots. A long
  table has no gauge histogram columns: a long row carrying gauge
  histograms, or a group written long that gains one, is written without
  their values, with a warning once per group.
- **Breaking:** `.rez` writing is removed; reading every `.rez` (v1/v2
  tar, v3 SQLite, live or finalized) is unchanged, as is `rez::to_dendro`.
  Recordings are written as dendro archives, which hold gauge histograms
  (a `.rez` cannot). Removed: the
  modules `rez::rez_v3_writer` (`RezArchive`, `RecordingWriter`,
  `StreamRecorderV3`, `CHECKPOINT_INTERVAL`), `rez::rez_stream` (the tar
  stream writer), `rez::rez_v3_rewrite` (`copy_recordings_into` and the
  `combine`/`filter`/`upgrade`/report rewrites), `rez::parquet_ingest` and
  `rez::seal_policy` (use `dendro::seal::SealPolicy::default()` or
  `metriken_storage::WriterConfig::default().seal`, whose defaults are the
  same: 8 MiB, 900 rows, 300 s); from `rez::rez`, `RezRecorder`, `write_archive`,
  `write_archive_bytes`, `append_tar_entry`, `RecordingData`,
  `RecordingSegments`, `RezArchive`, `read_archive`, `Entry`,
  `PushEntries`, `entries_approx_bytes`, `group_by_sampler`, `dedup_key`,
  `build_labels`, the `recorder_tests_support`
  fixtures, and the re-exports of the segment writer (`TableBuilder`,
  `GroupTableBuilder`, `Cell`, `CellValue`, `cells_approx_bytes`, the cost
  constants, `wal_group_row_approx_bytes`, `group_approx_bytes`,
  `write_table_parquet`, `segment_writer_props`, `table_to_batch`; use
  `builder`, `table` and `wal`); `rez::wal::wal_value`; from
  `rez::rez_sqlite::RezDb`, `create`, `create_in_memory`, `serialize`,
  `remove_archive`, `checkpoint_passive`, `transaction` (and `RezTx`),
  `insert_recording`, `insert_segment`, `insert_wal_rows`,
  `insert_wal_rows_batch` (and `TickBatch`), `prune_wal`, `evict_before`
  (and `Evicted`), `evict_caller_rows_before`, `incremental_vacuum`,
  `vacuum_into`, `mark_complete`, `update_recording_metadata`,
  `update_recording_labels` and `commits`; `rez_sqlite::PAGE_SIZE` (now
  private, test-only); `table::cadence_hint`; and the
  `test-support` feature. `RezDb::open` and `open_bytes` set only the
  reader's page cache (the writer's `synchronous` and
  `wal_autocheckpoint` are gone). `rez::wire` (the row wire,
  `AgentRow`/`AgentRows`, `encode_group`/`encode_snapshot`) stays: it is
  the stream path's, not a `.rez` writer.
- **Added:** segment format 2. A segment holding a gauge histogram column is
  written with `metriken.format = 2`, which metriken-storage 0.4.0 refuses
  (earlier releases refuse any archive dendro 0.6 writes when opening it,
  on its schema version): opening such an archive with 0.4.0 fails with
  "probing table fs/ext4: segment format 2 is newer than this reader, which
  reads up to 1". Segments without one are still format 1.
  `format::FORMAT_VERSION` is now 2 and means the newest format this crate
  reads; a writer stamps `format::stamped_for(props, &schema)` (or
  `stamped_if_newer`), not `FORMAT_VERSION`. `format::format_of` gives a
  schema's format. A live WAL tail holding a gauge histogram is refused by
  0.4.0 too, through metriken-model 0.2's longer rows; the published
  releases' answers are in `docs/journal/2026-10-21-gauge-histogram.md`.
- **Breaking:** a column's histogram kind comes from the list its value
  arrived in: `CellValue::GaugeHistogram` (V1/V2 snapshots'
  `gauge_histograms`, `WalValue::GaugeHistogram` cells) and
  `GroupTableBuilder::push_row_with_gauge_histograms` (a group's
  `gauge_histograms` slots) write a `gauge_histogram` column; the counting
  lists write `counter_histogram`, replacing any `metric_type` the
  producer's metadata carried. A group holding a gauge histogram is written
  wide.
- **Changed:** new archive segments name the counting histogram
  `metric_type = counter_histogram` (was `histogram`); `.rez` segments, all
  written before, say `histogram`. Readers take
  `histogram`, `counter_histogram` and an absent `metric_type` as counting
  (`metriken_model::is_counter_histogram`), so every archive and file
  written before reads as it did; 0.4.0 also reads a new `counter_histogram`
  column as counting, since it classifies list columns by Arrow type. A list
  column whose `metric_type` names another kind (the sparse layout's
  `sparse_histogram` halves, which were read as garbage buckets, or a kind
  from a later release) is no longer read.
- **Breaking:** metriken writes no standalone parquet. `convert` is
  `MsgpackToArchive`, which writes a raw msgpack recording into a new
  `.dendro` archive (one source; `label`, `metadata`, `writer_config`,
  `convert_file_path`, `convert_reader`) through `ArchiveWriter`, and the
  `convert` feature now turns on `write`. `MsgpackToParquet`,
  `ParquetOptions`, `ParquetCompression`, `ParquetHistogramType` (with the
  sparse layout), `ParquetSchema` and `ParquetWriter` are removed. A
  standalone parquet file is opened by readers that do not check
  `metriken.format` (pyarrow, DuckDB, scripts), which nothing stops reading
  a new column kind as one they know. Older metriken readers refuse an
  archive: every reader before metriken-storage 0.4.0 (metriken-storage
  0.1.0 to 0.3.2, and rezolus 5.21 to 5.28: dendro 0.2.1 or 0.3.3, 5.23 onward on metriken-archive 0.2.7) runs
  on a dendro up to 0.5.1, which opens only schema 4, and dendro 0.6
  writes schema 5, so they refuse it when opening it; metriken-storage
  0.4.0 opens it and refuses a format 2 segment by its `metriken.format`
  key.
  `MsgpackToArchive` carries the first non-empty snapshot metadata into the
  source's metadata (the caller's entries first), writes `producer_epochs`
  when the snapshots' `producer_epoch` changes (a raw recording that spans
  a producer restart) and then takes the newest process's `version`
  (unless the caller set `version`, in which case no entry carries one).
  When the conversion fails it removes the files it created (the archive,
  and sidecars that did not exist before), never a file that was already
  there. Parquet files written before are read as
  they were.
- **Fixed:** `HistogramStream::merge` and `merge_on_clock` overcounted when
  they rebucketed a stream to a coarser configuration: buckets that land in
  one coarser bucket had their cumulative counts summed, so 3 observations
  of 5 and 1 of 6 at grouping power 2 read as 7 observations at grouping
  power 0. The merged bucket now takes the last cumulative count. Only
  merges of streams of different configurations (several files or
  recordings of one metric) were affected. In queries,
  `histogram_count` and `histogram_quantile` over two recordings or files
  of one metric with different grouping powers counted the finer one's
  observations more than once; present since metriken-query 0.37.0.
- **Changed:** a histogram column's rows are converted to snapshots from the
  list's value offsets into its bucket buffer, instead of through
  `ListArray::iter`, which built an array per row. The snapshots are
  unchanged. On a 9.6 h recording, `histogram_quantile`, `histogram_count`
  and `histogram_heatmap` at a 60 s step take 88 to 90% of the time they
  did (five interleaved runs each, against a 99 to 101% run-to-run spread),
  and reading every histogram stream of the archive 87%.

### metriken-storage 0.4.0

- **Breaking:** dendro is 0.6 (was 0.5). Archives this release creates are
  dendro schema version 5, which releases built on dendro 0.5.1 or earlier
  (metriken-storage 0.3.x, metriken-recorder 0.3.x) refuse with `unsupported
  archive schema version 5`. That covers `ArchiveWriter`, which always
  creates a new file, and the `.rez` to dendro conversion
  (`rez::to_dendro`). Schema 4 archives still read, sealed segments and a
  live WAL tail alike. On schema 5 a segment's index (the metric-name
  fingerprint `Encoder` writes) is a row of the `segment_indexes` table
  rather than the `segments.caller_index` column; `Catalog::segment_indexes`
  reads either.
- **Breaking:** `Encoder`'s `SegmentEncoder` implementation follows dendro
  0.6: `encode` and `encode_after` take `&dendro::segment::EncodeContext` in
  place of the stream name. A caller driving the encoder itself builds one
  with `EncodeContext::new(source_id, stream)`. `DendroCatalog` wraps a
  dendro 0.6 `Archive`.
- **Breaking:** `Encoder::for_streams` is replaced by
  `Encoder::for_sources`, which takes each source's id with that source's
  stream list (`Archive::all_streams(id)`), and `Encoder::for_archive`,
  which builds the same from every source of an `Archive`. The ids are those
  of the archive the rows are read from, a copy's input included, since
  dendro passes that archive's id to the encoder. A caller that built one
  stream list from every source passes `Encoder::for_archive(&archive)?`
  instead. For a copy of an archive still being written, build it inside
  the read snapshot the copy reads, as `for_archive`'s documentation shows;
  a long stream that appears between the two is otherwise encoded wide and
  the copy fails.
- **Fixed:** whether a stream is long is decided per source. The writer and
  `for_streams` kept one set of long stream names for every source, so when
  one source recorded a group long and another recorded a group of the same
  name wide, the wide source's rows were sealed as long, the seal failed
  with `failed to decode a WAL long row: array had incorrect length,
  expected 4`, and that source's `sync` returned the error, which stopped
  the recording. A copy or dump of such an archive with `for_streams` failed
  the same way on the wide source's unsealed rows. Present since
  metriken-storage 0.1.0, and in metriken-archive's writer before it moved
  (0.3.5 has it).

### metriken-exposition 0.24.0

- **Breaking:** with `stream`, dendro is 0.6 (was 0.5).
  `FrameProducer::handshake`, `interval` and `empty_interval` return dendro
  0.6's `replicate::Frame`, and `FrameProducer::opening` its `Result`, so a
  caller naming those types must use dendro 0.6. The frames on the wire are
  unchanged, so 0.23 and 0.24 producers serve the same bytes to any
  subscriber.

### metriken-recorder 0.4.0

- **Breaking:** dendro is 0.6 (was 0.5), and the re-exported `WalRow` and
  `Frame` are dendro 0.6's. The archive a `Recorder` writes is dendro schema
  version 5, which metriken-recorder 0.3.x and other readers on dendro 0.5.1
  or earlier refuse. Takes metriken-storage 0.4 and metriken-exposition
  0.24.

### metriken-query 0.41.0

- **Breaking:** takes metriken-storage 0.4. Its `BufferPool`,
  `CompositionSource`, `UnionChild` and `ArchiveReader` appear in this
  crate's API. With `archive`, it reads dendro archives of schema versions 4
  and 5.

### metriken-storage 0.3.2

- `RezDb::update_recording_labels`, which replaces one recording's labels in
  place, as `update_recording_metadata` replaces its metadata. An assembly of
  several `.rez` archives uses it to tag each copied recording (an A/B arm)
  without rewriting segments.

### metriken-recorder 0.3.1

- **Fixed:** a scraped Prometheus label value is stored as the exposition
  text spells it. The `prometheus-parse` crate split each label block on
  every `,` and each pair on every `=`, so `op="a=b"` and `op="a="` were
  stored with no `op` label, `op="a,b"` as `op="a"`, `op="x=1,y=2"` as a
  label `y="2"` with no `op`, a line whose value held `}` was dropped, and
  `\"`, `\\` and `\n` were stored as written instead of as `"`, `\` and a
  newline. The converter now reads exposition text with its own parser
  (`exposition.rs`), and `prometheus-parse` and `chrono` are no longer
  dependencies. Series whose labels became identical after the loss (two
  `op` values that each contain `=`) are now told apart, and a value with
  an escape is stored unescaped, so it no longer matches a recording made
  before this release. Archives already written are read unchanged.
- A sample line that does not parse is skipped. `prometheus-parse` kept
  some of these under whatever pairs it could split: a label name with
  `.`, `-` or `:` or in quotes, an unquoted or single-quoted value, an
  unescaped `"` in a value, an empty pair. Each scrape with skipped lines
  is logged with the count and the first line (up to 200 characters,
  quoted) inside a `scrape` span naming the endpoint: at `warn` the first
  time for each endpoint in a run, at `debug` after that.

### metriken-exposition 0.23.2

- `RegistryPasses` reuses a pass for three quarters of its floor, where it
  reused it for the whole floor. A subscriber served at an interval equal
  to the floor (as `StreamSubscription::negotiated` serves an offer below
  it) wakes about one floor after its last pass, a little early or late,
  and an early wake was handed that pass again and sent an empty frame:
  cachecannon measured 35% of frames empty at its 10 ms floor. Per layout,
  a pass is now built at most once per three quarters of the floor, on the
  clock of the callers' `now`.

### metriken-storage 0.3.1

- **Fixed:** a table first queried while a writer sealed it could lose the
  sealed rows. `DbSegmentStore::build` read the table's segment list and
  its live WAL as separate statements, so a seal committing between them
  put its segment after the list and hid its rows from the WAL read by the
  watermark it installed. Both reads now run in one read snapshot, through
  the new `Catalog::read_snapshot`, which `DendroCatalog` and `RezDb`
  implement. Reproduced on a dendro archive: a seal of ticks 5 to 9
  between the two reads left the view with ticks 0 to 4 of 0 to 8.
- **Fixed:** a table's view could return rows twice when a sequence number
  it listed named another segment by the time it fetched it. A fetch now
  goes through the new `Catalog::segment_bytes_matching`, which returns the
  bytes only while the number still names the listed row count and span,
  and otherwise reports the segment as gone. Reproduced with a dendro
  writer reopened on the archive (`Writer::open`, `resume_source`) after
  retention evicted every segment of a stream: its next seal is segment 0
  again, and the view read ticks 5 to 8 from it and from its own live tail.
  Compaction, which keeps the first replaced segment's number, cannot run
  while a view holds the file (`ArchiveMut::open` is refused). A
  `Catalog` implemented outside this crate gets defaults: no snapshot, and
  a matching fetch that reads every segment's catalog row of the table.
- **Fixed:** a table whose first seal committed while
  `ArchiveReader::from_catalog` opened the archive could be missing from
  the reader for as long as it was open. The open read the table's segment
  list (still empty) and its live WAL (emptied by the seal) as separate
  statements, so the table had no rows to probe and was skipped. Each
  source's catalog reads at open now run in one read snapshot.
- **Fixed:** a long table could open without the labels of occupants whose
  rows a seal of its occupant stream moved while the stream was read: the
  stream's segment list and live WAL were separate statements. They are
  read in one snapshot, and its segments are fetched by their listed entry.
- **Fixed:** `RezDb::read_snapshot` left its transaction open when the
  closure panicked: later reads on that connection saw the old snapshot,
  later `read_snapshot` calls failed, and a live `.rez` could not
  checkpoint past it. The transaction is now ended on unwind as well.

### metriken-exposition 0.23.1

- `StreamSubscription::negotiated` negotiates the stream interval. A
  request's interval is an offer; a negotiated subscription serves the
  larger of it and the producer's update floor, names the served interval
  in the frame-interval header, and carries it and the floor in the
  handshake's metadata under `metriken.frame_interval` and
  `metriken.update_floor`. The keys are per connection: a subscriber that
  keeps a source's handshake metadata drops them. Without `negotiated` the
  offer is served as given, as in 0.23.0, so the served interval, the
  headers and the handshake bytes of an existing producer do not change.
  `StreamSubscription::offered_interval` is the offer. A producer that
  refuses an offer below its floor instead checks it before building the
  subscription. When metriken-recorder older than 0.3 offers a negotiating
  producer less than its floor, it records the offer as
  `sampling_interval_ms`, keeps the two `metriken.*` keys in the recording's
  metadata, and drops the connection if the floor is longer than its
  interval plus its timeout. rezolus's default floor (its 10 ms ttl) and the
  recorder's 2 s minimum timeout keep the drop from happening at default
  settings.

### metriken-recorder 0.3.0

- A streamed source runs at the interval its producer serves: the
  frame-interval header, or the handshake's `metriken.frame_interval` when a
  proxy dropped the header. Its recording's `sampling_interval_ms` is that
  interval, a stream is dead after that interval plus the timeout, and the
  wait for a frame after a wrapped command exits is at least as long. A
  reconnect offers at least the update floor the producer named on the
  last connection, and the served interval it answers with replaces the
  old one. The handshake's `metriken.*` stream keys are kept out of the
  recording's metadata. `Subscription::served_interval` is the interval
  served, and `Handshake::served_interval` carries it with each
  connection's handshake. `sampling_interval_ms` is written when the
  recording is added, so a producer whose served interval changes at a
  reconnect keeps the first.

### metriken-model 0.1.3

- `wire::HANDSHAKE_FRAME_INTERVAL` and `wire::HANDSHAKE_UPDATE_FLOOR`, the
  handshake metadata keys for the negotiated interval and the update floor.

### metriken-query 0.40.0

- A strided histogram call (`histogram_count(lat, 15)`,
  `histogram_quantiles([..], lat, 15)`, `histogram_heatmap(lat, 15)`)
  shares each row's delta among the windows its interval overlaps, in
  proportion to the overlap, where it counted the whole delta in the window
  holding the row. A window can hold part of an observation (to 1/65536),
  so a strided count, sum or heatmap cell can be fractional; quantiles and
  means are taken from the shares. The shares sum to the rows' deltas. A
  stride that is not a multiple of the row interval gives windows of equal
  count: 15 s windows over rows every 10 s hold one and a half rows each,
  where they held one and two in turn. Across a gap in a series, the delta
  of the row after it is shared over the gap's windows.
- A strided window is emitted once every series still reporting has a row
  after its close, so a series read at another phase or cadence adds
  its share first. A series that misses rows stops holding windows open;
  when it reports again, its share for windows already emitted counts in
  the oldest window still open.
- A closed strided window's point is stamped at the window's close, a
  multiple of the stride for a range query, where it was stamped at the
  window's last row; the last window, still open, is stamped at its last
  row. Two strided calls over series read at different times therefore
  share their timestamps, so a binary operation between them matches. A
  window is emitted when that stamp is in the range, so a window closing in
  the range whose rows all fall before its start now gives a point.
- A strided instant query counts the share of the row that straddles the
  window's opening: `histogram_count(lat, 60)` at 1399.5 over rows every
  second counts 59.5 where it counted 60.
- A strided call whose stride is shorter than its metric's row interval
  and lays more than 100 000 windows over its range is refused
  (`histogram_count(lat, 0.001)` over 300 s of 1 s rows): each row's delta
  is shared over every window its interval overlaps, so with such a stride
  the work grows with the windows. At most 256 windows are held open at
  once.
- An outlier observation in a row's delta is shared, in part, into each
  window the row's interval overlaps, so a high quantile or a heatmap's
  tail can show it in two adjacent windows where it showed in one.

### metriken-query 0.39.1

- Histogram functions sum each row's delta into a dense per-bucket
  accumulator, without building maps per row. Results are unchanged; on a
  9.6 h, 1 s recording (release build, warm) quantiles over one series
  run 11-16x faster and heatmaps 3-14x.

### metriken-query 0.39.0

- A strided histogram call (`histogram_count(lat, 60)`,
  `histogram_quantiles([..], lat, 60)`, `histogram_heatmap(lat, 60)`) in a
  range query lays its windows at multiples of the stride, `(k·60 s,
  (k+1)·60 s]`, where it laid them from the first row read. The range read
  no longer moves them, the first window holding the range's start is read
  whole, and the last window is the open one holding the range's end. Each
  point is stamped at the last row of its window, as before.
  A window is emitted only when it holds a row at or after the range's
  start, so no point falls before the range. The read begins up to one
  stride and two row intervals before the range. A stride that is not a multiple of the row
  interval gives windows whose row counts alternate (2 and 3 rows for a
  5 s stride over 2 s rows), where the windows used to stretch to whole
  rows; a caller decimating a chart should round its stride to the row
  interval.
- A strided call as an instant query counts the one stride ending at the
  instant and reads that window and the two rows before it, where
  `histogram_count`, `_sum`, `_mean` and `_quantiles` read back 300 s and
  their window fell wherever the read began, and `histogram_heatmap`
  counted one row.
- A stride under a nanosecond, or `NaN`, is a parse error; it gave a point
  per row.
- Rows of several series at one timestamp fall in one strided window. A
  window closed on the first of them, so the rest opened the next window,
  and a boundary gave a second point holding one row (#279).

### metriken-query 0.38.0

- An unstrided instant query of a histogram function reads back three
  times the histogram's row interval (`DataSource::histogram_interval`, at
  most 300 s), where it read back 300 s. A series whose latest row is older
  than that has no value at the instant: in a multi-recording archive
  queried at its end, a recording whose last row is more than three times
  the slowest recording's row interval before the end is left out. Nor has
  a series whose row before its latest is more than five row intervals
  before the instant: that row, which the delta needs, is not read. A strided call
  (`histogram_count(lat, 60)`) still reads back 300 s.
- A source that reports no interval for a histogram answers its
  `interval()`, 1 s for a parquet file or a `MemoryStore` without
  `sampling_interval_ms`; on such a source whose rows are further apart
  than 1 s, an instant histogram query has no value. Set the key.
- On a 9.6 h recording at 1 s (debug build, warm), an instant
  `histogram_mean(syscall_latency)` took 1.0 to 1.1 s and takes 44 to
  52 ms.
- An instant query of a histogram function with a `by`/`without` clause
  after its name (`histogram_count by (x) (lat)`) reads back as above. It
  read only the instant itself, so it had a value only at an instant that
  fell on a row.
- An instant query whose label value contains a histogram function call
  (`g{x="histogram_mean(y)"}`) is evaluated as the query it is. It was read
  back as a histogram query: the answer was stamped at the step grid point
  at or before the requested time, on a sub-second recording with a value
  up to a second old, and a series answered up to 300 s after its last row.

### metriken-query 0.37.1

- A selector with no name and one `__name__="x"` matcher selects the metric
  `x`, as in Prometheus, in PromQL expressions and in the histogram
  functions. `irate({__name__="redis/ops", source="a"}[5s])` reads the
  counter `redis/ops`, whose name is not a PromQL identifier. A regex or
  negated `__name__` matcher, or more than one, is still refused.
- `sum(...)` or `sum by|without (..) (...)` around `histogram_irate` or
  `histogram_mean` answers on an archive (`ArchiveReader`
  as a `MetricsSource`) as it does on every other source. Since 0.35.0 the
  archive's routing parsed the query before the `sum(...)` was unwrapped and
  failed with `unknown function with name 'histogram_irate'` (or
  `'histogram_mean'`).
- `columns` (`QueryEngine` and every `MetricsSource`) and
  `referenced_metrics` accept the same `sum(...)` form. They returned a
  parse error for it on every source, so a caller trimming columns by a
  query's references dropped a histogram charted as
  `sum(histogram_irate(..))`.
- `sum(histogram_irate by (x) (..))`, a grouping on the function inside a
  `sum`, is refused on every source with an error naming the cause. Outside
  an archive, an inner `by` clause could be rewritten with the outer `sum`
  dropped, depending on its spelling, and return a series per group.

### metriken-storage 0.3.0, metriken-query 0.37.0, metriken-recorder 0.2.0, metriken-exposition 0.23.0

- **Breaking:** arrow and parquet are 60 (were 58) in metriken-storage and
  metriken-query (and in metriken-recorder's tests), and dendro is 0.5 (was
  0.4) in metriken-storage, metriken-recorder and metriken-exposition.
  Parquet 59 and later no longer depend on `thrift`, which clears
  GHSA-2f9f-gq7v-9h6m (thrift 0.17). Each of the four needs a minor
  release: arrow, parquet and dendro types are public in metriken-storage
  (see its CHANGELOG), dendro types in metriken-recorder (`Frame`,
  `WalRow`) and in metriken-exposition's `stream` feature
  (`dendro::Result`), and metriken-storage types in metriken-query
  (`BufferPool` in `ParquetBuilder::pool` and `open_file_with_pool`). Arrow
  and parquet 60 require Rust 1.88.
- `lru` is 0.18 (was 0.12) in metriken-storage, which clears
  GHSA-rhfx-m35p-ff5j (RUSTSEC-2026-0002, fixed in 0.16.3) and
  RUSTSEC-2026-0253 (fixed in 0.18.2). metriken-query no longer depends on
  `lru`; it did not use it.

### metriken-storage 0.3.0, metriken-query 0.37.0

- **Breaking:** an archive's series carry their recording's labels, and a
  query naming a metric several recordings hold is answered from all of
  them, by one engine over every recording it reaches, instead of being
  refused: `sum(x)` sums every recording's series and `sum by (source)`
  gives one per `source`. A series' own value of a recording key moves to
  `exported_<key>`; recordings with identical label sets are told apart by
  `__recording__`. See the crates' CHANGELOGs.
- **Breaking:** in metriken-query, `rate(x[range])` is the rate over
  `[t - range, t]` (it was the per-step rate, the same as `irate`); a binary
  operator between two series sets refuses many-to-many and many-to-one
  matching; `deriv` is the slope over its `[range]`; and raw-mode joins hold
  a point for the gap before it, up to a bound. See its CHANGELOG.

### metriken-storage 0.2.3

- **Fixed:** `SourceRecorder::maybe_seal` wrote a segment past the seal
  policy's `max_rows` when several passes were committed between two seal
  checks, because dendro's seal took every live row of a stream into one
  segment. It now seals through dendro 0.4.2's `seal_capped` with the
  policy's `max_rows` (so does `finalize`), which splits a backlog into
  segments of at most that many rows, and the encoder implements
  `encode_after`, so a part that starts after the row carrying a group's
  schema, a long table's columns or a cell's metadata is anchored from the
  rows before it. dendro 0.4.2 is required. A split costs one encode per
  `max_rows` rows, so with a small cap under sustained CPU overload a
  recording falls seconds behind wall clock (3.4 to 4.5 s in rezolus's
  2-row hindsight fixture, against 0.1 to 0.4 s uncapped); at production
  caps a split is rare. See the crate's CHANGELOG.
- **Fixed:** rows were lost when a group's schema returned to an earlier
  one within a segment (A, B, A), as a scraped group whose series come and
  go does. The writer stated each schema once per segment and the WAL
  decoder uses the last schema stated; the writer now states a schema
  whenever it changes from the previous row's. Predates the seal cap.
  A group whose schema changes every tick then carries its schema on
  every row: its WAL grows roughly 30 times (50 series: 21.5 KB to
  600.8 KB over 60 ticks), and `max_bytes` does not see it, since the
  byte estimate excludes schema bytes. The WAL decoders now resolve a row
  by its schema hash, so tails a 0.2.2 writer left read in full.
- **Fixed:** `evict_before` deleted the first row of an open segment, the
  one carrying the schema or labels, when the retention window was
  shorter than the seal policy's `max_age`, and every later row of that
  segment was lost. Streams whose open segment started before the cutoff
  are now sealed first, and segments are dropped whole, so `retain` now
  keeps up to about twice its window. Predates the seal cap.

### metriken-recorder 0.1.1

- **Fixed:** `Stop::AfterExit` skipped the extra pass of local and scraped
  sources when the exit landed while a tick's pass was running. That pass is
  stamped at its start, before the exit, so the recording could end before
  the exit. The extra pass is now skipped only when the last pass started at
  or after the exit, the same rule as a streamed source's frame stamped at or
  after the exit.
- **Fixed:** streamed passes that queued while a tick or a commit was
  running were sealed as one segment past the seal policy's `max_rows`.
  A commit takes every queued pass and runs one seal check after it, and
  dendro's seal put every live row of a stream into one segment: with
  2-row segments at 10 Hz, a commit that waited ~350 ms on a seal let three
  or four frames queue, and they were sealed as one 3- or 4-row segment.
  dendro 0.4.2 splits such a backlog into segments of at most `max_rows`
  rows (`seal_capped`), and metriken-storage 0.2.3 seals through it; this
  release requires metriken-storage 0.2.3, which requires dendro 0.4.2.
  The recorder still commits queued passes together.

### metriken-recorder 0.1.0

- **Added:** a new crate that records metriken producers into one `.dendro`
  archive through metriken-storage's `ArchiveWriter`: a producer's
  `/metrics/stream`, Prometheus text scraped as one acquisition group per
  scrape, and local sources the caller takes passes of
  (`RegistrySource`, feature `registry`). `detect` decides how each
  endpoint is recorded (its stream first, then the caller's `Probe` hook,
  then Prometheus); `Recorder` runs the aligned tick, reconnects, refuses an
  endpoint mid-run, writes producer restarts into the metadata, applies
  retention, and reports `Event`s and a `Summary`; it never exits the
  process. Feature `http` (default) brings reqwest over a caller-built
  `Client`; without `registry` the crate does not depend on `metriken`.
  Design: `docs/journal/2026-10-12-metriken-recorder.md`.

### metriken-storage 0.2.2

- **Added:** `long::SegmentMetadata`, `long::SegmentMetadataMerge` and
  `long::merge_segment_metadata`,
  the merged file metadata of concatenated segments, and
  `long::OccupantUnion` (feature `archive`), the same merge as dendro's
  `rewrite::MetadataMerge`, so `compact_stream_with` compacts a long stream
  across occupant-list changes. dendro 0.4.1 is required. See the crate's
  CHANGELOG.

### metriken-query 0.36.1

- **Fixed:** the histogram functions (`histogram_quantile(s)`,
  `histogram_count`, `histogram_sum`, `histogram_mean`,
  `histogram_heatmap`) clipped a tick's or stride's cumulative count at
  `u32::MAX`, so above 4,294,967,295 observations quantiles came back low
  and count, sum, mean and heatmap cells were wrong. See the crate's
  CHANGELOG.

### metriken-model 0.1.2

- **Added:** `wire`, the names `/metrics/stream` is served under and its
  layouts: `WireNames`, `WIRE_NAMES` and `Layout`, from
  `metriken-exposition`, so a consumer that decodes the stream shares the
  producer's names without depending on the registry. Plan:
  `docs/journal/2026-10-12-metriken-recorder.md`, order of work step 1.

### metriken-exposition 0.22.1

- **Changed:** `stream::{WireNames, WIRE_NAMES, Layout}` are
  `metriken_model::wire`'s, re-exported at the same paths with the same
  derives and methods. `metriken-model` 0.1.2 is required.

### metriken-storage 0.2.1

- See the crate's CHANGELOG: a long segment lists each metric column only
  for the occupants it has values for.

### metriken-exposition 0.22.0

- **Added:** `stream` (feature `stream`): the frame producer and frame types
  from `metriken-storage` (`FrameProducer`, `SchemaCache`, `StreamRow`,
  `EncodedGroup`, `EncodedLongGroup`, `EncodedStreamGroup`,
  `encode_groups`, `KeyedLabels`, `SOURCE`), `StreamRow::window`, and the
  `/metrics/stream` route helper with no HTTP framework or runtime:
  `StreamRequest`, `Refusal`, `Layout`, `StreamSubscription`, `Pass`,
  `PassStamp`, `RegistryPasses` and the wire names `WIRE_NAMES`
  (`application/vnd.metriken.replication.v1+dendro`, `x-metriken-*`).
  `stream` builds dendro without its archive, so it compiles no SQLite,
  arrow or parquet. Feature `stream-tokio` adds
  `StreamSubscription::into_stream`. Design:
  `docs/journal/2026-10-11-stream-route.md`.
- **Changed (breaking):** `GroupBuilder` exposes `HistogramGroup`s: one
  member per index the group's metadata lists and whose histogram loads, as
  `Snapshotter` does. `build_groups` now returns those members for any
  registry with a `HistogramGroup`, which changes the group's schema for an
  existing producer. `build_stream` sends a group of histogram groups long.
  `LongMember` has a `histograms` field, which breaks code that constructs
  one.
- **Removed:** `MsgpackToParquet`, `ParquetOptions`, `ParquetCompression`,
  `ParquetHistogramType`, `ParquetSchema` and `ParquetWriter`, and the
  `parquet` and `parquet-conversion` features. They are
  `metriken_storage::convert` (feature `convert`). The crate no longer
  depends on arrow or parquet.
- **Changed:** the default features are `msgpack` and `segment` (they were
  `parquet-conversion` and `segment`; `parquet-conversion` enabled
  `msgpack`).

### metriken-storage 0.2.0, metriken-query 0.36.0

- See each crate's CHANGELOG. metriken-archive and metriken-segment leave
  the workspace; their last releases (0.4.0, 0.2.0) stay on
  metriken-storage 0.1.

### metriken-model 0.1.1

- **Added:** `cost`, a row's cost against a writer's segment byte budget:
  `group_approx_bytes`, `wal_group_row_approx_bytes`,
  `wal_long_row_approx_bytes` and the slot sizes, from `metriken-exposition`
  and `metriken-segment`, which re-export them.

### metriken-exposition 0.21.6

- **Changed:** `group_approx_bytes` is `metriken_model::cost`'s, re-exported
  at the same path. The crate no longer depends on `metriken-segment`; its
  `segment` feature only enables `serde`.

### metriken-segment 0.2.0

- **Changed:** renamed `metriken-storage`. This release re-exports it; its
  history continues in `metriken-storage/CHANGELOG.md`.

### metriken-storage 0.1.0, metriken-query 0.35.0, metriken-archive 0.4.0

- See each crate's CHANGELOG. Plan and gate:
  `docs/journal/2026-10-09-storage-scan.md`.

### metriken-model 0.1.0

- **Added:** the observation model as plain types with no `metriken`
  dependency: the snapshot types (`Snapshot`, `SnapshotV1`/`V2`/`V3`,
  `Counter`, `Gauge`, `Histogram`, `GroupSnapshot`, `GroupValidationError`)
  and their msgpack and JSON (feature `json`) encodings, the group schema
  (`GroupSchema`, `MetricDesc`), the write-ahead-log rows (`WalCell`,
  `WalValue`, `WalGroupRow`, `WalLongRow`, `LongOccupant`) and their
  encodings, the occupant stream's rows (`Occupant`) and stream naming, and
  `convert::wal_group_row`. Re-exports `metriken-types`' `Window` and
  `UID_LABEL`. Builds for wasm32. Plan:
  `docs/journal/2026-10-08-one-recording-stack.md`, path step 1.

### metriken-exposition 0.21.5

- **Changed:** the snapshot types and `GroupSchema`/`MetricDesc` are
  `metriken-model`'s, re-exported at the same paths, and `wal_group_row` is
  `metriken_model::convert::wal_group_row`. Serde, msgpack encoding and
  `GroupSnapshot::validate` no longer depend on this crate's `serde` and
  `msgpack` features. `metriken-model` is an unconditional dependency, so
  serde and rmp-serde are built even with no features; `metriken` 0.11.3 is
  required. The `From<&GroupSchema>` conversions into
  `metriken-segment`'s schema are gone: the two are one type, and
  `metriken-model` provides `From<&GroupSchema> for GroupSchema`, so
  `(&schema).into()` still compiles. Because the two schema types are now
  one, a downstream crate that implemented one trait for both gets
  conflicting implementations (E0119).

### metriken-segment 0.1.7

- **Changed:** `schema::{GroupSchema, MetricDesc, fnv1a_128}`, the WAL row
  types and their `encode_*`/`decode_*` functions, and the occupant stream's
  `Occupant`, `encode_wal_row`, `decode_wal_row`, `stream_of`, `table_of` and
  `SUFFIX` are `metriken-model`'s, re-exported at the same paths.
  `window::Window` is `metriken_types::Window`, the same type as
  `metriken::Window` from `metriken` 0.11.3, which the `metriken` feature now
  requires, so the `From` conversions between them are gone and `.into()`
  between them is the identity conversion. A downstream crate that
  implemented one trait for both `Window` types gets conflicting
  implementations (E0119).

### metriken-types 0.1.0

- **Added:** a crate below `metriken-core` for the types the registry writes
  and readers interpret: `Window`, the acquisition window, and `UID_LABEL`
  (`__uid__`), the slot-identity label. It does not depend on the registry, so
  it builds for wasm32 and carries no `links` key. `Window` derives what
  `metriken-core`'s and `metriken-segment`'s copies derived between them:
  `Clone`, `Copy`, `Debug`, `PartialEq`, `Eq`, `PartialOrd`, `Ord`, `Hash`, and
  serde behind the `serde` feature. Plan:
  `docs/journal/2026-10-08-one-recording-stack.md`, path step 1.

### metriken-core 0.3.3

- **Changed:** `Window` is `metriken_types::Window`, re-exported at the same
  path. It gains `PartialOrd`, `Ord` and `Hash`. The `serde` feature turns on
  `metriken-types/serde`; `metriken-core` no longer depends on serde
  directly.

### metriken 0.11.3

- **Changed:** `group::UID_LABEL` is `metriken_types::UID_LABEL`, re-exported
  at the same path.

### metriken-archive 0.3.2

- **Added:** the long form on the replication stream. `EncodedLongGroup`
  (and `EncodedStreamGroup` over `GroupBuilder::build_stream`'s groups)
  carries a group of counter groups and gauge groups as a `WalLongRow`
  keyed by the producer's occupant keys, whose schema is the group's
  columns. `FrameProducer::interval` sends, before each long row, an
  `Occupant` row on `<group>/occupants` for every occupant the subscription
  was not sent in that group's previous row. `StreamRow::occupants`
  (defaulted to `None`) is what marks a row as long. A group can change
  form between rows: the change sends the row's schema, and for a long row
  every occupant, again.
- **Added:** `StreamDecoder` turns a stream's rows back into
  `StreamedGroup`s, reading each row's form from the row, and
  `SourceRecorder::stage_streamed` writes them. A long row's columns are
  mapped onto the group's long columns once per columns hash. Each
  described key is mapped to an occupant number by the occupant's identity
  (its `__uid__`, or else its labels), as the wide path numbers occupants,
  so a reconnect, a restarted producer whose keys start again from 0, and a
  group that changes form all keep each occupant's series. Recorded over
  the long stream, with a value-derived group and a restarted producer
  among the cases, an archive answers queries as one recorded from wide
  snapshots of the same ticks (`tests/stream_long.rs`).

### metriken-exposition 0.21.4

- **Added:** `GroupBuilder::build_stream`, which emits each group whose
  metrics are all counter groups or gauge groups in the long form
  (`LongGroupSnapshot`): the metrics as columns, one `LongMember` per
  member slot, with the slot's labels and an occupant key. Keys are
  assigned per group from 0 as occupants appear, so they encode in a few
  bytes. A slot gets a new key when its occupant changes (a new `__uid__`,
  or new labels on a slot without one) and, in a group with a
  `Membership::Slots` metric, when it returns after a build in which it
  carried no slot metadata. Any other group is a `GroupSnapshot`, as `build_groups` builds it
  (`StreamGroup`). A long group's columns are rebuilt when its metrics
  change, and a slot's labels when its occupant changes. With 2,500
  occupants over five metrics and 16 leaving and 16 arriving, a change tick
  took 0.57-0.70 ms against 0.36-0.39 ms for an unchanged one; the wide
  build's change tick took 8.7-32 ms (`tests/stream_cost.rs`, release, an
  Apple M-series laptop).

### metriken-query 0.34.0

- **Changed:** a query whose selector names a metric of the kind its
  function reads, with no samples in the range or none matching its labels,
  returns an empty matrix (an empty vector from `query`; `histogram_heatmap`
  returns an empty matrix, not a heatmap). A name the source holds only as
  another kind is `QueryError::Unsupported`, naming the kind it is: `rate()`
  of a gauge, `histogram_mean()` of a counter, a bare histogram.
  `QueryError::MetricNotFound` now means the source holds no metric of that
  name, and its payload is always the bare name. A misspelled name is
  reported from either operand of a binary expression. Callers that matched
  `MetricNotFound` to detect an empty result must check for an empty result
  instead.

### metriken-query 0.33.6

- **Fixed:** the histogram functions read from a range's start with no
  lookback, so a sample at the start could be left out by the same `f64`
  round trip 0.33.5 fixed at the end. They now read from 1 µs before the
  start. The slack constant is `RANGE_SLACK_NS`; a grid point up to 1 µs past
  `end` can be emitted when `end` falls just before a step boundary.

### metriken-query 0.33.5

- **Fixed:** a query range's end, given in `f64` seconds, could convert to a
  few hundred nanoseconds before a sample at that time, which was then left
  out. With grid rates that dropped the last grid point, and on a short
  recording `rate()` returned nothing and reported the metric as not found.
  The end is now rounded and widened by 1 µs (`RANGE_END_SLACK_NS`); the start
  is rounded.

### metriken-query 0.33.4

- **Changed:** a segment the segmented reader opens to read rows is cached
  under an id derived from its bytes (XXH3-128 with a per-process seed,
  `twox-hash`), not a fresh id per open. A reader reopened over the same
  segments on the same `BufferPool` finds the blocks the previous reader
  decoded; identical bytes decode to identical blocks, so sharing them is
  correct. rezolus's live viewer reopens its archive every interval; on a
  60-minute live recording, heavier queries' medians fell 9–27%.

### metriken-archive 0.3.1

- **Added:** `SchemaCache::retain`, `len` and `is_empty`. A producer whose
  group names are unbounded drops the groups it no longer has; the cache
  otherwise keeps one entry per group name it has seen.

### metriken-archive 0.3.0

- **Added:** `stream::SchemaCache`, which converts each group's schema to the
  segment format once per schema hash and hands out an `Arc` on later passes.
  A snapshot carries every group's schema on every pass, and converting all of
  them each pass (then freeing them) was about 95% of the cost of encoding a
  pass for the stream: on rezolus's `v3_build_cost` registry (a 2,500-task
  group), 20.4 ms per unchanged pass before, 0.29 ms after.
- **Changed (breaking):** `EncodedGroup::schema` is `Option<Arc<GroupSchema>>`,
  and `EncodedGroup::encode` and `encode_groups` take a `&mut SchemaCache`.
- **Changed:** `FrameProducer` puts a changed schema into an already-encoded
  row with `encode_wal_group_row_with_schema` instead of cloning the schema
  and decoding and re-encoding the row: 3.3 ms → 0.86 ms per frame on the same
  registry when the task group's membership changed.

### metriken-segment 0.1.6

- **Added:** `wal::encode_wal_group_row_with_schema`, which puts a schema into
  an encoded `WalGroupRow` whose `schema` is `None` without decoding its values
  or cloning the schema. The output is byte for byte what
  `encode_wal_group_row` gives for the anchored row; a payload laid out any
  other way is decoded and re-encoded.

### metriken-exposition 0.21.3

- **Changed:** `GroupBuilder`'s maps hash with foldhash instead of SipHash,
  and a cache hit takes its value-vector sizes from the first pass's decision
  instead of formatting the group's wire name to look the cache up again.
  Measured on rezolus's `v3_build_cost` registry (795 entries, a 4096-slot
  per-task group), with rezolus's route cache: cache-hit ticks 1,499–1,588 µs
  → 1,323–1,479 µs at the median, membership-change ticks 7,193–7,405 µs →
  6,511–6,770 µs.

### metriken 0.11.2

- **Added:** `epoch`, the process's producer epoch (a v4 UUID minted once per
  process) and the clock anchor its timestamps are relative to, moved from
  rezolus's agent. The key name and semantics follow dendro's
  `keys::PRODUCER_EPOCH`.
- **Added:** `group::SlotIdentity`, the occupants of a slot space shared by
  one or more groups, moved from rezolus without its change broadcast.
  `assign` writes an occupant's labels and a minted `__uid__`
  (`group::UID_LABEL`) to every group's slot metadata, and keeps the uid when
  a live slot is assigned the labels it has; `release` clears the slot;
  `retain` releases the slots a producer's own liveness check reports gone.
  `group::SlotMetadata` is the trait it writes through, implemented for
  metriken's group types. `SlotIdentity::grouped` takes the groups as a list
  of lists, for a producer that shares per-group metric lists between
  statics. Phase 5a of
  `docs/journal/2026-09-29-members-that-come-and-go.md`.
- **Added:** `CounterFamily` and `GaugeFamily`, one registered metric whose
  members are created at runtime (`member(labels)`) and removed when their
  handle drops. A family answers as a counter or gauge group: a member is a
  slot, its labels are the slot's metadata, and each member carries a
  `__uid__` minted at creation, so a freed slot's next member is a new
  occupant. A family keeps its own member table rather than a registry
  entry per member: at 1M members, 401 B per member against 651 B, a
  per-tick value read of 2.2 ms, and a member created during reads waits at
  most 1.4 ms where a registry entry waited 121 ms behind a snapshot. Phase
  5c.

### metriken-exposition 0.21.2

- **Added:** `group_builder`, which walks the registry into `SnapshotV3`
  groups, moved from rezolus's agent (`create_v3`). A caller-supplied
  `Router` says which group each metric belongs to (`GroupId`), how its
  members are chosen (`Membership`: value-derived, all slots, a prefix, an
  explicit set, or the slots that carry metadata), where each group's window
  comes from (`Acquisition`, with a `ReadGuard` for a group whose read is the
  acquisition), and which keys to add to member metadata. `GroupBuilder`
  builds the member descriptors, names (`{metric_id}` / `{metric_id}x{idx}`
  by default, `ByName` as an alternative), schema and hash, keeps rezolus's
  two-pass skeleton cache, appends caller groups (`ExtraGroup`), and stamps
  the snapshot with `producer_epoch`, `clock_anchor_wall_ns`, `ts` and
  `wall_offset` from `metriken::epoch`. Families snapshot as one group of
  their live members. `DefaultRouter` routes by `acq_group` metadata for a
  producer with no group registry. Behind `msgpack`, which the schema hash
  needs. Phase 5b of `docs/journal/2026-09-29-members-that-come-and-go.md`.

### metriken-archive 0.1.0

- **Added:** the crate, `ArchiveReader` and the `Catalog` trait with dendro's
  implementation, moved from rezolus's `RezReader`. It is the only metriken
  crate that depends on dendro.

### metriken-segment 0.1.2

- **Added:** `wal`, the write-ahead log's row format (`WalGroupRow`,
  `WalCell`, `WalValue`, their msgpack codec), materializing a WAL tail into
  a segment (`materialize_wal_tail`, over any row type implementing
  `WalRowSource`), and `wal_group_row_approx_bytes`. Moved from rezolus.

### metriken-exposition 0.21.1

- **Added:** `wal_group_row` (a `GroupSnapshot` as a WAL row) and
  `group_approx_bytes`, moved from rezolus, with the test pinning
  `group_approx_bytes` to `wal_group_row_approx_bytes`.

### metriken-query 0.33.0

- **Changed:** depends on metriken-exposition 0.21.0.

### metriken-segment 0.1.1

- **Added:** the wide layout, moved from rezolus: `table` (the table model,
  its parquet encoding and decoding, the sidecar column names and writer
  settings), `builder` (`TableBuilder`, `GroupTableBuilder`, and their
  `Cell` input), `schema` (a group's membership, the wasm-safe mirror of
  `metriken_exposition::GroupSchema`) and `window`. A `metriken` feature
  adds `From` conversions to and from `metriken::Window`.

### metriken-exposition 0.21.0

- **Added:** a `segment` feature (on by default) converting `GroupSchema`
  and `MetricDesc` into `metriken-segment`'s mirror of them, with the tests
  that pin the two to the same msgpack bytes and hash.

### metriken-segment 0.1.0

- **Added:** the crate, the parquet segment format shared by writers and
  `metriken-query`. It has the long layout's format (moved from
  `metriken-query`) and the occupant stream (moved from rezolus).

### metriken-query 0.32.0

- **Added:** `long::OccupantLabels`, which puts occupant-stream labels on a
  long table's series.
- **Changed:** `long` re-exports `metriken_segment::long`.

### metriken-query 0.31.0

- **Added:** long segments. A file marked `metriken.layout = "long"` holds
  one row per (timestamp, occupant) and one column per metric; each metric
  column and occupant reads as one series labelled `__occupant__`.
- **Changed:** `ColumnPosition` has an `occupant` field.

### metriken-query 0.30.0

- **Added:** `CompositionSource::lazy` and `CompositionCatalog`: a
  composition child that answers names, time range and metadata from its
  catalog and loads its source at most once, the first time a query or
  label lookup names one of its metrics. `DataSource::series_count` lets a
  composed reader's `total_series_count` ask each child, so a lazy child
  with a catalog count answers without loading. Composed readers and lazy
  children hand out `counter_streams`, so a composed `rate()` streams.

### metriken-query 0.29.0

- **Changed:** `rate()`/`irate()` read each series as a sample stream and
  hold one interval's worth of it. `DataSource::counter_streams` hands out
  a `CounterStream` per series (`CounterSample`s produced as pulled; the
  default materializes through `counters`); the segmented reader implements
  it natively, reading one column of one segment at a time from positions
  it indexed at open (`CounterColumnRef`, `ColumnPosition`,
  `DataSource::counter_column`, `ColumnChunk`). The grid and pairwise rate
  producers consume a stream, keeping only the samples that bracket the
  current interval; the gauge producers own their samples; and the
  dispatcher hands each series its producer as the series' iterator rather
  than collecting its points first. Results are unchanged. Measured on a
  ten-hour archive's 6,644-task table, `sum(rate())` over every series:
  10.3 GB before, 1.4 GB after.
- **Fixed:** two per-call costs the profile found on the way — the
  `timestamp`/`duration` column positions are resolved once per source
  (`Schema::index_of` formats every field name into its error when the
  name is absent, and a `.rez` segment has no `duration` column), and a
  rate's typical sample spacing is computed once per series rather than
  per point.

### metriken-query 0.28.0

- **Added:** `ColumnRelabel`, identity that varies with time, and
  `SegmentedParquetReader::open_relabeled_with_pool` to open a table with
  one. At open a column contributes every label set it can present as; at
  query time its samples are cut into runs by occupant (`split`), histogram
  rows relabelled by timestamp (`at`), and a filter on a key the relabelling
  supplies is turned into one the columns can answer (`segment_filter`) and
  applied to the relabelled runs afterwards. For a reader whose archive says
  who held each slot and when, without decoding the table to split it.
  `Labels` is public, since the hook takes it.

### metriken-query 0.27.0

- **Added:** `SegmentedParquetReader::open_with_pool` takes a `SegmentStore`,
  a trait that supplies a table's segment bytes on demand
  (`InMemorySegments` is the store over bytes already in hand, and what
  `open_bytes_with_pool` wraps). Open reads each segment's footer once to
  build the identity indexes, a per-segment time span and the column map,
  and keeps neither the bytes nor the parsed footer; a query fetches only
  the segments whose span it touches, through a cache bounded by the pool's
  byte budget. A segment the store no longer has is skipped. Measured on a
  1.3 GB, ten-hour archive whose task table had 159 segments of up to 2,851
  columns: building the dashboard held 4.1 GB resident, of which the
  segment bytes were 1.27 GB and parsed footers most of the rest.
- **Fixed:** a `MultiParquetSource` reached through `dyn DataSource` reported
  no sample timestamps; the inherent method had them and the trait method
  returned its empty default.

### metriken-query 0.26.0

- **Added:** `MemoryStore` takes whole series: `insert_counter_series`,
  `insert_gauge_series` and `insert_histogram_series` add a series with its
  timestamps, values and — for counters and gauges — the per-sample
  acquisition windows that `rate()`/`irate()` turn into uncertainty bounds,
  which the ingest path could not carry. `set_sample_timestamps` declares
  the rows a store assembled from a table stands for; without it the store
  reports the union of its series' timestamps. `UnionChild` composes a
  `MemoryStore` beside parquet readers, `HistogramSnapshot` is public, and
  `Labels` converts from a `BTreeMap<String, String>`. For a reader that
  builds series itself — one that splits a table's columns by occupant
  through an identity index — and hands them to the engine.
- **Fixed:** a `MemoryStore` counter or gauge series that carried windows had
  them dropped on read; they are sliced with the samples now.

### metriken-core 0.3.2

- **Added:** `metadata_version()` on `CounterGroupMetric`, `GaugeGroupMetric`
  and `HistogramGroupMetric`: a value that changes whenever any entry's
  metadata is set, added to or removed, and never otherwise. It lets a
  reader that caches something derived from the metadata (a schema, a hash
  of every entry's labels) decide in O(1) whether the cache is current,
  instead of re-reading every entry every tick. Defaulted to a hash of the
  metadata snapshot — correct for any implementor, but a full read per call,
  so a type that can count its own mutations should override it. The reader
  must take the version before reading the metadata it validates; the doc
  says why.

### metriken 0.11.1

- **Added:** `metadata_version()` on `CounterGroup`, `GaugeGroup`,
  `HistogramGroup` and `ShardedCounterGroup`, backed by a counter in the
  shared metadata store that every mutation path bumps under the write lock.
  Overrides the `metriken-core` default with an O(1) load.

### metriken-query 0.25.0

- **Added:** `is_internal_label(name)`, `is_storage_key(key)` and
  `STORAGE_KEYS` are public. A label whose name begins with `__` is internal,
  following Prometheus: part of a series' identity and matchable in a
  selector, and dropped by `without` and by default binary-op matching
  alongside `__name__`. This crate emits internal labels on every result;
  hiding them from listings and legends is the consumer's contract, which is
  why the predicate is public. The engine's own internal labels are
  `__name__` and `__run__`; a reader above this crate may add its own under
  the same rule. Consumers that check for `__name__` by name should use the
  predicate.
- **Changed (breaking):** `without (...)` and `ignoring (...)` drop every
  label whose name begins with `__`; `__name__` was the only one dropped
  before. Default binary-op matching ignores the same set. The observable
  difference today is on a histogram whose bucket configuration changed
  mid-recording: `histogram_mean without (cpu) (latency{__run__="1"})`
  returned series labelled `{__name__, __run__="1"}` and now returns
  `{__name__}`. The values are the same, because a run is selected before
  any aggregation and runs are never merged; a consumer keying on the full
  result label set sees the change. It is what lets a reader split a series
  by incarnation without breaking `a / sum(a)`.
- **Fixed (breaking):** the `ingest` loader and the parquet loader derive
  labels from one function (`Labels::from_metadata`) and one storage-key
  list. They had drifted: the live path kept `grouping_power` and
  `max_value_power` as labels where the parquet path stripped them, so a
  recording viewed live carried two extra labels per histogram series that
  the same recording read from disk did not. Those two labels are gone from
  the live path. `STORAGE_KEYS` is pinned by a test, and each loader has a
  test that a histogram column carrying every storage key yields no label
  from them.

### metriken-query 0.24.0

- **Fixed (breaking):** the parquet read path no longer rounds timestamps to a
  nominal sampling grid. Every timestamp it decoded used to be replaced with
  `round(ts / sampling_interval_ms)`, which discarded the one thing the file
  states exactly — when each row was read — in favour of a value it merely
  declares. A file whose declaration was wrong, or absent (the reader assumed
  1000 ms), therefore lost data rather than being described oddly: at a 100 ms
  cadence all ten rows of a second landed on one instant and nine of the ten
  values were dropped, so a sub-second query returned held-forward copies of
  each second's survivor. The declared interval is still read, and is still the
  staleness hint, where being approximate costs nothing. `MemoryStore` likewise
  ingests a snapshot at the timestamp it carries.
- **Changed (breaking):** `MetricsSource::snapped_sample_timestamps` and
  `ParquetReader::snapped_sample_timestamps` are removed. They existed to
  expose what the rounding did to a caller deciding where a series has data;
  `sample_timestamps` is now that answer for every source. The internal
  `DataSource::counters`/`gauges` lost their `raw` parameter for the same
  reason — it selected between the two forms, and there is one. `RateMode::Raw`
  is unaffected: it still selects point placement in the streaming layer.

### metriken-core 0.3.1

- **Added:** `with_metadata`/`for_each_metadata` default methods on
  `CounterGroupMetric`, `GaugeGroupMetric`, and `HistogramGroupMetric` —
  object-safe metadata visiting reachable through `&dyn` (unlike the
  generic `with_metadata<R>` inherent methods below, a generic method can't
  live on a trait used as a trait object; these use `&mut dyn FnMut(..)`
  instead so they can). `with_metadata(idx, f)` visits one entry's metadata;
  `for_each_metadata(f)` visits every populated entry's metadata in one
  pass, in unspecified order. Both default to the allocating
  `load_metadata`/`metadata_snapshot` so any existing implementor keeps
  compiling; `metriken`'s `CounterGroup`/`GaugeGroup`/`HistogramGroup`
  override both to route through their internal metadata store without
  cloning. Implementations may hold an internal read lock for the callback's
  duration — callers must not block, await, or re-enter the group inside it.
  Additive: existing implementors keep compiling on the defaults.

### metriken 0.11.0

- **Changed (breaking):** an owned `CounterGroup` entry that has never been
  written now reads back as `None` rather than `Some(0)`, matching what
  `GaugeGroup` has always done with its `i64::MIN` sentinel. The value array is
  allocated whole on first touch, so previously writing *any* index made *every*
  index report an honest-looking zero — a sampler populating part of its group
  (one GPU of two, the CPUs it was allowed) published a phantom zero series for
  the rest, and a consumer could not tell those from real measurements. Owned
  backing is now filled with a `u64::MAX` sentinel, `add` replaces it rather
  than wrapping onto it (a compare-exchange loop, as `GaugeGroup::add` already
  uses), and `value`/`load_with_window` report it as absent. An honest measured
  zero is still `Some(0)`.
  **Externally-backed groups are deliberately unaffected**: that memory belongs
  to the caller and a BPF mmap is kernel zero-filled, so it cannot carry a
  sentinel — and a zero there is a real starting value, with membership derived
  from the map's registered entries rather than from value presence. `load()`
  still returns values raw, sentinel included, to stay index-aligned; use
  `value()` for a per-entry `Option`.
### metriken 0.10.1

- **Added:** `with_metadata` on `CounterGroup`, `GaugeGroup`, `HistogramGroup`,
  `WindowedCounterGroup`, and `WindowedGaugeGroup` — runs a closure against
  `Option<&HashMap<String, String>>` while holding the group's metadata read
  lock for the closure's duration, instead of cloning the whole per-index map
  the way `load_metadata` does. Intended for hot paths (e.g. per-member,
  per-tick identity checks) that only need to inspect metadata, not own a
  copy of it. Callers must not block, await, or re-enter the group's methods
  inside the closure. Additive — `load_metadata` is unchanged and still
  available. `CounterGroup`/`GaugeGroup`/`HistogramGroup` also override the
  new object-safe `with_metadata`/`for_each_metadata` from
  `metriken-core`'s `*GroupMetric` traits (see that entry) so allocation-free
  access works both from concrete callers and through `&dyn`.
  `WindowedCounterGroup`/`WindowedGaugeGroup` gain a matching inherent
  `for_each_metadata` that forwards to the inner group. Additive throughout —
  `load_metadata` and every existing signature are unchanged. Requires
  metriken-core 0.3.1 for the trait defaults it overrides.

### metriken-exposition 0.20.0

- **Changed (breaking):** requires `metriken` 0.11. No API change of its own —
  but `metriken` 0.11 changes `CounterGroup::value()` for unwritten entries, and
  a consumer cannot hold both 0.10 and 0.11 in one tree and still have the group
  types unify. Consumers move in lockstep.

### metriken-exposition 0.19.0

- **BREAKING:** `GroupSnapshot::schema` is now `Option<Arc<GroupSchema>>` (was
  `Option<GroupSchema>`), with serde's `rc` feature enabled so `Arc<T>`
  serializes exactly as a bare `T` — wire bytes are unchanged (proved by the
  `arc_schema_wire_compat` test, which compares the encoding byte-for-byte
  against a mirror struct with a bare `GroupSchema` field). Lets a producer
  that caches schemas by `(name, schema_hash)` hand out another reference to
  the same allocation on a cache hit (an `Arc` clone, i.e. a refcount bump)
  instead of deep-cloning every `MetricDesc` on every tick — measured 54% of
  V3-builder allocations at 2k members before this change.
  `GroupSnapshot::validate()` and `GroupSchema::hash()` are unaffected (the
  hash is computed over the schema's content, not its storage). The wire
  format is untouched, but the field's Rust type changes, so anything that
  constructs or destructures `GroupSnapshot::schema` must adapt — hence a
  breaking bump rather than a patch.

### metriken-exposition 0.18.0

- **Added:** `SnapshotV3` — the acquisition-group snapshot format. Metric
  readings are organized into `GroupSnapshot`s (e.g. `cpu_usage/percpu`) that
  share one acquisition `Window` per group instead of one per metric, with
  membership driven by producer registration rather than value sentinels.
  Group membership is described by a `GroupSchema` (`MetricDesc` entries for
  counters/gauges/histograms) that is content-hashed (`schema_hash`, FNV-1a-128
  as `(hi, lo)`) so receivers can cache parsed schemas across restarts instead
  of re-parsing every tick. `Snapshot::V1`/`Snapshot::V2` still decode exactly
  as before.
- **BREAKING:** `Snapshot` gained a new `V3` variant, which breaks any
  exhaustive `match` on `Snapshot` in downstream consumers. This is
  deliberate — `Snapshot` stays intentionally *not* `#[non_exhaustive]` so
  that a new wire version is a compile-time event for every consumer rather
  than something a wildcard arm could silently swallow (see the `Snapshot`
  rustdoc).
- **Added:** `GroupSnapshot::validate()` — checks the cross-field invariants
  a decoded `GroupSnapshot` cannot express on the wire (per-kind schema/value
  arity, and `schema_hash` agreement with the transmitted `GroupSchema`).
  Receivers that cache parsed schemas by `(name, schema_hash)` must call this
  before inserting into the cache. The `Snapshot::counters()`/`gauges()`/
  `histograms()` accessors now silently skip a group that fails these checks
  instead of asserting on it — a malformed but structurally valid V3 payload
  could previously trigger a `debug_assert_eq!` panic on decoded wire data in
  debug builds.
- **Added:** `Snapshot::from_msgpack()` — decodes with a nesting-depth cap
  and rejects trailing bytes, unlike a bare `rmp_serde::from_slice`, which
  silently ignores trailing bytes and has no depth limit.
- **Fixed:** histograms decoded through `Snapshot::histograms()` (all of
  V1/V2/V3) are now rebuilt through `histogram::Histogram::from_buckets`,
  the validating constructor, and dropped if that fails. Raw
  `Deserialize` on `histogram::Histogram` cannot enforce its invariants
  (e.g. `grouping_power < max_value_power`), so a malformed decoded
  histogram could previously panic downstream in `iter()`/`quantiles()`.
  For V3, the expanded histogram's `grouping_power`/`max_value_power`
  metadata is also overwritten from the canonicalized config, restoring
  the V2 invariant that the metadata copy cannot disagree with the
  embedded config.

### metriken-query 0.23.0

- **Changed (breaking):** `EnvPoint` is `#[non_exhaustive]`, constructed with
  `EnvPoint::new` plus `with_band`/`with_interpolated` (the shape `MatrixSample`
  already uses). Literal construction from another crate no longer compiles.
  Taken in the same release as the field addition below, since that addition is
  breaking only because the struct could be built by literal — paying it once
  makes the next field additive.
- **Changed (breaking):** display-mode decimation carries the interpolated
  flag and the per-point bands. `EnvPoint` gains `interpolated: bool`, and
  `Reducer::reduce` takes `(points, bands, interpolated, budget, band)` where it
  took `(points, intervals, budget, band)`. The added field breaks literal
  construction, which is what the entry above makes a one-time cost.

  The reducer read `MatrixSample::intervals`, the all-or-nothing band field,
  which goes absent for a whole series as soon as one point lacks a band — and a
  hole does exactly that. So a decimated series with one unobserved stretch
  showed NO uncertainty band anywhere, despite having one almost everywhere. It
  now reduces from `bands`, the lossless per-point form added in 0.22.

  A decimated bucket is interpolated if ANY of its samples was — it is only as
  observed as its least observed member, so this ORs rather than votes — and a
  bucket's band now skips the samples that have none rather than counting them
  as zero-width.

### metriken-query 0.22.0

- **Changed (breaking):** requires `metriken-exposition` 0.20 (see that entry).
- **Fixed (performance):** a parquet source parses its schema once instead of
  per lookup. `parse_schema` walks every field in the file and eight call sites
  re-ran it, so any "for each metric name" loop was O(names x columns) with
  nothing memoised — `MetricsSource::total_series_count` is exactly that loop
  and nothing overrides the default, so every consumer paid it. Measured on a
  950-column, 14,210-series recording: `total_series_count()` 542 ms -> 12.9 ms
  (5.6 ms warm), and a dashboard section render 598 ms -> 5.3 ms. The parse
  depends only on `meta`, which never changes after construction, so the cache
  needs no invalidation. Costs one `Vec<ColDesc>` per open source for its
  lifetime.

- **Fixed:** `rate`/`irate` no longer fabricate an acquisition window at a
  timestamp the producer never read. `interp_window` interpolates a window
  between the two bracketing samples, which is the right reading when a grid
  edge merely falls between adjacent reads — but across a HOLE (a counter that
  was null for a stretch: a device that appears at runtime, a partially
  populated group, a failed read) it invented a read that never happened, and
  the band then claimed a precision nobody measured. Such a point now carries
  its value and no band, flagged by the new `Point::interpolated`. The
  hole-spanning value itself is unchanged — the total across the hole is known
  even though its distribution inside it is not.
- **Added:** `MatrixSample::bands` — the per-value uncertainty band, present
  when ANY value has one, with `None` at the values that do not.
  `MatrixSample::intervals` is all-or-nothing by construction and cannot carry
  a partial set, so on a series with a hole it reports `None`; `bands` is the
  lossless view. Additive: `intervals` keeps its type and its documented
  behaviour, and `MatrixSample` is `#[non_exhaustive]` with builder
  construction, so nothing downstream needs to change to keep compiling.
- **Added:** `MatrixSample::interpolated` — which values span a stretch the
  producer did not read, parallel to `values`. This is what a renderer needs to
  distinguish an interpolated point from a measured one (a desaturated
  connector, a dashed segment); an uncertainty band cannot express it, because
  the honest bound on an unobserved interval is not a number. Propagates
  through scalar ops, aggregation, and series-op-series the way bands do: any
  operand being interpolated makes the result interpolated.

### metriken-query 0.18.0

- **Changed:** built against `metriken-exposition` 0.18.0. `Snapshot::V3`
  payloads flow through the ingest path via the exposition accessors
  (expansion), so live-agent ingest of a V3 producer works without engine
  changes. No API changes in metriken-query itself.
- **Added:** table-level acquisition-window columns. A bare
  `:window_begin`/`:window_width` pair (no metric prefix) is read as one
  acquisition window shared by every metric in the table. Resolved as an
  atomic pair — never a begin from one source mixed with a width from
  another: a metric's own `<m>:window_begin`/`<m>:window_width` sidecar
  takes precedence where BOTH are present; the table-level pair is the
  fallback where BOTH are present; otherwise no window (unchanged). Both
  bare names are reserved and never surface as metrics.
  `SegmentedParquetReader` splices table-level windows across segments the
  same way it splices per-metric sidecars.
- **Added:** `UnionMetricsSource` — presents several `ParquetReader`/
  `SegmentedParquetReader` readers with DISJOINT metric-name sets as one
  logical `MetricsSource`, for a caller that has split one logical table
  into several physical ones (e.g. rezolus's `.rez` V3 container, which
  tables a sampler's acquisition groups separately). A per-name accessor
  call dispatches to whichever single child owns that name; catalog methods
  (`counter_names()`/etc.) and `time_range()` are the union across
  children; `interval()` is the FINEST (minimum) across children, since a
  child that skipped ticks (window-advance dedup) has a coarser apparent
  cadence than the sampler's true poll rate. No timestamp splicing or join:
  each child keeps its own samples and acquisition windows exactly as
  before, so a query combining two children's metrics (`a / b`) resolves
  through the same grid-alignment the PromQL engine already does for any
  two independently-sampled series, and a `rate()` band still comes from
  whichever child's own table-level/per-metric window the metric belongs
  to — no fan-out or reconstruction step to lose precision in. Identity
  must be disjoint across children by construction (a caller decision, not
  something derived from untrusted archive bytes); a name seen in more than
  one child deterministically keeps its first owner rather than panicking.
  Built via the new `UnionChild` (`From<&ParquetReader>`/
  `From<&SegmentedParquetReader>`, borrowing — the original reader stays
  usable standalone after contributing to a union). Consumed by rev, not
  published — no version bump.

### metriken-query 0.17.0

- **Added:** `SegmentedParquetReader` — presents an ordered list of parquet
  byte blobs (segments of one logical table) as a single `MetricsSource`.
  Splicing happens at the `DataSource` level, *below* PromQL evaluation, so a
  `rate()` window spanning a segment boundary computes on complete data (unlike
  `MultiParquetSource`, which duplicates same-identity series across files
  rather than splicing one timeline). Open is footer-only — no row-group decode
  — and an identity index built once at open keeps splice cost linear.
  Cross-segment identity conflicts (an agent restart remapping a column id, or
  histogram bucket-power drift) split into distinct `__run__`-labelled series
  with a warning rather than erroring or silently coercing.
- **Behavior change:** `:wall_offset` is now a reserved column name, skipped by
  `parse_schema` alongside `:window_begin` / `:window_width`. A parquet file
  carrying a column literally named `:wall_offset` no longer surfaces it as a
  metric.

### metriken-query 0.14.1

- Fleet fallback acquisition window: a windowless file with a `duration` column
  now gets a coarse per-snapshot window `[timestamp, timestamp + duration]`, so
  `rate()`/`irate()` carry uncertainty bands on older/plain-parquet recordings.
  Per-observation `:window_*` sidecars still take precedence.

### Measurement uncertainty: acquisition windows + rate() error bars (#117)

A cross-crate, breaking release. Metrics can now carry a per-observation
**acquisition window** `[begin_ns, end_ns]`, which the query engine turns into
honest measurement-uncertainty bands on `rate()`/`irate()` and histogram
queries. Pre-1.0, so each breaking crate takes a minor bump.

#### metriken-core 0.3.0
- **Added:** `Window` acquisition-window type (opt-in serde); default
  `Metric::load_window` / `value_with_window` accessors; `MetricEntry::module()`.
- **BREAKING:** `MetricEntry` gained a `module` field, and its constructor takes
  a `module` argument (the `#[metric]` definition's `module_path!()`).

#### metriken 0.10.0
- **Added:** torn-safe windowed wrappers — `WindowCell`, `WindowedLazyCounter` /
  `WindowedLazyGauge`, `WindowedCounterGroup` / `WindowedGaugeGroup`, a per-index
  window API on `CounterGroup`/`GaugeGroup`, and `set_with_window` /
  `load_with_window`.
- **BREAKING:** re-exports metriken-core 0.3.0 (the changed `MetricEntry`);
  `#[metric]` now records the defining module path.

#### metriken-derive 0.6.0
- **BREAKING:** `#[metric]` emits the definition's `module_path!()` into the
  `MetricEntry` (requires metriken 0.10.0 / metriken-core 0.3.0).

#### metriken-exposition 0.17.0
- **Added:** optional per-observation `window` on `Counter`/`Gauge`/`Histogram`
  (serde `default` + `skip_serializing_if`, so it is wire-compatible with older
  snapshots); `new()` + `with_window()` constructors.
- **BREAKING:** `Counter`/`Gauge`/`Histogram` are now `#[non_exhaustive]` — build
  them with `new()` / `with_window()`, not struct literals.

#### metriken-query 0.14.0
- **Added:** reads per-metric `:window_begin` / `:window_width` sidecar columns;
  `rate()`/`irate()` derive interval bounds from acquisition windows (widened to
  contain the nominal), propagated through scalar ops, sum/avg aggregation, and
  series-op-series binary ops; histogram value bands from bucket resolution
  (`histogram_quantile` / `histogram_sum` / `histogram_mean`); `QueryResult`
  carries optional `intervals`; `new()` / `with_interval(s)` constructors.
- **BREAKING:** `Sample` / `MatrixSample` are now `#[non_exhaustive]` (use the
  constructors); `Point` is a struct (was a `(u64, f64)` tuple).

### metriken-query 0.12.0

- Add `MetricsSource::query_range_display` and a `display` module: a
  range query evaluated at native resolution and then decimated to a
  bounded point budget for *display*, without losing spikes. Each point
  is a per-bucket boxplot `EnvPoint { t, min, lo, median, hi, max }` —
  a robust median line, a hard min/max envelope so a 1-in-N spike
  survives the downsample, and a configurable inner band (`lo`/`hi` at
  the `DisplayOptions.band` quantiles, default IQR; the min/max outer
  band is invariant). Returns a `DisplayResult` (a richer, non-PromQL
  shape); only `Matrix` results are decimated, heatmap/scalar/vector
  pass through. The default trait method post-processes `query_range`,
  so every backend gets it with no per-impl code. Analysis consumers
  that recompute on the data should keep using `query_range`.

### metriken-query 0.10.6

- Add `histogram_irate(m)` — per-step rate of a histogram's
  cumulative sample count, returned as an instant vector. Lets
  dashboards derive a fallback event-rate line for histograms
  that have no standalone counter (`scheduler_runqueue_latency`,
  `scheduler_offcpu`, `scheduler_running`, `tcp_packet_latency`).
  Replaces the `sum(irate(histogram_count(m)[5m]))` idiom
  suggested for `histogram_count` in 0.10.5, which never parsed —
  PromQL disallows range vectors on function-call results.
- Add an optional `by (..)` / `without (..)` aggregation modifier
  to `histogram_irate`, `histogram_count`, and `histogram_mean`,
  matching standard PromQL aggregation-operator syntax. With no
  modifier, every matching series collapses into one
  `{__name__: metric_name}` output (today's behaviour); with
  `by`/`without`, one series per distinct projected-label tuple.
  Lets `histogram_mean by (source) (m)` return one mean per
  source in a single query — previously required N filtered
  queries.

### metriken-query 0.10.2

- Restore the matcher-less single-right binary broadcast. Queries
  shaped like `sum(rate(x[..])) / y` (where the aggregate strips
  labels and `y` carries some) were silently empty in 0.10.0/0.10.1
  on single-host parquets — the rezolus viewer's CPU-utilization
  tiles relied on this fallback. Now `matrix_matrix_op` materialises
  the lone unmatched right series into a shared timestamp lookup
  and broadcasts it across every unmatched left series, mirroring
  the eager engine's per-left fallback.

### metriken-query 0.10.1

- Cache the parquet footer once per load and decode columns one at a
  time within each row group. Restores load performance on wide files
  that regressed in 0.9.6's per-column projection rewrite — 5–28×
  faster than 0.10.0 across the rezolus dashboard fixtures
  (vllm.parquet 21.0s → 0.74s; sglang-nixl-16c 130s → 6.0s).

### metriken-query 0.10.0

Breaking — collapses the PromQL evaluator to streaming-only and
narrows the supported surface to the subset rezolus actually uses.

- All eager evaluation removed. `evaluate_expr` now forwards every
  expression to the streaming dispatcher; any AST shape the
  dispatcher doesn't recognise becomes `QueryError::Unsupported`.
- `histogram_heatmap` now streams its input — peak transient heap
  drops ~54% per query versus the eager merge-then-walk path.
- `histogram_quantile`, `histogram_quantiles`, counter `deriv`
  (the 2nd-derivative case), gauge `deriv`, and the binary
  operators (`+`, `-`, `*`, `/`) all flow through the streaming
  pipeline.
- The instant `query()` entry point now routes through
  `query_range` with `start = end = time` and collapses the
  resulting matrix to a vector by taking each series's latest
  point. Inherits the full streaming PromQL surface.
- Removed PromQL features (none used by the only known consumer):
  `scalar(...)`, `vector(...)`, `group_left` / `group_right`
  one-to-many binary matching, the matcher-less single-right
  binary broadcast, and the eager `sum(scalar(x))` passthrough.
- Removed crate features: `http` (along with the `axum` dep and
  the `promql::routes` axum router that lived behind it).
- Removed Tsdb / Collection / Series API surface that had no
  remaining callers: `Tsdb::counters` / `gauges` / `histograms`
  (cloning variants — use `*_ref` instead),
  `CounterCollection::filter` / `rate` / `filtered_rate`,
  `GaugeCollection::filter` / `filtered_sum`,
  `HistogramCollection::filter` / `sum`,
  `CounterSeries::rate` / `windowed_rate` / `windowed_irate`,
  `GaugeSeries::untyped`,
  `HistogramSeries::heatmap` / `percentiles` (the eager
  multi-quantile walker; streaming pipeline replaces it),
  `UntypedCollection`.
- Cumulative cachecannon-bench peak transient heap across 43
  representative queries: 12.82 MiB → 7.53 MiB (−41%).

### metriken-query 0.9.5

- Store histograms in the TSDB as `CumulativeROHistogram`, which only retains
  non-zero buckets in columnar form. This substantially reduces memory usage
  for sparse distributions and lets quantile queries run as a binary search on
  the cumulative counts. Delta and sum between two `CumulativeROHistogram`s
  are computed via a shared `combine()` helper.

### metriken-query 0.9.4

- Support PromQL `on(...)` and `ignoring(...)` label-matching modifiers on
  binary operators, allowing expressions whose operands carry mismatched label
  sets (e.g. `tx_bytes / ignoring(direction) link_bandwidth`) to combine
  correctly.

### 0.5.1
Metriken versions older than 0.5.1 did not have changelogs.
