//! Device sync in the daemon (docs/DEVICE_SYNC.md §2–7): this computer's device key, its group,
//! the QUIC endpoint other devices reach it on, LAN discovery, and running pairs whose route
//! includes devices.
//!
//! The key's seed lives where the caller's [`KeyStore`] keeps it (the OS keychain on a computer). The group's operations live
//! in `group.json` in the data folder (they are signed, so the file needs no secrecy; it is
//! checked again on every load). Peers are found by mDNS and connected to with the group as the
//! only trust: a device outside the group cannot complete a handshake, either way.
//!
//! Members keep each other's group up to date (security review 2026-10): on every new connection,
//! at every run, every [`GROUP_EVERY`] and as soon as a member says its group changed, a device
//! asks each connected member for the operations it lacks and takes in those that count. A
//! removal therefore reaches every member that is connected to one that knows it, and the removed
//! device is cut off there at once (the endpoint's trust and the gate read the group live); an
//! addition spreads the same way, so a device paired through one member is trusted by the others.
//! Devices that are never online together meet through their group files in Drive's app-data
//! folder instead ([`crate::board`], docs/SECURITY.md S2-1), taken in the same way. Each signer's
//! new operations are taken in at a bounded rate, whichever way they come ([`SignerThrottle`]).
//!
//! Introductions (docs/INTRODUCTIONS.md, 2026-10): this device keeps a note on each member,
//! known or new. Members present when the notes are first made (an upgrade) are known, and so are
//! this device, a device it adds by pairing and the device it joins through; any other member that
//! arrives through the group is new, and gets no folder from this device until its person keeps
//! it ([`Devices::keep_device`]). Each exchange with a member also asks it for the folders it
//! offers this device, kept in the store under that member's authenticated ID.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use crate::dial_log::DialLog;
use crate::discovery::{Finder, LanSlot, follow_discovery};
use futures_util::StreamExt;
use futures_util::stream::{self, FuturesUnordered};
use tokio::sync::mpsc;
use wasl_chunk::{ChunkList, Hash};
use wasl_core::conditions::{Blocker, DeviceState, blocker};
use wasl_core::{ErrorKind, FindBy, PlanSummary, RunStatus};
use wasl_engine::{
    CONDITIONS_MESSAGE, Clock, DeletionReview, DeviceService, DeviceSync, Discovery, EngineError, Phase,
    Preview, PreviewWatch, RunOutcome, Standing, SystemClock, Trigger,
};
use wasl_engine::{FileAction, FileList};
use wasl_fs::LocalFs;
use wasl_net::compress;
use wasl_net::discover::Token;
use wasl_net::group::{Screened, SignerThrottle};
use wasl_net::{
    Admit, DeviceId, DeviceKey, Endpoint, GroupOp, GroupOps, IndexPage, KeyStore, NetKind, Nets, OpId,
    PairReply, PairRound, PeerError, PeerLink, PeerResult, PeerService, QuicError, QuicLink, ShareId, Trust,
};
use wasl_proto::words::Values;
use wasl_proto::{
    DeviceFacts, DeviceKind, DeviceNeedsUpdate, DeviceStatus, DeviceWasReset, FolderPeer, FolderStatus, Lang,
    OtherWay, ResetSide, UpdateSide, device_status,
    devices::{UNNAMED_DEVICE, fit_name},
};
use wasl_proto::{Note, RetryPolicy};
use wasl_store::{
    Answer, EventLevel, LogValue, NewOffer, OfferState, Pair, RunEvent, RunStats, SharedStore, StopAt,
};

use crate::addresses::AddressBook;
use crate::status::{DeviceInfo, DevicePort, LinkPath, OfferInfo, OfferStatus, PairSharing};

mod news;

/// An offer this device no longer has from that device: withdrawn, or the device left the group.
pub const NO_LONGER_OFFERED: &str =
    "That device no longer offers this folder. Ask on that device to share it with this one again.";
/// A device this device's group no longer has (removed elsewhere, or never added).
pub const NOT_IN_GROUP: &str =
    "That device isn't one of your devices any more. Add it again under Devices to sync with it.";

/// Most addresses of one name that are dialed. A computer has a few; whoever answers for the name
/// could give thousands.
const MAX_OF_A_NAME: usize = 8;

/// Which of two failures at addresses of one name, each with its place in the list, a person is
/// told: that a device is there but too old, or this one is, then that one was reset or removed, else
/// the later address's.
fn telling(a: (usize, ConnectError), b: (usize, ConnectError)) -> (usize, ConnectError) {
    let weight = |(at, e): &(usize, ConnectError)| {
        let said = match e {
            ConnectError::NeedsUpdate(_) => 2,
            ConnectError::WasReset(_) => 1,
            ConnectError::Removed(_) => 1,
            ConnectError::Failed(_) => 0,
        };
        (said, *at)
    };
    if weight(&b) > weight(&a) { b } else { a }
}

/// `dial` for each of `addrs`, each begun a moment after the one before without waiting for it: an
/// address that leads nowhere stays silent for half a minute.
pub(crate) fn one_after_another<T, F: Future<Output = T>, D: Fn(SocketAddr) -> F>(
    addrs: &[SocketAddr],
    dial: D,
) -> FuturesUnordered<impl Future<Output = T> + use<T, F, D>> {
    let dial = |(addr, i): (&SocketAddr, u32)| {
        let begun = dial(*addr);
        async move {
            tokio::time::sleep(REDIAL_STAGGER * i).await;
            begun.await
        }
    };
    addrs.iter().zip(0u32..).map(dial).collect()
}

/// Why [`Devices::connect`] didn't connect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectError {
    /// The device speaks no protocol version this one does: one of the two needs an update
    /// (wasl#34). Typed, so the apps word it and name the device; its words are English until
    /// they ask for their language.
    NeedsUpdate(Box<DeviceNeedsUpdate>),
    /// The key was refused, and the address or the key says why: one of the two devices was reset
    /// since they were paired. It only names the refusal; nothing is trusted or removed by it.
    WasReset(Box<DeviceWasReset>),
    /// The device answered, and its group removed this one. In the engine's English.
    Removed(String),
    /// Anything else, in the engine's English.
    Failed(String),
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConnectError::NeedsUpdate(n) => f.write_str(&n.words.text),
            ConnectError::WasReset(r) => f.write_str(&r.words.text),
            ConnectError::Removed(m) | ConnectError::Failed(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for ConnectError {}

impl From<String> for ConnectError {
    fn from(m: String) -> Self {
        ConnectError::Failed(m)
    }
}

/// A pair with no device share: nothing to sync, and nothing to preview.
pub const NOT_SHARED: &str = "This pair isn't shared with any device yet.";
/// A run that found no device to sync with: none connected that has this folder (#148).
pub const NO_PEER: &str = wasl_proto::NO_PEER;

/// Most names of a clash that a run's report lists one by one.
const MAX_CLASH_EVENTS: usize = 100;

/// Whether a run that says `message` found no device to sync with.
fn found_nobody(message: &str) -> bool {
    [
        NO_PEER,
        wasl_proto::DEVICE_REMOVED,
        wasl_proto::DEVICE_REMOVED_ADD,
    ]
    .contains(&message)
}

/// The UDP port a device listens on unless its person chose another: the same after every start,
/// so an address another device saved, or a firewall rule, keeps working. Below the ports systems
/// hand out on their own.
pub const DEFAULT_PORT: u16 = 29275;
/// The store setting with the port the person chose.
const PORT_SETTING: &str = "device_port";
/// How long a start waits for a port in use: the endpoint this app just closed still holds it for
/// a moment.
const PORT_WAIT: Duration = Duration::from_secs(1);
/// The ports a person can choose start here; those below belong to the system's services.
pub const MIN_PORT: u16 = 1024;

/// How often connected members compare groups even when nobody says theirs changed.
pub const GROUP_EVERY: Duration = Duration::from_secs(60);
/// How long a device found on the LAN gets to complete the handshake.
pub const DISCOVERY_DIAL_TIMEOUT: Duration = Duration::from_secs(3);
/// Devices found on the LAN dialed at once.
pub const DISCOVERY_DIALS: usize = 4;
/// How long a saved address is tried before the next one of its kind is tried beside it.
const REDIAL_STAGGER: Duration = Duration::from_millis(250);
/// How long the first exchange over a connection made to a saved address may take.
const FIRST_EXCHANGE: Duration = Duration::from_secs(10);
/// How long the answer to "may a pair use the internet" is reused: strangers' packets ask it.
const INTERNET_FRESH: Duration = Duration::from_secs(1);
/// How long a yes to it still counts while the store is busy.
const INTERNET_STALE: Duration = Duration::from_secs(10);
/// How often this device looks whether a pair may use the internet, to close what is open to it.
pub(crate) const INTERNET_EVERY: Duration = Duration::from_secs(5);
/// A device that finds this much time gone between two looks [`INTERNET_EVERY`] apart was asleep.
const SLEPT: Duration = Duration::from_secs(15);
/// After a sleep this long the devices that are away are looked for as after a start. Not after a
/// shorter one: a phone in a pocket sleeps a little all day.
const SLEPT_LONG: Duration = Duration::from_secs(300);
/// The least time between two rounds of dialing saved addresses.
const REDIAL_GAP: Duration = Duration::from_secs(1);
/// How long a connection to a device that has just been reached again gets to show that it still
/// works.
const OLD_LINK_ANSWERS: Duration = Duration::from_secs(2);
/// Most offers waiting for an answer from one device, and in all (docs/INTRODUCTIONS.md §4).
pub const MAX_OFFERS_PER_DEVICE: usize = 64;
pub const MAX_OFFERS_KEPT: usize = 256;

/// Is told when what the screens show about devices changed on its own (an arrival, an offer).
pub type OnChange = Arc<dyn Fn() + Send + Sync>;

/// The setting with the name the person gave this device.
pub const NAME_SETTING: &str = "device_name";

/// The setting with the name a member last said it has, since the group's name for it is the one
/// it was added under.
fn peer_name_setting(id: &DeviceId) -> String {
    format!("peer_name:{id}")
}

/// This device's name: the one its person chose, else `default`.
fn own_name(store: &SharedStore, default: &str) -> String {
    let chosen = store.lock().setting(NAME_SETTING).ok().flatten();
    chosen
        .and_then(|n| fit_name(&n))
        .or_else(|| fit_name(default))
        .unwrap_or_else(|| UNNAMED_DEVICE.into())
}

/// Writes something about `id` to the store, unless the group has removed it: its rows are cleared
/// once, at the removal, and an answer that was on its way must not bring one back. `g` is the
/// group, locked by the caller, so a removal comes before this or after it, never in between.
fn keep_about<T>(
    g: &GroupOps,
    store: &SharedStore,
    id: DeviceId,
    write: impl FnOnce(&mut wasl_store::Store) -> T,
) -> Option<T> {
    g.state().device(&id)?;
    Some(write(&mut store.lock()))
}

/// Keeps the name `peer` says it has. True if it is news.
fn note_peer_name(g: &GroupOps, store: &SharedStore, peer: DeviceId, said: &str) -> bool {
    keep_about(g, store, peer, |s| put_peer_name(s, peer, said)).unwrap_or(false)
}

fn put_peer_name(s: &wasl_store::Store, peer: DeviceId, said: &str) -> bool {
    let Some(name) = fit_name(said) else { return false };
    let key = peer_name_setting(&peer);
    if s.setting(&key).ok().flatten().as_deref() == Some(name.as_str()) {
        return false;
    }
    s.set_setting(&key, &name).is_ok()
}

/// Bidi controls: they could make a name read as another (security review 2026-10).
fn is_bidi(c: char) -> bool {
    matches!(c, '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// A device name as shown and kept: see [`fit_name`].
pub fn clean_name(n: &str) -> Option<String> {
    fit_name(n)
}

/// An offered folder's name as shown and kept: cleaned like a device name, at most 128 bytes.
fn clean_offer_name(n: &str) -> Option<String> {
    let n: String = n.chars().filter(|c| !c.is_control() && !is_bidi(*c)).collect();
    let n = wasl_net::peer::offer_name(&n);
    (!n.trim().is_empty()).then_some(n)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// Opens a pair's local folder.
pub type OpenFolder = Arc<dyn Fn(&Pair) -> wasl_engine::Result<Arc<dyn LocalFs>> + Send + Sync>;

/// How long a device run waits for a Drive run of the same pair before it reports "already
/// syncing".
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(120);
/// How long a run waits for a connection the way that was chosen in the middle of it.
const NEW_WAY_WAIT: Duration = Duration::from_secs(10);
/// How often a preview starts over because a connection broke, before it says so.
const PREVIEW_CUTS: u32 = 3;

/// How long a "Sync now" counts for the runs that finish what it asked for (its device connects a
/// moment later, a connection breaks, there was more than one run reads): the folder's conditions
/// don't hold those either. Counted from the press, and again from each such run that got further.
const ASKED_FOR: Duration = Duration::from_secs(300);

/// How long what the platform said about this device stands for the requests of other devices: they ask
/// for each part of a file.
const STATE_STANDS: Duration = Duration::from_secs(1);

/// Whether a folder's conditions hold it now: for this device's own runs, and for what the other devices
/// fetch from it.
struct Conditions {
    store: SharedStore,
    /// What the platform knows about this device now ([`Devices::set_device_state`]).
    state: Mutex<Option<StateNow>>,
    last: Mutex<Option<(tokio::time::Instant, DeviceState)>>,
    /// Folders whose person pressed "Sync now", and when that last got further: the other devices fetch
    /// what it brought, for [`ASKED_FOR`] after that.
    by_hand: Mutex<HashMap<String, tokio::time::Instant>>,
    /// Who was refused a folder, and hasn't been told yet that it can have it.
    refused: Mutex<HashSet<(String, DeviceId)>>,
}

impl Conditions {
    fn new(store: SharedStore) -> Self {
        Self {
            store,
            state: Mutex::default(),
            last: Mutex::default(),
            by_hand: Mutex::default(),
            refused: Mutex::default(),
        }
    }

    /// Where this device stands; None when nothing says so, as on a desktop.
    fn now(&self) -> Option<DeviceState> {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner()).clone()?;
        let now = state();
        let mut last = self.last.lock().unwrap_or_else(|p| p.into_inner());
        *last = Some((tokio::time::Instant::now(), now.clone()));
        Some(now)
    }

    /// [`Conditions::now`], or what it was a moment ago.
    fn lately(&self) -> Option<DeviceState> {
        let last = self.last.lock().unwrap_or_else(|p| p.into_inner()).clone();
        match last.filter(|(at, _)| at.elapsed() < STATE_STANDS) {
            Some((_, state)) => Some(state),
            None => self.now(),
        }
    }

    fn note_by_hand(&self, pair_id: &str, on: bool) {
        let mut by_hand = self.by_hand.lock().unwrap_or_else(|p| p.into_inner());
        match on {
            true => by_hand.insert(pair_id.to_owned(), tokio::time::Instant::now()),
            false => by_hand.remove(pair_id),
        };
    }

    /// `peer` heard that it can have the folder: refused again, it is told again.
    fn told(&self, pair_id: &str, peer: DeviceId) {
        let mut refused = self.refused.lock().unwrap_or_else(|p| p.into_inner());
        refused.remove(&(pair_id.to_owned(), peer));
    }

    /// Whether the other devices get nothing of `pair` now.
    fn keeps(&self, pair: &Pair) -> bool {
        let by_hand = {
            let by_hand = self.by_hand.lock().unwrap_or_else(|p| p.into_inner());
            by_hand.get(&pair.id).is_some_and(|at| at.elapsed() < ASKED_FOR)
        };
        !by_hand
            && self.lately().is_some_and(|now| {
                let why = held_by(pair, &now);
                // Android doesn't always tell an app in the background which Wi-Fi it is on. The folder's
                // own runs wait then; the others would be kept out for as long as nobody opens the app.
                let unknown = now.ssid.as_deref().is_none_or(|s| s.trim().is_empty());
                why.is_some_and(|w| !(unknown && w == Blocker::WifiNotAllowed))
            })
    }
}

/// The condition of `pair` that isn't met. Only having no internet connection holds nothing here: the
/// devices may be on this network, and one that can't be reached is waited for anyway.
fn held_by(pair: &Pair, now: &DeviceState) -> Option<Blocker> {
    let state = DeviceState {
        online: true,
        ..now.clone()
    };
    blocker(&pair.conditions, &state, false)
}

impl wasl_engine::Holding for Conditions {
    /// One that is refused is told once it can have the folder, also after a restart
    /// ([`Devices::tell_news`]).
    fn holds(&self, pair: &Pair, peer: DeviceId) -> bool {
        let refused = || self.refused.lock().unwrap_or_else(|p| p.into_inner());
        let who = (pair.id.clone(), peer);
        if !self.keeps(pair) {
            refused().remove(&who);
            return false;
        }
        if refused().insert(who) {
            let _ = self.store.lock().note_news_for(&pair.id, &peer.to_string());
        }
        true
    }

    /// What was begun by hand goes on for as long as it takes.
    fn sent(&self, pair_id: &str) {
        let mut by_hand = self.by_hand.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(at) = by_hand.get_mut(pair_id).filter(|at| at.elapsed() < ASKED_FOR) {
            *at = tokio::time::Instant::now();
        }
    }
}

/// A pair's place in `Devices::running`, freed when dropped.
struct RunningPlace<'a> {
    running: &'a Mutex<HashSet<String>>,
    asked: &'a Mutex<HashMap<String, tokio::time::Instant>>,
    /// Whether what the person asked for isn't done when this ends. A run that is stopped is.
    unfinished: bool,
    id: &'a str,
}

impl Drop for RunningPlace<'_> {
    fn drop(&mut self) {
        self.running
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(self.id);
        if !self.unfinished {
            self.asked
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(self.id);
        }
    }
}

/// How device sync runs in this daemon.
#[derive(Debug, Clone)]
pub struct DeviceConfig {
    /// Where the endpoint listens; port 0 picks a free one. A port the person chose
    /// ([`Devices::set_port`]) goes before this one, and a port in use falls back to a free one.
    pub listen: SocketAddr,
    /// Announce and look for devices on the LAN (off in tests).
    pub discover: bool,
    /// The networks this device is on.
    pub nets: Nets,
    /// What this device is; it tells the others of its group.
    pub kind: DeviceKind,
}

impl Default for DeviceConfig {
    fn default() -> Self {
        Self {
            // every address: the apps' default. Tests set `listen`.
            listen: wasl_net::every_address(DEFAULT_PORT),
            discover: true,
            nets: Nets::system(),
            kind: DeviceKind::Desktop,
        }
    }
}

/// How this start chose its port.
#[derive(Debug, Clone, Copy)]
struct StartPort {
    configured: u16,
    tried: u16,
    taken: bool,
}

/// Opens the endpoint at `listen`, or at a free port when that one stays in use. Returns whether
/// it was in use.
fn bind(
    listen: SocketAddr,
    key: &DeviceKey,
    trust: &Trust,
    removed: &Trust,
    admit: &Admit,
) -> Result<(Endpoint, bool), QuicError> {
    let start = std::time::Instant::now();
    loop {
        match Endpoint::bind_admitting(listen, key, trust.clone(), removed.clone(), Some(admit.clone())) {
            // Windows answers "access denied" for a port another program holds alone or the
            // system set aside.
            Err(QuicError::Bind(e))
                if listen.port() != 0
                    && matches!(
                        e.kind(),
                        std::io::ErrorKind::AddrInUse | std::io::ErrorKind::PermissionDenied
                    ) =>
            {
                if e.kind() == std::io::ErrorKind::AddrInUse && start.elapsed() < PORT_WAIT {
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                }
                let any = SocketAddr::new(listen.ip(), 0);
                let (trust, removed) = (trust.clone(), removed.clone());
                return Endpoint::bind_admitting(any, key, trust, removed, Some(admit.clone()))
                    .map(|e| (e, true));
            }
            other => return other.map(|e| (e, false)),
        }
    }
}

/// Whom the endpoint listens to: the home network and this device's Tailscale network, and anyone
/// only while a pair may use the internet (a paused one is still served, so it counts).
///
/// Asked for each packet with the endpoint locked, so it never waits for the store: whoever holds
/// the store may be waiting for the endpoint. A packet dropped meanwhile is sent again.
fn admitting(store: &SharedStore, nets: &Nets) -> Admit {
    let (store, nets) = (store.clone(), nets.clone());
    let internet: Mutex<Option<(std::time::Instant, bool)>> = Mutex::new(None);
    Arc::new(move |from: SocketAddr| {
        // Not known yet counts as beyond both networks; QUIC sends a first packet again.
        if matches!(nets.kind_known(from.ip()), Some(NetKind::Home | NetKind::Private)) {
            return true;
        }
        let mut known = internet.lock().unwrap_or_else(|p| p.into_inner());
        let last = known.map(|(at, answer)| (at.elapsed(), answer));
        if let Some((_, answer)) = last.filter(|(age, _)| *age < INTERNET_FRESH) {
            return answer;
        }
        let Some(store) = store.try_lock() else {
            return last.is_some_and(|(age, answer)| answer && age < INTERNET_STALE);
        };
        let answer = crate::reach::uses_internet(&store, true);
        *known = Some((std::time::Instant::now(), answer));
        answer
    })
}

/// This device's addresses on the networks `by` asks for, when it listens at `bound`.
fn own_addrs_by(nets: &Nets, bound: SocketAddr, by: &FindBy, max: usize) -> Vec<SocketAddr> {
    let mut addrs = if bound.ip().is_unspecified() {
        // Room for all of both networks before the choice.
        nets.own_addrs(bound, if by.is_automatic() { max } else { 2 * max })
    } else {
        vec![bound]
    };
    addrs.retain(|a| nets.takes(by, a.ip()));
    addrs.truncate(max);
    addrs
}

/// The port the person chose, if any.
fn chosen_port(store: &SharedStore) -> Option<u16> {
    let saved = store.lock().setting(PORT_SETTING).ok().flatten()?;
    saved.parse().ok().filter(|p| *p >= MIN_PORT)
}

/// How long a folder waits before it runs again for what a run left, in seconds.
const RETRY_PAUSES: [u64; 6] = [15, 30, 60, 120, 240, 480];

/// How long a folder waits for its next run of its own, after `tries` that brought nothing; None
/// once only its interval is left. A file a program has open is asked for on and on: closing it
/// tells nobody.
fn own_pause(tries: usize, open_here: bool) -> Option<Duration> {
    let last = RETRY_PAUSES.last().filter(|_| open_here);
    RETRY_PAUSES.get(tries).or(last).map(|s| Duration::from_secs(*s))
}

struct Retry {
    /// Runs in a row that left something and brought nothing.
    tries: usize,
    at: tokio::time::Instant,
}

/// A file's line in English, for an app that doesn't know its action. It names no file: an app that shares its
/// log without file names leaves out `key` and `moved_from`, and shows this.
fn file_message(action: FileAction) -> &'static str {
    match action {
        FileAction::Moved => "Moved",
        FileAction::Added => "Added",
        FileAction::Changed => "Changed",
        FileAction::Removed => "Removed",
    }
}

/// What the rounds of a run did, and what is still to do when one ends.
#[derive(Default)]
struct Rest {
    /// What changed here, what was taken, and the counts of both for the history: of every round.
    changed: usize,
    taken: usize,
    summary: PlanSummary,
    /// For the history, of every round ([`RunStats::renamed`], [`RunStats::folders`] and
    /// [`RunStats::changed_here`]).
    renamed: usize,
    folders: usize,
    changed_here: usize,
    /// The files behind those counts.
    files: FileList,
    /// Files another device only moved. `summary` has each as one received and one deleted, which is what
    /// happened in the folder; the history has it as one file that moved.
    moved_there: usize,
    /// The devices it synced with, and those it couldn't, with why: until a later round can.
    synced_with: HashSet<DeviceId>,
    failed: BTreeMap<DeviceId, (ErrorKind, String)>,
    /// A device gave what it has of the folder, in any round. One that waits there, for its conditions
    /// or its preview, gives nothing: a run with those alone is no sync.
    given: bool,
    /// The files a program here has open that each device has another version of.
    open_here: BTreeMap<DeviceId, Vec<String>>,
    /// What the last round left for a later run ([`RunStats::waiting`]): the keys, and the devices that
    /// have more than one pull reads.
    left: (HashSet<String>, usize),
    /// Something was brought here, in any round.
    moved: bool,
    /// The last round left a file that a program here has open.
    held: bool,
    /// The last round left something that a later run may take, or read.
    waits: bool,
    /// A device has more than its last pull read.
    more: bool,
    /// The last round left something a device has: it couldn't be fetched, or the run was stopped.
    lacks: bool,
    /// The names the last round left out until a person renames one of them.
    clashes: Vec<String>,
    /// The files kept twice because two devices changed them, of every round.
    kept_both: Vec<String>,
    /// Those are all the last round left: every other file is as the devices have it.
    only_clashes: bool,
}

impl Rest {
    /// Adds what a pull from `device` did.
    fn count(&mut self, r: &wasl_engine::PullReport, device: &str) {
        self.files.absorb(&r.sent_back, None);
        self.files.absorb(&r.files, Some(device));
        self.taken += r.taken + r.conflicts;
        self.summary.downloads += r.received as u32;
        self.summary.download_bytes += r.bytes_fetched;
        self.summary.delete_local += r.deleted as u32;
        self.summary.conflicts += r.conflicts as u32;
        self.renamed += r.renamed;
        self.moved_there += r.moved;
        self.folders += r.folders;
        self.changed_here += r.restored;
        self.kept_both.extend(r.kept_both.iter().cloned());
        self.left.0.extend(r.later.iter().cloned());
        self.left.1 += usize::from(r.truncated);
    }

    fn waiting(&self) -> usize {
        self.left.0.len() + self.left.1
    }
}

/// This device in its group.
pub struct Devices {
    /// This value, for the tasks that watch links (they must not keep the devices alive).
    me: Weak<Devices>,
    key: DeviceKey,
    /// The name the system gives this device, used until its person chooses one.
    default_name: String,
    /// The runtime this opened on: a rename comes from threads outside it.
    rt: tokio::runtime::Handle,
    pairing: PairingHost,
    group: Arc<Mutex<GroupOps>>,
    group_path: PathBuf,
    /// How fast each signer's operations are taken in (S2-2).
    throttle: Mutex<SignerThrottle>,
    /// Shared with dials that go on by themselves ([`Devices::go_on_nearer`]).
    endpoint: Arc<Endpoint>,
    nets: Nets,
    /// Where the other devices are.
    addresses: Arc<AddressBook>,
    kind: DeviceKind,
    /// The port asked for in [`DeviceConfig::listen`], the one this start tried, and whether that
    /// one was in use.
    port: StartPort,
    links: Mutex<HashMap<DeviceId, QuicLink>>,
    /// How each link was made (kept with the link it describes).
    paths: Mutex<HashMap<DeviceId, LinkPath>>,
    /// Further connections, for folders whose chosen way ([`FindBy`]) the one in `links` does not
    /// take. Only those folders use them. Members only, like `links`.
    routed: Mutex<Vec<(QuicLink, LinkPath)>>,
    store: SharedStore,
    open_folder: OpenFolder,
    /// Shared with the engine ([`Devices::set_pair_locks`]), so a device run and a Drive run of
    /// one pair never overlap (wasl#20).
    pair_locks: Mutex<wasl_engine::PairLocks>,
    /// Whether a folder's conditions hold it now, for its runs and for what the other devices fetch.
    conditions: Arc<Conditions>,
    running: Mutex<HashSet<String>>,
    /// Folders asked for during their run: each runs once more after it.
    again: Mutex<HashSet<String>>,
    /// Folders whose person asked for a run that isn't done yet, and when ([`ASKED_FOR`]).
    asked: Mutex<HashMap<String, tokio::time::Instant>>,
    /// By folder: files another device deleted that its last run sent back, for the answer to a restore.
    sent_back: Mutex<HashMap<String, u32>>,
    /// Folders whose last run left something, and when they run again for it.
    retries: Arc<Mutex<HashMap<String, Retry>>>,
    /// Says that a pair is to run, as another device's news does.
    run_pair: mpsc::UnboundedSender<String>,
    /// Wakes the task that tells and reads news ([`news::follow_news`]).
    looks: mpsc::UnboundedSender<news::Look>,
    /// One device is told by one task at a time.
    telling: Mutex<HashMap<DeviceId, Arc<tokio::sync::Mutex<()>>>>,
    token: Token,
    lan: Mutex<LanSlot>,
    dial_log: Arc<DialLog>,
    /// Background work (group exchange, discovery), stopped by [`Devices::close`].
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// Sent to after every save of a folder: what is on its way looks again whether it may go on.
    saved: Arc<tokio::sync::watch::Sender<()>>,
    /// This device's own service, which knows whom it refused a folder for its way.
    service: Arc<DeviceService>,
    /// Members that refuse this device a folder only for the way it asks, and the way it asked by.
    refused_by: Mutex<HashMap<(String, DeviceId), FindBy>>,
    /// Members that said they don't sync a folder with this device: not added there, or not any more.
    without: Noted,
    /// Members that have a folder and give nothing of it: it waits there for its first preview.
    unstarted: Noted,
    /// Members that give nothing of a folder for now: its conditions there don't hold.
    held_there: Noted,
    /// Members that said they removed this device ([`Devices::heard_removed`]).
    removed_by: Mutex<HashSet<DeviceId>>,
    /// This device is on a metered network (mobile data): ask peers to compress harder.
    metered: AtomicBool,
    /// Told when arrivals, offers or names change (see [`Devices::on_change`]).
    on_change: Arc<Mutex<Option<OnChange>>>,
}

/// The store setting set when a member of the group refused this device's key as removed: that
/// member's ID, or `1` when it was said while a device was being added.
const REMOVED_SETTING: &str = "device_removed";
/// Set when the start after that gave this device a new key and a group of its own: its folders go on
/// saying that it was removed until it has a device to sync with again.
const WAS_REMOVED_SETTING: &str = "device_was_removed";

/// Whether [`REMOVED_SETTING`] holds for a device with the group `g`. The word of a device that turned
/// out to be a removed one itself doesn't: it could say so of any device that hadn't heard yet.
fn removal_stands(setting: Option<String>, g: &GroupOps) -> bool {
    setting
        .filter(|v| !v.is_empty())
        .is_some_and(|by| DeviceId::parse(&by).map_or(true, |id| !g.state().removed().contains(&id)))
}

/// The zstd level to ask a peer for over `path` (docs/COMPRESSION.md §2.3).
pub fn compression_level(path: LinkPath, metered: bool) -> u8 {
    match (path, metered) {
        (_, true) => compress::LEVEL_METERED,
        (LinkPath::Lan, false) => compress::LEVEL_LAN,
        // Tailscale may cross the internet to reach a device at home.
        (LinkPath::Private | LinkPath::Direct | LinkPath::Punched, false) => compress::LEVEL_INTERNET,
    }
}

impl Devices {
    /// Loads (or creates) the key and the group and starts the endpoint. Pairs a peer says have
    /// changed are sent on the returned channel, to be run.
    pub fn open(
        data_dir: &Path,
        key_store: &dyn KeyStore,
        store: SharedStore,
        open_folder: OpenFolder,
        device_name: &str,
        cfg: &DeviceConfig,
    ) -> Result<(Arc<Devices>, mpsc::UnboundedReceiver<String>), String> {
        let rt = tokio::runtime::Handle::try_current().map_err(|e| e.to_string())?;
        let mut key = DeviceKey::load_or_create(key_store).map_err(|e| e.to_string())?;
        let default_name = device_name;
        let device_name = &own_name(&store, default_name);
        let group_path = data_dir.join("group.json");
        let group = match load_group(&group_path)? {
            Some(g) => g,
            None => fresh_group(&key, device_name, &group_path)?,
        };
        // Removed from its group while it was away: a removed key is never a member again, so
        // this device takes a new key, starts a group of its own and forgets the old group's
        // members. It can be invited again as a new device (wasl#13).
        // A device that was told it is removed (a peer refused its old key, see
        // [`Devices::note_removed`]) takes the same way out at its next start.
        let told = store.lock().setting(REMOVED_SETTING).ok().flatten();
        let told_removed = removal_stands(told, &group);
        let removed = group.state().removed().contains(&key.id());
        let group = if group.state().trusts_key(&key.public()) && !told_removed {
            group
        } else {
            key = DeviceKey::generate().map_err(|e| e.to_string())?;
            key_store.save(&key.seed()).map_err(|e| e.to_string())?;
            let fresh = fresh_group(&key, device_name, &group_path)?;
            // A key the old group never had: this device was reset, not removed. Its old devices
            // still list it, so their names are kept to say so when one is dialled.
            if told_removed || removed {
                store
                    .lock()
                    .forget_former_devices(None)
                    .map_err(|e| e.to_string())?;
                store
                    .lock()
                    .set_setting(WAS_REMOVED_SETTING, "1")
                    .map_err(|e| e.to_string())?;
            } else {
                for d in group.state().devices() {
                    let s = store.lock();
                    let said = s.setting(&peer_name_setting(&d.id)).ok().flatten();
                    let _ = s.keep_former_device(&d.id.to_string(), said.as_ref().unwrap_or(&d.name));
                }
            }
            store.lock().forget_all_devices().map_err(|e| e.to_string())?;
            store
                .lock()
                .set_setting(REMOVED_SETTING, "")
                .map_err(|e| e.to_string())?;
            fresh
        };
        let group = Arc::new(Mutex::new(group));
        let pairing: PairingHost = Arc::new(Mutex::new(None));
        let (g, open) = (group.clone(), pairing.clone());
        let me = key.public();
        // Members only, and never this device's own key from elsewhere. While a pairing code is
        // open any key may connect, but the gate below lets a non-member do nothing but pair,
        // and trust is asked again before every request, so a stranger is cut off at its
        // next request once the code closes.
        let trust: Trust = Arc::new(move |pk: &[u8; 32]| {
            *pk != me
                && (g.lock().unwrap_or_else(|p| p.into_inner()).state().trusts_key(pk)
                    || open.lock().unwrap_or_else(|p| p.into_inner()).is_some())
        });
        // Who is told that it was removed: only by a member, for the rest its word says nothing.
        let g = group.clone();
        let removed: Trust = Arc::new(move |pk: &[u8; 32]| {
            let g = g.lock().unwrap_or_else(|p| p.into_inner());
            g.state().trusts_key(&me) && g.state().removed().contains(&DeviceId::from_public_key(pk))
        });
        let tried = chosen_port(&store).unwrap_or(cfg.listen.port());
        let listen = SocketAddr::new(cfg.listen.ip(), tried);
        let (endpoint, taken) =
            bind(listen, &key, &trust, &removed, &admitting(&store, &cfg.nets)).map_err(|e| e.to_string())?;
        let port = StartPort {
            configured: cfg.listen.port(),
            tried,
            taken,
        };
        let (tx, rx) = mpsc::unbounded_channel();
        let run_pair = tx.clone();
        let (group_tx, group_rx) = mpsc::unbounded_channel();
        let on_change: Arc<Mutex<Option<OnChange>>> = Arc::new(Mutex::new(None));
        let folders = open_folder.clone();
        let saved = Arc::new(tokio::sync::watch::Sender::new(()));
        let (g, s) = (group.clone(), store.clone());
        let (looks, looked) = mpsc::unbounded_channel();
        let (came, arrivals) = mpsc::unbounded_channel();
        let look = looks.clone();
        let conditions = Arc::new(Conditions::new(store.clone()));
        let service = DeviceService::new(
            store.clone(),
            move |p| folders(p),
            move |peer, pair_id, now| {
                let g = g.lock().unwrap_or_else(|p| p.into_inner());
                keep_about(&g, &s, peer, |s| {
                    let _ = s.note_news_from(&pair_id, &peer.to_string());
                });
                if now {
                    let _ = tx.send(pair_id);
                } else {
                    // Read over another connection, if there is one the folder may use.
                    let _ = look.send(news::Look::Connected(peer));
                }
            },
        )
        .with_nets(cfg.nets.clone())
        .with_saves(saved.clone())
        .with_holding(conditions.clone());
        let service = Arc::new(service);
        let told = on_change.clone();
        service.runs().on_change(Arc::new(move || {
            let f = told.lock().unwrap_or_else(|p| p.into_inner()).clone();
            if let Some(f) = f {
                f();
            }
        }));
        let listening = endpoint.local_addr().ok();
        let addresses = Arc::new(AddressBook::new(store.clone(), cfg.nets.clone(), listening));
        let without = Noted::default();
        endpoint.serve(Arc::new(Gate {
            inner: service.clone(),
            without: without.clone(),
            addresses: addresses.clone(),
            kind: cfg.kind,
            group: group.clone(),
            pairing: pairing.clone(),
            group_changed: group_tx,
            came,
            store: store.clone(),
            default_name: default_name.to_owned(),
            on_change: on_change.clone(),
        }));
        let dial_log = Arc::new(DialLog::new(store.clone(), cfg.nets.clone()));
        let devices = Arc::new_cyclic(|me| Devices {
            me: me.clone(),
            saved: saved.clone(),
            service: service.clone(),
            refused_by: Mutex::default(),
            without: without.clone(),
            unstarted: Noted::default(),
            held_there: Noted::default(),
            key,
            default_name: default_name.to_owned(),
            rt,
            pairing,
            group,
            group_path,
            throttle: Mutex::new(SignerThrottle::default()),
            endpoint: Arc::new(endpoint),
            nets: cfg.nets.clone(),
            addresses,
            kind: cfg.kind,
            port,
            links: Mutex::new(HashMap::new()),
            paths: Mutex::new(HashMap::new()),
            routed: Mutex::new(Vec::new()),
            store,
            open_folder,
            pair_locks: Mutex::new(wasl_engine::PairLocks::default()),
            conditions,
            running: Mutex::new(HashSet::new()),
            again: Mutex::new(HashSet::new()),
            asked: Mutex::new(HashMap::new()),
            sent_back: Mutex::default(),
            retries: Arc::default(),
            run_pair,
            looks,
            telling: Mutex::default(),
            token: Token::random(),
            lan: Mutex::default(),
            dial_log,
            tasks: Mutex::new(Vec::new()),
            metered: AtomicBool::new(false),
            on_change,
            removed_by: Mutex::default(),
        });
        let me = Arc::downgrade(&devices);
        devices.endpoint.on_removed(move |by| {
            if let Some(d) = me.upgrade() {
                d.heard_removed(by);
            }
        });
        devices.note_members();
        devices.finish_stopped_join();
        devices.forget_strangers_addresses();
        let exchange = tokio::spawn(exchange_groups(Arc::downgrade(&devices), group_rx));
        let redial = tokio::spawn(redial_saved(Arc::downgrade(&devices), devices.addresses.clone()));
        let internet = tokio::spawn(follow_internet(Arc::downgrade(&devices)));
        let news = tokio::spawn(news::follow_news(Arc::downgrade(&devices), looked));
        let back = tokio::spawn(follow_arrivals(Arc::downgrade(&devices), arrivals));
        devices.tasks().extend([exchange, redial, internet, news, back]);
        if cfg.discover {
            devices.start_discovery(Finder::system());
        }
        Ok((devices, rx))
    }

    fn tasks(&self) -> std::sync::MutexGuard<'_, Vec<tokio::task::JoinHandle<()>>> {
        self.tasks.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Members of the group only, never this device's own key, and never a stranger even while a
    /// pairing code is open: what this device dials with, so a stranger it reaches never sees
    /// this device's certificate (security review 2026-10).
    fn members_only(&self) -> Trust {
        let (group, me) = (self.group.clone(), self.key.public());
        Arc::new(move |pk: &[u8; 32]| {
            *pk != me
                && group
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .state()
                    .trusts_key(pk)
        })
    }

    /// Takes the engine's per-pair locks (`Engine::pair_locks`) so a device run waits for a Drive
    /// run of the same pair and the other way round. Call before the first run.
    pub fn set_pair_locks(&self, locks: wasl_engine::PairLocks) {
        *self.pair_locks.lock().unwrap_or_else(|p| p.into_inner()) = locks;
    }

    /// Works with `engine`, which runs the folders' Drive side: one lock per folder for both, and the
    /// engine's status, progress and stop are for the runs with devices too. Call before the first run.
    pub fn work_with(&self, engine: &wasl_engine::Engine) {
        self.set_pair_locks(engine.pair_locks());
        engine.set_device_runs(self.service.runs().clone());
    }

    /// Takes what says where this device stands now (its network, charger and battery): an automatic
    /// run waits for the folder's conditions by it, as one with Drive does, and nothing of the folder is
    /// given to another device meanwhile. Without it nothing holds a folder, as on a desktop. Call before
    /// the first run.
    pub fn set_device_state(&self, now: impl Fn() -> DeviceState + Send + Sync + 'static) {
        let c = &self.conditions;
        *c.state.lock().unwrap_or_else(|p| p.into_inner()) = Some(Arc::new(now));
        *c.last.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    /// The outcome of a run that `pair`'s conditions hold now (SRS FR-P4), by the rule Drive runs
    /// follow: the person's own start goes on.
    fn held_by_conditions(&self, pair: &Pair, trigger: Trigger) -> Option<RunOutcome> {
        if trigger.manual() || self.asked_lately(&pair.id) {
            return None;
        }
        let now = self.conditions.now()?;
        // As saved: the person may have changed them since the caller loaded the pair.
        let pair = self.as_saved(pair);
        held_by(&pair, &now)?;
        // Named as the folder's status names it: no connection at all comes first there.
        let why = blocker(&pair.conditions, &now, false);
        let mut held = outcome(RunStatus::Skipped, Some(CONDITIONS_MESSAGE.into()));
        held.blocker = why;
        // While the Drive side waits, or there is none, the folder's status is the devices'.
        if pair.route == wasl_core::Route::Devices || pair.status.only_drive_waits() {
            self.nobody_to_retry_with(&pair, ErrorKind::transient);
        }
        Some(held)
    }

    async fn look_if_back(&self, pair: &Pair) {
        let (open, held) = (self.open_folder.clone(), pair.clone());
        wasl_engine::look_if_back(&self.store, &pair.id, move || open(&held)).await;
    }

    fn asked_lately(&self, pair_id: &str) -> bool {
        let asked = self.asked.lock().unwrap_or_else(|p| p.into_inner());
        asked.get(pair_id).is_some_and(|at| at.elapsed() < ASKED_FOR)
    }

    fn note_asked(&self, pair_id: &str) {
        self.conditions.note_by_hand(pair_id, true);
        let now = tokio::time::Instant::now();
        self.asked
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(pair_id.to_owned(), now);
    }

    fn pair_locks(&self) -> wasl_engine::PairLocks {
        self.pair_locks.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    pub fn id(&self) -> DeviceId {
        self.key.id()
    }

    pub fn public_key(&self) -> [u8; 32] {
        self.key.public()
    }

    pub fn key(&self) -> &DeviceKey {
        &self.key
    }

    /// Lets `host` answer pairing rounds on this device's endpoint until [`Devices::close_pairing`],
    /// and announces on the local network that a pairing is open here: a random token and the port,
    /// nothing derived from the code (`wasl_net::discover::PAIRING_SERVICE_TYPE`).
    pub fn open_pairing(&self, host: Arc<dyn PeerService>) {
        *self.pairing.lock().unwrap_or_else(|p| p.into_inner()) = Some(host);
        if let (Some(lan), Ok(addr)) = (self.lan().lan.as_ref(), self.endpoint.local_addr()) {
            let _ = lan.announce_pairing(self.token, addr.port());
        }
    }

    /// Looks for devices on this network with a pairing open. `None` when LAN discovery is off.
    pub fn browse_pairing(&self) -> Option<wasl_net::discover::Browser> {
        self.lan().lan.as_ref()?.browse_pairing().ok()
    }

    /// This device's own token, to skip its own announcements.
    pub fn token(&self) -> Token {
        self.token
    }

    /// Whether the group this device holds lists `id` as removed.
    pub fn group_removed(&self, id: &DeviceId) -> bool {
        self.group().state().removed().contains(id)
    }

    /// A member of this device's group refused its key as a removed one: remember it, so the
    /// next start gives it a new key and a clean group ([`Devices::open`]). The caller checks that
    /// the refusing device is a member.
    pub fn note_removed(&self) -> Result<(), String> {
        self.store
            .lock()
            .set_setting(REMOVED_SETTING, "1")
            .map_err(|e| e.to_string())
    }

    /// `by` proved its key and said that its group removed this device. Only a member's word counts.
    fn heard_removed(&self, by: DeviceId) {
        if by == self.key.id() || self.group().state().device(&by).is_none() {
            return;
        }
        let new = self.removed_by().insert(by);
        let _ = self.store.lock().set_setting(REMOVED_SETTING, &by.to_string());
        if new {
            self.changed();
        }
    }

    /// `by` serves this device after all: what it said before doesn't hold.
    fn withdraw_removal(&self, by: DeviceId) {
        if !self.removed_by().remove(&by) {
            return;
        }
        {
            let s = self.store.lock();
            let said = s.setting(REMOVED_SETTING).ok().flatten();
            if said == Some(by.to_string()) {
                let _ = s.set_setting(REMOVED_SETTING, "");
            }
        }
        self.changed();
    }

    /// The members that said they removed this device, since it started.
    fn removed_by(&self) -> std::sync::MutexGuard<'_, HashSet<DeviceId>> {
        self.removed_by.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Whether this device was removed from its group and has no other yet: another member said so, or
    /// the group's own news did. `Some(true)` once the restart after that gave it a new key, with
    /// which it can be added again.
    pub fn was_removed(&self) -> Option<bool> {
        let g = self.group();
        let s = self.store.lock();
        let setting = |key| s.setting(key).ok().flatten();
        if !g.state().trusts_key(&self.key.public()) || removal_stands(setting(REMOVED_SETTING), &g) {
            return Some(false);
        }
        setting(WAS_REMOVED_SETTING)
            .is_some_and(|v| !v.is_empty())
            .then_some(true)
    }

    /// Whether `host` is the one answering pairing rounds now.
    pub fn pairing_host_is(&self, host: &Arc<dyn PeerService>) -> bool {
        self.pairing
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .is_some_and(|h| Arc::ptr_eq(h, host))
    }

    pub fn close_pairing(&self) {
        *self.pairing.lock().unwrap_or_else(|p| p.into_inner()) = None;
        if let Some(lan) = self.lan().lan.as_ref() {
            lan.stop_announcing_pairing(self.token);
        }
        self.drop_untrusted();
    }

    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.endpoint.local_addr()
    }

    /// The port this device listens on and the one it will use at its next start, with the words
    /// in `lang` when the one it wanted was in use.
    pub fn port(&self, lang: Lang) -> DevicePort {
        let chosen = chosen_port(&self.store).unwrap_or(self.port.configured);
        let listening = self.local_addr().map_or(0, |a| a.port());
        DevicePort::new(
            listening,
            chosen,
            self.port.configured,
            self.port.taken && chosen != listening,
            chosen != self.port.tried && chosen != listening,
            lang,
        )
    }

    /// Saves the port to listen on from the next start (`None`: the usual one).
    pub fn set_port(&self, port: Option<u16>) -> Result<(), String> {
        let s = self.store.lock();
        match port {
            Some(p) if p < MIN_PORT => return Err(format!("Choose a port from {MIN_PORT} to 65535.")),
            Some(p) => s.set_setting(PORT_SETTING, &p.to_string()),
            None => s.remove_setting(PORT_SETTING),
        }
        .map_err(|e| e.to_string())
    }

    /// This device's name: the one its person chose, else the system's.
    pub fn name(&self) -> String {
        own_name(&self.store, &self.default_name)
    }

    /// Tells connected members this device's new name, and the apps that it changed. A member
    /// this device holds no connection to asks for it at its next exchange.
    pub fn name_changed(&self) {
        let mine = self.name();
        for link in self.links().values() {
            let (link, mine, me) = (link.clone(), mine.clone(), self.me.clone());
            self.rt.spawn(async move {
                let answer = link.exchange_names(&mine).await;
                if let (Ok(theirs), Some(d)) = (answer, me.upgrade())
                    && note_peer_name(&d.group(), &d.store, link.peer(), &theirs)
                {
                    d.changed();
                }
            });
        }
        self.changed();
    }

    /// The group's members, each under the name it goes by now: the group keeps the name it was
    /// added under, which a signed operation can't change.
    pub fn members(&self) -> Vec<wasl_net::GroupDevice> {
        let mut members = self.group().state().devices().to_vec();
        let me = self.key.id();
        for m in &mut members {
            let now = if m.id == me {
                Some(self.name())
            } else {
                let said = self
                    .store
                    .lock()
                    .setting(&peer_name_setting(&m.id))
                    .ok()
                    .flatten();
                said.and_then(|n| fit_name(&n))
            };
            if let Some(now) = now {
                m.name = now;
            }
        }
        members
    }

    /// Every group operation, to hand to a device joining or to another member.
    pub fn group_ops(&self) -> Vec<GroupOp> {
        self.group().ops().into_iter().cloned().collect()
    }

    /// The create the group grew from: its identity in file names.
    pub fn genesis(&self) -> OpId {
        self.group().genesis()
    }

    /// The group operations nothing builds on yet: they change exactly when the group does.
    pub fn group_heads(&self) -> Vec<OpId> {
        self.group().heads()
    }

    fn group(&self) -> std::sync::MutexGuard<'_, GroupOps> {
        self.group.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Adds a device (after pairing confirmed it) and saves the group. The person here checked
    /// the words, so it is known on this device.
    pub fn add_member(&self, pk: [u8; 32], name: &str, now: u64) -> Result<GroupOp, String> {
        let mut g = self.group();
        let op = g
            .add_device(pk, name, now, &self.key)
            .map_err(|e| e.to_string())?;
        g.insert(op.clone()).map_err(|e| e.to_string())?;
        save_group(&self.group_path, &g)?;
        self.know(&g, DeviceId::from_public_key(&pk))?;
        drop(g);
        let _ = self.store.lock().set_setting(WAS_REMOVED_SETTING, "");
        self.announce_group(None);
        Ok(op)
    }

    /// The person here checked this member: it is known, and no device from before a reset.
    fn know(&self, g: &GroupOps, id: DeviceId) -> Result<(), String> {
        keep_about(g, &self.store, id, |s| {
            let _ = s.forget_former_devices(Some(&id.to_string()));
            s.set_device_known(&id.to_string(), true)
        })
        .ok_or(NOT_IN_GROUP)?
        .map_err(|e| e.to_string())
    }

    /// Runs `f` unless the group has removed `id`, and lets no removal in until it is done: for what
    /// writes about the device to the store. `f` may lock the store, but asks nothing of this.
    pub fn while_member<T>(&self, id: DeviceId, f: impl FnOnce() -> T) -> Option<T> {
        let g = self.group();
        g.state().device(&id)?;
        Some(f())
    }

    /// Calls `f` when arrivals or offers change without a request (the daemon sends its clients
    /// an event; the phone tells the app).
    pub fn on_change(&self, f: OnChange) {
        *self.on_change.lock().unwrap_or_else(|p| p.into_inner()) = Some(f);
    }

    /// Tells the app the devices or their offers changed, as when `wasl-pairs` accepted one.
    pub fn changed(&self) {
        let f = self.on_change.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if let Some(f) = f {
            f();
        }
    }

    /// Notes members this device has no note on yet (docs/INTRODUCTIONS.md §3.1): when there are
    /// no notes at all (the first run of introductions, an upgrade included) every member is
    /// known, so nothing changes for devices that already sync; afterwards an arrival is new. This
    /// device is always known. True if a new member was noted.
    fn note_members(&self) -> bool {
        // Locked until the notes are written: a device removed meanwhile gets none.
        let g = self.group();
        let s = self.store.lock();
        // A store that cannot say counts as noted: arrivals are then new (fail closed).
        let first = !s.has_device_notes().unwrap_or(true);
        let mut arrived = false;
        for m in g.state().devices() {
            let _ = s.forget_former_devices(Some(&m.id.to_string()));
            if s.note_device(&m.id.to_string(), first).unwrap_or(false) && !first {
                arrived = true;
            }
        }
        let _ = s.set_device_known(&self.key.id().to_string(), true);
        arrived
    }

    /// Ends a join that a stop cut short ([`Store::start_join`](wasl_store::Store::start_join)): the
    /// other device stays known only if the saved group has it. Otherwise it would be known
    /// here, without the person keeping it, once another device brings it in.
    fn finish_stopped_join(&self) {
        // Before the store is locked: the members' names come from it.
        let members = self.members();
        let mut s = self.store.lock();
        if let Ok(Some(peer)) = s.join_started() {
            let _ = s.end_join(members.iter().any(|m| m.id.to_string() == peer));
        }
    }

    /// The person here keeps a member another device added: it is known on this device and is
    /// offered the folders shared with all devices (§3.1, §3.3), now if it is connected. Other
    /// devices decide for themselves.
    pub fn keep_device(&self, id: DeviceId) -> Result<(), String> {
        keep_about(&self.group(), &self.store, id, |s| {
            s.set_device_known(&id.to_string(), true)
        })
        .ok_or(NOT_IN_GROUP)?
        .map_err(|e| e.to_string())?;
        self.changed();
        self.announce_group(None);
        Ok(())
    }

    /// The group's members as the screens show them, with who added each and whether it is
    /// known here.
    pub fn device_infos(&self) -> Vec<DeviceInfo> {
        let (me, connected) = (self.key.id(), self.connected());
        let (notes, kinds): (HashMap<String, bool>, HashMap<String, String>) = {
            let s = self.store.lock();
            (
                s.device_notes().unwrap_or_default().into_iter().collect(),
                s.device_kinds().unwrap_or_default().into_iter().collect(),
            )
        };
        self.members()
            .into_iter()
            .map(|m| DeviceInfo {
                id: m.id.to_string(),
                this_device: m.id == me,
                connected: connected.contains(&m.id),
                path: self.path_of(&m.id),
                added_at: m.added_at,
                added_by: (m.added_by != m.id).then(|| m.added_by.to_string()),
                known: m.id == me || notes.get(&m.id.to_string()).copied().unwrap_or(false),
                kind: if m.id == me {
                    Some(self.kind)
                } else {
                    kinds.get(&m.id.to_string()).and_then(|k| DeviceKind::parse(k))
                },
                name: m.name,
            })
            .collect()
    }

    /// Where every member of the group stands now, in `lang` (issue #32): online, syncing, last
    /// seen (with the time as a value) or can't reach. A device connected now is seen now; one that
    /// is not is read from the time it was last seen, kept across restarts.
    pub fn device_statuses(&self, lang: Lang) -> Vec<DeviceStatus> {
        let (me, now) = (self.key.id(), now_ms());
        let connected: HashSet<DeviceId> = self.connected().into_iter().collect();
        let seen: HashMap<String, i64> = self
            .store
            .lock()
            .devices_seen()
            .unwrap_or_default()
            .into_iter()
            .collect();
        let syncing = self.syncing_devices();
        let removed_by = self.removed_by().clone();
        self.members()
            .into_iter()
            .map(|m| {
                let id = m.id.to_string();
                let status = device_status(
                    &DeviceFacts {
                        id: &id,
                        name: &m.name,
                        this_device: m.id == me,
                        connected: connected.contains(&m.id),
                        syncing: syncing.contains(&m.id),
                        last_seen_at: seen.get(&id).copied(),
                        now,
                    },
                    lang,
                );
                if removed_by.contains(&m.id) {
                    wasl_proto::removed_this_device(status, lang)
                } else {
                    status
                }
            })
            .collect()
    }

    /// The connected devices a run is in flight with now: those a running pair is shared with.
    fn syncing_devices(&self) -> HashSet<DeviceId> {
        let running: Vec<String> = self
            .running
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .cloned()
            .collect();
        let mut out = HashSet::new();
        for pair_id in running {
            let Ok(Some(sharing)) = self.sharing(&pair_id) else {
                continue;
            };
            for id in self.connected() {
                if sharing.all_devices || sharing.devices.contains(&id.to_string()) {
                    out.insert(id);
                }
            }
        }
        out
    }

    /// Adds the devices to each folder's status ([`wasl_proto::with_peers`]): every device the
    /// folder is shared with and where it stands, and, for a folder that syncs through devices only
    /// and would read "up to date", a wait for the device that is away, named. Both the daemon and
    /// the phone's binding report folders through this, so an app and an agent get the same words.
    pub fn with_peers(&self, statuses: Vec<FolderStatus>, lang: Lang) -> Vec<FolderStatus> {
        let devices = self.device_statuses(lang);
        let there = self.connected();
        let removed = self.was_removed();
        let known: HashSet<String> = {
            let notes: HashMap<String, bool> = self
                .store
                .lock()
                .device_notes()
                .unwrap_or_default()
                .into_iter()
                .collect();
            devices
                .iter()
                .filter(|d| !d.this_device && notes.get(&d.id).copied().unwrap_or(false))
                .map(|d| d.id.clone())
                .collect()
        };
        statuses
            .into_iter()
            .map(|status| {
                let pair = self.store.lock().get_pair(&status.pair_id).ok().flatten();
                let only_devices = pair
                    .as_ref()
                    .is_some_and(|p| p.route == wasl_core::Route::Devices);
                let sharing = match self.sharing(&status.pair_id) {
                    Ok(Some(s)) => s,
                    Ok(None) => return wasl_proto::with_no_device(status, only_devices, lang),
                    Err(_) => return status,
                };
                let peers: Vec<FolderPeer> = devices
                    .iter()
                    .filter(|d| !d.this_device)
                    .filter(|d| {
                        if sharing.all_devices {
                            known.contains(&d.id)
                        } else {
                            sharing.devices.contains(&d.id)
                        }
                    })
                    .map(|d| FolderPeer {
                        device_id: d.id.clone(),
                        name: d.name.clone(),
                        state: d.state,
                    })
                    .collect();
                // Asked only for a chosen way: automatic says nothing about it.
                let reached = pair.as_ref().is_none_or(|p| {
                    p.find_by.is_automatic()
                        || peers.iter().any(|d| {
                            DeviceId::parse(&d.device_id).is_ok_and(|id| self.link_for(id, p).is_some())
                        })
                });
                let other_way = pair.as_ref().and_then(|p| self.other_way(p, &peers));
                // Waited for only if it is known to have the folder, or nothing is known of it: one that said it
                // doesn't sync it won't when it is back (#198).
                let (having, without): (Vec<_>, Vec<_>) =
                    (peers.iter().cloned()).partition(|p| !self.is_without(&status.pair_id, p));
                let waits_for = if having.is_empty() { without } else { having };
                let mut status = wasl_proto::with_peers(status, waits_for, only_devices, lang);
                status.peers.clone_from(&peers);
                let status = match pair {
                    // Kept to the home network with its devices found in any way: nothing of it goes over the
                    // internet, however well they are connected there.
                    Some(p) if p.find_by.is_automatic() && p.reach == wasl_core::Reach::Lan => {
                        let near = |d: &FolderPeer| {
                            DeviceId::parse(&d.device_id).is_ok_and(|id| self.link_for(id, &p).is_some())
                        };
                        let far = peers
                            .iter()
                            .any(|d| there.iter().any(|id| id.to_string() == d.device_id));
                        let reached = !far || peers.iter().any(near);
                        let home = wasl_core::FindBy::HomeNetwork;
                        let mut status = wasl_proto::with_route(status, home, reached, only_devices, lang);
                        status.find_by = p.find_by;
                        status
                    }
                    Some(p) => wasl_proto::with_route(status, p.find_by, reached, only_devices, lang),
                    None => status,
                };
                if let Some(restarted) = removed {
                    return wasl_proto::with_removal(status, restarted, only_devices, lang);
                }
                let status = match other_way {
                    Some((name, which)) => {
                        wasl_proto::with_other_way(status, &name, which, only_devices, lang)
                    }
                    None => status,
                };
                // Before what they have: a run may have left something to fetch from a device removed since.
                let status = wasl_proto::with_no_device(status, only_devices, lang);
                let (without, unstarted) = self.none_gives(&status);
                let status = wasl_proto::with_not_there(status, without.as_deref(), only_devices, lang);
                let status =
                    wasl_proto::with_not_started_there(status, unstarted.as_deref(), only_devices, lang);
                let held = self.held_at(&status, &there);
                let status = wasl_proto::with_held_there(status, held.as_deref(), only_devices, lang);
                self.with_what_they_have(status, &there, only_devices, lang)
            })
            .collect()
    }

    /// Whether `peer` said that it doesn't sync the folder with this device.
    fn is_without(&self, pair_id: &str, peer: &FolderPeer) -> bool {
        let share = self.store.lock().share_id(pair_id).ok().flatten();
        let share = share.and_then(|s| ShareId::from_hex(&s));
        let id = DeviceId::parse(&peer.device_id).ok();
        share
            .zip(id)
            .is_some_and(|(share, id)| self.without.contains(share, id))
    }

    /// When none of the folder's devices gives anything of it, one of them: by name the first, when every one said
    /// it doesn't sync the folder with this device; or else the first that waits for its preview, when every one
    /// that has the folder does.
    fn none_gives(&self, status: &FolderStatus) -> (Option<String>, Option<String>) {
        let share = self.store.lock().share_id(&status.pair_id).ok().flatten();
        let Some(share) = share.and_then(|s| ShareId::from_hex(&s)) else {
            return (None, None);
        };
        let is = |noted: &Noted, p: &FolderPeer| {
            DeviceId::parse(&p.device_id).is_ok_and(|id| noted.contains(share, id))
        };
        let mut having = status.peers.iter().filter(|p| !is(&self.without, p)).peekable();
        if having.peek().is_none() {
            return (status.peers.first().map(|p| p.name.clone()), None);
        }
        let first = having.peek().map(|p| p.name.clone());
        (None, first.filter(|_| having.all(|p| is(&self.unstarted, p))))
    }

    /// The first of the folder's devices that are `there` and give nothing of it for now, by name.
    fn held_at(&self, status: &FolderStatus, there: &[DeviceId]) -> Option<String> {
        let share = self.store.lock().share_id(&status.pair_id).ok().flatten();
        let share = ShareId::from_hex(&share?)?;
        let held = status.peers.iter().find(|p| {
            DeviceId::parse(&p.device_id)
                .is_ok_and(|id| there.contains(&id) && self.held_there.contains(share, id))
        });
        held.map(|p| p.name.clone())
    }

    /// Adds which of the devices that are `there` are fetching from this one, and which don't have
    /// everything that is here.
    fn with_what_they_have(
        &self,
        status: FolderStatus,
        there: &[DeviceId],
        only_devices: bool,
        lang: Lang,
    ) -> FolderStatus {
        let (mut fetching, mut behind) = (Vec::new(), Vec::new());
        for p in &status.peers {
            let Some(id) = DeviceId::parse(&p.device_id).ok().filter(|id| there.contains(id)) else {
                continue;
            };
            match self.service.runs().standing(&self.store, &status.pair_id, id) {
                Standing::Fetching => fetching.push(p.device_id.clone()),
                Standing::Behind => behind.push(p.device_id.clone()),
                Standing::Has | Standing::Unknown => {}
            }
        }
        let here = self.service.runs().lacks(&status.pair_id);
        let here = here.then(|| self.name());
        wasl_proto::with_what_they_have(status, &fetching, here.as_deref(), &behind, only_devices, lang)
    }

    /// The first of `peers` that is there but kept from `pair`, or keeps it from this device, only
    /// for the way the two find each other: its name, and which of the two refuses.
    fn other_way(&self, pair: &Pair, peers: &[FolderPeer]) -> Option<(String, OtherWay)> {
        let there = self.connected();
        let refused_by = self.refused_by().clone();
        peers.iter().find_map(|p| {
            let id = DeviceId::parse(&p.device_id)
                .ok()
                .filter(|id| *id != self.key.id())?;
            // Also once it is gone: refusing the way can be what ended the connection.
            let which = if refused_by.get(&(pair.id.clone(), id)) == Some(&pair.find_by) {
                OtherWay::RefusedThere
            } else if !there.contains(&id) {
                return None;
            } else if self.service.refused_way(pair, id) {
                OtherWay::RefusedHere
            } else {
                return None;
            };
            Some((p.name.clone(), which))
        })
    }

    fn refused_by(&self) -> std::sync::MutexGuard<'_, HashMap<(String, DeviceId), FindBy>> {
        self.refused_by.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Asks the member at the other end of `link` for the folders it offers this device and keeps
    /// them (§3.3): under the member's authenticated ID, names cleaned, first seen by this device's
    /// clock, offers it no longer makes dropped unless accepted (or declined, when the answer may
    /// leave folders out), within the limits (§4). True if anything changed.
    pub async fn fetch_offers(&self, link: &QuicLink) -> Result<bool, String> {
        let peer = link.peer();
        if peer == self.key.id() || !self.members().iter().any(|m| m.id == peer) {
            return Ok(false);
        }
        let offers = link.offers().await.map_err(|e| e.to_string())?;
        // A full answer had no room for more, and one from beyond the home network leaves out the
        // folders kept to it.
        let all = self.on_lan(link) && offers.len() < wasl_net::peer::MAX_OFFERS;
        self.note_who_has(peer, &offers, all);
        let offers: Vec<NewOffer> = offers
            .into_iter()
            .take(wasl_net::peer::MAX_OFFERS)
            .map(|o| NewOffer {
                share: o.share.to_hex(),
                name: clean_offer_name(&o.name).unwrap_or_default(),
                files: o.files,
                bytes: o.bytes,
                with_drive: o.with_drive,
            })
            .collect();
        let changed = keep_about(&self.group(), &self.store, peer, |s| {
            let before = s.received_offers()?;
            if all {
                s.put_received_offers(&peer.to_string(), &offers, now_ms())?;
            } else {
                s.put_some_received_offers(&peer.to_string(), &offers, now_ms())?;
            }
            s.trim_received_offers(MAX_OFFERS_PER_DEVICE, MAX_OFFERS_KEPT)?;
            // Not what was put: one that waits for room is put and cut again each time.
            Ok::<_, wasl_store::StoreError>(s.received_offers()? != before)
        })
        .transpose()
        .map_err(|e| e.to_string())?
        .unwrap_or(false);
        if changed {
            self.changed();
        }
        Ok(changed)
    }

    /// What `peer` offers is all it syncs with this device, folders of both included: notes which of this
    /// device's folders are not there, or are again. `all`: the answer left none out.
    fn note_who_has(&self, peer: DeviceId, offers: &[wasl_net::Offer], all: bool) {
        let shares = self.store.lock().shares_offered_to(&peer.to_string());
        let mut new = false;
        for share in shares
            .unwrap_or_default()
            .iter()
            .filter_map(|(_, s)| ShareId::from_hex(s))
        {
            let has = offers.iter().any(|o| o.share == share);
            if has || all {
                new |= self.without.note(share, peer, !has);
            }
        }
        if new {
            self.changed();
        }
    }

    /// Asks the member at the other end of `link` what it is and keeps the answer. One from an
    /// earlier version can't say, and a kind this version doesn't know is left out.
    async fn fetch_kind(&self, link: &QuicLink) -> Result<(), String> {
        let about = link.about().await.map_err(|e| e.to_string())?;
        let Some(kind) = about.kind.as_deref().and_then(DeviceKind::parse) else {
            return Ok(());
        };
        let new = self
            .store
            .lock()
            .set_device_kind(&link.peer().to_string(), kind.as_str())
            .map_err(|e| e.to_string())?;
        if new {
            self.changed();
        }
        Ok(())
    }

    /// Folders the group's members offer this device, oldest first, each sender apart (a share
    /// offered by two devices shows twice). Offers from a device no longer in the group are left
    /// out, and so are offers of a folder a pair here already syncs: a device that accepted this
    /// device's folder lists it back, and offering a folder to the device it came from is no
    /// offer (review of #28: the sender saw "*Phone* offers you *Projects*" for its own folder).
    pub fn offers(&self) -> Vec<OfferInfo> {
        let names: HashMap<DeviceId, String> = self
            .members()
            .into_iter()
            .filter(|m| m.id != self.key.id())
            .map(|m| (m.id, m.name))
            .collect();
        let held = {
            let s = self.store.lock();
            s.received_offers()
                .unwrap_or_default()
                .into_iter()
                .filter(|o| {
                    o.state == OfferState::Accepted || s.pair_for_share(&o.share).ok().flatten().is_none()
                })
                .collect::<Vec<_>>()
        };
        held.into_iter()
            .filter_map(|o| {
                let from = DeviceId::parse(&o.from_device).ok()?;
                Some(OfferInfo {
                    from_name: names.get(&from)?.clone(),
                    share: o.share,
                    from_device: o.from_device,
                    name: o.name,
                    files: o.files,
                    bytes: o.bytes,
                    first_seen: o.first_seen,
                    status: match o.state {
                        OfferState::New => OfferStatus::New,
                        OfferState::Declined => OfferStatus::Declined,
                        OfferState::Accepted => OfferStatus::Accepted,
                    },
                    with_drive: o.with_drive,
                })
            })
            .collect()
    }

    /// `from`'s offer of `share`, if a member makes it.
    pub fn offer(&self, share: &str, from: DeviceId) -> Option<OfferInfo> {
        let from = from.to_string();
        self.offers()
            .into_iter()
            .find(|o| o.share == share && o.from_device == from)
    }

    /// Hides `from`'s offer of `share` on this device. Its sender sees it not accepted yet.
    pub fn decline_offer(&self, share: &str, from: DeviceId) -> Result<(), String> {
        match self.offer(share, from) {
            Some(o) if o.status == OfferStatus::Accepted => {
                Err("That folder already syncs here. Remove its pair to stop it.".into())
            }
            Some(_) => {
                self.store
                    .lock()
                    .set_offer_state(share, &from.to_string(), OfferState::Declined)
                    .map_err(|e| e.to_string())?;
                self.changed();
                Ok(())
            }
            None => Err(NO_LONGER_OFFERED.into()),
        }
    }

    /// Who the shared pair `pair_id` is served and offered to (§3.2): all devices known here, and
    /// the devices it is shared with by name. Replaces the list; a device left off it is
    /// refused at its next request. Members tell each other their groups changed, so the devices
    /// listed ask for their offers now.
    pub fn share_with(&self, pair_id: &str, all_devices: bool, devices: &[DeviceId]) -> Result<(), String> {
        // Locked until the list is saved: a device removed meanwhile is not on it.
        let g = self.group();
        let ids = self.other_members(&g, devices)?;
        {
            let mut s = self.store.lock();
            if s.share_id(pair_id).map_err(|e| e.to_string())?.is_none() {
                return Err("Share this pair with your devices first.".into());
            }
            s.set_share_scope(pair_id, all_devices, &ids)
                .map_err(|e| e.to_string())?;
        }
        drop(g);
        self.announce_group(None);
        Ok(())
    }

    /// Shares the pair `pair_id` and says with whom ([`Devices::share_with`]) in one step, saved
    /// together: a device that isn't chosen never sees it shared. The connected devices ask for
    /// their offers now. Without a `share` to use, the pair keeps the one it has or gets a new one,
    /// chosen in the same step: two calls at once return the same one. Returns the pair's share.
    pub fn share_pair_with(
        &self,
        pair_id: &str,
        share: Option<ShareId>,
        all_devices: bool,
        devices: &[DeviceId],
    ) -> Result<ShareId, String> {
        // Locked until the list is saved: a device removed meanwhile is not on it.
        let g = self.group();
        let ids = self.other_members(&g, devices)?;
        let share = {
            let mut s = self.store.lock();
            let share = match (share, s.share_id(pair_id).map_err(|e| e.to_string())?) {
                (Some(given), _) => given,
                (None, Some(has)) => ShareId::from_hex(&has).ok_or("This pair's share code is damaged.")?,
                (None, None) => ShareId::random(),
            };
            s.share_pair_with(pair_id, &share.to_hex(), all_devices, &ids)
                .map_err(|e| e.to_string())?;
            share
        };
        drop(g);
        self.announce_group(None);
        Ok(share)
    }

    /// The IDs of `devices`, each once, all of them other members of the group.
    fn other_members(&self, g: &GroupOps, devices: &[DeviceId]) -> Result<Vec<String>, String> {
        for d in devices {
            if *d == self.key.id() {
                return Err("A folder is always on this device; pick other devices.".into());
            }
            if g.state().device(d).is_none() {
                return Err(format!(
                    "{d} isn't one of your devices. Add it under Devices first, then share the folder with it."
                ));
            }
        }
        let mut ids: Vec<String> = devices.iter().map(ToString::to_string).collect();
        ids.sort();
        ids.dedup();
        Ok(ids)
    }

    /// Who the pair `pair_id` is shared with, if it is shared; devices no longer in the group are
    /// left out.
    pub fn sharing(&self, pair_id: &str) -> Result<Option<PairSharing>, String> {
        let members: HashMap<String, String> = self
            .members()
            .into_iter()
            .map(|m| (m.id.to_string(), m.name))
            .collect();
        let s = self.store.lock();
        let Some(share) = s.share_id(pair_id).map_err(|e| e.to_string())? else {
            return Ok(None);
        };
        let all_devices = s
            .share_all_devices(pair_id)
            .map_err(|e| e.to_string())?
            .unwrap_or(true);
        let devices = s
            .share_devices(pair_id)
            .map_err(|e| e.to_string())?
            .into_iter()
            .filter(|d| members.contains_key(d))
            .collect();
        let here = s.get_pair(pair_id).map_err(|e| e.to_string())?;
        let mut drive_kept_by = None;
        if here.is_some_and(|p| p.route == wasl_core::Route::Devices) {
            for o in s.received_offers().map_err(|e| e.to_string())? {
                if o.share == share
                    && o.state == OfferState::Accepted
                    && o.with_drive
                    && s.share_allows(pair_id, &o.from_device)
                        .map_err(|e| e.to_string())?
                {
                    drive_kept_by = members.get(&o.from_device).cloned();
                }
            }
        }
        Ok(Some(PairSharing {
            share,
            all_devices,
            devices,
            drive_kept_by,
        }))
    }

    /// Removes a device and closes any connection to it.
    pub fn remove_member(&self, id: DeviceId) -> Result<GroupOp, String> {
        let op = {
            let mut g = self.group();
            let op = g.remove_device(id, &self.key).map_err(|e| e.to_string())?;
            g.insert(op.clone()).map_err(|e| e.to_string())?;
            // Closed while the group is locked, as in `receive_ops`, and before a save that may fail.
            self.close_untrusted(&g);
            save_group(&self.group_path, &g)?;
            op
        };
        self.forget_device(id);
        self.announce_group(None);
        Ok(op)
    }

    /// Clears everything the store keeps about a device the group removed: its note, when it was
    /// last seen, the folders shared with it and offered by it (wasl#13). A store that cannot do
    /// it leaves the rows; every list filters by the group, so they stay out of sight.
    fn forget_device(&self, id: DeviceId) {
        let _ = self.store.lock().forget_device(&id.to_string());
        self.telling.lock().unwrap_or_else(|p| p.into_inner()).remove(&id);
    }

    /// Takes in operations another member sent or a member's group file held (each screened by
    /// [`GroupOps::screen`], then checked by [`GroupOps::insert`] within its signer's rate); true
    /// if the members changed. A removal takes effect at once: the endpoint's trust and the gate read the group live, and
    /// links to removed devices close.
    pub fn receive_ops(&self, ops: &[GroupOp]) -> Result<bool, String> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let mut g = self.group();
        let before = g.state().clone();
        let heads = g.heads();
        let mut throttle = self.throttle.lock().unwrap_or_else(|p| p.into_inner());
        for op in ops.iter().take(wasl_net::group::MAX_OPS) {
            // Screened before anyone is charged: operations already kept or waiting cost nothing,
            // forged ones are dropped (whoever writes a group file in Drive could otherwise use up
            // a member's share in its name, its removal of the forger included), and signers not
            // known yet share one share.
            let take = match g.screen(op) {
                Screened::Held | Screened::Refused => false,
                Screened::Signed(signer) => throttle.allow(signer, now),
                Screened::Unknown => throttle.allow_unknown(now),
            };
            if take {
                let _ = g.insert(op.clone());
            }
        }
        drop(throttle);
        let changed = *g.state() != before;
        if changed {
            // Trust reads the group live, so links to devices it no longer lists close before the
            // group is unlocked: no one sees a device untrusted but still connected. And before
            // the save, so a failed save leaves no such link open either.
            self.close_untrusted(&g);
            // A device whose adding no longer counts, its adder being removed, is on no list of
            // removed devices, but was a member.
            self.endpoint.close_accepted(
                |id| before.device(id).is_none() || g.state().device(id).is_some(),
                |_| false,
            );
        }
        if g.heads() != heads {
            // New operations, counting or waiting for their parents: kept across restarts.
            save_group(&self.group_path, &g)?;
        }
        let after: HashSet<DeviceId> = g.state().devices().iter().map(|d| d.id).collect();
        drop(g);
        if changed {
            for gone in before.devices().iter().filter(|d| !after.contains(&d.id)) {
                self.forget_device(gone.id);
            }
            // A member that arrived through another device is new here (§3.1).
            if self.note_members() {
                self.changed();
            }
            self.announce_group(None);
        }
        Ok(changed)
    }

    /// Asks the member at the other end of `link` for the group operations this device lacks and
    /// takes them in, then for the folders it offers (docs/INTRODUCTIONS.md §3.3: on every link,
    /// every minute and whenever it says something changed), and swaps addresses with it. True if the members changed.
    pub async fn exchange_group(&self, link: &QuicLink) -> Result<bool, String> {
        let heads = self.group().heads();
        let ops = link.group_ops(heads).await.map_err(|e| e.to_string())?;
        // Only a member gets that answer. A connection alone says nothing: while a code is open, any
        // device gets one.
        if link.is_open() {
            self.withdraw_removal(link.peer());
        }
        let changed = if ops.is_empty() {
            false
        } else {
            self.receive_ops(&ops)?
        };
        let _ = self.fetch_offers(link).await;
        // A device from before names were exchanged can't read this and answers with an error:
        // it keeps the name the group has for it.
        if let Ok(theirs) = link.exchange_names(&self.name()).await
            && note_peer_name(&self.group(), &self.store, link.peer(), &theirs)
        {
            self.changed();
        }
        // A device from before this answers with an error, and is found as it was before.
        if let Ok(theirs) = link.addresses(self.addresses.own()).await {
            let g = self.group();
            if g.state().device(&link.peer()).is_some() {
                self.addresses.take_shared(link.peer(), &theirs);
            }
        }
        let _ = self.fetch_kind(link).await;
        Ok(changed)
    }

    /// Drops the saved addresses of devices that are not in the group.
    fn forget_strangers_addresses(&self) {
        let g = self.group();
        let members: Vec<DeviceId> = g.state().devices().iter().map(|d| d.id).collect();
        self.addresses.keep_only(&members);
    }

    /// The addresses to put in a pairing code for a device that is to reach this one `by` one way,
    /// at most `max`: home network first, then Tailscale's. An error is the catalogue entry that
    /// says why there is none.
    pub(crate) fn invite_addrs(&self, by: &FindBy, max: usize) -> Result<Vec<SocketAddr>, &'static str> {
        let bound = self.local_addr().map_err(|_| "pair.no_network")?;
        if let FindBy::Address { .. } = by {
            let addr = by.socket_addr(bound.port()).ok_or("pair.bad_address")?;
            if wasl_net::nets::in_tailscale_range(addr.ip()) && !self.nets.is_private_net(addr.ip()) {
                return Err("pair.tailscale_off");
            }
            // Nobody from there is let in then, so the code would lead nowhere.
            let far = wasl_net::nets::may_leave_home(by);
            if far && !crate::reach::uses_internet(&self.store.lock(), true) {
                return Err("pair.address_too_far");
            }
            return Ok(vec![addr]);
        }
        let addrs = own_addrs_by(&self.nets, bound, by, max);
        match by {
            _ if !addrs.is_empty() => Ok(addrs),
            FindBy::Tailscale => Err("pair.tailscale_off"),
            FindBy::HomeNetwork => Err("pair.not_at_home"),
            _ => Err("pair.no_network"),
        }
    }

    /// A folder was saved: a way it is the first to ask for is looked for at once, and files on
    /// their way over a connection its choice no longer takes are stopped, in both directions.
    pub fn folder_saved(&self) {
        self.saved.send_replace(());
        let _ = self.looks.send(news::Look::Saved);
        self.addresses.news.notify_one();
    }

    /// Looks for the devices that are not connected now, not when their wait is over: a person
    /// opened the app, or asked for a sync or a connection.
    pub fn look_for_devices(&self) {
        self.addresses.ask();
    }

    /// Dials the saved addresses of the members this device has no link to, and the home and
    /// Tailscale ones of those it has only a link beyond the home network to: that one gives way
    /// ([`Devices::keep_link`]), and folders kept to the home network sync again. Of each when its
    /// wait is over or its message says that it is back or somewhere else ([`AddressBook::round`]). Without any network
    /// nobody is dialed. Returns when to come back.
    async fn redial(&self) -> tokio::time::Instant {
        let heard = self.addresses.take_heard();
        if !self.addresses.on_a_network() {
            return self.addresses.next_round(&[]);
        }
        let mut links: Vec<QuicLink> = self.links().values().cloned().collect();
        links.retain(QuicLink::is_open);
        // (Not above: `on_lan` takes the links lock again.)
        let (near, far): (Vec<_>, Vec<_>) = links.iter().partition(|l| self.on_lan(l));
        let has = |links: &[&QuicLink], id: DeviceId| links.iter().any(|l| l.peer() == id);
        let mut others = self.members();
        self.addresses.expect(&others);
        others.retain(|m| m.id != self.id());
        let others: Vec<DeviceId> = others.iter().map(|m| m.id).collect();
        // The ways folders ask for.
        let mut ways = self.chosen_ways(&others);
        self.drop_unasked(&ways);
        let asked: Vec<(DeviceId, FindBy)> = ways.iter().map(|w| (w.0, w.1.clone())).collect();
        self.addresses.keep_ways(&asked);
        let internet = crate::reach::uses_internet(&self.store.lock(), false);
        let missing = others.into_iter().filter(|id| !has(&near, *id));
        let missing: Vec<_> = missing
            .map(|id| (id, FindBy::Automatic, internet && !has(&far, id)))
            .collect();
        let mut ids: Vec<(DeviceId, FindBy)> = missing.iter().map(|w| (w.0, w.1.clone())).collect();
        self.dial_round(missing, &heard).await;
        // A device the automatic way didn't lead to may still have a folder's connection.
        self.promote();
        // Only then, and where no connection takes them: the usual one is made the automatic way,
        // not the way of one folder. Asked now, since that round may have replaced one they used.
        ways.retain(|(id, by, internet)| self.link_by(*id, by, *internet).is_none());
        ids.extend(ways.iter().map(|w| (w.0, w.1.clone())));
        let mut heard = heard;
        heard.extend(self.addresses.take_back());
        self.dial_round(ways, &heard).await;
        self.addresses.next_round(&ids)
    }

    /// Dials each of `looked_for`, one way each and with the internet or not, that takes part in
    /// the round starting now.
    async fn dial_round(&self, looked_for: Vec<(DeviceId, FindBy, bool)>, heard: &[DeviceId]) {
        let metered = self.metered.load(Ordering::Relaxed);
        let round = looked_for.into_iter().filter_map(|(id, by, internet)| {
            let addrs = self
                .addresses
                .round(id, &by, heard.contains(&id), internet, metered)?;
            Some((id, internet, addrs))
        });
        stream::iter(round)
            .for_each_concurrent(DISCOVERY_DIALS, |(id, internet, groups)| async move {
                // At home first; Tailscale only when nothing there answers, then typed addresses.
                for (addrs, typed) in groups.into_iter().zip([false, false, true]) {
                    if self.dial_first(id, &addrs, internet, typed).await {
                        return;
                    }
                }
            })
            .await;
    }

    /// Dials `id` at `addrs`, each a moment after the one before, and keeps the first connection
    /// made. True once the device is connected. Only `id` is accepted, and only as a member:
    /// whoever else has the address now never sees this device's certificate.
    async fn dial_first(&self, id: DeviceId, addrs: &[SocketAddr], internet: bool, typed: bool) -> bool {
        let mut dials = self.dials(id, addrs, internet, typed);
        while let Some(dialed) = dials.next().await {
            let Some((addr, link)) = dialed else { continue };
            return self.keep_dialed(&link, addr).await;
        }
        false
    }

    /// The dials of [`Devices::dial_first`]. They hold the endpoint and not the devices, whose end
    /// closes it, and them with it.
    fn dials(
        &self,
        id: DeviceId,
        addrs: &[SocketAddr],
        internet: bool,
        typed: bool,
    ) -> FuturesUnordered<impl Future<Output = Option<(SocketAddr, QuicLink)>> + Send + 'static + use<>> {
        let member = self.members_only();
        let only: Trust = Arc::new(move |pk: &[u8; 32]| DeviceId::from_public_key(pk) == id && member(pk));
        let (endpoint, nets, log) = (self.endpoint.clone(), self.nets.clone(), self.dial_log.clone());
        one_after_another(addrs, move |addr| {
            let (endpoint, nets, only) = (endpoint.clone(), nets.clone(), only.clone());
            let log = log.clone();
            async move {
                // Asked again now: Tailscale may have gone down since the list was made.
                if !internet && nets.kind(addr.ip()) == NetKind::Public {
                    log.not_dialed(id, addr, typed);
                    return None;
                }
                let dial = endpoint.connect_trusting(addr, only);
                let dialed = tokio::time::timeout(DISCOVERY_DIAL_TIMEOUT, dial).await;
                log.dialed(Some(id), addr, typed, dialed.as_ref().ok());
                Some((addr, dialed.ok()?.ok()?))
            }
        })
    }

    /// The open connections made here, to `only` or to every device.
    fn made_here(&self, only: Option<DeviceId>) -> Vec<QuicLink> {
        let mut links: Vec<QuicLink> = self.links().values().cloned().collect();
        links.extend(self.routed().iter().map(|(l, _)| l.clone()));
        links.retain(|l| l.is_open() && only.is_none_or(|id| l.peer() == id));
        links
    }

    /// The dial back to `id`, which made a connection from `from`; `None` while there is one to it from
    /// here, or when it may not be dialed for this.
    fn dial_back(
        &self,
        id: DeviceId,
        from: SocketAddr,
    ) -> Option<FuturesUnordered<impl Future<Output = Option<(SocketAddr, QuicLink)>> + Send + 'static + use<>>>
    {
        let linked = self.links().get(&id).is_some_and(QuicLink::is_open);
        (!linked && self.addresses.may_dial_back(id, from)).then(|| self.dials(id, &[from], false, false))
    }

    /// Keeps `link`, just made to a saved address, if its device is still a member.
    async fn keep_dialed(&self, link: &QuicLink, addr: SocketAddr) -> bool {
        let Some(link) = self.keep_link(link, self.path_to(addr)).await else {
            return false;
        };
        // On its own, and not for long: a member that answers slowly must not keep the others
        // from being dialed. The next exchange is a minute away.
        let me = self.me.clone();
        tokio::spawn(async move {
            if let Some(d) = me.upgrade() {
                let _ = tokio::time::timeout(FIRST_EXCHANGE, d.exchange_group(&link)).await;
            }
        });
        true
    }

    /// [`Devices::exchange_group`] with every connected member.
    pub async fn exchange_groups(&self) {
        self.note_connected_seen();
        let links: Vec<QuicLink> = self.links().values().cloned().collect();
        for link in links {
            let _ = self.exchange_group(&link).await;
        }
    }

    /// Tells connected members (but `except`) that this device's group changed, so they ask for
    /// the news now rather than at their next exchange.
    fn announce_group(&self, except: Option<DeviceId>) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        for link in self.links().values().filter(|l| Some(l.peer()) != except) {
            let link = link.clone();
            rt.spawn(async move {
                let _ = link.group_changed().await;
            });
        }
    }

    /// Joins the group a paired peer belongs to, replacing this device's own group. The device
    /// joined through is known here (its person checked the words); the group's other members are
    /// new until kept (docs/INTRODUCTIONS.md §3.1).
    pub fn join(&self, ops: &[GroupOp], peer_pk: &[u8; 32]) -> Result<(), String> {
        let joined = GroupOps::bootstrap(ops, peer_pk).map_err(|e| e.to_string())?;
        if !joined.state().trusts_key(&self.key.public()) {
            return Err("That group does not list this computer yet.".into());
        }
        // Before the group is in place: the peer may ask what it is offered as soon as it is in.
        let peer = DeviceId::from_public_key(peer_pk).to_string();
        self.store.lock().start_join(&peer).map_err(|e| e.to_string())?;
        let saved = save_group(&self.group_path, &joined);
        // Not joined: should another device bring the peer in later, it is new here.
        let _ = self.store.lock().end_join(saved.is_ok());
        saved?;
        let left = self.members();
        // In the same group a device can also be missing because the peer hasn't heard of it yet.
        let (same, removed) = {
            let mut g = self.group();
            let same = g.genesis() == joined.genesis();
            *g = joined;
            self.close_untrusted(&g);
            // Members of the group this device left, which the new one never heard of.
            self.endpoint
                .close_accepted(|id| g.state().device(id).is_some(), |_| false);
            (same, g.state().removed().to_vec())
        };
        self.forget_strangers_addresses();
        let members = self.members();
        for gone in left.iter().filter(|m| !members.iter().any(|n| n.id == m.id)) {
            if !same || removed.contains(&gone.id) {
                self.forget_device(gone.id);
            }
        }
        // A new group makes an earlier "you were removed" note moot.
        {
            let s = self.store.lock();
            let _ = s.set_setting(REMOVED_SETTING, "");
            let _ = s.set_setting(WAS_REMOVED_SETTING, "");
        }
        self.removed_by().clear();
        if self.note_members() {
            self.changed();
        }
        Ok(())
    }

    fn links(&self) -> std::sync::MutexGuard<'_, HashMap<DeviceId, QuicLink>> {
        self.links.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn routed(&self) -> std::sync::MutexGuard<'_, Vec<(QuicLink, LinkPath)>> {
        self.routed.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Tests only: the ways folders ask for to reach `id`, and whether with the internet.
    #[doc(hidden)]
    pub fn ways_to(&self, id: &DeviceId) -> Vec<(String, bool)> {
        let ways = self.chosen_ways(&[*id]).into_iter();
        ways.map(|(_, by, far)| (by.as_str().to_owned(), far)).collect()
    }

    /// Tests only: where the usual connection to `id` leads, while it looks open.
    #[doc(hidden)]
    pub fn usual_way_to(&self, id: &DeviceId) -> Option<SocketAddr> {
        let links = self.links();
        links.get(id).filter(|l| l.is_open()).map(QuicLink::remote_addr)
    }

    /// Tests only: ends the usual connection to `id`, as a network that went away would.
    #[doc(hidden)]
    pub fn end_usual_connection(&self, id: &DeviceId) {
        let link = self.links().get(id).cloned();
        if let Some(link) = link {
            link.close();
        }
    }

    /// How many connections are open beside the usual ones, for folders that ask for their own way.
    pub fn further_connections(&self) -> usize {
        self.routed().iter().filter(|(l, _)| l.is_open()).count()
    }

    /// The ways the folders shared with `ids` ask for, other than automatic, and whether the folder
    /// may use the internet. Takes no lock of the group.
    fn chosen_ways(&self, ids: &[DeviceId]) -> Vec<(DeviceId, FindBy, bool)> {
        let s = self.store.lock();
        let mut out: Vec<(DeviceId, FindBy, bool)> = Vec::new();
        for p in s.list_pairs().unwrap_or_default() {
            // A paused one too: a person may still press Sync now. The internet is not used for it.
            let syncs = p.enabled && p.route != wasl_core::Route::Drive;
            if p.find_by.is_automatic() || !syncs || s.share_id(&p.id).ok().flatten().is_none() {
                continue;
            }
            let internet = p.reach == wasl_core::Reach::LanAndInternet && !p.paused;
            for id in ids {
                if !s.share_allows(&p.id, &id.to_string()).unwrap_or(false) {
                    continue;
                }
                // Once for each way, with the internet if any of its folders may use it: they share
                // the connection and the waits, and each asks again what it may use itself.
                match out.iter_mut().find(|(i, by, _)| i == id && *by == p.find_by) {
                    Some((_, _, far)) => *far |= internet,
                    None => out.push((*id, p.find_by.clone(), internet)),
                }
            }
        }
        out
    }

    /// Whether a folder that asks for `by` may use `link`, made over `path`. Without `internet` it
    /// stays on the home network or this device's Tailscale network, as things stand now, and is
    /// not one made through a hole punched in a router.
    fn takes(&self, link: &QuicLink, path: LinkPath, by: &FindBy, internet: bool) -> bool {
        let ip = link.remote_addr().ip();
        let near = self.nets.kind(ip) != NetKind::Public && path != LinkPath::Punched;
        let far = internet && wasl_net::nets::may_leave_home(by);
        (near || far) && self.nets.takes(by, ip)
    }

    /// The open connection to `id` that `by` may use: the one everything else uses if it can.
    fn link_by(&self, id: DeviceId, by: &FindBy, internet: bool) -> Option<QuicLink> {
        // (Statements of their own: `path_of` takes the links lock again.)
        let main = self.links().get(&id).cloned();
        let main = main.map(|l| (l, self.path_of(&id).unwrap_or(LinkPath::Punched)));
        let further: Vec<_> = self
            .routed()
            .iter()
            .filter(|(l, _)| l.peer() == id)
            .cloned()
            .collect();
        main.into_iter()
            .chain(further)
            .find(|(l, path)| l.is_open() && self.takes(l, *path, by, internet))
            .map(|(l, _)| l)
    }

    /// The connection `pair` may sync with `id` over.
    fn link_for(&self, id: DeviceId, pair: &Pair) -> Option<QuicLink> {
        self.link_by(id, &pair.find_by, pair.reach != wasl_core::Reach::Lan)
    }

    /// Keeps `link`, which is not the one everything uses, for the folders that ask for its way and
    /// have no other; closes it when there is none. The caller holds the group locked and saw the
    /// device in it, so a removal closes it like any other.
    fn keep_for_folders(&self, link: &QuicLink, path: LinkPath) {
        let id = link.peer();
        let ways = self.chosen_ways(&[id]);
        let wanted = ways.iter().any(|(_, by, internet)| {
            self.takes(link, path, by, *internet) && self.link_by(id, by, *internet).is_none()
        });
        if !wanted || !link.is_open() {
            link.close();
            return;
        }
        self.tune(link, path);
        self.routed().push((link.clone(), path));
        self.watch_link(link);
    }

    /// Makes a further connection the usual one where a device has no other: everything but one
    /// folder's files goes over the usual one, and the device reads as offline without it. With the
    /// group locked, so that a removal finds the connection in one place or the other.
    fn promote(&self) {
        if self.promote_quietly() {
            self.changed();
        }
    }

    /// [`Devices::promote`]. True if a device is connected again by it.
    fn promote_quietly(&self) -> bool {
        let _g = self.group();
        let mut any = false;
        let mut routed = self.routed();
        routed.retain(|(l, _)| l.is_open());
        let mut links = self.links();
        let mut paths = self.paths.lock().unwrap_or_else(|p| p.into_inner());
        routed.retain(|(link, path)| {
            let id = link.peer();
            if links.get(&id).is_some_and(QuicLink::is_open) {
                return true;
            }
            links.insert(id, link.clone());
            paths.insert(id, *path);
            any = true;
            false
        });
        any
    }

    /// Closes further connections whose way no folder asks for any more.
    fn drop_unasked(&self, ways: &[(DeviceId, FindBy, bool)]) {
        let all = self.routed().clone();
        for (link, path) in all {
            let asked = ways
                .iter()
                .any(|(id, by, internet)| *id == link.peer() && self.takes(&link, path, by, *internet));
            if !asked {
                link.close();
                self.routed().retain(|(l, _)| !l.is_same(&link));
            }
        }
    }

    /// Closes connections to devices no longer in the group (to every device, once this one is
    /// no longer in it).
    fn drop_untrusted(&self) {
        self.close_untrusted(&self.group());
    }

    /// [`Self::drop_untrusted`] with the group already locked, for connections in both directions:
    /// a removed device is cut off now, not at its next request. One that came for a pairing code
    /// and was never a member is refused at its next request instead: the answer that says why the
    /// pairing ended may still be on its way to it. Locks are taken group first, then links.
    fn close_untrusted(&self, g: &GroupOps) {
        let mut members: HashSet<DeviceId> = g.state().devices().iter().map(|d| d.id).collect();
        let here = members.contains(&self.key.id());
        if !here {
            members.clear();
        }
        // Said to those the group removed, by a member only.
        let removed = g.state().removed();
        let close = |link: &QuicLink| {
            if here && removed.contains(&link.peer()) {
                link.close_removed();
            } else {
                link.close();
            }
        };
        self.links().retain(|id, link| {
            let keep = members.contains(id);
            if !keep {
                close(link);
            }
            keep
        });
        self.routed().retain(|(link, _)| {
            let keep = members.contains(&link.peer());
            if !keep {
                close(link);
            }
            keep
        });
        self.endpoint.close_accepted(
            |id| here && (members.contains(id) || !removed.contains(id)),
            |id| here && removed.contains(id),
        );
    }

    /// Whether `pk` belongs to a member of the group.
    pub fn trusts_key(&self, pk: &[u8; 32]) -> bool {
        self.group().state().trusts_key(pk)
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// Keeps a connection made elsewhere (a hole punch), unless one to that device still works,
    /// and compares groups with it.
    pub async fn adopt_link(self: &Arc<Self>, link: QuicLink, path: LinkPath) {
        let Some(link) = self.keep_link(&link, path).await else {
            return;
        };
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let me = self.clone();
            rt.spawn(async move {
                let _ = me.exchange_group(&link).await;
            });
        }
    }

    fn set_path(&self, id: DeviceId, path: LinkPath) {
        self.paths
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id, path);
    }

    /// What this device can spend on compression (docs/COMPRESSION.md §2.3): on a metered network
    /// it asks peers to compress harder; on battery it compresses what it sends only lightly.
    /// Applies to open links at once.
    pub fn set_budget(&self, metered: bool, on_battery: bool) {
        if self.metered.swap(metered, Ordering::Relaxed) != metered {
            // Other addresses are dialed now.
            self.addresses.start_over();
        }
        self.endpoint.set_compression_cap(if on_battery {
            compress::LEVEL_LAN
        } else {
            compress::MAX_LEVEL
        });
        let paths = self.paths.lock().unwrap_or_else(|p| p.into_inner()).clone();
        for (id, link) in self.links().iter() {
            if let Some(path) = paths.get(id) {
                link.set_compression(compression_level(*path, metered));
            }
        }
        for (link, path) in self.routed().iter() {
            link.set_compression(compression_level(*path, metered));
        }
    }

    fn tune(&self, link: &QuicLink, path: LinkPath) {
        link.set_compression(compression_level(path, self.metered.load(Ordering::Relaxed)));
    }

    /// How a connection made straight to `addr` reaches it.
    pub(crate) fn path_to(&self, addr: SocketAddr) -> LinkPath {
        match self.nets.kind(addr.ip()) {
            NetKind::Home => LinkPath::Lan,
            NetKind::Private => LinkPath::Private,
            NetKind::Public => LinkPath::Direct,
        }
    }

    /// How the connection to `id` was made, while it is connected.
    pub fn path_of(&self, id: &DeviceId) -> Option<LinkPath> {
        if !self.links().contains_key(id) {
            return None;
        }
        self.paths
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(id)
            .copied()
    }

    /// Connects to the device at `addr`, an address the person here typed, and keeps the address
    /// for that device: it is dialed again whenever the device is not connected. Returns who it is.
    pub async fn connect(&self, addr: SocketAddr) -> Result<DeviceId, ConnectError> {
        self.look_for_devices();
        self.dial(addr, true).await
    }

    /// Keeps `addr`, which the person here typed and `id` answered at, if that is a member.
    fn keep_typed(&self, id: DeviceId, addr: SocketAddr) {
        // Locked until it is saved, so that no removal comes in between.
        let g = self.group();
        if g.state().device(&id).is_some() {
            self.addresses.note_typed(id, addr);
        }
    }

    /// `addrs`, the addresses of one name, as they are dialed: at home first, then over Tailscale,
    /// then public ones, [`MAX_OF_A_NAME`] in all. A name often gives a computer's public address
    /// before its home ones, and a folder kept to the home network cannot use a link to that.
    fn nearest_first(&self, addrs: &[SocketAddr]) -> Vec<SocketAddr> {
        let mut addrs = addrs.to_vec();
        addrs.sort_by_cached_key(|a| match self.nets.kind(a.ip()) {
            NetKind::Home => 0,
            NetKind::Private => 1,
            NetKind::Public => 2,
        });
        addrs.truncate(MAX_OF_A_NAME);
        addrs
    }

    /// [`Devices::connect`] at whichever of `addrs`, the addresses of one name, answers first, the
    /// nearest begun first: a name may stand for addresses that lead nowhere from here. `None`
    /// without any address.
    pub async fn connect_any(&self, addrs: &[SocketAddr]) -> Option<Result<DeviceId, ConnectError>> {
        self.look_for_devices();
        let addrs = &self.nearest_first(addrs)[..];
        let mut dials = one_after_another(addrs, |addr| async move {
            let dialed = self.endpoint.connect_trusting(addr, self.members_only()).await;
            self.dial_log.dialed(None, addr, true, Some(&dialed));
            (addr, dialed)
        });
        // By the address's place in the list: the last home or Tailscale one's reason is told, or
        // else the last public one's, whichever ended last.
        let mut failed: Option<(usize, ConnectError)> = None;
        while let Some((addr, dialed)) = dials.next().await {
            let e = match dialed {
                Ok(link) => match self.settle(link, addr, true).await {
                    Some(id) => {
                        if self.path_to(addr) == LinkPath::Direct {
                            self.go_on_nearer(id, addrs);
                        }
                        return Some(Ok(id));
                    }
                    None => NOT_IN_GROUP.to_owned().into(),
                },
                Err(e) => self.connect_error(addr, e).await,
            };
            // Any address nearer than a public one says more than that one, which comes last.
            let nearer = usize::from(self.nets.kind(addr.ip()) != NetKind::Public);
            let at = addrs.iter().position(|a| *a == addr).unwrap_or(0) + nearer * MAX_OF_A_NAME;
            failed = Some(match failed {
                Some(before) => telling(before, (at, e)),
                None => (at, e),
            });
        }
        failed.map(|(_, e)| Err(e))
    }

    /// `id` answered at a public address of its name first. Goes on dialing the home and Tailscale
    /// ones among `addrs`: one may only be slow, and a device from before addresses were told does
    /// not tell it. Holds the devices only once one answered: whoever lets go of them wants the port
    /// back.
    fn go_on_nearer(&self, id: DeviceId, addrs: &[SocketAddr]) {
        let mut near = addrs.to_vec();
        near.retain(|a| self.nets.kind(a.ip()) != NetKind::Public);
        let (me, mut dials) = (self.me.clone(), self.dials(id, &near, false, false));
        tokio::spawn(async move {
            while let Some(dialed) = dials.next().await {
                let Some((addr, link)) = dialed else { continue };
                if let Some(d) = me.upgrade() {
                    d.keep_dialed(&link, addr).await;
                }
                return;
            }
        });
    }

    /// Connects to the device at `addr` (it must be in the group), then compares groups with it.
    /// The address is kept when the person here `typed` it. Returns who it is.
    pub(crate) async fn dial(&self, addr: SocketAddr, typed: bool) -> Result<DeviceId, ConnectError> {
        // Members only, whatever pairing is open: a stranger at `addr` is refused before it sees
        // this device's certificate.
        let dialed = self.endpoint.connect_trusting(addr, self.members_only()).await;
        self.dial_log.dialed(None, addr, typed, Some(&dialed));
        let link = match dialed {
            Ok(link) => link,
            Err(e) => return Err(self.connect_error(addr, e).await),
        };
        self.settle(link, addr, typed)
            .await
            .ok_or_else(|| NOT_IN_GROUP.to_owned().into())
    }

    /// Keeps `link`, made to `addr`, and compares groups over the connection that stays. Returns
    /// who it is; `None` if the device is not a member. An address the person here `typed` is kept
    /// first: a link to any other public one may be closed at once ([`Devices::close_beyond_home`]).
    async fn settle(&self, link: QuicLink, addr: SocketAddr, typed: bool) -> Option<DeviceId> {
        if typed {
            self.keep_typed(link.peer(), addr);
        }
        let link = self.keep_link(&link, self.path_to(addr)).await?;
        let _ = tokio::time::timeout(FIRST_EXCHANGE, self.exchange_group(&link)).await;
        if !self.on_lan(&link) {
            // It has told its addresses now: one of them may be at home.
            self.addresses.look_nearer(link.peer());
        }
        Some(link.peer())
    }

    /// A refused connection as the apps get it: a version mismatch is typed, with the device's
    /// name where the group has one, and so is a key refused because a device was reset.
    async fn connect_error(&self, addr: SocketAddr, e: QuicError) -> ConnectError {
        let said = e.to_string();
        match e {
            QuicError::NotTrusted { found, .. } => match self.reset_at(addr, found).await {
                Some((side, device, name)) => {
                    ConnectError::WasReset(Box::new(DeviceWasReset::new(side, device, name, Lang::En)))
                }
                None => ConnectError::Failed(said),
            },
            QuicError::NeedsUpdate { behind, peer } => {
                let name = self.members().into_iter().find(|m| m.id == peer).map(|m| m.name);
                let behind = match behind {
                    wasl_net::proto::Behind::This => UpdateSide::This,
                    wasl_net::proto::Behind::Peer => UpdateSide::Peer,
                };
                ConnectError::NeedsUpdate(Box::new(DeviceNeedsUpdate::new(
                    behind,
                    peer.to_string(),
                    name,
                    Lang::En,
                )))
            }
            QuicError::Removed { .. } => ConnectError::Removed(said),
            _ => ConnectError::Failed(said),
        }
    }

    /// Whether the refused key `found` at `addr` says that a device was reset, and which: a device
    /// this one was grouped with before its own reset, or a member with no working connection
    /// that is known to be at `addr`. A key the group removed is refused as ever, with no such reason.
    async fn reset_at(&self, addr: SocketAddr, found: DeviceId) -> Option<(ResetSide, String, String)> {
        if found == self.key.id() || self.group_removed(&found) {
            return None;
        }
        let id = found.to_string();
        let former = self.store.lock().former_device(&id).ok().flatten();
        if let Some(name) = former {
            return Some((ResetSide::This, id, name));
        }
        let seen = self.store.lock().devices_seen().unwrap_or_default();
        let last_seen = |id: &str| seen.iter().find(|(d, _)| d == id).map(|(_, at)| *at);
        let mut there = self.members();
        there.retain(|m| m.id != self.key.id() && self.addresses.knows(m.id, addr));
        there.sort_by_key(|m| std::cmp::Reverse(last_seen(&m.id.to_string())));
        for m in there {
            // One that stopped without a goodbye looks connected until the link idles out.
            let link = self.links().get(&m.id).cloned();
            match link {
                Some(link) if link.is_open() && link.answers(OLD_LINK_ANSWERS).await => {}
                _ => return Some((ResetSide::Peer, m.id.to_string(), m.name)),
            }
        }
        None
    }

    /// Keeps `link`, just made, if the device is a member, and returns the connection to use. When
    /// one to that device is there already and still works, that one stays and `link` is closed: a
    /// transfer may be running on it. Only a connection beyond the home network gives way to one
    /// on it, which pairs kept to the home network need. `None`, with `link` closed, if the device
    /// is not a member. Checked and kept with the group locked, so a removal taking effect
    /// meanwhile cannot leave the link open.
    ///
    /// Tells the app when this is what makes the device connected (#218): not for a further connection, nor
    /// for one that takes another's place. With no lock held, as the app reads the devices then.
    async fn keep_link(&self, link: &QuicLink, path: LinkPath) -> Option<QuicLink> {
        let (kept, first) = self.keep_link_quietly(link, path).await?;
        if first {
            self.changed();
        }
        Some(kept)
    }

    /// [`Devices::keep_link`], and whether the device had no connection before.
    async fn keep_link_quietly(&self, link: &QuicLink, path: LinkPath) -> Option<(QuicLink, bool)> {
        let id = link.peer();
        let current = || self.links().get(&id).filter(|l| l.is_open()).cloned();
        loop {
            let old = current();
            let stays = match &old {
                Some(old) => {
                    let nearer = matches!(path, LinkPath::Lan | LinkPath::Private) && !self.on_lan(old);
                    !nearer && old.answers(OLD_LINK_ANSWERS).await
                }
                None => false,
            };
            let g = self.group();
            if g.state().device(&id).is_none() {
                link.close();
                return None;
            }
            // The other connection closed, or another was made, while this one waited: look again.
            let unchanged = match (&old, current()) {
                (Some(old), Some(now)) => old.is_same(&now),
                (None, None) => true,
                _ => false,
            };
            if !unchanged {
                continue;
            }
            self.addresses.linked(id);
            self.addresses.found(id);
            let first = old.is_none();
            if let Some(old) = old.filter(|_| stays) {
                self.keep_for_folders(link, path);
                self.note_seen(&g, id);
                return Some((old, false));
            }
            self.set_path(id, path);
            self.tune(link, path);
            if let Some(old) = self.links().insert(id, link.clone()) {
                old.close();
            }
            self.note_seen(&g, id);
            if path != LinkPath::Punched {
                self.addresses.note_worked(id, link.remote_addr());
            }
            self.watch_link(link);
            return Some((link.clone(), first));
        }
    }

    /// Notes that `id` was reachable just now, for "last seen" (issue #32).
    fn note_seen(&self, g: &GroupOps, id: DeviceId) {
        keep_about(g, &self.store, id, |s| {
            let _ = s.note_device_seen(&id.to_string(), now_ms());
        });
    }

    /// Notes the time for every connected device: what a device last seen is read from.
    fn note_connected_seen(&self) {
        for id in self.connected() {
            self.note_seen(&self.group(), id);
        }
    }

    /// Tells and reads what waited for a connection to the device ([`news::follow_news`]). When
    /// `link` closes, notes the device as seen until now, drops the link and tells the app, so
    /// a device that went away is shown as offline at once and not at the next check.
    fn watch_link(&self, link: &QuicLink) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let _ = self.looks.send(news::Look::Connected(link.peer()));
        let (me, link) = (self.me.clone(), link.clone());
        rt.spawn(async move {
            link.closed().await;
            let Some(d) = me.upgrade() else { return };
            d.note_seen(&d.group(), link.peer());
            d.note_refused_by_closing(&link);
            if link.closed_as_removed() {
                d.heard_removed(link.peer());
            }
            d.addresses.linked(link.peer());
            d.links().retain(|_, l| l.is_open());
            let id = link.peer();
            d.routed().retain(|(l, _)| l.is_open());
            let further = d.routed().iter().any(|(l, _)| l.peer() == id);
            if further && !d.links().contains_key(&id) {
                // The automatic way first; then the other takes its place ([`Devices::redial`]).
                d.addresses.lost_usual(id);
            }
            if !further && !d.links().contains_key(&id) {
                d.service.runs().gone(id);
                // One that removed this device is not waiting for it.
                if !link.closed_as_removed() {
                    d.addresses.lost(id);
                }
            }
            d.changed();
        });
    }

    /// Tries the addresses of a device found on the LAN, each with a short handshake timeout,
    /// until one is a member. Only LAN addresses are dialed: not one of Tailscale's while it is off
    /// here, which leads out to the internet. Anyone on the network can announce one, again and
    /// again, and a link beyond home starts a round of dials ([`AddressBook::look_nearer`]).
    /// Returns who it is.
    pub async fn connect_found(&self, addrs: &[SocketAddr]) -> Option<DeviceId> {
        for addr in wasl_net::discover::lan_addrs(addrs.iter().copied()) {
            if self.nets.kind(addr.ip()) == NetKind::Public {
                continue;
            }
            let dial = self.endpoint.connect_trusting(addr, self.members_only());
            let dialed = tokio::time::timeout(DISCOVERY_DIAL_TIMEOUT, dial).await;
            self.dial_log.dialed(None, addr, false, dialed.as_ref().ok());
            if let Ok(Ok(link)) = dialed
                && let Some(id) = self.settle(link, addr, false).await
            {
                return Some(id);
            }
        }
        None
    }

    /// Whether `link` stays on the home network or this device's Tailscale network: made to such
    /// an address, as things stand now, and not through a hole punched in a router. What a pair
    /// that isn't allowed on the internet may use.
    fn on_lan(&self, link: &QuicLink) -> bool {
        self.nets.kind(link.remote_addr().ip()) != NetKind::Public
            && !matches!(self.path_of(&link.peer()), None | Some(LinkPath::Punched))
    }

    /// Closes the connections, made from either side, whose other end is at a public address,
    /// except at one the person here typed. For when no pair may use the internet any more.
    fn close_beyond_home(&self) {
        let beyond = |id: DeviceId, addr: SocketAddr| {
            self.nets.kind(addr.ip()) == NetKind::Public && !self.addresses.typed(id, addr)
        };
        let links: Vec<QuicLink> = self.links().values().cloned().collect();
        for link in links.iter().filter(|l| beyond(l.peer(), l.remote_addr())) {
            link.close_for_other_way(&self.kept_from(link.peer(), link.remote_addr()));
        }
        self.endpoint
            .close_accepted_from(beyond, |peer, from| self.kept_from(peer, from));
    }

    /// The folders that sync with `peer`, by the rule that decides whom each is served to, but not
    /// the way it comes from `from`: a person chose another one here.
    fn kept_from(&self, peer: DeviceId, from: SocketAddr) -> Vec<ShareId> {
        let s = self.store.lock();
        let pairs = s.list_pairs().unwrap_or_default();
        let served = pairs
            .iter()
            .filter(|p| syncs(p) && !self.nets.answers(&p.find_by, from.ip()))
            .filter(|p| s.share_allows(&p.id, &peer.to_string()).unwrap_or(false));
        served
            .filter_map(|p| ShareId::from_hex(&s.share_id(&p.id).ok()??))
            .collect()
    }

    /// Devices connected now.
    pub fn connected(&self) -> Vec<DeviceId> {
        self.links()
            .iter()
            .filter(|(_, l)| l.is_open())
            .map(|(id, _)| *id)
            .collect()
    }

    /// Announces this device and looks for others on the home network, until the devices are closed.
    pub(crate) fn start_discovery(self: &Arc<Self>, finder: Finder) {
        self.set_discovery(Discovery::Starting);
        // Here, not in the task: a pairing may be looked for right after this.
        let seen = self.restart_discovery(&finder);
        let task = tokio::spawn(follow_discovery(Arc::downgrade(self), finder, seen));
        self.tasks().push(task);
    }

    pub(crate) fn lan(&self) -> std::sync::MutexGuard<'_, LanSlot> {
        self.lan.lock().unwrap_or_else(|p| p.into_inner())
    }

    #[cfg(test)]
    pub(crate) fn service(&self) -> Arc<DeviceService> {
        self.service.clone()
    }

    /// Whether a pairing code is open here.
    pub(crate) fn pairing_open(&self) -> bool {
        self.pairing.lock().unwrap_or_else(|p| p.into_inner()).is_some()
    }

    /// Whether this device hears its own announcement on its home networks now. Not whether others do.
    pub fn discovery(&self) -> Discovery {
        self.service.runs().discovery()
    }

    /// Discovery is this now: for the diagnostics, and a line in the log when it changed.
    pub(crate) fn set_discovery(&self, now: Discovery) {
        let runs = self.service.runs();
        if runs.discovery() == now {
            return;
        }
        runs.set_discovery(now);
        if let Some(log) = self.store.lock().log() {
            log.event("discovery", &[("state", LogValue::Word(now.word()))]);
        }
    }

    /// Runs one pair with the connected devices: records local changes, pulls from every device
    /// that shares the pair, and tells them when something changed here.
    /// `trigger` is what started the run, as its history row says; one the person didn't start waits
    /// for the folder's conditions ([`Devices::set_device_state`]).
    pub async fn sync_pair(&self, pair: &Pair, trigger: Trigger) -> RunOutcome {
        if trigger == Trigger::Manual {
            self.look_for_devices();
        }
        // Before the preview's approval is used up below.
        if let Some(held) = self.held_by_conditions(pair, trigger) {
            self.look_if_back(pair).await;
            return held;
        }
        if let Some(held) = self.held_for_preview(pair) {
            return held;
        }
        if trigger.manual() {
            self.note_asked(&pair.id);
        }
        {
            let mut running = self.running.lock().unwrap_or_else(|p| p.into_inner());
            if !running.insert(pair.id.clone()) {
                // A run is on: it runs once more when it finishes.
                self.again
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(pair.id.clone());
                return outcome(RunStatus::Skipped, Some("Already syncing with devices".into()));
            }
        }
        // Frees the pair's `running` place however this call ends, also when its caller drops it
        // while it waits for the lock below.
        let mut place = RunningPlace {
            running: &self.running,
            asked: &self.asked,
            unfinished: false,
            id: &pair.id,
        };
        // From here on it can be stopped.
        let run = Arc::new(self.service.runs().begin(&pair.id, trigger.manual()));
        // The pair's lock, shared with Drive sync: this run waits its turn behind a Drive run of
        // the same folder, and reports "already syncing" if that run outlasts the wait. Held
        // until the run ends, however it ends.
        let locks = self.pair_locks();
        let Some(turn) = run
            .unless_stopped(locks.acquire_within(&pair.id, LOCK_WAIT))
            .await
        else {
            return self.stopped(pair);
        };
        let Some(_pair_lock) = turn else {
            place.unfinished = true;
            return outcome(RunStatus::Skipped, Some("Already syncing".into()));
        };
        // Again under the lock: the wait may have been long, and the phone has left its Wi-Fi. Sync
        // now pressed meanwhile was left to this run, which then goes on for it.
        let mut by_hand = trigger.manual() || self.asked_lately(&pair.id);
        if !by_hand && let Some(held) = self.held_by_conditions(pair, trigger) {
            self.look_if_back(pair).await;
            return held;
        }
        // An offer accepted onto this pair meanwhile holds it.
        if let Some(held) = self.held_for_preview(pair) {
            return held;
        }
        // News of the group first, so a device removed elsewhere gets nothing from this run.
        if run.unless_stopped(self.exchange_groups()).await.is_none() {
            return self.stopped(pair);
        }
        let started = std::time::Instant::now();
        self.note("devices.start", &pair.id, &[]);
        let mut result = outcome(RunStatus::Skipped, None);
        let (mut ignored, mut left);
        let mut rest = Rest::default();
        let mut now = self.as_saved(pair);
        let mut dropped = false;
        loop {
            let round = self.sync_once(&now, &mut rest, &run).await;
            (ignored, left) = (round.1, round.2);
            // A round with nobody to sync with takes nothing back from those before it.
            if round.0.status != RunStatus::Skipped || result.status == RunStatus::Skipped {
                result = round.0;
            }
            let more = self
                .again
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&pair.id);
            if run.is_stopped() {
                result = self.stopped(pair);
                result.summary = Some(rest.summary.clone());
                // The person stopped it: nothing goes on by itself.
                (rest.waits, rest.more, rest.held) = (false, false, false);
                break;
            }
            if !more && !left {
                break;
            }
            // Another round for what came meanwhile is automatic again, unless the person asked.
            by_hand |= self.asked_lately(&pair.id);
            if !by_hand && self.held_by_conditions(pair, trigger).is_some() {
                dropped = true;
                break;
            }
            now = if left {
                self.new_way(pair).await
            } else {
                self.as_saved(pair)
            };
            if !syncs(&now) {
                break;
            }
        }
        if result.summary.is_none() && result.status == RunStatus::Failed {
            result.summary = Some(rest.summary.clone());
        }
        // While the Drive side waits this is the pair's whole run.
        let whole = pair.route == wasl_core::Route::Devices || pair.status.only_drive_waits();
        if whole {
            // One thing brings the folder back: the retry policy for a passing cause, else this.
            let planned =
                result.status == RunStatus::Partial && result.error_kind.is_some_and(ErrorKind::transient);
            let cut = rest.failed.values().any(|(kind, _)| kind.transient());
            rest.waits = !planned && !run.is_stopped() && (rest.waits || cut);
        }
        if by_hand && !run.is_stopped() {
            let alone = result.message.as_deref().is_some_and(found_nobody);
            let broke_off = result.error_kind.is_some_and(ErrorKind::transient);
            place.unfinished = alone || broke_off || rest.waits || rest.more;
            // Not for a file that waits to be read: that can go on for good.
            if rest.more || (broke_off && rest.moved) {
                self.note_asked(&pair.id);
            }
        }
        if rest.lacks || !rest.synced_with.is_empty() {
            self.service.runs().note_lacking(&pair.id, rest.lacks);
        }
        // Drive isn't asked on and on for a file a device has.
        rest.held &= whole;
        self.run_again_for(&pair.id, &rest);
        if rest.more
            && let Some(run) = Arc::into_inner(run)
        {
            run.goes_on();
        }
        // Also when no device answered: the scan alone may have changed what the folder holds.
        let _ = self.store.lock().store_folder_bytes(&pair.id);
        let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.note(
            "devices.end",
            &pair.id,
            &[
                ("status", LogValue::Word(result.status.as_str())),
                ("ms", LogValue::Num(ms)),
            ],
        );
        if whole {
            self.record(pair, &result, &rest, ignored, trigger, started.elapsed());
        }
        if dropped {
            // The round that was left out is due as soon as the conditions allow it.
            let s = self.store.lock();
            if let Ok(Some(now)) = s.get_pair(&pair.id) {
                let mut st = now.status;
                st.last_run_at = None;
                let _ = s.set_pair_status(&pair.id, &st);
            }
        }
        result
    }

    /// A stopped run's outcome. An answer it didn't come to ends with it: the question is there again, and
    /// no later run deletes anything for a yes the person took back.
    fn stopped(&self, pair: &Pair) -> RunOutcome {
        self.conditions.note_by_hand(&pair.id, false);
        let s = self.store.lock();
        if s.take_answers_back(&pair.id).unwrap_or(false) {
            let _ = wasl_engine::settle_stop(&s, pair, &PlanSummary::default(), SystemClock.now_ms());
        }
        outcome(RunStatus::Cancelled, Some(wasl_engine::STOPPED.into()))
    }

    /// What a run left goes on by itself: at once when a device had more than one pull reads, else
    /// after a pause that doubles for as long as nothing arrives. After [`RETRY_PAUSES`] only the
    /// folder's interval is left, so something that can't go on doesn't keep the device busy
    /// ([`own_pause`]).
    fn run_again_for(&self, pair_id: &str, rest: &Rest) {
        let at = {
            let mut retries = self.retries.lock().unwrap_or_else(|p| p.into_inner());
            if !rest.waits && !rest.more {
                retries.remove(pair_id);
                return;
            }
            let tries = retries
                .get(pair_id)
                .filter(|_| !rest.moved)
                .map_or(0, |r| r.tries);
            let pause = match (rest.more, own_pause(tries, rest.held)) {
                (true, _) => Duration::ZERO,
                (false, Some(pause)) => pause,
                (false, None) => return,
            };
            let at = tokio::time::Instant::now() + pause;
            retries.insert(pair_id.to_owned(), Retry { tries: tries + 1, at });
            at
        };
        let (retries, run_pair, id) = (self.retries.clone(), self.run_pair.clone(), pair_id.to_owned());
        tokio::spawn(async move {
            tokio::time::sleep_until(at).await;
            // A run since then has its own say.
            let still = |r: &Retry| r.at == at;
            if retries
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&id)
                .is_some_and(still)
            {
                let _ = run_pair.send(id);
            }
        });
    }

    /// `pair` as it is saved now: each round of a run starts from that.
    fn as_saved(&self, pair: &Pair) -> Pair {
        let stored = self.store.lock().get_pair(&pair.id).ok().flatten();
        stored.unwrap_or_else(|| pair.clone())
    }

    /// Waits a moment for a connection `pair` may use, after its person chose another way in the
    /// middle of a run: it is looked for from the moment that was saved. Returns the pair as it is
    /// saved by then: the person may choose again, or take the choice back, meanwhile.
    async fn new_way(&self, pair: &Pair) -> Pair {
        let until = tokio::time::Instant::now() + NEW_WAY_WAIT;
        loop {
            let now = self.as_saved(pair);
            if !syncs(&now) || !self.links_for(&now).is_empty() || tokio::time::Instant::now() >= until {
                return now;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// A new pair waits for its preview with devices too: nothing moves until the person starts it
    /// (docs/INTRODUCTIONS.md §2, "Nothing syncs before that"). Read from the store, not `pair`:
    /// starting from the preview clears the hold after the caller loaded the pair. Starting a
    /// devices-only pair (`approve_once`) lifts its hold here; a Drive-and-devices pair's approval
    /// is the Drive run's to use, so it is only checked (review of #28: an offer accepted on the
    /// phone synced files before its preview). A pair whose Drive side alone waits goes on here.
    fn held_for_preview(&self, pair: &Pair) -> Option<RunOutcome> {
        let s = self.store.lock();
        // The route too: Drive may have been added since the caller loaded the pair, and then the
        // approval is the Drive run's.
        let now = s.get_pair(&pair.id).ok().flatten()?;
        let (route, mut st) = (now.route, now.status);
        if !st.hold_for_preview || st.only_drive_waits() {
            return None;
        }
        if !st.approve_once {
            return Some(outcome(
                RunStatus::Skipped,
                Some(wasl_engine::HOLD_MESSAGE.into()),
            ));
        }
        if route == wasl_core::Route::Devices {
            // An unshared pair has nothing to preview: the hold stays, and the approval is
            // used up, so the first run after sharing waits for a fresh preview (#94).
            let shared = match s.share_id(&pair.id) {
                Ok(id) => id.is_some(),
                Err(e) => return Some(outcome(RunStatus::Skipped, Some(e.to_string()))),
            };
            if shared {
                st.hold_for_preview = false;
            }
            st.approve_once = false;
            if let Err(e) = s.set_pair_status(&pair.id, &st) {
                return Some(outcome(RunStatus::Skipped, Some(e.to_string())));
            }
            if !shared {
                return Some(outcome(RunStatus::Skipped, Some(NOT_SHARED.into())));
            }
            // Once, as the hold goes: nothing of the folder was given before, and the others wait for it also
            // when it is empty here.
            let _ = s.note_news(&pair.id);
        }
        None
    }

    /// A line in the log about a pair's device sync.
    fn note(&self, what: &'static str, pair_id: &str, more: &[(&'static str, LogValue)]) {
        if let Some(log) = self.store.lock().log() {
            let mut fields = vec![("folder", LogValue::folder(pair_id))];
            fields.extend_from_slice(more);
            log.event(what, &fields);
        }
    }

    /// The name of the other device that has the pair's folder, if it is one and no more.
    fn only_other_device(&self, pair: &Pair) -> Option<String> {
        let me = self.key.id();
        let others = self.members().into_iter().filter(|d| d.id != me);
        let s = self.store.lock();
        let mut with = others.filter(|d| s.share_allows(&pair.id, &d.id.to_string()).unwrap_or(true));
        let one = with.next()?;
        with.next().is_none().then_some(one.name)
    }

    /// A pair synced only with devices records its runs like a Drive pair (a Drive-and-devices
    /// pair's status comes from its Drive run).
    fn record(
        &self,
        pair: &Pair,
        outcome: &RunOutcome,
        rest: &Rest,
        ignored: u32,
        trigger: Trigger,
        took: Duration,
    ) {
        let skipped = outcome.status == RunStatus::Skipped;
        if skipped {
            if outcome.message.as_deref().is_some_and(found_nobody) {
                // It read the folder before it looked for a device.
                let _ = self.store.lock().folder_is_back(&pair.id);
                self.nobody_to_retry_with(pair, |k| k != ErrorKind::Other);
            }
            // What its scan recorded is counted now or never: no later run finds it changed again.
            if rest.changed_here == 0 {
                return;
            }
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64);
        let mut s = self.store.lock();
        let Ok(Some(current)) = s.get_pair(&pair.id) else {
            return;
        };
        // A row in the history, like a Drive run's (#148).
        static RUNS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let run_id = format!("dev-{now:x}-{:x}", RUNS.fetch_add(1, Ordering::Relaxed));
        let mut stats = outcome
            .summary
            .as_ref()
            .map_or_else(RunStats::default, |m| RunStats {
                uploaded: m.uploads,
                downloaded: m.downloads,
                deleted_local: m.delete_local,
                conflicts: m.conflicts,
                bytes_down: m.download_bytes,
                ..RunStats::default()
            });
        stats.ignored = ignored;
        let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        stats.renamed = count(rest.renamed + rest.moved_there);
        stats.downloaded = stats.downloaded.saturating_sub(count(rest.moved_there));
        stats.deleted_local = stats.deleted_local.saturating_sub(count(rest.moved_there));
        stats.folders = count(rest.folders);
        stats.changed_here = count(rest.changed_here);
        stats.waiting = count(rest.waiting());
        stats.files_unlisted = count(rest.files.unlisted());
        let began = now - i64::try_from(took.as_millis()).unwrap_or(0);
        if s.start_run(&run_id, &pair.id, trigger.as_str(), began).is_ok() {
            let left_out = rest.clashes.iter().take(MAX_CLASH_EVENTS).map(|name| RunEvent {
                at: now,
                level: EventLevel::Warn,
                action: wasl_proto::words::EVENT_NAME_CLASH.into(),
                key: Some(name.clone()),
                message: wasl_proto::words::names_clash_message(std::slice::from_ref(name)),
                detail: None,
                bytes: 0,
                words: None,
                from_device: None,
                moved_from: None,
            });
            let kept: HashSet<&str> = rest
                .kept_both
                .iter()
                .take(MAX_CLASH_EVENTS)
                .map(String::as_str)
                .collect();
            let kept_both = rest.kept_both.iter().take(MAX_CLASH_EVENTS).map(|key| RunEvent {
                at: now,
                level: EventLevel::Warn,
                action: wasl_proto::words::EVENT_KEPT_BOTH.into(),
                key: Some(key.clone()),
                message: "Changed on two devices. Both versions are kept.".into(),
                detail: None,
                bytes: 0,
                words: None,
                from_device: None,
                moved_from: None,
            });
            // A file kept twice has its line already.
            let files = rest
                .files
                .rows()
                .into_iter()
                .filter(|(key, _)| !kept.contains(key));
            let files = files.map(|(key, f)| RunEvent {
                at: now,
                level: EventLevel::Info,
                action: f.action.as_str().into(),
                key: Some(key.to_owned()),
                message: file_message(f.action).into(),
                detail: None,
                bytes: f.bytes,
                words: None,
                from_device: f.from_device,
                moved_from: f.moved_from,
            });
            // What needs the person first, on its own: the list of files can't take it along when it fails.
            let _ = s.append_events(&run_id, &left_out.chain(kept_both).collect::<Vec<_>>());
            let _ = s.append_events(&run_id, &files.collect::<Vec<_>>());
            let failure = outcome.error_kind.filter(|_| outcome.status == RunStatus::Failed);
            let _ = s.finish_run_with_kind(
                &run_id,
                outcome.status,
                &stats,
                outcome.message.as_deref(),
                failure,
                now,
            );
        }
        // Only the row: the folder's status stays as a run that was skipped leaves it.
        if skipped {
            return;
        }
        let mut st = current.status;
        let passing = |kind: Option<ErrorKind>| kind.is_some_and(ErrorKind::transient);
        let both_pass = passing(st.last_error_kind) && passing(outcome.error_kind);
        let same_sort = both_pass || st.last_error_kind == outcome.error_kind;
        // Started before the pause was over: not one of the tries, and the pause goes on. "Sync now"
        // is one for a device that broke off, but nobody's file closes by asking often.
        let early = outcome.status == RunStatus::Partial
            && same_sort
            && !(both_pass && trigger == Trigger::Manual)
            && RetryPolicy::DEFAULT.in_part_until(&st).is_some_and(|at| now < at);
        if !early {
            st.last_run_at = Some(now);
        }
        st.last_status = Some(outcome.status);
        if outcome.status == RunStatus::Success {
            if rest.given {
                st.last_success_at = Some(now);
            }
            st.last_error = None;
            st.last_error_kind = None;
            st.consecutive_failures = 0;
        } else if outcome.status == RunStatus::Blocked {
            // The question is kept with the folder. Names that clash wait beside it.
            let clash = |m: &String| wasl_proto::words::names_clash(m).is_some();
            if !rest.clashes.is_empty() {
                st.last_error = Some(wasl_engine::same_names_note(&rest.clashes));
                st.last_error_kind = Some(ErrorKind::Other);
            } else if !rest.synced_with.is_empty()
                && rest.failed.is_empty()
                && st.last_error.as_ref().is_some_and(clash)
            {
                // Only a run that saw the other device's names can tell that it is over.
                (st.last_error, st.last_error_kind) = (None, None);
            }
        } else {
            if rest.only_clashes && rest.given {
                // The other files are in step, and the folder says so.
                st.last_success_at = Some(now);
            }
            st.last_error = outcome.message.clone();
            st.last_error_kind = outcome.error_kind;
            st.consecutive_failures = match (early, same_sort) {
                (true, _) => st.consecutive_failures,
                (false, true) => st.consecutive_failures.saturating_add(1),
                (false, false) => 1,
            };
        }
        let _ = s.set_pair_status(&pair.id, &st);
    }

    /// The last run left something, and now every device is gone: there is nobody to try again with,
    /// and nobody who has the version a held file waits for. The folder waits for the device, as its
    /// status says, and is due again at once, so it runs soon after one is back. So does one its own
    /// conditions hold now. Only a last run whose cause is one of `which`.
    fn nobody_to_retry_with(&self, pair: &Pair, which: fn(ErrorKind) -> bool) {
        let s = self.store.lock();
        let Ok(Some(current)) = s.get_pair(&pair.id) else {
            return;
        };
        let mut st = current.status;
        let named = st.last_error_kind.is_some_and(which);
        if named && st.last_status == Some(RunStatus::Partial) {
            st.last_run_at = None;
            st.last_status = Some(RunStatus::Skipped);
            st.last_error = None;
            st.last_error_kind = None;
            st.consecutive_failures = 0;
            let _ = s.set_pair_status(&pair.id, &st);
        }
    }

    /// The member at the other end of `link` leaves the folder out of what it shares: asks whether
    /// that is only for the way this device asked, keeps the answer for the folder's status and
    /// returns it. A connection it closed can say so too. A member on an earlier version doesn't
    /// know the question, and nothing is said: `None`, as when it doesn't answer.
    async fn ask_other_way(&self, link: &RunLink<'_>, share: ShareId, pair: &Pair) -> Option<bool> {
        let answer = match link.link.other_way(share).await {
            Ok(answer) => Some(answer),
            Err(_) => link.link.closed_for_other_way(share).then_some(true),
        };
        let refused = answer == Some(true);
        let key = (pair.id.clone(), link.peer());
        let new = if refused {
            self.refused_by().insert(key, pair.find_by.clone()).is_none()
        } else {
            self.refused_by().remove(&key).is_some()
        };
        // Over the internet it leaves out a folder kept to the home network, which it may well have.
        if refused {
            self.note_has(share, link.peer(), true);
        } else if answer == Some(false) && self.on_lan(&link.link) {
            self.note_has(share, link.peer(), false);
        }
        if new {
            self.changed();
        }
        answer
    }

    /// Notes whether `peer` said it syncs the folder with this device, for the folder's status.
    fn note_has(&self, share: ShareId, peer: DeviceId, has: bool) {
        if self.without.note(share, peer, !has) {
            self.changed();
        }
    }

    /// Keeps what the other device said when it closed `link`: which folders it serves another way.
    /// Nothing need be running here, and nobody can be asked any more. A folder that has another
    /// connection to that device goes on over it.
    fn note_refused_by_closing(&self, link: &QuicLink) {
        let ip = link.remote_addr().ip();
        let refused: Vec<Pair> = {
            let s = self.store.lock();
            let named = |id: &str| {
                let share = ShareId::from_hex(&s.share_id(id).ok()??)?;
                link.closed_for_other_way(share).then_some(())
            };
            let pairs = s.list_pairs().unwrap_or_default().into_iter();
            let went = |p: &Pair| {
                let far = p.reach != wasl_core::Reach::Lan || self.nets.kind(ip) != NetKind::Public;
                syncs(p) && far && self.nets.takes(&p.find_by, ip)
            };
            pairs.filter(|p| went(p) && named(&p.id).is_some()).collect()
        };
        for p in refused {
            if self.link_for(link.peer(), &p).is_none() {
                self.refused_by().insert((p.id, link.peer()), p.find_by);
            }
        }
    }

    /// The connected devices this pair syncs with.
    fn links_for(&self, pair: &Pair) -> Vec<QuicLink> {
        let members: HashSet<DeviceId> = self.members().iter().map(|m| m.id).collect();
        // A pair kept to the LAN is never synced over a link beyond it (security review 2026-10,
        // FR-N11), nor one whose devices are to find each other one way over another.
        let links: Vec<QuicLink> = members.iter().filter_map(|id| self.link_for(*id, pair)).collect();
        // Only the devices this pair is shared with here, by the rule that decides whom it is
        // served to (docs/INTRODUCTIONS.md §3.2): nothing is taken from, or announced to, a
        // device off its list or still new here (security review 2026-10).
        let s = self.store.lock();
        links
            .into_iter()
            .filter(|l| s.share_allows(&pair.id, &l.peer().to_string()).unwrap_or(false))
            .collect()
    }

    /// What the pair's next sync with the connected devices would do: this folder is scanned and
    /// compared with what each device that shares the pair reports. No file is moved, changed or
    /// asked for. Refused with [`EngineError::Said`] when there is no device to compare with yet
    /// (`wait.*`) or there won't be until something is changed (`refused.*`, or `folder.refused_way`
    /// as the folder says it when the other device shares it only another way).
    pub async fn preview(&self, pair: &Pair) -> wasl_engine::Result<Preview> {
        let watch = PreviewWatch::new(&pair.id, Arc::default(), None);
        self.preview_watched(pair, &watch).await
    }

    /// [`Devices::preview`] with its step and files read told to `watch`, whose stop ends it.
    pub async fn preview_watched(&self, pair: &Pair, watch: &PreviewWatch) -> wasl_engine::Result<Preview> {
        let refused = |key| EngineError::said(key, Values::default());
        let share = self
            .store
            .lock()
            .share_id(&pair.id)?
            .ok_or_else(|| refused("refused.not_shared"))?;
        let share = ShareId::from_hex(&share).ok_or_else(|| refused("refused.share_code_damaged"))?;
        let stop = watch.cancel_token().clone();
        let locks = self.pair_locks();
        let lock = tokio::select! {
            l = locks.acquire_within(&pair.id, LOCK_WAIT) => l,
            () = stop.cancelled() => return Err(EngineError::Cancelled),
        };
        let Some(pair_lock) = lock else {
            return Err(EngineError::said(
                "wait.already_syncing",
                Values::default().folder(&pair.name),
            ));
        };
        let sync = DeviceSync::new(
            self.store.clone(),
            (self.open_folder)(pair)?,
            pair.clone(),
            share,
            self.key.id(),
            Arc::new(SystemClock),
        );
        // The scan keeps the lock too: a caller that drops this preview doesn't free the pair while
        // its files are still being read.
        let pair_lock = Arc::new(pair_lock);
        let (mut scanned, mut cut) = (false, 0);
        let mut unread = Vec::new();
        let (mut preview, silent, waiting) = loop {
            // As in a run: the way chosen by now, and the devices that share the pair for it.
            let (now, left) = (self.as_saved(pair), AtomicBool::new(false));
            let links = tokio::select! {
                l = self.links_sharing(&now, share, &left) => l?,
                () = stop.cancelled() => return Err(EngineError::Cancelled),
            };
            if !scanned {
                unread = sync.scan_watched(watch, pair_lock.clone()).await?.unread_notes();
                watch.enter(Phase::ListingRemote);
                scanned = true;
            }
            let peers: Vec<&dyn PeerLink> = links.iter().map(|l| l as &dyn PeerLink).collect();
            let heard = async {
                let e = match sync.preview(&peers).await {
                    Ok(done) => return Ok(Some(done)),
                    Err(e) => e,
                };
                // Cut short by a choice on either side: once more, with those that share it now.
                for link in &links {
                    if link.left() {
                        return Ok(None);
                    }
                    if link.leaves_out(share).await {
                        self.ask_other_way(link, share, &now).await;
                        return Ok(None);
                    }
                }
                // Left, and the choice taken back since.
                if left.load(Ordering::Relaxed) {
                    return Ok(None);
                }
                let failed = links.iter().find(|l| l.failed.load(Ordering::Relaxed));
                let Some(link) = failed else {
                    // What a device sent made no sense; which one isn't known.
                    let all: Vec<DeviceId> = links.iter().map(|l| l.peer()).collect();
                    return Err(match e {
                        EngineError::Integrity(_) => self.no_answer(&all, pair),
                        e => e,
                    });
                };
                // Its connection broke: once more over another, or with the other devices.
                if !link.link.is_open() && cut < PREVIEW_CUTS {
                    return Ok(None);
                }
                Err(self.no_answer(&[link.peer()], pair))
            };
            let heard = tokio::select! {
                h = heard => h?,
                () = stop.cancelled() => return Err(EngineError::Cancelled),
            };
            if let Some(done) = heard {
                break done;
            }
            cut += 1;
        };
        for note in unread {
            preview.plan.summary.warn(note.clone());
            preview.notes.push(note.text);
            preview.note_words.push(note.words);
        }
        let files = preview.plan.summary.local_files;
        // Read now: this folder may have been started while it was compared.
        let status = self.store.lock().get_pair(&pair.id)?.map(|p| p.status);
        let held_here = status.is_some_and(|s| s.hold_for_preview && !s.approve_once);
        if files > 0 || !waiting.is_empty() {
            for m in self.members().iter() {
                let note = if waiting.contains(&m.id) && self.held_there.contains(share, m.id) {
                    Note::new(
                        "wait.conditions_there",
                        Values::default().device(&m.name),
                        format!(
                            "{} waits until this folder's conditions there are met, such as Wi-Fi or charging, so its files aren't listed here yet.",
                            m.name
                        ),
                    )
                } else if waiting.contains(&m.id) && files == 0 {
                    Note::new(
                        "wait.not_started_there",
                        Values::default().device(&m.name),
                        format!(
                            "{0} hasn't started this folder yet, so its files aren't listed here. Start the folder on {0} too.",
                            m.name
                        ),
                    )
                } else if waiting.contains(&m.id) {
                    let here = match files {
                        1 => "the one file here isn't compared with it".to_owned(),
                        n => format!("the {n} files here aren't compared with it"),
                    };
                    let (key, start) = if held_here {
                        ("wait.not_compared_yet", "either device first".to_owned())
                    } else {
                        ("wait.start_on_that_device", m.name.clone())
                    };
                    Note::new(
                        key,
                        Values::default().device(&m.name).count(files.into()),
                        format!(
                            "{} still waits for its preview of this folder, so {here} yet. Files that are the same on both aren't copied again. Start the folder on {start}.",
                            m.name
                        ),
                    )
                } else if files > 0 && silent.contains(&m.id) {
                    Note::new(
                        "wait.start_there_first",
                        Values::default().device(&m.name),
                        format!(
                            "{} reports no files in this folder yet. If the folder waits for its preview there, start it there first, then look here again.",
                            m.name
                        ),
                    )
                } else {
                    continue;
                };
                preview.plan.summary.warnings.push(note.text.clone());
                preview.plan.summary.warning_words.push(note.words.clone());
                preview.notes.push(note.text);
                preview.note_words.push(note.words);
            }
        }
        Ok(preview)
    }

    /// Why there is no preview of `pair`: these devices couldn't be compared with.
    fn no_answer(&self, of: &[DeviceId], pair: &Pair) -> EngineError {
        EngineError::said("wait.device_no_answer", self.names_of(of).folder(&pair.name))
    }

    /// The names of these devices, for a sentence.
    fn names_of(&self, of: &[DeviceId]) -> Values {
        let members = self.members();
        let named = members.iter().filter(|m| of.contains(&m.id));
        Values::default().device(named.map(|m| m.name.as_str()).collect::<Vec<_>>().join(", "))
    }

    /// The connected devices that have the pair's folder, or why there are none.
    async fn links_sharing<'a>(
        &'a self,
        pair: &'a Pair,
        share: ShareId,
        left: &'a AtomicBool,
    ) -> wasl_engine::Result<Vec<RunLink<'a>>> {
        let names = |of: &[DeviceId]| self.names_of(of);
        // The devices the pair is shared with here, connected or not.
        let offered: Vec<DeviceId> = {
            let members = self.members();
            let me = self.key.id();
            let s = self.store.lock();
            members
                .iter()
                .filter(|m| m.id != me && s.share_allows(&pair.id, &m.id.to_string()).unwrap_or(false))
                .map(|m| m.id)
                .collect()
        };
        if offered.is_empty() {
            return Err(EngineError::said(
                "refused.no_device_for_folder",
                Values::default(),
            ));
        }
        let (mut links, mut without, mut another_way) = (Vec::new(), Vec::new(), Vec::new());
        for link in self.links_for(pair) {
            let link = RunLink::new(self, link, pair, left);
            match link.shared().await {
                Ok(s) if s.contains(&share) => {
                    self.note_has(share, link.peer(), true);
                    if self
                        .refused_by()
                        .remove(&(pair.id.clone(), link.peer()))
                        .is_some()
                    {
                        self.changed();
                    }
                    links.push(link);
                }
                Ok(_) if self.ask_other_way(&link, share, pair).await == Some(true) => {
                    another_way.push(link.peer())
                }
                Ok(_) => without.push(link.peer()),
                Err(_) if link.link.closed_for_other_way(share) => another_way.push(link.peer()),
                // A connection that no longer answers is no connection.
                Err(_) => {}
            }
        }
        if !links.is_empty() {
            return Ok(links);
        }
        if another_way.is_empty() && without.is_empty() {
            // Gone, and the way is what its folder waits for as far as this device knows.
            let refused = self.refused_by().clone();
            another_way = offered.clone();
            another_way.retain(|id| refused.get(&(pair.id.clone(), *id)) == Some(&pair.find_by));
        }
        Err(if !another_way.is_empty() {
            EngineError::said("folder.refused_way", names(&another_way).folder(&pair.name))
        } else if without.is_empty() {
            EngineError::said("wait.device_not_connected", names(&offered))
        } else {
            EngineError::said("wait.folder_not_accepted", names(&without))
        })
    }

    /// Also returns whether a connection was left because the person chose another way meanwhile.
    async fn sync_once(
        &self,
        pair: &Pair,
        rest: &mut Rest,
        run: &Arc<wasl_engine::DeviceRun>,
    ) -> (RunOutcome, u32, bool) {
        let left = AtomicBool::new(false);
        (rest.waits, rest.more, rest.held, rest.lacks) = (false, false, false, false);
        (rest.clashes, rest.only_clashes) = (Vec::new(), false);
        let (outcome, ignored) = self.sync_over_links(pair, &left, rest, run).await;
        (outcome, ignored, left.into_inner())
    }

    async fn sync_over_links(
        &self,
        pair: &Pair,
        left: &AtomicBool,
        rest: &mut Rest,
        run: &Arc<wasl_engine::DeviceRun>,
    ) -> (RunOutcome, u32) {
        let stored = self.store.lock().share_id(&pair.id);
        let share = match stored {
            Ok(Some(s)) => match ShareId::from_hex(&s) {
                Some(s) => s,
                None => {
                    return (
                        outcome(
                            RunStatus::Failed,
                            Some("This pair's device share is damaged.".into()),
                        ),
                        0,
                    );
                }
            },
            Ok(None) => {
                return (outcome(RunStatus::Skipped, Some(NOT_SHARED.into())), 0);
            }
            Err(e) => return (outcome(RunStatus::Failed, Some(e.to_string())), 0),
        };
        let fs = match (self.open_folder)(pair) {
            Ok(fs) => fs,
            Err(e) => return (failed(e), 0),
        };
        let sync = DeviceSync::new(
            self.store.clone(),
            fs,
            pair.clone(),
            share,
            self.key.id(),
            Arc::new(SystemClock),
        )
        .with_other_device(self.only_other_device(pair))
        .in_run(run.clone());
        let scan = match sync.scan().await {
            Ok(s) => s,
            Err(e) => return (failed(e), 0),
        };
        rest.changed += scan.changed;
        // With Drive too, what changed here is its Drive run's to report, as uploaded or deleted.
        if pair.route == wasl_core::Route::Devices {
            rest.changed_here += scan.changed_here;
            rest.files.absorb(&scan.files, None);
        }
        let unread = scan.unread_notes();
        rest.waits |= !unread.is_empty();
        let mut open_here: BTreeSet<String> = scan.unread_files.iter().cloned().collect();
        open_here.retain(|rel| sync.held_open(rel));
        let links = self.links_for(pair);
        let links: Vec<RunLink<'_>> = links
            .into_iter()
            .map(|l| RunLink::new(self, l, pair, left))
            .collect();
        rest.left = Default::default();
        let mut clashes: Vec<String> = Vec::new();
        let mut changed_since_planned: Vec<String> = Vec::new();
        for link in &links {
            let peer = link.peer();
            let from = peer.to_string();
            let said = self.store.lock().news_from(&from).unwrap_or_default();
            let read = || {
                for (id, n) in said.iter().filter(|(id, _)| *id == pair.id) {
                    let _ = self.store.lock().news_read(id, &from, *n);
                }
            };
            let Some(shared) = run.unless_stopped(link.shared()).await else {
                break;
            };
            match shared {
                Ok(shared) if shared.contains(&share) => {
                    self.note_has(share, peer, true);
                    self.refused_by().remove(&(pair.id.clone(), peer));
                }
                // The person chose another way: the next round goes that way.
                _ if link.left() => continue,
                Ok(_) => {
                    let other_way = self.ask_other_way(link, share, pair).await;
                    if other_way == Some(false) && self.on_lan(&link.link) {
                        // Nothing of it is given to this device any more, so there is nothing to
                        // read. A folder kept to the home network is only not given over the internet.
                        read();
                    }
                    // It has the folder no more, or not this way: nothing of it is left to do.
                    rest.open_here.remove(&peer);
                    match sync.not_shared_by(peer) {
                        Ok(_) => rest.failed.remove(&peer),
                        Err(e) => rest.failed.insert(peer, (e.kind(), e.to_string())),
                    };
                    continue;
                }
                Err(_) => {
                    if link.link.closed_for_other_way(share) {
                        self.ask_other_way(link, share, pair).await;
                    }
                    // Only this one: a newer connection may have taken its place meanwhile.
                    self.links().retain(|_, l| !l.is_same(&link.link));
                    self.routed().retain(|(l, _)| {
                        let other = !l.is_same(&link.link);
                        if !other {
                            l.close();
                        }
                        other
                    });
                    continue;
                }
            }
            // As it is called now: it may be removed while its files come.
            let name = self.names_of(&[peer]).device.filter(|n| !n.is_empty());
            let name = name.unwrap_or_else(|| peer.to_string());
            let pulled = sync.pull(link).await;
            if run.is_stopped() {
                rest.lacks |= match pulled {
                    Ok(r) => {
                        rest.synced_with.insert(peer);
                        rest.count(&r, &name);
                        r.stopped || r.truncated || r.deferred > r.held
                    }
                    Err(_) => true,
                };
                break;
            }
            let gave = !matches!(&pulled, Ok(r) if r.waits_there);
            rest.given |= gave && pulled.is_ok();
            // Names that clash wait for a person, and don't run the folder at every connection.
            let clean = gave && matches!(&pulled, Ok(r) if !r.truncated && r.deferred == r.held);
            if clean {
                read();
            }
            // Broken off: read again as soon as there is a connection to it, not a while later. So is one that
            // waits there, for its preview or its conditions, or a restart here would forget that nothing of it was read.
            let cut_short = !clean && (pulled.is_err() || !link.link.is_open());
            if cut_short || !gave {
                keep_about(&self.group(), &self.store, peer, |s| {
                    let _ = s.note_news_from(&pair.id, &from);
                });
            }
            if self.group().state().device(&link.peer()).is_none() {
                // Removed while its files came: how far its index was read went back in. Only that: a
                // group joined again may not list a device yet that is still one of the person's.
                let _ = self.store.lock().forget_progress_of(&pair.id, &from);
            }
            // What was cut short by a choice on either side is no mistake: files that came stay, and
            // the rest comes the way that was chosen.
            let short = !matches!(&pulled, Ok(r) if r.deferred == 0);
            if short && !link.left() && link.leaves_out(share).await {
                self.ask_other_way(link, share, pair).await;
            }
            let cut =
                short && (link.left() || self.refused_by().contains_key(&(pair.id.clone(), link.peer())));
            match pulled {
                Err(_) if cut => {
                    rest.failed.remove(&peer);
                }
                Ok(mut r) => {
                    rest.synced_with.insert(peer);
                    rest.failed.remove(&peer);
                    let moved = r.taken + r.renamed + r.conflicts + r.restored > 0;
                    if r.restored > 0 {
                        let mut back = self.sent_back.lock().unwrap_or_else(|p| p.into_inner());
                        *back.entry(pair.id.clone()).or_default() += r.restored as u32;
                    }
                    if cut {
                        (r.deferred, r.held) = (0, 0);
                        r.later.clear();
                        r.open_here.clear();
                    }
                    rest.count(&r, &name);
                    rest.open_here.insert(peer, r.open_here);
                    rest.moved |= moved;
                    rest.waits |= r.deferred > r.held;
                    rest.lacks |= r.truncated || r.deferred > r.held;
                    rest.more |= r.truncated && r.deferred == 0;
                    clashes.extend(r.clashes);
                    changed_since_planned.extend(r.changed_since_planned);
                }
                Err(e) => {
                    rest.synced_with.insert(peer);
                    rest.failed.insert(peer, (e.kind(), e.to_string()));
                }
            }
        }
        if run.is_stopped() {
            // A question that came up before the stop is asked all the same, also one with an answer this
            // run didn't come to ([`Devices::stopped`]).
            let _ = self.store.lock().take_answers_back(&pair.id);
            if let Err(e) = self.stopped_to_ask(&sync, pair, rest) {
                return (failed(e), scan.ignored);
            }
            // Told by the task that follows the news: a stop doesn't wait for the other devices. Only
            // told: their own news would start the folder again.
            let _ = self.looks.send(news::Look::Again);
            return (
                outcome(RunStatus::Cancelled, Some(wasl_engine::STOPPED.into())),
                scan.ignored,
            );
        }
        clashes.sort();
        clashes.dedup();
        // Kept for a run that stops to ask as well: they wait for the person at the same time.
        rest.clashes.clone_from(&clashes);
        // What changed here since each device was last told, in this run or an earlier one. Waited for:
        // a phone may stop this app as soon as the run is over.
        self.tell_news(Some(&pair.id)).await;
        let stop = match self.stopped_to_ask(&sync, pair, rest) {
            Ok(stop) => stop,
            Err(e) => return (failed(e), scan.ignored),
        };
        if let Some(summary) = stop {
            let mut held = outcome(RunStatus::Blocked, summary.blocked_reason.clone());
            held.summary = Some(summary);
            return (held, scan.ignored);
        }
        if rest.synced_with.is_empty() && rest.failed.is_empty() {
            // Nothing was synced: no device that has this folder is connected (#148).
            let why = match self.was_removed() {
                Some(false) => wasl_proto::DEVICE_REMOVED,
                Some(true) => wasl_proto::DEVICE_REMOVED_ADD,
                None => NO_PEER,
            };
            return (outcome(RunStatus::Skipped, Some(why.into())), scan.ignored);
        }
        // Nothing is uploaded: what changed here reaches the others when they pull from it.
        let mut message = format!(
            "{} change(s) here, {} received from {} device(s){}",
            rest.changed,
            rest.taken,
            rest.synced_with.len(),
            match rest.waiting() {
                0 => String::new(),
                n => format!(", {n} waiting for the next run"),
            }
        );
        let mut summary = rest.summary.clone();
        // Asked again: another device may have brought it since, in a later round.
        let still = rest.open_here.values().flatten();
        open_here.extend(still.filter(|rel| sync.held_open(rel)).cloned());
        rest.held = !open_here.is_empty();
        rest.waits |= rest.held;
        if !open_here.is_empty() {
            let names: Vec<String> = open_here.iter().cloned().collect();
            message = format!("{message}. {}", wasl_proto::words::files_open_message(&names));
        }
        if !changed_since_planned.is_empty() {
            changed_since_planned.sort();
            changed_since_planned.dedup();
            // The same typed outcome as the Drive side's run event.
            let names = changed_since_planned.join(", ");
            summary.warn(Note::about(
                "note.changed_since_planned",
                &changed_since_planned,
                format!(
                    "{}: {names}. {}",
                    wasl_engine::CHANGED_SINCE_PLANNED,
                    wasl_engine::CHANGED_SINCE_PLANNED_MESSAGE
                ),
            ));
        }
        for note in &unread {
            message = format!("{message}. {}", note.text);
            summary.warn(note.clone());
        }
        if !clashes.is_empty() {
            // ADR-0004 rule 2: named until one of them is renamed.
            let note = wasl_engine::same_names_note(&clashes);
            message = format!("{message}. {note}");
            summary.warn(Note::about("note.names_read_the_same", &clashes, note));
        }
        rest.only_clashes = !clashes.is_empty()
            && open_here.is_empty()
            && unread.is_empty()
            && rest.failed.is_empty()
            && !rest.waits
            && !rest.more;
        // The cause the person can do something about comes first.
        let kind = if !clashes.is_empty() {
            Some(ErrorKind::Other)
        } else if !open_here.is_empty() {
            Some(ErrorKind::Io)
        } else if !rest.failed.is_empty() {
            let kinds = || rest.failed.values().map(|(kind, _)| *kind);
            kinds().find(|k| !k.transient()).or_else(|| kinds().next())
        } else {
            (!unread.is_empty()).then_some(ErrorKind::Io)
        };
        if !rest.failed.is_empty() {
            let members = self.members();
            let name = |id: &DeviceId| {
                let known = members.iter().find(|m| m.id == *id);
                known.map_or_else(|| id.to_string(), |m| m.name.clone())
            };
            let why = rest
                .failed
                .iter()
                .map(|(id, (_, e))| format!("{}: {e}", name(id)));
            message = format!(
                "{message}{}{}",
                wasl_proto::words::NOT_WITH,
                why.collect::<Vec<_>>().join("; ")
            );
        }
        let status = kind.map_or(RunStatus::Success, |_| RunStatus::Partial);
        let mut done = outcome(status, Some(message));
        done.error_kind = kind;
        done.summary = Some(summary);
        (done, scan.ignored)
    }

    /// After the pulls: whether the person has to be asked about deletions, or still has to answer.
    /// Returns what the run did, with the stop.
    fn stopped_to_ask(
        &self,
        sync: &DeviceSync,
        pair: &Pair,
        rest: &mut Rest,
    ) -> wasl_engine::Result<Option<PlanSummary>> {
        let (stop, more, keys) = sync.stop_here()?;
        // Answered while this ran: the next round carries it out.
        rest.more |= more;
        let s = self.store.lock();
        // A device that has the folder no more, or a guard that is off now: nothing is left to ask.
        s.drop_device_stops(&pair.id, |peer| {
            !pair.mass_delete_guard || !s.share_allows(&pair.id, peer).unwrap_or(true)
        })?;
        s.hold_here(&pair.id, stop, &keys)?;
        wasl_engine::settle_stop(&s, pair, &rest.summary, SystemClock.now_ms())
    }

    /// What `pair`'s next run would delete here or on the other devices, for the person to look at.
    pub async fn deletion_review(&self, pair: &Pair) -> wasl_engine::Result<DeletionReview> {
        let p = self.preview(pair).await?;
        let size = |a: &wasl_core::Action| p.sizes.get(a.key()).copied().unwrap_or(0);
        Ok(wasl_engine::review(&p.plan, size, true))
    }

    /// Whether a preview of `pair` shows what a stop at `at` is about now.
    pub fn in_preview(&self, pair: &Pair, at: &StopAt) -> bool {
        match at {
            StopAt::Here => true,
            StopAt::Device(d) => self.links_for(pair).iter().any(|l| l.peer().to_string() == *d),
        }
    }

    /// Takes back the deletions that wait for an answer in `pair`: what is gone from here comes back
    /// from a device that has it, and what another device deleted goes back to it. A device that is
    /// away does its part when it is back. Returns how many files are back now.
    pub async fn restore_deletions(&self, pair: &Pair) -> wasl_engine::Result<u32> {
        {
            let s = self.store.lock();
            let answered = s.answer_device_holds(&pair.id, Answer::Restore)?;
            if !answered && s.device_holds(&pair.id)?.shown.is_some() {
                return Err(EngineError::said("refused.stop_changed", Default::default()));
            }
            wasl_engine::settle_stop(&s, pair, &PlanSummary::default(), SystemClock.now_ms())?;
        }
        let kept = || self.sent_back.lock().unwrap_or_else(|p| p.into_inner());
        kept().remove(&pair.id);
        let run = self.sync_pair(pair, Trigger::Manual).await;
        let back = kept().remove(&pair.id).unwrap_or(0);
        Ok(back + run.summary.map_or(0, |s| s.downloads))
    }

    /// Stops discovery, the group exchange and the endpoint.
    pub fn close(&self) {
        for t in self.tasks().drain(..) {
            t.abort();
        }
        self.lan().close();
        self.service.runs().set_discovery(Discovery::Off);
        self.endpoint.close();
    }
}

/// Devices nobody holds any more stop listening, also when nobody closed them: the endpoint's accept
/// loop would keep the port otherwise (an app that gave up on opening them is one such case).
impl Drop for Devices {
    fn drop(&mut self) {
        self.close();
    }
}

/// Says what the platform knows about this device now.
type StateNow = Arc<dyn Fn() -> DeviceState + Send + Sync>;

/// Who answers pairing rounds while a code is open.
type PairingHost = Arc<Mutex<Option<Arc<dyn PeerService>>>>;

/// Whether `pair` syncs with devices.
fn syncs(pair: &Pair) -> bool {
    pair.enabled && pair.route != wasl_core::Route::Drive
}

/// A connection as one round of a run uses it. It ends for that round once the person chooses a way
/// ([`Pair::find_by`]) the connection doesn't go: what was asked for is dropped, and nothing more is
/// asked for.
struct RunLink<'a> {
    devices: &'a Devices,
    link: QuicLink,
    path: LinkPath,
    /// The pair as the round began.
    pair: &'a Pair,
    /// Set for the round once one of its connections was left.
    any_left: &'a AtomicBool,
    /// Whether its list of changes didn't come.
    failed: AtomicBool,
}

impl<'a> RunLink<'a> {
    fn new(devices: &'a Devices, link: QuicLink, pair: &'a Pair, any_left: &'a AtomicBool) -> Self {
        let further = devices
            .routed()
            .iter()
            .find(|(l, _)| l.is_same(&link))
            .map(|f| f.1);
        let path = further
            .or_else(|| devices.path_of(&link.peer()))
            .unwrap_or(LinkPath::Punched);
        Self {
            devices,
            link,
            path,
            pair,
            any_left,
            failed: AtomicBool::new(false),
        }
    }

    /// Whether the other device leaves the folder out by now, or closed the connection saying so.
    async fn leaves_out(&self, share: ShareId) -> bool {
        match self.shared().await {
            Ok(shared) => !shared.contains(&share),
            Err(_) => self.link.closed_for_other_way(share),
        }
    }

    /// Whether the choice was changed to one this connection doesn't fit.
    fn left(&self) -> bool {
        let now = self.devices.as_saved(self.pair);
        // As saved together with the choice.
        let internet = now.reach != wasl_core::Reach::Lan;
        let left = now.find_by != self.pair.find_by
            && !self.devices.takes(&self.link, self.path, &now.find_by, internet);
        if left {
            self.any_left.store(true, Ordering::Relaxed);
        }
        left
    }

    /// `asked`, unless the connection is left before the answer is there.
    async fn unless_left<T>(&self, asked: impl Future<Output = PeerResult<T>>) -> PeerResult<T> {
        let mut saved = self.devices.saved.subscribe();
        tokio::pin!(asked);
        loop {
            if self.left() {
                return Err(PeerError::NotShared);
            }
            tokio::select! {
                biased;
                Ok(()) = saved.changed() => {}
                answer = &mut asked => return answer,
            }
        }
    }
}

#[async_trait::async_trait]
impl PeerLink for RunLink<'_> {
    fn peer(&self) -> DeviceId {
        self.link.peer()
    }
    async fn shared(&self) -> PeerResult<Vec<ShareId>> {
        self.unless_left(self.link.shared()).await
    }
    async fn changes_since(&self, pair: ShareId, since: u64, limit: usize) -> PeerResult<IndexPage> {
        let page = self
            .unless_left(self.link.changes_since(pair, since, limit))
            .await;
        self.failed.fetch_or(page.is_err(), Ordering::Relaxed);
        if let Ok(page) = &page {
            let (d, peer) = (self.devices, self.link.peer());
            let unstarted = d.unstarted.note(pair, peer, page.waits_for_preview);
            if d.held_there.note(pair, peer, page.waits_for_conditions) || unstarted {
                d.changed();
            }
        }
        page
    }
    async fn chunk_list(&self, pair: ShareId, key: &str, blake3: Hash) -> PeerResult<ChunkList> {
        self.unless_left(self.link.chunk_list(pair, key, blake3)).await
    }
    async fn chunk(&self, pair: ShareId, hash: Hash) -> PeerResult<Vec<u8>> {
        self.unless_left(self.link.chunk(pair, hash)).await
    }
    async fn notify(&self, pair: ShareId, seq: u64) -> PeerResult<()> {
        self.unless_left(self.link.notify(pair, seq)).await
    }
    // A run asks for nothing else.
    async fn pair(&self, round: PairRound) -> PeerResult<PairReply> {
        self.link.pair(round).await
    }
    async fn group_ops(&self, heads: Vec<OpId>) -> PeerResult<Vec<GroupOp>> {
        self.link.group_ops(heads).await
    }
    async fn group_changed(&self) -> PeerResult<()> {
        self.link.group_changed().await
    }
    async fn offers(&self) -> PeerResult<Vec<wasl_net::Offer>> {
        self.link.offers().await
    }
    async fn addresses(&self, ours: Vec<SocketAddr>) -> PeerResult<Vec<SocketAddr>> {
        self.link.addresses(ours).await
    }
    async fn about(&self) -> PeerResult<wasl_net::peer::About> {
        self.link.about().await
    }
}

/// Folders and the members something was noted about, for the folder's status.
#[derive(Clone, Default)]
struct Noted(Arc<Mutex<HashSet<(ShareId, DeviceId)>>>);

impl Noted {
    /// Notes it of `peer`, or no longer. True if that is new.
    fn note(&self, share: ShareId, peer: DeviceId, noted: bool) -> bool {
        let mut all = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if noted {
            all.insert((share, peer))
        } else {
            all.remove(&(share, peer))
        }
    }

    fn contains(&self, share: ShareId, peer: DeviceId) -> bool {
        let all = self.0.lock().unwrap_or_else(|p| p.into_inner());
        all.contains(&(share, peer))
    }
}

/// What the endpoint serves: sync requests for members only, pairing rounds while a code is open.
struct Gate {
    inner: Arc<DeviceService>,
    without: Noted,
    addresses: Arc<AddressBook>,
    kind: DeviceKind,
    group: Arc<Mutex<GroupOps>>,
    pairing: PairingHost,
    /// Members that said their group changed, to ask for the news.
    group_changed: mpsc::UnboundedSender<DeviceId>,
    /// Members that made a connection to this device, and from where.
    came: mpsc::UnboundedSender<(DeviceId, SocketAddr)>,
    store: SharedStore,
    default_name: String,
    on_change: Arc<Mutex<Option<OnChange>>>,
}

impl Gate {
    /// Whether `peer` is a member. One that asks for anything is there: noted for the next time it
    /// is away.
    fn member(&self, peer: DeviceId) -> bool {
        let group = self.group.lock().unwrap_or_else(|p| p.into_inner());
        let member = group.state().device(&peer).is_some();
        if member {
            self.addresses.heard_from(peer);
        }
        member
    }

    /// Tells the app when a member was refused a folder for its way, or is served it again.
    fn tell_refusals(&self) {
        self.tell_if(self.inner.refusals_changed());
    }

    fn tell_if(&self, changed: bool) {
        if changed {
            let told = self.on_change.lock().unwrap_or_else(|p| p.into_inner()).clone();
            if let Some(told) = told {
                told();
            }
        }
    }
}

#[async_trait::async_trait]
impl PeerService for Gate {
    fn connected(&self, peer: DeviceId, remote: SocketAddr) {
        if self.member(peer) {
            let _ = self.came.send((peer, remote));
        }
    }

    fn disconnected(&self, peer: DeviceId) {
        self.addresses.linked(peer);
    }

    async fn shared(&self, peer: DeviceId) -> Vec<ShareId> {
        if !self.member(peer) {
            return Vec::new();
        }
        self.inner.shared(peer).await
    }

    async fn changes_since(
        &self,
        peer: DeviceId,
        pair: ShareId,
        since: u64,
        limit: usize,
    ) -> PeerResult<IndexPage> {
        if !self.member(peer) {
            return Err(PeerError::NotShared);
        }
        let page = self.inner.changes_since(peer, pair, since, limit).await;
        self.tell_refusals();
        if page.is_ok() {
            // One that fetches the folder has it.
            self.tell_if(self.without.note(pair, peer, false));
        }
        page
    }

    async fn chunk_list(
        &self,
        peer: DeviceId,
        pair: ShareId,
        key: &str,
        blake3: Hash,
    ) -> PeerResult<ChunkList> {
        if !self.member(peer) {
            return Err(PeerError::NotShared);
        }
        self.inner.chunk_list(peer, pair, key, blake3).await
    }

    async fn chunk(&self, peer: DeviceId, pair: ShareId, hash: Hash) -> PeerResult<Vec<u8>> {
        if !self.member(peer) {
            return Err(PeerError::NotShared);
        }
        self.inner.chunk(peer, pair, hash).await
    }

    async fn notify(&self, peer: DeviceId, pair: ShareId, seq: u64) {
        if self.member(peer) {
            self.inner.notify(peer, pair, seq).await;
        }
    }

    async fn pair(&self, peer: DeviceId, round: PairRound) -> PeerResult<PairReply> {
        let host = self.pairing.lock().unwrap_or_else(|p| p.into_inner()).clone();
        match host {
            Some(h) => h.pair(peer, round).await,
            None => Err(PeerError::NotShared),
        }
    }

    async fn group_ops(&self, peer: DeviceId, heads: Vec<OpId>) -> PeerResult<Vec<GroupOp>> {
        if !self.member(peer) {
            return Err(PeerError::NotShared);
        }
        let g = self.group.lock().unwrap_or_else(|p| p.into_inner());
        let mut ops = g.missing_for(&heads);
        ops.truncate(wasl_net::group::MAX_OPS);
        Ok(ops)
    }

    async fn group_changed(&self, peer: DeviceId) {
        if self.member(peer) {
            let _ = self.group_changed.send(peer);
        }
    }

    async fn offers(&self, peer: DeviceId) -> Vec<wasl_net::Offer> {
        if !self.member(peer) {
            return Vec::new();
        }
        self.inner.offers(peer).await
    }

    async fn name(&self, peer: DeviceId, theirs: String) -> PeerResult<String> {
        if !self.member(peer) {
            return Err(PeerError::NotShared);
        }
        let new = {
            let g = self.group.lock().unwrap_or_else(|p| p.into_inner());
            note_peer_name(&g, &self.store, peer, &theirs)
        };
        if new {
            let told = self.on_change.lock().unwrap_or_else(|p| p.into_inner()).clone();
            if let Some(told) = told {
                told();
            }
        }
        Ok(own_name(&self.store, &self.default_name))
    }

    async fn addresses(&self, peer: DeviceId, theirs: Vec<SocketAddr>) -> Vec<SocketAddr> {
        {
            // Kept with the group locked, so a removal cannot slip in between.
            let g = self.group.lock().unwrap_or_else(|p| p.into_inner());
            if g.state().device(&peer).is_none() {
                return Vec::new();
            }
            if self.addresses.hear(peer) {
                self.addresses.take_shared(peer, &theirs);
            }
        }
        self.addresses.own()
    }

    async fn about(&self, peer: DeviceId) -> wasl_net::peer::About {
        wasl_net::peer::About {
            kind: self.member(peer).then(|| self.kind.as_str().to_owned()),
        }
    }

    async fn other_way(&self, peer: DeviceId, pair: ShareId) -> bool {
        let refused = self.member(peer) && self.inner.other_way(peer, pair).await;
        self.tell_refusals();
        refused
    }

    async fn way_left(&self, peer: DeviceId, pair: ShareId) {
        self.inner.way_left(peer, pair).await;
    }

    fn for_remote(&self, remote: SocketAddr) -> Option<Arc<dyn PeerService>> {
        Some(Arc::new(Gate {
            inner: Arc::new(self.inner.from_remote(remote)),
            without: self.without.clone(),
            addresses: self.addresses.clone(),
            kind: self.kind,
            group: self.group.clone(),
            pairing: self.pairing.clone(),
            group_changed: self.group_changed.clone(),
            came: self.came.clone(),
            store: self.store.clone(),
            default_name: self.default_name.clone(),
            on_change: self.on_change.clone(),
        }))
    }
}

/// Compares groups with members: with the one that says its group changed, at once, and with
/// every connected member every [`GROUP_EVERY`]. Ends with the devices.
async fn exchange_groups(devices: Weak<Devices>, mut changed: mpsc::UnboundedReceiver<DeviceId>) {
    let mut every = tokio::time::interval(GROUP_EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            peer = changed.recv() => {
                let Some(peer) = peer else { return };
                let Some(d) = devices.upgrade() else { return };
                let link = d.links().get(&peer).cloned();
                if let Some(link) = link {
                    let _ = d.exchange_group(&link).await;
                }
            }
            _ = every.tick() => {
                let Some(d) = devices.upgrade() else { return };
                let _ = d.looks.send(news::Look::Again);
                d.exchange_groups().await;
            }
        }
    }
}

/// Closes those of `links` whose other end shows no sign of life ([`QuicLink::answers`]).
async fn end_silent(links: Vec<QuicLink>) {
    let ask = links.iter().map(|link| async move {
        if !link.answers(OLD_LINK_ANSWERS).await {
            link.close();
        }
    });
    futures_util::future::join_all(ask).await;
}

/// `id` made a connection to this device, from `from`. The one this device has to it may be from before
/// it started again or lost its network, and would look open until it idles out: it is asked for a sign,
/// and closed when there is none. The new connection only makes this device ask, so nobody can end one
/// that works. With no connection to it left, it is dialed where it came from.
///
/// Holds the devices only between the waits: whoever lets go of them wants the port back.
async fn look_back(devices: &Weak<Devices>, id: DeviceId, from: SocketAddr) {
    let Some(links) = devices.upgrade().map(|d| d.made_here(Some(id))) else {
        return;
    };
    end_silent(links).await;
    let Some(mut dials) = devices.upgrade().and_then(|d| d.dial_back(id, from)) else {
        return;
    };
    while let Some(dialed) = dials.next().await {
        if let (Some((addr, link)), Some(d)) = (dialed, devices.upgrade()) {
            d.keep_dialed(&link, addr).await;
        }
    }
}

/// Runs [`look_back`] for each member that makes a connection to this device, once at a time for each.
/// Ends with the devices.
async fn follow_arrivals(
    devices: Weak<Devices>,
    mut arrivals: mpsc::UnboundedReceiver<(DeviceId, SocketAddr)>,
) {
    // Those being looked at, with where one that connected again meanwhile came from.
    let looking: Arc<Mutex<HashMap<DeviceId, Option<SocketAddr>>>> = Arc::default();
    while let Some((id, mut from)) = arrivals.recv().await {
        {
            let mut looking = looking.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(again) = looking.get_mut(&id) {
                *again = Some(from);
                continue;
            }
            looking.insert(id, None);
        }
        let (devices, looking) = (devices.clone(), looking.clone());
        tokio::spawn(async move {
            loop {
                look_back(&devices, id, from).await;
                let mut looking = looking.lock().unwrap_or_else(|p| p.into_inner());
                // It started once more meanwhile: what was found out may be old already.
                match looking.get_mut(&id).and_then(Option::take) {
                    Some(again) => from = again,
                    None => {
                        looking.remove(&id);
                        return;
                    }
                }
            }
        });
    }
}

/// Dials the saved addresses of members this device has no link to ([`Devices::redial`]): at start,
/// then when the next one is due, and at once when one is back or has new addresses, or a person asks. Ends
/// with the devices.
async fn redial_saved(devices: Weak<Devices>, book: Arc<AddressBook>) {
    let mut next = tokio::time::Instant::now();
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(next) => {}
            _ = book.news.notified() => {}
        }
        let Some(d) = devices.upgrade() else { return };
        // Dialing can take seconds: nobody else holding the devices any more ends it, so they can
        // stop listening.
        let unused = async {
            while devices.strong_count() > 1 {
                tokio::time::sleep(REDIAL_STAGGER).await;
            }
        };
        next = tokio::select! {
            next = d.redial() => next,
            _ = unused => return,
        };
        drop(d);
        tokio::time::sleep(REDIAL_GAP).await;
    }
}

/// What to do after a look at this device's networks and its sleep.
#[derive(Debug, PartialEq, Eq)]
struct Awake {
    /// Look for the devices that are not connected as after a start.
    start_over: bool,
    /// Ask the connections from before for a sign.
    ask: bool,
}

/// This device is `on` a network, its networks changed (`moved`), and this much time went by since the
/// last look, [`INTERNET_EVERY`] on a device that stays awake.
fn awake(on: bool, moved: bool, gone: Duration) -> Awake {
    Awake {
        start_over: gone > SLEPT_LONG,
        // With no network there is no sign to wait for, and the network may be back in a moment.
        ask: on && (moved || gone > SLEPT),
    }
}

/// Follows whether a pair may use the internet. While none may, not even a paused one, no
/// connection to a public address stays open ([`Devices::close_beyond_home`]). Once one may, the
/// devices that are not connected are looked for at once.
///
/// Follows this device's own networks and its sleep too. After a change of networks or a sleep the
/// connections from before are asked for a sign, and after a change or a long sleep the devices that are
/// not connected are looked for at once. Ends with the devices.
async fn follow_internet(devices: Weak<Devices>) {
    let mut before = None;
    loop {
        // The wall clock: on some systems the other one stops during sleep.
        let looked = std::time::SystemTime::now();
        tokio::time::sleep(INTERNET_EVERY).await;
        let Some(d) = devices.upgrade() else { return };
        let gone = looked.elapsed().unwrap_or_default();
        let on = d.addresses.on_a_network();
        let moved = d.addresses.moved();
        let after = awake(on, moved, gone);
        if after.start_over {
            d.addresses.start_over();
        } else if moved {
            // The waits started over when the change was noticed.
            d.addresses.news.notify_one();
        }
        if after.ask {
            tokio::spawn(end_silent(d.made_here(None)));
        }
        let (dials, open) = {
            let s = d.store.lock();
            let ask = |paused| crate::reach::ask_internet(&s, paused);
            (ask(false), ask(true))
        };
        // Each time, not only when it changes: a hole punch begun before may end after.
        if open == Some(false) {
            d.close_beyond_home();
        }
        if dials.is_some() {
            if (before, dials) == (Some(false), Some(true)) {
                d.addresses.start_over();
            }
            before = dials;
        }
    }
}

#[cfg(test)]
#[test]
fn a_file_that_stays_open_is_asked_for_on_and_on() {
    let secs = |tries, open| own_pause(tries, open).map(|p| p.as_secs());
    assert_eq!((Some(15), Some(15)), (secs(0, false), secs(0, true)));
    assert_eq!((None, Some(480)), (secs(6, false), secs(6, true)));
    assert_eq!(Some(480), secs(90, true));
}

fn outcome(status: RunStatus, message: Option<String>) -> RunOutcome {
    RunOutcome {
        run_id: String::new(),
        status,
        message,
        summary: None,
        error_kind: None,
        blocker: None,
    }
}

fn failed(e: EngineError) -> RunOutcome {
    RunOutcome {
        error_kind: Some(e.kind()),
        ..outcome(RunStatus::Failed, Some(e.to_string()))
    }
}

/// `group.json`: `{"genesis": <op id hex>, "ops": [...]}`.
/// A group of this device alone, saved as the group file.
fn fresh_group(key: &DeviceKey, device_name: &str, path: &Path) -> Result<GroupOps, String> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let name = fit_name(device_name).unwrap_or_else(|| UNNAMED_DEVICE.into());
    let (g, _) = GroupOps::create(key, &name, now).map_err(|e| e.to_string())?;
    save_group(path, &g)?;
    Ok(g)
}

fn load_group(path: &Path) -> Result<Option<GroupOps>, String> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    let damaged = |why: String| {
        format!("The device group file is damaged ({why}). Add this computer to your devices again.")
    };
    let doc: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| damaged(e.to_string()))?;
    let genesis: OpId = serde_json::from_value(doc["genesis"].clone()).map_err(|e| damaged(e.to_string()))?;
    let ops = serde_json::to_vec(&doc["ops"]).map_err(|e| damaged(e.to_string()))?;
    GroupOps::from_json(&ops, genesis)
        .map(Some)
        .map_err(|e| damaged(e.to_string()))
}

fn save_group(path: &Path, g: &GroupOps) -> Result<(), String> {
    let ops: serde_json::Value = serde_json::from_slice(&g.to_json()).map_err(|e| e.to_string())?;
    let doc = serde_json::json!({ "genesis": g.genesis(), "ops": ops });
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&doc).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two devices of one group on loopback, not connected yet.
    fn two_members(dir: &Path) -> (Arc<Devices>, Arc<Devices>) {
        let open = |name: &str| {
            let cfg = DeviceConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                discover: false,
                kind: wasl_proto::DeviceKind::Desktop,
                nets: Nets::new(Arc::new(|| Ok(Vec::new())), Arc::new(|_| None))
                    .with_loopback_as("192.168.1.3".parse().unwrap()),
            };
            std::fs::create_dir_all(dir.join(name)).unwrap();
            let no_folder = Arc::new(|_: &Pair| unreachable!("no folder is opened"));
            let store = SharedStore::new(wasl_store::Store::open_in_memory().unwrap());
            let keys = wasl_net::MemoryKeyStore::default();
            Devices::open(&dir.join(name), &keys, store, no_folder, name, &cfg)
                .unwrap()
                .0
        };
        let (a, b) = (open("Desktop"), open("Phone"));
        a.add_member(b.public_key(), "Phone", 1).unwrap();
        b.join(&a.group_ops(), &a.public_key()).unwrap();
        (a, b)
    }

    /// A member that said it removed this device and then serves it after all: what it said is taken
    /// back, also for the next start, and the apps hear of it. Not over the wire: this device calls back
    /// by itself, so there the claim may stand for some milliseconds only.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_removal_that_does_not_hold_is_taken_back() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = two_members(dir.path());
        let noted = || {
            b.store
                .lock()
                .setting(REMOVED_SETTING)
                .unwrap()
                .unwrap_or_default()
        };
        b.heard_removed(a.id());
        assert_eq!(Some(false), b.was_removed());
        assert_eq!(a.id().to_string(), noted());

        let last_told = Arc::new(Mutex::new(None));
        let (told, of) = (last_told.clone(), Arc::downgrade(&b));
        b.on_change(Arc::new(move || {
            let said = of.upgrade().map(|d| d.removed_by().len());
            *told.lock().unwrap() = said;
        }));
        assert_eq!(a.id(), b.connect(a.local_addr().unwrap()).await.unwrap());
        assert_eq!(None, b.was_removed());
        assert_eq!("", noted());
        assert_eq!(Some(0), *last_told.lock().unwrap(), "the apps hear of it");
    }

    /// What the log says of dials: the device's tag, the kind of way and the reason, never an address, an
    /// id or a name.
    #[tokio::test(flavor = "multi_thread")]
    async fn each_dial_is_in_the_log_by_device_way_and_reason() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = two_members(dir.path());
        let logs = dir.path().join("logs");
        a.store.lock().set_log(wasl_store::Log::in_dir(&logs));
        let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let silent = silent.local_addr().map(|at| (silent, at)).unwrap();
        let tag = LogValue::device(&b.id().to_string());
        let lines = || {
            let log = std::fs::read_to_string(logs.join("wasl.log")).unwrap_or_default();
            let dials = log.lines().filter_map(|l| l.split_once(" dial "));
            dials.map(|(_, l)| l.to_owned()).collect::<Vec<_>>()
        };

        assert!(!a.dial_first(b.id(), &[silent.1], false, false).await);
        assert_eq!(
            lines(),
            [format!("device={tag} way=home result=no_answer times=1")]
        );
        // The same again is counted, not written.
        assert!(!a.dial_first(b.id(), &[silent.1], false, false).await);
        assert_eq!(1, lines().len());
        // Another way is another line, and so is a device that is not the one looked for.
        assert!(!a.dial_first(b.id(), &[silent.1], false, true).await);
        let stranger = two_members(&dir.path().join("others")).0;
        let there = stranger.local_addr().unwrap();
        assert!(!a.dial_first(b.id(), &[there], false, false).await);
        assert_eq!(None, a.connect_found(&[there]).await);
        // Connected: what was counted until then comes first.
        assert_eq!(b.id(), a.connect(b.local_addr().unwrap()).await.unwrap());
        // It may also be dialed at home by now, which is the next line.
        assert_eq!(
            lines()[1..6],
            [
                format!("device={tag} way=typed result=no_answer times=1"),
                format!("device={tag} way=home result=another_device times=1"),
                "device=unknown way=home result=another_device times=1".into(),
                format!("device={tag} way=home result=no_answer times=1"),
                format!("device={tag} way=typed result=connected times=1"),
            ]
        );
        // A stranger's announcements can name this member's address: each dial connects.
        for _ in 0..20 {
            assert_eq!(Some(b.id()), a.connect_found(&[b.local_addr().unwrap()]).await);
        }
        assert_eq!(
            lines()[6..],
            [format!("device={tag} way=home result=connected times=1")]
        );
        let all = std::fs::read_to_string(logs.join("wasl.log")).unwrap();
        for (device, name) in [(&a, "Desktop"), (&b, "Phone"), (&stranger, "Desktop")] {
            let id = device.id().to_string();
            for private in [&id[..], &id[..8], name, "127.0.0", "192.168"] {
                assert!(!all.contains(private), "{private} in {all}");
            }
        }
    }

    /// The end of a removed device's connection, and an answer that was still on its way, can come
    /// after the removal cleared what was kept about it. Neither writes a row again.
    #[tokio::test(flavor = "multi_thread")]
    async fn what_ends_after_a_removal_writes_nothing_about_the_device() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = two_members(dir.path());
        assert_eq!(b.id(), a.connect(b.local_addr().unwrap()).await.unwrap());
        let link = a.links()[&b.id()].clone();
        a.exchange_group(&link).await.unwrap();
        let rows = |table: &str, column: &str| -> i64 {
            let sql = format!("SELECT COUNT(*) FROM {table} WHERE instr({column}, ?1) > 0");
            let s = a.store.lock();
            s.connection()
                .query_row(&sql, [b.id().to_string()], |r| r.get(0))
                .unwrap()
        };
        let kept = || {
            (
                rows("device_notes", "device_id"),
                rows("device_seen", "device_id"),
                rows("settings", "key"),
            )
        };
        assert_eq!((1, 1), (kept().0, kept().1));

        a.remove_member(b.id()).unwrap();
        // An answer with its name, read before the removal and kept after it.
        assert!(!note_peer_name(&a.group(), &a.store, b.id(), "Late"));
        // The connection has ended, so this is its end being noticed, only later than usual.
        a.watch_link(&link);
        assert_eq!(None, a.while_member(b.id(), || ()));
        for _ in 0..50 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            assert_eq!((0, 0, 0), kept());
        }
    }

    /// A member that restarts sends the same addresses again a moment later. That its connection
    /// ended is what tells it from one that merely goes on sending.
    #[tokio::test(start_paused = true)]
    async fn a_member_whose_connection_ended_is_looked_for_when_it_is_back() {
        let store = SharedStore::new(wasl_store::Store::open_in_memory().unwrap());
        let key = DeviceKey::generate().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let group = fresh_group(&key, "Phone", &dir.path().join("group.json")).unwrap();
        let book = Arc::new(AddressBook::new(store.clone(), Nets::system(), None));
        let no_folder = |_: &Pair| unreachable!("no folder is opened");
        let (came, mut arrivals) = mpsc::unbounded_channel();
        let gate = Gate {
            without: Noted::default(),
            inner: Arc::new(DeviceService::new(store.clone(), no_folder, |_, _, _| {})),
            addresses: book.clone(),
            kind: DeviceKind::Phone,
            group: Arc::new(Mutex::new(group)),
            pairing: Arc::default(),
            group_changed: mpsc::unbounded_channel().0,
            came,
            store,
            default_name: "Phone".into(),
            on_change: Arc::default(),
        };
        let member = DeviceId::from_public_key(&[7; 32]);
        // While a code is open a stranger gets as far as this: nothing is looked at for it.
        gate.connected(member, "192.168.1.2:2222".parse().unwrap());
        assert!(arrivals.try_recv().is_err());
        assert!(book.hear(member));
        assert_eq!(vec![member], book.take_heard());
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(
            book.hear(member) && book.take_heard().is_empty(),
            "it goes on sending"
        );
        gate.disconnected(member);
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(book.hear(member));
        assert_eq!(vec![member], book.take_heard());
    }

    #[test]
    fn after_a_sleep_connections_are_asked_and_after_a_long_one_devices_are_looked_for() {
        let look = |on, moved, secs| {
            let a = awake(on, moved, Duration::from_secs(secs));
            (a.start_over, a.ask)
        };
        assert_eq!((false, false), look(true, false, 5), "awake all the time");
        assert_eq!((false, true), look(true, true, 5), "another network");
        assert_eq!((false, true), look(true, false, 60), "a short sleep");
        assert_eq!((true, true), look(true, false, 3600), "a long one");
        assert_eq!((false, false), look(false, true, 60), "no network yet");
        assert_eq!((true, false), look(false, false, 3600));
    }

    #[test]
    fn a_code_carries_the_addresses_of_the_networks_asked_for() {
        let adapter = |name: &str, ip: &str| wasl_net::nets::Interface {
            name: name.into(),
            ip: ip.parse().unwrap(),
            up: true,
            broadcast: None,
        };
        let mut all = vec![adapter("tailscale0", "100.64.0.1")];
        all.extend((1..=9).map(|i| adapter("eth0", &format!("192.168.{i}.4"))));
        let own: std::net::IpAddr = "100.64.0.1".parse().unwrap();
        let nets = Nets::new(Arc::new(move || Ok(all.clone())), Arc::new(move |_| Some(own)));
        let of = |by: FindBy| {
            let addrs = own_addrs_by(&nets, "0.0.0.0:4242".parse().unwrap(), &by, 8);
            addrs.iter().map(ToString::to_string).collect::<Vec<_>>()
        };
        let auto = of(FindBy::Automatic);
        assert_eq!(8, auto.len());
        assert_eq!("192.168.1.4:4242", auto[0], "home first");
        assert_eq!("100.64.0.1:4242", auto[7], "Tailscale always fits");
        assert_eq!(vec!["100.64.0.1:4242"], of(FindBy::Tailscale));
        let home = of(FindBy::HomeNetwork);
        assert_eq!(8, home.len());
        assert!(home.iter().all(|a| a.starts_with("192.168.")), "{home:?}");
    }

    #[test]
    fn of_several_failures_the_update_is_told_then_the_reset_else_the_last_address() {
        let failed = |at, m: &str| (at, ConnectError::Failed(m.into()));
        let update = |at| {
            let n = DeviceNeedsUpdate::new(wasl_proto::UpdateSide::Peer, "x", None, Lang::En);
            (at, ConnectError::NeedsUpdate(Box::new(n)))
        };
        // The second address refused at once, the first was silent and failed later.
        let (refused, silent) = (failed(1, "refused"), failed(0, "timed out"));
        assert_eq!(refused, telling(refused.clone(), silent.clone()));
        assert_eq!(refused, telling(silent, refused.clone()));
        assert_eq!(update(0), telling(update(0), refused.clone()));
        assert_eq!(update(0), telling(refused.clone(), update(0)));
        // A device that was reset says less than an update and more than any other failure.
        let reset = {
            let r = DeviceWasReset::new(ResetSide::Peer, "x", "Phone", Lang::En);
            (0, ConnectError::WasReset(Box::new(r)))
        };
        assert_eq!(reset, telling(reset.clone(), refused.clone()));
        assert_eq!(reset, telling(refused, reset.clone()));
        assert_eq!(update(0), telling(reset.clone(), update(0)));
        assert_eq!(update(0), telling(update(0), reset));
    }

    #[test]
    fn names_lose_control_and_bidi_characters() {
        assert_eq!(Some("Work laptop".into()), clean_name("Work\u{7} laptop"));
        assert_eq!(Some("evil.exe".into()), clean_name("\u{202E}evil.exe\u{2066}"));
        assert_eq!(None, clean_name("\u{200F} \n"));
        assert_eq!(64, clean_name(&"x".repeat(100)).unwrap().chars().count());
    }

    /// The group takes a name of at most 128 bytes: a computer or phone named with many emoji
    /// still starts its group.
    #[test]
    fn a_long_device_name_still_starts_a_group() {
        let dir = tempfile::tempdir().unwrap();
        let key = DeviceKey::generate().unwrap();
        let name = "🎵".repeat(40);
        fresh_group(&key, &name, &dir.path().join("group.json")).unwrap();
    }

    #[test]
    fn offer_names_are_cleaned_and_cut_to_128_bytes() {
        assert_eq!(
            Some("Projects".into()),
            clean_offer_name("\u{202B}Projects\u{1b}")
        );
        assert_eq!(None, clean_offer_name("\u{2067}\t"));
        let cut = clean_offer_name(&"م".repeat(100)).unwrap();
        assert_eq!(128, cut.len());
    }
}
