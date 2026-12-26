//! What the host-watch service persists through (Go's `SampleStore` and `JVMHistoryStore`), so a
//! test can fail a save and a recorded case can run without a database. [`Db`] is the real one.

use std::fmt;

use spectra_base::gojson::GoTime;
use spectra_store::snapshot::Snapshot;
use spectra_store::store::{
    AlertMarkRow, AlertRow, Db, ESLOGGER_KEEP_BYTES, EsloggerWindowRow, HostSampleRow, ProcessMetricRow, PruneStep,
};

/// A store failure: its text, and whether the row asked for does not exist (Go's
/// `store.ErrNotFound`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreError {
    pub message: String,
    pub not_found: bool,
}

impl StoreError {
    pub fn new(message: impl Into<String>) -> StoreError {
        StoreError { message: message.into(), not_found: false }
    }
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for StoreError {}

impl From<spectra_store::store::Error> for StoreError {
    fn from(e: spectra_store::store::Error) -> StoreError {
        StoreError { message: e.to_string(), not_found: e.is_not_found() }
    }
}

pub type StoreResult<T> = Result<T, StoreError>;

/// The tables the service reads and writes.
pub trait SampleStore: Send + Sync {
    fn list_alerts(&self, state: &str, limit: i64) -> StoreResult<Vec<AlertRow>>;
    fn save_host_sample(&self, at: GoTime, data: &[u8]) -> StoreResult<()>;
    fn upsert_alert(&self, row: &AlertRow) -> StoreResult<()>;
    fn save_process_metrics(&self, rows: &[ProcessMetricRow]) -> StoreResult<()>;
    fn prune_host_samples(&self, keep_days: i64) -> StoreResult<i64>;
    fn prune_resolved_alerts(&self, keep_days: i64) -> StoreResult<i64>;
    fn prune_jvm_samples(&self, keep_days: i64) -> StoreResult<i64>;
    fn prune_fd_samples(&self, keep_days: i64) -> StoreResult<i64>;
    /// Deletes the old rows among the `batch` after `after`; see [`Db::prune_process_metrics`].
    fn prune_process_metrics(&self, keep_days: i64, after: i64, batch: i64) -> StoreResult<PruneStep>;
    fn list_host_samples(&self, since: GoTime, limit: i64) -> StoreResult<Vec<HostSampleRow>>;
    fn get_process_metrics(&self, pid: i64, limit: i64) -> StoreResult<Vec<ProcessMetricRow>>;
    /// The stored rows of these minutes, each a pid and the minute's start.
    fn process_metrics_at(&self, minutes: &[(i64, GoTime)]) -> StoreResult<Vec<ProcessMetricRow>>;
    fn ack_alert(&self, id: &str, at: GoTime) -> StoreResult<AlertRow>;
    /// Alerts in `state` with mark `mark` (`useful`, `noise`, `marked`, `unmarked`, or `""` for
    /// any), newest fired first.
    fn list_alerts_marked(&self, state: &str, mark: &str, limit: i64) -> StoreResult<Vec<AlertRow>>;
    /// Sets or, with `None`, clears alert `id`'s mark; a missing id is [`StoreError::not_found`].
    fn mark_alert(&self, id: &str, mark: Option<&AlertMarkRow>) -> StoreResult<AlertRow>;
    /// The stored samples of `alert`'s window, oldest first.
    fn alert_window_samples(&self, alert: &AlertRow) -> StoreResult<Vec<HostSampleRow>>;
    /// Stores one redacted `eslogger` window, dropping the oldest over [`ESLOGGER_KEEP_BYTES`].
    fn save_eslogger_window(&self, row: &EsloggerWindowRow) -> StoreResult<()>;
    fn prune_eslogger_windows(&self, keep_days: i64) -> StoreResult<i64>;
    /// The JVM history store, when this store has one (Go's type assertion to `JVMHistoryStore`).
    fn jvm_history(&self) -> Option<&dyn JvmHistoryStore> {
        None
    }
}

/// Persists a snapshot's JVMs as samples and loads their history back.
pub trait JvmHistoryStore: Send + Sync {
    fn attach_jvm_history(&self, snap: &mut Snapshot) -> StoreResult<()>;
}

impl SampleStore for Db {
    fn list_alerts(&self, state: &str, limit: i64) -> StoreResult<Vec<AlertRow>> {
        Ok(Db::list_alerts(self, state, limit)?)
    }

    fn save_host_sample(&self, at: GoTime, data: &[u8]) -> StoreResult<()> {
        Ok(Db::save_host_sample(self, at, data)?)
    }

    fn upsert_alert(&self, row: &AlertRow) -> StoreResult<()> {
        Ok(Db::upsert_alert(self, row)?)
    }

    fn save_process_metrics(&self, rows: &[ProcessMetricRow]) -> StoreResult<()> {
        Ok(Db::save_process_metrics(self, rows)?)
    }

    fn prune_host_samples(&self, keep_days: i64) -> StoreResult<i64> {
        Ok(Db::prune_host_samples(self, keep_days)?)
    }

    fn prune_resolved_alerts(&self, keep_days: i64) -> StoreResult<i64> {
        Ok(Db::prune_resolved_alerts(self, keep_days)?)
    }

    fn prune_jvm_samples(&self, keep_days: i64) -> StoreResult<i64> {
        Ok(Db::prune_jvm_samples(self, keep_days)?)
    }

    fn prune_fd_samples(&self, keep_days: i64) -> StoreResult<i64> {
        Ok(Db::prune_fd_samples(self, keep_days)?)
    }

    fn prune_process_metrics(&self, keep_days: i64, after: i64, batch: i64) -> StoreResult<PruneStep> {
        Ok(Db::prune_process_metrics(self, keep_days, after, batch)?)
    }

    fn list_host_samples(&self, since: GoTime, limit: i64) -> StoreResult<Vec<HostSampleRow>> {
        Ok(Db::list_host_samples(self, since, limit)?)
    }

    fn get_process_metrics(&self, pid: i64, limit: i64) -> StoreResult<Vec<ProcessMetricRow>> {
        Ok(Db::get_process_metrics(self, pid, limit)?)
    }

    fn process_metrics_at(&self, minutes: &[(i64, GoTime)]) -> StoreResult<Vec<ProcessMetricRow>> {
        Ok(Db::process_metrics_at(self, minutes)?)
    }

    fn ack_alert(&self, id: &str, at: GoTime) -> StoreResult<AlertRow> {
        Ok(Db::ack_alert(self, id, at)?)
    }

    fn list_alerts_marked(&self, state: &str, mark: &str, limit: i64) -> StoreResult<Vec<AlertRow>> {
        Ok(Db::list_alerts_marked(self, state, mark, limit)?)
    }

    fn mark_alert(&self, id: &str, mark: Option<&AlertMarkRow>) -> StoreResult<AlertRow> {
        Ok(Db::mark_alert(self, id, mark)?)
    }

    fn alert_window_samples(&self, alert: &AlertRow) -> StoreResult<Vec<HostSampleRow>> {
        Ok(Db::alert_window_samples(self, alert)?)
    }

    fn save_eslogger_window(&self, row: &EsloggerWindowRow) -> StoreResult<()> {
        Ok(Db::save_eslogger_window(self, row, ESLOGGER_KEEP_BYTES)?)
    }

    fn prune_eslogger_windows(&self, keep_days: i64) -> StoreResult<i64> {
        Ok(Db::prune_eslogger_windows(self, keep_days)?)
    }

    fn jvm_history(&self) -> Option<&dyn JvmHistoryStore> {
        Some(self)
    }
}

impl JvmHistoryStore for Db {
    fn attach_jvm_history(&self, snap: &mut Snapshot) -> StoreResult<()> {
        Ok(Db::attach_jvm_history(self, snap)?)
    }
}
