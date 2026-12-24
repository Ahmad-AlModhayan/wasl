//! Which network an address belongs to, as this device sees it: the home network, this device's
//! own Tailscale network, or beyond both.
//!
//! Tailscale gives each device an address in `100.64.0.0/10` and one in `fd7a:115c:a1e0::/48`.
//! The IPv4 range is not Tailscale's alone: mobile carriers number their customers from it, and a
//! phone on such a network even holds an address in it. So an address in either range counts as
//! private only while this device has Tailscale's own adapter up and the system sends traffic for
//! that address through it ([`Nets::kind`]).

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use tokio::time::Instant;
use wasl_core::FindBy;

use crate::rendezvous::is_lan_ip;

/// How long a look at the interfaces is reused: every request on a Tailscale link asks, and so
/// does every device that wants to know this one's addresses.
const FRESH: Duration = Duration::from_secs(2);

/// How long an answer kept for [`Nets::kind_known`] counts while it is being asked for again.
const STALE: Duration = Duration::from_secs(10);
/// Most lookups of new addresses [`Nets::kind_known`] starts in a second, and most that wait; the
/// same again for addresses let in before. Whoever forges the senders of packets can name a new
/// address in each. One takes about 0.1 ms, so this is a tenth of one core at most for each kind.
const LOOKUPS_PER_SECOND: usize = 1_000;

/// Where an address is, seen from this device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetKind {
    /// The local network, or this device itself ([`is_lan_ip`]).
    Home,
    /// This device's Tailscale network.
    Private,
    /// Anywhere else.
    Public,
}

/// One address of one network interface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Interface {
    pub name: String,
    pub ip: IpAddr,
    pub up: bool,
    /// The address that reaches every device of its network, if it has one.
    pub broadcast: Option<IpAddr>,
}

/// Lists this device's interfaces, one entry per address.
pub type Interfaces = Arc<dyn Fn() -> std::io::Result<Vec<Interface>> + Send + Sync>;

/// This device's own address the system would send from to reach another.
pub type Route = Arc<dyn Fn(IpAddr) -> Option<IpAddr> + Send + Sync>;

/// Where a socket that only talks to `to` is opened: a free port on every address, or on the
/// loopback one when `to` is this computer.
pub(crate) fn from_any_port(to: IpAddr) -> SocketAddr {
    let ip: IpAddr = match (to, to.is_loopback()) {
        (IpAddr::V4(_), true) => Ipv4Addr::LOCALHOST.into(),
        (IpAddr::V6(_), true) => Ipv6Addr::LOCALHOST.into(),
        // every address: the system picks the one that reaches `to`; tests ask for loopback.
        (IpAddr::V4(_), false) => Ipv4Addr::UNSPECIFIED.into(),
        (IpAddr::V6(_), false) => Ipv6Addr::UNSPECIFIED.into(),
    };
    SocketAddr::new(ip, 0)
}

/// Asks the system for its route to `ip`. Connecting a UDP socket only looks the route up;
/// nothing is sent.
fn system_route(ip: IpAddr) -> Option<IpAddr> {
    let socket = UdpSocket::bind(from_any_port(ip)).ok()?;
    socket.connect(SocketAddr::new(ip, 9)).ok()?;
    Some(socket.local_addr().ok()?.ip().to_canonical())
}

/// Whether `by` may lead beyond the home network and Tailscale. An address in Tailscale's range
/// counts as Tailscale's whether or not it is on: it is never looked for on the internet.
pub fn may_leave_home(by: &FindBy) -> bool {
    match by {
        FindBy::Automatic => true,
        FindBy::HomeNetwork | FindBy::Tailscale => false,
        FindBy::Address { .. } => by
            .socket_addr(1)
            .is_some_and(|a| !is_lan_ip(a.ip()) && !in_tailscale_range(a.ip())),
    }
}

/// Whether `ip` is in one of the ranges Tailscale numbers devices from. True for carrier-grade
/// NAT addresses too: only [`Nets::kind`] tells the two apart.
pub fn in_tailscale_range(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            a == 100 && (b & 0xc0) == 64
        }
        ip @ IpAddr::V6(_) => in_tailscale_v6(ip),
    }
}

fn in_tailscale_v6(ip: IpAddr) -> bool {
    matches!(ip, IpAddr::V6(v6) if v6.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0])
}

/// The addresses of Tailscale's adapter among `all`, if it is up. An address in the IPv4 range is
/// not enough, since a carrier hands those out too: the adapter must also hold an address in
/// Tailscale's own IPv6 range, or carry Tailscale's name. A network without Tailscale IPv6 is so
/// not recognised on Android and macOS, where the adapter is an unnamed tunnel; its addresses
/// then stay public there, never the other way round.
fn tailscale_addrs(all: &[Interface]) -> Vec<IpAddr> {
    let ours = |name: &str| {
        name.to_ascii_lowercase().starts_with("tailscale")
            || all
                .iter()
                .any(|i| i.up && i.name == name && in_tailscale_v6(i.ip))
    };
    all.iter()
        .filter(|i| i.up && in_tailscale_range(i.ip) && ours(&i.name))
        .map(|i| i.ip)
        .collect()
}

/// The networks this device is on.
#[derive(Clone)]
pub struct Nets {
    interfaces: Interfaces,
    route: Route,
    /// Tests only: loopback addresses count as this one.
    loopback_as: Option<IpAddr>,
    /// The same for one address each.
    one_as: Vec<(IpAddr, IpAddr)>,
    seen: Arc<Mutex<Option<Seen>>>,
    known: Arc<Mutex<Known>>,
    /// There is something to look up in `known`.
    work: Arc<Condvar>,
}

/// What was found out about addresses in Tailscale's range. (The real clock, also in a test that
/// stops tokio's: lookups run on a thread of their own.)
#[derive(Default)]
struct Known {
    kinds: HashMap<IpAddr, (std::time::Instant, NetKind)>,
    /// When answers too old to use were last dropped.
    pruned: Option<std::time::Instant>,
    /// `expected` addresses to look up: before all others, and without a limit.
    first: VecDeque<IpAddr>,
    /// Addresses let in before, to look up again: before new ones, so that a flood of new ones does
    /// not shut out a device that is connected.
    again: Limited,
    new: Limited,
    /// What is in `again` and `new`.
    waiting: HashSet<IpAddr>,
    /// A thread is looking them up.
    looking: bool,
    /// The one it is at.
    at: Option<IpAddr>,
    /// Where this device's other devices may be: looked up whatever else is asked.
    expected: HashSet<IpAddr>,
}

/// Addresses to look up, at most [`LOOKUPS_PER_SECOND`].
#[derive(Default)]
struct Limited {
    asked: VecDeque<IpAddr>,
    /// When those of the last second were asked for.
    recent: VecDeque<std::time::Instant>,
}

impl Limited {
    /// Whether there was room for `ip`.
    fn ask(&mut self, ip: IpAddr, now: std::time::Instant) -> bool {
        while self
            .recent
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) >= Duration::from_secs(1))
        {
            self.recent.pop_front();
        }
        let room = self.recent.len().max(self.asked.len()) < LOOKUPS_PER_SECOND;
        if room {
            self.recent.push_back(now);
            self.asked.push_back(ip);
        }
        room
    }
}

impl Known {
    fn is_idle(&self) -> bool {
        self.first.is_empty() && self.waiting.is_empty()
    }

    /// The next address to look up.
    fn next(&mut self) -> Option<IpAddr> {
        let next = self.first.pop_front();
        self.at = next.or_else(|| {
            let ip = self
                .again
                .asked
                .pop_front()
                .or_else(|| self.new.asked.pop_front())?;
            self.waiting.remove(&ip);
            Some(ip)
        });
        self.at
    }
}

/// The interfaces, Tailscale's adapter's addresses among them, and when they were looked up.
struct Seen {
    at: Instant,
    all: Arc<[Interface]>,
    tailscale: Vec<IpAddr>,
}

impl Nets {
    /// The networks of this machine.
    pub fn system() -> Self {
        Self::new(
            Arc::new(|| {
                let found = if_addrs::get_if_addrs()?;
                Ok(found
                    .into_iter()
                    .map(|i| Interface {
                        ip: i.ip(),
                        up: i.is_oper_up(),
                        broadcast: match &i.addr {
                            if_addrs::IfAddr::V4(v4) => v4.broadcast.map(IpAddr::V4),
                            if_addrs::IfAddr::V6(_) => None,
                        },
                        name: i.name,
                    })
                    .collect())
            }),
            Arc::new(system_route),
        )
    }

    /// The networks `interfaces` lists, reached as `route` says.
    pub fn new(interfaces: Interfaces, route: Route) -> Self {
        Self {
            interfaces,
            route,
            loopback_as: None,
            one_as: Vec::new(),
            seen: Arc::default(),
            known: Arc::default(),
            work: Arc::default(),
        }
    }

    /// Treats every loopback address as `ip`, so a test on the loopback interface can play a
    /// device at any address.
    #[doc(hidden)]
    pub fn with_loopback_as(mut self, ip: IpAddr) -> Self {
        self.loopback_as = Some(ip);
        self
    }

    /// The same for the address `one` alone, so that a test can reach one device in two ways.
    #[doc(hidden)]
    pub fn with_one_as(mut self, one: IpAddr, ip: IpAddr) -> Self {
        self.one_as.push((one, ip));
        self
    }

    /// `ip` in its plain form, and in a test what the loopback interface plays.
    fn seen_as(&self, ip: IpAddr) -> IpAddr {
        if let Some((_, other)) = self.one_as.iter().find(|(one, _)| *one == ip.to_canonical()) {
            return *other;
        }
        match (ip.to_canonical(), self.loopback_as) {
            (ip, Some(other)) if ip.is_loopback() => other,
            (ip, _) => ip,
        }
    }

    /// Which network `ip` is on.
    pub fn kind(&self, ip: IpAddr) -> NetKind {
        let ip = self.seen_as(ip);
        if in_tailscale_range(ip) {
            let ours = self.tailscale();
            // With a carrier's network up beside Tailscale, the address may be on either: the
            // route tells. (With a Tailscale exit node in use everything is routed through the
            // adapter, so a carrier's address beyond that node counts as private too.)
            let kind = if !ours.is_empty() && (self.route)(ip).is_some_and(|from| ours.contains(&from)) {
                NetKind::Private
            } else {
                NetKind::Public
            };
            let now = std::time::Instant::now();
            let mut known = self.known();
            // Not each time: a flood fills this with thousands.
            if known.pruned.is_none_or(|at| now - at >= Duration::from_secs(1)) {
                known.kinds.retain(|_, (at, _)| now - *at < STALE);
                known.pruned = Some(now);
            }
            known.kinds.insert(ip, (now, kind));
            kind
        } else if is_lan_ip(ip) {
            NetKind::Home
        } else {
            NetKind::Public
        }
    }

    fn known(&self) -> std::sync::MutexGuard<'_, Known> {
        self.known.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// [`Nets::kind`] without waiting for the system, for the path every packet takes. `None` when
    /// it is not known: it is being found out then, unless too many others are, and whoever sends
    /// again a moment later gets the answer.
    pub fn kind_known(&self, ip: IpAddr) -> Option<NetKind> {
        let ip = self.seen_as(ip);
        if !in_tailscale_range(ip) {
            return Some(self.kind(ip));
        }
        let now = std::time::Instant::now();
        let mut known = self.known();
        let last = known.kinds.get(&ip).copied();
        let last = last.filter(|(at, _)| now - *at < STALE);
        if last.is_none_or(|(at, _)| now - at >= FRESH) {
            self.look_up(
                &mut known,
                ip,
                last.is_some_and(|(_, k)| k == NetKind::Private),
                now,
            );
        }
        last.map(|(_, kind)| kind)
    }

    /// Says where this device's other devices may be, in place of what was said before. A flood of
    /// forged senders does not keep [`Nets::kind_known`] from finding out about these.
    pub fn expect(&self, ips: impl IntoIterator<Item = IpAddr>) {
        let ips = ips.into_iter().map(|ip| self.seen_as(ip));
        self.known().expected = ips.filter(|ip| in_tailscale_range(*ip)).collect();
    }

    /// Adds to what [`Nets::expect`] was told last.
    pub fn expect_also(&self, ips: impl IntoIterator<Item = IpAddr>) {
        let ips = ips.into_iter().map(|ip| self.seen_as(ip));
        self.known()
            .expected
            .extend(ips.filter(|ip| in_tailscale_range(*ip)));
    }

    /// Has `ip` looked up on a thread of its own, in its turn and within its limit ([`Known`]).
    fn look_up(&self, known: &mut Known, ip: IpAddr, let_in: bool, now: std::time::Instant) {
        if known.at == Some(ip) {
            return;
        }
        if known.expected.contains(&ip) {
            if known.first.contains(&ip) {
                return;
            }
            known.first.push_back(ip);
        } else {
            let queue = if let_in { &mut known.again } else { &mut known.new };
            if known.waiting.contains(&ip) || !queue.ask(ip, now) {
                return;
            }
            known.waiting.insert(ip);
        }
        if known.looking {
            self.work.notify_one();
            return;
        }
        let nets = self.clone();
        let thread = std::thread::Builder::new().name("wasl-route".into());
        let started = thread.spawn(move || {
            loop {
                let ip = {
                    let mut known = nets.known();
                    loop {
                        if let Some(ip) = known.next() {
                            break ip;
                        }
                        // Stays a while: a flood would otherwise start a thread for each packet.
                        let wait = nets.work.wait_timeout(known, Duration::from_secs(1));
                        let (woken, waited) = wait.unwrap_or_else(|p| p.into_inner());
                        known = woken;
                        if waited.timed_out() && known.is_idle() {
                            known.looking = false;
                            return;
                        }
                    }
                };
                nets.kind(ip);
            }
        });
        known.looking = started.is_ok();
        if !known.looking {
            known.first.clear();
            known.again.asked.clear();
            known.new.asked.clear();
            known.waiting.clear();
        }
    }

    /// Whether a connection to or from `ip` is made the way `by` asks for. Automatic is any way;
    /// whether the internet may be used at all is asked separately. A typed address is compared
    /// without its port: a device behind a router may send from another one.
    pub fn takes(&self, by: &FindBy, ip: IpAddr) -> bool {
        match by {
            FindBy::Automatic => true,
            FindBy::HomeNetwork => self.kind(ip) == NetKind::Home,
            FindBy::Tailscale => self.kind(ip) == NetKind::Private,
            FindBy::Address { .. } => by
                .socket_addr(1)
                .is_some_and(|a| self.seen_as(a.ip()) == self.seen_as(ip)),
        }
    }

    /// Whether a request from `ip` came the way `by` asks for. As [`Nets::takes`], except that a
    /// typed address stands for the network it is on: a device with several addresses there (IPv6,
    /// or cable beside Wi-Fi) may send from another one than it is dialed at.
    pub fn answers(&self, by: &FindBy, ip: IpAddr) -> bool {
        match by.socket_addr(1) {
            Some(typed) => {
                let kind = self.kind(typed.ip());
                // An address in Tailscale's range while it is off here is nowhere, not the internet.
                kind == self.kind(ip) && (kind != NetKind::Public || may_leave_home(by))
            }
            None => self.takes(by, ip),
        }
    }

    /// Whether `ip` is on this device's Tailscale network.
    pub fn is_private_net(&self, ip: IpAddr) -> bool {
        self.kind(ip) == NetKind::Private
    }

    /// [`in_tailscale_range`], as this device sees `ip`.
    pub fn in_tailscale_range(&self, ip: IpAddr) -> bool {
        in_tailscale_range(self.seen_as(ip))
    }

    /// Whether an address another device sent for itself is worth keeping: on a home network or in
    /// Tailscale's range, and one a device can be reached at. Whether it is dialed is asked anew
    /// each time ([`Nets::kind`]).
    pub fn may_keep(&self, addr: SocketAddr) -> bool {
        let ip = self.seen_as(addr.ip());
        let link_local = match ip {
            IpAddr::V4(v4) => v4.is_link_local(),
            // Useless without the name of an interface here.
            IpAddr::V6(v6) => (v6.segments()[0] & 0xffc0) == 0xfe80,
        };
        // Ports below belong to a system's services; no device listens there.
        addr.port() >= 1024 && !ip.is_loopback() && !link_local && (in_tailscale_range(ip) || is_lan_ip(ip))
    }

    /// The addresses other devices can reach this one at when it listens at `bound`: home network
    /// first, then Tailscale's, at most `max`. Tailscale's always fit, and so does the one this
    /// device goes out through: a computer with many virtual networks has more than fit.
    pub fn own_addrs(&self, bound: SocketAddr, max: usize) -> Vec<SocketAddr> {
        if !bound.ip().is_unspecified() {
            return Some(bound).filter(|a| self.may_keep(*a)).into_iter().collect();
        }
        let Some(all) = self.look(|s| s.all.clone()) else {
            return Vec::new();
        };
        let usable = |ip: &IpAddr| {
            (ip.is_ipv4() || bound.is_ipv6()) && self.may_keep(SocketAddr::new(*ip, bound.port()))
        };
        let mut private = tailscale_addrs(&all);
        private.retain(usable);
        private.sort_by_key(IpAddr::is_ipv6);
        private.truncate(max);
        let mut out: Vec<IpAddr> = Vec::new();
        // An address nobody has (RFC 5737), so its route is the default one. Nothing is sent.
        let main = (self.route)(Ipv4Addr::new(192, 0, 2, 1).into());
        let mut home: Vec<&Interface> = all.iter().filter(|i| i.up && !in_tailscale_range(i.ip)).collect();
        // IPv4 before IPv6: one interface may hold many IPv6 addresses, and every device has IPv4.
        home.sort_by_key(|i| (Some(i.ip) != main, i.ip.is_ipv6()));
        for i in home {
            if out.len() + private.len() < max && usable(&i.ip) && !out.contains(&i.ip) {
                out.push(i.ip);
            }
        }
        out.extend(private);
        out.into_iter()
            .map(|ip| SocketAddr::new(ip, bound.port()))
            .collect()
    }

    /// This device's addresses on every network it is on now, in order: empty without a network,
    /// `None` when the system does not say. They change when the device moves to another network.
    pub fn joined(&self) -> Option<Vec<IpAddr>> {
        let link_local = |ip: IpAddr| matches!(ip, IpAddr::V6(v6) if (v6.segments()[0] & 0xffc0) == 0xfe80);
        let mut out: Vec<IpAddr> = self.look(|s| {
            let up = s.all.iter().filter(|i| i.up).map(|i| i.ip);
            // Every interface has a link-local address, whether or not it leads anywhere.
            up.filter(|ip| !ip.is_loopback() && !link_local(*ip)).collect()
        })?;
        out.extend(self.loopback_as);
        out.sort();
        out.dedup();
        Some(out)
    }

    /// Whether no other device can be at `addr`: this device itself listens there (`bound`), or it
    /// reaches a whole network at once.
    pub fn is_nobodys(&self, addr: SocketAddr, bound: Option<SocketAddr>) -> bool {
        let ip = addr.ip().to_canonical();
        let bound = bound.filter(|b| b.port() == addr.port());
        let other = |i: &Interface| i.broadcast == Some(ip) || (bound.is_some() && i.ip == ip);
        bound.is_some_and(|b| b.ip().to_canonical() == ip)
            || self.look(|s| s.all.iter().any(other)).unwrap_or(false)
    }

    /// The addresses of Tailscale's adapter.
    fn tailscale(&self) -> Vec<IpAddr> {
        self.look(|s| s.tailscale.clone()).unwrap_or_default()
    }

    /// Reads the interfaces, or what was seen of them a moment ago. A lookup that fails keeps the
    /// last answer.
    fn look<T>(&self, read: impl FnOnce(&Seen) -> T) -> Option<T> {
        let mut seen = self.seen.lock().unwrap_or_else(|p| p.into_inner());
        if seen.as_ref().is_none_or(|s| s.at.elapsed() >= FRESH)
            && let Ok(all) = (self.interfaces)()
        {
            *seen = Some(Seen {
                at: Instant::now(),
                tailscale: tailscale_addrs(&all),
                all: all.into(),
            });
        }
        seen.as_ref().map(read)
    }
}

impl Default for Nets {
    fn default() -> Self {
        Self::system()
    }
}

impl fmt::Debug for Nets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Nets").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn iface(name: &str, ip: &str, up: bool) -> Interface {
        Interface {
            name: name.into(),
            ip: ip.parse().unwrap(),
            up,
            broadcast: None,
        }
    }

    fn nets(list: Vec<Interface>) -> Nets {
        let from = |list: &[Interface], ip: IpAddr| {
            let mut same = list.iter().filter(|i| i.ip.is_ipv4() == ip.is_ipv4());
            same.next_back().map(|i| i.ip)
        };
        let of = list.clone();
        // Traffic goes out through the interface listed last.
        Nets::new(
            Arc::new(move || Ok(list.clone())),
            Arc::new(move |ip| from(&of, ip)),
        )
    }

    fn kind(n: &Nets, ip: &str) -> NetKind {
        n.kind(ip.parse().unwrap())
    }

    #[test]
    fn tailscale_addresses_are_private_only_with_its_adapter_up() {
        let wifi = iface("wlan0", "192.168.1.4", true);
        let with = nets(vec![
            wifi.clone(),
            iface("tun0", "100.101.2.3", true),
            iface("tun0", "fd7a:115c:a1e0::5", true),
        ]);
        for ip in [
            "100.64.0.1",
            "100.127.255.254",
            "fd7a:115c:a1e0::9",
            "::ffff:100.64.0.1",
        ] {
            assert_eq!(NetKind::Private, kind(&with, ip), "{ip}");
            assert_eq!(NetKind::Public, kind(&nets(vec![wifi.clone()]), ip), "{ip}");
        }
        for ip in ["100.63.255.255", "100.128.0.1", "8.8.8.8", "2001:db8::1"] {
            assert_eq!(NetKind::Public, kind(&with, ip), "{ip}");
        }
        for ip in ["192.168.1.9", "10.0.0.1", "127.0.0.1", "fd00::1", "fe80::1"] {
            assert_eq!(NetKind::Home, kind(&with, ip), "{ip}");
        }
        assert!(with.is_private_net("100.64.0.1".parse().unwrap()));
    }

    #[test]
    fn a_typed_address_is_answered_on_the_network_it_is_on() {
        let on = nets(vec![iface("tailscale0", "100.64.0.1", true)]);
        let off = nets(vec![iface("tailscale0", "100.64.0.1", false)]);
        let ask = |n: &Nets, typed: &str, from: &str| {
            n.answers(&FindBy::from(typed.to_owned()), from.parse().unwrap())
        };
        assert!(ask(&on, "192.168.1.5", "192.168.1.6"));
        assert!(!ask(&on, "192.168.1.5", "100.64.0.9"));
        assert!(!ask(&on, "192.168.1.5", "203.0.113.5"));
        assert!(ask(&on, "100.64.0.7", "100.64.0.9"));
        assert!(ask(&on, "203.0.113.5", "203.0.113.9"));
        assert!(!ask(&off, "100.64.0.7", "203.0.113.5"));
        assert!(!ask(&off, "100.64.0.7", "100.64.0.7"));
    }

    #[test]
    fn a_devices_own_addresses_are_home_then_tailscale() {
        let n = nets(vec![
            iface("Tailscale", "100.101.2.3", true),
            iface("Tailscale", "fd7a:115c:a1e0::5", true),
            iface("lo", "127.0.0.1", true),
            iface("eth0", "192.168.1.4", true),
            iface("eth0", "fd00::4", true),
            iface("eth0", "fe80::4", true),
            iface("eth0", "2001:db8::4", true),
            iface("eth1", "169.254.9.9", true),
            iface("eth2", "10.0.0.4", false),
            iface("rmnet_data0", "100.70.1.2", true),
        ]);
        let own = |bound: &str, max| -> Vec<String> {
            let list = n.own_addrs(bound.parse().unwrap(), max);
            list.iter().map(ToString::to_string).collect()
        };
        assert_eq!(
            vec!["192.168.1.4:4000", "100.101.2.3:4000"],
            own("0.0.0.0:4000", 8)
        );
        let both = [
            "192.168.1.4:4000",
            "[fd00::4]:4000",
            "100.101.2.3:4000",
            "[fd7a:115c:a1e0::5]:4000",
        ];
        assert_eq!(both.to_vec(), own("[::]:4000", 8));
        assert_eq!(vec![both[0], both[2], both[3]], own("[::]:4000", 3));
        // IPv4 before IPv6, whatever the order the system lists them in.
        let n = nets(vec![
            iface("Wi-Fi", "fd00::4", true),
            iface("Wi-Fi", "fd00::5", true),
            iface("Ethernet", "192.168.1.4", true),
            iface("Wi-Fi", "10.0.0.4", true),
        ]);
        let two = n.own_addrs("[::]:4000".parse().unwrap(), 2);
        assert_eq!(
            vec!["10.0.0.4:4000", "192.168.1.4:4000"],
            two.iter().map(ToString::to_string).collect::<Vec<_>>()
        );
        // The one the system goes out through is kept before others.
        let n = nets(vec![
            iface("vEthernet", "172.17.0.1", true),
            iface("eth0", "192.168.1.4", true),
        ]);
        let one = n.own_addrs("0.0.0.0:4000".parse().unwrap(), 1);
        assert_eq!(vec!["192.168.1.4:4000".parse::<SocketAddr>().unwrap()], one);
        // Listening at one address only, a device is reached there or nowhere.
        assert_eq!(vec!["10.0.0.9:4000"], own("10.0.0.9:4000", 8));
        assert!(own("127.0.0.1:4000", 8).is_empty());
    }

    #[test]
    fn the_interfaces_are_read_once_for_many_questions() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (count, wifi) = (calls.clone(), iface("wlan0", "192.168.1.4", true));
        let n = Nets::new(
            Arc::new(move || {
                count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Ok(vec![wifi.clone()])
            }),
            Arc::new(|_| None),
        );
        for _ in 0..5 {
            assert_eq!(1, n.own_addrs("0.0.0.0:4000".parse().unwrap(), 8).len());
            let _ = kind(&n, "100.64.0.1");
        }
        assert_eq!(1, calls.load(std::sync::atomic::Ordering::Relaxed));
        n.seen.lock().unwrap().as_mut().unwrap().at -= FRESH;
        n.joined();
        assert_eq!(2, calls.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[test]
    fn the_networks_joined_leave_out_what_leads_nowhere() {
        let mut list = vec![
            iface("lo", "127.0.0.1", true),
            iface("lo", "::1", true),
            iface("wlan0", "fe80::4", true),
            iface("eth0", "10.0.0.4", false),
        ];
        assert_eq!(Some(Vec::new()), nets(list.clone()).joined());
        list.push(iface("wlan0", "192.168.1.4", true));
        let wifi: IpAddr = "192.168.1.4".parse().unwrap();
        assert_eq!(Some(vec![wifi]), nets(list).joined());
        let unknown = Nets::new(
            Arc::new(|| Err(std::io::Error::other("busy"))),
            Arc::new(|_| None),
        );
        assert_eq!(None, unknown.joined());
    }

    #[test]
    fn this_devices_own_address_and_a_broadcast_are_nobodys() {
        let mut wifi = iface("wlan0", "192.168.1.4", true);
        wifi.broadcast = Some("192.168.1.255".parse().unwrap());
        let n = nets(vec![wifi]);
        let nobodys = |a: &str| n.is_nobodys(a.parse().unwrap(), Some("0.0.0.0:4000".parse().unwrap()));
        assert!(nobodys("192.168.1.4:4000") && nobodys("192.168.1.255:4000"));
        assert!(nobodys("192.168.1.255:4001") && nobodys("[::ffff:192.168.1.4]:4000"));
        // Another device may listen at this address too, as a second user's does.
        assert!(!nobodys("192.168.1.4:4001") && !nobodys("192.168.1.5:4000"));
    }

    #[test]
    fn an_adapter_that_is_down_does_not_count() {
        let down = nets(vec![
            iface("Tailscale", "100.101.2.3", false),
            iface("Tailscale", "fd7a:115c:a1e0::5", false),
        ]);
        assert_eq!(NetKind::Public, kind(&down, "100.64.0.1"));
    }

    #[test]
    fn a_carriers_address_on_this_phone_is_not_tailscale() {
        let carrier = nets(vec![iface("rmnet_data0", "100.70.1.2", true)]);
        assert_eq!(NetKind::Public, kind(&carrier, "100.64.0.1"));
        // Tailscale with its IPv6 turned off is known by its name.
        let v4_only = nets(vec![iface("Tailscale", "100.70.1.2", true)]);
        assert_eq!(NetKind::Private, kind(&v4_only, "100.64.0.1"));
    }

    #[test]
    fn a_carriers_network_beside_tailscale_stays_public() {
        let tun = [
            iface("tun0", "100.101.2.3", true),
            iface("tun0", "fd7a:115c:a1e0::5", true),
        ];
        let mut both = tun.to_vec();
        both.push(iface("rmnet_data0", "100.70.1.2", true));
        // The system reaches this address through the carrier.
        assert_eq!(NetKind::Public, kind(&nets(both.clone()), "100.72.3.4"));
        both.rotate_right(1);
        assert_eq!(NetKind::Private, kind(&nets(both), "100.72.3.4"));
    }

    #[test]
    fn packets_wait_for_no_route_and_forged_senders_cause_few_lookups() {
        let lookups = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = lookups.clone();
        let up = iface("Tailscale", "100.101.2.3", true);
        let n = Nets::new(
            Arc::new(move || Ok(vec![up.clone()])),
            Arc::new(move |ip| {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(20));
                let member: IpAddr = "100.64.0.1".parse().unwrap();
                (ip == member).then(|| "100.101.2.3".parse().unwrap())
            }),
        );
        let settled = |ip: IpAddr| {
            let end = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                if let Some(kind) = n.kind_known(ip) {
                    return kind;
                }
                assert!(std::time::Instant::now() < end, "never answered");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let (member, stranger): (IpAddr, IpAddr) =
            ("100.64.0.1".parse().unwrap(), "100.64.0.9".parse().unwrap());
        assert_eq!(None, n.kind_known(member));
        assert_eq!(NetKind::Private, settled(member));
        assert_eq!(NetKind::Public, settled(stranger));
        // The refusal is remembered.
        for _ in 0..10_000 {
            assert_eq!(Some(NetKind::Public), n.kind_known(stranger));
        }
        assert_eq!(2, lookups.load(std::sync::atomic::Ordering::SeqCst));
        // A new sender in every packet: the lookups are few, and none is waited for.
        let start = std::time::Instant::now();
        for i in 0..5_000u16 {
            let [a, b] = i.to_be_bytes();
            assert_eq!(None, n.kind_known(Ipv4Addr::new(100, 70, a, b).into()));
        }
        let took = start.elapsed();
        std::thread::sleep(Duration::from_millis(900));
        let lookups = lookups.load(std::sync::atomic::Ordering::SeqCst);
        let most = LOOKUPS_PER_SECOND * (1 + usize::try_from(took.as_secs()).unwrap());
        assert!(lookups <= 2 + most, "{lookups} lookups in {took:?}");
        // Addresses outside the range need no lookup.
        assert_eq!(Some(NetKind::Home), n.kind_known("192.168.1.9".parse().unwrap()));
        assert_eq!(Some(NetKind::Public), n.kind_known("8.8.8.8".parse().unwrap()));
    }

    #[test]
    fn a_flood_of_forged_senders_does_not_shut_out_a_device() {
        let up = iface("Tailscale", "100.101.2.3", true);
        let n = Nets::new(
            Arc::new(move || Ok(vec![up.clone()])),
            Arc::new(|ip| {
                std::thread::sleep(Duration::from_millis(5));
                let device = |a: &str| ip == a.parse::<IpAddr>().unwrap();
                (device("100.64.0.1") || device("100.64.0.2")).then(|| "100.101.2.3".parse().unwrap())
            }),
        );
        let (saved, connected): (IpAddr, IpAddr) =
            ("100.64.0.1".parse().unwrap(), "100.64.0.2".parse().unwrap());
        // One was let in before the flood, the other is only known to be a device's.
        n.kind(connected);
        n.expect([saved, "192.168.1.9".parse().unwrap()]);
        let age = |n: &Nets| n.known().kinds.get(&connected).unwrap().0.elapsed();
        n.known().kinds.get_mut(&connected).unwrap().0 -= FRESH;
        let start = std::time::Instant::now();
        let (mut i, mut let_in) = (0u32, None);
        while start.elapsed() < Duration::from_secs(2) {
            for _ in 0..200 {
                i += 1;
                let [_, a, b, c] = i.to_be_bytes();
                n.kind_known(Ipv4Addr::new(100, 70 + (a & 7), b, c).into());
            }
            assert_eq!(Some(NetKind::Private), n.kind_known(connected));
            if n.kind_known(saved) == Some(NetKind::Private) {
                let_in.get_or_insert(start.elapsed());
            }
            assert!(n.known().waiting.len() <= 2 * LOOKUPS_PER_SECOND);
        }
        assert!(let_in.is_some_and(|t| t < Duration::from_secs(1)), "{let_in:?}");
        assert!(age(&n) < FRESH + Duration::from_secs(1), "asked again meanwhile");
    }

    /// Where the system sends the whole range through Tailscale, every forged address in it is one
    /// that was let in, so both kinds have a limit.
    #[test]
    fn forged_senders_are_looked_up_within_a_limit_let_in_before_or_not() {
        for let_in in [true, false] {
            let up = iface("Tailscale", "100.101.2.3", true);
            let lookups = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let count = lookups.clone();
            let n = Nets::new(
                Arc::new(move || Ok(vec![up.clone()])),
                Arc::new(move |_| {
                    count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Some("100.101.2.3".parse().unwrap())
                }),
            );
            let saved: IpAddr = "100.64.0.1".parse().unwrap();
            n.expect([saved]);
            let forged = (0..20_000u16).map(|i| {
                let [a, b] = i.to_be_bytes();
                IpAddr::from(Ipv4Addr::new(100, 70, a, b))
            });
            let before = std::time::Instant::now() - FRESH;
            if let_in {
                let mut known = n.known();
                known
                    .kinds
                    .extend(forged.clone().map(|ip| (ip, (before, NetKind::Private))));
            }
            let start = std::time::Instant::now();
            for ip in forged {
                let now = n.kind_known(ip);
                assert_eq!(
                    let_in.then_some(NetKind::Private),
                    now,
                    "let in meanwhile, or not yet"
                );
            }
            n.kind_known(saved);
            let took = start.elapsed();
            // `saved` isn't asked about again, so its answer comes from that one question. A busy
            // machine may take a while to get to the lookups.
            let done =
                |known: &Known| known.is_idle() && known.at.is_none() && known.kinds.contains_key(&saved);
            let end = std::time::Instant::now() + Duration::from_secs(10);
            while !done(&n.known()) {
                assert!(std::time::Instant::now() < end, "outside the limit");
                std::thread::sleep(Duration::from_millis(5));
            }
            let most = LOOKUPS_PER_SECOND * (1 + usize::try_from(took.as_secs()).unwrap());
            let lookups = lookups.load(std::sync::atomic::Ordering::SeqCst);
            assert!(lookups <= most + 1, "{lookups} lookups in {took:?}");
            assert_eq!(Some(NetKind::Private), n.kind_known(saved));
        }
    }

    #[test]
    fn new_senders_do_not_take_the_place_of_one_let_in_before() {
        let up = iface("Tailscale", "100.101.2.3", true);
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let (wait, looked_up) = (Mutex::new(wait), Arc::new(Mutex::new(Vec::new())));
        let log = looked_up.clone();
        let n = Nets::new(
            Arc::new(move || Ok(vec![up.clone()])),
            Arc::new(move |ip| {
                log.lock().unwrap().push(ip);
                // Each lookup waits until the test drops `go`, so what is asked stays waiting.
                let _ = wait.lock().unwrap().recv();
                Some("100.101.2.3".parse().unwrap())
            }),
        );
        for i in 0..2 * u16::try_from(LOOKUPS_PER_SECOND).unwrap() {
            let [a, b] = i.to_be_bytes();
            n.kind_known(Ipv4Addr::new(100, 70, a, b).into());
        }
        let connected: IpAddr = "100.64.0.1".parse().unwrap();
        let before = std::time::Instant::now() - FRESH;
        n.known().kinds.insert(connected, (before, NetKind::Private));
        assert_eq!(Some(NetKind::Private), n.kind_known(connected));
        drop(go);
        let end = std::time::Instant::now() + Duration::from_secs(5);
        while !n.known().is_idle() && std::time::Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        // At most one new one was already being looked up.
        let place = looked_up.lock().unwrap().iter().position(|ip| *ip == connected);
        assert!(place.is_some_and(|p| p <= 1), "looked up in place {place:?}");
    }

    #[test]
    fn one_thread_looks_up_senders_that_come_one_by_one() {
        let up = iface("Tailscale", "100.101.2.3", true);
        let threads = Arc::new(Mutex::new(HashSet::new()));
        let seen = threads.clone();
        let n = Nets::new(
            Arc::new(move || Ok(vec![up.clone()])),
            Arc::new(move |_| {
                seen.lock().unwrap().insert(std::thread::current().id());
                None
            }),
        );
        for i in 0..50 {
            n.kind_known(Ipv4Addr::new(100, 70, 0, i).into());
            std::thread::sleep(Duration::from_millis(4));
        }
        // A busy machine may hold this test up for longer than the thread waits.
        assert!(threads.lock().unwrap().len() <= 5);
        // It ends when nothing comes, and another one starts later.
        let until = |done: &dyn Fn() -> bool| {
            let end = std::time::Instant::now() + Duration::from_secs(10);
            while !done() {
                assert!(std::time::Instant::now() < end);
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        until(&|| !n.known().looking);
        let before = threads.lock().unwrap().len();
        n.kind_known("100.70.1.1".parse().unwrap());
        until(&|| threads.lock().unwrap().len() > before);
    }

    #[test]
    fn a_failed_lookup_keeps_the_last_answer() {
        let up = iface("Tailscale", "100.101.2.3", true);
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let n = Nets::new(
            Arc::new(
                move || match calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed) {
                    0 => Ok(vec![up.clone()]),
                    _ => Err(std::io::Error::other("busy")),
                },
            ),
            Arc::new(|_| Some("100.101.2.3".parse().unwrap())),
        );
        assert_eq!(NetKind::Private, kind(&n, "100.64.0.1"));
        n.seen.lock().unwrap().as_mut().unwrap().at -= FRESH;
        assert_eq!(NetKind::Private, kind(&n, "100.64.0.1"));
    }

    #[test]
    fn the_system_route_to_this_machine_is_this_machine() {
        let lo: IpAddr = "127.0.0.1".parse().unwrap();
        assert_eq!(Some(lo), system_route(lo));
    }

    #[test]
    fn this_machine_can_be_asked() {
        assert_eq!(NetKind::Home, kind(&Nets::system(), "127.0.0.1"));
        // With Tailscale up, this looks its route up from a port on every address, and the
        // Windows firewall may ask.
        if !cfg!(windows) {
            let _ = kind(&Nets::system(), "100.64.0.1");
        }
    }
}
