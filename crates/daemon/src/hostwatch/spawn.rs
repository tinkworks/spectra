//! The process-spawn probe (Go's `spawn.go`, `spawn_linux.go`, `spawn_darwin.go`, `btime.go`,
//! `procargs.go` and `origins.go`): how fast the user's processes appear, how close the process
//! limits are, who the biggest parents are, and the in-memory record of every process's origin.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use jiff::Timestamp;
use spectra_base::fs::Fs;
use spectra_base::gojson::GoTime;
use spectra_base::hostos::Kind;
use spectra_base::logger::{Logger, Value};
use spectra_base::proc::CancelToken;
use spectra_host::goerr::quote;
use spectra_host::hostcpu::{self, Ticks};
use spectra_host::outline::{Program, linux_argv, outline};
use spectra_host::process::{after_exec_path, parse_proc_args2};
use spectra_host::procstorm::{self, Details, Newest, Proc, Reading, Storm, Thresholds};

use super::config::Config;
use super::model::{Condition, SpawnCommand, SpawnParent, SpawnState};
use super::platform::HostSys;

/// `USER_HZ`, the unit of utime/stime and starttime in `/proc/<pid>/stat`. 100 is assumed; it is
/// the value on every mainstream Linux build.
pub(super) const LINUX_CLOCK_TICKS: i64 = 100;

/// One process of the probe's table (Go's `SpawnProcess`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SpawnProcess {
    pub pid: i64,
    pub ppid: i64,
    /// The process group; 0 when unknown.
    pub pgid: i64,
    pub uid: i64,
    pub comm: String,
    /// The process start time; zero when the backend cannot read it, which leaves the process out
    /// of origin recording.
    pub start: GoTime,
}

/// Where the probe reads processes from (Go's `SpawnBackend`).
pub trait SpawnBackend: Send + Sync {
    fn list(&self) -> Result<Vec<SpawnProcess>, String>;
    fn argv(&self, pid: i64) -> Result<String, String>;
    /// The arguments with their boundaries; empty when unreadable.
    fn args(&self, pid: i64) -> Vec<String> {
        self.argv(pid).unwrap_or_default().split_whitespace().map(str::to_string).collect()
    }
    /// Who `pid` is; `comm` is its name in [`SpawnBackend::list`].
    fn program(&self, _pid: i64, comm: &str) -> Program {
        Program::from_kernel(comm)
    }
    /// The host's cumulative CPU ticks; `None` leaves a storm's system time unmeasured.
    fn cpu_ticks(&self) -> Option<Ticks> {
        None
    }
    /// The logical CPU count.
    fn cpus(&self) -> i64 {
        1
    }
    /// How many pids the kernel hands out before starting over.
    fn pid_cycle(&self) -> i64 {
        procstorm::DARWIN_PID_CYCLE
    }
    /// The per-user and the system-wide process limits (zero when unknown).
    fn limits(&self) -> (i64, i64);
    /// The working directories of `pids`, when this backend can read them (Go's optional
    /// `SpawnCwdReader`).
    fn cwds(&self, _cancel: &CancelToken, _pids: &[i64]) -> Option<BTreeMap<i64, String>> {
        None
    }
    /// How long a process must have lived before its argv and cwd are read; younger ones wait
    /// for a later probe. Not in Go.
    fn detail_min_age(&self) -> Duration {
        Duration::ZERO
    }
}

/// The macOS [`SpawnBackend::detail_min_age`]: a just-spawned process may already be exiting,
/// and asking the kernel for its cwd vnode then is the path a macOS kernel panic took (#1293).
pub const DARWIN_DETAIL_MIN_AGE: Duration = Duration::from_secs(2);

/// The probe's state between ticks (Go's `spawnTracker`, without its unread history of probes).
#[derive(Default)]
pub(super) struct SpawnTracker {
    previous: Option<BTreeSet<i64>>,
    at: Option<Timestamp>,
    warn_streak: i64,
    /// When the last eslogger window that a probe has counted ended.
    window: Option<Timestamp>,
    /// Whether this probe's rate is high only because of a window that an earlier probe counted.
    repeated: bool,
    pub(super) argv: Option<BTreeMap<i64, String>>,
    cpu: hostcpu::Sampler,
    newest: Option<Newest>,
    storm: StormTracker,
}

/// A process storm between probes: when it was first seen, and how many probes in a row had it.
#[derive(Default)]
struct StormTracker {
    last: Option<Storm>,
    seen: i64,
    missed: i64,
}

/// It is a storm after this many probes in a row: a short burst is not one.
const STORM_PROBES: i64 = 2;
/// A storm not seen for this many probes has ended, as its alert clears then.
const STORM_GONE: i64 = 3;

impl StormTracker {
    /// Folds in one probe's finding and answers with it from the [`STORM_PROBES`]th in a row on; it
    /// keeps the start an earlier probe saw.
    fn update(&mut self, found: Option<Storm>, at: Timestamp) -> Option<Storm> {
        let Some(mut storm) = found else {
            self.seen = 0;
            self.missed += 1;
            if self.missed >= STORM_GONE {
                self.last = None;
            }
            return None;
        };
        self.missed = 0;
        self.seen += 1;
        let first = self.last.as_ref().filter(|l| l.same_job(&storm)).map_or(at, |l| l.since.instant);
        if storm.since.is_zero() || first < storm.since.instant {
            storm.since = GoTime::utc(first);
            storm.write_detail(at);
        }
        self.last = Some(storm.clone());
        (self.seen >= STORM_PROBES).then_some(storm)
    }
}

struct BackendDetails<'a>(&'a dyn SpawnBackend);

impl Details for BackendDetails<'_> {
    fn argv(&self, pid: i64) -> Vec<String> {
        self.0.args(pid)
    }

    fn program(&self, pid: i64, comm: &str) -> Program {
        self.0.program(pid, comm)
    }

    fn cwd(&self, pid: i64) -> String {
        self.0.cwds(&CancelToken::new(), &[pid]).and_then(|mut c| c.remove(&pid)).unwrap_or_default()
    }
}

impl SpawnTracker {
    pub(super) fn update(&mut self, at: GoTime, processes: &[SpawnProcess], uid: i64, uid_limit: i64, total_limit: i64) -> SpawnState {
        let mut current = BTreeSet::new();
        let mut s = SpawnState { at, uid, uid_limit, total_limit, ..SpawnState::default() };
        for p in processes {
            if p.pid <= 0 {
                continue;
            }
            current.insert(p.pid);
            if p.uid == uid {
                s.procs_uid += 1;
            }
            if let Some(prev) = &self.previous
                && !prev.contains(&p.pid)
            {
                s.delta += 1;
            }
        }
        s.procs_total = i64::try_from(current.len()).unwrap_or(i64::MAX);
        if let (Some(_), Some(prev_at)) = (&self.previous, self.at) {
            let elapsed = super::sustained::diff(at.instant, prev_at);
            if elapsed > 0 {
                s.new_per_sec = s.delta as f64 / go_seconds(elapsed);
            }
        }
        self.previous = Some(current);
        self.at = Some(at.instant);
        s
    }

    /// Looks for a process storm in the same listing ([`procstorm`]) and sets `state.storm`. The
    /// system time is the host's since the probe before.
    pub(super) fn find_storm(&mut self, cfg: &Config, state: &mut SpawnState, processes: &[SpawnProcess], b: &dyn SpawnBackend) {
        let cpu = self.cpu.observe(b.cpu_ticks());
        let rows: Vec<Proc> = processes.iter().map(storm_row).collect();
        let newest = procstorm::newest(&rows, state.at.instant);
        let before = std::mem::replace(&mut self.newest, newest);
        let reading = Reading {
            procs: &rows,
            now: state.at.instant,
            cpus: b.cpus(),
            system_pct: cpu.map(|c| 100.0 * c.system),
            measured_rate: before.zip(newest).map(|(a, z)| procstorm::rate_between(a, z, b.pid_cycle())),
            pid_cycle: b.pid_cycle(),
            user_limit: state.uid_limit,
        };
        let details = BackendDetails(b);
        let details = cfg.spawn.details.then_some(&details as &dyn Details);
        let found = procstorm::assess(&reading, &Thresholds::default()).map(|f| f.describe(details));
        state.storm = self.storm.update(found, state.at.instant);
    }
}

fn count(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

fn storm_row(p: &SpawnProcess) -> Proc {
    Proc {
        pid: p.pid,
        ppid: p.ppid,
        pgid: p.pgid,
        uid: p.uid,
        command: p.comm.clone(),
        start: (!p.start.is_zero()).then_some(p.start.instant),
    }
}

impl SpawnTracker {
    /// Raises the probe's rate to that of the last eslogger window, given with the time it ended.
    /// Many probes see the same window, which counts once towards the warning's streak.
    pub(super) fn add_window(&mut self, cfg: &Config, state: &mut SpawnState, window: Option<(GoTime, f64)>) {
        self.repeated = false;
        let Some((ended, rate)) = window else { return };
        let seen = self.window.replace(ended.instant) == Some(ended.instant);
        self.repeated = seen && state.new_per_sec < cfg.spawn.rate_warn;
        state.new_per_sec = state.new_per_sec.max(rate);
    }
}

/// Go's `Duration.Seconds`: whole seconds plus the fraction, which rounds differently from one
/// division of the total.
pub(super) fn go_seconds(nanos: i64) -> f64 {
    (nanos / 1_000_000_000) as f64 + (nanos % 1_000_000_000) as f64 / 1e9
}

/// The conditions a probe trips (Go's `evaluateSpawn`).
pub(super) fn evaluate_spawn(cfg: &Config, tracker: &mut SpawnTracker, state: &SpawnState) -> Vec<Condition> {
    let mut out = Vec::new();
    if state.new_per_sec >= cfg.spawn.rate_warn {
        tracker.warn_streak += i64::from(!tracker.repeated);
    } else {
        tracker.warn_streak = 0;
    }
    if state.new_per_sec >= cfg.spawn.rate_critical {
        out.push(Condition::new("spawn.rate", "critical", "Process spawn rate is critical", ""));
    } else if tracker.warn_streak >= 2 {
        out.push(Condition::new("spawn.rate", "warn", "Process spawn rate is high", ""));
    }
    let uid = pct_severity(state.procs_uid, state.uid_limit, cfg.spawn.uid_warn_pct, cfg.spawn.uid_critical_pct);
    if !uid.is_empty() {
        out.push(Condition::new("procs.uid", uid, "User process limit is near exhaustion", ""));
    }
    let total = pct_severity(state.procs_total, state.total_limit, cfg.spawn.total_warn_pct, cfg.spawn.total_critical_pct);
    if !total.is_empty() {
        out.push(Condition::new("procs.total", total, "System process limit is near exhaustion", ""));
    }
    out
}

pub(super) fn pct_severity(count: i64, limit: i64, warn: f64, critical: f64) -> &'static str {
    if limit <= 0 {
        return "";
    }
    let pct = 100.0 * count as f64 / limit as f64;
    if pct >= critical {
        "critical"
    } else if pct >= warn {
        "warn"
    } else {
        ""
    }
}

/// Fills `state`'s top parents and commands from the user's processes (Go's `attributeSpawn`).
pub(super) fn attribute_spawn(state: &mut SpawnState, processes: &[SpawnProcess], backend: &dyn SpawnBackend, read_argv: bool) {
    let by_pid: BTreeMap<i64, &SpawnProcess> = processes.iter().map(|p| (p.pid, p)).collect();
    let mut children: BTreeMap<i64, i64> = BTreeMap::new();
    let mut commands: BTreeMap<&str, i64> = BTreeMap::new();
    for p in processes.iter().filter(|p| p.uid == state.uid) {
        *children.entry(p.ppid).or_insert(0) += 1;
        *commands.entry(p.comm.as_str()).or_insert(0) += 1;
    }
    state.top_parents = children
        .into_iter()
        .filter(|(pid, _)| *pid > 0)
        .map(|(pid, count)| SpawnParent {
            pid,
            comm: by_pid.get(&pid).map(|p| p.comm.clone()).unwrap_or_default(),
            child_count: count,
            argv: String::new(),
        })
        .collect();
    state.top_parents.sort_by(|a, b| b.child_count.cmp(&a.child_count).then(a.pid.cmp(&b.pid)));
    state.top_parents.truncate(5);
    if read_argv {
        for parent in &mut state.top_parents {
            parent.argv = outline(&backend.program(parent.pid, &parent.comm), &backend.args(parent.pid));
        }
    }
    state.top_commands = commands.into_iter().map(|(comm, count)| SpawnCommand { comm: comm.to_string(), count }).collect();
    state.top_commands.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.comm.cmp(&b.comm)));
    state.top_commands.truncate(5);
}

/// Go's `truncateRunes`.
pub(super) fn truncate_runes(value: &str, max: usize) -> String {
    match value.char_indices().nth(max) {
        Some((i, _)) => value[..i].to_string(),
        None => value.to_string(),
    }
}

/// The one-line detail of a spawn alert (Go's `spawnDetail`).
pub(super) fn spawn_detail(s: &SpawnState) -> String {
    let mut detail = format!("{:.0} new/s; {} procs for uid {}", s.new_per_sec, s.procs_uid, s.uid);
    if let Some(p) = s.top_parents.first() {
        detail.push_str(&format!("; top parent: {} (pid {}, {} children) {}", p.comm, p.pid, p.child_count, quote(&p.argv)));
    }
    if !s.top_commands.is_empty() {
        let parts: Vec<String> = s.top_commands.iter().take(2).map(|c| format!("{}\u{d7}{}", c.comm, c.count)).collect();
        detail.push_str(&format!("; top: {}", parts.join(", ")));
    }
    truncate_runes(&detail, 300)
}

/// Go's `joinProcArgs2`: a `kern.procargs2` buffer (native-endian int32 argc, the exec path, NUL
/// padding, then argc NUL-terminated arguments) as the arguments joined by spaces.
pub fn join_proc_args2(raw: &[u8]) -> Result<String, String> {
    if raw.len() < 4 {
        return Err("short response".to_string());
    }
    let argc = i32::from_ne_bytes([raw[0], raw[1], raw[2], raw[3]]);
    if argc <= 0 {
        return Ok(String::new());
    }
    let mut b = after_exec_path(&raw[4..]).ok_or("missing executable terminator")?;
    let mut out = String::new();
    let mut n = 0;
    while !b.is_empty() && n < argc {
        let Some(end) = b.iter().position(|&c| c == 0) else { break };
        if n > 0 {
            out.push(' ');
        }
        out.push_str(&String::from_utf8_lossy(&b[..end]));
        b = &b[end + 1..];
        n += 1;
    }
    Ok(out)
}

/// Go's `linuxStart`: the `starttime` field of `/proc/<pid>/stat` (clock ticks since boot; the
/// fields begin at the state, so it is `fields[19]`) as wall time; zero when unknown.
pub(super) fn linux_start(fields: &[&str], btime: Option<Timestamp>) -> GoTime {
    let Some(btime) = btime else { return GoTime::zero() };
    let Some(ticks) = fields.get(19).and_then(|f| f.parse::<i64>().ok()).filter(|t| *t >= 0) else { return GoTime::zero() };
    let nanos = ticks.saturating_mul(1_000_000_000 / LINUX_CLOCK_TICKS);
    GoTime::utc(super::sustained::add(btime, nanos))
}

/// Go's `parseBtime`: the boot time from the `btime` line of `/proc/stat`.
pub(super) fn parse_btime(data: &str) -> Option<Timestamp> {
    for line in data.split('\n') {
        if let Some(rest) = line.strip_prefix("btime ") {
            return rest.trim().parse::<i64>().ok().filter(|s| *s > 0).and_then(|s| Timestamp::from_second(s).ok());
        }
    }
    None
}

/// Reads the boot time until a read succeeds, then keeps it: btime can drift by about a second
/// between reads, which would shift every start time and split lifetimes. A failed read is
/// retried on the next call and warned about once (Go's `bootTimer`).
pub(super) struct BootTimer {
    read: Box<dyn Fn() -> Result<String, String> + Send + Sync>,
    log: Arc<dyn Logger>,
    state: Mutex<(Option<Timestamp>, bool)>,
}

impl BootTimer {
    pub(super) fn new(read: Box<dyn Fn() -> Result<String, String> + Send + Sync>, log: Arc<dyn Logger>) -> BootTimer {
        BootTimer { read, log, state: Mutex::new((None, false)) }
    }

    pub(super) fn get(&self) -> Option<Timestamp> {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if st.0.is_some() {
            return st.0;
        }
        let mut err = None;
        match (self.read)() {
            Ok(data) => {
                st.0 = parse_btime(&data);
                if st.0.is_none() {
                    err = Some("no btime line in /proc/stat".to_string());
                }
            }
            Err(e) => err = Some(e),
        }
        if let Some(e) = err
            && !st.1
        {
            st.1 = true;
            self.log
                .warn("spawn probe cannot read boot time; process start times are unavailable until it can", &[("error", Value::from(e))]);
        }
        st.0
    }
}

/// Reads processes from `/proc` (Go's `spawn_linux.go`), through the filesystem seam.
pub struct LinuxBackend {
    fs: Arc<dyn Fs>,
    sys: Arc<dyn HostSys>,
    boot: BootTimer,
}

impl LinuxBackend {
    pub fn new(fs: Arc<dyn Fs>, sys: Arc<dyn HostSys>, log: Arc<dyn Logger>) -> LinuxBackend {
        let reader = Arc::clone(&fs);
        let read = Box::new(move || {
            reader.read(Path::new("/proc/stat")).map(|b| String::from_utf8_lossy(&b).into_owned()).map_err(|e| e.to_string())
        });
        LinuxBackend { fs, sys, boot: BootTimer::new(read, log) }
    }

    fn read_process(&self, pid: i64, btime: Option<Timestamp>) -> Result<SpawnProcess, String> {
        let base = format!("/proc/{pid}");
        let stat = self.fs.read(Path::new(&format!("{base}/stat"))).map_err(|e| format!("read stat pid {pid}: {e}"))?;
        let text = String::from_utf8_lossy(&stat);
        let (left, right) = (text.find('('), text.rfind(')'));
        let (Some(left), Some(right)) = (left, right) else { return Err(format!("invalid stat pid {pid}")) };
        if right <= left {
            return Err(format!("invalid stat pid {pid}"));
        }
        let fields: Vec<&str> = text[right + 1..].split_whitespace().collect();
        if fields.len() < 2 {
            return Err(format!("short stat pid {pid}"));
        }
        let ppid = fields[1].parse::<i64>().map_err(|e| format!("ppid pid {pid}: {e}"))?;
        let status = self.fs.read(Path::new(&format!("{base}/status"))).map_err(|e| format!("read status pid {pid}: {e}"))?;
        let uid = String::from_utf8_lossy(&status)
            .split('\n')
            .find(|l| l.starts_with("Uid:"))
            .and_then(|l| l.split_whitespace().nth(1).and_then(|v| v.parse::<i64>().ok()))
            .filter(|u| *u >= 0)
            .ok_or_else(|| format!("invalid uid pid {pid}"))?;
        let pgid = fields.get(2).and_then(|f| f.parse().ok()).unwrap_or(0);
        Ok(SpawnProcess { pid, ppid, pgid, uid, comm: text[left + 1..right].to_string(), start: linux_start(&fields, btime) })
    }
}

impl SpawnBackend for LinuxBackend {
    fn list(&self) -> Result<Vec<SpawnProcess>, String> {
        let entries = self.fs.read_dir(Path::new("/proc")).map_err(|e| format!("read /proc: {e}"))?;
        let mut out = Vec::with_capacity(entries.len());
        for entry in entries {
            let Ok(pid) = entry.name.parse::<i64>() else { continue };
            if pid <= 0 || entry.file_type != spectra_base::fs::FileType::Dir {
                continue;
            }
            if let Ok(p) = self.read_process(pid, self.boot.get()) {
                out.push(p);
            }
        }
        Ok(out)
    }

    fn argv(&self, pid: i64) -> Result<String, String> {
        let b = self.fs.read(Path::new(&format!("/proc/{pid}/cmdline"))).map_err(|e| format!("cmdline pid {pid}: {e}"))?;
        Ok(String::from_utf8_lossy(&b).replace('\0', " ").trim().to_string())
    }

    fn args(&self, pid: i64) -> Vec<String> {
        linux_argv(self.fs.as_ref(), pid)
    }

    fn program(&self, pid: i64, comm: &str) -> Program {
        Program::from_linux(self.fs.as_ref(), pid, comm)
    }

    fn cpu_ticks(&self) -> Option<Ticks> {
        hostcpu::read(Kind::Linux, self.fs.as_ref())
    }

    fn cpus(&self) -> i64 {
        count(self.sys.ncpu())
    }

    fn pid_cycle(&self) -> i64 {
        procstorm::linux_pid_cycle(self.fs.as_ref())
    }

    fn limits(&self) -> (i64, i64) {
        let uid = self.sys.nproc_limit().unwrap_or(0);
        let total = self
            .fs
            .read(Path::new("/proc/sys/kernel/threads-max"))
            .ok()
            .and_then(|b| String::from_utf8_lossy(&b).trim().parse::<i64>().ok())
            .unwrap_or(0);
        (uid, total)
    }

    /// `readlink /proc/<pid>/cwd`, keeping a ` (deleted)` suffix.
    fn cwds(&self, _cancel: &CancelToken, pids: &[i64]) -> Option<BTreeMap<i64, String>> {
        let mut out = BTreeMap::new();
        for pid in pids {
            if let Ok(d) = self.fs.read_link(Path::new(&format!("/proc/{pid}/cwd")))
                && !d.as_os_str().is_empty()
            {
                out.insert(*pid, d.to_string_lossy().into_owned());
            }
        }
        Some(out)
    }
}

/// Reads processes from the macOS kernel (Go's `spawn_darwin.go`), through [`HostSys`]. It
/// forks nothing.
pub struct DarwinBackend {
    sys: Arc<dyn HostSys>,
}

impl DarwinBackend {
    pub fn new(sys: Arc<dyn HostSys>) -> DarwinBackend {
        DarwinBackend { sys }
    }
}

impl SpawnBackend for DarwinBackend {
    fn list(&self) -> Result<Vec<SpawnProcess>, String> {
        let rows = self.sys.darwin_processes().map_err(|e| format!("kern.proc.all: {e}"))?;
        Ok(rows
            .into_iter()
            .map(|r| {
                let start = if r.known {
                    Timestamp::new(r.start_sec, i32::try_from(r.start_usec.saturating_mul(1000)).unwrap_or(0))
                        .map_or_else(|_| GoTime::zero(), GoTime::utc)
                } else {
                    GoTime::zero()
                };
                SpawnProcess { pid: r.pid, ppid: r.ppid, pgid: r.pgid, uid: r.uid, comm: r.comm, start }
            })
            .collect())
    }

    fn argv(&self, pid: i64) -> Result<String, String> {
        let raw = self.sys.darwin_procargs2(pid).map_err(|e| format!("kern.procargs2 pid {pid}: {e}"))?;
        join_proc_args2(&raw).map_err(|e| format!("kern.procargs2 pid {pid}: {e}"))
    }

    fn args(&self, pid: i64) -> Vec<String> {
        self.sys.darwin_procargs2(pid).and_then(|raw| parse_proc_args2(&raw)).unwrap_or_default()
    }

    fn cpu_ticks(&self) -> Option<Ticks> {
        self.sys.darwin_cpu_ticks()
    }

    fn cpus(&self) -> i64 {
        count(self.sys.ncpu())
    }

    fn limits(&self) -> (i64, i64) {
        self.sys.darwin_proc_limits()
    }

    /// Each pid's `PROC_PIDVNODEPATHINFO`, skipping pids that are gone or unreadable. Go ran one
    /// `lsof -a -d cwd -p <pids>`; a fork per probe that walked the kernel's process table was
    /// dropped after #1293.
    fn cwds(&self, cancel: &CancelToken, pids: &[i64]) -> Option<BTreeMap<i64, String>> {
        let mut out = BTreeMap::new();
        for &pid in pids {
            if cancel.is_cancelled() {
                break;
            }
            if let Ok(dir) = self.sys.darwin_cwd(pid)
                && !dir.is_empty()
            {
                out.insert(pid, dir);
            }
        }
        Some(out)
    }

    fn detail_min_age(&self) -> Duration {
        DARWIN_DETAIL_MIN_AGE
    }
}

/// The backend for `os` over the host's seams (Go's `newSpawnBackend`).
pub fn new_spawn_backend(os: Kind, fs: Arc<dyn Fs>, sys: Arc<dyn HostSys>, log: Arc<dyn Logger>) -> Option<Arc<dyn SpawnBackend>> {
    match os.resolve() {
        Kind::Linux => Some(Arc::new(LinuxBackend::new(fs, sys, log))),
        Kind::Darwin => Some(Arc::new(DarwinBackend::new(sys))),
        Kind::Unknown => None,
    }
}
