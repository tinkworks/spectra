//! A clock that is set back while the daemon samples: it goes on from the new time.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use spectra_base::clock::{Clock, FakeClock};
use spectra_base::gojson::GoTime;
use spectra_base::proc::CancelToken;
use spectra_store::store::{Db, Options, ProcessMetricRow};

use super::at;
use super::common::{TestStore, base_sample_at};
use crate::hostwatch::{ProcessHistory, Sample, Sampler, Service, ServiceOptions};
use crate::metrics;
use crate::testutil::ShortDir;

const PID: i64 = 42;

/// Samples the fake clock's time and one process of `rss` KiB.
struct ClockCollector {
    clock: Arc<FakeClock>,
    metrics: Arc<ProcessHistory>,
    rss: AtomicI64,
}

impl Sampler for ClockCollector {
    fn collect(&self, _cancel: &CancelToken) -> Result<Sample, String> {
        let now = GoTime::utc(self.clock.now());
        let rss_kib = self.rss.load(Ordering::SeqCst);
        self.metrics.add(metrics::Sample { taken_at: now, pid: PID, rss_kib, cpu_pct: 10.0, vsize_kib: 0 });
        Ok(base_sample_at(now))
    }
}

struct Rig {
    clock: Arc<FakeClock>,
    store: Arc<TestStore>,
    collector: Arc<ClockCollector>,
    svc: Arc<Service>,
    _dir: Option<ShortDir>,
}

impl Rig {
    /// A daemon whose clock says `secs`, on a new database with the same clock.
    fn new(secs: i64) -> Rig {
        let clock = Arc::new(FakeClock::new(at(secs).instant));
        let dir = ShortDir::new();
        let db = Db::open_with_options(&dir.join("w.db"), Options { clock: Some(clock.clone()), ids: None }).expect("open");
        Rig { _dir: Some(dir), ..Rig::over(clock, TestStore::new(Arc::new(db))) }
    }

    fn over(clock: Arc<FakeClock>, store: Arc<TestStore>) -> Rig {
        let metrics = Arc::new(ProcessHistory::new());
        let collector = Arc::new(ClockCollector { clock: clock.clone(), metrics: metrics.clone(), rss: AtomicI64::new(100) });
        let svc = Service::new(ServiceOptions {
            store: Some(store.clone()),
            collector: Some(collector.clone()),
            metrics: Some(metrics),
            clock: Some(clock.clone()),
            ..ServiceOptions::default()
        });
        Rig { clock, store, collector, svc, _dir: None }
    }

    /// Another daemon on the same database.
    fn restarted(&self) -> Rig {
        let rig = Rig::over(self.clock.clone(), self.store.clone());
        rig.svc.restore().expect("restore");
        rig
    }

    /// One tick every 15 seconds, the first one now.
    fn sample(&self, minutes: i64) {
        for _ in 0..minutes * 4 {
            self.svc.tick(&CancelToken::new()).expect("tick");
            self.clock.advance(Duration::from_secs(15));
        }
    }

    /// The stored rows, oldest first, as (minute after `at(0)`, samples, average rss, highest rss).
    fn rows(&self) -> Vec<(i64, i64, i64, i64)> {
        let row = |r: &ProcessMetricRow| {
            (r.minute_at.instant.duration_since(at(0).instant).as_mins(), r.sample_count, r.avg_rss_kib, r.max_rss_kib)
        };
        let mut rows: Vec<_> = self.store.db.get_process_metrics(PID, 0).expect("rows").iter().map(row).collect();
        rows.sort_unstable();
        rows
    }
}

/// `n` full minutes from `from`, each with `samples` samples of `avg` and `max`.
fn full(from: i64, n: i64, samples: i64, avg: i64, max: i64) -> Vec<(i64, i64, i64, i64)> {
    (from..from + n).map(|m| (m, samples, avg, max)).collect()
}

// #1392: nothing was saved until the clock had passed the last minute saved before the step.
#[test]
fn minutes_are_saved_from_the_new_time_and_the_older_ones_stay() {
    let rig = Rig::new(3600);
    rig.sample(10);
    rig.clock.set(at(1800).instant);
    rig.sample(5);
    let rows = rig.rows();
    // The last minute before the step had not been flushed in full yet; the newest one is partial.
    let mut want = full(30, 4, 4, 100, 100);
    want.push((34, 1, 100, 100));
    want.extend(full(60, 10, 4, 100, 100));
    assert_eq!(rows, want);
}

#[test]
fn a_minute_the_clock_goes_through_twice_is_one_row_of_all_its_samples() {
    let rig = Rig::new(3600);
    rig.sample(10);
    rig.clock.set(at(3600 + 5 * 60).instant);
    rig.collector.rss.store(400, Ordering::SeqCst);
    rig.sample(8);
    let mut want = full(60, 5, 4, 100, 100);
    want.extend(full(65, 5, 8, 250, 400));
    want.extend(full(70, 2, 4, 400, 400));
    want.push((72, 1, 400, 400));
    assert_eq!(rig.rows(), want);
    assert_eq!(rig.store.metric_reads.load(Ordering::SeqCst), 5, "one read for each minute seen before");
}

#[test]
fn a_row_of_two_passes_weighs_each_by_its_samples() {
    let rig = Rig::new(3600);
    let history = ProcessHistory::new();
    let pass = |samples: &[(i64, f64)]| {
        for (i, &(rss_kib, cpu_pct)) in samples.iter().enumerate() {
            history.add(metrics::Sample { taken_at: at(3600 + i as i64 * 15), pid: PID, rss_kib, cpu_pct, vsize_kib: 0 });
        }
        history.flush(rig.store.as_ref(), at(3645).instant).expect("flush");
    };
    pass(&[(100, 10.0), (100, 20.0), (700, 90.0)]);
    pass(&[(500, 20.0)]);
    let rows = rig.store.db.get_process_metrics(PID, 0).expect("rows");
    let got: Vec<_> = rows.iter().map(|r| (r.sample_count, r.avg_rss_kib, r.max_rss_kib, r.avg_cpu_pct, r.max_cpu_pct)).collect();
    assert_eq!(got, [(4, 350, 700, 35.0, 90.0)]);
}

#[test]
fn a_second_step_back_adds_to_the_same_rows() {
    let rig = Rig::new(3600);
    for _ in 0..3 {
        rig.clock.set(at(3600).instant);
        rig.sample(3);
    }
    rig.sample(1);
    assert_eq!(rig.rows(), [(60, 12, 100, 100), (61, 12, 100, 100), (62, 12, 100, 100), (63, 1, 100, 100)]);
}

#[test]
fn a_second_step_does_not_forget_minutes_written_before_the_first() {
    let rig = Rig::new(3600);
    rig.sample(3);
    for minutes in [1, 7] {
        rig.clock.set(at(57 * 60).instant);
        rig.sample(minutes);
    }
    let mut want = full(57, 1, 8, 100, 100);
    want.extend(full(58, 2, 4, 100, 100));
    want.extend(full(60, 3, 8, 100, 100));
    want.push((63, 1, 100, 100));
    assert_eq!(rig.rows(), want);
}

#[test]
fn many_small_steps_back_count_as_one_large_one() {
    let rig = Rig::new(3600);
    rig.sample(3);
    for _ in 0..45 {
        rig.clock.set(rig.clock.now().checked_sub(jiff::SignedDuration::from_secs(4)).expect("in range"));
        rig.svc.tick(&CancelToken::new()).expect("tick");
    }
    rig.sample(2);
    let rows = rig.rows();
    assert!(rows[0].0 == 60 && rows[0].1 > 4 && rows[1].1 > 4, "{rows:?}");
}

#[test]
fn a_step_of_two_seconds_reads_no_rows_and_loses_no_minute() {
    let rig = Rig::new(3600);
    rig.sample(5);
    let now = rig.clock.now();
    rig.clock.set(now.checked_sub(jiff::SignedDuration::from_secs(2)).expect("in range"));
    rig.sample(5);
    let minutes: Vec<i64> = rig.rows().iter().map(|r| r.0).collect();
    assert_eq!(minutes, (60..70).collect::<Vec<_>>());
    assert_eq!(rig.store.metric_reads.load(Ordering::SeqCst), 0);
}

#[test]
fn minutes_whose_save_fails_at_the_step_are_saved_later() {
    let rig = Rig::new(3600);
    rig.sample(3);
    rig.clock.set(at(1800).instant);
    rig.store.fail_metrics.store(2, Ordering::SeqCst);
    rig.sample(2);
    assert!(rig.rows().iter().all(|r| r.0 >= 60), "nothing new saved yet: {:?}", rig.rows());
    rig.sample(2);
    let mut want = full(30, 3, 4, 100, 100);
    want.push((33, 1, 100, 100));
    want.extend(full(60, 3, 4, 100, 100));
    assert_eq!(rig.rows(), want);
}

#[test]
fn a_daemon_started_after_the_step_adds_to_the_rows_of_the_one_before() {
    let first = Rig::new(3600);
    first.sample(6);
    first.clock.set(at(3600).instant);
    let second = first.restarted();
    second.sample(3);
    let rows = second.rows();
    assert_eq!(rows[..2], [(60, 8, 100, 100), (61, 8, 100, 100)], "{rows:?}");
}

#[test]
fn the_history_of_a_process_is_in_the_order_it_was_sampled() {
    let rig = Rig::new(3600);
    rig.sample(1);
    rig.clock.set(at(600).instant);
    rig.sample(1);
    let secs = |limit: i64| -> Vec<i64> {
        let v = rig.svc.process_history(PID, limit).expect("history");
        v.iter().map(|s| s.taken_at.instant.duration_since(at(0).instant).as_secs()).collect()
    };
    assert_eq!(secs(6), [645, 630, 615, 600, 3645, 3630]);
    rig.sample(40);
    assert!(secs(0).iter().all(|&s| s < 3600), "samples from before the step outlived the window");
}

#[test]
fn old_rows_are_pruned_at_the_new_time() {
    let rig = Rig::new(40 * 86_400);
    rig.sample(2);
    rig.clock.set(at(30 * 86_400).instant);
    rig.store.db.save_host_sample(at(86_400), b"{}").expect("save");
    rig.sample(1);
    let oldest = |rig: &Rig| rig.store.db.list_host_samples(GoTime::zero(), 0).expect("rows").iter().map(|r| r.at.instant).min();
    assert_eq!(oldest(&rig), Some(at(30 * 86_400).instant));
}

#[test]
fn the_window_drops_samples_from_before_the_step_after_two_hours() {
    let mut w = VecDeque::new();
    let mut add = |from: i64, n: i64| {
        for i in 0..n {
            super::super::service::append_window(&mut w, Sample { at: at(from + i * 15), ..Sample::default() });
        }
        (w.len(), w.front().map(|s| s.at.instant))
    };
    let two_hours = 2 * 3600 / 15 + 1;
    assert_eq!(add(100_000, two_hours).0, 481);
    assert_eq!(add(50_000, two_hours), (962, Some(at(100_000).instant)));
    assert_eq!(add(50_000 + 481 * 15, 3), (481, Some(at(50_000 + 3 * 15).instant)), "it stays at two hours");
}

#[test]
fn samples_since_a_time_leave_out_those_dated_after_now() {
    let rig = Rig::new(3600);
    rig.sample(2);
    rig.clock.set(at(1800).instant);
    rig.sample(1);
    let secs = |since: Option<GoTime>, limit: i64| -> Vec<i64> {
        let v = rig.svc.samples(since, limit).expect("samples").unwrap_or_default();
        v.iter().map(|s| s.at.instant.duration_since(at(0).instant).as_secs()).collect()
    };
    assert_eq!(secs(Some(at(1000)), 0), [1845, 1830, 1815, 1800], "from the store");
    assert_eq!(secs(None, 5), [1845, 1830, 1815, 1800, 3705], "the newest taken");
    assert_eq!(secs(None, 100)[..5], [1845, 1830, 1815, 1800, 3705], "from the store");
}
