//! The live host's answers for [`super::source::HostLoad`]: the CPU count, the working
//! directory, and the bounded allocated-size walk of a root ([`crate::diskusage::walk`]: file
//! count, allocated bytes, and whether the time bound cut it short).
//! This is the one place that reads the real filesystem and clock for `load`.
#![allow(clippy::disallowed_methods)]

use std::os::unix::fs::MetadataExt;
use std::time::{Duration, Instant};

use spectra_base::clock::SystemClock;
use spectra_base::fs::OsFs;

use super::source::RootSize;
use crate::diskusage;
use crate::hostcpu::Ticks;
use crate::procstorm;

/// How long one root is walked, so a huge worktree cannot stall the load check.
pub const ROOT_SIZE_BOUND: Duration = Duration::from_secs(3);

/// Go's `runtime.NumCPU`: the CPUs this process may run on.
pub fn num_cpus() -> usize {
    spectra_sys::num_cpus()
}

/// Go's `os.Getwd`: `$PWD` when it names the current directory, else the kernel's answer.
pub fn getwd() -> Option<String> {
    if let Ok(pwd) = std::env::var("PWD")
        && pwd.starts_with('/')
        && let (Ok(dot), Ok(named)) = (std::fs::metadata("."), std::fs::metadata(&pwd))
        && dot.dev() == named.dev()
        && dot.ino() == named.ino()
    {
        return Some(pwd);
    }
    std::env::current_dir().ok().and_then(|p| p.into_os_string().into_string().ok())
}

/// Walks `path` with Go's `diskusage.Walk` and a [`ROOT_SIZE_BOUND`] deadline: a missing root is
/// an error; what cannot be read below it is skipped.
pub fn walk(path: &str) -> Result<RootSize, String> {
    let deadline = Instant::now() + ROOT_SIZE_BOUND;
    let cancelled = || Instant::now() >= deadline;
    let env = diskusage::Env { fs: &OsFs, clock: &SystemClock, cwd: &getwd, cancelled: &cancelled };
    match diskusage::walk(&env, path, &diskusage::Options { top: 1, ..diskusage::Options::default() }) {
        Ok(r) => Ok(RootSize { files: r.file_count, bytes: r.total_bytes, partial: r.partial }),
        Err(e) => Err(format!("size {path}: {e}")),
    }
}

/// Free bytes on the volume holding `path`: `f_bavail * f_frsize` from `statvfs`.
pub fn disk_free_bytes(path: &str) -> Result<u64, String> {
    let st = spectra_sys::kernel::statvfs(path).map_err(|e| format!("statvfs {path}: {e}"))?;
    Ok(st.bavail.saturating_mul(st.frsize))
}

/// The host's cumulative CPU ticks from Mach on macOS; `None` elsewhere (Linux reads
/// `/proc/stat` through the filesystem seam).
pub fn host_cpu_ticks() -> Option<Ticks> {
    #[cfg(target_os = "macos")]
    {
        spectra_sys::darwin::host_cpu_load_ticks().ok().map(crate::hostcpu::from_mach)
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// Every process from libproc on macOS; `None` elsewhere (Linux reads `/proc` through the
/// filesystem seam).
pub fn storm_procs() -> Option<Vec<procstorm::Proc>> {
    #[cfg(target_os = "macos")]
    {
        let rows = spectra_sys::darwin::list_processes().ok()?;
        Some(rows.into_iter().filter(|r| r.known).map(storm_proc).collect())
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

#[cfg(target_os = "macos")]
fn storm_proc(r: spectra_sys::darwin::ProcRow) -> procstorm::Proc {
    let nanos = i32::try_from(r.start_usec.saturating_mul(1000)).unwrap_or(0);
    procstorm::Proc {
        pid: i64::from(r.pid),
        ppid: i64::from(r.ppid),
        pgid: i64::from(r.pgid),
        uid: i64::from(r.uid),
        command: r.comm,
        start: jiff::Timestamp::new(r.start_sec, nanos).ok(),
    }
}

/// `kern.maxprocperuid` on macOS, this process's finite soft `RLIMIT_NPROC` elsewhere; else 0.
pub fn user_process_limit() -> i64 {
    #[cfg(target_os = "macos")]
    {
        spectra_sys::darwin::sysctl_u32("kern.maxprocperuid").map_or(0, i64::from)
    }
    #[cfg(not(target_os = "macos"))]
    {
        spectra_sys::nproc_rlimit().ok().filter(|(cur, _)| *cur != u64::MAX).map_or(0, |(cur, _)| i64::try_from(cur).unwrap_or(0))
    }
}

/// The working directory of `pid` from libproc on macOS; empty elsewhere or when unreadable.
pub fn process_cwd(pid: i64) -> String {
    #[cfg(target_os = "macos")]
    {
        i32::try_from(pid).ok().and_then(|p| spectra_sys::darwin::proc_cwd(p).ok()).unwrap_or_default()
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pid;
        String::new()
    }
}
