use spectra_base::proc::match_exact;

use super::*;

const LAUNCHCTL: &str = "/bin/launchctl";
const DAEMONS: &str = "/Library/LaunchDaemons";

/// A plist for `label` running `/bin/ok`, with `keys` added.
fn plist(label: &str, keys: &str) -> String {
    let program = if keys.contains("Program") { "" } else { "<key>Program</key><string>/bin/ok</string>" };
    format!(r#"<?xml version="1.0"?><plist version="1.0"><dict><key>Label</key><string>{label}</string>{program}{keys}</dict></plist>"#)
}

fn keep_alive(key: &str, job: &str, state: bool) -> String {
    format!("<key>KeepAlive</key><dict><key>{key}</key><dict><key>{job}</key><{state}/></dict></dict>")
}

const RUN: &str = "<key>RunAtLoad</key><true/>";

fn host(jobs: &[(&str, &str)]) -> MemFs {
    let fs = MemFs::new();
    fs.file("/bin/ok", "x");
    for (label, keys) in jobs {
        fs.file(&format!("{DAEMONS}/{label}.plist"), plist(label, keys));
    }
    fs
}

fn answer_with(fs: MemFs, disabled: &str, loaded: &str, opts: &Options) -> Report {
    let runner = FakeRunner::new();
    for d in ["system", "gui/501"] {
        runner.on_stdout(match_exact(LAUNCHCTL, &["print-disabled", d]), disabled);
        runner.on_stdout(match_exact(LAUNCHCTL, &["print", d]), format!("services = {{\n{loaded}\n}}\n"));
    }
    check_on(Kind::Darwin, fs, runner, opts)
}

fn answer(jobs: &[(&str, &str)]) -> Report {
    answer_with(host(jobs), "", "", &Options::default())
}

#[test]
fn any_start_condition_is_enough() {
    let r = answer(&[
        ("a", RUN),
        ("b", "<key>KeepAlive</key><true/>"),
        ("c", "<key>StartInterval</key><integer>60</integer>"),
        ("d", "<key>MachServices</key><dict><key>d</key><true/></dict>"),
        ("e", "<key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>"),
        ("f", "<key>Sockets</key><dict><key>L</key><dict/></dict>"),
        ("g", "<key>WatchPaths</key><array><string>/etc</string></array>"),
        ("h", &keep_alive("OtherJobEnabled", "i", true)),
        ("i", &keep_alive("OtherJobEnabled", "h", true)),
        ("j", &keep_alive("OtherJobEnabled", "nowhere", false)),
    ]);
    assert_eq!((r.outcome.as_str(), &r.witness), (OUTCOME_PROVED, &None), "h and i are both loaded, which is all they ask: {r:?}");
}

#[test]
fn a_job_nothing_starts_is_unreachable() {
    let r = answer(&[
        ("idle", "<key>KeepAlive</key><false/>"),
        ("lonely", &keep_alive("OtherJobEnabled", "nowhere", true)),
        ("loner", &keep_alive("OtherJobEnabled", "run", false)),
        ("run", RUN),
    ]);
    assert_eq!(findings(&r), ["unreachable: idle", "unreachable: lonely", "unreachable: loner"]);
    assert_eq!(reason(&r, "lonely"), "its only start condition is never met: nowhere is not an enabled job");
    assert_eq!(reason(&r, "loner"), "its only start condition is never met: run is enabled");
}

#[test]
fn a_label_loaded_without_a_plist_counts() {
    let lonely = [("lonely", &*keep_alive("OtherJobEnabled", "from.an.app", true))];
    let r = answer_with(host(&lonely), "", "  0  -  from.an.app", &Options::default());
    assert_eq!(r.outcome, OUTCOME_PROVED, "{r:?}");
}

#[test]
fn a_launchctl_that_does_not_answer_leads_to_no_finding() {
    let jobs = [("lonely", &*keep_alive("OtherJobEnabled", "app", true)), ("loner", &*keep_alive("OtherJobEnabled", "app", false))];
    let runner = FakeRunner::new();
    runner.on_stdout(match_exact(LAUNCHCTL, &["print-disabled", "system"]), "");
    let r = check_on(Kind::Darwin, host(&jobs), runner, &Options::default());
    assert_eq!((r.outcome.as_str(), &r.witness, r.unsupported.len()), (OUTCOME_UNSUPPORTED, &None, 1), "{r:?}");
    assert_eq!(r.unsupported[0].source, "launchctl print system");

    let r = check_on(Kind::Darwin, host(&[("idle", "")]), FakeRunner::new(), &Options::default());
    assert_eq!((r.outcome.as_str(), &r.witness), (OUTCOME_UNSUPPORTED, &None), "idle could be disabled");
}

#[test]
fn jobs_waiting_for_each_other_to_run_never_start() {
    let r = answer(&[
        ("a", &keep_alive("OtherJobActive", "b", true)),
        ("b", &keep_alive("OtherJobActive", "a", true)),
        ("c", &keep_alive("OtherJobActive", "a", true)),
    ]);
    assert_eq!(findings(&r), ["cycle: a b", "unreachable: c"]);
    assert_eq!(r.witness.expect("witness").findings[0].path, ["a", "b", "a"]);

    let r = answer(&[("a", &keep_alive("OtherJobActive", "b", true)), ("b", RUN)]);
    assert_eq!((r.outcome.as_str(), r.unsupported[0].construct.as_str()), (OUTCOME_UNSUPPORTED, "KeepAlive.OtherJobActive"));
}

#[test]
fn a_missing_program_leaves_a_job_or_its_socket_with_nothing() {
    let gone = "<key>ProgramArguments</key><array><string>/opt/gone</string><string>--token=secret</string></array>";
    let r = answer(&[
        ("job", &format!("{RUN}{gone}")),
        ("sock", &format!("{gone}<key>Sockets</key><dict><key>L</key><dict/></dict>")),
        ("none", &format!("{RUN}<key>ProgramArguments</key><array/>")),
        ("waits", &keep_alive("OtherJobActive", "job", true)),
    ]);
    assert_eq!(findings(&r), ["cannot-start: job", "cannot-start: none", "dangling-socket: sock", "unreachable: waits"]);
    assert_eq!(reason(&r, "job"), "/opt/gone does not exist");
    assert_eq!(r.evidence[0].text, "ProgramArguments[0]=/opt/gone", "the other arguments are not shown");
}

#[test]
fn what_is_not_modelled_is_reported() {
    let fs = host(&[
        ("rel", &format!("{RUN}<key>Program</key><string>tool</string>")),
        ("hw", &format!("{RUN}<key>LimitLoadToHardware</key><dict><key>model</key><string>x</string></dict>")),
        ("net", "<key>KeepAlive</key><dict><key>NetworkState</key><true/></dict>"),
    ]);
    fs.file(&format!("{DAEMONS}/bad.plist"), "<plist><dict>").file(&format!("{DAEMONS}/blank.plist"), "");
    let r = answer_with(fs, "", "", &Options::default());
    assert_eq!(r.outcome, OUTCOME_UNSUPPORTED);
    let constructs: Vec<&str> = r.unsupported.iter().map(|u| u.construct.as_str()).collect();
    assert_eq!(constructs, ["job plist", "job plist", "LimitLoadToHardware", "Program=tool", "KeepAlive.NetworkState"]);
}

#[test]
fn disabled_and_apple_jobs_are_left_out_unless_asked() {
    let fs = host(&[("off", "<key>Disabled</key><true/>"), ("on", &format!("{RUN}<key>Disabled</key><true/>")), ("over", "")]);
    fs.file("/System/Library/LaunchDaemons/com.apple.x.plist", plist("com.apple.x", ""));
    let r = answer_with(fs, "\"over\" => disabled\n\"on\" => enabled\n", "", &Options::default());
    assert_eq!(r.outcome, OUTCOME_PROVED, "{r:?}");
    let skipped: Vec<&str> = r.skipped.iter().map(|s| s.what.as_str()).collect();
    assert_eq!(skipped, ["2 system jobs", "1 system job"]);

    let fs = host(&[]);
    fs.file("/System/Library/LaunchDaemons/com.apple.x.plist", plist("com.apple.x", ""));
    let r = answer_with(fs, "", "", &Options { include_apple: true, ..Options::default() });
    assert_eq!(findings(&r), ["unreachable: com.apple.x"]);
}

#[test]
fn the_user_domain_is_the_agents() {
    let fs = host(&[("daemon", "")]);
    fs.file("/Users/u/Library/LaunchAgents/mine.plist", plist("mine", ""));
    fs.file("/Library/LaunchAgents/all.plist", plist("all", ""));
    let user = answer_with(fs, "", "", &Options { domain: "user".into(), ..Options::default() });
    assert_eq!(findings(&user), ["unreachable: mine", "unreachable: all"]);
    let r = check_on(Kind::Darwin, host(&[]), FakeRunner::new(), &Options::default());
    assert_eq!((r.outcome.as_str(), r.unsupported.len()), (OUTCOME_UNSUPPORTED, 1), "launchctl did not answer: {r:?}");
}
