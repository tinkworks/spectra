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

    let timer = unit("t.timer", &[ENABLED, ("Triggers", "a.service")]);
    let ticked = answer(MemFs::new(), &[], &[boot("t.timer"), timer, a("b.service c.service"), b.clone(), c.clone()]);
    assert!(reason(&ticked, "a.service").starts_with("starting a.service "), "{ticked:?}");

    let off = answer(MemFs::new(), &[], &[boot(""), a("b.service c.service"), b, c]);
    assert_eq!(off.outcome, OUTCOME_PROVED, "nothing is set to start them: {off:?}");
}

#[test]
fn a_cycle_behind_an_unknown_condition_is_left_open() {
    let fs = MemFs::new();
    fs.file("/u/t.timer", "[Unit]\nConditionVirtualization=vm\n");
    let r = answer(
        fs,
        &[],
        &[
            boot("t.timer"),
            service("t.timer", &[("Triggers", "a.service")]),
            service("a.service", &[("Wants", "b.service"), ("After", "b.service")]),
            service("b.service", &[("After", "a.service")]),
        ],
    );
    let open: Vec<&str> = r.unsupported.iter().map(|u| u.construct.as_str()).collect();
    assert_eq!((r.outcome.as_str(), open), (OUTCOME_UNSUPPORTED, vec!["ConditionVirtualization=vm"]), "{r:?}");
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
        &[("ExecStart", gone), ("BindPaths", "/bin/ok:/opt:rbind".to_string())],
    ] {
        let props: Vec<(&str, &str)> = outside.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let r = one(&props);
        assert_eq!((r.outcome.as_str(), r.unsupported.len()), (OUTCOME_UNSUPPORTED, 1), "{outside:?}: {r:?}");
    }
}

/// The answer for one enabled service with `props`. The host has `/bin/ok`, `/etc/app/env`, the user
/// `app` and the group `staff`.
fn one_service(domain: &str, file: &str, props: &[(&str, &str)]) -> Report {
    let fs = MemFs::new();
    fs.file("/bin/ok", "x").dir("/etc/app").file("/etc/app/env", "A=b").file("/u/a.service", file);
    let runner = FakeRunner::new();
    let ok = command("/bin/ok", "no");
    let base = [ENABLED, ("Type", "simple"), ("ExecStart", ok.as_str())];
    let shown = [boot("a.service"), service("a.service", &[&base, props].concat())].concat();
    let scope: &[&str] = if domain == "user" { &["--user"] } else { &[] };
    for (verb, out) in [("list-units", "[]"), ("list-unit-files", "[]"), ("show", shown.as_str())] {
        runner.on_stdout(match_prefix(SYSTEMCTL, &[scope, &[verb]].concat()), out);
    }
    runner.on_stdout(match_prefix("getent", &["passwd", "app"]), "app:x:900:900::/:/bin/false\n");
    runner.on_stdout(match_prefix("getent", &["group", "staff"]), "staff:x:50:\n");
    runner.on(match_prefix("getent", &["passwd", "broken"]), Output { exit_code: 1, ..Output::default() });
    runner.on(match_prefix("getent", &[]), Output { exit_code: 2, ..Output::default() });
    check_on(Kind::Linux, fs, runner, &Options { domain: domain.into(), ..Options::default() })
}

#[test]
fn what_a_command_needs_must_be_there() {
    for sound in [
        ("EnvironmentFiles", "/etc/app/env (ignore_errors=no)"),
        ("EnvironmentFiles", "/opt/none/env (ignore_errors=yes)"),
        ("WorkingDirectory", "/etc/app"),
        ("WorkingDirectory", "!/opt/none"),
        ("User", "app"),
        ("User", "nobody"),
        ("Group", "staff"),
        ("SupplementaryGroups", "staff root"),
        ("ReadWritePaths", "-/opt/none +/etc/app"),
    ] {
        let r = one_service("system", "", &[sound]);
        assert_eq!(r.outcome, OUTCOME_PROVED, "{sound:?}: {r:?}");
    }
    for (props, text) in [
        (("EnvironmentFiles", "/opt/none/env (ignore_errors=no)"), "EnvironmentFile=/opt/none/env: the file does not exist"),
        (("EnvironmentFiles", "/etc/app (ignore_errors=no)"), "EnvironmentFile=/etc/app: the file does not exist"),
        (("WorkingDirectory", "/opt/none"), "WorkingDirectory=/opt/none: the directory does not exist"),
        (("WorkingDirectory", "/etc/app/env"), "WorkingDirectory=/etc/app/env: the directory does not exist"),
        (("User", "nosuchuser"), "User=nosuchuser: the account does not exist"),
        (("Group", "app"), "Group=app: the account does not exist"),
        (("SupplementaryGroups", "staff nogroup"), "SupplementaryGroups=nogroup: the account does not exist"),
    ] {
        let r = one_service("system", "", &[props]);
        assert_eq!(findings(&r), ["cannot-start: a.service"], "{props:?}");
        assert_eq!(reason(&r, "a.service"), text);
    }
    let dynamic = one_service("system", "", &[("User", "nosuchuser"), ("DynamicUser", "yes")]);
    assert_eq!(dynamic.outcome, OUTCOME_PROVED, "{dynamic:?}");
}

#[test]
fn a_command_whose_failure_is_ignored_still_needs_its_environment() {
    let ignored = command("/bin/ok", "yes");
    let run = |prop| one_service("system", "", &[("ExecStart", ignored.as_str()), prop]);
    assert_eq!(run(("WorkingDirectory", "/opt/none")).outcome, OUTCOME_PROVED);
    assert_eq!(run(("User", "nosuchuser")).outcome, OUTCOME_PROVED);
    assert_eq!(findings(&run(("EnvironmentFiles", "/opt/none/env (ignore_errors=no)"))), ["cannot-start: a.service"]);
}

#[test]
fn a_missing_environment_file_fails_the_job_itself() {
    let run = |key: &str, value: &str| {
        let props = [("Type", "simple"), ("ExecStart", &*command("/bin/sh", "no")), (key, value)];
        let needs = service("b.service", &[ENABLED, ("Requires", "a.service"), ("After", "a.service")]);
        let fs = MemFs::new();
        fs.file("/bin/sh", "x");
        findings(&answer(fs, &[], &[boot("b.service"), service("a.service", &props), needs]))
    };
    let both = ["cannot-start: a.service", "cannot-start: b.service"];
    assert_eq!(run("EnvironmentFiles", "/opt/none (ignore_errors=no)"), both);
    assert_eq!(run("WorkingDirectory", "/opt/none"), both[..1], "b still starts, as on systemd 255");
}

type Props<'a> = &'a [(&'a str, &'a str)];

#[test]
fn what_the_host_cannot_settle_is_never_guessed() {
    let none: Props = &[];
    let cases: &[(&str, Props, &str)] = &[
        ("", &[("EnvironmentFiles", "/etc/app/*.env (ignore_errors=no)")], "EnvironmentFile=/etc/app/*.env"),
        ("", &[("EnvironmentFiles", "/run/app/env (ignore_errors=no)")], "EnvironmentFile=/run/app/env"),
        ("", &[("WorkingDirectory", "/var/lib/a"), ("StateDirectory", "a")], "WorkingDirectory=/var/lib/a"),
        ("", &[("WorkingDirectory", "~")], "WorkingDirectory=~"),
        ("", &[("User", "broken")], "User=broken"),
        ("", &[("ReadWritePaths", "/etc/app /opt/none")], "ReadWritePaths=/opt/none"),
        ("", &[("BindPaths", "-/opt/a:/b:rbind /opt/none:/b:rbind")], "BindPaths=/opt/none"),
        ("", &[("NetworkNamespacePath", "/opt/none")], "NetworkNamespacePath=/opt/none"),
        ("", &[("StandardInput", "tty"), ("TTYPath", "/dev/tty1")], "TTYPath=/dev/tty1"),
        ("[Service]\nStandardInput=file:/opt/none\n", none, "StandardInput=file:/opt/none"),
        ("[Service]\nStandardOutput=append:/opt/none/log\n", none, "StandardOutput=append:/opt/none/log"),
        ("[Service]\nLoadCredential=a:/opt/none\n", none, "LoadCredential=a:/opt/none"),
    ];
    for (file, props, construct) in cases {
        let r = one_service("system", file, props);
        let got: Vec<&str> = r.unsupported.iter().map(|u| u.construct.as_str()).collect();
        assert_eq!((r.outcome.as_str(), got), (OUTCOME_UNSUPPORTED, vec![*construct]), "{r:?}");
    }
    let settled = "[Service]\nStandardOutput=append:/etc/app/log\nLoadCredential=a:/opt/none\nLoadCredential=\nLoadCredential=b\n";
    assert_eq!(one_service("system", settled, none).outcome, OUTCOME_PROVED);

    assert_eq!(one_service("user", "", &[("User", "app")]).outcome, OUTCOME_UNSUPPORTED, "it may not be allowed to switch");
    assert_eq!(findings(&one_service("user", "", &[("User", "nosuchuser")])), ["cannot-start: a.service"]);
}

#[test]
fn a_socket_needs_the_owner_of_its_file() {
    let owned_by = |owner: &str| {
        let socket = unit("a.socket", &[ENABLED, ("Accept", "no"), ("Triggers", "a.service"), ("SocketUser", owner)]);
        let shown = [boot("a.socket"), socket, service("a.service", &[])].concat();
        let runner = FakeRunner::new();
        for (verb, out) in [("list-units", "[]"), ("list-unit-files", "[]"), ("show", shown.as_str())] {
            runner.on_stdout(match_prefix(SYSTEMCTL, &[verb]), out);
        }
        runner.on(match_prefix("getent", &["passwd", "nosuchuser"]), Output { exit_code: 2, ..Output::default() });
        let fs = MemFs::new();
        fs.file("/u/a.service", "");
        findings(&check_on(Kind::Linux, fs, runner, &Options::default()))
    };
    assert_eq!(owned_by("nosuchuser"), ["cannot-start: a.socket"]);
    assert!(owned_by("root").is_empty());
}

#[test]
fn line_breaks_in_arguments_do_not_reach_the_graph() {
    let run = |program: &str, ignore: &str, argument: &str| {
        let record = command(program, ignore).replace("--token=secret", argument);
        one_service("system", "", &[("ExecStart", &record)])
    };
    assert_eq!(run("/opt/gone", "yes", "a\nb").outcome, OUTCOME_PROVED);
    assert_eq!(findings(&run("/opt/gone", "no", "a\n\nb")), ["cannot-start: a.service"]);
    assert_eq!(run("/bin/ok", "no", "a\nRequires=nosuch.service\n").outcome, OUTCOME_PROVED);
    assert_eq!(findings(&run("/opt/gone", "no", "; ignore_errors=yes ; x")), ["cannot-start: a.service"]);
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
fn what_is_active_was_started() {
    let run = |target: &str, state: &str| {
        let shown = [boot(""), unit(target, &[("Wants", "g.service"), ("ActiveState", state)]), service("g.service", &[ENABLED])].concat();
        let runner = FakeRunner::new();
        for (verb, out) in [("list-units", "[]"), ("list-unit-files", "[]"), ("show", shown.as_str())] {
            runner.on_stdout(match_prefix(SYSTEMCTL, &["--user", verb]), out);
        }
        let fs = MemFs::new();
        fs.file("/u/g.service", "");
        check_on(Kind::Linux, fs, runner, &Options { domain: "user".into(), ..Options::default() })
    };
    assert_eq!(run("sway-session.target", "active").outcome, OUTCOME_PROVED);
    assert_eq!(findings(&run("sway-session.target", "inactive")), ["unreachable: g.service"]);
    assert_eq!(run("gnome-session.target", "inactive").outcome, OUTCOME_PROVED, "nobody is logged in");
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

/// The answer for an enabled `x.<kind>` that activates `x.service`, and what else is shown.
fn activated(kind: &str, activator: &[(&str, &str)], others: &[String]) -> Report {
    let name = format!("x.{kind}");
    let props = [&[ENABLED, ("Accept", "no"), ("Triggers", "x.service")], activator].concat();
    let fs = MemFs::new();
    fs.file("/bin/ok", "x");
    answer(fs, &[], &[&[boot(&name), unit(&name, &props)], others].concat())
}

#[test]
fn what_a_timer_path_or_socket_activates_must_start() {
    let (ok, gone) = (command("/bin/ok", "no"), command("/opt/gone", "no"));
    for kind in ["timer", "path", "socket"] {
        let sound = activated(kind, &[], &[service("x.service", &[("ExecStart", &ok)])]);
        assert_eq!((sound.outcome.as_str(), sound.skipped.len()), (OUTCOME_PROVED, 0), "{kind}: {sound:?}");
        let broken = service("x.service", &[("ExecStart", &gone)]);
        assert_eq!(findings(&activated(kind, &[], std::slice::from_ref(&broken))), ["cannot-start: x.service"], "{kind}");
        let wants = [service("x.service", &[("ExecStart", &ok), ("Wants", "y.service")]), service("y.service", &[("ExecStart", &gone)])];
        assert_eq!(findings(&activated(kind, &[], &wants)), ["cannot-start: y.service"], "{kind}: pulled in by the service");
        let off = activated(kind, &[("UnitFileState", "disabled"), ("LoadState", "masked")], &[broken]);
        assert_eq!(off.outcome, OUTCOME_PROVED, "{kind}: nothing activates it");
    }
}

#[test]
fn an_activator_needs_a_unit_that_loads() {
    for state in ["not-found", "masked", "bad-setting"] {
        for kind in ["timer", "path", "automount"] {
            let r = activated(kind, &[], &[unit("x.service", &[("LoadState", state)])]);
            assert_eq!(findings(&r), [format!("cannot-start: x.{kind}")], "{state}");
            assert_eq!(reason(&r, &format!("x.{kind}")), "Triggers=x.service: systemd cannot load it");
        }
        let r = activated("socket", &[], &[unit("x.service", &[("LoadState", state)])]);
        assert_eq!(findings(&r), ["dangling-socket: x.socket x.service"], "{state}: reported once");
        assert!(r.skipped.is_empty(), "{r:?}");
    }
}

#[test]
fn an_activated_service_may_be_skipped_by_its_condition() {
    let fs = MemFs::new();
    fs.file("/u/x.service", "[Unit]\nConditionPathExists=/etc/none\n");
    let timer = unit("x.timer", &[ENABLED, ("Triggers", "x.service")]);
    let r = answer(fs, &[], &[boot("x.timer"), timer, service("x.service", &[])]);
    assert_eq!((r.outcome.as_str(), r.skipped.len()), (OUTCOME_PROVED, 1), "{r:?}");
}

#[test]
fn an_activator_with_an_unknown_condition_leaves_a_broken_service_open() {
    let gone = command("/opt/gone", "no");
    for state in ["enabled", "static"] {
        let of = |program: &str| {
            let fs = MemFs::new();
            fs.file("/bin/ok", "x").file("/u/x.timer", "[Unit]\nConditionVirtualization=vm\n");
            let timer = service("x.timer", &[("UnitFileState", state), ("Triggers", "x.service")]);
            answer(
                fs,
                &[],
                &[
                    boot("x.timer"),
                    timer,
                    service("x.service", &[("ExecStart", program), ("Wants", "opt.service")]),
                    unit("opt.service", &[("LoadState", "not-found")]),
                ],
            )
        };
        let r = of(&gone);
        assert_eq!((r.outcome.as_str(), r.unsupported.len()), (OUTCOME_UNSUPPORTED, 1), "{state}: {r:?}");
        let sound = if state == "enabled" { OUTCOME_UNSUPPORTED } else { OUTCOME_PROVED };
        assert_eq!(of(&command("/bin/ok", "no")).outcome, sound, "{state}");
    }
}

#[test]
fn what_an_enabled_but_unreachable_unit_pulls_in_is_not_called_unreachable() {
    let late = service("late.service", &[ENABLED, ("Wants", "helper.service")]);
    let r = answer(MemFs::new(), &[], &[boot(""), late, service("helper.service", &[])]);
    assert_eq!(findings(&r), ["unreachable: late.service"]);
}

#[test]
fn a_program_may_be_created_before_it_runs_but_is_never_a_directory() {
    let run = |program: &str| one_service("system", "", &[("ExecStart", &command(program, "no"))]);
    let made = run("/run/made");
    assert_eq!((made.outcome.as_str(), made.unsupported.len()), (OUTCOME_UNSUPPORTED, 1), "{made:?}");
    assert_eq!(findings(&run("/etc/app")), ["cannot-start: a.service"]);
}

/// A device unit, which loads whether or not the device is there.
fn device(state: &str) -> String {
    unit("dev-x.device", &[("ActiveState", state), ("UnitFileState", "")])
}

#[test]
fn a_required_device_that_is_not_there_proves_nothing() {
    for key in ["Requires", "BindsTo", "Requisite"] {
        for after in ["", "dev-x.device"] {
            let run = |state: &str| {
                let a = service("a.service", &[ENABLED, (key, "dev-x.device"), ("After", after)]);
                answer(MemFs::new(), &[], &[boot("a.service"), a, device(state)])
            };
            let there = run("active");
            assert_eq!((there.outcome.as_str(), there.skipped.len()), (OUTCOME_PROVED, 0), "{there:?}");
            for state in ["inactive", "activating"] {
                let r = run(state);
                assert_eq!((r.outcome.as_str(), r.unsupported.len()), (OUTCOME_UNSUPPORTED, 1), "{key} {state}: {r:?}");
                assert_eq!(r.unsupported[0].construct, format!("{key}=dev-x.device"));
                assert_eq!(r.unsupported[0].source, "systemctl show a.service");
            }
        }
    }
    let wants = service("a.service", &[ENABLED, ("Wants", "dev-x.device"), ("After", "dev-x.device")]);
    let r = answer(MemFs::new(), &[], &[boot("a.service"), wants, device("inactive")]);
    assert_eq!(r.outcome, OUTCOME_PROVED, "a wanted device may be missing: {r:?}");
    let off = service("a.service", &[("Requires", "dev-x.device")]);
    assert_eq!(answer(MemFs::new(), &[], &[boot(""), off, device("inactive")]).outcome, OUTCOME_PROVED, "nothing starts a");
}

#[test]
fn a_mount_or_swap_needs_its_device() {
    // As systemd 255 prints them in a user manager: the device is only in `After=`.
    for name in ["opt-m.mount", "dev-x.swap"] {
        let run = |state: &str, device_state: &str| {
            let needs = service("a.service", &[ENABLED, ("Requires", name), ("After", name)]);
            let mount = unit(name, &[("After", "dev-x.device"), ("ActiveState", state)]);
            answer(MemFs::new(), &[], &[boot("a.service"), needs, mount, device(device_state)])
        };
        let r = run("inactive", "inactive");
        assert_eq!((r.outcome.as_str(), r.unsupported.len()), (OUTCOME_UNSUPPORTED, 1), "{name}: {r:?}");
        assert_eq!(r.unsupported[0].source, format!("systemctl show {name}"));
        assert_eq!(run("inactive", "active").outcome, OUTCOME_PROVED, "{name}");
        assert_eq!(run("active", "activating").outcome, OUTCOME_PROVED, "{name} is in use, so its device was there");
    }
}

#[test]
fn a_script_needs_its_interpreter() {
    let run = |head: &str| {
        let fs = MemFs::new();
        fs.file("/bin/sh", "\x7fELF").file("/opt/nested", "#!/bin/sh\n").file("/opt/loop", "#!/opt/loop\n");
        fs.file("/opt/dangling", "#!/opt/none\n").file("/opt/a", head);
        let a = service("a.service", &[ENABLED, ("Type", "simple"), ("ExecStart", &command("/opt/a", "no"))]);
        answer(fs, &[], &[boot("a.service"), a])
    };
    for sound in ["#!/bin/sh\necho", "#! \t/bin/sh -e\n", "#!/bin/sh", "#!/opt/nested\n", "# /opt/none\n", ""] {
        assert_eq!(run(sound).outcome, OUTCOME_PROVED, "{sound:?}");
    }
    for broken in ["#!/opt/none\n", "#!/opt/none -e\n", "#!/opt/dangling\n"] {
        let r = run(broken);
        assert_eq!(findings(&r), ["cannot-start: a.service"], "{broken:?}");
        assert_eq!(reason(&r, "a.service"), "ExecStart=/opt/a: its interpreter /opt/none does not exist");
    }
    for open in ["#!sh\n", "#!\n", "#!/run/made\n", "#!/opt/loop\n"] {
        let r = run(open);
        assert_eq!((r.outcome.as_str(), r.unsupported.len()), (OUTCOME_UNSUPPORTED, 1), "{open:?}: {r:?}");
    }
}

/// What `r` lists as unsupported, as `source: construct` without the command.
fn open_ends(r: &Report) -> Vec<String> {
    r.unsupported.iter().map(|u| format!("{}: {}", u.source.trim_start_matches("systemctl show "), u.construct)).collect()
}

#[test]
fn a_requisite_must_be_started_by_something_else() {
    let r = service("r.service", &[ENABLED, ("Requisite", "dep.service"), ("After", "dep.service")]);
    let run = |wants: &str, dep: &[(&str, &str)], others: &[String]| {
        answer(MemFs::new(), &[], &[&[boot(wants), r.clone(), service("dep.service", dep)], others].concat())
    };
    let alone = run("r.service", &[], &[]);
    assert_eq!((alone.outcome.as_str(), open_ends(&alone)), (OUTCOME_UNSUPPORTED, vec!["r.service: Requisite=dep.service".into()]));
    assert_eq!(run("r.service dep.service", &[], &[]).outcome, OUTCOME_PROVED, "the boot starts both");
    assert_eq!(run("r.service", &[("ActiveState", "active")], &[]).outcome, OUTCOME_PROVED);

    let timer = |wakes: &str| unit("t.timer", &[ENABLED, ("Triggers", wakes)]);
    let late = run("r.service t.timer", &[], &[timer("dep.service")]);
    assert_eq!(late.outcome, OUTCOME_UNSUPPORTED, "the timer starts dep after r: {late:?}");
    assert_eq!(run("dep.service t.timer", &[], &[timer("r.service")]).outcome, OUTCOME_PROVED, "dep is there since the boot");
    let woken = run("t.timer", &[], &[timer("r.service")]);
    assert_eq!(woken.outcome, OUTCOME_UNSUPPORTED, "the timer starts r alone: {woken:?}");

    let off = service("r.service", &[("Requisite", "dep.service")]);
    let r = answer(MemFs::new(), &[], &[boot(""), off, service("dep.service", &[])]);
    assert_eq!(r.outcome, OUTCOME_PROVED, "nothing starts r");
}

#[test]
fn a_session_service_may_have_its_target_as_requisite() {
    let session = "graphical-session.target";
    let run = |boot_wants: &str| {
        let tray = service("tray.service", &[ENABLED, ("Requisite", session), ("After", session)]);
        let shown = [boot(boot_wants), unit(session, &[("Wants", "tray.service")]), tray].concat();
        let runner = FakeRunner::new();
        for (verb, out) in [("list-units", "[]"), ("list-unit-files", "[]"), ("show", shown.as_str())] {
            runner.on_stdout(match_prefix(SYSTEMCTL, &["--user", verb]), out);
        }
        let fs = MemFs::new();
        fs.file("/u/tray.service", "");
        check_on(Kind::Linux, fs, runner, &Options { domain: "user".into(), ..Options::default() })
    };
    assert_eq!(run("").outcome, OUTCOME_PROVED);
    assert_eq!(open_ends(&run("tray.service")), ["tray.service: Requisite=graphical-session.target"], "the boot starts it too");
}

#[test]
fn units_set_to_start_must_not_conflict() {
    let a = |props: &[(&str, &str)]| service("a.service", &[&[ENABLED, ("Conflicts", "shutdown.target b.service")], props].concat());
    let b = |props: &[(&str, &str)]| service("b.service", props);
    let shutdown = unit("shutdown.target", &[]);
    let run = |wants: &str, units: &[String]| answer(MemFs::new(), &[], &[&[boot(wants), shutdown.clone()], units].concat());
    let want = ["a.service: Conflicts=b.service"];

    let both = run("a.service b.service", &[a(&[]), b(&[ENABLED])]);
    assert_eq!((both.outcome.as_str(), open_ends(&both)), (OUTCOME_UNSUPPORTED, want.map(String::from).to_vec()), "{both:?}");
    assert_eq!(open_ends(&run("a.service", &[a(&[("Requires", "b.service")]), b(&[])])), want, "a pulls in what it stops");
    let timer = unit("t.timer", &[ENABLED, ("Triggers", "b.service")]);
    assert_eq!(open_ends(&run("a.service t.timer", &[a(&[]), b(&[]), timer])), want, "b stops a when the timer elapses");

    assert_eq!(run("a.service", &[a(&[]), b(&[])]).outcome, OUTCOME_PROVED, "nothing starts b");
    let masked = unit("b.service", &[("LoadState", "masked")]);
    assert_eq!(run("a.service b.service", &[a(&[]), masked]).outcome, OUTCOME_PROVED, "b can never start");
}

#[test]
fn what_the_shutdown_starts_may_conflict() {
    let r = answer(
        MemFs::new(),
        &[],
        &[
            boot("a.service"),
            service("a.service", &[ENABLED, ("Conflicts", "shutdown.target")]),
            unit("reboot.target", &[ENABLED, ("Requires", "shutdown.target"), ("Wants", "bye.service")]),
            unit("shutdown.target", &[]),
            service("bye.service", &[ENABLED, ("Conflicts", "a.service")]),
        ],
    );
    assert_eq!((r.outcome.as_str(), r.unsupported.len()), (OUTCOME_PROVED, 0), "{r:?}");
}

#[test]
fn a_socket_needs_the_files_it_only_opens() {
    let run = |listen: &str, state: &str| {
        let fs = MemFs::new();
        fs.file("/dev/ok", "");
        let socket = unit("s.socket", &[ENABLED, ("Listen", listen), ("ActiveState", state), ("Accept", "no"), ("Triggers", "s.service")]);
        answer(fs, &[], &[boot("s.socket"), socket, service("s.service", &[])])
    };
    let gone = run("/opt/none/dev (Special)", "inactive");
    assert_eq!((gone.outcome.as_str(), open_ends(&gone)), (OUTCOME_UNSUPPORTED, vec!["s.socket: ListenSpecial=/opt/none/dev".into()]));
    assert_eq!(open_ends(&run("/opt/none (USBFunction)", "inactive")), ["s.socket: ListenUSBFunction=/opt/none"]);
    assert_eq!(run("/opt/none/dev (Special)", "active").outcome, OUTCOME_PROVED, "it is open");
    for sound in ["/dev/ok (Special)", "/run/new.sock (Stream)", "/run/new (FIFO)", "[::]:80 (Stream)"] {
        assert_eq!(run(sound, "inactive").outcome, OUTCOME_PROVED, "{sound}");
    }
}

#[test]
fn a_mount_needs_its_source() {
    let run = |what: &str, state: &str| {
        let fs = MemFs::new();
        fs.file("/srv/ok.img", "x").dir("/srv/dir");
        let needs = service("a.service", &[ENABLED, ("Requires", "opt-m.mount"), ("After", "opt-m.mount")]);
        answer(fs, &[], &[boot("a.service"), needs, unit("opt-m.mount", &[("What", what), ("ActiveState", state)])])
    };
    let gone = run("/srv/none.img", "inactive");
    assert_eq!((gone.outcome.as_str(), open_ends(&gone)), (OUTCOME_UNSUPPORTED, vec!["opt-m.mount: What=/srv/none.img".into()]));
    assert_eq!(run("/srv/none.img", "active").outcome, OUTCOME_PROVED, "it is mounted");
    for sound in ["/srv/ok.img", "/srv/dir", "tmpfs", "//server/share", "server:/share"] {
        assert_eq!(run(sound, "inactive").outcome, OUTCOME_PROVED, "{sound}");
    }
}
