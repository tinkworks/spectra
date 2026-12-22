//! `spectra measure`: runs a command, or follows a pid, until it exits and prints one record of
//! its peak memory, CPU time, disk written and wall time, summed over the whole process tree.
//! The sampling and the tree logic are in [`spectra_host::jobmeter`]; this is the command layer.

use std::time::Duration;

use spectra_base::gojson::{Encoder, GoDuration};
use spectra_base::hostos::Kind;
use spectra_base::proc::Cmd;
use spectra_host::jobmeter::{
    DEFAULT_INTERVAL, Error, Interrupt, LinuxSource, MIN_INTERVAL, MacSource, Mark, Params, Record, Source, run_command, run_pid,
};

use crate::api::{Cli, Ctx};
use crate::command::Command;
use crate::flags::{FlagSet, goconv};

/// The environment variable the measured command's descendants inherit.
const MARK_KEY: &str = "SPECTRA_MEASURE_ID";

/// What to measure.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Options {
    /// Follow this pid instead of running a command (`0`: run `command`).
    pub pid: i64,
    pub command: Vec<String>,
    pub interval: Duration,
    /// How long to follow a pid; `None` until it exits.
    pub limit: Option<Duration>,
}

/// The process table for `ctx`'s OS, run against `f`.
fn with_source<R>(ctx: &Ctx, f: impl FnOnce(&dyn Source) -> R) -> R {
    match ctx.os.resolve() {
        Kind::Darwin => f(&MacSource { runner: ctx.runner.as_ref(), rusage: ctx.rusage.as_ref() }),
        _ => f(&LinuxSource { fs: ctx.fs.as_ref(), page_size: spectra_sys::page_size() }),
    }
}

/// Measures what `opts` names over `ctx`'s seams. `interrupt` reports the signals that ask to
/// stop; `forward_sigint` passes a SIGINT on to a command (a terminal's Ctrl-C already reached it).
pub fn collect(ctx: &Ctx, opts: &Options, interrupt: &dyn Fn() -> Interrupt, forward_sigint: bool) -> Result<Record, Error> {
    with_source(ctx, |source| {
        let params =
            Params { source, clock: ctx.clock.as_ref(), sleeper: ctx.sleeper.as_ref(), interval: opts.interval, interrupt, forward_sigint };
        if opts.pid > 0 {
            return run_pid(opts.pid, opts.limit, &params);
        }
        let (name, args) = opts.command.split_first().map_or(("", &[][..]), |(n, a)| (n.as_str(), a));
        let mark = Mark { key: MARK_KEY.to_string(), value: format!("{}-{}", ctx.system.pid(), ctx.ids.next()) };
        run_command(ctx.spawner.as_ref(), &Cmd::new(name, args.iter().cloned()), mark, &params)
    })
}

const SHORT_USAGE: &str = "usage: spectra measure [--json] [--interval 100ms] -- <command> [args...]\n       spectra measure [--json] [--interval 100ms] [--timeout 60s] --pid <pid>";

const USAGE: &str = "usage: spectra measure [--json] [--interval 100ms] -- <command> [args...]
       spectra measure [--json] [--interval 100ms] [--timeout 60s] --pid <pid>

Measure one job: run a command, or follow a pid, until it exits, and print the
peak memory, CPU time, disk written and wall time of its whole process tree.

The command's standard output goes to this process's standard error, so the
record on standard output stays parseable. The exit status is the command's
(128+N for signal N, 130 if interrupted with none), as time(1); 126 if it cannot
be run, 127 if it does not exist; with --pid it is 0. SIGINT, SIGTERM and SIGHUP
are passed to the command's processes and it is waited for; a second kills it.

Each field says how it was read (precision in --json): reaped fields are the
kernel's total for what the command's tree reaped (wait4), measured ones are
read directly, sampled ones are a lower bound from reads of the process table
every --interval. On Linux the kernel's peak memory of a command includes
spectra's own at its start, so a command that stays below that has a sampled
peak, or none. A field that
could not be read is null with the reason under unavailable, never 0. See
docs/operations/cli/measure.md.

";

/// The `measure` command.
pub const COMMAND: Command = Command::new(
    "measure",
    565,
    "Run a command or follow a pid and report its process tree's peak memory, CPU, disk written and wall time",
    run,
);

/// `spectra measure`.
pub fn run(cli: &mut Cli<'_>, args: &[String]) -> i32 {
    let mut fs = FlagSet::new("spectra measure");
    fs.set_usage(Box::new(|fs, out| {
        let _ = out.write_all(USAGE.as_bytes());
        fs.print_defaults(out);
    }));
    let as_json = fs.bool("json", false, "Emit one JSON object");
    let interval = fs.duration("interval", GoDuration(DEFAULT_INTERVAL.as_nanos() as i64), "How often the process table is sampled");
    let pid = fs.int("pid", 0, "Follow this pid instead of running a command");
    let timeout = fs.duration("timeout", GoDuration(0), "With --pid, stop after this long (0: until it exits)");
    if fs.parse(args, cli.stderr).is_err() {
        return 2;
    }
    let command = fs.args().to_vec();
    let to_std = |d: GoDuration| Duration::from_nanos(u64::try_from(d.0).unwrap_or(0));
    let opts =
        Options { pid: pid.get(), command, interval: to_std(interval.get()), limit: Some(to_std(timeout.get())).filter(|d| !d.is_zero()) };
    if let Err(e) = validate(&opts, timeout.get()) {
        let _ = writeln!(cli.stderr, "measure: {e}\n{SHORT_USAGE}");
        return 2;
    }
    cli.ctx.interrupt.catch_terminating();
    let ctx = cli.ctx;
    let interrupt = || {
        let (count, signal) = ctx.interrupt.signals();
        Interrupt { count, signal }
    };
    let rec = match collect(ctx, &opts, &interrupt, !spectra_sys::in_terminal_foreground()) {
        Ok(r) => r,
        Err(Error::Spawn { message, not_found }) => {
            let _ = writeln!(cli.stderr, "measure: {message}");
            // The shell's convention: 127 for a program that does not exist, 126 for one that
            // cannot be run.
            return if not_found { 127 } else { 126 };
        }
        Err(e) => {
            let _ = writeln!(cli.stderr, "measure: {e}");
            return 1;
        }
    };
    let written = if as_json.get() {
        Encoder { indent: true, escape_html: true }.encode(&mut *cli.stdout, &rec).map_err(std::io::Error::other)
    } else {
        cli.stdout.write_all(format_text(&rec).as_bytes())
    };
    if let Err(e) = written {
        let _ = writeln!(cli.stderr, "measure: write output: {}", spectra_host::goerr::errno_text(&e));
        return 1;
    }
    exit_status(&rec, ctx.interrupt.signals().1)
}

fn validate(opts: &Options, timeout: GoDuration) -> Result<(), String> {
    if opts.pid < 0 || (opts.pid == 0) == opts.command.is_empty() {
        return Err("give either a command after -- or --pid, not both or neither".to_string());
    }
    if opts.interval < MIN_INTERVAL {
        return Err(format!("--interval must be at least {}", goconv::format_duration(GoDuration(MIN_INTERVAL.as_nanos() as i64))));
    }
    if timeout.0 < 0 || (timeout.0 > 0 && opts.pid == 0) {
        return Err("--timeout needs --pid and a positive duration".to_string());
    }
    Ok(())
}

/// The command's own exit status, as time(1) passes it on. A command that was interrupted and
/// left none is never 0: it is 128+N for the signal N that arrived (130 for Ctrl-C).
pub fn exit_status(rec: &Record, received: i32) -> i32 {
    match (rec.exit_code, rec.signal) {
        (Some(c), _) => i32::try_from(c).unwrap_or(1),
        (None, Some(s)) => 128 + i32::try_from(s).unwrap_or(0),
        _ if rec.mode == "command" && rec.end == "interrupted" => 128 + if received > 0 { received } else { 2 },
        _ if rec.mode == "command" => 1,
        _ => 0,
    }
}

fn kib(v: Option<i64>) -> String {
    let Some(v) = v else { return "unavailable".to_string() };
    if v >= 1024 * 1024 {
        format!("{:.2} GiB ({v} KiB)", v as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.1} MiB ({v} KiB)", v as f64 / 1024.0)
    }
}

fn bytes(v: Option<i64>) -> String {
    let Some(v) = v else { return "unavailable".to_string() };
    if v >= 1 << 30 {
        format!("{:.2} GiB ({v} bytes)", v as f64 / f64::from(1u32 << 30))
    } else {
        format!("{:.1} MiB ({v} bytes)", v as f64 / f64::from(1u32 << 20))
    }
}

fn secs(ms: Option<i64>) -> String {
    ms.map_or_else(|| "unavailable".to_string(), |ms| format!("{:.3}s", ms as f64 / 1000.0))
}

/// The text form: one line per field, each with how it was read.
pub fn format_text(r: &Record) -> String {
    use std::fmt::Write as _;
    let how = |f: &str| r.precision.get(f).map_or("", String::as_str);
    let mut b = String::new();
    let status = match (r.exit_code, r.signal) {
        (Some(c), _) => format!("exit {c}"),
        (None, Some(s)) => format!("signal {s}"),
        _ => r.end.clone(),
    };
    let _ = writeln!(b, "{} (pid {}): {status}, {}", r.command, r.pid, r.end);
    let _ = writeln!(b, "  wall            {:.3}s  [{}]", r.wall_ms as f64 / 1000.0, how("wall_ms"));
    let _ = writeln!(b, "  peak rss        {}  [{}] summed over the tree", kib(r.peak_rss_kib), how("peak_rss_kib"));
    let _ = writeln!(b, "  peak process    {}  [{}] largest single process", kib(r.peak_process_rss_kib), how("peak_process_rss_kib"));
    let _ = writeln!(b, "  cpu user        {}  [{}]", secs(r.cpu_user_ms), how("cpu_user_ms"));
    let _ = writeln!(b, "  cpu system      {}  [{}]", secs(r.cpu_system_ms), how("cpu_system_ms"));
    let _ = writeln!(b, "  disk written    {}  [{}]", bytes(r.disk_write_bytes), how("disk_write_bytes"));
    let _ = writeln!(
        b,
        "  processes       {} at once, {} seen, {} still running at the end; {} samples every {}ms",
        r.processes_peak, r.processes_seen, r.survivors, r.samples, r.interval_ms
    );
    for (field, why) in &r.unavailable {
        let _ = writeln!(b, "  unavailable     {field}: {why}");
    }
    for note in &r.notes {
        let _ = writeln!(b, "  note            {note}");
    }
    b
}

#[cfg(test)]
mod tests;
