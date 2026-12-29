//! A run stopped at every point of the apply path, then run again: nothing a person owns is lost,
//! locally or on the fake Drive. One command: `cargo test -p wasl-engine --test killpoints`.

mod common;

use common::kill::{Step, for_each_kill_point, for_each_kill_point_in};
use common::{World, map};
use std::sync::Arc;
use wasl_core::{RunStatus, SyncMode};
use wasl_engine::fault::{FaultPlan, Point};

/// A synced `a.txt` whose Drive copy then changed: the next run downloads over the local file.
fn replace_download() -> World {
    let w = World::new();
    w.write("a.txt", "old");
    futures_block(w.sync());
    w.put_drive("a.txt", "new");
    w
}

fn futures_block<T>(f: impl std::future::Future<Output = T>) -> T {
    tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(f))
}

#[tokio::test(flavor = "multi_thread")]
async fn the_harness_reports_a_known_loss_at_the_point_it_happens() {
    // A scenario that does the unsafe thing on purpose: removes the file before the new one is in
    // place, with a point in between (what executor.rs did before the install was made safe).
    fn make() -> World {
        let w = World::new();
        w.write("a.txt", "mine");
        w
    }
    fn unsafe_swap<'a>(w: &'a World, plan: Arc<FaultPlan>) -> Step<'a> {
        Box::pin(async move {
            plan.pass(Point::AfterStage).ok();
            if plan.pass(Point::AfterFlush).is_err() {
                return;
            }
            w.remove("a.txt");
            if plan.pass(Point::AfterBin).is_err() {
                return;
            }
            w.write("a.txt", "theirs");
            plan.pass(Point::AfterRename).ok();
        })
    }
    let mut lost_at = Vec::new();
    for_each_kill_point_in(make, unsafe_swap, |seen| {
        let lost = seen.lost_locally(|_| vec!["mine".into(), "theirs".into()]);
        if !lost.is_empty() {
            lost_at.push((seen.index, seen.point, lost));
        }
    })
    .await;
    assert_eq!(
        vec![(2, Point::AfterBin, vec!["a.txt".to_owned()])],
        lost_at,
        "the file is lost exactly between the removal and the new file"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_download_over_a_file_never_leaves_the_path_empty() {
    for_each_kill_point(replace_download, |seen| {
        let at = format!("{:?}", seen.point);
        // At the stop itself, before any second run: the path holds the old or the new file.
        let at_stop = seen.local_at_stop.get("a.txt");
        assert!(
            matches!(at_stop.map(String::as_str), Some("old" | "new")),
            "{at}: at the stop the path held {at_stop:?}"
        );
        assert_eq!(RunStatus::Success, seen.status, "{at}");
        assert_eq!(
            Some(&"new".to_owned()),
            seen.local.get("a.txt"),
            "{at}: {:?}",
            seen.local
        );
        assert_eq!(map(&[("a.txt", "new")]), seen.drive, "{at}");
        assert!(
            seen.trashed.is_empty(),
            "{at}: trashed on Drive: {:?}",
            seen.trashed
        );
        // The old content is in the bin by the end wherever the run stopped after the copy was
        // made, and every file in the bin folder is indexed (an unindexed one would never expire).
        // A stop before the swap leaves an indexed copy of a file still in place, and the next
        // run copies it again.
        assert!(seen.binned <= 2, "{at}");
        assert_eq!(
            seen.bin_contents.len(),
            seen.binned,
            "{at}: a file in the bin folder is not in the index"
        );
        if matches!(
            seen.point,
            Point::AfterBin | Point::AfterRename | Point::BeforeRecord
        ) {
            assert!(
                seen.bin_contents.contains(&"old".to_owned()),
                "{at}: the old content is not in the bin: {:?}",
                seen.bin_contents
            );
        }
    })
    .await;
}

/// wasl#11, the other download site: a Google Doc exported again over its earlier export.
#[tokio::test(flavor = "multi_thread")]
async fn an_export_over_an_export_never_leaves_the_path_empty() {
    fn make() -> World {
        let w = World::new();
        w.drive.put_google_doc("Sync/Plan", wasl_core::docs::GOOGLE_DOC);
        futures_block(w.sync());
        // The doc changes on Drive: the next run exports it over the file from the first run.
        w.clock.advance(10_000);
        w.drive.put_file("Sync/Plan", b"edited");
        w
    }
    for_each_kill_point(make, |seen| {
        let at = format!("{:?}", seen.point);
        let name = "Plan.docx";
        assert!(
            seen.local_at_stop.contains_key(name),
            "{at}: at the stop the path was empty: {:?}",
            seen.local_at_stop
        );
        assert_eq!(RunStatus::Success, seen.status, "{at}");
        assert!(seen.local.contains_key(name), "{at}: {:?}", seen.local);
        assert!(
            seen.trashed.is_empty(),
            "{at}: trashed on Drive: {:?}",
            seen.trashed
        );
        assert_eq!(
            seen.bin_contents.len(),
            seen.binned,
            "{at}: an unindexed file in the bin"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn move_mode_keeps_the_downloaded_file_whatever_the_stop() {
    fn make() -> World {
        let w = World::with(|p| p.method = SyncMode::DownloadThenDelete, None);
        w.put_drive("a.txt", "from drive");
        w
    }
    for_each_kill_point(make, |seen| {
        let at = format!("{:?}", seen.point);
        assert_eq!(
            Some(&"from drive".to_owned()),
            seen.local.get("a.txt"),
            "{at}: {:?}",
            seen.local
        );
        // Once Drive's bin has the file, the restart must not bring it back. (A stop before that,
        // with the file installed but not yet recorded, is adopted on the restart and Drive keeps
        // its copy: a known gap, tracked apart from this change.)
        let trashed_already = matches!(seen.point, Point::AfterRemoteTrash | Point::AfterRowRemoved);
        assert!(
            !trashed_already || !seen.drive.contains_key("a.txt"),
            "{at}: still live on Drive: {:?}",
            seen.drive
        );
    })
    .await;
}

/// Files that stay (so a deletion is not "everything") plus `a.txt`, synced; then `a.txt` goes
/// away on Drive.
fn delete_local() -> World {
    let w = World::new();
    w.write("a.txt", "mine");
    for n in ["k1.txt", "k2.txt", "k3.txt", "k4.txt"] {
        w.write(n, "kept");
    }
    futures_block(w.sync());
    w.drive.trash_path("Sync/a.txt");
    w
}

#[tokio::test(flavor = "multi_thread")]
async fn a_local_delete_never_loses_the_content() {
    for_each_kill_point(delete_local, |seen| {
        let at = format!("{:?}", seen.point);
        let kept_somewhere = seen.local.get("a.txt").is_some_and(|c| c == "mine")
            || seen.bin_contents.contains(&"mine".to_owned());
        assert!(kept_somewhere, "{at}: neither on the device nor in the bin");
        for n in ["k1.txt", "k2.txt", "k3.txt", "k4.txt"] {
            assert_eq!(Some(&"kept".to_owned()), seen.local.get(n), "{at}");
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn upload_then_delete_never_loses_the_content() {
    fn make() -> World {
        let w = World::with(|p| p.method = SyncMode::UploadThenDelete, None);
        w.write("a.txt", "mine");
        w
    }
    for_each_kill_point(make, |seen| {
        let at = format!("{:?}", seen.point);
        let on_drive = seen.drive.get("a.txt").is_some_and(|c| c == "mine");
        let on_device = seen.local.get("a.txt").is_some_and(|c| c == "mine");
        assert!(on_drive || on_device, "{at}: not on Drive and not on the device");
    })
    .await;
}

/// wasl#41: a rename made on Drive is followed on the device through the apply layer, so its steps
/// are kill points like any other change to a local file.
#[tokio::test(flavor = "multi_thread")]
async fn a_rename_followed_from_drive_never_loses_the_file() {
    fn make() -> World {
        let w = World::new();
        w.write("a.txt", "mine");
        futures_block(w.sync());
        w.clock.advance(10_000);
        assert!(w.drive.move_path("Sync/a.txt", "Sync/b.txt"));
        w
    }
    for_each_kill_point(make, |seen| {
        let at = format!("{:?}", seen.point);
        assert_eq!(
            vec![&"mine".to_owned()],
            seen.local_at_stop.values().collect::<Vec<_>>(),
            "{at}: at the stop the file was not under exactly one name: {:?}",
            seen.local_at_stop
        );
        assert_eq!(RunStatus::Success, seen.status, "{at}");
        assert_eq!(map(&[("b.txt", "mine")]), seen.local, "{at}");
        assert_eq!(map(&[("b.txt", "mine")]), seen.drive, "{at}");
        assert!(seen.trashed.is_empty(), "{at}: {:?}", seen.trashed);
        assert_eq!(0, seen.binned, "{at}: a rename bins nothing");
    })
    .await;
}

/// A folder trashed on Drive while the device added a file in it is made again there. Stopped
/// anywhere in that run, and with the old folder back from Drive's bin before the next one, the
/// device's file stays here and the restored one stays on Drive.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_restored_after_a_stop_while_it_was_made_again_loses_nothing() {
    static OLD: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
    fn make() -> World {
        let w = World::new();
        w.write("D/a.txt", "a");
        w.write("other.txt", "o");
        futures_block(w.sync());
        *OLD.lock().unwrap() = w.drive.id_of("Sync/D").unwrap();
        w.write("D/new.txt", "only here");
        assert!(w.drive.trash_path("Sync/D"));
        w
    }
    fn stopped_then_restored(w: &World, _plan: Arc<FaultPlan>) -> Step<'_> {
        Box::pin(async move {
            w.sync().await;
            assert!(w.drive.restore(&OLD.lock().unwrap(), true));
        })
    }
    for_each_kill_point_in(make, stopped_then_restored, |seen| {
        let at = format!("{:?}", seen.point);
        assert_eq!(RunStatus::Success, seen.status, "{at}");
        let here = seen.local.get("D/new.txt").map(String::as_str);
        assert_eq!(Some("only here"), here, "{at}: {:?}", seen.local);
        let there = seen.drive.get("D/a.txt").map(String::as_str);
        assert_eq!(Some("a"), there, "{at}: {:?}", seen.drive);
    })
    .await;
}

/// A Google Doc exported next to a device file a rule ignores: wherever the run stops, that file
/// keeps its name and content.
#[tokio::test(flavor = "multi_thread")]
async fn an_export_next_to_an_ignored_file_never_touches_it() {
    fn make() -> World {
        let w = World::new();
        w.write(".waslignore", "*.docx\n");
        w.write("Plan.docx", "mine, ignored");
        futures_block(w.sync());
        w.drive.put_google_doc("Sync/Plan", wasl_core::docs::GOOGLE_DOC);
        w
    }
    for_each_kill_point(make, |seen| {
        let at = format!("{:?}", seen.point);
        assert_eq!(RunStatus::Success, seen.status, "{at}");
        for files in [&seen.local_at_stop, &seen.local] {
            let mine = files.get("Plan.docx").map(String::as_str);
            assert_eq!(Some("mine, ignored"), mine, "{at}: {files:?}");
        }
        assert_eq!(0, seen.binned, "{at}");
        assert!(seen.trashed.is_empty(), "{at}: {:?}", seen.trashed);
    })
    .await;
}

/// Two Google Docs that would take the same name, next to a real file: wherever the run stops, the
/// real file is untouched on both sides and the exports stay apart.
#[tokio::test(flavor = "multi_thread")]
async fn two_exports_in_one_run_never_touch_the_real_file() {
    fn make() -> World {
        let w = World::new();
        // One at a time, so every run passes the points in the counted order.
        w.engine.store().lock().set_setting("concurrency", "1").unwrap();
        w.write("Report.docx", "real");
        futures_block(w.sync());
        for title in ["Report", "Report (Google Doc)"] {
            w.drive
                .put_google_doc(&format!("Sync/{title}"), wasl_core::docs::GOOGLE_DOC);
        }
        w
    }
    for_each_kill_point(make, |seen| {
        let at = format!("{:?}", seen.point);
        assert_eq!(RunStatus::Success, seen.status, "{at}");
        for files in [&seen.local_at_stop, &seen.local, &seen.drive] {
            assert_eq!(Some("real"), files.get("Report.docx").map(String::as_str), "{at}");
        }
        let store = seen.world.engine.store().lock();
        let rows = store.load_baseline(&seen.world.pair_id).unwrap();
        assert_ne!(
            rows["Report"].local_rel, rows["Report (Google Doc)"].local_rel,
            "{at}"
        );
        assert_eq!(0, seen.binned, "{at}");
        assert!(seen.trashed.is_empty(), "{at}: {:?}", seen.trashed);
    })
    .await;
}

/// `a.txt` and the empty folder `D` go to Drive's bin and are back out of it after a run was stopped
/// anywhere in deleting them here: nobody deleted them on this device, so they stay on Drive (#99).
#[tokio::test(flavor = "multi_thread")]
async fn what_is_restored_on_drive_after_a_stop_never_goes_to_drives_bin() {
    static OLD: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    fn make() -> World {
        let w = World::new();
        w.write("a.txt", "mine");
        w.write("o.txt", "other");
        std::fs::create_dir(w.path("D")).unwrap();
        futures_block(w.sync());
        *OLD.lock().unwrap() = ["Sync/a.txt", "Sync/D"].map(|p| w.drive.id_of(p).unwrap()).into();
        assert!(w.drive.trash_path("Sync/a.txt") && w.drive.trash_path("Sync/D"));
        w
    }
    fn stopped_then_restored(w: &World, _plan: Arc<FaultPlan>) -> Step<'_> {
        Box::pin(async move {
            w.sync().await;
            for id in OLD.lock().unwrap().iter() {
                assert!(w.drive.restore(id, false));
            }
        })
    }
    for_each_kill_point_in(make, stopped_then_restored, |seen| {
        let at = format!("{} {:?}", seen.index, seen.point);
        assert_eq!(RunStatus::Success, seen.status, "{at}");
        assert_eq!(map(&[("a.txt", "mine"), ("o.txt", "other")]), seen.drive, "{at}");
        assert_eq!(seen.drive, seen.local, "{at}");
        assert!(
            seen.world.drive.id_of("Sync/D").is_some(),
            "{at}: D is gone from Drive"
        );
        assert!(seen.world.path("D").is_dir(), "{at}: D is gone here");

        // Deleted here by a person after all, they go on Drive too.
        seen.world.remove("a.txt");
        std::fs::remove_dir(seen.world.path("D")).unwrap();
        assert_eq!(
            RunStatus::Success,
            futures_block(seen.world.sync()).status,
            "{at}"
        );
        assert_eq!(map(&[("o.txt", "other")]), seen.world.drive_files(), "{at}");
        assert_eq!(None, seen.world.drive.id_of("Sync/D"), "{at}: D stays deleted");
        assert!(!seen.world.path("D").exists(), "{at}: D came back");
    })
    .await;
}

/// A run stopped anywhere while it exports a Google file never makes the export a file of its own:
/// it is not uploaded, there is one of it, and a real file with its name is as it was (#101).
#[tokio::test(flavor = "multi_thread")]
async fn an_export_a_stop_left_behind_is_never_uploaded() {
    fn make(real: bool) -> World {
        let w = World::new();
        w.write("other.txt", "o");
        if real {
            w.write("Report.docx", "real");
        }
        futures_block(w.sync());
        w.drive.put_google_doc("Sync/Report", wasl_core::docs::GOOGLE_DOC);
        w
    }
    for real in [false, true] {
        let mut on_drive = map(&[("other.txt", "o")]);
        if real {
            on_drive.insert("Report.docx".into(), "real".into());
        }
        for_each_kill_point(
            move || make(real),
            |seen| {
                let at = format!("real: {real}, {} {:?}", seen.index, seen.point);
                for _ in 0..2 {
                    assert_eq!(
                        RunStatus::Success,
                        futures_block(seen.world.sync()).status,
                        "{at}"
                    );
                }
                let mut drive = seen.world.drive_files();
                drive.remove("Report");
                assert_eq!(on_drive, drive, "{at}");
                let mut here = seen.world.local_files();
                here.retain(|_, c| !c.starts_with("export of"));
                assert_eq!(on_drive, here, "{at}");
                assert_eq!(
                    on_drive.len() + 1,
                    seen.world.local_files().len(),
                    "{at}: {:?}",
                    seen.world.local_files()
                );
                assert_eq!(0, seen.binned, "{at}");
            },
        )
        .await;
    }
}

/// The same stop, and the person saves a file of their own where the export was or was about to be:
/// it is a real file, and syncs.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_saved_where_a_stopped_export_was_going_is_synced() {
    fn make() -> World {
        let w = World::new();
        w.write("other.txt", "o");
        futures_block(w.sync());
        w.drive.put_google_doc("Sync/Report", wasl_core::docs::GOOGLE_DOC);
        w
    }
    fn stopped_then_saved(w: &World, plan: Arc<FaultPlan>) -> Step<'_> {
        Box::pin(async move {
            w.sync().await;
            // Not in the run that only counts: its export is finished.
            if plan.is_dead() {
                w.write("Report.docx", "my own words");
            }
        })
    }
    for_each_kill_point_in(make, stopped_then_saved, |seen| {
        let at = format!("{} {:?}", seen.index, seen.point);
        for files in [&seen.local, &seen.drive] {
            assert_eq!(
                Some("my own words"),
                files.get("Report.docx").map(String::as_str),
                "{at}: {files:?}"
            );
        }
        let beside = seen.local.get("Report (Google Doc).docx");
        assert!(beside.is_some_and(|c| c.starts_with("export of")), "{at}");
    })
    .await;
}

/// The same with a disk that goes on listing the export as empty, though all of it is there (#214).
#[tokio::test(flavor = "multi_thread")]
async fn an_export_a_stop_left_behind_and_listed_as_empty_is_never_uploaded() {
    fn make() -> World {
        let w = World::new();
        let lists = Arc::new(common::SlowOpens::default());
        *lists.listed_empty.lock().unwrap() = vec!["Report.docx".into()];
        *w.env.slow_opens.lock().unwrap() = Some(lists);
        w.write("other.txt", "o");
        futures_block(w.sync());
        w.drive.put_google_doc("Sync/Report", wasl_core::docs::GOOGLE_DOC);
        w
    }
    let mut points = Vec::new();
    for_each_kill_point(make, |seen| {
        points.push(seen.point);
        let at = format!("{} {:?}", seen.index, seen.point);
        let lists = seen.world.env.slow_opens.lock().unwrap().clone().unwrap();
        for listed_right in [false, true] {
            if listed_right {
                lists.listed_empty.lock().unwrap().clear();
            }
            let r = futures_block(seen.world.sync());
            assert_eq!(RunStatus::Success, r.status, "{at}: {:?}", r.message);
            assert_eq!(0, r.summary.unwrap().exports, "{at}: right: {listed_right}");
            let mut drive = seen.world.drive_files();
            drive.remove("Report");
            assert_eq!(map(&[("other.txt", "o")]), drive, "{at}");
            assert_eq!(
                2,
                seen.world.local_files().len(),
                "{at}: {:?}",
                seen.world.local_files()
            );
        }
        assert_eq!(0, seen.binned, "{at}");
    })
    .await;
    assert!(points.contains(&Point::AfterRename) && points.contains(&Point::BeforeRecord));
}

/// Drive's `a.txt` (`id`) goes, and the file here with it to the recycle bin; then it is back on both.
fn binned_before(w: &World, id: &str) {
    assert!(w.drive.trash_path("Sync/a.txt"));
    futures_block(w.sync());
    assert_eq!(None, w.read("a.txt"));
    assert!(w.drive.restore(id, false));
    futures_block(w.sync());
    assert_eq!(Some("mine"), w.read("a.txt").as_deref());
    assert_eq!(1, w.engine.store().lock().bin_entries(None).unwrap().len());
    w.clock.advance(60_000);
}

/// A run stopped before it removed a file here that was gone on Drive. The file is restored on Drive,
/// and the person edited or renamed the one here meanwhile: that change counts, also where Drive wins a
/// conflict, as Drive has only what was synced. So it is when the recycle bin has the file from an
/// earlier deletion (#228).
#[tokio::test(flavor = "multi_thread")]
async fn a_change_here_after_a_stop_is_not_replaced_by_what_drive_restored() {
    static OLD: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
    fn make(older: bool) -> World {
        let w = World::with(
            |p| p.conflict_policy = wasl_core::ConflictPolicy::RemoteWins,
            None,
        );
        w.write("a.txt", "mine");
        w.write("o.txt", "other");
        futures_block(w.sync());
        *OLD.lock().unwrap() = w.drive.id_of("Sync/a.txt").unwrap();
        if older {
            binned_before(&w, &OLD.lock().unwrap());
        }
        assert!(w.drive.trash_path("Sync/a.txt"));
        w
    }
    fn edited(w: &World, _: Arc<FaultPlan>) -> Step<'_> {
        Box::pin(async move {
            w.sync().await;
            if w.read("a.txt").is_some() {
                w.write("a.txt", "edited here");
            }
            assert!(w.drive.restore(&OLD.lock().unwrap(), false));
        })
    }
    fn renamed(w: &World, _: Arc<FaultPlan>) -> Step<'_> {
        Box::pin(async move {
            w.sync().await;
            if w.read("a.txt").is_some() {
                std::fs::rename(w.path("a.txt"), w.path("b.txt")).unwrap();
            }
            assert!(w.drive.restore(&OLD.lock().unwrap(), false));
        })
    }
    let mut before = 0;
    let mut check = |seen: &common::kill::Seen, name: &str, content: &str| {
        let at = format!("{} {:?}", seen.index, seen.point);
        assert_eq!(RunStatus::Success, seen.status, "{at}");
        let still_here = seen.local_at_stop.contains_key(name);
        before += usize::from(still_here);
        let all = match still_here {
            true => map(&[(name, content), ("o.txt", "other")]),
            false => map(&[("a.txt", "mine"), ("o.txt", "other")]),
        };
        assert_eq!(all, seen.local, "{at}");
        assert_eq!(all, seen.drive, "{at}");
    };
    for older in [false, true] {
        for_each_kill_point_in(
            move || make(older),
            edited,
            |seen| check(seen, "a.txt", "edited here"),
        )
        .await;
        for_each_kill_point_in(move || make(older), renamed, |seen| check(seen, "b.txt", "mine")).await;
    }
    assert_eq!(4, before, "one stop of each before the file went");
}

/// A run is stopped once the file here is in the bin. The file is restored on Drive, and a copy of it
/// with the same time is here under another name: nobody renamed the first, so it stays on Drive,
/// also with an earlier deletion of it in the recycle bin.
#[tokio::test(flavor = "multi_thread")]
async fn a_copy_here_is_not_taken_for_a_rename_of_what_a_stopped_run_removed() {
    static OLD: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
    fn make(older: bool) -> World {
        let w = World::new();
        w.write("a.txt", "mine");
        w.write("o.txt", "other");
        futures_block(w.sync());
        *OLD.lock().unwrap() = w.drive.id_of("Sync/a.txt").unwrap();
        if older {
            binned_before(&w, &OLD.lock().unwrap());
        }
        assert!(w.drive.trash_path("Sync/a.txt"));
        w
    }
    fn stopped(w: &World, _: Arc<FaultPlan>) -> Step<'_> {
        Box::pin(async move {
            let time = std::fs::metadata(w.path("a.txt")).unwrap().modified().unwrap();
            w.sync().await;
            // Brought back from somewhere else after the stop.
            w.write("copy.txt", "mine");
            let copy = std::fs::File::options()
                .write(true)
                .open(w.path("copy.txt"))
                .unwrap();
            copy.set_modified(time).unwrap();
            assert!(w.drive.restore(&OLD.lock().unwrap(), false));
        })
    }
    let check = |seen: &common::kill::Seen| {
        let at = format!("{} {:?}", seen.index, seen.point);
        assert_eq!(RunStatus::Success, seen.status, "{at}");
        for files in [&seen.local, &seen.drive] {
            assert_eq!(
                Some("mine"),
                files.get("a.txt").map(String::as_str),
                "{at}: {files:?}"
            );
            assert_eq!(Some("mine"), files.get("copy.txt").map(String::as_str), "{at}");
        }
        assert!(seen.trashed.is_empty(), "{at}: {:?}", seen.trashed);
    };
    for older in [false, true] {
        for_each_kill_point_in(move || make(older), stopped, check).await;
    }
}

/// A file restored on another device takes the name of this device's old export. A run stopped anywhere
/// here, and the runs after it, leave the file on both sides.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_never_costs_a_file_that_took_an_old_exports_name() {
    fn make(edited_there: bool) -> World {
        let a = World::new();
        a.write("other.txt", "o");
        a.drive.put_google_doc("Sync/Report", wasl_core::docs::GOOGLE_DOC);
        let b = a.another_device(None);
        futures_block(a.sync_from_preview());
        futures_block(b.sync_from_preview());
        let id = a.drive.id_of("Sync/Report").unwrap();
        futures_block(wasl_engine::Remote::delete_permanently(&*a.drive, &id)).unwrap();
        // The other device's copy becomes a file of the person's own.
        a.engine
            .store()
            .lock()
            .remove_baseline(&a.pair_id, "Report")
            .unwrap();
        if edited_there {
            a.write("Report.docx", "an edit");
        }
        futures_block(a.sync());
        assert!(b.drive_files().contains_key("Report.docx"));
        b
    }
    for edited_there in [false, true] {
        for_each_kill_point(
            move || make(edited_there),
            |seen| {
                let at = format!("edited: {edited_there}, {} {:?}", seen.index, seen.point);
                for _ in 0..2 {
                    let r = futures_block(seen.world.sync());
                    assert_eq!(RunStatus::Success, r.status, "{at}");
                }
                let restored = &seen.drive_before["Report.docx"];
                for files in [seen.world.local_files(), seen.world.drive_files()] {
                    assert_eq!(Some(restored), files.get("Report.docx"), "{at}: {files:?}");
                }
            },
        )
        .await;
    }
}

/// A Google Doc is gone and a real file has its export's name on Drive, in the same case or another. A run
/// stopped anywhere as that file takes the export's place leaves the one file on both sides (#229).
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_while_a_real_file_replaces_an_old_export_leaves_no_copy() {
    fn make(name: &str) -> World {
        let w = World::new();
        *w.env.folding.lock().unwrap() = Some(common::Folding {
            android: false,
            cannot_tell: false,
        });
        w.write("other.txt", "o");
        w.drive.put_google_doc("Sync/Report", wasl_core::docs::GOOGLE_DOC);
        futures_block(w.sync_from_preview());
        assert!(w.drive.trash_path("Sync/Report"));
        w.put_drive(name, "real");
        w
    }
    for name in ["Report.docx", "REPORT.DOCX"] {
        for_each_kill_point(
            move || make(name),
            |seen| {
                let at = format!("{name}, {} {:?}", seen.index, seen.point);
                let all = map(&[("other.txt", "o"), (name, "real")]);
                for _ in 0..2 {
                    let r = futures_block(seen.world.sync());
                    assert_eq!(RunStatus::Success, r.status, "{at}: {:?}", r.message);
                    assert_eq!(all, seen.world.drive_files(), "{at}");
                    assert_eq!(all, seen.world.local_files(), "{at}");
                }
                let rows = seen.world.engine.store().lock();
                let rows = rows.load_baseline(&seen.world.pair_id).unwrap();
                assert!(rows.values().all(|b| b.export_mime.is_none()), "{at}: {rows:?}");
            },
        )
        .await;
    }
}

/// A Google file's folder gets another name on Drive. A run stopped anywhere while the export follows
/// leaves one export, and none on Drive.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_while_an_export_follows_its_google_file_leaves_one() {
    fn make() -> World {
        let w = World::new();
        w.write("other.txt", "o");
        w.drive
            .put_google_doc("Sync/Old/One", wasl_core::docs::GOOGLE_DOC);
        futures_block(w.sync_from_preview());
        assert!(w.drive.move_path("Sync/Old", "Sync/New"));
        w
    }
    for_each_kill_point(make, |seen| {
        let at = format!("{} {:?}", seen.index, seen.point);
        for _ in 0..2 {
            let r = futures_block(seen.world.sync());
            assert_eq!(RunStatus::Success, r.status, "{at}");
        }
        let names = |files: std::collections::BTreeMap<String, String>| files.into_keys().collect::<Vec<_>>();
        assert_eq!(
            vec!["New/One.docx", "other.txt"],
            names(seen.world.local_files()),
            "{at}"
        );
        assert_eq!(
            vec!["New/One", "other.txt"],
            names(seen.world.drive_files()),
            "{at}"
        );
    })
    .await;
}
