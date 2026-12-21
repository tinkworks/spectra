//! The process table `load.report` attributes CPU and memory to, held by the daemon (#1363). On
//! macOS collecting it runs `ps` twice and `lsof` once, about 150 ms of the call; held, a call
//! through the daemon answers in milliseconds. The verdict's inputs (load, memory, disk, host CPU)
//! are still read for each call: only the attribution (top processes, families, directories,
//! devices) comes from the held table, and the report's `attribution_age_ms` says how old it is.
//!
//! A held table at least [`REFRESH_AFTER`] old is served as it is and refreshed on a thread for
//! the next call, so a call never waits on `ps` and `lsof` while a table at most [`SERVE_WITHIN`]
//! old is held: callers that ask every minute or so, as lanes do, get the table the previous call
//! started collecting. Only the first call, or one after [`SERVE_WITHIN`] of quiet, collects one
//! itself. It refreshes only when asked, so an idle daemon spawns nothing for it. Linux reads
//! `/proc` in-process and diffs it over the CPU window, so it never holds one.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use jiff::Timestamp;
use spectra_base::hostos::Kind;
use spectra_host::hostload::tracker::DEFAULT_TRACK_IDLE;

use crate::api::Ctx;
use crate::load::{Table, table};

/// A held table this old is refreshed in the background while it is served.
pub const REFRESH_AFTER: Duration = Duration::from_secs(1);
/// A held table older than this is not served: the call collects one itself. The same quiet spell
/// stops the CPU tracker, so that call also waits the CPU window.
pub const SERVE_WITHIN: Duration = DEFAULT_TRACK_IDLE;
/// The name of the thread that refreshes the table, so a test can tell its `ps` from a call's.
pub const REFRESH_THREAD: &str = "spectra-load-table";

#[derive(Default)]
struct State {
    held: Option<(Timestamp, Arc<Table>)>,
    refreshing: bool,
}

/// The held table and how it is kept.
pub struct LoadTable {
    /// Collects the table; the daemon's own seams, not one call's, so a refresh outlives the call
    /// that started it.
    ctx: Ctx,
    pub refresh_after: Duration,
    pub serve_within: Duration,
    state: Mutex<State>,
}

/// The table one call attributes to.
pub struct Served {
    pub table: Arc<Table>,
    /// How old the held table was; `None` when this call collected it.
    pub age: Option<Duration>,
}

fn lock(m: &Mutex<State>) -> MutexGuard<'_, State> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn age(now: Timestamp, at: Timestamp) -> Duration {
    now.duration_since(at).try_into().unwrap_or(Duration::ZERO)
}

/// Clears `refreshing` if a refresh panics (in `ps` parsing, say), so a later call can start
/// another one.
struct Refreshing<'a>(&'a Mutex<State>);

impl Drop for Refreshing<'_> {
    fn drop(&mut self) {
        lock(self.0).refreshing = false;
    }
}

/// Holds `t`, taken at `at`, unless a newer one is held. An empty table (a failed `ps`) is not
/// held.
fn hold(st: &mut State, at: Timestamp, t: &Arc<Table>) {
    if t.procs.is_empty() {
        return;
    }
    if st.held.as_ref().is_none_or(|(held_at, _)| *held_at <= at) {
        st.held = Some((at, Arc::clone(t)));
    }
}

impl LoadTable {
    pub fn new(ctx: &Ctx) -> LoadTable {
        LoadTable { ctx: ctx.clone(), refresh_after: REFRESH_AFTER, serve_within: SERVE_WITHIN, state: Mutex::new(State::default()) }
    }

    /// The table for one call: `None` on Linux, which collects its own. A held table at most
    /// [`LoadTable::serve_within`] old is served, and one at least [`LoadTable::refresh_after`]
    /// old is refreshed on a thread meanwhile; otherwise `call` (the call's own seams) collects
    /// one now and it is held.
    pub fn get(self: &Arc<Self>, call: &Ctx) -> Option<Served> {
        if self.ctx.os.resolve() == Kind::Linux {
            return None;
        }
        let now = self.ctx.clock.now();
        if let Some(served) = self.serve_held(now) {
            return Some(served);
        }
        let t = Arc::new(table(call));
        self.store(now, &t);
        Some(Served { table: t, age: None })
    }

    fn serve_held(self: &Arc<Self>, now: Timestamp) -> Option<Served> {
        let mut st = lock(&self.state);
        let (at, t) = st.held.clone()?;
        let age = age(now, at);
        if age > self.serve_within {
            return None;
        }
        if age >= self.refresh_after && !st.refreshing {
            let me = Arc::clone(self);
            let spawned = std::thread::Builder::new().name(REFRESH_THREAD.into()).spawn(move || me.refresh());
            st.refreshing = spawned.is_ok();
        }
        Some(Served { table: t, age: Some(age) })
    }

    /// Collects a table on the daemon's seams and holds it; the new table and the end of the
    /// refresh are seen together.
    fn refresh(&self) {
        let unwinding = Refreshing(&self.state);
        let at = self.ctx.clock.now();
        let t = Arc::new(table(&self.ctx));
        let mut st = lock(&self.state);
        hold(&mut st, at, &t);
        st.refreshing = false;
        drop(st);
        std::mem::forget(unwinding);
    }

    fn store(&self, at: Timestamp, t: &Arc<Table>) {
        hold(&mut lock(&self.state), at, t);
    }

    /// When the held table was collected.
    pub fn held_at(&self) -> Option<Timestamp> {
        lock(&self.state).held.as_ref().map(|(at, _)| *at)
    }
}
