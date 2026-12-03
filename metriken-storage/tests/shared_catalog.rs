//! A dendro archive opened through `ArchiveReader::from_catalog` is opened
//! once: every table of every source reads through the catalog it was
//! opened with. Through 0.14.2 a file's tables reopened it through the
//! `Reopen` hook, once per table on its first query and once per catalog question
//! (occupants, an identity index, `has_row_in`). The hook here counts its
//! calls, so the count is the number of opens beyond the first.
#![cfg(feature = "write")]

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use metriken_exposition::{Counter, Snapshot, SnapshotV2};
use metriken_query::MetricsSource;
use metriken_storage::{ArchiveReader, ArchiveWriter, BufferPool, DendroCatalog, WriterConfig};

const MS: u64 = 1_000_000;
const S: u64 = 1_000 * MS;
const BASE: u64 = 1_700_000_000 * S;
const SAMPLERS: [&str; 3] = ["cpu", "memory", "network"];

/// One counter per sampler, each growing 10 a second.
fn snapshot(ts: u64) -> Snapshot {
    let counters = SAMPLERS
        .iter()
        .map(|sampler| {
            let metadata: HashMap<String, String> = [
                ("metric".to_string(), format!("{sampler}_events")),
                ("sampler".to_string(), sampler.to_string()),
            ]
            .into_iter()
            .collect();
            Counter::new(format!("{sampler}_events"), 10 * (ts - BASE) / S, metadata)
                .with_window(Some(metriken::Window::new(ts - MS, ts)))
        })
        .collect();
    Snapshot::V2(SnapshotV2 {
        systemtime: SystemTime::UNIX_EPOCH + Duration::from_nanos(ts),
        duration: Duration::ZERO,
        metadata: HashMap::new(),
        counters,
        gauges: Vec::new(),
        histograms: Vec::new(),
        gauge_histograms: Vec::new(),
    })
}

/// Two sources of 30 one-second rows each, three tables per source.
fn write(path: &Path) {
    let mut writer = ArchiveWriter::create(path, WriterConfig::default()).unwrap();
    for host in ["a", "b"] {
        let labels: BTreeMap<String, String> = [("source", "rezolus"), ("host", host)]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let mut source = writer.add_source(labels, BTreeMap::new(), BASE).unwrap();
        let mut last = 0;
        for t in 0..30 {
            let ts = BASE + t * S;
            let staged = source.stage(&snapshot(ts), ts, 0).unwrap();
            writer.commit(vec![staged]).unwrap();
            last = ts;
        }
        source.finalize((last, 0)).unwrap();
    }
    writer.join().unwrap();
}

#[test]
fn every_table_reads_through_the_one_catalog_it_was_opened_with() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.dendro");
    write(&path);

    let reopens = Arc::new(AtomicUsize::new(0));
    let reopen: metriken_storage::Reopen = {
        let reopens = Arc::clone(&reopens);
        let path = path.clone();
        Arc::new(move || {
            reopens.fetch_add(1, Ordering::Relaxed);
            Ok(Box::new(DendroCatalog::open(&path)?) as Box<dyn metriken_storage::Catalog>)
        })
    };
    let recordings = ArchiveReader::from_catalog(
        Box::new(DendroCatalog::open(&path).unwrap()),
        Some(reopen),
        BufferPool::new(64 << 20),
        None,
    )
    .unwrap();
    assert_eq!(recordings.len(), 2);

    let mut tables = 0;
    for (_, reader) in &recordings {
        let names = reader.counter_names();
        assert_eq!(names.len(), SAMPLERS.len(), "{names:?}");
        for table in reader.owners_of(&names) {
            assert!(table.reader().is_some(), "{} opens", table.sampler());
            // A catalog question outside the table's reader: the segment or
            // WAL straddling the range is read.
            assert_eq!(table.has_row_in(BASE + 1, BASE + 10 * S + 1), Some(true));
            tables += 1;
        }
        let (start, end) = reader.time_range().unwrap();
        for name in &names {
            let answer = reader
                .query_range(&format!("sum(irate({name}[3s]))"), start, end, 1.0)
                .unwrap();
            assert!(
                !serde_json::to_value(answer).unwrap()["result"]
                    .as_array()
                    .unwrap()
                    .is_empty(),
                "{name} answers"
            );
        }
    }
    assert_eq!(tables, 2 * SAMPLERS.len());
    assert_eq!(
        reopens.load(Ordering::Relaxed),
        0,
        "every table read through the catalog the archive was opened with"
    );
}
