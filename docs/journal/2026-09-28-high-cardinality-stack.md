# A high-cardinality metrics stack: what belongs in metriken, dendro and rezolus

**Status:** OPEN. Boundaries agreed 2026-09-28. Phases 1–4 done (below):
`metriken-segment` holds the wide layout, the long layout, the occupant
stream and the WAL row format; `metriken-archive` holds the reader and the
writer, which rezolus's `record` and `hindsight` use by default from 6.0.
Phase 5 (slot identity, the group builder, families) is done. Phase 5d,
sending a slot group's membership on the stream as occupant events rather
than as a full schema, is open ([membership as events](2026-09-30-membership-as-events.md)). Every phase lands before rezolus 6.0 (iopsystems/rezolus#1224), which is
then built on this stack rather than moved onto it afterwards (decided
2026-09-28). Status 2026-12-03: phase 5d is built and released (#223, #224;
release #225), so phases 1–5 are done. `metriken-segment` and
`metriken-archive` were folded into `metriken-storage` and
`metriken-model` (#250, #253). The rezolus 6.0 scope is set by
[one recording stack](2026-10-08-one-recording-stack.md), corrected
2026-12-02.

## Goal

Make the storage and query of high-cardinality metrics, meaning groups
whose members come and go, reusable by any metriken-instrumented service,
not only by rezolus.

## Why

rezolus's move to dendro archives produced a design for metrics with many
short-lived members (rezolus `docs/journal/2026-09-25-dendro-archive-layout.md`):

- groups with slots are stored long, one row per tick and occupant;
- each occupant's labels live in a parquet stream beside its table;
- metriken-query 0.31.0 reads long segments (`long.rs`, #165).

Nothing in that design is about hosts. A cache server has the same shape
with its own dimensions: request counters per tenant or per client
connection, hit and miss counts per key prefix, latency per worker thread.
Those members are unbounded in number and come and go, and each needs an
identity. rezolus is one producer, whose members happen to be threads,
cgroups and CPUs.

The code is spread in a way that hides this. The segment format's reader
is here, in metriken-query, but its writer is in rezolus
(`crates/rez/src/rez.rs`, `TableBuilder`/`GroupTableBuilder`). The long
layout's markers and `__occupant__` are here, but the occupant stream that
names occupants is in rezolus (`crates/rez/src/occupants.rs`, rezolus#1315).
The row form of a group snapshot (`WalGroupRow`, rezolus
`crates/rez/src/wal.rs`) is pinned byte for byte against this repo's
`GroupSchema` (`metriken-exposition/src/snapshot.rs:176`) but lives in
rezolus. Slot identity and `__uid__` minting (`SlotIdentity`, rezolus
`src/agent/identity.rs:277`) are rezolus-only. Another service writing
segments that rezolus's tools could read would need code from both repos.

## The boundaries

The test for where code belongs: a program other than rezolus that wants to
write or read these archives should need dendro and metriken, and nothing
from rezolus.

| layer | owns | knows nothing about |
|---|---|---|
| **dendro** | Storage and transport: sources, streams, segments as opaque bytes, WAL rows, caller rows, retention, compaction, replication. | What a column means. |
| **metriken** | Groups with slots and occupant identity; the row wire form of a group snapshot and the stream protocol; the parquet segment format (wide, long, occupant stream), writing and reading; an archive writer and reader over dendro; the query engine. | Hosts, samplers, and any one application's defaults. |
| **rezolus** | Host telemetry (the BPF samplers and what they measure), the agent binary, recorder and hindsight commands and their defaults (which groups are long, seal sizes, restatement cadence), the viewer, MCP and dashboards, and the legacy `.rez` container and its converters. | How segment bytes are laid out. |

### Crates within metriken

- **`metriken-segment`** (new): the segment format and nothing else.
  - Column conventions: `timestamp`, the window sidecars, metric field
    metadata, histogram lists.
  - The long layout: its markers, the footer occupant list, `occupant`
    and `__occupant__`.
  - The occupant stream: its rows, its label-column encoding, its WAL row.
  - Encode and decode for all three shapes.
  - No storage and no registry dependency, so it builds for wasm32.
- **`metriken-query`**: the query engine and the parquet readers, which
  read through `metriken-segment`. `long.rs` moves out and is re-exported
  for a release.
- **`metriken-archive`** (new): the writer and reader over dendro, and the
  only metriken crate that depends on dendro.
  - Writer: WAL rows become segments; groups with slots are written long,
    with their occupant stream; seal policy; restatements.
  - Reader: a `MetricsSource` over an archive, meaning the catalog, the
    union of a source's streams, and evaluation across cadences. It reads
    through a catalog trait, so rezolus can keep reading `.rez` by
    implementing it.
  - The writer depends on `metriken-exposition`, which depends on the
    registry, which does not build for wasm32 (linkme). So the writer sits
    behind a `write` feature, the pattern rezolus's `crates/rez` uses.
- **`metriken-exposition`**: gains the row form of a group snapshot
  (`WalGroupRow`) and the `/metrics/stream` protocol, so any metriken
  service can be streamed by a recorder.
- **`metriken`**: gains slot identity for fixed-capacity groups, and
  registration ids and families for the dynamic registry (see "Members
  that come and go", below).

## Phases

All before 6.0, in an order that keeps each step building on code that has
already moved, so nothing new is written against a rezolus type and then
moved:

1. **`metriken-segment`.** It starts with the long layout from
   metriken-query and the occupant stream from rezolus#1315, which is held
   so its format code lands here directly. The wide segment writer
   (rezolus `TableBuilder`/`GroupTableBuilder`) moves here too, so every
   shape is written and read in one crate. The check is that rezolus's
   long-table and table-builder tests pass unchanged against the moved
   code.

   Split in two:
   - **1a, done:** the long layout moved from metriken-query and the
     occupant stream's format moved from rezolus#1315. `OccupantLabels`,
     the `ColumnRelabel` that applies an occupant's labels, went to
     metriken-query instead, because it is read-side and uses
     metriken-query's types.
   - **1b, done:** the wide segment writer moved from rezolus's `rez.rs`:
     the table model, parquet encode and decode, both builders and their
     `Cell` input, and the `GroupSchema`/`MetricDesc` mirror and `Window`
     they use. The conversions from `metriken`'s and
     metriken-exposition's types, which rezolus could no longer implement
     under the orphan rule, went to their natural owners: `Window` behind
     metriken-segment's `metriken` feature, the schema in
     metriken-exposition's new `segment` feature, with the tests pinning
     the two schemas to the same bytes and hash. rezolus's table-builder
     and round-trip tests pass unchanged against the moved code, except
     one that read a private builder field, which moved with the builder.
2. **The wire form.** Done, with its scope narrowed by what the code turned
   out to be:
   - `/metrics/stream` has no framing of its own: it sends dendro's
     replication frames, and each row's payload is an encoded
     `WalGroupRow`. So what moved is the row, not a protocol.
   - The row format and the materialization of a WAL tail went to
     `metriken-segment` (`wal`), not metriken-exposition: the browser
     reader materializes tails and cannot depend on exposition. It takes
     any row type through a `WalRowSource` trait.
   - Building a row from a `GroupSnapshot` (`wal_group_row`) and its size
     meter (`group_approx_bytes`) went to metriken-exposition, with the
     test pinning that meter to the decoded row's.
   - Not moved: the group builder (rezolus's `create_v3`, which walks the
     registry into group snapshots) is tied to rezolus's acquisition-group
     registry and sampler attribution. Making it generic is phase 5's
     question (families of metrics), so it moves then, with the
     `/metrics/stream` endpoint. The identity index (`IndexEntry`,
     `SourceIndex`) stays in rezolus: the long layout's occupant stream
     replaces it.
   - rezolus's unused pre-dendro stream framing (`wire::StreamFrame` and
     its codec) was deleted rather than moved.
3. **The archive reader in `metriken-archive`.** The generic parts of
   rezolus's `RezReader` move here: the `Catalog` trait
   (`crates/rez/src/catalog.rs`), the stream union, and cross-cadence
   evaluation. What stays in rezolus is choosing between recordings (the
   A/B slots, `--recording` selectors) and the `.rez` catalog. It comes
   before the writer so the writer's tests read what they write through
   the real reader.

   Done. `ArchiveReader` is `RezReader` moved, and every rezolus reader
   test passes unchanged against it. The seams:
   - The catalog trait has archive-owned row types. Reopening a file is a
     `Reopen` closure the caller supplies, where it had been a path plus
     rezolus's container enum.
   - rezolus's identity index (caller rows written by `record --stream`) is
     read through an `IndexRelabel` hook that rezolus implements. Long
     tables' occupant streams are read by the archive itself.
   - `RezReader` is now a rezolus wrapper that derefs to `ArchiveReader`,
     so rezolus's call sites are unchanged. Recognizing `.rez` v1/v2/v3
     stays in rezolus.
4. **The archive writer in `metriken-archive`** (design:
   [the archive writer](2026-09-28-archive-writer.md)). This is rezolus's 6.0
   step 3: a dendro-backed writer that writes groups with slots long, with
   their occupant stream, and materializes a long table's WAL tail as long.
   rezolus's recorder and hindsight use it with rezolus's defaults.

   Done. The writer passed its gate against the `.rez` writer (in the
   design entry), and rezolus adopted it in stages ending with dendro as
   the default for `record` and `hindsight` (rezolus
   `docs/journal/2026-09-28-dendro-writer-adoption.md`).
5. **Members that come and go, in `metriken`.** Slot identity and `__uid__`
   minting move here for fixed-capacity groups. The dynamic registry gains
   registration ids and families (see below). Design:
   [members that come and go](2026-09-29-members-that-come-and-go.md),
   in three parts landing in order (5a slot identity, 5b the group builder
   and stream frame producer, 5c families), all before rezolus 6.0.0.
   Phases 1–4 don't depend on it: they take occupants from any source.
   5d, [membership as events](2026-09-30-membership-as-events.md): under
   churn, a changed task group resends its whole schema every tick (81% of
   the stream's bytes on a busy host); the stream should carry the long
   form the archive stores, with occupants as events. Open. (Status
   2026-12-03: done, #223, #224, release #225.)
6. **rezolus 6.0** builds on the result: the agent uses metriken's groups
   and identity and its stream endpoint, and the recorder, hindsight and
   viewer use `metriken-archive`.

Each phase lands as its own PR and release. Where a public path changes,
the old one is re-exported for one release.

## Members that come and go: two sources, one output

metriken already registers metrics at runtime. `MetricBuilder::new(name)
.metadata(k, v).build(metric)` (`metriken-core/src/dynmetrics.rs:63`)
registers a metric with its labels, and dropping it unregisters it
(`impl Drop for DynPinnedMetric`, `:276`). A service can create a counter
when a tenant appears and drop it when the tenant leaves. That is the
lifecycle a service's members need. Three things stand between it and the
long layout:

1. **No stable identity per registration.** The registry keys a dynamic
   metric by its address (`key_for`, `dynmetrics.rs:35`), which is reused
   after a free. The snapshotter names columns by position in the metric
   list (`format!("{metric_id}")`, `metriken-exposition/src/snapshotter.rs:68`),
   so a column index means a different metric once members come and go.
   Neither can be an occupant. A registration id that is never reused (a
   counter) can, and it becomes the occupant and `__uid__`.
2. **No grouping.** The snapshotter produces V1/V2 snapshots: one metric
   per column, the wide shape. Acquisition groups (`SnapshotV3`) are
   assembled in rezolus's agent (`src/agent/exposition/http/snapshot.rs`).
   To be written long, a family of dynamic metrics (one name, one member
   per tenant) has to become one group whose members are occupants. The
   group builder moves here in phase 2 in any case.
3. **Cost per member is unmeasured at scale.** Each dynamic metric is a
   boxed allocation registered under a global `RwLock`, and every snapshot
   walks the registry. That is fine for thousands of members. Its cost at
   hundreds of thousands is to be measured, not assumed.

rezolus does not use the dynamic registry for its samplers, and should not.
Its members are BPF map entries, arrays indexed by TID or css id that the
agent reads in bulk via mmap. Registering a metric per thread would add an
allocation and a registry lock to every thread start, for data the kernel
already keeps. Those stay fixed-capacity groups (`CounterGroup::new(entries)`,
`metriken/src/group/counter.rs:84`) with slot identity (rezolus
`SlotIdentity`) on top.

So metriken ends up with two sources of members:

- **fixed-capacity groups with slot identity**, for bulk-read sources;
- **the dynamic registry, with registration ids and families**, for
  services.

Both produce the same thing in a snapshot: a group, its occupants and
their labels, which the writer stores long. Phase 5 builds both on what
exists. Its entry settles how a family is declared, what the occupant
number is for a dynamic member, and the per-member cost at scale.

## Open questions

- Names: `metriken-segment` and `metriken-archive` are working names.
- ~~Versioning~~ — settled 2026-09-29, before rezolus 6.0 writes archives
  in the field:
  - **Segments** carry `metriken.format` (metriken-segment `format`, version
    1). A reader refuses a newer format, or a `metriken.layout` it does not
    know, instead of reading an unknown layout as a wide table. A segment
    without the key is format 1, which covers every segment written before it
    and every copied `.rez` segment. Bump the version when a reader of the old
    one would misread the new writer's segments; a column or key old readers
    ignore does not need it.
  - **WAL rows** are versioned per source by dendro's `encoder` key
    (`metriken-archive/1`). dendro already refuses a mismatch when it seals,
    copies or materializes, and metriken-archive's reader now refuses a source
    whose encoder is not in `READABLE_ENCODERS`. A reader keeps older versions
    in that list for as long as it can decode them.
- Whether `metriken-archive` depends on dendro unconditionally, or behind
  a feature.

## Not in this effort

- Changing dendro. It already knows nothing about metrics.
- Changing the query engine's semantics.
