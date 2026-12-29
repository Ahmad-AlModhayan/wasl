//! What a run's history counts, so that a run that changed something can be told from one that
//! changed nothing.

use super::*;
use wasl_store::{Answer, RunStats};

/// The counts of every run of the folder so far, added up: each change counts once in all.
fn sum(n: &Node) -> RunStats {
    let runs = n.daemon.store.lock().runs(Some("p"), 1000).unwrap();
    let mut all = RunStats::default();
    for s in runs.iter().map(|r| &r.stats) {
        all.downloaded += s.downloaded;
        all.deleted_local += s.deleted_local;
        all.renamed += s.renamed;
        all.folders += s.folders;
        all.changed_here += s.changed_here;
    }
    all
}

async fn rounds(a: &Node, b: &Node) {
    for n in [a, b, a, b] {
        n.daemon.run("p", Trigger::Manual).await;
    }
}

fn put(n: &Node, rel: &str, text: &str) {
    let file = n.root.join(rel);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, text).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_devices_run_counts_what_changed_here_and_what_it_brought() {
    let (a, b) = (node("Laptop"), node("Desktop"));
    put(&a, "one.txt", "one");
    put(&a, "sub/two.txt", "two");
    join(&a, &b).await;
    rounds(&a, &b).await;
    assert!(b.root.join("sub/two.txt").exists());
    assert_eq!(0, sum(&a).changed_here, "the first look at a folder is no change");
    assert_eq!((2, 1), (sum(&b).downloaded, sum(&b).folders));

    put(&a, "one.txt", "one, edited");
    put(&a, "three.txt", "three");
    std::fs::create_dir(a.root.join("new")).unwrap();
    rounds(&a, &b).await;
    assert_eq!(3, sum(&a).changed_here);
    assert_eq!((4, 2), (sum(&b).downloaded, sum(&b).folders));

    // Only the spelling changes: the other device renames its file instead of fetching it.
    std::fs::rename(a.root.join("three.txt"), a.root.join("Three.txt")).unwrap();
    rounds(&a, &b).await;
    assert_eq!(4, sum(&a).changed_here, "a move counts once");
    assert_eq!((4, 1), (sum(&b).downloaded, sum(&b).renamed));

    std::fs::remove_file(a.root.join("one.txt")).unwrap();
    rounds(&a, &b).await;
    assert_eq!(5, sum(&a).changed_here);
    assert_eq!(1, sum(&b).deleted_local);

    let before = (sum(&a), sum(&b));
    rounds(&a, &b).await;
    assert_eq!(before, (sum(&a), sum(&b)), "nothing changed");
    assert_eq!(
        0,
        sum(&b).changed_here,
        "what was brought is not a change made here"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn files_sent_back_after_another_device_deleted_them_are_counted() {
    let (a, b) = (node("Laptop"), node("Desktop"));
    for i in 0..30 {
        put(&a, &format!("f{i}.txt"), &format!("file {i}"));
    }
    // A deletes without asking, so the question is B's.
    let mut pair = a.daemon.store.lock().get_pair("p").unwrap().unwrap();
    pair.mass_delete_guard = false;
    a.daemon.store.lock().update_pair(&pair).unwrap();
    join(&a, &b).await;
    rounds(&a, &b).await;
    for i in 0..25 {
        std::fs::remove_file(a.root.join(format!("f{i}.txt"))).unwrap();
    }
    a.daemon.run("p", Trigger::Manual).await;
    let asked = b.daemon.run("p", Trigger::Manual).await;
    assert_eq!(RunStatus::Blocked, asked.status, "{:?}", asked.message);
    b.daemon
        .store
        .lock()
        .answer_device_holds("p", Answer::Restore)
        .unwrap();
    b.daemon.run("p", Trigger::Manual).await;
    assert_eq!(25, sum(&b).changed_here);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_also_on_drive_leaves_its_changes_to_the_drive_run() {
    let (a, b) = (node("Laptop"), node("Desktop"));
    join(&a, &b).await;
    // A Drive folder added to it: the Drive side waits for its first preview, so a run's row is the
    // devices' own.
    {
        let store = a.daemon.store.lock();
        let mut pair = store.get_pair("p").unwrap().unwrap();
        pair.route = Route::DriveAndDevices;
        pair.account_id = Some("acc".into());
        pair.drive_folder_id = Some("folder".into());
        store.add_drive(&pair).unwrap();
        assert!(store.get_pair("p").unwrap().unwrap().status.only_drive_waits());
    }
    rounds(&a, &b).await;
    put(&a, "one.txt", "one");
    rounds(&a, &b).await;
    assert!(b.root.join("one.txt").exists());
    assert!(!a.daemon.store.lock().runs(Some("p"), 10).unwrap().is_empty());
    assert_eq!(0, sum(&a).changed_here);
}

/// With the other device off, the run that records a change is the only one that can count it.
#[tokio::test(flavor = "multi_thread")]
async fn changes_recorded_with_no_device_to_sync_with_are_counted_once() {
    let a = node("Solo");
    let rows = || a.daemon.store.lock().runs(Some("p"), 10).unwrap();
    put(&a, "one.txt", "one");
    a.daemon.run("p", Trigger::Instant).await;
    assert!(rows().is_empty(), "the first look at a folder is no change");

    put(&a, "one.txt", "one, edited");
    let r = a.daemon.run("p", Trigger::Instant).await;
    assert_eq!(RunStatus::Skipped, r.status, "{:?}", r.message);
    let notable = a.daemon.store.lock().notable_runs(Some("p"), 10).unwrap();
    assert_eq!(1, notable.len(), "{notable:?}");
    assert_eq!(1, notable[0].stats.changed_here);
    assert_eq!(RunStatus::Skipped, notable[0].status);
    assert_eq!(Some(wasl_devices::NO_PEER), notable[0].message.as_deref());
    // The folder's own status is as a run that found nobody leaves it.
    let status = a.daemon.store.lock().get_pair("p").unwrap().unwrap().status;
    assert_eq!((None, None), (status.last_status, status.last_run_at));

    a.daemon.run("p", Trigger::Instant).await;
    a.daemon.run("p", Trigger::Manual).await;
    assert_eq!(1, rows().len(), "nothing new, so nothing to say");
}

/// #204: only the English end of the run's note said that files were left for the next run.
#[tokio::test(flavor = "multi_thread")]
async fn a_devices_run_counts_what_it_leaves_for_the_next_one() {
    let (a, b) = (node("Laptop"), node("Desktop"));
    put(&a, "one.txt", "one");
    join(&a, &b).await;
    rounds(&a, &b).await;
    let newest = |n: &Node| n.daemon.store.lock().runs(Some("p"), 1).unwrap().remove(0);
    let last = newest(&b);
    assert_eq!(
        (RunStatus::Success, 0),
        (last.status, last.stats.waiting),
        "{last:?}"
    );

    // It knows of two more, and they are gone from the other device before they are fetched.
    put(&a, "two.txt", "two");
    put(&a, "three.txt", "three");
    a.daemon.run("p", Trigger::Manual).await;
    for name in ["two.txt", "three.txt"] {
        std::fs::remove_file(a.root.join(name)).unwrap();
    }
    b.daemon.run("p", Trigger::Manual).await;
    let last = newest(&b);
    assert_eq!(
        (RunStatus::Success, 2),
        (last.status, last.stats.waiting),
        "{last:?}"
    );

    put(&a, "two.txt", "two");
    put(&a, "three.txt", "three");
    rounds(&a, &b).await;
    let last = newest(&b);
    assert!(b.root.join("three.txt").exists());
    assert_eq!(
        (RunStatus::Success, 0),
        (last.status, last.stats.waiting),
        "{last:?}"
    );
}
