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

/// The newest run's files, as `ACTION path (bytes)` with where each came from.
fn files(n: &Node) -> Vec<String> {
    let s = n.daemon.store.lock();
    let run = s.runs(Some("p"), 1).unwrap().remove(0);
    let events = s.run_events(&run.id).unwrap();
    listed(&events)
}

fn listed(events: &[wasl_store::RunEvent]) -> Vec<String> {
    let of = |what: &str, v: &Option<String>| v.as_ref().map_or(String::new(), |v| format!(", {what} {v}"));
    let file = |e: &&wasl_store::RunEvent| ["ADDED", "CHANGED", "MOVED", "REMOVED"].contains(&&*e.action);
    events
        .iter()
        .filter(file)
        .map(|e| {
            assert_eq!(wasl_store::EventLevel::Info, e.level);
            let (was, by) = (of("was", &e.moved_from), of("from", &e.from_device));
            format!(
                "{} {} ({}{was}{by})",
                e.action,
                e.key.as_deref().unwrap(),
                e.bytes
            )
        })
        .collect()
}

/// #211: the history named no file a sync between devices changed.
#[tokio::test(flavor = "multi_thread")]
async fn a_devices_run_lists_the_files_behind_its_counts() {
    let (a, b) = (node("Laptop"), node("Desktop"));
    put(&a, "one.txt", "one");
    put(&a, "sub/two.txt", "two");
    join(&a, &b).await;
    a.daemon.run("p", Trigger::Manual).await;
    assert!(files(&a).is_empty(), "the first look at a folder is no change");
    b.daemon.run("p", Trigger::Manual).await;
    assert_eq!(
        [
            "ADDED one.txt (3, from Laptop)",
            "ADDED sub/two.txt (3, from Laptop)"
        ],
        *files(&b)
    );
    rounds(&a, &b).await;
    assert!(files(&a).is_empty() && files(&b).is_empty(), "nothing changed");

    put(&a, "one.txt", "one, edited");
    put(&a, "three.txt", "three");
    std::fs::create_dir(a.root.join("new")).unwrap();
    a.daemon.run("p", Trigger::Manual).await;
    assert_eq!(["CHANGED one.txt (11)", "ADDED three.txt (5)"], *files(&a));
    b.daemon.run("p", Trigger::Manual).await;
    assert_eq!(
        [
            "CHANGED one.txt (11, from Laptop)",
            "ADDED three.txt (5, from Laptop)"
        ],
        *files(&b)
    );
    rounds(&a, &b).await;

    std::fs::rename(a.root.join("three.txt"), a.root.join("Three.txt")).unwrap();
    std::fs::remove_file(a.root.join("one.txt")).unwrap();
    a.daemon.run("p", Trigger::Manual).await;
    assert_eq!(
        ["MOVED Three.txt (5, was three.txt)", "REMOVED one.txt (0)"],
        *files(&a)
    );
    b.daemon.run("p", Trigger::Manual).await;
    assert_eq!(
        [
            "MOVED Three.txt (5, was three.txt, from Laptop)",
            "REMOVED one.txt (0, from Laptop)"
        ],
        *files(&b)
    );

    // #219: it was a deletion and a new file on the others.
    rounds(&a, &b).await;
    std::fs::rename(a.root.join("Three.txt"), a.root.join("sub/3.txt")).unwrap();
    a.daemon.run("p", Trigger::Manual).await;
    assert_eq!(["MOVED sub/3.txt (5, was Three.txt)"], *files(&a));
    b.daemon.run("p", Trigger::Manual).await;
    assert_eq!(["MOVED sub/3.txt (5, was Three.txt, from Laptop)"], *files(&b));

    // Every run's list is what its counts say; folders are only counted.
    let mut folders_here = 0;
    for n in [&a, &b] {
        let s = n.daemon.store.lock();
        for run in s.runs(Some("p"), 1000).unwrap() {
            let events = s.run_events(&run.id).unwrap();
            // An app that shares its log without file names shows the message.
            for e in &events {
                assert!(
                    ["Added", "Changed", "Moved", "Removed"].contains(&&*e.message),
                    "{e:?}"
                );
            }
            let count = |here: bool, actions: &[&str]| {
                let these = events.iter().filter(|e| actions.contains(&&*e.action));
                these.filter(|e| e.from_device.is_none() == here).count() as u32
            };
            let st = &run.stats;
            assert_eq!(0, st.files_unlisted);
            assert_eq!(st.downloaded, count(false, &["ADDED", "CHANGED"]), "{run:?}");
            assert_eq!(st.deleted_local, count(false, &["REMOVED"]), "{run:?}");
            assert_eq!(st.renamed, count(false, &["MOVED"]), "{run:?}");
            folders_here += st.changed_here - count(true, &["ADDED", "CHANGED", "MOVED", "REMOVED"]);
        }
    }
    assert_eq!(1, folders_here, "the folder made on the laptop");
}

/// #219: whoever tidied up on one device read on the others that the files were deleted.
#[tokio::test(flavor = "multi_thread")]
async fn files_moved_on_another_device_are_one_row_each() {
    let (a, b) = (node("Laptop"), node("Desktop"));
    for i in 0..300 {
        put(&a, &format!("photos/{}/{i}.jpg", i % 7), &format!("photo {i}"));
    }
    for name in ["one/cover.jpg", "two/cover.jpg"] {
        put(&a, &format!("photos/{name}"), "the same cover");
    }
    put(&a, "empty.txt", "");
    put(&a, "draft.txt", "first words");
    put(&a, "gone.txt", "12345");
    join(&a, &b).await;
    rounds(&a, &b).await;
    let before = sum(&b);

    std::fs::rename(a.root.join("photos"), a.root.join("pictures")).unwrap();
    std::fs::rename(a.root.join("empty.txt"), a.root.join("nothing.txt")).unwrap();
    std::fs::remove_file(a.root.join("draft.txt")).unwrap();
    put(&a, "final.txt", "other words");
    std::fs::remove_file(a.root.join("gone.txt")).unwrap();
    put(&a, "came.txt", "54321");
    a.daemon.run("p", Trigger::Manual).await;
    b.daemon.run("p", Trigger::Manual).await;

    let (moved, rest): (Vec<String>, Vec<String>) =
        files(&b).into_iter().partition(|f| f.starts_with("MOVED"));
    assert_eq!(302, moved.len());
    for f in ["0/7.jpg (7", "one/cover.jpg (14", "two/cover.jpg (14"] {
        let (path, _) = f.split_once(" (").unwrap();
        let row = format!("MOVED pictures/{f}, was photos/{path}, from Laptop)");
        assert!(moved.contains(&row), "{row}");
    }
    assert_eq!(
        [
            "ADDED came.txt (5, from Laptop)",
            "REMOVED draft.txt (0, from Laptop)",
            "REMOVED empty.txt (0, from Laptop)",
            "ADDED final.txt (11, from Laptop)",
            "REMOVED gone.txt (0, from Laptop)",
            "ADDED nothing.txt (0, from Laptop)",
        ],
        *rest
    );
    let run = b.daemon.store.lock().runs(Some("p"), 1).unwrap().remove(0);
    let st = &run.stats;
    assert_eq!(302, st.renamed);
    assert_eq!(3, st.downloaded);
    assert_eq!(16, st.bytes_down, "only what is new was sent");
    // The folders that went are deletions, as before; they have no line.
    let folders = 10;
    assert_eq!(3 + folders, st.deleted_local);
    assert_eq!(before.renamed + 302, sum(&b).renamed);

    // The old names' copies are in the bin, and one can be put back beside the moved file.
    let entry = {
        let s = b.daemon.store.lock();
        let all = s.bin_entries(Some("p")).unwrap();
        all.into_iter().find(|e| e.entry.key == "photos/0/7.jpg").unwrap()
    };
    let r = b
        .daemon
        .engine
        .restore_bin_entries(&[entry.entry.id])
        .await
        .unwrap();
    assert_eq!((1, 0), (r.restored.len(), r.failed.len()));
    rounds(&b, &a).await;
    for n in [&a, &b] {
        for path in ["photos/0/7.jpg", "pictures/0/7.jpg"] {
            assert_eq!("photo 7", std::fs::read_to_string(n.root.join(path)).unwrap());
        }
        assert!(!n.root.join("photos/1").exists());
    }
}

/// Moved over another file: that one's old content is in the bin, and the row is as on the device that
/// made the move.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_moved_over_another_is_one_row_on_both_devices() {
    let (a, b) = (node("Laptop"), node("Desktop"));
    put(&a, "new.txt", "the new text");
    put(&a, "old.txt", "the old");
    join(&a, &b).await;
    rounds(&a, &b).await;
    std::fs::rename(a.root.join("new.txt"), a.root.join("old.txt")).unwrap();
    a.daemon.run("p", Trigger::Manual).await;
    assert_eq!(["MOVED old.txt (12, was new.txt)"], *files(&a));
    b.daemon.run("p", Trigger::Manual).await;
    assert_eq!(["MOVED old.txt (12, was new.txt, from Laptop)"], *files(&b));
    let run = b.daemon.store.lock().runs(Some("p"), 1).unwrap().remove(0);
    assert_eq!(
        (1, 0, 0),
        (run.stats.renamed, run.stats.downloaded, run.stats.deleted_local)
    );
    assert_eq!(2, b.daemon.store.lock().bin_entries(Some("p")).unwrap().len());

    // Files that take each other's names: only one name is gone.
    for i in 1..=3 {
        put(&a, &format!("{i}.txt"), &format!("number {i}"));
    }
    rounds(&a, &b).await;
    for i in (1..=3).rev() {
        std::fs::rename(
            a.root.join(format!("{i}.txt")),
            a.root.join(format!("{}.txt", i + 1)),
        )
        .unwrap();
    }
    a.daemon.run("p", Trigger::Manual).await;
    b.daemon.run("p", Trigger::Manual).await;
    let there = [
        "MOVED 2.txt (8, was 1.txt)",
        "CHANGED 3.txt (8)",
        "ADDED 4.txt (8)",
    ];
    assert_eq!(there, *files(&a));
    assert_eq!(there.map(|f| f.replace(')', ", from Laptop)")), *files(&b));
}

/// Both versions are in the folder: that line names the file, and no other one does.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_kept_twice_is_not_listed_again() {
    let (a, b) = (node("Laptop"), node("Desktop"));
    put(&a, "one.txt", "one");
    join(&a, &b).await;
    rounds(&a, &b).await;
    put(&a, "one.txt", "one, of the laptop");
    put(&b, "one.txt", "one, of the desktop!");
    rounds(&a, &b).await;
    let mut kept = 0;
    for n in [&a, &b] {
        let s = n.daemon.store.lock();
        for run in s.runs(Some("p"), 1000).unwrap() {
            let events = s.run_events(&run.id).unwrap();
            if events.iter().any(|e| e.action == "KEPT_BOTH") {
                kept += 1;
                assert_eq!(1, events.len(), "{events:?}");
            }
        }
    }
    assert!(kept > 0);
}

/// What is beyond the limit is only counted.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_lists_only_so_many_files_and_says_how_many_more() {
    let a = node("Solo");
    a.daemon.run("p", Trigger::Instant).await;
    let more = wasl_engine::MAX_LISTED_FILES + 7;
    for i in 0..more {
        put(&a, &format!("d{}/{i}.txt", i % 9), &i.to_string());
    }
    a.daemon.run("p", Trigger::Instant).await;
    assert_eq!(wasl_engine::MAX_LISTED_FILES, files(&a).len());
    let stats = sum(&a);
    let last = a.daemon.store.lock().runs(Some("p"), 1).unwrap().remove(0);
    assert_eq!(
        (more as u32 + 9, 7),
        (stats.changed_here, last.stats.files_unlisted)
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
    // They are here as they were, in a version made here for the others.
    let back = files(&b);
    assert_eq!(25, back.len(), "{back:?}");
    assert!(back.contains(&"CHANGED f3.txt (6)".to_owned()), "{back:?}");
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
    assert_eq!(["CHANGED one.txt (11)"], *files(&a));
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
