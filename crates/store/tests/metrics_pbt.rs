//! metrics: the per-pid ring buffer (stateful), its aggregates, the collector's flush/commit and
//! the `ps` sample-line parser.
use std::collections::VecDeque;

use spectra_base::gojson::GoTime;
use spectra_store::metrics::{Collector, DEFAULT_RETAIN_WINDOW, MAX_SAMPLES, RingBuffer, Sample, parse_sample_line};
use tear_pbt::prelude::*;

fn at(secs: i64) -> GoTime {
    GoTime::parse_rfc3339(&format!("2026-01-01T{:02}:{:02}:{:02}Z", secs / 3600, secs / 60 % 60, secs % 60)).expect("valid time")
}

const WINDOW_SECS: i64 = DEFAULT_RETAIN_WINDOW.0 / 1_000_000_000;

#[derive(Clone, Debug)]
enum Op {
    /// Advance the clock by this many seconds (may be negative: a wall-clock jump back) and add
    /// `count` samples at the new time.
    Add {
        step: i64,
        count: usize,
        rss: i64,
    },
    Recent(i64),
}

fn ops() -> Gen<Vec<Op>> {
    let add = gens::tuple((
        gens::frequency([
            (6, gens::i64_range(0..=20)),
            (2, gens::i64_range(500..=2000)),
            // About a window: what a clock step back left out of order is partly too old by now.
            (2, gens::i64_range(WINDOW_SECS - 60..=WINDOW_SECS + 60)),
            (2, gens::i64_range(-120..=-1)),
        ]),
        gens::frequency([(8, gens::usize_range(1..=3)), (3, gens::usize_range(200..=1200))]),
        gens::i64_range(0..=1000),
    ))
    .map(|(step, count, rss)| Op::Add { step, count, rss });
    let recent = gens::i64_range(-1..=2000).map(Op::Recent);
    gens::vec(gens::frequency([(5, add), (1, recent)]), 0..=40)
}

/// Model: drop from the front while full or older than the window relative to the new sample,
/// then append.
fn model_add(model: &mut VecDeque<Sample>, s: Sample) {
    let cutoff = s.taken_at.instant.as_second() - WINDOW_SECS;
    while model.front().is_some_and(|f| model.len() >= MAX_SAMPLES || f.taken_at.instant.as_second() < cutoff) {
        model.pop_front();
    }
    model.push_back(s);
}

/// Gives a ring buffer, a collector and the model the same samples as they come, and compares
/// contents, order, capacity bounds and `recent` along the way. `label` hears what the run
/// reached. Returns the samples held at the end.
fn check_against_model(ops: Vec<Op>, mut label: impl FnMut(&'static str)) -> Vec<Sample> {
    let mut rb = RingBuffer::new();
    let c = Collector::new();
    let mut model: VecDeque<Sample> = VecDeque::new();
    let mut now = 0i64;
    let mut seq = 0i64;
    for op in ops {
        match op {
            Op::Add { step, count, rss } => {
                now = (now + step).max(0);
                for _ in 0..count {
                    seq += 1;
                    let s = Sample { taken_at: at(now), pid: 1, rss_kib: rss + seq, cpu_pct: 0.5, vsize_kib: seq };
                    model_add(&mut model, s);
                    rb.add(s);
                    c.add(s);
                }
                if model.len() == MAX_SAMPLES {
                    label("hit the count cap");
                }
                if model.iter().any(|m| m.taken_at.instant.as_second() < at(now).instant.as_second() - WINDOW_SECS) {
                    label("holds samples older than the window");
                }
            }
            Op::Recent(limit) => {
                let n = model.len();
                let k = if limit > 0 && (limit as usize) < n { limit as usize } else { n };
                let want: Vec<Sample> = model.iter().skip(n - k).copied().collect();
                prop_assert_eq!(c.recent(1, limit).unwrap_or_default(), want);
            }
        }
        prop_assert_eq!(rb.len(), model.len());
        prop_assert!(rb.capacity() >= rb.len() && rb.capacity() <= MAX_SAMPLES);
        let want: Vec<Sample> = model.iter().copied().collect();
        prop_assert_eq!(rb.samples(), want);
    }
    rb.samples()
}

#[tear_pbt::test]
fn ring_buffer_matches_model() {
    property(ops(), |cx, ops| {
        check_against_model(ops, |l| cx.collect(l));
    })
    .show_stats(true)
    .check();
}

/// Regression for #1387. The clock goes back a second after the first sample. When the samples
/// behind it get too old, it is not, so they stay with it; then the count cap drops it alone.
/// The test used to add what the buffer held to a new collector, which found them too old.
#[test]
fn samples_after_a_clock_step_back_stay_until_they_are_oldest() {
    let add = |step, count| Op::Add { step, count, rss: 0 };
    let ops = vec![add(1, 1), add(-1, 1), add(0, 464), add(0, 497), add(0, 836), add(1801, 1), add(-1, 1), Op::Recent(0)];
    let held = check_against_model(ops, |_| ());
    // All 1,801 but the first, by the number each was given, in the order they came.
    assert_eq!(held.iter().map(|s| s.vsize_kib).collect::<Vec<_>>(), (2..=1801).collect::<Vec<_>>());
    assert_eq!([held[0], held[1797], held[1798], held[1799]].map(|s| s.taken_at), [at(0), at(0), at(1801), at(1800)]);
}

/// Aggregates partition the samples by minute: counts add up, avg lies between the minute's
/// min and max, and the minutes are distinct and in order.
#[tear_pbt::test]
fn aggregates_partition_samples() {
    let samples = gens::vec(gens::tuple((gens::i64_range(0..=400), gens::i64_range(-5..=1_000_000), gens::f64_range(0.0..=800.0))), 0..=30);
    property(samples, |_cx, v| {
        let mut rb = RingBuffer::new();
        let mut v = v;
        v.sort_by_key(|x| x.0);
        for (t, rss, cpu) in &v {
            rb.add(Sample { taken_at: at(*t), pid: 7, rss_kib: *rss, cpu_pct: *cpu, vsize_kib: 0 });
        }
        let aggs = rb.aggregate();
        prop_assert_eq!(aggs.iter().map(|a| a.sample_count).sum::<i64>(), v.len() as i64);
        prop_assert!(aggs.windows(2).all(|w| w[0].minute_at.instant < w[1].minute_at.instant));
        for a in &aggs {
            let m = a.minute_at.instant.as_second();
            prop_assert_eq!(m % 60, 0);
            let in_min: Vec<_> = v.iter().filter(|x| at(x.0).instant.as_second() / 60 * 60 == m).collect();
            prop_assert_eq!(in_min.len() as i64, a.sample_count);
            let lo = in_min.iter().map(|x| x.1).min().expect("ok");
            let hi = in_min.iter().map(|x| x.1).max().expect("ok");
            prop_assert!(lo <= a.avg_rss_kib && a.avg_rss_kib <= hi, "{a:?} not in {lo}..={hi}");
            prop_assert!(a.max_rss_kib == hi.max(0), "{a:?} max vs {hi}");
            let cmax = in_min.iter().map(|x| x.2).fold(0.0, f64::max);
            prop_assert!(a.avg_cpu_pct <= cmax + 1e-9 && a.max_cpu_pct == cmax);
        }
    })
    .check();
}

/// Flush/commit as a sequence: a committed flush returns only its last minute again next time
/// (it may have been partial), an uncommitted one returns the same aggregates again.
#[tear_pbt::test]
fn flush_commit_sequence() {
    let steps = gens::vec(gens::tuple((gens::i64_range(0..=150), gens::usize_range(0..=3), gens::bool())), 1..=12);
    property(steps, |cx, steps| {
        let c = Collector::new();
        let mut now = 0i64;
        let mut last: Option<Vec<_>> = None;
        for (step, adds, commit) in steps {
            for _ in 0..adds {
                now += step / 3 + 1;
                c.add(Sample { taken_at: at(now), pid: 3, rss_kib: 10, cpu_pct: 1.0, vsize_kib: 0 });
            }
            let (aggs, com) = c.flush_aggregates(at(now).instant, DEFAULT_RETAIN_WINDOW);
            if let Some(prev) = last.as_ref().filter(|_| adds == 0) {
                prop_assert_eq!(&aggs, prev, "uncommitted flush must repeat");
            }
            if commit {
                com.commit();
                let (again, com2) = c.flush_aggregates(at(now).instant, DEFAULT_RETAIN_WINDOW);
                drop(com2);
                cx.collect(if aggs.len() > 1 { "multi-minute" } else { "single" });
                prop_assert!(again.len() <= 1, "after commit: {again:?}");
                if let (Some(a), Some(b)) = (again.first(), aggs.last()) {
                    prop_assert_eq!(a, b);
                }
                last = None;
            } else {
                drop(com);
                last = Some(aggs);
            }
        }
    })
    .check();
}

#[tear_pbt::test]
fn sample_line_round_trips_and_never_panics() {
    property(
        (
            gens::i64_range(-3..=i64::MAX),
            gens::i64_range(i64::MIN..=i64::MAX),
            gens::i64_range(0..=1 << 40),
            gens::u64_range(0..=9999),
            gens::usize_range(1..=4),
        ),
        |_cx, (pid, rss, vsz, cpu10, pad)| {
            let sp = " ".repeat(pad);
            let line = format!("{sp}{pid}{sp}{rss}{sp}{vsz}{sp}{}.{}", cpu10 / 10, cpu10 % 10);
            let got = parse_sample_line(&line, at(0));
            if pid <= 0 {
                prop_assert!(got.is_none());
            } else {
                let s = got.expect("valid line");
                prop_assert_eq!((s.pid, s.rss_kib, s.vsize_kib), (pid, rss, vsz));
                prop_assert!((s.cpu_pct - cpu10 as f64 / 10.0).abs() < 1e-9);
            }
        },
    )
    .check();
    let junk = gens::string_of(gens::constant_from(['1', '-', ' ', '.', 'e', 'x', '9', '\t', 'é']), 0..=24);
    property(junk, |_cx, s| {
        let _ = parse_sample_line(&s, at(0));
    })
    .check();
}
