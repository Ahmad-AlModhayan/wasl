//! Pairs, history, bin, conflicts, settings, the persistent Drive cache and upload sessions, and the
//! v1 → v2 upgrade.

mod common;

use common::root;

use wasl_core::conditions::Conditions;
use wasl_core::{BaselineEntry, ConflictPolicy, DocsFormat, ErrorKind, Reach, Route, RunStatus, SyncMode};
use wasl_drive::{AccountState, DriveNode, NodeStore, SessionStore};
use wasl_store::{
    BinSide, ConflictRecord, EventLevel, NewBinEntry, Pair, PairStatus, RunEvent, RunStats, SharedStore,
    StorageMode, Store,
};

fn store_with(ids: &[&str]) -> Store {
    let s = Store::open_in_memory().unwrap();
    for id in ids {
        s.create_pair(&Pair::new(id, id, &root("data"))).unwrap();
    }
    s
}

fn entry(key: &str) -> BaselineEntry {
    BaselineEntry {
        key: key.into(),
        local_rel: key.into(),
        is_dir: false,
        local_size: 1,
        local_mtime: 1,
        local_hash: Some("h".into()),
        remote_id: Some(format!("id-{key}")),
        remote_md5: Some("h".into()),
        remote_size: Some(1),
        remote_mtime: Some(1),
        remote_version: Some(1),
        export_mime: None,
    }
}

// ---------------------------------------------------------------- pairs

fn full_pair() -> Pair {
    Pair {
        id: "p1".into(),
        name: "Projects".into(),
        account_id: Some("me@example.com".into()),
        local_root: "content://com.android.externalstorage.documents/tree/primary%3AProjects".into(),
        storage_mode: StorageMode::Saf,
        drive_folder_id: Some("F1".into()),
        remote_path: "My Drive/Projects".into(),
        drive_id: Some("D1".into()),
        route: Route::DriveAndDevices,
        reach: Reach::LanAndInternet,
        find_by: "192.168.1.5:4242".to_owned().into(),
        method: SyncMode::UploadMirror,
        conflict_policy: ConflictPolicy::NewerWins,
        enabled: false,
        paused: true,
        pause_reason: Some("Drive is full".into()),
        conditions: Conditions {
            wifi_only: false,
            allow_metered: true,
            allow_roaming: true,
            require_charging: true,
            min_battery_percent: 30,
            ssid_allow: vec!["Home".into(), "مكتب".into()],
            ssid_deny: vec!["Cafe".into()],
            require_vpn: true,
        },
        include_patterns: vec!["*.jpg".into(), "*.png".into()],
        exclude_patterns: vec!["~*".into()],
        excluded_subfolders: vec!["Raw".into()],
        sync_hidden: true,
        size_limit: 2_000_000_000,
        propagate_deletions: false,
        mass_delete_guard: false,
        docs_export: false,
        docs_format: DocsFormat::Pdf,
        preserve_mtime: false,
        vault_id: Some("v1".into()),
        ordered_rules: Some(vec!["!/Keep".into(), "(?i)*.tmp".into()]),
        honor_gitignore: true,
        presets: vec!["node".into(), "rust".into()],
        interval_minutes: 30,
        instant_sync: false,
        created_at: 100,
        updated_at: 200,
        status: PairStatus {
            last_run_at: Some(300),
            last_success_at: Some(250),
            last_status: Some(RunStatus::Partial),
            last_error: Some("2 item(s) failed".into()),
            last_error_kind: Some(ErrorKind::Network),
            consecutive_failures: 3,
            pending_approval: true,
            approve_once: true,
            hold_for_preview: true,
            drive_waits: false,
        },
    }
}

#[test]
fn every_pair_field_round_trips() {
    let s = Store::open_in_memory().unwrap();
    let p = full_pair();
    s.create_pair(&p).unwrap();
    assert_eq!(Some(p.clone()), s.get_pair("p1").unwrap());
    let defaults = Pair::new("p2", "Defaults", "/x");
    s.create_pair(&defaults).unwrap();
    assert_eq!(Some(defaults), s.get_pair("p2").unwrap());
    assert_eq!(2, s.list_pairs().unwrap().len());
}

#[test]
fn update_saves_options_but_not_status() {
    let s = Store::open_in_memory().unwrap();
    let p = full_pair();
    s.create_pair(&p).unwrap();
    let mut edited = p.clone();
    edited.name = "Renamed".into();
    edited.method = SyncMode::TwoWay;
    edited.status = PairStatus::default(); // the UI's copy may be stale
    s.update_pair(&edited).unwrap();
    let got = s.get_pair("p1").unwrap().unwrap();
    assert_eq!("Renamed", got.name);
    assert_eq!(SyncMode::TwoWay, got.method);
    assert_eq!(p.status, got.status, "status is the engine's to write");
}

#[tokio::test]
async fn repointing_a_pair_drops_its_sync_state_and_holds_it_for_preview() {
    let shared = SharedStore::new(store_with(&["p", "q"]));
    let ss: &dyn SessionStore = &shared;
    ss.put("p|a.txt|h", "https://upload/1").await.unwrap();
    ss.put("q|a.txt|h", "https://upload/2").await.unwrap();
    {
        let mut s = shared.lock();
        s.put_baseline("p", &entry("a.txt")).unwrap();
        s.put_baseline("q", &entry("a.txt")).unwrap();
        s.start_run("r1", "p", "manual", 10).unwrap();
        let stats = RunStats {
            skipped: 2,
            ..Default::default()
        };
        s.finish_run("r1", RunStatus::Success, &stats, None, 15).unwrap();
        s.put_blocked_plan("p", "mass delete", "{}", 20).unwrap();
        assert_eq!(Some(1), s.folder_bytes("p").unwrap());
        assert_eq!(Some(2), s.last_skipped("p").unwrap());

        let mut moved = s.get_pair("p").unwrap().unwrap();
        moved.local_root = root("elsewhere");
        assert!(s.update_pair(&moved).unwrap(), "another folder moves the pair");
        let got = s.get_pair("p").unwrap().unwrap();
        assert_eq!(root("elsewhere"), got.local_root);
        assert!(
            got.status.hold_for_preview,
            "the first run after the change is a preview"
        );
        assert!(!got.status.pending_approval && !got.status.approve_once);
        assert!(s.load_baseline("p").unwrap().is_empty());
        assert_eq!(None, s.folder_bytes("p").unwrap());
        assert_eq!(None, s.blocked_plan("p").unwrap());
        assert_eq!(1, s.runs(Some("p"), 10).unwrap().len(), "history is kept");
        assert_eq!(1, s.load_baseline("q").unwrap().len(), "other pairs keep theirs");
    }
    assert_eq!(None, ss.get("p|a.txt|h").await.unwrap());
    assert!(ss.get("q|a.txt|h").await.unwrap().is_some());
}

#[test]
fn status_and_pause_are_written_separately() {
    let s = store_with(&["p"]);
    let st = PairStatus {
        last_status: Some(RunStatus::Blocked),
        pending_approval: true,
        ..Default::default()
    };
    s.set_pair_status("p", &st).unwrap();
    s.set_paused("p", true, Some("Storage full")).unwrap();
    let got = s.get_pair("p").unwrap().unwrap();
    assert_eq!(st, got.status);
    assert!(got.paused);
    assert_eq!(Some("Storage full".into()), got.pause_reason);
    s.set_paused("p", false, Some("ignored")).unwrap();
    assert_eq!(None, s.get_pair("p").unwrap().unwrap().pause_reason);
}

#[test]
fn blocked_plans_round_trip() {
    let s = store_with(&["p"]);
    assert_eq!(None, s.blocked_plan("p").unwrap());
    s.put_blocked_plan("p", "would delete 30 files", "{\"deleteRemote\":30}", 9)
        .unwrap();
    assert_eq!(
        Some(("would delete 30 files".into(), "{\"deleteRemote\":30}".into(), 9)),
        s.blocked_plan("p").unwrap()
    );
    s.delete_blocked_plan("p").unwrap();
    assert_eq!(None, s.blocked_plan("p").unwrap());
}

// ---------------------------------------------------------------- baseline subtree

#[test]
fn subtree_removal_matches_the_folder_exactly() {
    let mut s = store_with(&["p"]);
    for k in ["a", "a/x", "a/b/y", "ab", "a_c", "a%d/z", "b/a/x"] {
        s.put_baseline("p", &entry(k)).unwrap();
    }
    s.remove_baseline_subtree("p", "a").unwrap();
    let left: Vec<String> = s.load_baseline("p").unwrap().into_keys().collect();
    assert_eq!(
        vec!["a%d/z", "a_c", "ab", "b/a/x"],
        left,
        "LIKE wildcards must not widen the match"
    );
    assert_eq!(None, s.baseline_entry("p", "a/x").unwrap());
    assert_eq!(Some(entry("ab")), s.baseline_entry("p", "ab").unwrap());
}

// ---------------------------------------------------------------- history

#[test]
fn runs_and_their_events_round_trip_in_order() {
    let mut s = store_with(&["p", "q"]);
    s.start_run("r1", "p", "manual", 10).unwrap();
    s.start_run("r2", "q", "schedule", 20).unwrap();
    assert_eq!(RunStatus::Running, s.run("r1").unwrap().unwrap().status);
    let ev = |n: u64| RunEvent {
        at: n as i64,
        level: if n == 2 {
            EventLevel::Error
        } else {
            EventLevel::Info
        },
        action: "UPLOAD".into(),
        key: Some(format!("f{n}")),
        message: format!("m{n}"),
        detail: (n == 2).then(|| "md5 mismatch".into()),
        bytes: n * 10,
        words: None,
        from_device: None,
        moved_from: None,
    };
    s.append_events("r1", &[ev(1), ev(2)]).unwrap();
    s.append_events("r1", &[ev(3)]).unwrap();
    assert_eq!(vec![ev(1), ev(2), ev(3)], s.run_events("r1").unwrap());

    let stats = RunStats {
        uploaded: 2,
        errors: 1,
        bytes_up: 30,
        ..Default::default()
    };
    s.finish_run("r1", RunStatus::Partial, &stats, Some("1 item(s) failed"), 15)
        .unwrap();
    let r = s.run("r1").unwrap().unwrap();
    assert_eq!(
        (
            RunStatus::Partial,
            stats,
            Some("1 item(s) failed".into()),
            Some(15)
        ),
        (r.status, r.stats, r.message, r.ended_at)
    );
    assert_eq!(
        vec!["r2", "r1"],
        s.runs(None, 10)
            .unwrap()
            .iter()
            .map(|r| r.id.as_str())
            .collect::<Vec<_>>()
    );
    assert_eq!(1, s.runs(Some("p"), 10).unwrap().len());
}

#[test]
fn stale_runs_close_and_old_runs_prune() {
    let s = store_with(&["p"]);
    s.start_run("old", "p", "manual", 10).unwrap();
    s.start_run("new", "p", "manual", 1000).unwrap();
    assert_eq!(2, s.close_stale_runs("Stopped before it finished", 2000).unwrap());
    assert_eq!(RunStatus::Cancelled, s.run("new").unwrap().unwrap().status);
    assert_eq!(1, s.prune_runs(500).unwrap());
    assert_eq!(None, s.run("old").unwrap());
    assert!(s.run("new").unwrap().is_some());
}

/// A step removes a few rows only, a run after its events; what a status reads is left.
#[test]
fn old_runs_go_in_small_steps() {
    let mut s = store_with(&["p", "q"]);
    let run = |s: &wasl_store::Store, id: &str, pair: &str, at, status| {
        s.start_run(id, pair, "manual", at).unwrap();
        s.finish_run(id, status, &wasl_store::RunStats::default(), None, at)
            .unwrap();
    };
    let ids = |s: &wasl_store::Store, pair| -> Vec<String> {
        let runs = s.runs(Some(pair), 50).unwrap();
        runs.into_iter().map(|r| r.id).collect()
    };
    run(&s, "worked", "p", 1, RunStatus::Success);
    for at in 2..10 {
        run(&s, &format!("p{at}"), "p", at, RunStatus::Failed);
    }
    let events: Vec<_> = (0..25)
        .map(|n| wasl_store::RunEvent {
            at: 2,
            level: EventLevel::Info,
            action: "UPLOAD".into(),
            key: Some(format!("{n}.txt")),
            message: String::new(),
            detail: None,
            bytes: 1,
            words: None,
            from_device: None,
            moved_from: None,
        })
        .collect();
    s.append_events("p2", &events).unwrap();
    s.start_run("on", "q", "manual", 1).unwrap();
    for at in 2..6 {
        run(&s, &format!("q{at}"), "q", at, RunStatus::Success);
    }

    assert!(s.prune_runs_step(100, 10).unwrap());
    assert_eq!((9, 15), (ids(&s, "p").len(), s.run_events("p2").unwrap().len()));
    let mut steps = 1;
    while s.prune_runs_step(100, 10).unwrap() {
        steps += 1;
        assert!(steps < 20);
    }
    assert_eq!(vec!["p9", "p8", "p7", "worked"], ids(&s, "p"));
    assert_eq!(
        vec!["q5", "q4", "q3", "on"],
        ids(&s, "q"),
        "one that still runs stays"
    );
    assert!(s.run_events("p2").unwrap().is_empty());
}

#[test]
fn conflicts_open_and_resolve() {
    let s = store_with(&["p"]);
    let c = ConflictRecord {
        id: "c1".into(),
        pair_id: "p".into(),
        key: "a.txt".into(),
        detected_at: 5,
        policy: ConflictPolicy::KeepBoth,
        local_copy_rel: Some("a (conflicted copy from Pixel, s).txt".into()),
        remote_file_id: Some("R".into()),
        message: "Both sides changed".into(),
        resolved: false,
        resolved_at: None,
        between_devices: false,
        other_device: None,
    };
    s.add_conflict(&c).unwrap();
    assert_eq!(vec![c.clone()], s.open_conflicts(Some("p")).unwrap());
    s.resolve_conflict("c1", 9).unwrap();
    assert!(s.open_conflicts(None).unwrap().is_empty());
}

// ---------------------------------------------------------------- bin

fn binned(id: &str, key: &str, side: BinSide, at: i64) -> NewBinEntry {
    NewBinEntry {
        id: id.into(),
        pair_id: "p".into(),
        side,
        key: key.into(),
        reason: "OVERWRITTEN".into(),
        location: format!("loc-{id}"),
        deleted_at: at,
        expires_at: at + 30,
        size: 7,
        account_id: None,
        remote_file_id: None,
        display_name: Some("a.txt".into()),
        pair_name: Some("p".into()),
    }
}

#[test]
fn bin_numbers_versions_per_key_and_side() {
    let s = store_with(&["p"]);
    assert_eq!(1, s.add_to_bin(&binned("1", "a.txt", BinSide::Local, 1)).unwrap());
    assert_eq!(2, s.add_to_bin(&binned("2", "a.txt", BinSide::Local, 2)).unwrap());
    assert_eq!(1, s.add_to_bin(&binned("3", "a.txt", BinSide::Drive, 3)).unwrap());
    assert_eq!(1, s.add_to_bin(&binned("4", "b.txt", BinSide::Local, 4)).unwrap());
    let versions: Vec<(String, u32)> = s
        .bin_versions("p", "a.txt")
        .unwrap()
        .into_iter()
        .map(|b| (b.entry.id, b.version_no))
        .collect();
    assert_eq!(3, versions.len());
    assert_eq!(
        vec!["4", "3", "2", "1"],
        s.bin_entries(Some("p"))
            .unwrap()
            .iter()
            .map(|b| b.entry.id.as_str())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        binned("2", "a.txt", BinSide::Local, 2),
        s.bin_entry("2").unwrap().unwrap().entry
    );
}

#[test]
fn bin_expiry_and_version_cap() {
    let s = store_with(&["p"]);
    for v in 1..=7 {
        s.add_to_bin(&binned(&v.to_string(), "a.txt", BinSide::Local, v))
            .unwrap();
    }
    // Keep the newest 5: versions 1 and 2 are excess.
    let excess: Vec<u32> = s
        .excess_local_versions("p", "a.txt", 5)
        .unwrap()
        .iter()
        .map(|b| b.version_no)
        .collect();
    assert_eq!(vec![2, 1], excess);
    // Only ordinary earlier versions count and are trimmed.
    for (v, reason) in ["DELETED", "CONFLICT", "RESTORED_VERSION", "AGENT_REVERT"]
        .iter()
        .enumerate()
    {
        let mut e = binned(reason, "b.txt", BinSide::Local, v as i64 + 100);
        e.reason = (*reason).to_owned();
        s.add_to_bin(&e).unwrap();
    }
    assert!(s.excess_local_versions("p", "b.txt", 0).unwrap().is_empty());
    // Entry v expires at v + 30.
    let expired: Vec<String> = s
        .expired_bin_entries(33)
        .unwrap()
        .into_iter()
        .map(|b| b.entry.id)
        .collect();
    assert_eq!(vec!["1", "2", "3"], expired);
    s.remove_from_bin("1").unwrap();
    assert_eq!(None, s.bin_entry("1").unwrap());
}

#[test]
fn what_a_removed_pair_left_in_this_devices_bin_stays() {
    let s = store_with(&["p", "q"]);
    s.add_to_bin(&binned("1", "a.txt", BinSide::Local, 1)).unwrap();
    // Drive holds its own bin, and the account may be signed out next.
    s.add_to_bin(&binned("2", "b.txt", BinSide::Drive, 2)).unwrap();
    let before = s.get_pair("p").unwrap().unwrap();
    s.delete_pair("p").unwrap();
    s.delete_pair("q").unwrap();
    let ids = |s: &Store| -> Vec<String> {
        let bin = s.bin_entries(None).unwrap();
        bin.into_iter().map(|b| b.entry.id).collect()
    };
    assert_eq!(vec!["1"], ids(&s));
    // Its place is kept, and nothing of its account or its Drive folder.
    let kept = s.bin_pair("p").unwrap().unwrap();
    assert_eq!(
        (&before.name, &before.local_root, before.storage_mode),
        (&kept.name, &kept.local_root, kept.storage_mode)
    );
    assert_eq!((None, None), (kept.account_id, kept.drive_folder_id));
    let removed =
        |s: &Store| -> Vec<String> { s.removed_pairs().unwrap().into_iter().map(|p| p.id).collect() };
    assert_eq!(vec!["p"], removed(&s), "only one with files in the bin");

    // A file that was on its way to the bin as its pair went still has its place.
    s.add_to_bin(&binned("3", "late.txt", BinSide::Local, 3)).unwrap();
    let mut late = binned("4", "late.txt", BinSide::Local, 4);
    late.pair_id = "q".into();
    s.add_to_bin(&late).unwrap();
    assert_eq!(vec!["p", "q"], removed(&s));
    s.remove_from_bin("4").unwrap();
    s.forget_removed_pairs().unwrap();
    assert_eq!(None, s.bin_pair("q").unwrap());
    assert!(!s.bin_knows_pair("q").unwrap());

    // The same pair again, as from a backup: the synced one counts, and its bin is its own.
    s.create_pair(&before).unwrap();
    assert!(removed(&s).is_empty());
    assert_eq!(2, s.bin_entries(Some("p")).unwrap().len());
}

// ---------------------------------------------------------------- settings

#[test]
fn settings_round_trip() {
    let s = Store::open_in_memory().unwrap();
    assert_eq!(None, s.setting("device_name").unwrap());
    s.set_setting("device_name", "Pixel 9").unwrap();
    s.set_setting("device_name", "جهازي").unwrap();
    assert_eq!(Some("جهازي".into()), s.setting("device_name").unwrap());
    s.remove_setting("device_name").unwrap();
    assert_eq!(None, s.setting("device_name").unwrap());
}

// ---------------------------------------------------------------- Drive cache and sessions

fn node(id: &str, parent: Option<&str>, trashed: bool) -> DriveNode {
    DriveNode {
        account_id: "me".into(),
        id: id.into(),
        name: format!("n-{id}"),
        mime_type: "text/plain".into(),
        parent_id: parent.map(Into::into),
        // Round-trip through a JSON column too.
        other_parents: vec!["b".into(), "c \"d\"".into()],
        drive_id: None,
        size: Some(12),
        md5: Some("m".into()),
        modified_time: 1_700_000_000_000,
        version: Some(4),
        trashed,
        is_folder: false,
        is_shortcut: false,
        shortcut_target_id: None,
        shortcut_target_mime: None,
        shared: true,
        permission_count: Some(2),
        // Round-trips through the cache's JSON column (vault v2 listings read these).
        app_properties: Some(
            [("wasl.m".to_string(), format!("blob-{id}"))]
                .into_iter()
                .collect(),
        ),
    }
}

#[tokio::test]
async fn the_node_store_persists_the_drive_cache() {
    let shared = SharedStore::new(Store::open_in_memory().unwrap());
    let ns: &dyn NodeStore = &shared;
    assert_eq!(None, ns.account("me").await.unwrap());
    let acct = AccountState {
        id: "me".into(),
        root_folder_id: Some("ROOT".into()),
        changes_token: Some("100".into()),
        last_crawl_at: Some(5),
        last_delta_at: None,
    };
    ns.upsert_account(acct.clone()).await.unwrap();
    assert_eq!(Some(acct), ns.account("me").await.unwrap());
    ns.set_changes_token("me", Some("101"), 9).await.unwrap();
    let a = ns.account("me").await.unwrap().unwrap();
    assert_eq!((Some("101".into()), Some(9)), (a.changes_token, a.last_delta_at));

    ns.upsert_all(&[
        node("a", Some("ROOT"), false),
        node("b", Some("a"), false),
        node("t", None, true),
    ])
    .await
    .unwrap();
    assert_eq!(3, ns.count("me").await.unwrap());
    let mut live = ns.all_for_account("me").await.unwrap();
    live.sort_by(|x, y| x.id.cmp(&y.id));
    assert_eq!(
        vec![node("a", Some("ROOT"), false), node("b", Some("a"), false)],
        live,
        "trashed nodes are not listed"
    );
    ns.delete_ids("me", &["a".into()]).await.unwrap();
    assert_eq!(2, ns.count("me").await.unwrap());
    ns.clear_account("me").await.unwrap();
    assert_eq!(0, ns.count("me").await.unwrap());
}

#[tokio::test]
async fn the_session_store_persists_upload_sessions() {
    let shared = SharedStore::new(Store::open_in_memory().unwrap());
    let ss: &dyn SessionStore = &shared;
    assert_eq!(None, ss.get("me|p|a.bin|hash").await.unwrap());
    ss.put(
        "me|p|a.bin|hash",
        "https://www.googleapis.com/upload/drive/v3/files?upload_id=1",
    )
    .await
    .unwrap();
    assert_eq!(
        Some("https://www.googleapis.com/upload/drive/v3/files?upload_id=1".into()),
        ss.get("me|p|a.bin|hash").await.unwrap()
    );
    ss.remove("me|p|a.bin|hash").await.unwrap();
    assert_eq!(None, ss.get("me|p|a.bin|hash").await.unwrap());
}

// ---------------------------------------------------------------- upgrade

#[test]
fn a_v1_database_upgrades_without_losing_its_baseline() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wasl.db");
    {
        // A database exactly as schema v1 left it, with a pair and a baseline row.
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(include_str!("../migrations/0001_initial.sql"))
            .unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();
        conn.execute(
            "INSERT INTO pairs (id, name, local_root, route, reach, method, conflict_policy) VALUES ('p','P','/d','drive','lan','TWO_WAY','KEEP_BOTH')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO file_state (pair_id, key, side, is_dir, size, mtime_ns, md5, local_name) VALUES ('p','a.txt','local',0,5,1000000,'h','a.txt')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO trash (id, pair_id, side, key, reason, location, version_no, deleted_at, expires_at) VALUES ('b','p','local','old.txt','DELETED','1_0_old.txt',3,1,2)",
            [],
        )
        .unwrap();
    }
    let s = Store::open(&path).unwrap();
    assert_eq!(22, s.schema_version().unwrap());
    let p = s.get_pair("p").unwrap().unwrap();
    assert_eq!(
        ("P", true, StorageMode::Files),
        (p.name.as_str(), p.propagate_deletions, p.storage_mode)
    );
    let b = s.baseline_entry("p", "a.txt").unwrap().unwrap();
    assert_eq!(
        (5, 1, Some("h".to_owned())),
        (b.local_size, b.local_mtime, b.local_hash)
    );
    // What was in the bin is still there, and now also after its folder was removed (#205).
    s.delete_pair("p").unwrap();
    let bin = s.bin_entries(None).unwrap();
    assert_eq!(1, bin.len());
    assert_eq!(
        ("old.txt", "1_0_old.txt", 1, 2, 3),
        (
            bin[0].entry.key.as_str(),
            bin[0].entry.location.as_str(),
            bin[0].entry.deleted_at,
            bin[0].entry.expires_at,
            bin[0].version_no
        )
    );
    assert_eq!("/d", s.bin_pair("p").unwrap().unwrap().local_root);
    s.remove_from_bin("b").unwrap();
    s.forget_removed_pairs().unwrap();
    assert!(s.bin_pair("p").unwrap().is_none());
}

#[test]
fn skipped_counts_the_last_run_that_carried_out_its_plan() {
    let s = store_with(&["p"]);
    let stats = |skipped| RunStats {
        skipped,
        ..Default::default()
    };
    s.start_run("r1", "p", "manual", 10).unwrap();
    s.finish_run("r1", RunStatus::Success, &stats(2), None, 15)
        .unwrap();
    s.start_run("r2", "p", "manual", 20).unwrap();
    s.finish_run("r2", RunStatus::Failed, &stats(9), None, 25)
        .unwrap();
    assert_eq!(
        Some(2),
        s.last_skipped("p").unwrap(),
        "a failed run carried out no plan"
    );
    s.connection()
        .execute("UPDATE runs SET stats_json = 'not json' WHERE id = 'r1'", [])
        .unwrap();
    assert_eq!(
        None,
        s.last_skipped("p").unwrap(),
        "unreadable stats are unknown, not zero"
    );
}

#[test]
fn a_forgotten_device_leaves_no_name_behind() {
    let mut s = Store::open_in_memory().unwrap();
    s.set_setting("peer_name:WASL-AAAA", "Desk").unwrap();
    s.set_setting("peer_name:WASL-BBBB", "Phone").unwrap();
    s.set_setting("device_name", "Mine").unwrap();
    s.forget_device("WASL-AAAA").unwrap();
    assert_eq!(None, s.setting("peer_name:WASL-AAAA").unwrap());
    assert!(s.setting("peer_name:WASL-BBBB").unwrap().is_some());
    s.forget_all_devices().unwrap();
    assert_eq!(None, s.setting("peer_name:WASL-BBBB").unwrap());
    assert_eq!(Some("Mine".into()), s.setting("device_name").unwrap());
}

/// An app from before the ordered rules saves a pair without them: they stay. An empty list clears.
#[test]
fn a_save_that_does_not_know_the_ordered_rules_keeps_them() {
    let s = Store::open_in_memory().unwrap();
    let mut p = Pair::new("p", "Music", "/music");
    p.route = wasl_core::Route::Devices;
    p.ordered_rules = Some(vec!["!/Keep".into(), "*".into()]);
    s.create_pair(&p).unwrap();
    let mut older = serde_json::to_value(&p).unwrap();
    older.as_object_mut().unwrap().remove("ordered_rules");
    older["name"] = "Songs".into();
    s.update_pair(&serde_json::from_value(older).unwrap()).unwrap();
    let got = s.get_pair("p").unwrap().unwrap();
    assert_eq!(
        ("Songs", &p.ordered_rules),
        (got.name.as_str(), &got.ordered_rules)
    );
    p.ordered_rules = Some(Vec::new());
    s.update_pair(&p).unwrap();
    assert_eq!(Some(Vec::new()), s.get_pair("p").unwrap().unwrap().ordered_rules);
}

/// Status reads the folder's size from what was stored at the end of the last run, not by adding
/// up every file each time.
#[test]
fn a_folders_size_is_stored_at_the_end_of_a_run_and_read_from_there() {
    let mut s = store_with(&["p"]);
    assert_eq!(None, s.folder_bytes("p").unwrap());
    s.put_baseline("p", &entry("a.txt")).unwrap();
    assert_eq!(Some(1), s.store_folder_bytes("p").unwrap());
    s.put_baseline("p", &entry("b.txt")).unwrap();
    assert_eq!(
        Some(1),
        s.folder_bytes("p").unwrap(),
        "the stored size, not a new sum"
    );
    assert_eq!(Some(2), s.store_folder_bytes("p").unwrap());
    assert_eq!(Some(2), s.folder_bytes("p").unwrap());
    // Nothing stored (a pair synced by an older build): added up, and reading it writes nothing,
    // so a size read in the middle of a run is never the one kept.
    s.remove_setting("folder_bytes:p").unwrap();
    assert_eq!(Some(2), s.folder_bytes("p").unwrap());
    assert_eq!(None, s.setting("folder_bytes:p").unwrap());
    // Whatever ends a run stores the size: a restore as much as a sync.
    s.start_run("r1", "p", "manual", 1).unwrap();
    s.finish_run("r1", RunStatus::Success, &Default::default(), None, 2)
        .unwrap();
    assert_eq!(Some("2".into()), s.setting("folder_bytes:p").unwrap());
    // A run cut off by a crash leaves no size to trust.
    s.start_run("r2", "p", "manual", 3).unwrap();
    s.put_baseline("p", &entry("c.txt")).unwrap();
    s.close_stale_runs("interrupted", 4).unwrap();
    assert_eq!(None, s.setting("folder_bytes:p").unwrap());
    assert_eq!(Some(3), s.folder_bytes("p").unwrap());
    s.store_folder_bytes("p").unwrap();
    s.delete_pair("p").unwrap();
    assert_eq!(None, s.setting("folder_bytes:p").unwrap(), "gone with the pair");
}

#[test]
fn history_brought_in_is_not_logged_and_a_restore_has_its_own_word() {
    let mut s = store_with(&["p"]);
    let dir = tempfile::tempdir().unwrap();
    let log = wasl_store::Log::in_dir(dir.path());
    s.set_log(log.clone());
    s.unlogged(|s| {
        s.start_run("old", "p", "manual", 1).unwrap();
        s.finish_run("old", RunStatus::Success, &Default::default(), None, 2)
            .unwrap();
    });
    assert_eq!("", log.tail(usize::MAX));
    s.start_run("r", "p", "restore", 1).unwrap();
    assert!(log.tail(usize::MAX).contains("trigger=restore"));
}

#[test]
fn a_run_that_renamed_made_folders_or_changed_something_here_is_notable() {
    let s = store_with(&["p"]);
    for (at, id, trigger, stats) in [
        (1, "renamed", "schedule", r#"{"renamed":1}"#),
        (2, "folders", "instant", r#"{"folders":1}"#),
        (3, "changed_here", "automation", r#"{"changed_here":1}"#),
        (4, "restore", "restore", "{}"),
        // Saved before these were counted.
        (5, "old", "schedule", r#"{"uploaded":0,"downloaded":0}"#),
        (
            6,
            "quiet",
            "schedule",
            r#"{"renamed":0,"folders":0,"changed_here":0}"#,
        ),
    ] {
        s.start_run(id, "p", trigger, at).unwrap();
        s.finish_run(id, RunStatus::Success, &RunStats::default(), None, at)
            .unwrap();
        s.connection()
            .execute("UPDATE runs SET stats_json = ?1 WHERE id = ?2", [stats, id])
            .unwrap();
    }
    let ids: Vec<String> = s
        .notable_runs(Some("p"), 100)
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect();
    assert_eq!(vec!["restore", "changed_here", "folders", "renamed"], ids);
    let old = s.run("old").unwrap().unwrap().stats;
    assert_eq!((0, 0), (old.changed_here, old.waiting));
}

/// #211: the files a sync between devices changed.
#[test]
fn a_run_keeps_which_files_changed_and_where_each_came_from() {
    let mut s = store_with(&["p"]);
    s.start_run("r", "p", "instant", 5).unwrap();
    let ev = |action: &str, device: Option<&str>, from: Option<&str>| RunEvent {
        at: 6,
        level: EventLevel::Info,
        action: action.into(),
        key: Some("new.txt".into()),
        message: action.into(),
        detail: None,
        bytes: 3,
        words: None,
        from_device: device.map(Into::into),
        moved_from: from.map(Into::into),
    };
    let events = [
        ev("ADDED", Some("Desktop"), None),
        ev("MOVED", None, Some("old.txt")),
    ];
    s.append_events("r", &events).unwrap();
    s.finish_run("r", RunStatus::Success, &RunStats::default(), None, 7)
        .unwrap();
    assert_eq!(events.to_vec(), s.run_events("r").unwrap());
    let all = s.events(Some("p"), false, None, 10).unwrap();
    assert!(all.iter().all(|e| events.contains(&e.event)), "{all:?}");
    assert_eq!(2, all.len());
    // They are no problems, and don't make a run worth showing: its counts do that.
    assert!(s.events(Some("p"), true, None, 10).unwrap().is_empty());
    assert!(s.notable_runs(Some("p"), 10).unwrap().is_empty());
    // They go with their run.
    while s.prune_runs_step(i64::MAX, 1).unwrap() {}
    s.prune_runs(i64::MAX).unwrap();
    assert!(s.events(Some("p"), false, None, 10).unwrap().is_empty());
}
