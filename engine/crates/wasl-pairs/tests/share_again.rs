//! A device removes an accepted pair and accepts the same share again, on another folder. What it
//! has there must reach the offering device from the first file on, although that device still
//! remembers how far it had read the earlier pair, and which versions it had of the same names.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use wasl_core::conditions::DeviceState;
use wasl_core::nway::Index;
use wasl_core::{Route, RunStatus};
use wasl_devices::{DeviceConfig, Devices};
use wasl_engine::{Engine, EngineConfig, EngineError, Environment, Remote, RunOutcome, SystemClock, Trigger};
use wasl_fs::{LocalFs, StdFs};
use wasl_net::{MemoryKeyStore, ShareId};
use wasl_pairs::{Pairs, PairsEnv};
use wasl_store::{OLD_INDEX_LIMIT, Pair, SharedStore, Store};

const SHARE: ShareId = ShareId([7; 16]);

struct Nothing;
#[async_trait::async_trait]
impl PairsEnv for Nothing {
    fn own_dirs(&self) -> Vec<PathBuf> {
        Vec::new()
    }
}
impl Environment for Nothing {
    fn local_fs(&self, _: &Pair) -> wasl_engine::Result<Arc<dyn LocalFs>> {
        Err(EngineError::Other("not used".into()))
    }
    fn remote(&self, _: &Pair) -> wasl_engine::Result<Arc<dyn Remote>> {
        Err(EngineError::Other("not used".into()))
    }
    fn device_state(&self) -> DeviceState {
        DeviceState::unrestricted()
    }
}

struct Node {
    store: SharedStore,
    pairs: Pairs,
    engine: Engine,
    devices: Arc<Devices>,
    dir: tempfile::TempDir,
}

fn node(name: &str) -> Node {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir(&data).unwrap();
    let store = SharedStore::new(Store::open_in_memory().unwrap());
    let engine = Engine::new(
        store.clone(),
        Arc::new(Nothing),
        Arc::new(SystemClock),
        EngineConfig::default(),
        None,
    );
    let bin = dir.path().join("bin");
    let (devices, _) = Devices::open(
        &data,
        &MemoryKeyStore::default(),
        store.clone(),
        Arc::new(
            move |p: &Pair| Ok(Arc::new(StdFs::new(&p.local_root, bin.join(&p.id))) as Arc<dyn LocalFs>),
        ),
        name,
        &DeviceConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            discover: false,
            ..DeviceConfig::default()
        },
    )
    .unwrap();
    devices.set_pair_locks(engine.pair_locks());
    Node {
        pairs: Pairs::new(store.clone(), Arc::new(Nothing)),
        store,
        engine,
        devices,
        dir,
    }
}

impl Node {
    fn folder(&self, name: &str) -> PathBuf {
        let p = self.dir.path().join(name);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    async fn sync(&self, id: &str, trigger: Trigger) -> RunOutcome {
        if trigger == Trigger::Preview {
            self.store.lock().set_approve_once(id).unwrap();
        }
        let pair = self.store.lock().get_pair(id).unwrap().unwrap();
        let out = self.devices.sync_pair(&pair, trigger).await;
        assert_eq!(RunStatus::Success, out.status, "{out:?}");
        out
    }

    /// Accepts the share on `folder` as the pair `id`, held for its preview.
    async fn accept(&self, from: &Node, id: &str, folder: &Path) {
        self.devices.exchange_groups().await;
        let wanted = Pair::new(id, "", folder.to_str().unwrap());
        self.pairs
            .accept_offer(&self.engine, &self.devices, SHARE, from.devices.id(), wanted)
            .await
            .unwrap();
    }

    fn mark(&self, of: &Node) -> u64 {
        let peer = of.devices.id().to_string();
        self.store.lock().peer_since("a", &peer).unwrap()
    }
}

/// What the files of a folder hold.
fn texts(folder: &Path) -> BTreeSet<String> {
    std::fs::read_dir(folder)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_file())
        .map(|p| std::fs::read_to_string(p).unwrap())
        .collect()
}

fn write(folder: &Path, name: &str, text: &str) {
    std::fs::write(folder.join(name), text).unwrap();
}

fn read(folder: &Path, name: &str) -> Option<String> {
    std::fs::read_to_string(folder.join(name)).ok()
}

/// `a` shares "Projects" and `b` has accepted it, synced twelve edits of notes.txt and a file it
/// deleted again (draft.txt), and removed its pair.
async fn removed_after_a_while() -> (Node, PathBuf, Node) {
    let (a, b) = (node("Desktop"), node("Laptop"));
    let (here, first) = (a.folder("Projects"), b.folder("First"));
    let mut pair = Pair::new("a", "Projects", here.to_str().unwrap());
    pair.route = Route::Devices;
    a.store.lock().create_pair(&pair).unwrap();
    a.store.lock().set_share_id("a", &SHARE.to_hex()).unwrap();
    a.devices.add_member(b.devices.public_key(), "Laptop", 1).unwrap();
    b.devices
        .join(&a.devices.group_ops(), &a.devices.public_key())
        .unwrap();
    a.devices.connect(b.devices.local_addr().unwrap()).await.unwrap();
    b.devices.connect(a.devices.local_addr().unwrap()).await.unwrap();
    a.devices.share_with("a", false, &[b.devices.id()]).unwrap();

    b.accept(&a, "b1", &first).await;
    write(&first, "draft.txt", "a first draft");
    b.sync("b1", Trigger::Preview).await;
    a.sync("a", Trigger::Manual).await;
    std::fs::remove_file(first.join("draft.txt")).unwrap();
    for n in 1..=12 {
        write(&first, "notes.txt", &format!("notes, edit {n:02}"));
        b.sync("b1", Trigger::Manual).await;
    }
    a.sync("a", Trigger::Manual).await;
    assert_eq!(Some("notes, edit 12"), read(&here, "notes.txt").as_deref());
    assert_eq!(None, read(&here, "draft.txt"));
    b.store.lock().delete_pair("b1").unwrap();
    (a, here, b)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_file_in_the_new_folder_arrives() {
    let (a, here, b) = removed_after_a_while().await;
    let second = b.folder("Second");
    write(&second, "new.txt", "new here");
    b.accept(&a, "b2", &second).await;
    b.sync("b2", Trigger::Preview).await;
    a.sync("a", Trigger::Manual).await;
    assert_eq!(Some("new here"), read(&here, "new.txt").as_deref());
}

#[tokio::test(flavor = "multi_thread")]
async fn every_file_arrives_when_the_new_folder_has_more_changes_than_the_old_one_had() {
    let (a, here, b) = removed_after_a_while().await;
    let second = b.folder("Second");
    for n in 0..60 {
        write(&second, &format!("photo-{n:02}.txt"), &format!("photo {n}"));
    }
    b.accept(&a, "b2", &second).await;
    b.sync("b2", Trigger::Preview).await;
    a.sync("a", Trigger::Manual).await;
    let missing: Vec<u32> = (0..60)
        .filter(|n| read(&here, &format!("photo-{n:02}.txt")).is_none())
        .collect();
    assert!(missing.is_empty(), "never arrived: {missing:?}");
}

/// The new folder's notes.txt was never the old folder's: neither may replace the other unseen.
#[tokio::test(flavor = "multi_thread")]
async fn a_different_file_of_the_same_name_is_a_conflict_not_an_older_version() {
    let (a, here, b) = removed_after_a_while().await;
    let second = b.folder("Second");
    write(&second, "notes.txt", "other notes");
    b.accept(&a, "b2", &second).await;
    b.sync("b2", Trigger::Preview).await;
    for _ in 0..2 {
        a.sync("a", Trigger::Manual).await;
        b.sync("b2", Trigger::Manual).await;
    }
    let both = BTreeSet::from(["notes, edit 12".to_owned(), "other notes".to_owned()]);
    assert_eq!(both, texts(&second), "on the laptop");
    assert_eq!(both, texts(&here), "on the desktop");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_named_like_one_deleted_before_is_not_deleted_again() {
    let (a, here, b) = removed_after_a_while().await;
    let second = b.folder("Second");
    write(&second, "draft.txt", "another draft");
    b.accept(&a, "b2", &second).await;
    b.sync("b2", Trigger::Preview).await;
    a.sync("a", Trigger::Manual).await;
    b.sync("b2", Trigger::Manual).await;
    assert_eq!(
        Some("another draft"),
        read(&second, "draft.txt").as_deref(),
        "kept on the laptop"
    );
    assert_eq!(
        Some("another draft"),
        read(&here, "draft.txt").as_deref(),
        "on the desktop"
    );
}

/// How far the desktop had read the first pair of a laptop on the previous release.
const OLD_MARK: u64 = 14;

impl Node {
    fn set_mark(&self, of: &Node, since: u64) {
        let peer = of.devices.id().to_string();
        self.store.lock().set_peer_since("a", &peer, since).unwrap();
    }

    /// [`Node::accept`] and start, as the previous release does it: its new index counts from 0.
    async fn accept_and_start_like_the_previous_release(&self, from: &Node, folder: &Path) {
        self.accept(from, "b2", folder).await;
        let index = Index::new(self.devices.id().short_id());
        self.store.lock().save_index("b2", &index, None, &[]).unwrap();
        self.sync("b2", Trigger::Preview).await;
    }

    async fn sync_whatever_comes(&self, id: &str) -> RunOutcome {
        let pair = self.store.lock().get_pair(id).unwrap().unwrap();
        self.devices.sync_pair(&pair, Trigger::Manual).await
    }
}

/// `None`: the laptop ran this release and was set back to the previous one, so the mark is one of
/// this release's.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_file_arrives_from_a_device_that_counts_from_zero_again() {
    for mark in [Some(OLD_MARK), None] {
        let (a, here, b) = removed_after_a_while().await;
        if let Some(mark) = mark {
            a.set_mark(&b, mark);
        }
        let second = b.folder("Second");
        write(&second, "new.txt", "new here");
        b.accept_and_start_like_the_previous_release(&a, &second).await;
        a.sync("a", Trigger::Manual).await;
        assert_eq!(Some("new here"), read(&here, "new.txt").as_deref(), "{mark:?}");
        // Read to its end, it is read on from there: not from the start at every run.
        let end = a.mark(&b);
        assert!(end > 0 && end < OLD_MARK, "{end}");
        a.sync("a", Trigger::Manual).await;
        assert_eq!(end, a.mark(&b));
    }
}

/// The first reading of the new folder leaves a file for later, and the new count passes the old
/// mark before the next one.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_left_for_later_still_arrives_from_a_device_that_counts_from_zero_again() {
    let (a, here, b) = removed_after_a_while().await;
    a.set_mark(&b, OLD_MARK);
    let second = b.folder("Second");
    write(&second, "new.txt", "new here");
    b.accept_and_start_like_the_previous_release(&a, &second).await;
    let aside = b.dir.path().join("aside.txt");
    std::fs::rename(second.join("new.txt"), &aside).unwrap(); // can't be sent now
    a.sync_whatever_comes("a").await;
    assert_eq!(None, read(&here, "new.txt"));
    std::fs::rename(&aside, second.join("new.txt")).unwrap();
    for n in 0..60 {
        write(&second, &format!("photo-{n:02}.txt"), &format!("photo {n}"));
    }
    b.sync("b2", Trigger::Manual).await;
    a.sync("a", Trigger::Manual).await;
    assert_eq!(Some("photo 59"), read(&here, "photo-59.txt").as_deref());
    assert_eq!(Some("new here"), read(&here, "new.txt").as_deref());
}

/// The desktop syncs while the laptop has no pair for the share: whatever the laptop's new count,
/// it is read from the start.
#[tokio::test(flavor = "multi_thread")]
async fn a_device_seen_without_the_share_is_read_from_the_start() {
    let (a, here, b) = removed_after_a_while().await;
    a.set_mark(&b, OLD_MARK);
    a.sync_whatever_comes("a").await;
    let second = b.folder("Second");
    for n in 0..60 {
        write(&second, &format!("photo-{n:02}.txt"), &format!("photo {n}"));
    }
    b.accept_and_start_like_the_previous_release(&a, &second).await;
    a.sync("a", Trigger::Manual).await;
    let arrived = (0..60).filter(|n| here.join(format!("photo-{n:02}.txt")).exists());
    assert_eq!(60, arrived.count());
}

/// A device that stops sharing for a while is read on from where it was: only an index of the
/// previous release needs the reading from the start.
#[tokio::test(flavor = "multi_thread")]
async fn a_device_of_this_release_seen_without_the_share_keeps_its_place() {
    let (a, _, b) = removed_after_a_while().await;
    let before = a.mark(&b);
    assert!(before > OLD_INDEX_LIMIT, "{before}");
    a.sync_whatever_comes("a").await;
    assert_eq!(before, a.mark(&b));
}
