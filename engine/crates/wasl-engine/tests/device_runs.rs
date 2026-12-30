//! What a folder says while files are copied between devices: how far the one that fetches is, what
//! the one that sends knows of the other, and how a run is stopped.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use wasl_chunk::Hash;
use wasl_core::Route;
use wasl_engine::{DeviceRuns, DeviceService, DeviceSync, EngineError, PullReport, Standing, SystemClock};
use wasl_fs::{LocalFs, StdFs};
use wasl_net::{
    DeviceId, DeviceKey, IndexPage, LocalLink, PeerError, PeerLink, PeerResult, PeerService, ShareId,
};
use wasl_store::{Pair, SharedStore, Store};

const SHARE: ShareId = ShareId([7; 16]);
const MB: usize = 1 << 20;

struct Device {
    key: DeviceKey,
    root: PathBuf,
    store: SharedStore,
    fs: Arc<dyn LocalFs>,
    pair: Pair,
    service: Arc<DeviceService>,
    changes: Arc<AtomicUsize>,
    pull_limit: Option<(usize, usize)>,
    _dir: tempfile::TempDir,
}

fn service(store: &SharedStore, fs: &Arc<dyn LocalFs>, changes: &Arc<AtomicUsize>) -> Arc<DeviceService> {
    let (open, changes) = (fs.clone(), changes.clone());
    let service = DeviceService::new(store.clone(), move |_| Ok(open.clone()), |_, _, _| {});
    service.runs().on_change(Arc::new(move || {
        changes.fetch_add(1, SeqCst);
    }));
    Arc::new(service)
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
        pair.mass_delete_guard = false;
        {
            let s = store.lock();
            s.create_pair(&pair).unwrap();
            s.set_share_id("p", &SHARE.to_hex()).unwrap();
            for seed in 1..=4u8 {
                let id = DeviceKey::from_seed(&[seed; 32]).id().to_string();
                s.set_device_known(&id, true).unwrap();
            }
        }
        let fs: Arc<dyn LocalFs> = Arc::new(StdFs::new(&root, &bin));
        let changes = Arc::new(AtomicUsize::new(0));
        Device {
            key: DeviceKey::from_seed(&[n; 32]),
            root,
            service: service(&store, &fs, &changes),
            store,
            fs,
            pair,
            changes,
            pull_limit: None,
            _dir: dir,
        }
    }

    fn write(&self, rel: &str, bytes: &[u8]) {
        std::fs::write(self.root.join(rel), bytes).unwrap();
    }

    fn files(&self) -> usize {
        std::fs::read_dir(&self.root).unwrap().count()
    }

    fn runs(&self) -> DeviceRuns {
        self.service.runs().clone()
    }

    fn link(&self, to: &Device) -> Slow {
        let service = to.service.clone() as Arc<dyn PeerService>;
        Slow {
            inner: LocalLink::new(self.key.id(), to.key.id(), service),
            pause: Duration::ZERO,
            chunks_left: AtomicUsize::new(usize::MAX),
            old: false,
            page: usize::MAX,
            seen: Box::new(|| {}),
        }
    }

    fn sync(&self) -> DeviceSync {
        let sync = DeviceSync::new(
            self.store.clone(),
            self.fs.clone(),
            self.pair.clone(),
            SHARE,
            self.key.id(),
            Arc::new(SystemClock),
        );
        match self.pull_limit {
            Some((entries, bytes)) => sync.with_pull_limit(entries, bytes),
            None => sync,
        }
    }

    /// One run: a scan, and a pull over each link.
    async fn run(&self, links: &[&Slow]) -> Vec<Result<PullReport, EngineError>> {
        let run = Arc::new(self.runs().begin("p", true));
        let sync = self.sync().in_run(run.clone());
        sync.scan().await.unwrap();
        let mut out = Vec::new();
        for l in links {
            out.push(sync.pull(*l).await);
        }
        drop(sync);
        if out.iter().flatten().any(|r| r.truncated) {
            Arc::into_inner(run).unwrap().goes_on();
        }
        out
    }

    fn standing(&self, of: &Device) -> Standing {
        self.runs().standing(&self.store, "p", of.key.id())
    }

    fn changes(&self) -> usize {
        self.changes.load(SeqCst)
    }
}

/// A slow connection that can break off, and one to an older version, which doesn't ask once more at
/// the end.
struct Slow {
    inner: LocalLink,
    pause: Duration,
    chunks_left: AtomicUsize,
    old: bool,
    page: usize,
    /// Called before each part of a file is asked for.
    seen: Box<dyn Fn() + Send + Sync>,
}

#[async_trait::async_trait]
impl PeerLink for Slow {
    fn peer(&self) -> DeviceId {
        self.inner.peer()
    }
    async fn shared(&self) -> PeerResult<Vec<ShareId>> {
        self.inner.shared().await
    }
    async fn changes_since(&self, pair: ShareId, since: u64, limit: usize) -> PeerResult<IndexPage> {
        if self.old && limit == 1 {
            return Err(PeerError::Gone);
        }
        self.inner.changes_since(pair, since, limit.min(self.page)).await
    }
    async fn chunk_list(&self, pair: ShareId, key: &str, blake3: Hash) -> PeerResult<wasl_chunk::ChunkList> {
        self.inner.chunk_list(pair, key, blake3).await
    }
    async fn chunk(&self, pair: ShareId, hash: Hash) -> PeerResult<Vec<u8>> {
        let left = self.chunks_left.load(SeqCst);
        self.chunks_left.store(left.saturating_sub(1), SeqCst);
        if left == 0 {
            return Err(PeerError::Gone);
        }
        let got = self.inner.chunk(pair, hash).await;
        (self.seen)();
        tokio::time::sleep(self.pause).await;
        got
    }
    async fn notify(&self, pair: ShareId, seq: u64) -> PeerResult<()> {
        self.inner.notify(pair, seq).await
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

fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x.to_le_bytes()
    };
    let mut out: Vec<u8> = (0..len.div_ceil(8)).flat_map(|_| next()).collect();
    out.truncate(len);
    out
}

/// (files done, files in all, bytes done, bytes in all) at every part of a file that came.
type Seen = Arc<Mutex<Vec<(u64, u64, u64, u64)>>>;

fn watch(link: &mut Slow, runs: DeviceRuns) -> Seen {
    let seen: Seen = Arc::default();
    let s = seen.clone();
    link.seen = Box::new(move || {
        let p = runs.progress("p").expect("syncing while files come");
        assert!(p.current_file.is_some());
        s.lock()
            .unwrap()
            .push((p.done_actions, p.total_actions, p.bytes_done, p.bytes_total));
    });
    seen
}

fn never_falls(seen: &[(u64, u64, u64, u64)]) {
    for w in seen.windows(2) {
        let ok = w[0].0 <= w[1].0 && w[0].1 <= w[1].1 && w[0].2 <= w[1].2 && w[0].3 <= w[1].3;
        assert!(ok, "{w:?}");
        assert!(w[1].0 <= w[1].1 && w[1].2 <= w[1].3, "{w:?}");
    }
}

#[tokio::test]
async fn a_first_sync_shows_on_both_sides_from_start_to_end() {
    let (a, b) = (Device::new(1), Device::new(2));
    for i in 0..60 {
        a.write(&format!("f{i}.bin"), &noise(i, 3000));
    }
    a.write("big.bin", &noise(99, 5 * MB));
    a.run(&[]).await;
    assert_eq!(Standing::Unknown, a.standing(&b));
    let mut link = b.link(&a);
    let (ar, br) = (a.runs(), b.runs());
    let (store, id) = (a.store.clone(), b.key.id());
    let seen = watch(&mut link, br);
    let count = std::mem::replace(&mut link.seen, Box::new(|| {}));
    link.seen = Box::new(move || {
        count();
        assert_eq!(Standing::Fetching, ar.standing(&store, "p", id));
    });
    let r = b.run(&[&link]).await.remove(0).unwrap();
    assert_eq!(61, r.received);
    let seen = seen.lock().unwrap().clone();
    never_falls(&seen);
    assert!(seen.iter().all(|s| s.1 == 61 && s.3 == 60 * 3000 + 5 * MB as u64));
    assert!(seen.last().unwrap().0 >= 59 || seen.last().unwrap().2 > MB as u64);
    assert_eq!(None, b.runs().progress("p"), "it ended");
    assert_eq!(
        Standing::Has,
        a.standing(&b),
        "known at once, before b's own news"
    );

    // What came here is known to be there too, once this device looks.
    a.run(&[&a.link(&b)]).await;
    b.run(&[&b.link(&a)]).await;
    assert_eq!(Standing::Has, b.standing(&a));
    // From now on nothing is said: there is nothing to do.
    let before = (a.changes(), b.changes());
    for _ in 0..3 {
        a.run(&[&a.link(&b)]).await;
        b.run(&[&b.link(&a)]).await;
    }
    assert_eq!(before, (a.changes(), b.changes()));
}

#[tokio::test]
async fn a_stop_ends_the_run_at_once_and_the_next_one_gets_the_rest() {
    let (a, b) = (Device::new(1), Device::new(2));
    for i in 0..30 {
        a.write(&format!("f{i}.bin"), &noise(i, 3000));
    }
    a.write("z-big.bin", &noise(99, 40 * MB));
    a.run(&[]).await;
    let mut link = b.link(&a);
    let (runs, asked) = (b.runs(), Arc::new(AtomicUsize::new(0)));
    let n = asked.clone();
    link.pause = Duration::from_millis(20);
    link.seen = Box::new(move || {
        if n.fetch_add(1, SeqCst) == 10 {
            runs.stop("p");
            assert_eq!(None, runs.progress("p"), "not syncing from here on");
        }
    });
    let r = b.run(&[&link]).await.remove(0).unwrap();
    assert!(r.stopped && r.deferred > 0, "{r:?}");
    let at_stop = asked.load(SeqCst);
    assert!(at_stop < 40, "nothing more is asked for after a stop: {at_stop}");
    assert_eq!(
        r.received,
        b.files(),
        "whole files only, and nothing half done beside them"
    );
    assert_ne!(Standing::Has, a.standing(&b));

    let link = b.link(&a);
    let after = b.run(&[&link]).await.remove(0).unwrap();
    assert_eq!((31, 31), (r.received + after.received, b.files()));
    assert_eq!(Standing::Has, a.standing(&b));
}

#[tokio::test]
async fn a_stop_while_a_list_is_read_changes_nothing() {
    let (a, b) = (Device::new(1), Device::new(2));
    a.write("a.txt", b"one");
    a.run(&[]).await;
    let run = Arc::new(b.runs().begin("p", true));
    b.runs().stop("p");
    let sync = b.sync().in_run(run);
    sync.scan().await.unwrap();
    assert!(matches!(
        sync.pull(&b.link(&a)).await,
        Err(EngineError::Cancelled)
    ));
    assert_eq!(0, b.files());
}

#[tokio::test]
async fn parts_of_a_big_folder_count_on() {
    let (a, mut b) = (Device::new(1), Device::new(2));
    for i in 0..50 {
        a.write(&format!("f{i:02}.bin"), &noise(i, 2000));
    }
    a.run(&[]).await;
    b.pull_limit = Some((1, 1 << 40));
    let mut all = Vec::new();
    for _ in 0..4 {
        let mut link = b.link(&a);
        link.page = 15;
        let seen = watch(&mut link, b.runs());
        let r = b.run(&[&link]).await.remove(0).unwrap();
        all.extend(seen.lock().unwrap().iter().copied());
        if !r.truncated {
            break;
        }
        assert!(b.runs().progress("p").is_some(), "syncing until the next part");
    }
    never_falls(&all);
    assert_eq!(None, b.runs().progress("p"));
    assert_eq!(Standing::Has, a.standing(&b));
}

#[tokio::test]
async fn what_one_device_did_not_finish_another_one_brings() {
    let (a, b, c) = (Device::new(1), Device::new(2), Device::new(3));
    for i in 0..20 {
        a.write(&format!("f{i:02}.bin"), &noise(i, 2000));
    }
    a.run(&[]).await;
    b.run(&[&b.link(&a)]).await;
    a.run(&[&a.link(&b)]).await;
    let (mut from_a, mut from_b) = (c.link(&a), c.link(&b));
    // A leaves after 5 files.
    from_a.chunks_left = AtomicUsize::new(5);
    let first = watch(&mut from_a, c.runs());
    let second = watch(&mut from_b, c.runs());
    c.run(&[&from_a, &from_b]).await;
    let mut seen = first.lock().unwrap().clone();
    seen.extend(second.lock().unwrap().iter());
    never_falls(&seen);
    assert!(seen.iter().all(|s| s.1 == 20), "each file counts once: {seen:?}");
    assert_eq!(20, c.files());
    assert_eq!(Standing::Has, b.standing(&c), "one is done");
    assert_eq!(
        Standing::Fetching,
        a.standing(&c),
        "a asked for more a moment ago"
    );
    a.runs().gone(c.key.id());
    assert_eq!(Standing::Behind, a.standing(&c), "it left with only some of it");
}

#[tokio::test]
async fn sending_ends_when_the_other_one_goes_quiet() {
    let (a, b) = (Device::new(1), Device::new(2));
    a.write("a.bin", &noise(1, 2000));
    a.write("b.bin", &noise(2, 2000));
    a.run(&[]).await;
    a.runs().set_quiet(Duration::from_secs(3));
    let link = b.link(&a);
    link.chunks_left.store(1, SeqCst);
    b.run(&[&link]).await;
    assert_eq!(Standing::Fetching, a.standing(&b));
    let before = a.changes();
    for _ in 0..200 {
        if a.standing(&b) != Standing::Fetching {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(Standing::Behind, a.standing(&b));
    assert_eq!(before + 1, a.changes(), "and the app is told");
}

#[tokio::test]
async fn an_older_version_is_known_to_have_everything_once_it_was_read() {
    let (a, b) = (Device::new(1), Device::new(2));
    for i in 0..5 {
        a.write(&format!("f{i}.bin"), &noise(i, 2000));
    }
    a.run(&[]).await;
    let mut link = b.link(&a);
    link.old = true;
    b.run(&[&link]).await;
    assert_eq!(Standing::Fetching, a.standing(&b));
    // Its news come next, as after every change of its index.
    a.run(&[&a.link(&b)]).await;
    assert_eq!(Standing::Has, a.standing(&b));
    a.write("new.bin", b"new");
    a.run(&[]).await;
    assert_eq!(Standing::Behind, a.standing(&b));
}

#[tokio::test]
async fn what_the_others_have_outlives_a_restart_and_goes_with_the_folder() {
    let (mut a, b) = (Device::new(1), Device::new(2));
    a.write("a.txt", b"one");
    a.run(&[]).await;
    b.run(&[&b.link(&a)]).await;
    a.service = service(&a.store, &a.fs, &a.changes);
    assert_eq!(Standing::Has, a.standing(&b));
    a.write("b.txt", b"two");
    a.run(&[]).await;
    assert_eq!(Standing::Behind, a.standing(&b));
    a.store.lock().delete_pair("p").unwrap();
    assert_eq!(Standing::Unknown, a.standing(&b));
}

#[tokio::test]
async fn a_look_at_the_folder_or_a_first_word_from_a_device_is_no_reason_to_call_it_behind() {
    let (a, b) = (Device::new(1), Device::new(2));
    a.write("a.txt", b"one");
    a.run(&[]).await;
    b.run(&[&b.link(&a)]).await;
    assert_eq!(Standing::Has, a.standing(&b));
    // Its person opens the preview: the whole list is read again.
    let sync = b.sync();
    sync.scan().await.unwrap();
    sync.preview(&[&b.link(&a) as &dyn PeerLink]).await.unwrap();
    assert_eq!(Standing::Has, a.standing(&b));

    // From an earlier version on nothing is noted down about b. It has one file of two in common.
    a.store
        .lock()
        .forget_progress_of("p", &b.key.id().to_string())
        .unwrap();
    a.write("0.txt", b"nobody has this yet");
    a.run(&[]).await;
    b.write("b.txt", b"two");
    b.run(&[]).await;
    a.store
        .lock()
        .forget_progress_of("p", &b.key.id().to_string())
        .unwrap();
    let c = Device::new(3);
    c.write("x.txt", b"three");
    c.run(&[]).await;
    a.run(&[&a.link(&c)]).await;
    assert_eq!(Standing::Unknown, a.standing(&b));
}

#[tokio::test]
async fn a_device_that_goes_back_in_the_list_does_not_have_what_it_passed_over() {
    let (a, b) = (Device::new(1), Device::new(2));
    let ask = async |since| {
        let link = b.link(&a);
        link.changes_since(SHARE, since, 100).await.unwrap().next_since
    };
    a.write("a.txt", b"one");
    a.run(&[]).await;
    let first = ask(0).await;
    a.write("b.txt", b"two");
    a.write("c.txt", b"three");
    a.run(&[]).await;
    let end = ask(first).await;
    ask(end).await;
    assert_eq!(Standing::Has, a.standing(&b));
    ask(first).await;
    assert_eq!(Standing::Behind, a.standing(&b));
}

/// The deletions of a rename come last. Stopped before them, the next run must not take them for
/// deletions of their own and ask about them.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_in_the_middle_of_a_rename_is_followed_by_no_question() {
    let (a, mut b) = (Device::new(1), Device::new(2));
    b.pair.mass_delete_guard = true;
    b.store.lock().update_pair(&b.pair).unwrap();
    std::fs::create_dir(a.root.join("old")).unwrap();
    for i in 0..100 {
        a.write(&format!("old/f{i}.txt"), format!("text of {i}").as_bytes());
    }
    a.run(&[]).await;
    b.run(&[&b.link(&a)]).await;
    std::fs::rename(a.root.join("old"), a.root.join("new")).unwrap();
    a.run(&[]).await;

    let (runs, new) = (b.runs(), b.root.join("new"));
    let count = |dir: &std::path::Path| std::fs::read_dir(dir).map_or(0, |d| d.count());
    let stopper = std::thread::spawn(move || {
        while count(&new) < 40 {
            std::thread::sleep(Duration::from_millis(1));
        }
        runs.stop("p");
    });
    let r = b.run(&[&b.link(&a)]).await.remove(0).unwrap();
    stopper.join().unwrap();
    assert!(r.stopped, "{r:?}");
    assert!(count(&b.root.join("new")) < 100);
    let r = b.run(&[&b.link(&a)]).await.remove(0).unwrap();
    assert_eq!((None, 0), (r.stop, r.kept), "nothing to ask");
    assert_eq!(100, count(&b.root.join("new")));
    assert!(!b.root.join("old").exists());
}
