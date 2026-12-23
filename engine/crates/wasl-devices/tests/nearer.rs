//! What starts when a device is linked beyond the home network: its home addresses are looked at.
//! The other device here only answers. It never connects by itself, so each dial is this device's.
// (macOS has 127.0.0.1 alone, and these need a second address.)
#![cfg(not(target_os = "macos"))]

use std::collections::HashSet;
use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::time::Duration;

use wasl_chunk::{ChunkList, Hash};
use wasl_devices::LinkPath;
use wasl_devices::devices::{DeviceConfig, Devices};
use wasl_net::nets::{Interface, Nets};
use wasl_net::{
    DeviceId, DeviceKey, Endpoint, GroupOp, IndexPage, MemoryKeyStore, OpId, PeerError, PeerResult,
    PeerService, ShareId,
};
use wasl_store::{Pair, SharedStore, Store};

/// Where the other device is; this device takes it for a public address.
const FAR: &str = "127.0.0.2";

/// Tells these addresses for itself when asked.
struct Member(Vec<SocketAddr>);

#[async_trait::async_trait]
impl PeerService for Member {
    async fn shared(&self, _: DeviceId) -> Vec<ShareId> {
        Vec::new()
    }
    async fn changes_since(&self, _: DeviceId, _: ShareId, _: u64, _: usize) -> PeerResult<IndexPage> {
        Err(PeerError::NotShared)
    }
    async fn chunk_list(&self, _: DeviceId, _: ShareId, _: &str, _: Hash) -> PeerResult<ChunkList> {
        Err(PeerError::NotShared)
    }
    async fn chunk(&self, _: DeviceId, _: ShareId, _: Hash) -> PeerResult<Vec<u8>> {
        Err(PeerError::NotShared)
    }
    async fn notify(&self, _: DeviceId, _: ShareId, _: u64) {}
    async fn group_ops(&self, _: DeviceId, _: Vec<OpId>) -> PeerResult<Vec<GroupOp>> {
        Ok(Vec::new())
    }
    async fn name(&self, _: DeviceId, _: String) -> PeerResult<String> {
        Ok("Desktop".into())
    }
    async fn addresses(&self, _: DeviceId, _: Vec<SocketAddr>) -> Vec<SocketAddr> {
        self.0.clone()
    }
}

/// Home addresses at which nothing answers, and the dials seen there.
struct Silent {
    sockets: Vec<UdpSocket>,
    dials: HashSet<Vec<u8>>,
}

impl Silent {
    fn new(count: usize) -> Self {
        let one = |_| {
            let s = UdpSocket::bind("127.0.0.1:0").unwrap();
            s.set_nonblocking(true).unwrap();
            s
        };
        Self {
            sockets: (0..count).map(one).collect(),
            dials: HashSet::new(),
        }
    }

    fn addrs(&self) -> Vec<SocketAddr> {
        self.sockets.iter().map(|s| s.local_addr().unwrap()).collect()
    }

    /// How many dials came since the last call, told apart by the connection ID of the first packets.
    fn dialed(&mut self) -> usize {
        let (before, mut buf) = (self.dials.len(), [0; 2048]);
        for s in &self.sockets {
            while let Ok((n, _)) = s.recv_from(&mut buf) {
                let packet = &buf[..n];
                if packet[0] & 0x80 != 0 {
                    self.dials.insert(packet[6..6 + usize::from(packet[5])].to_vec());
                }
            }
        }
        self.dials.len() - before
    }
}

struct Two {
    phone: Arc<Devices>,
    desktop: DeviceId,
    /// Where the desktop answers, beyond the phone's home network.
    far: SocketAddr,
    _answers: Endpoint,
    _dir: tempfile::TempDir,
}

/// A phone, and a desktop in its group that tells `home` as its addresses. Not connected.
fn two(home: Vec<SocketAddr>) -> Two {
    let dir = tempfile::tempdir().unwrap();
    let wifi = Interface {
        name: "wlan0".into(),
        ip: "192.168.1.4".parse().unwrap(),
        up: true,
        broadcast: None,
    };
    let cfg = DeviceConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        discover: false,
        kind: wasl_proto::DeviceKind::Phone,
        // The silent addresses are at home. The desktop's is one of Tailscale's while Tailscale is off
        // here: discovery takes it for a home one.
        nets: Nets::new(Arc::new(move || Ok(vec![wifi.clone()])), Arc::new(|_| None))
            .with_loopback_as("192.168.1.3".parse().unwrap())
            .with_one_as(FAR.parse().unwrap(), "fd7a:115c:a1e0::5".parse().unwrap()),
    };
    let (phone, _runs) = Devices::open(
        dir.path(),
        &MemoryKeyStore::default(),
        SharedStore::new(Store::open_in_memory().unwrap()),
        Arc::new(|_: &Pair| unreachable!("no folder is opened")),
        "Phone",
        &cfg,
    )
    .unwrap();
    let key = DeviceKey::generate().unwrap();
    let anyone = Arc::new(|_: &[u8; 32]| true);
    let answers = Endpoint::bind(format!("{FAR}:0").parse().unwrap(), &key, anyone).unwrap();
    answers.serve(Arc::new(Member(home)));
    phone.add_member(key.public(), "Desktop", 1).unwrap();
    Two {
        phone,
        desktop: DeviceId::from_public_key(&key.public()),
        far: answers.local_addr().unwrap(),
        _answers: answers,
        _dir: dir,
    }
}

#[tokio::test]
async fn a_device_linked_beyond_home_is_looked_for_at_home_at_once() {
    let mut silent = Silent::new(1);
    let t = two(silent.addrs());
    // The round at the start is over: the next one by the clock is a minute away.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(t.desktop, t.phone.connect_any(&[t.far]).await.unwrap().unwrap());
    assert_eq!(Some(LinkPath::Direct), t.phone.path_of(&t.desktop));
    let start = std::time::Instant::now();
    while silent.dialed() == 0 {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "not looked for at home"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn an_announced_address_that_is_not_at_home_starts_no_dials() {
    let mut silent = Silent::new(8);
    let t = two(silent.addrs());
    assert_eq!(t.desktop, t.phone.connect_any(&[t.far]).await.unwrap().unwrap());
    // Only now: a stopped clock runs ahead of the packets of a handshake.
    tokio::time::pause();
    let mut minutes = Vec::new();
    for _ in 0..10 {
        for _ in 0..60 {
            t.phone.connect_found(&[t.far]).await;
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        minutes.push(silent.dialed());
    }
    // docs/SECURITY.md S2-5: a round a minute, and one more when the link was made.
    assert!(
        minutes[0] <= 16 && minutes[1..].iter().all(|n| *n <= 8),
        "dials by minute: {minutes:?}"
    );
}

/// An app that goes away without closing the devices opens them again on the same port.
#[tokio::test(flavor = "multi_thread")]
async fn devices_let_go_of_while_a_name_is_dialed_free_the_port_soon() {
    let silent = Silent::new(7);
    let t = two(Vec::new());
    let at = t.phone.local_addr().unwrap();
    let mut name = silent.addrs();
    name.push(t.far);
    assert_eq!(t.desktop, t.phone.connect_any(&name).await.unwrap().unwrap());
    let start = std::time::Instant::now();
    drop(t);
    while UdpSocket::bind(at).is_err() {
        assert!(start.elapsed() < Duration::from_secs(2), "the port is still held");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
