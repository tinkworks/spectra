//! The daemon's history of `helper.eslogger.sample` windows. The caller redacts a window before it
//! gets here: nothing in this table may hold a whole command line.

use rusqlite::params;
use spectra_base::gojson::GoTime;

use super::{Db, Error, days_before_nano, from_unix_nano, unix_nano};

/// How many days of windows the daemon keeps.
pub const ESLOGGER_KEEP_DAYS: i64 = 7;
/// The most bytes of windows it keeps; the oldest go first.
pub const ESLOGGER_KEEP_BYTES: i64 = 256 * 1024 * 1024;

/// One stored window.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EsloggerWindowRow {
    /// When the window began.
    pub at: GoTime,
    pub json: Vec<u8>,
}

impl Db {
    /// Stores one window and, in the same transaction, deletes the oldest ones over `keep_bytes`.
    pub fn save_eslogger_window(&self, row: &EsloggerWindowRow, keep_bytes: i64) -> Result<(), Error> {
        let wrap = |e: rusqlite::Error| Error::wrap("store: save eslogger window", super::sqlite_text(&e));
        let bytes = i64::try_from(row.json.len()).unwrap_or(i64::MAX);
        let mut conn = self.conn();
        let tx = conn.transaction().map_err(wrap)?;
        tx.execute(
            "INSERT INTO eslogger_windows(at_nano,bytes,window_json) VALUES(?,?,?) ON CONFLICT(at_nano) DO UPDATE SET bytes=excluded.bytes,window_json=excluded.window_json",
            params![unix_nano(row.at.instant), bytes, row.json],
        )
        .map_err(wrap)?;
        tx.execute(
            "DELETE FROM eslogger_windows WHERE at_nano<=(SELECT MAX(at_nano) FROM (SELECT at_nano, SUM(bytes) OVER (ORDER BY at_nano DESC) AS kept FROM eslogger_windows) WHERE kept>?)",
            [keep_bytes],
        )
        .map_err(wrap)?;
        tx.commit().map_err(wrap)
    }

    /// The windows that began at or after `since`, newest first, at most `limit`.
    pub fn list_eslogger_windows(&self, since: GoTime, limit: i64) -> Result<Vec<EsloggerWindowRow>, Error> {
        let wrap = |e: rusqlite::Error| Error::wrap("store: list eslogger windows", super::sqlite_text(&e));
        let conn = self.conn();
        let mut stmt = conn
            .prepare("SELECT at_nano,window_json FROM eslogger_windows WHERE at_nano>=? ORDER BY at_nano DESC LIMIT ?")
            .map_err(wrap)?;
        let rows = stmt
            .query_map(params![unix_nano(since.instant), limit.max(0)], |r| {
                Ok(EsloggerWindowRow { at: from_unix_nano(r.get(0)?), json: r.get(1)? })
            })
            .map_err(wrap)?;
        rows.collect::<rusqlite::Result<_>>().map_err(wrap)
    }

    /// Deletes the windows older than `keep_days` (0 keeps [`ESLOGGER_KEEP_DAYS`]).
    pub fn prune_eslogger_windows(&self, keep_days: i64) -> Result<i64, Error> {
        let keep_days = if keep_days <= 0 { ESLOGGER_KEEP_DAYS } else { keep_days };
        let n = self
            .conn()
            .execute("DELETE FROM eslogger_windows WHERE at_nano<?", [days_before_nano(self.now(), keep_days)])
            .map_err(|e| Error::wrap("store: prune eslogger windows", super::sqlite_text(&e)))?;
        Ok(i64::try_from(n).unwrap_or(i64::MAX))
    }
}
