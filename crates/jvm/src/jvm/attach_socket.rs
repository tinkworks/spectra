//! HotSpot's attach protocol on Linux, as `jcmd` and `jattach` speak it: a Unix socket the JVM
//! opens at `/tmp/.java_pid<pid>` when it gets `SIGQUIT` and finds `.attach_pid<pid>`. One
//! connection carries one command: `1\0jcmd\0<command>\0\0\0`, answered by a status line and the
//! command's output.

use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use spectra_base::clock::{Clock, Sleeper};
use spectra_base::fs::{FileType, Fs};
use spectra_base::proc::CancelToken;

use super::procscan::ProcStatus;
use super::source::{AttachError, Limit, Reply};

/// How long a JVM may take to open its socket, the JDK's `attachTimeout` default.
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
/// How often a wait looks at the socket, the deadline and the cancel token.
const POLL: Duration = Duration::from_millis(10);
/// The longest one read blocks before the deadline and the cancel token are looked at again.
const READ_SLICE: Duration = Duration::from_millis(100);
const SIGQUIT: i32 = 3;

/// When to give up, on the steady clock.
struct Deadline<'a> {
    clock: &'a dyn Clock,
    at: Option<Duration>,
    cancel: Option<&'a CancelToken>,
}

impl<'a> Deadline<'a> {
    fn new(clock: &'a dyn Clock, limit: &'a Limit) -> Deadline<'a> {
        let at = limit.timeout.map(|t| clock.steady().saturating_add(t));
        Deadline { clock, at, cancel: limit.cancel.as_ref() }
    }

    /// The same, and no later than `d` from now.
    fn within(&self, d: Duration) -> Deadline<'a> {
        let cap = self.clock.steady().saturating_add(d);
        Deadline { at: Some(self.at.map_or(cap, |at| at.min(cap))), ..*self }
    }

    fn check(&self) -> Result<(), AttachError> {
        if self.cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(AttachError::Cancelled);
        }
        if self.at.is_some_and(|at| self.clock.steady() >= at) {
            return Err(AttachError::TimedOut);
        }
        Ok(())
    }
}

/// Runs commands in JVMs of this user.
pub(super) struct Attach<'a> {
    pub fs: &'a dyn Fs,
    pub clock: &'a dyn Clock,
    pub sleeper: &'a dyn Sleeper,
    /// This process's effective uid.
    pub euid: u32,
    /// Whether the JVM's counters say it serves attach requests ([`super::perfdata::Counters::attachable`]);
    /// asked only before signalling it.
    pub attachable: &'a dyn Fn() -> bool,
}

impl Attach<'_> {
    /// Runs `command` in the JVM `pid`. `None`, always before the command is sent, means this
    /// path cannot reach the JVM and `jcmd` should try.
    pub fn command(&self, pid: i64, proc: &ProcStatus, command: &str, limit: &Limit) -> Option<Result<Reply, AttachError>> {
        // Root and other users' JVMs stay with jcmd, which knows the JDK's rules for them.
        if proc.euid != self.euid || command.contains('\0') {
            return None;
        }
        // The JVM's own view of /tmp: a container's or a private one differs from this process's.
        let tmp = format!("/proc/{pid}/root/tmp");
        let socket = PathBuf::from(format!("{tmp}/.java_pid{}", proc.ns_pid));
        let deadline = Deadline::new(self.clock, limit);
        if !self.is_open(&socket)? {
            match self.open(pid, proc, &tmp, &socket, &deadline)? {
                Ok(()) => {}
                Err(e) => return Some(Err(e)),
            }
        }
        let stream = match self.connect(&socket, &deadline)? {
            Ok(s) => s,
            Err(e) => return Some(Err(e)),
        };
        Some(exchange(stream, command, &deadline))
    }

    /// Whether the JVM's socket exists. `None` when something else, or somebody else's, is there.
    fn is_open(&self, socket: &Path) -> Option<bool> {
        match self.fs.symlink_metadata(socket) {
            Ok(m) => (m.file_type == FileType::Other && m.uid == self.euid).then_some(true),
            Err(e) if e.kind() == ErrorKind::NotFound => Some(false),
            Err(_) => None,
        }
    }

    /// Asks the JVM to open its socket and waits for it.
    fn open(&self, pid: i64, proc: &ProcStatus, tmp: &str, socket: &Path, deadline: &Deadline<'_>) -> Option<Result<(), AttachError>> {
        // SIGQUIT ends a process that does not catch it, and a Go program that does: only a
        // process that catches it and has HotSpot loaded gets one. A JVM with attach turned off
        // would print a thread dump into its own output; jcmd refuses it without a signal.
        if !proc.catches(SIGQUIT) || !maps_libjvm(self.fs, pid) || !(self.attachable)() {
            return None;
        }
        let trigger = self.fs.host_path(Path::new(&format!("{tmp}/.attach_pid{}", proc.ns_pid)))?;
        let _trigger = match spectra_base::fsutil::create_new(&trigger, 0o600) {
            Ok(()) => Some(Trigger(trigger)),
            // Another client is attaching, and removes its own file.
            Err(e) if e.kind() == ErrorKind::AlreadyExists => None,
            Err(_) => return None,
        };
        spectra_sys::peercred::kill(pid, SIGQUIT).ok()?;
        let deadline = deadline.within(OPEN_TIMEOUT);
        while !self.is_open(socket)? {
            if let Err(e) = deadline.check() {
                return Some(Err(e));
            }
            self.sleeper.sleep(POLL);
        }
        Some(Ok(()))
    }

    fn connect(&self, socket: &Path, deadline: &Deadline<'_>) -> Option<Result<UnixStream, AttachError>> {
        let path = self.fs.host_path(socket)?;
        let deadline = deadline.within(OPEN_TIMEOUT);
        let stream = loop {
            match spectra_sys::peercred::connect_unix(&path) {
                Ok(s) => break s,
                // The JVM is not accepting (stopped, or at a long safepoint) and its queue is
                // full: a blocking connect would hang here.
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(_) => return None,
            }
            if let Err(e) = deadline.check() {
                return Some(Err(e));
            }
            self.sleeper.sleep(POLL);
        };
        // The file could have been replaced since it was looked at; the peer's uid cannot lie.
        (spectra_sys::peercred::peer_uid(stream.as_raw_fd()).ok()? == self.euid).then_some(Ok(stream))
    }
}

/// The `.attach_pid` file, removed when the wait for the JVM ends.
struct Trigger(PathBuf);

impl Drop for Trigger {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Whether `pid` has HotSpot's library loaded.
fn maps_libjvm(fs: &dyn Fs, pid: i64) -> bool {
    fs.read(Path::new(&format!("/proc/{pid}/maps"))).is_ok_and(|m| {
        m.split(|b| *b == b'\n').any(|l| {
            let l = l.strip_suffix(b" (deleted)").unwrap_or(l);
            l.ends_with(b"/libjvm.so")
        })
    })
}

/// Protocol version 1: the version, the operation and its three arguments, each NUL-terminated.
fn request(command: &str) -> Vec<u8> {
    format!("1\0jcmd\0{command}\0\0\0").into_bytes()
}

fn exchange(mut stream: UnixStream, command: &str, deadline: &Deadline<'_>) -> Result<Reply, AttachError> {
    stream.set_read_timeout(Some(READ_SLICE)).map_err(AttachError::Io)?;
    stream.write_all(&request(command)).map_err(AttachError::Io)?;
    let mut answer = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        deadline.check()?;
        match stream.read(&mut buf) {
            Ok(0) => return parse_reply(&answer).map_err(AttachError::Io),
            Ok(n) => answer.extend_from_slice(&buf[..n]),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => {}
            Err(e) => return Err(AttachError::Io(e)),
        }
    }
}

/// `<status>\n<output>`.
fn parse_reply(answer: &[u8]) -> io::Result<Reply> {
    let bad = |what: &'static str| io::Error::new(ErrorKind::InvalidData, what);
    let end = answer.iter().position(|b| *b == b'\n').ok_or_else(|| bad("the JVM closed the attach connection without a status"))?;
    let (status, output) = (&answer[..end], &answer[end + 1..]);
    let status: i32 =
        std::str::from_utf8(status).ok().and_then(|s| s.trim().parse().ok()).ok_or_else(|| bad("unreadable attach status"))?;
    Ok(Reply { ok: status == 0, text: output.to_vec() })
}

// Off Linux nothing connects.
#[cfg(all(test, target_os = "linux"))]
mod tests;
