//! The peer requests over real QUIC connections on the loopback interface.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use wasl_chunk::{Chunk, ChunkList, Hash};
use wasl_core::nway::Version;
use wasl_core::vv::VersionVector;
use wasl_net::peer::MAX_CHUNK_BYTES;
use wasl_net::{
    DeviceId, DeviceKey, Endpoint, IndexPage, LocalLink, PeerError, PeerLink, PeerResult, PeerService,
    QuicError, ShareId, Trust,
};

const PAIR: ShareId = ShareId([1; 16]);
const OTHER_PAIR: ShareId = ShareId([2; 16]);
const ENTRIES: u64 = 2500;

/// One shared pair held in memory, answering only the devices it is shared with.
struct Fake {
    shared_with: HashSet<DeviceId>,
    entries: Vec<(u64, String, Version)>,
    lists: HashMap<(String, Hash), ChunkList>,
    chunks: HashMap<Hash, Vec<u8>>,
    asked_by: Mutex<Vec<DeviceId>>,
    notified: Mutex<Vec<(DeviceId, ShareId, u64)>>,
    /// Whether the pair's way was left ([`PeerService::way_left`]).
    left: tokio::sync::watch::Sender<bool>,
    /// Whether the request for [`HELD`] was dropped unanswered.
    dropped: Arc<std::sync::atomic::AtomicBool>,
}

/// A chunk the fake never answers.
const HELD: Hash = [0xee; 32];

struct SetOnDrop(Arc<std::sync::atomic::AtomicBool>);

impl Drop for SetOnDrop {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

fn version(n: u64) -> Version {
    Version {
        is_dir: false,
        deleted: n.is_multiple_of(7),
        hash: Some(format!("{n:064x}")),
        size: n,
        mtime: n as i64,
        vv: VersionVector::new().ticked(n),
        author: n,
    }
}

fn big_chunk() -> Vec<u8> {
    (0..MAX_CHUNK_BYTES).map(|i| (i % 251) as u8).collect()
}

impl Fake {
    fn new(shared_with: &[DeviceId]) -> Self {
        let entries = (1..=ENTRIES)
            .map(|n| (n, format!("dir/file-{n}"), version(n)))
            .collect();
        let chunk = big_chunk();
        let hash = *blake3::hash(&chunk).as_bytes();
        let list = ChunkList {
            size: chunk.len() as u64,
            blake3: hash,
            chunks: vec![Chunk {
                offset: 0,
                len: chunk.len() as u32,
                hash,
            }],
        };
        Self {
            shared_with: shared_with.iter().copied().collect(),
            entries,
            lists: HashMap::from([(("big.bin".to_string(), hash), list)]),
            chunks: HashMap::from([
                (hash, chunk),
                (*blake3::hash(b"small").as_bytes(), b"small".to_vec()),
            ]),
            asked_by: Mutex::new(Vec::new()),
            notified: Mutex::new(Vec::new()),
            left: tokio::sync::watch::Sender::new(false),
            dropped: Arc::default(),
        }
    }

    fn check(&self, peer: DeviceId, pair: ShareId) -> PeerResult<()> {
        self.asked_by.lock().unwrap().push(peer);
        if pair == PAIR && self.shared_with.contains(&peer) {
            Ok(())
        } else {
            Err(PeerError::NotShared)
        }
    }
}

#[async_trait]
impl PeerService for Fake {
    async fn shared(&self, peer: DeviceId) -> Vec<ShareId> {
        self.asked_by.lock().unwrap().push(peer);
        if self.shared_with.contains(&peer) {
            vec![PAIR]
        } else {
            vec![]
        }
    }

    async fn changes_since(
        &self,
        peer: DeviceId,
        pair: ShareId,
        since: u64,
        limit: usize,
    ) -> PeerResult<IndexPage> {
        self.check(peer, pair)?;
        let after: Vec<_> = self.entries.iter().filter(|(seq, ..)| *seq > since).collect();
        let page: Vec<_> = after.iter().take(limit).collect();
        Ok(IndexPage {
            entries: page.iter().map(|(_, k, v)| (k.clone(), v.clone())).collect(),
            next_since: page.last().map_or(since, |(seq, ..)| *seq),
            more: after.len() > page.len(),
            waits_for_preview: false,
            waits_for_conditions: false,
            asked: Vec::new(),
        })
    }

    async fn chunk_list(
        &self,
        peer: DeviceId,
        pair: ShareId,
        key: &str,
        blake3: Hash,
    ) -> PeerResult<ChunkList> {
        self.check(peer, pair)?;
        self.lists
            .get(&(key.to_string(), blake3))
            .cloned()
            .ok_or(PeerError::Gone)
    }

    async fn chunk(&self, peer: DeviceId, pair: ShareId, hash: Hash) -> PeerResult<Vec<u8>> {
        self.check(peer, pair)?;
        if hash == HELD {
            let _held = SetOnDrop(self.dropped.clone());
            std::future::pending::<()>().await;
        }
        self.chunks.get(&hash).cloned().ok_or(PeerError::Gone)
    }

    async fn way_left(&self, _peer: DeviceId, _pair: ShareId) {
        let _ = self.left.subscribe().wait_for(|left| *left).await;
    }

    async fn notify(&self, peer: DeviceId, pair: ShareId, seq: u64) {
        self.asked_by.lock().unwrap().push(peer);
        self.notified.lock().unwrap().push((peer, pair, seq));
    }
}

fn key(n: u8) -> DeviceKey {
    DeviceKey::from_seed(&[n; 32])
}

fn trusting(keys: &[&DeviceKey]) -> Trust {
    let keys: HashSet<[u8; 32]> = keys.iter().map(|k| k.public()).collect();
    Arc::new(move |pk| keys.contains(pk))
}

fn loopback() -> SocketAddr {
    "127.0.0.1:0".parse().unwrap()
}

/// A serving endpoint for `key` with the fake service, trusting `trust`.
fn server(key: &DeviceKey, trust: Trust, service: Arc<Fake>) -> Endpoint {
    let endpoint = Endpoint::bind(loopback(), key, trust).unwrap();
    endpoint.serve(service);
    endpoint
}

/// Every [`PeerLink`] method against the fake, the same for any transport.
async fn exercise(link: &dyn PeerLink) {
    assert_eq!(link.shared().await.unwrap(), vec![PAIR]);

    // Paging: everything arrives once, in order, in pages no larger than asked.
    let mut since = 0;
    let mut keys = Vec::new();
    let mut pages = 0;
    loop {
        let page = link.changes_since(PAIR, since, 1000).await.unwrap();
        assert!(page.entries.len() <= 1000);
        pages += 1;
        keys.extend(page.entries.iter().map(|(k, _)| k.clone()));
        since = page.next_since;
        if !page.more {
            break;
        }
    }
    assert_eq!(pages, 3);
    assert_eq!(keys.len() as u64, ENTRIES);
    assert_eq!(keys.last().unwrap(), &format!("dir/file-{ENTRIES}"));
    let page = link.changes_since(PAIR, 10, 1).await.unwrap();
    assert_eq!(page.entries, vec![("dir/file-11".to_string(), version(11))]);
    // A limit above the maximum is lowered to it.
    let page = link.changes_since(PAIR, 0, usize::MAX).await.unwrap();
    assert_eq!(page.entries.len(), wasl_net::peer::MAX_PAGE_ENTRIES);
    assert!(page.more);

    let chunk = big_chunk();
    let hash = *blake3::hash(&chunk).as_bytes();
    let list = link.chunk_list(PAIR, "big.bin", hash).await.unwrap();
    assert_eq!(list.size, MAX_CHUNK_BYTES as u64);
    assert_eq!(list.chunks[0].hash, hash);
    assert_eq!(
        link.chunk_list(PAIR, "big.bin", [0; 32]).await,
        Err(PeerError::Gone)
    );

    let got = link.chunk(PAIR, hash).await.unwrap();
    assert!(got == chunk, "the 16 MiB chunk arrived changed");
    let small = *blake3::hash(b"small").as_bytes();
    assert_eq!(link.chunk(PAIR, small).await.unwrap(), b"small");
    assert_eq!(link.chunk(PAIR, [0; 32]).await, Err(PeerError::Gone));

    link.notify(PAIR, 77).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn every_request_works_over_quic_and_the_server_knows_who_asks() {
    let (a, b) = (key(1), key(2));
    let fake = Arc::new(Fake::new(&[b.id()]));
    let srv = server(&a, trusting(&[&b]), fake.clone());
    let client = Endpoint::bind(loopback(), &b, trusting(&[&a])).unwrap();
    let link = client
        .connect(srv.local_addr().unwrap(), Some(a.id()))
        .await
        .unwrap();
    assert_eq!(link.peer(), a.id());
    assert_eq!(client.id(), b.id());

    exercise(&link).await;

    let asked = fake.asked_by.lock().unwrap().clone();
    assert!(!asked.is_empty());
    assert!(asked.iter().all(|id| *id == b.id()), "{asked:?}");
    assert_eq!(*fake.notified.lock().unwrap(), vec![(b.id(), PAIR, 77)]);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_local_link_behaves_the_same() {
    let b = key(2);
    let fake = Arc::new(Fake::new(&[b.id()]));
    let link = LocalLink::new(b.id(), key(1).id(), fake);
    exercise(&link).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_run_concurrently_on_one_connection() {
    let (a, b) = (key(1), key(2));
    let srv = server(&a, trusting(&[&b]), Arc::new(Fake::new(&[b.id()])));
    let client = Endpoint::bind(loopback(), &b, trusting(&[&a])).unwrap();
    let link = Arc::new(client.connect(srv.local_addr().unwrap(), None).await.unwrap());
    let tasks: Vec<_> = (0..40)
        .map(|i| {
            let link = link.clone();
            tokio::spawn(async move { link.changes_since(PAIR, i, 5).await.unwrap().entries.len() })
        })
        .collect();
    for t in tasks {
        assert_eq!(t.await.unwrap(), 5);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pair_that_is_not_shared_is_refused() {
    let (a, b, c) = (key(1), key(2), key(3));
    // `c` is trusted by the transport but the pair is shared with `b` only.
    let srv = server(&a, trusting(&[&b, &c]), Arc::new(Fake::new(&[b.id()])));

    let bc = Endpoint::bind(loopback(), &b, trusting(&[&a])).unwrap();
    let link = bc.connect(srv.local_addr().unwrap(), None).await.unwrap();
    assert_eq!(
        link.changes_since(OTHER_PAIR, 0, 10).await,
        Err(PeerError::NotShared)
    );
    assert_eq!(link.chunk(OTHER_PAIR, [0; 32]).await, Err(PeerError::NotShared));
    assert_eq!(
        link.chunk_list(OTHER_PAIR, "x", [0; 32]).await,
        Err(PeerError::NotShared)
    );

    let cc = Endpoint::bind(loopback(), &c, trusting(&[&a])).unwrap();
    let link = cc.connect(srv.local_addr().unwrap(), None).await.unwrap();
    assert_eq!(link.shared().await.unwrap(), vec![]);
    assert_eq!(link.changes_since(PAIR, 0, 10).await, Err(PeerError::NotShared));
    assert_eq!(link.chunk(PAIR, [0; 32]).await, Err(PeerError::NotShared));
}

/// An answer is on its way until the other device has it: one that was written, but waits for the
/// network, is cut too.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_that_waits_for_the_network_is_cut_when_its_way_is_left() {
    let (a, b) = (key(1), key(2));
    let fake = Arc::new(Fake::new(&[b.id()]));
    let srv = server(&a, trusting(&[&b]), fake.clone());
    let to = srv.local_addr().unwrap();
    // A network between them that can lose all the server says.
    let front = tokio::net::UdpSocket::bind(loopback()).await.unwrap();
    let back = tokio::net::UdpSocket::bind(loopback()).await.unwrap();
    let addr = front.local_addr().unwrap();
    let lost = Arc::new(AtomicBool::new(false));
    let losing = lost.clone();
    let network = tokio::spawn(async move {
        let (mut there, mut here) = (vec![0; 65_536], vec![0; 65_536]);
        let mut client = None;
        loop {
            tokio::select! {
                Ok((n, from)) = front.recv_from(&mut there) => {
                    client = Some(from);
                    let _ = back.send_to(&there[..n], to).await;
                }
                Ok((n, _)) = back.recv_from(&mut here) => {
                    if let Some(client) = client.filter(|_| !losing.load(Ordering::SeqCst)) {
                        let _ = front.send_to(&here[..n], client).await;
                    }
                }
            }
        }
    });
    let client = Endpoint::bind(loopback(), &b, trusting(&[&a])).unwrap();
    let link = client.connect(addr, Some(a.id())).await.unwrap();
    let small = *blake3::hash(b"small").as_bytes();
    assert_eq!(link.chunk(PAIR, small).await.unwrap(), b"small");

    let asked = || fake.asked_by.lock().unwrap().len();
    let before = asked();
    lost.store(true, Ordering::SeqCst);
    let chunk = tokio::spawn(async move { link.chunk(PAIR, small).await });
    while asked() == before {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // The answer is written by then: there is nothing to wait for but the network.
    tokio::time::sleep(Duration::from_millis(200)).await;
    fake.left.send_replace(true);
    tokio::time::sleep(Duration::from_millis(50)).await;
    lost.store(false, Ordering::SeqCst);
    let got = tokio::time::timeout(Duration::from_secs(20), chunk).await;
    assert_eq!(got.unwrap().unwrap(), Err(PeerError::NotShared));
    network.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn an_untrusted_client_cannot_connect() {
    let (a, b, stranger) = (key(1), key(2), key(9));
    let fake = Arc::new(Fake::new(&[b.id(), stranger.id()]));
    let srv = server(&a, trusting(&[&b]), fake.clone());
    let client = Endpoint::bind(loopback(), &stranger, trusting(&[&a])).unwrap();
    let result = client.connect(srv.local_addr().unwrap(), None).await;
    // With TLS 1.3 the client can finish its side of the handshake before the server has checked
    // the client's certificate: the refusal then arrives as the connection closing on the first
    // request instead of as a connect error. Either way it fails and the server answered nothing.
    assert!(
        matches!(result, Err(QuicError::Connect(_)) | Err(QuicError::Protocol(_))),
        "{result:?}"
    );
    assert!(fake.asked_by.lock().unwrap().is_empty());

    // The server keeps accepting after the failed handshake.
    let good = Endpoint::bind(loopback(), &b, trusting(&[&a])).unwrap();
    let link = good.connect(srv.local_addr().unwrap(), None).await.unwrap();
    assert_eq!(link.shared().await.unwrap(), vec![PAIR]);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_untrusted_server_is_refused() {
    let (b, impostor) = (key(2), key(9));
    let fake = Arc::new(Fake::new(&[b.id()]));
    let srv = server(&impostor, trusting(&[&b]), fake.clone());
    let client = Endpoint::bind(loopback(), &b, trusting(&[&key(1)])).unwrap();
    let result = client.connect(srv.local_addr().unwrap(), None).await;
    // The refusal names the key it was shown, and nothing was asked of that device.
    match result {
        Err(QuicError::NotTrusted { found, .. }) => assert_eq!(impostor.id(), found),
        other => panic!("{other:?}"),
    }
    assert!(fake.asked_by.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn connecting_to_the_wrong_device_fails() {
    let (a, b, c) = (key(1), key(2), key(3));
    let srv = server(&a, trusting(&[&b]), Arc::new(Fake::new(&[b.id()])));
    // `c` would be trusted, but the device at that address is `a`.
    let client = Endpoint::bind(loopback(), &b, trusting(&[&a, &c])).unwrap();
    let addr = srv.local_addr().unwrap();
    assert!(client.connect(addr, Some(c.id())).await.is_err());
    assert!(client.connect(addr, Some(a.id())).await.is_ok());
}

#[tokio::test(flavor = "multi_thread")]
async fn pairing_trust_accepts_any_key() {
    let (a, b) = (key(1), key(2));
    let anyone: Trust = Arc::new(|_| true);
    let srv = server(&a, anyone.clone(), Arc::new(Fake::new(&[])));
    let client = Endpoint::bind(loopback(), &b, anyone).unwrap();
    let link = client.connect(srv.local_addr().unwrap(), None).await.unwrap();
    assert_eq!(link.peer(), a.id());
    assert_eq!(link.shared().await.unwrap(), vec![]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_closed_endpoint_stops_answering() {
    let (a, b) = (key(1), key(2));
    let srv = server(&a, trusting(&[&b]), Arc::new(Fake::new(&[b.id()])));
    let client = Endpoint::bind(loopback(), &b, trusting(&[&a])).unwrap();
    let link = client.connect(srv.local_addr().unwrap(), None).await.unwrap();
    srv.close();
    assert!(matches!(link.shared().await, Err(PeerError::Connection(_))));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_removed_while_connected_loses_its_connection() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let (a, b) = (key(1), key(2));
    let member = Arc::new(AtomicBool::new(true));
    let b_pk = b.public();
    let flag = member.clone();
    let trust: Trust = Arc::new(move |pk| *pk == b_pk && flag.load(Ordering::SeqCst));
    let srv = server(&a, trust, Arc::new(Fake::new(&[b.id()])));
    let client = Endpoint::bind(loopback(), &b, trusting(&[&a])).unwrap();
    let link = client.connect(srv.local_addr().unwrap(), None).await.unwrap();
    assert_eq!(link.shared().await.unwrap(), vec![PAIR]);

    member.store(false, Ordering::SeqCst);
    assert!(
        link.shared().await.is_err(),
        "the open connection no longer answers"
    );
}

/// Closing frees the port at once, also while a dial nobody answers is still winding down (quinn
/// keeps such a connection for seconds) and while the closed endpoint is still held.
#[tokio::test(flavor = "multi_thread")]
async fn a_closed_endpoint_gives_its_port_back() {
    let key = DeviceKey::generate().unwrap();
    let endpoint = Arc::new(Endpoint::bind(loopback(), &key, trusting(&[])).unwrap());
    let addr = endpoint.local_addr().unwrap();
    let silent = std::net::UdpSocket::bind(loopback()).unwrap();
    let (dialer, to) = (endpoint.clone(), silent.local_addr().unwrap());
    let dial = tokio::spawn(async move { dialer.connect(to, None).await.is_err() });
    let mut hello = [0; 2048];
    let _silent = tokio::task::spawn_blocking(move || silent.recv(&mut hello).map(|_| silent))
        .await
        .unwrap()
        .unwrap();
    endpoint.close();
    tokio::time::sleep(std::time::Duration::from_millis(900)).await;
    std::net::UdpSocket::bind(addr).unwrap();
    assert!(dial.await.unwrap());
    drop(endpoint);
}

/// Another program on one address of this computer gets everything sent there, answers to this
/// device included, so the port is in use although Windows would open it for all addresses.
#[tokio::test(flavor = "multi_thread")]
async fn a_port_held_on_one_address_is_in_use() {
    let key = DeviceKey::generate().unwrap();
    let held = std::net::UdpSocket::bind(loopback()).unwrap();
    // every address: refused before it opens, since the loopback port is held.
    let every = SocketAddr::from(([0, 0, 0, 0], held.local_addr().unwrap().port()));
    match Endpoint::bind(every, &key, trusting(&[])) {
        Err(wasl_net::QuicError::Bind(e)) => assert_eq!(std::io::ErrorKind::AddrInUse, e.kind()),
        other => panic!("opened: {other:?}"),
    }
}

/// A request held back (a speed limit) stops being answered once the asker gives it up, so it no
/// longer takes its turn at the limit.
#[tokio::test(flavor = "multi_thread")]
async fn a_chunk_request_the_asker_gave_up_is_dropped() {
    let (a, b) = (key(1), key(2));
    let fake = Arc::new(Fake::new(&[b.id()]));
    let srv = server(&a, trusting(&[&b]), fake.clone());
    let client = Endpoint::bind(loopback(), &b, trusting(&[&a])).unwrap();
    let link = client
        .connect(srv.local_addr().unwrap(), Some(a.id()))
        .await
        .unwrap();
    let asked = tokio::time::timeout(std::time::Duration::from_millis(500), link.chunk(PAIR, HELD));
    assert!(asked.await.is_err(), "held back");
    for _ in 0..100 {
        if fake.dropped.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("the request is still being answered");
}
