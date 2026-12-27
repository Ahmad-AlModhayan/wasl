//! Keeps discovery on the home network going (docs/DEVICE_SYNC.md §7).
//!
//! The mDNS library opens its sockets once, at its start, and tells nobody when it can't: another
//! program holds the port, say. So whether it works is judged by what it is for: this device browses
//! what it announces, and hears its own announcement back from the network while the sockets work, at
//! its address there. Not heard, or not any more (it expires within two minutes), discovery isn't
//! running, whatever the cause, and it is started again as it was: after a change of networks, and
//! every [`RETRY`].

use std::net::IpAddr;
use std::sync::{Arc, Weak};
use std::time::Duration;

use futures_util::StreamExt;
use futures_util::stream::{self, BoxStream};
use tokio::time::Instant;
use wasl_engine::Discovery;
use wasl_net::discover::{DiscoverError, Lan, Seen, Token};

use crate::devices::{DISCOVERY_DIALS, Devices, INTERNET_EVERY};

/// How long an announcement gets to be heard after a start or a change of networks: the library takes
/// a second for the first and looks at the networks every five.
const SETTLES: Duration = Duration::from_secs(15);
/// How often discovery that doesn't work is started again while the networks stay the same.
const RETRY: Duration = Duration::from_secs(300);

/// The discovery that runs now, if any.
#[derive(Default)]
pub(crate) struct LanSlot {
    pub(crate) lan: Option<Lan>,
    /// The devices are closed: nothing is started any more.
    closed: bool,
}

impl LanSlot {
    pub(crate) fn close(&mut self) {
        self.closed = true;
        self.lan = None;
    }
}

/// Discovery that was started: what to hold while it runs, and what it sees.
pub(crate) type Started = (Option<Lan>, BoxStream<'static, Seen>);

/// How discovery is started and where it is expected to work. Tests put their own in.
pub(crate) struct Finder {
    /// Announces the token with the port, and that a pairing is open when it is, and looks for others.
    pub(crate) start: Box<dyn Fn(Token, u16, bool) -> Result<Started, DiscoverError> + Send + Sync>,
    /// This device's addresses on home networks.
    pub(crate) home: Box<dyn Fn() -> Vec<IpAddr> + Send + Sync>,
}

impl Finder {
    pub(crate) fn system() -> Finder {
        Finder {
            start: Box::new(|token, port, pairing| {
                // every address: mDNS is multicast. Tests set `discover: false`.
                let lan = Lan::new()?;
                lan.announce(token, port)?;
                if pairing {
                    lan.announce_pairing(token, port)?;
                }
                let seen = stream::unfold(
                    lan.browse()?,
                    |mut b| async move { Some((b.next_seen().await?, b)) },
                );
                Ok((Some(lan), seen.boxed()))
            }),
            home: Box::new(wasl_net::discover::home_addrs),
        }
    }
}

/// Discovery since it was last started.
struct Watch {
    /// This device's addresses on home networks now.
    home: Vec<IpAddr>,
    /// Those its own announcement was last heard with.
    heard: Vec<IpAddr>,
    started: Instant,
    /// When something last happened after which it may take a moment.
    since: Instant,
    /// The networks changed since it last worked.
    moved: bool,
}

impl Watch {
    fn new(mut home: Vec<IpAddr>) -> Watch {
        home.sort();
        let now = Instant::now();
        Watch {
            home,
            heard: Vec::new(),
            started: now,
            since: now,
            moved: false,
        }
    }

    /// This device's addresses on home networks are these now.
    fn looked(&mut self, mut home: Vec<IpAddr>) {
        home.sort();
        if home != self.home {
            self.home = home;
            self.since = Instant::now();
            self.moved = true;
        }
        self.moved &= !self.works();
    }

    /// Its own announcement was heard with these addresses, or not any more.
    fn heard(&mut self, addrs: Vec<IpAddr>) {
        let worked = self.works();
        self.heard = addrs;
        if worked && !self.works() {
            self.since = Instant::now();
        }
        self.moved &= !self.works();
    }

    /// Heard at an address this device has there. Over IPv4 where it has one: the two kinds of sockets
    /// fail apart, and each tells the addresses of its own kind.
    fn works(&self) -> bool {
        let v4 = self.home.iter().any(IpAddr::is_ipv4);
        let mut counts = self.home.iter().filter(|a| a.is_ipv4() == v4);
        counts.any(|a| self.heard.contains(a))
    }

    /// How discovery is, once that can be told.
    fn state(&self) -> Option<Discovery> {
        if self.home.is_empty() {
            Some(Discovery::NoNetwork)
        } else if self.works() {
            Some(Discovery::Running)
        } else {
            (self.since.elapsed() >= SETTLES).then_some(Discovery::NotRunning)
        }
    }

    fn start_again(&self) -> bool {
        self.state() == Some(Discovery::NotRunning) && (self.moved || self.started.elapsed() >= RETRY)
    }
}

impl Devices {
    /// Starts discovery in place of the one that ran. What it sees; nothing when it can't be started.
    pub(crate) fn restart_discovery(&self, finder: &Finder) -> BoxStream<'static, Seen> {
        let mut slot = self.lan();
        // First: its goodbye would take the new announcement back.
        slot.lan = None;
        let port = self.local_addr().map(|a| a.port());
        if let (false, Ok(port)) = (slot.closed, port)
            && let Ok((lan, seen)) = (finder.start)(self.token(), port, self.pairing_open())
        {
            slot.lan = lan;
            return seen;
        }
        stream::pending().boxed()
    }
}

/// Follows discovery, whose first start sees `seen`: connects to the members it finds, and starts it
/// again when it doesn't work. Ends with the devices.
pub(crate) async fn follow_discovery(
    devices: Weak<Devices>,
    finder: Finder,
    mut seen: BoxStream<'static, Seen>,
) {
    // Anyone on the network can announce: dials run a few at a time, each bounded.
    let dials = Arc::new(tokio::sync::Semaphore::new(DISCOVERY_DIALS));
    let mut look = tokio::time::interval(INTERNET_EVERY);
    look.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut state = Discovery::Starting;
    loop {
        let Some(me) = devices.upgrade().map(|d| d.token()) else {
            return;
        };
        let mut watch = Watch::new((finder.home)());
        while !watch.start_again() {
            tokio::select! {
                _ = look.tick() => watch.looked((finder.home)()),
                next = seen.next() => match next {
                    Some(Seen::Here(own)) if own.token == me => {
                        watch.heard(own.addrs.iter().map(|a| a.ip()).collect());
                    }
                    Some(Seen::Gone(token)) if token == me => watch.heard(Vec::new()),
                    Some(Seen::Gone(_)) => {}
                    Some(Seen::Here(found)) => {
                        let Ok(permit) = dials.clone().acquire_owned().await else { return };
                        let Some(d) = devices.upgrade() else { return };
                        tokio::spawn(async move {
                            // A stranger fails the handshake; a member is kept.
                            let _ = d.connect_found(&found.addrs).await;
                            drop(permit);
                        });
                    }
                    // The library's thread ended.
                    None => {
                        seen = stream::pending().boxed();
                        watch.heard(Vec::new());
                    }
                },
            }
            if let Some(now) = watch.state().filter(|now| *now != state) {
                state = now;
                let Some(d) = devices.upgrade() else { return };
                d.set_discovery(state);
            }
        }
        let Some(d) = devices.upgrade() else { return };
        seen = d.restart_discovery(&finder);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;
    use std::sync::Mutex;
    use tokio::sync::mpsc;
    use wasl_net::discover::Found;
    use wasl_net::{MemoryKeyStore, Nets};
    use wasl_store::{Log, SharedStore, Store};

    const HOME: &str = "192.168.1.20";

    fn ips(all: &[&str]) -> Vec<IpAddr> {
        all.iter().map(|a| a.parse().unwrap()).collect()
    }

    /// The network and the mDNS library, as far as this device sees them.
    #[derive(Default)]
    struct Net {
        home: Vec<IpAddr>,
        /// Where its announcement is heard from after a start; nowhere while the sockets don't open.
        hears: Vec<IpAddr>,
        /// Each start, and whether a pairing was announced with it.
        starts: Vec<bool>,
        tell: Option<(Token, mpsc::UnboundedSender<Seen>)>,
    }

    impl Net {
        fn hear(&self, from: &[&str]) {
            let (token, tell) = self.tell.as_ref().unwrap();
            let addrs = ips(from)
                .into_iter()
                .map(|ip| SocketAddr::new(ip, 4000))
                .collect();
            tell.send(Seen::Here(Found { token: *token, addrs })).unwrap();
        }
    }

    struct World {
        devices: Arc<Devices>,
        net: Arc<Mutex<Net>>,
        dir: tempfile::TempDir,
    }

    impl World {
        fn start(home: &[&str], hears: &[&str]) -> World {
            let dir = tempfile::tempdir().unwrap();
            let store = SharedStore::new(Store::open_in_memory().unwrap());
            store.lock().set_log(Log::in_dir(dir.path().join("logs")));
            let cfg = crate::DeviceConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                discover: false,
                kind: wasl_proto::DeviceKind::Desktop,
                nets: Nets::new(Arc::new(|| Ok(Vec::new())), Arc::new(|_| None)),
            };
            let no_folder = Arc::new(|_: &wasl_store::Pair| unreachable!("no folder is opened"));
            let keys = MemoryKeyStore::default();
            let (devices, _) =
                Devices::open(dir.path(), &keys, store, no_folder, "Planted name", &cfg).unwrap();
            let net = Arc::new(Mutex::new(Net {
                home: ips(home),
                hears: ips(hears),
                ..Net::default()
            }));
            let (at_start, at_home) = (net.clone(), net.clone());
            devices.start_discovery(Finder {
                start: Box::new(move |token, _, pairing| {
                    let mut net = at_start.lock().unwrap();
                    let (tell, heard) = mpsc::unbounded_channel();
                    net.starts.push(pairing);
                    net.tell = Some((token, tell));
                    if !net.hears.is_empty() {
                        let hears: Vec<String> = net.hears.iter().map(ToString::to_string).collect();
                        net.hear(&hears.iter().map(String::as_str).collect::<Vec<_>>());
                    }
                    let seen = stream::unfold(heard, |mut h| async move { Some((h.recv().await?, h)) });
                    Ok((None, seen.boxed()))
                }),
                home: Box::new(move || at_home.lock().unwrap().home.clone()),
            });
            World { devices, net, dir }
        }

        fn net(&self) -> std::sync::MutexGuard<'_, Net> {
            self.net.lock().unwrap()
        }

        /// How often discovery was started, and how it is, this many seconds from now.
        async fn after(&self, secs: u64) -> (usize, Discovery) {
            tokio::time::sleep(Duration::from_secs(secs)).await;
            (self.net().starts.len(), self.devices.discovery())
        }

        fn log(&self) -> String {
            std::fs::read_to_string(self.dir.path().join("logs").join("wasl.log")).unwrap_or_default()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn discovery_that_did_not_start_is_started_again_every_few_minutes_until_it_works() {
        let w = World::start(&[HOME], &[]);
        assert_eq!((1, Discovery::Starting), w.after(1).await);
        assert_eq!((1, Discovery::NotRunning), w.after(30).await);
        assert_eq!((1, Discovery::NotRunning), w.after(240).await, "not all the time");
        assert_eq!((2, Discovery::NotRunning), w.after(60).await);
        // The other program let go of the port.
        w.net().hears = ips(&[HOME]);
        assert_eq!((3, Discovery::Running), w.after(300).await);
        assert_eq!(
            (3, Discovery::Running),
            w.after(3600).await,
            "left alone once it works"
        );
        let log = w.log();
        let said: Vec<&str> = log
            .lines()
            .filter_map(|l| l.split_once(" discovery "))
            .map(|l| l.1)
            .collect();
        assert_eq!(
            ["state=starting", "state=not_running", "state=running"],
            said[..],
            "{log}"
        );
        assert!(!log.contains("192.168"), "{log}");
    }

    #[tokio::test(start_paused = true)]
    async fn discovery_that_does_not_work_is_started_again_when_the_networks_change() {
        let w = World::start(&[HOME], &[]);
        assert_eq!((1, Discovery::NotRunning), w.after(60).await);
        w.net().home = ips(&["10.0.0.7"]);
        w.net().hears = ips(&["10.0.0.7"]);
        assert_eq!((2, Discovery::Running), w.after(25).await);
    }

    #[tokio::test(start_paused = true)]
    async fn discovery_that_works_follows_a_change_of_networks_by_itself() {
        let w = World::start(&[HOME], &[HOME]);
        assert_eq!((1, Discovery::Running), w.after(60).await);
        w.net().home = ips(&["10.0.0.7"]);
        tokio::time::sleep(Duration::from_secs(8)).await;
        w.net().hear(&["10.0.0.7"]);
        assert_eq!((1, Discovery::Running), w.after(3600).await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_lost_socket_is_noticed_and_opened_again() {
        let w = World::start(&[HOME], &[HOME]);
        assert_eq!((1, Discovery::Running), w.after(3600).await);
        // Nothing answers for the announcement any more, and it expired.
        let (token, tell) = w.net().tell.clone().unwrap();
        tell.send(Seen::Gone(token)).unwrap();
        assert_eq!(
            (1, Discovery::Running),
            w.after(5).await,
            "it may come back by itself"
        );
        assert_eq!((2, Discovery::Running), w.after(20).await);
        // Whoever takes it back again and again gets no more starts than that.
        let (token, tell) = w.net().tell.clone().unwrap();
        tell.send(Seen::Gone(token)).unwrap();
        assert_eq!((2, Discovery::NotRunning), w.after(240).await);
        // And one whose thread ended.
        assert_eq!((3, Discovery::Running), w.after(60).await);
        w.net().tell = None;
        assert_eq!((4, Discovery::Running), w.after(330).await);
    }

    #[tokio::test(start_paused = true)]
    async fn without_a_home_network_there_is_nothing_to_start_again() {
        let w = World::start(&[], &[]);
        assert_eq!((1, Discovery::NoNetwork), w.after(3600).await);
        w.net().home = ips(&[HOME]);
        w.net().hears = ips(&[HOME]);
        assert_eq!((2, Discovery::Running), w.after(25).await);
    }

    /// The two kinds of sockets fail apart, and most devices are found over IPv4.
    #[tokio::test(start_paused = true)]
    async fn being_heard_over_ipv6_alone_is_not_enough_where_there_is_ipv4() {
        let w = World::start(&[HOME, "fe80::20"], &["fe80::20"]);
        assert_eq!((1, Discovery::NotRunning), w.after(60).await);
        // Nor is this device's token from somewhere else, or from itself alone.
        w.net().hear(&["192.168.1.99", "127.0.0.1"]);
        assert_eq!((1, Discovery::NotRunning), w.after(60).await);
        w.net().hear(&["fe80::20", HOME]);
        assert_eq!((1, Discovery::Running), w.after(60).await);
        let only = World::start(&["fe80::20"], &["fe80::20"]);
        assert_eq!((1, Discovery::Running), only.after(60).await);
    }

    #[tokio::test(start_paused = true)]
    async fn an_open_pairing_is_announced_again_and_nothing_starts_after_the_end() {
        let w = World::start(&[HOME], &[]);
        assert_eq!((1, Discovery::NotRunning), w.after(60).await);
        w.devices.open_pairing(w.devices.service());
        w.after(300).await;
        w.devices.close_pairing();
        w.after(300).await;
        assert_eq!([false, true, false], w.net().starts[..]);
        w.devices.close();
        assert_eq!((3, Discovery::Off), w.after(3600).await);
    }
}
