//! The mass-delete guard between devices: a sync that would delete many files, or empty a folder,
//! asks once, wherever the files went missing.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use wasl_core::{Action, BlockKind, BlockSide, PlanSummary, Route};
use wasl_engine::fault::FaultPlan;
use wasl_engine::{Clock, DeviceService, DeviceSync, PullReport, settle_stop};
use wasl_fs::{LocalFs, StdFs};
use wasl_net::{DeviceId, DeviceKey, LocalLink, PeerLink, PeerService, ShareId};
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
    _dir: tempfile::TempDir,
}

fn dev(n: u8, guard: bool) -> Dev {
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
    let fs: Arc<dyn LocalFs> = Arc::new(StdFs::new(&root, &bin));
    let key = DeviceKey::from_seed(&[n; 32]);
    let clock = Arc::new(TestClock(AtomicI64::new(1_800_000_000_000)));
    let open = fs.clone();
    let service = Arc::new(DeviceService::new(
        store.clone(),
        move |_| Ok(open.clone()),
        |_, _, _| {},
    ));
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
        self.settle(!others.is_empty())
    }

    fn settle(&self, pulled: bool) -> Option<PlanSummary> {
        let (here, _) = self.sync.stop_here().unwrap();
        let s = self.store.lock();
        s.change_device_holds("p", |h| {
            h.here = here;
            h.next_run &= !pulled;
        })
        .unwrap();
        let open = settle_stop(&s, &self.pair, &PlanSummary::default(), 1).unwrap();
        let st = s.get_pair("p").unwrap().unwrap().status;
        assert_eq!(open.is_some(), st.pending_approval);
        assert_eq!(open.is_some(), s.blocked_plan("p").unwrap().is_some());
        open
    }

    fn approve(&self) {
        self.store.lock().set_approve_once("p").unwrap();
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
