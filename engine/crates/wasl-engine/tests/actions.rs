//! What the user does after a run: review and restore a stopped deletion, settle conflicts, restore
//! versions, work the recycle bin.

mod common;

use common::{World, map};
use wasl_core::RunStatus;
use wasl_engine::{ConflictChoice, VersionRef, VersionSource};
use wasl_store::BinSide;

async fn synced_world(files: &[(&str, &str)]) -> World {
    let w = World::new();
    for (k, v) in files {
        w.write(k, v);
    }
    assert_eq!(RunStatus::Success, w.sync().await.status);
    w
}

// ---------------------------------------------------------------- stopped deletions

#[tokio::test]
async fn a_stopped_deletion_can_be_reviewed_and_restored_on_both_sides() {
    let mut files: Vec<(String, String)> = (0..12)
        .map(|i| (format!("docs/f{i:02}.txt"), format!("doc {i}")))
        .collect();
    files.extend((0..12).map(|i| (format!("pics/p{i:02}.jpg"), format!("pic {i}"))));
    files.push(("keep.txt".into(), "k".into()));
    let refs: Vec<(&str, &str)> = files.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
    let w = synced_world(&refs).await;

    // A script wipes docs/ on the device and someone empties pics/ on Drive.
    std::fs::remove_dir_all(w.path("docs")).unwrap();
    w.drive.trash_path("Sync/pics");
    assert_eq!(RunStatus::Blocked, w.sync().await.status);

    let review = w.engine.deletion_review(&w.pair_id).await.unwrap();
    assert_eq!((12, 12), (review.files_on_drive, review.files_on_device));
    let folders: Vec<(&str, bool, u32)> = review
        .items
        .iter()
        .filter(|i| i.is_dir)
        .map(|i| (i.key.as_str(), i.on_drive, i.files))
        .collect();
    assert_eq!(
        vec![("docs", true, 12), ("pics", false, 12)],
        folders,
        "folders first, with what is inside"
    );
    assert!(
        review.items.iter().all(|i| i.is_dir),
        "files inside a deleted folder are not listed twice"
    );
    assert_eq!(
        review.bytes,
        files
            .iter()
            .filter(|(k, _)| k != "keep.txt")
            .map(|(_, v)| v.len() as u64)
            .sum::<u64>()
    );

    assert_eq!(24, w.engine.restore_deletions(&w.pair_id).await.unwrap());
    let all: std::collections::BTreeMap<String, String> = files.iter().cloned().collect();
    assert_eq!(all, w.local_files());
    assert_eq!(all, w.drive_files());
    assert!(!w.pair().status.pending_approval);
    assert!(
        w.engine
            .store()
            .lock()
            .blocked_plan(&w.pair_id)
            .unwrap()
            .is_none()
    );
    assert!(w.sync().await.summary.unwrap().is_empty(), "nothing left to do");
}

// ---------------------------------------------------------------- conflicts

async fn conflicted() -> (World, String, String) {
    let w = synced_world(&[("notes.txt", "base")]).await;
    w.write("notes.txt", "device edit");
    w.put_drive("notes.txt", "drive edit");
    assert_eq!(RunStatus::Success, w.sync().await.status);
    let c = w
        .engine
        .store()
        .lock()
        .open_conflicts(Some(&w.pair_id))
        .unwrap()
        .remove(0);
    let copy = c.local_copy_rel.clone().unwrap();
    (w, c.id, copy)
}

#[tokio::test]
async fn conflict_details_show_both_sides() {
    let (w, id, _) = conflicted().await;
    let d = w.engine.conflict_details(&id).await.unwrap().unwrap();
    assert_eq!(("notes.txt", ""), (d.name.as_str(), d.folder.as_str()));
    assert_eq!(Some("device edit".len() as u64), d.device.map(|s| s.size));
    assert_eq!(Some("drive edit".len() as u64), d.drive.map(|s| s.size));
}

#[tokio::test]
async fn keep_drive_bins_the_device_copy_and_undo_brings_it_back() {
    let (w, id, copy) = conflicted().await;
    let undo = w
        .engine
        .resolve_conflict(&id, ConflictChoice::KeepDrive)
        .await
        .unwrap();
    assert_eq!(None, w.read(&copy));
    assert!(w.engine.store().lock().open_conflicts(None).unwrap().is_empty());
    w.sync().await;
    assert_eq!(
        map(&[("notes.txt", "drive edit")]),
        w.drive_files(),
        "the choice reaches Drive"
    );

    w.engine.undo_conflict(&undo).await.unwrap();
    assert_eq!(Some("device edit".into()), w.read(&copy));
    assert_eq!(1, w.engine.store().lock().open_conflicts(None).unwrap().len());
}

#[tokio::test]
async fn keep_device_puts_the_device_version_back_under_the_original_name() {
    let (w, id, copy) = conflicted().await;
    let undo = w
        .engine
        .resolve_conflict(&id, ConflictChoice::KeepDevice)
        .await
        .unwrap();
    assert_eq!(map(&[("notes.txt", "device edit")]), w.local_files());
    w.sync().await;
    assert_eq!(map(&[("notes.txt", "device edit")]), w.drive_files());

    w.engine.undo_conflict(&undo).await.unwrap();
    assert_eq!(
        Some("device edit".into()),
        w.read(&copy),
        "the rename is reversed"
    );
    assert_eq!(
        Some("drive edit".into()),
        w.read("notes.txt"),
        "and the binned file is back"
    );
}

#[tokio::test]
async fn keep_both_only_closes_the_conflict() {
    let (w, id, copy) = conflicted().await;
    w.engine
        .resolve_conflict(&id, ConflictChoice::KeepBoth)
        .await
        .unwrap();
    assert_eq!(Some("device edit".into()), w.read(&copy));
    assert_eq!(Some("drive edit".into()), w.read("notes.txt"));
    assert!(w.engine.store().lock().open_conflicts(None).unwrap().is_empty());
}

// ---------------------------------------------------------------- versions

#[tokio::test]
async fn versions_merge_drive_revisions_and_local_copies_and_restore() {
    let w = synced_world(&[("a.txt", "v1 device")]).await;
    w.put_drive("a.txt", "v2 drive");
    w.sync().await; // the device's v1 goes to the local bin
    w.put_drive("a.txt", "v3 drive");
    w.sync().await;

    let v = w.engine.file_versions(&w.pair_id, "a.txt").await.unwrap();
    assert_eq!(
        ("a.txt", "My Drive/Sync/a.txt", "Sync"),
        (v.name.as_str(), v.path.as_str(), v.pair_name.as_str())
    );
    let drive: Vec<&wasl_engine::VersionEntry> = v
        .entries
        .iter()
        .filter(|e| matches!(e.version, VersionRef::Drive { .. }))
        .collect();
    assert_eq!(3, drive.len());
    assert_eq!(1, v.entries.iter().filter(|e| e.current).count());
    assert!(v.entries.iter().find(|e| e.current).unwrap().at >= drive.iter().map(|e| e.at).max().unwrap());
    assert!(
        drive.iter().any(|e| e.source == VersionSource::Device),
        "v1 was uploaded from this device"
    );
    assert!(
        v.entries
            .iter()
            .any(|e| matches!(e.version, VersionRef::Local { .. })),
        "replaced local copies are listed"
    );

    // Restore the oldest Drive revision: current on the device now, on Drive after a sync.
    // The revision this device uploaded is v1.
    let oldest = drive
        .iter()
        .find(|e| e.source == VersionSource::Device)
        .unwrap()
        .version
        .clone();
    w.engine
        .restore_version(&w.pair_id, "a.txt", &oldest)
        .await
        .unwrap();
    assert_eq!(Some("v1 device".into()), w.read("a.txt"));
    assert_eq!(RunStatus::Success, w.sync().await.status);
    assert_eq!("v1 device", w.drive_files()["a.txt"]);

    // Save a copy of a revision beside the file.
    let copy = w
        .engine
        .save_version_copy(&w.pair_id, "a.txt", &oldest, 1_760_000_000_000)
        .await
        .unwrap();
    assert!(
        copy.starts_with("a (version ") && copy.ends_with(").txt"),
        "{copy}"
    );
    assert_eq!(Some("v1 device".into()), w.read(&copy));

    // Keep forever.
    let rev = match &oldest {
        VersionRef::Drive { revision_id } => revision_id.clone(),
        _ => unreachable!(),
    };
    w.engine
        .keep_revision(&w.pair_id, "a.txt", &rev, true)
        .await
        .unwrap();
    let again = w.engine.file_versions(&w.pair_id, "a.txt").await.unwrap();
    assert!(again.entries.iter().any(|e| e.keep_forever));
}

/// #175: what is added to the name took it past 255 bytes, and no copy could be saved.
#[tokio::test]
async fn a_copy_of_a_version_of_a_file_with_the_longest_name_is_saved() {
    let w = World::new();
    let name = format!("{}.txt", "b".repeat(251));
    w.write(&name, "v1 device");
    assert_eq!(RunStatus::Success, w.sync().await.status);
    w.write(&name, "v2 device");
    assert_eq!(RunStatus::Success, w.sync().await.status);
    let versions = w.engine.file_versions(&w.pair_id, &name).await.unwrap();
    let oldest = versions
        .entries
        .iter()
        .rfind(|e| e.source == VersionSource::Device);
    let oldest = oldest.unwrap().version.clone();
    let mut copies = Vec::new();
    for end in [").txt", ") (2).txt"] {
        let copy = w
            .engine
            .save_version_copy(&w.pair_id, &name, &oldest, 1_760_000_000_000)
            .await
            .unwrap();
        assert!(copy.len() == 255 && copy.ends_with(end), "{}: {copy}", copy.len());
        assert!(copy.contains("b (version "), "{copy}");
        assert_eq!(Some("v1 device".into()), w.read(&copy));
        copies.push(copy);
    }
    assert_ne!(copies[0], copies[1]);
}

// ---------------------------------------------------------------- recycle bin

#[tokio::test]
async fn restoring_over_a_newer_file_bins_the_newer_one_first() {
    let w = synced_world(&[("a.txt", "old")]).await;
    w.put_drive("a.txt", "new");
    w.sync().await; // "old" is in the bin
    let old = w.engine.store().lock().bin_entries(None).unwrap().remove(0);
    let r = w
        .engine
        .restore_bin_entries(std::slice::from_ref(&old.entry.id))
        .await
        .unwrap();
    assert_eq!((1, 0), (r.restored.len(), r.failed.len()));
    assert_eq!(Some("old".into()), w.read("a.txt"));
    let bin = w.engine.store().lock().bin_entries(None).unwrap();
    assert_eq!(1, bin.len(), "the newer file took its place in the bin");

    // Undo puts "old" back in the bin and "new" stays in the bin too.
    w.engine.undo_bin_restore(&r.restored).await.unwrap();
    assert_eq!(None, w.read("a.txt"));
    assert_eq!(2, w.engine.store().lock().bin_entries(None).unwrap().len());
}

#[tokio::test]
async fn delete_forever_and_empty_the_bin_on_both_sides() {
    let w = synced_world(&[("a.txt", "a"), ("b.txt", "b")]).await;
    w.remove("a.txt");
    w.drive.trash_path("Sync/b.txt");
    w.sync().await;
    let bin = w.engine.store().lock().bin_entries(None).unwrap();
    assert_eq!(2, bin.len());
    let drive_entry = bin
        .iter()
        .find(|b| b.entry.side == BinSide::Drive)
        .unwrap()
        .clone();
    let drive_id = drive_entry.entry.remote_file_id.clone().unwrap();
    assert_eq!(
        1,
        w.engine
            .delete_bin_forever(std::slice::from_ref(&drive_entry.entry.id))
            .await
            .unwrap()
    );
    assert!(
        !w.drive.is_trashed(&drive_id) && w.drive.id_of("Sync/a.txt").is_none(),
        "gone from Drive's bin"
    );
    assert_eq!(1, w.engine.empty_bin().await.unwrap());
    assert!(w.engine.store().lock().bin_entries(None).unwrap().is_empty());
    assert_eq!(
        0,
        std::fs::read_dir(&w.env.bin).map_or(0, |d| d.count()),
        "local bin files deleted"
    );
}

/// `Sync/Report`, a Google Doc, and 30 files are synced and then gone from Drive, enough to ask first.
/// Returns the Doc's id.
async fn a_doc_and_thirty_files_gone(w: &World, doc: &str) -> String {
    w.write("keep.txt", "k");
    for i in 0..30 {
        w.write(&format!("f{i}.txt"), &format!("file {i}"));
    }
    let id = w.drive.put_google_doc(doc, wasl_core::docs::GOOGLE_DOC);
    assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
    for i in 0..30 {
        assert!(w.drive.trash_path(&format!("Sync/f{i}.txt")));
    }
    id
}

/// Restore brings the files back, and the Doc out of Drive's bin; its export is never uploaded beside
/// it. Where the Doc can't come back, the export is an ordinary file from then on, and the restore says
/// so. Either way the folder goes on syncing (#84).
#[tokio::test]
async fn restoring_after_a_stop_never_leaves_the_folder_blocked_over_an_export() {
    for case in [
        "in the bin",
        "gone for good",
        "moved away",
        "renamed",
        "folder in the bin",
        "a plain file in its place",
        "offline",
    ] {
        let w = World::new();
        let doc = if case == "folder in the bin" {
            "Sync/D/Report"
        } else {
            "Sync/Report"
        };
        let id = a_doc_and_thirty_files_gone(&w, doc).await;
        let export = format!("{}.docx", doc.trim_start_matches("Sync/"));
        match case {
            "moved away" => assert!(w.drive.move_path(doc, "Elsewhere/Report")),
            "renamed" => assert!(w.drive.move_path(doc, "Sync/Minutes")),
            "folder in the bin" => assert!(w.drive.trash_path("Sync/D")),
            _ => assert!(w.drive.trash_path(doc)),
        }
        if case == "gone for good" {
            use wasl_engine::Remote as _;
            w.drive.delete_permanently(&id).await.unwrap();
        }
        if case == "a plain file in its place" {
            w.put_drive("Report", "plain");
        }
        assert_eq!(RunStatus::Blocked, w.sync().await.status, "{case}");
        let back = ["in the bin", "offline"].contains(&case);
        if case == "offline" {
            let e = wasl_drive::DriveError::Network("no connection".into());
            w.drive.fail_next(wasl_engine::Op::Whereabouts, e);
            assert_eq!(30, w.engine.restore_deletions(&w.pair_id).await.unwrap());
        } else {
            // One that is in the folder under another name was never asked about.
            let files = if case == "renamed" { 30 } else { 31 };
            assert_eq!(
                files,
                w.engine.restore_deletions(&w.pair_id).await.unwrap(),
                "{case}"
            );
        }
        let run = w.engine.store().lock().runs(Some(&w.pair_id), 1).unwrap()[0]
            .id
            .clone();
        let events = w.engine.store().lock().run_events(&run).unwrap();
        let note = events
            .iter()
            .find(|e| e.message.contains("ordinary files from now on"));
        assert_eq!(!back && case != "renamed", note.is_some(), "{case}: {events:?}");
        if let Some(note) = note {
            assert!(note.message.contains(&export), "{case}: {note:?}");
            let in_bin = note.message.contains("may still be in Drive's bin");
            assert_eq!(case == "folder in the bin", in_bin, "{case}: {note:?}");
        }
        for run in 0..3 {
            w.write("new.txt", &format!("new {run}"));
            if !back {
                w.write(&export, &format!("edit {run}"));
            }
            let r = w.sync().await;
            assert_eq!(RunStatus::Success, r.status, "{case}, {run}: {:?}", r.message);
            if case == "renamed" && run == 0 {
                // The Doc's new export came first; the edited old one is a file of its own since.
                assert_eq!(RunStatus::Success, w.sync().await.status);
            }
            let drive = w.drive_files();
            assert_eq!(
                Some(&format!("new {run}")),
                drive.get("new.txt"),
                "{case}: a new file reaches Drive"
            );
            assert_eq!(back, w.drive.id_of(doc).is_some_and(|i| i == id), "{case}");
            assert!(w.read(&export).is_some(), "{case}: the export stays");
            let there = drive.get(&export);
            assert_eq!((!back).then(|| format!("edit {run}")), there.cloned(), "{case}");
        }
    }
}

/// The export of a Google Doc that could not come back was edited here. Whatever Drive gets at its name
/// or the Doc's later, the edit stays a file here and on Drive.
#[tokio::test]
async fn an_edit_in_what_was_an_export_outlives_whatever_drive_gets_in_its_place() {
    for (case, name, folder_here) in [
        ("a real file", "Report.docx", false),
        ("a plain file with the title", "Report", false),
        ("a folder with the title", "Report/in.txt", false),
        ("a folder on both sides", "Report/in.txt", true),
        ("a new Google file", "", false),
    ] {
        for edited_first in [true, false] {
            let at = format!("{case}, edited before a sync: {edited_first}");
            let w = World::new();
            let id = a_doc_and_thirty_files_gone(&w, "Sync/Report").await;
            assert!(w.drive.trash_path("Sync/Report"));
            assert_eq!(RunStatus::Blocked, w.sync().await.status, "{at}");
            {
                use wasl_engine::Remote as _;
                w.drive.delete_permanently(&id).await.unwrap();
            }
            w.engine.restore_deletions(&w.pair_id).await.unwrap();
            if !edited_first {
                assert_eq!(RunStatus::Success, w.sync().await.status, "{at}");
            }
            w.write("Report.docx", "edited here");
            if folder_here {
                w.write("Report/mine.txt", "mine");
            }
            match name {
                "" => drop(w.drive.put_google_doc("Sync/Report", wasl_core::docs::GOOGLE_DOC)),
                name => drop(w.put_drive(name, "from Drive")),
            }
            for _ in 0..3 {
                let r = w.sync().await;
                assert_eq!(RunStatus::Success, r.status, "{at}: {:?}", r.message);
                for files in [w.local_files(), w.drive_files()] {
                    assert!(files.values().any(|c| c == "edited here"), "{at}: {files:?}");
                }
            }
            let here = w.local_files();
            match name {
                "" => assert!(here.contains_key("Report (Google Doc).docx"), "{at}: {here:?}"),
                name => assert_eq!(Some("from Drive"), here.get(name).map(String::as_str), "{at}"),
            }
        }
    }
}

/// Two devices export one Google Doc, and it is gone for good. A file the person restores on one of them
/// stays on both and on Drive, whatever the other device was asked or answered before it came: the other
/// one's old export has the very name, size and time of the file it gets.
#[tokio::test]
async fn a_file_restored_on_one_device_is_never_deleted_by_another() {
    for case in [
        "not asked",
        "asked, then nothing is missing",
        "asked, then answers delete",
        "asked, then restores too",
        "answered delete before",
    ] {
        for edited in ["", "where it was restored", "on the other device"] {
            let at = format!("{case}, edited: {edited:?}");
            let a = World::new();
            let id = a_doc_and_thirty_files_gone(&a, "Sync/Report").await;
            let b = a.another_device(None);
            for i in 0..30 {
                a.put_drive(&format!("g{i}.txt"), &format!("more {i}"));
            }
            assert_eq!(RunStatus::Success, b.sync_from_preview().await.status, "{at}");
            assert_eq!(a.read("Report.docx"), b.read("Report.docx"), "{at}");
            assert!(a.drive.trash_path("Sync/Report"));
            {
                use wasl_engine::Remote as _;
                a.drive.delete_permanently(&id).await.unwrap();
            }
            assert_eq!(RunStatus::Blocked, a.sync().await.status, "{at}");
            if case != "not asked" {
                for i in 0..30 {
                    assert!(a.drive.trash_path(&format!("Sync/g{i}.txt")));
                }
                assert_eq!(RunStatus::Blocked, b.sync().await.status, "{at}");
            }
            if case == "answered delete before" {
                b.sync_from_preview().await;
                assert_eq!(None, b.read("Report.docx"), "{at}");
            }
            match edited {
                "" => {}
                "on the other device" => b.write("Report.docx", "an edit"),
                _ => a.write("Report.docx", "an edit"),
            }
            a.engine.restore_deletions(&a.pair_id).await.unwrap();
            if edited == "where it was restored" {
                // Its edit makes it a file of the person's own, which goes up with the next sync.
                assert_eq!(RunStatus::Success, a.sync().await.status, "{at}");
            }
            let restored = a.read("Report.docx").unwrap();
            assert_eq!(Some(&restored), a.drive_files().get("Report.docx"), "{at}");

            if case == "asked, then nothing is missing" {
                for i in 0..30 {
                    a.put_drive(&format!("g{i}.txt"), &format!("more {i}"));
                }
            }
            if case == "asked, then answers delete" {
                b.sync_from_preview().await;
            }
            if case == "asked, then restores too" {
                b.engine.restore_deletions(&b.pair_id).await.unwrap();
            }
            for run in 0..3 {
                for w in [&b, &a] {
                    let r = w.sync().await;
                    assert_eq!(RunStatus::Success, r.status, "{at}, {run}: {:?}", r.message);
                    for files in [a.local_files(), a.drive_files()] {
                        assert!(files.values().any(|c| *c == restored), "{at}, {run}: {files:?}");
                        assert!(files.contains_key("Report.docx"), "{at}, {run}: {files:?}");
                    }
                }
            }
            assert_eq!(a.drive_files(), b.local_files(), "{at}");
            assert_eq!(a.drive_files(), a.local_files(), "{at}");
            let edits = b.local_files().values().filter(|c| *c == "an edit").count();
            assert_eq!(
                usize::from(!edited.is_empty()),
                edits,
                "{at}: {:?}",
                b.local_files()
            );
        }
    }
}

/// A folder of Google files renamed on Drive is no question: each still has its place in the pair, and
/// its export goes there. An edited one stays a file of the person's own (#84).
#[tokio::test]
async fn renaming_a_folder_of_google_files_on_drive_asks_nothing() {
    let w = World::new();
    w.write("keep.txt", "k");
    for i in 0..40 {
        w.drive
            .put_google_doc(&format!("Sync/Old/Doc {i}"), wasl_core::docs::GOOGLE_DOC);
    }
    assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
    w.write("Old/Doc 7.docx", "edited here");
    assert!(w.drive.move_path("Sync/Old", "Sync/New"));
    for _ in 0..3 {
        let r = w.sync().await;
        assert_eq!(RunStatus::Success, r.status, "{:?}", r.message);
    }
    let here = w.local_files();
    for i in 0..40 {
        assert!(here.contains_key(&format!("New/Doc {i}.docx")), "{i}: {here:?}");
    }
    assert_eq!(42, here.len(), "{here:?}");
    assert_eq!(
        Some("edited here"),
        here.get("Old/Doc 7.docx").map(String::as_str)
    );
    let drive = w.drive_files();
    assert_eq!(
        Some("edited here"),
        drive.get("Old/Doc 7.docx").map(String::as_str)
    );
    assert!(!drive.contains_key("New/Doc 1.docx") && !drive.contains_key("Old/Doc 1.docx"));
}

/// In a folder that mirrors Drive, a copy that Drive can't take is gone with the next sync, and the restore
/// says that. One that Drive takes stays, with the person's edit.
#[tokio::test]
async fn a_restore_in_a_mirror_says_when_a_copy_goes_with_the_next_sync() {
    for (taken, edited) in [(true, false), (true, true), (false, false), (false, true)] {
        let at = format!("name taken on Drive: {taken}, edited: {edited}");
        let w = World::with(|p| p.method = wasl_core::SyncMode::DownloadMirror, None);
        w.put_drive("keep.txt", "k");
        for i in 0..30 {
            w.put_drive(&format!("f{i}.txt"), "file");
        }
        w.drive.put_google_doc("Sync/Report", wasl_core::docs::GOOGLE_DOC);
        assert_eq!(RunStatus::Success, w.sync_from_preview().await.status, "{at}");
        for i in 0..30 {
            assert!(w.drive.trash_path(&format!("Sync/f{i}.txt")));
        }
        assert!(w.drive.move_path("Sync/Report", "Elsewhere/Report"));
        assert_eq!(RunStatus::Blocked, w.sync().await.status, "{at}");
        if taken {
            w.put_drive("Report.docx", "another file");
        }
        if edited {
            w.write("Report.docx", "edited here");
        }
        let mine = w.read("Report.docx").unwrap();
        w.engine.restore_deletions(&w.pair_id).await.unwrap();
        let events = {
            let s = w.engine.store().lock();
            let run = s.runs(Some(&w.pair_id), 1).unwrap()[0].id.clone();
            s.run_events(&run).unwrap()
        };
        let says = |t: &str| events.iter().any(|e| e.message.contains(t));
        let goes = "the next sync moves their copies here to the recycle bin: Report.docx";
        assert_eq!(taken, says(goes), "{at}: {events:?}");
        // An edited one is an ordinary file before the restore already.
        assert_eq!(!taken && !edited, says("ordinary files from now on"), "{at}");
        for _ in 0..2 {
            assert_eq!(RunStatus::Success, w.sync().await.status, "{at}");
            let want = if taken { "another file" } else { &mine };
            assert_eq!(Some(want), w.read("Report.docx").as_deref(), "{at}");
            assert_eq!(
                Some(want),
                w.drive_files().get("Report.docx").map(String::as_str),
                "{at}"
            );
        }
    }
}
