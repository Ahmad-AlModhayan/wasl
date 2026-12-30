//! A change in a folder synced with devices only starts a sync by itself, soon.

use super::*;
use std::time::Instant;

/// The daemon's own loops: the schedule with its watchers, and a sync when a device says a folder
/// changed there.
fn alive(n: &Node, timing: wasld::schedule::Timing) {
    tokio::spawn(wasld::schedule::run(n.daemon.clone(), timing));
    let (d, mut told) = (n.daemon.clone(), n.daemon.take_notifications().unwrap());
    tokio::spawn(async move {
        while let Some(id) = told.recv().await {
            let d = d.clone();
            tokio::spawn(async move { d.run(&id, Trigger::Instant).await });
        }
    });
}

/// How many files `n` last knew in folder `id`: what a sync of its own found there.
fn known(n: &Node, id: &str) -> usize {
    let index = n.daemon.store.lock().load_index(id).unwrap();
    index.map_or(0, |i| {
        i.entries
            .values()
            .filter(|e| !e.version.deleted && !e.version.is_dir)
            .count()
    })
}

fn files_in(root: &std::path::Path) -> usize {
    std::fs::read_dir(root).unwrap().count()
}

/// Waits until `there` and says how long that took.
async fn within(what: &str, wait: Duration, there: impl Fn() -> bool) -> Result<Duration, String> {
    let from = Instant::now();
    while !there() {
        if from.elapsed() > wait {
            return Err(format!("{what}: not within {wait:?}"));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(from.elapsed())
}

/// A folder `id` on both, with 100 files on A, shared and started.
fn fresh_folder(a: &Node, b: &Node, id: &str, share: u8) -> (PathBuf, PathBuf) {
    let roots = [a, b].map(|n| n.root.with_file_name(id));
    for (n, root) in [a, b].into_iter().zip(&roots) {
        std::fs::create_dir_all(root).unwrap();
        if std::ptr::eq(n, a) {
            for i in 0..100 {
                std::fs::write(root.join(format!("song {i:03}.mp3")), format!("{id} {i}")).unwrap();
            }
        }
        let mut pair = Pair::new(id, id, root.to_str().unwrap());
        pair.route = Route::Devices;
        let s = n.daemon.store.lock();
        s.create_pair(&pair).unwrap();
        s.set_share_id(id, &ShareId([share; 16]).to_hex()).unwrap();
    }
    let [ra, rb] = roots;
    (ra, rb)
}

/// Files deleted soon after a folder's first sync were not noticed for minutes, and both devices said
/// "up to date": the deletions of files right in the folder were taken for the sync's own. Twenty
/// folders at once, each with its first deletions at another moment after the first sync.
#[tokio::test(flavor = "multi_thread")]
async fn deletions_soon_after_the_first_sync_are_noticed_each_of_twenty_times() {
    let (a, b) = pair_up().await;
    alive(&a, Default::default());
    alive(&b, Default::default());
    let (a, b) = (Arc::new(a), Arc::new(b));
    let mut folders = tokio::task::JoinSet::new();
    for i in 0..20u8 {
        let (a, b) = (a.clone(), b.clone());
        folders.spawn(async move {
            let id = format!("f{i}");
            let (ra, rb) = fresh_folder(&a, &b, &id, 100 + i);
            for n in [&a, &b] {
                // Every deletion counts here, however many there are.
                let s = n.daemon.store.lock();
                let mut pair = s.get_pair(&id).unwrap().unwrap();
                pair.mass_delete_guard = false;
                s.update_pair(&pair).unwrap();
            }
            within(&format!("{id} on both"), Duration::from_secs(60), || {
                files_in(&rb) == 100 && known(&a, &id) == 100
            })
            .await?;
            // From right after the first sync to nearly ten seconds later.
            tokio::time::sleep(Duration::from_millis(500 * u64::from(i))).await;
            for (from, to) in [(0, 60), (60, 100)] {
                for n in from..to {
                    std::fs::remove_file(ra.join(format!("song {n:03}.mp3"))).unwrap();
                }
                within(
                    &format!("{id}: deletions {from} to {to} noticed on A"),
                    Duration::from_secs(25),
                    || known(&a, &id) == 100 - to,
                )
                .await?;
            }
            Ok::<_, String>(())
        });
    }
    let failed: Vec<String> = folders
        .join_all()
        .await
        .into_iter()
        .filter_map(Result::err)
        .collect();
    assert!(
        failed.is_empty(),
        "{} of 20 folders:\n{}",
        failed.len(),
        failed.join("\n")
    );
}

/// An event the watcher never gave: the folder is looked over a while after its last events, and what
/// differs from the last sync starts one.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_without_an_event_is_found_by_a_look_at_the_folder() {
    let (a, b) = pair_up().await;
    let timing = wasld::schedule::Timing {
        settle: Duration::from_millis(500),
        tick: Duration::from_millis(100),
        check: Duration::from_secs(2),
        ..Default::default()
    };
    alive(&a, timing);
    alive(&b, timing);
    let (_, rb) = fresh_folder(&a, &b, "quiet", 77);
    within("quiet on both", Duration::from_secs(30), || files_in(&rb) == 100)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    // The same as a file that changed unseen: the last sync left another size.
    let runs = || a.daemon.store.lock().runs(Some("quiet"), 100).unwrap().len();
    let before = runs();
    let changed = a.daemon.store.lock().connection().execute(
        "UPDATE device_index SET local_size = local_size + 1 WHERE pair_id = 'quiet' AND key = 'song 007.mp3'",
        [],
    );
    assert_eq!(1, changed.unwrap());
    assert!(a.daemon.engine.changed_since_last_sync("quiet").is_some());
    // Looks come 2, 4, 8 and 16 seconds apart, and the folder may have been at rest for a while.
    within("the look starts a sync", Duration::from_secs(40), || {
        runs() > before
    })
    .await
    .unwrap();
    within("which settles it", Duration::from_secs(10), || {
        a.daemon.engine.changed_since_last_sync("quiet").is_none()
    })
    .await
    .unwrap();
}

/// Files gone from here that wait for an answer differ from the last sync at every look. That starts one
/// more sync at most, not one after each look, and the question stays the one it was.
#[tokio::test(flavor = "multi_thread")]
async fn files_that_wait_for_an_answer_start_no_sync_after_sync() {
    let (a, b) = pair_up().await;
    let timing = wasld::schedule::Timing {
        settle: Duration::from_millis(500),
        tick: Duration::from_millis(100),
        check: Duration::from_secs(1),
        ..Default::default()
    };
    alive(&a, timing);
    alive(&b, timing);
    let (ra, rb) = fresh_folder(&a, &b, "asked", 78);
    within("asked on both", Duration::from_secs(30), || files_in(&rb) == 100)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    for n in 0..60 {
        std::fs::remove_file(ra.join(format!("song {n:03}.mp3"))).unwrap();
    }
    let id = || a.daemon.store.lock().shown_id("asked").unwrap();
    within("the question", Duration::from_secs(15), || id().is_some())
        .await
        .unwrap();
    // A last sync for the events that were still coming.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let runs = || a.daemon.store.lock().runs(Some("asked"), 100).unwrap().len();
    let differs = || a.daemon.engine.changed_since_last_sync("asked");
    let (asked, before, look) = (id(), runs(), differs());
    assert!(look.is_some());
    // Looks after 1, 2, 4 and 8 seconds.
    tokio::time::sleep(Duration::from_secs(18)).await;
    assert!(runs() <= before + 1, "{before} syncs, then {}", runs());
    assert_eq!((asked, look), (id(), differs()));
    assert_eq!((40, 100), (files_in(&ra), files_in(&rb)));
    // Meanwhile the folder goes on as any other: what is new here is there soon.
    std::fs::write(ra.join("new.mp3"), "new").unwrap();
    within("a new file", Duration::from_secs(10), || {
        rb.join("new.mp3").exists()
    })
    .await
    .unwrap();
    // The answer starts a sync by itself, and the other device follows: no look is due by now.
    tokio::time::sleep(Duration::from_secs(5)).await;
    let before = runs();
    a.daemon.engine.approve_once("asked").unwrap();
    within("the yes", Duration::from_secs(5), || files_in(&rb) == 41)
        .await
        .unwrap();
    assert!(runs() > before);
    assert_eq!(None, id());
}

/// A change waits for a device that is away when Sync now finds the folder gone. That is one failure: the
/// waiting change starts no second run that can only fail again (#233).
#[tokio::test(flavor = "multi_thread")]
async fn a_missing_folder_fails_once_when_a_change_waits() {
    let (a, b) = pair_up().await;
    let timing = wasld::schedule::Timing {
        settle: Duration::from_millis(500),
        tick: Duration::from_millis(100),
        ..Default::default()
    };
    let (ra, rb) = fresh_folder(&a, &b, "once", 79);
    a.daemon.run("once", Trigger::Manual).await;
    b.daemon.run("once", Trigger::Manual).await;
    within("once on both", Duration::from_secs(30), || files_in(&rb) == 100)
        .await
        .unwrap();
    // Only now: a run of its own on the way would have turned the first one away.
    alive(&a, timing);
    tokio::time::sleep(Duration::from_secs(2)).await;
    drop(b);
    // Its run looks for a device, finds none and waits for a minute with the change.
    std::fs::write(ra.join("new.mp3"), "new").unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;

    let away = ra.with_file_name("unplugged");
    std::fs::rename(&ra, &away).unwrap();
    let asked = a.daemon.run("once", Trigger::Manual).await;
    assert_eq!(RunStatus::Failed, asked.status, "{asked:?}");
    tokio::time::sleep(Duration::from_secs(2)).await;
    let runs = a.daemon.store.lock().runs(Some("once"), 100).unwrap();
    let failed: Vec<_> = runs.iter().filter(|r| r.status == RunStatus::Failed).collect();
    assert_eq!(1, failed.len(), "{failed:?}");
    // It is looked for all the same: once it is back it is no longer said to be gone.
    std::fs::rename(&away, &ra).unwrap();
    let kind = || {
        a.daemon
            .store
            .lock()
            .get_pair("once")
            .unwrap()
            .unwrap()
            .status
            .last_error_kind
    };
    within("it is back", Duration::from_secs(10), || {
        kind() != Some(wasl_proto::ErrorKind::FolderMissing)
    })
    .await
    .unwrap();
}
