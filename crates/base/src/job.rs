//! Starting a command whose pid the caller needs while it runs, and learning how it ended with
//! the CPU time and peak resident set the kernel kept for it. [`proc::Runner`](crate::proc::Runner)
//! returns only after the child is gone, so it cannot be watched; this seam is for `spectra
//! measure`, which samples the process tree while the job runs.

use std::fmt;
use std::io;
use std::process::Stdio;

use crate::proc::Cmd;

/// How a job ended.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Exit {
    /// The exit code; `None` when a signal ended it.
    pub code: Option<i32>,
    /// The terminating signal; `None` for a normal exit.
    pub signal: Option<i32>,
    /// What the kernel kept for the job and every descendant waited for inside its tree.
    pub usage: Option<Usage>,
}

/// Resource usage from `wait4`: exact for the job's tree, but blind to a descendant that was
/// reparented and reaped by someone else.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub user_micros: u64,
    pub system_micros: u64,
    /// The largest single process's peak resident set (not a sum over the tree).
    pub max_rss_kib: u64,
}

/// A started job.
pub trait Job: Send {
    fn pid(&self) -> i64;

    /// `Some` once the job has exited (and is reaped); `None` while it runs.
    fn poll(&mut self) -> io::Result<Option<Exit>>;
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
    #[allow(clippy::disallowed_methods)] // with `proc::OsRunner`, the place real processes are started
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
        let child = c.spawn().map_err(|source| SpawnError { cmd: cmd.display(), source })?;
        Ok(Box::new(OsJob { pid: child.id(), child: Some(child) }))
    }
}

#[cfg(not(unix))]
impl Spawner for OsSpawner {
    fn spawn(&self, cmd: &Cmd, _mark: Option<(&str, &str)>) -> Result<Box<dyn Job>, SpawnError> {
        Err(SpawnError { cmd: cmd.display(), source: io::Error::new(io::ErrorKind::Unsupported, "measuring a command needs a Unix host") })
    }
}

#[cfg(unix)]
struct OsJob {
    pid: u32,
    /// Dropped (without waiting, which std never does) once reaped.
    child: Option<std::process::Child>,
}

#[cfg(unix)]
impl Job for OsJob {
    fn pid(&self) -> i64 {
        i64::from(self.pid)
    }

    fn poll(&mut self) -> io::Result<Option<Exit>> {
        if self.child.is_none() {
            return Err(io::Error::other("job already reaped"));
        }
        let Some(r) = spectra_sys::wait::try_wait4(self.pid)? else { return Ok(None) };
        self.child = None;
        Ok(Some(Exit {
            code: r.code,
            signal: r.signal,
            usage: Some(Usage { user_micros: r.user_micros, system_micros: r.system_micros, max_rss_kib: r.max_rss_kib }),
        }))
    }
}

#[cfg(unix)]
impl Drop for OsJob {
    /// A job still running when its owner gives up is killed and reaped, as `proc::OsRunner`'s.
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// A scripted job for tests: runs for `polls` calls of [`Job::poll`], then exits with `exit`.
pub struct FakeJob {
    pub pid: i64,
    pub polls: usize,
    pub exit: Exit,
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
}
