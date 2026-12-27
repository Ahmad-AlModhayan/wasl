//! Keeps discovery on the home network going (docs/DEVICE_SYNC.md §7).
//!
//! The mDNS library opens its sockets once, at its start, and tells nobody when it can't: another
//! program holds the port, say. So whether it works is judged by what it is for: this device browses
//! what it announces, and hears its own announcement back on each home network while the sockets work
//! there. Not heard, or not any more (it expires within two minutes), discovery doesn't work there,
//! whatever the cause, and it is started again as it was: after a change of networks, and then after
//! [`RETRY`], or longer beside a network that works.
//!
//! That this device hears itself is all this says. Another device may still not hear it, or not be
//! heard: a firewall or the router can be in between. And a loss of IPv4 alone, after it worked, does
//! not show while IPv6 still works on the same interface (`Watch::silent`).

use std::sync::{Arc, Weak};
use std::time::Duration;

use futures_util::StreamExt;
use futures_util::stream::{self, BoxStream};
use tokio::time::Instant;
use wasl_engine::Discovery;
use wasl_net::discover::{DiscoverError, Lan, OnInterface, Seen, Token};

use crate::devices::{DISCOVERY_DIALS, Devices, INTERNET_EVERY};

/// How long an announcement gets to be heard after a start or a change of networks: the library takes
/// a second for the first and looks at the networks every five.
const SETTLES: Duration = Duration::from_secs(15);
/// How long discovery that doesn't work runs before it is started again while the networks stay the
/// same. Beside a network that works, at least this long whatever changes, and twice as long each time
/// that changed nothing, up to [`MOST`]: there may be an adapter that never hears itself, and a start
/// interrupts the networks that work.
const RETRY: Duration = Duration::from_secs(300);
const MOST: Duration = Duration::from_secs(3600);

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
    pub(crate) home: Box<dyn Fn() -> Vec<OnInterface> + Send + Sync>,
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
    home: Vec<OnInterface>,
    /// Those its own announcement was last heard with, and where.
    heard: Vec<OnInterface>,
    started: Instant,
    /// When something last happened after which it may take a moment.
    since: Instant,
    /// The networks changed since it last worked on all of them.
    moved: bool,
    /// What was silent when it was last started again for that, and how long it then runs before the
    /// next start for the same.
    tried: Vec<OnInterface>,
    wait: Duration,
}

impl Watch {
    fn new(mut home: Vec<OnInterface>) -> Watch {
        home.sort();
        let now = Instant::now();
        Watch {
            home,
            heard: Vec::new(),
            started: now,
            since: now,
            moved: false,
            tried: Vec::new(),
            wait: RETRY,
        }
    }

    /// It is started again now. For the same as the last time, beside a network that works: that start
    /// changed nothing, so the next one waits twice as long.
    fn again(&self, home: Vec<OnInterface>) -> Watch {
        let tried = self.silent();
        let wait = if tried == self.tried && self.hears_any() {
            (self.wait * 2).min(MOST)
        } else {
            RETRY
        };
        Watch {
            tried,
            wait,
            ..Watch::new(home)
        }
    }

    /// This device's addresses on home networks are these now.
    fn looked(&mut self, mut home: Vec<OnInterface>) {
        home.sort();
        if home != self.home {
            // One that comes back later is new again.
            self.tried.retain(|a| home.contains(a));
            self.home = home;
            self.since = Instant::now();
            self.moved = true;
        }
        self.settle();
    }

    /// Its own announcement was heard with these addresses, or not any more.
    fn heard(&mut self, addrs: Vec<OnInterface>) {
        let before = self.silent();
        self.heard = addrs;
        if self.silent().iter().any(|a| !before.contains(a)) {
            self.since = Instant::now();
        }
        self.settle();
    }

    fn settle(&mut self) {
        if self.silent().is_empty() {
            self.moved = false;
            self.tried.clear();
        }
    }

    /// This device's addresses on the interfaces where it doesn't hear itself. Each interface is judged
    /// alone: an adapter for virtual machines hears itself whatever the Wi-Fi does. And over IPv4 where
    /// it has that: the two kinds of sockets fail apart, and most devices are found over IPv4.
    ///
    /// An address is announced only once its kind of socket was opened and has joined on its interface,
    /// so a failure of either shows. A loss after that shows only when nothing is heard on the interface
    /// any more: while IPv6 works there, it keeps the IPv4 address heard (`Browser::next_seen`).
    fn silent(&self) -> Vec<OnInterface> {
        let judged = |a: &&OnInterface| {
            let v4 = |b: &OnInterface| b.interface == a.interface && b.ip.is_ipv4();
            a.ip.is_ipv4() || !self.home.iter().any(v4)
        };
        let hears = |interface| {
            let mut judged = self.home.iter().filter(judged);
            judged.any(|a| a.interface == interface && self.heard.contains(a))
        };
        let silent = self.home.iter().filter(judged);
        silent.filter(|a| !hears(a.interface)).copied().collect()
    }

    /// Whether it hears itself on one of its home networks at least.
    fn hears_any(&self) -> bool {
        let silent = self.silent();
        let hears = |a: &OnInterface| silent.iter().all(|s| s.interface != a.interface);
        self.home.iter().any(hears)
    }

    /// How discovery is, once that can be told.
    fn state(&self) -> Option<Discovery> {
        let silent = self.silent();
        if self.home.is_empty() {
            Some(Discovery::NoNetwork)
        } else if silent.is_empty() {
            Some(Discovery::Running)
        } else if self.since.elapsed() < SETTLES {
            None
        } else if self.hears_any() {
            Some(Discovery::Partly)
        } else {
            Some(Discovery::NotRunning)
        }
    }

    fn start_again(&self) -> bool {
        let silent = self.silent();
        if silent.is_empty() || self.since.elapsed() < SETTLES {
            return false;
        }
        let new = silent.iter().any(|a| !self.tried.contains(a));
        let runs = self.started.elapsed();
        if self.hears_any() {
            // A start interrupts what works: not for each return of an adapter that comes and goes.
            runs >= if new { RETRY } else { self.wait }
        } else {
            (self.moved && new) || runs >= RETRY
        }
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
    let mut watch = Watch::new((finder.home)());
    loop {
        let Some(me) = devices.upgrade().map(|d| d.token()) else {
            return;
        };
        while !watch.start_again() {
            tokio::select! {
                _ = look.tick() => watch.looked((finder.home)()),
                next = seen.next() => match next {
                    Some(Seen::Here(own, heard)) if own.token == me => watch.heard(heard),
                    Some(Seen::Gone(token)) if token == me => watch.heard(Vec::new()),
                    Some(Seen::Gone(_)) => {}
                    Some(Seen::Here(found, _)) => {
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
        watch = watch.again((finder.home)());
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

    /// The same Wi-Fi's address over IPv6, and an adapter for virtual machines beside it.
    const HOME_V6: &str = "fe80::20";
    const VIRTUAL: &str = "172.20.0.1@2";

    /// Addresses, on interface 1 or the one after the `@`.
    fn on(all: &[&str]) -> Vec<OnInterface> {
        let one = |a: &&str| {
            let (ip, interface) = a.split_once('@').unwrap_or((a, "1"));
            OnInterface {
                interface: interface.parse().unwrap(),
                ip: ip.parse().unwrap(),
            }
        };
        all.iter().map(one).collect()
    }

    /// The network and the mDNS library, as far as this device sees them.
    #[derive(Default)]
    struct Net {
        home: Vec<OnInterface>,
        /// Where its announcement is heard from after a start; nowhere while the sockets don't open.
        hears: Vec<OnInterface>,
        /// Each start, and whether a pairing was announced with it.
        starts: Vec<bool>,
        tell: Option<(Token, mpsc::UnboundedSender<Seen>)>,
    }

    impl Net {
        fn hear(&self, from: &[&str]) {
            self.hear_all(on(from));
        }

        fn hear_all(&self, from: Vec<OnInterface>) {
            let (token, tell) = self.tell.as_ref().unwrap();
            let addrs = from.iter().map(|a| SocketAddr::new(a.ip, 4000)).collect();
            tell.send(Seen::Here(Found { token: *token, addrs }, from))
                .unwrap();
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
                home: on(home),
                hears: on(hears),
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
                        net.hear_all(net.hears.clone());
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
        w.net().hears = on(&[HOME]);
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
        w.net().home = on(&["10.0.0.7"]);
        w.net().hears = on(&["10.0.0.7"]);
        assert_eq!((2, Discovery::Running), w.after(25).await);
    }

    #[tokio::test(start_paused = true)]
    async fn discovery_that_works_follows_a_change_of_networks_by_itself() {
        let w = World::start(&[HOME], &[HOME]);
        assert_eq!((1, Discovery::Running), w.after(60).await);
        w.net().home = on(&["10.0.0.7"]);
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
        w.net().home = on(&[HOME]);
        w.net().hears = on(&[HOME]);
        assert_eq!((2, Discovery::Running), w.after(25).await);
    }

    /// The two kinds of sockets fail apart, and most devices are found over IPv4.
    #[tokio::test(start_paused = true)]
    async fn being_heard_over_ipv6_alone_is_not_enough_where_there_is_ipv4() {
        let w = World::start(&[HOME, HOME_V6], &[HOME_V6]);
        assert_eq!((1, Discovery::NotRunning), w.after(60).await);
        // Nor is this device's token from somewhere else, or from itself alone.
        w.net().hear(&["192.168.1.99", "127.0.0.1"]);
        assert_eq!((1, Discovery::NotRunning), w.after(60).await);
        w.net().hear(&[HOME_V6, HOME]);
        assert_eq!((1, Discovery::Running), w.after(60).await);
        let only = World::start(&[HOME_V6], &[HOME_V6]);
        assert_eq!((1, Discovery::Running), only.after(60).await);
    }

    /// An adapter of a virtual machine or a container hears itself whatever the Wi-Fi does.
    #[tokio::test(start_paused = true)]
    async fn a_network_that_is_heard_does_not_hide_one_that_is_not() {
        let w = World::start(&[HOME, HOME_V6, VIRTUAL], &[HOME_V6, VIRTUAL]);
        assert_eq!((1, Discovery::Partly), w.after(60).await);
        w.net().hears = on(&[HOME, HOME_V6, VIRTUAL]);
        assert_eq!((2, Discovery::Running), w.after(300).await);
        assert_eq!((2, Discovery::Running), w.after(3600).await);
        // Lost later there alone.
        w.net().hear(&[VIRTUAL]);
        assert_eq!((3, Discovery::Running), w.after(20).await);
    }

    /// Two interfaces on one network each announce the addresses of both.
    #[tokio::test(start_paused = true)]
    async fn an_address_counts_only_on_its_own_interface() {
        let cable = "192.168.1.21@2";
        let w = World::start(&[HOME, cable], &["192.168.1.20@2", cable]);
        assert_eq!((1, Discovery::Partly), w.after(60).await);
        w.net().hear(&[HOME, "192.168.1.20@2", cable]);
        assert_eq!((1, Discovery::Running), w.after(60).await);
    }

    #[tokio::test(start_paused = true)]
    async fn an_adapter_that_never_hears_itself_causes_fewer_and_fewer_starts() {
        let w = World::start(&[HOME, VIRTUAL], &[HOME]);
        assert_eq!((1, Discovery::Partly), w.after(290).await);
        // After 5 minutes, then 5, 10, 20, 40, and 60 from there on.
        assert_eq!((3, Discovery::Partly), w.after(330).await);
        assert_eq!((3, Discovery::Partly), w.after(500).await);
        // Not close to the next start, which is on the hour.
        let (starts, _) = w.after(24 * 3600 + 1500).await;
        assert!((26..=30).contains(&starts), "{starts}");
        // Another network that works is no reason, a change of the one that worked is.
        w.net().home = on(&[HOME, VIRTUAL, "10.0.0.7@3"]);
        w.net().hears = on(&[HOME, "10.0.0.7@3"]);
        w.net().hear(&[HOME, "10.0.0.7@3"]);
        let started = w.net().starts.len();
        assert_eq!((started, Discovery::Partly), w.after(120).await);
        w.net().home = on(&["192.168.7.7", VIRTUAL]);
        w.net().hears = on(&["192.168.7.7"]);
        assert_eq!(started + 1, w.after(25).await.0);
        assert_eq!((started + 1, Discovery::Partly), w.after(20).await);
    }

    /// Nothing works that a start could interrupt, and the port may be free again any minute.
    #[tokio::test(start_paused = true)]
    async fn while_nothing_is_heard_anywhere_it_keeps_trying_every_five_minutes() {
        let w = World::start(&[HOME, VIRTUAL], &[]);
        let (starts, state) = w.after(6 * 3600).await;
        assert_eq!(Discovery::NotRunning, state);
        assert!((70..=73).contains(&starts), "{starts}");
        w.net().hears = on(&[HOME, VIRTUAL]);
        assert_eq!((starts + 1, Discovery::Running), w.after(320).await);
    }

    /// Each time it is back it is new, but the Wi-Fi beside it works and a start interrupts it.
    #[tokio::test(start_paused = true)]
    async fn an_adapter_that_comes_and_goes_does_not_keep_interrupting_one_that_works() {
        let w = World::start(&[HOME], &[HOME]);
        for _ in 0..60 {
            w.net().home = on(&[HOME, VIRTUAL]);
            w.after(30).await;
            w.net().home = on(&[HOME]);
            w.after(30).await;
        }
        let starts = w.net().starts.len();
        assert!((2..=13).contains(&starts), "{starts} in an hour");
    }

    #[tokio::test(start_paused = true)]
    async fn after_a_time_without_a_network_the_same_one_is_tried_again_at_once() {
        let w = World::start(&[HOME], &[]);
        let (starts, _) = w.after(3600).await;
        w.net().home.clear();
        assert_eq!((starts, Discovery::NoNetwork), w.after(60).await);
        w.net().home = on(&[HOME]);
        w.net().hears = on(&[HOME]);
        assert_eq!((starts + 1, Discovery::Running), w.after(25).await);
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
