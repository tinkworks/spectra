# spectra services

`spectra services [--json] [--domain system|user|all] [--label TEXT] [--running]
[--on-demand]` lists launchd jobs on macOS and systemd services on Linux.

## services check

`spectra services check [--json] [--domain system|user|all] [--include-apple]`
answers one question: is every service that is set to start started by
something, and can it start on this host? It reads configuration only and
starts nothing.

```text
refuted: some services cannot start as configured
  cannot-start     system  app.service
      Requires=db.service, which cannot start: systemd cannot load it (LoadState=not-found)
Evidence:
  systemctl show app.service: Requires=db.service
  systemctl show db.service: LoadState=not-found
```

| Outcome | Exit code | Meaning |
| --- | --- | --- |
| `proved` | `0` | No finding, and everything the answer rests on was read and modelled. |
| `refuted` | `1` | At least one finding, each with its evidence. |
| `unsupported` | `3` | No finding, but something listed under `unsupported` could hide one. |

A usage error exits `2`. A refuted answer can list `unsupported` entries too:
the findings hold without them.

| Finding | systemd | launchd |
| --- | --- | --- |
| `cycle` | Units that one start pulls in together and that each wait for the next (`After=`, `Before=`). Only what is set to start counts. One cycle is shown for each group of entangled units. | Jobs that each start only while the next is running (`KeepAlive`'s `OtherJobActive`). |
| `unreachable` | An enabled unit that nothing starts: not the boot target, a timer, socket or path, D-Bus, a device, a desktop session, or an event such as sleep. | A job with no start condition, or whose only one waits for a job that is not there. |
| `cannot-start` | A false condition or assertion, a program or its `#!` interpreter, `EnvironmentFile=`, `WorkingDirectory=`, user or group that does not exist, a unit that does not load, a requirement that is missing, masked or cannot start itself, or a timer, path or automount whose unit does not load. | The program does not exist. |
| `dangling-socket` | A socket whose service is missing or masked, or, with `Accept=yes`, whose template is. | A job with `Sockets` whose program does not exist. |

A finding is not always a mistake. A distribution can enable a service that
runs only until a file exists: `ssl-cert.service` is reported once its
certificate is there. The evidence line says which condition it was.

On systemd, the units set to start are the enabled ones and the boot target,
with everything they pull in, and what their timers, sockets, paths and
automounts activate.

A desktop can start its session under a target of its own, such as
`sway-session.target`. Apart from `gnome-session.target` and the ones in
systemd.special(7), such a target is known only while it is active, so run the
check from inside the session: outside it, what the target pulls in is
`unreachable`. A unit that is active, however it was started, is never
`unreachable`.

### What is not modelled

These are listed under `unsupported` when the answer depends on them, never
guessed at:

- systemd conditions other than `PathExists`, `PathIsDirectory`,
  `PathIsSymbolicLink`, `FileNotEmpty` and `FileIsExecutable`, and any with a
  `%` specifier. A unit that is running, or whose conditions systemd last saw
  hold, needs none of them judged.
- systemd programs of a unit with `RootDirectory=` or `RootImage=`, a missing one
  that `BindPaths=` or an extension image may provide, and one given by a name
  that is not in systemd's usual directories. One marked `-` is not judged, as
  its failure does not count.
- a device that is not there now, but may still appear: one a unit has in
  `Requires=`, `BindsTo=` or `Requisite=`, or one that a mount or swap uses.
- a `Requisite=` unit that is not active and that neither the boot nor what starts
  the unit starts: `Requisite=` does not start it.
- `Conflicts=` between two units that are both set to start. Units that only an
  event such as the shutdown starts are meant to stop others and are not listed.
- a mount or swap whose `What=` is a path that does not exist, and a socket whose
  `ListenSpecial=` or `ListenUSBFunction=` is.
- systemd programs that cannot be read to look for a `#!` line, and scripts whose
  interpreter is not an absolute path.
- systemd inputs that may still appear: a missing `EnvironmentFile=` or
  `WorkingDirectory=`, or a missing program, under `/run`, `/var/run`, `/tmp`
  or `/dev/shm`, and a missing `WorkingDirectory=` that `StateDirectory=` or the
  like, or a mount setting, may create. Also an `EnvironmentFile=` pattern and `WorkingDirectory=~`.
- the conditions of a timer, socket or path, as above, when what it activates
  cannot start or runs into a cycle.
- accounts that `getent` cannot look up, and `User=`, `Group=` and
  `SupplementaryGroups=` of the user manager, which may not be allowed to
  switch to them.
- a missing path in `ReadWritePaths=`, `BindPaths=` and the settings like them,
  `NetworkNamespacePath=`, `IPCNamespacePath=`, `TTYPath=`, `LoadCredential=`, or
  a standard stream's `file:`, `append:` or `truncate:`.
- launchd's `LimitLoadToHosts` and `LimitLoadToHardware` and their opposites,
  `BundleProgram`, `RootDirectory`, programs without an absolute path, and
  `KeepAlive` conditions other than `SuccessfulExit`, `PathState`,
  `OtherJobEnabled` and `OtherJobActive`.
- unit files and plists that cannot be read, and a manager that does not answer.

Of the other dependency settings in systemd.unit(5), `Requires=`, `BindsTo=`,
`Wants=`, `Upholds=`, `After=` and `Before=` are judged, and so are
`RequiresMountsFor=` and `WantsMountsFor=`, which systemd turns into the first
ones. `PartOf=`, `PropagatesStopTo=`, `StopPropagatedFrom=` and
`StopWhenUnneeded=` only stop a unit that has started, and are out of scope. So is
a unit that needs a `Type=oneshot` service without `RemainAfterExit=` to stay
active (`BindsTo=` with `After=`, or `Requisite=`): that service is inactive again
once it finishes. `JoinsNamespaceOf=` and the reload settings do not decide
whether a unit starts.

Out of scope: failures at run time, timing, file permissions and signatures,
what a program needs to load (its format, its libraries, a launchd script's
interpreter),
what a unit's own sandbox hides from it (`ProtectHome=`, `TemporaryFileSystem=`),
security profiles, resource limits, sockets passed as a standard stream,
templates with no instance, units that are not enabled and that only D-Bus, an
event, `OnFailure=` or `OnSuccess=` starts, and other users' services. Disabled
services are left out, and so are the jobs under `/System/Library` unless
`--include-apple` is given; `skipped` counts them.

### JSON

The object has `outcome`, `question` (`services`), `witness.findings[]` (only
when refuted: `kind`, `domain`, `nodes`, `reason`, and `path` for a cycle, whose
last entry repeats the first), `evidence[]` (`source`, `line` when known,
`text`), `unsupported[]` (`construct`, `source`, `line`, `reason`) and
`skipped[]` (`what`, `reason`). It is the envelope of
[Verified answers](../../design/verified-answers.md). A job's program is shown,
its arguments never are.
