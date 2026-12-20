//! A small model of a process tree with a known true total, run through the tracker with each
//! OS's counter semantics (see `tracker`): the answer must never be above the truth, must be the
//! truth when every parent reaps its children, and when a parent does not it must be the truth or
//! carry the flag (or be a case no scan could see).

use std::collections::HashMap;
use std::sync::Mutex;

use super::tracker::Tracker;
use super::{Cpu, Detail, Mark, Row, Semantics, Source};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

#[derive(Clone, Default)]
struct Proc {
    parent: Option<usize>,
    born: u64,
    died: u64,
    user: u64,
    sys: u64,
    write: u64,
    /// Whether it waits for its children (false: SIGCHLD is ignored and the kernel reaps them).
    reaps: bool,
    // Counters, as a Linux process holds them.
    own: [u64; 3],
    cu: [u64; 2],
    w_absorbed: u64,
}

struct Model {
    procs: Vec<Proc>,
    end: u64,
}

impl Model {
    /// A random tree under a root that dies last. `reaping` is the chance (percent) a parent reaps.
    fn random(rng: &mut Rng, reaping: u64) -> Model {
        let end = 30 + rng.below(30);
        let mut procs = vec![Proc { born: 0, died: end, user: 3, sys: 2, write: 100, reaps: true, ..Proc::default() }];
        for _ in 0..rng.below(11) {
            let parent = rng.below(procs.len() as u64) as usize;
            let (pb, pd) = (procs[parent].born, procs[parent].died);
            if pd <= pb + 2 {
                continue;
            }
            let born = pb + rng.below(pd - pb - 1);
            let died = born + 1 + rng.below(pd - born - 1);
            procs.push(Proc {
                parent: Some(parent),
                born,
                died,
                user: rng.below(8),
                sys: rng.below(4),
                write: rng.below(500),
                reaps: rng.below(100) < reaping,
                ..Proc::default()
            });
        }
        Model { procs, end }
    }

    /// Advances to the end of tick `t`: everyone alive spends, then the dead are reaped.
    fn tick(&mut self, t: u64) {
        for p in &mut self.procs {
            if p.born <= t && t < p.died {
                p.own[0] += p.user;
                p.own[1] += p.sys;
                p.own[2] += p.write;
            }
        }
        // Children first, so a child's absorbed totals are in its parent's before it dies too.
        let mut dying: Vec<usize> = (0..self.procs.len()).filter(|&i| self.procs[i].died == t).collect();
        dying.sort_by_key(|&i| std::cmp::Reverse(self.procs[i].born));
        for i in dying {
            let Some(par) = self.procs[i].parent else { continue };
            if self.procs[par].reaps {
                let c = self.procs[i].clone();
                let p = &mut self.procs[par];
                p.cu[0] += c.own[0] + c.cu[0];
                p.cu[1] += c.own[1] + c.cu[1];
                p.w_absorbed += c.own[2] + c.w_absorbed;
            }
        }
    }

    fn alive(&self, i: usize, t: u64) -> bool {
        self.procs[i].born <= t && t < self.procs[i].died
    }

    fn true_cpu(&self) -> [u64; 2] {
        [self.procs.iter().map(|p| p.own[0]).sum(), self.procs.iter().map(|p| p.own[1]).sum()]
    }

    fn true_disk(&self) -> u64 {
        self.procs.iter().map(|p| p.own[2]).sum()
    }
}

/// A scan's disk readings, by pid, for the source to answer with.
struct Readings {
    io: Mutex<HashMap<i64, u64>>,
    sem: Semantics,
}

impl Source for Readings {
    fn scan(&self) -> Result<Vec<Row>, String> {
        Err("unused".into())
    }

    fn detail(&self, row: &Row) -> Detail {
        Detail { write_bytes: self.io.lock().expect("lock").get(&row.pid).map(|w| Ok(*w)), ..Detail::default() }
    }

    fn marked(&self, _: i64, _: &Mark) -> Option<bool> {
        None
    }

    fn semantics(&self) -> Semantics {
        self.sem
    }
}

struct Outcome {
    /// What a command-mode record would hold: `wait4`'s total plus the tracker's extras.
    cpu: [u64; 2],
    flagged: bool,
    disk: u64,
    /// Children that exited under a parent that did not reap them, were seen alive, and whose
    /// parent was read after they went: the cases the flag can know about.
    knowable_unreaped: bool,
    /// Any child whose parent did not reap it and used CPU.
    any_unreaped: bool,
}

fn run(model: &mut Model, scan_every: u64, sem: Semantics) -> Outcome {
    let pid = |i: usize| 100 + i as i64;
    let source = Readings { io: Mutex::new(HashMap::new()), sem };
    let mut tracker: Option<Tracker> = None;
    let mut seen_alive = vec![false; model.procs.len()];
    let mut read_at: Vec<Vec<u64>> = vec![Vec::new(); model.procs.len()];
    let mut scan_ticks: Vec<u64> = (0..=model.end).filter(|t| t % scan_every == 0).collect();
    scan_ticks.push(model.end + 1);
    for t in 0..=model.end + 1 {
        model.tick(t);
        if !scan_ticks.contains(&t) {
            continue;
        }
        let mut rows = Vec::new();
        source.io.lock().expect("lock").clear();
        for i in 0..model.procs.len() {
            if !model.alive(i, t) {
                continue;
            }
            let p = &model.procs[i];
            let ppid = p.parent.filter(|&q| model.alive(q, t)).map_or(1, pid);
            let cpu = if sem.cpu_includes_reaped_children {
                Cpu { user_ms: p.own[0], system_ms: p.own[1], child_user_ms: p.cu[0], child_system_ms: p.cu[1] }
            } else {
                Cpu { user_ms: p.own[0], system_ms: p.own[1], ..Cpu::default() }
            };
            rows.push(Row { pid: pid(i), ppid, start: 1000 + p.born * 10 + i as u64, rss_kib: 1, cpu: Some(cpu), ..Row::default() });
            let w = if sem.io_includes_reaped_children { p.own[2] + p.w_absorbed } else { p.own[2] };
            source.io.lock().expect("lock").insert(pid(i), w);
            seen_alive[i] = true;
            read_at[i].push(t);
        }
        match tracker.as_mut() {
            Some(tr) => tr.observe(&rows, &source),
            None => {
                let mut tr = Tracker::begin(pid(0), &rows, None, sem).expect("the root is alive at tick 0");
                tr.observe(&rows, &source);
                tracker = Some(tr);
            }
        }
    }
    let tracker = tracker.expect("tracker");
    let root = &model.procs[0];
    let wait4 = [root.own[0] + root.cu[0], root.own[1] + root.cu[1]];
    let (extra, flagged) = tracker.cpu_ms(false);
    let mut knowable = false;
    let mut any = false;
    for (i, c) in model.procs.iter().enumerate().skip(1) {
        let Some(par) = c.parent else { continue };
        if model.procs[par].reaps || c.own[0] + c.own[1] + c.cu[0] + c.cu[1] == 0 {
            continue;
        }
        any = true;
        // Read at a scan from the child's death on, while the parent was alive.
        let parent_read_after = read_at[par].iter().any(|&t| t >= c.died);
        knowable |= seen_alive[i] && parent_read_after;
    }
    let disk = tracker.totals().write_bytes.unwrap_or(0);
    Outcome { cpu: [wait4[0] + extra[0], wait4[1] + extra[1]], flagged, disk, knowable_unreaped: knowable, any_unreaped: any }
}

const LINUX: Semantics = Semantics { cpu_includes_reaped_children: true, io_includes_reaped_children: true };
const MACOS: Semantics = Semantics { cpu_includes_reaped_children: false, io_includes_reaped_children: false };

#[test]
fn every_parent_reaps_so_the_cpu_is_the_truth_and_nothing_is_flagged() {
    for seed in 1..400u64 {
        let mut rng = Rng(seed * 7919);
        for sem in [LINUX, MACOS] {
            let mut m = Model::random(&mut Rng(seed * 7919), 100);
            let scan_every = 1 + rng.below(4);
            let out = run(&mut m, scan_every, sem);
            assert_eq!(out.cpu, m.true_cpu(), "seed {seed} every {scan_every} {sem:?}");
            assert!(!out.flagged, "seed {seed}: a note on a complete total");
        }
    }
}

#[test]
fn disk_is_never_above_the_truth() {
    for seed in 1..600u64 {
        for (sem, reaping) in [(LINUX, 100), (LINUX, 40), (MACOS, 100), (MACOS, 40)] {
            let mut rng = Rng(seed * 104_729);
            let mut m = Model::random(&mut rng, reaping);
            let out = run(&mut m, 1 + rng.below(4), sem);
            assert!(out.disk <= m.true_disk(), "seed {seed} {sem:?} reaping {reaping}: {} > {}", out.disk, m.true_disk());
        }
    }
}

#[test]
fn disk_with_every_scan_and_reaping_parents_is_not_far_below_the_truth() {
    // Scanning at every tick, a Linux total misses at most what the root wrote in its last tick
    // and what each process did in the tick it died: never a child's whole counter.
    for seed in 1..300u64 {
        let mut rng = Rng(seed * 31);
        let mut m = Model::random(&mut rng, 100);
        let out = run(&mut m, 1, LINUX);
        let slack: u64 = m.procs.iter().map(|p| p.write).sum();
        assert!(out.disk + slack >= m.true_disk(), "seed {seed}: {} + {slack} < {}", out.disk, m.true_disk());
    }
}

#[test]
fn a_parent_that_does_not_reap_is_flagged_when_a_scan_could_tell() {
    let mut flagged_cases = 0;
    for seed in 1..800u64 {
        let mut rng = Rng(seed * 6007);
        let mut m = Model::random(&mut rng, 30);
        let out = run(&mut m, 1 + rng.below(3), LINUX);
        let truth = m.true_cpu();
        assert!(out.cpu[0] <= truth[0] && out.cpu[1] <= truth[1], "seed {seed}: {:?} above {truth:?}", out.cpu);
        if out.cpu != truth && out.knowable_unreaped {
            assert!(out.flagged, "seed {seed}: short without a note ({:?} of {truth:?})", out.cpu);
        }
        if !out.any_unreaped {
            assert_eq!(out.cpu, truth, "seed {seed}");
            assert!(!out.flagged, "seed {seed}");
        }
        flagged_cases += usize::from(out.flagged);
    }
    assert!(flagged_cases > 20, "the model never reached the case: {flagged_cases}");
}

#[test]
fn macos_adds_a_childs_disk_to_its_parents_without_taking_anything_out() {
    // A parent that wrote 60 MB and then a child that wrote 40 MB: 100 MB.
    let sem = MACOS;
    let source = Readings { io: Mutex::new(HashMap::new()), sem };
    let row = |pid, ppid, start| Row { pid, ppid, start, rss_kib: 1, cpu: Some(Cpu::default()), ..Row::default() };
    let mut tr = Tracker::begin(10, &[row(10, 1, 1)], None, sem).expect("root");
    source.io.lock().expect("lock").extend([(10, 60_000_000), (11, 40_000_000)]);
    tr.observe(&[row(10, 1, 1), row(11, 10, 2)], &source);
    source.io.lock().expect("lock").remove(&11);
    tr.observe(&[row(10, 1, 1)], &source); // the child is gone; the parent still reads 60 MB
    assert_eq!(tr.totals().write_bytes, Some(100_000_000));
}

#[test]
fn linux_subtracts_a_reaped_child_only_from_a_reading_taken_after_it_went() {
    let sem = LINUX;
    let source = Readings { io: Mutex::new(HashMap::new()), sem };
    let row = |pid, ppid, start| Row { pid, ppid, start, rss_kib: 1, cpu: Some(Cpu::default()), ..Row::default() };
    // The parent's last reading is from before it reaped the child: 10 000 + 11 000.
    let mut tr = Tracker::begin(10, &[row(10, 1, 1)], None, sem).expect("root");
    source.io.lock().expect("lock").extend([(10, 10_000), (11, 11_000)]);
    tr.observe(&[row(10, 1, 1), row(11, 10, 2)], &source);
    assert_eq!(tr.totals().write_bytes, Some(21_000));
    // The scan that finds the child gone reads the parent at 21 000: its own and the child's.
    source.io.lock().expect("lock").insert(10, 21_000);
    tr.observe(&[row(10, 1, 1)], &source);
    assert_eq!(tr.totals().write_bytes, Some(21_000), "not 32 000");
}
