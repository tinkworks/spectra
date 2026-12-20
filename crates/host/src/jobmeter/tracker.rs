//! The tree of processes that make up a job, built up from process-table scans.
//!
//! A process joins when its parent is alive in the tree, or (command mode) when it carries the
//! job's environment mark. It stays a member after it exits or is reparented, so a child that
//! exits before its parent keeps its CPU and disk in the totals, and a grandchild that outlives
//! the job (or leaves its session) is still followed.

use std::collections::{HashMap, HashSet};

use super::{Cpu, Detail, Mark, Row, Source};

/// A process in the tree, with the most each reading has been.
#[derive(Debug)]
pub(super) struct Member {
    pub pid: i64,
    pub start: u64,
    pub command: String,
    /// Index of the member whose child this was when it joined; `None` for the root and for a
    /// process that joined by its environment mark.
    parent: Option<usize>,
    /// Its parent pid at the last scan that saw it: another pid than the tracked parent's means
    /// it was reparented, and the tracked parent no longer reaps it.
    last_ppid: i64,
    pub alive: bool,
    /// Gone from the table (not a zombie waiting to be reaped).
    gone: bool,
    rss_kib: i64,
    peak_rss_kib: i64,
    cpu: Cpu,
    cpu_read: bool,
    write_bytes: Option<u64>,
    write_error: Option<String>,
}

impl Member {
    fn new(row: &Row, parent: Option<usize>) -> Member {
        Member {
            pid: row.pid,
            start: row.start,
            command: row.command.clone(),
            parent,
            last_ppid: row.ppid,
            alive: true,
            gone: false,
            rss_kib: 0,
            peak_rss_kib: 0,
            cpu: Cpu::default(),
            cpu_read: false,
            write_bytes: None,
            write_error: None,
        }
    }

    fn take(&mut self, row: &Row, d: Detail) {
        self.last_ppid = row.ppid;
        self.rss_kib = if row.zombie { 0 } else { row.rss_kib };
        self.peak_rss_kib = self.peak_rss_kib.max(d.peak_rss_kib.unwrap_or(0)).max(self.rss_kib);
        if let Some(c) = d.cpu.or(row.cpu) {
            // Never lets a reading go back: a source that reads a process mid-exit may report less.
            self.cpu = Cpu {
                user_ms: self.cpu.user_ms.max(c.user_ms),
                system_ms: self.cpu.system_ms.max(c.system_ms),
                child_user_ms: self.cpu.child_user_ms.max(c.child_user_ms),
                child_system_ms: self.cpu.child_system_ms.max(c.child_system_ms),
            };
            self.cpu_read = true;
        }
        match d.write_bytes {
            Some(Ok(n)) => self.write_bytes = Some(self.write_bytes.unwrap_or(0).max(n)),
            Some(Err(e)) => self.write_error = Some(e),
            None => {}
        }
    }

    /// CPU time the process itself and its reaped descendants used, as `[user, system]`.
    fn inclusive(&self) -> [u64; 2] {
        [self.cpu.user_ms + self.cpu.child_user_ms, self.cpu.system_ms + self.cpu.child_system_ms]
    }
}

/// What the tree has used, as far as the scans saw.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Totals {
    pub cpu_user_ms: u64,
    pub cpu_system_ms: u64,
    /// `None` when no member's CPU could be read.
    pub cpu_read: bool,
    /// `None` when no member's disk reading could be read.
    pub write_bytes: Option<u64>,
    /// Members with a disk reading, and those without; the last error for the latter.
    pub write_readable: usize,
    pub write_unreadable: usize,
    pub write_error: Option<String>,
    pub peak_process_rss_kib: i64,
}

pub(super) struct Tracker {
    members: Vec<Member>,
    index: HashMap<(i64, u64), usize>,
    /// Processes already found not to carry the mark, so each is read once.
    rejected: HashSet<(i64, u64)>,
    mark: Option<Mark>,
    root: usize,
    /// The most resident memory summed over the live members at one scan.
    pub peak_sum_kib: i64,
    pub peak_processes: i64,
    pub root_state: RootState,
}

/// What the last scan said about the job's own process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RootState {
    Alive,
    /// Exited, waiting to be reaped.
    Zombie,
    Gone,
}

impl Tracker {
    /// A tree rooted at `pid`, which `rows` must hold.
    pub fn begin(pid: i64, rows: &[Row], mark: Option<Mark>) -> Option<Tracker> {
        let row = rows.iter().find(|r| r.pid == pid)?;
        let mut t = Tracker {
            members: vec![Member::new(row, None)],
            index: HashMap::from([((row.pid, row.start), 0)]),
            rejected: HashSet::new(),
            mark,
            root: 0,
            peak_sum_kib: 0,
            peak_processes: 0,
            root_state: RootState::Alive,
        };
        t.members[0].last_ppid = row.ppid;
        Some(t)
    }

    pub fn root(&self) -> &Member {
        &self.members[self.root]
    }

    pub fn seen(&self) -> usize {
        self.members.len()
    }

    pub fn survivors(&self) -> usize {
        self.members.iter().enumerate().filter(|(i, m)| *i != self.root && m.alive).count()
    }

    /// Folds one scan in: who is alive, who joined, what each has read.
    pub fn observe(&mut self, rows: &[Row], source: &dyn Source) {
        let by_pid: HashMap<i64, &Row> = rows.iter().map(|r| (r.pid, r)).collect();
        self.refresh_liveness(&by_pid);
        self.grow(rows, source);
        let mut sum = 0;
        let mut alive = 0;
        for m in &mut self.members {
            let Some(row) = by_pid.get(&m.pid).filter(|r| r.start == m.start) else { continue };
            let detail = if row.zombie { Detail::default() } else { source.detail(row) };
            m.take(row, detail);
            if m.alive {
                sum += m.rss_kib;
                alive += 1;
            }
        }
        self.peak_sum_kib = self.peak_sum_kib.max(sum);
        self.peak_processes = self.peak_processes.max(alive);
        let root = &self.members[self.root];
        self.root_state = match (root.alive, root.gone) {
            (true, _) => RootState::Alive,
            (false, false) => RootState::Zombie,
            (false, true) => RootState::Gone,
        };
    }

    fn refresh_liveness(&mut self, by_pid: &HashMap<i64, &Row>) {
        for m in &mut self.members {
            let row = by_pid.get(&m.pid).filter(|r| r.start == m.start);
            m.gone = row.is_none();
            m.alive = row.is_some_and(|r| !r.zombie);
        }
    }

    /// Adds every process whose parent is alive in the tree, and every process that carries the
    /// mark with whatever is beneath it. A child can come before its parent in the table, so the
    /// children are indexed by parent first.
    fn grow(&mut self, rows: &[Row], source: &dyn Source) {
        let mut children: HashMap<i64, Vec<&Row>> = HashMap::new();
        for r in rows {
            children.entry(r.ppid).or_default().push(r);
        }
        let mut queue: Vec<usize> = self.members.iter().enumerate().filter(|(_, m)| m.alive).map(|(i, _)| i).collect();
        self.adopt_below(&mut queue, &children);
        for row in rows {
            if !self.index.contains_key(&(row.pid, row.start)) && self.carries_mark(row, source) {
                self.add(row, None);
                queue.push(self.members.len() - 1);
                self.adopt_below(&mut queue, &children);
            }
        }
    }

    /// Adds the children of each member in `queue`, and theirs in turn.
    fn adopt_below(&mut self, queue: &mut Vec<usize>, children: &HashMap<i64, Vec<&Row>>) {
        while let Some(parent) = queue.pop() {
            let Some(kids) = children.get(&self.members[parent].pid) else { continue };
            for row in kids {
                if self.index.contains_key(&(row.pid, row.start)) {
                    continue;
                }
                self.add(row, Some(parent));
                if !row.zombie {
                    queue.push(self.members.len() - 1);
                }
            }
        }
    }

    fn add(&mut self, row: &Row, parent: Option<usize>) {
        let mut m = Member::new(row, parent);
        m.alive = !row.zombie;
        self.index.insert((row.pid, row.start), self.members.len());
        self.members.push(m);
    }

    /// Only a process that started after the job's root can have inherited its environment.
    fn carries_mark(&mut self, row: &Row, source: &dyn Source) -> bool {
        let Some(mark) = &self.mark else { return false };
        let key = (row.pid, row.start);
        if row.zombie || row.start < self.members[self.root].start || self.rejected.contains(&key) {
            return false;
        }
        if source.marked(row.pid, mark) == Some(true) {
            return true;
        }
        self.rejected.insert(key);
        false
    }

    pub fn totals(&self) -> Totals {
        let mut t = Totals { peak_process_rss_kib: self.members.iter().map(|m| m.peak_rss_kib).max().unwrap_or(0), ..Totals::default() };
        for m in &self.members {
            if m.write_bytes.is_some() {
                t.write_readable += 1;
            } else {
                t.write_unreadable += 1;
                t.write_error = m.write_error.clone().or(t.write_error.take());
            }
            t.cpu_read |= m.cpu_read;
        }
        t.write_bytes = (t.write_readable > 0).then(|| self.disk_bytes());
        t
    }

    /// Bytes written by the whole tree. The kernel adds a reaped child's I/O to its parent's
    /// `/proc/<pid>/io`, so a parent's reading already holds the children it reaped: those are
    /// subtracted from it before the children's own readings are added back, as CPU is.
    fn disk_bytes(&self) -> u64 {
        let n = self.members.len();
        let mut children = vec![0u64; n];
        let mut gone_children = vec![0u64; n];
        let mut out = 0u64;
        for i in (0..n).rev() {
            let m = &self.members[i];
            let total = m.write_bytes.unwrap_or(0).saturating_sub(gone_children[i]) + children[i];
            match self.attached_to(i) {
                Some(p) => {
                    children[p] += total;
                    if m.gone {
                        gone_children[p] += total;
                    }
                }
                None => out += total,
            }
        }
        out
    }

    /// Alive members, the root first when it is one: the processes a signal for the job goes to.
    pub fn alive_pids(&self) -> Vec<i64> {
        self.members.iter().filter(|m| m.alive).map(|m| m.pid).collect()
    }

    /// CPU time of the members that the root's own `wait4` cannot have counted: those no longer
    /// attached to a tracked parent, with everything beneath them. In follow mode (no `wait4`)
    /// pass `include_root`.
    pub fn cpu_ms(&self, include_root: bool) -> ([u64; 2], usize) {
        let n = self.members.len();
        let mut child_sum = vec![[0u64; 2]; n];
        let mut reaped_incl = vec![[0u64; 2]; n];
        let mut out = [0u64; 2];
        let mut unaccounted = 0;
        // A child joins after its parent, so walking backwards finishes every child first.
        for i in (0..n).rev() {
            let m = &self.members[i];
            let own = [m.cpu.user_ms, m.cpu.system_ms];
            let reaped_children = [m.cpu.child_user_ms, m.cpu.child_system_ms];
            // What its reaped children used and the scans did not see them use.
            let unseen = [0, 1].map(|k| reaped_children[k].saturating_sub(reaped_incl[i][k]));
            // Children that exited and used CPU, with their parent's reaped time short of it: the
            // parent did not reap them (a double fork, or SIGCHLD ignored).
            if (0..2).any(|k| reaped_incl[i][k] > reaped_children[k]) {
                unaccounted += 1;
            }
            let total = [0, 1].map(|k| own[k] + unseen[k] + child_sum[i][k]);
            match self.attached_to(i) {
                Some(p) => {
                    for k in 0..2 {
                        child_sum[p][k] += total[k];
                        if m.gone {
                            reaped_incl[p][k] += m.inclusive()[k];
                        }
                    }
                }
                None if i == self.root && !include_root => {}
                None => {
                    for k in 0..2 {
                        out[k] += total[k];
                    }
                }
            }
        }
        (out, unaccounted)
    }

    /// The tracked parent of member `i`, while that parent is still the one that reaps it.
    fn attached_to(&self, i: usize) -> Option<usize> {
        let m = &self.members[i];
        m.parent.filter(|&p| self.members[p].pid == m.last_ppid)
    }
}
