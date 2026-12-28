//! What a removed folder left in the recycle bin stays there for its time (issue #205).

mod common;

use common::World;
use wasl_core::RunStatus;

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

    // The file that was in its place waits in the bin, and Undo swaps them again.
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
    let ours = place(&w.pair_id, &format!("{}_0_d.txt", now - 31 * DAY));
    let only_old = place("gone-too", &format!("{}_0_e.txt", now - 31 * DAY));

    w.engine.purge_expired_bin().await.unwrap();
    assert!(!old.exists() && !imported.exists() && !only_old.parent().unwrap().exists());
    assert!(
        recent.exists() && unknown.exists(),
        "too young, or not named by the bin"
    );
    assert!(
        ours.exists(),
        "the bin of a folder that is synced is its list's to clear"
    );
}
