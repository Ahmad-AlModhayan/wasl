//! What two devices do when several things come together: a folder that goes away in the middle of a
//! sync, a conflict while deletions wait for the person, a choice next to the guard's count, and what
//! a transfer that was cut off left behind.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

use wasl_chunk::Hash;
use wasl_core::conditions::DeviceState;
use wasl_core::{BlockSide, PlanSummary, Route};
use wasl_engine::{
    ConflictChoice, DeviceService, DeviceSync, Engine, EngineConfig, EngineError, Environment, PullReport,
    Remote, Standing, SystemClock, settle_stop,
};
use wasl_fs::{LocalFs, StdFs};
use wasl_net::{DeviceId, DeviceKey, IndexPage, LocalLink, PeerLink, PeerResult, PeerService, ShareId};
use wasl_store::{Answer, ConflictRecord, Pair, SharedStore, Store};

const SHARE: ShareId = ShareId([7; 16]);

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

struct Dev {
    key: DeviceKey,
    root: PathBuf,
    /// Where the folder is while its drive is unplugged.
    away: PathBuf,
    store: SharedStore,
    fs: Arc<dyn LocalFs>,
    pair: Pair,
    service: Arc<DeviceService>,
    engine: Engine,
    _dir: tempfile::TempDir,
}

/// What [`Dev::run_over`] ended with.
struct Ran {
    pulled: Result<PullReport, EngineError>,
    stop: Option<PlanSummary>,
}

impl Dev {
    fn new(n: u8, guard: bool) -> Dev {
        let dir = tempfile::tempdir().unwrap();
        let (root, bin) = (dir.path().join("folder"), dir.path().join("bin"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        let store = SharedStore::new(Store::open_in_memory().unwrap());
        let mut pair = Pair::new("p", "Shared", root.to_str().unwrap());
        pair.route = Route::Devices;
        pair.mass_delete_guard = guard;
        store.lock().create_pair(&pair).unwrap();
        store.lock().set_share_id("p", &SHARE.to_hex()).unwrap();
        for seed in 1..=4u8 {
            let id = DeviceKey::from_seed(&[seed; 32]).id().to_string();
            store.lock().set_device_known(&id, true).unwrap();
        }
        let fs: Arc<dyn LocalFs> = Arc::new(StdFs::new(&root, &bin));
        let open = fs.clone();
        let service = DeviceService::new(store.clone(), move |_| Ok(open.clone()), |_, _, _| {});
        let engine = Engine::new(
            store.clone(),
            Arc::new(Folder(root.clone(), bin)),
            Arc::new(SystemClock),
            EngineConfig::default(),
            None,
        );
        Dev {
            key: DeviceKey::from_seed(&[n; 32]),
            away: dir.path().join("away"),
            root,
            store,
            fs,
            pair,
            service: Arc::new(service),
            engine,
            _dir: dir,
        }
    }

    fn write(&self, rel: &str, bytes: &[u8]) {
        let p = self.root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, bytes).unwrap();
    }

    /// Writes with a fixed time, so which edit wins is known.
    fn write_at(&self, rel: &str, text: &str, secs: i64) {
        self.write(rel, text.as_bytes());
        let t = filetime::FileTime::from_unix_time(1_800_000_000 + secs, 0);
        filetime::set_file_mtime(self.root.join(rel), t).unwrap();
    }

    fn remove(&self, names: std::ops::Range<usize>) {
        for i in names {
            std::fs::remove_file(self.root.join(name(i))).unwrap();
        }
    }

    fn there(&self, names: std::ops::Range<usize>) -> usize {
        names.filter(|i| self.root.join(name(*i)).exists()).count()
    }

    /// Every file of the folder with what is in it, Wasl's own working files included.
    fn files(&self) -> BTreeMap<String, Vec<u8>> {
        fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
            for e in std::fs::read_dir(dir).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    walk(root, &p, out);
                } else {
                    let rel = p.strip_prefix(root).unwrap().to_str().unwrap();
                    out.insert(rel.replace('\\', "/"), std::fs::read(&p).unwrap());
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(&self.root, &self.root, &mut out);
        out
    }

    fn link(&self, to: &Dev) -> Hooked {
        let service = to.service.clone() as Arc<dyn PeerService>;
        Hooked {
            inner: LocalLink::new(self.key.id(), to.key.id(), service),
            on: Box::new(|_| {}),
        }
    }

    /// One run with the device behind `link`, as the service does it.
    async fn run_over(&self, link: &Hooked) -> Result<Ran, EngineError> {
        let run = Arc::new(self.service.runs().begin("p", true));
        let sync = DeviceSync::new(
            self.store.clone(),
            self.fs.clone(),
            self.pair.clone(),
            SHARE,
            self.key.id(),
            Arc::new(SystemClock),
        )
        .with_other_device(Some("Phone".into()))
        .in_run(run);
        sync.scan().await?;
        let pulled = sync.pull(link).await;
        let (here, _, keys) = sync.stop_here()?;
        let s = self.store.lock();
        s.drop_device_stops("p", |_| !self.pair.mass_delete_guard)
            .unwrap();
        s.hold_here("p", here, &keys).unwrap();
        let stop = settle_stop(&s, &self.pair, &PlanSummary::default(), 1).unwrap();
        Ok(Ran { pulled, stop })
    }

    async fn run(&self, with: &Dev) -> Option<PlanSummary> {
        let ran = self.run_over(&self.link(with)).await.unwrap();
        ran.pulled.unwrap();
        ran.stop
    }

    /// How many files the person is asked about, if there is an open question.
    fn asked(&self) -> Option<u32> {
        let s = self.store.lock();
        let status = s.get_pair("p").unwrap().unwrap().status;
        let open = s.blocked_plan("p").unwrap().map(|(_, plan, _)| {
            let plan: PlanSummary = serde_json::from_str(&plan).unwrap();
            plan.blocked_count
        });
        assert_eq!(open.is_some(), status.pending_approval);
        open
    }

    fn answer(&self, yes: bool) {
        let s = self.store.lock();
        if yes {
            s.approve_shown("p", None).unwrap();
        } else {
            s.answer_device_holds("p", Answer::Restore).unwrap();
        }
    }

    fn conflicts(&self) -> Vec<ConflictRecord> {
        self.store.lock().open_conflicts(Some("p")).unwrap()
    }

    fn standing(&self, of: &Dev) -> Standing {
        self.service.runs().standing(&self.store, "p", of.key.id())
    }

    /// The folder comes back as it went.
    fn plug_in(&self) {
        assert!(!self.root.exists(), "a folder that is gone isn't made again");
        std::fs::rename(&self.away, &self.root).unwrap();
    }
}

type Hook = Box<dyn Fn(&str) + Send + Sync>;

/// A connection that says what it is asked for, before it answers.
struct Hooked {
    inner: LocalLink,
    on: Hook,
}

#[async_trait::async_trait]
impl PeerLink for Hooked {
    fn peer(&self) -> DeviceId {
        self.inner.peer()
    }
    async fn shared(&self) -> PeerResult<Vec<ShareId>> {
        self.inner.shared().await
    }
    async fn changes_since(&self, pair: ShareId, since: u64, limit: usize) -> PeerResult<IndexPage> {
        (self.on)("changes");
        self.inner.changes_since(pair, since, limit).await
    }
    async fn chunk_list(&self, pair: ShareId, key: &str, blake3: Hash) -> PeerResult<wasl_chunk::ChunkList> {
        self.inner.chunk_list(pair, key, blake3).await
    }
    async fn chunk(&self, pair: ShareId, hash: Hash) -> PeerResult<Vec<u8>> {
        (self.on)("chunk");
        self.inner.chunk(pair, hash).await
    }
    async fn notify(&self, pair: ShareId, seq: u64) -> PeerResult<()> {
        self.inner.notify(pair, seq).await
    }
    async fn pair(&self, r: wasl_net::PairRound) -> PeerResult<wasl_net::PairReply> {
        self.inner.pair(r).await
    }
    async fn group_ops(&self, h: Vec<wasl_net::OpId>) -> PeerResult<Vec<wasl_net::GroupOp>> {
        self.inner.group_ops(h).await
    }
    async fn group_changed(&self) -> PeerResult<()> {
        self.inner.group_changed().await
    }
    async fn offers(&self) -> PeerResult<Vec<wasl_net::Offer>> {
        self.inner.offers().await
    }
    async fn addresses(&self, ours: Vec<std::net::SocketAddr>) -> PeerResult<Vec<std::net::SocketAddr>> {
        self.inner.addresses(ours).await
    }
    async fn about(&self) -> PeerResult<wasl_net::peer::About> {
        self.inner.about().await
    }
}

fn name(i: usize) -> String {
    format!("d{}/f{i}.txt", i % 4)
}

fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut x = (seed + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut out = Vec::with_capacity(len + 8);
    while out.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.extend(x.to_le_bytes());
    }
    out.truncate(len);
    out
}

/// Two devices that both have the files `0..n` and `f.txt`.
async fn pair_of(n: usize, a_guard: bool, b_guard: bool) -> (Dev, Dev) {
    let (a, b) = (Dev::new(1, a_guard), Dev::new(2, b_guard));
    for i in 0..n {
        a.write(&name(i), format!("text of {i}").as_bytes());
    }
    a.write_at("f.txt", "base", 0);
    a.run(&b).await;
    b.run(&a).await;
    a.run(&b).await;
    assert_eq!(a.files(), b.files());
    (a, b)
}

/// Unplugs `d`'s folder at the `nth` time the link is asked for `what`. Returns how often it was.
fn unplug_at(link: &mut Hooked, d: &Dev, what: &'static str, nth: usize) -> Arc<AtomicUsize> {
    let n = Arc::new(AtomicUsize::new(0));
    let (count, root, away) = (n.clone(), d.root.clone(), d.away.clone());
    link.on = Box::new(move |w| {
        if w == what && count.fetch_add(1, SeqCst) == nth {
            std::fs::rename(&root, &away).unwrap();
        }
    });
    n
}

async fn finds_no_folder(a: &Dev, b: &Dev) -> bool {
    matches!(a.run_over(&a.link(b)).await, Err(EngineError::FolderMissing(_)))
}

/// The drive is pulled out while files come: nothing is deleted anywhere, the folder isn't made again
/// with a few files in it, and all goes on once it is back.
#[tokio::test]
async fn a_folder_that_goes_while_files_come_loses_nothing() {
    let (a, b) = pair_of(40, true, true).await;
    for i in 0..5 {
        b.write(&format!("new/{i}.bin"), &noise(i, 300_000));
    }
    b.write_at("f.txt", "newer on b", 60);
    b.remove(0..2);
    b.run(&a).await;
    let all = b.files();
    let mut link = a.link(&b);
    let asked = unplug_at(&mut link, &a, "chunk", 2);
    let ran = a.run_over(&link).await.unwrap();
    assert!(asked.load(SeqCst) > 2, "the folder went while files came");
    assert!(ran.stop.is_none());
    assert!(!a.root.exists(), "it isn't made again");
    // Syncs while it is away say so, and the other device hears of no deletion.
    for _ in 0..2 {
        assert!(finds_no_folder(&a, &b).await);
        assert!(b.run(&a).await.is_none());
    }
    assert_eq!((all.clone(), None), (b.files(), a.asked()));

    a.plug_in();
    assert!(a.run(&b).await.is_none());
    assert!(b.run(&a).await.is_none());
    assert_eq!(all, b.files());
    assert_eq!(all, a.files(), "and nothing of the cut-off transfer is left");
}

/// The same with a question open, about files deleted here: it is neither answered nor dropped, and it
/// grows by nothing.
#[tokio::test]
async fn a_folder_that_goes_keeps_the_question_about_what_was_deleted_here() {
    for yes in [true, false] {
        let (a, b) = pair_of(60, true, true).await;
        a.remove(0..30);
        a.run(&b).await;
        assert_eq!(Some(30), a.asked());
        b.write("new.bin", &noise(1, 300_000));
        b.run(&a).await;
        let mut link = a.link(&b);
        unplug_at(&mut link, &a, "chunk", 0);
        a.run_over(&link).await.unwrap();
        assert!(!a.root.exists());
        assert_eq!(Some(30), a.asked());
        for _ in 0..2 {
            assert!(finds_no_folder(&a, &b).await);
            assert!(b.run(&a).await.is_none());
            assert_eq!((60, Some(30)), (b.there(0..60), a.asked()));
        }
        // Answered while the folder is away: carried out once it is back, and about those 30 only.
        a.answer(yes);
        assert!(finds_no_folder(&a, &b).await);
        assert!(b.run(&a).await.is_none());
        assert_eq!(60, b.there(0..60));

        a.plug_in();
        a.run(&b).await;
        b.run(&a).await;
        a.run(&b).await;
        let left = if yes { 30 } else { 60 };
        assert_eq!((left, left), (a.there(0..60), b.there(0..60)), "{yes}");
        assert_eq!((None, None), (a.asked(), b.asked()));
        assert_eq!(a.files(), b.files());
    }
}

/// And with one about files deleted on the other device. A yes that is being carried out when the
/// folder goes is carried out afterwards, without another question.
#[tokio::test]
async fn a_folder_that_goes_keeps_the_question_about_what_was_deleted_there() {
    let (a, b) = pair_of(60, true, false).await;
    b.remove(0..30);
    b.run(&a).await;
    a.run(&b).await;
    assert_eq!(Some(30), a.asked());
    let mut link = a.link(&b);
    unplug_at(&mut link, &a, "changes", 0);
    let ran = a.run_over(&link).await.unwrap();
    assert!(matches!(ran.pulled, Err(EngineError::FolderMissing(_))));
    assert_eq!(Some(30), a.asked());
    assert!(finds_no_folder(&a, &b).await);
    a.plug_in();
    a.run(&b).await;
    assert_eq!((60, Some(30)), (a.there(0..60), a.asked()));

    a.answer(true);
    let mut link = a.link(&b);
    unplug_at(&mut link, &a, "changes", 0);
    let ran = a.run_over(&link).await.unwrap();
    assert!(matches!(ran.pulled, Err(EngineError::FolderMissing(_))));
    assert!(finds_no_folder(&a, &b).await);
    a.plug_in();
    assert_eq!(60, a.there(0..60), "nothing went while it was away");
    a.run(&b).await;
    a.run(&b).await;
    b.run(&a).await;
    assert_eq!((30, None), (a.there(0..60), a.asked()));
    assert_eq!(a.files(), b.files(), "and none of them came back");
}

/// A folder that goes with a conflict open: the choice is still there afterwards.
#[tokio::test]
async fn a_folder_that_goes_keeps_a_conflict_open() {
    let (a, b) = pair_of(5, true, true).await;
    a.write_at("f.txt", "from a", 100);
    b.write_at("f.txt", "from b", 160);
    b.run(&a).await;
    // A's version is put aside, and the folder goes while B's comes.
    let mut link = a.link(&b);
    unplug_at(&mut link, &a, "chunk", 0);
    a.run_over(&link).await.unwrap();
    assert_eq!(1, a.conflicts().len());
    assert!(finds_no_folder(&a, &b).await);
    assert_eq!(1, a.conflicts().len());
    a.plug_in();
    a.run(&b).await;
    b.run(&a).await;
    assert_eq!((1, 0), (a.conflicts().len(), b.conflicts().len()));
    let copy = a.conflicts()[0].local_copy_rel.clone().unwrap();
    let files = a.files();
    assert_eq!(b"from b", &files["f.txt"][..]);
    assert_eq!(b"from a", &files[&copy][..]);
    assert_eq!(files, b.files());
}

/// Deletions wait for the person, made on either side, while a file is changed on both devices: the
/// two questions are asked side by side, and an answer is for its own.
#[tokio::test]
async fn a_conflict_and_held_deletions_wait_side_by_side() {
    for (here, yes) in [(true, true), (true, false), (false, true), (false, false)] {
        let (a, b) = pair_of(60, true, here).await;
        let (on, other) = if here { (&a, &b) } else { (&b, &a) };
        on.remove(0..30);
        on.run(other).await;
        a.write_at("f.txt", "from a", 100);
        b.write_at("f.txt", "from b", 160);
        b.run(&a).await;
        let stop = a.run(&b).await.expect("asked about the deletions");
        let side = if here {
            BlockSide::Devices
        } else {
            BlockSide::Device
        };
        assert_eq!((Some(side), 30), (stop.blocked_side, stop.blocked_count));
        let open = a.conflicts();
        assert_eq!(1, open.len());
        let copy = open[0].local_copy_rel.clone().unwrap();
        // Another look changes neither.
        a.run(&b).await;
        b.run(&a).await;
        a.run(&b).await;
        assert_eq!((Some(30), open), (a.asked(), a.conflicts()));
        for d in [&a, &b] {
            let f = d.files();
            assert_eq!(b"from b", &f["f.txt"][..], "the conflict's files don't wait");
            assert_eq!(b"from a", &f[&copy][..]);
        }

        a.answer(yes);
        for _ in 0..2 {
            a.run(&b).await;
            b.run(&a).await;
        }
        let left = if yes { 30 } else { 60 };
        assert_eq!((left, left), (a.there(0..60), b.there(0..60)), "{here} {yes}");
        assert_eq!((None, 1), (a.asked(), a.conflicts().len()), "{here} {yes}");
        assert_eq!(a.files(), b.files());
    }
}

/// The choice deletes one of the two files. It comes on top of deletions that were just few enough, or
/// joins the ones the person is asked about: it never carries them past the guard.
#[tokio::test]
async fn a_choice_next_to_the_guards_count_deletes_nothing_unasked() {
    for (deleted, before) in [(5, None), (30, Some(30))] {
        for choice in [ConflictChoice::KeepDrive, ConflictChoice::KeepDevice] {
            let (a, b) = pair_of(100, true, true).await;
            a.write_at("f.txt", "from a", 100);
            b.write_at("f.txt", "from b", 160);
            b.run(&a).await;
            a.run(&b).await;
            b.run(&a).await;
            let open = a.conflicts().remove(0);
            let copy = open.local_copy_rel.clone().unwrap();
            a.remove(0..deleted);
            if before.is_some() {
                a.run(&b).await;
            }
            assert_eq!(before, a.asked());
            a.engine.resolve_conflict(&open.id, choice).await.unwrap();
            a.run(&b).await;
            b.run(&a).await;
            a.run(&b).await;
            assert!(a.conflicts().is_empty());
            assert_eq!(None, b.asked());
            let kept = if choice == ConflictChoice::KeepDrive {
                b"from b"
            } else {
                b"from a"
            };
            assert_eq!(kept, &a.files()["f.txt"][..]);
            assert_eq!(kept, &b.files()["f.txt"][..], "the version that was chosen");
            if let Some(n) = a.asked() {
                assert!([deleted, deleted + 1].contains(&(n as usize)), "{n}");
                assert_eq!(100, b.there(0..100), "nothing unasked");
                a.answer(true);
                a.run(&b).await;
                b.run(&a).await;
            } else {
                assert_eq!(None, before, "a choice is no answer to the other question");
            }
            assert_eq!(100 - deleted, b.there(0..100));
            assert!(!b.root.join(&copy).exists() && !a.root.join(&copy).exists());
            assert_eq!(a.files(), b.files());
        }
    }
}

/// Pieces of a transfer that was cut off are cleared away by the scan of the next sync. A folder that
/// was stopped in the middle loses nothing by it: what had come stays, the rest comes.
#[tokio::test]
async fn leftovers_are_cleared_while_a_stopped_run_can_go_on() {
    let (a, b) = pair_of(3, true, true).await;
    for i in 0..6 {
        a.write(&format!("big/{i}.bin"), &noise(i, 400_000));
    }
    a.run(&b).await;
    let mut link = b.link(&a);
    let (runs, n) = (b.service.runs().clone(), AtomicUsize::new(0));
    link.on = Box::new(move |w| {
        if w == "chunk" && n.fetch_add(1, SeqCst) == 12 {
            runs.stop("p");
        }
    });
    let first = b.run_over(&link).await.unwrap().pulled.unwrap();
    assert!(first.stopped && first.received > 0, "{first:?}");
    let had = b.files();
    // What is left when the program is ended in that moment instead.
    let staged = b.fs.staging_path("big/5.bin").unwrap();
    let staged = staged.file_name().unwrap().to_str().unwrap().to_owned();
    let spool = b.root.join("big").join(format!("{staged}.19a-3.wasl-part"));
    std::fs::create_dir_all(&spool).unwrap();
    std::fs::write(spool.join("ab".repeat(32)), b"a piece").unwrap();

    let second = b.run_over(&b.link(&a)).await.unwrap().pulled.unwrap();
    assert!(!spool.exists());
    assert_eq!(6, first.received + second.received, "no file is fetched twice");
    let now = b.files();
    assert!(had.iter().all(|(k, v)| now.get(k) == Some(v)));
    assert_eq!(a.files(), now);
}

/// An open conflict is the person's, not the devices': each has all the other one has.
#[tokio::test]
async fn both_devices_are_up_to_date_with_a_conflict_open() {
    let (a, b) = pair_of(5, true, true).await;
    a.write_at("f.txt", "from a", 100);
    b.write_at("f.txt", "from b", 160);
    b.run(&a).await;
    a.run(&b).await;
    b.run(&a).await;
    a.run(&b).await;
    assert_eq!(1, a.conflicts().len());
    assert_eq!((Standing::Has, Standing::Has), (a.standing(&b), b.standing(&a)));
    assert!(a.service.runs().progress("p").is_none() && b.service.runs().progress("p").is_none());
    let quiet = a.run_over(&a.link(&b)).await.unwrap().pulled.unwrap();
    assert_eq!((0, 0, 0), (quiet.taken, quiet.conflicts, quiet.deferred));
}

/// Both devices have changed `f.txt`, and A holds both versions and the question.
async fn conflict_on(n: usize) -> (Dev, Dev) {
    let (a, b) = pair_of(n, true, true).await;
    a.write_at("f.txt", "from a", 100);
    b.write_at("f.txt", "from b", 160);
    b.run(&a).await;
    a.run(&b).await;
    b.run(&a).await;
    assert_eq!(1, a.conflicts().len());
    (a, b)
}

/// One of the two files of a conflict is deleted with many others, and the person wants them back: the
/// conflict is as open as before.
#[tokio::test]
async fn files_wanted_back_leave_their_conflict_open() {
    for the_copy in [true, false] {
        let (a, b) = conflict_on(60).await;
        let copy = a.conflicts()[0].local_copy_rel.clone().unwrap();
        let file = if the_copy { copy.as_str() } else { "f.txt" };
        std::fs::remove_file(a.root.join(file)).unwrap();
        a.remove(0..30);
        a.run(&b).await;
        assert_eq!((Some(31), 1), (a.asked(), a.conflicts().len()));
        a.answer(false);
        for _ in 0..2 {
            a.run(&b).await;
            b.run(&a).await;
        }
        assert_eq!((60, None), (a.there(0..60), a.asked()));
        assert_eq!(b"from a", &a.files()[&copy][..]);
        assert_eq!(b"from b", &a.files()["f.txt"][..]);
        assert_eq!(1, a.conflicts().len(), "the copy: {the_copy}");
    }
}

/// The person says yes to deletions another device made, and the run ends before it has carried out all
/// of them. A stop takes the rest of the yes back: the question is there again, about what is left, and
/// a few that are left are not few enough to go unasked. Without a stop the yes goes on.
#[tokio::test]
async fn a_yes_that_was_carried_out_in_part_is_a_question_again_after_a_stop() {
    for stop in [true, false] {
        let (a, b) = pair_of(600, true, false).await;
        b.remove(0..40);
        for i in 0..3 {
            b.write(&format!("new/{i}.bin"), &noise(i, 300_000));
        }
        b.run(&a).await;
        a.run(&b).await;
        assert_eq!(Some(40), a.asked());
        b.write("last.bin", &noise(9, 300_000));
        b.run(&a).await;
        a.answer(true);
        // Files come before others go: the folder is unplugged, or the run stopped, in between.
        let mut link = a.link(&b);
        if stop {
            let runs = a.service.runs().clone();
            link.on = Box::new(move |w| {
                if w == "chunk" {
                    runs.stop("p");
                }
            });
        } else {
            unplug_at(&mut link, &a, "chunk", 0);
        }
        a.run_over(&link).await.unwrap();
        if stop {
            // As the service does it when a run was stopped.
            {
                let s = a.store.lock();
                assert!(s.take_answers_back("p").unwrap());
                settle_stop(&s, &a.pair, &PlanSummary::default(), 1).unwrap();
            }
            assert_eq!((600, Some(40)), (a.there(0..600), a.asked()));
            // Most of them go by hand meanwhile: the few that are left still wait.
            a.remove(0..33);
            a.run(&b).await;
            assert_eq!((7, Some(7)), (a.there(0..40), a.asked()));
            a.answer(true);
        } else {
            assert!(finds_no_folder(&a, &b).await);
            a.plug_in();
        }
        a.run(&b).await;
        assert_eq!((560, None), (a.there(0..600), a.asked()), "stop: {stop}");
        b.run(&a).await;
        assert_eq!(a.files(), b.files());
    }
}

/// Wasl puts this device's version aside, and the other one is still to come: that is no file the person
/// deleted, and it doesn't wait with those.
#[tokio::test]
async fn a_version_wasl_put_aside_is_not_among_the_deletions_asked_about() {
    let (a, b) = pair_of(60, true, true).await;
    a.remove(0..30);
    a.run(&b).await;
    assert_eq!(Some(30), a.asked());
    a.write_at("f.txt", "from a", 100);
    b.write_at("f.txt", "from b", 160);
    b.run(&a).await;
    let mut link = a.link(&b);
    let runs = a.service.runs().clone();
    link.on = Box::new(move |w| {
        if w == "chunk" {
            runs.stop("p");
        }
    });
    a.run_over(&link).await.unwrap();
    assert!(
        !a.root.join("f.txt").exists(),
        "put aside, and the other one didn't come"
    );
    a.run(&b).await;
    assert_eq!((Some(30), 1), (a.asked(), a.conflicts().len()));
    assert_eq!(b"from b", &a.files()["f.txt"][..], "it waits for no answer");
}

/// "Keep the other one" while a question is open: the copy that goes is the person's choice already, and
/// "bring them back" is about the others.
#[tokio::test]
async fn a_copy_that_was_chosen_away_is_not_among_the_deletions_asked_about() {
    for choice in [ConflictChoice::KeepDrive, ConflictChoice::KeepDevice] {
        let (a, b) = conflict_on(100).await;
        let open = a.conflicts().remove(0);
        let copy = open.local_copy_rel.clone().unwrap();
        a.remove(0..30);
        a.run(&b).await;
        a.engine.resolve_conflict(&open.id, choice).await.unwrap();
        a.run(&b).await;
        assert_eq!(Some(30), a.asked(), "{choice:?}");
        b.run(&a).await;
        assert!(!b.root.join(&copy).exists(), "the choice waits for no answer");
        a.answer(false);
        a.run(&b).await;
        b.run(&a).await;
        assert!(!a.root.join(&copy).exists() && a.conflicts().is_empty());
        assert_eq!(100, a.there(0..100));
        assert_eq!(a.files(), b.files());
        // Undone in time, it is a file like any other: with 30 more it is asked about.
        let (a, b) = conflict_on(100).await;
        let open = a.conflicts().remove(0);
        let copy = open.local_copy_rel.clone().unwrap();
        let undo = a.engine.resolve_conflict(&open.id, choice).await.unwrap();
        a.engine.undo_conflict(&undo).await.unwrap();
        a.run(&b).await;
        std::fs::remove_file(a.root.join(&copy)).unwrap();
        a.remove(0..30);
        a.run(&b).await;
        assert_eq!(Some(31), a.asked(), "{choice:?}");
    }
}

/// The same file is changed on both devices once more before the first conflict is settled, and the run
/// ends before the other version came: both conflicts stay.
#[tokio::test]
async fn a_second_conflict_on_a_file_leaves_the_first_one_open() {
    let (a, b) = conflict_on(5).await;
    a.write_at("f.txt", "again from a", 200);
    b.write_at("f.txt", "again from b", 260);
    b.run(&a).await;
    let mut link = a.link(&b);
    let runs = a.service.runs().clone();
    link.on = Box::new(move |w| {
        if w == "chunk" {
            runs.stop("p");
        }
    });
    a.run_over(&link).await.unwrap();
    assert_eq!(2, a.conflicts().len());
    for _ in 0..2 {
        a.run(&b).await;
        b.run(&a).await;
    }
    assert_eq!(2, a.conflicts().len());
    let texts: Vec<_> = a
        .files()
        .into_values()
        .filter(|t| t.starts_with(b"from") || t.starts_with(b"again"))
        .collect();
    assert_eq!(3, texts.len(), "every version is there");
    assert_eq!(a.files(), b.files());
}

/// An answer waits while the other device is away. A stop or a pause takes it back, though no run is on.
#[tokio::test]
async fn a_stop_with_no_run_on_takes_an_answer_back_too() {
    let (a, b) = pair_of(60, true, false).await;
    b.remove(0..30);
    b.run(&a).await;
    a.run(&b).await;
    a.answer(true);
    {
        let s = a.store.lock();
        settle_stop(&s, &a.pair, &PlanSummary::default(), 1).unwrap();
    }
    assert_eq!(None, a.asked(), "answered");
    a.engine.cancel("p");
    assert_eq!(Some(30), a.asked());
    a.run(&b).await;
    assert_eq!((60, Some(30)), (a.there(0..60), a.asked()));
}

/// The rest of a yes waits for a file that a program has open. What went by it and came back since is not
/// among it any more: deleted once more, it is asked about like anything else.
#[cfg(windows)]
#[tokio::test]
async fn a_yes_that_waits_for_the_last_file_is_not_one_about_files_that_came_back() {
    use std::os::windows::fs::OpenOptionsExt;
    let (a, b) = pair_of(60, true, false).await;
    b.remove(0..40);
    b.run(&a).await;
    a.run(&b).await;
    a.answer(true);
    let mut open = std::fs::OpenOptions::new();
    let open = open.read(true).share_mode(1).open(a.root.join(name(0))).unwrap();
    a.run(&b).await;
    assert_eq!((21, None), (a.there(0..60), a.asked()));
    for i in 1..40 {
        b.write(&name(i), format!("text of {i}").as_bytes());
    }
    b.run(&a).await;
    a.run(&b).await;
    assert_eq!(60, a.there(0..60));
    b.remove(1..40);
    b.run(&a).await;
    a.run(&b).await;
    assert_eq!(60, a.there(0..60), "nobody was asked about these");
    assert!(a.asked().is_some_and(|n| n >= 39), "{:?}", a.asked());
    drop(open);
    a.run(&b).await;
    assert_eq!((60, Some(40)), (a.there(0..60), a.asked()));
}

/// The person wants a file of a conflict back, and the other device deleted it meanwhile: it doesn't come,
/// and there is nothing left to choose between.
#[tokio::test]
async fn a_conflict_ends_when_a_file_that_is_wanted_back_was_deleted_there_too() {
    let (a, b) = conflict_on(60).await;
    let copy = a.conflicts()[0].local_copy_rel.clone().unwrap();
    std::fs::remove_file(a.root.join(&copy)).unwrap();
    a.remove(0..30);
    a.run(&b).await;
    assert_eq!(Some(31), a.asked());
    std::fs::remove_file(b.root.join(&copy)).unwrap();
    b.run(&a).await;
    a.answer(false);
    for _ in 0..3 {
        a.run(&b).await;
        b.run(&a).await;
    }
    assert_eq!((60, None), (a.there(0..60), a.asked()));
    assert!(!a.root.join(&copy).exists());
    assert!(a.conflicts().is_empty(), "one version is left");
}

/// A choice that was undone before any sync: the copy is a file like any other again.
#[tokio::test]
async fn a_choice_undone_before_a_sync_excuses_no_deletion() {
    for choice in [ConflictChoice::KeepDrive, ConflictChoice::KeepDevice] {
        let (a, b) = conflict_on(100).await;
        let open = a.conflicts().remove(0);
        let undo = a.engine.resolve_conflict(&open.id, choice).await.unwrap();
        a.engine.undo_conflict(&undo).await.unwrap();
        std::fs::remove_file(a.root.join(open.local_copy_rel.unwrap())).unwrap();
        a.remove(0..30);
        a.run(&b).await;
        assert_eq!(Some(31), a.asked(), "{choice:?}");
    }
}

/// The person stops the folder while a scan goes by their yes, before anything of it is saved: the yes is
/// taken back all the same, whether its run still goes on or was dropped. Nothing is told to the others.
#[tokio::test]
async fn a_yes_taken_back_while_a_scan_goes_by_it_does_not_count() {
    for run_goes_on in [true, false] {
        let (a, b) = pair_of(60, true, true).await;
        a.remove(0..30);
        a.run(&b).await;
        assert_eq!(Some(30), a.asked());
        a.answer(true);
        let (runs, store) = (a.service.runs().clone(), a.store.clone());
        let stop = move || {
            if run_goes_on {
                runs.stop("p");
            } else {
                assert!(store.lock().take_answers_back("p").unwrap());
            }
        };
        let sync = DeviceSync::new(
            a.store.clone(),
            a.fs.clone(),
            a.pair.clone(),
            SHARE,
            a.key.id(),
            Arc::new(SystemClock),
        )
        .in_run(Arc::new(a.service.runs().begin("p", true)))
        .before_scan_saved(Arc::new(stop));
        let scanned = sync.scan().await;
        // As the service does it when a run was stopped.
        {
            let s = a.store.lock();
            s.take_answers_back("p").unwrap();
            settle_stop(&s, &a.pair, &PlanSummary::default(), 1).unwrap();
        }
        assert_eq!(Some(30), a.asked(), "the run goes on: {run_goes_on}");
        assert!(matches!(scanned, Err(EngineError::Cancelled)), "{scanned:?}");
        for _ in 0..2 {
            a.run(&b).await;
            b.run(&a).await;
            assert_eq!((60, Some(30)), (b.there(0..60), a.asked()));
        }
        a.answer(true);
        a.run(&b).await;
        b.run(&a).await;
        assert_eq!((30, None), (b.there(0..60), a.asked()));
    }
}
