//! No secret gets into an outline, whatever shape its argument has. Every secret here is made up
//! and holds `hunter2`.

use super::*;
use crate::testfs::MapFs;

fn argv(line: &str) -> Vec<String> {
    line.split('|').map(str::to_string).collect()
}

fn program(given: &str, kernel: &str, exe: &str) -> Program {
    Program { given: given.into(), kernel: kernel.into(), exe: exe.into(), given_is_argument: false }
}

#[test]
fn shows_program_subcommand_and_paths_only() {
    for (given, want) in [
        ("cargo|nextest|run|--workspace", "cargo nextest (2 more arguments)"),
        ("bash|/work/x/run.sh|hunter2", "bash /work/x/run.sh (1 more argument)"),
        ("cp|./a|../b/c", "cp ./a ../b/c"),
        ("/usr/bin/git|push|/tmp/r", "/usr/bin/git push /tmp/r"),
        // The issue's four shapes: a flag's value, a URL, a JSON body, key=value.
        ("curl|--user|me:hunter2", "curl (2 more arguments)"),
        ("curl|https://h.example/x?token=hunter2", "curl (1 more argument)"),
        ("curl|-d|{\"password\": \"hunter2\"}", "curl (2 more arguments)"),
        ("helm|install|--set|db.password=hunter2", "helm (3 more arguments)"),
        // What looks like a path.
        ("srv|--password=/hunter2", "srv (1 more argument)"),
        ("srv|--key|/tmp/hunter2|--port|80", "srv (4 more arguments)"),
        ("srv|/tmp/x?sig=hunter2", "srv (1 more argument)"),
        ("srv|/hunter2/x", "srv (1 more argument)"),
        ("curl|/services/T0/B0/hunter2", "curl (1 more argument)"),
        ("mount_smbfs|//me:hunter2@host/share", "mount_smbfs (1 more argument)"),
        ("mount|//host/hunter2", "mount (1 more argument)"),
        ("srv|/tmp/a b hunter2", "srv (1 more argument)"),
        // Only a known program's plain word is a subcommand.
        ("login|hunter", "login (1 more argument)"),
        ("git|Hunter2", "git (1 more argument)"),
        ("git|-c|hunter", "git (2 more arguments)"),
        // An environment before the command, and a command in a shell's argument.
        ("env|TOKEN=hunter2|/usr/bin/srv", "env /usr/bin/srv (1 more argument)"),
        ("sh|-c|TOKEN=hunter2 srv", "sh (2 more arguments)"),
    ] {
        let argv = argv(given);
        let name = base(&argv[0]).to_string();
        assert_eq!(outline(&Program::from_kernel(&name), &argv), want, "{given}");
    }
    assert_eq!(outline(&Program::from_kernel("x"), &[]), "");
}

#[test]
fn a_program_cannot_name_itself() {
    let exe = "/opt/x/bin/srv";
    for (argv0, program, want) in [
        ("hunter2", program("hunter2", "", exe), exe),
        ("hunter2", program("hunter2", "srv", ""), "srv"),
        ("hunter2/x", program("x", "srv", exe), exe),
        ("srv: --password hunter2", program("srv: --password hunter2", "srv", ""), "srv"),
        ("srv: --password hunter2", program("srv: --password hunter2", "", ""), "unknown"),
        ("srv: --password hunter2", program("srv", "", ""), "srv"),
        ("srv\u{1b}[2J", program("srv\u{1b}[2J", "sr\u{1b}v", ""), "sr?v"),
        // Its own name in another form.
        ("-zsh", program("-zsh", "zsh", "/bin/zsh"), "-zsh"),
        ("python3", program("python3", "python3", "/opt/P/Python"), "python3"),
        ("python", program("python", "", "/opt/P/Python"), "python"),
        // This one could hold more than the kernel has.
        ("python3", program("python3", "Python", "/opt/P/Python"), "/opt/P/Python"),
        ("/opt/a-program-with-a-long-name", program("", "a-program-with-a", ""), "/opt/a-program-with-a-long-name"),
        ("/Apps/My App", program("My App", "My App", "/Apps/My App"), "/Apps/My App"),
        // Neither name from the kernel: a plain one is taken.
        ("/opt/x/srv", program("srv", "", ""), "/opt/x/srv"),
        ("hunter2/srv", program("srv", "", ""), "srv"),
        ("--key=hunter2", program("srv", "", ""), "srv"),
        ("-phunter2", program("-phunter2", "", ""), "unknown"),
        // The executable's name in a folder of the process's choice.
        ("/tmp/hunter2/srv", program("srv", "srv", exe), exe),
        ("hunter2/srv", program("srv", "srv", exe), exe),
        ("./hunter2/../srv", program("srv", "srv", exe), exe),
        ("hunter2/srv", program("srv", "srv", ""), "srv"),
        ("/hunter2/srv", program("srv", "srv", ""), "srv"),
        ("/tmp/srv", program("srv", "srv", ""), "/tmp/srv"),
        ("./srv", program("srv", "", exe), "./srv"),
        ("../bin/srv", program("srv", "", exe), "../bin/srv"),
        ("opt/x/bin/srv", program("srv", "", exe), "opt/x/bin/srv"),
        ("a/opt/x/bin/srv", program("srv", "", exe), exe),
        ("/opt/x/bin/srv2", program("srv2", "srv2", exe), "/opt/x/bin/srv2"),
        ("/srv", program("srv", "", "/srv"), "/srv"),
        // Digits at the end, and more than a dash before.
        ("srv31337", program("srv31337", "srv", exe), exe),
        ("srv31337", program("srv31337", "srv", ""), "srv"),
        ("srv.4.2", program("srv.4.2", "", exe), exe),
        ("--srv", program("--srv", "srv", exe), exe),
        // Longer than a name that the kernel didn't cut, or than one that the path has whole.
        ("a-long-server-hunter2", program("", "a-long-server-", ""), "a-long-server-"),
        ("a-program-of-17-bhunter2", program("", "a-program-of-17-b", ""), "a-program-of-17-b"),
        ("a-long-server-xhunter2", program("", "a-long-server-x", "/opt/a-long-server-x"), "/opt/a-long-server-x"),
        ("a-long-server-x-and-more", program("", "a-long-server-x", "/opt/a-long-server-x-and-more"), "a-long-server-x-and-more"),
        ("a-long-server-x", program("a-long-server-x", "", "/opt/a-long-server-x-and-more"), "a-long-server-x"),
        ("a-long-server-", program("a-long-server-", "", "/opt/a-long-server-x"), "/opt/a-long-server-x"),
    ] {
        assert_eq!(outline(&program, &[argv0.to_string()]), want, "{argv0} {program:?}");
        assert!(!program.name().contains("hunter2") || program.kernel.is_empty() && program.exe.is_empty(), "{program:?}");
    }
    assert_eq!(program("tmux: server", "", "/usr/bin/tmux").name(), "tmux");
    assert_eq!(program("tmux: server", "", "").name_beside("/bin/tmux (1 more argument)"), "tmux");
    assert_eq!(program("srv: hunter2", "", "").name_beside(""), UNKNOWN);
    assert_eq!(program("My App", "My App", "").name(), "My App");
    assert_eq!(program("srv --password hunter2", "", "").name(), UNKNOWN);
}

#[test]
fn an_empty_first_argument_is_not_the_flag_after_it() {
    let exe = "/opt/srv";
    for (program, line, want) in [
        (program("srv", "", exe), "|--key|/tmp/hunter2", "/opt/srv (2 more arguments)"),
        (program("srv", "srv", ""), "|/tmp/a", "srv /tmp/a"),
        // A line that lost the empty argument.
        (program("srv", "srv", exe), "--key|/tmp/hunter2", "/opt/srv (1 more argument)"),
        (program("srv", "", ""), "--key|/tmp/hunter2", "srv (1 more argument)"),
        (program("zsh", "zsh", "/bin/zsh"), "-zsh|/tmp/a", "-zsh /tmp/a"),
        // The value of a flag isn't a subcommand either.
        (program("git", "git", "/usr/bin/git"), "--token|hunter", "/usr/bin/git (1 more argument)"),
        (program("git", "git", "/usr/bin/git"), "|push", "/usr/bin/git push"),
    ] {
        assert_eq!(outline(&program, &argv(line)), want, "{line}");
    }
    let unknown = program("srv", "", "");
    assert_eq!(unread(&unknown, " hunter2 /tmp/x"), "srv (arguments not shown)");
    assert_eq!(unread(&unknown, "--hunter2 /tmp/x"), "srv (arguments not shown)");
}

#[test]
fn an_argument_is_not_a_name_on_macos() {
    // What `ps` gives for an empty `argv[0]`: the next argument, or without any an environment
    // variable. The last field is the kernel's name.
    for (command, line, kernel, want) in [
        ("TOKEN=hunter2", "TOKEN=hunter2", "", UNKNOWN),
        ("hunter2", "TOKEN=x/hunter2", "", UNKNOWN),
        ("hunter2", "hunter2", "", UNKNOWN),
        ("hunter2", "hunter2 --x A=1", "", UNKNOWN),
        ("hunter2", "/tmp/hunter2", "", UNKNOWN),
        ("hunter2", "hunter2", "srv", "srv"),
        ("srv", "/opt/x/srv --dir=/opt/x/srv", "srv", "srv"),
        // The kernel cut this one, so what follows has nothing to back it.
        ("a-long-server-xhunter2", "a-long-server-xhunter2", "a-long-server-x", "a-long-server-x"),
    ] {
        let p = Info { command: command.into(), full_command_line: line.into(), bsd_name: kernel.into(), ..Info::default() };
        let (name, shown) = of_unread(Kind::Darwin, &p);
        assert_eq!((name.as_str(), kernel_name(&p).as_str()), (want, want), "{line}");
        assert!(!shown.contains("hunter2"), "{line}: {shown}");
    }
    // A Linux process can have a name that isn't in its line; it is the kernel's.
    let p = Info { command: "MainThread".into(), full_command_line: "node --x=y".into(), ..Info::default() };
    assert_eq!(of_unread(Kind::Linux, &p).0, "MainThread");
}

#[test]
fn a_zombie_shows_as_defunct() {
    let zombie = Info { command: DEFUNCT.into(), full_command_line: DEFUNCT.into(), ..Info::default() };
    // The kernel still has the name of a zombie, but no path.
    for kernel in ["", "srv"] {
        let p = Info { bsd_name: kernel.into(), ..zombie.clone() };
        assert_eq!(of_unread(Kind::Darwin, &p), (DEFUNCT.into(), DEFUNCT.into()));
        assert_eq!(kernel_name(&p), DEFUNCT);
    }
    // A process that lives and calls itself that.
    let p = Info { executable_path: "/opt/srv".into(), ..zombie };
    assert_eq!((of_unread(Kind::Darwin, &p).0, kernel_name(&p)), ("srv".into(), "srv".into()));
}

#[test]
fn a_joined_line_shows_only_its_program() {
    let app = program("My App", "", "/Applications/My App");
    for (program, line, want) in [
        (program("srv", "", ""), "srv /tmp/hunter2", "srv (arguments not shown)"),
        (program("srv", "", ""), "/opt/srv", "/opt/srv"),
        (program("git", "", ""), "git hunter", "git (arguments not shown)"),
        (app.clone(), "/Applications/My App", "/Applications/My App"),
        (app.clone(), "/Applications/My App --key hunter2", "/Applications/My App (arguments not shown)"),
        (app, "/Applications/My Apphunter2 x", "/Applications/My App (arguments not shown)"),
        (program("hunter2", "", "/bin/srv"), "hunter2 --x", "/bin/srv (arguments not shown)"),
    ] {
        assert_eq!(unread(&program, line), want, "{line}");
    }
}

#[test]
fn a_listed_process_is_read_from_the_kernel() {
    let runner = spectra_base::proc::FakeRunner::new();
    let env = spectra_base::env::MapEnv::default();
    let clock = spectra_base::clock::FakeClock::new(jiff::Timestamp::UNIX_EPOCH);
    let fs = MapFs::new([("/proc/7/cmdline", "srv\0--key\0hunter2\0")]);
    let tz = jiff::tz::TimeZone::UTC;
    let details = process::Details { executable_path: "/opt/srv".into(), ..Default::default() };
    let argv = ["srv", "--key", "hunter2"].map(String::from).to_vec();
    let mac = process::FixedProcesses { details: [(7, details)].into(), argv: [(7, argv)].into(), ..Default::default() };
    let seams = |os, source| Seams { os, runner: &runner, env: &env, fs: &fs, clock: &clock, source, tz: &tz, proc_fs: "" };
    let listed = |line: &str, exe: &str| Info {
        pid: 7,
        command: "srv".into(),
        full_command_line: line.into(),
        executable_path: exe.into(),
        ..Info::default()
    };
    let none = process::FixedProcesses::default();
    for (s, exe) in [(seams(Kind::Darwin, &mac), ""), (seams(Kind::Linux, &none), "/opt/srv")] {
        assert_eq!(of_listed(&s, &listed("srv --key hunter2", exe)), ("srv".into(), "srv (2 more arguments)".into()));
        // Another process has the pid by now.
        assert_eq!(of_listed(&s, &listed("srv /tmp/hunter2", exe)).1, "srv (arguments not shown)");
    }
    // The kernel has the arguments of a macOS process, but no name: the first can be anything.
    let text = |s: &str| Info { pid: 8, command: s.into(), full_command_line: s.into(), ..Info::default() };
    let argv =
        |argv: &[&str]| process::FixedProcesses { argv: [(8, argv.iter().map(|a| a.to_string()).collect())].into(), ..Default::default() };
    let cases = [
        (argv(&["hunter2"]), "hunter2", (UNKNOWN, UNKNOWN)),
        (argv(&["", "hunter2"]), "hunter2", (UNKNOWN, "unknown (1 more argument)")),
        (argv(&[""]), "hunter2", (UNKNOWN, UNKNOWN)),
        (argv(&[]), "hunter2", (UNKNOWN, UNKNOWN)),
        (argv(&[]), DEFUNCT, (DEFUNCT, DEFUNCT)),
        // This one lives: a zombie has no arguments.
        (argv(&[DEFUNCT]), DEFUNCT, (UNKNOWN, UNKNOWN)),
    ];
    for (source, line, want) in &cases {
        let (name, shown) = of_listed(&seams(Kind::Darwin, source), &text(line));
        assert_eq!((name.as_str(), shown.as_str()), *want, "{line} {source:?}");
    }
}

#[test]
fn a_long_outline_is_cut_but_keeps_its_count() {
    let mut args = vec!["cp".to_string(), "hunter2".to_string()];
    args.extend((0..100).map(|i| format!("/tmp/{i}")));
    let line = outline(&Program::from_kernel("cp"), &args);
    assert!(line.ends_with("\u{2026} (1 more argument)") && line.chars().count() < 230, "{line}");
}

#[test]
fn a_linux_program_is_its_executable() {
    let fs = MapFs::new([("/proc/7/cmdline", "hunter2\0--x\0")]).with_links([("/proc/7/exe", "/usr/bin/srv")]);
    let p = Program::from_linux(&fs, 7, "hunter2");
    assert_eq!(outline(&p, &linux_argv(&fs, 7)), "/usr/bin/srv (1 more argument)");
}

#[test]
fn a_listing_gets_the_kernels_names_on_macos_only() {
    let listed = || {
        vec![
            Info { pid: 1, command: "hunter2".into(), executable_path: "/opt/srv".into(), bsd_name: "srv".into(), ..Info::default() },
            Info { pid: 2, command: "hunter2".into(), bsd_name: "a-long-server-x".into(), ..Info::default() },
            Info { pid: 3, command: "hunter2".into(), ..Info::default() },
            Info { pid: 4, command: DEFUNCT.into(), full_command_line: DEFUNCT.into(), ..Info::default() },
        ]
    };
    let names = |os| {
        let mut procs = listed();
        name_by_kernel(os, &mut procs);
        procs.into_iter().map(|p| p.command).collect::<Vec<_>>()
    };
    assert_eq!(names(Kind::Darwin), ["srv", "a-long-server-x", UNKNOWN, DEFUNCT]);
    assert_eq!(names(Kind::Linux), ["hunter2", "hunter2", "hunter2", DEFUNCT]);
}
