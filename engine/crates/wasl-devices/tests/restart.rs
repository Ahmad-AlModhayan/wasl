//! What a device makes of a connection whose other end is gone without a word (wasl#184): the other
//! one was killed and started again, or a network went away for a while. Two devices on loopback, each
//! seeing the other at a relay that can stop passing anything on.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::net::UdpSocket;
use wasl_devices::devices::{DeviceConfig, Devices};
use wasl_net::nets::{Interface, Nets};
use wasl_net::{DeviceId, DeviceKey, Endpoint, MemoryKeyStore, PairReply, PairRound, PeerLink, PeerResult};
use wasl_store::{Pair, SharedStore, Store};

/// Enough for a sign that doesn't come (2 seconds) and a dial, on a slow machine. A connection left
/// alone looks open for 30 seconds.
const SECONDS: Duration = Duration::from_secs(12);

fn wifi(ip: &str) -> Vec<Interface> {
    vec![Interface {
        name: "wlan0".into(),
        ip: ip.parse().unwrap(),
        up: true,
        broadcast: None,
    }]
}

struct Device {
    devices: Arc<Devices>,
    /// The interfaces it sees.
    on: Arc<Mutex<Vec<Interface>>>,
}

fn open(dir: &Path, keys: &MemoryKeyStore, name: &str) -> Device {
    std::fs::create_dir_all(dir).unwrap();
    let on = Arc::new(Mutex::new(wifi("192.168.1.4")));
    let seen = on.clone();
    let cfg = DeviceConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        discover: false,
        kind: wasl_proto::DeviceKind::Desktop,
        nets: Nets::new(
            Arc::new(move || Ok(seen.lock().unwrap().clone())),
            Arc::new(|_| None),
        ),
    };
    let store = SharedStore::new(Store::open_in_memory().unwrap());
    let no_folder = Arc::new(|_: &Pair| unreachable!("no folder is opened"));
    let (devices, _) = Devices::open(dir, keys, store, no_folder, name, &cfg).unwrap();
    Device { devices, on }
}

/// Two sockets between two devices, so that each sees the other at one of them.
struct Relay {
    a: SocketAddr,
    b: SocketAddr,
    cut: Arc<AtomicBool>,
}

impl Relay {
    async fn between(a: SocketAddr, b: SocketAddr) -> Relay {
        let bind = || UdpSocket::bind("127.0.0.1:0");
        let (as_a, as_b) = (Arc::new(bind().await.unwrap()), Arc::new(bind().await.unwrap()));
        let cut = Arc::new(AtomicBool::new(false));
        let relay = Relay {
            a: as_a.local_addr().unwrap(),
            b: as_b.local_addr().unwrap(),
            cut: cut.clone(),
        };
        for (hears, sends, to) in [(as_b.clone(), as_a.clone(), b), (as_a, as_b, a)] {
            let cut = cut.clone();
            tokio::spawn(async move {
                let mut buf = vec![0; 65536];
                loop {
                    // (Windows says so here when an earlier packet found nobody.)
                    let Ok((n, _)) = hears.recv_from(&mut buf).await else {
                        continue;
                    };
                    if !cut.load(Ordering::Relaxed) {
                        let _ = sends.send_to(&buf[..n], to).await;
                    }
                }
            });
        }
        relay
    }

    fn cut(&self, on: bool) {
        self.cut.store(on, Ordering::Relaxed);
    }
}

struct Two {
    a: Device,
    b: Device,
    keys_b: MemoryKeyStore,
    relay: Relay,
    dir: tempfile::TempDir,
}

impl Two {
    fn id_a(&self) -> DeviceId {
        self.a.devices.id()
    }

    fn id_b(&self) -> DeviceId {
        self.b.devices.id()
    }

    /// B as it is after a start: its key and its group, at another port. The one from before is still
    /// there for the test, but the relay lets nothing of it through.
    fn started_again(&self) -> Device {
        let (from, to) = (self.dir.path().join("b"), self.dir.path().join("b again"));
        std::fs::create_dir_all(&to).unwrap();
        std::fs::copy(from.join("group.json"), to.join("group.json")).unwrap();
        let again = open(&to, &self.keys_b, "Phone");
        assert_eq!(self.id_b(), again.devices.id(), "the same device");
        again
    }
}

/// Two members, each connected to the other through the relay.
async fn two() -> Two {
    let dir = tempfile::tempdir().unwrap();
    let keys_b = MemoryKeyStore::default();
    let a = open(&dir.path().join("a"), &MemoryKeyStore::default(), "Desktop");
    let b = open(&dir.path().join("b"), &keys_b, "Phone");
    a.devices.add_member(b.devices.public_key(), "Phone", 1).unwrap();
    b.devices
        .join(&a.devices.group_ops(), &a.devices.public_key())
        .unwrap();
    let at = |d: &Device| d.devices.local_addr().unwrap();
    let relay = Relay::between(at(&a), at(&b)).await;
    a.devices.connect(relay.b).await.unwrap();
    b.devices.connect(relay.a).await.unwrap();
    let two = Two {
        a,
        b,
        keys_b,
        relay,
        dir,
    };
    assert_eq!(Some(two.relay.b), two.a.devices.usual_way_to(&two.id_b()));
    assert_eq!(Some(two.relay.a), two.b.devices.usual_way_to(&two.id_a()));
    two
}

/// Waits until `check` holds, `within` at most, and says how long it took.
async fn soon(what: &str, within: Duration, check: impl Fn() -> bool) -> Duration {
    let start = Instant::now();
    while !check() {
        assert!(start.elapsed() < within, "not within {within:?}: {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    start.elapsed()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_that_was_killed_and_started_again_is_connected_both_ways_within_seconds() {
    let t = two().await;
    t.relay.cut(true);
    let again = t.started_again();
    let (at_a, at_b) = (
        t.a.devices.local_addr().unwrap(),
        again.devices.local_addr().unwrap(),
    );
    again.devices.connect(at_a).await.unwrap();
    let (a, id) = (&t.a.devices, t.id_b());
    soon("A's own connection leads to the new B", SECONDS, || {
        a.usual_way_to(&id) == Some(at_b)
    })
    .await;
    assert_eq!(vec![id], a.connected());
    assert_eq!(vec![t.id_a()], again.devices.connected());
}

/// What an app shows of the other device: read when it is told of a change, and never otherwise.
struct Shown {
    connected: Arc<AtomicBool>,
    told: Arc<std::sync::atomic::AtomicUsize>,
}

fn shown_of(devices: &Arc<Devices>) -> Shown {
    let shown = Shown {
        connected: Arc::default(),
        told: Arc::default(),
    };
    let (me, connected, told) = (
        Arc::downgrade(devices),
        shown.connected.clone(),
        shown.told.clone(),
    );
    devices.on_change(Arc::new(move || {
        let Some(d) = me.upgrade() else { return };
        // Reads all an app does, so it hangs if a lock is held here.
        let other = d.device_infos().into_iter().find(|i| i.id != d.id().to_string());
        let _ = d.device_statuses(wasl_proto::Lang::En);
        connected.store(other.is_some_and(|i| i.connected), Ordering::SeqCst);
        told.fetch_add(1, Ordering::SeqCst);
    }));
    shown
}

/// wasl#218: two devices that know each other connect, and have nothing else to tell. The app on each side is
/// told all the same, and not of every further connection.
#[tokio::test(flavor = "multi_thread")]
async fn an_app_is_told_when_a_device_connects_and_not_of_each_connection() {
    let dir = tempfile::tempdir().unwrap();
    let a = open(&dir.path().join("a"), &MemoryKeyStore::default(), "Desktop");
    let b = open(&dir.path().join("b"), &MemoryKeyStore::default(), "Phone");
    let (da, db) = (&a.devices, &b.devices);
    da.add_member(db.public_key(), "Phone", 1).unwrap();
    db.join(&da.group_ops(), &da.public_key()).unwrap();
    let (at_a, at_b) = (shown_of(da), shown_of(db));
    let told = || (at_a.told.load(Ordering::SeqCst), at_b.told.load(Ordering::SeqCst));
    let both =
        |on: bool| at_a.connected.load(Ordering::SeqCst) == on && at_b.connected.load(Ordering::SeqCst) == on;
    let quiet = async || {
        let mut before = told();
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if told() == before {
                return before;
            }
            before = told();
        }
    };
    // Names and kinds are exchanged the first time, and an app hears of those anyway.
    da.connect(db.local_addr().unwrap()).await.unwrap();
    db.connect(da.local_addr().unwrap()).await.unwrap();
    quiet().await;

    // As after a start: nothing is connected, and the app has read the list.
    da.end_usual_connection(&db.id());
    db.end_usual_connection(&da.id());
    at_a.connected.store(false, Ordering::SeqCst);
    at_b.connected.store(false, Ordering::SeqCst);
    da.connect(db.local_addr().unwrap()).await.unwrap();
    db.connect(da.local_addr().unwrap()).await.unwrap();
    soon("both apps show it", SECONDS, || both(true)).await;

    let before = quiet().await;
    for _ in 0..5 {
        da.connect(db.local_addr().unwrap()).await.unwrap();
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(before, told(), "told of each connection");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_connection_that_works_stays_when_the_same_device_connects_once_more() {
    let t = two().await;
    let once_more = t.started_again();
    once_more
        .devices
        .connect(t.a.devices.local_addr().unwrap())
        .await
        .unwrap();
    let end = Instant::now() + Duration::from_secs(5);
    while Instant::now() < end {
        assert_eq!(Some(t.relay.b), t.a.devices.usual_way_to(&t.id_b()));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Answers nothing: a pairing is open, so that anyone may connect.
struct Open;

#[async_trait::async_trait]
impl wasl_net::PeerService for Open {
    async fn shared(&self, _: DeviceId) -> Vec<wasl_net::ShareId> {
        Vec::new()
    }
    async fn changes_since(
        &self,
        _: DeviceId,
        _: wasl_net::ShareId,
        _: u64,
        _: usize,
    ) -> PeerResult<wasl_net::IndexPage> {
        Err(wasl_net::PeerError::NotShared)
    }
    async fn chunk_list(
        &self,
        _: DeviceId,
        _: wasl_net::ShareId,
        _: &str,
        _: wasl_chunk::Hash,
    ) -> PeerResult<wasl_chunk::ChunkList> {
        Err(wasl_net::PeerError::NotShared)
    }
    async fn chunk(&self, _: DeviceId, _: wasl_net::ShareId, _: wasl_chunk::Hash) -> PeerResult<Vec<u8>> {
        Err(wasl_net::PeerError::NotShared)
    }
    async fn notify(&self, _: DeviceId, _: wasl_net::ShareId, _: u64) {}
    async fn pair(&self, _: DeviceId, _: PairRound) -> PeerResult<PairReply> {
        Err(wasl_net::PeerError::NotShared)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stranger_that_connects_changes_nothing_about_a_members_connection() {
    let t = two().await;
    t.a.devices.open_pairing(Arc::new(Open));
    // Nothing comes through, so that being asked for a sign would end the connection.
    t.relay.cut(true);
    let key = DeviceKey::generate().unwrap();
    let stranger = Endpoint::bind(
        "127.0.0.1:0".parse().unwrap(),
        &key,
        Arc::new(|_: &[u8; 32]| true),
    )
    .unwrap();
    let at_a = t.a.devices.local_addr().unwrap();
    let end = Instant::now() + Duration::from_secs(5);
    while Instant::now() < end {
        let link = stranger.connect(at_a, Some(t.id_a())).await.unwrap();
        assert!(link.shared().await.unwrap().is_empty());
        assert_eq!(Some(t.relay.b), t.a.devices.usual_way_to(&t.id_b()));
        assert_eq!(vec![t.id_b()], t.a.devices.connected());
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_connection_is_there_again_seconds_after_the_network_is() {
    let t = two().await;
    t.relay.cut(true);
    let (a, id) = (&t.a.devices, t.id_b());
    a.end_usual_connection(&id);
    soon("it is lost", SECONDS, || a.connected().is_empty()).await;
    // Longer than the first try goes on, so that it is a later one that leads back.
    tokio::time::sleep(Duration::from_secs(8)).await;
    assert!(a.connected().is_empty());
    t.relay.cut(false);
    soon("A looks for B again", SECONDS, || a.connected() == [id]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn after_a_change_of_networks_a_silent_connection_is_not_shown_as_one() {
    let t = two().await;
    let (a, id) = (&t.a.devices, t.id_b());
    // One that works stays.
    *t.a.on.lock().unwrap() = wifi("192.168.1.5");
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!(Some(t.relay.b), a.usual_way_to(&id));
    t.relay.cut(true);
    *t.a.on.lock().unwrap() = wifi("10.0.0.4");
    soon("the silent one is closed", SECONDS, || a.connected().is_empty()).await;
    t.relay.cut(false);
    soon("A finds B again", SECONDS, || a.connected() == [id]).await;
}
