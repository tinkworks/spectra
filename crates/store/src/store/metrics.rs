//! The process_metrics and app_churn tables: 1-minute aggregates flushed from the ring buffer.

use rusqlite::{OptionalExtension, params};
use serde::Serialize;
use spectra_base::gojson::GoTime;

use super::hostwatch::PROCESS_METRICS_KEEP_DAYS;
use super::{Db, Error, gotime};

/// One 1-minute aggregate from process_metrics (Go's `ProcessMetricRow`, no JSON tags).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ProcessMetricRow {
    #[serde(rename = "PID")]
    pub pid: i64,
    #[serde(rename = "MinuteAt")]
    pub minute_at: GoTime,
    #[serde(rename = "AvgRSSKiB")]
    pub avg_rss_kib: i64,
    #[serde(rename = "MaxRSSKiB")]
    pub max_rss_kib: i64,
    #[serde(rename = "AvgCPUPct")]
    pub avg_cpu_pct: f64,
    #[serde(rename = "MaxCPUPct")]
    pub max_cpu_pct: f64,
    #[serde(rename = "SampleCount")]
    pub sample_count: i64,
}

/// Pages the write-ahead log may hold beyond what is in the database file before
/// [`Db::prune_process_metrics`] waits: 64 MB. Only a reader that stays in one read holds it up.
const WAL_BACKLOG_PAGES: i64 = 16_384;

/// What one step of [`Db::prune_process_metrics`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PruneStep {
    pub deleted: i64,
    /// Where the next step goes on; `None` when the pass is done.
    pub next: Option<i64>,
}

/// A 1-minute per-app process churn aggregate (Go's `AppChurnRow`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct AppChurnRow {
    pub minute_at: GoTime,
    pub app_path: String,
    pub spawns: i64,
    pub exits: i64,
    pub failed_spawns: i64,
}

const SELECT_METRICS: &str = "SELECT pid, minute_at, avg_rss_kib, max_rss_kib, avg_cpu_pct, max_cpu_pct, sample_count FROM process_metrics";

fn limit_or_default(limit: i64) -> i64 {
    if limit <= 0 { 1000 } else { limit }
}

fn metric_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ProcessMetricRow> {
    Ok(ProcessMetricRow {
        pid: r.get(0)?,
        minute_at: gotime::read_opt(r.get(1)?),
        avg_rss_kib: r.get(2)?,
        max_rss_kib: r.get(3)?,
        avg_cpu_pct: r.get(4)?,
        max_cpu_pct: r.get(5)?,
        sample_count: r.get(6)?,
    })
}

fn churn_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<AppChurnRow> {
    Ok(AppChurnRow {
        minute_at: gotime::read_opt(r.get(0)?),
        app_path: r.get(1)?,
        spawns: r.get(2)?,
        exits: r.get(3)?,
        failed_spawns: r.get(4)?,
    })
}

impl Db {
    /// Go's `SaveProcessMetrics`: upserts, since a later flush may carry a fuller aggregate for a
    /// minute already written.
    pub fn save_process_metrics(&self, aggs: &[ProcessMetricRow]) -> Result<(), Error> {
        if aggs.is_empty() {
            return Ok(());
        }
        self.in_tx(|tx| {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO process_metrics
                        (pid, minute_at, avg_rss_kib, max_rss_kib, avg_cpu_pct, max_cpu_pct, sample_count)
                     VALUES (?,?,?,?,?,?,?)
                     ON CONFLICT(pid, minute_at) DO UPDATE SET
                        avg_rss_kib=excluded.avg_rss_kib,
                        max_rss_kib=excluded.max_rss_kib,
                        avg_cpu_pct=excluded.avg_cpu_pct,
                        max_cpu_pct=excluded.max_cpu_pct,
                        sample_count=excluded.sample_count",
                )
                .map_err(|e| Error::wrap("store: prepare process_metrics", super::sqlite_text(&e)))?;
            for a in aggs {
                stmt.execute(params![
                    a.pid,
                    gotime::rfc3339_utc(a.minute_at.instant),
                    a.avg_rss_kib,
                    a.max_rss_kib,
                    a.avg_cpu_pct,
                    a.max_cpu_pct,
                    a.sample_count
                ])?;
            }
            Ok(())
        })
    }

    /// The stored rows of these minutes, each a pid and the minute's start.
    pub fn process_metrics_at(&self, minutes: &[(i64, GoTime)]) -> Result<Vec<ProcessMetricRow>, Error> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!("{SELECT_METRICS} WHERE pid=? AND minute_at=?"))?;
        let mut rows = Vec::new();
        for (pid, minute_at) in minutes {
            rows.extend(stmt.query_row(params![pid, gotime::rfc3339_utc(minute_at.instant)], metric_row).optional()?);
        }
        Ok(rows)
    }

    /// Go's `GetProcessMetrics`: `pid`'s rows, newest first; `limit` 0 caps at 1000. Rows dated after
    /// now, from before the clock was set back, come last.
    pub fn get_process_metrics(&self, pid: i64, limit: i64) -> Result<Vec<ProcessMetricRow>, Error> {
        self.newest_metrics(Some(pid), limit_or_default(limit))
    }

    /// Go's `GetAllProcessMetrics`: the newest rows across pids; `limit` 0 caps at 1000. Rows dated
    /// after now come last, as in [`Db::get_process_metrics`].
    pub fn get_all_process_metrics(&self, limit: i64) -> Result<Vec<ProcessMetricRow>, Error> {
        self.newest_metrics(None, limit_or_default(limit))
    }

    fn newest_metrics(&self, pid: Option<i64>, limit: i64) -> Result<Vec<ProcessMetricRow>, Error> {
        let now = gotime::rfc3339_utc(super::now_or_a_step_ahead(self.now()));
        let of_pid = if pid.is_some() { "pid=?1" } else { "?1 IS NULL" };
        let conn = self.conn();
        let mut rows = Vec::new();
        for dated in ["minute_at<=?2", "minute_at>?2"] {
            let left = limit - i64::try_from(rows.len()).unwrap_or(limit);
            if left <= 0 {
                break;
            }
            let mut stmt = conn.prepare(&format!("{SELECT_METRICS} WHERE {of_pid} AND {dated} ORDER BY minute_at DESC LIMIT ?3"))?;
            for r in stmt.query_map(params![pid, now, left], metric_row)? {
                rows.push(r?);
            }
        }
        Ok(rows)
    }

    /// One step of deleting the rows older than `keep_days` (0 keeps [`PROCESS_METRICS_KEEP_DAYS`]):
    /// looks at the `batch` rows after `after`, in the order they were written, and deletes the old
    /// ones in one short transaction. Start at 0 and go on from [`PruneStep::next`]. A pass that is
    /// given up loses nothing: the next one starts at 0 and finds the rest.
    ///
    /// Rowids follow the order of writing, so the oldest rows come first without an index on
    /// `minute_at`. The pass ends at the first batch with nothing to delete and a row of the days
    /// kept. Rows dated after now stay until the clock has passed them, as other samples do; the
    /// pass goes on behind them.
    pub fn prune_process_metrics(&self, keep_days: i64, after: i64, batch: i64) -> Result<PruneStep, Error> {
        let wrap = |e: rusqlite::Error| Error::wrap("store: prune process metrics", super::sqlite_text(&e));
        let keep_days = if keep_days <= 0 { PROCESS_METRICS_KEEP_DAYS } else { keep_days };
        let now = self.now();
        let cutoff = super::from_unix_nano(super::days_before_nano(now, keep_days));
        let cutoff = gotime::rfc3339_utc(cutoff.instant);
        let now = gotime::rfc3339_utc(super::now_or_a_step_ahead(now));
        let mut conn = self.conn();
        let wal_backlog =
            conn.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |r| Ok(r.get::<_, i64>(1)? - r.get::<_, i64>(2)?)).map_err(wrap)?;
        if wal_backlog > WAL_BACKLOG_PAGES {
            return Ok(PruneStep { deleted: 0, next: Some(after) });
        }
        // Reading and deleting share the transaction, so a rowid still names the row that was read.
        let tx = conn.transaction().map_err(wrap)?;
        let (mut old, mut seen, mut last, mut kept) = (Vec::new(), 0, after, false);
        {
            let mut stmt = tx
                .prepare("SELECT rowid, pid, minute_at<?3, minute_at<=?4 FROM process_metrics WHERE rowid>?1 ORDER BY rowid LIMIT ?2")
                .map_err(wrap)?;
            let mut rows = stmt.query(params![after, batch, cutoff, now]).map_err(wrap)?;
            while let Some(r) = rows.next().map_err(wrap)? {
                seen += 1;
                last = r.get(0).map_err(wrap)?;
                if r.get(2).map_err(wrap)? {
                    old.push((r.get::<_, i64>(1).map_err(wrap)?, last));
                } else {
                    kept |= r.get::<_, bool>(3).map_err(wrap)?;
                }
            }
        }
        // The primary key's index starts with the pid: in its order each of its pages is read and written once.
        old.sort_unstable();
        {
            let mut stmt = tx.prepare("DELETE FROM process_metrics WHERE rowid=?").map_err(wrap)?;
            for (_, rowid) in &old {
                stmt.execute([rowid]).map_err(wrap)?;
            }
        }
        tx.commit().map_err(wrap)?;
        let done = seen < batch || (old.is_empty() && kept);
        Ok(PruneStep { deleted: i64::try_from(old.len()).unwrap_or(i64::MAX), next: (!done).then_some(last) })
    }

    /// Go's `SaveAppChurn`: upserts 1-minute app churn aggregates.
    pub fn save_app_churn(&self, rows: &[AppChurnRow]) -> Result<(), Error> {
        if rows.is_empty() {
            return Ok(());
        }
        self.in_tx(|tx| {
            for r in rows {
                tx.execute(
                    "INSERT INTO app_churn (ts, app_path, spawns, exits, failed_spawns)
                     VALUES (?,?,?,?,?)
                     ON CONFLICT(ts, app_path) DO UPDATE SET
                        spawns=excluded.spawns,
                        exits=excluded.exits,
                        failed_spawns=excluded.failed_spawns",
                    params![gotime::rfc3339_utc(r.minute_at.instant), r.app_path, r.spawns, r.exits, r.failed_spawns],
                )?;
            }
            Ok(())
        })
    }

    /// Go's `GetAppChurn`: `app_path`'s newest rows; `limit` 0 caps at 1000.
    pub fn get_app_churn(&self, app_path: &str, limit: i64) -> Result<Vec<AppChurnRow>, Error> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT ts, app_path, spawns, exits, failed_spawns
             FROM app_churn WHERE app_path=?
             ORDER BY ts DESC LIMIT ?",
        )?;
        let rows = stmt.query_map(params![app_path, limit_or_default(limit)], churn_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Go's `GetAllAppChurn`: the newest rows across apps; `limit` 0 caps at 1000.
    pub fn get_all_app_churn(&self, limit: i64) -> Result<Vec<AppChurnRow>, Error> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT ts, app_path, spawns, exits, failed_spawns
             FROM app_churn
             ORDER BY ts DESC LIMIT ?",
        )?;
        let rows = stmt.query_map([limit_or_default(limit)], churn_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}
