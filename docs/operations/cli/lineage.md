# spectra lineage

`spectra lineage [--json] <pid>` answers "who started this, and what did it
start?": the ancestor chain nearest-first up to pid 1 (user, start time,
command) and the descendant tree with per-node RSS and CPU plus subtree totals.
Nodes are flagged `zombie` (inferred, since no process state is collected:
`<defunct>`, or on Linux a bracketed empty-cmdline process with no memory whose
parent is not a kernel thread) and the target `reparented` (PPID 1 and non-root; a
heuristic, as per-user launchd agents also match). Exits 2 on bad usage and 1
for an unknown pid.

On macOS `command` is the kernel's name for the program, as in [`spectra whois`](whois.md): `unknown`
when it has none, never what `ps` lists, which can be any argument or environment variable. So a
login shell shows as `zsh`, not `-zsh`. On Linux it is the kernel's `comm`, which a process can change.
