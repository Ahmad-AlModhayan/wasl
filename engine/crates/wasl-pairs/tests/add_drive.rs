//! Adding Google Drive to a folder that syncs with devices only (docs/DEVICES_ONLY.md, stories 27
//! to 30): the devices go on as before, the Drive side waits for its first preview, and no file is
//! lost, deleted or sent twice when it starts.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use wasl_core::conditions::DeviceState;
use wasl_core::{FindBy, Reach, Route, RunStatus, SyncMode};
use wasl_devices::{DeviceConfig, Devices};
use wasl_drive::DriveError;
use wasl_engine::{
    Engine, EngineConfig, Environment, MemoryRemote, Remote, RunOutcome, SystemClock, Trigger,
};
use wasl_fs::{LocalFs, StdFs};
use wasl_net::{MemoryKeyStore, ShareId};
use wasl_pairs::{DriveSide, PairError, Pairs, PairsEnv, Problem};
use wasl_proto::Lang;
use wasl_store::{Changeset, ChangesetStatus, Pair, SharedStore, Store};

const SHARE: ShareId = ShareId([7; 16]);
const ME: &str = "me@example.com";

struct NoRules;
#[async_trait::async_trait]
impl PairsEnv for NoRules {
    fn own_dirs(&self) -> Vec<PathBuf> {
        Vec::new()
    }
}

struct Env {
    remote: Arc<MemoryRemote>,
    signed_out: Mutex<bool>,
    /// Run once, when the devices part of a run opens the folder.
    when_devices_sync: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}
impl Environment for Env {
    fn local_fs(&self, p: &Pair) -> wasl_engine::Result<Arc<dyn LocalFs>> {
        let root = Path::new(&p.local_root);
        Ok(Arc::new(StdFs::new(root, root.parent().unwrap().join("bin"))))
    }
    fn remote(&self, _: &Pair) -> wasl_engine::Result<Arc<dyn Remote>> {
        if *self.signed_out.lock().unwrap() {
            let (message, user_action_required) = ("Sign in again".into(), true);
            return Err(DriveError::Auth {
                message,
                user_action_required,
            }
            .into());
        }
        Ok(self.remote.clone())
    }
    fn device_state(&self) -> DeviceState {
        DeviceState::unrestricted()
    }
}

/// A device with one folder, "p", that syncs with devices only.
struct Node {
    store: SharedStore,
    pairs: Pairs,
    engine: Arc<Engine>,
    devices: Arc<Devices>,
    env: Arc<Env>,
    root: PathBuf,
    dir: tempfile::TempDir,
}

fn node(name: &str, drive: &Arc<MemoryRemote>) -> Node {
    let dir = tempfile::tempdir().unwrap();
    let (root, data) = (dir.path().join("Shared"), dir.path().join("data"));
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(&data).unwrap();
    let store = SharedStore::new(Store::open(data.join("wasl.db")).unwrap());
    let env = Arc::new(Env {
        remote: drive.clone(),
        signed_out: Mutex::new(false),
        when_devices_sync: Mutex::new(None),
    });
    let engine = Arc::new(Engine::new(
        store.clone(),
        env.clone(),
        Arc::new(SystemClock),
        EngineConfig::default(),
        None,
    ));
    let files = env.clone();
    let (devices, _) = Devices::open(
        &data,
        &MemoryKeyStore::default(),
        store.clone(),
        Arc::new(move |p| {
            if let Some(hook) = files.when_devices_sync.lock().unwrap().take() {
                hook();
            }
            files.local_fs(p)
        }),
        name,
        &DeviceConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            discover: false,
            ..DeviceConfig::default()
        },
    )
    .unwrap();
    devices.work_with(&engine);
    let mut pair = Pair::new("p", "Shared", root.to_str().unwrap());
    pair.route = Route::Devices;
    store.lock().create_pair(&pair).unwrap();
    store.lock().set_share_id("p", &SHARE.to_hex()).unwrap();
    Node {
        pairs: Pairs::new(store.clone(), Arc::new(NoRules)),
        store,
        engine,
        devices,
        env,
        root,
        dir,
    }
}

/// Two connected devices that share the folder, one Drive with an empty folder "Photos".
async fn two() -> (Node, Node, Arc<MemoryRemote>) {
    let drive = Arc::new(MemoryRemote::new());
    drive.mkdirs("Photos");
    let (a, b) = (node("Phone", &drive), node("Laptop", &drive));
    let (da, db) = (&a.devices, &b.devices);
    da.add_member(db.public_key(), "Laptop", 1).unwrap();
    db.join(&da.group_ops(), &da.public_key()).unwrap();
    da.connect(db.local_addr().unwrap()).await.unwrap();
    db.connect(da.local_addr().unwrap()).await.unwrap();
    (a, b, drive)
}

fn photos(drive: &MemoryRemote) -> DriveSide {
    DriveSide {
        account_id: ME.into(),
        folder_id: drive.id_of("Photos").unwrap(),
        drive_id: None,
        remote_path: "My Drive/Photos".into(),
        vault_id: None,
    }
}

impl Node {
    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.root.join(name), text).unwrap();
    }
    fn read(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.root.join(name)).ok()
    }
    /// Every file of the folder with its content.
    fn files(&self) -> BTreeMap<String, String> {
        std::fs::read_dir(&self.root)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter_map(|n| self.read(&n).map(|t| (n, t)))
            .collect()
    }
    fn pair(&self) -> Pair {
        self.store.lock().get_pair("p").unwrap().unwrap()
    }
    fn change(&self, f: impl FnOnce(&mut Pair)) {
        let mut p = self.pair();
        f(&mut p);
        self.store.lock().update_pair(&p).unwrap();
        self.store.lock().set_pair_status("p", &p.status).unwrap();
    }
    async fn add_drive(&self, drive: &MemoryRemote) -> Result<Pair, PairError> {
        self.pairs.add_drive(&self.engine, "p", photos(drive)).await
    }
    async fn run(&self, trigger: Trigger) -> RunOutcome {
        let r = self
            .pairs
            .run(&self.engine, Some(&self.devices), "p", trigger)
            .await;
        r.outcome
    }
    async fn ok(&self, trigger: Trigger) -> RunOutcome {
        let r = self.run(trigger).await;
        assert_eq!(RunStatus::Success, r.status, "{r:?}");
        r
    }
    fn bin(&self) -> usize {
        self.store.lock().bin_entries(Some("p")).unwrap().len()
    }
}

/// Runs both devices until each has what the other has.
async fn settle(a: &Node, b: &Node) {
    for _ in 0..2 {
        a.ok(Trigger::Manual).await;
        b.ok(Trigger::Manual).await;
    }
}

fn on_drive(drive: &MemoryRemote) -> BTreeMap<String, String> {
    let text = |b: Vec<u8>| String::from_utf8(b).unwrap();
    let name = |k: String| k.strip_prefix("Photos/").unwrap_or(&k).to_owned();
    drive
        .files()
        .into_iter()
        .map(|(k, v)| (name(k), text(v)))
        .collect()
}

fn problem(r: Result<Pair, PairError>) -> Problem {
    match r {
        Err(PairError::Rule(p)) => p,
        other => panic!("expected a refusal with words, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_devices_side_stays_as_it_was() {
    let (a, b, drive) = two().await;
    a.change(|p| {
        p.reach = Reach::LanAndInternet;
        p.method = SyncMode::TwoWay;
        p.interval_minutes = 45;
    });
    let laptop = b.devices.id().to_string();
    a.store
        .lock()
        .set_share_scope("p", false, std::slice::from_ref(&laptop))
        .unwrap();
    a.write("old.txt", "old");
    settle(&a, &b).await;
    // Chosen once they are in step: these devices have no Tailscale between them.
    a.change(|p| p.find_by = FindBy::Tailscale);
    let index = a.store.lock().load_index("p").unwrap();
    assert!(index.is_some());

    let p = a.add_drive(&drive).await.unwrap();
    assert_eq!(Route::DriveAndDevices, p.route);
    assert_eq!(
        (Some(ME), Some("My Drive/Photos")),
        (p.account_id.as_deref(), Some(&*p.remote_path))
    );
    assert_eq!(
        (Reach::LanAndInternet, FindBy::Tailscale, SyncMode::TwoWay, 45),
        (p.reach, p.find_by.clone(), p.method, p.interval_minutes)
    );
    let s = a.store.lock();
    assert_eq!(Some(SHARE.to_hex()), s.share_id("p").unwrap());
    assert!(s.share_allows("p", &laptop).unwrap());
    assert_eq!(index, s.load_index("p").unwrap());
    assert!(p.status.hold_for_preview && p.status.drive_waits);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_devices_go_on_while_drive_waits_and_the_folder_says_so() {
    let (a, b, drive) = two().await;
    settle(&a, &b).await;
    a.add_drive(&drive).await.unwrap();
    a.write("mine.txt", "mine");
    b.write("theirs.txt", "theirs");
    settle(&a, &b).await;
    assert_eq!(Some("theirs"), a.read("theirs.txt").as_deref());
    assert_eq!(Some("mine"), b.read("mine.txt").as_deref());
    assert!(on_drive(&drive).is_empty(), "nothing on Drive before the preview");
    let st = a.pair().status;
    assert!(
        st.hold_for_preview && st.drive_waits,
        "the Drive side still waits: {st:?}"
    );
    assert!(st.last_success_at.is_some(), "the devices' runs count");

    let plan = a.pairs.preview(&a.engine, Some(&a.devices), "p").await.unwrap();
    assert_eq!(2, plan.plan.summary.uploads, "{plan:?}");
    a.ok(Trigger::Preview).await;
    assert_eq!(a.files(), on_drive(&drive));
    let st = a.pair().status;
    assert!(
        !st.hold_for_preview && !st.drive_waits && !st.approve_once,
        "{st:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_that_waited_for_its_own_preview_waits_whole() {
    let (a, b, drive) = two().await;
    b.write("theirs.txt", "theirs");
    b.ok(Trigger::Manual).await;
    a.change(|p| p.status.hold_for_preview = true);
    a.add_drive(&drive).await.unwrap();
    assert!(!a.pair().status.drive_waits);
    assert_eq!(RunStatus::Skipped, a.run(Trigger::Manual).await.status);
    assert!(a.files().is_empty(), "its devices were never approved either");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_only_in_drive_comes_to_every_device() {
    let (a, b, drive) = two().await;
    settle(&a, &b).await;
    drive.put_file("Photos/drive.txt", b"from drive");
    a.add_drive(&drive).await.unwrap();
    a.ok(Trigger::Preview).await;
    settle(&a, &b).await;
    for n in [&a, &b] {
        assert_eq!(Some("from drive"), n.read("drive.txt").as_deref());
    }
    assert_eq!(a.files(), on_drive(&drive));
    assert_eq!((0, 0), (a.bin(), b.bin()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_only_here_goes_to_drive_and_stays() {
    let (a, b, drive) = two().await;
    a.write("here.txt", "here");
    settle(&a, &b).await;
    a.add_drive(&drive).await.unwrap();
    a.ok(Trigger::Preview).await;
    settle(&a, &b).await;
    for files in [a.files(), b.files(), on_drive(&drive)] {
        assert_eq!(BTreeMap::from([("here.txt".into(), "here".into())]), files);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_same_file_on_both_sides_is_not_sent() {
    let (a, b, drive) = two().await;
    a.write("same.txt", "same");
    settle(&a, &b).await;
    drive.put_file("Photos/same.txt", b"same");
    a.add_drive(&drive).await.unwrap();
    a.ok(Trigger::Preview).await;
    settle(&a, &b).await;
    assert_eq!(
        (0, 0),
        (drive.bytes_uploaded(), drive.bytes_downloaded()),
        "nothing was sent"
    );
    for files in [a.files(), b.files(), on_drive(&drive)] {
        assert_eq!(BTreeMap::from([("same.txt".into(), "same".into())]), files);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn different_content_on_both_sides_keeps_both() {
    let (a, b, drive) = two().await;
    a.write("notes.txt", "from here");
    settle(&a, &b).await;
    drive.put_file("Photos/notes.txt", b"from drive");
    a.add_drive(&drive).await.unwrap();
    a.ok(Trigger::Preview).await;
    settle(&a, &b).await;
    for files in [a.files(), b.files(), on_drive(&drive)] {
        let mut texts: Vec<_> = files.values().map(String::as_str).collect();
        texts.sort_unstable();
        assert_eq!(
            vec!["from drive", "from here"],
            texts,
            "both versions, once each: {files:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_deleted_on_a_device_while_drive_waits_is_not_lost() {
    let (a, b, drive) = two().await;
    // Emptying the folder is a question of its own (docs/DEVICE_SYNC.md §4.1).
    for n in [&a, &b] {
        n.change(|p| p.mass_delete_guard = false);
    }
    a.write("gone.txt", "gone");
    a.write("both.txt", "both");
    settle(&a, &b).await;
    drive.put_file("Photos/both.txt", b"both");
    a.add_drive(&drive).await.unwrap();
    std::fs::remove_file(b.root.join("gone.txt")).unwrap();
    std::fs::remove_file(b.root.join("both.txt")).unwrap();
    b.ok(Trigger::Manual).await;
    a.ok(Trigger::Manual).await;
    assert!(a.files().is_empty(), "the deletion reached this device");
    assert_eq!(2, a.bin(), "and both files are in its bin");
    a.ok(Trigger::Preview).await;
    settle(&a, &b).await;
    // Drive's copy was never part of the deletion: it stays, and comes back to the devices.
    for files in [a.files(), b.files(), on_drive(&drive)] {
        assert_eq!(BTreeMap::from([("both.txt".into(), "both".into())]), files);
    }
    assert_eq!(2, a.bin());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_record_of_an_earlier_drive_folder_deletes_nothing() {
    let (a, b, drive) = two().await;
    a.write("kept.txt", "kept");
    settle(&a, &b).await;
    a.add_drive(&drive).await.unwrap();
    a.ok(Trigger::Preview).await;
    assert!(!a.store.lock().load_baseline("p").unwrap().is_empty());
    a.change(|p| p.route = Route::Devices);
    assert!(drive.trash_path("Photos/kept.txt"));
    a.add_drive(&drive).await.unwrap();
    assert!(a.store.lock().load_baseline("p").unwrap().is_empty());
    a.ok(Trigger::Preview).await;
    assert_eq!(Some("kept"), a.read("kept.txt").as_deref());
    assert_eq!(a.files(), on_drive(&drive));
}

/// Both devices add the same Drive folder; `at_once` starts both Drive sides together.
async fn both_add_drive(at_once: bool) {
    let (a, b, drive) = two().await;
    for i in 0..12 {
        a.write(&format!("f{i}.txt"), &format!("file {i}"));
    }
    for n in [&a, &b] {
        std::fs::create_dir(n.root.join("sub")).unwrap();
        std::fs::write(n.root.join("sub/in.txt"), "inside").unwrap();
    }
    settle(&a, &b).await;
    // Drive holds another version of one of them: both devices meet the same conflict.
    drive.put_file("Photos/f0.txt", b"another file 0");
    a.add_drive(&drive).await.unwrap();
    b.add_drive(&drive).await.unwrap();
    if at_once {
        let (x, y) = tokio::join!(a.run(Trigger::Preview), b.run(Trigger::Preview));
        for r in [x, y] {
            assert!(
                matches!(r.status, RunStatus::Success | RunStatus::Partial),
                "{r:?}"
            );
        }
    } else {
        a.ok(Trigger::Preview).await;
        b.ok(Trigger::Preview).await;
    }
    settle(&a, &b).await;
    let photos = drive.id_of("Photos").unwrap();
    let listing = drive.list_subtree(&photos, None).await.unwrap();
    assert!(listing.duplicates.is_empty(), "doubled: {:?}", listing.duplicates);
    let names: Vec<_> = listing.entries.iter().map(|e| &e.key).collect();
    assert_eq!(
        15,
        names.len(),
        "12 files, one copy, a folder and the file in it: {names:?}"
    );
    assert_eq!((a.files(), 13), (b.files(), a.files().len()));
    for (n, text) in [("f0.txt", "another file 0"), ("f1.txt", "file 1")] {
        assert_eq!(Some(text), a.read(n).as_deref());
    }
    assert!(
        a.files().values().any(|t| t == "file 0"),
        "the devices' version is kept"
    );
    let moved = (drive.bytes_uploaded(), drive.bytes_downloaded());
    for n in [&a, &b, &a, &b] {
        let r = n.ok(Trigger::Manual).await;
        let m = r.summary.unwrap();
        assert_eq!(
            (0, 0, 0, 0),
            (m.uploads, m.downloads, m.delete_local, m.delete_remote),
            "{m:?}"
        );
    }
    assert_eq!(
        moved,
        (drive.bytes_uploaded(), drive.bytes_downloaded()),
        "no endless rounds"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn two_devices_that_both_add_drive_double_nothing() {
    both_add_drive(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn two_devices_that_start_drive_at_the_same_moment_double_nothing() {
    for _ in 0..5 {
        both_add_drive(true).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_start_pressed_while_the_devices_sync_takes_its_turn() {
    let (a, b, drive) = two().await;
    a.write("here.txt", "here");
    settle(&a, &b).await;
    a.add_drive(&drive).await.unwrap();
    let run = a.engine.pair_locks().try_acquire("p").unwrap();
    let (r, ()) = tokio::join!(a.run(Trigger::Preview), async {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        drop(run);
    });
    assert_eq!(RunStatus::Success, r.status, "{r:?}");
    assert_eq!(a.files(), on_drive(&drive));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_start_that_waited_is_dropped_when_the_folder_was_paused_or_moved_meanwhile() {
    let paused = |p: &mut Pair| p.paused = true;
    let moved = |p: &mut Pair| p.drive_folder_id = Some("elsewhere".into());
    let off = |p: &mut Pair| p.enabled = false;
    for change in [&paused as &(dyn Fn(&mut Pair) + Sync), &moved, &off] {
        let (a, b, drive) = two().await;
        a.write("here.txt", "here");
        settle(&a, &b).await;
        a.add_drive(&drive).await.unwrap();
        let run = a.engine.pair_locks().try_acquire("p").unwrap();
        let (r, ()) = tokio::join!(a.run(Trigger::Preview), async {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            let mut p = a.pair();
            change(&mut p);
            a.store.lock().update_pair(&p).unwrap();
            drop(run);
        });
        assert_eq!(RunStatus::Skipped, r.status, "{r:?}");
        assert!(a.pair().status.hold_for_preview && !a.pair().status.approve_once);
        assert!(on_drive(&drive).is_empty());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_also_stops_a_start_that_waits_for_the_devices() {
    let (a, b, drive) = two().await;
    a.write("here.txt", "here");
    settle(&a, &b).await;
    a.add_drive(&drive).await.unwrap();
    let run = a.engine.pair_locks().try_acquire("p").unwrap();
    let (r, ()) = tokio::join!(a.run(Trigger::Preview), async {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        a.engine.cancel("p");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        drop(run);
    });
    assert_eq!(RunStatus::Cancelled, r.status, "{r:?}");
    assert!(a.pair().status.only_drive_waits());
    assert!(on_drive(&drive).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn signing_out_while_drive_waits_leaves_the_devices_syncing() {
    let (a, b, drive) = two().await;
    settle(&a, &b).await;
    a.add_drive(&drive).await.unwrap();
    *a.env.signed_out.lock().unwrap() = true;
    a.write("out.txt", "out");
    settle(&a, &b).await;
    assert_eq!(Some("out"), b.read("out.txt").as_deref());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unshared_folder_takes_drive_alone() {
    let (a, _b, drive) = two().await;
    a.store.lock().remove_share_id("p").unwrap();
    a.write("here.txt", "here");
    let p = a.add_drive(&drive).await.unwrap();
    assert_eq!((Route::Drive, false), (p.route, p.status.drive_waits));
    assert_eq!(RunStatus::Skipped, a.run(Trigger::Manual).await.status);
    a.ok(Trigger::Preview).await;
    assert_eq!(a.files(), on_drive(&drive));
}

#[tokio::test(flavor = "multi_thread")]
async fn refusals_have_words_and_change_nothing() {
    let (a, _b, drive) = two().await;
    let before = a.pair();
    let mut refused = Vec::new();

    *a.env.signed_out.lock().unwrap() = true;
    refused.push(problem(a.add_drive(&drive).await));
    *a.env.signed_out.lock().unwrap() = false;

    let to = DriveSide {
        folder_id: "nowhere".into(),
        ..photos(&drive)
    };
    refused.push(problem(a.pairs.add_drive(&a.engine, "p", to).await));

    let lock = a.engine.pair_locks().try_acquire("p").unwrap();
    refused.push(problem(a.add_drive(&drive).await));
    drop(lock);

    // Another folder here uses the chosen Drive folder, one inside it, or one around it.
    drive.mkdirs("Photos/2026");
    let other = a.dir.path().join("Other");
    for theirs in ["Photos", "Photos/2026", ""] {
        let mut p = Pair::new("other", "Other", other.to_str().unwrap());
        p.account_id = Some("else@example.com".into());
        p.drive_folder_id = Some(drive.id_of(theirs).unwrap_or_else(|| "root".into()));
        a.store.lock().create_pair(&p).unwrap();
        let why = problem(a.add_drive(&drive).await);
        let (folder, pair) = ("My Drive/Photos".into(), "Other".into());
        assert_eq!(Problem::DriveOverlaps { folder, pair }, why, "{theirs:?}");
        a.store.lock().delete_pair("other").unwrap();
        refused.push(why);
    }
    assert_eq!(before, a.pair(), "a refusal changes nothing");

    a.add_drive(&drive).await.unwrap();
    refused.push(problem(a.add_drive(&drive).await));
    refused.push(Problem::DriveAgentChanges {
        pair: "Shared".into(),
    });
    let keys: Vec<_> = refused.iter().map(Problem::key).collect();
    assert_eq!(
        vec![
            "pair.drive_signed_out",
            "pair.drive_no_access",
            "pair.drive_syncing",
            "pair.drive_overlaps",
            "pair.drive_overlaps",
            "pair.drive_overlaps",
            "pair.has_drive",
            "pair.drive_agent_changes",
        ],
        keys
    );
    for p in refused {
        let (en, ar) = (p.words(Lang::En), p.words(Lang::Ar));
        assert_eq!((p.key(), p.key()), (&*en.key, &*ar.key));
        assert_ne!(en.text, ar.text);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agents_waiting_changes_refuse_it() {
    let (a, _b, drive) = two().await;
    let changes = Changeset {
        id: "cs".into(),
        pair_id: Some("p".into()),
        actor: "agent:test".into(),
        label: None,
        scope: String::new(),
        session: None,
        status: ChangesetStatus::Open,
        started_at: 1,
        ended_at: None,
        decided_at: None,
    };
    a.store.lock().create_changeset(&changes, &[]).unwrap();
    let why = problem(a.add_drive(&drive).await);
    assert_eq!(
        Problem::DriveAgentChanges {
            pair: "Shared".into()
        },
        why
    );
    assert_eq!(Route::Devices, a.pair().route);
}

#[tokio::test(flavor = "multi_thread")]
async fn signing_in_or_out_changes_no_folder() {
    let (a, b, _drive) = two().await;
    settle(&a, &b).await;
    let before = Pair {
        status: Default::default(),
        ..a.pair()
    };
    let same = |n: &Node| {
        let now = Pair {
            status: Default::default(),
            ..n.pair()
        };
        assert_eq!(before, now);
    };
    a.store.lock().set_account_email(ME, ME).unwrap(); // signed in
    same(&a);
    a.write("in.txt", "in");
    settle(&a, &b).await;
    a.store
        .lock()
        .set_account_auth_error(ME, Some("signed out"))
        .unwrap();
    assert!(a.store.lock().remove_account(ME).unwrap());
    *a.env.signed_out.lock().unwrap() = true;
    same(&a);
    a.write("out.txt", "out");
    settle(&a, &b).await;
    assert_eq!(a.files(), b.files());
    assert_eq!(
        2,
        b.files().len(),
        "a devices-only folder syncs without an account"
    );
}

/// B deletes a file. A starts Drive with that file still here, then hears of the deletion from B;
/// then B adds the same Drive folder. After that nobody touches anything.
#[tokio::test(flavor = "multi_thread")]
async fn a_deletion_between_two_starts_settles() {
    let (a, b, drive) = two().await;
    a.write("keep.txt", "keep");
    a.write("gone.txt", "gone");
    settle(&a, &b).await;
    std::fs::remove_file(b.root.join("gone.txt")).unwrap();
    b.ok(Trigger::Instant).await;
    a.add_drive(&drive).await.unwrap();
    a.ok(Trigger::Preview).await;
    b.add_drive(&drive).await.unwrap();
    b.ok(Trigger::Preview).await;
    let mut seen = Vec::new();
    for _ in 0..12 {
        a.ok(Trigger::Schedule).await;
        b.ok(Trigger::Schedule).await;
        let has = |m: BTreeMap<String, String>| m.contains_key("gone.txt");
        seen.push([has(a.files()), has(b.files()), has(on_drive(&drive))]);
    }
    assert!(
        seen[6..].iter().all(|s| s == &seen[6]),
        "it comes and goes: {seen:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_google_document_is_not_doubled_by_the_second_device() {
    let (a, b, drive) = two().await;
    drive.put_google_doc("Photos/Budget", "application/vnd.google-apps.document");
    a.add_drive(&drive).await.unwrap();
    a.ok(Trigger::Preview).await;
    settle(&a, &b).await;
    b.add_drive(&drive).await.unwrap();
    b.ok(Trigger::Preview).await;
    settle(&a, &b).await;
    let names: Vec<_> = a.files().into_keys().collect();
    assert_eq!(
        vec!["Budget.docx"],
        names,
        "on Drive: {:?}",
        on_drive(&drive).keys()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn unsharing_while_drive_waits_leaves_no_mark() {
    let (a, _b, drive) = two().await;
    a.add_drive(&drive).await.unwrap();
    let s = a.store.lock();
    s.remove_share_id("p").unwrap();
    s.set_pair_route("p", Route::Drive).unwrap();
    for key in ["drive_waits:p", "drive_first:p"] {
        assert_eq!(None, s.setting(key).unwrap(), "{key}");
    }
}

/// The same, with the first device's Drive side long started: B deletes a file, A hears of it or
/// not yet, and B adds the Drive folder.
#[tokio::test(flavor = "multi_thread")]
async fn a_deletion_after_the_first_start_settles() {
    for a_heard in [false, true] {
        let (a, b, drive) = two().await;
        a.write("keep.txt", "keep");
        a.write("gone.txt", "gone");
        settle(&a, &b).await;
        a.add_drive(&drive).await.unwrap();
        a.ok(Trigger::Preview).await;
        std::fs::remove_file(b.root.join("gone.txt")).unwrap();
        b.ok(Trigger::Instant).await;
        if a_heard {
            a.ok(Trigger::Schedule).await;
            let there = on_drive(&drive).contains_key("gone.txt");
            assert!(!there, "it leaves Drive in the run that heard of it");
        }
        b.add_drive(&drive).await.unwrap();
        b.ok(Trigger::Preview).await;
        let mut seen = Vec::new();
        for _ in 0..8 {
            a.ok(Trigger::Schedule).await;
            b.ok(Trigger::Schedule).await;
            seen.push([a.files(), b.files(), on_drive(&drive)]);
        }
        let end = &seen[3];
        assert!(seen[3..].iter().all(|s| s == end), "it comes and goes: {seen:?}");
        assert!(end.iter().all(|s| s == &end[0]), "{end:?}");
    }
}

/// A file changed, or made again, after another device deleted it is the person's: it stays.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_changed_or_made_again_after_the_deletion_stays() {
    for made_again in [false, true] {
        let (a, b, drive) = two().await;
        // Emptying the folder is a question of its own (docs/DEVICE_SYNC.md §4.1).
        for n in [&a, &b] {
            n.change(|p| p.mass_delete_guard = false);
        }
        a.write("notes.txt", "old");
        settle(&a, &b).await;
        std::fs::remove_file(b.root.join("notes.txt")).unwrap();
        b.ok(Trigger::Instant).await;
        if made_again {
            a.ok(Trigger::Instant).await;
            assert!(a.files().is_empty());
        }
        a.write("notes.txt", "written after");
        for n in [&a, &b] {
            n.add_drive(&drive).await.unwrap();
            n.ok(Trigger::Preview).await;
        }
        settle(&a, &b).await;
        settle(&a, &b).await;
        for files in [a.files(), b.files(), on_drive(&drive)] {
            assert!(files.values().any(|t| t == "written after"), "{files:?}");
        }
    }
}

/// The deletions that reach Drive in the same run are guarded like any others, also in a run the
/// person started from the preview.
#[tokio::test(flavor = "multi_thread")]
async fn many_deletions_from_a_device_still_stop_and_ask() {
    let (a, b, drive) = two().await;
    for i in 0..60 {
        a.write(&format!("f{i}.txt"), &format!("file {i}"));
    }
    settle(&a, &b).await;
    a.add_drive(&drive).await.unwrap();
    a.ok(Trigger::Preview).await;
    for i in 0..50 {
        std::fs::remove_file(b.root.join(format!("f{i}.txt"))).unwrap();
    }
    // Nobody was asked there.
    b.change(|p| p.mass_delete_guard = false);
    b.ok(Trigger::Instant).await;
    let r = a.run(Trigger::Preview).await;
    assert_eq!(RunStatus::Blocked, r.status, "{r:?}");
    assert_eq!((60, 60), (a.files().len(), on_drive(&drive).len()));
    assert!(a.pair().status.pending_approval);
    a.approve();
    a.ok(Trigger::Manual).await;
    assert_eq!((10, 10), (a.files().len(), on_drive(&drive).len()));
}

/// Drive holds two folders with one name: every device uses the one made first, and one that synced
/// the newer one before goes on with that.
#[tokio::test(flavor = "multi_thread")]
async fn of_two_folders_with_one_name_the_one_made_first_counts() {
    let (a, b, drive) = two().await;
    drive.put_file("Photos/sub/in.txt", b"in the first");
    drive.put_file("Photos/sub/deep/x.txt", b"deep");
    let first = drive.id_of("Photos/sub").unwrap();
    let photos = drive.id_of("Photos").unwrap();
    let newer = drive.create_folder(&photos, "sub").await.unwrap().id;
    std::fs::create_dir(a.root.join("sub")).unwrap();
    a.write("sub/mine.txt", "mine");
    settle(&a, &b).await;
    for n in [&a, &b] {
        n.add_drive(&drive).await.unwrap();
        n.ok(Trigger::Preview).await;
    }
    settle(&a, &b).await;
    for n in [&a, &b] {
        assert_eq!(Some("in the first"), n.read("sub/in.txt").as_deref());
        assert_eq!(Some("deep"), n.read("sub/deep/x.txt").as_deref());
        assert_eq!(Some("mine"), n.read("sub/mine.txt").as_deref());
    }
    let inside = drive.list_subtree(&first, None).await.unwrap().entries;
    assert!(inside.iter().any(|e| e.key == "mine.txt"), "{inside:?}");
    let inside = drive.list_subtree(&newer, None).await.unwrap().entries;
    assert!(inside.is_empty(), "{inside:?}");

    let mut row = a.store.lock().load_baseline("p").unwrap()["sub"].clone();
    row.remote_id = Some(newer);
    a.store.lock().put_baseline("p", &row).unwrap();
    a.run(Trigger::Manual).await;
    assert_eq!(Some("mine"), a.read("sub/mine.txt").as_deref());
}

const DOCUMENT: &str = "application/vnd.google-apps.document";

/// One Google document, exported once on each device and never sent back to Drive.
fn one_document(a: &Node, b: &Node, drive: &MemoryRemote) {
    for n in [a, b] {
        assert_eq!(vec!["Budget.docx"], n.files().into_keys().collect::<Vec<_>>());
    }
    assert_eq!(vec!["Budget"], on_drive(drive).into_keys().collect::<Vec<_>>());
}

/// The document changed on Drive after the first device's export came over.
#[tokio::test(flavor = "multi_thread")]
async fn a_google_document_changed_between_two_starts_is_not_doubled() {
    let (a, b, drive) = two().await;
    drive.put_google_doc("Photos/Budget", DOCUMENT);
    a.add_drive(&drive).await.unwrap();
    a.ok(Trigger::Preview).await;
    settle(&a, &b).await;
    drive.put_file("Photos/Budget", b"changed");
    b.add_drive(&drive).await.unwrap();
    b.ok(Trigger::Preview).await;
    settle(&a, &b).await;
    one_document(&a, &b, &drive);
}

/// Both devices sync with Drive already: one exports a new document, and the devices bring it over
/// before the other looks at Drive.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_google_document_is_not_doubled_in_a_folder_with_both() {
    let (a, b, drive) = two().await;
    settle(&a, &b).await;
    for n in [&a, &b] {
        n.add_drive(&drive).await.unwrap();
        n.ok(Trigger::Preview).await;
    }
    drive.put_google_doc("Photos/Budget", DOCUMENT);
    a.ok(Trigger::Manual).await;
    b.devices.sync_pair(&b.pair(), Trigger::Manual).await;
    assert!(b.read("Budget.docx").is_some(), "the devices brought it");
    settle(&a, &b).await;
    one_document(&a, &b, &drive);
}

/// A file of the person's own with the name an export would have is never taken for one.
#[tokio::test(flavor = "multi_thread")]
async fn a_persons_own_file_is_not_taken_for_an_export() {
    let (a, b, drive) = two().await;
    b.write("Budget.docx", "written by hand");
    settle(&a, &b).await;
    drive.put_google_doc("Photos/Budget", DOCUMENT);
    for n in [&a, &b] {
        n.add_drive(&drive).await.unwrap();
        n.ok(Trigger::Preview).await;
    }
    settle(&a, &b).await;
    for n in [&a, &b] {
        assert_eq!(Some("written by hand"), n.read("Budget.docx").as_deref());
        assert!(n.read("Budget (Google Doc).docx").is_some());
        assert_eq!(2, n.files().len(), "{:?}", n.files().keys());
    }
    assert_eq!("written by hand", on_drive(&drive)["Budget.docx"]);
}

/// Two folders here take a Drive folder and one inside it at the same moment: one is refused.
#[tokio::test(flavor = "multi_thread")]
async fn two_folders_cannot_take_nested_drive_folders_at_once() {
    let (a, _b, drive) = two().await;
    drive.mkdirs("Photos/2026");
    let other = a.dir.path().join("Other");
    std::fs::create_dir(&other).unwrap();
    let mut q = Pair::new("q", "Other", other.to_str().unwrap());
    q.route = Route::Devices;
    a.store.lock().create_pair(&q).unwrap();
    let inner = DriveSide {
        folder_id: drive.id_of("Photos/2026").unwrap(),
        remote_path: "My Drive/Photos/2026".into(),
        ..photos(&drive)
    };
    // The second call lands while the first one links its vault: after its look at Drive, before
    // it saves.
    struct Meanwhile(Arc<Engine>, SharedStore, Mutex<Option<DriveSide>>);
    #[async_trait::async_trait]
    impl PairsEnv for Meanwhile {
        fn own_dirs(&self) -> Vec<PathBuf> {
            Vec::new()
        }
        async fn link_vault(&self, _: &mut Pair) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            let inner = self.2.lock().unwrap().take().unwrap();
            let pairs = Pairs::new(self.1.clone(), Arc::new(NoRules));
            pairs.add_drive(&self.0, "q", inner).await.unwrap();
            Ok(())
        }
    }
    let env = Meanwhile(a.engine.clone(), a.store.clone(), Mutex::new(Some(inner)));
    let pairs = Pairs::new(a.store.clone(), Arc::new(env));
    let lost = pairs.add_drive(&a.engine, "p", photos(&drive)).await;
    assert!(matches!(problem(lost), Problem::DriveOverlaps { .. }));
    assert_eq!(Route::Devices, a.pair().route);
}

#[tokio::test(flavor = "multi_thread")]
async fn devices_only_again_while_drive_waits_is_as_before_drive() {
    let (a, b, drive) = two().await;
    a.write("here.txt", "here");
    settle(&a, &b).await;
    let before = a.pair().status;
    a.add_drive(&drive).await.unwrap();
    let with_drive = a.pair();
    let mut p = with_drive.clone();
    p.route = Route::Devices;
    a.pairs.update(&a.engine, p).await.unwrap();
    let now = a.pair();
    assert_eq!(
        (None, None, before),
        (now.account_id, now.drive_folder_id, now.status)
    );
    assert_eq!(Some(SHARE.to_hex()), a.store.lock().share_id("p").unwrap());
    for key in ["drive_waits:p", "drive_first:p"] {
        assert_eq!(None, a.store.lock().setting(key).unwrap(), "{key}");
    }
    a.write("more.txt", "more");
    settle(&a, &b).await;
    assert_eq!(Some("more"), b.read("more.txt").as_deref());
    // Saved with Drive once more, by an app that still has it: nothing goes there unseen.
    a.pairs.update(&a.engine, with_drive).await.unwrap();
    assert_eq!(RunStatus::Skipped, a.run(Trigger::Schedule).await.status);
    assert!(on_drive(&drive).is_empty());
}

/// A start behind a run with devices says so at once, and is not lost.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_that_waits_says_so_at_once_and_stands() {
    let (a, b, drive) = two().await;
    a.write("here.txt", "here");
    settle(&a, &b).await;
    a.add_drive(&drive).await.unwrap();
    let words = |n: &Node| {
        let pair = n.pair();
        let facts = wasl_proto::Facts {
            pair: &pair,
            running: true,
            open_conflicts: 0,
            signed_out: false,
            sign_in_cause: None,
            blocker: None,
            free_bytes: None,
            skipped: None,
            runs: &[],
        };
        let s = wasl_proto::folder_status(&facts, Lang::En, &mut |_| {});
        (s.words.key, s.needs_you.len())
    };
    assert_eq!(("folder.needs_you".to_owned(), 1), words(&a));
    let run = a.engine.pair_locks().try_acquire("p").unwrap();
    let started = std::time::Instant::now();
    let (r, ()) = tokio::join!(a.run(Trigger::Preview), async {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(("folder.drive_starts_next".to_owned(), 0), words(&a));
    });
    assert_eq!(Some(wasl_pairs::DRIVE_STARTS_NEXT), r.message.as_deref(), "{r:?}");
    assert!(started.elapsed().as_secs() < 60, "{:?}", started.elapsed());
    assert!(on_drive(&drive).is_empty());
    drop(run);
    a.ok(Trigger::Schedule).await;
    assert_eq!(a.files(), on_drive(&drive));
    assert!(!a.pair().status.hold_for_preview);
}

/// A version that comes from a device over one here is on Drive after the same run: left for the next
/// one, two devices can go on exchanging two versions through Drive.
#[tokio::test(flavor = "multi_thread")]
async fn a_version_from_a_device_reaches_drive_in_the_same_run() {
    let (a, b, drive) = two().await;
    a.write("notes.txt", "first");
    settle(&a, &b).await;
    a.add_drive(&drive).await.unwrap();
    a.ok(Trigger::Preview).await;
    b.write("notes.txt", "second one");
    b.devices.sync_pair(&b.pair(), Trigger::Manual).await;
    a.ok(Trigger::Manual).await;
    assert_eq!("second one", a.files()["notes.txt"]);
    assert_eq!("second one", on_drive(&drive)["notes.txt"]);
}

/// As `a_deletion_after_the_first_start_settles`, while a program on the first device holds another
/// file open: Wasl can't read that one, so each of its runs with Drive is partly done.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn a_deletion_settles_while_a_program_holds_another_file_open() {
    use std::os::windows::fs::OpenOptionsExt;
    let (a, b, drive) = two().await;
    a.write("keep.txt", "keep");
    a.write("gone.txt", "gone");
    settle(&a, &b).await;
    a.add_drive(&drive).await.unwrap();
    a.ok(Trigger::Preview).await;
    a.write("open.txt", "open in a program");
    let mut open = std::fs::OpenOptions::new();
    let open = open
        .read(true)
        .share_mode(0)
        .open(a.root.join("open.txt"))
        .unwrap();
    deletion_settles_while_partial(&a, &b, &drive).await;
    drop(open);
    settle(&a, &b).await;
    assert_eq!("open in a program", b.files()["open.txt"]);
    assert_eq!(a.files(), on_drive(&drive));
}

/// The same with a file that Drive refuses each time, on any system.
#[tokio::test(flavor = "multi_thread")]
async fn a_deletion_settles_while_drive_refuses_another_file() {
    let (a, b, drive) = two().await;
    a.write("keep.txt", "keep");
    a.write("gone.txt", "gone");
    settle(&a, &b).await;
    a.add_drive(&drive).await.unwrap();
    a.ok(Trigger::Preview).await;
    drive.poison("open.txt");
    a.write("open.txt", "refused");
    deletion_settles_while_partial(&a, &b, &drive).await;
}

async fn deletion_settles_while_partial(a: &Node, b: &Node, drive: &MemoryRemote) {
    std::fs::remove_file(b.root.join("gone.txt")).unwrap();
    b.ok(Trigger::Instant).await;
    assert_eq!(RunStatus::Partial, a.run(Trigger::Schedule).await.status);
    let there = on_drive(drive).contains_key("gone.txt");
    assert!(!there, "it leaves Drive in the run that heard of it");
    b.add_drive(drive).await.unwrap();
    b.run(Trigger::Preview).await;
    let mut seen = Vec::new();
    for _ in 0..12 {
        assert_eq!(RunStatus::Partial, a.run(Trigger::Schedule).await.status);
        b.run(Trigger::Schedule).await;
        let has = |m: BTreeMap<String, String>| m.contains_key("gone.txt");
        seen.push([has(a.files()), has(b.files()), has(on_drive(drive))]);
    }
    assert!(
        seen.iter().all(|s| s == &[false; 3]),
        "it comes and goes: {seen:?}"
    );
}

/// Everything asked of Drive so far.
fn asked(drive: &MemoryRemote) -> u32 {
    let calls = ["List", "ListTopLevel", "Download", "Export", "Upload"];
    let more = ["CreateFolder", "Trash", "Whereabouts"];
    calls.iter().chain(&more).map(|op| drive.calls(op)).sum()
}

/// A file that Drive refuses, or that a program holds open, can stay that way for hours. The runs
/// meanwhile look at Drive once each, also when it differs from Drive's and other files come from the
/// devices; only one in which the devices deleted or replaced something here looks again.
#[tokio::test(flavor = "multi_thread")]
async fn runs_that_stay_partial_do_not_ask_drive_twice() {
    let (a, b, drive) = two().await;
    a.write("stuck.txt", "as on Drive");
    a.write("notes.txt", "0");
    settle(&a, &b).await;
    a.add_drive(&drive).await.unwrap();
    a.ok(Trigger::Preview).await;
    drive.poison("stuck.txt");
    a.write("stuck.txt", "changed here, and refused by Drive");
    a.run(Trigger::Schedule).await;
    // Each run: the listing, and the one try to send the refused file.
    let mut ten = Vec::new();
    for what in ["nothing", "a new file", "a new version", "a deletion"] {
        let (lists, all) = (drive.calls("List"), asked(&drive));
        for n in 0..10 {
            match what {
                "a new file" => b.write(&format!("new {n}.txt"), "new"),
                "a new version" => b.write("notes.txt", &"x".repeat(n + 2)),
                "a deletion" => std::fs::remove_file(b.root.join(format!("new {n}.txt"))).unwrap(),
                _ => {}
            }
            b.devices.sync_pair(&b.pair(), Trigger::Manual).await;
            assert_eq!(RunStatus::Partial, a.run(Trigger::Schedule).await.status);
        }
        ten.push((what, drive.calls("List") - lists, asked(&drive) - all));
    }
    println!("ten runs each, listings and all requests: {ten:?}");
    let lists: Vec<u32> = ten.iter().map(|t| t.1).collect();
    assert_eq!([10, 10, 20, 20], lists[..], "{ten:?}");
    assert_eq!(20, ten[0].2, "{ten:?}");
}

/// A run that Drive failed, that stopped to ask, or that wasn't to run at all doesn't look at Drive a
/// second time, whatever the devices deleted; the first later one that goes through sends it.
#[tokio::test(flavor = "multi_thread")]
async fn only_a_run_that_went_through_looks_at_drive_again() {
    for why in [
        "failed",
        "signed out",
        "asks first",
        "paused",
        "waits for its preview",
    ] {
        let (a, b, drive) = two().await;
        a.write("gone.txt", "gone");
        for n in 0..30 {
            a.write(&format!("{n}.txt"), "one of many");
        }
        settle(&a, &b).await;
        a.add_drive(&drive).await.unwrap();
        if why != "waits for its preview" {
            a.ok(Trigger::Preview).await;
        }
        std::fs::remove_file(b.root.join("gone.txt")).unwrap();
        b.devices.sync_pair(&b.pair(), Trigger::Manual).await;
        match why {
            "failed" => drive.fail_next(
                wasl_engine::Op::List,
                DriveError::Http {
                    code: 400,
                    reason: None,
                    message: "no".into(),
                },
            ),
            "signed out" => *a.env.signed_out.lock().unwrap() = true,
            "asks first" => {
                for n in 0..30 {
                    std::fs::remove_file(a.root.join(format!("{n}.txt"))).unwrap();
                }
            }
            "paused" => a.change(|p| p.paused = true),
            _ => {}
        }
        let (before, lists) = (on_drive(&drive), drive.calls("List"));
        let r = a.run(Trigger::Schedule).await;
        let (status, looks) = match why {
            "failed" => (RunStatus::Failed, 1),
            "signed out" => (RunStatus::Failed, 0),
            "asks first" => (RunStatus::Blocked, 1),
            "paused" => (RunStatus::Skipped, 0),
            _ => (RunStatus::Success, 0),
        };
        assert_eq!(
            (status, looks),
            (r.status, drive.calls("List") - lists),
            "{why}: {r:?}"
        );
        assert_eq!(before, on_drive(&drive), "{why}");
        assert_eq!(why == "paused", a.files().contains_key("gone.txt"), "{why}");
        if why == "failed" {
            a.ok(Trigger::Schedule).await;
            assert!(!on_drive(&drive).contains_key("gone.txt"));
        }
        if why == "asks first" {
            assert!(a.pair().status.pending_approval, "still the person's to answer");
        }
    }
}

/// What failed in the first look at Drive can go through in the second: the run then ends well, as
/// the folder's status says. Its counts are what both did, and a file tried twice counts once.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_look_that_went_through_is_the_result() {
    for fails in [false, true] {
        let (a, b, drive) = two().await;
        a.write("keep.txt", "keep");
        a.write("gone.txt", "gone");
        settle(&a, &b).await;
        a.add_drive(&drive).await.unwrap();
        a.ok(Trigger::Preview).await;
        std::fs::remove_file(b.root.join("gone.txt")).unwrap();
        b.devices.sync_pair(&b.pair(), Trigger::Manual).await;
        a.write("one.txt", "one");
        a.write("two.txt", "two");
        if fails {
            drive.fail_next(
                wasl_engine::Op::Upload,
                DriveError::Http {
                    code: 400,
                    reason: None,
                    message: "once".into(),
                },
            );
        }
        let done = a.ok(Trigger::Schedule).await.summary.unwrap();
        assert_eq!((2, 1), (done.uploads, done.delete_remote), "{fails}");
        assert_eq!(Some(RunStatus::Success), a.pair().status.last_status);
        assert_eq!(a.files(), on_drive(&drive));
    }
}

/// Stop, or a pause, while the devices sync also holds back the second look at Drive, in a run the
/// person started too: a manual run would go on in a paused folder.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_or_a_pause_while_the_devices_sync_leaves_drive_alone() {
    for (why, partial) in [("stop", false), ("stop", true), ("pause", false), ("pause", true)] {
        let (a, b, drive) = two().await;
        a.write("keep.txt", "keep");
        a.write("gone.txt", "gone");
        settle(&a, &b).await;
        a.add_drive(&drive).await.unwrap();
        a.ok(Trigger::Preview).await;
        if partial {
            drive.poison("stuck.txt");
            a.write("stuck.txt", "refused");
        }
        std::fs::remove_file(b.root.join("gone.txt")).unwrap();
        b.devices.sync_pair(&b.pair(), Trigger::Manual).await;
        let (engine, store) = (a.engine.clone(), a.store.clone());
        *a.env.when_devices_sync.lock().unwrap() = Some(Box::new(move || match why {
            "stop" => engine.cancel("p"),
            _ => store.lock().set_paused("p", true, None).unwrap(),
        }));
        let lists = drive.calls("List");
        a.run(Trigger::Manual).await;
        assert!(a.env.when_devices_sync.lock().unwrap().is_none(), "{why}");
        // A stop ends the devices part too. Only written down, as here, a pause is for the next run.
        assert_eq!(
            why == "stop",
            a.files().contains_key("gone.txt"),
            "{why} {partial}"
        );
        assert_eq!(1, drive.calls("List") - lists, "{why} {partial}");
        assert!(on_drive(&drive).contains_key("gone.txt"), "{why} {partial}");
        a.run(Trigger::Manual).await;
        assert!(
            !on_drive(&drive).contains_key("gone.txt"),
            "the next one the person starts sends it"
        );
    }
}

// ---- many deletions at once (docs/DEVICE_SYNC.md §4.1) ----

impl Node {
    fn fill(&self, n: usize) {
        for i in 0..n {
            self.write(&format!("f{i}.txt"), &format!("text of {i}"));
        }
    }
    fn remove(&self, n: usize) {
        for i in 0..n {
            std::fs::remove_file(self.root.join(format!("f{i}.txt"))).unwrap();
        }
    }
    fn approve(&self) {
        self.engine.approve_once("p").unwrap();
    }
    async fn stops(&self) -> wasl_core::PlanSummary {
        let r = self.run(Trigger::Schedule).await;
        assert_eq!(RunStatus::Blocked, r.status, "{r:?}");
        let s = r.summary.expect("a summary");
        let reason = s.blocked_reason.as_deref().unwrap();
        assert!(
            r.message.as_deref().unwrap().starts_with(reason),
            "{:?}",
            r.message
        );
        let p = self.pair();
        assert!(p.status.pending_approval);
        let (reason, json, _) = self
            .store
            .lock()
            .blocked_plan("p")
            .unwrap()
            .expect("a stored stop");
        assert_eq!(Some(&reason), s.blocked_reason.as_ref());
        assert!(json.contains("plan.held_"), "{json}");
        s
    }
    fn asks_nothing(&self) {
        assert!(!self.pair().status.pending_approval);
        assert!(self.store.lock().blocked_plan("p").unwrap().is_none());
    }
    async fn restore(&self) -> u32 {
        let devices = Some(self.devices.as_ref());
        self.pairs
            .restore_deletions(&self.engine, devices, "p", None)
            .await
            .unwrap()
    }
    async fn review(&self) -> wasl_engine::DeletionReview {
        let devices = Some(self.devices.as_ref());
        self.pairs
            .deletion_review(&self.engine, devices, "p")
            .await
            .unwrap()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_with_devices_only_stops_shows_and_goes_on_like_one_with_drive() {
    let (a, b, _) = two().await;
    a.fill(100);
    settle(&a, &b).await;
    b.remove(100);
    let s = b.stops().await;
    assert_eq!(
        (Some(wasl_core::BlockSide::Devices), 100),
        (s.blocked_side, s.blocked_count)
    );
    assert_eq!(Some(RunStatus::Blocked), b.pair().status.last_status);
    let runs = b.store.lock().runs(Some("p"), 1).unwrap();
    assert_eq!(RunStatus::Blocked, runs[0].status, "in the history");
    a.ok(Trigger::Schedule).await;
    assert_eq!(100, a.files().len());
    let p = b.pairs.preview(&b.engine, Some(&b.devices), "p").await.unwrap();
    assert!(p.plan.blocked);
    let review = b.review().await;
    assert_eq!(
        (100, 0, 0),
        (
            review.files_on_other_devices,
            review.files_on_device,
            review.files_on_drive
        )
    );
    assert_eq!(100, review.items.len());

    assert_eq!(100, b.restore().await);
    b.asks_nothing();
    assert_eq!(a.files(), b.files());

    b.remove(100);
    b.stops().await;
    b.approve();
    b.ok(Trigger::Manual).await;
    b.asks_nothing();
    assert!(!b.pair().status.approve_once, "used up");
    a.ok(Trigger::Schedule).await;
    assert!(a.files().is_empty());
    // The next ones are asked about again.
    a.fill(100);
    settle(&a, &b).await;
    b.remove(100);
    b.stops().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_where_deletions_arrive_is_answered_there() {
    let (a, b, _) = two().await;
    a.fill(204);
    settle(&a, &b).await;
    b.change(|p| p.mass_delete_guard = false);
    b.remove(170);
    b.ok(Trigger::Manual).await;
    let s = a.stops().await;
    assert_eq!(
        (Some(wasl_core::BlockSide::Device), 170),
        (s.blocked_side, s.blocked_count)
    );
    let review = a.review().await;
    assert_eq!((0, 170), (review.files_on_other_devices, review.files_on_device));
    assert_eq!(204, a.files().len());
    assert_eq!(170, a.restore().await);
    a.asks_nothing();
    b.ok(Trigger::Manual).await;
    assert_eq!((204, 204), (a.files().len(), b.files().len()));
    b.remove(170);
    b.ok(Trigger::Manual).await;
    a.stops().await;
    a.approve();
    a.ok(Trigger::Manual).await;
    a.asks_nothing();
    assert_eq!(34, a.files().len());
}

#[tokio::test(flavor = "multi_thread")]
async fn with_drive_and_devices_one_answer_is_for_both() {
    let (a, b, drive) = two().await;
    a.fill(100);
    settle(&a, &b).await;
    for n in [&a, &b] {
        n.add_drive(&drive).await.unwrap();
        n.ok(Trigger::Preview).await;
    }
    settle(&a, &b).await;
    assert_eq!(100, on_drive(&drive).len());
    b.remove(100);
    let s = b.stops().await;
    assert_eq!(
        Some(wasl_core::BlockSide::Drive),
        s.blocked_side,
        "Drive's own words"
    );
    a.ok(Trigger::Schedule).await;
    assert_eq!((100, 100), (a.files().len(), on_drive(&drive).len()));
    assert_eq!(100, b.restore().await);
    b.ok(Trigger::Schedule).await;
    b.asks_nothing();
    assert_eq!(100, b.files().len());

    b.remove(100);
    b.stops().await;
    b.approve();
    b.ok(Trigger::Manual).await;
    assert!(on_drive(&drive).is_empty());
    b.ok(Trigger::Schedule).await;
    b.asks_nothing();
    a.ok(Trigger::Schedule).await;
    a.asks_nothing();
    assert!(a.files().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn drive_asks_only_about_deletions_nobody_agreed_to() {
    for guard_there in [true, false] {
        let (a, b, drive) = two().await;
        a.fill(100);
        settle(&a, &b).await;
        a.add_drive(&drive).await.unwrap();
        a.ok(Trigger::Preview).await;
        settle(&a, &b).await;
        assert_eq!(100, on_drive(&drive).len());
        b.change(|p| p.mass_delete_guard = guard_there);
        b.remove(100);
        if guard_there {
            b.stops().await;
            b.approve();
            b.ok(Trigger::Manual).await;
        } else {
            b.ok(Trigger::Manual).await;
            let s = a.stops().await;
            assert_eq!(Some(wasl_core::BlockSide::Device), s.blocked_side);
            assert_eq!((100, 100), (a.files().len(), on_drive(&drive).len()));
            a.stops().await;
            a.approve();
        }
        a.ok(Trigger::Manual).await;
        a.ok(Trigger::Schedule).await;
        a.asks_nothing();
        assert!(a.files().is_empty());
        assert!(on_drive(&drive).is_empty(), "{guard_there}");
    }
}

/// Many small deletions add up on Drive too: only the marked ones are left out of its count.
#[tokio::test(flavor = "multi_thread")]
async fn small_deletions_from_a_device_still_add_up_for_drive() {
    let (a, b, drive) = two().await;
    a.fill(400);
    settle(&a, &b).await;
    a.add_drive(&drive).await.unwrap();
    a.ok(Trigger::Preview).await;
    settle(&a, &b).await;
    *a.env.signed_out.lock().unwrap() = true;
    for i in 0..30 {
        std::fs::remove_file(b.root.join(format!("f{i}.txt"))).unwrap();
        if i % 15 == 14 {
            b.ok(Trigger::Manual).await;
            a.run(Trigger::Manual).await;
        }
    }
    assert_eq!(370, a.files().len());
    *a.env.signed_out.lock().unwrap() = false;
    let s = a.stops().await;
    assert_eq!(
        (Some(wasl_core::BlockSide::Drive), 30),
        (s.blocked_side, s.blocked_count)
    );
    assert_eq!(400, on_drive(&drive).len());
}

/// A question about a device that is gone, or that the person doesn't want asked, ends by itself.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_nobody_needs_any_more_ends() {
    for why in ["removed", "unshared", "guard off"] {
        let (a, b, _) = two().await;
        a.fill(100);
        settle(&a, &b).await;
        b.change(|p| p.mass_delete_guard = false);
        b.remove(80);
        b.ok(Trigger::Manual).await;
        a.stops().await;
        match why {
            "removed" => {
                a.devices.remove_member(b.devices.id()).unwrap();
            }
            "unshared" => a.store.lock().remove_share_id("p").unwrap(),
            _ => a.change(|p| p.mass_delete_guard = false),
        }
        let r = a.run(Trigger::Manual).await;
        assert_ne!(RunStatus::Blocked, r.status, "{why}: {r:?}");
        a.asks_nothing();
        assert_eq!(
            if why == "guard off" { 20 } else { 100 },
            a.files().len(),
            "{why}"
        );
    }
}

/// What is gone from here can be looked at with no other device near.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_about_this_device_can_be_looked_at_alone() {
    let (a, b, _) = two().await;
    a.fill(100);
    settle(&a, &b).await;
    a.devices.close();
    b.remove(100);
    b.stops().await;
    let review = b.review().await;
    assert_eq!(
        (100, 100),
        (review.files_on_other_devices, review.items.len() as u32)
    );
    assert!(review.bytes > 0);
}

/// With Drive, the answer to its question is none to a device's, which is asked next, and the other
/// way round.
#[tokio::test(flavor = "multi_thread")]
async fn one_answer_is_for_the_question_that_was_shown() {
    let (a, b, drive) = two().await;
    a.fill(204);
    settle(&a, &b).await;
    a.add_drive(&drive).await.unwrap();
    a.ok(Trigger::Preview).await;
    settle(&a, &b).await;
    let remove = |from: usize, to: usize| {
        for i in from..to {
            std::fs::remove_file(a.root.join(format!("f{i}.txt"))).unwrap();
        }
    };
    remove(100, 150);
    let s = a.stops().await;
    assert_eq!(
        (Some(wasl_core::BlockSide::Drive), 50),
        (s.blocked_side, s.blocked_count)
    );
    b.change(|p| p.mass_delete_guard = false);
    b.remove(60);
    b.ok(Trigger::Manual).await;
    a.approve();
    a.run(Trigger::Manual).await;
    assert_eq!((154, 154), (a.files().len(), on_drive(&drive).len()));
    let s = a.stops().await;
    assert_eq!(
        (Some(wasl_core::BlockSide::Device), 60),
        (s.blocked_side, s.blocked_count)
    );
    // Drive's next question is not answered with the device's.
    remove(150, 200);
    a.approve();
    a.run(Trigger::Manual).await;
    assert_eq!(44, a.files().len());
    let s = a.stops().await;
    assert_eq!(
        (Some(wasl_core::BlockSide::Drive), 50),
        (s.blocked_side, s.blocked_count)
    );
    assert_eq!(154, on_drive(&drive).len());
    a.approve();
    a.ok(Trigger::Manual).await;
    a.asks_nothing();
    assert_eq!(44, on_drive(&drive).len());
}

/// An answer for a run the devices had no part in is none for what goes missing later.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_ends_with_the_run_it_was_for() {
    let (a, b, drive) = two().await;
    a.fill(100);
    settle(&a, &b).await;
    a.add_drive(&drive).await.unwrap();
    a.ok(Trigger::Preview).await;
    settle(&a, &b).await;
    a.approve();
    a.pairs.run(&a.engine, None, "p", Trigger::Manual).await;
    a.change(|p| p.propagate_deletions = false);
    a.remove(100);
    a.run(Trigger::Manual).await;
    b.run(Trigger::Manual).await;
    assert_eq!(100, b.files().len());
}

/// A deletion that arrives late does not undo a restore after Drive's stop.
#[tokio::test(flavor = "multi_thread")]
async fn what_was_restored_with_drive_is_newer_than_a_late_deletion() {
    let (a, b, drive) = two().await;
    a.fill(100);
    settle(&a, &b).await;
    a.add_drive(&drive).await.unwrap();
    a.ok(Trigger::Preview).await;
    settle(&a, &b).await;
    b.remove(100);
    b.stops().await;
    b.approve();
    a.remove(100);
    a.stops().await;
    let near = Some(a.devices.as_ref());
    a.pairs
        .restore_deletions(&a.engine, near, "p", None)
        .await
        .unwrap();
    b.ok(Trigger::Manual).await;
    a.run(Trigger::Manual).await;
    settle(&a, &b).await;
    assert_eq!((100, 100), (a.files().len(), on_drive(&drive).len()));
    assert_eq!(100, b.files().len());
}

/// A mark is for one deletion: files somebody puts back on Drive are asked about again.
#[tokio::test(flavor = "multi_thread")]
async fn an_agreed_deletion_is_not_agreed_to_twice_on_drive() {
    let (a, b, drive) = two().await;
    a.fill(100);
    settle(&a, &b).await;
    a.add_drive(&drive).await.unwrap();
    a.change(|p| p.method = SyncMode::UploadMirror);
    a.ok(Trigger::Preview).await;
    a.ok(Trigger::Manual).await;
    a.remove(80);
    a.stops().await;
    a.approve();
    a.ok(Trigger::Manual).await;
    a.ok(Trigger::Manual).await;
    assert_eq!(20, on_drive(&drive).len());
    for i in 0..80 {
        drive.put_file(&format!("Photos/f{i}.txt"), format!("text of {i}").as_bytes());
    }
    let s = a.stops().await;
    assert_eq!(
        (Some(wasl_core::BlockSide::Drive), 80),
        (s.blocked_side, s.blocked_count)
    );
    assert_eq!(100, on_drive(&drive).len());
}

/// What another device deleted can be looked at and answered while it is away.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_about_a_device_that_is_away_can_be_looked_at_and_answered() {
    for back in [false, true] {
        let (a, b, _) = two().await;
        a.fill(100);
        settle(&a, &b).await;
        b.change(|p| p.mass_delete_guard = false);
        b.remove(80);
        b.ok(Trigger::Manual).await;
        a.stops().await;
        b.devices.close();
        let review = a.review().await;
        assert_eq!((80, 80), (review.files_on_device, review.items.len()));
        assert!(review.items.iter().any(|i| i.key == "f7.txt"));
        assert!(review.bytes > 0);
        if back {
            assert_eq!(0, a.restore().await);
        } else {
            a.approve();
            a.run(Trigger::Manual).await;
        }
        a.asks_nothing();
        assert_eq!(100, a.files().len(), "nothing goes before the device is back");
    }
}

impl Node {
    fn stop_id(&self) -> String {
        self.store
            .lock()
            .shown_id("p")
            .unwrap()
            .expect("a stop has an id")
    }
    fn remove_from(&self, from: usize, to: usize) {
        for i in from..to {
            std::fs::remove_file(self.root.join(format!("f{i}.txt"))).unwrap();
        }
    }
}

/// An answer names the stop the person saw. If it is another one by now, nothing is done.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_to_a_stop_that_changed_is_refused() {
    for with_drive in [false, true] {
        let (a, b, drive) = two().await;
        a.fill(204);
        settle(&a, &b).await;
        if with_drive {
            a.add_drive(&drive).await.unwrap();
            a.ok(Trigger::Preview).await;
            settle(&a, &b).await;
        }
        a.remove(30);
        a.stops().await;
        let seen = a.stop_id();
        assert_eq!(Some(&seen), a.review().await.stop_id.as_ref());
        a.stops().await;
        assert_eq!(seen, a.stop_id(), "the same files are the same stop");
        a.remove_from(30, 60);
        a.stops().await;
        let changed = |e: wasl_engine::EngineError| matches!(e, wasl_engine::EngineError::Said { key, .. } if key == "refused.stop_changed");
        assert!(changed(a.engine.approve_stop("p", Some(&seen)).unwrap_err()));
        let devices = Some(a.devices.as_ref());
        let back = a.pairs.restore_deletions(&a.engine, devices, "p", Some(&seen));
        assert!(changed(back.await.unwrap_err()));
        a.stops().await;
        assert_eq!((144, 204), (a.files().len(), b.files().len()));
        let now = a.review().await;
        assert_eq!(60, now.items.len());
        a.engine.approve_stop("p", now.stop_id.as_deref()).unwrap();
        a.ok(Trigger::Manual).await;
        a.asks_nothing();
        b.ok(Trigger::Manual).await;
        assert_eq!(144, b.files().len(), "{with_drive}");
    }
}

/// Drive's yes is for the files it asked about: more that went missing before the run is a new question.
#[tokio::test(flavor = "multi_thread")]
async fn a_yes_for_drive_covers_only_what_was_shown() {
    let (a, b, drive) = two().await;
    a.fill(204);
    settle(&a, &b).await;
    a.add_drive(&drive).await.unwrap();
    a.ok(Trigger::Preview).await;
    settle(&a, &b).await;
    // Nothing is asked: there is nothing to say yes to.
    a.approve();
    assert!(!a.pair().status.approve_once);
    a.remove(30);
    a.stops().await;
    a.approve();
    a.remove_from(30, 90);
    let s = a.stops().await;
    assert_eq!(90, s.blocked_count);
    a.stops().await;
    assert_eq!(204, on_drive(&drive).len());
    b.run(Trigger::Manual).await;
    assert_eq!(204, b.files().len());
    a.approve();
    a.ok(Trigger::Manual).await;
    a.asks_nothing();
    assert_eq!(114, on_drive(&drive).len());
}

/// A yes for Drive is one for the devices too, and both go the same way when its run is dropped: taken back
/// with a stop, whichever comes first, and standing without one. Never is a file deleted anywhere while the
/// question about it is there.
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_run_keeps_the_yes_or_takes_it_back_on_both_sides() {
    for (stop, more) in [
        ("before", false),
        ("after", false),
        ("all before", false),
        ("all after", false),
        ("none", false),
        ("none", true),
    ] {
        let what = format!("stop: {stop}, more: {more}");
        let (a, b, drive) = two().await;
        a.fill(100);
        settle(&a, &b).await;
        a.add_drive(&drive).await.unwrap();
        a.ok(Trigger::Preview).await;
        settle(&a, &b).await;
        a.remove(60);
        a.stops().await;
        a.approve();
        drive.slow_trash(std::time::Duration::from_millis(20));
        {
            let mut run = Box::pin(a.run(Trigger::Manual));
            let some = async {
                while on_drive(&drive).len() > 90 {
                    tokio::task::yield_now().await;
                }
            };
            tokio::select! {
                biased;
                () = some => {}
                r = &mut run => panic!("{what}: it ended first: {r:?}"),
            }
            match stop {
                "before" => a.engine.cancel("p"),
                "all before" => a.engine.cancel_all(),
                _ => {}
            }
        }
        match stop {
            "after" => a.engine.cancel("p"),
            "all after" => a.engine.cancel_all(),
            _ => {}
        }
        let left = on_drive(&drive).len();
        assert!(left > 40, "{what}: dropped before the last one: {left}");
        assert_eq!(stop != "none", a.pair().status.pending_approval, "{what}");
        if more {
            a.remove_from(60, 61);
        }
        if stop == "none" && !more {
            a.ok(Trigger::Schedule).await;
            a.asks_nothing();
            b.ok(Trigger::Schedule).await;
            assert_eq!((40, 40), (on_drive(&drive).len(), b.files().len()), "{what}");
            continue;
        }
        for _ in 0..2 {
            let asked = a.stops().await.blocked_count as usize;
            assert_eq!(left - 40 + usize::from(more), asked, "{what}");
            b.run(Trigger::Schedule).await;
            assert_eq!(left, on_drive(&drive).len(), "{what}");
            // With no stop, what Drive has done already the devices may do too.
            let there = b.files().len();
            assert!(if more { there >= left } else { there == 100 }, "{what}: {there}");
        }
        a.approve();
        if stop != "none" {
            // What Drive had done was not in its question. The other devices still have those.
            let asked = a.stops().await;
            assert_eq!(Some(wasl_core::BlockSide::Devices), asked.blocked_side, "{what}");
            assert_eq!(100 - left, asked.blocked_count as usize, "{what}");
            b.run(Trigger::Schedule).await;
            assert_eq!((40, 40 + 100 - left), (on_drive(&drive).len(), b.files().len()));
            a.approve();
        }
        a.ok(Trigger::Manual).await;
        a.asks_nothing();
        b.ok(Trigger::Manual).await;
        let rest = 40 - usize::from(more);
        assert_eq!((rest, rest), (on_drive(&drive).len(), b.files().len()), "{what}");
    }
}

/// The same once Drive's part is through and the devices have theirs.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_dropped_in_the_devices_part_keeps_the_yes_or_takes_it_back() {
    for stop in ["before", "after", "none"] {
        let (a, b, drive) = two().await;
        a.fill(100);
        settle(&a, &b).await;
        a.add_drive(&drive).await.unwrap();
        a.ok(Trigger::Preview).await;
        settle(&a, &b).await;
        a.remove(60);
        a.stops().await;
        a.approve();
        let mut run = Box::pin(a.run(Trigger::Manual));
        let devices_turn = async {
            while on_drive(&drive).len() > 40 || a.engine.is_running("p") {
                tokio::task::yield_now().await;
            }
        };
        tokio::select! {
            biased;
            () = devices_turn => {}
            r = &mut run => panic!("{stop}: it ended first: {r:?}"),
        }
        if stop == "before" {
            a.engine.cancel("p");
        }
        drop(run);
        if stop == "after" {
            a.engine.cancel("p");
        }
        let r = a.run(Trigger::Schedule).await;
        b.run(Trigger::Schedule).await;
        let (status, there) = match stop {
            "none" => (RunStatus::Success, 40),
            _ => (RunStatus::Blocked, 100),
        };
        assert_eq!((status, there), (r.status, b.files().len()), "{stop}: {r:?}");
    }
}

/// Files held for the person stay held on Drive too, however few are left of them.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_from_drive_does_not_turn_into_a_yes() {
    let (a, b, drive) = two().await;
    a.fill(204);
    settle(&a, &b).await;
    a.add_drive(&drive).await.unwrap();
    a.ok(Trigger::Preview).await;
    settle(&a, &b).await;
    a.remove(40);
    a.stops().await;
    for i in 3..40 {
        a.write(&format!("f{i}.txt"), &format!("text of {i}"));
    }
    assert_eq!(3, a.stops().await.blocked_count);
    assert_eq!(3, a.stops().await.blocked_count);
    assert_eq!(204, on_drive(&drive).len());
    b.run(Trigger::Manual).await;
    assert_eq!(204, b.files().len());
    for i in 0..3 {
        a.write(&format!("f{i}.txt"), &format!("text of {i}"));
    }
    a.ok(Trigger::Manual).await;
    a.asks_nothing();
}

/// A restore that brings back only some of the files is not undone by the next run.
#[tokio::test(flavor = "multi_thread")]
async fn a_restore_that_ends_early_is_not_undone() {
    let (a, b, drive) = two().await;
    a.fill(204);
    settle(&a, &b).await;
    a.add_drive(&drive).await.unwrap();
    a.ok(Trigger::Preview).await;
    settle(&a, &b).await;
    a.remove(30);
    a.stops().await;
    drive.fail_next(
        wasl_engine::Op::Download,
        DriveError::Http {
            code: 400,
            reason: None,
            message: "once".into(),
        },
    );
    let devices = Some(a.devices.as_ref());
    let _ = a.pairs.restore_deletions(&a.engine, devices, "p", None).await;
    let back = a.files().len();
    assert!(back < 204, "{back}");
    a.run(Trigger::Schedule).await;
    a.run(Trigger::Schedule).await;
    b.run(Trigger::Manual).await;
    assert_eq!((204, 204), (on_drive(&drive).len(), b.files().len()));
}

/// What waits between the devices waits on Drive too, and is not deleted there as a few files.
#[tokio::test(flavor = "multi_thread")]
async fn what_the_devices_hold_is_held_on_drive() {
    let (a, b, drive) = two().await;
    a.fill(100);
    settle(&a, &b).await;
    a.add_drive(&drive).await.unwrap();
    a.ok(Trigger::Preview).await;
    settle(&a, &b).await;
    *a.env.signed_out.lock().unwrap() = true;
    a.remove(10);
    a.run(Trigger::Manual).await;
    assert!(a.pair().status.pending_approval, "the devices part asks");
    for i in 3..10 {
        a.write(&format!("f{i}.txt"), &format!("text of {i}"));
    }
    *a.env.signed_out.lock().unwrap() = false;
    assert_eq!(3, a.stops().await.blocked_count);
    b.run(Trigger::Manual).await;
    assert_eq!((100, 100), (on_drive(&drive).len(), b.files().len()));
    a.approve();
    a.ok(Trigger::Manual).await;
    a.asks_nothing();
    b.ok(Trigger::Manual).await;
    assert_eq!((97, 97), (on_drive(&drive).len(), b.files().len()));
}

/// `a` has `n` files, and so have `b` and Drive.
async fn with_drive(n: usize) -> (Node, Node, Arc<MemoryRemote>) {
    let (a, b, drive) = two().await;
    a.fill(n);
    settle(&a, &b).await;
    a.add_drive(&drive).await.unwrap();
    a.ok(Trigger::Preview).await;
    settle(&a, &b).await;
    assert_eq!(n, on_drive(&drive).len());
    (a, b, drive)
}

/// A yes that no run could use ends when the person wants the files back instead.
#[tokio::test(flavor = "multi_thread")]
async fn a_restore_takes_an_unused_yes_back() {
    let (a, b, drive) = with_drive(204).await;
    a.remove(30);
    a.stops().await;
    a.approve();
    assert!(a.pair().status.approve_once);
    let devices = Some(a.devices.as_ref());
    let back = a.pairs.restore_deletions(&a.engine, devices, "p", None).await;
    assert_eq!(30, back.unwrap());
    a.remove(100);
    assert_eq!(100, a.stops().await.blocked_count);
    b.run(Trigger::Manual).await;
    assert_eq!((204, 204), (on_drive(&drive).len(), b.files().len()));
    // A flag left over from anything else is a yes to nothing.
    a.restore().await;
    a.store.lock().set_approve_once("p").unwrap();
    a.remove(100);
    assert_eq!(100, a.stops().await.blocked_count);
    assert_eq!(204, on_drive(&drive).len());
}

/// Files the person wants back wait for them on Drive too, until they are here.
#[tokio::test(flavor = "multi_thread")]
async fn files_wanted_back_are_not_deleted_on_drive_meanwhile() {
    let (a, b, drive) = with_drive(100).await;
    *a.env.signed_out.lock().unwrap() = true;
    a.remove(10);
    a.run(Trigger::Manual).await;
    for i in 3..10 {
        a.write(&format!("f{i}.txt"), &format!("text of {i}"));
    }
    a.run(Trigger::Manual).await;
    b.devices.close();
    a.restore().await;
    a.run(Trigger::Manual).await;
    *a.env.signed_out.lock().unwrap() = false;
    assert_eq!(3, a.stops().await.blocked_count);
    assert_eq!(100, on_drive(&drive).len());
    assert_eq!(3, a.restore().await);
    a.run(Trigger::Manual).await;
    assert_eq!((100, 100), (a.files().len(), on_drive(&drive).len()));
}

/// A question of the devices' part ends when the files are back, also while that part doesn't run.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_about_files_that_are_back_does_not_come_again() {
    let (a, _b, drive) = with_drive(204).await;
    a.remove(30);
    a.stops().await;
    a.fill(30);
    let alone = a.pairs.run(&a.engine, None, "p", Trigger::Manual).await;
    assert_eq!(RunStatus::Success, alone.outcome.status);
    a.remove(1);
    let alone = a.pairs.run(&a.engine, None, "p", Trigger::Manual).await;
    assert_eq!(RunStatus::Success, alone.outcome.status, "{:?}", alone.outcome);
    assert_eq!(203, on_drive(&drive).len());
}

/// A start from the preview is a yes to the deletions the preview showed.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_from_the_preview_covers_what_it_showed() {
    let (a, _b, drive) = with_drive(204).await;
    let preview = || a.pairs.preview(&a.engine, Some(&a.devices), "p");
    a.remove(30);
    assert!(preview().await.unwrap().plan.blocked);
    a.remove_from(30, 60);
    let r = a.run(Trigger::Preview).await;
    assert_eq!(RunStatus::Blocked, r.status, "thirty more than it showed");
    assert_eq!(204, on_drive(&drive).len());
    a.restore().await;
    a.ok(Trigger::Manual).await;
    a.remove(30);
    preview().await.unwrap();
    a.ok(Trigger::Preview).await;
    assert_eq!(174, on_drive(&drive).len());
}

/// Wanting the files back is the last word, also when they can't come now.
#[tokio::test(flavor = "multi_thread")]
async fn a_restore_that_fails_leaves_no_yes_behind() {
    let (a, b, drive) = with_drive(204).await;
    a.remove(30);
    a.stops().await;
    a.approve();
    *a.env.signed_out.lock().unwrap() = true;
    let devices = Some(a.devices.as_ref());
    let back = a.pairs.restore_deletions(&a.engine, devices, "p", None).await;
    assert!(back.is_err());
    *a.env.signed_out.lock().unwrap() = false;
    assert_eq!(30, a.stops().await.blocked_count);
    b.run(Trigger::Manual).await;
    assert_eq!((204, 204), (on_drive(&drive).len(), b.files().len()));
    // Nor does one run beside it.
    let locks = a.engine.pair_locks().clone();
    let held = locks
        .acquire_within("p", std::time::Duration::from_secs(5))
        .await
        .unwrap();
    let waits = std::time::Duration::from_millis(300);
    let restore = a.pairs.restore_deletions(&a.engine, devices, "p", None);
    let mut restore = std::pin::pin!(restore);
    assert!(tokio::time::timeout(waits, &mut restore).await.is_err());
    assert_eq!(174, a.files().len());
    drop(held);
    assert_eq!(30, restore.await.unwrap());
}

/// The first sync of a mirror asks about what its preview didn't show, and one yes is enough.
#[tokio::test(flavor = "multi_thread")]
async fn a_yes_after_a_start_from_an_old_preview_is_enough() {
    let (a, _b, drive) = two().await;
    a.write("mine.txt", "mine");
    for i in 0..40 {
        drive.put_file(&format!("Photos/old{i}.txt"), b"old");
    }
    a.add_drive(&drive).await.unwrap();
    a.change(|p| p.method = SyncMode::UploadMirror);
    a.engine.preview("p").await.unwrap();
    drive.put_file("Photos/one more.txt", b"new");
    let r = a.run(Trigger::Preview).await;
    assert_eq!(RunStatus::Blocked, r.status, "{r:?}");
    assert_eq!(41, on_drive(&drive).len());
    a.approve();
    let r = a.run(Trigger::Manual).await;
    assert_eq!(RunStatus::Success, r.status, "{r:?}");
    a.asks_nothing();
    assert_eq!(1, on_drive(&drive).len());
}

/// 60 of 100 files are gone from here and Drive's question about them has its yes, but the run for it ended
/// early: dropped, or signed out on the way.
async fn a_yes_cut_off(drops: bool) -> (Node, Node, Arc<MemoryRemote>) {
    let (a, b, drive) = two().await;
    a.fill(100);
    settle(&a, &b).await;
    a.add_drive(&drive).await.unwrap();
    a.ok(Trigger::Preview).await;
    settle(&a, &b).await;
    a.remove(60);
    a.stops().await;
    a.approve();
    drive.slow_trash(std::time::Duration::from_millis(20));
    let mut run = Box::pin(a.run(Trigger::Manual));
    let some = async {
        while on_drive(&drive).len() > 90 {
            tokio::task::yield_now().await;
        }
    };
    tokio::select! {
        biased;
        () = some => {}
        r = &mut run => panic!("it ended first: {r:?}"),
    }
    if drops {
        drop(run);
    } else {
        drive.fail_next(
            wasl_engine::Op::Trash,
            DriveError::Auth {
                message: "signed out".into(),
                user_action_required: true,
            },
        );
        let r = run.await;
        assert_ne!(RunStatus::Success, r.status);
    }
    assert!(on_drive(&drive).len() > 60);
    (a, b, drive)
}

fn no_network(drive: &MemoryRemote) {
    drive.fail_next(wasl_engine::Op::List, DriveError::Network("no network".into()));
}

/// Drive is out of reach when the next run comes, and the devices are not: they leave the files that still
/// wait for Drive alone, so a stop takes back the yes for all of them, and nothing deletes one unasked.
#[tokio::test(flavor = "multi_thread")]
async fn the_devices_use_no_yes_that_still_waits_for_drive() {
    for (stop, devices) in [
        ("stop", true),
        ("all", true),
        ("none", true),
        ("stop", false),
        ("none", false),
    ] {
        let what = format!("{stop}, devices: {devices}");
        let (a, b, drive) = a_yes_cut_off(true).await;
        let left = on_drive(&drive).len();
        for _ in 0..2 {
            no_network(&drive);
            let part = devices.then_some(&*a.devices);
            let r = a.pairs.run(&a.engine, part, "p", Trigger::Schedule).await;
            assert_eq!(Some(RunStatus::Failed), r.drive.map(|d| d.status), "{what}");
            b.run(Trigger::Schedule).await;
            assert!(b.files().len() >= left, "{what}");
        }
        match stop {
            "stop" => a.engine.cancel("p"),
            "all" => a.engine.cancel_all(),
            _ => {
                let about = a
                    .store
                    .lock()
                    .asked_about("p", &wasl_store::StopAt::Here)
                    .unwrap();
                assert!(
                    about.len() <= 100 - left,
                    "{what}: asked about what Drive goes on with"
                );
                a.run(Trigger::Schedule).await;
                assert_eq!(40, on_drive(&drive).len(), "{what}");
                continue;
            }
        }
        assert!(a.pair().status.pending_approval, "{what}");
        for _ in 0..3 {
            assert_eq!(left - 40, a.stops().await.blocked_count as usize, "{what}");
            b.run(Trigger::Schedule).await;
            assert_eq!(left, on_drive(&drive).len(), "{what}");
            assert!(b.files().len() >= left, "{what}");
        }
        a.approve();
        a.run(Trigger::Manual).await;
        assert_eq!(40, on_drive(&drive).len(), "{what}");
    }
}

/// wasl#213: a yes waits for Drive, and the folder then syncs with devices only. Nothing would come of that
/// yes any more, so the first run asks about the files.
#[tokio::test(flavor = "multi_thread")]
async fn a_yes_that_waits_for_drive_ends_when_the_folder_leaves_drive() {
    let (a, b, drive) = a_yes_cut_off(true).await;
    let left = on_drive(&drive).len();
    let mut pair = a.pair();
    pair.route = Route::Devices;
    a.pairs.update(&a.engine, pair).await.unwrap();
    let r = a.run(Trigger::Schedule).await;
    assert_eq!(RunStatus::Blocked, r.status, "{r:?}");
    assert_eq!(left - 40, r.summary.unwrap().blocked_count as usize);
    assert!(a.pair().status.pending_approval);
    b.run(Trigger::Schedule).await;
    assert!(b.files().len() >= left, "nothing goes there unasked");
    a.approve();
    a.ok(Trigger::Manual).await;
    b.run(Trigger::Schedule).await;
    assert_eq!(40, b.files().len());
}

/// The same with a yes no run has begun with yet, for both ways to change how the folder syncs.
#[tokio::test(flavor = "multi_thread")]
async fn a_yes_no_run_has_used_ends_when_the_folder_syncs_another_way() {
    for leaves_drive in [false, true] {
        let (a, b, drive) = two().await;
        a.fill(100);
        settle(&a, &b).await;
        a.add_drive(&drive).await.unwrap();
        a.ok(Trigger::Preview).await;
        settle(&a, &b).await;
        a.remove(60);
        a.stops().await;
        a.approve();
        assert!(a.pair().status.approve_once);
        let mut pair = a.pair();
        if leaves_drive {
            pair.route = Route::Devices;
        } else {
            pair.method = SyncMode::UploadMirror;
        }
        a.pairs.update(&a.engine, pair).await.unwrap();
        let r = a.run(Trigger::Schedule).await;
        assert_eq!(RunStatus::Blocked, r.status, "leaves: {leaves_drive}, {r:?}");
        assert_eq!(60, r.summary.unwrap().blocked_count, "leaves: {leaves_drive}");
        assert!(a.pair().status.pending_approval, "leaves: {leaves_drive}");
        b.run(Trigger::Schedule).await;
        assert_eq!(100, b.files().len(), "leaves: {leaves_drive}");
        assert_eq!(100, on_drive(&drive).len(), "leaves: {leaves_drive}");
        a.approve();
        a.ok(Trigger::Manual).await;
        b.run(Trigger::Schedule).await;
        assert_eq!(40, b.files().len(), "leaves: {leaves_drive}");
    }
}

/// Files are gone from Drive, which asks about them, and the folder then leaves Drive, with or without a
/// yes: they are all here and on the other device, so there is nothing left to ask, and they stay.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_about_files_gone_from_drive_ends_when_the_folder_leaves_drive() {
    for says_yes in [false, true] {
        let (a, b, drive) = two().await;
        a.fill(100);
        settle(&a, &b).await;
        a.add_drive(&drive).await.unwrap();
        a.ok(Trigger::Preview).await;
        settle(&a, &b).await;
        for i in 0..60 {
            assert!(drive.trash_path(&format!("Photos/f{i}.txt")));
        }
        a.stops().await;
        if says_yes {
            a.approve();
        }
        let mut pair = a.pair();
        pair.route = Route::Devices;
        a.pairs.update(&a.engine, pair).await.unwrap();
        for _ in 0..2 {
            a.ok(Trigger::Schedule).await;
            b.run(Trigger::Schedule).await;
            a.asks_nothing();
            assert_eq!((100, 100), (a.files().len(), b.files().len()), "yes: {says_yes}");
        }
    }
}

/// A new name or schedule is not another way to sync: the yes stays, cut off half way or not used yet.
#[tokio::test(flavor = "multi_thread")]
async fn a_yes_stays_when_only_the_name_or_the_schedule_changes() {
    for cut_off in [true, false] {
        let (a, _b, drive) = if cut_off {
            a_yes_cut_off(true).await
        } else {
            let (a, b, drive) = two().await;
            a.fill(100);
            settle(&a, &b).await;
            a.add_drive(&drive).await.unwrap();
            a.ok(Trigger::Preview).await;
            settle(&a, &b).await;
            a.remove(60);
            a.stops().await;
            a.approve();
            (a, b, drive)
        };
        let mut pair = a.pair();
        pair.name = "Another name".into();
        pair.interval_minutes = 77;
        a.pairs.update(&a.engine, pair).await.unwrap();
        a.ok(Trigger::Manual).await;
        assert_eq!(40, on_drive(&drive).len(), "cut off: {cut_off}");
    }
}

/// A folder taken over from Syncthing moves to an ordinary one, whose hidden files stay out. The hidden files
/// of the old folder are on Drive and the other device, and nothing of that reads as a deletion, also not in a
/// mirror.
#[tokio::test(flavor = "multi_thread")]
async fn a_taken_over_folder_that_moves_leaves_hidden_files_out_and_deletes_none() {
    for method in [SyncMode::TwoWay, SyncMode::UploadMirror, SyncMode::DownloadMirror] {
        let (a, b, drive) = two().await;
        for n in [&a, &b] {
            n.change(|p| {
                p.sync_hidden = true;
                p.ordered_rules = Some(vec!["*.tmp".into()]);
            });
        }
        a.write(".env", "old secret");
        a.write("a.txt", "a");
        settle(&a, &b).await;
        a.add_drive(&drive).await.unwrap();
        a.ok(Trigger::Preview).await;
        assert!(on_drive(&drive).contains_key(".env") && b.read(".env").is_some());

        let to = a.dir.path().join("Ordinary");
        std::fs::create_dir(&to).unwrap();
        std::fs::write(to.join(".env"), "new secret").unwrap();
        std::fs::write(to.join("a.txt"), "a").unwrap();
        let mut pair = a.pair();
        pair.local_root = to.to_string_lossy().into_owned();
        pair.method = method;
        assert!(a.pairs.update(&a.engine, pair).await.unwrap(), "it moved");
        a.engine.preview("p").await.unwrap();
        for trigger in [Trigger::Preview, Trigger::Schedule] {
            a.ok(trigger).await;
            b.run(Trigger::Schedule).await;
            let secret = on_drive(&drive).get(".env").cloned();
            assert_eq!(Some("old secret"), secret.as_deref(), "{method:?}");
            assert_eq!(Some("old secret"), b.read(".env").as_deref(), "{method:?}");
            let here = std::fs::read_to_string(to.join(".env")).unwrap();
            assert_eq!("new secret", here, "{method:?}");
            assert_eq!(Some("old secret"), a.read(".env").as_deref(), "{method:?}");
        }
    }
}

/// The sign-in ends in the middle of Drive's deletions. That run keeps no yes, and its devices part makes
/// none of the rest: with or without a stop, Drive asks about them.
#[tokio::test(flavor = "multi_thread")]
async fn the_devices_agree_to_nothing_that_drive_failed_to_delete() {
    for stop in [false, true] {
        let (a, b, drive) = a_yes_cut_off(false).await;
        let left = on_drive(&drive).len();
        if stop {
            a.engine.cancel("p");
        }
        for _ in 0..2 {
            assert_eq!(left - 40, a.stops().await.blocked_count as usize, "stop: {stop}");
            b.run(Trigger::Schedule).await;
            assert_eq!(left, on_drive(&drive).len(), "stop: {stop}");
            assert!(b.files().len() >= left, "stop: {stop}");
        }
    }
}

/// The person said yes when the devices asked, while Drive was out of reach, and the devices have done it. A
/// stop takes back what is left of that yes: Drive's part.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_takes_back_what_drive_has_not_done_of_a_yes_for_the_devices() {
    for (gone, stop) in [(60, true), (3, true), (60, false)] {
        let (a, b, drive) = two().await;
        a.fill(100);
        settle(&a, &b).await;
        a.add_drive(&drive).await.unwrap();
        a.ok(Trigger::Preview).await;
        settle(&a, &b).await;
        a.remove(60);
        no_network(&drive);
        a.run(Trigger::Schedule).await;
        a.approve();
        no_network(&drive);
        a.run(Trigger::Schedule).await;
        b.run(Trigger::Schedule).await;
        assert_eq!((100, 40), (on_drive(&drive).len(), b.files().len()));
        for i in gone..60 {
            assert!(drive.trash_path(&format!("Photos/f{i}.txt")));
        }
        if stop {
            a.engine.cancel("p");
            for _ in 0..2 {
                a.stops().await;
                assert_eq!(40 + gone, on_drive(&drive).len());
            }
            a.approve();
        }
        a.ok(Trigger::Schedule).await;
        assert_eq!(40, on_drive(&drive).len());
    }
}

/// A Google document both devices exported is gone for good, and the person restores its copy on one of
/// them. The other one's old export has the same name, size and time; it must not go with the document,
/// or both devices and Drive lose the restored file.
#[tokio::test(flavor = "multi_thread")]
async fn a_restored_copy_of_a_google_document_stays_on_both_devices_and_drive() {
    for devices_first in [true, false] {
        for edited in [true, false] {
            let at = format!("devices first: {devices_first}, edited: {edited}");
            let (a, b, drive) = two().await;
            for i in 0..30 {
                a.write(&format!("f{i}.txt"), &format!("file {i}"));
            }
            a.write("keep.txt", "k");
            settle(&a, &b).await;
            drive.put_google_doc("Photos/Budget", DOCUMENT);
            for n in [&a, &b] {
                n.add_drive(&drive).await.unwrap();
                n.ok(Trigger::Preview).await;
            }
            settle(&a, &b).await;
            let id = drive.id_of("Photos/Budget").unwrap();
            drive.delete_permanently(&id).await.unwrap();
            for i in 0..30 {
                assert!(drive.trash_path(&format!("Photos/f{i}.txt")), "{at}");
            }
            let r = a.engine.sync("p", Trigger::Manual).await;
            assert_eq!(RunStatus::Blocked, r.status, "{at}: {:?}", r.message);
            if edited {
                a.write("Budget.docx", "an edit");
            }
            let restored = a.read("Budget.docx").unwrap();
            a.engine.restore_deletions("p").await.unwrap();
            if edited {
                // Its edit makes it a file of the person's own, which goes up with the next sync.
                let r = a.engine.sync("p", Trigger::Manual).await;
                assert_eq!(RunStatus::Success, r.status, "{at}: {:?}", r.message);
            }
            assert_eq!(Some(&restored), on_drive(&drive).get("Budget.docx"), "{at}");
            if devices_first {
                a.devices.sync_pair(&a.pair(), Trigger::Manual).await;
                b.devices.sync_pair(&b.pair(), Trigger::Manual).await;
            } else {
                b.engine.sync("p", Trigger::Manual).await;
            }
            for _ in 0..3 {
                settle(&a, &b).await;
                for n in [&a, &b] {
                    assert_eq!(Some(&restored), n.read("Budget.docx").as_ref(), "{at}");
                    assert_eq!(32, n.files().len(), "{at}: {:?}", n.files().keys());
                }
                assert_eq!(Some(&restored), on_drive(&drive).get("Budget.docx"), "{at}");
            }
        }
    }
}
