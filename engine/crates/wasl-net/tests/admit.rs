//! An endpoint that lets in only some addresses says nothing at all to the others: not a
//! certificate, and none of the answers QUIC gives before there is a connection to refuse.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use tokio::net::UdpSocket;
use wasl_chunk::{ChunkList, Hash};
use wasl_net::stun::{self, StunConfig};
use wasl_net::{
    Admit, DeviceId, DeviceKey, Endpoint, IndexPage, PeerError, PeerLink, PeerResult, PeerService, ShareId,
};

const PAIR: ShareId = ShareId([7; 16]);

/// Counts the connections that ended.
#[derive(Default)]
struct Echo(AtomicUsize);

#[async_trait]
impl PeerService for Echo {
    fn disconnected(&self, _: DeviceId) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
    async fn shared(&self, _: DeviceId) -> Vec<ShareId> {
        vec![PAIR]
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
}

fn loopback() -> SocketAddr {
    "127.0.0.1:0".parse().unwrap()
}

/// A serving endpoint for key `n` that lets in what `admit` says, and trusts everyone.
fn device(n: u8, admit: Option<Admit>) -> Endpoint {
    device_at(loopback(), n, admit)
}

fn device_at(at: SocketAddr, n: u8, admit: Option<Admit>) -> Endpoint {
    let key = DeviceKey::from_seed(&[n; 32]);
    let e = Endpoint::bind_admitting(at, &key, Arc::new(|_| true), Arc::new(|_| false), admit).unwrap();
    e.serve(Arc::<Echo>::default());
    e
}

fn nobody() -> Option<Admit> {
    Some(Arc::new(|_| false))
}

/// A packet of a QUIC version nobody speaks: a server names the versions it knows, so scans for
/// open ports send it.
fn unknown_version() -> Vec<u8> {
    let mut p = vec![0u8; 1200];
    p[..7].copy_from_slice(&[0xc0, 0x1a, 0x2a, 0x3a, 0x4a, 8, 9]);
    p
}

/// A packet of a connection to `server` that is over, which a server answers with a reset. QUIC
/// checks that the connection ID is one it made, so a real one is read off the wire.
async fn stray(server: SocketAddr) -> Vec<u8> {
    let (near, far) = (
        UdpSocket::bind(loopback()).await.unwrap(),
        UdpSocket::bind(loopback()).await.unwrap(),
    );
    let to = near.local_addr().unwrap();
    let (tell, mut told) = tokio::sync::watch::channel(None);
    let relay = tokio::spawn(async move {
        let (mut out, mut back) = ([0u8; 2048], [0u8; 2048]);
        let mut client = None;
        loop {
            tokio::select! {
                Ok((n, from)) = near.recv_from(&mut out) => {
                    client = Some(from);
                    if out[0] & 0x80 == 0 {
                        let id: [u8; 8] = out[1..9].try_into().unwrap();
                        let _ = tell.send(Some(id));
                    }
                    let _ = far.send_to(&out[..n], server).await;
                }
                Ok((n, _)) = far.recv_from(&mut back) => {
                    let _ = near.send_to(&back[..n], client.unwrap()).await;
                }
            }
        }
    });
    let dialer = device(8, None);
    let link = dialer.connect(to, None).await.unwrap();
    link.shared().await.unwrap();
    let id = told.wait_for(Option::is_some).await.unwrap().unwrap();
    link.close();
    // The server forgets a closed connection after a moment.
    tokio::time::sleep(Duration::from_secs(1)).await;
    relay.abort();
    let mut p = vec![0x5a; 200];
    p[0] = 0x40;
    p[1..9].copy_from_slice(&id);
    p
}

/// The first packet a real device sends, as it reaches the other end.
async fn first_packet() -> Vec<u8> {
    let there = UdpSocket::bind(loopback()).await.unwrap();
    let to = there.local_addr().unwrap();
    let dialer = device(9, None);
    let dial = tokio::spawn(async move { dialer.connect(to, None).await.is_ok() });
    let mut buf = [0u8; 2048];
    let (n, _) = there.recv_from(&mut buf).await.unwrap();
    dial.abort();
    buf[..n].to_vec()
}

/// Whether anything comes back to `from` for `packet`.
async fn answered(from: &UdpSocket, packet: &[u8], to: SocketAddr) -> bool {
    from.send_to(packet, to).await.unwrap();
    let mut buf = [0u8; 2048];
    let got = tokio::time::timeout(Duration::from_millis(500), from.recv_from(&mut buf)).await;
    got.is_ok()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_address_that_is_not_let_in_gets_no_packet_back() {
    let home = Arc::new(AtomicBool::new(true));
    let now = home.clone();
    let server = device(1, Some(Arc::new(move |_| now.load(Ordering::SeqCst))));
    let to = server.local_addr().unwrap();
    let packets = [
        ("a first packet", first_packet().await),
        ("an unknown version", unknown_version()),
        ("a packet of a connection that is over", stray(to).await),
    ];
    // A fresh socket for each: what comes back can only be the answer to that packet.
    for (what, packet) in &packets {
        let from = UdpSocket::bind(loopback()).await.unwrap();
        // Otherwise silence would prove nothing.
        assert!(answered(&from, packet, to).await, "{what}");
    }
    home.store(false, Ordering::SeqCst);
    for (what, packet) in &packets {
        let from = UdpSocket::bind(loopback()).await.unwrap();
        assert!(!answered(&from, packet, to).await, "{what}");
    }
    let from = UdpSocket::bind(loopback()).await.unwrap();
    // Nobody is ever answered to this one, let in or not.
    let request = stun::encode_request(&stun::new_transaction());
    assert!(!answered(&from, &request, to).await, "STUN");
}

#[tokio::test(flavor = "multi_thread")]
async fn who_is_let_in_is_asked_again_while_the_endpoint_runs() {
    let home = Arc::new(AtomicBool::new(false));
    let now = home.clone();
    let server = device(1, Some(Arc::new(move |_| now.load(Ordering::SeqCst))));
    let to = server.local_addr().unwrap();
    let from = UdpSocket::bind(loopback()).await.unwrap();
    assert!(!answered(&from, &unknown_version(), to).await);
    home.store(true, Ordering::SeqCst);
    assert!(answered(&from, &unknown_version(), to).await);
    let client = device(2, None);
    let link = client.connect(to, None).await.unwrap();
    assert_eq!(vec![PAIR], link.shared().await.unwrap());
    home.store(false, Ordering::SeqCst);
    // An address let in a moment ago is not asked about again at once.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert!(!answered(&from, &unknown_version(), to).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_this_one_dials_can_answer_but_not_connect() {
    let shut = device(1, nobody());
    let other = device(2, None);
    let link = shut.connect(other.local_addr().unwrap(), None).await.unwrap();
    assert_eq!(vec![PAIR], link.shared().await.unwrap());
    // From the very address it dialed: the packets come in, the connection does not.
    let back = other.connect(shut.local_addr().unwrap(), None);
    let back = tokio::time::timeout(Duration::from_secs(2), back).await;
    assert!(!matches!(back, Ok(Ok(_))));
    assert_eq!(vec![PAIR], link.shared().await.unwrap(), "the link goes on");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_address_dialed_in_vain_is_shut_out_again() {
    let shut = Arc::new(device(1, nobody()));
    let to = shut.local_addr().unwrap();
    let there = UdpSocket::bind(loopback()).await.unwrap();
    let addr = there.local_addr().unwrap();
    let dialer = shut.clone();
    let dial = tokio::spawn(async move { dialer.connect(addr, None).await.is_ok() });
    let mut buf = [0u8; 2048];
    there.recv_from(&mut buf).await.unwrap();
    dial.abort();
    let _ = dial.await;
    // What the ending dial still sends is not an answer.
    while tokio::time::timeout(Duration::from_secs(2), there.recv_from(&mut buf))
        .await
        .is_ok()
    {}
    assert!(!answered(&there, &unknown_version(), to).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stun_server_this_device_asked_is_heard() {
    let responder = UdpSocket::bind(loopback()).await.unwrap();
    let server = responder.local_addr().unwrap();
    tokio::spawn(stun::respond(responder));
    let shut = device(1, nobody());
    let seen = shut.stun(server, &StunConfig::default()).await.unwrap();
    assert_eq!(shut.local_addr().unwrap(), seen);
}

#[tokio::test(flavor = "multi_thread")]
async fn closing_a_devices_connections_reaches_the_device_and_nobody_else() {
    let server = device(1, None);
    let to = server.local_addr().unwrap();
    let (two, three) = (device(2, None), device(3, None));
    let gone = two.connect(to, None).await.unwrap();
    let kept = three.connect(to, None).await.unwrap();
    let id = DeviceKey::from_seed(&[2; 32]).id();
    server.close_accepted(|peer| *peer != id, |_| false);
    tokio::time::timeout(Duration::from_secs(2), gone.closed())
        .await
        .expect("told at once");
    assert_eq!(vec![PAIR], kept.shared().await.unwrap());
}

/// A device at `listen` keeps the rule for what comes from `near`, and each reaches the other. The
/// rule and everyone who asks for a link's address see it in its own form.
async fn keeps_the_rule(listen: &str, near: &str) {
    let near: SocketAddr = near.parse().unwrap();
    let open = Arc::new(AtomicBool::new(false));
    let now = open.clone();
    let ours = near.ip();
    let admit: Admit = Arc::new(move |from| from.ip() == ours && now.load(Ordering::SeqCst));
    let server = device_at(listen.parse().unwrap(), 1, Some(admit));
    let port = server.local_addr().unwrap().port();
    let to = SocketAddr::new(near.ip(), port);
    let scan = UdpSocket::bind(near).await.unwrap();
    assert!(!answered(&scan, &unknown_version(), to).await, "{listen}: silent");
    open.store(true, Ordering::SeqCst);
    assert!(answered(&scan, &unknown_version(), to).await, "{listen}: let in");

    // Each reaches the other, the one for both kinds by the plain address too.
    let other = device_at(near, 2, None);
    let link = other.connect(to, None).await.unwrap();
    assert_eq!(vec![PAIR], link.shared().await.unwrap());
    let back = server.connect(other.local_addr().unwrap(), None).await.unwrap();
    assert_eq!(other.local_addr().unwrap(), back.remote_addr(), "{listen}");
    assert_eq!(vec![PAIR], back.shared().await.unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_rule_holds_over_ipv6() {
    keeps_the_rule("[::1]:0", "[::1]:0").await;
}

/// A socket for IPv6 and IPv4 names an IPv4 sender `::ffff:a.b.c.d`.
#[cfg(not(windows))]
#[tokio::test(flavor = "multi_thread")]
async fn the_rule_holds_for_ipv4_on_a_socket_for_both() {
    keeps_the_rule("[::ffff:127.0.0.1]:0", "127.0.0.1:0").await;
}

/// The real thing. Windows has no socket for both kinds on the loopback interface alone, and this
/// one can make its firewall ask, so there it runs only when asked for: `-- --ignored`.
#[cfg_attr(windows, ignore = "listens on every address")]
#[tokio::test(flavor = "multi_thread")]
async fn the_rule_holds_for_both_kinds_on_every_address() {
    // every address: this is what it tests. Not run on Windows unless asked for.
    keeps_the_rule("[::]:0", "127.0.0.1:0").await;
    keeps_the_rule("[::]:0", "[::1]:0").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_end_of_a_connection_that_was_used_is_told() {
    let key = DeviceKey::from_seed(&[1; 32]);
    let server = Endpoint::bind(loopback(), &key, Arc::new(|_| true)).unwrap();
    let service = Arc::<Echo>::default();
    server.serve(service.clone());
    let to = server.local_addr().unwrap();
    let other = device(2, None);
    // Two devices that dial each other close one of the two connections unused.
    other.connect(to, None).await.unwrap().close();
    let link = other.connect(to, None).await.unwrap();
    link.shared().await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(0, service.0.load(Ordering::SeqCst));
    link.close();
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        if service.0.load(Ordering::SeqCst) > 0 {
            break;
        }
    }
    assert_eq!(1, service.0.load(Ordering::SeqCst));
}
