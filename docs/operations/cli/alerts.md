# spectra alerts

`spectra alerts [--state firing|resolved|all] [--limit N] [--json]` lists alerts.
`spectra alerts ack <id> [--json]` acknowledges one.
`spectra alerts mark <id> useful|noise [--note TEXT] [--by NAME] [--json]` records
whether an alert was worth showing; marking again replaces the mark, and
`spectra alerts unmark <id>` clears it. A mark keeps its label, who set it (`cli`
unless `--by` names someone), when, and a note; the name and the note are at most 280 characters each. `--note` and
`--by` go only with `mark`, and the MCP `alerts` tool refuses stray arguments too.
`--mark useful|noise|marked|unmarked` filters the listing, which gains a MARK
column once a listed alert is marked; a daemon too old to know marks ignores the filter,
and the command says so instead of printing every alert. `spectra alerts export [--mark useful|noise|marked] [--limit N]`
prints the marked alerts as JSON Lines, the framing `alerts watch --json` uses: one
`{"alert": ..., "samples": [...]}` object per line, the samples being the stored host
samples from 15 minutes before the alert fired to 5 minutes after, oldest first, and
`--limit` defaults to 100 (the MCP `export` too). Marks get no longer retention: samples last 7
days and resolved alerts 30, so export marked alerts within a week to keep their windows.
`spectra alerts health
[--json]` summarizes load, memory, disk, processes, and active alerts.
`spectra alerts watch [--samples] [--json]` streams daemon notifications.
These commands require a running daemon. `spectra whatswrong [--json]` keeps its
local ranking and adds active daemon alerts and a five-minute trend when available.
Both commands accept `--no-daemon`, and `SPECTRA_NO_DAEMON=1` disables daemon
