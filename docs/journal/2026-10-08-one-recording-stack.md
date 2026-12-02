# One recording stack for every metriken producer

**Status:** OPEN. Plan opened 2026-10-08. Path steps 1 to 3 built and
released by 2026-10-11 (metriken-model; metriken-storage and metriken-query;
the stream route). The rezolus agent, cachecannon and llm-perf (on main
since 2026-10-12) serve the stream. Step 4 (`metriken-recorder`) was next on 2026-10-12; the crate was at 0.16.0
on 2026-12-02.
Correction 2026-12-02: rezolus's readiness entry (rezolus
`docs/journal/2026-10-08-6-0-release-readiness.md`), decision 8 (2026-11-05),
narrowed 6.0.0 to path step 4 plus the step 5 work merged by then. Steps 5
(rest), 6 and 7 and the decision 7 follow-ups come after 6.0.0. The
2026-10-12 plan below, which releases 6.0.0 after steps 4 to 7, is superseded.
Decided 2026-10-12: rezolus's 5.x line stays on its own dependencies and
recorder; rezolus 6.x writes `.dendro` only (`.rez`, parquet and raw output
are removed; reading them stays), so `metriken-recorder` writes `.dendro` only
and an agent older than 5.21.0 is refused by 6.x, replacing the rezolus
entry's decision 1; rezolus 6.0.0 was to be released after steps 4 to 7 and the
follow-ups listed in step 7 (superseded by decision 8, see the correction
above); rezolus's sampler sections become a section
template the agent sends in its handshake, expanded by `metriken-dashboard`,
replacing the planned `rezolus-dashboard` crate (viewer entry, Q12). Decided
2026-10-08:

- recording, exposition and viewing converge on one stack, and per-project
  recorders and viewer implementations are retired as their projects move;
- the stack is metriken crates (below), named for what they do with metriken
  data rather than for dendro, which stores that data without reading it;
- only the producer side depends on the `metriken` registry; everything
  downstream depends on a data model crate with no `metriken` dependency
  ("Structure" below);
- applications own their dashboard templates, and the viewer loads a template
  from the archive;
- consumers outside Rust get readers in their own languages, not a parquet
  export with one schema.

Related entries opened the same day: rezolus
`docs/journal/2026-10-08-6-0-release-readiness.md`, systemslab's journal
entry on dendro artifacts (systemslab is a private repository), cachecannon
and llm-perf
`docs/journal/2026-10-08-dendro-recording.md`. This continues
[a high-cardinality metrics stack](2026-09-28-high-cardinality-stack.md),
which moved the segment format, the archive reader and writer, and the
stream's frame encoder out of rezolus.

## Goal

A program instrumented with metriken records, exposes and is viewed the same
way as the rezolus agent: it serves dendro's replication stream, a recorder
records it into the same `.dendro` as the hosts it runs on, or it records
itself, and one viewer reads the result with the dashboard the program
supplied.

## Today

Each producer that records carries its own copy of the same pipeline: a
snapshot timer that appends msgpack to a temporary file and converts it to
parquet at exit through `metriken_exposition::MsgpackToParquet`, a `/metrics`
Prometheus endpoint, and sometimes its own viewer.

| Producer | metriken / exposition | Records | Serves | Views |
|---|---|---|---|---|
| rezolus agent | 0.11 / 0.21, metriken-archive 0.3 `stream` | — (the recorder records it) | `/metrics/stream`, `/metrics/binary` | `rezolus view` |
| cachecannon | 0.9 / 0.16 | parquet at exit (`src/admin/mod.rs`, `run_parquet_recorder`) | `/metrics`, `/metrics/binary` | `cachecannon view` (metriken-query 0.9, parquet only) |
| llm-perf | 0.8 / 0.14 (git rev `98db358`) | parquet at exit (`src/snapshot.rs`); runs `rezolus record` to capture the server under test (`src/server_metrics.rs`) | `/metrics` with percentile gauges (`src/admin.rs`) | rezolus template `llm-perf.json` |
| rpc-perf | 0.8 / 0.14 | parquet (`src/output/mod.rs`) | `/metrics` with percentile gauges | — |
| an internal service | 0.9 / 0.16 | — | `/metrics` | — |

Three things follow from this:

- A load generator's recording is a separate file with no acquisition
  windows, joined to the host recordings afterwards by
  `rezolus recording combine`.
- A Prometheus scrape of these producers gets histograms as quantile gauges,
  which the viewer cannot turn back into distributions.
- `metriken-core` declares `links`, so a dependency graph holds one
  metriken-core version. metriken 0.11, which metriken-archive 0.3 uses, is on
  core 0.3; metriken 0.9 is on core 0.2 and 0.8 on core 0.1. A producer cannot
  write or serve the stream with metriken-archive 0.3 (its `write` and
  `stream` features) until it moves to metriken 0.11: cachecannon from
  0.9, rpc-perf from 0.8, llm-perf off its git dependency (0.8).

## Structure

Decided 2026-10-08, starting from the question of how the crates would be
laid out if only `metriken`, `metriken-core` and `metriken-derive` had to stay.
Each step below is a breaking release where it needs to be: compatibility with
current dependents is not a constraint.

### The rule

Only the producer side depends on the `metriken` registry. Everything
downstream depends on `metriken-model`, which has no `metriken` dependency.
Three workarounds in the current tree come from the absence of this rule:

- `metriken-core`'s registry declares a `linkme` distributed slice, which has
  no wasm32 implementation. rezolus's `crates/rez` therefore has a `write`
  feature that the browser viewer turns off, and rezolus CI runs
  `cargo check -p rez --no-default-features --target wasm32-unknown-unknown`
  so that no `metriken` type reaches the read path.
- systemslab depends on rezolus's `rez` crate with `default-features = false`
  to avoid linking `metriken`.
- A group's schema and acquisition window are defined twice: as
  metriken-exposition's snapshot types and as metriken-segment's copies
  (`schema.rs`, `window.rs`), with a test in metriken-exposition
  (`mirrors_the_producers_encoding_byte_for_byte`) pinning them together.

`metriken-core` declares `links`, so a build holds one `metriken-core`
version. Under the rule only programs that link `metriken`, through
`metriken-exposition`, are held to it. Readers (systemslab, the WASM viewer,
the Python bindings) are not.

### Dependency graph

Each crate and what it depends on:

- `metriken-types`: nothing in metriken.
- `metriken-core`: `metriken-types`. `metriken`: `metriken-core`,
  `metriken-types` (for `UID_LABEL`).
- `metriken-model`: `metriken-types`.
- `metriken-exposition`: `metriken`, `metriken-model`, dendro (feature
  `stream`).
- `metriken-storage`: `metriken-model`, arrow, parquet; dendro (feature
  `dendro`, the default) and rusqlite (feature `rez`), with no `dendro?/…`
  references, so a producer using only the `parquet` feature (parquet at exit)
  does not compile SQLite.
- `metriken-query`: `metriken-storage`, `metriken-model`.
- `metriken-recorder`: `metriken-storage`, `metriken-model`,
  `metriken-types`, dendro (feature `registry`: `metriken-exposition`, which
  links `metriken`, for a producer recording its own registry).
- `metriken-dashboard`: `metriken-query`, `metriken-storage` (reader
  features only).
- `metriken-viewer`, in `iopsystems/metriken-viewer`: `metriken-dashboard`,
  `metriken-query`, `metriken-storage` (report saving), `metriken-recorder`
  (live mode), all by crates.io version.

rezolus's sampler sections are not a crate: they are a section template the
rezolus agent sends in its handshake, expanded by `metriken-dashboard`
(decided 2026-10-12, viewer entry Q12; this list named a `rezolus-dashboard`
crate until then).

Four of these edges need explaining:

- `metriken-types` sits below `metriken-core` and holds what the registry
  writes and readers interpret: the acquisition window (`Window`, moved from
  `metriken-core`'s `src/window.rs`) and the slot-identity label key
  (`UID_LABEL`, `__uid__`, moved from `metriken`'s `group::identity`, and today
  also written as a string literal in metriken-archive's writer (`writer.rs`)
  and in metriken-segment's and metriken-query's tests). `metriken-core`
  re-exports `Window` and `metriken` re-exports `UID_LABEL`, so
  `metriken::Window` keeps its path and there is one type with no conversions.
  `Window` takes the union of today's derives (core's, with optional serde, and
  metriken-segment's `PartialOrd`, `Ord`, `Hash`).
- `metriken-model` must not depend on `metriken-core`: core declares
  `links = "metriken-core"` and its registry's `linkme` slice, which has no
  wasm32 implementation. A breaking model release needs a new
  `metriken-exposition` but not a new `metriken-core`, so it does not force a
  producer onto a new `metriken`.
- `metriken-storage` is below `metriken-query`. Today the order is reversed:
  `metriken-archive`'s reader implements `metriken_query::MetricsSource`, uses
  `ParquetReader`, `UnionMetricsSource` and the long-table relabel from
  metriken-query, and parses PromQL (`referenced_metrics`) to route a query to
  tables; `ParquetReader` holds a `QueryEngine`; and the segmented reader's
  `grid_rates` computes rates, `by()` groups and display decimation while it
  reads each segment (#237, #241). The fix keeps that streaming and puts the
  computation in the engine. Storage defines a public scan: for a metric, a
  label filter and a time range it returns the matched series with their
  labels, a per-segment plan (which columns, and which occupants of a long
  table, hold each series, and which segments each series appears in), and a
  time-ordered stream of decoded column chunks (arrow arrays: timestamps,
  values, the acquisition-window columns, `duration`). Every container
  implements the scan. The engine runs the rate, grouping and display
  accumulators over the stream and ends a series once the plan says no later
  segment holds it, so neither side materializes a whole series. Routing a
  query to tables moves into the engine. The scan must not return whole
  series, as today's `pub(crate) DataSource` methods such as `counters(name)`
  do; that would undo #241. `metriken-query` is the
  engine over that trait, and `MetricsSource` (engine plus data) is assembled
  there: a consumer opens a file through `metriken-query` (`open(path)`, or
  from a storage reader) and gets something it can run PromQL on, so
  consumers depend on both crates.
- `metriken-exposition` depends on dendro only behind a `stream` feature,
  for the frame types. dendro bundles SQLite (`rusqlite` with `bundled`,
  `links = "sqlite3"`). An optional dependency that no feature enables stays
  out of the lockfile, so producers that do not serve the stream are not
  affected. A weak feature reference (`dendro?/feature`) would bring it into
  resolution and is not used; that is how systemslab came to stub
  `sqlx-sqlite`. dendro should also make SQLite optional, so the wire codec
  builds without it for producers that do serve the stream.

### Crates

| Crate | Holds | From |
|---|---|---|
| `metriken-types` | What the registry writes and readers interpret, and nothing else: `Window` (the acquisition window) and `UID_LABEL` (`__uid__`). No dependencies beyond optional serde; builds for wasm32. | `metriken-core`'s `Window`; `metriken`'s `group::identity::UID_LABEL` |
| `metriken-model` | Everything about rows, as plain types with no `metriken` dependency: source identity (labels, producer epoch), group snapshots and their schemas, metric descriptions, histogram configuration, occupants (labels keyed by `metriken-types`' `UID_LABEL`), the row types (`WalGroupRow`, `WalLongRow`, `LongOccupant`, `Occupant`, `WalCell`, `WalValue`) and their msgpack encoding and decoding (split out of metriken-segment's `wal.rs` and `occupants.rs`, which also hold parquet materialization), which are both the WAL and the stream rows, and decoding of the V1, V2 and V3 snapshots that raw recordings hold. Re-exports `metriken-types`. Builds for wasm32. Tables (arrow, parquet) are not here, so producers do not compile them. | metriken-exposition's snapshot types; metriken-segment's `schema` and row types (its `window.rs` copy is deleted in favour of `metriken-types`' `Window`) |
| `metriken-exposition` | The producer side: registry to model (the snapshotter and group builder), Prometheus text, msgpack, and the stream route behind feature `stream` (piece 1). The only crate here that depends on `metriken`. | itself; `metriken-archive`'s `stream` module |
| `metriken-storage` | Everything about tables and files: the arrow/parquet layouts (wide, long, occupant streams), turning rows into segments (`materialize_wal_tail`), the containers as features (`dendro`, the default; `rez`; `parquet`, single files, including `MsgpackToParquet`), the public data-access trait, the column readers, the long-table relabel, writers behind `write` (including staging streamed rows, `StreamDecoder`), and opening a file by its content. | `metriken-archive` (renamed); metriken-segment's tables; rezolus's `crates/rez` without its `caller_rows` identity index (`indexed.rs`), which only 5.x's preview `record --stream -o .rez` wrote; `metriken-query`'s column readers (the `DataSource` halves of `ParquetReader`, `SegmentedParquetReader` and `UnionMetricsSource`: `FileSource`, `MultiParquetSource`, `LazySource`, `SegmentedSource`, `UnionSource`, `MemoryStoreInner`) and `long`; the `MetricsSource` wrappers stay in `metriken-query`; metriken-exposition's `MsgpackToParquet` |
| `metriken-query` | The PromQL engine over storage's data-access trait, including routing a query to tables. `ingest` forwards to storage's, where `MemoryStore`'s snapshot loading reads model types, so `metriken-query` no longer depends on `metriken`. | itself, without the column readers |
| `metriken-recorder` | Sources to storage: a stream subscription, a Prometheus scrape (one acquisition group per scrape), the process's own snapshots handed over directly. Reconnects, restart metadata, several sources in one archive, `.dendro` output (6.x writes no other container). Serves rezolus's 6.x line; 5.x keeps its own recorder (decided 2026-10-12). | rezolus `src/recorder` (`stream.rs`, `prometheus.rs`, `restart.rs` and the orchestration in `mod.rs`) |
| `metriken-dashboard` | The dashboard model: sections, groups and plots from a source, templates read from source metadata, and the expander for section templates (schema 1: conditions on the metric catalog, repetition over label values). Released with `metriken-query`. | rezolus `crates/dashboard` without its sampler sections, which become the rezolus section template that the agent sends (viewer entry, Q12); `crates/dashboard` itself stays in rezolus, unpublished, until systemslab has moved |
| `metriken-viewer` (in `iopsystems/metriken-viewer`, not this repository) | The viewer as a library: a server router to mount, the chart and UI assets, the WASM exports and the script an application builds its own bundle with, report saving, live mode over `metriken-recorder`. | rezolus `src/viewer`, `crates/viewer`, `crates/report-save` |
| `metriken-py` (later) | Python bindings over storage and query (piece 4). | new |

`metriken-segment` and `metriken-archive` are retired. A 5.x `--stream` `.rez`
(preview, unstable) still opens, with each slot column carrying the labels its
segment was built with rather than split by occupant. `rezolus record` becomes
the CLI over `metriken-recorder`, keeping `-- cmd` (`child.rs`); it writes
`.dendro` only. dendro is unchanged apart from making SQLite optional.

The formats are features of one storage crate rather than three crates
(`metriken-dendro`, `metriken-rez`, `metriken-parquet`) because they share
the table layouts, the data-access trait, the column readers and the
occupant relabel, and opening a file by its content needs all of them in one
place. Removing `.rez` later is deleting a module and a feature in a major
release.

The stream has no crate of its own. Its producer half is in
`metriken-exposition` (feature `stream`), its consumer half in
`metriken-storage`'s writer (`StreamDecoder`) driven by `metriken-recorder`,
and the frame format is dendro's (`replicate::Frame`) carrying
`metriken-model` rows.

Decided 2026-10-12 (Q1 of the [viewer entry](2026-10-12-metriken-viewer.md)):
`metriken-dashboard` lives in this repository and is released with
`metriken-query`, because systemslab and rezolus use it without the viewer
and its `generate_section` takes a `&dyn MetricsSource` that must come from
the caller's `metriken-query`. `metriken-viewer`, with its JS build and
static assets, lives in `iopsystems/metriken-viewer` and depends on the
metriken crates by version. This repository's CI gains the
`metriken-dashboard` wasm32 check and a check that the display wire fixture
is in that crate's package. rezolus's sampler sections stay in rezolus as
a section template the agent embeds and sends under a `dashboard` key in
its handshake (viewer entry, Q12; decided 2026-10-12 after an evaluation
the owner accepted). This supersedes the earlier decision of the same day
(Q2) that they become a `rezolus-dashboard` crate published from rezolus's
release workflow: there is no such crate and no section-provider trait, a
metriken-query change to `MetricsSource` reaches cachecannon and systemslab
after metriken-dashboard and metriken-viewer release with no rezolus
release in between, and cachecannon pins no rezolus prerelease. A sampler
and its section still land in one rezolus commit. Recordings with no
template fall back to the rezolus template in the viewer's registry, and an
archive's template renders by default, the registry only on request (a
viewer flag such as `rezolus view --templates`). rezolus's
`crates/dashboard` stays as an unpublished transitional crate with its Rust
generators until systemslab, its only dependent outside rezolus (by git
tag), has moved to templates: rezolus 6.0.0 ships it with the API systemslab uses unchanged, rezolus CI
compares the template's expansion with the generators while both exist,
and the generators are deleted in a 6.x release after systemslab's entry
lands (decided 2026-10-12, viewer entry Q2).

## Pieces

### 1. A stream route for any registry

metriken-archive's `stream::FrameProducer` encodes a producer's groups as
dendro replication frames and leaves the transport to the caller. It moves to
`metriken-exposition` (path step 3). The rezolus agent supplies the
rest itself (`src/agent/exposition/http`): the HTTP route, the pass timer, the
handshake fields, which groups a subscriber asked for, the long layout for
groups with slots. Each producer that wants the stream would write that again.

Add a helper beside `FrameProducer` that takes a metriken registry, an
interval and the producer's identity (source name, version, dashboard
template) and yields the frames for one subscription, so a producer mounts it
on a route in its own HTTP server. cachecannon's admin server is hand-written,
so the helper cannot depend on an HTTP framework. The rezolus agent moves onto
the helper first.

Acquisition windows: the snapshotter takes a window from
`Metric::value_with_window`, whose default returns none (`metriken-core`
`lib.rs`); only `WindowedLazyCounter`, `WindowedLazyGauge` and
`RwLockHistogram` return one from `value_with_window`, and windowed counter
and gauge groups supply one per entry (`load_with_window`). A producer using
plain counters gets rows stamped per pass and no per-metric window. Whether
that is enough for a load generator's counters is not yet measured.

### 2. A recorder library

`metriken-recorder` records any of three sources into one archive: a process
that serves the stream (the rezolus agent, or any producer using piece 1), a
Prometheus endpoint by scrape, and the calling process's own registry.

- `rezolus record` becomes its CLI.
- llm-perf records the server under test and itself in process, instead of
  running `rezolus record` (`src/server_metrics.rs`), and needs no rezolus
  binary.
- cachecannon records itself in process (cachecannon/cachecannon#176) through
  the same library rather than its own writer.

A source whose `/metrics/stream` handshake opens is streamed, rezolus agent or
not. A rezolus agent that predates the stream identifies itself on `/status` or
its `/` banner, and is refused, with a pointer to a 5.x recorder (decided
2026-10-12, replacing decision 1 of the rezolus entry). Any other
source is scraped (rules in the [recorder
entry](2026-10-12-metriken-recorder.md), Detection). Today `record` streams
only a source it takes for a rezolus agent from `/metrics/binary`; rezolus
adds detection by stream to its own recorder first (rezolus entry, "Endpoint
detection"), and step 4 of the path moves that code.

### 3. Templates travel in the archive

Applications own their dashboard templates, and the viewer loads a source's
template from the archive. Today the templates for cachecannon, llm-perf,
vllm, sglang and valkey live in rezolus (`crates/dashboard/templates/`), so a
change to one needs a rezolus release.

- A producer that serves the stream passes its template to the route helper,
  which sends it in the handshake's `metadata` (decided 2026-10-12, viewer
  entry Q12: a frame after the handshake was the other option, and the
  evaluation there settled on the handshake, since the template is sent
  once per subscription and no dendro frame updates a source's metadata).
  dendro carries the handshake map verbatim (`Frame::Handshake`), and
  dendro's own `Subscriber` stores it as the source's metadata. dendro
  0.4.0 has no frame that changes a source's metadata after the handshake,
  so sending it after the handshake would need a dendro change; the
  handshake form needs none. rezolus's recorder adopts handshake metadata
  since 50075985 (#1447), below the user's, the recorder's and the hook's
  keys.
- The key is `service_queries`, which `rezolus recording annotate --queries`
  already writes into a `.rez` or `.dendro` source's metadata and
  `rezolus recording check` already reads. Templates are the same
  `ServiceExtension` JSON.
- The rezolus agent sends a second key, `dashboard`: its sampler sections
  as a section template (schema 1, a document separate from
  `ServiceExtension`, with conditions on the metric catalog), which
  `metriken-dashboard` expands (viewer entry, Q12). The agent sends no
  `service_queries` today. The full template is estimated at 60 to 95 KB
  minified (about 17 KB gzipped); a rezolus source's metadata grows to
  about 110 KB, since handshake metadata is a `BTreeMap<String, String>`
  and dendro stores `sources.metadata` as uncompressed JSON
  (`insert_source_sql`, dendro `src/archive/sqlite.rs`). A viewer that
  expands schema N is released before any agent sends N, because the
  stream has no negotiation.
- `dashboard` and `service_queries` are independent: a source's section
  template and its KPI sections both render; the fallback registry is
  consulted for each only when the source lacks it (viewer entry,
  "Templates").
- A program recording itself writes its template into its own source's
  metadata.
- A scraped Prometheus endpoint has no handshake. The recorder takes a
  template per endpoint (for example `--endpoint url,template=<file>`) and
  writes it into that source's metadata.
- The viewer reads a source's template from its metadata. Today it chooses a
  template from its built-in registry by source name (for archives, e.g. the
  WASM viewer's `crates/viewer/src/lib.rs`), and that is what changes.
  Parquet recordings carry `service_queries` in their file metadata, and that
  path stays.
- Templates select series by `source` (`{source="vllm"}`), a label a
  `.dendro` series does not carry: a recording's labels are in the manifest.
  Decided 2026-10-12 (viewer entry, Q11): an archive holding several
  recordings from one run opens as one combined view, with recording labels
  usable as series labels, and A/B only on request (`--baseline` and
  `--experiment`, or recordings carrying an `arm` label). Where the labels
  are added (metriken-query's composition or its `route()`), and the other
  open sub-questions, are in Q11. rezolus's backlog item "Multi-source
  single-run recordings open as A/B; templates don't match `.dendro`
  series", which blocks 6.0.0, is closed by this.

### 4. Readers for other languages

A `.dendro` holds wide tables, long tables (one row per tick and occupant)
and the occupant streams that name occupants. Flattening that into one wide
parquet schema would undo the long layout, so it is not offered. Python is the
first language: internal duckdb and polars notebooks, the h2histogram-py
documentation and llm-sim's export all assume rezolus parquet today.

- **Bindings over `metriken-storage` and `metriken-query`** (PyO3, the
  `metriken-py` crate), returning
  Arrow tables. Two calls cover the uses found: a PromQL range query returning
  long-form `(series labels, timestamp, value, lo, hi)`, which is what
  `rezolus mcp`'s `export_query` writes, and a table read returning a table's
  rows with occupant labels joined. The archive logic stays in one place.
- **A reader written in Python** against dendro's `FORMAT.md` (SQLite plus
  parquet segment blobs) has no Rust dependency, but has to reimplement the
  long-table relabel, the occupant join and the WAL tail.

Recommended: bindings.

### 5. One viewer

`metriken-viewer` and `metriken-dashboard` replace rezolus's viewer crates and
`cachecannon view`'s own dashboards. `rezolus view` and `cachecannon view`
mount the same library. rezolus moves before 6.0.0 is tagged, and a
cachecannon branch is on the released crates by then (decided 2026-10-12; it
was planned for after, because the viewer is the part of rezolus changing
fastest). Superseded 2026-11-05: rezolus readiness decision 8 puts this step
after 6.0.0. systemslab, which today vendors rezolus's chart code at a rezolus
revision and takes `dashboard` from a rezolus git tag, moves to
`metriken-dashboard` and `metriken-viewer`'s assets, with the rezolus
template registered in its registry (viewer entry, Q7), after rezolus 6.0.0,
in its own entry (viewer entry, Q9). `cachecannon view` reads
`.dendro` before then through its metriken bump (cachecannon entry).

### 6. What stays

`MsgpackToParquet` moves to `metriken-storage` (feature `parquet`), and every
reader keeps reading parquet. A producer's parquet-at-exit path stays as an
option for one release after the producer records through `metriken-recorder`
(cachecannon step 4, llm-perf step 7). New work does not add per-project
recorders or viewers.

## GO / NO-GO

GO for each piece when:

1. **Stream route:** the rezolus agent, cachecannon and llm-perf serve the
   stream through the helper with no frame code of their own.
2. **Recorder library:** `rezolus record` is a CLI over `metriken-recorder`
   with its tests passing, and one llm-perf run records the server under test
   and llm-perf into one `.dendro` in process, with llm-perf's latencies as
   native histograms.
3. **Templates:** `rezolus view` on an archive from one run holding an
   agent and a producer opens one combined view and shows the producer's
   dashboard from the template in the archive, with no template for it in
   the viewer, and the template's `source` matchers select the producer's
   series.
4. **Python bindings:** the bindings return the same values as
   `rezolus mcp query` on rezolus's compatibility fixtures (rezolus entry).
5. **One viewer:** `cachecannon view` and `rezolus view` show the same
   dashboard for the same archive from `metriken-viewer`.

NO-GO for the stream route if it cannot be written without an HTTP framework
dependency or without a per-producer timer. In that case it is recorded here
with the reason, and the producers stay on Prometheus scrape, which the
recorder supports.

## Path

Each step is a release of the crates it touches; rezolus (its 6.x line; 5.x
stays on its own dependencies, decided 2026-10-12), systemslab, cachecannon
and llm-perf move when they adopt it. For users of the `rezolus` binary the
CLI, the files it writes and reads, and the wire stay the same, apart from the
changes each step's entry names (the stream's metriken wire names in step 3;
detection by stream, handshake identity, `.dendro`-only writing in `record`
and hindsight and the refusal of agents older than 5.21.0, in step 4; Save as
Report's and the `recording` subcommands' writers, in the rezolus 6.0 entry); rezolus's own tests (including the compatibility fixtures in the
rezolus entry) check that across each step. Library users (systemslab's `rez`
and `dashboard` pins) change imports when they bump, or, where a step
re-exports what it moves, in the release after.

1. **`metriken-types` and `metriken-model`.** Move `Window` from
   `metriken-core` and `UID_LABEL` from `metriken` into `metriken-types` (a
   minor release of each, which re-export them). Move the snapshot types, the
   row types and their encoding from `metriken-exposition` and
   `metriken-segment` into `metriken-model`. The pinning test goes, because
   there is one type. The V1/V2/V3 snapshot decoding moves without a behaviour
   change, checked against metriken-exposition's snapshot tests and rezolus's
   raw-recording tests (V2 today; the rezolus entry adds V3).
2. **`metriken-storage` and `metriken-query` over it, in one release.** Rename
   `metriken-archive`; move in metriken-segment's tables, metriken-query's
   column readers and long-table relabel, `MsgpackToParquet`, and rezolus's
   `crates/rez` (feature `rez`, without `caller_rows`). Define the scan, move
   the rate, grouping and display accumulators onto it in the engine, and move
   query routing into the engine; `ingest` reads model types. The writer
   depends on model types, not the `metriken` registry; the
   decode-and-re-encode round trip in `StreamDecoder` is deferred (see the
   storage scan entry). The two crates release together because the readers
   cannot leave the engine's crate until the engine reads through the scan.
   Design and gate: [the storage scan](2026-10-09-storage-scan.md).
3. **The stream route** in `metriken-exposition` behind `stream` (piece 1),
   and dendro with SQLite optional. The rezolus agent is the first user,
   cachecannon the first outside one. `MsgpackToParquet`, which stayed in
   exposition in step 2, moves to storage here, and `GroupBuilder` learns
   `HistogramGroup` for llm-perf. The wire takes neutral names. Design and
   gate: [the stream route](2026-10-11-stream-route.md).
4. **`metriken-recorder`** from rezolus's recorder (piece 2), with detection
   by stream. rezolus's `record`, `hindsight` and live viewer use it on the
   6.x line only (decided 2026-10-12: 5.x keeps its own recorder); then
   llm-perf records in process. Design and gate:
   [metriken-recorder](2026-10-12-metriken-recorder.md).
5. **Templates in the archive** (piece 3): the route helper sends the
   template in the handshake (the recorder adopts handshake metadata since
   step 4), and the viewer reads `service_queries` from a source's
   metadata. Path step 5 reserves the `dashboard` key and adds it to the
   lookup order. Step 1 of the viewer entry defines schema 1, builds the
   expander, converts the sections and makes the agent send them; the
   first agent release that sends a template is not released before a
   viewer that expands it (viewer entry, Q12 and "Templates"). A multi-recording archive from one run opens as
   one combined view, with recording labels as series labels and A/B only
   on request (viewer entry, Q11).
6. **`metriken-py`** (piece 4), before any consumer outside Rust gets
   `.dendro` by default. Design and gate: [metriken-py](2026-10-12-metriken-py.md).
7. **`metriken-dashboard` and `metriken-viewer`** (piece 5), before rezolus
   6.0.0 (decided 2026-10-12: 6.0.0 was to be released after every open step and
   these follow-ups, so its wire, formats and CLI ship complete: stream frame
   size, sending only changed histogram members or sparse buckets; dendro's
   compaction keeping long-layout metadata; whether the route helper refuses
   an interval below its floor; the histogram query path; the storage scan's
   gaps, each kept only if measured a clear win). Superseded 2026-11-05: rezolus readiness decision 8 puts step 7 and
   its follow-ups after 6.0.0. Two metriken-storage
   correctness fixes are also in scope, both found from the code and not
   reproduced ([metriken-py](2026-10-12-metriken-py.md), "A file still
   being written"): `DbSegmentStore::build` reads `segment_meta` and
   `live_wal` as two statements outside one read snapshot, so it loses the
   rows of a seal that commits between them; and `DbSegmentStore::bytes`
   does not compare the `segment_key` it listed, while
   `splice_histogram_streams` drops no overlapping rows, so a segment merged
   by a compaction between listing and fetch can repeat rows. The histogram query path
   had a correctness bug, fixed in a separate patch release: in
   metriken-query 0.36.0, `flush_accum` caps running bucket counts at
   u32::MAX in a `u32` buffer; the quantile and reduce paths read it as
   `CumulativeROHistogram32Ref` and the heatmap differences it directly, so
   `histogram_quantiles`, `histogram_count`/`_sum`/`_mean` and
   `histogram_heatmap` are wrong for any tick or stride whose total exceeds
   2^32 (reproduced 2026-10-12; [metriken-py](2026-10-12-metriken-py.md),
   "Histograms as h2histogram objects"). metriken-query 0.36.1 keeps the
   counts as `u64`; as of 2026-10-12 it is merged (#261) and not yet
   released. The step closes when rezolus is on the released crates and a
   cachecannon branch passes the viewer entry's GO 1; systemslab moves after
   rezolus 6.0.0. The Rust section generators are not deleted in this
   step: rezolus's `crates/dashboard` keeps them until systemslab has moved,
   and a later 6.x release deletes them. Design, gate and the scope decisions (2026-10-12):
   [metriken-dashboard and metriken-viewer](2026-10-12-metriken-viewer.md).
