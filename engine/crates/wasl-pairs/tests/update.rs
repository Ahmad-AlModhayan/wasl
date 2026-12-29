//! Editing and deleting a pair through the pair rules (ADR-0001, wasl#12), the same for every app:
//! the desktop service and the phone both call these, so a pair can't be edited into a state
//! creating it would have refused.

use std::path::PathBuf;
use std::sync::Arc;
use wasl_core::conditions::DeviceState;
use wasl_engine::{Engine, EngineConfig, EngineError, Environment, Remote, SystemClock};
use wasl_fs::LocalFs;
use wasl_pairs::{PairError, Pairs, PairsEnv, Problem};
use wasl_store::{Changeset, ChangesetStatus, Pair, SharedStore, Store};

struct Env {
    own: Vec<PathBuf>,
}

#[async_trait::async_trait]
impl PairsEnv for Env {
    fn own_dirs(&self) -> Vec<PathBuf> {
        self.own.clone()
    }
}

/// An engine that never runs a pair: saving and deleting need only its locks, its store and a look
/// into a pair's folder.
struct Idle;

impl Environment for Idle {
    fn local_fs(&self, pair: &Pair) -> wasl_engine::Result<Arc<dyn LocalFs>> {
        let bin = format!("{}-bin", pair.local_root);
        Ok(Arc::new(wasl_fs::StdFs::new(&pair.local_root, bin)))
    }
    fn remote(&self, _: &Pair) -> wasl_engine::Result<Arc<dyn Remote>> {
        Err(EngineError::Other("not used".into()))
    }
    fn device_state(&self) -> DeviceState {
        DeviceState::unrestricted()
    }
}

struct World {
    store: SharedStore,
    pairs: Pairs,
    engine: Engine,
    dir: tempfile::TempDir,
}

fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let store = SharedStore::new(Store::open_in_memory().unwrap());
    let env = Arc::new(Env {
        own: vec![dir.path().join("wasl-data")],
    });
    let engine = Engine::new(
        store.clone(),
        Arc::new(Idle),
        Arc::new(SystemClock),
        EngineConfig::default(),
        None,
    );
    World {
        pairs: Pairs::new(store.clone(), env),
        engine,
        store,
        dir,
    }
}

fn drive_pair(id: &str, name: &str, root: &str) -> Pair {
    let mut p = Pair::new(id, name, root);
    p.account_id = Some("me@example.com".into());
    p.drive_folder_id = Some("folder".into());
    p
}

impl World {
    fn path(&self, rel: &str) -> String {
        self.dir.path().join(rel).to_string_lossy().into_owned()
    }
    async fn make(&self, id: &str, name: &str, rel: &str) -> Pair {
        self.pairs
            .create(drive_pair(id, name, &self.path(rel)))
            .await
            .unwrap()
    }
    fn stored(&self, id: &str) -> Pair {
        self.store.lock().get_pair(id).unwrap().unwrap()
    }
    fn open_agent_changes(&self, pair: &str) {
        self.store
            .lock()
            .create_changeset(
                &Changeset {
                    id: "cs".into(),
                    pair_id: Some(pair.into()),
                    actor: "agent:test".into(),
                    label: None,
                    scope: String::new(),
                    session: None,
                    status: ChangesetStatus::Open,
                    started_at: 1,
                    ended_at: None,
                    decided_at: None,
                },
                &[],
            )
            .unwrap();
    }
}

fn rule<T: std::fmt::Debug>(r: Result<T, PairError>) -> Problem {
    match r {
        Err(PairError::Rule(p)) => p,
        other => panic!("expected a broken rule, got {other:?}"),
    }
}

#[tokio::test]
async fn an_edit_onto_another_pairs_files_is_refused_with_creates_reason() {
    let w = world();
    w.make("a", "Work", "home/work").await;
    let b = w.make("b", "Play", "home/play").await;

    let mut onto = b.clone();
    onto.local_root = w.path("home/work/notes");
    let edit = rule(w.pairs.update(&w.engine, onto.clone()).await);
    onto.id = "new".into();
    let create = rule(w.pairs.create(onto).await);
    assert_eq!(create, edit, "the same reason, whichever way the pair gets there");
    assert!(
        matches!(&edit, Problem::Overlaps { pair, .. } if pair == "Work"),
        "{edit:?}"
    );
    assert_eq!(
        w.path("home/play"),
        w.stored("b").local_root,
        "nothing refused was saved"
    );
}

#[tokio::test]
async fn an_edit_is_checked_for_every_rule_a_new_pair_is() {
    let w = world();
    let p = w.make("p", "Work", "work").await;

    let mut own = p.clone();
    own.local_root = w.path("wasl-data/x");
    assert!(matches!(
        rule(w.pairs.update(&w.engine, own).await),
        Problem::OwnData { .. }
    ));

    let mut none = p.clone();
    none.local_root = String::new();
    assert_eq!(Problem::NoFolder, rule(w.pairs.update(&w.engine, none).await));

    let mut no_drive = p.clone();
    no_drive.drive_folder_id = None;
    assert_eq!(
        Problem::NoDriveFolder,
        rule(w.pairs.update(&w.engine, no_drive).await)
    );

    let mut bad_id = p.clone();
    bad_id.id = "a/b".into();
    assert_eq!(Problem::InvalidId, rule(w.pairs.update(&w.engine, bad_id).await));
    assert_eq!(p.local_root, w.stored("p").local_root);
}

#[tokio::test]
async fn an_edit_that_keeps_the_rules_saves_and_says_whether_the_pair_moved() {
    let w = world();
    let p = w.make("p", "Work", "work").await;

    let mut renamed = p.clone();
    renamed.name = "Renamed".into();
    assert!(
        !w.pairs.update(&w.engine, renamed).await.unwrap(),
        "same files: not moved"
    );
    assert_eq!("Renamed", w.stored("p").name);

    let mut moved = w.stored("p");
    moved.drive_folder_id = Some("other".into());
    moved.status.hold_for_preview = false;
    assert!(
        w.pairs.update(&w.engine, moved).await.unwrap(),
        "other Drive folder: moved"
    );
    assert!(
        w.stored("p").status.hold_for_preview,
        "a moved pair waits for its preview again"
    );
}

#[tokio::test]
async fn an_agents_waiting_changes_refuse_a_move_and_a_delete_the_same_typed_way() {
    let w = world();
    let p = w.make("p", "Work", "work").await;
    w.open_agent_changes("p");

    let mut moved = p.clone();
    moved.drive_folder_id = Some("other".into());
    assert_eq!(
        Problem::AgentChanges,
        rule(w.pairs.update(&w.engine, moved).await)
    );
    assert_eq!(Problem::AgentChanges, rule(w.pairs.delete(&w.engine, "p")));
    // Typed all the way down: the store's own refusal is the variant, not a sentence (#60).
    assert!(matches!(
        w.store.lock().delete_pair("p"),
        Err(wasl_store::StoreError::AgentChangesPending)
    ));
    assert_eq!(
        Some("folder".into()),
        w.stored("p").drive_folder_id,
        "nothing changed"
    );

    // A rename keeps the pair where it is, so it still saves.
    let mut renamed = p;
    renamed.name = "Renamed".into();
    w.pairs.update(&w.engine, renamed).await.unwrap();
}

#[tokio::test]
async fn deleting_a_pair_removes_it() {
    let w = world();
    w.make("p", "Work", "work").await;
    w.pairs.delete(&w.engine, "p").unwrap();
    assert!(w.store.lock().get_pair("p").unwrap().is_none());
}

/// Another caller's pair that lands while this edit's vault is being linked, which is after the
/// advisory check and before the save.
struct Rival {
    store: SharedStore,
    rival: Pair,
}

#[async_trait::async_trait]
impl PairsEnv for Rival {
    fn own_dirs(&self) -> Vec<PathBuf> {
        Vec::new()
    }
    async fn link_vault(&self, _: &mut Pair) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.store.lock().create_pair(&self.rival)?;
        Ok(())
    }
}

/// #60: the overlap check and the save are one step under the store's lock, so two edits can't
/// both pass the check.
#[tokio::test]
async fn an_edit_cant_overlap_a_pair_that_was_made_between_the_check_and_the_save() {
    let dir = tempfile::tempdir().unwrap();
    let path = |rel: &str| dir.path().join(rel).to_string_lossy().into_owned();
    let store = SharedStore::new(Store::open_in_memory().unwrap());
    let mine = drive_pair("mine", "Mine", &path("photos/2026"));
    store.lock().create_pair(&mine).unwrap();
    let rival = drive_pair("rival", "Camera", &path("photos"));
    let pairs = Pairs::new(
        store.clone(),
        Arc::new(Rival {
            store: store.clone(),
            rival,
        }),
    );
    let engine = Engine::new(
        store.clone(),
        Arc::new(Idle),
        Arc::new(SystemClock),
        EngineConfig::default(),
        None,
    );

    let mut moved = mine.clone();
    moved.drive_folder_id = Some("other".into());
    match rule(pairs.update(&engine, moved).await) {
        Problem::Overlaps { pair, .. } => assert_eq!("Camera", pair),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        Some("folder".into()),
        store.lock().get_pair("mine").unwrap().unwrap().drive_folder_id,
        "nothing was saved"
    );
}

/// The refusals are catalogue entries: a stable key, the folders as values, both languages.
#[tokio::test]
async fn a_refusal_is_worded_by_the_catalogue_in_either_language() {
    use wasl_proto::words::Lang;
    let w = world();
    w.make("a", "Work", "home/work").await;
    let mut onto = drive_pair("b", "Play", &w.path("home/work/notes"));
    onto.id = "b".into();
    let overlap = w.pairs.check(&onto).unwrap_err();
    let en = overlap.words(Lang::En).expect("a broken rule has words");
    assert_eq!("pair.overlaps", en.key);
    assert_eq!(Some("Work".to_owned()), en.values.other);
    assert_eq!(Some(w.path("home/work/notes")), en.values.folder);
    assert!(
        en.text.contains("Work") && en.text.contains("Choose another folder"),
        "{}",
        en.text
    );
    assert_eq!(overlap.to_string(), en.text, "Display is the English words");
    let ar = overlap.words(Lang::Ar).unwrap();
    assert_eq!((en.key.as_str(), &en.values), (ar.key.as_str(), &ar.values));
    assert_ne!(en.text, ar.text);
    assert!(ar.text.contains("Work"), "{}", ar.text);

    let agent = PairError::Rule(Problem::AgentChanges).words(Lang::Ar).unwrap();
    assert_eq!("pair.agent_changes", agent.key);
    assert_eq!(Some(wasl_proto::words::Fix::Review), agent.fix);
    assert!(PairError::Refused("x".into()).words(Lang::En).is_none());
}

/// Rules taken over from Syncthing belong to the folder they were read in. A pair moved elsewhere
/// doesn't take them along unseen, unless the save brings rules or the new place has the same ones.
#[tokio::test]
async fn a_moved_pair_leaves_the_rules_of_its_old_folder_behind() {
    let rules = |r: &[&str]| Some(r.iter().map(|r| (*r).to_owned()).collect::<Vec<_>>());
    let w = world();
    for dir in ["old", "bare", "same", "other"] {
        std::fs::create_dir(w.path(dir)).unwrap();
    }
    std::fs::write(w.path("same/.stignore"), "!/Keep\n*.tmp\n").unwrap();
    std::fs::write(w.path("other/.stignore"), "*.bak\n").unwrap();
    // As a takeover stores them: resolved for this system.
    let same = wasl_fs::StdFs::new(w.path("same"), w.path("same-bin"));
    let read = wasl_engine::syncthing_folder(&same, wasl_proto::Lang::En).unwrap();
    assert_eq!(2, read.rules.len());
    let old = Some(read.rules);
    let mut p = drive_pair("a", "Music", &w.path("old"));
    p.sync_hidden = true;
    p.ordered_rules = old.clone();
    w.pairs.create(p.clone()).await.unwrap();

    // The folder the save names, the rules it names, and the ones the pair has afterwards. Hidden files
    // sync as long as the takeover's rules, or new ones, are there.
    for (to, given, kept) in [
        ("old", None, old.clone()),
        ("old/", old.clone(), old.clone()),
        ("old", old.clone(), old.clone()),
        ("bare", None, rules(&[])),
        ("bare", old.clone(), rules(&[])),
        ("bare", rules(&["*.new"]), rules(&["*.new"])),
        ("same", old.clone(), old.clone()),
        ("other", old.clone(), rules(&[])),
    ] {
        w.store.lock().update_pair(&p).unwrap();
        let mut edit = p.clone();
        edit.local_root = w.path(to);
        edit.ordered_rules = given.clone();
        w.pairs.update(&w.engine, edit).await.unwrap();
        let now = w.stored("a");
        assert_eq!(kept, now.ordered_rules, "{to} with {given:?}");
        let left = kept == rules(&[]);
        assert_eq!(!left, now.sync_hidden, "{to} with {given:?}");
    }

    // Somebody turned it off after the takeover, and on again with the move: that is their choice. So is one
    // in a pair that wasn't taken over, or whose rules went earlier.
    for (hidden, ordered) in [(false, old.clone()), (true, None), (true, rules(&[]))] {
        let mut from = p.clone();
        (from.sync_hidden, from.ordered_rules) = (hidden, ordered.clone());
        w.store.lock().delete_pair("a").unwrap();
        w.pairs.create(from.clone()).await.unwrap();
        let mut edit = from;
        edit.local_root = w.path("bare");
        edit.sync_hidden = true;
        w.pairs.update(&w.engine, edit).await.unwrap();
        assert!(w.stored("a").sync_hidden, "{hidden}, {ordered:?}");
    }

    // Another Drive folder is no other place on this device.
    w.store.lock().update_pair(&p).unwrap();
    let mut edit = p.clone();
    edit.drive_folder_id = Some("another".into());
    w.pairs.update(&w.engine, edit).await.unwrap();
    assert_eq!(old, w.stored("a").ordered_rules);
    assert!(w.stored("a").sync_hidden);
}
