//! Rules over a phone's flows: which trackers an app talks to, what it moves in the background,
//! the hosts its network policy does not name, and the hosts it did not contact last session.
//!
//! A phone rule has two CEL predicates. `where` runs on every flow and picks the ones the rule is
//! about; those are grouped by app, and `match` runs on each group. The picked flows are the
//! finding's evidence ([`PhoneFinding::flows`]), so a finding links exactly the flows it counted.
//!
//! What the collector does not know never fires a rule: a flow without a background state, an app
//! without declared hosts, an app the last session did not see or knew only by address, a flow
//! whose real host Encrypted Client Hello hides.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Serialize};
use spectra_intel::Dataset;

use super::cel_env::{self, Activation, Match};
use super::data::Data;
use super::intel::tracker_facts;
use super::template::{Template, data_with_item};
use super::types::{Finding, RuleError, Severity};
use super::yaml::{render, top_level_list};
use super::yamlnode::{self, Node, duplicate_keys, unmarshal_errors};

const BUILTIN_YAML: &str = include_str!("phone/rules.yaml");
const BUILTIN_SOURCE: &str = "phone/rules.yaml";
/// Names a message lists before it says how many more there are.
const MAX_LISTED: usize = 5;
/// The app key of flows nobody attributed.
const UNATTRIBUTED: &str = "unattributed";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PhonePlatform {
    Android,
    Ios,
}

impl PhonePlatform {
    fn as_str(self) -> &'static str {
        match self {
            PhonePlatform::Android => "android",
            PhonePlatform::Ios => "ios",
        }
    }
}

/// One capture session of one phone.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct PhoneSession {
    pub platform: PhonePlatform,
    #[serde(default)]
    pub apps: Vec<PhoneApp>,
    #[serde(default)]
    pub flows: Vec<PhoneFlow>,
    /// The last session's [`PhoneSession::hosts_by_app`]; empty when there was none.
    #[serde(default)]
    pub previous_hosts: BTreeMap<String, BTreeSet<String>>,
}

/// What the phone says about an app. The fields read the JSON of mobile-core's `AppMetadata`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct PhoneApp {
    pub uid: u32,
    /// Android package name or iOS bundle id.
    pub app_id: String,
    pub label: String,
    /// The hosts the app's network policy names (Android network security config, iOS App
    /// Transport Security). Empty: it names none, so no host is unexpected.
    pub declared_hosts: Vec<PhoneDeclaredHost>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct PhoneDeclaredHost {
    pub host: String,
    pub include_subdomains: bool,
}

/// One flow. The fields read the JSON of mobile-core's `FlowRecord`, which has no `background`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct PhoneFlow {
    pub protocol: u8,
    pub initiator_addr: String,
    pub initiator_port: u16,
    pub responder_addr: String,
    pub responder_port: u16,
    pub bytes_sent: u64,
    pub bytes_received: u64,
    pub first_seen_micros: u64,
    pub last_seen_micros: u64,
    /// The responder's hostname, when DNS or TLS gave one.
    pub display_name: Option<String>,
    /// The name DNS answered for the responder's address, if seen.
    pub dns_name: Option<String>,
    /// The connection used Encrypted Client Hello: without a DNS name, `display_name` is the
    /// provider's public name, not the host the app contacted.
    pub ech: bool,
    pub app_uid: Option<u32>,
    pub app_id: Option<String>,
    /// Whether the app was in the background; `None` when the collector cannot tell.
    pub background: Option<bool>,
}

/// Names one flow of the session: its 5-tuple and when it started.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PhoneFlowRef {
    pub protocol: u8,
    pub initiator_addr: String,
    pub initiator_port: u16,
    pub responder_addr: String,
    pub responder_port: u16,
    pub first_seen_micros: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
}

/// A finding and the flows behind it, oldest first.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PhoneFinding {
    #[serde(flatten)]
    pub finding: Finding,
    pub flows: Vec<PhoneFlowRef>,
}

impl PhoneSession {
    /// The hosts each app contacted, by app key (its id, else `uid:<n>`): the next session's
    /// [`PhoneSession::previous_hosts`]. An app none of whose hosts are known is left out, or
    /// every host it contacts next would look new.
    pub fn hosts_by_app(&self) -> BTreeMap<String, BTreeSet<String>> {
        let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for f in &self.flows {
            if let Some(host) = contacted_host(f) {
                out.entry(self.app_key(f)).or_default().insert(host);
            }
        }
        out
    }

    fn app(&self, flow: &PhoneFlow) -> Option<&PhoneApp> {
        self.apps.iter().find(|a| Some(a.uid) == flow.app_uid)
    }

    fn app_key(&self, flow: &PhoneFlow) -> String {
        let id = self.app(flow).map(|a| a.app_id.as_str()).or(flow.app_id.as_deref()).filter(|id| !id.is_empty());
        match (id, flow.app_uid) {
            (Some(id), _) => id.to_string(),
            (None, Some(uid)) => format!("uid:{uid}"),
            (None, None) => UNATTRIBUTED.to_string(),
        }
    }

    /// The app as a message names it.
    fn app_name(&self, flow: &PhoneFlow) -> String {
        match self.app(flow).map(|a| a.label.as_str()).filter(|l| !l.is_empty()) {
            Some(label) => label.to_string(),
            None => match self.app_key(flow) {
                key if key == UNATTRIBUTED => "Unattributed traffic".to_string(),
                key => key,
            },
        }
    }

    /// The app's policy names hosts, and none of them covers `host`.
    fn undeclared(&self, flow: &PhoneFlow, host: Option<&str>) -> bool {
        let declared = self.app(flow).map(|a| a.declared_hosts.as_slice()).unwrap_or_default();
        host.is_some_and(|h| !declared.is_empty() && !declared.iter().any(|d| covers(d, h)))
    }
}

/// The flow's hostname to show, lowercased and without a trailing dot.
fn host_of(flow: &PhoneFlow) -> Option<String> {
    flow.display_name.as_deref().map(normalize_host).filter(|h| !h.is_empty())
}

/// The host the app contacted, when it is known: [`host_of`], unless that is only the public name
/// of an Encrypted Client Hello provider.
fn contacted_host(flow: &PhoneFlow) -> Option<String> {
    let hidden = flow.ech && flow.dns_name.as_deref().is_none_or(|n| normalize_host(n).is_empty());
    if hidden { None } else { host_of(flow) }
}

fn normalize_host(host: &str) -> String {
    host.trim().trim_end_matches('.').to_ascii_lowercase()
}

fn covers(declared: &PhoneDeclaredHost, host: &str) -> bool {
    let d = normalize_host(&declared.host);
    match host.strip_suffix(d.as_str()) {
        Some("") => true,
        Some(sub) => declared.include_subdomains && sub.ends_with('.'),
        None => false,
    }
}

/// A compiled phone rule.
#[derive(Debug)]
pub struct PhoneRule {
    pub id: String,
    pub severity: Severity,
    filter: Match,
    matcher: Match,
    subject: Template,
    message: Template,
    fix: Template,
}

/// The rules shipped in `phone/rules.yaml`.
pub fn builtin_phone_rules() -> Result<Vec<PhoneRule>, RuleError> {
    parse_rules(BUILTIN_YAML, BUILTIN_SOURCE)
}

fn parse_rules(text: &str, source: &str) -> Result<Vec<PhoneRule>, RuleError> {
    let root = yamlnode::parse(text).map_err(|e| RuleError::other(format!("{source}: parse YAML: {e}")))?;
    let Some(root) = root else { return Ok(Vec::new()) };
    let list = top_level_list(&root, "rules", "rule").map_err(|e| RuleError::diag(source, root.line, "", e))?;
    let mut rules: Vec<PhoneRule> = Vec::new();
    for node in list {
        let fields = decode_fields(node).map_err(|e| RuleError::diag(source, node.line, "", e))?;
        let id = fields.get("id").map_or("", String::as_str);
        let rule = compile_rule(id, &fields).map_err(|e| RuleError::diag(source, node.line, id, e))?;
        if rules.iter().any(|r| r.id == rule.id) {
            return Err(RuleError::diag(source, node.line, id, "duplicate rule ID"));
        }
        rules.push(rule);
    }
    Ok(rules)
}

const FIELDS: [&str; 7] = ["id", "severity", "where", "match", "subject", "message", "fix"];

/// The rule's fields: all of [`FIELDS`], each once and not blank, and no other.
fn decode_fields(node: &Node) -> Result<BTreeMap<String, String>, String> {
    if !node.is_map() {
        return Err("rule must be a mapping".into());
    }
    let mut errs = duplicate_keys(node);
    let mut fields = BTreeMap::new();
    for (k, v) in node.pairs() {
        let key = k.scalar().unwrap_or("");
        if !FIELDS.contains(&key) {
            return Err(format!("unknown rule field {}", super::gofmt::quote(key)));
        }
        fields.insert(key.to_string(), v.decode_string(&mut errs));
    }
    if !errs.is_empty() {
        return Err(unmarshal_errors(&errs));
    }
    match FIELDS.iter().find(|f| fields.get(**f).is_none_or(|v| v.trim().is_empty())) {
        Some(missing) => Err(format!("{missing} is required")),
        None => Ok(fields),
    }
}

fn compile_rule(id: &str, fields: &BTreeMap<String, String>) -> Result<PhoneRule, String> {
    let field = |name: &str| fields.get(name).map_or("", String::as_str);
    let predicate = |name: &str| cel_env::compile(field(name)).map_err(|e| format!("{name}: {e}"));
    let template = |name: &str| Template::parse(name, field(name)).map_err(|e| format!("{name} template: {e}"));
    Ok(PhoneRule {
        id: id.to_string(),
        severity: Severity::parse(field("severity"))?,
        filter: predicate("where")?,
        matcher: predicate("match")?,
        subject: template("subject")?,
        message: template("message")?,
        fix: template("fix")?,
    })
}

/// Runs `rules` over `session`: findings sorted by severity (high first), rule ID and app.
pub fn evaluate_phone(session: &PhoneSession, rules: &[PhoneRule]) -> Vec<PhoneFinding> {
    let dataset = Dataset::embedded();
    let vars = BTreeMap::from([("host".to_string(), map([("platform", Data::str(session.platform.as_str()))]))]);
    let act = Activation::new(&vars);
    let mut flows: Vec<&PhoneFlow> = session.flows.iter().collect();
    flows.sort_by_key(|f| f.first_seen_micros);
    let projected = project_flows(session, &flows, dataset);

    let mut out = Vec::new();
    for rule in rules {
        let mut groups: BTreeMap<String, Vec<&PhoneFlow>> = BTreeMap::new();
        for (flow, data) in flows.iter().zip(&projected) {
            if cel_env::eval_bool(&rule.filter, &act, Some(data)) == Some(true) {
                groups.entry(session.app_key(flow)).or_default().push(flow);
            }
        }
        for (key, picked) in groups {
            let group = project_group(session, &key, &picked, dataset);
            if cel_env::eval_bool(&rule.matcher, &act, Some(&group)) != Some(true) {
                continue;
            }
            let data = data_with_item(&vars, Some(&group));
            let finding = Finding {
                rule_id: rule.id.clone(),
                severity: rule.severity,
                message: render(Some(&rule.message), &data),
                fix: render(Some(&rule.fix), &data),
                subject: render(Some(&rule.subject), &data),
            };
            out.push(PhoneFinding { finding, flows: picked.into_iter().map(flow_ref).collect() });
        }
    }
    out.sort_by(|a, b| {
        let key = |f: &PhoneFinding| (f.finding.severity.order(), f.finding.rule_id.clone(), f.finding.subject.clone());
        key(a).cmp(&key(b))
    });
    out
}

fn flow_ref(f: &PhoneFlow) -> PhoneFlowRef {
    PhoneFlowRef {
        protocol: f.protocol,
        initiator_addr: f.initiator_addr.clone(),
        initiator_port: f.initiator_port,
        responder_addr: f.responder_addr.clone(),
        responder_port: f.responder_port,
        first_seen_micros: f.first_seen_micros,
        host: host_of(f),
    }
}

/// `item` in `where`, per flow. Trackers are looked up once per hostname.
fn project_flows(session: &PhoneSession, flows: &[&PhoneFlow], dataset: &Dataset) -> Vec<Data> {
    let mut trackers: HashMap<Option<String>, Data> = HashMap::new();
    let mut project = |f: &PhoneFlow| {
        let host = host_of(f);
        let facts =
            trackers.entry(host.clone()).or_insert_with(|| tracker_facts(dataset, host.as_deref(), std::iter::empty::<&str>())).clone();
        let previous = session.previous_hosts.get(&session.app_key(f));
        let contacted = contacted_host(f);
        let new_host = matches!((previous, &contacted), (Some(seen), Some(h)) if !seen.contains(h));
        map([
            ("protocol", Data::Int(f.protocol.into())),
            ("host", Data::str(host.as_deref().unwrap_or(""))),
            ("address", Data::str(&f.responder_addr)),
            ("port", Data::Int(f.responder_port.into())),
            ("bytes_sent", int(f.bytes_sent)),
            ("bytes_received", int(f.bytes_received)),
            ("background", f.background.map_or(Data::Null, Data::Bool)),
            ("undeclared", Data::Bool(session.undeclared(f, contacted.as_deref()))),
            ("new_host", Data::Bool(new_host)),
            ("trackers", facts),
        ])
    };
    flows.iter().map(|f| project(f)).collect()
}

/// `item` in `match` and the templates: one app's picked flows, added up.
fn project_group(session: &PhoneSession, key: &str, flows: &[&PhoneFlow], dataset: &Dataset) -> Data {
    let sum = |bytes: fn(&PhoneFlow) -> u64| flows.iter().fold(0u64, |n, f| n.saturating_add(bytes(f)));
    let (sent, received) = (sum(|f| f.bytes_sent), sum(|f| f.bytes_received));
    let total = sent.saturating_add(received);
    let hosts: Vec<String> = flows.iter().filter_map(|f| host_of(f)).collect::<BTreeSet<_>>().into_iter().collect();
    let hosts_str = || hosts.iter().map(String::as_str);
    let summary = dataset.summarize(hosts_str(), std::iter::empty());
    let tracker_names: Vec<&str> = summary.trackers.iter().map(|t| t.name.as_str()).collect();
    map([
        ("key", Data::str(key)),
        ("name", Data::str(&flows.first().map(|f| session.app_name(f)).unwrap_or_default())),
        ("flow_count", Data::Int(flows.len() as i64)),
        ("bytes_sent", int(sent)),
        ("bytes_received", int(received)),
        ("bytes", int(total)),
        ("mib", Data::Double(total as f64 / 1_048_576.0)),
        ("hosts", Data::strings(&hosts)),
        ("host_list", Data::str(&listed(&hosts_str().collect::<Vec<_>>()))),
        ("trackers", tracker_facts(dataset, hosts_str(), std::iter::empty::<&str>())),
        ("tracker_list", Data::str(&listed(&tracker_names))),
    ])
}

fn listed(names: &[&str]) -> String {
    let shown = names.iter().take(MAX_LISTED).copied().collect::<Vec<_>>().join(", ");
    match names.len().saturating_sub(MAX_LISTED) {
        0 => shown,
        more => format!("{shown} and {more} more"),
    }
}

fn int(n: u64) -> Data {
    Data::Int64(i64::try_from(n).unwrap_or(i64::MAX))
}

fn map<const N: usize>(entries: [(&str, Data); N]) -> Data {
    Data::Map(entries.into_iter().map(|(k, v)| (k.to_string(), v)).collect(), "interface {}")
}

/// Each predicate of the shipped rules with samples of its `item`, for the lint's tests.
#[cfg(test)]
pub(crate) fn lint_samples() -> Vec<(String, Match, Vec<Data>)> {
    let known = PhoneFlow { background: Some(true), ..PhoneFlow::default() };
    let flows = [known, PhoneFlow::default()];
    let session = PhoneSession { platform: PhonePlatform::Ios, apps: Vec::new(), flows: Vec::new(), previous_hosts: BTreeMap::new() };
    let refs: Vec<&PhoneFlow> = flows.iter().collect();
    let per_flow = project_flows(&session, &refs, Dataset::embedded());
    let group = vec![project_group(&session, UNATTRIBUTED, &refs, Dataset::embedded())];
    let rules = builtin_phone_rules().expect("the shipped rules load");
    let both =
        |r: PhoneRule| [(format!("{}: where", r.id), r.filter, per_flow.clone()), (format!("{}: match", r.id), r.matcher, group.clone())];
    rules.into_iter().flat_map(both).collect()
}

#[cfg(test)]
mod tests;
