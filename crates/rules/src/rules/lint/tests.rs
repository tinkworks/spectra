//! The reference model against the evaluator rules run on, and the lint against both.

use std::collections::BTreeMap;

use tear_pbt::prelude::*;

use super::*;
use crate::rules::data::Data;
use compile::{Bounds, compile};
use model::{Out, eval};
use schema::{Shape, related};
use search::classes;

const COLLECTIONS: [&str; 5] = ["", "apps", "processes", "jvms", "toolchains.jdks"];

/// Comparisons on one fact (with `item`, of a JVM), constants and errors.
const ATOMS: [&str; 62] = [
    "true",
    "false",
    "null == null",
    "host.cpu_cores > 4",
    "host.cpu_cores >= 4u",
    "host.cpu_cores != 8",
    "host.cpu_cores < 4.5",
    "host.cpu_cores + 1 > 9223372036854775807",
    "host.cpu_cores + 9223372036854775800 - 5 > 0",
    "10 - host.cpu_cores < 3",
    "host.cpu_cores + 1u > 2u",
    "host.cpu_cores == '4'",
    "host.cpu_cores < '4'",
    "host.cpu_cores in [1, 2u, 4.0, '8', null]",
    "host.ram_mb >= 8192u",
    "host.ram_mb < 16 * 1024",
    "host.ram_mb - 1u > 5u",
    "host.ram_mb > -1",
    "host.ram_bytes / 2 > 0",
    "host.hostname == 'a'",
    "host.hostname != ''",
    "host.hostname in ['a', 'ab']",
    "host.hostname.startsWith('ab')",
    "host.hostname.startsWith('')",
    "'abc'.startsWith('ab')",
    "host['os_name'] == 'Linux'",
    "host.nope == 1",
    "has(host.nope)",
    "has(host.hostname)",
    "has(host.nope.deeper)",
    "'hostname' in host",
    "host == null",
    "host.cpu_cores",
    "!host.hostname",
    "'k' in sysctls",
    "has(sysctls.k)",
    "sysctls.k == 'v'",
    "sysctls['k'].startsWith('v')",
    "sysctls['other'] != 'v'",
    "size(apps) > 2",
    "apps.size() == 0",
    "size(toolchains.jdks) in [1, 2]",
    "'sdkman' in toolchains.jvm_managers",
    "network.vpn",
    "1 / 0 == 1",
    "3 % 2 == 1",
    "(host.cpu_cores > 4 ? host.cpu_cores : 0) >= 6",
    "(host.hostname == 'a') == true",
    "item.version_major <= 11",
    "item.thread_count > 100",
    "item.gc == null",
    "item.gc != null",
    "has(item.gc)",
    "has(item.gc.fgc)",
    "item.gc.fgc > 10",
    "item.gc.old_gen_used_pct > 90.0",
    "item.gc.old_gen_used_pct <= 90",
    "item.gc.old_gen_used_pct != 0.1 + 0.2",
    "item.history.rising_old_gen",
    "item.history.sample_count < 0",
    "'user.dir' in item.sys_props",
    "item.sys_props['user.dir'] == '/work'",
];

/// A match over [`ATOMS`]: each step is an operator and an atom to apply it to.
fn expression() -> Gen<String> {
    gens::vec(gens::tuple((gens::usize_range(0..=6), gens::usize_range(0..=ATOMS.len() - 1))), 1..=5).map(|steps| {
        steps.into_iter().fold(String::new(), |so_far, (op, atom)| {
            let atom = ATOMS[atom];
            match op {
                _ if so_far.is_empty() => atom.to_string(),
                0 | 1 => format!("({so_far}) && ({atom})"),
                2 => format!("({atom}) && ({so_far})"),
                3 => format!("({so_far}) || ({atom})"),
                4 => format!("!({so_far}) || ({atom})"),
                5 => format!("!({so_far}) && ({atom})"),
                _ => format!("({atom}) ? ({so_far}) : !({so_far})"),
            }
        })
    })
}

fn spec(id: &str, severity: &str, for_each: &str, r#match: &str) -> YamlRuleSpec {
    YamlRuleSpec {
        id: id.into(),
        severity: severity.into(),
        for_each: for_each.into(),
        r#match: r#match.into(),
        message: format!("message of {id}"),
        source: "rules.yml".into(),
        line: id.bytes().map(usize::from).sum(),
        ..YamlRuleSpec::default()
    }
}

/// One of its classes for every fact, or `None` when two of them depend on one another.
fn assign(facts: &[Fact], bounds: &BTreeMap<usize, Bounds>, picks: &[usize]) -> Option<BTreeMap<usize, V>> {
    let clash = facts.iter().enumerate().any(|(i, a)| facts[i + 1..].iter().any(|b| a.name.contains("size(") && related(&a.name, &b.name)));
    let none = Bounds::default();
    let value = |(n, fact): (usize, &Fact)| {
        let all = classes(fact, bounds.get(&n).unwrap_or(&none), false);
        // A list of more elements than that would only be slow to build.
        let usable: Vec<&V> = all.iter().filter(|v| fact.slot != compile::Slot::Size || matches!(v, V::Int(0..=9))).collect();
        (n, usable[picks[n % picks.len()] % usable.len()].clone())
    };
    (!clash).then(|| facts.iter().enumerate().map(value).collect())
}

fn picks() -> Gen<Vec<usize>> {
    gens::vec(gens::usize_range(0..=40), 8..=8)
}

/// What the evaluator makes of `source` on `values`: `None` for an error or a non-bool.
fn evaluator(m: &Match, schema: &Schema, facts: &[Fact], values: &BTreeMap<usize, V>) -> Option<bool> {
    let (vars, item) = witness::build(schema, facts, values).expect("the facts build");
    cel_env::eval_bool(m, &cel_env::Activation::new(&vars), item.as_ref())
}

fn agree(source: &str, for_each: &str, picks: &[usize]) -> Result<&'static str, String> {
    let (schema, mut facts) = (Schema::for_rules(for_each), Vec::new());
    let m = cel_env::compile(source).map_err(|e| format!("{source}: {e}"))?;
    let c = compile(m.expression(), &schema, &mut facts);
    let Some(values) = assign(&facts, &c.bounds, picks) else { return Ok("dependent facts") };
    let all: Vec<Option<V>> = (0..facts.len()).map(|n| values.get(&n).cloned()).collect();
    let model = match eval(&c.ir, &all) {
        Out::Open(on) => return if on.is_none() { Ok("outside the model") } else { Err(format!("{source}: {on:?} has a value")) },
        Out::Val(V::Bool(b)) => Some(b),
        _ => None,
    };
    let real = evaluator(&m, &schema, &facts, &values);
    let named: Vec<_> = values.iter().map(|(n, v)| (&facts[*n].name, v)).collect();
    if model != real {
        return Err(format!("{source}: the model says {model:?}, the evaluator {real:?} on {named:?}"));
    }
    Ok(match real {
        Some(true) => "fires",
        Some(false) => "does not fire",
        None => "an error",
    })
}

#[test]
fn the_model_and_the_evaluator_agree_on_every_atom() {
    for atom in ATOMS {
        for pick in 0..40 {
            let outcome = agree(atom, "jvms", &[pick]).unwrap_or_else(|e| panic!("{e}"));
            assert_ne!(outcome, "outside the model", "{atom}");
        }
    }
}

#[tear_pbt::test]
fn the_model_and_the_evaluator_agree() {
    property((expression(), gens::constant_from(COLLECTIONS), picks()), |cx, (source, for_each, picks)| {
        match agree(&source, for_each, &picks) {
            Ok(outcome) => cx.collect(outcome),
            Err(e) => prop_assert!(false, "{e}"),
        }
    })
    .check();
}

/// Whatever the lint claims of two rules holds for the evaluator on facts of any class, and a
/// rule that can be seen to fire is never called dead.
#[tear_pbt::test]
fn what_the_lint_claims_holds_for_the_evaluator() {
    let severities = || gens::constant_from(["high", "low"]);
    let inputs = (expression(), expression(), severities(), severities(), gens::vec(picks(), 12..=12));
    property(inputs, |cx, (first, second, s1, s2, samples)| {
        let specs = [spec("a", s1, "jvms", &first), spec("b", s2, "jvms", &second)];
        let report = lint(&specs).expect("lints");
        let findings = report.witness.map(|w| w.findings).unwrap_or_default();
        cx.collect(findings.first().map_or("no finding", |f| if f.kind == KIND_DEAD { "dead" } else { "shadowed or contradictory" }));
        let (schema, mut facts) = (Schema::for_rules("jvms"), Vec::new());
        let rules = specs.each_ref().map(|s| cel_env::compile(&s.r#match).expect("compiles"));
        let mut bounds: BTreeMap<usize, Bounds> = BTreeMap::new();
        for m in &rules {
            for (n, b) in compile(m.expression(), &schema, &mut facts).bounds {
                let all = bounds.entry(n).or_default();
                all.ints.extend(b.ints);
                all.doubles.extend(b.doubles);
                all.strings.extend(b.strings);
                all.prefixes.extend(b.prefixes);
            }
        }
        for values in samples.iter().filter_map(|p| assign(&facts, &bounds, p)) {
            let fires = |id: &str| evaluator(&rules[usize::from(id == "b")], &schema, &facts, &values) == Some(true);
            for f in &findings {
                match f.kind.as_str() {
                    KIND_DEAD => prop_assert!(!fires(&f.rule), "{} is not dead: {first} | {second} on {values:?}", f.rule),
                    KIND_SHADOWED => prop_assert!(!fires(&f.rule) || fires(&f.shadowed_by), "{f:?}: {first} | {second} on {values:?}"),
                    _ => {}
                }
            }
        }
    })
    .check();
}

fn kinds(specs: &[YamlRuleSpec]) -> (String, Vec<(String, String)>) {
    let r = lint(specs).expect("lints");
    (r.outcome, r.witness.into_iter().flat_map(|w| w.findings).map(|f| (f.kind, f.rule)).collect())
}

fn outcome(for_each: &str, source: &str) -> (String, bool) {
    let (outcome, found) = kinds(&[spec("r", "low", for_each, source)]);
    (outcome, found.iter().any(|(kind, _)| kind == KIND_DEAD))
}

#[test]
fn dead_rules() {
    for (for_each, source) in [
        ("", "false"),
        ("", "host.cpu_cores > 8 && host.cpu_cores < 8"),
        ("", "host.cpu_cores > 7 && host.cpu_cores < 8"),
        ("", "host.hostname == 'a' && host.hostname == 'b'"),
        ("", "host.hostname.startsWith('ab') && !host.hostname.startsWith('a')"),
        ("", "host.hostname in ['a', 'b'] && host.hostname.startsWith('c')"),
        ("", "host.nope == 1"),
        ("", "item.pid > 0"),
        ("", "network.vpn == true"),
        ("", "size(apps) < 0"),
        ("apps", "size(apps) == 0"),
        ("", "host.cpu_cores == '8'"),
        ("", "host.ram_mb > 17592186044416"),
        ("jvms", "item.gc == null && item.gc.fgc > 1"),
        ("jvms", "item.history.sample_count < 0"),
        // An int divided by a uint is an error in CEL, so this has never fired.
        ("jvms", "item.max_heap_mb / host.ram_mb > 0.6"),
        // Decided whatever the part outside the model gives.
        ("processes", "item.rss_kib > 5 && item.rss_kib < 3 && item.command.matches('x')"),
    ] {
        assert_eq!(outcome(for_each, source), (OUTCOME_REFUTED.to_string(), true), "{source}");
    }
}

#[test]
fn live_rules() {
    for (for_each, source) in [
        ("", "true"),
        ("", "host.cpu_cores > 7 && host.cpu_cores < 9"),
        ("", "host.hostname.startsWith('a') && host.hostname != 'a'"),
        ("", "host.nope == 1 || host.cpu_cores == 3"),
        ("", "size(apps) == 0"),
        ("apps", "item.team_id == '' && 'com.apple.security.app-sandbox' in item.entitlements"),
        ("processes", "item.cpu_pct > 80.0 && item.cpu_pct < 80.5"),
        ("jvms", "item.gc != null && item.gc.old_gen_used_pct > 90.0"),
        ("jvms", "item.gc == null"),
        ("toolchains.jdks", "item.version_major == 17 && !item.is_active_java_home"),
    ] {
        assert_eq!(outcome(for_each, source), (OUTCOME_PROVED.to_string(), false), "{source}");
    }
}

#[test]
fn what_is_outside_the_model_is_named_and_not_guessed() {
    for (for_each, source, construct) in [
        ("", "host.hostname.matches('^a$')", "r: the function matches()"),
        ("", "apps.exists(a, a.team_id == '')", "r: a list macro (all, exists, exists_one, filter, map)"),
        ("", "host.cpu_cores == host.uptime_seconds", "r: comparing two facts"),
        ("", "host.cpu_cores * 2 > 4", "r: arithmetic other than an integer fact + or - a literal"),
        ("", "host.hostname < 'b'", "r: a comparison outside the fragment"),
        ("apps", "item.trackers.dataset_version == '1'", "r: `item.trackers.dataset_version`"),
        ("", "host.ram_mb == 1 && host.ram_bytes == 0", "r: `host.ram_mb` with `host.ram_bytes`"),
        ("", "size(sysctls['k']) < 0", "r: the size of `sysctls[\"k\"]`"),
        ("apps", "size(item.privacy_descriptions['k']) == 0", "r: the size of `item.privacy_descriptions[\"k\"]`"),
        ("processes", "8080 in item.listening_ports", "r: `in` with a left side that is not a string"),
        ("apps", "item.trackers.count == 0 && size(item.trackers.names) > 0", "r: `item.trackers.count` with `size(item.trackers.names)`"),
        (
            "apps",
            "'x' in item.network_endpoints && 'Y' in item.trackers.names",
            "r: `\"x\" in item.network_endpoints` with `\"Y\" in item.trackers.names`",
        ),
    ] {
        let r = lint(&[spec("r", "low", for_each, source)]).expect("lints");
        let constructs: Vec<&str> = r.unsupported.iter().map(|u| u.construct.as_str()).collect();
        assert_eq!((r.outcome.as_str(), constructs), (OUTCOME_UNSUPPORTED, vec![construct]), "{source}");
    }
}

/// Two rules that may repeat one another are not passed as free of each other.
#[test]
fn two_rules_on_related_or_unmodelled_facts_are_not_proved() {
    for (first, second) in [
        ("item.trackers.count >= 4", "size(item.trackers.names) >= 4"),
        ("size(item.privacy_descriptions['k']) == 0", "size(item.privacy_descriptions['k']) == 0"),
    ] {
        let r = lint(&[spec("a", "low", "apps", first), spec("b", "low", "apps", second)]).expect("lints");
        assert_eq!((r.outcome.as_str(), r.unsupported.len()), (OUTCOME_UNSUPPORTED, 2), "{first} | {second}");
    }
}

#[test]
fn facts_about_the_same_input_are_related() {
    let names = ["item.trackers.count", "size(item.trackers.names)", "\"X\" in item.trackers.names"];
    for (i, a) in names.iter().enumerate() {
        for b in names[i + 1..].iter().chain(&["size(item.network_endpoints)", "\"e\" in item.network_endpoints"]) {
            assert!(related(a, b) && related(b, a), "{a} | {b}");
        }
    }
    for (a, b) in [
        ("\"a\" in item.network_endpoints", "\"b\" in item.network_endpoints"),
        ("\"item.trackers.count\" in sysctls", "item.trackers.count"),
        ("size(apps)", "item.trackers.count"),
    ] {
        assert!(!related(a, b) && !related(b, a), "{a} | {b}");
    }
}

#[test]
fn shadowed_rules() {
    let pair = |a: (&str, &str), b: (&str, &str)| kinds(&[spec("a", a.0, "processes", a.1), spec("b", b.0, "processes", b.1)]).1;
    let shadowed = |id: &str| vec![(KIND_SHADOWED.to_string(), id.to_string())];
    let (wide, narrow) = ("item.rss_kib > 10", "item.rss_kib > 20");
    assert_eq!(pair(("high", wide), ("low", narrow)), shadowed("b"));
    assert_eq!(pair(("low", narrow), ("high", wide)), shadowed("a"));
    assert_eq!(pair(("low", wide), ("low", wide)), shadowed("b"), "of two equals the later");
    assert_eq!(pair(("low", narrow), ("low", wide)), shadowed("a"));
    assert_eq!(pair(("low", wide), ("high", narrow)), [], "the narrower one is an escalation");
    assert_eq!(pair(("high", wide), ("low", "item.rss_kib > 5")), []);

    let other_subject = YamlRuleSpec { subject: "{{ .item.pid }}".into(), ..spec("b", "low", "processes", narrow) };
    assert_eq!(kinds(&[spec("a", "high", "processes", wide), other_subject]).1, []);
    assert_eq!(kinds(&[spec("a", "high", "", "true"), spec("b", "low", "processes", narrow)]).1, [], "another for_each");
}

#[test]
fn a_rule_shadowed_twice_is_reported_once() {
    let same = |id| spec(id, "low", "", "host.cpu_cores > 1");
    let want: Vec<_> = ["b", "c"].map(|id| (KIND_SHADOWED.to_string(), id.to_string())).into();
    assert_eq!(kinds(&[same("a"), same("b"), same("c")]).1, want);
}

#[test]
fn contradictory_rules_come_with_facts() {
    let same_words = |mut s: YamlRuleSpec, fix: &str| {
        (s.message, s.fix) = ("heap too large".into(), fix.into());
        s
    };
    let a = same_words(spec("a", "low", "jvms", "item.max_heap_mb > 4096"), "raise it");
    let b = same_words(spec("b", "low", "jvms", "item.max_heap_mb > 2048 && item.gc != null"), "lower it");
    let findings = lint(&[a.clone(), b.clone()]).expect("lints").witness.expect("refuted").findings;
    assert_eq!(findings.len(), 1);
    assert_eq!((findings[0].kind.as_str(), findings[0].contradicts.as_str()), (KIND_CONTRADICTORY, "a"));
    let facts = [("item.gc != null".to_string(), FactValue::Bool(true)), ("item.max_heap_mb".to_string(), FactValue::Int(4097))];
    assert_eq!(findings[0].facts, BTreeMap::from(facts));

    assert_eq!(kinds(&[a.clone(), same_words(b, "raise it")]).1, [], "the same advice");
    let never_together = same_words(spec("b", "low", "jvms", "item.max_heap_mb < 10"), "raise it");
    assert_eq!(kinds(&[a, never_together]).1, []);
    let same_match = [spec("a", "high", "", "host.cpu_cores > 1"), spec("b", "info", "", "host.cpu_cores >= 2")];
    assert_eq!(kinds(&same_match).1, [(KIND_CONTRADICTORY.to_string(), "b".to_string())]);
}

#[test]
fn a_question_with_too_many_cases_is_unknown() {
    let r = lint_within(&[spec("r", "low", "", "host.cpu_cores > 1 && host.hostname == 'a'")], 2).expect("lints");
    assert_eq!(r.outcome, OUTCOME_UNKNOWN);
    assert_eq!(r.unsupported[0].reason, "gave up after 2 steps");
}

#[test]
fn a_match_that_does_not_compile_is_an_error() {
    assert!(lint(&[spec("r", "low", "", "host.")]).is_err());
}

/// Every fact the projection has is one the lint knows the type of, but for the tracker list's
/// version.
#[test]
fn the_schema_covers_the_projection() {
    fn unknown(path: &str, shape: &Shape, out: &mut Vec<String>) {
        match shape {
            Shape::Unmodelled => out.push(path.to_string()),
            Shape::Nullable(inner) => unknown(path, inner, out),
            Shape::Record(fields) => fields.iter().for_each(|(k, s)| unknown(&format!("{path}.{k}"), s, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    for for_each in COLLECTIONS {
        let schema = Schema::for_rules(for_each);
        assert_eq!(schema.item.is_some(), !for_each.is_empty(), "{for_each}");
        schema.vars.iter().chain(schema.item.as_ref().map(|s| (&schema.for_each, s))).for_each(|(k, s)| unknown(k, s, &mut out));
    }
    assert_eq!(out, ["apps.trackers.dataset_version"]);
    let Some(Shape::Record(jvm)) = Schema::for_rules("jvms").item else { panic!("a JVM is a record") };
    assert!(matches!((&jvm["gc"], &jvm["classes"]), (Shape::Nullable(_), Shape::Nullable(_))));
}

/// The heap example of docs/design/recommendations-engine.md fires.
#[test]
fn the_documented_heap_rule_fires() {
    let m = cel_env::compile("double(item.max_heap_mb) / double(host.ram_mb) > 0.6").expect("compiles");
    let (schema, mut facts) = (Schema::for_rules("jvms"), Vec::new());
    let reads = cel_env::compile("item.max_heap_mb > 0 && host.ram_mb > 0").expect("compiles");
    compile(reads.expression(), &schema, &mut facts);
    let heap = |mb| BTreeMap::from([(0, V::Int(mb)), (1, V::Uint(8192))]);
    assert_eq!([6000, 4000].map(|mb| witness::fires(&m, &schema, &facts, &heap(mb))), [Some(true), Some(false)]);
}

/// The names in the table of computed facts are facts.
#[test]
fn computed_facts_exist() {
    for (fact, from) in schema::COMPUTED {
        for name in std::iter::once(&fact).chain(from) {
            let source = if name.contains("!=") { (*name).to_string() } else { format!("{name} == null") };
            let (schema, mut facts) = (Schema::for_rules("jvms"), Vec::new());
            let m = cel_env::compile(&source).expect("compiles");
            assert_eq!(compile(m.expression(), &schema, &mut facts).errors, Vec::<String>::new());
            assert!(facts.iter().any(|f| f.name == *name), "{name}");
        }
    }
}

/// The shipped phone rules can all fire: both predicates, on what the phone projection gives them.
#[test]
fn no_shipped_phone_rule_is_dead() {
    let samples = crate::rules::phone::lint_samples();
    assert!(!samples.is_empty());
    for (id, m, items) in samples {
        let host = BTreeMap::from([("platform".to_string(), Data::str("ios"))]);
        let vars = BTreeMap::from([("host".to_string(), Data::Map(host, "interface {}"))]);
        let (schema, mut facts) = (Schema::new("", vars, &items), Vec::new());
        let c = compile(m.expression(), &schema, &mut facts);
        assert_eq!(c.errors, Vec::<String>::new(), "{id}");
        let Verdict::Found(values) = search(&[(&c, true)], &facts, true, LIMIT) else { panic!("{id} never fires") };
        assert_eq!(witness::fires(&m, &schema, &facts, &values), Some(true), "{id}");
    }
}
