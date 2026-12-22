//! Where this device's other devices are (docs/DEVICE_SYNC.md §7).
//!
//! Discovery does not cross Tailscale, or a home network that blocks multicast. So each device
//! tells the members it is connected to its own addresses, and keeps theirs in its store: the ones
//! the member sent, the one that last worked and the ones its person typed. They are dialed at
//! start, every minute, and at once when a member that is not connected from here sends its own.
//!
//! What a member sends is kept for that member alone, under the ID its key proved, and only home
//! and Tailscale addresses are kept. Dialing one trusts nobody new: the device that answers must
//! hold that member's key, checked before this device shows its own certificate.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use wasl_net::proto::MAX_ADDRESSES;
use wasl_net::{DeviceId, NetKind, Nets};
use wasl_store::SharedStore;

/// Typed addresses kept for one device, the newest first.
const MAX_TYPED: usize = 4;
/// A member that sends its addresses again sooner than this is answered but not listened to.
const HEAR_EVERY: Duration = Duration::from_secs(2);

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

/// The saved addresses of every device, and this device's own.
pub(crate) struct AddressBook {
    store: SharedStore,
    nets: Nets,
    /// Where the endpoint listens: the real port, also after a fall back to a free one.
    listen: Option<SocketAddr>,
    /// When each member last sent its addresses, and whether a dial was asked for since.
    heard: Mutex<HashMap<DeviceId, (Instant, bool)>>,
    /// Told when `heard` grows.
    pub(crate) news: Notify,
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

    /// Changes what is kept about `id`. The caller holds the group locked and saw `id` in it, so a
    /// removal cannot slip in between and leave the addresses behind.
    fn update(&self, id: DeviceId, change: impl FnOnce(&mut Saved)) {
        let id = id.to_string();
        let store = self.store.lock();
        let before = parse(store.device_addresses(&id).ok().flatten());
        let mut after = before.clone();
        change(&mut after);
        if after != before
            && let Ok(row) = serde_json::to_string(&after)
        {
            // A store that cannot keep them costs a later reconnect, never the link itself.
            let _ = store.set_device_addresses(&id, &row);
        }
    }

    /// Keeps the addresses `id` sent for itself, in place of those it sent before.
    pub(crate) fn take_shared(&self, id: DeviceId, sent: &[SocketAddr]) {
        let mut list: Vec<SocketAddr> = Vec::new();
        for a in sent.iter().map(|a| plain(*a)) {
            if list.len() < MAX_ADDRESSES && self.nets.may_keep(a) && !list.contains(&a) {
                list.push(a);
            }
        }
        self.update(id, |s| {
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
            s.shared = list;
        });
    }

    /// Notes that `id` was reached at `addr`, when that is an address on a network of its own.
    pub(crate) fn note_worked(&self, id: DeviceId, addr: SocketAddr) {
        if self.nets.kind(addr.ip()) != NetKind::Public {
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

    /// Where to look for `id` now, group by group: at home, then over Tailscale while it is up
    /// here, then at typed addresses, those beyond both networks only with `internet`. Within a
    /// group the address that last worked is first.
    pub(crate) fn to_dial(&self, id: DeviceId, internet: bool) -> [Vec<SocketAddr>; 3] {
        let saved = self.load(id);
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
        heard.insert(id, (Instant::now(), true));
        self.news.notify_one();
        true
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
            b.to_dial(id(), false)
        );
        // A public address the person typed is dialed on its own only when a pair may use the
        // internet.
        assert_eq!([home, private, vec![near, far]], b.to_dial(id(), true));
        // A typed address that is also the device's own takes its place there.
        b.note_typed(id(), a("192.168.1.2:2222"));
        let [home, _, typed] = b.to_dial(id(), false);
        assert!(home.contains(&a("192.168.1.2:2222")) && typed == vec![near]);
        // One that worked but was only typed stays with the typed ones, first.
        b.note_typed(id(), a("192.168.8.8:3333"));
        b.note_worked(id(), near);
        let [home, _, typed] = b.to_dial(id(), false);
        assert!(!home.contains(&near));
        assert_eq!(vec![near, a("192.168.8.8:3333")], typed);
    }

    #[test]
    fn tailscale_addresses_wait_until_it_is_up_here() {
        let b = book(false);
        b.take_shared(id(), &[a("100.64.0.9:1111")]);
        b.note_worked(id(), a("100.64.0.9:1111"));
        assert!(b.to_dial(id(), true).concat().is_empty());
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
        assert_eq!(vec![a("100.64.0.9:2222")], b.to_dial(id(), true)[2]);
        assert!(b.to_dial(id(), false)[2].is_empty());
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
