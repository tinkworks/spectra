# spectra orphans

`spectra orphans [--root DIR]... [--min-age 1m] [--pids] [--no-daemon]
[--full-command-lines] [--json]` finds
leftover processes from worktrees and finished jobs: parent pid 1, a readable
working directory under a root (default: the current directory), and older than
`--min-age`. Spectra itself and its ancestors are excluded. PPID 1 is a
heuristic: it also covers per-user launchd/systemd services, tools that
daemonize on purpose, and anything started with nohup/disown. The list is
evidence, not a kill list, and a candidate with descendants may be the parent
of live work. Each candidate reports pid, user, age, RSS, CPU, cwd, command
name, what may be shown of its command line (below), descendant count and subtree RSS. `cwd_missing` is set
only when the directory does not exist (including a Linux `(deleted)` cwd);
`cwd_unreadable` marks any other stat failure such as a permission error or an
unmounted volume. Output is grouped by worktree like `spectra load`; group
RSS is the sum of subtree RSS ("incl. descendants"). A process whose cwd is
inside a `.../worktrees/<name>` directory that lost its `.git` is grouped under
that directory with `worktree_removed: true`. Known daemonize-by-design tools
(tmux, screen, adb, emulator, qemu-system-*, caffeinate, Gradle and Kotlin
daemons, ssh-agent, gpg-agent, dockerd, containerd, colima, lima*, syncthing)
are flagged `daemon_by_design: true`, shown in a trailing "Probably intentional
(daemonize by design)" section, and excluded from `--pids` and the exit code.
`--pids` prints a space-separated pid line of the remaining candidates for you
to review; the command never kills anything. Processes with an unreadable
working directory are skipped and counted. Exit codes: `0` none found, `3`
non-daemon orphans found, `1` runtime or output error, `2` usage error.

Any argument can hold a password or a token, and this output ends up in logs and
agents' transcripts. So the command line (`command_line` in JSON) is only the
program, a known program's subcommand (`git push`), paths that are arguments of
their own, and how many arguments are left out:
`git push /work/repo (2 more arguments)`. What follows a flag is left out, a path
too. An absolute path must start with a usual top folder such as `/Users` or `/tmp`.
The program is `argv[0]` only when the kernel's record of the executable agrees,
because a process can write anything there; otherwise it is the executable's
path. The names must be the same, except for upper and lower case, a login shell's
dash in front, and a name that the kernel cut short. A folder in `argv[0]` must be the
executable's too; when the kernel gives no path, it is shown only if it would be as
an argument. When the kernel gives neither a name nor a path, macOS shows `unknown`,
because the name that `ps` gives there can be any argument or environment variable. Linux shows
its own name for the process if it is plain. Where the arguments can't be read (another user's process on macOS, an
older daemon's record), only the program is shown, with `(arguments not shown)`.
A file or folder name that is itself a secret still shows, as it does in `cwd`.
`--full-command-lines` shows every argument, for a person at their own terminal.
The MCP tool has no such option.

On Linux the parent test reads the cgroup: a child of init counts unless its
cgroup is under a `.service` unit, and a child of `systemd --user` counts when it
sits in a `.scope`. Inside a `.service` cgroup, a child of init still counts when
it is not that cgroup's earliest process (the unit's main process): that is
what a CI step's `nohup cmd &` or a tool run by a service-run agent leaves
behind.

Each candidate also carries an `origin` from the running daemon's spawn
records (see [Daemon](../daemon.md)); the command never starts the daemon.
`known: true` means the daemon saw the process with its original parent:
`parent` has that parent's pid, start time, name, `command_line` (as above), `cwd`, whether
it is `alive`, and `exited_at` (the first probe that no longer saw it). The
recorded ancestors are classified by role from their name and argv only (dead
processes have no executable to inspect): `session` is the nearest ancestor
that is an `ai_agent`, `terminal` or `shell`, and `agent` the nearest
`ai_agent`, live or dead. Without the daemon (or with `--no-daemon` or
`SPECTRA_NO_DAEMON=1`), without a start time, without a matching record, or
when the daemon first saw the process already reparented, `known` is false and
`reason` says why. Text output adds an `origin:` line under candidates with a
known origin.
