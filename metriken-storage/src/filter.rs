//! [`KeepMetrics`]: which columns of an archive's segments survive a copy
//! trimmed to some metrics (dendro's `CopySpec::keep_columns`).
//!
//! dendro's `ColumnFilter` sees one field at a time, so the rules for what a
//! segment cannot do without live here, beside the formats they describe:
//! the time columns and window sidecars of every table, a long table's
//! `occupant` column, and the occupant streams, which are copied whole.

use std::collections::BTreeSet;
use std::sync::Mutex;

use crate::occupants;
use crate::table::{WALL_OFFSET_COLUMN, WINDOW_BEGIN_COLUMN, WINDOW_WIDTH_COLUMN};
use arrow::datatypes::Field;
use dendro::rewrite::ColumnFilter;

/// A long table's column naming each row's occupant.
const OCCUPANT_COLUMN: &str = "occupant";

/// Keep the columns of the named metrics, and every column a segment needs
/// to place its rows: its timestamps, its windows, its occupants.
///
/// A value column is kept when its name, the part of its name before `:`
/// (`latency` for `latency:buckets`), or its `metric` metadata is one of the
/// metrics. A per-metric window sidecar (`<c>:window_begin`) goes with the
/// column written before it, `c` or a histogram's `c:buckets`, and is kept
/// when that column is. A sidecar that does not follow its column is kept
/// when `c` is one of the metrics. A table left with no value column is
/// dropped by the copy. An occupant stream is copied whole; one whose table
/// was dropped is the caller's to remove.
///
/// An instance serves one copy at a time: it keeps the last value column it
/// was asked about.
pub struct KeepMetrics<'a> {
    metrics: &'a BTreeSet<String>,
    /// The column, without a histogram's `:buckets`, of the last value field
    /// [`keep`](ColumnFilter::keep) was asked about, and whether it was
    /// kept.
    ///
    /// A sidecar's own field carries no metadata, so whether it belongs to
    /// a kept column cannot be told from the sidecar alone when the column
    /// was kept by its `metric` metadata: a V2 table gives a repeated entry
    /// name its own column `<name>#<n>`, with the entry's name as `metric`,
    /// and a column named `#1` holds a metric whose name is only in
    /// `metric`. `table.rs` writes each column's sidecars right after it,
    /// and dendro's `project_segment_columns` asks about a segment's fields
    /// in schema order, so the column a sidecar belongs to is the last value
    /// column asked about.
    last: Mutex<Option<(String, bool)>>,
}

impl<'a> KeepMetrics<'a> {
    pub fn new(metrics: &'a BTreeSet<String>) -> Self {
        Self {
            metrics,
            last: Mutex::new(None),
        }
    }

    fn keeps_value(&self, field: &Field) -> bool {
        let name = field.name();
        self.metrics.contains(name)
            || name
                .split_once(':')
                .is_some_and(|(base, _)| self.metrics.contains(base))
            || field
                .metadata()
                .get("metric")
                .is_some_and(|m| self.metrics.contains(m))
    }
}

fn is_structural(name: &str) -> bool {
    name == "timestamp"
        || name == WALL_OFFSET_COLUMN
        || name == WINDOW_BEGIN_COLUMN
        || name == WINDOW_WIDTH_COLUMN
        || name == OCCUPANT_COLUMN
}

/// The metric a per-metric window sidecar belongs to; `None` for the
/// table-level pair and for every other column.
fn window_owner(name: &str) -> Option<&str> {
    name.strip_suffix(":window_begin")
        .or_else(|| name.strip_suffix(":window_width"))
        .filter(|base| !base.is_empty())
}

impl ColumnFilter for KeepMetrics<'_> {
    fn keep(&self, field: &Field) -> bool {
        let name = field.name();
        if is_structural(name) {
            return true;
        }
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(column) = window_owner(name) {
            // A sidecar that does not follow its column goes by its column's
            // name, as a column of that name would. table.rs writes no such
            // layout.
            return match last.as_ref() {
                Some((previous, kept)) if previous == column => *kept,
                _ => self.metrics.contains(column),
            };
        }
        let kept = self.keeps_value(field);
        let column = name.strip_suffix(":buckets").unwrap_or(name);
        *last = Some((column.to_string(), kept));
        kept
    }

    fn is_data(&self, field: &Field) -> bool {
        let name = field.name();
        !is_structural(name) && window_owner(name).is_none()
    }

    fn projects(&self, stream: &str) -> bool {
        occupants::table_of(stream).is_none()
    }
}
