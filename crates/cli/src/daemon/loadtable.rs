//! The process table `load.report` attributes CPU and memory to, held by the daemon (#1363). On
//! macOS collecting it runs `ps` twice and `lsof` once, about 150 ms of the call; held, a call
//! through the daemon answers in milliseconds. The verdict's inputs (load, memory, disk, host CPU)
//! are still read for each call: only the attribution (top processes, families, directories,
//! devices) comes from the held table, and the report's `attribution_age_ms` says how old it is.
//!
//! A held table is served only while it is at most [`SERVE_WITHIN`] old, so an answer never
//! explains a fresh verdict with processes from well before it. One at least [`REFRESH_AFTER`]
//! old is refreshed on a thread while it is served. When none that young is held:
//! - an answer that names a cause (hold, backoff) collects the table itself and waits for it;
//! - an admit, which needs none, answers at once unattributed (cause `unattributed`, no rows)
//!   and starts a refresh, so a call within [`SERVE_WITHIN`] is attributed without waiting.
//!
//! It refreshes only when asked, so an idle daemon spawns nothing for it. Ages are on the
//! monotonic clock: a wall-clock step neither freezes a held table's age nor makes it negative.
//! Linux reads `/proc` in-process and diffs it over the CPU window, so it never holds one.

use std::cell::OnceCell;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use spectra_base::clock::{Monotonic, SystemMonotonic};
use spectra_base::hostos::Kind;
use spectra_host::hostload::Report;
use spectra_host::hostload::verdict::Verdict;

use crate::api::Ctx;
use crate::load::{Error, Extras, Options, Table, collect_with, table};

/// A held table this old is refreshed in the background while it is served.
pub const REFRESH_AFTER: Duration = Duration::from_secs(1);
/// A held table older than this is not served. 5 s is short next to what a hold rests on (the
/// 1-minute load average) and to how long a lane's builds and tests run, so the processes named
/// are the ones behind the verdict, not ones that have since ended or whose PIDs were reused; and
/// long enough that a burst of calls (several lanes checking at once, a retry) shares one `ps`.
pub const SERVE_WITHIN: Duration = Duration::from_secs(5);
/// The name of the thread that refreshes the table, so a test can tell its `ps` from a call's.
pub const REFRESH_THREAD: &str = "spectra-load-table";

#[derive(Default)]
struct State {
    /// The table and when it was collected, on [`LoadTable`]'s monotonic clock.
    held: Option<(Duration, Arc<Table>)>,
    refreshing: bool,
}

/// The held table and how it is kept.
pub struct LoadTable {
    /// Collects the table; the daemon's own seams, not one call's, so a refresh outlives the call
    /// that started it.
    ctx: Ctx,
    mono: Arc<dyn Monotonic>,
    pub refresh_after: Duration,
    pub serve_within: Duration,
    state: Mutex<State>,
}

/// A held table young enough to serve.
pub struct Served {
    pub table: Arc<Table>,
    pub age: Duration,
}

fn lock(m: &Mutex<State>) -> MutexGuard<'_, State> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn millis(d: Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

/// Clears `refreshing` if a refresh panics (in `ps` parsing, say), so a later call can start
/// another one.
struct Refreshing<'a>(&'a Mutex<State>);

impl Drop for Refreshing<'_> {
    fn drop(&mut self) {
        lock(self.0).refreshing = false;
    }
}

/// Holds `t`, collected at `at`, unless a newer one is held. An empty table (a failed `ps`) is
/// not held.
fn hold(st: &mut State, at: Duration, t: &Arc<Table>) {
    if t.procs.is_empty() {
        return;
    }
    if st.held.as_ref().is_none_or(|(held_at, _)| *held_at <= at) {
        st.held = Some((at, Arc::clone(t)));
    }
}

impl LoadTable {
    pub fn new(ctx: &Ctx) -> LoadTable {
        LoadTable::with_monotonic(ctx, Arc::new(SystemMonotonic::new()))
    }

    /// A table whose ages are read from `mono` (a test's fake clock).
    pub fn with_monotonic(ctx: &Ctx, mono: Arc<dyn Monotonic>) -> LoadTable {
        LoadTable { ctx: ctx.clone(), mono, refresh_after: REFRESH_AFTER, serve_within: SERVE_WITHIN, state: Mutex::new(State::default()) }
    }

    /// Whether this host's calls are answered from a held table: not on Linux.
    pub fn holds(&self) -> bool {
        self.ctx.os.resolve() != Kind::Linux
    }

    /// The held table, if it is at most [`LoadTable::serve_within`] old; one at least
    /// [`LoadTable::refresh_after`] old is refreshed on a thread meanwhile. `None` on Linux.
    pub fn fresh(self: &Arc<Self>) -> Option<Served> {
        if !self.holds() {
            return None;
        }
        let now = self.mono.since_start();
        let mut st = lock(&self.state);
        let (at, t) = st.held.clone()?;
        let age = now.saturating_sub(at);
        if age > self.serve_within {
            return None;
        }
        if age >= self.refresh_after {
            self.start_refresh(&mut st);
        }
        Some(Served { table: t, age })
    }

    /// Collects a table now on `call`'s seams (the call waits for it) and holds it.
    pub fn collect(&self, call: &Ctx) -> Arc<Table> {
        let at = self.mono.since_start();
        let t = Arc::new(table(call));
        hold(&mut lock(&self.state), at, &t);
        t
    }

    /// Starts collecting a table on a thread unless one is being collected.
    pub fn refresh_soon(self: &Arc<Self>) {
        if self.holds() {
            self.start_refresh(&mut lock(&self.state));
        }
    }

    fn start_refresh(self: &Arc<Self>, st: &mut State) {
        if st.refreshing {
            return;
        }
        let me = Arc::clone(self);
        let spawned = std::thread::Builder::new().name(REFRESH_THREAD.into()).spawn(move || me.refresh());
        st.refreshing = spawned.is_ok();
    }

    /// Collects a table on the daemon's seams and holds it; the new table and the end of the
    /// refresh are seen together.
    fn refresh(&self) {
        let unwinding = Refreshing(&self.state);
        let at = self.mono.since_start();
        let t = Arc::new(table(&self.ctx));
        let mut st = lock(&self.state);
        hold(&mut st, at, &t);
        st.refreshing = false;
        drop(st);
        std::mem::forget(unwinding);
    }

    /// When the held table was collected, on the monotonic clock.
    pub fn held_at(&self) -> Option<Duration> {
        lock(&self.state).held.as_ref().map(|(at, _)| *at)
    }
}

/// `load.report` through `held`: attributed from a held table at most
/// [`LoadTable::serve_within`] old (its age in `attribution_age_ms`), else from one this call
/// collects when the verdict names a cause, else (an admit) unattributed. `extras` carries the
/// call's other daemon inputs; its `table` and `attribute` are set here.
pub fn report(held: &Arc<LoadTable>, call: &Ctx, opts: &Options, extras: Extras<'_>) -> Result<Report, Error> {
    if !held.holds() {
        return collect_with(call, opts, &extras);
    }
    let served = held.fresh();
    let collected: OnceCell<Arc<Table>> = OnceCell::new();
    let table = || match &served {
        Some(s) => Arc::clone(&s.table),
        None => Arc::clone(collected.get_or_init(|| held.collect(call))),
    };
    let attribute = |v: Verdict| served.is_some() || v != Verdict::Admit;
    let extras = Extras { table: Some(&table), attribute: Some(&attribute), ..extras };
    let mut report = collect_with(call, opts, &extras)?;
    if served.is_none() && collected.get().is_none() {
        held.refresh_soon();
    }
    report.attribution_age_ms = served.map(|s| millis(s.age));
    Ok(report)
}
