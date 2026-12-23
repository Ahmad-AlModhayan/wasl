//! Accepting an offer through the pair rules (CONTEXT.md, "Accepting an offer"), the same for every
//! app: the desktop service and the phone both call these.

use std::path::PathBuf;
use std::sync::Arc;
use wasl_core::conditions::DeviceState;
use wasl_core::{Route, RunStatus};
use wasl_devices::{DeviceConfig, Devices, OfferStatus};
use wasl_engine::{
    Engine, EngineConfig, EngineError, Environment, HOLD_MESSAGE, Remote, SystemClock, Trigger,
};
use wasl_fs::LocalFs;
use wasl_net::{DeviceId, DeviceKey, MemoryKeyStore, ShareId};
use wasl_pairs::{PairError, Pairs, PairsEnv, Problem};
use wasl_store::{NewOffer, Pair, SharedStore, Store};

const SHARE: ShareId = ShareId([7; 16]);

struct Env(PathBuf);
#[async_trait::async_trait]
impl PairsEnv for Env {
    fn own_dirs(&self) -> Vec<PathBuf> {
        vec![self.0.clone()]
    }
}

struct Idle;
impl Environment for Idle {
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

/// This device, with another of the person's devices ("Laptop") offering it "Projects".
struct World {
    store: SharedStore,
    pairs: Pairs,
    engine: Engine,
    devices: Arc<Devices>,
    laptop: DeviceId,
    dir: tempfile::TempDir,
}

fn projects(with_drive: bool) -> NewOffer {
    NewOffer {
        share: SHARE.to_hex(),
        name: "Projects".into(),
        files: 1,
        bytes: 12,
        with_drive,
    }
}

fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let store = SharedStore::new(Store::open_in_memory().unwrap());
    let engine = Engine::new(
        store.clone(),
        Arc::new(Idle),
        Arc::new(SystemClock),
        EngineConfig::default(),
        None,
    );
    let data = dir.path().join("wasl-data");
    std::fs::create_dir(&data).unwrap();
    let (devices, _) = Devices::open(
        &data,
        &MemoryKeyStore::default(),
        store.clone(),
        Arc::new(|_| Err(EngineError::Other("not used".into()))),
        "Phone",
        &DeviceConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            discover: false,
            ..DeviceConfig::default()
        },
    )
    .unwrap();
    devices.set_pair_locks(engine.pair_locks());
    let key = DeviceKey::generate().unwrap();
    devices.add_member(key.public(), "Laptop", 1).unwrap();
    store
        .lock()
        .put_received_offers(&key.id().to_string(), &[projects(true)], 1)
        .unwrap();
    World {
        pairs: Pairs::new(store.clone(), Arc::new(Env(data))),
        store,
        engine,
        devices,
        laptop: key.id(),
        dir,
    }
}

impl World {
    fn path(&self, rel: &str) -> String {
        self.dir.path().join(rel).to_string_lossy().into_owned()
    }

    async fn accept(&self, wanted: Pair) -> Result<Pair, PairError> {
        self.pairs
            .accept_offer(&self.engine, &self.devices, SHARE, self.laptop, wanted)
            .await
    }

    async fn refused(&self, wanted: Pair) -> Problem {
        let before = self.saved();
        let e = self.accept(wanted).await.unwrap_err();
        assert_eq!(before, self.saved(), "a refusal changes no pair");
        match e {
            PairError::Rule(p) => p,
            other => panic!("expected a broken rule, got {other:?}"),
        }
    }

    fn saved(&self) -> Vec<Pair> {
        self.store.lock().list_pairs().unwrap()
    }

    fn save(&self, pair: &Pair) {
        self.store.lock().create_pair(pair).unwrap();
    }

    /// Shared with the laptop alone, and held.
    fn assert_narrow_and_held(&self, id: &str) {
        let s = self.store.lock();
        assert_eq!(Some(SHARE.to_hex()), s.share_id(id).unwrap());
        assert_eq!(Some(false), s.share_all_devices(id).unwrap());
        assert_eq!(vec![self.laptop.to_string()], s.share_devices(id).unwrap());
        assert!(s.get_pair(id).unwrap().unwrap().status.hold_for_preview);
        drop(s);
        assert_eq!(OfferStatus::Accepted, self.devices.offers()[0].status);
    }
}

fn drive_pair(id: &str, name: &str, root: &str) -> Pair {
    let mut p = Pair::new(id, name, root);
    p.account_id = Some("me@example.com".into());
    p.drive_folder_id = Some("folder".into());
    p
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_folder_becomes_a_devices_pair_with_no_account() {
    let w = world();
    let root = w.path("made/for it");
    let made = w.accept(Pair::new("p", " ", &root)).await.unwrap();
    assert_eq!(("Projects", Route::Devices), (made.name.as_str(), made.route));
    assert_eq!(vec![made], w.saved(), "returned as recorded");
    assert!(std::path::Path::new(&root).is_dir(), "the folder is made");
    w.assert_narrow_and_held("p");
}

/// Taken with no Google account from a device that also syncs it with Drive: it syncs with devices
/// only, and says who keeps the Drive copy, as long as that is so.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_taken_for_devices_only_says_who_keeps_the_drive_copy() {
    let w = world();
    let kept_by = || w.devices.sharing("p").unwrap().unwrap().drive_kept_by;
    let says = |with_drive: bool| {
        w.store
            .lock()
            .put_received_offers(&w.laptop.to_string(), &[projects(with_drive)], 2)
            .unwrap();
    };
    assert!(w.devices.offers()[0].with_drive, "said before it is accepted");
    let made = w.accept(Pair::new("p", "", &w.path("here"))).await.unwrap();
    assert_eq!(Route::Devices, made.route);
    assert_eq!(Some("Laptop".into()), kept_by());

    // The laptop stopped syncing it with Drive, or runs a version that doesn't say.
    says(false);
    assert_eq!(None, kept_by());
    says(true);
    assert_eq!(Some("Laptop".into()), kept_by());

    // It syncs with Drive here too.
    w.store
        .lock()
        .set_pair_route("p", Route::DriveAndDevices)
        .unwrap();
    assert_eq!(None, kept_by());
    w.store.lock().set_pair_route("p", Route::Devices).unwrap();

    // Not shared with the laptop any more: what changes here doesn't reach that copy.
    w.devices.share_with("p", false, &[]).unwrap();
    assert_eq!(None, kept_by());
    w.devices.share_with("p", false, &[w.laptop]).unwrap();
    assert_eq!(Some("Laptop".into()), kept_by());
    w.devices.remove_member(w.laptop).unwrap();
    assert_eq!(None, kept_by());
}

/// An offer the person didn't take says nothing about the folder here.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_that_took_no_offer_names_no_device_for_the_drive_copy() {
    let w = world();
    w.save(&Pair::new("mine", "Work", &w.path("work")));
    let mut s = w.store.lock();
    s.set_pair_route("mine", Route::Devices).unwrap();
    s.share_pair_with("mine", &SHARE.to_hex(), false, &[w.laptop.to_string()])
        .unwrap();
    drop(s);
    assert_eq!(None, w.devices.sharing("mine").unwrap().unwrap().drive_kept_by);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_pair_keeps_the_drive_folder_the_person_chose_with_it() {
    let w = world();
    let made = w.accept(drive_pair("p", "Mine", &w.path("here"))).await.unwrap();
    assert_eq!(("Mine", Route::DriveAndDevices), (made.name.as_str(), made.route));
    w.assert_narrow_and_held("p");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_that_has_a_pair_joins_with_its_own_options() {
    for (route, joined) in [
        (Route::Drive, Route::DriveAndDevices),
        (Route::DriveAndDevices, Route::DriveAndDevices),
        (Route::Devices, Route::Devices),
    ] {
        let w = world();
        let mut mine = drive_pair("mine", "Work", &w.path("work"));
        mine.route = route;
        mine.interval_minutes = 77;
        // An approval from before the offer doesn't cover what the laptop brings.
        mine.status.approve_once = true;
        w.save(&mine);
        // The same folder, written another way.
        let wanted = Pair::new("new", "Other name", &format!("{}/", w.path("work")));
        let got = w.accept(wanted).await.unwrap();
        mine.route = joined;
        mine.status.hold_for_preview = true;
        mine.status.approve_once = false;
        assert_eq!(mine, got);
        assert_eq!(vec![mine], w.saved(), "joined, not made again");
        w.assert_narrow_and_held("mine");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_pair_rules_hold_for_an_accepted_folder() {
    let w = world();
    w.save(&drive_pair("mine", "Work", &w.path("work")));
    for root in ["work/inside", ""] {
        let p = w.refused(Pair::new("p", "", &w.path(root))).await;
        // The folder around everything is around Wasl's own data too, which is said first.
        assert!(
            matches!(&p, Problem::Overlaps { pair, .. } if pair == "Work")
                || (root.is_empty() && matches!(p, Problem::OwnData { .. })),
            "{root}: {p:?}"
        );
    }
    assert!(!w.dir.path().join("work").exists(), "a refused folder isn't made");
    std::fs::write(w.dir.path().join("a file"), b"x").unwrap();
    let p = w.refused(Pair::new("p", "", &w.path("a file/in it"))).await;
    assert!(matches!(p, Problem::CantUseFolder { .. }), "{p:?}");
    assert_eq!("refused.cant_use_folder", p.key());
    assert_eq!(Problem::NoFolder, w.refused(Pair::new("p", "", "")).await);
    assert_eq!(OfferStatus::New, w.devices.offers()[0].status, "still offered");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pair_shared_with_others_is_never_re_keyed() {
    let w = world();
    w.save(&drive_pair("mine", "Work", &w.path("work")));
    w.store.lock().set_share_id("mine", "cc").unwrap();
    assert_eq!(
        Problem::OfferShared { pair: "Work".into() },
        w.refused(Pair::new("p", "", &w.path("work"))).await
    );
    assert_eq!(Some("cc".into()), w.store.lock().share_id("mine").unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_offer_is_accepted_once_and_only_while_it_is_made() {
    let w = world();
    w.accept(Pair::new("p", "", &w.path("one"))).await.unwrap();
    assert_eq!(
        Problem::OfferSynced {
            pair: "Projects".into()
        },
        w.refused(Pair::new("q", "", &w.path("two"))).await
    );

    let w = world();
    w.store
        .lock()
        .put_received_offers(&w.laptop.to_string(), &[], 2)
        .unwrap();
    assert_eq!(
        Problem::OfferGone,
        w.refused(Pair::new("p", "", &w.path("one"))).await
    );
}

/// An app that makes the pair first may ask again when it lost the first answer.
#[tokio::test(flavor = "multi_thread")]
async fn joining_the_same_offer_again_changes_nothing() {
    let w = world();
    w.save(&drive_pair("mine", "Work", &w.path("work")));
    let join = || {
        w.pairs
            .join_offer(&w.engine, &w.devices, SHARE, w.laptop, "mine")
            .unwrap()
    };
    join();
    // Started from its preview since.
    let mut started = w.saved().remove(0);
    started.status.hold_for_preview = false;
    w.store.lock().set_pair_status("mine", &started.status).unwrap();
    assert_eq!(started, join());
    assert_eq!(vec![started], w.saved(), "not held again");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pair_that_syncs_right_now_is_not_joined() {
    let w = world();
    w.save(&drive_pair("mine", "Work", &w.path("work")));
    let running = w.engine.pair_locks().try_acquire("mine").unwrap();
    assert_eq!(
        Problem::OfferSyncing { pair: "Work".into() },
        w.refused(Pair::new("p", "", &w.path("work"))).await
    );
    drop(running);
    w.accept(Pair::new("p", "", &w.path("work"))).await.unwrap();
    w.assert_narrow_and_held("mine");
}

/// A device run that passed the hold check and then waited for the pair's lock must see a hold an
/// accepted offer set while it waited.
#[tokio::test(flavor = "multi_thread")]
async fn a_device_run_that_waited_its_turn_sees_the_new_hold() {
    let w = world();
    let mut mine = drive_pair("mine", "Work", &w.path("work"));
    mine.route = Route::DriveAndDevices;
    w.save(&mine);
    let running = w.engine.pair_locks().try_acquire("mine").unwrap();
    let run = w.devices.sync_pair(&mine, Trigger::Manual);
    tokio::pin!(run);
    // Polled once, so it is waiting for the lock.
    assert!(futures_pending(&mut run).await);
    w.store
        .lock()
        .accept_received_share("mine", &SHARE.to_hex(), &w.laptop.to_string(), None)
        .unwrap();
    drop(running);
    let r = run.await;
    assert_eq!(
        (RunStatus::Skipped, Some(HOLD_MESSAGE)),
        (r.status, r.message.as_deref())
    );
}

async fn futures_pending<F: Future>(f: &mut std::pin::Pin<&mut F>) -> bool {
    std::future::poll_fn(|cx| std::task::Poll::Ready(f.as_mut().poll(cx).is_pending())).await
}
