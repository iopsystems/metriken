//! `DataSource::resident_counter_streams` gives each series `counters`
//! reads with the interval and source its stream has in the same read.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use metriken_storage::labeled::LabeledSource;
use metriken_storage::memory::Memory;
use metriken_storage::parquet::MultiParquetSource;
use metriken_storage::recordings::RecordingsSource;
use metriken_storage::types::{Counter, CounterStream, CounterValues};
use metriken_storage::{DataSource, Labels};

/// A store of counter `c` at `interval_ms`, one series per `(id, rows)`.
fn store(interval_ms: u64, series: &[(&str, &[u64])]) -> Arc<dyn DataSource> {
    let mut m = Memory::new(interval_ms);
    for (id, ts) in series {
        m.push_counter_series(
            "c",
            Counter {
                labels: Labels::from([("id", *id)]),
                timestamps: ts.to_vec(),
                values: CounterValues::Int(ts.to_vec()),
                windows: None,
            },
        );
    }
    Arc::new(m)
}

type Listed = Vec<(Labels, Option<f64>, u64, Vec<u64>)>;

fn listed(streams: Vec<CounterStream<'_>>, (lo, hi): (u64, u64)) -> Listed {
    streams
        .into_iter()
        .map(|s| {
            let ts = s.samples.map(|x| x.ts).filter(|t| (lo..=hi).contains(t));
            (s.labels, s.interval, s.source, ts.collect())
        })
        .collect()
}

/// Two children of one label set, of which only some series have rows in
/// the read, composed as a recording composes them and as a reader composes
/// files under labels, one of them with an interval of its own (and that
/// one alone, whose interval a parent would otherwise fill in): the streams
/// with rows in the read, in the same order, with the same interval and
/// source.
#[test]
fn composed_sources_give_each_series_its_streams_interval_and_source() {
    let first = || store(1000, &[("a", &[10, 20]), ("b", &[500])]);
    let second = || {
        let inner = store(2000, &[("a", &[15]), ("b", &[30])]);
        Arc::new(LabeledSource::new(inner, Labels::default()).with_interval(7.0))
            as Arc<dyn DataSource>
    };
    let recordings = || Arc::new(RecordingsSource::new(vec![first(), second()]));
    let files = MultiParquetSource {
        files: vec![
            (
                recordings() as Arc<dyn DataSource>,
                Labels::from([("job", "x")]),
            ),
            (first(), Labels::default()),
        ],
    };
    let all = Labels::default();
    for (name, source) in [
        ("labeled", second()),
        ("recordings", recordings() as Arc<dyn DataSource>),
        ("files", Arc::new(files) as Arc<dyn DataSource>),
    ] {
        for read in [(0, 100), (0, 1000), (25, 40), (600, 700)] {
            let resident = source
                .resident_counter_streams("c", &all, read.0, read.1)
                .expect("each child knows its series' intervals");
            let resident = listed(resident, read);
            let streams = source.counter_streams("c", &all, read.0, read.1);
            let mut streams = listed(streams.unwrap_or_default(), read);
            streams.retain(|(_, _, _, ts)| !ts.is_empty());
            assert_eq!(resident, streams, "{name}, read {read:?}");
        }
    }
}

/// A source that does not override it cannot say.
#[test]
fn a_source_that_does_not_know_says_none() {
    struct Plain(Arc<dyn DataSource>);
    impl DataSource for Plain {
        fn counters(
            &self,
            name: &str,
            filter: &Labels,
            start_ns: u64,
            end_ns: u64,
        ) -> Option<metriken_storage::types::Counters> {
            self.0.counters(name, filter, start_ns, end_ns)
        }
        fn gauges(
            &self,
            name: &str,
            filter: &Labels,
            start_ns: u64,
            end_ns: u64,
        ) -> Option<metriken_storage::types::Gauges> {
            self.0.gauges(name, filter, start_ns, end_ns)
        }
        fn histogram_stream(
            &self,
            name: &str,
            filter: &Labels,
            start_ns: u64,
            end_ns: u64,
        ) -> Option<metriken_storage::histogram_stream::HistogramStream> {
            self.0.histogram_stream(name, filter, start_ns, end_ns)
        }
        fn interval(&self) -> f64 {
            self.0.interval()
        }
        fn time_range(&self) -> Option<(u64, u64)> {
            self.0.time_range()
        }
        fn counter_names(&self) -> Vec<String> {
            self.0.counter_names()
        }
        fn gauge_names(&self) -> Vec<String> {
            self.0.gauge_names()
        }
        fn histogram_names(&self) -> Vec<String> {
            self.0.histogram_names()
        }
        fn counter_labels(&self, name: &str) -> Vec<BTreeMap<String, String>> {
            self.0.counter_labels(name)
        }
        fn gauge_labels(&self, name: &str) -> Vec<BTreeMap<String, String>> {
            self.0.gauge_labels(name)
        }
        fn histogram_labels(&self, name: &str) -> Vec<BTreeMap<String, String>> {
            self.0.histogram_labels(name)
        }
        fn column_map(&self) -> HashMap<String, HashMap<Labels, String>> {
            self.0.column_map()
        }
    }
    let plain = Plain(store(1000, &[("a", &[10])]));
    let all = Labels::default();
    assert!(plain.resident_counter_streams("c", &all, 0, 100).is_none());
    let recordings = RecordingsSource::new(vec![store(1000, &[("a", &[10])]), Arc::new(plain)]);
    assert!(recordings
        .resident_counter_streams("c", &all, 0, 100)
        .is_none());
}
