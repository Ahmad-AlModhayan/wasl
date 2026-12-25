//! Device sync through the phone's binding: two phones (in process) pair with a code and sync a
//! shared pair; the key goes through the platform's key store.

use std::sync::{Arc, Mutex};
use std::time::Duration;
use wasl_core::conditions::{Blocker, DeviceState};
use wasl_core::{Route, RunStatus};
use wasl_engine::Trigger;
use wasl_mobile::{
    DeviceEvents, DeviceKeyStore, DevicesInit, EngineInit, Platform, SafBridge, TokenSource, WaslDevices,
    WaslEngine, WaslError,
};
use wasl_store::Pair;

struct Tokens;
impl TokenSource for Tokens {
    fn access_token(&self, _account: String) -> Result<String, WaslError> {
        Ok("tok".into())
    }
    fn invalidate(&self, _account: String) {}
}

/// A phone on Wi-Fi, or on mobile data.
#[derive(Default)]
struct Device {
    mobile_data: std::sync::atomic::AtomicBool,
}
impl Platform for Device {
    fn device_state(&self) -> DeviceState {
        let mobile = self.mobile_data.load(std::sync::atomic::Ordering::SeqCst);
        DeviceState {
            wifi: !mobile,
            metered: mobile,
            ..DeviceState::unrestricted()
        }
    }
    fn saf(&self) -> Option<Arc<dyn SafBridge>> {
        None
    }
    fn vault_access(&self, _vault_id: String) -> Option<wasl_mobile::VaultAccess> {
        None
    }
}

#[derive(Default)]
struct Keys(Mutex<Option<Vec<u8>>>);
impl DeviceKeyStore for Keys {
    fn load(&self) -> Result<Option<Vec<u8>>, WaslError> {
        Ok(self.0.lock().unwrap().clone())
    }
    fn save(&self, seed: Vec<u8>) -> Result<(), WaslError> {
        *self.0.lock().unwrap() = Some(seed);
        Ok(())
    }
}

#[derive(Default)]
struct Events(Mutex<Vec<String>>);
impl DeviceEvents for Events {
    fn changed(&self) {}
    fn pair_changed(&self, pair_id: String) {
        self.0.lock().unwrap().push(pair_id);
    }
}

struct Phone {
    devices: Arc<WaslDevices>,
    engine: Arc<WaslEngine>,
    keys: Arc<Keys>,
    platform: Arc<Device>,
    root: std::path::PathBuf,
    events: Arc<Events>,
    _dir: tempfile::TempDir,
}

async fn phone(name: &str) -> Phone {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("Shared");
    std::fs::create_dir_all(&root).unwrap();
    let platform = Arc::new(Device::default());
    let engine = WaslEngine::new(
        EngineInit {
            db_path: dir.path().join("wasl.db").to_string_lossy().into_owned(),
            bin_dir: dir.path().join("bin").to_string_lossy().into_owned(),
            staging_dir: dir.path().join("staging").to_string_lossy().into_owned(),
            device_name: name.into(),
            drive_base_url: Some("http://127.0.0.1:9/drive/v3".into()),
            drive_upload_url: Some("http://127.0.0.1:9/upload/drive/v3".into()),
        },
        Arc::new(Tokens),
        platform.clone(),
        None,
    )
    .unwrap();
    let mut pair = Pair::new("p", "Shared", root.to_str().unwrap());
    pair.route = Route::Devices;
    engine.create_pair(pair).unwrap();
    // A new pair waits for its preview (ADR-0001); these phones have started theirs.
    engine
        .set_pair_flags("p".into(), None, None, Some(false))
        .unwrap();
    let keys = Arc::new(Keys::default());
    let events = Arc::new(Events::default());
    let devices = WaslDevices::open(
        engine.clone(),
        DevicesInit {
            data_dir: dir.path().to_string_lossy().into_owned(),
            device_name: name.into(),
            port: 0,
            bind_address: Some("127.0.0.1".into()),
            discover: false,
        },
        keys.clone(),
        events.clone(),
    )
    .await
    .unwrap();
    Phone {
        devices,
        engine,
        keys,
        platform,
        root,
        events,
        _dir: dir,
    }
}

async fn until(p: &Phone, stage: wasl_devices::PairingStage) -> wasl_devices::PairingStatus {
    for _ in 0..200 {
        let s = p.devices.pairing_status();
        if s.stage == stage || s.stage == wasl_devices::PairingStage::Failed {
            return s;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("never reached {stage:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn two_phones_pair_share_and_sync_through_the_binding() {
    use wasl_devices::PairingStage::*;
    let (a, b) = (phone("Pixel").await, phone("Galaxy").await);
    assert_eq!(
        32,
        a.keys.0.lock().unwrap().as_ref().unwrap().len(),
        "the seed went to the key store"
    );

    // The app calls from its own threads, outside any runtime.
    let inviter = a.devices.clone();
    let code = std::thread::spawn(move || inviter.invite().unwrap().code.unwrap())
        .join()
        .unwrap();
    b.devices.join(code).unwrap();
    assert_eq!(Confirm, until(&a, Confirm).await.stage);
    assert_eq!(Confirm, until(&b, Confirm).await.stage);
    a.devices.confirm_pairing(true).unwrap();
    b.devices.confirm_pairing(true).unwrap();
    assert_eq!(Paired, until(&a, Paired).await.stage);
    assert_eq!(Paired, until(&b, Paired).await.stage);
    assert_eq!(2, a.devices.info().devices.len());

    let share = a.devices.share_pair("p".into(), None).unwrap();
    assert_eq!(
        share,
        b.devices.share_pair("p".into(), Some(share.clone())).unwrap()
    );
    let addr = a.devices.info().listen.unwrap();
    b.devices.connect(addr).await.unwrap();
    let b_addr = b.devices.info().listen.unwrap();
    a.devices.connect(b_addr).await.unwrap();
    assert!(
        a.devices
            .info()
            .devices
            .iter()
            .any(|d| d.connected && d.path.is_some())
    );
    for _ in 0..100 {
        if a.devices.info().devices.iter().all(|d| d.kind.is_some()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let kinds: Vec<_> = a.devices.info().devices.iter().map(|d| d.kind).collect();
    assert_eq!(vec![Some(wasl_proto::DeviceKind::Phone); 2], kinds);

    std::fs::write(a.root.join("photo.jpg"), b"pixels").unwrap();
    let r = a.devices.sync_pair("p".into()).await.unwrap();
    assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
    for _ in 0..100 {
        if !b.events.0.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(vec!["p".to_string()], *b.events.0.lock().unwrap(), "B was told");
    // On mobile data only the person's own Sync now goes on; the folder keeps to Wi-Fi by default.
    b.platform
        .mobile_data
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let held = b
        .devices
        .sync_pair_as("p".into(), Trigger::Instant)
        .await
        .unwrap();
    assert_eq!(RunStatus::Skipped, held.status, "{held:?}");
    assert_eq!(Some(Blocker::WaitingForWifi), held.blocker);
    b.engine.set_paused("p".into(), true, None).unwrap();
    let paused = b
        .devices
        .sync_pair_as("p".into(), Trigger::Instant)
        .await
        .unwrap();
    assert_eq!(None, paused.blocker, "paused by the person: {paused:?}");
    assert_eq!(RunStatus::Skipped, paused.status);
    b.engine.set_paused("p".into(), false, None).unwrap();
    let run = b.engine.run_pair("p".into(), Trigger::Instant).await;
    assert_eq!(Some(Blocker::WaitingForWifi), run.devices.unwrap().blocker);
    assert!(!b.root.join("photo.jpg").exists());
    let status = b.engine.folder_statuses(wasl_proto::Lang::En).unwrap().remove(0);
    assert_eq!(wasl_proto::FolderState::Waiting, status.state, "{status:?}");
    assert_eq!(Some(Blocker::WaitingForWifi), status.blocker);
    b.devices.sync_pair("p".into()).await.unwrap();
    assert_eq!(
        b"pixels".to_vec(),
        std::fs::read(b.root.join("photo.jpg")).unwrap()
    );
    // A folder with no Drive says how much is in it too.
    assert_eq!(1, b.engine.baseline_file_count("p".into()).unwrap());
    assert_eq!(Some(6), b.engine.folder_bytes("p".into()).unwrap());
    assert!(!b.engine.is_running("p".into()) && b.engine.progress("p".into()).is_none());

    a.devices.shutdown();
    b.devices.shutdown();
}

/// Two phones paired with a code, connected both ways.
async fn paired() -> (Phone, Phone) {
    use wasl_devices::PairingStage::*;
    let (a, b) = (phone("Pixel").await, phone("Galaxy").await);
    let code = a.devices.invite().unwrap().code.unwrap();
    b.devices.join(code).unwrap();
    assert_eq!(Confirm, until(&a, Confirm).await.stage);
    assert_eq!(Confirm, until(&b, Confirm).await.stage);
    a.devices.confirm_pairing(true).unwrap();
    b.devices.confirm_pairing(true).unwrap();
    assert_eq!(Paired, until(&a, Paired).await.stage);
    assert_eq!(Paired, until(&b, Paired).await.stage);
    b.devices.connect(a.devices.info().listen.unwrap()).await.unwrap();
    a.devices.connect(b.devices.info().listen.unwrap()).await.unwrap();
    (a, b)
}

#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::result_large_err)]
async fn a_renamed_phone_is_renamed_on_the_other_one() {
    let (a, b) = paired().await;
    let id = a
        .devices
        .info()
        .devices
        .into_iter()
        .find(|d| d.this_device)
        .unwrap()
        .id;
    // The app calls from its own threads, outside any runtime.
    let engine = a.engine.clone();
    std::thread::spawn(move || engine.set_device_name("هاتف العمل".into(), wasl_proto::Lang::En))
        .join()
        .unwrap()
        .unwrap();
    for _ in 0..200 {
        if b.devices
            .info()
            .devices
            .iter()
            .any(|d| d.id == id && d.name == "هاتف العمل")
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the other phone never heard the new name");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_is_offered_and_accepted_through_the_binding() {
    // docs/INTRODUCTIONS.md §3.3, the way the app does it.
    let (a, b) = paired().await;
    assert!(
        a.devices.info().devices.iter().all(|d| d.known) && b.devices.info().devices.iter().all(|d| d.known),
        "paired phones know each other"
    );
    let b_id = b
        .devices
        .info()
        .devices
        .into_iter()
        .find(|d| d.this_device)
        .unwrap()
        .id;
    std::fs::write(a.root.join("photo.jpg"), b"pixels").unwrap();
    let with_b = || {
        a.devices
            .share_pair_with("p".into(), None, false, vec![b_id.clone()])
            .unwrap()
    };
    let share = with_b();
    a.devices.sync_pair("p".into()).await.unwrap(); // indexes it
    assert_eq!(share, with_b(), "shared already: it keeps its code");
    let sharing = a.devices.sharing("p".into()).unwrap().unwrap();
    assert_eq!((false, vec![b_id]), (sharing.all_devices, sharing.devices));

    let mut offers = Vec::new();
    for _ in 0..200 {
        offers = b.devices.offers();
        if !offers.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(1, offers.len(), "B is offered the folder");
    let o = offers.remove(0);
    assert_eq!(
        (share.as_str(), "Shared", "Pixel", 1, 6),
        (
            o.share.as_str(),
            o.name.as_str(),
            o.from_name.as_str(),
            o.files,
            o.bytes
        )
    );

    let here = b.root.parent().unwrap().join("From Pixel");
    std::fs::create_dir_all(&here).unwrap();
    // An older app's way: it makes the pair, then accepts the offer for it.
    let mut pair = Pair::new("accepted", &o.name, here.to_str().unwrap());
    pair.route = Route::Drive;
    pair.drive_folder_id = Some("drive-folder".into());
    pair.account_id = Some("me@example.com".into());
    b.engine.create_pair(pair).unwrap();
    assert!(
        b.devices
            .accept_offer("accepted".into(), "00".repeat(16), o.from_device.clone())
            .is_err(),
        "only a share that device offers"
    );
    b.devices
        .accept_offer("accepted".into(), o.share.clone(), o.from_device.clone())
        .unwrap();
    // Shared with the offering phone only, never widened to all devices.
    let sharing = b.devices.sharing("accepted".into()).unwrap().unwrap();
    assert_eq!(
        (o.share.clone(), false, vec![o.from_device.clone()]),
        (sharing.share, sharing.all_devices, sharing.devices)
    );
    assert_eq!(wasl_devices::OfferStatus::Accepted, b.devices.offers()[0].status);
    let route = b.engine.pair("accepted".into()).unwrap().unwrap().route;
    assert_eq!(
        Route::DriveAndDevices,
        route,
        "a Drive pair now syncs with devices too"
    );
    // Held for its first preview, as the app saves every new pair: nothing comes from the other
    // phone before the person starts it (review of #28: the files arrived before the preview).
    b.engine
        .set_pair_flags("accepted".into(), None, None, Some(true))
        .unwrap();
    let held = b.devices.sync_pair("accepted".into()).await.unwrap();
    assert_eq!(RunStatus::Skipped, held.status, "{:?}", held.message);
    assert!(!here.join("photo.jpg").exists(), "nothing before the preview");
    // Started from the preview (the app approves once, then syncs).
    b.engine
        .set_pair_flags("accepted".into(), Some(true), None, None)
        .unwrap();
    let r = b.devices.sync_pair("accepted".into()).await.unwrap();
    assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
    assert_eq!(b"pixels".to_vec(), std::fs::read(here.join("photo.jpg")).unwrap());
    assert!(
        b.engine
            .pair("accepted".into())
            .unwrap()
            .unwrap()
            .status
            .approve_once,
        "a Drive-and-devices pair's approval is left for its Drive run"
    );

    a.devices.shutdown();
    b.devices.shutdown();
}

/// The phone accepts with the desktop's one call, needing no Google account, and a refusal is typed
/// in the person's language.
#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::result_large_err)] // the binding's own error
async fn a_phone_with_no_account_accepts_an_offer_with_one_call() {
    use wasl_mobile::PairRuleError;
    use wasl_proto::Lang;
    let (a, b) = paired().await;
    let b_id = b.devices.info().devices.into_iter().find(|d| d.this_device);
    std::fs::write(a.root.join("photo.jpg"), b"pixels").unwrap();
    let share = a.devices.share_pair("p".into(), None).unwrap();
    a.devices.sync_pair("p".into()).await.unwrap(); // indexes it
    a.devices
        .share_with("p".into(), false, vec![b_id.unwrap().id])
        .unwrap();
    for _ in 0..200 {
        if !b.devices.offers().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let from = b.devices.offers().remove(0).from_device;
    let accept = |id: &str, root: &std::path::Path| {
        b.devices.accept_offer_as(
            share.clone(),
            from.clone(),
            Pair::new(id, "", root.to_str().unwrap()),
            Lang::Ar,
        )
    };
    let refusal = |r: Result<Pair, PairRuleError>| match r {
        Err(PairRuleError::Refused { words }) => words,
        other => panic!("expected a typed refusal: {other:?}"),
    };
    let overlaps = refusal(accept("inside", &b.root.join("inside")));
    assert_eq!("pair.overlaps", overlaps.key);

    let here = b.root.parent().unwrap().join("From Pixel");
    let made = accept("accepted", &here).unwrap();
    assert_eq!(
        ("Shared", Route::Devices, None, true),
        (
            made.name.as_str(),
            made.route,
            made.account_id.clone(),
            made.status.hold_for_preview
        )
    );
    assert_eq!(Some(made), b.engine.pair("accepted".into()).unwrap());
    let sharing = b.devices.sharing("accepted".into()).unwrap().unwrap();
    assert_eq!(
        (false, vec![from.clone()]),
        (sharing.all_devices, sharing.devices)
    );
    let again = refusal(accept("again", &b.root.parent().unwrap().join("Again")));
    assert_eq!("pair.offer_synced", again.key);
    assert!(again.text.contains("Shared"), "{}", again.text);

    // Nothing before the preview; everything once it is started.
    let held = b.devices.sync_pair("accepted".into()).await.unwrap();
    assert_eq!(RunStatus::Skipped, held.status, "{:?}", held.message);
    assert!(!here.join("photo.jpg").exists());
    b.engine
        .set_pair_flags("accepted".into(), Some(true), None, None)
        .unwrap();
    let r = b.devices.sync_pair("accepted".into()).await.unwrap();
    assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
    assert_eq!(b"pixels".to_vec(), std::fs::read(here.join("photo.jpg")).unwrap());
    a.devices.shutdown();
    b.devices.shutdown();
}

/// Records what the app is told about folder statuses.
#[derive(Default)]
struct Told(Mutex<Vec<wasl_proto::FolderStatus>>);
impl wasl_mobile::StatusSink for Told {
    fn on_folder_status(&self, _pair_id: String, status: wasl_proto::FolderStatus) {
        self.0.lock().unwrap().push(status);
    }
}

/// Issue #32 through the binding: a folder shared with a device that went away says which device
/// it waits for, the app is told, and the device list carries the same state and key.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_waits_for_a_device_that_went_away_and_the_app_is_told() {
    use wasl_proto::{DevicePresence, FolderState, Lang, WaitReason};
    let (a, b) = paired().await;
    let share = a.devices.share_pair("p".into(), None).unwrap();
    b.devices.share_pair("p".into(), Some(share)).unwrap();
    std::fs::write(a.root.join("photo.jpg"), b"pixels").unwrap();
    let r = a.devices.sync_pair("p".into()).await.unwrap();
    assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);

    // B is online: the folder is up to date, and B is listed as online.
    let told = Arc::new(Told::default());
    let now = a.engine.watch_status(Lang::En, told.clone()).unwrap();
    assert_eq!(FolderState::Synced, now[0].state, "{:?}", now[0]);
    assert_eq!(1, now[0].peers.len());
    let list = a.devices.device_statuses(Lang::En);
    let b_row = list.iter().find(|d| !d.this_device).unwrap();
    assert_eq!(
        (DevicePresence::Online, "device.online"),
        (b_row.state, b_row.words.key.as_str())
    );

    // B goes away: the folder waits for it by name, and the app is told once.
    b.devices.shutdown();
    for _ in 0..100 {
        if told
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|s| s.wait == Some(WaitReason::Device))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let calls = told.0.lock().unwrap().clone();
    let last = calls.last().expect("the app is told when the device goes");
    assert_eq!(
        (
            FolderState::Waiting,
            Some(WaitReason::Device),
            "folder.waiting_device"
        ),
        (last.state, last.wait, last.words.key.as_str()),
        "{last:?}"
    );
    assert_eq!("Shared will sync when Galaxy is back online.", last.words.text);
    assert_eq!(Some("Galaxy"), last.words.values.device.as_deref());
    assert_eq!(last, &a.engine.folder_statuses(Lang::En).unwrap()[0]);

    // The same device row and the same folder in Arabic, with the same keys.
    let row = a.devices.device_statuses(Lang::En);
    let b_row = row.iter().find(|d| !d.this_device).unwrap();
    assert_eq!(DevicePresence::LastSeen, b_row.state);
    assert_eq!("Last seen a moment ago", b_row.words.text);
    let ar = a.devices.device_statuses(Lang::Ar);
    let b_ar = ar.iter().find(|d| !d.this_device).unwrap();
    assert_eq!(
        (&b_row.words.key, &b_row.words.values),
        (&b_ar.words.key, &b_ar.words.values)
    );
    assert_eq!("آخر ظهور قبل لحظات", b_ar.words.text);
    let folder_ar = &a.engine.folder_statuses(Lang::Ar).unwrap()[0];
    assert_eq!("folder.waiting_device", folder_ar.words.key);
    assert!(
        folder_ar.words.text.contains("Galaxy"),
        "{}",
        folder_ar.words.text
    );

    a.engine.unwatch_status();
    a.devices.shutdown();
}

/// Answers nothing: a device here only to be dialled.
struct Nothing;

#[async_trait::async_trait]
impl wasl_net::PeerService for Nothing {
    async fn shared(&self, _: wasl_net::DeviceId) -> Vec<wasl_net::ShareId> {
        Vec::new()
    }
    async fn changes_since(
        &self,
        _: wasl_net::DeviceId,
        _: wasl_net::ShareId,
        _: u64,
        _: usize,
    ) -> wasl_net::PeerResult<wasl_net::IndexPage> {
        Err(wasl_net::PeerError::NotShared)
    }
    async fn chunk_list(
        &self,
        _: wasl_net::DeviceId,
        _: wasl_net::ShareId,
        _: &str,
        _: wasl_chunk::Hash,
    ) -> wasl_net::PeerResult<wasl_chunk::ChunkList> {
        Err(wasl_net::PeerError::NotShared)
    }
    async fn chunk(
        &self,
        _: wasl_net::DeviceId,
        _: wasl_net::ShareId,
        _: wasl_chunk::Hash,
    ) -> wasl_net::PeerResult<Vec<u8>> {
        Err(wasl_net::PeerError::NotShared)
    }
    async fn notify(&self, _: wasl_net::DeviceId, _: wasl_net::ShareId, _: u64) {}
}

/// wasl#36: a device that needs an update reaches the app typed, with the same words as the
/// desktop; the old `connect` still answers with a plain network failure.
#[tokio::test(flavor = "multi_thread")]
async fn a_device_needing_an_update_comes_back_typed_through_the_binding() {
    use wasl_devices::PairingStage::*;
    use wasl_mobile::ConnectError;
    use wasl_net::proto::VersionRange;
    use wasl_proto::{Lang, UpdateSide};

    let (a, b) = (phone("Pixel").await, phone("Galaxy").await);
    let inviter = a.devices.clone();
    let code = std::thread::spawn(move || inviter.invite().unwrap().code.unwrap())
        .join()
        .unwrap();
    b.devices.join(code).unwrap();
    assert_eq!(Confirm, until(&a, Confirm).await.stage);
    assert_eq!(Confirm, until(&b, Confirm).await.stage);
    a.devices.confirm_pairing(true).unwrap();
    b.devices.confirm_pairing(true).unwrap();
    assert_eq!(Paired, until(&a, Paired).await.stage);
    let b_id = b
        .devices
        .info()
        .devices
        .iter()
        .find(|d| d.this_device)
        .unwrap()
        .id
        .clone();
    b.devices.shutdown();

    // The Galaxy again, as it would be after a Wasl update (or before one): the same key, another
    // protocol range.
    let seed: [u8; 32] = b.keys.0.lock().unwrap().clone().unwrap().try_into().unwrap();
    let serve = |range: VersionRange| {
        let ep = wasl_net::Endpoint::bind(
            "127.0.0.1:0".parse().unwrap(),
            &wasl_net::DeviceKey::from_seed(&seed),
            Arc::new(|_: &[u8; 32]| true),
        )
        .unwrap()
        .with_protocol_range(range);
        ep.serve(Arc::new(Nothing));
        ep
    };

    let newer = serve(VersionRange { min: 2, max: 3 });
    let addr = newer.local_addr().unwrap().to_string();
    let Err(ConnectError::NeedsUpdate { update }) = a.devices.connect_typed(addr.clone(), Lang::En).await
    else {
        panic!("a typed reason");
    };
    assert_eq!(UpdateSide::This, update.behind);
    assert_eq!(b_id, update.device);
    assert_eq!(Some("Galaxy"), update.name.as_deref());
    assert_eq!("device.this_needs_update", update.words.key);
    assert_eq!(
        "This device needs an update to sync with Galaxy. Update Wasl on this device.",
        update.words.text
    );
    let Err(ConnectError::NeedsUpdate { update }) = a.devices.connect_typed(addr.clone(), Lang::Ar).await
    else {
        panic!("a typed reason");
    };
    assert!(update.words.text.contains("Galaxy"), "{}", update.words.text);
    assert_ne!(
        "This device needs an update to sync with Galaxy. Update Wasl on this device.", update.words.text,
        "in Arabic"
    );
    // The call from before keeps answering with a plain network failure.
    assert!(matches!(
        a.devices.connect(addr).await,
        Err(WaslError::Network { .. })
    ));

    let older = serve(VersionRange { min: 0, max: 0 });
    let Err(ConnectError::NeedsUpdate { update }) = a
        .devices
        .connect_typed(older.local_addr().unwrap().to_string(), Lang::En)
        .await
    else {
        panic!("a typed reason");
    };
    assert_eq!(UpdateSide::Peer, update.behind);
    assert_eq!("device.peer_needs_update", update.words.key);

    // Any other failure stays a plain one: here a device that is not in the group (a closed port
    // would wait out a handshake timeout instead).
    let stranger = wasl_net::Endpoint::bind(
        "127.0.0.1:0".parse().unwrap(),
        &wasl_net::DeviceKey::from_seed(&[99; 32]),
        Arc::new(|_: &[u8; 32]| true),
    )
    .unwrap();
    stranger.serve(Arc::new(Nothing));
    assert!(matches!(
        a.devices
            .connect_typed(stranger.local_addr().unwrap().to_string(), Lang::En)
            .await,
        Err(ConnectError::Failed { .. })
    ));

    // The Galaxy where it was last reached, and then another key there: it was reset. The old
    // entry is named, and once it is removed the same refusal is a plain one again.
    let galaxy = serve(VersionRange::CURRENT);
    let at = galaxy.local_addr().unwrap();
    assert_eq!(
        b_id,
        a.devices.connect_typed(at.to_string(), Lang::En).await.unwrap()
    );
    galaxy.close();
    let galaxy_away = || {
        let info = a.devices.info();
        info.devices.iter().any(|d| d.id == b_id && !d.connected)
    };
    let reset = loop {
        let key = wasl_net::DeviceKey::from_seed(&[98; 32]);
        match wasl_net::Endpoint::bind(at, &key, Arc::new(|_: &[u8; 32]| true)) {
            Ok(ep) if galaxy_away() => break ep,
            _ => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
        }
    };
    reset.serve(Arc::new(Nothing));
    let Err(ConnectError::WasReset { reset: r }) = a.devices.connect_typed(at.to_string(), Lang::Ar).await
    else {
        panic!("a typed reason");
    };
    assert_eq!((b_id.as_str(), "Galaxy"), (r.device.as_str(), r.name.as_str()));
    assert_eq!("أُعيد ضبط Galaxy. أضِفه من جديد.", r.words.text);
    a.devices.remove_device(r.device).unwrap();
    assert!(matches!(
        a.devices.connect_typed(at.to_string(), Lang::En).await,
        Err(ConnectError::Failed { .. })
    ));
    a.devices.shutdown();
}

#[allow(clippy::result_large_err)]
#[tokio::test(flavor = "multi_thread")]
async fn a_code_for_one_way_is_refused_with_words_when_that_way_is_not_there() {
    let a = phone("Pixel").await;
    let ask = |by: &str, lang| {
        let (d, by) = (a.devices.clone(), by.to_owned());
        std::thread::spawn(move || d.invite_by(by.into(), lang))
            .join()
            .unwrap()
    };
    let wasl_mobile::InviteError::Refused { words } = ask("my desk", wasl_proto::Lang::Ar).unwrap_err();
    assert_eq!("pair.bad_address", words.key);
    assert!(words.text.contains("ليس"), "{}", words.text);
    let made = ask("127.0.0.1", wasl_proto::Lang::En).unwrap();
    assert_eq!("127.0.0.1", made.find_by.as_str());
    assert!(made.code.is_some());
}

/// Two calls at once on a folder that isn't shared yet: both return the code it has.
#[tokio::test(flavor = "multi_thread")]
async fn two_calls_at_once_give_the_code_the_folder_has() {
    let a = phone("Phone").await;
    for _ in 0..50 {
        let calls: Vec<_> = (0..2)
            .map(|_| {
                let d = a.devices.clone();
                std::thread::spawn(move || d.share_pair_with("p".into(), None, false, vec![]).unwrap())
            })
            .collect();
        let codes: Vec<String> = calls.into_iter().map(|c| c.join().unwrap()).collect();
        let now = a.devices.share_pair("p".into(), None).unwrap();
        assert_eq!(vec![now.clone(), now], codes);
        a.devices.unshare_pair("p".into()).unwrap();
    }
}
