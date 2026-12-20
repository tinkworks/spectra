#[cfg(target_os = "linux")]
use std::sync::Mutex;

use spectra_base::hostos::Kind;
#[cfg(target_os = "linux")]
use spectra_base::job::{Exit, FakeJob, Job, SpawnError, Spawner};
#[cfg(target_os = "linux")]
use spectra_host::jobmeter::END_GONE;

use super::*;

/// Hands out one scripted job whose pid is this test process, so `/proc` has a row for it.
#[cfg(target_os = "linux")]
struct Scripted(Mutex<Option<FakeJob>>);

#[cfg(target_os = "linux")]
impl Spawner for Scripted {
    fn spawn(&self, _: &Cmd, _: Option<(&str, &str)>) -> Result<Box<dyn Job>, SpawnError> {
        Ok(Box::new(self.0.lock().expect("lock").take().expect("one job")))
    }
}

#[cfg(target_os = "linux")]
fn scripted(exit: Exit) -> Ctx {
    let job = FakeJob { pid: i64::from(std::process::id()), polls: 3, exit };
    Ctx { os: Kind::Linux, spawner: std::sync::Arc::new(Scripted(Mutex::new(Some(job)))), ..Ctx::system("test") }
}

fn measure(ctx: &Ctx, args: &[&str]) -> (i32, String, String) {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let args: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
    let code = run(&mut Cli::new(ctx, false, &mut out, &mut err), &args);
    (code, String::from_utf8(out).expect("utf8"), String::from_utf8(err).expect("utf8"))
}

fn linux() -> Ctx {
    Ctx { os: Kind::Linux, ..Ctx::system("test") }
}

#[test]
fn usage_errors_exit_2_and_say_how_to_ask() {
    for args in
        [&[][..], &["--pid", "1", "--", "true"], &["--pid", "-3"], &["--interval", "1ms", "--", "true"], &["--timeout", "5s", "--", "true"]]
    {
        let (code, out, err) = measure(&linux(), args);
        assert_eq!(code, 2, "{args:?}");
        assert!(out.is_empty() && err.contains("usage: spectra measure"), "{args:?}: {err}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn the_commands_exit_status_is_passed_on() {
    let (code, out, _) = measure(&scripted(Exit { code: Some(5), signal: None, usage: None }), &["--json", "--", "job"]);
    assert_eq!(code, 5);
    assert!(out.contains("\"exit_code\": 5"), "{out}");
    let (code, out, _) = measure(&scripted(Exit { code: None, signal: Some(9), usage: None }), &["--", "job"]);
    assert_eq!(code, 137);
    assert!(out.contains("signal 9"), "{out}");
}

#[test]
fn a_command_that_does_not_start_is_127() {
    let (code, out, err) = measure(&linux(), &["--", "/nonexistent/spectra-measure-test"]);
    assert_eq!(code, 127);
    assert!(out.is_empty() && err.starts_with("measure: /nonexistent/spectra-measure-test"), "{err}");
}

#[cfg(target_os = "linux")]
#[test]
fn json_is_one_object_with_the_precision_of_each_field() {
    let usage = spectra_base::job::Usage { user_micros: 1_250_000, system_micros: 500_000, max_rss_kib: 40_960_000 };
    let (code, out, _) = measure(&scripted(Exit { code: Some(0), signal: None, usage: Some(usage) }), &["--json", "--", "job", "--flag"]);
    assert_eq!(code, 0);
    let v: serde_json::Value = serde_json::from_str(&out).expect("one JSON object");
    assert_eq!((v["mode"].as_str(), v["command"].as_str()), (Some("command"), Some("job --flag")));
    assert_eq!(
        (v["cpu_user_ms"].as_i64(), v["cpu_system_ms"].as_i64(), v["peak_process_rss_kib"].as_i64()),
        (Some(1250), Some(500), Some(40_960_000))
    );
    assert_eq!(v["precision"]["cpu_user_ms"], "exact");
    assert_eq!(v["precision"]["peak_rss_kib"], "sampled");
}

#[cfg(target_os = "linux")]
#[test]
fn text_says_how_each_number_was_read_and_what_it_could_not() {
    let (_, out, _) = measure(&scripted(Exit::default()), &["--", "job"]);
    for want in ["wall", "peak rss", "peak process", "cpu user", "disk written", "[sampled]"] {
        assert!(out.contains(want), "{want}: {out}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_real_command_is_measured_end_to_end() {
    let (code, out, _) = measure(&linux(), &["--json", "--interval", "20ms", "--", "sh", "-c", "exit 4"]);
    assert_eq!(code, 4);
    let v: serde_json::Value = serde_json::from_str(&out).expect("one JSON object");
    assert_eq!((v["end"].as_str(), v["exit_code"].as_i64()), (Some("exited"), Some(4)));
    assert!(v["peak_process_rss_kib"].as_i64().is_some_and(|k| k > 0), "{out}");
}

#[cfg(target_os = "linux")]
#[test]
#[allow(clippy::disallowed_methods)] // the test starts the process it follows
fn a_followed_pid_is_measured_until_it_exits() {
    let mut child = std::process::Command::new("sleep").arg("0.4").spawn().expect("sleep");
    let pid = child.id().to_string();
    let reaper = std::thread::spawn(move || child.wait());
    let (code, out, _) = measure(&linux(), &["--json", "--interval", "20ms", "--pid", &pid]);
    // `sleep` exits and is reaped by the thread above; either way it leaves the table.
    let _ = reaper.join();
    assert_eq!(code, 0);
    let v: serde_json::Value = serde_json::from_str(&out).expect("one JSON object");
    assert_eq!((v["mode"].as_str(), v["end"].as_str()), (Some("pid"), Some(END_GONE)));
    assert!(v["exit_code"].is_null() && v["unavailable"]["exit_code"].is_string(), "{out}");
    assert!(v["wall_ms"].as_i64().is_some_and(|ms| ms >= 200), "{out}");
}

#[cfg(target_os = "linux")]
#[test]
fn an_unknown_pid_exits_1() {
    let (code, out, err) = measure(&linux(), &["--pid", "2147483000"]);
    assert_eq!(code, 1);
    assert!(out.is_empty() && err.contains("no such process"), "{err}");
}
