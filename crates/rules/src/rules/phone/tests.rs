use spectra_base::fs::{Fs, OsFs};

use super::*;

fn fixture(name: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/phone").join(name);
    OsFs.read_to_string(&path).unwrap_or_else(|e| panic!("{name}: {e}"))
}

fn session(name: &str) -> PhoneSession {
    serde_json::from_str(&fixture(name)).expect("session")
}

fn evaluate(s: &PhoneSession) -> Vec<PhoneFinding> {
    evaluate_phone(s, &builtin_phone_rules().expect("built-in rules"))
}

fn assert_findings(platform: &str) {
    let got = serde_json::to_value(evaluate(&session(&format!("{platform}.json")))).expect("json");
    let want = expected(&format!("{platform}.findings.json"));
    assert_eq!(got, want, "{}", serde_json::to_string_pretty(&got).expect("json"));
}

/// The shipped tracker list's version stands as `DATASET_VERSION` in the expected findings, so a
/// refresh of the list does not change them.
fn expected(name: &str) -> serde_json::Value {
    let text = fixture(name).replace("DATASET_VERSION", Dataset::embedded().version());
    serde_json::from_str(&text).expect("findings")
}

/// (subject, hosts of the linked flows) of `rule`'s findings.
fn fired(s: &PhoneSession, rule: &str) -> Vec<(String, Vec<Option<String>>)> {
    evaluate(s)
        .into_iter()
        .filter(|f| f.finding.rule_id == rule)
        .map(|f| (f.finding.subject, f.flows.into_iter().map(|r| r.host).collect()))
        .collect()
}

fn flow(host: &str) -> PhoneFlow {
    PhoneFlow { display_name: Some(host.into()), app_uid: Some(7), ..PhoneFlow::default() }
}

fn one_app(flows: Vec<PhoneFlow>) -> PhoneSession {
    let app = PhoneApp { uid: 7, app_id: "com.example.app".into(), ..PhoneApp::default() };
    PhoneSession { platform: PhonePlatform::Android, apps: vec![app], flows, previous_hosts: BTreeMap::new() }
}

#[test]
fn android_fixture() {
    assert_findings("android");
}

#[test]
fn ios_fixture() {
    assert_findings("ios");
}

#[test]
fn background_traffic_needs_a_mebibyte_of_flows_known_to_be_background() {
    let with = |bytes_sent, background| {
        let mut s = one_app(vec![flow("a.example"), flow("b.example")]);
        for f in &mut s.flows {
            (f.bytes_sent, f.background) = (bytes_sent, background);
        }
        fired(&s, "phone-background-traffic").len()
    };
    assert_eq!(with(524_288, Some(true)), 1);
    assert_eq!(with(524_287, Some(true)), 0);
    assert_eq!(with(u64::MAX, Some(true)), 1);
    assert_eq!(with(524_288, Some(false)), 0);
    assert_eq!(with(524_288, None), 0);
}

#[test]
fn unexpected_destinations_need_a_policy_that_names_hosts() {
    let hosts = ["example.com", "api.example.com", "notexample.com", "EXAMPLE.org.", "sub.example.org", "api.mixpanel.com"];
    let mut s = one_app(hosts.iter().map(|h| flow(h)).collect());
    assert!(fired(&s, "phone-unexpected-destination").is_empty());
    s.apps[0].declared_hosts = vec![
        PhoneDeclaredHost { host: "Example.com".into(), include_subdomains: true },
        PhoneDeclaredHost { host: "example.org".into(), include_subdomains: false },
    ];
    // The tracker is phone-app-trackers' to report.
    let want = vec![Some("notexample.com".to_string()), Some("sub.example.org".to_string())];
    assert_eq!(fired(&s, "phone-unexpected-destination"), [("com.example.app".to_string(), want)]);
}

#[test]
fn new_domains_need_the_app_in_the_last_session() {
    let mut s = one_app(vec![flow("a.example"), flow("B.example.")]);
    assert!(fired(&s, "phone-new-domains").is_empty(), "no last session");
    s.previous_hosts = BTreeMap::from([("com.example.other".to_string(), BTreeSet::new())]);
    assert!(fired(&s, "phone-new-domains").is_empty(), "the app was not in the last session");
    s.previous_hosts = one_app(vec![flow("A.example")]).hosts_by_app();
    assert_eq!(fired(&s, "phone-new-domains"), [("com.example.app".to_string(), vec![Some("b.example".to_string())])]);
    s.previous_hosts = s.hosts_by_app();
    assert!(fired(&s, "phone-new-domains").is_empty(), "nothing new");
}

#[test]
fn an_app_known_only_by_address_last_session_has_no_new_domains() {
    let mut s = one_app(vec![flow("a.example")]);
    let mut last = one_app(vec![PhoneFlow { display_name: None, ..flow("") }]);
    assert!(last.hosts_by_app().is_empty());
    s.previous_hosts = last.hosts_by_app();
    assert!(fired(&s, "phone-new-domains").is_empty());
    last.flows.push(flow("b.example"));
    s.previous_hosts = last.hosts_by_app();
    assert_eq!(fired(&s, "phone-new-domains").len(), 1);
}

#[test]
fn an_encrypted_client_hello_flow_is_judged_by_its_dns_name_only() {
    let ech = |host: &str, dns: Option<&str>| PhoneFlow { ech: true, dns_name: dns.map(Into::into), ..flow(host) };
    let hosts = |s: &PhoneSession| ["phone-new-domains", "phone-unexpected-destination"].map(|rule| fired(s, rule));
    let mut s = one_app(vec![ech("public.example", None)]);
    s.apps[0].declared_hosts = vec![PhoneDeclaredHost { host: "example.com".into(), include_subdomains: true }];
    s.previous_hosts = one_app(vec![flow("example.com")]).hosts_by_app();
    assert_eq!(hosts(&s), [vec![], vec![]], "the public name is not the host");
    assert!(s.hosts_by_app().is_empty(), "nor is it a baseline");

    s.flows = vec![ech("real.example", Some("real.example"))];
    let want = vec![("com.example.app".to_string(), vec![Some("real.example".to_string())])];
    assert_eq!(hosts(&s), [want.clone(), want]);
}

#[test]
fn an_app_without_metadata_is_named_by_id_then_uid() {
    let mut s = one_app(vec![flow("api.mixpanel.com")]);
    s.apps.clear();
    let subject = |s: &PhoneSession| fired(s, "phone-app-trackers").remove(0).0;
    assert_eq!(subject(&s), "uid:7");
    s.flows[0].app_id = Some("com.example.app".into());
    assert_eq!(subject(&s), "com.example.app");
}

#[test]
fn a_long_host_list_is_cut_in_the_message_but_not_in_the_flows() {
    let mut s = one_app((0..8).map(|i| flow(&format!("h{i}.example"))).collect());
    s.previous_hosts = BTreeMap::from([("com.example.app".to_string(), BTreeSet::new())]);
    let found = evaluate(&s);
    assert_eq!(found.len(), 1);
    assert!(found[0].finding.message.ends_with("h3.example, h4.example and 3 more."), "{}", found[0].finding.message);
    assert_eq!(found[0].flows.len(), 8);
}

#[test]
fn rule_file_errors_name_the_rule() {
    let rule = |edit: &str| format!("- {{id: x, severity: low, where: 'true', match: 'true', subject: s, message: m, fix: f{edit}}}\n");
    assert_eq!(parse_rules(&rule(""), "r.yaml").expect("rule").len(), 1);
    let err = |text: &str| parse_rules(text, "r.yaml").expect_err("refused").to_string();
    assert_eq!(err(&rule(", tags: t")), "r.yaml:1: unknown rule field \"tags\"");
    assert_eq!(err(&format!("{}{}", rule(""), rule(""))), "r.yaml:2: x: duplicate rule ID");
    assert_eq!(err("- {id: x, severity: low}\n"), "r.yaml:1: where is required");
    assert!(err(&rule("").replacen("'true'", "'nope'", 1)).starts_with("r.yaml:1: x: where: "));
    assert!(err(&rule("").replace("severity: low", "severity: loud")).contains("invalid severity"));
}
