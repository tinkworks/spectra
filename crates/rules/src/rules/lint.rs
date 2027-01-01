//! `spectra rules lint`: which rules of a rule file can never fire, only fire when another one
//! does, or contradict another one.
//!
//! The answer has the shape of docs/design/verified-answers.md and holds for every snapshot, not
//! only the ones seen so far. Each match is compiled to a small model of CEL (`model.rs`) whose
//! facts are numbered (`compile.rs`, `schema.rs`), and `search.rs` tries one value of every class
//! the rules can tell apart. What the model does not cover is listed in `unsupported`, never
//! guessed at. A finding stands on its own, so `refuted` wins over `unsupported`.

mod compile;
mod model;
mod schema;
mod search;
mod witness;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;

use serde::Serialize;
use spectra_base::fs::Fs;
use spectra_base::gojson;
pub use spectra_macos::servicegraph::{Evidence, OUTCOME_PROVED, OUTCOME_REFUTED, OUTCOME_UNSUPPORTED, Skipped, Unsupported};

use super::cel_env::{self, Match};
use super::types::{RuleError, Severity};
use super::yaml::{YamlRuleSpec, load_files, load_yaml_rule_specs};
use compile::{Compiled, Fact};
use model::V;
use schema::Schema;
use search::{LIMIT, Verdict, search};

pub const QUESTION: &str = "rules-lint";
/// A question took more steps than it may.
pub const OUTCOME_UNKNOWN: &str = "unknown";

/// No snapshot makes the rule fire.
pub const KIND_DEAD: &str = "dead";
/// Whenever the rule fires, another one fires for the same subject, at least as severe.
pub const KIND_SHADOWED: &str = "shadowed";
/// The rule and another one fire together and disagree.
pub const KIND_CONTRADICTORY: &str = "contradictory";

/// The answer, in the envelope every verified answer shares.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Report {
    pub outcome: String,
    pub question: String,
    /// What is wrong; only with `refuted`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub witness: Option<Witness>,
    pub evidence: Vec<Evidence>,
    pub unsupported: Vec<Unsupported>,
    pub skipped: Vec<Skipped>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Witness {
    pub findings: Vec<Finding>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Finding {
    pub kind: String,
    /// The ID of the rule at fault.
    pub rule: String,
    pub source: String,
    #[serde(skip_serializing_if = "gojson::is_empty")]
    pub line: i64,
    pub reason: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub shadowed_by: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub contradicts: String,
    /// Facts under which both rules of a contradiction fire, by their CEL name.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub facts: BTreeMap<String, FactValue>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(untagged)]
pub enum FactValue {
    Bool(bool),
    Int(i64),
    Uint(u64),
    Double(f64),
    Text(String),
}

/// Loads the rule files as [`load_files`] does and lints their rules together.
pub fn lint_files(fs: &dyn Fs, paths: &[String]) -> Result<Report, RuleError> {
    load_files(fs, paths)?;
    let mut specs = Vec::new();
    for path in paths {
        specs.extend(load_yaml_rule_specs(fs, path)?);
    }
    lint(&specs)
}

/// Lints `specs` against one another.
pub fn lint(specs: &[YamlRuleSpec]) -> Result<Report, RuleError> {
    lint_within(specs, LIMIT)
}

/// [`lint`], giving each question up after `limit` steps.
fn lint_within(specs: &[YamlRuleSpec], limit: usize) -> Result<Report, RuleError> {
    let mut groups: BTreeMap<&str, Group> = BTreeMap::new();
    for spec in specs {
        let diag = |e: String| RuleError::diag(&spec.source, spec.line, &spec.id, e);
        let severity = Severity::parse(&spec.severity).map_err(diag)?;
        let matcher = cel_env::compile(&spec.r#match).map_err(diag)?;
        let group = groups.entry(&spec.for_each).or_insert_with(|| Group::new(&spec.for_each));
        let compiled = compile::compile(matcher.expression(), &group.schema, &mut group.facts);
        group.rules.push(Linted { spec, severity, matcher, compiled, dead: false });
    }
    let mut answer = Answer { limit, ..Answer::default() };
    for group in groups.values_mut() {
        answer.group(group);
    }
    Ok(answer.report(specs))
}

/// The rules with one `for_each`: only these see the same `item`.
struct Group<'a> {
    schema: Schema,
    facts: Vec<Fact>,
    rules: Vec<Linted<'a>>,
}

impl Group<'_> {
    fn new(for_each: &str) -> Self {
        Group { schema: Schema::for_rules(for_each), facts: Vec::new(), rules: Vec::new() }
    }
}

struct Linted<'a> {
    spec: &'a YamlRuleSpec,
    severity: Severity,
    matcher: Match,
    compiled: Compiled,
    dead: bool,
}

impl Linted<'_> {
    fn evidence(&self) -> Evidence {
        let text = format!("{}: match: {}", self.spec.id, one_line(&self.spec.r#match));
        Evidence { source: self.spec.source.clone(), line: self.line(), text }
    }

    fn line(&self) -> i64 {
        i64::try_from(self.spec.line).unwrap_or(0)
    }

    fn finding(&self, kind: &str, reason: String) -> Finding {
        Finding {
            kind: kind.into(),
            rule: self.spec.id.clone(),
            source: self.spec.source.clone(),
            line: self.line(),
            reason,
            ..Finding::default()
        }
    }

    /// The two speak about the same thing with the same words, but not with the same advice.
    fn disagrees(&self, other: &Linted<'_>) -> bool {
        let same = one_line(&self.spec.message) == one_line(&other.spec.message);
        same && (self.severity != other.severity || one_line(&self.spec.fix) != one_line(&other.spec.fix))
    }
}

#[derive(Default)]
struct Answer {
    limit: usize,
    unknown: bool,
    findings: Vec<Finding>,
    evidence: Vec<Evidence>,
    unsupported: Vec<Unsupported>,
}

impl Answer {
    fn group(&mut self, group: &mut Group<'_>) {
        for i in 0..group.rules.len() {
            group.rules[i].dead = self.is_dead(group, i);
        }
        let mut shadowed = vec![false; group.rules.len()];
        for late in 0..group.rules.len() {
            for early in 0..late {
                let (a, b) = (&group.rules[early], &group.rules[late]);
                // Findings with different subjects do not repeat or contradict one another.
                if a.dead || b.dead || one_line(&a.spec.subject) != one_line(&b.spec.subject) {
                    continue;
                }
                // The more severe first; the earlier of two equals.
                let (high, low) = if b.severity.order() < a.severity.order() { (late, early) } else { (early, late) };
                self.pair(group, high, low, &mut shadowed);
            }
        }
    }

    fn is_dead(&mut self, group: &Group<'_>, i: usize) -> bool {
        let rule = &group.rules[i];
        if self.ask(group, &[(i, true)], false) != Verdict::Never {
            return false;
        }
        let why = if rule.compiled.errors.is_empty() { String::new() } else { format!(" ({})", rule.compiled.errors.join("; ")) };
        self.report_finding(rule.finding(KIND_DEAD, format!("never fires: no snapshot satisfies its match{why}")), &[rule]);
        true
    }

    fn pair(&mut self, group: &Group<'_>, high: usize, low: usize, shadowed: &mut [bool]) {
        let (h, l) = (&group.rules[high], &group.rules[low]);
        let how = if h.severity == l.severity { "say the same with a different fix" } else { "say the same with different severities" };
        if h.disagrees(l) && self.contradiction(group, high, low, how) {
            return;
        }
        let low_repeats = self.ask(group, &[(low, true), (high, false)], false) == Verdict::Never;
        if h.severity != l.severity {
            if !low_repeats {
                return;
            }
            let same_match = self.ask(group, &[(high, true), (low, false)], false) == Verdict::Never;
            if same_match && self.contradiction(group, high, low, "fire on the same snapshots with different severities") {
                return;
            }
        }
        if low_repeats {
            self.shadow(h, l, &mut shadowed[low]);
        } else if self.ask(group, &[(high, true), (low, false)], false) == Verdict::Never {
            self.shadow(l, h, &mut shadowed[high]);
        }
    }

    /// Reports `rule` as shadowed `by` another, once.
    fn shadow(&mut self, by: &Linted<'_>, rule: &Linted<'_>, done: &mut bool) {
        if std::mem::replace(done, true) {
            return;
        }
        let reason = format!("only fires when {} ({}) fires for the same subject", by.spec.id, by.severity);
        let finding = Finding { shadowed_by: by.spec.id.clone(), ..rule.finding(KIND_SHADOWED, reason) };
        self.report_finding(finding, &[rule, by]);
    }

    /// Reports the two as contradictory if a snapshot makes both fire.
    fn contradiction(&mut self, group: &Group<'_>, high: usize, low: usize, how: &str) -> bool {
        let Verdict::Found(values) = self.ask(group, &[(high, true), (low, true)], true) else { return false };
        let (h, l) = (&group.rules[high], &group.rules[low]);
        let replayed = [h, l].map(|r| witness::fires(&r.matcher, &group.schema, &group.facts, &values));
        if replayed != [Some(true); 2] {
            for rule in [h, l] {
                self.gap(rule, "the facts under which two rules fire together", "the evaluator could not confirm them");
            }
            return false;
        }
        let reason = format!("it and {} {how} ({} and {})", h.spec.id, l.severity, h.severity);
        let facts = values.iter().filter_map(|(n, v)| Some((group.facts[*n].name.clone(), fact_value(v)?))).collect();
        self.report_finding(Finding { contradicts: h.spec.id.clone(), facts, ..l.finding(KIND_CONTRADICTORY, reason) }, &[l, h]);
        true
    }

    /// Whether some snapshot makes the rules fire (`true`) and not fire (`false`) as asked. Notes
    /// what keeps that from having an answer.
    fn ask(&mut self, group: &Group<'_>, goals: &[(usize, bool)], finite: bool) -> Verdict {
        let rules = || goals.iter().map(|(i, _)| &group.rules[*i]);
        let compiled: Vec<_> = goals.iter().map(|(i, fires)| (&group.rules[*i].compiled, *fires)).collect();
        let verdict = search(&compiled, &group.facts, finite, self.limit);
        match &verdict {
            Verdict::Unsupported(None) => {
                for rule in rules() {
                    for gap in &rule.compiled.gaps {
                        self.gap(rule, &gap.construct, &gap.reason);
                    }
                }
                // Never undecided without a word on it: that would read as proved.
                if rules().all(|rule| rule.compiled.gaps.is_empty()) {
                    for rule in rules() {
                        self.gap(rule, "a part of the match", "it is not modelled");
                    }
                }
            }
            Verdict::Unsupported(Some((a, b))) => {
                for rule in rules() {
                    self.gap(
                        rule,
                        &format!("`{a}` with `{b}`"),
                        "one is computed from the other or both from the same input, which is not modelled",
                    );
                }
            }
            Verdict::Unknown => {
                self.unknown = true;
                for rule in rules() {
                    self.gap(rule, "the number of cases", &format!("gave up after {} steps", self.limit));
                }
            }
            Verdict::Found(_) | Verdict::Never => {}
        }
        verdict
    }

    fn gap(&mut self, rule: &Linted<'_>, construct: &str, reason: &str) {
        let u = Unsupported {
            construct: format!("{}: {construct}", rule.spec.id),
            source: rule.spec.source.clone(),
            line: rule.line(),
            reason: reason.into(),
        };
        if !self.unsupported.contains(&u) {
            self.unsupported.push(u);
        }
    }

    fn report_finding(&mut self, finding: Finding, rules: &[&Linted<'_>]) {
        self.findings.push(finding);
        for e in rules.iter().map(|r| r.evidence()) {
            if !self.evidence.contains(&e) {
                self.evidence.push(e);
            }
        }
    }

    /// Everything in the order of the rule files.
    fn report(mut self, specs: &[YamlRuleSpec]) -> Report {
        let at = |source: &str, line: i64| specs.iter().position(|s| s.source == source && i64::try_from(s.line) == Ok(line));
        self.findings.sort_by_key(|f| at(&f.source, f.line));
        self.evidence.sort_by_key(|e| at(&e.source, e.line));
        self.unsupported.sort_by_key(|u| at(&u.source, u.line));
        let outcome = match (self.findings.is_empty(), self.unsupported.is_empty(), self.unknown) {
            (false, ..) => OUTCOME_REFUTED,
            (_, true, _) => OUTCOME_PROVED,
            (_, _, true) => OUTCOME_UNKNOWN,
            _ => OUTCOME_UNSUPPORTED,
        };
        let skip = |what: &str, reason: &str| Skipped { what: what.into(), reason: reason.into() };
        Report {
            outcome: outcome.into(),
            question: QUESTION.into(),
            witness: (!self.findings.is_empty()).then_some(Witness { findings: self.findings }),
            evidence: self.evidence,
            unsupported: self.unsupported,
            skipped: vec![
                skip("the built-in catalog", "its rules are Rust code, not CEL"),
                skip("which values a fact takes in practice", "a text fact is any text and a number any of its type"),
            ],
        }
    }
}

fn fact_value(v: &V) -> Option<FactValue> {
    Some(match v {
        V::Bool(b) => FactValue::Bool(*b),
        V::Int(n) => FactValue::Int(*n),
        V::Uint(n) => FactValue::Uint(*n),
        V::Double(f) => FactValue::Double(*f),
        V::Str(s) => FactValue::Text(s.clone()),
        V::Null | V::Composite => return None,
    })
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}
