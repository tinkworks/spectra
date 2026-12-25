//! What reading a JVM takes on macOS and Linux keeps in `/proc`: its effective uid and signal
//! handlers, the files it has mapped, and the user's temporary directory.

use std::ffi::{c_int, c_void};
use std::io;
use std::mem::{MaybeUninit, size_of};

/// The size of `struct kinfo_proc` (`sys/sysctl.h`), and the offsets of the fields read from it.
/// libc does not define it.
const KINFO_PROC_SIZE: usize = 648;
/// `kp_proc.p_stat`, a char.
const P_STAT: usize = 36;
/// `kp_proc.p_sigcatch`, a 32-bit `sigset_t`.
const P_SIGCATCH: usize = 236;
/// `kp_eproc.e_ucred.cr_uid`.
const CR_UID: usize = 420;

/// What `sysctl kern.proc.pid` says about a running process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SignalInfo {
    pub euid: u32,
    /// The signals it has handlers for, bit `n - 1` for signal `n`.
    pub caught: u32,
}

/// [`SignalInfo`] of `pid`; `NotFound` when it is not running (a zombie included).
pub fn signal_info(pid: i32) -> io::Result<SignalInfo> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, pid];
    let mut buf = [0u8; KINFO_PROC_SIZE];
    let mut len: libc::size_t = buf.len();
    // SAFETY: `mib` holds 4 valid ints and its length is passed; `buf` has `len` writable bytes and
    // the kernel stores the written length back in `len`.
    let rc = unsafe { libc::sysctl(mib.as_mut_ptr(), 4, buf.as_mut_ptr().cast::<c_void>(), &mut len, std::ptr::null_mut(), 0) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // An unknown pid is an empty answer, not an error.
    if len == 0 {
        return Err(io::ErrorKind::NotFound.into());
    }
    if len != KINFO_PROC_SIZE {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("kern.proc.pid: {len} bytes, want {KINFO_PROC_SIZE}")));
    }
    if u32::from(buf[P_STAT]) == libc::SZOMB {
        return Err(io::ErrorKind::NotFound.into());
    }
    let word = |at: usize| u32::from_ne_bytes([buf[at], buf[at + 1], buf[at + 2], buf[at + 3]]);
    Ok(SignalInfo { euid: word(CR_UID), caught: word(P_SIGCATCH) })
}

/// `struct proc_regioninfo` (`sys/proc_info.h`).
#[repr(C)]
struct RegionInfo {
    _protection_to_flags: [u32; 4],
    _offset: u64,
    _behavior_to_depth: [u32; 14],
    address: u64,
    size: u64,
}

/// `struct proc_regionwithpathinfo`, what `PROC_PIDREGIONPATHINFO` fills.
#[repr(C)]
struct RegionPath {
    region: RegionInfo,
    vnode: libc::vnode_info_path,
}

const PROC_PIDREGIONPATHINFO: c_int = 8;

/// The first region of `pid` that ends after `address`; `None` past the last one.
fn region_from(pid: i32, address: u64) -> io::Result<Option<RegionPath>> {
    let mut info = MaybeUninit::<RegionPath>::zeroed();
    let size = size_of::<RegionPath>() as c_int;
    // SAFETY: `info` is a zeroed `RegionPath` of `size` bytes, the struct this flavor fills.
    let n = unsafe { libc::proc_pidinfo(pid, PROC_PIDREGIONPATHINFO, address, info.as_mut_ptr().cast::<c_void>(), size) };
    if n == size {
        // SAFETY: the call filled the whole struct (n == size), which holds only integers and arrays.
        return Ok(Some(unsafe { info.assume_init() }));
    }
    let e = io::Error::last_os_error();
    match e.raw_os_error() {
        // Also what a process without any region answers, so the first call must not end the walk.
        Some(libc::EINVAL) if address > 0 => Ok(None),
        Some(libc::ESRCH) => Err(io::ErrorKind::NotFound.into()),
        _ => Err(e),
    }
}

/// Whether `wanted` holds for the path of any file `pid` has mapped, stopping at the first. Only
/// for processes of this user (or as root); needs no task port.
pub fn any_mapped_file(pid: i32, wanted: &dyn Fn(&[u8]) -> bool) -> io::Result<bool> {
    let mut address = 0;
    while let Some(found) = region_from(pid, address)? {
        let path: Vec<u8> = found.vnode.vip_path.iter().flatten().map(|&c| c as u8).take_while(|&b| b != 0).collect();
        if !path.is_empty() && wanted(&path) {
            return Ok(true);
        }
        match found.region.address.checked_add(found.region.size) {
            Some(next) if next > address => address = next,
            _ => break,
        }
    }
    Ok(false)
}

/// This user's temporary directory (`_CS_DARWIN_USER_TEMP_DIR`, `/var/folders/.../T/`), where a JVM
/// keeps its files whatever `$TMPDIR` says.
pub fn user_temp_dir() -> io::Result<String> {
    let mut buf = vec![0u8; libc::PATH_MAX as usize];
    // SAFETY: `buf` has as many writable bytes as the size passed says.
    let n = unsafe { libc::confstr(libc::_CS_DARWIN_USER_TEMP_DIR, buf.as_mut_ptr().cast(), buf.len()) };
    // `n` counts the trailing NUL; more than the buffer holds means the path was cut.
    if n == 0 || n > buf.len() {
        return Err(io::Error::other("confstr(_CS_DARWIN_USER_TEMP_DIR) failed"));
    }
    buf.truncate(n - 1);
    String::from_utf8(buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn own_pid() -> i32 {
        std::process::id() as i32
    }

    #[test]
    fn signal_info_has_the_uid_and_the_handlers() {
        let bit = |sig: c_int| 1u32 << (sig - 1);
        crate::catch_sigint();
        let own = signal_info(own_pid()).expect("own");
        assert_eq!(i64::from(own.euid), crate::euid());
        assert_ne!(own.caught & bit(libc::SIGINT), 0, "{own:?}");
        assert_eq!(own.caught & bit(libc::SIGQUIT), 0, "{own:?}");
        // Another user's process answers too.
        assert_eq!(signal_info(1).expect("launchd").euid, 0);
        assert_eq!(signal_info(i32::MAX).expect_err("no such pid").kind(), io::ErrorKind::NotFound);
    }

    #[test]
    #[allow(clippy::disallowed_methods)] // a real file to map
    fn finds_a_shared_mapping_by_its_path() {
        use std::os::fd::AsRawFd;
        let name = format!("spectra-mapped-{}", std::process::id());
        let path = std::env::temp_dir().join(&name);
        std::fs::write(&path, [1u8; 4096]).expect("write");
        let file = std::fs::File::open(&path).expect("open");
        let find = || any_mapped_file(own_pid(), &|p| p.ends_with(format!("/{name}").as_bytes())).expect("regions");
        assert!(!find(), "open is not mapped");
        // SAFETY: a new read-only mapping of 4096 bytes of an open file that is that long.
        let map = unsafe { libc::mmap(std::ptr::null_mut(), 4096, libc::PROT_READ, libc::MAP_SHARED, file.as_raw_fd(), 0) };
        assert_ne!(map, libc::MAP_FAILED);
        let mapped = find();
        // SAFETY: unmaps exactly the mapping made above, which nothing refers to.
        assert_eq!(unsafe { libc::munmap(map, 4096) }, 0);
        std::fs::remove_file(&path).expect("remove");
        assert!(mapped);
        assert_eq!(any_mapped_file(i32::MAX, &|_| true).expect_err("no such pid").kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn the_temp_dir_is_the_users_own() {
        let dir = user_temp_dir().expect("confstr");
        assert!(dir.starts_with('/') && dir.ends_with('/'), "{dir}");
    }
}
