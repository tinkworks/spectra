//! The process table from `/proc`, read through [`Fs`].

use std::path::Path;

use spectra_base::fs::Fs;

use super::{Cpu, Detail, Mark, Marked, Row, Scan, Semantics, Source};
use crate::process::LINUX_CLK_TCK;

/// `PF_FORKNOEXEC` in the flags of `/proc/<pid>/stat`: set by `fork`, cleared by `execve` once the
/// process has its new memory.
const PF_FORKNOEXEC: i64 = 0x40;

/// Since Linux 6.2 a process's resident set is counted in per-CPU parts of up to 32 pages (more
/// above 16 CPUs) each for its file, anonymous and shared pages. `ru_maxrss` leaves the parts out,
/// `VmHWM` adds them up since 6.16. 1 MiB is eight CPUs' parts of one kind, with 4 KiB pages.
const RSS_SLACK_KIB: i64 = 1024;

/// `/proc` as a [`Source`].
pub struct LinuxSource<'a> {
    pub fs: &'a dyn Fs,
    /// The kernel's page size, which `/proc/<pid>/stat` counts resident pages in.
    pub page_size: u64,
}

impl LinuxSource<'_> {
    fn peak_rss_kib(&self, pid: &str) -> Option<i64> {
        self.fs.read_to_string(Path::new(&format!("/proc/{pid}/status"))).ok().and_then(|s| status_kib(&s, "VmHWM:"))
    }
}

impl Source for LinuxSource<'_> {
    fn scan(&self) -> Result<Vec<Row>, String> {
        let entries = self.fs.read_dir(Path::new("/proc")).map_err(|e| format!("/proc: {e}"))?;
        let rows: Vec<Row> = entries
            .iter()
            .filter_map(|e| e.name.parse::<i64>().ok())
            // A process that exits while the table is read is simply not in it.
            .filter_map(|pid| {
                self.fs.read_to_string(Path::new(&format!("/proc/{pid}/stat"))).ok().and_then(|s| parse_stat(pid, &s, self.page_size))
            })
            .collect();
        if rows.is_empty() {
            return Err("/proc lists no readable process".to_string());
        }
        Ok(rows)
    }

    fn scan_with(&self, known: &[Row]) -> Result<Scan, String> {
        // The tree's own processes first, so that nothing the table lists as alive can already be
        // inside one of these readings.
        let early = known.iter().filter(|r| !r.zombie).map(|r| ((r.pid, r.start), self.detail(r))).collect();
        Ok(Scan { rows: self.scan()?, early })
    }

    fn detail(&self, row: &Row) -> Detail {
        let pid = row.pid;
        let peak_rss_kib = self.peak_rss_kib(&pid.to_string());
        let write_bytes = Some(match self.fs.read_to_string(Path::new(&format!("/proc/{pid}/io"))) {
            Ok(s) => io_write_bytes(&s).ok_or_else(|| format!("/proc/{pid}/io has no write_bytes")),
            Err(e) => Err(format!("/proc/{pid}/io: {e}")),
        });
        Detail { cpu: None, peak_rss_kib, write_bytes }
    }

    fn semantics(&self) -> Semantics {
        Semantics {
            cpu_includes_reaped_children: true,
            io_includes_reaped_children: true,
            spawn_shares_memory: true,
            rss_slack_kib: RSS_SLACK_KIB,
        }
    }

    fn own_peak_rss_kib(&self) -> Option<i64> {
        self.peak_rss_kib("self")
    }

    fn marked(&self, pid: i64, mark: &Mark) -> Marked {
        // Another user's process (EACCES), or one already gone.
        let Ok(environ) = self.fs.read(Path::new(&format!("/proc/{pid}/environ"))) else { return Marked::Unreadable };
        if environ.is_empty() {
            // A process in the middle of `execve` (a fork that has not yet replaced its memory)
            // reads as an empty environment, which says nothing about it. A kernel thread has
            // none, and is no job's.
            let Some(row) =
                self.fs.read_to_string(Path::new(&format!("/proc/{pid}/stat"))).ok().and_then(|s| parse_stat(pid, &s, self.page_size))
            else {
                return Marked::Unreadable;
            };
            return if row.ppid == 2 || pid == 2 { Marked::No } else { Marked::NotYet };
        }
        let want = format!("{}={}", mark.key, mark.value);
        if environ.split(|b| *b == 0).any(|kv| kv == want.as_bytes()) {
            return Marked::Yes;
        }
        // Every entry ends in a NUL, so a read that does not is cut short: a process being exec'd
        // shows a part of its environment (seen: 64 bytes of a few KiB). Only a whole one can say no.
        if environ.last() == Some(&0) { Marked::No } else { Marked::NotYet }
    }
}

/// One `/proc/<pid>/stat` line. The command name sits in parentheses and may hold spaces and
/// parentheses, so the fields are counted from the last `)`.
pub(super) fn parse_stat(pid: i64, text: &str, page_size: u64) -> Option<Row> {
    let open = text.find('(')?;
    let close = text.rfind(')')?;
    let command = text.get(open + 1..close)?.to_string();
    let rest: Vec<&str> = text.get(close + 1..)?.split_whitespace().collect();
    // After the name: state ppid pgrp session tty tpgid flags minflt cminflt majflt cmajflt
    // utime stime cutime cstime priority nice threads itrealvalue starttime vsize rss.
    let field = |i: usize| rest.get(i)?.parse::<i64>().ok();
    let ticks_ms = |t: i64| u64::try_from(t).unwrap_or(0).saturating_mul(1000) / u64::try_from(LINUX_CLK_TCK).unwrap_or(100);
    let pages = field(21)?;
    Some(Row {
        pid,
        ppid: field(1)?,
        start: u64::try_from(field(19)?).ok()?,
        zombie: matches!(rest.first().copied(), Some("Z" | "X")),
        command,
        rss_kib: pages.saturating_mul(i64::try_from(page_size / 1024).unwrap_or(4)),
        pre_exec: field(6)? & PF_FORKNOEXEC != 0,
        cpu: Some(Cpu {
            user_ms: ticks_ms(field(11)?),
            system_ms: ticks_ms(field(12)?),
            child_user_ms: ticks_ms(field(13)?),
            child_system_ms: ticks_ms(field(14)?),
        }),
    })
}

/// A `Name:   1234 kB` line of `/proc/<pid>/status`.
pub(super) fn status_kib(text: &str, key: &str) -> Option<i64> {
    let line = text.lines().find_map(|l| l.strip_prefix(key))?;
    line.split_whitespace().next()?.parse().ok()
}

/// The `write_bytes` line of `/proc/<pid>/io`.
pub(super) fn io_write_bytes(text: &str) -> Option<u64> {
    text.lines().find_map(|l| l.strip_prefix("write_bytes:"))?.trim().parse().ok()
}
