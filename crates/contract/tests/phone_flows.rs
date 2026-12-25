//! The phone rules read the JSON mobile-core writes for flows and apps: a committed capture goes
//! through the engine, and the finding links the flow the engine reported.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::json;
use spectra_flow::{PcapReader, ip_payload};
use spectra_mobile_core::{AppMetadata, DeclaredHost, Engine, EngineConfig};
use spectra_rules::rules::{PhoneSession, builtin_phone_rules, evaluate_phone};

const TLS_TCP: &[u8] = include_bytes!("../../flow/testdata/tls_tcp_le.pcap");
const UID: u32 = 10_123;

#[test]
fn engine_flows_reach_the_phone_rules() {
    let engine = Engine::new(EngineConfig::default()).expect("engine");
    let reader = PcapReader::new(TLS_TCP).expect("pcap");
    let link = reader.link_type();
    for rec in reader {
        let rec = rec.expect("record");
        assert!(engine.ingest_packet(ip_payload(link, rec.data).expect("ip payload").to_vec(), rec.ts_micros, Some(UID)));
    }
    let declared = |host: &str| DeclaredHost { host: host.into(), include_subdomains: true, cleartext_allowed: false };
    let app = AppMetadata {
        uid: UID,
        app_id: "com.example.app".into(),
        label: "Example".into(),
        declared_hosts: vec![declared("example.org")],
        ..AppMetadata::default()
    };
    engine.set_app_metadata(app.clone());
    let flows = engine.flows();

    let mut session: PhoneSession =
        serde_json::from_value(json!({"platform": "android", "apps": [app], "flows": flows})).expect("mobile-core JSON");
    assert_eq!(session.hosts_by_app(), BTreeMap::from([("com.example.app".to_string(), BTreeSet::from(["www.example.com".to_string()]))]));
    assert_eq!(session.flows[0].bytes_sent, flows[0].bytes_sent);
    session.previous_hosts = BTreeMap::from([("com.example.app".to_string(), BTreeSet::new())]);

    let found = evaluate_phone(&session, &builtin_phone_rules().expect("rules"));
    let ids: Vec<&str> = found.iter().map(|f| f.finding.rule_id.as_str()).collect();
    assert_eq!(ids, ["phone-new-domains", "phone-unexpected-destination"]);
    for f in &found {
        assert_eq!(f.flows.len(), 1);
        let (link, flow) = (&f.flows[0], &flows[0]);
        assert_eq!((&link.initiator_addr, link.initiator_port), (&flow.initiator_addr, flow.initiator_port));
        assert_eq!((&link.responder_addr, link.responder_port), (&flow.responder_addr, flow.responder_port));
        assert_eq!((link.protocol, link.first_seen_micros), (flow.protocol, flow.first_seen_micros));
    }
}
