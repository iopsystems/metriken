//! What the reader needs from an archive's container.
//!
//! A container holds sources (a recording each), streams (a table each, keyed
//! `sampler` or `sampler/group`), sealed parquet segments, a WAL of unsealed
//! rows and a store of caller rows. dendro archives implement [`Catalog`] here
//! ([`DendroCatalog`]); another container (rezolus's `.rez`) implements it
//! where it lives.

use crate::wal::WalRowSource;

/// The phrase that marks a catalog error as an eviction under the read.
const EVICTED: &str = "rows were evicted while being read";

/// The error a [`Catalog`] returns when rows a read needs were removed by
/// retention (or compaction) after the view it read from was taken: the
/// read is worth asking again, and the answer then is the archive as it is
/// now. The reader retries such a read ([`is_evicted`]).
///
/// [`Catalog`] errors are strings, so this is a marked message rather than
/// a type. A catalog that is not [`DendroCatalog`] returns it to have its
/// evictions retried.
pub fn evicted_error(detail: impl std::fmt::Display) -> String {
    format!("{EVICTED} (retryable): {detail}")
}

/// Whether a catalog error is an [`evicted_error`], here or wrapped in
/// another message.
pub fn is_evicted(err: &str) -> bool {
    err.contains(EVICTED)
}

/// One source (a recording) of an archive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
    pub id: i64,
    pub labels: std::collections::BTreeMap<String, String>,
    pub metadata: std::collections::BTreeMap<String, String>,
    /// Wall-clock nanoseconds the source's monotonic timestamps anchor to.
    pub clock_anchor_wall_ns: u64,
    /// Whether the source was cleanly finalized.
    pub complete: bool,
}

/// A sealed segment's catalog entry. No bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SegmentMeta {
    pub rows: u64,
    pub first_ts: u64,
    pub last_ts: u64,
}

/// How many rows a table holds and the span they cover, from the catalog.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Span {
    pub rows: u64,
    pub first_ts: Option<u64>,
    pub last_ts: Option<u64>,
}

/// One unsealed row of a table's WAL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WalRow {
    pub ts: u64,
    pub wall_offset: i64,
    pub row: Vec<u8>,
}

impl WalRowSource for WalRow {
    fn ts(&self) -> u64 {
        self.ts
    }

    fn wall_offset(&self) -> i64 {
        self.wall_offset
    }

    fn row(&self) -> &[u8] {
        &self.row
    }
}

/// A sealed segment's sequence number and its caller index, if it has one.
pub type SegmentIndex = (u64, Option<Vec<u8>>);

/// The read side of an archive's container.
///
/// `Send` so a catalog can sit behind the `Mutex` a byte-backed archive's
/// tables share: a SQLite connection is `Send` but not `Sync`.
pub trait Catalog: Send {
    /// Every source, in id order.
    fn sources(&self) -> Result<Vec<Source>, String>;

    /// Every source, in id order, each with its uuid: the id a dendro copy
    /// keeps unless it is kept under a fresh uuid
    /// ([`source_identities`](Self::source_identities)), so two sources that
    /// carry one uuid are copies of one source.
    /// The default is [`sources`](Self::sources) with no uuid, for a
    /// container that keeps none.
    fn sources_with_uuids(&self) -> Result<Vec<(Source, Option<String>)>, String> {
        Ok(self.sources()?.into_iter().map(|s| (s, None)).collect())
    }

    /// Each source's identity, in the order of
    /// [`sources_with_uuids`](Self::sources_with_uuids): the uuid of the
    /// source it records. For a dendro copy kept under a fresh uuid because
    /// its archive already held the source, and any later copy of one, the
    /// uuid of the first source in that chain of copies (dendro's
    /// `SourceRow::identity`, which reads `origin`); otherwise its uuid,
    /// which is the default.
    fn source_identities(&self) -> Result<Vec<Option<String>>, String> {
        Ok(self
            .sources_with_uuids()?
            .into_iter()
            .map(|(_, uuid)| uuid)
            .collect())
    }

    /// Every table of a source that has sealed segments or WAL rows.
    fn tables(&self, source_id: i64) -> Result<Vec<String>, String>;

    /// A table's sealed segments, `(seq, meta)`, oldest first. No bytes.
    fn segment_meta(&self, source_id: i64, table: &str) -> Result<Vec<(u64, SegmentMeta)>, String>;

    /// One sealed segment's bytes; `None` when it no longer exists.
    fn segment_bytes(
        &self,
        source_id: i64,
        table: &str,
        seq: u64,
    ) -> Result<Option<Vec<u8>>, String>;

    /// Sealed segment `seq`'s bytes, if it is still the segment `meta`
    /// describes; `None` when it no longer exists or the number now names
    /// another segment.
    ///
    /// A number can be reused: dendro's compaction gives a merged segment
    /// the number of the first segment it replaced, and a writer reopened on
    /// an archive numbers a stream whose every segment was evicted from 0
    /// again. A reader that listed `(seq, meta)` and fetched by `seq` alone
    /// could get rows it already holds from elsewhere.
    ///
    /// The default reads [`segment_meta`](Self::segment_meta) and
    /// [`segment_bytes`](Self::segment_bytes) inside one
    /// [`read_snapshot`](Self::read_snapshot); the catalog-only read is of
    /// every segment of the table, so a container that can match one
    /// segment in a single statement should.
    fn segment_bytes_matching(
        &self,
        source_id: i64,
        table: &str,
        seq: u64,
        meta: &SegmentMeta,
    ) -> Result<Option<Vec<u8>>, String> {
        let mut out = Ok(None);
        self.read_snapshot(&mut || {
            if self.segment_meta(source_id, table)?.contains(&(seq, *meta)) {
                out = self.segment_bytes(source_id, table, seq);
            }
            Ok(())
        })?;
        out
    }

    /// A table's WAL rows newer than its last sealed segment.
    fn live_wal(&self, source_id: i64, table: &str) -> Result<Vec<WalRow>, String>;

    /// Run `f`, with every read it makes through this catalog inside one
    /// read snapshot of the container, so they agree with each other while
    /// a writer commits.
    ///
    /// [`segment_meta`](Self::segment_meta) then
    /// [`live_wal`](Self::live_wal) needs this: a seal that commits between
    /// them puts its segment after the first read, and the watermark it
    /// installed hides its rows from the second, so they are in neither.
    ///
    /// Re-entrant: inside a snapshot, `f` runs in that one. The default runs
    /// `f` with no snapshot, which is right only for a container nothing
    /// writes while it is read, such as an archive held as bytes.
    fn read_snapshot(&self, f: &mut dyn FnMut() -> Result<(), String>) -> Result<(), String> {
        f()
    }

    /// Each sealed segment's caller index, by sequence number, without the
    /// payload: `None` where a segment has none. A container that keeps no
    /// index answers empty, which the reader treats as every segment having
    /// none.
    fn segment_indexes(&self, _source_id: i64, _table: &str) -> Result<Vec<SegmentIndex>, String> {
        Ok(Vec::new())
    }

    /// A table's sealed segment count and span, from the catalog.
    fn segment_span(&self, source_id: i64, table: &str) -> Result<(u64, Span), String>;

    /// The span of [`live_wal`](Self::live_wal), from the catalog.
    fn live_wal_span(&self, source_id: i64, table: &str) -> Result<Span, String>;

    /// Every stream a source holds caller rows under.
    fn caller_row_streams(&self, source_id: i64) -> Result<Vec<String>, String>;

    /// A stream's caller rows with `from <= ts <= to`, oldest first.
    fn caller_rows(
        &self,
        source_id: i64,
        stream: &str,
        from: u64,
        to: u64,
    ) -> Result<Vec<(u64, Vec<u8>)>, String>;

    /// The timestamp of the newest caller row at or before `upto` that
    /// `pred` accepts.
    fn last_caller_row_at_or_before(
        &self,
        source_id: i64,
        stream: &str,
        upto: u64,
        pred: &mut dyn FnMut(&[u8]) -> bool,
    ) -> Result<Option<u64>, String>;
}

/// A dendro archive.
pub struct DendroCatalog(pub dendro::archive::Archive);

impl DendroCatalog {
    /// Open the archive at `path` read-only.
    pub fn open(path: &std::path::Path) -> Result<Self, String> {
        dendro::archive::Archive::open(path)
            .map(Self)
            .map_err(|e| e.to_string())
    }

    /// Open an archive held as bytes (a browser upload).
    pub fn open_bytes(bytes: Vec<u8>) -> Result<Self, String> {
        dendro::archive::Archive::open_bytes(bytes)
            .map(Self)
            .map_err(|e| e.to_string())
    }

    /// Whether `path` is a dendro archive, by its header.
    pub fn is_archive(path: &std::path::Path) -> Result<bool, String> {
        dendro::archive::sniff(path)
            .map(|s| matches!(s, dendro::archive::Sniff::Stamped { .. }))
            .map_err(|e| e.to_string())
    }

    /// Whether `bytes` are a dendro archive, by their header.
    pub fn is_archive_bytes(bytes: &[u8]) -> bool {
        matches!(
            dendro::archive::sniff_bytes(bytes),
            dendro::archive::Sniff::Stamped { .. }
        )
    }
}

/// A dendro timestamp as an unsigned one. dendro stores `i64`; metrics
/// timestamps are nanoseconds since the epoch and never negative, so a
/// negative one is an archive this reader does not understand.
fn ts(t: i64) -> Result<u64, String> {
    u64::try_from(t).map_err(|_| format!("negative timestamp {t} in a dendro archive"))
}

/// An unsigned bound as a dendro one. Above `i64::MAX` there is nothing to
/// find, so the bound saturates.
fn bound(t: u64) -> i64 {
    i64::try_from(t).unwrap_or(i64::MAX)
}

fn span(s: dendro::archive::Span) -> Result<Span, String> {
    Ok(Span {
        rows: s.rows,
        first_ts: s.first_ts.map(ts).transpose()?,
        last_ts: s.last_ts.map(ts).transpose()?,
    })
}

/// A dendro error as a catalog error, with an eviction marked as one
/// ([`evicted_error`]).
fn err(e: dendro::Error) -> String {
    match dendro_evicted(&e) {
        true => evicted_error(e),
        false => e.to_string(),
    }
}

/// Whether dendro reports `e` as rows evicted under the read.
///
/// dendro 0.8.3 has no such error, so this is always false there. On 0.8.3
/// a sealed segment retention removed after the listing reads as gone
/// (`Ok(None)` from `segment_bytes_matching`), which the reader skips, and a
/// read snapshot keeps evicted rows readable until it ends. dendro's format
/// v6 reader adds `Error::Evicted` for both cases (FORMAT-v6 §12.3); its arm
/// goes here. The reader retries such a read on the same catalog without
/// calling a refresh, so when the arm lands, check that a v6 blob read that
/// failed `Evicted` answers from a refreshed view when asked again (`Ok(None)`
/// for a segment no longer listed); if it does not, the retry needs to
/// refresh first.
fn dendro_evicted(e: &dendro::Error) -> bool {
    let _ = e;
    false
}

impl Catalog for DendroCatalog {
    fn sources(&self) -> Result<Vec<Source>, String> {
        Ok(self
            .sources_with_uuids()?
            .into_iter()
            .map(|(s, _)| s)
            .collect())
    }

    fn sources_with_uuids(&self) -> Result<Vec<(Source, Option<String>)>, String> {
        self.0
            .read_sources()
            .map_err(err)?
            .into_iter()
            .map(|s| {
                Ok((
                    Source {
                        id: s.id,
                        labels: s.meta.labels,
                        metadata: s.meta.metadata,
                        clock_anchor_wall_ns: ts(s.meta.clock_anchor_wall_ns)?,
                        complete: s.complete,
                    },
                    s.uuid,
                ))
            })
            .collect()
    }

    fn source_identities(&self) -> Result<Vec<Option<String>>, String> {
        Ok(self
            .0
            .read_sources()
            .map_err(err)?
            .iter()
            .map(|s| s.identity().map(str::to_string))
            .collect())
    }

    fn tables(&self, source_id: i64) -> Result<Vec<String>, String> {
        self.0.all_streams(source_id).map_err(err)
    }

    fn segment_meta(&self, source_id: i64, table: &str) -> Result<Vec<(u64, SegmentMeta)>, String> {
        self.0
            .read_segment_meta(source_id, table)
            .map_err(err)?
            .into_iter()
            .map(|(seq, m)| {
                Ok((
                    seq,
                    SegmentMeta {
                        rows: m.rows,
                        first_ts: ts(m.first_ts)?,
                        last_ts: ts(m.last_ts)?,
                    },
                ))
            })
            .collect()
    }

    fn segment_bytes(
        &self,
        source_id: i64,
        table: &str,
        seq: u64,
    ) -> Result<Option<Vec<u8>>, String> {
        self.0
            .read_segment_bytes(source_id, table, seq)
            .map_err(err)
    }

    fn segment_bytes_matching(
        &self,
        source_id: i64,
        table: &str,
        seq: u64,
        meta: &SegmentMeta,
    ) -> Result<Option<Vec<u8>>, String> {
        // One statement, so the catalog row and the bytes are one instant's.
        // Usually only the segment itself overlaps its own span; a segment
        // that replaced it overlaps it too and is told apart by its meta.
        for s in self
            .0
            .segments_overlapping(source_id, table, bound(meta.first_ts), bound(meta.last_ts))
            .map_err(err)?
        {
            if s.seq == seq
                && s.meta.rows == meta.rows
                && ts(s.meta.first_ts)? == meta.first_ts
                && ts(s.meta.last_ts)? == meta.last_ts
            {
                return Ok(Some(s.bytes));
            }
        }
        Ok(None)
    }

    fn read_snapshot(&self, f: &mut dyn FnMut() -> Result<(), String>) -> Result<(), String> {
        // dendro's snapshot is on this archive's connection, which every
        // method here reads through. Its closure must return dendro's error,
        // so `f`'s is carried out beside it.
        let mut out = Ok(());
        self.0
            .read_snapshot(|_| {
                out = f();
                Ok(())
            })
            .map_err(err)?;
        out
    }

    fn segment_indexes(&self, source_id: i64, table: &str) -> Result<Vec<SegmentIndex>, String> {
        self.0.read_segment_indexes(source_id, table).map_err(err)
    }

    fn live_wal(&self, source_id: i64, table: &str) -> Result<Vec<WalRow>, String> {
        self.0
            .live_wal(source_id, table)
            .map_err(err)?
            .into_iter()
            .map(|r| {
                Ok(WalRow {
                    ts: ts(r.ts)?,
                    wall_offset: r.wall_offset,
                    row: r.row,
                })
            })
            .collect()
    }

    fn segment_span(&self, source_id: i64, table: &str) -> Result<(u64, Span), String> {
        let (n, s) = self.0.segment_span(source_id, table).map_err(err)?;
        Ok((n, span(s)?))
    }

    fn live_wal_span(&self, source_id: i64, table: &str) -> Result<Span, String> {
        span(self.0.live_wal_span(source_id, table).map_err(err)?)
    }

    fn caller_row_streams(&self, source_id: i64) -> Result<Vec<String>, String> {
        self.0.caller_row_streams(source_id).map_err(err)
    }

    fn caller_rows(
        &self,
        source_id: i64,
        stream: &str,
        from: u64,
        to: u64,
    ) -> Result<Vec<(u64, Vec<u8>)>, String> {
        self.0
            .read_caller_rows(source_id, stream, bound(from), bound(to))
            .map_err(err)?
            .into_iter()
            .map(|r| Ok((ts(r.ts)?, r.blob)))
            .collect()
    }

    fn last_caller_row_at_or_before(
        &self,
        source_id: i64,
        stream: &str,
        upto: u64,
        pred: &mut dyn FnMut(&[u8]) -> bool,
    ) -> Result<Option<u64>, String> {
        self.0
            .last_caller_row_at_or_before(source_id, stream, bound(upto), pred)
            .map_err(err)?
            .map(|r| ts(r.ts))
            .transpose()
    }
}
