//! A run keeps the kind of its failure (issue #57), and a run stored before that keeps none.

mod common;

use common::root;
use wasl_core::{ErrorKind, RunStatus};
use wasl_store::{Pair, RunStats, Store};

fn store() -> Store {
    let s = Store::open_in_memory().unwrap();
    s.create_pair(&Pair::new("p", "Notes", &root("data"))).unwrap();
    s
}

#[test]
fn a_failed_run_keeps_the_kind_of_its_failure() {
    let s = store();
    for (id, kind) in ErrorKind::ALL.into_iter().enumerate() {
        let id = format!("r{id}");
        s.start_run(&id, "p", "manual", 10).unwrap();
        s.finish_run_with_kind(
            &id,
            RunStatus::Failed,
            &RunStats::default(),
            Some("boom"),
            Some(kind),
            20,
        )
        .unwrap();
        assert_eq!(Some(kind), s.run(&id).unwrap().unwrap().error_kind, "{kind:?}");
    }
    // The list reads it too, not only the one-run lookup.
    let listed = s.runs(Some("p"), 100).unwrap();
    assert_eq!(ErrorKind::ALL.len(), listed.len());
    assert!(listed.iter().all(|r| r.error_kind.is_some()));
}

#[test]
fn a_run_finished_without_a_kind_has_none() {
    let s = store();
    s.start_run("ok", "p", "manual", 10).unwrap();
    assert_eq!(None, s.run("ok").unwrap().unwrap().error_kind, "still running");
    s.finish_run("ok", RunStatus::Success, &RunStats::default(), None, 20)
        .unwrap();
    assert_eq!(None, s.run("ok").unwrap().unwrap().error_kind);
}

#[test]
fn runs_stored_before_the_migration_read_with_no_kind_and_the_store_opens() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wasl.db");
    {
        let s = Store::open(&path).unwrap();
        s.create_pair(&Pair::new("p", "Notes", &root("data"))).unwrap();
        s.start_run("old", "p", "manual", 10).unwrap();
        s.finish_run(
            "old",
            RunStatus::Failed,
            &RunStats::default(),
            Some("The network dropped"),
            20,
        )
        .unwrap();
    }
    // Put the file back as schema 13 left it: no kind column, on runs or on the devices' notes.
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "ALTER TABLE runs DROP COLUMN error_kind; ALTER TABLE device_notes DROP COLUMN kind;
             ALTER TABLE pairs DROP COLUMN ordered_rules;
             ALTER TABLE pairs DROP COLUMN find_by;
             DROP TABLE device_news;
             ALTER TABLE drive_nodes DROP COLUMN other_parents_json;
             ALTER TABLE conflicts DROP COLUMN between_devices; ALTER TABLE conflicts DROP COLUMN other_device;
             ALTER TABLE conflicts DROP COLUMN both_here; ALTER TABLE conflicts DROP COLUMN awaited;
             DROP INDEX device_index_asked;
             ALTER TABLE device_index DROP COLUMN asked;
             DROP TABLE removed_pairs; DROP TABLE device_holds; DROP TABLE device_held; ALTER TABLE blocked_plans DROP COLUMN stop_id;
             ALTER TABLE run_events DROP COLUMN from_device; ALTER TABLE run_events DROP COLUMN moved_from;",
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 13).unwrap();
    }
    let s = Store::open(&path).unwrap();
    assert_eq!(22, s.schema_version().unwrap());
    let old = s.run("old").unwrap().unwrap();
    assert_eq!(RunStatus::Failed, old.status);
    assert_eq!(Some("The network dropped"), old.message.as_deref());
    assert_eq!(None, old.error_kind, "the kind was never kept for it");
    // A run after the upgrade keeps its kind.
    s.start_run("new", "p", "manual", 30).unwrap();
    s.finish_run_with_kind(
        "new",
        RunStatus::Failed,
        &RunStats::default(),
        None,
        Some(ErrorKind::Network),
        40,
    )
    .unwrap();
    assert_eq!(
        Some(ErrorKind::Network),
        s.run("new").unwrap().unwrap().error_kind
    );
}

/// The list without quiet checks keeps the first good one after a run that did not succeed: it is
/// what ended the problem (#195).
#[test]
fn a_quiet_check_that_ended_a_problem_stays_in_the_history() {
    let s = store();
    s.create_pair(&Pair::new("q", "Other", &root("other"))).unwrap();
    let add = |id: &str, pair: &str, trigger: &str, status: RunStatus, at: i64| {
        s.start_run(id, pair, trigger, at).unwrap();
        if status != RunStatus::Running {
            s.finish_run(id, status, &RunStats::default(), None, at + 1)
                .unwrap();
        }
    };
    use RunStatus::{Blocked, Cancelled, Failed, Partial, Skipped, Success};
    add("quiet-first", "p", "schedule", Success, 10);
    add("failed", "p", "schedule", Failed, 20);
    add("other-folder", "q", "schedule", Success, 25);
    add("recovered", "p", "schedule", Success, 30);
    add("quiet-after", "p", "instant", Success, 40);
    add("blocked", "p", "schedule", Blocked, 50);
    // A check that did not start says nothing about the problem, either way.
    add("skipped", "p", "schedule", Skipped, 60);
    add("unblocked", "p", "schedule", Success, 70);
    add("skipped-later", "p", "schedule", Skipped, 80);
    add("quiet-again", "p", "schedule", Success, 90);
    add("partial", "p", "schedule", Partial, 100);
    add("after-partial", "p", "schedule", Success, 100);
    add("cancelled", "p", "schedule", Cancelled, 110);
    add("running", "p", "schedule", RunStatus::Running, 115);
    add("after-cancel", "p", "schedule", Success, 120);

    let ids: Vec<String> = s
        .notable_runs(Some("p"), 100)
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect();
    assert_eq!(
        vec![
            "after-cancel",
            "running",
            "cancelled",
            "after-partial",
            "partial",
            "unblocked",
            "blocked",
            "recovered",
            "failed"
        ],
        ids
    );
    // All folders at once: one folder's failure doesn't keep another's quiet check.
    assert!(
        !s.notable_runs(None, 100)
            .unwrap()
            .iter()
            .any(|r| r.id == "other-folder")
    );
    assert_eq!(2, s.notable_runs(Some("p"), 2).unwrap().len());
}
