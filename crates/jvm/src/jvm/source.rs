//! Where JVM data comes from: the JVMs themselves when this host allows it, else the JDK's tools.
//!
//! `jps`, `jstat` and `jcmd` each start a JVM of their own to read a file or a socket. A
//! [`JvmSource`] reads those directly: [`HostJvms`] parses the [`super::perfdata`] files and
//! speaks the attach protocol. A source answers `None` for what it cannot reach, and the
//! caller runs the tool as before. [`ToolsOnly`] never answers, so recorded cases replay their
//! `jps`, `jstat` and `jcmd` calls.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use spectra_base::clock::{Clock, Sleeper, SystemClock, SystemSleeper};
use spectra_base::fs::{FileType, Fs, OsFs};
use spectra_base::hostos::Kind;
use spectra_base::proc::{CancelToken, Cmd, Output, RunError, Runner};

use super::darwin::{DarwinHost, SystemCalls};
use super::perfdata::{Counters, PerfError};
use super::procscan::{self, ProcStatus};

/// When to give up on a JVM that does not answer; by default never, as with an unbounded [`Cmd`].
#[derive(Clone, Debug, Default)]
pub struct Limit {
    pub timeout: Option<Duration>,
    pub cancel: Option<CancelToken>,
}

/// A JVM's answer to a diagnostic command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reply {
    /// Whether the command ran; otherwise `text` says why not.
    pub ok: bool,
    pub text: Vec<u8>,
}

/// Why a JVM that was reached gave no answer.
#[derive(Debug)]
pub enum AttachError {
    TimedOut,
    Cancelled,
    Io(io::Error),
}

/// The data behind `jps`, `jstat` and `jcmd`. `None` always means "use the tool instead".
pub trait JvmSource: Send + Sync {
    /// The JVMs `jps -l` would list: pid and main class (or jar path).
    fn jvms(&self) -> Option<BTreeMap<i64, String>>;
    /// The counters `jstat` reads.
    fn counters(&self, pid: i64) -> Option<Counters>;
    /// Runs one diagnostic command, as `jcmd <pid> <command>`. `None` is only returned before the
    /// command was sent, so falling back never runs it twice.
    fn command(&self, pid: i64, command: &str, limit: &Limit) -> Option<Result<Reply, AttachError>>;
}

/// Answers nothing: everything goes through the JDK's tools.
#[derive(Clone, Copy, Debug, Default)]
pub struct ToolsOnly;

impl JvmSource for ToolsOnly {
    fn jvms(&self) -> Option<BTreeMap<i64, String>> {
        None
    }

    fn counters(&self, _: i64) -> Option<Counters> {
        None
    }

    fn command(&self, _: i64, _: &str, _: &Limit) -> Option<Result<Reply, AttachError>> {
        None
    }
}

/// The largest counters file read; HotSpot's default is 32 KiB (`-XX:PerfDataMemorySize`).
const MAX_PERF_DATA: u64 = 4 << 20;

/// Where OpenJ9 JVMs (IBM Semeru) announce themselves: `<id>/attachInfo`, `<id>` being the pid
/// unless `-Dcom.ibm.tools.attach.id` names another.
const OPENJ9_DIR: &str = ".com_ibm_tools_attach";

/// How much of an `attachInfo` is read; `processId` is among its first lines.
const MAX_ATTACH_INFO: usize = 4096;

/// This host's JVMs, on Linux and macOS: elsewhere it answers nothing.
#[derive(Clone)]
pub struct HostJvms {
    os: Kind,
    fs: Arc<dyn Fs>,
    darwin: Arc<dyn DarwinHost>,
    clock: Arc<dyn Clock>,
    sleeper: Arc<dyn Sleeper>,
}

impl Default for HostJvms {
    fn default() -> Self {
        HostJvms {
            os: Kind::current(),
            fs: Arc::new(OsFs),
            darwin: Arc::new(SystemCalls),
            clock: Arc::new(SystemClock),
            sleeper: Arc::new(SystemSleeper),
        }
    }
}

/// A counters file that may belong to a running JVM.
struct Candidate {
    pid: i64,
    proc: ProcStatus,
    path: String,
}

impl HostJvms {
    /// Where this host's JVMs keep their files: on macOS each user has a directory of their own.
    fn temp_dir(&self) -> Option<String> {
        match self.os {
            Kind::Linux => Some("/tmp".to_string()),
            Kind::Darwin => self.darwin.temp_dir(),
            _ => None,
        }
    }

    /// `/tmp` as the JVM `pid` sees it: a container's or a private one differs from this process's.
    fn jvm_temp_dir(&self, pid: i64) -> Option<String> {
        match self.os {
            Kind::Linux => Some(format!("/proc/{pid}/root/tmp")),
            _ => self.temp_dir(),
        }
    }

    fn status(&self, pid: i64) -> Option<ProcStatus> {
        match self.os {
            Kind::Darwin => self.darwin.status(pid),
            _ => ProcStatus::read(self.fs.as_ref(), pid),
        }
    }

    fn euid(&self) -> Option<u32> {
        match self.os {
            Kind::Darwin => self.darwin.euid(),
            _ => procscan::self_euid(self.fs.as_ref()),
        }
    }

    /// Whether `pid` has a file mapped for which `wanted` holds. It is given the path, on Linux
    /// with the rest of its line in `maps` before it.
    fn maps_file(&self, pid: i64, wanted: &dyn Fn(&[u8]) -> bool) -> io::Result<bool> {
        if self.os == Kind::Darwin {
            return self.darwin.maps_file(pid, wanted);
        }
        let maps = self.fs.read(Path::new(&format!("/proc/{pid}/maps")))?;
        Ok(maps.split(|b| *b == b'\n').any(wanted))
    }

    /// `<tmp>/hsperfdata_*/<n>` for every number `n`, as (n, path).
    fn perf_files(&self, tmp: &str) -> io::Result<Vec<(i64, String)>> {
        let mut found = Vec::new();
        for dir in self.fs.read_dir(Path::new(tmp))? {
            if dir.file_type != FileType::Dir || !dir.name.starts_with("hsperfdata_") {
                continue;
            }
            let dir = format!("{tmp}/{}", dir.name);
            // Another user may keep theirs unreadable.
            for f in self.fs.read_dir(Path::new(&dir)).unwrap_or_default() {
                if let Ok(pid) = f.name.parse::<i64>() {
                    found.push((pid, format!("{dir}/{}", f.name)));
                }
            }
        }
        Ok(found)
    }

    /// The files in this host's temporary directory, then those of Linux containers, whose JVMs
    /// have another pid and another `/tmp` of their own (jps lists both).
    fn candidates(&self) -> Option<Vec<Candidate>> {
        let mut all = Vec::new();
        for (pid, path) in self.perf_files(&self.temp_dir()?).ok()? {
            if let Some(proc) = self.status(pid) {
                all.push(Candidate { pid, proc, path });
            }
        }
        if self.os != Kind::Linux {
            return Some(all);
        }
        for e in self.fs.read_dir(Path::new("/proc")).ok()? {
            let Ok(pid) = e.name.parse::<i64>() else { continue };
            let Some(proc) = self.status(pid).filter(|p| p.nested) else { continue };
            let files = self.perf_files(&format!("/proc/{pid}/root/tmp")).unwrap_or_default();
            if let Some((_, path)) = files.into_iter().find(|(n, _)| *n == proc.ns_pid) {
                all.push(Candidate { pid, proc, path });
            }
        }
        Some(all)
    }

    /// Whether an OpenJ9 JVM that its own `jps` would list is running. It keeps no counters file.
    /// As for jps, an `attachInfo` this user may not read does not count.
    fn openj9_running(&self) -> bool {
        // OpenJ9 uses `/tmp`; on macOS the user's own directory is looked at as well, to be safe.
        let dirs = BTreeSet::from([Some("/tmp".to_string()), self.temp_dir()]);
        dirs.into_iter().flatten().any(|tmp| self.openj9_in(&format!("{tmp}/{OPENJ9_DIR}")))
    }

    fn openj9_in(&self, dir: &str) -> bool {
        let entries = self.fs.read_dir(Path::new(dir)).unwrap_or_default();
        entries.iter().filter(|e| e.file_type == FileType::Dir).any(|e| {
            let mut buf = vec![0; MAX_ATTACH_INFO];
            // Anyone can write here: `read_at` refuses a FIFO, which would block.
            let Ok(n) = self.fs.read_at(Path::new(&format!("{dir}/{}/attachInfo", e.name)), 0, &mut buf) else {
                return false;
            };
            let info = String::from_utf8_lossy(&buf[..n]);
            let pid = info.lines().find_map(|l| l.strip_prefix("processId=")?.trim().parse().ok());
            // A killed JVM leaves its entry behind.
            pid.is_some_and(|pid| self.status(pid).is_some())
        })
    }

    /// Whether the running process `c.pid` keeps `c.path` mapped. A killed JVM leaves its file
    /// behind, and its pid may since belong to another program. `None` when the kernel keeps the
    /// mappings from this process: another user's JVM, or one with a capability Spectra lacks.
    fn is_live(&self, c: &Candidate) -> Option<bool> {
        let Ok(meta) = self.fs.symlink_metadata(Path::new(&c.path)) else { return Some(false) };
        if meta.file_type != FileType::File || meta.uid != c.proc.euid {
            return Some(false);
        }
        // The directory is part of the match, not all of the path: a container's differs, and on
        // macOS the kernel's starts with /private.
        let Some(start) = c.path.rfind("/hsperfdata_") else { return Some(false) };
        let mapped = &c.path.as_bytes()[start..];
        match self.maps_file(c.pid, &|file| file.ends_with(mapped)) {
            Ok(live) => Some(live),
            // It exited since its status was read.
            Err(e) if e.kind() == io::ErrorKind::NotFound => Some(false),
            Err(_) => None,
        }
    }

    fn read(&self, c: &Candidate) -> io::Result<Result<Counters, PerfError>> {
        let path = Path::new(&c.path);
        let len = self.fs.metadata(path)?.len.min(MAX_PERF_DATA);
        let mut buf = vec![0; usize::try_from(len).unwrap_or(0)];
        let n = self.fs.read_at(path, 0, &mut buf)?;
        Ok(Counters::parse(&buf[..n]))
    }
}

impl JvmSource for HostJvms {
    fn jvms(&self) -> Option<BTreeMap<i64, String>> {
        // Only OpenJ9's own jps can name those.
        if self.openj9_running() {
            return None;
        }
        let mut found = BTreeMap::new();
        let mut seen = BTreeSet::new();
        for c in self.candidates()? {
            if seen.contains(&c.pid) {
                continue;
            }
            let live = self.is_live(&c);
            if live == Some(false) {
                continue;
            }
            // A file this user may not read is one jps does not list either.
            let Ok(counters) = self.read(&c) else { continue };
            // jps lists a readable file without looking at the mappings, so it decides.
            live?;
            // A JVM that is still starting, or an unknown format: jps waits for the one and has
            // its own words for the other.
            found.insert(c.pid, counters.ok()?.main_class());
            seen.insert(c.pid);
        }
        Some(found)
    }

    fn counters(&self, pid: i64) -> Option<Counters> {
        let tmp = self.jvm_temp_dir(pid)?;
        let proc = self.status(pid)?;
        let files = self.perf_files(&tmp).ok()?;
        files
            .into_iter()
            .filter(|(n, _)| *n == proc.ns_pid)
            .map(|(_, path)| Candidate { pid, proc, path })
            .find(|c| self.is_live(c) == Some(true))
            .and_then(|c| self.read(&c).ok()?.ok())
    }

    fn command(&self, pid: i64, command: &str, limit: &Limit) -> Option<Result<Reply, AttachError>> {
        let attach = super::attach_socket::Attach {
            fs: self.fs.as_ref(),
            tmp: self.jvm_temp_dir(pid)?,
            clock: self.clock.as_ref(),
            sleeper: self.sleeper.as_ref(),
            euid: self.euid()?,
            hotspot: &|| self.maps_file(pid, &names_libjvm).unwrap_or(false),
            attachable: &|| self.counters(pid).is_some_and(|c| c.attachable()),
        };
        attach.command(pid, &self.status(pid)?, command, limit)
    }
}

/// Whether a mapped file is HotSpot's library.
fn names_libjvm(file: &[u8]) -> bool {
    let file = file.strip_suffix(b" (deleted)").unwrap_or(file);
    file.ends_with(b"/libjvm.so") || file.ends_with(b"/libjvm.dylib")
}

/// The diagnostic commands sent over the attach socket. They only read (`baseline` keeps a copy of
/// the NMT totals in the JVM); starting a recording, dumping the heap and the like stay with jcmd.
const ATTACH_COMMANDS: &[&str] = &[
    "Compiler.CodeHeap_Analytics",
    "Compiler.codecache",
    "GC.class_histogram",
    "GC.heap_info",
    "ManagementAgent.status",
    "Thread.print",
    "VM.classloader_stats",
    "VM.command_line",
    "VM.metaspace",
    "VM.native_memory",
    "VM.system_properties",
    "VM.version",
];

/// Answers `jcmd <pid> <command>` from a [`JvmSource`], printing what jcmd prints; everything
/// else, and what the source cannot reach, runs on `inner`.
pub struct AttachRunner<'a> {
    pub inner: &'a dyn Runner,
    pub source: &'a dyn JvmSource,
}

impl AttachRunner<'_> {
    fn attached(&self, cmd: &Cmd) -> Option<Result<Output, RunError>> {
        let (pid, command) = cmd.args.split_first().filter(|_| cmd.name == "jcmd")?;
        let pid: i64 = pid.parse().ok().filter(|p| *p > 0)?;
        if !ATTACH_COMMANDS.contains(&command.first()?.as_str()) {
            return None;
        }
        let limit = Limit { timeout: cmd.timeout, cancel: cmd.cancel.clone() };
        let failed = |stderr: Vec<u8>| Output { stdout: format!("{pid}:\n").into_bytes(), stderr, exit_code: 1 };
        Some(match self.source.command(pid, &command.join(" "), &limit)? {
            Ok(reply) if reply.ok => {
                let mut stdout = format!("{pid}:\n").into_bytes();
                stdout.extend_from_slice(if reply.text.is_empty() { b"Command executed successfully\n" } else { &reply.text });
                Ok(Output { stdout, ..Output::default() })
            }
            Ok(reply) => Ok(failed(reply.text)),
            Err(AttachError::Cancelled) => Err(RunError::Cancelled { cmd: cmd.display() }),
            Err(AttachError::TimedOut) => match cmd.timeout {
                Some(after) => Err(RunError::TimedOut { cmd: cmd.display(), after }),
                // The JVM never opened or accepted: jcmd gives up the same way.
                None => Ok(failed(b"the JVM did not respond to the attach request\n".to_vec())),
            },
            Err(AttachError::Io(e)) => Ok(failed(format!("{e}\n").into_bytes())),
        })
    }
}

impl Runner for AttachRunner<'_> {
    fn run(&self, cmd: &Cmd) -> Result<Output, RunError> {
        self.attached(cmd).unwrap_or_else(|| self.inner.run(cmd))
    }

    fn run_streaming(&self, cmd: &Cmd, on_stdout: &mut dyn FnMut(&[u8])) -> Result<Output, RunError> {
        self.inner.run_streaming(cmd, on_stdout)
    }
}

#[cfg(test)]
mod tests;
