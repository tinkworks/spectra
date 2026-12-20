//! The two ways to measure a job, and how a finished tree becomes a [`Record`].

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use spectra_base::clock::{Clock, Sleeper};
use spectra_base::job::{Exit, Spawner, Usage};
use spectra_base::proc::Cmd;

use super::record::{END_EXITED, END_GONE, END_INTERRUPTED, END_TIMEOUT, MODE_COMMAND, MODE_PID, Precision, Record};
use super::tracker::{RootState, Tracker};
use super::{EXIT_POLL, Mark, Source};

/// How long a command that Ctrl-C was sent to gets to exit before measuring stops without it.
const INTERRUPT_GRACE: Duration = Duration::from_secs(1);

/// What a measurement runs against.
pub struct Params<'a> {
    pub source: &'a dyn Source,
    pub clock: &'a dyn Clock,
    pub sleeper: &'a dyn Sleeper,
    pub interval: Duration,
    /// Whether Ctrl-C (or a cancelled call) asks to stop.
    pub cancelled: &'a dyn Fn() -> bool,
}

/// Why there is no record.
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// The job did not start.
    Spawn(String),
    /// The pid is not in the process table.
    NotFound(i64),
    /// The first scan of the process table failed, so nothing can be measured.
    Scan(String),
    /// Waiting for the job failed.
    Wait(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Spawn(e) | Error::Wait(e) => f.write_str(e),
            Error::NotFound(pid) => write!(f, "pid {pid}: no such process"),
            Error::Scan(e) => write!(f, "read the process table: {e}"),
        }
    }
}

impl std::error::Error for Error {}

/// How a loop ended.
struct Ended {
    reason: &'static str,
    exit: Option<Exit>,
}

/// Elapsed milliseconds from `from` to `to` on the clock.
fn ms_between(from: jiff::Timestamp, to: jiff::Timestamp) -> i64 {
    i64::try_from((to.as_nanosecond() - from.as_nanosecond()) / 1_000_000).unwrap_or(i64::MAX)
}

fn since(p: &Params<'_>, from: jiff::Timestamp) -> Duration {
    Duration::from_millis(u64::try_from(ms_between(from, p.clock.now())).unwrap_or(0))
}

/// Starts `cmd` and measures it until it exits. `mark` is put in its environment so descendants
/// that leave its tree are still counted where the OS can read environments.
pub fn run_command(spawner: &dyn Spawner, cmd: &Cmd, mark: Mark, p: &Params<'_>) -> Result<Record, Error> {
    let began = p.clock.now();
    let mut job = spawner.spawn(cmd, Some((&mark.key, &mark.value))).map_err(|e| Error::Spawn(e.to_string()))?;
    let pid = job.pid();
    // The job is a zombie at worst until polled, so its row is there for the first scan.
    let mut scans_failed = 0;
    let mut samples = 0;
    let rows = p.source.scan().map_err(Error::Scan)?;
    let Some(mut tree) = Tracker::begin(pid, &rows, Some(mark)) else {
        return Err(Error::NotFound(pid));
    };
    tree.observe(&rows, p.source);
    samples += 1;
    let mut next = p.clock.now() + p.interval;
    let mut interrupted_at = None;
    let ended = loop {
        if let Some(exit) = job.poll().map_err(|e| Error::Wait(format!("wait for {}: {e}", cmd.display())))? {
            break Ended { reason: END_EXITED, exit: Some(exit) };
        }
        if interrupted_at.is_none() && (p.cancelled)() {
            interrupted_at = Some(p.clock.now());
        }
        if interrupted_at.is_some_and(|t| since(p, t) >= INTERRUPT_GRACE) {
            break Ended { reason: END_INTERRUPTED, exit: None };
        }
        let now = p.clock.now();
        if now >= next {
            take_sample(&mut tree, p, &mut samples, &mut scans_failed);
            next = now + p.interval;
        }
        p.sleeper.sleep(EXIT_POLL.min(Duration::from_millis(u64::try_from(ms_between(now, next).max(1)).unwrap_or(1))));
    };
    let wall = ms_between(began, p.clock.now());
    // One more look, now the root is reaped, to see what outlived it and to read the members
    // that were reparented.
    take_sample(&mut tree, p, &mut samples, &mut scans_failed);
    Ok(finish(&tree, MODE_COMMAND, &cmd.display(), pid, wall, &ended, samples, scans_failed, p))
}

/// Follows `pid` until it exits, `limit` passes or the call is cancelled.
pub fn run_pid(pid: i64, limit: Option<Duration>, p: &Params<'_>) -> Result<Record, Error> {
    let began = p.clock.now();
    let rows = p.source.scan().map_err(Error::Scan)?;
    let Some(mut tree) = Tracker::begin(pid, &rows, None) else {
        return Err(Error::NotFound(pid));
    };
    if rows.iter().any(|r| r.pid == pid && r.zombie) {
        return Err(Error::NotFound(pid));
    }
    tree.observe(&rows, p.source);
    let (mut samples, mut scans_failed) = (1, 0);
    let mut last_alive = p.clock.now();
    let reason = loop {
        if (p.cancelled)() {
            break END_INTERRUPTED;
        }
        if limit.is_some_and(|l| since(p, began) >= l) {
            break END_TIMEOUT;
        }
        p.sleeper.sleep(p.interval.min(limit.map_or(p.interval, |l| l.saturating_sub(since(p, began)).max(EXIT_POLL))));
        take_sample(&mut tree, p, &mut samples, &mut scans_failed);
        if tree.root_state != RootState::Alive {
            break END_GONE;
        }
        last_alive = p.clock.now();
    };
    // A process that left between samples is dated by the last sample that saw it; one that
    // ended the measurement is dated now.
    let end = if reason == END_GONE { last_alive } else { p.clock.now() };
    let wall = ms_between(began, end);
    let name = tree.root().command.clone();
    Ok(finish(&tree, MODE_PID, &name, pid, wall, &Ended { reason, exit: None }, samples, scans_failed, p))
}

fn take_sample(tree: &mut Tracker, p: &Params<'_>, samples: &mut i64, failed: &mut i64) {
    match p.source.scan() {
        Ok(rows) => {
            tree.observe(&rows, p.source);
            *samples += 1;
        }
        Err(_) => *failed += 1,
    }
}

/// Folds the tree and the kernel's own accounting into the record.
#[allow(clippy::too_many_arguments)]
fn finish(
    tree: &Tracker,
    mode: &str,
    command: &str,
    pid: i64,
    wall_ms: i64,
    ended: &Ended,
    samples: i64,
    scans_failed: i64,
    p: &Params<'_>,
) -> Record {
    let usage = ended.exit.and_then(|e| e.usage);
    let totals = tree.totals();
    let mut rec = Record {
        mode: mode.to_string(),
        command: command.to_string(),
        pid,
        end: ended.reason.to_string(),
        exit_code: ended.exit.and_then(|e| e.code).map(i64::from),
        signal: ended.exit.and_then(|e| e.signal).map(i64::from),
        wall_ms,
        processes_peak: tree.peak_processes,
        processes_seen: i64::try_from(tree.seen()).unwrap_or(i64::MAX),
        survivors: i64::try_from(tree.survivors()).unwrap_or(i64::MAX),
        samples,
        interval_ms: i64::try_from(p.interval.as_millis()).unwrap_or(i64::MAX),
        scans_failed,
        precision: BTreeMap::new(),
        ..Record::default()
    };
    let wall_precision = if mode == MODE_COMMAND && ended.exit.is_some() { Precision::EXACT } else { Precision::SAMPLED };
    rec.precision.insert("wall_ms".into(), wall_precision.into());
    if mode == MODE_COMMAND && ended.exit.is_some() {
        rec.precision.insert("exit_code".into(), Precision::EXACT.into());
    } else {
        rec.unavailable.insert("exit_code".into(), exit_reason(mode, ended).into());
    }
    fill_memory(&mut rec, tree, usage, &totals);
    fill_cpu(&mut rec, tree, usage, totals.cpu_read);
    fill_disk(&mut rec, &totals, samples);
    if scans_failed > 0 {
        rec.notes.push(format!("{scans_failed} scan(s) of the process table failed and were skipped"));
    }
    if rec.survivors > 0 {
        rec.notes.push(format!("{} process(es) of the tree were still running when measuring stopped", rec.survivors));
    }
    rec
}

fn exit_reason(mode: &str, ended: &Ended) -> &'static str {
    if mode == MODE_PID {
        "the followed process is not this run's child, so its exit status is not visible"
    } else if ended.reason == END_INTERRUPTED {
        "interrupted before the job exited"
    } else {
        "the job's exit was not reaped"
    }
}

fn fill_memory(rec: &mut Record, tree: &Tracker, usage: Option<Usage>, totals: &super::tracker::Totals) {
    let exact_process = usage.map(|u| i64::try_from(u.max_rss_kib).unwrap_or(i64::MAX));
    let process = exact_process.unwrap_or(0).max(totals.peak_process_rss_kib);
    // No process of the tree was ever read: nothing was seen and no kernel total exists.
    if process == 0 && tree.peak_sum_kib == 0 {
        for f in ["peak_rss_kib", "peak_process_rss_kib"] {
            rec.unavailable
                .insert(f.into(), "no sample read a resident set (the job ended before the first sample, or it is unreadable)".into());
        }
        return;
    }
    rec.peak_process_rss_kib = Some(process);
    // The whole tree held at least what its largest process did.
    rec.peak_rss_kib = Some(tree.peak_sum_kib.max(process));
    let process_precision = if exact_process.is_some() { Precision::EXACT } else { Precision::SAMPLED };
    rec.precision.insert("peak_process_rss_kib".into(), process_precision.into());
    rec.precision.insert("peak_rss_kib".into(), Precision::SAMPLED.into());
}

fn fill_cpu(rec: &mut Record, tree: &Tracker, usage: Option<Usage>, read: bool) {
    let sampled = tree.cpu_ms(usage.is_none());
    if usage.is_none() && !read {
        for f in ["cpu_user_ms", "cpu_system_ms"] {
            rec.unavailable.insert(f.into(), "the process table gave no CPU time".into());
        }
        return;
    }
    let (user, system) = match usage {
        Some(u) => (u.user_micros / 1000 + sampled[0], u.system_micros / 1000 + sampled[1]),
        None => (sampled[0], sampled[1]),
    };
    rec.cpu_user_ms = Some(i64::try_from(user).unwrap_or(i64::MAX));
    rec.cpu_system_ms = Some(i64::try_from(system).unwrap_or(i64::MAX));
    let precision = if usage.is_some() && sampled == [0, 0] { Precision::EXACT } else { Precision::SAMPLED };
    for f in ["cpu_user_ms", "cpu_system_ms"] {
        rec.precision.insert(f.into(), precision.into());
    }
    if usage.is_some() && sampled != [0, 0] {
        rec.notes.push("cpu: the job's own tree is exact (wait4); processes that left it are counted from samples".into());
    }
}

fn fill_disk(rec: &mut Record, totals: &super::tracker::Totals, samples: i64) {
    let Some(bytes) = totals.write_bytes else {
        let why = totals
            .write_error
            .clone()
            .unwrap_or_else(|| format!("no process was read ({samples} sample(s)); a job shorter than the first sample is never seen"));
        rec.unavailable.insert("disk_write_bytes".into(), why);
        return;
    };
    rec.disk_write_bytes = Some(i64::try_from(bytes).unwrap_or(i64::MAX));
    rec.precision.insert("disk_write_bytes".into(), Precision::SAMPLED.into());
    if totals.write_unreadable > 0 {
        let total = totals.write_readable + totals.write_unreadable;
        let err = totals.write_error.as_deref().unwrap_or("not read");
        rec.notes.push(format!("disk_write_bytes: {} of {total} processes could not be read ({err}); a process that exits between samples loses what it wrote since the last one", totals.write_unreadable));
    }
}
