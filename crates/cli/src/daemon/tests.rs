#![allow(clippy::disallowed_methods)] // the live-daemon test uses real sockets, files and waits

use std::collections::BTreeMap;
use std::sync::Arc;

use spectra_base::env::MapEnv;
use spectra_base::proc::{FakeRunner, Output};
use spectra_daemon::server::{Options, Server};
use spectra_macos::mutlog::Log;

use super::*;

fn strs(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

fn ok_runner() -> FakeRunner {
    let r = FakeRunner::new();
    r.on(Box::new(|_| true), Output::default());
    r
}

/// A context on `os` whose daemon host is `src`, whose tools all exit 0 (logged to `tools`),
/// with `HOME=/home/test`.
fn ctx_logged(os: Kind, src: FixedDaemon, tools: &Log) -> Ctx {
    Ctx {
        os,
        env: Arc::new(MapEnv::new([("HOME", "/home/test")])),
        runner: Arc::new(LoggingRunner { inner: ok_runner(), log: tools.clone() }),
        system: Arc::new(spectra_host::syslimits::FixedSystem { uid: 42 }),
        daemon: Arc::new(src),
        ..Ctx::system("dev")
    }
}

fn ctx_with(os: Kind, src: FixedDaemon) -> Ctx {
    ctx_logged(os, src, &Log::new())
}

fn exe_with_spaces() -> FixedDaemon {
    FixedDaemon { executable: Some(Ok("/opt/Spectra & Tools/spectra".into())), ..FixedDaemon::default() }
}

fn run_on(ctx: &Ctx, args: &[&str]) -> (i32, String, String) {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = crate::run(&strs(args), ctx, &mut out, &mut err);
    (code, String::from_utf8_lossy(&out).into_owned(), String::from_utf8_lossy(&err).into_owned())
}

// Go: TestDaemonServiceRendering.
#[test]
fn service_rendering() {
    let run = strs(&["daemon", "run"]);
    let mac = ctx_with(Kind::Darwin, exe_with_spaces());
    let (_, plist) = service_content(&mac, Kind::Darwin, &run).expect("plist");
    for fragment in [
        "dev.spectra.daemon",
        "<key>SuccessfulExit</key><false/>",
        "<key>LowPriorityIO</key><true/>",
        "<key>ThrottleInterval</key><integer>30</integer>",
        "<string>daemon</string><string>run</string>",
        "Spectra &amp; Tools",
    ] {
        assert!(plist.contains(fragment), "plist missing {fragment:?}");
    }
    let linux = ctx_with(Kind::Linux, exe_with_spaces());
    let (path, unit) = service_content(&linux, Kind::Linux, &run).expect("unit");
    assert_eq!(path, "/home/test/.config/systemd/user/spectra-daemon.service");
    for fragment in
        ["ExecStart=\"/opt/Spectra & Tools/spectra\" daemon run", "Restart=on-failure", "CPUWeight=20", "IOSchedulingClass=idle"]
    {
        assert!(unit.contains(fragment), "unit missing {fragment:?}");
    }
}

// Go: TestDaemonUnitEscaping.
#[test]
fn unit_escaping() {
    let u = unit(r#"/opt/Spectra % "Tools"\spectra"#, &strs(&["daemon", "run"]));
    assert!(u.contains(r#"ExecStart="/opt/Spectra %% \"Tools\"\\spectra" daemon run"#), "{u}");
}

// Go: TestDaemonInstallFakeServiceManagers.
#[test]
fn install_and_uninstall_drive_the_service_manager() {
    for (os, want) in [(Kind::Darwin, "launchctl bootstrap gui/42"), (Kind::Linux, "systemctl --user enable --now spectra-daemon.service")]
    {
        let tools = Log::new();
        let ctx = ctx_logged(os, FixedDaemon::default(), &tools);
        let (code, out, err) = run_on(&ctx, &["daemon", "install"]);
        assert_eq!(code, 0, "{os}: {err}");
        assert!(out.starts_with("daemon service installed at /home/test/"), "{out}");
        let calls: Vec<String> = tools.entries().iter().map(|m| format!("{} {}", m.name, m.args.join(" "))).collect();
        assert!(calls.iter().any(|c| c.starts_with(want)), "{os}: {calls:?}");
        let (code, _, err) = run_on(&ctx, &["daemon", "uninstall"]);
        assert_eq!(code, 0, "{os}: {err}");
    }
}

// #1023: a failed reload puts back the unit file install replaced, and leaves no new one.
#[test]
fn failed_linux_install_restores_the_previous_unit() {
    const UNIT: &str = "/home/test/.config/systemd/user/spectra-daemon.service";
    for previous in [Some(b"old unit\n".to_vec()), None] {
        let runner = FakeRunner::new();
        runner.on(Box::new(|c| c.args.iter().any(|a| a == "daemon-reload")), Output { exit_code: 1, ..Output::default() });
        let mut src = FixedDaemon::default();
        if let Some(p) = &previous {
            src.files.insert(UNIT.into(), p.clone());
        }
        let log = src.log.clone();
        let ctx = Ctx { runner: Arc::new(runner), ..ctx_with(Kind::Linux, src) };
        assert_eq!(run_on(&ctx, &["daemon", "install"]), (1, String::new(), "systemctl reload: exit status 1\n".into()));
        let last = log.entries().last().cloned().expect("a rollback");
        match &previous {
            Some(p) => assert_eq!((last.op.as_str(), last.path.as_str(), last.data.as_bytes()), ("write", UNIT, p.as_slice())),
            None => assert_eq!((last.op.as_str(), last.path.as_str()), ("remove", UNIT)),
        }
    }
}

// An existing unit that cannot be read is never replaced or removed.
#[test]
fn unreadable_existing_unit_aborts_install() {
    const UNIT: &str = "/home/test/.config/systemd/user/spectra-daemon.service";
    let mut src = FixedDaemon::default();
    src.files.insert(UNIT.into(), b"old unit\n".to_vec());
    src.read_errors.insert(UNIT.into(), format!("open {UNIT}: permission denied"));
    let log = src.log.clone();
    let tools = Log::new();
    let ctx = ctx_logged(Kind::Linux, src, &tools);
    let (code, out, err) = run_on(&ctx, &["daemon", "install"]);
    assert_eq!(code, 1);
    assert!(out.is_empty());
    assert!(err.contains(UNIT) && err.contains("permission denied"), "{err}");
    assert!(log.entries().iter().all(|m| m.op != "write" && m.op != "remove"), "{:?}", log.entries());
    assert!(tools.entries().is_empty());
}

// A failed rollback reload is reported with the enable error; a successful one is not.
#[test]
fn failed_enable_reports_a_failed_rollback_reload() {
    for (reload_fails, want) in
        [(true, "systemctl enable: exit status 1; rollback daemon-reload: exit status 3\n"), (false, "systemctl enable: exit status 1\n")]
    {
        let runner = FakeRunner::new();
        runner.on(Box::new(|c| c.args.iter().any(|a| a == "enable")), Output { exit_code: 1, ..Output::default() });
        if reload_fails {
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            runner.on(
                Box::new(move |c| {
                    c.args.iter().any(|a| a == "daemon-reload") && calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1
                }),
                Output { exit_code: 3, ..Output::default() },
            );
        }
        runner.on(Box::new(|_| true), Output::default());
        let ctx = Ctx { runner: Arc::new(runner), ..ctx_with(Kind::Linux, FixedDaemon::default()) };
        assert_eq!(run_on(&ctx, &["daemon", "install"]), (1, String::new(), want.into()));
    }
}

// Go: TestDaemonLogsTail.
#[test]
fn logs_tail() {
    let mut src = FixedDaemon::default();
    src.files.insert("/home/test/Library/Logs/Spectra/daemon.jsonl".into(), b"a\nb\nc\n".to_vec());
    let ctx = ctx_with(Kind::Darwin, src);
    assert_eq!(run_on(&ctx, &["daemon", "logs", "-n", "2"]), (0, "b\nc\n".into(), String::new()));
}

// Go: TestRunDaemonWithIOExitCodes.
#[test]
fn exit_codes() {
    let ctx = ctx_with(Kind::Darwin, FixedDaemon::default());
    for (args, want) in [
        (&["daemon"][..], 2),
        (&["daemon", "start", "extra"], 2),
        (&["daemon", "install", "--bogus"], 2),
        (&["daemon", "stop", "--assess-gatekeeper"], 2),
        (&["daemon", "unknown"], 2),
        (&["daemon", "status"], 1),
    ] {
        assert_eq!(run_on(&ctx, args).0, want, "{args:?}");
    }
}

// Go: TestDaemonAssessGatekeeperForwarded.
#[test]
fn assess_gatekeeper_is_forwarded() {
    for (flag, want) in [(None, false), (Some("--assess-gatekeeper"), true)] {
        let with = |cmd: &'static str| {
            let mut a = vec!["daemon", cmd];
            a.extend(flag);
            a
        };
        let src = FixedDaemon { spawn_error: Some("stop here".into()), ..FixedDaemon::default() };
        let log = src.log.clone();
        let ctx = ctx_with(Kind::Darwin, src);
        assert_eq!(run_on(&ctx, &with("start")).0, 1);
        let spawn = log.entries().into_iter().find(|m| m.op == "spawn").expect("spawned");
        assert_eq!(spawn.args.contains(&"--assess-gatekeeper".to_string()), want);
        assert_eq!(&spawn.args[..2], ["daemon", "run"]);
        let (code, out, _) = run_on(&ctx, &with("print-plist"));
        assert_eq!(code, 0);
        assert_eq!(out.contains("<string>run</string><string>--assess-gatekeeper</string>"), want);
        for os in [Kind::Darwin, Kind::Linux] {
            let src = FixedDaemon::default();
            let log = src.log.clone();
            let ctx = ctx_with(os, src);
            assert_eq!(run_on(&ctx, &with("install")).0, 0);
            let written = log.entries().into_iter().find(|m| m.op == "write").expect("written").data;
            assert_eq!(written.contains("--assess-gatekeeper"), want, "{os}");
            if os == Kind::Linux && want {
                assert!(written.contains("spectra\" daemon run --assess-gatekeeper\n"), "{written}");
            }
        }
    }
}

// Go: TestDaemonStopUnknownPIDNeverSignalsZero.
#[test]
fn stop_with_an_unknown_pid_never_signals() {
    let src = FixedDaemon {
        probes: vec![ProbeAnswer { running: true, ..ProbeAnswer::default() }, ProbeAnswer::default()],
        ..FixedDaemon::default()
    };
    let log = src.log.clone();
    let ctx = ctx_with(Kind::Darwin, src);
    assert_eq!(run_on(&ctx, &["daemon", "stop"]), (0, "daemon stopped\n".into(), String::new()));
    assert!(log.entries().is_empty(), "{:?}", log.entries());
}

// Go: TestDaemonStatusUnknownPID.
#[test]
fn status_with_an_unknown_pid_is_starting() {
    let src = FixedDaemon { probes: vec![ProbeAnswer { running: true, ..ProbeAnswer::default() }], ..FixedDaemon::default() };
    let ctx = ctx_with(Kind::Darwin, src);
    assert_eq!(run_on(&ctx, &["daemon", "status"]), (1, String::new(), "daemon starting (PID unavailable)\n".into()));
}

// #1022: with `--json`, a stopped daemon is a JSON error on stdout; stderr keeps its line.
#[test]
fn status_json_when_not_running_is_a_json_error() {
    let ctx = ctx_with(Kind::Linux, FixedDaemon::default());
    let (code, out, err) = run_on(&ctx, &["daemon", "status", "--json"]);
    assert_eq!((code, err.as_str()), (1, "daemon not running\n"));
    assert_eq!(
        out,
        "{\n  \"command\": \"daemon\",\n  \"error\": \"command_failed\",\n  \"message\": \"daemon not running\",\n  \"exit_code\": 1\n}\n"
    );
}

fn running(pid: i64) -> Vec<ProbeAnswer> {
    vec![ProbeAnswer { running: true, pid, ..ProbeAnswer::default() }]
}

fn kthreadd() -> Result<ProcessIdentity, String> {
    Ok(ProcessIdentity { exe: String::new(), argv: Vec::new() })
}

fn signals(log: &Log) -> Vec<Vec<String>> {
    log.entries().into_iter().filter(|m| m.op == "signal").map(|m| m.args).collect()
}

// #1012: a pid file written inside the daemon's pid namespace names another host process.
#[test]
fn stop_never_signals_a_pid_that_is_not_a_spectra_daemon() {
    let src = FixedDaemon { probes: running(2), processes: BTreeMap::from([(2, kthreadd())]), ..FixedDaemon::default() };
    let log = src.log.clone();
    let ctx = ctx_with(Kind::Linux, src);
    let (code, out, err) = run_on(&ctx, &["daemon", "stop"]);
    assert_eq!((code, out.as_str()), (1, ""));
    assert_eq!(
        err,
        "daemon pid 2 from /home/test/.spectra/daemon.pid is not a spectra daemon process (pid namespace or stale pid file); not signalling\n"
    );
    assert_eq!(signals(&log), [strs(&["2", "signal 0"])]);
}

#[test]
fn stop_never_signals_a_pid_that_cannot_be_inspected() {
    let src = FixedDaemon {
        probes: running(7),
        processes: BTreeMap::from([(7, Err("open /proc/7/cmdline: permission denied".into()))]),
        ..FixedDaemon::default()
    };
    let log = src.log.clone();
    let (code, _, err) = run_on(&ctx_with(Kind::Linux, src), &["daemon", "stop"]);
    assert_eq!(code, 1);
    assert!(err.contains("is not a spectra daemon process"), "{err}");
    assert!(!signals(&log).iter().any(|s| s[1] == "terminated"), "{:?}", log.entries());
}

#[test]
fn stop_signals_a_verified_spectra_daemon() {
    let src = FixedDaemon { probes: running(4242), pid_gone: true, ..FixedDaemon::default() };
    let log = src.log.clone();
    assert_eq!(run_on(&ctx_with(Kind::Linux, src), &["daemon", "stop"]), (0, "daemon stopped\n".into(), String::new()));
    assert_eq!(signals(&log), [strs(&["4242", "signal 0"]), strs(&["4242", "terminated"])]);
}

#[test]
fn stop_with_no_such_process_is_not_running() {
    let src = FixedDaemon {
        probes: running(2),
        processes: BTreeMap::from([(2, kthreadd())]),
        signal_errors: BTreeMap::from([("signal 0".to_string(), "ESRCH".to_string())]),
        ..FixedDaemon::default()
    };
    assert_eq!(run_on(&ctx_with(Kind::Linux, src), &["daemon", "stop"]), (0, "daemon not running\n".into(), String::new()));
}

#[test]
fn status_without_a_socket_marks_an_unverified_pid() {
    let src = FixedDaemon { probes: running(4242), ..FixedDaemon::default() };
    assert_eq!(
        run_on(&ctx_with(Kind::Linux, src), &["daemon", "status"]),
        (1, String::new(), "daemon running (pid 4242), socket unavailable\n".into())
    );
    let src = FixedDaemon { probes: running(2), processes: BTreeMap::from([(2, kthreadd())]), ..FixedDaemon::default() };
    assert_eq!(
        run_on(&ctx_with(Kind::Linux, src), &["daemon", "status"]),
        (1, String::new(), "daemon running (pid 2 unverified), socket unavailable\n".into())
    );
}

/// `/proc/<pid>/cmdline` and `/proc/<pid>/exe` by path.
struct ProcFs(BTreeMap<String, Vec<u8>>, BTreeMap<String, String>);

impl spectra_base::fs::Fs for ProcFs {
    fn read(&self, path: &std::path::Path) -> std::io::Result<Vec<u8>> {
        self.0.get(path.to_str().unwrap_or_default()).cloned().ok_or_else(|| std::io::ErrorKind::NotFound.into())
    }
    fn read_dir(&self, _path: &std::path::Path) -> std::io::Result<Vec<spectra_base::fs::DirEntry>> {
        Err(std::io::ErrorKind::NotFound.into())
    }
    fn metadata(&self, _path: &std::path::Path) -> std::io::Result<spectra_base::fs::FileInfo> {
        Err(std::io::ErrorKind::NotFound.into())
    }
    fn symlink_metadata(&self, _path: &std::path::Path) -> std::io::Result<spectra_base::fs::FileInfo> {
        Err(std::io::ErrorKind::NotFound.into())
    }
    fn read_link(&self, path: &std::path::Path) -> std::io::Result<std::path::PathBuf> {
        self.1.get(path.to_str().unwrap_or_default()).map(Into::into).ok_or_else(|| std::io::ErrorKind::NotFound.into())
    }
}

#[test]
fn linux_proc_identity_verifies_only_a_spectra_daemon() {
    let fs = ProcFs(
        BTreeMap::from([
            ("/proc/10/cmdline".to_string(), b"/usr/local/bin/spectra\0daemon\0run\0".to_vec()),
            ("/proc/11/cmdline".to_string(), b"sh\0-c\0spectra daemon run\0".to_vec()),
        ]),
        BTreeMap::from([
            ("/proc/10/exe".to_string(), "/usr/local/bin/spectra".to_string()),
            ("/proc/11/exe".to_string(), "/usr/bin/sh".to_string()),
        ]),
    );
    let id = linux_identity(&fs, 10).expect("pid 10");
    assert_eq!(id.argv, strs(&["/usr/local/bin/spectra", "daemon", "run"]));
    assert!(id.is_spectra_daemon());
    let id = linux_identity(&fs, 11).expect("pid 11");
    assert_eq!(id.argv, strs(&["sh", "-c", "spectra daemon run"]));
    assert!(!id.is_spectra_daemon());
    assert!(linux_identity(&fs, 12).is_err());
    let status = ProcessIdentity { exe: "/usr/local/bin/spectra".into(), argv: strs(&["spectra", "daemon", "status"]) };
    assert!(!status.is_spectra_daemon(), "a short-lived `spectra daemon status` is not the daemon");
}

/// A real Rust daemon in a short temp directory, found through `SPECTRA_DAEMON_DIR` with a temp
/// `HOME`: never the owner's daemon or paths.
struct LiveDaemon {
    dir: std::path::PathBuf,
    server: Server,
    done: Option<std::thread::JoinHandle<()>>,
}

impl LiveDaemon {
    fn start(version: &str) -> LiveDaemon {
        LiveDaemon::start_with("cli", version, |_| {})
    }

    /// A live daemon in `/tmp/sd-<name>-<pid>` with `register` adding its methods.
    fn start_with(name: &str, version: &str, register: impl FnOnce(&Server)) -> LiveDaemon {
        let dir = std::path::PathBuf::from(format!("/tmp/sd-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).expect("temp dir");
        let paths = Paths::in_dir(&dir.join("d").to_string_lossy());
        let server = Server::new(Options { paths: paths.clone(), version: version.into(), ..Options::default() });
        register(&server);
        let running = server.clone();
        let done = std::thread::spawn(move || {
            let _ = running.run_blocking(std::future::pending());
        });
        for _ in 0..500 {
            if std::fs::symlink_metadata(&paths.pid).is_ok() {
                return LiveDaemon { dir, server, done: Some(done) };
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("daemon did not start");
    }

    /// Waits for a stopped server's thread. The pid file goes before the thread drops the daemon
    /// lock, and until then a probe still sees a running daemon.
    fn wait_stopped(&mut self) {
        if let Some(d) = self.done.take() {
            d.join().expect("daemon thread");
        }
    }

    fn ctx(&self, version: &str) -> Ctx {
        let home = self.dir.join("home").to_string_lossy().into_owned();
        let daemon_dir = self.dir.join("d").to_string_lossy().into_owned();
        Ctx {
            os: Kind::current(),
            env: Arc::new(MapEnv::new([("HOME", home.as_str()), ("SPECTRA_DAEMON_DIR", daemon_dir.as_str())])),
            ..Ctx::system(version)
        }
    }
}

impl Drop for LiveDaemon {
    fn drop(&mut self) {
        self.server.stop();
        if let Some(d) = self.done.take() {
            let _ = d.join();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

// Go: TestDaemonStatusFormatsAndMismatch and TestDaemonStopRPCAndStaleFiles, against a live
// Rust daemon through the real host seams.
#[test]
fn status_and_stop_against_a_live_daemon() {
    let mut live = LiveDaemon::start("2");
    let ctx = live.ctx("2");
    let (code, out, err) = run_on(&ctx, &["daemon", "status"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.starts_with(&format!("daemon running (pid {}, socket /tmp/sd-cli-", std::process::id())), "{out}");
    assert!(out.ends_with("/d/daemon.sock, version 2)\n"), "{out}");
    let (code, out, _) = run_on(&ctx, &["daemon", "status", "--json"]);
    assert_eq!(code, 0);
    assert!(out.contains(r#""version":"2""#), "{out}");
    let st = crate::daemon::running_status(&ctx).expect("api status");
    assert_eq!(st.methods, ["daemon.profile", "daemon.shutdown", "daemon.status"]);
    let (code, _, err) = run_on(&live.ctx("3"), &["daemon", "status"]);
    assert_eq!((code, err.as_str()), (1, "daemon client: version mismatch: daemon 2, client 3\n"));
    let (code, _, err) = run_on(&ctx, &["daemon", "profile"]);
    assert_eq!((code, err.as_str()), (1, "daemon RPC -32603: daemon.profile: runtime profiles are not available in the Rust build\n"));
    assert_eq!(run_on(&ctx, &["daemon", "stop"]), (0, "daemon stopping\n".into(), String::new()));
    let pid = live.dir.join("d/daemon.pid");
    for _ in 0..500 {
        if std::fs::symlink_metadata(&pid).is_err() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(std::fs::symlink_metadata(&pid).is_err(), "pid file remains after stop");
    live.wait_stopped();
    // The stale files of a daemon that is gone are cleaned by stop.
    // A pid nothing runs as: a child that has exited and been reaped. Never pid 1, which a
    // non-root runner may see as "operation not permitted" instead of gone.
    let gone = {
        let mut c = std::process::Command::new("true").spawn().expect("spawn true");
        let id = c.id();
        c.wait().expect("wait true");
        id
    };
    std::fs::write(&pid, format!("{gone}\n")).expect("stale pid");
    assert_eq!(run_on(&ctx, &["daemon", "stop"]), (0, "daemon not running (cleaned stale files)\n".into(), String::new()));
    assert!(std::fs::symlink_metadata(&pid).is_err(), "stale pid remains");
}

/// `spectra-mcp` sets `local: false`: it never reads the front app itself, and with no daemon it
/// reports no focus.
#[test]
fn daemon_focus_without_local_reading_asks_only_the_daemon() {
    use spectra_host::focus::FocusSource;
    let env: Arc<dyn spectra_base::env::Env> = Arc::new(MapEnv::new([("HOME", "/home/u"), ("SPECTRA_NO_DAEMON", "1")]));
    let runner = Arc::new(spectra_base::proc::FakeRunner::new());
    let src = DaemonFocus { env, os: Kind::Darwin, runner: runner.clone(), local: false };
    assert_eq!(src.frontmost(), None);
    assert_eq!(src.recorded(), None);
    assert!(runner.calls().is_empty());
}

/// Whether this thread is one of the daemon's own background threads (the CPU tracker's reading
/// loop, the load table's refresh), whose work no call waits on.
fn on_background_thread() -> bool {
    let name = std::thread::current().name().map(str::to_string);
    name.is_some_and(|n| n == spectra_host::hostload::tracker::TRACKER_THREAD || n == super::loadtable::REFRESH_THREAD)
}

/// `spectra idle` takes this daemon's answer, as it says that command lines leave arguments out.
#[test]
fn the_daemon_marks_its_idle_answer() {
    let host = Ctx { os: Kind::current(), ..Ctx::system("dev") };
    let live = LiveDaemon::start_with("idle", "dev", |server| {
        let opts = spectra_daemon::daemonhost::Options {
            collectors: collectors::host_collectors(&host),
            clock: Arc::clone(&host.clock),
            timeout: Duration::ZERO,
            answer_within: Duration::ZERO,
            alerts: None,
        };
        Arc::new(spectra_daemon::daemonhost::Service::new(opts)).register(server);
    });
    let opts = crate::idle::Options { pids: vec![1], window: Duration::from_millis(100), ..crate::idle::Options::default() };
    let mut err = Vec::new();
    let report = crate::reports::idle_via_daemon(&live.ctx("dev"), &opts, &mut err);
    assert!(report.is_some_and(|r| r.names_from_kernel), "{}", String::from_utf8_lossy(&err));
}

/// Counts the `ps` and `lsof` runs made outside the daemon's background threads, that is by a call.
struct CallSpawns {
    inner: Arc<dyn spectra_base::proc::Runner>,
    count: Arc<std::sync::atomic::AtomicUsize>,
}

impl CallSpawns {
    fn note(&self, cmd: &spectra_base::proc::Cmd) {
        if (cmd.name == "ps" || cmd.name == "lsof") && !on_background_thread() {
            self.count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

impl spectra_base::proc::Runner for CallSpawns {
    fn run(&self, cmd: &spectra_base::proc::Cmd) -> Result<Output, spectra_base::proc::RunError> {
        self.note(cmd);
        self.inner.run(cmd)
    }

    fn run_streaming(
        &self,
        cmd: &spectra_base::proc::Cmd,
        on_stdout: &mut dyn FnMut(&[u8]),
    ) -> Result<Output, spectra_base::proc::RunError> {
        self.note(cmd);
        self.inner.run_streaming(cmd, on_stdout)
    }
}

/// Counts the sleeps made outside the daemon's background threads, that is by a call sampling.
struct CallSleeps {
    inner: Arc<dyn spectra_base::clock::Sleeper>,
    count: Arc<std::sync::atomic::AtomicUsize>,
}

impl spectra_base::clock::Sleeper for CallSleeps {
    fn sleep(&self, d: Duration) {
        if !on_background_thread() {
            self.count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        self.inner.sleep(d);
    }
}

/// #1363: through a warm daemon `spectra load` answers from the daemon's held CPU reading (and,
/// on macOS, its held process table) instead of sleeping through `--sample` and running `ps`
/// and `lsof`. The signal is what a call does, not how long it takes, so a slow runner cannot
/// fail it and a fast one cannot pass it without the fix: the daemon's runner and sleeper count
/// the `ps`/`lsof` runs and the sleeps a call makes (its background threads excluded). A cold
/// call samples and collects; once warm (waited for as an event, within a generous cap) a call
/// does neither, and on macOS says how old the attribution it answered from is. The calls come
/// back to back, so the held table is never too old to serve.
#[test]
fn a_warm_daemon_answers_load_without_sampling_again() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (spawns, sleeps) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let system = Ctx { os: Kind::current(), ..Ctx::system("dev") };
    let host = Ctx {
        runner: Arc::new(CallSpawns { inner: Arc::clone(&system.runner), count: Arc::clone(&spawns) }),
        sleeper: Arc::new(CallSleeps { inner: Arc::clone(&system.sleeper), count: Arc::clone(&sleeps) }),
        ..system
    };
    let live = LiveDaemon::start_with("load", "dev", |server| {
        let opts = spectra_daemon::daemonhost::Options {
            collectors: collectors::host_collectors(&host),
            clock: Arc::clone(&host.clock),
            timeout: Duration::ZERO,
            answer_within: Duration::ZERO,
            alerts: None,
        };
        Arc::new(spectra_daemon::daemonhost::Service::new(opts)).register(server);
    });
    let ctx = live.ctx("dev");
    let mac = ctx.os.resolve() != Kind::Linux;
    // A hold names a cause, so its answers are always attributed: forced by asking for more free
    // memory than any host has, whatever the host's load. The backoff floor is off, so a runner with
    // little free memory still gets a hold, not a backoff.
    let opts = crate::load::Options { min_free_gb: 1e9, backoff_free_gb: 0.0, ..crate::load::Options::default() };
    let mut err = Vec::new();
    // What one call cost: (ps/lsof runs, sleeps) it made, and its report.
    let mut ask = || {
        let before = (spawns.load(Ordering::SeqCst), sleeps.load(Ordering::SeqCst));
        let rep = crate::reports::load_via_daemon(&ctx, &opts, &mut err).expect("the daemon answers load.report");
        ((spawns.load(Ordering::SeqCst) - before.0, sleeps.load(Ordering::SeqCst) - before.1), rep)
    };
    let ((cold_spawns, cold_sleeps), cold) = ask();
    assert!(cold_sleeps > 0, "a cold daemon samples the window by sleeping, and the counter sees it");
    assert!(!mac || cold_spawns > 0, "a cold macOS daemon runs ps and lsof itself, and the counter sees it");
    assert_eq!(cold.attribution_age_ms, None, "the cold call's table is its own");
    assert!(
        cold.storm_checked && cold.names_from_kernel && !cold.notes.iter().any(|n| n.contains("older than this spectra")),
        "{:?}",
        cold.notes
    );
    let cap = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let (cost, _) = ask();
        if cost == (0, 0) {
            break;
        }
        assert!(std::time::Instant::now() < cap, "the daemon still samples or collects for each call: {cost:?} (ps/lsof runs, sleeps)");
    }
    for _ in 0..3 {
        let (cost, rep) = ask();
        assert_eq!(cost, (0, 0), "a warm call runs no ps/lsof and does not sleep (ps/lsof runs, sleeps)");
        assert!(!rep.top_rss.is_empty(), "the processes are attributed");
        assert_eq!(rep.verdict, "hold");
        assert_eq!(rep.attribution_age_ms.is_some(), mac, "macOS answers from the held table and says how old it is");
        let age = rep.attribution_age_ms.unwrap_or(0);
        assert!(u128::try_from(age).is_ok_and(|a| a <= super::loadtable::SERVE_WITHIN.as_millis()), "a table {age} ms old was served");
        // macOS's aggregate HOST_CPU_LOAD_INFO often stands still for a second, so a window
        // there can count no ticks and report no host CPU, held or slept (#1360 moves it).
        assert!(rep.host_cpu_pct.is_some() || mac, "host CPU comes from the held reading");
    }
    assert!(err.is_empty(), "{}", String::from_utf8_lossy(&err));
}

/// A macOS context whose `ps` and `lsof` answer one process, on a clock the test moves: 8 CPUs at
/// a load of 1.00 with about 150 GiB available, so the default thresholds admit and a load limit
/// of 0.1 per CPU holds. `spawns` counts the `ps` and `lsof` runs made by a call, not by the
/// table's background refresh.
fn table_ctx(clock: &Arc<spectra_base::clock::FakeClock>) -> (Ctx, Arc<FakeRunner>, Arc<std::sync::atomic::AtomicUsize>) {
    use spectra_host::process::{FixedProcesses, PS_COLUMNS};
    let runner = Arc::new(FakeRunner::new());
    runner.on_stdout(
        spectra_base::proc::match_exact("ps", &["-axwwo", PS_COLUMNS]),
        "9 1 0.0 1000 100 501 me Sat May 2 22:37:01 2026 /usr/bin/other\n",
    );
    runner.on_stdout(spectra_base::proc::match_exact("ps", &["-axwwo", "pid=,comm="]), "");
    runner.on_stdout(Box::new(|c| c.name == "lsof"), "p9\nfcwd\nn/work\n");
    runner.on_stdout(spectra_base::proc::match_exact("sysctl", &["-n", "vm.loadavg"]), "{ 1.00 1.00 1.00 }\n");
    runner.on_stdout(
        spectra_base::proc::match_exact("vm_stat", &[]),
        "Mach Virtual Memory Statistics: (page size of 16384 bytes)\nPages free:                          10000000.\n",
    );
    let spawns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let ctx = Ctx {
        os: Kind::Darwin,
        clock: Arc::clone(clock) as _,
        runner: Arc::new(CallSpawns { inner: Arc::clone(&runner) as _, count: Arc::clone(&spawns) }),
        processes: Arc::new(FixedProcesses::default()),
        load: Arc::new(spectra_host::hostload::FixedLoad { cpus: 8, ..Default::default() }),
        sleeper: Arc::new(spectra_base::clock::FakeSleeper::new()),
        ..Ctx::system("dev")
    };
    (ctx, runner, spawns)
}

fn ps_runs(r: &FakeRunner) -> usize {
    r.calls().iter().filter(|c| c.name == "ps").count()
}

fn fake_clock() -> Arc<spectra_base::clock::FakeClock> {
    Arc::new(spectra_base::clock::FakeClock::new(jiff::Timestamp::from_second(1_000_000).expect("time")))
}

/// A held table on `clock`'s monotonic time.
fn held_table(ctx: &Ctx, clock: &Arc<spectra_base::clock::FakeClock>) -> Arc<super::loadtable::LoadTable> {
    Arc::new(super::loadtable::LoadTable::with_monotonic(ctx, Arc::clone(clock) as _))
}

/// Waits (as an event, within a generous cap) until a table newer than `at` is held.
fn wait_refresh(held: &super::loadtable::LoadTable, at: Option<Duration>) {
    let cap = std::time::Instant::now() + Duration::from_secs(10);
    while held.held_at() == at {
        assert!(std::time::Instant::now() < cap, "the background refresh never landed");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// `--sample 0`, so no call waits a CPU window: what is counted is only the table.
fn no_sample(opts: crate::load::Options) -> crate::load::Options {
    crate::load::Options { sample: spectra_base::gojson::GoDuration(0), ..opts }
}

fn hold_opts() -> crate::load::Options {
    no_sample(crate::load::Options { max_load_per_cpu: 0.1, ..crate::load::Options::default() })
}

fn admit_opts() -> crate::load::Options {
    no_sample(crate::load::Options::default())
}

/// One `load.report` through `held`: its report and the `ps`/`lsof` runs it made itself.
fn ask(
    held: &Arc<super::loadtable::LoadTable>,
    ctx: &Ctx,
    spawns: &std::sync::atomic::AtomicUsize,
    opts: &crate::load::Options,
) -> (spectra_host::hostload::Report, usize) {
    let before = spawns.load(std::sync::atomic::Ordering::SeqCst);
    let rep = super::loadtable::report(held, ctx, opts, crate::load::Extras::default()).expect("report");
    (rep, spawns.load(std::sync::atomic::Ordering::SeqCst) - before)
}

// #1363: the daemon holds `load`'s process table, serves it while young, and refreshes it in the
// background once a second old; a table older than SERVE_WITHIN is never served.
#[test]
fn the_held_load_table_is_served_while_young_and_refreshed() {
    use super::loadtable::{REFRESH_AFTER, SERVE_WITHIN};
    let clock = fake_clock();
    let (ctx, runner, _) = table_ctx(&clock);
    let held = held_table(&ctx, &clock);
    assert!(held.fresh().is_none(), "nothing is held yet");
    let first = held.collect(&ctx);
    assert_eq!((first.procs.len(), first.cwds.get(&9).map(String::as_str)), (1, Some("/work")));
    assert_eq!(ps_runs(&runner), 2, "collected once: the table and the comm listing");
    assert_eq!(held.fresh().expect("held").age, Duration::ZERO, "a young table is served as held");
    assert_eq!(ps_runs(&runner), 2, "and not collected again");

    clock.advance(REFRESH_AFTER);
    let at = held.held_at();
    assert_eq!(held.fresh().expect("served while it refreshes").age, REFRESH_AFTER);
    wait_refresh(&held, at);
    assert_eq!(ps_runs(&runner), 4, "refreshed once in the background");

    clock.advance(SERVE_WITHIN);
    let at = held.held_at();
    assert_eq!(held.fresh().expect("served at the limit").age, SERVE_WITHIN, "a table exactly SERVE_WITHIN old is still served");
    wait_refresh(&held, at);
    clock.advance(SERVE_WITHIN + Duration::from_millis(1));
    assert!(held.fresh().is_none(), "a table older than SERVE_WITHIN is not served");

    let linux = Ctx { os: Kind::Linux, ..ctx };
    let on_linux = Arc::new(super::loadtable::LoadTable::new(&linux));
    assert!(!on_linux.holds() && on_linux.fresh().is_none(), "Linux collects its own");
}

// #1363 review: a hold names a cause, so once the held table is older than SERVE_WITHIN the call
// collects its own (and waits for it) instead of blaming processes from before the burst.
#[test]
fn a_hold_is_never_attributed_from_a_table_older_than_serve_within() {
    use super::loadtable::SERVE_WITHIN;
    let clock = fake_clock();
    let (ctx, _, spawns) = table_ctx(&clock);
    let held = held_table(&ctx, &clock);
    let hold = hold_opts();
    let (rep, ran) = ask(&held, &ctx, &spawns, &hold);
    assert_eq!((rep.verdict.as_str(), ran, rep.attribution_age_ms), ("hold", 3, None), "a cold hold runs ps twice and lsof once itself");
    assert_eq!((rep.process_count, rep.top_rss.len()), (1, 1), "and is attributed");
    let (rep, ran) = ask(&held, &ctx, &spawns, &hold);
    assert_eq!((ran, rep.attribution_age_ms), (0, Some(0)), "a hold right after it is answered from the held table");

    for gap in [Duration::from_secs(45), SERVE_WITHIN + Duration::from_millis(1)] {
        clock.advance(gap);
        let (rep, ran) = ask(&held, &ctx, &spawns, &hold);
        assert_eq!(ran, 3, "a hold {gap:?} after the table was collected collects its own");
        assert_eq!((rep.attribution_age_ms, rep.process_count), (None, 1), "attributed from this call's table");
        assert_ne!(rep.cause.kind, spectra_host::hostload::analyze::CAUSE_UNATTRIBUTED);
    }
}

// #1363 review: an admit needs no cause, so with no young table it answers at once, unattributed
// (no rows, cause `unattributed`), and starts a refresh so a call soon after is attributed.
#[test]
fn an_admit_without_a_young_table_answers_at_once_unattributed() {
    use super::loadtable::SERVE_WITHIN;
    use spectra_host::hostload::analyze::CAUSE_UNATTRIBUTED;
    let clock = fake_clock();
    let (ctx, runner, spawns) = table_ctx(&clock);
    let held = held_table(&ctx, &clock);
    let admit = admit_opts();
    for when in ["cold", "after SERVE_WITHIN"] {
        let at = held.held_at();
        let (rep, ran) = ask(&held, &ctx, &spawns, &admit);
        assert_eq!((rep.verdict.as_str(), ran, rep.attribution_age_ms), ("admit", 0, None), "{when}: the admit waits on no ps or lsof");
        assert_eq!(rep.cause.kind, CAUSE_UNATTRIBUTED, "{when}: {:?}", rep.cause);
        assert!(rep.top_cpu.is_empty() && rep.top_rss.is_empty() && rep.families.is_empty() && rep.dirs.is_empty());
        assert_eq!(rep.process_count, 0);
        wait_refresh(&held, at);
        let (rep, ran) = ask(&held, &ctx, &spawns, &admit);
        assert_eq!((ran, rep.attribution_age_ms, rep.process_count), (0, Some(0), 1), "{when}: the refresh attributes the next call");
        clock.advance(SERVE_WITHIN + Duration::from_millis(1));
    }
    assert!(ps_runs(&runner) >= 4, "the refreshes ran ps");
}

// #1363 review (p3): the held table's age is monotonic. A wall clock stepped back neither leaves
// the table reported 0 ms old past SERVE_WITHIN nor keeps it from being replaced; one stepped
// forward does not age it.
#[test]
fn a_wall_clock_step_does_not_freeze_or_age_the_held_table() {
    use super::loadtable::SERVE_WITHIN;
    let clock = fake_clock();
    let (ctx, _, spawns) = table_ctx(&clock);
    let held = held_table(&ctx, &clock);
    let hold = hold_opts();
    let start = spectra_base::clock::Clock::now(clock.as_ref());
    let (_, ran) = ask(&held, &ctx, &spawns, &hold);
    assert_eq!(ran, 3);
    clock.set(start.checked_add(jiff::SignedDuration::from_hours(1)).expect("time"));
    let (rep, ran) = ask(&held, &ctx, &spawns, &hold);
    assert_eq!((ran, rep.attribution_age_ms), (0, Some(0)), "a step forward does not age the table");
    clock.set(start.checked_sub(jiff::SignedDuration::from_hours(1)).expect("time"));
    clock.advance(SERVE_WITHIN + Duration::from_millis(1));
    let (rep, ran) = ask(&held, &ctx, &spawns, &hold);
    assert_eq!((ran, rep.attribution_age_ms), (3, None), "after a step back the table still expires and is replaced");
    let (rep, ran) = ask(&held, &ctx, &spawns, &hold);
    assert_eq!((ran, rep.attribution_age_ms), (0, Some(0)), "the replacement is served");
}
