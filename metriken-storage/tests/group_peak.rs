//! The most heap a gauge query over a process group allocates at once,
//! measured with a counting allocator: one group of three overlapping
//! members, 200 series of a gauge a second over 2 h, read at a 1 s and a
//! 60 s step. A measurement, not a check (its numbers depend on the
//! allocator and the build): run it with
//! `cargo nextest run -p metriken-storage --all-features --test group_peak
//! --run-ignored only --no-capture` and compare the `peak` lines before and
//! after a change to how a group's members are combined.
#![cfg(feature = "write")]

mod support;

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use dendro::archive::ArchiveMut;
use dendro::seal::SealPolicy;
use metriken_exposition::{Counter, Gauge, Snapshot, SnapshotV2};
use metriken_query::{MetricsSource, QueryOptions, QueryResult};
use metriken_storage::{ArchiveReader, ArchiveWriter, BufferPool, DendroCatalog, WriterConfig};

/// The system allocator, counting the bytes allocated now (`CUR`) and the
/// most at once since `PEAK` was last set.
struct Counting;
static CUR: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            let c = CUR.fetch_add(l.size(), Ordering::Relaxed) + l.size();
            PEAK.fetch_max(c, Ordering::Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) };
        CUR.fetch_sub(l.size(), Ordering::Relaxed);
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        let q = unsafe { System.realloc(p, l, n) };
        if !q.is_null() {
            if n > l.size() {
                let c = CUR.fetch_add(n - l.size(), Ordering::Relaxed) + n - l.size();
                PEAK.fetch_max(c, Ordering::Relaxed);
            } else {
                CUR.fetch_sub(l.size() - n, Ordering::Relaxed);
            }
        }
        q
    }
}
#[global_allocator]
static A: Counting = Counting;

const MS: u64 = 1_000_000;
const S: u64 = 1_000 * MS;
const BASE: u64 = 1_700_000_000 * S;
/// Seconds of the whole recording.
const ROWS: u64 = 7200;
/// Series of `g`.
const N: u64 = 200;

/// Member `m` of three of producer epoch `e0` (one process group), with a
/// row a second over 3/5 of `ROWS` seconds from `m / 5` of them, so every
/// two members overlap; `N` series of gauge `g` (label `id`) and a counter.
fn write_one(path: &Path, m: u64) {
    let config = WriterConfig {
        seal: SealPolicy {
            max_rows: 600,
            ..SealPolicy::default()
        },
        ..WriterConfig::default()
    };
    let mut writer = ArchiveWriter::create(path, config).unwrap();
    {
        let labels: BTreeMap<String, String> = [
            ("host".to_string(), "a".to_string()),
            ("source".to_string(), "rezolus".to_string()),
        ]
        .into();
        let metadata: BTreeMap<String, String> =
            [("producer_epoch".to_string(), "e0".to_string())].into();
        let mut source = writer.add_source(labels, metadata, BASE).unwrap();
        let (from, to) = (m * ROWS / 5, m * ROWS / 5 + 3 * ROWS / 5);
        for k in from..to {
            let ts = BASE + k * S;
            let w = Some(metriken::Window::new(ts - MS, ts));
            let gauges = (0..N)
                .map(|i| {
                    let meta: HashMap<String, String> = [
                        ("metric".to_string(), "g".to_string()),
                        ("sampler".to_string(), "cpu".to_string()),
                        ("id".to_string(), i.to_string()),
                    ]
                    .into();
                    Gauge::new(format!("g{i}"), (k + i) as i64, meta).with_window(w)
                })
                .collect();
            let snapshot = Snapshot::V2(SnapshotV2 {
                systemtime: SystemTime::UNIX_EPOCH + Duration::from_nanos(ts),
                duration: Duration::ZERO,
                metadata: HashMap::new(),
                counters: vec![Counter::new(
                    "c".to_string(),
                    k,
                    [
                        ("metric".to_string(), "c".to_string()),
                        ("sampler".to_string(), "cpu".to_string()),
                    ]
                    .into(),
                )
                .with_window(w)],
                gauges,
                histograms: Vec::new(),
                gauge_histograms: Vec::new(),
            });
            let staged = source.stage(&snapshot, ts, 0).unwrap();
            writer.commit(vec![staged]).unwrap();
            source.maybe_seal().unwrap();
        }
        source.finalize((BASE + (to - 1) * S, 0)).unwrap();
    }
    writer.join().unwrap();
}

/// The three members, each written alone and copied into one archive.
fn write(path: &Path) {
    drop(ArchiveMut::create(path).unwrap());
    for m in 0..3u64 {
        let one = path.with_extension(format!("{m}.dendro"));
        write_one(&one, m);
        support::copy_keeping_uuids(&one, path, &dendro::rewrite::CopySpec::everything());
    }
}

fn open(path: &Path) -> ArchiveReader {
    let catalog = DendroCatalog::open(path).unwrap();
    let recordings =
        ArchiveReader::from_catalog(Box::new(catalog), None, BufferPool::new(64 << 20), None)
            .unwrap();
    ArchiveReader::flatten(recordings.into_iter().map(|(_, r)| r).collect(), None)
}

#[test]
#[ignore = "a measurement; run by hand"]
fn a_group_gauge_query_peak() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("peak.dendro");
    write(&path);
    let reader = open(&path);
    assert_eq!(reader.read_groups().len(), 1);
    assert_eq!(reader.sources().len(), 3);
    let (a, b) = ((BASE / S) as f64, (BASE / S + ROWS - 1) as f64);
    for (query, step) in [("g", 1.0), ("g", 60.0), ("last_over_time(g[5s])", 60.0)] {
        // The first read also opens what later reads share.
        for _ in 0..2 {
            let base = CUR.load(Ordering::Relaxed);
            PEAK.store(base, Ordering::Relaxed);
            let r = reader
                .query_range_opts(query, a, b, step, &QueryOptions::default())
                .unwrap();
            let peak = PEAK.load(Ordering::Relaxed) - base;
            let QueryResult::Matrix { result, .. } = &r else {
                panic!()
            };
            let pts: usize = result.iter().map(|s| s.values.len()).sum();
            eprintln!(
                "{query} step {step}: series {} points {pts} peak {:.1} MB",
                result.len(),
                peak as f64 / 1e6
            );
        }
    }
}
