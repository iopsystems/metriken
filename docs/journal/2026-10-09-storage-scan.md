# The storage scan: metriken-storage and metriken-query split

**Status:** OPEN. Design 2026-10-09; step 1 merged (#249); steps 2, 3 and 5
built ("As built"); the gate run on 2026-10-10 failed one measure, released
under an exception ("Gate result"). Status 2026-12-03: steps 1–3, 5
and 7 are released (#249, #250, release #251); step 4 moved to path step 3
and shipped in #253; of step 6, the writer's dependency is released and the
`StreamDecoder` round trip is still deferred. The three "Left alone" gaps
are open: prefetch of the next chunk; the batched path for `FileSource`,
`MultiParquetSource` and the memory stores, which take the default `None`
in `metriken-storage/src/source.rs`; and early finish outside grouped
display queries (not re-checked against the code). This is path step 2 of
[one recording stack](2026-10-08-one-recording-stack.md). "Step N below"
means this entry's own order of work. Decided 2026-10-09:

- `metriken-query` re-exports every public item that moves to
  `metriken-storage` at its current path for one release, and dependents
  change imports in the release after (the list is under "What moves");
- the three gaps under "Left alone" stay as they are until path step 2 has
  passed its gate, and each is then changed and measured on its own.

## Goal

`metriken-storage` holds the column readers and has no dependency on the
engine. `metriken-query` holds every computation and reads through a trait
that storage defines. Query results are identical, and memory and latency
stay within the gate below.

## Today

`metriken-query`'s `DataSource` trait (`src/lib.rs:211`, `pub(crate)`) has 24
methods. Twenty-three return data or metadata:

- materialized series: `counters`, `gauges` (`Counter`, `Gauge`,
  `src/types.rs`);
- per-series iterators: `counter_streams` (`CounterStream`, `src/types.rs:89`);
- histogram row streams: `histogram_stream` (`HistogramStream`,
  `src/histogram_stream.rs:19`), ordered by `(timestamp, series_idx)`;
- column access used inside the readers: `counter_column_refs`,
  `counter_column`, `batch_columns`, `columns_desc`;
- metadata: `interval`, `time_range`, `*_names`, `*_labels`, `file_metadata`,
  `metadata_get`, `column_map`, `sample_timestamps`, `column_count`,
  `resident_bytes`, `series_count`.

One computes: `counter_grid_rates`. Its only implementation is
`SegmentedSource::grid_rates` (`src/segmented.rs:1129`); `UnionSource`
forwards it to the child holding the metric (`src/union.rs:166`). It does
three things in one function:

1. Plans: which column of which segment holds each matched series
   (`ColPlan`, built from `ColumnTable::by_series`), keeping only segments
   whose catalog span touches the range.
2. Reads: segments in catalog order, in chunks of `batch_threads()` (at most
   8), one decode thread per segment (`read_all`), each a
   `ParquetReader::batch_columns` call that returns arrow `RecordBatch`es of
   `ts`, optional `duration`, optional `occupant`, and per column `values`,
   `begin` and `width`.
3. Computes, by calling the engine's own types: per-partition `SeriesRate`
   accumulators, `Grouped` blocks, `GroupFlush`, `DisplaySink` and
   `BucketReducer`, the partition assignment, and early finish against the
   earliest start of the remaining segments (#241).

The readers are in two halves. `FileSource`, `MultiParquetSource`, `LazySource`,
`SegmentedSource`, `UnionSource` and `MemoryStoreInner` implement `DataSource`.
`ParquetReader`, `SegmentedParquetReader` and `UnionMetricsSource` wrap one and
implement `MetricsSource` by owning a `QueryEngine`; `MemoryStore` builds one
per call (`src/memory_store.rs:188`). Because of (3), the `DataSource` halves
cannot move below the engine as they are.

## Design

### What moves

As the plan's crate table says, the `DataSource` halves move to storage and
the `MetricsSource` wrappers stay in query. `ParquetReader`,
`SegmentedParquetReader`, `UnionMetricsSource`, `MemoryStore`,
`MemoryStoreBuilder` and `ParquetBuilder` keep their paths and their
inherent methods. `ParquetReader`, `SegmentedParquetReader` and
`UnionMetricsSource` hold a storage source and a `QueryEngine`; `MemoryStore`
builds one per call; the builders build these.

Storage cannot name the wrappers, and today its halves are built on them, so
the following change:

- In storage a segment is a `FileSource` (`src/parquet.rs:1461`, over a
  `ParquetSource`, `:1345`) rather than a `ParquetReader`.
  `SegmentedSource`'s segment cache (`src/segmented.rs:773`) and `Handover`
  (`:1089`) hold it. The `ParquetReader` helpers the open path calls
  (`src/parquet.rs:142-317`: `counter_columns`, `gauge_columns`,
  `histogram_columns`, `histogram_configs`, `histogram_config_variants`,
  `counter_column_refs`, `counter_column`, `batch_columns`,
  `resident_estimate`) become its methods, and the engine-routed `interval`,
  `time_range` and `file_metadata` become its `Source` calls. A cached
  segment no longer carries a `QueryEngine`.
- `SegmentedParquetReader`'s open path (`src/segmented.rs:166-355`) becomes
  public on `SegmentedSource`: `open_with_pool`, `open_relabeled_with_pool`
  and `open_after` as constructors, `handover` and `segment_count` as
  methods, which `ArchiveReader` calls (`keep_handover`, `reuse_from`). The
  wrapper's constructors forward to them.
- Opening a file's footer from bytes (`ParquetReader::open_bytes_with_pool`,
  which `ArchiveReader` uses to probe tables, `reader.rs:129`, `1423`,
  `1439`) becomes public on `FileSource`.
- `UnionChild` and `CompositionSource` get public constructors from a
  `Source` in storage (`from_source`, and `CompositionSource::into_source`),
  and query implements their `From<&wrapper>` conversions
  (`src/union.rs:68-87`, `src/parquet.rs:593-611`). `UnionSource::try_new` in
  storage holds the empty and duplicate-name checks (`src/union.rs:333-398`),
  and `UnionMetricsSource::try_new` forwards to it.

As built, the segment is a `MultiParquetSource` holding one `FileSource`,
because the open path's helpers were already written over the file list it
carries, and the probe is `MultiParquetSource::open_bytes_with_pool`. The three
constructors are as above.

The wrappers that stay in query hold storage sources, so each of those gets
public constructors and accessors in storage:

- `ParquetSource`'s opens (`src/parquet.rs:1874-1974`) and
  `MultiParquetSource::new(files)` with an accessor for its children, for
  `ParquetBuilder` and `ParquetReader` (`src/parquet.rs:48-111`);
- `MemoryStoreInner`'s insert, set and read methods, for `MemoryStore`'s
  inherent methods and `MemoryStoreBuilder::build`
  (`src/memory_store.rs:56-342`);
- `UnionSource::new`, for `UnionMetricsSource::new` (`src/union.rs:369`).

A unit test in a moving module that opens a wrapper or calls `MetricsSource`
stays in query: about 6,000 lines, most of them `segmented.rs`'s 3,290 (also
`long.rs`, `parquet.rs`, `memory_store.rs`, `union.rs` and `lazy.rs`). Where
they went is under "As built".

The modules `long`, `buffer_pool`, `types`, `histogram_stream`, `labels`,
`lazy`, `memory` and `util` move to storage, with the source halves of
`parquet`, `segmented`, `union` and `memory_store`. `metriken-query` re-exports
these public items at their current paths for one release:

- composition: `CompositionSource`, `CompositionCatalog`, `UnionChild`,
  `UnionError`;
- the segment store: `SegmentStore`, `SegmentBytes`, `InMemorySegments`,
  `Handover`, `BufferPool`, `BufferPoolStats`;
- the relabel: `ColumnRelabel`, `Run`, and the module `long`;
- data types and label functions: `Labels`, `is_internal_label`,
  `is_storage_key`, `STORAGE_KEYS`, `CounterSample`, `CounterStream`,
  `HistogramSnapshot`, `ColumnChunk`, `CounterColumnRef`, `ColumnPosition`.

`metriken-query`'s `ingest` and `lz4` features forward to storage's. `ingest`
gates `MemoryStore::ingest_snapshot`, which stays in query and reads
`metriken-model`; storage's `ingest` gates the `Memory` upsert methods it
calls.

`metriken-archive` is renamed `metriken-storage` (step 2 below). A new
`metriken-archive` 0.4.0 re-exports `metriken-storage`, forwarding its
`write` and `stream` features; it is a breaking version because
`eval_timestamps_for` leaves it (below). It depends on storage and nothing
depends on it, so there is no cycle.

### The trait

`metriken-storage` exports `Source`: today's `DataSource` without
`counter_grid_rates`, with `counter_scan` added. The types its methods return
move with it: `Labels`, `Counter`, `Gauge`, `Counters`, `Gauges`,
`CounterSample`, `CounterStream`, `ColumnChunk`, `HistogramSnapshot`,
`HistogramStream`, `HistogramStreamMeta`, `HistogramRow`, `ColumnPosition`,
`CounterColumnRef`, `ColDesc`, `BatchColumns`. `BufferPool` moves too; its
blocks hold `HistogramSnapshot`.

`DataSource`, `Counter`, `Gauge`, `Counters`, `Gauges`, `HistogramStream`,
`HistogramStreamMeta`, `HistogramRow`, `ColDesc` (private fields),
`BatchColumns` and `resolve_window` are crate-private today, as are the
source types the wrappers hold (`FileSource`, `ParquetSource`,
`MultiParquetSource`, `LazySource`, `SegmentedSource`, `UnionSource`,
`MemoryStoreInner`, `Memory`). As storage's
public API they, and the arrow arrays in `ScanChunk`, become part of
storage's semver surface.

### The scan

```rust
fn counter_scan(&self, name: &str, filter: &Labels, start_ns: u64, end_ns: u64)
    -> Option<CounterScan<'_>>;
```

The engine passes the request's `data_start` (the range start less
`max(range, step)`) as `start_ns`, which is what the plan and the row filter
use today (`src/segmented.rs:1148`).

`None` means the engine uses the per-series path (`counter_streams`), under
the conditions that send it there today: a relabel whose identities are not
fixed, a series with two columns in one segment, a duplicate occupant or wide
column, or nothing matched. A `CounterScan` carries:

- `series()`: the matched series' labels after relabelling, in identity
  order, and a `windowed` flag per series (begin and width columns present at
  its first location);
- `next_chunk(n)`: decodes up to `n` of the remaining touched segments, one
  thread per segment (sequentially on wasm32), and returns a `ScanChunk`, or
  `Ok(None)` when none remain. A segment the store no longer has is skipped,
  as today (`src/segmented.rs:1334`). A read error is `Err`, and the engine
  discards its accumulators and uses the per-series path, as it does on
  `None` today; nothing is emitted before the scan ends, so the result is the
  same;
- `ScanChunk::batches()`: per batch, the arrow arrays `ts` (`UInt64Array`),
  `duration` (optional), and per column `values` (`UInt64Array`), `begin`
  (`Int64Array`, optional) and `width` (`UInt64Array`, optional), with the
  column's rows mapped to series: one series for a wide column, a series
  index per row (`u32::MAX` for an occupant that did not match) for a long
  column. Rows outside `[start_ns, end_ns]` or with a null `ts` or value are
  the engine's to skip, as today;
- `ScanChunk::rest_start()`: the earliest catalog start of every segment not
  yet returned; `None` if one of them has no span (early finish is then off,
  as today) and after the last chunk.

`resolve_window(ts, begin, width, duration)` (today
`metriken-query/src/parquet.rs:2762`) is a public storage function, because
reading a window from those columns is a rule of the storage format.

The engine borrows the arrays, so the accumulators read them directly, as
`grid_rates` does now. `RecordBatch` and `ArrayRef` are `Send + Sync`, so the
partition threads can share one chunk.

The accumulators require each series' samples in increasing time. A series
has at most one column per segment, so this holds when segment order is time
order. Both archive catalogs keep segments in time order, including a live
long-table tail. Each reads unsealed WAL rows `ORDER BY ts` (dendro 0.3.4
`archive.rs:1579`, rezolus `crates/rez/src/rez_sqlite.rs:1038`). Its WAL
table's primary key includes `ts`, so no two rows of one table share a
timestamp. One long WAL row is one tick for every occupant. For
`InMemorySegments` and readers opened from bytes, segment order is the
caller's contract, as today.

### What stays in the engine

The batched rate path becomes an engine function over a `CounterScan`:
`SeriesRate`, `Grid`, the partition assignment (it depends on group sizes),
the per-partition threads over each chunk, `Grouped`/`Slot`/`Compact`,
`GroupFlush`, `earliest_point`/`points_before`, the early-finish lag rule,
`DisplaySink`, `BucketReducer` and `scalar_point`. Everything else the engine
computes (`CounterGridRate`, `CounterPairwiseRate`, the gauge and histogram
operators, aggregation, `display_from_result`) already reads through the
data-returning methods and does not change.

### The archive reader

`ArchiveReader` is a storage type, and its `MetricsSource` implementation
(`metriken-archive/src/reader.rs:1794`) moves to query whole (the trait is
query's, so the orphan rule allows it). Today `ArchiveReader` holds a
`SegmentedParquetReader` per table (`reader.rs:63`) and builds a
`UnionMetricsSource` per query (`reader.rs:1581`). In storage it holds a
`SegmentedSource` per table, and the implementation in query builds the
wrapper over the routed source. A `QueryEngine` is one `Arc<dyn DataSource>`
(`src/promql/mod.rs:261`), so building one per query costs an `Arc` clone, as
`MemoryStore` already does per call.

Routing moves with the implementation: it parses the query with
`referenced_metrics` and asks storage for the tables holding those names.
Today `owners` (`reader.rs:1492`) takes the query string and parses it; in
storage it takes the names. Storage exposes what the implementation reads
from `ArchiveReader`'s private state today: each table's name catalog, its
recording, and its source. The cross-cadence choice of evaluation timestamps
(`ArchiveReader::cross_cadence_eval_timestamps`, `reader.rs:1726`) is query
policy and moves with it.

When rezolus's `crates/rez` becomes storage's `rez` feature (step 5 below),
`RezReader` is a storage type, and rezolus can no longer implement
`MetricsSource` for it (E0117). Its implementation only forwards to the
`ArchiveReader` it wraps, so it moves into query behind a `rez` feature.
`LiveReader` (`crates/rez/src/live.rs`) is used by rezolus's viewer
(`src/viewer/follow.rs`, `live.rs`, `mod.rs`), so it moves from `crates/rez`
into the rezolus binary with its implementation (superseded 2026-10-12: live
mode moves into `metriken-viewer`, so `LiveReader` goes there, behind its
`server` feature; see [metriken-viewer](2026-10-12-metriken-viewer.md),
"Crates"). `FileId` and `open_file`,
which `crates/rez/src/catalog.rs` uses to reopen and `LiveReader` uses to
open, move to storage, and `FileId::of` becomes public.

### What callers change

These follow from the crate boundary, and the re-exports do not cover them:

- `ArchiveReader::eval_timestamps_for` (`reader.rs:1020`) becomes a function
  in query, `metriken_query::eval_timestamps_for(&ArchiveReader, ..)`.
  rezolus calls it through `RezReader`'s `Deref` four times in two tests
  (`crates/rez/src/reader.rs`).
- Every `metriken_archive::` and `metriken_segment::` import becomes
  `metriken_storage::`, through `metriken-archive` 0.4.0 and
  `metriken-segment` 0.2.0 in the meantime.

### Left alone

Kept as they are through path step 2, so the gate compares the same
algorithm:

- a chunk is decoded only after the previous chunk has been computed (no
  prefetch);
- early finish applies only to grouped display queries;
- a plain `ParquetReader`, any `ParquetBuilder` composition (including
  `ArchiveReader::composition_sources`) and `MemoryStore` never take the
  batched path, because only `SegmentedSource` implements it. With the scan,
  `FileSource` can implement `counter_scan` as one segment.

## Order of work

All of it is one release; nothing is published before the last PR. The
release is `metriken-storage` 0.1.0, `metriken-query` 0.35.0,
`metriken-archive` 0.4.0 and `metriken-segment` 0.2.0 (both re-exports),
`metriken-model` 0.1.1 (the cost meters) and `metriken-exposition` 0.21.6 (no
longer depends on `metriken-segment`). rezolus builds and tests each step
against the branch through `[patch.crates-io]`.

1. The scan inside `metriken-query`: define `CounterScan` and `ScanChunk`,
   implement it for `SegmentedSource` and `UnionSource`, and rewrite
   `grid_rates` as an engine function over it. No file moves. Adds the
   gate's query probe as an ignored test
   (`metriken-archive/tests/display_peak.rs`) and the dashboard probe to
   rezolus on the pinned branch. The gate runs here, because this is the only
   step that changes the hot path.
2. `metriken-archive` renamed `metriken-storage`; metriken-segment's tables
   moved in.
3. The `DataSource` halves and the modules under "What moves" moved to
   storage; `ArchiveReader`'s `MetricsSource` implementation and routing in
   query; the re-exports.
4. `MsgpackToParquet` from `metriken-exposition`. Moved to path step 3 (see
   "As built").
5. rezolus's `crates/rez` as feature `rez`, without `caller_rows`: all of it
   except `RezReader` and `LiveReader` (see "As built").
6. Writers take model rows. The writer's dependency is done; the
   `StreamDecoder` round trip is deferred (see "As built").
7. The gate again on the result, then the release.

Steps 2, 3 and 5 move about 15,000 lines of `metriken-query` and the 5,000 of
`metriken-archive`, mostly without changing them apart from the visibility
and test moves above; that size follows from the crate boundaries the plan
chose.

## As built

Branch `refactor/metriken-storage` on step 1 (#249). The order above changed
as follows. The first, second and fourth changes were forced by the crate
graph; the rest were choices.

- `metriken-storage` started as `metriken-segment` renamed, not as
  `metriken-archive`. `metriken-query` depends on `metriken-segment` and
  `metriken-archive` depends on `metriken-query`, so the segment tables could
  not move into the archive crate before the archive stopped depending on the
  engine. The archive moved in last.
- The row cost meters (`group_approx_bytes`, the WAL row meters and the slot
  sizes) moved to `metriken-model` first: `metriken-exposition` defined
  `group_approx_bytes` and took the slot sizes from `metriken-segment`, which
  would have been a cycle once storage's writer depended on exposition.
- The writer (`write`) depends on `metriken-model`, not `metriken-exposition`
  and `metriken`; it only used the model types exposition re-exported.
  `stream` (`FrameProducer`) still depends on both and moves to exposition
  with the stream route (path step 3).
- `MsgpackToParquet` stays in `metriken-exposition` for this release. While
  storage's `stream` depends on exposition, exposition cannot depend on
  storage to re-export it. It moves with path step 3.
- The decode and re-encode round trip in `StreamDecoder` stays: removing it
  changes the public `StreamedGroup`, which rezolus's recorder matches on, for
  a recorder CPU saving not yet measured.
- `fixtures` stays in `metriken-query`; it only builds parquet files, and the
  query tests and benches use it.
- `metriken-query`'s `ingest` reads `metriken-model`, so no feature of
  `metriken-query` pulls in the `metriken` registry.
- Unit tests that open a wrapper or query through the engine are in
  `metriken-query`'s modules; tests of storage internals alone are in
  `metriken-storage`. `metriken-storage` has a path-only dev-dependency on
  `metriken-query` for its integration tests (the archive's), which link the
  same `metriken-storage` as `metriken-query` does; a unit test would not.
  `display_peak.rs` and `long_rewrite.rs` are among them, in
  `metriken-storage/tests`.
- `metriken-segment` 0.2.0, like `metriken-archive` 0.4.0, re-exports
  `metriken-storage`.
- All of rezolus's `crates/rez` moved behind storage's `rez` feature: the
  container (v1/v2 tar, the v3 SQLite `RezDb` with its whole schema), its
  `Catalog`, format detection, opening by content (`rez::open`), the rewrite
  tooling, parquet ingest, the seal policy and the row wire; with `write`
  the v3 writer and the `.rez`-to-dendro conversion; with `test-support` the
  tar fixture writer. The writers read `metriken-model` types, so no
  registry. `RezReader` and `LiveReader` stay in rezolus: they implement
  `MetricsSource`, which is `metriken-query`'s, so storage cannot. The
  `caller_rows` identity index is dropped: a `.rez` written by
  `record --stream` (rezolus 5.21.0 to 5.26.0) opens with slot columns
  labelled as each segment was built, and a warning per indexed table. Where
  members carry their labels, which is what released agents wrote, reused
  slots still split; an index-only archive would not. A
  `RezDb` split into read and write halves was considered and not done: the
  write half would have needed a hidden accessor to the connection, and the
  schema would have had two owners.
  Update 2026-10-22: metriken-storage 0.5.0 removes the writers (the v3
  writer, the tar writers, the rewrite tooling, parquet ingest, the seal
  policy and `test-support`); `rez` reads, and with `write` converts a v3
  `.rez` to dendro. `RezDb` is now read-only outside this crate's tests,
  which keep its inserts to build fixtures (`chore/no-rez-writers`).

rezolus main with `metriken-archive` 0.4 and `metriken-segment` 0.2 builds
against the branch and passes its tests after changing the four
`eval_timestamps_for` calls to the free function. With `crates/rez` reduced
to `RezReader`, `LiveReader` and re-exports of storage's `rez` modules, it
builds, passes its tests (41 left in `rez`; 174 moved, the identity-index
ones removed) and builds for wasm32.

The step 1 memory saving on the long table (about 45 MB) is not stable across
builds. In one session, five runs of each build in each saved set
(`ab-scan-1.txt`, `ab-scan-2.txt`) put step 1 at 333 to 360 MB; two later
builds whose changes do not touch the query path measured 387 to 413 MB, and
another 356 to 358 MB (neither saved). I don't know the cause; allocation layout
is my guess, unverified. Under the gate's rule every build passes on this
measure: each range overlaps 0.34.7's (384 to 405 MB in
`baseline-0347.txt`'s five runs; 382 to 409 MB across all fifteen 0.34.7
runs).

## Gate result

Run 2026-10-10 on the final branch against 0.34.7, alternating, five runs
each (`~/rezolus-bench/gate-queries.txt`, `gate-dash.txt`):

| measure | 0.34.7 median [range] | final median [range] |
|---|---|---|
| long table peak | 389 MB [380-410] | 401 MB [394-403] |
| long table time | 2.47 s [2.42-2.53] | 2.41 s [2.39-2.42] |
| per-CPU peak / time | 55 MB / 70 ms | 55 MB / 70 ms |
| wide table peak | 1,451 MB [1,353-1,496] | 1,475 MB [1,369-1,604] |
| wide table time | 4.19 s [4.17-4.25] | 4.15 s [4.10-4.15] |
| dashboard section time | 13.5 s | 13.5 s |
| dashboard summed `query_range` time | 130.1 s | 129.5 s |
| dashboard peak footprint | 2,304 MB [2,285-2,332] | 2,505 MB [2,479-2,523] |

Results: `long.dendro` and `metrics-9.6h.dendro` byte-identical, 0.34.7
repeatable on both; `wide.dendro` not repeatable on 0.34.7 (9.88e-16 between
its runs), the final within 9.79e-16 of it. Every measure passes except
dashboard peak footprint, +8.7% with no overlap.

The footprint difference is not data the code holds. After `/cgroups`, where
the dashboard's footprint jumps, `heap -s` shows the same live heap in every
build: 0.34.7 2,089.1 MB in 7,134,500 allocations, the final 2,088.0 MB in
7,130,319, repeatable to a fraction of a MB. What differs is how much freed
memory macOS's allocator still counts in the footprint (`MALLOC_SMALL`
dirty) and how much it has marked reclaimable: one 0.34.7 run at 2,230 MB
dirty and 757 MB reclaimable peaked at 2,582 MB, another at 2,004 and 975 MB
peaked at 2,336 MB. Two builds of the same source (one built just before
step 5, one from the final commits with storage's `rez` module not compiled)
differed by about 200 MB on every run with identical live heaps
(2,087.96 MB). Peak footprint on this host varies by about 250 MB with when
the allocator returns freed pages, in any build.

The owner granted an exception for this release on 2026-10-10, without
changing the gate: the next step is to be judged as written, and the owner
asks that each change be a clear win. Live heap after the dashboard load
(`~/rezolus-bench/dash-snapshot.sh`) repeats to within 0.05 MB and is the
measure to add; reducing allocator churn during `/cgroups`' concurrent
queries is what would move peak footprint.

## GO / NO-GO

The archives are under `~/rezolus-bench` on the author's host. They derive
from one 9h37m56s rezolus recording (a `.rez`, converted with
`rezolus recording upgrade --to dendro`):

- `metrics-9.6h.dendro`: the whole recording, 5,874 segments; its per-task
  table is wide;
- `long.dendro` and `wide.dendro`: that per-task table
  (`cpu_usage/cpu_usage_task`, 6,644 tasks) alone, rewritten long and wide by
  `metriken-storage/tests/long_rewrite.rs`.

The queries are #241's. `display_peak.rs` opens the archive's first
recording with a 16 MiB `BufferPool` and runs each through
`query_range_display_opts` over the full range at step 1 s and budget 500:

| archive | query |
|---|---|
| `long.dendro` | `sum by (comm) (irate(task_cpu_usage[5s]))` |
| `metrics-9.6h.dendro` | `sum by (id) (irate(cpu_usage[5m])) / 1000000000` |
| `wide.dendro` | `sum by (comm) (irate(task_cpu_usage[5s]))` |

The dashboard load is `rezolus view metrics-9.6h.dendro` with a Playwright
probe that visits every section and scrolls until no request has been issued
for 5 s. It measures the wall time from the first `/api/v1` request to the
last response, the sum over `/api/v1/query_range` requests of response end
less request start as Playwright reports them, and the peak footprint of the
`rezolus view` process.

The candidate and `metriken-query` 0.34.7 run alternately on the same host,
five runs each, on every query and the dashboard load. The first run of each
build saves its serialized `DisplayResult`. 0.34.7 is repeatable on a query
when the results of two of its runs are byte-identical (`cmp`); this needs a
second saved 0.34.7 run, which `run-ab.sh` does not make. Where it is
repeatable the candidate's result must be byte-identical to 0.34.7's; where it
is not, each number must be within 1e-14 relative of 0.34.7's (45 to 90 units
in the last place). A grouped query over a wide table is not repeatable: a
segment's planned columns are iterated from a `HashMap`, so the order a group
sums its series changes between processes. On `wide.dendro`, three 0.34.7
runs differed pairwise in 953 to 968 of 358,169 numbers, by at most 1.08e-15
relative; step 1 and the storage branch against 0.34.7 measured 8.2e-16 to
1.16e-15. The bound is about nine times the largest of those, so a
summation-order difference passes with margin.

The measures are each query's time and peak footprint, and the dashboard's wall
time, summed `query_range` time and peak footprint. A measure fails when the
candidate's median is more than 5% worse than 0.34.7's and the two builds'
min-to-max ranges do not overlap; otherwise it passes, including when the
candidate is better. GO for the release when every measure passes and every
result passes the check above.

Overlap counts as a pass because the 0.34.7 runs on 2026-10-09 spread more
than 5% on three measures: `wide.dendro` peak footprint 1,339 to 1,513 MB,
`long.dendro` peak footprint 384 to 405 MB, and `long.dendro` time 2.52 to
2.92 s. On those measures five runs cannot tell a difference smaller than the
spread from noise, and a regression of that size would pass. Both rules
decided 2026-10-09.

NO-GO for the scan if the engine cannot read the arrays without copying them or
cannot keep the per-partition threads over a chunk, or if step 1 of the order of
work builds but misses the gate. In that case `counter_grid_rates` stays a
storage method that takes a sink trait defined in `metriken-storage` and
implemented by the engine, which keeps the computation in the engine but leaves
a callback across the crate boundary; it is measured against the same gate.
