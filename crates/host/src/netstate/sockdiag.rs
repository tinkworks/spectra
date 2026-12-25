//! Listening ports, the established-connection count and per-socket byte counters from netlink `sock_diag` (through the
//! [`Kernel`] seam) instead of `ss`, with owners from `/proc/<pid>/fd` as `ss -p` finds them.

use std::collections::{HashMap, HashSet};
use std::io;
use std::net::IpAddr;
use std::path::Path;

use spectra_base::fs::Fs;
use spectra_sys::kernel::{CONNECTED_STATES, InetSocket, Kernel, Proto, TCP_CLOSE, TCP_ESTABLISHED, TCP_LISTEN};

use super::{ListeningPort, SocketBytes};

/// What `ss -tlnp` then `ss -ulnp` list: TCP listeners and bound, unconnected UDP sockets, IPv4
/// before IPv6, each attributed to the lowest pid holding it. Port 0 is skipped as the `ss`
/// parser skips it.
pub(super) fn listeners(kernel: &dyn Kernel, fs: &dyn Fs, proc_root: &str) -> io::Result<Vec<ListeningPort>> {
    let mut socks = kernel.inet_sockets(Proto::Tcp, 1 << TCP_LISTEN)?;
    socks.extend(kernel.inet_sockets(Proto::Udp, 1 << TCP_CLOSE)?);
    socks.retain(|s| s.local_port > 0);
    let owners = socket_owners(fs, proc_root, &inodes(&socks));
    Ok(socks
        .iter()
        .map(|s| {
            let (pid, command) = owners.get(&s.inode).cloned().unwrap_or_default();
            ListeningPort {
                port: i64::from(s.local_port),
                proto: match s.proto {
                    Proto::Tcp => "tcp",
                    Proto::Udp => "udp",
                }
                .to_string(),
                local_addr: local_addr(s),
                pid,
                command,
                ..ListeningPort::default()
            }
        })
        .collect())
}

/// What `ss -tan` counts as `ESTAB`: established TCP sockets of both families.
pub(super) fn established_count(kernel: &dyn Kernel) -> io::Result<i64> {
    Ok(kernel.inet_sockets(Proto::Tcp, 1 << TCP_ESTABLISHED)?.len() as i64)
}

/// The address as the `ss` parser leaves it: no brackets or scope id, and `*` for an IPv6
/// wildcard that also accepts IPv4 (ss prints `*:port` for it, `[::]:port` when v6-only).
fn local_addr(s: &InetSocket) -> String {
    match s.local {
        IpAddr::V6(a) if a.is_unspecified() && !s.v6only => "*".to_string(),
        a => a.to_string(),
    }
}

/// Socket inode to the lowest pid holding it and that pid's `comm`.
fn socket_owners(fs: &dyn Fs, proc_root: &str, wanted: &HashSet<u64>) -> HashMap<u64, (i64, String)> {
    let first = |hs: Vec<SocketHolder>| hs.into_iter().next().map(|h| (h.pid, h.command));
    socket_holders(fs, proc_root, wanted).into_iter().filter_map(|(inode, hs)| Some((inode, first(hs)?))).collect()
}

/// One descriptor on a socket, as an entry of `ss -p`'s `users:` names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SocketHolder {
    pub pid: i64,
    pub fd: i64,
    /// The process's `comm`.
    pub command: String,
}

/// Every descriptor on the `wanted` socket inodes, by pid then fd, from the `socket:[<inode>]`
/// links under `<proc_root>/<pid>/fd`. Without privilege only this user's processes are readable,
/// as for `ss -p`; a socket nobody visible holds has no entry.
pub(crate) fn socket_holders(fs: &dyn Fs, proc_root: &str, wanted: &HashSet<u64>) -> HashMap<u64, Vec<SocketHolder>> {
    let mut holders: HashMap<u64, Vec<SocketHolder>> = HashMap::new();
    if wanted.is_empty() {
        return holders;
    }
    for pid in numeric_entries(fs, Path::new(proc_root)) {
        let dir = Path::new(proc_root).join(pid.to_string());
        let fd_dir = dir.join("fd");
        let mut comm: Option<String> = None;
        for fd in numeric_entries(fs, &fd_dir) {
            let Ok(target) = fs.read_link(&fd_dir.join(fd.to_string())) else { continue };
            let Some(inode) = socket_inode(&target.to_string_lossy()).filter(|i| wanted.contains(i)) else { continue };
            let command = comm.get_or_insert_with(|| {
                fs.read(&dir.join("comm")).map(|b| String::from_utf8_lossy(&b).trim_end_matches('\n').to_string()).unwrap_or_default()
            });
            holders.entry(inode).or_default().push(SocketHolder { pid, fd, command: command.clone() });
        }
    }
    holders
}

/// The numbered entries of a `/proc` directory in numeric order; none when it is unreadable.
fn numeric_entries(fs: &dyn Fs, dir: &Path) -> Vec<i64> {
    let entries = fs.read_dir(dir).unwrap_or_default();
    let mut ids: Vec<i64> = entries.iter().filter_map(|e| e.name.parse().ok()).filter(|&n| n >= 0).collect();
    ids.sort_unstable();
    ids
}

/// What `ss -tinpe` reports for each connected TCP socket a visible process holds: its byte
/// counters and cookie, under the lowest pid holding it.
pub(super) fn socket_bytes(kernel: &dyn Kernel, fs: &dyn Fs, proc_root: &str) -> io::Result<Vec<SocketBytes>> {
    let socks = kernel.tcp_traffic(CONNECTED_STATES)?;
    let owners = socket_owners(fs, proc_root, &inodes(&socks));
    let ifaces = Interfaces::of(fs, &socks);
    let count = |n: u64| i64::try_from(n).unwrap_or(i64::MAX);
    Ok(socks
        .iter()
        .filter_map(|s| {
            let (pid, command) = owners.get(&s.inode).cloned()?;
            Some(SocketBytes {
                pid,
                command,
                state: state_name(s.state).to_string(),
                cookie: if s.cookie == 0 { String::new() } else { format!("{:x}", s.cookie) },
                local_addr: ifaces.local(s),
                remote_addr: remote(s),
                bytes_in: count(s.bytes_received),
                bytes_out: count(s.bytes_acked),
            })
        })
        .collect())
}

/// The inodes to look owners up for; 0 is a socket no descriptor refers to any more.
pub(crate) fn inodes(socks: &[InetSocket]) -> HashSet<u64> {
    socks.iter().map(|s| s.inode).filter(|&i| i != 0).collect()
}

/// `ss`'s name of a TCP state.
fn state_name(state: u8) -> &'static str {
    match state {
        1 => "ESTAB",
        2 => "SYN-SENT",
        4 => "FIN-WAIT-1",
        5 => "FIN-WAIT-2",
        8 => "CLOSE-WAIT",
        9 => "LAST-ACK",
        11 => "CLOSING",
        _ => "UNKNOWN",
    }
}

/// Interface names by index, for the `%iface` that `ss` prints on a socket bound to one.
pub(crate) struct Interfaces(HashMap<u32, String>);

impl Interfaces {
    /// Read from `/sys/class/net`, only when one of `socks` is bound to an interface.
    pub(crate) fn of(fs: &dyn Fs, socks: &[InetSocket]) -> Interfaces {
        let mut names = HashMap::new();
        if socks.iter().any(|s| s.ifindex != 0) {
            let root = Path::new("/sys/class/net");
            for e in fs.read_dir(root).unwrap_or_default() {
                let Ok(raw) = fs.read(&root.join(&e.name).join("ifindex")) else { continue };
                if let Ok(index) = String::from_utf8_lossy(&raw).trim().parse() {
                    names.insert(index, e.name);
                }
            }
        }
        Interfaces(names)
    }

    /// The local `addr:port` as `ss` prints it: `0.0.0.0:22`, `[::1]:80`, `127.0.0.53%lo:53`,
    /// and `*:80` for a dual-stack IPv6 wildcard.
    pub(crate) fn local(&self, s: &InetSocket) -> String {
        let host = match s.local {
            IpAddr::V6(a) if a.is_unspecified() && !s.v6only => "*".to_string(),
            a => bracketed(a),
        };
        let scope = match (s.ifindex, self.0.get(&s.ifindex)) {
            (0, _) => String::new(),
            (_, Some(name)) => format!("%{name}"),
            (index, None) => format!("%if{index}"),
        };
        format!("{host}{scope}:{}", s.local_port)
    }
}

/// The remote `addr:port` as `ss` prints it.
pub(crate) fn remote(s: &InetSocket) -> String {
    format!("{}:{}", bracketed(s.remote), s.remote_port)
}

fn bracketed(a: IpAddr) -> String {
    match a {
        IpAddr::V4(a) => a.to_string(),
        IpAddr::V6(a) => format!("[{a}]"),
    }
}

/// The inode of a `socket:[<inode>]` fd link.
fn socket_inode(link: &str) -> Option<u64> {
    link.strip_prefix("socket:[")?.strip_suffix(']')?.parse().ok()
}

#[cfg(test)]
mod tests;
