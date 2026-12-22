//! Reaping a child with the resource usage the kernel kept for it and every descendant that was
//! waited for inside its tree (`wait4`), which `std::process::Child` does not expose.

use std::io;

/// What `wait4` reports once a child has exited.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reaped {
    /// The exit code; `None` when a signal ended it.
    pub code: Option<i32>,
    /// The terminating signal; `None` for a normal exit.
    pub signal: Option<i32>,
    /// User CPU time of the child and every descendant its tree waited for, in microseconds.
    pub user_micros: u64,
    /// System CPU time, same scope.
    pub system_micros: u64,
    /// The resident set of the largest single process in that scope, in KiB (`ru_maxrss`: KiB on
    /// Linux, bytes on macOS, normalised here). Not a sum over the tree. Linux keeps it over `execve`, so
    /// there it is never below what the caller held when it started the child.
    pub max_rss_kib: u64,
}

/// Reaps `pid` if it has exited: `Ok(None)` while it still runs. Once this returns `Some` the pid
/// is gone, so a later `Child::wait` on it fails with ECHILD.
pub fn try_wait4(pid: u32) -> io::Result<Option<Reaped>> {
    wait4(pid, libc::WNOHANG)
}

/// Waits for `pid` to exit and reaps it, so the caller can take the time of the exit itself,
/// not the time it noticed.
pub fn wait4_blocking(pid: u32) -> io::Result<Reaped> {
    wait4(pid, 0)?.ok_or_else(|| io::Error::other("wait4 returned without a child"))
}

/// Blocks until `pid` has exited, without reaping it: it stays a zombie, still listed and
/// readable in the process table, until [`try_wait4`] or [`wait4_blocking`] collects it.
pub fn wait_exit_without_reaping(pid: u32) -> io::Result<()> {
    let id = libc::id_t::from(pid);
    loop {
        // SAFETY: an all-zero siginfo_t is a valid out-parameter.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is a valid, writable siginfo_t for the call; WNOWAIT leaves the child to be reaped.
        let rc = unsafe { libc::waitid(libc::P_PID, id, &mut info, libc::WEXITED | libc::WNOWAIT) };
        if rc == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

fn wait4(pid: u32, flags: libc::c_int) -> io::Result<Option<Reaped>> {
    let pid = libc::pid_t::try_from(pid).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let mut status: libc::c_int = 0;
    // SAFETY: an all-zero rusage is a valid value to overwrite.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    loop {
        // SAFETY: `status` and `ru` are valid, writable out-parameters for the call.
        let got = unsafe { libc::wait4(pid, &mut status, flags, &mut ru) };
        if got == 0 {
            return Ok(None);
        }
        if got < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        break;
    }
    // `time_t` is 64-bit on both hosts; `suseconds_t` is 32-bit on macOS and 64-bit on Linux.
    #[allow(clippy::unnecessary_cast)]
    let micros = |t: libc::timeval| {
        u64::try_from(t.tv_sec as i64).unwrap_or(0).saturating_mul(1_000_000).saturating_add(u64::try_from(t.tv_usec as i64).unwrap_or(0))
    };
    let maxrss = u64::try_from(ru.ru_maxrss).unwrap_or(0);
    let (code, signal) = if libc::WIFEXITED(status) {
        (Some(libc::WEXITSTATUS(status)), None)
    } else if libc::WIFSIGNALED(status) {
        (None, Some(libc::WTERMSIG(status)))
    } else {
        (None, None)
    };
    Ok(Some(Reaped {
        code,
        signal,
        user_micros: micros(ru.ru_utime),
        system_micros: micros(ru.ru_stime),
        max_rss_kib: if cfg!(target_os = "macos") { maxrss / 1024 } else { maxrss },
    }))
}

#[cfg(all(test, unix))]
#[allow(clippy::disallowed_methods, clippy::zombie_processes)] // real children, reaped by `try_wait4`
mod tests {
    use super::*;

    fn spawn(script: &str) -> std::process::Child {
        std::process::Command::new("sh").args(["-c", script]).spawn().expect("spawn sh")
    }

    fn reap(child: &std::process::Child) -> Reaped {
        loop {
            if let Some(r) = try_wait4(child.id()).expect("wait4") {
                return r;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    #[test]
    fn reports_the_exit_code() {
        let r = reap(&spawn("exit 7"));
        assert_eq!((r.code, r.signal), (Some(7), None));
    }

    #[test]
    fn reports_the_terminating_signal() {
        let r = reap(&spawn("kill -KILL $$"));
        assert_eq!((r.code, r.signal), (None, Some(libc::SIGKILL)));
    }

    #[test]
    fn a_running_child_is_not_reaped() {
        let mut child = spawn("sleep 5");
        assert_eq!(try_wait4(child.id()).expect("wait4"), None);
        child.kill().expect("kill");
        let r = reap(&child);
        assert_eq!(r.signal, Some(libc::SIGKILL));
    }

    #[test]
    fn the_exit_can_be_awaited_without_reaping() {
        let child = spawn("exit 3");
        wait_exit_without_reaping(child.id()).expect("waitid");
        // Still there to reap, with its status intact.
        assert_eq!(reap(&child).code, Some(3));
    }

    #[test]
    fn a_reaped_pid_is_an_error() {
        let child = spawn("exit 0");
        reap(&child);
        assert!(try_wait4(child.id()).is_err());
    }

    #[test]
    fn reports_the_resident_set_of_a_reaped_descendant() {
        // The shell is small; the `dd` it waits for holds a 64 MiB buffer and is gone by then.
        let r = reap(&spawn("dd if=/dev/zero of=/dev/null bs=67108864 count=1 2>/dev/null"));
        assert!((64 * 1024..96 * 1024).contains(&r.max_rss_kib), "{r:?}");
    }
}
