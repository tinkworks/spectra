use spectra_base::proc::{FakeRunner, match_exact};

use super::*;

// Go: TestParseLaunchctlPrintIgnoresNestedPaths.
#[test]
fn launchctl_print_ignores_nested_paths() {
    let out = "system/com.example.agentd = {\n\tactive count = 1\n\tsockets = {\n\t\t\"Listeners\" = {\n\t\t\tpath = /var/run/evil.sock\n\t\t}\n\t}\n\
               \tpath = /Library/LaunchDaemons/com.example.agentd.plist\n\tstate = running\n\targuments = {\n\t\t/opt/a\n\t\t--flag\n\t}\n\tpid = 42\n}\n";
    let j = parse_launchctl_print(out.as_bytes());
    assert_eq!(j.path, "/Library/LaunchDaemons/com.example.agentd.plist");
    assert_eq!(j.prog(), "/opt/a");
    assert_eq!(j.pid, 42);
    assert_eq!(j.state, "running");
}

// Go: TestDsmemberAdmin.
#[test]
fn dsmember_admin_fails_closed() {
    let fake = FakeRunner::new();
    let out = |s: &str| Output { stdout: s.as_bytes().to_vec(), ..Output::default() };
    fake.on(match_exact(DSMEMBERUTIL, &["checkmembership", "-u", "501", "-G", "admin"]), out("user is a member of the group\n"));
    fake.on(match_exact(DSMEMBERUTIL, &["checkmembership", "-u", "502", "-G", "admin"]), out("user is not a member of the group\n"));
    fake.on(match_exact(DSMEMBERUTIL, &["checkmembership", "-u", "503", "-G", "admin"]), out("maybe\n"));
    fake.on(
        match_exact(DSMEMBERUTIL, &["checkmembership", "-u", "504", "-G", "admin"]),
        Output { exit_code: 64, stderr: b"usage".to_vec(), ..Output::default() },
    );
    let is = dsmember_admin(Arc::new(fake));
    assert_eq!(is(501), Ok(true));
    assert_eq!(is(502), Ok(false));
    assert_eq!(is(503), Err("dsmemberutil: unexpected output \"maybe\"".into()));
    assert_eq!(is(504), Err("dsmemberutil exited 64: usage".into()));
}

// Go: TestDefaultDenylistParses.
#[test]
fn the_default_denylist_parses_and_matches() {
    let d = denylist::parse(DEFAULT_DENYLIST_PLIST.as_bytes(), "x").expect("parse");
    assert!(d.match_label(HELPER_LABEL).is_err());
    assert!(d.match_label("com.crowdstrike.falcon.Agent").is_err());
    assert!(d.match_label("COM.JAMF.management.daemon").is_err());
    assert!(d.match_label("com.example.agentd").is_ok());
    assert!(d.match_team("ABCDE12345").is_ok());
}

// Go: TestRegisterAllMethodAllowlist.
#[test]
fn the_method_allowlist_is_exact() {
    let d = Dispatcher::new();
    crate::methods::register_all_with(
        &d,
        crate::methods::Options { run: Some(Arc::new(|_: &str, _: &[String]| Ok(Vec::new()))), ..Default::default() },
    );
    assert_eq!(
        d.methods(),
        [
            "helper.eslogger.sample",
            "helper.firewall.rules",
            "helper.fs_usage.start",
            "helper.fs_usage.stop",
            "helper.health",
            "helper.launchd.system.disable",
            "helper.launchd.system.enable",
            "helper.launchd.system.prepare",
            "helper.net_capture.start",
            "helper.net_capture.stop",
            "helper.powermetrics.sample",
            "helper.process.tree",
            "helper.systemd.system.disable",
            "helper.systemd.system.enable",
            "helper.systemd.system.prepare",
            "helper.tcc.system.query",
        ]
    );
}

// Go: TestLaunchdMethodsNotExposedElsewhere: the mutation methods (and the systemd ones) are reachable only from the
// local CLI; no MCP or per-user daemon code names them.
#[test]
#[allow(clippy::disallowed_methods)] // reads the workspace's own sources
fn launchd_methods_are_not_exposed_elsewhere() {
    fn walk(dir: &std::path::Path, hits: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, hits);
            } else if p.extension().is_some_and(|x| x == "rs") {
                let s = std::fs::read_to_string(&p).unwrap_or_default();
                let names = ["helper.launchd", "launchd_system_", "METHOD_LAUNCHD", "helper.systemd", "systemd_system_", "METHOD_SYSTEMD"];
                if names.iter().any(|n| s.contains(n)) {
                    hits.push(p.display().to_string());
                }
            }
        }
    }
    let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    assert!(crates.join("daemon/src").is_dir());
    let mut hits = Vec::new();
    for sub in ["daemon", "mcp"] {
        walk(&crates.join(sub), &mut hits);
    }
    assert!(hits.is_empty(), "these reference the helper launchd methods: {hits:?}");
}

#[test]
fn plans_are_the_exact_argv() {
    let p = |action, loaded| plan(action, "com.example.d", "/Library/LaunchDaemons/com.example.d.plist", loaded);
    assert_eq!(
        p("disable", true),
        [["/bin/launchctl", "disable", "system/com.example.d"], ["/bin/launchctl", "bootout", "system/com.example.d"]]
    );
    assert_eq!(p("disable", false), [["/bin/launchctl", "disable", "system/com.example.d"]]);
    assert_eq!(p("enable", true), [["/bin/launchctl", "enable", "system/com.example.d"]]);
    assert_eq!(
        p("enable", false),
        vec![
            vec!["/bin/launchctl", "enable", "system/com.example.d"],
            vec!["/bin/launchctl", "bootstrap", "system", "/Library/LaunchDaemons/com.example.d.plist"]
        ]
    );
}

#[test]
fn labels_are_reverse_dns() {
    for ok in ["com.example.agentd", "a.b", "dev.spectra.helper", "Co-1.x_y"] {
        assert!(valid_label(ok), "{ok}");
        assert_eq!(plist_path_for(ok), Some(format!("/Library/LaunchDaemons/{ok}.plist")));
    }
    for bad in ["", "single", "a..b", ".a.b", "a.b.", "../../etc/x", "a.b/c", "café.app", &format!("{}b", "a.".repeat(100))] {
        assert!(!valid_label(bad), "{bad}");
        assert_eq!(plist_path_for(bad), None);
    }
    assert!(eq_fold("COM.Apple", "com.apple"));
    assert!(eq_fold("\u{17f}x", "SX"));
    assert!(!eq_fold("com.applex", "com.apple"));
    assert!(has_fold_prefix("COM.APPLE.x", "com.apple."));
    assert!(!has_fold_prefix("com", "com.apple"));
}

// Go: FuzzLaunchdParams' seeds: anything decode accepts is a valid label and action, or token.
#[test]
fn accepted_params_are_always_valid() {
    let seeds = [
        r#"{"label":"com.example.agentd","action":"disable"}"#,
        r#"{"token":"abc"}"#,
        "{}",
        "null",
        "[]",
        r#"{"label":1}"#,
        r#"{"token":"a"} x"#,
    ];
    for s in seeds {
        if let Ok((label, action)) = decode_prepare_params(s.as_bytes()) {
            assert!(valid_label(&label) && (action == "disable" || action == "enable"), "accepted {s}");
            assert!(plist_path_for(&label).is_some());
        }
        if let Ok(token) = decode_execute_params(METHOD_LAUNCHD_DISABLE, s.as_bytes()) {
            assert!(!token.is_empty() && token.len() <= 64, "accepted token {token}");
        }
    }
    let trailing = decode_prepare_params(br#"{"label":"com.example.agentd","action":"disable"} {}"#).expect_err("trailing");
    assert_eq!(trailing.message, "helper.launchd.system.prepare invalid params: trailing data after params");
    assert_eq!(trailing.code, Some(CODE_INVALID_PARAMS));
}

/// A moment `wall` and `steady` seconds after a fixed start.
fn at(wall: i64, steady: u64) -> Moment {
    Moment { wall: Timestamp::from_second(1_800_000_000 + wall).expect("time"), steady: Duration::from_secs(steady) }
}

#[test]
fn tokens_bind_to_the_caller_action_and_expiry() {
    let now = at(0, 0);
    let v = checks::Verified { action: "disable".into(), label: "com.example.d".into(), ..checks::Verified::default() };
    let b = v.binding(501, "disable", now);
    assert_eq!((b.expires.wall, b.expires.steady), (at(60, 60).wall, at(60, 60).steady));
    let reason_of = |r: Check<()>| match r {
        Err(Fail::Refused { reason, .. }) => reason,
        other => panic!("{other:?}"),
    };
    assert_eq!(reason_of(token::check_binding(None, 501, "disable", now)), reason::TOKEN_INVALID);
    assert_eq!(reason_of(token::check_binding(Some(&b), 502, "disable", now)), reason::TOKEN_INVALID);
    assert_eq!(reason_of(token::check_binding(Some(&b), 501, "enable", now)), reason::TOKEN_INVALID);
    // Seconds on the wall and the steady clock since prepare: awake, asleep, and set back.
    for t in [at(60, 60), at(60, 0), at(-3600, 60)] {
        assert_eq!(reason_of(token::check_binding(Some(&b), 501, "disable", t)), reason::TOKEN_EXPIRED, "{t:?}");
    }
    for t in [now, at(59, 59), at(59, 0), at(-3600, 59)] {
        assert!(token::check_binding(Some(&b), 501, "disable", t).is_ok(), "{t:?}");
    }
    assert_eq!(token::encode_token(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]), "AQIDBAUGBwgJCgsMDQ4PEA");
    assert_eq!(token_hash_prefix("AQIDBAUGBwgJCgsMDQ4PEA"), "9c6c8a0e");
}

#[test]
fn the_token_store_evicts_a_callers_oldest_at_five() {
    let store = TokenStore::default();
    let t0 = at(0, 0);
    let v = checks::Verified::default();
    for i in 0..5 {
        // The clock runs backwards: the oldest is still the first one stored.
        let now = at(-(i as i64), i);
        store.put(format!("k{i}"), v.binding(501, "disable", now), now);
    }
    store.put("other".into(), v.binding(502, "disable", t0), t0);
    assert_eq!(store.len(), 5);
    assert!(store.take("k0").is_none(), "the oldest was evicted");
    assert!(store.take("k4").is_some());
    assert!(store.take("k4").is_none(), "taken once");
    let later = at(-3600, 120);
    store.put("fresh".into(), v.binding(503, "enable", later), later);
    assert_eq!(store.len(), 1, "expired tokens are dropped, also after the clock was set back");
    let woken = at(-3540, 120);
    store.put("woken".into(), v.binding(504, "enable", woken), woken);
    assert_eq!(store.len(), 1, "a minute asleep expires a token too");
}

/// Set back an hour, a token still expires after 60 seconds; a minute asleep expires it as well.
#[test]
fn a_token_expires_by_whichever_clock_is_first() {
    let case = spectra_contract::cases("helper").into_iter().find(|c| c.name == "launchd-disable").expect("case");
    let input: crate::contract_tests::Input = case.input();
    let start: Timestamp = input.steps[0].now.parse().expect("now");
    let hour = Duration::from_secs(3600);
    // Where the clock is set after prepare, the seconds that then pass, and whether the token is expired.
    let cases = [(start - hour, 59, false), (start - hour, 60, true), (start + Duration::from_secs(60), 0, true)];
    for (set, pass, expired) in cases {
        let w = crate::contract_tests::build(&case, &input);
        w.clock.set(start);
        let p = w.svc.prepare(501, "com.example.agentd", "disable").expect("prepare");
        assert!(!p.refused, "{p:?}");
        w.clock.set(set);
        w.clock.advance(Duration::from_secs(pass));
        let r = w.svc.execute(501, "disable", &p.token).expect("execute");
        assert_eq!(r.reason == reason::TOKEN_EXPIRED, expired, "set to {set}, {pass} s later: {r:?}");
    }
}

#[test]
fn the_sliding_limit_is_per_uid() {
    let l = SlidingLimiter::new(2, Duration::from_secs(60));
    let t = Duration::ZERO;
    assert!(l.allow(1, t) && l.allow(1, t) && !l.allow(1, t));
    assert!(l.allow(2, t));
    assert!(!l.allow(1, Duration::from_millis(59_999)));
    assert!(l.allow(1, Duration::from_secs(60)), "a hit a whole window old has expired");
}

/// Fills each limit and sets the clock forward and back an hour: only elapsed time opens the next
/// window. Nobody is an admin here, so no request gets past that check to a command or a file.
#[test]
fn setting_the_clock_does_not_move_the_limits() {
    type Call<'a> = &'a dyn Fn() -> Option<HandlerError>;
    let start = Timestamp::from_second(1_800_000_000).expect("time");
    let hour = Duration::from_secs(3600);
    let clock = Arc::new(spectra_base::clock::FakeClock::new(start));
    let opts = Options {
        os: Kind::Darwin,
        host: Kind::Darwin,
        runner: Some(Arc::new(FakeRunner::new())),
        clock: Some(Arc::clone(&clock) as Arc<dyn Clock>),
        is_admin: Some(Arc::new(|_| Ok(false))),
        ..Options::default()
    };
    let svc = Service::new(opts, crate::dispatcher::Dispatcher::new().audit_log());
    let prepare = || svc.handle_prepare(501, Some(br#"{"label":"com.example.agentd","action":"disable"}"#)).err();
    let execute = || svc.execute(501, "disable", "nope").err();
    let calls: [(Call, u32, u64); 2] = [(&prepare, 30, 60), (&execute, 10, 600)];
    for (call, max, window) in calls {
        let limited = || call().is_some_and(|e| e.code == Some(CODE_RATE_LIMITED));
        clock.set(start);
        for i in 0..max {
            assert!(call().is_none(), "request {i} of {max}");
        }
        clock.set(start + hour);
        assert!(limited(), "{max}: a step forward does not end the window");
        clock.set(start - hour);
        clock.advance(Duration::from_secs(window - 1));
        assert!(limited(), "{max}: a second is left");
        clock.advance(Duration::from_secs(1));
        assert!(!limited(), "{max}: the next window opens on time after a step back");
    }
}

// Go: TestLaunchdOneChangeInFlight, over the happy-path case's world.
#[test]
fn one_change_in_flight() {
    let case = spectra_contract::cases("helper").into_iter().find(|c| c.name == "launchd-disable").expect("case");
    let input: crate::contract_tests::Input = case.input();
    let w = crate::contract_tests::build(&case, &input);
    w.clock.set(input.steps[0].now.parse().expect("now"));
    let p = w.svc.prepare(501, "com.example.agentd", "disable").expect("prepare");
    assert!(!p.refused, "{p:?}");
    let err = {
        let _held = w.svc.hold_change_lock();
        w.svc.execute(501, "disable", &p.token).expect_err("busy")
    };
    assert_eq!(err.code, Some(CODE_RATE_LIMITED));
    assert_eq!(err.message, "another system daemon change is in progress; try again shortly");
    assert_eq!(w.svc.live_tokens(), 0, "the token is gone whatever the outcome");
}

// Go: TestLaunchdExecuteRerunsChecks' second world: the program made writable after prepare.
#[test]
fn execute_reruns_every_check() {
    let case = spectra_contract::cases("helper").into_iter().find(|c| c.name == "launchd-execute-program-made-writable").expect("case");
    let input: crate::contract_tests::Input = case.input();
    let w = crate::contract_tests::build(&case, &input);
    w.clock.set(input.steps[0].now.parse().expect("now"));
    let p = w.svc.prepare(501, "com.example.agentd", "enable").expect("prepare");
    w.fs.chown("/Applications/Example.app/Contents/Library/LaunchServices/agentd", 501, 20);
    let r = w.svc.execute(501, "enable", &p.token).expect("execute");
    assert_eq!((r.refused, r.reason.as_str(), r.outcome.as_str()), (true, reason::PROGRAM_WRITABLE, outcome::REFUSED));
    assert_eq!(r.commands, Some(Vec::new()));
}

#[test]
fn launchd_is_unsupported_off_darwin() {
    let d = Dispatcher::new();
    let svc =
        register(&d, Options { os: Kind::Linux, host: Kind::Darwin, runner: Some(Arc::new(FakeRunner::new())), ..Options::default() });
    let err = svc.handle_prepare(0, Some(br#"{"label":"com.example.agentd","action":"disable"}"#)).expect_err("unsupported");
    assert_eq!(err.message, "helper.launchd.system: unsupported on host OS (darwin)");
    assert_eq!(err.code, None);
}
