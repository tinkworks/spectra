use super::*;

fn now() -> Timestamp {
    Timestamp::from_second(1_800_000_000).expect("now")
}

fn ms_ago(ms: i64) -> Option<Timestamp> {
    Timestamp::from_millisecond(now().as_millisecond() - ms).ok()
}

fn row(pid: i64, ppid: i64, pgid: i64, command: &str, age_ms: i64) -> Proc {
    Proc { pid, ppid, pgid, uid: 501, command: command.into(), start: ms_ago(age_ms) }
}

/// An idle desktop: 400 processes, each in its own group, the last one started a minute ago.
fn desktop() -> Vec<Proc> {
    (0..400).map(|i| row(100 + i, 1, 100 + i, if i % 6 == 0 { "zsh" } else { "app" }, 3_600_000 - i * 8_900)).collect()
}

fn reading(procs: &[Proc], system_pct: Option<f64>) -> Reading<'_> {
    Reading { procs, now: now(), cpus: 16, system_pct, measured_rate: None, pid_cycle: DARWIN_PID_CYCLE, user_limit: 10_666 }
}

fn found(procs: &[Proc], system_pct: Option<f64>) -> Option<Storm> {
    assess(&reading(procs, system_pct), &Thresholds::default()).map(|f| f.describe(None))
}

/// The machine of 2026-12-22: 6,900 shells of one test, most of their own parents gone, the test
/// still alive.
fn incident(own_groups: bool) -> Vec<Proc> {
    let mut procs = desktop();
    procs.push(row(4242, 300, 4242, "flaky-test", 1_200_000));
    procs.push(row(4_900, 1, 4_900, "app", 5_500));
    procs.extend((0..6_900).map(|i| {
        let pid = 5_000 + i;
        row(pid, if i % 50 == 0 { 4242 } else { 1 }, if own_groups { pid } else { 4242 }, "sh", (6_900 - i) / 5 + 1)
    }));
    procs
}

#[test]
fn the_incident_names_the_group_its_parent_and_the_limit() {
    let s = found(&incident(false), Some(56.0)).expect("a storm");
    assert_eq!((s.by.as_str(), s.pgid, s.command.as_str(), s.processes), (BY_GROUP, 4242, "sh", 6_901));
    assert_eq!((s.severity.as_str(), s.user_processes, s.user_limit), ("critical", 7_302, 10_666));
    assert_eq!(s.signals, [SIGNAL_PROCESSES, SIGNAL_SYSTEM]);
    let p = s.parent.as_ref().expect("the parent");
    assert_eq!((p.pid, p.command.as_str()), (4242, "flaky-test"));
    assert_eq!(Some(s.since.instant), ms_ago(1_200_000));
    assert_eq!(
        s.detail,
        "6901 living processes in process group 4242, mostly sh; 1273 new processes/s; 56% of the CPU is system time; for at least 20 min; user 501 has 7302 processes of 10666 allowed (68%); oldest living parent flaky-test (pid 4242, started 20 min ago)"
    );
}

#[test]
fn a_storm_whose_processes_each_lead_a_group_is_named_by_command() {
    let s = found(&incident(true), None).expect("a storm");
    assert_eq!((s.by.as_str(), s.pgid, s.command.as_str(), s.processes), (BY_COMMAND, 0, "sh", 6_900));
    assert_eq!(s.parent.expect("the parent").pid, 4242);
    assert!(s.detail.starts_with("6900 living processes named sh; "), "{}", s.detail);
}

/// 180 processes at once, 5,000 a second: too few to stand out by count.
fn churn() -> Vec<Proc> {
    let mut procs = desktop();
    procs.push(row(700, 300, 700, "sh", 30_000));
    procs.extend((0..90).map(|i| row(701 + i, 700, 700, "sh", 29_000)));
    // A process elsewhere every second shows how far the pids moved.
    procs.extend((1..=20).map(|i| row(1_000 + i * 5_000, 1, 1_000 + i * 5_000, "app", 20_500 - i * 1_000)).filter(|p| p.pid < 99_900));
    procs.extend((0..90).map(|i| row(95_900 + i, 701 + i, 700, "true", 90 - i)));
    procs
}

#[test]
fn a_few_processes_that_never_stop_restarting_are_a_storm_with_much_system_time() {
    let s = found(&churn(), Some(70.0)).expect("a storm");
    assert_eq!((s.pgid, s.processes, s.severity.as_str()), (700, 181, "warn"));
    assert_eq!(s.signals, [SIGNAL_RATE, SIGNAL_SYSTEM]);
    assert!((3_000.0..=5_000.0).contains(&s.new_per_sec), "{}", s.new_per_sec);
    assert_eq!(s.parent.as_ref().expect("the parent").pid, 700);
    assert!(found(&churn(), Some(30.0)).is_none(), "little system time");
    assert!(found(&churn(), None).is_none(), "system time not measured");
}

/// Seen live: nothing but the loops themselves had started in the last 20 s and was still alive, so
/// the pids had gone all the way around and the listing alone showed too low a rate.
#[test]
fn a_rate_that_the_listing_hides_is_measured() {
    let mut procs = churn();
    procs.retain(|p| p.pgid == 700 || p.pid < 1_000);
    procs.iter_mut().filter(|p| p.command == "true").for_each(|p| p.pid -= 95_000);
    let mut r = reading(&procs, Some(70.0));
    let t = Thresholds::default();
    assert!(assess(&r, &t).is_none() && needs_rate(&r, &t));
    let from = newest(&procs).expect("one");
    let to = Newest { start: ms_ago(-249).expect("later"), pid: from.pid + 1_250 };
    assert_eq!(rate_between(from, to, DARWIN_PID_CYCLE), 5_000.0);
    r.measured_rate = Some(5_000.0);
    assert_eq!(assess(&r, &t).expect("a storm").storm.new_per_sec, 5_000.0);
    assert!(!needs_rate(&reading(&procs, Some(20.0)), &t));
    assert!(!needs_rate(&reading(&desktop(), Some(70.0)), &t));
}

#[test]
fn ordinary_work_is_no_storm() {
    // Twenty builds at once: each 32 compilers and 16 shells in a group, 1,500 new a second,
    // 21% system time.
    let mut builds = desktop();
    let mut pid = 10_000;
    for b in 0..20 {
        let group = 9_000 + b;
        builds.push(row(group, 300, group, "cargo", 200_000));
        for j in 0..48 {
            pid += 9;
            builds.push(row(pid, group, group, if j % 3 == 0 { "sh" } else { "rustc" }, 6_000 - (pid - 10_000) * 6_000 / 8_700));
        }
    }
    assert!(found(&builds, Some(21.0)).is_none());
    assert!(found(&builds, Some(45.0)).is_none(), "a build that makes the kernel work");

    // A configure script: very many processes, one after the other.
    let mut configure = churn();
    configure.retain(|p| p.pgid != 700);
    configure.extend((0..3).map(|i| row(95_900 + i, 300, 700, "sh", 3 - i)));
    assert!(found(&configure, Some(55.0)).is_none());

    // A server's thousand workers, all old.
    let mut server = desktop();
    server.extend((0..1_000).map(|i| row(20_000 + i, 9_000, 9_000, "postgres", 86_400_000)));
    assert!(found(&server, Some(50.0)).is_none());
}

#[test]
fn old_processes_count_once_the_user_limit_is_near() {
    let mut leak = desktop();
    leak.extend((0..4_500).map(|i| row(20_000 + i, 1, 9_000, "sleep", 86_400_000)));
    let s = found(&leak, None).expect("a storm");
    assert_eq!((s.pgid, s.severity.as_str(), s.parent), (9_000, "warn", None));
    assert!(s.detail.ends_with("(46%); every parent has ended"), "{}", s.detail);
}

#[test]
fn rows_without_a_group_or_a_start_are_only_counted() {
    let kernel: Vec<Proc> = (0..2_000).map(|i| Proc { pid: 10 + i, ppid: 2, command: "kworker".into(), ..Proc::default() }).collect();
    assert!(found(&kernel, Some(90.0)).is_none());
    assert!(found(&[], Some(90.0)).is_none());
}

#[test]
fn the_rate_counts_the_processes_already_gone_and_follows_the_counter_around() {
    let rate = |procs: &[Proc]| new_per_sec(&reading(procs, None));
    assert_eq!(rate(&[row(1_000, 1, 1, "a", 10_000), row(6_000, 1, 1, "b", 0)]), 500.0);
    // Around the end of the counter.
    assert_eq!(rate(&[row(99_000, 1, 1, "a", 10_000), row(100, 1, 1, "b", 0)]), 100.0);
    // Two that started in the same instant, listed out of order, are not a whole turn apart.
    assert_eq!(rate(&[row(1_000, 1, 1, "a", 10_000), row(1_021, 1, 1, "b", 100), row(1_020, 1, 1, "c", 99)]), 2.0);
    assert_eq!(rate(&[row(1_000, 1, 1, "a", 100)]), 0.0);
}

struct Fake;

impl Details for Fake {
    fn argv(&self, pid: i64) -> Vec<String> {
        assert_eq!(pid, 4242);
        ["/work/x/target/flaky-test", "--api-token", "s3cret", "--nocapture"].map(String::from).to_vec()
    }

    fn cwd(&self, _: i64) -> String {
        "/work/x".into()
    }
}

#[test]
fn the_sentence_has_the_folder_and_no_secret() {
    let r = incident(false);
    let s = assess(&reading(&r, None), &Thresholds::default()).expect("a storm").describe(Some(&Fake));
    assert_eq!(s.cwd, "/work/x");
    assert!(s.detail.ends_with("/work/x/target/flaky-test --api-token [redacted] --nocapture; in /work/x"), "{}", s.detail);
}

struct NeverAsked;

impl Details for NeverAsked {
    fn argv(&self, pid: i64) -> Vec<String> {
        panic!("argv of {pid}, which just started")
    }

    fn cwd(&self, pid: i64) -> String {
        panic!("cwd of {pid}, which just started")
    }
}

#[test]
fn a_process_that_just_started_is_not_asked_for_details() {
    let mut procs = desktop();
    procs.push(row(4_000, 1, 4_000, "sh", 1_900));
    procs.extend((0..900).map(|i| row(5_000 + i, 4_000, 4_000, "sh", 1_800 - i)));
    let s = assess(&reading(&procs, None), &Thresholds::default()).expect("a storm").describe(Some(&NeverAsked));
    assert_eq!(s.parent.expect("the parent").command_line, "");
}

#[test]
fn unexplained_system_time_is_what_the_processes_leave_over() {
    // 16 CPUs 80% busy is 1,280% of one; the processes have 480% of it.
    assert_eq!(unexplained_system(56.0, 80.0, 480.0, 16), 50.0);
    assert_eq!(unexplained_system(20.0, 80.0, 0.0, 16), 20.0);
    assert_eq!(unexplained_system(20.0, 30.0, 900.0, 16), 0.0);
}

#[test]
fn command_lines_lose_their_secrets() {
    let argv = |s: &str| redact_argv(&s.split('|').map(str::to_string).collect::<Vec<_>>());
    for (given, want) in [
        ("cargo|nextest|run|--workspace", "cargo nextest run --workspace"),
        ("sh|-c|curl -d hunter2 example.com", "sh -c [redacted]"),
        ("srv|--password|-hunter2|--port|80", "srv --password [redacted] --port 80"),
        ("srv|--db-password=hunter2", "srv --db-password=[redacted]"),
        ("env|API_KEY=hunter2|make", "env API_KEY=[redacted] make"),
        ("mysql|-phunter2|-uroot|db", "mysql -p[redacted] -u[redacted] db"),
        ("curl|-H|X-Any:hunter2", "curl -H [redacted]"),
        ("curl|Authorization:hunter2", "curl [redacted]"),
        ("psql|postgres://me:hunter2@db/x?sslkey=hunter2", "psql postgres://db/x"),
        ("curl|https://host/path?sig=hunter2", "curl https://host/path"),
        ("git|clone|--url=https://hunter2@github.com/a/b", "git clone --url=https://github.com/a/b"),
        ("x|me:hunter2@db", "x [redacted]"),
        ("x|ghp_0123456789abcdef", "x [redacted]"),
        ("x|--id=0123456789abcdef0123456789abcdef", "x --id=[redacted]"),
        ("/Applications/My App/Contents/x|--type=gpu", "/Applications/My App/Contents/x --type=gpu"),
    ] {
        assert_eq!(argv(given), want, "{given}");
    }
    assert_eq!(argv(&["ab"; 100].join("|")).chars().count(), 203);
    for (given, want) in [
        ("make -j16 all", "make -j16 all"),
        ("sh -lc curl -d hunter2 x", "sh -lc [redacted]"),
        ("srv --password hun ter2 --port 80", "srv --password [redacted]"),
        ("srv --password=hun ter2", "srv --password=[redacted] [redacted]"),
        ("curl X-Any: hunter2", "curl X-Any: [redacted]"),
        ("mysql -phunter2 db", "mysql -p[redacted] [redacted]"),
    ] {
        assert_eq!(redact_line(given), want, "{given}");
    }
}
