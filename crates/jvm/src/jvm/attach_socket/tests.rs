use super::*;
use std::os::unix::net::UnixListener;
use std::sync::atomic::{AtomicU32, Ordering};

use spectra_base::clock::{SystemClock, SystemSleeper};
use spectra_base::fs::RootedFs;

const PID: i64 = 4242;

/// A host tree holding one process, removed when dropped.
struct Tree(PathBuf);

impl Tree {
    fn new() -> Tree {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("spectra-attach-{}-{n}", std::process::id()));
        std::fs::create_dir_all(dir.join(format!("proc/{PID}/root/tmp"))).expect("tree");
        Tree(dir)
    }

    fn tmp(&self) -> PathBuf {
        self.0.join(format!("proc/{PID}/root/tmp"))
    }

    fn command(&self, euid: u32, limit: &Limit) -> Option<Result<Reply, AttachError>> {
        let fs = RootedFs::new(&self.0);
        let attach = Attach { fs: &fs, clock: &SystemClock, sleeper: &SystemSleeper, euid: me(), attachable: &|| true };
        attach.command(PID, &status(euid), "VM.native_memory summary", limit)
    }

    /// Answers one connection with `answer` once the whole request is there, and returns it.
    fn serve(&self, answer: &'static [u8]) -> std::thread::JoinHandle<Vec<u8>> {
        let listener = UnixListener::bind(self.tmp().join(".java_pid7")).expect("bind");
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().expect("accept");
            let mut got = vec![0; request("VM.native_memory summary").len()];
            s.read_exact(&mut got).expect("request");
            s.write_all(answer).expect("answer");
            got
        })
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn me() -> u32 {
    u32::try_from(spectra_sys::uid()).expect("uid")
}

/// A process with pid 7 in its own namespace that catches no signal.
fn status(euid: u32) -> ProcStatus {
    let text = format!("Name:\tjava\nUid:\t{euid}\t{euid}\t{euid}\t{euid}\nNSpid:\t{PID}\t7\nSigCgt:\t0000000000000000\n");
    let path = format!("/proc/{PID}/status");
    let fs = crate::testfs::MapFs::new([(path.as_str(), text.as_bytes())]);
    ProcStatus::read(&fs, PID).expect("status")
}

#[test]
fn sends_one_request_and_returns_the_answer() {
    let t = Tree::new();
    let jvm = t.serve(b"0\nNative Memory Tracking:\n");
    let reply = t.command(me(), &Limit::default()).expect("reached").expect("answered");
    assert_eq!(reply, Reply { ok: true, text: b"Native Memory Tracking:\n".to_vec() });
    assert_eq!(jvm.join().expect("jvm"), b"1\0jcmd\0VM.native_memory summary\0\0\0");
}

#[test]
fn a_refused_command_and_a_dropped_connection_are_not_answers() {
    let t = Tree::new();
    let jvm = t.serve(b"100\nUnknown diagnostic command\n");
    let reply = t.command(me(), &Limit::default()).expect("reached").expect("answered");
    assert_eq!(reply, Reply { ok: false, text: b"Unknown diagnostic command\n".to_vec() });
    jvm.join().expect("jvm");

    let t = Tree::new();
    let jvm = t.serve(b"");
    assert!(matches!(t.command(me(), &Limit::default()), Some(Err(AttachError::Io(_)))));
    jvm.join().expect("jvm");
}

#[test]
fn a_silent_jvm_is_given_up_on() {
    let t = Tree::new();
    // Listens and never accepts, as a stopped JVM does.
    let _listener = UnixListener::bind(t.tmp().join(".java_pid7")).expect("bind");
    let limit = Limit { timeout: Some(Duration::from_millis(1)), cancel: None };
    assert!(matches!(t.command(me(), &limit), Some(Err(AttachError::TimedOut))));
    let cancel = CancelToken::new();
    cancel.cancel();
    assert!(matches!(t.command(me(), &Limit { timeout: None, cancel: Some(cancel) }), Some(Err(AttachError::Cancelled))));
}

#[test]
fn leaves_to_jcmd_what_it_cannot_reach_safely() {
    let t = Tree::new();
    // No socket, and the process does not catch SIGQUIT: it is not signalled.
    assert!(t.command(me(), &Limit::default()).is_none());
    let left = RootedFs::new(t.tmp()).read_dir(Path::new("/")).expect("tmp");
    assert!(left.is_empty(), "no trigger file: {left:?}");
    // Another user's JVM.
    let _listener = UnixListener::bind(t.tmp().join(".java_pid7")).expect("bind");
    assert!(t.command(me() + 1, &Limit::default()).is_none());
    // Something that is not a socket under the socket's name.
    let t = Tree::new();
    std::fs::create_dir(t.tmp().join(".java_pid7")).expect("dir");
    assert!(t.command(me(), &Limit::default()).is_none());
}

/// A JVM started with `-XX:+DisableAttachMechanism` passes every other check. The process is this
/// one, which ignores nothing: a signal would end the test run.
#[test]
fn a_jvm_with_attach_turned_off_is_not_signalled() {
    let t = Tree::new();
    let pid = i64::from(std::process::id());
    let tmp = t.0.join(format!("proc/{pid}/root/tmp"));
    std::fs::create_dir_all(&tmp).expect("tmp");
    let maps = b"7f00-7f01 r-xp 0 08:01 9  /usr/lib/jvm/lib/server/libjvm.so\n";
    spectra_base::fsutil::write_file_atomic(&t.0.join(format!("proc/{pid}/maps")), maps, 0o644).expect("maps");
    let text = format!("Uid:\t{0}\t{0}\t{0}\t{0}\nSigCgt:\t2000000181005ccf\n", me());
    let path = format!("/proc/{pid}/status");
    let status = ProcStatus::read(&crate::testfs::MapFs::new([(path.as_str(), text.as_bytes())]), pid).expect("status");
    assert!(status.catches(SIGQUIT));

    let fs = RootedFs::new(&t.0);
    let asked = AtomicU32::new(0);
    let refuses = || {
        asked.fetch_add(1, Ordering::Relaxed);
        false
    };
    let attach = Attach { fs: &fs, clock: &SystemClock, sleeper: &SystemSleeper, euid: me(), attachable: &refuses };
    assert!(attach.command(pid, &status, "VM.version", &Limit::default()).is_none());
    assert_eq!(asked.load(Ordering::Relaxed), 1, "the other checks passed");
    let left = RootedFs::new(&tmp).read_dir(Path::new("/")).expect("tmp");
    assert!(left.is_empty(), "no trigger file: {left:?}");
}

#[test]
fn only_a_process_with_hotspot_loaded_is_a_jvm() {
    let maps = |text: &str| maps_libjvm(&crate::testfs::MapFs::new([("/proc/1/maps", text.as_bytes())]), 1);
    assert!(maps("7f00-7f01 r-xp 0 08:01 9  /usr/lib/jvm/lib/server/libjvm.so\n7f02-7f03 rw-p 0 0 0\n"));
    assert!(maps("7f00-7f01 r-xp 0 08:01 9  /usr/lib/jvm/lib/server/libjvm.so (deleted)\n"));
    assert!(!maps("7f00-7f01 r-xp 0 08:01 9  /usr/bin/go-server\n"));
}

#[test]
fn a_status_must_lead_the_answer() {
    assert_eq!(parse_reply(b"0\n").expect("empty output"), Reply { ok: true, text: Vec::new() });
    assert!(parse_reply(b"0").is_err());
    assert!(parse_reply(b"hello\nworld").is_err());
}
