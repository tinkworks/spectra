//! Whether some snapshot makes one rule fire and another not.
//!
//! Every comparison in the model reads one fact, so the literals a fact is compared with split its
//! values into finitely many classes the rules cannot tell apart. Trying one value of each class
//! is trying them all: a search that finds nothing is a proof, and what it finds is a witness.

use std::collections::BTreeMap;

use super::compile::{Bounds, Compiled, Fact};
use super::model::{Ir, Out, V, eval};
use super::schema::{Kind, related};

/// Evaluations before a question is given up as unknown.
pub(crate) const LIMIT: usize = 200_000;

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Verdict {
    /// These facts, by number, do it.
    Found(BTreeMap<usize, V>),
    /// No snapshot does.
    Never,
    /// It depends on something outside the model: a gap of one of the rules, or these two facts
    /// that are computed from one another.
    Unsupported(Option<(String, String)>),
    /// [`LIMIT`] reached.
    Unknown,
}

/// A rule and whether it is to fire.
pub(crate) type Goal<'a> = (&'a Compiled, bool);

/// Looks for facts under which every goal holds. With `finite`, a double is not NaN or infinite:
/// for a witness somebody will read, not for a proof.
pub(crate) fn search(goals: &[Goal<'_>], facts: &[Fact], finite: bool, limit: usize) -> Verdict {
    let mut bounds: BTreeMap<usize, Bounds> = BTreeMap::new();
    for (n, b) in goals.iter().flat_map(|(c, _)| &c.bounds) {
        let all = bounds.entry(*n).or_default();
        all.ints.extend(&b.ints);
        all.doubles.extend(&b.doubles);
        all.strings.extend(b.strings.iter().cloned());
        all.prefixes.extend(b.prefixes.iter().cloned());
    }
    let none = Bounds::default();
    let classes = facts.iter().enumerate().map(|(n, f)| classes(f, bounds.get(&n).unwrap_or(&none), finite)).collect();
    let goals = goals.iter().map(|(c, fires)| (&c.ir, *fires)).collect();
    let mut s = Search { goals, facts, classes, left: limit, gap: false, related: None };
    let mut values = vec![None; facts.len()];
    if s.solve(&mut values) {
        return Verdict::Found(values.into_iter().enumerate().filter_map(|(n, v)| Some((n, v?))).collect());
    }
    match s {
        Search { left: 0, .. } => Verdict::Unknown,
        Search { gap: false, related: None, .. } => Verdict::Never,
        Search { gap: true, .. } => Verdict::Unsupported(None),
        Search { related, .. } => Verdict::Unsupported(related),
    }
}

struct Search<'a> {
    goals: Vec<(&'a Ir, bool)>,
    facts: &'a [Fact],
    classes: Vec<Vec<V>>,
    left: usize,
    /// Some assignment leaves a goal to a part outside the model.
    gap: bool,
    /// Some assignment reaches the goals, but sets these two related facts.
    related: Option<(String, String)>,
}

enum State {
    Holds,
    Fails,
    Open(Option<usize>),
}

impl Search<'_> {
    fn solve(&mut self, values: &mut [Option<V>]) -> bool {
        if self.left == 0 {
            return false;
        }
        self.left -= 1;
        match self.state(values) {
            State::Fails => false,
            State::Open(None) => {
                self.gap = true;
                false
            }
            State::Holds => {
                let pair = self.related_facts(values);
                let real = pair.is_none();
                self.related = self.related.take().or(pair);
                real
            }
            State::Open(Some(n)) => {
                for v in self.classes[n].clone() {
                    values[n] = Some(v);
                    if self.solve(values) {
                        return true;
                    }
                }
                values[n] = None;
                false
            }
        }
    }

    fn state(&self, values: &[Option<V>]) -> State {
        let mut open = None;
        for (ir, fires) in &self.goals {
            match eval(ir, values) {
                Out::Open(on) => open = Some(open.flatten().or(on)),
                out if (out == Out::Val(V::Bool(true))) != *fires => return State::Fails,
                _ => {}
            }
        }
        open.map_or(State::Holds, State::Open)
    }

    fn related_facts(&self, values: &[Option<V>]) -> Option<(String, String)> {
        let set: Vec<&str> = values.iter().zip(self.facts).filter(|(v, _)| v.is_some()).map(|(_, f)| f.name.as_str()).collect();
        let mut pairs = set.iter().enumerate().flat_map(|(i, a)| set[i + 1..].iter().map(move |b| (*a, *b)));
        pairs.find(|(a, b)| related(a, b)).map(|(a, b)| (a.to_string(), b.to_string()))
    }
}

/// One value of every class, the plainest first.
pub(crate) fn classes(fact: &Fact, bounds: &Bounds, finite: bool) -> Vec<V> {
    match fact.kind {
        Kind::Bool => vec![V::Bool(true), V::Bool(false)],
        Kind::Int => integers(fact, bounds).into_iter().filter_map(|n| i64::try_from(n).ok()).map(V::Int).collect(),
        Kind::Uint => integers(fact, bounds).into_iter().filter_map(|n| u64::try_from(n).ok()).map(V::Uint).collect(),
        Kind::Double => doubles(bounds, finite).into_iter().map(V::Double).collect(),
        Kind::Str => strings(bounds).into_iter().map(V::Str).collect(),
    }
}

fn integers(fact: &Fact, bounds: &Bounds) -> Vec<i128> {
    let (min, max) = fact.range;
    let mut out: Vec<i128> = bounds.ints.iter().flat_map(|n| [n - 1, *n, n + 1]).chain([0, min, max]).collect();
    out.retain(|n| (min..=max).contains(n));
    out.sort_by_key(|n| (n.abs(), *n < 0));
    out.dedup();
    out
}

fn doubles(bounds: &Bounds, finite: bool) -> Vec<f64> {
    let b = &bounds.doubles;
    let round = b.iter().flat_map(|f| [*f, f + 1.0, f - 1.0]);
    let next = b.iter().flat_map(|f| [f.next_up(), f.next_down()]);
    let mut out: Vec<f64> = Vec::new();
    for f in round.chain([0.0]).chain(next).chain([f64::MAX, f64::MIN, f64::INFINITY, f64::NEG_INFINITY]) {
        if !(out.contains(&f) || finite && f.is_infinite()) {
            out.push(f);
        }
    }
    if !finite {
        out.push(f64::NAN);
    }
    out
}

/// Every literal, and each prefix (and none) followed by a character no literal has: a string that
/// starts with exactly the prefixes that one does and is no literal.
fn strings(bounds: &Bounds) -> Vec<String> {
    let used = |c: char| bounds.strings.iter().chain(&bounds.prefixes).any(|s| s.contains(c));
    let fresh = ('a'..='z').chain('\u{100}'..).find(|c| !used(*c)).unwrap_or('\u{10ffff}');
    let mut out: Vec<String> = bounds.strings.iter().chain(&bounds.prefixes).cloned().collect();
    out.extend(bounds.prefixes.iter().map(|p| format!("{p}{fresh}")));
    out.push(fresh.to_string());
    out.sort();
    out.dedup();
    out
}
