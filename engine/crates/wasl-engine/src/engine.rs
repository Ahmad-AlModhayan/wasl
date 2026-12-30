//! The engine's front door (SRS FR-E4): preview, sync, cancel, approve, bin. Port of 1.1.4
//! `SyncEngine.kt`. Platforms provide file access, the remote, the device state and a clock through
//! [`Environment`]; every decision is made here (FR-E3).

use crate::apply::{Apply, count_setting, remove_folder};
use crate::beside_devices;
use crate::error::{EngineError, Result};
use crate::executor::Executor;
use crate::missing::Missing;
use crate::own_exports;
use crate::remote::Remote;
use crate::same_name_folders::{LOOKED_INTO, LeftOut};
use crate::support::{
    CancelToken, Clock, Copies, HashCache, Phase, Progress, ProgressListener, Tracker, new_id,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use wasl_core::conditions::{Blocker, DeviceState, blocker};
use wasl_core::guards::{GuardConfig, GuardInput};
use wasl_core::identity::{adopt_drive_identity, name_key, same_name, same_name_or_under};
use wasl_core::planner::{SIZE_LIMIT_SKIP, mapped_local_rel_with, over_size_limit};
use wasl_core::{
    ErrorKind, LocalEntry, PlanInput, PlanSummary, Planner, PlannerConfig, RemoteEntry, RunStatus, SyncPlan,
};
use wasl_fs::LocalFs;
use wasl_ignore::legacy::PathFilter;
use wasl_ignore::ordered::OrderedRules;
use wasl_ignore::{IgnoreRules, Preset};
use wasl_proto::devices::{UNNAMED_DEVICE, fit_name};
use wasl_proto::plan_words::{NOTE_NAMES, dot_folder, own_files_first};
use wasl_proto::status::DRIVE_FULL_PAUSE;
use wasl_proto::words::{Lang, Values};
use wasl_proto::{Note, PlanReason, ReasonWords};
use wasl_store::{BinSide, EventLevel, Pair, RunEvent, RunStats, SharedStore, Store};

/// What the platform provides.
pub trait Environment: Send + Sync {
    /// File access for a pair's local folder (a path, or an Android SAF tree).
    fn local_fs(&self, pair: &Pair) -> Result<Arc<dyn LocalFs>>;
    /// The remote side of a pair (Drive for its account).
    fn remote(&self, pair: &Pair) -> Result<Arc<dyn Remote>>;
    /// Network, power and battery right now.
    fn device_state(&self) -> DeviceState;
    /// The folder that holds each pair's bin, in a folder named by the pair's id.
    fn bin_root(&self) -> Option<std::path::PathBuf> {
        None
    }
}

pub use wasl_proto::engine::{Preview, RunOutcome, Trigger};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct EngineConfig {
    pub device_name: String,
    /// Parallel transfers per run (1..=8).
    pub concurrency: usize,
    /// A run without progress this long is abandoned and retried (FR-B4).
    pub stall_limit: Duration,
    pub watchdog_tick: Duration,
    /// Where earlier versions of files changed by agents are kept (docs/AGENT_CHANGES.md). Agent
    /// sessions are refused without it.
    #[serde(default)]
    pub agent_dir: Option<std::path::PathBuf>,
    /// The agent undo store (docs/AGENT_UNDO.md): snapshots of watched folders. Outside every
    /// watched folder; `None` turns snapshots off.
    #[serde(default)]
    pub undo_dir: Option<std::path::PathBuf>,
    /// This device's id (`Devices::id()`, `WASL-XXXX-…`), handed to the store so agent changes
    /// are written to the op-log under it (ADR-0002). `None` (no device key): agent changes keep
    /// only their working detail until a start with an id copies them in
    /// ([`Engine::copy_agent_changesets_to_oplog`]).
    #[serde(default)]
    pub device_id: Option<String>,
}

impl Default for EngineConfig {
    fn default() -> Self {
        EngineConfig {
            device_name: "this device".into(),
            concurrency: 3,
            stall_limit: Duration::from_secs(15 * 60),
            watchdog_tick: Duration::from_secs(30),
            agent_dir: None,
            undo_dir: None,
            device_id: None,
        }
    }
}
pub use wasl_proto::engine::{
    ALREADY_RUNNING, CONDITIONS_MESSAGE, HOLD_MESSAGE, INTERRUPTED, SAVING_MESSAGE, STALLED, STOPPED,
};
pub use wasl_store::RACY_MS;

struct Active {
    cancel: Arc<CancelToken>,
    tracker: Arc<Tracker>,
    agreed: Mutex<Option<Agreed>>,
    /// The person stopped it. Its `cancel` is also set when the app closes, or when it hangs.
    pressed: AtomicBool,
}

/// The deletions a person's yes let a run make, and what they were judged on: a stop in the middle of
/// them asks about the rest.
struct Agreed {
    /// When the run came to them.
    since: i64,
    /// The yes was the start of a first sync, and whether only the Drive side waited for it.
    first: Option<bool>,
    deletes: Vec<wasl_core::Action>,
    /// The ones that were synced before.
    known: HashSet<String>,
    guards: GuardConfig,
    counts: GuardInput,
}

/// What is left of an [`Agreed`] when its run ends early.
struct Rest {
    keys: Vec<String>,
    first: Option<bool>,
    /// The stop to ask with. `None` while the guard is off.
    question: Option<PlanSummary>,
}

/// A first sync that isn't done is held for its preview, as before its start. `first`:
/// [`Agreed::first`].
fn hold_again(s: &Store, pair_id: &str, st: &mut wasl_store::PairStatus, first: Option<bool>) -> Result<()> {
    if let Some(only_drive) = first {
        (st.hold_for_preview, st.drive_waits) = (true, only_drive);
        if only_drive {
            s.mark_drive_waits(pair_id)?;
        }
    }
    Ok(())
}

/// One preview as others see it: the step it is on and the files read so far, and its stop.
#[derive(Clone)]
pub struct PreviewWatch(Arc<Active>);

impl PreviewWatch {
    /// A watch nothing else knows of; [`Engine::watch_preview`] gives one the apps can see.
    pub fn new(pair_id: &str, cancel: Arc<CancelToken>, listener: Option<ProgressListener>) -> PreviewWatch {
        PreviewWatch(Arc::new(Active {
            cancel,
            tracker: Arc::new(Tracker::new(pair_id, "", listener)),
            agreed: Mutex::default(),
            pressed: AtomicBool::new(false),
        }))
    }

    pub fn progress(&self) -> Progress {
        self.0.tracker.snapshot()
    }

    pub fn cancel_token(&self) -> &Arc<CancelToken> {
        &self.0.cancel
    }

    pub(crate) fn update(&self, f: impl FnOnce(&mut Progress)) {
        self.0.tracker.update(f);
    }

    /// The step the preview is on.
    pub fn enter(&self, phase: Phase) {
        self.update(|p| p.phase = phase);
    }
}

/// Stops a preview and forgets it when it ends, also when its caller drops it: the app drops the
/// call when the preview screen is left, and the files still being read must stop with it.
pub struct PreviewGuard<'a> {
    engine: &'a Engine,
    pair_id: String,
    watch: PreviewWatch,
}

impl PreviewGuard<'_> {
    pub fn watch(&self) -> &PreviewWatch {
        &self.watch
    }
}

impl Drop for PreviewGuard<'_> {
    fn drop(&mut self) {
        self.watch.0.cancel.cancel();
        let mut map = self.engine.previews.lock().unwrap_or_else(|p| p.into_inner());
        if map
            .get(&self.pair_id)
            .is_some_and(|a| Arc::ptr_eq(a, &self.watch.0))
        {
            map.remove(&self.pair_id);
        }
    }
}

/// Frees the pair when its run ends, and closes the run when the caller drops it midway: Android
/// stops a sync worker by dropping its call (seen on a phone, 2026-10-29: a run stayed "Syncing"
/// for two hours and every later sync of the pair was skipped as already running). A stop may come
/// before the drop or after it, or not at all (the system ends the worker): see
/// [`Engine::settle_yes`].
struct RunGuard<'a> {
    engine: &'a Engine,
    pair: &'a Pair,
    run_id: &'a str,
    active: &'a Arc<Active>,
    finished: bool,
}

/// The watchdog ends with its run, also when the run is dropped.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Drop for RunGuard<'_> {
    fn drop(&mut self) {
        if !self.finished {
            // Work still on a blocking thread sees the flag and stops.
            self.active.cancel.cancel();
            self.engine.settle_yes(self.pair, self.run_id, self.active);
            self.engine.close_run(
                self.pair,
                self.run_id,
                RunStatus::Cancelled,
                Some(INTERRUPTED),
                None,
                &RunStats::default(),
            );
        }
    }
}

/// A pair's place in `Engine::active`, held from before `sync` reads the pair until its run is
/// closed, and freed however `sync` ends (also when its call is dropped). While it is held,
/// `Engine::update_pair` won't point the pair at other files (#94).
struct Slot<'a> {
    engine: &'a Engine,
    pair_id: &'a str,
    active: &'a Arc<Active>,
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        let mut map = self.engine.active.lock().unwrap_or_else(|p| p.into_inner());
        if map.get(self.pair_id).is_some_and(|a| Arc::ptr_eq(a, self.active)) {
            map.remove(self.pair_id);
        }
    }
}

/// Why [`Engine::update_pair_guarded`] saved nothing.
#[derive(Debug)]
pub enum Guarded<E> {
    /// The caller's guard refused.
    Refused(E),
    /// The engine refused or failed.
    Engine(EngineError),
}

impl<E> From<EngineError> for Guarded<E> {
    fn from(e: EngineError) -> Self {
        Guarded::Engine(e)
    }
}

/// A pair `Engine::update_pair` is saving, taken under the `active` lock and cleared however the
/// save ends; a run doesn't start while it is held.
struct Saving<'a> {
    engine: &'a Engine,
    pair_id: &'a str,
}

impl Drop for Saving<'_> {
    fn drop(&mut self) {
        let mut map = self.engine.saving.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(n) = map.get_mut(self.pair_id) {
            *n -= 1;
            if *n == 0 {
                map.remove(self.pair_id);
            }
        }
    }
}

pub struct Engine {
    pub(crate) store: SharedStore,
    pub(crate) env: Arc<dyn Environment>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) config: EngineConfig,
    listener: Option<ProgressListener>,
    /// What goes on with other devices ([`Engine::set_device_runs`]).
    device_runs: Mutex<crate::device_runs::DeviceRuns>,
    active: Mutex<HashMap<String, Arc<Active>>>,
    /// One lock per pair, shared with device sync (wasl#20).
    pair_locks: crate::PairLocks,
    /// Pairs whose options are being saved, with how many saves: the save runs outside the
    /// `active` lock, so a status poll doesn't wait for it.
    saving: Mutex<HashMap<String, usize>>,
    /// Previews in progress, apart from runs: a preview is not a sync, but its screen shows which
    /// step it is on and leaving the screen stops it.
    previews: Mutex<HashMap<String, Arc<Active>>>,
    /// Starts whose Drive run hasn't begun yet, and runs that may go to Drive again
    /// ([`Engine::unless_stopped`], [`Engine::stop_pressed`]).
    waiting: Mutex<Vec<(String, Weak<CancelToken>)>>,
    /// Each pair's file hashes, kept between runs: the sync started from a preview reuses the
    /// preview's hashes instead of reading every file again.
    hash_memos: Mutex<HashMap<String, Arc<HashCache>>>,
    /// By pair, at which of the places Drive has two folders of one name in the next run begins to look.
    /// The first begins anywhere, so one that ends with its process has its turn with all of them too.
    looks_from: Mutex<HashMap<String, usize>>,
    /// Test seam: stops a run at a named point of the apply path.
    #[cfg(any(test, feature = "test-support"))]
    fault: Option<Arc<crate::fault::FaultPlan>>,
}

/// Everything a plan was built from.
/// A person's yes to a run of Drive's part, as it was when the run began.
#[derive(Clone)]
pub(crate) enum Approval {
    /// To these files, which a stop or a preview showed. None, when what was shown isn't known: whatever
    /// the run would delete is asked about.
    Files(HashSet<String>),
    /// To the start alone. What was seen then isn't known.
    Start,
}

impl Approval {
    fn files(self) -> Option<HashSet<String>> {
        match self {
            Approval::Files(files) => Some(files),
            Approval::Start => None,
        }
    }
}

pub(crate) struct Prepared {
    pub(crate) plan: SyncPlan,
    pub(crate) notes: Vec<Note>,
    /// Device files moved or deleted since the scan, as (key, why): skipped by name.
    pub(crate) vanished: Vec<(String, String)>,
    /// What the run did on its own that is not a problem (renames followed, shortcuts left out).
    pub(crate) infos: Vec<String>,
    pub(crate) local: Arc<dyn LocalFs>,
    pub(crate) remote: Arc<dyn Remote>,
    pub(crate) remote_ids: HashMap<String, String>,
    /// Ids of everything Drive listed, what the rules leave out too, with in how many places, and of
    /// the folders it is in.
    pub(crate) listed: HashMap<String, usize>,
    pub(crate) hashes: Arc<HashCache>,
    /// Copies of the files to upload, where hashing them needed one.
    pub(crate) copies: Arc<Copies>,
    /// The trees the plan was made from (ignored and unreadable keys already removed).
    pub(crate) input: PlanInput,
    /// Device files left out of the plan because they couldn't be read, each with why: the run
    /// ends Partial, never a silent Success (#127).
    pub(crate) unreadable: Vec<String>,
    /// Entries of this device's folder the ignore rules left out ([`RunStats::ignored`]).
    pub(crate) ignored: u32,
    /// Files renamed here because Drive renamed them ([`RunStats::renamed`]).
    pub(crate) renamed: u32,
}

impl Prepared {
    /// Whether nothing is left to ask about a file: both sides have it, or the plan deletes it.
    fn settles(&self) -> impl Fn(&str) -> bool + '_ {
        let deleted = self.plan.actions.iter().filter(|a| a.is_delete());
        let deleted: HashSet<&str> = deleted.map(|a| a.key()).collect();
        let back = self.back();
        move |k| deleted.contains(k) || back(k)
    }

    /// The deletions of the plan that the person was asked about, judged by `guards`. One that was agreed
    /// to for the devices was no question here. `before`: the pair's status when the run came to them.
    fn agreed(&self, guards: GuardConfig, before: &wasl_store::PairStatus, since: i64) -> Agreed {
        use wasl_core::Action;
        let (input, plan) = (&self.input, &self.plan);
        let deletes: Vec<Action> = plan
            .actions
            .iter()
            .filter(|a| match a {
                Action::DeleteRemote { key, .. } => !input.asked.contains(key),
                a => a.is_delete(),
            })
            .cloned()
            .collect();
        let count = |on_drive: bool| {
            let files = deletes.iter().filter(|a| match a {
                Action::DeleteLocal { is_dir, .. } => !on_drive && !is_dir,
                Action::DeleteRemote { is_dir, .. } => on_drive && !is_dir,
                _ => false,
            });
            files.count() as u32
        };
        Agreed {
            since,
            first: before.hold_for_preview.then_some(before.drive_waits),
            counts: GuardInput {
                baseline_files: input.baseline.values().filter(|b| !b.is_dir).count() as u32,
                local_files: plan.summary.local_files,
                remote_files: plan.summary.remote_files,
                delete_local_files: count(false),
                delete_remote_files: count(true),
            },
            known: deletes
                .iter()
                .map(|a| a.key().to_owned())
                .filter(|k| input.baseline.contains_key(k))
                .collect(),
            guards,
            deletes,
        }
    }

    /// Whether both sides have the file.
    fn back(&self) -> impl Fn(&str) -> bool + '_ {
        |k| self.input.local.contains_key(k) && self.input.remote.contains_key(k)
    }
}

/// The planner's result: the plan, how many files it hashed, the files it couldn't read and the
/// ones gone since the scan (each with why), and the trees it planned from.
type Planned = (
    SyncPlan,
    usize,
    Vec<(String, String)>,
    Vec<(String, String)>,
    PlanInput,
);

impl Engine {
    /// This device's name: the `device_name` setting, else the configured one.
    pub fn device_name(&self) -> Result<String> {
        let chosen = self.store.lock().setting("device_name")?;
        Ok(chosen
            .and_then(|n| fit_name(&n))
            .or_else(|| fit_name(&self.config.device_name))
            .unwrap_or_else(|| UNNAMED_DEVICE.into()))
    }

    pub fn new(
        store: SharedStore,
        env: Arc<dyn Environment>,
        clock: Arc<dyn Clock>,
        config: EngineConfig,
        listener: Option<ProgressListener>,
    ) -> Engine {
        if let Some(id) = &config.device_id {
            store.lock().set_oplog_device(Some(id.clone()));
        }
        Engine {
            store,
            env,
            clock,
            config,
            listener,
            device_runs: Mutex::default(),
            active: Mutex::new(HashMap::new()),
            pair_locks: crate::PairLocks::default(),
            saving: Mutex::new(HashMap::new()),
            previews: Mutex::new(HashMap::new()),
            waiting: Mutex::new(Vec::new()),
            hash_memos: Mutex::new(HashMap::new()),
            looks_from: Mutex::new(HashMap::new()),
            #[cfg(any(test, feature = "test-support"))]
            fault: None,
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn fault(&self) -> Option<Arc<crate::fault::FaultPlan>> {
        self.fault.clone()
    }

    /// Test seam: runs of this engine stop where `plan` says (docs/testing).
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_fault_plan(mut self, plan: Arc<crate::fault::FaultPlan>) -> Engine {
        self.fault = Some(plan);
        self
    }

    /// Uses these locks instead of its own, so device sync built from the same value never runs
    /// a pair while this engine does (wasl#20). Call before the first run.
    pub fn with_pair_locks(mut self, locks: crate::PairLocks) -> Engine {
        self.pair_locks = locks;
        self
    }

    /// The per-pair locks, to hand to device sync.
    pub fn pair_locks(&self) -> crate::PairLocks {
        self.pair_locks.clone()
    }

    fn hash_memo(&self, pair_id: &str) -> Arc<HashCache> {
        self.hash_memos
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entry(pair_id.to_owned())
            .or_default()
            .clone()
    }

    pub fn store(&self) -> &SharedStore {
        &self.store
    }

    /// Closes runs a killed process left open. Call once at start-up.
    pub fn recover(&self) -> Result<usize> {
        Ok(self
            .store
            .lock()
            .close_stale_runs(INTERRUPTED, self.clock.now_ms())?)
    }

    pub fn is_running(&self, pair_id: &str) -> bool {
        self.active
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(pair_id)
    }

    /// The rules Syncthing's `.stignore` gives in the pair's own folder; `None` when that can't be read.
    pub fn rules_there(&self, pair: &Pair) -> Option<Vec<String>> {
        let fs = self.env.local_fs(pair).ok()?;
        let found = crate::syncthing::syncthing_folder(fs.as_ref(), wasl_proto::Lang::En).ok()?;
        Some(found.rules)
    }

    /// Whether the pair's own folder can be opened now. May block for as long as the place it is on does.
    pub fn folder_opens(&self, pair: &Pair) -> bool {
        self.env
            .local_fs(pair)
            .is_ok_and(|fs| crate::support::root_gone(fs.as_ref()).is_none())
    }

    /// [`crate::look_if_back`] for a run of `pair` that waits.
    pub async fn look_if_back(&self, pair: &Pair) -> bool {
        let (env, waits) = (self.env.clone(), pair.clone());
        crate::support::look_if_back(&self.store, &pair.id, move || env.local_fs(&waits)).await
    }

    /// Whether the local path `rel` (local names, `/`-separated) is as the last sync left it: a
    /// file with the size and mtime the baseline holds, a folder the baseline holds, or nothing
    /// where neither the baseline nor the index a sync with devices keeps has anything. A run's own writes pass once the run has recorded them; an
    /// edit made after the run wrote the file does not (issue #88). A file recorded within
    /// `RACY_MS` of its own modification, or modified within `RACY_MS` of the pair's last run,
    /// counts as changed: a coarse file clock (FAT 2 s, HFS+ 1 s) can give an edit made just after
    /// that the very time recorded (git's racy-clean rule). An edit that keeps both the size and an
    /// older time (`cp -p`, `touch -r`) is not seen.
    /// The pair's folder itself, and anything that can't be read, count as changed.
    pub fn as_last_synced(&self, pair_id: &str, rel: &str) -> bool {
        if rel.is_empty() {
            return false;
        }
        let Ok(pair) = self.pair(pair_id) else {
            return false;
        };
        let Ok(fs) = self.env.local_fs(&pair) else {
            return false;
        };
        let Ok(base) = self.store.lock().baseline_by_local_rel(pair_id, rel) else {
            return false;
        };
        match (fs.stat(rel), base) {
            // A folder synced with devices only has no baseline: its index says what was here.
            (Ok(None), None) => self
                .store
                .lock()
                .index_may_hold(pair_id, rel)
                .is_ok_and(|held| !held),
            (Ok(Some(d)), Some(b)) if d.is_dir => b.is_dir,
            (Ok(Some(d)), Some(b)) => {
                let racy = pair
                    .status
                    .last_run_at
                    .is_none_or(|run| d.mtime_ms > run - RACY_MS)
                    || self
                        .store
                        .lock()
                        .baseline_was_racy(pair_id, &b.key)
                        .unwrap_or(true);
                !b.is_dir && d.size == b.local_size && d.mtime_ms == b.local_mtime && !racy
            }
            _ => false,
        }
    }

    /// Live progress of a pair's run: with Drive, or of what it fetches from other devices.
    pub fn progress(&self, pair_id: &str) -> Option<Progress> {
        let drive = {
            let active = self.active.lock().unwrap_or_else(|p| p.into_inner());
            active.get(pair_id).map(|a| a.tracker.snapshot())
        };
        drive.or_else(|| self.device_runs().progress(pair_id))
    }

    /// Whether the pair is syncing, as its status says it: a Drive run is on, or files come from
    /// another device. A run with devices that finds nothing to fetch doesn't count.
    pub fn is_syncing(&self, pair_id: &str) -> bool {
        self.is_running(pair_id) || self.device_runs().progress(pair_id).is_some()
    }

    /// Takes the runs with other devices: their progress is told as a Drive run's is, and what stops
    /// a pair here stops them too. Call before the first run.
    pub fn set_device_runs(&self, runs: crate::device_runs::DeviceRuns) {
        runs.set_listener(self.listener.clone());
        *self.device_runs.lock().unwrap_or_else(|p| p.into_inner()) = runs;
    }

    pub(crate) fn device_runs(&self) -> crate::device_runs::DeviceRuns {
        self.device_runs.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// What a start of the pair does before its Drive run begins (waits for another run, or lets the
    /// devices go first). `None` when the person stopped the pair meanwhile: `work` is dropped, and
    /// the start ends there.
    pub async fn unless_stopped<T>(&self, pair_id: &str, work: impl Future<Output = T>) -> Option<T> {
        let stop = self.stop_pressed(pair_id);
        tokio::select! {
            biased;
            () = stop.cancelled() => None,
            done = work => Some(done),
        }
    }

    /// Hears a stop of the pair for as long as it is kept, also while no Drive run of it is on: what
    /// would start one after other work asks here first.
    pub fn stop_pressed(&self, pair_id: &str) -> Arc<CancelToken> {
        let stop = Arc::new(CancelToken::default());
        let mut waiting = self.waiting.lock().unwrap_or_else(|p| p.into_inner());
        waiting.retain(|(_, w)| w.strong_count() > 0);
        waiting.push((pair_id.to_owned(), Arc::downgrade(&stop)));
        stop
    }

    fn stop_waiting(&self, stops: impl Fn(&str) -> bool) {
        for (id, w) in self.waiting.lock().unwrap_or_else(|p| p.into_inner()).iter() {
            if let Some(w) = w.upgrade().filter(|_| stops(id)) {
                w.cancel();
            }
        }
    }

    /// Stops a pair's run, and a start of it that waits. Files done so far stay synced. A yes to many
    /// deletions ends with it, and the folder asks again.
    pub fn cancel(&self, pair_id: &str) {
        self.stop_waiting(|id| id == pair_id);
        self.device_runs().stop(pair_id);
        let active = || {
            let map = self.active.lock().unwrap_or_else(|p| p.into_inner());
            map.get(pair_id).cloned()
        };
        // Before the store is asked: see [`Engine::settle_yes`].
        if let Some(a) = active() {
            a.pressed.store(true, Ordering::SeqCst);
        }
        let s = self.store.lock();
        // One that a dropped run left has its run no more, also while that one still lets go of the folder.
        let left = self.take_yes_back(&s, pair_id).unwrap_or(false);
        let _ = s.drop_waiting_start(pair_id);
        // A run takes an answer back that it didn't come to. Without one, the answer waits for a device that
        // is away, or a folder that isn't there: the question is there again at once.
        if left || !self.pair_locks().is_held(pair_id) {
            let _ = self.take_answers_back(&s, pair_id);
        }
        // After whatever a run saved: a scan that comes later sees the stop first.
        let _ = s.doubt_agreed(pair_id);
        drop(s);
        // Also one that began just now, with the answer in its hands.
        self.device_runs().stop(pair_id);
        if let Some(a) = active() {
            a.pressed.store(true, Ordering::SeqCst);
            a.cancel.cancel();
        }
    }

    /// Stops every pair as [`Engine::cancel`] does, and the previews.
    pub fn cancel_all(&self) {
        self.stop_waiting(|_| true);
        self.device_runs().stop_all();
        let pairs = self.store.lock().list_pairs().unwrap_or_default();
        let mut ids: HashSet<String> = pairs.into_iter().map(|p| p.id).collect();
        ids.extend(
            self.active
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .keys()
                .cloned(),
        );
        for id in &ids {
            self.cancel(id);
        }
        self.end_previews();
    }

    /// Ends what is on because the app closes. Nobody stopped anything: a yes that was given stands, for
    /// the files that are left.
    pub fn close(&self) {
        for a in self.active.lock().unwrap_or_else(|p| p.into_inner()).values() {
            a.cancel.cancel();
        }
        self.device_runs().stop_all();
        self.end_previews();
    }

    fn end_previews(&self) {
        for a in self.previews.lock().unwrap_or_else(|p| p.into_inner()).values() {
            a.cancel.cancel();
        }
    }

    /// Live progress of a pair's preview: the step, and how many files were checked.
    pub fn preview_progress(&self, pair_id: &str) -> Option<Progress> {
        self.previews
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(pair_id)
            .map(|a| a.tracker.snapshot())
    }

    /// Saves a pair's options; every app saves through here. When they point the pair at other
    /// files, the store starts its sync state over and holds it for its preview
    /// (`Store::update_pair`); that move is refused while the pair runs, since the run would write
    /// the old files' state back after the reset. Under the lock a run takes before it reads its
    /// pair (`sync`), the save either finds the pair running or marks it as saving, which a run
    /// start refuses, so the two can't interleave. Returns whether the pair moved.
    pub fn update_pair(&self, pair: &Pair) -> Result<bool> {
        self.update_pair_guarded(pair, |_| Ok::<(), std::convert::Infallible>(()))
            .map_err(|e| match e {
                Guarded::Engine(e) => e,
                Guarded::Refused(never) => match never {},
            })
    }

    /// [`Engine::update_pair`] with `guard` run on the store under the same lock as the save, so a
    /// rule that reads the store (the pair rules' overlap check, `wasl-pairs`) can't be passed by
    /// two saves at once (#60). A guard that refuses saves nothing.
    pub fn update_pair_guarded<E>(
        &self,
        pair: &Pair,
        guard: impl FnOnce(&Store) -> std::result::Result<(), E>,
    ) -> std::result::Result<bool, Guarded<E>> {
        let reserved = {
            let running = self.active.lock().unwrap_or_else(|p| p.into_inner());
            let free = !running.contains_key(&pair.id);
            if free {
                *self
                    .saving
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .entry(pair.id.clone())
                    .or_default() += 1;
            }
            free.then_some(Saving {
                engine: self,
                pair_id: &pair.id,
            })
        };
        let s = self.store.lock();
        guard(&s).map_err(Guarded::Refused)?;
        let moves = s
            .get_pair(&pair.id)
            .map_err(EngineError::from)?
            .is_some_and(|before| wasl_store::repointed(&before, pair));
        if moves && reserved.is_none() {
            return Err(EngineError::PairSyncing {
                pair: pair.name.clone(),
            }
            .into());
        }
        // Checked under the same store lock as the save, so no changeset can open in between
        // (security review M1, #134).
        if moves && s.pair_has_agent_changes(&pair.id).map_err(EngineError::from)? {
            return Err(EngineError::Store(wasl_store::StoreError::AgentChangesPending).into());
        }
        if moves {
            // A preview of the old folders would show a plan that no longer applies.
            self.cancel_preview(&pair.id);
        }
        Ok(s.update_pair(pair).map_err(EngineError::from)?)
    }

    /// The pair's Drive folder and the folders above it, nearest first, as Drive has them now
    /// ([`Remote::folders_above`]).
    pub async fn drive_folders_above(&self, pair: &Pair) -> Result<Vec<String>> {
        let folder = pair.drive_folder_id.as_deref().unwrap_or("root");
        // The folder's place, not what is in it: a vault that is locked here has one too.
        let plain = Pair {
            vault_id: None,
            ..pair.clone()
        };
        Ok(self.env.remote(&plain)?.folders_above(folder).await?)
    }

    /// Stops a pair's preview; it ends with [`EngineError::Cancelled`].
    pub fn cancel_preview(&self, pair_id: &str) {
        if let Some(a) = self
            .previews
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(pair_id)
        {
            a.cancel.cancel();
        }
    }

    /// The user approved the stopped plan (or started from the preview): the next run goes ahead
    /// once (FR-F2, FR-F3).
    pub fn approve_once(&self, pair_id: &str) -> Result<()> {
        self.approve_stop(pair_id, None)
    }

    /// [`Engine::approve_once`] for the stop the person saw. If it is another one by now, nothing is
    /// approved.
    pub fn approve_stop(&self, pair_id: &str, stop_id: Option<&str>) -> Result<()> {
        let s = self.store.lock();
        if s.get_pair(pair_id)?.is_none() {
            return Err(EngineError::NotFound(format!("pair {pair_id}")));
        }
        match s.approve_shown(pair_id, stop_id)? {
            true => self.start_from_preview(&s, pair_id),
            false => Err(EngineError::said("refused.stop_changed", Default::default())),
        }
    }

    /// The person starts from the preview they saw: the yes is to what that would delete, and is kept with the
    /// start until a run has done it. What a dropped run left of an earlier one is over with. Without a new
    /// preview that stands, also when the app only tries the start again.
    pub fn start_from_preview(&self, s: &Store, pair_id: &str) -> Result<()> {
        let approved = s.get_pair(pair_id)?.is_some_and(|p| p.status.approve_once);
        // With a stop on the screen the yes is to that one.
        if approved
            && s.blocked_plan(pair_id)?.is_none()
            && let Some(seen) = s.previewed(pair_id)?
        {
            let seen: Vec<String> = seen.into_iter().collect();
            let question = serde_json::to_string(&None::<PlanSummary>).unwrap_or_default();
            s.keep_yes(pair_id, &seen, &question)?;
            s.forget_preview(pair_id)?;
        }
        Ok(())
    }

    /// The yes that waits for `pair_id`'s next run, with the files it is for.
    pub(crate) fn approval(&self, pair_id: &str) -> Result<Option<Approval>> {
        let s = self.store.lock();
        if !s.get_pair(pair_id)?.is_some_and(|p| p.status.approve_once) {
            return Ok(None);
        }
        if let Some((files, _)) = s.kept_yes(pair_id)? {
            return Ok(Some(Approval::Files(files)));
        }
        if s.device_holds(pair_id)?.shown.is_none() && s.blocked_plan(pair_id)?.is_some() {
            // Empty for a stop from an earlier release, which doesn't say what it is about.
            return Ok(Some(Approval::Files(s.drive_stop(pair_id)?)));
        }
        // Any yes that is left over is one to nothing that deletes a file.
        let first = s.get_pair(pair_id)?.is_some_and(|p| p.status.hold_for_preview);
        Ok(Some(match first {
            true => Approval::Files(HashSet::new()),
            false => Approval::Start,
        }))
    }

    /// A stop takes back the yes to deletions that no run has used up. Returns whether it was one that a
    /// dropped run left.
    fn take_yes_back(&self, s: &Store, pair_id: &str) -> Result<bool> {
        if let Some((keys, question)) = s.kept_yes(pair_id)? {
            if keys.is_empty() {
                // A start whose preview showed no deletion: there is nothing to take back.
                return Ok(false);
            }
            let st = s.get_pair(pair_id)?.map(|p| p.status).unwrap_or_default();
            let rest = Rest {
                keys: keys.into_iter().collect(),
                first: st.hold_for_preview.then_some(st.drive_waits),
                question: serde_json::from_str(&question).unwrap_or_default(),
            };
            self.ask_about(s, pair_id, &rest)?;
            return Ok(true);
        }
        if self.yes_to_deletions(s, pair_id)? {
            s.take_approval_back(pair_id)?;
        }
        Ok(false)
    }

    /// Whether a yes that no run has used up lets Drive's part of the folder delete files: one to the stop
    /// that is shown, or the start of a first sync. One whose preview is known is kept
    /// ([`Engine::start_from_preview`]).
    fn yes_to_deletions(&self, s: &Store, pair_id: &str) -> Result<bool> {
        let pair = s.get_pair(pair_id)?;
        let Some(pair) = pair.filter(|p| p.status.approve_once && p.route != wasl_core::Route::Devices)
        else {
            return Ok(false);
        };
        let stop = s.blocked_plan(pair_id)?.is_some() && s.device_holds(pair_id)?.shown.is_none();
        Ok(stop || pair.status.hold_for_preview)
    }

    /// What becomes of the person's yes when a run ends before it did all it was for. After a stop every
    /// part of it that is left is taken back, for Drive and for the devices, and the folder asks again. When
    /// the run was dropped, or the app closes, nobody took it back: it stands for what is left.
    fn settle_yes(&self, pair: &Pair, run_id: &str, active: &Active) {
        if let Err(e) = self.end_or_keep_yes(&pair.id, active) {
            self.log(run_id, EventLevel::Error, "ERROR", &e.to_string());
        }
    }

    fn end_or_keep_yes(&self, pair_id: &str, active: &Active) -> Result<()> {
        let agreed = active.agreed.lock().unwrap_or_else(|p| p.into_inner()).take();
        let s = self.store.lock();
        let rest = match agreed {
            Some(agreed) => self.rest_of(&s, pair_id, agreed)?,
            None => None,
        };
        // Read under the store's lock: a stop says so before it takes that lock, so it is either seen here
        // or finds what is kept below.
        if active.pressed.load(Ordering::SeqCst) {
            self.take_answers_back(&s, pair_id)?;
            return rest.map_or(Ok(()), |rest| self.ask_about(&s, pair_id, &rest));
        }
        let (Some(rest), Some(mut st)) = (rest, s.get_pair(pair_id)?.map(|p| p.status)) else {
            return Ok(());
        };
        st.approve_once = true;
        hold_again(&s, pair_id, &mut st, rest.first)?;
        s.set_pair_status(pair_id, &st)?;
        let question = serde_json::to_string(&rest.question).unwrap_or_default();
        s.keep_yes(pair_id, &rest.keys, &question)?;
        Ok(())
    }

    /// The devices' part of a yes ends with a stop as well.
    fn take_answers_back(&self, s: &Store, pair_id: &str) -> Result<()> {
        if s.take_answers_back(pair_id)?
            && let Some(pair) = s.get_pair(pair_id)?
        {
            crate::devices::settle_stop(s, &pair, &PlanSummary::default(), self.clock.now_ms())?;
        }
        Ok(())
    }

    /// The deletions the person agreed to that weren't made.
    fn undone(&self, s: &Store, pair_id: &str, agreed: &Agreed) -> Result<HashSet<String>> {
        let binned: HashSet<String> = s
            .bin_entries(Some(pair_id))?
            .into_iter()
            .filter(|b| b.entry.deleted_at >= agreed.since)
            .map(|b| b.entry.key)
            .collect();
        let mut left = HashSet::new();
        for key in agreed.deletes.iter().map(wasl_core::Action::key) {
            let done = binned.contains(key)
                || (agreed.known.contains(key) && s.baseline_entry(pair_id, key)?.is_none());
            if !done {
                left.insert(key.to_owned());
            }
        }
        Ok(left)
    }

    /// A run that failed on the way keeps no yes for what is left, and the devices part that comes after it
    /// has none either: used there, Drive would no longer ask about those files.
    fn end_yes(&self, pair_id: &str, active: &Active) -> Result<()> {
        let agreed = active.agreed.lock().unwrap_or_else(|p| p.into_inner()).take();
        let Some(agreed) = agreed else {
            return Ok(());
        };
        let s = self.store.lock();
        let left: Vec<String> = self.undone(&s, pair_id, &agreed)?.into_iter().collect();
        Ok(s.not_agreed_here(pair_id, &left)?)
    }

    /// The deletions the person agreed to that weren't made, and the question about them, however few they
    /// are. `None`: nothing is left to ask about.
    fn rest_of(&self, s: &Store, pair_id: &str, agreed: Agreed) -> Result<Option<Rest>> {
        use wasl_core::Action;
        let undone = self.undone(s, pair_id, &agreed)?;
        let mut counts = agreed.counts;
        let mut keys = Vec::new();
        for a in &agreed.deletes {
            let key = a.key();
            if undone.contains(key) {
                keys.push(key.to_owned());
                continue;
            }
            let (deletes, files) = match a {
                Action::DeleteLocal { is_dir: false, .. } => {
                    (&mut counts.delete_local_files, &mut counts.local_files)
                }
                Action::DeleteRemote { is_dir: false, .. } => {
                    (&mut counts.delete_remote_files, &mut counts.remote_files)
                }
                _ => continue,
            };
            for n in [deletes, files, &mut counts.baseline_files] {
                *n = n.saturating_sub(1);
            }
        }
        let guards = GuardConfig {
            first_merge_guard: false,
            ..agreed.guards.still_asking()
        };
        let question = wasl_core::guards::evaluate(&guards, &counts).map(|block| {
            let words =
                wasl_core::guards::held(&block, counts.delete_local_files, counts.delete_remote_files);
            let mut summary = PlanSummary {
                delete_local: counts.delete_local_files,
                delete_remote: counts.delete_remote_files,
                local_files: counts.local_files,
                remote_files: counts.remote_files,
                ..PlanSummary::default()
            };
            crate::devices::stopped_by(&mut summary, (block, words));
            summary
        });
        let first = agreed.first;
        let asks = !keys.is_empty() && (first.is_some() || question.is_some());
        Ok(asks.then_some(Rest {
            keys,
            first,
            question,
        }))
    }

    /// The question is there again, about the rest. A first sync also waits for its preview again: that is
    /// all there is to ask with while the guard is off, and turning it off is no answer.
    fn ask_about(&self, s: &Store, pair_id: &str, rest: &Rest) -> Result<()> {
        let Some(mut st) = s.get_pair(pair_id)?.map(|p| p.status) else {
            return Ok(());
        };
        st.approve_once = false;
        hold_again(s, pair_id, &mut st, rest.first)?;
        if let Some(summary) = &rest.question {
            let reason = summary.blocked_reason.clone().unwrap_or_default();
            let json = serde_json::to_string(summary).unwrap_or_default();
            s.put_blocked_plan(pair_id, &reason, &json, self.clock.now_ms())?;
            s.put_drive_stop(pair_id, &format!("{:?}", summary.blocked_kind), &rest.keys)?;
            s.change_device_holds(pair_id, |h| h.shown = None)?;
            st.pending_approval = true;
        }
        s.set_pair_status(pair_id, &st)?;
        Ok(())
    }

    /// Stores what stops Drive's part of a folder, and the files it is about, for the person. `used`: the
    /// run went by an approval, which is over with it.
    pub(crate) fn store_stop(&self, s: &Store, pair_id: &str, prepared: &Prepared, used: bool) -> Result<()> {
        let plan = &prepared.plan;
        let summary = &plan.summary;
        let reason = summary.blocked_reason.clone().unwrap_or_default();
        let before = s.shown_id(pair_id)?;
        s.put_blocked_plan(
            pair_id,
            &reason,
            &serde_json::to_string(summary).unwrap_or_default(),
            self.clock.now_ms(),
        )?;
        if let Some(id) = &before {
            s.set_stop_id(pair_id, id)?;
        }
        let going: Vec<String> = plan
            .actions
            .iter()
            .filter(|a| a.is_delete())
            .map(|a| a.key().to_owned())
            .collect();
        s.end_drive_stop(pair_id, prepared.settles(), prepared.back())?;
        // Asked about now, so the devices wait for the answer too.
        s.ask_again_here(pair_id, &going)?;
        let same = s.put_drive_stop(pair_id, &format!("{:?}", summary.blocked_kind), &going)?;
        s.change_device_holds(pair_id, |h| h.shown = None)?;
        let mut st = s.get_pair(pair_id)?.map(|p| p.status).unwrap_or_default();
        st.pending_approval = true;
        if used {
            // The start from the preview was this run: the next yes is to the stop.
            s.forget_preview(pair_id)?;
        }
        // A yes given while this was found out was for the stop before.
        st.approve_once &= same && !used;
        s.set_pair_status(pair_id, &st)?;
        Ok(())
    }

    pub(crate) fn pair(&self, pair_id: &str) -> Result<Pair> {
        self.store
            .lock()
            .get_pair(pair_id)?
            .ok_or_else(|| EngineError::NotFound(format!("pair {pair_id}")))
    }

    /// The pair of a bin entry, also after it was removed ([`wasl_store::Store::bin_pair`]).
    pub(crate) fn bin_pair(&self, pair_id: &str) -> Result<Pair> {
        self.store
            .lock()
            .bin_pair(pair_id)?
            .ok_or_else(|| EngineError::NotFound(format!("pair {pair_id}")))
    }

    /// Lists a preview of the pair while it is made: [`Engine::preview_progress`] reports its step
    /// and [`Engine::cancel_preview`] stops it. It is forgotten, and stopped, when dropped.
    pub fn watch_preview(&self, pair_id: &str) -> PreviewGuard<'_> {
        // No listener: a preview's progress must not read as a running sync.
        let watch = PreviewWatch::new(pair_id, Arc::new(CancelToken::default()), None);
        // A newer preview of the pair is the one reported; an earlier one still running (another
        // window, the CLI) carries on unreported.
        self.previews
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(pair_id.to_owned(), watch.0.clone());
        PreviewGuard {
            engine: self,
            pair_id: pair_id.to_owned(),
            watch,
        }
    }

    /// Plans without changing anything. Guards are evaluated as a scheduled run would. While it
    /// runs, [`Engine::preview_progress`] reports its step; dropping it stops its work.
    pub async fn preview(&self, pair_id: &str) -> Result<Preview> {
        let guard = self.watch_preview(pair_id);
        // Read after the preview is listed: a folder change saved from here on cancels it
        // (`update_pair`), and one saved before is what it reads.
        let pair = self.pair(pair_id)?;
        let (tracker, cancel) = (&guard.watch().0.tracker, &guard.watch().0.cancel);
        // Like a run's Stop: ends the preview whatever step it is in (a Drive listing never looks
        // at the flag).
        let p = tokio::select! {
            r = self.prepare(&pair, self.approval(pair_id)?, tracker, cancel, false) => r?,
            () = cancel.cancelled() => return Err(EngineError::Cancelled),
        };
        let deleted = p.plan.actions.iter().filter(|a| a.is_delete());
        let deleted: HashSet<String> = deleted.map(|a| a.key().to_owned()).collect();
        self.store.lock().note_preview(pair_id, &deleted)?;
        let mut sizes = HashMap::new();
        for a in &p.plan.actions {
            let k = a.key();
            let size = match a {
                wasl_core::Action::DeleteLocal { is_dir: false, .. } => p.input.local.get(k).map(|l| l.size),
                wasl_core::Action::DeleteRemote { is_dir: false, .. } => {
                    p.input.remote.get(k).and_then(|r| r.size)
                }
                wasl_core::Action::Skip { .. } => p
                    .input
                    .local
                    .get(k)
                    .map(|l| l.size)
                    .or_else(|| p.input.remote.get(k).and_then(|r| r.size)),
                _ => None,
            };
            if let Some(s) = size {
                sizes.insert(k.to_owned(), s);
            }
        }
        let gone = p.vanished.iter().map(|(key, m)| {
            let name = wasl_core::paths::name_of(key);
            Note::new("error.file_gone", Values::default().file(name), m.clone())
        });
        let (notes, note_words) = gone.chain(p.notes).map(|n| (n.text, n.words)).unzip();
        let mut reason_words: Vec<ReasonWords> = Vec::new();
        let mut seen: HashSet<PlanReason> = HashSet::new();
        for reason in p.plan.actions.iter().filter_map(wasl_core::Action::why) {
            if seen.insert(reason) {
                reason_words.push(ReasonWords {
                    reason,
                    words: reason.words(Lang::En),
                });
            }
        }
        Ok(Preview {
            plan: p.plan,
            notes,
            infos: p.infos,
            sizes,
            note_words,
            reason_words,
        })
    }

    /// Runs a pair once.
    pub async fn sync(&self, pair_id: &str, trigger: Trigger) -> RunOutcome {
        let skipped = |message: &str, blocker: Option<Blocker>| RunOutcome {
            run_id: String::new(),
            status: RunStatus::Skipped,
            message: Some(message.to_owned()),
            summary: None,
            error_kind: None,
            blocker,
        };
        // Take the pair's place before reading it: a folder change checks and commits under the
        // same lock (`update_pair`), so either it lands first and this run reads the moved pair
        // (held for its preview), or this run holds the place and the change is refused until it
        // ends. Reading first let a run sync the old folder and then clear the new hold (#94).
        // The pair's lock comes first: a device run of the same pair holds it too, and the two
        // never overlap. A sync the person pressed reports "already syncing" rather than wait.
        let Some(_pair_lock) = self.pair_locks.try_acquire(pair_id) else {
            return skipped(ALREADY_RUNNING, None);
        };
        let run_id = new_id(self.clock.as_ref());
        let active = Arc::new(Active {
            cancel: Arc::new(CancelToken::default()),
            tracker: Arc::new(Tracker::new(pair_id, &run_id, self.listener.clone())),
            agreed: Mutex::default(),
            pressed: AtomicBool::new(false),
        });
        {
            let mut map = self.active.lock().unwrap_or_else(|p| p.into_inner());
            if map.contains_key(pair_id) {
                return skipped(ALREADY_RUNNING, None);
            }
            if self
                .saving
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .contains_key(pair_id)
            {
                return skipped(SAVING_MESSAGE, None);
            }
            map.insert(pair_id.to_owned(), active.clone());
        }
        let _slot = Slot {
            engine: self,
            pair_id,
            active: &active,
        };
        let mut pair = match self.pair(pair_id) {
            Ok(p) => p,
            Err(e) => return skipped(&e.to_string(), None),
        };
        if !pair.enabled {
            return skipped("Turned off", None);
        }
        if pair.paused && !trigger.manual() {
            return skipped(pair.pause_reason.as_deref().unwrap_or("Paused"), None);
        }
        if let Some(b) = blocker(&pair.conditions, &self.env.device_state(), trigger.manual()) {
            self.look_if_back(&pair).await;
            return skipped(CONDITIONS_MESSAGE, Some(b));
        }
        if trigger != Trigger::Preview {
            // Whatever a preview showed, this run doesn't start from it, but for a folder whose first sync
            // was started by a yes. With a stop the yes is to that.
            let s = self.store.lock();
            let stopped = !matches!(s.blocked_plan(pair_id), Ok(None));
            if (stopped || !pair.status.hold_for_preview)
                && let Err(e) = s.forget_preview(pair_id)
            {
                return skipped(&e.to_string(), None);
            }
        }
        if trigger == Trigger::Preview && !pair.status.approve_once {
            // Starting from the preview is the approval the first sync waits for.
            // Only the approval is written: the rest of the status is not this copy's to write.
            pair.status.approve_once = true;
            if let Err(e) = self.store.lock().set_approve_once(pair_id) {
                return skipped(&e.to_string(), None);
            }
        }
        if trigger == Trigger::Preview
            && let Err(e) = self.start_from_preview(&self.store.lock(), pair_id)
        {
            return skipped(&e.to_string(), None);
        }
        if pair.status.hold_for_preview && !pair.status.approve_once {
            return skipped(HOLD_MESSAGE, None);
        }

        let mut guard = RunGuard {
            engine: self,
            pair: &pair,
            run_id: &run_id,
            active: &active,
            finished: false,
        };
        let outcome = self.run(&pair, &run_id, trigger, &active).await;
        guard.finished = true;
        outcome
    }

    async fn run(&self, pair: &Pair, run_id: &str, trigger: Trigger, active: &Arc<Active>) -> RunOutcome {
        let started = self.clock.now_ms();
        if let Err(e) = self
            .store
            .lock()
            .start_run(run_id, &pair.id, trigger.as_str(), started)
        {
            return RunOutcome {
                run_id: String::new(),
                status: RunStatus::Failed,
                message: Some(e.to_string()),
                summary: None,
                error_kind: Some(ErrorKind::Io),
                blocker: None,
            };
        }

        // The watchdog abandons a run whose progress has not moved for the stall limit (FR-B4).
        let stalled = Arc::new(AtomicBool::new(false));
        let watchdog = {
            let tracker = active.tracker.clone();
            let cancel = active.cancel.clone();
            let stalled = stalled.clone();
            let (tick, limit) = (self.config.watchdog_tick, self.config.stall_limit);
            AbortOnDrop(tokio::spawn(async move {
                let mut last = tracker.ticks.load(Ordering::Relaxed);
                let mut quiet = Duration::ZERO;
                loop {
                    tokio::time::sleep(tick).await;
                    let now = tracker.ticks.load(Ordering::Relaxed);
                    if now != last {
                        last = now;
                        quiet = Duration::ZERO;
                        continue;
                    }
                    quiet += tick;
                    if quiet >= limit {
                        stalled.store(true, Ordering::SeqCst);
                        cancel.cancel();
                        return;
                    }
                }
            }))
        };

        // Stop, Pause and the watchdog end the run whatever step it is in: a step that never looks
        // at the flag (a Drive call stuck past its timeouts) is dropped, and with it the request
        // (E2E 2026-10: a phone run stayed "Syncing" for 40 minutes). Nothing is lost: each file is
        // recorded as it finishes, as when the process is killed.
        let stop = active.cancel.clone();
        let inner = async {
            tokio::select! {
                r = self.run_inner(pair, run_id, active) => r,
                () = stop.cancelled() => Err(EngineError::Cancelled),
            }
        };
        let (status, message, summary, kind, stats) = match inner.await {
            Ok(r) => r,
            Err(EngineError::Cancelled) if stalled.load(Ordering::SeqCst) => (
                RunStatus::Failed,
                Some(STALLED.to_owned()),
                None,
                Some(ErrorKind::Network),
                RunStats::default(),
            ),
            Err(EngineError::Cancelled) => (
                RunStatus::Cancelled,
                Some(STOPPED.to_owned()),
                None,
                None,
                RunStats::default(),
            ),
            Err(e) => {
                let kind = e.kind();
                self.log(run_id, EventLevel::Error, "ERROR", &e.to_string());
                if kind == ErrorKind::Auth
                    && let Some(a) = &pair.account_id
                {
                    let _ = self.store.lock().set_account_auth_error(a, Some(&e.to_string()));
                }
                (
                    RunStatus::Failed,
                    Some(e.to_string()),
                    None,
                    Some(kind),
                    RunStats::default(),
                )
            }
        };
        drop(watchdog);
        if status == RunStatus::Cancelled && !stalled.load(Ordering::SeqCst) {
            self.settle_yes(pair, run_id, active);
        } else if status != RunStatus::Success
            && let Err(e) = self.end_yes(&pair.id, active)
        {
            self.log(run_id, EventLevel::Error, "ERROR", &e.to_string());
        }
        let (status, message, kind) = if stalled.load(Ordering::SeqCst) && status == RunStatus::Cancelled {
            (
                RunStatus::Failed,
                Some(STALLED.to_owned()),
                Some(ErrorKind::Network),
            )
        } else {
            (status, message, kind)
        };
        self.close_run(pair, run_id, status, message.as_deref(), kind, &stats);
        RunOutcome {
            run_id: run_id.to_owned(),
            status,
            message,
            summary,
            error_kind: kind,
            blocker: None,
        }
    }

    #[allow(clippy::type_complexity)]
    async fn run_inner(
        &self,
        pair: &Pair,
        run_id: &str,
        active: &Arc<Active>,
    ) -> Result<(
        RunStatus,
        Option<String>,
        Option<PlanSummary>,
        Option<ErrorKind>,
        RunStats,
    )> {
        let approval = self.approval(&pair.id)?;
        let approve = approval.is_some();
        let prepared = self
            .prepare(pair, approval.clone(), &active.tracker, &active.cancel, true)
            .await?;
        let summary = prepared.plan.summary.clone();
        for (key, message) in &prepared.vanished {
            self.log_item(run_id, EventLevel::Warn, crate::error::FILE_GONE, key, message);
        }
        for n in &prepared.notes {
            self.log_note(run_id, n);
        }
        // Not problems: kept out of the Problems list.
        for n in &prepared.infos {
            self.log(run_id, EventLevel::Info, "INFO", n);
        }

        if prepared.plan.blocked {
            let reason = summary
                .blocked_reason
                .clone()
                .unwrap_or_else(|| "Stopped to ask before a risky change".into());
            self.store_stop(&self.store.lock(), &pair.id, &prepared, approve)?;
            self.log(run_id, EventLevel::Warn, "BLOCKED", &reason);
            return Ok((
                RunStatus::Blocked,
                Some(reason),
                Some(summary),
                None,
                RunStats {
                    renamed: prepared.renamed,
                    ..RunStats::default()
                },
            ));
        }
        {
            // The plan may run: an approval is used up, and a stop that no longer applies clears itself.
            let s = self.store.lock();
            if matches!(approval, Some(Approval::Files(_)))
                && let Some(before) = s.get_pair(&pair.id)?.map(|p| p.status)
            {
                let agreed = prepared.agreed(guard_config(&s, pair)?, &before, self.clock.now_ms());
                let asked = agreed.first.is_some()
                    || s.kept_yes(&pair.id)?.is_some()
                    || s.blocked_plan(&pair.id)?.is_some()
                    || wasl_core::guards::evaluate(&agreed.guards, &agreed.counts).is_some();
                if asked && !agreed.deletes.is_empty() {
                    *active.agreed.lock().unwrap_or_else(|p| p.into_inner()) = Some(agreed);
                }
            }
            let shown = approval.and_then(Approval::files).unwrap_or_default();
            s.forget_preview(&pair.id)?;
            s.end_drive_stop(&pair.id, prepared.settles(), prepared.back())?;
            if let Some(mut st) = s.get_pair(&pair.id)?.map(|p| p.status)
                && (st.approve_once || st.pending_approval || st.hold_for_preview)
            {
                let starts = st.hold_for_preview;
                st.approve_once = false;
                st.pending_approval = false;
                st.hold_for_preview = false;
                s.set_pair_status(&pair.id, &st)?;
                if starts && pair.route == wasl_core::Route::DriveAndDevices {
                    // The other devices wait for it, also when it is empty here.
                    s.note_news(&pair.id)?;
                }
                s.delete_blocked_plan(&pair.id)?;
                // What another device wants deleted here still waits for its answer. What is gone from
                // here is judged again by the devices part.
                s.change_device_holds(&pair.id, |h| {
                    h.shown = None;
                    h.here = None;
                })?;
                crate::devices::settle_stop(&s, pair, &PlanSummary::default(), self.clock.now_ms())?;
            }
            if approve && pair.route == wasl_core::Route::DriveAndDevices && !shown.is_empty() {
                // The devices' part of this run asks nothing about the same files.
                let agreed: Vec<String> = prepared
                    .plan
                    .actions
                    .iter()
                    .filter(|a| {
                        matches!(
                            a,
                            wasl_core::Action::DeleteLocal { is_dir: false, .. }
                                | wasl_core::Action::DeleteRemote { is_dir: false, .. }
                        )
                    })
                    .map(|a| a.key().to_owned())
                    .filter(|k| shown.contains(k))
                    .collect();
                if !agreed.is_empty() {
                    s.agreed_with_drive(&pair.id, &agreed)?;
                }
            }
        }

        let concurrency = self
            .store
            .lock()
            .setting("concurrency")?
            .and_then(|v| v.parse().ok())
            .unwrap_or(self.config.concurrency);
        let device_name = self.device_name()?;
        let apply = Apply::new(
            self.store.clone(),
            prepared.local.clone(),
            self.clock.clone(),
            pair,
        )
        .expecting(prepared.input.local.values());
        #[cfg(any(test, feature = "test-support"))]
        let apply = apply.with_fault(self.fault.clone());
        // A folder replaced on Drive by another of its name: the one that is there now is the one to
        // ask about if a later listing lacks it.
        for (key, r) in prepared.input.remote.iter().filter(|(_, r)| r.is_dir) {
            if let Some(b) = prepared.input.baseline.get(key)
                && b.is_dir
                // Still listed elsewhere, the old one tells where the files of this folder went.
                && b.remote_id.as_ref().is_some_and(|id| *id != r.id && !prepared.listed.contains_key(id))
            {
                let b = wasl_core::BaselineEntry {
                    remote_id: Some(r.id.clone()),
                    ..b.clone()
                };
                self.store.lock().put_baseline(&pair.id, &b)?;
            }
        }
        let missing = Missing::new(
            &prepared.plan,
            &prepared.input.baseline,
            &prepared.input.remote,
            prepared.listed,
            prepared.remote_ids.get("").map_or("", String::as_str),
        );
        let exec = Arc::new(Executor {
            pair: pair.clone(),
            run_id: run_id.to_owned(),
            store: self.store.clone(),
            local: prepared.local,
            remote: prepared.remote,
            remote_ids: Mutex::new(prepared.remote_ids),
            hashes: prepared.hashes,
            copies: prepared.copies,
            concurrency,
            first_beside_devices: self.store.lock().first_drive_sync(&pair.id)?,
            device_name,
            clock: self.clock.clone(),
            tracker: active.tracker.clone(),
            cancel: active.cancel.clone(),
            stats: Mutex::new(RunStats::default()),
            events: Mutex::new(Vec::new()),
            fatal: Mutex::new(None),
            first_error: Mutex::new(None),
            incoming: Mutex::new(HashMap::new()),
            shared_names: Mutex::new(HashMap::new()),
            old_exports: Mutex::new(HashMap::new()),
            replaced: Mutex::new(Vec::new()),
            missing,
            several: Default::default(),
            apply,
        });
        exec.execute(&prepared.plan).await;
        let mut replaced = std::mem::take(&mut *exec.lock(&exec.replaced));
        if !replaced.is_empty() {
            own_files_first(&mut replaced, |_| false);
            let note = wasl_proto::exports_replaced_note(&replaced);
            self.log_note_at(run_id, EventLevel::Info, &note);
        }
        active.tracker.update(|p| p.phase = Phase::Finishing);
        if active.cancel.is_cancelled() {
            return Err(EngineError::Cancelled);
        }
        let mut stats = exec.stats.lock().unwrap_or_else(|p| p.into_inner()).clone();
        stats.ignored = prepared.ignored;
        stats.renamed = prepared.renamed;
        // Files the planner couldn't read count as items that couldn't sync.
        stats.errors = stats
            .errors
            .saturating_add(u32::try_from(prepared.unreadable.len()).unwrap_or(u32::MAX));
        let fatal = exec.fatal.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(f) = fatal {
            let kind = f.kind();
            if kind == ErrorKind::Auth
                && let Some(a) = &pair.account_id
            {
                self.store
                    .lock()
                    .set_account_auth_error(a, Some(&f.to_string()))?;
            }
            if kind == ErrorKind::Quota {
                self.store
                    .lock()
                    .set_paused(&pair.id, true, Some(DRIVE_FULL_PAUSE))?;
            }
            return Ok((
                RunStatus::Failed,
                Some(f.to_string()),
                Some(summary),
                Some(kind),
                stats,
            ));
        }
        if stats.errors > 0 {
            // The first failure itself, so the result says what went wrong and what to do.
            let first = exec
                .first_error
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take()
                .or_else(|| prepared.unreadable.first().cloned())
                .unwrap_or_default();
            return Ok((
                RunStatus::Partial,
                Some(wasl_proto::words::partial_message(stats.errors as u64, &first)),
                Some(summary),
                Some(ErrorKind::Other),
                stats,
            ));
        }
        if let Some(a) = &pair.account_id {
            // Drive answered, so an earlier "sign in again" was a passing problem.
            self.store.lock().set_account_auth_error(a, None)?;
        }
        self.store.lock().end_first_drive_sync(&pair.id)?;
        Ok((RunStatus::Success, None, Some(summary), None, stats))
    }

    fn log(&self, run_id: &str, level: EventLevel, action: &str, message: &str) {
        let e = RunEvent {
            at: self.clock.now_ms(),
            level,
            action: action.to_owned(),
            key: None,
            message: message.to_owned(),
            detail: None,
            bytes: 0,
            words: None,
            from_device: None,
            moved_from: None,
        };
        let _ = self.store.lock().append_events(run_id, &[e]);
    }

    /// [`Self::log`] for a note, with the names it lists.
    pub(crate) fn log_note(&self, run_id: &str, note: &Note) {
        self.log_note_at(run_id, EventLevel::Warn, note);
    }

    fn log_note_at(&self, run_id: &str, level: EventLevel, note: &Note) {
        let e = RunEvent {
            at: self.clock.now_ms(),
            level,
            action: "INFO".to_owned(),
            key: None,
            message: note.text.clone(),
            detail: note.words.details.clone(),
            bytes: 0,
            words: None,
            from_device: None,
            moved_from: None,
        };
        let _ = self.store.lock().append_events(run_id, &[e]);
    }

    /// [`Self::log`] for one item, by its key.
    fn log_item(&self, run_id: &str, level: EventLevel, action: &str, key: &str, message: &str) {
        let e = RunEvent {
            at: self.clock.now_ms(),
            level,
            action: action.to_owned(),
            key: Some(key.to_owned()),
            message: message.to_owned(),
            detail: None,
            bytes: 0,
            words: None,
            from_device: None,
            moved_from: None,
        };
        let _ = self.store.lock().append_events(run_id, &[e]);
    }

    fn close_run(
        &self,
        pair: &Pair,
        run_id: &str,
        status: RunStatus,
        message: Option<&str>,
        kind: Option<ErrorKind>,
        stats: &RunStats,
    ) {
        let now = self.clock.now_ms();
        let s = self.store.lock();
        // The kind is what a failed run's history words are made from (issue #57).
        let failure = kind.filter(|_| status == RunStatus::Failed);
        let _ = s.finish_run_with_kind(run_id, status, stats, message, failure, now);
        let Ok(Some(current)) = s.get_pair(&pair.id) else {
            return;
        };
        // There is room again (a full Drive ends a run as failed, never as partial): the pause was
        // the engine's own, so the engine ends it.
        if matches!(status, RunStatus::Success | RunStatus::Partial)
            && current.paused
            && current.pause_reason.as_deref() == Some(DRIVE_FULL_PAUSE)
        {
            let _ = s.set_paused(&pair.id, false, None);
        }
        let mut st = current.status;
        let failed_before = st.last_status == Some(RunStatus::Failed);
        st.last_run_at = Some(now);
        st.last_status = Some(status);
        match status {
            RunStatus::Success => {
                st.last_success_at = Some(now);
                st.last_error = None;
                st.last_error_kind = None;
                st.consecutive_failures = 0;
            }
            RunStatus::Failed => {
                let new_kind = kind.unwrap_or(ErrorKind::Other);
                // The count is of failures in a row for the same sort of reason: tries used up by a
                // lasting failure (a folder that was missing for days) are not tries a passing
                // failure has used (`wasl_proto::retry`).
                let same_sort = failed_before
                    && st
                        .last_error_kind
                        .is_some_and(|k| k.transient() == new_kind.transient());
                st.last_error = message.map(str::to_owned);
                st.last_error_kind = Some(new_kind);
                st.consecutive_failures = if same_sort {
                    st.consecutive_failures.saturating_add(1)
                } else {
                    1
                };
            }
            // Drive answered and the run finished: it is not a failure in a row (the retry policy
            // counts only those, `wasl_proto::retry`); the items that failed wait for the next sync.
            RunStatus::Partial => {
                st.last_error = message.map(str::to_owned);
                st.last_error_kind = kind.or(Some(ErrorKind::Other));
                st.consecutive_failures = 0;
            }
            _ => {}
        }
        let _ = s.set_pair_status(&pair.id, &st);
    }

    /// Lists Drive, scans the device and plans (port of `SyncEngine.prepare`).
    pub(crate) async fn prepare(
        &self,
        pair: &Pair,
        approval: Option<Approval>,
        tracker: &Arc<Tracker>,
        cancel: &Arc<CancelToken>,
        follow_renames: bool,
    ) -> Result<Prepared> {
        let only_started = matches!(approval, Some(Approval::Start));
        let approve = approval.is_some() && !only_started;
        let local = self.env.local_fs(pair)?;
        let remote = self.env.remote(pair)?;
        let mut notes = Vec::new();
        let mut infos = Vec::new();
        let root_id = pair.drive_folder_id.clone().ok_or_else(|| {
            EngineError::NotFound("This pair has no Drive folder. Edit the pair and choose one.".into())
        })?;

        let started = std::time::Instant::now();
        tracker.update(|p| p.phase = Phase::ListingRemote);
        let gone = |_| {
            EngineError::NotFound(format!(
                "The Drive folder for this pair no longer exists ({}). Edit the pair and choose a folder.",
                pair.remote_path
            ))
        };
        match remote.prepare(&root_id, pair.drive_id.as_deref()).await {
            Err(wasl_drive::DriveError::NotFound(m)) => return Err(gone(m)),
            other => other?,
        }
        let mut listing = match remote.list_subtree(&root_id, pair.drive_id.as_deref()).await {
            Err(wasl_drive::DriveError::NotFound(_)) => {
                return Err(EngineError::NotFound(format!(
                    "The Drive folder for this pair no longer exists ({}). Edit the pair and choose a folder.",
                    pair.remote_path
                )));
            }
            other => other?,
        };
        let with_devices = pair.route == wasl_core::Route::DriveAndDevices;
        if with_devices && !listing.duplicates.is_empty() && remote.plaintext_hashes() {
            let synced = self.store.lock().load_baseline(&pair.id)?;
            beside_devices::list_the_folder_that_counts(
                remote.as_ref(),
                &root_id,
                pair.drive_id.as_deref(),
                &synced,
                &mut listing,
            )
            .await?;
        }
        // Same-named items (exactly) in one Drive folder: the newest syncs, the rest are reported.
        // Names that differ only in case or accents are clashes instead (docs/adr/0004).
        let listed_keys: std::collections::HashSet<&str> =
            listing.entries.iter().map(|e| e.key.as_str()).collect();
        let (exact_dups, mut drive_clashes): (Vec<String>, Vec<String>) = listing
            .duplicates
            .iter()
            .cloned()
            .partition(|d| listed_keys.contains(d.as_str()));
        // Unless a file synced in such a folder isn't in the listed one: it may be in the one left out,
        // and would read as deleted on Drive. The folder waits, as a clash does.
        // A pair that never deletes keeps going: nothing here is lost by it.
        let deletes = match pair.method {
            wasl_core::SyncMode::TwoWay => pair.propagate_deletions,
            wasl_core::SyncMode::UploadMirror | wasl_core::SyncMode::DownloadMirror => true,
            _ => false,
        };
        let synced = if deletes && !exact_dups.is_empty() {
            self.store.lock().load_baseline(&pair.id)?
        } else {
            BTreeMap::new()
        };
        // The ignore rules are known after the scan; until then every synced file counts.
        let mut waiting = drive_clashes.clone();
        waiting.extend(split_unsure(&exact_dups, &synced, &listing.entries, |_, _| true).folders);
        let look_from = {
            let mut from = self.looks_from.lock().unwrap_or_else(|p| p.into_inner());
            let next = from
                .entry(pair.id.clone())
                .or_insert_with(|| usize::try_from(self.clock.now_ms() / 1000).unwrap_or(0));
            let now = *next;
            *next = next.wrapping_add(LOOKED_INTO);
            now
        };
        let mut left_out = LeftOut::for_missing(
            remote.as_ref(),
            &root_id,
            pair.drive_id.as_deref(),
            &listing,
            &exact_dups,
            &synced,
            look_from,
        )
        .await?;
        waiting.extend(
            left_out
                .moved_into(&synced, |_, _| true)
                .into_iter()
                .map(|(place, _)| place),
        );
        if !listing.shortcuts.is_empty() {
            infos.push(format!(
                "Drive shortcuts aren't synced ({}). To sync what one points to, pair that folder itself: {}",
                listing.shortcuts.len(),
                listing
                    .shortcuts
                    .iter()
                    .take(5)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }

        let mut renamed = 0;
        if follow_renames {
            let (said, moved) = self
                .follow_drive_renames(pair, &local, &listing.entries, &waiting)
                .await?;
            infos.extend(said);
            renamed = moved;
        }
        let name_rules = local.name_rules();
        let baseline = self.store.lock().load_baseline(&pair.id)?;
        let mut local_rel_by_key: BTreeMap<String, String> = baseline
            .iter()
            .map(|(k, b)| (k.clone(), b.local_rel.clone()))
            .collect();
        let mut key_by_local_rel: HashMap<String, String> = baseline
            .iter()
            .map(|(k, b)| (b.local_rel.clone(), k.clone()))
            .collect();
        let remote_by_key: BTreeMap<String, RemoteEntry> = listing
            .entries
            .iter()
            .map(|e| (e.key.clone(), e.clone()))
            .collect();
        let mut base_input = PlanInput {
            baseline: baseline.clone(),
            local_rel_by_key: local_rel_by_key.clone(),
            ..PlanInput::default()
        };
        let mut key_by_mapped_rel: HashMap<String, String> = HashMap::new();
        for k in remote_by_key.keys() {
            let rel = mapped_local_rel_with(k, &base_input, name_rules);
            if &rel != k {
                key_by_mapped_rel.insert(rel, k.clone());
            }
        }
        // Canonical keys: the baseline's mapping first, then a Drive name that maps to this local
        // name, else the local name itself.
        let keys_with = |a: HashMap<String, String>| {
            let b = key_by_mapped_rel.clone();
            move |rel: &str| {
                a.get(rel)
                    .or_else(|| b.get(rel))
                    .cloned()
                    .unwrap_or_else(|| rel.to_owned())
            }
        };
        let key_of = keys_with(key_by_local_rel.clone());

        let mut listed_ids: HashMap<String, usize> = HashMap::new();
        for e in &listing.entries {
            *listed_ids.entry(e.id.clone()).or_default() += 1;
            if let Some(folder) = &e.parent_id {
                listed_ids.entry(folder.clone()).or_default();
            }
        }
        let listed = started.elapsed();
        tracker.update(|p| p.phase = Phase::ScanningLocal);
        let builder = rules_builder(pair);
        let scan = {
            let fs = local.clone();
            let key_of = key_of.clone();
            let cancel = cancel.clone();
            tokio::task::spawn_blocking(move || {
                // A listing that fails because the pair's own folder isn't there is the folder
                // missing, said by the type (`FolderGone`), not a file the scan could not read.
                wasl_fs::scan(fs.as_ref(), builder, &key_of, || cancel.is_cancelled()).map_err(|e| {
                    if e.kind() == std::io::ErrorKind::NotFound {
                        crate::support::root_gone(fs.as_ref()).unwrap_or(e)
                    } else {
                        e
                    }
                })
            })
            .await
            .map_err(|e| EngineError::Other(e.to_string()))??
        };
        if !scan.unreadable.is_empty() {
            let text = format!(
                "Couldn't read {} folder(s) on the device, so nothing in them changed this time. Check that Wasl still has access to the pair's folder (Edit pair, then choose the folder again) and that nothing else is locking them: {}",
                scan.unreadable.len(),
                scan.unreadable
                    .iter()
                    .take(5)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            notes.push(Note::about("note.folders_unreadable", &scan.unreadable, text));
        }

        let mut baseline = baseline;
        let hashes = self.hash_memo(&pair.id);
        let to_look_at = |b: &wasl_core::BaselineEntry| b.export_mime.is_some() || own_exports::is_marked(b);
        let (exports, still_here) = if baseline.values().any(to_look_at) {
            let (fs, hashes, rows, seen, there) = (
                local.clone(),
                hashes.clone(),
                baseline.clone(),
                scan.entries.clone(),
                remote_by_key.clone(),
            );
            let on = pair.docs_export && pair.method.downloads();
            let binned: HashMap<String, i64> = if rows.values().any(own_exports::is_marked) {
                let bin = self.store.lock().bin_entries(Some(&pair.id))?;
                let mut newest = HashMap::new();
                for b in bin.into_iter().map(|b| b.entry) {
                    if b.side == wasl_store::BinSide::Local && b.reason == "DELETED" {
                        let at = newest.entry(b.key).or_insert(b.deleted_at);
                        *at = b.deleted_at.max(*at);
                    }
                }
                newest
            } else {
                HashMap::new()
            };
            tokio::task::spawn_blocking(move || {
                (
                    own_exports::look(&fs, &hashes, &rows, &seen, &there, on),
                    own_exports::still_here(&fs, &hashes, &rows, &seen, &there, &binned),
                )
            })
            .await
            .map_err(|e| EngineError::Other(e.to_string()))?
        } else {
            Default::default()
        };
        for row in exports.finished.into_iter().chain(still_here) {
            if follow_renames {
                self.store.lock().put_baseline(&pair.id, &row)?;
            }
            baseline.insert(row.key.clone(), row);
        }
        for key in &exports.own {
            if follow_renames {
                self.store.lock().remove_baseline(&pair.id, key)?;
            }
            baseline.remove(key);
            local_rel_by_key.remove(key);
            key_by_local_rel.retain(|_, k| k != key);
        }
        base_input.baseline = baseline.clone();
        base_input.local_rel_by_key = local_rel_by_key.clone();
        if pair.docs_export && pair.method.downloads() {
            let moved = own_exports::moved(
                &base_input,
                &remote_by_key,
                &scan.entries,
                pair.docs_format == wasl_core::DocsFormat::Pdf,
                name_rules,
                |k| ignored_or_under(&scan.rules, k) || exports.unread.iter().any(|(u, ..)| u == k),
            );
            for (old, row) in moved {
                if follow_renames {
                    let mut s = self.store.lock();
                    s.put_baseline(&pair.id, &row)?;
                    s.remove_baseline(&pair.id, &old)?;
                }
                baseline.remove(&old);
                local_rel_by_key.remove(&old);
                key_by_local_rel.insert(row.local_rel.clone(), row.key.clone());
                local_rel_by_key.insert(row.key.clone(), row.local_rel.clone());
                baseline.insert(row.key.clone(), row);
            }
            base_input.baseline = baseline.clone();
            base_input.local_rel_by_key = local_rel_by_key.clone();
        }
        let key_of = keys_with(key_by_local_rel.clone());
        if !(pair.docs_export && pair.method.downloads()) && !exports.edited.is_empty() {
            // A pair that exports says what becomes of each in the plan.
            let text = format!(
                "{} file(s) on this device weren't synced: they are where Wasl saved copies of Google files, and hold something else now. They stay here as they are. If one is a file of your own, give it another name and it syncs: {}",
                exports.edited.len(),
                exports
                    .edited
                    .iter()
                    .take(5)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            let note = Note::about("note.google_copy_changed_here", &exports.edited, text);
            notes.push(note.naming_all(&exports.edited));
        }
        // Exports another device brought: their key by their name here.
        let mut brought: HashMap<String, String> = HashMap::new();
        if with_devices && remote_by_key.values().any(|r| r.google_mime.is_some()) {
            let trees = PlanInput {
                remote: remote_by_key.clone(),
                ..base_input.clone()
            };
            let rows = beside_devices::exports_brought(
                remote.as_ref(),
                &trees,
                &scan.entries,
                &key_of,
                pair.docs_format == wasl_core::DocsFormat::Pdf,
                name_rules,
            )
            .await;
            for row in rows {
                if follow_renames {
                    self.store.lock().put_baseline(&pair.id, &row)?;
                }
                local_rel_by_key.insert(row.key.clone(), row.local_rel.clone());
                brought.insert(row.local_rel.clone(), row.key.clone());
                baseline.insert(row.key.clone(), row);
            }
        }
        let mut local_by_key: BTreeMap<String, LocalEntry> = BTreeMap::new();
        let mut taken: std::collections::BTreeSet<String> = Default::default();
        let mut same_titles: Vec<String> = Vec::new();
        let mut same_folders: Vec<String> = Vec::new();
        let mut behind_exports: Vec<String> = Vec::new();
        // The exports on the device by every name a file titled like their Google file can have here.
        let mut exports_here: HashMap<String, wasl_core::BaselineEntry> = {
            let scanned: std::collections::HashSet<&str> =
                scan.entries.iter().map(|e| e.rel.as_str()).collect();
            let here = baseline
                .values()
                .filter(|b| b.export_mime.is_some() && scanned.contains(b.local_rel.as_str()));
            here.flat_map(|b| {
                let mapped = mapped_local_rel_with(&b.key, &base_input, name_rules);
                [(name_key(&b.key), b.clone()), (name_key(&mapped), b.clone())]
            })
            .collect()
        };
        // A device file or folder that isn't synced itself, named like the Google file of one of those.
        let named_like = |e: &LocalEntry, exports: &HashMap<String, wasl_core::BaselineEntry>| {
            let b = exports.get(&name_key(&key_of(&e.rel)))?;
            let own = key_by_local_rel.contains_key(&e.rel);
            (!own && e.rel != b.local_rel).then(|| b.clone())
        };
        let mut set_aside: Vec<(String, wasl_core::BaselineEntry)> = Vec::new();
        // No run removes an old export of a pair that no longer exports once its Google file is gone. Its
        // row then moves to the export's own name: the device file gets its key, and the export is still
        // never uploaded. In every pair, a folder on Drive in a Google file's place gets the key too.
        let exports_on = pair.docs_export && pair.method.downloads();
        let in_the_way: Vec<wasl_core::BaselineEntry> = scan
            .entries
            .iter()
            .filter(|_| !exports_on)
            .filter_map(|e| named_like(e, &exports_here))
            .filter(|b| !remote_by_key.contains_key(&b.key))
            .chain(
                exports_here
                    .values()
                    .filter(|b| remote_by_key.get(&b.key).is_some_and(|r| r.is_dir))
                    .cloned(),
            )
            .collect();
        for b in in_the_way {
            if !baseline.contains_key(&b.key) || baseline.contains_key(&b.local_rel) {
                continue;
            }
            exports_here.retain(|_, x| x.key != b.key);
            baseline.remove(&b.key);
            local_rel_by_key.remove(&b.key);
            let row = wasl_core::BaselineEntry {
                key: b.local_rel.clone(),
                // Not that Google file any more: a rename of it on Drive is not followed here.
                remote_id: None,
                ..b.clone()
            };
            baseline.insert(row.key.clone(), row.clone());
            set_aside.push((b.key, row));
        }
        let mut held_folders: Vec<String> = Vec::new();
        for e in scan.entries {
            let aside = set_aside.iter().find(|(_, row)| row.local_rel == e.rel);
            let key = match (aside, brought.get(&e.rel)) {
                (Some((_, row)), _) => row.key.clone(),
                (None, Some(key)) => key.clone(),
                (None, None) => key_of(&e.rel),
            };
            // An export stands under its Google file's key; a device file with that title is the same
            // name. The export keeps the key, or it would be left behind as a file of its own.
            if let Some(b) = named_like(&e, &exports_here) {
                let on_drive = remote_by_key.get(&b.key).is_some_and(|r| r.google_mime.is_some());
                let to = match (on_drive, e.is_dir) {
                    (true, false) => &mut same_titles,
                    (true, true) => &mut same_folders,
                    (false, _) => &mut behind_exports,
                };
                if e.is_dir {
                    // What is in it waits with it.
                    held_folders.push(b.key.clone());
                    held_folders.push(key.clone());
                }
                to.push(b.key.clone());
                taken.insert(e.rel);
                continue;
            }
            local_rel_by_key.insert(key.clone(), e.rel.clone());
            local_by_key.insert(key, e);
        }
        // The mark of a deletion is for the file that was on Drive then: one that Drive's side of it is
        // done with says nothing about a file somebody put back there.
        let mut asked = self.store.lock().asked_deletions(&pair.id, 0, i64::MAX as u64)?;
        asked.retain(|k| baseline.contains_key(k));
        let held = self.store.lock().waiting(&pair.id)?;
        let approved = approval.and_then(Approval::files);
        let mut input = PlanInput {
            baseline,
            held,
            approved,
            started: only_started,
            local: local_by_key,
            local_rel_by_key,
            remote: remote_by_key,
            taken,
            asked,
            respelled: BTreeMap::new(),
        };
        // One that can't be read stays as it is on both sides this time, and is named.
        let unread: HashSet<String> = exports.unread.iter().map(|(k, ..)| k.clone()).collect();
        if !unread.is_empty() {
            input = input.without_ignored(|k, _| unread.contains(k));
            input
                .taken
                .extend(exports.unread.iter().map(|(_, rel, _)| rel.clone()));
        }
        for folder in &held_folders {
            wasl_core::identity::hold_inside(&mut input, folder);
        }
        for k in input.remote.keys().cloned().collect::<Vec<_>>() {
            if !input.local_rel_by_key.contains_key(&k) {
                let rel = mapped_local_rel_with(&k, &input, name_rules);
                input.local_rel_by_key.insert(k, rel);
            }
        }
        let ignored = scan.ignored;
        let rules = scan.rules;
        let unreadable = scan.unreadable;
        // A file the pair no longer syncs keeps its row and is never deleted, so it holds nothing up.
        let syncs = |k: &str, b: &wasl_core::BaselineEntry| {
            !rules.is_ignored(k, false) && (pair.docs_export || b.export_mime.is_none())
        };
        let mut split = split_unsure(&exact_dups, &synced, &listing.entries, syncs);
        for (place, here) in left_out.moved_into(&synced, syncs) {
            split.wait_for(place);
            split.moved_from.push(here);
        }
        if pair.method == wasl_core::SyncMode::DownloadMirror && !split.rest.is_empty() {
            // The mirror removes what Drive doesn't have, also with no record of it.
            let unknown: Vec<(&String, &LocalEntry)> = input
                .local
                .iter()
                .filter(|(k, l)| {
                    !l.is_dir
                        && !input.remote.contains_key(*k)
                        && !input.baseline.contains_key(*k)
                        && !rules.is_ignored(k, false)
                })
                .collect();
            let places = left_out
                .with_unknown_files(
                    remote.as_ref(),
                    &root_id,
                    pair.drive_id.as_deref(),
                    &listing,
                    &split.rest,
                    &unknown,
                    look_from,
                )
                .await?;
            for place in places {
                split.wait_for(place);
            }
        }
        split.moved_from.sort();
        split.moved_from.dedup();
        let Unsure {
            folders: unsure,
            moved_from,
            rest: mut exact_dups,
        } = split;
        if !unsure.is_empty() {
            let text = format!(
                "{} folder(s) weren't synced: Drive has another item with the same name in the same place, and files on this device aren't in the one Drive lists (one may be back from Drive's bin). Nothing in them changed on either side. {}, and the next sync picks them up: {}",
                unsure.len(),
                // An encrypted file can only be read in the folder it was written to.
                if pair.vault_id.is_some() {
                    "On Drive, move the one that came back to the bin again. Don't move files from one to the other: this pair is encrypted, and a file can't be read in another folder"
                } else {
                    "On Drive, rename one of them, or move everything into one and remove the other"
                },
                unsure.iter().take(5).cloned().collect::<Vec<_>>().join(", ")
            );
            let twice = if pair.vault_id.is_some() {
                "note.folder_twice_vault"
            } else {
                "note.folder_twice"
            };
            notes.push(Note::about(twice, &unsure, text));
            drive_clashes.extend(unsure.iter().chain(&moved_from).cloned());
        }
        // What the rules leave out isn't reported. This is for the note alone; the plan drops it below.
        let folders: HashSet<&str> = listing
            .entries
            .iter()
            .filter(|e| e.is_dir)
            .map(|e| e.key.as_str())
            .collect();
        exact_dups.retain(|k| !rules.is_ignored(k, folders.contains(k.as_str())));
        if !exact_dups.is_empty() {
            notes.push(same_name_on_drive(exact_dups, |k| folders.contains(k)));
        }
        let input = input
            .without_ignored(|k, d| rules.is_ignored(k, d))
            .without_ignored(|k, _| {
                // Everything under a folder that could not be read stays out of this plan, so nothing
                // there reads as deleted.
                unreadable
                    .iter()
                    .any(|u| k == u || k.starts_with(&format!("{u}/")))
            });
        // One name, one item (docs/adr/0004): the same file spelled two ways is one key, a name held
        // twice on one side stays out of the plan.
        let mut checked = wasl_core::identity::check_names(input, &drive_clashes);
        // Those have a note of their own.
        checked.clashes.retain(|c| {
            !unsure
                .iter()
                .chain(&moved_from)
                .any(|f| c == f || c.starts_with(&format!("{f}/")))
        });
        if !checked.moved_in.is_empty() {
            own_files_first(&mut checked.moved_in, |_| false);
            let text = format!(
                "{} file(s) moved into a folder that isn't syncing now wait with it, so the other side keeps them where they were: {}",
                checked.moved_in.len(),
                checked
                    .moved_in
                    .iter()
                    .take(5)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            let note = Note::about("note.moved_into_waiting", &checked.moved_in, text);
            notes.push(note.naming_all(&checked.moved_in));
        }
        let mut input = checked.input;
        let same = wasl_core::identity::hold_same_titles(&mut input);
        same_titles.extend(same.files);
        same_folders.extend(same.folders);
        if !same_folders.is_empty() {
            own_files_first(&mut same_folders, |_| true);
            let mirrors = pair.method == wasl_core::SyncMode::DownloadMirror;
            let (words, then) = if mirrors {
                (
                    "note.folder_same_as_google_file_mirror",
                    "This pair mirrors Drive, so if the Google file goes or gets another name, the next sync moves what is in the folder here to the recycle bin",
                )
            } else {
                (
                    "note.folder_same_as_google_file",
                    "They stay here as they are until the folder or the Google file has another name",
                )
            };
            let text = format!(
                "{} folder(s) on this device weren't synced: a Google file on Drive has the same name. {then}: {}",
                same_folders.len(),
                same_folders
                    .iter()
                    .take(5)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            let note = Note::about(words, &same_folders, text);
            notes.push(note.naming_all(&same_folders));
        }
        if !same_titles.is_empty() {
            own_files_first(&mut same_titles, |_| false);
            let text = format!(
                "{} file(s) on this device weren't synced: a Google file on Drive has the same name. They stay here as they are. {}: {}",
                same_titles.len(),
                after_rename(pair.method),
                same_titles.iter().take(5).cloned().collect::<Vec<_>>().join(", ")
            );
            let note = Note::about(after_rename_key(pair.method), &same_titles, text);
            notes.push(note.naming_all(&same_titles));
        }
        if !behind_exports.is_empty() {
            behind_exports.sort();
            let text = format!(
                "{} file(s) on this device wait for a later sync: the Google file with the same name is gone from its place on Drive, but its export is still on this device: {}",
                behind_exports.len(),
                behind_exports
                    .iter()
                    .take(5)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            notes.push(Note::about("note.waits_for_google_file", &behind_exports, text));
        }
        if follow_renames && !(set_aside.is_empty() && checked.rekeyed.is_empty()) {
            let mut s = self.store.lock();
            for (old, row) in set_aside.iter().chain(&checked.rekeyed) {
                s.put_baseline(&pair.id, row)?;
                s.remove_baseline(&pair.id, old)?;
            }
        }
        if !checked.clashes.is_empty() {
            let text = format!(
                "{} name(s) weren't synced: one folder holds the same name twice, differing only in upper and lower case, in how accents are written, or in characters this device's disk can't hold (Wasl swaps those for look-alikes), which Windows, macOS and phones treat as one name. Rename one of each (on Drive or on this device) and the next sync picks them up. An old folder that only files the pair ignores keep here counts too: move or delete those files. {}",
                checked.clashes.len(),
                checked
                    .clashes
                    .iter()
                    .take(5)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            notes.push(Note::about("note.same_name_twice", &checked.clashes, text));
        }
        // An agent's changes wait for the user (docs/AGENT_CHANGES.md).
        let held = self.agent_held_keys(&pair.id, &input)?;
        let input = if held.is_empty() {
            input
        } else {
            notes.push(Note::about(
                "note.agent_changes",
                &held.iter().collect::<Vec<_>>(),
                format!(
                    "Holding {} item(s) an agent changed until you accept or revert them: {}",
                    held.len(),
                    held.iter().take(5).cloned().collect::<Vec<_>>().join(", ")
                ),
            ));
            input.without_ignored(|k, _| held.contains(k))
        };

        let scanned = started.elapsed();
        tracker.update(|p| p.phase = Phase::Planning);
        let cfg = self.planner_config(pair, approve, name_rules)?;
        let copies = Arc::new(Copies::default());
        let plan = {
            let fs = local.clone();
            let hashes = hashes.clone();
            let copies = copies.clone();
            let tracker = tracker.clone();
            let input = input.clone();
            let cancel = cancel.clone();
            tokio::task::spawn_blocking(move || -> std::io::Result<Planned> {
                let planner = Planner::new(cfg);
                let mut input = input;
                let mut known = BTreeMap::new();
                let mut unreadable = Vec::new();
                let mut vanished = Vec::new();
                loop {
                    match planner.plan(&input, &known) {
                        wasl_core::PlanOutcome::Ready(plan) => {
                            // An export goes only where the disk has nothing the plan can't see.
                            let taken = exports_onto_unseen(fs.as_ref(), &plan, &input);
                            if !taken.is_empty() {
                                input.taken.extend(taken);
                                continue;
                            }
                            // What goes only by its spelling is replaced, not deleted.
                            let respelled = exports_respelled(fs.as_ref(), &plan, &input);
                            if !respelled.is_empty() {
                                input.respelled.extend(respelled);
                                continue;
                            }
                            return Ok((plan, known.len(), unreadable, vanished, input));
                        }
                        wasl_core::PlanOutcome::NeedHashes(rels) => {
                            if cancel.is_cancelled() {
                                return Err(std::io::Error::new(
                                    std::io::ErrorKind::Interrupted,
                                    "cancelled",
                                ));
                            }
                            let key_by_rel: HashMap<&str, &str> = input
                                .local
                                .iter()
                                .map(|(k, l)| (l.rel.as_str(), k.as_str()))
                                .collect();
                            let wanted: Vec<&LocalEntry> = rels
                                .iter()
                                .filter_map(|r| input.local.get(*key_by_rel.get(r.as_str())?))
                                .collect();
                            let done = || tracker.update(|p| p.checked += 1);
                            let stop = || cancel.is_cancelled();
                            let hashed = hashes.md5_all_blocking(&fs, &wanted, &copies, &done, &stop)?;
                            known.extend(hashed.md5s);
                            if hashed.unreadable.is_empty() {
                                continue;
                            }
                            // A file Android won't let Wasl read stays as it is on both sides this
                            // time, named in the run's notes; the rest of the pair syncs (#127).
                            // One moved or deleted since the scan is skipped by name, not
                            // counted as a failure; the next run sees what is there (#154).
                            let (gone, refused): (Vec<_>, Vec<_>) = hashed
                                .unreadable
                                .into_iter()
                                .partition(|(_, e)| e.kind() == std::io::ErrorKind::NotFound);
                            let skip: std::collections::HashSet<String> = gone
                                .iter()
                                .chain(refused.iter())
                                .filter_map(|(rel, _)| key_by_rel.get(rel.as_str()).map(|k| (*k).to_owned()))
                                .collect();
                            if !gone.is_empty()
                                && let Some(e) = crate::support::root_gone(fs.as_ref())
                            {
                                return Err(e);
                            }
                            vanished.extend(gone.into_iter().map(|(rel, e)| {
                                let key = key_by_rel.get(rel.as_str()).copied().unwrap_or(&rel);
                                (key.to_owned(), e.to_string())
                            }));
                            unreadable.extend(refused.into_iter().map(|(rel, e)| (rel, e.to_string())));
                            input = input.without_ignored(|k, _| skip.contains(k));
                        }
                    }
                }
            })
            .await
            .map_err(|e| EngineError::Other(e.to_string()))??
        };
        let (plan, compared, mut unreadable, vanished, input) = plan;
        unreadable.extend(exports.unread.into_iter().map(|(_, rel, why)| (rel, why)));
        copies.only(
            &plan
                .actions
                .iter()
                .filter_map(|a| match a {
                    wasl_core::Action::Upload { local, .. } => Some(local.rel.as_str()),
                    _ => None,
                })
                .collect(),
        );
        let (unreadable_names, unreadable): (Vec<String>, Vec<String>) = unreadable.into_iter().unzip();
        // Each by name in the log, as a typed `FILE_GONE` skip: nothing failed (#154), and the
        // words for it come from the catalogue with the file's name (#33).
        if !unreadable.is_empty() {
            let text = format!(
                "Skipped {} file(s) on the device that couldn't be read this time; they stay as they are on both sides until the next sync: {}",
                unreadable.len(),
                unreadable.iter().take(5).cloned().collect::<Vec<_>>().join("; ")
            );
            notes.push(Note::about("note.files_unreadable", &unreadable_names, text));
        }
        // Where a slow comparison spent its time, in the run's log (seen on a phone, 2026-10-29:
        // a 12,000-file preview took minutes and nothing showed which step).
        let total = started.elapsed();
        infos.push(format!(
            "Compared {} files in {:.1} s: Drive list {:.1} s, device scan {:.1} s, content check of {compared} files {:.1} s",
            input.local.len().max(input.remote.len()),
            total.as_secs_f64(),
            listed.as_secs_f64(),
            (scanned - listed).as_secs_f64(),
            (total - scanned).as_secs_f64(),
        ));
        notes.extend(
            plan.summary
                .warnings
                .iter()
                .cloned()
                .zip(plan.summary.warning_words.iter().cloned())
                .map(|(text, words)| Note { text, words }),
        );

        let mut remote_ids: HashMap<String, String> = HashMap::new();
        remote_ids.insert(String::new(), root_id);
        for (k, e) in &input.remote {
            remote_ids.insert(k.clone(), e.id.clone());
        }
        Ok(Prepared {
            plan,
            notes,
            vanished,
            infos,
            local,
            remote,
            remote_ids,
            listed: listed_ids,
            hashes,
            copies,
            input,
            unreadable,
            ignored,
            renamed,
        })
    }

    /// A file renamed or moved on Drive keeps its Drive id: rename it here too, instead of
    /// downloading it under the new name and binning the old one. Only for a file synced before
    /// (its baseline has that id), unchanged here since, whose new place is free on this device.
    /// The baseline follows the rename, so the planner then sees nothing to do (or only the
    /// content change, if there was one). A rename the folder cannot do (Android's folder picker
    /// renames only within one folder) falls back to the planner's download.
    ///
    /// Only where Drive may rearrange the device's files (two-way and mirror-down pairs), and
    /// never from or into a path the pair's rules ignore (rule files along both paths included).
    /// A rename loses nothing, so it does not count toward the deletion guards.
    async fn follow_drive_renames(
        &self,
        pair: &Pair,
        local: &Arc<dyn LocalFs>,
        remote: &[RemoteEntry],
        drive_clashes: &[String],
    ) -> Result<(Vec<String>, u32)> {
        if !matches!(
            pair.method,
            wasl_core::SyncMode::TwoWay | wasl_core::SyncMode::DownloadMirror
        ) {
            return Ok((Vec::new(), 0));
        }
        let baseline = self.store.lock().load_baseline(&pair.id)?;
        let name_rules = local.name_rules();
        let base_input = PlanInput {
            baseline: baseline.clone(),
            local_rel_by_key: baseline
                .iter()
                .map(|(k, b)| (k.clone(), b.local_rel.clone()))
                .collect(),
            ..PlanInput::default()
        };
        // A row whose file sits on the device under its own name: the Drive name itself, or the
        // name this disk gives it (`aux.txt` kept as `aux＿.txt`).
        let own_name = |b: &wasl_core::BaselineEntry| {
            b.local_rel == b.key || b.local_rel == mapped_local_rel_with(&b.key, &base_input, name_rules)
        };
        let listed: std::collections::HashSet<&str> = remote.iter().map(|e| e.key.as_str()).collect();
        // An item in several folders on Drive is synced in each of them.
        let mut by_id: HashMap<&str, Vec<&wasl_core::BaselineEntry>> = HashMap::new();
        for b in baseline.values().filter(|b| !b.is_dir && own_name(b)) {
            if let Some(id) = b.remote_id.as_deref() {
                by_id.entry(id).or_default().push(b);
            }
        }
        // Whether the row is for the folder `e` is in now, whatever that folder is called.
        let same_folder = |b: &wasl_core::BaselineEntry, e: &RemoteEntry| {
            let dir = |k: &str| k.rsplit_once('/').map_or("", |(dir, _)| dir).to_owned();
            let was = dir(&b.key);
            let id = baseline.get(&was).and_then(|d| d.remote_id.as_ref());
            was == dir(&e.key) || (id.is_some() && id == e.parent_id.as_ref())
        };
        // A synced name Drive now spells differently (case, accents) is the same file even under a
        // new id: a device that renamed it uploaded it again (#137).
        let by_name: HashMap<String, &wasl_core::BaselineEntry> = baseline
            .values()
            .filter(|b| !b.is_dir && own_name(b) && !listed.contains(b.key.as_str()))
            .map(|b| (name_key(&b.key), b))
            .collect();
        // (the row as it was, the new local name, the new Drive key)
        let mut moves: Vec<(wasl_core::BaselineEntry, String, String)> = Vec::new();
        for e in remote.iter().filter(|e| !e.is_dir) {
            // The copy in the same folder is the one that has the new name; without one, any whose
            // old place is gone.
            let same = by_id.get(e.id.as_str()).and_then(|rows| {
                rows.iter()
                    .min_by_key(|b| (!same_folder(b, e), listed.contains(b.key.as_str())))
            });
            let Some(b) = same.or_else(|| by_name.get(&name_key(&e.key))) else {
                continue;
            };
            if b.key == e.key
                || listed.contains(b.key.as_str())
                || baseline.contains_key(&e.key)
                || drive_clashes.iter().any(|c| same_name_or_under(&e.key, c))
            {
                continue;
            }
            let mut b = (*b).clone();
            if b.remote_id.as_deref() != Some(e.id.as_str()) {
                // Matched by name: take Drive's id when the content is the one synced, so the
                // planner moves nothing; otherwise the planner sees Drive's change.
                if !adopt_drive_identity(&mut b, e) {
                    continue;
                }
            }
            // The new place is the name this disk gives the Drive name, like any download's.
            let to = mapped_local_rel_with(&e.key, &base_input, name_rules);
            if wasl_fs::check_rel(&to).is_err()
                || to.split('/').any(wasl_fs::is_internal_name)
                || to
                    .split('/')
                    .any(|part| wasl_core::names::refusal(part, name_rules).is_some())
            {
                continue;
            }
            moves.push((b, to, e.key.clone()));
        }
        if moves.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let builder = rules_builder(pair);
        let rules_fs = local.clone();
        let moves: Vec<(wasl_core::BaselineEntry, String, String)> = tokio::task::spawn_blocking(move || {
            let fs = rules_fs;
            let paths: Vec<&str> = moves
                .iter()
                .flat_map(|(b, to, _)| [b.local_rel.as_str(), to.as_str()])
                .collect();
            let Some(rules) = rules_along(fs.as_ref(), builder, &paths) else {
                return Vec::new();
            };
            moves
                .into_iter()
                .filter(|(b, to, _)| !ignored_or_under(&rules, &b.local_rel) && !ignored_or_under(&rules, to))
                .filter(|(b, to, _)| *to == b.local_rel || place_is_free(fs.as_ref(), &b.local_rel, to))
                .collect()
        })
        .await
        .map_err(|e| EngineError::Other(e.to_string()))?;
        // The rename goes through the apply layer like any other change to a local file: its name
        // is checked, it is skipped when the file changed since the baseline, and its steps are
        // kill points.
        let apply = Apply::new(self.store.clone(), local.clone(), self.clock.clone(), pair)
            .expecting_entries(
                baseline
                    .values()
                    .filter(|b| !b.is_dir)
                    .map(|b| (b.local_rel.as_str(), false, b.local_size, b.local_mtime)),
            );
        #[cfg(any(test, feature = "test-support"))]
        let apply = apply.with_fault(self.fault.clone());
        let mut done: Vec<(wasl_core::BaselineEntry, String, String)> = Vec::new();
        for (b, to, key) in moves {
            if to != b.local_rel {
                // Unchanged here since the last sync, and nothing at the new place.
                match apply.as_planned(&b.local_rel).await {
                    Ok(true) => {}
                    Ok(false) => continue,
                    // A file that cannot be looked at is left for the planner, as it always was.
                    Err(e) if apply.killed() => return Err(e),
                    Err(_) => continue,
                }
                if let Some((parent, _)) = to.rsplit_once('/')
                    && let Err(e) = apply.mkdir(parent).await
                {
                    if apply.killed() {
                        return Err(e);
                    }
                    continue;
                }
                match apply.rename(&b.local_rel, &to).await {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(e) if apply.killed() => return Err(e),
                    Err(_) => continue,
                }
            }
            done.push((b, to, key));
        }
        if done.is_empty() {
            return Ok((Vec::new(), 0));
        }
        // A folder Drive respelled (`Docs` → `docs`) is a new folder on a device that keeps both
        // spellings apart: remove the old one once the renames emptied it.
        {
            let (store, fs, clock) = (self.store.clone(), local.clone(), self.clock.clone());
            let (id, name) = (pair.id.clone(), pair.name.clone());
            let pairs: Vec<(String, String)> = done
                .iter()
                .map(|(b, to, _)| (b.local_rel.clone(), to.clone()))
                .collect();
            tokio::task::spawn_blocking(move || {
                for (from, to) in &pairs {
                    let (mut from, mut to) = (from.as_str(), to.as_str());
                    while let (Some((old, _)), Some((new, _))) = (from.rsplit_once('/'), to.rsplit_once('/'))
                    {
                        if old == new
                            || !same_name(old, new)
                            || !remove_folder(&store, fs.as_ref(), clock.as_ref(), (&id, &name), old)
                                .unwrap_or(false)
                        {
                            break;
                        }
                        (from, to) = (old, new);
                    }
                }
            })
            .await
            .map_err(|e| EngineError::Other(e.to_string()))?;
        }
        {
            let mut s = self.store.lock();
            for (b, to, key) in &done {
                let mut moved = b.clone();
                moved.key = key.clone();
                moved.local_rel = to.clone();
                s.put_baseline(&pair.id, &moved)?;
                s.remove_baseline(&pair.id, &b.key)?;
            }
        }
        let here = done.iter().filter(|(b, to, _)| *to != b.local_rel).count();
        let said = vec![format!(
            "Followed {} rename(s) made on Drive: {}",
            done.len(),
            done.iter()
                .take(5)
                .map(|(b, _, key)| format!("{} → {}", b.key, key))
                .collect::<Vec<_>>()
                .join(", ")
        )];
        Ok((said, u32::try_from(here).unwrap_or(u32::MAX)))
    }

    fn planner_config(
        &self,
        pair: &Pair,
        approve: bool,
        name_rules: wasl_core::names::NameRules,
    ) -> Result<PlannerConfig> {
        let s = self.store.lock();
        Ok(PlannerConfig {
            mode: pair.method,
            conflict_policy: pair.conflict_policy,
            propagate_deletions: pair.propagate_deletions,
            max_file_size: pair.size_limit,
            docs_export: pair.docs_export,
            docs_format: pair.docs_format,
            guards: GuardConfig {
                approved_once: approve,
                // The start of a first sync is a yes to what its preview showed, whatever the guard says.
                mass_delete_guard: pair.mass_delete_guard || (approve && pair.status.hold_for_preview),
                ..guard_config(&s, pair)?
            },
            name_rules,
        })
    }

    // ------------------------------------------------------------------ recycle bin

    /// Puts a binned file back where it was (FR-F5). A newer file in its place goes to the bin first.
    pub async fn restore_from_bin(&self, entry_id: &str) -> Result<()> {
        self.restore_one(entry_id).await.map(|_| ())
    }

    /// Local entries whose time in the bin is over. The `bin_retention_days` setting, when a person has
    /// set it, replaces the date written with each file, so a change applies to what is already there.
    /// Drive entries keep their date: Drive empties its own trash.
    fn expired_bin_entries(&self) -> Result<Vec<wasl_store::BinEntry>> {
        let now = self.clock.now_ms();
        let s = self.store.lock();
        let Some(keep_ms) = bin_retention(&s)? else {
            return Ok(s.expired_bin_entries(now)?);
        };
        Ok(s.bin_entries(None)?
            .into_iter()
            .filter(|b| match b.entry.side {
                BinSide::Local => b.entry.deleted_at.saturating_add(keep_ms) <= now,
                _ => b.entry.expires_at <= now,
            })
            .collect())
    }

    /// Until #205 a removed pair took its bin's list along and left the files, which nothing names now.
    /// Those are deleted when their time is over: each name starts with when the file was binned.
    async fn clear_left_bins(&self) -> Result<()> {
        let Some(root) = self.env.bin_root() else {
            return Ok(());
        };
        let keep_ms = bin_retention(&self.store.lock())?.unwrap_or(crate::apply::BIN_RETENTION_MS);
        let before = self.clock.now_ms().saturating_sub(keep_ms);
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || {
            // What can't be read or deleted now waits for the next time.
            for dir in std::fs::read_dir(root).into_iter().flatten().flatten() {
                // The entry's own type: a link is not followed.
                let is_dir = dir.file_type().is_ok_and(|t| t.is_dir());
                let known = || store.lock().bin_knows_pair(&dir.file_name().to_string_lossy());
                if !is_dir || known().unwrap_or(true) {
                    continue;
                }
                for file in std::fs::read_dir(dir.path()).into_iter().flatten().flatten() {
                    let is_file = file.file_type().is_ok_and(|t| t.is_file());
                    let binned = file.file_name().to_str().and_then(binned_at);
                    if is_file && binned.is_some_and(|at| at <= before) {
                        let _ = std::fs::remove_file(file.path());
                    }
                }
                // Only when it is empty.
                let _ = std::fs::remove_dir(dir.path());
            }
        })
        .await
        .map_err(|e| EngineError::Other(e.to_string()))
    }

    /// Deletes local bin files past their retention and drops expired entries (Drive empties its
    /// own bin). Returns how many entries went.
    pub async fn purge_expired_bin(&self) -> Result<usize> {
        let expired = self.expired_bin_entries()?;
        let mut n = 0;
        for b in expired {
            if b.entry.side == BinSide::Local
                && let Ok(pair) = self.bin_pair(&b.entry.pair_id)
            {
                let Ok(fs) = self.env.local_fs(&pair) else {
                    continue;
                };
                let loc = b.entry.location.clone();
                let gone = tokio::task::spawn_blocking(move || fs.purge_from_bin(&loc))
                    .await
                    .map_err(|e| EngineError::Other(e.to_string()))?;
                // A file in use waits for the next time, and keeps nothing else here.
                if gone.is_err() {
                    continue;
                }
            }
            self.store.lock().remove_from_bin(&b.entry.id)?;
            n += 1;
        }
        self.store.lock().forget_removed_pairs()?;
        let _ = self.clear_left_bins().await;
        let _ = self.agent_housekeeping();
        // Remote upkeep runs with the purge (vault v2 sweeps unreferenced chunks). Best effort: a
        // locked vault or an unreachable Drive waits for the next purge.
        let vault_pairs: Vec<Pair> = self
            .store
            .lock()
            .list_pairs()?
            .into_iter()
            .filter(|p| p.vault_id.is_some())
            .collect();
        for pair in vault_pairs {
            if let (Some(root), Ok(remote)) = (pair.drive_folder_id.as_deref(), self.env.remote(&pair)) {
                let _ = remote.housekeeping(root, pair.drive_id.as_deref()).await;
            }
        }
        Ok(n)
    }
}

/// When a file in the bin came there, by its name there: `1767225600000_4_notes.txt`.
fn binned_at(name: &str) -> Option<i64> {
    let (at, _) = name.split_once('_')?;
    // Milliseconds since 1970 have 13 digits from 2001 to 2286: `2024_report.txt` is no such name.
    (at.len() == 13 && at.bytes().all(|b| b.is_ascii_digit()))
        .then(|| at.parse().ok())
        .flatten()
}

/// How long the person chose to keep files in the bin; `None` without a usable choice.
fn bin_retention(s: &wasl_store::Store) -> Result<Option<i64>> {
    Ok(s.setting("bin_retention_days")?
        .and_then(|v| count_setting(&v))
        .map(|days| {
            i64::try_from(days)
                .unwrap_or(i64::MAX)
                .saturating_mul(24 * 3600 * 1000)
        }))
}

/// Why a path is ignored or synced (SRS FR-A3 `wasl ignore --explain`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct IgnoreVerdict {
    pub ignored: bool,
    /// The deciding line as written, e.g. `node_modules/` or `!keep.log`.
    pub pattern: Option<String>,
    /// Where it came from: `app/.waslignore:3`, `preset node:2`, `pair settings` or
    /// [`INTERNAL_SOURCE`].
    pub source: Option<String>,
    /// The folder the rule matched, when it was an ancestor of the path.
    pub via_parent: Option<String>,
    /// What explain could not check, e.g. the size of a file that is only on Drive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Explain's source for Wasl's own partial and temporary files: no setting changes it.
pub const INTERNAL_SOURCE: &str = "Wasl's own temporary files";
/// As [`INTERNAL_SOURCE`], for the files Syncthing keeps for itself.
pub const SYNCTHING_SOURCE: &str = "Syncthing's own files";

/// Explain's note for a path that is not on the device and was never synced: the planner also
/// skips a regular Drive file over the size limit, and explain does not list Drive.
pub const SIZE_LIMIT_LOCAL_ONLY: &str = "The size limit was checked against the file on this device only. \
     It is not here, so a regular file on Drive larger than the limit is skipped.";

/// Follows [`SIZE_LIMIT_LOCAL_ONLY`] when the pair exports Google files: the planner never checks
/// their size.
pub const GOOGLE_ANY_SIZE: &str = "A Google file is exported whatever its size.";

/// What [`split_unsure`] makes of the names Drive holds more than once.
#[derive(Default)]
struct Unsure {
    /// The synced folders that wait, by their place on Drive.
    folders: Vec<String>,
    /// Where this device still has such a folder, when Drive has since renamed one above it.
    moved_from: Vec<String>,
    /// The other names.
    rest: Vec<String>,
}

impl Unsure {
    /// `place` waits too.
    fn wait_for(&mut self, place: String) {
        self.rest.retain(|k| *k != place);
        if !self.folders.contains(&place) {
            self.folders.push(place);
        }
    }
}

/// The local paths `plan` exports to that hold something on the disk other than that Google file's own
/// export: a file a rule ignores, say, which the scan left out.
fn exports_onto_unseen(fs: &dyn LocalFs, plan: &SyncPlan, input: &PlanInput) -> Vec<String> {
    let mut out = Vec::new();
    // What the plan knows is there: it keeps exports off those itself.
    let seen: HashMap<String, &str> = input
        .local
        .values()
        .map(|l| (name_key(&l.rel), l.rel.as_str()))
        .collect();
    for a in &plan.actions {
        let wasl_core::Action::Export { local_rel, .. } = a else {
            continue;
        };
        let known = seen
            .get(&name_key(local_rel))
            .is_some_and(|rel| *rel == local_rel.as_str() || fs.is_same_file(rel, local_rel).unwrap_or(true));
        // A path that can't be looked at is left to the export itself, which then fails by name.
        if !known && matches!(fs.stat(local_rel), Ok(Some(_))) {
            out.push(local_rel.clone());
        }
    }
    out.retain(|rel| !input.taken.contains(rel));
    out
}

/// The old exports `plan` deletes whose place a file from Drive takes in the same plan, spelled in another
/// way that is the same file on this disk: by the local path of that file.
fn exports_respelled(fs: &dyn LocalFs, plan: &SyncPlan, input: &PlanInput) -> Vec<(String, String)> {
    let old: HashMap<String, &str> = plan
        .actions
        .iter()
        .filter_map(|a| match a {
            wasl_core::Action::DeleteLocal {
                key,
                local_rel,
                is_dir: false,
                ..
            } if input.baseline.get(key).is_some_and(|b| b.export_mime.is_some()) => {
                Some((name_key(local_rel), local_rel.as_str()))
            }
            _ => None,
        })
        .collect();
    if old.is_empty() {
        return Vec::new();
    }
    let takes_it = |to: &String| {
        let rel = *old.get(&name_key(to))?;
        let same = rel != to && fs.is_same_file(rel, to).unwrap_or(false);
        (same && !input.respelled.contains_key(to)).then(|| (to.clone(), rel.to_owned()))
    };
    let downloads = plan.actions.iter().filter_map(|a| match a {
        wasl_core::Action::Download { local_rel, .. } => Some(local_rel),
        _ => None,
    });
    downloads.filter_map(takes_it).collect()
}

/// Splits `dups` (names Drive holds more than once in one folder, one of each listed) into the synced
/// folders with a synced file that is not in the listing, and the rest. Such a file may well be in the
/// item left out, so it can't be read as deleted, whichever of the two this device synced: one may be
/// back from Drive's bin, or files may be on their way from one to the other. Folders alone hold no
/// content and don't count.
fn split_unsure(
    dups: &[String],
    baseline: &BTreeMap<String, wasl_core::BaselineEntry>,
    listed: &[RemoteEntry],
    syncs: impl Fn(&str, &wasl_core::BaselineEntry) -> bool,
) -> Unsure {
    let mut out = Unsure::default();
    if dups.is_empty() {
        return out;
    }
    let ids: HashMap<&str, &str> = listed.iter().map(|e| (e.id.as_str(), e.key.as_str())).collect();
    // The nearest folder above `k` that Drive still lists, as synced and as it is there now.
    let above = |k: &str| {
        k.rmatch_indices('/').find_map(|(i, _)| {
            let id = baseline.get(&k[..i]).filter(|b| b.is_dir)?.remote_id.as_deref()?;
            Some((i, *ids.get(id)?))
        })
    };
    let parts = |k: &str| k.split('/').count();
    let mut unsure: BTreeSet<&String> = BTreeSet::new();
    let mut moved_from: BTreeSet<String> = BTreeSet::new();
    for (k, b) in baseline {
        if b.is_dir || !b.remote_id.as_deref().is_some_and(|id| !ids.contains_key(id)) || !syncs(k, b) {
            continue;
        }
        let holds = |k: &str, dup: &str| !same_name(k, dup) && same_name_or_under(k, dup);
        let now = above(k)
            .filter(|(i, dir)| k[..*i] != **dir)
            .map(|(i, dir)| (dir, format!("{dir}{}", &k[i..])));
        for dup in dups {
            if holds(k, dup) {
                unsure.insert(dup);
            }
            if let Some((dir, now)) = &now
                && holds(now, dup)
                && !same_name_or_under(dir, dup)
            {
                unsure.insert(dup);
                // The same number of names from the end: `Q/D` is `P/D` here for `P/D/new.txt`.
                let inside = parts(now) - parts(dup);
                let here = k
                    .rmatch_indices('/')
                    .nth(inside - 1)
                    .map_or(k.as_str(), |(i, _)| &k[..i]);
                moved_from.insert(here.to_owned());
            }
        }
    }
    out.rest = dups.iter().filter(|d| !unsure.contains(d)).cloned().collect();
    out.folders = unsure.into_iter().cloned().collect();
    out.moved_from = moved_from.into_iter().collect();
    out
}

/// The note about `dups`, items Drive holds beside another of the same name. When more than half are
/// inside folders like `.git`, it says that a rule can leave those out.
fn same_name_on_drive(mut dups: Vec<String>, is_dir: impl Fn(&str) -> bool) -> Note {
    own_files_first(&mut dups, &is_dir);
    let mut dots: BTreeMap<&str, usize> = BTreeMap::new();
    for name in dups.iter().filter_map(|k| dot_folder(k, is_dir(k))) {
        *dots.entry(name).or_default() += 1;
    }
    let count = dups.len();
    let mostly = dots.values().sum::<usize>() * 2 > count;
    let dot = dots
        .into_iter()
        .max_by_key(|&(_, n)| n)
        .filter(|_| mostly)
        .map(|(name, _)| name.to_owned());
    // Three of one name are two left out: both count, the name is given once.
    dups.dedup();
    let first = dups
        .iter()
        .take(NOTE_NAMES)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    let text = |rule: &str| {
        format!(
            "{} Drive item(s) weren't synced: another item in the same Drive folder has the same name, which Drive allows but a device folder doesn't. {rule}Rename or remove one of each on Drive and the next sync picks it up: {first}",
            count
        )
    };
    let values = Values::default().count(count as u64).file(first.as_str());
    let note = match dot {
        Some(dot) => {
            let rule = format!(
                "Most are inside folders like {dot}: if you don't need those synced, leave them out with a skip rule. "
            );
            Note::new("note.same_name_on_drive_dot", values.other(dot), text(&rule))
        }
        None => Note::new("note.same_name_on_drive", values, text("")),
    };
    note.naming_all(&dups)
}

/// Nothing else is at `to`. On a folder that folds case or accents, `to` may name the file being
/// renamed itself (`Foo.txt` → `foo.txt`, #138): free only when it is that same file, never when a
/// device that keeps both spellings apart holds another file there.
fn place_is_free(fs: &dyn LocalFs, from: &str, to: &str) -> bool {
    match fs.stat(to) {
        Ok(None) => true,
        Ok(Some(_)) => same_name(from, to) && fs.is_same_file(from, to).unwrap_or(false),
        Err(_) => false,
    }
}

/// "`Notes` or `Notes.docx`": the titles of the Google files a note names.
fn google_titles(titles: &[&str]) -> String {
    titles
        .iter()
        .map(|t| format!("`{t}`"))
        .collect::<Vec<_>>()
        .join(" or ")
}

/// Explain's note for a never-synced path under a name an export writes (`Notes.docx`): a Google
/// file on Drive titled `Notes` or `Notes.docx` (an existing extension is not doubled), which
/// explain does not list, is exported to it whatever its size. `titles` are those whose own key
/// the rules keep. Only for a path with no file on the device: one there keeps its name.
pub fn export_here_note(titles: &[&str]) -> String {
    format!(
        "If a Google file {} is on Drive, it is exported here.",
        google_titles(titles)
    )
}

/// Explain's note for a never-synced file here that a rule keeps: a Google file of one of these
/// `titles` on Drive is exported beside it under a name of its own, `Notes (Google Doc).docx`, and
/// the file keeps its name (#139).
pub fn export_beside_note(titles: &[&str]) -> String {
    format!(
        "If a Google file {} is on Drive, it is exported beside this file under a name of its own, and this file stays.",
        google_titles(titles)
    )
}

/// What becomes of a device file held back for a Google file of its exact name, by the pair's method.
fn after_rename(mode: wasl_core::SyncMode) -> &'static str {
    match mode {
        wasl_core::SyncMode::DownloadMirror => {
            "This pair mirrors Drive, so if the Google file goes or gets another name, the next sync moves the file here to the recycle bin"
        }
        m if m.uploads() => "Rename one of each, on Drive or here, and the file syncs",
        _ => "This pair only downloads, so they are never uploaded",
    }
}

/// The entry for the same, `note.same_as_google_file*`.
fn after_rename_key(mode: wasl_core::SyncMode) -> &'static str {
    match mode {
        wasl_core::SyncMode::DownloadMirror => "note.same_as_google_file_mirror",
        m if m.uploads() => "note.same_as_google_file",
        _ => "note.same_as_google_file_download",
    }
}

/// Explain's note for a never-synced file here when a Google file on Drive has its exact name.
pub fn same_title_note(title: &str) -> String {
    format!(
        "If a Google file {} is on Drive, this file stays here and isn't synced while both have that name.",
        google_titles(&[title])
    )
}

/// Explain's note for a never-synced path in a pair that exports no Google files: the planner
/// skips a Google file of one of these `titles` on Drive, which explain does not list.
pub fn google_skipped_note(titles: &[&str]) -> String {
    format!(
        "If a Google file {} is on Drive, it is skipped: this pair does not export Google files.",
        google_titles(titles)
    )
}

/// Explain's note for a never-synced file on the device in a pair that only downloads: the
/// planner never uploads it, and a mirror from Drive bins it when Drive has no file there. `None`
/// for a pair that uploads.
pub fn local_only_note(mode: wasl_core::SyncMode) -> Option<String> {
    use wasl_core::SyncMode;
    let kept = |name: &str| {
        format!(
            "This pair is set to {name}: a file only on this device is never uploaded, so it stays on this device only."
        )
    };
    let name = mode.names().0;
    match mode {
        SyncMode::DownloadOnly | SyncMode::DownloadThenDelete => Some(kept(name)),
        SyncMode::DownloadMirror => Some(format!(
            "This pair is set to {name}: if Drive has no file here, the next sync moves this one to the recycle bin."
        )),
        _ => None,
    }
}

impl Engine {
    /// Explains the ignore decision for `key` (pair-relative, `/`-separated) with the rule files
    /// on the device now: the pair root's and every ancestor folder's.
    pub async fn explain_ignore(&self, pair_id: &str, key: &str, is_dir: bool) -> Result<IgnoreVerdict> {
        use std::io::Read;
        use wasl_core::DocsFormat;
        use wasl_core::docs::export_stem;
        use wasl_core::paths::{name_of, parent_of};
        use wasl_ignore::RuleOrigin;
        use wasl_ignore::legacy::PairRule;
        use wasl_ignore::rules::FileKind;
        let pair = self.pair(pair_id)?;
        let fs = self.env.local_fs(&pair)?;
        let key = key.replace('\\', "/").trim_matches('/').to_owned();
        // Baseline rows are keyed by canonical key (`Notes` for the export `Notes.docx`): find the
        // row by its local name, then by the path as a key.
        let base = {
            let store = self.store.lock();
            match store.baseline_by_local_rel(pair_id, &key)? {
                Some(b) => Some(b),
                // Not the export of a Google file titled like a file that is here: they are two items.
                None => store.baseline_entry(pair_id, &key)?.filter(|b| {
                    b.export_mime.is_none() || !matches!(fs.stat(&key), Ok(Some(f)) if !f.is_dir)
                }),
            }
        };
        // Like the scan and the planner, read files by local name and check rules on the key.
        let (local_rel, rule_key) = match &base {
            Some(b) => (b.local_rel.clone(), b.key.clone()),
            None => (key.clone(), key),
        };
        tokio::task::spawn_blocking(move || {
            let mut builder = rules_builder(&pair);
            let parts: Vec<&str> = local_rel.split('/').filter(|p| !p.is_empty()).collect();
            let key_parts: Vec<&str> = rule_key.split('/').filter(|p| !p.is_empty()).collect();
            for depth in 0..parts.len().max(1) {
                let dir = parts[..depth].join("/");
                let dir_key = if key_parts.len() == parts.len() {
                    key_parts[..depth].join("/")
                } else {
                    dir.clone()
                };
                for kind in [FileKind::WaslIgnore, FileKind::GitIgnore] {
                    let rel = if dir.is_empty() {
                        kind.file_name().to_owned()
                    } else {
                        format!("{dir}/{}", kind.file_name())
                    };
                    if let Ok(mut r) = fs.open_read(&rel) {
                        let mut text = String::new();
                        if r.read_to_string(&mut text).is_ok() {
                            builder = builder.file(&dir_key, kind, &text);
                        }
                    }
                }
            }
            let rules = builder
                .build()
                .map_err(|e| EngineError::Other(format!("The ignore rules have an error: {e:?}")))?;
            let v = rules.check(&rule_key, is_dir);
            let (pattern, source, via_parent) = match v.rule {
                Some(m) => {
                    let source = match m.origin {
                        RuleOrigin::File { file, line } => format!("{file}:{line}"),
                        RuleOrigin::Preset { preset, line } => format!("preset {}:{line}", preset.id()),
                        RuleOrigin::PairPatterns if m.pair_rule == Some(PairRule::Internal) => {
                            INTERNAL_SOURCE.to_owned()
                        }
                        RuleOrigin::PairPatterns if m.pair_rule == Some(PairRule::Syncthing) => {
                            SYNCTHING_SOURCE.to_owned()
                        }
                        RuleOrigin::PairPatterns => "pair settings".to_owned(),
                        RuleOrigin::Unknown => "unknown".to_owned(),
                    };
                    // Pair settings carry no line of their own: name the setting that decided.
                    let pattern = m.pair_rule.map_or(m.pattern, |why| why.to_string());
                    (Some(pattern), Some(source), m.via_parent)
                }
                None => (None, None, None),
            };
            // The rest depends on Drive, which explain does not list, so a note names what Drive
            // decides. Only a never-synced path needs one: a baseline row says what a synced one is.
            let never_synced = base.is_none() && !is_dir;
            let synced = base.as_ref().is_some_and(|b| b.local_hash.is_some());
            let exports = pair.docs_export && pair.method.downloads();
            let stat = if is_dir {
                None
            } else {
                fs.stat(&local_rel).ok().flatten()
            };
            let here = stat.as_ref().filter(|e| !e.is_dir);
            // The planner's size limit comes after the rules, so it can skip a file they keep. It
            // never applies to a Google file: the planner sends those to plan_export, and an
            // export's baseline row always has a hash, so it reads as synced here.
            let over_limit =
                here.is_some_and(|e| pair.size_limit > 0 && over_size_limit(pair.size_limit, e.size, synced));
            // The verdict is the local file's, as the scan and the planner treat it.
            let (ignored, pattern, source, via_parent) = if !v.ignored && over_limit {
                let pattern = Some(SIZE_LIMIT_SKIP.to_owned());
                (true, pattern, Some("pair settings".to_owned()), None)
            } else {
                (v.ignored, pattern, source, via_parent)
            };
            // A Google file on Drive can land on a never-synced path: a doc `Notes` or `Notes.docx`
            // is exported to `Notes.docx` (an existing extension is not doubled), and any Google
            // file sits at its own name. Explain does not list Drive, so these never change the
            // verdict; a note names the titles whose own key the rules keep.
            let name = name_of(&local_rel);
            let stem = export_stem(name, pair.docs_format == DocsFormat::Pdf);
            let titles: Vec<&str> = if never_synced {
                let key_of = |title: &str| match parent_of(&rule_key) {
                    "" => title.to_owned(),
                    parent => format!("{parent}/{title}"),
                };
                stem.into_iter()
                    .chain([name])
                    .filter(|&title| !rules.check(&key_of(title), false).ignored)
                    .collect()
            } else {
                Vec::new()
            };
            let mut notes = Vec::new();
            // A pair that only downloads never uploads a file it has not synced (#99): say what its
            // mode does with it, as the planner will.
            if never_synced
                && here.is_some()
                && !ignored
                && let Some(note) = local_only_note(pair.method)
            {
                notes.push(note);
            }
            if never_synced && stat.is_none() && !v.ignored && pair.size_limit > 0 {
                notes.push(SIZE_LIMIT_LOCAL_ONLY.to_owned());
                if exports {
                    notes.push(GOOGLE_ANY_SIZE.to_owned());
                }
            }
            if !titles.is_empty() {
                if exports && stem.is_some() {
                    // A real file here keeps its name, ignored or not, so a Google file of another
                    // title is exported beside it (#139).
                    let (beside, onto): (Vec<&str>, Vec<&str>) = if here.is_some() {
                        (
                            titles.iter().copied().filter(|&t| t != name).collect(),
                            Vec::new(),
                        )
                    } else {
                        (Vec::new(), titles.clone())
                    };
                    if !beside.is_empty() {
                        notes.push(export_beside_note(&beside));
                    }
                    if !onto.is_empty() {
                        notes.push(export_here_note(&onto));
                    }
                } else if !exports && (stat.is_none() || stem.is_some()) {
                    // On the device, only a name an export writes is a copy of a Google file.
                    notes.push(google_skipped_note(&titles));
                }
                // Google files rarely have an extension, so a name with another one needs no note.
                if here.is_some() && (stem.is_some() || !name.contains('.')) && titles.contains(&name) {
                    notes.push(same_title_note(name));
                }
            }
            let note = (!notes.is_empty()).then(|| notes.join(" "));
            Ok(IgnoreVerdict {
                ignored,
                pattern,
                source,
                via_parent,
                note,
            })
        })
        .await
        .map_err(|e| EngineError::Other(e.to_string()))?
    }
}

/// The pair's rules with every rule file in the folders above `paths` (the only ones that can
/// decide about them). `None` if the rules do not build.
fn rules_along(
    fs: &dyn LocalFs,
    mut builder: wasl_ignore::rules::IgnoreRulesBuilder,
    paths: &[&str],
) -> Option<IgnoreRules> {
    use wasl_ignore::rules::FileKind;
    let mut dirs: std::collections::BTreeSet<String> = std::collections::BTreeSet::from([String::new()]);
    for p in paths {
        let mut at = 0;
        while let Some(i) = p[at..].find('/') {
            dirs.insert(p[..at + i].to_owned());
            at += i + 1;
        }
    }
    for d in dirs {
        for kind in [FileKind::WaslIgnore, FileKind::GitIgnore] {
            let rel = if d.is_empty() {
                kind.file_name().to_owned()
            } else {
                format!("{d}/{}", kind.file_name())
            };
            let Ok(r) = fs.open_read(&rel) else { continue };
            let mut text = String::new();
            if std::io::Read::read_to_string(&mut std::io::Read::take(r, 1 << 20), &mut text).is_ok() {
                builder = builder.file(&d, kind, &text);
            }
        }
    }
    builder.build().ok()
}

/// Whether `key` or a folder above it is ignored.
fn ignored_or_under(rules: &IgnoreRules, key: &str) -> bool {
    let mut at = 0;
    while let Some(i) = key[at..].find('/') {
        if rules.is_ignored(&key[..at + i], true) {
            return true;
        }
        at += i + 1;
    }
    rules.is_ignored(key, false)
}

/// Whether the pair's own patterns and excluded subfolders leave the folder `folder` out, judged
/// as a folder, itself or through a folder above it. Only these are final: wasl-ignore lets no rule
/// file bring back anything under a folder they reject, so the planner never lists, uploads or
/// downloads below it. Presets and rule files don't count here (a rule file could re-include).
pub fn excluded_by_pair_settings(pair: &Pair, folder: &str) -> bool {
    let folder = folder.trim_matches('/');
    if folder.is_empty() {
        return false;
    }
    let filter = path_filter(pair);
    folder
        .match_indices('/')
        .map(|(i, _)| &folder[..i])
        .chain(std::iter::once(folder))
        .any(|dir| !filter.accept(dir, true))
}

/// The pair's rules before any rule file is read: presets, `.gitignore` option, 1.1.4 patterns.
pub(crate) fn rules_builder(pair: &Pair) -> wasl_ignore::rules::IgnoreRulesBuilder {
    let presets: Vec<Preset> = pair.presets.iter().filter_map(|id| Preset::from_id(id)).collect();
    IgnoreRules::builder()
        .presets(presets)
        .honor_gitignore(pair.honor_gitignore)
        .pair_patterns(path_filter(pair))
}

/// The pair's own patterns and ordered rules.
fn path_filter(pair: &Pair) -> PathFilter {
    PathFilter::new(
        &pair.include_patterns,
        &pair.exclude_patterns,
        &pair.excluded_subfolders,
        pair.sync_hidden,
    )
    .with_ordered(OrderedRules::new(
        pair.ordered_rules.as_deref().unwrap_or_default(),
    ))
}

/// The mass-delete guard as the settings and `pair` have it; the same for Drive and between devices.
pub(crate) fn guard_config(s: &Store, pair: &Pair) -> Result<GuardConfig> {
    let num = |key: &str, default: u32| -> Result<u32> {
        Ok(s.setting(key)?.and_then(|v| v.parse().ok()).unwrap_or(default))
    };
    Ok(GuardConfig {
        mass_delete_guard: pair.mass_delete_guard,
        mass_delete_min_files: num("mass_delete_min_files", 20)?,
        mass_delete_threshold_percent: num("mass_delete_threshold_percent", 5)?,
        first_merge_guard: true,
        approved_once: false,
    })
}
