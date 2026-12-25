//! Seams that end with a [`CancelToken`], for work the daemon bounds or abandons (Go's
//! `context.Context` carried through `proc.Runner` and `time.Sleep`).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use spectra_base::clock::{Clock, Sleeper, sleep_sliced};
use spectra_base::proc::{CancelToken, Cmd, Output, RunError, Runner};
use spectra_jvm::jvm::JvmSource;
use spectra_jvm::jvm::perfdata::Counters;
use spectra_jvm::jvm::source::{AttachError, Limit, Reply};

/// Runs every command so that it is killed once `token` is cancelled.
pub struct CancelRunner {
    pub inner: Arc<dyn Runner>,
    pub token: CancelToken,
}

impl CancelRunner {
    fn bound(&self, cmd: &Cmd) -> Cmd {
        let mut cmd = cmd.clone();
        cmd.cancel.get_or_insert_with(|| self.token.clone());
        cmd
    }
}

impl Runner for CancelRunner {
    fn run(&self, cmd: &Cmd) -> Result<Output, RunError> {
        self.inner.run(&self.bound(cmd))
    }

    fn run_streaming(&self, cmd: &Cmd, on_stdout: &mut dyn FnMut(&[u8])) -> Result<Output, RunError> {
        self.inner.run_streaming(&self.bound(cmd), on_stdout)
    }
}

/// Gives up on a JVM's answer once `token` is cancelled, as [`CancelRunner`] kills the `jcmd` that
/// would otherwise wait for it.
pub struct CancelJvms {
    pub inner: Arc<dyn JvmSource>,
    pub token: CancelToken,
}

impl JvmSource for CancelJvms {
    fn jvms(&self) -> Option<BTreeMap<i64, String>> {
        self.inner.jvms()
    }

    fn counters(&self, pid: i64) -> Option<Counters> {
        self.inner.counters(pid)
    }

    fn command(&self, pid: i64, command: &str, limit: &Limit) -> Option<Result<Reply, AttachError>> {
        let mut limit = limit.clone();
        limit.cancel.get_or_insert_with(|| self.token.clone());
        self.inner.command(pid, command, &limit)
    }
}

/// Cancels its token when dropped, so work on a blocking thread is told to stop when the task
/// that owns it goes away: on a timeout, or when the runtime shuts down and drops its tasks
/// (which otherwise waits for every blocking job to finish on its own).
pub(crate) struct CancelOnDrop(pub CancelToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Sleeps in short slices and returns early once `token` is cancelled.
pub struct CancelSleeper {
    pub inner: Arc<dyn Sleeper>,
    /// Cuts each slice to what is left of the wait (see [`sleep_sliced`]).
    pub clock: Arc<dyn Clock>,
    pub token: CancelToken,
}

impl Sleeper for CancelSleeper {
    fn sleep(&self, d: Duration) {
        const SLICE: Duration = Duration::from_millis(20);
        sleep_sliced(self.inner.as_ref(), self.clock.as_ref(), d, SLICE, &|| self.token.is_cancelled());
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use spectra_base::clock::{FakeClock, FakeSleeper};

    use super::*;

    #[test]
    fn commands_carry_the_token_unless_they_have_their_own() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        struct Spy(Arc<Mutex<Vec<bool>>>);
        impl Runner for Spy {
            fn run(&self, cmd: &Cmd) -> Result<Output, RunError> {
                self.0.lock().expect("lock").push(cmd.cancel.as_ref().is_some_and(CancelToken::is_cancelled));
                Ok(Output::default())
            }
        }
        let token = CancelToken::new();
        let r = CancelRunner { inner: Arc::new(Spy(Arc::clone(&seen))), token: token.clone() };
        r.run(&Cmd::new("a", ["b"])).expect("run");
        token.cancel();
        r.run(&Cmd::new("a", ["b"])).expect("run");
        let own = Cmd { cancel: Some(CancelToken::new()), ..Cmd::new("a", ["b"]) };
        r.run(&own).expect("run");
        assert_eq!(*seen.lock().expect("lock"), [false, true, false]);
    }

    #[test]
    fn jvm_commands_carry_the_token_too() {
        struct Waits;
        impl JvmSource for Waits {
            fn jvms(&self) -> Option<BTreeMap<i64, String>> {
                None
            }
            fn counters(&self, _: i64) -> Option<Counters> {
                None
            }
            fn command(&self, _: i64, _: &str, limit: &Limit) -> Option<Result<Reply, AttachError>> {
                limit.cancel.as_ref().is_some_and(CancelToken::is_cancelled).then_some(Err(AttachError::Cancelled))
            }
        }
        let token = CancelToken::new();
        let jvms = CancelJvms { inner: Arc::new(Waits), token: token.clone() };
        assert!(jvms.command(1, "VM.version", &Limit::default()).is_none());
        token.cancel();
        assert!(matches!(jvms.command(1, "VM.version", &Limit::default()), Some(Err(AttachError::Cancelled))));
        let own = Limit { cancel: Some(CancelToken::new()), ..Limit::default() };
        assert!(jvms.command(1, "VM.version", &own).is_none());
    }

    #[test]
    fn dropping_the_guard_cancels_its_token() {
        let token = CancelToken::new();
        let guard = CancelOnDrop(token.clone());
        assert!(!token.is_cancelled());
        drop(guard);
        assert!(token.is_cancelled());
    }

    #[test]
    fn a_cancelled_sleep_ends_early() {
        let inner = Arc::new(FakeSleeper::default());
        let token = CancelToken::new();
        let clock: Arc<dyn Clock> = Arc::new(FakeClock::new(jiff::Timestamp::UNIX_EPOCH));
        let s = CancelSleeper { inner: inner.clone(), clock: Arc::clone(&clock), token: token.clone() };
        token.cancel();
        s.sleep(Duration::from_secs(60));
        assert!(inner.slept().is_empty());
        let live = CancelSleeper { inner: inner.clone(), clock, token: CancelToken::new() };
        live.sleep(Duration::from_millis(50));
        assert_eq!(inner.slept(), [Duration::from_millis(20), Duration::from_millis(20), Duration::from_millis(10)]);
    }
}
