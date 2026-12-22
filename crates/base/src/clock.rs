//! Wall-clock time and sleeping, behind traits so tests never read the real clock or wait.

use std::sync::Mutex;
use std::time::Duration;

use jiff::Timestamp;

/// The current time. Collectors take `&dyn Clock` instead of calling `Timestamp::now()`.
pub trait Clock: Send + Sync {
    fn now(&self) -> Timestamp;
}

/// The real clock.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    #[allow(clippy::disallowed_methods)] // the one place the real clock is read
    fn now(&self) -> Timestamp {
        Timestamp::now()
    }
}

/// How far ahead of the clock a stored time may be and still count as now. Time servers step a
/// clock by a second or two; a stored time further ahead means the clock was set back.
pub const SMALL_STEP: Duration = Duration::from_secs(5);

/// The time from `then` to `now`: zero when `then` is ahead by at most [`SMALL_STEP`], `None` when
/// it is further ahead. After the clock was set back, `now - then` is negative until the clock has
/// caught up, so "at least an interval old" stays false and "younger than its limit" stays true;
/// a caller decides here what to do instead.
pub fn elapsed(now: Timestamp, then: Timestamp) -> Option<Duration> {
    let nanos = now.as_nanosecond() - then.as_nanosecond();
    match u64::try_from(nanos) {
        Ok(n) => Some(Duration::from_nanos(n)),
        Err(_) if nanos >= 0 => Some(Duration::MAX),
        Err(_) => (nanos.unsigned_abs() <= SMALL_STEP.as_nanos()).then_some(Duration::ZERO),
    }
}

/// Time that only moves forward, for an age a wall-clock step must not freeze or stretch: the
/// time since some fixed start. [`SystemMonotonic`] is std's `Instant`; a [`FakeClock`] is one
/// too, moved only by [`FakeClock::advance`].
pub trait Monotonic: Send + Sync {
    fn since_start(&self) -> Duration;
}

/// The real monotonic clock, counting from when it was made.
#[derive(Clone, Copy, Debug)]
pub struct SystemMonotonic(std::time::Instant);

impl SystemMonotonic {
    #[allow(clippy::disallowed_methods)] // the one place the monotonic clock is read
    pub fn new() -> Self {
        SystemMonotonic(std::time::Instant::now())
    }
}

impl Default for SystemMonotonic {
    fn default() -> Self {
        SystemMonotonic::new()
    }
}

impl Monotonic for SystemMonotonic {
    fn since_start(&self) -> Duration {
        self.0.elapsed()
    }
}

/// A clock that only moves when a test moves it. As a [`Monotonic`] it counts what
/// [`FakeClock::advance`] added and ignores [`FakeClock::set`], which steps only the wall clock.
#[derive(Debug)]
pub struct FakeClock {
    now: Mutex<Timestamp>,
    advanced: Mutex<Duration>,
}

impl FakeClock {
    pub fn new(start: Timestamp) -> Self {
        FakeClock { now: Mutex::new(start), advanced: Mutex::new(Duration::ZERO) }
    }

    /// Steps the wall clock to `t`, forward or back; the monotonic time does not move.
    pub fn set(&self, t: Timestamp) {
        *lock(&self.now) = t;
    }

    /// Moves the clock forward by `d` (saturating at jiff's maximum timestamp), the monotonic
    /// time with it.
    pub fn advance(&self, d: Duration) {
        let mut now = lock(&self.now);
        let span = jiff::SignedDuration::try_from(d).unwrap_or(jiff::SignedDuration::MAX);
        *now = now.checked_add(span).unwrap_or(Timestamp::MAX);
        let mut advanced = lock(&self.advanced);
        *advanced = advanced.saturating_add(d);
    }
}

impl Monotonic for FakeClock {
    fn since_start(&self) -> Duration {
        *lock(&self.advanced)
    }
}

impl Clock for FakeClock {
    fn now(&self) -> Timestamp {
        *lock(&self.now)
    }
}

/// Waiting between retries or polls. Tests use [`FakeSleeper`], which returns at once.
pub trait Sleeper: Send + Sync {
    fn sleep(&self, d: Duration);
}

/// Really sleeps.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemSleeper;

impl Sleeper for SystemSleeper {
    #[allow(clippy::disallowed_methods)] // the one place a real sleep happens
    fn sleep(&self, d: Duration) {
        std::thread::sleep(d);
    }
}

/// Records each requested sleep and returns immediately.
#[derive(Debug, Default)]
pub struct FakeSleeper {
    slept: Mutex<Vec<Duration>>,
}

impl FakeSleeper {
    pub fn new() -> Self {
        FakeSleeper::default()
    }

    /// Every duration passed to [`Sleeper::sleep`], in order.
    pub fn slept(&self) -> Vec<Duration> {
        lock(&self.slept).clone()
    }
}

impl Sleeper for FakeSleeper {
    fn sleep(&self, d: Duration) {
        lock(&self.slept).push(d);
    }
}

/// Sleeps `d` through `inner` in slices of at most `slice`, until `stop` says so, for a wait that
/// must end promptly on a signal or a cancelled call. Each slice is cut to what `clock` says is
/// left, so the timer slack of every short sleep does not add up: on macOS 25 sleeps of 20 ms took
/// about 165 ms longer than one sleep of 500 ms (#1363). A clock that does not move (a test's)
/// still ends after the slices `d` adds up to, and so does one stepped back: time before `start`
/// counts as none gone, so the wait is never cut short by it.
pub fn sleep_sliced(inner: &dyn Sleeper, clock: &dyn Clock, d: Duration, slice: Duration, stop: &dyn Fn() -> bool) {
    let start = clock.now();
    let mut left = d;
    while !left.is_zero() && !stop() {
        let step = left.min(slice);
        inner.sleep(step);
        let gone = Duration::try_from(clock.now().duration_since(start)).unwrap_or(Duration::ZERO);
        left = (left - step).min(d.saturating_sub(gone));
    }
}

/// Locks, recovering the data if another thread panicked while holding the lock: these mutexes
/// guard plain values that are never left half-written.
pub(crate) fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fake_clock_moves_only_when_told() {
        let start = Timestamp::new(1_795_785_300, 0).expect("ts");
        let c = FakeClock::new(start);
        assert_eq!(c.now(), start);
        c.advance(Duration::from_millis(1500));
        assert_eq!(c.now(), Timestamp::new(1_795_785_301, 500_000_000).expect("ts"));
        c.set(start);
        assert_eq!(c.now(), start);
        assert_eq!(c.since_start(), Duration::from_millis(1500), "a wall-clock step leaves the monotonic time alone");
    }

    #[test]
    fn elapsed_takes_a_small_step_back_for_now_and_reports_a_larger_one() {
        let at = |ms: i64| Timestamp::from_millisecond(1_795_785_300_000 + ms).expect("ts");
        assert_eq!(elapsed(at(1500), at(0)), Some(Duration::from_millis(1500)));
        assert_eq!(elapsed(at(0), at(0)), Some(Duration::ZERO));
        assert_eq!(elapsed(at(0), at(5000)), Some(Duration::ZERO), "a small step");
        assert_eq!(elapsed(at(0), at(5001)), None, "the clock was set back");
        assert_eq!(elapsed(Timestamp::MIN, Timestamp::MAX), None);
        assert_eq!(elapsed(Timestamp::MAX, Timestamp::MIN), Some(Duration::MAX), "beyond u64 nanoseconds");
    }

    /// A sleeper that moves a fake clock by more than it was asked, as macOS's timer slack does.
    struct Slack<'a> {
        clock: &'a FakeClock,
        slept: FakeSleeper,
        extra: Duration,
    }

    impl Sleeper for Slack<'_> {
        fn sleep(&self, d: Duration) {
            self.slept.sleep(d);
            self.clock.advance(d + self.extra);
        }
    }

    #[test]
    fn sliced_sleeps_do_not_add_up_their_slack() {
        let clock = FakeClock::new(Timestamp::UNIX_EPOCH);
        let s = Slack { clock: &clock, slept: FakeSleeper::new(), extra: Duration::from_millis(5) };
        sleep_sliced(&s, &clock, Duration::from_millis(100), Duration::from_millis(20), &|| false);
        let slept: Duration = s.slept.slept().iter().sum();
        assert_eq!(slept, Duration::from_millis(80), "slices are cut to what the clock says is left: {:?}", s.slept.slept());
        assert_eq!(clock.now(), Timestamp::UNIX_EPOCH + Duration::from_millis(100), "the wait ends on time");
    }

    /// A sleeper that steps a fake clock back an hour on its first sleep, as a wall-clock change
    /// does, and moves it as asked after that.
    struct StepBack<'a> {
        clock: &'a FakeClock,
        slept: FakeSleeper,
    }

    impl Sleeper for StepBack<'_> {
        fn sleep(&self, d: Duration) {
            if self.slept.slept().is_empty() {
                self.clock.set(self.clock.now() - Duration::from_secs(3600));
            }
            self.slept.sleep(d);
            self.clock.advance(d);
        }
    }

    #[test]
    fn a_clock_stepped_back_does_not_end_a_sliced_wait_early() {
        let clock = FakeClock::new(Timestamp::UNIX_EPOCH + Duration::from_secs(7200));
        let s = StepBack { clock: &clock, slept: FakeSleeper::new() };
        sleep_sliced(&s, &clock, Duration::from_millis(100), Duration::from_millis(20), &|| false);
        let slept: Duration = s.slept.slept().iter().sum();
        assert_eq!(slept, Duration::from_millis(100), "the whole wait is slept: {:?}", s.slept.slept());
    }

    #[test]
    fn sliced_sleeps_on_a_still_clock_add_up_to_the_wait() {
        let clock = FakeClock::new(Timestamp::UNIX_EPOCH);
        let s = FakeSleeper::new();
        sleep_sliced(&s, &clock, Duration::from_millis(50), Duration::from_millis(20), &|| false);
        assert_eq!(s.slept(), [Duration::from_millis(20), Duration::from_millis(20), Duration::from_millis(10)]);
        let stopped = FakeSleeper::new();
        sleep_sliced(&stopped, &clock, Duration::from_secs(60), Duration::from_millis(20), &|| true);
        assert!(stopped.slept().is_empty(), "a stopped wait does not sleep");
    }

    #[test]
    fn fake_sleeper_records() {
        let s = FakeSleeper::new();
        s.sleep(Duration::from_secs(1));
        s.sleep(Duration::from_millis(5));
        assert_eq!(s.slept(), vec![Duration::from_secs(1), Duration::from_millis(5)]);
    }
}
