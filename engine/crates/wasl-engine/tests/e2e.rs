//! Whole runs against a real folder and the in-memory Drive.

mod common;

use common::{DAY, Damaging, Folding, PAIR, Saving, Slow, SlowOpens, World, map};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use wasl_core::conditions::{Blocker, Conditions, DeviceState};
use wasl_core::docs::GOOGLE_DOC;
use wasl_core::{BlockKind, ConflictPolicy, DocsFormat, ErrorKind, RunStatus, SyncMode};
use wasl_drive::DriveError;
use wasl_engine::{EngineConfig, HOLD_MESSAGE, MAX_LOCAL_VERSIONS, Op, STALLED, Trigger};
use wasl_proto::{VersionRef, VersionSource};
use wasl_store::BinSide;

// ---------------------------------------------------------------- first sync and convergence

#[tokio::test]
async fn first_sync_merges_both_sides_and_the_next_run_is_quiet() {
    let w = World::new();
    w.write("a.txt", "local a");
    w.write("docs/b.txt", "local b");
    w.put_drive("c.txt", "drive c");
    w.put_drive("pics/d.jpg", "drive d");

    // Both sides have files and nothing was synced before: the first sync stops to ask (FR-F2).
    let first = w.sync().await;
    assert_eq!(RunStatus::Blocked, first.status);
    assert_eq!(Some(BlockKind::FirstMerge), first.summary.unwrap().blocked_kind);
    assert!(
        !w.drive_files().contains_key("a.txt"),
        "nothing moved before the decision"
    );

    let run = w.sync_from_preview().await;
    assert_eq!(RunStatus::Success, run.status, "{:?}", run.message);
    let expected = map(&[
        ("a.txt", "local a"),
        ("docs/b.txt", "local b"),
        ("c.txt", "drive c"),
        ("pics/d.jpg", "drive d"),
    ]);
    assert_eq!(expected, w.local_files());
    assert_eq!(expected, w.drive_files());

    let again = w.sync().await;
    assert_eq!(RunStatus::Success, again.status);
    let s = again.summary.unwrap();
    assert!(s.is_empty(), "{s:?}");
    assert_eq!(4, s.unchanged);
    assert!(!w.pair().status.approve_once, "the approval was used up");
}

#[tokio::test]
async fn a_pair_held_for_its_preview_waits_until_started_from_it() {
    let w = World::with(|p| p.status.hold_for_preview = true, None);
    w.write("a.txt", "a");
    let held = w.sync().await;
    assert_eq!(
        (RunStatus::Skipped, Some(HOLD_MESSAGE.to_owned())),
        (held.status, held.message)
    );
    assert!(w.drive_files().is_empty());
    let preview = w.engine.preview(&w.pair_id).await.unwrap();
    assert_eq!(1, preview.plan.summary.uploads, "the preview shows the upload");
    assert!(w.drive_files().is_empty(), "previewing changes nothing");
    assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
    assert_eq!(map(&[("a.txt", "a")]), w.drive_files());
    assert!(!w.pair().status.hold_for_preview);
}

// ---------------------------------------------------------------- edits and the bin

#[tokio::test]
async fn edits_flow_both_ways_and_overwritten_versions_go_to_the_bin() {
    let w = World::new();
    w.write("a.txt", "v1");
    assert_eq!(RunStatus::Success, w.sync().await.status);
    let id = w.drive.id_of("Sync/a.txt").unwrap();

    w.write("a.txt", "v2 from device");
    assert_eq!(RunStatus::Success, w.sync().await.status);
    assert_eq!(
        Some(id.clone()),
        w.drive.id_of("Sync/a.txt"),
        "same Drive file, new version"
    );
    assert_eq!("v2 from device", w.drive_files()["a.txt"]);

    w.put_drive("a.txt", "v3 from drive");
    assert_eq!(RunStatus::Success, w.sync().await.status);
    assert_eq!(Some("v3 from drive".into()), w.read("a.txt"));

    // The device copy that Drive's version replaced is in the bin, and restores byte for byte.
    let bin = w.engine.store().lock().bin_entries(Some(&w.pair_id)).unwrap();
    assert_eq!(1, bin.len());
    assert_eq!(
        (BinSide::Local, "OVERWRITTEN"),
        (bin[0].entry.side, bin[0].entry.reason.as_str())
    );
    w.remove("a.txt");
    w.engine.restore_from_bin(&bin[0].entry.id).await.unwrap();
    assert_eq!(Some("v2 from device".into()), w.read("a.txt"));
    assert!(w.engine.store().lock().bin_entries(None).unwrap().is_empty());
}

#[tokio::test]
async fn a_rename_on_drive_is_a_rename_here_not_a_download() {
    let w = World::new();
    w.write("old/report.txt", "content");
    w.write("same-folder.txt", "two");
    w.write("edited-here.txt", "three");
    assert_eq!(RunStatus::Success, w.sync().await.status);
    let downloads = w.drive.calls("Download");

    w.drive
        .move_path("Sync/old/report.txt", "Sync/new/place/report-final.txt");
    w.drive.move_path("Sync/same-folder.txt", "Sync/renamed.txt");
    // Edited on the device before the rename arrives: not followed, the planner decides.
    w.drive
        .move_path("Sync/edited-here.txt", "Sync/edited-renamed.txt");
    std::thread::sleep(Duration::from_millis(20));
    w.write("edited-here.txt", "three, changed here");

    let run = w.sync().await;
    assert_eq!(RunStatus::Success, run.status, "{:?}", run.message);
    assert_eq!(Some("content".into()), w.read("new/place/report-final.txt"));
    assert_eq!(None, w.read("old/report.txt"));
    assert_eq!(Some("two".into()), w.read("renamed.txt"));
    // Followed, not downloaded and binned: nothing of either went to the bin.
    let bin = w.engine.store().lock().bin_entries(Some(&w.pair_id)).unwrap();
    assert!(
        bin.iter()
            .all(|b| b.entry.key != "old/report.txt" && b.entry.key != "same-folder.txt"),
        "{bin:?}"
    );
    assert_eq!(
        downloads + 1,
        w.drive.calls("Download"),
        "only the file edited here is fetched under its new name"
    );
    assert_eq!(w.local_files(), w.drive_files());
    let again = w.sync().await;
    assert!(again.summary.unwrap().is_empty());
}

#[tokio::test]
async fn a_rename_into_an_ignored_folder_or_on_an_upload_pair_is_not_followed() {
    let w = World::new();
    w.write(".waslignore", "private/\n");
    w.write("doc.txt", "d");
    assert_eq!(RunStatus::Success, w.sync().await.status);
    w.drive.move_path("Sync/doc.txt", "Sync/private/doc.txt");
    w.sync().await;
    // Moved out of what syncs: it leaves the device through the bin, never into the ignored
    // folder.
    assert_eq!(
        None,
        w.read("private/doc.txt"),
        "never renamed into an ignored folder"
    );
    let bin = w.engine.store().lock().bin_entries(Some(&w.pair_id)).unwrap();
    assert!(bin.iter().any(|b| b.entry.key == "doc.txt"), "{bin:?}");

    let up = World::with(|p| p.method = SyncMode::UploadOnly, None);
    up.write("keep.txt", "k");
    assert_eq!(RunStatus::Success, up.sync().await.status);
    up.drive.move_path("Sync/keep.txt", "Sync/moved.txt");
    up.sync().await;
    assert_eq!(
        Some("k".into()),
        up.read("keep.txt"),
        "Drive never rearranges an upload pair"
    );
}

#[tokio::test]
async fn deletions_propagate_to_the_bins_on_both_sides_and_restore() {
    let w = World::new();
    w.write("keep.txt", "k");
    w.write("gone-local.txt", "l");
    w.write("gone-drive.txt", "d");
    assert_eq!(RunStatus::Success, w.sync().await.status);

    w.remove("gone-local.txt");
    w.drive.trash_path("Sync/gone-drive.txt");
    let run = w.sync().await;
    assert_eq!(RunStatus::Success, run.status, "{:?}", run.message);
    assert_eq!(map(&[("keep.txt", "k")]), w.local_files());
    assert_eq!(map(&[("keep.txt", "k")]), w.drive_files());

    let bin = w.engine.store().lock().bin_entries(Some(&w.pair_id)).unwrap();
    let side_of = |name: &str| bin.iter().find(|b| b.entry.key == name).map(|b| b.entry.side);
    assert_eq!(
        Some(BinSide::Drive),
        side_of("gone-local.txt"),
        "deleted on the device → Drive's bin"
    );
    assert_eq!(
        Some(BinSide::Local),
        side_of("gone-drive.txt"),
        "deleted on Drive → the device's bin"
    );

    for b in &bin {
        w.engine.restore_from_bin(&b.entry.id).await.unwrap();
    }
    assert_eq!(Some("d".into()), w.read("gone-drive.txt"));
    assert_eq!(Some(&"l".to_owned()), w.drive_files().get("gone-local.txt"));
}

/// Restoring a deleted folder brings back the files deleted with it, not an empty folder
/// (E2E 2026-10: 50 files had to be restored one by one).
#[tokio::test]
async fn restoring_a_deleted_folder_restores_what_was_deleted_with_it() {
    let w = World::new();
    w.write("design/a.txt", "a");
    w.write("design/fonts/b.woff2", "b");
    w.write("other.txt", "o");
    w.sync().await;
    std::fs::remove_dir_all(w.path("design")).unwrap();
    let run = w.sync().await;
    assert_eq!(RunStatus::Success, run.status, "{:?}", run.message);
    assert_eq!(map(&[("other.txt", "o")]), w.drive_files());

    let bin = w.engine.store().lock().bin_entries(Some(&w.pair_id)).unwrap();
    let folder = bin
        .iter()
        .find(|b| b.entry.key == "design")
        .expect("the folder is in the bin");
    let r = w
        .engine
        .restore_bin_entries(std::slice::from_ref(&folder.entry.id))
        .await
        .unwrap();
    assert!(r.failed.is_empty(), "{:?}", r.failed);
    assert_eq!(
        map(&[
            ("design/a.txt", "a"),
            ("design/fonts/b.woff2", "b"),
            ("other.txt", "o")
        ]),
        w.drive_files()
    );
}

#[tokio::test]
async fn bin_retention_setting_decides_when_local_entries_expire() {
    let w = World::new();
    w.write("a.txt", "v0");
    w.sync().await;
    w.put_drive("a.txt", "v1");
    assert_eq!(RunStatus::Success, w.sync().await.status);
    let keep = |days: &str| {
        w.engine
            .store()
            .lock()
            .set_setting("bin_retention_days", days)
            .unwrap()
    };

    // Longer than the default 30 days: still there on day 31, gone on day 91.
    keep("90");
    w.clock.advance(31 * DAY);
    assert_eq!(0, w.engine.purge_expired_bin().await.unwrap());
    w.clock.advance(60 * DAY);
    assert_eq!(1, w.engine.purge_expired_bin().await.unwrap());

    // Shorter than the default: gone on day 8.
    w.put_drive("a.txt", "v2");
    assert_eq!(RunStatus::Success, w.sync().await.status);
    keep("7");
    w.clock.advance(8 * DAY);
    assert_eq!(1, w.engine.purge_expired_bin().await.unwrap());
}

#[tokio::test]
async fn an_unusable_bin_retention_value_keeps_the_default() {
    for value in ["0", "soon", "-7"] {
        let w = World::new();
        w.engine
            .store()
            .lock()
            .set_setting("bin_retention_days", value)
            .unwrap();
        w.write("a.txt", "v0");
        w.sync().await;
        w.put_drive("a.txt", "v1");
        assert_eq!(RunStatus::Success, w.sync().await.status);

        w.clock.advance(29 * DAY);
        assert_eq!(0, w.engine.purge_expired_bin().await.unwrap(), "{value}");
        w.clock.advance(2 * DAY);
        assert_eq!(1, w.engine.purge_expired_bin().await.unwrap(), "{value}");
    }
}

#[tokio::test]
async fn local_versions_kept_setting_decides_how_many_stay() {
    for (value, kept) in [("7", 7), ("1", 1), ("0", 5), ("many", 5)] {
        let w = World::new();
        w.engine
            .store()
            .lock()
            .set_setting("local_versions_kept", value)
            .unwrap();
        w.write("a.txt", "v0");
        w.sync().await;
        for v in 1..=9 {
            w.put_drive("a.txt", &format!("v{v}"));
            assert_eq!(RunStatus::Success, w.sync().await.status);
        }
        let stored = w.engine.store().lock().bin_versions(&w.pair_id, "a.txt").unwrap();
        assert_eq!(kept, stored.len(), "{value}");
        assert_eq!(kept, std::fs::read_dir(&w.env.bin).unwrap().count(), "{value}");
    }
}

#[tokio::test]
async fn a_deleted_file_is_not_pushed_out_of_the_bin_by_later_versions() {
    let w = World::new();
    w.engine
        .store()
        .lock()
        .set_setting("local_versions_kept", "1")
        .unwrap();
    w.write("a.txt", "deleted original");
    // A second file, so that deleting a.txt is not the deletion of the whole folder.
    w.write("b.txt", "stays");
    w.sync().await;
    assert!(w.drive.trash_path("Sync/a.txt"));
    assert_eq!(RunStatus::Success, w.sync().await.status);
    assert_eq!(None, w.read("a.txt"));
    w.put_drive("a.txt", "v1");
    w.sync().await;
    w.put_drive("a.txt", "v2");
    assert_eq!(RunStatus::Success, w.sync().await.status);
    let reasons: Vec<String> = w
        .engine
        .store()
        .lock()
        .bin_versions(&w.pair_id, "a.txt")
        .unwrap()
        .into_iter()
        .map(|b| b.entry.reason)
        .collect();
    assert_eq!(2, reasons.len(), "{reasons:?}");
    assert!(reasons.iter().any(|r| r == "DELETED"), "{reasons:?}");
}

/// A download that can't be swapped in must not cost the one earlier version kept.
#[cfg(windows)]
#[tokio::test]
async fn a_failed_overwrite_keeps_the_earlier_version() {
    use std::os::windows::fs::OpenOptionsExt;
    let w = World::new();
    w.engine
        .store()
        .lock()
        .set_setting("local_versions_kept", "1")
        .unwrap();
    w.write("a.txt", "v0");
    w.sync().await;
    w.put_drive("a.txt", "v1");
    w.sync().await;
    // Shared for reading only: the file can be copied to the bin but not replaced.
    let held = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(w.path("a.txt"))
        .unwrap();
    w.put_drive("a.txt", "v2");
    assert_ne!(RunStatus::Success, w.sync().await.status);
    drop(held);
    assert_eq!(
        1,
        w.engine
            .store()
            .lock()
            .bin_versions(&w.pair_id, "a.txt")
            .unwrap()
            .len()
    );
}

fn keep_one_version(w: &World) {
    w.engine
        .store()
        .lock()
        .set_setting("local_versions_kept", "1")
        .unwrap();
}

/// Contents of the local bin, sorted.
fn bin_contents(w: &World) -> Vec<String> {
    let mut all: Vec<String> = std::fs::read_dir(&w.env.bin)
        .unwrap()
        .map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap())
        .collect();
    all.sort();
    all
}

/// A phone folder can't copy to the bin: the old file moves there first, then the swap.
#[tokio::test]
async fn a_failed_overwrite_where_the_bin_cannot_copy_keeps_the_earlier_version() {
    let w = World::new();
    *w.env.folding.lock().unwrap() = Some(Folding {
        android: false,
        cannot_tell: false,
    });
    w.engine
        .store()
        .lock()
        .set_setting("local_versions_kept", "1")
        .unwrap();
    w.write("a.txt", "v0");
    w.sync().await;
    w.put_drive("a.txt", "v1");
    assert_eq!(RunStatus::Success, w.sync().await.status);

    w.env.failing_swaps.store(true, Ordering::SeqCst);
    w.put_drive("a.txt", "v2");
    assert_ne!(RunStatus::Success, w.sync().await.status);
    assert_eq!(vec!["v0", "v1"], bin_contents(&w));
}

/// A Google file exported under a new name replaces the old export, which goes to the bin first.
#[tokio::test]
async fn a_failed_export_under_a_new_name_keeps_the_earlier_version() {
    let w = World::new();
    *w.env.folding.lock().unwrap() = Some(Folding {
        android: false,
        cannot_tell: false,
    });
    w.engine
        .store()
        .lock()
        .set_setting("local_versions_kept", "1")
        .unwrap();
    w.drive.put_google_doc("Sync/Report", GOOGLE_DOC);
    assert_eq!(RunStatus::Success, w.sync().await.status);
    w.set_pair(|p| p.docs_format = DocsFormat::Pdf);
    assert_eq!(RunStatus::Success, w.sync().await.status);
    assert_eq!(1, bin_contents(&w).len(), "the .docx export");

    w.env.failing_swaps.store(true, Ordering::SeqCst);
    w.set_pair(|p| p.docs_format = DocsFormat::Office);
    assert_ne!(RunStatus::Success, w.sync().await.status);
    assert_eq!(2, bin_contents(&w).len(), "both exports");
}

#[tokio::test]
async fn a_setting_too_large_to_read_means_the_largest_not_the_default() {
    // One past the largest number each reader holds, and far past it.
    for days in ["9223372036854775808", "99999999999999999999"] {
        let w = World::new();
        w.engine
            .store()
            .lock()
            .set_setting("bin_retention_days", days)
            .unwrap();
        w.write("a.txt", "v0");
        w.sync().await;
        w.put_drive("a.txt", "v1");
        assert_eq!(RunStatus::Success, w.sync().await.status);
        w.clock.advance(31 * DAY);
        assert_eq!(0, w.engine.purge_expired_bin().await.unwrap(), "{days}");
    }
    for kept in ["4294967296", "99999999999999999999"] {
        let w = World::new();
        w.engine
            .store()
            .lock()
            .set_setting("local_versions_kept", kept)
            .unwrap();
        w.write("a.txt", "v0");
        w.sync().await;
        for v in 1..=8 {
            w.put_drive("a.txt", &format!("v{v}"));
            assert_eq!(RunStatus::Success, w.sync().await.status);
        }
        assert_eq!(8, bin_contents(&w).len(), "{kept}");
    }
}

/// The losing side of a conflict exists nowhere else, so only its retention time removes it.
#[tokio::test]
async fn an_edit_that_lost_a_conflict_is_not_pushed_out_of_the_bin_by_later_versions() {
    let w = World::with(|p| p.conflict_policy = ConflictPolicy::RemoteWins, None);
    w.engine
        .store()
        .lock()
        .set_setting("local_versions_kept", "1")
        .unwrap();
    w.write("a.txt", "base");
    w.sync().await;
    w.write("a.txt", "only on this device");
    w.put_drive("a.txt", "v1");
    assert_eq!(RunStatus::Success, w.sync().await.status);
    for v in 2..=3 {
        w.put_drive("a.txt", &format!("v{v}"));
        assert_eq!(RunStatus::Success, w.sync().await.status);
    }
    assert_eq!(vec!["only on this device", "v2"], bin_contents(&w));

    // The file's history still offers it, beside the one ordinary version kept.
    let versions = w.engine.file_versions(&w.pair_id, "a.txt").await.unwrap();
    let local: Vec<VersionSource> = versions
        .entries
        .iter()
        .filter(|v| matches!(v.version, VersionRef::Local { .. }))
        .map(|v| v.source)
        .collect();
    assert_eq!(2, local.len(), "{local:?}");
    assert!(local.contains(&VersionSource::Conflict), "{local:?}");

    w.clock.advance(31 * DAY);
    assert_eq!(2, w.engine.purge_expired_bin().await.unwrap());
}

/// A mirror replaces an edit that was never synced: it exists only in the bin.
#[tokio::test]
async fn an_edit_a_mirror_replaced_is_not_pushed_out_of_the_bin_by_later_versions() {
    let w = World::with(|p| p.method = SyncMode::DownloadMirror, None);
    keep_one_version(&w);
    w.put_drive("a.txt", "v0");
    assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
    w.write("a.txt", "only on this device");
    for v in 1..=3 {
        w.put_drive("a.txt", &format!("v{v}"));
        assert_eq!(RunStatus::Success, w.sync().await.status);
    }
    assert_eq!(Some("v3".to_owned()), w.read("a.txt"));
    assert_eq!(vec!["only on this device", "v2"], bin_contents(&w));

    w.clock.advance(31 * DAY);
    assert_eq!(2, w.engine.purge_expired_bin().await.unwrap());
}

/// A pair that only downloads leaves the edit alone at first: syncs run between the edit and
/// Drive's next version.
#[tokio::test]
async fn an_edit_a_download_only_pair_replaced_later_is_not_pushed_out_of_the_bin() {
    // A size of its own, and the size of what was synced.
    for edit in ["only on this device", "v9"] {
        let w = World::with(|p| p.method = SyncMode::DownloadOnly, None);
        keep_one_version(&w);
        w.put_drive("a.txt", "v0");
        assert_eq!(RunStatus::Success, w.sync().await.status);
        w.write("a.txt", edit);
        for _ in 0..2 {
            assert_eq!(RunStatus::Success, w.sync().await.status);
            assert_eq!(Some(edit.to_owned()), w.read("a.txt"));
        }
        for v in 1..=3 {
            w.put_drive("a.txt", &format!("v{v}"));
            assert_eq!(RunStatus::Success, w.sync().await.status);
        }
        let mut expected = vec![edit, "v2"];
        expected.sort();
        assert_eq!(expected, bin_contents(&w));
    }
}

/// Earlier versions recorded the edit itself as what was synced; the pair may mirror since.
#[tokio::test]
async fn an_edit_an_earlier_version_recorded_as_synced_is_not_pushed_out_of_the_bin() {
    for method in [SyncMode::DownloadOnly, SyncMode::DownloadMirror] {
        let w = World::with(|p| p.method = SyncMode::DownloadOnly, None);
        keep_one_version(&w);
        w.put_drive("a.txt", "v0");
        assert_eq!(RunStatus::Success, w.sync().await.status);
        w.write("a.txt", "only on this device");
        let mtime =
            filetime::FileTime::from_last_modification_time(&std::fs::metadata(w.path("a.txt")).unwrap());
        {
            let store = w.engine.store();
            let mut s = store.lock();
            let mut row = s.baseline_entry(&w.pair_id, "a.txt").unwrap().unwrap();
            row.local_size = 19;
            row.local_mtime = mtime.unix_seconds() * 1000;
            let hash = wasl_fs::hash_reader(&b"only on this device"[..]).unwrap();
            row.local_hash = Some(hash.md5);
            s.put_baseline(&w.pair_id, &row).unwrap();
        }
        w.set_pair(|p| p.method = method);
        for v in 1..=3 {
            w.put_drive("a.txt", &format!("v{v}"));
            assert_eq!(RunStatus::Success, w.sync().await.status);
        }
        assert_eq!(vec!["only on this device", "v2"], bin_contents(&w));
    }
}

/// The row of an edited file still follows Drive: the same content under a new id is taken over.
#[tokio::test]
async fn an_edited_file_in_a_download_only_pair_still_follows_its_drive_file() {
    let w = World::with(|p| p.method = SyncMode::DownloadOnly, None);
    w.put_drive("a.txt", "v0");
    w.put_drive("b.txt", "stays");
    assert_eq!(RunStatus::Success, w.sync().await.status);
    let id = || {
        let store = w.engine.store();
        let row = store.lock().baseline_entry(&w.pair_id, "a.txt").unwrap();
        row.unwrap().remote_id.unwrap()
    };
    let first = id();
    w.write("a.txt", "edited here");
    assert!(w.drive.trash_path("Sync/a.txt"));
    w.put_drive("a.txt", "v0");
    assert_eq!(RunStatus::Success, w.sync().await.status);
    assert_ne!(first, id());
    assert_eq!(Some("edited here".to_owned()), w.read("a.txt"));
}

/// Same size as what was synced, so only its content tells it apart from Wasl's own copy.
#[tokio::test]
async fn a_replaced_edit_of_the_same_size_is_kept_but_a_touched_copy_is_not() {
    for (local, kept) in [("mine", vec!["mine", "v2.."]), ("v0..", vec!["v2.."])] {
        let w = World::with(|p| p.method = SyncMode::DownloadMirror, None);
        keep_one_version(&w);
        w.put_drive("a.txt", "v0..");
        assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
        w.write("a.txt", local);
        for v in 1..=3 {
            w.put_drive("a.txt", &format!("v{v}.."));
            assert_eq!(RunStatus::Success, w.sync().await.status);
        }
        assert_eq!(kept, bin_contents(&w), "{local}");
    }
}

/// An exported Google file can't be uploaded back, so an edit of the export exists only here.
#[tokio::test]
async fn an_edited_export_is_not_pushed_out_of_the_bin_by_later_exports() {
    let w = World::new();
    keep_one_version(&w);
    w.drive.put_google_doc("Sync/Report", GOOGLE_DOC);
    assert_eq!(RunStatus::Success, w.sync().await.status);
    w.write("Report.docx", "edited in Word");
    assert_eq!(RunStatus::Success, w.sync().await.status);
    assert_ne!(Some("edited in Word".to_owned()), w.read("Report.docx"));
    for format in [DocsFormat::Pdf, DocsFormat::Office, DocsFormat::Pdf] {
        w.set_pair(|p| p.docs_format = format);
        assert_eq!(RunStatus::Success, w.sync().await.status);
    }
    let bin = bin_contents(&w);
    assert_eq!(2, bin.len(), "{bin:?}");
    assert!(bin.contains(&"edited in Word".to_owned()), "{bin:?}");
}

/// Restoring from the bin puts the file it replaces there: that one may be an unsynced edit.
#[tokio::test]
async fn an_edit_a_restore_replaced_is_not_pushed_out_of_the_bin_by_later_versions() {
    let w = World::new();
    keep_one_version(&w);
    w.write("a.txt", "v0");
    w.sync().await;
    w.put_drive("a.txt", "v1");
    assert_eq!(RunStatus::Success, w.sync().await.status);
    w.write("a.txt", "only on this device");
    let v0 = w.engine.store().lock().bin_entries(None).unwrap()[0]
        .entry
        .id
        .clone();
    let r = w.engine.restore_bin_entries(&[v0]).await.unwrap();
    assert!(r.failed.is_empty(), "{r:?}");
    // The restored v0 goes up like any edit; then Drive's versions replace it.
    assert_eq!(RunStatus::Success, w.sync().await.status);
    for v in 2..=4 {
        w.put_drive("a.txt", &format!("v{v}"));
        assert_eq!(RunStatus::Success, w.sync().await.status);
    }
    assert_eq!(vec!["only on this device", "v3"], bin_contents(&w));
}

#[tokio::test]
async fn local_versions_are_capped_and_expire() {
    let w = World::new();
    w.write("a.txt", "v0");
    w.sync().await;
    for v in 1..=7 {
        w.put_drive("a.txt", &format!("v{v}"));
        assert_eq!(RunStatus::Success, w.sync().await.status);
    }
    let versions = w.engine.store().lock().bin_versions(&w.pair_id, "a.txt").unwrap();
    assert_eq!(
        MAX_LOCAL_VERSIONS as usize,
        versions.len(),
        "only the newest versions are kept"
    );
    assert_eq!(
        MAX_LOCAL_VERSIONS as usize,
        std::fs::read_dir(&w.env.bin).unwrap().count(),
        "older files deleted"
    );

    w.clock.advance(31 * DAY);
    assert_eq!(
        MAX_LOCAL_VERSIONS as usize,
        w.engine.purge_expired_bin().await.unwrap()
    );
    assert_eq!(0, std::fs::read_dir(&w.env.bin).unwrap().count());
}

// ---------------------------------------------------------------- conflicts

#[tokio::test]
async fn keep_both_keeps_the_device_copy_under_a_conflict_name() {
    let w = World::new();
    w.write("notes.txt", "base");
    w.sync().await;
    w.write("notes.txt", "device edit");
    w.put_drive("notes.txt", "drive edit");
    let run = w.sync().await;
    assert_eq!(RunStatus::Success, run.status, "{:?}", run.message);
    let copy = "notes (conflicted copy from Pixel, 2026-10-20 09-00).txt";
    let expected = map(&[("notes.txt", "drive edit"), (copy, "device edit")]);
    assert_eq!(expected, w.local_files());
    assert_eq!(expected, w.drive_files());
    let conflicts = w.engine.store().lock().open_conflicts(Some(&w.pair_id)).unwrap();
    assert_eq!(Some(copy.to_owned()), conflicts[0].local_copy_rel);
    assert!(w.sync().await.summary.unwrap().is_empty(), "converged");
}

/// #145 L2: the conflict stamp is to the minute, so a second conflict on one file within that
/// minute numbers its copy instead of failing the run on the first copy's name.
#[tokio::test]
async fn a_second_conflict_in_the_same_minute_keeps_both_copies() {
    let w = World::new();
    w.write("notes.txt", "base");
    w.sync().await;
    w.write("notes.txt", "device 1");
    w.put_drive("notes.txt", "drive 1");
    assert_eq!(RunStatus::Success, w.sync().await.status);
    w.write("notes.txt", "device 2");
    w.put_drive("notes.txt", "drive 2");
    let run = w.sync().await;
    assert_eq!(RunStatus::Success, run.status, "{:?}", run.message);
    let first = "notes (conflicted copy from Pixel, 2026-10-20 09-00).txt";
    let second = "notes (conflicted copy from Pixel, 2026-10-20 09-00, 2).txt";
    let expected = map(&[
        ("notes.txt", "drive 2"),
        (first, "device 1"),
        (second, "device 2"),
    ]);
    assert_eq!(expected, w.local_files());
    assert_eq!(expected, w.drive_files());
}

/// Drive's change list reports another device's upload seconds late. An edit made here in that
/// window must not overwrite the other device's version on Drive: it waits, and once the listing
/// catches up both are kept (E2E 2026-10: the phone's edit was overwritten and only the bin had it).
#[tokio::test]
async fn an_upload_never_overwrites_a_drive_version_the_listing_has_not_shown_yet() {
    let w = World::new();
    w.write("notes.txt", "base");
    w.sync().await;
    w.drive.lag_listing(true);
    w.put_drive("notes.txt", "other device");
    w.write("notes.txt", "this device");

    let run = w.sync().await;
    assert_eq!(
        Some("other device".to_owned()),
        w.drive_files().get("notes.txt").cloned(),
        "Drive keeps the version this run had not seen: {:?}",
        run.message
    );

    w.drive.lag_listing(false);
    let run = w.sync().await;
    assert_eq!(RunStatus::Success, run.status, "{:?}", run.message);
    let copy = "notes (conflicted copy from Pixel, 2026-10-20 09-00).txt";
    let expected = map(&[("notes.txt", "other device"), (copy, "this device")]);
    assert_eq!(expected, w.local_files());
    assert_eq!(expected, w.drive_files());
}

// ---------------------------------------------------------------- missing from the listing

/// What the last run counted.
fn stats(w: &World, run: &wasl_engine::RunOutcome) -> wasl_store::RunStats {
    w.engine.store().lock().run(&run.run_id).unwrap().unwrap().stats
}

/// Drive lists an upload late. The file is there, so its copy here stays, and nothing is counted.
#[tokio::test]
async fn a_file_drive_has_but_does_not_list_yet_is_not_deleted_here() {
    let w = World::new();
    w.write("old.txt", "old");
    w.sync().await;
    w.drive.lag_listing(true);
    w.write("new.txt", "new");
    w.sync().await;

    let run = w.sync().await;
    let both = map(&[("new.txt", "new"), ("old.txt", "old")]);
    assert_eq!(both, w.local_files(), "{:?}", run.message);
    assert_eq!(RunStatus::Success, run.status, "{:?}", run.message);
    assert_eq!(
        (0, 0, 0),
        (
            stats(&w, &run).deleted_local,
            stats(&w, &run).skipped,
            stats(&w, &run).errors
        )
    );

    w.drive.lag_listing(false);
    let run = w.sync().await;
    assert_eq!(0, stats(&w, &run).downloaded);
    assert_eq!(both, w.local_files());
    assert_eq!(both, w.drive_files());
}

/// A whole folder missing from the listing is asked about once, whatever is in it.
#[tokio::test]
async fn a_folder_drive_has_but_does_not_list_yet_stays_with_one_question() {
    let w = World::new();
    w.write("old.txt", "old");
    w.sync().await;
    w.drive.lag_listing(true);
    for i in 0..12 {
        w.write(&format!("new/in/f{i}.txt"), "new");
    }
    w.sync().await;
    let before = w.local_files();

    w.engine.preview(&w.pair_id).await.unwrap();
    let looked = w.drive.calls("Whereabouts");
    let run = w.sync_from_preview().await;
    assert_eq!(before, w.local_files(), "{:?}", run.message);
    assert_eq!((0, 0), (stats(&w, &run).deleted_local, stats(&w, &run).errors));
    assert_eq!(1, w.drive.calls("Whereabouts") - looked);
}

/// Really deleted on Drive: a folder in the bin takes what was in it along, with one question.
#[tokio::test]
async fn a_folder_deleted_on_drive_is_deleted_here_with_one_question() {
    let w = World::new();
    w.write("keep.txt", "keep");
    for i in 0..12 {
        w.write(&format!("gone/in/f{i}.txt"), "x");
    }
    w.sync().await;
    assert!(w.drive.trash_path("Sync/gone"));

    w.engine.preview(&w.pair_id).await.unwrap();
    let run = w.sync_from_preview().await;
    assert_eq!(map(&[("keep.txt", "keep")]), w.local_files(), "{:?}", run.message);
    assert_eq!(14, stats(&w, &run).deleted_local);
    assert!(!w.path("gone").exists());
    assert_eq!(1, w.drive.calls("Whereabouts"));
}

/// A file somebody saved, left under a private name by a stop, isn't lost with its folder: it is in
/// the bin, and comes back under a name that can be seen.
#[tokio::test]
async fn a_saved_file_under_a_private_name_goes_to_the_bin_with_its_folder() {
    let w = World::new();
    w.write("keep.txt", "keep");
    w.write("gone/in/f.txt", "x");
    w.sync().await;
    w.write("gone/in/1766000000000_4321_7.wasl-part", "saved");
    w.write("gone/in/f.txt.wasl-part", "a staged file");
    assert!(w.drive.trash_path("Sync/gone"));

    let run = w.sync_from_preview().await;
    assert_eq!(RunStatus::Success, run.status, "{:?}", run.message);
    assert!(!w.path("gone").exists());
    let bin = w.engine.store().lock().bin_entries(Some(&w.pair_id)).unwrap();
    let mut keys: Vec<_> = bin.iter().map(|b| b.entry.key.as_str()).collect();
    keys.sort_unstable();
    assert_eq!(vec!["gone/in/1766000000000_4321_7", "gone/in/f.txt"], keys);
    let held = &bin
        .iter()
        .find(|b| b.entry.key.ends_with("1766000000000_4321_7"))
        .unwrap()
        .entry;
    assert_eq!((5, held.deleted_at + 30 * DAY), (held.size, held.expires_at));
    w.engine.restore_from_bin(&held.id).await.unwrap();
    assert_eq!(Some("saved"), w.read("gone/in/1766000000000_4321_7").as_deref());
}

/// A program that has the file open keeps it in its folder until the next sync, and it isn't lost.
#[cfg(windows)]
#[tokio::test]
async fn a_saved_file_under_a_private_name_that_is_open_waits_for_the_next_sync() {
    use std::os::windows::fs::OpenOptionsExt;
    let w = World::new();
    w.write("keep.txt", "keep");
    w.write("gone/f.txt", "x");
    w.sync().await;
    let held = "gone/1766000000000_4321_7.wasl-part";
    w.write(held, "saved");
    assert!(w.drive.trash_path("Sync/gone"));
    // Others may read it, not delete it.
    let open = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(w.path(held));
    let open = open.unwrap();
    w.sync_from_preview().await;
    assert_eq!(Some("saved"), w.read(held).as_deref());
    drop(open);
    w.sync().await;
    assert!(!w.path("gone").exists());
    let bin = w.engine.store().lock().bin_entries(Some(&w.pair_id)).unwrap();
    let saved = bin
        .iter()
        .find(|b| b.entry.key == "gone/1766000000000_4321_7")
        .unwrap();
    w.engine.restore_from_bin(&saved.entry.id).await.unwrap();
    assert_eq!(Some("saved"), w.read("gone/1766000000000_4321_7").as_deref());
}

/// A folder that keeps another file stays, and so does the one under a private name in it.
#[tokio::test]
async fn a_saved_file_under_a_private_name_stays_while_its_folder_does() {
    let w = World::new();
    w.write("keep.txt", "keep");
    w.write("d/f.txt", "x");
    w.sync().await;
    w.write("d/1766000000000_4321_7.wasl-part", "saved");
    w.write("d/new.txt", "new");
    assert!(w.drive.trash_path("Sync/d"));
    w.sync_from_preview().await;
    assert_eq!(
        Some("saved"),
        w.read("d/1766000000000_4321_7.wasl-part").as_deref()
    );
}

/// Moved out of the synced folder, or into a part of it the rules leave out: deleted here as before.
#[tokio::test]
async fn a_file_moved_out_of_the_synced_folder_on_drive_is_deleted_here() {
    let w = World::with(|p| p.excluded_subfolders = vec!["private".into()], None);
    for name in ["keep.txt", "out.txt", "left-out.txt"] {
        w.write(name, name);
    }
    w.sync().await;
    assert!(w.drive.move_path("Sync/out.txt", "Elsewhere/deep/out.txt"));
    assert!(
        w.drive
            .move_path("Sync/left-out.txt", "Sync/private/left-out.txt")
    );

    let run = w.sync_from_preview().await;
    assert_eq!(
        map(&[("keep.txt", "keep.txt")]),
        w.local_files(),
        "{:?}",
        run.message
    );
    assert_eq!(2, stats(&w, &run).deleted_local);
}

/// Moved on Drive to a folder the listing doesn't show yet either: still in the synced folder.
#[tokio::test]
async fn a_file_moved_to_a_folder_not_listed_yet_is_not_deleted_here() {
    let w = World::new();
    w.write("a.txt", "a");
    w.write("b.txt", "b");
    w.sync().await;
    // The listing already lacks the file, and not yet shows where it went.
    assert!(w.drive.move_path("Sync/a.txt", "a.txt"));
    w.drive.lag_listing(true);
    assert!(w.drive.move_path("a.txt", "Sync/new/deeper/a.txt"));

    w.sync().await;
    assert_eq!(map(&[("a.txt", "a"), ("b.txt", "b")]), w.local_files());
    w.drive.lag_listing(false);
    w.sync().await;
    assert_eq!(map(&[("b.txt", "b"), ("new/deeper/a.txt", "a")]), w.local_files());
}

/// An old item can be in several folders on Drive. It counts as in the synced one whichever of them
/// Drive names first, for a listing that knows the first folder only too, until it leaves it.
#[tokio::test]
async fn a_file_that_is_in_another_folder_too_stays_until_it_leaves_this_one() {
    let w = World::new();
    w.drive.put_file("Sync/mine.txt", b"mine");
    w.drive.put_file("Elsewhere/both.txt", b"both");
    assert!(w.drive.also_in("Elsewhere/both.txt", "Sync"));
    w.sync().await;
    let both = map(&[("both.txt", "both"), ("mine.txt", "mine")]);
    assert_eq!(both, w.local_files());

    w.drive.list_first_folder_only(true);
    let run = w.sync().await;
    assert_eq!(both, w.local_files(), "{:?}", run.message);
    assert_eq!((0, 0), (stats(&w, &run).deleted_local, stats(&w, &run).errors));
    w.drive.list_first_folder_only(false);

    assert!(w.drive.leave_folder("Sync/both.txt"));
    let run = w.sync().await;
    assert_eq!(map(&[("mine.txt", "mine")]), w.local_files(), "{:?}", run.message);
    assert_eq!(Some(b"both".to_vec()), w.drive.content("Elsewhere/both.txt"));
}

/// The same for a folder, and for all that is inside it: Drive says of those only that they are in
/// the folder.
#[tokio::test]
async fn a_folder_that_is_in_another_folder_too_stays_with_what_is_inside_it() {
    let w = World::new();
    w.drive.put_file("Sync/keep.txt", b"keep");
    w.drive.put_file("Elsewhere/deep/D/f.txt", b"f");
    w.drive.put_file("Elsewhere/deep/D/sub/g.txt", b"g");
    assert!(w.drive.also_in("Elsewhere/deep/D", "Sync/in"));
    w.sync().await;
    let all = map(&[("in/D/f.txt", "f"), ("in/D/sub/g.txt", "g"), ("keep.txt", "keep")]);
    assert_eq!(all, w.local_files());

    w.drive.list_first_folder_only(true);
    let run = w.sync().await;
    assert_eq!(all, w.local_files(), "{:?}", run.message);
    // A file in it that moved up, to a place this listing doesn't show either.
    w.drive.lag_listing(true);
    assert!(w.drive.move_path("Sync/in/D/sub/g.txt", "Sync/in/D/g.txt"));
    w.sync().await;
    assert_eq!(all, w.local_files());
    w.drive.lag_listing(false);
    w.drive.list_first_folder_only(false);
    w.sync().await;
    let moved = map(&[("in/D/f.txt", "f"), ("in/D/g.txt", "g"), ("keep.txt", "keep")]);
    assert_eq!(moved, w.local_files());

    assert!(w.drive.leave_folder("Sync/in/D"));
    let run = w.sync().await;
    assert_eq!(map(&[("keep.txt", "keep")]), w.local_files(), "{:?}", run.message);
    assert_eq!(Some(b"f".to_vec()), w.drive.content("Elsewhere/deep/D/f.txt"));
}

/// Both of an item's folders are synced, by one pair: it is here twice, and each place follows
/// Drive by itself.
#[tokio::test]
async fn an_item_in_two_folders_of_one_pair_is_in_both_here() {
    let w = World::new();
    w.drive.put_file("Sync/one/x.txt", b"x");
    w.drive.put_file("Sync/one/D/f.txt", b"f");
    w.drive.put_file("Sync/two/y.txt", b"y");
    assert!(w.drive.also_in("Sync/one/x.txt", "Sync/two"));
    assert!(w.drive.also_in("Sync/one/D", "Sync/two"));
    w.sync().await;
    let all = map(&[
        ("one/D/f.txt", "f"),
        ("one/x.txt", "x"),
        ("two/D/f.txt", "f"),
        ("two/x.txt", "x"),
        ("two/y.txt", "y"),
    ]);
    assert_eq!(all, w.local_files());

    w.drive.list_first_folder_only(true);
    let run = w.sync().await;
    assert_eq!(all, w.local_files(), "{:?}", run.message);
    w.drive.list_first_folder_only(false);

    // A new name on Drive is the new name in both places.
    assert!(w.drive.move_path("Sync/one/x.txt", "Sync/one/z.txt"));
    for _ in 0..2 {
        let run = w.sync().await;
        assert_eq!(0, stats(&w, &run).errors, "{:?}", run.message);
    }
    let mut all = all;
    for dir in ["one", "two"] {
        let x = all.remove(&format!("{dir}/x.txt")).unwrap();
        all.insert(format!("{dir}/z.txt"), x);
    }
    assert_eq!(all, w.local_files());

    // It leaves one of the two.
    assert!(w.drive.leave_folder("Sync/one/z.txt"));
    assert!(w.drive.leave_folder("Sync/two/D"));
    let run = w.sync().await;
    all.remove("one/z.txt");
    all.remove("two/D/f.txt");
    assert_eq!(all, w.local_files(), "{:?}", run.message);
    assert_eq!(all, w.drive_files());
}

/// An item in two folders of the pair that is deleted here in one of them leaves that one on Drive
/// and stays in the other, with an edit made there meanwhile.
#[tokio::test]
async fn deleting_one_of_two_copies_here_leaves_the_other_on_drive() {
    let w = World::new();
    w.drive.put_file("Sync/one/x.txt", b"x");
    w.drive.put_file("Sync/one/D/f.txt", b"f");
    w.drive.put_file("Sync/two/y.txt", b"y");
    assert!(w.drive.also_in("Sync/one/x.txt", "Sync/two"));
    assert!(w.drive.also_in("Sync/one/D", "Sync/two"));
    w.sync().await;

    std::fs::remove_file(w.path("one/x.txt")).unwrap();
    std::fs::remove_dir_all(w.path("one/D")).unwrap();
    w.write("two/x.txt", "x, edited");
    let left = map(&[
        ("two/D/f.txt", "f"),
        ("two/x.txt", "x, edited"),
        ("two/y.txt", "y"),
    ]);
    for _ in 0..3 {
        let run = w.sync().await;
        assert_eq!(0, stats(&w, &run).errors, "{:?}", run.message);
        assert_eq!(left, w.local_files());
        assert_eq!(left, w.drive_files());
    }

    // Deleted in the last of its folders, it goes to Drive's bin.
    std::fs::remove_file(w.path("two/x.txt")).unwrap();
    w.sync().await;
    assert_eq!(map(&[("two/D/f.txt", "f"), ("two/y.txt", "y")]), w.drive_files());
}

/// What is in a folder that is in two places has that one folder only. Deleted here in one place, it
/// never takes the other place's copy along: it goes when it is deleted in both.
#[tokio::test]
async fn a_file_in_a_folder_that_is_in_two_places_goes_only_when_both_copies_do() {
    let w = World::new();
    w.drive.put_file("Sync/one/D/f.txt", b"f");
    w.drive.put_file("Sync/one/D/S/g.txt", b"g");
    w.drive.put_file("Sync/two/y.txt", b"y");
    assert!(w.drive.also_in("Sync/one/D", "Sync/two"));
    w.sync().await;

    // Deleted in one place and edited in the other, a folder inside it too.
    std::fs::remove_file(w.path("one/D/f.txt")).unwrap();
    std::fs::remove_dir_all(w.path("one/D/S")).unwrap();
    w.write("two/D/f.txt", "f, edited");
    w.write("two/D/S/new.txt", "new");
    for _ in 0..3 {
        w.sync().await;
    }
    let mut all = map(&[("two/y.txt", "y")]);
    for (name, text) in [("f.txt", "f, edited"), ("S/g.txt", "g"), ("S/new.txt", "new")] {
        for dir in ["one", "two"] {
            all.insert(format!("{dir}/D/{name}"), text.to_owned());
        }
    }
    assert_eq!(all, w.local_files());
    assert_eq!(all, w.drive_files());

    // The whole folder deleted in one place, while Drive has something new in it.
    std::fs::remove_dir_all(w.path("one/D")).unwrap();
    w.drive.put_file("Sync/two/D/late.txt", b"late");
    for _ in 0..3 {
        w.sync().await;
    }
    assert_eq!(w.drive_files(), w.local_files());
    for (name, text) in [("f.txt", "f, edited"), ("S/g.txt", "g"), ("late.txt", "late")] {
        let there = w.drive.content(&format!("Sync/two/D/{name}"));
        assert_eq!(Some(text.as_bytes().to_vec()), there, "{name}");
    }

    std::fs::remove_file(w.path("two/D/f.txt")).unwrap();
    let _ = std::fs::remove_file(w.path("one/D/f.txt"));
    for _ in 0..2 {
        w.sync().await;
    }
    assert_eq!(None, w.drive.content("Sync/two/D/f.txt"));
    assert_eq!(w.drive_files(), w.local_files());
}

/// Another device took the item out of the folder first, and this one's listing lags behind.
#[tokio::test]
async fn a_copy_another_device_deleted_first_does_not_take_the_other_one_along() {
    let w = World::new();
    w.drive.put_file("Sync/one/x.txt", b"x");
    w.drive.put_file("Sync/two/y.txt", b"y");
    assert!(w.drive.also_in("Sync/one/x.txt", "Sync/two"));
    w.sync().await;
    w.drive.lag_listing(true);
    assert!(w.drive.leave_folder("Sync/one/x.txt"));
    std::fs::remove_file(w.path("one/x.txt")).unwrap();
    w.sync().await;
    w.drive.lag_listing(false);
    w.sync().await;
    let left = map(&[("two/x.txt", "x"), ("two/y.txt", "y")]);
    assert_eq!(left, w.local_files());
    assert_eq!(left, w.drive_files());
}

/// The folder around one of two copies has a new name on Drive: nothing stays here under the old one.
#[tokio::test]
async fn a_renamed_folder_with_an_item_that_is_in_another_too_leaves_nothing_behind() {
    let w = World::new();
    w.drive.put_file("Sync/one/x.txt", b"x");
    w.drive.put_file("Sync/one/D/f.txt", b"f");
    w.drive.put_file("Sync/two/y.txt", b"y");
    assert!(w.drive.also_in("Sync/one/x.txt", "Sync/two"));
    assert!(w.drive.also_in("Sync/one/D", "Sync/two"));
    w.sync().await;

    assert!(w.drive.move_path("Sync/two", "Sync/zwei"));
    w.sync().await;
    assert_eq!(w.drive_files(), w.local_files());
    assert!(!w.path("two").exists(), "the old folder is gone");

    // Both of them at once.
    assert!(w.drive.move_path("Sync/zwei", "Sync/2"));
    assert!(w.drive.move_path("Sync/one", "Sync/1"));
    w.sync().await;
    assert_eq!(w.drive_files(), w.local_files());
    assert!(!w.path("zwei").exists() && !w.path("one").exists());
    let run = w.sync().await;
    assert_eq!((0, 0), (stats(&w, &run).skipped, stats(&w, &run).errors));
}

/// Both copies of one item edited here before a sync: one edit is the item's, the other is kept
/// beside it.
#[tokio::test]
async fn different_edits_to_the_two_copies_of_an_item_are_both_kept() {
    let w = World::new();
    w.drive.put_file("Sync/one/x.txt", b"x");
    w.drive.put_file("Sync/two/y.txt", b"y");
    assert!(w.drive.also_in("Sync/one/x.txt", "Sync/two"));
    w.sync().await;
    w.write("one/x.txt", "edited in one");
    w.write("two/x.txt", "and edited in two");
    for _ in 0..4 {
        w.sync().await;
    }
    let here = w.local_files();
    assert_eq!(here, w.drive_files());
    for text in ["edited in one", "and edited in two"] {
        assert!(here.values().any(|v| v == text), "{text}: {here:?}");
    }
}

/// Drive can't be asked: nothing is deleted this time, and the run says so.
#[tokio::test]
async fn nothing_is_deleted_here_while_drive_cannot_be_asked() {
    let w = World::new();
    w.write("keep.txt", "keep");
    for name in ["gone/a.txt", "gone/b.txt"] {
        w.write(name, "x");
    }
    w.sync().await;
    assert!(w.drive.trash_path("Sync/gone"));
    w.drive
        .fail_next(Op::Whereabouts, DriveError::Network("no answer".into()));

    let run = w.sync_from_preview().await;
    assert_eq!(3, w.local_files().len(), "{:?}", run.message);
    assert_eq!(
        (0, 1),
        (stats(&w, &run).deleted_local, stats(&w, &run).errors),
        "one question, one error"
    );

    let run = w.sync_from_preview().await;
    assert_eq!(1, w.local_files().len(), "{:?}", run.message);
}

/// The connection is lost while many files are asked about: the rest aren't tried one by one, and
/// it is reported once.
#[tokio::test]
async fn a_lost_connection_while_asking_is_one_error() {
    let w = World::with(|p| p.mass_delete_guard = false, None);
    for i in 0..100 {
        w.write(&format!("f{i}.txt"), "x");
    }
    w.sync().await;
    for i in 0..100 {
        assert!(w.drive.trash_path(&format!("Sync/f{i}.txt")));
        w.drive
            .fail_next(Op::Whereabouts, DriveError::Network("no answer".into()));
    }

    let run = w.sync_from_preview().await;
    assert_eq!(100, w.local_files().len(), "{:?}", run.message);
    assert_eq!(1, stats(&w, &run).errors);
    assert!(w.drive.calls("Whereabouts") < 40);
}

/// A folder replaced on Drive by another of the same name is asked about as the one it is now.
#[tokio::test]
async fn a_folder_replaced_on_drive_is_asked_about_as_the_new_one() {
    let w = World::new();
    w.write("keep.txt", "keep");
    w.write("d/a.txt", "a");
    w.sync().await;
    assert!(w.drive.move_path("Sync/d", "old"));
    w.put_drive("d/b.txt", "b");
    assert!(w.drive.move_path("old/a.txt", "Sync/d/a.txt"));
    assert!(w.drive.trash_path("old"));
    w.sync().await;
    let all = map(&[("d/a.txt", "a"), ("d/b.txt", "b"), ("keep.txt", "keep")]);
    assert_eq!(all, w.local_files());

    // A later listing lacks the folder.
    assert!(w.drive.move_path("Sync/d", "away"));
    w.drive.lag_listing(true);
    assert!(w.drive.move_path("away", "Sync/d"));
    let run = w.sync_from_preview().await;
    assert_eq!(all, w.local_files(), "{:?}", run.message);
}

/// Many files deleted one by one on Drive are asked about side by side. The clock is paused, so only
/// the time Drive takes to answer counts, however busy the machine is.
#[tokio::test(start_paused = true)]
async fn a_big_deletion_on_drive_is_not_asked_about_one_file_after_another() {
    let delay = Duration::from_millis(100);
    let w = World::with(
        |p| p.mass_delete_guard = false,
        Some(Box::new(move |m| {
            Arc::new(Slow {
                inner: m,
                delay,
                hang_downloads: false,
                hang_listing: false,
            })
        })),
    );
    for i in 0..160 {
        w.drive.put_file(&format!("Sync/f{i}.txt"), b"x");
    }
    w.sync().await;
    assert_eq!(160, w.local_files().len());
    for i in 0..160 {
        assert!(w.drive.trash_path(&format!("Sync/f{i}.txt")));
    }

    let at = tokio::time::Instant::now();
    let run = w.sync_from_preview().await;
    let took = at.elapsed();
    assert_eq!(160, stats(&w, &run).deleted_local, "{:?}", run.message);
    assert_eq!(160, w.drive.calls("Whereabouts"));
    assert!(
        took < delay * 160 / 2,
        "one after another would take 16 s: {took:?}"
    );
}

// ---------------------------------------------------------------- safety guards

/// A folder of 30 files, 25 of them deleted here, stopped to ask about that. Drive answers slowly.
async fn asks_about_25_of_30() -> Arc<World> {
    let slow = |inner| {
        Arc::new(Slow {
            inner,
            delay: Duration::from_millis(40),
            hang_downloads: false,
            hang_listing: false,
        }) as Arc<dyn wasl_engine::Remote>
    };
    let w = Arc::new(World::with(|_| {}, Some(Box::new(slow))));
    for i in 0..30 {
        w.write(&format!("f{i:02}.txt"), "x");
    }
    w.sync().await;
    for i in 0..25 {
        w.remove(&format!("f{i:02}.txt"));
    }
    assert_eq!(RunStatus::Blocked, w.sync().await.status);
    w
}

/// How many files the question that is shown is about.
fn asked_about(w: &World) -> Option<u32> {
    let (_, json, _) = w.engine.store().lock().blocked_plan(&w.pair_id).unwrap()?;
    let plan: wasl_core::PlanSummary = serde_json::from_str(&json).unwrap();
    w.pair().status.pending_approval.then_some(plan.blocked_count)
}

/// #196: a yes stayed after a stop, and the next run that began by itself deleted.
#[tokio::test]
async fn a_stop_takes_back_a_yes_to_a_mass_deletion() {
    let w = asks_about_25_of_30().await;
    w.engine.approve_once(&w.pair_id).unwrap();
    w.engine.cancel(&w.pair_id);
    assert_eq!(Some(25), asked_about(&w), "the question is there at once");
    let next = w.engine.sync(&w.pair_id, Trigger::Schedule).await;
    assert_eq!((RunStatus::Blocked, 30), (next.status, w.drive_files().len()));

    w.engine.approve_once(&w.pair_id).unwrap();
    assert_eq!(RunStatus::Success, w.sync().await.status);
    assert_eq!(5, w.drive_files().len(), "a new yes is good");
}

/// The same when some of it is done: the question is about the rest, however few that are.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_in_the_middle_of_a_mass_deletion_asks_about_the_rest() {
    for left_most in [24, 4] {
        let w = asks_about_25_of_30().await;
        w.engine.approve_once(&w.pair_id).unwrap();
        let run = {
            let w = w.clone();
            tokio::spawn(async move { w.sync().await })
        };
        while w.drive_files().len() > 5 + left_most {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        w.engine.cancel(&w.pair_id);
        assert_eq!(RunStatus::Cancelled, run.await.unwrap().status);
        let left = w.drive_files().len();
        assert!(left > 5, "stopped before the last one: {left}");
        let asked = asked_about(&w).expect("the question is there at once") as usize;
        // One was on its way when it stopped.
        assert!((left - 5..=left - 5 + 8).contains(&asked), "{asked} of {left}");

        let next = w.engine.sync(&w.pair_id, Trigger::Schedule).await;
        assert_eq!((RunStatus::Blocked, left), (next.status, w.drive_files().len()));
        assert_eq!(Some(left as u32 - 5), asked_about(&w));
        w.engine.approve_once(&w.pair_id).unwrap();
        assert_eq!(RunStatus::Success, w.sync().await.status);
        assert_eq!((5, None), (w.drive_files().len(), asked_about(&w)));
    }
}

/// A first sync that deletes files is started from its preview: that is the yes, and a stop ends it too.
/// One whose preview showed no deletion goes on by itself, as before.
#[tokio::test]
async fn a_stop_takes_back_a_start_whose_preview_showed_deletions() {
    for mirror in [true, false] {
        let w = World::with(
            |p| {
                p.status.hold_for_preview = true;
                if mirror {
                    p.method = SyncMode::UploadMirror;
                }
            },
            None,
        );
        w.write("mine.txt", "mine");
        for i in 0..30 {
            w.put_drive(&format!("old{i}.txt"), "old");
        }
        w.engine.preview(&w.pair_id).await.unwrap();
        w.engine.approve_once(&w.pair_id).unwrap();
        w.engine.cancel(&w.pair_id);
        assert_eq!(mirror, w.pair().status.waits_for_preview());
        let next = w.engine.sync(&w.pair_id, Trigger::Schedule).await;
        let status = if mirror {
            RunStatus::Skipped
        } else {
            RunStatus::Success
        };
        assert_eq!(status, next.status, "{next:?}");
        assert_eq!(30 + usize::from(!mirror), w.drive_files().len());
    }
}

/// Runs `run` until Drive holds at most `files` files, and gives it back unfinished.
async fn until_left<F>(w: &World, files: usize, run: &mut F)
where
    F: Future<Output = wasl_engine::RunOutcome> + Unpin,
{
    let few = async {
        while w.drive_files().len() > files {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    tokio::select! {
        biased;
        () = few => {}
        r = run => panic!("it ended first: {r:?}"),
    }
}

/// Lets `run` begin, and gives it back before it came to the yes it was started with.
async fn begin<F: Future<Output = wasl_engine::RunOutcome> + Unpin>(w: &World, run: &mut F) {
    tokio::select! {
        biased;
        r = run => panic!("it ended first: {r:?}"),
        () = std::future::ready(()) => {}
    }
    assert!(w.engine.is_running(&w.pair_id) && w.pair().status.approve_once);
}

/// A phone stops its worker, which drops the run, and presses stop here, in either order. What is left of an
/// agreed deletion is asked about both ways.
#[tokio::test]
async fn a_dropped_run_asks_about_the_rest_of_a_mass_deletion() {
    for (before, all) in [(true, false), (true, true), (false, false), (false, true)] {
        let w = asks_about_25_of_30().await;
        w.engine.approve_once(&w.pair_id).unwrap();
        let stop = || match all {
            true => w.engine.cancel_all(),
            false => w.engine.cancel(&w.pair_id),
        };
        let mut run = Box::pin(w.sync());
        until_left(&w, 9, &mut run).await;
        if before {
            stop();
        }
        drop(run);
        let left = w.drive_files().len();
        assert!(left > 5, "dropped before the last one: {left}");
        assert_eq!(
            before,
            asked_about(&w).is_some(),
            "stopped before: {before}, all: {all}"
        );
        if !before {
            stop();
        }
        assert!(asked_about(&w).is_some() && !w.pair().status.approve_once);
        assert_eq!(Some(RunStatus::Cancelled), w.pair().status.last_status);
        let next = w.engine.sync(&w.pair_id, Trigger::Schedule).await;
        assert_eq!((RunStatus::Blocked, left), (next.status, w.drive_files().len()));
        assert_eq!(Some(left as u32 - 5), asked_about(&w));
        w.engine.approve_once(&w.pair_id).unwrap();
        assert_eq!(RunStatus::Success, w.sync().await.status);
        assert_eq!((5, None), (w.drive_files().len(), asked_about(&w)));
    }
}

/// The system ends a phone's worker when the Wi-Fi goes, and starts it again later. Nobody took the yes
/// back: it stands for the files that are left, and for no other.
#[tokio::test]
async fn a_yes_stands_for_what_a_dropped_run_left() {
    for (more, restart) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut w = Arc::into_inner(asks_about_25_of_30().await).unwrap();
        w.engine.approve_once(&w.pair_id).unwrap();
        let mut run = Box::pin(w.sync());
        until_left(&w, 9, &mut run).await;
        drop(run);
        let left = w.drive_files().len();
        assert!(left > 5, "dropped before the last one: {left}");
        assert_eq!(None, asked_about(&w), "the yes was given");
        if restart {
            w.reopen(None);
        }
        if more {
            w.remove("f25.txt");
        }
        let next = w.engine.sync(&w.pair_id, Trigger::Schedule).await;
        if more {
            assert_eq!((RunStatus::Blocked, left), (next.status, w.drive_files().len()));
            assert_eq!(Some(left as u32 - 4), asked_about(&w));
            let next = w.engine.sync(&w.pair_id, Trigger::Schedule).await;
            assert_eq!((RunStatus::Blocked, left), (next.status, w.drive_files().len()));
        } else {
            assert_eq!((RunStatus::Success, 5), (next.status, w.drive_files().len()));
            assert_eq!((None, false), (asked_about(&w), w.pair().status.approve_once));
        }
    }
}

/// The same for the start of a first sync, also with the guard off.
#[tokio::test]
async fn a_start_stands_for_what_a_dropped_first_sync_left() {
    for (guard, then) in [
        (true, "goes on"),
        (false, "goes on"),
        (true, "more"),
        (false, "more"),
        (false, "looked at"),
        (true, "stop"),
        (false, "stop"),
        (false, "stop all"),
        (false, "turned round"),
    ] {
        let what = format!("guard: {guard}, {then}");
        let slow = |inner| {
            Arc::new(Slow {
                inner,
                delay: Duration::from_millis(40),
                hang_downloads: false,
                hang_listing: false,
            }) as Arc<dyn wasl_engine::Remote>
        };
        let w = World::with(
            |p| {
                p.status.hold_for_preview = true;
                p.method = SyncMode::UploadMirror;
                p.mass_delete_guard = guard;
            },
            Some(Box::new(slow)),
        );
        w.write("mine.txt", "mine");
        for i in 0..30 {
            w.put_drive(&format!("old{i}.txt"), "old");
        }
        w.engine.preview(&w.pair_id).await.unwrap();
        let mut run = Box::pin(w.sync_from_preview());
        until_left(&w, 24, &mut run).await;
        drop(run);
        let left = w.drive_files().len();
        assert!(
            !w.pair().status.waits_for_preview() && asked_about(&w).is_none(),
            "{what}"
        );
        match then {
            "more" | "looked at" => {
                w.put_drive("new.txt", "new");
            }
            "stop" => w.engine.cancel(&w.pair_id),
            "stop all" => w.engine.cancel_all(),
            "turned round" => {
                let mut pair = w.pair();
                pair.method = SyncMode::DownloadMirror;
                w.engine.update_pair(&pair).unwrap();
            }
            _ => {}
        }
        if then == "looked at" {
            // Seeing the new one in a preview is no yes to it.
            w.engine.preview(&w.pair_id).await.unwrap();
        }
        let next = w.engine.sync(&w.pair_id, Trigger::Schedule).await;
        let (status, files) = match then {
            "goes on" => (RunStatus::Success, 1),
            "more" | "looked at" => (RunStatus::Blocked, left + 1),
            _ => (RunStatus::Skipped, left),
        };
        assert_eq!((status, files), (next.status, w.drive_files().len()), "{what}");
        assert_eq!(
            status != RunStatus::Success,
            w.pair().status.hold_for_preview,
            "{what}"
        );
        if status == RunStatus::Skipped {
            assert!(w.pair().status.waits_for_preview(), "{what}");
            assert_eq!(1, w.local_files().len(), "{what}");
        }
    }
}

/// The app closes: that is no stop, and the yes of a run that is on stands.
#[tokio::test]
async fn closing_takes_no_yes_back() {
    let mut w = Arc::into_inner(asks_about_25_of_30().await).unwrap();
    w.engine.approve_once(&w.pair_id).unwrap();
    let mut run = Box::pin(w.sync());
    until_left(&w, 9, &mut run).await;
    w.engine.close();
    assert_eq!(RunStatus::Cancelled, run.await.status);
    assert!(w.drive_files().len() > 5);
    w.reopen(None);
    let next = w.engine.sync(&w.pair_id, Trigger::Schedule).await;
    assert_eq!((RunStatus::Success, 5), (next.status, w.drive_files().len()));
}

/// Without an agreed deletion under way, a dropped run changes no question and no yes.
#[tokio::test]
async fn a_dropped_run_with_no_agreed_deletion_asks_nothing() {
    // The yes that no run came to waits for the next one.
    let w = asks_about_25_of_30().await;
    w.engine.approve_once(&w.pair_id).unwrap();
    let mut run = Box::pin(w.sync());
    begin(&w, &mut run).await;
    drop(run);
    assert!(w.pair().status.approve_once);
    assert_eq!(RunStatus::Success, w.sync().await.status);
    assert_eq!(5, w.drive_files().len());

    // A few uploads and one deletion that needs no question.
    w.remove("f25.txt");
    for i in 0..10 {
        w.write(&format!("new{i}.txt"), "new");
    }
    let mut run = Box::pin(w.sync());
    tokio::select! {
        () = async { while w.drive_files().len() < 7 { tokio::time::sleep(Duration::from_millis(1)).await } } => {}
        r = &mut run => panic!("it ended first: {r:?}"),
    }
    drop(run);
    assert_eq!((None, false), (asked_about(&w), w.pair().status.hold_for_preview));
    let next = w.engine.sync(&w.pair_id, Trigger::Schedule).await;
    assert_eq!((RunStatus::Success, 14), (next.status, w.drive_files().len()));
}

/// Stop all is a stop of each run that is on, also of one that has not come to its yes yet.
#[tokio::test]
async fn stop_all_takes_back_the_yes_of_a_run_that_is_on() {
    let w = asks_about_25_of_30().await;
    w.engine.approve_once(&w.pair_id).unwrap();
    let mut run = Box::pin(w.sync());
    begin(&w, &mut run).await;
    w.engine.cancel_all();
    assert_eq!(RunStatus::Cancelled, run.await.status);
    assert_eq!(Some(25), asked_about(&w));
    let next = w.engine.sync(&w.pair_id, Trigger::Schedule).await;
    assert_eq!((RunStatus::Blocked, 30), (next.status, w.drive_files().len()));
}

/// The start of a first sync that deletes is a yes to that start alone: stopped halfway, the folder waits
/// for its preview again, whatever the person set about large deletions.
#[tokio::test]
async fn a_first_sync_stopped_halfway_waits_again_also_with_the_guard_off() {
    for (guard, dropped, devices) in [
        (false, false, false),
        (false, true, false),
        (true, false, false),
        (false, false, true),
    ] {
        let what = format!("guard: {guard}, dropped: {dropped}, devices: {devices}");
        let slow = |inner| {
            Arc::new(Slow {
                inner,
                delay: Duration::from_millis(40),
                hang_downloads: false,
                hang_listing: false,
            }) as Arc<dyn wasl_engine::Remote>
        };
        let w = World::with(
            |p| {
                p.status.hold_for_preview = true;
                p.method = SyncMode::UploadMirror;
                p.mass_delete_guard = guard;
            },
            Some(Box::new(slow)),
        );
        if devices {
            // Drive added to a folder that syncs with devices: those don't wait for it.
            let mut s = w.engine.store().lock();
            let mut st = w_status(&s, &w.pair_id);
            st.hold_for_preview = false;
            s.set_pair_status(&w.pair_id, &st).unwrap();
            s.share_pair_with(&w.pair_id, "aa", false, &["WASL-A".into()])
                .unwrap();
            let pair = s.get_pair(&w.pair_id).unwrap().unwrap();
            s.add_drive(&pair).unwrap();
        }
        assert_eq!(devices, w.pair().status.drive_waits, "{what}");
        for i in 0..5 {
            w.write(&format!("mine{i}.txt"), "mine");
        }
        for i in 0..30 {
            w.put_drive(&format!("old{i}.txt"), "old");
        }
        w.engine.preview(&w.pair_id).await.unwrap();
        let mut run = Box::pin(w.sync_from_preview());
        let gone = async {
            while w.drive_files().keys().filter(|k| k.starts_with("old")).count() > 24 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        tokio::select! {
            () = gone => {}
            r = &mut run => panic!("it ended first: {r:?}"),
        }
        w.engine.cancel(&w.pair_id);
        if dropped {
            drop(run);
        } else {
            assert_eq!(RunStatus::Cancelled, run.await.status);
        }
        let st = w.pair().status;
        assert!(st.hold_for_preview && !st.approve_once, "{what}: {st:?}");
        assert_eq!((devices, guard), (st.drive_waits, st.pending_approval), "{what}");
        let left = w.drive_files().len();
        assert!(left > 5, "{what}");

        // Turning the guard off is no answer to it.
        let mut pair = w.pair();
        pair.mass_delete_guard = false;
        w.engine.update_pair(&pair).unwrap();
        let next = w.engine.sync(&w.pair_id, Trigger::Schedule).await;
        assert_eq!(
            (RunStatus::Skipped, left),
            (next.status, w.drive_files().len()),
            "{what}"
        );

        let again = w.engine.preview(&w.pair_id).await.unwrap();
        assert_eq!(left as u32 - 5, again.plan.summary.delete_remote, "{what}");
        assert_eq!(RunStatus::Success, w.sync_from_preview().await.status, "{what}");
        assert_eq!((5, None), (w.drive_files().len(), asked_about(&w)), "{what}");
        assert!(!w.pair().status.hold_for_preview);

        // From here on the setting is what the person chose.
        for i in 0..3 {
            w.remove(&format!("mine{i}.txt"));
        }
        let next = w.engine.sync(&w.pair_id, Trigger::Schedule).await;
        assert_eq!(
            (RunStatus::Success, 2),
            (next.status, w.drive_files().len()),
            "{what}"
        );
    }
}

fn w_status(s: &wasl_store::Store, pair_id: &str) -> wasl_store::PairStatus {
    s.get_pair(pair_id).unwrap().unwrap().status
}

/// What the last preview showed is still known after a restart, until the options change.
#[tokio::test]
async fn a_start_whose_preview_showed_no_deletion_goes_on_after_a_restart() {
    for changed in [false, true] {
        let mut w = World::with(|p| p.status.hold_for_preview = true, None);
        w.write("mine.txt", "mine");
        w.put_drive("theirs.txt", "theirs");
        w.engine.preview(&w.pair_id).await.unwrap();
        w.engine.approve_once(&w.pair_id).unwrap();
        w.reopen(None);
        if changed {
            let mut pair = w.pair();
            pair.method = SyncMode::UploadMirror;
            w.engine.update_pair(&pair).unwrap();
        }
        w.engine.cancel(&w.pair_id);
        assert_eq!(changed, w.pair().status.waits_for_preview());
        let next = w.engine.sync(&w.pair_id, Trigger::Schedule).await;
        let (status, files) = if changed {
            (RunStatus::Skipped, 1)
        } else {
            (RunStatus::Success, 2)
        };
        assert_eq!((status, files), (next.status, w.drive_files().len()));
    }
}

/// A later preview that shows deletions takes the place of the one before.
#[tokio::test]
async fn a_start_whose_last_preview_showed_deletions_waits_again_after_a_restart() {
    let mut w = World::with(
        |p| {
            p.status.hold_for_preview = true;
            p.method = SyncMode::UploadMirror;
        },
        None,
    );
    w.write("mine.txt", "mine");
    w.engine.preview(&w.pair_id).await.unwrap();
    w.put_drive("theirs.txt", "theirs");
    w.engine.preview(&w.pair_id).await.unwrap();
    w.engine.approve_once(&w.pair_id).unwrap();
    w.reopen(None);
    w.engine.cancel(&w.pair_id);
    assert!(w.pair().status.waits_for_preview());
}

#[tokio::test]
async fn a_mass_deletion_stops_until_approved_once() {
    let w = World::new();
    for i in 0..30 {
        w.write(&format!("f{i:02}.txt"), "x");
    }
    w.sync().await;
    for i in 0..25 {
        w.remove(&format!("f{i:02}.txt"));
    }
    let stopped = w.sync().await;
    assert_eq!(RunStatus::Blocked, stopped.status);
    assert_eq!(30, w.drive_files().len(), "Drive still has every file");
    assert!(w.pair().status.pending_approval);
    assert!(
        w.engine
            .store()
            .lock()
            .blocked_plan(&w.pair_id)
            .unwrap()
            .is_some()
    );

    // Stays stopped on its own…
    assert_eq!(RunStatus::Blocked, w.sync().await.status);
    // …until the user approves once.
    w.engine.approve_once(&w.pair_id).unwrap();
    assert_eq!(RunStatus::Success, w.sync().await.status);
    assert_eq!(5, w.drive_files().len());
    let p = w.pair();
    assert!(!p.status.pending_approval && !p.status.approve_once);
    assert!(
        w.engine
            .store()
            .lock()
            .blocked_plan(&w.pair_id)
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn emptying_a_synced_folder_never_empties_drive() {
    let w = World::new();
    w.write("a.txt", "a");
    w.write("b.txt", "b");
    w.sync().await;
    w.remove("a.txt");
    w.remove("b.txt");
    let r = w.sync().await;
    assert_eq!(RunStatus::Blocked, r.status);
    assert_eq!(Some(BlockKind::Wipe), r.summary.unwrap().blocked_kind);
    assert_eq!(2, w.drive_files().len());
}

// ---------------------------------------------------------------- ignore rules and names

#[tokio::test]
async fn ignored_folders_never_leave_the_device_and_new_rules_delete_nothing() {
    let w = World::with(|p| p.presets = vec!["node".into()], None);
    w.write("app/src/index.js", "code");
    w.write("app/node_modules/react/index.js", "dep");
    w.write(".waslignore", "*.log\n");
    w.write("debug.log", "noise");
    assert_eq!(RunStatus::Success, w.sync().await.status);
    assert_eq!(
        map(&[(".waslignore", "*.log\n"), ("app/src/index.js", "code")]),
        w.drive_files()
    );

    // A rule added after a file was synced keeps Drive's copy (FR-G5).
    w.write("build.out", "artifact");
    w.sync().await;
    assert!(w.drive_files().contains_key("build.out"));
    w.write(".waslignore", "*.log\n*.out\n");
    w.remove("build.out");
    assert_eq!(RunStatus::Success, w.sync().await.status);
    assert!(
        w.drive_files().contains_key("build.out"),
        "the new rule hides the file; it is not deleted"
    );
}

#[tokio::test]
async fn drive_names_the_device_rejects_are_mapped_and_round_trip() {
    let w = World::new();
    w.put_drive("Q&A: what?.txt", "answer");
    assert_eq!(RunStatus::Success, w.sync().await.status);
    assert_eq!(Some("answer".into()), w.read("Q&A： what？.txt"));
    assert!(
        w.sync().await.summary.unwrap().is_empty(),
        "the mapped name is recognised next time"
    );
    w.write("Q&A： what？.txt", "edited");
    assert_eq!(RunStatus::Success, w.sync().await.status);
    assert_eq!(
        map(&[("Q&A: what?.txt", "edited")]),
        w.drive_files(),
        "the Drive name is never changed"
    );
}

#[tokio::test]
async fn google_docs_arrive_as_office_mirrors_and_duplicates_are_reported() {
    let w = World::new();
    w.drive.put_google_doc("Sync/Plan", GOOGLE_DOC);
    w.put_drive("same.txt", "one");
    w.drive.put_duplicate("Sync/same.txt", b"two");
    w.drive.put_shortcut("Sync/link");
    let preview = w.engine.preview(&w.pair_id).await.unwrap();
    assert!(
        preview.notes.iter().any(|n| n.contains("has the same name")),
        "{:?}",
        preview.notes
    );
    // The same notes as catalogue entries, one for each, with the count and the names as values.
    assert_eq!(preview.notes.len(), preview.note_words.len());
    let twice = preview
        .note_words
        .iter()
        .find(|w| w.key == "note.same_name_on_drive")
        .expect("the duplicate's entry");
    assert_eq!(Some(1), twice.values.count);
    assert_eq!(Some("same.txt"), twice.values.file.as_deref());
    // Every action that gives a reason gives its type too, and the preview words each type once.
    let mut whys: Vec<&str> = Vec::new();
    for a in &preview.plan.actions {
        if let wasl_core::Action::Download { reason, why, .. }
        | wasl_core::Action::Export { reason, why, .. } = a
        {
            let why = why.expect("a typed reason");
            assert_eq!(why.text(), reason);
            whys.push(why.code());
        }
    }
    whys.sort();
    whys.dedup();
    assert_eq!(vec!["google_file_changed", "new_on_drive"], whys);
    let mut worded: Vec<&str> = preview.reason_words.iter().map(|r| r.reason.code()).collect();
    worded.sort();
    assert_eq!(whys, worded);
    // Not a problem: reported, but apart from what needs the user.
    assert!(
        preview.infos.iter().any(|n| n.contains("shortcut")),
        "{:?}",
        preview.infos
    );
    assert!(!preview.notes.iter().any(|n| n.contains("shortcut")));
    assert!(
        preview.infos.iter().any(|n| n.starts_with("Compared ")),
        "{:?}",
        preview.infos
    );
    assert_eq!(RunStatus::Success, w.sync().await.status);
    assert!(w.read("Plan.docx").unwrap().starts_with("export of"));
    assert_eq!(
        1,
        w.local_files().keys().filter(|k| k.starts_with("same")).count()
    );
}

// ---------------------------------------------------------------- methods

#[tokio::test]
async fn upload_then_delete_moves_files_off_the_device() {
    let w = World::with(|p| p.method = SyncMode::UploadThenDelete, None);
    w.write("photo.jpg", "pixels");
    assert_eq!(RunStatus::Success, w.sync().await.status);
    assert!(w.local_files().is_empty());
    assert_eq!(map(&[("photo.jpg", "pixels")]), w.drive_files());
    assert!(
        w.sync().await.summary.unwrap().is_empty(),
        "and nothing comes back"
    );
}

#[tokio::test]
async fn download_mirror_bins_local_extras() {
    let w = World::with(|p| p.method = SyncMode::DownloadMirror, None);
    w.put_drive("a.txt", "a");
    w.write("extra.txt", "mine");
    // Both sides have files: the first sync stops to ask, even for a mirror.
    assert_eq!(RunStatus::Blocked, w.sync().await.status);
    assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
    assert_eq!(map(&[("a.txt", "a")]), w.local_files());
    let bin = w.engine.store().lock().bin_entries(None).unwrap();
    assert_eq!(
        ("extra.txt", BinSide::Local),
        (bin[0].entry.key.as_str(), bin[0].entry.side)
    );
}

// ---------------------------------------------------------------- failures

#[tokio::test]
async fn one_bad_file_does_not_stop_the_others() {
    let w = World::new();
    w.write("good1.txt", "1");
    w.write("refused.txt", "x");
    w.write("good2.txt", "2");
    w.drive.poison("refused.txt");
    let r = w.sync().await;
    assert_eq!(RunStatus::Partial, r.status);
    assert_eq!(
        Some("refused.txt: Couldn't upload. Google Drive refused it (400, poisoned). The next sync tries again.".into()),
        r.message
    );
    assert_eq!(map(&[("good1.txt", "1"), ("good2.txt", "2")]), w.drive_files());
    let p = w.pair();
    assert_eq!(
        (Some(RunStatus::Partial), 0),
        (p.status.last_status, p.status.consecutive_failures),
        "a finished run is not a failure in a row"
    );
}

/// A partial run's message carries how many items failed, in the shape the catalogue reads back.
#[tokio::test]
async fn a_partial_run_says_how_many_items_failed() {
    let w = World::new();
    w.write("good.txt", "1");
    w.write("refused1.txt", "x");
    w.write("refused2.txt", "y");
    w.drive.poison("refused1.txt");
    w.drive.poison("refused2.txt");
    let r = w.sync().await;
    assert_eq!(RunStatus::Partial, r.status);
    let message = r.message.unwrap_or_default();
    assert!(message.starts_with("2 items couldn't sync. First: "), "{message}");
    assert_eq!(Some(2), wasl_proto::words::partial_count(&message));
}

#[tokio::test]
async fn sign_in_failures_stop_the_run_and_are_recorded() {
    let w = World::new();
    w.write("a.txt", "a");
    w.drive.fail_next(
        Op::Upload,
        DriveError::Auth {
            message: "Sign in again".into(),
            user_action_required: true,
        },
    );
    let r = w.sync().await;
    assert_eq!(
        (RunStatus::Failed, Some(ErrorKind::Auth)),
        (r.status, r.error_kind)
    );
    assert_eq!(Some(ErrorKind::Auth), w.pair().status.last_error_kind);
    // Once Drive answers again, the next run succeeds and the failure count resets.
    assert_eq!(RunStatus::Success, w.sync().await.status);
    assert_eq!(0, w.pair().status.consecutive_failures);
}

#[tokio::test]
async fn a_full_drive_pauses_the_pair() {
    let w = World::new();
    w.write("a.txt", "a");
    w.drive
        .fail_next(Op::Upload, DriveError::StorageQuota("full".into()));
    assert_eq!(Some(ErrorKind::Quota), w.sync().await.error_kind);
    let p = w.pair();
    assert!(p.paused);
    // The reason the status reads to tell this pause from the person's own.
    assert_eq!(
        Some(wasl_proto::status::DRIVE_FULL_PAUSE),
        p.pause_reason.as_deref()
    );
    assert_eq!(
        RunStatus::Skipped,
        w.engine.sync(&w.pair_id, Trigger::Schedule).await.status,
        "paused pairs wait"
    );
    // Room again: the sync the person asks for works, and the folder goes on by itself.
    assert_eq!(RunStatus::Success, w.sync().await.status);
    let p = w.pair();
    assert_eq!((false, None), (p.paused, p.pause_reason));
}

/// One file that fails on its own doesn't keep the folder paused for a Drive that has room again.
#[tokio::test]
async fn a_partial_sync_ends_the_pause_of_a_full_drive_too() {
    let w = World::new();
    w.write("a.txt", "a");
    w.drive
        .fail_next(Op::Upload, DriveError::StorageQuota("full".into()));
    w.sync().await;
    assert!(w.pair().paused);
    w.write("b.txt", "b");
    w.drive.fail_next(Op::Upload, DriveError::Unknown("boom".into()));
    assert_eq!(RunStatus::Partial, w.sync().await.status);
    assert!(!w.pair().paused);
}

#[tokio::test]
async fn a_pause_of_the_persons_own_outlives_a_sync_that_worked() {
    let w = World::new();
    w.engine
        .store()
        .lock()
        .set_paused(&w.pair_id, true, None)
        .unwrap();
    assert_eq!(RunStatus::Success, w.sync().await.status);
    assert!(w.pair().paused);
}

#[tokio::test]
async fn a_missing_drive_folder_fails_clearly_and_deletes_nothing() {
    let w = World::new();
    w.write("a.txt", "a");
    w.sync().await;
    w.drive.trash_path("Sync");
    let r = w.sync().await;
    assert_eq!(
        (RunStatus::Failed, Some(ErrorKind::NotFound)),
        (r.status, r.error_kind)
    );
    assert!(r.message.unwrap().contains("no longer exists"));
    assert_eq!(map(&[("a.txt", "a")]), w.local_files());
}

// ---------------------------------------------------------------- interruption (FR-B3, FR-B4)

#[tokio::test]
async fn a_cancelled_run_keeps_finished_files_and_the_next_run_does_only_the_rest() {
    let w = Arc::new(World::with(
        |_| {},
        Some(Box::new(|m| {
            Arc::new(Slow {
                inner: m,
                delay: Duration::from_millis(60),
                hang_downloads: false,
                hang_listing: false,
            })
        })),
    ));
    for i in 0..12 {
        w.write(&format!("f{i:02}.txt"), &format!("{i}"));
    }
    let runner = {
        let w = w.clone();
        tokio::spawn(async move { w.sync().await })
    };
    // Stop once a few uploads are done.
    loop {
        tokio::time::sleep(Duration::from_millis(20)).await;
        if w.drive.calls("Upload") >= 4 {
            break;
        }
    }
    w.engine.cancel(&w.pair_id);
    let first = runner.await.unwrap();
    assert_eq!(RunStatus::Cancelled, first.status);
    let done = w.drive_files().len();
    assert!((1..12).contains(&done), "some but not all uploaded: {done}");

    let before = w.drive.calls("Upload");
    assert_eq!(RunStatus::Success, w.sync().await.status);
    assert_eq!(12, w.drive_files().len());
    assert_eq!(
        12 - done as u32,
        w.drive.calls("Upload") - before,
        "finished files are not uploaded again"
    );
}

#[tokio::test]
async fn a_run_that_stops_moving_is_abandoned() {
    let config = EngineConfig {
        device_name: "Pixel".into(),
        stall_limit: Duration::from_millis(300),
        watchdog_tick: Duration::from_millis(50),
        ..EngineConfig::default()
    };
    let w = World::with_config(
        |_| {},
        Some(Box::new(|m| {
            Arc::new(Slow {
                inner: m,
                delay: Duration::ZERO,
                hang_downloads: true,
                hang_listing: false,
            })
        })),
        config,
    );
    w.put_drive("stuck.bin", "x");
    let r = w.sync().await;
    assert_eq!(
        (
            RunStatus::Failed,
            Some(STALLED.to_owned()),
            Some(ErrorKind::Network)
        ),
        (r.status, r.message, r.error_kind)
    );
    assert!(!w.engine.is_running(&w.pair_id));
}

/// E2E 2026-10, on a phone: a run stuck in a step that never looked at the stop flag kept
/// "Syncing" for 40 minutes; Stop, Pause and the 15-minute watchdog all only raised the flag.
/// Stopping now ends the run whatever step it is in.
#[tokio::test]
async fn stop_ends_a_run_stuck_while_listing_drive() {
    let w = Arc::new(World::with(
        |_| {},
        Some(Box::new(|m| {
            Arc::new(Slow {
                inner: m,
                delay: Duration::ZERO,
                hang_downloads: false,
                hang_listing: true,
            })
        })),
    ));
    let runner = {
        let w = w.clone();
        tokio::spawn(async move { w.sync().await })
    };
    while !w.engine.is_running(&w.pair_id) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    w.engine.cancel(&w.pair_id);
    let r = tokio::time::timeout(Duration::from_secs(5), runner)
        .await
        .expect("the run ends once stopped")
        .unwrap();
    assert_eq!(RunStatus::Cancelled, r.status);
    assert!(!w.engine.is_running(&w.pair_id));
}

/// A first sync compares every file both sides have by content, in one go (5.3 GB for one real
/// folder). Stop used to end the run but leave those reads going until the last file.
#[tokio::test]
async fn stop_ends_a_runs_content_check_between_files() {
    let w = Arc::new(World::new());
    for i in 0..40 {
        w.write(&format!("f{i}.txt"), &format!("same {i}"));
        w.put_drive(&format!("f{i}.txt"), &format!("same {i}"));
    }
    let slow = Arc::new(SlowOpens {
        delay: Duration::from_millis(50),
        ..SlowOpens::default()
    });
    *w.env.slow_opens.lock().unwrap() = Some(slow.clone());
    let runner = {
        let w = w.clone();
        tokio::spawn(async move { w.sync().await })
    };
    while slow.opened.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    w.engine.cancel(&w.pair_id);
    let r = tokio::time::timeout(Duration::from_secs(5), runner)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(RunStatus::Cancelled, r.status);
    // Long enough for the rest of the 40 files, had the reads carried on.
    tokio::time::sleep(Duration::from_millis(800)).await;
    let opened = slow.opened.load(Ordering::SeqCst);
    assert!(opened <= 8, "{opened} of 40 files read after Stop");
}

#[tokio::test]
async fn a_run_stuck_while_listing_drive_is_abandoned() {
    let config = EngineConfig {
        device_name: "Pixel".into(),
        stall_limit: Duration::from_millis(300),
        watchdog_tick: Duration::from_millis(50),
        ..EngineConfig::default()
    };
    let w = World::with_config(
        |_| {},
        Some(Box::new(|m| {
            Arc::new(Slow {
                inner: m,
                delay: Duration::ZERO,
                hang_downloads: false,
                hang_listing: true,
            })
        })),
        config,
    );
    let r = tokio::time::timeout(Duration::from_secs(5), w.sync())
        .await
        .expect("the watchdog ends it");
    assert_eq!(
        (RunStatus::Failed, Some(STALLED.to_owned())),
        (r.status, r.message)
    );
}

/// On a phone, 2026-10-29: previewing a 12,000-file folder already on Drive hashed every
/// file, and the sync started from the preview hashed them all again. A file whose size and time
/// are unchanged since the preview is not read again.
#[tokio::test]
async fn the_sync_after_a_preview_reuses_its_hashes() {
    let w = World::new();
    w.put_drive("a.txt", "hello");
    w.write("a.txt", "hello");
    let preview = w.engine.preview(&w.pair_id).await.unwrap();
    let s = &preview.plan.summary;
    assert_eq!(0, s.uploads + s.downloads + s.conflicts);

    // Same size and time, different bytes: only a file read again would notice.
    let p = w.path("a.txt");
    let mtime = filetime::FileTime::from_last_modification_time(&std::fs::metadata(&p).unwrap());
    std::fs::write(&p, "HELLO").unwrap();
    filetime::set_file_mtime(&p, mtime).unwrap();

    let r = w.engine.sync(&w.pair_id, Trigger::Preview).await;
    assert_eq!(RunStatus::Success, r.status);
    let s = r.summary.unwrap();
    assert_eq!(
        0,
        s.uploads + s.downloads + s.conflicts,
        "planned from the preview's hash"
    );
}

/// Android may go on listing a file it has just written as empty, though all of it is there (#214).
#[tokio::test]
async fn a_file_listed_as_empty_goes_up_with_the_size_it_was_read_with() {
    let w = World::new();
    let lists = Arc::new(SlowOpens::default());
    *lists.listed_empty.lock().unwrap() = vec!["new.txt".into()];
    *w.env.slow_opens.lock().unwrap() = Some(lists.clone());
    w.write("new.txt", "all of it");
    let r = w.sync().await;
    assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
    assert_eq!(vec![Some(9)], w.drive.sizes_told());
    let stats = w.engine.store().lock().runs(Some(&w.pair_id), 1).unwrap()[0]
        .stats
        .clone();
    assert_eq!((1, 9), (stats.uploaded, stats.bytes_up));

    // Nor is it another file once the disk lists it rightly.
    lists.listed_empty.lock().unwrap().clear();
    let again = w.sync().await;
    assert!(again.summary.unwrap().is_empty(), "nothing left to do");
    assert_eq!(1, w.drive.sizes_told().len());
}

/// On a phone, 2026-10-29: two .xlsx files stopped a run with "Drive reported md5 … but the
/// device file hashes to …", which left the user nothing to do.
#[tokio::test]
async fn a_file_saved_just_before_its_upload_syncs_without_an_error() {
    let w = World::with(
        |_| {},
        Some(Box::new(|m| {
            Arc::new(Saving {
                inner: m,
                saves: Mutex::new(Some((Some("saved again"), None))),
            })
        })),
    );
    w.write("book.xlsx", "first");
    let r = w.sync().await;
    assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
    assert_eq!(
        "saved again",
        String::from_utf8(w.drive.content("Sync/book.xlsx").unwrap()).unwrap()
    );
    let again = w.sync().await;
    assert_eq!(RunStatus::Success, again.status);
    assert!(again.summary.unwrap().is_empty(), "nothing left to do");
}

#[tokio::test]
async fn a_file_still_being_saved_uploads_its_final_version_next_time() {
    let w = World::with(
        |_| {},
        Some(Box::new(|m| {
            Arc::new(Saving {
                inner: m,
                saves: Mutex::new(Some((None, Some("final version")))),
            })
        })),
    );
    w.write("book.xlsx", "first");
    let r = w.sync().await;
    assert_eq!(
        RunStatus::Success,
        r.status,
        "a warning, not a failure: {:?}",
        r.message
    );
    let next = w.sync().await;
    assert_eq!(RunStatus::Success, next.status);
    let s = next.summary.unwrap();
    assert_eq!(
        (1, 0),
        (s.uploads, s.conflicts),
        "uploaded over, no conflict copy"
    );
    assert_eq!(
        "final version",
        String::from_utf8(w.drive.content("Sync/book.xlsx").unwrap()).unwrap()
    );
}

/// Drive received the bytes damaged while the device file stayed the same: that is not a file
/// still being saved. The upload is sent again, and the run ends with Drive holding the right bytes.
#[tokio::test]
async fn an_upload_drive_received_damaged_is_sent_again() {
    let w = World::with(|_| {}, Some(Damaging::wrap("book.xlsx", 1, false)));
    w.write("book.xlsx", "first");
    let r = w.sync().await;
    assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
    assert_eq!(
        "first",
        String::from_utf8(w.drive.content("Sync/book.xlsx").unwrap()).unwrap()
    );
    let again = w.sync().await;
    assert_eq!(RunStatus::Success, again.status);
    assert!(again.summary.unwrap().is_empty(), "nothing left to do");
}

/// Damaged every time in this run: an error that says so (not "still being saved"), and the next
/// sync uploads over Wasl's damaged copy instead of keeping both as a conflict.
#[tokio::test]
async fn an_upload_damaged_twice_fails_and_the_next_sync_replaces_it() {
    let w = World::with(|_| {}, Some(Damaging::wrap("book.xlsx", 2, false)));
    w.write("book.xlsx", "first");
    let r = w.sync().await;
    assert_eq!(RunStatus::Partial, r.status);
    let message = r.message.unwrap_or_default();
    assert!(message.contains("damaged"), "{message}");
    let events = w.engine.store().lock().run_events(&r.run_id).unwrap();
    assert!(
        events.iter().all(|e| !e.message.contains("still being saved")),
        "not reported as a file still being saved: {events:?}"
    );
    let next = w.sync().await;
    assert_eq!(RunStatus::Success, next.status, "{:?}", next.message);
    let s = next.summary.unwrap();
    assert_eq!(
        (1, 0),
        (s.uploads, s.conflicts),
        "uploaded over, no conflict copy"
    );
    assert_eq!(
        "first",
        String::from_utf8(w.drive.content("Sync/book.xlsx").unwrap()).unwrap()
    );
}

/// Deleted on the device while it uploaded: the run says so, rather than promising the next sync
/// uploads a newer version (the next sync sees the file gone and treats it as deleted).
#[tokio::test]
async fn a_file_deleted_while_uploading_is_reported_as_deleted() {
    let w = World::with(|_| {}, Some(Damaging::wrap("book.xlsx", 1, true)));
    // Another file, so the folder isn't left empty (an emptied folder stops the next sync to ask).
    w.write("notes.txt", "stays");
    w.write("book.xlsx", "first");
    let r = w.sync().await;
    let events = w.engine.store().lock().run_events(&r.run_id).unwrap();
    let skip = events
        .iter()
        .find(|e| e.key.as_deref() == Some("book.xlsx") && e.action == "SKIP")
        .expect("a skip event for the file");
    assert!(skip.message.contains("Deleted on the device"), "{}", skip.message);
    let next = w.sync().await;
    assert_eq!(RunStatus::Success, next.status, "{:?}", next.message);
    assert_eq!(0, next.summary.unwrap().uploads, "nothing is uploaded again");
}

/// On a phone, 2026-10-29: a scheduled run stayed "Syncing" for two hours. Android stopped
/// the worker, which drops the engine's future mid-run; nothing closed the run or freed the pair,
/// so every later sync of it was skipped as already running until the app was killed.
#[tokio::test]
async fn a_run_whose_caller_gives_up_is_closed_and_frees_the_pair() {
    let w = World::with(
        |_| {},
        Some(Box::new(|m| {
            Arc::new(Slow {
                inner: m,
                delay: Duration::ZERO,
                hang_downloads: false,
                hang_listing: true,
            })
        })),
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(200), w.sync())
            .await
            .is_err(),
        "the run hangs while listing"
    );
    assert!(!w.engine.is_running(&w.pair_id), "the pair is free again");
    let runs = w.engine.store().lock().runs(Some(&w.pair_id), 10).unwrap();
    assert_eq!(1, runs.len());
    assert_eq!(RunStatus::Cancelled, runs[0].status);
    assert!(runs[0].ended_at.is_some(), "the run is closed, not left syncing");
}

#[tokio::test]
async fn stale_runs_from_a_killed_process_are_closed() {
    let w = World::new();
    w.engine
        .store()
        .lock()
        .start_run("ghost", &w.pair_id, "schedule", 1)
        .unwrap();
    assert_eq!(1, w.engine.recover().unwrap());
    assert_eq!(
        RunStatus::Cancelled,
        w.engine.store().lock().run("ghost").unwrap().unwrap().status
    );
}

// ---------------------------------------------------------------- conditions (FR-P4)

#[tokio::test]
async fn conditions_hold_scheduled_runs_but_not_manual_ones() {
    let w = World::with(
        |p| {
            p.conditions = Conditions {
                wifi_only: true,
                ..Conditions::none()
            }
        },
        None,
    );
    w.write("a.txt", "a");
    *w.env.device.lock().unwrap() = DeviceState {
        wifi: false,
        ..DeviceState::unrestricted()
    };
    let r = w.engine.sync(&w.pair_id, Trigger::Schedule).await;
    assert_eq!(
        (RunStatus::Skipped, Some(Blocker::WaitingForWifi)),
        (r.status, r.blocker)
    );
    assert_eq!(
        RunStatus::Skipped,
        w.engine.sync(&w.pair_id, Trigger::Automation).await.status,
        "automation is not manual"
    );
    assert_eq!(
        RunStatus::Success,
        w.sync().await.status,
        "Sync now overrides the pair's conditions"
    );

    *w.env.device.lock().unwrap() = DeviceState {
        online: false,
        ..DeviceState::unrestricted()
    };
    assert_eq!(
        Some(Blocker::Offline),
        w.sync().await.blocker,
        "but not a missing connection"
    );
}

#[tokio::test]
async fn a_pair_never_runs_twice_at_once() {
    let w = Arc::new(World::with(
        |_| {},
        Some(Box::new(|m| {
            Arc::new(Slow {
                inner: m,
                delay: Duration::from_millis(100),
                hang_downloads: false,
                hang_listing: false,
            })
        })),
    ));
    w.write("a.txt", "a");
    let a = {
        let w = w.clone();
        tokio::spawn(async move { w.sync().await })
    };
    tokio::time::sleep(Duration::from_millis(30)).await;
    let b = w.sync().await;
    assert_eq!(
        (RunStatus::Skipped, Some("Already running".to_owned())),
        (b.status, b.message)
    );
    assert_eq!(RunStatus::Success, a.await.unwrap().status);
}

/// #94: a run takes its pair's place before it reads the pair, and a folder change checks and
/// saves under the same lock. So the change can't slip in while a run holds the pair (the run
/// would sync the old folder, then clear the new folder's preview hold), and a run that starts
/// after it reads the moved pair and waits for its preview.
#[tokio::test]
async fn a_folder_change_is_refused_while_the_pair_runs_and_holds_the_next_run() {
    let w = Arc::new(World::with(
        |_| {},
        Some(Box::new(|m| {
            Arc::new(Slow {
                inner: m,
                delay: Duration::ZERO,
                hang_downloads: false,
                hang_listing: true,
            })
        })),
    ));
    let runner = {
        let w = w.clone();
        tokio::spawn(async move { w.sync().await })
    };
    while !w.engine.is_running(&w.pair_id) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let mut renamed = w.pair();
    renamed.name = "Renamed".into();
    assert!(
        !w.engine.update_pair(&renamed).unwrap(),
        "a new name is saved while the pair runs"
    );
    let mut moved = w.pair();
    moved.local_root = format!("{}-moved", moved.local_root);
    // Typed, so the pair rules don't have to recognise it by its words (#60).
    assert!(
        matches!(
            w.engine.update_pair(&moved),
            Err(wasl_engine::EngineError::PairSyncing { ref pair }) if pair == &renamed.name
        ),
        "a new folder waits for the run"
    );
    assert_eq!(renamed.local_root, w.pair().local_root);

    w.engine.cancel(&w.pair_id);
    tokio::time::timeout(Duration::from_secs(5), runner)
        .await
        .expect("the run ends once stopped")
        .unwrap();
    assert!(
        w.engine.update_pair(&moved).unwrap(),
        "the pair moves once it is free"
    );
    assert!(w.pair().status.hold_for_preview);
    let r = w.sync().await;
    assert_eq!(RunStatus::Skipped, r.status, "the next run waits for its preview");
    assert!(
        w.pair().status.hold_for_preview,
        "nothing cleared the hold: {:?}",
        r.message
    );
}

// ---------------------------------------------------------------- the scheduler's own-write check

/// Issue #88: the scheduler drops a folder event whose path is as the last sync left it, so a
/// run's own download doesn't run the pair again, and an edit made after it does.
#[tokio::test]
async fn a_downloaded_file_is_as_last_synced_until_someone_edits_it() {
    let w = World::new();
    w.put_drive("a.txt", "from drive");
    w.put_drive("Q&A: what?.txt", "answer");
    assert_eq!(RunStatus::Success, w.sync().await.status);
    let id = w.pair_id.clone();
    assert!(w.engine.as_last_synced(&id, "a.txt"), "the run's own download");
    assert!(
        w.engine.as_last_synced(&id, "Q&A： what？.txt"),
        "by its local name"
    );
    assert!(
        w.engine.as_last_synced(&id, "a.txt.part"),
        "nothing where the baseline has nothing"
    );
    assert!(
        !w.engine.as_last_synced(&id, ""),
        "the folder itself names no change"
    );

    w.write("a.txt", "edited right after the download");
    assert!(
        !w.engine.as_last_synced(&id, "a.txt"),
        "an edit to the downloaded file"
    );
    w.write("new.txt", "new");
    assert!(!w.engine.as_last_synced(&id, "new.txt"), "a new file");
    w.remove("Q&A： what？.txt");
    assert!(
        !w.engine.as_last_synced(&id, "Q&A： what？.txt"),
        "a deleted file"
    );
}

/// A coarse file clock can give an edit made just after a run the time the run recorded, so a
/// file modified within 2 s of the last run is never taken as synced (git's racy-clean rule).
#[tokio::test]
async fn a_file_modified_near_the_last_run_is_never_as_last_synced() {
    let w = World::new();
    let now_s = w.clock.0.load(Ordering::SeqCst) / 1000;
    for (rel, secs) in [("fresh.txt", now_s), ("older.txt", now_s - 3600)] {
        w.write(rel, rel);
        filetime::set_file_mtime(w.path(rel), filetime::FileTime::from_unix_time(secs, 0)).unwrap();
    }
    assert_eq!(RunStatus::Success, w.sync().await.status);
    let id = w.pair_id.clone();
    assert!(
        !w.engine.as_last_synced(&id, "fresh.txt"),
        "modified as the run recorded it"
    );
    assert!(
        w.engine.as_last_synced(&id, "older.txt"),
        "modified an hour before"
    );
}

// ---------------------------------------------------------------- a file Android won't open (#127)

/// `w` with every file refused by its path, and the folder the copies are made in.
fn read_by_copies(w: &World) -> (Arc<SlowOpens>, std::path::PathBuf) {
    let dir = w.dir.path().join("copies");
    let opens = SlowOpens::copying(&dir);
    *w.env.slow_opens.lock().unwrap() = Some(opens.clone());
    (opens, dir)
}

fn left_in(dir: &std::path::Path) -> usize {
    std::fs::read_dir(dir).unwrap().count()
}

/// A file that can only be read through a copy was copied once to hash it and again to send it.
#[tokio::test]
async fn files_read_through_a_copy_are_copied_once_each() {
    let w = World::new();
    let (opens, dir) = read_by_copies(&w);
    for i in 0..9 {
        w.write(&format!("f{i}.txt"), &format!("text {i}"));
    }
    let r = w.sync().await;
    assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
    assert_eq!(w.local_files(), w.drive_files());
    assert_eq!(9, opens.copies.load(Ordering::SeqCst), "one copy for each file");

    w.write("f3.txt", "text 3, edited");
    assert_eq!(RunStatus::Success, w.sync().await.status);
    assert_eq!(w.local_files(), w.drive_files());
    assert_eq!(10, opens.copies.load(Ordering::SeqCst), "one more for the edit");
    assert_eq!(0, left_in(&dir), "every copy is deleted");
}

/// Saved again between the hash and the upload: the copy that was hashed is out of date, so a new
/// one is made and hashed, and Drive has the text of the last save.
#[tokio::test]
async fn a_file_saved_after_its_copy_was_hashed_is_copied_and_hashed_again() {
    let w = World::new();
    let (opens, dir) = read_by_copies(&w);
    w.write("todo.txt", "first");
    let path = w.path("todo.txt");
    *opens.after_copy.lock().unwrap() = Some(Box::new(move || {
        std::fs::write(path, "saved again").unwrap();
    }));
    let r = w.sync().await;
    assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
    assert_eq!(map(&[("todo.txt", "saved again")]), w.drive_files());
    assert_eq!(2, opens.copies.load(Ordering::SeqCst));
    assert_eq!(0, left_in(&dir));
    let next = w.sync().await;
    assert_eq!(RunStatus::Success, next.status);
    let s = next.summary.unwrap();
    assert_eq!((0, 0), (s.uploads, s.conflicts), "Drive has it already");

    // The same for the copy an edited file is compared by, while the sync is planned.
    w.write("todo.txt", "edited");
    let before = opens.copies.load(Ordering::SeqCst);
    let path = w.path("todo.txt");
    *opens.after_copy.lock().unwrap() = Some(Box::new(move || {
        std::fs::write(path, "edited once more").unwrap();
    }));
    assert_eq!(RunStatus::Success, w.sync().await.status);
    assert_eq!(map(&[("todo.txt", "edited once more")]), w.drive_files());
    assert_eq!(2, opens.copies.load(Ordering::SeqCst) - before);
    assert_eq!(0, left_in(&dir));
}

/// Saved again before the upload, and uploaded as it is now: a pair that removes what it uploaded
/// removes that version. Recorded with the size and time of the earlier one, it stayed for good.
#[tokio::test]
async fn a_file_saved_after_its_copy_was_hashed_is_removed_once_it_is_uploaded() {
    let w = World::with(|p| p.method = SyncMode::UploadThenDelete, None);
    let (opens, _dir) = read_by_copies(&w);
    w.write("photo.jpg", "first");
    let path = w.path("photo.jpg");
    *opens.after_copy.lock().unwrap() = Some(Box::new(move || {
        std::fs::write(path, "saved again").unwrap();
    }));
    assert_eq!(RunStatus::Success, w.sync().await.status);
    assert_eq!(map(&[("photo.jpg", "saved again")]), w.drive_files());
    assert_eq!(None, w.read("photo.jpg"), "removed after its upload");
}

/// Drive received it damaged: the same copy goes up again, and an upload that fails for good
/// leaves no copy behind.
#[tokio::test]
async fn an_upload_sent_again_uses_the_copy_it_has() {
    for (damaged, status) in [(1, RunStatus::Success), (2, RunStatus::Partial)] {
        let w = World::with(|_| {}, Some(Damaging::wrap("book.xlsx", damaged, false)));
        let (opens, dir) = read_by_copies(&w);
        w.write("book.xlsx", "first");
        let r = w.sync().await;
        assert_eq!(status, r.status, "{:?}", r.message);
        assert_eq!(1, opens.copies.load(Ordering::SeqCst), "damaged {damaged} times");
        assert_eq!(0, left_in(&dir));
    }
}

/// A cancel in the middle of the uploads deletes the copies they were reading.
#[tokio::test]
async fn a_cancelled_upload_leaves_no_copy_behind() {
    let w = Arc::new(World::with(
        |_| {},
        Some(Box::new(|m| {
            Arc::new(Slow {
                inner: m,
                delay: Duration::from_secs(600),
                hang_downloads: false,
                hang_listing: false,
            })
        })),
    ));
    let (opens, dir) = read_by_copies(&w);
    for i in 0..4 {
        w.write(&format!("f{i}.txt"), &format!("{i}"));
    }
    let runner = {
        let w = w.clone();
        tokio::spawn(async move { w.sync().await })
    };
    let wait = |what: &'static str, there: Box<dyn Fn() -> bool>| async move {
        for _ in 0..1000 {
            if there() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{what}");
    };
    let (o, d) = (opens.clone(), dir.clone());
    let uploading = move || o.copies.load(Ordering::SeqCst) > 0 && left_in(&d) > 0;
    wait("no upload has started", Box::new(uploading)).await;
    // Past the hashing: the uploads themselves are under way.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(left_in(&dir) > 0, "the uploads hold their copies");
    w.engine.cancel(&w.pair_id);
    assert_eq!(RunStatus::Cancelled, runner.await.unwrap().status);
    wait("a copy is left", Box::new(move || left_in(&dir) == 0)).await;
}

/// A folder-picker pair without All files access: Android refused to open the changed files by
/// their path, and the whole run failed as "Android removed access" with no file named.
#[tokio::test]
async fn a_changed_file_the_device_refuses_to_read_is_skipped_by_name_and_the_rest_syncs() {
    let w = World::new();
    w.write("todo.txt", "first");
    w.write("plan.md", "first");
    assert_eq!(RunStatus::Success, w.sync().await.status);

    w.write("todo.txt", "changed on the phone");
    w.write("plan.md", "changed on the phone too");
    let opens = Arc::new(SlowOpens::default());
    opens.denied.lock().unwrap().push("todo.txt".into());
    *w.env.slow_opens.lock().unwrap() = Some(opens.clone());

    let r = w.sync().await;
    // Not a silent Success: the run and the pair say a file was left out, and which.
    assert_eq!(RunStatus::Partial, r.status, "{:?}", r.message);
    let message = r.message.clone().unwrap_or_default();
    assert!(
        message.contains("Couldn't read todo.txt on the device") && message.contains("Permission denied"),
        "{message}"
    );
    let pair = w.pair();
    assert_eq!(Some(RunStatus::Partial), pair.status.last_status);
    assert_ne!(Some(ErrorKind::Permission), pair.status.last_error_kind);
    assert_eq!(
        "changed on the phone too",
        String::from_utf8(w.drive.content("Sync/plan.md").unwrap()).unwrap(),
        "the other file still syncs"
    );
    assert_eq!(
        "first",
        String::from_utf8(w.drive.content("Sync/todo.txt").unwrap()).unwrap(),
        "nothing happens to the unreadable file"
    );
    let events = w.engine.store().lock().run_events(&r.run_id).unwrap();
    assert!(
        events.iter().any(|e| e.level == wasl_store::EventLevel::Warn
            && e.message.contains("Couldn't read todo.txt on the device")
            && e.message.contains("Permission denied")),
        "the log names the file and why: {events:?}"
    );

    opens.denied.lock().unwrap().clear();
    let next = w.sync().await;
    assert_eq!(RunStatus::Success, next.status, "{:?}", next.message);
    assert_eq!(
        "changed on the phone",
        String::from_utf8(w.drive.content("Sync/todo.txt").unwrap()).unwrap()
    );
}

/// Somebody saves a file in the very moment a download gets its name. Theirs stays, and the next run
/// sees two versions and keeps both.
#[tokio::test]
async fn a_file_saved_in_the_moment_a_download_arrives_is_never_lost() {
    for (had_it, before) in [(false, true), (true, true), (false, false), (true, false)] {
        let what = format!("had it: {had_it}, before the swap: {before}");
        let w = World::new();
        w.write(if had_it { "n.txt" } else { "other.txt" }, "the first");
        assert_eq!(RunStatus::Success, w.sync().await.status);
        w.put_drive("n.txt", "from Drive");
        let opens = Arc::new(SlowOpens::default());
        let place = w.path("n.txt");
        let moment = if before {
            &opens.before_swap
        } else {
            &opens.after_swap
        };
        *moment.lock().unwrap() = Some(Box::new(move || std::fs::write(place, "by hand!!!").unwrap()));
        *w.env.slow_opens.lock().unwrap() = Some(opens.clone());
        w.sync().await;
        assert!(moment.lock().unwrap().is_none(), "{what}");
        assert_eq!("by hand!!!", w.local_files()["n.txt"], "{what}");

        for _ in 0..2 {
            assert_eq!(RunStatus::Success, w.sync().await.status, "{what}");
        }
        let texts: Vec<_> = w.local_files().into_values().collect();
        assert_eq!(w.local_files(), w.drive_files(), "{what}");
        assert!(texts.contains(&"by hand!!!".to_string()), "{what}: {texts:?}");
        assert!(
            !before || texts.contains(&"from Drive".to_string()),
            "{what}: {texts:?}"
        );
    }
}

/// A file moved or deleted between the scan and the read (an app saving through a temp file and a
/// rename) failed the whole folder-picker pair with Android's raw error (#154). It is skipped by
/// name, the rest syncs, the run doesn't fail, and the next run picks it up.
#[tokio::test]
async fn a_file_that_vanishes_between_the_scan_and_the_read_is_skipped_not_failed() {
    let w = World::new();
    w.write("statements.xlsx", "first");
    w.write("plan.md", "first");
    assert_eq!(RunStatus::Success, w.sync().await.status);

    w.write("statements.xlsx", "saved again");
    w.write("plan.md", "changed");
    w.write("new.xlsx", "new");
    let opens = Arc::new(SlowOpens::default());
    opens.gone.lock().unwrap().push("statements.xlsx".into());
    opens.gone.lock().unwrap().push("new.xlsx".into());
    *w.env.slow_opens.lock().unwrap() = Some(opens.clone());

    let r = w.sync().await;
    assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
    assert_eq!(
        "changed",
        String::from_utf8(w.drive.content("Sync/plan.md").unwrap()).unwrap(),
        "the rest of the pair syncs"
    );
    let events = w.engine.store().lock().run_events(&r.run_id).unwrap();
    for name in ["statements.xlsx", "new.xlsx"] {
        assert!(
            events.iter().any(|e| e.level == wasl_store::EventLevel::Warn
                && e.message.contains(&format!("{name} was moved or deleted"))),
            "the log names {name} in plain words: {events:?}"
        );
    }
    assert!(
        !events.iter().any(|e| e.level == wasl_store::EventLevel::Error),
        "nothing is logged as an error: {events:?}"
    );
    // Each is a typed `FILE_GONE` event (issue #33), so a screen or an agent words it from the
    // catalogue and the file's name, not from the message above.
    for name in ["statements.xlsx", "new.xlsx"] {
        let ev = events
            .iter()
            .find(|e| e.action == wasl_engine::FILE_GONE && e.key.as_deref() == Some(name))
            .unwrap_or_else(|| panic!("no FILE_GONE event for {name}: {events:?}"));
        let said = wasl_proto::words::render_event(
            &ev.action,
            ev.key.as_deref(),
            "Sync",
            wasl_proto::words::Lang::En,
            Some(&ev.message),
            &[],
            &[],
        )
        .expect("a vanished file has words");
        assert_eq!("error.file_gone", said.key);
        assert_eq!(Some(name), said.values.file.as_deref());
    }
    // And the engine lists them, worded, for the history (issue #56): each file by name with what
    // to do, in either language, and nothing else from the run's log.
    for lang in [wasl_proto::Lang::En, wasl_proto::Lang::Ar] {
        let items = w.engine.run_items(&r.run_id, lang).unwrap();
        let mut names: Vec<_> = items.iter().filter_map(|i| i.path.clone()).collect();
        names.sort();
        assert_eq!(vec!["new.xlsx", "statements.xlsx"], names, "{items:?}");
        for item in &items {
            assert_eq!("FILE_GONE", item.action);
            assert_eq!("error.file_gone", item.words.key);
            assert_eq!(item.path.as_deref(), item.words.values.file.as_deref());
            assert_eq!(Some("Sync"), item.words.values.folder.as_deref());
            assert_eq!(
                Some(wasl_proto::fix_words(wasl_proto::Fix::Retry, lang)),
                item.fix_words.as_deref()
            );
        }
    }
    // A run that isn't there is not found.
    assert!(matches!(
        w.engine.run_items("no-such-run", wasl_proto::Lang::En),
        Err(wasl_engine::EngineError::NotFound(_))
    ));

    opens.gone.lock().unwrap().clear();
    let next = w.sync().await;
    assert_eq!(RunStatus::Success, next.status, "{:?}", next.message);
    // A run that left nothing out lists nothing.
    assert!(
        w.engine
            .run_items(&next.run_id, wasl_proto::Lang::En)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        "saved again",
        String::from_utf8(w.drive.content("Sync/statements.xlsx").unwrap()).unwrap(),
        "the next run picks it up"
    );
    assert_eq!(
        "new",
        String::from_utf8(w.drive.content("Sync/new.xlsx").unwrap()).unwrap()
    );
}

/// The pair's folder itself gone mid-run (a memory card taken out): every file reads as missing.
/// That fails the run with a clear message, not a Success with every file skipped (#154 review).
#[tokio::test]
async fn a_folder_gone_mid_run_fails_the_run_instead_of_skipping_every_file() {
    let w = World::new();
    w.write("a.txt", "first");
    assert_eq!(RunStatus::Success, w.sync().await.status);

    w.write("a.txt", "changed");
    w.write("b.txt", "new");
    let opens = Arc::new(SlowOpens::default());
    opens
        .gone
        .lock()
        .unwrap()
        .extend(["a.txt".to_owned(), "b.txt".to_owned()]);
    *opens.root_listings_left.lock().unwrap() = Some(1); // the scan's listing, then the card is out
    *w.env.slow_opens.lock().unwrap() = Some(opens.clone());

    let r = w.sync().await;
    assert_eq!(RunStatus::Failed, r.status, "{:?}", r.message);
    let message = r.message.unwrap_or_default();
    assert!(message.contains("isn't there any more"), "{message}");
    // Typed, so the folder's words are "the folder is missing" and never a guess from the message
    // (issue #33); it needs the person at once, so it is not a failure to retry.
    assert_eq!(Some(ErrorKind::FolderMissing), w.pair().status.last_error_kind);
    assert!(!ErrorKind::FolderMissing.transient());
    // The run keeps its own kind, so the history words it from its cause long after the folder's
    // status has moved on (issue #57); a run that went well keeps none.
    let pair_id = w.pair().id;
    let kept = w.engine.store().lock().runs(Some(&pair_id), 10).unwrap();
    assert_eq!(Some(ErrorKind::FolderMissing), kept[0].error_kind, "{kept:?}");
    assert_eq!(RunStatus::Success, kept[1].status);
    assert_eq!(None, kept[1].error_kind);
}

#[tokio::test]
async fn a_new_file_the_device_refuses_to_read_fails_alone_not_as_lost_access() {
    let w = World::new();
    w.write("a.txt", "first");
    assert_eq!(RunStatus::Success, w.sync().await.status);

    w.write("new.txt", "made by another app");
    w.write("b.txt", "also new");
    let opens = Arc::new(SlowOpens::default());
    opens.denied.lock().unwrap().push("new.txt".into());
    *w.env.slow_opens.lock().unwrap() = Some(opens.clone());

    let r = w.sync().await;
    assert_eq!(RunStatus::Partial, r.status, "{:?}", r.message);
    let message = r.message.unwrap_or_default();
    assert!(message.contains("new.txt"), "{message}");
    assert_ne!(
        Some(ErrorKind::Permission),
        w.pair().status.last_error_kind,
        "{message}"
    );
    assert!(
        w.drive_files().contains_key("b.txt"),
        "the other file still uploads"
    );
}

/// #139: a Google Doc `Report` next to a real `Report.docx` ("Save as Google Docs" leaves both).
/// The export must never take the real file's local name, and nothing is uploaded from it.
#[tokio::test]
async fn a_google_doc_next_to_a_same_named_docx_never_replaces_the_real_file() {
    let w = World::new();
    w.put_drive("Report.docx", "real docx bytes");
    w.drive.put_google_doc("Sync/Report", GOOGLE_DOC);
    let first = w.sync_from_preview().await;
    assert_eq!(RunStatus::Success, first.status, "{:?}", first.message);
    for _ in 0..3 {
        let r = w.sync().await;
        assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
    }
    assert_eq!(
        Some("real docx bytes".to_owned()),
        w.drive_files().get("Report.docx").cloned(),
        "the real Report.docx on Drive is never replaced by the export"
    );
    assert_eq!(Some("real docx bytes".to_owned()), w.read("Report.docx"));
    let exports: Vec<String> = w
        .local_files()
        .into_keys()
        .filter(|p| p.starts_with("Report") && p != "Report.docx")
        .collect();
    assert_eq!(
        1,
        exports.len(),
        "the export is kept under its own name: {exports:?}"
    );
}

/// #142: a folder trashed on Drive while the device added a file in it.
#[tokio::test]
async fn a_folder_deleted_on_drive_with_a_new_file_here_is_recreated_and_settles() {
    let w = World::new();
    w.put_drive("D/a.txt", "a");
    w.put_drive("other.txt", "o");
    assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
    w.write("D/new.txt", "only here");
    assert!(w.drive.trash_path("Sync/D"));
    let r = w.sync().await;
    assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
    assert_eq!(Some("only here".to_owned()), w.read("D/new.txt"));
    assert_eq!(
        Some("only here".to_owned()),
        w.drive_files().get("D/new.txt").cloned(),
        "the new file reaches Drive"
    );
    assert_eq!(
        None,
        w.read("D/a.txt"),
        "the synced file follows Drive's deletion"
    );
    assert!(
        !w.drive_files().contains_key("D/a.txt"),
        "and is not uploaded again"
    );
    let r = w.sync().await;
    assert_eq!(RunStatus::Success, r.status, "the pair settles: {:?}", r.message);
}

/// #142, nested: the new file is two folders down.
#[tokio::test]
async fn a_folder_deleted_on_drive_with_a_new_file_deeper_here_is_recreated_to_that_depth() {
    let w = World::new();
    w.put_drive("D/a.txt", "a");
    w.put_drive("D/sub/b.txt", "b");
    w.put_drive("other.txt", "o");
    assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
    w.write("D/sub/new.txt", "only here");
    assert!(w.drive.trash_path("Sync/D"));
    let r = w.sync().await;
    assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
    let drive = w.drive_files();
    assert_eq!(Some("only here"), drive.get("D/sub/new.txt").map(String::as_str));
    assert!(
        !drive.contains_key("D/a.txt") && !drive.contains_key("D/sub/b.txt"),
        "{drive:?}"
    );
    assert_eq!((None, None), (w.read("D/a.txt"), w.read("D/sub/b.txt")));
    let r = w.sync().await;
    assert_eq!(RunStatus::Success, r.status, "the pair settles: {:?}", r.message);
}

/// #142, edited: a synced file edited here while its folder is trashed on Drive.
#[tokio::test]
async fn a_folder_deleted_on_drive_with_a_file_edited_here_is_recreated_with_the_edit() {
    let w = World::new();
    w.put_drive("D/a.txt", "a");
    w.put_drive("D/b.txt", "b");
    w.put_drive("other.txt", "o");
    assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
    w.write("D/a.txt", "edited here");
    assert!(w.drive.trash_path("Sync/D"));
    let r = w.sync().await;
    assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
    assert_eq!(
        Some("edited here"),
        w.drive_files().get("D/a.txt").map(String::as_str)
    );
    assert_eq!(
        None,
        w.read("D/b.txt"),
        "the unedited file follows Drive's deletion"
    );
    let r = w.sync().await;
    assert_eq!(RunStatus::Success, r.status, "the pair settles: {:?}", r.message);
}

/// `D` was trashed on Drive while the device added `D/new.txt`, so Wasl made `D` again there for it.
/// Then `restored` comes back out of Drive's bin next to it: two folders named `D`.
async fn restored_next_to_the_recreated(touched: bool) -> World {
    restored_in(World::new(), touched).await
}

async fn restored_in(w: World, touched: bool) -> World {
    w.put_drive("D/a.txt", "a");
    w.put_drive("other.txt", "o");
    assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
    let old = w.drive.id_of("Sync/D").unwrap();
    w.write("D/new.txt", "only here");
    assert!(w.drive.trash_path("Sync/D"));
    assert_eq!(RunStatus::Success, w.sync().await.status);
    assert_eq!(
        Some("only here"),
        w.drive_files().get("D/new.txt").map(String::as_str)
    );
    assert!(w.drive.restore(&old, touched));
    w
}

/// Everything the last run said.
fn said(w: &World, r: &wasl_engine::RunOutcome) -> String {
    let events = w.engine.store().lock().run_events(&r.run_id).unwrap();
    events
        .iter()
        .map(|e| e.message.clone())
        .collect::<Vec<_>>()
        .join("\n")
}

/// A folder restored from Drive's bin next to the one Wasl made in its place, and listed first: it
/// is not the folder this device syncs, so nothing in that folder reads as deleted on Drive.
#[tokio::test]
async fn a_folder_restored_next_to_the_recreated_one_never_bins_the_files_here() {
    let w = restored_next_to_the_recreated(true).await;
    w.write("later.txt", "elsewhere");
    let r = w.sync().await;
    assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
    assert_eq!(Some("only here".to_owned()), w.read("D/new.txt"), "stays here");
    let drive = w.drive_files();
    assert_eq!(Some("only here"), drive.get("D/new.txt").map(String::as_str));
    assert_eq!(Some("a"), drive.get("D/a.txt").map(String::as_str));
    assert_eq!(
        Some("elsewhere"),
        drive.get("later.txt").map(String::as_str),
        "the rest syncs"
    );
    let said = said(&w, &r);
    assert!(
        said.contains("1 folder(s) weren't synced") && said.contains("picks them up: D"),
        "{said}"
    );

    // The person puts the restored one's files under another name: both folders sync again.
    assert!(w.drive.move_path("Sync/D", "Sync/D old"));
    let r = w.sync().await;
    assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
    let all = map(&[
        ("D/new.txt", "only here"),
        ("D old/a.txt", "a"),
        ("later.txt", "elsewhere"),
        ("other.txt", "o"),
    ]);
    assert_eq!(all, w.local_files());
    assert_eq!(all, w.drive_files());
}

/// The same with the recreated folder listed first: it keeps syncing, and the run names the other.
#[tokio::test]
async fn the_recreated_folder_keeps_syncing_next_to_a_restored_one() {
    let w = restored_next_to_the_recreated(false).await;
    w.write("D/more.txt", "more");
    let r = w.sync().await;
    assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
    assert_eq!(Some("only here".to_owned()), w.read("D/new.txt"));
    assert_eq!(
        Some("more"),
        w.drive_files().get("D/more.txt").map(String::as_str)
    );
    let said = said(&w, &r);
    assert!(
        said.contains("another item in the same Drive folder has the same name"),
        "{said}"
    );
}

/// A second device that synced the recreated folder keeps its files too, whatever ids an earlier
/// version left in its rows, with the file in the folder itself or in one nested in it.
#[tokio::test]
async fn a_second_device_does_not_take_the_restored_folder_for_the_recreated_one() {
    for (sub, old_rows) in [("", false), ("", true), ("sub/", false), ("sub/", true)] {
        let at = format!("in D/{sub}, rows of an earlier version: {old_rows}");
        let new = format!("D/{sub}new.txt");
        let w = World::new();
        w.put_drive(&format!("D/{sub}a.txt"), "a");
        w.put_drive("other.txt", "o");
        assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
        let phone = w.another_device(None);
        assert_eq!(RunStatus::Success, phone.sync_from_preview().await.status);
        let old = w.drive.id_of("Sync/D").unwrap();
        let mut ids = vec![("D", old.clone())];
        if !sub.is_empty() {
            ids.push(("D/sub", w.drive.id_of("Sync/D/sub").unwrap()));
        }
        w.write(&new, "only here");
        assert!(w.drive.trash_path("Sync/D"));
        assert_eq!(RunStatus::Success, w.sync().await.status);
        assert_eq!(RunStatus::Success, phone.sync().await.status);
        assert_eq!(Some("only here".to_owned()), phone.read(&new), "{at}");
        for (key, old_id) in ids {
            let mut store = phone.engine.store().lock();
            let mut row = store.baseline_entry(&phone.pair_id, key).unwrap().unwrap();
            let now = w.drive.id_of(&format!("Sync/{key}"));
            row.remote_id = if old_rows { Some(old_id) } else { now };
            store.put_baseline(&phone.pair_id, &row).unwrap();
        }

        assert!(w.drive.restore(&old, true));
        let r = phone.sync().await;
        assert_eq!(RunStatus::Success, r.status, "{at}: {:?}", r.message);
        assert_eq!(Some("only here".to_owned()), phone.read(&new), "{at}");
    }
}

/// Files moved from one of the two folders to the other on Drive, a sync at each step: none of them
/// leaves the device, and once one folder holds everything and the other is gone all is settled.
#[tokio::test]
async fn moving_files_from_one_folder_to_the_other_of_its_name_bins_nothing() {
    let w = restored_next_to_the_recreated(false).await;
    w.write("D/two.txt", "two");
    assert_eq!(RunStatus::Success, w.sync().await.status);
    // The recreated one is listed; its files go to the restored one.
    assert!(w.drive.move_path("Sync/D", "Sync/D listed"));
    for file in ["new.txt", "two.txt"] {
        assert!(
            w.drive
                .move_path(&format!("Sync/D listed/{file}"), &format!("Sync/D/{file}"))
        );
        assert!(w.drive.move_path("Sync/D listed", "Sync/D"));
        let r = w.sync().await;
        assert_eq!(RunStatus::Success, r.status, "{file}: {:?}", r.message);
        assert_eq!(Some("only here".to_owned()), w.read("D/new.txt"), "{file}");
        assert_eq!(Some("two".to_owned()), w.read("D/two.txt"), "{file}");
        assert!(w.drive.move_path("Sync/D", "Sync/D listed"));
    }
    assert!(w.drive.trash_path("Sync/D listed"));
    let r = w.sync().await;
    assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
    assert_eq!(w.drive_files(), w.local_files());
    assert_eq!(4, w.local_files().len(), "{:?}", w.local_files());
}

/// An upload-only pair whose files ended up in both folders of one name is made two-way: the ones in
/// the folder Drive doesn't list stay on the device.
#[tokio::test]
async fn an_upload_only_pair_made_two_way_keeps_files_in_the_folder_not_listed() {
    let w = World::with(|p| p.method = SyncMode::UploadOnly, None);
    w.write("C/1.jpg", "one");
    assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
    let first = w.drive.id_of("Sync/C").unwrap();
    assert!(w.drive.trash_path("Sync/C"));
    w.drive.mkdirs("Sync/C");
    assert!(w.drive.restore(&first, false));
    w.write("C/2.jpg", "two");
    assert_eq!(RunStatus::Success, w.sync().await.status);
    w.set_pair(|p| p.method = SyncMode::TwoWay);
    let r = w.sync_from_preview().await;
    assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
    let both = map(&[("C/1.jpg", "one"), ("C/2.jpg", "two")]);
    assert_eq!(both, w.local_files());
    assert_eq!(both, w.drive_files());
}

/// The advice for an encrypted pair never says to move files: one can't be read in another folder.
#[tokio::test]
async fn an_encrypted_pair_is_not_told_to_move_files_between_the_folders() {
    for encrypted in [false, true] {
        let w = World::with(|p| p.vault_id = encrypted.then(|| "v".into()), None);
        let w = restored_in(w, true).await;
        let r = w.sync().await;
        let said = said(&w, &r);
        assert!(said.contains("1 folder(s) weren't synced"), "{said}");
        assert_eq!(!encrypted, said.contains("move everything into one"), "{said}");
        assert_eq!(encrypted, said.contains("Don't move files"), "{said}");
    }
}

/// `P/D` waits: trashed on Drive while `new.txt` was added in it here, then restored next to the one
/// made again.
async fn waiting_inside_p() -> World {
    let w = World::new();
    for i in 0..6 {
        w.put_drive(&format!("stay{i}.txt"), "s");
    }
    w.put_drive("P/D/a.txt", "restored a");
    w.put_drive("P/keep.txt", "keep");
    assert_eq!(RunStatus::Success, w.sync().await.status);
    let old = w.drive.id_of("Sync/P/D").unwrap();
    w.write("P/D/new.txt", "new here");
    w.drive.trash_path("Sync/P/D");
    assert_eq!(RunStatus::Success, w.sync().await.status);
    assert!(w.drive.restore(&old, true));
    let r = w.sync().await;
    assert!(
        said(&w, &r).contains("1 folder(s) weren't synced"),
        "{}",
        said(&w, &r)
    );
    w
}

/// The folder above a waiting one, renamed or deleted here, never takes it to Drive's bin.
#[tokio::test]
async fn a_folder_gone_here_stays_on_drive_while_one_in_it_waits() {
    for renamed in [true, false] {
        for same_name in [true, false] {
            let w = if same_name {
                let w = waiting_inside_p().await;
                w.put_drive("P/D/later.txt", "only on Drive");
                w
            } else {
                let w = World::new();
                for i in 0..6 {
                    w.put_drive(&format!("stay{i}.txt"), "s");
                }
                w.put_drive("P/keep.txt", "keep");
                assert_eq!(RunStatus::Success, w.sync().await.status);
                w.put_drive("P/D/later.txt", "only on Drive");
                w.put_drive("P/d/other.txt", "only on Drive too");
                w
            };
            w.sync().await;
            if renamed {
                std::fs::rename(w.path("P"), w.path("Q")).unwrap();
            } else {
                std::fs::remove_dir_all(w.path("P")).unwrap();
            }
            for _ in 0..2 {
                let r = w.sync().await;
                assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
                let ctx = format!("renamed: {renamed}, same name: {same_name}");
                let later = w.drive.content("Sync/P/D/later.txt");
                assert_eq!(Some(b"only on Drive".to_vec()), later, "{ctx}");
                assert_eq!(None, w.drive.content("Sync/P/keep.txt"), "{ctx}: the rest syncs");
                let moved = w.drive.content("Sync/Q/keep.txt");
                assert_eq!(renamed, moved.is_some(), "{ctx}");
            }
        }
    }
}

/// A new Drive folder comes down although a name in it waits.
#[tokio::test]
async fn a_new_drive_folder_with_a_waiting_name_in_it_still_comes_down() {
    let w = World::new();
    w.put_drive("a.txt", "a");
    assert_eq!(RunStatus::Success, w.sync().await.status);
    w.put_drive("N/D/one.txt", "1");
    w.put_drive("N/d/two.txt", "2");
    w.sync().await;
    assert!(w.path("N").is_dir());
    assert!(!w.path("N/D").exists());
}

/// A file moved on Drive into a waiting folder, its old folder trashed: a file added in the old
/// folder here still uploads.
#[tokio::test]
async fn a_file_added_where_a_moved_file_left_still_uploads() {
    let w = World::new();
    for i in 0..6 {
        w.put_drive(&format!("stay{i}.txt"), "s");
    }
    w.put_drive("X/a.txt", "a");
    w.put_drive("C/1.txt", "1");
    assert_eq!(RunStatus::Success, w.sync().await.status);
    w.put_drive("c/2.txt", "2");
    assert!(w.drive.move_path("Sync/X/a.txt", "Sync/c/a.txt"));
    w.drive.trash_path("Sync/X");
    w.write("X/new.txt", "new here");
    for _ in 0..2 {
        let r = w.sync().await;
        assert_eq!(RunStatus::Success, r.status, "{:?} {}", r.message, said(&w, &r));
        assert_eq!(Some(b"new here".to_vec()), w.drive.content("Sync/X/new.txt"));
        assert!(w.path("X/a.txt").exists(), "it waits here");
    }
}

/// The folder above a waiting one, renamed on Drive: it still waits, under its new place there.
#[tokio::test]
async fn a_folder_waits_on_when_the_one_above_is_renamed_on_drive() {
    let w = waiting_inside_p().await;
    assert!(w.drive.move_path("Sync/P", "Sync/Q"));
    for _ in 0..3 {
        let r = w.sync().await;
        let said = said(&w, &r);
        assert_eq!(RunStatus::Success, r.status, "{:?} {said}", r.message);
        assert!(said.contains("1 folder(s) weren't synced"), "{said}");
        assert!(said.contains("picks them up: Q/D"), "{said}");
        let here = w.local_files();
        assert_eq!(
            Some("new here"),
            here.get("P/D/new.txt").map(String::as_str),
            "{here:?}"
        );
        assert_eq!(
            Some("keep"),
            here.get("Q/keep.txt").map(String::as_str),
            "{here:?}"
        );
    }
    // Settled on Drive: one of the two gets a name of its own.
    assert!(w.drive.move_path("Sync/Q/D", "Sync/Q/D of before"));
    for _ in 0..2 {
        let r = w.sync().await;
        assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
    }
    let here = w.local_files();
    assert_eq!(w.drive_files(), here);
    assert!(here.values().any(|c| c == "new here"), "{here:?}");
    assert!(here.values().any(|c| c == "restored a"), "{here:?}");
}

/// A file moved on the device into a folder that waits: Drive keeps its copy where it was, with the
/// folder it was in, until the folder syncs again and the move can.
#[tokio::test]
async fn a_file_moved_here_into_a_waiting_folder_keeps_its_drive_copy() {
    let w = restored_next_to_the_recreated(true).await;
    w.put_drive("sub/moved.txt", "moved");
    w.put_drive("sub/gone.txt", "really deleted");
    for i in 0..4 {
        w.put_drive(&format!("stays{i}.txt"), "s");
    }
    assert_eq!(RunStatus::Success, w.sync().await.status);
    std::fs::rename(w.path("other.txt"), w.path("D/other.txt")).unwrap();
    std::fs::rename(w.path("sub/moved.txt"), w.path("D/moved.txt")).unwrap();
    std::fs::remove_dir_all(w.path("sub")).unwrap();
    for _ in 0..2 {
        let r = w.sync().await;
        assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
        let drive = w.drive_files();
        assert_eq!(Some("o"), drive.get("other.txt").map(String::as_str));
        assert_eq!(Some("moved"), drive.get("sub/moved.txt").map(String::as_str));
        assert_eq!(None, drive.get("sub/gone.txt"), "a deletion still syncs");
        assert!(
            said(&w, &r).contains("2 file(s) moved into a folder"),
            "{}",
            said(&w, &r)
        );
    }

    assert!(w.drive.move_path("Sync/D", "Sync/D of before"));
    for _ in 0..2 {
        let r = w.sync().await;
        assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
    }
    let drive = w.drive_files();
    assert_eq!(
        Some("o"),
        drive.get("D/other.txt").map(String::as_str),
        "{drive:?}"
    );
    assert_eq!(
        Some("moved"),
        drive.get("D/moved.txt").map(String::as_str),
        "{drive:?}"
    );
    assert_eq!(None, drive.get("other.txt"));
    assert_eq!(drive, w.local_files());
}

/// With deletions off nothing here can be lost, so the folder keeps syncing.
#[tokio::test]
async fn a_two_way_pair_that_never_deletes_keeps_syncing_the_folder() {
    let w = World::with(|p| p.propagate_deletions = false, None);
    let w = restored_in(w, true).await;
    w.write("D/later.txt", "later");
    let r = w.sync().await;
    assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
    assert_eq!(Some("only here".to_owned()), w.read("D/new.txt"));
    let drive = w.drive_files();
    assert_eq!(Some("later"), drive.get("D/later.txt").map(String::as_str));
}

/// A file the pair stopped syncing leaves its row behind. Gone from Drive, it holds nothing up.
#[tokio::test]
async fn a_file_ignored_since_it_synced_does_not_hold_its_folder() {
    let w = World::new();
    w.put_drive("D/a.txt", "a");
    w.put_drive("D/build.log", "log");
    assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
    w.set_pair(|p| p.exclude_patterns = vec!["*.log".into()]);
    assert!(w.drive.trash_path("Sync/D/build.log"));
    let ours = w.drive.id_of("Sync/D").unwrap();
    assert!(w.drive.trash_path("Sync/D"));
    w.drive.mkdirs("Sync/D");
    assert!(w.drive.restore(&ours, true));
    w.write("D/later.txt", "later");
    let r = w.sync().await;
    assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
    let drive = w.drive_files();
    assert_eq!(
        Some("later"),
        drive.get("D/later.txt").map(String::as_str),
        "{}",
        said(&w, &r)
    );
    assert_eq!(Some("log".to_owned()), w.read("D/build.log"));
}

/// Two folders of one name with only folders in them: nothing can be lost, so nothing waits.
#[tokio::test]
async fn folders_with_no_files_in_them_never_wait() {
    let w = World::new();
    w.put_drive("other.txt", "o");
    w.drive.mkdirs("Sync/D/sub");
    assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
    let old = w.drive.id_of("Sync/D").unwrap();
    assert!(w.drive.trash_path("Sync/D"));
    w.drive.mkdirs("Sync/D/another");
    assert_eq!(RunStatus::Success, w.sync().await.status);
    assert!(w.drive.restore(&old, true));
    w.write("D/sub/new.txt", "new");
    for _ in 0..2 {
        let r = w.sync().await;
        assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
        assert!(
            !said(&w, &r).contains("folder(s) weren't synced"),
            "{}",
            said(&w, &r)
        );
        assert_eq!(Some("new".to_owned()), w.read("D/sub/new.txt"));
        assert_eq!(
            Some("new"),
            w.drive_files().get("D/sub/new.txt").map(String::as_str)
        );
    }
}

/// A pair that only uploads deletes nothing, so it goes on with whichever folder Drive lists.
#[tokio::test]
async fn an_upload_only_pair_keeps_uploading_into_a_folder_drive_has_twice() {
    let w = World::with(|p| p.method = SyncMode::UploadOnly, None);
    w.write("Camera/1.jpg", "one");
    assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
    let first = w.drive.id_of("Sync/Camera").unwrap();
    assert!(w.drive.trash_path("Sync/Camera"));
    w.drive.mkdirs("Sync/Camera");
    assert!(w.drive.restore(&first, false));
    w.write("Camera/2.jpg", "two");
    let r = w.sync().await;
    assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
    assert_eq!(
        Some("two"),
        w.drive_files().get("Camera/2.jpg").map(String::as_str)
    );
}

/// #139, the other order: the export already holds `Report.docx` when a real `Report.docx` appears
/// on Drive. The real file takes the name; the export moves to its own.
#[tokio::test]
async fn a_real_docx_arriving_next_to_an_exported_doc_takes_its_name() {
    let w = World::new();
    w.drive.put_google_doc("Sync/Report", GOOGLE_DOC);
    w.put_drive("other.txt", "o");
    assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
    assert!(w.read("Report.docx").is_some(), "exported under its plain name");
    w.put_drive("Report.docx", "real docx bytes");
    for _ in 0..3 {
        let r = w.sync().await;
        assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
    }
    assert_eq!(
        Some("real docx bytes".to_owned()),
        w.drive_files().get("Report.docx").cloned(),
        "the real Report.docx on Drive is never replaced by the export"
    );
    assert_eq!(Some("real docx bytes".to_owned()), w.read("Report.docx"));
    assert!(
        w.read("Report (Google Doc).docx").is_some(),
        "{:?}",
        w.local_files().keys()
    );
}

/// #175: a document with a title near what a disk takes was refused on every run. Two that are cut to one
/// name are told apart, and both keep their names.
#[tokio::test]
async fn google_docs_with_very_long_titles_arrive_and_keep_their_names() {
    let w = World::new();
    let start = "b".repeat(251);
    for end in ["one", "two"] {
        w.drive.put_google_doc(&format!("Sync/{start}{end}"), GOOGLE_DOC);
    }
    let on_drive = w.drive_files();
    let r = w.sync().await;
    assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
    let names: Vec<String> = w.local_files().into_keys().collect();
    assert_eq!(2, names.len());
    assert!(
        names[0].len() <= 255 && names[0].ends_with("b (Google Doc).docx"),
        "{names:?}"
    );
    assert_eq!(format!("{}.docx", &start[..250]), names[1]);
    for _ in 0..2 {
        assert_eq!(RunStatus::Success, w.sync().await.status);
        assert_eq!(names, w.local_files().into_keys().collect::<Vec<_>>());
        assert_eq!(on_drive, w.drive_files(), "no export goes back up");
    }
}

/// #139, a file only on the device: a never-synced `Report.docx` here keeps its name and uploads;
/// the export of the Doc `Report` takes its own name and is never uploaded.
#[tokio::test]
async fn a_never_synced_docx_here_next_to_a_google_doc_keeps_its_name() {
    let w = World::new();
    w.write("Report.docx", "my real file");
    w.drive.put_google_doc("Sync/Report", GOOGLE_DOC);
    for i in 0..3 {
        let r = if i == 0 {
            w.sync_from_preview().await
        } else {
            w.sync().await
        };
        assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
    }
    assert_eq!(Some("my real file".to_owned()), w.read("Report.docx"));
    let drive = w.drive_files();
    assert_eq!(Some("my real file"), drive.get("Report.docx").map(String::as_str));
    assert!(
        drive.keys().all(|k| k == "Report.docx" || k == "Report"),
        "nothing from the export is uploaded: {drive:?}"
    );
    assert!(
        w.read("Report (Google Doc).docx").is_some(),
        "{:?}",
        w.local_files().keys()
    );
}

/// #139: the fallback name is checked too; a real `Report (Google Doc).docx` is never overwritten.
#[tokio::test]
async fn the_fallback_export_name_is_never_a_real_files() {
    let w = World::new();
    w.put_drive("Report.docx", "real docx bytes");
    w.put_drive("Report (Google Doc).docx", "another real file");
    w.drive.put_google_doc("Sync/Report", GOOGLE_DOC);
    for _ in 0..3 {
        let r = w.sync().await;
        assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
    }
    let drive = w.drive_files();
    assert_eq!(
        Some("real docx bytes"),
        drive.get("Report.docx").map(String::as_str)
    );
    assert_eq!(
        Some("another real file"),
        drive.get("Report (Google Doc).docx").map(String::as_str)
    );
    assert_eq!(
        Some("another real file".to_owned()),
        w.read("Report (Google Doc).docx")
    );
    assert!(
        w.read("Report (Google Doc 2).docx").is_some(),
        "{:?}",
        w.local_files().keys()
    );
}

/// #139: when the real `Report.docx` is deleted on Drive later, the export keeps its own name and
/// is not uploaded in the real file's place.
#[tokio::test]
async fn when_the_real_docx_goes_the_export_stays_under_its_own_name() {
    let w = World::new();
    w.put_drive("Report.docx", "real docx bytes");
    w.put_drive("other.txt", "o");
    w.drive.put_google_doc("Sync/Report", GOOGLE_DOC);
    assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
    assert!(w.drive.trash_path("Sync/Report.docx"));
    for _ in 0..3 {
        let r = w.sync().await;
        assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
    }
    assert_eq!(None, w.read("Report.docx"));
    assert!(
        w.read("Report (Google Doc).docx").is_some(),
        "{:?}",
        w.local_files().keys()
    );
    assert!(
        !w.drive_files().contains_key("Report.docx"),
        "{:?}",
        w.drive_files()
    );
}

fn export_row(key: &str, local_rel: &str, hash: &str) -> wasl_core::BaselineEntry {
    wasl_core::BaselineEntry {
        key: key.to_owned(),
        local_rel: local_rel.to_owned(),
        is_dir: false,
        local_size: 999,
        local_mtime: 1,
        local_hash: Some(hash.to_owned()),
        remote_id: None,
        remote_md5: None,
        remote_size: None,
        remote_mtime: None,
        remote_version: None,
        export_mime: Some(
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document".to_owned(),
        ),
    }
}

/// #139, a pair from 0.4.x: an export row holds `Report.docx` while the real file is `report.docx`.
/// On a case-insensitive folder they are one file; moving the export never bins the real one.
#[tokio::test]
async fn an_old_export_row_on_a_real_files_name_in_another_case_never_bins_it() {
    let w = World::new();
    w.put_drive("report.docx", "real docx bytes");
    w.put_drive("other.txt", "o");
    assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
    w.drive.put_google_doc("Sync/Report", GOOGLE_DOC);
    w.engine
        .store()
        .lock()
        .put_baseline(PAIR, &export_row("Report", "Report.docx", "old export"))
        .unwrap();
    for _ in 0..3 {
        let r = w.sync().await;
        assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
    }
    assert_eq!(Some("real docx bytes".to_owned()), w.read("report.docx"));
    assert_eq!(
        Some("real docx bytes"),
        w.drive_files().get("report.docx").map(String::as_str)
    );
}

/// #139, a pair from 0.4.x where the export already overwrote the real file: the real row holds
/// the export's bytes. The run says so, so the user can restore it from Drive's version history.
#[tokio::test]
async fn export_bytes_under_a_real_files_row_are_reported() {
    let w = World::new();
    w.put_drive("Report.docx", "real docx bytes");
    w.put_drive("other.txt", "o");
    assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
    let real = w
        .engine
        .store()
        .lock()
        .baseline_entry(PAIR, "Report.docx")
        .unwrap()
        .unwrap();
    w.drive.put_google_doc("Sync/Report", GOOGLE_DOC);
    let hash = real.local_hash.clone().unwrap();
    w.engine
        .store()
        .lock()
        .put_baseline(PAIR, &export_row("Report", "Report.docx", &hash))
        .unwrap();
    let r = w.sync().await;
    let warnings = r.summary.map(|s| s.warnings).unwrap_or_default();
    assert!(
        warnings
            .iter()
            .any(|n| n.contains("'Report.docx'") && n.contains("version history")),
        "{warnings:?}"
    );
    assert_eq!(Some("real docx bytes".to_owned()), w.read("Report.docx"));
}

/// Security review M1 (#134): the engine refuses to point a pair at other files while an agent's
/// changeset on it is open or held, under the lock it saves with, with the store's refusal (sent
/// to clients as `Invalid`). A new name is still saved.
#[tokio::test]
async fn a_pair_with_agent_changes_waiting_is_not_repointed() {
    let w = World::new();
    w.engine
        .store()
        .lock()
        .connection()
        .execute(
            "INSERT INTO agent_changesets (id, pair_id, actor, scope, status, started_at)
             VALUES ('cs', ?1, 'agent:claude-code', '', 'held', 1)",
            [&w.pair_id],
        )
        .unwrap();
    let mut moved = w.pair();
    moved.local_root = format!("{}-moved", moved.local_root);
    let e = w.engine.update_pair(&moved).unwrap_err();
    assert!(
        matches!(
            e,
            wasl_engine::EngineError::Store(wasl_store::StoreError::AgentChangesPending)
        ),
        "{e}"
    );
    assert_ne!(moved.local_root, w.pair().local_root);
    let mut renamed = w.pair();
    renamed.name = "Renamed".into();
    assert!(!w.engine.update_pair(&renamed).unwrap());
}

/// #139 under ADR-0004: a Google Doc `été` and a real `Été.docx` are one name on a case-insensitive
/// folder (non-ASCII case). The export takes its own name.
#[tokio::test]
async fn a_google_doc_whose_export_differs_from_a_real_file_only_in_non_ascii_case_gets_its_own_name() {
    let w = World::new();
    w.put_drive("Été.docx", "real docx bytes");
    w.drive.put_google_doc("Sync/été", GOOGLE_DOC);
    for i in 0..3 {
        let r = if i == 0 {
            w.sync_from_preview().await
        } else {
            w.sync().await
        };
        assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
    }
    assert_eq!(
        Some("real docx bytes"),
        w.drive_files().get("Été.docx").map(String::as_str)
    );
    assert_eq!(Some("real docx bytes".to_owned()), w.read("Été.docx"));
    assert!(
        w.read("été (Google Doc).docx").is_some(),
        "{:?}",
        w.local_files().keys()
    );
}

/// #139 under ADR-0004: a real `Résumé.docx` in NFD and a Google Doc `Résumé` in NFC are one name.
#[tokio::test]
async fn a_google_doc_whose_export_differs_from_a_real_file_only_in_normalisation_gets_its_own_name() {
    let nfd = "Re\u{301}sume\u{301}.docx";
    let w = World::new();
    w.put_drive(nfd, "real docx bytes");
    w.drive.put_google_doc("Sync/R\u{e9}sum\u{e9}", GOOGLE_DOC);
    for i in 0..3 {
        let r = if i == 0 {
            w.sync_from_preview().await
        } else {
            w.sync().await
        };
        assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
    }
    let drive = w.drive_files();
    assert_eq!(
        Some("real docx bytes"),
        drive.get(nfd).map(String::as_str),
        "{drive:?}"
    );
    let key = wasl_core::identity::name_key;
    let local = w.local_files();
    let real = local
        .iter()
        .find(|(p, _)| key(p) == key(nfd))
        .map(|(_, c)| c.as_str());
    assert_eq!(Some("real docx bytes"), real, "{local:?}");
    assert!(
        local.keys().any(|p| key(p) == key("Résumé (Google Doc).docx")),
        "{local:?}"
    );
}

/// Syncs twice; the device's own `name` is as it was, nothing went to the bin, and the Google Doc is
/// exported beside it.
async fn the_doc_is_exported_beside(w: &World, name: &str, content: &str) {
    for _ in 0..2 {
        let r = w.sync().await;
        assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
        assert_eq!(Some(content.to_owned()), w.read(name));
        let beside = w.read("Report (Google Doc).docx");
        assert!(
            beside.is_some_and(|c| c.starts_with("export of")),
            "{:?}",
            w.local_files()
        );
        assert!(w.engine.store().lock().bin_entries(None).unwrap().is_empty());
    }
}

/// A device file a rule ignores is not in the plan, but it is on the disk: the export of a Google
/// Doc goes beside it.
#[tokio::test]
async fn a_google_doc_never_takes_the_name_of_an_ignored_device_file() {
    let w = World::new();
    w.write(".waslignore", "*.docx\n");
    w.write("Report.docx", "mine, ignored");
    assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
    w.drive.put_google_doc("Sync/Report", GOOGLE_DOC);
    the_doc_is_exported_beside(&w, "Report.docx", "mine, ignored").await;
    assert!(!w.drive_files().contains_key("Report.docx"), "still ignored");
}

/// A name left out of the sync because Drive holds it in two spellings still belongs to the file
/// that is on the device under it.
#[tokio::test]
async fn a_google_doc_never_takes_a_name_left_out_as_a_clash() {
    let w = World::new();
    w.write("Report.docx", "real");
    w.write("other.txt", "o");
    assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
    w.put_drive("report.docx", "another spelling");
    w.drive.put_google_doc("Sync/Report", GOOGLE_DOC);
    the_doc_is_exported_beside(&w, "Report.docx", "real").await;
    let drive = w.drive_files();
    assert_eq!(Some("real"), drive.get("Report.docx").map(String::as_str));
    assert_eq!(
        Some("another spelling"),
        drive.get("report.docx").map(String::as_str)
    );
}

/// A Google Doc titled exactly like a device file has its key on Drive. The Doc is exported beside
/// it, the file stays and is named, and once the Doc has another name or is gone the file syncs.
#[tokio::test]
async fn a_google_doc_titled_exactly_like_a_device_file_never_replaces_it() {
    for case in 0..12 {
        let (synced_before, exports, renamed) = (case & 1 != 0, case & 2 != 0, case & 4 != 0);
        // Never synced, and the Doc's title in another case: the same name.
        let doc = if case < 8 { "Notes.docx" } else { "NOTES.docx" };
        let synced_before = synced_before && case < 8;
        let at = format!("synced before: {synced_before}, exports: {exports}, renamed: {renamed}, {doc}");
        let w = World::with(|p| p.docs_export = exports, None);
        w.write("other.txt", "o");
        if synced_before {
            w.write("Notes.docx", "mine");
        }
        assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
        w.write("Notes.docx", "mine");
        // Synced before: the real file on Drive makes way for the Doc.
        assert_eq!(synced_before, w.drive.trash_path("Sync/Notes.docx"));
        w.drive.put_google_doc(&format!("Sync/{doc}"), GOOGLE_DOC);
        let beside = doc.replace(".docx", " (Google Doc).docx");
        for _ in 0..2 {
            let r = w.sync().await;
            assert_eq!(RunStatus::Success, r.status, "{at}: {:?}", r.message);
            assert_eq!(Some("mine".to_owned()), w.read("Notes.docx"), "{at}");
            assert_eq!(exports, w.read(&beside).is_some(), "{at}");
            let v = w
                .engine
                .explain_ignore(&w.pair_id, "Notes.docx", false)
                .await
                .unwrap();
            assert!(
                synced_before || v.note.is_some_and(|n| n.contains("this file stays")),
                "{at}"
            );
            let said = said(&w, &r);
            assert!(said.contains("the same name"), "{at}: {said}");
            assert!(
                w.engine.store().lock().bin_entries(None).unwrap().is_empty(),
                "{at}"
            );
        }
        if renamed {
            assert!(w.drive.move_path(&format!("Sync/{doc}"), "Sync/Notes doc"));
        } else {
            assert!(w.drive.trash_path(&format!("Sync/{doc}")));
        }
        // Exports turned off before the Doc went: its export stays, as a pair without exports leaves it.
        let exports = exports && case != 2;
        w.set_pair(|p| p.docs_export = exports);
        for _ in 0..3 {
            let r = w.sync().await;
            assert_eq!(RunStatus::Success, r.status, "{at}: {:?}", r.message);
            assert_eq!(Some("mine".to_owned()), w.read("Notes.docx"), "{at}");
        }
        let mut drive = w.drive_files();
        drive.remove("Notes doc");
        assert_eq!(map(&[("Notes.docx", "mine"), ("other.txt", "o")]), drive, "{at}");
        let mut here = w.local_files();
        assert_eq!(
            renamed && exports,
            here.remove("Notes doc.docx").is_some(),
            "{at}"
        );
        let old = here.remove("Notes (Google Doc).docx");
        assert_eq!(case == 2, old.is_some(), "{at}: the old export");
        assert_eq!(drive, here, "{at}");
    }
}

/// The same for a title without the export's extension, where the two never want one name, and in
/// every mode that downloads.
#[tokio::test]
async fn a_device_file_with_a_google_docs_title_and_its_export_both_stay() {
    for mode in [
        SyncMode::TwoWay,
        SyncMode::DownloadOnly,
        SyncMode::DownloadThenDelete,
        SyncMode::DownloadMirror,
    ] {
        let w = World::with(|p| p.method = mode, None);
        w.put_drive("other.txt", "o");
        assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
        w.write("README", "mine");
        w.drive.put_google_doc("Sync/README", GOOGLE_DOC);
        for _ in 0..3 {
            let r = w.sync_from_preview().await;
            assert_eq!(RunStatus::Success, r.status, "{mode:?}: {:?}", r.message);
            assert_eq!(Some("mine".to_owned()), w.read("README"), "{mode:?}");
            assert!(
                w.read("README.docx").is_some_and(|c| c.starts_with("export of")),
                "{mode:?}"
            );
            assert!(said(&w, &r).contains("the same name"), "{mode:?}");
            assert!(
                w.engine.store().lock().bin_entries(None).unwrap().is_empty(),
                "{mode:?}"
            );
        }
    }
}

/// A pair that no longer exports leaves its old exports alone, also when Drive renames or removes
/// their Google file.
#[tokio::test]
async fn with_exports_off_an_old_export_stays_when_its_google_doc_is_renamed_or_removed() {
    for removed in [false, true] {
        let w = World::new();
        w.put_drive("other.txt", "o");
        w.drive.put_google_doc("Sync/Budget", GOOGLE_DOC);
        assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
        w.set_pair(|p| p.docs_export = false);
        if removed {
            assert!(w.drive.trash_path("Sync/Budget"));
        } else {
            assert!(w.drive.move_path("Sync/Budget", "Sync/Budget 2026"));
        }
        for _ in 0..2 {
            let r = w.sync_from_preview().await;
            assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
            assert!(w.read("Budget.docx").is_some(), "removed: {removed}");
        }
    }
}

/// A device file titled exactly like a Google file syncs once that one is gone or renamed, also when
/// its old export was deleted here first. Every run it doesn't sync in names it.
#[tokio::test]
async fn a_device_file_with_a_google_docs_title_syncs_once_the_doc_is_gone() {
    for exports in [true, false] {
        for export_deleted in [true, false] {
            for renamed in [true, false] {
                let ctx = format!("exports: {exports}, deleted: {export_deleted}, renamed: {renamed}");
                let w = World::new();
                w.put_drive("other.txt", "o");
                w.drive.put_google_doc("Sync/Notes.docx", GOOGLE_DOC);
                w.write("Notes.docx", "mine");
                assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
                assert!(w.read("Notes (Google Doc).docx").is_some(), "{ctx}");
                w.set_pair(|p| p.docs_export = exports);
                if export_deleted {
                    std::fs::remove_file(w.path("Notes (Google Doc).docx")).unwrap();
                }
                if renamed {
                    assert!(w.drive.move_path("Sync/Notes.docx", "Sync/Minutes"));
                } else {
                    assert!(w.drive.trash_path("Sync/Notes.docx"));
                }
                for _ in 0..2 {
                    let r = w.sync_from_preview().await;
                    assert_eq!(RunStatus::Success, r.status, "{ctx}: {:?}", r.message);
                    let said = said(&w, &r);
                    assert!(
                        w.drive.content("Sync/Notes.docx").is_some() || said.contains("Notes.docx"),
                        "{ctx}: left out in silence: {said}"
                    );
                }
                assert_eq!(
                    Some(b"mine".to_vec()),
                    w.drive.content("Sync/Notes.docx"),
                    "{ctx}"
                );
                assert_eq!(Some("mine"), w.read("Notes.docx").as_deref(), "{ctx}");
            }
        }
    }
}

/// A pair that stopped exporting, by its setting or its mode, keeps the row of an old export. Once
/// the Google Doc has another name, that row doesn't hold back the device file with the old one.
#[tokio::test]
async fn an_old_export_does_not_hold_back_a_device_file_once_its_google_doc_is_renamed() {
    for mode in [SyncMode::TwoWay, SyncMode::UploadOnly, SyncMode::UploadMirror] {
        let w = World::new();
        w.put_drive("other.txt", "o");
        w.drive.put_google_doc("Sync/README", GOOGLE_DOC);
        assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
        w.write("README", "mine");
        w.set_pair(|p| {
            p.method = mode;
            p.docs_export = false;
        });
        let r = w.sync_from_preview().await;
        assert_eq!(RunStatus::Success, r.status, "{mode:?}: {:?}", r.message);
        assert!(said(&w, &r).contains("the same name"), "{mode:?}");

        assert!(w.drive.move_path("Sync/README", "Sync/README 2"));
        for _ in 0..2 {
            let r = w.sync_from_preview().await;
            assert_eq!(RunStatus::Success, r.status, "{mode:?}: {:?}", r.message);
            assert_eq!(Some("mine".to_owned()), w.read("README"), "{mode:?}");
            assert!(w.read("README.docx").is_some(), "{mode:?}");
            let drive = w.drive_files();
            assert_eq!(Some("mine"), drive.get("README").map(String::as_str), "{mode:?}");
            assert_eq!(
                None,
                drive.get("README.docx"),
                "{mode:?}: an export is never uploaded"
            );
        }
    }
}

/// A synced file that is not in the plan and not on the device now (here, ignored and then deleted)
/// still has its name.
#[tokio::test]
async fn a_google_doc_never_takes_the_name_of_a_synced_file_that_is_held_back() {
    let w = World::new();
    w.write("Report.docx", "real");
    w.write("other.txt", "o");
    assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
    w.write(".waslignore", "Report.docx\n");
    w.remove("Report.docx");
    w.drive.put_google_doc("Sync/Report", GOOGLE_DOC);
    let r = w.sync().await;
    assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
    assert_eq!(None, w.read("Report.docx"));
    assert!(
        w.read("Report (Google Doc).docx").is_some(),
        "{:?}",
        w.local_files()
    );
}

/// The two Google Docs of the next tests, exported where neither meets the other or the real file.
const TWO_DOCS: [(&str, &str); 2] = [
    ("Report", "Report (Google Doc).docx"),
    ("Report (Google Doc)", "Report (Google Doc) (Google Doc).docx"),
];

fn a_real_file_and_two_docs() -> World {
    let w = World::new();
    w.put_drive("Report.docx", "real");
    for (title, _) in TWO_DOCS {
        w.drive.put_google_doc(&format!("Sync/{title}"), GOOGLE_DOC);
    }
    w
}

/// Syncs three times: each Doc has a file of its own here, and Drive gets no new file.
async fn each_doc_keeps_a_file_of_its_own(w: &World) {
    let drive = w.drive_files();
    for run in 1..=3 {
        let r = w.sync_from_preview().await;
        assert_eq!(RunStatus::Success, r.status, "{run}: {:?}", r.message);
        assert_eq!(drive, w.drive_files(), "{run}: Drive has what it had");
        let mut here = w.local_files();
        assert_eq!(Some("real".to_owned()), here.remove("Report.docx"), "{run}");
        for (title, name) in TWO_DOCS {
            let id = w.drive.id_of(&format!("Sync/{title}")).unwrap();
            let got = here.remove(name).unwrap_or_default();
            assert!(
                got.starts_with(&format!("export of {id} ")),
                "{run}: {name}: {got}"
            );
        }
        assert!(here.is_empty(), "{run}: {here:?}");
    }
}

/// `Report` can't be exported to `Report.docx`, a real file's name, so it takes the name the other
/// Doc would have had. That one takes another in the same run.
#[tokio::test]
async fn two_google_docs_exported_in_one_run_never_share_a_name() {
    each_doc_keeps_a_file_of_its_own(&a_real_file_and_two_docs()).await;
}

/// Writes one export at `rel` and gives each Doc of `rows` (title, the row's local name) a row of it,
/// as a pair of an earlier version had.
fn share_an_export(w: &World, rel: &str, rows: &[(&str, &str)]) {
    w.write(rel, "one of the exports");
    let at = std::fs::metadata(w.path(rel)).unwrap().modified().unwrap();
    let at = at.duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64;
    for (title, local_rel) in rows {
        let mut row = export_row(title, local_rel, "h");
        row.remote_id = w.drive.id_of(&format!("Sync/{title}"));
        row.local_size = "one of the exports".len() as u64;
        row.local_mtime = at;
        w.engine.store().lock().put_baseline(&w.pair_id, &row).unwrap();
    }
}

/// A pair where an earlier version already exported both to one name: they part, and the shared file
/// is not left behind to be uploaded as a new one.
#[tokio::test]
async fn two_google_docs_that_already_share_a_name_part() {
    let w = a_real_file_and_two_docs();
    w.write("Report.docx", "real");
    let shared = TWO_DOCS[0].1;
    share_an_export(&w, shared, &TWO_DOCS.map(|(title, _)| (title, shared)));
    each_doc_keeps_a_file_of_its_own(&w).await;
}

/// The same whichever of the two has the shared name as its plain one, and when their rows spell it in
/// two ways: each Doc ends with a file of its own, nothing is left over and Drive gets nothing.
#[tokio::test]
async fn two_google_docs_that_share_any_name_part() {
    let shared = "Report (Google Doc).docx";
    for (real, a, b) in [
        ("report.docx", ("Report (Google Doc)", shared), ("report", shared)),
        (
            "other.txt",
            ("Report", "Report.docx"),
            ("Report.docx", "Report.docx"),
        ),
        (
            "Report.docx",
            ("Report", shared),
            ("report (google doc)", "report (google doc).docx"),
        ),
    ] {
        let at = format!("{a:?} and {b:?}");
        let w = World::new();
        w.put_drive(real, "real");
        w.write(real, "real");
        for (title, _) in [a, b] {
            w.drive.put_google_doc(&format!("Sync/{title}"), GOOGLE_DOC);
        }
        share_an_export(&w, b.1, &[a, b]);
        let drive = w.drive_files();
        for run in 1..=3 {
            let r = w.sync_from_preview().await;
            assert_eq!(RunStatus::Success, r.status, "{at}, {run}: {:?}", r.message);
            assert_eq!(drive, w.drive_files(), "{at}, {run}: Drive has what it had");
        }
        let mut here = w.local_files();
        assert_eq!(Some("real".to_owned()), here.remove(real), "{at}");
        assert_eq!(2, here.len(), "{at}: {here:?}");
        for (title, _) in [a, b] {
            let export = format!("export of {} ", w.drive.id_of(&format!("Sync/{title}")).unwrap());
            assert!(here.values().any(|c| c.starts_with(&export)), "{at}: {here:?}");
        }
    }
}

/// Two exports share a file and the Google Doc of one is gone, or a real file took its place: the file
/// is still the export of the other.
#[tokio::test]
async fn a_shared_export_stays_when_one_of_its_google_docs_goes() {
    for (gone, replaced) in [(0, false), (1, false), (0, true), (1, true)] {
        let at = format!("{} gone, replaced: {replaced}", TWO_DOCS[gone].0);
        let w = a_real_file_and_two_docs();
        w.write("Report.docx", "real");
        let shared = TWO_DOCS[0].1;
        share_an_export(&w, shared, &TWO_DOCS.map(|(title, _)| (title, shared)));
        assert!(w.drive.trash_path(&format!("Sync/{}", TWO_DOCS[gone].0)));
        if replaced {
            w.put_drive(TWO_DOCS[gone].0, "a real file");
        }
        let left = w.drive.id_of(&format!("Sync/{}", TWO_DOCS[1 - gone].0)).unwrap();
        for run in 1..=3 {
            let r = w.sync_from_preview().await;
            assert_eq!(RunStatus::Success, r.status, "{at}, {run}: {:?}", r.message);
            let got = w.read(shared).unwrap_or_default();
            assert!(
                got.starts_with(&format!("export of {left} ")),
                "{at}, {run}: {got}"
            );
        }
        assert_eq!(
            2 + usize::from(replaced),
            w.local_files().len(),
            "{at}: {:?}",
            w.local_files()
        );
        assert_eq!(None, w.drive_files().get(shared), "{at}");
    }
}

/// An export edited here that then moves to another name. With the old name free the edited file
/// stays as a file of its own, in a mirror until the next sync; when a real file takes that name it
/// goes to the recycle bin. A new spelling of the same name is no move. The run says which.
#[tokio::test]
async fn the_warning_for_an_edited_export_that_moves_says_where_it_goes() {
    for (case, line_has) in [
        ("format", "it stays there as a file of its own"),
        ("mirror", "the next sync moves the edited copy to the recycle bin"),
        (
            "real file",
            "goes to the recycle bin if another file takes that name here",
        ),
        (
            "respelled",
            "the edited copy goes to the recycle bin and the Drive version is exported again",
        ),
    ] {
        let w = World::new();
        w.write("other.txt", "o");
        w.put_drive("other.txt", "o");
        w.drive.put_google_doc("Sync/Report", GOOGLE_DOC);
        assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
        w.write("Report.docx", "edited here");
        match case {
            "real file" => {
                w.put_drive("Report.docx", "real");
            }
            "respelled" => assert!(w.drive.move_path("Sync/Report", "Sync/report")),
            _ => w.set_pair(|p| p.docs_format = wasl_core::DocsFormat::Pdf),
        }
        if case == "mirror" {
            w.set_pair(|p| p.method = SyncMode::DownloadMirror);
        }
        let r = w.sync_from_preview().await;
        assert_eq!(RunStatus::Success, r.status, "{case}: {:?}", r.message);
        let said = said(&w, &r);
        let line = said.lines().find(|l| l.contains("was modified on the device"));
        let line = line.unwrap_or_default();
        assert!(
            line.contains("'Report.docx'") && line.contains(line_has),
            "{case}: {said}"
        );
        let edited = w.local_files().values().any(|c| c == "edited here");
        assert_eq!(matches!(case, "format" | "mirror"), edited, "{case}");
        if case == "mirror" {
            assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
            assert_eq!(None, w.read("Report.docx"));
        }
        let binned = w.engine.store().lock().bin_entries(None).unwrap().len();
        assert_eq!(usize::from(case != "format"), binned, "{case}");
    }
}

/// The window is each file's own: one recorded just after it was modified stays untrusted even
/// when the run goes on long after it (an edit in the same tick of a coarse clock keeps both its
/// size and its time).
#[tokio::test]
async fn a_file_recorded_just_after_it_was_modified_is_not_as_last_synced_however_late_the_run_ends() {
    let w = World::new();
    let real_now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    // The run ends an hour after the file was modified.
    w.clock.0.store(real_now + 3_600_000, Ordering::SeqCst);
    // `World::write` gives files a time of its own; these need one near the real clock, which the
    // store records by. A minute ahead, so a slow machine still records it inside the window.
    for (name, ago) in [("early.txt", -60), ("older.txt", 3600)] {
        w.write(name, name);
        let modified = filetime::FileTime::from_unix_time(real_now / 1000 - ago, 0);
        filetime::set_file_mtime(w.path(name), modified).unwrap();
    }
    assert_eq!(RunStatus::Success, w.sync().await.status);
    let id = w.pair_id.clone();
    assert!(!w.engine.as_last_synced(&id, "early.txt"));
    assert!(w.engine.as_last_synced(&id, "older.txt"));
    // And the mark costs no second upload: the next run finds nothing to do.
    let again = w.sync().await;
    assert_eq!(RunStatus::Success, again.status);
    assert_eq!(0, again.summary.map_or(0, |s| s.uploads));
}

/// A name of the greatest length a disk takes, 255 bytes, that ends in `end`.
fn longest_name(end: &str) -> String {
    format!("{}{end}", "a".repeat(255 - end.len()))
}

/// What is in the device folder itself, Wasl's own files too.
fn all_names(w: &World) -> Vec<String> {
    let dir = std::fs::read_dir(&w.env.root).unwrap();
    dir.map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect()
}

/// #174: a file whose name has the greatest length comes from Drive, also when another name has the
/// same start, and later versions of it and its deletion come too.
#[tokio::test]
async fn a_drive_file_with_the_longest_name_is_downloaded_replaced_and_deleted() {
    let w = World::new();
    let (one, two) = (longest_name("1.txt"), longest_name("2.txt"));
    let arabic = format!("{}.txt", "\u{645}".repeat(125));
    w.put_drive(&one, "one");
    w.put_drive(&two, "two");
    w.put_drive(&arabic, "arabic");
    w.put_drive(&format!("{}.txt", "b".repeat(296)), "cut to fit");
    let r = w.sync_from_preview().await;
    assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
    let here = w.local_files();
    let read = |name: &str| here.get(name).map(String::as_str);
    assert_eq!(
        (Some("one"), Some("two"), Some("arabic")),
        (read(&one), read(&two), read(&arabic))
    );
    assert_eq!(4, here.len());
    assert!(here.values().any(|c| c == "cut to fit"));

    w.put_drive(&one, "one, changed");
    assert!(w.drive.trash_path(&format!("Sync/{two}")));
    let r = w.sync_from_preview().await;
    assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
    let here = w.local_files();
    assert_eq!(Some("one, changed"), here.get(&one).map(String::as_str));
    assert_eq!(None, here.get(&two));
    let bin = w.engine.store().lock().bin_entries(None).unwrap();
    assert_eq!(2, bin.len(), "the first version and the deleted file");
    let deleted = bin.iter().find(|b| b.entry.key == two).unwrap();
    w.engine.restore_from_bin(&deleted.entry.id).await.unwrap();
    assert_eq!(Some("two"), w.read(&two).as_deref());
    assert!(all_names(&w).iter().all(|n| !n.ends_with(".wasl-part")));
}

/// What a stopped run left of a file with a long name, under the staging name of this version or the
/// longer one of an earlier version (a disk that counts letters took it), is never synced and is gone
/// once the file is here.
#[tokio::test]
async fn what_a_stopped_download_of_a_long_name_left_is_never_synced_and_goes() {
    let w = World::new();
    let ascii = longest_name(".txt");
    let arabic = format!("{}.txt", "\u{645}".repeat(122));
    let fs = wasl_fs::StdFs::new(w.env.root.clone(), w.env.bin.clone());
    let mut left: Vec<_> = [&ascii, &arabic]
        .map(|n| wasl_fs::LocalFs::staging_path(&fs, n).unwrap())
        .into();
    if cfg!(windows) {
        left.push(w.path(&format!("{arabic}.wasl-part")));
        left.push(w.path(&format!("{arabic}.dsv.wasl-part")));
    }
    for at in &left {
        std::fs::write(at, "half of it").unwrap();
    }
    assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
    assert!(w.drive_files().is_empty(), "{:?}", w.drive_files());
    w.put_drive(&ascii, "ascii");
    w.put_drive(&arabic, "arabic");
    let r = w.sync_from_preview().await;
    assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
    let mut names = all_names(&w);
    names.sort();
    assert_eq!(vec![ascii.clone(), arabic.clone()], names);
    let read = |name: &str| w.read(name);
    assert_eq!(
        (Some("ascii"), Some("arabic")),
        (read(&ascii).as_deref(), read(&arabic).as_deref())
    );
    assert_eq!(2, w.drive_files().len());
}

/// A run that only renamed or made folders says so, or the history would drop it as a check that
/// changed nothing.
#[tokio::test]
async fn renames_followed_and_folders_made_are_counted() {
    let w = World::new();
    w.write("a.txt", "a");
    assert_eq!(RunStatus::Success, w.sync().await.status);
    let counts = |s: wasl_store::RunStats| (s.renamed, s.folders);

    w.drive.move_path("Sync/a.txt", "Sync/b.txt");
    let run = w.sync().await;
    assert_eq!(Some("a".into()), w.read("b.txt"));
    assert_eq!((1, 0), counts(stats(&w, &run)));

    std::fs::create_dir(w.path("made-here")).unwrap();
    let run = w.sync().await;
    assert_eq!((0, 1), counts(stats(&w, &run)), "on Drive");

    w.drive.mkdirs("Sync/made-there");
    let run = w.sync().await;
    assert!(w.path("made-there").is_dir());
    assert_eq!((0, 1), counts(stats(&w, &run)), "on the device");

    let run = w.sync().await;
    assert_eq!((0, 0), counts(stats(&w, &run)));
}

/// A start is a yes to what its preview showed, also when its run never came to a deletion and the app was
/// started again since: it closed, or the run was dropped while it still compared.
#[tokio::test]
async fn a_start_that_was_cut_off_before_its_deletions_is_for_what_its_preview_showed() {
    for guard in [true, false] {
        for (shown, cut, more) in [
            (3, "dropped", 50),
            (3, "dropped", 0),
            (3, "never began", 50),
            (3, "never began", 0),
            (0, "dropped", 0),
            (0, "dropped", 2),
            (0, "never began", 0),
            // The preview is not known: it was made by an app that didn't keep it.
            (3, "not known", 0),
            (3, "looked again", 50),
            (0, "looked again", 50),
        ] {
            let what = format!("guard: {guard}, shown: {shown}, {cut}, more: {more}");
            let mut w = World::with(
                |p| {
                    p.status.hold_for_preview = true;
                    p.method = SyncMode::UploadMirror;
                    p.mass_delete_guard = guard;
                },
                None,
            );
            w.write("mine.txt", "mine");
            for i in 0..shown {
                w.put_drive(&format!("old{i}.txt"), "old");
            }
            if cut != "not known" {
                w.engine.preview(&w.pair_id).await.unwrap();
            }
            // Other options saved in between: the yes is still to the files that were shown.
            let mut pair = w.pair();
            pair.name = "Renamed".into();
            w.engine.update_pair(&pair).unwrap();
            if cut == "dropped" {
                let mut run = Box::pin(w.sync_from_preview());
                // One step: it is started, and hasn't compared anything.
                let first = std::future::poll_fn(|cx| std::task::Poll::Ready(run.as_mut().poll(cx))).await;
                assert!(first.is_pending(), "{what}");
            } else {
                w.engine.approve_once(&w.pair_id).unwrap();
            }
            w.reopen(None);
            for i in 0..more {
                w.put_drive(&format!("new{i}.txt"), "new");
            }
            if cut == "looked again" {
                // Seeing more in another preview is no yes to it.
                w.engine.preview(&w.pair_id).await.unwrap();
            }
            let next = w.engine.sync(&w.pair_id, Trigger::Schedule).await;
            let on_drive = w.drive_files().len();
            if more == 0 && cut != "not known" {
                assert_eq!((RunStatus::Success, 1), (next.status, on_drive), "{what}");
                continue;
            }
            assert_eq!(
                (RunStatus::Blocked, shown + more),
                (next.status, on_drive),
                "{what}"
            );
            assert!(asked_about(&w).is_some(), "{what}");
            let next = w.engine.sync(&w.pair_id, Trigger::Schedule).await;
            assert_ne!(RunStatus::Success, next.status, "{what}");
            assert_eq!(shown + more, w.drive_files().len(), "{what}");
            w.engine.approve_once(&w.pair_id).unwrap();
            let next = w.engine.sync(&w.pair_id, Trigger::Schedule).await;
            assert_eq!(
                (RunStatus::Success, 1),
                (next.status, w.drive_files().len()),
                "{what}"
            );
        }
    }
}

/// A synced file moved here onto a Google file's export stays under the name it was given, and syncs
/// under it; the Google file is exported beside it (#100).
#[tokio::test]
async fn a_synced_file_moved_onto_an_export_is_not_taken_for_the_export() {
    for exports in [true, false] {
        let w = World::new();
        w.write("sub/mine.docx", "my own words");
        w.write("other.txt", "o");
        w.drive.put_google_doc("Sync/Report", GOOGLE_DOC);
        assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
        assert!(w.read("Report.docx").is_some_and(|c| c.starts_with("export of")));
        w.set_pair(|p| p.docs_export = exports);
        std::fs::remove_file(w.path("Report.docx")).unwrap();
        std::fs::rename(w.path("sub/mine.docx"), w.path("Report.docx")).unwrap();
        for _ in 0..2 {
            let r = w.sync().await;
            assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
            let here = w.local_files();
            assert_eq!(
                Some("my own words"),
                here.get("Report.docx").map(String::as_str),
                "exports: {exports}, {here:?}"
            );
            assert_eq!(exports, here.contains_key("Report (Google Doc).docx"), "{here:?}");
            let mut drive = w.drive_files();
            assert!(drive.remove("Report").is_some());
            assert_eq!(map(&[("Report.docx", "my own words"), ("other.txt", "o")]), drive);
            let bin = w.engine.store().lock().bin_entries(None).unwrap();
            assert!(bin.iter().all(|b| b.entry.side == BinSide::Drive), "{bin:?}");
        }
    }
}

/// A new file saved where an export was, in a pair that no longer exports: nothing tells it from an
/// edited export, so it stays, and every run names it (#100).
#[tokio::test]
async fn a_new_file_where_an_old_export_was_is_named_while_it_does_not_sync() {
    let w = World::new();
    w.write("other.txt", "o");
    w.drive.put_google_doc("Sync/Report", GOOGLE_DOC);
    assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
    w.set_pair(|p| p.docs_export = false);
    let r = w.sync().await;
    assert!(
        !said(&w, &r).contains("Report.docx"),
        "untouched: {}",
        said(&w, &r)
    );
    w.write("Report.docx", "a new file");
    for _ in 0..2 {
        let r = w.sync().await;
        assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
        let said = said(&w, &r);
        assert!(
            said.contains("weren't synced") && said.contains("Report.docx"),
            "{said}"
        );
        assert_eq!(Some("a new file".to_owned()), w.read("Report.docx"));
        assert!(!w.drive_files().contains_key("Report.docx"));
    }
    std::fs::rename(w.path("Report.docx"), w.path("Mine.docx")).unwrap();
    assert_eq!(RunStatus::Success, w.sync().await.status);
    assert_eq!(
        Some("a new file"),
        w.drive_files().get("Mine.docx").map(String::as_str)
    );
}

/// The bin has an earlier version of a real `Notes.docx`, and a Google Doc has that very title now.
/// The version goes back to the real file's name, never over the export (#84).
#[tokio::test]
async fn a_real_file_restored_from_the_bin_never_lands_on_an_export() {
    for way in ["bin", "version", "copy"] {
        let w = World::new();
        w.write("other.txt", "o");
        w.write("Notes.docx", "mine");
        assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
        assert!(w.drive.trash_path("Sync/Notes.docx"));
        assert_eq!(RunStatus::Success, w.sync().await.status);
        // The Doc is exported beside another file of that name, and stays there once that one is gone.
        w.write("Notes.docx", "in the way");
        w.drive.put_google_doc("Sync/Notes.docx", GOOGLE_DOC);
        assert_eq!(RunStatus::Success, w.sync().await.status);
        let export = "Notes (Google Doc).docx";
        assert!(w.read(export).is_some());
        w.remove("Notes.docx");
        let before = w.read(export);
        let versions = w
            .engine
            .store()
            .lock()
            .bin_versions(&w.pair_id, "Notes.docx")
            .unwrap();
        let mine = versions.iter().find(|b| b.entry.size == 4).unwrap().entry.clone();
        let version = VersionRef::Local {
            bin_entry_id: mine.id.clone(),
        };
        let name = match way {
            "bin" => {
                let r = w.engine.restore_bin_entries(&[mine.id]).await.unwrap();
                assert!(r.failed.is_empty(), "{r:?}");
                "Notes.docx".to_owned()
            }
            "version" => {
                w.engine
                    .restore_version(&w.pair_id, "Notes.docx", &version)
                    .await
                    .unwrap();
                "Notes.docx".to_owned()
            }
            _ => w
                .engine
                .save_version_copy(&w.pair_id, "Notes.docx", &version, 0)
                .await
                .unwrap(),
        };
        assert!(
            name.starts_with("Notes") && !name.contains("Google"),
            "{way}: {name}"
        );
        assert_eq!(Some("mine".to_owned()), w.read(&name), "{way}");
        assert_eq!(before, w.read(export), "{way}");
        for _ in 0..2 {
            let r = w.sync().await;
            assert_eq!(RunStatus::Success, r.status, "{way}: {:?}", r.message);
            assert_eq!(Some("mine".to_owned()), w.read(&name), "{way}");
        }
    }
}

/// A device folder named exactly like a Google file keeps its name with all that is in it, waits, and
/// is named; the Google file is exported. Once one of them has another name, the folder syncs (#84).
#[tokio::test]
async fn a_device_folder_with_a_google_files_title_keeps_its_name() {
    for (mode, then) in [
        (SyncMode::TwoWay, "They stay here as they are"),
        (SyncMode::UploadOnly, "They stay here as they are"),
        (
            SyncMode::DownloadMirror,
            "moves what is in the folder here to the recycle bin",
        ),
    ] {
        for synced in [false, true] {
            let at = format!("{mode:?}, synced: {synced}");
            let w = World::new();
            w.write("other.txt", "o");
            if synced {
                w.write("Project/plan.txt", "mine");
            }
            assert_eq!(RunStatus::Success, w.sync_from_preview().await.status, "{at}");
            w.write("Project/plan.txt", "mine");
            w.write("Project/deep/new.txt", "new");
            if synced {
                assert!(w.drive.move_path("Sync/Project", "Sync/Old"), "{at}");
                assert!(w.drive.trash_path("Sync/Old"), "{at}");
            }
            w.set_pair(|p| p.method = mode);
            w.drive.put_google_doc("Sync/Project", GOOGLE_DOC);
            for _ in 0..3 {
                let r = w.sync_from_preview().await;
                assert_eq!(RunStatus::Success, r.status, "{at}: {:?}", r.message);
                let here = w.local_files();
                assert_eq!(
                    Some("mine"),
                    here.get("Project/plan.txt").map(String::as_str),
                    "{at}"
                );
                assert_eq!(
                    Some("new"),
                    here.get("Project/deep/new.txt").map(String::as_str),
                    "{at}"
                );
                let exports = usize::from(mode.downloads());
                assert_eq!(3 + exports, here.len(), "{at}: {here:?}");
                assert!(!w.drive_files().keys().any(|k| k.contains("plan")), "{at}");
                let said = said(&w, &r);
                assert!(
                    said.contains("1 folder(s) on this device weren't synced")
                        && said.contains(then)
                        && said.contains(": Project"),
                    "{at}: {said}"
                );
            }
            if mode != SyncMode::DownloadMirror {
                assert!(w.drive.move_path("Sync/Project", "Sync/Project notes"), "{at}");
                for _ in 0..3 {
                    let r = w.sync_from_preview().await;
                    assert_eq!(RunStatus::Success, r.status, "{at}: {:?}", r.message);
                }
                let drive = w.drive_files();
                assert_eq!(
                    Some("new"),
                    drive.get("Project/deep/new.txt").map(String::as_str),
                    "{at}"
                );
                assert!(!drive.keys().any(|k| k.ends_with(".docx")), "{at}: {drive:?}");
            }
        }
    }
}

/// On Drive a synced folder, or one a synced file was moved into, gets the name of another synced
/// folder, which stays the listed one. The files in it are still on Drive, so they stay here, and
/// every run says what waits (#82).
#[tokio::test]
async fn files_in_a_drive_folder_renamed_to_a_taken_name_stay_here() {
    for mode in [SyncMode::TwoWay, SyncMode::DownloadMirror] {
        for moved_file in [false, true] {
            let at = format!("{mode:?}, a file moved: {moved_file}");
            let w = World::with(|p| p.method = mode, None);
            w.put_drive("E/e.txt", "e");
            w.put_drive("E/sub/deep.txt", "deep");
            w.put_drive("loose.txt", "loose");
            w.drive.mkdirs("Sync/X");
            // The newest, so the listed one.
            w.put_drive("D/d.txt", "d");
            assert_eq!(RunStatus::Success, w.sync_from_preview().await.status, "{at}");
            let before = w.local_files();
            assert_eq!(4, before.len(), "{at}");
            if moved_file {
                assert!(w.drive.move_path("Sync/loose.txt", "Sync/X/loose.txt"));
                assert!(w.drive.move_path("Sync/X", "Sync/D"));
            } else {
                assert!(w.drive.move_path("Sync/E", "Sync/D"));
            }
            for _ in 0..3 {
                let r = w.sync_from_preview().await;
                assert_eq!(RunStatus::Success, r.status, "{at}: {:?}", r.message);
                assert_eq!(before, w.local_files(), "{at}");
                assert!(w.drive.trashed_files().is_empty(), "{at}");
                let said = said(&w, &r);
                assert!(
                    said.contains("folder(s) weren't synced: Drive has another"),
                    "{at}: {said}"
                );
            }
            // The listed one makes way: the folders sync as they are on Drive.
            assert!(w.drive.trash_path("Sync/D"), "{at}");
            for _ in 0..3 {
                let r = w.sync_from_preview().await;
                assert_eq!(RunStatus::Success, r.status, "{at}: {:?}", r.message);
            }
            assert_eq!(w.drive_files(), w.local_files(), "{at}");
        }
    }
}

/// A pair that mirrors Drive has no record of a file here that is in the folder Drive doesn't list for
/// its name: the file stays. Once no folder of that name has it, it goes like any other (#82).
#[tokio::test]
async fn a_mirror_keeps_a_file_that_may_be_in_the_folder_not_listed() {
    for file in ["D/new.txt", "D/sub/new.txt"] {
        let w = World::with(|p| p.method = SyncMode::DownloadMirror, None);
        w.put_drive(&file.replace("D/", "X/"), "new");
        w.put_drive("D/d.txt", "d");
        w.put_drive("other.txt", "o");
        assert!(w.drive.move_path("Sync/X", "Sync/D"));
        w.write(file, "new");
        w.write("D/d.txt", "d");
        for _ in 0..2 {
            let r = w.sync_from_preview().await;
            assert_eq!(RunStatus::Success, r.status, "{file}: {:?}", r.message);
            assert_eq!(Some("new".to_owned()), w.read(file), "{file}");
            assert_eq!(Some("o".to_owned()), w.read("other.txt"), "the rest syncs");
            let said = said(&w, &r);
            assert!(
                said.contains("1 folder(s) weren't synced: Drive has another"),
                "{said}"
            );
        }
    }
    let w = World::with(|p| p.method = SyncMode::DownloadMirror, None);
    w.put_drive("X/else.txt", "else");
    w.put_drive("D/d.txt", "d");
    assert!(w.drive.move_path("Sync/X", "Sync/D"));
    w.write("D/only-here.txt", "x");
    assert_eq!(
        RunStatus::Blocked,
        w.sync_from_preview().await.status,
        "asks first"
    );
    w.engine.approve_once(&w.pair_id).unwrap();
    let r = w.sync().await;
    assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
    assert_eq!(
        map(&[("D/d.txt", "d")]),
        w.local_files(),
        "a mirror still mirrors"
    );
}

/// An export nobody edited, listed with another time, is still that export, also when a synced copy of
/// it was deleted here (#100).
#[tokio::test]
async fn an_untouched_export_with_a_new_time_is_never_uploaded() {
    let w = World::new();
    w.write("other.txt", "o");
    w.drive.put_google_doc("Sync/Report", GOOGLE_DOC);
    assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
    let export = w.read("Report.docx").unwrap();
    w.write("sub/copy.docx", &export);
    assert_eq!(RunStatus::Success, w.sync().await.status);
    w.remove("sub/copy.docx");
    std::fs::remove_file(w.path("Report.docx")).unwrap();
    std::thread::sleep(Duration::from_millis(20));
    w.write("Report.docx", &export);
    for _ in 0..2 {
        let r = w.sync().await;
        assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
        assert!(
            !said(&w, &r).contains("modified on the device"),
            "{}",
            said(&w, &r)
        );
        let mut drive = w.drive_files();
        assert!(drive.remove("Report").is_some());
        assert_eq!(map(&[("other.txt", "o")]), drive);
        assert_eq!(
            map(&[("other.txt", "o"), ("Report.docx", &export)]),
            w.local_files()
        );
    }
}

/// A real `Notes.docx` goes back to its place from the bin while the export of a Google Doc `Notes` is
/// there: it is the person's own file again, and the export goes beside it (#84).
#[tokio::test]
async fn a_real_file_restored_onto_an_exports_place_stays_and_syncs() {
    for way in ["bin", "version"] {
        let w = World::new();
        w.write("other.txt", "o");
        w.write("Notes.docx", "mine");
        assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
        assert!(w.drive.trash_path("Sync/Notes.docx"));
        assert_eq!(RunStatus::Success, w.sync().await.status);
        w.drive.put_google_doc("Sync/Notes", GOOGLE_DOC);
        assert_eq!(RunStatus::Success, w.sync().await.status);
        assert!(w.read("Notes.docx").is_some_and(|c| c.starts_with("export of")));
        let id = w
            .engine
            .store()
            .lock()
            .bin_versions(&w.pair_id, "Notes.docx")
            .unwrap()[0]
            .entry
            .id
            .clone();
        if way == "bin" {
            let r = w.engine.restore_bin_entries(&[id]).await.unwrap();
            assert!(r.failed.is_empty(), "{r:?}");
        } else {
            let version = VersionRef::Local { bin_entry_id: id };
            w.engine
                .restore_version(&w.pair_id, "Notes.docx", &version)
                .await
                .unwrap();
        }
        for _ in 0..2 {
            let r = w.sync().await;
            assert_eq!(RunStatus::Success, r.status, "{way}: {:?}", r.message);
            assert_eq!(Some("mine".to_owned()), w.read("Notes.docx"), "{way}");
            let drive = w.drive_files();
            assert_eq!(Some("mine"), drive.get("Notes.docx").map(String::as_str), "{way}");
            assert_eq!(3, drive.len(), "{way}: {drive:?}");
            assert!(w.read("Notes (Google Doc).docx").is_some(), "{way}");
        }
    }
}

/// More places with two folders of one name than one run looks into: nothing goes from any of them
/// before Wasl looked, and each has its turn. A file that is in neither folder on Drive goes, as in any
/// mirror (#82).
#[tokio::test]
async fn a_mirror_with_many_folders_of_one_name_looks_into_each_in_turn() {
    for many in [21, 45] {
        let w = World::with(|p| p.method = SyncMode::DownloadMirror, None);
        for i in 0..many {
            w.put_drive(&format!("D{i:02}/d.txt"), "d");
        }
        assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
        for i in 0..many {
            let (taken, listed) = (format!("Sync/X{i:02}"), format!("Sync/D{i:02}"));
            w.drive.put_file(&format!("{taken}/new.txt"), b"new");
            // The one synced here stays the newer one, so the listed one.
            assert!(w.drive.restore(&w.drive.id_of(&listed).unwrap(), true));
            assert!(w.drive.move_path(&taken, &listed));
            // The last file here is in neither.
            let name = if i == many - 1 { "alone" } else { "new" };
            w.write(&format!("D{i:02}/{name}.txt"), "new");
        }
        let alone = format!("D{:02}/alone.txt", many - 1);
        let mut went = None;
        for run in 0..4 {
            let calls = w.drive.calls("List");
            let r = w.sync_from_preview().await;
            assert_eq!(RunStatus::Success, r.status, "{many}: {:?}", r.message);
            assert!(w.drive.calls("List") - calls <= 41, "{many}");
            for i in 0..many - 1 {
                assert!(
                    w.read(&format!("D{i:02}/new.txt")).is_some(),
                    "{many}, {run}: {i}"
                );
            }
            if went.is_none() && w.read(&alone).is_none() {
                went = Some(run);
            }
        }
        assert!(went.is_some(), "{many}: the last place never had its turn");
    }
}

/// An export edited here whose Google Doc goes, or makes way for something else on Drive: the edit is in
/// no other place, so it stays as a file of the person's own and syncs. With exports off a real file with
/// its name does the same.
#[tokio::test]
async fn an_edited_export_never_goes_with_its_google_doc() {
    for exports in [true, false] {
        for case in ["trashed", "renamed", "a file", "a folder", "its real name"] {
            let at = format!("exports: {exports}, {case}");
            let w = World::new();
            w.write("other.txt", "o");
            w.drive.put_google_doc("Sync/Report", GOOGLE_DOC);
            assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
            w.set_pair(|p| p.docs_export = exports);
            w.write("Report.docx", "edited here");
            match case {
                "renamed" => assert!(w.drive.move_path("Sync/Report", "Sync/Minutes")),
                "its real name" if exports => continue, // Named in the run, and in the bin.
                "its real name" => drop(w.put_drive("Report.docx", "from Drive")),
                _ => assert!(w.drive.trash_path("Sync/Report")),
            }
            match case {
                "a file" => drop(w.put_drive("Report", "from Drive")),
                "a folder" => drop(w.put_drive("Report/in.txt", "from Drive")),
                _ => {}
            }
            for _ in 0..3 {
                let r = w.sync().await;
                assert_eq!(RunStatus::Success, r.status, "{at}: {:?}", r.message);
                for files in [w.local_files(), w.drive_files()] {
                    assert!(files.values().any(|c| c == "edited here"), "{at}: {files:?}");
                }
            }
            let mut drive = w.drive_files();
            drive.retain(|_, c| c == "from Drive");
            assert_eq!(
                usize::from(!["trashed", "renamed"].contains(&case)),
                drive.len(),
                "{at}"
            );
            for (name, content) in drive {
                assert_eq!(Some(content), w.read(&name), "{at}");
            }
        }
    }
}

/// An untouched export goes with its Google Doc, also when a folder on Drive takes the Doc's title: it is
/// not a file of its own then, and the folder comes down.
#[tokio::test]
async fn a_folder_in_a_google_docs_place_comes_down_and_the_export_goes() {
    let w = World::new();
    w.write("other.txt", "o");
    w.drive.put_google_doc("Sync/Report", GOOGLE_DOC);
    assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
    assert!(w.drive.trash_path("Sync/Report"));
    w.put_drive("Report/in.txt", "in");
    for _ in 0..2 {
        let r = w.sync().await;
        assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
        let all = map(&[("Report/in.txt", "in"), ("other.txt", "o")]);
        assert_eq!(all, w.local_files());
        assert_eq!(all, w.drive_files());
    }
}

/// An export that is not as it was recorded and can't be read, its Google Doc gone: nothing tells whether
/// it was edited, so it stays and is named until it can be read.
#[tokio::test]
async fn an_export_that_cannot_be_read_does_not_go_with_its_google_doc() {
    let w = World::new();
    w.write("other.txt", "o");
    w.drive.put_google_doc("Sync/Report", GOOGLE_DOC);
    assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
    let opens = Arc::new(SlowOpens::default());
    *w.env.slow_opens.lock().unwrap() = Some(opens.clone());
    w.write("Report.docx", "edited here");
    *opens.denied.lock().unwrap() = vec!["Report.docx".into()];
    assert!(w.drive.trash_path("Sync/Report"));
    let r = w.sync().await;
    assert_eq!(RunStatus::Partial, r.status, "{:?}", r.message);
    assert!(said(&w, &r).contains("Report.docx"), "{}", said(&w, &r));
    assert_eq!(Some("edited here".to_owned()), w.read("Report.docx"));
    opens.denied.lock().unwrap().clear();
    assert_eq!(RunStatus::Success, w.sync().await.status);
    assert_eq!(
        Some("edited here"),
        w.drive_files().get("Report.docx").map(String::as_str)
    );
}

/// A real file can't go back to its place because the export there is open in another program, or the bin
/// gives nothing back: the export is still an export, and is not uploaded (#84).
#[tokio::test]
async fn a_restore_that_fails_never_turns_an_export_into_a_file() {
    for way in ["bin", "version"] {
        for stuck in [true, false] {
            let at = format!("{way}, the export is stuck: {stuck}");
            let w = World::new();
            w.write("other.txt", "o");
            w.write("Notes.docx", "mine");
            assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
            assert!(w.drive.trash_path("Sync/Notes.docx"));
            assert_eq!(RunStatus::Success, w.sync().await.status);
            w.drive.put_google_doc("Sync/Notes", GOOGLE_DOC);
            assert_eq!(RunStatus::Success, w.sync().await.status);
            let versions = w.engine.store().lock().bin_versions(&w.pair_id, "Notes.docx");
            let id = versions.unwrap()[0].entry.id.clone();
            let opens = Arc::new(SlowOpens::default());
            *if stuck { &opens.stuck } else { &opens.no_way_back }
                .lock()
                .unwrap() = vec!["Notes.docx".into()];
            *w.env.slow_opens.lock().unwrap() = Some(opens);
            if way == "bin" {
                let r = w
                    .engine
                    .restore_bin_entries(std::slice::from_ref(&id))
                    .await
                    .unwrap();
                assert_eq!(1, r.failed.len(), "{at}");
            } else {
                let version = VersionRef::Local {
                    bin_entry_id: id.clone(),
                };
                let r = w.engine.restore_version(&w.pair_id, "Notes.docx", &version).await;
                assert!(r.is_err(), "{at}");
            }
            *w.env.slow_opens.lock().unwrap() = None;
            for _ in 0..2 {
                let r = w.sync().await;
                assert_eq!(RunStatus::Success, r.status, "{at}: {:?}", r.message);
                let mut drive = w.drive_files();
                assert!(drive.remove("Notes").is_some(), "{at}");
                assert_eq!(map(&[("other.txt", "o")]), drive, "{at}");
                assert!(
                    w.read("Notes.docx").is_some_and(|c| c.starts_with("export of")),
                    "{at}"
                );
            }
            // The file is still in the bin, and comes back once it can.
            let r = w.engine.restore_bin_entries(&[id]).await.unwrap();
            assert!(r.failed.is_empty(), "{at}: {r:?}");
            assert_eq!(RunStatus::Success, w.sync().await.status, "{at}");
            assert_eq!(Some("mine".to_owned()), w.read("Notes.docx"), "{at}");
        }
    }
}

/// A Google Doc is gone and a real file has its export's name on Drive, but that download fails. The old
/// export is still an export then: the next sync puts the real file in its place, with no conflict copy.
/// What the person saved over the export meanwhile is a file of theirs, and is kept beside it (#229).
#[tokio::test]
async fn a_failed_download_over_an_old_export_leaves_no_conflict_copy() {
    for edited in [false, true] {
        let w = World::new();
        w.write("other.txt", "o");
        w.drive.put_google_doc("Sync/Report", GOOGLE_DOC);
        assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
        let export = w.read("Report.docx").unwrap();
        assert!(w.drive.trash_path("Sync/Report"));
        w.put_drive("Report.docx", "real");
        let broken = DriveError::Io("broke off".into());
        w.drive.fail_next(Op::Download, broken);
        let r = w.sync().await;
        assert_eq!(RunStatus::Partial, r.status, "{:?}", r.message);
        assert_eq!(Some(&export), w.read("Report.docx").as_ref());
        if edited {
            w.write("Report.docx", "edited here");
        }
        for _ in 0..2 {
            let r = w.sync().await;
            assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
        }
        assert_eq!(w.local_files(), w.drive_files());
        let all: Vec<String> = w.local_files().into_values().collect();
        assert!(all.contains(&"real".to_owned()), "{all:?}");
        assert_eq!(edited, all.contains(&"edited here".to_owned()), "{all:?}");
        assert_eq!(2 + usize::from(edited), all.len(), "{all:?}");
    }
}

/// 20 Google Docs leave Drive and real files take their exports' names there, in the same or in another
/// case. Nothing is deleted, so nothing is asked, and the run says where the old exports are (#229).
#[tokio::test]
async fn exports_that_real_files_replace_are_named_and_not_asked_about() {
    // `folds`: how the disk takes a name in another case; `None`, as the one the test runs on does.
    let phone = Folding {
        android: true,
        cannot_tell: false,
    };
    let computer = Folding {
        android: false,
        ..phone
    };
    for (ext, folds) in [
        ("docx", None),
        ("DOCX", None),
        ("DOCX", Some(computer)),
        ("DOCX", Some(phone)),
    ] {
        let w = World::new();
        *w.env.folding.lock().unwrap() = folds;
        w.write("other.txt", "o");
        for i in 0..20 {
            w.drive.put_google_doc(&format!("Sync/g{i:02}"), GOOGLE_DOC);
        }
        assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
        let two_files = folds.is_none() && ext != "docx" && !w.path("G00.DOCX").exists();
        for i in 0..20 {
            assert!(w.drive.trash_path(&format!("Sync/g{i:02}")));
            w.put_drive(&format!("g{i:02}.{ext}"), &format!("real {i}"));
        }
        let r = w.sync().await;
        if two_files {
            // Where case makes two files, the exports do go.
            assert_eq!(RunStatus::Blocked, r.status, "{:?}", r.message);
            continue;
        }
        assert_eq!(RunStatus::Success, r.status, "{ext}: {:?}", r.message);
        let events = w.engine.run_log(&r.run_id, wasl_proto::Lang::Ar).unwrap();
        let notes: Vec<_> = events.iter().filter_map(|e| e.words.as_ref()).collect();
        assert_eq!(1, notes.len(), "{ext}: {events:?}");
        assert!(notes[0].text.starts_with("استُبدلت 20 نسخة"), "{}", notes[0].text);
        assert_eq!("note.google_copies_replaced", notes[0].key);
        assert_eq!(Some(20), notes[0].values.count);
        assert_eq!(20, notes[0].details.as_ref().unwrap().lines().count());
        let bin = w.engine.store().lock().bin_entries(None).unwrap();
        assert_eq!(20, bin.len(), "{ext}");
        assert_eq!(21, w.local_files().len(), "{ext}");
        for i in 0..20 {
            assert_eq!(
                Some(format!("real {i}")),
                w.read(&format!("g{i:02}.{ext}")),
                "{ext}"
            );
        }
        let r = w.sync().await;
        assert_eq!(RunStatus::Success, r.status, "{ext}: {:?}", r.message);
        assert_eq!(0, r.summary.unwrap().downloads, "{ext}");
        let events = w.engine.run_log(&r.run_id, wasl_proto::Lang::En).unwrap();
        assert!(events.iter().all(|e| e.words.is_none()), "{ext}: {events:?}");
        assert_eq!(21, w.drive_files().len(), "{ext}");
    }
}
