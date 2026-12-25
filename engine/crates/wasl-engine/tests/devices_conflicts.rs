//! A file changed on two devices is kept twice, and says so: the conflict waits for the person where
//! the copy was made, like one with Drive, and goes by itself when one of the two files goes.

use std::path::PathBuf;
use std::sync::Arc;

use wasl_core::Route;
use wasl_core::conditions::DeviceState;
use wasl_engine::fault::{FaultPlan, Point};
use wasl_engine::{ConflictChoice, DeviceService, DeviceSync, Engine, EngineConfig, Environment, Remote};
use wasl_fs::{LocalFs, StdFs};
use wasl_net::{DeviceKey, LocalLink, PeerService, ShareId};
use wasl_store::{ConflictRecord, Pair, SharedStore, Store};

const SHARE: ShareId = ShareId([9; 16]);

struct Folder(PathBuf, PathBuf);

impl Environment for Folder {
    fn local_fs(&self, _: &Pair) -> wasl_engine::Result<Arc<dyn LocalFs>> {
        Ok(Arc::new(StdFs::new(&self.0, &self.1)))
    }
    fn remote(&self, _: &Pair) -> wasl_engine::Result<Arc<dyn Remote>> {
        unreachable!("nothing here is on Drive")
    }
    fn device_state(&self) -> DeviceState {
        DeviceState::unrestricted()
    }
}

struct Device {
    key: DeviceKey,
    root: PathBuf,
    store: SharedStore,
    sync: DeviceSync,
    service: Arc<DeviceService>,
    engine: Engine,
    fs: Arc<dyn LocalFs>,
    _dir: tempfile::TempDir,
}

impl Device {
    fn new(n: u8) -> Device {
        let dir = tempfile::tempdir().unwrap();
        let (root, bin) = (dir.path().join("folder"), dir.path().join("bin"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        let store = SharedStore::new(Store::open_in_memory().unwrap());
        let mut pair = Pair::new("p", "Shared", root.to_str().unwrap());
        pair.route = Route::Devices;
        store.lock().create_pair(&pair).unwrap();
        store.lock().set_share_id("p", &SHARE.to_hex()).unwrap();
        for seed in 1..=4u8 {
            let id = DeviceKey::from_seed(&[seed; 32]).id().to_string();
            store.lock().set_device_known(&id, true).unwrap();
        }
        let fs: Arc<dyn LocalFs> = Arc::new(StdFs::new(&root, &bin));
        let key = DeviceKey::from_seed(&[n; 32]);
        let clock = Arc::new(wasl_engine::SystemClock);
        let sync = DeviceSync::new(store.clone(), fs.clone(), pair, SHARE, key.id(), clock.clone())
            .with_other_device(Some("Phone".into()));
        let open = fs.clone();
        let service = Arc::new(DeviceService::new(
            store.clone(),
            move |_| Ok(open.clone()),
            |_, _, _| {},
        ));
        let engine = Engine::new(
            store.clone(),
            Arc::new(Folder(root.clone(), bin)),
            clock,
            EngineConfig::default(),
            None,
        );
        Device {
            key,
            root,
            store,
            sync,
            service,
            engine,
            fs,
            _dir: dir,
        }
    }

    /// The app was closed and starts again, and is closed once more where `fault` says.
    fn restart(&mut self, fault: Option<Arc<FaultPlan>>) {
        let pair = self.store.lock().get_pair("p").unwrap().unwrap();
        let clock = Arc::new(wasl_engine::SystemClock);
        let sync = DeviceSync::new(
            self.store.clone(),
            self.fs.clone(),
            pair,
            SHARE,
            self.key.id(),
            clock,
        );
        self.sync = match fault {
            Some(fault) => sync.with_fault(fault),
            None => sync,
        };
    }

    /// Writes `f.txt` with a fixed time, so which edit wins is known.
    fn write(&self, text: &str, secs: i64) {
        std::fs::write(self.root.join("f.txt"), text).unwrap();
        let t = filetime::FileTime::from_unix_time(1_800_000_000 + secs, 0);
        filetime::set_file_mtime(self.root.join("f.txt"), t).unwrap();
    }

    async fn pull(&self, from: &Device) {
        self.sync.scan().await.unwrap();
        let link = LocalLink::new(
            self.key.id(),
            from.key.id(),
            from.service.clone() as Arc<dyn PeerService>,
        );
        self.sync.pull(&link).await.unwrap();
    }

    fn open(&self) -> Vec<ConflictRecord> {
        self.store.lock().open_conflicts(Some("p")).unwrap()
    }

    /// The files of the folder with what is in them.
    fn files(&self) -> Vec<(String, String)> {
        let mut all: Vec<_> = std::fs::read_dir(&self.root)
            .unwrap()
            .map(|e| e.unwrap().path())
            .map(|p| {
                let name = p.file_name().unwrap().to_str().unwrap().to_owned();
                (name, std::fs::read_to_string(p).unwrap())
            })
            .collect();
        all.sort();
        all
    }
}

/// A and B hold `f.txt`, both change it while apart, and B's change is the later one: A keeps its own
/// as a copy. Then each has synced with the other.
async fn two_edits(a: &Device, b: &Device) {
    a.write("base", 0);
    a.sync.scan().await.unwrap();
    b.pull(a).await;
    a.write("from a", 100);
    b.write("from b", 160);
    b.sync.scan().await.unwrap();
    a.pull(b).await;
    b.pull(a).await;
}

fn copy(c: &ConflictRecord) -> String {
    c.local_copy_rel.clone().expect("a copy")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_changed_on_two_devices_waits_for_a_choice_where_the_copy_was_made() {
    let (a, b) = (Device::new(1), Device::new(2));
    two_edits(&a, &b).await;
    assert_eq!(2, a.files().len());
    assert_eq!(a.files(), b.files());

    let open = a.open();
    assert_eq!(1, open.len(), "{open:?}");
    let copy = copy(&open[0]);
    assert_eq!("f.txt", open[0].key);
    assert_eq!("from a", std::fs::read_to_string(a.root.join(&copy)).unwrap());
    assert_eq!(
        (true, Some("Phone")),
        (open[0].between_devices, open[0].other_device.as_deref())
    );
    assert!(!open[0].message.contains("Drive"), "{}", open[0].message);
    let d = a.engine.conflict_details(&open[0].id).await.unwrap().unwrap();
    assert!(d.device.is_some() && d.drive.is_some(), "{d:?}");
    // Asked in one place, not on every device that has the folder.
    assert_eq!(Vec::<ConflictRecord>::new(), b.open());

    // Nothing new about it at the syncs that follow.
    a.pull(&b).await;
    a.pull(&b).await;
    assert_eq!(open, a.open());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_conflict_between_devices_is_settled_by_each_choice() {
    for (choice, left) in [
        (ConflictChoice::KeepBoth, vec!["from a", "from b"]),
        (ConflictChoice::KeepDevice, vec!["from a"]),
        (ConflictChoice::KeepDrive, vec!["from b"]),
    ] {
        let (a, b) = (Device::new(1), Device::new(2));
        two_edits(&a, &b).await;
        let id = a.open().first().expect("an open conflict").id.clone();
        let undo = a.engine.resolve_conflict(&id, choice).await.unwrap();
        assert!(a.open().is_empty());
        a.sync.scan().await.unwrap();
        b.pull(&a).await;
        let mut texts: Vec<String> = b.files().into_iter().map(|(_, t)| t).collect();
        texts.sort();
        assert_eq!(left, texts, "{choice:?}");
        assert!(b.files().iter().any(|(n, _)| n == "f.txt"), "{choice:?}");
        assert_eq!(a.files(), b.files());

        a.engine.undo_conflict(&undo).await.unwrap();
        a.sync.scan().await.unwrap();
        assert_eq!(1, a.open().len(), "{choice:?}: asked again after Undo");
        assert_eq!(2, a.files().len(), "{choice:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_conflict_between_devices_goes_when_one_of_the_two_files_does() {
    // Here or on the other device, deleted or renamed, the copy or the file itself.
    for (here, rename, the_copy) in [
        (true, false, true),
        (true, true, true),
        (true, false, false),
        (true, true, false),
        (false, false, true),
        (false, true, false),
    ] {
        let (a, b) = (Device::new(1), Device::new(2));
        two_edits(&a, &b).await;
        let copy = copy(a.open().first().expect("an open conflict"));
        let on = if here { &a } else { &b };
        let file = on.root.join(if the_copy { copy.as_str() } else { "f.txt" });
        match rename {
            true => std::fs::rename(&file, on.root.join("mine.txt")).unwrap(),
            false => std::fs::remove_file(&file).unwrap(),
        }
        on.sync.scan().await.unwrap();
        if !here {
            a.pull(&b).await;
        }
        assert!(
            a.open().is_empty(),
            "here {here}, rename {rename}, the copy {the_copy}"
        );
    }
}

/// The other version can't come yet: the person is still asked, also after looks at the folder that find
/// only the copy.
#[tokio::test(flavor = "multi_thread")]
async fn a_conflict_whose_other_version_is_still_on_its_way_stays() {
    let (a, b) = (Device::new(1), Device::new(2));
    a.write("base", 0);
    a.sync.scan().await.unwrap();
    b.pull(&a).await;
    a.write("from a", 100);
    b.write("from b", 160);
    b.sync.scan().await.unwrap();
    // B's version can't be read now: A has put its own aside and waits.
    std::fs::rename(b.root.join("f.txt"), b.root.join("away")).unwrap();
    a.pull(&b).await;
    assert_eq!(1, a.files().len(), "{:?}", a.files());
    assert_eq!(1, a.open().len());
    a.sync.scan().await.unwrap();
    a.sync.scan().await.unwrap();
    assert_eq!(1, a.open().len());
    std::fs::rename(b.root.join("away"), b.root.join("f.txt")).unwrap();
    a.pull(&b).await;
    assert_eq!(2, a.files().len());
    assert_eq!(1, a.open().len(), "once, not once more");
}

/// Another folder takes the place of a file: no choice to make between the two, so nothing is asked.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_that_took_a_files_name_asks_nothing() {
    let (a, b) = (Device::new(1), Device::new(2));
    a.write("base", 0);
    a.sync.scan().await.unwrap();
    b.pull(&a).await;
    a.write("from a", 100);
    std::fs::remove_file(b.root.join("f.txt")).unwrap();
    std::fs::create_dir(b.root.join("f.txt")).unwrap();
    std::fs::write(b.root.join("f.txt/in.txt"), "in").unwrap();
    b.sync.scan().await.unwrap();
    a.pull(&b).await;
    b.pull(&a).await;
    a.pull(&b).await;
    assert!(a.open().is_empty() && b.open().is_empty());
}

/// A and B have changed `f.txt`, B later, and B's version can't be read now: A has put its own aside and
/// waits for it.
async fn a_waits_for_the_other_version(a: &Device, b: &Device) {
    a.write("base", 0);
    a.sync.scan().await.unwrap();
    b.pull(a).await;
    a.write("from a", 100);
    b.write("from b", 160);
    b.sync.scan().await.unwrap();
    std::fs::rename(b.root.join("f.txt"), b.root.join("away")).unwrap();
    a.pull(b).await;
    assert_eq!((1, 1), (a.files().len(), a.open().len()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_conflict_whose_other_version_was_deleted_before_it_came_goes() {
    let (a, b) = (Device::new(1), Device::new(2));
    a_waits_for_the_other_version(&a, &b).await;
    std::fs::remove_file(b.root.join("away")).unwrap();
    // Not the last file of the folder: that would be a question of its own on B.
    std::fs::write(b.root.join("other.txt"), "other").unwrap();
    b.sync.scan().await.unwrap();
    a.pull(&b).await;
    assert_eq!(2, a.files().len(), "the copy and the other file");
    assert!(a.open().is_empty(), "there is one file and nothing to choose");
}

/// A third device deleted the file as it was before: the version A waits for still comes.
#[tokio::test(flavor = "multi_thread")]
async fn a_deletion_of_an_older_version_elsewhere_does_not_settle_a_conflict() {
    let (a, b, c) = (Device::new(1), Device::new(2), Device::new(3));
    a.write("base", 0);
    a.sync.scan().await.unwrap();
    c.pull(&a).await;
    a_waits_for_the_other_version(&a, &b).await;
    std::fs::remove_file(c.root.join("f.txt")).unwrap();
    c.sync.scan().await.unwrap();
    a.pull(&c).await;
    assert_eq!(1, a.open().len());
    std::fs::rename(b.root.join("away"), b.root.join("f.txt")).unwrap();
    a.pull(&b).await;
    assert_eq!((2, 1), (a.files().len(), a.open().len()));
}

/// The app is closed in the middle of "keep this device's": the other version is in the bin, the copy
/// not yet in its place. The deletion the next sync sees is this device's own, also when it comes back.
#[tokio::test(flavor = "multi_thread")]
async fn a_choice_that_was_cut_short_is_asked_again() {
    let (a, b) = (Device::new(1), Device::new(2));
    two_edits(&a, &b).await;
    let open = a.open();
    a.store.lock().set_both_here(&open[0].id, false).unwrap();
    std::fs::remove_file(a.root.join("f.txt")).unwrap();
    for _ in 0..3 {
        a.pull(&b).await;
        b.pull(&a).await;
    }
    assert_eq!(1, a.files().len());
    assert_eq!(open, a.open());
    let r = a
        .engine
        .resolve_conflict(&open[0].id, ConflictChoice::KeepDevice)
        .await;
    r.unwrap();
    a.sync.scan().await.unwrap();
    b.pull(&a).await;
    assert_eq!(vec![("f.txt".to_owned(), "from a".to_owned())], b.files());
    assert_eq!(a.files(), b.files());
}

/// Keeping the other version would put the only one that is here into the bin.
#[tokio::test(flavor = "multi_thread")]
async fn the_other_version_can_be_chosen_only_once_it_is_here() {
    let (a, b) = (Device::new(1), Device::new(2));
    a_waits_for_the_other_version(&a, &b).await;
    let id = a.open()[0].id.clone();
    let e = a.engine.resolve_conflict(&id, ConflictChoice::KeepDrive).await;
    assert!(e.unwrap_err().to_string().contains("hasn't arrived"));
    assert_eq!((1, 1), (a.files().len(), a.open().len()));
    std::fs::rename(b.root.join("away"), b.root.join("f.txt")).unwrap();
    a.pull(&b).await;
    let e = a.engine.resolve_conflict(&id, ConflictChoice::KeepDrive).await;
    e.unwrap();
    assert_eq!(vec![("f.txt".to_owned(), "from b".to_owned())], a.files());
}

/// The app is closed at every moment of the sync that makes the copy: both versions are here at the end,
/// and the person is asked once.
#[tokio::test(flavor = "multi_thread")]
async fn a_conflict_is_asked_once_wherever_the_app_is_closed() {
    let mut closed_after_the_copy = false;
    for at in 0..40 {
        let (mut a, b) = (Device::new(1), Device::new(2));
        a.write("base", 0);
        a.sync.scan().await.unwrap();
        b.pull(&a).await;
        a.write("from a", 100);
        b.write("from b", 160);
        b.sync.scan().await.unwrap();
        a.sync.scan().await.unwrap();
        let plan = FaultPlan::stop_at(at);
        a.restart(Some(plan.clone()));
        a.sync.scan().await.unwrap();
        let link = LocalLink::new(a.key.id(), b.key.id(), b.service.clone() as Arc<dyn PeerService>);
        let ended = a.sync.pull(&link).await.is_ok();
        closed_after_the_copy |= plan.stopped_at() == Some(Point::AfterRename);
        a.restart(None);
        a.pull(&b).await;
        a.pull(&b).await;
        let mut texts: Vec<String> = a.files().into_iter().map(|(_, t)| t).collect();
        texts.sort();
        assert_eq!(
            vec!["from a", "from b"],
            texts,
            "closed at {:?}",
            plan.stopped_at()
        );
        assert_eq!(1, a.open().len(), "closed at {:?}", plan.stopped_at());
        if ended {
            assert!(closed_after_the_copy);
            return;
        }
    }
    panic!("the sync never ended");
}

/// The copy is open in a program that lets nobody move it: the choice fails, both files are where they
/// were, and the question stays.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn a_choice_that_fails_leaves_both_files_and_the_question() {
    use std::os::windows::fs::OpenOptionsExt;
    let (a, b) = (Device::new(1), Device::new(2));
    two_edits(&a, &b).await;
    let (before, open) = (a.files(), a.open());
    let program = std::fs::File::options()
        .read(true)
        .share_mode(1)
        .open(a.root.join(copy(&open[0])))
        .unwrap();
    let r = a
        .engine
        .resolve_conflict(&open[0].id, ConflictChoice::KeepDevice)
        .await;
    assert!(r.is_err());
    a.sync.scan().await.unwrap();
    assert_eq!((&before, &open), (&a.files(), &a.open()));
    drop(program);
    let r = a
        .engine
        .resolve_conflict(&open[0].id, ConflictChoice::KeepDevice)
        .await;
    r.unwrap();
    assert_eq!(vec![("f.txt".to_owned(), "from a".to_owned())], a.files());
}
