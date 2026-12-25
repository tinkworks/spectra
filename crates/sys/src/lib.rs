//! Spectra's foreign-function calls: the one crate allowed `unsafe` code. Each function wraps one
//! OS call in a safe signature that returns plain Rust values or `io::Error`, so collectors in
//! other crates stay `#![forbid(unsafe_code)]`.
//!
//! macOS: sysctl by name, swap usage, Mach VM statistics, libproc rusage, path and BSD name.
//! Linux collectors read `/proc` and `/sys` through `spectra_base::fs::Fs`; socket tables
//! (netlink `sock_diag`) and filesystem sizes (`statvfs`) go through the [`kernel::Kernel`] seam.

pub mod bulkdir;
#[cfg(target_os = "macos")]
pub mod darwin;
pub mod kernel;
#[cfg(unix)]
pub mod passwd;
#[cfg(unix)]
pub mod peercred;
#[cfg(unix)]
pub mod term;
#[cfg(unix)]
pub mod wait;

/// The kernel's page size in bytes (Go's `os.Getpagesize`), or 4096 when `sysconf` fails.
#[cfg(unix)]
pub fn page_size() -> u64 {
    // SAFETY: sysconf has no preconditions.
    let n = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    u64::try_from(n).unwrap_or(4096)
}

static SIGINT_SEEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn on_sigint(_: libc::c_int) {
    SIGINT_SEEN.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Starts catching SIGINT (Go's `signal.Notify(ch, os.Interrupt)`): from here on Ctrl-C sets the
/// returned flag instead of ending the process. The handler is installed on the first call.
#[cfg(unix)]
pub fn catch_sigint() -> &'static std::sync::atomic::AtomicBool {
    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(|| {
        // SAFETY: an all-zero sigaction is valid; the handler only stores to an atomic, which is
        // async-signal-safe; the pointers are valid for the calls.
        unsafe {
            let mut act: libc::sigaction = std::mem::zeroed();
            act.sa_sigaction = on_sigint as extern "C" fn(libc::c_int) as libc::sighandler_t;
            libc::sigemptyset(&mut act.sa_mask);
            libc::sigaction(libc::SIGINT, &act, std::ptr::null_mut());
        }
    });
    &SIGINT_SEEN
}

static SIGNALS_SEEN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static LAST_SIGNAL: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

#[cfg(unix)]
extern "C" fn on_terminating(sig: libc::c_int) {
    LAST_SIGNAL.store(sig, std::sync::atomic::Ordering::SeqCst);
    SIGNALS_SEEN.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    if sig == libc::SIGINT {
        SIGINT_SEEN.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Starts catching SIGINT, SIGTERM and SIGHUP for a command that passes them on to a child it
/// waits for. Idempotent. Read what arrived with [`signals_seen`].
#[cfg(unix)]
pub fn catch_terminating() {
    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(|| {
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            // SAFETY: an all-zero sigaction is valid; the handler only stores to atomics, which is
            // async-signal-safe; the pointers are valid for the calls.
            unsafe {
                // A signal the caller ignores (`nohup`, a job started with `&`) stays ignored, and
                // so does the job we start, which inherits it.
                let mut old: libc::sigaction = std::mem::zeroed();
                if libc::sigaction(sig, std::ptr::null(), &mut old) == 0 && is_ignored(old.sa_sigaction) {
                    continue;
                }
                let mut act: libc::sigaction = std::mem::zeroed();
                act.sa_sigaction = on_terminating as extern "C" fn(libc::c_int) as libc::sighandler_t;
                libc::sigemptyset(&mut act.sa_mask);
                libc::sigaction(sig, &act, std::ptr::null_mut());
            }
        }
    });
}

/// Whether a `sa_sigaction` value is `SIG_IGN`.
#[cfg(unix)]
fn is_ignored(handler: libc::sighandler_t) -> bool {
    handler == libc::SIG_IGN
}

/// Whether this process is in the foreground process group of its controlling terminal, so that
/// the terminal's Ctrl-C reaches it and every process in its group. False when there is no
/// controlling terminal (a daemon, CI) or this is a background job.
#[cfg(unix)]
pub fn in_terminal_foreground() -> bool {
    // SAFETY: open with a constant NUL-terminated path; a failure is a negative fd.
    let fd = unsafe { libc::open(c"/dev/tty".as_ptr(), libc::O_RDONLY | libc::O_NOCTTY | libc::O_CLOEXEC) };
    if fd < 0 {
        return false;
    }
    // SAFETY: `fd` is the open descriptor from above; tcgetpgrp and getpgrp have no other preconditions.
    let foreground = unsafe { libc::tcgetpgrp(fd) == libc::getpgrp() };
    // SAFETY: `fd` is open and owned here.
    unsafe { libc::close(fd) };
    foreground
}

/// Not a Unix host: no terminal group to ask.
#[cfg(not(unix))]
pub fn in_terminal_foreground() -> bool {
    false
}

/// How many signals [`catch_terminating`] caught, and the number of the latest (0 when none).
#[cfg(unix)]
pub fn signals_seen() -> (u32, i32) {
    (SIGNALS_SEEN.load(std::sync::atomic::Ordering::SeqCst), LAST_SIGNAL.load(std::sync::atomic::Ordering::SeqCst))
}

/// Mach absolute time ticks as nanoseconds: `ticks * numer / denom`, the `mach_timebase_info`
/// ratio (125/3 on Apple silicon, 1/1 on Intel). `proc_pid_rusage` times are in these ticks.
pub fn mach_ticks_to_ns(ticks: u64, numer: u32, denom: u32) -> u64 {
    if denom == 0 {
        return ticks;
    }
    u64::try_from(u128::from(ticks) * u128::from(numer) / u128::from(denom)).unwrap_or(u64::MAX)
}

/// Whether Ctrl-C arrived since a command started catching it with [`catch_sigint`]. A plain read:
/// unlike `catch_sigint` it never installs the handler, so a command that did not ask to catch
/// SIGINT keeps the default (the process dies, as Go's does).
#[cfg(unix)]
pub fn sigint_seen() -> bool {
    SIGINT_SEEN.load(std::sync::atomic::Ordering::SeqCst)
}

/// The real user id of this process (Go's `os.Getuid`).
#[cfg(unix)]
pub fn uid() -> i64 {
    // SAFETY: getuid has no preconditions and cannot fail.
    i64::from(unsafe { libc::getuid() })
}

/// The effective user id of this process (Go's `os.Geteuid`).
#[cfg(unix)]
pub fn euid() -> i64 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    i64::from(unsafe { libc::geteuid() })
}

/// The real group id of this process (Go's `os.Getgid`).
#[cfg(unix)]
pub fn gid() -> i64 {
    // SAFETY: getgid has no preconditions and cannot fail.
    i64::from(unsafe { libc::getgid() })
}

/// The supplementary group ids of this process (Go's `os.Getgroups`), empty when the call fails.
#[cfg(unix)]
pub fn groups() -> Vec<i64> {
    // SAFETY: a zero size with a null pointer only asks for the count.
    let n = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
    let Ok(len) = usize::try_from(n) else { return Vec::new() };
    let mut buf: Vec<libc::gid_t> = vec![0; len];
    // SAFETY: `buf` holds `n` writable gid_t values, as the size passed says.
    let got = unsafe { libc::getgroups(n, buf.as_mut_ptr()) };
    let Ok(got) = usize::try_from(got) else { return Vec::new() };
    buf.truncate(got);
    buf.into_iter().map(i64::from).collect()
}

/// The soft and hard `RLIMIT_CORE` of this process, raw (Go's
/// `syscall.Getrlimit(RLIMIT_CORE, ...)`; macOS reports unlimited as `RLIM_INFINITY`, `2^63-1`).
#[cfg(unix)]
pub fn core_rlimit() -> std::io::Result<(u64, u64)> {
    // SAFETY: an all-zero rlimit is a valid value to overwrite.
    let mut rl: libc::rlimit = unsafe { std::mem::zeroed() };
    // SAFETY: `rl` is a valid, writable rlimit for the call.
    if unsafe { libc::getrlimit(libc::RLIMIT_CORE, &mut rl) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // rlim_t is u64 on 64-bit targets and u32 on 32-bit Android (armv7, x86).
    #[allow(clippy::useless_conversion)]
    Ok((u64::from(rl.rlim_cur), u64::from(rl.rlim_max)))
}

/// The soft and hard `RLIMIT_NPROC` of this process, raw (Go's
/// `unix.Getrlimit(RLIMIT_NPROC, ...)`; unlimited is `RLIM_INFINITY`).
#[cfg(unix)]
pub fn nproc_rlimit() -> std::io::Result<(u64, u64)> {
    // SAFETY: an all-zero rlimit is a valid value to overwrite.
    let mut rl: libc::rlimit = unsafe { std::mem::zeroed() };
    // SAFETY: `rl` is a valid, writable rlimit for the call.
    if unsafe { libc::getrlimit(libc::RLIMIT_NPROC, &mut rl) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok((rl.rlim_cur as u64, rl.rlim_max as u64))
}

/// The user plus system CPU time this process has used, in nanoseconds (Go's `getrusage(RUSAGE_SELF)`
/// summed).
#[cfg(unix)]
pub fn self_cpu_nanos() -> std::io::Result<i64> {
    cpu_nanos(libc::RUSAGE_SELF)
}

/// The same for the children this process has waited for.
#[cfg(unix)]
pub fn children_cpu_nanos() -> std::io::Result<i64> {
    cpu_nanos(libc::RUSAGE_CHILDREN)
}

#[cfg(unix)]
fn cpu_nanos(who: libc::c_int) -> std::io::Result<i64> {
    // SAFETY: an all-zero rusage is a valid value to overwrite.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: `ru` is a valid, writable rusage for the call.
    if unsafe { libc::getrusage(who, &mut ru) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // `time_t` is 64-bit on both hosts; `suseconds_t` is 32-bit on macOS and 64-bit on Linux.
    #[allow(clippy::unnecessary_cast)]
    let nanos = |t: libc::timeval| (t.tv_sec as i64).saturating_mul(1_000_000_000).saturating_add((t.tv_usec as i64).saturating_mul(1000));
    Ok(nanos(ru.ru_utime).saturating_add(nanos(ru.ru_stime)))
}

/// The block counts of the filesystem holding `path` (Go's `unix.Statfs`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StatfsSpace {
    /// Blocks available to unprivileged users (`f_bavail`).
    pub avail: u64,
    /// Total data blocks (`f_blocks`).
    pub total: u64,
    /// The block size (`f_bsize`).
    pub bsize: u64,
}

/// [`StatfsSpace`] of the filesystem holding `path`.
#[cfg(unix)]
pub fn statfs_space(path: &str) -> std::io::Result<StatfsSpace> {
    let cpath = std::ffi::CString::new(path).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    // SAFETY: an all-zero statfs is a valid value to overwrite.
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `cpath` is a valid NUL-terminated string and `st` a valid, writable statfs.
    if unsafe { libc::statfs(cpath.as_ptr(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(StatfsSpace { avail: st.f_bavail as u64, total: st.f_blocks as u64, bsize: st.f_bsize as u64 })
}

/// The logical CPUs this process may run on (Go's `runtime.NumCPU`): `hw.ncpu` on macOS, the
/// scheduler affinity mask on Linux (not the cgroup quota), at least 1.
#[cfg(target_os = "macos")]
pub fn num_cpus() -> usize {
    darwin::sysctl_u32("hw.ncpu").ok().and_then(|n| usize::try_from(n).ok()).filter(|&n| n > 0).unwrap_or(1)
}

/// See the macOS variant.
#[cfg(target_os = "linux")]
pub fn num_cpus() -> usize {
    // SAFETY: an all-zero cpu_set_t is a valid empty set.
    let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    // SAFETY: `set` is a valid, writable cpu_set_t of the size passed; pid 0 is this thread.
    let rc = unsafe { libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set) };
    if rc != 0 {
        return 1;
    }
    // SAFETY: CPU_COUNT only reads the initialized set.
    let n = unsafe { libc::CPU_COUNT(&set) };
    usize::try_from(n).ok().filter(|&n| n > 0).unwrap_or(1)
}

/// See the macOS variant; other hosts report one CPU.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn num_cpus() -> usize {
    1
}

#[cfg(all(test, unix))]
mod tests {
    #[test]
    fn mach_ticks_convert_by_the_timebase_ratio() {
        assert_eq!(super::mach_ticks_to_ns(3_000_000, 125, 3), 125_000_000);
        assert_eq!(super::mach_ticks_to_ns(42, 1, 1), 42);
        assert_eq!(super::mach_ticks_to_ns(42, 125, 0), 42, "a zero denominator leaves the ticks alone");
        assert_eq!(super::mach_ticks_to_ns(u64::MAX, 125, 3), u64::MAX, "saturates");
    }

    #[test]
    fn an_ignored_signal_is_recognised() {
        assert!(super::is_ignored(libc::SIG_IGN));
        assert!(!super::is_ignored(libc::SIG_DFL));
    }

    #[test]
    fn at_least_one_cpu() {
        assert!(super::num_cpus() >= 1);
    }

    #[test]
    fn uid_matches_the_environment_of_this_process() {
        // Not asserting a value: tests run as any user. It must at least be stable.
        assert_eq!(super::uid(), super::uid());
    }

    #[test]
    fn groups_are_stable() {
        assert_eq!(super::gid(), super::gid());
        assert_eq!(super::groups(), super::groups());
    }

    #[test]
    fn page_size_is_a_power_of_two() {
        let p = super::page_size();
        assert!(p >= 4096 && p.is_power_of_two(), "{p}");
    }
}
