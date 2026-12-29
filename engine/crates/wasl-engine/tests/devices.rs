//! Device sync end to end on real folders: scans, pulls between devices (in process and over
//! QUIC), chunked deltas, moves, deletions, conflicts and a local edit racing a pull.

mod common;
#[path = "random/settle.rs"]
mod settle;

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use wasl_core::{Action, Route};
use wasl_engine::fault::{FaultPlan, Point};
use wasl_engine::{
    CancelToken, Clock, DeviceService, DeviceSync, EngineError, MAX_LOCAL_VERSIONS, Phase, Preview,
    PreviewWatch, Progress, PullReport,
};
use wasl_fs::{LocalFs, StdFs};
use wasl_net::{DeviceId, DeviceKey, Endpoint, LocalLink, PeerLink, PeerService, ShareId, Trust};
use wasl_proto::{Lang, PlanReason};
use wasl_store::{Pair, SharedStore, Store};

const SHARE: ShareId = ShareId([7; 16]);
const MB: usize = 1 << 20;

struct TestClock(AtomicI64);

impl Clock for TestClock {
    fn now_ms(&self) -> i64 {
        self.0.fetch_add(1000, Ordering::SeqCst)
    }
}

/// How a test device's folder treats names.
enum Disk {
    Plain,
    Windows,
    Refusing,
    /// Any name, and the store is a file another connection can open.
    Stored,
    /// Somebody saves files here while a pull puts others in place.
    Saved(Arc<common::SlowOpens>),
}

struct Device {
    key: DeviceKey,
    root: PathBuf,
    store: SharedStore,
    sync: DeviceSync,
    service: Arc<DeviceService>,
    fs: Arc<dyn LocalFs>,
    pair: Pair,
    clock: Arc<TestClock>,
    _dir: tempfile::TempDir,
}

impl Device {
    fn new(n: u8) -> Device {
        Device::with_folding(n, None)
    }

    /// A device whose folder folds case and accents, as Windows, macOS and Android do.
    fn folding(n: u8) -> Device {
        Device::with_folding(
            n,
            Some(common::Folding {
                android: true,
                cannot_tell: false,
            }),
        )
    }

    /// A device whose folder refuses names as Windows does (the host must create the awkward names).
    fn windows(n: u8) -> Device {
        Device::build(n, None, Disk::Windows)
    }

    /// A device whose disk enforces Windows' rules but tells Wasl it takes any name, so a name
    /// the mapper leaves alone is refused by the disk (what a mapper that missed a rule would see).
    fn refusing(n: u8) -> Device {
        Device::build(n, None, Disk::Refusing)
    }

    fn with_folding(n: u8, folding: Option<common::Folding>) -> Device {
        Device::build(n, folding, Disk::Plain)
    }

    fn build(n: u8, folding: Option<common::Folding>, disk: Disk) -> Device {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("folder");
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        let store = SharedStore::new(match &disk {
            Disk::Stored => Store::open(dir.path().join("wasl.db")).unwrap(),
            _ => Store::open_in_memory().unwrap(),
        });
        let mut pair = Pair::new("p", "Shared", root.to_str().unwrap());
        pair.route = Route::Devices;
        // These tests are about what moves; tests/devices_guard.rs has the guard on.
        pair.mass_delete_guard = false;
        store.lock().create_pair(&pair).unwrap();
        store.lock().set_share_id("p", &SHARE.to_hex()).unwrap();
        // The test devices (seeds 1 to 9) know each other (docs/INTRODUCTIONS.md §3.1).
        for seed in 1..=9u8 {
            let id = DeviceKey::from_seed(&[seed; 32]).id().to_string();
            store.lock().set_device_known(&id, true).unwrap();
        }
        let fs: Arc<dyn LocalFs> = match folding {
            Some(f) => common::folded_fs(&root, &bin, f),
            None => match disk {
                Disk::Windows => common::windows_names_fs(Arc::new(StdFs::new(&root, &bin))),
                Disk::Refusing => common::refusing_windows_names_fs(Arc::new(StdFs::new(&root, &bin))),
                Disk::Saved(saves) => common::slow_opens_fs(Arc::new(StdFs::new(&root, &bin)), saves),
                Disk::Plain | Disk::Stored => Arc::new(StdFs::new(&root, &bin)),
            },
        };
        let key = DeviceKey::from_seed(&[n; 32]);
        let clock = Arc::new(TestClock(AtomicI64::new(1_800_000_000_000)));
        let sync = DeviceSync::new(
            store.clone(),
            fs.clone(),
            pair.clone(),
            SHARE,
            key.id(),
            clock.clone(),
        );
        let open = fs.clone();
        let service = Arc::new(DeviceService::new(
            store.clone(),
            move |_| Ok(open.clone()),
            |_, _, _| {},
        ));
        Device {
            key,
            root,
            store,
            sync,
            service,
            fs,
            pair,
            clock,
            _dir: dir,
        }
    }

    /// The process dies and starts again: a new `DeviceSync` over the same store and folder,
    /// stopping where `fault` says (none: runs to the end).
    fn restart(&mut self, fault: Option<Arc<FaultPlan>>) {
        let mut sync = DeviceSync::new(
            self.store.clone(),
            self.fs.clone(),
            self.pair.clone(),
            SHARE,
            self.key.id(),
            self.clock.clone(),
        );
        if let Some(f) = fault {
            sync = sync.with_fault(f);
        }
        self.sync = sync;
    }

    fn id(&self) -> DeviceId {
        self.key.id()
    }

    fn write(&self, rel: &str, bytes: &[u8]) {
        let p = self.root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, bytes).unwrap();
    }

    fn link_to(&self, other: &Device) -> LocalLink {
        LocalLink::new(
            self.id(),
            other.id(),
            other.service.clone() as Arc<dyn PeerService>,
        )
    }

    async fn pull_from(&self, other: &Device) -> PullReport {
        self.sync.scan().await.unwrap();
        self.sync.pull(&self.link_to(other)).await.unwrap()
    }

    /// Every file under the folder, by relative path.
    fn files(&self) -> BTreeMap<String, Vec<u8>> {
        let mut out = BTreeMap::new();
        walk(&self.root, &self.root, &mut out);
        out
    }

    fn bin_count(&self) -> usize {
        self.store.lock().bin_entries(Some("p")).unwrap().len()
    }
}

fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let e = e.unwrap();
        let p = e.path();
        if e.file_type().unwrap().is_dir() {
            walk(root, &p, out);
        } else {
            let rel = p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
            out.insert(rel, std::fs::read(&p).unwrap());
        }
    }
}

/// Bytes that chunk well (no long runs).
fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_device_receives_everything_with_times_kept() {
    let (a, b) = (Device::new(1), Device::new(2));
    a.write("notes.txt", b"hello");
    a.write("مستندات/تقرير.txt", "نص عربي".as_bytes());
    a.write("deep/er/still/x.bin", &noise(3 * MB, 1));
    std::fs::create_dir_all(a.root.join("empty")).unwrap();
    let mtime = filetime::FileTime::from_unix_time(1_700_000_000, 0);
    filetime::set_file_mtime(a.root.join("notes.txt"), mtime).unwrap();
    a.sync.scan().await.unwrap();

    let r = b.pull_from(&a).await;
    assert_eq!(0, r.deferred);
    assert_eq!(a.files(), b.files());
    assert!(b.root.join("empty").is_dir());
    let got = filetime::FileTime::from_last_modification_time(
        &std::fs::metadata(b.root.join("notes.txt")).unwrap(),
    );
    assert_eq!(mtime.unix_seconds(), got.unix_seconds());

    // Nothing more to do the second time, either way.
    let again = b.pull_from(&a).await;
    assert_eq!((0, 0), (again.taken, again.bytes_fetched as usize));
    let back = a.pull_from(&b).await;
    assert_eq!(0, back.bytes_fetched);
    assert_eq!(a.files(), b.files());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_edit_in_a_large_file_sends_only_the_changed_chunks() {
    let (a, b) = (Device::new(1), Device::new(2));
    let mut big = noise(48 * MB, 2);
    a.write("video.mov", &big);
    a.sync.scan().await.unwrap();
    let first = b.pull_from(&a).await;
    assert_eq!(48 * MB as u64, first.bytes_fetched);

    for byte in &mut big[20 * MB..20 * MB + 4096] {
        *byte ^= 0xff;
    }
    a.write("video.mov", &big);
    a.sync.scan().await.unwrap();
    let edit = b.pull_from(&a).await;
    assert_eq!(a.files(), b.files());
    assert!(edit.bytes_fetched > 0);
    assert!(
        edit.bytes_fetched <= 2 * 16 * MB as u64,
        "fetched {} bytes for a 4 KiB edit",
        edit.bytes_fetched
    );
    assert!(
        edit.bytes_local >= 16 * MB as u64,
        "the rest came from the old file"
    );
    assert_eq!(1, b.bin_count(), "the old version is in the bin");
}

/// Android may go on listing a file it has just written as empty, though all of it is there (#214). Such a
/// file always looked changed here: what other devices did to it never reached this one.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_listed_with_a_wrong_size_still_takes_changes_and_deletions() {
    let opens = Arc::new(common::SlowOpens::default());
    let (a, b) = (Device::new(1), Device::build(2, None, Disk::Saved(opens.clone())));
    let old = filetime::FileTime::from_unix_time(1_700_000_000, 0);
    for name in ["gone.txt", "edited.txt", "moved.txt", "stays.txt"] {
        a.write(name, name.as_bytes());
        filetime::set_file_mtime(a.root.join(name), old).unwrap();
    }
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    *opens.listed_empty.lock().unwrap() = ["gone.txt", "edited.txt", "moved.txt", "stays.txt"]
        .map(String::from)
        .to_vec();

    let first = b.sync.scan().await.unwrap();
    assert_eq!(
        (4, 0),
        (first.hashed, first.changed_here),
        "read once, and nothing new"
    );
    assert_eq!(0, b.sync.scan().await.unwrap().hashed, "and not at every scan");
    // What the others are told is still the content.
    let back = Device::new(3);
    back.pull_from(&b).await;
    assert_eq!(a.files(), back.files());

    std::fs::remove_file(a.root.join("gone.txt")).unwrap();
    std::fs::rename(a.root.join("moved.txt"), a.root.join("new name.txt")).unwrap();
    a.write("edited.txt", b"a longer text than before");
    a.sync.scan().await.unwrap();
    let r = b.pull_from(&a).await;
    assert_eq!(0, r.deferred);
    assert_eq!(a.files(), b.files());

    // One that is saved here is a change all the same.
    b.write("stays.txt", b"saved on B");
    let r = a.pull_from(&b).await;
    assert_eq!(0, r.taken, "B has not looked yet");
    assert_eq!(1, b.sync.scan().await.unwrap().changed_here);
    a.pull_from(&b).await;
    assert_eq!(b"saved on B".to_vec(), a.files()["stays.txt"]);
}

/// A device that can read its files only through copies (a folder chosen in Android's picker) made
/// one copy of the whole old file for each part it took from it.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_read_through_a_copy_is_copied_once_to_take_its_parts() {
    let copies = tempfile::tempdir().unwrap();
    let opens = common::SlowOpens::copying(copies.path());
    let (a, b) = (Device::new(1), Device::build(2, None, Disk::Saved(opens.clone())));
    let mut big = noise(24 * MB, 5);
    a.write("video.mov", &big);
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    big[12 * MB] ^= 0xff;
    a.write("video.mov", &big);
    a.sync.scan().await.unwrap();

    let before = opens.copies.load(Ordering::SeqCst);
    let edit = b.pull_from(&a).await;
    assert_eq!(a.files(), b.files());
    assert!(edit.bytes_local > 0, "parts came from the old file");
    // One to look whether the old file is still what the last sync left, one for all its parts.
    assert_eq!(2, opens.copies.load(Ordering::SeqCst) - before);
    assert_eq!(0, std::fs::read_dir(copies.path()).unwrap().count());
}

/// wasl#167: the device that sends such a file made a copy of all of it for each part it was asked for. One is
/// kept for a short time, and is gone after it.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_read_through_a_copy_is_copied_once_to_send_its_parts() {
    let copies = tempfile::tempdir().unwrap();
    let opens = common::SlowOpens::copying(copies.path());
    let (mut a, b) = (Device::build(1, None, Disk::Saved(opens.clone())), Device::new(2));
    let fs = a.fs.clone();
    a.service = Arc::new(
        DeviceService::new(a.store.clone(), move |_| Ok(fs.clone()), |_, _, _| {})
            .with_copies_for(Duration::from_secs(1)),
    );
    let mut big = noise(24 * MB, 5);
    a.write("video.mov", &big);
    a.sync.scan().await.unwrap();
    let before = opens.copies.load(Ordering::SeqCst);
    b.pull_from(&a).await;
    assert_eq!(a.files(), b.files());
    assert_eq!(1, opens.copies.load(Ordering::SeqCst) - before);

    // Saved again at once: the parts are those of the new file.
    big[12 * MB] ^= 0xff;
    a.write("video.mov", &big);
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    assert!(a.files() == b.files());

    for _ in 0..100 {
        if std::fs::read_dir(copies.path()).unwrap().count() == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the copy stays");
}

/// Parts of one file that needs no copy are read side by side.
#[tokio::test(flavor = "multi_thread")]
async fn parts_of_a_plain_file_do_not_wait_for_each_other() {
    let opens = Arc::new(common::SlowOpens::default());
    let (a, b) = (Device::build(1, None, Disk::Saved(opens.clone())), Device::new(2));
    a.write("video.mov", &noise(24 * MB, 5));
    a.sync.scan().await.unwrap();
    let link = b.link_to(&a);
    let page = link.changes_since(SHARE, 0, 10).await.unwrap();
    let hash = page.entries[0].1.hash.clone().unwrap();
    let hash: wasl_chunk::Hash = *blake3::Hash::from_hex(hash).unwrap().as_bytes();
    let list = link.chunk_list(SHARE, "video.mov", hash).await.unwrap();
    let together = Arc::new(common::Together::default());
    *opens.together.lock().unwrap() = Some(together.clone());
    let (one, two) = tokio::join!(
        link.chunk(SHARE, list.chunks[0].hash),
        link.chunk(SHARE, list.chunks[1].hash)
    );
    assert!(one.is_ok() && two.is_ok());
    assert!(!together.alone.load(Ordering::SeqCst), "one read after the other");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_moved_file_costs_no_transfer_and_a_deletion_goes_to_the_bin() {
    let (a, b) = (Device::new(1), Device::new(2));
    a.write("old/place.bin", &noise(2 * MB, 3));
    a.write("gone.txt", b"bye");
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;

    std::fs::create_dir_all(a.root.join("new")).unwrap();
    std::fs::rename(a.root.join("old/place.bin"), a.root.join("new/place.bin")).unwrap();
    std::fs::remove_file(a.root.join("gone.txt")).unwrap();
    a.sync.scan().await.unwrap();
    let r = b.pull_from(&a).await;
    assert_eq!(0, r.bytes_fetched, "the content was already here");
    assert_eq!(a.files(), b.files());
    assert!(!b.root.join("gone.txt").exists());
    assert_eq!(
        2,
        b.bin_count(),
        "the deleted file and the moved file's old place"
    );
}

/// What the history says of a pull: each file with its action.
fn rows(r: &PullReport) -> Vec<String> {
    let rows = r.files.rows();
    let row = rows.iter().map(|(k, f)| match &f.moved_from {
        Some(from) => format!("{} {k} from {from}", f.action.as_str()),
        None => format!("{} {k}", f.action.as_str()),
    });
    row.collect()
}

/// #219: a move is told as one only where all of it is seen, and nothing else is.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_another_device_moved_is_told_as_moved() {
    let (a, b, c) = (Device::new(1), Device::new(2), Device::new(3));
    for (name, text) in [("a.txt", "one"), ("copy 1.txt", "same"), ("copy 2.txt", "same")] {
        a.write(name, text.as_bytes());
    }
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    c.pull_from(&a).await;
    let mv = |from: &str, to: &str| std::fs::rename(a.root.join(from), a.root.join(to)).unwrap();
    mv("a.txt", "b.txt");
    mv("copy 1.txt", "third.txt");
    std::fs::remove_file(a.root.join("copy 2.txt")).unwrap();
    a.sync.scan().await.unwrap();
    let r = b.pull_from(&a).await;
    assert_eq!(
        [
            "MOVED b.txt from a.txt",
            "REMOVED copy 2.txt",
            "MOVED third.txt from copy 1.txt"
        ],
        *rows(&r)
    );
    assert_eq!(
        (2, 2, 3),
        (r.moved, r.received, r.deleted),
        "what was done is counted as before"
    );
    assert_eq!(3, b.bin_count());
    // A device that hears of it from the one that followed.
    assert_eq!(rows(&r), rows(&c.pull_from(&b).await));

    // Moved and edited: nothing says that it is the same file.
    mv("b.txt", "d.txt");
    a.write("d.txt", b"two");
    a.sync.scan().await.unwrap();
    assert_eq!(["REMOVED b.txt", "ADDED d.txt"], *rows(&b.pull_from(&a).await));

    // One that is copied, not moved.
    a.write("e.txt", b"two");
    a.sync.scan().await.unwrap();
    assert_eq!(["ADDED e.txt"], *rows(&b.pull_from(&a).await));
    // Copied in one sync and deleted in the next: each says what it did.
    std::fs::remove_file(a.root.join("d.txt")).unwrap();
    a.sync.scan().await.unwrap();
    assert_eq!(["REMOVED d.txt"], *rows(&b.pull_from(&a).await));
    assert_eq!(a.files(), b.files());
}

/// The file that is kept twice has a line of its own in the history, so the old name's deletion must not
/// be told only there.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_moved_to_a_name_made_here_too_is_kept_twice_and_told() {
    let (a, b) = (Device::new(1), Device::new(2));
    a.write_at("a.txt", b"the text", 1_900_000_000);
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    b.write_at("b.txt", b"made here", 1_700_000_000);
    std::fs::rename(a.root.join("a.txt"), a.root.join("b.txt")).unwrap();
    a.sync.scan().await.unwrap();
    let r = b.pull_from(&a).await;
    assert_eq!((["b.txt".to_owned()].as_slice(), 0), (&*r.kept_both, r.moved));
    assert!(rows(&r).contains(&"REMOVED a.txt".to_owned()), "{:?}", rows(&r));
    assert_eq!(2, b.files().len());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_saved_in_the_moment_another_arrives_under_its_name_is_never_lost() {
    // The two texts have one size, so only the time can tell them apart.
    let (sent, saved) = ("sent from A", "saved on B.");
    for (had_it, before) in [(false, true), (true, true), (false, false), (true, false)] {
        let what = format!("had it: {had_it}, before the swap: {before}");
        let saves = Arc::new(common::SlowOpens::default());
        let a = Device::new(1);
        let b = Device::build(2, None, Disk::Saved(saves.clone()));
        if had_it {
            a.write("n.txt", b"the first");
            a.sync.scan().await.unwrap();
            b.pull_from(&a).await;
        }
        a.write("n.txt", sent.as_bytes());
        let time = filetime::FileTime::from_last_modification_time(
            &std::fs::metadata(a.root.join("n.txt")).unwrap(),
        );
        a.sync.scan().await.unwrap();
        b.sync.scan().await.unwrap();
        let place = b.root.join("n.txt");
        let save = Box::new(move || {
            std::fs::write(&place, saved).unwrap();
            if !before {
                // A coarse clock: the new text has the time of the file that just arrived.
                let ms = time.unix_seconds() * 1000 + i64::from(time.nanoseconds() / 1_000_000);
                let same = filetime::FileTime::from_unix_time(ms / 1000, (ms % 1000 * 1_000_000) as u32);
                filetime::set_file_mtime(&place, same).unwrap();
            }
        });
        let moment = if before {
            &saves.before_swap
        } else {
            &saves.after_swap
        };
        *moment.lock().unwrap() = Some(save);
        let r = b.sync.pull(&b.link_to(&a)).await.unwrap();
        assert!(moment.lock().unwrap().is_none(), "{what}");
        assert_eq!(usize::from(before), r.deferred, "{what}");
        assert_eq!(saved.as_bytes(), b.files()["n.txt"], "{what}");

        for _ in 0..2 {
            b.pull_from(&a).await;
            a.pull_from(&b).await;
        }
        assert_eq!(a.files(), b.files(), "{what}");
        let texts: Vec<_> = b.files().into_values().collect();
        assert!(texts.contains(&saved.as_bytes().to_vec()), "{what}: {texts:?}");
        assert!(
            !before || texts.contains(&sent.as_bytes().to_vec()),
            "{what}: {texts:?}"
        );
        assert_eq!(0, b.pull_from(&a).await.deferred, "{what}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_saved_in_the_moment_its_deletion_arrives_stays() {
    let saves = Arc::new(common::SlowOpens::default());
    let a = Device::new(1);
    let b = Device::build(2, None, Disk::Saved(saves.clone()));
    a.write("n.txt", b"the first");
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    std::fs::remove_file(a.root.join("n.txt")).unwrap();
    a.sync.scan().await.unwrap();
    b.sync.scan().await.unwrap();
    let place = b.root.join("n.txt");
    *saves.before_swap.lock().unwrap() = Some(Box::new(move || std::fs::write(place, "saved on B").unwrap()));
    let r = b.sync.pull(&b.link_to(&a)).await.unwrap();
    assert!(saves.before_swap.lock().unwrap().is_none());
    assert_eq!((1, 0), (r.deferred, b.bin_count()));
    b.pull_from(&a).await;
    a.pull_from(&b).await;
    assert_eq!(b"saved on B".to_vec(), b.files()["n.txt"]);
    assert_eq!(a.files(), b.files());
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_edits_keep_both_and_converge() {
    let (a, b) = (Device::new(1), Device::new(2));
    a.write("plan.txt", b"base");
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;

    a.write("plan.txt", b"edited on A");
    b.write("plan.txt", b"edited on B, longer");
    a.sync.scan().await.unwrap();
    b.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    a.pull_from(&b).await;
    b.pull_from(&a).await;

    let (fa, fb) = (a.files(), b.files());
    assert_eq!(fa, fb);
    assert_eq!(2, fa.len(), "{fa:?}");
    let contents: Vec<&[u8]> = fa.values().map(Vec::as_slice).collect();
    assert!(contents.contains(&&b"edited on A"[..]));
    assert!(contents.contains(&&b"edited on B, longer"[..]));
    assert!(fa.keys().any(|k| k.contains("conflict")));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_local_edit_not_yet_scanned_is_never_overwritten() {
    let (a, b) = (Device::new(1), Device::new(2));
    a.write("doc.txt", b"v1");
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;

    a.write("doc.txt", b"v2 from A");
    a.sync.scan().await.unwrap();
    // B edits after its last scan and pulls without scanning: the change waits.
    b.write("doc.txt", b"B's unsaved work");
    let r = b.sync.pull(&b.link_to(&a)).await.unwrap();
    assert_eq!(1, r.deferred);
    assert_eq!(
        b"B's unsaved work".to_vec(),
        std::fs::read(b.root.join("doc.txt")).unwrap()
    );

    // After a scan it is an ordinary conflict: B's edit is newer and wins; A, which holds the
    // losing content, keeps it as a copy, and that reaches B too.
    b.pull_from(&a).await;
    a.pull_from(&b).await;
    b.pull_from(&a).await;
    assert_eq!(a.files(), b.files());
    let files = b.files();
    let contents: Vec<&[u8]> = files.values().map(Vec::as_slice).collect();
    assert!(contents.contains(&&b"v2 from A"[..]));
    assert!(contents.contains(&&b"B's unsaved work"[..]));
}

#[tokio::test(flavor = "multi_thread")]
async fn three_devices_in_a_chain_converge() {
    let (a, b, c) = (Device::new(1), Device::new(2), Device::new(3));
    a.write("a.txt", b"from a");
    b.write("b.txt", b"from b");
    c.write("c/c.txt", b"from c");
    for _ in 0..2 {
        b.pull_from(&a).await;
        c.pull_from(&b).await;
        a.pull_from(&c).await;
        b.pull_from(&c).await;
    }
    assert_eq!(a.files(), b.files());
    assert_eq!(b.files(), c.files());
    assert_eq!(3, a.files().len());

    // A deletion travels the chain and is not brought back by C, which still had the file.
    std::fs::remove_file(a.root.join("b.txt")).unwrap();
    a.sync.scan().await.unwrap();
    for _ in 0..2 {
        c.pull_from(&a).await;
        b.pull_from(&c).await;
        a.pull_from(&b).await;
    }
    for d in [&a, &b, &c] {
        assert!(!d.root.join("b.txt").exists());
        assert_eq!(2, d.files().len());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn devices_sync_over_quic() {
    let (a, b) = (Device::new(1), Device::new(2));
    a.write("over/the/wire.bin", &noise(5 * MB, 4));
    a.sync.scan().await.unwrap();

    let only = |k: &DeviceKey| -> Trust {
        let pk = k.public();
        Arc::new(move |p: &[u8; 32]| *p == pk)
    };
    let loopback: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let server = Endpoint::bind(loopback, &a.key, only(&b.key)).unwrap();
    server.serve(a.service.clone());
    let client = Endpoint::bind(loopback, &b.key, only(&a.key)).unwrap();
    let link = client
        .connect(server.local_addr().unwrap(), Some(a.id()))
        .await
        .unwrap();
    assert_eq!(vec![SHARE], link.shared().await.unwrap());

    b.sync.scan().await.unwrap();
    let r = b.sync.pull(&link).await.unwrap();
    assert_eq!(5 * MB as u64, r.bytes_fetched);
    assert_eq!(a.files(), b.files());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pair_that_syncs_only_with_drive_is_not_offered() {
    let (a, b) = (Device::new(1), Device::new(2));
    let mut p = a.store.lock().get_pair("p").unwrap().unwrap();
    p.route = Route::Drive;
    a.store.lock().update_pair(&p).unwrap();
    assert!(b.link_to(&a).shared().await.unwrap().is_empty());
    b.sync.scan().await.unwrap();
    assert!(b.sync.pull(&b.link_to(&a)).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn ignored_and_internal_paths_from_a_peer_are_never_written() {
    let (a, b) = (Device::new(1), Device::new(2));
    // B ignores *.tmp through a rule file; A does not.
    b.write(".waslignore", b"*.tmp\n");
    a.write("keep.txt", b"k");
    a.write("scratch.tmp", b"t");
    a.write("half.bin.wasl-part", b"p");
    a.sync.scan().await.unwrap();
    let r = b.pull_from(&a).await;
    assert!(b.root.join("keep.txt").exists());
    assert!(!b.root.join("scratch.tmp").exists(), "ignored here");
    assert!(!b.root.join("half.bin.wasl-part").exists());
    assert_eq!(0, r.deferred, "rejections do not hold the next pull back");
    assert!(r.rejected >= 1);
    // Nothing of the spool is left in the folder.
    assert!(b.files().keys().all(|k| !k.contains("wasl-part")));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pull_before_any_scan_is_refused() {
    let (a, b) = (Device::new(1), Device::new(2));
    a.write("x.txt", b"x");
    a.sync.scan().await.unwrap();
    assert!(b.sync.pull(&b.link_to(&a)).await.is_err());
    assert!(!b.root.join("x.txt").exists());
}

/// An agent's open or held changes on one device (docs/AGENT_CHANGES.md) are not offered to
/// peers, and a peer's change to such a file waits; accepting releases them.
#[tokio::test(flavor = "multi_thread")]
async fn an_agents_changes_stay_on_the_device_until_accepted() {
    use wasl_store::{AgentEntry, Changeset, ChangesetStatus, EarlierVersion, EntryKind, ManifestRow};
    let (pc, mac) = (Device::new(1), Device::new(2));
    pc.write("a.txt", b"a1");
    pc.write("b.txt", b"b1");
    pc.sync.scan().await.unwrap();
    mac.pull_from(&pc).await;

    let manifest: Vec<ManifestRow> = ["a.txt", "b.txt"]
        .iter()
        .map(|r| {
            let m = std::fs::metadata(pc.root.join(r)).unwrap();
            let t = filetime::FileTime::from_last_modification_time(&m);
            ManifestRow {
                rel: (*r).into(),
                is_dir: false,
                size: m.len(),
                mtime: t.unix_seconds() * 1000 + i64::from(t.nanoseconds() / 1_000_000),
                synced: true,
            }
        })
        .collect();
    let cs = Changeset {
        id: "cs1".into(),
        pair_id: Some("p".into()),
        actor: "agent:claude-code".into(),
        label: None,
        scope: String::new(),
        session: None,
        status: ChangesetStatus::Open,
        started_at: 1,
        ended_at: None,
        decided_at: None,
    };
    pc.store.lock().create_changeset(&cs, &manifest).unwrap();
    pc.write("a.txt", b"agent");
    pc.write("c.txt", b"new by agent");
    std::fs::remove_file(pc.root.join("b.txt")).unwrap();
    // The Mac edits the file the agent deleted: it waits on the PC too.
    mac.write("b.txt", b"b2 from the mac");
    mac.sync.scan().await.unwrap();

    pc.sync.scan().await.unwrap();
    mac.pull_from(&pc).await;
    let r = pc.pull_from(&mac).await;
    assert_eq!(1, r.deferred);
    assert_eq!(Some(&b"a1".to_vec()), mac.files().get("a.txt"));
    assert!(!mac.files().contains_key("c.txt"));
    assert!(!pc.root.join("b.txt").exists());

    // Ended and held: still nothing goes.
    let entry = |rel: &str, kind| AgentEntry {
        rel: rel.into(),
        key: rel.into(),
        kind,
        is_dir: false,
        before_size: None,
        before_mtime: None,
        after_size: None,
        after_mtime: None,
        source: EarlierVersion::None,
        location: None,
        outcome: None,
    };
    let entries = vec![
        entry("a.txt", EntryKind::Changed),
        entry("b.txt", EntryKind::Deleted),
        entry("c.txt", EntryKind::Added),
    ];
    pc.store.lock().end_changeset("cs1", &entries, 2).unwrap();
    mac.pull_from(&pc).await;
    assert_eq!(Some(&b"a1".to_vec()), mac.files().get("a.txt"));

    // Accepted: the agent's work goes to the Mac.
    pc.store
        .lock()
        .decide_changeset("cs1", ChangesetStatus::Accepted, 3)
        .unwrap();
    pc.sync.scan().await.unwrap();
    mac.pull_from(&pc).await;
    let got = mac.files();
    assert_eq!(Some(&b"agent".to_vec()), got.get("a.txt"));
    assert_eq!(Some(&b"new by agent".to_vec()), got.get("c.txt"));
}

/// Text-like bytes: compress well, and differ by seed so chunks are not shared by accident.
fn prose(len: usize, seed: u64) -> Vec<u8> {
    let words = [
        "sync", "folder", "wasl", "device", "chunk", "drive", "kahf", "labs", "note", "edit",
    ];
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut out = Vec::with_capacity(len + 16);
    while out.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.extend_from_slice(words[(x % 10) as usize].as_bytes());
        out.push(if x.is_multiple_of(13) { b'\n' } else { b' ' });
    }
    out.truncate(len);
    out
}

/// Two devices over real QUIC on loopback; the client pulls from the server.
async fn quic_pair(a: &Device, b: &Device) -> (Endpoint, Endpoint, wasl_net::QuicLink) {
    let only = |k: &DeviceKey| -> Trust {
        let pk = k.public();
        Arc::new(move |p: &[u8; 32]| *p == pk)
    };
    let loopback: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let server = Endpoint::bind(loopback, &a.key, only(&b.key)).unwrap();
    server.serve(a.service.clone());
    let client = Endpoint::bind(loopback, &b.key, only(&a.key)).unwrap();
    let link = client
        .connect(server.local_addr().unwrap(), Some(a.id()))
        .await
        .unwrap();
    (server, client, link)
}

/// A QUIC link that asks for one chunk at a time. A sender answers raw when all its compression
/// slots are busy (by design: peers cannot queue CPU work on it), so with several chunks in flight
/// how much travels compressed depends on how loaded the machine is (#85). One at a time, a slot
/// is always free.
struct OneChunkAtATime {
    link: Box<dyn PeerLink>,
    turn: tokio::sync::Mutex<()>,
}

#[async_trait::async_trait]
impl PeerLink for OneChunkAtATime {
    fn peer(&self) -> DeviceId {
        self.link.peer()
    }
    async fn shared(&self) -> wasl_net::PeerResult<Vec<ShareId>> {
        self.link.shared().await
    }
    async fn changes_since(
        &self,
        pair: ShareId,
        since: u64,
        limit: usize,
    ) -> wasl_net::PeerResult<wasl_net::IndexPage> {
        self.link.changes_since(pair, since, limit).await
    }
    async fn chunk_list(
        &self,
        pair: ShareId,
        key: &str,
        blake3: wasl_chunk::Hash,
    ) -> wasl_net::PeerResult<wasl_chunk::ChunkList> {
        self.link.chunk_list(pair, key, blake3).await
    }
    async fn chunk(&self, pair: ShareId, hash: wasl_chunk::Hash) -> wasl_net::PeerResult<Vec<u8>> {
        let _turn = self.turn.lock().await;
        self.link.chunk(pair, hash).await
    }
    async fn notify(&self, pair: ShareId, seq: u64) -> wasl_net::PeerResult<()> {
        self.link.notify(pair, seq).await
    }
    async fn pair(&self, round: wasl_net::PairRound) -> wasl_net::PeerResult<wasl_net::PairReply> {
        self.link.pair(round).await
    }
    async fn group_ops(&self, heads: Vec<wasl_net::OpId>) -> wasl_net::PeerResult<Vec<wasl_net::GroupOp>> {
        self.link.group_ops(heads).await
    }
    async fn group_changed(&self) -> wasl_net::PeerResult<()> {
        self.link.group_changed().await
    }
    async fn offers(&self) -> wasl_net::PeerResult<Vec<wasl_net::Offer>> {
        self.link.offers().await
    }

    async fn addresses(
        &self,
        ours: Vec<std::net::SocketAddr>,
    ) -> wasl_net::PeerResult<Vec<std::net::SocketAddr>> {
        self.link.addresses(ours).await
    }

    async fn about(&self) -> wasl_net::PeerResult<wasl_net::peer::About> {
        self.link.about().await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn text_travels_compressed_media_raw_and_the_files_are_identical() {
    let (a, b) = (Device::new(1), Device::new(2));
    a.write("notes/book.md", &prose(3 * MB, 1));
    a.write("big/log.txt", &prose(20 * MB, 2));
    a.write("photos/raw.jpg", &noise(2 * MB, 3));
    a.sync.scan().await.unwrap();
    let (_s, _c, link) = quic_pair(&a, &b).await;
    link.set_compression(wasl_net::compress::LEVEL_INTERNET);

    b.sync.scan().await.unwrap();
    b.sync
        .pull(&OneChunkAtATime {
            link: Box::new(link.clone()),
            turn: Default::default(),
        })
        .await
        .unwrap();
    assert_eq!(a.files(), b.files());
    let (raw, wire) = link.chunk_bytes();
    assert_eq!((25 * MB) as u64, raw);
    // The text shrinks several times; the noise (a stand-in for a photo) goes as it is.
    assert!(wire < raw / 2, "{wire} on the wire for {raw}");
    assert!(wire > (2 * MB) as u64, "the incompressible file is sent raw");
}

#[tokio::test(flavor = "multi_thread")]
async fn raw_is_sent_when_asked_or_when_the_sender_is_on_a_budget() {
    let (a, b) = (Device::new(1), Device::new(2));
    a.write("doc.txt", &prose(MB, 4));
    a.sync.scan().await.unwrap();
    let (server, _c, link) = quic_pair(&a, &b).await;
    // The sender has no budget for compression at all: everything goes raw.
    server.set_compression_cap(0);
    link.set_compression(wasl_net::compress::LEVEL_METERED);
    b.sync.scan().await.unwrap();
    b.sync.pull(&link).await.unwrap();
    assert_eq!(a.files(), b.files());
    let (raw, wire) = link.chunk_bytes();
    assert_eq!(raw, wire);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_edit_in_a_medium_file_sends_about_one_small_chunk() {
    let (a, b) = (Device::new(1), Device::new(2));
    let mut doc = prose(8 * MB, 5);
    a.write("report.md", &doc);
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;

    // One paragraph rewritten in the middle of an 8 MiB document.
    for (i, byte) in b"A new paragraph, written today.".iter().enumerate() {
        doc[4 * MB + i] = *byte;
    }
    a.write("report.md", &doc);
    a.sync.scan().await.unwrap();
    let r = b.pull_from(&a).await;
    assert_eq!(a.files(), b.files());
    // Before the medium tier this cost the whole 8 MiB; a 256 KiB chunk is the most one edit
    // usually touches, two in rare cases.
    assert!(
        r.bytes_fetched <= 2 * 256 * 1024,
        "{} bytes fetched",
        r.bytes_fetched
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn files_cut_before_the_medium_tier_are_cut_again_once_without_a_new_version() {
    let a = Device::new(1);
    let doc = prose(6 * MB, 6);
    a.write("old.md", &doc);
    a.sync.scan().await.unwrap();
    // As an older Wasl left it: the 6 MiB file as one chunk, and no tier recorded.
    let one = wasl_chunk::chunk_reader(&doc[..], &wasl_chunk::ChunkParams::DEFAULT).unwrap();
    assert_eq!(1, one.chunks.len());
    let rows: Vec<([u8; 32], u64, u64)> = one
        .chunks
        .iter()
        .map(|c| (c.hash, c.offset, u64::from(c.len)))
        .collect();
    a.store
        .lock()
        .put_chunk_list("p", "old.md", &one.blake3, &one.to_bytes(), &rows)
        .unwrap();
    a.store.lock().remove_setting("chunk_tier:p").unwrap();
    let seq = a.store.lock().load_index("p").unwrap().unwrap().seq;

    let r = a.sync.scan().await.unwrap();
    assert_eq!(0, r.changed, "same content: no new version");
    assert_eq!(seq, a.store.lock().load_index("p").unwrap().unwrap().seq);
    let (_, bytes) = a
        .store
        .lock()
        .chunk_list_by_content("p", &one.blake3)
        .unwrap()
        .unwrap();
    let list = wasl_chunk::ChunkList::from_bytes(&bytes).unwrap();
    assert!(
        list.chunks.len() > 20,
        "cut again into {} chunks",
        list.chunks.len()
    );
    // Only once.
    assert_eq!(0, a.sync.scan().await.unwrap().hashed);
}

/// Measures compression and the medium tier on a real folder (docs/COMPRESSION.md §4):
/// `WASL_MEASURE_TREE=<folder> cargo test -p wasl-engine --test devices measure -- --ignored --nocapture`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs WASL_MEASURE_TREE"]
async fn measure_a_real_tree() {
    let Some(src) = std::env::var_os("WASL_MEASURE_TREE") else {
        return;
    };
    let a = Device::new(1);
    copy_tree(Path::new(&src), &a.root);
    let t = std::time::Instant::now();
    a.sync.scan().await.unwrap();
    println!("scan: {:.1} s", t.elapsed().as_secs_f64());

    println!("first sync of the whole tree to a new device, over QUIC on loopback:");
    for (name, level) in [
        ("raw", 0u8),
        ("LAN (1)", 1),
        ("internet (3)", 3),
        ("metered (9)", 9),
    ] {
        let b = Device::new(2);
        let (_s, _c, link) = quic_pair(&a, &b).await;
        link.set_compression(level);
        b.sync.scan().await.unwrap();
        let t = std::time::Instant::now();
        let report = b.sync.pull(&link).await.unwrap();
        let secs = t.elapsed().as_secs_f64();
        let (raw, wire) = link.chunk_bytes();
        assert_eq!((0, 0), (report.deferred, report.rejected), "{report:?}");
        same_where_synced(&a, &b);
        println!(
            "  {name:<13} {:>8.1} MB used, {:>8.1} MB on the wire ({:>5.1} %), {secs:.1} s",
            raw as f64 / 1e6,
            wire as f64 / 1e6,
            100.0 * wire as f64 / raw.max(1) as f64
        );
    }

    // Small edits to medium text files: what the medium tier sends against the whole file.
    let b = Device::new(2);
    b.pull_from(&a).await;
    let mut edited: Vec<(String, u64)> = Vec::new();
    for (rel, bytes) in a.files() {
        let text = ["md", "rs", "ts", "kt", "json", "dart", "py", "html", "css", "sql"]
            .iter()
            .any(|e| rel.ends_with(&format!(".{e}")));
        if text && bytes.len() > 256 * 1024 && edited.len() < 50 {
            let mut v = bytes.clone();
            let at = v.len() / 2;
            v.splice(at..at, b"/* edited */".iter().copied());
            a.write(&rel, &v);
            edited.push((rel, v.len() as u64));
        }
    }
    if edited.is_empty() {
        println!("no text file above 256 KiB to edit");
        return;
    }
    a.sync.scan().await.unwrap();
    let r = b.pull_from(&a).await;
    let whole: u64 = edited.iter().map(|(_, n)| n).sum();
    same_where_synced(&a, &b);
    println!(
        "{} edits in text files of 256 KiB–16 MiB: {:.2} MB fetched with the medium tier, {:.2} MB as whole files ({:.1} %)",
        edited.len(),
        r.bytes_fetched as f64 / 1e6,
        whole as f64 / 1e6,
        100.0 * r.bytes_fetched as f64 / whole as f64
    );
}

/// Every file the receiver has is the sender's, byte for byte, and everything the receiver lacks is
/// something the pair's rules leave out (hidden files and folders in a default pair).
fn same_where_synced(a: &Device, b: &Device) {
    let (fa, fb) = (a.files(), b.files());
    for (k, v) in &fb {
        assert_eq!(Some(v), fa.get(k), "{k} differs");
    }
    let missing: Vec<&String> = fa.keys().filter(|k| !fb.contains_key(*k)).collect();
    let unexplained: Vec<&&String> = missing
        .iter()
        .filter(|k| !k.split('/').any(|part| part.starts_with('.')))
        .collect();
    assert!(
        unexplained.is_empty(),
        "not synced: {:?}",
        &unexplained[..unexplained.len().min(10)]
    );
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let (src, dst) = (e.path(), to.join(e.file_name()));
        let ft = e.file_type().unwrap();
        if ft.is_dir() {
            copy_tree(&src, &dst);
        } else if ft.is_file() {
            std::fs::copy(&src, &dst).unwrap();
        }
    }
}

/// A peer whose index never ends: every page says more follows.
struct Endless;

#[async_trait::async_trait]
impl PeerService for Endless {
    async fn shared(&self, _: DeviceId) -> Vec<ShareId> {
        vec![SHARE]
    }
    async fn changes_since(
        &self,
        _: DeviceId,
        _: ShareId,
        since: u64,
        limit: usize,
    ) -> wasl_net::PeerResult<wasl_net::IndexPage> {
        let mut vv = wasl_core::vv::VersionVector::new();
        vv.tick(9);
        let gone = wasl_core::nway::Version {
            is_dir: false,
            deleted: true,
            hash: None,
            size: 0,
            mtime: 0,
            vv,
            author: 9,
        };
        Ok(wasl_net::IndexPage {
            entries: (1..=limit as u64)
                .map(|i| (format!("gone-{}", since + i), gone.clone()))
                .collect(),
            next_since: since + limit as u64,
            more: true,
            waits_for_preview: false,
            waits_for_conditions: false,
            asked: Vec::new(),
        })
    }
    async fn chunk_list(
        &self,
        _: DeviceId,
        _: ShareId,
        _: &str,
        _: wasl_chunk::Hash,
    ) -> wasl_net::PeerResult<wasl_chunk::ChunkList> {
        Err(wasl_net::PeerError::NotShared)
    }
    async fn chunk(&self, _: DeviceId, _: ShareId, _: wasl_chunk::Hash) -> wasl_net::PeerResult<Vec<u8>> {
        Err(wasl_net::PeerError::NotShared)
    }
    async fn notify(&self, _: DeviceId, _: ShareId, _: u64) {}
}

#[tokio::test(flavor = "multi_thread")]
async fn a_peer_that_never_stops_paging_is_read_a_bounded_amount_per_pull() {
    assert_eq!(200_000, wasl_engine::MAX_PULL_ENTRIES);
    let a = Device::new(1);
    let fs: Arc<dyn LocalFs> = Arc::new(StdFs::new(&a.root, a._dir.path().join("bin")));
    let pair = a.store.lock().get_pair("p").unwrap().unwrap();
    let clock = Arc::new(TestClock(AtomicI64::new(1_800_000_000_000)));
    let sync =
        DeviceSync::new(a.store.clone(), fs, pair, SHARE, a.id(), clock).with_pull_limit(3000, usize::MAX);
    sync.scan().await.unwrap();
    let peer = DeviceKey::from_seed(&[9; 32]).id();
    let link = LocalLink::new(a.id(), peer, Arc::new(Endless));
    let r = tokio::time::timeout(std::time::Duration::from_secs(60), sync.pull(&link))
        .await
        .expect("the pull ends")
        .unwrap();
    assert!(r.truncated);
    // Three whole pages; the next pull goes on from there.
    let since = |s: &SharedStore| s.lock().peer_since("p", &peer.to_string()).unwrap();
    assert_eq!(3 * 1024, since(&a.store));
    let r = sync.pull(&link).await.unwrap();
    assert!(r.truncated);
    assert_eq!(6 * 1024, since(&a.store));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pair_kept_to_the_lan_is_never_served_beyond_it() {
    let a = Device::new(1);
    a.write("x.txt", b"x");
    a.sync.scan().await.unwrap();
    let asker = DeviceKey::from_seed(&[2; 32]).id();
    let far = a.service.from_remote("203.0.113.5:4000".parse().unwrap());
    let near = a.service.from_remote("192.168.1.9:4000".parse().unwrap());
    // Reach "LAN" (the default): only a LAN address is answered.
    assert!(far.shared(asker).await.is_empty());
    assert_eq!(
        Err(wasl_net::PeerError::NotShared),
        far.changes_since(asker, SHARE, 0, 10).await.map(|_| ())
    );
    assert_eq!(vec![SHARE], near.shared(asker).await);
    assert!(near.changes_since(asker, SHARE, 0, 10).await.is_ok());
    // Reach "LAN and internet": anywhere.
    let mut pair = a.store.lock().get_pair("p").unwrap().unwrap();
    pair.reach = wasl_core::Reach::LanAndInternet;
    a.store.lock().update_pair(&pair).unwrap();
    assert_eq!(vec![SHARE], far.shared(asker).await);
}

// ------------------------------------------------------------- introductions (2026-10)

fn stranger(seed: u8) -> DeviceId {
    DeviceKey::from_seed(&[seed; 32]).id()
}

/// A pair that was shared before, unshared and then joined to another device's offer keeps its old
/// index. It waits for its preview, so nothing of it leaves this device until the person starts it.
#[tokio::test(flavor = "multi_thread")]
async fn a_pair_held_for_its_preview_serves_none_of_its_files() {
    let a = Device::new(1);
    a.write("x.txt", b"x");
    a.sync.scan().await.unwrap();
    let asker = DeviceKey::from_seed(&[2; 32]).id();
    let served = async || a.service.changes_since(asker, SHARE, 0, 10).await.unwrap();
    let page = served().await;
    assert_eq!(1, page.entries.len());
    let hash = page.entries[0].1.hash.clone().unwrap();
    let hash: wasl_chunk::Hash = *blake3::Hash::from_hex(hash).unwrap().as_bytes();
    let list = a.service.chunk_list(asker, SHARE, "x.txt", hash).await.unwrap();
    let chunk = list.chunks[0].hash;

    let hold = |on: bool, approved: bool| {
        let s = a.store.lock();
        let mut st = s.get_pair("p").unwrap().unwrap().status;
        st.hold_for_preview = on;
        st.approve_once = approved;
        s.set_pair_status("p", &st).unwrap();
    };
    hold(true, false);
    let page = served().await;
    assert_eq!((0, 0, false), (page.entries.len(), page.next_since, page.more));
    assert_eq!(
        Err(wasl_net::PeerError::Gone),
        a.service
            .chunk_list(asker, SHARE, "x.txt", hash)
            .await
            .map(|_| ())
    );
    assert_eq!(
        Err(wasl_net::PeerError::Gone),
        a.service.chunk(asker, SHARE, chunk).await.map(|_| ())
    );
    // The person started it: this device takes the others' files from here on, so it gives its own,
    // also while a Drive run has yet to lift the hold.
    hold(true, true);
    assert_eq!(1, served().await.entries.len(), "all of it once started");
    hold(false, false);
    assert_eq!(1, served().await.entries.len());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_member_new_here_gets_nothing_until_kept() {
    // docs/INTRODUCTIONS.md §3.1: a pair shared with all devices is served only to members known
    // on this device.
    let a = Device::new(1);
    a.write("x.txt", b"x");
    a.sync.scan().await.unwrap();
    let new = stranger(20);
    a.store.lock().note_device(&new.to_string(), false).unwrap();
    assert!(a.service.shared(new).await.is_empty());
    assert_eq!(
        Err(wasl_net::PeerError::NotShared),
        a.service.changes_since(new, SHARE, 0, 10).await.map(|_| ())
    );
    assert_eq!(
        Err(wasl_net::PeerError::NotShared),
        a.service.chunk(new, SHARE, [0; 32]).await.map(|_| ())
    );
    // No note at all is no better than new.
    let unnoted = stranger(21);
    assert!(a.service.shared(unnoted).await.is_empty());

    a.store.lock().set_device_known(&new.to_string(), true).unwrap();
    assert_eq!(vec![SHARE], a.service.shared(new).await);
    assert!(a.service.changes_since(new, SHARE, 0, 10).await.is_ok());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pair_shared_with_chosen_devices_is_served_only_to_them() {
    let (a, b, c) = (Device::new(1), Device::new(2), Device::new(3));
    a.write("plan.txt", b"for B");
    a.sync.scan().await.unwrap();
    a.store
        .lock()
        .set_share_scope("p", false, &[b.id().to_string()])
        .unwrap();
    // C is known here, but not on the list.
    assert!(a.service.shared(c.id()).await.is_empty());
    assert!(c.sync.scan().await.is_ok());
    assert!(c.sync.pull(&c.link_to(&a)).await.is_err());
    assert!(!c.root.join("plan.txt").exists());
    // B is on it.
    assert_eq!(vec![SHARE], a.service.shared(b.id()).await);
    b.pull_from(&a).await;
    assert_eq!(b"for B".to_vec(), std::fs::read(b.root.join("plan.txt")).unwrap());
    // Off the list: stopped at the next request.
    a.store.lock().set_share_scope("p", false, &[]).unwrap();
    assert_eq!(
        Err(wasl_net::PeerError::NotShared),
        a.service.changes_since(b.id(), SHARE, 0, 10).await.map(|_| ())
    );
    // A device on the list is served even while new here.
    let new = stranger(20);
    a.store.lock().note_device(&new.to_string(), false).unwrap();
    a.store
        .lock()
        .set_share_scope("p", false, &[new.to_string()])
        .unwrap();
    assert_eq!(vec![SHARE], a.service.shared(new).await);
}

/// A folder just shared has no index until its first sync: the offer still says how much is coming,
/// and asking again doesn't look through the folder again.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_offered_before_its_first_sync_says_how_much_is_coming() {
    let mut a = Device::new(1);
    a.write("one.txt", b"12345");
    a.write("sub/two.txt", b"678");
    a.write("left-out.bak", b"not sent");
    let b = stranger(2);
    let mut pair = a.store.lock().get_pair("p").unwrap().unwrap();
    pair.exclude_patterns = vec!["*.bak".into()];
    {
        let mut s = a.store.lock();
        s.update_pair(&pair).unwrap();
        s.set_share_scope("p", true, &[b.to_string()]).unwrap();
        assert_eq!(None, s.index_totals("p").unwrap());
    }
    let offered = async |a: &Device| {
        let o = a.service.offers(b).await.remove(0);
        (o.files, o.bytes)
    };
    assert_eq!((2, 8), offered(&a).await);

    a.write("three.txt", b"9");
    assert_eq!((2, 8), offered(&a).await, "the count stands for a while");
    pair.exclude_patterns.push("sub/".into());
    a.store.lock().update_pair(&pair).unwrap();
    assert_eq!((2, 6), offered(&a).await, "an edited pair is counted again");

    a.write("four.txt", b"10");
    a.pair = pair;
    a.restart(None);
    a.sync.scan().await.unwrap();
    assert_eq!((3, 8), offered(&a).await, "then the index says it");
    for f in ["one.txt", "three.txt", "four.txt"] {
        std::fs::remove_file(a.root.join(f)).unwrap();
    }
    a.sync.scan().await.unwrap();
    assert_eq!(
        (0, 0),
        offered(&a).await,
        "an emptied folder is not counted as a new one"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn offers_are_the_pairs_shared_with_the_asker() {
    let a = Device::new(1);
    a.write("one.txt", b"12345");
    a.write("sub/two.txt", b"678");
    a.sync.scan().await.unwrap();
    let (b, c) = (stranger(2), stranger(3));
    // For all devices: offered to each one known here.
    a.store.lock().set_device_known(&c.to_string(), false).unwrap();
    let offers = a.service.offers(b).await;
    assert_eq!(1, offers.len());
    assert_eq!(
        (SHARE, "Shared", 2, 8),
        (
            offers[0].share,
            offers[0].name.as_str(),
            offers[0].files,
            offers[0].bytes
        )
    );
    assert!(a.service.offers(c).await.is_empty(), "new here");
    // For chosen devices: to those and no others, known or new.
    a.store
        .lock()
        .set_share_scope("p", false, &[c.to_string()])
        .unwrap();
    assert_eq!(1, a.service.offers(c).await.len());
    assert!(a.service.offers(b).await.is_empty());
    // Kept to Tailscale, it is still offered to a device that asks from the home network.
    let mut pair = a.store.lock().get_pair("p").unwrap().unwrap();
    pair.find_by = wasl_proto::FindBy::Tailscale;
    a.store.lock().update_pair(&pair).unwrap();
    let near = a.service.from_remote("192.168.1.9:4000".parse().unwrap());
    assert_eq!(1, near.offers(c).await.len());
    // A pair that would not be served is not offered either.
    pair.enabled = false;
    a.store.lock().update_pair(&pair).unwrap();
    assert!(a.service.offers(c).await.is_empty());
}

impl Device {
    /// Writes `rel` with a fixed modification time, so which edit wins a conflict is known.
    fn write_at(&self, rel: &str, bytes: &[u8], secs: i64) {
        self.write(rel, bytes);
        let t = filetime::FileTime::from_unix_time(1_800_000_000 + secs, 0);
        filetime::set_file_mtime(self.root.join(rel), t).unwrap();
    }

    /// Whether some file in the folder holds exactly `bytes`.
    fn holds(&self, bytes: &[u8]) -> bool {
        self.files().values().any(|v| v == bytes)
    }
}

/// A edits `f.txt` to `on_a`, B to `on_b` a minute later, so A loses, keeps a conflict copy,
/// and both devices exchange the result.
async fn a_loses_a_conflict(a: &Device, b: &Device, on_a: &[u8], on_b: &[u8], at: i64) -> PullReport {
    a_loses_a_conflict_on("f.txt", a, b, on_a, on_b, at).await
}

/// [`a_loses_a_conflict`] on the file `rel`.
async fn a_loses_a_conflict_on(
    rel: &str,
    a: &Device,
    b: &Device,
    on_a: &[u8],
    on_b: &[u8],
    at: i64,
) -> PullReport {
    a.write_at(rel, on_a, at);
    b.write_at(rel, on_b, at + 60);
    a.sync.scan().await.unwrap();
    b.sync.scan().await.unwrap();
    let r = a.pull_from(b).await;
    b.pull_from(a).await;
    r
}

#[tokio::test(flavor = "multi_thread")]
async fn a_conflict_copy_made_again_after_the_first_was_deleted_is_kept() {
    // #141 H2: the second copy took the first one's name and a vector that the first copy's
    // tombstone dominates, so the losing content never reached B.
    let (a, b) = (Device::new(1), Device::new(2));
    a.write_at("f.txt", b"base", 0);
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    a_loses_a_conflict(&a, &b, b"lost once", b"won once", 100).await;
    let copy = b
        .files()
        .into_keys()
        .find(|k| k.contains("conflict"))
        .expect("a copy");
    std::fs::remove_file(b.root.join(&copy)).unwrap();
    b.sync.scan().await.unwrap();
    a.pull_from(&b).await;
    assert!(!a.holds(b"lost once"), "the reviewed copy is deleted on A too");

    // A loses again with the same content (it went back to it), so the copy name repeats.
    a_loses_a_conflict(&a, &b, b"lost once", b"won twice", 300).await;
    a.pull_from(&b).await;
    assert!(
        a.holds(b"lost once"),
        "A keeps the losing content: {:?}",
        a.files().keys()
    );
    assert!(
        b.holds(b"lost once"),
        "the copy reaches B: {:?}",
        b.files().keys()
    );
    assert_eq!(a.files(), b.files());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_conflict_lost_by_the_same_device_gets_its_own_copy() {
    // #141 H3: both copies were named after the author only, so the second conflict waited for
    // the first copy to go, and the key never synced again.
    let (a, b) = (Device::new(1), Device::new(2));
    a.write_at("f.txt", b"base", 0);
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    a_loses_a_conflict(&a, &b, b"lost once", b"won once", 100).await;
    let r = a_loses_a_conflict(&a, &b, b"lost twice", b"won twice", 300).await;
    assert_eq!((1, 0), (r.conflicts, r.deferred), "{r:?}");
    for d in [&a, &b] {
        assert!(d.holds(b"lost once") && d.holds(b"lost twice") && d.holds(b"won twice"));
    }
    assert_eq!(a.files(), b.files());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_numbered_conflict_copy_of_a_very_long_name_still_fits_on_a_disk() {
    // The number went in after the name was cut to fit, which took it past 255 bytes again.
    let long = format!("{}.txt", "x".repeat(250));
    let (a, b) = (Device::new(1), Device::new(2));
    a.write_at(&long, b"base", 0);
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    a_loses_a_conflict_on(&long, &a, &b, b"lost once", b"won once", 100).await;
    // The same content loses again while its first copy is still there.
    let r = a_loses_a_conflict_on(&long, &a, &b, b"lost once", b"won twice", 300).await;
    assert_eq!((1, 0), (r.conflicts, r.deferred), "{r:?}");
    let names: Vec<String> = a.files().into_keys().collect();
    assert_eq!(3, names.len(), "{names:?}");
    assert!(names.iter().all(|n| n.len() <= 255), "{names:?}");
    assert!(names.iter().any(|n| n.ends_with(" 2).txt")), "{names:?}");
    assert_eq!(a.files(), b.files());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rename_to_the_same_name_is_followed_in_place_on_a_folding_folder() {
    // #173 (ADR-0004): `Foo.txt` renamed to `foo.txt` (or NFD to NFC) on one device reached a
    // folder that folds names as a new file it could not place beside the old one, then a delete:
    // the file went to the bin and came back as a download, or as `foo (1).txt` on Android.
    for (old, new) in [("Foo.txt", "foo.txt"), ("\u{627}\u{654}.txt", "\u{623}.txt")] {
        let (a, b) = (Device::new(1), Device::folding(2));
        a.write(old, &noise(300_000, 5));
        a.sync.scan().await.unwrap();
        b.pull_from(&a).await;
        std::fs::rename(a.root.join(old), a.root.join(new)).unwrap();
        a.sync.scan().await.unwrap();
        let r = b.pull_from(&a).await;
        assert_eq!((0, 0), (r.deferred, r.bytes_fetched), "{old} -> {new}: {r:?}");
        assert_eq!(
            (0, 0),
            (r.received, r.deleted),
            "{old} -> {new}: a rename, counted as neither"
        );
        assert_eq!(
            vec![new.to_owned()],
            b.files().into_keys().collect::<Vec<_>>(),
            "{old} -> {new}"
        );
        assert_eq!(0, b.bin_count(), "{old} -> {new}: nothing is binned");
        a.pull_from(&b).await;
        assert_eq!(a.files(), b.files());
    }
}

// Only a folder that keeps both spellings apart can hold them (Linux).
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_name_held_twice_by_a_peer_is_a_clash_until_one_goes() {
    // #173 (ADR-0004 rule 2): `Notes.txt` and `notes.txt` are one name, as are the folders `Docs`
    // and `docs`. Every key with such a name, and everything under it, stays out until one goes.
    let (a, b) = (Device::new(1), Device::folding(2));
    a.write("Notes.txt", b"upper");
    a.write("notes.txt", b"lower");
    a.write("Docs/a.txt", b"a");
    a.write("docs/b.txt", b"b");
    a.write("plain.txt", b"p");
    a.sync.scan().await.unwrap();
    let r = b.pull_from(&a).await;
    assert_eq!(vec!["Docs", "Notes.txt", "docs", "notes.txt"], r.clashes, "{r:?}");
    assert_eq!(6, r.deferred, "{r:?}");
    assert_eq!(
        vec!["plain.txt".to_owned()],
        b.files().into_keys().collect::<Vec<_>>()
    );
    std::fs::remove_file(a.root.join("notes.txt")).unwrap();
    std::fs::remove_dir_all(a.root.join("docs")).unwrap();
    a.sync.scan().await.unwrap();
    let r = b.pull_from(&a).await;
    assert_eq!((0, 0), (r.clashes.len(), r.deferred), "{r:?}");
    assert_eq!(a.files(), b.files());
}

#[tokio::test(flavor = "multi_thread")]
async fn one_name_made_on_two_devices_is_a_clash_on_both_until_one_is_renamed() {
    // ADR-0004 rule 2, on both sides: `report.txt` made on A and `Report.txt` on B are one name.
    let (a, b) = (Device::new(1), Device::folding(2));
    a.write("report.txt", b"from A");
    b.write("Report.txt", b"from B");
    a.sync.scan().await.unwrap();
    let both = vec!["Report.txt".to_owned(), "report.txt".to_owned()];
    let r = b.pull_from(&a).await;
    assert_eq!((&both, 1), (&r.clashes, r.deferred), "{r:?}");
    let r = a.pull_from(&b).await;
    assert_eq!((&both, 1), (&r.clashes, r.deferred), "{r:?}");
    assert!(a.holds(b"from A") && !a.holds(b"from B"));
    assert!(b.holds(b"from B") && !b.holds(b"from A"));
    assert_eq!((0, 0), (a.bin_count(), b.bin_count()));

    std::fs::rename(a.root.join("report.txt"), a.root.join("report-a.txt")).unwrap();
    a.sync.scan().await.unwrap();
    let r = b.pull_from(&a).await;
    assert!(r.clashes.is_empty(), "{r:?}");
    a.pull_from(&b).await;
    assert_eq!(a.files(), b.files());
    assert_eq!(2, a.files().len());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pull_counts_only_what_it_changed_here() {
    // #148 review: a tombstone for a file already gone here is neither a download nor a delete.
    let (a, b) = (Device::new(1), Device::new(2));
    a.write("x.txt", b"x");
    a.write("y.txt", b"y");
    a.sync.scan().await.unwrap();
    let r = b.pull_from(&a).await;
    assert_eq!((2, 0), (r.received, r.deleted), "{r:?}");
    std::fs::remove_file(a.root.join("x.txt")).unwrap();
    std::fs::remove_file(b.root.join("x.txt")).unwrap();
    a.sync.scan().await.unwrap();
    let r = b.pull_from(&a).await;
    assert_eq!((0, 0), (r.received, r.deleted), "{r:?}");
    std::fs::remove_file(a.root.join("y.txt")).unwrap();
    a.sync.scan().await.unwrap();
    let r = b.pull_from(&a).await;
    assert_eq!((0, 1), (r.received, r.deleted), "{r:?}");
}

/// Keeps the folder from the others while it is set.
#[derive(Default)]
struct Kept(std::sync::atomic::AtomicBool);

impl wasl_engine::Holding for Kept {
    fn holds(&self, _: &Pair, _: DeviceId) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// wasl#216: the conditions of `a`'s folder stop holding in the middle of what `b` fetches. What came stays,
/// the rest waits, nothing goes and nothing fails; `b` is any release, as all it has to know is an empty page
/// and a part that is gone.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_that_is_kept_midway_gives_the_rest_later() {
    let (mut a, b) = (Device::new(1), Device::new(2));
    let kept = Arc::new(Kept::default());
    let fs = a.fs.clone();
    a.service = Arc::new(
        DeviceService::new(a.store.clone(), move |_| Ok(fs.clone()), |_, _, _| {}).with_holding(kept.clone()),
    );
    a.write("old.txt", b"old");
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;

    a.write("big.bin", &noise(3_000_000, 5));
    std::fs::remove_file(a.root.join("old.txt")).unwrap();
    a.sync.scan().await.unwrap();
    let leaves = kept.clone();
    let link = HookLink {
        inner: b.link_to(&a),
        hook: Mutex::new(Some(Box::new(move || leaves.0.store(true, Ordering::SeqCst)))),
    };
    let r = b.sync.pull(&link).await.unwrap();
    assert!(r.deferred > 0, "it waits: {r:?}");
    assert!(!b.files().contains_key("big.bin"));

    b.write("mine.txt", b"mine");
    b.sync.scan().await.unwrap();
    let before = b.files();
    let r = b.pull_from(&a).await;
    assert_eq!((0, 0), (r.taken, r.deferred), "{r:?}");
    assert_eq!(before, b.files(), "nothing goes");

    kept.0.store(false, Ordering::SeqCst);
    b.pull_from(&a).await;
    assert_eq!(Some(&noise(3_000_000, 5)), b.files().get("big.bin"));
    assert!(!b.files().contains_key("old.txt"));
}

/// Half of a list can have a file that moved as deleted and not where it went, so a list that was begun is
/// given to its end. A new one isn't.
#[tokio::test(flavor = "multi_thread")]
async fn a_list_that_was_begun_is_given_to_its_end() {
    let mut a = Device::new(1);
    let kept = Arc::new(Kept::default());
    let fs = a.fs.clone();
    a.service = Arc::new(
        DeviceService::new(a.store.clone(), move |_| Ok(fs.clone()), |_, _, _| {}).with_holding(kept.clone()),
    );
    for n in 0..5 {
        a.write(&format!("{n}.txt"), b"text");
    }
    a.sync.scan().await.unwrap();
    let link = Device::new(2).link_to(&a);
    let first = link.changes_since(SHARE, 0, 2).await.unwrap();
    assert!(first.more);
    kept.0.store(true, Ordering::SeqCst);
    let second = link.changes_since(SHARE, first.next_since, 2).await.unwrap();
    assert_eq!((2, false), (second.entries.len(), second.waits_for_conditions));
    let again = link.changes_since(SHARE, 0, 2).await.unwrap();
    assert_eq!(
        (0, true, false),
        (again.entries.len(), again.waits_for_conditions, again.more)
    );
    let hash = *blake3::hash(b"text").as_bytes();
    assert_eq!(Err(wasl_net::PeerError::Gone), link.chunk(SHARE, hash).await);
    let list = link.chunk_list(SHARE, "0.txt", hash).await;
    assert_eq!(Err(wasl_net::PeerError::Gone), list);
}

/// wasl#126: the edit won over the deletion, and is deleted where it was made before that device has read
/// of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_that_came_back_can_be_deleted_before_the_next_sync() {
    let (a, b) = (Device::new(1), Device::new(2));
    a.write("x.txt", b"text");
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    a.pull_from(&b).await;
    a.write("x.txt", b"edited");
    a.sync.scan().await.unwrap();
    std::fs::remove_file(b.root.join("x.txt")).unwrap();
    b.sync.scan().await.unwrap();
    b.pull_from(&a).await; // The edit wins over the deletion.
    assert!(b.files().contains_key("x.txt"));
    std::fs::remove_file(a.root.join("x.txt")).unwrap();
    for _ in 0..3 {
        a.pull_from(&b).await;
        b.pull_from(&a).await;
    }
    assert!(a.files().is_empty(), "it came back");
    assert!(b.files().is_empty());
}

// ---------------------------------------------------------------- the apply layer (wasl#17)

/// A link that runs `hook` once, when the first chunk is asked for: after the pull has planned and
/// begun to build, before it installs (a person editing the folder meanwhile).
struct HookLink {
    inner: LocalLink,
    hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

#[async_trait::async_trait]
impl PeerLink for HookLink {
    fn peer(&self) -> DeviceId {
        self.inner.peer()
    }
    async fn shared(&self) -> wasl_net::PeerResult<Vec<ShareId>> {
        self.inner.shared().await
    }
    async fn changes_since(
        &self,
        p: ShareId,
        since: u64,
        limit: usize,
    ) -> wasl_net::PeerResult<wasl_net::IndexPage> {
        self.inner.changes_since(p, since, limit).await
    }
    async fn chunk_list(
        &self,
        p: ShareId,
        key: &str,
        b: wasl_chunk::Hash,
    ) -> wasl_net::PeerResult<wasl_chunk::ChunkList> {
        self.inner.chunk_list(p, key, b).await
    }
    async fn chunk(&self, p: ShareId, h: wasl_chunk::Hash) -> wasl_net::PeerResult<Vec<u8>> {
        if let Some(hook) = self.hook.lock().unwrap().take() {
            hook();
        }
        self.inner.chunk(p, h).await
    }
    async fn notify(&self, p: ShareId, seq: u64) -> wasl_net::PeerResult<()> {
        self.inner.notify(p, seq).await
    }
    async fn pair(&self, r: wasl_net::PairRound) -> wasl_net::PeerResult<wasl_net::PairReply> {
        self.inner.pair(r).await
    }
    async fn group_ops(&self, h: Vec<wasl_net::OpId>) -> wasl_net::PeerResult<Vec<wasl_net::GroupOp>> {
        self.inner.group_ops(h).await
    }
    async fn group_changed(&self) -> wasl_net::PeerResult<()> {
        self.inner.group_changed().await
    }
    async fn offers(&self) -> wasl_net::PeerResult<Vec<wasl_net::Offer>> {
        self.inner.offers().await
    }

    async fn addresses(
        &self,
        ours: Vec<std::net::SocketAddr>,
    ) -> wasl_net::PeerResult<Vec<std::net::SocketAddr>> {
        self.inner.addresses(ours).await
    }

    async fn about(&self) -> wasl_net::PeerResult<wasl_net::peer::About> {
        self.inner.about().await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn device_pull_and_drive_share_one_bin_policy_and_its_version_cap() {
    // The same file replaced again and again from the device side: only the newest
    // `MAX_LOCAL_VERSIONS` old copies stay in the bin, as on the Drive side.
    let (a, b) = (Device::new(1), Device::new(2));
    a.write("doc.txt", &noise(50_000, 1));
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    let rounds = MAX_LOCAL_VERSIONS as u64 + 3;
    for n in 0..rounds {
        a.write("doc.txt", &noise(50_000 + n as usize, 100 + n));
        a.sync.scan().await.unwrap();
        let r = b.pull_from(&a).await;
        assert_eq!(1, r.received, "round {n}: {r:?}");
    }
    assert_eq!(a.files(), b.files());
    let binned = b.store.lock().bin_entries(Some("p")).unwrap();
    assert_eq!(MAX_LOCAL_VERSIONS as usize, binned.len(), "the cap holds");
    assert!(
        binned
            .iter()
            .all(|e| e.entry.key == "doc.txt" && e.entry.reason == "OVERWRITTEN")
    );
    // What the cap dropped is gone from the bin folder too.
    let on_disk = std::fs::read_dir(b._dir.path().join("bin")).unwrap().count();
    assert_eq!(MAX_LOCAL_VERSIONS as usize, on_disk);
}

/// A file put together from one here that turns out to have changed is asked for from the other device.
/// When that one has it no more either, nothing of the try stays in the folder.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_that_cannot_be_put_together_leaves_no_part_file() {
    let (a, b) = (Device::new(1), Device::new(2));
    a.write("doc.txt", &noise(50_000, 1));
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    a.write("copy.txt", &noise(50_000, 1));
    a.sync.scan().await.unwrap();
    b.write("doc.txt", &noise(50_000, 2));
    let gone = a.root.clone();
    let link = HookLink {
        inner: b.link_to(&a),
        hook: Mutex::new(Some(Box::new(move || {
            for name in ["doc.txt", "copy.txt"] {
                std::fs::remove_file(gone.join(name)).unwrap();
            }
        }))),
    };
    let r = b.sync.pull(&link).await.unwrap();
    assert!(link.hook.lock().unwrap().is_none(), "the other device was asked");
    assert_eq!((0, 1), (r.received, r.deferred), "{r:?}");
    assert_eq!(
        ["doc.txt"],
        b.files().keys().collect::<Vec<_>>()[..],
        "no part file"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_edited_here_after_the_pull_was_planned_is_left_alone_and_reported() {
    let (a, b) = (Device::new(1), Device::new(2));
    a.write("doc.txt", &noise(300_000, 1));
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    a.write("doc.txt", &noise(300_000, 2));
    a.sync.scan().await.unwrap();
    b.sync.scan().await.unwrap();
    let root = b.root.clone();
    let link = HookLink {
        inner: b.link_to(&a),
        hook: Mutex::new(Some(Box::new(move || {
            std::fs::write(root.join("doc.txt"), b"edited while the pull ran").unwrap();
        }))),
    };
    let r = b.sync.pull(&link).await.unwrap();
    assert_eq!(vec!["doc.txt".to_owned()], r.changed_since_planned);
    assert_eq!((1, 0), (r.deferred, r.received), "{r:?}");
    assert_eq!(
        b"edited while the pull ran".to_vec(),
        std::fs::read(b.root.join("doc.txt")).unwrap()
    );
    assert_eq!(0, b.bin_count());
    // The next scan records the edit; it is then an ordinary conflict, and nothing is lost.
    b.pull_from(&a).await;
    a.pull_from(&b).await;
    b.pull_from(&a).await;
    let contents: Vec<Vec<u8>> = b.files().into_values().collect();
    assert!(contents.contains(&b"edited while the pull ran".to_vec()));
    assert!(contents.contains(&noise(300_000, 2)));
}

/// Pulls on B once to count the points of the apply path it passes, then once per point, stopped
/// there; B restarts and the devices sync again; `check` sees both devices.
async fn for_each_stop_of_a_pull(
    make: impl Fn() -> (Device, Device),
    mut check: impl FnMut(&str, &Device, &Device, &BTreeMap<String, Vec<u8>>),
) {
    let (a, mut b) = make();
    let plan = FaultPlan::counting();
    b.restart(Some(plan.clone()));
    b.sync.scan().await.unwrap();
    b.sync.pull(&b.link_to(&a)).await.unwrap();
    let points: Vec<Point> = plan.seen();
    assert!(!points.is_empty(), "a pull passes no point of the apply path");
    for (i, point) in points.iter().enumerate() {
        let (a, mut b) = make();
        let plan = FaultPlan::stop_at(i);
        b.restart(Some(plan.clone()));
        b.sync.scan().await.unwrap();
        let stopped = b.sync.pull(&b.link_to(&a)).await;
        assert!(stopped.is_err(), "{point:?} (#{i}) did not stop the pull");
        let at_stop = b.files();
        // The process starts again; both devices keep syncing.
        b.restart(None);
        for _ in 0..2 {
            b.pull_from(&a).await;
            a.pull_from(&b).await;
        }
        check(&format!("{point:?} (#{i})"), &a, &b, &at_stop);
    }
}

/// Two devices that share `doc.txt`; `edit` then changes it on A and A scans.
fn two_devices_then(edit: impl FnOnce(&Device)) -> (Device, Device) {
    let (a, b) = (Device::new(1), Device::new(2));
    a.write("doc.txt", &noise(40_000, 1));
    a.write("keep.txt", b"untouched");
    let rt = tokio::runtime::Handle::current();
    tokio::task::block_in_place(|| {
        rt.block_on(async {
            a.sync.scan().await.unwrap();
            b.pull_from(&a).await;
            edit(&a);
            a.sync.scan().await.unwrap();
        })
    });
    (a, b)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pull_stopped_anywhere_while_replacing_a_file_loses_nothing() {
    let (old, new) = (noise(40_000, 1), noise(40_001, 2));
    let make = || two_devices_then(|a| a.write("doc.txt", &noise(40_001, 2)));
    for_each_stop_of_a_pull(make, |at, a, b, at_stop| {
        let held = at_stop.get("doc.txt");
        assert!(
            held == Some(&old) || held == Some(&new),
            "{at}: at the stop the path held {:?} bytes",
            held.map(Vec::len)
        );
        // After the restart both devices hold the new content, and the old one is not lost.
        assert_eq!(Some(&new), b.files().get("doc.txt"), "{at}");
        assert_eq!(
            Some(&new),
            a.files().get("doc.txt"),
            "{at}: the other device is as it was"
        );
        assert_eq!(Some(&b"untouched".to_vec()), b.files().get("keep.txt"), "{at}");
        let in_bin = std::fs::read_dir(b._dir.path().join("bin"))
            .map(|rd| {
                rd.flatten()
                    .any(|f| std::fs::read(f.path()).is_ok_and(|c| c == old))
            })
            .unwrap_or(false);
        let kept_as_a_file = b.files().values().any(|c| c == &old);
        assert!(in_bin || kept_as_a_file, "{at}: the old content is gone");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pull_stopped_anywhere_while_deleting_a_file_loses_nothing() {
    let old = noise(40_000, 1);
    let make = || two_devices_then(|a| std::fs::remove_file(a.root.join("doc.txt")).unwrap());
    for_each_stop_of_a_pull(make, |at, a, b, _| {
        assert_eq!(None, b.files().get("doc.txt"), "{at}");
        assert_eq!(None, a.files().get("doc.txt"), "{at}");
        // Nothing else was touched on either device, and the deleted content is in B's bin.
        assert_eq!(Some(&b"untouched".to_vec()), b.files().get("keep.txt"), "{at}");
        assert_eq!(Some(&b"untouched".to_vec()), a.files().get("keep.txt"), "{at}");
        let kept = std::fs::read_dir(b._dir.path().join("bin"))
            .unwrap()
            .flatten()
            .any(|f| std::fs::read(f.path()).is_ok_and(|c| c == old));
        assert!(kept, "{at}: the deleted file's content is not in the bin");
    })
    .await;
}

// ---------------------------------------------------------------- folder renamed by case or accents (wasl#19)

/// Two spellings of one folder name: by case, and composed versus decomposed accents.
const FOLDER_RENAMES: [(&str, &str); 2] = [("Docs", "docs"), ("caf\u{e9}", "cafe\u{301}")];

/// A and B share `old/a.txt` and `old/sub/b.txt`; A then renames the folder to `new` and scans.
fn folder_renamed_on_a(old: &str, new: &str, b: Device) -> (Device, Device) {
    let a = Device::new(1);
    a.write(&format!("{old}/a.txt"), &noise(300_000, 5));
    a.write(&format!("{old}/sub/b.txt"), &noise(20_000, 6));
    a.write("other.txt", b"other");
    let rt = tokio::runtime::Handle::current();
    tokio::task::block_in_place(|| {
        rt.block_on(async {
            a.sync.scan().await.unwrap();
            b.pull_from(&a).await;
            std::fs::rename(a.root.join(old), a.root.join(new)).unwrap();
            a.sync.scan().await.unwrap();
        })
    });
    (a, b)
}

fn names_of(d: &Device) -> Vec<String> {
    d.files().into_keys().collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_renamed_only_by_case_or_accents_follows_to_the_other_device() {
    for (old, new) in FOLDER_RENAMES {
        for folding in [false, true] {
            let b = if folding {
                Device::folding(2)
            } else {
                Device::new(2)
            };
            let (a, b) = folder_renamed_on_a(old, new, b);
            let r = b.pull_from(&a).await;
            let at = format!("{old} -> {new} (folding: {folding}): {r:?}");
            assert_eq!(0, r.deferred, "{at}");
            assert_eq!(
                (0, 0, 0),
                (r.received, r.deleted, r.bytes_fetched as usize),
                "{at}"
            );
            assert_eq!(
                vec![
                    format!("{new}/a.txt"),
                    format!("{new}/sub/b.txt"),
                    "other.txt".to_owned()
                ],
                names_of(&b),
                "{at}"
            );
            assert_eq!(0, b.bin_count(), "{at}: nothing is binned");
            // Not deferred again, and nothing goes back to A because of it.
            let again = b.pull_from(&a).await;
            assert_eq!(0, again.deferred, "{at}");
            let back = a.pull_from(&b).await;
            assert_eq!((0, 0), (back.received, back.deleted), "{at}: {back:?}");
            assert_eq!(0, a.bin_count(), "{at}");
            assert_eq!(a.files(), b.files(), "{at}");
        }
    }
}

/// One pull, then the check that no content a device had is missing: each of `keep` is in some file
/// of `on`, whatever its name.
async fn pull_losing_nothing(on: &Device, from: &Device, keep: &[&[u8]], at: &str) -> PullReport {
    let r = on.pull_from(from).await;
    for (i, bytes) in keep.iter().enumerate() {
        assert!(
            on.holds(bytes),
            "{at}: content {i} is missing after a pull: {r:?} {:?}",
            names_of(on)
        );
    }
    r
}

/// Three rounds in the given order; every pull keeps `keep`, and both devices end the same with
/// nothing waiting and no name clash.
async fn rounds_losing_nothing(a: &Device, b: &Device, a_first: bool, keep: &[&[u8]], at: &str) {
    for round in 0..3 {
        let at = format!("{at}, round {round}");
        let order = if a_first {
            [(a, b), (b, a)]
        } else {
            [(b, a), (a, b)]
        };
        for (on, from) in order {
            let r = pull_losing_nothing(on, from, keep, &at).await;
            assert!(r.clashes.is_empty(), "{at}: a rename is no clash: {r:?}");
            assert!(round < 2 || r.deferred == 0, "{at}: still waiting: {r:?}");
        }
    }
    assert_eq!(a.files(), b.files(), "{at}");
    assert_eq!(dirs(a), dirs(b), "{at}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_edited_while_its_folder_was_renamed_elsewhere_follows_with_its_edit() {
    // Both devices reported a name clash on the edited file for good, and in one round another
    // file of the folder was missing.
    let (edit, sub) = (noise(300_000, 9), noise(20_000, 6));
    for (old, new) in FOLDER_RENAMES {
        for folding in [false, true] {
            for a_first in [false, true] {
                let b = if folding {
                    Device::folding(2)
                } else {
                    Device::new(2)
                };
                let at = format!("{old} -> {new}, folding: {folding}, a first: {a_first}");
                let (a, b) = folder_renamed_on_a(old, new, b);
                b.write_at(&format!("{old}/a.txt"), &edit, 60);
                rounds_losing_nothing(&a, &b, a_first, &[&sub, b"other"], &at).await;
                assert_eq!(edit, a.files()[&format!("{new}/a.txt")], "{at}: the edit is kept");
                assert_eq!(sub, a.files()[&format!("{new}/sub/b.txt")], "{at}");
                assert_eq!(vec![new.to_owned(), format!("{new}/sub")], dirs(&a), "{at}");
                assert_eq!(0, a.bin_count() + b.bin_count(), "{at}: nothing is binned");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_edited_on_both_devices_while_its_folder_was_renamed_keeps_both_edits() {
    let (on_a, on_b, sub) = (noise(300_000, 8), noise(300_000, 9), noise(20_000, 6));
    for (old, new) in FOLDER_RENAMES {
        for a_first in [false, true] {
            for b_is_newer in [false, true] {
                let at = format!("{old} -> {new}, a first: {a_first}, b newer: {b_is_newer}");
                let (a, b) = folder_renamed_on_a(old, new, Device::new(2));
                a.write_at(&format!("{new}/a.txt"), &on_a, 60);
                b.write_at(&format!("{old}/a.txt"), &on_b, if b_is_newer { 120 } else { 30 });
                a.sync.scan().await.unwrap();
                rounds_losing_nothing(&a, &b, a_first, &[&sub], &at).await;
                assert!(a.holds(&on_a) && a.holds(&on_b), "{at}: {:?}", names_of(&a));
                let wins = if b_is_newer { &on_b } else { &on_a };
                assert_eq!(wins, &a.files()[&format!("{new}/a.txt")], "{at}");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn files_made_and_deleted_in_a_folder_while_it_was_renamed_elsewhere_end_the_same() {
    // On B: an edit, and a new file and folder A never saw. On A: the rename, one file deleted and
    // a file and a folder inside renamed the same way.
    let (edit, made) = (noise(30_000, 9), noise(30_000, 10));
    for (old, new) in FOLDER_RENAMES {
        for a_first in [false, true] {
            let at = format!("{old} -> {new}, a first: {a_first}");
            let (a, b) = (Device::new(1), Device::new(2));
            for (n, f) in ["a.txt", "gone.txt", "Name.txt", "Sub/b.txt"].iter().enumerate() {
                a.write(&format!("{old}/{f}"), &noise(30_000, 20 + n as u64));
            }
            a.sync.scan().await.unwrap();
            b.pull_from(&a).await;
            let dir = a.root.join(old);
            std::fs::remove_file(dir.join("gone.txt")).unwrap();
            std::fs::rename(dir.join("Name.txt"), dir.join("name.txt")).unwrap();
            std::fs::rename(dir.join("Sub"), dir.join("sub")).unwrap();
            std::fs::rename(&dir, a.root.join(new)).unwrap();
            a.sync.scan().await.unwrap();
            b.write_at(&format!("{old}/a.txt"), &edit, 60);
            b.write(&format!("{old}/Sub/made.txt"), &made);
            b.write(&format!("{old}/own/made.txt"), &made);
            let keep = [noise(30_000, 22), noise(30_000, 23)];
            rounds_losing_nothing(&a, &b, a_first, &[&keep[0], &keep[1]], &at).await;
            let names = names_of(&a);
            for f in ["a.txt", "name.txt", "sub/b.txt", "sub/made.txt", "own/made.txt"] {
                assert!(names.contains(&format!("{new}/{f}")), "{at}: {f} in {names:?}");
            }
            assert!(names.iter().all(|n| !n.contains("gone")), "{at}: {names:?}");
            assert_eq!(edit, a.files()[&format!("{new}/a.txt")], "{at}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_edited_while_it_was_renamed_elsewhere_by_case_or_accents_keeps_its_edit() {
    let (on_a, on_b) = (noise(30_000, 8), noise(30_000, 9));
    for (old, new) in [("Foo.txt", "foo.txt"), ("\u{627}\u{654}.txt", "\u{623}.txt")] {
        for a_first in [false, true] {
            for edited_on_a in [false, true] {
                let at = format!("{old} -> {new}, a first: {a_first}, edited on a: {edited_on_a}");
                let (a, b) = (Device::new(1), Device::folding(2));
                a.write_at(old, &noise(30_000, 5), 0);
                a.sync.scan().await.unwrap();
                b.pull_from(&a).await;
                std::fs::rename(a.root.join(old), a.root.join(new)).unwrap();
                if edited_on_a {
                    a.write_at(new, &on_a, 30);
                }
                a.sync.scan().await.unwrap();
                b.write_at(old, &on_b, 60);
                rounds_losing_nothing(&a, &b, a_first, &[], &at).await;
                assert_eq!(on_b, a.files()[new], "{at}");
                assert!(!edited_on_a || a.holds(&on_a), "{at}: {:?}", names_of(&a));
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rename_and_its_opposite_on_two_devices_settle_on_one_name() {
    // Each device renamed the file to the name the other had left: neither may wait for the other.
    let (a, b) = (Device::new(1), Device::folding(2));
    a.write("Foo.txt", b"one");
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    for d in [&a, &b] {
        std::fs::rename(d.root.join("Foo.txt"), d.root.join("foo.txt")).unwrap();
        d.sync.scan().await.unwrap();
    }
    std::fs::rename(b.root.join("foo.txt"), b.root.join("Foo.txt")).unwrap();
    rounds_losing_nothing(&a, &b, false, &[b"one"], "opposite renames").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_that_cannot_tell_two_spellings_apart_keeps_its_files_and_says_so() {
    let folding = common::Folding {
        android: true,
        cannot_tell: true,
    };
    let (a, b) = folder_renamed_on_a("Docs", "docs", Device::with_folding(2, Some(folding)));
    let before = b.files();
    for _ in 0..2 {
        let r = b.pull_from(&a).await;
        assert_eq!(vec!["Docs", "docs"], r.clashes, "{r:?}");
        assert_eq!(before, b.files(), "{r:?}");
    }
    assert_eq!(0, b.bin_count());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_moved_while_its_folder_was_renamed_is_not_fetched_again() {
    for (old, new) in FOLDER_RENAMES {
        let (a, b) = folder_renamed_on_a(old, new, Device::new(2));
        // Out of the folder, and to another name in it.
        std::fs::create_dir(a.root.join("out")).unwrap();
        std::fs::rename(a.root.join(new).join("a.txt"), a.root.join("out/a.txt")).unwrap();
        std::fs::rename(a.root.join(new).join("sub/b.txt"), a.root.join(new).join("c.txt")).unwrap();
        std::fs::remove_dir(a.root.join(new).join("sub")).unwrap();
        a.sync.scan().await.unwrap();
        let r = b.pull_from(&a).await;
        let at = format!("{old} -> {new}: {r:?}");
        assert_eq!((0, 0), (r.bytes_fetched as usize, r.deferred), "{at}");
        assert_eq!(a.files(), b.files(), "{at}");
        assert_eq!(dirs(&a), dirs(&b), "{at}");
        a.pull_from(&b).await;
        assert_eq!(dirs(&a), dirs(&b), "{at}");
        assert_eq!(a.files(), b.files(), "{at}");
    }
}

/// A renamed the folder and moved `a.txt` out of it; B has pulled nothing of that.
fn renamed_and_moved_out() -> (Device, Device) {
    let (a, b) = folder_renamed_on_a("Docs", "docs", Device::new(2));
    std::fs::create_dir(a.root.join("out")).unwrap();
    std::fs::rename(a.root.join("docs/a.txt"), a.root.join("out/a.txt")).unwrap();
    std::fs::rename(a.root.join("docs/sub"), a.root.join("out/sub")).unwrap();
    let rt = tokio::runtime::Handle::current();
    tokio::task::block_in_place(|| rt.block_on(a.sync.scan())).unwrap();
    (a, b)
}

/// Where the pull stops between the rename and the deletion, the moved files are left at both places,
/// the same on both devices. Nothing else may differ, and most stops leave nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_moved_out_of_a_renamed_folder_is_moved_or_copied_wherever_the_pull_stops() {
    let (mut moved, mut copied) = (0, 0);
    for_each_stop_of_a_pull(renamed_and_moved_out, |at, a, b, at_stop| {
        assert!(at_stop.values().any(|v| *v == noise(300_000, 5)), "{at}");
        let (left, names): (Vec<_>, Vec<_>) = names_of(a).into_iter().partition(|n| n.starts_with("docs/"));
        assert_eq!(vec!["other.txt", "out/a.txt", "out/sub/b.txt"], names, "{at}");
        for n in &left {
            assert_eq!(a.files()[n], a.files()[&n.replace("docs/", "out/")], "{at}");
        }
        *(if left.is_empty() { &mut moved } else { &mut copied }) += 1;
        assert_eq!(a.files(), b.files(), "{at}");
        assert_eq!(dirs(a), dirs(b), "{at}");
    })
    .await;
    assert!(moved > 0 && copied > 0, "{moved} {copied}");
}

/// A file a rule leaves out here, in a folder another device renamed by case, moves along on this
/// disk and is still told to no one, under either name: a third device keeps its copy.
#[tokio::test(flavor = "multi_thread")]
async fn a_left_out_file_in_a_followed_folder_rename_is_told_to_no_one() {
    let (a, mut b, c) = (Device::new(1), Device::new(2), Device::new(3));
    a.write("Docs/a.txt", b"a");
    a.write("Docs/x.txt", b"x");
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    c.pull_from(&a).await;
    b.pair.ordered_rules = Some(vec!["x.txt".into()]);
    b.restart(None);
    b.sync.scan().await.unwrap();
    std::fs::rename(a.root.join("Docs"), a.root.join("docs")).unwrap();
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    assert_eq!(b"x".to_vec(), b.files()["docs/x.txt"]);
    let told = c.link_to(&b).changes_since(SHARE, 0, 1000).await.unwrap();
    let told: Vec<String> = told.entries.into_iter().map(|(k, _)| k).collect();
    assert!(told.contains(&"docs/a.txt".to_owned()), "{told:?}");
    assert!(!told.iter().any(|k| k.ends_with("x.txt")), "{told:?}");
    c.pull_from(&b).await;
    assert!(c.files().values().any(|v| v == b"x"), "{:?}", c.files().keys());
    // The rule goes: no history of the old name is left to go on with, and all end the same.
    let index = b.store.lock().load_index("p").unwrap().unwrap();
    assert!(!index.entries.contains_key("Docs/x.txt"));
    a.write("docs/x.txt", b"edited on A meanwhile");
    b.write("docs/x.txt", b"edited on B under the rule");
    set_rules(&mut b, &[]);
    settle(&[&a, &b, &c]).await;
    assert!(c.holds(b"edited on A meanwhile") && c.holds(b"edited on B under the rule"));
}

/// Answers with the index, then gives no chunks: the connection broke after the plan.
struct NoChunks(LocalLink);

#[async_trait::async_trait]
impl PeerLink for NoChunks {
    fn peer(&self) -> DeviceId {
        self.0.peer()
    }
    async fn shared(&self) -> wasl_net::PeerResult<Vec<ShareId>> {
        self.0.shared().await
    }
    async fn changes_since(&self, p: ShareId, s: u64, l: usize) -> wasl_net::PeerResult<wasl_net::IndexPage> {
        self.0.changes_since(p, s, l).await
    }
    async fn chunk_list(
        &self,
        _: ShareId,
        _: &str,
        _: wasl_chunk::Hash,
    ) -> wasl_net::PeerResult<wasl_chunk::ChunkList> {
        Err(wasl_net::PeerError::Remote("gone".into()))
    }
    async fn chunk(&self, _: ShareId, _: wasl_chunk::Hash) -> wasl_net::PeerResult<Vec<u8>> {
        Err(wasl_net::PeerError::Remote("gone".into()))
    }
    async fn notify(&self, p: ShareId, seq: u64) -> wasl_net::PeerResult<()> {
        self.0.notify(p, seq).await
    }
    async fn pair(&self, r: wasl_net::PairRound) -> wasl_net::PeerResult<wasl_net::PairReply> {
        self.0.pair(r).await
    }
    async fn group_ops(&self, h: Vec<wasl_net::OpId>) -> wasl_net::PeerResult<Vec<wasl_net::GroupOp>> {
        self.0.group_ops(h).await
    }
    async fn group_changed(&self) -> wasl_net::PeerResult<()> {
        self.0.group_changed().await
    }
    async fn offers(&self) -> wasl_net::PeerResult<Vec<wasl_net::Offer>> {
        self.0.offers().await
    }
    async fn addresses(
        &self,
        ours: Vec<std::net::SocketAddr>,
    ) -> wasl_net::PeerResult<Vec<std::net::SocketAddr>> {
        self.0.addresses(ours).await
    }
    async fn about(&self) -> wasl_net::PeerResult<wasl_net::peer::About> {
        self.0.about().await
    }
}

/// The connection breaks after the plan: the new copy is made from what is here, and only then the
/// file goes from its old place.
#[tokio::test(flavor = "multi_thread")]
async fn a_moved_file_needs_no_connection_to_move() {
    let (a, b) = renamed_and_moved_out();
    b.sync.scan().await.unwrap();
    b.sync.pull(&NoChunks(b.link_to(&a))).await.unwrap();
    assert_eq!(a.files(), b.files());
}

/// The new copy cannot be made here, as another file has its name in other letters. The text stays
/// at its old place, and no pull waits for it to go.
#[tokio::test(flavor = "multi_thread")]
async fn a_moved_file_whose_new_name_is_taken_here_stays_at_its_old_place() {
    let (a, b) = (Device::new(1), Device::new(2));
    a.write("Docs/a.txt", b"moved");
    a.write("Docs/b.txt", b"b");
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    std::fs::rename(a.root.join("Docs"), a.root.join("docs")).unwrap();
    std::fs::rename(a.root.join("docs/a.txt"), a.root.join("moved.txt")).unwrap();
    a.sync.scan().await.unwrap();
    b.write("MOVED.TXT", b"another file");
    let r = b.pull_from(&a).await;
    assert_eq!(["MOVED.TXT", "moved.txt"], r.clashes[..]);
    assert_eq!(["MOVED.TXT", "docs/a.txt", "docs/b.txt"], names_of(&b)[..]);
    std::fs::rename(b.root.join("MOVED.TXT"), b.root.join("mine.txt")).unwrap();
    settle(&[&a, &b]).await;
    assert!(b.holds(b"moved") && b.holds(b"another file"));
}

#[tokio::test(flavor = "multi_thread")]
async fn two_spellings_inside_a_renamed_folder_are_still_reported() {
    // Accents, so that both files exist on a disk that folds only case. macOS folds these too.
    let (nfc, nfd) = ("caf\u{e9}.txt", "cafe\u{301}.txt");
    let (a, b) = (Device::new(1), Device::new(2));
    a.write(&format!("Docs/{nfc}"), b"one");
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    b.write(&format!("Docs/{nfd}"), b"two");
    if b.files().len() < 2 {
        return;
    }
    std::fs::rename(a.root.join("Docs"), a.root.join("docs")).unwrap();
    a.sync.scan().await.unwrap();
    let mut last = PullReport::default();
    for _ in 0..2 {
        last = b.pull_from(&a).await;
        assert_eq!(2, last.clashes.len(), "both names are reported: {last:?}");
        assert!(b.holds(b"one") && b.holds(b"two"), "{last:?}");
    }
    assert!(
        names_of(&b).iter().all(|n| n.starts_with("docs/")),
        "{:?}",
        names_of(&b)
    );
    // The person renames one of the two, as for any clash.
    std::fs::rename(b.root.join("docs").join(nfd), b.root.join("docs/two.txt")).unwrap();
    rounds_losing_nothing(&a, &b, false, &[b"one"], &format!("{last:?}")).await;
    assert!(a.holds(b"two"));
}

#[tokio::test(flavor = "multi_thread")]
async fn three_devices_settle_after_a_folder_rename_and_an_edit() {
    // C hears of B's edit and new file before it hears of A's rename, or after.
    let (edit, made) = (noise(300_000, 9), noise(9_000, 11));
    for (old, new) in FOLDER_RENAMES {
        for order in [[0, 1, 2], [2, 1, 0], [1, 2, 0], [0, 2, 1]] {
            let at = format!("{old} -> {new}, {order:?}");
            let c = Device::folding(3);
            let (a, b) = (Device::new(1), Device::new(2));
            a.write(&format!("{old}/a.txt"), &noise(300_000, 5));
            a.write(&format!("{old}/sub/b.txt"), &noise(20_000, 6));
            a.sync.scan().await.unwrap();
            b.pull_from(&a).await;
            c.pull_from(&a).await;
            std::fs::rename(a.root.join(old), a.root.join(new)).unwrap();
            a.sync.scan().await.unwrap();
            b.write_at(&format!("{old}/a.txt"), &edit, 60);
            b.write(&format!("{old}/made.txt"), &made);
            b.sync.scan().await.unwrap();
            let all = [&a, &b, &c];
            for round in 0..4 {
                for on in order {
                    all[on].sync.scan().await.unwrap();
                    for from in order.into_iter().filter(|f| *f != on) {
                        // One scan, then a pull from each device, as a run does it.
                        let had = all[on].holds(&made);
                        let r = all[on].sync.pull(&all[on].link_to(all[from])).await.unwrap();
                        let at = format!("{at}, round {round}, {on} from {from}: {r:?}");
                        assert!(all[on].holds(&noise(20_000, 6)), "{at}");
                        assert!(!had || all[on].holds(&made), "{at}: {:?}", names_of(all[on]));
                    }
                }
            }
            assert_eq!(a.files(), b.files(), "{at}");
            assert_eq!(a.files(), c.files(), "{at}");
            assert_eq!(edit, a.files()[&format!("{new}/a.txt")], "{at}");
            assert_eq!(made, a.files()[&format!("{new}/made.txt")], "{at}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_renamed_and_its_opposite_on_two_devices_settle_on_one_name() {
    let (a, b) = folder_renamed_on_a("Docs", "docs", Device::folding(2));
    let sub = noise(20_000, 6);
    for to in ["docs", "Docs"] {
        let from = if to == "docs" { "Docs" } else { "docs" };
        std::fs::rename(b.root.join(from), b.root.join(to)).unwrap();
        b.sync.scan().await.unwrap();
    }
    rounds_losing_nothing(&a, &b, true, &[&sub], "opposite folder renames").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_deleted_while_its_folder_was_renamed_does_not_come_back() {
    for (old, new) in FOLDER_RENAMES {
        let (a, b) = (Device::new(1), Device::new(2));
        a.write(&format!("{old}/a.txt"), &noise(30_000, 5));
        a.write(&format!("{old}/c.txt"), &noise(30_000, 6));
        a.sync.scan().await.unwrap();
        b.pull_from(&a).await;
        std::fs::remove_file(a.root.join(old).join("c.txt")).unwrap();
        std::fs::rename(a.root.join(old), a.root.join(new)).unwrap();
        a.sync.scan().await.unwrap();
        for _ in 0..2 {
            b.pull_from(&a).await;
            a.pull_from(&b).await;
        }
        let at = format!("{old} -> {new}");
        assert_eq!(vec![format!("{new}/a.txt")], names_of(&b), "{at}");
        assert_eq!(vec![format!("{new}/a.txt")], names_of(&a), "{at}");
    }
}

/// The same with a file B leaves out in the folder, so its old name can't simply go: the folder
/// waits for its rename, it is not brought back under the old name.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_renamed_with_a_deletion_and_a_left_out_file_in_it_is_renamed() {
    for (old, new) in FOLDER_RENAMES {
        let (a, b) = (Device::folding(1), Device::folding(2));
        a.write(".waslignore", b"*.tmp\n");
        a.write(&format!("{old}/a.txt"), b"a");
        a.write(&format!("{old}/c.txt"), b"c");
        a.sync.scan().await.unwrap();
        b.pull_from(&a).await;
        b.write(&format!("{old}/mine.tmp"), b"left out");
        std::fs::remove_file(a.root.join(old).join("c.txt")).unwrap();
        std::fs::rename(a.root.join(old), a.root.join(new)).unwrap();
        a.sync.scan().await.unwrap();
        for _ in 0..3 {
            b.pull_from(&a).await;
            a.pull_from(&b).await;
        }
        let at = format!("{old} -> {new}");
        let here = [".waslignore".to_owned(), format!("{new}/a.txt")];
        assert_eq!(here.to_vec(), names_of(&a), "{at}");
        assert!(b.pull_from(&a).await.clashes.is_empty(), "{at}");
        assert!(names_of(&b).contains(&here[1]), "{at}: {:?}", names_of(&b));
        assert!(b.files().values().any(|t| t == b"left out"), "{at}");
    }
}

/// Every folder under `d`'s folder, by relative path.
fn dirs(d: &Device) -> Vec<String> {
    fn walk_dirs(root: &Path, dir: &Path, out: &mut Vec<String>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                out.push(p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/"));
                walk_dirs(root, &p, out);
            }
        }
    }
    let mut out = Vec::new();
    walk_dirs(&d.root, &d.root, &mut out);
    out.sort();
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_rename_stopped_anywhere_ends_under_one_of_its_names_with_all_its_files() {
    let edit = noise(300_000, 9);
    for ((old, new), edited) in FOLDER_RENAMES.into_iter().flat_map(|r| [(r, false), (r, true)]) {
        let make = || {
            let (a, b) = folder_renamed_on_a(old, new, Device::new(2));
            if edited {
                b.write_at(&format!("{old}/a.txt"), &edit, 60);
            }
            (a, b)
        };
        let on_b = if edited { edit.clone() } else { noise(300_000, 5) };
        let all = |d: &Device, dir: &str| {
            let names = names_of(d);
            names.contains(&format!("{dir}/a.txt")) && names.contains(&format!("{dir}/sub/b.txt"))
        };
        // The folders, not only the files: exactly the folder and its subfolder, under one name.
        let tree = |dir: &str| vec![dir.to_owned(), format!("{dir}/sub")];
        let (a, mut b) = make();
        let plan = FaultPlan::counting();
        b.restart(Some(plan.clone()));
        b.sync.scan().await.unwrap();
        b.sync.pull(&b.link_to(&a)).await.unwrap();
        let points = plan.seen();
        assert!(
            points.contains(&Point::BeforeRename),
            "{old} -> {new}: {points:?}"
        );
        // The rename is the only change to a file or folder here, so it is stopped before and after.
        assert!(points.contains(&Point::AfterRename), "{old} -> {new}: {points:?}");
        for (i, point) in points.iter().enumerate() {
            let (a, mut b) = make();
            let plan = FaultPlan::stop_at(i);
            b.restart(Some(plan.clone()));
            b.sync.scan().await.unwrap();
            let at = format!("{old} -> {new}, edited: {edited}, {point:?} (#{i})");
            assert!(b.sync.pull(&b.link_to(&a)).await.is_err(), "{at}");
            // At the stop the folder is under one of its names, with everything in it, and no
            // second folder or leftover half exists.
            assert!(all(&b, old) || all(&b, new), "{at}: {:?}", names_of(&b));
            let d = dirs(&b);
            assert!(d == tree(old) || d == tree(new), "{at}: folders {d:?}");
            assert_eq!(a.files().len(), b.files().len(), "{at}: no file lost or doubled");
            assert!(b.holds(&on_b), "{at}: {:?}", names_of(&b));
            b.restart(None);
            for _ in 0..3 {
                b.pull_from(&a).await;
                a.pull_from(&b).await;
            }
            assert!(
                all(&b, new),
                "{at}: the next runs finish the rename: {:?}",
                names_of(&b)
            );
            assert_eq!(tree(new), dirs(&b), "{at}: the folders after the restart");
            assert_eq!(a.files(), b.files(), "{at}");
            assert_eq!(on_b, b.files()[&format!("{new}/a.txt")], "{at}");
            assert_eq!(0, b.bin_count() + a.bin_count(), "{at}: a rename bins nothing");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_rename_with_renames_inside_stopped_anywhere_ends_the_same() {
    // The folder, a folder in it and a file in that were all renamed by case: more than one rename
    // here, so a stop leaves some done and some not.
    let edit = noise(30_000, 9);
    let make = || {
        let (a, b) = (Device::new(1), Device::new(2));
        a.write("Docs/a.txt", &noise(30_000, 5));
        a.write("Docs/Sub/B.txt", &noise(30_000, 6));
        let rt = tokio::runtime::Handle::current();
        tokio::task::block_in_place(|| {
            rt.block_on(async {
                a.sync.scan().await.unwrap();
                b.pull_from(&a).await;
                for (from, to) in [
                    ("Docs/Sub/B.txt", "Docs/Sub/b.txt"),
                    ("Docs/Sub", "Docs/sub"),
                    ("Docs", "docs"),
                ] {
                    std::fs::rename(a.root.join(from), a.root.join(to)).unwrap();
                }
                a.sync.scan().await.unwrap();
            })
        });
        b.write_at("Docs/a.txt", &edit, 60);
        (a, b)
    };
    for_each_stop_of_a_pull(make, |at, a, b, at_stop| {
        assert_eq!(2, at_stop.len(), "{at}: {:?}", at_stop.keys());
        assert_eq!(edit, a.files()["docs/a.txt"], "{at}");
        assert_eq!(noise(30_000, 6), a.files()["docs/sub/b.txt"], "{at}");
        assert_eq!(a.files(), b.files(), "{at}");
        assert_eq!(vec!["docs", "docs/sub"], dirs(b), "{at}");
        assert_eq!(0, a.bin_count() + b.bin_count(), "{at}");
    })
    .await;
}

// ---------------------------------------------------------------- names the disk refuses (wasl#18)

// Device A is a Linux or macOS folder, which holds names a Windows folder refuses; creating them
// needs such a disk, so the test runs there. The mapping itself is tested on every OS in wasl-core.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn names_a_windows_disk_refuses_arrive_mapped_and_go_back_under_the_original() {
    let awkward = ["CON", "aux.txt", "report.", "notes ", "ab:c.txt"];
    let (a, b) = (Device::new(1), Device::windows(2));
    for n in awkward {
        a.write(n, format!("from A: {n}").as_bytes());
    }
    a.write("plain.txt", b"plain");
    a.sync.scan().await.unwrap();
    let r = b.pull_from(&a).await;
    assert_eq!(
        (0, 0, awkward.len() + 1),
        (r.deferred, r.rejected, r.received),
        "{r:?}"
    );
    let local = b.files();
    assert_eq!(awkward.len() + 1, local.len(), "{:?}", names_of(&b));
    for (name, body) in &local {
        assert_eq!(
            None,
            wasl_core::names::refusal(name, wasl_core::names::NameRules::drive(true)),
            "{name}"
        );
        assert!(
            body == b"plain" || awkward.iter().any(|n| body == format!("from A: {n}").as_bytes()),
            "{name}"
        );
    }
    // Stable: nothing is fetched or deferred again.
    let again = b.pull_from(&a).await;
    assert_eq!(
        (0, 0, 0),
        (again.deferred, again.received, again.bytes_fetched as usize)
    );
    // Edited here, the files go back to A under their original names, not as new ones.
    for name in local.keys() {
        if name != "plain.txt" {
            b.write(name, b"edited on B");
        }
    }
    b.sync.scan().await.unwrap();
    let back = a.pull_from(&b).await;
    assert_eq!(0, back.deferred, "{back:?}");
    let files = a.files();
    assert_eq!(awkward.len() + 1, files.len(), "{:?}", names_of(&a));
    for n in awkward {
        assert_eq!(
            Some(&b"edited on B".to_vec()),
            files.get(n),
            "{n}: {:?}",
            names_of(&a)
        );
    }
}

// ---------------------------------------------------------------- names and the apply layer (wasl#41)

/// A link to a peer that spells one key another way: `from` as the peer holds it is told to this
/// device as `to` (a name its own disk could not have made), and asked for again as `from`.
struct TamperLink {
    inner: LocalLink,
    from: &'static str,
    to: &'static str,
}

#[async_trait::async_trait]
impl PeerLink for TamperLink {
    fn peer(&self) -> DeviceId {
        self.inner.peer()
    }
    async fn shared(&self) -> wasl_net::PeerResult<Vec<ShareId>> {
        self.inner.shared().await
    }
    async fn changes_since(
        &self,
        p: ShareId,
        since: u64,
        limit: usize,
    ) -> wasl_net::PeerResult<wasl_net::IndexPage> {
        let mut page = self.inner.changes_since(p, since, limit).await?;
        for (k, _) in &mut page.entries {
            if k == self.from {
                *k = self.to.to_owned();
            }
        }
        Ok(page)
    }
    async fn chunk_list(
        &self,
        p: ShareId,
        key: &str,
        b: wasl_chunk::Hash,
    ) -> wasl_net::PeerResult<wasl_chunk::ChunkList> {
        let key = if key == self.to { self.from } else { key };
        self.inner.chunk_list(p, key, b).await
    }
    async fn chunk(&self, p: ShareId, h: wasl_chunk::Hash) -> wasl_net::PeerResult<Vec<u8>> {
        self.inner.chunk(p, h).await
    }
    async fn notify(&self, p: ShareId, seq: u64) -> wasl_net::PeerResult<()> {
        self.inner.notify(p, seq).await
    }
    async fn pair(&self, r: wasl_net::PairRound) -> wasl_net::PeerResult<wasl_net::PairReply> {
        self.inner.pair(r).await
    }
    async fn group_ops(&self, h: Vec<wasl_net::OpId>) -> wasl_net::PeerResult<Vec<wasl_net::GroupOp>> {
        self.inner.group_ops(h).await
    }
    async fn group_changed(&self) -> wasl_net::PeerResult<()> {
        self.inner.group_changed().await
    }
    async fn offers(&self) -> wasl_net::PeerResult<Vec<wasl_net::Offer>> {
        self.inner.offers().await
    }

    async fn addresses(
        &self,
        ours: Vec<std::net::SocketAddr>,
    ) -> wasl_net::PeerResult<Vec<std::net::SocketAddr>> {
        self.inner.addresses(ours).await
    }

    async fn about(&self) -> wasl_net::PeerResult<wasl_net::peer::About> {
        self.inner.about().await
    }
}

/// The name a Windows disk gives `key` on this device's side of a pull.
fn windows_name(key: &str) -> String {
    key.split('/')
        .map(|p| wasl_core::names::to_local_name_with(p, wasl_core::names::NameRules::device(true)))
        .collect::<Vec<_>>()
        .join("/")
}

/// `b` pulls from `a` through a link that tells one of `a`'s keys under another spelling. Names a
/// Windows host refuses cannot be made in `a`'s own folder there, so the peer's key is what the
/// test changes, on every OS alike.
async fn pull_tampered(b: &Device, a: &Device, from: &'static str, to: &'static str) -> PullReport {
    b.sync.scan().await.unwrap();
    let link = TamperLink {
        inner: b.link_to(a),
        from,
        to,
    };
    b.sync.pull(&link).await.unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_peer_key_with_a_drive_like_prefix_skips_only_that_file() {
    // The key reaches this device from a peer whose disk holds `a:b.txt`; ours may not.
    for windows in [false, true] {
        let a = Device::new(1);
        a.write("plain.txt", b"plain");
        a.write("a_b.txt", b"colon");
        a.sync.scan().await.unwrap();
        let b = if windows {
            Device::windows(2)
        } else {
            Device::new(2)
        };
        b.sync.scan().await.unwrap();
        let link = TamperLink {
            inner: b.link_to(&a),
            from: "a_b.txt",
            to: "a:b.txt",
        };
        let r = b
            .sync
            .pull(&link)
            .await
            .unwrap_or_else(|e| panic!("windows: {windows}: one odd name must not fail the pull: {e}"));
        let at = format!("windows: {windows}: {r:?}");
        assert_eq!(0, r.deferred, "{at}");
        assert_eq!(Some(&b"plain".to_vec()), b.files().get("plain.txt"), "{at}");
        // A Windows disk (and a Windows host's own folder) holds it under a look-alike name; any
        // other disk has no way to and refuses it.
        if windows || cfg!(windows) {
            assert!(r.refused.is_empty(), "{at}");
            assert_eq!(
                Some(&b"colon".to_vec()),
                b.files().get(&windows_name("a:b.txt")),
                "{at}: {:?}",
                names_of(&b)
            );
        } else {
            assert_eq!(vec!["a:b.txt".to_owned()], r.refused, "{at}");
            assert_eq!(1, r.rejected, "{at}");
            assert_eq!(vec!["plain.txt".to_owned()], names_of(&b), "{at}");
        }
        // Skipped for good: the next pull does not read it again.
        let again = b.sync.pull(&link).await.unwrap();
        assert_eq!(
            (0, 0, 0),
            (again.deferred, again.received, again.rejected),
            "{at}: {again:?}"
        );
        assert!(again.refused.is_empty(), "{at}: {again:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn names_a_windows_disk_maps_to_one_name_are_a_clash_until_one_is_renamed() {
    // `REPORT~1.DOC` looks like a short name, so a Windows disk keeps it as `REPORT～1.DOC`,
    // which the peer holds as a different file.
    let (a, b) = (Device::new(1), Device::windows(2));
    a.write("REPORT_1.DOC", b"tilde");
    a.write("REPORT\u{ff5e}1.DOC", b"wide tilde");
    a.write("plain.txt", b"plain");
    a.sync.scan().await.unwrap();
    let r = pull_tampered(&b, &a, "REPORT_1.DOC", "REPORT~1.DOC").await;
    assert_eq!(
        vec!["REPORT~1.DOC".to_owned(), "REPORT\u{ff5e}1.DOC".to_owned()],
        r.clashes,
        "{r:?}"
    );
    assert_eq!(2, r.deferred, "{r:?}");
    assert_eq!(
        vec!["plain.txt".to_owned()],
        names_of(&b),
        "neither of the pair is written: {r:?}"
    );
    // The clash is read again until one is renamed on the peer.
    let still = pull_tampered(&b, &a, "REPORT_1.DOC", "REPORT~1.DOC").await;
    assert_eq!(2, still.deferred, "{still:?}");
    std::fs::rename(a.root.join("REPORT\u{ff5e}1.DOC"), a.root.join("report2.doc")).unwrap();
    a.sync.scan().await.unwrap();
    let r = pull_tampered(&b, &a, "REPORT_1.DOC", "REPORT~1.DOC").await;
    assert_eq!((0, 0), (r.deferred, r.clashes.len()), "{r:?}");
    assert_eq!(3, b.files().len(), "{:?}", names_of(&b));
    assert_eq!(
        Some(&b"tilde".to_vec()),
        b.files().get(&windows_name("REPORT~1.DOC"))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_file_under_the_look_alike_of_a_deleted_name_is_not_the_deleted_one() {
    let (a, b) = (Device::new(1), Device::windows(2));
    a.write("REPORT_1.DOC", b"old");
    a.sync.scan().await.unwrap();
    pull_tampered(&b, &a, "REPORT_1.DOC", "REPORT~1.DOC").await;
    assert_eq!(1, b.files().len(), "{:?}", names_of(&b));
    std::fs::remove_file(a.root.join("REPORT_1.DOC")).unwrap();
    a.sync.scan().await.unwrap();
    pull_tampered(&b, &a, "REPORT_1.DOC", "REPORT~1.DOC").await;
    assert!(b.files().is_empty(), "{:?}", names_of(&b));
    // Made on B under the name its disk used to give the deleted file: a new file, found under
    // its own name, not the deleted one's key coming back to life.
    let own = windows_name("REPORT~1.DOC");
    b.write(&own, b"new");
    b.sync.scan().await.unwrap();
    let page = a.link_to(&b).changes_since(SHARE, 0, 100).await.unwrap();
    let state: BTreeMap<&str, bool> = page
        .entries
        .iter()
        .map(|(k, v)| (k.as_str(), v.deleted))
        .collect();
    assert_eq!(Some(&false), state.get(own.as_str()), "{state:?}");
    assert_eq!(
        Some(&true),
        state.get("REPORT~1.DOC"),
        "the deleted key stays deleted: {state:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_name_the_disk_refuses_is_skipped_and_named_and_not_tried_again() {
    let (a, b) = (Device::new(1), Device::refusing(2));
    a.write("REPORT_1.DOC", b"refused");
    a.write("fine.txt", b"fine");
    a.sync.scan().await.unwrap();
    let r = pull_tampered(&b, &a, "REPORT_1.DOC", "REPORT~1.DOC").await;
    assert_eq!(vec!["REPORT~1.DOC".to_owned()], r.refused, "{r:?}");
    assert_eq!((0, 1), (r.deferred, r.received), "{r:?}");
    assert_eq!(vec!["fine.txt".to_owned()], names_of(&b));
    let again = pull_tampered(&b, &a, "REPORT_1.DOC", "REPORT~1.DOC").await;
    assert_eq!((0, 0), (again.deferred, again.received), "{again:?}");
}

/// A's text won over B's, then went before B had read it: B's is the one left, so A takes it.
#[tokio::test(flavor = "multi_thread")]
async fn a_text_that_lost_is_read_again_when_the_one_that_won_is_deleted() {
    let (a, b) = (Device::new(1), Device::new(2));
    b.write("x.txt", b"older on B");
    b.sync.scan().await.unwrap();
    std::thread::sleep(std::time::Duration::from_millis(30));
    a.write("x.txt", b"newer on A");
    a.pull_from(&b).await;
    std::fs::remove_file(a.root.join("x.txt")).unwrap();
    a.sync.scan().await.unwrap();
    for _ in 0..3 {
        b.pull_from(&a).await;
        a.pull_from(&b).await;
    }
    let left = BTreeMap::from([("x.txt".to_owned(), b"older on B".to_vec())]);
    assert_eq!((&left, &left), (&a.files(), &b.files()));
}

/// The same without a deletion: A's text won over B's, then A put one with an older time in its
/// place before B had read it. Now B's wins, and both end with both texts.
#[tokio::test(flavor = "multi_thread")]
async fn a_text_that_lost_is_read_again_when_the_one_that_won_gets_an_older_time() {
    let (a, b) = (Device::new(1), Device::new(2));
    let put = |d: &Device, text: &str, at: u64| {
        d.write("x.txt", text.as_bytes());
        let f = std::fs::File::options()
            .write(true)
            .open(d.root.join("x.txt"))
            .unwrap();
        f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(at))
            .unwrap();
    };
    put(&b, "on B", 1_700_000_500);
    b.sync.scan().await.unwrap();
    put(&a, "newer on A", 1_700_000_900);
    a.pull_from(&b).await;
    put(&a, "older on A", 1_700_000_100);
    a.sync.scan().await.unwrap();
    for _ in 0..3 {
        b.pull_from(&a).await;
        a.pull_from(&b).await;
    }
    assert_eq!(a.files(), b.files());
    assert_eq!(a.files()["x.txt"], b"on B");
    assert!(a.files().values().any(|t| t == b"older on A"), "kept as a copy");
}

/// A file saved again after the scan listed it and before the scan read it: the other device gets
/// the text that was read, or the one after it, and is not left without the file.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_saved_while_the_scan_reads_it_still_reaches_the_other_device() {
    let (a, b) = (Device::new(1), Device::new(2));
    let bin = tempfile::tempdir().unwrap();
    let slow = Arc::new(common::SlowOpens {
        delay: std::time::Duration::from_millis(600),
        ..Default::default()
    });
    let slow_scan = DeviceSync::new(
        a.store.clone(),
        common::slow_opens_fs(Arc::new(StdFs::new(&a.root, bin.path())), slow),
        a.pair.clone(),
        SHARE,
        a.key.id(),
        a.clock.clone(),
    );
    a.write("x.txt", b"short");
    let save = async {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        a.write("x.txt", b"a longer text");
    };
    let (scanned, ()) = tokio::join!(slow_scan.scan(), save);
    scanned.unwrap();
    for _ in 0..3 {
        b.pull_from(&a).await;
        a.pull_from(&b).await;
    }
    let both = BTreeMap::from([("x.txt".to_owned(), b"a longer text".to_vec())]);
    assert_eq!((&both, &both), (&a.files(), &b.files()));
}

/// A puts a file where a folder was while B edits a file in the folder: both texts stay.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_replaced_by_a_file_while_a_file_in_it_is_edited_keeps_both() {
    let (a, b) = (Device::new(1), Device::new(2));
    a.write("d/f.txt", b"one");
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    b.write("d/f.txt", b"edited on B");
    std::fs::remove_dir_all(a.root.join("d")).unwrap();
    a.write("d", b"a file now");
    a.sync.scan().await.unwrap();
    for _ in 0..3 {
        b.pull_from(&a).await;
        a.pull_from(&b).await;
    }
    assert_eq!(a.pull_from(&b).await, PullReport::default());
    assert_eq!(a.files(), b.files());
    let texts: Vec<Vec<u8>> = a.files().into_values().collect();
    assert_eq!(texts, [b"a file now".to_vec(), b"edited on B".to_vec()]);
}

/// A puts a file where a folder was and nobody else changed anything: that is what everyone gets.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_replaced_by_a_file_is_replaced_everywhere() {
    let (a, b) = (Device::new(1), Device::new(2));
    a.write("d/f.txt", b"one");
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    std::fs::remove_dir_all(a.root.join("d")).unwrap();
    a.write("d", b"a file now");
    for _ in 0..2 {
        a.sync.scan().await.unwrap();
        b.pull_from(&a).await;
        a.pull_from(&b).await;
    }
    let left = BTreeMap::from([("d".to_owned(), b"a file now".to_vec())]);
    assert_eq!((&left, &left), (&a.files(), &b.files()));
}

/// A folder deleted on A holds a file that B leaves out: the folder stays on B and comes
/// back on A, without what was deleted.
#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_folder_that_still_holds_a_left_out_file_settles() {
    let (a, b) = (Device::new(1), Device::new(2));
    a.write("d/f.txt", b"one");
    a.write("d/e/g.txt", b"two");
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    b.write(".waslignore", b"*.tmp\n");
    b.write("d/e/mine.tmp", b"left out");
    std::fs::remove_dir_all(a.root.join("d")).unwrap();
    a.sync.scan().await.unwrap();
    for _ in 0..3 {
        b.pull_from(&a).await;
        a.pull_from(&b).await;
    }
    assert_eq!(b.pull_from(&a).await, PullReport::default());
    assert_eq!(a.pull_from(&b).await, PullReport::default());
    assert!(
        a.root.join("d/e").is_dir(),
        "it stays on B, so it is back on A, empty"
    );
    assert!(!a.root.join("d/e/mine.tmp").exists() && !b.root.join("d/f.txt").exists());
    assert_eq!(b.files()["d/e/mine.tmp"], b"left out");
}

/// A deletes a folder while B edits a file in it. The edit wins: the file and its folders come
/// back on both, the rest of the folder stays deleted (in the bin on B).
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_deleted_while_a_file_in_it_is_edited_settles() {
    for a_first in [false, true] {
        let (a, b) = (Device::new(1), Device::new(2));
        a.write("d/e/f.txt", b"one");
        a.write("d/e/other.txt", b"other");
        a.write("d/g/h.txt", b"more");
        a.sync.scan().await.unwrap();
        b.pull_from(&a).await;
        b.write("d/e/f.txt", b"edited on B");
        std::fs::remove_dir_all(a.root.join("d")).unwrap();
        a.sync.scan().await.unwrap();
        b.sync.scan().await.unwrap();
        if a_first {
            a.pull_from(&b).await;
        }
        for _ in 0..3 {
            b.pull_from(&a).await;
            a.pull_from(&b).await;
        }
        for (x, y) in [(&a, &b), (&b, &a)] {
            assert_eq!(x.pull_from(y).await, PullReport::default(), "A first: {a_first}");
            assert_eq!(
                x.files(),
                BTreeMap::from([("d/e/f.txt".to_owned(), b"edited on B".to_vec())])
            );
            assert!(!x.root.join("d/g").exists(), "an untouched folder stays deleted");
        }
        assert_eq!(b.bin_count(), 2, "what was deleted is in the bin");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rule_added_later_deletes_nothing_on_the_other_device() {
    // SRS FR-G5: what the new rule covers stays where it is on every device.
    let (mut a, b) = (Device::new(1), Device::new(2));
    a.write("Songs/a.flac", b"a");
    a.write("Podcasts/news.mp3", b"news");
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    a.pull_from(&b).await;

    a.pair.ordered_rules = Some(vec!["/Podcasts".into()]);
    a.restart(None);
    a.sync.scan().await.unwrap();
    let r = b.pull_from(&a).await;
    assert_eq!((0, 0), (r.deleted, b.bin_count()), "{r:?}");
    assert_eq!(a.files(), b.files());

    // A device that joins now is not told of it.
    let c = Device::new(3);
    c.pull_from(&a).await;
    assert_eq!(vec!["Songs/a.flac"], c.files().into_keys().collect::<Vec<_>>());

    // Changed while left out: nothing travels. Once the rule goes, the newer content wins, everyone
    // has it, and the text it replaces is kept.
    a.write("Podcasts/news.mp3", b"newer");
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    assert_eq!(b"news".to_vec(), b.files()["Podcasts/news.mp3"]);
    a.pair.ordered_rules = None;
    a.restart(None);
    a.sync.scan().await.unwrap();
    for (d, conflicts) in [(&b, 1), (&c, 0)] {
        let r = d.pull_from(&a).await;
        assert_eq!((conflicts, 0), (r.conflicts, r.deleted), "{r:?}");
        assert_eq!(b"newer".to_vec(), d.files()["Podcasts/news.mp3"]);
    }
    settle(&[&a, &b, &c]).await;
    assert_eq!(3, a.files().len());
    assert!(texts(&a).contains("news"));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unchanged_file_is_reported_again_once_its_rule_goes() {
    let mut a = Device::new(1);
    a.write("x.txt", b"x");
    a.sync.scan().await.unwrap();
    for rules in [Some(vec!["x.txt".to_owned()]), None] {
        a.pair.ordered_rules = rules;
        a.restart(None);
        a.sync.scan().await.unwrap();
    }
    let c = Device::new(3);
    c.pull_from(&a).await;
    assert_eq!(a.files(), c.files());
}

/// The entry another device had read up to is left out by a rule now: that device reads the folder
/// from the start once, loses nothing, and goes on from there.
#[tokio::test(flavor = "multi_thread")]
async fn a_rule_over_the_last_entry_read_costs_the_others_one_reading() {
    let (mut a, b) = (Device::new(1), Device::new(2));
    a.write("a.txt", b"a");
    a.sync.scan().await.unwrap();
    a.write("z.txt", b"z");
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    let peer = b.link_to(&a).peer().to_string();
    let read = || b.store.lock().peer_since("p", &peer).unwrap();
    let before = read();

    a.pair.ordered_rules = Some(vec!["z.txt".into()]);
    a.restart(None);
    a.sync.scan().await.unwrap();
    let r = b.pull_from(&a).await;
    assert_eq!((0, 0, 0), (r.deleted, r.conflicts, b.bin_count()), "{r:?}");
    assert_eq!(2, b.files().len());
    let after = read();
    assert!(0 < after && after < before, "{after} of {before}");
    b.pull_from(&a).await;
    assert_eq!(after, read(), "settled");

    a.write("a.txt", b"edited");
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    assert_eq!(a.files()["a.txt"], b.files()["a.txt"]);
    assert_eq!(2, b.files().len());
}

/// Links in the folder aren't followed, and rules behind one are named, not lost.
#[cfg(unix)]
#[test]
fn rules_behind_a_link_are_named_as_not_read() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("Music");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(dir.path().join("rules"), "*.tmp").unwrap();
    std::os::unix::fs::symlink("../rules", root.join(".stignore")).unwrap();
    let fs = StdFs::new(&root, dir.path().join("bin"));
    let got = wasl_engine::syncthing_folder(&fs, wasl_proto::Lang::En).unwrap();
    assert!(got.is_syncthing && got.rules.is_empty());
    assert_eq!("syncthing.unreadable", got.problems[0].words.key);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rule_that_goes_brings_back_what_the_other_device_has() {
    // While a rule leaves a folder out here, it is deleted here and changed there. Neither is the
    // other's business until the rule goes, and then nothing is deleted there.
    let (mut a, b) = (Device::new(1), Device::new(2));
    for rel in ["Podcasts/one.mp3", "Podcasts/two.mp3"] {
        a.write(rel, rel.as_bytes());
    }
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    a.pair.ordered_rules = Some(vec!["/Podcasts".into()]);
    a.restart(None);
    std::fs::remove_dir_all(a.root.join("Podcasts")).unwrap();
    b.write("Podcasts/two.mp3", b"edited there");
    b.write("Podcasts/three.mp3", b"new there");
    b.sync.scan().await.unwrap();
    a.pull_from(&b).await;
    b.pull_from(&a).await;
    assert!(a.files().is_empty() && b.files().len() == 3);

    a.pair.ordered_rules = None;
    a.restart(None);
    a.sync.scan().await.unwrap();
    let r = b.pull_from(&a).await;
    assert_eq!((0, 0), (r.deleted, b.bin_count()), "{r:?}");
    let (p, _, _) = a.sync.preview(&[&a.link_to(&b)]).await.unwrap();
    let s = p.plan.summary;
    assert_eq!((3, 0, 0), (s.downloads, s.conflicts, s.delete_local), "{s:?}");
    a.pull_from(&b).await;
    assert_eq!(3, a.files().len());
    assert_eq!(b.files(), a.files());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_file_where_a_rule_was_is_never_replaced_by_an_old_one() {
    // `x.txt` was changed there, and deleted here under a rule. The rule goes while the other
    // device is away, and a new `x.txt` is made here: both contents are kept.
    let (mut a, b) = (Device::new(1), Device::new(2));
    a.write("x.txt", b"first");
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    a.pair.ordered_rules = Some(vec!["x.txt".into()]);
    a.restart(None);
    a.sync.scan().await.unwrap();
    std::fs::remove_file(a.root.join("x.txt")).unwrap();
    a.pair.ordered_rules = None;
    a.restart(None);
    a.sync.scan().await.unwrap();
    b.write("x.txt", b"edited there");
    b.sync.scan().await.unwrap();
    a.write("x.txt", b"new here");
    a.pull_from(&b).await;
    b.pull_from(&a).await;
    a.pull_from(&b).await;
    assert_eq!(a.files(), b.files());
    let kept: Vec<Vec<u8>> = a.files().into_values().collect();
    assert!(
        kept.contains(&b"new here".to_vec()) && kept.contains(&b"edited there".to_vec()),
        "{kept:?}"
    );
}

/// A renamed `Docs` to `docs` and moved a.txt out of it. B's pull of that stopped right after the
/// rename, and B has started again. C has only seen the folder as it was.
async fn stopped_after_the_rename() -> (Device, Device, Device) {
    let (a, mut b, c) = (Device::new(1), Device::new(2), Device::new(3));
    a.write("Docs/a.txt", b"old text");
    a.write("Docs/b.txt", b"b");
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    c.pull_from(&a).await;
    std::fs::rename(a.root.join("Docs"), a.root.join("docs")).unwrap();
    std::fs::rename(a.root.join("docs/a.txt"), a.root.join("moved.txt")).unwrap();
    a.sync.scan().await.unwrap();
    let plan = FaultPlan::stop_at(1);
    b.restart(Some(plan.clone()));
    b.sync.scan().await.unwrap();
    b.sync.pull(&b.link_to(&a)).await.unwrap_err();
    assert_eq!(Some(Point::AfterRename), plan.stopped_at());
    b.restart(None);
    b.sync.scan().await.unwrap();
    (a, b, c)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_file_at_the_old_place_of_a_moved_one_reaches_every_device() {
    let (a, b, c) = stopped_after_the_rename().await;
    // An older file put there, as a copy from a backup keeps its time.
    a.write("docs/a.txt", b"another text");
    std::fs::File::options()
        .write(true)
        .open(a.root.join("docs/a.txt"))
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000))
        .unwrap();
    c.pull_from(&a).await;
    for _ in 0..8 {
        for (to, from) in [(&c, &b), (&a, &b), (&b, &c), (&b, &a), (&a, &c), (&c, &a)] {
            to.pull_from(from).await;
        }
    }
    assert_eq!(a.files(), c.files());
    assert_eq!(a.files(), b.files());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_a_stopped_rename_left_here_is_not_hidden_when_the_renaming_device_is_gone() {
    let (_gone, b, c) = stopped_after_the_rename().await;
    for _ in 0..8 {
        c.pull_from(&b).await;
        b.pull_from(&c).await;
    }
    // B still has it, and nobody deleted it: C had it before these pulls.
    assert!(b.files().values().any(|t| t == b"old text"));
    assert!(c.files().values().any(|t| t == b"old text"));
}

/// The stopped pull left the moved file at both places. Nobody deleted either, so both stay, on every
/// device.
#[tokio::test(flavor = "multi_thread")]
async fn a_text_a_stopped_rename_left_at_two_places_is_at_both_on_every_device() {
    let (a, b, c) = stopped_after_the_rename().await;
    c.pull_from(&b).await;
    a.pull_from(&c).await;
    settle(&[&a, &b, &c]).await;
    assert_eq!(["docs/a.txt", "docs/b.txt", "moved.txt"], names_of(&a)[..]);
}

/// The outer folder is held by an open file, so the one inside keeps its old name too. Once the file is
/// closed both are renamed, and the moved file is at its new place only.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn a_moved_file_is_only_at_its_new_place_after_a_folder_rename_that_had_to_wait() {
    let (a, b) = (Device::new(1), Device::new(2));
    a.write("Docs/Sub/a.txt", b"moved");
    a.write("Docs/open.txt", b"open");
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    std::fs::rename(a.root.join("Docs"), a.root.join("docs")).unwrap();
    std::fs::rename(a.root.join("docs/Sub"), a.root.join("docs/sub")).unwrap();
    std::fs::rename(a.root.join("docs/sub/a.txt"), a.root.join("moved.txt")).unwrap();
    a.sync.scan().await.unwrap();
    let open = std::fs::File::open(b.root.join("Docs/open.txt")).unwrap();
    let r = b.pull_from(&a).await;
    assert!(r.deferred > 0, "{r:?}");
    assert!(
        names_of(&b).contains(&"Docs/Sub/a.txt".to_owned()),
        "{:?}",
        names_of(&b)
    );
    b.pull_from(&a).await;
    drop(open);
    for _ in 0..4 {
        b.pull_from(&a).await;
        a.pull_from(&b).await;
    }
    for d in [&a, &b] {
        assert_eq!(["docs/open.txt", "moved.txt"], names_of(d)[..]);
    }
}

/// B renamed the file that the stopped pull left at its old place: no pull waits for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_a_stopped_rename_left_can_be_renamed_and_settles() {
    let (a, b, _) = stopped_after_the_rename().await;
    // A had the file under this name for a while, so it tells of its deletion too.
    std::fs::rename(a.root.join("moved.txt"), a.root.join("docs/a.txt")).unwrap();
    a.sync.scan().await.unwrap();
    std::fs::rename(a.root.join("docs/a.txt"), a.root.join("moved.txt")).unwrap();
    a.write("moved.txt", b"edited since");
    std::fs::rename(b.root.join("docs/a.txt"), b.root.join("docs/A.TXT")).unwrap();
    let mut last = (PullReport::default(), PullReport::default());
    for _ in 0..4 {
        last = (b.pull_from(&a).await, a.pull_from(&b).await);
    }
    assert_eq!((0, 0), (last.0.deferred, last.1.deferred));
    assert_eq!(["docs/A.TXT", "docs/b.txt", "moved.txt"], names_of(&b)[..]);
    assert_eq!(a.files(), b.files());
}

/// A renamed a file and moved it away, then got an edit of it back under the old name from C. B
/// had followed the rename with that edit. B is done with the old name, so it is A that follows.
#[tokio::test(flavor = "multi_thread")]
async fn a_name_the_other_device_is_done_with_is_followed_and_not_waited_for() {
    let (a, b, c) = (Device::new(1), Device::new(2), Device::new(3));
    a.write("x.txt", b"first");
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    b.write("x.txt", b"edited on B");
    b.sync.scan().await.unwrap();
    c.pull_from(&b).await;
    std::fs::rename(a.root.join("x.txt"), a.root.join("X.TXT")).unwrap();
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    std::fs::rename(a.root.join("X.TXT"), a.root.join("moved.txt")).unwrap();
    a.pull_from(&c).await;
    let mut deferred = 0;
    for _ in 0..4 {
        deferred = 0;
        for (to, from) in [(&a, &b), (&b, &a), (&c, &a), (&a, &c), (&b, &c), (&c, &b)] {
            deferred += to.pull_from(from).await.deferred;
        }
    }
    assert_eq!(0, deferred);
    assert_eq!(a.files(), b.files());
    assert_eq!(a.files(), c.files());
    assert!(a.holds(b"edited on B") && a.holds(b"first"));
}

/// The person on C has the moved file and, from B, the old one too, and deletes one of the two. The renaming device
/// hears of that from B before it hears from C. The other copy must stay somewhere.
#[tokio::test(flavor = "multi_thread")]
async fn deleting_one_of_two_copies_a_stopped_rename_left_keeps_the_other() {
    let (a, b, c) = stopped_after_the_rename().await;
    c.pull_from(&b).await;
    c.pull_from(&a).await;
    assert_eq!(["docs/a.txt", "docs/b.txt", "moved.txt"], names_of(&c)[..]);
    std::fs::remove_file(c.root.join("moved.txt")).unwrap();
    c.sync.scan().await.unwrap();
    for _ in 0..4 {
        for (to, from) in [(&b, &c), (&a, &b), (&b, &a), (&c, &b), (&a, &c), (&c, &a)] {
            to.pull_from(from).await;
        }
    }
    assert!([&a, &b, &c].iter().any(|d| d.holds(b"old text")));
}

/// B followed a rename and was stopped before the pull ended. Then the folder, or the file, gets its
/// old name back on both devices. B's edit must still reach A.
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_still_leaves_this_device_when_a_stopped_rename_is_undone() {
    let (nfc, nfd) = ("Caf\u{e9}", "Cafe\u{301}");
    for file in ["", "/a.txt"] {
        for stop in 0..6 {
            let (a, mut b) = (Device::new(1), Device::new(2));
            a.write(&format!("{nfc}{file}"), b"first");
            a.sync.scan().await.unwrap();
            b.pull_from(&a).await;
            std::fs::rename(a.root.join(nfc), a.root.join(nfd)).unwrap();
            a.write("new.txt", b"new");
            a.sync.scan().await.unwrap();
            b.write(&format!("{nfc}{file}"), b"written on B");
            let plan = FaultPlan::stop_at(stop);
            b.restart(Some(plan.clone()));
            b.sync.scan().await.unwrap();
            b.sync.pull(&b.link_to(&a)).await.unwrap_err();
            let at = format!("{file:?} {:?} (#{stop})", plan.stopped_at());
            b.restart(None);
            if b.root.join(nfd).exists() && !b.root.join(nfc).exists() {
                std::fs::rename(b.root.join(nfd), b.root.join(nfc)).unwrap();
            }
            std::fs::rename(a.root.join(nfd), a.root.join(nfc)).unwrap();
            settle(&[&a, &b]).await;
            assert!(a.holds(b"written on B"), "{at}: {:?}", names_of(&a));
        }
    }
}

/// A reads B's long index in more than one pull, and puts another file at the old place meanwhile.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_a_stopped_rename_left_is_heard_of_when_the_index_is_read_in_parts() {
    let (mut a, b, _) = stopped_after_the_rename().await;
    for i in 0..1500 {
        b.write(&format!("many/{i}"), i.to_string().as_bytes());
    }
    b.sync.scan().await.unwrap();
    write_at(&a, "docs/a.txt", "another text", 1_600_000_000);
    a.restart(None);
    let whole = DeviceSync::new(
        a.store.clone(),
        a.fs.clone(),
        a.pair.clone(),
        SHARE,
        a.key.id(),
        a.clock.clone(),
    );
    a.sync = whole.with_pull_limit(10, 1 << 20);
    for _ in 0..8 {
        a.pull_from(&b).await;
        b.pull_from(&a).await;
    }
    assert_eq!(a.files(), b.files());
}

fn set_rules(d: &mut Device, rules: &[&str]) {
    d.pair.ordered_rules = Some(rules.iter().map(|r| (*r).to_owned()).collect());
    d.pair.sync_hidden = true;
    d.restart(None);
}

fn write_at(d: &Device, rel: &str, text: &str, secs: u64) {
    d.write(rel, text.as_bytes());
    let f = std::fs::File::options().write(true).open(d.root.join(rel));
    let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs);
    f.unwrap().set_modified(at).unwrap();
}

fn texts(d: &Device) -> BTreeSet<String> {
    let text = |b| String::from_utf8(b).unwrap();
    d.files().into_values().map(text).collect()
}

/// Every device pulls from every other until nothing moves; they must end the same.
async fn settle(all: &[&Device]) {
    for _ in 0..6 {
        for d in all {
            d.sync.scan().await.unwrap();
        }
        let mut moved = 0;
        for x in all {
            for y in all.iter().filter(|y| y.root != x.root) {
                let r = x.pull_from(y).await;
                moved += r.taken + r.conflicts + r.deferred + r.adopted;
            }
        }
        if moved == 0 {
            for d in all {
                assert_eq!(all[0].files(), d.files());
            }
            return;
        }
    }
    panic!("the devices never settle");
}

/// A file deleted here under a rule was no deletion for anyone, and what this device takes instead
/// replaces nothing that another device has.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_taken_where_a_rule_was_never_replaces_another_devices_text() {
    for edit_after in [false, true] {
        let (mut a, b, c) = (Device::new(1), Device::new(2), Device::new(3));
        write_at(&a, "notes.tmp", "the newer text", 1_700_000_900);
        a.sync.scan().await.unwrap();
        c.pull_from(&a).await;
        set_rules(&mut a, &["*.tmp"]);
        a.sync.scan().await.unwrap();
        std::fs::remove_file(a.root.join("notes.tmp")).unwrap();
        a.sync.scan().await.unwrap();
        // B never had the file.
        write_at(&b, "notes.tmp", "an older, other text", 1_700_000_100);
        b.sync.scan().await.unwrap();
        set_rules(&mut a, &[]);
        a.pull_from(&b).await;
        if edit_after {
            // An edit of B's text isn't an edit of the text A once had.
            write_at(&a, "notes.tmp", "B's text, edited on A", 1_700_002_000);
            a.sync.scan().await.unwrap();
        }
        let r = c.pull_from(&a).await;
        assert_eq!(0, c.bin_count(), "{r:?}");
        assert!(texts(&c).contains("the newer text"), "{r:?}");
        settle(&[&a, &b, &c]).await;
        assert!(texts(&a).contains("the newer text"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn files_a_rule_kept_here_come_back_to_the_others_once_it_goes() {
    let (mut a, b) = (Device::new(1), Device::new(2));
    for i in 0..20 {
        a.write(&format!("Podcasts/{i}.mp3"), format!("episode {i}").as_bytes());
    }
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    a.pull_from(&b).await;
    set_rules(&mut a, &["/Podcasts"]);
    a.pull_from(&b).await;
    std::fs::remove_dir_all(b.root.join("Podcasts")).unwrap();
    b.sync.scan().await.unwrap();
    assert_eq!(0, a.pull_from(&b).await.deleted);
    set_rules(&mut a, &[]);
    a.sync.scan().await.unwrap();
    let (p, _, _) = a.sync.preview(&[&a.link_to(&b)]).await.unwrap();
    let s = &p.plan.summary;
    assert_eq!((20, 0, 0), (s.uploads, s.delete_local, s.delete_remote), "{s:?}");
    assert_eq!(0, a.pull_from(&b).await.deleted);
    settle(&[&a, &b]).await;
    assert_eq!((20, 0), (b.files().len(), a.bin_count()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_deleted_here_under_a_rule_comes_back_even_if_only_an_older_one_is_left() {
    let (mut a, b) = (Device::new(1), Device::new(2));
    a.write("song.tmp", b"first");
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    // B is away. A edits the file, then leaves it out and deletes it, then drops the rule.
    a.write("song.tmp", b"edited on A");
    a.sync.scan().await.unwrap();
    set_rules(&mut a, &["*.tmp"]);
    a.sync.scan().await.unwrap();
    std::fs::remove_file(a.root.join("song.tmp")).unwrap();
    set_rules(&mut a, &[]);
    a.sync.scan().await.unwrap();
    let (p, _, _) = a.sync.preview(&[&a.link_to(&b)]).await.unwrap();
    assert_eq!(1, p.plan.summary.downloads, "{:?}", p.plan.actions);
    settle(&[&a, &b]).await;
    assert_eq!(b"first".to_vec(), a.files()["song.tmp"]);
}

/// Edited on both devices while a rule left the file out on one: both texts are kept, whoever made
/// the file and whichever is newer.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_that_differs_when_its_rule_goes_is_a_conflict_and_both_are_kept() {
    for (here, there) in [
        (Some(2_000), Some(3_000)),
        (Some(3_000), Some(2_000)),
        (None, Some(3_000)),
        (Some(3_000), None),
    ] {
        for made_here in [true, false] {
            let (mut a, b) = (Device::new(1), Device::new(2));
            write_at(if made_here { &a } else { &b }, "x.txt", "first", 1_700_000_000);
            settle(&[&a, &b]).await;
            set_rules(&mut a, &["x.txt"]);
            a.sync.scan().await.unwrap();
            for (d, at, text) in [(&a, here, "edited here"), (&b, there, "edited there")] {
                if let Some(at) = at {
                    write_at(d, "x.txt", text, 1_700_000_000 + at);
                }
            }
            set_rules(&mut a, &[]);
            let mut before = texts(&a);
            before.extend(texts(&b));
            settle(&[&a, &b]).await;
            assert_eq!((2, before), (a.files().len(), texts(&a)), "{here:?} {there:?}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_preview_shows_what_will_be_deleted_on_the_other_device() {
    let (a, b) = (Device::new(1), Device::new(2));
    for i in 0..5 {
        a.write(&format!("{i}.txt"), format!("{i}").as_bytes());
    }
    a.write("gone there too.txt", b"x");
    settle(&[&a, &b]).await;
    for i in 0..5 {
        std::fs::remove_file(a.root.join(format!("{i}.txt"))).unwrap();
    }
    for d in [&a, &b] {
        std::fs::remove_file(d.root.join("gone there too.txt")).unwrap();
        d.sync.scan().await.unwrap();
    }
    let (p, _, _) = a.sync.preview(&[&a.link_to(&b)]).await.unwrap();
    let s = &p.plan.summary;
    assert_eq!((5, 0, 5), (s.delete_remote, s.delete_local, p.plan.actions.len()));
    assert_eq!(5, b.pull_from(&a).await.deleted);
    // Changed there meanwhile: it comes back instead.
    b.write("0.txt", b"made again");
    b.sync.scan().await.unwrap();
    let (p, _, _) = a.sync.preview(&[&a.link_to(&b)]).await.unwrap();
    let s = &p.plan.summary;
    assert_eq!((0, 1), (s.delete_remote, s.downloads), "{:?}", p.plan.actions);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_preview_counts_files_that_are_the_same_as_unchanged_whoever_synced_first() {
    let (a, b) = (Device::new(1), Device::new(2));
    for i in 0..30 {
        for d in [&a, &b] {
            d.write(&format!("Music/{i}.flac"), format!("song {i}").as_bytes());
        }
    }
    a.sync.scan().await.unwrap();
    b.sync.scan().await.unwrap();
    b.pull_from(&a).await; // B took the folder over: nothing is copied.
    let (p, _, _) = a.sync.preview(&[&a.link_to(&b)]).await.unwrap();
    let s = &p.plan.summary;
    assert_eq!((0, 0, 30), (s.downloads, s.download_bytes, s.unchanged), "{s:?}");
    assert!(p.plan.actions.is_empty(), "{:?}", p.plan.actions);
    assert_eq!(0, a.pull_from(&b).await.received);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_preview_that_reads_only_part_says_nothing_about_the_rest() {
    // Whole pages of 1,024 are read, until the limit is reached.
    let (a, b) = (Device::new(1), Device::new(2));
    for i in 0..1100 {
        for d in [&a, &b] {
            d.write(&format!("f{i}.txt"), format!("{i}").as_bytes());
        }
    }
    b.sync.scan().await.unwrap();
    let new = DeviceSync::new(
        a.store.clone(),
        a.fs.clone(),
        a.pair.clone(),
        SHARE,
        a.key.id(),
        a.clock.clone(),
    );
    let sync = new.with_pull_limit(20, usize::MAX);
    sync.scan().await.unwrap();
    let (p, _, _) = sync.preview(&[&a.link_to(&b)]).await.unwrap();
    let s = &p.plan.summary;
    assert_eq!((0, 0), (s.uploads, p.plan.actions.len()), "{s:?}");
    assert_eq!((1024, 1100), (s.unchanged, s.local_files), "{s:?}");
    assert_eq!(
        vec![
            "Only the first 1024 items on the other device were compared. 76 more items here aren't counted."
        ],
        p.notes
    );
}

/// Both have `x.tmp`, `d/y.tmp` and `z.txt`, and each has read the other.
async fn in_step() -> (Device, Device) {
    in_step_on(Disk::Plain).await
}

async fn in_step_on(disk: Disk) -> (Device, Device) {
    let (mut a, b) = (Device::build(1, None, disk), Device::new(2));
    set_rules(&mut a, &[]);
    for name in ["x.tmp", "d/y.tmp", "z.txt"] {
        a.write(name, b"text");
    }
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    a.pull_from(&b).await;
    (a, b)
}

#[tokio::test(flavor = "multi_thread")]
async fn what_is_deleted_after_its_rule_went_stays_deleted() {
    // B is away the whole time. A file made again with the same text is still that file.
    for made_again in [false, true] {
        let (mut a, b) = in_step().await;
        set_rules(&mut a, &["*.tmp", "/d"]);
        a.sync.scan().await.unwrap();
        if made_again {
            std::fs::remove_file(a.root.join("x.tmp")).unwrap();
            a.sync.scan().await.unwrap();
            write_at(&a, "x.tmp", "text", 1_700_000_100);
            a.sync.scan().await.unwrap();
        }
        set_rules(&mut a, &[]);
        a.sync.scan().await.unwrap();
        std::fs::remove_file(a.root.join("x.tmp")).unwrap();
        std::fs::remove_dir_all(a.root.join("d")).unwrap();
        a.sync.scan().await.unwrap();
        let (p, _, _) = a.sync.preview(&[&a.link_to(&b)]).await.unwrap();
        let s = &p.plan.summary;
        assert_eq!((3, 0), (s.delete_remote, s.downloads), "{:?}", p.plan.actions);
        settle(&[&a, &b]).await;
        assert_eq!(vec!["z.txt"], a.files().into_keys().collect::<Vec<_>>());
        assert_eq!(2, b.bin_count());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_deleted_after_its_rule_went_comes_back_only_as_a_text_this_device_never_had() {
    // The text differs from the one this device had when the rule came: changed there, or changed
    // here so that the two were a conflict. Deleting one text says nothing about the other.
    for changed_there in [true, false] {
        let (mut a, b) = in_step().await;
        set_rules(&mut a, &["*.tmp"]);
        a.sync.scan().await.unwrap();
        let (at, left) = if changed_there {
            (&b, "edited")
        } else {
            (&a, "text")
        };
        write_at(at, "x.tmp", "edited", 1_700_000_100);
        at.sync.scan().await.unwrap();
        set_rules(&mut a, &[]);
        a.sync.scan().await.unwrap();
        std::fs::remove_file(a.root.join("x.tmp")).unwrap();
        a.sync.scan().await.unwrap();
        let (p, _, _) = a.sync.preview(&[&a.link_to(&b)]).await.unwrap();
        assert!(
            matches!(&p.plan.actions[..], [wasl_core::Action::Download { key, reason, .. }]
                if key == "x.tmp" && reason == "deleted here, still on the other device"),
            "{:?}",
            p.plan.actions
        );
        settle(&[&a, &b]).await;
        assert_eq!(left.as_bytes(), &a.files()["x.tmp"][..]);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_a_rule_kept_here_can_still_be_deleted_everywhere_once_it_is_back() {
    // C is away with the file as it was. B deleted it while the rule kept it here.
    let (mut a, b) = in_step().await;
    let c = Device::new(3);
    c.pull_from(&a).await;
    set_rules(&mut a, &["*.tmp"]);
    a.sync.scan().await.unwrap();
    std::fs::remove_file(b.root.join("x.tmp")).unwrap();
    b.sync.scan().await.unwrap();
    set_rules(&mut a, &[]);
    settle(&[&a, &b]).await;
    assert!(b.files().contains_key("x.tmp"));
    std::fs::remove_file(a.root.join("x.tmp")).unwrap();
    settle(&[&a, &b, &c]).await;
    assert!(!c.files().contains_key("x.tmp"));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_preview_shows_a_deletion_there_of_what_a_rule_leaves_out_by_now() {
    let (mut a, b) = in_step().await;
    std::fs::remove_file(a.root.join("x.tmp")).unwrap();
    std::fs::remove_dir_all(a.root.join("d")).unwrap();
    a.sync.scan().await.unwrap(); // The others are told.
    set_rules(&mut a, &["*.tmp", "/d"]);
    a.sync.scan().await.unwrap();
    let (p, _, _) = a.sync.preview(&[&a.link_to(&b)]).await.unwrap();
    assert_eq!(3, p.plan.actions.len(), "{:?}", p.plan.actions);
    assert_eq!(3, p.plan.summary.delete_remote);
    assert_eq!(3, b.pull_from(&a).await.deleted);
    // Made again there: the rule leaves it out here, and nothing is deleted.
    b.write("x.tmp", b"new");
    b.sync.scan().await.unwrap();
    let (p, _, _) = a.sync.preview(&[&a.link_to(&b)]).await.unwrap();
    assert!(p.plan.actions.is_empty(), "{:?}", p.plan.actions);
}

/// The service stops at each of the writes a scan makes when the rules changed.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_while_a_rule_comes_or_goes_leaves_no_two_devices_different() {
    let writes = [
        "INSERT ON device_index_meta",
        "UPDATE ON device_index",
        "DELETE ON peer_progress",
        "INSERT ON settings WHEN NEW.key = 'rules:p'",
    ];
    for write in writes {
        for goes in [false, true] {
            for edited in [false, true] {
                let (mut a, b) = in_step_on(Disk::Stored).await;
                let change = |a: &Device| match edited {
                    true => a.write("x.tmp", b"edited"),
                    false => std::fs::remove_file(a.root.join("x.tmp")).unwrap(),
                };
                if goes {
                    set_rules(&mut a, &["*.tmp"]);
                    a.pull_from(&b).await;
                    change(&a);
                }
                let db = rusqlite::Connection::open(a.root.parent().unwrap().join("wasl.db")).unwrap();
                db.execute_batch(&format!(
                    "CREATE TRIGGER stop BEFORE {write} BEGIN SELECT RAISE(ABORT, 'stopped'); END"
                ))
                .unwrap();
                let rules: &[&str] = if goes { &[] } else { &["*.tmp"] };
                set_rules(&mut a, rules);
                // A rule that goes over a file that is gone has no entry left to update.
                let stopped = a.sync.scan().await.is_err();
                assert!(
                    stopped || (goes && write.contains("ON device_index")),
                    "{write} {goes}"
                );
                db.execute_batch("DROP TRIGGER stop").unwrap();
                if !goes {
                    change(&a); // Under the rule, which goes before the next scan.
                    set_rules(&mut a, &[]);
                }
                settle(&[&a, &b]).await;
                // A rule that no scan recorded was never there, and a deletion is one then.
                let there = a.files().contains_key("x.tmp");
                assert!(there || !(goes || edited), "{write} {goes} {edited}");
            }
        }
    }
}

/// Every mix of what happened to one file here and there while a rule left it out here, who synced
/// first once the rule went, and what the person did here then. C has been away since before it all.
#[tokio::test(flavor = "multi_thread")]
async fn whatever_happened_under_a_rule_no_text_is_lost_and_a_later_deletion_stays_one() {
    const T0: u64 = 1_700_000_000;
    let mut cases = Vec::new();
    for here in ["", "made again", "edited", "deleted"] {
        for there in ["", "edited later", "edited earlier", "deleted"] {
            for first in ["", "a from b", "b from a", "a from c", "a from b, stopped"] {
                for then in ["", "deleted", "edited"] {
                    cases.push((here, there, first, then));
                }
            }
        }
    }
    let run = |(here, there, first, then): (&'static str, &'static str, &'static str, &'static str)| async move {
        let case = format!("here {here:?}, there {there:?}, first {first:?}, then {then:?}");
        let (mut a, b, c) = (Device::new(1), Device::new(2), Device::new(3));
        let now = |d: &Device| std::fs::read_to_string(d.root.join("x.tmp")).ok();
        let delete = |d: &Device| std::fs::remove_file(d.root.join("x.tmp")).unwrap();
        write_at(&a, "x.tmp", "text", T0);
        a.sync.scan().await.unwrap();
        b.pull_from(&a).await;
        c.pull_from(&a).await;
        a.pull_from(&b).await;
        set_rules(&mut a, &["*.tmp"]);
        a.sync.scan().await.unwrap();
        match here {
            "edited" => write_at(&a, "x.tmp", "from A", T0 + 5),
            "made again" | "deleted" => delete(&a),
            _ => {}
        }
        a.sync.scan().await.unwrap();
        if here == "made again" {
            write_at(&a, "x.tmp", "text", T0 + 5);
        }
        match there {
            "edited later" => write_at(&b, "x.tmp", "from B", T0 + 9),
            "edited earlier" => write_at(&b, "x.tmp", "from B", T0 - 9),
            "deleted" => delete(&b),
            _ => {}
        }
        b.sync.scan().await.unwrap();
        set_rules(&mut a, &[]);
        a.sync.scan().await.unwrap();
        match first {
            "a from b" => drop(a.pull_from(&b).await),
            "b from a" => drop(b.pull_from(&a).await),
            "a from c" => drop(a.pull_from(&c).await),
            "a from b, stopped" => {
                a.restart(Some(FaultPlan::stop_at(2)));
                a.sync.scan().await.unwrap();
                let _ = a.sync.pull(&a.link_to(&b)).await;
                a.restart(None);
            }
            _ => {}
        }
        let (mine, theirs) = (now(&a), texts(&b));
        match then {
            "deleted" if mine.is_some() => delete(&a),
            "edited" if mine.is_some() => write_at(&a, "x.tmp", "again", T0 + 20),
            _ => {}
        }
        let mut kept = texts(&a);
        if here == "deleted" && first == "a from c" {
            kept.remove("text"); // C's old copy: what B did with it since then holds.
        }
        settle(&[&a, &b, &c]).await;
        let end = texts(&a);
        assert!(kept.is_subset(&end), "{case}: A had {kept:?}, left {end:?}");
        // B's text may go only when the person had it here and deleted or replaced it, and the text
        // of before the rule only when a later one took its place.
        for t in theirs
            .iter()
            .filter(|t| *t != "text" && mine.as_ref() != Some(*t))
        {
            assert!(end.contains(t), "{case}: {t:?} of B is lost, left {end:?}");
        }
        // wasl#126, which needs no rule: B took its deletion back and A doesn't know yet.
        let known = there == "deleted" && first == "b from a";
        let same_here = matches!(here, "" | "made again");
        if then == "deleted" && same_here && !there.starts_with("edited") && !known {
            assert!(end.is_empty(), "{case}: came back as {end:?}");
        }
    };
    let mut cases = cases.into_iter();
    let (mut running, mut wrong) = (tokio::task::JoinSet::new(), Vec::new());
    loop {
        while running.len() < 8
            && let Some(case) = cases.next()
        {
            running.spawn(run(case));
        }
        match running.join_next().await {
            Some(Ok(())) => {}
            Some(Err(e)) => wrong.push(e.to_string()),
            None => break,
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A transfer that was stopped leaves Wasl's own part folder. The folder it is in can still be deleted.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_with_what_a_stopped_transfer_left_can_be_deleted() {
    let (a, b) = (Device::new(1), Device::new(2));
    a.write("d/one.txt", b"one");
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    b.write("d/two.txt.wasl-part.1.wasl-part/00", b"a chunk");
    std::fs::remove_dir_all(a.root.join("d")).unwrap();
    for _ in 0..3 {
        b.pull_from(&a).await;
        a.pull_from(&b).await;
    }
    assert_eq!(0, b.pull_from(&a).await.deferred);
    assert!(!b.root.join("d").exists());
}

/// A file somebody saved, left under a private name by a stop, goes to the bin when a peer's
/// deletion takes its folder.
#[tokio::test(flavor = "multi_thread")]
async fn a_saved_file_under_a_private_name_is_in_the_bin_after_a_peer_deleted_its_folder() {
    let (a, b) = (Device::new(1), Device::new(2));
    a.write("d/one.txt", b"one");
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    b.write("d/1766000000000_4321_7.wasl-part", b"saved");
    std::fs::remove_dir_all(a.root.join("d")).unwrap();
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    assert!(!b.root.join("d").exists());
    let bin = b.store.lock().bin_entries(Some("p")).unwrap();
    let held = bin
        .iter()
        .find(|e| e.entry.key == "d/1766000000000_4321_7")
        .unwrap();
    b.fs.restore_from_bin(&held.entry.location, "back").unwrap();
    assert_eq!("saved", std::fs::read_to_string(b.root.join("back")).unwrap());
}

/// A conflict that only waits (the file that is to take a folder's place can't be read on B now) is
/// not counted as one that was resolved: it would be news for the others at every pull.
#[tokio::test(flavor = "multi_thread")]
async fn a_conflict_that_waits_is_no_news() {
    let (a, b) = (Device::new(1), Device::new(2));
    a.write("d/x.txt", b"one");
    a.sync.scan().await.unwrap();
    b.write_at("d", b"a file", 1_000);
    b.sync.scan().await.unwrap();
    std::fs::remove_file(b.root.join("d")).unwrap();
    for _ in 0..3 {
        let r = a.pull_from(&b).await;
        assert_eq!((1, 0, 0), (r.deferred, r.conflicts, r.taken), "{r:?}");
    }
    b.write_at("d", b"a file", 1_000);
    let r = a.pull_from(&b).await;
    assert_eq!((0, 1), (r.deferred, r.conflicts), "{r:?}");
    settle(&[&a, &b]).await;
    assert_eq!(texts(&a), ["one".into(), "a file".into()].into());
}

/// A deleted the folder, B edited a file in it, A stopped before that file was in place, B then deleted
/// the folder too: it stays deleted.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_deleted_on_both_stays_deleted_after_a_stop() {
    let (mut a, b) = (Device::new(1), Device::new(2));
    a.write("d/x.txt", b"one");
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    std::fs::remove_dir_all(a.root.join("d")).unwrap();
    a.sync.scan().await.unwrap();
    b.write("d/x.txt", b"edited on B");
    b.sync.scan().await.unwrap();
    a.restart(Some(FaultPlan::stop_at(0)));
    a.sync.scan().await.unwrap();
    assert!(a.sync.pull(&a.link_to(&b)).await.is_err());
    a.restart(None);
    std::fs::remove_dir_all(b.root.join("d")).unwrap();
    for _ in 0..3 {
        a.pull_from(&b).await;
        b.pull_from(&a).await;
    }
    assert_eq!(
        (false, false),
        (a.root.join("d").exists(), b.root.join("d").exists())
    );
}

/// A and C deleted a folder, B edited files in it and made a new folder there (`file`: or put a file
/// under the name of one). A, then C, then B are stopped anywhere while they pull that. What a person
/// does next holds everywhere: no edit is gone, and a folder deleted then stays deleted.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_anywhere_while_a_folder_is_made_again_changes_nothing() {
    /// The device pulls and is stopped at its `at`th point. Whether it was.
    async fn stop(d: &mut Device, from: &Device, at: Option<usize>) -> bool {
        let Some(at) = at else { return true };
        d.restart(Some(FaultPlan::stop_at(at)));
        d.sync.scan().await.unwrap();
        let stopped = d.sync.pull(&d.link_to(from)).await.is_err();
        d.restart(None);
        stopped
    }
    /// A pull of this passes at most so many points.
    const STOPS: usize = 21;
    #[derive(Clone, Copy, Debug)]
    struct Case {
        stops: [Option<usize>; 3],
        file: bool,
        then: &'static str,
    }
    /// Whether every stop asked for was there to stop at.
    async fn run(case: Case) -> bool {
        let (mut a, mut b, mut c) = (Device::new(1), Device::new(2), Device::new(3));
        a.write("keep.txt", b"kept");
        a.write("d/x.txt", b"one");
        a.write("d/e/y.txt", b"two");
        a.write("d/f/old.txt", b"old");
        for _ in 0..2 {
            for (x, y) in [(&b, &a), (&c, &a), (&a, &b), (&a, &c)] {
                x.pull_from(y).await;
            }
        }
        std::fs::remove_dir_all(a.root.join("d")).unwrap();
        a.sync.scan().await.unwrap();
        c.pull_from(&a).await;
        b.write("d/x.txt", b"edited on B");
        b.write("d/e/y.txt", b"edited on B too");
        b.write("d/new/z.txt", b"made on B");
        if case.file {
            std::fs::remove_dir_all(b.root.join("d/f")).unwrap();
            b.write("d/f", b"a file now");
        }
        b.sync.scan().await.unwrap();
        let mut all = stop(&mut a, &b, case.stops[0]).await;
        all &= stop(&mut c, &b, case.stops[1]).await;
        all &= stop(&mut b, &a, case.stops[2]).await;
        // wasl#126, with or without a stop: B deletes a file before it hears that A or C, who had
        // deleted what was there, have it now.
        let edited = ["d/x.txt", "d/e/y.txt", "d/f"];
        let there = |d: &Device, f: &&str| d.root.join(f).is_file();
        let known: Vec<&str> = edited
            .into_iter()
            .filter(|f| there(&a, f) || there(&c, f))
            .collect();
        let mut edits = ["edited on B", "edited on B too", "made on B"];
        match case.then {
            "deleted" => std::fs::remove_dir_all(b.root.join("d")).unwrap(),
            "edited" if a.root.join("d/x.txt").exists() => {
                a.write("d/x.txt", b"edited on A after the stop");
                edits[0] = "edited on A after the stop";
            }
            _ => {}
        }
        settle(&[&a, &b, &c]).await;
        let end = settle::everything(&a);
        for d in [&b, &c] {
            assert_eq!(end, settle::everything(d), "{case:?}");
        }
        if case.then == "deleted" {
            for back in end.keys().filter(|k| *k != "keep.txt") {
                assert!(
                    known.iter().any(|f| f.starts_with(back)),
                    "{case:?}: {back} of {end:?}"
                );
            }
        } else {
            let texts = texts(&a);
            assert!(edits.iter().all(|t| texts.contains(*t)), "{case:?}: {end:?}");
        }
        all
    }
    let mut cases = Vec::new();
    for file in [false, true] {
        for then in ["", "deleted", "edited"] {
            for i in 0..STOPS {
                let some = [
                    [Some(i), None, None],
                    [Some(i), Some(i), None],
                    [Some(i), Some(i / 2), Some(i % 5)],
                ];
                cases.extend(some.map(|stops| Case { stops, file, then }));
            }
        }
    }
    let mut cases = cases.into_iter();
    let (mut running, mut stopped, mut wrong) = (tokio::task::JoinSet::new(), 0, Vec::new());
    loop {
        while running.len() < 8
            && let Some(case) = cases.next()
        {
            running.spawn(run(case));
        }
        match running.join_next().await {
            Some(Ok(all)) => stopped += usize::from(all),
            Some(Err(e)) => wrong.push(e.to_string()),
            None => break,
        }
    }
    assert!(
        wrong.is_empty(),
        "{} wrong\n{}",
        wrong.len(),
        wrong[..wrong.len().min(6)].join("\n")
    );
    assert!(
        stopped > 150,
        "only {stopped} runs were stopped where they should be"
    );
}

/// An answer on its way ends once the folder is no longer served, not while the store can't be read.
#[tokio::test]
async fn an_answer_goes_on_while_the_store_is_busy_and_ends_with_a_no() {
    let (a, b) = (Device::build(1, None, Disk::Stored), Device::new(2));
    let db = rusqlite::Connection::open(a.root.parent().unwrap().join("wasl.db")).unwrap();
    db.execute_batch("ALTER TABLE pairs RENAME TO away").unwrap();
    assert!(a.service.chunk(b.key.id(), SHARE, [0; 32]).await.is_err());
    let mut left = a.service.way_left(b.key.id(), SHARE);
    let ended = tokio::time::timeout(Duration::from_millis(500), &mut left).await;
    assert!(ended.is_err(), "a store that can't be read is no answer");
    db.execute_batch("ALTER TABLE away RENAME TO pairs; UPDATE pairs SET enabled = 0")
        .unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(5), left).await;
    assert!(ended.is_ok(), "it is asked again");
}

/// B deleted the file and A took that. Then a new file of that name is made on B.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_file_there_is_not_called_deleted_here() {
    let (a, b) = in_step().await;
    std::fs::remove_file(b.root.join("x.tmp")).unwrap();
    settle(&[&a, &b]).await;
    b.write("x.tmp", b"a new file");
    b.sync.scan().await.unwrap();
    let (p, _, _) = a.sync.preview(&[&a.link_to(&b)]).await.unwrap();
    assert_eq!(vec![(PlanReason::NewThere, "x.tmp")], reasons(&p.plan.actions));
}

fn reasons(actions: &[Action]) -> Vec<(PlanReason, &str)> {
    actions.iter().filter_map(|a| Some((a.why()?, a.key()))).collect()
}

/// Every note and every reason of a preview between devices is a catalogue entry with words in
/// both languages, in the order the older English notes have.
#[tokio::test(flavor = "multi_thread")]
async fn a_preview_between_devices_is_said_in_both_languages() {
    let (a, b) = in_step().await;
    a.write("x.tmp", b"changed on A");
    a.write("new here.txt", b"1");
    std::fs::remove_file(a.root.join("z.txt")).unwrap();
    std::fs::remove_file(a.root.join("d/y.tmp")).unwrap();
    a.write("Twice.txt", b"A");
    b.write("d/y.tmp", b"changed on B after A deleted it");
    b.write("new there.txt", b"2");
    b.write("twice.txt", b"B");
    a.sync.scan().await.unwrap();
    b.sync.scan().await.unwrap();
    let (p, _, _) = a.sync.preview(&[&a.link_to(&b)]).await.unwrap();
    let said: BTreeMap<&str, PlanReason> = reasons(&p.plan.actions)
        .into_iter()
        .map(|(r, k)| (k, r))
        .collect();
    assert_eq!(Some(&PlanReason::ChangedHere), said.get("x.tmp"), "{said:?}");
    assert_eq!(Some(&PlanReason::NewHere), said.get("new here.txt"), "{said:?}");
    assert_eq!(Some(&PlanReason::DeletedHere), said.get("z.txt"), "{said:?}");
    assert_eq!(
        Some(&PlanReason::DeletedHereChangedThere),
        said.get("d/y.tmp"),
        "{said:?}"
    );
    assert_eq!(Some(&PlanReason::NewThere), said.get("new there.txt"), "{said:?}");
    assert_eq!(
        Some(&PlanReason::SameNameTwoSpellings),
        said.get("twice.txt"),
        "{said:?}"
    );
    assert_both_languages(&p);
    // Every reason an item gives has its words, once.
    let listed: BTreeSet<&str> = p.reason_words.iter().map(|r| r.reason.code()).collect();
    let given: BTreeSet<&str> = said.values().map(|r| r.code()).collect();
    assert_eq!(given, listed);
    assert_eq!(listed.len(), p.reason_words.len());
    assert!(
        p.note_words.iter().any(|w| w.key == "note.names_read_the_same"),
        "{:?}",
        p.note_words
    );

    // B deleted it, or changed it.
    let (a, b) = in_step().await;
    std::fs::remove_file(b.root.join("x.tmp")).unwrap();
    b.write("z.txt", b"changed on B");
    b.sync.scan().await.unwrap();
    let (p, _, _) = a.sync.preview(&[&a.link_to(&b)]).await.unwrap();
    let said: BTreeMap<&str, PlanReason> = reasons(&p.plan.actions)
        .into_iter()
        .map(|(r, k)| (k, r))
        .collect();
    assert_eq!(Some(&PlanReason::DeletedThere), said.get("x.tmp"), "{said:?}");
    assert_eq!(Some(&PlanReason::ChangedThere), said.get("z.txt"), "{said:?}");
    assert_both_languages(&p);
}

fn assert_both_languages(p: &Preview) {
    assert_eq!(p.notes.len(), p.note_words.len(), "{:?}", p.notes);
    assert_eq!(p.plan.summary.warnings.len(), p.plan.summary.warning_words.len());
    let ar = p.clone().in_lang(Lang::Ar);
    for (en, ar) in p.note_words.iter().zip(&ar.note_words) {
        assert!(
            en.key.starts_with("note.") || en.key.starts_with("wait."),
            "{en:?}"
        );
        assert_ne!(en.text, ar.text, "{en:?}");
    }
    for (en, ar) in p.reason_words.iter().zip(&ar.reason_words) {
        assert_ne!(en.words.text, ar.words.text, "{en:?}");
    }
    for a in &p.plan.actions {
        let has_reason = !matches!(
            a,
            Action::Conflict { .. } | Action::MkdirLocal { .. } | Action::MkdirRemote { .. }
        );
        assert_eq!(has_reason, a.why().is_some(), "{a:?}");
    }
}

/// A folder deleted on one side stays on the other while something in it is edited or left out
/// there, so the preview doesn't list it as deleted.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_that_will_stay_is_not_listed_as_deleted() {
    let folder_deleted = |p: &Preview| {
        p.plan
            .actions
            .iter()
            .any(|a| a.key() == "d" && matches!(a, Action::DeleteLocal { .. } | Action::DeleteRemote { .. }))
    };
    // Nothing keeps it: listed, both ways.
    let (a, b) = in_step().await;
    std::fs::remove_dir_all(b.root.join("d")).unwrap();
    b.sync.scan().await.unwrap();
    let (p, _, _) = a.sync.preview(&[&a.link_to(&b)]).await.unwrap();
    assert!(folder_deleted(&p), "{:?}", p.plan.actions);
    let (p, _, _) = b.sync.preview(&[&b.link_to(&a)]).await.unwrap();
    assert!(folder_deleted(&p), "{:?}", p.plan.actions);

    // Edited in it here.
    a.write("d/y.tmp", b"edited on A");
    a.sync.scan().await.unwrap();
    let (p, _, _) = a.sync.preview(&[&a.link_to(&b)]).await.unwrap();
    assert!(!folder_deleted(&p), "{:?}", p.plan.actions);
    // And seen from the side that deleted it: the other one keeps it.
    let (p, _, _) = b.sync.preview(&[&b.link_to(&a)]).await.unwrap();
    assert!(!folder_deleted(&p), "{:?}", p.plan.actions);

    // Left out by a rule here.
    let (mut a, b) = in_step().await;
    set_rules(&mut a, &["*.log"]);
    a.write("d/kept.log", b"only here");
    a.sync.scan().await.unwrap();
    std::fs::remove_dir_all(b.root.join("d")).unwrap();
    b.sync.scan().await.unwrap();
    let (p, _, _) = a.sync.preview(&[&a.link_to(&b)]).await.unwrap();
    assert!(!folder_deleted(&p), "{:?}", p.plan.actions);
    assert!(
        p.plan.actions.iter().any(|x| x.key() == "d/y.tmp"),
        "the file in it still goes: {:?}",
        p.plan.actions
    );
}

/// A first scan reads every file: it counts them as it goes and stops when asked, recording
/// nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_preview_scan_counts_files_and_stops_when_cancelled() {
    let a = Device::new(1);
    for i in 0..20 {
        a.write(&format!("f{i:02}.bin"), &noise(4096, i));
    }
    let cancel = Arc::new(CancelToken::default());
    let (stop, counts) = (cancel.clone(), Arc::new(Mutex::new(Vec::new())));
    let seen = counts.clone();
    let watch = PreviewWatch::new(
        "p",
        cancel,
        Some(Arc::new(move |p: &Progress| {
            seen.lock().unwrap().push((p.phase, p.checked));
            if p.checked >= 3 {
                stop.cancel();
            }
        })),
    );
    let e = a.sync.scan_watched(&watch, ()).await.unwrap_err();
    assert!(matches!(e, EngineError::Cancelled), "{e:?}");
    assert_eq!(3, watch.progress().checked);
    assert_eq!(Phase::ScanningLocal, watch.progress().phase);

    let watch = PreviewWatch::new("p", Arc::new(CancelToken::default()), None);
    let r = a.sync.scan_watched(&watch, ()).await.unwrap();
    assert_eq!(20, r.hashed, "the stopped scan recorded nothing");
    assert_eq!(20, watch.progress().checked);
}

/// Edited here after it was deleted there: it stays and is sent, and isn't called new.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_edited_here_and_deleted_there_is_not_called_new() {
    let (a, b) = in_step().await;
    std::fs::remove_file(b.root.join("x.tmp")).unwrap();
    b.sync.scan().await.unwrap();
    a.write("x.tmp", b"edited on A");
    a.sync.scan().await.unwrap();
    let (p, _, _) = a.sync.preview(&[&a.link_to(&b)]).await.unwrap();
    assert_eq!(vec![(PlanReason::ChangedHere, "x.tmp")], reasons(&p.plan.actions));
}

/// A caller that drops the preview does not free the pair while the files are still being read:
/// what the scan was given to hold is kept until it ends.
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_preview_scan_holds_the_pair_until_it_stops_reading() {
    let a = Arc::new(Device::new(1));
    a.write("f.bin", &noise(4096, 1));
    let (reading, mut started) = tokio::sync::mpsc::unbounded_channel();
    let (go_on, wait) = std::sync::mpsc::channel::<()>();
    let wait = Mutex::new(wait);
    let watch = PreviewWatch::new(
        "p",
        Arc::default(),
        Some(Arc::new(move |p: &Progress| {
            if p.checked == 1 {
                reading.send(()).unwrap();
                wait.lock().unwrap().recv().unwrap();
            }
        })),
    );
    let lock = Arc::new(());
    let (d, held) = (a.clone(), lock.clone());
    let scan = tokio::spawn(async move { d.sync.scan_watched(&watch, held).await });
    started.recv().await.unwrap();
    scan.abort();
    assert!(scan.await.unwrap_err().is_cancelled());
    assert_eq!(2, Arc::strong_count(&lock), "freed while still reading");
    go_on.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while Arc::strong_count(&lock) > 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("still held after the scan ended");
}

/// A replaced the folder with a file while a folder in it was deleted elsewhere. As the service does it,
/// only a run with news makes the others run: the file has to reach them that way.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_in_place_of_a_folder_reaches_every_device() {
    let d = [Device::new(1), Device::new(2), Device::new(3)];
    d[0].write("d/e/h/i.txt", b"one");
    settle(&[&d[0], &d[1], &d[2]]).await;
    std::fs::remove_dir_all(d[0].root.join("d")).unwrap();
    d[0].write("d", b"a file now");
    std::fs::remove_dir_all(d[2].root.join("d/e/h")).unwrap();
    d[2].sync.scan().await.unwrap();
    std::fs::remove_dir_all(d[1].root.join("d/e")).unwrap();
    settle(&[&d[1], &d[2]]).await;
    let mut due = std::collections::VecDeque::from([0]);
    while let Some(i) = due.pop_front() {
        let mut news = d[i].sync.scan().await.unwrap().changed > 0;
        let others = [(i + 1) % 3, (i + 2) % 3];
        for j in others {
            let r = d[i].pull_from(&d[j]).await;
            news |= r.taken + r.conflicts > 0 || (r.adopted > 0 && r.deferred == 0);
        }
        due.extend(others.into_iter().filter(|_| news));
    }
    for x in &d {
        assert!(x.root.join("d").is_file());
    }
}

/// A pull that made `d` again for an edited file was stopped, and another program has `d` open at the next
/// scan. B deletes `d` too: it stays deleted.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_open_elsewhere_after_a_stop_stays_deleted() {
    use std::os::windows::fs::OpenOptionsExt;
    let (mut a, b) = (Device::new(1), Device::new(2));
    a.write("d/x.txt", b"one");
    settle(&[&a, &b]).await;
    std::fs::remove_dir_all(a.root.join("d")).unwrap();
    b.write("d/x.txt", b"edited on B");
    b.sync.scan().await.unwrap();
    a.restart(Some(FaultPlan::stop_at(0)));
    a.sync.scan().await.unwrap();
    assert!(a.sync.pull(&a.link_to(&b)).await.is_err());
    a.restart(None);
    // Opened without sharing its deletion.
    let open = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(3)
        .custom_flags(0x0200_0000)
        .open(a.root.join("d"));
    std::fs::remove_dir_all(b.root.join("d")).unwrap();
    a.sync.scan().await.unwrap();
    drop(open);
    settle(&[&a, &b]).await;
    assert_eq!(
        (false, false),
        (a.root.join("d").exists(), b.root.join("d").exists())
    );
}

/// The same stop, and the folder it left holds a file somebody saved, under a private name: the
/// folder goes, that file goes to the bin.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_a_stopped_pull_left_goes_without_the_saved_file_in_it() {
    let (mut a, b) = (Device::new(1), Device::new(2));
    a.write("d/x.txt", b"one");
    settle(&[&a, &b]).await;
    std::fs::remove_dir_all(a.root.join("d")).unwrap();
    b.write("d/x.txt", b"edited on B");
    b.sync.scan().await.unwrap();
    a.restart(Some(FaultPlan::stop_at(0)));
    a.sync.scan().await.unwrap();
    assert!(a.sync.pull(&a.link_to(&b)).await.is_err());
    a.restart(None);
    a.write("d/1766000000000_4321_7.wasl-part", b"saved");
    a.sync.scan().await.unwrap();
    assert!(!a.root.join("d").exists());
    let bin = a.store.lock().bin_entries(Some("p")).unwrap();
    assert!(bin.iter().any(|e| e.entry.key == "d/1766000000000_4321_7"));
}

/// The same stop, then the person puts a file where the folder was. Linux and macOS answer "not a directory"
/// for `d/x.txt` then, not "not found".
#[tokio::test(flavor = "multi_thread")]
async fn a_file_where_the_folder_was_after_a_stop_does_not_end_every_scan() {
    let (mut a, b) = (Device::new(1), Device::new(2));
    a.write("d/x.txt", b"one");
    settle(&[&a, &b]).await;
    std::fs::remove_dir_all(a.root.join("d")).unwrap();
    b.write("d/x.txt", b"edited on B");
    b.sync.scan().await.unwrap();
    a.restart(Some(FaultPlan::stop_at(0)));
    a.sync.scan().await.unwrap();
    assert!(a.sync.pull(&a.link_to(&b)).await.is_err());
    a.restart(None);
    std::fs::remove_dir_all(a.root.join("d")).unwrap();
    a.write("d", b"a file of mine");
    a.sync.scan().await.unwrap();
}

/// Keeps other programs from reading `path` until the guard goes.
struct Closed {
    #[cfg(windows)]
    _open: std::fs::File,
    #[cfg(unix)]
    path: std::path::PathBuf,
}

fn close_off(path: &std::path::Path) -> Closed {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let mut how = std::fs::OpenOptions::new();
        // Shared with nobody; the flag lets a folder be opened too.
        how.read(true).share_mode(0).custom_flags(0x0200_0000);
        Closed {
            _open: how.open(path).unwrap(),
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o0)).unwrap();
        Closed {
            path: path.to_owned(),
        }
    }
}

#[cfg(unix)]
impl Drop for Closed {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o755));
    }
}

/// A file and a folder that can't be read now hold up nothing else, and nothing in them reads as
/// deleted or changed.
#[tokio::test(flavor = "multi_thread")]
async fn what_cant_be_read_holds_up_nothing_else() {
    let (a, b) = (Device::new(1), Device::new(2));
    a.write("open.txt", b"one");
    a.write("shut/in/x.txt", b"in there");
    settle(&[&a, &b]).await;
    a.write("open.txt", b"edited, and open in a program");
    a.write("new.txt", b"new, and open in a program");
    a.write("fine.txt", b"fine");
    let closed = ["open.txt", "new.txt", "shut"].map(|p| close_off(&a.root.join(p)));
    let r = a.sync.scan().await.unwrap();
    assert_eq!(vec!["new.txt", "open.txt"], r.unread_files);
    assert_eq!(vec!["shut"], r.unread_folders);
    assert_eq!(2, r.unread_notes().len());
    b.pull_from(&a).await;
    assert_eq!(b"fine".to_vec(), b.files()["fine.txt"]);
    assert_eq!(b"one".to_vec(), b.files()["open.txt"]);
    assert_eq!(b"in there".to_vec(), b.files()["shut/in/x.txt"]);
    drop(closed);
    settle(&[&a, &b]).await;
    assert_eq!(a.files(), b.files());
    assert_eq!(4, b.files().len());
}

/// A name with a backslash in it is refused by every other device: it stays here, and the rest syncs.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_name_no_device_accepts_holds_up_nothing_else() {
    let (a, b) = (Device::new(1), Device::new(2));
    a.write("fine.txt", b"fine");
    a.write("a\\b.txt", b"odd");
    a.write("c\\d/x.txt", b"in an odd folder");
    let r = a.sync.scan().await.unwrap();
    assert_eq!(
        (vec!["a\\b.txt".to_owned()], 1),
        (r.unread_files, r.unread_folders.len())
    );
    for _ in 0..2 {
        assert_eq!(0, b.pull_from(&a).await.deferred);
        assert_eq!(PullReport::default(), a.pull_from(&b).await);
    }
    assert_eq!(vec!["fine.txt"], b.files().into_keys().collect::<Vec<_>>());
}

/// The folder a stopped pull made stays open in a program: scans leave it out for a day, and then it
/// counts like any other folder.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_that_stays_open_after_a_stop_is_given_up_after_a_day() {
    use std::os::windows::fs::OpenOptionsExt;
    let (mut a, b) = (Device::new(1), Device::new(2));
    a.write("d/e/x.txt", b"one");
    settle(&[&a, &b]).await;
    std::fs::remove_dir_all(a.root.join("d")).unwrap();
    b.write("d/e/x.txt", b"edited on B");
    b.sync.scan().await.unwrap();
    a.restart(Some(FaultPlan::stop_at(0)));
    a.sync.scan().await.unwrap();
    assert!(a.sync.pull(&a.link_to(&b)).await.is_err());
    a.restart(None);
    let mut how = std::fs::OpenOptions::new();
    how.read(true).share_mode(3).custom_flags(0x0200_0000);
    let _open = how.open(a.root.join("d/e")).unwrap();
    let minute = 60 * 1000;
    for _ in 0..2 {
        assert_eq!(0, a.sync.scan().await.unwrap().changed);
        a.clock.0.fetch_add((12 * 60 - 1) * minute, Ordering::Relaxed);
    }
    assert_eq!(0, a.sync.scan().await.unwrap().changed);
    a.clock.0.fetch_add(3 * minute, Ordering::Relaxed);
    assert_eq!(2, a.sync.scan().await.unwrap().changed, "d and d/e");
    assert_eq!(0, a.sync.scan().await.unwrap().changed);
}

/// A stopped pull left the empty folder `d`, and a program has it open. B makes `d` again and deletes it
/// before A has the file in it: `d` stays deleted.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn a_noted_folder_made_and_deleted_again_elsewhere_stays_deleted() {
    use std::os::windows::fs::OpenOptionsExt;
    let (mut a, b) = (Device::new(1), Device::new(2));
    a.write("d/x.txt", b"one");
    settle(&[&a, &b]).await;
    std::fs::remove_dir_all(a.root.join("d")).unwrap();
    b.write("d/x.txt", b"edited on B");
    b.sync.scan().await.unwrap();
    a.restart(Some(FaultPlan::stop_at(0)));
    a.sync.scan().await.unwrap();
    assert!(a.sync.pull(&a.link_to(&b)).await.is_err());
    a.restart(None);
    let open = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(3)
        .custom_flags(0x0200_0000)
        .open(a.root.join("d"))
        .unwrap();
    std::fs::remove_dir_all(b.root.join("d")).unwrap();
    settle(&[&a, &b]).await;
    b.write("d/e/x.txt", b"made again");
    b.sync.scan().await.unwrap();
    // Gone before A asks for it, and before B's next scan.
    std::fs::remove_dir_all(b.root.join("d")).unwrap();
    a.pull_from(&b).await;
    for _ in 0..3 {
        b.pull_from(&a).await;
        a.pull_from(&b).await;
    }
    assert!(!b.root.join("d").exists());
    drop(open);
    settle(&[&a, &b]).await;
    assert_eq!(
        (false, false),
        (a.root.join("d").exists(), b.root.join("d").exists())
    );
}

/// The same folder, and B keeps what it made: everything arrives while the program still has `d` open, and
/// `d` is B's folder then, not one made here. Also when both had deleted `d` without knowing of each other.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_made_again_elsewhere_arrives_where_a_stopped_pull_left_an_empty_one() {
    use std::os::windows::fs::OpenOptionsExt;
    for apart in [false, true] {
        let (mut a, b) = (Device::new(1), Device::new(2));
        a.write("d/x.txt", b"one");
        settle(&[&a, &b]).await;
        std::fs::remove_dir_all(a.root.join("d")).unwrap();
        b.write("d/x.txt", b"edited on B");
        b.sync.scan().await.unwrap();
        a.restart(Some(FaultPlan::stop_at(0)));
        a.sync.scan().await.unwrap();
        assert!(a.sync.pull(&a.link_to(&b)).await.is_err());
        a.restart(None);
        let _open = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(3)
            .custom_flags(0x0200_0000)
            .open(a.root.join("d"))
            .unwrap();
        std::fs::remove_dir_all(b.root.join("d")).unwrap();
        b.sync.scan().await.unwrap();
        if !apart {
            settle(&[&a, &b]).await;
        }
        b.write("d/e/x.txt", b"made again");
        b.sync.scan().await.unwrap();
        assert_eq!(0, a.pull_from(&b).await.deferred, "apart: {apart}");
        assert_eq!(b.files(), a.files());
        assert_eq!(0, a.sync.scan().await.unwrap().changed, "apart: {apart}");
        settle(&[&a, &b]).await;
        assert_eq!(vec!["d/e/x.txt"], a.files().into_keys().collect::<Vec<_>>());
    }
}

/// A renamed folder sends none of its texts again: the other device has them all.
#[tokio::test(flavor = "multi_thread")]
async fn a_renamed_folder_of_two_hundred_files_sends_no_content() {
    for to in ["docs", "Papers"] {
        let (a, b) = (Device::new(1), Device::new(2));
        for i in 0..200u32 {
            let text: Vec<u8> = (0..40_000u32)
                .map(|n| (n * 31 + i * 7919) as u8 ^ (n >> 7) as u8)
                .collect();
            a.write(&format!("Docs/{i}.bin"), &text);
        }
        a.sync.scan().await.unwrap();
        let first = b.pull_from(&a).await;
        std::fs::rename(a.root.join("Docs"), a.root.join(to)).unwrap();
        a.sync.scan().await.unwrap();
        let again = b.pull_from(&a).await;
        println!(
            "Docs to {to}: {} bytes at first, {} for the rename",
            first.bytes_fetched, again.bytes_fetched
        );
        assert!(first.bytes_fetched > 0);
        assert_eq!(0, again.bytes_fetched, "Docs to {to}");
        assert_eq!(a.files(), b.files());
        assert_eq!(200, b.files().len());
    }
}

/// One device deletes a folder and makes a file of that name in another spelling, the other one works in
/// the folder meanwhile. No rename joins the two, so nobody may wait for the other in silence.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_and_a_file_of_one_name_in_two_spellings_never_wait_in_silence() {
    // What the other device does: edits a file, adds one, or makes the whole folder again.
    for (what, folding) in [0, 1, 2].into_iter().flat_map(|w| [(w, false), (w, true)]) {
        let (old, new) = if folding {
            ("Caf\u{e9}", "Cafe\u{301}")
        } else {
            ("Docs", "docs")
        };
        let device = |n| {
            if folding {
                Device::folding(n)
            } else {
                Device::new(n)
            }
        };
        let (a, b) = (device(1), device(2));
        a.write(&format!("{old}/a.txt"), b"first");
        a.sync.scan().await.unwrap();
        b.pull_from(&a).await;
        a.pull_from(&b).await;
        std::fs::remove_dir_all(a.root.join(old)).unwrap();
        a.sync.scan().await.unwrap();
        a.write(new, b"a file now");
        a.sync.scan().await.unwrap();
        if what == 2 {
            std::fs::remove_dir_all(b.root.join(old)).unwrap();
            b.sync.scan().await.unwrap();
        }
        b.write(&format!("{old}/{}.txt", ["a", "b", "c"][what]), b"written on B");
        b.sync.scan().await.unwrap();
        let mut last = (PullReport::default(), PullReport::default());
        for _ in 0..5 {
            last = (b.pull_from(&a).await, a.pull_from(&b).await);
        }
        for text in ["a file now", "written on B"] {
            assert!(
                a.holds(text.as_bytes()) || b.holds(text.as_bytes()),
                "{what} {old}: {text} is gone"
            );
        }
        for r in [&last.0, &last.1] {
            assert!(
                r.deferred == 0 || !r.clashes.is_empty(),
                "{what} {old}: waits in silence: {r:?}"
            );
        }
        let told = !last.0.clashes.is_empty() && !last.1.clashes.is_empty();
        assert!(told || a.files() == b.files(), "{what} {old}: {last:?}");
    }
}

/// Everyone pulls from everyone until nothing is left to do.
async fn until_quiet(d: &[&Device]) {
    for _ in 0..8 {
        let mut busy = false;
        for (i, to) in d.iter().enumerate() {
            for (j, from) in d.iter().enumerate().filter(|(j, _)| *j != i) {
                let r = to.pull_from(from).await;
                assert!(r.clashes.is_empty(), "{i} pulls {j}: {r:?}");
                busy |= r.taken + r.deferred + r.conflicts > 0;
            }
        }
        if !busy {
            return;
        }
    }
    panic!(
        "never quiet: {:?}",
        d.iter().map(|d| names_of(d)).collect::<Vec<_>>()
    );
}

/// The folder also holds a file that a rule leaves out on one device, which no other device knows of.
#[tokio::test(flavor = "multi_thread")]
async fn a_left_out_file_keeps_its_place_whatever_becomes_of_its_folder() {
    for (what, inner) in [("renamed", "Docs/In"), ("renamed", "Docs"), ("a file", "Docs")] {
        let (a, mut b) = (Device::new(1), Device::new(2));
        a.write("Docs/In/a.txt", b"shared");
        a.write("Docs/b.txt", b"shared too");
        a.sync.scan().await.unwrap();
        set_rules(&mut b, &["secret.txt"]);
        b.pull_from(&a).await;
        b.write(&format!("{inner}/secret.txt"), b"only on B");
        b.sync.scan().await.unwrap();
        if what == "renamed" {
            // The folder inside is deleted, the one around it renamed.
            std::fs::rename(a.root.join("Docs"), a.root.join("docs")).unwrap();
            std::fs::remove_dir_all(a.root.join("docs/In")).unwrap();
        } else {
            std::fs::remove_dir_all(a.root.join("Docs")).unwrap();
            a.write("docs", b"a file now");
        }
        let mut last = Vec::new();
        for _ in 0..5 {
            last = vec![b.pull_from(&a).await, a.pull_from(&b).await];
        }
        assert!(b.holds(b"only on B"), "{what} {inner}");
        assert!(!a.holds(b"only on B"), "{what} {inner}");
        for r in &last {
            assert!(
                r.deferred == 0 || !r.clashes.is_empty(),
                "{what} {inner}: waits in silence: {r:?}"
            );
        }
        if what == "renamed" {
            assert_eq!(0, last[0].deferred, "{what} {inner}");
            assert!(
                b.files().contains_key("docs/b.txt"),
                "{what} {inner}: {:?}",
                names_of(&b)
            );
        }
    }
}

/// Each device gives the folder another name. Nobody deleted a text, so both names stay, the same everywhere.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_renamed_to_two_names_ends_the_same_on_every_device() {
    for edit in [false, true] {
        let (a, b, c) = (Device::new(1), Device::new(2), Device::new(3));
        a.write("Docs/a.txt", b"one");
        a.write("Docs/in/b.txt", b"two");
        a.sync.scan().await.unwrap();
        until_quiet(&[&a, &b, &c]).await;
        std::fs::rename(a.root.join("Docs"), a.root.join("Papers")).unwrap();
        std::fs::rename(b.root.join("Docs"), b.root.join("Notes")).unwrap();
        if edit {
            c.write("Docs/a.txt", b"edited on C");
        }
        until_quiet(&[&a, &b, &c]).await;
        assert_eq!(a.files(), b.files());
        assert_eq!(a.files(), c.files());
        for name in ["Notes/a.txt", "Notes/in/b.txt", "Papers/a.txt", "Papers/in/b.txt"] {
            assert!(a.files().contains_key(name), "{name}: {:?}", names_of(&a));
        }
        assert_eq!(edit, a.holds(b"edited on C"));
    }
}

/// Both devices had the folder before they synced it, as after a change from another sync program.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_both_devices_already_had_is_renamed_without_a_copy() {
    let (a, b) = (Device::new(1), Device::new(2));
    for d in [&a, &b] {
        d.write("Docs/a.txt", b"the same on both");
        d.write("Docs/in/b.txt", b"this one too");
    }
    until_quiet(&[&a, &b]).await;
    for (from, to) in [("Docs", "docs"), ("docs", "Papers"), ("Papers", "Docs")] {
        std::fs::rename(a.root.join(from), a.root.join(to)).unwrap();
        a.sync.scan().await.unwrap();
        let r = b.pull_from(&a).await;
        assert_eq!(
            (0, 0, 0),
            (r.bytes_fetched, r.conflicts, r.deferred),
            "{from} to {to}"
        );
        assert_eq!(a.files(), b.files(), "{from} to {to}");
        until_quiet(&[&a, &b]).await;
        assert_eq!(
            [format!("{to}/a.txt"), format!("{to}/in/b.txt")],
            names_of(&b)[..]
        );
    }
}

/// A made a file where its folder was, B gave the same folder's name another spelling. Each deleted the
/// name the other one has, and a folder can't follow a file: the file follows, and is kept beside.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_and_a_folder_that_each_left_the_others_name_settle() {
    for holds in [false, true] {
        let (a, b) = (Device::new(1), Device::new(2));
        // Neither has heard of the other yet.
        a.write("D/a.txt", b"old");
        a.sync.scan().await.unwrap();
        std::fs::remove_dir_all(a.root.join("D")).unwrap();
        a.sync.scan().await.unwrap();
        a.write("d", b"a file now");
        a.sync.scan().await.unwrap();
        std::fs::create_dir(b.root.join("d")).unwrap();
        if holds {
            b.write("d/b.txt", b"written on B");
        }
        b.sync.scan().await.unwrap();
        std::fs::rename(b.root.join("d"), b.root.join("D")).unwrap();
        b.sync.scan().await.unwrap();
        until_quiet(&[&a, &b]).await;
        assert_eq!(a.files(), b.files());
        assert!(a.holds(b"a file now"));
        assert!(a.root.join("D").is_dir() && b.root.join("D").is_dir());
        assert_eq!(holds, a.holds(b"written on B"));
    }
}

/// A rule leaves a file out that was synced before, and it changes or goes: that is nobody's business, and
/// must not hold up its folder.
#[tokio::test(flavor = "multi_thread")]
async fn a_changed_left_out_file_does_not_hold_up_a_folder_rename() {
    for text in [Some("x, and more"), None] {
        let (a, mut b) = (Device::new(1), Device::new(2));
        a.write("Docs/a.txt", b"a");
        a.write("Docs/x.log", b"x");
        a.sync.scan().await.unwrap();
        b.pull_from(&a).await;
        set_rules(&mut b, &["x.log"]);
        b.sync.scan().await.unwrap();
        match text {
            Some(text) => b.write("Docs/x.log", text.as_bytes()),
            None => std::fs::remove_file(b.root.join("Docs/x.log")).unwrap(),
        }
        std::fs::rename(a.root.join("Docs"), a.root.join("docs")).unwrap();
        a.sync.scan().await.unwrap();
        let r = b.pull_from(&a).await;
        assert_eq!((0, 0), (r.deferred, r.bytes_fetched), "{text:?}: {r:?}");
        assert!(
            b.files().contains_key("docs/a.txt"),
            "{text:?}: {:?}",
            names_of(&b)
        );
        assert_eq!(text.is_some(), b.holds(b"x, and more"));
        until_quiet(&[&a, &b]).await;
        assert!(a.holds(b"x") && a.holds(b"a"));
    }
}

/// B follows a rename and is stopped anywhere in that pull. Then A deletes the folder: it stays deleted.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_deleted_after_a_stopped_rename_stays_deleted() {
    // Whether A also edits a file, and adds one, when it renames.
    let names = [("Docs", "docs"), ("Caf\u{e9}", "Cafe\u{301}")];
    for (more, (old, new)) in [false, true].into_iter().flat_map(|m| names.map(|n| (m, n))) {
        for at in 0.. {
            let (a, mut b) = (Device::new(1), Device::new(2));
            a.write(&format!("{old}/a.txt"), b"one");
            a.write(&format!("{old}/in/b.txt"), b"two");
            a.write("other.txt", b"other");
            a.sync.scan().await.unwrap();
            b.pull_from(&a).await;
            std::fs::rename(a.root.join(old), a.root.join(new)).unwrap();
            if more {
                a.write(&format!("{new}/a.txt"), b"one, edited on A");
                a.write(&format!("{new}/new.txt"), b"three");
            }
            a.sync.scan().await.unwrap();
            let plan = FaultPlan::stop_at(at);
            b.restart(Some(plan.clone()));
            b.sync.scan().await.unwrap();
            let _ = b.sync.pull(&b.link_to(&a)).await;
            let stopped = plan.stopped_at();
            b.restart(None);
            std::fs::remove_dir_all(a.root.join(new)).unwrap();
            until_quiet(&[&a, &b]).await;
            for d in [&a, &b] {
                assert_eq!(
                    ["other.txt"],
                    names_of(d)[..],
                    "{old}, more {more}, stop {at} {stopped:?}"
                );
            }
            if stopped.is_none() {
                break;
            }
        }
    }
}

/// The list of what changed is longer than one pull reads, and the old names come last in it.
#[tokio::test(flavor = "multi_thread")]
async fn a_big_folder_rename_read_in_parts_is_followed() {
    let (a, mut b) = (Device::new(1), Device::new(2));
    for n in 0..600 {
        a.write(&format!("Docs/{n}.txt"), n.to_string().as_bytes());
    }
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    let whole = DeviceSync::new(
        b.store.clone(),
        b.fs.clone(),
        b.pair.clone(),
        SHARE,
        b.key.id(),
        b.clock.clone(),
    );
    b.sync = whole.with_pull_limit(10, 1 << 20);
    std::fs::rename(a.root.join("Docs"), a.root.join("docs")).unwrap();
    a.sync.scan().await.unwrap();
    for _ in 0..8 {
        let r = b.pull_from(&a).await;
        assert_eq!((0, 0), (r.clashes.len(), r.bytes_fetched), "{r:?}");
    }
    assert_eq!(a.files(), b.files());
}

/// As above, with renames inside the folder too: a stop between those and the folder's own.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_deleted_after_a_stopped_rename_with_renames_inside_stays_deleted() {
    for (n, old, new) in [(0, "Docs", "docs"), (1, "Caf\u{e9}", "Cafe\u{301}")] {
        let (sub, new_sub) = [("Sub", "sub"), ("\u{e9}", "e\u{301}")][n];
        for at in 0.. {
            let (a, mut b) = (Device::new(1), Device::new(2));
            a.write(&format!("{old}/a.txt"), b"one");
            a.write(&format!("{old}/{sub}/B.txt"), b"two");
            a.sync.scan().await.unwrap();
            b.pull_from(&a).await;
            let mv = |from: &str, to: &str| std::fs::rename(a.root.join(from), a.root.join(to)).unwrap();
            mv(&format!("{old}/{sub}/B.txt"), &format!("{old}/{sub}/b.txt"));
            mv(&format!("{old}/{sub}"), &format!("{old}/{new_sub}"));
            mv(old, new);
            a.sync.scan().await.unwrap();
            let plan = FaultPlan::stop_at(at);
            b.restart(Some(plan.clone()));
            b.sync.scan().await.unwrap();
            let _ = b.sync.pull(&b.link_to(&a)).await;
            let stopped = plan.stopped_at();
            b.restart(None);
            std::fs::remove_dir_all(a.root.join(new)).unwrap();
            until_quiet(&[&a, &b]).await;
            for d in [&a, &b] {
                assert!(dirs(d).is_empty(), "{old}, stop {at} {stopped:?}: {:?}", dirs(d));
                assert!(
                    names_of(d).is_empty(),
                    "{old}, stop {at} {stopped:?}: {:?}",
                    names_of(d)
                );
            }
            if stopped.is_none() {
                break;
            }
        }
    }
}

/// A file open in the folder keeps the folder from being renamed: what was renamed inside it goes back, so
/// a deletion of the folder still reaches it.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_that_could_not_be_renamed_keeps_its_names_inside() {
    use std::os::windows::fs::OpenOptionsExt;
    let (a, b) = (Device::new(1), Device::new(2));
    a.write("Docs/a.txt", b"one");
    a.write("Docs/Sub/b.txt", b"two");
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    std::fs::rename(a.root.join("Docs/Sub"), a.root.join("Docs/sub")).unwrap();
    std::fs::rename(a.root.join("Docs"), a.root.join("docs")).unwrap();
    a.sync.scan().await.unwrap();
    let open = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(3)
        .open(b.root.join("Docs/a.txt"))
        .unwrap();
    assert!(b.pull_from(&a).await.deferred > 0);
    assert_eq!(["Docs/Sub/b.txt", "Docs/a.txt"], names_of(&b)[..]);
    drop(open);
    std::fs::remove_dir_all(a.root.join("docs")).unwrap();
    until_quiet(&[&a, &b]).await;
    assert!(names_of(&a).is_empty() && names_of(&b).is_empty());
}

/// A program holds something of a folder that the other device renamed: every pull names it by its name
/// here, also when a rule leaves it out, so the person knows what to close. After that the folder follows.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn a_file_held_open_in_a_renamed_folder_is_named() {
    use std::os::windows::fs::OpenOptionsExt;
    for held in ["Docs/Sub/b.txt", "Docs/lock.tmp"] {
        let (a, mut b) = (Device::new(1), Device::new(2));
        set_rules(&mut b, &["*.tmp"]);
        a.write("Docs/a.txt", b"one");
        a.write("Docs/Sub/b.txt", b"two");
        a.sync.scan().await.unwrap();
        b.pull_from(&a).await;
        b.write("Docs/lock.tmp", b"left out");
        std::fs::rename(a.root.join("Docs"), a.root.join("docs")).unwrap();
        a.sync.scan().await.unwrap();
        // As an editor does: others may read, nobody may rename.
        let mut how = std::fs::File::options();
        let open = how.read(true).share_mode(1).open(b.root.join(held)).unwrap();
        for _ in 0..2 {
            let r = b.pull_from(&a).await;
            assert_eq!([held], r.open_here[..], "{r:?}");
            assert!(r.deferred > r.held, "{r:?}");
        }
        drop(open);
        let r = b.pull_from(&a).await;
        assert_eq!((0, 0), (r.deferred, r.open_here.len()), "{r:?}");
        assert!(b.root.join("docs/lock.tmp").exists());
        assert!(
            names_of(&b).contains(&"docs/a.txt".to_owned()),
            "{:?}",
            names_of(&b)
        );
    }
}

/// A pull that ended leaves no note of its renames for a later scan to undo.
#[tokio::test(flavor = "multi_thread")]
async fn a_finished_pull_leaves_no_note_of_its_renames() {
    let (a, b) = (Device::new(1), Device::new(2));
    a.write("Docs/a.txt", b"one");
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    a.pull_from(&b).await;
    a.write("Docs/Sub/y.txt", b"y");
    std::fs::rename(a.root.join("Docs/Sub"), a.root.join("Docs/sub")).unwrap();
    std::fs::rename(a.root.join("Docs"), a.root.join("docs")).unwrap();
    a.sync.scan().await.unwrap();
    // Nothing in the folder is unchanged here: it was deleted and made again.
    std::fs::remove_dir_all(b.root.join("Docs")).unwrap();
    b.sync.scan().await.unwrap();
    b.write("Docs/a.txt", b"again");
    b.write("Docs/Sub/x.txt", b"x");
    let r = b.pull_from(&a).await;
    assert_eq!((0, 0), (r.deferred, r.clashes.len()), "{r:?}");
    let names = |d: &Device| settle::everything(d).into_keys().collect::<Vec<_>>();
    assert!(names(&b).contains(&"docs/sub/".to_owned()), "{:?}", names(&b));
    // A person gives the outer folder its old name back, before the next scan.
    std::fs::rename(b.root.join("docs"), b.root.join("Docs")).unwrap();
    b.sync.scan().await.unwrap();
    assert!(
        names(&b).contains(&"Docs/sub/".to_owned()),
        "the scan renamed the inner folder too: {:?}",
        names(&b)
    );
}

/// A new file that moved along with a renamed folder has a name only this device's index knows: the pull
/// says so once, or the device that waits for it is not told.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_file_that_moved_along_is_news() {
    let news = |d: &Device| d.store.lock().device_news(Some("p")).unwrap().len();
    let told = |d: &Device| {
        let s = d.store.lock();
        for (pair, device, n) in s.device_news(Some("p")).unwrap() {
            s.device_told(&pair, &device, n).unwrap();
        }
    };
    let (a, b) = (Device::new(1), Device::new(2));
    a.write("Caf\u{e9}/a.txt", b"one");
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    a.pull_from(&b).await;
    std::fs::rename(a.root.join("Caf\u{e9}"), a.root.join("Cafe\u{301}")).unwrap();
    b.write("Caf\u{e9}/new.txt", b"new");
    b.sync.scan().await.unwrap();
    assert_eq!(1, a.pull_from(&b).await.deferred);
    told(&b);
    assert_eq!(0, news(&b));
    let r = b.pull_from(&a).await;
    assert_eq!((3, 1), (r.renamed, news(&b)), "{r:?}");
    told(&b);
    assert_eq!(1, a.pull_from(&b).await.taken);
    // Said once: two devices that tell each other for ever would never be quiet.
    let r = b.pull_from(&a).await;
    assert_eq!((0, 0), (r.renamed, news(&b)), "{r:?}");
}

/// A folder with an edit in it follows a rename only where the rules here pick the same items under both
/// names. Otherwise it keeps its name, with everything in it, and the person is told the two names.
#[tokio::test(flavor = "multi_thread")]
async fn an_edited_folder_follows_a_rename_only_where_the_rules_pick_the_same_items() {
    for (rules, file, follows) in [
        (vec!["/Docs/x.log"], "", false),
        (vec!["/Docs/in"], "", false),
        (vec!["/docs/in/y.txt"], "", false),
        (vec!["x.log", "/*/in"], "", true),
        // A rule file goes along with the folder it is in.
        (vec![], "/x.log\n", true),
    ] {
        let (a, mut b) = (Device::new(1), Device::new(2));
        a.write("Docs/a.txt", b"one");
        if !file.is_empty() {
            a.write("Docs/.waslignore", file.as_bytes());
        }
        a.sync.scan().await.unwrap();
        if !rules.is_empty() {
            set_rules(&mut b, &rules);
        }
        b.pull_from(&a).await;
        b.write("Docs/x.log", b"x");
        b.write("Docs/in/y.txt", b"y");
        b.write("Docs/a.txt", b"edited");
        std::fs::rename(a.root.join("Docs"), a.root.join("docs")).unwrap();
        a.sync.scan().await.unwrap();
        let r = b.pull_from(&a).await;
        let name = if follows { "docs" } else { "Docs" };
        let told = ["Docs", "docs"].map(|n| r.clashes.contains(&n.to_owned()));
        assert_eq!([!follows; 2], told, "{rules:?} {file:?}: {r:?}");
        assert_eq!(
            (follows, r.held),
            (r.clashes.is_empty(), r.deferred),
            "{rules:?} {file:?}: {r:?}"
        );
        let mut left = vec!["a.txt", "in/y.txt", "x.log"];
        left.extend((!file.is_empty()).then_some(".waslignore"));
        left.sort_unstable();
        let left: Vec<String> = left.iter().map(|f| format!("{name}/{f}")).collect();
        assert_eq!(left, names_of(&b), "{rules:?} {file:?}");
    }
}

/// The rules read an item by its name on this disk, also in a folder that has another name on the peer.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn rules_are_compared_by_the_names_of_this_disk() {
    for (rule, follows) in [("/What\u{ff1f} 1/x.log", false), ("x.log", true)] {
        let (a, mut b) = (Device::new(1), Device::windows(2));
        a.write("What? 1/a.txt", b"one");
        a.sync.scan().await.unwrap();
        set_rules(&mut b, &[rule]);
        b.pull_from(&a).await;
        b.write("What\u{ff1f} 1/x.log", b"x");
        b.write("What\u{ff1f} 1/a.txt", b"edited");
        std::fs::rename(a.root.join("What? 1"), a.root.join("what? 1")).unwrap();
        a.sync.scan().await.unwrap();
        let r = b.pull_from(&a).await;
        assert_eq!(follows, r.clashes.is_empty(), "{rule}: {r:?}");
        let left = if follows {
            "what\u{ff1f} 1/x.log"
        } else {
            "What\u{ff1f} 1/x.log"
        };
        assert!(
            names_of(&b).contains(&left.to_owned()),
            "{rule}: {:?}",
            names_of(&b)
        );
    }
}

/// Each of two devices gave up the name the other has, and one of them read that in an earlier pull: they
/// still agree on one name, and don't both wait for the other.
#[tokio::test(flavor = "multi_thread")]
async fn two_devices_that_each_gave_up_the_others_name_agree_on_one() {
    // With `many`, the other device's list takes more than one pull to read.
    for (one, other, many) in [("D", "d", false), ("d", "D", false), ("D", "d", true)] {
        let (a, mut b) = (Device::new(1), Device::new(2));
        a.write(&format!("{one}/old.txt"), b"old");
        a.sync.scan().await.unwrap();
        std::fs::remove_dir_all(a.root.join(one)).unwrap();
        b.write(&format!("{other}/b.txt"), b"written on B");
        b.sync.scan().await.unwrap();
        std::fs::rename(b.root.join(other), b.root.join(one)).unwrap();
        // B reads to the end that A gave the name up.
        a.sync.scan().await.unwrap();
        if many {
            for i in 0..1100 {
                a.write(&format!("n/{i}.txt"), b"n");
            }
            a.sync.scan().await.unwrap();
            b.sync = b.sync.with_pull_limit(1, usize::MAX);
        }
        while b.pull_from(&a).await.truncated {}
        a.write(&format!("{other}/a.txt"), b"written on A");
        until_quiet(&[&a, &b]).await;
        assert_eq!(a.files(), b.files());
        assert!(a.holds(b"written on A") && a.holds(b"written on B"));
        assert_eq!(2, a.files().keys().filter(|k| !k.starts_with("n/")).count());
    }
}

/// #174: a file whose name has the greatest length a disk takes, or nearly, comes from another device,
/// also when another name has the same start, and so does its next version. The staged file a stopped
/// transfer left is never synced and is gone once the file is here.
#[tokio::test(flavor = "multi_thread")]
async fn files_with_the_longest_names_come_from_another_device() {
    let (a, b) = (Device::new(1), Device::new(2));
    let name = |len: usize, end: &str| format!("{}{end}", "a".repeat(len - end.len()));
    let names = [(225, "1.txt"), (245, "1.txt"), (255, "1.txt"), (255, "2.txt")].map(|(n, end)| name(n, end));
    for n in &names {
        a.write(n, n.as_bytes());
    }
    let fs = StdFs::new(b.root.clone(), b.root.join("../bin"));
    let staged = wasl_fs::LocalFs::staging_path(&fs, &names[2]).unwrap();
    std::fs::write(staged, b"half of it").unwrap();
    for edited in [false, true] {
        if edited {
            a.write(&names[3], b"changed");
        }
        a.sync.scan().await.unwrap();
        assert_eq!(0, b.pull_from(&a).await.deferred, "edited: {edited}");
        assert!(a.files() == b.files(), "edited: {edited}: {:?}", b.files().keys());
    }
    a.pull_from(&b).await;
    assert_eq!(4, a.files().len());
    assert_eq!(1, b.bin_count(), "the first version of the edited file");
}

/// The folder was moved away, or its drive unplugged: that is what is said, and it isn't everything in
/// it deleted.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_that_is_gone_says_so_and_nothing_is_deleted_elsewhere() {
    let (a, b) = (Device::new(1), Device::new(2));
    a.write("one.txt", b"one");
    a.write("sub/two.txt", b"two");
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    let both = b.files();
    assert_eq!(2, both.len());

    let away = a.root.with_file_name("moved");
    std::fs::rename(&a.root, &away).unwrap();
    for _ in 0..2 {
        let e = a.sync.scan().await.unwrap_err();
        assert_eq!(wasl_core::ErrorKind::FolderMissing, e.kind(), "{e}");
        b.pull_from(&a).await;
        assert_eq!(both, b.files());
    }
    std::fs::rename(&away, &a.root).unwrap();
    assert_eq!(0, a.sync.scan().await.unwrap().changed);
    b.pull_from(&a).await;
    assert_eq!((both, 0), (b.files(), b.bin_count()));
}

/// The folder goes while files are still coming: what comes next must not make it again, with next to
/// nothing in it. The next look would take the rest for deleted, here and then on every device.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_that_goes_during_a_sync_is_not_made_again() {
    let (a, b) = (Device::new(1), Device::new(2));
    a.write("kept.txt", b"kept");
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    b.write("new/folder/file.txt", b"new");
    b.sync.scan().await.unwrap();

    a.sync.scan().await.unwrap();
    let away = a.root.with_file_name("moved");
    std::fs::rename(&a.root, &away).unwrap();
    let _ = a.sync.pull(&a.link_to(&b)).await;
    assert!(!a.root.exists(), "made again");
    assert!(a.sync.scan().await.is_err());
    b.pull_from(&a).await;
    assert!(b.holds(b"kept") && b.holds(b"new"));

    std::fs::rename(&away, &a.root).unwrap();
    a.pull_from(&b).await;
    b.pull_from(&a).await;
    assert_eq!((2, a.files()), (b.files().len(), b.files()));
}

/// The folder goes while its files are being read: the ones not read yet aren't deleted.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_that_goes_while_it_is_read_deletes_nothing() {
    let copies = tempfile::tempdir().unwrap();
    let opens = common::SlowOpens::copying(copies.path());
    let a = Device::build(1, None, Disk::Saved(opens.clone()));
    let b = Device::new(2);
    for name in ["1.txt", "2.txt", "3.txt"] {
        a.write(name, b"first");
    }
    a.sync.scan().await.unwrap();
    b.pull_from(&a).await;
    for name in ["1.txt", "2.txt", "3.txt"] {
        a.write(name, b"the second");
    }
    let (root, away) = (a.root.clone(), a.root.with_file_name("moved"));
    *opens.after_copy.lock().unwrap() = Some(Box::new(move || std::fs::rename(root, away).unwrap()));
    let e = a.sync.scan().await.unwrap_err();
    assert_eq!(wasl_core::ErrorKind::FolderMissing, e.kind(), "{e}");
    b.pull_from(&a).await;
    assert_eq!((3, 0), (b.files().len(), b.bin_count()));
}

/// The names in the folder of `d`, folders too, that are Wasl's own.
fn own_names(d: &Device) -> Vec<String> {
    let mut found = Vec::new();
    let mut todo = vec![d.root.clone()];
    while let Some(dir) = todo.pop() {
        for e in std::fs::read_dir(dir).unwrap().map(Result::unwrap) {
            let name = e.file_name().into_string().unwrap();
            if name.ends_with(wasl_fs::PART_SUFFIX) {
                found.push(name);
            } else if e.file_type().unwrap().is_dir() {
                todo.push(e.path());
            }
        }
    }
    found.sort();
    found
}

/// Writes `rel` as if months ago.
fn long_ago(d: &Device, rel: &str, bytes: &[u8]) {
    d.write(rel, bytes);
    let old = filetime::FileTime::from_unix_time(1_700_000_000, 0);
    filetime::set_file_mtime(d.root.join(rel), old).unwrap();
}

/// What a transfer that was cut off left: the pieces that came, by the hash of each.
fn leave_pieces(d: &Device, name: &str) -> PathBuf {
    let dir = d.root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    for piece in [&b"one piece"[..], b"another"] {
        std::fs::write(dir.join(blake3::hash(piece).to_hex().as_str()), piece).unwrap();
    }
    dir
}

/// A crash, an empty battery or a restart during a big file left all of its pieces in the person's
/// folder for good, once the file had come another way.
#[tokio::test(flavor = "multi_thread")]
async fn the_pieces_of_a_transfer_that_was_cut_off_go_at_the_next_look() {
    let (a, b) = (Device::new(1), Device::new(2));
    a.write("music/big1.wav", &noise(3 << 20, 1));
    a.sync.scan().await.unwrap();
    let cut = "a".repeat(200);
    let left = [
        leave_pieces(&b, "music/big1.wav.wasl-part.19af-0.wasl-part"),
        // The file it was for has gone since, or never came.
        leave_pieces(&b, "other.bin.wasl-part.19af3b2c1d0-1f.wasl-part"),
        // A long name is cut, with a hash of the whole one.
        leave_pieces(&b, &format!("{cut}.0123456789abcdef.19af3b2c1d0-2.wasl-part")),
    ];
    // Put together, and not yet in its place when the process ended, some hours ago.
    b.write("here.txt", b"here");
    let long = format!("{}.txt", "b".repeat(245));
    b.write(&long, b"long");
    b.sync.scan().await.unwrap();
    assert!(left.iter().all(|d| !d.exists()), "{:?}", own_names(&b));
    long_ago(&b, "here.txt.wasl-part", b"most of it");
    long_ago(&b, &wasl_fs::own_name(&long, wasl_fs::PART_SUFFIX), b"some of it");
    b.pull_from(&a).await;
    a.pull_from(&b).await;
    assert_eq!(Vec::<String>::new(), own_names(&b));
    assert_eq!(a.files(), b.files());
    assert_eq!(0, b.bin_count());
}

/// Taking back what an agent changed puts the earlier version together beside its place, with its old
/// time, and that can be the only copy: while a session waits, no such file is taken for a leftover.
#[tokio::test(flavor = "multi_thread")]
async fn what_an_agents_session_puts_back_is_no_leftover() {
    use wasl_store::{Changeset, ChangesetStatus};
    let d = Device::new(1);
    d.write("a.txt", b"a");
    d.sync.scan().await.unwrap();
    let cs = Changeset {
        id: "cs".into(),
        pair_id: Some("p".into()),
        actor: "agent:test".into(),
        label: None,
        scope: String::new(),
        session: None,
        status: ChangesetStatus::Held,
        started_at: 1,
        ended_at: Some(2),
        decided_at: None,
    };
    d.store.lock().create_changeset(&cs, &[]).unwrap();
    long_ago(&d, "a.txt.wasl-part", b"the earlier version");
    d.sync.scan().await.unwrap();
    assert_eq!(vec!["a.txt.wasl-part"], own_names(&d));
    let decided = ChangesetStatus::Reverted;
    d.store.lock().decide_changeset("cs", decided, 3).unwrap();
    d.sync.scan().await.unwrap();
    assert!(own_names(&d).is_empty());
}

/// Only what Wasl made: the same endings on a person's file or folder, and what another program put in a
/// folder of pieces, stay.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_a_person_made_goes_with_the_pieces() {
    let b = Device::new(2);
    b.write("mine.wasl-part/notes.txt", b"mine");
    b.write("song.wasl-part.live-set.wasl-part/notes.txt", b"mine");
    b.write("x.bin.wasl-part.19af-0.wasl-part/notes.txt", b"mine");
    b.write("x.bin.wasl-part.19af-1.wasl-part/deep/notes.txt", b"mine");
    b.write("19af-2.wasl-part/notes.txt", b"mine");
    b.write("a.wasl-part.19af-3.wasl-part.txt", b"mine");
    // Being put together now by a restore, which isn't a sync.
    b.write("fresh.bin", b"fresh");
    b.write("fresh.bin.wasl-part", b"on its way");
    // Beside no file that Wasl knows.
    long_ago(&b, "thesis.wasl-part", b"mine");
    let before = b.files();
    for _ in 0..3 {
        b.sync.scan().await.unwrap();
    }
    assert_eq!(before, b.files());
}

/// A sync that is stopped (paused, or the app closes) takes the pieces that came with it.
#[tokio::test(flavor = "multi_thread")]
async fn a_transfer_that_is_stopped_takes_its_pieces_with_it() {
    let (a, b) = (Device::new(1), Device::new(2));
    a.write("big.bin", &noise(1 << 20, 2));
    a.sync.scan().await.unwrap();
    b.sync.scan().await.unwrap();
    let link = OneChunkAtATime {
        link: Box::new(b.link_to(&a)),
        turn: tokio::sync::Mutex::new(()),
    };
    // No piece comes while this is held.
    let _held = link.turn.lock().await;
    let mut pull = Box::pin(b.sync.pull(&link));
    for _ in 0..200 {
        let ended = tokio::time::timeout(Duration::from_millis(20), &mut pull).await;
        assert!(ended.is_err(), "it ended by itself");
        if !own_names(&b).is_empty() {
            break;
        }
    }
    assert_eq!(1, own_names(&b).len(), "the transfer has begun");
    drop(pull);
    assert_eq!(Vec::<String>::new(), own_names(&b));
}
