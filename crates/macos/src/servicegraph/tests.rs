//! Whole answers over an in-memory filesystem and scripted `systemctl` and `launchctl`.

mod launchd;
mod systemd;

use std::collections::BTreeMap;
use std::sync::Arc;

use spectra_base::clock::FakeClock;
use spectra_base::env::MapEnv;
use spectra_base::hostos::Kind;
use spectra_base::proc::FakeRunner;

use super::*;
use crate::startup::FixedAccounts;
use crate::testfs::MemFs;

/// The answer for `opts` on a host with these files and command outputs.
fn check_on(os: Kind, fs: MemFs, runner: FakeRunner, opts: &Options) -> Report {
    let accounts = FixedAccounts { euid: 501, homes: BTreeMap::from([(501, "/Users/u".to_string())]), ..FixedAccounts::default() };
    let env = MapEnv([("HOME".to_string(), "/Users/u".to_string())].into_iter().collect());
    let clock = FakeClock::new(jiff::Timestamp::UNIX_EPOCH);
    check(&Deps { os, fs: Arc::new(fs), runner: Arc::new(runner), env: &env, clock: &clock, accounts: &accounts }, opts)
}

/// Each finding as `kind: node node`.
fn findings(r: &Report) -> Vec<String> {
    r.witness.iter().flat_map(|w| &w.findings).map(|f| format!("{}: {}", f.kind, f.nodes.join(" "))).collect()
}

fn reason<'r>(r: &'r Report, node: &str) -> &'r str {
    r.witness.iter().flat_map(|w| &w.findings).find(|f| f.nodes[0] == node).map_or("", |f| &f.reason)
}

#[test]
fn a_finding_outranks_what_is_unsupported() {
    let u = Unsupported { construct: "x".into(), ..Unsupported::default() };
    let mut a = Answer::default();
    a.unsupported(u.clone());
    a.unsupported(u);
    assert_eq!(a.unsupported.len(), 1);
    a.finding(Finding::default(), vec![Evidence::default(), Evidence::default()]);
    assert_eq!(a.evidence.len(), 1, "evidence two findings share is listed once");
    assert_eq!(a.report().outcome, OUTCOME_REFUTED);
}
