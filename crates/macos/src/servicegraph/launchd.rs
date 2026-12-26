//! launchd's jobs as a graph. launchd orders nothing: a job starts when any one of its own start
//! conditions is met, so a cycle can only come from `KeepAlive` conditions on other jobs. Two
//! jobs that name each other in `OtherJobEnabled` are fine, since that is met once both are
//! loaded; `OtherJobActive` waits for the other job to run, and a ring of those never starts.
//!
//! A job's socket belongs to the job itself, so the socket that points at nothing is one whose
//! job's program is not on disk.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::ErrorKind;
use std::path::Path;

use spectra_base::fs::FileType;
use spectra_base::plist::Value;

use super::graph::{self, Edges};
use super::{Answer, Evidence, Finding, KIND_CANNOT_START, KIND_CYCLE, KIND_DANGLING_SOCKET, KIND_UNREACHABLE, Unsupported};
use crate::detect::gopath;
use crate::plistany;
use crate::startup::launchctl::{parse_domain_services, parse_print_disabled};
use crate::startup::{self, Deps, Env, KIND_LAUNCH_DAEMON, LAUNCHCTL, MAX_PLIST};

/// Keys that restrict which hosts load the job, by a match launchd makes.
const HOST_LIMITS: [&str; 4] = ["LimitLoadToHosts", "LimitLoadFromHosts", "LimitLoadToHardware", "LimitLoadFromHardware"];

/// Start conditions that are containers: present and not empty is enough.
const START_LISTS: [&str; 6] = ["StartCalendarInterval", "WatchPaths", "QueueDirectories", "Sockets", "MachServices", "LaunchEvents"];

struct Job {
    label: String,
    path: String,
    apple: bool,
    /// Reported on; the other jobs are read for what depends on them.
    judged: bool,
    keys: BTreeMap<String, Value>,
}

/// Whether and how a job starts without someone running `launchctl kickstart`.
enum Start {
    Yes,
    /// Only while one of these jobs runs (`KeepAlive`'s `OtherJobActive`).
    WhileActive(Vec<String>),
    /// Never, and what its plist asks for instead.
    No(Vec<String>),
    /// It depends on keys outside the model.
    Unknown(Unsupported),
}

impl Job {
    fn has(&self, key: &str) -> bool {
        match self.keys.get(key) {
            Some(Value::Dict(d)) => !d.is_empty(),
            Some(Value::Array(a)) => !a.is_empty(),
            Some(Value::String(s)) => !s.is_empty(),
            Some(_) => true,
            None => false,
        }
    }

    fn is_true(&self, key: &str) -> bool {
        matches!(self.keys.get(key), Some(Value::Bool(true)))
    }

    /// `Program`, or the first of `ProgramArguments`.
    fn program(&self) -> Option<(&'static str, &str)> {
        if let Some(Value::String(p)) = self.keys.get("Program") {
            return Some(("Program", p));
        }
        match self.keys.get("ProgramArguments") {
            Some(Value::Array(args)) => match args.first() {
                Some(Value::String(p)) => Some(("ProgramArguments[0]", p)),
                _ => None,
            },
            _ => None,
        }
    }

    fn evidence(&self, key: &str) -> Evidence {
        let value = self.keys.get(key).map(plistany::sprint).unwrap_or_default();
        Evidence { source: self.path.clone(), text: format!("{key}={value}"), ..Evidence::default() }
    }

    fn outside(&self, construct: &str, reason: &str) -> Unsupported {
        Unsupported { construct: construct.into(), source: self.path.clone(), line: 0, reason: reason.into() }
    }
}

pub fn check(deps: &Deps<'_>, domain: &str, include_apple: bool, answer: &mut Answer) {
    let env = Env::new(deps, startup::Options::default());
    let target = if domain == "user" { env.gui_domain() } else { "system".to_string() };
    let mut c = Checker { env: &env, domain, target, include_apple, answer };
    let jobs = c.read_jobs();
    // Without the overrides, which jobs are set to start is not known.
    let Some(overrides) = c.launchctl("print-disabled", parse_print_disabled) else { return };
    let (off, on): (Vec<Job>, Vec<Job>) =
        jobs.into_iter().partition(|j| overrides.get(&j.label).copied().unwrap_or_else(|| j.is_true("Disabled")));
    c.answer.skip(off.iter().filter(|j| include_apple || !j.apple).count(), &format!("{domain} job"), "disabled");
    if !include_apple {
        let apple = off.iter().chain(&on).filter(|j| j.apple).count();
        c.answer.skip(apple, &format!("{domain} job"), "under /System/Library, part of macOS; --include-apple checks them too");
    }
    c.judge(&on);
}

struct Checker<'a, 'd> {
    env: &'a Env<'d>,
    domain: &'a str,
    /// The launchd domain the jobs load into.
    target: String,
    include_apple: bool,
    answer: &'a mut Answer,
}

impl Checker<'_, '_> {
    fn report(&mut self, kind: &str, nodes: Vec<&str>, path: Vec<&str>, reason: String, evidence: Vec<Evidence>) {
        let own = |names: Vec<&str>| names.into_iter().map(String::from).collect();
        let finding = Finding { kind: kind.into(), domain: self.domain.into(), nodes: own(nodes), path: own(path), reason };
        self.answer.finding(finding, evidence);
    }

    fn launchctl<T>(&mut self, verb: &str, parse: fn(&[u8]) -> HashMap<String, T>) -> Option<HashMap<String, T>> {
        match self.env.run(LAUNCHCTL, &[verb, &self.target]) {
            Ok(out) => Some(parse(&out)),
            Err(reason) => {
                let source = format!("launchctl {verb} {}", self.target);
                self.answer.unsupported(Unsupported { construct: format!("the {} launchd domain", self.domain), source, line: 0, reason });
                None
            }
        }
    }

    /// The jobs of the domain's directories. Only plists directly in them are loaded.
    fn read_jobs(&mut self) -> Vec<Job> {
        let mut jobs = Vec::new();
        for dir in self.env.plist_dirs() {
            if (dir.kind == KIND_LAUNCH_DAEMON) != (self.domain == "system") {
                continue;
            }
            let entries = match self.env.deps.fs.read_dir(Path::new(&dir.path)) {
                Ok(entries) => entries,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => {
                    self.unread(&dir.path, "plist directory", format!("cannot be read: {e}"));
                    continue;
                }
            };
            for entry in entries.iter().filter(|e| e.file_type != FileType::Dir && e.name.ends_with(".plist")) {
                let path = gopath::join(&[&dir.path, &entry.name]);
                match self.read_job(&path, dir.apple) {
                    Ok(job) => jobs.push(job),
                    Err(_) if dir.apple && !self.include_apple => {}
                    Err(reason) => self.unread(&path, "job plist", reason),
                }
            }
        }
        jobs
    }

    fn unread(&mut self, path: &str, construct: &str, reason: String) {
        self.answer.unsupported(Unsupported { construct: construct.into(), source: path.into(), line: 0, reason });
    }

    fn read_job(&self, path: &str, apple: bool) -> Result<Job, String> {
        let data = self.env.read_limited(path, MAX_PLIST).map_err(|e| e.to_string())?;
        let keys = plistany::decode_dict(&data)?;
        match keys.get("Label") {
            Some(Value::String(label)) if !label.is_empty() => {
                Ok(Job { label: label.clone(), path: path.into(), apple, judged: self.include_apple || !apple, keys })
            }
            _ => Err(startup::NO_LABEL.into()),
        }
    }

    fn judge(&mut self, jobs: &[Job]) {
        // The programs of all jobs, since a job may wait for one that is not judged itself.
        let mut broken: BTreeMap<&str, String> = BTreeMap::new();
        for job in jobs {
            match self.program_fault(job) {
                Ok(None) => {}
                Ok(Some(reason)) => {
                    broken.insert(&job.path, reason);
                }
                Err(u) if job.judged => self.answer.unsupported(u),
                Err(_) => {}
            }
        }
        let known: BTreeSet<&str> = jobs.iter().map(|j| j.label.as_str()).collect();
        let elsewhere = self.elsewhere(jobs, &known);
        let labels = Labels { enabled: &known | &elsewhere.enabled(), unclear: elsewhere.unclear() };
        let starts: Vec<(&Job, Start)> = jobs.iter().map(|j| (j, start_of(j, &labels))).collect();
        for (job, start) in starts.iter().filter(|(j, _)| j.judged) {
            if let Some(reason) = broken.get(job.path.as_str()) {
                self.broken_program(job, reason);
            }
            match start {
                Start::Yes | Start::WhileActive(_) => {}
                Start::No(reasons) => self.never_started(job, reasons),
                Start::Unknown(u) => self.answer.unsupported(u.clone()),
            }
        }
        self.waiting(&starts, &broken, &elsewhere.any());
    }

    fn broken_program(&mut self, job: &Job, reason: &str) {
        // The program alone: a job's arguments can hold a password or a token.
        let program = job.program().map(|(key, program)| Evidence { text: format!("{key}={program}"), ..job.evidence(key) });
        let mut evidence: Vec<Evidence> = program.into_iter().collect();
        let label = vec![job.label.as_str()];
        if job.has("Sockets") {
            evidence.push(job.evidence("Sockets"));
            self.report(
                KIND_DANGLING_SOCKET,
                label,
                Vec::new(),
                format!("its sockets start a program that cannot run: {reason}"),
                evidence,
            );
        } else {
            self.report(KIND_CANNOT_START, label, Vec::new(), reason.into(), evidence);
        }
    }

    fn never_started(&mut self, job: &Job, reasons: &[String]) {
        let reason = if reasons.is_empty() {
            "its plist has no start condition; only launchctl kickstart starts it".to_string()
        } else {
            format!("its only start condition is never met: {}", reasons.join("; "))
        };
        let evidence = if job.has("KeepAlive") { vec![job.evidence("KeepAlive")] } else { vec![job.evidence("Label")] };
        self.report(KIND_UNREACHABLE, vec![&job.label], Vec::new(), reason, evidence);
    }

    /// Why the job's program cannot run here, if so; `Err` when that is outside the model.
    fn program_fault(&self, job: &Job) -> Result<Option<String>, Unsupported> {
        if let Some(key) = HOST_LIMITS.iter().find(|k| job.has(k)) {
            return Err(job.outside(key, "which hosts load the job is not modelled"));
        }
        if let Some(key) = ["BundleProgram", "RootDirectory"].iter().find(|k| job.has(k)) {
            return Err(job.outside(key, "the program's path depends on it, which is not modelled"));
        }
        let Some((key, program)) = job.program() else {
            return Ok(Some("its plist names no program".into()));
        };
        if !program.starts_with('/') {
            return Err(job.outside(&format!("{key}={program}"), "not an absolute path"));
        }
        match self.env.deps.fs.metadata(Path::new(program)) {
            Ok(_) => Ok(None),
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Ok(Some(format!("{program} does not exist"))),
            Err(e) => Err(job.outside(&format!("{key}={program}"), &format!("cannot be checked: {e}"))),
        }
    }

    /// The jobs named by others that no plist here defines: an app can register jobs from inside
    /// its bundle, so launchd is asked which of them are loaded.
    fn elsewhere(&mut self, jobs: &[Job], known: &BTreeSet<&str>) -> Elsewhere {
        let named = |j: &Job| ["OtherJobEnabled", "OtherJobActive"].map(|k| others(j, k).map(|(l, _)| l.to_string()).collect::<Vec<_>>());
        let mut unknown: BTreeSet<String> = jobs.iter().filter(|j| j.judged).flat_map(named).flatten().collect();
        unknown.retain(|l| !known.contains(l.as_str()));
        if unknown.is_empty() {
            return Elsewhere { labels: unknown, answered: true };
        }
        match self.launchctl("print", parse_domain_services) {
            Some(loaded) => {
                unknown.retain(|l| loaded.contains_key(l));
                Elsewhere { labels: unknown, answered: true }
            }
            None => Elsewhere { labels: unknown, answered: false },
        }
    }

    /// Settles the jobs that start only while another runs: the rings among them, then the ones
    /// waiting for a job that never runs.
    fn waiting(&mut self, starts: &[(&Job, Start)], broken: &BTreeMap<&str, String>, loaded: &BTreeSet<&str>) {
        let mut edges: Edges<'_> = BTreeMap::new();
        for (job, start) in starts {
            if let Start::WhileActive(on) = start {
                edges.entry(&job.label).or_default().extend(on.iter().map(String::as_str));
            }
        }
        // Everything that might run, so what is left over certainly does not.
        let mut runs: BTreeSet<&str> = loaded.clone();
        let able = |j: &Job| !broken.contains_key(j.path.as_str());
        runs.extend(starts.iter().filter(|(j, s)| able(j) && matches!(s, Start::Yes | Start::Unknown(_))).map(|(j, _)| j.label.as_str()));
        let broken: BTreeSet<&str> = starts.iter().filter(|(j, _)| !able(j)).map(|(j, _)| j.label.as_str()).collect();
        while let Some(next) =
            edges.iter().find(|(l, on)| !runs.contains(*l) && !broken.contains(*l) && on.iter().any(|o| runs.contains(o))).map(|(l, _)| *l)
        {
            runs.insert(next);
        }
        let stuck: BTreeSet<&str> = edges.keys().copied().filter(|l| !runs.contains(l)).collect();
        let ring = graph::restrict(&edges, &stuck);
        let judged: BTreeMap<&str, &Job> = starts.iter().filter(|(j, _)| j.judged).map(|(j, _)| (j.label.as_str(), *j)).collect();
        let mut in_ring: BTreeSet<&str> = BTreeSet::new();
        for group in graph::cyclic_groups(&ring) {
            in_ring.extend(&group);
            let path = graph::shortest_cycle(&ring, &group);
            let evidence: Vec<Evidence> =
                path[..path.len() - 1].iter().filter_map(|l| judged.get(l)).map(|j| j.evidence("KeepAlive")).collect();
            if !evidence.is_empty() {
                let reason = "each job starts only while the next is running, so none ever starts".to_string();
                self.report(KIND_CYCLE, path[..path.len() - 1].to_vec(), path.clone(), reason, evidence);
            }
        }
        for (label, on) in edges.iter().filter(|(l, _)| !in_ring.contains(*l)) {
            let Some(job) = judged.get(label) else { continue };
            if stuck.contains(label) {
                let names: Vec<&str> = on.iter().copied().collect();
                self.never_started(job, &[format!("it waits for {} to run, which never does", names.join(" or "))]);
            } else {
                self.answer.unsupported(job.outside("KeepAlive.OtherJobActive", "launchd.plist(5) no longer documents it"));
            }
        }
    }
}

/// Labels no plist defines: the loaded ones, or all of them when launchctl did not answer.
struct Elsewhere {
    labels: BTreeSet<String>,
    answered: bool,
}

impl Elsewhere {
    fn any(&self) -> BTreeSet<&str> {
        self.labels.iter().map(String::as_str).collect()
    }

    fn enabled(&self) -> BTreeSet<&str> {
        if self.answered { self.any() } else { BTreeSet::new() }
    }

    fn unclear(&self) -> BTreeSet<&str> {
        if self.answered { BTreeSet::new() } else { self.any() }
    }
}

/// What a condition on another job is judged against.
struct Labels<'l> {
    enabled: BTreeSet<&'l str>,
    /// Neither known to be enabled nor not; reported as unsupported once, for the domain.
    unclear: BTreeSet<&'l str>,
}

/// The jobs `KeepAlive`'s `key` names, with the state it asks for.
fn others<'j>(job: &'j Job, key: &str) -> impl Iterator<Item = (&'j str, bool)> {
    let named = match job.keys.get("KeepAlive") {
        Some(Value::Dict(d)) => match d.get(key) {
            Some(Value::Dict(jobs)) => Some(jobs),
            _ => None,
        },
        _ => None,
    };
    named.into_iter().flatten().filter_map(|(label, v)| match v {
        Value::Bool(b) => Some((label.as_str(), *b)),
        _ => None,
    })
}

fn start_of(job: &Job, labels: &Labels<'_>) -> Start {
    let on_its_own = ["RunAtLoad", "StartOnMount"].iter().any(|k| job.is_true(k))
        || matches!(job.keys.get("StartInterval"), Some(Value::Int(n)) if *n > 0)
        || START_LISTS.iter().any(|k| job.has(k));
    if on_its_own {
        return Start::Yes;
    }
    match job.keys.get("KeepAlive") {
        Some(Value::Bool(true)) => Start::Yes,
        Some(Value::Dict(conditions)) => kept_alive(job, conditions.keys().map(String::as_str), labels),
        _ => Start::No(Vec::new()),
    }
}

/// A `KeepAlive` dictionary: any one of its conditions is enough.
fn kept_alive<'j>(job: &'j Job, keys: impl Iterator<Item = &'j str>, labels: &Labels<'_>) -> Start {
    let mut unmet = Vec::new();
    let mut unmodelled = None;
    for key in keys {
        match key {
            // SuccessfulExit implies RunAtLoad, and a path can appear or go at any time.
            "SuccessfulExit" | "PathState" => return Start::Yes,
            "OtherJobEnabled" => {
                if others(job, key).any(|(label, want)| labels.unclear.contains(label) || labels.enabled.contains(label) == want) {
                    return Start::Yes;
                }
                unmet.extend(
                    others(job, key).map(
                        |(label, want)| {
                            if want { format!("{label} is not an enabled job") } else { format!("{label} is enabled") }
                        },
                    ),
                );
            }
            // A job that is wanted idle is idle at first.
            "OtherJobActive" if others(job, key).any(|(_, want)| !want) => return Start::Yes,
            "OtherJobActive" => {}
            other => unmodelled = Some(other),
        }
    }
    if let Some(key) = unmodelled {
        return Start::Unknown(job.outside(&format!("KeepAlive.{key}"), "whether it starts the job in the first place is not modelled"));
    }
    let active: Vec<String> = others(job, "OtherJobActive").map(|(label, _)| label.to_string()).collect();
    if active.is_empty() { Start::No(unmet) } else { Start::WhileActive(active) }
}
