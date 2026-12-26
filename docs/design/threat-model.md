# Threat model

Spectra is a local diagnostic tool. It reads system state such as process
tables, application metadata, code-signing information, and optionally a
privileged helper's narrowly scoped telemetry.

## Trust boundaries

```text
Local CLI ── local collectors ── local files and system tools
     │
     ├── per-user daemon over a local Unix socket
     │
     └── optional privileged helper over a local Unix socket
```

The core binary opens no network listeners, includes no remote transport, and
cannot install or update software on another machine. Cross-machine trust,
transport, provisioning, and auditing are responsibilities of Spectra Remote.
The per-user daemon restricts its socket directory and socket permissions,
authenticates each peer UID using the kernel, and rejects other users before
reading requests. A nonblocking lock prevents two servers owning the socket;
the daemon stops if its socket is removed or replaced.

## Primary protections

- Keep diagnostic artifacts and snapshots owner-readable only.
- Scope privileged helper operations to a fixed allowlist and authenticated
  local callers.
- Treat heap dumps, recordings, process command lines, and permission data as
  sensitive local information.
- Preserve an explicit user boundary around destructive diagnostics and helper
  installation.

## Checked token invariants

The replay, expiry and changed-target rows in the two token-based sections
below ([launchd mutation](#helper-launchd-mutation) and
[root process terminate](#helper-root-process-terminate-proposed)) rest on
the helper's confirmation tokens. A TLA+ model of those tokens is checked
exhaustively within a stated bound:

> The helper never signals a process, or changes a daemon, that the user did
> not confirm: it acts only with an unused, unexpired token that the same uid
> prepared for the same method and target, and only if no bound fact of the
> target changed.

- **Bound:** at most two concurrent requests, two uids, two targets, five
  tokens and one change to a target, spread over three configurations. No
  single configuration reaches every maximum.
- **It checks the design, not the code.** The launchd and systemd methods
  follow the modelled order. The terminate method has no code yet.
- **It assumes the final re-check and the action are one step.** The race
  between them stays a remaining risk, listed under
  [root process terminate](#helper-root-process-terminate-proposed).
- **"Confirmed" means a token was prepared.** A hostile client running as an
  admin user can call both methods itself.

The invariants, the bound of each configuration and what the model leaves out
are in [privileged helper](privileged-helper.md#checked-token-model).

## Helper launchd mutation

Status: implemented (step 1 of issue #600). See
[helper launchd mutation](helper-launchd-mutation.md). The VM integration
test is a manual pre-release step, run in a disposable Tart VM. The
Developer ID test certificate is imported into a keychain only inside that
VM, and the owner keeps the `.p12` on the host
([helper VM integration test](helper-vm-test.md)).

New assets:

- The system launchd domain's enabled/disabled overrides and its loaded
  jobs, including third-party daemons other software depends on.
- Confirmation tokens held in the helper's memory.
- Audit lines recording which daemon was changed, by which uid.

| Threat | Mitigation |
|---|---|
| Caller names an arbitrary path or Apple job | Request carries a label only; the plist path is fixed to `/Library/LaunchDaemons/<label>.plist`; `com.apple.*`, `/System` and Apple-signed code are refused |
| Symlink or swapped file redirects the change | `lstat` + `O_NOFOLLOW` + inode match; programs checked with `EvalSymlinks`; plist must be root-owned and not writable by others |
| Launchd runs a different job by the same label | Duplicate-label scan and `launchctl print system/<label>` path and program cross-check |
| Spoofed ownership of a daemon | Program must sit in a `/Applications` bundle (or `PrivilegedHelperTools` tied by bundle id); both pass strict `codesign` with the same verified team id |
| Replay or prepare-one, execute-another | Single-use, uid- and action-bound token, 60 s expiry, every check re-run and the bound facts compared |
| Argument injection into `launchctl` | Label charset validation; fixed argv to `/bin/launchctl`, no shell |
| Non-admin `_spectra` member disables system daemons | Mutation requires uid 0 or `admin` group membership, checked per call |
| Disabling security software or the helper itself | Helper's own label refused; every change audited; root-owned denylist (`/Library/Application Support/Spectra/helper-denylist.plist`: endpoint security, MDM, backup agents) always refused, and all mutations refused if the file exists but is not root-owned `0644` or stricter |
| Toggling a daemon to cause disruption | 10 mutations per 10 minutes per uid, one mutation in flight |
| Prepared plan differs from what executes (e.g. daemon loaded after `prepare`, adding a `bootout`) | Token binds the loaded state and the planned argv; any difference at execute refuses `target_changed` and nothing runs |
| Undoing an MDM administrator's decision | Daemons matched by a `com.apple.servicemanagement` managed-preferences rule or flagged managed in BTM are refused; an unreadable management source refuses `management_unknown`; the denylist covers MDM-installed agents these sources miss |
| Program replaced after verification, so launchd runs other code as root | The program and every directory above it must be root-owned, not world-writable and not group-writable (except an `admin`-group directory such as `/Applications`), with no symlink; refused `program_writable` otherwise, at prepare and again at execute. This also protects every later launch, since launchd runs whatever is at that path as root |
| Loss of the files that launch a daemon | No delete, move or edit operation exists; `disable` only adds a launchd override and boots the job out, so the plist, program and bundle are untouched |

`enable` removes the override `disable` added. When the daemon is not
loaded, `enable` also bootstraps (loads) it from the verified plist; an
on-demand daemon is then loaded but not running until triggered. If that
`bootstrap` fails, the daemon stays enabled but stopped. The result reports
"enabled but not loaded", and the daemon next starts at boot or by a
manual `sudo launchctl bootstrap`. `enable` does not restore anything
beyond the override and the loaded state. In particular, it does not
restore a process's runtime state from before `disable` stopped it.

Remaining risk: an admin user, or malware running as one, can disable a
verified third-party daemon that is not on the denylist and not detectably
managed, without the password prompt `sudo` would ask for. The denylist
covers security, MDM and backup agents by category, but it is only as
complete as its entries, and anyone with `sudo` can edit it. Management
detection sees only service-management rules and BTM flags. An admin can
still run `sudo launchctl` directly with the commands the refusal prints.
`enable` also loads a not-loaded daemon, so re-enabling a verified daemon
normally starts it at once if it runs at load. If its bootstrap fails, it stays enabled but
stopped until boot or a manual bootstrap. This is a deliberate, narrow
privilege step, and the audit log records every prepare and execution.

## Helper eslogger stream

Status: implemented ([#751](https://github.com/tinkworks/spectra/issues/751)).
Observe-only: it changes no system state. See
`helper.eslogger.sample` in [privileged helper](privileged-helper.md).

New assets:

- Every user's exec argv, working directories, executable paths and code
  signing identities, which eslogger running as root sees system-wide.
  Command lines can hold secrets (tokens passed as arguments).
- The helper's CPU, memory and threads while a window runs, and the root
  `eslogger` child processes it starts.

| Threat | Mitigation |
|---|---|
| A caller reads another user's (or root's) process activity | The uid is the kernel's peer credential for the socket, never a request field. An event is kept only when every process it names (instigator, exec target, fork child) has the caller's uid as real and effective uid. Setuid execs and cross-uid forks are dropped. Events whose uids cannot all be read are dropped (fail closed). The count of dropped other-uid events is not reported |
| Peer spoofing: claiming another uid | No request field carries a uid; an unknown `uid` field is refused. The dispatcher closes a connection whose peer the kernel cannot name before reading it. The socket is `root:_spectra` `0660` |
| Argument or path injection into eslogger | `/usr/bin/eslogger exec fork exit` is a constant, spawned by absolute path with no shell, an empty environment and `/` as working directory. The spawn seam takes no arguments. Requests with any field besides `duration_ms` and `max_events` are refused before anything runs |
| Secrets in exec environments | The environment is never copied out of eslogger's record. Argv is returned to the user who ran the process, who could read it with `ps` anyway |
| Resource exhaustion (long windows, event floods, huge lines, many callers) | `duration_ms` at most 60 s; `max_events` at most 10000; 3 MiB response cap below the 4 MiB frame cap; lines over 256 KiB skipped unread; parsed lines buffered in a bounded channel of 1024; stderr capped at 4 KiB; one window per uid and two in total; the per-uid request rate limit still applies |
| eslogger left running as root | It is killed and reaped when the window, event cap or size cap ends; when its output ends; when the caller hangs up (the dispatcher polls the connection with `poll` and `recv(MSG_PEEK)` while the method runs); and when the helper gets SIGTERM or SIGINT (running windows are cancelled and awaited up to 3 s). If the helper is killed outright, eslogger's next write to the closed pipe ends it |
| Schema drift turns a parse into a leak | Only named fields are read; unknown event shapes and unreadable uids are dropped and counted (`unparsed`); a `schema_version` other than 1 is reported to the caller |
| Event data in the audit log | The window's audit line holds uid, stop reason and counts only |

Remaining risk: argv is returned unredacted to the user who ran the
process, so secrets passed on a command line reach the CLI's output and any
file the user redirects it to. (The daemon redacts what it stores, see below.) A process that drops its own uid to the
caller's (a root daemon spawning a worker as that user) produces events with
the caller's uid, and the method returns them, as `ps` would show them. If
the helper is killed with SIGKILL while a window runs, eslogger lingers until
its next write, which on a running system is within moments. Whether a
launchd-started helper's Full Disk Access grant covers its eslogger child,
and the event volume during a build on a developer machine, still need to be
checked on a real Mac; without FDA the method fails with a clear error and no
events.

## Daemon eslogger history

Status: implemented ([#1053](https://github.com/tinkworks/spectra/issues/1053)).
On macOS with the privileged helper installed, the per-user daemon runs
`helper.eslogger.sample` windows back to back. They feed the spawn origins and
the spawn rate, and are stored in the watch database. It is on by default;
`spawn.eslogger: false` in `watch.yml` turns it off. See
[local daemon](../operations/daemon.md#eslogger-windows).

New assets:

- A history at rest of what the user ran: for each exec the time, pid, ppid,
  executable path, signing and team id, and an outline of the arguments; for
  each fork the child's pid; for each exit the status.
- A root `eslogger` that runs almost all the time, not only when asked.
- The unredacted argv (first 512 bytes) and working directory of the user's
  processes in the daemon's memory. The spawn probe keeps them only for parents;
  an exec event adds them for any recorded process. A process that a probe also
  saw keeps them for up to 24 hours after it exits, and one that something alive
  descends from for as long as that lives. `process.origins` returns them to
  callers of the daemon's socket.

| Threat | Mitigation |
|---|---|
| Secrets in arguments reach the disk | No whole argv is stored. Patterns can't find every secret, so the outline names only what is safe: the program, a known program's subcommand, plain paths under known top folders, and how many arguments are left out. The working directory, the CDHash and the environment are not stored. `spawn.details: false` leaves the outline out too, and then no argv is kept in memory either |
| Another user reads the history | The database, its write-ahead log and its index are set to mode 0600 whenever their owner opens them with Spectra, also when an earlier version made them readable by others; a folder Spectra creates for it is 0700. No daemon method returns the stored windows |
| The history grows without end | Windows go after 7 days, and the oldest go first above 256 MiB of them, checked at each write. At most 2,000 events of a window are stored, with the count of all. Windows without events are not stored |
| Another user's events are stored | The helper returns the caller's events only (above), and the daemon drops any event whose uid is not its own |
| A process storm keeps root `eslogger` and the daemon busy | A window ends at 10,000 events or 3 MiB, and the next starts no sooner than one window length after it, so a storm costs no more windows than a quiet time |
| A failing `eslogger` is started over and over as root | After an error, when `eslogger` ends partway through a window, or without a helper, the daemon waits 5 minutes |
| `eslogger` outlives the daemon | The daemon's exit closes the connection, and the helper then kills `eslogger` |

Remaining risk: a path given as an argument, and the path of an executable, are
stored as they are, so a secret in a file name is too. Anything that runs as the
user can read the database, as it can read the user's shell history. Deleted rows
stay in the file's free pages until SQLite reuses them. The helper
writes two lines to its log for each window, about 5,400 a day by calculation at
the default length, and one for each request it refuses: `spectra spawns
--eslogger` sends at most 25 while it waits for its turn. So its rotated log
(7 files of 1 MB) reaches back a shorter time, also for the audit lines of the
launchd methods. The helper runs two windows at once, so with the daemons of
three users some windows are refused and retried.
The CPU cost and the event volume on a Mac in use are still to be measured
([#1054](https://github.com/tinkworks/spectra/issues/1054)).

## Helper root process terminate (proposed)

Status: **Proposed — awaiting owner go-ahead** (step 2 of issue #600). No
code exists. See [helper root process terminate](helper-process-terminate.md).

New assets:

- Running root-owned processes of third-party software. Another process may
  depend on one being alive, and its unsaved state is lost when it exits.
- Confirmation tokens for this method, held in the helper's memory in a
  store separate from step 1's.
- Audit lines recording which process was signalled, by which uid.

| Threat | Mitigation |
|---|---|
| Caller signals an arbitrary or system process | The request carries a pid and an observed start time only. Real and effective uid must be 0. The executable (`proc_pidpath`, not argv) must sit in a verified third-party app directly under `/Applications`. `/System`, `/usr`, `/bin`, `/sbin`, `/Library/Apple`, `/Library/PrivilegedHelperTools`, Apple-signed code, system extensions, the helper and its parent are refused. Pids 0 and 1 are rejected as malformed |
| Pid reuse: the user confirms one process and another receives the signal | The pid and start time must match at prepare. The full microsecond start time, the ruid, the euid and the kernel's running CDHash are bound into the token. Identity is re-read after the `codesign` and `csops` calls, at execute, and once more after a kqueue `NOTE_EXIT` filter is attached; that kqueue is polled immediately before `kill(2)`. A two-syscall window remains (see Remaining risk) |
| Process path or name spoofed to look like a trusted vendor's | Identity comes from the kernel (`kinfo_proc`, `proc_pidpath`), not from argv or `comm`. `codesign` dynamic validation (`+<pid>`) must satisfy the bundle's team requirement. The kernel's running CDHash (`csops`) must equal the on-disk executable's |
| Binary replaced after launch, so the running code is not the verified file | The kernel's running CDHash is compared with the file's architecture slices, and `codesign -dv +<pid>` is never trusted for it. Refused `code_mismatch` |
| The process `execve`s another image between the checks and the signal | A kqueue `NOTE_EXEC` filter is registered before the checks. An exec before `kill(2)` refuses `target_changed`, and one just after is reported `exec_race` in the result and the audit line |
| Killing security, MDM or backup agents, or their workers | Step 1's root-owned denylist also matches bundle ids, signing identifiers, the label of the nearest ancestor system job, and the labels of every job whose program lies in the same bundle. A worker a denylisted daemon spawned is therefore refused, even after it is reparented to launchd. Unreadable ancestry fails closed. `TeamIDs` ships empty, so team matching protects nothing until an administrator adds entries. Endpoint-security system extensions are outside the allowed paths. The main processes of launchd daemons are refused (`launchd_job`), and stopping a daemon goes through step 1's denylist-checked `disable` |
| A non-admin `_spectra` member probes root processes | Decode, rate limits and the admin check run before any read about the target. Pre-authorization errors carry no target facts |
| Replay, or prepare-one-execute-another | Single-use token bound to uid and every identity fact. 60 s expiry. All checks re-run |
| Signal escalation or flooding | SIGTERM only, sent once, never to a process group. 10 per 10 minutes per uid, counted separately from step 1. One helper mutation in flight, with the mutex shared with step 1 and held only through `kill(2)` |
| Non-admin `_spectra` member signals root processes | uid 0 or `admin` group membership required, checked per call |
| Argument injection | Integer pid and start time with strict decoding. `kill(2)` called directly. `codesign` and `launchctl` run with fixed argv and no shell |
| Secrets leaking through the audit log | The audit line holds identity and outcome only: never argv, environment, command line or token |

Remaining risk: an admin user, or malware running as one, can stop a
verified third-party root process that is not denylisted, without the
password prompt `sudo kill` would ask for. That user could run `sudo kill`
anyway. The effect is limited to one SIGTERM, which a process may handle
or ignore. Stopping the process can still interrupt work, such as an
update or a backup run that is not denylisted. A race spanning two system
calls remains between the kqueue poll and `kill(2)`. If the process exits
and its pid is reused inside that window, the signal reaches the new
process. If it `execve`s inside that window, the signal reaches the new
image; that case is detected afterwards and reported as `exec_race`. XNU assigns pids from an increasing counter that any user can
drive to wrap. The public API has no audit-token signal, so this risk is
stated, not closed. Adopting the private `proc_signal_with_audittoken` is
left to the owner. If the process holds no root privilege, or
launchd relaunches it, the method achieves nothing lasting. A relaunch
needs no new privilege, so it is not a risk.
