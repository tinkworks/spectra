//! `jobmeter` against real processes: the hard cases that a scripted process table cannot prove,
//! because they depend on what the kernel does (reparenting, `wait4`, `/proc` accounting).

#![cfg(target_os = "linux")]

use std::time::Duration;

use spectra_base::clock::{Clock, SystemClock, SystemSleeper};
use spectra_base::fs::{Fs, OsFs};
use spectra_base::job::OsSpawner;
use spectra_base::proc::Cmd;
use spectra_host::jobmeter::{Interrupt, LinuxSource, Mark, Params, Record, run_command};

fn measure(script: &str) -> Record {
    let fs = OsFs;
    let source = LinuxSource { fs: &fs, page_size: spectra_sys::page_size() };
    let never = Interrupt::default;
    let params = Params {
        source: &source,
        clock: &SystemClock,
        sleeper: &SystemSleeper,
        interval: Duration::from_millis(20),
        interrupt: &never,
        forward_sigint: true,
    };
    let nonce = SystemClock.now().as_nanosecond();
    let mark = Mark { key: "SPECTRA_MEASURE_TEST".into(), value: format!("{}-{nonce}", std::process::id()) };
    let cmd = Cmd::new("sh", ["-c", script]);
    run_command(&OsSpawner, &cmd, mark, &params).expect("measure")
}

/// A child that holds `mib` MiB until it exits, then a parent that outlives it.
fn hold(mib: u32) -> String {
    format!("dd if=/dev/zero of=/dev/null bs={mib}M count=1 2>/dev/null")
}

#[test]
fn the_exit_status_and_signal_are_reported() {
    let r = measure("exit 3");
    assert_eq!((r.exit_code, r.signal, r.end.as_str()), (Some(3), None, "exited"));
    let r = measure("kill -KILL $$");
    assert_eq!((r.exit_code, r.signal), (None, Some(9)));
}

#[test]
fn a_very_short_job_still_has_reaped_cpu_and_peak_memory() {
    let r = measure("true");
    // Taken by the thread that waits for the exit, so a loaded host only makes it larger by what
    // the scheduler took; the bound is for a hang, not for speed (the unit tests pin the source).
    assert!(r.wall_ms < 2000, "{r:?}");
    assert_eq!(r.precision["wall_ms"], "measured");
    assert!(r.peak_process_rss_kib.is_some_and(|k| k > 0), "{r:?}");
    assert_eq!(r.precision["peak_process_rss_kib"], "reaped");
    assert!(r.cpu_user_ms.is_some() && r.cpu_system_ms.is_some(), "{r:?}");
}

#[test]
fn wall_time_is_close_to_the_job() {
    let r = measure("sleep 0.3");
    assert!((300..2000).contains(&r.wall_ms), "{}", r.wall_ms);
}

#[test]
fn a_child_that_exits_before_the_parent_counts_toward_the_peak_and_cpu() {
    // The shell waits for `dd`, which holds 120 MiB and is gone before the shell is.
    let r = measure(&format!("{}; sleep 0.2", hold(120)));
    let peak = r.peak_process_rss_kib.expect("peak");
    assert!((120 * 1024..160 * 1024).contains(&peak), "{peak}");
    assert!(r.peak_rss_kib >= r.peak_process_rss_kib);
    assert!(r.processes_seen >= 2, "{r:?}");
}

#[test]
fn a_grandchild_that_outlives_the_job_is_counted_and_reported() {
    let r = measure("sleep 1 & exit 0");
    assert_eq!(r.survivors, 1, "{r:?}");
    assert_eq!(r.processes_seen, 2);
    assert_eq!(r.end, "exited");
    assert!(r.notes.iter().any(|n| n.contains("still running")), "{:?}", r.notes);
}

#[test]
fn a_process_in_another_session_is_still_in_the_job() {
    // `setsid` moves the sleeper out of the job's session and process group, and the shell exits
    // at once, so it is reparented before a sample can see it with its parent: only the
    // environment mark ties it to the job.
    let r = measure("setsid sleep 1 </dev/null >/dev/null 2>&1 & exit 0");
    assert_eq!(r.survivors, 1, "{r:?}");
}

#[test]
fn many_processes_are_followed() {
    let r = measure("for i in $(seq 1 150); do sleep 0.4 & done; wait");
    assert!(r.processes_peak >= 100, "{r:?}");
    assert!(r.processes_seen >= 150, "{r:?}");
    assert_eq!(r.survivors, 0);
}

#[test]
fn cpu_is_the_reaped_total_for_the_tree() {
    let r = measure("i=0; while [ $i -lt 300000 ]; do i=$((i+1)); done");
    let cpu = r.cpu_user_ms.unwrap_or(0) + r.cpu_system_ms.unwrap_or(0);
    assert!(cpu > 20, "{r:?}");
    assert!(cpu <= r.wall_ms + 50, "one busy shell cannot use more CPU than wall time: {r:?}");
    assert_eq!(r.precision["cpu_user_ms"], "reaped");
}

#[test]
#[allow(clippy::disallowed_methods)] // asks the real filesystem whether it accounts writes
fn disk_written_is_counted_while_the_writer_is_alive() {
    // Whether this filesystem accounts writes at all is asked of the kernel first: tmpfs does not.
    let probe = std::env::temp_dir().join(format!("spectra-jobmeter-probe-{}", std::process::id()));
    let before = write_bytes_of_self();
    std::fs::write(&probe, vec![7u8; 4 << 20]).expect("probe write");
    let accounted = write_bytes_of_self().saturating_sub(before) >= 1 << 20;
    let _ = std::fs::remove_file(&probe);
    if !accounted {
        eprintln!("skipped: this filesystem does not account written bytes");
        return;
    }
    let file = std::env::temp_dir().join(format!("spectra-jobmeter-out-{}", std::process::id()));
    let script = format!("i=0; while [ $i -lt 4096 ]; do printf '%0512d' 0; i=$((i+1)); done > {}; sleep 0.3", file.display());
    let r = measure(&script);
    let _ = std::fs::remove_file(&file);
    assert!(r.disk_write_bytes.is_some_and(|b| b >= 1 << 20), "{r:?}");
    assert_eq!(r.precision["disk_write_bytes"], "sampled");
}

fn write_bytes_of_self() -> u64 {
    let text = OsFs.read_to_string(std::path::Path::new("/proc/self/io")).unwrap_or_default();
    text.lines().find_map(|l| l.strip_prefix("write_bytes:")).and_then(|v| v.trim().parse().ok()).unwrap_or(0)
}
