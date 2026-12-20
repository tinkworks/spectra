//! Measuring one job: the peak memory, CPU time, disk written and wall time of a process tree,
//! for `spectra measure` and the `measure` MCP tool.
//!
//! The job is either a command this module starts ([`run_command`]) or a pid it follows
//! ([`run_pid`]). Either way the tree is found by sampling a process table through a [`Source`],
//! and each field says how it was obtained in [`Record::precision`]:
//!
//! - `exact`: read from the kernel's own accounting, not from samples. In command mode the CPU
//!   time and the largest single process's peak resident set come from `wait4`, which covers every
//!   descendant the job's tree reaped, however short-lived. Wall time is exact to the exit poll
//!   ([`EXIT_POLL`]).
//! - `sampled`: a lower bound, because a process that starts and ends between two samples is not
//!   seen. The summed peak resident set, the disk written and, when following a pid, the CPU time.
//!
//! A field that could not be read is `null` and named in [`Record::unavailable`] with the reason,
//! never reported as zero.

mod linux;
mod macos;
mod record;
mod run;
mod tracker;

use std::time::Duration;

pub use linux::LinuxSource;
pub use macos::MacSource;
pub use record::{END_EXITED, END_GONE, END_INTERRUPTED, END_TIMEOUT, MODE_COMMAND, MODE_PID, Precision, Record};
pub use run::{Error, Params, run_command, run_pid};

/// How often a running command is checked for exit: the resolution of its wall time.
pub const EXIT_POLL: Duration = Duration::from_millis(2);

/// The default sampling interval.
pub const DEFAULT_INTERVAL: Duration = Duration::from_millis(100);

/// The shortest sampling interval accepted: each sample reads the whole process table.
pub const MIN_INTERVAL: Duration = Duration::from_millis(10);

/// CPU time of one process, in milliseconds, split as the kernel splits it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cpu {
    pub user_ms: u64,
    pub system_ms: u64,
    /// What the process's reaped children used (themselves and their own reaped descendants).
    pub child_user_ms: u64,
    pub child_system_ms: u64,
}

/// One process in a scan.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Row {
    pub pid: i64,
    pub ppid: i64,
    /// When the process started, in a unit the source chooses; the pair (pid, start) names one
    /// process for the life of the host, so a reused pid is another process.
    pub start: u64,
    /// Exited but not yet reaped: its times are final and its memory is gone.
    pub zombie: bool,
    pub command: String,
    pub rss_kib: i64,
    /// Read by the scan itself when the OS gives it there.
    pub cpu: Option<Cpu>,
}

/// What a source reads about one member of the tree, beyond its [`Row`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Detail {
    pub cpu: Option<Cpu>,
    /// The kernel's high-water mark of this process's resident set.
    pub peak_rss_kib: Option<i64>,
    /// Bytes this process has caused to be written to storage; the error says why not.
    pub write_bytes: Option<Result<u64, String>>,
}

/// The environment variable that marks a command's descendants.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mark {
    pub key: String,
    pub value: String,
}

/// A process table, per OS.
pub trait Source: Send + Sync {
    /// Every process now; an error is a scan that failed (counted, not fatal).
    fn scan(&self) -> Result<Vec<Row>, String>;

    /// Extra readings for a process in the tree.
    fn detail(&self, row: &Row) -> Detail;

    /// Whether `pid` carries `mark` in its environment. `None` when this OS cannot read it, so
    /// the tree is found by parentage alone.
    fn marked(&self, pid: i64, mark: &Mark) -> Option<bool>;
}

#[cfg(test)]
mod tests;
