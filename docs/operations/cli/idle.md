# spectra idle

`spectra idle [--root DIR]... [--pids N,N] [--min-age 10m] [--max-cpu 1]
[--window 5s] [--timeout 1m] [--json]` lists long-idle holders: processes
under a root or named by pid that are older than `--min-age` and that, with
all their descendants, used under `--max-cpu` percent of one CPU (summed) over
the `--window` sample. Each has its parent chain, descendants and cheap wait
evidence (Linux `wchan`; open files named like locks). Of its command line only
what [`spectra orphans`](orphans.md) shows by default is shown. The names of a holder,
its parents and its descendants follow the same rule, so a script shows as its
interpreter, and a process without a name to show as `unknown`. On macOS a process that
ended but that its parent hasn't waited for shows as `<defunct>`. A daemon started
before an upgrade may still send command lines and names as the process wrote them, secrets
included. Its answer lacks `names_from_kernel`, so `spectra idle` drops it, says on stderr that the daemon
needs a restart, and measures by itself, which takes a second window. Nothing is killed.
Exit codes: `0` none found, `3` idle holders found, `1` error (including CPU
that could not be measured over a window and a `--root` that is not a
directory), `2` usage. See [Idle holders](../idle-holders.md).
