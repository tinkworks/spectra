//! The samples of each process and their one-minute rows, across a clock that is set back.
//!
//! [`metrics::Collector`] marks the newest minute it has written and returns only that one and
//! later ones, so it writes nothing while the clock is behind its mark. Here each run of samples
//! whose times go forward is one *pass* with a collector of its own. A sample more than
//! [`SMALL_STEP`](spectra_base::clock::SMALL_STEP) before the newest one starts the next pass; what
//! the last one had not written is written first.
//!
//! The clock then goes through some minutes a second time, and a table row stands for one minute of
//! one pid. A row of a minute that an earlier pass may have written is therefore put together with
//! the stored one: samples added up, averages weighted by them, the higher maximum.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use jiff::{SignedDuration, Timestamp};
use spectra_base::clock::elapsed;
use spectra_base::gojson::GoTime;
use spectra_store::store::ProcessMetricRow;

use super::service::lock;
use super::store::{SampleStore, StoreResult};
use crate::metrics::{Aggregate, Collector, DEFAULT_RETAIN_WINDOW, Sample};

/// Earlier passes kept while saves fail; past it the oldest is dropped, so a clock that keeps
/// jumping cannot grow memory.
const MAX_EARLIER: usize = 3;

/// The stored row of a pid's minute as it was before this pass wrote to it.
type Before = BTreeMap<(i64, Timestamp), Option<ProcessMetricRow>>;

/// Samples whose times go forward, but for small steps.
#[derive(Clone, Default)]
struct Pass {
    samples: Arc<Collector>,
    first: Option<Timestamp>,
    newest: Option<Timestamp>,
    /// An earlier pass may have written minutes up to this time.
    written_until: Option<Timestamp>,
    before: Arc<Mutex<Before>>,
}

#[derive(Default)]
struct Passes {
    current: Pass,
    /// Oldest first; `true` once its rows are saved.
    earlier: Vec<(Pass, bool)>,
}

/// The last 30 minutes of every process's samples, written to the store as one-minute rows.
#[derive(Default)]
pub struct ProcessHistory {
    passes: Mutex<Passes>,
    /// Held through a flush, so two never read and write the same rows at once.
    flushing: Mutex<()>,
}

impl ProcessHistory {
    pub fn new() -> ProcessHistory {
        ProcessHistory::default()
    }

    /// Records one sample.
    pub fn add(&self, s: Sample) {
        let mut p = lock(&self.passes);
        let at = s.taken_at.instant;
        if p.current.newest.is_some_and(|n| elapsed(at, n).is_none()) {
            p.start_next();
        }
        let cur = &mut p.current;
        cur.first.get_or_insert(at);
        cur.newest = cur.newest.max(Some(at));
        cur.samples.add(s);
    }

    /// The newest `limit` samples of `pid` (all when zero) in the order they were taken; `None` when
    /// it has none.
    pub fn recent(&self, pid: i64, limit: usize) -> Option<Vec<Sample>> {
        let p = lock(&self.passes);
        let passes = p.earlier.iter().map(|(pass, _)| pass).chain([&p.current]);
        let mut all: Vec<Sample> = passes.filter_map(|pass| pass.samples.recent(pid, limit)).flatten().collect();
        if limit > 0 && all.len() > limit {
            all.drain(..all.len() - limit);
        }
        (!all.is_empty()).then_some(all)
    }

    /// Says that rows up to `t` may be stored already: by a daemon that ran before the clock was
    /// set back.
    pub(super) fn written_until(&self, t: Timestamp) {
        let cur = &mut lock(&self.passes).current;
        cur.written_until = cur.written_until.max(Some(t));
    }

    /// Writes the minutes no earlier flush saved, and each pid's newest one again, which may have
    /// been partial. After a failed save the next flush writes the same minutes; those of a process
    /// gone for 30 minutes are dropped.
    pub(super) fn flush(&self, store: &dyn SampleStore, now: Timestamp) -> StoreResult<()> {
        let _one = lock(&self.flushing);
        let (unsaved, current) = {
            let p = lock(&self.passes);
            (p.earlier.iter().filter(|(_, saved)| !saved).map(|(pass, _)| pass.clone()).collect::<Vec<_>>(), p.current.clone())
        };
        for pass in unsaved {
            pass.write(store, pass.newest.unwrap_or(now))?;
            for (e, saved) in &mut lock(&self.passes).earlier {
                *saved |= Arc::ptr_eq(&e.samples, &pass.samples);
            }
        }
        current.write(store, now)?;
        // Until the current pass covers the window by itself, `recent` still needs the earlier ones.
        if current.first.and_then(|f| elapsed(now, f)).is_some_and(|e| e >= DEFAULT_RETAIN_WINDOW) {
            lock(&self.passes).earlier.retain(|(_, saved)| !saved);
        }
        Ok(())
    }
}

impl Passes {
    fn start_next(&mut self) {
        let written_until = self.current.newest.max(self.current.written_until);
        let done = std::mem::replace(&mut self.current, Pass { written_until, ..Pass::default() });
        self.earlier.push((done, false));
        if self.earlier.len() > MAX_EARLIER {
            self.earlier.remove(0);
        }
    }
}

impl Pass {
    fn write(&self, store: &dyn SampleStore, now: Timestamp) -> StoreResult<()> {
        let (minutes, commit) = self.samples.flush_aggregates(now, DEFAULT_RETAIN_WINDOW);
        let mut rows: Vec<ProcessMetricRow> = minutes.iter().map(row).collect();
        if let Some(until) = self.written_until {
            self.add_stored(store, &mut rows, until)?;
        }
        store.save_process_metrics(&rows)?;
        commit.commit();
        Ok(())
    }

    /// Adds to each row up to `until` what an earlier pass stored for its minute. That is read once,
    /// before this pass first writes the minute: a later flush of the minute replaces its own row.
    fn add_stored(&self, store: &dyn SampleStore, rows: &mut [ProcessMetricRow], until: Timestamp) -> StoreResult<()> {
        let mut before = lock(&self.before);
        let again = || rows.iter().map(|r| (r.pid, r.minute_at)).filter(|(_, m)| m.instant <= until);
        let unread: Vec<(i64, GoTime)> = again().filter(|(pid, m)| !before.contains_key(&(*pid, m.instant))).collect();
        if !unread.is_empty() {
            let stored = store.process_metrics_at(&unread)?;
            before.extend(unread.iter().map(|(pid, m)| ((*pid, m.instant), None)));
            before.extend(stored.into_iter().map(|r| ((r.pid, r.minute_at.instant), Some(r))));
        }
        for r in rows {
            if let Some(Some(b)) = before.get(&(r.pid, r.minute_at.instant)) {
                add_row(r, b);
            }
        }
        // A minute whose samples have all left the window is not written again.
        let window = SignedDuration::try_from(DEFAULT_RETAIN_WINDOW).unwrap_or(SignedDuration::MAX) + SignedDuration::from_mins(2);
        if let Some(oldest) = self.newest.and_then(|n| n.checked_sub(window).ok()) {
            before.retain(|(_, minute), _| *minute >= oldest);
        }
        Ok(())
    }
}

fn row(a: &Aggregate) -> ProcessMetricRow {
    ProcessMetricRow {
        pid: a.pid,
        minute_at: GoTime::utc(a.minute_at.instant),
        avg_rss_kib: a.avg_rss_kib,
        max_rss_kib: a.max_rss_kib,
        avg_cpu_pct: a.avg_cpu_pct,
        max_cpu_pct: a.max_cpu_pct,
        sample_count: a.sample_count,
    }
}

/// Folds `b`, another row of the same minute, into `r`.
fn add_row(r: &mut ProcessMetricRow, b: &ProcessMetricRow) {
    let (n, m) = (r.sample_count.max(0), b.sample_count.max(0));
    let total = n.saturating_add(m);
    if total == 0 {
        return;
    }
    let rss = (i128::from(r.avg_rss_kib) * i128::from(n) + i128::from(b.avg_rss_kib) * i128::from(m)) / i128::from(total);
    r.avg_rss_kib = i64::try_from(rss).unwrap_or(i64::MAX);
    r.avg_cpu_pct = (r.avg_cpu_pct * n as f64 + b.avg_cpu_pct * m as f64) / total as f64;
    r.max_rss_kib = r.max_rss_kib.max(b.max_rss_kib);
    r.max_cpu_pct = r.max_cpu_pct.max(b.max_cpu_pct);
    r.sample_count = total;
}
