//! The mass-delete guard between devices: a sync that would delete many files, or empty a folder,
//! asks once, wherever the files went missing.

mod common;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use wasl_chunk::{ChunkList, Hash};
use wasl_core::{Action, BlockKind, BlockSide, PlanSummary, Route};
use wasl_engine::fault::FaultPlan;
use wasl_engine::{Clock, DeviceService, DeviceSync, PullReport, settle_stop};
use wasl_fs::{LocalFs, StdFs};
use wasl_net::{DeviceId, DeviceKey, IndexPage, LocalLink, PeerLink, PeerResult, PeerService, ShareId};
use wasl_store::{Answer, Pair, SharedStore, Store};

const SHARE: ShareId = ShareId([7; 16]);

struct TestClock(AtomicI64);

impl Clock for TestClock {
    fn now_ms(&self) -> i64 {
        self.0.fetch_add(1000, Ordering::SeqCst)
    }
    fn stamp(&self) -> String {
        "20260101-000000".into()
    }
}

/// The conditions of a device's folder: nothing of it is given while they don't hold.
#[derive(Default)]
struct Kept(AtomicBool);

impl wasl_engine::Holding for Kept {
    fn holds(&self, _: &Pair, _: DeviceId) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// Why a device gives nothing of its folder for now.
#[derive(Clone, Copy, Debug)]
enum Hold {
    Conditions,
    Preview,
}

struct Dev {
    key: DeviceKey,
    root: PathBuf,
    store: SharedStore,
    fs: Arc<dyn LocalFs>,
    pair: Pair,
    clock: Arc<TestClock>,
    service: Arc<DeviceService>,
    sync: DeviceSync,
    limit: Option<usize>,
    kept: Arc<Kept>,
    _dir: tempfile::TempDir,
}

fn dev(n: u8, guard: bool) -> Dev {
    dev_on(n, guard, |root, bin| Arc::new(StdFs::new(root, bin)))
}

fn dev_on(n: u8, guard: bool, disk: impl Fn(&Path, &Path) -> Arc<dyn LocalFs>) -> Dev {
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
    for seed in 1..=9u8 {
        let id = DeviceKey::from_seed(&[seed; 32]).id().to_string();
        store.lock().set_device_known(&id, true).unwrap();
    }
    let fs = disk(&root, &bin);
    let key = DeviceKey::from_seed(&[n; 32]);
    let clock = Arc::new(TestClock(AtomicI64::new(1_800_000_000_000)));
    let open = fs.clone();
    let kept = Arc::new(Kept::default());
    let service = Arc::new(
        DeviceService::new(store.clone(), move |_| Ok(open.clone()), |_, _, _| {}).with_holding(kept.clone()),
    );
    let sync = DeviceSync::new(
        store.clone(),
        fs.clone(),
        pair.clone(),
        SHARE,
        key.id(),
        clock.clone(),
    );
    Dev {
        key,
        root,
        store,
        fs,
        pair,
        clock,
        service,
        sync,
        limit: None,
        kept,
        _dir: dir,
    }
}

impl Dev {
    fn id(&self) -> DeviceId {
        self.key.id()
    }

    fn restart(&mut self, fault: Option<Arc<FaultPlan>>) {
        let mut sync = DeviceSync::new(
            self.store.clone(),
            self.fs.clone(),
            self.pair.clone(),
            SHARE,
            self.id(),
            self.clock.clone(),
        );
        if let Some(n) = self.limit {
            sync = sync.with_pull_limit(n, usize::MAX);
        }
        if let Some(f) = fault {
            sync = sync.with_fault(f);
        }
        self.sync = sync;
    }

    fn hold(&self, by: Hold, on: bool) {
        match by {
            Hold::Conditions => self.kept.0.store(on, Ordering::SeqCst),
            Hold::Preview => {
                let s = self.store.lock();
                let mut status = s.get_pair("p").unwrap().unwrap().status;
                status.hold_for_preview = on;
                s.set_pair_status("p", &status).unwrap();
            }
        }
    }

    fn write(&self, rel: &str, text: &str) {
        let p = self.root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    fn fill(&self, names: std::ops::Range<usize>) {
        for i in names {
            self.write(&name(i), &format!("text of {i}"));
        }
    }

    fn remove(&self, names: std::ops::Range<usize>) {
        for i in names {
            std::fs::remove_file(self.root.join(name(i))).unwrap();
        }
    }

    fn there(&self, names: std::ops::Range<usize>) -> usize {
        names.filter(|i| self.root.join(name(*i)).exists()).count()
    }

    fn link(&self, other: &Dev) -> LocalLink {
        LocalLink::new(
            self.id(),
            other.id(),
            other.service.clone() as Arc<dyn PeerService>,
        )
    }

    /// One run with `others`, as the service does it: the stop the person has to answer, if any.
    async fn run(&self, others: &[&Dev]) -> Option<PlanSummary> {
        self.sync.scan().await.unwrap();
        for other in others {
            for _ in 0..50 {
                let r = self.sync.pull(&self.link(other)).await.unwrap();
                if !r.truncated {
                    break;
                }
            }
        }
        self.settle()
    }

    fn settle(&self) -> Option<PlanSummary> {
        let (here, _, keys) = self.sync.stop_here().unwrap();
        let s = self.store.lock();
        s.drop_device_stops("p", |_| !self.pair.mass_delete_guard)
            .unwrap();
        s.hold_here("p", here, &keys).unwrap();
        let open = settle_stop(&s, &self.pair, &PlanSummary::default(), 1).unwrap();
        let st = s.get_pair("p").unwrap().unwrap().status;
        assert_eq!(open.is_some(), st.pending_approval);
        assert_eq!(open.is_some(), s.blocked_plan("p").unwrap().is_some());
        open
    }

    fn approve(&self) {
        self.store.lock().approve_shown("p", None).unwrap();
    }

    fn restore(&self) {
        self.store
            .lock()
            .answer_device_holds("p", Answer::Restore)
            .unwrap();
    }
}

fn name(i: usize) -> String {
    format!("d{}/f{i}.txt", i % 4)
}

fn asks(stop: &Option<PlanSummary>, kind: BlockKind, side: BlockSide, n: u32) {
    let s = stop.as_ref().expect("the run stops to ask");
    assert_eq!(
        (Some(kind), Some(side), n),
        (s.blocked_kind, s.blocked_side, s.blocked_count)
    );
    let words = s.held.as_ref().unwrap();
    assert!(!words.text.contains("Drive"), "{}", words.text);
    assert_eq!(s.blocked_reason.as_deref(), Some(words.text.as_str()));
}

/// Two devices that both have the files `0..n`.
async fn pair_of(n: usize, a_guard: bool, b_guard: bool) -> (Dev, Dev) {
    let (a, b) = (dev(1, a_guard), dev(2, b_guard));
    a.fill(0..n);
    assert_eq!(None, a.run(&[&b]).await);
    assert_eq!(None, b.run(&[&a]).await);
    assert_eq!(None, a.run(&[&b]).await);
    assert_eq!(n, b.there(0..n));
    (a, b)
}

#[tokio::test]
async fn a_folder_emptied_here_is_not_emptied_there_until_the_person_agrees() {
    let (a, mut b) = pair_of(100, true, true).await;
    b.remove(0..100);
    asks(&b.run(&[&a]).await, BlockKind::Wipe, BlockSide::Devices, 100);
    assert_eq!(None, a.run(&[&b]).await, "the other device hears nothing");
    assert_eq!(100, a.there(0..100));
    assert_eq!(0, b.there(0..100), "and nothing is fetched back meanwhile");
    b.restart(None);
    asks(&b.run(&[&a]).await, BlockKind::Wipe, BlockSide::Devices, 100);
    asks(&b.run(&[]).await, BlockKind::Wipe, BlockSide::Devices, 100);

    b.approve();
    assert_eq!(None, b.run(&[&a]).await);
    assert_eq!(None, a.run(&[&b]).await, "asked once, on one device");
    assert_eq!(0, a.there(0..100));
    assert_eq!(100, a.store.lock().bin_entries(Some("p")).unwrap().len());
}

#[tokio::test]
async fn the_rest_syncs_while_many_deletions_wait() {
    let (a, b) = pair_of(204, true, true).await;
    b.remove(0..170);
    b.write("new.txt", "made on b");
    b.write(&name(200), "changed on b, and longer than it was");
    a.write("other.txt", "made on a");
    a.run(&[&b]).await;
    asks(&b.run(&[&a]).await, BlockKind::Deletions, BlockSide::Devices, 170);
    assert_eq!(None, a.run(&[&b]).await);
    assert_eq!(204, a.there(0..204));
    assert!(a.root.join("new.txt").exists());
    assert_eq!(
        "changed on b, and longer than it was",
        std::fs::read_to_string(a.root.join(name(200))).unwrap()
    );
    assert!(b.root.join("other.txt").exists());
    // The other direction, over the same stop.
    b.approve();
    assert_eq!(None, b.run(&[&a]).await);
    assert_eq!(None, a.run(&[&b]).await);
    assert_eq!(34, a.there(0..204));
}

#[tokio::test]
async fn deletions_nobody_was_asked_about_stop_where_they_arrive() {
    // A guard that is off, and an earlier release, look the same from here: no deletion is marked.
    let (a, b) = pair_of(204, true, false).await;
    let c = dev(3, true);
    c.run(&[&a]).await;
    b.remove(0..170);
    b.write("new.txt", "made on b");
    assert_eq!(None, b.run(&[&a]).await);
    asks(&a.run(&[&b]).await, BlockKind::Deletions, BlockSide::Device, 170);
    assert_eq!(204, a.there(0..204));
    assert!(a.root.join("new.txt").exists());
    asks(&a.run(&[&b]).await, BlockKind::Deletions, BlockSide::Device, 170);
    asks(&a.run(&[]).await, BlockKind::Deletions, BlockSide::Device, 170);
    a.approve();
    assert_eq!(None, a.run(&[]).await, "answered: the device it is about is away");
    assert_eq!(None, a.run(&[&b]).await);
    assert_eq!(34, a.there(0..204));
    assert_eq!(None, c.run(&[&a]).await, "the answer goes along");
    assert_eq!(34, c.there(0..204));
    assert_eq!(None, c.run(&[&b, &a]).await);
}

#[tokio::test]
async fn a_folder_emptied_elsewhere_unasked_stays_here() {
    let (a, b) = pair_of(3, true, false).await;
    b.remove(0..3);
    b.run(&[&a]).await;
    asks(&a.run(&[&b]).await, BlockKind::Wipe, BlockSide::Device, 3);
    assert_eq!(3, a.there(0..3));
}

#[tokio::test]
async fn a_guard_that_is_off_asks_nothing() {
    let (a, b) = pair_of(100, false, false).await;
    b.remove(0..100);
    assert_eq!(None, b.run(&[&a]).await);
    assert_eq!(None, a.run(&[&b]).await);
    assert_eq!(0, a.there(0..100));
}

#[tokio::test]
async fn wanting_them_back_brings_files_gone_from_here_back() {
    let (a, b) = pair_of(204, true, true).await;
    b.remove(0..170);
    asks(&b.run(&[&a]).await, BlockKind::Deletions, BlockSide::Devices, 170);
    b.restore();
    assert_eq!(None, b.run(&[]).await, "nobody is there: they come later");
    assert_eq!(34, b.there(0..204));
    assert_eq!(None, b.run(&[&a]).await);
    assert_eq!(204, b.there(0..204));
    assert_eq!(None, a.run(&[&b]).await);
    assert_eq!(204, a.there(0..204));
}

#[tokio::test]
async fn wanting_them_back_sends_the_files_here_to_the_others() {
    let (a, b) = pair_of(204, true, false).await;
    b.remove(0..170);
    b.run(&[&a]).await;
    asks(&a.run(&[&b]).await, BlockKind::Deletions, BlockSide::Device, 170);
    a.restore();
    assert_eq!(None, a.run(&[&b]).await);
    assert_eq!(204, a.there(0..204));
    assert_eq!(None, b.run(&[&a]).await);
    assert_eq!(204, b.there(0..204));
    assert_eq!(None, a.run(&[&b]).await);
    assert_eq!(204, a.there(0..204));
}

/// A run that begins while the files are being deleted sees some of them gone. They are one question
/// with the rest once that is gone too, and one answer is for all of it.
#[tokio::test]
async fn a_question_grows_with_what_goes_missing_before_the_answer() {
    let (a, b) = pair_of(100, true, true).await;
    b.remove(0..49);
    asks(&b.run(&[&a]).await, BlockKind::Deletions, BlockSide::Devices, 49);
    b.remove(49..100);
    asks(&b.run(&[&a]).await, BlockKind::Wipe, BlockSide::Devices, 100);
    assert_eq!(None, a.run(&[&b]).await);
    assert_eq!((100, 0), (a.there(0..100), b.there(0..100)));
    b.restore();
    assert_eq!(None, b.run(&[&a]).await);
    assert_eq!(100, b.there(0..100));

    // Deleted there, by a device that asks nobody.
    let (a, b) = pair_of(100, true, false).await;
    b.remove(0..49);
    b.run(&[&a]).await;
    asks(&a.run(&[&b]).await, BlockKind::Deletions, BlockSide::Device, 49);
    b.remove(49..100);
    b.run(&[&a]).await;
    asks(&a.run(&[&b]).await, BlockKind::Wipe, BlockSide::Device, 100);
    assert_eq!(100, a.there(0..100));
    a.approve();
    assert_eq!(None, a.run(&[&b]).await);
    assert_eq!(0, a.there(0..100));
}

#[tokio::test]
async fn files_put_back_by_hand_end_the_stop() {
    let (a, b) = pair_of(100, true, true).await;
    b.remove(0..100);
    assert!(b.run(&[&a]).await.is_some());
    b.fill(0..100);
    assert_eq!(None, b.run(&[&a]).await);
    assert_eq!(None, a.run(&[&b]).await);
    assert_eq!((100, 100), (a.there(0..100), b.there(0..100)));
}

#[tokio::test]
async fn a_renamed_folder_is_no_question() {
    for limit in [None, Some(30)] {
        let (mut a, b) = (dev(1, true), dev(2, true));
        for i in 0..100 {
            a.write(&format!("old/f{i}.txt"), &format!("text of {i}"));
        }
        a.run(&[&b]).await;
        b.run(&[&a]).await;
        a.run(&[&b]).await;
        std::fs::rename(b.root.join("old"), b.root.join("new")).unwrap();
        assert_eq!(None, b.run(&[&a]).await);
        a.limit = limit;
        a.restart(None);
        assert_eq!(None, a.run(&[&b]).await, "{limit:?}");
        assert_eq!(100, std::fs::read_dir(a.root.join("new")).unwrap().count());
        assert!(!a.root.join("old").exists());
    }
}

#[tokio::test]
async fn the_same_deletions_on_both_sides_need_one_answer_at_most() {
    // Recorded on one side already: nothing is left to ask.
    let (a, b) = pair_of(100, true, false).await;
    a.remove(0..100);
    b.remove(0..100);
    assert_eq!(None, b.run(&[&a]).await);
    assert_eq!(None, a.run(&[&b]).await);
    // Held on both: the first answer is for both.
    let (a, b) = pair_of(100, true, true).await;
    a.remove(0..100);
    b.remove(0..100);
    assert!(a.run(&[&b]).await.is_some());
    assert!(b.run(&[&a]).await.is_some());
    a.approve();
    assert_eq!(None, a.run(&[&b]).await);
    assert_eq!(None, b.run(&[&a]).await);
}

#[tokio::test]
async fn small_deletions_that_add_up_for_a_device_that_was_away_are_asked_about() {
    let (a, b) = pair_of(400, true, true).await;
    for at in [0, 15] {
        b.remove(at..at + 15);
        assert_eq!(None, b.run(&[]).await);
    }
    asks(&a.run(&[&b]).await, BlockKind::Deletions, BlockSide::Device, 30);
    assert_eq!(400, a.there(0..400));
}

#[tokio::test]
async fn a_pull_in_parts_asks_about_all_of_it_before_it_deletes_any() {
    let (mut a, b) = pair_of(204, true, false).await;
    b.remove(0..25);
    for i in 0..60 {
        b.write(&format!("more/{i}.txt"), &format!("more {i}"));
    }
    b.run(&[&a]).await;
    b.remove(25..45);
    b.run(&[&a]).await;
    a.limit = Some(8);
    a.restart(None);
    asks(&a.run(&[&b]).await, BlockKind::Deletions, BlockSide::Device, 45);
    assert_eq!(204, a.there(0..204));
    assert_eq!(60, std::fs::read_dir(a.root.join("more")).unwrap().count());
    a.restart(None);
    asks(&a.run(&[&b]).await, BlockKind::Deletions, BlockSide::Device, 45);
    a.approve();
    assert_eq!(None, a.run(&[&b]).await, "one answer for every part");
    assert_eq!(159, a.there(0..204));
}

#[tokio::test]
async fn an_approved_pull_that_was_stopped_goes_on_without_another_question() {
    let (mut a, b) = pair_of(204, true, false).await;
    b.remove(0..170);
    b.run(&[&a]).await;
    assert!(a.run(&[&b]).await.is_some());
    a.approve();
    a.restart(Some(FaultPlan::stop_at(200)));
    a.sync.scan().await.unwrap();
    let cut: Result<PullReport, _> = a.sync.pull(&a.link(&b)).await;
    assert!(cut.is_err());
    let left = a.there(0..204);
    assert!((35..204).contains(&left), "{left}");
    a.restart(None);
    assert_eq!(
        None,
        a.run(&[]).await,
        "what went before the stop is not asked about again"
    );
    assert_eq!(left, a.there(0..204));
    assert_eq!(None, a.run(&[&b]).await);
    assert_eq!(34, a.there(0..204));
}

/// wasl#183: a yes is for the deletions it was given to. Files that are put back before they went, and
/// deleted again, are asked about again, also while the rest of that yes still waits.
#[tokio::test]
async fn the_rest_of_a_yes_is_not_for_files_that_were_put_back() {
    let (a, b) = pair_of(100, true, false).await;
    b.remove(0..90);
    b.run(&[&a]).await;
    asks(&a.run(&[&b]).await, BlockKind::Deletions, BlockSide::Device, 90);
    a.approve();
    b.fill(0..89);
    b.run(&[]).await;
    // The last one is being written to as the pull comes to it.
    a.sync.scan().await.unwrap();
    std::fs::write(a.root.join(name(89)), b"being written").unwrap();
    let r = a.sync.pull(&a.link(&b)).await.unwrap();
    assert!(r.deferred > 0, "{r:?}");
    assert_eq!(None, a.settle());
    assert_eq!(90, a.there(0..90));

    b.remove(0..89);
    b.run(&[]).await;
    asks(&a.run(&[&b]).await, BlockKind::Deletions, BlockSide::Device, 89);
    assert_eq!(90, a.there(0..90));
}

/// wasl#183: a new question that takes in what is left of a yes counts that too.
#[tokio::test]
async fn a_question_with_the_rest_of_a_yes_in_it_counts_all_of_its_files() {
    let (a, b) = pair_of(300, true, false).await;
    b.remove(0..160);
    b.run(&[&a]).await;
    asks(&a.run(&[&b]).await, BlockKind::Deletions, BlockSide::Device, 160);
    a.approve();
    b.remove(160..290);
    b.run(&[]).await;
    a.sync.scan().await.unwrap();
    std::fs::write(a.root.join(name(0)), b"being written").unwrap();
    let r = a.sync.pull(&a.link(&b)).await.unwrap();
    assert!(r.deferred > 0, "{r:?}");
    let stop = a.settle();
    let at = wasl_store::StopAt::Device(b.id().to_string());
    assert_eq!(131, a.store.lock().asked_about("p", &at).unwrap().len());
    assert_eq!(131, stop.expect("asks").blocked_count);
    assert_eq!(131, a.there(0..290));
}

#[tokio::test]
async fn the_preview_says_what_the_run_does() {
    let (a, b) = pair_of(204, true, false).await;
    b.remove(0..170);
    b.run(&[&a]).await;
    a.sync.scan().await.unwrap();
    let link = a.link(&b);
    let (p, ..) = a.sync.preview(&[&link as &dyn PeerLink]).await.unwrap();
    assert!(p.plan.blocked);
    asks(
        &Some(p.plan.summary.clone()),
        BlockKind::Deletions,
        BlockSide::Device,
        170,
    );
    assert_eq!(
        170,
        p.plan
            .actions
            .iter()
            .filter(|x| matches!(x, Action::DeleteLocal { is_dir: false, .. }))
            .count()
    );

    let (a, b) = pair_of(204, true, true).await;
    b.remove(0..170);
    b.sync.scan().await.unwrap();
    let link = b.link(&a);
    let (p, ..) = b.sync.preview(&[&link as &dyn PeerLink]).await.unwrap();
    assert!(p.plan.blocked);
    asks(
        &Some(p.plan.summary.clone()),
        BlockKind::Deletions,
        BlockSide::Devices,
        170,
    );
    let review = wasl_engine::review(&p.plan, |x| p.sizes[x.key()], true);
    assert_eq!(
        (170, 0, 0),
        (
            review.files_on_other_devices,
            review.files_on_device,
            review.files_on_drive
        )
    );
    assert!(review.bytes > 0);
    assert_eq!(0, p.plan.summary.uploads);
}

#[tokio::test]
async fn a_changed_rule_and_a_first_sync_are_no_question() {
    let (a, mut b) = pair_of(100, true, true).await;
    b.pair.exclude_patterns = vec!["*.txt".into()];
    b.restart(None);
    assert_eq!(None, b.run(&[&a]).await);
    assert_eq!(None, a.run(&[&b]).await);
    assert_eq!(100, a.there(0..100));

    // A device that joins with the files another one deleted long ago keeps them.
    let (a, b) = pair_of(100, true, true).await;
    b.remove(0..100);
    b.run(&[&a]).await;
    b.approve();
    b.run(&[&a]).await;
    let c = dev(3, true);
    c.fill(0..100);
    assert_eq!(None, c.run(&[&b]).await);
    assert_eq!(100, c.there(0..100));
}

#[tokio::test]
async fn a_file_that_is_back_loses_the_mark_of_its_deletion() {
    let (a, b) = pair_of(100, true, true).await;
    b.remove(0..100);
    b.run(&[&a]).await;
    b.approve();
    b.run(&[&a]).await;
    let marked = |d: &Dev| {
        d.store
            .lock()
            .asked_deletions("p", 0, u64::MAX >> 1)
            .unwrap()
            .len()
    };
    assert_eq!(100, marked(&b));
    b.fill(0..60);
    b.run(&[]).await;
    assert_eq!(40, marked(&b));
}

#[tokio::test]
async fn a_file_changed_there_while_its_deletion_waits_comes_back() {
    let (a, b) = pair_of(100, true, true).await;
    b.remove(0..100);
    assert!(b.run(&[&a]).await.is_some());
    a.write(&name(5), "changed on a since then");
    a.run(&[&b]).await;
    assert!(b.run(&[&a]).await.is_some());
    assert_eq!(0, b.there(0..100));
    b.approve();
    b.run(&[&a]).await;
    a.run(&[&b]).await;
    b.run(&[&a]).await;
    assert_eq!((1, 1), (a.there(0..100), b.there(0..100)));
}

/// A link to another device where something happens here while its changes are read.
struct Meanwhile<'a> {
    link: LocalLink,
    /// At which question for changes, or [`AT_A_FILE`], and what.
    at: AtomicI64,
    then: Box<dyn Fn() + Send + Sync + 'a>,
    /// Gives pages of so many entries, and is no longer in the middle of a list once it happened: as a page
    /// asked for much later.
    page: Option<usize>,
}

/// Not while the changes are read, but when the first file is fetched.
const AT_A_FILE: i64 = i64::MIN / 2;

#[async_trait::async_trait]
impl PeerLink for Meanwhile<'_> {
    fn peer(&self) -> DeviceId {
        self.link.peer()
    }
    async fn shared(&self) -> PeerResult<Vec<ShareId>> {
        self.link.shared().await
    }
    async fn changes_since(&self, pair: ShareId, since: u64, limit: usize) -> PeerResult<IndexPage> {
        if self.at.fetch_sub(1, Ordering::SeqCst) == 1 {
            if self.page.is_some() {
                self.link.changes_since(pair, 0, 1).await?;
            }
            (self.then)();
        }
        let limit = self.page.map_or(limit, |most| limit.min(most));
        self.link.changes_since(pair, since, limit).await
    }
    async fn chunk_list(&self, pair: ShareId, key: &str, blake3: Hash) -> PeerResult<ChunkList> {
        if self.at.load(Ordering::SeqCst) <= AT_A_FILE {
            self.at.store(0, Ordering::SeqCst);
            (self.then)();
        }
        self.link.chunk_list(pair, key, blake3).await
    }
    async fn chunk(&self, pair: ShareId, hash: Hash) -> PeerResult<Vec<u8>> {
        self.link.chunk(pair, hash).await
    }
    async fn notify(&self, pair: ShareId, seq: u64) -> PeerResult<()> {
        self.link.notify(pair, seq).await
    }
    async fn pair(&self, round: wasl_net::PairRound) -> PeerResult<wasl_net::PairReply> {
        self.link.pair(round).await
    }
    async fn group_ops(&self, heads: Vec<wasl_net::OpId>) -> PeerResult<Vec<wasl_net::GroupOp>> {
        self.link.group_ops(heads).await
    }
    async fn group_changed(&self) -> PeerResult<()> {
        self.link.group_changed().await
    }
    async fn offers(&self) -> PeerResult<Vec<wasl_net::Offer>> {
        self.link.offers().await
    }
    async fn addresses(&self, ours: Vec<std::net::SocketAddr>) -> PeerResult<Vec<std::net::SocketAddr>> {
        self.link.addresses(ours).await
    }
    async fn about(&self) -> PeerResult<wasl_net::peer::About> {
        self.link.about().await
    }
}

#[tokio::test]
async fn an_answer_to_nothing_is_no_answer_to_what_goes_missing_later() {
    let (a, b) = pair_of(100, true, true).await;
    b.approve();
    b.remove(0..100);
    asks(&b.run(&[&a]).await, BlockKind::Wipe, BlockSide::Devices, 100);
    assert_eq!(None, a.run(&[&b]).await);
    assert_eq!(100, a.there(0..100));
}

#[tokio::test]
async fn an_answer_is_for_the_files_that_were_shown() {
    // Gone from here.
    let (a, b) = pair_of(204, true, true).await;
    b.remove(0..30);
    asks(&b.run(&[&a]).await, BlockKind::Deletions, BlockSide::Devices, 30);
    b.approve();
    b.remove(30..100);
    asks(&b.run(&[&a]).await, BlockKind::Deletions, BlockSide::Devices, 70);
    assert_eq!(None, a.run(&[&b]).await, "the first thirty were agreed to");
    assert_eq!(174, a.there(0..204));
    // Deleted there.
    let (a, b) = pair_of(204, true, false).await;
    b.remove(0..30);
    b.run(&[&a]).await;
    asks(&a.run(&[&b]).await, BlockKind::Deletions, BlockSide::Device, 30);
    a.approve();
    b.remove(30..100);
    b.run(&[&a]).await;
    asks(&a.run(&[&b]).await, BlockKind::Deletions, BlockSide::Device, 70);
    assert_eq!(174, a.there(0..204));
}

#[tokio::test]
async fn an_answer_about_one_device_is_not_one_about_another() {
    let (a, b) = pair_of(204, true, false).await;
    let c = dev(3, false);
    assert_eq!(None, c.run(&[&a]).await);
    b.remove(0..50);
    c.remove(50..110);
    b.run(&[]).await;
    c.run(&[]).await;
    asks(&a.run(&[&b]).await, BlockKind::Deletions, BlockSide::Device, 50);
    a.approve();
    asks(
        &a.run(&[&c, &b]).await,
        BlockKind::Deletions,
        BlockSide::Device,
        60,
    );
    assert_eq!((0, 60), (a.there(0..50), a.there(50..110)));
    // Two at once: one after the other.
    let (a, b) = pair_of(204, true, false).await;
    let c = dev(3, false);
    assert_eq!(None, c.run(&[&a]).await);
    b.remove(0..50);
    c.remove(50..110);
    b.run(&[]).await;
    c.run(&[]).await;
    let first = a.run(&[&b, &c]).await.unwrap().blocked_count;
    a.approve();
    let second = a.run(&[&b, &c]).await.unwrap().blocked_count;
    assert_eq!(110, first + second);
    assert_eq!(204 - first as usize, a.there(0..204));
    a.approve();
    assert_eq!(None, a.run(&[&b, &c]).await);
    assert_eq!(94, a.there(0..204));
}

/// A folder of 204 files on three devices, where B deleted `b` and C deleted `c`. The person said yes to B's
/// deletions, which weren't carried out yet, and then to keep C's.
async fn yes_for_b_then_keep_for_c(
    b_gone: std::ops::Range<usize>,
    c_gone: std::ops::Range<usize>,
) -> [Dev; 3] {
    let (a, b) = pair_of(204, true, false).await;
    let c = dev(3, false);
    assert_eq!(None, c.run(&[&a]).await);
    let (n, m) = (b_gone.len() as u32, c_gone.len() as u32);
    b.remove(b_gone);
    c.remove(c_gone);
    b.run(&[]).await;
    c.run(&[]).await;
    asks(&a.run(&[&b]).await, BlockKind::Deletions, BlockSide::Device, n);
    a.approve();
    asks(&a.run(&[&c]).await, BlockKind::Deletions, BlockSide::Device, m);
    a.restore();
    [a, b, c]
}

/// #224: the older yes for one device won over the newer "Keep them" for another.
#[tokio::test]
async fn the_newest_answer_about_a_file_wins_whichever_device_it_was_for() {
    for b_first in [true, false] {
        // C deleted more than B, so all of B's are kept, and nothing is asked again.
        let [a, b, c] = yes_for_b_then_keep_for_c(0..50, 0..60).await;
        let order = if b_first { [&b, &c] } else { [&c, &b] };
        for other in order {
            assert_eq!(None, a.run(&[other]).await);
            assert_eq!(204, a.there(0..204), "B first: {b_first}");
        }
        for _ in 0..2 {
            for (one, others) in [(&b, [&a, &c]), (&c, [&a, &b]), (&a, [&b, &c])] {
                assert_eq!(None, one.run(&others).await);
            }
        }
        assert_eq!([204; 3], [&a, &b, &c].map(|d| d.there(0..204)));
        // Nothing of the answers is left: a few deletions go without a question.
        b.remove(0..3);
        b.run(&[]).await;
        assert_eq!(None, a.run(&[&b]).await);
        assert_eq!(201, a.there(0..204));
    }
}

/// B's deletions that C has nothing to do with go, as the person said. The others are asked about once more
/// where B is read first, and are never deleted without that.
#[tokio::test]
async fn a_newer_keep_takes_back_only_its_own_files() {
    let [a, b, c] = yes_for_b_then_keep_for_c(0..50, 30..80).await;
    asks(&a.run(&[&b]).await, BlockKind::Deletions, BlockSide::Device, 20);
    assert_eq!((0, 174), (a.there(0..30), a.there(30..204)));
    // C's answer ends the question.
    a.run(&[&c]).await;
    assert_eq!(None, a.run(&[&b]).await);
    assert_eq!(None, a.run(&[&b, &c]).await);
    assert_eq!((0, 174), (a.there(0..30), a.there(30..204)));

    let [a, b, c] = yes_for_b_then_keep_for_c(0..50, 30..80).await;
    assert_eq!(None, a.run(&[&c, &b]).await);
    assert_eq!((0, 174), (a.there(0..30), a.there(30..204)));

    // C never comes back: the question can be answered all the same.
    let [a, b, _] = yes_for_b_then_keep_for_c(0..50, 30..80).await;
    assert!(a.run(&[&b]).await.is_some());
    a.approve();
    assert_eq!(None, a.run(&[&b]).await);
    assert_eq!(154, a.there(0..204));
}

/// The answer comes while B's part, which goes by the older yes, is carried out: while its list is read, or
/// while a new file comes, which is before anything is deleted.
#[tokio::test]
async fn a_newer_keep_given_while_an_older_yes_is_carried_out_keeps_the_files() {
    for (at, page, c_gone) in [
        (3, Some(20), 0..50),
        (3, Some(20), 30..80),
        (AT_A_FILE, None, 0..50),
        (AT_A_FILE, None, 30..80),
    ] {
        let what = format!("at {at}, C deleted {c_gone:?}");
        let (mut a, b) = pair_of(204, true, false).await;
        let c = dev(3, false);
        assert_eq!(None, c.run(&[&a]).await);
        b.remove(0..50);
        c.remove(c_gone.clone());
        b.write("new.txt", "a new file");
        for d in [&b, &c] {
            d.run(&[]).await;
        }
        assert!(a.run(&[&b]).await.is_some());
        std::fs::remove_file(a.root.join("new.txt")).unwrap();
        b.write("new.txt", "a newer file");
        b.run(&[]).await;
        a.approve();
        assert!(a.run(&[&c]).await.is_some());
        a.limit = page;
        a.restart(None);
        a.sync.scan().await.unwrap();
        let link = Meanwhile {
            link: a.link(&b),
            at: AtomicI64::new(at),
            then: Box::new(|| a.restore()),
            page,
        };
        let r = a.sync.pull(&link).await.unwrap();
        let kept = c_gone.start..50;
        assert_eq!(kept.len(), a.there(kept.clone()), "{what}");
        assert!(r.deferred >= 1, "they are left for the next run: {what}");
        // The rest of the yes stands, and B, read before C, may only ask about the ones that are kept.
        let asked = a.run(&[&b]).await;
        assert_eq!(
            (0, kept.len()),
            (a.there(0..kept.start), a.there(kept.clone())),
            "{what}"
        );
        match kept.start {
            0 => assert_eq!(None, asked, "{what}"),
            _ => asks(&asked, BlockKind::Deletions, BlockSide::Device, 20),
        }
        for _ in 0..3 {
            a.run(&[&c, &b]).await;
            assert_eq!(kept.len(), a.there(kept.clone()), "{what}");
            b.run(&[&a]).await;
            c.run(&[&a]).await;
        }
        assert_eq!(None, a.run(&[&b, &c]).await, "{what}");
        let there = [&a, &b, &c].map(|d| (d.there(0..204), d.root.join("new.txt").exists()));
        assert_eq!([(204 - kept.start, true); 3], there, "{what}");
    }
}

/// The same for what goes while a renamed folder is followed, which comes before the other deletions.
#[tokio::test]
async fn a_newer_keep_reaches_the_files_of_a_folder_renamed_there() {
    let folding = common::Folding {
        android: true,
        cannot_tell: false,
    };
    let a = dev_on(1, true, |root, bin| common::folded_fs(root, bin, folding));
    let (b, c) = (dev(2, false), dev(3, false));
    a.fill(0..204);
    a.run(&[]).await;
    for d in [&b, &c] {
        assert_eq!(None, d.run(&[&a]).await);
    }
    // All of them in `d0`.
    let gone = || (0..48).step_by(4);
    for d in [&b, &c] {
        gone().for_each(|i| d.remove(i..i + 1));
    }
    std::fs::rename(b.root.join("d0"), b.root.join("D0")).unwrap();
    for d in [&b, &c] {
        d.run(&[]).await;
    }
    let mut asked = a.run(&[&b]).await;
    asks(&asked, BlockKind::Deletions, BlockSide::Device, 12);
    a.approve();
    asked = a.run(&[&c]).await;
    asks(&asked, BlockKind::Deletions, BlockSide::Device, 12);
    let link = Meanwhile {
        link: a.link(&b),
        at: AtomicI64::new(1),
        then: Box::new(|| a.restore()),
        page: None,
    };
    let r = a.sync.pull(&link).await.unwrap();
    assert!(link.at.load(Ordering::SeqCst) <= 0, "the answer came");
    assert!(r.deferred > 0);
    let there = || a.fs.list("d0").or_else(|_| a.fs.list("D0")).unwrap().len();
    assert_eq!(51, there());
    for _ in 0..4 {
        a.run(&[&b, &c]).await;
        assert_eq!(51, there());
        b.run(&[&a]).await;
        c.run(&[&a]).await;
    }
    assert_eq!(None, a.run(&[&b, &c]).await);
}

/// The device the "keep" was for leaves the folder before it is done: the files are still not B's to delete
/// without a question, few as they are.
#[tokio::test]
async fn a_keep_outlives_the_device_it_was_for() {
    let [a, b, c] = yes_for_b_then_keep_for_c(0..50, 47..80).await;
    a.store
        .lock()
        .drop_device_stops("p", |d| d == c.id().to_string())
        .unwrap();
    asks(&a.run(&[&b]).await, BlockKind::Deletions, BlockSide::Device, 3);
    assert_eq!((0, 3), (a.there(0..47), a.there(47..50)));
    a.restore();
    assert_eq!(None, a.run(&[&b]).await);
    assert_eq!(None, b.run(&[&a]).await);
    assert_eq!([157; 2], [&a, &b].map(|d| d.there(0..204)));
}

/// A stop takes both answers back, and each question counts the files it names.
#[tokio::test]
async fn a_stop_after_a_newer_keep_asks_about_as_many_files_as_it_says() {
    let [a, b, c] = yes_for_b_then_keep_for_c(0..50, 30..80).await;
    assert!(a.store.lock().take_answers_back("p").unwrap());
    let holds = a.store.lock().device_holds("p").unwrap();
    for d in [&b, &c] {
        let at = wasl_store::StopAt::Device(d.id().to_string());
        let asked = a.store.lock().asked_about("p", &at).unwrap();
        let (stop, _) = holds.from[&d.id().to_string()].stop.clone().unwrap();
        assert_eq!((50, 50), (asked.len(), stop.count));
    }
    asks(&a.settle(), BlockKind::Deletions, BlockSide::Device, 50);
    assert_eq!(204, a.there(0..204));
    a.restore();
    a.run(&[&b]).await;
    a.restore();
    assert_eq!(None, a.run(&[&b, &c]).await);
    assert_eq!(204, a.there(0..204));
}

/// Whatever B and C delete and however the person answers, in whatever order: a file they last wanted kept
/// stays until somebody deletes it again, and no question stays open for ever.
#[tokio::test]
async fn random_answers_about_two_devices_keep_what_was_last_wanted() {
    const FILES: usize = 60;
    let seeds = std::env::var("WASL_SEEDS").ok().and_then(|s| s.parse().ok());
    for seed in 0..seeds.unwrap_or(16u64) {
        let mut x = (seed + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut pick = move |n: usize| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 8) as usize % n
        };
        let (mut a, b) = pair_of(FILES, true, false).await;
        let (a_store, a_root) = (a.store.clone(), a.root.clone());
        let c = dev(3, false);
        assert_eq!(None, c.run(&[&a]).await);
        let wanted: Mutex<HashSet<String>> = Default::default();
        let log: Mutex<Vec<String>> = Default::default();
        let say = |what: String| log.lock().unwrap().push(what);
        let answer = |keep: bool| {
            let Some(shown) = a_store.lock().device_holds("p").unwrap().shown else {
                return;
            };
            let asked = a_store.lock().asked_about("p", &shown.at).unwrap();
            let answer = if keep { Answer::Restore } else { Answer::Approve };
            if !a_store.lock().answer_device_holds("p", answer).unwrap() {
                return;
            }
            let mut wanted = wanted.lock().unwrap();
            match keep {
                true => wanted.extend(asked.into_iter().filter(|k| a_root.join(k).is_file())),
                false => wanted.retain(|k| !asked.contains(k)),
            }
            say(format!("the person keeps: {keep}, {:?}", shown.at));
        };
        if seed % 2 == 0 {
            // A yes for B waits, and the question about C is open.
            for (d, n) in [(&b, pick(30)), (&c, pick(30))] {
                d.remove(n..n + 25);
                d.write("new.txt", &format!("new {n}"));
                d.run(&[]).await;
                a.run(&[d]).await;
                if d.id() == b.id() {
                    answer(false);
                }
            }
        }
        for _ in 0..24 {
            let on_a = |k: &String| a.root.join(k).exists();
            let before: Vec<String> = (0..FILES).map(name).filter(on_a).collect();
            let other = [&b, &c][pick(2)];
            let who = if other.id() == b.id() { "B" } else { "C" };
            match pick(10) {
                0 | 1 => {
                    let from = pick(FILES);
                    for k in (from..(from + 1 + pick(25)).min(FILES)).map(name) {
                        if std::fs::remove_file(other.root.join(&k)).is_ok() {
                            wanted.lock().unwrap().remove(&k);
                        }
                    }
                    other.write("new.txt", &format!("new {}", pick(1000)));
                    other.run(&[]).await;
                    say(format!("{who} deletes from {from}"));
                }
                2 => {
                    other.run(&[&a]).await;
                    say(format!("{who} reads A"));
                }
                3 | 8 | 9 => {
                    // One part of a reading, and the person answers or stops it meanwhile.
                    let (at, then) = ([0, 1, 2, 3, AT_A_FILE][pick(5)], pick(5));
                    say(format!("A reads a part of {who}, {at}: {then}"));
                    a.limit = Some(8);
                    a.restart(None);
                    a.sync.scan().await.unwrap();
                    let link = Meanwhile {
                        link: a.link(other),
                        at: AtomicI64::new(at),
                        then: Box::new(|| match then {
                            0 => drop(a_store.lock().take_answers_back("p").unwrap()),
                            n => answer(n > 2),
                        }),
                        page: Some(8),
                    };
                    a.sync.pull(&link).await.unwrap();
                    if then == 0 {
                        a.store.lock().take_answers_back("p").unwrap();
                    }
                    a.settle();
                    a.limit = None;
                    a.restart(None);
                }
                4 | 5 => {
                    a.run(&[other]).await;
                    say(format!("A reads {who}"));
                }
                _ => {
                    answer(pick(2) == 0);
                    a.settle();
                }
            }
            for k in before.iter().filter(|k| !a.root.join(k).exists()) {
                assert!(
                    !wanted.lock().unwrap().contains(k),
                    "seed {seed}: {k} went, {log:#?}"
                );
            }
        }
        let mut open = true;
        for _ in 0..12 {
            open = a.run(&[&b, &c]).await.is_some();
            if open {
                a.restore();
            }
            b.run(&[&a, &c]).await;
            c.run(&[&a, &b]).await;
        }
        assert!(!open, "seed {seed}: still asked, {log:#?}");
        let all = [&a, &b, &c].map(|d| (0..FILES).filter(|i| d.root.join(name(*i)).exists()).count());
        assert_eq!([all[0]; 3], all, "seed {seed}: {log:#?}");
    }
}

#[tokio::test]
async fn files_with_one_content_do_not_go_in_batches() {
    let (a, b) = pair_of(100, true, false).await;
    for i in 0..100 {
        b.write(&format!("same/{i}.txt"), "one text");
    }
    b.run(&[&a]).await;
    a.run(&[&b]).await;
    b.run(&[&a]).await;
    for i in 0..100 {
        std::fs::remove_file(b.root.join(format!("same/{i}.txt"))).unwrap();
    }
    for i in 0..30 {
        b.write(&format!("again/{i}.txt"), "one text");
    }
    b.run(&[&a]).await;
    let old = || std::fs::read_dir(a.root.join("same")).unwrap().count();
    for _ in 0..3 {
        asks(&a.run(&[&b]).await, BlockKind::Deletions, BlockSide::Device, 70);
        assert_eq!(100, old());
    }
    a.approve();
    assert_eq!(None, a.run(&[&b]).await);
    assert_eq!(0, old());
    assert_eq!(30, std::fs::read_dir(a.root.join("again")).unwrap().count());
}

#[tokio::test]
async fn copies_this_device_sent_are_not_where_deleted_files_went() {
    let (a, b) = pair_of(100, true, false).await;
    for i in 0..60 {
        a.write(&format!("same/{i}.txt"), "one text");
    }
    a.run(&[&b]).await;
    b.run(&[&a]).await;
    a.run(&[&b]).await;
    for i in 0..60 {
        a.write(&format!("copy/{i}.txt"), "one text");
    }
    a.run(&[&b]).await;
    b.run(&[&a]).await;
    for i in 0..60 {
        std::fs::remove_file(b.root.join(format!("same/{i}.txt"))).unwrap();
    }
    b.run(&[&a]).await;
    asks(&a.run(&[&b]).await, BlockKind::Deletions, BlockSide::Device, 60);
}

/// One pull of a reading that takes several.
async fn one_part(a: &mut Dev, b: &Dev) {
    a.limit = Some(8);
    a.restart(None);
    a.sync.scan().await.unwrap();
    let r = a.sync.pull(&a.link(b)).await.unwrap();
    assert!(r.truncated);
}

#[tokio::test]
async fn a_guard_turned_off_between_two_parts_leaves_nothing_out() {
    let (mut a, b) = pair_of(1500, true, false).await;
    b.remove(0..1400);
    b.run(&[&a]).await;
    one_part(&mut a, &b).await;
    assert_eq!(1500, a.there(0..1500));
    a.pair.mass_delete_guard = false;
    a.restart(None);
    assert_eq!(None, a.run(&[&b]).await);
    assert_eq!(100, a.there(0..1500));
}

#[tokio::test]
async fn a_newer_version_in_the_first_part_is_not_left_behind() {
    let (a, mut b) = pair_of(100, true, true).await;
    b.remove(0..100);
    assert!(b.run(&[&a]).await.is_some());
    a.write(&name(5), "changed on a since then");
    a.run(&[]).await;
    for i in 0..1400 {
        a.write(&format!("more/{i}.txt"), &format!("more {i}"));
    }
    a.run(&[]).await;
    b.limit = Some(8);
    b.restart(None);
    assert!(b.run(&[&a]).await.is_some());
    // Put back by hand: nothing is left to ask, and the newer version still comes.
    b.fill(0..100);
    b.run(&[&a]).await;
    b.run(&[&a]).await;
    let text = std::fs::read_to_string(b.root.join(name(5))).unwrap();
    let both = std::fs::read_dir(b.root.join("d1")).unwrap().count();
    assert!(text == "changed on a since then" || both == 26, "{text} {both}");
}

#[tokio::test]
async fn an_answer_given_while_the_changes_are_read_is_kept() {
    let (mut a, b) = pair_of(1500, true, false).await;
    b.remove(0..1400);
    b.run(&[&a]).await;
    a.limit = Some(8);
    a.restart(None);
    asks(&a.run(&[&b]).await, BlockKind::Deletions, BlockSide::Device, 1400);
    a.sync.scan().await.unwrap();
    let link = Meanwhile {
        link: a.link(&b),
        at: AtomicI64::new(2),
        then: Box::new(|| a.approve()),
        page: None,
    };
    a.sync.pull(&link).await.unwrap();
    assert_eq!(None, a.run(&[&b]).await, "asked once");
    assert_eq!(100, a.there(0..1500));
}

#[tokio::test]
async fn a_folder_in_the_place_of_a_file_deletes_the_file() {
    let (a, b) = pair_of(100, true, false).await;
    b.remove(0..60);
    for i in 0..60 {
        b.write(&format!("{}/new.txt", name(i)), &format!("inside {i}"));
    }
    b.run(&[&a]).await;
    for _ in 0..2 {
        asks(&a.run(&[&b]).await, BlockKind::Deletions, BlockSide::Device, 60);
    }
    assert!((0..60).all(|i| a.root.join(name(i)).is_file()));
    a.approve();
    assert_eq!(None, a.run(&[&b]).await);
    assert!((0..60).all(|i| a.root.join(name(i)).join("new.txt").is_file()));
}

#[tokio::test]
async fn deletions_both_sides_agreed_to_stay_agreed() {
    let (a, b) = pair_of(100, true, true).await;
    a.remove(0..100);
    b.remove(0..100);
    assert!(a.run(&[]).await.is_some());
    assert!(b.run(&[]).await.is_some());
    a.approve();
    b.approve();
    assert_eq!(None, a.run(&[]).await);
    assert_eq!(None, b.run(&[]).await);
    assert_eq!(None, a.run(&[&b]).await);
    let marked = a.store.lock().asked_deletions("p", 0, u64::MAX >> 1).unwrap();
    assert_eq!(100, marked.len());
}

#[tokio::test]
async fn an_empty_folder_renamed_here_does_not_come_back_with_the_files() {
    let (a, b) = pair_of(100, true, true).await;
    std::fs::create_dir(a.root.join("empty")).unwrap();
    a.run(&[&b]).await;
    b.run(&[&a]).await;
    b.remove(0..100);
    assert!(b.run(&[&a]).await.is_some());
    std::fs::rename(b.root.join("empty"), b.root.join("other")).unwrap();
    b.restore();
    b.run(&[&a]).await;
    assert_eq!(100, b.there(0..100));
    assert!(!b.root.join("empty").exists() && b.root.join("other").exists());
}

#[tokio::test]
async fn a_question_does_not_turn_into_a_yes_when_fewer_files_are_missing() {
    // Gone from here: most of them are put back.
    let (a, b) = pair_of(204, true, true).await;
    b.remove(0..40);
    asks(&b.run(&[&a]).await, BlockKind::Deletions, BlockSide::Devices, 40);
    b.fill(3..40);
    for _ in 0..2 {
        asks(&b.run(&[&a]).await, BlockKind::Deletions, BlockSide::Devices, 3);
        assert_eq!(None, a.run(&[&b]).await);
        assert_eq!(204, a.there(0..204));
    }
    b.approve();
    assert_eq!(None, b.run(&[&a]).await);
    assert_eq!(None, a.run(&[&b]).await);
    assert_eq!(201, a.there(0..204));
    // Deleted there: the folder grows.
    let (a, b) = pair_of(150, true, false).await;
    b.remove(0..10);
    b.run(&[&a]).await;
    asks(&a.run(&[&b]).await, BlockKind::Deletions, BlockSide::Device, 10);
    for i in 0..100 {
        b.write(&format!("more/{i}.txt"), &format!("more {i}"));
    }
    b.run(&[&a]).await;
    for _ in 0..2 {
        asks(&a.run(&[&b]).await, BlockKind::Deletions, BlockSide::Device, 10);
        assert_eq!(150, a.there(0..150));
    }
}

#[tokio::test]
async fn an_emptied_folder_that_gets_a_new_file_is_still_a_question() {
    let (a, b) = pair_of(3, true, true).await;
    b.remove(0..3);
    a.write("new.txt", "made on a");
    a.run(&[]).await;
    for _ in 0..3 {
        assert!(b.run(&[&a]).await.is_some());
        assert_eq!(None, a.run(&[&b]).await);
        assert_eq!(3, a.there(0..3));
    }
}

#[tokio::test]
async fn a_question_about_files_that_are_gone_by_now_ends() {
    let (a, b) = pair_of(204, true, false).await;
    let c = dev(3, true);
    assert_eq!(None, c.run(&[&a]).await);
    c.remove(0..50);
    c.run(&[]).await;
    c.approve();
    c.run(&[]).await;
    b.remove(0..50);
    b.run(&[]).await;
    asks(&a.run(&[&b]).await, BlockKind::Deletions, BlockSide::Device, 50);
    assert_eq!(None, a.run(&[&c]).await, "agreed to on the third device");
    assert_eq!(154, a.there(0..204));
}

#[tokio::test]
async fn a_held_file_is_held_against_every_device() {
    let (a, d) = pair_of(400, true, false).await;
    let e = dev(3, false);
    assert_eq!(None, e.run(&[&a]).await);
    d.remove(0..15);
    d.run(&[]).await;
    e.run(&[&d]).await;
    d.remove(15..25);
    d.run(&[]).await;
    asks(&a.run(&[&d]).await, BlockKind::Deletions, BlockSide::Device, 25);
    assert!(a.run(&[&e]).await.is_some());
    assert_eq!(400, a.there(0..400));
}

#[tokio::test]
async fn a_restore_asked_for_while_the_changes_are_read_is_kept() {
    let (a, b) = pair_of(150, true, false).await;
    b.remove(0..10);
    b.run(&[&a]).await;
    asks(&a.run(&[&b]).await, BlockKind::Deletions, BlockSide::Device, 10);
    for i in 0..100 {
        a.write(&format!("more/{i}.txt"), &format!("more {i}"));
    }
    a.sync.scan().await.unwrap();
    let link = Meanwhile {
        link: a.link(&b),
        at: AtomicI64::new(1),
        then: Box::new(|| a.restore()),
        page: None,
    };
    a.sync.pull(&link).await.unwrap();
    assert_eq!(150, a.there(0..150));
    a.run(&[&b]).await;
    b.run(&[&a]).await;
    assert_eq!((150, 150), (a.there(0..150), b.there(0..150)));

    // Gone from here, and a preview looks before the run that brings them back.
    let (a, b) = pair_of(150, true, true).await;
    b.remove(0..10);
    assert!(b.run(&[&a]).await.is_some());
    for i in 0..100 {
        b.write(&format!("more/{i}.txt"), &format!("more {i}"));
    }
    assert!(b.run(&[&a]).await.is_some());
    b.restore();
    let watch = wasl_engine::PreviewWatch::new("p", Arc::default(), None);
    b.sync.scan_watched(&watch, ()).await.unwrap();
    b.run(&[&a]).await;
    assert_eq!(150, b.there(0..150));
}

/// The part of the changes that is read just then has none of the files in question.
#[tokio::test]
async fn an_answer_given_while_a_part_without_deletions_is_read_is_kept() {
    let (mut a, b) = pair_of(150, true, false).await;
    for i in 0..100 {
        b.write(&format!("more/{i}.txt"), &format!("more {i}"));
    }
    b.run(&[]).await;
    b.remove(0..10);
    b.run(&[]).await;
    asks(&a.run(&[&b]).await, BlockKind::Deletions, BlockSide::Device, 10);
    a.limit = Some(20);
    a.restart(None);
    a.sync.scan().await.unwrap();
    let link = Meanwhile {
        link: a.link(&b),
        at: AtomicI64::new(1),
        then: Box::new(|| a.restore()),
        page: Some(20),
    };
    assert!(a.sync.pull(&link).await.unwrap().truncated);
    a.run(&[&b]).await;
    assert_eq!(150, a.there(0..150));
    b.run(&[&a]).await;
    assert_eq!((150, None), (b.there(0..150), a.run(&[&b]).await));
}

#[tokio::test]
async fn an_old_answer_does_not_widen_the_next_one() {
    let (a, b) = pair_of(204, true, false).await;
    b.remove(0..30);
    b.run(&[&a]).await;
    assert!(a.run(&[&b]).await.is_some());
    a.approve();
    b.remove(30..80);
    b.run(&[&a]).await;
    asks(&a.run(&[&b]).await, BlockKind::Deletions, BlockSide::Device, 50);
    // The first thirty come back, and go again after the second question.
    b.fill(0..30);
    b.run(&[&a]).await;
    asks(&a.run(&[&b]).await, BlockKind::Deletions, BlockSide::Device, 50);
    assert_eq!(30, a.there(0..30));
    b.remove(0..30);
    b.run(&[]).await;
    a.approve();
    asks(&a.run(&[&b]).await, BlockKind::Deletions, BlockSide::Device, 30);
    assert_eq!((30, 0), (a.there(0..30), a.there(30..80)));
}

#[tokio::test]
async fn a_run_cut_short_after_the_scan_still_holds_what_it_held() {
    let (a, b) = pair_of(204, true, true).await;
    b.remove(0..40);
    b.sync.scan().await.unwrap();
    b.fill(3..40);
    asks(&b.run(&[&a]).await, BlockKind::Deletions, BlockSide::Devices, 3);
    b.fill(0..3);
    assert_eq!(None, b.run(&[&a]).await);
    // Nothing is left of the question: one deletion later is none.
    b.remove(0..1);
    assert_eq!(None, b.run(&[&a]).await);
    assert_eq!(None, a.run(&[&b]).await);
    assert_eq!(203, a.there(0..204));
}

/// Files leave a folder during device sync only in the places the guard was put before. One more
/// place has to be judged first, and then be counted here.
#[test]
fn nothing_removes_files_past_the_guard() {
    let source = include_str!("../src/devices.rs");
    let places = |what: &str| source.matches(what).count();
    assert_eq!(
        4,
        places(".delete(key,"),
        "take (two), remove_unchanged, and what loses a conflict"
    );
    assert_eq!(3, places(".remove_empty_dir("), "take (two) and remove_unchanged");
    assert_eq!(1, places(".apply_scan("), "the scan");
    for other in ["fs.trash(", "fs.remove(", "fs.delete("] {
        assert_eq!(0, places(other), "{other}");
    }
}

/// The other device gives nothing for a while, from any point of what is read of it: the question, its
/// answer and how far it was read stay as they were, and go on when it gives its files again.
#[tokio::test]
async fn a_question_and_its_answer_outlive_a_hold_at_any_page() {
    let holds = [Hold::Conditions, Hold::Preview];
    let answers = [None, Some(Answer::Approve), Some(Answer::Restore)];
    // How much one pull reads, and which question for changes is the first to get nothing: whether the index is
    // still the same, the first page, a later one, and one that is only counted.
    let moments = [(None, 1), (None, 2), (None, 4), (Some(10), 3)];
    for (by, answer) in holds.into_iter().flat_map(|h| answers.map(|a| (h, a))) {
        for (limit, at) in moments {
            let what = format!("{by:?}, {answer:?}, {limit:?}, from question {at}");
            let (mut a, b) = pair_of(100, true, false).await;
            a.limit = limit;
            a.restart(None);
            b.remove(0..60);
            b.run(&[]).await;
            asks(&a.run(&[&b]).await, BlockKind::Deletions, BlockSide::Device, 60);
            match answer {
                Some(Answer::Approve) => a.approve(),
                Some(Answer::Restore) => a.restore(),
                None => {}
            }
            b.fill(100..130);
            b.run(&[]).await;
            let mark = || a.store.lock().peer_since("p", &b.id().to_string()).unwrap();
            let before = mark();
            let link = Meanwhile {
                link: a.link(&b),
                at: AtomicI64::new(at),
                then: Box::new(|| b.hold(by, true)),
                page: Some(10),
            };
            a.sync.scan().await.unwrap();
            // The run that is cut short, and the ones after it.
            for _ in 0..3 {
                assert!(a.sync.pull(&link).await.unwrap().waits_there, "{what}");
                match (a.settle(), answer) {
                    (open, None) => asks(&open, BlockKind::Deletions, BlockSide::Device, 60),
                    (open, Some(_)) => assert_eq!(None, open, "{what}"),
                }
                assert_eq!((100, 0), (a.there(0..100), a.there(100..130)), "{what}");
                assert_eq!(before, mark(), "{what}: read on from there");
            }
            b.hold(by, false);
            let open = a.run(&[&b]).await;
            let left = match answer {
                None => {
                    asks(&open, BlockKind::Deletions, BlockSide::Device, 60);
                    100
                }
                Some(Answer::Approve) => 40,
                Some(Answer::Restore) => 100,
            };
            assert_eq!(answer.is_none(), open.is_some(), "{what}");
            assert_eq!((left, 30), (a.there(0..100), a.there(100..130)), "{what}");
            b.run(&[&a]).await;
            let there = if answer == Some(Answer::Restore) { 100 } else { 40 };
            assert_eq!(there, b.there(0..100), "{what}");
        }
    }
}

/// What more is deleted there is counted before a part of it goes. A device that stops giving its list in the
/// middle of that has not said that there is no more.
#[tokio::test]
async fn deletions_that_could_not_all_be_counted_wait() {
    for by in [Hold::Conditions, Hold::Preview] {
        let (mut a, b) = pair_of(204, true, false).await;
        a.limit = Some(5);
        a.restart(None);
        b.remove(0..170);
        b.run(&[]).await;
        let link = Meanwhile {
            link: a.link(&b),
            at: AtomicI64::new(3),
            then: Box::new(|| b.hold(by, true)),
            page: Some(5),
        };
        a.sync.scan().await.unwrap();
        a.sync.pull(&link).await.unwrap();
        a.settle();
        assert_eq!(204, a.there(0..204), "{by:?}");
        b.hold(by, false);
        asks(&a.run(&[&b]).await, BlockKind::Deletions, BlockSide::Device, 170);
        assert_eq!(204, a.there(0..204), "{by:?}");
    }
}
