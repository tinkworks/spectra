//! Panics that a test wants, without their backtrace.
//!
//! `.cargo/config.toml` turns backtraces on, and the first one of a debug build reads all its debug
//! information: seconds on a busy machine, spent on the panicking thread while a client's or a
//! collection's time limit runs (#1401). Neither function here prints one, whatever `RUST_BACKTRACE`
//! says. A panic nobody asked for keeps its message and its backtrace.

use std::cell::Cell;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind, set_hook, take_hook};
use std::sync::Once;

/// Panics with `message` without running the panic hook, so nothing is printed: for a scripted
/// collector or handler whose caller is tested for what it does about a panic.
pub fn raise(message: &str) -> ! {
    resume_unwind(Box::new(message.to_string()))
}

thread_local! {
    static EXPECTED: Cell<bool> = const { Cell::new(false) };
}

/// Runs `f`, which must panic on this thread, and returns the panic's message: for a panic that the
/// code under test raises itself. Its message and place are still printed, in case it is not the one
/// the test wants; panics on other threads are printed as ever.
#[track_caller]
pub fn caught<R>(f: impl FnOnce() -> R) -> String {
    static HOOK: Once = Once::new();
    HOOK.call_once(|| {
        let print = take_hook();
        set_hook(Box::new(move |info| {
            if EXPECTED.get() {
                eprintln!("{info}\n(a test expects a panic here, so no backtrace)");
            } else {
                print(info);
            }
        }));
    });
    let outer = EXPECTED.replace(true);
    let result = catch_unwind(AssertUnwindSafe(f));
    EXPECTED.set(outer);
    let Err(panic) = result else { panic!("expected a panic") };
    match panic.downcast::<String>() {
        Ok(text) => *text,
        Err(panic) => panic.downcast_ref::<&str>().map_or_else(|| "a panic without a text".to_string(), ToString::to_string),
    }
}

#[cfg(test)]
mod tests;
