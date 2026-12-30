//! Where this device's other devices are (docs/DEVICE_SYNC.md §7).
//!
//! Discovery does not cross Tailscale, or a home network that blocks multicast. So each device
//! tells the members it is connected to its own addresses, and keeps theirs in its store: the ones
//! the member sent, the one that last worked and the ones its person typed. They are dialed at
//! start, then less and less often while the device stays away ([`Rounds`]), and at once when a
//! member that is not connected from here is back, or has new ones.
//!
//! What a member sends is kept for that member alone, under the ID its key proved, and only home
//! and Tailscale addresses are kept. Dialing one trusts nobody new: the device that answers must
//! hold that member's key, checked before this device shows its own certificate. A member could
//! still make this device send packets to addresses it chooses (docs/SECURITY.md S2-5), so what a
//! message starts is as small as a hole punch: [`MAX_ANSWER_TARGETS`] addresses, one round at a
//! time, a few a minute.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tokio::time::Instant;
use wasl_core::FindBy;
use wasl_net::holepunch::MAX_ANSWER_TARGETS;
use wasl_net::proto::MAX_ADDRESSES;
use wasl_net::{DeviceId, NetKind, Nets};
use wasl_store::SharedStore;

use crate::rounds::Rounds;

/// Typed addresses kept for one device, the newest first.
const MAX_TYPED: usize = 4;
/// A member that sends its addresses again sooner than this is answered but not listened to.
const HEAR_EVERY: Duration = Duration::from_secs(2);

/// The longest time between two looks at whether this device's networks changed.
pub(crate) const LOOK_EVERY: Duration = Duration::from_secs(60);

/// What is kept about where one device is.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Saved {
    /// As the device itself sent them.
    shared: Vec<SocketAddr>,
    /// The home or Tailscale address this device last reached it at.
    worked: Option<SocketAddr>,
    /// As the person here typed them.
    typed: Vec<SocketAddr>,
}

impl Saved {
    fn ips(self) -> impl Iterator<Item = IpAddr> {
        let all = self.shared.into_iter().chain(self.worked).chain(self.typed);
        all.map(|a| a.ip())
    }
}

/// The saved addresses of every device, and this device's own.
pub(crate) struct AddressBook {
    store: SharedStore,
    nets: Nets,
    /// Where the endpoint listens: the real port, also after a fall back to a free one.
    listen: Option<SocketAddr>,
    /// When each member last sent its addresses, and whether a dial was asked for since.
    heard: Mutex<HashMap<DeviceId, (Instant, bool)>>,
    /// One set of waits for each way devices are looked for: a folder may ask for one of its own.
    rounds: Mutex<HashMap<FindBy, Rounds>>,
    /// What each member last sent, as sent: an address back in it (its Tailscale is on again) is
    /// news for the ways folders chose, though it was kept all along.
    sent: Mutex<HashMap<DeviceId, Vec<SocketAddr>>>,
    /// Those with such news since the last round.
    back: Mutex<HashSet<DeviceId>>,
    /// This device's addresses at the last round.
    joined: Mutex<Option<Vec<IpAddr>>>,
    /// They changed since [`AddressBook::moved`] was last asked.
    moved: AtomicBool,
    /// Told when there may be a device to dial before the next minute.
    pub(crate) news: Notify,
}

/// Addresses to dial, group by group: at home, over Tailscale, typed.
pub(crate) type Groups = [Vec<SocketAddr>; 3];

/// The first of each group, then the next in order: [`MAX_ANSWER_TARGETS`] in all.
fn few(mut groups: Groups) -> Groups {
    let mut room = MAX_ANSWER_TARGETS - groups.iter().filter(|g| !g.is_empty()).count();
    for g in &mut groups {
        let more = room.min(g.len().saturating_sub(1));
        g.truncate(1 + more);
        room -= more;
    }
    groups
}

fn plain(a: SocketAddr) -> SocketAddr {
    match a {
        SocketAddr::V6(v6) if v6.ip().to_ipv4_mapped().is_none() => a,
        _ => SocketAddr::new(a.ip().to_canonical(), a.port()),
    }
}

impl AddressBook {
    pub(crate) fn new(store: SharedStore, nets: Nets, listen: Option<SocketAddr>) -> Self {
        Self {
            store,
            nets,
            listen,
            heard: Mutex::default(),
            rounds: Mutex::new(HashMap::from([(FindBy::Automatic, Rounds::default())])),
            sent: Mutex::default(),
            back: Mutex::default(),
            joined: Mutex::default(),
            moved: AtomicBool::new(false),
            news: Notify::new(),
        }
    }

    /// This device's own addresses, for its other devices.
    pub(crate) fn own(&self) -> Vec<SocketAddr> {
        let Some(listen) = self.listen else {
            return Vec::new();
        };
        self.nets.own_addrs(listen, MAX_ADDRESSES)
    }

    fn load(&self, id: DeviceId) -> Saved {
        let row = self.store.lock().device_addresses(&id.to_string());
        parse(row.ok().flatten())
    }

    /// Whether `addr` is one `id` is known to be at.
    pub(crate) fn knows(&self, id: DeviceId, addr: SocketAddr) -> bool {
        let (saved, addr) = (self.load(id), plain(addr));
        saved.worked == Some(addr) || saved.shared.contains(&addr) || saved.typed.contains(&addr)
    }

    /// Whether the person here typed `addr` for `id`.
    pub(crate) fn typed(&self, id: DeviceId, addr: SocketAddr) -> bool {
        self.load(id).typed.contains(&plain(addr))
    }

    /// Changes what is kept about `id`. The caller holds the group locked and saw `id` in it, so a
    /// removal cannot slip in between and leave the addresses behind.
    /// Returns whether something else is kept now.
    fn update(&self, id: DeviceId, change: impl FnOnce(&mut Saved)) -> bool {
        let id = id.to_string();
        let store = self.store.lock();
        let before = parse(store.device_addresses(&id).ok().flatten());
        let mut after = before.clone();
        change(&mut after);
        // A store that cannot keep them costs a later reconnect, never the link itself.
        let changed = after != before
            && serde_json::to_string(&after).is_ok_and(|row| store.set_device_addresses(&id, &row).is_ok());
        // Not only at the next round of dials: a flood of forged packets may be coming in now.
        self.nets.expect_also(after.ips());
        changed
    }

    /// Keeps the addresses `id` sent for itself, in place of those it sent before.
    pub(crate) fn take_shared(&self, id: DeviceId, sent: &[SocketAddr]) {
        let mut list: Vec<SocketAddr> = Vec::new();
        for a in sent.iter().map(|a| plain(*a)) {
            if list.len() < MAX_ADDRESSES && self.nets.may_keep(a) && !list.contains(&a) {
                list.push(a);
            }
        }
        let before = {
            let mut sent = self.sent.lock().unwrap_or_else(|p| p.into_inner());
            sent.insert(id, list.clone())
        };
        if before.is_some_and(|b| list.iter().any(|a| !b.contains(a))) {
            let mut rounds = self.rounds();
            let ways = rounds.iter_mut().filter(|(by, _)| !by.is_automatic());
            ways.for_each(|(_, r)| r.moved(id));
            drop(rounds);
            self.back().insert(id);
            self.news.notify_one();
        }
        let mut new = false;
        let kept = self.update(id, |s| {
            // Tailscale is only off there now: its addresses stay the same, and are what is needed
            // when the two next meet away from home.
            // Its port may be a new one: a device has one for all its addresses.
            if !list.iter().any(|a| self.nets.in_tailscale_range(a.ip())) {
                let port = list.first().map(SocketAddr::port);
                let mut kept = s.shared.clone();
                kept.retain(|a| self.nets.in_tailscale_range(a.ip()));
                kept.iter_mut().for_each(|a| a.set_port(port.unwrap_or(a.port())));
                list.truncate(MAX_ADDRESSES - kept.len());
                list.extend(kept);
            }
            // The order changes with the way that device goes out by, not with where it is.
            new = list.iter().any(|a| !s.shared.contains(a));
            s.shared = list;
        });
        if kept && new {
            self.rounds().values_mut().for_each(|r| r.moved(id));
            if let Some((_, new)) = self.heard.lock().unwrap_or_else(|p| p.into_inner()).get_mut(&id) {
                *new = true;
                self.news.notify_one();
            }
        }
    }

    /// Notes that `id` was reached at `addr`, when that is an address on a network of its own.
    pub(crate) fn note_worked(&self, id: DeviceId, addr: SocketAddr) {
        // A link-local IPv6 address means nothing without its interface, which is not kept.
        let link_local = matches!(addr.ip(), IpAddr::V6(v6) if v6.is_unicast_link_local());
        if !link_local && self.nets.kind(addr.ip()) != NetKind::Public {
            self.update(id, |s| s.worked = Some(plain(addr)));
        }
    }

    /// Keeps `addr`, which the person here typed and `id` answered at.
    pub(crate) fn note_typed(&self, id: DeviceId, addr: SocketAddr) {
        let addr = plain(addr);
        self.update(id, |s| {
            s.typed.retain(|a| *a != addr);
            s.typed.insert(0, addr);
            s.typed.truncate(MAX_TYPED);
        });
    }

    /// Drops what is kept about devices not in `members`: a release from before addresses were
    /// kept may have removed some meanwhile.
    pub(crate) fn keep_only(&self, members: &[DeviceId]) {
        let ids: Vec<String> = members.iter().map(ToString::to_string).collect();
        let _ = self.store.lock().keep_device_addresses_of(&ids);
    }

    /// [`AddressBook::to_dial`] narrowed to the way a folder asks for. A typed address is dialed as
    /// typed, whoever's it is: only `id` is accepted there.
    fn to_dial_by(&self, id: DeviceId, by: &FindBy, internet: bool, metered: bool) -> Groups {
        if let FindBy::Address { .. } = by {
            let may = |a: &SocketAddr| {
                let kind = self.nets.kind(a.ip());
                !self.nets.is_nobodys(*a, self.listen)
                    && !(metered && kind == NetKind::Home)
                    && (kind != NetKind::Public || (internet && wasl_net::nets::may_leave_home(by)))
            };
            let typed = by.socket_addr(crate::DEFAULT_PORT).filter(may);
            return [Vec::new(), Vec::new(), typed.into_iter().collect()];
        }
        let mut groups = self.to_dial(id, internet, metered);
        for g in &mut groups {
            g.retain(|a| self.nets.takes(by, a.ip()));
        }
        groups
    }

    /// Where to look for `id` now, group by group: at home, then over Tailscale while it is up
    /// here, then at typed addresses, those beyond both networks only with `internet`. Within a
    /// group the address that last worked is first. On a `metered` network, which is not a home
    /// one, home addresses are left out: nothing there would answer, and asking costs data.
    fn to_dial(&self, id: DeviceId, internet: bool, metered: bool) -> Groups {
        let mut saved = self.load(id);
        let skip = |a: &SocketAddr| {
            self.nets.is_nobodys(*a, self.listen) || (metered && self.nets.kind(a.ip()) == NetKind::Home)
        };
        saved.shared.retain(|a| !skip(a));
        saved.typed.retain(|a| !skip(a));
        saved.worked = saved.worked.filter(|a| !skip(a));
        let (mut home, mut private, mut typed) = (Vec::new(), Vec::new(), Vec::new());
        let shared = |a: &SocketAddr| saved.shared.contains(a);
        let known = saved.worked.iter().chain(&saved.shared).copied();
        for a in known.filter(|a| shared(a) || !saved.typed.contains(a)) {
            let list = match self.nets.kind(a.ip()) {
                NetKind::Home => &mut home,
                NetKind::Private => &mut private,
                NetKind::Public => continue,
            };
            if !list.contains(&a) {
                list.push(a);
            }
        }
        for a in saved
            .typed
            .iter()
            .filter(|a| !home.contains(a) && !private.contains(a))
        {
            if internet || self.nets.kind(a.ip()) != NetKind::Public {
                typed.push(*a);
            }
        }
        typed.sort_by_key(|a| Some(*a) != saved.worked);
        [home, private, typed]
    }

    /// The member `id` sent its addresses: it is there now. False when it did so a moment ago, so
    /// that repeating it costs this device neither writes nor dials.
    pub(crate) fn hear(&self, id: DeviceId) -> bool {
        let mut heard = self.heard.lock().unwrap_or_else(|p| p.into_inner());
        if heard.get(&id).is_some_and(|(at, _)| at.elapsed() < HEAR_EVERY) {
            return false;
        }
        let now = Instant::now();
        let mut rounds = self.rounds();
        let mut back = false;
        for r in rounds.values_mut() {
            r.heard(id, now);
            // While it stays connected the same message comes every minute, and says nothing new.
            back |= r.came_back(id);
        }
        // What was new before stays new until it is looked at.
        let new = back || heard.get(&id).is_some_and(|(_, new)| *new);
        heard.insert(id, (now, new));
        if back {
            self.news.notify_one();
        }
        true
    }

    fn rounds(&self) -> MutexGuard<'_, HashMap<FindBy, Rounds>> {
        self.rounds.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// `id` sent something over a connection of its own.
    pub(crate) fn heard_from(&self, id: DeviceId) {
        let now = Instant::now();
        self.rounds().values_mut().for_each(|r| r.heard(id, now));
    }

    /// A link to `id` was made or lost, or the one it made here was lost: from now on it is looked for within a minute.
    pub(crate) fn linked(&self, id: DeviceId) {
        self.rounds().values_mut().for_each(|r| r.linked(id));
    }

    /// The connection to `id` was lost and there is no other: it is looked for now.
    pub(crate) fn lost(&self, id: DeviceId) {
        let now = Instant::now();
        self.rounds().values_mut().for_each(|r| r.lost(id, now));
        self.news.notify_one();
    }

    /// There is a connection to `id`.
    pub(crate) fn found(&self, id: DeviceId) {
        self.rounds().values_mut().for_each(|r| r.found(id));
    }

    /// Whether `id`, which just made a connection of its own from `from`, may be dialed there for that.
    /// It counts as one of its messages does. Beyond the home network the rules for the internet hold.
    pub(crate) fn may_dial_back(&self, id: DeviceId, from: SocketAddr) -> bool {
        if from.port() < 1024
            || self.nets.kind(from.ip()) == NetKind::Public
            || self.nets.is_nobodys(from, self.listen)
        {
            return false;
        }
        let mut all = self.rounds();
        all.entry(FindBy::Automatic)
            .or_default()
            .answer(id, Instant::now())
    }

    /// All that are not connected are dialed now, and the waits start over.
    pub(crate) fn start_over(&self) {
        self.rounds().values_mut().for_each(Rounds::restart);
        self.news.notify_one();
    }

    /// A person wants the devices now: all that are not connected are dialed at once.
    pub(crate) fn ask(&self) {
        let now = Instant::now();
        self.rounds().values_mut().for_each(|r| r.asked(now));
        self.news.notify_one();
    }

    /// `id` is linked beyond the home network: its home addresses are dialed now.
    pub(crate) fn look_nearer(&self, id: DeviceId) {
        self.dial_again(id);
    }

    /// Tells [`Nets`] where `members` may send from, so their packets are let in whatever else
    /// comes in.
    pub(crate) fn expect(&self, members: &[wasl_net::GroupDevice]) {
        // Locked to the end, so that nothing saved for them meanwhile is dropped again.
        let store = self.store.lock();
        let saved = members.iter().map(|m| {
            let row = store.device_addresses(&m.id.to_string());
            parse(row.ok().flatten())
        });
        self.nets.expect(saved.flat_map(Saved::ips));
    }

    /// Whether this device is on any network. Others than before start every wait over.
    pub(crate) fn on_a_network(&self) -> bool {
        let Some(now) = self.nets.joined() else {
            return true;
        };
        let on = !now.is_empty();
        let mut before = self.joined.lock().unwrap_or_else(|p| p.into_inner());
        if before.as_ref() != Some(&now) {
            // The first look finds no change.
            if before.replace(now).is_some() {
                self.moved.store(true, Ordering::Relaxed);
            }
            let now = Instant::now();
            self.rounds().values_mut().for_each(|r| r.other_networks(now));
        }
        on
    }

    /// Whether this device's networks changed since this was last asked.
    pub(crate) fn moved(&self) -> bool {
        self.moved.swap(false, Ordering::Relaxed)
    }

    /// When the next round for any of `ids`, each looked for one way, is due, a minute from now at
    /// the latest.
    pub(crate) fn next_round(&self, ids: &[(DeviceId, FindBy)]) -> Instant {
        let (now, rounds) = (Instant::now(), self.rounds());
        let next = ids
            .iter()
            .map(|(id, by)| rounds.get(by).and_then(|r| r.next(*id)).unwrap_or(now));
        next.min().map_or(now + LOOK_EVERY, |t| t.min(now + LOOK_EVERY))
    }

    /// Forgets the waits of the ways no folder asks for any more.
    pub(crate) fn keep_ways(&self, ways: &[(DeviceId, FindBy)]) {
        self.rounds()
            .retain(|by, _| by.is_automatic() || ways.iter().any(|(_, w)| w == by));
    }

    /// Where to dial `id`, looked for `by` one way, in the round that starts now, if it takes part:
    /// all it may be at when its wait is over, a few addresses when only its own message (`heard`)
    /// says to try.
    pub(crate) fn round(
        &self,
        id: DeviceId,
        by: &FindBy,
        heard: bool,
        internet: bool,
        metered: bool,
    ) -> Option<Groups> {
        let now = Instant::now();
        let full = {
            let mut all = self.rounds();
            let rounds = all.entry(by.clone()).or_default();
            let due = rounds.due(id, now);
            if due {
                rounds.started(id, now);
            } else if !heard || !all.entry(FindBy::Automatic).or_default().answer(id, now) {
                // One count for all ways: a member's messages cost no more for a folder's choice.
                return None;
            }
            due
        };
        let groups = self.to_dial_by(id, by, internet, metered);
        Some(if full { groups } else { few(groups) })
    }

    fn back(&self) -> MutexGuard<'_, HashSet<DeviceId>> {
        self.back.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The devices that sent an address again since the last call which they had left out: news for
    /// the ways folders chose only.
    pub(crate) fn take_back(&self) -> HashSet<DeviceId> {
        std::mem::take(&mut self.back())
    }

    /// `id` lost its usual connection but has another: the automatic way is tried now.
    pub(crate) fn lost_usual(&self, id: DeviceId) {
        self.dial_again(id);
    }

    /// The next automatic round for `id` is now.
    fn dial_again(&self, id: DeviceId) {
        if let Some(r) = self.rounds().get_mut(&FindBy::Automatic) {
            r.again(id);
        }
        self.news.notify_one();
    }

    /// The devices heard from since the last call.
    pub(crate) fn take_heard(&self) -> Vec<DeviceId> {
        let mut heard = self.heard.lock().unwrap_or_else(|p| p.into_inner());
        let new = heard.iter_mut().filter(|(_, (_, new))| *new);
        new.map(|(id, (_, new))| {
            *new = false;
            *id
        })
        .collect()
    }
}

fn parse(row: Option<String>) -> Saved {
    row.and_then(|r| serde_json::from_str(&r).ok())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use wasl_net::nets::Interface;
    use wasl_store::Store;

    fn a(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    fn book(tailscale: bool) -> AddressBook {
        let up = Interface {
            name: "Tailscale".into(),
            ip: "100.64.0.1".parse().unwrap(),
            up: tailscale,
            broadcast: None,
        };
        let nets = Nets::new(
            Arc::new(move || Ok(vec![up.clone()])),
            Arc::new(|_| Some("100.64.0.1".parse().unwrap())),
        );
        let store = SharedStore::new(Store::open_in_memory().unwrap());
        AddressBook::new(store, nets, None)
    }

    fn id() -> DeviceId {
        DeviceId::from_public_key(&[7; 32])
    }

    #[test]
    fn a_flood_of_forged_packets_does_not_shut_out_a_device_whose_address_was_just_saved() {
        let b = book(true);
        for i in 0..5_000u16 {
            let [x, y] = i.to_be_bytes();
            b.nets.kind_known(IpAddr::from([100, 70, x, y]));
        }
        b.take_shared(id(), &[a("100.64.0.9:1111")]);
        let device = a("100.64.0.9:1111").ip();
        b.nets.kind_known(device);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(Some(NetKind::Private), b.nets.kind_known(device));
    }

    #[tokio::test(start_paused = true)]
    async fn a_device_is_dialed_back_at_home_only_and_four_times_a_minute() {
        let b = book(true);
        for elsewhere in ["8.8.8.8:2222", "192.168.1.1:53", "192.168.1.1:1023"] {
            assert!(!b.may_dial_back(id(), a(elsewhere)), "{elsewhere}");
        }
        let times = |b: &AddressBook, from: &str| (0..20).filter(|_| b.may_dial_back(id(), a(from))).count();
        assert_eq!(4, times(&b, "192.168.1.2:1024"));
        assert_eq!(0, times(&b, "100.64.0.9:2222"), "one count for all");
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(4, times(&b, "100.64.0.9:2222"));
    }

    /// The minutes in which `id` is dialed while it stays connected to this device from its side: a
    /// request and its addresses each minute, `sent(minute)`.
    async fn dialed(b: &AddressBook, minutes: u32, sent: impl Fn(u32) -> SocketAddr) -> Vec<u32> {
        let mut out = Vec::new();
        for m in 0..minutes {
            b.heard_from(id());
            if b.hear(id()) {
                b.take_shared(id(), &[sent(m)]);
            }
            let heard = b.take_heard();
            if b.round(id(), &FindBy::Automatic, heard.contains(&id()), false, false)
                .is_some()
            {
                out.push(m);
            }
            // The round by the clock, if the message did not start one.
            tokio::time::sleep(Duration::from_secs(30)).await;
            if b.round(id(), &FindBy::Automatic, false, false, false).is_some() {
                out.push(m);
            }
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
        out
    }

    #[tokio::test(start_paused = true)]
    async fn a_chosen_way_is_tried_again_when_the_device_says_it_is_back_on_it() {
        let b = book(true);
        let (home, far) = (a("192.168.1.2:2222"), a("100.64.0.9:2222"));
        let by = FindBy::Tailscale;
        let tries = |b: &AddressBook| {
            let heard = b.take_back().contains(&id());
            b.round(id(), &by, heard, false, false)
        };
        b.take_shared(id(), &[home, far]);
        assert_eq!(Some([vec![], vec![far], vec![]]), tries(&b), "that way only");
        // Its Tailscale goes off, and the waits grow.
        b.take_shared(id(), &[home]);
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_secs(60)).await;
            let _ = tries(&b);
        }
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(None, tries(&b));
        // The same again says nothing; Tailscale back on does.
        b.take_shared(id(), &[home]);
        assert_eq!(None, tries(&b));
        b.take_shared(id(), &[home, far]);
        assert!(tries(&b).is_some());
        // Going on and off costs no more rounds than any other message (SECURITY.md S2-5).
        let mut more = 0;
        for _ in 0..20 {
            b.take_shared(id(), &[home]);
            b.take_shared(id(), &[home, far]);
            more += usize::from(tries(&b).is_some());
        }
        assert_eq!(4, more, "the one before was due by the clock");
        // The usual way's waits are as they were: nothing new was kept.
        assert_eq!(None, b.rounds().get(&FindBy::Automatic).unwrap().next(id()));
    }

    #[test]
    fn a_typed_address_is_dialed_as_far_as_the_folder_may_go() {
        let b = book(false);
        let typed = |s: &str, internet| {
            let by = FindBy::from(s.to_owned());
            b.to_dial_by(id(), &by, internet, false)[2].clone()
        };
        assert_eq!(vec![a("192.168.1.2:29275")], typed("192.168.1.2", false));
        assert!(typed("203.0.113.5:4242", false).is_empty());
        assert_eq!(vec![a("203.0.113.5:4242")], typed("203.0.113.5:4242", true));
        // Tailscale is off here: a carrier's network may use the same address.
        assert!(typed("100.64.0.9:4242", true).is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_device_that_only_reaches_this_one_is_dialed_less_and_less() {
        let b = book(false);
        let home = a("192.168.1.2:2222");
        assert_eq!(vec![0, 1, 3, 8, 23, 38], dialed(&b, 50, |_| home).await);
        // It was gone for a while: its first message starts over.
        tokio::time::sleep(Duration::from_secs(150)).await;
        assert_eq!(vec![0, 1, 3], dialed(&b, 6, |_| home).await);
        // It moves to another network.
        let moved = |m| if m < 1 { home } else { a("192.168.9.2:2222") };
        assert_eq!(vec![1, 2, 4], dialed(&b, 8, moved).await);
        // A link to it was made and lost.
        b.linked(id());
        assert_eq!(vec![0, 1, 3], dialed(&b, 6, |_| a("192.168.9.2:2222")).await);
    }

    /// Whether `id`'s message, coming now, has it dialed.
    fn message_dials(b: &AddressBook, sent: &[SocketAddr]) -> bool {
        // A request of another kind may come first.
        b.heard_from(id());
        assert!(b.hear(id()));
        b.take_shared(id(), sent);
        let heard = b.take_heard();
        b.round(id(), &FindBy::Automatic, heard.contains(&id()), false, false)
            .is_some()
    }

    #[tokio::test(start_paused = true)]
    async fn a_message_has_its_sender_dialed_when_it_is_back_or_has_new_addresses() {
        let b = book(false);
        let (one, two) = (a("192.168.1.2:2222"), a("10.0.0.2:2222"));
        let soon = || tokio::time::sleep(Duration::from_secs(10));
        assert!(message_dials(&b, &[one, two]));
        // Each a few seconds after a round, so never by the clock.
        soon().await;
        assert!(!message_dials(&b, &[one, two]), "nothing new");
        soon().await;
        assert!(!message_dials(&b, &[two, one]), "another order");
        soon().await;
        assert!(message_dials(&b, &[one, a("10.0.0.3:2222")]), "a new address");
        soon().await;
        b.linked(id());
        assert!(message_dials(&b, &[one, a("10.0.0.3:2222")]), "it restarted");
        soon().await;
        assert!(!message_dials(&b, &[one, a("10.0.0.3:2222")]));
    }

    /// The member goes on sending while a round is under way: what was new stays to be looked at.
    #[tokio::test(start_paused = true)]
    async fn a_later_message_does_not_hide_a_new_address() {
        let b = book(false);
        assert!(message_dials(&b, &[a("192.168.1.2:2222")]));
        for _ in 0..2 {
            tokio::time::sleep(Duration::from_secs(3)).await;
            assert!(b.hear(id()));
            b.take_shared(id(), &[a("10.0.0.3:2222")]);
        }
        assert_eq!(vec![id()], b.take_heard());
        assert!(b.take_heard().is_empty(), "once");
    }

    #[test]
    fn home_comes_first_then_tailscale_then_typed() {
        let b = book(true);
        b.take_shared(
            id(),
            &[a("100.64.0.9:1111"), a("192.168.1.2:2222"), a("10.0.0.2:2222")],
        );
        b.note_typed(id(), a("203.0.113.5:3333"));
        b.note_typed(id(), a("192.168.9.9:3333"));
        b.note_worked(id(), a("10.0.0.2:2222"));
        let home = vec![a("10.0.0.2:2222"), a("192.168.1.2:2222")];
        let private = vec![a("100.64.0.9:1111")];
        let (near, far) = (a("192.168.9.9:3333"), a("203.0.113.5:3333"));
        assert_eq!(
            [home.clone(), private.clone(), vec![near]],
            b.to_dial(id(), false, false)
        );
        // A public address the person typed is dialed on its own only when a pair may use the
        // internet.
        assert_eq!([home, private, vec![near, far]], b.to_dial(id(), true, false));
        // A typed address that is also the device's own takes its place there.
        b.note_typed(id(), a("192.168.1.2:2222"));
        let [home, _, typed] = b.to_dial(id(), false, false);
        assert!(home.contains(&a("192.168.1.2:2222")) && typed == vec![near]);
        // One that worked but was only typed stays with the typed ones, first.
        b.note_typed(id(), a("192.168.8.8:3333"));
        b.note_worked(id(), near);
        let [home, _, typed] = b.to_dial(id(), false, false);
        assert!(!home.contains(&near));
        assert_eq!(vec![near, a("192.168.8.8:3333")], typed);
    }

    #[test]
    fn a_link_local_address_that_worked_is_not_kept() {
        let b = book(false);
        // It means nothing without its interface, which is not kept.
        b.note_worked(id(), a("[fe80::2%3]:4000"));
        assert_eq!(None, b.load(id()).worked);
        b.note_worked(id(), a("[fd12::2]:4000"));
        assert_eq!(Some(a("[fd12::2]:4000")), b.load(id()).worked);
    }

    #[test]
    fn tailscale_addresses_wait_until_it_is_up_here() {
        let b = book(false);
        b.take_shared(id(), &[a("100.64.0.9:1111")]);
        b.note_worked(id(), a("100.64.0.9:1111"));
        assert!(b.to_dial(id(), true, false).concat().is_empty());
        // News from home without Tailscale keeps the address for later, and replaces the rest.
        b.take_shared(id(), &[a("192.168.1.2:1111")]);
        b.take_shared(id(), &[a("192.168.1.3:1111")]);
        let kept = vec![a("192.168.1.3:1111"), a("100.64.0.9:1111")];
        assert_eq!(kept, b.load(id()).shared);
        // The port it listens on now goes for the kept address too, and a long list leaves it room.
        let many: Vec<_> = (1..=8).map(|i| a(&format!("10.0.0.{i}:2222"))).collect();
        b.take_shared(id(), &many);
        let shared = b.load(id()).shared;
        assert_eq!(
            (MAX_ADDRESSES, Some(&a("100.64.0.9:2222"))),
            (shared.len(), shared.last())
        );
        // Sent and typed, on a network this device cannot tell for Tailscale's: still dialed as
        // typed when a pair may use the internet.
        b.note_typed(id(), a("100.64.0.9:2222"));
        assert_eq!(vec![a("100.64.0.9:2222")], b.to_dial(id(), true, false)[2]);
        assert!(b.to_dial(id(), false, false)[2].is_empty());
    }

    #[test]
    fn a_members_message_dials_a_few_of_each_kind() {
        let list = |port: u16, n: u8| -> Vec<SocketAddr> {
            (0..n).map(|i| SocketAddr::from(([10, 0, 0, i], port))).collect()
        };
        let sizes =
            |home, private, typed| few([list(1, home), list(2, private), list(3, typed)]).map(|g| g.len());
        assert_eq!([4, 0, 0], sizes(8, 0, 0));
        assert_eq!([2, 1, 1], sizes(8, 8, 4));
        assert_eq!([1, 3, 0], sizes(1, 7, 0));
        assert_eq!([1, 1, 1], sizes(1, 1, 1));
        assert_eq!([0, 0, 0], sizes(0, 0, 0));
    }

    #[tokio::test(start_paused = true)]
    async fn one_members_messages_cause_few_dials() {
        let b = book(true);
        let mut dialed = 0;
        // Eight new addresses every 2 seconds, for a minute.
        for m in 0..30u8 {
            let sent: Vec<SocketAddr> = (0..8).map(|i| SocketAddr::from(([10, 0, m, i], 4000))).collect();
            assert!(b.hear(id()));
            b.take_shared(id(), &sent);
            let heard = b.take_heard().contains(&id());
            if let Some(groups) = b.round(id(), &FindBy::Automatic, heard, false, false) {
                dialed += groups.iter().map(Vec::len).sum::<usize>();
            }
            tokio::time::advance(HEAR_EVERY).await;
        }
        // The one round this device makes anyway, and four of four addresses for the messages.
        assert_eq!(8 + 4 * MAX_ANSWER_TARGETS, dialed);
    }

    #[test]
    fn home_addresses_are_left_out_on_a_metered_network() {
        let b = book(true);
        b.take_shared(id(), &[a("192.168.1.2:4000"), a("100.64.0.2:4000")]);
        b.note_worked(id(), a("192.168.1.2:4000"));
        b.note_typed(id(), a("10.0.0.7:4000"));
        let tailscale = vec![a("100.64.0.2:4000")];
        assert_eq!([Vec::new(), tailscale, Vec::new()], b.to_dial(id(), true, true));
    }

    #[test]
    fn a_typed_home_address_is_left_out_on_a_metered_network() {
        let (b, by) = (book(true), FindBy::from("192.168.1.5:4242".to_owned()));
        let typed = vec![a("192.168.1.5:4242")];
        assert_eq!(
            [Vec::new(), Vec::new(), typed],
            b.to_dial_by(id(), &by, false, false)
        );
        assert!(b.to_dial_by(id(), &by, false, true).iter().all(Vec::is_empty));
    }

    #[test]
    fn a_members_messages_start_as_many_rounds_however_many_ways_folders_ask_for() {
        let b = book(true);
        let ways = [
            FindBy::Automatic,
            FindBy::HomeNetwork,
            FindBy::Tailscale,
            FindBy::from("192.168.1.5:4242".to_owned()),
        ];
        let round = |by: &FindBy| b.round(id(), by, true, false, false).is_some();
        assert!(ways.iter().all(round), "each way's own first round");
        let answered = (0..5).flat_map(|_| &ways).filter(|by| round(by)).count();
        assert_eq!(4, answered, "MAX_ANSWERS_PER_MINUTE for all ways together");
    }

    #[test]
    fn the_waits_of_a_way_are_forgotten_once_no_folder_asks_for_it() {
        let b = book(true);
        let dials = |by: &FindBy| b.round(id(), by, false, false, false).is_some();
        let ways = [FindBy::Automatic, FindBy::Tailscale];
        assert!(ways.iter().all(dials));
        b.keep_ways(&[(id(), FindBy::Tailscale)]);
        assert!(!ways.iter().any(dials), "asked for still: both wait");
        b.keep_ways(&[]);
        assert!(!dials(&FindBy::Automatic), "always wanted");
        assert!(dials(&FindBy::Tailscale), "a new choice starts at once");
    }

    #[test]
    fn a_member_that_repeats_itself_is_heard_once() {
        let b = book(true);
        assert!(b.hear(id()));
        assert!(!b.hear(id()));
        assert_eq!(vec![id()], b.take_heard());
        assert!(b.take_heard().is_empty());
        assert!(!b.hear(id()), "still too soon");
        assert!(b.take_heard().is_empty());
    }

    #[test]
    fn a_long_list_is_cut_and_mapped_addresses_are_ipv4() {
        let b = book(true);
        let many: Vec<_> = (1..=20)
            .map(|i| a(&format!("[::ffff:10.0.0.{i}]:2222")))
            .collect();
        b.take_shared(id(), &many);
        let kept = b.load(id()).shared;
        assert_eq!((MAX_ADDRESSES, a("10.0.0.1:2222")), (kept.len(), kept[0]));
        for i in 0..9 {
            b.note_typed(id(), a(&format!("10.0.1.{i}:2222")));
        }
        assert_eq!(MAX_TYPED, b.load(id()).typed.len());
        assert_eq!(a("10.0.1.8:2222"), b.load(id()).typed[0]);
    }

    #[test]
    fn devices_out_of_the_group_are_dropped() {
        let (b, other) = (book(true), DeviceId::from_public_key(&[8; 32]));
        b.note_typed(id(), a("10.0.0.1:2222"));
        b.note_typed(other, a("10.0.0.2:2222"));
        b.keep_only(&[other]);
        assert_eq!(Saved::default(), b.load(id()));
        assert_eq!(1, b.load(other).typed.len());
    }
}
