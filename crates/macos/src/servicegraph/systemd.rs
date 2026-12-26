//! systemd's units as a graph. The dependencies come from `systemctl show`, which has already
//! merged unit files, drop-ins, `.wants` directories and implicit dependencies; conditions and
//! `[Install]` come from the unit files. Checked against systemd 255:
//!
//! - A start is refused when a unit it `Requires=`, `BindsTo=` or `Requisite=` is missing, masked
//!   or does not load.
//! - A false condition skips the unit. What only `Requires=` it still starts; what is bound to it
//!   and ordered after it, or has it as `Requisite=`, does not. A false assertion fails the job,
//!   and with it everything that requires the unit and is ordered after it. Without the ordering
//!   that depends on which job runs first, so only the unit with the assertion is reported.
//! - A missing program, account or working directory fails the job like an assertion, except in
//!   the `ExecStart=` of a `simple` or `idle` service: that job is done once the process is forked,
//!   so what requires the unit still starts. What a command needs is in [`super::inputs`].
//! - A timer, path or automount whose unit does not load fails its own start. One whose unit loads
//!   and then cannot start does not, so that unit is judged as one that is set to start.
//! - A start waits for a device it requires, and fails when the device does not appear in time. A
//!   mount or swap needs the device it uses, which `show` may list only in its `After=`. A device
//!   that is not there now may still appear, so it is never a finding.
//! - `Requisite=` starts nothing: the other unit must be active already or be started by the same
//!   start. Whether it is active by then is only known when something starts it, so an unmet one is
//!   never a finding.
//! - Of two units with `Conflicts=` between them, one start drops one or is refused, and a later start
//!   of one stops the other. Which one loses is not modelled.
//! - Ordering only matters between units one start pulls in together, so a cycle is reported with
//!   a unit whose start runs into it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use spectra_base::proc::{self, Cmd, RunError};

use super::conditions::{self, Setting, Verdict};
use super::graph::{self, Edges};
use super::inputs::{self, Input};
use super::{Answer, Evidence, Finding, KIND_CANNOT_START, KIND_CYCLE, KIND_DANGLING_SOCKET, KIND_UNREACHABLE, Unsupported};
use crate::services::systemd::{Properties, SYSTEMCTL, parse_list_unit_files, parse_list_units, parse_show};
use crate::startup::Deps;

/// The unit types that are listed. Nothing on disk defines a scope or a device; a device is asked for
/// when a unit needs it ([`Unit::devices`]).
const TYPES: [&str; 9] = ["service", "socket", "target", "timer", "path", "mount", "automount", "swap", "slice"];

pub(super) const PROPERTIES: &str = "--property=Id,Names,LoadState,ActiveState,UnitFileState,FragmentPath,DropInPaths,ConditionResult,AssertResult,\
Requires,Requisite,BindsTo,Wants,Upholds,Conflicts,OnFailure,OnSuccess,After,Triggers,Accept,Listen,What,\
Type,ExecCondition,ExecStartPre,ExecStart,ExecStartPost,ExecSearchPath,\
RootDirectory,RootImage,BindPaths,BindReadOnlyPaths,MountImages,ExtensionImages,ExtensionDirectories,\
EnvironmentFiles,WorkingDirectory,User,Group,SupplementaryGroups,DynamicUser,SocketUser,SocketGroup,\
RuntimeDirectory,StateDirectory,CacheDirectory,LogsDirectory,ConfigurationDirectory,TemporaryFileSystem,\
ReadWritePaths,ReadOnlyPaths,InaccessiblePaths,ExecPaths,NoExecPaths,NetworkNamespacePath,IPCNamespacePath,\
StandardInput,StandardOutput,StandardError,TTYPath";

/// The properties `show` prints as a list of words, quoting the ones that need it.
const WORD_LISTS: &[&str] = &[
    "Names",
    "DropInPaths",
    "Requires",
    "Requisite",
    "BindsTo",
    "Wants",
    "Upholds",
    "Conflicts",
    "OnFailure",
    "OnSuccess",
    "After",
    "Triggers",
    "SupplementaryGroups",
    "ReadWritePaths",
    "ReadOnlyPaths",
    "InaccessiblePaths",
    "ExecPaths",
    "NoExecPaths",
    "BindPaths",
    "BindReadOnlyPaths",
    "MountImages",
    "ExtensionImages",
    "ExtensionDirectories",
];

/// The commands a start runs, in order.
const COMMANDS: [&str; 4] = ["ExecCondition", "ExecStartPre", "ExecStart", "ExecStartPost"];

/// How many units one `systemctl show` is asked for, to stay clear of the argument size limit.
const SHOW_CHUNK: usize = 500;

const BOOT_TARGET: &str = "default.target";

/// Units that systemd, logind or udev's own rules start on an event, not as part of the boot
/// (systemd.special(7)).
const EVENT_UNITS: &[&str] = &[
    "bluetooth.target",
    "ctrl-alt-del.target",
    "emergency.target",
    "exit.target",
    "factory-reset.target",
    "final.target",
    "halt.target",
    "hibernate.target",
    "hybrid-sleep.target",
    "kbrequest.target",
    "kexec.target",
    "poweroff.target",
    "printer.target",
    "reboot.target",
    "rescue.target",
    "shutdown.target",
    "sigpwr.target",
    "sleep.target",
    "smartcard.target",
    "soft-reboot.target",
    "sound.target",
    "storage-target-mode.target",
    "suspend-then-hibernate.target",
    "suspend.target",
    "system-update.target",
    "umount.target",
    "usb-gadget.target",
];

/// The targets a desktop session starts in the user manager (systemd.special(7)), and GNOME's own.
/// Others go by any name, and are only known while they are active.
const SESSION_UNITS: &[&str] =
    &["gnome-session.target", "graphical-session-pre.target", "graphical-session.target", "xdg-desktop-autostart.target"];

/// The unit types whose start fails when the unit they activate does not load. A socket's does too,
/// and is reported as [`KIND_DANGLING_SOCKET`].
const ACTIVATORS: [&str; 3] = [".timer", ".path", ".automount"];

/// What a unit cannot do without.
const REQUIREMENTS: [&str; 3] = ["Requires", "BindsTo", "Requisite"];

/// What starting a unit starts with it.
const PULLS: [&str; 4] = ["Requires", "BindsTo", "Wants", "Upholds"];

pub(super) struct Unit {
    props: Properties,
    /// [`WORD_LISTS`], split and unquoted.
    words: BTreeMap<&'static str, Vec<String>>,
}

/// Splits a list as `show` prints it: a word with special characters, such as the backslash of an
/// escaped name, is in double quotes with those characters escaped.
fn split_words(list: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    let mut chars = list.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => quoted = !quoted,
            '\\' if quoted => word.extend(chars.next()),
            c if c.is_whitespace() && !quoted => words.push(std::mem::take(&mut word)),
            c => word.push(c),
        }
    }
    words.push(word);
    words.retain(|w| !w.is_empty());
    words
}

impl Unit {
    fn new(props: Properties) -> Unit {
        let list = |key: &str| props.get(key).into_iter().flatten().flat_map(|v| split_words(v)).collect();
        let words = WORD_LISTS.iter().map(|k| (*k, list(k))).collect();
        Unit { props, words }
    }

    pub(super) fn first(&self, key: &str) -> &str {
        self.all(key).next().unwrap_or_default()
    }

    /// Every value of a property that `show` repeats.
    pub(super) fn all(&self, key: &str) -> impl Iterator<Item = &str> {
        self.props.get(key).into_iter().flatten().map(String::as_str)
    }

    pub(super) fn words(&self, key: &str) -> impl Iterator<Item = &str> {
        self.words.get(key).into_iter().flatten().map(String::as_str)
    }

    fn loaded(&self) -> bool {
        self.first("LoadState") == "loaded"
    }

    /// Missing or masked: not there to start, by nobody's mistake or by an administrator's choice.
    fn absent(&self) -> bool {
        matches!(self.first("LoadState"), "not-found" | "masked")
    }

    fn enabled(&self) -> bool {
        matches!(self.first("UnitFileState"), "enabled" | "enabled-runtime")
    }

    fn active(&self) -> bool {
        self.first("ActiveState") == "active"
    }

    /// A mount or swap, which has a source in `What=`.
    fn mounts(&self) -> bool {
        [".mount", ".swap"].iter().any(|t| self.first("Id").ends_with(t))
    }

    /// systemd itself has seen the unit's conditions hold on this host.
    fn has_started(&self) -> bool {
        matches!(self.first("ActiveState"), "active" | "reloading" | "refreshing")
            || (self.first("ConditionResult") == "yes" && self.first("AssertResult") == "yes")
    }

    /// The devices the unit needs, each with the setting that says so. A mounted file system or a
    /// swap in use has found its device.
    fn devices(&self) -> Vec<(&'static str, &str)> {
        let uses_one = self.mounts();
        if uses_one && self.active() {
            return Vec::new();
        }
        let mut found: Vec<(&'static str, &str)> = Vec::new();
        for key in REQUIREMENTS.into_iter().chain(uses_one.then_some("After")) {
            for device in self.words(key).filter(|n| is_device(n)) {
                if !found.iter().any(|(_, d)| *d == device) {
                    found.push((key, device));
                }
            }
        }
        found
    }

    pub(super) fn files(&self) -> Vec<String> {
        [self.first("FragmentPath")].into_iter().filter(|p| !p.is_empty()).chain(self.words("DropInPaths")).map(String::from).collect()
    }
}

/// How a unit that cannot start fails, which decides what else it stops.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    /// systemd refuses the start before anything runs.
    Refused,
    /// Its job fails.
    Failed,
    /// A false condition: skipped, and its job counts as done.
    Skipped,
    /// Its job counts as done, and then the unit fails.
    FailedLater,
}

struct Blocked {
    failure: Failure,
    reason: String,
    evidence: Vec<Evidence>,
}

/// One manager's units by their main name.
struct Units {
    units: BTreeMap<String, Unit>,
    /// Every other name a unit goes by.
    aliases: BTreeMap<String, String>,
    /// The template files (`name@.service`).
    templates: BTreeSet<String>,
}

impl Units {
    fn id<'a>(&'a self, name: &'a str) -> &'a str {
        self.aliases.get(name).map_or(name, String::as_str)
    }

    fn get(&self, name: &str) -> Option<&Unit> {
        self.units.get(self.id(name))
    }

    /// The units `keys` name on a loaded `unit`, by main name.
    fn linked<'a>(&'a self, unit: &'a str, keys: &[&str]) -> Vec<&'a str> {
        let Some(u) = self.units.get(unit).filter(|u| u.loaded()) else { return Vec::new() };
        keys.iter().flat_map(|k| u.words(k)).map(|n| self.id(n)).collect()
    }

    /// The loaded units one start of `root` pulls in, `root` included.
    fn transaction<'a>(&'a self, root: &'a str) -> BTreeSet<&'a str> {
        let mut all = graph::reach([root], |n| self.linked(n, &PULLS));
        all.retain(|n| self.units.get(*n).is_some_and(Unit::loaded));
        all
    }

    /// Which unit waits for which.
    fn ordering(&self) -> Edges<'_> {
        self.units.keys().map(|n| (n.as_str(), self.linked(n, &["After"]).into_iter().collect())).collect()
    }
}

pub fn check(deps: &Deps<'_>, domain: &str, answer: &mut Answer) {
    let units = match collect(deps, domain) {
        Ok(u) => u,
        Err(u) => return answer.unsupported(u),
    };
    let mut c = Checker {
        deps,
        domain,
        units: &units,
        blocked: BTreeMap::new(),
        unknown: BTreeMap::new(),
        unknown_inputs: BTreeMap::new(),
        accounts: BTreeMap::new(),
        answer,
    };
    c.judge_units();
    c.spread_failures();
    c.starts();
    c.sockets();
}

fn systemctl(deps: &Deps<'_>, domain: &str, args: &[&str]) -> Result<Vec<u8>, Unsupported> {
    let scope = (domain == "user").then_some("--user");
    let cmd = Cmd::new(SYSTEMCTL, scope.into_iter().chain(args.iter().copied()));
    proc::output(deps.runner.as_ref(), &cmd).map_err(|e| Unsupported {
        construct: format!("the {domain} systemd manager"),
        source: format!("systemctl {}", args[0]),
        line: 0,
        // The message without the command line, which can name every unit.
        reason: match e {
            RunError::Exit { code, stderr, .. } => format!("exited {code}: {stderr}"),
            RunError::Spawn { source, .. } | RunError::Io { source, .. } => source.to_string(),
            other => other.to_string(),
        },
    })
}

fn collect(deps: &Deps<'_>, domain: &str) -> Result<Units, Unsupported> {
    let types = format!("--type={}", TYPES.join(","));
    let loaded = systemctl(deps, domain, &["list-units", "--all", &types, "--output=json", "--no-pager"])?;
    let on_disk = systemctl(deps, domain, &["list-unit-files", &types, "--output=json", "--no-pager"])?;
    let mut wanted: BTreeSet<String> = parse_list_units(&loaded).into_iter().chain(parse_list_unit_files(&on_disk)).collect();
    wanted.insert(BOOT_TARGET.into());
    let mut found = Units { units: BTreeMap::new(), aliases: BTreeMap::new(), templates: BTreeSet::new() };
    let mut asked: BTreeSet<String> = BTreeSet::new();
    // Units name others that neither listing has; ask until nothing new turns up.
    loop {
        let (templates, names): (Vec<String>, Vec<String>) =
            wanted.into_iter().filter(|n| in_graph(n) && !asked.contains(n)).partition(|n| is_template(n));
        found.templates.extend(templates);
        if names.is_empty() {
            return Ok(found);
        }
        wanted = BTreeSet::new();
        for chunk in names.chunks(SHOW_CHUNK) {
            let mut args = vec!["show", PROPERTIES, "--no-pager", "--"];
            args.extend(chunk.iter().map(String::as_str));
            for props in parse_show(&systemctl(deps, domain, &args)?) {
                wanted.extend(found.add(Unit::new(props)));
            }
        }
        asked.extend(names);
    }
}

impl Units {
    /// Files `unit` under its name and returns the names it refers to.
    fn add(&mut self, unit: Unit) -> Vec<String> {
        let id = unit.first("Id").to_string();
        if id.is_empty() {
            return Vec::new();
        }
        self.aliases.extend(unit.words("Names").filter(|n| *n != id).map(|n| (n.to_string(), id.clone())));
        let keys = PULLS.iter().chain(&["Requisite", "OnFailure", "OnSuccess", "Triggers"]);
        let named = keys.flat_map(|k| unit.words(k)).filter(|n| !is_device(n));
        let refs = named.chain(unit.devices().into_iter().map(|(_, d)| d)).map(String::from).collect();
        self.units.insert(id, unit);
        refs
    }
}

fn in_graph(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(stem, kind)| !stem.is_empty() && (TYPES.contains(&kind) || kind == "device"))
}

fn is_device(name: &str) -> bool {
    name.ends_with(".device")
}

fn is_template(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(stem, _)| stem.ends_with('@'))
}

struct Checker<'a, 'd> {
    deps: &'a Deps<'d>,
    domain: &'a str,
    units: &'a Units,
    blocked: BTreeMap<&'a str, Blocked>,
    /// Units whose conditions are outside the model.
    unknown: BTreeMap<&'a str, Vec<Unsupported>>,
    /// Units with something their commands need that is.
    unknown_inputs: BTreeMap<&'a str, Vec<Unsupported>>,
    /// Whether the host has an account, by database and name.
    accounts: BTreeMap<(&'static str, String), Result<bool, String>>,
    answer: &'a mut Answer,
}

fn shown(unit: &str, key: &str, value: &str) -> Evidence {
    Evidence { source: format!("systemctl show {unit}"), text: format!("{key}={value}"), ..Evidence::default() }
}

impl<'a> Checker<'a, '_> {
    fn report(&mut self, kind: &str, nodes: Vec<&str>, path: Vec<&str>, reason: String, evidence: Vec<Evidence>) {
        let own = |names: Vec<&str>| names.into_iter().map(String::from).collect();
        let finding = Finding { kind: kind.into(), domain: self.domain.into(), nodes: own(nodes), path: own(path), reason };
        self.answer.finding(finding, evidence);
    }

    /// One cycle for each knot in the ordering that the start of a unit in `sure` runs into, the
    /// boot's first. Returns the units only in `maybe` whose start runs into another.
    fn cycles(&mut self, sure: &BTreeSet<&'a str>, maybe: &BTreeSet<&'a str>) -> BTreeSet<&'a str> {
        let units = self.units;
        let ordering = units.ordering();
        let boot = units.id(BOOT_TARGET);
        let mut undecided = BTreeSet::new();
        for knot in graph::cyclic_groups(&ordering) {
            let knot = graph::restrict(&ordering, &knot);
            let hit = |root: &'a str| {
                let edges = graph::restrict(&knot, &units.transaction(root));
                let group = graph::cyclic_groups(&edges).into_iter().next()?;
                Some((root, graph::shortest_cycle(&edges, &group)))
            };
            let Some((root, path)) = std::iter::once(boot).chain(sure.iter().copied()).find_map(hit) else {
                undecided.extend(maybe.difference(sure).copied().filter(|n| hit(n).is_some()));
                continue;
            };
            let evidence = path.windows(2).map(|w| shown(w[0], "After", w[1])).collect();
            let reason =
                format!("starting {root} pulls in units that each wait for the next; systemd drops one of them or refuses the start");
            self.report(KIND_CYCLE, path[..path.len() - 1].to_vec(), path.clone(), reason, evidence);
        }
        undecided
    }

    /// Fills `blocked` and the unknowns with what each unit's own state, conditions and commands
    /// say.
    fn judge_units(&mut self) {
        for (name, unit) in &self.units.units {
            if !unit.loaded() {
                let state = unit.first("LoadState");
                let reason = format!("systemd cannot load it (LoadState={state})");
                let evidence = vec![shown(name, "LoadState", state)];
                self.blocked.insert(name, Blocked { failure: Failure::Refused, reason, evidence });
                continue;
            }
            if !unit.has_started() {
                self.judge_conditions(name, unit);
            }
            if !self.blocked.contains_key(name.as_str()) {
                self.judge_inputs(name, unit);
            }
        }
    }

    /// Looks for what the unit's commands need, up to the first thing that is missing.
    fn judge_inputs(&mut self, name: &'a str, unit: &Unit) {
        let fs = self.deps.fs.as_ref();
        let commands: Vec<(&'static str, &str)> = COMMANDS.iter().flat_map(|k| unit.all(k).map(move |r| (*k, r))).collect();
        let mut needed: Vec<(Failure, Input)> = Vec::new();
        if name.ends_with(".socket") {
            needed.extend(self.accounts(inputs::socket_accounts(unit)).into_iter().map(|i| (Failure::Failed, i)));
            if !unit.active() {
                needed.extend(inputs::listen_paths(fs, unit).into_iter().map(|i| (Failure::Failed, i)));
            }
        }
        if ACTIVATORS.iter().any(|t| name.ends_with(t)) {
            needed.extend(self.activated(unit).into_iter().map(|i| (Failure::Failed, i)));
        }
        if unit.mounts() && !unit.active() {
            needed.extend(inputs::mount_source(fs, unit).into_iter().map(|i| (Failure::Failed, i)));
        }
        if !commands.is_empty() {
            needed.extend(inputs::environment_files(fs, unit).into_iter().map(|i| (Failure::Failed, i)));
        }
        let counted: Vec<_> = commands.into_iter().filter(|(_, r)| !inputs::ignores_failure(r)).collect();
        let mut unknown = Vec::new();
        if !counted.is_empty() {
            let mut shared = self.accounts(inputs::accounts(unit));
            shared.extend(inputs::working_directory(fs, unit));
            for (key, record) in counted {
                let failure = command_failure(key, unit);
                needed.extend(shared.iter().cloned().chain(inputs::program(fs, unit, key, record)).map(|i| (failure, i)));
            }
            unknown = inputs::missing_paths(fs, name, unit);
        }
        for (failure, input) in needed {
            match &input.found {
                Ok(true) => {}
                // Its own condition may skip a unit nobody enabled before the input matters.
                Ok(false) if !unit.enabled() && self.unknown.contains_key(name) => {
                    unknown.extend(self.unknown[name].iter().cloned());
                }
                Ok(false) => {
                    let reason = format!("{}: {}", input.text(), input.missing);
                    self.blocked.insert(name, Blocked { failure, reason, evidence: vec![shown(name, input.key, &input.value)] });
                    return;
                }
                Err(reason) => unknown.push(Unsupported {
                    construct: input.text(),
                    source: format!("systemctl show {name}"),
                    line: 0,
                    reason: reason.clone(),
                }),
            }
        }
        if !unknown.is_empty() {
            self.unknown_inputs.insert(name, unknown);
        }
    }

    /// The units that `unit` activates, as something its own start needs.
    fn activated(&self, unit: &Unit) -> Vec<Input> {
        let loads = |n: &str| self.units.get(n).is_some_and(Unit::loaded);
        let input = |n: &str| Input { key: "Triggers", value: n.into(), found: Ok(loads(n)), missing: "systemd cannot load it".into() };
        unit.words("Triggers").map(input).collect()
    }

    /// Looks up `wanted`, each account once.
    fn accounts(&mut self, wanted: Vec<(&'static str, String, &'static str)>) -> Vec<Input> {
        let mut out = Vec::new();
        for (key, name, database) in wanted {
            let runner = self.deps.runner.as_ref();
            let known = self.accounts.entry((database, name.clone())).or_insert_with(|| inputs::account_exists(runner, database, &name));
            let found = match known {
                Ok(true) if self.domain == "user" => Err("a user manager may not be allowed to switch to it".into()),
                known => known.clone(),
            };
            out.push(Input { key, value: name, found, missing: "the account does not exist".into() });
        }
        out
    }

    fn judge_conditions(&mut self, name: &'a str, unit: &Unit) {
        let fs = self.deps.fs.as_ref();
        let verdict = conditions::read(fs, &unit.files()).map_or_else(|u| Verdict::Unknown(vec![u]), |s| conditions::judge(fs, &s));
        match verdict {
            Verdict::Holds => {}
            Verdict::Unknown(u) => {
                self.unknown.insert(name, u);
            }
            Verdict::Fails { assert, settings } => {
                let texts: Vec<String> = settings.iter().map(Setting::text).collect();
                let failure = if assert { Failure::Failed } else { Failure::Skipped };
                let reason = format!("{} is false on this host", texts.join(" or "));
                self.blocked.insert(name, Blocked { failure, reason, evidence: settings.iter().map(Setting::evidence).collect() });
            }
        }
    }

    /// The dependency that keeps `unit` from starting, given what is blocked so far.
    fn blocking(&self, name: &str, unit: &'a Unit) -> Option<(Failure, &'static str, &'a str)> {
        let after: BTreeSet<&str> = unit.words("After").map(|n| self.units.id(n)).collect();
        for key in REQUIREMENTS {
            for dep in unit.words(key) {
                let id = self.units.id(dep);
                let Some(b) = self.blocked.get(id).filter(|_| id != name) else { continue };
                let stops = match b.failure {
                    Failure::Refused => return Some((Failure::Refused, key, id)),
                    Failure::Failed => key == "Requisite" || after.contains(id),
                    Failure::Skipped | Failure::FailedLater => key == "Requisite" || (key == "BindsTo" && after.contains(id)),
                };
                if stops {
                    return Some((Failure::Failed, key, id));
                }
            }
        }
        None
    }

    /// Carries failures along the requirements until nothing changes. A unit already blocked is
    /// looked at again only when its start would now be refused outright.
    fn spread_failures(&mut self) {
        loop {
            let mut found = Vec::new();
            for (name, unit) in self.units.units.iter().filter(|(_, u)| u.loaded()) {
                let before = self.blocked.get(name.as_str()).map(|b| b.failure);
                let Some((failure, key, dep)) = self.blocking(name, unit) else { continue };
                if before.is_none() || (failure == Failure::Refused && before != Some(Failure::Refused)) {
                    found.push((name.as_str(), failure, key, dep));
                }
            }
            if found.is_empty() {
                return;
            }
            for (name, failure, key, dep) in found {
                let cause = &self.blocked[dep];
                let mut evidence = vec![shown(name, key, dep)];
                evidence.extend(cause.evidence.iter().cloned());
                let reason = format!("{key}={dep}, which cannot start: {}", cause.reason);
                self.blocked.insert(name, Blocked { failure, reason, evidence });
            }
        }
    }

    /// Everything that boot, an event or an activation can start. Something has started what is active,
    /// such as a desktop's own session target, even when nothing here says what.
    fn started(&self) -> BTreeSet<&'a str> {
        let units = self.units;
        let mut roots: Vec<&str> = vec![units.id(BOOT_TARGET)];
        roots.extend(EVENT_UNITS.iter().map(|n| units.id(n)));
        if self.domain == "user" {
            roots.extend(SESSION_UNITS.iter().map(|n| units.id(n)));
        }
        roots.extend(units.units.iter().filter(|(_, u)| u.active()).map(|(n, _)| n.as_str()));
        let bus = dbus_units(self.deps, self.domain);
        roots.extend(units.units.keys().map(String::as_str).filter(|n| bus.iter().any(|b| units.id(b) == *n)));
        graph::reach(roots, |n| {
            let mut next = units.linked(n, &PULLS);
            next.extend(units.linked(n, &["OnFailure", "OnSuccess"]));
            if !self.blocked.contains_key(n) {
                next.extend(units.linked(n, &["Triggers"]));
            }
            next
        })
    }

    /// What `roots` pull in and activate, themselves included. A unit that cannot start activates
    /// nothing; one whose conditions are outside the model may, and does so here only if `maybe`.
    fn set_to_start(&self, roots: Vec<&'a str>, maybe: bool) -> BTreeSet<&'a str> {
        let units = self.units;
        graph::reach(roots, |n| {
            let mut next = units.linked(n, &PULLS);
            if !self.blocked.contains_key(n) && (maybe || !self.unknown.contains_key(n)) {
                next.extend(units.linked(n, &["Triggers"]).into_iter().filter(|t| units.get(t).is_some_and(Unit::loaded)));
            }
            next
        })
    }

    /// Whether `name`, which nobody enabled, is a fault when something starts it. A false condition
    /// is none, nor is a wanted unit that is not installed.
    fn faulty(&self, name: &str) -> bool {
        let installed = self.units.get(name).is_some_and(|u| !u.absent());
        installed && self.blocked.get(name).is_some_and(|b| b.failure != Failure::Skipped)
    }

    /// Lists the conditions outside the model that decide whether a unit which cannot start, or
    /// whose start runs into a cycle (`looping`), is ever activated. `sure` are the units that are
    /// started whatever those conditions say.
    fn undecided_activations(&mut self, maybe: &BTreeSet<&'a str>, sure: &BTreeSet<&'a str>, looping: &BTreeSet<&'a str>) {
        for name in maybe {
            let Some(conditions) = self.unknown.get(name) else { continue };
            let behind = self.set_to_start(self.units.linked(name, &["Triggers"]), true);
            if behind.iter().any(|n| !sure.contains(n) && (self.faulty(n) || looping.contains(n))) {
                for u in conditions {
                    self.answer.unsupported(u.clone());
                }
            }
        }
    }

    /// The units set to start: the enabled ones, and what they and the boot pull in or activate.
    fn starts(&mut self) {
        let units = self.units;
        let boot = units.id(BOOT_TARGET);
        let mut roots = vec![boot];
        roots.extend(units.units.iter().filter(|(_, u)| u.enabled()).map(|(n, _)| n.as_str()));
        let sure = self.set_to_start(roots.clone(), false);
        let maybe = self.set_to_start(roots, true);
        let looping = self.cycles(&sure, &maybe);
        self.undecided_activations(&maybe, &sure, &looping);
        let started = self.started();
        let (mut absent, mut skipped, mut off) = (0, 0, 0);
        for (name, unit) in units.units.iter().filter(|(n, _)| !is_device(n)) {
            let name = name.as_str();
            if !maybe.contains(name) {
                off += usize::from(unit.loaded());
            } else if !sure.contains(name) && self.faulty(name) {
                // Left to `undecided_activations`.
            } else if unit.absent() && name != boot {
                absent += 1;
            } else if !unit.enabled() && self.blocked.get(name).is_some_and(|b| b.failure == Failure::Skipped) {
                skipped += 1;
            } else {
                self.start(name, unit, started.contains(name) || !unit.enabled());
            }
        }
        self.requisites(&maybe);
        self.conflicts(&maybe);
        let domain = self.domain;
        self.answer.skip(off, &format!("{domain} unit"), "neither enabled nor pulled in by the boot target");
        self.answer.skip(absent, &format!("{domain} unit"), "wanted, but not installed or masked: systemd starts without them");
        self.answer.skip(skipped, &format!("{domain} unit"), "pulled in without being enabled, and skipped by their own condition");
    }

    fn start(&mut self, name: &'a str, unit: &Unit, started: bool) {
        if let Some(b) = self.blocked.get(name) {
            let (reason, evidence) = (b.reason.clone(), b.evidence.clone());
            self.report(KIND_CANNOT_START, vec![name], Vec::new(), reason, evidence);
        } else {
            self.unanswered(name, unit);
        }
        if !started && unit.loaded() {
            self.unreachable(name, unit);
        }
    }

    /// Lists the conditions, inputs and devices outside the model that decide whether `name` can start.
    fn unanswered(&mut self, name: &'a str, unit: &Unit) {
        let units = self.units;
        let needed = graph::reach([name], |n| {
            let Some(u) = units.units.get(n) else { return Vec::new() };
            let after: BTreeSet<&str> = u.words("After").map(|x| units.id(x)).collect();
            let mut next = units.linked(n, &["Requisite"]);
            next.extend(units.linked(n, &["Requires", "BindsTo"]).into_iter().filter(|d| after.contains(d)));
            next
        });
        for n in needed {
            // A unit pulled in without being enabled may be skipped by its own condition.
            let conditions = self.unknown.get(n).filter(|_| n != name || unit.enabled());
            for u in conditions.into_iter().chain(self.unknown_inputs.get(n)).flatten() {
                self.answer.unsupported(u.clone());
            }
            for (key, device) in units.units.get(n).map(Unit::devices).unwrap_or_default() {
                if units.get(device).is_none_or(|d| !d.active()) {
                    self.answer.unsupported(Unsupported {
                        construct: format!("{key}={device}"),
                        source: format!("systemctl show {n}"),
                        line: 0,
                        reason: "the device is not there now, but may still appear".into(),
                    });
                }
            }
        }
    }

    /// The targets that start units together, and what the units in `set` activate on its own.
    fn starters(&self, set: &BTreeSet<&'a str>) -> BTreeSet<&'a str> {
        let units = self.units;
        let session = if self.domain == "user" { SESSION_UNITS } else { &[] };
        let targets = std::iter::once(&BOOT_TARGET).chain(EVENT_UNITS).chain(session).map(|n| units.id(n));
        targets.chain(set.iter().flat_map(|n| units.linked(n, &["Triggers"]))).collect()
    }

    /// Lists each `Requisite=` of the units in `set` that is not active and that some start of the
    /// unit does not start as well. What the boot starts is there for every later start.
    fn requisites(&mut self, set: &BTreeSet<&'a str>) {
        let units = self.units;
        let starts: Vec<BTreeSet<&str>> = self.starters(set).into_iter().map(|s| units.transaction(s)).collect();
        let booted = units.transaction(units.id(BOOT_TARGET));
        for name in set.iter().copied().filter(|n| !self.blocked.contains_key(n)) {
            for dep in units.linked(name, &["Requisite"]) {
                let there = is_device(dep) || dep == name || booted.contains(dep) || units.get(dep).is_some_and(Unit::active);
                let mut pulled = starts.iter().filter(|s| s.contains(name)).peekable();
                if there || (pulled.peek().is_some() && pulled.all(|s| s.contains(dep))) {
                    continue;
                }
                self.answer.unsupported(Unsupported {
                    construct: format!("Requisite={dep}"),
                    source: format!("systemctl show {name}"),
                    line: 0,
                    reason: format!("{dep} must be active first, and what starts {name} does not start it"),
                });
            }
        }
    }

    /// Lists each `Conflicts=` between two units in `set`, apart from the enabled ones that only an
    /// event such as the shutdown starts: those are meant to stop others.
    fn conflicts(&mut self, set: &BTreeSet<&'a str>) {
        let units = self.units;
        let event = graph::reach(EVENT_UNITS.iter().map(|n| units.id(n)), |n| units.linked(n, &PULLS));
        let mut roots = vec![units.id(BOOT_TARGET)];
        roots.extend(set.iter().copied().filter(|n| !event.contains(n) && units.get(n).is_some_and(Unit::enabled)));
        let mut together = self.set_to_start(roots, true);
        together.retain(|n| units.get(n).is_some_and(Unit::loaded));
        for name in &together {
            for other in units.linked(name, &["Conflicts"]).into_iter().filter(|o| o != name && together.contains(o)) {
                self.answer.unsupported(Unsupported {
                    construct: format!("Conflicts={other}"),
                    source: format!("systemctl show {name}"),
                    line: 0,
                    reason: "both units are set to start, and only one of them can stay active".into(),
                });
            }
        }
    }

    fn unreachable(&mut self, name: &str, unit: &Unit) {
        let settings = match conditions::read(self.deps.fs.as_ref(), &unit.files()) {
            Ok(s) => s,
            Err(u) => return self.answer.unsupported(u),
        };
        let hooks: Vec<&Setting> = settings
            .iter()
            .filter(|s| s.section == "Install" && matches!(s.key.as_str(), "WantedBy" | "RequiredBy" | "UpheldBy") && !s.value.is_empty())
            .collect();
        if hooks.iter().flat_map(|s| s.value.split_whitespace()).any(|w| w.ends_with(".device")) {
            return self.answer.skip(1, &format!("{} unit", self.domain), &format!("{name} is started when its device appears"));
        }
        let mut evidence = vec![shown(name, "UnitFileState", unit.first("UnitFileState"))];
        let pullers: Vec<&str> =
            self.units.units.keys().map(String::as_str).filter(|p| *p != name && self.units.linked(p, &PULLS).contains(&name)).collect();
        let reason = if pullers.is_empty() {
            evidence.extend(hooks.iter().map(|s| s.evidence()));
            "enabled, but no unit pulls it in and nothing activates it".to_string()
        } else {
            evidence.extend(pullers.iter().filter_map(|p| self.pull_evidence(p, name)));
            format!("enabled, but pulled in only by {}, which neither the boot target nor an activation starts", pullers.join(" "))
        };
        self.report(KIND_UNREACHABLE, vec![name], Vec::new(), reason, evidence);
    }

    /// Which setting of `puller` starts `name`.
    fn pull_evidence(&self, puller: &str, name: &str) -> Option<Evidence> {
        PULLS.iter().find(|k| self.units.linked(puller, &[*k]).contains(&name)).map(|k| shown(puller, k, name))
    }

    /// The sockets something starts. A distribution also ships sockets for services it leaves to
    /// others (syslog.socket), hooked to nothing.
    fn sockets(&mut self) {
        let started = self.started();
        let used = |n: &str, u: &Unit| u.loaded() && (u.enabled() || u.first("ActiveState") == "active" || started.contains(n));
        for (name, unit) in self.units.units.iter().filter(|(n, u)| n.ends_with(".socket") && used(n, u)) {
            if unit.first("Accept") == "yes" {
                self.accepting_socket(name);
                continue;
            }
            let services: Vec<&str> = unit.words("Triggers").collect();
            if services.is_empty() {
                self.answer.unsupported(Unsupported {
                    construct: format!("the service of {name}"),
                    source: format!("systemctl show {name}"),
                    line: 0,
                    reason: "Triggers= is empty".into(),
                });
            }
            for service in services {
                let state = self.units.get(service).map_or("not-found", |u| u.first("LoadState"));
                if state != "loaded" {
                    let evidence = vec![shown(name, "Triggers", service), shown(service, "LoadState", state)];
                    let reason = format!("activates {service}, which systemd cannot load (LoadState={state})");
                    self.report(KIND_DANGLING_SOCKET, vec![name, service], Vec::new(), reason, evidence);
                }
            }
        }
    }

    /// With `Accept=yes` each connection starts an instance of the template named after the
    /// socket. The socket itself starts without one, and then drops every connection.
    fn accepting_socket(&mut self, name: &str) {
        let stem = name.trim_end_matches(".socket");
        let template = format!("{}@.service", stem.split('@').next().unwrap_or(stem));
        if !self.units.templates.contains(&template) {
            let reason = format!("starts an instance of {template} for each connection, which is not installed");
            self.report(KIND_DANGLING_SOCKET, vec![name, &template], Vec::new(), reason, vec![shown(name, "Accept", "yes")]);
        }
    }
}

/// What a failure of one of the unit's `key` commands does to its job.
fn command_failure(key: &str, unit: &Unit) -> Failure {
    let forked = key == "ExecCondition" || (key == "ExecStart" && matches!(unit.first("Type"), "simple" | "idle"));
    if forked { Failure::FailedLater } else { Failure::Failed }
}

/// The units D-Bus starts on demand: `SystemdService=` in the bus's service files.
fn dbus_units(deps: &Deps<'_>, domain: &str) -> Vec<String> {
    let kind = if domain == "user" { "services" } else { "system-services" };
    let mut roots: Vec<String> = ["/etc", "/run", "/usr/local/share", "/usr/share", "/lib"].map(String::from).into();
    if domain == "user" {
        let home = deps.env.var("HOME").unwrap_or_default();
        roots.push(deps.env.var("XDG_DATA_HOME").filter(|d| !d.is_empty()).unwrap_or_else(|| format!("{home}/.local/share")));
        roots.extend(deps.env.var("XDG_RUNTIME_DIR"));
    }
    let mut units = Vec::new();
    for root in roots {
        let dir = format!("{root}/dbus-1/{kind}");
        for entry in deps.fs.read_dir(Path::new(&dir)).unwrap_or_default() {
            let file = format!("{dir}/{}", entry.name);
            let text = deps.fs.read(Path::new(&file)).unwrap_or_default();
            let settings = conditions::parse(&String::from_utf8_lossy(&text), &file);
            units.extend(settings.into_iter().filter(|s| s.key == "SystemdService").map(|s| s.value));
        }
    }
    units
}
