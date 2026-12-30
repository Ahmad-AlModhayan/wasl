//! What a removed folder left in the recycle bin stays there for its time (issue #205).

mod common;

use common::World;
use wasl_core::RunStatus;
use wasl_store::{BinSide, NewBinEntry, Pair};

const DAY: i64 = 24 * 3600 * 1000;

/// A world whose bin holds "v0" of `docs/a.txt`, with the folder removed from Wasl.
async fn removed() -> World {
    let w = World::new();
    w.write("docs/a.txt", "v0");
    w.sync().await;
    w.put_drive("docs/a.txt", "v1");
    assert_eq!(RunStatus::Success, w.sync().await.status);
    w.engine.store().lock().delete_pair(&w.pair_id).unwrap();
    w
}

fn in_bin(w: &World) -> Vec<String> {
    let bin = w.engine.store().lock().bin_entries(None).unwrap();
    bin.into_iter().map(|b| b.entry.id).collect()
}

fn files(w: &World) -> usize {
    std::fs::read_dir(&w.env.bin).unwrap().count()
}

#[tokio::test]
async fn it_is_listed_under_the_folders_name_and_goes_back_where_it_was() {
    let w = removed().await;
    let bin = w.engine.store().lock().bin_entries(None).unwrap();
    assert_eq!(1, bin.len());
    assert_eq!("docs/a.txt", bin[0].entry.key);
    assert!(bin[0].entry.pair_name.is_some());

    let r = w.engine.restore_bin_entries(&in_bin(&w)).await.unwrap();
    assert!(r.failed.is_empty(), "{:?}", r.failed);
    assert_eq!(Some("v0".to_owned()), w.read("docs/a.txt"));

    // The file that was in its place waits in the bin. Undo takes the restored one back there too.
    assert_eq!(1, in_bin(&w).len());
    w.engine.undo_bin_restore(&r.restored).await.unwrap();
    assert_eq!(None, w.read("docs/a.txt"));
    assert_eq!(2, in_bin(&w).len());
    assert_eq!(2, files(&w));
}

#[tokio::test]
async fn undo_works_after_the_last_one_was_restored() {
    let w = removed().await;
    std::fs::remove_file(w.env.root.join("docs/a.txt")).unwrap();
    let r = w.engine.restore_bin_entries(&in_bin(&w)).await.unwrap();
    assert!(in_bin(&w).is_empty());
    w.engine.undo_bin_restore(&r.restored).await.unwrap();
    assert_eq!(1, in_bin(&w).len());
    assert_eq!(None, w.read("docs/a.txt"));
}

#[tokio::test]
async fn it_is_deleted_for_good_with_its_file() {
    let w = removed().await;
    assert_eq!(1, files(&w));
    assert_eq!(1, w.engine.delete_bin_forever(&in_bin(&w)).await.unwrap());
    assert_eq!(0, files(&w));
}

#[tokio::test]
async fn its_time_ends_as_for_any_other() {
    let w = removed().await;
    w.clock.advance(29 * DAY);
    assert_eq!(0, w.engine.purge_expired_bin().await.unwrap());
    assert_eq!(1, files(&w));
    w.clock.advance(2 * DAY);
    assert_eq!(1, w.engine.purge_expired_bin().await.unwrap());
    assert_eq!(0, files(&w));
    let kept = w.engine.store().lock().bin_pair(&w.pair_id).unwrap();
    assert!(kept.is_none(), "nothing is left of the folder");
}

#[tokio::test]
async fn it_goes_back_also_when_its_folder_was_deleted_since() {
    let w = removed().await;
    std::fs::remove_dir_all(&w.env.root).unwrap();
    let r = w.engine.restore_bin_entries(&in_bin(&w)).await.unwrap();
    assert!(r.failed.is_empty(), "{:?}", r.failed);
    assert_eq!(Some("v0".to_owned()), w.read("docs/a.txt"));
}

/// The folder was added again, then went missing: one old file in it would read as "all others deleted".
#[tokio::test]
async fn it_makes_no_folder_that_a_synced_pair_misses() {
    let w = removed().await;
    let root = w.env.root.to_str().unwrap();
    let inside = w.env.root.join("docs");
    for synced in [root, inside.to_str().unwrap()] {
        let store = w.engine.store();
        store
            .lock()
            .create_pair(&Pair::new("again", "Again", synced))
            .unwrap();
        let _ = std::fs::remove_dir_all(synced);
        let r = w.engine.restore_bin_entries(&in_bin(&w)).await.unwrap();
        assert_eq!((0, 1), (r.restored.len(), r.failed.len()), "{synced}");
        assert!(!std::path::Path::new(synced).exists(), "{synced}");
        assert_eq!((1, 1), (in_bin(&w).len(), files(&w)), "it waits in the bin");
        store.lock().delete_pair("again").unwrap();
        std::fs::create_dir_all(&w.env.root).unwrap();
    }
    // Nothing misses it now.
    let r = w.engine.restore_bin_entries(&in_bin(&w)).await.unwrap();
    assert_eq!(1, r.restored.len());
}

/// #207: a folder that is missing somewhere else, or one that Android's picker chose from another app, kept
/// every file of every removed folder in the bin.
#[tokio::test]
async fn it_goes_back_while_a_folder_that_has_nothing_to_do_with_it_is_missing() {
    let elsewhere = tempfile::tempdir().unwrap();
    let missing = elsewhere.path().join("Music");
    // Next to it, with a name that starts the same.
    let beside = |w: &World| {
        let mut name = w.env.root.file_name().unwrap().to_owned();
        name.push("-2");
        w.env.root.with_file_name(name)
    };
    for n in 0..4 {
        let w = removed().await;
        let other = match n {
            0 => missing.to_str().unwrap().to_owned(),
            1 => beside(&w).to_str().unwrap().to_owned(),
            2 => "content://com.example.provider/tree/42".to_owned(),
            _ => "content://com.android.externalstorage.documents/tree/primary%3AMusic".to_owned(),
        };
        let store = w.engine.store();
        store
            .lock()
            .create_pair(&Pair::new("other", "Other", &other))
            .unwrap();
        std::fs::remove_dir_all(&w.env.root).unwrap();
        let r = w.engine.restore_bin_entries(&in_bin(&w)).await.unwrap();
        assert!(r.failed.is_empty(), "{other}: {:?}", r.failed);
        assert_eq!(Some("v0".to_owned()), w.read("docs/a.txt"), "{other}");
    }
}

/// The words name the folder that is missing, not the removed one.
#[tokio::test]
async fn a_refusal_names_the_folder_that_is_missing() {
    let w = removed().await;
    let inside = w.env.root.join("docs");
    let elsewhere = w.env.root.with_file_name("Music");
    {
        let store = w.engine.store().lock();
        for (id, name, folder) in [("m", "Music", &elsewhere), ("p", "Papers", &inside)] {
            let pair = Pair::new(id, name, folder.to_str().unwrap());
            store.create_pair(&pair).unwrap();
        }
    }
    std::fs::remove_dir_all(&inside).unwrap();
    let r = w.engine.restore_bin_entries(&in_bin(&w)).await.unwrap();
    let values = wasl_proto::words::Values::default().folder("Papers");
    let says = wasl_proto::words::english("error.folder_missing", &values);
    assert_eq!(says, r.failed[0].message);
}

/// A drive that is out leaves its mount point behind as an empty folder: what is put there is hidden once the
/// drive is back. A synced folder that is missing from the same place says that it is out.
#[tokio::test]
async fn it_makes_no_folder_where_a_drive_that_is_out_would_be() {
    for (synced, other_things, goes_back) in [
        ("usb/Photos", false, false),
        ("usb/Photos/2024", false, false),
        ("usb/Photos", true, true),
        ("elsewhere/Photos", false, true),
    ] {
        let disk = tempfile::tempdir().unwrap();
        let (usb, music) = (disk.path().join("usb"), disk.path().join("usb/Music"));
        std::fs::create_dir_all(&usb).unwrap();
        let w = World::with(|p| p.local_root = music.to_str().unwrap().to_owned(), None);
        w.write("a.txt", "v0");
        w.sync().await;
        w.put_drive("a.txt", "v1");
        assert_eq!(RunStatus::Success, w.sync().await.status);
        {
            let s = w.engine.store().lock();
            s.delete_pair(&w.pair_id).unwrap();
            let synced = disk.path().join(synced);
            s.create_pair(&Pair::new("photos", "Photos", synced.to_str().unwrap()))
                .unwrap();
        }
        if other_things {
            std::fs::write(usb.join("note.txt"), "x").unwrap();
        }
        let r = w.engine.restore_bin_entries(&in_bin(&w)).await.unwrap();
        assert_eq!(goes_back, r.failed.is_empty(), "{synced}: {:?}", r.failed);
        assert_eq!(goes_back, music.exists(), "{synced}");
        if !goes_back {
            let values = wasl_proto::words::Values::default().folder("Photos");
            let says = wasl_proto::words::english("error.folder_missing", &values);
            assert_eq!(says, r.failed[0].message);
            assert_eq!(1, in_bin(&w).len(), "it waits in the bin");
        }
    }
}

/// A synced folder that is reached through a link is the same folder under another name, also when it is
/// spelled in other letters.
#[tokio::test]
async fn it_makes_no_folder_that_a_synced_pair_misses_under_another_name() {
    for spelled in [false, true] {
        let w = removed().await;
        let elsewhere = tempfile::tempdir().unwrap();
        let link = elsewhere.path().join("link");
        let synced = if spelled {
            let name = w.env.root.file_name().unwrap().to_str().unwrap().to_uppercase();
            w.env.root.with_file_name(name)
        } else if link_dir(&w.env.root, &link) {
            link
        } else {
            continue;
        };
        let store = w.engine.store();
        let pair = Pair::new("again", "Again", synced.to_str().unwrap());
        store.lock().create_pair(&pair).unwrap();
        std::fs::remove_dir_all(&w.env.root).unwrap();
        let r = w.engine.restore_bin_entries(&in_bin(&w)).await.unwrap();
        assert_eq!((0, 1), (r.restored.len(), r.failed.len()), "{synced:?}");
        assert!(!w.env.root.exists(), "{synced:?}");
    }
}

/// A link to a folder. False where this system doesn't let one be made.
fn link_dir(to: &std::path::Path, link: &std::path::Path) -> bool {
    #[cfg(unix)]
    return std::os::unix::fs::symlink(to, link).is_ok();
    // A junction needs no rights of its own.
    #[cfg(windows)]
    return std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .args([link, to])
        .output()
        .is_ok_and(|o| o.status.success());
}

/// One file that can't be deleted now keeps no other in the bin, and stays listed.
#[tokio::test]
async fn one_that_cannot_go_holds_up_no_other() {
    for purge in [false, true] {
        let w = World::new();
        for name in ["a.txt", "b.txt"] {
            w.write(name, "v0");
        }
        w.sync().await;
        for name in ["a.txt", "b.txt"] {
            w.put_drive(name, "v1");
        }
        assert_eq!(RunStatus::Success, w.sync().await.status);
        w.engine.store().lock().delete_pair(&w.pair_id).unwrap();
        let bin = w.engine.store().lock().bin_entries(None).unwrap();
        // A folder in the place of the first one's file: it can't be deleted as a file.
        let stuck = w.env.bin.join(&bin[0].entry.location);
        std::fs::remove_file(&stuck).unwrap();
        std::fs::create_dir(&stuck).unwrap();
        if purge {
            w.clock.advance(31 * DAY);
            assert_eq!(1, w.engine.purge_expired_bin().await.unwrap());
        } else {
            assert!(w.engine.empty_bin().await.is_err(), "it says that not all went");
        }
        assert_eq!(vec![bin[0].entry.id.clone()], in_bin(&w));
        assert_eq!(1, files(&w));
    }
}

/// Before #205 the list went with the folder and its files stayed, named by nothing.
#[tokio::test]
async fn files_an_earlier_version_left_behind_go_when_their_time_is_over() {
    let w = World::new();
    let now = wasl_engine::Clock::now_ms(w.clock.as_ref());
    let bins = w.env.bins.clone();
    let place = |pair: &str, name: &str| {
        let dir = bins.join(pair);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(name), "x").unwrap();
        dir.join(name)
    };
    let old = place("gone", &format!("{}_0_a.txt", now - 31 * DAY));
    let imported = place("gone", &format!("{}_import_b.txt", now - 31 * DAY));
    let recent = place("gone", &format!("{}_1_c.txt", now - 29 * DAY));
    let unknown = place("gone", "note.txt");
    let year = place("gone", "2024_report.txt");
    let ours = place(&w.pair_id, &format!("{}_0_d.txt", now - 31 * DAY));
    let only_old = place("gone-too", &format!("{}_0_e.txt", now - 31 * DAY));

    // A removed pair's own file, listed and kept longer: the list decides, not the name.
    let listed = place("listed", &format!("{}_0_f.txt", now - 31 * DAY));
    {
        let s = w.engine.store().lock();
        s.create_pair(&Pair::new(
            "listed",
            "Listed",
            w.env.root.join("l").to_str().unwrap(),
        ))
        .unwrap();
        s.add_to_bin(&NewBinEntry {
            id: "f".into(),
            pair_id: "listed".into(),
            side: BinSide::Local,
            key: "f.txt".into(),
            reason: "DELETED".into(),
            location: listed.file_name().unwrap().to_str().unwrap().into(),
            deleted_at: now,
            expires_at: now + 30 * DAY,
            size: 1,
            account_id: None,
            remote_file_id: None,
            display_name: None,
            pair_name: None,
        })
        .unwrap();
        s.delete_pair("listed").unwrap();
    }

    w.engine.purge_expired_bin().await.unwrap();
    assert!(listed.exists());
    assert!(!old.exists() && !imported.exists() && !only_old.parent().unwrap().exists());
    assert!(
        recent.exists() && unknown.exists() && year.exists(),
        "too young, or not named by the bin"
    );
    assert!(
        ours.exists(),
        "the bin of a folder that is synced is its list's to clear"
    );
}

/// An undo that can't put anything back says so (#207): the clean-up forgets a removed folder once
/// nothing of it is in the bin.
#[tokio::test]
async fn an_undo_after_the_clean_up_says_it_could_not() {
    let w = removed().await;
    std::fs::remove_file(w.env.root.join("docs/a.txt")).unwrap();
    let r = w.engine.restore_bin_entries(&in_bin(&w)).await.unwrap();
    w.engine.purge_expired_bin().await.unwrap();
    assert!(w.engine.undo_bin_restore(&r.restored).await.is_err());
    assert_eq!(
        Some("v0".to_owned()),
        w.read("docs/a.txt"),
        "it stays where it is"
    );
}
