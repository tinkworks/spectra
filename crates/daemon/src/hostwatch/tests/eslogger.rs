#![allow(clippy::disallowed_methods)] // real threads

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use spectra_base::clock::{Clock, FakeClock};
use spectra_base::gojson::{GoDuration, GoTime};
use spectra_base::proc::CancelToken;
use spectra_host::helperclient::{EsEvent, EsSample, HelperError, HelperSource, eslog};
use spectra_host::spawnorigin::{Query, Record};
use spectra_store::store::Db;

use super::at;
use super::common::{ConstCollector, FakeSpawnBackend, TestStore, test_db};
use crate::hostwatch::eslogger::{GAP, MAX_STORED, RETRY_BUSY, RETRY_FAILED, RETRY_LIMITED};
use crate::hostwatch::{Config, Service, ServiceOptions, SpawnProcess};
use crate::stop::Stop;
use crate::testutil::ShortDir;

const WINDOW: Duration = Duration::from_secs(30);

type Answer = (Duration, Result<EsSample, HelperError>);

/// Answers each window with the next recorded one, which took that long on the clock.
struct Windows {
    clock: Arc<FakeClock>,
    answers: Mutex<VecDeque<Answer>>,
    asked: Mutex<Vec<(i64, i64)>>,
}

impl HelperSource for Windows {
    fn powermetrics_tasks(&self, _: i64) -> Result<Vec<u8>, HelperError> {
        Err(HelperError::Unavailable)
    }

    fn eslogger_sample(&self, duration_ms: i64, max_events: i64) -> Result<EsSample, HelperError> {
        self.asked.lock().expect("lock").push((duration_ms, max_events));
        let (took, answer) = self.answers.lock().expect("lock").pop_front().expect("a recorded window");
        self.clock.advance(took);
        answer
    }
}

struct Fixture {
    svc: Arc<Service>,
    clock: Arc<FakeClock>,
    backend: Arc<FakeSpawnBackend>,
    windows: Arc<Windows>,
    db: Arc<Db>,
    _dir: ShortDir,
}

fn fixture(cfg: Config, answers: Vec<Answer>) -> Fixture {
    let (db, dir) = test_db();
    let clock = Arc::new(FakeClock::new(at(0).instant));
    let backend = FakeSpawnBackend::new(10_000, 100_000);
    let windows = Arc::new(Windows { clock: Arc::clone(&clock), answers: Mutex::new(answers.into()), asked: Mutex::default() });
    let svc = Service::new(ServiceOptions {
        store: Some(TestStore::new(Arc::clone(&db))),
        spawn_backend: Some(backend.clone()),
        uid: Some(501),
        clock: Some(clock.clone()),
        collector: Some(Arc::new(ConstCollector)),
        config: Some(cfg),
        helper: Some(windows.clone()),
        ..ServiceOptions::default()
    });
    Fixture { svc, clock, backend, windows, db, _dir: dir }
}

impl Fixture {
    fn window(&self) -> Option<Duration> {
        let helper: Arc<dyn HelperSource> = self.windows.clone();
        self.svc.eslogger_window(&helper, &Stop::new())
    }

    fn probe(&self, rows: Vec<SpawnProcess>) {
        self.backend.set(rows);
        self.svc.tick_spawn(&CancelToken::new()).expect("probe");
    }

    fn stored(&self) -> Vec<serde_json::Value> {
        let rows = self.db.list_eslogger_windows(GoTime::zero(), 100).expect("windows");
        rows.iter().map(|r| serde_json::from_slice(&r.json).expect("json")).collect()
    }

    fn origin(&self, pid: i64, start: GoTime) -> Option<(Record, Vec<Record>)> {
        let mut resp = self.svc.origins(&[Query { pid, start_time: start }]);
        resp.resolve();
        let a = resp.answers.remove(0);
        a.record.map(|r| (r, a.chain))
    }
}

fn event(kind: &str, secs: i64, pid: i64, path: &str) -> EsEvent {
    let time = at(secs).instant.to_string();
    EsEvent { kind: kind.into(), time, seq: secs.unsigned_abs(), pid, uid: 501, path: path.into(), ..EsEvent::default() }
}

fn fork(secs: i64, pid: i64, child: i64) -> EsEvent {
    EsEvent { child_pid: child, ..event(eslog::EVENT_FORK, secs, pid, "/bin/zsh") }
}

fn exec(secs: i64, pid: i64, path: &str, args: &[&str]) -> EsEvent {
    let args = args.iter().map(|a| a.to_string()).collect();
    EsEvent { args, cwd: "/w/secret-project".into(), ..event(eslog::EVENT_EXEC, secs, pid, path) }
}

fn exit(secs: i64, pid: i64) -> EsEvent {
    EsEvent { status: Some(0), ..event(eslog::EVENT_EXIT, secs, pid, "/bin/zsh") }
}

fn sample(events: Vec<EsEvent>) -> EsSample {
    EsSample { stop_reason: eslog::STOP_DURATION.into(), events, ..EsSample::default() }
}

fn row(pid: i64, ppid: i64, comm: &str, start: GoTime) -> SpawnProcess {
    SpawnProcess { pid, ppid, pgid: 0, uid: 501, comm: comm.into(), start }
}

fn spawned(n: i64) -> Vec<EsEvent> {
    (0..n).map(|i| fork(1, 200, 1000 + i)).collect()
}

#[test]
fn a_child_of_a_parent_no_probe_saw_keeps_its_origin() {
    let events = vec![
        fork(1, 200, 300),
        exec(2, 300, "/bin/sh", &["sh", "-c", "server &"]),
        fork(3, 300, 400),
        exec(4, 400, "/opt/bin/server", &["server", "--token", "hunter2"]),
        exit(5, 300),
    ];
    let f = fixture(Config::default(), vec![(WINDOW, Ok(sample(events)))]);
    let shell = row(200, 1, "zsh", at(-60));
    f.probe(vec![shell.clone()]);
    f.clock.advance(Duration::from_secs(10));
    // The probe sees the server only once it belongs to pid 1, with a start a little off the event's.
    let server = row(400, 1, "server", GoTime::utc(at(3).instant + jiff::SignedDuration::from_millis(40)));
    f.probe(vec![shell.clone(), server.clone()]);
    f.window();
    f.probe(vec![shell, server.clone()]);

    let (record, chain) = f.origin(400, server.start).expect("a record");
    assert_eq!((record.ppid, record.parent_comm.as_str(), record.exited_at.is_zero()), (300, "sh", true));
    assert_eq!(chain.iter().map(|r| r.pid).collect::<Vec<_>>(), [300, 200]);
    assert_eq!((chain[0].exited_at, chain[0].outline.as_str()), (at(5), "sh (2 more arguments)"));
    assert_eq!(f.svc.origin_len_for_test(), 3, "one record per process");
    f.svc.stop_spawn_persister();
}

#[test]
fn stored_windows_hold_no_argument_or_folder() {
    let args = ["curl", "-H", "Authorization: Bearer hunter2", "--user=me:hunter2", "https://h/?key=hunter2", "/etc/hosts"];
    let run = |details| {
        let mut cfg = Config::default();
        cfg.spawn.details = details;
        let other = EsEvent { uid: 0, ..exec(2, 9, "/sbin/other", &["other"]) };
        let f = fixture(cfg, vec![(WINDOW, Ok(sample(vec![exec(1, 300, "/usr/bin/curl", &args), other, exit(3, 300)])))]);
        f.window();
        f.stored().remove(0)
    };
    let w = run(true);
    assert_eq!(
        w["events"],
        serde_json::json!([
            {"type": "exec", "time": "2026-01-01T00:00:01Z", "pid": 300, "ppid": 0, "path": "/usr/bin/curl",
             "outline": "curl /etc/hosts (4 more arguments)"},
            {"type": "exit", "time": "2026-01-01T00:00:03Z", "pid": 300, "ppid": 0, "status": 0},
        ])
    );
    assert_eq!((&w["event_count"], &w["duration_ms"], &w["stop_reason"]), (&2.into(), &30_000.into(), &"duration".into()));
    for text in [w.to_string(), run(false).to_string()] {
        assert!(!text.contains("hunter2") && !text.contains("secret-project") && !text.contains("other\""), "{text}");
    }
    assert!(run(false)["events"][0].get("outline").is_none(), "spawn.details: false keeps no arguments");
}

#[test]
fn a_quiet_window_is_not_stored_and_a_storm_is_cut() {
    let storm = i64::try_from(MAX_STORED).expect("small") + 5;
    let f = fixture(Config::default(), vec![(WINDOW, Ok(sample(Vec::new()))), (WINDOW, Ok(sample(spawned(storm))))]);
    f.window();
    assert!(f.stored().is_empty());
    f.window();
    let w = f.stored().remove(0);
    assert_eq!((w["event_count"].as_i64(), w["events"].as_array().map(Vec::len)), (Some(storm), Some(MAX_STORED)));
}

#[test]
fn processes_no_probe_saw_raise_the_spawn_rate_until_the_window_is_old() {
    // 130 a second over 30 seconds, none of them alive at a probe.
    let f = fixture(Config::default(), vec![(WINDOW, Ok(sample(spawned(3900))))]);
    let shell = || vec![row(200, 1, "zsh", at(-60))];
    f.probe(shell());
    assert_eq!(f.svc.current().0.spawn.expect("state").new_per_sec, 0.0);
    f.window();
    f.probe(shell());
    let (now, alerts) = f.svc.current();
    assert_eq!(now.spawn.expect("state").new_per_sec, 130.0);
    assert!(alerts.iter().any(|a| a.key == "spawn.rate" && a.severity == "critical"), "{alerts:?}");
    f.clock.advance(WINDOW * 2);
    f.probe(shell());
    assert_eq!(f.svc.current().0.spawn.expect("state").new_per_sec, 0.0);
    f.svc.stop_spawn_persister();
}

#[test]
fn one_window_counts_once_towards_the_warning() {
    // 50 a second: over the warning's threshold, under the critical one.
    let busy = || (WINDOW, Ok(sample(spawned(1500))));
    let f = fixture(Config::default(), vec![busy(), busy(), (WINDOW, Ok(sample(Vec::new())))]);
    let probe = || {
        f.clock.advance(Duration::from_secs(5));
        f.probe(vec![row(200, 1, "zsh", at(-60))]);
        let (now, alerts) = f.svc.current();
        let severity = alerts.iter().find(|a| a.key == "spawn.rate").map(|a| a.severity.clone());
        (now.spawn.expect("state").new_per_sec, severity)
    };
    f.window();
    for i in 0..3 {
        assert_eq!(probe(), (50.0, None), "probe {i} of the first window");
    }
    f.window();
    for i in 0..3 {
        assert_eq!(probe(), (50.0, Some("warn".into())), "probe {i} of the second window");
    }
    f.window();
    assert_eq!(probe().0, 0.0);
    f.svc.stop_spawn_persister();
}

#[test]
fn a_burst_that_fills_a_window_early_counts_over_its_full_length() {
    // 1,650 a second for 2 seconds, then the event cap.
    let f = fixture(Config::default(), vec![(Duration::from_secs(2), Ok(sample(spawned(3300))))]);
    f.window();
    f.probe(vec![row(200, 1, "zsh", at(-60))]);
    let (now, alerts) = f.svc.current();
    assert_eq!(now.spawn.expect("state").new_per_sec, 110.0);
    assert!(alerts.is_empty(), "{alerts:?}");
    f.svc.stop_spawn_persister();
}

#[test]
fn a_storm_that_fills_two_windows_in_a_row_counts_over_the_time_it_took() {
    // 300 a second for 3 seconds, then the size cap.
    let full = |reason: &str| (Duration::from_secs(3), Ok(EsSample { stop_reason: reason.into(), ..sample(spawned(900)) }));
    let quiet = || (WINDOW, Ok(sample(Vec::new())));
    let failed = || (Duration::ZERO, Err(HelperError::Unavailable));
    let (bytes, events) = (eslog::STOP_MAX_BYTES, eslog::STOP_MAX_EVENTS);
    let answers = vec![full(bytes), full(events), quiet(), full(bytes), failed(), full(bytes), full(bytes)];
    let f = fixture(Config::default(), answers);
    for (i, want) in [30.0, 300.0, 0.0, 30.0, 30.0, 30.0, 300.0].into_iter().enumerate() {
        f.window();
        assert_eq!(f.svc.eslogger_rate(&GoTime::utc(f.clock.now())).map(|(_, rate)| rate), Some(want), "window {i}");
    }
}

#[test]
fn eslogger_ending_partway_keeps_its_events_and_waits_like_an_error() {
    let partway =
        EsSample { stop_reason: eslog::STOP_EXITED.into(), eslogger_error: "eslogger exited: exit status 1".into(), ..sample(spawned(60)) };
    let f = fixture(Config::default(), vec![(Duration::from_secs(2), Ok(partway)), (WINDOW, Ok(sample(Vec::new())))]);
    assert_eq!(f.window(), Some(RETRY_FAILED));
    assert_eq!(f.stored().remove(0)["event_count"], 60);
    assert_eq!(f.svc.eslogger_rate(&GoTime::utc(f.clock.now())).map(|(_, rate)| rate), Some(2.0));
    assert_eq!(f.window(), Some(GAP));
}

#[test]
fn windows_follow_each_other_but_a_storm_or_an_error_waits() {
    let rpc = |code, message: &str| Err(HelperError::Rpc { code, message: message.into() });
    let cases: Vec<(Answer, Duration)> = vec![
        ((WINDOW, Ok(sample(Vec::new()))), GAP),
        ((WINDOW + Duration::from_secs(1), Ok(sample(Vec::new()))), GAP),
        // The event cap ended it early: the next one still starts a window's length after it.
        ((Duration::from_secs(2), Ok(sample(spawned(1)))), Duration::from_secs(28)),
        ((Duration::ZERO, rpc(-32000, "helper.eslogger.sample: a window is already running for this uid")), RETRY_BUSY),
        ((Duration::ZERO, rpc(-32000, "helper.eslogger.sample: busy (2 windows running)")), RETRY_BUSY),
        ((Duration::ZERO, rpc(-32001, "rate limit exceeded")), RETRY_LIMITED),
        ((Duration::ZERO, rpc(-32000, "helper.eslogger.sample: eslogger exited: exit status 1")), RETRY_FAILED),
        ((Duration::ZERO, rpc(-32601, "method not found")), RETRY_FAILED),
        ((Duration::ZERO, Err(HelperError::Unavailable)), RETRY_FAILED),
    ];
    let (answers, waits): (Vec<_>, Vec<_>) = cases.into_iter().unzip();
    let f = fixture(Config::default(), answers);
    for (i, want) in waits.into_iter().enumerate() {
        assert_eq!(f.window(), Some(want), "case {i}");
    }
    assert!(f.windows.asked.lock().expect("lock").iter().all(|a| *a == (30_000, eslog::MAX_EVENTS)));
}

#[test]
fn a_stop_does_not_wait_for_the_window() {
    struct Hangs(Mutex<Option<mpsc::Sender<()>>>, Mutex<mpsc::Receiver<()>>);
    impl HelperSource for Hangs {
        fn powermetrics_tasks(&self, _: i64) -> Result<Vec<u8>, HelperError> {
            Err(HelperError::Unavailable)
        }
        fn eslogger_sample(&self, _: i64, _: i64) -> Result<EsSample, HelperError> {
            drop(self.0.lock().expect("lock").take());
            let _ = self.1.lock().expect("lock").recv();
            Ok(EsSample::default())
        }
    }
    let f = fixture(Config::default(), Vec::new());
    let (called_tx, called) = mpsc::channel();
    let (release, hang) = mpsc::channel();
    let helper: Arc<dyn HelperSource> = Arc::new(Hangs(Mutex::new(Some(called_tx)), Mutex::new(hang)));
    let stop = Stop::new();
    let window = {
        let (svc, stop) = (Arc::clone(&f.svc), stop.clone());
        std::thread::spawn(move || svc.eslogger_window(&helper, &stop))
    };
    assert!(called.recv().is_err(), "the call began");
    stop.stop();
    assert_eq!(window.join().expect("window"), None);
    drop(release);
}

#[test]
fn no_windows_run_when_turned_off_or_without_a_helper() {
    let mut cfg = Config::default();
    cfg.spawn.eslogger = false;
    let f = fixture(cfg, Vec::new());
    assert!(f.svc.start_eslogger(&Stop::new()).is_none());
    let svc = Service::new(ServiceOptions { collector: Some(Arc::new(ConstCollector)), ..ServiceOptions::default() });
    assert!(svc.start_eslogger(&Stop::new()).is_none());
}

#[test]
fn the_window_length_is_bounded() {
    let load = |yaml: &'static str| super::config::load(yaml);
    let (c, err) = load("spawn:\n  eslogger: false\n  eslogger_window: 5s\n");
    assert!(err.is_none() && !c.spawn.eslogger && c.spawn.eslogger_window == GoDuration(5_000_000_000), "{err:?}");
    for yaml in ["spawn:\n  eslogger_window: 4s\n", "spawn:\n  eslogger_window: 31s\n"] {
        let (c, err) = load(yaml);
        assert_eq!(err.as_deref(), Some("spawn.eslogger_window must be between 5s and 30s"));
        assert!(c.spawn.eslogger && c.spawn.eslogger_window == GoDuration(30_000_000_000));
    }
}
