# spectra load

`spectra load` answers "can this machine take another job?" in one call. It
exits `0` (admit), `3` (hold: 1-minute load at or above
`--max-load-per-cpu` x CPUs, available memory below `--min-free-gb` GiB,
memory that could not be read: it fails closed, or free disk space on
`--path` below `--min-free-disk-gb` GiB or unreadable) or `4`
(backoff: memory below `--backoff-free-gb` GiB or free disk space below
`--backoff-free-disk-gb` GiB), and attributes CPU and RSS to
processes, families and git worktrees (`--root DIR`, repeatable, names a
worktree directory for the `roots` cause). `--json` emits stable snake_case
fields including `elapsed_ms` and `cpu_window_ms`. On Linux, per-process CPU
is measured over a short window (`--sample`, default `500ms`) from two
`/proc/<pid>/stat` readings, matched by pid and start time, so a busy-now
process outranks one that was only busy earlier; `--sample 0` falls back to
whole-lifetime averages. On macOS `--sample` measures host-wide CPU from
two `host_statistics(HOST_CPU_LOAD_INFO)` tick readings instead of running
`top`; `--sample 0` disables it. `host_cpu_pct` is the busy share over the
window in percent, present only when host CPU was sampled. `cpu_basis` says what the CPU figures mean:
`window` (Linux delta over `cpu_window_ms`), `recent` (macOS, where `ps`
reports a decaying recent average; `cpu_window_ms` is `0`) or `lifetime`
(Linux with `--sample 0`, or nothing could be diffed; `cpu_window_ms` is
`0`). A process that started during the window is scored on its CPU over the
window. The text output has a `cpu` line saying which basis applied.

`--path <dir>` names the directory whose volume's free space is checked and
reported; `--min-free-disk-gb <gib>` holds and `--backoff-free-disk-gb <gib>`
backs off when the volume has less free space than that (default 0, off).
Both thresholds require `--path`; with both at 0 the path is not read and no
disk fields are emitted. The disk check reads `statvfs` (`f_bavail *
f_frsize`) on Linux and macOS. Its JSON fields are `min_free_disk_gb`,
`backoff_free_disk_gb`, `disk_path` and `disk_free_bytes` (omitted when
unreadable); the text output adds a `disk` line after `memory`, and when a
disk check decides a hold or backoff (and no cgroup CPU check escalates it)
the cause is `disk`. Memory backoff still wins over disk backoff; within the
holds load comes first, then memory, then the fail-closed disk checks. The
admit reason names free disk space only when a disk threshold is set.

Inside a container, CI runner or agent VM with cgroup limits, Linux also
reports the process's cgroup slice: a `cgroup` object (CPU quota, memory
limit, used and available memory, PSI) and `effective_cpus` /
`effective_available_bytes`, the smaller of the host and cgroup figures, plus
a `cgroup` line in the text output. They are omitted when no limit applies.
The verdict and the host fields are unchanged; see
[command schemas](../../reference/command-schemas.md#spectraload).

When the per-user daemon is running, `spectra load` and `spectra idle` ask it
(`load.report` / `idle.report`) instead of measuring in their own process.
On Linux the daemon keeps a reading of every process's CPU each second while
these are being asked for (it stops after 10 idle minutes), so a call diffs
against a reading already at least the window old and returns in tens of
milliseconds instead of sleeping through `--sample` or `--window`;
`cpu_window_ms` / `window_ms` give the window actually measured, which can be
a little longer than asked. Each reading also holds the host's CPU ticks, on
macOS as well, so `host_cpu_pct` comes from the same held reading instead of
a fresh `--sample` sleep; `host_cpu_window_ms` gives the window it covers,
which through the daemon is at least `--sample` and can be longer: up to
`--sample` plus 2 seconds or half of `--sample`, whichever is more. A
`--sample` longer than the 12 seconds of readings the daemon keeps is slept
out. On macOS the daemon also holds the process table and working directories
(`ps` and `lsof`, most of a local call's time). The held table is served only
while it is at most 5 seconds old, so the processes named are the ones behind
the verdict, not ones that have since ended or whose PIDs were reused; one a
second old or more is refreshed in the background while it is served. When no
table that young is held, a `hold` or `backoff`, which names a cause, collects
its own and waits for it; an `admit`, which needs none, answers
at once without attribution: `cause` kind `unattributed`, no rows,
`process_count` 0, and the daemon starts collecting a table for the next call.
`attribution_age_ms` gives the held table's age (at most 5000) and is absent
when the call collected its table or attributed nothing; the text output adds
it to the `cause` line (`(processes as of 2.3 s ago)`). The age is measured on
the monotonic clock, so a wall-clock step does not change it. The attribution
is `cause`, `top_cpu`, `top_rss`, `families`, `dirs`, `unknown`, `devices` and
`process_count`; the verdict's inputs (load, memory, disk) are read for each
call. The first call, or the first after 10 quiet minutes, still waits the CPU
window; `elapsed_ms` includes any table the call collected.
`spectra-mcp` keeps the same tracker in-process for its `load`
and `idle` tools. `--no-daemon` (or `SPECTRA_NO_DAEMON=1`) measures locally;
a missing or older daemon falls back to local measurement silently.

The `cause` kind is `indexing`, `roots`, `ci-runner`, `process-storm`, `disk`, `other`, `none`
or, from a macOS daemon's `admit` (above), `unattributed`.
`ci-runner` names work from a self-hosted CI runner on the host: a process
with a GitHub Actions `Runner.Worker` / `Runner.Listener`, `gitlab-runner` or
`buildkite-agent` ancestor, or a cwd under an `actions-runner*/_work/`
directory. Its `runner` field names the runner and `repo` the job's
repository directory (`_work/<repo>/<repo>`) when a cwd shows it; the same
processes form one `ci-runner` family per runner. A process whose cwd is
under a `--root` stays with that root. CI is summed across every runner
install, so when `--root` is given each root's total CPU (all its worktrees
together) is compared with the CI total: the busiest root wins when its total
is at least the CI total (a root at 200% beats four CI jobs at 40% each, 160%;
it loses to four at 80% each, 320%), and CI stays the cause otherwise. A
leading lane is therefore still reported as `roots`.

`process_storm` is present when one job starts processes without end or holds very many
of them: each can live too short to show in `top_cpu`, so the host only looks busy. It is then
also the cause, unless the disk is, and an `admit` becomes a `hold`. Two things count as a
storm (`signals` lists the thresholds crossed):

- many processes: one process group has 500 or more alive (20 per CPU if that is more), or one
  command of one user twice as many, and half of them started in the last minute, or they are half of
  the processes of a user who is at 40% of the process limit or more. A server's long-lived workers
  are not a storm.
- few at once but restarting without end: 150 or more new processes per second and CPU on the
  host, 40% or more system time, and one group or command with at least 6 processes per CPU (and at
  least 64), a quarter of them under a minute old. A parallel build doesn't reach all three. This
  needs the host CPU sample, so `--sample 0` turns it off.

It names what the processes share (`by`: `process_group` with its `pgid`, or `command`), how many
are alive (`processes`), `new_per_sec`, `system_pct`, the start of the oldest one (`since`: it has
run at least that long), the oldest living `parent`, the working directory, and the user's processes
against the limit (`user_processes`, `user_limit`, `0` when unknown or unlimited). `severity` is
`critical` from 50% of that limit. `detail` says it all in one sentence.

`new_per_sec` is for the whole host and counts processes that already ended: pids are handed out in
order, so the pids and start times of the living ones show how many came between them. When all but
that rate looks like a storm, the call measures it for another 250 ms. On Linux it
counts threads too. The parent's `command_line` is only its program, a known program's subcommand,
paths that are arguments of their own, and how many arguments are left out, as any other argument
can hold a secret ([`spectra orphans`](orphans.md) has the rule). Spectra only reports a storm; it ends nothing.

`critical_alerts` lists the daemon's firing critical alerts (`key`, `title`, `detail`,
`fired_at`), when the daemon answers and has any. One with `holds` turns an `admit` into a `hold`.
`load.high` and `disk.free` don't, as this call's own limits judge them, nor does `spawn.rate`
unless the daemon found a storm in its last two probes: booting a simulator starts as many
processes. The daemon's storm is then in `process_storm`, with the time it was first seen. A
script that makes its own verdict should start nothing while `process_storm` is present or an
alert holds. `--no-daemon` has no alerts, but looks for a storm itself.

A daemon's answer has `storm_checked`. When it doesn't, the daemon is older than this check, no
storm was looked for, and `notes` says so: restart the daemon.

On macOS the names of processes and families are the kernel's names for the programs, as in
[`spectra whois`](whois.md): `unknown` when it has none, never what `ps` lists, which can be any
argument or environment variable. A macOS daemon started before an upgrade may still send those. Its
answer lacks `names_from_kernel`, so `spectra load` drops it, says on stderr that the daemon needs a
restart, and measures by itself, without the daemon's alerts. On Linux names are the kernel's `comm`,
which a process can change.

`devices` counts booted iOS simulators (one per CoreSimulator device UDID) and
running Android emulator instances (one per `qemu-system-*` process that has
an `emulator` launcher ancestor, an AVD name or an `/emulator/qemu/` path, so
colima, lima, podman machine and libvirt qemu are not counted; or an `emulator`
launcher with none below it; `avd` from `-avd NAME` or `@NAME`). `booted_recently`
counts those whose earliest process started within `--boot-window` (default
`5m`, also `boot_window_seconds`); `by_root` counts devices whose process cwd
or parent chain lies under a `--root`. Simulators are started by
CoreSimulator, not by the shell that ran `simctl boot`, so they rarely carry a
root. Each `list` entry has `kind`, `id`, `pid`, `members`, `cpu_pct`,
`rss_kib`, `started_at`, `age_seconds`, `booted_recently` and `root`.

When the cause is `indexing` and `--root` is given, `spotlight` reports each
root: `excluded` (`true` for a `.noindex` suffix on the root or any ancestor
directory name, a `.metadata_never_index` marker at the root or above (newer
macOS may ignore that marker inside ordinary folders, so prefer `.noindex` or
the privacy list), or a matching entry in the volume's Spotlight privacy list; `false`
when that list was read and does not name it; `null` when there is no marker
and the list, which is root-only on current macOS, cannot be read),
`privacy_list` (`listed`, `not_listed` or `unreadable`), `volume` (the
volume's `mdutil` state as `spectra storage --spotlight` reads it), `size`
(file count and allocated bytes from a walk bounded to 3 seconds; `partial`
when it hit the bound) and a `hint` naming the action: exclude the root, or
shrink it. Nothing is written or changed. On Linux each entry carries only
`unsupported`.
