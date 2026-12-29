//! Name identity (docs/adr/0004-name-identity.md): names that differ only in case or in Unicode
//! normalisation are one name. Regression tests for #137, #138, #140 and #143. The device folders
//! fold names as Windows, macOS and Android do on any host (`Folding`), so Linux CI runs them too.
mod common;
use common::*;
use wasl_core::RunStatus;

const FOLDED: Option<Folding> = Some(Folding {
    android: false,
    cannot_tell: false,
});
const PHONE: Option<Folding> = Some(Folding {
    android: true,
    cannot_tell: false,
});

fn bin_is_empty(w: &World) -> bool {
    std::fs::read_dir(&w.env.bin).map_or(true, |mut d| d.next().is_none())
}

/// The device's spelling of the folder `name` (it may differ from Drive's by case or accents).
fn local_dir(w: &World, name: &str) -> String {
    std::fs::read_dir(&w.env.root)
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .find(|n| wasl_core::identity::same_name(n, name))
        .unwrap_or_else(|| panic!("no folder {name} here"))
}

fn folded_world() -> World {
    let w = World::new();
    *w.env.folding.lock().unwrap() = FOLDED;
    w
}

/// #138: a case-only rename on Drive renames the device's file; nothing is binned or trashed.
#[tokio::test]
async fn case_only_rename_on_drive_renames_the_file_here() {
    let w = folded_world();
    w.put_drive("Foo.txt", "precious");
    w.put_drive("other.txt", "o");
    assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
    assert!(w.drive.move_path("Sync/Foo.txt", "Sync/foo.txt"));
    for _ in 0..3 {
        let o = w.sync().await;
        assert_eq!(RunStatus::Success, o.status, "{:?}", o.message);
    }
    assert_eq!(
        map(&[("foo.txt", "precious"), ("other.txt", "o")]),
        w.drive_files()
    );
    assert_eq!(
        map(&[("foo.txt", "precious"), ("other.txt", "o")]),
        w.local_files()
    );
}

/// #138, when the device's copy changed too: the rename cannot be followed, but the file is still
/// one file under Drive's name, and the edit reaches Drive.
#[tokio::test]
async fn case_only_rename_on_drive_of_a_file_edited_here_keeps_the_edit() {
    let w = folded_world();
    w.put_drive("Foo.txt", "v1");
    w.put_drive("other.txt", "o");
    assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
    assert!(w.drive.move_path("Sync/Foo.txt", "Sync/foo.txt"));
    w.clock.advance(10_000);
    w.write("Foo.txt", "v2, edited here");
    for _ in 0..3 {
        let o = w.sync().await;
        assert_eq!(RunStatus::Success, o.status, "{:?}", o.message);
    }
    assert_eq!(
        map(&[("foo.txt", "v2, edited here"), ("other.txt", "o")]),
        w.drive_files()
    );
    // The device keeps its spelling for the key Drive renamed; nothing went to the bin.
    assert_eq!(
        map(&[("Foo.txt", "v2, edited here"), ("other.txt", "o")]),
        w.local_files()
    );
    assert!(bin_is_empty(&w));
}

/// #140: a case variant added on Drive next to a synced file is reported; nothing is deleted on
/// either side.
#[tokio::test]
async fn case_variant_added_on_drive_is_reported_and_nothing_is_deleted() {
    let w = folded_world();
    w.put_drive("Report.txt", "mine");
    w.put_drive("other.txt", "o");
    assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
    w.clock.advance(10_000);
    w.put_drive("report.txt", "theirs");
    let notes = w.engine.preview(&w.pair_id).await.unwrap().notes;
    assert!(
        notes
            .iter()
            .any(|n| n.contains("same name twice") && n.contains("eport.txt")),
        "the clash is reported: {notes:?}"
    );
    for _ in 0..3 {
        let o = w.sync().await;
        assert_eq!(RunStatus::Success, o.status, "{:?}", o.message);
    }
    assert_eq!(
        map(&[
            ("Report.txt", "mine"),
            ("other.txt", "o"),
            ("report.txt", "theirs")
        ]),
        w.drive_files()
    );
    assert_eq!(
        map(&[("Report.txt", "mine"), ("other.txt", "o")]),
        w.local_files()
    );
}

/// #137: a case-only rename on the PC reaches a phone (casefolded storage) as one file with the
/// new name, never as `Meeting (1).txt`.
#[tokio::test]
async fn case_only_rename_on_a_device_reaches_the_phone_as_one_file() {
    let pc = folded_world();
    pc.put_drive("meeting.txt", "notes");
    pc.put_drive("other.txt", "o");
    assert_eq!(RunStatus::Success, pc.sync_from_preview().await.status);
    let phone = pc.another_device(PHONE);
    assert_eq!(RunStatus::Success, phone.sync_from_preview().await.status);
    assert_eq!(
        map(&[("meeting.txt", "notes"), ("other.txt", "o")]),
        phone.local_files()
    );

    // Two steps through a temporary name, as Explorer does.
    std::fs::rename(pc.path("meeting.txt"), pc.path("tmp.txt")).unwrap();
    std::fs::rename(pc.path("tmp.txt"), pc.path("Meeting.txt")).unwrap();
    for w in [&pc, &phone, &pc, &phone] {
        let o = w.sync().await;
        assert_eq!(RunStatus::Success, o.status, "{:?}", o.message);
    }
    let want = map(&[("Meeting.txt", "notes"), ("other.txt", "o")]);
    assert_eq!(want, pc.drive_files());
    assert_eq!(want, pc.local_files());
    assert_eq!(want, phone.local_files());
}

// NFC: U+0623 (alef with hamza above); NFD: U+0627 U+0654. Latin: é as U+00E9 and as e + U+0301.
const NEWS_NFC: &str = "\u{0623}\u{062E}\u{0628}\u{0627}\u{0631}.txt";
const NEWS_NFD: &str = "\u{0627}\u{0654}\u{062E}\u{0628}\u{0627}\u{0631}.txt";
const CAFE_NFC: &str = "caf\u{00E9}.txt";
const CAFE_NFD: &str = "cafe\u{0301}.txt";

async fn nfd_here_nfc_on_drive(w: World) {
    w.put_drive(NEWS_NFC, "same");
    w.write(NEWS_NFD, "same");
    w.put_drive(CAFE_NFC, "café");
    w.write(CAFE_NFD, "café");
    for _ in 0..2 {
        let o = w.sync_from_preview().await;
        assert_eq!(RunStatus::Success, o.status, "{:?}", o.message);
    }
    assert_eq!(map(&[(NEWS_NFC, "same"), (CAFE_NFC, "café")]), w.drive_files());
    assert_eq!(2, w.local_files().len(), "{:?}", w.local_files());
}

/// #143: one name in NFD on the device and NFC on Drive is one file, on a folder that keeps both
/// spellings apart (NTFS, Linux)…
#[tokio::test]
async fn nfc_and_nfd_spellings_are_one_file() {
    nfd_here_nfc_on_drive(World::new()).await;
}

/// …and on one that folds them (APFS), where two keys would be one file deleted after download.
#[tokio::test]
async fn nfc_and_nfd_spellings_are_one_file_on_a_folding_folder() {
    nfd_here_nfc_on_drive(folded_world()).await;
}

/// A case-sensitive device (Linux) holding two spellings of one name uploads neither: Drive and the
/// other devices could not keep them apart. Both stay, reported.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn two_spellings_on_a_case_sensitive_device_are_reported_not_uploaded() {
    let w = World::new();
    w.write("Notes.txt", "a");
    w.write("notes.txt", "b");
    w.write("other.txt", "o");
    let notes = w.engine.preview(&w.pair_id).await.unwrap().notes;
    assert!(notes.iter().any(|n| n.contains("same name twice")), "{notes:?}");
    w.sync_from_preview().await;
    assert_eq!(map(&[("other.txt", "o")]), w.drive_files());
    assert_eq!(3, w.local_files().len());
}

/// A folder Drive respelled by case only: new files and folders made here inside it upload into it
/// (they used to fail every run with "parent folder … is missing on Drive"), and no empty old
/// folder is left beside it on a device that keeps both spellings apart.
async fn respelled_folder_takes_new_files(w: World) {
    w.put_drive("Docs/a.txt", "a");
    w.put_drive("other.txt", "o");
    assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
    assert!(w.drive.move_path("Sync/Docs", "Sync/docs"));
    let o = w.sync().await;
    assert_eq!(RunStatus::Success, o.status, "{:?}", o.message);
    let dir = local_dir(&w, "docs");
    w.write(&format!("{dir}/b.txt"), "b");
    w.write(&format!("{dir}/sub/c.txt"), "c");
    for _ in 0..2 {
        let o = w.sync().await;
        assert_eq!(RunStatus::Success, o.status, "{:?}", o.message);
    }
    assert_eq!(
        map(&[
            ("docs/a.txt", "a"),
            ("docs/b.txt", "b"),
            ("docs/sub/c.txt", "c"),
            ("other.txt", "o")
        ]),
        w.drive_files()
    );
    assert_eq!(4, w.local_files().len(), "{:?}", w.local_files());
    let notes = w.engine.preview(&w.pair_id).await.unwrap().notes;
    assert!(!notes.iter().any(|n| n.contains("same name twice")), "{notes:?}");
}

/// The old folder may hold a file somebody saved, left under a private name by a stop: that one goes
/// to the bin.
#[tokio::test]
async fn a_respelled_folder_does_not_take_a_saved_file_along() {
    let w = World::new();
    // Windows keeps these two apart too.
    let (old, new) = ("Caf\u{e9}", "Cafe\u{301}");
    w.put_drive(&format!("{old}/a.txt"), "a");
    w.put_drive("other.txt", "o");
    w.sync_from_preview().await;
    w.write(&format!("{old}/1766000000000_4321_7.wasl-part"), "saved");
    assert!(w.drive.move_path(&format!("Sync/{old}"), &format!("Sync/{new}")));
    w.sync().await;
    let bin = w.engine.store().lock().bin_entries(Some(&w.pair_id)).unwrap();
    let binned = bin
        .iter()
        .any(|b| b.entry.key == format!("{old}/1766000000000_4321_7"));
    // Where both spellings are one folder it stays, and the file in it too.
    let there = w
        .read(&format!("{new}/1766000000000_4321_7.wasl-part"))
        .as_deref()
        == Some("saved");
    assert!(binned != there, "in the bin: {binned}, in the folder: {there}");
}

#[tokio::test]
async fn folder_respelled_on_drive_takes_new_files() {
    respelled_folder_takes_new_files(World::new()).await;
}

#[tokio::test]
async fn folder_respelled_on_drive_takes_new_files_on_a_folding_folder() {
    respelled_folder_takes_new_files(folded_world()).await;
}

/// #143 for a folder: an NFD folder here meets its NFC spelling on Drive; a file added in it later
/// uploads into Drive's folder.
#[tokio::test]
async fn nfd_folder_meeting_its_nfc_spelling_takes_new_files() {
    let w = World::new();
    w.put_drive("caf\u{e9}/a.txt", "a");
    w.write("cafe\u{301}/a.txt", "a");
    assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
    w.write("cafe\u{301}/b.txt", "b");
    for _ in 0..2 {
        let o = w.sync().await;
        assert_eq!(RunStatus::Success, o.status, "{:?}", o.message);
    }
    assert_eq!(
        map(&[("caf\u{e9}/a.txt", "a"), ("caf\u{e9}/b.txt", "b")]),
        w.drive_files()
    );
}

/// A rename here while Drive edited the old name is not a clash: Drive's edit reaches the device
/// and nothing is held back for good.
#[tokio::test]
async fn rename_here_while_drive_edits_the_file_keeps_drives_edit() {
    let w = folded_world();
    w.put_drive("meeting.txt", "v1");
    w.put_drive("other.txt", "o");
    assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
    std::fs::rename(w.path("meeting.txt"), w.path("Meeting.txt")).unwrap();
    w.clock.advance(10_000);
    w.put_drive("meeting.txt", "v2 from Drive");
    let notes = w.engine.preview(&w.pair_id).await.unwrap().notes;
    assert!(!notes.iter().any(|n| n.contains("same name twice")), "{notes:?}");
    for _ in 0..2 {
        let o = w.sync().await;
        assert_eq!(RunStatus::Success, o.status, "{:?}", o.message);
    }
    let local = w.local_files();
    assert!(local.values().any(|v| v == "v2 from Drive"), "{local:?}");
    assert_eq!(2, local.len(), "{local:?}");
    assert_eq!(
        map(&[("meeting.txt", "v2 from Drive"), ("other.txt", "o")]),
        w.drive_files()
    );
}

/// Renamed on both sides by case only, differently: one file on each side, content intact.
#[tokio::test]
async fn case_only_rename_on_both_sides_ends_as_one_file() {
    let w = folded_world();
    w.put_drive("meeting.txt", "notes");
    w.put_drive("other.txt", "o");
    assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
    std::fs::rename(w.path("meeting.txt"), w.path("Meeting.txt")).unwrap();
    assert!(w.drive.move_path("Sync/meeting.txt", "Sync/MEETING.txt"));
    for _ in 0..3 {
        let o = w.sync().await;
        assert_eq!(RunStatus::Success, o.status, "{:?}", o.message);
    }
    let (local, drive) = (w.local_files(), w.drive_files());
    assert_eq!(2, local.len(), "{local:?}");
    assert_eq!(2, drive.len(), "{drive:?}");
    assert_eq!(local.keys().collect::<Vec<_>>(), drive.keys().collect::<Vec<_>>());
    assert!(drive.values().any(|v| v == "notes"));
}

/// A clash ends once one of the names is renamed: both files sync.
#[tokio::test]
async fn a_clash_resolves_once_one_name_is_renamed() {
    let w = folded_world();
    w.put_drive("Report.txt", "mine");
    assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
    w.clock.advance(10_000);
    w.put_drive("report.txt", "theirs");
    w.sync().await;
    assert!(w.drive.move_path("Sync/report.txt", "Sync/report (theirs).txt"));
    for _ in 0..2 {
        let o = w.sync().await;
        assert_eq!(RunStatus::Success, o.status, "{:?}", o.message);
    }
    let want = map(&[("Report.txt", "mine"), ("report (theirs).txt", "theirs")]);
    assert_eq!(want, w.drive_files());
    assert_eq!(want, w.local_files());
}

/// A rename here by case while Drive deleted the file: the file uploads under its new name and
/// nothing is lost or held as a clash.
#[tokio::test]
async fn rename_here_while_drive_deletes_the_file_uploads_it() {
    let w = folded_world();
    w.put_drive("meeting.txt", "notes");
    w.put_drive("other.txt", "o");
    assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
    std::fs::rename(w.path("meeting.txt"), w.path("Meeting.txt")).unwrap();
    assert!(w.drive.trash_path("Sync/meeting.txt"));
    for _ in 0..2 {
        let o = w.sync().await;
        assert_eq!(RunStatus::Success, o.status, "{:?}", o.message);
    }
    let want = map(&[("Meeting.txt", "notes"), ("other.txt", "o")]);
    assert_eq!(want, w.drive_files());
    assert_eq!(want, w.local_files());
}

/// A file Drive moves into a folder whose name clashes (`Docs` and `docs` on Drive) is not followed
/// into it, and not deleted here as if Drive had deleted it: it waits with the clash.
#[tokio::test]
async fn a_move_into_a_clashing_folder_waits_with_the_clash() {
    let w = World::new();
    w.put_drive("a.txt", "a");
    w.put_drive("Docs/x.txt", "x");
    assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
    w.clock.advance(10_000);
    w.drive.mkdirs("Sync/docs");
    assert!(w.drive.move_path("Sync/a.txt", "Sync/docs/a.txt"));
    for _ in 0..2 {
        w.sync().await;
    }
    assert_eq!(map(&[("Docs/x.txt", "x"), ("a.txt", "a")]), w.local_files());
    assert!(bin_is_empty(&w));
    assert_eq!(map(&[("Docs/x.txt", "x"), ("docs/a.txt", "a")]), w.drive_files());
}

/// wasl#18: Drive names a Windows disk refuses arrive under one stable accepted name, are not
/// retried as failures, and the same files edited here go back to the original Drive names.
const AWKWARD: [&str; 5] = ["CON", "aux.txt", "report.", "notes ", "a:b.txt"];

fn windows_world() -> World {
    let w = World::new();
    *w.env.windows_names.lock().unwrap() = true;
    w
}

#[tokio::test]
async fn drive_names_windows_refuses_arrive_under_a_stable_name_and_are_not_retried() {
    let w = windows_world();
    for n in AWKWARD {
        w.put_drive(n, &format!("content of {n}"));
    }
    let first = w.sync().await;
    assert_eq!(RunStatus::Success, first.status, "{:?}", first.message);
    let local = w.local_files();
    assert_eq!(AWKWARD.len(), local.len(), "{local:?}");
    for (name, body) in &local {
        assert_eq!(
            None,
            wasl_core::names::refusal(name, wasl_core::names::NameRules::drive(true)),
            "{name}"
        );
        assert!(
            AWKWARD.iter().any(|n| body == &format!("content of {n}")),
            "{name}: {body}"
        );
    }
    // The next runs have nothing to do and nothing fails.
    for _ in 0..2 {
        let again = w.sync().await;
        assert_eq!(RunStatus::Success, again.status, "{:?}", again.message);
        assert_eq!(local, w.local_files());
    }
    assert_eq!(0, w.drive.trashed_files().len());
}

#[tokio::test]
async fn awkward_names_edited_here_upload_back_to_the_original_drive_names() {
    let w = windows_world();
    for n in AWKWARD {
        w.put_drive(n, "v1");
    }
    assert_eq!(RunStatus::Success, w.sync().await.status);
    let names: Vec<String> = w.local_files().into_keys().collect();
    w.clock.advance(10_000);
    for n in &names {
        w.write(n, "edited here");
    }
    let o = w.sync().await;
    assert_eq!(RunStatus::Success, o.status, "{:?}", o.message);
    let drive = w.drive_files();
    assert_eq!(AWKWARD.len(), drive.len(), "{drive:?}");
    for n in AWKWARD {
        assert_eq!(Some(&"edited here".to_owned()), drive.get(n), "{n}: {drive:?}");
    }
}

#[tokio::test]
async fn the_mapped_name_is_the_same_on_another_device_with_the_same_rules() {
    let a = windows_world();
    for n in AWKWARD {
        a.put_drive(n, "x");
    }
    let b = a.another_device(None);
    *b.env.windows_names.lock().unwrap() = true;
    assert_eq!(RunStatus::Success, a.sync().await.status);
    assert_eq!(RunStatus::Success, b.sync().await.status);
    assert_eq!(
        a.local_files().into_keys().collect::<Vec<_>>(),
        b.local_files().into_keys().collect::<Vec<_>>()
    );
}

// ---------------------------------------------------------------- wasl#41: gaps left after #18

fn run_events(w: &World, run: &str) -> Vec<wasl_store::RunEvent> {
    w.engine.store().lock().run_events(run).unwrap()
}

/// Two Drive names that this disk maps to one local name are a clash: reported with the others,
/// neither synced, and not planned again and again as "changed since planned".
#[tokio::test]
async fn drive_names_that_map_to_one_local_name_are_reported_as_a_clash() {
    let w = windows_world();
    w.put_drive("aux.txt", "one");
    w.put_drive("aux\u{ff3f}.txt", "two");
    w.put_drive("report.", "three");
    w.put_drive("report\u{ff0e}", "four");
    w.put_drive("fine.txt", "ok");
    let notes = w.engine.preview(&w.pair_id).await.unwrap().notes;
    for (a, b) in [("aux.txt", "aux\u{ff3f}.txt"), ("report.", "report\u{ff0e}")] {
        assert!(
            notes
                .iter()
                .any(|n| n.contains("same name twice") && n.contains(a) && n.contains(b)),
            "{a} and {b} are reported: {notes:?}"
        );
    }
    for _ in 0..2 {
        let o = w.sync().await;
        assert_eq!(RunStatus::Success, o.status, "{:?}", o.message);
        let events = run_events(&w, &o.run_id);
        assert!(
            events
                .iter()
                .all(|e| !matches!(e.action.as_str(), "CHANGED_SINCE_PLANNED" | "ERROR")),
            "{events:?}"
        );
    }
    assert_eq!(map(&[("fine.txt", "ok")]), w.local_files());
    assert_eq!(5, w.drive_files().len());
    assert_eq!(0, w.drive.trashed_files().len());
    // Renaming one on Drive frees the other.
    assert!(w.drive.move_path("Sync/aux\u{ff3f}.txt", "Sync/aux2.txt"));
    let o = w.sync().await;
    assert_eq!(RunStatus::Success, o.status, "{:?}", o.message);
    let local = w.local_files();
    assert_eq!(Some(&"one".to_owned()), local.get("aux\u{ff3f}.txt"), "{local:?}");
    assert_eq!(Some(&"two".to_owned()), local.get("aux2.txt"), "{local:?}");
}

/// A file renamed on Drive to a name this disk maps follows under the mapped name, through the same
/// mapping and apply layer as a download: nothing is fetched again or binned.
#[tokio::test]
async fn a_rename_on_drive_is_followed_under_the_name_this_disk_gives_it() {
    for (windows, to, local_to) in [
        (true, "aux.txt", "aux\u{ff3f}.txt"),
        (false, "q:r.txt", "q\u{ff1a}r.txt"),
    ] {
        let w = if windows { windows_world() } else { World::new() };
        w.put_drive("plain.txt", "body");
        assert_eq!(RunStatus::Success, w.sync().await.status);
        w.clock.advance(10_000);
        assert!(w.drive.move_path("Sync/plain.txt", &format!("Sync/{to}")));
        for _ in 0..2 {
            let o = w.sync().await;
            assert_eq!(RunStatus::Success, o.status, "{to}: {:?}", o.message);
        }
        assert_eq!(map(&[(local_to, "body")]), w.local_files(), "{to}");
        assert!(bin_is_empty(&w), "{to}: the old name was binned, not renamed");
        assert_eq!(0, w.drive.trashed_files().len(), "{to}");
        let row = w
            .engine
            .store()
            .lock()
            .baseline_entry(&w.pair_id, to)
            .unwrap()
            .unwrap_or_else(|| panic!("{to}: no baseline row under the Drive name"));
        assert_eq!(local_to, row.local_rel, "{to}");
        assert!(
            w.engine
                .store()
                .lock()
                .baseline_entry(&w.pair_id, "plain.txt")
                .unwrap()
                .is_none(),
            "{to}"
        );
        // And on from the mapped name: a second rename starts from a row whose local name is not
        // its Drive name, and the file follows it too.
        w.clock.advance(10_000);
        assert!(w.drive.move_path(&format!("Sync/{to}"), "Sync/again.txt"));
        for _ in 0..2 {
            let o = w.sync().await;
            assert_eq!(RunStatus::Success, o.status, "{to}: {:?}", o.message);
        }
        assert_eq!(
            map(&[("again.txt", "body")]),
            w.local_files(),
            "{to}: second rename"
        );
        assert!(bin_is_empty(&w), "{to}: second rename binned nothing");
        assert_eq!(0, w.drive.trashed_files().len(), "{to}: second rename");
    }
}

/// A name the disk refuses after mapping is `NAME_REFUSED` on the item, and the rest syncs.
#[tokio::test]
async fn a_name_the_disk_refuses_is_reported_with_its_code() {
    let w = World::new();
    *w.env.unmapped_windows_names.lock().unwrap() = true;
    w.put_drive("REPORT~1.DOC", "x");
    w.put_drive("fine.txt", "ok");
    let o = w.sync().await;
    let events = run_events(&w, &o.run_id);
    let refused: Vec<_> = events
        .iter()
        .filter(|e| e.action == wasl_engine::NAME_REFUSED)
        .map(|e| e.key.clone())
        .collect();
    assert_eq!(vec![Some("REPORT~1.DOC".to_owned())], refused, "{events:?}");
    assert_eq!(map(&[("fine.txt", "ok")]), w.local_files());
    // The history lists it, worded, with what to do (issue #56).
    let items = w.engine.run_items(&o.run_id, wasl_proto::Lang::En).unwrap();
    assert_eq!(1, items.len(), "{items:?}");
    assert_eq!("NAME_REFUSED", items[0].action);
    assert_eq!("error.name_refused", items[0].words.key);
    assert_eq!(Some("REPORT~1.DOC"), items[0].words.values.file.as_deref());
    assert_eq!(Some(wasl_proto::Fix::OpenToRename), items[0].words.fix);
    assert!(
        items[0]
            .fix_words
            .as_deref()
            .is_some_and(|t| t.contains("Rename")),
        "{items:?}"
    );
}

/// A Google Doc whose name this disk maps onto a synced real file's name: the export goes beside it,
/// and the real file never reads as deleted here.
#[tokio::test]
async fn a_google_doc_mapped_onto_a_synced_files_name_never_deletes_it_on_drive() {
    let w = windows_world();
    let real = "Plan\u{ff1a} A.docx";
    w.put_drive(real, "real");
    w.put_drive("other.txt", "o");
    assert_eq!(RunStatus::Success, w.sync_from_preview().await.status);
    w.drive
        .put_google_doc("Sync/Plan: A.docx", wasl_core::docs::GOOGLE_DOC);
    for run in 1..=3 {
        let r = w.sync().await;
        assert_eq!(RunStatus::Success, r.status, "{run}: {:?}", r.message);
        assert_eq!(Some("real".to_owned()), w.read(real), "{run}");
        assert_eq!(
            Some("real"),
            w.drive_files().get(real).map(String::as_str),
            "{run}"
        );
    }
}

/// The preview's entry about names Drive holds twice, if there is one.
fn twice(p: &wasl_engine::Preview) -> Option<&wasl_proto::Rendered> {
    p.note_words
        .iter()
        .find(|w| w.key.starts_with("note.same_name_on_drive"))
}

/// The details of the run's line about names Drive holds twice.
fn twice_in_log(w: &World, run_id: &str) -> Option<String> {
    let events = w.engine.store().lock().run_events(run_id).unwrap();
    events
        .into_iter()
        .find(|e| {
            e.message
                .contains("another item in the same Drive folder has the same name")
        })
        .map(|e| e.detail.expect("the line names them all"))
}

fn put_twice(w: &World, rel: &str) -> String {
    w.put_drive(rel, "listed");
    w.drive.put_duplicate(&format!("Sync/{rel}"), b"left out")
}

#[tokio::test]
async fn a_name_drive_holds_twice_is_not_reported_where_a_rule_leaves_it_out() {
    let w = World::new();
    w.write(".waslignore", "skipped/\n*.tmp\n");
    put_twice(&w, "skipped/deep/a.txt");
    put_twice(&w, "Docs/b.tmp");
    put_twice(&w, ".git/index");
    let p = w.engine.preview(&w.pair_id).await.unwrap();
    assert_eq!(None, twice(&p), "all of them are left out");
    assert!(
        !p.notes.iter().any(|n| n.contains("the same name")),
        "{:?}",
        p.notes
    );

    put_twice(&w, "Docs/c.txt");
    let p = w.engine.preview(&w.pair_id).await.unwrap();
    let note = twice(&p).expect("one is not left out");
    assert_eq!(Some(1), note.values.count);
    assert_eq!(Some("Docs/c.txt"), note.values.file.as_deref());
    assert_eq!(Some("Docs/c.txt"), note.details.as_deref());
    let r = w.sync().await;
    assert_eq!(Some("Docs/c.txt".to_owned()), twice_in_log(&w, &r.run_id));

    // Three of one name: two are left out, under one name.
    w.drive.put_duplicate("Sync/Docs/c.txt", b"a third");
    let p = w.engine.preview(&w.pair_id).await.unwrap();
    let note = twice(&p).expect("two are not left out");
    assert_eq!(Some(2), note.values.count);
    assert_eq!(Some("Docs/c.txt"), note.values.file.as_deref());
    assert_eq!(Some("Docs/c.txt"), note.details.as_deref());
}

#[tokio::test]
async fn names_drive_holds_twice_are_all_named_with_a_persons_own_files_first() {
    let w = World::with(|p| p.sync_hidden = true, None);
    for rel in [
        ".git/refs/head",
        "code/.idea/z.xml",
        "Zoo.txt",
        "apple.txt",
        "b/Notes.txt",
        "b/c.txt",
        "b/.env",
    ] {
        put_twice(&w, rel);
    }
    let p = w.engine.preview(&w.pair_id).await.unwrap();
    let note = twice(&p).expect("the note");
    assert_eq!(
        "note.same_name_on_drive", note.key,
        "most are a person's own files"
    );
    assert_eq!(Some(7), note.values.count);
    assert_eq!(
        Some("apple.txt, b/.env, b/c.txt, b/Notes.txt, Zoo.txt"),
        note.values.file.as_deref()
    );
    let all = "apple.txt\nb/.env\nb/c.txt\nb/Notes.txt\nZoo.txt\n.git/refs/head\ncode/.idea/z.xml";
    assert_eq!(Some(all), note.details.as_deref());
    let r = w.sync().await;
    assert_eq!(Some(all.to_owned()), twice_in_log(&w, &r.run_id));
}

#[tokio::test]
async fn names_held_twice_mostly_inside_a_dot_folder_say_a_rule_can_leave_it_out() {
    let w = World::with(|p| p.sync_hidden = true, None);
    for rel in [
        "code/.git/HEAD",
        "code/.git/index",
        ".obsidian/app.json",
        "Plan.txt",
    ] {
        put_twice(&w, rel);
    }
    put_twice(&w, "a.txt");
    put_twice(&w, "b.txt");
    let p = w.engine.preview(&w.pair_id).await.unwrap();
    assert_eq!(
        "note.same_name_on_drive",
        twice(&p).unwrap().key,
        "half is not most"
    );
    for rel in ["Sync/a.txt", "Sync/b.txt"] {
        assert!(w.drive.trash_path(rel) && w.drive.trash_path(rel), "both of them");
    }
    let p = w.engine.preview(&w.pair_id).await.unwrap();
    let note = twice(&p).expect("the note");
    assert_eq!("note.same_name_on_drive_dot", note.key);
    assert_eq!(
        Some(".git"),
        note.values.other.as_deref(),
        "the one with the most"
    );
    assert!(note.text.contains("skip rule"), "{}", note.text);
    assert!(note.values.file.as_deref().unwrap().starts_with("Plan.txt, "));
    assert!(p.notes.iter().any(|n| n.contains("skip rule")), "{:?}", p.notes);
}

/// Not being named changes nothing in the plan: neither of the two is deleted or written over, here or
/// on Drive, also where the folder that holds a synced file is the one Drive doesn't list.
#[tokio::test]
async fn a_name_held_twice_that_a_rule_leaves_out_is_never_deleted_or_overwritten() {
    let w = World::new();
    w.write("skipped/a.txt", "synced");
    w.write("skipped/deep/b.txt", "synced too");
    w.write("keep.txt", "k");
    assert_eq!(RunStatus::Success, w.sync().await.status);
    w.write(".waslignore", "skipped/\n");
    let ids: Vec<String> = ["Sync/skipped/a.txt", "Sync/skipped/deep/b.txt"]
        .iter()
        .map(|p| w.drive.id_of(p).unwrap())
        .chain([w.drive.put_duplicate("Sync/skipped/a.txt", b"another")])
        .collect();
    // The synced file is in the folder that isn't listed: that one is back from the bin, beside a newer one.
    let folder = w.drive.id_of("Sync/skipped/deep").unwrap();
    assert!(w.drive.trash_path("Sync/skipped/deep"));
    w.put_drive("skipped/deep/c.txt", "newer");
    assert!(w.drive.restore(&folder, false));
    assert_eq!(RunStatus::Success, w.sync().await.status, "sends the rule file");
    let (here, sent) = (w.local_files(), w.drive.bytes_uploaded());
    for run in 1..=3 {
        let p = w.engine.preview(&w.pair_id).await.unwrap();
        assert_eq!(None, twice(&p), "{run}");
        assert!(p.plan.actions.is_empty(), "{run}: {:?}", p.plan.actions);
        let r = w.sync().await;
        assert_eq!(RunStatus::Success, r.status, "{run}: {:?}", r.message);
        assert_eq!(None, twice_in_log(&w, &r.run_id), "{run}");
        assert_eq!(here, w.local_files(), "{run}");
        assert_eq!(Some("synced".to_owned()), w.read("skipped/a.txt"), "{run}");
        assert_eq!(
            Some("synced too".to_owned()),
            w.read("skipped/deep/b.txt"),
            "{run}"
        );
        assert_eq!(sent, w.drive.bytes_uploaded(), "{run}: nothing written over");
        for id in ids.iter().chain([&folder]) {
            assert!(w.drive.exists(id) && !w.drive.is_trashed(id), "{run}: {id}");
        }
    }
}

/// The two notes beside it name all of theirs in the same way.
#[tokio::test]
async fn files_that_wait_and_files_named_like_a_google_file_are_all_named() {
    let w = World::with(|p| p.sync_hidden = true, None);
    let (moved, titled) = (
        [".app/m.txt", "a.txt", "Z.txt"],
        [".app/P.docx", "b.docx", "Y.docx"],
    );
    for rel in moved {
        w.put_drive(rel, &format!("content of {rel}"));
    }
    assert_eq!(RunStatus::Success, w.sync().await.status);
    // Moved on Drive into `docs`, which clashes with `Docs`.
    w.put_drive("Docs/one.txt", "1");
    w.put_drive("docs/two.txt", "2");
    for rel in moved {
        let name = rel.rsplit('/').next().unwrap();
        assert!(
            w.drive
                .move_path(&format!("Sync/{rel}"), &format!("Sync/docs/{name}"))
        );
    }
    for rel in titled {
        w.write(rel, "mine");
        w.drive
            .put_google_doc(&format!("Sync/{rel}"), wasl_core::docs::GOOGLE_DOC);
    }
    let p = w.engine.preview(&w.pair_id).await.unwrap();
    let details = |key: &str| {
        let note = p.note_words.iter().find(|n| n.key == key);
        note.and_then(|n| n.details.clone())
            .unwrap_or_else(|| panic!("{key}: {:?}", p.note_words))
    };
    assert_eq!("a.txt\nZ.txt\n.app/m.txt", details("note.moved_into_waiting"));
    assert_eq!("b.docx\nY.docx\n.app/P.docx", details("note.same_as_google_file"));
}

/// Another device puts the file at `from` here on Drive as `to`, with the size and the time it has here.
async fn sent_by_another_device(w: &World, from: &str, to: &str) {
    use wasl_engine::Remote as _;
    let (src, m) = (w.path(from), std::fs::metadata(w.path(from)).unwrap());
    let time = filetime::FileTime::from_last_modification_time(&m);
    let (dir, name) = to.rsplit_once('/').unwrap_or(("", to));
    let parent = w.drive.mkdirs(format!("Sync/{dir}").trim_end_matches('/'));
    let spec = wasl_engine::UploadSpec {
        src: &src,
        name,
        parent_id: &parent,
        existing_id: None,
        mtime_ms: time.unix_seconds() * 1000 + i64::from(time.nanoseconds() / 1_000_000),
        size: Some(m.len()),
        session_key: None,
    };
    w.drive.upload(spec, &|_| ()).await.unwrap();
}

/// Drive drops one file and gets another whose name lands on the same local name. The new one comes
/// down over the old one, and the end of the old one never takes it along, here or on Drive.
#[tokio::test]
async fn a_file_that_lands_on_a_dropped_ones_local_name_is_never_deleted_with_it() {
    let rules = wasl_core::names::NameRules::drive(true);
    let here = wasl_core::names::to_local_name_with("aux.txt", rules);
    assert_ne!("aux.txt", here);
    for (old, new) in [("aux.txt", here.as_str()), (here.as_str(), "aux.txt")] {
        for dir in ["", "Dir/"] {
            for same in [true, false] {
                for edited in [true, false] {
                    let at = format!("{dir}{old} to {dir}{new}, same: {same}, edited: {edited}");
                    let w = windows_world();
                    w.put_drive("keep.txt", "k");
                    w.put_drive(&format!("{dir}{old}"), "content");
                    assert_eq!(RunStatus::Success, w.sync().await.status, "{at}");
                    let local = format!("{dir}{here}");
                    if same {
                        sent_by_another_device(&w, &local, &format!("{dir}{new}")).await;
                    } else {
                        w.put_drive(&format!("{dir}{new}"), "another");
                    }
                    if edited {
                        w.clock.advance(10_000);
                        w.write(&local, "edited here");
                    }
                    assert!(w.drive.trash_path(&format!("Sync/{dir}{old}")));
                    let text = if same { "content" } else { "another" };
                    for run in 0..3 {
                        let r = w.sync().await;
                        assert_eq!(RunStatus::Success, r.status, "{at}, {run}: {:?}", r.message);
                        let drive = w.drive_files();
                        assert_eq!(
                            Some(text),
                            drive.get(&format!("{dir}{new}")).map(String::as_str),
                            "{at}"
                        );
                        let now = w.read(&local);
                        if edited {
                            assert_eq!(Some("edited here"), now.as_deref(), "{at}, {run}");
                            assert!(
                                drive.values().any(|c| c == "edited here"),
                                "{at}, {run}: {drive:?}"
                            );
                        } else {
                            assert_eq!(Some(text), now.as_deref(), "{at}, {run}");
                        }
                    }
                }
            }
        }
    }
}

/// Two devices on disks that fold names: a file restored on one under a Google Doc's export name, in
/// another case or Unicode form than the other device's export has, stays on both.
#[tokio::test]
async fn an_export_never_takes_a_file_along_that_only_spells_its_name_another_way() {
    for (doc, real) in [
        ("Meeting", "meeting.docx"),
        ("meeting", "Meeting.docx"),
        ("caf\u{00E9}", "cafe\u{0301}.docx"),
        ("cafe\u{0301}", "caf\u{00E9}.docx"),
    ] {
        for folding in [None, PHONE] {
            let w = World::new();
            *w.env.folding.lock().unwrap() = folding;
            w.put_drive("keep.txt", "k");
            let id = w
                .drive
                .put_google_doc(&format!("Sync/{doc}"), wasl_core::docs::GOOGLE_DOC);
            assert_eq!(RunStatus::Success, w.sync().await.status);
            wasl_engine::Remote::delete_permanently(&*w.drive, &id)
                .await
                .unwrap();
            let export = w.read(&format!("{doc}.docx")).unwrap();
            sent_by_another_device(&w, &format!("{doc}.docx"), real).await;
            for run in 0..3 {
                let r = w.sync().await;
                assert_eq!(RunStatus::Success, r.status, "{doc:?}, {run}: {:?}", r.message);
                assert_eq!(
                    map(&[("keep.txt", "k"), (real, &export)]),
                    w.drive_files(),
                    "{doc:?}, {run}"
                );
                let here: Vec<String> = w.local_files().into_values().collect();
                assert!(here.contains(&export), "{doc:?}, {run}: {here:?}");
                assert_eq!(2, here.len(), "{doc:?}, {run}: {:?}", w.local_files());
            }
        }
    }
}
