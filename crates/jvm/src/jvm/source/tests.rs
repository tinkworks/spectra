use std::sync::Mutex;

use spectra_base::proc::OsRunner;

use super::*;
use crate::jvm::{jcmd, jps, jstat};
use crate::testfs::MapFs;
use crate::testrun::{FnRunner, ok};

const G1: &[u8] = include_bytes!("../../../testdata/hsperfdata/jdk21-g1.hsperf");

fn host(fs: MapFs) -> HostJvms {
    HostJvms { os: Kind::Linux, fs: Arc::new(fs), ..HostJvms::default() }
}

fn status(uid: u32, ns: &str) -> Vec<u8> {
    format!("Uid:\t{uid}\t{uid}\t{uid}\t{uid}\nNSpid:\t{ns}\nSigCgt:\t2000000181005ccf\n").into_bytes()
}

fn maps(file: &str) -> Vec<u8> {
    format!("7f00-7f08 rw-s 00000000 08:01 77   {file}\n").into_bytes()
}

/// A JVM, a file a killed JVM left whose pid another program now has, one whose pid is free, one
/// planted by another user, and a JVM in a container.
fn mixed() -> HostJvms {
    let files: Vec<(&str, Vec<u8>)> = vec![
        ("/tmp/hsperfdata_ana/10", G1.to_vec()),
        ("/proc/10/status", status(0, "10")),
        ("/proc/10/maps", maps("/tmp/hsperfdata_ana/10")),
        ("/proc/10/root/tmp/hsperfdata_ana/10", G1.to_vec()),
        ("/tmp/hsperfdata_ana/11", G1.to_vec()),
        ("/proc/11/status", status(0, "11")),
        ("/proc/11/maps", maps("/usr/bin/vim")),
        ("/tmp/hsperfdata_ana/12", G1.to_vec()),
        ("/tmp/hsperfdata_eve/13", G1.to_vec()),
        ("/proc/13/status", status(500, "13")),
        ("/proc/13/maps", maps("/tmp/hsperfdata_eve/13")),
        ("/proc/20/status", status(0, "20\t1")),
        ("/proc/20/maps", maps("/tmp/hsperfdata_app/1")),
        ("/proc/20/root/tmp/hsperfdata_app/1", G1.to_vec()),
        ("/proc/self/status", status(0, "99")),
    ];
    host(MapFs::new(files.iter().map(|(p, b)| (*p, b.as_slice()))))
}

#[test]
fn lists_running_jvms_only() {
    let want = BTreeMap::from([(10, "Churn".to_string()), (20, "Churn".to_string())]);
    assert_eq!(mixed().jvms(), Some(want));
    let mac = HostJvms { os: Kind::Darwin, ..mixed() };
    assert!(mac.jvms().is_none() && mac.counters(10).is_none());
}

#[test]
fn reads_counters_in_the_jvms_own_tmp() {
    let h = mixed();
    assert_eq!(h.counters(10), Counters::parse(G1).ok());
    assert_eq!(h.counters(20), Counters::parse(G1).ok());
    assert_eq!(h.counters(11), None);
    assert_eq!(h.counters(12), None);
}

/// jps waits for a starting JVM, so it is asked instead of leaving that JVM out.
#[test]
fn a_starting_jvm_leaves_the_list_to_jps() {
    let mut starting = G1.to_vec();
    starting[7] = 0;
    let (st, mp) = (status(0, "10"), maps("/tmp/hsperfdata_ana/10"));
    let h = host(MapFs::new([
        ("/tmp/hsperfdata_ana/10", starting.as_slice()),
        ("/proc/10/status", st.as_slice()),
        ("/proc/10/maps", mp.as_slice()),
    ]));
    assert_eq!(h.jvms(), None);
}

/// Two JVMs, of which 11 keeps its `maps` from this process.
fn one_without_maps(unreadable: &[&str]) -> HostJvms {
    let (st10, st11) = (status(0, "10"), status(0, "11"));
    let (mp10, mp11) = (maps("/tmp/hsperfdata_ana/10"), maps("/tmp/hsperfdata_ana/11"));
    let files = [
        ("/tmp/hsperfdata_ana/10", G1),
        ("/proc/10/status", st10.as_slice()),
        ("/proc/10/maps", mp10.as_slice()),
        ("/tmp/hsperfdata_ana/11", G1),
        ("/proc/11/status", st11.as_slice()),
        ("/proc/11/maps", mp11.as_slice()),
        ("/proc/11/root/tmp/hsperfdata_ana/11", G1),
    ];
    host(MapFs::new(files).with_unreadable(unreadable.iter().copied()))
}

/// This user's JVM with a capability Spectra lacks (systemd's `AmbientCapabilities=`): the kernel
/// refuses its `maps`, and jps still lists it.
#[test]
fn a_jvm_with_unreadable_maps_leaves_the_list_to_jps() {
    let h = one_without_maps(&["/proc/11/maps"]);
    assert_eq!(h.jvms(), None);
    assert_eq!(h.counters(11), None);
}

/// Another user's JVM: its counters file is unreadable too, and jps leaves it out as well.
#[test]
fn another_users_jvm_does_not_start_jps() {
    let h = one_without_maps(&["/proc/11/maps", "/tmp/hsperfdata_ana/11"]);
    assert_eq!(h.jvms(), Some(BTreeMap::from([(10, "Churn".to_string())])));
}

/// A HotSpot JVM, and an OpenJ9 one (pid 30) that announced itself as `id`.
fn beside_openj9(id: &str, running: bool, unreadable: bool) -> HostJvms {
    let info = format!("/tmp/.com_ibm_tools_attach/{id}/attachInfo");
    let (st10, mp10, st30) = (status(0, "10"), maps("/tmp/hsperfdata_ana/10"), status(0, "30"));
    let mut files = vec![
        ("/tmp/hsperfdata_ana/10", G1),
        ("/proc/10/status", st10.as_slice()),
        ("/proc/10/maps", mp10.as_slice()),
        ("/tmp/.com_ibm_tools_attach/_controller", b"".as_slice()),
        // As Semeru 21.0.13 writes it.
        (info.as_str(), b"version=0.1\nuserId=ana\nuserUid=0\nprocessId=30\nvmId=30\ndisplayName=Idle\n".as_slice()),
    ];
    if running {
        files.push(("/proc/30/status", st30.as_slice()));
    }
    host(MapFs::new(files).with_unreadable(unreadable.then_some(info.as_str())))
}

/// OpenJ9 keeps no counters file, so its JVM would be missing from the list; its jps names it.
#[test]
fn a_running_openj9_jvm_leaves_the_list_to_jps() {
    assert_eq!(beside_openj9("30", true, false).jvms(), None);
    assert_eq!(beside_openj9("custom", true, false).jvms(), None, "-Dcom.ibm.tools.attach.id");
}

/// A killed JVM's entry, and another user's, which jps cannot read either.
#[test]
fn other_openj9_entries_do_not_start_jps() {
    let want = Some(BTreeMap::from([(10, "Churn".to_string())]));
    assert_eq!(beside_openj9("30", false, false).jvms(), want);
    assert_eq!(beside_openj9("30", true, true).jvms(), want);
}

/// Answers every command with `reply`, logging it.
struct Scripted {
    reply: fn() -> Option<Result<Reply, AttachError>>,
    asked: Mutex<Vec<(i64, String)>>,
}

impl JvmSource for Scripted {
    fn jvms(&self) -> Option<BTreeMap<i64, String>> {
        None
    }

    fn counters(&self, _: i64) -> Option<Counters> {
        Counters::parse(G1).ok()
    }

    fn command(&self, pid: i64, command: &str, _: &Limit) -> Option<Result<Reply, AttachError>> {
        self.asked.lock().expect("asked").push((pid, command.to_string()));
        (self.reply)()
    }
}

fn scripted(reply: fn() -> Option<Result<Reply, AttachError>>) -> Scripted {
    Scripted { reply, asked: Mutex::new(Vec::new()) }
}

#[test]
fn prints_what_jcmd_prints() {
    let tool = FnRunner::new(|_, _| panic!("no tool runs"));
    let cmd = Cmd::new("jcmd", ["7", "VM.native_memory", "summary"]);
    let run = |source: &Scripted, cmd: &Cmd| AttachRunner { inner: &tool, source }.run(cmd);

    let s = scripted(|| Some(Ok(Reply { ok: true, text: b"Total\n".to_vec() })));
    assert_eq!(run(&s, &cmd).expect("ran"), Output { stdout: b"7:\nTotal\n".to_vec(), ..Output::default() });
    assert_eq!(*s.asked.lock().expect("asked"), [(7, "VM.native_memory summary".to_string())]);

    let s = scripted(|| Some(Ok(Reply { ok: true, text: Vec::new() })));
    assert_eq!(run(&s, &cmd).expect("ran").stdout, b"7:\nCommand executed successfully\n");

    let s = scripted(|| Some(Ok(Reply { ok: false, text: b"no such command\n".to_vec() })));
    let out = run(&s, &cmd).expect("ran");
    assert_eq!((out.exit_code, out.stderr.as_slice()), (1, b"no such command\n".as_slice()));

    let s = scripted(|| Some(Err(AttachError::TimedOut)));
    assert_eq!(run(&s, &cmd).expect("gave up").exit_code, 1);
    let bounded = cmd.clone().timeout(Duration::from_secs(5));
    assert!(matches!(run(&s, &bounded), Err(RunError::TimedOut { after, .. }) if after == Duration::from_secs(5)));
    let s = scripted(|| Some(Err(AttachError::Cancelled)));
    assert!(matches!(run(&s, &cmd), Err(RunError::Cancelled { .. })));
}

#[test]
fn other_commands_and_unreachable_jvms_run_the_tool() {
    let tool = FnRunner::new(|_, _| ok("tool"));
    let s = scripted(|| None);
    let r = AttachRunner { inner: &tool, source: &s };
    for args in [&["7", "GC.heap_dump", "/tmp/x"][..], &["7", "JFR.start"], &["-l"], &["7"], &["0", "VM.version"], &["7", "VM.version"]] {
        assert_eq!(r.run(&Cmd::new("jcmd", args.iter().copied())).expect("ran").stdout, b"tool", "{args:?}");
    }
    assert_eq!(r.run(&Cmd::new("ps", ["7", "VM.version"])).expect("ran").stdout, b"tool");
    assert_eq!(*s.asked.lock().expect("asked"), [(7, "VM.version".to_string())]);
    assert_eq!(tool.calls().len(), 7);
}

#[test]
fn jstat_runs_only_without_counters() {
    let s = scripted(|| None);
    let none = FnRunner::new(|_, _| panic!("no tool runs"));
    assert_eq!(jstat::collect_gc_stats(7, &s, &none).expect("gc").ygc, 24);
    assert_eq!(jstat::collect_class_stats(7, &s, &none).expect("class").loaded, 457);
    let tool = FnRunner::new(|_, _| ok("YGC\n3\n"));
    assert_eq!(jstat::collect_gc_stats(7, &ToolsOnly, &tool).expect("gc").ygc, 3);
}

/// Compares every JVM of this user with the JDK's tools. Needs `jps` on `PATH` and at least one
/// idle JVM: `cargo test -p kae-spectra-jvm live_jvms -- --ignored --nocapture`.
#[test]
#[ignore = "needs running JVMs and a JDK"]
fn live_jvms_answer_as_the_jdk_tools_do() {
    let host = HostJvms::default();
    let (tools, _) = jps::discover_pids(&OsRunner);
    let mut native = host.jvms().expect("listed");
    native.retain(|_, main| !jps::is_jdk_tool(main));
    assert_eq!(native, tools);
    assert!(!native.is_empty(), "start a JVM first");
    let attach = AttachRunner { inner: &FnRunner::new(|_, a| panic!("fell back to the tool: {a:?}")), source: &host };
    for (pid, main) in native {
        println!("{pid} {main}");
        assert_eq!(jcmd::collect_sys_props(pid, &attach), jcmd::collect_sys_props(pid, &OsRunner));
        let id = pid.to_string();
        for c in ["VM.version", "VM.command_line", "VM.system_properties", "ManagementAgent.status"] {
            let cmd = Cmd::new("jcmd", [id.as_str(), c]);
            let (a, b) = (attach.run(&cmd).expect("attach"), OsRunner.run(&cmd).expect("jcmd"));
            assert_eq!((a.exit_code, String::from_utf8_lossy(&a.stdout)), (b.exit_code, String::from_utf8_lossy(&b.stdout)), "{c}");
        }
        // Each command allocates a little native memory, so two readings are never quite equal.
        let total = |r: &dyn Runner| {
            let out = crate::jvm::nmt::native_memory(pid, "summary", r).expect("nmt");
            crate::jvm::nmt::parse_summary(&String::from_utf8_lossy(&out)).total_committed_kib
        };
        let (a, b) = (total(&attach), total(&OsRunner));
        assert!((a - b).abs() * 100 <= b, "NMT committed: {a} and {b} KiB differ by over 1%");
        assert!(jcmd::collect_thread_count(pid, &attach) > 0);
        assert_eq!(jcmd::collect_thread_count(pid, &attach), jcmd::collect_thread_count(pid, &OsRunner));
        assert!(String::from_utf8_lossy(&jcmd::heap_histogram(pid, &attach).expect("histogram")).contains("java.lang.String"));
        let none = FnRunner::new(|_, _| panic!("no tool runs"));
        // The commands above moved the counters; read both backends back to back.
        assert_eq!(jstat::collect_gc_stats(pid, &host, &none), jstat::collect_gc_stats(pid, &ToolsOnly, &OsRunner));
        assert_eq!(jstat::collect_class_stats(pid, &host, &none), jstat::collect_class_stats(pid, &ToolsOnly, &OsRunner));
    }
}
