//! What macOS answers through system calls and Linux through `/proc`, for [`super::source`].

use std::io;

use super::procscan::ProcStatus;

/// Facts about running processes, and where JVMs of this user keep their files.
pub(super) trait DarwinHost: Send + Sync {
    fn euid(&self) -> Option<u32>;
    /// The user's temporary directory, without a trailing slash.
    fn temp_dir(&self) -> Option<String>;
    /// `None` when the process is not running or cannot be asked about.
    fn status(&self, pid: i64) -> Option<ProcStatus>;
    /// Whether `wanted` holds for the path of a file `pid` has mapped; `NotFound` when it is not
    /// running.
    fn maps_file(&self, pid: i64, wanted: &dyn Fn(&[u8]) -> bool) -> io::Result<bool>;
}

/// The host itself. Off macOS it answers nothing.
pub(super) struct SystemCalls;

#[cfg(target_os = "macos")]
impl DarwinHost for SystemCalls {
    fn euid(&self) -> Option<u32> {
        u32::try_from(spectra_sys::euid()).ok()
    }

    fn temp_dir(&self) -> Option<String> {
        let dir = spectra_sys::darwin::jvm::user_temp_dir().ok()?;
        Some(dir.trim_end_matches('/').to_string())
    }

    fn status(&self, pid: i64) -> Option<ProcStatus> {
        let info = spectra_sys::darwin::jvm::signal_info(i32::try_from(pid).ok()?).ok()?;
        Some(ProcStatus::of_darwin(pid, info.euid, info.caught))
    }

    fn maps_file(&self, pid: i64, wanted: &dyn Fn(&[u8]) -> bool) -> io::Result<bool> {
        let pid = i32::try_from(pid).map_err(|_| io::Error::from(io::ErrorKind::NotFound))?;
        spectra_sys::darwin::jvm::any_mapped_file(pid, wanted)
    }
}

#[cfg(not(target_os = "macos"))]
impl DarwinHost for SystemCalls {
    fn euid(&self) -> Option<u32> {
        None
    }

    fn temp_dir(&self) -> Option<String> {
        None
    }

    fn status(&self, _: i64) -> Option<ProcStatus> {
        None
    }

    fn maps_file(&self, _: i64, _: &dyn Fn(&[u8]) -> bool) -> io::Result<bool> {
        Err(io::ErrorKind::Unsupported.into())
    }
}
