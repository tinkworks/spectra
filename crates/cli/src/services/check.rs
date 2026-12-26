//! `spectra services check`: whether every service that is set to start can, as a verified answer
//! (docs/design/verified-answers.md) from [`spectra_macos::servicegraph`].

use std::io::{self, Write};
use std::sync::Arc;

use spectra_base::gojson::Encoder;
use spectra_macos::servicegraph::{self, OUTCOME_PROVED, OUTCOME_REFUTED, Options, Report};
use spectra_macos::startup::Deps;

use crate::api::{Cli, Ctx};
use crate::flags::FlagSet;

const EXIT_PROVED: i32 = 0;
const EXIT_REFUTED: i32 = 1;
const EXIT_USAGE: i32 = 2;
const EXIT_UNSUPPORTED: i32 = 3;

pub fn collect(ctx: &Ctx, opts: &Options) -> Report {
    let deps = Deps {
        os: ctx.os,
        fs: Arc::clone(&ctx.fs),
        runner: Arc::clone(&ctx.runner),
        env: ctx.env.as_ref(),
        clock: ctx.clock.as_ref(),
        accounts: ctx.accounts.as_ref(),
    };
    servicegraph::check(&deps, opts)
}

pub fn run(cli: &mut Cli<'_>, args: &[String]) -> i32 {
    let mut fs = FlagSet::new("spectra services check");
    let domain = fs.string("domain", "system", "Domain: system, user, or all");
    let include_apple = fs.bool("include-apple", false, "Also check the jobs under /System/Library (macOS)");
    let as_json = fs.bool("json", false, "Emit JSON");
    if fs.parse(args, cli.stderr).is_err() {
        return EXIT_USAGE;
    }
    let opts = Options { domain: domain.get(), include_apple: include_apple.get() };
    // An answer about another domain than the one asked for would be wrong, so nothing is assumed.
    if !fs.args().is_empty() || !matches!(opts.domain.as_str(), "system" | "user" | "all") {
        let _ = writeln!(cli.stderr, "usage: spectra services check [--json] [--domain system|user|all] [--include-apple]");
        return EXIT_USAGE;
    }
    let report = collect(cli.ctx, &opts);
    if as_json.get() {
        let _ = (Encoder { indent: true, escape_html: true }).encode(&mut *cli.stdout, &report);
    } else {
        let _ = write_report(cli.stdout, &report);
    }
    match report.outcome.as_str() {
        OUTCOME_PROVED => EXIT_PROVED,
        OUTCOME_REFUTED => EXIT_REFUTED,
        _ => EXIT_UNSUPPORTED,
    }
}

fn write_report(w: &mut dyn Write, r: &Report) -> io::Result<()> {
    let summary = match r.outcome.as_str() {
        OUTCOME_PROVED => "every service set to start is started by something and can start",
        OUTCOME_REFUTED => "some services cannot start as configured",
        _ => "the answer depends on something the check does not model",
    };
    writeln!(w, "{}: {summary}", r.outcome)?;
    for f in r.witness.iter().flat_map(|x| &x.findings) {
        let nodes = if f.path.is_empty() { f.nodes.join(", ") } else { f.path.join(" -> ") };
        writeln!(w, "  {:<15}  {:<6}  {nodes}", f.kind, f.domain)?;
        writeln!(w, "      {}", f.reason)?;
    }
    section(w, "Evidence", r.evidence.iter().map(|e| format!("{}: {}", at(&e.source, e.line), e.text)))?;
    section(w, "Unsupported", r.unsupported.iter().map(|u| format!("{} ({}): {}", u.construct, at(&u.source, u.line), u.reason)))?;
    section(w, "Skipped", r.skipped.iter().map(|s| format!("{}: {}", s.what, s.reason)))
}

fn at(source: &str, line: i64) -> String {
    if line > 0 { format!("{source}:{line}") } else { source.to_string() }
}

fn section(w: &mut dyn Write, title: &str, lines: impl Iterator<Item = String>) -> io::Result<()> {
    for (i, line) in lines.enumerate() {
        if i == 0 {
            writeln!(w, "{title}:")?;
        }
        writeln!(w, "  {line}")?;
    }
    Ok(())
}
