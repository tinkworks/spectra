//! The container runtime and id a cgroup path names (#1024): the runtimes put each container in
//! a cgroup whose name carries the runtime and the container id, so the path alone identifies it.

use serde::{Deserialize, Serialize};

/// The container a cgroup belongs to.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Container {
    /// `docker`, `podman`, `containerd`, `cri-o`, `lxc`, or `kubernetes` for a kubepods
    /// container whose runtime the path does not name.
    pub runtime: String,
    pub id: String,
}

/// The container named by the innermost matching element of `path`, or `None` when no element
/// matches a known runtime layout.
pub fn from_cgroup_path(path: &str) -> Option<Container> {
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    (0..segs.len()).rev().find_map(|i| match_segment(segs[i], i.checked_sub(1).map(|p| segs[p]), &segs[..i]))
}

/// The container of a process from its `/proc/<pid>/cgroup`, with the path that names it: the v2
/// (`0::`) path, else the v1 `name=systemd` one, which on a hybrid host can name a container the v2
/// path does not.
pub fn from_proc_cgroup(data: &[u8]) -> Option<(String, Container)> {
    let text = String::from_utf8_lossy(data);
    let path_of = |id_is: Option<&str>, controller: &str| {
        text.lines().find_map(|line| {
            let mut f = line.splitn(3, ':');
            let (id, ctrl, path) = (f.next()?, f.next()?, f.next()?);
            (ctrl == controller && id_is.is_none_or(|want| id == want)).then_some(path)
        })
    };
    [path_of(Some("0"), ""), path_of(None, "name=systemd")].into_iter().flatten().find_map(|path| {
        // The kernel appends " (deleted)" for a removed cgroup.
        let path = path.strip_suffix(" (deleted)").unwrap_or(path);
        from_cgroup_path(path).map(|c| (path.to_string(), c))
    })
}

fn match_segment(seg: &str, parent: Option<&str>, ancestors: &[&str]) -> Option<Container> {
    let found = |runtime: &str, id: &str| Some(Container { runtime: runtime.to_string(), id: id.to_string() });
    // systemd driver: `<prefix>-<id>.scope`; conmon's `libpod-conmon-<id>.scope` is not the
    // container and its id fails the hex check.
    if let Some(stem) = seg.strip_suffix(".scope") {
        for (prefix, runtime) in [("docker-", "docker"), ("libpod-", "podman"), ("cri-containerd-", "containerd"), ("crio-", "cri-o")] {
            if let Some(id) = stem.strip_prefix(prefix).filter(|id| is_id(id)) {
                return found(runtime, id);
            }
        }
    }
    // LXC 4+: `lxc.payload.<name>`; older LXC: `/lxc/<name>`.
    if let Some(name) = seg.strip_prefix("lxc.payload.").filter(|n| !n.is_empty()) {
        return found("lxc", name);
    }
    if parent == Some("lxc.payload") || parent == Some("lxc") {
        return found("lxc", seg);
    }
    // podman's cgroupfs driver: `/libpod_parent/libpod-<id>`; conmon's `libpod-conmon-<id>`
    // fails the hex check.
    if parent == Some("libpod_parent")
        && let Some(id) = seg.strip_prefix("libpod-").filter(|id| is_id(id))
    {
        return found("podman", id);
    }
    // CRI-O's cgroupfs driver: `.../pod<uid>/crio-<id>`.
    if parent.is_some_and(|p| p.starts_with("pod"))
        && let Some(id) = seg.strip_prefix("crio-").filter(|id| is_id(id))
    {
        return found("cri-o", id);
    }
    if !is_id(seg) {
        return None;
    }
    // cgroupfs driver: `/docker/<id>` or a kubepods pod's `<id>`.
    match parent {
        Some("docker") => found("docker", seg),
        _ if ancestors.iter().any(|a| *a == "kubepods" || a.starts_with("kubepods-") || a.starts_with("kubepods.")) => {
            parent.filter(|p| p.starts_with("pod")).and_then(|_| found("kubernetes", seg))
        }
        _ => None,
    }
}

/// A 64-character lowercase hex id, as docker, podman, containerd and CRI-O use.
fn is_id(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn runtime_layouts() {
        let cases: Vec<(String, Option<(&str, &str)>)> = vec![
            (format!("/docker/{ID}"), Some(("docker", ID))),
            (format!("/system.slice/docker-{ID}.scope"), Some(("docker", ID))),
            (format!("/machine.slice/libpod-{ID}.scope"), Some(("podman", ID))),
            (format!("/user.slice/user-1000.slice/user@1000.service/user.slice/libpod-{ID}.scope/container"), Some(("podman", ID))),
            (format!("/libpod_parent/libpod-{ID}"), Some(("podman", ID))),
            (format!("/system.slice/cri-containerd-{ID}.scope"), Some(("containerd", ID))),
            (
                format!("/kubepods.slice/kubepods-burstable.slice/kubepods-burstable-pod1a2b.slice/cri-containerd-{ID}.scope"),
                Some(("containerd", ID)),
            ),
            (format!("/kubepods.slice/kubepods-pod1a2b.slice/crio-{ID}.scope"), Some(("cri-o", ID))),
            (
                format!("/kubepods.slice/kubepods-besteffort.slice/kubepods-besteffort-pod1a2b.slice/docker-{ID}.scope"),
                Some(("docker", ID)),
            ),
            (format!("/kubepods/burstable/pod1a2b-3c4d/{ID}"), Some(("kubernetes", ID))),
            (format!("/kubepods/besteffort/pod1a2b-3c4d/crio-{ID}"), Some(("cri-o", ID))),
            ("/lxc/web01".to_string(), Some(("lxc", "web01"))),
            ("/lxc.payload.web01".to_string(), Some(("lxc", "web01"))),
            ("/lxc.payload.web01/system.slice/cron.service".to_string(), Some(("lxc", "web01"))),
        ];
        for (path, want) in cases {
            let want = want.map(|(runtime, id)| Container { runtime: runtime.to_string(), id: id.to_string() });
            assert_eq!(from_cgroup_path(&path), want, "{path}");
        }
    }

    #[test]
    fn ordinary_paths_name_no_container() {
        for path in [
            "/",
            "",
            "/system.slice/app.service",
            "/user.slice/user-1000.slice/session-2.scope",
            "/docker/abc",
            "/system.slice/docker.service",
            format!("/machine.slice/libpod-conmon-{ID}.scope").as_str(),
            format!("/libpod_parent/libpod-conmon-{ID}").as_str(),
            format!("/kubepods/besteffort/pod1a2b/crio-conmon-{ID}").as_str(),
            format!("/system.slice/{ID}").as_str(),
            "/kubepods/burstable/pod1a2b",
            "/lxc.monitor.web01",
        ] {
            assert_eq!(from_cgroup_path(path), None, "{path}");
        }
    }

    // #1106: v1 and hybrid hosts name the container on the `name=systemd` hierarchy.
    #[test]
    fn proc_cgroup_v2_then_v1_systemd() {
        let docker = format!("/docker/{ID}");
        let scope = format!("/system.slice/docker-{ID}.scope");
        for (data, want) in [
            (format!("0::{scope}\n"), Some(&scope)),
            (format!("0::{scope} (deleted)\n"), Some(&scope)),
            (format!("12:memory:/x\n1:name=systemd:{docker}\n"), Some(&docker)),
            (format!("1:name=systemd:{docker}\n0::/\n"), Some(&docker)),
            (format!("1:name=systemd:{docker}\n0::{scope}\n"), Some(&scope)),
            (format!("12:memory:{docker}\n"), None),
            ("1:name=systemd:/user.slice/a.scope\n0::/user.slice/a.scope\n".to_string(), None),
            (String::new(), None),
        ] {
            let got = from_proc_cgroup(data.as_bytes());
            let want = want.map(|path| (path.clone(), Container { runtime: "docker".into(), id: ID.into() }));
            assert_eq!(got, want, "{data}");
        }
    }

    #[test]
    fn the_innermost_container_wins() {
        let inner = ID.replace('0', "f");
        let got = from_cgroup_path(&format!("/docker/{ID}/docker/{inner}")).expect("container");
        assert_eq!((got.runtime.as_str(), got.id.as_str()), ("docker", inner.as_str()));
    }
}
