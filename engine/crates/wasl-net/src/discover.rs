//! Finding devices on the local network (docs/DEVICE_SYNC.md §7, FR-N5).
//!
//! A device announces only a random [`Token`] chosen at each start and the port of its QUIC
//! endpoint, never its device ID or name: someone listening on the network learns that a Wasl
//! device is there, nothing about whose. Who it is comes out of the TLS handshake, which succeeds
//! only with a key the group trusts.
//!
//! Two ways, used together:
//! - **mDNS** ([`Lan`]): service `_wasl._udp.local.`, instance name = the token in hex, SRV port =
//!   the QUIC port.
//! - **Broadcast probe** ([`respond`], [`probe`]), for networks that drop multicast: the asking
//!   device sends `WASL?` + its token to the broadcast address on [`PROBE_PORT`]; every device
//!   listening there answers `WASL!` + its token + its QUIC port (big-endian) to the sender.
//!   Anything else is ignored, a device does not answer its own probe, and answers are
//!   rate-limited ([`RateLimit`]) so the probe cannot be used to make devices flood a network.

use std::collections::HashMap;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV6};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use if_addrs::{IfAddr, Interface};
use mdns_sd::{IfKind, IfPredicate, MDNS_PORT, ScopedIp, ServiceDaemon, ServiceEvent, ServiceInfo};
use tokio::net::UdpSocket;

use crate::nets::in_tailscale_range;
use crate::rendezvous::is_lan_ip;

/// The mDNS service type.
pub const SERVICE_TYPE: &str = "_wasl._udp.local.";
/// The mDNS service type of a device that has a pairing open: announced only while the person has
/// a code on screen, with the same random token and QUIC port as [`SERVICE_TYPE`] and nothing
/// derived from the code. A joiner holding a typed short code browses this to find who to try.
pub const PAIRING_SERVICE_TYPE: &str = "_wasl-pair._udp.local.";
/// The UDP port devices listen on for broadcast probes.
pub const PROBE_PORT: u16 = 41_414;

const PROBE_MAGIC: &[u8; 5] = b"WASL?";
const REPLY_MAGIC: &[u8; 5] = b"WASL!";
const TOKEN_LEN: usize = 16;
/// Most addresses kept for one announced device (security review 2026-10: anyone on the network
/// can announce, so what one announcement makes this device dial is bounded).
pub const MAX_FOUND_ADDRS: usize = 8;

/// Why discovery could not start.
#[derive(Debug, thiserror::Error)]
pub enum DiscoverError {
    #[error("mDNS: {0}")]
    Mdns(String),
    #[error("i/o: {0}")]
    Io(#[from] std::io::Error),
}

fn mdns_error(e: mdns_sd::Error) -> DiscoverError {
    DiscoverError::Mdns(e.to_string())
}

/// A random value a device announces instead of its identity; new at every start.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Token(pub [u8; TOKEN_LEN]);

impl Token {
    pub fn random() -> Self {
        let mut b = [0u8; TOKEN_LEN];
        getrandom::fill(&mut b).expect("the OS random source is available");
        Token(b)
    }

    pub fn to_hex(&self) -> String {
        self.0.iter().map(|b| format!("{b:02x}")).collect()
    }

    pub fn from_hex(s: &str) -> Option<Self> {
        if s.len() != 2 * TOKEN_LEN || !s.bytes().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        let mut b = [0u8; TOKEN_LEN];
        for (i, out) in b.iter_mut().enumerate() {
            *out = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
        }
        Some(Token(b))
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Token({})", self.to_hex())
    }
}

/// A device seen on the network: its token and where its QUIC endpoint may be reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub token: Token,
    pub addrs: Vec<SocketAddr>,
}

/// An address on one of this device's interfaces, by the number the system gives that.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct OnInterface {
    pub interface: u32,
    pub ip: IpAddr,
}

/// What a [`Browser`] says about one device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Seen {
    /// It is announced, at these addresses. None when none of them is on a local network. And all it
    /// is announced with, each on the interface of this device that heard it.
    Here(Found, Vec<OnInterface>),
    /// Its announcement was taken back, or nobody answers for it any more.
    Gone(Token),
}

/// What systems call their mobile-data interfaces: Android (`rmnet`, `ccmni`, `seth_`, and `v4-` or
/// `clat` for IPv4 over an IPv6 carrier), Apple (`pdp_ip`), Linux (`wwan`, `wwp`, `ppp`), Windows.
const MOBILE_NAMES: [&str; 13] = [
    "rmnet", "r_rmnet", "ccmni", "cc2mni", "ccemni", "seth_", "v4-", "clat", "pdp_ip", "wwan", "wwp", "ppp",
    "cellular",
];

/// Whether discovery runs on `on`, one address of one interface among `all` of them: on this
/// device itself and on home networks only. mDNS answers a question whoever asks it, so where
/// someone beyond the home network could ask, it must not listen:
/// - not on mobile data, a network without room for a second device beside the router (what
///   carriers and VPNs often give), or Tailscale;
/// - not on an interface with an IPv4 address that is not a home network's;
/// - over IPv4 alone on one with a public IPv6 address, which home routers give every device.
///
/// An interface the system marks as point to point is not judged here: `mdns_sd` leaves those out
/// itself. Check that it still does when it is updated.
fn home_network(on: &Interface, all: &[Interface]) -> bool {
    if on.is_loopback() {
        return true;
    }
    let name = on.name.to_ascii_lowercase();
    if MOBILE_NAMES.iter().any(|m| name.starts_with(m)) || name.contains("mobile broadband") {
        return false;
    }
    let home = |i: &Interface| match &i.addr {
        IfAddr::V4(v4) => is_lan_ip(i.ip()) && v4.prefixlen < 30,
        IfAddr::V6(_) => is_lan_ip(i.ip()) && !in_tailscale_range(i.ip()),
    };
    // By name or index: Linux lists an address with a label under that name, and Windows may number
    // IPv4 and IPv6 apart. The daemon tells questions apart by interface and family alone, so one
    // address decides for the others.
    let same = |i: &&Interface| i.index == on.index || i.name == on.name;
    let mut same = all.iter().filter(same).chain([on]);
    same.all(|i| home(i) || (i.ip().is_ipv6() && on.ip().is_ipv4()))
}

/// [`home_network`] for each interface asked about, among those `lister` gives at that moment. When
/// it gives none the answer is no.
fn home_networks(
    lister: impl Fn() -> std::io::Result<Vec<Interface>> + Send + Sync,
) -> impl Fn(&Interface) -> bool + Send + Sync {
    let seen: Mutex<Option<(Instant, Vec<Interface>)>> = Mutex::new(None);
    move |on| {
        let mut seen = seen.lock().unwrap_or_else(|p| p.into_inner());
        // One look serves the questions of one round, which come at once. No longer: an address
        // that came after the look would not count.
        if seen
            .as_ref()
            .is_none_or(|(at, _)| at.elapsed() >= Duration::from_millis(100))
        {
            *seen = lister().ok().map(|all| (Instant::now(), all));
        }
        seen.as_ref().is_some_and(|(_, all)| home_network(on, all))
    }
}

/// This device's addresses on home networks, where discovery runs: not those of this device alone.
pub fn home_addrs() -> Vec<OnInterface> {
    home_addrs_of(&if_addrs::get_if_addrs().unwrap_or_default())
}

fn home_addrs_of(all: &[Interface]) -> Vec<OnInterface> {
    // What `mdns_sd` leaves out by itself, whatever it is told: nothing is announced there.
    let left_out = |i: &Interface| {
        !i.is_oper_up() || i.is_p2p() || ["awdl", "llw"].iter().any(|n| i.name.starts_with(n))
    };
    let on = all
        .iter()
        .filter(|i| !i.is_loopback() && !left_out(i) && home_network(i, all));
    // Numbered as `mdns_sd` does it, to compare with what it hears.
    on.map(|i| OnInterface {
        interface: i.index.unwrap_or(0),
        ip: i.ip(),
    })
    .collect()
}

/// mDNS announcing and browsing on home networks alone. Runs its own background thread until
/// [`Lan::shutdown`] or drop.
pub struct Lan {
    daemon: ServiceDaemon,
}

impl Lan {
    pub fn new() -> Result<Self, DiscoverError> {
        // every address: mDNS is multicast. Tests keep discovery off.
        Self::listing(MDNS_PORT, if_addrs::get_if_addrs)
    }

    /// Tests use a port of their own: the system and other programs answer on mDNS's.
    fn listing(
        port: u16,
        lister: impl Fn() -> std::io::Result<Vec<Interface>> + Send + Sync + 'static,
    ) -> Result<Self, DiscoverError> {
        // every address: mDNS is multicast. Tests keep discovery off.
        let daemon = ServiceDaemon::new_with_port(port).map_err(mdns_error)?;
        // Before anything is announced. The daemon asks again about every interface each 5 s
        // (`mdns_sd::IP_CHECK_INTERVAL_IN_SECS_DEFAULT`), so this follows the networks.
        let home = home_networks(lister);
        let elsewhere = IfPredicate::new(move |on| !home(on));
        daemon
            .disable_interface(IfKind::Predicate(elsewhere))
            .map_err(mdns_error)?;
        Ok(Self { daemon })
    }

    /// Announces `token` with the QUIC `port` on every home network.
    pub fn announce(&self, token: Token, port: u16) -> Result<(), DiscoverError> {
        self.announce_as(SERVICE_TYPE, token, port)
    }

    /// Announces "a pairing is open here" (see [`PAIRING_SERVICE_TYPE`]) until
    /// [`Lan::stop_announcing_pairing`].
    pub fn announce_pairing(&self, token: Token, port: u16) -> Result<(), DiscoverError> {
        self.announce_as(PAIRING_SERVICE_TYPE, token, port)
    }

    /// Takes the pairing announcement of `token` back.
    pub fn stop_announcing_pairing(&self, token: Token) {
        let _ = self
            .daemon
            .unregister(&format!("{}.{PAIRING_SERVICE_TYPE}", token.to_hex()));
    }

    fn announce_as(&self, service_type: &str, token: Token, port: u16) -> Result<(), DiscoverError> {
        let name = token.to_hex();
        // Each service gets its own host name: withdrawing one must not pull the address
        // records the other relies on.
        let host = if service_type == PAIRING_SERVICE_TYPE {
            format!("{name}-pair.local.")
        } else {
            format!("{name}.local.")
        };
        let info = ServiceInfo::new(service_type, &name, &host, (), port, None)
            .map_err(mdns_error)?
            .enable_addr_auto();
        self.daemon.register(info).map_err(mdns_error)
    }

    /// Starts looking for other devices.
    pub fn browse(&self) -> Result<Browser, DiscoverError> {
        self.browse_as(SERVICE_TYPE)
    }

    /// Starts looking for devices with a pairing open.
    pub fn browse_pairing(&self) -> Result<Browser, DiscoverError> {
        self.browse_as(PAIRING_SERVICE_TYPE)
    }

    fn browse_as(&self, service_type: &'static str) -> Result<Browser, DiscoverError> {
        Ok(Browser {
            events: self.daemon.browse(service_type).map_err(mdns_error)?,
            service_type,
        })
    }

    pub fn shutdown(self) {}
}

impl Drop for Lan {
    fn drop(&mut self) {
        // The daemon's thread does not end by itself, and would go on answering.
        let _ = self.daemon.shutdown();
    }
}

/// The token in an announced name `<token>.<service_type>` (service type matched ignoring case,
/// as mDNS does).
fn instance_token(fullname: &str, service_type: &str) -> Option<Token> {
    let cut = fullname.len().checked_sub(service_type.len())?;
    let (instance, suffix) = (fullname.get(..cut)?, fullname.get(cut..)?);
    if !suffix.eq_ignore_ascii_case(service_type) {
        return None;
    }
    Token::from_hex(instance.strip_suffix('.')?)
}

/// Devices found by mDNS, as they resolve.
pub struct Browser {
    events: mdns_sd::Receiver<ServiceEvent>,
    service_type: &'static str,
}

impl Browser {
    /// The next device resolved; `None` once discovery has stopped. Includes this device's own
    /// announcement: compare tokens to skip it.
    pub async fn next(&mut self) -> Option<Found> {
        loop {
            match self.next_seen().await? {
                Seen::Here(found, _) if !found.addrs.is_empty() => return Some(found),
                _ => {}
            }
        }
    }

    /// The next device that came, changed or went; `None` once discovery has stopped. This device's
    /// own announcement is among them, as heard back from its interfaces. What that says, in
    /// `mdns_sd` 0.21.6 (check it when that is updated):
    /// - An address is announced only once the socket of its kind (IPv4 or IPv6) was opened and has
    ///   joined the multicast group on its interface. So one that is heard shows that both worked.
    /// - It expires within two minutes once nothing is heard on that interface any more. But a question
    ///   for an IPv4 address that comes in over IPv6 is answered there, and an answer doesn't say
    ///   which of the two it came over. So a socket that stops working later doesn't show while the
    ///   other kind still works on the same interface.
    pub async fn next_seen(&mut self) -> Option<Seen> {
        loop {
            // Any host on the network can announce; a name that does not fit is skipped like
            // any other bad entry, never the end of browsing.
            match self.events.recv_async().await.ok()? {
                ServiceEvent::ServiceResolved(service) => {
                    let Some(token) = instance_token(&service.fullname, self.service_type) else {
                        continue;
                    };
                    let addrs = lan_addrs(service.addresses.iter().map(|ip| socket_addr(ip, service.port)));
                    let heard = service.addresses.iter().flat_map(heard_on).collect();
                    return Some(Seen::Here(Found { token, addrs }, heard));
                }
                ServiceEvent::ServiceRemoved(_, name) => {
                    if let Some(token) = instance_token(&name, self.service_type) {
                        return Some(Seen::Gone(token));
                    }
                }
                _ => {}
            }
        }
    }
}

/// The addresses worth dialing from an announcement: local-network addresses only (an
/// announcement naming a public address would turn discovery into dialing the internet, FR-N11),
/// no port 0, without repeats, at most [`MAX_FOUND_ADDRS`] (security review 2026-10).
pub fn lan_addrs(addrs: impl IntoIterator<Item = SocketAddr>) -> Vec<SocketAddr> {
    let mut out: Vec<SocketAddr> = addrs
        .into_iter()
        .filter(|a| a.port() != 0 && crate::rendezvous::is_lan_ip(a.ip()))
        .collect();
    out.sort();
    out.dedup();
    out.truncate(MAX_FOUND_ADDRS);
    out
}

/// An announced address on each interface that heard it.
fn heard_on(ip: &ScopedIp) -> Vec<OnInterface> {
    let on = match ip {
        ScopedIp::V4(v4) => v4.interface_ids(),
        ScopedIp::V6(v6) => std::slice::from_ref(v6.scope_id()),
        _ => &[],
    };
    let ip = ip.to_ip_addr();
    let on = on.iter().map(|i| OnInterface {
        interface: i.index,
        ip,
    });
    on.collect()
}

fn socket_addr(ip: &ScopedIp, port: u16) -> SocketAddr {
    match ip {
        ScopedIp::V6(v6) if v6.addr().is_unicast_link_local() => {
            SocketAddr::V6(SocketAddrV6::new(*v6.addr(), port, 0, v6.scope_id().index))
        }
        other => SocketAddr::new(other.to_ip_addr(), port),
    }
}

/// A broadcast-probe packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Packet {
    /// "Who is there?" from the device holding this token.
    Probe(Token),
    /// "Here": the answering device's token and QUIC port.
    Reply { token: Token, port: u16 },
}

impl Packet {
    pub fn encode(&self) -> Vec<u8> {
        match self {
            Packet::Probe(token) => [&PROBE_MAGIC[..], &token.0].concat(),
            Packet::Reply { token, port } => [&REPLY_MAGIC[..], &token.0, &port.to_be_bytes()].concat(),
        }
    }

    /// The packet in `bytes`, or `None` for anything else (wrong magic or length).
    pub fn decode(bytes: &[u8]) -> Option<Packet> {
        let (magic, rest) = bytes.split_at_checked(PROBE_MAGIC.len())?;
        let token = |b: &[u8]| -> Option<Token> { Some(Token(b.get(..TOKEN_LEN)?.try_into().ok()?)) };
        if magic == PROBE_MAGIC && rest.len() == TOKEN_LEN {
            return Some(Packet::Probe(token(rest)?));
        }
        if magic == REPLY_MAGIC && rest.len() == TOKEN_LEN + 2 {
            let port = u16::from_be_bytes([rest[TOKEN_LEN], rest[TOKEN_LEN + 1]]);
            return Some(Packet::Reply {
                token: token(rest)?,
                port,
            });
        }
        None
    }
}

/// Limits answers to probes: one per sender address per interval, and a total per second.
#[derive(Debug)]
pub struct RateLimit {
    per_source: Duration,
    per_second: u32,
    last: HashMap<IpAddr, Instant>,
    window: Option<Instant>,
    in_window: u32,
}

impl RateLimit {
    pub fn new(per_source: Duration, per_second: u32) -> Self {
        Self {
            per_source,
            per_second,
            last: HashMap::new(),
            window: None,
            in_window: 0,
        }
    }

    /// Whether to answer `from` at `now`; counts the answer if so.
    pub fn allow(&mut self, from: IpAddr, now: Instant) -> bool {
        match self.window {
            Some(start) if now.duration_since(start) < Duration::from_secs(1) => {}
            _ => {
                self.window = Some(now);
                self.in_window = 0;
            }
        }
        if self.in_window >= self.per_second {
            return false;
        }
        if let Some(&at) = self.last.get(&from)
            && now.duration_since(at) < self.per_source
        {
            return false;
        }
        if self.last.len() >= 1024 {
            let per_source = self.per_source;
            self.last.retain(|_, at| now.duration_since(*at) < per_source);
        }
        self.last.insert(from, now);
        self.in_window += 1;
        true
    }
}

impl Default for RateLimit {
    fn default() -> Self {
        Self::new(Duration::from_secs(1), 32)
    }
}

/// Opens the socket probes arrive on: all IPv4 interfaces, `port` (normally [`PROBE_PORT`]).
pub async fn bind_responder(port: u16) -> std::io::Result<UdpSocket> {
    // every address: any device on the network may ask. Tests open their own on loopback.
    let socket = UdpSocket::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, port))).await?;
    socket.set_broadcast(true)?;
    Ok(socket)
}

/// Answers probes on `socket` with `token` and the QUIC `port`, forever (or until the socket
/// fails). Spawn it.
pub async fn respond(socket: UdpSocket, token: Token, port: u16) -> std::io::Result<()> {
    let reply = Packet::Reply { token, port }.encode();
    let mut limit = RateLimit::default();
    let mut buf = [0u8; 64];
    loop {
        let (n, from) = match socket.recv_from(&mut buf).await {
            Ok(got) => got,
            // Windows reports an ICMP "port unreachable" from an earlier send as a receive error.
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => continue,
            Err(e) => return Err(e),
        };
        match Packet::decode(&buf[..n]) {
            Some(Packet::Probe(theirs)) if theirs != token && limit.allow(from.ip(), Instant::now()) => {
                let _ = socket.send_to(&reply, from).await;
            }
            _ => {}
        }
    }
}

/// The address probes go to by default: the IPv4 limited broadcast on [`PROBE_PORT`].
pub fn broadcast_target() -> SocketAddr {
    SocketAddr::from((Ipv4Addr::BROADCAST, PROBE_PORT))
}

/// Probes `targets` (normally [`broadcast_target`]) as `token` and collects the answers that
/// arrive within `wait`: each device's token and its QUIC address (the sender's IP, the port it
/// announced). Its own token is skipped.
pub async fn probe(token: Token, targets: &[SocketAddr], wait: Duration) -> std::io::Result<Vec<Found>> {
    // every address: answers come from any device on the network. Tests use `probe_from`.
    let socket = UdpSocket::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))).await?;
    socket.set_broadcast(true)?;
    probe_from(&socket, token, targets, wait).await
}

/// [`probe`] on a socket the caller opened.
async fn probe_from(
    socket: &UdpSocket,
    token: Token,
    targets: &[SocketAddr],
    wait: Duration,
) -> std::io::Result<Vec<Found>> {
    let packet = Packet::Probe(token).encode();
    for target in targets {
        // One unreachable target (no route, broadcast refused) must not stop the others.
        let _ = socket.send_to(&packet, target).await;
    }
    let mut found: Vec<Found> = Vec::new();
    let deadline = tokio::time::Instant::now() + wait;
    let mut buf = [0u8; 64];
    loop {
        let (n, from) = match tokio::time::timeout_at(deadline, socket.recv_from(&mut buf)).await {
            Err(_) => break,
            Ok(Ok(got)) => got,
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::ConnectionReset => continue,
            Ok(Err(e)) => return Err(e),
        };
        let Some(Packet::Reply { token: theirs, port }) = Packet::decode(&buf[..n]) else {
            continue;
        };
        if theirs == token || port == 0 || !crate::rendezvous::is_lan_ip(from.ip()) {
            continue;
        }
        let addr = SocketAddr::new(from.ip(), port);
        match found.iter_mut().find(|f| f.token == theirs) {
            Some(f) if !f.addrs.contains(&addr) && f.addrs.len() < MAX_FOUND_ADDRS => f.addrs.push(addr),
            Some(_) => {}
            None => found.push(Found {
                token: theirs,
                addrs: vec![addr],
            }),
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One interface with these addresses (`ip/prefix`), as the system lists it.
    fn iface(name: &str, addrs: &[&str]) -> Vec<Interface> {
        let index = name.bytes().map(u32::from).sum();
        let one = |a: &&str| {
            let (ip, prefixlen) = a.split_once('/').unwrap();
            let prefixlen: u8 = prefixlen.parse().unwrap();
            let addr = match ip.parse().unwrap() {
                IpAddr::V4(ip) => IfAddr::V4(if_addrs::Ifv4Addr {
                    ip,
                    netmask: Ipv4Addr::from(u32::MAX.checked_shl(32 - u32::from(prefixlen)).unwrap_or(0)),
                    prefixlen,
                    broadcast: None,
                }),
                IpAddr::V6(ip) => IfAddr::V6(if_addrs::Ifv6Addr {
                    ip,
                    // every address: a made-up netmask; nothing is opened.
                    netmask: std::net::Ipv6Addr::UNSPECIFIED,
                    prefixlen,
                    broadcast: None,
                }),
            };
            Interface {
                name: name.into(),
                addr,
                index: Some(index),
                oper_status: if_addrs::IfOperStatus::Up,
                is_p2p: false,
                #[cfg(windows)]
                adapter_name: String::new(),
            }
        };
        addrs.iter().map(one).collect()
    }

    /// The addresses discovery runs on, of all these interfaces.
    fn discovers_on(interfaces: &[Vec<Interface>]) -> Vec<String> {
        let all = interfaces.concat();
        let on = all.iter().filter(|i| home_network(i, &all));
        on.map(|i| i.ip().to_string()).collect()
    }

    #[test]
    fn discovery_runs_on_home_networks_alone() {
        let home = iface("Wi-Fi", &["192.168.1.20/24", "fe80::20/64", "fd12:3456::20/64"]);
        let at_home = ["192.168.1.20", "fe80::20", "fd12:3456::20"];
        assert_eq!(discovers_on(std::slice::from_ref(&home)), at_home);

        // Tailscale, another VPN, mobile data and a public address beside it change nothing.
        let elsewhere = [
            iface(
                "Tailscale",
                &["100.101.102.103/32", "fd7a:115c:a1e0::5/128", "fe80::5/64"],
            ),
            iface("tailscale0", &["fd7a:115c:a1e0::6/128"]),
            iface("office vpn", &["10.8.0.2/32"]),
            iface("rmnet_data1", &["10.90.1.2/16", "fe80::1/64"]),
            iface("Cellular 2", &["10.90.1.2/16"]),
            iface("wlan9", &["10.90.1.2/30"]),
            iface("carrier", &["100.70.1.2/10", "fe80::2/64"]),
            iface("eth0", &["203.0.113.7/24", "fe80::3/64", "10.0.0.3/24"]),
            iface("eth1", &["2001:db8::4/64", "fe80::4/64"]),
        ];
        for other in &elsewhere {
            assert_eq!(
                discovers_on(std::slice::from_ref(other)),
                [""; 0],
                "{}",
                other[0].name
            );
        }
        let mut both = vec![home];
        both.extend(elsewhere);
        assert_eq!(discovers_on(&both), at_home);

        // This device itself.
        let own = iface("lo", &["127.0.0.1/8", "::1/128"]);
        assert_eq!(discovers_on(&[own]), ["127.0.0.1", "::1"]);
    }

    #[test]
    fn a_public_ipv6_address_at_home_leaves_discovery_over_ipv4() {
        let addrs = ["192.168.1.20/24", "fe80::20/64", "fd12::20/64", "2001:db8::20/64"];
        assert_eq!(discovers_on(&[iface("Wi-Fi", &addrs)]), ["192.168.1.20"]);
        // It comes and goes with the network.
        assert_eq!(discovers_on(&[iface("Wi-Fi", &addrs[..3])]).len(), 3);
    }

    #[test]
    fn an_address_listed_under_an_alias_counts_for_its_interface() {
        let mut alias = iface("eth0:1", &["203.0.113.7/24"]);
        let eth0 = iface("eth0", &["192.168.1.20/24"]);
        alias[0].index = eth0[0].index;
        assert_eq!(discovers_on(&[eth0.clone(), alias]), [""; 0]);
        // And one numbered apart, under the same name.
        let mut apart = iface("eth0", &["203.0.113.7/24"]);
        apart[0].index = Some(1);
        assert_eq!(discovers_on(&[eth0, apart]), [""; 0]);
    }

    #[test]
    fn the_interfaces_are_looked_at_again() {
        let now = std::sync::Arc::new(Mutex::new(iface("Wi-Fi", &["192.168.1.20/24", "fe80::20/64"])));
        let list = now.clone();
        let home = home_networks(move || Ok(list.lock().unwrap().clone()));
        let all = now.lock().unwrap().clone();
        assert!(home(&all[0]) && home(&all[1]));
        now.lock().unwrap().extend(iface("Wi-Fi", &["2001:db8::20/64"]));
        std::thread::sleep(Duration::from_millis(120));
        assert!(home(&all[0]) && !home(&all[1]), "a public IPv6 address came");
        *now.lock().unwrap() = iface("Wi-Fi", &["203.0.113.7/24"]);
        std::thread::sleep(Duration::from_millis(120));
        assert!(!home(&all[0]) && !home(&all[1]), "another network");
        let unknown = home_networks(|| Err(std::io::ErrorKind::Other.into()));
        assert!(!unknown(&all[0]));
    }

    /// Not mDNS's own: other programs hold that one, and answer there.
    const TEST_PORT: u16 = 41_453;

    #[test]
    fn this_devices_own_and_linked_addresses_are_not_where_discovery_is_expected() {
        let mut all = iface("lo", &["127.0.0.1/8", "::1/128"]);
        all.extend(iface("Wi-Fi", &["192.168.1.20/24", "fe80::20/64"]));
        all.extend(iface("office vpn", &["10.8.0.2/32"]));
        all.extend(iface("awdl0", &["fe80::7/64"]));
        let mut linked = iface("tun0", &["10.9.0.2/24"]);
        linked[0].is_p2p = true;
        let mut down = iface("Ethernet", &["10.7.0.2/24"]);
        down[0].oper_status = if_addrs::IfOperStatus::Down;
        all.extend(linked.into_iter().chain(down));
        let home = home_addrs_of(&all);
        let ips: Vec<String> = home.iter().map(|a| a.ip.to_string()).collect();
        assert_eq!(ips, ["192.168.1.20", "fe80::20"]);
        let wifi = all.iter().find(|i| i.name == "Wi-Fi").unwrap().index.unwrap();
        assert!(home.iter().all(|a| a.interface == wifi), "{home:?}");
    }

    /// Where this device hears its own announcement on this port, over the next `secs` seconds.
    async fn hears_itself(port: u16, secs: u64) -> Vec<OnInterface> {
        // every address: mDNS is multicast. Not run on Windows unless asked for.
        let lan = Lan::listing(port, if_addrs::get_if_addrs).unwrap();
        let token = Token::random();
        lan.announce(token, 4246).unwrap();
        let mut browser = lan.browse().unwrap();
        let mut heard = Vec::new();
        let own = async {
            while let Some(seen) = browser.next_seen().await {
                if let Seen::Here(f, on) = seen
                    && f.token == token
                {
                    heard.extend(on);
                }
            }
        };
        let _ = tokio::time::timeout(Duration::from_secs(secs), own).await;
        heard
    }

    /// The sockets as they are: another program holds the port when discovery starts, which the
    /// library doesn't tell. Its own announcement is not heard then, and is once it is started again:
    /// on each interface, with that one's address.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg_attr(windows, ignore = "opens a port on every address, so the firewall asks")]
    async fn a_port_in_use_shows_in_the_own_announcement_not_being_heard() {
        const PORT: u16 = 41_454;
        // every address: what another program does. Not run on Windows unless asked for.
        let v4 = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, PORT)).unwrap();
        // every address: as above. Linux has both kinds on this one, or there is no IPv6.
        let v6 = std::net::UdpSocket::bind((std::net::Ipv6Addr::UNSPECIFIED, PORT)).ok();
        let home = home_addrs();
        let on_home = |heard: &[OnInterface]| heard.iter().any(|a| home.contains(a));
        assert!(!on_home(&hears_itself(PORT, 8).await), "the port is in use");
        // The one kind doesn't stand in for the other: its addresses are not heard.
        drop(v6);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let heard = hears_itself(PORT, 8).await;
        assert!(!heard.iter().any(|a| a.ip.is_ipv4()), "{heard:?}");
        drop(v4);
        tokio::time::sleep(Duration::from_millis(200)).await;
        if home.is_empty() {
            eprintln!("note: half skipped, this machine is on no home network");
            return;
        }
        let heard = hears_itself(PORT, 8).await;
        eprintln!("home {home:?}, heard {heard:?}");
        assert!(on_home(&heard), "{heard:?}");
    }

    /// Whether the mDNS daemon announces on any interface while the system lists these.
    fn announces(lister: impl Fn() -> std::io::Result<Vec<Interface>> + Send + Sync + 'static) -> bool {
        // every address: mDNS is multicast. Not run on Windows unless asked for.
        let lan = Lan::listing(TEST_PORT, lister).unwrap();
        let events = lan.daemon.monitor().unwrap();
        lan.announce(Token::random(), 4000).unwrap();
        let end = Instant::now() + Duration::from_secs(4);
        while let Ok(event) = events.recv_timeout(end.saturating_duration_since(Instant::now())) {
            if matches!(event, mdns_sd::DaemonEvent::Announce(..)) {
                return true;
            }
        }
        false
    }

    #[test]
    #[cfg_attr(windows, ignore = "opens a port on every address, so the firewall asks")]
    fn nothing_is_announced_where_no_network_is_a_home_network() {
        assert!(announces(if_addrs::get_if_addrs));
        assert!(!announces(|| Err(std::io::ErrorKind::Other.into())));
    }

    #[test]
    fn announced_names_are_parsed_without_ever_giving_up() {
        let t = Token::random();
        assert_eq!(
            Some(t),
            instance_token(&format!("{}.{SERVICE_TYPE}", t.to_hex()), SERVICE_TYPE)
        );
        assert_eq!(
            Some(t),
            instance_token(&format!("{}._WASL._UDP.LOCAL.", t.to_hex()), SERVICE_TYPE)
        );
        for bad in [
            "",
            ".",
            "x",
            "_wasl._udp.local.",
            "zz._wasl._udp.local.",
            "é._other._udp.local.",
        ] {
            assert_eq!(None, instance_token(bad, SERVICE_TYPE), "{bad}");
            // A device announcement is not a pairing announcement, and the other way round.
            assert_eq!(None, instance_token(bad, PAIRING_SERVICE_TYPE), "{bad}");
        }
        assert_eq!(
            Some(t),
            instance_token(
                &format!("{}.{PAIRING_SERVICE_TYPE}", t.to_hex()),
                PAIRING_SERVICE_TYPE
            )
        );
        assert_eq!(
            None,
            instance_token(&format!("{}.{SERVICE_TYPE}", t.to_hex()), PAIRING_SERVICE_TYPE)
        );
    }
    use proptest::prelude::*;

    #[test]
    fn only_a_few_lan_addresses_of_an_announcement_are_dialed() {
        let a = |s: &str| s.parse::<SocketAddr>().unwrap();
        let got = lan_addrs([
            a("8.8.8.8:4000"),
            a("192.168.1.5:4000"),
            a("192.168.1.5:4000"),
            a("[2001:db8::1]:4000"),
            a("10.0.0.2:0"),
            a("[fd00::1]:4000"),
        ]);
        assert_eq!(got, vec![a("192.168.1.5:4000"), a("[fd00::1]:4000")]);
        let many = lan_addrs((1..=50u8).map(|i| SocketAddr::from(([10, 0, 0, i], 4000))));
        assert_eq!(many.len(), MAX_FOUND_ADDRS);
        assert!(lan_addrs([a("1.1.1.1:4000")]).is_empty());
    }

    #[test]
    fn packets_round_trip() {
        let token = Token([7; 16]);
        let probe = Packet::Probe(token);
        assert_eq!(probe.encode().len(), 21);
        assert_eq!(Packet::decode(&probe.encode()), Some(probe));
        let reply = Packet::Reply { token, port: 51_234 };
        assert_eq!(reply.encode().len(), 23);
        assert_eq!(&reply.encode()[21..], &51_234u16.to_be_bytes());
        assert_eq!(Packet::decode(&reply.encode()), Some(reply));
    }

    #[test]
    fn anything_else_is_ignored() {
        let probe = Packet::Probe(Token([1; 16])).encode();
        let reply = Packet::Reply {
            token: Token([1; 16]),
            port: 9,
        }
        .encode();
        assert_eq!(Packet::decode(&probe[..20]), None);
        assert_eq!(Packet::decode(&[&probe[..], &[0]].concat()), None);
        assert_eq!(Packet::decode(&reply[..22]), None);
        assert_eq!(Packet::decode(&[&reply[..], &[0]].concat()), None);
        assert_eq!(Packet::decode(b"WASL"), None);
        assert_eq!(Packet::decode(b""), None);
        let mut other = probe.clone();
        other[4] = b'!';
        assert_eq!(Packet::decode(&other), None);
        let mut lower = probe;
        lower[0] = b'w';
        assert_eq!(Packet::decode(&lower), None);
    }

    proptest! {
        #[test]
        fn decoding_random_bytes_is_total(bytes in proptest::collection::vec(any::<u8>(), 0..40)) {
            if let Some(p) = Packet::decode(&bytes) {
                prop_assert_eq!(p.encode(), bytes);
            }
        }

        #[test]
        fn tokens_round_trip_through_hex(b in any::<[u8; 16]>()) {
            prop_assert_eq!(Token::from_hex(&Token(b).to_hex()), Some(Token(b)));
        }
    }

    #[test]
    fn token_hex_refuses_junk() {
        assert_eq!(Token::from_hex("00"), None);
        assert_eq!(Token::from_hex(&"g".repeat(32)), None);
        assert_eq!(Token::from_hex(&"é".repeat(16)), None);
        assert_ne!(Token::random(), Token::random());
    }

    #[test]
    fn rate_limit_per_source_and_in_total() {
        let mut limit = RateLimit::new(Duration::from_secs(1), 3);
        let t0 = Instant::now();
        let a: IpAddr = "10.0.0.1".parse().unwrap();
        let b: IpAddr = "10.0.0.2".parse().unwrap();
        assert!(limit.allow(a, t0));
        assert!(!limit.allow(a, t0 + Duration::from_millis(500)));
        assert!(limit.allow(b, t0 + Duration::from_millis(500)));
        assert!(limit.allow("10.0.0.3".parse().unwrap(), t0 + Duration::from_millis(600)));
        // Three answers this second: the fourth sender waits for the next one.
        assert!(!limit.allow("10.0.0.4".parse().unwrap(), t0 + Duration::from_millis(700)));
        assert!(limit.allow("10.0.0.4".parse().unwrap(), t0 + Duration::from_millis(1100)));
        assert!(limit.allow(a, t0 + Duration::from_millis(1200)));
    }

    #[test]
    fn rate_limit_memory_is_bounded() {
        let mut limit = RateLimit::new(Duration::from_millis(10), u32::MAX);
        let t0 = Instant::now();
        for i in 0..5000u32 {
            let ip = IpAddr::from(i.to_be_bytes());
            assert!(limit.allow(ip, t0 + Duration::from_millis(u64::from(i))));
        }
        assert!(limit.last.len() <= 1024);
    }

    #[tokio::test]
    async fn a_directed_probe_is_answered() {
        let here = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        let socket = UdpSocket::bind(here).await.unwrap();
        let asking = UdpSocket::bind(here).await.unwrap();
        let port = socket.local_addr().unwrap().port();
        let theirs = Token::random();
        tokio::spawn(respond(socket, theirs, 4242));
        let target = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let found = probe_from(&asking, Token::random(), &[target], Duration::from_millis(500))
            .await
            .unwrap();
        assert_eq!(
            found,
            vec![Found {
                token: theirs,
                addrs: vec![SocketAddr::from((Ipv4Addr::LOCALHOST, 4242))],
            }]
        );
        // A device does not answer its own probe.
        let own = probe_from(&asking, theirs, &[target], Duration::from_millis(300))
            .await
            .unwrap();
        assert!(own.is_empty());
    }

    #[tokio::test]
    #[cfg_attr(windows, ignore = "opens a port on every address, so the firewall asks")]
    async fn a_broadcast_probe_is_answered_where_broadcast_works() {
        // every address: broadcasts do not reach loopback. Not run on Windows unless asked for.
        let socket = bind_responder(0).await.unwrap();
        let port = socket.local_addr().unwrap().port();
        let theirs = Token::random();
        tokio::spawn(respond(socket, theirs, 4243));
        let target = SocketAddr::from((Ipv4Addr::BROADCAST, port));
        let found = probe(Token::random(), &[target], Duration::from_secs(1))
            .await
            .unwrap();
        match found.iter().find(|f| f.token == theirs) {
            Some(f) => assert!(f.addrs.iter().all(|a| a.port() == 4243)),
            None => eprintln!("note: skipped, broadcast does not loop back on this machine"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    #[cfg_attr(windows, ignore = "opens a port on every address, so the firewall asks")]
    async fn mdns_finds_an_announced_device_where_multicast_works() {
        // every address: mDNS is multicast. Not run on Windows unless asked for.
        let (announcer, browser) = match (Lan::new(), Lan::new()) {
            (Ok(a), Ok(b)) => (a, b),
            (a, b) => {
                eprintln!("note: skipped, mDNS unavailable: {:?}", a.err().or(b.err()));
                return;
            }
        };
        let token = Token::random();
        announcer.announce(token, 4244).unwrap();
        let mut found = browser.browse().unwrap();
        let seen = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(f) = found.next().await {
                if f.token == token {
                    return Some(f);
                }
            }
            None
        })
        .await;
        match seen {
            Ok(Some(f)) => assert!(f.addrs.iter().all(|a| a.port() == 4244), "{f:?}"),
            _ => eprintln!("note: skipped, no multicast on this machine (nothing heard in 5 s)"),
        }
        announcer.shutdown();
        browser.shutdown();
    }

    #[tokio::test(flavor = "multi_thread")]
    #[cfg_attr(windows, ignore = "opens a port on every address, so the firewall asks")]
    async fn a_pairing_announcement_is_found_only_while_it_is_up() {
        // every address: mDNS is multicast. Not run on Windows unless asked for.
        let (announcer, browser) = match (Lan::new(), Lan::new()) {
            (Ok(a), Ok(b)) => (a, b),
            (a, b) => {
                eprintln!("note: skipped, mDNS unavailable: {:?}", a.err().or(b.err()));
                return;
            }
        };
        let token = Token::random();
        announcer.announce_pairing(token, 4245).unwrap();
        let mut plain = browser.browse().unwrap();
        let mut pairing = browser.browse_pairing().unwrap();
        let seen = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(f) = pairing.next().await {
                if f.token == token {
                    return Some(f);
                }
            }
            None
        })
        .await;
        match seen {
            Ok(Some(f)) => {
                assert!(f.addrs.iter().all(|a| a.port() == 4245), "{f:?}");
                // It is not announced as an ordinary device.
                let also = tokio::time::timeout(Duration::from_millis(800), async {
                    while let Some(f) = plain.next().await {
                        if f.token == token {
                            return true;
                        }
                    }
                    false
                })
                .await;
                assert!(!matches!(also, Ok(true)));
            }
            _ => eprintln!("note: skipped, no multicast on this machine (nothing heard in 5 s)"),
        }
        announcer.stop_announcing_pairing(token);
        announcer.shutdown();
        browser.shutdown();
    }
}
