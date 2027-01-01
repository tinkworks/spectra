//! `spectra rules lint`: the rules of a rule file that can never fire, repeat another or
//! contradict it, as a verified answer (docs/design/verified-answers.md) from
//! [`spectra_rules::rules::lint`].

use std::io::{self, Write};

use spectra_base::gojson::Encoder;
use spectra_rules::rules::lint::{self, FactValue, OUTCOME_PROVED, OUTCOME_REFUTED, OUTCOME_UNKNOWN, Report};

use crate::api::{Cli, Ctx};
use crate::flags::FlagSet;

const EXIT_PROVED: i32 = 0;
const EXIT_REFUTED: i32 = 1;
/// Also for rule files that do not load: 1 says that they do and have a finding.
const EXIT_USAGE: i32 = 2;
const EXIT_UNDECIDED: i32 = 3;

pub fn collect(ctx: &Ctx, paths: &[String]) -> Result<Report, String> {
    super::validate(ctx, paths)?;
    lint::lint_files(ctx.fs.as_ref(), paths).map_err(|e| e.to_string())
}

pub(super) fn run(cli: &mut Cli<'_>, args: &[String]) -> i32 {
    let mut fs = FlagSet::new("spectra rules lint");
    let as_json = fs.bool("json", false, "Emit JSON");
    let rule_paths = fs.string("rules", "", "Comma-separated YAML rule files or globs to lint");
    if fs.parse(args, cli.stderr).is_err() {
        return EXIT_USAGE;
    }
    let paths = super::split_rule_paths(cli.ctx, &[rule_paths.get(), fs.args().join(",")].join(","));
    if paths.is_empty() {
        let _ = writeln!(cli.stderr, "usage: spectra rules lint [--json] --rules <rules.yml[,more.yml]>");
        return EXIT_USAGE;
    }
    let report = match collect(cli.ctx, &paths) {
        Ok(report) => report,
        Err(e) => {
            let _ = writeln!(cli.stderr, "rules lint: {e}");
            return EXIT_USAGE;
        }
    };
    if as_json.get() {
        let _ = (Encoder { indent: true, escape_html: true }).encode(&mut *cli.stdout, &report);
    } else {
        let _ = write_report(cli.stdout, &report);
    }
    match report.outcome.as_str() {
        OUTCOME_PROVED => EXIT_PROVED,
        OUTCOME_REFUTED => EXIT_REFUTED,
        _ => EXIT_UNDECIDED,
    }
}

fn write_report(w: &mut dyn Write, r: &Report) -> io::Result<()> {
    let summary = match r.outcome.as_str() {
        OUTCOME_PROVED => "every rule can fire, and none repeats or contradicts another",
        OUTCOME_REFUTED => "some rules can never fire, repeat another or contradict it",
        OUTCOME_UNKNOWN => "the rules have too many cases to check them all",
        _ => "the answer depends on something the lint does not model",
    };
    writeln!(w, "{}: {summary}", r.outcome)?;
    for f in r.witness.iter().flat_map(|x| &x.findings) {
        writeln!(w, "  {:<13}  {}  {}", f.kind, f.rule, f.reason)?;
        if !f.facts.is_empty() {
            let facts: Vec<String> = f.facts.iter().map(|(name, value)| format!("{name} is {}", show(value))).collect();
            writeln!(w, "      when {}", facts.join(", "))?;
        }
    }
    section(w, "Evidence", r.evidence.iter().map(|e| format!("{}:{}: {}", e.source, e.line, e.text)))?;
    section(w, "Unsupported", r.unsupported.iter().map(|u| format!("{} ({}:{}): {}", u.construct, u.source, u.line, u.reason)))?;
    section(w, "Skipped", r.skipped.iter().map(|s| format!("{}: {}", s.what, s.reason)))
}

fn show(value: &FactValue) -> String {
    match value {
        FactValue::Bool(b) => b.to_string(),
        FactValue::Int(n) => n.to_string(),
        FactValue::Uint(n) => n.to_string(),
        FactValue::Double(f) => f.to_string(),
        FactValue::Text(s) => spectra_host::goerr::quote(s),
    }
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
