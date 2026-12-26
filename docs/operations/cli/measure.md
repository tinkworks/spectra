# spectra measure

Measure one job: run a command, or follow a pid, until it exits, and print one
record of the peak memory, CPU time, disk written and wall time of its whole
process tree. It is for sizing a machine to a job (what memory and CPU does this
build need?) and for recording what a job cost.

```text
spectra measure [--json] [--interval 100ms] -- <command> [args...]
spectra measure [--json] [--interval 100ms] [--timeout 60s] --pid <pid>
```

It needs no daemon and no helper, and runs from the static Linux musl build.
The `measure` MCP tool follows a pid with the same record
(see [MCP](../mcp.md)); running a command is left to the CLI so the tool stays
read-only.

## Flags

| Flag | Meaning |
| --- | --- |
| `--json` | One JSON object instead of text. |
| `--interval` | How often the process table is sampled (default `100ms`, at least `10ms`). |
| `--pid` | Follow this pid instead of running a command. |
| `--timeout` | With `--pid`: stop after this long (default: until it exits). |

The command's standard output goes to this process's standard error, so the
record on standard output is always parseable; its standard input and error are
inherited. The exit status is the command's (128+N when signal N ended it), as
`time(1)` does; a command that was interrupted and left no status is 128+N for
the signal that arrived (130 for Ctrl-C), never 0, so `spectra measure -- cargo
test && deploy` stops. With `--pid` it is 0. A program that does not exist
exits 127 and one that cannot be run 126. A usage error exits 2, and an unknown
pid or an unreadable process table for `--pid` exits 1. A process table that
cannot be read while a command runs does not stop the job: the record has
`null` fields with the reason.

### Signals

With a command, SIGINT, SIGTERM and SIGHUP are passed on to every process of
its tree, and the command is waited for until it exits, so the record is always
written (the CI cancelling a job with SIGTERM gets a record and no orphan). A
second signal kills the tree with SIGKILL. A signal the caller ignores stays
ignored (`nohup spectra measure -- job &` keeps the job alive at hangup, as it
would without `measure`; a job started with `&` ignores SIGINT likewise). When
`measure` is in the foreground process group of its controlling terminal
(whatever stdin is redirected to), Ctrl-C already reaches the command, so a
SIGINT is not repeated to it; otherwise (a script, CI, a background job) it is
passed on. The record's `end` is `interrupted`, and a note says which signal was
passed on, or that it arrived and was not. With `--pid`, a signal only stops the measurement: the followed
process is not this run's to signal.

## The record

`--json` prints:

| Field | Meaning |
| --- | --- |
| `mode`, `command`, `pid` | `command` or `pid`; the command line (or the followed process's name); the root pid. |
| `end` | Why measuring stopped: `exited`, `gone` (the followed pid vanished), `timeout` or `interrupted` (a signal; a command is still waited for). |
| `exit_code`, `signal` | The command's exit code, or the signal that ended it. `null` when the job was not this run's child. |
| `wall_ms` | Wall time. |
| `peak_rss_kib` | The most resident memory the whole tree held at once, summed over its processes. Shared pages count once per process, so it over-counts a tree that shares memory. |
| `peak_process_rss_kib` | The largest peak resident set of any one process in the tree: what `/usr/bin/time -v` reports as "Maximum resident set size", but never spectra's own memory (see [below](#peak-memory-and-spectras-own)). |
| `cpu_user_ms`, `cpu_system_ms` | CPU time of the tree. |
| `disk_write_bytes` | Bytes the tree caused to be written to storage (Linux: `write_bytes` in `/proc/<pid>/io`; macOS: `ri_diskio_byteswritten`). |
| `processes_peak`, `processes_seen`, `survivors` | Most processes alive at one sample; distinct processes seen; tree members still running at the scan after the job's exit, plus any found later by their mark ([below](#which-processes-are-in-the-tree)). |
| `samples`, `interval_ms`, `scans_failed` | How many scans of the process table were folded in, their interval, and how many failed. |
| `precision` | Per field, `reaped`, `measured` or `sampled` (below). |
| `unavailable` | Per field that is `null`, why it could not be read. |
| `notes` | Fields read for only some processes, and other caveats. |

A field that could not be read is `null` with its reason under `unavailable`,
never `0`: a disk reading denied by permissions, a job that ended before the
first sample, an exit status that is not visible for a followed pid.

## How each number was read

In command mode the job is this process's child, so the kernel's accounting
of its tree is available through `wait4`. `reaped` means exactly that and no
more: the kernel's total for every process the job's tree reaped, however
short-lived. A descendant that was double-forked or reparented away, or whose
parent ignores SIGCHLD (the kernel reaps it for the parent), is not in it; a
note says when the samples suggest that happened. The peak memory on Linux has
one more condition, [below](#peak-memory-and-spectras-own).

| Field | Command mode | `--pid` |
| --- | --- | --- |
| `wall_ms` | `measured`: a thread waits for the exit and takes the time, so scanning does not lengthen it | `sampled`, to `--interval` |
| `exit_code` | `measured` | `null` (not this run's child) |
| `cpu_user_ms`, `cpu_system_ms` | `reaped`; processes that left the tree are added from samples, and then it says `sampled` with a note | `sampled` |
| `peak_process_rss_kib` | `reaped` (`ru_maxrss` of the largest process reaped in the tree); `sampled` when a sample saw a process higher, or when on Linux the total is not above spectra's own peak; `null` when there is no sample then either | `sampled`: the kernel's high-water mark (`VmHWM`) of each process, read while it was alive |
| `peak_rss_kib` | `sampled`; a lower bound, and never below the largest single process | `sampled` |
| `disk_write_bytes` | `sampled` | `sampled` |

Sampled means "at least": a process that starts and exits between two samples
is not seen, and what it wrote since the last sample that saw it is lost. Disk
written is the weakest field for that reason, and it is not read at all for a
process whose `/proc/<pid>/io` is not readable (another user's, or under
`ptrace_scope` restrictions); the count of those processes is in `notes`. Raise
accuracy with a smaller `--interval`.

### Peak memory and spectra's own

On Linux a command starts in the memory of the process that starts it, and
the kernel keeps the peak of that memory in the command's `ru_maxrss` when it
execs (`setmax_mm_hiwater_rss` in `exec_mmap`, `fs/exec.c`; read in 6.8, 6.17
and 7.0). The total for a small command is then the size of the program that
started it, here spectra. So:

- The kernel's total is used, as `reaped`, only when it is more than 1 MiB above
  spectra's own peak (`VmHWM` in `/proc/self/status`, read after the command
  exits).
- Otherwise the number comes from samples (`sampled`, a lower bound), and a note
  gives the kernel's total: no process the tree reaped held clearly more than
  that. A command so short that no sample read it has `null` for both
  memory fields, with the same total in the reason.
- A sample of the command from before its exec shows spectra's memory too, and
  does not count. `/proc/<pid>/stat` says so in its flags (`PF_FORKNOEXEC`).

The 1 MiB is for the kernel's own inexactness: since Linux 6.2 a resident set is
counted in per-CPU parts, `ru_maxrss` leaves them out, and since 6.16 `VmHWM`
adds them up. A sample can therefore be a little above the total for the very
same process. Up to 1 MiB, the field stays `reaped` and holds the larger number.
A process with threads on many CPUs can differ by more; then it says `sampled`.

Measured on Linux 6.18 (4 CPUs, x86-64, 2026-12-26) with a small static C program
that read `/proc/<pid>/status` in a loop until the exit and then took `wait4`'s
`ru_maxrss` (#1397):

- `sh -c true` by `posix_spawn`, 3000 starts: the highest `VmHWM` was above the
  total in 2940, by 184 KiB in the median and 252 KiB at most. No sample saw
  the child before its exec, so this is the count's inexactness alone.
- A job stopped at its peak, 400 starts each: at most 152 KiB with one thread,
  and 416 KiB with four threads on four CPUs.
- `true` held before its exec by a starter that peaked at 65 MiB, 300 starts: the
  sample and the total were both about 64 MiB. The total keeps the starter's
  memory, which is why it is not used for so small a job.

macOS does neither: `/usr/bin/true` had a peak of 1216 KiB from a parent of
0 MiB and of 300 MiB, by `posix_spawn` and by `fork`, ten runs each, the same as
`/usr/bin/time -l` says (macOS 26, Apple silicon, 2026-12-22).

### What each counter holds

The rules for CPU and disk follow from this table and from nothing else:

| Counter | Linux | macOS |
| --- | --- | --- |
| CPU of the process (`utime`/`stime`; `ri_user_time`/`ri_system_time`) | its own, all threads | its own |
| CPU of its children (`cutime`/`cstime`) | children it has *waited for*, each with its reaped descendants, added at the moment of the wait; a zombie child, or a child of a parent that ignores SIGCHLD (the kernel reaps it and adds nothing), is not in it | not read |
| Disk written (`write_bytes`; `ri_diskio_byteswritten`) | its own **plus** the same counter of every child it has waited for, one merged number, added at the moment of the wait | its own only |

What follows:

- **Disk, macOS:** readings are own, so the tree's total is their sum; nothing is
  taken out. A parent that wrote 60 MB and then a child that wrote 40 MB is
  100 MB.
- **Disk, Linux:** a parent's reading taken *after* a child was gone holds that
  child when the parent reaped it, and one taken *before* does not. A gone child
  is taken out of its parent's reading (and added back as its own reading)
  only from a reading taken after it was gone, and by no more than that reading
  grew since a baseline that cannot hold the child. The baseline is why each
  scan reads the `io` of the tree's known processes *before* it lists the
  process table: a child the table then lists alive was not yet reaped when that
  reading was taken, so the reading cannot hold it. (Read after the table, a
  child reaped in between would already be inside its parent's reading and be
  counted twice.) A process that joined in that very scan has only a reading
  from after the table, so the one before it, or zero, is the baseline. A parent
  that did not reap the child keeps all of its own: 10 000 own plus a child's
  11 000 is 21 000 either way. The figure is a lower bound.
- **CPU, Linux, command:** `wait4` gives the total of what the tree reaped. A
  parent whose `cutime`/`cstime`, read after a child was gone, is *below* what
  that child was seen to use did not reap it: the child's CPU is added from
  its samples (at least), the field becomes `sampled`, and a note says so. A
  parent read only before the child went is never judged. No note is made when
  the total is complete.
- **A parent found after its child:** a process that left the tree is found by
  its mark, and its child can be found first (the parent was in the middle of
  `execve`, or the table lists it later). The child is attached to the parent
  when that joins, so what the parent reaped of it is not counted twice.
- **CPU, macOS:** children's times are not read, so no such note is derived;
  the note that every macOS record carries says what cannot be seen.

These rules are checked by a small model (`jobmeter/model.rs`): random process
trees with a known true total, run through the tracker with each OS's counter
semantics and in the order the code reads (known processes' `io` first, then the
table, with a later pid read a tick after an earlier one, then the `io` of new
processes). Read in the old order, with the old baseline, it finds the double
count. The result is never above the truth; it is the truth when every
parent reaps (and carries no note); and when a parent does not reap, it is the
truth or carries the note, unless no scan could have told.

## Which processes are in the tree

A process joins when its parent is in the tree, and stays in it after it exits
or is reparented, so:

- a child that exits before its parent keeps its CPU, disk and memory in the
  totals, and its CPU is not counted twice when the parent reaps it;
- a grandchild that outlives the job (its parent exited and it was reparented
  to pid 1 or a subreaper) is followed, counted, and reported in `survivors`;
  measuring stops when the job's own process exits, it does not wait for them.
  `survivors` are the members alive at the one scan taken after that exit, plus
  any process the extra looks below find by its mark, and what is beneath it;
  those looks never take a survivor away, and what a survivor uses during them
  is not counted. With `--pid` they are the members alive at the last scan. Only when
  a signal arrived, survivors get up to 200 ms more to exit, looked at every
  2 ms: the signal can end the job before the processes under it;
- a process that moves to another session or process group (`setsid`, a double
  fork) is found by the environment variable `SPECTRA_MEASURE_ID`, which the
  command passes to its descendants. This works where `/proc/<pid>/environ` is
  readable (Linux, the same user or root). It misses a descendant that clears
  its environment, and it does not apply to `--pid`, whose job was not started
  with the variable, nor on macOS, which cannot read another process's
  environment. There the tree is found by parentage only. A process whose
  `environ` cannot be read (another user's, or one that is gone) is asked once
  and left out. One whose `environ` reads empty or cut short (no NUL at the end),
  as a process in the middle of `execve` does, cannot be told yet: it is asked
  again at the next scan and, after the job's own process exits, up to 20 more
  times, 2 ms apart, each a read of the process table. A signal that arrives
  during these looks ends them, and the record is written with what was found; it
  is not passed on, as the job is over. A process that is still
  not told then, or that exits first, is left out and a note gives their number.
  Some never can be told: one started with `env -i`, or a program that writes
  over its environment area;
- a pid reused by an unrelated process is not confused with a member: a
  process is identified by its pid and start time.

## Cost

Each sample reads `/proc/<pid>/stat` for every process on the machine (to find
the tree), and `status` and `io` for the tree's own processes. On the Linux
x86-64 release build, measuring `sleep 5` costs the measuring process:

| Processes on the host | `--interval` | CPU used by `spectra measure` (of one core) |
| --- | --- | --- |
| 115 | 100ms (default) | 0.24 s per 5 s, about 5% |
| 115 | 20ms | 0.78 s per 5 s, about 16% |
| 115 | 10ms | 1.5 s per 5 s, about 30% |
| 519 | 100ms (default) | 0.76 s per 5 s, about 15% |
| 519 | 20ms | 3.0 s per 5 s, about 60% |

After the job's own process exits there is one more scan, and while some
process started during the job cannot be told to carry the job's mark yet
(above), up to 20 more reads of the process table, 2 ms apart. Most of their cost
is the reads, not the 40 ms of waiting: by the table above a read at 519
processes takes about 15 ms, so 20 looks would be about 0.3 s (worked out, not
measured). They happen only on Linux, and only while such a process
exists; on macOS, and for processes whose `environ` cannot be read, there are
none. After a signal, while a process of the tree is still running, there are
up to 100 more reads, on macOS too, and none starts once 200 ms and the 2 ms
between two reads have passed.

Its resident set is about 8 MiB. The measured job is not slowed by sampling
(the reads are of `/proc`, not of the job), only by the CPU the sampler takes
on a machine with no spare core. Waiting for the exit costs nothing: a thread
blocks in `waitid` and the main thread wakes at most every 20 ms to look for a
signal or a sample that is due.

## Checked against `/usr/bin/time -v`

`dd if=/dev/zero of=/dev/null bs=200M count=1` holds a 200 MiB buffer.
`peak_process_rss_kib` (`reaped`) and GNU time's "Maximum resident set size", three
runs each on the Linux test host: 206 868, 206 868, 206 864 KiB against
206 852, 206 856, 206 868 KiB. `cargo check -p kae-spectra-base`, two runs of
a build tree of 8 to 11 processes: 285 192 and 285 112 KiB against 285 196 and
285 332 KiB, with 30.5 s and 35.0 s of user CPU against 34.5 s and 32.8 s from
two separate runs of the same build (the build's own run-to-run spread).

## macOS and what ran where

The macOS backend lists processes with `ps` and reads CPU time and disk bytes
with `proc_pid_rusage`, whose times are in Mach ticks (125/3 ns on Apple
silicon); they are converted with `mach_timebase_info`
(`spectra_sys::mach_ticks_to_ns`). `wait4`, the exit-time thread and the signal
handling are the same code as on Linux. Every macOS record carries a note that
macOS cannot read another process's environment or a child's reaped
descendants, so processes that left the job's tree are not seen and a followed
pid's CPU is only what each process used while it was sampled; the resident-set
high-water mark per process is not read, so `--pid` there has no `VmHWM`
equivalent.

What ran where:

- Linux (the development host): the whole test suite, including real
  processes for each hard case, the checks against `/usr/bin/time -v` above, and
  the overhead numbers.
- macOS: not run by the author. The conversions and the accounting are pure
  functions with unit tests that run on any host (tick conversion, the `ps`
  parser, the CPU and disk accounting), and CI's macOS job runs real
  measurements: a busy loop of about a second must report 0.5 to 2 s of CPU,
  and a signal must reach a real process tree. Those are the first live check
  of `proc_pid_rusage`, `ps` and `ru_maxrss` (bytes on macOS) on a Mac.
