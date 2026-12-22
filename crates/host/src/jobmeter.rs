//! Measuring one job: the peak memory, CPU time, disk written and wall time of a process tree,
//! for `spectra measure` and the `measure` MCP tool.
//!
//! The job is either a command this module starts ([`run_command`]) or a pid it follows
//! ([`run_pid`]). Either way the tree is found by sampling a process table through a [`Source`],
//! and each field says how it was obtained in [`Record::precision`]:
//!
//! - `reaped`: the kernel's own total for every process the job's tree reaped (`wait4`), however
//!   short-lived: the CPU time and the largest single process's peak resident set of a command.
//!   A descendant that was reparented away, or whose parent ignores SIGCHLD, is not in it. On
//!   Linux the memory total also holds what this process itself had when it started the command
//!   (see [`Semantics::spawn_shares_memory`]), so it is used only when it is above that.
//! - `measured`: read directly: the wall time of a command (a thread waits for the exit, so
//!   scanning does not lengthen it) and its exit status.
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
pub use run::{Error, Interrupt, Params, run_command, run_pid};

/// How often a command whose job cannot block is checked for exit.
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
    /// Forked and not yet past an `execve`: its memory is still that of the process that made it.
    /// `false` where the OS does not say.
    pub pre_exec: bool,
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

/// What a source could tell of a process's environment mark.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Marked {
    Yes,
    No,
    /// This OS, or these permissions, cannot read it, or the process is gone: asking again
    /// would give the same answer, so the tree is found by parentage alone.
    Unreadable,
    /// Read, but not whole yet (an environment caught in the middle of `execve`): ask again.
    NotYet,
}

/// What a source's counters hold, which decides what may be subtracted (see `tracker`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Semantics {
    /// A process's `child_*` CPU holds the time of the children it has waited for.
    pub cpu_includes_reaped_children: bool,
    /// A process's disk reading holds that of the children it has waited for.
    pub io_includes_reaped_children: bool,
    /// A command this process starts holds this process's memory until its `execve`, and the
    /// kernel's total for it (`ru_maxrss`) keeps the peak of that memory. Linux: `vfork` shares it,
    /// `fork` copies it, and `exec_mmap` folds the old memory's peak into the total. macOS starts
    /// the total anew.
    pub spawn_shares_memory: bool,
    /// How far apart, in KiB, two of the kernel's figures for one process's resident set are still
    /// taken to be the same.
    pub rss_slack_kib: i64,
}

/// A scan: the table, and readings taken *before* it.
#[derive(Debug, Default)]
pub struct Scan {
    pub rows: Vec<Row>,
    /// Readings of processes known from earlier scans, by (pid, start), taken before the table was
    /// listed. A parent's disk reading taken before the table cannot hold a child the table then
    /// lists as alive, which is what makes the baseline for what it absorbed safe.
    pub early: std::collections::HashMap<(i64, u64), Detail>,
}

/// A process table, per OS.
pub trait Source: Send + Sync {
    /// Every process now; an error is a scan that failed (counted, not fatal).
    fn scan(&self) -> Result<Vec<Row>, String>;

    /// The table, with `known` (processes of the tree from earlier scans) read first where the OS
    /// allows; by default the table alone, and the caller reads each process after it.
    fn scan_with(&self, _known: &[Row]) -> Result<Scan, String> {
        Ok(Scan { rows: self.scan()?, early: std::collections::HashMap::new() })
    }

    /// Extra readings for a process in the tree.
    fn detail(&self, row: &Row) -> Detail;

    /// Whether `pid` carries `mark` in its environment.
    fn marked(&self, pid: i64, mark: &Mark) -> Marked;

    /// The peak resident set of this process itself, for [`Semantics::spawn_shares_memory`];
    /// `None` when it cannot be read.
    fn own_peak_rss_kib(&self) -> Option<i64> {
        None
    }

    /// What its counters hold.
    fn semantics(&self) -> Semantics {
        Semantics::default()
    }

    /// What this OS cannot see, for a note on every record.
    fn caveats(&self) -> Vec<String> {
        Vec::new()
    }
}

#[cfg(test)]
mod model;
#[cfg(test)]
mod tests;
