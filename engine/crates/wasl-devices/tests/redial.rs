//! How often a device that does not answer is dialed, counted at the address it was last at. The
//! clock is tokio's paused one: an hour passes as fast as the work in it is done.

use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use wasl_devices::devices::{DeviceConfig, Devices};
use wasl_engine::Trigger;
use wasl_net::nets::{Interface, Nets};
use wasl_net::{DeviceId, DeviceKey, MemoryKeyStore};
use wasl_store::Pair;
use wasl_store::{SharedStore, Store};

/// A device alone with a member that never answers, and the socket at that member's address.
struct Lonely {
    devices: Arc<Devices>,
    absent: UdpSocket,
    /// The interfaces the device sees.
    on: Arc<Mutex<Vec<Interface>>>,
    dials: HashSet<Vec<u8>>,
    _dir: tempfile::TempDir,
}

fn wifi(ip: &str) -> Vec<Interface> {
    vec![Interface {
        name: "wlan0".into(),
        ip: ip.parse().unwrap(),
        up: true,
        broadcast: None,
    }]
}

fn lonely(on: Vec<Interface>) -> Lonely {
    let absent = UdpSocket::bind("127.0.0.1:0").unwrap();
    absent.set_nonblocking(true).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let store = SharedStore::new(Store::open_in_memory().unwrap());
    let on = Arc::new(Mutex::new(on));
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
    let (devices, _runs) = Devices::open(
        dir.path(),
        &MemoryKeyStore::default(),
        store.clone(),
        Arc::new(|_: &Pair| unreachable!("no folder is opened")),
        "Phone",
        &cfg,
    )
    .unwrap();
    // Before the first round, which waits for this task to yield.
    let key = DeviceKey::generate().unwrap().public();
    devices.add_member(key, "Desktop", 1).unwrap();
    let id = DeviceId::from_public_key(&key).to_string();
    let row = format!(r#"{{"shared":["{}"]}}"#, absent.local_addr().unwrap());
    store.lock().set_device_addresses(&id, &row).unwrap();
    Lonely {
        devices,
        absent,
        on,
        dials: HashSet::new(),
        _dir: dir,
    }
}

/// Lets the first round start. The minutes counted after it begin well apart from the device's own
/// timer, which starts within its first two seconds: at the same moment either could go first.
async fn settle() {
    tokio::time::sleep(Duration::from_secs(10)).await;
}

impl Lonely {
    /// The minutes, from now (0) on, at which the absent device was dialed. A dial is told by the
    /// connection ID its first packets carry.
    async fn dialed(&mut self, minutes: u32) -> Vec<u32> {
        let mut out = Vec::new();
        for m in 0..minutes {
            tokio::time::sleep(Duration::from_secs(if m == 0 { 30 } else { 60 })).await;
            let mut buf = [0; 2048];
            while let Ok((n, _)) = self.absent.recv_from(&mut buf) {
                let packet = &buf[..n];
                assert!(packet[0] & 0x80 != 0, "a first packet has a long header");
                let id = packet[6..6 + usize::from(packet[5])].to_vec();
                if self.dials.insert(id) {
                    out.push(m);
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(30)).await;
        out
    }
}

#[tokio::test(start_paused = true)]
async fn an_absent_device_is_dialed_less_and_less_until_something_changes() {
    let mut l = lonely(wifi("192.168.1.4"));
    settle().await;
    assert_eq!(vec![0, 1, 3, 8, 23, 38, 53], l.dialed(60).await);
    // Another network: at once, then as from the start.
    *l.on.lock().unwrap() = wifi("10.0.0.4");
    assert_eq!(vec![1, 2, 4, 9, 24], l.dialed(26).await);
    // A person opens the app.
    l.devices.look_for_devices();
    assert_eq!(vec![0, 1, 3, 8, 23], l.dialed(26).await);
    // A person presses Sync now; a run on a schedule changes nothing.
    let pair = Pair::new("p", "Music", "unused");
    l.devices.sync_pair(&pair, Trigger::Schedule).await;
    assert!(l.dialed(5).await.is_empty());
    l.devices.sync_pair(&pair, Trigger::Manual).await;
    assert_eq!(vec![0, 1, 3], l.dialed(6).await);
    // And Connect, here to an address where nothing answers.
    let nobody: SocketAddr = UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(4), l.devices.connect(nobody)).await;
    assert_eq!(vec![0, 1], l.dialed(3).await);
}

#[tokio::test(start_paused = true)]
async fn nobody_is_dialed_without_a_network() {
    let mut l = lonely(vec![]);
    let lo: IpAddr = "127.0.0.1".parse().unwrap();
    l.on.lock().unwrap().push(Interface {
        ip: lo,
        ..wifi("127.0.0.1").remove(0)
    });
    l.devices.look_for_devices();
    settle().await;
    assert!(l.dialed(30).await.is_empty());
    // The network is back: no wait has grown meanwhile.
    *l.on.lock().unwrap() = wifi("192.168.1.4");
    assert_eq!(vec![1, 2, 4], l.dialed(6).await);
}

#[tokio::test(start_paused = true)]
async fn home_addresses_are_not_dialed_over_mobile_data() {
    let mut l = lonely(wifi("192.168.1.4"));
    l.devices.set_budget(true, false);
    settle().await;
    assert!(l.dialed(30).await.is_empty());
    l.devices.set_budget(false, false);
    assert_eq!(vec![0, 1, 3], l.dialed(5).await);
    // The app says the same again: nothing starts.
    l.devices.set_budget(false, true);
    assert!(l.dialed(2).await.is_empty());
}
