//! The tree of processes that make up a job, built up from process-table scans.
//!
//! A process joins when its parent is alive in the tree, or (command mode) when it carries the
//! job's environment mark. It stays a member after it exits or is reparented, so a child that
//! exits before its parent keeps its CPU and disk in the totals, and a grandchild that outlives
//! the job (or leaves its session) is still followed.
//!
//! What each counter holds, and when (the rules below are derived from this, nothing else):
//!
//! - Linux `/proc/<pid>/stat` `utime`/`stime`: the process's own CPU time, all its threads.
//!   `cutime`/`cstime`: the CPU time of children the process has *waited for*, each child's own time
//!   plus its reaped descendants', added at the moment of the wait. A child that is only a zombie,
//!   or whose parent ignores SIGCHLD (the kernel reaps it for the parent and adds nothing), is not in
//!   them.
//! - Linux `/proc/<pid>/io` `write_bytes`: the process's own writes *plus* the same counter of every
//!   child it has waited for, merged in one number, added at the moment of the wait.
//! - macOS `proc_pid_rusage` `ri_user_time`/`ri_system_time` and `ri_diskio_byteswritten`: the
//!   process's own only. A reaped child's is not added to its parent's reading.
//!
//! So a Linux parent's reading taken *after* a child was gone holds that child (when the parent
//! reaped it), and one taken *before* does not. The rules: a child is taken out of a parent's reading
//! only from a reading taken after the child was gone, and for disk never by more than the reading
//! grew since before it went; on macOS nothing is taken out. A child whose parent's reaped-children
//! CPU, read after the child was gone, is below what the child was seen to use was not reaped by it.
//! Every figure is then a lower bound, and the tests (`tests::model`) check that against trees with a
//! known total.

use std::collections::{HashMap, HashSet};

use super::{Cpu, Detail, Mark, Marked, Row, Semantics, Source};

type Early = HashMap<(i64, u64), Detail>;

/// A process in the tree, with the most each reading has been.
#[derive(Debug)]
pub(super) struct Member {
    pub pid: i64,
    pub start: u64,
    pub command: String,
    /// Index of the member whose child this was when it joined, or that joined after it (see
    /// `link_late_parents`); `None` for the root and for a process that joined by its environment
    /// mark and whose parent is not in the tree.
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
    /// The reading before `write_bytes`: from an earlier scan.
    w_prev: Option<u64>,
    /// Whether the latest reading was taken before its scan's table (see [`super::Scan::early`]).
    w_early: bool,
    write_error: Option<String>,
    /// The row of the last scan that listed it.
    last_row: Row,
    /// The scan that last read this process.
    read_scan: u32,
    /// The first scan that did not list it.
    gone_scan: Option<u32>,
    /// Its tracked parent's disk reading from before the scan that found it gone.
    parent_w_before: Option<u64>,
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
            w_prev: None,
            w_early: false,
            write_error: None,
            last_row: row.clone(),
            read_scan: 0,
            gone_scan: None,
            parent_w_before: None,
        }
    }

    fn take(&mut self, row: &Row, d: Detail, scan: u32, early: bool) {
        self.read_scan = scan;
        self.last_row = row.clone();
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
            Some(Ok(n)) => {
                self.w_prev = self.write_bytes;
                self.w_early = early;
                self.write_bytes = Some(self.write_bytes.unwrap_or(0).max(n));
            }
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
    /// Processes already found not to carry the mark, or whose mark cannot be read, so each is
    /// read once.
    rejected: HashSet<(i64, u64)>,
    mark: Option<Mark>,
    root: usize,
    /// Whether the root's memory is known to be its own: a scan has shown it after its exec, or
    /// it never held this process's.
    root_owns_memory: bool,
    /// The most resident memory summed over the live members at one scan.
    pub peak_sum_kib: i64,
    pub peak_processes: i64,
    pub root_state: RootState,
    /// Candidates the last look could not tell the mark of yet: asked again at the next.
    pending: HashSet<(i64, u64)>,
    /// Candidates that exited, or became zombies, before their mark could be told.
    unresolved_gone: usize,
    sem: Semantics,
    scan: u32,
}

/// The readings of a command that no earlier scan showed after its exec, with only the memory that
/// is surely its own: none before the exec. After it, what `status` says when it is read later than
/// `row`; `row` itself can hold the memory from before the exec beside the flags from after it, so
/// it counts up to that. `early`: `detail` was read before `row`.
fn without_the_starters_memory(row: &Row, mut detail: Detail, early: bool, source: &dyn Source) -> (Row, Detail) {
    if row.pre_exec {
        detail.peak_rss_kib = None;
    } else if early {
        detail.peak_rss_kib = source.detail(row).peak_rss_kib;
    }
    let rss_kib = row.rss_kib.min(detail.peak_rss_kib.unwrap_or(0));
    (Row { rss_kib, ..row.clone() }, detail)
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
    pub fn begin(pid: i64, rows: &[Row], mark: Option<Mark>, sem: Semantics) -> Option<Tracker> {
        let row = rows.iter().find(|r| r.pid == pid)?;
        let mut t = Tracker {
            members: vec![Member::new(row, None)],
            index: HashMap::from([((row.pid, row.start), 0)]),
            rejected: HashSet::new(),
            // Only a command that was started here has a mark.
            root_owns_memory: mark.is_none() || !sem.spawn_shares_memory,
            mark,
            root: 0,
            peak_sum_kib: 0,
            peak_processes: 0,
            root_state: RootState::Alive,
            pending: HashSet::new(),
            unresolved_gone: 0,
            sem,
            scan: 0,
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

    /// How many processes the last look could not tell the mark of yet.
    pub fn pending(&self) -> usize {
        self.pending.len()
    }

    /// Processes whose mark was never told: still pending, or gone before it could be.
    pub fn unresolved(&self) -> usize {
        self.pending.len() + self.unresolved_gone
    }

    pub fn survivors(&self) -> usize {
        self.members.iter().enumerate().filter(|(i, m)| *i != self.root && m.alive).count()
    }

    /// Folds one scan in: who is alive, who joined, what each has read.
    /// The tree's live processes as the last scan listed them: what to read before the next table.
    pub fn known_rows(&self) -> Vec<Row> {
        self.members.iter().filter(|m| m.alive).map(|m| m.last_row.clone()).collect()
    }

    pub fn observe(&mut self, rows: &[Row], early: &mut Early, source: &dyn Source) {
        self.scan += 1;
        let by_pid: HashMap<i64, &Row> = rows.iter().map(|r| (r.pid, r)).collect();
        self.refresh_liveness(&by_pid);
        let first_new = self.members.len();
        self.grow(rows, source);
        let mut sum = 0;
        let mut alive = 0;
        for (i, m) in self.members.iter_mut().enumerate() {
            let Some(&row) = by_pid.get(&m.pid).filter(|r| r.start == m.start) else { continue };
            let pre = if row.zombie { None } else { early.remove(&(row.pid, row.start)) };
            let was_early = pre.is_some();
            let detail = if row.zombie { Detail::default() } else { pre.unwrap_or_else(|| source.detail(row)) };
            if i == self.root && !self.root_owns_memory {
                self.root_owns_memory = !row.pre_exec;
                let (row, detail) = without_the_starters_memory(row, detail, was_early, source);
                m.take(&row, detail, self.scan, was_early);
            } else {
                m.take(row, detail, self.scan, was_early);
            }
            if m.alive {
                sum += m.rss_kib;
                alive += 1;
            }
        }
        self.link_late_parents(first_new, &by_pid);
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
        let mut newly_gone = Vec::new();
        for (i, m) in self.members.iter_mut().enumerate() {
            let row = by_pid.get(&m.pid).filter(|r| r.start == m.start);
            m.gone = row.is_none();
            m.alive = row.is_some_and(|r| !r.zombie);
            if m.gone && m.gone_scan.is_none() {
                m.gone_scan = Some(self.scan);
                newly_gone.push(i);
            }
        }
        // The baseline for what the parent absorbed: a reading that cannot hold the child, which
        // the last scan that listed it was alive in. The parent's reading of that scan qualifies
        // when it was taken before the table; one taken after it may already hold a child that went
        // in between, and then the reading before that one is used (none: zero).
        for i in newly_gone {
            let before = self.members[i].parent.and_then(|p| {
                let m = &self.members[p];
                m.write_bytes.map(|w| if m.w_early { w } else { m.w_prev.unwrap_or(0) })
            });
            self.members[i].parent_w_before = before;
        }
    }

    /// Adds every process whose parent is alive in the tree, and every process that carries the
    /// mark with whatever is beneath it. A child can come before its parent in the table, so the
    /// children are indexed by parent first.
    fn grow(&mut self, rows: &[Row], source: &dyn Source) {
        let before = std::mem::take(&mut self.pending);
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
        self.count_unresolved_gone(&before);
    }

    /// Another look after the job ended, at the candidates the last one could not tell yet. A
    /// process it finds by its mark joins, with what is beneath it, read as of this look. The
    /// members already known are left as the scan after the job ended saw them: who was alive
    /// then is what survived, and what a survivor uses later is not the job's.
    pub fn look_again(&mut self, rows: &[Row], source: &dyn Source) {
        self.scan += 1;
        let before = std::mem::take(&mut self.pending);
        let mut children: HashMap<i64, Vec<&Row>> = HashMap::new();
        for r in rows {
            children.entry(r.ppid).or_default().push(r);
        }
        let first_new = self.members.len();
        for row in rows {
            let key = (row.pid, row.start);
            if before.contains(&key) && !self.index.contains_key(&key) && self.carries_mark(row, source) {
                self.add(row, None);
                let mut queue = vec![self.members.len() - 1];
                self.adopt_below(&mut queue, &children);
            }
        }
        self.count_unresolved_gone(&before);
        let by_pid: HashMap<i64, &Row> = rows.iter().map(|r| (r.pid, r)).collect();
        for m in &mut self.members[first_new..] {
            let Some(row) = by_pid.get(&m.pid) else { continue };
            let detail = if row.zombie { Detail::default() } else { source.detail(row) };
            m.take(row, detail, self.scan, false);
        }
        self.link_late_parents(first_new, &by_pid);
        // Of the members already known, those this table still lists: alive at the same time as
        // what it added.
        let listed = |m: &&Member| m.alive && by_pid.get(&m.pid).is_some_and(|r| r.start == m.start && !r.zombie);
        let alive = self.members.iter().filter(listed).count();
        self.peak_processes = self.peak_processes.max(i64::try_from(alive).unwrap_or(i64::MAX));
    }

    /// Gives a member that joined by its own mark the parent that joined after it: one whose mark
    /// could not be told before, or that the table lists later. The parent's counters hold the
    /// child once it is reaped, so without the link the child would count in both. `first_new` is
    /// the first member this look added.
    fn link_late_parents(&mut self, first_new: usize, by_pid: &HashMap<i64, &Row>) {
        let joined: HashMap<i64, (usize, u64)> =
            self.members.iter().enumerate().skip(first_new).map(|(i, m)| (m.pid, (i, m.start))).collect();
        if joined.is_empty() {
            return;
        }
        for (i, m) in self.members.iter_mut().enumerate() {
            if i == self.root || m.parent.is_some() {
                continue;
            }
            // A parent that started after its child is another process with a reused pid.
            let Some(&(parent, _)) = joined.get(&m.last_ppid).filter(|(p, start)| *p != i && *start <= m.start) else { continue };
            m.parent = Some(parent);
            if by_pid.get(&m.pid).is_none_or(|r| r.start != m.start) {
                // Reaped before its parent was ever read, so that first reading may hold all of it.
                // `alive` stays: a look after the job ended takes no survivor away.
                m.gone = true;
                m.gone_scan.get_or_insert(self.scan);
                m.parent_w_before = Some(0);
            }
        }
    }

    /// Another look after a signal ended the job, at the survivors alone: those that have exited by
    /// now did not survive it. Nothing else changes, so what they used stays counted.
    pub fn drop_exited(&mut self, rows: &[Row]) {
        let running: HashSet<(i64, u64)> = rows.iter().filter(|r| !r.zombie).map(|r| (r.pid, r.start)).collect();
        for m in self.members.iter_mut().filter(|m| m.alive) {
            m.alive = running.contains(&(m.pid, m.start));
        }
    }

    /// Of the candidates `before` that were pending, those this look neither told nor asked again:
    /// they were no longer listed alive.
    fn count_unresolved_gone(&mut self, before: &HashSet<(i64, u64)>) {
        self.unresolved_gone +=
            before.iter().filter(|k| !self.pending.contains(k) && !self.rejected.contains(k) && !self.index.contains_key(k)).count();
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
        match source.marked(row.pid, mark) {
            Marked::Yes => return true,
            Marked::No | Marked::Unreadable => {
                self.rejected.insert(key);
            }
            Marked::NotYet => {
                self.pending.insert(key);
            }
        }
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

    /// Bytes written by the whole tree, at least. On Linux a parent's reading holds the children it
    /// has reaped, so a child that is gone is taken out of it, and added back as its own reading,
    /// but only when the parent was read after the child was gone, and by no more than the reading
    /// grew since before it went: a parent that did not reap it (SIGCHLD ignored) keeps all of its
    /// own. On macOS a reading is the process's own and nothing is taken out.
    fn disk_bytes(&self) -> u64 {
        let n = self.members.len();
        let mut children = vec![0u64; n];
        let mut absorbed: Vec<Vec<(u64, u64)>> = vec![Vec::new(); n];
        let mut out = 0u64;
        for i in self.parents_first().into_iter().rev() {
            let m = &self.members[i];
            let reading = m.write_bytes.unwrap_or(0);
            let total = reading.saturating_sub(self.absorbed_by(i, reading, &absorbed[i])) + children[i];
            match self.attached_to(i) {
                Some(p) => {
                    children[p] += total;
                    if let (true, Some(before)) = (m.gone && m.gone_scan.is_some_and(|g| g <= self.members[p].read_scan), m.parent_w_before)
                    {
                        absorbed[p].push((total, before));
                    }
                }
                None => out += total,
            }
        }
        out
    }

    /// What a parent's reading `w` can hold of its gone children `kids` (their totals, and the
    /// parent's reading from before each went).
    fn absorbed_by(&self, _parent: usize, w: u64, kids: &[(u64, u64)]) -> u64 {
        if !self.sem.io_includes_reaped_children || kids.is_empty() {
            return 0;
        }
        let lowest_before = kids.iter().map(|k| k.1).min().unwrap_or(w);
        let total: u64 = kids.iter().map(|k| k.0).sum();
        total.min(w.saturating_sub(lowest_before)).min(w)
    }

    /// Alive members, the root first when it is one: the processes a signal for the job goes to.
    pub fn alive_pids(&self) -> Vec<i64> {
        self.members.iter().filter(|m| m.alive).map(|m| m.pid).collect()
    }

    /// CPU time of the members that the root's own `wait4` cannot have counted: those no longer
    /// attached to a tracked parent, with everything beneath them, and what a parent that did not
    /// reap its children cost (at least). In follow mode (no `wait4`) pass `include_root`. The flag
    /// says some parent was found not to have reaped a child.
    pub fn cpu_ms(&self, include_root: bool) -> ([u64; 2], bool) {
        let n = self.members.len();
        let mut child_sum = vec![[0u64; 2]; n];
        let mut reaped_incl = vec![[0u64; 2]; n];
        let mut gone_after_read = vec![[0u64; 2]; n];
        let mut out = [0u64; 2];
        let mut unreaped = false;
        let order = self.parents_first();
        // Whether `wait4` covers what the member and its parents reaped.
        let mut under_root = vec![false; n];
        for &i in &order {
            under_root[i] = i == self.root || self.attached_to(i).is_some_and(|p| under_root[p]);
        }
        for i in order.into_iter().rev() {
            let m = &self.members[i];
            let own = [m.cpu.user_ms, m.cpu.system_ms];
            let reaped_children = [m.cpu.child_user_ms, m.cpu.child_system_ms];
            // What its reaped children used and the scans did not see them use.
            let unseen = [0, 1].map(|k| reaped_children[k].saturating_sub(reaped_incl[i][k]));
            let total = [0, 1].map(|k| own[k] + unseen[k] + child_sum[i][k]);
            // Read after those children were gone and still short of what they were seen to use:
            // it did not reap them, so `wait4` does not have them either.
            let missing = [0, 1].map(|k| gone_after_read[i][k].saturating_sub(reaped_children[k]));
            if self.sem.cpu_includes_reaped_children && missing != [0, 0] {
                unreaped = true;
                // Outside the root's tree the children's own times are in `total` already.
                if !include_root && under_root[i] {
                    for k in 0..2 {
                        out[k] += missing[k];
                    }
                }
            }
            match self.attached_to(i) {
                Some(p) => {
                    // Its `stat` is read in the table pass, which can take a parent before a child's exit
                    // and list the child as gone: only a later scan is certain to be after it.
                    let after_read = m.gone_scan.is_some_and(|g| g < self.members[p].read_scan);
                    for k in 0..2 {
                        child_sum[p][k] += total[k];
                        if m.gone {
                            // With what is beneath it, which may have gone since its last reading.
                            reaped_incl[p][k] += total[k];
                            if after_read {
                                gone_after_read[p][k] += m.inclusive()[k];
                            }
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
        (out, unreaped)
    }

    /// Every member after the one it is attached to, so that walking it backwards finishes every
    /// child first. The order they joined in is not enough: a parent can join after its child.
    fn parents_first(&self) -> Vec<usize> {
        let mut children: Vec<Vec<usize>> = vec![Vec::new(); self.members.len()];
        let mut order = Vec::with_capacity(self.members.len());
        for i in 0..self.members.len() {
            match self.attached_to(i) {
                Some(p) => children[p].push(i),
                None => order.push(i),
            }
        }
        let mut next = 0;
        while let Some(&i) = order.get(next) {
            order.append(&mut children[i]);
            next += 1;
        }
        order
    }

    /// The tracked parent of member `i`, while that parent is still the one that reaps it.
    fn attached_to(&self, i: usize) -> Option<usize> {
        let m = &self.members[i];
        m.parent.filter(|&p| self.members[p].pid == m.last_ppid)
    }
}
