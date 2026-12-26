//! Security and UI-state checks for mutual-removal pairing recovery (docs/DEVICE_SYNC.md §2).
//! Every socket binds to `127.0.0.1:0` with LAN discovery disabled.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use wasl_chunk::{ChunkList, Hash};
use wasl_devices::devices::{DeviceConfig, Devices};
use wasl_devices::{Pairing, PairingStage, PairingStatus};
use wasl_net::nets::{Interface, Nets};
use wasl_net::pairing::{CodeKind, JoinCode, Message, Session, ShortCode};
use wasl_net::{
    DeviceId, DeviceKey, Endpoint, IndexPage, MemoryKeyStore, PairReply, PairRound, PeerError, PeerLink,
    PeerResult, PeerService, ShareId,
};
use wasl_proto::DeviceKind;
use wasl_store::{Pair, SharedStore, Store};

const WAIT: Duration = Duration::from_secs(15);

fn wifi() -> Nets {
    let ifaces = vec![Interface {
        name: "wlan0".into(),
        ip: "192.168.1.4".parse().unwrap(),
        up: true,
        broadcast: None,
    }];
    Nets::new(Arc::new(move || Ok(ifaces.clone())), Arc::new(|_| None))
}

struct Node {
    _dir: tempfile::TempDir,
    data: std::path::PathBuf,
    keys: MemoryKeyStore,
    name: String,
    devices: Option<Arc<Devices>>,
    pairing: Option<Arc<Pairing>>,
}

type StageHistory = Arc<Mutex<Vec<(PairingStage, usize)>>>;

impl Node {
    fn open_new(name: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let keys = MemoryKeyStore::default();
        let (devices, pairing) = open_at(&data, &keys, name, Arc::new(|| {}));
        Self {
            _dir: dir,
            data,
            keys,
            name: name.into(),
            devices: Some(devices),
            pairing: Some(pairing),
        }
    }

    fn open_with_history(name: &str) -> (Self, StageHistory) {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let keys = MemoryKeyStore::default();
        let history = Arc::new(Mutex::new(Vec::new()));
        let slot: Arc<OnceLock<Arc<Pairing>>> = Arc::new(OnceLock::new());
        let hist = history.clone();
        let slot_cb = slot.clone();
        let on_change = Arc::new(move || {
            if let Some(p) = slot_cb.get() {
                let s = p.status();
                hist.lock().unwrap().push((s.stage, s.words.len()));
            }
        });
        let (devices, pairing) = open_at(&data, &keys, name, on_change);
        let _ = slot.set(pairing.clone());
        (
            Self {
                _dir: dir,
                data,
                keys,
                name: name.into(),
                devices: Some(devices),
                pairing: Some(pairing),
            },
            history,
        )
    }

    fn devices(&self) -> &Arc<Devices> {
        self.devices.as_ref().unwrap()
    }

    fn pairing(&self) -> &Arc<Pairing> {
        self.pairing.as_ref().unwrap()
    }

    fn id(&self) -> DeviceId {
        self.devices().id()
    }

    fn addr(&self) -> SocketAddr {
        self.devices().local_addr().unwrap()
    }

    async fn restart(&mut self) {
        self.pairing.take();
        if let Some(d) = self.devices.take() {
            d.close();
            drop(d);
        }
        let (devices, pairing) = open_at_retry(&self.data, &self.keys, &self.name).await;
        self.devices = Some(devices);
        self.pairing = Some(pairing);
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        self.pairing.take();
        if let Some(d) = self.devices.take() {
            d.close();
        }
    }
}

async fn open_at_retry(data: &Path, keys: &MemoryKeyStore, name: &str) -> (Arc<Devices>, Arc<Pairing>) {
    let deadline = Instant::now() + Duration::from_secs(1);
    let store = loop {
        match Store::open(data.join("wasl.db")) {
            Ok(s) => break SharedStore::new(s),
            Err(wasl_store::StoreError::AlreadyOpen { .. }) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(e) => panic!("reopen store failed: {e}"),
        }
    };
    let no_folder = Arc::new(|_: &Pair| unreachable!("no folder is opened"));
    let cfg = DeviceConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        discover: false,
        nets: wifi(),
        kind: DeviceKind::Desktop,
    };
    let (devices, _) = Devices::open(data, keys, store, no_folder, name, &cfg).unwrap();
    let pairing = Arc::new(Pairing::new(devices.clone(), Arc::new(|| {})));
    (devices, pairing)
}

fn open_at(
    data: &Path,
    keys: &MemoryKeyStore,
    name: &str,
    on_change: Arc<dyn Fn() + Send + Sync>,
) -> (Arc<Devices>, Arc<Pairing>) {
    std::fs::create_dir_all(data).unwrap();
    let store = SharedStore::new(Store::open(data.join("wasl.db")).unwrap());
    let no_folder = Arc::new(|_: &Pair| unreachable!("no folder is opened"));
    let cfg = DeviceConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        discover: false,
        nets: wifi(),
        kind: DeviceKind::Desktop,
    };
    let (devices, _) = Devices::open(data, keys, store, no_folder, name, &cfg).unwrap();
    let pairing = Arc::new(Pairing::new(devices.clone(), on_change));
    (devices, pairing)
}

async fn wait_status(p: &Pairing, what: &str, pred: impl Fn(&PairingStatus) -> bool) -> PairingStatus {
    let end = Instant::now() + WAIT;
    loop {
        let s = p.status();
        if pred(&s) {
            return s;
        }
        assert!(Instant::now() < end, "timed out waiting for {what}: {s:?}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn wait_stage(p: &Pairing, stage: PairingStage) -> PairingStatus {
    wait_status(p, &format!("{stage:?}"), |s| s.stage == stage).await
}

fn wrong_short_code(short: &str) -> String {
    let first = short.chars().next().unwrap();
    let other = if first == '2' { '3' } else { '2' };
    format!("{other}{}", &short[1..])
}

struct ClaimRemovedService {
    hits: Arc<AtomicUsize>,
}

#[async_trait]
impl PeerService for ClaimRemovedService {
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
    async fn pair(&self, _: DeviceId, _: PairRound) -> PeerResult<PairReply> {
        self.hits.fetch_add(1, Ordering::SeqCst);
        Err(PeerError::Remote("this device was removed from the group".into()))
    }
}

struct BogusProofService {
    pk: [u8; 32],
    hits: Arc<AtomicUsize>,
}

#[async_trait]
impl PeerService for BogusProofService {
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
    async fn pair(&self, _: DeviceId, round: PairRound) -> PeerResult<PairReply> {
        self.hits.fetch_add(1, Ordering::SeqCst);
        let has_hello = round.msgs.iter().any(|m| matches!(m, Message::Hello { .. }));
        if has_hello {
            Ok(PairReply {
                msgs: vec![
                    Message::Hello {
                        pk: self.pk,
                        nonce: [0x42; 32],
                        kind: CodeKind::Short,
                    },
                    Message::Proof { mac: [0x99; 32] },
                ],
                ops: Vec::new(),
            })
        } else {
            Err(PeerError::Remote("this device was removed from the group".into()))
        }
    }
}

fn rogue_endpoint(seed: u8, service: Arc<dyn PeerService>) -> (Endpoint, [u8; 32]) {
    let key = DeviceKey::from_seed(&[seed; 32]);
    let pk = key.public();
    let ep = Endpoint::bind(
        "127.0.0.1:0".parse().unwrap(),
        &key,
        Arc::new(|_: &[u8; 32]| true),
    )
    .unwrap();
    ep.serve(service);
    (ep, pk)
}

#[tokio::test(flavor = "multi_thread")]
async fn rogue_peer_claiming_removed_on_round_1_cannot_force_reset_and_real_inviter_still_pairs() {
    let hits = Arc::new(AtomicUsize::new(0));
    let (rogue, _) = rogue_endpoint(41, Arc::new(ClaimRemovedService { hits: hits.clone() }));
    let rogue_addr = rogue.local_addr().unwrap().to_string();

    // Subtest A: rogue alone.
    let mut joiner = Node::open_new("Joiner");
    let old_id = joiner.id();
    joiner
        .pairing()
        .join_at("ABCD-EFGH", std::slice::from_ref(&rogue_addr))
        .unwrap();
    let failed = wait_stage(joiner.pairing(), PairingStage::Failed).await;
    assert_eq!(Some("pair.other"), failed.failure.as_deref(), "{failed:?}");
    assert_eq!(None, joiner.devices().was_removed());
    assert!(hits.load(Ordering::SeqCst) >= 1);
    joiner.restart().await;
    assert_eq!(old_id, joiner.id(), "joiner kept its key after restart");

    // Subtest B: rogue answers first, then real inviter pairs cleanly.
    hits.store(0, Ordering::SeqCst);
    let real = Node::open_new("Real");
    let short = real.pairing().invite().unwrap().short_code.unwrap();
    joiner
        .pairing()
        .join_at(&short, &[rogue_addr, real.addr().to_string()])
        .unwrap();
    let sr = wait_stage(real.pairing(), PairingStage::Confirm).await;
    let sj = wait_stage(joiner.pairing(), PairingStage::Confirm).await;
    assert_eq!(sr.words, sj.words);
    assert!(hits.load(Ordering::SeqCst) >= 1, "rogue was tried first");
    assert_eq!(None, joiner.devices().was_removed());
    real.pairing().confirm(true).unwrap();
    joiner.pairing().confirm(true).unwrap();
    wait_stage(real.pairing(), PairingStage::Paired).await;
    wait_stage(joiner.pairing(), PairingStage::Paired).await;
    assert!(real.devices().members().iter().any(|m| m.id == joiner.id()));
    rogue.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn rogue_peer_sending_bogus_proof_aborts_without_noting_removal() {
    let hits = Arc::new(AtomicUsize::new(0));
    let key = DeviceKey::from_seed(&[42; 32]);
    let pk = key.public();
    let (rogue, _) = {
        let ep = Endpoint::bind(
            "127.0.0.1:0".parse().unwrap(),
            &key,
            Arc::new(|_: &[u8; 32]| true),
        )
        .unwrap();
        ep.serve(Arc::new(BogusProofService {
            pk,
            hits: hits.clone(),
        }));
        (ep, pk)
    };
    let rogue_addr = rogue.local_addr().unwrap().to_string();

    // Subtest A: rogue alone.
    let mut joiner = Node::open_new("Joiner");
    let old_id = joiner.id();
    joiner
        .pairing()
        .join_at("ABCD-EFGH", std::slice::from_ref(&rogue_addr))
        .unwrap();
    let failed = wait_stage(joiner.pairing(), PairingStage::Failed).await;
    assert_eq!(Some("pair.wrong_code"), failed.failure.as_deref(), "{failed:?}");
    assert_eq!(None, joiner.devices().was_removed());
    assert!(hits.load(Ordering::SeqCst) >= 1);
    joiner.restart().await;
    assert_eq!(old_id, joiner.id(), "joiner kept its key after restart");

    // Subtest B: rogue answers first with bogus Proof_I, then real inviter pairs cleanly.
    hits.store(0, Ordering::SeqCst);
    let real = Node::open_new("Real");
    let short = real.pairing().invite().unwrap().short_code.unwrap();
    joiner
        .pairing()
        .join_at(&short, &[rogue_addr, real.addr().to_string()])
        .unwrap();
    let sr = wait_stage(real.pairing(), PairingStage::Confirm).await;
    let sj = wait_stage(joiner.pairing(), PairingStage::Confirm).await;
    assert_eq!(sr.words, sj.words);
    assert!(hits.load(Ordering::SeqCst) >= 1, "rogue was tried first");
    assert_eq!(None, joiner.devices().was_removed());
    real.pairing().confirm(true).unwrap();
    joiner.pairing().confirm(true).unwrap();
    wait_stage(real.pairing(), PairingStage::Paired).await;
    wait_stage(joiner.pairing(), PairingStage::Paired).await;
    assert!(real.devices().members().iter().any(|m| m.id == joiner.id()));
    rogue.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn removed_peer_sending_wrong_proof_burns_the_invitation() {
    // Subtest A: raw protocol wrong Proof_J.
    let a = Node::open_new("A");
    let b_key = DeviceKey::from_seed(&[51; 32]);
    let b_id = b_key.id();
    a.devices().add_member(b_key.public(), "B", 1).unwrap();
    a.devices().remove_member(b_id).unwrap();
    assert!(a.devices().group_removed(&b_id));

    let short = a.pairing().invite().unwrap().short_code.unwrap();
    let raw = Endpoint::bind(
        "127.0.0.1:0".parse().unwrap(),
        &b_key,
        Arc::new(|_: &[u8; 32]| true),
    )
    .unwrap();
    let link = raw.connect(a.addr(), Some(a.id())).await.unwrap();
    let r1 = link
        .pair(PairRound {
            msgs: vec![Message::Hello {
                pk: b_key.public(),
                nonce: [1; 32],
                kind: CodeKind::Short,
            }],
            name: Some("B".into()),
        })
        .await
        .expect("removed peer gets one Proof_I check");
    assert!(r1.msgs.iter().any(|m| matches!(m, Message::Hello { .. })));
    assert!(r1.msgs.iter().any(|m| matches!(m, Message::Proof { .. })));

    let r2 = link
        .pair(PairRound {
            msgs: vec![Message::Proof { mac: [0xAA; 32] }],
            name: Some("B".into()),
        })
        .await;
    // Closing the pairing endpoint immediately can cut the untrusted link before the Abort
    // response finishes flushing; either Abort or a dropped connection is expected, never ops.
    match r2 {
        Ok(reply) => {
            assert_eq!(vec![Message::Abort], reply.msgs);
            assert!(reply.ops.is_empty());
        }
        Err(PeerError::Connection(_)) => {}
        Err(other) => panic!("unexpected error on wrong Proof_J: {other:?}"),
    }
    link.close();
    raw.close();

    let sa = a.pairing().status();
    assert_eq!(PairingStage::Failed, sa.stage, "{sa:?}");
    assert_eq!(Some("pair.wrong_code"), sa.failure.as_deref(), "{sa:?}");
    assert_eq!(None, sa.short_code);
    assert_eq!(None, sa.code);

    let c = Node::open_new("C");
    c.pairing().join_at(&short, &[a.addr().to_string()]).unwrap();
    let sc = wait_stage(c.pairing(), PairingStage::Failed).await;
    assert_ne!(PairingStage::Confirm, sc.stage);
    assert!(!a.devices().members().iter().any(|m| m.id == c.id()));

    // Subtest B: removed peer typing a wrong short code via Pairing::join_at.
    let a = Node::open_new("A2");
    let b = Node::open_new("B2");
    a.devices().add_member(b.devices().public_key(), "B2", 1).unwrap();
    b.devices()
        .join(&a.devices().group_ops(), &a.devices().public_key())
        .unwrap();
    a.devices().remove_member(b.id()).unwrap();
    b.devices().remove_member(a.id()).unwrap();

    let short = a.pairing().invite().unwrap().short_code.unwrap();
    let wrong = wrong_short_code(&short);
    b.pairing().join_at(&wrong, &[a.addr().to_string()]).unwrap();
    let sb = wait_stage(b.pairing(), PairingStage::Failed).await;
    assert_eq!(Some("pair.wrong_code"), sb.failure.as_deref(), "{sb:?}");
    assert_eq!(None, b.devices().was_removed());
    let sa = wait_stage(a.pairing(), PairingStage::Failed).await;
    assert_eq!(Some("pair.cancelled"), sa.failure.as_deref(), "{sa:?}");
    assert_eq!(None, sa.short_code);

    let c2 = Node::open_new("C2");
    c2.pairing().join_at(&short, &[a.addr().to_string()]).unwrap();
    wait_stage(c2.pairing(), PairingStage::Failed).await;
    assert!(!a.devices().members().iter().any(|m| m.id == c2.id()));
}

#[tokio::test(flavor = "multi_thread")]
async fn removed_peer_disconnecting_after_round_1_gets_no_second_proof_and_new_device_still_pairs() {
    let a = Node::open_new("A");
    let b_key = DeviceKey::from_seed(&[61; 32]);
    let b_id = b_key.id();
    a.devices().add_member(b_key.public(), "B", 1).unwrap();
    a.devices().remove_member(b_id).unwrap();

    let short = a.pairing().invite().unwrap().short_code.unwrap();
    let raw = Endpoint::bind(
        "127.0.0.1:0".parse().unwrap(),
        &b_key,
        Arc::new(|_: &[u8; 32]| true),
    )
    .unwrap();

    // First connection receives Proof_I, then disconnects without Round 2.
    let link1 = raw.connect(a.addr(), Some(a.id())).await.unwrap();
    let r1 = link1
        .pair(PairRound {
            msgs: vec![Message::Hello {
                pk: b_key.public(),
                nonce: [1; 32],
                kind: CodeKind::Short,
            }],
            name: Some("B".into()),
        })
        .await
        .expect("first removed check sends Proof_I");
    assert!(r1.msgs.iter().any(|m| matches!(m, Message::Proof { .. })));
    link1.close();

    // Second connection gets refused directly with no second Proof_I.
    let link2 = raw.connect(a.addr(), Some(a.id())).await.unwrap();
    let r2 = link2
        .pair(PairRound {
            msgs: vec![Message::Hello {
                pk: b_key.public(),
                nonce: [2; 32],
                kind: CodeKind::Short,
            }],
            name: Some("B".into()),
        })
        .await;
    let err = r2
        .expect_err("second attempt must be refused directly")
        .to_string();
    assert!(err.contains("device was removed"), "{err}");
    link2.close();
    raw.close();

    // Invitation remains Waiting with the exact same short code.
    let still = a.pairing().status();
    assert_eq!(PairingStage::Waiting, still.stage, "{still:?}");
    assert_eq!(Some(short.clone()), still.short_code);

    // A brand-new real device can still pair on that invitation.
    let c = Node::open_new("C");
    c.pairing().join_at(&short, &[a.addr().to_string()]).unwrap();
    let sa = wait_stage(a.pairing(), PairingStage::Confirm).await;
    let sc = wait_stage(c.pairing(), PairingStage::Confirm).await;
    assert_eq!(sa.words, sc.words);
    a.pairing().confirm(true).unwrap();
    c.pairing().confirm(true).unwrap();
    wait_stage(a.pairing(), PairingStage::Paired).await;
    wait_stage(c.pairing(), PairingStage::Paired).await;
    assert!(a.devices().members().iter().any(|m| m.id == c.id()));
    assert!(!a.devices().members().iter().any(|m| m.id == b_id));
}

#[tokio::test(flavor = "multi_thread")]
async fn removed_joiner_never_flashes_confirmation_words_before_device_removed() {
    let a = Node::open_new("A");
    let (b, history) = Node::open_with_history("B");
    a.devices().add_member(b.devices().public_key(), "B", 1).unwrap();
    b.devices()
        .join(&a.devices().group_ops(), &a.devices().public_key())
        .unwrap();
    a.devices().remove_member(b.id()).unwrap();
    b.devices().remove_member(a.id()).unwrap();
    history.lock().unwrap().clear();

    let short = a.pairing().invite().unwrap().short_code.unwrap();
    b.pairing().join_at(&short, &[a.addr().to_string()]).unwrap();
    let sb = wait_stage(b.pairing(), PairingStage::Failed).await;
    assert_eq!(Some("pair.device_removed"), sb.failure.as_deref(), "{sb:?}");

    let seen = history.lock().unwrap().clone();
    assert!(!seen.is_empty(), "on_change recorded at least one update");
    assert!(
        seen.iter()
            .all(|(stage, words)| *stage != PairingStage::Confirm && *words == 0),
        "joiner flashed confirmation state/words: {seen:?}"
    );
    let still = a.pairing().status();
    assert_eq!(PairingStage::Waiting, still.stage, "{still:?}");
    assert_eq!(Some(short), still.short_code);
}

#[tokio::test(flavor = "multi_thread")]
async fn stale_host_after_cancel_and_reinvite_never_clobbers_new_invitation() {
    let a = Node::open_new("A");
    let b_key = DeviceKey::from_seed(&[71; 32]);
    let b_id = b_key.id();
    a.devices().add_member(b_key.public(), "B", 1).unwrap();
    a.devices().remove_member(b_id).unwrap();

    let raw = Endpoint::bind(
        "127.0.0.1:0".parse().unwrap(),
        &b_key,
        Arc::new(|_: &[u8; 32]| true),
    )
    .unwrap();

    for attempt in 0..5u8 {
        let _inv1 = a.pairing().invite().unwrap();
        let link1 = raw.connect(a.addr(), Some(a.id())).await.unwrap();
        let pk = b_key.public();
        let send = tokio::spawn(async move {
            let _ = link1
                .pair(PairRound {
                    msgs: vec![
                        Message::Hello {
                            pk,
                            nonce: [attempt.wrapping_add(1); 32],
                            kind: CodeKind::Short,
                        },
                        Message::Proof { mac: [0xAA; 32] },
                    ],
                    name: Some("B".into()),
                })
                .await;
            link1.close();
        });

        // Cancel Host1 and open Host2 while Host1 is in 200k-round PBKDF2.
        tokio::time::sleep(Duration::from_millis(10)).await;
        a.pairing().cancel();
        let inv2 = a.pairing().invite().unwrap();
        let short2 = inv2.short_code.clone().unwrap();
        let qr2 = inv2.code.clone().unwrap();

        send.await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        let still = a.pairing().status();
        assert_eq!(
            PairingStage::Waiting,
            still.stage,
            "attempt {attempt}: stale Host1 clobbered Host2: {still:?}"
        );
        assert_eq!(Some(short2.clone()), still.short_code, "attempt {attempt}");
        assert_eq!(Some(qr2), still.code, "attempt {attempt}");

        if attempt == 4 {
            let c = Node::open_new("C");
            c.pairing().join_at(&short2, &[a.addr().to_string()]).unwrap();
            let sa = wait_stage(a.pairing(), PairingStage::Confirm).await;
            let sc = wait_stage(c.pairing(), PairingStage::Confirm).await;
            assert_eq!(sa.words, sc.words);
            a.pairing().confirm(true).unwrap();
            c.pairing().confirm(true).unwrap();
            wait_stage(a.pairing(), PairingStage::Paired).await;
            wait_stage(c.pairing(), PairingStage::Paired).await;
            assert!(a.devices().members().iter().any(|m| m.id == c.id()));
        } else {
            a.pairing().cancel();
        }
    }
    raw.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn two_distinct_removed_peers_share_the_one_check_limit() {
    let a = Node::open_new("A");
    let r1_key = DeviceKey::from_seed(&[81; 32]);
    let r2_key = DeviceKey::from_seed(&[82; 32]);
    a.devices().add_member(r1_key.public(), "R1", 1).unwrap();
    a.devices().add_member(r2_key.public(), "R2", 2).unwrap();
    a.devices().remove_member(r1_key.id()).unwrap();
    a.devices().remove_member(r2_key.id()).unwrap();

    let short = a.pairing().invite().unwrap().short_code.unwrap();
    let ep1 = Endpoint::bind(
        "127.0.0.1:0".parse().unwrap(),
        &r1_key,
        Arc::new(|_: &[u8; 32]| true),
    )
    .unwrap();
    let ep2 = Endpoint::bind(
        "127.0.0.1:0".parse().unwrap(),
        &r2_key,
        Arc::new(|_: &[u8; 32]| true),
    )
    .unwrap();

    let link1 = ep1.connect(a.addr(), Some(a.id())).await.unwrap();
    let reply1 = link1
        .pair(PairRound {
            msgs: vec![Message::Hello {
                pk: r1_key.public(),
                nonce: [1; 32],
                kind: CodeKind::Short,
            }],
            name: Some("R1".into()),
        })
        .await
        .expect("R1 gets the one Proof_I check");
    assert!(reply1.msgs.iter().any(|m| matches!(m, Message::Proof { .. })));
    link1.close();

    let link2 = ep2.connect(a.addr(), Some(a.id())).await.unwrap();
    let err = link2
        .pair(PairRound {
            msgs: vec![Message::Hello {
                pk: r2_key.public(),
                nonce: [2; 32],
                kind: CodeKind::Short,
            }],
            name: Some("R2".into()),
        })
        .await
        .expect_err("R2 must not get a second Proof_I")
        .to_string();
    assert!(err.contains("device was removed"), "{err}");
    link2.close();
    ep1.close();
    ep2.close();

    let still = a.pairing().status();
    assert_eq!(PairingStage::Waiting, still.stage, "{still:?}");
    assert_eq!(Some(short.clone()), still.short_code);

    let c = Node::open_new("C");
    c.pairing().join_at(&short, &[a.addr().to_string()]).unwrap();
    let sa = wait_stage(a.pairing(), PairingStage::Confirm).await;
    let sc = wait_stage(c.pairing(), PairingStage::Confirm).await;
    assert_eq!(sa.words, sc.words);
    a.pairing().confirm(true).unwrap();
    c.pairing().confirm(true).unwrap();
    wait_stage(a.pairing(), PairingStage::Paired).await;
    wait_stage(c.pairing(), PairingStage::Paired).await;
    assert!(a.devices().members().iter().any(|m| m.id == c.id()));
}

#[tokio::test(flavor = "multi_thread")]
async fn removed_peer_bundling_hello_and_proof_in_one_round_burns_invitation() {
    let a = Node::open_new("A");
    let b_key = DeviceKey::from_seed(&[83; 32]);
    let b_id = b_key.id();
    a.devices().add_member(b_key.public(), "B", 1).unwrap();
    a.devices().remove_member(b_id).unwrap();

    let short = a.pairing().invite().unwrap().short_code.unwrap();
    let raw = Endpoint::bind(
        "127.0.0.1:0".parse().unwrap(),
        &b_key,
        Arc::new(|_: &[u8; 32]| true),
    )
    .unwrap();
    let link = raw.connect(a.addr(), Some(a.id())).await.unwrap();
    let reply = link
        .pair(PairRound {
            msgs: vec![
                Message::Hello {
                    pk: b_key.public(),
                    nonce: [3; 32],
                    kind: CodeKind::Short,
                },
                Message::Proof { mac: [0xBB; 32] },
            ],
            name: Some("B".into()),
        })
        .await;
    match reply {
        Ok(r) => {
            assert!(r.msgs.contains(&Message::Abort), "{r:?}");
            assert!(r.ops.is_empty());
        }
        Err(PeerError::Connection(_)) => {}
        Err(other) => panic!("unexpected error on bundled Hello+Proof: {other:?}"),
    }
    link.close();
    raw.close();

    let sa = a.pairing().status();
    assert_eq!(PairingStage::Failed, sa.stage, "{sa:?}");
    assert_eq!(Some("pair.wrong_code"), sa.failure.as_deref(), "{sa:?}");
    assert_eq!(None, sa.short_code);
    assert_eq!(None, sa.code);

    let c = Node::open_new("C");
    c.pairing().join_at(&short, &[a.addr().to_string()]).unwrap();
    wait_stage(c.pairing(), PairingStage::Failed).await;
    assert!(!a.devices().members().iter().any(|m| m.id == c.id()));
}

#[tokio::test(flavor = "multi_thread")]
async fn removed_peer_sending_confirm_after_valid_proof_is_refused() {
    let a = Node::open_new("A");
    let b_key = DeviceKey::from_seed(&[84; 32]);
    let b_id = b_key.id();
    a.devices().add_member(b_key.public(), "B", 1).unwrap();
    a.devices().remove_member(b_id).unwrap();

    let short = a.pairing().invite().unwrap().short_code.unwrap();
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let (mut session, hello) = Session::join(
        &JoinCode::Short(ShortCode::parse(&short).unwrap()),
        b_key.public(),
        now_secs,
    )
    .unwrap();
    let raw = Endpoint::bind(
        "127.0.0.1:0".parse().unwrap(),
        &b_key,
        Arc::new(|_: &[u8; 32]| true),
    )
    .unwrap();
    let link = raw.connect(a.addr(), Some(a.id())).await.unwrap();
    let r1 = link
        .pair(PairRound {
            msgs: vec![hello],
            name: Some("B".into()),
        })
        .await
        .expect("Round 1 returns Hello_I + Proof_I");
    let mut proof_j = Vec::new();
    for m in &r1.msgs {
        proof_j.extend(session.handle(m, now_secs));
    }
    assert!(proof_j.iter().any(|m| matches!(m, Message::Proof { .. })));

    let r2 = link
        .pair(PairRound {
            msgs: proof_j,
            name: Some("B".into()),
        })
        .await
        .expect_err("valid Proof_J must refuse with device removed")
        .to_string();
    assert!(r2.contains("device was removed"), "{r2}");

    let r3 = link
        .pair(PairRound {
            msgs: vec![Message::Confirm],
            name: Some("B".into()),
        })
        .await;
    assert!(r3.is_err(), "Round 3 Confirm must be refused: {r3:?}");
    link.close();
    raw.close();

    let still = a.pairing().status();
    assert_eq!(PairingStage::Waiting, still.stage, "{still:?}");
    assert_eq!(Some(short), still.short_code);
    assert!(!a.devices().members().iter().any(|m| m.id == b_id));
}

#[tokio::test(flavor = "multi_thread")]
async fn second_qr_attempt_after_removed_check_consumed_still_notes_removal() {
    let a = Node::open_new("A");
    let mut b = Node::open_new("B");
    let old_b = b.id();
    a.devices().add_member(b.devices().public_key(), "B", 1).unwrap();
    b.devices()
        .join(&a.devices().group_ops(), &a.devices().public_key())
        .unwrap();
    a.devices().remove_member(old_b).unwrap();
    b.devices().remove_member(a.id()).unwrap();

    let invited = a.pairing().invite().unwrap();
    let qr = invited.code.unwrap();
    let short = invited.short_code.unwrap();

    // Consume removed_checked first using another removed peer that disconnects after Round 1.
    let other_key = DeviceKey::from_seed(&[85; 32]);
    a.devices().add_member(other_key.public(), "R", 2).unwrap();
    a.devices().remove_member(other_key.id()).unwrap();
    let raw = Endpoint::bind(
        "127.0.0.1:0".parse().unwrap(),
        &other_key,
        Arc::new(|_: &[u8; 32]| true),
    )
    .unwrap();
    let link = raw.connect(a.addr(), Some(a.id())).await.unwrap();
    let r1 = link
        .pair(PairRound {
            msgs: vec![Message::Hello {
                pk: other_key.public(),
                nonce: [5; 32],
                kind: CodeKind::Short,
            }],
            name: Some("R".into()),
        })
        .await
        .expect("first removed peer consumes removed_checked");
    assert!(r1.msgs.iter().any(|m| matches!(m, Message::Proof { .. })));
    link.close();
    raw.close();

    // Now B joins via QR: inviter refuses directly without Proof_I, yet B trusts the refusal
    // because the QR pinned A's device ID.
    b.pairing().join(&qr).unwrap();
    let sb = wait_stage(b.pairing(), PairingStage::Failed).await;
    assert_eq!(Some("pair.device_removed"), sb.failure.as_deref(), "{sb:?}");
    assert_eq!(Some(false), b.devices().was_removed());

    let still = a.pairing().status();
    assert_eq!(PairingStage::Waiting, still.stage, "{still:?}");
    assert_eq!(Some(qr.clone()), still.code);
    assert_eq!(Some(short), still.short_code);

    // Restarting rotates B's key, and the same QR code pairs cleanly.
    b.restart().await;
    assert_ne!(old_b, b.id());
    b.pairing().join(&qr).unwrap();
    let sa = wait_stage(a.pairing(), PairingStage::Confirm).await;
    let sb = wait_stage(b.pairing(), PairingStage::Confirm).await;
    assert_eq!(sa.words, sb.words);
    a.pairing().confirm(true).unwrap();
    b.pairing().confirm(true).unwrap();
    wait_stage(a.pairing(), PairingStage::Paired).await;
    wait_stage(b.pairing(), PairingStage::Paired).await;
    assert!(a.devices().members().iter().any(|m| m.id == b.id()));
    assert!(!a.devices().members().iter().any(|m| m.id == old_b));
}
