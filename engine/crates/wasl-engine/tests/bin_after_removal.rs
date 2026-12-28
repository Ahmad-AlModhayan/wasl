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
