//! Running a pair across its route (ADR-0001), the same for every app: Drive, devices, or both, and
//! the one result the person sees.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use wasl_core::conditions::{Blocker, DeviceState};
use wasl_core::{ErrorKind, Route, RunStatus};
use wasl_devices::{DeviceConfig, Devices, NOT_SHARED};
use wasl_engine::{
    CONDITIONS_MESSAGE, Engine, EngineConfig, Environment, HOLD_MESSAGE, MemoryRemote, Remote, RunOutcome,
    SystemClock, Trigger,
};
use wasl_fs::{LocalFs, StdFs};
use wasl_net::{MemoryKeyStore, ShareId};
use wasl_pairs::{DEVICES_OFF, PairRun, Pairs, PairsEnv};
use wasl_proto::{FolderState, Lang};
use wasl_store::{Pair, SharedStore, Store};

const SHARE: ShareId = ShareId([7; 16]);

struct NoRules;
#[async_trait::async_trait]
impl PairsEnv for NoRules {
    fn own_dirs(&self) -> Vec<PathBuf> {
        Vec::new()
    }
}

struct Env {
    fs: Arc<StdFs>,
    remote: Arc<MemoryRemote>,
    state: Mutex<DeviceState>,
    /// Runs once when a Drive run begins: what the person does meanwhile.
    during_drive: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}
impl Environment for Env {
    fn local_fs(&self, _: &Pair) -> wasl_engine::Result<Arc<dyn LocalFs>> {
        Ok(self.fs.clone())
    }
    fn remote(&self, _: &Pair) -> wasl_engine::Result<Arc<dyn Remote>> {
        if let Some(act) = self.during_drive.lock().unwrap().take() {
            act();
        }
        Ok(self.remote.clone())
    }
    fn device_state(&self) -> DeviceState {
        self.state.lock().unwrap().clone()
    }
}

/// A device with one pair, "p", shared under [`SHARE`].
struct Node {
    store: SharedStore,
    pairs: Pairs,
    engine: Arc<Engine>,
    devices: Arc<Devices>,
    env: Arc<Env>,
    root: PathBuf,
    _dir: tempfile::TempDir,
}

fn node(name: &str, route: Route) -> Node {
    let dir = tempfile::tempdir().unwrap();
    let (root, data) = (dir.path().join("Shared"), dir.path().join("data"));
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(&data).unwrap();
    let store = SharedStore::new(Store::open_in_memory().unwrap());
    let fs = Arc::new(StdFs::new(&root, dir.path().join("bin")));
    let remote = Arc::new(MemoryRemote::new());
    let folder = remote.mkdirs("Shared");
    let env = Arc::new(Env {
        fs: fs.clone(),
        remote,
        state: Mutex::new(DeviceState::unrestricted()),
        during_drive: Mutex::new(None),
    });
    let engine = Arc::new(Engine::new(
        store.clone(),
        env.clone(),
        Arc::new(SystemClock),
        EngineConfig::default(),
        None,
    ));
    let (devices, _) = Devices::open(
        &data,
        &MemoryKeyStore::default(),
        store.clone(),
        Arc::new(move |_| Ok(fs.clone() as Arc<dyn LocalFs>)),
        name,
        &DeviceConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            discover: false,
            ..DeviceConfig::default()
        },
    )
    .unwrap();
    devices.work_with(&engine);
    let state = env.clone();
    devices.set_device_state(move || state.device_state());
    let mut pair = Pair::new("p", "Shared", root.to_str().unwrap());
    pair.route = route;
    if route != Route::Devices {
        pair.account_id = Some("me@example.com".into());
        pair.drive_folder_id = Some(folder);
    }
    store.lock().create_pair(&pair).unwrap();
    store.lock().set_share_id("p", &SHARE.to_hex()).unwrap();
    Node {
        pairs: Pairs::new(store.clone(), Arc::new(NoRules)),
        store,
        engine,
        devices,
        env,
        root,
        _dir: dir,
    }
}

/// `here`, connected to another device that has "theirs.txt" in the same shared folder.
async fn with_a_peer(here: &Node) -> Node {
    let peer = node("Laptop", Route::Devices);
    std::fs::write(peer.root.join("theirs.txt"), b"from the laptop").unwrap();
    let (a, b) = (&here.devices, &peer.devices);
    a.add_member(b.public_key(), "Laptop", 1).unwrap();
    b.join(&a.group_ops(), &a.public_key()).unwrap();
    a.connect(b.local_addr().unwrap()).await.unwrap();
    b.connect(a.local_addr().unwrap()).await.unwrap();
    peer.run(Trigger::Manual).await; // indexes its file
    peer
}

impl Node {
    async fn run(&self, trigger: Trigger) -> PairRun {
        self.pairs
            .run(&self.engine, Some(&self.devices), "p", trigger)
            .await
    }

    async fn run_with_devices_closed(&self, trigger: Trigger) -> PairRun {
        self.pairs.run(&self.engine, None, "p", trigger).await
    }

    fn change(&self, f: impl FnOnce(&mut Pair)) {
        let s = self.store.lock();
        let mut pair = s.get_pair("p").unwrap().unwrap();
        f(&mut pair);
        s.update_pair(&pair).unwrap();
        s.set_pair_status("p", &pair.status).unwrap();
    }

    fn saved(&self) -> Pair {
        self.store.lock().get_pair("p").unwrap().unwrap()
    }

    fn has(&self, name: &str) -> bool {
        Path::new(&self.root).join(name).exists()
    }
}

fn said(r: &PairRun) -> (RunStatus, Option<&str>) {
    (r.outcome.status, r.outcome.message.as_deref())
}

#[tokio::test(flavor = "multi_thread")]
async fn both_parts_run_and_succeed_as_one_result() {
    let a = node("Phone", Route::DriveAndDevices);
    let _peer = with_a_peer(&a).await;
    std::fs::write(a.root.join("mine.txt"), b"mine").unwrap();
    let r = a.run(Trigger::Manual).await;
    assert_eq!(RunStatus::Success, r.outcome.status, "{r:?}");
    assert_eq!(
        Some(1),
        r.outcome.summary.as_ref().map(|s| s.uploads),
        "Drive's plan"
    );
    assert!(!r.outcome.run_id.is_empty(), "Drive's run");
    assert!(a.has("theirs.txt"), "the devices part ran too: {r:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_devices_failure_makes_drives_success_partial() {
    let a = node("Phone", Route::DriveAndDevices);
    a.store.lock().set_share_id("p", "damaged").unwrap();
    let r = a.run(Trigger::Manual).await;
    assert_eq!(RunStatus::Partial, r.outcome.status, "{r:?}");
    let devices = r.devices_message.as_deref().expect("why the devices part failed");
    assert!(devices.contains("damaged"), "{devices}");
    assert_eq!(None, r.drive_message);
    let status = |o: &Option<RunOutcome>| o.as_ref().map(|o| o.status);
    assert_eq!(Some(RunStatus::Success), status(&r.drive), "Drive's own answer");
    assert_eq!(
        Some(RunStatus::Failed),
        status(&r.devices),
        "the devices' own answer"
    );
    assert_eq!(
        Some(format!("Devices: {devices}")),
        r.outcome.message,
        "the person sees why"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn no_internet_holds_drive_and_not_the_devices_on_this_network() {
    let a = node("Phone", Route::DriveAndDevices);
    let _peer = with_a_peer(&a).await;
    a.env.state.lock().unwrap().online = false;
    let r = a.run(Trigger::Schedule).await;
    assert_eq!(RunStatus::Skipped, r.outcome.status, "Drive's answer: {r:?}");
    assert_eq!(Some(Blocker::Offline), r.outcome.blocker, "and what it waits for");
    assert!(a.has("theirs.txt"), "the devices part succeeded: {r:?}");
    let part = |o: &Option<RunOutcome>| o.as_ref().map(|o| (o.status, o.blocker.clone()));
    assert_eq!(Some((RunStatus::Skipped, Some(Blocker::Offline))), part(&r.drive));
    assert_eq!(Some((RunStatus::Success, None)), part(&r.devices), "{r:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_held_folder_whose_last_run_broke_off_waits_for_its_conditions() {
    let a = node("Phone", Route::Devices);
    a.change(|p| {
        p.status.last_run_at = Some(1);
        p.status.last_status = Some(RunStatus::Partial);
        p.status.last_error = Some("connection failed".into());
        p.status.last_error_kind = Some(ErrorKind::Network);
        p.status.consecutive_failures = 9;
    });
    leaves_wifi(&a);
    a.run(Trigger::Instant).await;
    let status = a
        .engine
        .folder_statuses(Lang::En, &|_| None, &mut |_| ())
        .unwrap()
        .remove(0);
    assert_eq!(FolderState::Waiting, status.state, "{status:?}");
    assert_eq!(Some(Blocker::WaitingForWifi), status.blocker);
}

#[tokio::test(flavor = "multi_thread")]
async fn news_during_an_automatic_run_waits_when_the_phone_left_its_wifi() {
    let a = node("Phone", Route::Devices);
    let peer = with_a_peer(&a).await;
    let locks = a.engine.pair_locks();
    let busy = locks.try_acquire("p").expect("free");
    let pause = std::time::Duration::from_millis(300);
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    // On Wi-Fi for the two checks before the first round, and not after it.
    let (count, was) = (asked.clone(), DeviceState::unrestricted());
    a.devices.set_device_state(move || DeviceState {
        wifi: count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 3,
        ..was.clone()
    });
    let (first, ()) = tokio::join!(a.run(Trigger::Instant), async {
        tokio::time::sleep(pause).await;
        a.run(Trigger::Instant).await; // leaves another round behind
        drop(busy);
    });
    assert_eq!(RunStatus::Success, first.outcome.status, "{first:?}");
    assert!(a.has("theirs.txt"));
    let asked = asked.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(4, asked, "asked before the second round too");
    let st = a.saved().status;
    assert_eq!(None, st.last_run_at, "the round left out is still due: {st:?}");
    drop(peer);
}

/// A phone on mobile data, a folder that says "only on Wi-Fi" (the default).
fn leaves_wifi(a: &Node) {
    let mut s = a.env.state.lock().unwrap();
    (s.wifi, s.metered) = (false, true);
    drop(s);
    // What the platform said a moment ago doesn't stand.
    let env = a.env.clone();
    a.devices.set_device_state(move || env.device_state());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_automatic_run_waits_for_the_folders_conditions_with_devices_too() {
    for route in [Route::DriveAndDevices, Route::Devices] {
        let a = node("Phone", route);
        let _peer = with_a_peer(&a).await;
        leaves_wifi(&a);
        for trigger in [Trigger::Instant, Trigger::Schedule, Trigger::Automation] {
            let r = a.run(trigger).await;
            assert!(!a.has("theirs.txt"), "{route:?}, {trigger:?}: {r:?}");
            assert_eq!((RunStatus::Skipped, Some(CONDITIONS_MESSAGE)), said(&r));
            assert_eq!(Some(Blocker::WaitingForWifi), r.outcome.blocker, "{route:?}");
            let devices = r.devices.expect("the devices part's own answer");
            assert_eq!(Some(Blocker::WaitingForWifi), devices.blocker, "{route:?}");
            assert_eq!(None, a.saved().status.last_run_at, "it is still due");
        }
        let r = a.run(Trigger::Manual).await;
        assert!(a.has("theirs.txt"), "{route:?}: Sync now goes on: {r:?}");
    }
}

/// The conditions hold the run before it reads the folder. One the last run found gone is said to be gone for
/// as long as it is, and no longer once it is back (#231). Opening it, as here and on a phone, touches no
/// disk, so that alone says nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_folder_says_it_is_gone_only_while_it_is() {
    for route in [Route::Devices, Route::Drive, Route::DriveAndDevices] {
        let a = node("Phone", route);
        let away = a.root.with_file_name("card out");
        std::fs::rename(&a.root, &away).unwrap();
        let r = a.run(Trigger::Manual).await;
        let gone = || a.saved().status.last_error_kind == Some(ErrorKind::FolderMissing);
        assert!(gone(), "{route:?}: {r:?}");
        leaves_wifi(&a);
        let r = a.run(Trigger::Instant).await;
        assert_eq!((RunStatus::Skipped, Some(CONDITIONS_MESSAGE)), said(&r));
        assert!(gone(), "{route:?}: the card is still out");
        std::fs::rename(&away, &a.root).unwrap();
        a.run(Trigger::Instant).await;
        assert!(!gone(), "{route:?}: it is back");
        assert_eq!(Some(Blocker::WaitingForWifi), told(&a).blocker, "{route:?}");
    }
}

/// Waits for `f`: what the platform says of a device stands for a second there.
async fn soon(what: &str, f: impl AsyncFn() -> bool) {
    for _ in 0..100 {
        if f().await {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("never: {what}");
}

/// What the other device's person reads of the folder there.
fn told(n: &Node) -> wasl_proto::FolderStatus {
    let statuses = n
        .engine
        .folder_statuses(Lang::En, &|_| None, &mut |_| ())
        .unwrap();
    n.devices.with_peers(statuses, Lang::En).remove(0)
}

/// wasl#216: the conditions hold what another device fetches too, not only this device's own runs.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_folder_gives_nothing_to_another_device_and_goes_on_by_itself() {
    let a = node("Phone", Route::Devices);
    let peer = with_a_peer(&a).await;
    std::fs::write(a.root.join("first.txt"), b"on wifi").unwrap();
    a.run(Trigger::Instant).await;
    peer.run(Trigger::Instant).await;
    assert!(peer.has("first.txt") && a.has("theirs.txt"));
    assert_eq!(FolderState::Synced, told(&peer).state, "{:?}", told(&peer));

    // Known to the phone, and not fetched yet when it leaves its Wi-Fi.
    std::fs::write(a.root.join("mine.txt"), b"mine").unwrap();
    std::fs::remove_file(a.root.join("first.txt")).unwrap();
    a.run(Trigger::Instant).await;
    leaves_wifi(&a);
    let r = peer.run(Trigger::Manual).await;
    assert_eq!(RunStatus::Success, r.outcome.status, "no failure: {r:?}");
    assert!(!peer.has("mine.txt"), "nothing comes over mobile data");
    assert!(
        peer.has("first.txt") && peer.has("theirs.txt"),
        "nothing is deleted"
    );
    let status = told(&peer);
    assert_eq!(FolderState::Waiting, status.state, "{status:?}");
    assert_eq!("folder.held_there", status.words.key, "{status:?}");
    assert_eq!(Some("Phone"), status.words.values.device.as_deref());

    // Back on Wi-Fi: the phone's next automatic run tells the laptop, which goes on.
    let news = || peer.store.lock().news_from(&a.devices.id().to_string()).unwrap();
    let before = news();
    a.env.state.lock().unwrap().wifi = true;
    soon("the laptop is told", async || {
        a.run(Trigger::Instant).await;
        news() != before
    })
    .await;
    peer.run(Trigger::Instant).await;
    assert!(peer.has("mine.txt") && !peer.has("first.txt"));
    assert_eq!(FolderState::Synced, told(&peer).state, "{:?}", told(&peer));
}

/// "Sync now" on the device with the conditions: the others fetch what it brought.
#[tokio::test(flavor = "multi_thread")]
async fn sync_now_gives_a_held_folder_to_the_other_devices() {
    let a = node("Phone", Route::Devices);
    let peer = with_a_peer(&a).await;
    leaves_wifi(&a);
    std::fs::write(a.root.join("mine.txt"), b"mine").unwrap();
    a.run(Trigger::Instant).await;
    peer.run(Trigger::Instant).await;
    assert!(!peer.has("mine.txt"));
    a.run(Trigger::Manual).await;
    peer.run(Trigger::Instant).await;
    assert!(peer.has("mine.txt"), "{:?}", told(&peer));
}

/// A preview says why the other device's files aren't in it, and never that it has none.
#[tokio::test(flavor = "multi_thread")]
async fn a_preview_says_that_the_other_device_waits_for_its_conditions() {
    let a = node("Phone", Route::Devices);
    let peer = with_a_peer(&a).await;
    leaves_wifi(&a);
    let preview = peer.devices.preview(&peer.saved()).await.unwrap();
    let keys: Vec<&str> = preview.note_words.iter().map(|w| w.key.as_str()).collect();
    assert_eq!(vec!["wait.conditions_there"], keys, "{:?}", preview.notes);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_held_run_keeps_the_start_a_person_gave() {
    let a = node("Phone", Route::Devices);
    let _peer = with_a_peer(&a).await;
    a.change(|p| {
        p.status.hold_for_preview = true;
        p.status.approve_once = true;
    });
    leaves_wifi(&a);
    a.run(Trigger::Instant).await;
    let st = a.saved().status;
    assert!(st.approve_once && st.hold_for_preview, "{st:?}");
    a.env.state.lock().unwrap().wifi = true;
    a.run(Trigger::Instant).await;
    assert!(a.has("theirs.txt"), "it starts on Wi-Fi");
}

/// The devices go before the first run with a Drive side added to them. What they did then is the
/// devices part's answer when the phone leaves its Wi-Fi during the Drive part.
#[tokio::test(flavor = "multi_thread")]
async fn a_devices_part_that_went_before_drive_is_the_one_told() {
    let a = node("Phone", Route::DriveAndDevices);
    let _peer = with_a_peer(&a).await;
    a.store.lock().set_setting("drive_first:p", "1").unwrap();
    let env = a.env.clone();
    *a.env.during_drive.lock().unwrap() = Some(Box::new(move || {
        env.state.lock().unwrap().wifi = false;
    }));
    let r = a.run(Trigger::Schedule).await;
    assert!(a.has("theirs.txt"), "{r:?}");
    let devices = r.devices.clone().expect("they had their turn");
    assert_eq!(
        (RunStatus::Success, None),
        (devices.status, devices.blocker.clone()),
        "{r:?}"
    );
    assert_eq!(devices.message, r.devices_message);
}

#[tokio::test(flavor = "multi_thread")]
async fn sync_now_counts_for_the_run_that_follows_when_the_device_connects() {
    let a = node("Phone", Route::Devices);
    leaves_wifi(&a);
    let r = a.run(Trigger::Manual).await;
    assert_eq!(RunStatus::Skipped, r.outcome.status, "nobody is there yet: {r:?}");
    let peer = with_a_peer(&a).await;
    let r = a.run(Trigger::Instant).await;
    assert!(a.has("theirs.txt"), "what the person asked for: {r:?}");
    // Done: the next one is automatic again.
    std::fs::write(peer.root.join("later.txt"), b"later").unwrap();
    peer.run(Trigger::Manual).await;
    let r = a.run(Trigger::Instant).await;
    assert_eq!(Some(Blocker::WaitingForWifi), r.outcome.blocker, "{r:?}");
    assert!(!a.has("later.txt"));
}

#[tokio::test(flavor = "multi_thread")]
async fn sync_now_pressed_while_an_automatic_run_waits_its_turn_is_not_lost() {
    let a = node("Phone", Route::Devices);
    let _peer = with_a_peer(&a).await;
    let locks = a.engine.pair_locks();
    let busy = locks.try_acquire("p").expect("free");
    let pause = std::time::Duration::from_millis(300);
    tokio::join!(a.run(Trigger::Instant), async {
        tokio::time::sleep(pause).await;
        leaves_wifi(&a);
        a.run(Trigger::Manual).await;
        drop(busy);
    });
    assert!(a.has("theirs.txt"), "the person asked for it");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_waited_its_turn_asks_the_conditions_again() {
    let a = node("Phone", Route::Devices);
    let _peer = with_a_peer(&a).await;
    let locks = a.engine.pair_locks();
    let busy = locks.try_acquire("p").expect("free");
    let (held, ()) = tokio::join!(a.run(Trigger::Instant), async {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        leaves_wifi(&a);
        drop(busy);
    });
    assert_eq!(Some(Blocker::WaitingForWifi), held.outcome.blocker, "{held:?}");
    assert!(!a.has("theirs.txt"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_held_pair_waits_on_its_whole_route_and_says_so_once() {
    for route in [Route::Drive, Route::DriveAndDevices, Route::Devices] {
        let a = node("Phone", route);
        let _peer = with_a_peer(&a).await;
        a.change(|p| p.status.hold_for_preview = true);
        for r in [
            a.run(Trigger::Manual).await,
            a.run_with_devices_closed(Trigger::Manual).await,
        ] {
            assert_eq!((RunStatus::Skipped, Some(HOLD_MESSAGE)), said(&r), "{route:?}");
            assert!(!r.waits_for_devices, "{route:?}: it waits for the person");
        }
        assert!(!a.has("theirs.txt"), "{route:?}: nothing before the preview");
        let r = a.run(Trigger::Preview).await;
        assert_eq!(RunStatus::Success, r.outcome.status, "{route:?}: {r:?}");
        assert_eq!(route != Route::Drive, a.has("theirs.txt"), "{route:?}");
        let st = a.store.lock().get_pair("p").unwrap().unwrap().status;
        assert!(!st.hold_for_preview && !st.approve_once, "{route:?}: {st:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unshared_devices_pair_keeps_its_hold() {
    let a = node("Phone", Route::Devices);
    a.store.lock().remove_share_id("p").unwrap();
    a.change(|p| p.status.hold_for_preview = true);
    let r = a.run(Trigger::Preview).await;
    assert_eq!((RunStatus::Skipped, Some(NOT_SHARED)), said(&r));
    let st = a.store.lock().get_pair("p").unwrap().unwrap().status;
    assert!(st.hold_for_preview && !st.approve_once, "{st:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_devices_pair_waits_while_this_device_takes_no_part() {
    let a = node("Phone", Route::Devices);
    let r = a.run_with_devices_closed(Trigger::Manual).await;
    assert_eq!((RunStatus::Skipped, Some(DEVICES_OFF)), said(&r));
    assert!(r.waits_for_devices);
    // Started from the preview meanwhile: the hold is still there for when it can run.
    a.change(|p| p.status.hold_for_preview = true);
    let r = a.run_with_devices_closed(Trigger::Preview).await;
    assert_eq!((RunStatus::Skipped, Some(DEVICES_OFF)), said(&r));
    let st = a.store.lock().get_pair("p").unwrap().unwrap().status;
    assert!(st.hold_for_preview && !st.approve_once, "{st:?}");

    let both = node("Phone", Route::DriveAndDevices);
    let r = both.run_with_devices_closed(Trigger::Manual).await;
    assert_eq!((RunStatus::Success, None), said(&r), "Drive goes on alone");
    assert!(!r.waits_for_devices);
}

#[tokio::test(flavor = "multi_thread")]
async fn stopping_the_drive_part_stops_the_run() {
    let a = node("Phone", Route::DriveAndDevices);
    let _peer = with_a_peer(&a).await;
    let engine = a.engine.clone();
    *a.env.during_drive.lock().unwrap() = Some(Box::new(move || engine.cancel("p")));
    let r = a.run(Trigger::Manual).await;
    assert_eq!(RunStatus::Cancelled, r.outcome.status, "{r:?}");
    assert!(!a.has("theirs.txt"), "the devices part went on: {r:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pair_turned_off_or_taken_off_its_devices_during_the_drive_part_goes_no_further() {
    let changes: [fn(&SharedStore); 2] = [
        |s| {
            let s = s.lock();
            let mut p = s.get_pair("p").unwrap().unwrap();
            p.enabled = false;
            s.update_pair(&p).unwrap();
        },
        |s| {
            let s = s.lock();
            let mut p = s.get_pair("p").unwrap().unwrap();
            p.route = Route::Drive;
            s.update_pair(&p).unwrap();
        },
    ];
    for (n, change) in changes.into_iter().enumerate() {
        let a = node("Phone", Route::DriveAndDevices);
        let _peer = with_a_peer(&a).await;
        let store = a.store.clone();
        *a.env.during_drive.lock().unwrap() = Some(Box::new(move || change(&store)));
        let r = a.run(Trigger::Manual).await;
        assert_eq!(RunStatus::Success, r.outcome.status, "{n}: {r:?}");
        assert!(!a.has("theirs.txt"), "{n}: {r:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn pausing_and_turning_off_stop_the_devices_part_as_they_stop_drive() {
    for route in [Route::DriveAndDevices, Route::Devices] {
        let a = node("Phone", route);
        let _peer = with_a_peer(&a).await;
        a.change(|p| p.enabled = false);
        assert_eq!(
            (RunStatus::Skipped, Some("Turned off")),
            said(&a.run(Trigger::Manual).await)
        );
        a.change(|p| {
            p.enabled = true;
            p.paused = true;
            p.pause_reason = Some("On a trip".into());
        });
        assert_eq!(
            (RunStatus::Skipped, Some("On a trip")),
            said(&a.run(Trigger::Schedule).await)
        );
        assert!(!a.has("theirs.txt"), "{route:?}");
        // "Sync now" runs a paused pair, on its whole route.
        let r = a.run(Trigger::Manual).await;
        assert_eq!(RunStatus::Success, r.outcome.status, "{route:?}: {r:?}");
        assert!(a.has("theirs.txt"), "{route:?}");
    }
}

/// Bytes that don't get smaller on the way.
fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x.to_le_bytes()
    };
    (0..len / 8).flat_map(|_| next()).collect()
}

fn status(n: &Node) -> wasl_proto::FolderStatus {
    let all = n
        .engine
        .folder_statuses(Lang::En, &|_| None, &mut |_| ())
        .unwrap();
    n.devices.with_peers(all, Lang::En).remove(0)
}

/// `a` begins to fetch 4 MB from its peer at 1 MB/s.
async fn fetching(route: Route) -> (Arc<Node>, Node, tokio::task::JoinHandle<PairRun>) {
    let a = Arc::new(node("Phone", route));
    let peer = with_a_peer(&a).await;
    a.run(Trigger::Manual).await;
    assert!(a.has("theirs.txt"));
    std::fs::write(peer.root.join("big.bin"), noise(1, 4 << 20)).unwrap();
    peer.run(Trigger::Manual).await;
    a.store.lock().set_setting("speed_limit_down", "1048576").unwrap();
    let here = a.clone();
    let run = tokio::spawn(async move { here.run(Trigger::Manual).await });
    for _ in 0..400 {
        // Not the part with Drive, which comes first and has bytes of its own.
        if !a.engine.is_running("p") && a.engine.progress("p").is_some_and(|p| p.bytes_done > 0) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    (a, peer, run)
}

#[tokio::test(flavor = "multi_thread")]
async fn both_sides_say_a_folder_is_syncing_while_a_file_comes() {
    let (a, peer, run) = fetching(Route::Devices).await;
    assert!(a.engine.is_syncing("p") && !a.engine.is_running("p"));
    let (here, there) = (status(&a), status(&peer));
    assert_eq!(FolderState::Syncing, here.state, "{here:?}");
    assert_eq!("folder.syncing", here.words.key);
    assert_eq!(FolderState::Syncing, there.state, "{there:?}");
    assert_eq!("Sending Shared to Phone…", there.words.text);
    assert_eq!(None, peer.engine.progress("p"), "no numbers that aren't known");
    let p = a.engine.progress("p").unwrap();
    assert_eq!((1, 0, 4 << 20), (p.total_actions, p.done_actions, p.bytes_total));
    assert_eq!(Some("big.bin"), p.current_file.as_deref());
    let r = run.await.unwrap();
    assert_eq!(RunStatus::Success, r.outcome.status, "{r:?}");
    let (here, there) = (status(&a), status(&peer));
    assert_eq!(FolderState::Synced, here.state, "{here:?}");
    assert_eq!(FolderState::Synced, there.state, "{there:?}");

    // Something new that the other one hasn't fetched yet: not up to date there.
    std::fs::write(peer.root.join("new.txt"), b"new").unwrap();
    peer.run(Trigger::Manual).await;
    let there = status(&peer);
    assert_eq!(FolderState::Waiting, there.state, "{there:?}");
    assert_eq!("Shared isn't up to date on Phone yet.", there.words.text);
    a.run(Trigger::Manual).await;
    assert_eq!(FolderState::Synced, status(&peer).state);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_ends_what_comes_from_a_device_at_once() {
    for route in [Route::Devices, Route::DriveAndDevices] {
        let (a, peer, run) = fetching(route).await;
        let asked = std::time::Instant::now();
        a.engine.cancel("p");
        assert_ne!(FolderState::Syncing, status(&a).state, "{route:?}");
        let r = run.await.unwrap();
        assert!(asked.elapsed() < std::time::Duration::from_secs(2), "{route:?}");
        if route == Route::Devices {
            assert_eq!(
                (RunStatus::Cancelled, Some(wasl_engine::STOPPED)),
                said(&r),
                "{r:?}"
            );
        }
        assert!(!a.has("big.bin"), "{route:?}");
        let left = std::fs::read_dir(&a.root).unwrap().count();
        assert_eq!(1, left, "{route:?}: nothing half done is left");
        assert_eq!(None, a.engine.progress("p"));
        if route == Route::Devices {
            let now = status(&a);
            assert_eq!("Shared isn't up to date on Phone yet.", now.words.text, "{now:?}");
        }
        // "Sync now" gets it after all.
        a.store.lock().set_setting("speed_limit_down", "0").unwrap();
        a.run(Trigger::Manual).await;
        assert!(a.has("big.bin"), "{route:?}");
        assert_ne!(FolderState::Syncing, status(&peer).state, "{route:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_that_goes_away_leaves_nobody_syncing() {
    let (a, peer, run) = fetching(Route::Devices).await;
    a.devices.close();
    let r = run.await.unwrap();
    assert_eq!(None, a.engine.progress("p"));
    assert_ne!(FolderState::Synced, status(&a).state, "{r:?}");
    for _ in 0..200 {
        if status(&peer).state != FolderState::Syncing {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let there = status(&peer);
    assert_eq!(
        "folder.waiting_device", there.words.key,
        "today's words: {there:?}"
    );
}

/// The next run after a stop asks about what is deleted by then, whatever the stopped one was started for.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_that_was_stopped_agrees_to_no_later_deletions() {
    let a = Arc::new(node("Phone", Route::Devices));
    let peer = with_a_peer(&a).await;
    for i in 0..60 {
        std::fs::write(peer.root.join(format!("many-{i}.txt")), format!("text of {i}")).unwrap();
    }
    peer.run(Trigger::Manual).await;
    a.run(Trigger::Manual).await;
    std::fs::write(peer.root.join("big.bin"), noise(1, 4 << 20)).unwrap();
    peer.run(Trigger::Manual).await;
    a.store.lock().set_setting("speed_limit_down", "1048576").unwrap();
    let here = a.clone();
    let run = tokio::spawn(async move { here.run(Trigger::Preview).await });
    for _ in 0..400 {
        if a.engine.is_syncing("p") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    a.engine.cancel("p");
    assert_eq!(RunStatus::Cancelled, run.await.unwrap().outcome.status);
    a.store.lock().set_setting("speed_limit_down", "0").unwrap();
    for i in 0..60 {
        std::fs::remove_file(a.root.join(format!("many-{i}.txt"))).unwrap();
    }
    std::fs::remove_file(a.root.join("theirs.txt")).unwrap();
    let r = a.run(Trigger::Manual).await;
    assert_eq!(RunStatus::Blocked, r.outcome.status, "{r:?}");
}

// What is asked, what is on its way, and names that clash, all in one folder.

/// Two devices with the same 100 files, `f0.txt` to `f99.txt`; both have run.
async fn a_hundred(route: Route) -> (Arc<Node>, Node) {
    a_hundred_by(route, Trigger::Manual).await
}

/// [`a_hundred`], with what started the first one's runs.
async fn a_hundred_by(route: Route, trigger: Trigger) -> (Arc<Node>, Node) {
    let a = Arc::new(node("Phone", route));
    for i in 0..100 {
        std::fs::write(a.root.join(format!("f{i}.txt")), format!("file {i}")).unwrap();
    }
    a.run(trigger).await;
    let peer = with_a_peer(&a).await;
    a.run(trigger).await;
    peer.run(Trigger::Manual).await;
    assert_eq!((101, 101), (count(&a), count(&peer)));
    (a, peer)
}

fn count(n: &Node) -> usize {
    std::fs::read_dir(&n.root).unwrap().count()
}

impl Node {
    fn remove(&self, files: std::ops::Range<usize>) {
        for i in files {
            std::fs::remove_file(self.root.join(format!("f{i}.txt"))).unwrap();
        }
    }
    /// The words of what waits for the person here.
    fn asks(&self) -> Vec<String> {
        status(self).needs_you.into_iter().map(|w| w.key).collect()
    }
    fn stop_id(&self) -> Option<String> {
        self.store.lock().shown_id("p").unwrap()
    }
    async fn restore(&self) -> u32 {
        self.pairs
            .restore_deletions(&self.engine, Some(&self.devices), "p", self.stop_id().as_deref())
            .await
            .unwrap()
    }
}

const ASKS: &str = "folder.needs_approval";

/// Files gone from here wait for the person while others arrive: the question stays in sight, what is on
/// its way is counted without them, and a stop or a pause in the middle neither answers nor loses it.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_stays_while_files_arrive_and_through_a_stop() {
    for pause in [false, true] {
        let (a, peer) = a_hundred(Route::Devices).await;
        a.remove(0..100);
        assert_eq!(RunStatus::Blocked, a.run(Trigger::Schedule).await.outcome.status);
        let (id, before) = (a.stop_id().unwrap(), status(&a));
        assert_eq!(FolderState::NeedsYou, before.state);
        // The other device has everything that is known here: nothing was deleted yet.
        assert_eq!("folder.synced", status(&peer).words.key);

        std::fs::write(peer.root.join("big.bin"), noise(2, 4 << 20)).unwrap();
        peer.run(Trigger::Manual).await;
        a.store.lock().set_setting("speed_limit_down", "1048576").unwrap();
        let here = a.clone();
        let run = tokio::spawn(async move { here.run(Trigger::Manual).await });
        for _ in 0..400 {
            if a.engine.progress("p").is_some_and(|p| p.bytes_done > 0) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let p = a.engine.progress("p").expect("the file is on its way");
        assert_eq!((1, 4 << 20), (p.total_actions, p.bytes_total), "only what comes");
        assert_eq!(
            (FolderState::NeedsYou, vec![ASKS.to_owned()]),
            (status(&a).state, a.asks())
        );
        assert_eq!("folder.sending", status(&peer).words.key);

        if pause {
            a.change(|p| p.paused = true);
        }
        a.engine.cancel("p");
        let r = run.await.unwrap();
        assert_eq!(RunStatus::Cancelled, r.outcome.status, "{r:?}");
        assert_eq!(None, a.engine.progress("p"));
        assert_eq!(
            (Some(&id), vec![ASKS.to_owned()]),
            (a.stop_id().as_ref(), a.asks())
        );
        assert!(!a.has("big.bin"));
        assert_eq!(101, status_files(&peer), "nothing was deleted there");

        // The yes that comes after it is for the same files, and the rest comes too.
        a.change(|p| p.paused = false);
        a.store.lock().set_setting("speed_limit_down", "0").unwrap();
        a.engine.approve_once("p").unwrap();
        let r = a.run(Trigger::Manual).await;
        assert_eq!(RunStatus::Success, r.outcome.status, "{r:?}");
        assert!(a.has("big.bin") && a.asks().is_empty());
        assert_eq!("folder.device_behind", status(&a).words.key);
        peer.run(Trigger::Manual).await;
        assert_eq!((2, 2), (count(&a), count(&peer)));
        for n in [&*a, &peer] {
            assert_eq!("folder.synced", status(n).words.key);
        }
    }
}

/// Yes, and then a stop before the run came to it: the question is there again, and the runs that follow by
/// themselves delete nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_yes_ends_with_the_run_that_is_stopped() {
    let (a, peer) = a_hundred(Route::Devices).await;
    a.remove(0..100);
    a.run(Trigger::Schedule).await;
    stopped_after_a_yes(&a, &peer).await;
    peer.run(Trigger::Schedule).await;
    assert_eq!(102, count(&peer));
    assert_eq!(100, a.restore().await);
    assert_eq!(102, count(&a));

    // The same for files deleted there, which are still here.
    let (a, peer) = a_hundred(Route::Devices).await;
    peer.change(|p| p.mass_delete_guard = false);
    peer.remove(0..60);
    peer.run(Trigger::Manual).await;
    a.run(Trigger::Schedule).await;
    stopped_after_a_yes(&a, &peer).await;
    assert_eq!(102, count(&a), "all are still here");
    a.engine.approve_once("p").unwrap();
    a.run(Trigger::Manual).await;
    assert_eq!(42, count(&a));
}

/// A yes about files another device deleted, and a stop while Drive's part is on: it ends there too.
#[tokio::test(flavor = "multi_thread")]
async fn a_yes_ends_with_a_run_that_is_stopped_in_drives_part() {
    let (a, peer) = a_hundred(Route::DriveAndDevices).await;
    peer.change(|p| p.mass_delete_guard = false);
    peer.remove(0..60);
    peer.run(Trigger::Manual).await;
    a.run(Trigger::Schedule).await;
    assert_eq!(vec![ASKS], a.asks());
    let id = a.stop_id().unwrap();
    a.engine.approve_once("p").unwrap();
    let engine = a.engine.clone();
    *a.env.during_drive.lock().unwrap() = Some(Box::new(move || {
        engine.cancel("p");
    }));
    assert_eq!(
        RunStatus::Cancelled,
        a.run(Trigger::Schedule).await.outcome.status
    );
    assert_eq!((Some(id), vec![ASKS.to_owned()]), (a.stop_id(), a.asks()));
    a.run(Trigger::Schedule).await;
    assert_eq!((101, vec![ASKS.to_owned()]), (count(&a), a.asks()));
}

/// #196: a yes to a deletion on Google Drive, and a stop while Drive's part is on. The next run asks again.
#[tokio::test(flavor = "multi_thread")]
async fn a_yes_about_drive_ends_with_the_run_that_is_stopped() {
    let (a, _peer) = a_hundred(Route::DriveAndDevices).await;
    a.run(Trigger::Manual).await;
    let on_drive = || a.env.remote.files().len();
    let all = on_drive();
    assert!(all >= 100, "{all}");
    a.remove(0..60);
    assert_eq!(RunStatus::Blocked, a.run(Trigger::Schedule).await.outcome.status);
    let id = a.stop_id().unwrap();
    a.engine.approve_once("p").unwrap();
    let engine = a.engine.clone();
    *a.env.during_drive.lock().unwrap() = Some(Box::new(move || engine.cancel("p")));
    let r = a.run(Trigger::Manual).await;
    assert_eq!(RunStatus::Cancelled, r.outcome.status, "{r:?}");
    assert_eq!((Some(id), vec![ASKS.to_owned()]), (a.stop_id(), a.asks()));
    assert_eq!(RunStatus::Blocked, a.run(Trigger::Schedule).await.outcome.status);
    assert_eq!(all, on_drive());
}

/// `a` asks and fetches a big file; the person says yes, and stops the run. The next one asks again.
async fn stopped_after_a_yes(a: &Arc<Node>, peer: &Node) {
    let id = a.stop_id().unwrap();
    std::fs::write(peer.root.join("big.bin"), noise(3, 4 << 20)).unwrap();
    peer.run(Trigger::Manual).await;
    a.store.lock().set_setting("speed_limit_down", "1048576").unwrap();
    let here = a.clone();
    let run = tokio::spawn(async move { here.run(Trigger::Manual).await });
    for _ in 0..400 {
        if a.engine.progress("p").is_some_and(|p| p.bytes_done > 0) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    a.engine.approve_once("p").unwrap();
    a.engine.cancel("p");
    assert_eq!(RunStatus::Cancelled, run.await.unwrap().outcome.status);
    assert_eq!((Some(id), vec![ASKS.to_owned()]), (a.stop_id(), a.asks()));
    a.store.lock().set_setting("speed_limit_down", "0").unwrap();
    assert_eq!(RunStatus::Blocked, a.run(Trigger::Schedule).await.outcome.status);
}

/// The files `f*` a node has.
fn status_files(n: &Node) -> usize {
    count(n) - usize::from(n.has("big.bin"))
}

/// Deletions that arrive wait on the device that still has the files. The one that deleted them says that
/// the folder isn't up to date there, and both are after either answer.
#[tokio::test(flavor = "multi_thread")]
async fn neither_side_says_up_to_date_while_deletions_wait_where_they_arrive() {
    for yes in [true, false] {
        let (a, peer) = a_hundred(Route::Devices).await;
        peer.change(|p| p.mass_delete_guard = false);
        peer.remove(0..60);
        assert_eq!(RunStatus::Success, peer.run(Trigger::Manual).await.outcome.status);
        for _ in 0..2 {
            assert_eq!(RunStatus::Blocked, a.run(Trigger::Schedule).await.outcome.status);
            assert_eq!((101, vec![ASKS.to_owned()]), (count(&a), a.asks()));
            let there = status(&peer);
            assert_eq!(
                (FolderState::Waiting, "Shared isn't up to date on Phone yet."),
                (there.state, there.words.text.as_str())
            );
        }
        // What is new there arrives all the same.
        std::fs::write(peer.root.join("new.txt"), b"new").unwrap();
        peer.run(Trigger::Manual).await;
        a.run(Trigger::Schedule).await;
        assert!(a.has("new.txt"));
        // It never has everything while it holds some, so sending ends when it asks for nothing more.
        for _ in 0..150 {
            if status(&peer).words.key != "folder.sending" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert_eq!("folder.device_behind", status(&peer).words.key);

        if yes {
            a.engine.approve_once("p").unwrap();
        } else {
            assert_eq!(60, a.restore().await);
        }
        a.run(Trigger::Manual).await;
        peer.run(Trigger::Manual).await;
        a.run(Trigger::Manual).await;
        let left = if yes { 42 } else { 102 };
        assert_eq!((left, left), (count(&a), count(&peer)), "yes: {yes}");
        for n in [&*a, &peer] {
            assert_eq!("folder.synced", status(n).words.key, "yes: {yes}");
        }
    }
}

/// Two names that are one to the devices, and a question about deletions: both are said, and each goes
/// with its own answer.
#[tokio::test(flavor = "multi_thread")]
async fn names_that_clash_are_said_beside_a_question() {
    let (a, peer) = a_hundred(Route::Devices).await;
    std::fs::write(a.root.join("song.txt"), b"mine").unwrap();
    std::fs::write(peer.root.join("Song.txt"), b"theirs").unwrap();
    peer.run(Trigger::Manual).await;
    a.remove(0..100);
    for _ in 0..2 {
        assert_eq!(RunStatus::Blocked, a.run(Trigger::Schedule).await.outcome.status);
        assert_eq!(vec![ASKS, "folder.names_clash"], a.asks());
        assert_eq!(FolderState::NeedsYou, status(&a).state);
    }
    assert_eq!(100, a.restore().await);
    a.run(Trigger::Manual).await;
    assert_eq!(vec!["folder.names_clash"], a.asks());
    a.remove(0..100);
    a.run(Trigger::Schedule).await;
    std::fs::rename(a.root.join("song.txt"), a.root.join("my song.txt")).unwrap();
    a.run(Trigger::Schedule).await;
    assert_eq!(vec![ASKS], a.asks(), "the clash is over, the question isn't");
    a.engine.approve_once("p").unwrap();
    a.run(Trigger::Manual).await;
    peer.run(Trigger::Manual).await;
    assert_eq!((3, 3), (count(&a), count(&peer)));
    for n in [&*a, &peer] {
        assert_eq!("folder.synced", status(n).words.key);
    }
}

/// A device is removed while there is a question. Where its deletions wait, nothing is left to ask and
/// the files stay. The removed one says so first, and its own question deletes nothing anywhere.
#[tokio::test(flavor = "multi_thread")]
async fn a_removed_device_leaves_no_question_that_does_something() {
    // The other one's deletions wait here, and it is removed.
    let (a, peer) = a_hundred(Route::Devices).await;
    peer.change(|p| p.mass_delete_guard = false);
    peer.remove(0..60);
    peer.run(Trigger::Manual).await;
    a.run(Trigger::Schedule).await;
    assert_eq!(vec![ASKS], a.asks());
    a.devices.remove_member(peer.devices.id()).unwrap();
    a.run(Trigger::Schedule).await;
    assert_eq!(
        (101, Vec::<String>::new(), None),
        (count(&a), a.asks(), a.stop_id())
    );

    // This one asks about its own, and is the one removed.
    let (a, peer) = a_hundred(Route::Devices).await;
    a.remove(0..100);
    a.run(Trigger::Schedule).await;
    assert_eq!(vec![ASKS], a.asks());
    peer.devices.remove_member(a.devices.id()).unwrap();
    for _ in 0..100 {
        let _ = a.devices.connect(peer.devices.local_addr().unwrap()).await;
        if a.devices.was_removed().is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(vec!["folder.device_removed", ASKS], a.asks());
    assert_eq!(FolderState::NeedsYou, status(&a).state);
    a.engine.approve_once("p").unwrap();
    a.run(Trigger::Manual).await;
    assert_eq!(vec!["folder.device_removed"], a.asks());
    peer.run(Trigger::Manual).await;
    assert_eq!(101, count(&peer));
}

/// The phone gives nothing of its folder for now: it left its Wi-Fi, or waits for its preview.
fn gives(phone: &Node, by_preview: bool, on: bool) {
    if by_preview {
        phone.change(|p| p.status.hold_for_preview = !on);
        return;
    }
    let mut s = phone.env.state.lock().unwrap();
    (s.wifi, s.metered) = (on, !on);
    drop(s);
    let env = phone.env.clone();
    phone.devices.set_device_state(move || env.device_state());
}

/// 60 files deleted on the phone, which the laptop asks about; the phone then gives nothing for a while.
async fn asked_and_then_held(by_preview: bool) -> (Arc<Node>, Node) {
    // What is synced by hand is given in spite of the conditions, for a while.
    let (phone, laptop) = a_hundred_by(Route::Devices, Trigger::Instant).await;
    phone.change(|p| p.mass_delete_guard = false);
    phone.remove(0..60);
    phone.run(Trigger::Instant).await;
    let r = laptop.run(Trigger::Instant).await;
    assert_eq!(RunStatus::Blocked, r.outcome.status, "{r:?}");
    gives(&phone, by_preview, false);
    (phone, laptop)
}

/// wasl#216: a device that gives nothing for a while has not taken its deletions back. What it deleted is
/// still asked about here, run after run, and when it gives its files again.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_about_a_device_stays_while_that_device_gives_nothing() {
    for by_preview in [false, true] {
        let (phone, laptop) = asked_and_then_held(by_preview).await;
        let id = laptop.stop_id().expect("a question");
        for trigger in [Trigger::Instant, Trigger::Schedule, Trigger::Manual] {
            let r = laptop.run(trigger).await;
            assert_eq!(RunStatus::Blocked, r.outcome.status, "{by_preview}: {r:?}");
            assert!(laptop.saved().status.pending_approval, "{by_preview}: {r:?}");
            assert_eq!(Some(&id), laptop.stop_id().as_ref(), "{by_preview}");
            assert_eq!(
                (FolderState::NeedsYou, vec![ASKS.to_owned()]),
                (status(&laptop).state, laptop.asks()),
                "{by_preview}"
            );
            assert_eq!(101, count(&laptop), "{by_preview}");
        }
        gives(&phone, by_preview, true);
        let r = laptop.run(Trigger::Instant).await;
        assert_eq!(RunStatus::Blocked, r.outcome.status, "{by_preview}: {r:?}");
        assert_eq!(
            (101, Some(id)),
            (count(&laptop), laptop.stop_id()),
            "{by_preview}"
        );
        // Still one question, with one answer.
        assert_eq!(60, laptop.restore().await, "{by_preview}");
        phone.run(Trigger::Instant).await;
        assert_eq!((101, 101), (count(&laptop), count(&phone)), "{by_preview}");
    }
}

/// A run that got nothing, as the only other device gives nothing for now, is not a sync: the folder's last
/// sync is the one before it, or none. It is no failure either, and the folder is due as after any run.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_was_given_nothing_does_not_count_as_a_sync() {
    for synced_before in [true, false] {
        for by_preview in [false, true] {
            let what = format!("synced before: {synced_before}, preview: {by_preview}");
            let phone = node("Phone", Route::Devices);
            std::fs::write(phone.root.join("mine.txt"), b"mine").unwrap();
            phone.run(Trigger::Instant).await;
            if !synced_before {
                gives(&phone, by_preview, false);
            }
            let laptop = with_a_peer(&phone).await;
            if synced_before {
                laptop.run(Trigger::Instant).await;
                assert!(laptop.has("mine.txt"), "{what}");
                gives(&phone, by_preview, false);
            }
            let last = || laptop.saved().status.last_success_at;
            let before = last();
            assert_eq!(synced_before, before.is_some(), "{what}");
            for trigger in [Trigger::Schedule, Trigger::Manual] {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                let began = wasl_engine::Clock::now_ms(&wasl_engine::SystemClock);
                let r = laptop.run(trigger).await;
                assert_eq!(RunStatus::Success, r.outcome.status, "{what}: {r:?}");
                let st = laptop.saved().status;
                assert_eq!(before, st.last_success_at, "{what}");
                assert!(st.last_run_at.is_some_and(|at| at >= began), "{what}: {st:?}");
                assert_eq!((0, None), (st.consecutive_failures, st.last_error), "{what}");
                assert_eq!(FolderState::Waiting, told(&laptop).state, "{what}");
            }
            // Without what the other device said, the folder says no more than it knows.
            let alone = laptop.engine.folder_statuses(Lang::En, &|_| None, &mut |_| ());
            let alone = alone.unwrap().remove(0);
            let state = match synced_before {
                true => FolderState::Synced,
                false => FolderState::Waiting,
            };
            assert_eq!((state, before), (alone.state, alone.last_synced_at), "{what}");
            gives(&phone, by_preview, true);
            laptop.run(Trigger::Instant).await;
            assert!(laptop.has("mine.txt"), "{what}");
            assert!(last() > before, "{what}");
            assert_eq!(FolderState::Synced, told(&laptop).state, "{what}");
        }
    }
}

/// The answer given while the other device gives nothing is carried out once it does.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_about_a_device_that_gives_nothing_is_kept_for_when_it_does() {
    for (by_preview, delete) in [(false, true), (false, false), (true, true), (true, false)] {
        let what = format!("preview: {by_preview}, delete: {delete}");
        let (phone, laptop) = asked_and_then_held(by_preview).await;
        if delete {
            laptop.engine.approve_once("p").unwrap();
        } else {
            laptop.restore().await;
        }
        for trigger in [Trigger::Manual, Trigger::Instant, Trigger::Schedule] {
            let r = laptop.run(trigger).await;
            assert_eq!(RunStatus::Success, r.outcome.status, "{what}: {r:?}");
            assert_eq!(101, count(&laptop), "{what}");
            let there = status(&laptop);
            let key = if by_preview {
                "folder.start_there"
            } else {
                "folder.held_there"
            };
            assert_eq!(
                (FolderState::Waiting, key),
                (there.state, there.words.key.as_str()),
                "{what}"
            );
        }
        gives(&phone, by_preview, true);
        let r = laptop.run(Trigger::Instant).await;
        assert_eq!(
            RunStatus::Success,
            r.outcome.status,
            "{what}: not asked again: {r:?}"
        );
        phone.run(Trigger::Instant).await;
        let left = if delete { 41 } else { 101 };
        assert_eq!((left, left), (count(&laptop), count(&phone)), "{what}");
        assert!(laptop.asks().is_empty(), "{what}");
    }
}

/// Android doesn't always tell the app the name of the Wi-Fi it is on, least of all in the background. A folder
/// for some networks only then goes on being given: only a network known to be another one keeps it here.
#[tokio::test(flavor = "multi_thread")]
async fn a_wifi_whose_name_cannot_be_read_does_not_keep_a_folder_from_the_others() {
    let phone = node("Phone", Route::Devices);
    phone.change(|p| p.conditions.ssid_allow = vec!["Home".into()]);
    let on = |ssid: Option<&str>, charging: bool| {
        let mut s = phone.env.state.lock().unwrap();
        (s.wifi, s.ssid, s.charging) = (true, ssid.map(String::from), charging);
        drop(s);
        let env = phone.env.clone();
        phone.devices.set_device_state(move || env.device_state());
    };
    on(Some("home"), true);
    let laptop = with_a_peer(&phone).await;
    let mut expected = Vec::new();
    for (n, (ssid, charging, given)) in [
        (Some("Home"), true, true),
        (None, true, true),
        (Some(""), true, true),
        (Some("Cafe"), true, false),
        // Everything else the folder waits for still counts.
        (None, false, false),
    ]
    .into_iter()
    .enumerate()
    {
        let what = format!("{ssid:?}, charging: {charging}");
        phone.change(|p| p.conditions.require_charging = !charging);
        let file = format!("{n}.txt");
        on(Some("Home"), true);
        std::fs::write(phone.root.join(&file), what.as_bytes()).unwrap();
        phone.run(Trigger::Instant).await;
        on(ssid, charging);
        laptop.run(Trigger::Instant).await;
        assert_eq!(given, laptop.has(&file), "{what}");
        let held = told(&laptop).words.key == "folder.held_there";
        assert_eq!(given, !held, "{what}: {:?}", told(&laptop));
        expected.push(file);
        // The phone's own runs wait as before.
        let r = phone.run(Trigger::Instant).await;
        let why = match (ssid, charging) {
            (Some("Home"), _) => None,
            (_, false) => Some(Blocker::WaitingForCharger),
            _ => Some(Blocker::WifiNotAllowed),
        };
        assert_eq!(why, r.outcome.blocker, "{what}: {r:?}");
    }
    on(Some("Home"), true);
    laptop.run(Trigger::Instant).await;
    assert!(expected.iter().all(|f| laptop.has(f)));
}
