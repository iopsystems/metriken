//! A read of a live archive that fails with an eviction is asked again.
//!
//! dendro 0.8.3 reports no eviction as an error (an evicted segment reads as
//! gone), so the catalog here injects one: it wraps a `DendroCatalog` over
//! an archive whose writer is still running, and fails chosen reads with
//! `catalog::evicted_error`, which is what `DendroCatalog` returns for
//! dendro's v6 `Error::Evicted`.
#![cfg(feature = "write")]

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use dendro::seal::SealPolicy;
use metriken_exposition::{Counter, Snapshot, SnapshotV2};
use metriken_query::MetricsSource;
use metriken_storage::catalog::{evicted_error, SegmentMeta, Source, Span, WalRow};
use metriken_storage::{
    ArchiveReader, ArchiveWriter, BufferPool, Catalog, DendroCatalog, SegmentIndex, WriterConfig,
};
use serde_json::Value;

const MS: u64 = 1_000_000;
const S: u64 = 1_000 * MS;
const BASE: u64 = 1_700_000_000 * S;
const TICKS: u64 = 20;
const QUERY: &str = "sum(irate(cpu_events[3s]))";

fn snapshot(ts: u64) -> Snapshot {
    let metadata: HashMap<String, String> = [("metric", "cpu_events"), ("sampler", "cpu")]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    Snapshot::V2(SnapshotV2 {
        systemtime: SystemTime::UNIX_EPOCH + Duration::from_nanos(ts),
        duration: Duration::ZERO,
        metadata: HashMap::new(),
        counters: vec![Counter::new("0".into(), 10 * (ts - BASE) / S, metadata)
            .with_window(Some(metriken::Window::new(ts - MS, ts)))],
        gauges: Vec::new(),
        histograms: Vec::new(),
        gauge_histograms: Vec::new(),
    })
}

/// How many more times each injected read fails, and how many times one did.
#[derive(Default)]
struct Faults {
    /// `live_wal`: read inside the snapshot that builds a table's store.
    live_wal: AtomicUsize,
    /// `segment_bytes_matching`: a sealed segment's bytes, read when a query
    /// fetches the segment or when `has_row_in` reads it.
    segment_bytes: AtomicUsize,
    /// `sources_with_uuids`: read in the open's first catalog snapshot.
    sources: AtomicUsize,
    /// `live_wal_span`: read in the open's per-source catalog snapshot.
    wal_span: AtomicUsize,
    injected: AtomicUsize,
    /// Each `segment_bytes_matching` call, in order: the number of the
    /// `Evicting` snapshot it ran in (`None` outside one), and whether it
    /// was failed.
    segment_calls: Mutex<Vec<(Option<usize>, bool)>>,
}

impl Faults {
    fn take(&self, which: &AtomicUsize, what: &str) -> Result<(), String> {
        let left = which.load(Ordering::Relaxed);
        if left == 0 {
            return Ok(());
        }
        which.store(left - 1, Ordering::Relaxed);
        self.injected.fetch_add(1, Ordering::Relaxed);
        Err(evicted_error(format!("injected on {what}")))
    }
}

/// A `DendroCatalog` whose reads fail as `faults` says.
struct Evicting {
    inner: DendroCatalog,
    faults: Arc<Faults>,
    /// How many `read_snapshot` calls the current read is nested in.
    depth: AtomicUsize,
    /// How many outermost snapshots have opened, which numbers them.
    snapshots: AtomicUsize,
}

impl Evicting {
    /// The number of the snapshot a read runs in; `None` outside one.
    fn snapshot(&self) -> Option<usize> {
        (self.depth.load(Ordering::Relaxed) > 0).then(|| self.snapshots.load(Ordering::Relaxed))
    }
}

impl Catalog for Evicting {
    fn sources(&self) -> Result<Vec<Source>, String> {
        self.inner.sources()
    }
    fn sources_with_uuids(&self) -> Result<Vec<(Source, Option<String>)>, String> {
        self.faults
            .take(&self.faults.sources, "sources_with_uuids")?;
        self.inner.sources_with_uuids()
    }
    fn source_identities(&self) -> Result<Vec<Option<String>>, String> {
        self.inner.source_identities()
    }
    fn tables(&self, source_id: i64) -> Result<Vec<String>, String> {
        self.inner.tables(source_id)
    }
    fn segment_meta(&self, source_id: i64, table: &str) -> Result<Vec<(u64, SegmentMeta)>, String> {
        self.inner.segment_meta(source_id, table)
    }
    fn segment_bytes(
        &self,
        source_id: i64,
        table: &str,
        seq: u64,
    ) -> Result<Option<Vec<u8>>, String> {
        self.inner.segment_bytes(source_id, table, seq)
    }
    fn segment_bytes_matching(
        &self,
        source_id: i64,
        table: &str,
        seq: u64,
        meta: &SegmentMeta,
    ) -> Result<Option<Vec<u8>>, String> {
        let fault = self
            .faults
            .take(&self.faults.segment_bytes, "segment_bytes_matching");
        self.faults
            .segment_calls
            .lock()
            .unwrap()
            .push((self.snapshot(), fault.is_err()));
        fault?;
        self.inner
            .segment_bytes_matching(source_id, table, seq, meta)
    }
    fn live_wal(&self, source_id: i64, table: &str) -> Result<Vec<WalRow>, String> {
        self.faults.take(&self.faults.live_wal, "live_wal")?;
        self.inner.live_wal(source_id, table)
    }
    fn read_snapshot(&self, f: &mut dyn FnMut() -> Result<(), String>) -> Result<(), String> {
        if self.depth.fetch_add(1, Ordering::Relaxed) == 0 {
            self.snapshots.fetch_add(1, Ordering::Relaxed);
        }
        let out = self.inner.read_snapshot(f);
        self.depth.fetch_sub(1, Ordering::Relaxed);
        out
    }
    fn segment_indexes(&self, source_id: i64, table: &str) -> Result<Vec<SegmentIndex>, String> {
        self.inner.segment_indexes(source_id, table)
    }
    fn segment_span(&self, source_id: i64, table: &str) -> Result<(u64, Span), String> {
        self.inner.segment_span(source_id, table)
    }
    fn live_wal_span(&self, source_id: i64, table: &str) -> Result<Span, String> {
        self.faults.take(&self.faults.wal_span, "live_wal_span")?;
        self.inner.live_wal_span(source_id, table)
    }
    fn caller_row_streams(&self, source_id: i64) -> Result<Vec<String>, String> {
        self.inner.caller_row_streams(source_id)
    }
    fn caller_rows(
        &self,
        source_id: i64,
        stream: &str,
        from: u64,
        to: u64,
    ) -> Result<Vec<(u64, Vec<u8>)>, String> {
        self.inner.caller_rows(source_id, stream, from, to)
    }
    fn last_caller_row_at_or_before(
        &self,
        source_id: i64,
        stream: &str,
        upto: u64,
        pred: &mut dyn FnMut(&[u8]) -> bool,
    ) -> Result<Option<u64>, String> {
        self.inner
            .last_caller_row_at_or_before(source_id, stream, upto, pred)
    }
}

/// Every failed `segment_bytes_matching` call ran inside a snapshot, and
/// the call after it, its retry, ran inside a new one. Under dendro format
/// v6 a view refreshes only between snapshots, so a retry in the failed
/// call's snapshot, or in none, would ask the stale view again.
fn assert_each_retry_in_a_new_snapshot(faults: &Faults) {
    let calls = faults.segment_calls.lock().unwrap();
    let failed: Vec<usize> = (0..calls.len()).filter(|&i| calls[i].1).collect();
    assert!(!failed.is_empty(), "no segment fetch failed: {calls:?}");
    for i in failed {
        let (failed_in, _) = calls[i];
        let Some(failed_in) = failed_in else {
            panic!("failed fetch {i} ran outside a snapshot: {calls:?}");
        };
        let Some(&(Some(retry_in), _)) = calls.get(i + 1) else {
            panic!("fetch {i}'s retry is missing or outside a snapshot: {calls:?}");
        };
        assert_ne!(
            retry_in, failed_in,
            "fetch {i}'s retry ran in the snapshot that failed: {calls:?}"
        );
    }
}

/// The reader over `path`, through `Evicting` with `faults` as armed.
fn try_open(path: &Path, faults: &Arc<Faults>) -> Result<ArchiveReader, String> {
    let catalog = Evicting {
        inner: DendroCatalog::open(path).unwrap(),
        faults: Arc::clone(faults),
        depth: AtomicUsize::new(0),
        snapshots: AtomicUsize::new(0),
    };
    let mut recordings =
        ArchiveReader::from_catalog(Box::new(catalog), None, BufferPool::new(64 << 20), None)
            .map_err(|e| e.to_string())?;
    assert_eq!(recordings.len(), 1);
    Ok(recordings.remove(0).1)
}

fn open(path: &Path, faults: &Arc<Faults>) -> ArchiveReader {
    try_open(path, faults).unwrap()
}

/// `QUERY` over the reader's span, as JSON; `Err` when it fails.
fn answer(reader: &ArchiveReader) -> Result<Value, String> {
    let (start, end) = reader.time_range().ok_or("no time range")?;
    reader
        .query_range(QUERY, start, end, 1.0)
        .map(|r| serde_json::to_value(r).unwrap())
        .map_err(|e| e.to_string())
}

/// Write `TICKS` rows sealed five to a segment, and call `read` with the
/// archive's path while its writer is still running and its source is not
/// finalized.
fn while_live(read: impl FnOnce(&Path)) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("live.dendro");
    let config = WriterConfig {
        seal: SealPolicy {
            max_rows: 5,
            ..SealPolicy::default()
        },
        ..WriterConfig::default()
    };
    let mut writer = ArchiveWriter::create(&path, config).unwrap();
    let labels = [("source".to_string(), "test".to_string())]
        .into_iter()
        .collect();
    let mut source = writer.add_source(labels, BTreeMap::new(), BASE).unwrap();
    for t in 0..TICKS {
        let ts = BASE + t * S;
        let staged = source.stage(&snapshot(ts), ts, 0).unwrap();
        writer.commit(vec![staged]).unwrap();
        source.maybe_seal().unwrap();
        source.sync().unwrap();
    }
    read(&path);
    source.finalize((BASE + (TICKS - 1) * S, 0)).unwrap();
    writer.join().unwrap();
}

/// A table whose store build meets an eviction, and a query whose sealed
/// segment fetch meets one, answer as a read that met none.
#[test]
fn a_live_read_that_meets_an_eviction_is_retried() {
    while_live(|path| {
        let clean = Arc::new(Faults::default());
        let want = answer(&open(path, &clean)).unwrap();
        assert_eq!(clean.injected.load(Ordering::Relaxed), 0);
        let series = want["result"].as_array().unwrap();
        assert!(!series.is_empty(), "the control answers: {want}");

        let faults = Arc::new(Faults::default());
        let reader = open(path, &faults);
        // Armed after the open, so the faults land on the query's reads.
        faults.live_wal.store(2, Ordering::Relaxed);
        faults.segment_bytes.store(1, Ordering::Relaxed);
        let got = answer(&reader).unwrap();
        assert_eq!(
            faults.injected.load(Ordering::Relaxed),
            3,
            "every injected eviction was met"
        );
        assert_each_retry_in_a_new_snapshot(&faults);
        assert_eq!(got, want);
    });
}

/// The retry is bounded: a table whose store build meets an eviction on
/// every attempt does not open, and the query has nothing to answer from.
#[test]
fn a_read_that_keeps_meeting_evictions_gives_up() {
    while_live(|path| {
        let faults = Arc::new(Faults::default());
        let reader = open(path, &faults);
        faults.live_wal.store(usize::MAX, Ordering::Relaxed);
        let got = answer(&reader);
        let injected = faults.injected.load(Ordering::Relaxed);
        assert_eq!(injected, 3, "three attempts at the store build");
        let empty = got
            .as_ref()
            .map(|v| v["result"].as_array().is_none_or(|a| a.is_empty()))
            .unwrap_or(true);
        assert!(empty, "the table answered: {got:?}");
    });
}

/// The open's two catalog snapshots, and a catalog question outside a
/// table's store (`has_row_in` reading a straddling segment), are retried.
#[test]
fn the_open_and_a_catalog_question_are_retried() {
    while_live(|path| {
        let faults = Arc::new(Faults::default());
        faults.sources.store(1, Ordering::Relaxed);
        faults.wal_span.store(1, Ordering::Relaxed);
        let reader = open(path, &faults);
        assert_eq!(faults.injected.load(Ordering::Relaxed), 2, "both met");

        let names = reader.counter_names();
        let tables = reader.owners_of(&names);
        assert_eq!(tables.len(), 1);
        // Rows are sealed five to a segment, so the segment of rows 0..=4
        // starts before this range and ends after it: it is read.
        faults.segment_bytes.store(1, Ordering::Relaxed);
        let found = tables[0].has_row_in(BASE + S + 1, BASE + 2 * S + 1);
        assert_eq!(
            faults.injected.load(Ordering::Relaxed),
            3,
            "the read met it"
        );
        assert_each_retry_in_a_new_snapshot(&faults);
        assert_eq!(found, Some(true));
    });
}

/// The control for the open: a fault on every attempt fails it.
#[test]
fn an_open_that_keeps_meeting_evictions_fails() {
    while_live(|path| {
        let faults = Arc::new(Faults::default());
        faults.sources.store(usize::MAX, Ordering::Relaxed);
        let err = try_open(path, &faults).err().expect("the open fails");
        assert!(metriken_storage::catalog::is_evicted(&err), "{err}");
        assert_eq!(faults.injected.load(Ordering::Relaxed), 3);
    });
}
