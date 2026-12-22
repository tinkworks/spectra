//! procstorm: the new-process rate from pids, and what is shown of command lines.
use jiff::Timestamp;
use spectra_host::outline::{Program, outline};
use spectra_host::procstorm::{DARWIN_PID_CYCLE, Proc, Reading, Thresholds, assess};
use tear_pbt::prelude::*;

/// Processes start at a steady rate and all but every `keep`th end: the rate read from the ones
/// left is the true one, wherever in the pid counter the window lies.
#[tear_pbt::test]
fn the_rate_is_the_true_one_whatever_ended() {
    property(
        gens::tuple((gens::i64_range(1..=8_000), gens::i64_range(1..=20), gens::i64_range(0..=DARWIN_PID_CYCLE - 1))),
        |_cx, (per_sec, keep, first)| {
            let now = Timestamp::from_second(1_800_000_000).expect("now");
            let started = per_sec * 6;
            let mut procs: Vec<Proc> = (0..=started)
                .filter(|i| *i == 0 || (started - i) % keep == 0)
                .map(|i| Proc {
                    pid: (first + i) % DARWIN_PID_CYCLE + 100,
                    ppid: 1,
                    pgid: 7,
                    uid: 501,
                    command: "sh".into(),
                    start: Timestamp::from_nanosecond(now.as_nanosecond() - i128::from(started - i) * 1_000_000_000 / i128::from(per_sec))
                        .ok(),
                })
                .collect();
            // Enough of them for a storm at any rate.
            let last = procs.last().expect("one").clone();
            procs.extend((0..600).map(|_| last.clone()));
            let r =
                Reading { procs: &procs, now, cpus: 1, system_pct: None, measured_rate: None, pid_cycle: DARWIN_PID_CYCLE, user_limit: 0 };
            let t = Thresholds { processes: 100, ..Thresholds::default() };
            let got = assess(&r, &t).expect("a storm").storm.new_per_sec;
            prop_assert!((got - per_sec as f64).abs() <= 1.0, "{got} of {per_sec}");
        },
    )
    .check();
}

/// A secret passed in any of the usual ways never comes out, and other text never makes it panic.
#[tear_pbt::test]
fn no_secret_comes_out() {
    let ways: Vec<fn(&str) -> Vec<String>> = vec![
        |s| vec!["--user".into(), format!("me:{s}")],
        |s| vec!["--data".into(), format!("user=me&password={s}")],
        |s| vec!["-d".into(), format!("{{\"user\":\"me\",\"password\":\"{s}\"}}")],
        |s| vec!["--set".into(), format!("a=x,db.password={s}")],
        |s| vec![format!("Server=db;User=x;Password={s}")],
        |s| vec![format!("--from-literal=password={s}")],
        |s| vec!["--key".into(), format!("/{s}")],
        |s| vec![format!("-p{s}")],
        |s| vec![format!("https://me:{s}@host/path")],
        |s| vec![format!("/path?sig={s}")],
        |s| vec!["passphrase".into(), s.into()],
        |s| vec![s.into()],
    ];
    let last = i64::try_from(ways.len()).expect("few") - 1;
    property(
        gens::tuple((
            gens::i64_range(0..=last),
            gens::constant_from(["curl", "git", "cargo", "/usr/bin/git", "sh"]),
            gens::i64_range(100_000..=999_999),
            gens::string_of(gens::constant_from(['a', '-', '=', ':', '/', '.', ' ', '\u{e9}', '1']), 0..=24),
        )),
        |_cx, (way, program, n, noise)| {
            let secret = format!("Zq{n}");
            let mut argv = vec![program.to_string()];
            argv.extend(noise.split(' ').map(str::to_string));
            argv.extend(ways[usize::try_from(way).expect("small")](&secret));
            let shown = outline(&Program::from_kernel("comm"), &argv);
            prop_assert!(!shown.contains(&secret), "{argv:?} came out as {shown}");
            argv[0] = format!("title {secret}");
            prop_assert!(!outline(&Program::from_kernel("comm"), &argv).contains(&secret));
        },
    )
    .check();
}
