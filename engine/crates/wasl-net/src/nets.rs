//! Which network an address belongs to, as this device sees it: the home network, this device's
//! own Tailscale network, or beyond both.
//!
//! Tailscale gives each device an address in `100.64.0.0/10` and one in `fd7a:115c:a1e0::/48`.
//! The IPv4 range is not Tailscale's alone: mobile carriers number their customers from it, and a
//! phone on such a network even holds an address in it. So an address in either range counts as
//! private only while this device has Tailscale's own adapter up and the system sends traffic for
//! that address through it ([`Nets::kind`]).

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::time::Instant;

use crate::rendezvous::is_lan_ip;

/// How long a look at the interfaces is reused: every request on a Tailscale link asks, and so
/// does every device that wants to know this one's addresses.
const FRESH: Duration = Duration::from_secs(2);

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

/// Asks the system for its route to `ip`. Connecting a UDP socket only looks the route up;
/// nothing is sent.
fn system_route(ip: IpAddr) -> Option<IpAddr> {
    let any: IpAddr = match ip {
        IpAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        IpAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
    };
    let socket = UdpSocket::bind(SocketAddr::new(any, 0)).ok()?;
    socket.connect(SocketAddr::new(ip, 9)).ok()?;
    Some(socket.local_addr().ok()?.ip().to_canonical())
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
    seen: Arc<Mutex<Option<Seen>>>,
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
            seen: Arc::default(),
        }
    }

    /// Treats every loopback address as `ip`, so a test on the loopback interface can play a
    /// device at any address.
    #[doc(hidden)]
    pub fn with_loopback_as(mut self, ip: IpAddr) -> Self {
        self.loopback_as = Some(ip);
        self
    }

    /// `ip` in its plain form, and in a test what the loopback interface plays.
    fn seen_as(&self, ip: IpAddr) -> IpAddr {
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
            if !ours.is_empty() && (self.route)(ip).is_some_and(|from| ours.contains(&from)) {
                NetKind::Private
            } else {
                NetKind::Public
            }
        } else if is_lan_ip(ip) {
            NetKind::Home
        } else {
            NetKind::Public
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
        private.truncate(max);
        let mut out: Vec<IpAddr> = Vec::new();
        // An address nobody has (RFC 5737), so its route is the default one. Nothing is sent.
        let main = (self.route)(Ipv4Addr::new(192, 0, 2, 1).into());
        let mut home: Vec<&Interface> = all.iter().filter(|i| i.up && !in_tailscale_range(i.ip)).collect();
        home.sort_by_key(|i| Some(i.ip) != main);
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
        let _ = kind(&Nets::system(), "100.64.0.1");
    }
}
