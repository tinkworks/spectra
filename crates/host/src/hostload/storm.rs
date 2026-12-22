//! The process storm check of a load report: [`procstorm`] over this call's process listing and host
//! CPU window. macOS lists the processes once more through libproc; Linux judges the table the
//! report already read.

use std::path::Path;
use std::time::Duration;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use spectra_base::gojson::GoTime;

use super::sample::HostCpuSample;
use super::source::LoadSource;
use super::{Host, ReportDeps, Root, analyze};
use crate::outline::{self, Program};
use crate::process::Info;
use crate::procstorm::{self, Details, Newest, Proc, Reading, Storm, Thresholds};
use spectra_base::hostos::Kind;

/// A critical alert of the daemon's host watch that is firing.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FiringAlert {
    pub key: String,
    pub title: String,
    pub detail: String,
    pub fired_at: GoTime,
    /// Whether it turns an admit into a hold: not `load.high` and `disk.free`, which the caller's own
    /// thresholds judge, nor `spawn.rate` unless the watch found a storm in two probes in a row.
    pub holds: bool,
    /// The job behind it, if the watch found one; the report has it as `process_storm`.
    #[serde(skip)]
    pub storm: Option<Storm>,
}

/// This call's storm with the start the watch saw, or else the one behind a firing alert: a storm
/// pauses, and one call can fall into the pause.
pub(super) fn with_alerts(found: Option<Storm>, alerts: &[FiringAlert], now: Timestamp) -> Option<Storm> {
    let watched = alerts.iter().find_map(|a| a.storm.as_ref());
    let (Some(mut storm), Some(watched)) = (found.clone(), watched) else { return found.or_else(|| watched.cloned()) };
    if storm.same_job(watched) && !watched.since.is_zero() && watched.since.instant < storm.since.instant {
        storm.since = watched.since;
        storm.write_detail(now);
    }
    Some(storm)
}

/// Reads the details of the one process a storm names.
struct HostDetails<'a> {
    host: Host<'a>,
    load: &'a dyn LoadSource,
}

impl Details for HostDetails<'_> {
    fn argv(&self, pid: i64) -> Vec<String> {
        if self.host.os() != Kind::Linux {
            return self.load.argv(pid);
        }
        outline::linux_argv(self.host.fs, pid)
    }

    fn program(&self, pid: i64, comm: &str) -> Program {
        if self.host.os() == Kind::Linux { Program::from_linux(self.host.fs, pid, comm) } else { Program::from_kernel(comm) }
    }

    fn cwd(&self, pid: i64) -> String {
        if self.host.os() != Kind::Linux {
            return self.load.process_cwd(pid);
        }
        self.host.cwds(&[pid]).remove(&pid).unwrap_or_default()
    }
}

/// The storm on this host, if there is one. `procs` is the report's own table, empty for an
/// answer that is not attributed; `cpu` is absent when host CPU was not sampled, which leaves only
/// the count of processes to judge.
pub(super) fn find(deps: &ReportDeps<'_>, procs: &[Info], cpu: Option<HostCpuSample>) -> Option<Storm> {
    let (host, load) = (deps.host, deps.load);
    let linux = host.os() == Kind::Linux;
    let rows: Vec<Proc> = if linux { procs.iter().map(proc_of).collect() } else { load.storm_procs()? };
    let cpus = i64::try_from(host.cpus).unwrap_or(i64::MAX);
    let mut reading = Reading {
        procs: &rows,
        now: deps.clock.now(),
        cpus,
        system_pct: cpu.map(|c| c.system_pct),
        measured_rate: None,
        pid_cycle: if linux { procstorm::linux_pid_cycle(host.fs) } else { procstorm::DARWIN_PID_CYCLE },
        user_limit: load.user_process_limit(),
    };
    let t = Thresholds::default();
    let found = match procstorm::assess(&reading, &t) {
        Some(found) => found,
        None if procstorm::needs_rate(&reading, &t) => {
            reading.measured_rate = measure_rate(deps, reading.pid_cycle);
            reading.now = deps.clock.now();
            procstorm::assess(&reading, &t)?
        }
        None => return None,
    };
    Some(found.describe(Some(&HostDetails { host, load })))
}

/// How long the rate is measured when it alone decides.
const RATE_SAMPLE: Duration = Duration::from_millis(250);

fn measure_rate(deps: &ReportDeps<'_>, pid_cycle: i64) -> Option<f64> {
    let sleeper = deps.sleeper?;
    let before = newest(deps)?;
    sleeper.sleep(RATE_SAMPLE);
    Some(procstorm::rate_between(before, newest(deps)?, pid_cycle))
}

/// On Linux the last field of `/proc/loadavg`: the pid handed out last.
fn newest(deps: &ReportDeps<'_>) -> Option<Newest> {
    if deps.host.os() != Kind::Linux {
        let procs = deps.load.storm_procs()?;
        return procstorm::newest(&procs, deps.clock.now());
    }
    let text = deps.host.read_file("/proc/loadavg").ok()?;
    let pid = String::from_utf8_lossy(&text).split_whitespace().nth(4)?.parse().ok()?;
    let at = deps.clock.now();
    Some(Newest { at, start: at, pid })
}

fn proc_of(p: &Info) -> Proc {
    Proc {
        pid: p.pid,
        ppid: p.ppid,
        pgid: p.pgid,
        uid: p.uid,
        command: p.command.clone(),
        start: (!p.start_time.is_zero()).then_some(p.start_time.instant),
    }
}

/// The storm as the report's cause; a storm in a worktree under a `--root` names both.
pub(super) fn cause(storm: &Storm, roots: &[Root], exists: Option<&dyn Fn(&str) -> bool>) -> analyze::Cause {
    let root = analyze::match_root(&storm.cwd, roots);
    let worktree = match exists {
        Some(exists) if !root.is_empty() => {
            let top = analyze::repo_root(&storm.cwd, exists);
            Path::new(&top).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
        }
        _ => String::new(),
    };
    analyze::Cause {
        kind: analyze::CAUSE_PROCESS_STORM.to_string(),
        detail: storm.detail.clone(),
        root,
        worktree,
        ..analyze::Cause::default()
    }
}
