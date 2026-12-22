//! The process table on macOS: one `ps` listing, with per-process CPU time and disk bytes from
//! `proc_pid_rusage`. This host has no way to read another process's environment, so a
//! descendant that left the tree is not found; and a child's reaped descendants are not visible
//! after it exits, so following a pid there reports only what the samples saw.

use spectra_base::proc::{Cmd, Runner};

use super::{Cpu, Detail, Mark, Marked, Row, Semantics, Source};
use crate::process::parse_lstart;
use crate::sysinfo::rusage::RusageSource;

/// `ps` plus libproc as a [`Source`].
pub struct MacSource<'a> {
    pub runner: &'a dyn Runner,
    pub rusage: &'a dyn RusageSource,
}

/// `ps` runs in UTC and C so `lstart` parses the way [`parse_lstart`] reads it.
fn ps_cmd() -> Cmd {
    Cmd::new("ps", ["-ax", "-o", "pid=,ppid=,stat=,rss=,lstart=,comm="])
        .env(vec![("TZ".to_string(), "UTC0".to_string()), ("LC_ALL".to_string(), "C".to_string())])
        .bounded()
}

impl Source for MacSource<'_> {
    fn scan(&self) -> Result<Vec<Row>, String> {
        let out = spectra_base::proc::output(self.runner, &ps_cmd()).map_err(|e| e.to_string())?;
        let rows = parse_ps(&String::from_utf8_lossy(&out));
        if rows.is_empty() {
            return Err("ps listed no process".to_string());
        }
        Ok(rows)
    }

    fn detail(&self, row: &Row) -> Detail {
        let (cpu, write_bytes) = match self.rusage.read(row.pid) {
            Ok(r) => (Some(cpu_from_ns(r.user_ns, r.system_ns)), Some(Ok(r.disk_bytes_written))),
            Err(e) => (None, Some(Err(format!("proc_pid_rusage({}): {e}", row.pid)))),
        };
        Detail { cpu, peak_rss_kib: None, write_bytes }
    }

    fn marked(&self, _pid: i64, _mark: &Mark) -> Marked {
        Marked::Unreadable
    }

    fn semantics(&self) -> Semantics {
        // Readings are the process's own, and the peak of a command does not hold this process's
        // memory (measured: docs/operations/cli/measure.md).
        Semantics::default()
    }

    fn caveats(&self) -> Vec<String> {
        vec![
            "macOS cannot read another process's environment or a child's reaped descendants: processes that left the job's tree are not seen, and a followed pid's CPU is only what each process used while it was sampled"
                .to_string(),
        ]
    }
}

/// `proc_pid_rusage` times, already in nanoseconds, as the milliseconds a [`Cpu`] holds.
pub(super) fn cpu_from_ns(user_ns: u64, system_ns: u64) -> Cpu {
    Cpu { user_ms: user_ns / 1_000_000, system_ms: system_ns / 1_000_000, ..Cpu::default() }
}

/// `pid ppid stat rss lstart(5 words) comm`: the start is `Mon Jan  2 15:04:05 2006`.
pub(super) fn parse_ps(text: &str) -> Vec<Row> {
    text.lines().filter_map(parse_ps_line).collect()
}

fn parse_ps_line(line: &str) -> Option<Row> {
    let f: Vec<&str> = line.split_whitespace().collect();
    let num = |i: usize| f.get(i)?.parse::<i64>().ok();
    let start = parse_lstart(&f.get(4..9)?.join(" "))?;
    Some(Row {
        pid: num(0)?,
        ppid: num(1)?,
        start: u64::try_from(start.as_second()).ok()?,
        zombie: f.get(2)?.starts_with('Z'),
        command: f.get(9..)?.join(" "),
        rss_kib: num(3)?,
        pre_exec: false, // `posix_spawn` returns after the exec here
        cpu: None,
    })
}
