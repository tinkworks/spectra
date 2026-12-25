//! The daemon's use of `helper.eslogger.sample` (macOS): bounded windows back to back, each folded
//! into the spawn origins and the spawn rate and then stored. The probe goes on beside it and
//! covers what falls between two windows.
//!
//! A stored window never holds a whole command line: of an exec's arguments only the
//! [`outline`](spectra_host::outline) is kept, and the working directory is left out.

use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use serde::Serialize;
use spectra_base::clock::elapsed;
use spectra_base::gojson::{self, GoTime};
use spectra_base::logger::Value;
use spectra_host::helperclient::{EsEvent, EsSample, HelperError, HelperSource, eslog};
use spectra_host::outline::{Program, outline};
use spectra_host::spawnorigin::{Change, ExecDetail, What};
use spectra_store::store::EsloggerWindowRow;

use super::service::{Service, lock};
use crate::stop::Stop;

/// The least time between two windows. The helper runs one per user, so this is also when
/// `spectra spawns --eslogger`, which asks more often than this, gets its turn.
pub(super) const GAP: Duration = Duration::from_secs(2);
/// How soon to ask again while another window of this user runs.
pub(super) const RETRY_BUSY: Duration = Duration::from_secs(5);
/// How soon to ask again after the helper's limit of requests.
pub(super) const RETRY_LIMITED: Duration = Duration::from_secs(60);
/// How soon to ask again when there is no helper, or it can't run `eslogger`.
pub(super) const RETRY_FAILED: Duration = Duration::from_secs(300);
/// The most events of one window that are stored. A storm repeats itself, and its history would
/// push out everything else's.
pub(super) const MAX_STORED: usize = 2_000;

/// What the feed keeps between windows.
#[derive(Default)]
struct State {
    /// When the last window ended, and the processes started per second in it.
    rate: Option<(GoTime, f64)>,
    /// Whether the last window ended at the event or size cap.
    capped: bool,
    failing: bool,
    save_failing: bool,
    unreadable: bool,
}

pub(super) struct EsloggerFeed {
    helper: Option<Arc<dyn HelperSource>>,
    state: Mutex<State>,
}

impl EsloggerFeed {
    pub(super) fn new(helper: Option<Arc<dyn HelperSource>>) -> EsloggerFeed {
        EsloggerFeed { helper, state: Mutex::default() }
    }
}

/// A window as it is stored. `events` has the first [`MAX_STORED`] of `event_count`.
#[derive(Serialize)]
struct StoredWindow<'a> {
    duration_ms: u64,
    stop_reason: &'a str,
    event_count: usize,
    unparsed: u64,
    oversize: u64,
    events: Vec<StoredEvent<'a>>,
}

/// An event as it is stored. The executable and its signer are an exec's only.
#[derive(Default, Serialize)]
struct StoredEvent<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    time: &'a str,
    pid: i64,
    ppid: i64,
    #[serde(skip_serializing_if = "gojson::is_empty")]
    path: &'a str,
    #[serde(skip_serializing_if = "gojson::is_empty")]
    outline: String,
    #[serde(skip_serializing_if = "gojson::is_empty")]
    signing_id: &'a str,
    #[serde(skip_serializing_if = "gojson::is_empty")]
    team_id: &'a str,
    #[serde(skip_serializing_if = "gojson::is_empty")]
    child_pid: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<i64>,
}

fn shown(e: &EsEvent) -> String {
    outline(&Program { exe: e.path.clone(), given_is_argument: true, ..Program::default() }, &e.args)
}

fn stored(e: &EsEvent, details: bool) -> StoredEvent<'_> {
    let event = StoredEvent { kind: &e.kind, time: &e.time, pid: e.pid, ppid: e.ppid, ..StoredEvent::default() };
    if e.kind != eslog::EVENT_EXEC {
        return StoredEvent { child_pid: e.child_pid, status: e.status, ..event };
    }
    let outline = if details { shown(e) } else { String::new() };
    StoredEvent { path: &e.path, outline, signing_id: &e.signing_id, team_id: &e.team_id, ..event }
}

/// `e` for the origin store; `None` when it can't be placed in time.
fn change(e: &EsEvent, details: bool) -> Option<Change> {
    let at = GoTime::parse_rfc3339(&e.time).ok()?;
    let comm = e.path.rsplit('/').next().unwrap_or_default().to_string();
    let what = match e.kind.as_str() {
        eslog::EVENT_FORK => What::Fork { child: e.child_pid, comm },
        eslog::EVENT_EXEC => {
            let detail = details.then(|| ExecDetail { argv: e.args.join(" "), outline: shown(e), cwd: e.cwd.clone() });
            What::Exec { comm, detail }
        }
        eslog::EVENT_EXIT => What::Exit,
        _ => return None,
    };
    Some(Change { at, pid: e.pid, what })
}

impl Service {
    fn eslogger_length(&self) -> Duration {
        Duration::from_nanos(u64::try_from(self.cfg.spawn.eslogger_window.0).unwrap_or(0))
    }

    /// Runs the windows on their own thread until `stop`; none without a helper or when turned off.
    pub(super) fn start_eslogger(self: &Arc<Service>, stop: &Stop) -> Option<JoinHandle<()>> {
        let helper = self.eslogger.helper.clone().filter(|_| self.cfg.spawn.eslogger)?;
        let (svc, stop) = (Arc::clone(self), stop.clone());
        Some(std::thread::spawn(move || {
            while let Some(wait) = svc.eslogger_window(&helper, &stop) {
                if svc.timer.wait(&stop, wait) {
                    return;
                }
            }
        }))
    }

    /// One window; how long to wait before the next, or `None` once `stop` is up.
    pub(super) fn eslogger_window(&self, helper: &Arc<dyn HelperSource>, stop: &Stop) -> Option<Duration> {
        let started = GoTime::utc(self.clock.now());
        let answer = self.ask_eslogger(helper, stop)?;
        let ended = GoTime::utc(self.clock.now());
        let sample = match answer {
            Ok(sample) => sample,
            Err(e) => return Some(self.eslogger_failed(&e)),
        };
        let length = self.eslogger_length();
        let took = elapsed(ended.instant, started.instant).unwrap_or(length);
        self.take_window(&started, &ended, took, &sample);
        if !sample.eslogger_error.is_empty() {
            // `eslogger` ended on its own partway: its events count, but asking again at once would
            // start it over and over.
            return Some(self.eslogger_failed(&HelperError::Other(sample.eslogger_error)));
        }
        if std::mem::take(&mut lock(&self.eslogger.state).failing) {
            self.logger.info("eslogger windows recovered", &[]);
        }
        // A window that a storm filled early is not followed at once, so a storm costs no more
        // windows than a quiet time.
        Some(length.saturating_sub(took).max(GAP))
    }

    /// The helper's answer, or `None` once `stop` is up. The call has its own thread, so a stop
    /// doesn't wait for the window: the daemon's exit then closes the connection, which makes the
    /// helper stop `eslogger`.
    fn ask_eslogger(&self, helper: &Arc<dyn HelperSource>, stop: &Stop) -> Option<Result<EsSample, HelperError>> {
        let millis = i64::try_from(self.eslogger_length().as_millis()).unwrap_or(eslog::DEFAULT_DURATION_MS);
        let answered = stop.child();
        let answer = Arc::new(Mutex::new(None));
        let call = {
            let (helper, answer) = (Arc::clone(helper), Arc::clone(&answer));
            let finish = crate::stop::RaiseOnDrop(vec![answered.clone()]);
            move || {
                let _finish = finish;
                let got = helper.eslogger_sample(millis, eslog::MAX_EVENTS);
                *lock(&answer) = Some(got);
            }
        };
        std::thread::spawn(call);
        answered.wait();
        if stop.is_stopped() {
            return None;
        }
        let got = lock(&answer).take();
        Some(got.unwrap_or_else(|| Err(HelperError::Other("helper call ended without an answer".into()))))
    }

    /// Says once that the windows don't run, and how soon to try again.
    fn eslogger_failed(&self, e: &HelperError) -> Duration {
        lock(&self.eslogger.state).capped = false;
        if e.is_window_busy() {
            return RETRY_BUSY;
        }
        if e.is_rate_limited() {
            return RETRY_LIMITED;
        }
        if !std::mem::replace(&mut lock(&self.eslogger.state).failing, true) {
            let fields = [("error", Value::from(e.to_string()))];
            if e.is_unavailable() || e.is_method_not_found() {
                self.logger.info("no eslogger windows without an up-to-date privileged helper; the spawn probe goes on", &fields);
            } else {
                self.logger.warn("eslogger window failed; retrying every 5 minutes, the spawn probe goes on", &fields);
            }
        }
        RETRY_FAILED
    }

    fn take_window(&self, started: &GoTime, ended: &GoTime, took: Duration, sample: &EsSample) {
        let details = self.cfg.spawn.details;
        // The helper returns only this user's events; anything else is not ours to keep.
        let mut events: Vec<&EsEvent> = sample.events.iter().filter(|e| i64::from(e.uid) == self.uid).collect();
        events.sort_by_key(|e| e.seq);
        let changes: Vec<Change> = events.iter().filter_map(|e| change(e, details)).collect();
        self.origins.apply(&changes);
        let capped = matches!(sample.stop_reason.as_str(), eslog::STOP_MAX_EVENTS | eslog::STOP_MAX_BYTES);
        let forks = events.iter().filter(|e| e.kind == eslog::EVENT_FORK).count();
        let first_unreadable = {
            let mut state = lock(&self.eslogger.state);
            // A window that a cap ended early counts over its full length: a short burst is not a
            // rate that lasted. Two in a row are a storm that lasts, and there the full length would
            // hide it, so the second counts over the time it took.
            let lasting = std::mem::replace(&mut state.capped, capped) && capped;
            let over = if lasting { took } else { took.max(self.eslogger_length()) }.as_secs_f64().max(1.0);
            state.rate = Some((*ended, forks as f64 / over));
            let unreadable = events.is_empty() && sample.unparsed > 0;
            unreadable && !std::mem::replace(&mut state.unreadable, unreadable)
        };
        if first_unreadable {
            let fields =
                [("unparsed", Value::from(sample.unparsed)), ("schema_versions", Value::from(format!("{:?}", sample.schema_versions)))];
            self.logger.warn("eslogger's events could not be read; this macOS may have changed them", &fields);
        }
        if events.is_empty() && sample.unparsed == 0 && sample.oversize == 0 {
            return;
        }
        let window = StoredWindow {
            duration_ms: u64::try_from(took.as_millis()).unwrap_or(u64::MAX),
            stop_reason: &sample.stop_reason,
            event_count: events.len(),
            unparsed: sample.unparsed,
            oversize: sample.oversize,
            events: events.iter().take(MAX_STORED).map(|e| stored(e, details)).collect(),
        };
        self.store_window(started, &window);
    }

    fn store_window(&self, at: &GoTime, window: &StoredWindow<'_>) {
        let saved = gojson::to_vec(window)
            .map_err(|e| e.to_string())
            .and_then(|json| self.store()?.save_eslogger_window(&EsloggerWindowRow { at: *at, json }).map_err(|e| e.to_string()));
        let was_failing = std::mem::replace(&mut lock(&self.eslogger.state).save_failing, saved.is_err());
        if let Err(e) = saved
            && !was_failing
        {
            self.logger.error("eslogger window persistence failed", &[("error", Value::from(e))]);
        }
    }

    /// When the last window ended and the processes started per second in it; `None` when that is
    /// too long ago to say anything about `now`.
    pub(super) fn eslogger_rate(&self, now: &GoTime) -> Option<(GoTime, f64)> {
        let fresh = |at: &GoTime| elapsed(now.instant, at.instant).is_some_and(|e| e < self.eslogger_length() * 2);
        lock(&self.eslogger.state).rate.filter(|(at, _)| fresh(at))
    }
}
