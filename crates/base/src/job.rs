//! Starting a command whose pid the caller needs while it runs, and learning how it ended with
//! the CPU time and peak resident set the kernel kept for it. [`proc::Runner`](crate::proc::Runner)
//! returns only after the child is gone, so it cannot be watched; this seam is for `spectra
//! measure`, which samples the process tree while the job runs.

use std::fmt;
use std::io;
use std::process::Stdio;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

use crate::proc::Cmd;

/// Signal numbers, which are the same on Linux and macOS.
pub const SIGHUP: i32 = 1;
pub const SIGINT: i32 = 2;
pub const SIGKILL: i32 = 9;
pub const SIGTERM: i32 = 15;

/// How a job ended.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Exit {
    /// The exit code; `None` when a signal ended it.
    pub code: Option<i32>,
    /// The terminating signal; `None` for a normal exit.
    pub signal: Option<i32>,
    /// What the kernel kept for the job and every descendant that was reaped inside its tree.
    pub usage: Option<Usage>,
    /// Start to exit, taken by a thread that waits for the exit and nothing else, so scanning
    /// or sleeping does not lengthen it. `None` from a source that cannot time it.
    pub elapsed: Option<Duration>,
}

/// Resource usage from `wait4`: it covers the job and every descendant that was reaped inside its
/// tree. A descendant that was reparented away, or whose parent ignores SIGCHLD (the kernel
/// reaps it for the parent), is not in it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub user_micros: u64,
    pub system_micros: u64,
    /// The largest single process's peak resident set (not a sum over the tree). On Linux never
    /// below what the process that started the job held at that moment: the kernel keeps the peak
    /// over `execve`.
    pub max_rss_kib: u64,
}

/// A started job.
pub trait Job: Send {
    fn pid(&self) -> i64;

    /// `Some` once the job has exited (and is reaped); `None` while it runs.
    fn poll(&mut self) -> io::Result<Option<Exit>>;

    /// Like [`Job::poll`], but waits up to `d` for the exit when [`Job::blocks`].
    fn wait_timeout(&mut self, _d: Duration) -> io::Result<Option<Exit>> {
        self.poll()
    }

    /// Whether [`Job::wait_timeout`] really waits, so the caller need not sleep.
    fn blocks(&self) -> bool {
        false
    }

    /// Sends `sig` to each of `pids` (the job's tree); a pid that is gone is ignored.
    fn signal(&mut self, _pids: &[i64], _sig: i32) {}
}

/// Why a job did not start.
#[derive(Debug)]
pub struct SpawnError {
    pub cmd: String,
    pub source: io::Error,
}

impl fmt::Display for SpawnError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.cmd, self.source)
    }
}

impl std::error::Error for SpawnError {}

/// Starts jobs.
pub trait Spawner: Send + Sync {
    /// Starts `cmd` with its stdin inherited and its stdout redirected to this process's stderr,
    /// so a caller that prints a record on stdout keeps it parseable. `mark` is added to the
    /// environment: every descendant that keeps its environment carries it, which is how a
    /// process that left the job's tree (a double fork, `setsid`) is still known to belong.
    fn spawn(&self, cmd: &Cmd, mark: Option<(&str, &str)>) -> Result<Box<dyn Job>, SpawnError>;
}

/// Starts real processes.
#[derive(Clone, Copy, Debug, Default)]
pub struct OsSpawner;

#[cfg(unix)]
impl Spawner for OsSpawner {
    #[allow(clippy::disallowed_methods)] // with `proc::OsRunner`, the place real processes are started and timed
    fn spawn(&self, cmd: &Cmd, mark: Option<(&str, &str)>) -> Result<Box<dyn Job>, SpawnError> {
        let mut c = std::process::Command::new(&cmd.name);
        c.args(&cmd.args).stdin(Stdio::inherit()).stdout(Stdio::from(io::stderr())).stderr(Stdio::inherit());
        if let Some(dir) = &cmd.dir {
            c.current_dir(dir);
        }
        if let Some(env) = &cmd.env {
            c.env_clear().envs(env.iter().map(|(k, v)| (k, v)));
        }
        if let Some((k, v)) = mark {
            c.env(k, v);
        }
        let started = std::time::Instant::now();
        let child = c.spawn().map_err(|source| SpawnError { cmd: cmd.display(), source })?;
        let pid = child.id();
        // Dropping a `Child` neither waits nor kills: the waiter thread below reaps it.
        drop(child);
        let (tx, rx) = std::sync::mpsc::channel();
        // The thread notes the instant of the exit and leaves the corpse: the job stays listed in
        // the process table, so the first scan of a job that ends at once still finds its root.
        std::thread::spawn(move || {
            let waited = spectra_sys::wait::wait_exit_without_reaping(pid);
            let _ = tx.send((waited, started.elapsed()));
        });
        Ok(Box::new(OsJob { pid, rx, done: false }))
    }
}

#[cfg(not(unix))]
impl Spawner for OsSpawner {
    fn spawn(&self, cmd: &Cmd, _mark: Option<(&str, &str)>) -> Result<Box<dyn Job>, SpawnError> {
        Err(SpawnError { cmd: cmd.display(), source: io::Error::new(io::ErrorKind::Unsupported, "measuring a command needs a Unix host") })
    }
}

#[cfg(unix)]
type Reaping = (io::Result<()>, Duration);

#[cfg(unix)]
struct OsJob {
    pid: u32,
    rx: Receiver<Reaping>,
    done: bool,
}

#[cfg(unix)]
impl OsJob {
    fn finish(&mut self, got: Reaping) -> io::Result<Option<Exit>> {
        self.done = true;
        let (waited, elapsed) = got;
        waited?;
        let r = spectra_sys::wait::wait4_blocking(self.pid)?;
        Ok(Some(Exit {
            code: r.code,
            signal: r.signal,
            usage: Some(Usage { user_micros: r.user_micros, system_micros: r.system_micros, max_rss_kib: r.max_rss_kib }),
            elapsed: Some(elapsed),
        }))
    }
}

#[cfg(unix)]
impl Job for OsJob {
    fn pid(&self) -> i64 {
        i64::from(self.pid)
    }

    fn poll(&mut self) -> io::Result<Option<Exit>> {
        self.wait_timeout(Duration::ZERO)
    }

    fn wait_timeout(&mut self, d: Duration) -> io::Result<Option<Exit>> {
        if self.done {
            return Err(io::Error::other("job already reaped"));
        }
        match self.rx.recv_timeout(d) {
            Ok(got) => self.finish(got),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(io::Error::other("the thread waiting for the job ended")),
        }
    }

    fn blocks(&self) -> bool {
        true
    }

    fn signal(&mut self, pids: &[i64], sig: i32) {
        for pid in pids {
            let _ = spectra_sys::peercred::kill(*pid, sig);
        }
    }
}

#[cfg(unix)]
impl Drop for OsJob {
    /// A job still running when its owner gives up is killed; the waiter thread reaps it.
    fn drop(&mut self) {
        if !self.done {
            let _ = spectra_sys::peercred::kill(i64::from(self.pid), SIGKILL);
        }
    }
}

/// What a [`FakeJob`] was sent: the pids and the signal, in order.
pub type SentSignals = std::sync::Arc<std::sync::Mutex<Vec<(Vec<i64>, i32)>>>;

/// A scripted job for tests: runs for `polls` calls of [`Job::poll`], then exits with `exit`.
/// It records the signals sent to it.
pub struct FakeJob {
    pub pid: i64,
    pub polls: usize,
    pub exit: Exit,
    pub signals: SentSignals,
}

impl FakeJob {
    pub fn new(pid: i64, polls: usize, exit: Exit) -> FakeJob {
        FakeJob { pid, polls, exit, signals: std::sync::Arc::default() }
    }
}

impl Job for FakeJob {
    fn pid(&self) -> i64 {
        self.pid
    }

    fn poll(&mut self) -> io::Result<Option<Exit>> {
        if self.polls == 0 {
            return Ok(Some(self.exit));
        }
        self.polls -= 1;
        Ok(None)
    }

    fn signal(&mut self, pids: &[i64], sig: i32) {
        self.signals.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push((pids.to_vec(), sig));
        // Only SIGKILL ends the fake job: the next poll finds it exited.
        if sig == SIGKILL {
            self.polls = 0;
            self.exit = Exit { code: None, signal: Some(sig), ..self.exit };
        }
    }
}
