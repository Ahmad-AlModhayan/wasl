//! Device sync tables: share IDs, the index, peer progress and the chunk table.

mod common;

use common::root;

use std::collections::HashMap;
use wasl_core::Route;
use wasl_core::nway::{Index, Scanned};
use wasl_store::{ChunkRow, NewOffer, OLD_INDEX_LIMIT, OfferState, Pair, Store};

fn store() -> Store {
    let s = Store::open_in_memory().unwrap();
    s.create_pair(&Pair::new("p", "p", &root("data"))).unwrap();
    s.create_pair(&Pair::new("q", "q", &root("other"))).unwrap();
    s
}

fn file(key: &str, hash: &str, mtime: i64) -> Scanned {
    Scanned {
        key: key.into(),
        is_dir: false,
        size: 3,
        listed: 3,
        mtime,
        hash: Some(hash.into()),
    }
}

#[test]
fn a_file_to_read_again_is_remembered_with_its_time() {
    let mut s = store();
    let mut index = Index::new(1);
    index.apply_scan(
        &[file("new.txt", "aa", 100_000), file("old.txt", "bb", 5)],
        101_000,
    );
    s.save_index("p", &index, None, &[]).unwrap();
    let back = s.load_index("p").unwrap().unwrap();
    assert_eq!(index.entries, back.entries);
    assert!(back.needs_hash("new.txt", 3, 100_000));
    assert!(!back.needs_hash("old.txt", 3, 5));
}

#[test]
fn share_ids_map_both_ways() {
    let s = store();
    assert_eq!(None, s.share_id("p").unwrap());
    s.set_share_id("p", "aa").unwrap();
    s.set_share_id("p", "bb").unwrap();
    assert_eq!(Some("bb".into()), s.share_id("p").unwrap());
    assert_eq!(Some("p".into()), s.pair_for_share("bb").unwrap());
    assert_eq!(None, s.pair_for_share("aa").unwrap());
    assert!(s.set_share_id("q", "bb").is_err(), "a share ID names one pair");
    assert_eq!(vec![("p".to_string(), "bb".to_string())], s.shares().unwrap());
}

#[test]
fn the_index_round_trips_with_tombstones_and_large_ids() {
    let mut s = store();
    assert_eq!(None, s.load_index("p").unwrap());
    let me = u64::MAX - 7; // short IDs use the whole u64
    let mut idx = Index::new(me);
    idx.apply_scan(&[file("a.txt", "h1", 10), file("b.txt", "h2", 20)], 100);
    idx.apply_scan(&[file("a.txt", "h1", 10)], 200); // b.txt deleted
    s.save_index("p", &idx, None, &[]).unwrap();
    let back = s.load_index("p").unwrap().unwrap();
    assert_eq!(back, idx);
    assert!(back.get("b.txt").unwrap().deleted);
    assert_eq!(Some(1), back.get("a.txt").unwrap().vv.get(me).into());

    // Saving only some keys leaves the rest; a pruned tombstone is deleted.
    idx.apply_scan(&[file("a.txt", "h3", 30)], 300);
    idx.prune_tombstones(250);
    s.save_index("p", &idx, Some(&["a.txt".to_string()]), &["b.txt".to_string()])
        .unwrap();
    assert_eq!(s.load_index("p").unwrap().unwrap(), idx);
    assert_eq!(None, s.load_index("q").unwrap(), "pairs are apart");
}

#[test]
fn the_index_says_what_was_at_a_local_path() {
    let mut s = store();
    assert!(
        !s.index_may_hold("p", "a.txt").unwrap(),
        "no sync with devices yet"
    );
    assert!(!s.index_may_hold("p", "a：b.txt").unwrap());
    let mut idx = Index::new(7);
    idx.apply_scan(&[file("a.txt", "a", 1), file("gone.txt", "b", 1)], 10);
    idx.apply_scan(&[file("a.txt", "a", 1)], 20);
    s.save_index("p", &idx, None, &[]).unwrap();
    assert!(s.index_may_hold("p", "a.txt").unwrap());
    assert!(!s.index_may_hold("p", "gone.txt").unwrap(), "deleted by then");
    assert!(!s.index_may_hold("p", "never.txt").unwrap());
    // It may be `a:b.txt` on the other devices, which this path alone can't tell.
    assert!(s.index_may_hold("p", "a：b.txt").unwrap());
}

#[test]
fn peer_progress_is_per_pair_and_peer() {
    let s = store();
    assert_eq!(0, s.peer_since("p", "WASL-X").unwrap());
    s.set_peer_since("p", "WASL-X", 41).unwrap();
    s.set_peer_since("p", "WASL-X", 42).unwrap();
    s.set_peer_since("q", "WASL-X", 7).unwrap();
    assert_eq!(42, s.peer_since("p", "WASL-X").unwrap());
    assert_eq!(0, s.peer_since("p", "WASL-Y").unwrap());
    s.set_peer_since("p", "WASL-Y", 5).unwrap();
    s.forget_progress_of("p", "WASL-X").unwrap();
    let kept = [("p", "WASL-X"), ("q", "WASL-X"), ("p", "WASL-Y")].map(|(p, d)| s.peer_since(p, d).unwrap());
    assert_eq!([0, 7, 5], kept);
}

#[test]
fn chunk_lists_and_locations() {
    let mut s = store();
    let (c1, c2, whole) = ([1u8; 32], [2u8; 32], [9u8; 32]);
    s.put_chunk_list("p", "big.bin", &whole, b"list", &[(c1, 0, 10), (c2, 10, 5)])
        .unwrap();
    assert_eq!(
        Some(b"list".to_vec()),
        s.chunk_list("p", "big.bin", &whole).unwrap()
    );
    assert_eq!(
        None,
        s.chunk_list("p", "big.bin", &[0; 32]).unwrap(),
        "other content"
    );
    assert_eq!(Some(whole), s.chunked_blake3("p", "big.bin").unwrap());
    assert_eq!(
        vec![ChunkRow {
            key: "big.bin".into(),
            offset: 10,
            len: 5
        }],
        s.locate_chunks("p", &c2).unwrap()
    );
    assert!(s.locate_chunks("q", &c2).unwrap().is_empty());

    // Replacing the list replaces the locations.
    s.put_chunk_list("p", "big.bin", &[8; 32], b"list2", &[(c1, 0, 15)])
        .unwrap();
    assert!(s.locate_chunks("p", &c2).unwrap().is_empty());
    // The list stays while the index says the file is here, and goes when it says the file is gone.
    let mut idx = Index::new(1);
    let file = Scanned {
        key: "big.bin".into(),
        is_dir: false,
        size: 15,
        listed: 15,
        mtime: 1,
        hash: Some("08".repeat(32)),
    };
    let keys = ["big.bin".to_string()];
    idx.apply_scan(&[file], 1);
    s.save_index("p", &idx, Some(&keys), &[]).unwrap();
    assert_eq!(1, s.locate_chunks("p", &c1).unwrap().len());
    idx.apply_scan(&[], 2);
    s.save_index("p", &idx, Some(&keys), &[]).unwrap();
    assert!(s.locate_chunks("p", &c1).unwrap().is_empty());
    assert_eq!(None, s.chunked_blake3("p", "big.bin").unwrap());
}

/// A stop ends the yes for a deletion the devices have made and Drive has not: what was marked is no longer
/// agreed to, and waits. One that Drive is done with stays as it is.
#[test]
fn a_stop_ends_the_mark_of_a_deletion_that_drive_has_not_made() {
    let mut s = store();
    let mut idx = Index::new(1);
    idx.apply_scan(&[file("left.txt", "h", 1), file("done.txt", "i", 1)], 1);
    idx.apply_scan(&[], 2);
    let both = ["left.txt".to_owned(), "done.txt".to_owned()];
    idx.mark_asked(&both);
    let row = wasl_core::BaselineEntry {
        key: "left.txt".into(),
        local_rel: "left.txt".into(),
        is_dir: false,
        local_size: 1,
        local_mtime: 1,
        local_hash: None,
        remote_id: Some("id".into()),
        remote_md5: None,
        remote_size: Some(1),
        remote_mtime: Some(1),
        remote_version: Some(1),
        export_mime: None,
    };
    s.put_baseline("p", &row).unwrap();
    // Drive had it before: syncing it again would end the mark by itself.
    s.save_index("p", &idx, None, &[]).unwrap();
    assert_eq!(2, s.asked_deletions("p", 0, 99).unwrap().len());
    assert!(!s.take_answers_back("p").unwrap());
    let done = std::collections::HashSet::from(["done.txt".to_owned()]);
    assert_eq!(done, s.asked_deletions("p", 0, 99).unwrap());
    assert!(s.waiting("p").unwrap().contains("left.txt"));
}

#[test]
fn deleting_a_pair_clears_its_device_state() {
    let mut s = store();
    s.set_share_id("p", "aa").unwrap();
    let mut idx = Index::new(1);
    idx.apply_scan(&[file("a.txt", "h", 1)], 1);
    s.save_index("p", &idx, None, &[]).unwrap();
    s.set_peer_since("p", "WASL-X", 3).unwrap();
    s.put_chunk_list("p", "a.txt", &[1; 32], b"l", &[([1; 32], 0, 3)])
        .unwrap();
    s.note_news_from("p", "WASL-X").unwrap();
    s.agreed_with_drive("p", &["a.txt".into()]).unwrap();
    s.delete_pair("p").unwrap();
    for table in [
        "device_holds",
        "device_held",
        "pair_shares",
        "device_index",
        "device_index_meta",
        "peer_progress",
        "device_news",
        "chunk_lists",
        "chunks",
    ] {
        let n: i64 = s
            .connection()
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap();
        assert_eq!(0, n, "{table}");
    }
}

#[test]
fn news_stays_until_each_device_was_told_of_the_last_of_it() {
    let mut s = store();
    s.set_share_id("p", "aa").unwrap();
    let mut idx = Index::new(1);
    idx.apply_scan(&[file("a.txt", "h", 1)], 1);
    let none = std::collections::HashSet::new();
    let notes = |news| wasl_store::ScanNotes {
        chosen: &none,
        rules: ("rules", "none"),
        read_again: false,
        news,
        answered: false,
        renewed: &[],
        unseen: &[],
        here: Default::default(),
    };
    s.save_scan("p", &idx, &[], &[], notes(false)).unwrap();
    assert!(s.device_news(None).unwrap().is_empty(), "nothing changed");
    s.save_scan("p", &idx, &["a.txt".into()], &[], notes(true))
        .unwrap();
    // Only for the devices the folder is shared with.
    s.note_device("X", true).unwrap();
    s.note_device("Y", true).unwrap();
    s.note_device("Z", false).unwrap();
    let members = ["X", "Y", "Z"].map(String::from);
    s.spread_device_news(None, &members).unwrap();
    let row = |d: &str, n| ("p".to_owned(), d.to_owned(), n);
    assert_eq!(vec![row("X", 1), row("Y", 1)], s.device_news(Some("p")).unwrap());
    assert!(s.device_news(Some("q")).unwrap().is_empty());

    // Something more comes up while X is being told.
    s.save_pull("p", &idx, (&[], &[]), "Y", Some(4), true, Default::default())
        .unwrap();
    assert_eq!(4, s.peer_since("p", "Y").unwrap());
    s.spread_device_news(None, &members).unwrap();
    s.device_told("p", "X", 1).unwrap();
    assert_eq!(vec![row("X", 2), row("Y", 2)], s.device_news(None).unwrap());
    s.device_told("p", "X", 2).unwrap();
    assert_eq!(vec![row("Y", 2)], s.device_news(None).unwrap());

    // What X says of its own folder is kept apart from what it is told.
    s.note_news_from("p", "X").unwrap();
    s.note_news_from("p", "X").unwrap();
    s.device_told("p", "X", 9).unwrap();
    s.news_read("p", "X", 1).unwrap();
    assert_eq!(vec![("p".to_owned(), 2)], s.news_from("X").unwrap());
    s.news_read("p", "X", 2).unwrap();
    assert!(s.news_from("X").unwrap().is_empty());
    s.remove_share_id("p").unwrap();
    assert!(s.device_news(None).unwrap().is_empty(), "no longer shared");
}

#[test]
fn a_new_index_starts_above_every_number_used_before() {
    let s = store();
    let now = 1_800_000_000_000;
    let first = s.next_index_start(now).unwrap();
    assert!(first > OLD_INDEX_LIMIT, "above the indexes of earlier releases");
    // A scan of a million files within the second, and the pair is accepted again.
    let again = s.next_index_start(now + 1_000).unwrap();
    assert!(again > first + 1_000_000, "{first} {again}");
    // The clock is set back, or stands at zero.
    let back = s.next_index_start(now - 86_400_000).unwrap();
    assert!(back > again + 1_000_000, "{again} {back}");
    assert!(s.next_index_start(-5).unwrap() > back);
    // The database is lost, and with it the last start: the clock has moved on.
    assert!(store().next_index_start(now + 60_000).unwrap() > first + 1_000_000);
    // With no clock at all it is still above an earlier release's counts.
    assert!(store().next_index_start(0).unwrap() >= OLD_INDEX_LIMIT);
}

#[test]
fn changes_since_pages_by_sequence() {
    let mut s = store();
    let mut idx = Index::new(1);
    let files: Vec<Scanned> = (0..5)
        .map(|n| file(&format!("f{n}"), &format!("h{n}"), n))
        .collect();
    idx.apply_scan(&files, 10);
    s.save_index("p", &idx, None, &[]).unwrap();
    let (page, more) = s.index_changes_since("p", 0, 3).unwrap();
    assert_eq!(3, page.len());
    assert!(more);
    let last = page.last().unwrap().2;
    let (rest, more) = s.index_changes_since("p", last, 3).unwrap();
    assert_eq!(2, rest.len());
    assert!(!more);
    let mut seqs: Vec<u64> = page.iter().chain(&rest).map(|(_, _, q)| *q).collect();
    let sorted = {
        let mut v = seqs.clone();
        v.sort();
        v
    };
    assert_eq!(seqs, sorted);
    seqs.dedup();
    assert_eq!(5, seqs.len());
    for (k, v, _) in page.iter().chain(&rest) {
        assert_eq!(idx.get(k).unwrap(), v);
    }
    s.put_chunk_list("p", "f1", &[5; 32], b"L", &[]).unwrap();
    assert_eq!(
        Some(("f1".to_string(), b"L".to_vec())),
        s.chunk_list_by_content("p", &[5; 32]).unwrap()
    );
    assert_eq!(None, s.chunk_list_by_content("q", &[5; 32]).unwrap());
}

// ------------------------------------------------------------- introductions (2026-10)

#[test]
fn a_share_is_for_all_known_devices_until_given_a_list() {
    let mut s = store();
    assert_eq!(None, s.share_all_devices("p").unwrap());
    assert!(
        s.set_share_scope("p", false, &[]).is_err(),
        "only a shared pair has a scope"
    );
    s.set_share_id("p", "aa").unwrap();
    assert_eq!(
        Some(true),
        s.share_all_devices("p").unwrap(),
        "the default, as before v10"
    );
    s.set_share_scope("p", false, &["WASL-B".into(), "WASL-C".into(), "WASL-B".into()])
        .unwrap();
    assert_eq!(Some(false), s.share_all_devices("p").unwrap());
    assert_eq!(vec!["WASL-B", "WASL-C"], s.share_devices("p").unwrap());
    assert!(s.shared_with("p", "WASL-C").unwrap());
    assert!(!s.shared_with("q", "WASL-C").unwrap());
    assert_eq!(
        vec![("p".to_string(), "aa".to_string())],
        s.shares_offered_to("WASL-B").unwrap()
    );
    // Sharing the same pair again keeps its scope; a new list replaces the old one.
    s.set_share_id("p", "aa").unwrap();
    assert_eq!(Some(false), s.share_all_devices("p").unwrap());
    s.set_share_scope("p", true, &["WASL-C".into()]).unwrap();
    assert!(s.shares_offered_to("WASL-B").unwrap().is_empty());
    // Unsharing drops the list with the share.
    s.remove_share_id("p").unwrap();
    assert!(s.share_devices("p").unwrap().is_empty());
    assert!(s.shares_offered_to("WASL-C").unwrap().is_empty());
}

#[test]
fn device_notes_are_made_once_and_changed_on_purpose() {
    let s = store();
    assert!(!s.has_device_notes().unwrap());
    assert_eq!(None, s.device_known("WASL-A").unwrap());
    assert!(s.note_device("WASL-A", false).unwrap());
    assert!(
        !s.note_device("WASL-A", true).unwrap(),
        "a note is never overwritten by noting"
    );
    assert_eq!(Some(false), s.device_known("WASL-A").unwrap());
    s.set_device_known("WASL-A", true).unwrap();
    assert_eq!(Some(true), s.device_known("WASL-A").unwrap());
    assert!(s.has_device_notes().unwrap());
    assert_eq!(vec![("WASL-A".to_string(), true)], s.device_notes().unwrap());
}

#[test]
fn when_a_device_was_last_seen_is_kept_and_never_moves_back() {
    let s = store();
    assert!(s.devices_seen().unwrap().is_empty());
    s.note_device_seen("WASL-A", 2_000).unwrap();
    s.note_device_seen("WASL-B", 500).unwrap();
    s.note_device_seen("WASL-A", 1_000).unwrap();
    assert_eq!(
        vec![("WASL-A".to_string(), 2_000), ("WASL-B".to_string(), 500)],
        s.devices_seen().unwrap(),
        "an older time never replaces a newer one"
    );
    s.note_device_seen("WASL-A", 3_000).unwrap();
    assert_eq!(3_000, s.devices_seen().unwrap()[0].1);
}

fn offer(share: &str, name: &str) -> NewOffer {
    NewOffer {
        share: share.into(),
        name: name.into(),
        files: 3,
        bytes: 300,
        with_drive: false,
    }
}

/// [`offer`] from a device that also syncs the folder with Drive.
fn drive_offer(share: &str, name: &str) -> NewOffer {
    NewOffer {
        with_drive: true,
        ..offer(share, name)
    }
}

fn shares(s: &Store) -> Vec<(String, String)> {
    s.received_offers()
        .unwrap()
        .into_iter()
        .map(|o| (o.share, o.from_device))
        .collect()
}

#[test]
fn received_offers_follow_what_the_sender_offers_now() {
    let mut s = store();
    assert!(
        s.put_received_offers("WASL-A", &[offer("s1", "Projects"), offer("s2", "Photos")], 1)
            .unwrap()
    );
    assert!(
        !s.put_received_offers("WASL-A", &[offer("s1", "Projects"), offer("s2", "Photos")], 9)
            .unwrap(),
        "nothing new"
    );
    let got = s.received_offers().unwrap();
    assert_eq!(2, got.len());
    assert_eq!(
        ("WASL-A", 1, OfferState::New),
        (got[0].from_device.as_str(), got[0].first_seen, got[0].state),
        "first seen by this device's clock, kept"
    );

    // A renamed folder updates; a declined offer stays declined.
    assert!(s.set_offer_state("s1", "WASL-A", OfferState::Declined).unwrap());
    assert!(
        s.put_received_offers("WASL-A", &[offer("s1", "Work"), offer("s2", "Photos")], 5)
            .unwrap()
    );
    let s1 = s.received_offer("s1", "WASL-A").unwrap().unwrap();
    assert_eq!(
        ("Work", OfferState::Declined, 1),
        (s1.name.as_str(), s1.state, s1.first_seen)
    );

    // Withdrawn offers go, unless accepted.
    s.set_offer_state("s2", "WASL-A", OfferState::Accepted).unwrap();
    assert!(s.put_received_offers("WASL-A", &[], 6).unwrap());
    assert_eq!(vec![("s2".to_string(), "WASL-A".to_string())], shares(&s));
    assert!(!s.set_offer_state("gone", "WASL-A", OfferState::Declined).unwrap());
}

#[test]
fn an_offer_keeps_what_the_sender_says_about_drive() {
    let mut s = store();
    let with_drive = |s: &Store, share: &str, from: &str| {
        let offer = s.received_offer(share, from).unwrap();
        let listed = s.received_offers().unwrap().into_iter();
        let listed = listed.filter(|o| o.share == share && o.from_device == from);
        assert_eq!(
            offer.clone().into_iter().collect::<Vec<_>>(),
            listed.collect::<Vec<_>>()
        );
        offer.map(|o| o.with_drive)
    };
    let kept = |s: &Store| -> i64 {
        let sql = "SELECT COUNT(*) FROM settings WHERE key GLOB 'offer_with_drive:*'";
        s.connection().query_row(sql, [], |r| r.get(0)).unwrap()
    };
    let said = [drive_offer("s1", "Projects"), offer("s2", "Photos")];
    assert!(s.put_received_offers("WASL-A", &said, 1).unwrap());
    assert!(!s.put_received_offers("WASL-A", &said, 2).unwrap(), "nothing new");
    // Each sender speaks for itself.
    s.put_received_offers("WASL-B", &[offer("s1", "Projects")], 2)
        .unwrap();
    assert_eq!(Some(true), with_drive(&s, "s1", "WASL-A"));
    assert_eq!(Some(false), with_drive(&s, "s2", "WASL-A"));
    assert_eq!(Some(false), with_drive(&s, "s1", "WASL-B"));

    // Whatever the answer to it.
    for state in [OfferState::Declined, OfferState::New, OfferState::Accepted] {
        s.set_offer_state("s1", "WASL-A", state).unwrap();
        assert_eq!(Some(true), with_drive(&s, "s1", "WASL-A"), "{state:?}");
    }

    // The latest word counts, and it alone is news. With no name to show, nothing is taken over.
    let now = [offer("s1", "Projects"), drive_offer("s2", "Photos")];
    s.put_received_offers("WASL-A", &[offer("s1", ""), offer("s2", "")], 3)
        .unwrap();
    assert_eq!(Some(true), with_drive(&s, "s1", "WASL-A"));
    assert!(s.put_received_offers("WASL-A", &now, 4).unwrap());
    assert_eq!(Some(false), with_drive(&s, "s1", "WASL-A"));
    assert_eq!(Some(true), with_drive(&s, "s2", "WASL-A"));

    // Accepted and not offered any more: the row stays, what it said doesn't. An answer that may
    // leave folders out says nothing about the ones it leaves out.
    s.put_received_offers("WASL-A", &said, 5).unwrap();
    s.put_some_received_offers("WASL-A", &[], 6).unwrap();
    assert_eq!(Some(true), with_drive(&s, "s1", "WASL-A"));
    assert!(s.put_received_offers("WASL-A", &[], 7).unwrap());
    assert_eq!(Some(false), with_drive(&s, "s1", "WASL-A"));
    assert_eq!(0, kept(&s));

    // Nothing is kept about an offer that is gone.
    let many = [drive_offer("s3", "x"), drive_offer("s4", "x")];
    s.put_received_offers("WASL-B", &many, 8).unwrap();
    assert_eq!(2, kept(&s));
    s.trim_received_offers(1, 9).unwrap();
    assert_eq!(1, kept(&s), "cut for room");
    s.put_received_offers("WASL-C", &many, 9).unwrap();
    s.forget_device("WASL-B").unwrap();
    assert_eq!(2, kept(&s), "WASL-C's");
    s.forget_all_devices().unwrap();
    assert_eq!(0, kept(&s));
}

#[test]
fn a_share_for_all_devices_is_offered_to_the_ones_known_here() {
    let mut s = store();
    s.set_share_id("p", "aa").unwrap();
    s.set_share_id("q", "bb").unwrap();
    s.set_share_scope("q", false, &["WASL-A".into()]).unwrap();
    s.set_device_known("WASL-KEPT", true).unwrap();
    s.set_device_known("WASL-NEW", false).unwrap();
    let offered = |s: &Store, device: &str| -> Vec<String> {
        let rows = s.shares_offered_to(device).unwrap();
        rows.into_iter().map(|(pair, _)| pair).collect()
    };
    assert_eq!(vec!["p"], offered(&s, "WASL-KEPT"), "not one for chosen devices");
    assert!(offered(&s, "WASL-NEW").is_empty(), "not kept yet");
    assert!(offered(&s, "WASL-NOBODY").is_empty());
    // Named on it as well: offered once.
    s.set_share_scope("p", true, &["WASL-KEPT".into(), "WASL-NEW".into()])
        .unwrap();
    assert_eq!(vec!["p"], offered(&s, "WASL-KEPT"));
    assert_eq!(vec!["p"], offered(&s, "WASL-NEW"), "named, so also while new");
    // The ones that name the device come first: an answer is cut to a number of folders.
    s.set_share_scope("p", true, &[]).unwrap();
    s.set_share_scope("q", false, &["WASL-KEPT".into()]).unwrap();
    assert_eq!(vec!["q", "p"], offered(&s, "WASL-KEPT"));
    s.forget_device("WASL-KEPT").unwrap();
    assert!(offered(&s, "WASL-KEPT").is_empty(), "removed from the group");
}

#[test]
fn removing_a_folder_answers_the_offers_of_it() {
    for unshare in [true, false] {
        let mut s = store();
        s.set_share_id("p", "s1").unwrap();
        s.put_received_offers("WASL-A", &[offer("s1", "Projects"), offer("s2", "Photos")], 1)
            .unwrap();
        s.put_received_offers("WASL-B", &[offer("s1", "Projects")], 1)
            .unwrap();
        s.set_offer_state("s1", "WASL-B", OfferState::Accepted).unwrap();
        if unshare {
            s.remove_share_id("p").unwrap();
        } else {
            s.delete_pair("p").unwrap();
        }
        let state = |share, from| s.received_offer(share, from).unwrap().unwrap().state;
        assert_eq!(OfferState::Declined, state("s1", "WASL-A"));
        assert_eq!(OfferState::Declined, state("s1", "WASL-B"));
        assert_eq!(OfferState::New, state("s2", "WASL-A"), "another folder");
    }
}

#[test]
fn a_folder_declined_once_is_not_asked_about_by_the_next_device() {
    let mut s = store();
    let projects = [offer("s1", "Projects")];
    s.set_device_known("WASL-A", true).unwrap();
    s.put_received_offers("WASL-A", &projects, 1).unwrap();
    s.put_received_offers("WASL-B", &projects, 1).unwrap();
    s.set_offer_state("s1", "WASL-A", OfferState::Declined).unwrap();
    s.put_received_offers("WASL-C", &[offer("s1", "Projects"), offer("s2", "Photos")], 2)
        .unwrap();
    let state = |s: &Store, share, from| s.received_offer(share, from).unwrap().unwrap().state;
    assert_eq!(OfferState::Declined, state(&s, "s1", "WASL-C"));
    assert_eq!(OfferState::New, state(&s, "s2", "WASL-C"));
    assert_eq!(
        OfferState::New,
        state(&s, "s1", "WASL-B"),
        "on screen already: it stays"
    );
}

#[test]
fn a_declined_offer_outlasts_an_answer_that_may_leave_folders_out() {
    let mut s = store();
    s.put_received_offers("WASL-A", &[offer("s1", "Projects"), offer("s2", "Photos")], 1)
        .unwrap();
    s.set_offer_state("s1", "WASL-A", OfferState::Declined).unwrap();
    s.put_some_received_offers("WASL-A", &[], 2).unwrap();
    assert_eq!(vec![("s1".to_string(), "WASL-A".to_string())], shares(&s));
    s.put_received_offers("WASL-A", &[], 3).unwrap();
    assert!(shares(&s).is_empty(), "withdrawn");
}

#[test]
fn a_device_offering_anothers_share_never_takes_its_place() {
    // Security review 2026-10: a rogue member offers the share ID B offers, first, under another
    // name. Both offers are kept, each with its own sender; B's stays B's.
    let mut s = store();
    s.put_received_offers("WASL-ROGUE", &[offer("s1", "Bait")], 1)
        .unwrap();
    s.put_received_offers("WASL-B", &[offer("s1", "Projects")], 2)
        .unwrap();
    assert_eq!(
        vec![
            ("s1".to_string(), "WASL-ROGUE".to_string()),
            ("s1".to_string(), "WASL-B".to_string())
        ],
        shares(&s)
    );
    assert_eq!(
        "Projects",
        s.received_offer("s1", "WASL-B").unwrap().unwrap().name
    );
    // Declining one sender's offer leaves the other's as it was.
    s.set_offer_state("s1", "WASL-ROGUE", OfferState::Declined)
        .unwrap();
    assert_eq!(
        OfferState::New,
        s.received_offer("s1", "WASL-B").unwrap().unwrap().state
    );
    // The rogue withdrawing its offer drops only its own.
    s.put_received_offers("WASL-ROGUE", &[], 3).unwrap();
    assert_eq!(vec![("s1".to_string(), "WASL-B".to_string())], shares(&s));
}

#[test]
fn received_offers_are_bounded_per_device_then_in_all() {
    let mut s = store();
    let many: Vec<_> = (0..6).map(|i| offer(&format!("a{i}"), "x")).collect();
    // Offered one at a time, so each has its own first sighting.
    for i in 0..many.len() {
        s.put_received_offers("WASL-A", &many[..=i], i as i64).unwrap();
    }
    s.set_offer_state("a5", "WASL-A", OfferState::Declined).unwrap();
    s.set_offer_state("a0", "WASL-A", OfferState::Accepted).unwrap();
    s.put_received_offers("WASL-B", &[offer("b0", "y"), offer("b1", "y")], 10)
        .unwrap();
    s.trim_received_offers(4, 5).unwrap();
    // Answered ones are not counted: a0 and a5 stay.
    // 1. A has 4 waiting, a1 to a4: none goes.
    // 2. Then 6 in all over 5: the latest from A, which has the most waiting, never from B.
    let left = shares(&s);
    assert_eq!(7, left.len());
    assert!(left.contains(&("b0".into(), "WASL-B".into())));
    assert!(left.contains(&("b1".into(), "WASL-B".into())));
    assert!(left.contains(&("a0".into(), "WASL-A".into())), "accepted stays");
    assert!(left.contains(&("a5".into(), "WASL-A".into())), "declined stays");
    assert!(!left.iter().any(|(s, _)| s == "a4"));
    s.trim_received_offers(1, 5).unwrap();
    let waiting = s.received_offers().unwrap().into_iter();
    let waiting: Vec<_> = waiting
        .filter(|o| o.state == OfferState::New)
        .map(|o| o.share)
        .collect();
    assert_eq!(vec!["a1", "b0"], waiting, "the first of each");
}

#[test]
fn one_device_flooding_offers_does_not_push_out_the_others() {
    let mut s = store();
    s.put_received_offers("WASL-B", &[offer("b0", "Projects")], 1)
        .unwrap();
    let flood: Vec<_> = (0..64).map(|i| offer(&format!("f{i}"), "junk")).collect();
    for n in 0..4 {
        s.put_received_offers(&format!("WASL-F{n}"), &flood, 100 + n)
            .unwrap();
    }
    s.trim_received_offers(64, 64).unwrap();
    let left = shares(&s);
    assert_eq!(64, left.len());
    assert!(
        left.contains(&("b0".into(), "WASL-B".into())),
        "the device with the fewest offers keeps them"
    );
}

#[test]
fn index_totals_count_live_files() {
    let mut s = store();
    assert_eq!(None, s.index_totals("p").unwrap());
    let mut idx = Index::new(1);
    idx.apply_scan(&[file("a.txt", "h1", 10), file("b.txt", "h2", 20)], 100);
    idx.apply_scan(&[file("a.txt", "h1", 10)], 200);
    s.save_index("p", &idx, None, &[]).unwrap();
    assert_eq!(Some((1, 3)), s.index_totals("p").unwrap());
    idx.apply_scan(&[], 300);
    s.save_index("p", &idx, None, &[]).unwrap();
    assert_eq!(Some((0, 0)), s.index_totals("p").unwrap(), "emptied, not new");
}

#[test]
fn one_rule_says_who_a_pair_syncs_with() {
    let mut s = store();
    assert!(!s.share_allows("p", "WASL-A").unwrap(), "not shared");
    s.set_share_id("p", "aa").unwrap();
    assert!(!s.share_allows("p", "WASL-A").unwrap(), "no note: not known");
    s.note_device("WASL-A", false).unwrap();
    assert!(!s.share_allows("p", "WASL-A").unwrap(), "new here");
    s.set_device_known("WASL-A", true).unwrap();
    assert!(s.share_allows("p", "WASL-A").unwrap(), "all devices, known");
    s.set_share_scope("p", false, &["WASL-B".into()]).unwrap();
    assert!(!s.share_allows("p", "WASL-A").unwrap(), "chosen devices only");
    assert!(
        s.share_allows("p", "WASL-B").unwrap(),
        "listed, even with no note"
    );
}

#[test]
fn a_received_share_is_shared_with_its_sender_only() {
    let mut s = store();
    s.set_device_known("WASL-K", true).unwrap();
    s.accept_received_share("q", "bb", "WASL-A", None).unwrap();
    assert_eq!(Some("bb".into()), s.share_id("q").unwrap());
    assert_eq!(Some(false), s.share_all_devices("q").unwrap());
    assert_eq!(vec!["WASL-A"], s.share_devices("q").unwrap());
    assert!(
        !s.share_allows("q", "WASL-K").unwrap(),
        "a known device is not served it"
    );
    s.set_share_id("p", "cc").unwrap();
    assert!(
        s.accept_received_share("p", "bb", "WASL-A", None).is_err(),
        "one share, one pair"
    );
}

/// Review of #28: accepting an offer into a pair that is already shared re-keyed it, cutting off
/// the devices syncing its old share; and the route changed in a second step after the share was
/// set, so a failure in between left a half-accepted offer.
#[test]
fn accepting_never_re_keys_a_shared_pair_and_sets_share_route_and_offer_together() {
    let mut s = store();
    s.put_received_offers(
        "WASL-A",
        &[NewOffer {
            share: "bb".into(),
            name: "Projects".into(),
            files: 1,
            bytes: 1,
            with_drive: false,
        }],
        1,
    )
    .unwrap();
    s.set_share_id("p", "cc").unwrap();
    assert!(s.accept_received_share("p", "bb", "WASL-A", None).is_err());
    assert_eq!(Some("cc".into()), s.share_id("p").unwrap(), "the old share stays");
    assert_eq!(
        OfferState::New,
        s.received_offers().unwrap()[0].state,
        "not accepted either"
    );

    s.accept_received_share("q", "bb", "WASL-A", Some(wasl_core::Route::DriveAndDevices))
        .unwrap();
    assert_eq!(
        wasl_core::Route::DriveAndDevices,
        s.get_pair("q").unwrap().unwrap().route
    );
    assert_eq!(OfferState::Accepted, s.received_offers().unwrap()[0].state);
}

#[test]
fn moving_a_pair_drops_its_device_state_vault_records_and_share() {
    let mut s = store();
    for id in ["p", "q"] {
        let mut idx = Index::new(7);
        idx.apply_scan(&[file("a.txt", "h1", 10)], 100);
        s.save_index(id, &idx, None, &[]).unwrap();
        s.set_peer_since(id, "peer", 5).unwrap();
        s.put_chunk_list(id, "big.bin", &[9; 32], b"list", &[([1; 32], 0, 10)])
            .unwrap();
        s.note_vault_version(id, "f1", 3).unwrap();
        s.set_vault_orphans(id, &HashMap::from([("c1".to_string(), 1)]))
            .unwrap();
    }
    s.set_share_id("p", "aa").unwrap();
    s.set_share_scope("p", false, &["WASL-PEER".to_string()]).unwrap();
    let seq = s.load_index("p").unwrap().unwrap().seq;

    let mut renamed = s.get_pair("q").unwrap().unwrap();
    renamed.name = "Renamed".into();
    assert!(!s.update_pair(&renamed).unwrap(), "a new name keeps the state");
    assert_eq!(1, s.load_index("q").unwrap().unwrap().entries.len());

    // Another folder and a Drive folder too: the pair keeps syncing with Drive, not with devices.
    let mut moved = s.get_pair("p").unwrap().unwrap();
    moved.local_root = root("elsewhere");
    moved.drive_folder_id = Some("folder".into());
    moved.route = Route::DriveAndDevices;
    assert!(s.update_pair(&moved).unwrap());
    let got = s.get_pair("p").unwrap().unwrap();
    assert_eq!(
        Route::Drive,
        got.route,
        "the share went, so devices no longer sync it"
    );
    assert!(got.status.hold_for_preview);
    assert_eq!(None, s.load_index("p").unwrap());
    assert!(
        s.next_index_start(0).unwrap() > seq,
        "other devices keep reading this device's index"
    );
    assert_eq!(0, s.peer_since("p", "peer").unwrap());
    assert_eq!(None, s.chunk_list("p", "big.bin", &[9; 32]).unwrap());
    assert!(s.locate_chunks("p", &[1; 32]).unwrap().is_empty());
    assert_eq!(None, s.vault_version("p", "f1").unwrap());
    assert!(s.vault_orphans("p").unwrap().is_empty());
    assert_eq!(None, s.share_id("p").unwrap());
    assert_eq!(
        None,
        s.pair_for_share("aa").unwrap(),
        "peers on the old folder are refused"
    );
    assert!(s.share_devices("p").unwrap().is_empty());

    // A pair synced with devices only stays one: with no Drive folder it can't take the Drive route.
    let mut solo = Pair::new("r", "Solo", &root("r"));
    solo.route = Route::Devices;
    s.create_pair(&solo).unwrap();
    s.set_share_id("r", "bb").unwrap();
    solo.local_root = root("solo");
    assert!(s.update_pair(&solo).unwrap());
    assert_eq!(Route::Devices, s.get_pair("r").unwrap().unwrap().route);
    assert_eq!(None, s.share_id("r").unwrap());

    // The other pair keeps all of its own.
    assert_eq!(1, s.load_index("q").unwrap().unwrap().entries.len());
    assert_eq!(5, s.peer_since("q", "peer").unwrap());
    assert!(s.chunk_list("q", "big.bin", &[9; 32]).unwrap().is_some());
    assert_eq!(1, s.locate_chunks("q", &[1; 32]).unwrap().len());
    assert_eq!(Some(3), s.vault_version("q", "f1").unwrap());
    assert_eq!(1, s.vault_orphans("q").unwrap().len());
}

/// An offer joined to a pair that was shared before starts over with its devices: what this device
/// had read of them under the old share says nothing about the new one, and resuming there would
/// skip files without a word. A plan stopped before the offer isn't what the preview will show.
#[test]
fn accepting_onto_a_pair_that_was_shared_before_starts_over() {
    let mut s = store();
    s.set_share_id("p", "old").unwrap();
    s.set_peer_since("p", "WASL-A", 1200).unwrap();
    s.remove_share_id("p").unwrap();
    s.put_blocked_plan("p", "Too many deletions", "{}", 1).unwrap();
    let mut st = s.get_pair("p").unwrap().unwrap().status;
    st.pending_approval = true;
    st.approve_once = true;
    s.set_pair_status("p", &st).unwrap();

    s.accept_received_share("p", "new", "WASL-A", None).unwrap();
    assert_eq!(0, s.peer_since("p", "WASL-A").unwrap());
    assert_eq!(None, s.blocked_plan("p").unwrap());
    let st = s.get_pair("p").unwrap().unwrap().status;
    assert!(
        st.hold_for_preview && !st.pending_approval && !st.approve_once,
        "{st:?}"
    );
}

#[test]
fn a_former_device_is_kept_through_a_reset_until_it_is_forgotten_by_name() {
    let mut s = store();
    s.keep_former_device("a", "Laptop").unwrap();
    s.keep_former_device("b", "Phone").unwrap();
    s.forget_device("a").unwrap();
    assert_eq!(None, s.former_device("a").unwrap());
    assert_eq!(Some("Phone".into()), s.former_device("b").unwrap());
    s.keep_former_device("c", "Tablet").unwrap();
    s.forget_all_devices().unwrap();
    s.forget_former_devices(Some("c")).unwrap();
    assert_eq!(None, s.former_device("c").unwrap());
    assert_eq!(Some("Phone".into()), s.former_device("b").unwrap());
    s.forget_former_devices(None).unwrap();
    assert_eq!(None, s.former_device("b").unwrap());
}

#[test]
fn a_devices_kind_is_kept_with_its_note_and_goes_with_it() {
    let mut s = store();
    assert!(
        !s.set_device_kind("WASL-A", "phone").unwrap(),
        "no note: not a member"
    );
    s.set_device_known("WASL-A", true).unwrap();
    assert!(s.device_kinds().unwrap().is_empty(), "it hasn't said");
    assert!(s.set_device_kind("WASL-A", "phone").unwrap());
    assert!(!s.set_device_kind("WASL-A", "phone").unwrap(), "nothing new");
    s.set_device_known("WASL-A", false).unwrap();
    assert_eq!(
        vec![("WASL-A".to_owned(), "phone".to_owned())],
        s.device_kinds().unwrap()
    );
    s.forget_device("WASL-A").unwrap();
    assert!(s.device_kinds().unwrap().is_empty());
}

fn state(s: &Store, share: &str, from: &str) -> OfferState {
    s.received_offer(share, from).unwrap().unwrap().state
}

#[test]
fn a_no_to_a_device_still_new_here_hides_no_other_offer() {
    let mut s = store();
    s.note_device("WASL-NEW", false).unwrap();
    s.set_device_known("WASL-B", true).unwrap();
    let family = [offer("s1", "Family")];
    s.put_received_offers("WASL-NEW", &family, 1).unwrap();
    s.set_offer_state("s1", "WASL-NEW", OfferState::Declined).unwrap();
    s.put_received_offers("WASL-B", &family, 2).unwrap();
    assert_eq!(OfferState::New, state(&s, "s1", "WASL-B"));
}

#[test]
fn a_no_to_a_folder_under_another_name_hides_no_other_offer() {
    let mut s = store();
    s.set_device_known("WASL-A", true).unwrap();
    s.put_received_offers("WASL-A", &[offer("s1", "junk")], 1)
        .unwrap();
    s.set_offer_state("s1", "WASL-A", OfferState::Declined).unwrap();
    s.put_received_offers("WASL-B", &[offer("s1", "Family")], 2)
        .unwrap();
    assert_eq!(OfferState::New, state(&s, "s1", "WASL-B"), "never heard of it");
}

#[test]
fn a_no_ends_with_the_device_it_was_said_to() {
    let mut s = store();
    for d in ["WASL-A", "WASL-B", "WASL-C"] {
        s.set_device_known(d, true).unwrap();
    }
    let family = [offer("s1", "Family")];
    s.put_received_offers("WASL-A", &family, 1).unwrap();
    s.put_received_offers("WASL-B", &family, 1).unwrap();
    s.set_offer_state("s1", "WASL-A", OfferState::Declined).unwrap();
    s.set_offer_state("s1", "WASL-B", OfferState::Declined).unwrap();
    s.put_received_offers("WASL-C", &family, 2).unwrap();
    assert_eq!(OfferState::Declined, state(&s, "s1", "WASL-C"));
    s.forget_device("WASL-A").unwrap();
    assert_eq!(
        OfferState::Declined,
        state(&s, "s1", "WASL-C"),
        "the no to the other one stands"
    );
    s.forget_device("WASL-B").unwrap();
    assert_eq!(
        OfferState::New,
        state(&s, "s1", "WASL-C"),
        "nobody left who was told no"
    );
}

#[test]
fn a_no_said_to_the_device_itself_outlasts_the_others() {
    let mut s = store();
    for d in ["WASL-A", "WASL-B", "WASL-C"] {
        s.set_device_known(d, true).unwrap();
    }
    let family = [offer("s1", "Family")];
    s.put_received_offers("WASL-A", &family, 1).unwrap();
    s.set_offer_state("s1", "WASL-A", OfferState::Declined).unwrap();
    s.put_received_offers("WASL-B", &family, 2).unwrap();
    s.put_received_offers("WASL-C", &family, 2).unwrap();
    // Said to B itself, on the list of declined offers.
    s.set_offer_state("s1", "WASL-B", OfferState::Declined).unwrap();
    // A withdraws its offer: a no is not taken back by that.
    s.put_received_offers("WASL-A", &[], 3).unwrap();
    assert_eq!(OfferState::Declined, state(&s, "s1", "WASL-C"));
    s.forget_device("WASL-A").unwrap();
    assert_eq!(OfferState::Declined, state(&s, "s1", "WASL-B"));
    assert_eq!(
        OfferState::Declined,
        state(&s, "s1", "WASL-C"),
        "B's stands for it"
    );
}

#[test]
fn declined_offers_are_never_asked_again_however_many_there_are() {
    let mut s = store();
    let folders =
        |d: usize| -> Vec<NewOffer> { (0..64).map(|i| offer(&format!("d{d}f{i:02}"), "x")).collect() };
    let devices = ["WASL-A", "WASL-B", "WASL-C", "WASL-D", "WASL-E"];
    let mut answered = 0;
    for now in 0..6 {
        for (d, from) in devices.iter().enumerate() {
            s.put_received_offers(from, &folders(d), now).unwrap();
            s.trim_received_offers(64, 256).unwrap();
        }
        let new: Vec<_> = s.received_offers().unwrap();
        let new: Vec<_> = new.iter().filter(|o| o.state == OfferState::New).collect();
        assert!(new.len() <= 256, "{}", new.len());
        for o in new {
            s.set_offer_state(&o.share, &o.from_device, OfferState::Declined)
                .unwrap();
            answered += 1;
        }
    }
    assert_eq!(5 * 64, answered, "each folder asked about once");
}

#[test]
fn offers_of_folders_synced_here_take_no_space() {
    let mut s = store();
    s.set_share_id("p", "s1").unwrap();
    s.set_share_id("q", "s2").unwrap();
    s.put_received_offers(
        "WASL-A",
        &[
            offer("s1", "x"),
            offer("s2", "x"),
            offer("s3", "x"),
            offer("s4", "x"),
        ],
        1,
    )
    .unwrap();
    s.set_offer_state("s2", "WASL-A", OfferState::Accepted).unwrap();
    s.trim_received_offers(2, 2).unwrap();
    assert_eq!(4, shares(&s).len());
    s.trim_received_offers(1, 2).unwrap();
    assert!(
        !shares(&s).contains(&("s4".into(), "WASL-A".into())),
        "the last one waits"
    );
    assert_eq!(3, shares(&s).len());
}

#[test]
fn an_offer_without_a_name_to_show_changes_nothing_here() {
    let mut s = store();
    s.put_received_offers("WASL-A", &[offer("s1", "Projects")], 1)
        .unwrap();
    s.set_offer_state("s1", "WASL-A", OfferState::Declined).unwrap();
    let changed = s
        .put_received_offers("WASL-A", &[offer("s1", ""), offer("s2", "")], 2)
        .unwrap();
    assert!(!changed);
    assert_eq!(vec![("s1".to_string(), "WASL-A".to_string())], shares(&s));
    assert_eq!(
        "Projects",
        s.received_offer("s1", "WASL-A").unwrap().unwrap().name
    );
    assert_eq!(OfferState::Declined, state(&s, "s1", "WASL-A"));
}

#[test]
fn a_no_is_to_the_name_the_person_saw() {
    let mut s = store();
    for d in ["WASL-A", "WASL-B", "WASL-C"] {
        s.set_device_known(d, true).unwrap();
    }
    let called = |name| [offer("s1", name)];
    s.put_received_offers("WASL-A", &called("Old stuff"), 1).unwrap();
    s.set_offer_state("s1", "WASL-A", OfferState::Declined).unwrap();
    s.put_received_offers("WASL-B", &called("Old stuff"), 2).unwrap();
    // A calls it something else now. The no to A stands, for the name it was said to.
    s.put_received_offers("WASL-A", &called("Family"), 3).unwrap();
    assert_eq!(OfferState::Declined, state(&s, "s1", "WASL-A"));
    s.put_received_offers("WASL-C", &called("Family"), 4).unwrap();
    assert_eq!(OfferState::New, state(&s, "s1", "WASL-C"), "never heard of it");
    // B was told nothing itself: under a new name it asks.
    assert_eq!(OfferState::Declined, state(&s, "s1", "WASL-B"));
    s.put_received_offers("WASL-B", &called("Photos"), 5).unwrap();
    assert_eq!(OfferState::New, state(&s, "s1", "WASL-B"));
    s.put_received_offers("WASL-B", &called("Old stuff"), 6).unwrap();
    assert_eq!(OfferState::New, state(&s, "s1", "WASL-B"), "on screen: it stays");
    // Said again to A, under its new name.
    s.set_offer_state("s1", "WASL-A", OfferState::Declined).unwrap();
    s.put_received_offers("WASL-C", &[], 7).unwrap();
    s.put_received_offers("WASL-C", &called("Family"), 8).unwrap();
    assert_eq!(OfferState::Declined, state(&s, "s1", "WASL-C"));
}

#[test]
fn an_accepted_offer_outlasts_the_device_that_was_told_no() {
    let mut s = store();
    for d in ["WASL-A", "WASL-B"] {
        s.set_device_known(d, true).unwrap();
    }
    let family = [offer("s1", "Family")];
    s.put_received_offers("WASL-A", &family, 1).unwrap();
    s.set_offer_state("s1", "WASL-A", OfferState::Declined).unwrap();
    s.put_received_offers("WASL-B", &family, 2).unwrap();
    assert_eq!(OfferState::Declined, state(&s, "s1", "WASL-B"));
    // Taken from B after all, from the declined ones.
    s.accept_received_share("p", "s1", "WASL-B", None).unwrap();
    s.forget_device("WASL-A").unwrap();
    assert_eq!(OfferState::Accepted, state(&s, "s1", "WASL-B"));
}

#[test]
fn a_pair_is_shared_with_its_devices_in_one_step() {
    let mut s = store();
    s.set_device_known("WASL-A", true).unwrap();
    s.set_device_known("WASL-B", true).unwrap();
    let route = |s: &Store| s.get_pair("p").unwrap().unwrap().route;
    assert_eq!(Route::Drive, route(&s));
    s.share_pair_with("p", "aa", false, &["WASL-A".into()]).unwrap();
    assert_eq!(Some("aa".into()), s.share_id("p").unwrap());
    assert!(s.share_allows("p", "WASL-A").unwrap());
    assert!(!s.share_allows("p", "WASL-B").unwrap());
    assert_eq!(Route::Devices, route(&s), "it has no Drive folder");
    // Again: the devices are replaced.
    s.share_pair_with("p", "aa", true, &[]).unwrap();
    assert!(s.share_devices("p").unwrap().is_empty());
    assert!(s.share_allows("p", "WASL-B").unwrap());
    // A Drive folder keeps syncing with Drive.
    let mut q = s.get_pair("q").unwrap().unwrap();
    q.drive_folder_id = Some("folder".into());
    s.update_pair(&q).unwrap();
    s.share_pair_with("q", "cc", false, &[]).unwrap();
    assert_eq!(Route::DriveAndDevices, s.get_pair("q").unwrap().unwrap().route);
    // Nothing is left behind when it can't be saved: a share is one pair's, and the pair is there.
    assert!(s.share_pair_with("q", "aa", true, &["WASL-A".into()]).is_err());
    assert_eq!(Some(false), s.share_all_devices("q").unwrap());
    assert!(s.share_devices("q").unwrap().is_empty());
    assert!(
        s.share_pair_with("nobody", "dd", true, &["WASL-A".into()])
            .is_err()
    );
    assert_eq!(2, s.shares().unwrap().len());
}

/// 48 devices offer the same 64 folders, all declined: taking in one more answer stays quick, as
/// the store is locked meanwhile.
#[test]
fn an_answer_is_quick_with_many_devices() {
    let mut s = store();
    let all: Vec<_> = (0..64)
        .map(|i| offer(&format!("{i:032x}"), &format!("Folder {i}")))
        .collect();
    let name = |d: usize| format!("WASL-{d:052}");
    for d in 0..48 {
        s.set_device_known(&name(d), true).unwrap();
    }
    s.put_received_offers(&name(0), &all, 1).unwrap();
    for o in &all {
        s.set_offer_state(&o.share, &name(0), OfferState::Declined)
            .unwrap();
    }
    for d in 1..48 {
        s.put_received_offers(&name(d), &all, 2).unwrap();
    }
    // The quickest of a few, so a busy computer doesn't fail it.
    let took = (3..8).map(|now| {
        let t = std::time::Instant::now();
        s.put_received_offers(&name(1), &all, now).unwrap();
        t.elapsed()
    });
    let took = took.min().unwrap();
    assert!(took < std::time::Duration::from_millis(200), "{took:?}");
}
