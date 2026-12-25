use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use spectra_base::env::MapEnv;
use spectra_base::hostos::Kind;
use spectra_base::proc::{FakeRunner, match_exact};
use spectra_sys::kernel::{FixedKernel, InetSocket, NoKernel, Proto, TCP_CLOSE, TCP_ESTABLISHED, TCP_LISTEN};

use super::super::{Host, State, collect};
use crate::testfs::MapFs;

fn sock(proto: Proto, state: u8, local: IpAddr, port: u16, inode: u64) -> InetSocket {
    InetSocket {
        proto,
        state,
        local,
        local_port: port,
        remote: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        remote_port: 0,
        ifindex: 0,
        v6only: false,
        uid: 0,
        inode,
        cookie: 0,
        bytes_acked: 0,
        bytes_received: 0,
    }
}

fn v4(a: u8, b: u8, c: u8, d: u8) -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(a, b, c, d))
}

/// The sockets behind `contract/cases/network/json-linux`'s recorded `ss` output: the same
/// listeners (the `%lo` scope is an ifindex, `[::]` a v6-only wildcard, `*` a dual-stack one)
/// and two established connections.
fn recorded_kernel() -> FixedKernel {
    let any6 = IpAddr::V6(Ipv6Addr::UNSPECIFIED);
    let resolved = InetSocket { ifindex: 1, ..sock(Proto::Tcp, TCP_LISTEN, v4(127, 0, 0, 53), 53, 6001) };
    let nginx = InetSocket { v6only: true, ..sock(Proto::Tcp, TCP_LISTEN, any6, 443, 10116) };
    FixedKernel {
        sockets: Some(vec![
            sock(Proto::Tcp, TCP_LISTEN, v4(0, 0, 0, 0), 22, 7893),
            resolved,
            sock(Proto::Tcp, TCP_ESTABLISHED, v4(10, 0, 0, 5), 22, 0),
            sock(Proto::Tcp, TCP_ESTABLISHED, v4(10, 0, 0, 5), 51002, 0),
            nginx,
            sock(Proto::Tcp, TCP_LISTEN, any6, 9100, 9100),
            InetSocket { ifindex: 1, ..sock(Proto::Udp, TCP_CLOSE, v4(127, 0, 0, 53), 53, 6002) },
            sock(Proto::Udp, TCP_CLOSE, v4(0, 0, 0, 0), 5353, 5353),
            sock(Proto::Udp, TCP_CLOSE, v4(0, 0, 0, 0), 0, 1),
        ]),
        statvfs: None,
    }
}

/// `/proc` with each owner's comm and fd links; nginx's socket is shared by two workers.
fn recorded_proc() -> MapFs {
    MapFs::new([
        ("/proc/600/comm", "systemd-resolve\n"),
        ("/proc/789/comm", "sshd\n"),
        ("/proc/1011/comm", "nginx\n"),
        ("/proc/1012/comm", "nginx\n"),
        ("/proc/self/comm", "spectra\n"),
    ])
    .with_links([
        ("/proc/600/fd/13", "socket:[6002]"),
        ("/proc/600/fd/14", "socket:[6001]"),
        ("/proc/600/fd/2", "/dev/null"),
        ("/proc/789/fd/3", "socket:[7893]"),
        ("/proc/1012/fd/6", "socket:[10116]"),
        ("/proc/1011/fd/6", "socket:[10116]"),
    ])
}

fn recorded_ss() -> FakeRunner {
    #[derive(serde::Deserialize)]
    struct Call {
        args: Vec<String>,
        stdout: String,
    }
    let calls: Vec<Call> =
        serde_json::from_str(include_str!("../../../../../contract/cases/network/json-linux/calls.json")).expect("calls");
    let r = FakeRunner::new();
    for c in calls {
        let args: Vec<&str> = c.args.iter().map(String::as_str).collect();
        r.on_stdout(match_exact("ss", &args), c.stdout);
    }
    r
}

fn sockets_of(s: &State) -> (Vec<super::ListeningPort>, i64) {
    (s.listening_ports.clone(), s.established_connections_count)
}

#[test]
fn sock_diag_matches_the_recorded_ss_output() {
    let env = MapEnv::default();
    let fs = recorded_proc();
    let (ss, none) = (recorded_ss(), FakeRunner::new());
    let kernel = recorded_kernel();
    let native = collect(&Host { os: Kind::Linux, runner: &none, fs: &fs, env: &env, kernel: &kernel });
    let old = collect(&Host { os: Kind::Linux, runner: &ss, fs: &fs, env: &env, kernel: &NoKernel });
    assert_eq!(sockets_of(&native), sockets_of(&old));
    assert_eq!(old.listening_ports.len(), 6, "the recorded case lists six listeners");
    assert!(none.calls().is_empty(), "no ss when netlink answers: {:?}", none.calls());
}

#[test]
fn an_unavailable_kernel_falls_back_to_ss() {
    let (env, fs) = (MapEnv::default(), MapFs::default());
    let ss = recorded_ss();
    let s = collect(&Host { os: Kind::Linux, runner: &ss, fs: &fs, env: &env, kernel: &NoKernel });
    let args: Vec<Vec<String>> = ss.calls().into_iter().filter(|c| c.name == "ss").map(|c| c.args).collect();
    assert_eq!(args, [["-tlnp"], ["-ulnp"], ["-tan"]]);
    assert_eq!(s.established_connections_count, 2);
}

#[test]
fn shared_sockets_go_to_the_lowest_pid_and_unreadable_owners_stay_blank() {
    let fs = recorded_proc();
    let ports = super::listeners(&recorded_kernel(), &fs, "/proc").expect("listeners");
    let nginx = ports.iter().find(|p| p.port == 443).expect("443");
    assert_eq!((nginx.pid, nginx.command.as_str(), nginx.local_addr.as_str()), (1011, "nginx", "::"));
    let exporter = ports.iter().find(|p| p.port == 9100).expect("9100");
    assert_eq!((exporter.pid, exporter.command.as_str(), exporter.local_addr.as_str()), (0, "", "*"));
    assert!(!ports.iter().any(|p| p.port == 0), "port 0 is not a listener");
}

#[test]
fn socket_inode_reads_only_socket_links() {
    assert_eq!(super::socket_inode("socket:[12345]"), Some(12345));
    assert_eq!(super::socket_inode("pipe:[12345]"), None);
    assert_eq!(super::socket_inode("socket:[x]"), None);
}

/// Each `ss -tinpeH` poll recorded in `contract/cases/network-top/json-linux`, as the kernel would
/// have answered it: `(local, remote, inode, cookie, acked, received)`.
type Row = (&'static str, &'static str, u64, u64, u64, u64);

const POLLS: [&[Row]; 3] = [
    &[
        ("10.0.0.5:51000", "140.82.112.3:443", 1, 0x3c, 100, 1000),
        ("[2001:db8::5]:40112", "[2606:4700::1]:443", 2, 0xa1, 0, 0),
        ("127.0.0.1:5432", "127.0.0.1:41000", 3, 0x9f, 10, 20),
        ("10.0.0.5:5432", "10.0.0.9:41000", 9, 0x77, 100, 200),
    ],
    &[
        ("10.0.0.5:51000", "140.82.112.3:443", 1, 0x3c, 1100, 501_000),
        ("[2001:db8::5]:40112", "[2606:4700::1]:443", 2, 0xa1, 50, 4096),
        ("127.0.0.1:5432", "127.0.0.1:41000", 3, 0x9f, 10, 20),
        ("10.0.0.5:5432", "10.0.0.9:41000", 9, 0x77, 100, 200),
    ],
    &[
        ("10.0.0.5:51000", "140.82.112.3:443", 1, 0x3c, 2100, 1_201_000),
        ("[2001:db8::5]:40112", "[2606:4700::1]:443", 4, 0xa2, 10, 100),
        ("10.0.0.5:51010", "151.101.1.69:443", 5, 0, 5, 9000),
    ],
];

fn traffic(rows: &[Row]) -> FixedKernel {
    let sockets = rows
        .iter()
        .map(|&(local, remote, inode, cookie, bytes_acked, bytes_received)| {
            let (l, r): (std::net::SocketAddr, std::net::SocketAddr) = (local.parse().expect("local"), remote.parse().expect("remote"));
            InetSocket {
                remote: r.ip(),
                remote_port: r.port(),
                cookie,
                bytes_acked,
                bytes_received,
                ..sock(Proto::Tcp, TCP_ESTABLISHED, l.ip(), l.port(), inode)
            }
        })
        .collect();
    FixedKernel { sockets: Some(sockets), statvfs: None }
}

#[test]
fn socket_bytes_match_every_recorded_ss_poll() {
    #[derive(serde::Deserialize)]
    struct Call {
        stdout: String,
    }
    let calls: Vec<Call> =
        serde_json::from_str(include_str!("../../../../../contract/cases/network-top/json-linux/calls.json")).expect("calls");
    // Inode 9 is another user's: nobody visible holds it, so ss printed no `users:`.
    let fs = MapFs::new([("/proc/101/comm", "python3\n"), ("/proc/102/comm", "node\n")]).with_links([
        ("/proc/101/fd/5", "socket:[1]"),
        ("/proc/101/fd/6", "socket:[5]"),
        ("/proc/102/fd/5", "socket:[2]"),
        ("/proc/102/fd/6", "socket:[3]"),
        ("/proc/102/fd/7", "socket:[4]"),
    ]);
    assert_eq!(calls.len(), POLLS.len());
    for (call, rows) in calls.iter().zip(POLLS) {
        let native = super::socket_bytes(&traffic(rows), &fs, "/proc").expect("sock_diag");
        assert_eq!(native, super::super::parse_ss_tcp_info(&call.stdout));
    }
}

#[test]
fn addresses_read_as_ss_prints_them() {
    let fs = MapFs::new([("/sys/class/net/lo/ifindex", "1\n"), ("/sys/class/net/eth0/ifindex", "2\n")]);
    let any6 = IpAddr::V6(Ipv6Addr::UNSPECIFIED);
    let on = |ifindex, local| InetSocket { ifindex, ..sock(Proto::Tcp, TCP_LISTEN, local, 53, 1) };
    let mapped = IpAddr::V6(Ipv4Addr::new(10, 0, 0, 5).to_ipv6_mapped());
    let link_local = IpAddr::V6("fe80::1".parse().expect("v6"));
    let v6only = InetSocket { v6only: true, ..on(0, any6) };
    let socks = [on(0, v4(0, 0, 0, 0)), on(1, v4(127, 0, 0, 53)), on(2, link_local), on(9, any6), v6only, on(0, mapped)];
    let ifaces = super::Interfaces::of(&fs, &socks);
    let got: Vec<String> = socks.iter().map(|s| ifaces.local(s)).collect();
    assert_eq!(got, ["0.0.0.0:53", "127.0.0.53%lo:53", "[fe80::1]%eth0:53", "*%if9:53", "[::]:53", "[::ffff:10.0.0.5]:53"]);
}
