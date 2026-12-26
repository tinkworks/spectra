use std::cell::Cell;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use jiff::Timestamp;
use spectra_base::clock::{Clock, FakeClock, Sleeper};
use spectra_base::job::{Exit, FakeJob, Job, SIGINT, SIGKILL, SIGTERM, SpawnError, Spawner, Usage};
use spectra_base::proc::Cmd;

use super::linux::{io_write_bytes, parse_stat, status_kib};
use super::record::Precision;
use super::{Cpu, Detail, Interrupt, Mark, Marked, Params, Row, Source, run_command, run_pid};
use crate::jobmeter::{END_EXITED, END_GONE, END_INTERRUPTED, END_TIMEOUT};
use crate::testfs::MapFs;

/// A clock that only the sleeper moves, so a run takes no real time.
struct Sim(FakeClock);

impl Sim {
    fn new() -> Sim {
        Sim(FakeClock::new(Timestamp::from_second(1_000_000).expect("timestamp")))
    }
}

impl Clock for Sim {
    fn now(&self) -> Timestamp {
        self.0.now()
    }

    fn steady(&self) -> Duration {
        self.0.steady()
    }
}

impl Sleeper for Sim {
    fn sleep(&self, d: Duration) {
        self.0.advance(d);
    }
}

type DetailFn = Box<dyn Fn(&Row, usize) -> Detail + Send + Sync>;
type MarkFn = Box<dyn Fn(i64) -> Marked + Send + Sync>;

/// A process table that answers the n-th scan with the n-th frame (the last one after that).
struct Frames {
    frames: Vec<Vec<Row>>,
    n: Mutex<usize>,
    detail: DetailFn,
    marks: MarkFn,
    sem: super::Semantics,
    /// Read the known processes before the table, as Linux does; otherwise after it.
    early_reads: bool,
}

impl Frames {
    fn new(frames: Vec<Vec<Row>>) -> Frames {
        Frames {
            frames,
            n: Mutex::new(0),
            detail: Box::new(|_, _| Detail::default()),
            marks: Box::new(|_| Marked::No),
            early_reads: true,
            sem: super::Semantics { cpu_includes_reaped_children: true, io_includes_reaped_children: true, ..super::Semantics::default() },
        }
    }

    fn detail(mut self, f: impl Fn(&Row, usize) -> Detail + Send + Sync + 'static) -> Frames {
        self.detail = Box::new(f);
        self
    }

    fn marks(mut self, f: impl Fn(i64) -> Marked + Send + Sync + 'static) -> Frames {
        self.marks = Box::new(f);
        self
    }
}

impl Source for Frames {
    fn scan(&self) -> Result<Vec<Row>, String> {
        let mut n = self.n.lock().expect("lock");
        let frame = self.frames.get(*n).or(self.frames.last()).cloned().ok_or("no frames")?;
        *n += 1;
        Ok(frame)
    }

    fn scan_with(&self, known: &[Row]) -> Result<super::Scan, String> {
        if !self.early_reads {
            return Ok(super::Scan { rows: self.scan()?, early: HashMap::new() });
        }
        let n = *self.n.lock().expect("lock");
        let early = known.iter().filter(|r| !r.zombie).map(|r| ((r.pid, r.start), (self.detail)(r, n))).collect();
        Ok(super::Scan { rows: self.scan()?, early })
    }

    fn detail(&self, row: &Row) -> Detail {
        let n = *self.n.lock().expect("lock");
        (self.detail)(row, n.saturating_sub(1))
    }

    fn semantics(&self) -> super::Semantics {
        self.sem
    }

    fn marked(&self, pid: i64, _mark: &Mark) -> Marked {
        (self.marks)(pid)
    }
}

fn row(pid: i64, ppid: i64, start: u64, rss_kib: i64, cpu: (u64, u64, u64, u64)) -> Row {
    Row {
        pid,
        ppid,
        start,
        zombie: false,
        pre_exec: false,
        command: format!("p{pid}"),
        rss_kib,
        cpu: Some(Cpu { user_ms: cpu.0, system_ms: cpu.1, child_user_ms: cpu.2, child_system_ms: cpu.3 }),
    }
}

fn write_bytes(n: u64) -> Detail {
    Detail { write_bytes: Some(Ok(n)), ..Detail::default() }
}

struct OneJob(Mutex<Option<Box<dyn Job>>>);

impl Spawner for OneJob {
    fn spawn(&self, _: &Cmd, _: Option<(&str, &str)>) -> Result<Box<dyn Job>, SpawnError> {
        Ok(self.0.lock().expect("lock").take().expect("one job"))
    }
}

fn job(pid: i64, polls: usize, usage: Option<Usage>) -> OneJob {
    OneJob(Mutex::new(Some(Box::new(FakeJob::new(pid, polls, Exit { code: Some(0), signal: None, usage, elapsed: None })))))
}

fn mark() -> Mark {
    Mark { key: "SPECTRA_MEASURE".into(), value: "x".into() }
}

fn never() -> Interrupt {
    Interrupt::default()
}

fn params<'a>(source: &'a dyn Source, sim: &'a Sim, interrupt: &'a dyn Fn() -> Interrupt) -> Params<'a> {
    Params { source, clock: sim, sleeper: sim, interval: Duration::from_millis(10), interrupt, forward_sigint: true }
}

fn cmd() -> Cmd {
    Cmd::new("job", ["--x"])
}

#[test]
fn a_child_that_exits_before_the_parent_still_counts() {
    // Frame 0 sees the child using 400ms; by frame 1 it has exited and the parent has reaped it,
    // so its time is in the parent's `cutime` and is not counted twice.
    let sim = Sim::new();
    let src = Frames::new(vec![
        vec![row(10, 1, 100, 1000, (100, 0, 0, 0)), row(11, 10, 101, 3000, (400, 0, 0, 0))],
        vec![row(10, 1, 100, 1000, (100, 0, 0, 0))],
        vec![row(10, 1, 100, 1000, (100, 0, 500, 0))],
    ])
    .detail(|r, frame| {
        write_bytes(match (r.pid, frame) {
            (10, 0) => 10_000,
            (10, _) => 21_000, // its own, and the child it reaped
            _ => 11_000,
        })
    });
    let rec = run_pid(10, Some(Duration::from_millis(25)), &params(&src, &sim, &never)).expect("record");
    assert_eq!(rec.cpu_user_ms, Some(600), "100 own + 500 reaped child, not 1000");
    assert_eq!(rec.peak_rss_kib, Some(4000), "parent and child were alive together at the first scan");
    assert_eq!(
        rec.disk_write_bytes,
        Some(21_000),
        "the child's writes stay after it exited, and are not added to the parent's reading of them"
    );
    assert_eq!((rec.processes_seen, rec.processes_peak), (2, 2));
}

#[test]
fn a_child_not_yet_reaped_is_counted_from_its_own_reading() {
    let sim = Sim::new();
    let src = Frames::new(vec![
        vec![row(10, 1, 100, 1000, (100, 0, 0, 0)), row(11, 10, 101, 3000, (400, 50, 0, 0))],
        vec![row(10, 1, 100, 1000, (120, 0, 0, 0))],
    ]);
    let rec = run_pid(10, Some(Duration::from_millis(25)), &params(&src, &sim, &never)).expect("record");
    assert_eq!((rec.cpu_user_ms, rec.cpu_system_ms), (Some(520), Some(50)));
}

#[test]
fn a_grandchild_that_outlives_the_job_is_followed_and_counted() {
    let sim = Sim::new();
    let usage = Usage { user_micros: 700_000, system_micros: 100_000, max_rss_kib: 2048 };
    let src = Frames::new(vec![
        // spawn: the root, then a child and a grandchild appear
        vec![row(10, 1, 100, 500, (0, 0, 0, 0))],
        vec![row(10, 1, 100, 500, (10, 0, 0, 0)), row(11, 10, 101, 700, (10, 0, 0, 0)), row(12, 11, 102, 900, (20, 0, 0, 0))],
        // the job exits, its child with it; the grandchild is reparented to pid 1 and runs on
        vec![row(12, 1, 102, 900, (300, 40, 0, 0))],
    ])
    .detail(|r, _| write_bytes(if r.pid == 12 { 4096 } else { 0 }));
    let rec = run_command(&job(10, 12, Some(usage)), &cmd(), mark(), &params(&src, &sim, &never)).expect("record");
    assert_eq!(rec.survivors, 1);
    assert_eq!(rec.end, END_EXITED);
    // wait4 covers 10 and 11; the reparented 12 is added from its samples.
    assert_eq!((rec.cpu_user_ms, rec.cpu_system_ms), (Some(700 + 300), Some(100 + 40)));
    assert_eq!(rec.disk_write_bytes, Some(4096));
    assert!(rec.notes.iter().any(|n| n.contains("still running")), "{:?}", rec.notes);
}

#[test]
fn a_process_that_moved_to_another_session_is_found_by_its_mark() {
    // pid 20 was double-forked: its parent is pid 1 from its first scan, so only the mark ties it
    // to the job. pid 21 started later and does not carry it; pid 5 started before the job.
    let sim = Sim::new();
    let src = Frames::new(vec![
        vec![row(10, 1, 100, 500, (0, 0, 0, 0)), row(5, 1, 50, 100, (0, 0, 0, 0))],
        vec![
            row(10, 1, 100, 500, (0, 0, 0, 0)),
            row(5, 1, 50, 100, (0, 0, 0, 0)),
            row(20, 1, 110, 8000, (250, 0, 0, 0)),
            row(21, 1, 111, 9000, (999, 0, 0, 0)),
            row(22, 20, 112, 1000, (5, 0, 0, 0)),
        ],
    ])
    // pid 5 started before the root: never asked
    .marks(|pid| if matches!(pid, 20 | 5) { Marked::Yes } else { Marked::No });
    let usage = Usage { user_micros: 1_000, system_micros: 0, max_rss_kib: 500 };
    let rec = run_command(&job(10, 8, Some(usage)), &cmd(), mark(), &params(&src, &sim, &never)).expect("record");
    assert_eq!(rec.processes_seen, 3, "root, the marked process and its child");
    assert_eq!(rec.peak_rss_kib, Some(500 + 8000 + 1000));
    assert_eq!(rec.cpu_user_ms, Some(1 + 250 + 5));
}

#[test]
fn without_a_readable_environment_the_tree_is_found_by_parentage_only() {
    let sim = Sim::new();
    let src =
        Frames::new(vec![vec![row(10, 1, 100, 500, (0, 0, 0, 0)), row(20, 1, 110, 8000, (250, 0, 0, 0))]]).marks(|_| Marked::Unreadable);
    let rec = run_command(&job(10, 3, None), &cmd(), mark(), &params(&src, &sim, &never)).expect("record");
    assert_eq!(rec.processes_seen, 1);
}

#[test]
fn a_very_short_job_gets_exact_numbers_and_says_what_it_could_not_read() {
    // The job is over at its first poll: the one scan saw it before it ran. Its disk was never
    // read, which must say so rather than report zero.
    let sim = Sim::new();
    let src = Frames::new(vec![vec![row(10, 1, 100, 0, (0, 0, 0, 0))]])
        .detail(|_, _| Detail { write_bytes: Some(Err("/proc/10/io: Permission denied (os error 13)".into())), ..Detail::default() });
    let usage = Usage { user_micros: 1_500, system_micros: 2_500, max_rss_kib: 1536 };
    let rec = run_command(&job(10, 0, Some(usage)), &cmd(), mark(), &params(&src, &sim, &never)).expect("record");
    assert_eq!((rec.cpu_user_ms, rec.cpu_system_ms), (Some(1), Some(2)));
    assert_eq!(rec.peak_process_rss_kib, Some(1536));
    assert_eq!(rec.peak_rss_kib, Some(1536), "the tree held at least its largest process");
    assert_eq!(rec.precision.get("peak_process_rss_kib").map(String::as_str), Some(Precision::REAPED));
    assert_eq!(rec.precision.get("peak_rss_kib").map(String::as_str), Some(Precision::SAMPLED));
    assert_eq!(rec.precision.get("cpu_user_ms").map(String::as_str), Some(Precision::REAPED));
    assert_eq!(rec.disk_write_bytes, None);
    assert!(rec.unavailable["disk_write_bytes"].contains("Permission denied"));
    assert_eq!(rec.exit_code, Some(0));
    assert_eq!(rec.wall_ms, 0);
}

#[test]
fn wall_time_is_the_exit_poll_not_the_sampling_interval() {
    let sim = Sim::new();
    let src = Frames::new(vec![vec![row(10, 1, 100, 1, (0, 0, 0, 0))]]);
    let interval_ms = 10;
    let mut p = params(&src, &sim, &never);
    p.interval = Duration::from_millis(interval_ms * 100);
    let rec = run_command(&job(10, 7, None), &cmd(), mark(), &p).expect("record");
    assert_eq!(rec.wall_ms, 14, "7 polls of 2ms before the exit is seen");
}

#[test]
fn many_processes_are_all_followed_whatever_order_the_table_lists_them() {
    // 3000 processes in a chain, listed child-first, plus a fan of 2000 under the root.
    let sim = Sim::new();
    let mut rows: Vec<Row> = (0..3000).map(|i| row(100 + i, if i == 0 { 10 } else { 99 + i }, 200 + i as u64, 10, (1, 0, 0, 0))).collect();
    rows.extend((0..2000).map(|i| row(5000 + i, 10, 9000 + i as u64, 20, (1, 0, 0, 0))));
    rows.push(row(10, 1, 100, 1, (1, 0, 0, 0)));
    rows.extend((0..1000).map(|i| row(20_000 + i, 1, 100 + i as u64, 999, (1, 0, 0, 0))));
    rows.reverse();
    let src = Frames::new(vec![rows]).detail(|_, _| write_bytes(1));
    let rec = run_pid(10, Some(Duration::from_millis(20)), &params(&src, &sim, &never)).expect("record");
    assert_eq!(rec.processes_seen, 1 + 3000 + 2000);
    assert_eq!(rec.peak_rss_kib, Some(1 + 3000 * 10 + 2000 * 20));
    assert_eq!(rec.disk_write_bytes, Some(5001));
    assert_eq!(rec.cpu_user_ms, Some(5001));
}

#[test]
fn a_reused_pid_is_another_process() {
    let sim = Sim::new();
    let src = Frames::new(vec![
        vec![row(10, 1, 100, 1000, (100, 0, 0, 0)), row(11, 10, 101, 3000, (400, 0, 0, 0))],
        // pid 11 is gone and its number now belongs to an unrelated process under pid 1
        vec![row(10, 1, 100, 1000, (100, 0, 0, 0)), row(11, 1, 900, 77_000, (9000, 0, 0, 0))],
    ]);
    let rec = run_pid(10, Some(Duration::from_millis(25)), &params(&src, &sim, &never)).expect("record");
    assert_eq!(rec.peak_rss_kib, Some(4000));
    assert_eq!(rec.cpu_user_ms, Some(500));
}

#[test]
fn disk_written_is_null_when_no_process_could_be_read_and_noted_when_some_could_not() {
    let sim = Sim::new();
    let frames = vec![vec![row(10, 1, 100, 10, (1, 0, 0, 0)), row(11, 10, 101, 10, (1, 0, 0, 0))]];
    let denied = Frames::new(frames.clone())
        .detail(|_, _| Detail { write_bytes: Some(Err("/proc/x/io: Permission denied".into())), ..Detail::default() });
    let rec = run_pid(10, Some(Duration::from_millis(20)), &params(&denied, &sim, &never)).expect("record");
    assert_eq!(rec.disk_write_bytes, None);
    assert!(rec.unavailable["disk_write_bytes"].contains("Permission denied"));

    let some = Frames::new(frames).detail(|r, _| {
        if r.pid == 10 { write_bytes(300) } else { Detail { write_bytes: Some(Err("denied".into())), ..Detail::default() } }
    });
    let rec = run_pid(10, Some(Duration::from_millis(20)), &params(&some, &sim, &never)).expect("record");
    assert_eq!(rec.disk_write_bytes, Some(300));
    assert!(rec.notes.iter().any(|n| n.contains("1 of 2 processes")), "{:?}", rec.notes);
}

#[test]
fn following_a_pid_ends_when_it_vanishes_and_reports_no_exit_status() {
    let sim = Sim::new();
    let src = Frames::new(vec![
        vec![row(10, 1, 100, 10, (1, 0, 0, 0))],
        vec![row(10, 1, 100, 10, (2, 0, 0, 0))],
        vec![row(3, 1, 3, 10, (0, 0, 0, 0))],
    ]);
    let rec = run_pid(10, None, &params(&src, &sim, &never)).expect("record");
    assert_eq!(rec.end, END_GONE);
    assert_eq!(rec.exit_code, None);
    assert!(rec.unavailable.contains_key("exit_code"));
    assert_eq!(rec.wall_ms, 10, "dated by the last sample that saw it");
    assert_eq!(rec.cpu_user_ms, Some(2));
    assert_eq!(rec.precision["cpu_user_ms"], Precision::SAMPLED);
}

#[test]
fn a_zombie_target_ends_the_follow_and_its_final_times_count() {
    let sim = Sim::new();
    let mut dead = row(10, 1, 100, 0, (5, 0, 40, 0));
    dead.zombie = true;
    let src = Frames::new(vec![vec![row(10, 1, 100, 10, (1, 0, 0, 0))], vec![dead]]);
    let rec = run_pid(10, None, &params(&src, &sim, &never)).expect("record");
    assert_eq!((rec.end.as_str(), rec.cpu_user_ms), (END_GONE, Some(45)));
}

#[test]
fn the_limit_and_cancellation_end_a_follow() {
    let sim = Sim::new();
    let src = Frames::new(vec![vec![row(10, 1, 100, 10, (1, 0, 0, 0))]]);
    let rec = run_pid(10, Some(Duration::from_millis(35)), &params(&src, &sim, &never)).expect("record");
    assert_eq!(rec.end, END_TIMEOUT);
    assert_eq!(rec.wall_ms, 35);

    let cancel = signals(&[(3, 1)], SIGTERM);
    let rec = run_pid(10, None, &params(&src, &sim, &cancel)).expect("record");
    assert_eq!(rec.end, END_INTERRUPTED);
}

type Sent = std::sync::Arc<Mutex<Vec<(Vec<i64>, i32)>>>;

fn job_with_signals(pid: i64, polls: usize) -> (OneJob, Sent) {
    let fake = FakeJob::new(pid, polls, Exit { code: Some(0), signal: None, usage: None, elapsed: None });
    let sent = std::sync::Arc::clone(&fake.signals);
    (OneJob(Mutex::new(Some(Box::new(fake)))), sent)
}

/// An interrupt state that starts at `first` signals after the `after`th look and reaches
/// `second` after `later`.
fn signals(steps: &'static [(usize, u32)], signal: i32) -> impl Fn() -> Interrupt {
    let looks = Cell::new(0usize);
    move || {
        looks.set(looks.get() + 1);
        let count = steps.iter().rev().find(|(at, _)| looks.get() >= *at).map_or(0, |(_, c)| *c);
        Interrupt { count, signal }
    }
}

#[test]
fn the_first_signal_is_passed_on_and_the_job_is_waited_for_to_its_end() {
    let sim = Sim::new();
    let src = Frames::new(vec![vec![row(10, 1, 100, 10, (1, 0, 0, 0)), row(11, 10, 101, 10, (1, 0, 0, 0))]]);
    let (j, sent) = job_with_signals(10, 3000);
    let irq = signals(&[(5, 1)], SIGINT);
    let rec = run_command(&j, &cmd(), mark(), &params(&src, &sim, &irq)).expect("record");
    assert_eq!(*sent.lock().expect("lock"), [(vec![10, 11], SIGINT)], "once, to the whole tree");
    assert_eq!((rec.end.as_str(), rec.exit_code), ("interrupted", Some(0)), "waited for the job and kept its exit");
    assert!(rec.wall_ms > 5000, "not given up after a grace period: {}", rec.wall_ms);
    assert!(rec.notes.iter().any(|n| n.contains("signal 2 was passed on")), "{:?}", rec.notes);
}

#[test]
fn a_second_signal_kills_the_tree() {
    let sim = Sim::new();
    let src = Frames::new(vec![vec![row(10, 1, 100, 10, (1, 0, 0, 0)), row(11, 10, 101, 10, (1, 0, 0, 0))]]);
    let (j, sent) = job_with_signals(10, usize::MAX);
    let irq = signals(&[(5, 1), (9, 2)], SIGTERM);
    let rec = run_command(&j, &cmd(), mark(), &params(&src, &sim, &irq)).expect("record");
    assert_eq!(*sent.lock().expect("lock"), [(vec![10, 11], SIGTERM), (vec![10, 11], SIGKILL)]);
    assert_eq!((rec.end.as_str(), rec.signal), ("interrupted", Some(i64::from(SIGKILL))));
}

/// The job (pid 10) is signalled on its fifth look and gone by its 30th; the process under it
/// (pid 11) is listed for `linger` more scans after that. Returns the record.
fn signalled_with_a_child_that_lingers(linger: usize, last: Option<Row>, forward_sigint: bool) -> super::Record {
    struct Lingering {
        ended: std::sync::Arc<std::sync::atomic::AtomicBool>,
        left: Mutex<usize>,
        last: Option<Row>,
    }
    impl Source for Lingering {
        fn scan(&self) -> Result<Vec<Row>, String> {
            let child = row(11, 10, 101, 10, (7, 0, 0, 0));
            if !self.ended.load(std::sync::atomic::Ordering::SeqCst) {
                return Ok(vec![row(10, 1, 100, 10, (1, 0, 0, 0)), child]);
            }
            let mut left = self.left.lock().expect("lock");
            if *left == 0 {
                return Ok(self.last.iter().cloned().collect());
            }
            *left -= 1;
            Ok(vec![Row { ppid: 1, ..child }])
        }
        fn detail(&self, _: &Row) -> Detail {
            Detail::default()
        }
        fn marked(&self, _: i64, _: &Mark) -> Marked {
            Marked::No
        }
    }
    let sim = Sim::new();
    let ended = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let src = Lingering { ended: std::sync::Arc::clone(&ended), left: Mutex::new(linger), last };
    let (j, _) = job_with_signals(10, 30);
    let looks = Cell::new(0);
    let irq = || {
        looks.set(looks.get() + 1);
        // The last look before the job is seen to have exited.
        ended.store(looks.get() >= 30, std::sync::atomic::Ordering::SeqCst);
        Interrupt { count: u32::from(looks.get() >= 5), signal: SIGINT }
    };
    let mut p = params(&src, &sim, &irq);
    p.forward_sigint = forward_sigint;
    run_command(&j, &cmd(), mark(), &p).expect("record")
}

#[test]
fn a_process_the_signal_is_still_ending_is_not_a_survivor() {
    // One that is only a zombie, or whose pid another process has by now, has exited too.
    let mut zombie = row(11, 1, 101, 0, (0, 0, 0, 0));
    zombie.zombie = true;
    let stranger = row(11, 1, 999, 10, (0, 0, 0, 0));
    for last in [None, Some(zombie), Some(stranger)] {
        for passed_on in [true, false] {
            let rec = signalled_with_a_child_that_lingers(4, last.clone(), passed_on);
            assert_eq!((rec.survivors, rec.processes_seen), (0, 2), "{last:?} {passed_on} {rec:?}");
            assert_eq!(rec.cpu_user_ms, Some(1 + 7), "what it used stays counted: {rec:?}");
            assert!(!rec.notes.iter().any(|n| n.contains("still running")), "{:?}", rec.notes);
        }
    }
}

#[test]
fn a_process_that_outlasts_the_signal_is_a_survivor() {
    let rec = signalled_with_a_child_that_lingers(usize::MAX, None, true);
    assert_eq!(rec.survivors, 1, "{rec:?}");
    assert!(rec.samples < 200, "the wait has an end: {rec:?}");
}

/// A job whose child never exits, on a table that takes 40 ms to read. Returns the record and how
/// long the whole run took.
fn slow_table_with_a_child_that_stays(signals: u32) -> (super::Record, Duration) {
    struct Slow<'a>(&'a Sim);
    impl Source for Slow<'_> {
        fn scan(&self) -> Result<Vec<Row>, String> {
            self.0.sleep(Duration::from_millis(40));
            Ok(vec![row(10, 1, 100, 10, (1, 0, 0, 0)), row(11, 10, 101, 10, (7, 0, 0, 0))])
        }
        fn detail(&self, _: &Row) -> Detail {
            Detail::default()
        }
        fn marked(&self, _: i64, _: &Mark) -> Marked {
            Marked::No
        }
    }
    let sim = Sim::new();
    let (j, _) = job_with_signals(10, 5);
    let irq = || Interrupt { count: signals, signal: SIGTERM };
    let from = sim.now();
    let rec = run_command(&j, &cmd(), mark(), &params(&Slow(&sim), &sim, &irq)).expect("record");
    (rec, Duration::try_from(sim.now().duration_since(from)).expect("the clock goes forward"))
}

#[test]
fn slow_scans_do_not_stretch_the_wait_for_signalled_processes_nor_the_numbers() {
    let (plain, without) = slow_table_with_a_child_that_stays(0);
    let (signalled, with) = slow_table_with_a_child_that_stays(1);
    // The last look can start just before the 200 ms are over: 2 ms of sleep and one scan more.
    let waited = with - without;
    assert!((200..=242).contains(&waited.as_millis()), "{waited:?}");
    assert_eq!((plain.survivors, signalled.survivors), (1, 1));
    let numbers = |r: &super::Record| (r.wall_ms, r.cpu_user_ms, r.peak_rss_kib, r.processes_peak, r.processes_seen);
    assert_eq!(numbers(&plain), numbers(&signalled));
}

#[test]
fn a_sigint_is_not_repeated_to_a_job_a_terminal_already_reached() {
    let sim = Sim::new();
    let src = Frames::new(vec![vec![row(10, 1, 100, 10, (1, 0, 0, 0))]]);
    let (j, sent) = job_with_signals(10, 30);
    let irq = signals(&[(5, 1)], SIGINT);
    let mut p = params(&src, &sim, &irq);
    p.forward_sigint = false;
    let rec = run_command(&j, &cmd(), mark(), &p).expect("record");
    assert!(sent.lock().expect("lock").is_empty());
    assert_eq!(rec.end, END_INTERRUPTED, "still recorded as interrupted");
    assert!(rec.notes.iter().any(|n| n.contains("not passed on")), "{:?}", rec.notes);
    assert!(!rec.notes.iter().any(|n| n.contains("was passed on")), "{:?}", rec.notes);
}

#[test]
fn a_job_that_ends_before_any_signal_is_not_interrupted() {
    let sim = Sim::new();
    let src = Frames::new(vec![vec![row(10, 1, 100, 10, (1, 0, 0, 0))]]);
    let rec = run_command(&job(10, 20, None), &cmd(), mark(), &params(&src, &sim, &never)).expect("record");
    assert_eq!((rec.end.as_str(), rec.exit_code), (END_EXITED, Some(0)));
}

#[test]
fn a_failed_first_scan_does_not_cost_the_job_and_reports_nulls() {
    struct Dead;
    impl Source for Dead {
        fn scan(&self) -> Result<Vec<Row>, String> {
            Err("/proc: Permission denied".into())
        }
        fn detail(&self, _: &Row) -> Detail {
            Detail::default()
        }
        fn marked(&self, _: i64, _: &Mark) -> Marked {
            Marked::Unreadable
        }
    }
    let sim = Sim::new();
    let usage = Usage { user_micros: 9_000, system_micros: 1_000, max_rss_kib: 5000 };
    let rec = run_command(&job(10, 4, Some(usage)), &cmd(), mark(), &params(&Dead, &sim, &never)).expect("the job still ran");
    assert_eq!((rec.end.as_str(), rec.exit_code), (END_EXITED, Some(0)));
    assert_eq!((rec.cpu_user_ms, rec.cpu_system_ms, rec.peak_process_rss_kib), (Some(9), Some(1), Some(5000)), "wait4 needs no scan");
    assert_eq!(rec.disk_write_bytes, None);
    assert!(rec.unavailable["disk_write_bytes"].contains("Permission denied"), "{:?}", rec.unavailable);
    assert!(rec.scans_failed >= 1);
}

#[test]
fn the_wall_time_is_the_exit_threads_not_the_loops() {
    let sim = Sim::new();
    let src = Frames::new(vec![vec![row(10, 1, 100, 10, (1, 0, 0, 0))]]);
    let exit = Exit { code: Some(0), signal: None, usage: None, elapsed: Some(Duration::from_millis(7)) };
    let j = OneJob(Mutex::new(Some(Box::new(FakeJob::new(10, 50, exit)))));
    let rec = run_command(&j, &cmd(), mark(), &params(&src, &sim, &never)).expect("record");
    assert_eq!(rec.wall_ms, 7);
    assert_eq!(rec.precision["wall_ms"], Precision::MEASURED);
}

#[test]
fn disk_the_parent_reaped_is_not_counted_twice() {
    // The kernel adds a reaped child's I/O to its parent's counter: at frame 1 the parent reads its
    // own 10_000 plus the child's 11_000.
    let sim = Sim::new();
    let src = Frames::new(vec![
        vec![row(10, 1, 100, 10, (1, 0, 0, 0)), row(11, 10, 101, 10, (1, 0, 0, 0))],
        vec![row(10, 1, 100, 10, (1, 0, 0, 0))],
    ])
    .detail(|r, frame| {
        write_bytes(match (r.pid, frame) {
            (10, 0) => 10_000,
            (10, _) => 21_000,
            _ => 11_000,
        })
    });
    let rec = run_pid(10, Some(Duration::from_millis(25)), &params(&src, &sim, &never)).expect("record");
    assert_eq!(rec.disk_write_bytes, Some(21_000), "not 32_000");
}

#[test]
fn disk_of_a_child_the_parent_did_not_absorb_is_still_counted() {
    let sim = Sim::new();
    let src = Frames::new(vec![
        vec![row(10, 1, 100, 10, (1, 0, 0, 0))],
        vec![row(10, 1, 100, 10, (1, 0, 0, 0)), row(11, 10, 101, 10, (1, 0, 0, 0))],
        vec![row(10, 1, 100, 10, (1, 0, 0, 0))],
    ])
    .detail(|r, _| write_bytes(if r.pid == 10 { 10_000 } else { 11_000 }));
    let rec = run_pid(10, Some(Duration::from_millis(25)), &params(&src, &sim, &never)).expect("record");
    assert_eq!(rec.disk_write_bytes, Some(21_000), "the parent's reading did not grow, so it holds nothing of the child");
}

#[test]
fn a_child_its_parent_did_not_reap_is_noted() {
    // The child used 400ms and is gone, but the parent's reaped-children time stays 0: the parent
    // ignores SIGCHLD, or the child was double-forked.
    let sim = Sim::new();
    let src = Frames::new(vec![
        vec![row(10, 1, 100, 10, (100, 0, 0, 0)), row(11, 10, 101, 10, (400, 0, 0, 0))],
        vec![row(10, 1, 100, 10, (100, 0, 0, 0))],
    ]);
    let usage = Usage { user_micros: 100_000, system_micros: 0, max_rss_kib: 1 };
    let rec = run_command(&job(10, 6, Some(usage)), &cmd(), mark(), &params(&src, &sim, &never)).expect("record");
    assert!(rec.notes.iter().any(|n| n.contains("ignores SIGCHLD")), "{:?}", rec.notes);
}

#[test]
fn a_sample_that_beat_the_reaped_peak_is_marked_sampled() {
    let sim = Sim::new();
    let src = Frames::new(vec![vec![row(10, 1, 100, 9000, (1, 0, 0, 0)), row(20, 1, 110, 50_000, (1, 0, 0, 0))]]);
    let mut m = mark();
    m.value = "y".into();
    let usage = Usage { user_micros: 1000, system_micros: 0, max_rss_kib: 100 };
    let src = src.marks(|pid| if pid == 20 { Marked::Yes } else { Marked::No });
    let rec = run_command(&job(10, 6, Some(usage)), &cmd(), m, &params(&src, &sim, &never)).expect("record");
    assert_eq!(rec.peak_process_rss_kib, Some(50_000));
    assert_eq!(rec.precision["peak_process_rss_kib"], Precision::SAMPLED);
}

#[test]
fn macos_cpu_comes_from_nanoseconds_into_milliseconds() {
    assert_eq!(
        super::macos::cpu_from_ns(1_500_000_000, 250_999_999),
        Cpu { user_ms: 1500, system_ms: 250, child_user_ms: 0, child_system_ms: 0 }
    );
}

#[test]
fn the_macos_source_says_what_it_cannot_see() {
    struct NoRunner;
    impl spectra_base::proc::Runner for NoRunner {
        fn run(&self, c: &Cmd) -> Result<spectra_base::proc::Output, spectra_base::proc::RunError> {
            Err(spectra_base::proc::RunError::Unmatched { cmd: c.display() })
        }
    }
    let rusage = crate::sysinfo::rusage::FixedRusage::default();
    let src = super::MacSource { runner: &NoRunner, rusage: &rusage };
    assert!(src.caveats().iter().any(|c| c.contains("left the job's tree are not seen")));
}

#[test]
fn an_unknown_pid_is_not_found() {
    let sim = Sim::new();
    let src = Frames::new(vec![vec![row(3, 1, 3, 10, (0, 0, 0, 0))]]);
    assert_eq!(run_pid(10, None, &params(&src, &sim, &never)).expect_err("no such pid"), super::Error::NotFound(10));
}

#[test]
fn a_failed_scan_is_counted_not_fatal() {
    struct Flaky(Mutex<usize>);
    impl Source for Flaky {
        fn scan(&self) -> Result<Vec<Row>, String> {
            let mut n = self.0.lock().expect("lock");
            *n += 1;
            if *n == 2 { Err("boom".into()) } else { Ok(vec![row(10, 1, 100, 10, (1, 0, 0, 0))]) }
        }
        fn detail(&self, _: &Row) -> Detail {
            Detail::default()
        }
        fn marked(&self, _: i64, _: &Mark) -> Marked {
            Marked::Unreadable
        }
    }
    let sim = Sim::new();
    let src = Flaky(Mutex::new(0));
    let rec = run_pid(10, Some(Duration::from_millis(30)), &params(&src, &sim, &never)).expect("record");
    assert_eq!(rec.scans_failed, 1);
    assert!(rec.notes.iter().any(|n| n.contains("failed")));
}

#[test]
fn a_cpu_reading_never_goes_back() {
    let sim = Sim::new();
    let src = Frames::new(vec![vec![row(10, 1, 100, 10, (90, 0, 0, 0))], vec![row(10, 1, 100, 10, (40, 0, 0, 0))]]);
    let rec = run_pid(10, Some(Duration::from_millis(25)), &params(&src, &sim, &never)).expect("record");
    assert_eq!(rec.cpu_user_ms, Some(90));
}

#[test]
fn the_record_serialises_unreadable_fields_as_null() {
    let rec = super::Record { mode: "pid".into(), ..super::Record::default() };
    let json = String::from_utf8(spectra_base::gojson::to_vec(&rec).expect("json")).expect("utf8");
    assert!(json.contains("\"peak_rss_kib\":null"), "{json}");
    assert!(json.contains("\"disk_write_bytes\":null"), "{json}");
    assert!(!json.contains("\"signal\""), "{json}");
}

#[test]
fn proc_stat_is_parsed_from_the_last_parenthesis() {
    let line =
        "4242 (a (weird) name) S 1 4242 4242 0 -1 4194560 100 200 0 0 150 30 70 20 20 0 3 0 123456 1000000 2500 18446744073709551615";
    let r = parse_stat(4242, line, 4096).expect("row");
    assert_eq!((r.ppid, r.start, r.zombie, r.rss_kib), (1, 123_456, false, 10_000));
    assert_eq!(r.command, "a (weird) name");
    assert_eq!(r.cpu, Some(Cpu { user_ms: 1500, system_ms: 300, child_user_ms: 700, child_system_ms: 200 }));
    let z = parse_stat(1, "1 (x) Z 0 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 5 0 0 0", 4096).expect("row");
    assert!(z.zombie);
    assert!(parse_stat(1, "1 (x) S 0", 4096).is_none());
}

#[test]
fn proc_status_and_io_lines_are_read() {
    let status = "Name:\tx\nVmPeak:\t 9000 kB\nVmHWM:\t  4321 kB\nVmRSS:\t  4000 kB\n";
    assert_eq!(status_kib(status, "VmHWM:"), Some(4321));
    assert_eq!(status_kib("Name:\tkthreadd\n", "VmHWM:"), None);
    assert_eq!(io_write_bytes("rchar: 1\nwrite_bytes: 8192\ncancelled_write_bytes: 0\n"), Some(8192));
    assert_eq!(io_write_bytes("rchar: 1\n"), None);
}

#[test]
fn the_linux_source_scans_proc_and_reads_details() {
    let fs = MapFs::new([
        ("/proc/10/stat", "10 (job) S 1 10 10 0 -1 0 0 0 0 0 100 50 0 0 20 0 1 0 700 0 256 0"),
        ("/proc/10/status", "VmHWM:\t 2048 kB\n"),
        ("/proc/10/io", "write_bytes: 512\n"),
        ("/proc/10/environ", "A=b\0SPECTRA_MEASURE=x\0"),
        ("/proc/11/stat", "11 (other) S 1 11 11 0 -1 0 0 0 0 0 1 1 0 0 20 0 1 0 800 0 10 0"),
        ("/proc/11/environ", "A=b\0"),
        ("/proc/self/stat", "garbage"),
        ("/proc/uptime", "1 1"),
    ]);
    let src = super::LinuxSource { fs: &fs, page_size: 4096 };
    let rows = src.scan().expect("scan");
    assert_eq!(rows.iter().map(|r| r.pid).collect::<Vec<_>>(), [10, 11]);
    let d = src.detail(&rows[0]);
    assert_eq!((d.peak_rss_kib, d.write_bytes), (Some(2048), Some(Ok(512))));
    let missing = src.detail(&rows[1]);
    assert!(matches!(missing.write_bytes, Some(Err(e)) if e.contains("/proc/11/io")));
    assert_eq!((src.marked(10, &mark()), src.marked(11, &mark()), src.marked(99, &mark())), (Marked::Yes, Marked::No, Marked::Unreadable));
}

#[test]
fn ps_output_is_parsed_on_macos() {
    let text = "    1     0 Ss      9000 Sat Dec 20 10:00:00 2026 /sbin/launchd\n 4242  4000 Z          0 Sat Dec 20 10:05:09 2026 (job)\n  bad line\n";
    let rows = super::macos::parse_ps(text);
    assert_eq!(rows.len(), 2);
    assert_eq!((rows[0].pid, rows[0].ppid, rows[0].rss_kib, rows[0].zombie), (1, 0, 9000, false));
    assert_eq!(rows[0].command, "/sbin/launchd");
    assert!(rows[1].zombie);
    assert_eq!(rows[1].start - rows[0].start, 309);
}

#[test]
fn a_child_reaped_between_the_table_and_the_parents_io_is_not_counted_twice() {
    // The old order: the table lists the child alive, then the parent's `io` is read and already
    // holds the child's 40 000 (it was reaped in between), and the child's own `io` is gone. At the
    // next scan the child is gone and the parent still reads 40 000.
    let sim = Sim::new();
    let mut src = Frames::new(vec![
        vec![row(10, 1, 100, 10, (1, 0, 0, 0)), row(11, 10, 101, 10, (1, 0, 0, 0))],
        vec![row(10, 1, 100, 10, (1, 0, 0, 0)), row(11, 10, 101, 10, (1, 0, 0, 0))],
        vec![row(10, 1, 100, 10, (1, 0, 0, 0))],
    ])
    .detail(|r, frame| match (r.pid, frame) {
        (10, 0) => write_bytes(0),
        (10, _) => write_bytes(40_000),
        (_, 0) => write_bytes(40_000),
        _ => Detail { write_bytes: Some(Err("gone".into())), ..Detail::default() },
    });
    src.early_reads = false;
    let rec = run_pid(10, Some(Duration::from_millis(35)), &params(&src, &sim, &never)).expect("record");
    assert_eq!(rec.disk_write_bytes, Some(40_000));
}

#[test]
fn with_the_known_processes_read_first_the_reading_before_the_child_went_is_the_baseline() {
    // Linux's order: the parent's reading of the scan that last listed the child was taken before
    // the table, so it cannot hold the child; the next reading, after the reap, does.
    let sim = Sim::new();
    let src = Frames::new(vec![
        vec![row(10, 1, 100, 10, (1, 0, 0, 0))],
        vec![row(10, 1, 100, 10, (1, 0, 0, 0)), row(11, 10, 101, 10, (1, 0, 0, 0))],
        vec![row(10, 1, 100, 10, (1, 0, 0, 0))],
    ])
    .detail(|r, frame| match (r.pid, frame) {
        (10, 0 | 1) => write_bytes(10_000),
        (10, _) => write_bytes(21_000),
        _ => write_bytes(11_000),
    });
    let rec = run_pid(10, Some(Duration::from_millis(35)), &params(&src, &sim, &never)).expect("record");
    assert_eq!(rec.disk_write_bytes, Some(21_000), "not 32 000");
}

#[test]
fn a_process_caught_in_execve_is_looked_at_again_after_the_job_ends() {
    // The first looks at the sleeper read an empty environment (it is mid-exec): not a rejection.
    struct Exec(std::sync::atomic::AtomicUsize);
    impl Source for Exec {
        fn scan(&self) -> Result<Vec<Row>, String> {
            Ok(vec![row(10, 1, 100, 10, (0, 0, 0, 0)), row(20, 1, 110, 10, (1, 0, 0, 0))])
        }
        fn detail(&self, _: &Row) -> Detail {
            Detail::default()
        }
        fn marked(&self, pid: i64, _: &Mark) -> Marked {
            if pid != 20 {
                return Marked::No;
            }
            if self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= 3 { Marked::Yes } else { Marked::NotYet }
        }
    }
    let sim = Sim::new();
    let src = Exec(0.into());
    let rec = run_command(&job(10, 0, None), &cmd(), mark(), &params(&src, &sim, &never)).expect("record");
    assert_eq!(rec.survivors, 1, "{rec:?}");
}

#[test]
fn an_empty_environment_is_unknown_unless_it_is_a_kernel_thread() {
    let fs = MapFs::new([
        ("/proc/30/environ", ""),
        ("/proc/30/stat", "30 (sh) S 1 30 30 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 500 0 10 0"),
        ("/proc/31/environ", ""),
        ("/proc/31/stat", "31 (kworker/0:1) S 2 0 0 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 500 0 0 0"),
    ]);
    let src = super::LinuxSource { fs: &fs, page_size: 4096 };
    assert_eq!(src.marked(30, &mark()), Marked::NotYet);
    assert_eq!(src.marked(31, &mark()), Marked::No);
    assert_eq!(src.marked(32, &mark()), Marked::Unreadable, "no environ: another user's, or gone");
}

#[test]
fn an_environment_cut_short_cannot_say_no() {
    // A process being exec'd shows part of its environment: no NUL at the end.
    let fs = MapFs::new([
        ("/proc/40/environ", "A=b\0SPECTRA_MEASURE=x\0LONG=val"),
        ("/proc/41/environ", "A=b\0LONG=val"),
        ("/proc/42/environ", "A=b\0LONG=val\0"),
    ]);
    let src = super::LinuxSource { fs: &fs, page_size: 4096 };
    assert_eq!(src.marked(40, &mark()), Marked::Yes, "the mark was in the part that was read");
    assert_eq!(src.marked(41, &mark()), Marked::NotYet, "cut short, so it is not known");
    assert_eq!(src.marked(42, &mark()), Marked::No, "a whole environment without it");
}

/// The job (10) and its child (11), which outlives it by a few scans, and pid 20, a process that
/// started during the job and is not in its tree.
fn outliving_child() -> Vec<Vec<Row>> {
    let stranger = row(20, 1, 110, 10, (1, 0, 0, 0));
    vec![
        vec![row(10, 1, 100, 10, (0, 0, 0, 0)), row(11, 10, 101, 10, (5, 0, 0, 0)), stranger.clone()],
        // the job has ended: 11 is reparented and still running
        vec![row(11, 1, 101, 10, (6, 0, 0, 0)), stranger.clone()],
        // later it uses more, then it is gone
        vec![row(11, 1, 101, 10, (900, 0, 0, 0)), stranger.clone()],
        vec![stranger],
    ]
}

/// `/proc` with the job (10), its child (11) and a process (20) that started during the job,
/// with `environ` for 20 when given.
fn proc_with_stranger(environ: Option<&'static str>) -> MapFs {
    let mut files = vec![
        ("/proc/10/stat", "10 (job) S 1 10 10 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 100 0 10 0"),
        ("/proc/11/stat", "11 (child) S 10 10 10 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 101 0 10 0"),
        ("/proc/20/stat", "20 (stranger) S 1 20 20 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 110 0 10 0"),
    ];
    files.extend(environ.map(|e| ("/proc/20/environ", e)));
    MapFs::new(files)
}

#[test]
fn a_mark_no_source_can_read_costs_no_extra_look_and_keeps_the_survivor() {
    // macOS answers every process this way.
    let sim = Sim::new();
    let src = Frames::new(outliving_child()).marks(|_| Marked::Unreadable);
    let rec = run_command(&job(10, 0, None), &cmd(), mark(), &params(&src, &sim, &never)).expect("record");
    assert_eq!((rec.samples, rec.survivors), (2, 1), "{rec:?}");
    assert!(!rec.notes.iter().any(|n| n.contains("could not be told")), "{:?}", rec.notes);
}

#[test]
fn another_users_process_on_linux_costs_no_extra_look() {
    // Its `environ` cannot be opened (EACCES); here it is absent, which reads the same.
    let fs = proc_with_stranger(None);
    let src = super::LinuxSource { fs: &fs, page_size: 4096 };
    let sim = Sim::new();
    let rec = run_command(&job(10, 0, None), &cmd(), mark(), &params(&src, &sim, &never)).expect("record");
    assert_eq!((rec.samples, rec.survivors), (2, 1), "{rec:?}");
}

#[test]
fn a_mark_told_late_adds_a_survivor_and_keeps_the_earlier_one() {
    let sim = Sim::new();
    let asked = std::sync::atomic::AtomicUsize::new(0);
    let usage = Usage { user_micros: 1_000, system_micros: 0, max_rss_kib: 10 };
    let src = Frames::new(outliving_child()).marks(move |pid| {
        if pid != 20 {
            return Marked::No;
        }
        // Not yet at the first scan, at the one after the job ended and at the first look again.
        if asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 3 { Marked::NotYet } else { Marked::Yes }
    });
    let rec = run_command(&job(10, 0, Some(usage)), &cmd(), mark(), &params(&src, &sim, &never)).expect("record");
    assert_eq!((rec.samples, rec.survivors), (4, 2), "11 was alive after the job, and 20 is the job's: {rec:?}");
    assert_eq!(rec.processes_seen, 3);
    // wait4's 1 ms, 11's 6 ms as the scan after the job saw it (not its later 900), and 20's 1 ms.
    assert_eq!(rec.cpu_user_ms, Some(1 + 6 + 1), "{rec:?}");
    assert!(!rec.notes.iter().any(|n| n.contains("could not be told")), "{:?}", rec.notes);
}

#[test]
fn a_mark_never_told_is_looked_at_twenty_more_times_and_noted() {
    // A process started with `env -i`: its environment reads empty for good.
    let fs = proc_with_stranger(Some(""));
    let src = super::LinuxSource { fs: &fs, page_size: 4096 };
    let sim = Sim::new();
    let rec = run_command(&job(10, 0, None), &cmd(), mark(), &params(&src, &sim, &never)).expect("record");
    assert_eq!((rec.samples, rec.survivors), (22, 1), "{rec:?}");
    assert!(
        rec.notes.iter().any(
            |n| n.starts_with("1 process(es) that started during the job could not be told") && n.contains("20 more looks, 2 ms apart")
        ),
        "{:?}",
        rec.notes
    );
}

#[test]
fn a_candidate_that_exits_before_its_mark_is_told_is_noted() {
    let sim = Sim::new();
    let src = Frames::new(vec![
        vec![row(10, 1, 100, 10, (0, 0, 0, 0)), row(20, 1, 110, 10, (1, 0, 0, 0))],
        vec![row(30, 1, 120, 10, (0, 0, 0, 0))],
    ])
    .marks(|pid| if pid == 20 { Marked::NotYet } else { Marked::No });
    let rec = run_command(&job(10, 0, None), &cmd(), mark(), &params(&src, &sim, &never)).expect("record");
    assert_eq!(rec.samples, 2, "nothing left to ask after the job: {rec:?}");
    assert!(rec.notes.iter().any(|n| n.starts_with("1 process(es)")), "{:?}", rec.notes);
}

/// `/proc` as a series of steps: listing it moves on to the next one (the last stays), and every
/// file is read from the step the last listing showed.
struct ProcSteps {
    steps: Vec<MapFs>,
    listed: Mutex<usize>,
}

impl ProcSteps {
    fn now(&self) -> &MapFs {
        let listed = *self.listed.lock().expect("lock");
        &self.steps[listed.saturating_sub(1).min(self.steps.len() - 1)]
    }
}

impl spectra_base::fs::Fs for ProcSteps {
    fn read(&self, path: &std::path::Path) -> std::io::Result<Vec<u8>> {
        self.now().read(path)
    }
    fn read_dir(&self, path: &std::path::Path) -> std::io::Result<Vec<spectra_base::fs::DirEntry>> {
        *self.listed.lock().expect("lock") += 1;
        self.now().read_dir(path)
    }
    fn metadata(&self, path: &std::path::Path) -> std::io::Result<spectra_base::fs::FileInfo> {
        self.now().metadata(path)
    }
    fn symlink_metadata(&self, path: &std::path::Path) -> std::io::Result<spectra_base::fs::FileInfo> {
        self.now().symlink_metadata(path)
    }
    fn read_link(&self, path: &std::path::Path) -> std::io::Result<std::path::PathBuf> {
        self.now().read_link(path)
    }
}

/// What spectra itself peaks at in these tests.
const OWN_KIB: u64 = 80_000;

/// `PF_FORKNOEXEC` alone, and no flag.
const HELD: u32 = 0x40;
const EXECED: u32 = 0;

/// A process as `/proc` shows it: pid, parent, flags, resident KiB in `stat`, `VmHWM` in `status`.
type Shown = (i64, i64, u32, u64, u64);

/// One step of `/proc`: `procs`, and spectra's own `status` when it can be read.
fn proc_step(procs: &[Shown], own_kib: Option<u64>) -> MapFs {
    let mut files: Vec<(String, String)> = Vec::new();
    for (pid, ppid, flags, rss, hwm) in procs {
        let pages = rss / 4;
        files.push((
            format!("/proc/{pid}/stat"),
            format!("{pid} (p{pid}) S {ppid} 10 10 0 -1 {flags} 0 0 0 0 0 0 0 0 20 0 1 0 {} 0 {pages} 0", 90 + pid),
        ));
        files.push((format!("/proc/{pid}/status"), format!("VmHWM:\t{hwm} kB\n")));
        files.push((format!("/proc/{pid}/io"), "write_bytes: 0\n".into()));
    }
    files.extend(own_kib.map(|k| ("/proc/self/status".to_string(), format!("Name:\tspectra\nVmHWM:\t{k} kB\n"))));
    MapFs::new(files.iter().map(|(p, c)| (p.as_str(), c.as_str())))
}

/// Measures a job (pid 10) that `/proc` shows as `steps`, one per scan, and for which the kernel's
/// total at the exit is `total_kib`.
fn measured_on_linux(steps: Vec<MapFs>, total_kib: u64) -> super::Record {
    let sim = Sim::new();
    let polls = (steps.len() - 1) * 5;
    let fs = ProcSteps { steps, listed: Mutex::new(0) };
    let src = super::LinuxSource { fs: &fs, page_size: 4096 };
    let usage = Usage { user_micros: 1_000, system_micros: 0, max_rss_kib: total_kib };
    run_command(&job(10, polls, Some(usage)), &cmd(), mark(), &params(&src, &sim, &never)).expect("record")
}

fn peaks(r: &super::Record) -> (Option<i64>, Option<i64>) {
    (r.peak_process_rss_kib, r.peak_rss_kib)
}

#[test]
fn a_job_only_seen_before_its_exec_is_not_charged_with_spectras_memory() {
    // The child still runs in spectra's memory, and the kernel's total keeps that over the exec.
    let held = proc_step(&[(10, 1, HELD, OWN_KIB, OWN_KIB)], Some(OWN_KIB));
    let rec = measured_on_linux(vec![held], OWN_KIB);
    assert_eq!(peaks(&rec), (None, None), "{rec:?}");
    for field in ["peak_process_rss_kib", "peak_rss_kib"] {
        let why = &rec.unavailable[field];
        assert!(why.contains("spectra's own") && why.contains("80000 KiB"), "{why}");
        assert!(!rec.precision.contains_key(field), "{rec:?}");
    }
    assert_eq!(rec.precision["cpu_user_ms"], Precision::REAPED, "the CPU time is the job's own");
}

#[test]
fn a_job_seen_after_its_exec_has_its_own_peak_not_spectras() {
    // The second scan reads the known processes' `status` before the table, when the child is still
    // held, so that reading is spectra's although the table then shows the exec.
    let held = proc_step(&[(10, 1, HELD, OWN_KIB, OWN_KIB)], Some(OWN_KIB));
    let running = proc_step(&[(10, 1, EXECED, 1000, 1200)], Some(OWN_KIB));
    let rec = measured_on_linux(vec![held, running], OWN_KIB);
    assert_eq!(peaks(&rec), (Some(1200), Some(1200)), "{rec:?}");
    assert_eq!(rec.precision["peak_process_rss_kib"], Precision::SAMPLED);
    assert!(rec.notes.iter().any(|n| n.contains("peak_process_rss_kib") && n.contains("80000 KiB")), "{:?}", rec.notes);
}

#[test]
fn a_row_that_mixes_the_memory_before_the_exec_with_the_flags_after_it_does_not_count() {
    // The kernel takes the memory first and the flags later, for one line of `stat`.
    let torn = proc_step(&[(10, 1, EXECED, OWN_KIB, 1200)], Some(OWN_KIB));
    let running = proc_step(&[(10, 1, EXECED, 1000, 1200)], Some(OWN_KIB));
    let rec = measured_on_linux(vec![torn, running], OWN_KIB);
    assert_eq!(peaks(&rec), (Some(1200), Some(1200)), "{rec:?}");
}

#[test]
fn the_kernels_total_is_the_jobs_only_when_it_is_clearly_above_spectras_own_peak() {
    let running = |own| vec![proc_step(&[(10, 1, EXECED, 1000, 1200)], own)];
    for (total, own, want, precision) in [
        (OWN_KIB + 1025, Some(OWN_KIB), 81_025, Precision::REAPED),
        (OWN_KIB + 1024, Some(OWN_KIB), 1200, Precision::SAMPLED),
        (OWN_KIB, Some(OWN_KIB), 1200, Precision::SAMPLED),
        (1100, Some(OWN_KIB), 1200, Precision::SAMPLED),
        // Without spectra's own peak nothing says whose the total is.
        (500_000, None, 1200, Precision::SAMPLED),
    ] {
        let rec = measured_on_linux(running(own), total);
        assert_eq!(peaks(&rec), (Some(want), Some(want)), "{total} {own:?}: {rec:?}");
        assert_eq!(rec.precision["peak_process_rss_kib"], precision, "{total} {own:?}");
        let noted = rec.notes.iter().any(|n| n.starts_with("peak_process_rss_kib"));
        assert_eq!(noted, precision == Precision::SAMPLED, "{total} {own:?}: {:?}", rec.notes);
    }
}

#[test]
fn spectras_own_peak_is_the_one_after_the_job_not_the_one_it_had_when_it_started_it() {
    // It grew between the reading a caller could take first and the start of the job.
    let step = |own| proc_step(&[(10, 1, EXECED, 1000, 1200)], Some(own));
    let rec = measured_on_linux(vec![step(10_000), step(OWN_KIB)], OWN_KIB);
    assert_eq!(peaks(&rec), (Some(1200), Some(1200)), "{rec:?}");
    assert_eq!(rec.precision["peak_process_rss_kib"], Precision::SAMPLED);
}

#[test]
fn a_sample_a_little_above_the_kernels_total_is_the_same_reading_on_linux() {
    // `VmHWM` adds up the per-CPU parts of the count and `ru_maxrss` does not.
    for (hwm, precision) in [(201_024, Precision::REAPED), (201_025, Precision::SAMPLED)] {
        let rec = measured_on_linux(vec![proc_step(&[(10, 1, EXECED, 1000, hwm)], Some(OWN_KIB))], 200_000);
        assert_eq!(rec.peak_process_rss_kib, i64::try_from(hwm).ok());
        assert_eq!(rec.precision["peak_process_rss_kib"], precision, "{hwm}");
    }
    // Elsewhere any sample above the total is a process the total does not have.
    let sim = Sim::new();
    let src = Frames::new(vec![vec![row(10, 1, 100, 1001, (0, 0, 0, 0))]]);
    let usage = Usage { user_micros: 0, system_micros: 0, max_rss_kib: 1000 };
    let rec = run_command(&job(10, 0, Some(usage)), &cmd(), mark(), &params(&src, &sim, &never)).expect("record");
    assert_eq!((rec.peak_process_rss_kib, rec.precision["peak_process_rss_kib"].as_str()), (Some(1001), Precision::SAMPLED));
}

#[test]
fn a_fork_inside_the_job_and_a_followed_fork_count_with_the_memory_they_hold() {
    // A child the job forked and that never execs holds the job's memory, not spectra's.
    let step = || proc_step(&[(10, 1, EXECED, 1000, 1200), (11, 10, HELD, 3000, 3000)], Some(OWN_KIB));
    let rec = measured_on_linux(vec![step(), step()], OWN_KIB);
    // The first scan that shows the job after its exec counts it by its `VmHWM` at most.
    assert_eq!(peaks(&rec), (Some(3000), Some(4000)), "{rec:?}");

    let sim = Sim::new();
    let fs = proc_step(&[(10, 1, HELD, 5000, 5100)], Some(OWN_KIB));
    let src = super::LinuxSource { fs: &fs, page_size: 4096 };
    let rec = run_pid(10, Some(Duration::from_millis(10)), &params(&src, &sim, &never)).expect("record");
    assert_eq!(peaks(&rec), (Some(5100), Some(5100)), "{rec:?}");
}

#[test]
fn setting_the_clock_changes_neither_the_samples_nor_the_time() {
    let table = || Frames::new(vec![vec![row(10, 1, 100, 10, (0, 0, 0, 0))]]);
    let measure = |hours: i64| {
        let sims = [Sim::new(), Sim::new()];
        for sim in &sims {
            sim.0.step_in_next_advance(jiff::SignedDuration::from_hours(hours));
        }
        let (a, b) = (table(), table());
        let followed = run_pid(10, Some(Duration::from_millis(50)), &params(&a, &sims[0], &never)).expect("record");
        let run = run_command(&job(10, 12, None), &cmd(), mark(), &params(&b, &sims[1], &never)).expect("record");
        [&followed, &run].map(|r| (r.end.clone(), r.samples, r.wall_ms))
    };
    let undisturbed = measure(0);
    assert!(undisturbed.iter().all(|(_, samples, _)| *samples > 3), "{undisturbed:?}");
    assert_eq!(measure(-1), undisturbed);
    assert_eq!(measure(1), undisturbed);
}

/// Runs a job (10) that used nothing itself over `frames`, one per scan: the first while it runs,
/// the second after its exit and any more for the looks after that. `marks` answers for a pid and
/// the number of the scan that asks.
fn after_the_job(
    frames: Vec<Vec<Row>>,
    marks: impl Fn(i64, usize) -> Marked + Send + Sync + 'static,
    disk: impl Fn(i64, usize) -> u64 + Send + Sync + 'static,
) -> super::Record {
    struct ByScan<F>(Frames, F);
    impl<F: Fn(i64, usize) -> Marked + Send + Sync> Source for ByScan<F> {
        fn scan(&self) -> Result<Vec<Row>, String> {
            self.0.scan()
        }
        fn scan_with(&self, known: &[Row]) -> Result<super::Scan, String> {
            self.0.scan_with(known)
        }
        fn detail(&self, row: &Row) -> Detail {
            Source::detail(&self.0, row)
        }
        fn semantics(&self) -> super::Semantics {
            self.0.sem
        }
        fn marked(&self, pid: i64, _: &Mark) -> Marked {
            (self.1)(pid, *self.0.n.lock().expect("lock") - 1)
        }
    }
    let sim = Sim::new();
    let src = ByScan(Frames::new(frames).detail(move |r, frame| write_bytes(disk(r.pid, frame))), marks);
    let usage = Usage { user_micros: 0, system_micros: 0, max_rss_kib: 10 };
    run_command(&job(10, 0, Some(usage)), &cmd(), mark(), &params(&src, &sim, &never)).expect("record")
}

fn root() -> Row {
    row(10, 1, 100, 10, (0, 0, 0, 0))
}

#[test]
fn a_parent_told_after_its_child_does_not_count_the_child_again() {
    // 20 left the tree and 21 is its child. 20 is told at `told`, and has reaped 21 by the second scan.
    let child = row(21, 20, 111, 10, (500, 0, 0, 0));
    let parent = |reaped| row(20, 1, 110, 10, (1, 0, reaped, 0));
    let disk = |pid, frame| match (pid, frame) {
        (20, 0) => 10_000,
        (20, _) => 21_000,
        (21, _) => 11_000,
        _ => 0,
    };
    let told_at = |told: usize| move |pid, scan| if pid == 20 && scan < told { Marked::NotYet } else { Marked::Yes };
    // Told at the scan after the job, at an extra look, or at once but listed after its child.
    for told in [1, 2, 0] {
        let rec = after_the_job(vec![vec![root(), child.clone(), parent(0)], vec![parent(500)]], told_at(told), disk);
        assert_eq!(rec.cpu_user_ms, Some(501), "told at {told}: {rec:?}");
        assert_eq!(rec.disk_write_bytes, Some(21_000), "told at {told}: {rec:?}");
        assert_eq!((rec.processes_seen, rec.survivors), (3, 1), "told at {told}: {rec:?}");
    }
    // Reaped between the scan after the job, which saw it alive, and the look that tells its parent.
    let frames = vec![vec![root(), child.clone(), parent(0)], vec![child.clone(), parent(0)], vec![parent(500)]];
    let rec = after_the_job(frames, told_at(2), move |pid, frame| disk(pid, frame / 2));
    assert_eq!((rec.cpu_user_ms, rec.disk_write_bytes), (Some(501), Some(21_000)), "{rec:?}");
    assert_eq!(rec.survivors, 2, "a look takes no survivor away: {rec:?}");
}

#[test]
fn a_child_whose_parent_is_never_told_still_counts() {
    // The parent writes over its environment area; its child inherited the mark.
    let table = vec![root(), row(20, 1, 110, 10, (7, 0, 0, 0)), row(21, 20, 111, 10, (500, 0, 0, 0))];
    let rec =
        after_the_job(vec![table.clone(), table[1..].to_vec()], |pid, _| if pid == 21 { Marked::Yes } else { Marked::NotYet }, |_, _| 0);
    assert_eq!((rec.cpu_user_ms, rec.survivors), (Some(500), 1), "{rec:?}");
}

#[test]
fn a_later_process_with_the_parents_pid_is_not_its_parent() {
    // 20 exits untold with 21 still its child at that scan; pid 20 is then another process.
    let child = row(21, 20, 111, 10, (500, 0, 0, 0));
    let frames = vec![vec![root(), row(20, 1, 110, 10, (1, 0, 0, 0)), child], vec![row(20, 1, 300, 10, (1, 0, 600, 0))]];
    let rec = after_the_job(frames, |pid, scan| if pid == 20 && scan == 0 { Marked::NotYet } else { Marked::Yes }, |_, _| 0);
    assert_eq!(rec.cpu_user_ms, Some(500 + 601), "{rec:?}");
}

#[test]
fn a_child_that_a_process_outside_the_roots_tree_did_not_reap_counts_once() {
    let parent = row(20, 1, 110, 10, (1, 0, 0, 0));
    let frames = vec![vec![root(), parent.clone(), row(21, 20, 111, 10, (500, 0, 0, 0))], vec![parent.clone()], vec![parent]];
    let sim = Sim::new();
    let src = Frames::new(frames).marks(|pid| if pid == 20 { Marked::Yes } else { Marked::No });
    let usage = Usage { user_micros: 0, system_micros: 0, max_rss_kib: 10 };
    let rec = run_command(&job(10, 12, Some(usage)), &cmd(), mark(), &params(&src, &sim, &never)).expect("record");
    assert_eq!(rec.cpu_user_ms, Some(501), "{rec:?}");
    assert!(rec.notes.iter().any(|n| n.contains("ignores SIGCHLD")), "{:?}", rec.notes);
}

#[test]
fn a_child_and_its_own_child_gone_between_two_scans_count_once() {
    let sim = Sim::new();
    let src = Frames::new(vec![
        vec![root(), row(11, 10, 101, 10, (1, 0, 0, 0)), row(12, 11, 102, 10, (500, 0, 0, 0))],
        vec![row(10, 1, 100, 10, (0, 0, 501, 0))],
    ]);
    let rec = run_pid(10, Some(Duration::from_millis(25)), &params(&src, &sim, &never)).expect("record");
    assert_eq!(rec.cpu_user_ms, Some(501), "{rec:?}");
}

/// Pid 20, told only at the first look after the job's exit, with a child (21) and its child (22).
fn found_late() -> super::Record {
    let late = vec![row(20, 1, 110, 10, (1, 0, 0, 0)), row(21, 20, 111, 10, (20, 0, 0, 0)), row(22, 21, 112, 10, (300, 0, 0, 0))];
    let mut first = late.clone();
    first.push(root());
    after_the_job(
        vec![first, late],
        |pid, scan| match pid {
            20 if scan >= 2 => Marked::Yes,
            20 => Marked::NotYet,
            _ => Marked::No,
        },
        |_, _| 1000,
    )
}

#[test]
fn what_is_beneath_a_process_found_late_is_added_too() {
    let rec = found_late();
    assert_eq!((rec.samples, rec.processes_seen, rec.survivors), (3, 4, 3), "{rec:?}");
    assert_eq!((rec.cpu_user_ms, rec.disk_write_bytes), (Some(321), Some(4000)), "{rec:?}");
}

#[test]
fn the_most_processes_at_once_has_those_found_late() {
    assert_eq!(found_late().processes_peak, 3, "20, 21 and 22 at the look that told 20");
    // A survivor that is gone by that look was not alive at the same time.
    let (survivor, late) = (row(11, 1, 101, 10, (0, 0, 0, 0)), row(20, 1, 110, 10, (0, 0, 0, 0)));
    for (still_there, peak) in [(true, 3), (false, 2)] {
        let two = row(12, 1, 102, 10, (0, 0, 0, 0));
        let before = vec![survivor.clone(), two.clone(), late.clone()];
        let look = if still_there { before.clone() } else { vec![two, late.clone()] };
        let told = |pid, scan| if pid == 20 && scan < 2 { Marked::NotYet } else { Marked::Yes };
        let rec = after_the_job(vec![vec![root(), late.clone()], before, look], told, |_, _| 0);
        assert_eq!((rec.processes_peak, rec.survivors), (peak, 3), "{rec:?}");
    }
}

#[test]
fn a_look_after_the_job_asks_only_what_could_not_be_told() {
    // 21 was told not to be the job's, 22's mark cannot be read and 23 starts after the job's exit.
    let asked = std::sync::Arc::new(Mutex::new(Vec::new()));
    let log = std::sync::Arc::clone(&asked);
    let others = |pids: std::ops::RangeInclusive<i64>| pids.map(|pid| row(pid, 1, 90 + pid as u64, 10, (1, 0, 0, 0))).collect::<Vec<_>>();
    let mut first = others(20..=22);
    first.push(root());
    let marks = move |pid, scan| {
        if scan >= 2 {
            log.lock().expect("lock").push(pid);
        }
        match pid {
            20 => Marked::NotYet,
            22 => Marked::Unreadable,
            _ => Marked::No,
        }
    };
    let rec = after_the_job(vec![first, others(20..=22), others(20..=23)], marks, |_, _| 0);
    assert_eq!(rec.samples, 22, "{rec:?}");
    assert_eq!(*asked.lock().expect("lock"), [20; 20]);
}

/// A job with a process that is never told. `at_exit` signals have arrived when the job is seen to
/// have exited, and one more at the third look after that.
fn signalled_during_the_looks(at_exit: u32) -> super::Record {
    let sim = Sim::new();
    let late = row(20, 1, 110, 10, (1, 0, 0, 0));
    let src = Frames::new(vec![vec![root(), late.clone()], vec![late]]).marks(|_| Marked::NotYet);
    // One question while the job runs, then one before each look.
    let asked = Cell::new(0);
    let irq = || {
        asked.set(asked.get() + 1);
        Interrupt { count: at_exit + u32::from(asked.get() >= 4), signal: SIGTERM }
    };
    run_command(&job(10, 1, None), &cmd(), mark(), &params(&src, &sim, &irq)).expect("record")
}

#[test]
fn a_signal_ends_the_looks_after_the_job() {
    for (at_exit, end) in [(0, END_EXITED), (1, END_INTERRUPTED)] {
        let rec = signalled_during_the_looks(at_exit);
        // While it ran, after its exit, and the two looks before the signal.
        assert_eq!((rec.samples, rec.end.as_str()), (4, end), "{rec:?}");
        assert!(rec.notes.iter().any(|n| n.contains("a signal ended the looks") && !n.contains("20 more looks")), "{:?}", rec.notes);
    }
}

#[test]
fn the_survivors_note_says_when_they_were_seen() {
    let noted = |rec: super::Record| rec.notes.into_iter().find(|n| n.contains("still running")).expect("a note");
    assert!(noted(found_late()).ends_with("at the scan after the job's exit, or were found later by their mark"));
    assert!(noted(signalled_with_a_child_that_lingers(usize::MAX, None, true)).ends_with("at the last look after the job's exit"));
    let sim = Sim::new();
    let src = Frames::new(vec![vec![root(), row(11, 10, 101, 10, (0, 0, 0, 0))]]);
    let rec = run_pid(10, Some(Duration::from_millis(10)), &params(&src, &sim, &never)).expect("record");
    assert!(noted(rec).ends_with("at the last scan"));
}
