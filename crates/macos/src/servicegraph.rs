//! `spectra services check`: could every service that is set to start actually start? Three graph
//! questions over the launchd or systemd configuration: ordering cycles, units that nothing
//! starts or that can never start on this host, and socket activation that points at nothing.
//!
//! The answer has the shape of docs/design/verified-answers.md. It is `proved` only when every
//! input it rests on was read and modelled: a construct outside the model that could change the
//! answer is listed in `unsupported`, never guessed at. A finding stands on its own evidence, so
//! `refuted` wins over `unsupported`.

mod conditions;
mod graph;
mod inputs;
mod launchd;
mod systemd;

use serde::{Deserialize, Serialize};
use spectra_base::gojson;
use spectra_base::hostos::Kind;

use crate::startup::Deps;

pub const QUESTION: &str = "services";

pub const OUTCOME_PROVED: &str = "proved";
pub const OUTCOME_REFUTED: &str = "refuted";
pub const OUTCOME_UNSUPPORTED: &str = "unsupported";

/// Units each waiting for the next.
pub const KIND_CYCLE: &str = "cycle";
/// Set to start, but nothing starts it.
pub const KIND_UNREACHABLE: &str = "unreachable";
/// Something starts it, but on this host it cannot start.
pub const KIND_CANNOT_START: &str = "cannot-start";
/// A socket with nothing behind it.
pub const KIND_DANGLING_SOCKET: &str = "dangling-socket";

/// What [`check`] covers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Options {
    /// `system` (also for ""), `user` or `all`.
    pub domain: String,
    /// Also judge the jobs under `/System/Library` (macOS).
    pub include_apple: bool,
}

/// The answer, in the envelope every verified answer shares.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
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

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Witness {
    pub findings: Vec<Finding>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Finding {
    pub kind: String,
    /// `system` or `user`.
    pub domain: String,
    /// The units or job labels involved, the one at fault first.
    pub nodes: Vec<String>,
    /// A cycle's units in order, each waiting for the next; the first is repeated at the end.
    #[serde(skip_serializing_if = "gojson::is_empty")]
    pub path: Vec<String>,
    pub reason: String,
}

/// One line of configuration or tool output a finding rests on.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Evidence {
    /// The file, or the command that printed it.
    pub source: String,
    #[serde(skip_serializing_if = "gojson::is_empty")]
    pub line: i64,
    pub text: String,
}

/// Something the model does not cover that the answer depends on.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Unsupported {
    pub construct: String,
    pub source: String,
    #[serde(skip_serializing_if = "gojson::is_empty")]
    pub line: i64,
    pub reason: String,
}

/// Something deliberately left out of the question.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Skipped {
    pub what: String,
    pub reason: String,
}

/// The parts of a [`Report`] as the backends collect them.
#[derive(Default)]
struct Answer {
    findings: Vec<Finding>,
    evidence: Vec<Evidence>,
    unsupported: Vec<Unsupported>,
    skipped: Vec<Skipped>,
}

impl Answer {
    fn finding(&mut self, finding: Finding, evidence: Vec<Evidence>) {
        self.findings.push(finding);
        for e in evidence {
            if !self.evidence.contains(&e) {
                self.evidence.push(e);
            }
        }
    }

    fn unsupported(&mut self, u: Unsupported) {
        if !self.unsupported.contains(&u) {
            self.unsupported.push(u);
        }
    }

    /// Leaves `count` units or jobs (`noun`) out, saying why; nothing when there are none.
    fn skip(&mut self, count: usize, noun: &str, reason: &str) {
        if count > 0 {
            let plural = if count == 1 { "" } else { "s" };
            self.skipped.push(Skipped { what: format!("{count} {noun}{plural}"), reason: reason.into() });
        }
    }

    fn report(self) -> Report {
        let outcome = if !self.findings.is_empty() {
            OUTCOME_REFUTED
        } else if !self.unsupported.is_empty() {
            OUTCOME_UNSUPPORTED
        } else {
            OUTCOME_PROVED
        };
        Report {
            outcome: outcome.into(),
            question: QUESTION.into(),
            witness: (!self.findings.is_empty()).then_some(Witness { findings: self.findings }),
            evidence: self.evidence,
            unsupported: self.unsupported,
            skipped: self.skipped,
        }
    }
}

/// Checks the services of `opts.domain`: launchd's jobs on macOS, systemd's units on Linux.
pub fn check(deps: &Deps<'_>, opts: &Options) -> Report {
    let domains: &[&str] = match opts.domain.as_str() {
        "user" => &["user"],
        "all" => &["system", "user"],
        _ => &["system"],
    };
    let mut answer = Answer::default();
    for domain in domains {
        if deps.os.resolve() == Kind::Linux {
            systemd::check(deps, domain, &mut answer);
        } else {
            launchd::check(deps, domain, opts.include_apple, &mut answer);
        }
    }
    answer.report()
}

#[cfg(test)]
mod tests;
