//! A writer with retention whose series churn: occupants that come and go,
//! each with a new `__uid__`, recorded for many retention windows. The
//! writer's heap must stop growing once the retention window is full.
//!
//! The heap is counted by this binary's global allocator: bytes allocated
//! less bytes freed, the writer thread's included. The tests take a lock,
//! so under `cargo test` (one process, many threads) they do not count
//! each other.
#![cfg(feature = "write")]

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use dendro::seal::SealPolicy;
use metriken_exposition::{GroupSchema, GroupSnapshot, MetricDesc, Snapshot, SnapshotV3};
use metriken_query::{MetricsSource, QueryResult};
use metriken_storage::occupants::Occupant;
use metriken_storage::wal::{LongOccupant, WalLongRow};
use metriken_storage::{
    ArchiveReader, ArchiveWriter, BufferPool, DendroCatalog, SourceRecorder, StreamedGroup,
    WriterConfig,
};

struct Counting;

static LIVE: AtomicIsize = AtomicIsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LIVE.fetch_add(layout.size() as isize, Ordering::Relaxed);
        System.alloc(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size() as isize, Ordering::Relaxed);
        System.dealloc(ptr, layout)
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        LIVE.fetch_add(
            new_size as isize - layout.size() as isize,
            Ordering::Relaxed,
        );
        System.realloc(ptr, layout, new_size)
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

static SERIAL: Mutex<()> = Mutex::new(());

const S: u64 = 1_000_000_000;
const BASE: u64 = 1_700_000_000 * S;
/// Occupants present at any tick.
const LIVE_SLOTS: u64 = 40;
/// Occupants replaced, each by a new identity, every tick.
const CHURN: u64 = 4;
/// The retention window, in ticks.
const WINDOW: u64 = 50;
/// Retention windows recorded.
const WINDOWS: u64 = 16;

/// Slot `slot`'s occupant at tick `t`: replaced every `LIVE_SLOTS / CHURN`
/// ticks, offset per slot so `CHURN` slots change hands each tick.
fn occupant(slot: u64, t: u64) -> u64 {
    let period = LIVE_SLOTS / CHURN;
    let phase = slot % period;
    // The n-th holder of `slot`, numbered across slots.
    ((t + period - phase) / period) * LIVE_SLOTS + slot
}

fn recorder(path: &Path, long_groups: bool) -> (ArchiveWriter, SourceRecorder) {
    let config = WriterConfig {
        seal: SealPolicy {
            max_rows: 20,
            ..SealPolicy::default()
        },
        restate_every_ns: 10 * S,
        long_groups,
        ..WriterConfig::default()
    };
    let mut writer = ArchiveWriter::create(path, config).unwrap();
    let source = writer
        .add_source(
            [("source".to_string(), "churn".to_string())].into(),
            BTreeMap::new(),
            BASE,
        )
        .unwrap();
    (writer, source)
}

fn labels(uid: u64) -> BTreeMap<String, String> {
    [
        ("__uid__".to_string(), format!("u{uid}")),
        (
            "name".to_string(),
            format!("/system.slice/task-{uid}.scope"),
        ),
    ]
    .into()
}

/// Who holds each slot at tick `t`: `(slot, uid)`.
fn holders(t: u64) -> Vec<(u64, u64)> {
    (0..LIVE_SLOTS)
        .map(|slot| (slot, occupant(slot, t)))
        .collect()
}

/// Each occupant's value of either gauge at tick `t`: its uid, then
/// the tick, so a value names the occupant it belongs to.
fn value(uid: u64, t: u64) -> u64 {
    uid * 1000 + t
}

/// A slotted group, as `stage` takes it: two gauges per slot.
fn snapshot(t: u64) -> Snapshot {
    snapshot_of(t, &holders(t))
}

fn snapshot_of(t: u64, holders: &[(u64, u64)]) -> Snapshot {
    let ts = BASE + t * S;
    let mut schema = GroupSchema::default();
    let mut gauges = Vec::new();
    for &(slot, uid) in holders {
        for metric in ["cgroup_cpu_usage", "cgroup_cpu_throttled"] {
            let mut metadata: BTreeMap<String, String> = labels(uid);
            metadata.insert("metric".to_string(), metric.to_string());
            metadata.insert("id".to_string(), slot.to_string());
            schema.gauges.push(MetricDesc {
                name: format!("{metric}/{slot}"),
                metadata,
            });
            gauges.push(Some(value(uid, t) as i64));
        }
    }
    Snapshot::V3(SnapshotV3 {
        systemtime: SystemTime::UNIX_EPOCH + Duration::from_nanos(ts),
        duration: Duration::from_millis(1),
        metadata: HashMap::new(),
        groups: vec![GroupSnapshot {
            name: "cgroup/cpu".to_string(),
            schema_hash: schema.hash(),
            schema: Some(Arc::new(schema)),
            window: Some(metriken::Window::new(ts - S, ts)),
            counters: Vec::new(),
            gauges,
            histograms: Vec::new(),
            gauge_histograms: Vec::new(),
            float_counters: Vec::new(),
            float_gauges: Vec::new(),
        }],
    })
}

/// The same group off a replication stream: an occupants row for each
/// key new this tick, then the long row. A key is the occupant's
/// identity, so a slot's new holder arrives under a new key.
fn streamed(t: u64) -> Vec<StreamedGroup> {
    let before = if t == 0 { Vec::new() } else { holders(t - 1) };
    streamed_of(t, &holders(t), &before)
}

/// [`streamed`] for `holders`, describing each key `before` lacks.
fn streamed_of(t: u64, holders: &[(u64, u64)], before: &[(u64, u64)]) -> Vec<StreamedGroup> {
    let ts = BASE + t * S;
    let mut out = Vec::new();
    let fresh: Vec<Occupant> = holders
        .iter()
        .map(|&(_, uid)| uid)
        .filter(|uid| before.iter().all(|(_, u)| u != uid))
        .map(|uid| Occupant {
            occupant: uid,
            labels: labels(uid),
        })
        .collect();
    if !fresh.is_empty() {
        out.push(StreamedGroup::Occupants {
            table: "cgroup/cpu".to_string(),
            occupants: fresh,
        });
    }
    let schema = GroupSchema {
        gauges: ["cgroup_cpu_usage", "cgroup_cpu_throttled"]
            .map(|m| MetricDesc {
                name: m.to_string(),
                metadata: [("metric".to_string(), m.to_string())].into(),
            })
            .to_vec(),
        ..GroupSchema::default()
    };
    out.push(StreamedGroup::Long {
        name: "cgroup/cpu".to_string(),
        row: WalLongRow {
            schema_hash: schema.hash(),
            schema: Some(schema),
            window: Some((ts - S, ts)),
            occupants: holders
                .iter()
                .map(|&(_, uid)| LongOccupant {
                    occupant: uid,
                    counters: Vec::new(),
                    gauges: vec![Some(value(uid, t) as i64); 2],
                    histograms: Vec::new(),
                    gauge_histograms: Vec::new(),
                    float_counters: Vec::new(),
                    float_gauges: Vec::new(),
                })
                .collect(),
        },
    });
    out
}

/// Record `WINDOWS` retention windows, evicting each tick, and return the
/// heap at the end of each window.
fn heap_per_window(
    long_groups: bool,
    stage: &dyn Fn(&mut SourceRecorder, u64) -> metriken_storage::writer::Staged,
) -> Vec<isize> {
    let dir = tempfile::tempdir().unwrap();
    let (mut writer, mut source) = recorder(&dir.path().join("churn.dendro"), long_groups);
    let mut heap = Vec::new();
    let start = LIVE.load(Ordering::Relaxed);
    for t in 0..WINDOW * WINDOWS {
        let staged = stage(&mut source, t);
        writer.commit(vec![staged]).unwrap();
        source.maybe_seal().unwrap();
        if t >= WINDOW {
            source.evict_before(BASE + (t - WINDOW) * S).unwrap();
        }
        source.sync().unwrap();
        if (t + 1) % WINDOW == 0 {
            heap.push(LIVE.load(Ordering::Relaxed) - start);
        }
    }
    source
        .finalize((BASE + (WINDOW * WINDOWS - 1) * S, 0))
        .unwrap();
    writer.join().unwrap();
    heap
}

/// The heap's typical growth per new identity from window `from` to the
/// last: the median of the window-to-window growth. Growth in under half
/// of those windows (a buffer the writer grows once, or a map doubling)
/// does not count; growth in most of them does.
fn growth(heap: &[isize], from: usize) -> f64 {
    let mut steps: Vec<isize> = heap[from..].windows(2).map(|w| w[1] - w[0]).collect();
    steps.sort_unstable();
    steps[steps.len() / 2] as f64 / (WINDOW * CHURN) as f64
}

fn check(path: &str, heap: Vec<isize>) {
    let half = heap.len() / 2;
    let per = growth(&heap, half);
    eprintln!("{path}: heap per window {heap:?}; {per:.1} B per new identity after window {half}");
    // From the middle on, every identity that left has been forgotten. A
    // writer that keeps every identity it has seen grows by 9 to 16 B for
    // each in every window here (its entries; the maps' last doubling is
    // before the middle). A leak in `described` alone grows the heap only
    // when the map doubles, which the median does not count; the unit test
    // `retention_forgets_an_occupant_and_numbers_it_afresh` covers it.
    assert!(
        per < 4.0,
        "{path}: the heap grew by {per:.0} B per new identity: {heap:?}"
    );
}

#[test]
fn a_churning_long_group_stays_bounded_under_retention() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let heap = heap_per_window(true, &|source, t| {
        source.stage(&snapshot(t), BASE + t * S, 0).unwrap()
    });
    check("stage", heap);
}

#[test]
fn a_churning_streamed_long_group_stays_bounded_under_retention() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let heap = heap_per_window(true, &|source, t| {
        source.stage_streamed(streamed(t), BASE + t * S, 0).unwrap()
    });
    check("stage_streamed", heap);
}

/// A: slot 0 for ticks 0 to 4, back in slot 0 from tick 20. S: slot 1
/// throughout. B: slot 2 from tick 12. Retention drops everything before
/// tick 10 after tick 11, which forgets A.
fn returning(t: u64) -> Vec<(u64, u64)> {
    let (a, s, b) = (1, 2, 3);
    let mut v = Vec::new();
    if t <= 4 || t >= 20 {
        v.push((0, a));
    }
    v.push((1, s));
    if t >= 12 {
        v.push((2, b));
    }
    v
}

const RETURN_TICKS: u64 = 30;

fn record_returning(path: &Path, streamed: bool) {
    let config = WriterConfig {
        seal: SealPolicy {
            max_rows: 5,
            ..SealPolicy::default()
        },
        restate_every_ns: 6 * S,
        ..WriterConfig::default()
    };
    let mut writer = ArchiveWriter::create(path, config).unwrap();
    let mut source = writer
        .add_source(
            [("source".to_string(), "churn".to_string())].into(),
            BTreeMap::new(),
            BASE,
        )
        .unwrap();
    for t in 0..RETURN_TICKS {
        let staged = if streamed {
            let before = if t == 0 { Vec::new() } else { returning(t - 1) };
            source
                .stage_streamed(streamed_of(t, &returning(t), &before), BASE + t * S, 0)
                .unwrap()
        } else {
            source
                .stage(&snapshot_of(t, &returning(t)), BASE + t * S, 0)
                .unwrap()
        };
        writer.commit(vec![staged]).unwrap();
        source.maybe_seal().unwrap();
        if t == 11 {
            source.evict_before(BASE + 10 * S).unwrap();
        }
    }
    source.finalize((BASE + (RETURN_TICKS - 1) * S, 0)).unwrap();
    writer.join().unwrap();
}

/// Per `__uid__`, per `__occupant__`, the ticks of the values read back,
/// checking that each value is its occupant's.
fn read_back(path: &Path) -> BTreeMap<String, BTreeMap<String, Vec<u64>>> {
    let catalog = DendroCatalog::open(path).unwrap();
    let mut recordings = ArchiveReader::from_catalog(
        Box::new(catalog),
        None,
        BufferPool::new(64 * 1024 * 1024),
        None,
    )
    .unwrap();
    let reader = recordings.remove(0).1;
    let QueryResult::Matrix { result, .. } = reader
        .query_range(
            "cgroup_cpu_usage",
            BASE as f64 / 1e9,
            (BASE + (RETURN_TICKS - 1) * S) as f64 / 1e9,
            1.0,
        )
        .unwrap()
    else {
        panic!("not a matrix");
    };
    let mut out: BTreeMap<String, BTreeMap<String, Vec<u64>>> = BTreeMap::new();
    for m in result {
        let uid = m
            .metric
            .get("__uid__")
            .expect("a series without its labels");
        let number: u64 = uid.trim_start_matches('u').parse().unwrap();
        assert_eq!(
            m.metric.get("name"),
            Some(&format!("/system.slice/task-{number}.scope")),
            "{:?}",
            m.metric
        );
        let occupant = m
            .metric
            .get("__occupant__")
            .expect("no __occupant__")
            .clone();
        let ticks = out
            .entry(uid.clone())
            .or_default()
            .entry(occupant)
            .or_default();
        for (_, v) in m.values {
            let v = v as u64;
            assert_eq!(v / 1000, number, "{uid} read another occupant's value {v}");
            ticks.push(v % 1000);
        }
    }
    out
}

/// An occupant forgotten by retention that returns is numbered afresh, and
/// an occupant new after the forgetting does not take a number in use: a
/// reader gives every value to the occupant it belongs to, and keeps the
/// returning occupant's old and new rows apart.
fn a_returning_occupant_is_numbered_afresh(streamed: bool) {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("returning.dendro");
    record_returning(&path, streamed);
    let read = read_back(&path);
    let all = |uid: &str| -> Vec<u64> {
        let mut v: Vec<u64> = read[uid].values().flatten().copied().collect();
        v.sort();
        v
    };
    assert_eq!(
        all("u3"),
        (12..RETURN_TICKS).collect::<Vec<_>>(),
        "{read:?}"
    );
    assert!(
        all("u2").ends_with(&(10..RETURN_TICKS).collect::<Vec<_>>()),
        "{read:?}"
    );
    assert!(
        all("u1").ends_with(&(20..RETURN_TICKS).collect::<Vec<_>>()),
        "{read:?}"
    );
    // The returning occupant's rows are one series under a number its
    // earlier rows, where any are left, do not carry.
    for ticks in read["u1"].values() {
        assert!(
            ticks.iter().all(|&t| t <= 4) || ticks.iter().all(|&t| t >= 20),
            "{read:?}"
        );
    }
    // Every series is one occupant's: no number serves two `__uid__`s.
    let mut numbers = BTreeMap::new();
    for (uid, series) in &read {
        for occupant in series.keys() {
            if let Some(other) = numbers.insert(occupant.clone(), uid.clone()) {
                panic!("occupant {occupant} is both {other} and {uid}: {read:?}");
            }
        }
    }
}

#[test]
fn a_returning_occupant_is_numbered_afresh_from_snapshots() {
    a_returning_occupant_is_numbered_afresh(false);
}

#[test]
fn a_returning_occupant_is_numbered_afresh_from_a_stream() {
    a_returning_occupant_is_numbered_afresh(true);
}

/// The same group written wide: each tick's occupants are its schema's
/// columns, and the writer keeps only the last few schemas.
#[test]
fn a_churning_wide_group_stays_bounded_under_retention() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let heap = heap_per_window(false, &|source, t| {
        source.stage(&snapshot(t), BASE + t * S, 0).unwrap()
    });
    check("stage, wide", heap);
}
