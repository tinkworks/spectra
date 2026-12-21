//! The process table `load.report` attributes CPU and memory to, held by the daemon for a few
//! seconds (#1363). On macOS collecting it runs `ps` twice and `lsof` once, about 150 ms of the
//! call; held, a call through the daemon answers in milliseconds. The verdict's inputs (load,
//! memory, disk, host CPU) are still read for each call: only the attribution (top processes,
//! families, directories, devices) may be older, a second while calls keep coming and at most
//! [`SERVE_WITHIN`] for the first call after a pause. Linux reads `/proc` in-process and diffs it
//! over the CPU window, so it never holds one. It refreshes only when asked, so an idle daemon
//! does no work for it.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use jiff::Timestamp;
use spectra_base::hostos::Kind;

use crate::api::Ctx;
use crate::load::{Table, table};

/// A held table older than this is refreshed in the background while it is served.
pub const REFRESH_AFTER: Duration = Duration::from_secs(1);
/// A held table older than this is not served: the call collects one itself.
pub const SERVE_WITHIN: Duration = Duration::from_secs(30);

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

fn lock(m: &Mutex<State>) -> MutexGuard<'_, State> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn age(now: Timestamp, at: Timestamp) -> Duration {
    now.duration_since(at).try_into().unwrap_or(Duration::ZERO)
}

impl LoadTable {
    pub fn new(ctx: &Ctx) -> LoadTable {
        LoadTable { ctx: ctx.clone(), refresh_after: REFRESH_AFTER, serve_within: SERVE_WITHIN, state: Mutex::new(State::default()) }
    }

    /// The table for one call: `None` on Linux, which collects its own. A held table young enough
    /// is served, and one past [`LoadTable::refresh_after`] is refreshed on a thread meanwhile;
    /// otherwise `call` (the call's own seams) collects one now and it is held.
    pub fn get(self: &Arc<Self>, call: &Ctx) -> Option<Arc<Table>> {
        if self.ctx.os.resolve() == Kind::Linux {
            return None;
        }
        let now = self.ctx.clock.now();
        {
            let mut st = lock(&self.state);
            if let Some((at, t)) = st.held.clone()
                && age(now, at) <= self.serve_within
            {
                if age(now, at) >= self.refresh_after && !st.refreshing {
                    st.refreshing = true;
                    let me = Arc::clone(self);
                    std::thread::spawn(move || me.refresh());
                }
                return Some(t);
            }
        }
        let t = Arc::new(table(call));
        self.store(now, &t);
        Some(t)
    }

    fn refresh(&self) {
        let at = self.ctx.clock.now();
        let t = Arc::new(table(&self.ctx));
        self.store(at, &t);
        lock(&self.state).refreshing = false;
    }

    /// Holds `t`, taken at `at`, unless a newer one is held. An empty table (a failed `ps`) is
    /// not held.
    fn store(&self, at: Timestamp, t: &Arc<Table>) {
        if t.procs.is_empty() {
            return;
        }
        let mut st = lock(&self.state);
        if st.held.as_ref().is_none_or(|(held_at, _)| *held_at <= at) {
            st.held = Some((at, Arc::clone(t)));
        }
    }

    /// When the held table was collected.
    pub fn held_at(&self) -> Option<Timestamp> {
        lock(&self.state).held.as_ref().map(|(at, _)| *at)
    }
}
