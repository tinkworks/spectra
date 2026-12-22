//! A process storm: one job that starts processes without end, or holds so many that the user's
//! process limit is near. Each process can live too short to show in a list by CPU, so the
//! machine only looks busy; this reads the whole table at once instead and names the job.
//!
//! [`assess`] needs one process listing. Kernels hand out pids in order (macOS up to
//! 99,999, Linux up to `pid_max`, both then starting over), so the pids and start times of the
//! processes still alive say how many were started between them, the ones already gone included.
//! That is a lower bound when nothing that started lately is still alive, so a caller can add a
//! rate it measured between two moments ([`rate_between`]); a load report does so, and waits for
//! it, only when all but the rate looks like a storm ([`needs_rate`]).
//!
//! It reports a storm for either of:
//! - many processes: one process group has at least [`Thresholds::processes`] (more on a host with
//!   many CPUs), or one command of one user twice as many, and either half of them started in
//!   the last minute (so a server's long-lived workers don't count) or they are half of what a
//!   user near the process limit runs;
//! - churn: new processes at [`Thresholds::rate_per_cpu`] per CPU, system time at
//!   [`Thresholds::system_pct`] of the host, and one group or command with more processes at once
//!   than a parallel build has jobs for. A build has at most one or two of the three.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use spectra_base::fs::Fs;
use spectra_base::gojson::{self, GoTime};

/// The pids macOS hands out before it starts over (`PID_MAX`, less the ones it never reuses).
pub const DARWIN_PID_CYCLE: i64 = 99_900;
/// Linux's default `kernel.pid_max`, for when it can't be read.
pub const LINUX_PID_CYCLE: i64 = 32_768;

const SECOND: i128 = 1_000_000_000;
/// The new-process rate covers at least this long.
const RATE_WINDOW: i128 = 5 * SECOND;
/// How far back the pid of a later process can lie without the counter having started over.
const OUT_OF_ORDER: i64 = 1_000;
/// A process younger than this counts as new.
const YOUNG: i128 = 60 * SECOND;
/// A process younger than this may already be exiting. Asking macOS for its working directory then
/// is the path a kernel panic took (#1293), so its details are not read.
const DETAIL_MIN_AGE: i128 = 2 * SECOND;
/// How many members are asked for a working directory when the parent has none.
const CWD_TRIES: usize = 4;
/// The share of the per-user limit from which a storm is critical, and from which age stops
/// mattering for one group that holds half of the user's processes.
const LIMIT_CRITICAL_PCT: f64 = 50.0;
const LIMIT_NEAR_PCT: f64 = 40.0;

pub const SIGNAL_PROCESSES: &str = "many_processes";
pub const SIGNAL_RATE: &str = "spawn_rate";
pub const SIGNAL_SYSTEM: &str = "system_time";

pub const BY_GROUP: &str = "process_group";
pub const BY_COMMAND: &str = "command";

/// One row of the process table.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Proc {
    pub pid: i64,
    pub ppid: i64,
    /// 0 when unknown.
    pub pgid: i64,
    pub uid: i64,
    pub command: String,
    /// `None` when unknown.
    pub start: Option<Timestamp>,
}

/// What [`assess`] judges.
#[derive(Clone, Copy, Debug)]
pub struct Reading<'a> {
    pub procs: &'a [Proc],
    pub now: Timestamp,
    pub cpus: i64,
    /// System time as a percentage of the whole host over a recent window; `None` when it was not
    /// measured, which leaves churn unjudged.
    pub system_pct: Option<f64>,
    /// New processes per second measured between two moments, if it was.
    pub measured_rate: Option<f64>,
    /// How many pids the kernel hands out before starting over.
    pub pid_cycle: i64,
    /// The per-user process limit, 0 when unknown or unlimited.
    pub user_limit: i64,
}

/// When a job is a storm.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Thresholds {
    /// Living processes of one group, or half of one command's; a host with more than 25 CPUs needs 20 per CPU.
    pub processes: i64,
    /// New processes per second and CPU.
    pub rate_per_cpu: f64,
    /// System time, percent of the host.
    pub system_pct: f64,
}

impl Default for Thresholds {
    /// Measured on a busy 16-CPU Mac, 2026-12-22, from the pids handed out and `HOST_CPU_LOAD_INFO`
    /// over 2 s: with other builds running, 270 to 1,520 new processes/s and 9 to 21% system time;
    /// with 90 shells that each run `/usr/bin/true` in a loop beside them, 6,900/s and 70%.
    fn default() -> Self {
        Thresholds { processes: 500, rate_per_cpu: 150.0, system_pct: 40.0 }
    }
}

impl Thresholds {
    fn many(&self, cpus: i64) -> i64 {
        self.processes.max(20 * cpus)
    }

    /// More at once than a parallel build runs: `make -j<cpus>` holds about four per job.
    fn churning(cpus: i64) -> i64 {
        (6 * cpus).max(64)
    }
}

/// The oldest living parent of a storm's processes.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Parent {
    pub pid: i64,
    pub command: String,
    pub started_at: GoTime,
    /// The part of it that may be shown, see [`outline`]; absent when unreadable.
    #[serde(skip_serializing_if = "gojson::is_empty")]
    pub command_line: String,
}

/// A process storm, as `spectra load --json` and an alert carry it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Storm {
    /// `warn`, or `critical` once the user has half of the processes the limit allows.
    pub severity: String,
    /// One sentence with everything below.
    pub detail: String,
    /// `many_processes`, `spawn_rate`, `system_time`: the thresholds crossed.
    #[serde(deserialize_with = "gojson::null_as_zero")]
    pub signals: Vec<String>,
    /// What the processes have in common: `process_group` or `command`.
    pub by: String,
    /// Present when `by` is `process_group`.
    #[serde(skip_serializing_if = "gojson::is_empty")]
    pub pgid: i64,
    /// The command, or the most frequent one of the group.
    pub command: String,
    pub uid: i64,
    /// How many are alive.
    pub processes: i64,
    /// New processes per second on the whole host, the ones that already ended included. Linux
    /// counts threads too.
    pub new_per_sec: f64,
    /// System time, percent of the whole host.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_pct: Option<f64>,
    /// The start of the oldest process counted, or when the daemon first saw the storm: it has run
    /// at least this long.
    pub since: GoTime,
    /// Absent when every parent has ended.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<Parent>,
    /// The parent's working directory, or else a member's; absent when unreadable.
    #[serde(skip_serializing_if = "gojson::is_empty")]
    pub cwd: String,
    /// Every process of the user, and the most the user may have (0 when unknown).
    pub user_processes: i64,
    pub user_limit: i64,
}

/// Reads what a listing leaves out, for the one or few processes a storm names.
pub trait Details {
    fn argv(&self, pid: i64) -> Vec<String>;
    /// Empty when unreadable.
    fn cwd(&self, pid: i64) -> String;
}

/// The argv of a Linux process, from `/proc/<pid>/cmdline`.
pub fn linux_argv(fs: &dyn Fs, pid: i64) -> Vec<String> {
    let Ok(data) = fs.read(Path::new(&format!("/proc/{pid}/cmdline"))) else { return Vec::new() };
    let text = String::from_utf8_lossy(&data);
    let text = text.trim_end_matches('\0');
    if text.is_empty() { Vec::new() } else { text.split('\0').map(str::to_string).collect() }
}

/// Programs whose first argument is a subcommand when it is a plain word.
const WITH_SUBCOMMAND: &[&str] = &[
    "brew", "bun", "bundle", "cargo", "docker", "gh", "git", "go", "gradle", "gradlew", "just", "kubectl", "make", "npm", "npx", "pnpm",
    "rustup", "spectra", "swift", "uv", "yarn",
];

/// What of a command line may be shown, stored and sent: the program, its subcommand, the paths
/// that are arguments of their own, and how many arguments are left out. Any other argument can hold
/// a secret, and so can a path that follows a flag. `name` stands in for an `argv[0]` that is no
/// plain path, as a process can put anything there.
pub fn outline(name: &str, argv: &[String]) -> String {
    let Some(program) = argv.first() else { return String::new() };
    let plain = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || "/._-".contains(c));
    let mut shown = vec![if plain(program) { program.as_str() } else { name }];
    let base = program.rsplit('/').next().unwrap_or_default();
    for (i, pair) in argv.windows(2).enumerate() {
        let (before, arg) = (&pair[0], pair[1].as_str());
        let word = i == 0 && WITH_SUBCOMMAND.contains(&base) && arg.len() <= 20 && arg.starts_with(|c: char| c.is_ascii_lowercase());
        let subcommand = word && arg.chars().all(|c| c.is_ascii_lowercase() || c == '-');
        let path = ["/", "./", "../"].iter().any(|p| arg.starts_with(p)) && plain(arg) && (i == 0 || !before.starts_with('-'));
        if subcommand || path {
            shown.push(arg);
        }
    }
    let hidden = argv.len() - shown.len();
    let line: String = shown.join(" ").chars().take(200).collect();
    match hidden {
        0 => line,
        1 => format!("{line} (1 more argument)"),
        n => format!("{line} ({n} more arguments)"),
    }
}

/// Linux's `kernel.pid_max`, or its default when it can't be read.
pub fn linux_pid_cycle(fs: &dyn Fs) -> i64 {
    let max = fs.read(Path::new("/proc/sys/kernel/pid_max")).ok().and_then(|b| String::from_utf8_lossy(&b).trim().parse().ok());
    max.unwrap_or(LINUX_PID_CYCLE)
}

/// Judges one listing. The answer has no command line, folder or `detail` yet: see
/// [`Storm::describe`].
pub fn assess(r: &Reading<'_>, t: &Thresholds) -> Option<Found> {
    let new_per_sec = r.measured_rate.unwrap_or(0.0).max(new_per_sec(r));
    let groups = Groups::of(r);
    let many = groups.many(r, t);
    let system = r.system_pct.is_some_and(|p| p >= t.system_pct);
    let fast = new_per_sec >= t.rate_per_cpu * r.cpus.max(1) as f64;
    let (key, members) = match many {
        Some(found) => found,
        None if fast && system => groups.churning(r)?,
        None => return None,
    };
    let signals = [(many.is_some(), SIGNAL_PROCESSES), (fast, SIGNAL_RATE), (system, SIGNAL_SYSTEM)];
    let oldest = members.iter().filter_map(|p| p.start).min();
    let user_processes = groups.of_user(key.uid());
    let critical = pct(user_processes, r.user_limit) >= LIMIT_CRITICAL_PCT;
    let storm = Storm {
        severity: if critical { "critical" } else { "warn" }.to_string(),
        signals: signals.into_iter().filter(|(on, _)| *on).map(|(_, s)| s.to_string()).collect(),
        by: if matches!(key, Key::Group(..)) { BY_GROUP } else { BY_COMMAND }.to_string(),
        pgid: if let Key::Group(_, pgid) = key { pgid } else { 0 },
        command: commonest(members),
        uid: key.uid(),
        processes: count(members.len()),
        new_per_sec: new_per_sec.round(),
        system_pct: r.system_pct,
        since: oldest.map_or_else(GoTime::zero, GoTime::utc),
        parent: oldest_parent(r.procs, members),
        user_processes,
        user_limit: r.user_limit,
        ..Storm::default()
    };
    // The oldest first: the least likely to be gone, or on its way out, when asked for its folder.
    let mut asked: Vec<(Timestamp, i64)> = members.iter().filter_map(|p| Some((p.start?, p.pid))).collect();
    asked.sort_unstable();
    asked.truncate(CWD_TRIES);
    Some(Found { storm, asked, now: r.now })
}

/// The newest process of a listing made at `at`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Newest {
    pub at: Timestamp,
    pub start: Timestamp,
    pub pid: i64,
}

pub fn newest(procs: &[Proc], at: Timestamp) -> Option<Newest> {
    let (start, pid) = procs.iter().filter_map(|p| Some((p.start?, p.pid))).max()?;
    Some(Newest { at, start, pid })
}

/// New processes per second between two listings: the pids handed out from the newest process of
/// one to the newest of the other, over the longer of the time between the listings and the time
/// between the two starts. The first alone counts a burst right; the second is longer when the
/// first listing's newest process was already old, and pids handed out before that listing count.
pub fn rate_between(from: Newest, to: Newest, pid_cycle: i64) -> f64 {
    let (listings, starts) = (nanos_between(from.at, to.at), nanos_between(from.start, to.start));
    if listings <= 0 || starts <= 0 {
        return 0.0;
    }
    step(from.pid, to.pid, pid_cycle).max(0) as f64 * SECOND as f64 / listings.max(starts) as f64
}

/// Whether measuring the rate can turn `r`, which is no storm yet, into one.
pub fn needs_rate(r: &Reading<'_>, t: &Thresholds) -> bool {
    r.system_pct.is_some_and(|p| p >= t.system_pct) && Groups::of(r).churning(r).is_some()
}

/// A storm before its details are read.
#[derive(Clone, Debug)]
pub struct Found {
    pub storm: Storm,
    asked: Vec<(Timestamp, i64)>,
    now: Timestamp,
}

impl Found {
    /// Reads the parent's command line and the folder, and writes the sentence. `None` leaves
    /// both out.
    pub fn describe(self, details: Option<&dyn Details>) -> Storm {
        let Found { mut storm, asked, now } = self;
        if let Some(d) = details {
            let old_enough = |start: Timestamp| nanos_between(start, now) >= DETAIL_MIN_AGE;
            if let Some(p) = storm.parent.as_mut().filter(|p| old_enough(p.started_at.instant)) {
                p.command_line = outline(&p.command, &d.argv(p.pid));
                storm.cwd = d.cwd(p.pid);
            }
            for (_, pid) in asked.into_iter().filter(|(start, _)| old_enough(*start)) {
                if !storm.cwd.is_empty() {
                    break;
                }
                storm.cwd = d.cwd(pid);
            }
        }
        storm.write_detail(now);
        storm
    }
}

impl Storm {
    /// Whether `other` is the same job seen at another time.
    pub fn same_job(&self, other: &Storm) -> bool {
        self.uid == other.uid && self.by == other.by && self.pgid == other.pgid && (self.pgid != 0 || self.command == other.command)
    }

    /// Writes `detail` from the other fields.
    pub fn write_detail(&mut self, now: Timestamp) {
        let place = if self.by == BY_GROUP { format!(" in process group {}", self.pgid) } else { String::new() };
        let mut s = format!("{} living processes{place}, mostly {}", self.processes, self.command);
        if self.by == BY_COMMAND {
            s = format!("{} living processes named {}", self.processes, self.command);
        }
        s += &format!("; {:.0} new processes/s", self.new_per_sec);
        if let Some(p) = self.system_pct {
            s += &format!("; {p:.0}% of the CPU is system time");
        }
        if !self.since.is_zero() {
            s += &format!("; for at least {}", ago(nanos_between(self.since.instant, now)));
        }
        s += &format!("; user {} has {} processes", self.uid, self.user_processes);
        if self.user_limit > 0 {
            s += &format!(" of {} allowed ({:.0}%)", self.user_limit, pct(self.user_processes, self.user_limit));
        }
        match &self.parent {
            Some(p) => {
                s += &format!("; oldest living parent {} (pid {}", p.command, p.pid);
                if !p.started_at.is_zero() {
                    s += &format!(", started {} ago", ago(nanos_between(p.started_at.instant, now)));
                }
                s += ")";
                if !p.command_line.is_empty() {
                    s += &format!(": {}", p.command_line);
                }
            }
            None => s += "; every parent has ended",
        }
        if !self.cwd.is_empty() {
            s += &format!("; in {}", self.cwd);
        }
        // Names and folders are what the process chose: no line break or escape sequence gets out.
        self.detail = s.replace(char::is_control, "?");
    }
}

fn pct(n: i64, limit: i64) -> f64 {
    if limit > 0 { 100.0 * n as f64 / limit as f64 } else { 0.0 }
}

fn count(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

fn nanos_between(from: Timestamp, to: Timestamp) -> i128 {
    to.as_nanosecond() - from.as_nanosecond()
}

fn ago(nanos: i128) -> String {
    let secs = (nanos / SECOND).max(0);
    match secs {
        0..=119 => format!("{secs} s"),
        120..=7199 => format!("{} min", secs / 60),
        _ => format!("{} h", secs / 3600),
    }
}

/// What a storm's processes have in common, with their uid.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Key<'a> {
    Group(i64, i64),
    Command(i64, &'a str),
}

impl Key<'_> {
    fn uid(self) -> i64 {
        match self {
            Key::Group(uid, _) | Key::Command(uid, _) => uid,
        }
    }
}

type Members<'a> = Vec<&'a Proc>;

struct Groups<'a> {
    /// Largest first; a group before a command of the same size, as it names one job.
    ranked: Vec<(Key<'a>, Members<'a>)>,
    users: HashMap<i64, i64>,
}

impl<'a> Groups<'a> {
    fn of(r: &Reading<'a>) -> Groups<'a> {
        let mut by: HashMap<Key<'a>, Members<'a>> = HashMap::new();
        let mut users = HashMap::new();
        for p in r.procs {
            *users.entry(p.uid).or_insert(0) += 1;
            // Linux kernel threads, and rows whose details could not be read, have no group.
            if p.pgid > 0 {
                by.entry(Key::Group(p.uid, p.pgid)).or_default().push(p);
                by.entry(Key::Command(p.uid, &p.command)).or_default().push(p);
            }
        }
        // Any storm is at least this large, so the rest need no sorting.
        let floor = usize::try_from(Thresholds::churning(r.cpus)).unwrap_or(usize::MAX);
        let mut ranked: Vec<_> = by.into_iter().filter(|(_, m)| m.len() >= floor).collect();
        ranked.sort_by(|(a, x), (b, y)| y.len().cmp(&x.len()).then(a.cmp(b)));
        Groups { ranked, users }
    }

    fn of_user(&self, uid: i64) -> i64 {
        self.users.get(&uid).copied().unwrap_or(0)
    }

    /// The largest that passes `ok`, preferring a process group that has at least half as many.
    fn pick(&self, ok: impl Fn(&Key<'a>, &Members<'a>) -> bool) -> Option<(Key<'a>, &Members<'a>)> {
        let passing: Vec<_> = self.ranked.iter().filter(|(k, m)| ok(k, m)).collect();
        let (key, members) = passing.first()?;
        let group = passing.iter().find(|(k, m)| matches!(k, Key::Group(..)) && 2 * m.len() >= members.len());
        Some(group.map_or((*key, members), |(k, m)| (*k, m)))
    }

    fn many(&self, r: &Reading<'_>, t: &Thresholds) -> Option<(Key<'a>, &Members<'a>)> {
        self.pick(|k, m| {
            let user = self.of_user(k.uid());
            let near_limit = pct(user, r.user_limit) >= LIMIT_NEAR_PCT && 2 * count(m.len()) >= user;
            // The compilers of many builds share a name, so a name alone needs twice as many.
            let need = if matches!(k, Key::Group(..)) { 1 } else { 2 } * t.many(r.cpus);
            count(m.len()) >= need && (near_limit || 2 * young(m, r.now) >= m.len())
        })
    }

    fn churning(&self, r: &Reading<'_>) -> Option<(Key<'a>, &Members<'a>)> {
        // A quarter: the loops that start the processes can be long-lived.
        self.pick(|_, m| 4 * young(m, r.now) >= m.len())
    }
}

fn young(members: &[&Proc], now: Timestamp) -> usize {
    members.iter().filter(|p| p.start.is_some_and(|s| nanos_between(s, now) < YOUNG)).count()
}

fn commonest(members: &[&Proc]) -> String {
    let mut n: BTreeMap<&str, usize> = BTreeMap::new();
    for p in members {
        *n.entry(&p.command).or_default() += 1;
    }
    n.into_iter().max_by_key(|(_, n)| *n).map_or_else(String::new, |(c, _)| c.to_string())
}

/// The oldest process that is a member and has members as children; else the oldest living parent
/// outside. pid 1 only adopted them.
fn oldest_parent(procs: &[Proc], members: &[&Proc]) -> Option<Parent> {
    let parents: std::collections::HashSet<i64> = members.iter().map(|p| p.ppid).filter(|p| *p > 1).collect();
    let oldest = |found: Option<&Proc>, p: &Proc| found.is_none_or(|f| p.start.is_some() && (f.start.is_none() || p.start < f.start));
    let mut inside: Option<&Proc> = None;
    for &p in members.iter().filter(|p| parents.contains(&p.pid)) {
        if oldest(inside, p) {
            inside = Some(p);
        }
    }
    let mut outside: Option<&Proc> = None;
    for p in procs.iter().filter(|p| inside.is_none() && parents.contains(&p.pid)) {
        if oldest(outside, p) {
            outside = Some(p);
        }
    }
    inside.or(outside).map(|p| Parent {
        pid: p.pid,
        command: p.command.clone(),
        started_at: p.start.map_or_else(GoTime::zero, GoTime::utc),
        command_line: String::new(),
    })
}

/// New processes per second over about the last [`RATE_WINDOW`]: the pids handed out between the
/// newest process at least that old and the newest of all. A lower bound: between two living
/// neighbours a whole turn of the pid counter can't be told from none.
fn new_per_sec(r: &Reading<'_>) -> f64 {
    let mut born: Vec<(Timestamp, i64)> = r.procs.iter().filter_map(|p| Some((p.start?, p.pid))).filter(|(s, _)| *s <= r.now).collect();
    born.sort_unstable();
    let first = born.partition_point(|(s, _)| nanos_between(*s, r.now) >= RATE_WINDOW);
    let Some(base) = first.checked_sub(1) else { return 0.0 };
    let started: i64 = born[base..].windows(2).map(|w| step(w[0].1, w[1].1, r.pid_cycle)).sum();
    let secs = nanos_between(born[base].0, r.now) as f64 / SECOND as f64;
    started.max(0) as f64 / secs
}

/// How many pids lie between two processes started one after the other. Start times are coarser
/// than pids, so neighbours can come out of order: a small step back is one, a large one is the
/// counter starting over.
fn step(from: i64, to: i64, cycle: i64) -> i64 {
    let back = OUT_OF_ORDER.min(cycle / 2);
    (to - from + back).rem_euclid(cycle.max(1)) - back
}

#[cfg(test)]
mod tests;
