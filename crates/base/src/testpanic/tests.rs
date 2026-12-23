use super::*;
use crate::proc::{Cmd, OsRunner, Runner};

#[test]
fn the_message_of_each_kind_of_panic_is_returned() {
    assert_eq!(caught(|| raise("raised")), "raised");
    assert_eq!(caught(|| panic!("text")), "text");
    assert_eq!(caught(|| panic!("number {}", 7)), "number 7");
    assert_eq!(caught(|| std::panic::panic_any(7)), "a panic without a text");
    assert_eq!(caught(|| caught(|| ())), "expected a panic", "a call that does not panic fails the test");
}

/// Prints one panic of each kind when the test below runs it.
#[test]
#[ignore = "run by what_is_printed"]
fn printed() {
    let _ = catch_unwind(|| raise("RAISED"));
    // While this thread expects a panic, another one's is still printed in full.
    let other = || std::thread::spawn(|| panic!("ELSEWHERE")).join().expect_err("panicked");
    caught(|| {
        other();
        panic!("CAUGHT")
    });
    let _ = catch_unwind(|| panic!("AFTER"));
}

#[test]
fn what_is_printed() {
    let exe = std::env::current_exe().expect("test binary");
    // This binary again, to read what it prints.
    let cmd = Cmd::new(exe.to_string_lossy(), ["--exact", "testpanic::tests::printed", "--ignored", "--nocapture"])
        .env(vec![("RUST_BACKTRACE".into(), "1".into())])
        .bounded();
    let out = OsRunner.run(&cmd).expect("run");
    let text = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.exit_code, 0, "{text}");
    assert!(!text.contains("RAISED"), "{text}");
    let part = |from: &str, to: &str| {
        let rest = &text[text.find(from).unwrap_or_else(|| panic!("no {from}: {text}"))..];
        rest[..rest.find(to).unwrap_or(rest.len())].to_string()
    };
    assert!(part("ELSEWHERE", "CAUGHT").contains("stack backtrace"), "an unexpected panic lost its backtrace: {text}");
    assert!(!part("CAUGHT", "AFTER").contains("stack backtrace"), "{text}");
    assert!(part("AFTER", "\0").contains("stack backtrace"), "a later panic lost its backtrace: {text}");
}
