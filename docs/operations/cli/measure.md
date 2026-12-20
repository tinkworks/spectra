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
`time(1)` does; with `--pid` it is 0. A command that does not start exits 127.
A usage error exits 2, and an unknown pid or an unreadable process table exits 1.

## The record

`--json` prints:

| Field | Meaning |
| --- | --- |
| `mode`, `command`, `pid` | `command` or `pid`; the command line (or the followed process's name); the root pid. |
| `end` | Why measuring stopped: `exited`, `gone` (the followed pid vanished), `timeout` or `interrupted` (Ctrl-C). |
| `exit_code`, `signal` | The command's exit code, or the signal that ended it. `null` when the job was not this run's child. |
| `wall_ms` | Wall time. |
| `peak_rss_kib` | The most resident memory the whole tree held at once, summed over its processes. Shared pages count once per process, so it over-counts a tree that shares memory. |
| `peak_process_rss_kib` | The largest peak resident set of any one process in the tree: what `/usr/bin/time -v` reports as "Maximum resident set size". |
| `cpu_user_ms`, `cpu_system_ms` | CPU time of the tree. |
| `disk_write_bytes` | Bytes the tree caused to be written to storage (Linux: `write_bytes` in `/proc/<pid>/io`; macOS: `ri_diskio_byteswritten`). |
| `processes_peak`, `processes_seen`, `survivors` | Most processes alive at one sample; distinct processes seen; tree members still running when measuring stopped. |
| `samples`, `interval_ms`, `scans_failed` | How many scans of the process table were folded in, their interval, and how many failed. |
| `precision` | Per field, `exact` or `sampled`. |
| `unavailable` | Per field that is `null`, why it could not be read. |
| `notes` | Fields read for only some processes, and other caveats. |

A field that could not be read is `null` with its reason under `unavailable`,
never `0`: a disk reading denied by permissions, a job that ended before the
first sample, an exit status that is not visible for a followed pid.

## Which numbers are exact and which are samples

In command mode the job is this process's child, so the kernel's accounting
of its tree is available through `wait4`:

| Field | Command mode | `--pid` |
| --- | --- | --- |
| `wall_ms` | exact, to a 2 ms exit poll | sampled, to `--interval` |
| `exit_code` | exact | `null` (not this run's child) |
| `cpu_user_ms`, `cpu_system_ms` | exact for every process of the tree that was reaped inside it, however short-lived; processes that left the tree are added from samples (`precision` says `sampled` and a note explains) | sampled |
| `peak_process_rss_kib` | exact (`ru_maxrss` of the largest process reaped in the tree) | sampled: the kernel's high-water mark (`VmHWM`) of each process, read while it was alive |
| `peak_rss_kib` | sampled; a lower bound, and never below the largest single process | sampled |
| `disk_write_bytes` | sampled | sampled |

Sampled means a lower bound: a process that starts and exits between two
samples is not seen, and what it wrote since the last sample that saw it is
lost. Disk written is the weakest field for that reason, and it is not read at
all for a process whose `/proc/<pid>/io` is not readable (another user's, or
under `ptrace_scope` restrictions); the count of those processes is in `notes`.
Raise accuracy with a smaller `--interval`.

## Which processes are in the tree

A process joins when its parent is in the tree, and stays in it after it exits
or is reparented, so:

- a child that exits before its parent keeps its CPU, disk and memory in the
  totals, and its CPU is not counted twice when the parent reaps it;
- a grandchild that outlives the job (its parent exited and it was reparented
  to pid 1 or a subreaper) is followed, counted, and reported in `survivors`;
  measuring stops when the job's own process exits, it does not wait for them;
- a process that moves to another session or process group (`setsid`, a double
  fork) is found by the environment variable `SPECTRA_MEASURE_ID`, which the
  command passes to its descendants. This works where `/proc/<pid>/environ` is
  readable (Linux, the same user or root). It misses a descendant that clears
  its environment, and it does not apply to `--pid`, whose job was not started
  with the variable, nor on macOS, which cannot read another process's
  environment. There the tree is found by parentage only;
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

Its resident set is about 8 MiB. The measured job is not slowed by sampling
(the reads are of `/proc`, not of the job), only by the CPU the sampler takes
on a machine with no spare core. The exit poll (`wait4` with `WNOHANG` every
2 ms) is negligible.

## Checked against `/usr/bin/time -v`

`dd if=/dev/zero of=/dev/null bs=200M count=1` holds a 200 MiB buffer.
`peak_process_rss_kib` (exact) and GNU time's "Maximum resident set size", three
runs each on the Linux test host: 206 868, 206 868, 206 864 KiB against
206 852, 206 856, 206 868 KiB. `cargo check -p kae-spectra-base`, two runs of
a build tree of 8 to 11 processes: 285 192 and 285 112 KiB against 285 196 and
285 332 KiB, with 30.5 s and 35.0 s of user CPU against 34.5 s and 32.8 s from
two separate runs of the same build (the build's own run-to-run spread).

## macOS

The macOS backend lists processes with `ps` and reads CPU time and disk bytes
with `proc_pid_rusage`; `wait4` gives the exact fields in command mode as on
Linux. It compiles and its `ps` parser is tested against a fixture on Linux, but
it has not been run on a Mac: the resident-set high-water mark per process is
not read (so `--pid` on macOS has no `VmHWM` equivalent), a followed pid's CPU
is the sampled own time of each process (a child's reaped descendants are not
visible), and descendants that leave the tree are not found.
