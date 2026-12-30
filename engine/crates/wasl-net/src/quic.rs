//! Devices talking to each other over QUIC (docs/DEVICE_SYNC.md §6, FR-N4).
//!
//! Each device presents a self-signed X.509 certificate wrapping its Ed25519 device key, and both
//! sides present one (mutual TLS 1.3, ALPN `wasl/1`). There are no certificate authorities, names
//! or validity dates: a certificate is accepted when the key inside it is one the caller's
//! [`Trust`] accepts (the group's devices, or any key while pairing), and the TLS handshake
//! signature is still verified so the peer proves it holds that key. The verified key gives the
//! peer's [`DeviceId`], which the server passes to every [`PeerService`] call and which
//! [`QuicLink::peer`] reports.
//!
//! TLS session resumption is off on both sides: a resumed session would skip the certificate
//! check, so a device removed from the group could come back on an old ticket.
//!
//! One connection per peer. Its first stream carries the [`Hello`] exchange; every request after
//! that gets its own bidirectional stream ([`crate::proto`]). A failed handshake or a broken
//! connection ends only that connection; the accept loop keeps going.
//!
//! The endpoint's UDP socket also carries this device's STUN requests ([`Endpoint::stun`]), so the
//! public address STUN reports is the one peers reach QUIC at (see [`crate::stun`]). The QUIC bit
//! is not greased, so QUIC packets never look like STUN (RFC 9443).

use std::collections::HashMap;
use std::fmt;
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn::{Connection, RecvStream, SendStream, VarInt};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{CertificateError, DigitallySignedStruct, DistinguishedName, SignatureScheme};
use wasl_chunk::{ChunkList, Hash};
use zeroize::Zeroizing;

use crate::compress::{self, Packed};
use crate::group::{GroupOp, MAX_OPS, OpId};
use crate::identity::{DeviceId, DeviceKey, parse_public_key};
use crate::peer::{
    About, IndexPage, MAX_GROUP_HEADS, MAX_OFFERS, MAX_PAGE_ENTRIES, Offer, PairReply, PairRound, PeerError,
    PeerLink, PeerResult, PeerService, ShareId,
};
use crate::proto::{
    self, Behind, Hello, MAX_ADDRESSES, MAX_FRAME_BYTES, MAX_REQUEST_BYTES, ProtoError, Request, Response,
    VersionRange,
};
use crate::stun::{self, Admit, Dialing, EndpointWire, Mux, MuxSocket, StunConfig, StunError};

/// The TLS application protocol name.
pub const ALPN: &[u8] = b"wasl/1";
/// Requests one peer may have open at once on a connection.
pub const MAX_STREAMS: u32 = 32;

/// The name a client puts in its TLS hello. Nobody checks it; certificates carry keys, not names.
const SERVER_NAME: &str = "wasl";
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
const KEEP_ALIVE: Duration = Duration::from_secs(10);
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// Longest wait for one answer; a full-size chunk over a slow link fits well within it.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
/// A chunk can take far longer: the other device may hold what it sends to a speed limit.
const CHUNK_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// How long a closing endpoint keeps its port to say goodbye.
const CLOSE_TIMEOUT: Duration = Duration::from_millis(500);
const CLOSE_VERSION: u32 = 1;
const CLOSE_PROTOCOL: u32 = 2;
const CLOSE_UNTRUSTED: u32 = 3;
/// The folders named in the reason ([`ShareId`]s, one after the other) are served another way only.
const CLOSE_OTHER_WAY: u32 = 4;
/// The device at the other end was removed from the group: told only to that device, over a connection
/// on which it proved its key.
const CLOSE_REMOVED: u32 = 5;
/// So many fit in the one packet a connection ends with. Of a folder past them the device learns only
/// that the connection ended.
const CLOSE_NAMES: usize = 60;

/// Closes `conn`, naming the folders `other_way` that its device may have another way only: on a slow
/// connection the end comes before it could ask. A device from before this sees a plain end.
fn close_naming(conn: &Connection, other_way: &[ShareId]) {
    if other_way.is_empty() {
        return conn.close(VarInt::from_u32(0), b"closing");
    }
    let names: Vec<u8> = other_way.iter().take(CLOSE_NAMES).flat_map(|s| s.0).collect();
    conn.close(VarInt::from_u32(CLOSE_OTHER_WAY), &names);
}

/// PKCS#8 v1 for an Ed25519 key: this prefix, then the 32-byte seed (RFC 8410).
const ED25519_PKCS8_PREFIX: [u8; 16] = [
    0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20,
];
/// SubjectPublicKeyInfo for an Ed25519 key: this prefix, then the 32-byte public key (RFC 8410).
const ED25519_SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

/// Decides whether a peer's Ed25519 public key may connect, e.g. `move |pk| group.trusts_key(pk)`.
pub type Trust = Arc<dyn Fn(&[u8; 32]) -> bool + Send + Sync>;

/// The open connections other devices made to this one, by the device each proved to be.
#[derive(Default)]
struct Accepted {
    next: AtomicU64,
    open: Mutex<HashMap<u64, (DeviceId, Connection)>>,
}

impl Accepted {
    fn open(&self) -> std::sync::MutexGuard<'_, HashMap<u64, (DeviceId, Connection)>> {
        self.open.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn add(self: &Arc<Self>, peer: DeviceId, conn: &Connection) -> AcceptedPlace {
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        self.open().insert(n, (peer, conn.clone()));
        AcceptedPlace(self.clone(), n)
    }
}

/// A connection's place in [`Accepted`], freed when its serving ends.
struct AcceptedPlace(Arc<Accepted>, u64);

impl Drop for AcceptedPlace {
    fn drop(&mut self) {
        self.0.open().remove(&self.1);
    }
}

/// Ends a connection whose device is not trusted; `removed`: because the group removed it.
fn close_untrusted(conn: &Connection, removed: bool) {
    let code = if removed { CLOSE_REMOVED } else { CLOSE_UNTRUSTED };
    conn.close(VarInt::from_u32(code), b"no longer trusted");
}

/// Whether the other end closed `conn` because its group removed this device. Only for a connection
/// that is confirmed ([`confirmed`]): before that anyone on the way could have said it.
fn says_removed(conn: &Connection) -> bool {
    matches!(
        conn.close_reason(),
        Some(quinn::ConnectionError::ApplicationClosed(end))
            if end.error_code == VarInt::from_u32(CLOSE_REMOVED)
    )
}

/// Whether the device `conn` was dialed to has confirmed the handshake, which only it can do (RFC 9001
/// section 4.1.2). A handshake that is complete here isn't enough: until this end has sent its last part,
/// packets protected by nothing but the connection's ID, which anyone on the way can read, still count.
fn confirmed(conn: &Connection) -> bool {
    conn.stats().frame_rx.handshake_done > 0
}

/// Called with a device that said its group removed this one.
type OnRemoved = Arc<Mutex<Option<Box<dyn Fn(DeviceId) + Send + Sync>>>>;

/// Whom a device that answers serves, and what it says or hears of removals.
#[derive(Clone)]
struct Who {
    trust: Trust,
    removed: Trust,
    on_removed: OnRemoved,
}

fn tell_removed(told: &OnRemoved, by: DeviceId) {
    if let Some(f) = told.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
        f(by);
    }
}

/// Why the transport could not start or reach a peer.
#[derive(Debug, thiserror::Error)]
pub enum QuicError {
    #[error("could not open the socket: {0}")]
    Bind(#[source] std::io::Error),
    #[error("TLS setup failed: {0}")]
    Tls(String),
    #[error("could not connect: {0}")]
    Connect(String),
    /// The device that answered holds a key this device does not trust, so it was refused. `found`
    /// is the key it showed; it was refused before it proved that it holds it, so `found` may pick
    /// the words for a person and nothing else.
    #[error("could not connect: {reason}")]
    NotTrusted { found: DeviceId, reason: String },
    #[error("reached {found}, not {expected}")]
    WrongPeer { expected: DeviceId, found: DeviceId },
    /// The two devices share no protocol version; `behind` is the one that must update, and
    /// `peer` is the other one, as its certificate named it.
    #[error("{}", match behind {
        Behind::This => "this device needs an update to talk to that one",
        Behind::Peer => "that device needs an update to talk to this one",
    })]
    NeedsUpdate { behind: Behind, peer: DeviceId },
    /// The device at the other end, which proved its key, says that its group removed this one.
    #[error("{by} removed this device from its group")]
    Removed { by: DeviceId },
    #[error(transparent)]
    Protocol(#[from] ProtoError),
}

impl From<QuicError> for PeerError {
    fn from(e: QuicError) -> Self {
        match e {
            QuicError::Protocol(p) => p.into(),
            QuicError::NeedsUpdate { .. } => PeerError::Protocol(e.to_string()),
            other => PeerError::Connection(other.to_string()),
        }
    }
}

/// Every address of this device, IPv4 and IPv6, at `port`: where a device listens unless told
/// otherwise. Without IPv6 on the system it is every IPv4 address.
pub fn every_address(port: u16) -> SocketAddr {
    // every address: what the apps listen on. Whoever calls this says why.
    SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), port)
}

/// `a`, with an IPv4 address in its own form: a socket for both kinds names it `::ffff:a.b.c.d`.
fn plain(a: SocketAddr) -> SocketAddr {
    match a {
        // Keeps the scope, which a link-local address needs.
        SocketAddr::V6(v6) if v6.ip().to_ipv4_mapped().is_none() => a,
        _ => SocketAddr::new(a.ip().to_canonical(), a.port()),
    }
}

fn in_use(e: &std::io::Error) -> bool {
    matches!(e.kind(), ErrorKind::AddrInUse | ErrorKind::PermissionDenied)
}

/// Opens the UDP socket at `addr`. At [`every_address`] it takes IPv4 too.
///
/// Windows opens a port on every address also while another program holds it on one of them, and
/// that program then gets all that is sent there. Other systems refuse. So on Windows the port is
/// opened on each address first, and those are let go once the real socket is open.
/// (`SO_EXCLUSIVEADDRUSE` would do it in one step, but needs unsafe code here.)
fn open_udp(addr: SocketAddr) -> std::io::Result<UdpSocket> {
    let _held = if cfg!(windows) && addr.ip().is_unspecified() && addr.port() != 0 {
        hold_each(addr)?
    } else {
        Vec::new()
    };
    if addr.is_ipv4() {
        return UdpSocket::bind(addr);
    }
    let both = open_both(addr);
    if addr.ip().is_unspecified() {
        // every address: only when the caller asked for it.
        or_ipv4(both, SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), addr.port()))
    } else {
        both
    }
}

/// A socket at the IPv6 address `addr`, whatever the system's default: for IPv4 as well at `[::]`
/// or an IPv4 address in its IPv6 form. IPv4 never reaches any other one, and Windows refuses the
/// IPv4 options QUIC then sets.
fn open_both(addr: SocketAddr) -> std::io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_only_v6(!addr.ip().is_unspecified() && addr.ip().to_canonical().is_ipv6())?;
    socket.bind(&addr.into())?;
    Ok(socket.into())
}

/// `both`, or a socket at the IPv4 address `v4` on a system without IPv6. A port in use stays an
/// error: the caller has its own way out of that.
fn or_ipv4(both: std::io::Result<UdpSocket>, v4: SocketAddr) -> std::io::Result<UdpSocket> {
    match both {
        Err(e) if !in_use(&e) => UdpSocket::bind(v4),
        other => other,
    }
}

/// The port of `every` opened on each address of this computer that it covers; an error if one is
/// in use.
fn hold_each(every: SocketAddr) -> std::io::Result<Vec<UdpSocket>> {
    let mine = if_addrs::get_if_addrs().unwrap_or_default();
    hold(covered(
        every,
        mine.iter().map(|i| (i.ip(), i.index.unwrap_or(0))),
    ))
}

/// What a socket at `every` covers on a computer with these addresses, each with the number of its
/// interface.
fn covered(every: SocketAddr, mine: impl Iterator<Item = (IpAddr, u32)>) -> Vec<SocketAddr> {
    let at = |ip: IpAddr| SocketAddr::new(ip, every.port());
    let mut each = vec![at(Ipv4Addr::LOCALHOST.into())];
    if every.is_ipv6() {
        each.push(at(Ipv6Addr::LOCALHOST.into()));
    }
    for (ip, index) in mine {
        let a = match ip {
            // A link-local address is one only together with its interface.
            IpAddr::V6(ip) if ip.is_unicast_link_local() => {
                SocketAddr::V6(SocketAddrV6::new(ip, every.port(), 0, index))
            }
            ip => at(ip),
        };
        if (a.is_ipv4() || every.is_ipv6()) && !each.contains(&a) {
            each.push(a);
        }
    }
    if every.is_ipv6() {
        // `[::]` opens beside another program's `0.0.0.0`, which then gets all the IPv4, and none
        // of the addresses above is refused for it.
        // every address: held for a moment, and only when the caller asked for it.
        each.push(at(Ipv4Addr::UNSPECIFIED.into()));
    }
    each
}

fn hold(each: Vec<SocketAddr>) -> std::io::Result<Vec<UdpSocket>> {
    let mut held = Vec::new();
    for a in each {
        match UdpSocket::bind(a) {
            Ok(s) => held.push(s),
            Err(e) if in_use(&e) => return Err(e),
            // An address that is gone or not ready: nothing can be sent there either.
            Err(_) => {}
        }
    }
    Ok(held)
}

/// A device's QUIC endpoint: serves its [`PeerService`] and connects to peers.
///
/// Must be created inside a Tokio runtime.
pub struct Endpoint {
    endpoint: quinn::Endpoint,
    socket: Arc<MuxSocket>,
    /// [`Endpoint::close`] was called.
    closed: AtomicBool,
    mux: Arc<Mux>,
    id: DeviceId,
    cert: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
    trust: Trust,
    /// Whether the group removed the device with this key.
    removed: Trust,
    on_removed: OnRemoved,
    admit: Option<Admit>,
    /// Connections other devices opened to this one.
    accepted: Arc<Accepted>,
    /// The most work this device does to compress a chunk it sends (lowered on battery).
    compression_cap: Arc<AtomicU8>,
    /// Compressions running for peers; see [`compress::MAX_PARALLEL`].
    compress_slots: Arc<tokio::sync::Semaphore>,
    /// The protocol versions this device offers at the hello.
    versions: VersionRange,
}

impl Endpoint {
    /// Opens a UDP socket at `addr` (port 0 picks one) for the device `key`, accepting peers that
    /// `trust` accepts.
    pub fn bind(addr: SocketAddr, key: &DeviceKey, trust: Trust) -> Result<Self, QuicError> {
        Self::bind_admitting(addr, key, trust, Arc::new(|_| false), None)
    }

    /// [`Endpoint::bind`], listening only to addresses `admit` lets in and to those this device
    /// dials. Anyone else gets no packet back, so cannot tell that a device is here, let alone
    /// which one: the TLS handshake would show them its certificate. Asked again as a connection
    /// goes on, with the endpoint locked: it must not wait for another lock that can be held for long.
    ///
    /// A key `trust` refuses is told that it was `removed` if it was, once its device has proved that it
    /// holds it: its connection is made and closed at once, with nothing answered. Every other key is
    /// refused during the handshake as before, with nothing said about why.
    pub fn bind_admitting(
        addr: SocketAddr,
        key: &DeviceKey,
        trust: Trust,
        removed: Trust,
        admit: Option<Admit>,
    ) -> Result<Self, QuicError> {
        let (cert, private) = certificate(key)?;
        let server = server_config(
            cert.clone(),
            private.clone_key(),
            Verifier::telling(trust.clone(), removed.clone()),
        )?;
        let runtime: Arc<dyn quinn::Runtime> = Arc::new(quinn::TokioRuntime);
        let udp = open_udp(addr).map_err(QuicError::Bind)?;
        let inner = runtime.wrap_udp_socket(udp).map_err(QuicError::Bind)?;
        let (socket, mux) = MuxSocket::new(inner, admit.clone()).map_err(QuicError::Bind)?;
        let mut config = quinn::EndpointConfig::default();
        config.grease_quic_bit(false);
        let endpoint =
            quinn::Endpoint::new_with_abstract_socket(config, Some(server), socket.clone(), runtime)
                .map_err(QuicError::Bind)?;
        Ok(Self {
            endpoint,
            socket,
            closed: AtomicBool::new(false),
            mux,
            id: key.id(),
            cert,
            key: private,
            trust,
            removed,
            on_removed: OnRemoved::default(),
            admit,
            accepted: Arc::default(),
            compression_cap: Arc::new(AtomicU8::new(compress::MAX_LEVEL)),
            compress_slots: Arc::new(tokio::sync::Semaphore::new(compress::MAX_PARALLEL)),
            versions: VersionRange::CURRENT,
        })
    }

    /// `f` hears of each device that says its group removed this one: when it is dialed, and when it ends
    /// a connection it made. One that ends a link says so there ([`QuicLink::closed_as_removed`]). It
    /// proved its key; whether it is a member of this device's group is for `f` to ask.
    pub fn on_removed(&self, f: impl Fn(DeviceId) + Send + Sync + 'static) {
        *self.on_removed.lock().unwrap_or_else(|p| p.into_inner()) = Some(Box::new(f));
    }

    /// Offers `range` at the hello instead of the versions this build speaks. For tests that play
    /// a device from another release; call before [`Endpoint::serve`] or connecting.
    #[doc(hidden)]
    pub fn with_protocol_range(mut self, range: VersionRange) -> Self {
        self.versions = range;
        self
    }

    /// Caps the zstd level this device uses for chunks it sends, whatever peers ask for (0 sends
    /// raw bytes). A phone on battery sets [`compress::LEVEL_LAN`].
    pub fn set_compression_cap(&self, level: u8) {
        self.compression_cap
            .store(level.min(compress::MAX_LEVEL), Ordering::Relaxed);
    }

    /// This device's ID.
    pub fn id(&self) -> DeviceId {
        self.id
    }

    /// The address the socket is bound to.
    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.endpoint.local_addr()
    }

    /// Answers peers with `service` until [`Endpoint::close`]. Spawns the accept loop and returns.
    pub fn serve(&self, service: Arc<dyn PeerService>) {
        let endpoint = self.endpoint.clone();
        let who = Who {
            trust: self.trust.clone(),
            removed: self.removed.clone(),
            on_removed: self.on_removed.clone(),
        };
        let cap = self.compression_cap.clone();
        let slots = self.compress_slots.clone();
        let versions = self.versions;
        let admit = self.admit.clone();
        let accepted = self.accepted.clone();
        tokio::spawn(async move {
            while let Some(incoming) = endpoint.accept().await {
                // The socket lets in the addresses this device dials too; a connection from one of
                // those is still refused.
                if admit
                    .as_ref()
                    .is_some_and(|a| !a(plain(incoming.remote_address())))
                {
                    // No answer, not even a refusal.
                    incoming.ignore();
                    continue;
                }
                tokio::spawn(serve_connection(
                    incoming,
                    service.clone(),
                    who.clone(),
                    accepted.clone(),
                    cap.clone(),
                    slots.clone(),
                    versions,
                ));
            }
        });
    }

    /// Closes the connections devices `keep` turns down have open to this one, at once, saying so to
    /// those that were `removed`.
    pub fn close_accepted(&self, keep: impl Fn(&DeviceId) -> bool, removed: impl Fn(&DeviceId) -> bool) {
        for (peer, conn) in self.accepted.open().values() {
            if !keep(peer) {
                close_untrusted(conn, removed(peer));
            }
        }
    }

    /// Closes the connections devices have open to this one from an address `beyond` is true for,
    /// naming the folders each may have `other_way` only.
    pub fn close_accepted_from(
        &self,
        beyond: impl Fn(DeviceId, SocketAddr) -> bool,
        other_way: impl Fn(DeviceId, SocketAddr) -> Vec<ShareId>,
    ) {
        // Asked without the lock: it may take a while, and every new connection needs the lock.
        let open: Vec<_> = self.accepted.open().values().cloned().collect();
        for (peer, conn) in open {
            let from = plain(conn.remote_address());
            if beyond(peer, from) {
                close_naming(&conn, &other_way(peer, from));
            }
        }
    }

    /// Connects to the device at `addr`. With `expected`, any other device is refused during the
    /// handshake, before this device shows its own certificate.
    pub async fn connect(&self, addr: SocketAddr, expected: Option<DeviceId>) -> Result<QuicLink, QuicError> {
        self.dial(addr, expected, self.trust.clone()).await
    }

    /// Connects to the device at `addr`, accepting only a peer `trust` accepts instead of the
    /// endpoint's own trust. The peer's certificate is checked before this device shows its own,
    /// so a peer `trust` refuses never sees who this is (security review 2026-10: discovery dials
    /// with members only, even while a pairing code lets anyone in).
    pub async fn connect_trusting(&self, addr: SocketAddr, trust: Trust) -> Result<QuicLink, QuicError> {
        self.dial(addr, None, trust).await
    }

    async fn dial(
        &self,
        addr: SocketAddr,
        expected: Option<DeviceId>,
        trust: Trust,
    ) -> Result<QuicLink, QuicError> {
        let trust = match expected {
            None => trust,
            Some(id) => {
                Arc::new(move |pk: &[u8; 32]| DeviceId::from_public_key(pk) == id && trust(pk)) as Trust
            }
        };
        let addr = plain(addr);
        // Its answers are let in, wherever it is: the person here, or a pair on the internet, asked
        // for it.
        let dialing = self.socket.dialing(addr);
        let verifier = Verifier::new(trust);
        let config = client_config(self.cert.clone(), self.key.clone_key(), verifier.clone())?;
        let conn = self
            .endpoint
            .connect_with(config, addr, SERVER_NAME)
            .map_err(|e| QuicError::Connect(e.to_string()))?
            .await
            .map_err(|e| match verifier.refused.get() {
                Some(pk) => QuicError::NotTrusted {
                    found: DeviceId::from_public_key(pk),
                    reason: e.to_string(),
                },
                None => QuicError::Connect(e.to_string()),
            })?;
        let peer =
            peer_id(&conn).ok_or_else(|| QuicError::Connect("the peer sent no usable certificate".into()))?;
        if let Some(expected) = expected.filter(|e| *e != peer) {
            conn.close(VarInt::from_u32(CLOSE_PROTOCOL), b"wrong device");
            return Err(QuicError::WrongPeer {
                expected,
                found: peer,
            });
        }
        match tokio::time::timeout(HELLO_TIMEOUT, hello(&conn, self.versions, peer)).await {
            Ok(Ok(version)) => Ok(QuicLink {
                conn,
                peer,
                version,
                _dialing: Arc::new(dialing),
                level: Arc::new(AtomicU8::new(compress::LEVEL_INTERNET)),
                stats: Arc::new(WireStats::default()),
            }),
            Ok(Err(_)) if confirmed(&conn) && says_removed(&conn) => {
                tell_removed(&self.on_removed, peer);
                Err(QuicError::Removed { by: peer })
            }
            Ok(Err(e)) => Err(e),
            Err(_) => {
                conn.close(VarInt::from_u32(CLOSE_PROTOCOL), b"no hello");
                Err(QuicError::Connect("the peer did not answer the hello".into()))
            }
        }
    }

    /// Asks the STUN `server` for the public address of this endpoint's socket: where peers on
    /// the internet may reach it (behind an endpoint-independent NAT). Sent on the QUIC socket
    /// itself; see [`crate::stun`].
    pub async fn stun(&self, server: SocketAddr, cfg: &StunConfig) -> Result<SocketAddr, StunError> {
        let tx = stun::new_transaction();
        let mut wire = EndpointWire::new(self.socket.clone(), &self.mux, tx)?;
        stun::transact(&mut wire, server, tx, cfg).await
    }

    /// Closes every connection, stops serving and, once the peers have been told, frees the port.
    /// A second call does nothing, so it never cuts the goodbye of the first one short.
    pub fn close(&self) {
        if self.closed.swap(true, Ordering::Relaxed) {
            return;
        }
        self.endpoint.close(VarInt::from_u32(0), b"closing");
        let socket = self.socket.clone();
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            socket.release();
            return;
        };
        let endpoint = self.endpoint.clone();
        rt.spawn(async move {
            let _ = tokio::time::timeout(CLOSE_TIMEOUT, endpoint.wait_idle()).await;
            socket.release();
        });
    }

    /// After [`Endpoint::close`]: waits until the peers were told, a moment at most. A process that ends
    /// before that leaves them with connections that look open.
    pub async fn said_goodbye(&self) {
        let _ = tokio::time::timeout(CLOSE_TIMEOUT, self.endpoint.wait_idle()).await;
    }
}

impl fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Endpoint")
            .field("id", &self.id)
            .field("addr", &self.endpoint.local_addr().ok())
            .finish_non_exhaustive()
    }
}

/// A connection to one peer, asking it through [`PeerLink`].
#[derive(Debug, Clone)]
pub struct QuicLink {
    conn: Connection,
    peer: DeviceId,
    /// The protocol version both ends agreed on.
    version: u8,
    /// The zstd level asked for chunks (0: raw only). Set from the path: see [`compress`].
    level: Arc<AtomicU8>,
    stats: Arc<WireStats>,
    /// Lets this peer's packets in while the link lives.
    _dialing: Arc<Dialing>,
}

/// Chunk bytes received on a link: as used, and as they travelled.
#[derive(Debug, Default)]
pub struct WireStats {
    raw: AtomicU64,
    wire: AtomicU64,
}

impl QuicLink {
    /// Whether the connection is still open (the peer has not gone away).
    pub fn is_open(&self) -> bool {
        self.conn.close_reason().is_none()
    }

    /// Whether this and `other` are one connection.
    pub fn is_same(&self, other: &QuicLink) -> bool {
        self.conn.stable_id() == other.conn.stable_id()
    }

    /// Whether the peer still answers on this connection. One that lost its power or its network
    /// closes nothing, and the connection looks open until it idles out. Asks something small, and
    /// is true at the first sign of the peer, which during a transfer comes at once.
    ///
    /// Only what the peer encrypted for this connection counts: a device that started again at the
    /// same address sends back packets of no connection.
    pub async fn answers(&self, within: Duration) -> bool {
        let heard = || {
            let f = self.conn.stats().frame_rx;
            f.acks + f.stream
        };
        let before = heard();
        let sign = async {
            while heard() == before {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let asked = async {
            tokio::select! {
                _ = self.exchange(&Request::Shared) => {}
                _ = sign => {}
            }
        };
        tokio::time::timeout(within, asked).await.is_ok() && self.is_open()
    }

    /// Resolves when the connection closes, for any reason.
    pub async fn closed(&self) {
        self.conn.closed().await;
    }

    /// Sets the zstd level asked for chunks from now on (0: raw bytes only).
    pub fn set_compression(&self, level: u8) {
        self.level
            .store(level.min(compress::MAX_LEVEL), Ordering::Relaxed);
    }

    /// Chunk bytes received so far: (raw, on the wire).
    pub fn chunk_bytes(&self) -> (u64, u64) {
        (
            self.stats.raw.load(Ordering::Relaxed),
            self.stats.wire.load(Ordering::Relaxed),
        )
    }

    /// The protocol version this link speaks: the highest both devices support.
    pub fn version(&self) -> u8 {
        self.version
    }

    /// The peer's address.
    pub fn remote_addr(&self) -> SocketAddr {
        plain(self.conn.remote_address())
    }

    /// Closes the connection.
    pub fn close(&self) {
        self.conn.close(VarInt::from_u32(0), b"closing");
    }

    /// Whether the peer closed the connection because its group removed this device. A link had its hello
    /// answered, so it is confirmed.
    pub fn closed_as_removed(&self) -> bool {
        says_removed(&self.conn)
    }

    /// Closes the connection to a device the group removed, and says so.
    pub fn close_removed(&self) {
        close_untrusted(&self.conn, true);
    }

    /// Closes the connection, naming the folders the peer may have `other_way` only.
    pub fn close_for_other_way(&self, other_way: &[ShareId]) {
        close_naming(&self.conn, other_way);
    }

    /// Whether the peer closed the connection saying that it serves `share` another way only.
    pub fn closed_for_other_way(&self, share: ShareId) -> bool {
        match self.conn.close_reason() {
            Some(quinn::ConnectionError::ApplicationClosed(end)) => {
                end.error_code == VarInt::from_u32(CLOSE_OTHER_WAY)
                    && end.reason.as_chunks::<16>().0.contains(&share.0)
            }
            _ => false,
        }
    }

    /// Tells the peer the name this device goes by and returns the peer's. A peer from before
    /// this answers with a protocol error and keeps serving.
    pub async fn exchange_names(&self, mine: &str) -> PeerResult<String> {
        match self.request(&Request::Name(mine.to_owned())).await? {
            Response::Name(theirs) => Ok(theirs),
            other => Err(unexpected(&other)),
        }
    }

    /// One request and its answer, bounded: a peer whose connection stays alive (keep-alives keep it
    /// from idling out) but that never answers must not hold a sync forever (perf audit 2026-10-29).
    async fn request(&self, req: &Request) -> PeerResult<Response> {
        let limit = match req {
            Request::Chunk { .. } => CHUNK_TIMEOUT,
            _ => REQUEST_TIMEOUT,
        };
        tokio::time::timeout(limit, self.exchange(req))
            .await
            .map_err(|_| PeerError::Connection(format!("no answer in {} s", limit.as_secs())))?
    }

    async fn exchange(&self, req: &Request) -> PeerResult<Response> {
        let (mut send, mut recv) = self
            .conn
            .open_bi()
            .await
            .map_err(|e| PeerError::Connection(e.to_string()))?;
        proto::write_frame(&mut send, &proto::encode(req)).await?;
        send.finish().map_err(|e| PeerError::Connection(e.to_string()))?;
        let body = match proto::read_frame(&mut recv, MAX_FRAME_BYTES).await {
            // An answer cut on its way ([`PeerService::way_left`]) is refused like one not begun.
            Err(proto::ProtoError::Io(_))
                if recv.received_reset().await.ok().flatten() == Some(VarInt::from_u32(CLOSE_UNTRUSTED)) =>
            {
                return Err(PeerError::NotShared);
            }
            read => read?,
        };
        match proto::decode_response(&body)? {
            Response::Error(e) => Err(e),
            resp => Ok(resp),
        }
    }
}

fn unexpected(resp: &Response) -> PeerError {
    let name = match resp {
        Response::Shared(_) => "Shared",
        Response::Page(_) => "Page",
        Response::ChunkList(_) => "ChunkList",
        Response::Chunk(_) => "Chunk",
        Response::ChunkZstd { .. } => "ChunkZstd",
        Response::Notified => "Notified",
        Response::Pair(_) => "Pair",
        Response::Group(_) => "Group",
        Response::Offers(_) => "Offers",
        Response::Name(_) => "Name",
        Response::Addresses(_) => "Addresses",
        Response::About(_) => "About",
        Response::OtherWay(_) => "OtherWay",
        Response::Error(_) => "Error",
    };
    PeerError::Protocol(format!("unexpected {name} response"))
}

#[async_trait]
impl PeerLink for QuicLink {
    fn peer(&self) -> DeviceId {
        self.peer
    }

    async fn shared(&self) -> PeerResult<Vec<ShareId>> {
        match self.request(&Request::Shared).await? {
            Response::Shared(pairs) => Ok(pairs),
            other => Err(unexpected(&other)),
        }
    }

    async fn changes_since(&self, pair: ShareId, since: u64, limit: usize) -> PeerResult<IndexPage> {
        let limit = limit.min(MAX_PAGE_ENTRIES);
        let req = Request::ChangesSince {
            pair,
            since,
            limit: limit as u32,
        };
        match self.request(&req).await? {
            Response::Page(page) if page.entries.len() > limit => {
                Err(PeerError::Protocol("page larger than asked".into()))
            }
            Response::Page(page) => Ok(page),
            other => Err(unexpected(&other)),
        }
    }

    async fn chunk_list(&self, pair: ShareId, key: &str, blake3: Hash) -> PeerResult<ChunkList> {
        let req = Request::ChunkList {
            pair,
            key: key.to_string(),
            blake3,
        };
        if let Err(e) = req.check() {
            return Err(e.into());
        }
        match self.request(&req).await? {
            Response::ChunkList(list) if list.blake3 != blake3 => {
                Err(PeerError::Protocol("chunk list for other content".into()))
            }
            Response::ChunkList(list) => Ok(list),
            other => Err(unexpected(&other)),
        }
    }

    async fn chunk(&self, pair: ShareId, hash: Hash) -> PeerResult<Vec<u8>> {
        let zstd = self.level.load(Ordering::Relaxed);
        let (raw, wire) = match self.request(&Request::Chunk { pair, hash, zstd }).await? {
            Response::Chunk(bytes) => {
                let n = bytes.len();
                (bytes, n)
            }
            Response::ChunkZstd { len, data } if zstd > 0 => {
                let n = data.len();
                let raw = tokio::task::spawn_blocking(move || compress::unpack(len, &data))
                    .await
                    .map_err(|e| PeerError::Connection(e.to_string()))?
                    .map_err(PeerError::Protocol)?;
                (raw, n)
            }
            other => return Err(unexpected(&other)),
        };
        self.stats.raw.fetch_add(raw.len() as u64, Ordering::Relaxed);
        self.stats.wire.fetch_add(wire as u64, Ordering::Relaxed);
        Ok(raw)
    }

    async fn notify(&self, pair: ShareId, seq: u64) -> PeerResult<()> {
        match self.request(&Request::Notify { pair, seq }).await? {
            Response::Notified => Ok(()),
            other => Err(unexpected(&other)),
        }
    }

    async fn pair(&self, round: PairRound) -> PeerResult<PairReply> {
        match self.request(&Request::Pair(round)).await? {
            Response::Pair(reply) => Ok(reply),
            other => Err(unexpected(&other)),
        }
    }

    async fn group_ops(&self, heads: Vec<OpId>) -> PeerResult<Vec<GroupOp>> {
        let mut heads = heads;
        heads.truncate(MAX_GROUP_HEADS);
        match self.request(&Request::Group { heads }).await? {
            Response::Group(ops) if ops.len() <= MAX_OPS => Ok(ops),
            other => Err(unexpected(&other)),
        }
    }

    async fn group_changed(&self) -> PeerResult<()> {
        match self.request(&Request::GroupChanged).await? {
            Response::Notified => Ok(()),
            other => Err(unexpected(&other)),
        }
    }

    async fn offers(&self) -> PeerResult<Vec<Offer>> {
        match self.request(&Request::Offers).await {
            Ok(Response::Offers(offers)) => Ok(offers),
            Ok(other) => Err(unexpected(&other)),
            // A device from before offers cannot decode the request and says so with a protocol
            // error (docs/INTRODUCTIONS.md §5); so does an answer over the limits. Both stay
            // errors: read as "offers nothing", they made the caller drop every offer kept from
            // that device, so a declined offer came back as new (review of #28). A device from
            // before offers never made one, so nothing it offered is lost.
            Err(e) => Err(e),
        }
    }

    async fn addresses(&self, ours: Vec<SocketAddr>) -> PeerResult<Vec<SocketAddr>> {
        match self.request(&Request::Addresses(ours)).await? {
            Response::Addresses(theirs) => Ok(theirs),
            other => Err(unexpected(&other)),
        }
    }

    async fn about(&self) -> PeerResult<About> {
        match self.request(&Request::About).await? {
            Response::About(about) => Ok(about),
            other => Err(unexpected(&other)),
        }
    }

    async fn other_way(&self, pair: ShareId) -> PeerResult<bool> {
        match self.request(&Request::OtherWay(pair)).await? {
            Response::OtherWay(refused) => Ok(refused),
            other => Err(unexpected(&other)),
        }
    }
}

/// The client side of the hello: says our versions, hears theirs, and settles on the highest
/// both support.
async fn hello(conn: &Connection, ours: VersionRange, peer: DeviceId) -> Result<u8, QuicError> {
    let broken = |e: &dyn fmt::Display| QuicError::Connect(e.to_string());
    let (mut send, mut recv) = conn.open_bi().await.map_err(|e| broken(&e))?;
    proto::write_frame(&mut send, &proto::encode(&Hello::offering(ours))).await?;
    send.finish().map_err(|e| broken(&e))?;
    let reply: Hello = match proto::read_frame(&mut recv, MAX_REQUEST_BYTES).await {
        Ok(body) => proto::decode(&body)?,
        // A peer that refused our certificate closes the connection instead of answering.
        Err(ProtoError::Io(_) | ProtoError::Closed) => {
            let reason = conn.close_reason().map(|r| r.to_string());
            return Err(QuicError::Connect(
                reason.unwrap_or_else(|| "the peer closed the connection".into()),
            ));
        }
        Err(e) => return Err(e.into()),
    };
    let theirs = reply.range();
    match ours.highest_common(theirs) {
        Some(version) => Ok(version),
        None => {
            conn.close(VarInt::from_u32(CLOSE_VERSION), b"unsupported protocol version");
            Err(QuicError::NeedsUpdate {
                behind: ours.behind(theirs),
                peer,
            })
        }
    }
}

/// The server side of one connection: the hello, then one task per request stream.
/// Trust is asked again before every request, so a device removed from the group is not served on
/// an open connection either; [`Endpoint::close_accepted`] ends it without waiting for a request.
async fn serve_connection(
    incoming: quinn::Incoming,
    service: Arc<dyn PeerService>,
    who: Who,
    accepted: Arc<Accepted>,
    cap: Arc<AtomicU8>,
    slots: Arc<tokio::sync::Semaphore>,
    versions: VersionRange,
) {
    // Proven by the handshake, which needs answers sent there. A later packet can name any other.
    let from = plain(incoming.remote_address());
    let Ok(conn) = incoming.await else {
        return;
    };
    let Some(pk) = peer_key(&conn) else {
        conn.close(VarInt::from_u32(CLOSE_PROTOCOL), b"no certificate");
        return;
    };
    let peer = DeviceId::from_public_key(&pk);
    let _place = accepted.add(peer, &conn);
    // Asked once more now that the connection can be found: a device removed during its handshake
    // is either refused here or closed by [`Endpoint::close_accepted`].
    if !(who.trust)(&pk) {
        let removed = (who.removed)(&pk);
        // Its hello, which nothing answers, comes after it knows that this device is the one it dialed:
        // a close before that isn't believed. The streams are held until the close: dropped before it,
        // they would end, and the caller could read that as an empty answer without a reason.
        let _hello = match removed {
            true => tokio::time::timeout(HELLO_TIMEOUT, conn.accept_bi()).await.ok(),
            false => None,
        };
        close_untrusted(&conn, removed);
        return;
    }
    match tokio::time::timeout(HELLO_TIMEOUT, answer_hello(&conn, versions)).await {
        Ok(Ok(true)) => {}
        Ok(Ok(false)) => {
            // Leave the peer time to read our version before closing.
            let _ = tokio::time::timeout(HELLO_TIMEOUT, conn.closed()).await;
            conn.close(VarInt::from_u32(CLOSE_VERSION), b"unsupported protocol version");
            return;
        }
        _ => {
            conn.close(VarInt::from_u32(CLOSE_PROTOCOL), b"bad hello");
            return;
        }
    }
    service.connected(peer, from);
    let mut asked = false;
    while let Ok((send, recv)) = conn.accept_bi().await {
        if !(who.trust)(&pk) {
            close_untrusted(&conn, (who.removed)(&pk));
            return;
        }
        asked = true;
        let level_cap = cap.load(Ordering::Relaxed);
        let squeeze = Squeeze {
            level_cap,
            slots: slots.clone(),
        };
        // Where the request comes from now (QUIC lets an address change mid-connection).
        let answering = service
            .for_remote(plain(conn.remote_address()))
            .unwrap_or_else(|| service.clone());
        tokio::spawn(serve_stream(peer, answering, send, recv, squeeze));
    }
    if says_removed(&conn) {
        tell_removed(&who.on_removed, peer);
    }
    if asked {
        service.disconnected(peer);
    }
}

/// Answers the client's hello with the version chosen and our range. `false` when the two ranges
/// share no version.
async fn answer_hello(conn: &Connection, ours: VersionRange) -> Result<bool, QuicError> {
    let (mut send, mut recv) = conn
        .accept_bi()
        .await
        .map_err(|e| QuicError::Connect(e.to_string()))?;
    let theirs: Hello = proto::decode(&proto::read_frame(&mut recv, MAX_REQUEST_BYTES).await?)?;
    let chosen = ours.highest_common(theirs.range());
    proto::write_frame(&mut send, &proto::encode(&Hello::answering(ours, chosen))).await?;
    send.finish().map_err(|e| QuicError::Connect(e.to_string()))?;
    Ok(chosen.is_some())
}

async fn serve_stream(
    peer: DeviceId,
    service: Arc<dyn PeerService>,
    mut send: SendStream,
    mut recv: RecvStream,
    squeeze: Squeeze,
) {
    let request = proto::read_frame(&mut recv, MAX_REQUEST_BYTES)
        .await
        .and_then(|body| proto::decode_request(&body));
    let mut pair = None;
    let response = match request {
        Ok(req) => {
            pair = files_of(&req);
            tokio::select! {
                biased;
                () = way_left(service.as_ref(), peer, pair) => Response::Error(PeerError::NotShared),
                // The asker gave up, or is gone: a held answer (a speed limit) stops taking its turn.
                _ = send.stopped() => return,
                response = answer(service.as_ref(), peer, req, &squeeze) => response,
            }
        }
        Err(e) => {
            let _ = recv.stop(VarInt::from_u32(CLOSE_PROTOCOL));
            Response::Error(e.into())
        }
    };
    let refused = matches!(response, Response::Error(_));
    let sent = async {
        if proto::write_frame(&mut send, &proto::encode(&response))
            .await
            .is_ok()
        {
            let _ = send.finish();
            // What was written may wait here for a slow network: it counts as sent once it is there.
            let _ = send.stopped().await;
        }
    };
    let cut = tokio::select! {
        biased;
        () = way_left(service.as_ref(), peer, pair.filter(|_| !refused)) => true,
        () = sent => false,
    };
    if cut {
        let _ = send.reset(VarInt::from_u32(CLOSE_UNTRUSTED));
    }
}

/// The pair whose files, or what is known about them, `req` asks for.
fn files_of(req: &Request) -> Option<ShareId> {
    match req {
        Request::ChangesSince { pair, .. }
        | Request::ChunkList { pair, .. }
        | Request::Chunk { pair, .. } => Some(*pair),
        _ => None,
    }
}

/// [`PeerService::way_left`] for an answer about `pair`; never ends for any other.
async fn way_left(service: &dyn PeerService, peer: DeviceId, pair: Option<ShareId>) {
    match pair {
        Some(pair) => service.way_left(peer, pair).await,
        None => std::future::pending().await,
    }
}

/// What this device spends compressing chunks for one request: the level cap, and the shared
/// slots for compressions running at once.
struct Squeeze {
    level_cap: u8,
    slots: Arc<tokio::sync::Semaphore>,
}

async fn answer(service: &dyn PeerService, peer: DeviceId, req: Request, squeeze: &Squeeze) -> Response {
    let result = match req {
        Request::Shared => Ok(Response::Shared(service.shared(peer).await)),
        Request::ChangesSince { pair, since, limit } => {
            let limit = (limit as usize).min(MAX_PAGE_ENTRIES);
            match service.changes_since(peer, pair, since, limit).await {
                Ok(page) if page.entries.len() > limit => Err(PeerError::Remote(
                    "the index returned a page larger than asked".into(),
                )),
                other => other.map(Response::Page),
            }
        }
        Request::ChunkList { pair, key, blake3 } => service
            .chunk_list(peer, pair, &key, blake3)
            .await
            .map(Response::ChunkList),
        Request::Chunk { pair, hash, zstd } => match service.chunk(peer, pair, hash).await {
            Ok(bytes) => {
                // The asker's wish within this device's budget, off the async threads. When every
                // compression slot is busy the chunk goes raw rather than queueing CPU work a peer
                // asked for.
                let level = zstd.min(squeeze.level_cap);
                let slot = (level > 0)
                    .then(|| squeeze.slots.clone().try_acquire_owned().ok())
                    .flatten();
                let packed = match slot {
                    None => Ok(Packed::Raw(bytes)),
                    Some(slot) => tokio::task::spawn_blocking(move || {
                        let packed = compress::pack(bytes, level);
                        drop(slot);
                        packed
                    })
                    .await
                    .map_err(|e| PeerError::Remote(e.to_string())),
                };
                packed.map(|p| match p {
                    Packed::Raw(bytes) => Response::Chunk(bytes),
                    Packed::Zstd { len, data } => Response::ChunkZstd { len, data },
                })
            }
            Err(e) => Err(e),
        },
        Request::Notify { pair, seq } => {
            service.notify(peer, pair, seq).await;
            Ok(Response::Notified)
        }
        Request::Pair(round) => service.pair(peer, round).await.map(Response::Pair),
        Request::Group { heads } => service.group_ops(peer, heads).await.map(Response::Group),
        Request::GroupChanged => {
            service.group_changed(peer).await;
            Ok(Response::Notified)
        }
        Request::Name(theirs) => service.name(peer, theirs).await.map(Response::Name),
        Request::Offers => {
            let mut offers = service.offers(peer).await;
            offers.truncate(MAX_OFFERS);
            Ok(Response::Offers(offers))
        }
        Request::Addresses(theirs) => {
            let mut ours = service.addresses(peer, theirs).await;
            ours.truncate(MAX_ADDRESSES);
            Ok(Response::Addresses(ours))
        }
        Request::About => Ok(Response::About(service.about(peer).await)),
        Request::OtherWay(pair) => Ok(Response::OtherWay(service.other_way(peer, pair).await)),
    };
    let response = result.unwrap_or_else(Response::Error);
    match response.check() {
        Ok(()) => response,
        Err(e) => Response::Error(PeerError::Remote(format!(
            "this device produced an invalid answer: {e}"
        ))),
    }
}

/// The device ID behind the certificate the peer proved during the handshake.
fn peer_id(conn: &Connection) -> Option<DeviceId> {
    peer_key(conn).map(|pk| DeviceId::from_public_key(&pk))
}

/// The key the peer proved during the handshake.
fn peer_key(conn: &Connection) -> Option<[u8; 32]> {
    let certs = conn
        .peer_identity()?
        .downcast::<Vec<CertificateDer<'static>>>()
        .ok()?;
    certs.first().and_then(certificate_key)
}

/// The self-signed certificate and PKCS#8 key for a device key.
fn certificate(key: &DeviceKey) -> Result<(CertificateDer<'static>, PrivateKeyDer<'static>), QuicError> {
    let tls = |e: rcgen::Error| QuicError::Tls(e.to_string());
    let mut pkcs8 = Zeroizing::new(Vec::with_capacity(ED25519_PKCS8_PREFIX.len() + 32));
    pkcs8.extend_from_slice(&ED25519_PKCS8_PREFIX);
    pkcs8.extend_from_slice(key.seed().as_ref());
    let der = PrivatePkcs8KeyDer::from(pkcs8.to_vec());
    let pair = rcgen::KeyPair::from_pkcs8_der_and_sign_algo(&der, &rcgen::PKCS_ED25519).map_err(tls)?;
    let mut params = rcgen::CertificateParams::new(vec![SERVER_NAME.to_string()]).map_err(tls)?;
    params.distinguished_name = rcgen::DistinguishedName::new();
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, SERVER_NAME);
    let cert = params.self_signed(&pair).map_err(tls)?;
    Ok((cert.der().clone(), PrivateKeyDer::Pkcs8(der)))
}

/// The Ed25519 public key in a certificate, if that is what it holds.
fn certificate_key(cert: &CertificateDer<'_>) -> Option<[u8; 32]> {
    let parsed = webpki::EndEntityCert::try_from(cert).ok()?;
    let spki = parsed.subject_public_key_info();
    let key = spki.as_ref().strip_prefix(&ED25519_SPKI_PREFIX[..])?;
    key.try_into().ok()
}

fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn transport() -> Arc<quinn::TransportConfig> {
    let mut t = quinn::TransportConfig::default();
    t.max_concurrent_bidi_streams(VarInt::from_u32(MAX_STREAMS))
        .max_concurrent_uni_streams(VarInt::from_u32(0))
        .keep_alive_interval(Some(KEEP_ALIVE))
        .max_idle_timeout(Some(
            IDLE_TIMEOUT.try_into().expect("idle timeout fits a QUIC varint"),
        ));
    Arc::new(t)
}

fn tls_error(e: rustls::Error) -> QuicError {
    QuicError::Tls(e.to_string())
}

fn server_config(
    cert: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
    verifier: Arc<Verifier>,
) -> Result<quinn::ServerConfig, QuicError> {
    let mut tls = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(tls_error)?
        .with_client_cert_verifier(verifier)
        .with_single_cert(vec![cert], key)
        .map_err(tls_error)?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    tls.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
    tls.send_tls13_tickets = 0;
    let crypto = QuicServerConfig::try_from(tls).map_err(|e| QuicError::Tls(e.to_string()))?;
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    config.transport_config(transport());
    Ok(config)
}

fn client_config(
    cert: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
    verifier: Arc<Verifier>,
) -> Result<quinn::ClientConfig, QuicError> {
    let mut tls = rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(tls_error)?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(vec![cert], key)
        .map_err(tls_error)?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    tls.resumption = rustls::client::Resumption::disabled();
    let crypto = QuicClientConfig::try_from(tls).map_err(|e| QuicError::Tls(e.to_string()))?;
    let mut config = quinn::ClientConfig::new(Arc::new(crypto));
    config.transport_config(transport());
    Ok(config)
}

/// Checks a peer's certificate on either side: an Ed25519 key that [`Trust`] accepts, and a
/// handshake signature made with it.
struct Verifier {
    trust: Trust,
    /// For the device that answers: whom to tell that it was removed. `None` for one that dials.
    removed: Option<Trust>,
    algorithms: WebPkiSupportedAlgorithms,
    /// The first key [`Verifier::check`] refused, to name a failed dial by. Written after the
    /// refusal is decided and never read by the check.
    refused: OnceLock<[u8; 32]>,
}

impl Verifier {
    fn new(trust: Trust) -> Arc<Self> {
        Self::with(trust, None)
    }

    /// The verifier of a device that answers. A key it refuses is refused only once the device at the
    /// other end has proved that it holds it, and one that was `removed` is let in then to be told so:
    /// whoever only knows a key learns nothing about it.
    fn telling(trust: Trust, removed: Trust) -> Arc<Self> {
        Self::with(trust, Some(removed))
    }

    fn with(trust: Trust, removed: Option<Trust>) -> Arc<Self> {
        Arc::new(Self {
            trust,
            removed,
            algorithms: rustls::crypto::ring::default_provider().signature_verification_algorithms,
            refused: OnceLock::new(),
        })
    }

    fn check(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
    ) -> Result<(), rustls::Error> {
        let bad = || rustls::Error::InvalidCertificate(CertificateError::BadEncoding);
        if !intermediates.is_empty() {
            return Err(bad());
        }
        let pk = certificate_key(end_entity).ok_or_else(bad)?;
        parse_public_key(&pk).map_err(|_| bad())?;
        if self.removed.is_none() && !(self.trust)(&pk) {
            let _ = self.refused.set(pk);
            return Err(rustls::Error::InvalidCertificate(
                CertificateError::ApplicationVerificationFailure,
            ));
        }
        Ok(())
    }

    fn tls13(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    /// Whether the device that proved it holds the key of `cert` may connect to this one.
    fn proven(&self, cert: &CertificateDer<'_>) -> Result<(), rustls::Error> {
        let pk =
            certificate_key(cert).ok_or(rustls::Error::InvalidCertificate(CertificateError::BadEncoding))?;
        // A removed one gets no further than hearing that ([`serve_connection`]).
        if (self.trust)(&pk) || self.removed.as_ref().is_some_and(|r| r(&pk)) {
            return Ok(());
        }
        Err(rustls::Error::InvalidCertificate(
            CertificateError::ApplicationVerificationFailure,
        ))
    }
}

impl fmt::Debug for Verifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Verifier")
    }
}

/// TLS 1.2 is never negotiated (both configs allow 1.3 only); refuse it if asked anyway.
fn no_tls12() -> Result<HandshakeSignatureValid, rustls::Error> {
    Err(rustls::Error::PeerIncompatible(
        rustls::PeerIncompatible::Tls12NotOffered,
    ))
}

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        self.check(end_entity, intermediates)?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        no_tls12()
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.tls13(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }
}

impl ClientCertVerifier for Verifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        self.check(end_entity, intermediates)?;
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        no_tls12()
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let valid = self.tls13(message, cert, dss)?;
        self.proven(cert)?;
        Ok(valid)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_system_without_ipv6_listens_on_ipv4() {
        let v4: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let none = || Err(std::io::Error::from(ErrorKind::Unsupported));
        assert!(or_ipv4(none(), v4).unwrap().local_addr().unwrap().is_ipv4());
        // A port in use is not a missing IPv6: the caller takes another port then.
        let taken = or_ipv4(Err(ErrorKind::AddrInUse.into()), v4);
        assert_eq!(ErrorKind::AddrInUse, taken.unwrap_err().kind());
    }

    #[test]
    fn the_port_check_covers_ipv4_and_ipv6() {
        let mine: [IpAddr; 4] =
            ["127.0.0.1", "192.168.1.5", "fe80::5", "2001:db8::5"].map(|a| a.parse().unwrap());
        let of = |every: &str| {
            let each = covered(every.parse().unwrap(), mine.into_iter().map(|ip| (ip, 7)));
            each.iter().map(ToString::to_string).collect::<Vec<_>>()
        };
        assert_eq!(["127.0.0.1:9", "192.168.1.5:9"], of("0.0.0.0:9")[..]);
        let both = [
            "127.0.0.1:9",
            "[::1]:9",
            "192.168.1.5:9",
            "[fe80::5%7]:9",
            "[2001:db8::5]:9",
            "0.0.0.0:9",
        ];
        assert_eq!(both, of("[::]:9")[..]);
        for own in ["127.0.0.1:0", "[::1]:0"] {
            let other = UdpSocket::bind(own).unwrap();
            let at = other.local_addr().unwrap();
            assert!(hold(vec![at]).is_err(), "{own}");
            drop(other);
            assert_eq!(1, hold(vec![at]).unwrap().len());
        }
    }

    struct Echo;

    #[async_trait]
    impl PeerService for Echo {
        async fn shared(&self, _: DeviceId) -> Vec<ShareId> {
            vec![ShareId([9; 16])]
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

    fn anyone() -> Trust {
        Arc::new(|_| true)
    }

    async fn pair() -> (Endpoint, Endpoint, QuicLink) {
        let local = "127.0.0.1:0".parse().unwrap();
        let server = Endpoint::bind(local, &DeviceKey::from_seed(&[1; 32]), anyone()).unwrap();
        server.serve(Arc::new(Echo));
        let client = Endpoint::bind(local, &DeviceKey::from_seed(&[2; 32]), anyone()).unwrap();
        let link = client.connect(server.local_addr().unwrap(), None).await.unwrap();
        (server, client, link)
    }

    /// Sends raw bytes on a fresh stream and reads the one response.
    async fn raw(link: &QuicLink, bytes: &[u8]) -> Response {
        let (mut send, mut recv) = link.conn.open_bi().await.unwrap();
        // The server may stop reading before taking everything; that is the point.
        let _ = send.write_all(bytes).await;
        let _ = send.finish();
        let body = proto::read_frame(&mut recv, MAX_FRAME_BYTES).await.unwrap();
        proto::decode_response(&body).unwrap()
    }

    #[test]
    fn the_certificate_carries_the_device_key() {
        let key = DeviceKey::from_seed(&[5; 32]);
        let (cert, _) = certificate(&key).unwrap();
        assert_eq!(certificate_key(&cert), Some(key.public()));
        assert_eq!(certificate_key(&CertificateDer::from(vec![0x30, 0x00])), None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_huge_frame_is_refused_and_the_connection_still_serves() {
        let (_server, _client, link) = pair().await;
        let resp = raw(&link, &u32::MAX.to_be_bytes()).await;
        assert!(
            matches!(resp, Response::Error(PeerError::Protocol(_))),
            "{resp:?}"
        );
        let mut over = ((MAX_REQUEST_BYTES + 1) as u32).to_be_bytes().to_vec();
        over.extend(vec![0u8; 1000]);
        let resp = raw(&link, &over).await;
        assert!(
            matches!(resp, Response::Error(PeerError::Protocol(_))),
            "{resp:?}"
        );
        assert_eq!(link.shared().await.unwrap(), vec![ShareId([9; 16])]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn garbage_closes_only_its_stream() {
        let (_server, _client, link) = pair().await;
        for garbage in [
            &[0, 0, 0, 3, 0xff, 0xff, 0xff][..],
            &[0, 0, 0, 1, 0x00],
            &[0, 0, 0, 9, 1, 2],
        ] {
            let resp = raw(&link, garbage).await;
            assert!(
                matches!(resp, Response::Error(PeerError::Protocol(_))),
                "{resp:?}"
            );
        }
        // An unknown request variant.
        let mut unknown = Vec::new();
        ciborium::into_writer(&"Format", &mut unknown).unwrap();
        let mut frame = (unknown.len() as u32).to_be_bytes().to_vec();
        frame.extend(unknown);
        assert!(matches!(
            raw(&link, &frame).await,
            Response::Error(PeerError::Protocol(_))
        ));
        assert_eq!(link.shared().await.unwrap(), vec![ShareId([9; 16])]);
    }

    /// What a device from before offers knows of requests (enough for this test).
    #[derive(serde::Deserialize)]
    enum OldRequest {
        Shared,
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_device_from_before_offers_answers_with_a_protocol_error_and_keeps_serving() {
        // The server side as a 0.3.1 device runs it: a request it cannot decode is answered with
        // a protocol error on its stream (`serve_stream`), and the connection goes on.
        let local = "127.0.0.1:0".parse().unwrap();
        let server = Endpoint::bind(local, &DeviceKey::from_seed(&[1; 32]), anyone()).unwrap();
        let accept = server.endpoint.clone();
        tokio::spawn(async move {
            let conn = accept.accept().await.unwrap().await.unwrap();
            assert!(answer_hello(&conn, VersionRange::CURRENT).await.unwrap());
            while let Ok((mut send, mut recv)) = conn.accept_bi().await {
                let body = proto::read_frame(&mut recv, MAX_REQUEST_BYTES).await.unwrap();
                let resp = match proto::decode::<OldRequest>(&body) {
                    Ok(OldRequest::Shared) => Response::Shared(vec![ShareId([9; 16])]),
                    Err(e) => Response::Error(e.into()),
                };
                proto::write_frame(&mut send, &proto::encode(&resp))
                    .await
                    .unwrap();
                let _ = send.finish();
            }
        });
        let client = Endpoint::bind(local, &DeviceKey::from_seed(&[2; 32]), anyone()).unwrap();
        let link = client.connect(server.local_addr().unwrap(), None).await.unwrap();
        assert!(
            matches!(link.offers().await, Err(PeerError::Protocol(_))),
            "an error, not \"offers nothing\": the caller keeps what it knew"
        );
        // The same for a device from before addresses were exchanged.
        let ours = vec!["192.168.1.4:29275".parse().unwrap()];
        assert!(matches!(link.addresses(ours).await, Err(PeerError::Protocol(_))));
        assert!(matches!(link.about().await, Err(PeerError::Protocol(_))));
        assert_eq!(
            Ok(vec![ShareId([9; 16])]),
            link.shared().await,
            "the link still serves"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn offers_travel_and_are_cut_to_the_limit() {
        struct Offering;
        #[async_trait]
        impl PeerService for Offering {
            async fn shared(&self, _: DeviceId) -> Vec<ShareId> {
                Vec::new()
            }
            async fn changes_since(
                &self,
                _: DeviceId,
                _: ShareId,
                _: u64,
                _: usize,
            ) -> PeerResult<IndexPage> {
                Err(PeerError::NotShared)
            }
            async fn chunk_list(&self, _: DeviceId, _: ShareId, _: &str, _: Hash) -> PeerResult<ChunkList> {
                Err(PeerError::NotShared)
            }
            async fn chunk(&self, _: DeviceId, _: ShareId, _: Hash) -> PeerResult<Vec<u8>> {
                Err(PeerError::NotShared)
            }
            async fn notify(&self, _: DeviceId, _: ShareId, _: u64) {}
            async fn offers(&self, peer: DeviceId) -> Vec<Offer> {
                (0..100u8)
                    .map(|i| Offer {
                        share: ShareId([i; 16]),
                        name: format!("{peer}"),
                        files: u64::from(i),
                        bytes: 7,
                        with_drive: false,
                    })
                    .collect()
            }
        }
        let local = "127.0.0.1:0".parse().unwrap();
        let server = Endpoint::bind(local, &DeviceKey::from_seed(&[1; 32]), anyone()).unwrap();
        server.serve(Arc::new(Offering));
        let key = DeviceKey::from_seed(&[2; 32]);
        let client = Endpoint::bind(local, &key, anyone()).unwrap();
        let link = client.connect(server.local_addr().unwrap(), None).await.unwrap();
        let offers = link.offers().await.unwrap();
        assert_eq!(MAX_OFFERS, offers.len());
        assert_eq!(
            key.id().to_string(),
            offers[0].name,
            "answered for the asking device"
        );
        // A service that answers nothing (the default) offers nothing.
        let (_s, _c, echo) = pair().await;
        assert_eq!(Ok(Vec::new()), echo.offers().await);
    }

    /// Hello as a device from before version ranges reads and writes it.
    #[derive(serde::Serialize, serde::Deserialize)]
    struct OldHello {
        version: u8,
    }

    #[test]
    fn a_hello_with_a_range_reads_as_an_old_hello_and_the_other_way_round() {
        let ours = Hello::offering(VersionRange { min: 1, max: 3 });
        let old: OldHello = proto::decode(&proto::encode(&ours)[4..]).unwrap();
        assert_eq!(
            1, old.version,
            "an old device sees the lowest version, which it supports"
        );
        let theirs: Hello = proto::decode(&proto::encode(&OldHello { version: 1 })[4..]).unwrap();
        assert_eq!(VersionRange { min: 1, max: 1 }, theirs.range());
    }

    #[test]
    fn ranges_meet_at_the_highest_common_version_or_say_who_is_behind() {
        let r = |min, max| VersionRange { min, max };
        assert_eq!(Some(2), r(1, 2).highest_common(r(2, 3)));
        assert_eq!(Some(1), r(1, 1).highest_common(r(1, 1)));
        assert_eq!(None, r(1, 1).highest_common(r(2, 3)));
        assert_eq!(Behind::This, r(1, 1).behind(r(2, 3)));
        assert_eq!(Behind::Peer, r(2, 3).behind(r(1, 1)));
    }

    fn ranged(seed: u8, range: VersionRange) -> Endpoint {
        let local = "127.0.0.1:0".parse().unwrap();
        Endpoint::bind(local, &DeviceKey::from_seed(&[seed; 32]), anyone())
            .unwrap()
            .with_protocol_range(range)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn two_current_devices_speak_version_one() {
        let (_s, _c, link) = pair().await;
        assert_eq!(1, link.version());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn ranges_that_overlap_connect_at_the_highest_common_version() {
        let server = ranged(1, VersionRange { min: 2, max: 3 });
        server.serve(Arc::new(Echo));
        let client = ranged(2, VersionRange { min: 1, max: 2 });
        let link = client.connect(server.local_addr().unwrap(), None).await.unwrap();
        assert_eq!(2, link.version());
        assert!(link.shared().await.is_ok(), "and the link works");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_peer_that_needs_a_newer_version_is_refused_naming_the_device_that_is_behind_and_the_peer() {
        // This device speaks [1, 1]; the peer only [2, 3]: this device is behind.
        let peer = ranged(1, VersionRange { min: 2, max: 3 });
        peer.serve(Arc::new(Echo));
        let this = ranged(2, VersionRange { min: 1, max: 1 });
        let err = this.connect(peer.local_addr().unwrap(), None).await.unwrap_err();
        assert!(
            matches!(err, QuicError::NeedsUpdate { behind: Behind::This, peer: p } if p == peer.id()),
            "{err:?}"
        );
        // And the other way round: the peer is behind.
        let old = ranged(3, VersionRange { min: 1, max: 1 });
        old.serve(Arc::new(Echo));
        let err = peer.connect(old.local_addr().unwrap(), None).await.unwrap_err();
        assert!(
            matches!(err, QuicError::NeedsUpdate { behind: Behind::Peer, peer: p } if p == old.id()),
            "{err:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_hand_built_old_hello_connects_and_is_answered_in_kind() {
        let local = "127.0.0.1:0".parse().unwrap();
        let server = Endpoint::bind(local, &DeviceKey::from_seed(&[1; 32]), anyone()).unwrap();
        server.serve(Arc::new(Echo));
        let client = Endpoint::bind(local, &DeviceKey::from_seed(&[2; 32]), anyone()).unwrap();
        let config = client_config(
            client.cert.clone(),
            client.key.clone_key(),
            Verifier::new(anyone()),
        )
        .unwrap();
        let conn = client
            .endpoint
            .connect_with(config, server.local_addr().unwrap(), SERVER_NAME)
            .unwrap()
            .await
            .unwrap();
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        proto::write_frame(&mut send, &proto::encode(&OldHello { version: 1 }))
            .await
            .unwrap();
        send.finish().unwrap();
        let body = proto::read_frame(&mut recv, 100).await.unwrap();
        let reply: OldHello = proto::decode(&body).unwrap();
        assert_eq!(1, reply.version, "an old device compares this with 1");
        // The connection stays open for requests.
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        proto::write_frame(&mut send, &proto::encode(&Request::Shared))
            .await
            .unwrap();
        send.finish().unwrap();
        let body = proto::read_frame(&mut recv, MAX_FRAME_BYTES).await.unwrap();
        assert!(matches!(proto::decode_response(&body), Ok(Response::Shared(_))));
        conn.close(VarInt::from_u32(0), b"");
    }

    /// What a device with `key` hears when it dials one that removed the key [2; 32], and whom it was told
    /// by.
    async fn refused_as(key: &DeviceKey) -> (String, Vec<DeviceId>) {
        let local = "127.0.0.1:0".parse().unwrap();
        let gone = DeviceKey::from_seed(&[2; 32]).public();
        let server = Endpoint::bind_admitting(
            local,
            &DeviceKey::from_seed(&[1; 32]),
            Arc::new(|_| false),
            Arc::new(move |pk| *pk == gone),
            None,
        )
        .unwrap();
        server.serve(Arc::new(Echo));
        let client = Endpoint::bind(local, key, anyone()).unwrap();
        let told = Arc::new(Mutex::new(Vec::new()));
        let t = told.clone();
        client.on_removed(move |by| t.lock().unwrap().push(by));
        let Err(e) = client.connect(server.local_addr().unwrap(), None).await else {
            panic!("it must be refused");
        };
        let told = told.lock().unwrap().clone();
        (e.to_string(), told)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn only_the_removed_device_hears_that_it_was_removed() {
        let (said, told) = refused_as(&DeviceKey::from_seed(&[2; 32])).await;
        assert!(said.contains("removed this device"), "{said}");
        assert_eq!(vec![DeviceKey::from_seed(&[1; 32]).id()], told);
        let (said, told) = refused_as(&DeviceKey::from_seed(&[3; 32])).await;
        assert!(
            said.contains("could not connect") && !said.contains("removed"),
            "{said}"
        );
        assert_eq!(Vec::<DeviceId>::new(), told);
    }

    /// Whoever only knows a device's public key shows its certificate without being able to sign with it:
    /// nothing may tell it by then whether the key is a member's, a removed one or unknown.
    #[test]
    fn a_certificate_alone_gets_the_same_answer_for_every_key() {
        let [member, gone, unknown] = [1u8, 2, 3].map(|n| DeviceKey::from_seed(&[n; 32]));
        let (m, g) = (member.public(), gone.public());
        let v = Verifier::telling(Arc::new(move |pk| *pk == m), Arc::new(move |pk| *pk == g));
        for key in [&member, &gone, &unknown] {
            let (cert, _) = certificate(key).unwrap();
            assert!(v.verify_client_cert(&cert, &[], UnixTime::now()).is_ok());
        }
        // Once the key is proved, an unknown one goes no further. The removed one is told, and nothing
        // is answered (the test above).
        let answers = [&member, &gone, &unknown].map(|key| v.proven(&certificate(key).unwrap().0));
        assert!(answers[0].is_ok() && answers[1].is_ok());
        assert!(matches!(
            answers[2],
            Err(rustls::Error::InvalidCertificate(
                CertificateError::ApplicationVerificationFailure
            ))
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_current_device_connects_to_a_hand_built_old_one() {
        let local = "127.0.0.1:0".parse().unwrap();
        let server = Endpoint::bind(local, &DeviceKey::from_seed(&[1; 32]), anyone()).unwrap();
        let accept = server.endpoint.clone();
        tokio::spawn(async move {
            let conn = accept.accept().await.unwrap().await.unwrap();
            let (mut send, mut recv) = conn.accept_bi().await.unwrap();
            let theirs: OldHello =
                proto::decode(&proto::read_frame(&mut recv, MAX_REQUEST_BYTES).await.unwrap()).unwrap();
            assert_eq!(
                1, theirs.version,
                "we send the lowest version, which an old device accepts"
            );
            proto::write_frame(&mut send, &proto::encode(&OldHello { version: 1 }))
                .await
                .unwrap();
            send.finish().unwrap();
            let _ = conn.closed().await;
        });
        let client = Endpoint::bind(local, &DeviceKey::from_seed(&[2; 32]), anyone()).unwrap();
        let link = client.connect(server.local_addr().unwrap(), None).await.unwrap();
        assert_eq!(1, link.version());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn another_protocol_version_is_turned_away_politely() {
        let local = "127.0.0.1:0".parse().unwrap();
        let server = Endpoint::bind(local, &DeviceKey::from_seed(&[1; 32]), anyone()).unwrap();
        server.serve(Arc::new(Echo));
        let client = Endpoint::bind(local, &DeviceKey::from_seed(&[2; 32]), anyone()).unwrap();
        let config = client_config(
            client.cert.clone(),
            client.key.clone_key(),
            Verifier::new(anyone()),
        )
        .unwrap();
        let conn = client
            .endpoint
            .connect_with(config, server.local_addr().unwrap(), SERVER_NAME)
            .unwrap()
            .await
            .unwrap();
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        // An old-style device that speaks only version 2.
        proto::write_frame(&mut send, &proto::encode(&OldHello { version: 2 }))
            .await
            .unwrap();
        send.finish().unwrap();
        let reply: Hello = proto::decode(&proto::read_frame(&mut recv, 100).await.unwrap()).unwrap();
        // It is told our range, and that version 2 is not in it.
        assert_eq!(VersionRange::CURRENT, reply.range());
        assert_eq!(
            None,
            VersionRange::CURRENT.highest_common(VersionRange { min: 2, max: 2 })
        );
        assert_ne!(2, reply.version);
        conn.close(VarInt::from_u32(CLOSE_VERSION), b"");
    }
}
