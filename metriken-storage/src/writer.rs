//! [`ArchiveWriter`]: metriken snapshots recorded into a dendro archive.
//!
//! dendro's `Writer` supplies the container: one writer thread, one
//! transaction per tick across every source, sealing off the tick path
//! through a `SegmentEncoder`, checkpoints, eviction, finalize. This module
//! supplies what goes in it (see `docs/journal/2026-09-28-archive-writer.md`):
//!
//! - a group whose members carry a slot `id` is written **long**: one row per
//!   tick and occupant, occupant numbers assigned here, and each occupant's
//!   labels in the table's occupant stream (`<table>/occupants`);
//! - any other group is one row per tick, as a `WalGroupRow`;
//! - [`Encoder`] turns each stream's WAL rows into its segment.
//!
//! A pass taken off a replication stream (`crate::stream`) is staged with
//! [`SourceRecorder::stage_streamed`], its rows decoded by a
//! [`StreamDecoder`]. A group sent long arrives keyed by the producer's
//! occupant keys and is written long, each key mapped to an occupant number
//! by the occupant's identity, as the wide path numbers occupants.
//!
//! A V1/V2 snapshot (from a producer older than acquisition groups) is
//! written one table per `sampler` label, each metric with its own window,
//! as `WalCell` rows. A column holds one entry name, kind and metadata: the
//! first entry of a name is written under the name unless another entry's
//! key took it, a later one under `<name>#<n>` with the name added as
//! `metric` unless its metadata has one, and an entry repeating another of
//! its snapshot is recorded once.

use std::borrow::Cow;
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::hash::BuildHasher;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use crate::occupants::{self, Occupant};
use crate::schema::{GroupSchema, MetricDesc};
use crate::wal::{self, LongOccupant, WalLongRow};
use dendro::archive::{SourceMeta, WalRow as DWalRow};
use dendro::seal::{SealPolicy, SegmentAccount};
use dendro::writer::{SourceWriter, Writer};
use metriken_model::{GroupSnapshot, Snapshot};

type Error = Box<dyn std::error::Error + Send + Sync>;

use crate::encoder::boxed;
use crate::encoder::{EncodeFailures, LongStreams};
pub use crate::encoder::{Encoder, ENCODER_VERSION};
use crate::{default_compression, segment_props as sealed_props};
pub use crate::{Compression, ZstdLevel};

/// How a writer records.
pub struct WriterConfig {
    /// When a stream's open segment is sealed.
    pub seal: SealPolicy,
    /// Row time between restatements of a long table's live occupants.
    pub restate_every_ns: u64,
    /// Sort a long segment by `(occupant, timestamp)` at seal. Off by
    /// default, to keep the cost at seal low; sorting belongs at compaction.
    /// On replayed recordings it was 6–32% smaller on real hosts and 6–20%
    /// larger on synthetic churn (see the writer's journal entry).
    pub sort_long: bool,
    /// The codec every sealed segment is written with. zstd level 3 by
    /// default: on replayed recordings it was 55–57% smaller than LZ4 for
    /// about 4% more encode time, with the same tick latency and query time.
    /// Readers decode either.
    pub compression: Compression,
    /// Write groups with slots long. Off writes every group one row per
    /// tick, which is only useful to compare the two.
    pub long_groups: bool,
}

impl Default for WriterConfig {
    fn default() -> Self {
        Self {
            seal: SealPolicy::default(),
            restate_every_ns: 300_000_000_000,
            sort_long: false,
            long_groups: true,
            compression: default_compression(),
        }
    }
}

/// The archive being written: dendro's writer, and what every source's
/// recorder shares with the encoder.
pub struct ArchiveWriter {
    inner: Writer,
    long: LongStreams,
    config: Arc<WriterConfig>,
    /// Set by [`create_isolated`](ArchiveWriter::create_isolated).
    failures: Option<EncodeFailures>,
}

/// A stream of one source whose rows could not be encoded as a segment, in
/// an archive written by [`ArchiveWriter::create_isolated`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct EncodeFailure {
    /// The stream's name: a table, or a long table's `<table>/occupants`.
    pub stream: String,
    /// The encoder's error, from the stream's latest attempt.
    pub error: String,
}

/// One tick's rows for one source, as [`SourceRecorder::stage`] produced
/// them, for [`ArchiveWriter::commit`].
///
/// Commit every `Staged`, in the order staged. Staging advances the
/// source's per-stream state as if the rows had landed: which schema and
/// metadata the open segment already carries, the dedup key, the occupant
/// numbering and the seal accounts. Later rows rely on these rows, so
/// dropping one leaves later rows without the schema or labels it carried.
/// Undoing that on drop would mean snapshotting every stream's state per
/// pass; no caller drops one, so it is a rule rather than a recovery.
pub struct Staged {
    source_id: i64,
    rows: Vec<DWalRow>,
}

/// One row of a pass taken off a replication stream (see
/// `crate::stream`), for [`SourceRecorder::stage_streamed`].
pub enum StreamedGroup {
    /// A group row, as a snapshot's group: staged as
    /// [`SourceRecorder::stage`] stages it.
    Wide(GroupSnapshot),
    /// A long row of the stream named `name`, keyed by the producer's
    /// occupant keys. Its schema is the group's columns, present on the row
    /// that anchors them.
    Long { name: String, row: WalLongRow },
    /// The occupants sent on `<table>/occupants`: each key's labels, for
    /// the long rows of `table` that follow.
    Occupants {
        table: String,
        occupants: Vec<Occupant>,
    },
}

/// Turns the rows of a replication stream's frames back into
/// [`StreamedGroup`]s, for [`SourceRecorder::stage_streamed`]. One per
/// connection: the schemas it holds are the ones this connection was sent.
///
/// A row on `<table>/occupants` is an [`Occupants`](StreamedGroup::Occupants)
/// row. Any other row is a [`WalLongRow`] or a [`WalGroupRow`], told apart
/// by the length of the msgpack array it is encoded as, so a
/// group can change form between rows. A group row's schema is held from
/// the row that carried it; a group row whose schema this connection was
/// never sent is skipped and counted in [`unresolved`](Self::unresolved).
///
/// [`WalGroupRow`]: crate::wal::WalGroupRow
#[derive(Default)]
pub struct StreamDecoder {
    schemas: HashMap<String, ((u64, u64), Arc<metriken_model::GroupSchema>)>,
    /// Group rows skipped because their schema was never sent. Long rows
    /// are checked by the writer ([`SourceRecorder::stage_streamed`]), not
    /// counted here.
    pub unresolved: u64,
}

impl StreamDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// One pass's rows, in the order they arrived. A payload that does not
    /// decode is an error naming its stream.
    pub fn decode(
        &mut self,
        rows: impl IntoIterator<Item = DWalRow>,
    ) -> Result<Vec<StreamedGroup>, String> {
        let mut out = Vec::new();
        for row in rows {
            let stream = row.stream;
            if let Some(table) = occupants::table_of(&stream) {
                out.push(StreamedGroup::Occupants {
                    table: table.to_string(),
                    occupants: occupants::decode_wal_row(&row.row)
                        .map_err(|e| format!("stream {stream}: {e}"))?,
                });
                continue;
            }
            if row_form(&row.row) == Some(RowForm::Long) {
                let decoded = wal::decode_wal_long_row(&row.row)
                    .map_err(|e| format!("stream {stream}: {e}"))?;
                out.push(StreamedGroup::Long {
                    name: stream,
                    row: decoded,
                });
                continue;
            }
            let decoded =
                wal::decode_wal_group_row(&row.row).map_err(|e| format!("stream {stream}: {e}"))?;
            let arrived = decoded.schema.as_ref().map(|s| Arc::new(s.clone()));
            if let Some(schema) = &arrived {
                self.schemas
                    .insert(stream.clone(), (decoded.schema_hash, Arc::clone(schema)));
            }
            match self.schemas.get(&stream) {
                Some((hash, _)) if *hash == decoded.schema_hash => {}
                _ => {
                    self.unresolved += 1;
                    continue;
                }
            }
            let rebuild = |slots: Vec<Option<(u8, u8, Vec<u64>)>>, kind: &str| {
                slots
                    .into_iter()
                    .map(|h| {
                        h.map(|(gp, mvp, buckets)| {
                            histogram::Histogram::from_buckets(gp, mvp, buckets)
                                .map_err(|e| format!("stream {stream}: {kind}: {e}"))
                        })
                        .transpose()
                    })
                    .collect::<Result<Vec<_>, String>>()
            };
            let histograms = rebuild(decoded.histograms, "histogram")?;
            let gauge_histograms = rebuild(decoded.gauge_histograms, "gauge histogram")?;
            out.push(StreamedGroup::Wide(GroupSnapshot {
                name: stream,
                schema_hash: decoded.schema_hash,
                schema: arrived,
                window: decoded
                    .window
                    .map(|(b, e)| metriken_types::Window::new(b, e)),
                counters: decoded.counters,
                gauges: decoded.gauges,
                histograms,
                gauge_histograms,
                float_counters: decoded.float_counters,
                float_gauges: decoded.float_gauges,
            }));
        }
        Ok(out)
    }
}

/// Which row type an encoded stream payload is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RowForm {
    /// A [`WalGroupRow`](crate::wal::WalGroupRow): six fields.
    Group,
    /// A [`WalLongRow`]: four fields.
    Long,
}

/// The form of an encoded row, from the length of the msgpack array its
/// struct is encoded as. `None` for a payload that is not an array of 6 or 4
/// elements.
fn row_form(payload: &[u8]) -> Option<RowForm> {
    let len = match *payload.first()? {
        b @ 0x90..=0x9f => usize::from(b & 0x0f),
        0xdc => usize::from(u16::from_be_bytes(payload.get(1..3)?.try_into().ok()?)),
        0xdd => u32::from_be_bytes(payload.get(1..5)?.try_into().ok()?) as usize,
        _ => return None,
    };
    match len {
        GROUP_ROW_FIELDS => Some(RowForm::Group),
        LONG_ROW_FIELDS => Some(RowForm::Long),
        _ => None,
    }
}

const GROUP_ROW_FIELDS: usize = 6;
const LONG_ROW_FIELDS: usize = 4;

impl ArchiveWriter {
    /// Create a new archive at `path`.
    ///
    /// A stream whose rows cannot be encoded as a segment stops dendro's
    /// writer thread at its seal, and later commits and syncs, any
    /// source's, return that error.
    pub fn create(path: &Path, config: WriterConfig) -> Result<Self, Error> {
        Self::create_with(path, config, None)
    }

    /// Create a new archive at `path` in which a stream whose rows cannot be
    /// encoded fails only its own source.
    ///
    /// Such a stream is given no segment at its seal, and its rows stay in
    /// the WAL; the writer keeps running. [`encode_failures`] lists the
    /// streams of a source that failed so far. A seal runs on dendro's
    /// writer thread after [`SourceRecorder::maybe_seal`] returns, so its
    /// failure is listed only once the writer has run it;
    /// [`SourceRecorder::sync`] waits for that.
    ///
    /// [`SourceRecorder::finalize`] seals the source's streams, deletes the
    /// rows of every stream listed for it after the stream's newest segment
    /// (every row of a stream with no segment), and marks it complete, so a
    /// reader of the finalized archive meets no rows it cannot decode. The
    /// segments a listed stream sealed before it failed are kept. Until
    /// finalize, a reader that materializes the live WAL tail fails on those
    /// rows. When the listed stream is a long table's occupant stream, the
    /// table's series for occupants first described in the deleted rows read
    /// without their labels.
    ///
    /// A panic in the encoder is caught and recorded like an error when it
    /// unwinds. Under `panic = "abort"`, or with a panic hook that exits the
    /// process, it ends the process.
    ///
    /// An encoder result dendro rejects (a segment that does not cover its
    /// rows) still stops the writer.
    ///
    /// [`encode_failures`]: Self::encode_failures
    pub fn create_isolated(path: &Path, config: WriterConfig) -> Result<Self, Error> {
        Self::create_with(path, config, Some(EncodeFailures::default()))
    }

    fn create_with(
        path: &Path,
        config: WriterConfig,
        failures: Option<EncodeFailures>,
    ) -> Result<Self, Error> {
        let long: LongStreams = Arc::default();
        let encoder = Encoder::new(
            Arc::clone(&long),
            config.sort_long,
            sealed_props(config.compression),
            failures.clone(),
        );
        let inner = Writer::create(path, Box::new(encoder)).map_err(boxed)?;
        Ok(Self {
            inner,
            long,
            config: Arc::new(config),
            failures,
        })
    }

    /// The streams of source `source_id` whose rows failed to encode so
    /// far, in an archive made by [`create_isolated`](Self::create_isolated);
    /// empty in any other. A stream stays listed after it is discarded.
    pub fn encode_failures(&self, source_id: i64) -> Vec<EncodeFailure> {
        encode_failures_of(self.failures.as_ref(), source_id)
    }

    /// Start recording a source: its labels, metadata, and the wall-clock
    /// time its timestamps anchor to.
    pub fn add_source(
        &mut self,
        labels: BTreeMap<String, String>,
        metadata: BTreeMap<String, String>,
        clock_anchor_wall_ns: u64,
    ) -> Result<SourceRecorder, Error> {
        let writer = self
            .inner
            .add_source(SourceMeta {
                labels,
                metadata,
                clock_anchor_wall_ns: clock_anchor_wall_ns as i64,
            })
            .map_err(boxed)?;
        Ok(SourceRecorder {
            source_key: writer.stagger_key().to_string(),
            writer,
            failures: self.failures.clone(),
            long: Arc::clone(&self.long),
            config: Arc::clone(&self.config),
            groups: HashMap::new(),
            samplers: HashMap::new(),
            accounts: HashMap::new(),
            opened: HashMap::new(),
            newest: HashMap::new(),
            behind: 0,
        })
    }

    /// Commit one tick's staged rows, every source's, in one transaction.
    pub fn commit(&mut self, staged: Vec<Staged>) -> Result<(), Error> {
        let ticks = staged
            .into_iter()
            .filter(|s| !s.rows.is_empty())
            .map(|s| (s.source_id, s.rows))
            .collect();
        self.inner.wal_tick(ticks).map_err(boxed)
    }

    /// Wait for everything sent to the writer thread to land.
    pub fn join(&mut self) -> Result<(), Error> {
        self.inner.join().map_err(boxed)
    }
}

fn encode_failures_of(failures: Option<&EncodeFailures>, source_id: i64) -> Vec<EncodeFailure> {
    let Some(failures) = failures else {
        return Vec::new();
    };
    failures
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&source_id)
        .map(|streams| {
            streams
                .iter()
                .map(|(stream, error)| EncodeFailure {
                    stream: stream.clone(),
                    error: error.clone(),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// A group's schema, as this writer lays it out.
enum Layout {
    /// One row per tick: the group's own schema.
    Wide(Arc<GroupSchema>),
    Long(Arc<LongLayout>),
}

/// How one producer schema of a slotted group maps onto the group's long
/// columns ([`LongColumns`]).
struct LongLayout {
    /// The group's member counts, per kind (see [`KINDS`]).
    arity: [usize; KINDS],
    /// Per slot, in first-appearance order.
    slots: Vec<Slot>,
}

struct Slot {
    /// The occupant's identity: `__uid__` when it has one, else its labels.
    identity: String,
    labels: Arc<BTreeMap<String, String>>,
    /// The occupant's number once looked up, [`UNNUMBERED`] before. A
    /// layout belongs to one group, and a slot's labels are fixed within
    /// it, so this changes only when retention forgets the occupant
    /// ([`GroupState::forget_before`]), which resets it.
    number: AtomicU64,
    /// Per member kind, (member index, column index) pairs.
    counters: Vec<(usize, usize)>,
    gauges: Vec<(usize, usize)>,
    histograms: Vec<(usize, usize)>,
    float_counters: Vec<(usize, usize)>,
    float_gauges: Vec<(usize, usize)>,
}

impl Slot {
    /// The (member index, column index) pairs of member kind `kind`.
    fn pairs_mut(&mut self, kind: usize) -> &mut Vec<(usize, usize)> {
        match kind {
            COUNTERS => &mut self.counters,
            GAUGES => &mut self.gauges,
            HISTOGRAMS => &mut self.histograms,
            FLOAT_COUNTERS => &mut self.float_counters,
            _ => &mut self.float_gauges,
        }
    }
}

/// The member kinds a long group has columns for, as indices into
/// per-kind arrays: a schema's `counters`, `gauges`, `histograms`,
/// `float_counters` and `float_gauges`. Gauge histograms have no long
/// columns.
const KINDS: usize = 5;
const COUNTERS: usize = 0;
const GAUGES: usize = 1;
const HISTOGRAMS: usize = 2;
const FLOAT_COUNTERS: usize = 3;
const FLOAT_GAUGES: usize = 4;

/// `schema`'s member lists, indexed by kind (see [`KINDS`]).
fn kind_lists(schema: &GroupSchema) -> [&Vec<MetricDesc>; KINDS] {
    [
        &schema.counters,
        &schema.gauges,
        &schema.histograms,
        &schema.float_counters,
        &schema.float_gauges,
    ]
}

/// `schema`'s member list of kind `kind`.
fn kind_list_mut(schema: &mut GroupSchema, kind: usize) -> &mut Vec<MetricDesc> {
    match kind {
        COUNTERS => &mut schema.counters,
        GAUGES => &mut schema.gauges,
        HISTOGRAMS => &mut schema.histograms,
        FLOAT_COUNTERS => &mut schema.float_counters,
        _ => &mut schema.float_gauges,
    }
}

/// The number of members of each kind in `schema`.
fn kind_widths(schema: &GroupSchema) -> [usize; KINDS] {
    kind_lists(schema).map(Vec::len)
}

/// A long group's metric columns. Append-only for the recording, so a
/// column index in any cached [`LongLayout`] stays valid, and the columns
/// change (and are re-anchored) only when a metric is new, not when
/// membership does.
#[derive(Default)]
struct LongColumns {
    schema: GroupSchema,
    hash: (u64, u64),
    /// Per member kind (see [`KINDS`]), column index by the column's fixed
    /// metadata.
    index: [HashMap<String, usize>; KINDS],
    names: HashSet<String>,
}

impl LongColumns {
    /// The column for a streamed long row's column `d` of member `kind`
    /// (see [`KINDS`]), added if new. Every key of a
    /// streamed column describes the metric; the occupant's labels arrive
    /// separately. Returns the index and whether it was added.
    fn wire_column(&mut self, kind: usize, d: &MetricDesc) -> (usize, bool) {
        let mut key = String::new();
        for (k, v) in &d.metadata {
            key.push_str(k);
            key.push('\u{1f}');
            key.push_str(v);
            key.push('\u{1e}');
        }
        if let Some(&c) = self.index[kind].get(&key) {
            return (c, false);
        }
        let base = d
            .metadata
            .get("metric")
            .cloned()
            .unwrap_or_else(|| d.name.clone());
        let mut name = base.clone();
        let mut n = 1;
        while !self.names.insert(name.clone()) {
            name = format!("{base}#{n}");
            n += 1;
        }
        let target = kind_list_mut(&mut self.schema, kind);
        target.push(MetricDesc {
            name,
            metadata: d.metadata.clone(),
        });
        self.index[kind].insert(key, target.len() - 1);
        (target.len() - 1, true)
    }
}

/// Keys that describe the metric, never an occupant.
const STORAGE_KEYS: &[&str] = &[
    "metric",
    "metric_type",
    "unit",
    "grouping_power",
    "max_value_power",
    crate::labels::OVERFLOW_KEY,
    crate::labels::OVERFLOW_BOUND_KEY,
    crate::labels::SCALE_KEY,
    "sampler",
    "description",
];

impl Layout {
    /// The member counts a group's values must have, per kind (see
    /// [`KINDS`]).
    fn arity(&self) -> [usize; KINDS] {
        match self {
            Layout::Wide(s) => kind_widths(s),
            Layout::Long(l) => l.arity,
        }
    }
}

/// Whether a group with this schema is written long: any member carries a
/// slot `id`. A float member counts as any other does.
fn slotted(schema: &metriken_model::GroupSchema) -> bool {
    kind_lists(schema)
        .into_iter()
        .flatten()
        .any(|d| d.metadata.contains_key("id"))
}

impl LongLayout {
    /// Lay a slotted group's schema out over its long columns, adding any
    /// column it is the first to need. A member without an `id` is the
    /// occupant of slot `""`.
    fn of(schema: &metriken_model::GroupSchema, cols: &mut LongColumns) -> Self {
        type Desc = metriken_model::MetricDesc;
        let kinds = kind_lists(schema);
        fn slot_of(d: &metriken_model::MetricDesc) -> &str {
            d.metadata.get("id").map(String::as_str).unwrap_or("")
        }

        // A label is the occupant's when every metric of a slot agrees on
        // it (`comm`, `pid`, `id`, `__uid__`), and the metric column's when
        // it differs between a slot's metrics (`op` on a per-op table).
        // Storage keys are always the column's.
        let mut first: HashMap<&str, &Desc> = HashMap::new();
        let mut per_metric: HashSet<&str> = HashSet::new();
        for d in kinds.iter().flat_map(|k| k.iter()) {
            let f = *first.entry(slot_of(d)).or_insert(d);
            if std::ptr::eq(f, d) {
                continue;
            }
            for (k, v) in &d.metadata {
                if f.metadata.get(k) != Some(v) {
                    per_metric.insert(k);
                }
            }
            for k in f.metadata.keys() {
                if !d.metadata.contains_key(k) {
                    per_metric.insert(k);
                }
            }
        }
        let is_occupant_key = |k: &str| !STORAGE_KEYS.contains(&k) && !per_metric.contains(k);

        let mut changed = false;
        let mut slots: Vec<Slot> = Vec::new();
        let mut slot_index: HashMap<&str, usize> = HashMap::new();
        let mut key = String::new();
        for (kind, list) in kinds.into_iter().enumerate() {
            for (member, d) in list.iter().enumerate() {
                key.clear();
                for (k, v) in &d.metadata {
                    if !is_occupant_key(k) {
                        key.push_str(k);
                        key.push('\u{1f}');
                        key.push_str(v);
                        key.push('\u{1e}');
                    }
                }
                let col = match cols.index[kind].get(key.as_str()) {
                    Some(&c) => c,
                    None => {
                        let metadata: BTreeMap<String, String> = d
                            .metadata
                            .iter()
                            .filter(|(k, _)| !is_occupant_key(k))
                            .map(|(k, v)| (k.clone(), v.clone()))
                            .collect();
                        // Named for its metric, with a suffix when a group
                        // holds that metric more than once (`op=read`,
                        // `op=write`); readers go by metadata, not name.
                        let base = metadata
                            .get("metric")
                            .cloned()
                            .unwrap_or_else(|| d.name.clone());
                        let mut name = base.clone();
                        let mut n = 1;
                        while !cols.names.insert(name.clone()) {
                            name = format!("{base}#{n}");
                            n += 1;
                        }
                        let target = kind_list_mut(&mut cols.schema, kind);
                        target.push(MetricDesc { name, metadata });
                        cols.index[kind].insert(key.clone(), target.len() - 1);
                        changed = true;
                        target.len() - 1
                    }
                };
                let si = *slot_index.entry(slot_of(d)).or_insert_with(|| {
                    let labels: BTreeMap<String, String> = d
                        .metadata
                        .iter()
                        .filter(|(k, _)| is_occupant_key(k))
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect();
                    let identity = occupant_identity(&labels);
                    slots.push(Slot {
                        identity,
                        labels: Arc::new(labels),
                        number: AtomicU64::new(UNNUMBERED),
                        counters: Vec::new(),
                        gauges: Vec::new(),
                        histograms: Vec::new(),
                        float_counters: Vec::new(),
                        float_gauges: Vec::new(),
                    });
                    slots.len() - 1
                });
                slots[si].pairs_mut(kind).push((member, col));
            }
        }
        if changed {
            cols.hash = cols.schema.hash();
        }
        LongLayout {
            arity: kind_widths(schema),
            slots,
        }
    }
}

/// A group's schemas seen recently, by hash. Three, as the `.rez` writer
/// kept: enough for a schema flipping back and forth.
const SCHEMA_RING_LEN: usize = 3;

#[derive(Default)]
struct GroupState {
    /// Dedup: the window end (or tick) of the last row written.
    last_key: Option<u64>,
    /// Whether the group is written long. Decided by the first schema with
    /// members and kept for the recording: a stream holds one kind of WAL
    /// row, and a reader tells them apart by the occupant stream.
    long: Option<bool>,
    layouts: VecDeque<((u64, u64), Arc<Layout>)>,
    /// The schema hash of the last row this segment's WAL holds for the
    /// group (wide: the group's; long: the metric columns'), `None` after a
    /// seal. A row carries its schema when its hash differs from this.
    ///
    /// The last row's hash, not every hash the segment has carried: until
    /// 0.2.3 the WAL decoder resolved a row with no schema against the last
    /// schema it read, so a group whose schema went A, B, A had its second
    /// run of A rows skipped by a reader that old. Stating A again keeps
    /// such archives readable by it.
    anchored: Option<(u64, u64)>,
    /// Long only: the metric columns.
    columns: LongColumns,
    /// Long only: occupant number by identity (`__uid__`, or the labels).
    /// With retention, an identity not seen since the cutoff is forgotten
    /// ([`GroupState::forget_before`]); it is numbered afresh if it returns.
    occupants: HashMap<String, u64>,
    /// Long only: the number the next new identity gets. Counts up for the
    /// recording, so a number is never given to two identities, even after
    /// retention forgets the first.
    next_occupant: u64,
    /// Long only: occupants seen since the last restatement, with labels.
    seen: BTreeMap<u64, Arc<BTreeMap<String, String>>>,
    last_restated: Option<u64>,
    /// Streamed long rows only: the columns the producer last anchored,
    /// by hash, mapped onto `columns`.
    wire: Option<((u64, u64), Arc<WireColumns>)>,
    /// Streamed long rows only: each producer key resolved to an occupant
    /// number and its labels, kept while the key is present in the rows
    /// written.
    keys: HashMap<u64, (u64, Arc<BTreeMap<String, String>>)>,
    /// Streamed long rows only: labels an occupants row sent for a key not
    /// yet resolved, resolved by the long row that contains the key.
    announced: HashMap<u64, BTreeMap<String, String>>,
    /// Long only: the occupant numbers whose labels the occupant stream
    /// already holds, each with the timestamp of the newest row it was
    /// present in.
    described: HashMap<u64, u64>,
    /// Streamed long rows only: which of the `WARN_*` warnings have been
    /// logged for this group.
    warned: u8,
}

/// A long row arrived for a group recorded wide.
const WARN_WIDE: u8 = 1;
/// A long row arrived before its columns were anchored.
const WARN_ANCHOR: u8 = 2;
/// An occupant's values do not match its row's columns.
const WARN_WIDTH: u8 = 4;
/// An occupant arrived with a key no occupants row described.
const WARN_LABELS: u8 = 8;
/// Gauge histograms arrived in a group written long, which has no columns
/// for them.
const WARN_GAUGE_HISTOGRAMS: u8 = 16;

/// A [`Slot`]'s number before it is looked up.
const UNNUMBERED: u64 = u64::MAX;

impl GroupState {
    /// Whether warning `flag` is to be logged: true the first time only.
    fn first_warning(&mut self, flag: u8) -> bool {
        let first = self.warned & flag == 0;
        self.warned |= flag;
        first
    }

    /// The occupant number of `identity`, a new one if it has none.
    fn number(&mut self, identity: &str) -> u64 {
        if let Some(&n) = self.occupants.get(identity) {
            return n;
        }
        let n = self.next_occupant;
        self.next_occupant += 1;
        self.occupants.insert(identity.to_string(), n);
        n
    }

    /// Note occupant `number` present in the row at `ts`. True when the
    /// occupant stream does not hold its labels yet. The occupant keeps its
    /// newest `ts`, which [`forget_before`](Self::forget_before) compares
    /// with its cutoff. The callers skip a row at or below its stream's
    /// newest ([`at_or_below`]), so `ts` rises, except after a row whose
    /// write failed: that row did not advance the newest, so a later row
    /// below it is noted. Taking the largest keeps an occupant from being
    /// aged by a row behind.
    fn present(&mut self, number: u64, ts: u64) -> bool {
        match self.described.entry(number) {
            Entry::Occupied(mut e) => {
                let newest = e.get_mut();
                *newest = (*newest).max(ts);
                false
            }
            Entry::Vacant(e) => {
                e.insert(ts);
                true
            }
        }
    }

    /// Forget the occupants not present in any row at or after `cutoff`:
    /// their identity, number and labels. Retention has dropped or is about
    /// to drop their rows; an identity that returns is numbered afresh and
    /// described again, and its old number is not given out again, so a
    /// reader keeps the two apart by `__occupant__`. An occupant a
    /// producer key still maps to is kept, as the producer does not
    /// describe that key again.
    fn forget_before(&mut self, cutoff: u64) {
        let live: HashSet<u64> = self.keys.values().map(|(n, _)| *n).collect();
        let gone: HashSet<u64> = self
            .described
            .iter()
            .filter(|&(n, &ts)| ts < cutoff && !live.contains(n))
            .map(|(&n, _)| n)
            .collect();
        if gone.is_empty() {
            return;
        }
        self.described.retain(|n, _| !gone.contains(n));
        self.occupants.retain(|_, n| !gone.contains(n));
        self.seen.retain(|n, _| !gone.contains(n));
        for (_, layout) in &self.layouts {
            if let Layout::Long(l) = layout.as_ref() {
                for slot in &l.slots {
                    if gone.contains(&slot.number.load(Ordering::Relaxed)) {
                        slot.number.store(UNNUMBERED, Ordering::Relaxed);
                    }
                }
            }
        }
        // Shrink once the maps hold under a quarter of what they have room
        // for (and more than 64 slots), so the memory a burst of occupants
        // took is given back.
        if self.occupants.capacity() > 4 * self.occupants.len().max(16) {
            self.occupants.shrink_to_fit();
            self.described.shrink_to_fit();
        }
    }
}

/// The keys every column of `schema` carries with one value, storage keys
/// excepted: what [`LongLayout::of`] counts as the occupant's when a slot's
/// metrics agree on them.
fn shared_keys(schema: &GroupSchema) -> BTreeMap<String, String> {
    let mut all = kind_lists(schema).into_iter().flatten();
    let Some(first) = all.next() else {
        return BTreeMap::new();
    };
    let mut shared: BTreeMap<String, String> = first
        .metadata
        .iter()
        .filter(|(k, _)| !STORAGE_KEYS.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    for d in all {
        shared.retain(|k, v| d.metadata.get(k) == Some(v));
    }
    shared
}

/// An occupant numbered `occupant` with every value of a long group whose
/// columns number `widths` absent.
fn empty_occupant(occupant: u64, widths: [usize; KINDS]) -> LongOccupant {
    LongOccupant {
        occupant,
        counters: vec![None; widths[COUNTERS]],
        gauges: vec![None; widths[GAUGES]],
        histograms: vec![None; widths[HISTOGRAMS]],
        gauge_histograms: Vec::new(),
        float_counters: vec![None; widths[FLOAT_COUNTERS]],
        float_gauges: vec![None; widths[FLOAT_GAUGES]],
    }
}

/// What makes two occupants of a group the same occupant: its `__uid__`
/// when it has one, otherwise its labels. The wide and streamed paths both
/// number occupants by it.
fn occupant_identity(labels: &BTreeMap<String, String>) -> String {
    match labels.get("__uid__") {
        Some(uid) => format!("uid:{uid}"),
        None => format!("labels:{labels:?}"),
    }
}

/// A streamed long row's columns, mapped onto the group's [`LongColumns`]:
/// per member kind, the writer's column for each of the row's.
struct WireColumns {
    /// Per member kind (see [`KINDS`]), the writer's column for each of the
    /// row's.
    columns: [Vec<usize>; KINDS],
    /// Keys every column of the row carries with one value that are not
    /// storage keys. The wide path counts these as the occupant's
    /// ([`LongLayout::of`]), so the streamed path adds them to each
    /// occupant's labels before numbering it, and leaves them off the
    /// columns.
    shared: BTreeMap<String, String>,
}

impl GroupState {
    fn layout(&mut self, g: &GroupSnapshot, long_groups: bool) -> Option<Arc<Layout>> {
        if let Some((_, l)) = self.layouts.iter().find(|(h, _)| *h == g.schema_hash) {
            return Some(Arc::clone(l));
        }
        let schema = g.schema.as_ref()?;
        // A group holding a gauge histogram is written wide: the long layout
        // has no gauge histogram columns. Float members have long columns,
        // so they leave a group long.
        let long = *self.long.get_or_insert_with(|| {
            long_groups && slotted(schema) && schema.gauge_histograms.is_empty()
        });
        let layout = Arc::new(if long {
            Layout::Long(Arc::new(LongLayout::of(schema, &mut self.columns)))
        } else {
            Layout::Wide(Arc::new(schema.as_ref().into()))
        });
        if self.layouts.len() == SCHEMA_RING_LEN {
            self.layouts.pop_back();
        }
        self.layouts
            .push_front((g.schema_hash, Arc::clone(&layout)));
        Some(layout)
    }
}

/// A V1/V2 sampler table's ingest state.
#[derive(Default)]
struct SamplerState {
    /// Dedup: the newest window end (or tick) of the last row written.
    last_key: Option<u64>,
    /// The columns (indices into `columns`) whose metadata this segment's
    /// WAL already carries.
    described: HashSet<usize>,
    /// The table's columns, one per entry name, kind and metadata seen in
    /// the recording. A V1/V2 snapshot may carry two entries under one name
    /// told apart by kind or metadata (`cpu_usage{id="0"}` and
    /// `cpu_usage{id="1"}`, or rezolus 5.6 to 5.17's external metrics, all
    /// named `""`), and a column holds one series. An entry is written
    /// under its name, or `<name>#<n>` for the least `n` whose key is not
    /// taken; `LongColumns::wire_column` uses the same suffix but starts
    /// from the `metric` metadata. Kept for the recording, so a series
    /// keeps its column across segments; it grows by one column for each
    /// distinct name, kind and metadata the recording carries.
    columns: Vec<KeyedColumn>,
    /// Indices into `columns` by [`SamplerState::identity`].
    index: HashMap<u64, Vec<usize>>,
    /// The column keys in `columns`.
    keys: HashSet<String>,
    /// Per entry name, the `n` the next `<name>#<n>` probe starts from.
    next_suffix: HashMap<String, usize>,
    hasher: std::hash::RandomState,
    /// Whether an entry repeating another of its row (same name, kind and
    /// metadata) has been warned about.
    warned_repeat: bool,
}

/// An entry name, kind and metadata, and the column key it is written
/// under.
struct KeyedColumn {
    name: String,
    kind: &'static str,
    metadata: HashMap<String, String>,
    key: String,
}

impl SamplerState {
    /// A hash of an entry's name, kind and metadata, independent of the
    /// metadata's iteration order.
    fn identity(&self, name: &str, kind: &'static str, metadata: &HashMap<String, String>) -> u64 {
        let pairs = metadata
            .iter()
            .fold(0u64, |acc, kv| acc.wrapping_add(self.hasher.hash_one(kv)));
        self.hasher.hash_one((name, kind, pairs))
    }

    /// The index into [`columns`](Self::columns) of the column an entry
    /// named `name` of `kind` with `metadata` is written to. Allocates
    /// only for an entry not seen before.
    fn column_index(
        &mut self,
        name: &str,
        kind: &'static str,
        metadata: &HashMap<String, String>,
    ) -> usize {
        let id = self.identity(name, kind, metadata);
        if let Some(found) = self.index.get(&id).and_then(|candidates| {
            candidates.iter().copied().find(|&i| {
                let c = &self.columns[i];
                c.kind == kind && c.name == name && c.metadata == *metadata
            })
        }) {
            return found;
        }
        let n = self.next_suffix.entry(name.to_string()).or_insert(1);
        let mut key = name.to_string();
        while !self.keys.insert(key.clone()) {
            key = format!("{name}#{n}");
            *n += 1;
        }
        let i = self.columns.len();
        self.columns.push(KeyedColumn {
            name: name.to_string(),
            kind,
            metadata: metadata.clone(),
            key,
        });
        self.index.entry(id).or_default().push(i);
        i
    }
}

/// One source being recorded: its dendro writer handle and the state
/// ingest keeps per group.
pub struct SourceRecorder {
    writer: SourceWriter,
    /// The archive's, when it was made by
    /// [`ArchiveWriter::create_isolated`].
    failures: Option<EncodeFailures>,
    /// V1/V2 only: per sampler table, the last row's dedup key, its
    /// columns, and the columns whose metadata this segment's WAL already
    /// carries.
    samplers: HashMap<String, SamplerState>,
    source_key: String,
    long: LongStreams,
    config: Arc<WriterConfig>,
    groups: HashMap<String, GroupState>,
    accounts: HashMap<String, SegmentAccount>,
    /// Per stream, the timestamp of the first row of its open segment: the
    /// row that carries the group's schema or the cells' metadata. Absent
    /// when the open segment is empty.
    opened: HashMap<String, i64>,
    /// Per stream, the timestamp of the newest row staged.
    newest: HashMap<String, i64>,
    /// Rows not staged because their timestamp was at or below their
    /// stream's newest ([`rows_behind`](Self::rows_behind)).
    behind: u64,
}

/// Whether a row of `stream` at `ts` is at or below the newest staged for
/// it. dendro drops such a row; it is skipped before it is staged, because
/// the row that states a stream's schema or metadata is the first after a
/// change, and a dropped one would leave the rows after it without one.
fn at_or_below(newest: &HashMap<String, i64>, stream: &str, ts: u64) -> bool {
    newest.get(stream).is_some_and(|&n| ts as i64 <= n)
}

impl SourceRecorder {
    pub fn source_id(&self) -> i64 {
        self.writer.source_id()
    }

    /// The rows not staged because their timestamp was at or below the
    /// newest row staged for their stream, as when a source's clock steps
    /// back. The first is logged as a warning; later ones are only counted.
    pub fn rows_behind(&self) -> u64 {
        self.behind
    }

    /// Count a row skipped by [`at_or_below`].
    fn skip_behind(behind: &mut u64, source_id: i64, stream: &str, ts: u64) {
        if *behind == 0 {
            tracing::warn!(
                "source {source_id}, stream {stream}: a row at {ts} is at or below the newest \
                 row recorded for it; rows that do not advance their stream are not recorded"
            );
        }
        *behind += 1;
    }

    /// Account one staged row of `stream` to its open segment.
    fn add_row(&mut self, stream: &str, bytes: usize, ts: u64) {
        self.account(stream).add_row(bytes, ts as i64);
        self.newest.insert(stream.to_string(), ts as i64);
        if !self.opened.contains_key(stream) {
            self.opened.insert(stream.to_string(), ts as i64);
        }
    }

    /// Forget what the open segments of `batch` carried, as they are handed
    /// to the writer to seal: the next row of each starts a segment and
    /// states its schema or metadata again.
    fn sealing(&mut self, batch: &[String]) {
        for stream in batch {
            if let Some(state) = self.groups.get_mut(stream) {
                state.anchored = None;
            }
            if let Some(state) = self.samplers.get_mut(stream) {
                state.described.clear();
            }
            self.opened.remove(stream);
        }
    }

    fn account(&mut self, stream: &str) -> &mut SegmentAccount {
        let (key, policy) = (&self.source_key, &self.config.seal);
        self.accounts
            .entry(stream.to_string())
            .or_insert_with(|| SegmentAccount::open_first(stream, key, policy))
    }

    /// One snapshot's rows for this source, to commit with
    /// [`ArchiveWriter::commit`]. `ts` is the tick's timestamp and
    /// `wall_offset` the wall clock's reading minus it, in nanoseconds.
    pub fn stage(
        &mut self,
        snapshot: &Snapshot,
        ts: u64,
        wall_offset: i64,
    ) -> Result<Staged, Error> {
        let mut rows = Vec::new();
        match snapshot {
            Snapshot::V3(v3) => {
                let mut done: HashSet<&str> = HashSet::new();
                for g in &v3.groups {
                    if !done.insert(g.name.as_str()) {
                        continue;
                    }
                    self.stage_group(g, ts, wall_offset, &mut rows)?;
                }
            }
            Snapshot::V1(s) => self.stage_flat(
                &s.counters,
                &s.gauges,
                (&s.histograms, &s.gauge_histograms),
                ts,
                wall_offset,
                &mut rows,
            )?,
            Snapshot::V2(s) => self.stage_flat(
                &s.counters,
                &s.gauges,
                (&s.histograms, &s.gauge_histograms),
                ts,
                wall_offset,
                &mut rows,
            )?,
        }
        Ok(Staged {
            source_id: self.writer.source_id(),
            rows,
        })
    }

    /// One pass off a replication stream, in the order its rows arrived.
    ///
    /// A long row is written long. Each key an
    /// [`Occupants`](StreamedGroup::Occupants) row describes is mapped to an
    /// occupant number by the occupant's identity, its `__uid__` or else its
    /// labels, as the wide path numbers occupants: labels sent again for a
    /// live occupant (a reconnect) keep its number, a key described with
    /// other labels (a restarted producer reusing keys) gets the other
    /// occupant's, and a group that changes form keeps its series. A key is
    /// forgotten when a written row does not contain it; the producer
    /// describes it again if it returns. An occupant whose key was never
    /// described, or a row whose columns were never anchored, is skipped
    /// with one warning per group and cause.
    pub fn stage_streamed(
        &mut self,
        groups: Vec<StreamedGroup>,
        ts: u64,
        wall_offset: i64,
    ) -> Result<Staged, Error> {
        let mut rows = Vec::new();
        let mut done: HashSet<String> = HashSet::new();
        for g in groups {
            match g {
                StreamedGroup::Wide(g) => {
                    if done.insert(g.name.clone()) {
                        self.stage_group(&g, ts, wall_offset, &mut rows)?;
                    }
                }
                StreamedGroup::Long { name, row } => {
                    if done.insert(name.clone()) {
                        self.stage_long_row(&name, row, ts, wall_offset, &mut rows)?;
                    }
                }
                StreamedGroup::Occupants { table, occupants } => {
                    let state = self.groups.entry(table).or_default();
                    if state.long == Some(false) {
                        continue;
                    }
                    // A key described again is resolved again: its labels
                    // may now name another occupant (a restarted producer
                    // reusing keys).
                    for o in occupants {
                        state.keys.remove(&o.occupant);
                        state.announced.insert(o.occupant, o.labels);
                    }
                }
            }
        }
        Ok(Staged {
            source_id: self.writer.source_id(),
            rows,
        })
    }

    fn stage_long_row(
        &mut self,
        name: &str,
        row: WalLongRow,
        ts: u64,
        wall_offset: i64,
        rows: &mut Vec<DWalRow>,
    ) -> Result<(), Error> {
        let state = self.groups.entry(name.to_string()).or_default();
        if state.long == Some(false) {
            if state.first_warning(WARN_WIDE) {
                tracing::warn!("group {name} is recorded wide and arrived long; skipped");
            }
            return Ok(());
        }
        // The columns are taken before the dedup below: the producer sends
        // them once, and a row skipped as a repeat would otherwise lose them
        // for the rest of the connection.
        // The long layout has no gauge histogram columns: their values are
        // dropped, with a warning once per group, and the rest of the row is
        // written, as the other cases a long row cannot be written are
        // skipped rather than ending the recording. A producer sends a group
        // holding one wide (`GroupBuilder` never makes it long).
        if (row
            .schema
            .as_ref()
            .is_some_and(|s| !s.gauge_histograms.is_empty())
            || row.occupants.iter().any(|o| !o.gauge_histograms.is_empty()))
            && state.first_warning(WARN_GAUGE_HISTOGRAMS)
        {
            tracing::warn!(
                "group {name}: a long row carries gauge histograms, which a long table cannot \
                 hold; their values are dropped (warned once)"
            );
        }
        if let Some(schema) = &row.schema {
            if state.wire.as_ref().map(|(h, _)| *h) != Some(row.schema_hash) {
                let shared = shared_keys(schema);
                let mut changed = false;
                let mut map = |kind: usize, list: &[MetricDesc]| -> Vec<usize> {
                    list.iter()
                        .map(|d| {
                            let column = MetricDesc {
                                name: d.name.clone(),
                                metadata: d
                                    .metadata
                                    .iter()
                                    .filter(|(k, _)| !shared.contains_key(*k))
                                    .map(|(k, v)| (k.clone(), v.clone()))
                                    .collect(),
                            };
                            let (c, added) = state.columns.wire_column(kind, &column);
                            changed |= added;
                            c
                        })
                        .collect()
                };
                let wire = WireColumns {
                    columns: [
                        map(COUNTERS, &schema.counters),
                        map(GAUGES, &schema.gauges),
                        map(HISTOGRAMS, &schema.histograms),
                        map(FLOAT_COUNTERS, &schema.float_counters),
                        map(FLOAT_GAUGES, &schema.float_gauges),
                    ],
                    shared,
                };
                if changed {
                    state.columns.hash = state.columns.schema.hash();
                }
                state.wire = Some((row.schema_hash, Arc::new(wire)));
            }
        }
        let key = row.window.map(|(_, end)| end).unwrap_or(ts);
        if state.last_key == Some(key) {
            return Ok(());
        }
        if at_or_below(&self.newest, name, ts) {
            Self::skip_behind(&mut self.behind, self.writer.source_id(), name, ts);
            return Ok(());
        }
        let wire = match &state.wire {
            Some((hash, wire)) if *hash == row.schema_hash => Arc::clone(wire),
            _ => {
                if state.first_warning(WARN_ANCHOR) {
                    tracing::warn!(
                        "group {name}: a long row arrived before its columns; skipped (warned once)"
                    );
                }
                return Ok(());
            }
        };
        state.long = Some(true);
        state.last_key = Some(key);
        let widths = kind_widths(&state.columns.schema);
        let mut present = Vec::with_capacity(row.occupants.len());
        let mut first_seen = Vec::new();
        let mut present_keys = HashSet::with_capacity(row.occupants.len());
        for o in row.occupants {
            present_keys.insert(o.occupant);
            if [
                o.counters.len(),
                o.gauges.len(),
                o.histograms.len(),
                o.float_counters.len(),
                o.float_gauges.len(),
            ] != wire.columns.each_ref().map(Vec::len)
            {
                if state.first_warning(WARN_WIDTH) {
                    tracing::warn!(
                        "group {name}: an occupant does not match its columns; skipped (warned once)"
                    );
                }
                continue;
            }
            let resolved = match state.keys.get(&o.occupant) {
                Some(found) => Some(found.clone()),
                None => state.announced.remove(&o.occupant).map(|mut labels| {
                    for (k, v) in &wire.shared {
                        labels.entry(k.clone()).or_insert_with(|| v.clone());
                    }
                    let number = state.number(&occupant_identity(&labels));
                    let found = (number, Arc::new(labels));
                    state.keys.insert(o.occupant, found.clone());
                    found
                }),
            };
            let Some((number, labels)) = resolved else {
                if state.first_warning(WARN_LABELS) {
                    tracing::warn!(
                        "group {name}: occupant key {} arrived without labels; skipped \
                         (warned once)",
                        o.occupant
                    );
                }
                continue;
            };
            if state.present(number, ts) {
                first_seen.push(Occupant {
                    occupant: number,
                    labels: labels.as_ref().clone(),
                });
            }
            state.seen.entry(number).or_insert(labels);
            let mut occ = empty_occupant(number, widths);
            for (i, v) in o.counters.into_iter().enumerate() {
                occ.counters[wire.columns[COUNTERS][i]] = v;
            }
            for (i, v) in o.gauges.into_iter().enumerate() {
                occ.gauges[wire.columns[GAUGES][i]] = v;
            }
            for (i, v) in o.histograms.into_iter().enumerate() {
                occ.histograms[wire.columns[HISTOGRAMS][i]] = v;
            }
            for (i, v) in o.float_counters.into_iter().enumerate() {
                occ.float_counters[wire.columns[FLOAT_COUNTERS][i]] = v;
            }
            for (i, v) in o.float_gauges.into_iter().enumerate() {
                occ.float_gauges[wire.columns[FLOAT_GAUGES][i]] = v;
            }
            present.push(occ);
        }
        // The producer describes a key again whenever it returns after a row
        // without it, so a key absent from this row need not be kept.
        state.keys.retain(|k, _| present_keys.contains(k));
        state.announced.retain(|k, _| present_keys.contains(k));
        self.write_long(name, row.window, present, first_seen, ts, wall_offset, rows)
    }

    /// A V1/V2 snapshot: one row per `sampler` label (`"unattributed"`
    /// without one), skipped when the sampler's newest window has not
    /// advanced, each metric's metadata carried on its first row in a
    /// segment. The `.rez` v3 writer's rule, so the two tables match.
    fn stage_flat(
        &mut self,
        counters: &[metriken_model::Counter],
        gauges: &[metriken_model::Gauge],
        (histograms, gauge_histograms): (
            &[metriken_model::Histogram],
            &[metriken_model::Histogram],
        ),
        ts: u64,
        wall_offset: i64,
        rows: &mut Vec<DWalRow>,
    ) -> Result<(), Error> {
        use crate::builder::{cells_approx_bytes, Cell, CellValue};
        use crate::wal::{WalCell, WalValue};

        struct Entry<'a> {
            name: &'a str,
            metadata: &'a HashMap<String, String>,
            window: Option<(u64, u64)>,
            value: CellValue<'a>,
        }
        /// An entry, the column it is written to and the metadata written
        /// for it.
        type Keyed<'k, 'a> = (usize, Cow<'k, HashMap<String, String>>, &'k Entry<'a>);
        let sampler_of = |m: &HashMap<String, String>| -> String {
            m.get("sampler")
                .cloned()
                .unwrap_or_else(|| "unattributed".to_string())
        };
        let mut by_sampler: BTreeMap<String, Vec<Entry<'_>>> = BTreeMap::new();
        for c in counters {
            by_sampler
                .entry(sampler_of(&c.metadata))
                .or_default()
                .push(Entry {
                    name: &c.name,
                    metadata: &c.metadata,
                    window: c.window.map(|w| (w.begin_ns, w.end_ns)),
                    value: CellValue::Counter(c.value),
                });
        }
        for g in gauges {
            by_sampler
                .entry(sampler_of(&g.metadata))
                .or_default()
                .push(Entry {
                    name: &g.name,
                    metadata: &g.metadata,
                    window: g.window.map(|w| (w.begin_ns, w.end_ns)),
                    value: CellValue::Gauge(g.value),
                });
        }
        for h in histograms {
            by_sampler
                .entry(sampler_of(&h.metadata))
                .or_default()
                .push(Entry {
                    name: &h.name,
                    metadata: &h.metadata,
                    window: h.window.map(|w| (w.begin_ns, w.end_ns)),
                    value: CellValue::Histogram(&h.value),
                });
        }
        for h in gauge_histograms {
            by_sampler
                .entry(sampler_of(&h.metadata))
                .or_default()
                .push(Entry {
                    name: &h.name,
                    metadata: &h.metadata,
                    window: h.window.map(|w| (w.begin_ns, w.end_ns)),
                    value: CellValue::GaugeHistogram(&h.value),
                });
        }

        for (sampler, entries) in by_sampler {
            // A `/` would make the table look like a group's to a reader.
            if sampler.contains('/') {
                tracing::warn!("sampler {sampler:?} contains '/'; its metrics are skipped");
                continue;
            }
            let key = entries
                .iter()
                .filter_map(|e| e.window.map(|(_, end)| end))
                .max()
                .unwrap_or(ts);
            let state = self.samplers.entry(sampler.clone()).or_default();
            if state.last_key.is_some_and(|last| key <= last) {
                continue;
            }
            if at_or_below(&self.newest, &sampler, ts) {
                Self::skip_behind(&mut self.behind, self.writer.source_id(), &sampler, ts);
                continue;
            }
            state.last_key = Some(key);
            // Each entry's column and the metadata written for it. An entry
            // written under a key other than its name gets `metric = <name>`
            // unless its metadata has `metric`; readers name a series by
            // `metric`. An entry repeating one already in the row is dropped.
            let mut keyed: Vec<Keyed<'_, '_>> = Vec::with_capacity(entries.len());
            let mut in_row: HashSet<usize> = HashSet::with_capacity(entries.len());
            for e in &entries {
                let kind = match e.value {
                    CellValue::Counter(_) => "counter",
                    CellValue::Gauge(_) => "gauge",
                    CellValue::Histogram(_) => "histogram",
                    CellValue::GaugeHistogram(_) => "gauge_histogram",
                };
                let column = state.column_index(e.name, kind, e.metadata);
                if !in_row.insert(column) {
                    if !state.warned_repeat {
                        state.warned_repeat = true;
                        tracing::warn!(
                            "sampler {sampler}: a snapshot repeats the entry {:?} with the same \
                             kind and metadata; the first is recorded (warned once)",
                            e.name
                        );
                    }
                    continue;
                }
                let renamed = state.columns[column].key != e.name;
                let metadata = if renamed && !e.metadata.contains_key("metric") {
                    let mut m = e.metadata.clone();
                    m.insert("metric".to_string(), e.name.to_string());
                    Cow::Owned(m)
                } else {
                    Cow::Borrowed(e.metadata)
                };
                keyed.push((column, metadata, e));
            }
            let cells: Vec<WalCell> = keyed
                .iter()
                .map(|(column, metadata, e)| WalCell {
                    name: state.columns[*column].key.clone(),
                    metadata: state.described.insert(*column).then(|| {
                        metadata
                            .iter()
                            .map(|(k, v)| (k.clone(), v.clone()))
                            .collect()
                    }),
                    value: match e.value {
                        CellValue::Counter(v) => WalValue::Counter(v),
                        CellValue::Gauge(v) => WalValue::Gauge(v),
                        CellValue::Histogram(h) => WalValue::Histogram(
                            h.config().grouping_power(),
                            h.config().max_value_power(),
                            h.as_slice().to_vec(),
                        ),
                        CellValue::GaugeHistogram(h) => WalValue::GaugeHistogram(
                            h.config().grouping_power(),
                            h.config().max_value_power(),
                            h.as_slice().to_vec(),
                        ),
                    },
                    window: e.window,
                })
                .collect();
            let bytes = cells_approx_bytes(
                &keyed
                    .iter()
                    .map(|(column, metadata, e)| Cell {
                        name: &state.columns[*column].key,
                        metadata,
                        window: e
                            .window
                            .map(|(begin_ns, end_ns)| crate::window::Window { begin_ns, end_ns }),
                        value: match e.value {
                            CellValue::Counter(v) => CellValue::Counter(v),
                            CellValue::Gauge(v) => CellValue::Gauge(v),
                            CellValue::Histogram(h) => CellValue::Histogram(h),
                            CellValue::GaugeHistogram(h) => CellValue::GaugeHistogram(h),
                        },
                    })
                    .collect::<Vec<_>>(),
            );
            rows.push(DWalRow {
                stream: sampler.clone(),
                ts: ts as i64,
                wall_offset,
                row: wal::encode_wal_row(&cells)?,
            });
            self.add_row(&sampler, bytes, ts);
        }
        Ok(())
    }

    fn stage_group(
        &mut self,
        g: &GroupSnapshot,
        ts: u64,
        wall_offset: i64,
        rows: &mut Vec<DWalRow>,
    ) -> Result<(), Error> {
        if g.validate().is_err() {
            tracing::warn!("group {} failed validation; skipped this tick", g.name);
            return Ok(());
        }
        let long_groups = self.config.long_groups;
        let state = self.groups.entry(g.name.clone()).or_default();
        let key = g.window.map(|w| w.end_ns).unwrap_or(ts);
        // A group with no members has no values to record, and its schema
        // must not decide whether the group is long.
        if g.counters.is_empty()
            && g.gauges.is_empty()
            && g.histograms.is_empty()
            && g.gauge_histograms.is_empty()
            && g.float_counters.is_empty()
            && g.float_gauges.is_empty()
        {
            state.last_key = Some(key);
            return Ok(());
        }
        // The layout is taken before the dedup: a streamed schema arrives
        // once, and a row skipped as a repeat would otherwise lose it.
        let layout = state.layout(g, long_groups);
        if state.last_key == Some(key) {
            return Ok(());
        }
        if at_or_below(&self.newest, &g.name, ts) {
            Self::skip_behind(&mut self.behind, self.writer.source_id(), &g.name, ts);
            return Ok(());
        }
        let Some(layout) = layout else {
            tracing::warn!(
                "group {} arrived without a schema it has sent before; skipped",
                g.name
            );
            return Ok(());
        };
        let gauge_histograms = match layout.as_ref() {
            Layout::Wide(s) => s.gauge_histograms.len(),
            // A group is made long on its first schema, which held no gauge
            // histogram; one that gains one later is written long without
            // its gauge histogram values, warned once per group.
            Layout::Long(_) => {
                if !g.gauge_histograms.is_empty() && state.first_warning(WARN_GAUGE_HISTOGRAMS) {
                    tracing::warn!(
                        "group {}: gauge histograms arrived in a group written long, which \
                         has no columns for them; their values are dropped (warned once)",
                        g.name
                    );
                }
                g.gauge_histograms.len()
            }
        };
        if layout.arity()
            != [
                g.counters.len(),
                g.gauges.len(),
                g.histograms.len(),
                g.float_counters.len(),
                g.float_gauges.len(),
            ]
            || gauge_histograms != g.gauge_histograms.len()
        {
            tracing::warn!(
                "group {} does not match its cached schema; skipped this tick",
                g.name
            );
            return Ok(());
        }
        state.last_key = Some(key);
        let window = g.window.map(|w| (w.begin_ns, w.end_ns));
        match layout.as_ref() {
            Layout::Wide(schema) => {
                let anchor = state.anchored.replace(g.schema_hash) != Some(g.schema_hash);
                let row = metriken_model::convert::wal_group_row(
                    g,
                    anchor.then(|| schema.as_ref().clone()),
                );
                let bytes = metriken_model::cost::group_approx_bytes(g);
                rows.push(DWalRow {
                    stream: g.name.clone(),
                    ts: ts as i64,
                    wall_offset,
                    row: wal::encode_wal_group_row(&row)?,
                });
                self.add_row(&g.name, bytes, ts);
            }
            Layout::Long(l) => {
                let mut present = Vec::new();
                let mut first_seen = Vec::new();
                let widths = kind_widths(&state.columns.schema);
                for slot in &l.slots {
                    let any = slot.counters.iter().any(|&(m, _)| g.counters[m].is_some())
                        || slot.gauges.iter().any(|&(m, _)| g.gauges[m].is_some())
                        || slot
                            .histograms
                            .iter()
                            .any(|&(m, _)| g.histograms[m].is_some())
                        || slot
                            .float_counters
                            .iter()
                            .any(|&(m, _)| g.float_counters[m].is_some())
                        || slot
                            .float_gauges
                            .iter()
                            .any(|&(m, _)| g.float_gauges[m].is_some());
                    if !any {
                        continue;
                    }
                    let mut occ = empty_occupant(0, widths);
                    for &(m, c) in &slot.counters {
                        occ.counters[c] = g.counters[m];
                    }
                    for &(m, c) in &slot.gauges {
                        occ.gauges[c] = g.gauges[m];
                    }
                    for &(m, c) in &slot.float_counters {
                        occ.float_counters[c] = g.float_counters[m];
                    }
                    for &(m, c) in &slot.float_gauges {
                        occ.float_gauges[c] = g.float_gauges[m];
                    }
                    for &(m, c) in &slot.histograms {
                        occ.histograms[c] = g.histograms[m].as_ref().map(|h| {
                            (
                                h.config().grouping_power(),
                                h.config().max_value_power(),
                                h.as_slice().to_vec(),
                            )
                        });
                    }
                    let number = match slot.number.load(Ordering::Relaxed) {
                        UNNUMBERED => {
                            let number = state.number(&slot.identity);
                            slot.number.store(number, Ordering::Relaxed);
                            number
                        }
                        number => number,
                    };
                    if state.present(number, ts) {
                        first_seen.push(Occupant {
                            occupant: number,
                            labels: slot.labels.as_ref().clone(),
                        });
                    }
                    state
                        .seen
                        .entry(number)
                        .or_insert_with(|| Arc::clone(&slot.labels));
                    occ.occupant = number;
                    present.push(occ);
                }
                self.write_long(&g.name, window, present, first_seen, ts, wall_offset, rows)?;
            }
        }
        Ok(())
    }

    /// Write one tick of a long group: `present` already numbered, and
    /// `first_seen` the occupants numbered this tick. Anchors the columns on
    /// the segment's first row, and restates the occupants seen since the
    /// last restatement when one is due.
    #[allow(clippy::too_many_arguments)]
    fn write_long(
        &mut self,
        name: &str,
        window: Option<(u64, u64)>,
        present: Vec<LongOccupant>,
        first_seen: Vec<Occupant>,
        ts: u64,
        wall_offset: i64,
        rows: &mut Vec<DWalRow>,
    ) -> Result<(), Error> {
        self.long
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((self.writer.source_id(), name.to_string()));
        let state = self
            .groups
            .get_mut(name)
            .expect("the caller made the group's state");
        // A tick with no occupant present has nothing to record, and
        // writing it could put rows in a long stream before its
        // occupant stream exists.
        if present.is_empty() {
            return Ok(());
        }
        let hash = state.columns.hash;
        let anchor = state.anchored.replace(hash) != Some(hash);
        let row = WalLongRow {
            schema_hash: hash,
            schema: anchor.then(|| state.columns.schema.clone()),
            window,
            occupants: present,
        };
        let bytes = wal::wal_long_row_approx_bytes(&row);
        rows.push(DWalRow {
            stream: name.to_string(),
            ts: ts as i64,
            wall_offset,
            row: wal::encode_wal_long_row(&row)?,
        });
        // Restate every occupant seen since the last restatement,
        // so a live occupant's labels stay inside retention.
        let due = match state.last_restated {
            None => {
                state.last_restated = Some(ts);
                false
            }
            Some(t) => ts.saturating_sub(t) >= self.config.restate_every_ns,
        };
        let mut labels_rows = first_seen;
        if due {
            state.last_restated = Some(ts);
            let fresh: HashSet<u64> = labels_rows.iter().map(|o| o.occupant).collect();
            labels_rows.extend(
                std::mem::take(&mut state.seen)
                    .into_iter()
                    .filter(|(n, _)| !fresh.contains(n))
                    .map(|(occupant, labels)| Occupant {
                        occupant,
                        labels: labels.as_ref().clone(),
                    }),
            );
        }
        let stream = occupants::stream_of(name);
        if !labels_rows.is_empty() {
            let n = labels_rows.len();
            rows.push(DWalRow {
                stream: stream.clone(),
                ts: ts as i64,
                wall_offset,
                row: occupants::encode_wal_row(&labels_rows),
            });
            self.add_row(&stream, n * 64, ts);
        }
        self.add_row(name, bytes, ts);
        Ok(())
    }

    /// Seal every stream whose open segment is due. Call once per tick,
    /// after [`ArchiveWriter::commit`].
    ///
    /// When several passes were committed since the last check (frames
    /// that queued behind a slow seal), a stream past the policy's
    /// `max_rows` is sealed as several segments of at most `max_rows` rows
    /// each. One exception: if a part of the split cannot be encoded on its
    /// own (dendro's check that the parts cover every row fails), dendro
    /// logs a warning and seals the stream's rows as one segment.
    pub fn maybe_seal(&mut self) -> Result<(), Error> {
        let now = Instant::now();
        let policy = &self.config.seal;
        let mut batch = Vec::new();
        for (stream, account) in &mut self.accounts {
            if account.is_due(now) {
                account.rotate(policy, now);
                batch.push(stream.clone());
            }
        }
        self.sealing(&batch);
        if batch.is_empty() {
            return Ok(());
        }
        self.writer
            .seal_capped(batch, self.config.seal.max_rows)
            .map_err(boxed)
    }

    /// Merge `patch` into this source's metadata while it records: a key in
    /// `patch` replaces that key, and every other key is kept. Ordered with
    /// the ticks around it, so a patch sent after a tick's commit lands after
    /// that tick, and before [`finalize`](Self::finalize) when sent first.
    ///
    /// For facts learned during a recording, such as the events marking
    /// where a wrapped command started and ended. Fire-and-forget: a patch
    /// the writer cannot apply is logged and skipped, not an error here;
    /// [`sync`](Self::sync) and read it back to know it landed.
    pub fn update_metadata(&mut self, patch: BTreeMap<String, String>) -> Result<(), Error> {
        self.writer.update_metadata(patch).map_err(boxed)
    }

    /// Replace this source's labels and metadata with these while it
    /// records, ordered with the ticks around it like
    /// [`update_metadata`](Self::update_metadata) and, like it,
    /// fire-and-forget. A key absent from either map is removed, except
    /// dendro's `encoder` and `writer_sessions`, which keep their stored
    /// values; `events` is written as given. For writing the identity layers
    /// ([`layers::append`](crate::layers::append)), which rewrite both maps.
    pub fn set_identity(
        &mut self,
        labels: BTreeMap<String, String>,
        metadata: BTreeMap<String, String>,
    ) -> Result<(), Error> {
        self.writer.set_identity(labels, metadata).map_err(boxed)
    }

    /// Wait until everything this source sent has landed, so a reader sees
    /// its last tick.
    pub fn sync(&mut self) -> Result<(), Error> {
        self.writer.sync().map_err(boxed)
    }

    /// Drop everything older than `cutoff_ns`. Occupant streams keep one
    /// restatement period more, so a row just inside the cutoff can still
    /// find its occupant's labels.
    ///
    /// A stream whose open segment started before the cutoff is sealed
    /// first. Retention keeps a stream's unsealed rows whatever their
    /// timestamp, so an open segment that started before the cutoff would
    /// hold rows older than it until the stream next sealed. Sealed, the
    /// rows stay together in a segment that retention
    /// keeps until its last row is older than the cutoff. A retention
    /// window shorter than the seal policy's `max_age` therefore also
    /// bounds segment age, and up to about twice the window is kept: a
    /// segment sealed when its first row fell behind holds nearly a window
    /// of rows, all kept until the last of them falls behind too.
    ///
    /// A long table's occupants not present in any row since the cutoff are
    /// forgotten, so a writer whose occupants come and go holds only those
    /// of the retention window. One that returns is numbered afresh, under
    /// a number no other occupant had, and its labels are written again: a
    /// reader shows its rows from before and after as two series that
    /// differ only in `__occupant__`.
    pub fn evict_before(&mut self, cutoff_ns: u64) -> Result<(), Error> {
        for state in self.groups.values_mut() {
            state.forget_before(cutoff_ns);
        }
        let now = Instant::now();
        let mut batch: Vec<String> = self
            .opened
            .iter()
            .filter(|(s, first)| **first < cutoff_ns as i64 && occupants::table_of(s).is_none())
            .map(|(s, _)| s.clone())
            .collect();
        batch.sort();
        for stream in &batch {
            if let Some(account) = self.accounts.get_mut(stream) {
                account.rotate(&self.config.seal, now);
            }
        }
        self.sealing(&batch);
        if !batch.is_empty() {
            self.writer
                .seal_capped(batch, self.config.seal.max_rows)
                .map_err(boxed)?;
        }
        self.writer
            .evict_streams_before(
                cutoff_ns as i64,
                Box::new(|s: &str| occupants::table_of(s).is_none()),
            )
            .map_err(boxed)?;
        let lagged = cutoff_ns.saturating_sub(self.config.restate_every_ns);
        self.writer
            .evict_streams_before(
                lagged as i64,
                Box::new(|s: &str| occupants::table_of(s).is_some()),
            )
            .map_err(boxed)?;
        Ok(())
    }

    /// Delete the rows of `streams` after each one's newest segment (every
    /// row of a stream with no segment) and stop sealing them; their
    /// segments are kept. Used for a stream whose rows cannot be
    /// encoded (see [`ArchiveWriter::create_isolated`]).
    pub(crate) fn discard_streams(&mut self, streams: &[String]) -> Result<(), Error> {
        let gone: HashSet<String> = streams.iter().cloned().collect();
        if gone.is_empty() {
            return Ok(());
        }
        for stream in &gone {
            self.accounts.remove(stream);
            self.opened.remove(stream);
            self.groups.remove(stream);
            self.samplers.remove(stream);
        }
        self.writer
            .discard_live_rows(Box::new(move |s: &str| gone.contains(s)))
            .map_err(boxed)?;
        Ok(())
    }

    /// Seal every stream's tail and mark the source complete. `last` is the
    /// last tick's `(ts, wall_offset)`. In an archive made by
    /// [`ArchiveWriter::create_isolated`], the rows after the newest segment of
    /// each stream that failed to encode, at this seal or before, are deleted
    /// before the source is marked complete. The segments the stream sealed
    /// before the failure are kept, and the stream stays listed by
    /// [`ArchiveWriter::encode_failures`].
    pub fn finalize(mut self, last: (u64, i64)) -> Result<(), Error> {
        let batch: Vec<String> = self.accounts.keys().cloned().collect();
        if !batch.is_empty() {
            self.writer
                .seal_capped(batch, self.config.seal.max_rows)
                .map_err(boxed)?;
        }
        if self.failures.is_some() {
            self.writer.sync().map_err(boxed)?;
            let failed: Vec<String> =
                encode_failures_of(self.failures.as_ref(), self.writer.source_id())
                    .into_iter()
                    .map(|f| f.stream)
                    .collect();
            self.discard_streams(&failed)?;
        }
        self.writer.finalize((last.0 as i64, last.1)).map_err(boxed)
    }
}

#[cfg(test)]
mod row_form_tests {
    use super::*;
    use crate::wal::WalGroupRow;

    /// The decoder tells the two row types apart by their field counts, so
    /// those must differ and match what the encoders write.
    #[test]
    fn group_and_long_rows_encode_as_arrays_of_different_lengths() {
        assert_ne!(GROUP_ROW_FIELDS, LONG_ROW_FIELDS);
        let group = wal::encode_wal_group_row(&WalGroupRow {
            schema_hash: (1, 2),
            schema: None,
            window: None,
            counters: Vec::new(),
            gauges: Vec::new(),
            histograms: Vec::new(),
            gauge_histograms: Vec::new(),
            float_counters: Vec::new(),
            float_gauges: Vec::new(),
        })
        .unwrap();
        let long = wal::encode_wal_long_row(&WalLongRow {
            schema_hash: (1, 2),
            schema: None,
            window: None,
            occupants: Vec::new(),
        })
        .unwrap();
        assert_eq!(row_form(&group), Some(RowForm::Group));
        assert_eq!(row_form(&long), Some(RowForm::Long));
        // With a schema inside, as the producer splices it on an anchor row.
        let schema = GroupSchema::default();
        let anchored_group = wal::encode_wal_group_row_with_schema(&group, &schema).unwrap();
        let mut anchored = wal::decode_wal_long_row(&long).unwrap();
        anchored.schema = Some(schema);
        let anchored_long = wal::encode_wal_long_row(&anchored).unwrap();
        assert_eq!(row_form(&anchored_group), Some(RowForm::Group));
        assert_eq!(row_form(&anchored_long), Some(RowForm::Long));
        assert_eq!(row_form(&[]), None);
        assert_eq!(row_form(&[0x93]), None);
    }
}

#[cfg(test)]
mod retention_tests {
    use std::time::{Duration, SystemTime};

    use super::*;

    const S: u64 = 1_000_000_000;
    const BASE: u64 = 1_700_000_000 * S;

    /// A slotted group of one gauge per `(slot, uid)`.
    fn snapshot(t: u64, holders: &[(u64, &str)]) -> Snapshot {
        let mut schema = GroupSchema::default();
        let mut gauges = Vec::new();
        for &(slot, uid) in holders {
            schema.gauges.push(MetricDesc {
                name: format!("g/{slot}"),
                metadata: [("metric", "g"), ("id", &slot.to_string()), ("__uid__", uid)]
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            });
            gauges.push(Some(t as i64));
        }
        Snapshot::V3(metriken_model::SnapshotV3 {
            systemtime: SystemTime::UNIX_EPOCH + Duration::from_nanos(BASE + t * S),
            duration: Duration::from_millis(1),
            metadata: HashMap::new(),
            groups: vec![GroupSnapshot {
                name: "t/g".to_string(),
                schema_hash: schema.hash(),
                schema: Some(Arc::new(schema)),
                window: None,
                counters: Vec::new(),
                gauges,
                histograms: Vec::new(),
                gauge_histograms: Vec::new(),
                float_counters: Vec::new(),
                float_gauges: Vec::new(),
            }],
        })
    }

    /// An occupant that retention forgets is numbered afresh when it
    /// returns, even when its group's schema is one the writer has cached
    /// with the old number, and the maps keep only the occupants seen
    /// since the cutoff.
    #[test]
    fn retention_forgets_an_occupant_and_numbers_it_afresh() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer =
            ArchiveWriter::create(&dir.path().join("a.dendro"), WriterConfig::default()).unwrap();
        let mut source = writer
            .add_source(BTreeMap::new(), BTreeMap::new(), BASE)
            .unwrap();
        let both = [(0, "a"), (1, "s")];
        let mut stage = |source: &mut SourceRecorder, t: u64, holders: &[(u64, &str)]| {
            let staged = source
                .stage(&snapshot(t, holders), BASE + t * S, 0)
                .unwrap();
            writer.commit(vec![staged]).unwrap();
        };
        for t in 0..5 {
            stage(&mut source, t, &both);
        }
        for t in 5..12 {
            stage(&mut source, t, &[(1, "s")]);
        }
        let state = &source.groups["t/g"];
        assert_eq!(state.occupants.len(), 2);
        source.evict_before(BASE + 10 * S).unwrap();
        let state = &source.groups["t/g"];
        assert_eq!(state.occupants.keys().collect::<Vec<_>>(), ["uid:s"]);
        assert_eq!(state.described.keys().collect::<Vec<_>>(), [&1]);
        // The schema of ticks 0 to 4 again: its cached layout numbered `a` 0.
        stage(&mut source, 12, &both);
        let state = &source.groups["t/g"];
        assert_eq!(state.occupants["uid:a"], 2);
        assert_eq!(state.occupants["uid:s"], 1);
        let mut described: Vec<u64> = state.described.keys().copied().collect();
        described.sort();
        assert_eq!(described, [1, 2]);
        source.finalize((BASE + 12 * S, 0)).unwrap();
        writer.join().unwrap();
    }

    /// An occupant's newest row, not the last one it was noted in, decides
    /// whether retention forgets it: a row behind an earlier one does not
    /// make a present occupant look departed.
    #[test]
    fn an_occupant_noted_behind_keeps_its_newest_row() {
        let mut state = GroupState::default();
        let number = state.number("uid:a");
        assert!(state.present(number, 10));
        assert!(!state.present(number, 2));
        state.forget_before(5);
        assert_eq!(state.occupants.get("uid:a"), Some(&number));
        assert_eq!(state.described.get(&number), Some(&10));
        state.forget_before(11);
        assert!(state.occupants.is_empty());
        let again = state.number("uid:a");
        assert_ne!(again, number);
        assert!(state.present(again, 12));
    }

    /// A row staged behind its stream's newest (a clock stepped back) is
    /// skipped before its occupants are noted, so it neither ages an
    /// occupant nor splits its series.
    #[test]
    fn a_row_staged_behind_does_not_age_an_occupant() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer =
            ArchiveWriter::create(&dir.path().join("a.dendro"), WriterConfig::default()).unwrap();
        let mut source = writer
            .add_source(BTreeMap::new(), BTreeMap::new(), BASE)
            .unwrap();
        for t in [10, 2] {
            let staged = source
                .stage(&snapshot(t, &[(0, "a")]), BASE + t * S, 0)
                .unwrap();
            writer.commit(vec![staged]).unwrap();
        }
        assert_eq!(source.rows_behind(), 1);
        source.evict_before(BASE + 5 * S).unwrap();
        let state = &source.groups["t/g"];
        assert_eq!(state.occupants.get("uid:a"), Some(&0));
        assert_eq!(state.described.get(&0), Some(&(BASE + 10 * S)));
        let staged = source
            .stage(&snapshot(11, &[(0, "a")]), BASE + 11 * S, 0)
            .unwrap();
        writer.commit(vec![staged]).unwrap();
        assert_eq!(source.groups["t/g"].occupants["uid:a"], 0);
        source.finalize((BASE + 11 * S, 0)).unwrap();
        writer.join().unwrap();
    }

    /// Without retention nothing is forgotten, and occupants are numbered
    /// in the order they first appear, as before retention forgot any.
    #[test]
    fn without_retention_every_occupant_keeps_its_number() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer =
            ArchiveWriter::create(&dir.path().join("a.dendro"), WriterConfig::default()).unwrap();
        let mut source = writer
            .add_source(BTreeMap::new(), BTreeMap::new(), BASE)
            .unwrap();
        let uids: Vec<String> = (0..50).map(|i| format!("u{i}")).collect();
        for (t, uid) in uids.iter().enumerate() {
            let staged = source
                .stage(&snapshot(t as u64, &[(0, uid)]), BASE + t as u64 * S, 0)
                .unwrap();
            writer.commit(vec![staged]).unwrap();
        }
        let state = &source.groups["t/g"];
        for (n, uid) in uids.iter().enumerate() {
            assert_eq!(state.occupants[&format!("uid:{uid}")], n as u64);
        }
        assert_eq!(state.described.len(), uids.len());
        source.finalize((BASE + 49 * S, 0)).unwrap();
        writer.join().unwrap();
    }
}
