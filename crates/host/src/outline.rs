//! What of a command line may be shown, stored and sent. Any argument can hold a secret, and no
//! list of patterns finds them all, so this names what is safe instead: the program, a known
//! program's subcommand, plain paths, and how many arguments are left out.
//!
//! [`outline`] needs the arguments with their boundaries. A listing's joined line has none (half
//! of an argument with a space can look like a path), so [`unread`] shows only its program.

use std::path::Path;

use spectra_base::fs::Fs;
use spectra_base::hostos::Kind;

use crate::process::{self, Info, Seams};

/// The most of an outline that is kept, without the count.
const MAX_CHARS: usize = 200;
/// The kernels cut the names they keep to 15 (Linux) or 16 (macOS) bytes.
const KERNEL_NAME_MIN_CUT: usize = 15;
/// The name of a program that has none to show.
const UNKNOWN: &str = "unknown";

/// Programs whose first argument is a subcommand when it is a plain word.
const WITH_SUBCOMMAND: &[&str] = &[
    "brew", "bun", "bundle", "cargo", "docker", "gh", "git", "go", "gradle", "gradlew", "just", "kubectl", "make", "npm", "npx", "pnpm",
    "rustup", "spectra", "swift", "uv", "yarn",
];

/// The top folders an absolute path starts with. Without this a key in base64 that starts with a
/// slash, or the path of a webhook, would pass as a file.
const TOP_FOLDERS: &[&str] = &[
    "Applications",
    "Library",
    "Network",
    "System",
    "Users",
    "Volumes",
    "__w",
    "bin",
    "builds",
    "dev",
    "etc",
    "home",
    "lib",
    "lib64",
    "media",
    "mnt",
    "nix",
    "opt",
    "private",
    "proc",
    "root",
    "run",
    "sbin",
    "snap",
    "srv",
    "sys",
    "tmp",
    "usr",
    "var",
    "work",
    "workspace",
];

/// Who a process is. It can write anything into `argv[0]`, so that is shown only when the kernel
/// agrees with it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Program {
    /// The name a listing has. A process can change it.
    pub given: String,
    /// The name the kernel took from the executable (macOS `p_comm`); empty when unknown.
    pub kernel: String,
    /// The path of the executable, from the kernel; empty when unknown.
    pub exe: String,
}

impl Program {
    /// One the kernel named.
    pub fn from_kernel(name: &str) -> Program {
        Program { kernel: name.to_string(), ..Program::default() }
    }

    /// A Linux process: it can change its `comm`, but not `/proc/<pid>/exe`.
    pub fn from_linux(fs: &dyn Fs, pid: i64, comm: &str) -> Program {
        let (exe, _) = process::linux_exe(fs, &format!("/proc/{pid}"));
        Program { given: comm.to_string(), kernel: String::new(), exe }
    }

    pub fn from_info(p: &Info) -> Program {
        Program { given: p.command.clone(), kernel: p.bsd_name.clone(), exe: p.executable_path.clone() }
    }

    fn exe_name(&self) -> &str {
        base(&self.exe)
    }

    /// Whether `name` is this program's. With neither name from the kernel, a plain one passes.
    fn is_named(&self, name: &str) -> bool {
        let known = [self.exe_name(), self.kernel.as_str()];
        if known.iter().all(|k| k.is_empty()) {
            return plain(name);
        }
        known.iter().any(|k| !k.is_empty() && (name == *k || (plain(name) && same_program(name, k))))
    }

    /// The name to show for it.
    pub fn name(&self) -> String {
        if self.is_named(&self.given) {
            return self.given.clone();
        }
        let known = [self.exe_name(), self.kernel.as_str()];
        printable(known.into_iter().find(|k| !k.is_empty()).unwrap_or(UNKNOWN))
    }

    /// [`Program::name`], or else the one in its outline: a Linux process can put a sentence into
    /// its name (`tmux: server`).
    pub fn name_beside(&self, outline: &str) -> String {
        match (self.name(), base(outline.split(' ').next().unwrap_or_default())) {
            (n, program) if n == UNKNOWN && !program.is_empty() => program.to_string(),
            (n, _) => n,
        }
    }

    /// `argv0` when it is this program's, else the executable, else [`Program::name`].
    fn shown(&self, argv0: &str) -> String {
        if (plain(argv0) && self.is_named(base(argv0))) || (!argv0.is_empty() && argv0 == self.exe) {
            return printable(argv0);
        }
        if self.exe.is_empty() { self.name() } else { printable(&self.exe) }
    }
}

/// The outline of a process's arguments, `argv[0]` first; empty without any.
pub fn outline(program: &Program, argv: &[String]) -> String {
    let Some(argv0) = argv.first() else { return String::new() };
    let mut shown = vec![program.shown(argv0)];
    let subcommands = WITH_SUBCOMMAND.contains(&base(&shown[0]));
    for (i, pair) in argv.windows(2).enumerate() {
        let (before, arg) = (&pair[0], pair[1].as_str());
        // What follows a flag can be its value.
        if (i == 0 && subcommands && is_subcommand(arg)) || (is_path(arg) && (i == 0 || !before.starts_with('-'))) {
            shown.push(arg.to_string());
        }
    }
    let line = cut(&shown.join(" "));
    match argv.len() - shown.len() {
        0 => line,
        1 => format!("{line} (1 more argument)"),
        n => format!("{line} ({n} more arguments)"),
    }
}

/// The outline of a joined command line, for when the arguments can't be read: the program only.
pub fn unread(program: &Program, line: &str) -> String {
    let alone = line == program.exe || !line.contains(char::is_whitespace);
    let argv0 = match line.strip_prefix(program.exe.as_str()) {
        Some(rest) if !program.exe.is_empty() && (rest.is_empty() || rest.starts_with(' ')) => program.exe.as_str(),
        _ => line.split_whitespace().next().unwrap_or_default(),
    };
    let shown = cut(&program.shown(argv0));
    if alone { shown } else { format!("{shown} (arguments not shown)") }
}

/// The name and the outline of a listed process. It asks the kernel for what the listing left
/// out, so only the few processes a report names should come here.
pub fn of_listed(s: &Seams<'_>, p: &Info) -> (String, String) {
    let mut program = Program::from_info(p);
    if s.os.resolve() == Kind::Darwin
        && let Some(d) = s.source.details(&[p.pid]).remove(&p.pid)
    {
        program.kernel = d.bsd_name;
        program.exe = d.executable_path;
    }
    let argv = process::host_argv_for(s, p.pid, &p.full_command_line);
    let line = if argv.is_empty() { unread(&program, &p.full_command_line) } else { outline(&program, &argv) };
    (program.name_beside(&line), line)
}

/// [`of_listed`] from the listing alone.
pub fn of_unread(p: &Info) -> (String, String) {
    let program = Program::from_info(p);
    let line = unread(&program, &p.full_command_line);
    (program.name_beside(&line), line)
}

/// The argv of a Linux process, from `/proc/<pid>/cmdline`.
pub fn linux_argv(fs: &dyn Fs, pid: i64) -> Vec<String> {
    fs.read(Path::new(&format!("/proc/{pid}/cmdline"))).map(|b| process::split_cmdline(&b)).unwrap_or_default()
}

fn plain(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || "/._-+".contains(c))
}

fn is_subcommand(arg: &str) -> bool {
    arg.len() <= 20 && arg.starts_with(|c: char| c.is_ascii_lowercase()) && arg.chars().all(|c| c.is_ascii_lowercase() || c == '-')
}

fn is_path(arg: &str) -> bool {
    let top = || arg.strip_prefix('/').and_then(|p| p.split('/').next()).is_some_and(|t| TOP_FOLDERS.contains(&t));
    plain(arg) && (arg.starts_with("./") || arg.starts_with("../") || top())
}

/// Whether two names are one program's: `-zsh` and `zsh`, `python3.14` and `Python`, or one cut
/// by the kernel.
fn same_program(a: &str, b: &str) -> bool {
    let is_cut = |short: &str, long: &str| short.len() >= KERNEL_NAME_MIN_CUT && long.starts_with(short);
    let stem = |s: &str| s.trim_start_matches('-').trim_end_matches(|c: char| c.is_ascii_digit() || c == '.').to_lowercase();
    let (x, y) = (stem(a), stem(b));
    is_cut(a, b) || is_cut(b, a) || (!x.is_empty() && x == y)
}

fn base(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or_default()
}

/// No line break or escape sequence gets out.
pub fn printable(s: &str) -> String {
    s.replace(char::is_control, "?")
}

fn cut(s: &str) -> String {
    match s.char_indices().nth(MAX_CHARS) {
        Some((i, _)) => format!("{}\u{2026}", &s[..i]),
        None => s.to_string(),
    }
}

#[cfg(test)]
mod tests;
