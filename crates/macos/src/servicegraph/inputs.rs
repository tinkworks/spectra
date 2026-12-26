//! What a systemd unit's commands need to be there before they run: programs, environment files, a
//! working directory, accounts, and the paths its other settings name. Checked against systemd 255:
//!
//! - The manager reads the environment files itself, so a missing one fails the job of any kind of
//!   service, even when every command is marked `-` (`Result=resources`).
//! - The command's own process looks up the accounts (exit status 216 and 217), enters the working
//!   directory (200) and then runs the program (203, also when it is a script whose interpreter is
//!   missing). A command marked `-` may fail at any of them.

use std::borrow::Cow;
use std::io::ErrorKind;
use std::path::Path;

use spectra_base::fs::{FileType, Fs};
use spectra_base::proc::{self, Cmd, RunError, Runner};

use super::Unsupported;
use super::conditions::{self, Setting};
use super::systemd::Unit;
use crate::services::systemd::record_field;

/// The name service lookup tool, which also asks what is not in `/etc/passwd`.
const GETENT: &str = "getent";

/// Settings that give the service another root.
const ROOTS: [&str; 2] = ["RootDirectory", "RootImage"];

/// Settings that can put a program where the host has none.
const MOUNTS: [&str; 5] = ["BindPaths", "BindReadOnlyPaths", "MountImages", "ExtensionImages", "ExtensionDirectories"];

/// Settings that can also create the working directory.
const DIRECTORIES: [&str; 6] =
    ["RuntimeDirectory", "StateDirectory", "CacheDirectory", "LogsDirectory", "ConfigurationDirectory", "TemporaryFileSystem"];

/// Settings that list paths which must exist unless marked `-`, as `path` or `path:destination`.
const PATH_LISTS: [&str; 10] = [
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

/// Settings that name one path which must exist.
const PATHS: [&str; 2] = ["NetworkNamespacePath", "IPCNamespacePath"];

/// Where systemd looks for a program given by name alone.
const SEARCH_PATH: [&str; 6] = ["/usr/local/sbin", "/usr/local/bin", "/usr/sbin", "/usr/bin", "/sbin", "/bin"];

/// Emptied at boot and filled by whatever runs: a file missing there now may be there at the start.
const VOLATILE: [&str; 4] = ["/run", "/var/run", "/tmp", "/dev/shm"];

/// How much of a program the kernel reads to find the interpreter in its `#!` line.
const HEAD: usize = 256;

/// How many interpreters that are scripts themselves the kernel follows.
const MAX_INTERPRETERS: usize = 5;

/// One thing a command needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Input {
    pub key: &'static str,
    pub value: String,
    /// Whether the host has it, or why that is not known.
    pub found: Result<bool, String>,
    /// What to say when it does not.
    pub missing: Cow<'static, str>,
}

impl Input {
    pub fn text(&self) -> String {
        format!("{}={}", self.key, self.value)
    }
}

/// The first of `keys` that `unit` sets.
fn set(unit: &Unit, keys: &[&'static str]) -> Option<&'static str> {
    keys.iter().copied().find(|k| !unit.first(k).is_empty())
}

/// Whether `path` is there and `fits`.
fn there(fs: &dyn Fs, path: &Path, fits: fn(FileType) -> bool) -> Result<bool, String> {
    match fs.metadata(path) {
        Ok(info) => Ok(fits(info.file_type)),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Ok(false),
        Err(e) => Err(format!("the path cannot be checked: {e}")),
    }
}

/// [`there`], except that a path which something else may still create is not called missing.
fn there_at_start(fs: &dyn Fs, path: &str, fits: fn(FileType) -> bool) -> Result<bool, String> {
    let path = Path::new(path);
    match there(fs, path, fits)? {
        false if VOLATILE.iter().any(|v| path.starts_with(v)) => Err("missing now, but may be created while the system runs".into()),
        found => Ok(found),
    }
}

/// The program of one `Exec...=` record, `None` when the record names none.
pub(super) fn program(fs: &dyn Fs, unit: &Unit, key: &'static str, record: &str) -> Option<Input> {
    let value = record_field(record, "path").filter(|p| !p.is_empty())?;
    let (found, missing) = match find_program(fs, unit, &value) {
        Ok(Some(path)) => match missing_interpreter(fs, unit, path) {
            Ok(None) => (Ok(true), Cow::default()),
            Ok(Some(gone)) => (Ok(false), format!("its interpreter {gone} does not exist").into()),
            Err(reason) => (Err(reason), Cow::default()),
        },
        Ok(None) => (Ok(false), "the program does not exist".into()),
        Err(reason) => (Err(reason), Cow::default()),
    };
    Some(Input { key, value, found, missing })
}

/// `-` before the program: its failure does not count. The field follows the arguments, which can
/// hold the same text.
pub(super) fn ignores_failure(record: &str) -> bool {
    record.rsplit_once(" ; ignore_errors=").is_some_and(|(_, rest)| rest.starts_with("yes"))
}

/// The file the service `unit` runs as `program`, `None` when it is missing, or why that is not known.
fn find_program(fs: &dyn Fs, unit: &Unit, program: &str) -> Result<Option<String>, String> {
    if let Some(key) = set(unit, &ROOTS) {
        return Err(format!("{key}= gives the service another root, which is not modelled"));
    }
    if program.starts_with('/') {
        return Ok(file_to_run(fs, unit, program)?.then(|| program.to_string()));
    }
    let mut paths = SEARCH_PATH.iter().map(|d| format!("{d}/{program}"));
    let found = paths.find(|p| there(fs, Path::new(p), is_program) == Ok(true)).filter(|_| set(unit, &["ExecSearchPath"]).is_none());
    found.map(Some).ok_or_else(|| "not an absolute path, nor a program in systemd's usual directories".into())
}

fn is_program(t: FileType) -> bool {
    t != FileType::Dir
}

/// Whether the absolute `path` is a file the service `unit` can be told to run.
fn file_to_run(fs: &dyn Fs, unit: &Unit, path: &str) -> Result<bool, String> {
    match (there_at_start(fs, path, is_program), set(unit, &MOUNTS)) {
        (Ok(false), Some(key)) => Err(format!("missing on the host, but {key}= may provide it")),
        (found, _) => found,
    }
}

/// The interpreter that the script `program` needs and the host does not have. An interpreter can be a
/// script too.
fn missing_interpreter(fs: &dyn Fs, unit: &Unit, program: String) -> Result<Option<String>, String> {
    let mut script = program;
    for _ in 0..=MAX_INTERPRETERS {
        let Some(interpreter) = interpreter(fs, &script)? else { return Ok(None) };
        if !interpreter.starts_with('/') {
            return Err(format!("the interpreter in the #! line of {script} is not an absolute path"));
        }
        if !file_to_run(fs, unit, &interpreter).map_err(|e| format!("its interpreter {interpreter}: {e}"))? {
            return Ok(Some(interpreter));
        }
        script = interpreter;
    }
    Err("its interpreters are scripts that need too many others".into())
}

/// What the `#!` line of `path` names, `None` when it has no such line.
fn interpreter(fs: &dyn Fs, path: &str) -> Result<Option<String>, String> {
    let mut head = [0; HEAD];
    let read = fs.read_at(Path::new(path), 0, &mut head).map_err(|e| format!("{path} cannot be read to look for a #! line: {e}"))?;
    let Some(line) = head[..read].strip_prefix(b"#!") else { return Ok(None) };
    let line = line.split(|b| matches!(b, b'\n' | 0)).next().unwrap_or_default();
    let mut words = line.split(|b| matches!(b, b' ' | b'\t')).filter(|w| !w.is_empty());
    Ok(Some(String::from_utf8_lossy(words.next().unwrap_or_default()).into_owned()))
}

/// The environment files that must be there. `show` prints each as `path (ignore_errors=no)`.
pub(super) fn environment_files(fs: &dyn Fs, unit: &Unit) -> Vec<Input> {
    let required = unit.all("EnvironmentFiles").filter(|v| !v.is_empty() && !v.ends_with(" (ignore_errors=yes)"));
    required
        .map(|v| {
            let path = v.strip_suffix(" (ignore_errors=no)").unwrap_or(v);
            let found = if path.contains(['*', '?', '[']) {
                Err("patterns are not expanded".into())
            } else {
                there_at_start(fs, path, |t| t != FileType::Dir)
            };
            Input { key: "EnvironmentFile", value: path.into(), found, missing: "the file does not exist".into() }
        })
        .collect()
}

/// The working directory, unless it may be missing (`!` in `show`'s output, `-` in the unit).
pub(super) fn working_directory(fs: &dyn Fs, unit: &Unit) -> Option<Input> {
    let value = unit.first("WorkingDirectory");
    if value.is_empty() || value.starts_with('!') {
        return None;
    }
    let found = if let Some(key) = set(unit, &ROOTS) {
        Err(format!("{key}= gives the service another root, which is not modelled"))
    } else if !value.starts_with('/') {
        Err("the user's home directory is not looked up".into())
    } else {
        match (there_at_start(fs, value, |t| t == FileType::Dir), set(unit, &DIRECTORIES).or(set(unit, &MOUNTS))) {
            (Ok(false), Some(key)) => Err(format!("missing on the host, but {key}= may provide it")),
            (found, _) => found,
        }
    };
    Some(Input { key: "WorkingDirectory", value: value.into(), found, missing: "the directory does not exist".into() })
}

/// The image, directory or file a mount or swap uses. Devices are units of their own, and what does
/// not look like a path, such as `//server/share`, belongs to a network or virtual file system. Some
/// of those take any text, so a missing path is not a finding.
pub(super) fn mount_source(fs: &dyn Fs, unit: &Unit) -> Option<Input> {
    let value = unit.first("What");
    if !value.starts_with('/') || value.starts_with("//") || value.starts_with("/dev/") {
        return None;
    }
    let found = match there(fs, Path::new(value), |_| true) {
        Ok(false) => Err("missing on the host, which can keep it from being mounted".into()),
        found => found,
    };
    Some(Input { key: "What", value: value.into(), found, missing: Cow::default() })
}

/// The files a socket opens and does not create: `ListenSpecial=` and `ListenUSBFunction=`. `show`
/// prints each as `path (Special)`. A driver may still create one, so a missing one is not a finding.
pub(super) fn listen_paths(fs: &dyn Fs, unit: &Unit) -> Vec<Input> {
    let opened = [("ListenSpecial", " (Special)"), ("ListenUSBFunction", " (USBFunction)")];
    let named = unit.all("Listen").filter_map(|v| opened.iter().find_map(|(key, kind)| Some((*key, v.strip_suffix(kind)?))));
    named
        .map(|(key, path)| {
            let found = match there(fs, Path::new(path), |_| true) {
                Ok(false) => Err("missing on the host, which can keep the socket from starting".into()),
                found => found,
            };
            Input { key, value: path.into(), found, missing: Cow::default() }
        })
        .collect()
}

/// The accounts a unit's commands run as: the setting, the name, and the database that has it.
/// `DynamicUser=` makes up the user and the group.
pub(super) fn accounts(unit: &Unit) -> Vec<(&'static str, String, &'static str)> {
    let dynamic = unit.first("DynamicUser") == "yes";
    let own = ["User", "Group"].into_iter().filter(|_| !dynamic).map(|k| (k, unit.first(k)));
    own.chain(unit.words("SupplementaryGroups").map(|g| ("SupplementaryGroups", g))).filter_map(account).collect()
}

/// The accounts a socket's file is given to.
pub(super) fn socket_accounts(unit: &Unit) -> Vec<(&'static str, String, &'static str)> {
    ["SocketUser", "SocketGroup"].into_iter().map(|k| (k, unit.first(k))).filter_map(account).collect()
}

fn account((key, name): (&'static str, &str)) -> Option<(&'static str, String, &'static str)> {
    let database = if key.ends_with("User") { "passwd" } else { "group" };
    (!name.is_empty()).then(|| (key, name.to_string(), database))
}

/// Whether the host knows the account `name`. systemd needs no entry for root and nobody.
pub(super) fn account_exists(runner: &dyn Runner, database: &str, name: &str) -> Result<bool, String> {
    if matches!(name, "root" | "0" | "nobody" | "65534") {
        return Ok(true);
    }
    match proc::output(runner, &Cmd::new(GETENT, [database, name])) {
        Ok(_) => Ok(true),
        Err(RunError::Exit { code: 2, .. }) => Ok(false),
        Err(RunError::Exit { code, .. }) => Err(format!("getent exited {code}")),
        Err(_) => Err("getent cannot be run".into()),
    }
}

/// The paths the unit's other settings name and the host does not have. Whether the start then
/// fails depends on what else the unit mounts, and in a user manager on what it may do, so they are
/// never a finding.
pub(super) fn missing_paths(fs: &dyn Fs, name: &str, unit: &Unit) -> Vec<Unsupported> {
    let mut out = Vec::new();
    let source = format!("systemctl show {name}");
    let mut need = |key: &str, path: &str| {
        out.extend(absent(fs, path).map(|reason| Unsupported {
            construct: format!("{key}={path}"),
            source: source.clone(),
            line: 0,
            reason,
        }));
    };
    for key in PATH_LISTS {
        for word in unit.words(key).filter(|w| !w.starts_with('-')) {
            let word = word.strip_prefix('+').unwrap_or(word);
            need(key, word.split(':').next().unwrap_or(word));
        }
    }
    for key in PATHS {
        need(key, unit.first(key));
    }
    if ["StandardInput", "StandardOutput", "StandardError"].iter().any(|k| unit.first(k).starts_with("tty")) {
        let tty = unit.first("TTYPath");
        need("TTYPath", if tty.is_empty() { "/dev/console" } else { tty });
    }
    match conditions::read(fs, &unit.files()) {
        Ok(settings) => out.extend(missing_in_files(fs, &settings)),
        Err(u) => out.push(u),
    }
    out
}

/// Why `path` cannot be counted on, `None` when it is there or not set.
fn absent(fs: &dyn Fs, path: &str) -> Option<String> {
    if path.is_empty() {
        return None;
    }
    if path.contains('%') {
        return Some("specifiers are not expanded".into());
    }
    match there(fs, Path::new(path), |_| true) {
        Ok(true) => None,
        Ok(false) => Some("missing on the host, which can keep the service from starting".into()),
        Err(reason) => Some(reason),
    }
}

/// The same for the settings whose paths `show` leaves out: the files of the standard streams, and
/// credentials.
fn missing_in_files(fs: &dyn Fs, settings: &[Setting]) -> Vec<Unsupported> {
    let mut out = Vec::new();
    let mut check = |s: &Setting, path: &str| {
        out.extend(absent(fs, path).map(|reason| Unsupported { construct: s.text(), source: s.file.clone(), line: s.line, reason }));
    };
    let last = |key: &str| settings.iter().rfind(|s| s.key == key);
    if let Some((s, path)) = last("StandardInput").and_then(|s| Some((s, s.value.strip_prefix("file:")?))) {
        check(s, path);
    }
    for s in ["StandardOutput", "StandardError"].into_iter().filter_map(last) {
        let file = ["file:", "append:", "truncate:"].iter().find_map(|p| s.value.strip_prefix(p));
        // The file is created, its directory is not.
        if let Some((dir, _)) = file.and_then(|f| f.rsplit_once('/')) {
            check(s, dir);
        }
    }
    for key in ["LoadCredential", "LoadCredentialEncrypted"] {
        let all: Vec<&Setting> = settings.iter().filter(|s| s.key == key).collect();
        let kept = all.iter().rposition(|s| s.value.is_empty()).map_or(0, |i| i + 1);
        for s in &all[kept..] {
            // Without an absolute path it is one of the manager's own credentials, which may be missing.
            if let Some((_, path)) = s.value.split_once(':').filter(|(_, p)| p.starts_with(['/', '%'])) {
                check(s, path);
            }
        }
    }
    out
}
