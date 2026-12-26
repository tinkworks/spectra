//! A small model of a process tree with a known true total, run through the tracker with each
//! OS's counter semantics (see `tracker`): the answer must never be above the truth, must be the
//! truth when every parent reaps its children, and when a parent does not it must be the truth or
//! carry the flag (or be a case no scan could see).

use std::collections::HashMap;
use std::sync::Mutex;

use super::tracker::Tracker;
use super::{Cpu, Detail, Mark, Marked, Row, Semantics, Source};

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
            // Half the processes are born right after their parent and half are short-lived: the
            // ones a scan sees only once, and the ones reaped between its two reads.
            let born = if rng.below(2) == 0 { pb + rng.below(3).min(pd - pb - 2) } else { pb + rng.below(pd - pb - 1) };
            let mut died = born + 1 + rng.below(pd - born - 1);
            if rng.below(2) == 0 {
                died = died.min(born + 1 + rng.below(3));
            }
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

    fn marked(&self, _: i64, _: &Mark) -> Marked {
        Marked::Unreadable
    }

    fn semantics(&self) -> Semantics {
        self.sem
    }
}

struct Outcome {
    /// What a command-mode record would hold: `wait4`'s total plus the tracker's extras.
    cpu: [u64; 2],
    flagged: bool,
    /// What a record that follows the root's pid would hold: the samples alone.
    followed: [u64; 2],
    disk: u64,
    /// Children that exited under a parent that did not reap them, were seen alive, and whose
    /// parent was read after they went: the cases the flag can know about.
    knowable_unreaped: bool,
    /// Any child whose parent did not reap it and used CPU.
    any_unreaped: bool,
}

/// Runs the tracker over scans taken the way the code takes them: the table first, listing each
/// process at the moment it is read (a later pid may be read a tick after an earlier one, so a
/// child can be listed gone after its parent was read without it), and only then each listed
/// process's `io`, a tick or two later. `scan_every` is at least 3 ticks so the order is visible.
fn run(model: &mut Model, rng: &mut Rng, scan_every: u64, sem: Semantics) -> Outcome {
    let pid = |i: usize| 100 + i as i64;
    // The state after every tick, so a scan can read different processes at different moments.
    let mut states: Vec<Vec<Proc>> = Vec::new();
    for t in 0..=model.end + 6 {
        model.tick(t);
        states.push(model.procs.clone());
    }
    let alive_at = |u: u64, i: usize| states[u as usize][i].born <= u && u < states[u as usize][i].died;
    let source = Readings { io: Mutex::new(HashMap::new()), sem };
    let mut tracker: Option<Tracker> = None;
    let every = scan_every.max(3);
    let mut scan_ticks: Vec<u64> = (0..=model.end).filter(|t| t % every == 0).collect();
    scan_ticks.push(model.end + 1);
    let n = model.procs.len();
    let mut listed: Vec<Vec<bool>> = vec![Vec::new(); n];
    // The most CPU a process (with its reaped children) was seen to have used.
    let mut seen_used = vec![0u64; n];
    for &t in &scan_ticks {
        let cut = rng.below(n as u64 + 1) as usize;
        let mut rows = Vec::new();
        let mut io = source.io.lock().expect("lock");
        io.clear();
        // What the code does first: read the known processes' `io`, now, before the table.
        let mut early = HashMap::new();
        for known in tracker.as_ref().map(Tracker::known_rows).unwrap_or_default() {
            let i = (known.pid - 100) as usize;
            if alive_at(t, i) {
                let q = &states[t as usize][i];
                let w = if sem.io_includes_reaped_children { q.own[2] + q.w_absorbed } else { q.own[2] };
                early.insert((known.pid, known.start), Detail { write_bytes: Some(Ok(w)), ..Detail::default() });
            }
        }
        for i in 0..n {
            // Read in pid order: the first `cut` processes now, the rest a tick later.
            let u = if i < cut { t } else { t + 1 };
            let here = alive_at(u, i);
            listed[i].push(here);
            if !here {
                continue;
            }
            let p = &states[u as usize][i];
            seen_used[i] = seen_used[i].max(p.own[0] + p.own[1] + p.cu[0] + p.cu[1]);
            let ppid = p.parent.filter(|&q| alive_at(u, q)).map_or(1, pid);
            let cpu = if sem.cpu_includes_reaped_children {
                Cpu { user_ms: p.own[0], system_ms: p.own[1], child_user_ms: p.cu[0], child_system_ms: p.cu[1] }
            } else {
                Cpu { user_ms: p.own[0], system_ms: p.own[1], ..Cpu::default() }
            };
            rows.push(Row { pid: pid(i), ppid, start: 1000 + p.born * 10 + i as u64, rss_kib: 1, cpu: Some(cpu), ..Row::default() });
            // Then the `io` file, two ticks on: gone by then means unreadable.
            if alive_at(t + 2, i) {
                let q = &states[(t + 2) as usize][i];
                io.insert(pid(i), if sem.io_includes_reaped_children { q.own[2] + q.w_absorbed } else { q.own[2] });
            }
        }
        drop(io);
        match tracker.as_mut() {
            Some(tr) => tr.observe(&rows, &mut early, &source),
            None => {
                let mut tr = Tracker::begin(pid(0), &rows, None, sem).expect("the root is listed at tick 0");
                tr.observe(&rows, &mut Default::default(), &source);
                tracker = Some(tr);
            }
        }
    }
    let tracker = tracker.expect("tracker");
    let root = &model.procs[0];
    let wait4 = [root.own[0] + root.cu[0], root.own[1] + root.cu[1]];
    let (extra, flagged) = tracker.cpu_ms(false);
    let (mut knowable, mut any) = (false, false);
    for (i, c) in model.procs.iter().enumerate().skip(1) {
        let Some(par) = c.parent else { continue };
        if model.procs[par].reaps || c.own[0] + c.own[1] + c.cu[0] + c.cu[1] == 0 {
            continue;
        }
        any = true;
        // The first scan that did not list it after one that did, and a later scan that listed
        // its parent: the only case the parent's reading can show it was not reaped.
        // It joins the tree at the first scan that lists it with its parent.
        let joined = (0..listed[i].len()).find(|&s| listed[i][s] && listed[par][s]);
        let first_gone = joined.and_then(|f| listed[i][f..].iter().position(|&l| !l).map(|g| g + f));
        // A sibling the scans never listed may have been reaped into the same counter, which
        // hides a parent that did not reap this one: not a case the note can know about.
        let siblings_seen =
            model.procs.iter().enumerate().filter(|(j, q)| q.parent == Some(par) && *j != i).all(|(j, _)| listed[j].iter().any(|&l| l));
        knowable |= seen_used[i] > 0 && siblings_seen && first_gone.is_some_and(|g| listed[par].iter().skip(g + 1).any(|&l| l));
    }
    let disk = tracker.totals().write_bytes.unwrap_or(0);
    Outcome {
        cpu: [wait4[0] + extra[0], wait4[1] + extra[1]],
        flagged,
        followed: tracker.cpu_ms(true).0,
        disk,
        knowable_unreaped: knowable,
        any_unreaped: any,
    }
}

const LINUX: Semantics =
    Semantics { cpu_includes_reaped_children: true, io_includes_reaped_children: true, spawn_shares_memory: true, rss_slack_kib: 1024 };
const MACOS: Semantics =
    Semantics { cpu_includes_reaped_children: false, io_includes_reaped_children: false, spawn_shares_memory: false, rss_slack_kib: 0 };

#[test]
fn every_parent_reaps_so_the_cpu_is_the_truth_and_nothing_is_flagged() {
    for seed in 1..400u64 {
        let mut rng = Rng(seed * 7919);
        for sem in [LINUX, MACOS] {
            let mut m = Model::random(&mut Rng(seed * 7919), 100);
            let scan_every = 1 + rng.below(4);
            let out = run(&mut m, &mut rng, scan_every, sem);
            assert_eq!(out.cpu, m.true_cpu(), "seed {seed} every {scan_every} {sem:?}");
            assert!(!out.flagged, "seed {seed}: a note on a complete total");
        }
    }
}

#[test]
fn the_cpu_of_a_followed_pid_is_never_above_the_truth() {
    for seed in 1..600u64 {
        for (sem, reaping) in [(LINUX, 100), (LINUX, 40), (MACOS, 100), (MACOS, 40)] {
            let mut rng = Rng(seed * 15_485_863);
            let mut m = Model::random(&mut rng, reaping);
            let every = 1 + rng.below(4);
            let (got, truth) = (run(&mut m, &mut rng, every, sem).followed, m.true_cpu());
            assert!(got[0] <= truth[0] && got[1] <= truth[1], "seed {seed} {sem:?} reaping {reaping}: {got:?} above {truth:?}");
        }
    }
}

#[test]
fn disk_is_never_above_the_truth() {
    for seed in 1..600u64 {
        for (sem, reaping) in [(LINUX, 100), (LINUX, 40), (MACOS, 100), (MACOS, 40)] {
            let mut rng = Rng(seed * 104_729);
            let mut m = Model::random(&mut rng, reaping);
            let every = 1 + rng.below(4);
            let out = run(&mut m, &mut rng, every, sem);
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
        let out = run(&mut m, &mut rng, 1, LINUX);
        let slack: u64 = m.procs.iter().map(|p| p.write * 6).sum();
        assert!(out.disk + slack >= m.true_disk(), "seed {seed}: {} + {slack} < {}", out.disk, m.true_disk());
    }
}

#[test]
fn a_parent_that_does_not_reap_is_flagged_when_a_scan_could_tell() {
    let mut flagged_cases = 0;
    for seed in 1..800u64 {
        let mut rng = Rng(seed * 6007);
        let mut m = Model::random(&mut rng, 30);
        let every = 1 + rng.below(3);
        let out = run(&mut m, &mut rng, every, LINUX);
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
    tr.observe(&[row(10, 1, 1), row(11, 10, 2)], &mut Default::default(), &source);
    source.io.lock().expect("lock").remove(&11);
    tr.observe(&[row(10, 1, 1)], &mut Default::default(), &source); // the child is gone; the parent still reads 60 MB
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
    tr.observe(&[row(10, 1, 1), row(11, 10, 2)], &mut Default::default(), &source);
    assert_eq!(tr.totals().write_bytes, Some(21_000));
    // The scan that finds the child gone reads the parent at 21 000: its own and the child's.
    source.io.lock().expect("lock").insert(10, 21_000);
    tr.observe(&[row(10, 1, 1)], &mut Default::default(), &source);
    assert_eq!(tr.totals().write_bytes, Some(21_000), "not 32 000");
}
