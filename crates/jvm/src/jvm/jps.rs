//! `jps -l`: which JVMs are running (Go's `jps.go`).

use std::collections::BTreeMap;

use spectra_base::proc::Runner;

/// Go's `discoverPIDs`: pid → main class, and whether jps ran. `false` means discovery could not
/// run (jps missing or failing), which is not the same as jps finding no JVMs.
pub fn discover_pids(runner: &dyn Runner) -> (BTreeMap<i64, String>, bool) {
    match super::output(runner, "jps", &["-l"]) {
        Ok(out) => (parse_jps(&String::from_utf8_lossy(&out)), true),
        Err(_) => (BTreeMap::new(), false),
    }
}

/// Whether `main` is jps itself (`sun.tools.jps.Jps`, or JDK 9+'s `jdk.jcmd/sun.tools.jps.Jps`) or
/// another `sun.tools` helper. They are left out: they have exited by the time they are probed,
/// and each probe would wait ~6 s on the attach.
pub(super) fn is_jdk_tool(main: &str) -> bool {
    main.starts_with("sun.tools.") || main.contains("/sun.tools.")
}

/// Go's `parseJPS`, without the JDK's own tools ([`is_jdk_tool`]).
pub fn parse_jps(out: &str) -> BTreeMap<i64, String> {
    let mut result = BTreeMap::new();
    for line in out.split('\n') {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let (pid, rest) = line.split_once(' ').unwrap_or((line, ""));
        let Ok(pid) = spectra_host::goerr::parse_int(pid) else { continue };
        let main = rest.trim();
        if is_jdk_tool(main) {
            continue;
        }
        result.insert(pid, main.to_string());
    }
    result
}
