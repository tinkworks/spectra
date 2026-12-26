//! The typed daemon client for the CLI, the MCP server and the desktop (Go's
//! `internal/watchclient`): the host-watch methods as functions that return the daemon's own
//! types.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use spectra_base::clock::{Clock, SystemClock, elapsed};
use spectra_base::env::Env;
use spectra_base::gojson::GoTime;
use spectra_host::spawnorigin::{Query, Response};
use spectra_protocol::RawJson;

use crate::client::{CallError, Client, check_version};
use crate::hostwatch::{Alert, Event, LabeledAlert, METHOD_PROCESS_ORIGINS, Sample};
use crate::metrics;
use crate::paths::Paths;
use crate::stop::Stop;

/// No deadline: Go's `context.Background()`.
const FOREVER: Duration = Duration::MAX;

/// A duration as nanoseconds, saturating (about 584 years is as good as no deadline).
fn nanos(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

/// Whether daemon access is turned off: `SPECTRA_NO_DAEMON` is `1` or `true` in any case (Go's
/// `Disabled`).
pub fn disabled(env: &dyn Env) -> bool {
    env.var("SPECTRA_NO_DAEMON").is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

/// What [`WatchClient::alerts_marked`] fails with when the daemon predates marks.
pub const MARK_FILTER_IGNORED: &str = "the running daemon is older than alert marks and ignored the mark filter; restart it with this version (`spectra daemon stop`, then `spectra daemon start`)";

/// Whether `a` is what the mark filter `mark` asks for.
fn matches_mark(a: &Alert, mark: &str) -> bool {
    match mark {
        "" => true,
        "marked" => a.mark.is_some(),
        "unmarked" => a.mark.is_none(),
        label => a.mark.as_ref().is_some_and(|m| m.label == label),
    }
}

/// A connection to the running daemon's host-watch methods.
pub struct WatchClient {
    c: Client,
    /// How long each call waits for its answer.
    timeout: AtomicU64,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Current {
    sample: Sample,
    active_alerts: Option<Vec<Alert>>,
}

impl WatchClient {
    /// Connects to the daemon at `paths.socket`; `None` when access is disabled, the socket is
    /// unset, or no daemon answers (Go's `Connect`).
    pub fn connect(env: Option<&dyn Env>, paths: &Paths) -> Option<WatchClient> {
        if env.is_some_and(disabled) || paths.socket.is_empty() {
            return None;
        }
        Client::dial(&paths.socket).ok().map(WatchClient::new)
    }

    /// A client over an existing connection.
    pub fn new(c: Client) -> WatchClient {
        WatchClient { c, timeout: AtomicU64::new(nanos(FOREVER)) }
    }

    /// The same client with every call limited to `timeout` (Go's per-call context deadline).
    pub fn with_timeout(self, timeout: Duration) -> WatchClient {
        self.set_timeout(timeout);
        self
    }

    /// Limits the calls that follow to `timeout`, for a caller that shares one deadline among
    /// several calls (Go's one context per tool call).
    pub fn set_timeout(&self, timeout: Duration) {
        self.timeout.store(nanos(timeout), Ordering::SeqCst);
    }

    fn timeout(&self) -> Duration {
        Duration::from_nanos(self.timeout.load(Ordering::SeqCst))
    }

    /// Refuses a daemon whose protocol or release version differs from `version`.
    pub fn check_version(&self, version: &str, timeout: Duration) -> Result<(), String> {
        let st = self.c.status(timeout).map_err(|e| format!("daemon status: {e}"))?;
        check_version(&st, version)
    }

    /// `watch.current`. A `null` list of alerts is `None`, as Go's nil slice.
    pub fn current(&self) -> Result<(Sample, Option<Vec<Alert>>), CallError> {
        let r: Current = self.c.call::<(), Current>("watch.current", None, self.timeout())?;
        Ok((r.sample, r.active_alerts))
    }

    /// `watch.samples`; `None` is the daemon's `null`.
    pub fn samples(&self, since: Option<GoTime>, limit: i64) -> Result<Option<Vec<Sample>>, CallError> {
        #[derive(Serialize)]
        struct Params {
            since: String,
            limit: i64,
        }
        let since = since.filter(|t| !t.is_zero()).map(|t| crate::hostwatch::rfc3339_utc(t.instant)).unwrap_or_default();
        self.c.call("watch.samples", Some(&Params { since, limit }), self.timeout())
    }

    /// `alerts.list`; `None` is the daemon's `null`.
    pub fn alerts(&self, state: &str, limit: i64) -> Result<Option<Vec<Alert>>, CallError> {
        #[derive(Serialize)]
        struct Params<'a> {
            state: &'a str,
            limit: i64,
        }
        self.c.call("alerts.list", Some(&Params { state, limit }), self.timeout())
    }

    /// `alerts.list` filtered by mark (`useful`, `noise`, `marked`, `unmarked`; `""` is any).
    /// A daemon that predates marks ignores the filter and lists every alert: an answer the filter
    /// rules out is [`MARK_FILTER_IGNORED`]. To such a daemon every alert is unmarked.
    pub fn alerts_marked(&self, state: &str, mark: &str, limit: i64) -> Result<Option<Vec<Alert>>, CallError> {
        #[derive(Serialize)]
        struct Params<'a> {
            state: &'a str,
            limit: i64,
            mark: &'a str,
        }
        let alerts: Option<Vec<Alert>> = self.c.call("alerts.list", Some(&Params { state, limit, mark }), self.timeout())?;
        if alerts.iter().flatten().any(|a| !matches_mark(a, mark)) {
            return Err(CallError::Decode(MARK_FILTER_IGNORED.to_string()));
        }
        Ok(alerts)
    }

    /// `alerts.mark`: sets alert `id`'s mark (`useful` or `noise`) as `by`, or clears it when
    /// `mark` is empty.
    pub fn mark(&self, id: &str, mark: &str, by: &str, note: &str) -> Result<Alert, CallError> {
        #[derive(Serialize)]
        struct Params<'a> {
            id: &'a str,
            mark: &'a str,
            by: &'a str,
            note: &'a str,
        }
        self.c.call("alerts.mark", Some(&Params { id, mark, by, note }), self.timeout())
    }

    /// `alerts.export`: the marked alerts with their sample windows.
    pub fn export(&self, mark: &str, limit: i64) -> Result<Option<Vec<LabeledAlert>>, CallError> {
        #[derive(Serialize)]
        struct Params<'a> {
            mark: &'a str,
            limit: i64,
        }
        self.c.call("alerts.export", Some(&Params { mark, limit }), self.timeout())
    }

    /// `alerts.ack`.
    pub fn ack(&self, id: &str) -> Result<Alert, CallError> {
        #[derive(Serialize)]
        struct Params<'a> {
            id: &'a str,
        }
        self.c.call("alerts.ack", Some(&Params { id }), self.timeout())
    }

    /// `process.history`.
    pub fn process_history(&self, pid: i64, limit: i64) -> Result<Vec<metrics::Sample>, CallError> {
        #[derive(Serialize)]
        struct Params {
            pid: i64,
            limit: i64,
        }
        let r: Option<Vec<metrics::Sample>> = self.c.call("process.history", Some(&Params { pid, limit }), self.timeout())?;
        Ok(r.unwrap_or_default())
    }

    /// Looks up the daemon's recorded spawn origins. A daemon that predates the method answers
    /// with a method-not-found RPC error.
    pub fn origins(&self, queries: &[Query]) -> Result<Response, CallError> {
        #[derive(Serialize)]
        struct Params<'a> {
            processes: &'a [Query],
        }
        let r: Result<Response, CallError> = self.c.call(METHOD_PROCESS_ORIGINS, Some(&Params { processes: queries }), self.timeout());
        match r {
            Ok(mut resp) => {
                resp.resolve();
                Ok(resp)
            }
            Err(e) => Err(e),
        }
    }

    /// `process.focus`: the daemon's focused app and last-focused stamps. A daemon that predates
    /// the method answers with a method-not-found RPC error.
    pub fn focus(&self) -> Result<spectra_host::focus::Recorded, CallError> {
        self.c.call::<(), _>(crate::daemonfocus::METHOD_PROCESS_FOCUS, None, self.timeout())
    }

    /// Subscribes to alert events (and samples, when asked) and delivers them until `stop` rises
    /// or the connection fails (Go's `Subscribe`).
    pub fn subscribe(
        &self,
        stop: &Stop,
        samples: bool,
        mut on_event: impl FnMut(Event),
        mut on_sample: impl FnMut(Sample),
    ) -> Result<(), String> {
        let (tx, rx) = mpsc::sync_channel::<(String, Option<RawJson>)>(32);
        let tx = Mutex::new(tx);
        self.c.on_notification(move |method, params| {
            let msg = (method.to_string(), params.cloned());
            // Blocks while the consumer is behind; fails once it has gone.
            let _ = tx.lock().unwrap_or_else(PoisonError::into_inner).send(msg);
        });
        let result = self.deliver_loop(stop, samples, &rx, &mut on_event, &mut on_sample);
        self.c.on_notification(|_, _| {});
        result
    }

    fn deliver_loop(
        &self,
        stop: &Stop,
        samples: bool,
        rx: &mpsc::Receiver<(String, Option<RawJson>)>,
        on_event: &mut dyn FnMut(Event),
        on_sample: &mut dyn FnMut(Sample),
    ) -> Result<(), String> {
        #[derive(Serialize)]
        struct Params {
            samples: bool,
        }
        let subscribed: Option<std::collections::BTreeMap<String, bool>> =
            self.c.call("alerts.subscribe", Some(&Params { samples }), FOREVER).map_err(|e| format!("subscribe alerts: {e}"))?;
        if !subscribed.is_some_and(|m| m.get("subscribed").copied().unwrap_or(false)) {
            return Err("subscribe alerts: daemon did not confirm subscription".to_string());
        }
        let clock = SystemClock;
        let mut last_probe = clock.now();
        loop {
            if stop.is_stopped() {
                return Ok(());
            }
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok((method, data)) => deliver(&method, data.as_ref(), on_event, on_sample)?,
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {}
            }
            let now = clock.now();
            if elapsed(now, last_probe).is_none_or(|e| e >= Duration::from_secs(1)) {
                last_probe = now;
                let probe = self.c.status(Duration::from_secs(1));
                if stop.is_stopped() {
                    return Ok(());
                }
                if let Err(e) = probe {
                    return Err(format!("subscription connection: {e}"));
                }
            }
        }
    }

    pub fn close(&self) {
        self.c.close();
    }
}

fn deliver(method: &str, data: Option<&RawJson>, on_event: &mut dyn FnMut(Event), on_sample: &mut dyn FnMut(Sample)) -> Result<(), String> {
    let text = data.map_or("null".into(), RawJson::text);
    match method {
        "alerts.event" => on_event(serde_json::from_str::<Event>(&text).map_err(|e| format!("decode alert event: {e}"))?),
        "watch.sample" => on_sample(serde_json::from_str::<Sample>(&text).map_err(|e| format!("decode watch sample: {e}"))?),
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)] // a real socket, thread and wait
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::server::{Server, reply};
    use crate::testutil::{RunningServer, ShortDir};

    #[test]
    fn a_subscription_ends_when_the_daemon_goes_away() {
        let dir = ShortDir::new();
        let server = Server::new(RunningServer::options(&dir));
        server.register_blocking("alerts.subscribe", |_| reply(&BTreeMap::from([("subscribed", true)])));
        let mut running = RunningServer::start(dir, &server);
        let client = WatchClient::new(running.client());
        let (tx, rx) = mpsc::channel();
        let stop = Stop::new();
        let s = stop.clone();
        std::thread::spawn(move || {
            let _ = tx.send(client.subscribe(&s, true, |_| {}, |_| {}));
        });
        std::thread::sleep(Duration::from_millis(200));
        running.stop().expect("server stops");
        // The once-a-second connection probe notices the daemon is gone.
        let end = rx.recv_timeout(Duration::from_secs(10)).expect("the subscription ended");
        assert!(end.as_ref().is_err_and(|e| e.starts_with("subscription connection:")), "{end:?}");
        stop.stop();
    }
}
