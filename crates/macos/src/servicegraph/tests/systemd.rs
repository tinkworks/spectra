use spectra_base::proc::{Output, match_prefix};

use super::*;

const SYSTEMCTL: &str = "systemctl";

/// A unit as `systemctl show` prints it: loaded, inactive and not enabled unless `props` says so.
fn unit(id: &str, props: &[(&str, &str)]) -> String {
    let mut all = BTreeMap::from([
        ("Names", id),
        ("LoadState", "loaded"),
        ("ActiveState", "inactive"),
        ("UnitFileState", "static"),
        ("ConditionResult", "no"),
        ("AssertResult", "no"),
    ]);
    all.extend(props.iter().copied());
    let lines: Vec<String> = all.iter().map(|(k, v)| format!("{k}={v}\n")).collect();
    format!("Id={id}\n{}\n", lines.concat())
}

fn service(id: &str, props: &[(&str, &str)]) -> String {
    let file = format!("/u/{id}");
    unit(id, &[&[("FragmentPath", file.as_str())], props].concat())
}

/// A boot target that wants `wants`.
fn boot(wants: &str) -> String {
    unit("multi-user.target", &[("Names", "multi-user.target default.target"), ("Wants", wants), ("ActiveState", "active")])
}

fn answer(fs: MemFs, templates: &[&str], shown: &[String]) -> Report {
    for block in shown {
        if let Some(path) = block.lines().find_map(|l| l.strip_prefix("FragmentPath=")).filter(|p| !fs_has(&fs, p)) {
            fs.file(path, "");
        }
    }
    let runner = FakeRunner::new();
    runner.on_stdout(match_prefix(SYSTEMCTL, &["list-units"]), "[]");
    let rows: Vec<String> = templates.iter().map(|t| format!(r#"{{"unit_file":"{t}"}}"#)).collect();
    runner.on_stdout(match_prefix(SYSTEMCTL, &["list-unit-files"]), format!("[{}]", rows.join(",")));
    runner.on_stdout(match_prefix(SYSTEMCTL, &["show"]), shown.concat());
    check_on(Kind::Linux, fs, runner, &Options::default())
}

fn fs_has(fs: &MemFs, path: &str) -> bool {
    use spectra_base::fs::Fs;
    fs.exists(std::path::Path::new(path))
}

const ENABLED: (&str, &str) = ("UnitFileState", "enabled");

#[test]
fn a_sound_graph_is_proved() {
    let r = answer(
        MemFs::new(),
        &["conn@.service"],
        &[
            boot("web.service web.socket conn.socket gone.service"),
            service("web.service", &[ENABLED, ("Requires", "db.service"), ("After", "db.service")]),
            service("db.service", &[]),
            unit("web.socket", &[ENABLED, ("Accept", "no"), ("Triggers", "web.service")]),
            unit("conn.socket", &[ENABLED, ("Accept", "yes"), ("Triggers", "")]),
            unit("gone.service", &[("LoadState", "not-found")]),
            service("off.service", &[("UnitFileState", "disabled")]),
        ],
    );
    assert_eq!((r.outcome.as_str(), &r.witness, r.evidence.len()), (OUTCOME_PROVED, &None, 0), "{r:?}");
    let skipped: Vec<&str> = r.skipped.iter().map(|s| s.what.as_str()).collect();
    assert_eq!(skipped, ["1 system unit", "1 system unit"], "the disabled unit and the wanted one that is not installed");
}

#[test]
fn a_cycle_needs_one_start_that_pulls_it_all_in() {
    let a = |wants: &'static str| service("a.service", &[("After", "b.service"), ("Wants", wants)]);
    let b = service("b.service", &[("After", "c.service")]);
    let c = service("c.service", &[("After", "a.service")]);
    let r = answer(MemFs::new(), &[], &[boot("a.service b.service c.service"), a(""), b.clone(), c.clone()]);
    assert_eq!(findings(&r), ["cycle: a.service b.service c.service"]);
    let f = &r.witness.as_ref().expect("witness").findings[0];
    assert_eq!(f.path, ["a.service", "b.service", "c.service", "a.service"]);
    assert!(f.reason.starts_with("starting multi-user.target "), "{}", f.reason);
    assert_eq!(r.evidence[0], shown_line("a.service", "After=b.service"));

    let apart = answer(MemFs::new(), &[], &[boot("a.service"), a("b.service"), b.clone(), c.clone()]);
    assert_eq!(apart.outcome, OUTCOME_PROVED, "nothing starts c with the others: {apart:?}");

    let by_hand = answer(MemFs::new(), &[], &[boot(""), a("b.service c.service"), b, c]);
    assert!(reason(&by_hand, "a.service").starts_with("starting a.service "), "{by_hand:?}");
}

fn shown_line(unit: &str, text: &str) -> Evidence {
    Evidence { source: format!("systemctl show {unit}"), line: 0, text: text.into() }
}

#[test]
fn requirements_decide_which_failures_spread() {
    let fs = MemFs::new();
    fs.file("/u/cond.service", "[Unit]\nConditionPathExists=/none\n").file("/u/assert.service", "[Unit]\nAssertPathExists=/none\n");
    let dep = |id: &str, key: &str, on: &str, after: bool| service(id, &[ENABLED, (key, on), ("After", if after { on } else { "" })]);
    let r = answer(
        fs,
        &[],
        &[
            boot("a.service b.service c.service d.service e.service f.service h.service cond.service"),
            service("cond.service", &[]),
            service("assert.service", &[]),
            unit("masked.service", &[("LoadState", "masked")]),
            dep("a.service", "Requires", "cond.service", true),
            dep("b.service", "BindsTo", "cond.service", true),
            dep("c.service", "Requisite", "cond.service", false),
            dep("d.service", "Requires", "assert.service", true),
            dep("e.service", "Requires", "masked.service", false),
            dep("f.service", "Requires", "e.service", false),
            dep("h.service", "Wants", "masked.service", true),
        ],
    );
    // As a real systemd 255 answers `systemctl start` for each: a starts, though its requirement
    // is skipped, and h only wants what is masked.
    let want: Vec<String> = ["assert", "b", "c", "d", "e", "f"].iter().map(|u| format!("cannot-start: {u}.service")).collect();
    assert_eq!(findings(&r), want);
    assert_eq!(
        reason(&r, "f.service"),
        "Requires=e.service, which cannot start: Requires=masked.service, which cannot start: systemd cannot load it (LoadState=masked)"
    );
    assert!(r.evidence.contains(&Evidence { source: "/u/cond.service".into(), line: 2, text: "ConditionPathExists=/none".into() }));
    assert!(r.skipped.iter().any(|s| s.reason.contains("skipped by their own condition")), "cond.service is not enabled: {r:?}");
}

#[test]
fn an_enabled_unit_with_a_false_condition_cannot_start() {
    let fs = MemFs::new();
    fs.file("/u/a.service", "[Unit]\nConditionPathExists=/none\n");
    fs.file("/u/ran.service", "[Unit]\nConditionPathExists=/none\nConditionVirtualization=vm\n");
    let ran = [ENABLED, ("ConditionResult", "yes"), ("AssertResult", "yes")];
    let r = answer(fs, &[], &[boot("a.service ran.service"), service("a.service", &[ENABLED]), service("ran.service", &ran)]);
    assert_eq!(findings(&r), ["cannot-start: a.service"], "ran.service has met its conditions on this host");
    assert_eq!(reason(&r, "a.service"), "ConditionPathExists=/none is false on this host");
}

#[test]
fn a_condition_outside_the_model_is_never_guessed() {
    let files = || {
        let fs = MemFs::new();
        fs.file("/u/a.service", "[Unit]\nConditionVirtualization=vm\n");
        fs
    };
    let r = answer(files(), &[], &[boot("a.service"), service("a.service", &[ENABLED])]);
    assert_eq!((r.outcome.as_str(), r.unsupported.len()), (OUTCOME_UNSUPPORTED, 1));
    assert_eq!((r.unsupported[0].construct.as_str(), r.unsupported[0].line), ("ConditionVirtualization=vm", 2));

    let bound = [ENABLED, ("BindsTo", "a.service"), ("After", "a.service")];
    let r = answer(files(), &[], &[boot("b.service"), service("a.service", &[]), service("b.service", &bound)]);
    assert_eq!(r.outcome, OUTCOME_UNSUPPORTED, "b depends on a's condition");

    let r = answer(files(), &[], &[boot(""), service("a.service", &[("UnitFileState", "disabled")])]);
    assert_eq!(r.outcome, OUTCOME_PROVED, "nothing starts a");
}

#[test]
fn an_enabled_unit_nothing_starts_is_unreachable() {
    let fs = MemFs::new();
    fs.file("/u/lost.service", "[Unit]\n[Install]\nWantedBy=network-online.target\n");
    fs.file("/u/usb.service", "[Install]\nWantedBy=dev-usb.device\n");
    fs.file("/usr/share/dbus-1/system-services/x.service", "[D-BUS Service]\nName=x\nSystemdService=dbus-x.service\n");
    let r = answer(
        fs,
        &[],
        &[
            boot("t.timer"),
            unit("t.timer", &[ENABLED, ("Triggers", "ticked.service")]),
            unit("network-online.target", &[("Wants", "lost.service")]),
            unit("sleep.target", &[("Wants", "sleepy.service")]),
            service("lost.service", &[ENABLED]),
            service("ticked.service", &[ENABLED]),
            service("sleepy.service", &[ENABLED]),
            service("usb.service", &[ENABLED]),
            service("bus.service", &[ENABLED, ("Names", "bus.service dbus-x.service")]),
        ],
    );
    assert_eq!(findings(&r), ["unreachable: lost.service"], "{r:?}");
    assert_eq!(
        reason(&r, "lost.service"),
        "enabled, but pulled in only by network-online.target, which neither the boot target nor an activation starts"
    );
    assert_eq!(r.evidence[1], shown_line("network-online.target", "Wants=lost.service"));
}

/// An `Exec...=` record as `systemctl show` prints it.
fn command(program: &str, ignore: &str) -> String {
    format!("{{ path={program} ; argv[]={program} --token=secret ; ignore_errors={ignore} ; pid=0 ; code=(null) ; status=0/0 }}")
}

#[test]
fn a_missing_program_cannot_start() {
    let host = || {
        let fs = MemFs::new();
        fs.file("/bin/ok", "x");
        fs
    };
    let one = |props: &[(&str, &str)]| {
        answer(host(), &[], &[boot("a.service"), service("a.service", &[&[ENABLED, ("Type", "simple")], props].concat())])
    };
    let (ok, gone, ignored) = (command("/bin/ok", "no"), command("/opt/gone", "no"), command("/opt/gone", "yes"));
    assert_eq!(one(&[("ExecStart", &ok), ("ExecStartPre", &ignored)]).outcome, OUTCOME_PROVED);
    for key in ["ExecStart", "ExecStartPre", "ExecStartPost", "ExecCondition"] {
        let r = one(&[("ActiveState", "active"), (key, &gone)]);
        assert_eq!(findings(&r), ["cannot-start: a.service"], "{key}");
        assert_eq!(reason(&r, "a.service"), format!("{key}=/opt/gone: the program does not exist"));
        assert_eq!(r.evidence, [shown_line("a.service", &format!("{key}=/opt/gone"))], "arguments are not shown");
    }

    assert_eq!(one(&[("ExecStart", &command("ok", "no"))]).outcome, OUTCOME_PROVED, "/bin is searched");
    for outside in [
        &[("ExecStart", command("nosuch", "no"))][..],
        &[("ExecStart", command("ok", "no")), ("ExecSearchPath", "/opt".to_string())],
        &[("ExecStart", ok), ("RootDirectory", "/srv".to_string())],
        &[("ExecStart", gone), ("BindPaths", "/usr:/opt:rbind".to_string())],
    ] {
        let props: Vec<(&str, &str)> = outside.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let r = one(&props);
        assert_eq!((r.outcome.as_str(), r.unsupported.len()), (OUTCOME_UNSUPPORTED, 1), "{outside:?}: {r:?}");
    }
}

#[test]
fn a_missing_program_waits_for_the_condition_of_a_unit_nobody_enabled() {
    let run = |state: &str| {
        let fs = MemFs::new();
        fs.file("/u/a.service", "[Unit]\nConditionFileNotEmpty=/lib/modules/%v/modules.devname\n");
        let props = [("UnitFileState", state), ("Type", "oneshot"), ("ExecStart", &*command("/opt/gone", "no"))];
        answer(fs, &[], &[boot("a.service"), service("a.service", &props)])
    };
    let r = run("static");
    assert_eq!((r.outcome.as_str(), r.unsupported.len()), (OUTCOME_UNSUPPORTED, 1), "{r:?}");
    assert_eq!(r.unsupported[0].construct, "ConditionFileNotEmpty=/lib/modules/%v/modules.devname");
    assert_eq!(findings(&run("enabled")), ["cannot-start: a.service"]);
}

#[test]
fn a_missing_program_stops_dependents_by_when_the_job_fails() {
    let gone = command("/opt/gone", "no");
    let on = |id: &str, key: &str, dep: &str| service(id, &[ENABLED, (key, dep), ("After", dep)]);
    let r = answer(
        MemFs::new(),
        &[],
        &[
            boot("a.service b.service c.service"),
            service("simple.service", &[("Type", "simple"), ("ExecStart", &gone)]),
            service("oneshot.service", &[("Type", "oneshot"), ("ExecStart", &gone)]),
            on("a.service", "Requires", "simple.service"),
            on("b.service", "BindsTo", "simple.service"),
            on("c.service", "Requires", "oneshot.service"),
        ],
    );
    let want = ["b", "c", "oneshot", "simple"].map(|u| format!("cannot-start: {u}.service"));
    assert_eq!(findings(&r), want, "a still starts, as on systemd 255");
}

#[test]
fn a_desktop_session_starts_its_targets_in_the_user_manager() {
    let units = || [boot(""), unit("graphical-session.target", &[("Wants", "tray.service")]), service("tray.service", &[ENABLED])].concat();
    for (domain, outcome) in [("user", OUTCOME_PROVED), ("system", OUTCOME_REFUTED)] {
        let runner = FakeRunner::new();
        let verbs: &[&str] = if domain == "user" { &["--user"] } else { &[] };
        runner.on_stdout(match_prefix(SYSTEMCTL, &[verbs, &["list-units"]].concat()), "[]");
        runner.on_stdout(match_prefix(SYSTEMCTL, &[verbs, &["list-unit-files"]].concat()), "[]");
        runner.on_stdout(match_prefix(SYSTEMCTL, &[verbs, &["show"]].concat()), units());
        let fs = MemFs::new();
        fs.file("/u/tray.service", "");
        let r = check_on(Kind::Linux, fs, runner, &Options { domain: domain.into(), ..Options::default() });
        assert_eq!(r.outcome, outcome, "{domain}: {r:?}");
    }
}

#[test]
fn escaped_names_are_unquoted() {
    let fs = MemFs::new();
    fs.file(r"/u/esc\x2dapp.service.d/o.conf", "[Unit]\nConditionPathExists=/none\n");
    // The quoting is as systemd 255 prints it.
    let app = service(
        r"esc\x2dapp.service",
        &[ENABLED, ("Names", r#""esc\\x2dapp.service""#), ("DropInPaths", r#""/u/esc\\x2dapp.service.d/o.conf""#)],
    );
    let r = answer(fs, &[], &[boot(r#""esc\\x2dapp.service" b.service"#), app, service("b.service", &[ENABLED])]);
    assert_eq!(findings(&r), [r"cannot-start: esc\x2dapp.service"], "{r:?}");
    assert_eq!(r.evidence[0].source, r"/u/esc\x2dapp.service.d/o.conf");
}

#[test]
fn an_enabled_unit_without_a_puller_shows_its_install_section() {
    let fs = MemFs::new();
    fs.file("/u/a.service", "[Install]\nWantedBy=multi-user.target\n");
    let r = answer(fs, &[], &[boot(""), service("a.service", &[ENABLED])]);
    assert_eq!(reason(&r, "a.service"), "enabled, but no unit pulls it in and nothing activates it");
    assert_eq!(r.evidence[1], Evidence { source: "/u/a.service".into(), line: 2, text: "WantedBy=multi-user.target".into() });
}

#[test]
fn sockets_need_a_service_or_a_template() {
    let r = answer(
        MemFs::new(),
        &["ok@.service"],
        &[
            boot("a.socket conn.socket ok@x.socket"),
            unit("syslog.socket", &[("Accept", "no"), ("Triggers", "syslog.service")]),
            unit("a.socket", &[("Accept", "no"), ("Triggers", "a.service")]),
            unit("a.service", &[("LoadState", "not-found")]),
            unit("conn.socket", &[("Accept", "yes")]),
            unit("ok@x.socket", &[("Accept", "yes")]),
        ],
    );
    assert_eq!(
        findings(&r),
        ["dangling-socket: a.socket a.service", "dangling-socket: conn.socket conn@.service"],
        "nothing starts syslog.socket"
    );
}

#[test]
fn units_named_only_by_others_are_asked_for() {
    let runner = FakeRunner::new();
    runner.on_stdout(match_prefix(SYSTEMCTL, &["--user", "list-units"]), "[]");
    runner.on_stdout(match_prefix(SYSTEMCTL, &["--user", "list-unit-files"]), "[]");
    let show = |names: &[&str], out: String| {
        let mut args = vec!["--user".to_string(), "show".into()];
        args.push(super::super::systemd::PROPERTIES.into());
        args.extend(["--no-pager".into(), "--".into()]);
        args.extend(names.iter().map(|n| n.to_string()));
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        runner.on_stdout(spectra_base::proc::match_exact(SYSTEMCTL, &args), out);
    };
    show(&["default.target"], unit("default.target", &[("Requires", "gone.service"), ("After", "sys-x.device")]));
    show(&["gone.service"], unit("gone.service", &[("LoadState", "not-found")]));
    let r = check_on(Kind::Linux, MemFs::new(), runner, &Options { domain: "user".into(), ..Options::default() });
    assert_eq!(findings(&r), ["cannot-start: default.target"], "{r:?}");
    assert_eq!(r.witness.expect("witness").findings[0].domain, "user");
}

#[test]
fn a_manager_that_does_not_answer_proves_nothing() {
    let runner = FakeRunner::new();
    let down = Output { exit_code: 1, stderr: b"Failed to connect to bus\n".to_vec(), ..Output::default() };
    runner.on(match_prefix(SYSTEMCTL, &[]), down);
    let r = check_on(Kind::Linux, MemFs::new(), runner, &Options::default());
    assert_eq!(r.outcome, OUTCOME_UNSUPPORTED);
    assert_eq!(r.unsupported[0].reason, "exited 1: Failed to connect to bus");
}
