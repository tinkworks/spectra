//! The two ways to measure a job, and how a finished tree becomes a [`Record`].

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use spectra_base::clock::{Clock, Sleeper};
use spectra_base::job::{Exit, Job, SIGKILL, Spawner, Usage};
use spectra_base::proc::Cmd;

use super::record::{END_EXITED, END_GONE, END_INTERRUPTED, END_TIMEOUT, MODE_COMMAND, MODE_PID, Precision, Record};
use super::tracker::{RootState, Totals, Tracker};
use super::{EXIT_POLL, Mark, Row, Scan, Semantics, Source};

/// The longest a running command is waited for in one go, so a signal is acted on within it.
const SLICE: Duration = Duration::from_millis(20);

/// How many more times the process table is read after a job ends, while a candidate's mark
/// cannot be told yet, [`EXIT_POLL`] apart.
const PENDING_LOOKS: usize = 20;

/// How long the processes a signal reached get to exit after the job itself did, before they count
/// as survivors: at most this long, and at most [`EXITING_LOOKS`] scans [`EXIT_POLL`] apart.
const EXITING_WAIT: Duration = Duration::from_millis(200);
const EXITING_LOOKS: usize = 100;

/// Signals received so far: how many, and the number of the latest.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Interrupt {
    pub count: u32,
    pub signal: i32,
}

/// What a measurement runs against.
pub struct Params<'a> {
    pub source: &'a dyn Source,
    pub clock: &'a dyn Clock,
    pub sleeper: &'a dyn Sleeper,
    pub interval: Duration,
    /// The signals that asked to stop. A command is passed the first one and waited for; the
    /// second kills it. A followed pid is simply no longer followed.
    pub interrupt: &'a dyn Fn() -> Interrupt,
    /// Whether to pass a SIGINT on to the command. A terminal's Ctrl-C already reached it, so a
    /// caller on a terminal says no.
    pub forward_sigint: bool,
}

/// Why there is no record.
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// The job did not start; `not_found` when the program does not exist.
    Spawn { message: String, not_found: bool },
    /// The pid is not in the process table.
    NotFound(i64),
    /// The first scan of the process table failed, so there is nothing to follow.
    Scan(String),
    /// Waiting for the job failed.
    Wait(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Spawn { message, .. } | Error::Wait(message) => f.write_str(message),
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
    /// The signal that asked to stop, if one did.
    interrupted: Option<i32>,
    /// The signal that was passed on to the tree, if one was.
    forwarded: Option<i32>,
    /// How many signals were acted on while the job ran.
    handled: u32,
}

/// Milliseconds from `from` to `to`, both on [`Clock::steady`].
fn ms_between(from: Duration, to: Duration) -> i64 {
    i64::try_from(to.saturating_sub(from).as_millis()).unwrap_or(i64::MAX)
}

fn since(p: &Params<'_>, from: Duration) -> Duration {
    p.clock.steady().saturating_sub(from)
}

/// The tree, and the scans that built it. Until a scan lists the root the tree is a placeholder
/// and every field reads as unavailable, but the job it belongs to keeps running.
struct Meter {
    tree: Tracker,
    pid: i64,
    mark: Option<Mark>,
    ready: bool,
    sem: Semantics,
    samples: i64,
    failed: i64,
    last_error: Option<String>,
    /// Whether a signal ended the looks at candidates that could not be told yet.
    looks_cut_short: bool,
}

impl Meter {
    fn new(pid: i64, mark: Option<Mark>, sem: Semantics) -> Meter {
        let placeholder = Row { pid, ..Row::default() };
        let tree = Tracker::begin(pid, &[placeholder], None, Semantics::default()).expect("the placeholder row is the root");
        Meter { tree, pid, mark, ready: false, sem, samples: 0, failed: 0, last_error: None, looks_cut_short: false }
    }

    fn sample(&mut self, p: &Params<'_>) {
        let known = if self.ready { self.tree.known_rows() } else { Vec::new() };
        let Scan { rows, mut early } = match p.source.scan_with(&known) {
            Ok(scan) => scan,
            Err(e) => {
                self.failed += 1;
                self.last_error = Some(e);
                return;
            }
        };
        if !self.ready {
            let Some(tree) = Tracker::begin(self.pid, &rows, self.mark.clone(), self.sem) else {
                self.failed += 1;
                self.last_error = Some(format!("pid {} is not in the process table", self.pid));
                return;
            };
            (self.tree, self.ready) = (tree, true);
        }
        self.tree.observe(&rows, &mut early, p.source);
        self.samples += 1;
    }

    /// A look after the job ended, for what `ask` still wants of the tree.
    fn look_again(&mut self, p: &Params<'_>, ask: impl FnOnce(&mut Tracker, &[Row])) {
        match p.source.scan() {
            Ok(rows) => {
                ask(&mut self.tree, &rows);
                self.samples += 1;
            }
            Err(e) => {
                self.failed += 1;
                self.last_error = Some(e);
            }
        }
    }
}

/// Starts `cmd` and measures it until it exits. `mark` is put in its environment so descendants
/// that leave its tree are still counted where the OS can read environments.
pub fn run_command(spawner: &dyn Spawner, cmd: &Cmd, mark: Mark, p: &Params<'_>) -> Result<Record, Error> {
    let began = p.clock.steady();
    let mut job = spawner
        .spawn(cmd, Some((&mark.key, &mark.value)))
        .map_err(|e| Error::Spawn { not_found: e.source.kind() == std::io::ErrorKind::NotFound, message: e.to_string() })?;
    let mut meter = Meter::new(job.pid(), Some(mark), p.source.semantics());
    meter.sample(p);
    let ended = wait_for_job(job.as_mut(), &mut meter, cmd, p)?;
    let wall = ended
        .exit
        .and_then(|e| e.elapsed)
        .map_or_else(|| ms_between(began, p.clock.steady()), |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
    // One more look, now the root is reaped, to see what outlived it and to read the members
    // that were reparented.
    meter.sample(p);
    // A process caught in the middle of `execve` cannot be told yet: look again, a moment later.
    for _ in 0..PENDING_LOOKS {
        if meter.tree.pending() == 0 {
            break;
        }
        // The job is over, so a signal that arrives now only asks for the record.
        if (p.interrupt)().count > ended.handled {
            meter.looks_cut_short = true;
            break;
        }
        p.sleeper.sleep(EXIT_POLL);
        meter.look_again(p, |tree, rows| tree.look_again(rows, p.source));
    }
    if ended.interrupted.is_some() {
        await_signalled(&mut meter, p);
    }
    Ok(finish(&meter, MODE_COMMAND, &cmd.display(), wall, &ended, p))
}

/// A signal reaches each process of the tree on its own, so the job can be gone while the others
/// are still on their way out: gives them a moment before they are called survivors.
fn await_signalled(meter: &mut Meter, p: &Params<'_>) {
    let from = p.clock.steady();
    for _ in 0..EXITING_LOOKS {
        if meter.tree.survivors() == 0 || since(p, from) >= EXITING_WAIT {
            break;
        }
        p.sleeper.sleep(EXIT_POLL);
        meter.look_again(p, |tree, rows| tree.drop_exited(rows));
    }
}

/// Waits for the job, sampling its tree, and passes signals on to it: the first is forwarded and
/// the job is waited for, the second kills the tree. Always returns what was seen.
fn wait_for_job(job: &mut dyn Job, meter: &mut Meter, cmd: &Cmd, p: &Params<'_>) -> Result<Ended, Error> {
    let mut next = p.clock.steady() + p.interval;
    let (mut handled, mut interrupted, mut forwarded) = (0, None, None);
    loop {
        let until_sample = next.saturating_sub(p.clock.steady()).max(Duration::from_millis(1));
        let slice = SLICE.min(until_sample);
        let exit = if job.blocks() {
            job.wait_timeout(slice)
        } else {
            let exit = job.poll();
            if matches!(exit, Ok(None)) {
                p.sleeper.sleep(EXIT_POLL.min(slice));
            }
            exit
        };
        if let Some(exit) = exit.map_err(|e| Error::Wait(format!("wait for {}: {e}", cmd.display())))? {
            let reason = if interrupted.is_some() { END_INTERRUPTED } else { END_EXITED };
            return Ok(Ended { reason, exit: Some(exit), interrupted, forwarded, handled });
        }
        let irq = (p.interrupt)();
        if irq.count > handled {
            interrupted = interrupted.or(Some(irq.signal));
            forwarded = pass_on(job, meter, irq, handled, p).or(forwarded);
            handled = irq.count;
        }
        let now = p.clock.steady();
        if now >= next {
            meter.sample(p);
            next = now + p.interval;
        }
    }
}

/// Sends the signal that arrived to the tree: the first one as it came, a later one as SIGKILL.
fn pass_on(job: &mut dyn Job, meter: &Meter, irq: Interrupt, handled: u32, p: &Params<'_>) -> Option<i32> {
    let mut pids = meter.tree.alive_pids();
    if !pids.contains(&meter.pid) {
        pids.push(meter.pid);
    }
    if handled > 0 {
        job.signal(&pids, SIGKILL);
        return Some(SIGKILL);
    }
    if irq.signal == spectra_base::job::SIGINT && !p.forward_sigint {
        return None;
    }
    job.signal(&pids, irq.signal);
    Some(irq.signal)
}

/// Follows `pid` until it exits, `limit` passes or a signal asks to stop.
pub fn run_pid(pid: i64, limit: Option<Duration>, p: &Params<'_>) -> Result<Record, Error> {
    let began = p.clock.steady();
    let rows = p.source.scan().map_err(Error::Scan)?;
    let sem = p.source.semantics();
    let Some(mut tree) = Tracker::begin(pid, &rows, None, sem) else {
        return Err(Error::NotFound(pid));
    };
    if rows.iter().any(|r| r.pid == pid && r.zombie) {
        return Err(Error::NotFound(pid));
    }
    tree.observe(&rows, &mut Default::default(), p.source);
    let mut meter = Meter { tree, pid, mark: None, ready: true, sem, samples: 1, failed: 0, last_error: None, looks_cut_short: false };
    let mut last_alive = p.clock.steady();
    let reason = loop {
        if (p.interrupt)().count > 0 {
            break END_INTERRUPTED;
        }
        if limit.is_some_and(|l| since(p, began) >= l) {
            break END_TIMEOUT;
        }
        p.sleeper.sleep(p.interval.min(limit.map_or(p.interval, |l| l.saturating_sub(since(p, began)).max(EXIT_POLL))));
        meter.sample(p);
        if meter.tree.root_state != RootState::Alive {
            break END_GONE;
        }
        last_alive = p.clock.steady();
    };
    // A process that left between samples is dated by the last sample that saw it; one that
    // ended the measurement is dated now.
    let end = if reason == END_GONE { last_alive } else { p.clock.steady() };
    let wall = ms_between(began, end);
    let name = meter.tree.root().command.clone();
    Ok(finish(&meter, MODE_PID, &name, wall, &Ended { reason, exit: None, interrupted: None, forwarded: None, handled: 0 }, p))
}

/// Folds the tree and the kernel's own accounting into the record.
fn finish(meter: &Meter, mode: &str, command: &str, wall_ms: i64, ended: &Ended, p: &Params<'_>) -> Record {
    let tree = &meter.tree;
    let usage = ended.exit.and_then(|e| e.usage);
    let totals = tree.totals();
    let mut rec = Record {
        mode: mode.to_string(),
        command: command.to_string(),
        pid: meter.pid,
        end: ended.reason.to_string(),
        exit_code: ended.exit.and_then(|e| e.code).map(i64::from),
        signal: ended.exit.and_then(|e| e.signal).map(i64::from),
        wall_ms,
        processes_peak: tree.peak_processes,
        processes_seen: i64::try_from(tree.seen()).unwrap_or(i64::MAX),
        survivors: i64::try_from(tree.survivors()).unwrap_or(i64::MAX),
        samples: meter.samples,
        interval_ms: i64::try_from(p.interval.as_millis()).unwrap_or(i64::MAX),
        scans_failed: meter.failed,
        precision: BTreeMap::new(),
        ..Record::default()
    };
    let command_exit = mode == MODE_COMMAND && ended.exit.is_some();
    if command_exit && ended.exit.is_some_and(|e| e.elapsed.is_some()) {
        rec.precision.insert("wall_ms".into(), Precision::MEASURED.into());
    } else {
        rec.precision.insert("wall_ms".into(), Precision::SAMPLED.into());
    }
    if command_exit {
        rec.precision.insert("exit_code".into(), Precision::MEASURED.into());
    } else {
        rec.unavailable.insert("exit_code".into(), exit_reason(mode, ended).into());
    }
    fill_memory(&mut rec, tree, KernelPeak::new(usage, meter.sem, p.source), &totals);
    let unaccounted = fill_cpu(&mut rec, tree, usage, totals.cpu_read);
    fill_disk(&mut rec, &totals, meter.samples);
    notes(&mut rec, meter, ended, p, unaccounted && mode == MODE_COMMAND);
    rec
}

fn notes(rec: &mut Record, meter: &Meter, ended: &Ended, p: &Params<'_>, unaccounted: bool) {
    if !meter.ready {
        let why = meter.last_error.clone().unwrap_or_else(|| "the job was not in the process table".into());
        for field in ["peak_rss_kib", "peak_process_rss_kib", "disk_write_bytes"] {
            if rec.unavailable.contains_key(field) {
                rec.unavailable.insert(field.into(), format!("the process table could not be read: {why}"));
            }
        }
    }
    if meter.failed > 0 {
        rec.notes.push(format!("{} scan(s) of the process table failed and were skipped", meter.failed));
    }
    let unresolved = meter.tree.unresolved();
    if unresolved > 0 {
        let until = if meter.looks_cut_short {
            "a signal ended the looks after the job".to_string()
        } else {
            format!("{PENDING_LOOKS} more looks, {} ms apart, had passed", EXIT_POLL.as_millis())
        };
        rec.notes.push(format!(
            "{unresolved} process(es) that started during the job could not be told to be its or not: their environment read empty or cut short until they exited or {until}; they are not counted"
        ));
    }
    if rec.survivors > 0 {
        let when = match (rec.mode.as_str(), ended.interrupted) {
            (MODE_PID, _) => "at the last scan",
            (_, None) => "at the scan after the job's exit, or were found later by their mark",
            (_, Some(_)) => "at the last look after the job's exit",
        };
        rec.notes.push(format!("{} process(es) of the tree were still running {when}", rec.survivors));
    }
    match (ended.forwarded, ended.interrupted) {
        (Some(sig), _) => rec.notes.push(format!("signal {sig} was passed on to the job's processes, and the job was waited for")),
        (None, Some(sig)) => {
            rec.notes.push(format!("signal {sig} arrived and was not passed on: the terminal delivers it to the job itself"))
        }
        (None, None) => {}
    }
    if unaccounted {
        rec.notes.push(
            "cpu: some processes of the tree exited without their parent's reaped-children time covering them (a double fork, or a parent that ignores SIGCHLD); their time is added from samples, as a lower bound"
                .into(),
        );
    }
    rec.notes.extend(p.source.caveats());
}

fn exit_reason(mode: &str, ended: &Ended) -> &'static str {
    if mode == MODE_PID {
        "the followed process is not this run's child, so its exit status is not visible"
    } else if ended.exit.is_none() {
        "the job's exit was not reaped"
    } else {
        "the job's exit status is not known"
    }
}

/// The kernel's total for the job's memory (`ru_maxrss`), and whose it is.
struct KernelPeak {
    /// The total, when it is the job's.
    job_kib: Option<i64>,
    /// Why it was not used, when there is one that may be this process's own memory.
    not_the_jobs: Option<String>,
    slack_kib: i64,
}

impl KernelPeak {
    /// Made once the job has exited: this process's peak grows (but for the slack), so it is then at
    /// least what the job was charged with at its exec.
    fn new(usage: Option<Usage>, sem: Semantics, source: &dyn Source) -> KernelPeak {
        let slack_kib = sem.rss_slack_kib;
        let total = usage.map(|u| i64::try_from(u.max_rss_kib).unwrap_or(i64::MAX));
        let Some(kib) = total.filter(|_| sem.spawn_shares_memory) else {
            return KernelPeak { job_kib: total, not_the_jobs: None, slack_kib };
        };
        let own = source.own_peak_rss_kib();
        if own.is_some_and(|own| kib > own.saturating_add(slack_kib)) {
            return KernelPeak { job_kib: total, not_the_jobs: None, slack_kib };
        }
        let own = own.map_or_else(|| "could not be read".to_string(), |own| format!("is {own} KiB"));
        let why = format!(
            "the kernel's total for the job, {kib} KiB, can be spectra's own memory, whose peak {own}: Linux counts the memory a program was started from in that program's peak; no process the job's tree reaped held clearly more than {kib} KiB"
        );
        KernelPeak { job_kib: None, not_the_jobs: Some(why), slack_kib }
    }
}

fn fill_memory(rec: &mut Record, tree: &Tracker, kernel: KernelPeak, totals: &Totals) {
    let reaped = kernel.job_kib;
    let sampled = totals.peak_process_rss_kib;
    let process = reaped.unwrap_or(0).max(sampled);
    // No memory of the tree was ever read, and there is no kernel total that is surely the job's.
    if process == 0 && tree.peak_sum_kib == 0 {
        let mut why = "no sample read a resident set (the job ended before a sample could, or it is unreadable)".to_string();
        if let Some(total) = kernel.not_the_jobs {
            why = format!("{why}, and {total}");
        }
        for f in ["peak_rss_kib", "peak_process_rss_kib"] {
            rec.unavailable.insert(f.into(), why.clone());
        }
        return;
    }
    if let Some(total) = kernel.not_the_jobs {
        rec.notes.push(format!("peak_process_rss_kib: from samples, as {total}"));
    }
    rec.peak_process_rss_kib = Some(process);
    // The whole tree held at least what its largest process did.
    rec.peak_rss_kib = Some(tree.peak_sum_kib.max(process));
    // The kernel's figure, unless a sample saw a process (one that left the tree, say) go higher
    // than two readings of the same memory can differ.
    let precision =
        if reaped.is_some_and(|r| r.saturating_add(kernel.slack_kib) >= sampled) { Precision::REAPED } else { Precision::SAMPLED };
    rec.precision.insert("peak_process_rss_kib".into(), precision.into());
    rec.precision.insert("peak_rss_kib".into(), Precision::SAMPLED.into());
}

/// Whether some process of the tree was not covered by its parent's reaped-children time.
fn fill_cpu(rec: &mut Record, tree: &Tracker, usage: Option<Usage>, read: bool) -> bool {
    let (sampled, unreaped) = tree.cpu_ms(usage.is_none());
    if usage.is_none() && !read {
        for f in ["cpu_user_ms", "cpu_system_ms"] {
            rec.unavailable.insert(f.into(), "the process table gave no CPU time".into());
        }
        return false;
    }
    let (user, system) = match usage {
        Some(u) => (u.user_micros / 1000 + sampled[0], u.system_micros / 1000 + sampled[1]),
        None => (sampled[0], sampled[1]),
    };
    rec.cpu_user_ms = Some(i64::try_from(user).unwrap_or(i64::MAX));
    rec.cpu_system_ms = Some(i64::try_from(system).unwrap_or(i64::MAX));
    let precision = if usage.is_some() && sampled == [0, 0] { Precision::REAPED } else { Precision::SAMPLED };
    for f in ["cpu_user_ms", "cpu_system_ms"] {
        rec.precision.insert(f.into(), precision.into());
    }
    if usage.is_some() && sampled != [0, 0] {
        rec.notes.push("cpu: the job's tree is the kernel's reaped total (wait4); processes that left it are added from samples".into());
    }
    unreaped
}

fn fill_disk(rec: &mut Record, totals: &Totals, samples: i64) {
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
        rec.notes.push(format!(
            "disk_write_bytes: {} of {total} processes could not be read ({err}); a process that exits between samples loses what it wrote since the last one",
            totals.write_unreadable
        ));
    }
}
