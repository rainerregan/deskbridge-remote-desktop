//! Finding hosts on the local network, so nobody has to type an address.
//!
//! A viewer sends a short question as a UDP broadcast. Every host that
//! hears it answers the sender with its name and the port it serves.
//! Nothing here is secret, and nothing here is trusted: the password
//! exchange that follows proves a host is the right one, whoever answered.

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use crate::{DEFAULT_PORT, PROTOCOL_VERSION};

/// The UDP port hosts answer on, whichever TCP port they serve.
pub const DISCOVERY_PORT: u16 = DEFAULT_PORT;

const QUESTION: &[u8] = b"DeskBridge?";
const ANSWER: &str = "DeskBridge!";
const MAX_NAME: usize = 64;
const MAX_OS: usize = 16;

/// A host that answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// Where to connect: the address the answer came from, with the port
    /// the host said it serves.
    pub addr: SocketAddr,
    pub name: String,
    pub os: String,
    /// The protocol the host speaks. A viewer can only use a host whose
    /// number is its own [`PROTOCOL_VERSION`].
    pub protocol: u32,
}

impl Found {
    /// Whether this viewer and that host are the same version.
    pub fn usable(&self) -> bool {
        self.protocol == PROTOCOL_VERSION
    }
}

/// Host side: answer every question that arrives on `socket` (bound to
/// [`DISCOVERY_PORT`]) with this host's `name`, `os` and TCP `port`. Returns
/// only when the socket fails.
pub fn answer_questions(socket: &UdpSocket, name: &str, os: &str, port: u16) -> io::Result<()> {
    let answer = answer_text(name, os, port);
    let mut buf = [0u8; 64];
    loop {
        let (len, from) = match socket.recv_from(&mut buf) {
            Ok(received) => received,
            // Windows reports an earlier answer that nobody was listening
            // for as an error on the next read. A timeout is not an error.
            Err(e) if matches!(e.kind(), io::ErrorKind::ConnectionReset | io::ErrorKind::TimedOut) => continue,
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => continue,
            Err(e) => return Err(e),
        };
        // Only this network is told anything, so the host is no use to
        // someone bouncing traffic off it from elsewhere.
        if &buf[..len] == QUESTION && is_local(from.ip()) {
            let _ = socket.send_to(answer.as_bytes(), from);
        }
    }
}

/// Viewer side: ask the local network which hosts are there, and wait
/// `patience` for answers. The addresses in `also` are asked directly: that
/// reaches a host broadcasts don't (one on another subnet), and shows
/// whether a host used before is up.
pub fn find(patience: Duration, also: &[IpAddr]) -> Vec<Found> {
    let mut targets = vec![
        SocketAddr::from((Ipv4Addr::BROADCAST, DISCOVERY_PORT)),
        SocketAddr::from((Ipv4Addr::LOCALHOST, DISCOVERY_PORT)),
    ];
    // Most home networks are a /24: their own broadcast address gets
    // through where the general one is filtered.
    if let Some(IpAddr::V4(ip)) = lan_ip() {
        let [a, b, c, _] = ip.octets();
        targets.push(SocketAddr::from((Ipv4Addr::new(a, b, c, 255), DISCOVERY_PORT)));
    }
    targets.extend(also.iter().map(|ip| SocketAddr::new(*ip, DISCOVERY_PORT)));
    ask(patience, &targets)
}

/// This machine's address on the local network, if it has one.
pub fn lan_ip() -> Option<IpAddr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect("192.0.2.1:9").ok()?; // TEST-NET-1, never routed to anyone
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_unspecified()).then_some(ip)
}

fn ask(patience: Duration, targets: &[SocketAddr]) -> Vec<Found> {
    // One socket on the network's own address, so that on a PC with
    // several adapters the broadcast leaves through the right one, and one
    // without an address for everything else (this machine, say).
    let mut sockets = Vec::new();
    if let Some(ip) = lan_ip()
        && let Ok(socket) = UdpSocket::bind((ip, 0))
    {
        sockets.push(socket);
    }
    if let Ok(socket) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) {
        sockets.push(socket);
    }
    for socket in &sockets {
        let _ = socket.set_broadcast(true);
        let _ = socket.set_read_timeout(Some(Duration::from_millis(40)));
        for target in targets {
            let _ = socket.send_to(QUESTION, target);
        }
    }

    let deadline = Instant::now() + patience;
    let mut found: Vec<Found> = Vec::new();
    let mut buf = [0u8; 512];
    while Instant::now() < deadline && !sockets.is_empty() {
        for socket in &sockets {
            if let Ok((len, from)) = socket.recv_from(&mut buf)
                && let Some(host) = parse_answer(&buf[..len], from.ip())
                && !found.contains(&host)
            {
                found.push(host);
            }
        }
    }
    // A host on this machine answers on both its addresses: keep the one
    // other machines would use too.
    let on_the_network: Vec<Found> = found.iter().filter(|host| !host.addr.ip().is_loopback()).cloned().collect();
    found.retain(|host| {
        !host.addr.ip().is_loopback()
            || !on_the_network.iter().any(|other| other.name == host.name && other.addr.port() == host.addr.port())
    });
    found.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then(a.addr.cmp(&b.addr)));
    found
}

fn answer_text(name: &str, os: &str, port: u16) -> String {
    format!("{ANSWER}\n{PROTOCOL_VERSION}\n{port}\n{}\n{}", clean(os, MAX_OS), clean(name, MAX_NAME))
}

/// An answer is five lines: the greeting, protocol, port, system, name.
fn parse_answer(bytes: &[u8], from: IpAddr) -> Option<Found> {
    let mut lines = std::str::from_utf8(bytes).ok()?.split('\n');
    if lines.next()? != ANSWER {
        return None;
    }
    let protocol = lines.next()?.parse().ok()?;
    let port: u16 = lines.next()?.parse().ok().filter(|port| *port != 0)?;
    let os = clean(lines.next()?, MAX_OS);
    let name = clean(lines.next()?, MAX_NAME);
    let name = if name.is_empty() { from.to_string() } else { name };
    Some(Found { addr: SocketAddr::new(from, port), name, os, protocol })
}

/// What a stranger sent is shown to the user: keep it short and printable.
fn clean(text: &str, max: usize) -> String {
    text.chars().filter(|c| !c.is_control()).take(max).collect::<String>().trim().to_string()
}

/// Whether `ip` belongs to this machine or a private network.
fn is_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        // Unique local (fc00::/7) and link-local (fe80::/10) addresses.
        IpAddr::V6(ip) => ip.is_loopback() || (ip.segments()[0] & 0xfe00) == 0xfc00 || (ip.segments()[0] & 0xffc0) == 0xfe80,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_answers_a_viewer_that_asks() {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let at = socket.local_addr().unwrap();
        std::thread::spawn(move || answer_questions(&socket, "Rainer's Mac", "macos", 6001));

        let found = ask(Duration::from_millis(400), &[at]);
        let expected = Found {
            addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 6001)),
            name: "Rainer's Mac".into(),
            os: "macos".into(),
            protocol: PROTOCOL_VERSION,
        };
        assert_eq!(found, [expected]);
        assert!(found[0].usable());
    }

    #[test]
    fn nobody_answering_is_no_hosts() {
        let silent = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        assert!(ask(Duration::from_millis(120), &[silent.local_addr().unwrap()]).is_empty());
    }

    #[test]
    fn answers_are_read_carefully() {
        let from = IpAddr::from([192, 168, 1, 23]);
        let host = parse_answer(b"DeskBridge!\n8\n5960\nmacos\nStudio", from).unwrap();
        assert_eq!((host.addr.to_string().as_str(), host.name.as_str(), host.protocol), ("192.168.1.23:5960", "Studio", 8));
        // A name can't smuggle in line breaks or go on for ever.
        let long = format!("DeskBridge!\n8\n5960\nmacos\n{}\u{7}!", "x".repeat(200));
        assert_eq!(parse_answer(long.as_bytes(), from).unwrap().name.len(), MAX_NAME);
        // A host without a name is shown by its address.
        assert_eq!(parse_answer(b"DeskBridge!\n8\n5960\nmacos\n", from).unwrap().name, "192.168.1.23");
        for bad in [&b"DeskBridge?"[..], b"hello", b"DeskBridge!\n8\n0\nmacos\nx", b"DeskBridge!\nx\n1\nmacos\nx", b"\xff\xfe"] {
            assert!(parse_answer(bad, from).is_none(), "{bad:?}");
        }
        assert_eq!(parse_answer(answer_text("A\nB", "windows", 7000).as_bytes(), from).unwrap().name, "AB");
    }

    #[test]
    fn only_the_local_network_gets_an_answer() {
        for local in ["127.0.0.1", "192.168.18.51", "10.0.0.7", "172.16.4.4", "169.254.3.3", "::1", "fd00::1", "fe80::1"] {
            assert!(is_local(local.parse().unwrap()), "{local}");
        }
        for remote in ["8.8.8.8", "172.32.0.1", "2001:db8::1"] {
            assert!(!is_local(remote.parse().unwrap()), "{remote}");
        }
    }
}
