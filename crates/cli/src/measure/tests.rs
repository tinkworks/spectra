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
    let job = FakeJob::new(i64::from(std::process::id()), 3, exit);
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
    let (code, out, _) = measure(&scripted(Exit { code: Some(5), ..Exit::default() }), &["--json", "--", "job"]);
    assert_eq!(code, 5);
    assert!(out.contains("\"exit_code\": 5"), "{out}");
    let (code, out, _) = measure(&scripted(Exit { signal: Some(9), ..Exit::default() }), &["--", "job"]);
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
    let (code, out, _) =
        measure(&scripted(Exit { code: Some(0), usage: Some(usage), ..Exit::default() }), &["--json", "--", "job", "--flag"]);
    assert_eq!(code, 0);
    let v: serde_json::Value = serde_json::from_str(&out).expect("one JSON object");
    assert_eq!((v["mode"].as_str(), v["command"].as_str()), (Some("command"), Some("job --flag")));
    assert_eq!(
        (v["cpu_user_ms"].as_i64(), v["cpu_system_ms"].as_i64(), v["peak_process_rss_kib"].as_i64()),
        (Some(1250), Some(500), Some(40_960_000))
    );
    assert_eq!(v["precision"]["cpu_user_ms"], "reaped");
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
    // On Linux so short a job may end before a sample reads its memory; then the record says why.
    let peak = v["peak_process_rss_kib"].as_i64();
    let told_why = cfg!(target_os = "linux") && v["unavailable"]["peak_process_rss_kib"].is_string();
    assert!(peak.is_some_and(|k| k > 0) || told_why, "{out}");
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

fn record(mode: &str, end: &str, code: Option<i64>, signal: Option<i64>) -> Record {
    Record { mode: mode.into(), end: end.into(), exit_code: code, signal, ..Record::default() }
}

#[test]
fn an_interrupted_command_with_no_exit_is_never_0() {
    assert_eq!(exit_status(&record("command", "interrupted", None, None), 0), 130);
    assert_eq!(exit_status(&record("command", "interrupted", None, None), 15), 143);
    assert_eq!(exit_status(&record("command", "exited", None, None), 0), 1, "no exit information is not success");
    assert_eq!(exit_status(&record("command", "exited", Some(3), None), 15), 3);
    assert_eq!(exit_status(&record("command", "interrupted", None, Some(9)), 2), 137);
    assert_eq!(exit_status(&record("pid", "gone", None, None), 0), 0);
}

#[test]
fn a_program_that_cannot_be_run_is_126_and_a_missing_one_127() {
    let (code, _, err) = measure(&linux(), &["--", "/"]);
    assert_eq!(code, 126, "{err}");
}

#[cfg(unix)]
fn system_ctx() -> Ctx {
    Ctx::system("test")
}

/// A real TERM, passed on to the whole tree: `sh` and the `sleep` under it die, the record is
/// written and the status is the signal's.
#[cfg(unix)]
#[test]
fn a_signal_is_passed_to_the_whole_tree_and_the_record_is_written() {
    use std::cell::Cell;
    let ctx = system_ctx();
    let looks = Cell::new(0);
    let interrupt = || {
        looks.set(looks.get() + 1);
        Interrupt { count: u32::from(looks.get() > 15), signal: 15 }
    };
    let opts = Options {
        command: ["sh", "-c", "sleep 30 & wait"].map(String::from).to_vec(),
        interval: Duration::from_millis(20),
        ..Options::default()
    };
    let rec = collect(&ctx, &opts, &interrupt, true).expect("record");
    assert_eq!((rec.end.as_str(), rec.signal, rec.exit_code), ("interrupted", Some(15), None), "{rec:?}");
    assert!(rec.wall_ms < 5000, "{}", rec.wall_ms);
    assert_eq!(rec.survivors, 0, "the sleep under the shell was signalled too: {rec:?}");
    assert_eq!(exit_status(&rec, 15), 143);
}

/// One real measurement with bounds, on the host CI runs it on (Linux and macOS): a busy loop of
/// about a second reports half a second to two of CPU, and the memory and disk fields are read.
#[cfg(unix)]
#[test]
fn a_one_second_busy_loop_reports_about_a_second_of_cpu() {
    let ctx = system_ctx();
    // Core perl only: minimal distro perls lack Time::HiRes. `times` is read every 100k iterations so
    // the loop burns user time rather than a syscall per step.
    let opts = Options {
        command: ["perl", "-e", "my $t = (times)[0]; until ((times)[0] - $t >= 1) { 1 for 1 .. 100_000 }"].map(String::from).to_vec(),
        interval: Duration::from_millis(50),
        ..Options::default()
    };
    let rec = match collect(&ctx, &opts, &|| Interrupt::default(), true) {
        Ok(r) => r,
        Err(Error::Spawn { not_found: true, .. }) => {
            eprintln!("skipped: perl is not installed");
            return;
        }
        Err(e) => panic!("{e}"),
    };
    let cpu = rec.cpu_user_ms.unwrap_or(0) + rec.cpu_system_ms.unwrap_or(0);
    assert!((500..=2000).contains(&cpu), "cpu {cpu} ms: {rec:?}");
    assert!((900..2500).contains(&rec.wall_ms), "wall {} ms", rec.wall_ms);
    assert!(rec.peak_process_rss_kib.is_some_and(|k| k > 0), "{rec:?}");
    assert_eq!((rec.end.as_str(), rec.exit_code), ("exited", Some(0)));
    eprintln!(
        "{} measured: cpu {cpu} ms, wall {} ms, peak {:?} KiB, notes {:?}",
        std::env::consts::OS,
        rec.wall_ms,
        rec.peak_process_rss_kib,
        rec.notes
    );
}
