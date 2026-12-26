//! The record `spectra measure` prints.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub const MODE_COMMAND: &str = "command";
pub const MODE_PID: &str = "pid";

/// The job's own process exited.
pub const END_EXITED: &str = "exited";
/// The followed pid vanished from the process table.
pub const END_GONE: &str = "gone";
/// The time limit passed while the job still ran.
pub const END_TIMEOUT: &str = "timeout";
/// Ctrl-C or a cancelled call stopped the measurement.
pub const END_INTERRUPTED: &str = "interrupted";

/// How a field was obtained.
pub struct Precision;

impl Precision {
    /// The kernel's total for every process the job's tree reaped (`wait4`). A process that left
    /// the tree, or whose parent ignores SIGCHLD, is not in it. For the peak memory on Linux: only
    /// when that total is above what spectra itself held, which the kernel counts in it.
    pub const REAPED: &'static str = "reaped";
    /// Read directly, not summed from samples: the wall time (a thread waits for the exit) and
    /// the exit status.
    pub const MEASURED: &'static str = "measured";
    /// A lower bound from samples: what was seen at the sample times.
    pub const SAMPLED: &'static str = "sampled";
}

/// One job's measurements. A field that could not be read is `null` and listed in `unavailable`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Record {
    /// `command` (this run started the job) or `pid` (it followed one).
    pub mode: String,
    /// The command line, or the followed process's name.
    pub command: String,
    pub pid: i64,
    /// Why measuring stopped: `exited`, `gone`, `timeout` or `interrupted`.
    pub end: String,
    /// The job's exit code; `null` when a signal ended it or the job was not this run's child.
    pub exit_code: Option<i64>,
    /// The signal that ended the job, when one did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signal: Option<i64>,
    pub wall_ms: i64,
    /// The most resident memory the whole tree held at once, summed over its processes (shared
    /// pages count once per process), as seen at a sample or as the largest single process's peak,
    /// whichever is higher.
    pub peak_rss_kib: Option<i64>,
    /// The largest peak resident set of any one process in the tree, without what the job's own
    /// process held of spectra's memory before its exec.
    pub peak_process_rss_kib: Option<i64>,
    pub cpu_user_ms: Option<i64>,
    pub cpu_system_ms: Option<i64>,
    /// Bytes the tree caused to be written to storage.
    pub disk_write_bytes: Option<i64>,
    /// The most processes alive in the tree at one sample.
    pub processes_peak: i64,
    /// Distinct processes the samples saw in the tree.
    pub processes_seen: i64,
    /// Tree members still running at the scan after the job's exit (a grandchild that outlived it),
    /// plus any found later by their mark; after a signal, those that did not exit in the moment
    /// they are given. For a followed pid: at the last scan.
    pub survivors: i64,
    pub samples: i64,
    pub interval_ms: i64,
    /// Scans of the process table that failed.
    pub scans_failed: i64,
    /// Per field: `reaped`, `measured` or `sampled`.
    pub precision: BTreeMap<String, String>,
    /// Per field that is `null`: why it could not be read.
    pub unavailable: BTreeMap<String, String>,
    /// Fields read for only some of the processes, and other caveats.
    pub notes: Vec<String>,
}
