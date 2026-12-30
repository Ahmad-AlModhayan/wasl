//! When pairs run without anyone asking (SRS FR-B1, FR-C2): on their interval, and soon after a
//! change in their folder. Folder events are hints only; the scheduled run's full scan is the
//! source of truth, so a missed event costs at most one interval.
//!
//! Events are kept per path until a run that began after them, and finished, takes them. A change
//! while a run is in flight may come after that run's scan, so it stays and runs the pair once more
//! when the run ends, debounced like any change (issue #50). Before a change runs the pair, the
//! paths that are as the last sync left them are dropped (`Engine::as_last_synced`): a run's own
//! downloads pass, and an edit that changes a file's size or modification time does not, even to a
//! file the run just wrote (issue #88). A file modified within 2 s of the last run always counts,
//! since a coarse clock can give a same-size edit the time the run recorded. An event that names no
//! path in the folder (a rescan, an overflow, a watcher error) always counts, and so does a flood
//! of more than `MAX_PATHS` paths.
//!
//! A watcher sees only what happens after it starts, so a pair whose watcher has just started
//! (a new or resumed pair, a daemon that just started) and is not running runs once after the
//! settle time, as if a change that named no path had been seen (issue #38).
//!
//! Some events never come: Windows drops those that don't fit its buffer and says nothing, and a watcher
//! can end unseen. So a while after a folder's last events it is looked over once ([`Checks`]): names,
//! sizes and times against what the last sync left, no file read (the Drive side only in modes that keep
//! the folder in step with Drive; the others wait for the interval). Something that differs, while the
//! watcher said nothing of it, starts the watcher afresh, and the pair runs as for any new watcher.
//! The looks come further and further apart, and stop where the interval takes over: a folder in which
//! nothing happens isn't looked over between its scheduled runs.
//!
//! A run that is skipped (its conditions, device sync off), fails, is blocked or is cancelled takes
//! nothing, and the pair waits `Timing::skip_wait` before it tries again. A partial run takes what
//! was seen before it and also waits, so its failed items are not retried on every tick (one between
//! devices that names its cause doesn't: it has a pause of its own, and the rest goes on). So does one in
//! a folder without Drive that stops to ask about deletions: the rest of its work is done. Each run in
//! a row that fails, is blocked or is cancelled waits longer ([`backoff`]), also once the retries
//! below have given up; a run that succeeds, a change to the pair, an approval or signing in again
//! ends the wait ([`Standing`]).
//!
//! A pair whose own folder wasn't there (a drive unplugged, a folder moved or closed to Wasl) is looked
//! for on every tick, on a thread of its own ([`Looks`]), whoever started the run that found it gone
//! ([`found_gone`]). Until it opens again it isn't watched. Then it
//! is, also when the pair syncs on its interval only, and the pair runs once the folder has been quiet
//! for the settle time: files still being copied back must not be taken for deleted ones.
//!
//! A run that fails for a passing reason (Drive can't be reached, is busy or has a problem) is
//! retried by the engine's one policy (`wasl_proto::retry`): the pair runs again after a pause that
//! grows with each failure, and nothing else starts it meanwhile, so the pause isn't cut short and
//! the tries aren't used up faster than the policy says. When the policy gives up the pair goes back
//! to its interval and its changes.

use crate::daemon::Daemon;
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};
use wasl_core::RunStatus;
use wasl_engine::Trigger;
use wasl_proto::{ErrorKind, RetryPolicy};
use wasl_store::Pair;

/// Global interval when a pair says "follow the global setting" (interval 0).
pub const DEFAULT_INTERVAL_MIN: u32 = 15;
/// How long a folder must be quiet after a change before the pair runs.
pub const SETTLE: Duration = Duration::from_secs(5);
/// How long a pair whose run was skipped waits before it tries again.
pub const SKIP_WAIT: Duration = Duration::from_secs(60);
/// The most paths kept per pair; past it the events count as one that names no path.
pub const MAX_PATHS: usize = 10_000;

#[derive(Debug, Clone, Copy)]
pub struct Timing {
    pub tick: Duration,
    pub settle: Duration,
    pub skip_wait: Duration,
    pub bin_purge_every: Duration,
    /// How long after a folder's last events it is looked over for ones that never came.
    pub check: Duration,
    /// How a failed run is retried: tries and the pause between them.
    pub retry: RetryPolicy,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            tick: Duration::from_secs(2),
            settle: SETTLE,
            skip_wait: SKIP_WAIT,
            bin_purge_every: Duration::from_secs(6 * 3600),
            check: Duration::from_secs(30),
            retry: RetryPolicy::DEFAULT,
        }
    }
}

/// The pair's interval in minutes; 0 means the global setting `interval_minutes`.
pub fn interval_minutes(pair: &Pair, global: Option<u32>) -> u32 {
    if pair.interval_minutes > 0 {
        pair.interval_minutes
    } else {
        global.filter(|m| *m > 0).unwrap_or(DEFAULT_INTERVAL_MIN)
    }
}

/// A pair runs without being asked only once it is on, not paused, and its first plan was seen
/// (a new pair is held for the preview; one whose Drive side alone waits syncs with devices). A start that
/// has not come to its end goes on by itself.
pub fn runs_on_its_own(pair: &Pair) -> bool {
    pair.enabled && !pair.paused && !pair.status.waits_for_preview()
}

/// Whether a pair's scheduled run is due at `now_ms`.
pub fn due(pair: &Pair, global: Option<u32>, now_ms: i64) -> bool {
    if !runs_on_its_own(pair) {
        return false;
    }
    match pair.status.last_run_at {
        None => true,
        Some(last) => now_ms - last >= i64::from(interval_minutes(pair, global)) * 60_000,
    }
}

/// Whether a sync between devices that finished in part still has its pause: the interval doesn't
/// start it before that, or its runs would never count as the tries they are.
fn paused(policy: &RetryPolicy, pair: &Pair, now_ms: i64) -> bool {
    policy.in_part_until(&pair.status).is_some_and(|at| now_ms < at)
}

struct Watching {
    root: PathBuf,
    _watcher: RecommendedWatcher,
}

/// One pair's folder events since a run took them: the paths they named, relative to the pair's
/// folder with `/`, and an event that named none (a rescan, an overflow), each with when it was
/// last seen.
#[derive(Debug, Default)]
struct Seen {
    paths: HashMap<String, Instant>,
    unnamed: Option<Instant>,
}

impl Seen {
    fn latest(&self) -> Option<Instant> {
        self.paths.values().copied().chain(self.unnamed).max()
    }

    /// A run that began at `start` scanned the folder, so it took what was seen before then.
    fn taken_by_run(&mut self, start: Instant) {
        self.paths.retain(|_, t| *t >= start);
        self.unnamed = self.unnamed.filter(|t| *t >= start);
    }

    /// Notes an event seen at `now`: the paths it named, or `None` for one that named none.
    fn note(&mut self, named: Option<Vec<String>>, now: Instant) {
        match named {
            Some(rels) => self.paths.extend(rels.into_iter().map(|r| (r, now))),
            None => self.unnamed = Some(now),
        }
        if self.paths.len() > MAX_PATHS {
            self.paths.clear();
            self.unnamed = Some(now);
        }
    }

    /// Drops the `synced` paths, each found as the last sync left it when seen at its time here.
    /// A path seen again since then stays.
    fn drop_synced(&mut self, synced: &[(String, Instant)]) {
        for (rel, t) in synced {
            if self.paths.get(rel) == Some(t) {
                self.paths.remove(rel);
            }
        }
    }

    fn is_empty(&self) -> bool {
        self.paths.is_empty() && self.unnamed.is_none()
    }
}

type Changes = Arc<Mutex<HashMap<String, Seen>>>;

/// Runs the schedule until the daemon shuts down.
pub async fn run(daemon: Arc<Daemon>, timing: Timing) {
    let changed: Changes = Arc::new(Mutex::new(HashMap::new()));
    // Pairs that wait before they are tried again.
    let retry_at: Arc<Mutex<HashMap<String, Held>>> = Arc::new(Mutex::new(HashMap::new()));
    // Pairs this loop started a run for, until that run's bookkeeping is done.
    let started: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
    let looks = Looks::default();
    let mut checks = Checks::default();
    // Per folder, the answers about deletions between devices that have had a run started for them.
    let mut answered: HashMap<String, HashSet<String>> = HashMap::new();
    let mut watchers: HashMap<String, Watching> = HashMap::new();
    // Watchers on their way, each with the folder it is for.
    let mut starting: HashMap<String, (String, mpsc::Receiver<Option<Watching>>)> = HashMap::new();
    let mut last_purge = Instant::now();
    let mut began = false;

    loop {
        tokio::time::sleep(timing.tick).await;
        let Ok(pairs) = daemon.pairs() else { continue };
        if !began {
            began = true;
            // A start saved before the service ended. A failure the policy retries has its own clock.
            for p in pairs.iter().filter(|p| p.status.drive_start_waits()) {
                if timing.retry.plan(&p.status).is_some() {
                    continue;
                }
                daemon.keep_drive_start(&p.id);
            }
        }
        let global: Option<u32> = daemon
            .store
            .lock()
            .setting("interval_minutes")
            .ok()
            .flatten()
            .and_then(|v| v.parse().ok());

        // Watch exactly the active pairs that sync on change, without those whose folder is gone and
        // with those whose folder has just come back.
        let folders: HashMap<String, Folder> = lock(&retry_at)
            .iter()
            .map(|(id, held)| (id.clone(), held.folder))
            .collect();
        let wanted: HashMap<&str, &Pair> = pairs
            .iter()
            .filter(|p| {
                runs_on_its_own(p)
                    && match folders.get(&p.id) {
                        Some(Folder::Gone) => false,
                        Some(Folder::Back) => true,
                        _ => p.instant_sync,
                    }
            })
            .map(|p| (p.id.as_str(), p))
            .collect();
        watchers.retain(|id, w| {
            wanted
                .get(id.as_str())
                .is_some_and(|p| w.root.as_path() == Path::new(&p.local_root))
        });
        // A pair that stopped syncing on change (paused, instant sync off) leaves its changes to
        // its interval; a moved folder starts afresh.
        starting.retain(|id, (root, _)| wanted.get(id.as_str()).is_some_and(|p| *root == p.local_root));
        checks.0.retain(|id, _| wanted.contains_key(id.as_str()));
        lock(&changed).retain(|id, _| watchers.contains_key(id) || starting.contains_key(id));
        for (id, p) in &wanted {
            if watchers.contains_key(*id) {
                continue;
            }
            let late = starting.contains_key(*id);
            if let Some(w) = started_watcher(&mut starting, id, &p.local_root, &changed) {
                watchers.insert((*id).to_owned(), w);
                // A run in flight scanned after the pair became active, and a change it missed is
                // followed up like any change while it runs; only a pair at rest has a gap, or one whose
                // run may have scanned while its watcher was still on its way.
                if late || !daemon.engine.is_running(id) {
                    catch_up(&changed, id, Instant::now());
                }
            }
        }

        let now = Instant::now();
        let now_ms = {
            use wasl_engine::Clock as _;
            wasl_engine::SystemClock.now_ms()
        };
        let no_sign_in = signed_out(&daemon);
        for p in &pairs {
            if daemon.engine.is_running(&p.id) || lock(&started).contains(&p.id) {
                continue;
            }
            // The person is waiting for what they answered: no wait holds it back, but that for a folder
            // that isn't there.
            let answer = runs_on_its_own(p) && newly_answered(&mut answered, &p.id, answers(&daemon, p));
            if answer {
                lock(&retry_at).remove(&p.id);
            }
            let mut back = false;
            {
                let mut waiting = lock(&retry_at);
                if runs_on_its_own(p) && found_gone(p, waiting.get(&p.id)) {
                    waiting.insert(
                        p.id.clone(),
                        Held {
                            since: now,
                            // Only a look ends this wait: a run before one has answered fails again.
                            until: now + backoff(timing.skip_wait, u32::MAX),
                            failures: 0,
                            as_of: Standing::of(p, &no_sign_in),
                            folder: Folder::Gone,
                            last_run_at: p.status.last_run_at,
                        },
                    );
                }
                if let Some(held) = waiting.get_mut(&p.id) {
                    if matches!(held.folder, Folder::Unsure | Folder::Gone) && runs_on_its_own(p) {
                        let (d, pair) = (daemon.clone(), p.clone());
                        let there =
                            looks.there(&p.local_root, held.since, move || d.engine.folder_opens(&pair));
                        if held.looked(there) {
                            // Never quiet: the pair goes back to its interval after the longest wait.
                            held.since = now;
                            held.until = now + backoff(timing.skip_wait, u32::MAX);
                        }
                    }
                    let last_change = lock(&changed).get(&p.id).and_then(Seen::latest);
                    // Without its watcher it can't be told whether it is quiet.
                    back = runs_on_its_own(p)
                        && !starting.contains_key(&p.id)
                        && held.back_and_quiet(last_change, now, timing.settle);
                    // What it waited for may be over: tried at once, counting afresh.
                    if held.as_of.ended_by(&Standing::of(p, &no_sign_in)) || back {
                        waiting.remove(&p.id);
                    } else if now < held.until {
                        continue;
                    }
                }
            }
            // A passing failure is retried on the policy's clock and nothing else starts the pair
            // before it: not its interval, not a change. One that synced in part, with some of its
            // devices, still runs for a change: that is for the others.
            let retry = timing.retry.plan(&p.status).filter(|_| runs_on_its_own(p));
            let trigger = if answer {
                // Nothing in the folder changes to start it.
                Some(Trigger::Instant)
            } else if retry.is_some_and(|r| r.next_at.is_none_or(|at| now_ms >= at)) {
                Some(Trigger::Schedule)
            } else if runs_on_its_own(p) && daemon.drive_start_due(p) {
                // Its sync with devices has ended, however that went: Drive's turn.
                Some(Trigger::Schedule)
            } else if retry.is_some() && p.status.last_status == Some(RunStatus::Failed) {
                None
            } else if back || (due(p, global, now_ms) && !paused(&timing.retry, p, now_ms)) {
                Some(Trigger::Schedule)
            } else if wanted.contains_key(p.id.as_str())
                && settled(&daemon, &changed, &p.id, now, timing.settle)
            {
                Some(Trigger::Instant)
            } else {
                None
            };
            if watchers.contains_key(&p.id) {
                let events = lock(&changed).get(&p.id).and_then(Seen::latest);
                // A run at another device's word holds the pair's lock and changes files too.
                let running =
                    trigger.is_some() || retry.is_some() || daemon.engine.pair_locks().is_held(&p.id);
                let now_there = match (events.is_some(), running) {
                    (true, _) => Seeing::Events,
                    (false, true) => Seeing::Run,
                    _ => Seeing::Nothing,
                };
                let last = Duration::from_secs(60 * u64::from(interval_minutes(p, global)));
                let (d, id) = (daemon.clone(), p.id.clone());
                let look = move || d.engine.changed_since_last_sync(&id);
                if checks.missed(p, now_there, now, timing.check, last, look) {
                    // Its watcher missed something, so it isn't relied on any longer. The next one
                    // runs the pair to catch up.
                    watchers.remove(&p.id);
                }
            }
            if let Some(trigger) = trigger {
                lock(&started).insert(p.id.clone());
                let d = daemon.clone();
                let id = p.id.clone();
                let (ch, retry) = (changed.clone(), retry_at.clone());
                let (skip_wait, policy) = (timing.skip_wait, timing.retry);
                let as_of = Standing::of(p, &no_sign_in);
                let only_devices = p.route == wasl_core::Route::Devices;
                let pair = p.clone();
                let _started = Started(started.clone(), id.clone());
                tokio::spawn(async move {
                    let _started = _started;
                    let outcome = d.run(&id, trigger).await;
                    // It waits for something else, and may not have come as far as the folder.
                    if back && outcome.status == RunStatus::Skipped && d.engine.look_if_back(&pair).await {
                        d.emit(wasl_ipc::Event::Changed);
                    }
                    // The run's own record says whether the policy retries it.
                    // One in part that names its cause is a device's: that has a pause of its own.
                    let named = |k: ErrorKind| k != ErrorKind::Other;
                    // Names that clash wait for a new name, not for time: the next change counts at once.
                    let clash = |m: &str| wasl_proto::words::names_clash(m).is_some();
                    let in_part = outcome.status == RunStatus::Partial
                        && (outcome.error_kind.is_some_and(named)
                            || outcome.message.as_deref().is_some_and(clash));
                    // Between devices only, a run that stops to ask did the rest of its work: what is left
                    // waits for the answer, and the next change counts at once.
                    let asks = only_devices && outcome.status == RunStatus::Blocked;
                    let retried = in_part
                        || asks
                        || outcome.status == RunStatus::Failed
                            && outcome.error_kind.is_some_and(ErrorKind::transient)
                            && d.store
                                .lock()
                                .get_pair(&id)
                                .ok()
                                .flatten()
                                .is_some_and(|p| policy.plan(&p.status).is_some());
                    let wait = after_run(lock(&ch).get_mut(&id), &outcome, now, retried);
                    // A partial run can still have a success to note (its Drive half): its own
                    // doesn't end the wait.
                    let after = d.store.lock().get_pair(&id).ok().flatten();
                    let last_run_at = after.as_ref().and_then(|p| p.status.last_run_at);
                    let as_of = after.map(|p| Standing {
                        last_success_at: p.status.last_success_at,
                        ..as_of
                    });
                    let mut waiting = lock(&retry);
                    let (before, folder) = waiting
                        .get(&id)
                        .map_or((0, Folder::There), |h| (h.failures, h.folder));
                    match as_of.filter(|_| wait) {
                        Some(as_of) => {
                            let (failures, pause) = match outcome.status {
                                RunStatus::Failed | RunStatus::Blocked | RunStatus::Cancelled => {
                                    (before + 1, backoff(skip_wait, before + 1))
                                }
                                RunStatus::Skipped => (before, skip_wait),
                                _ => (0, skip_wait),
                            };
                            let since = Instant::now();
                            waiting.insert(
                                id,
                                Held {
                                    since,
                                    until: since + pause,
                                    failures,
                                    as_of,
                                    // A skipped run says nothing about the folder.
                                    folder: match outcome.status {
                                        RunStatus::Skipped => folder,
                                        _ => Folder::after(outcome.error_kind),
                                    },
                                    last_run_at,
                                },
                            );
                        }
                        None => {
                            waiting.remove(&id);
                        }
                    }
                });
            }
        }

        if now.duration_since(last_purge) >= timing.bin_purge_every {
            last_purge = now;
            let _ = daemon.engine.purge_expired_bin().await;
        }
    }
}

/// A pair waiting before it is tried again.
struct Held {
    /// When the run that failed ended, or when the folder came back.
    since: Instant,
    until: Instant,
    /// Runs in a row that failed, were blocked or were cancelled.
    failures: u32,
    as_of: Standing,
    folder: Folder,
    /// When the pair had last run, as it stood when this was noted.
    last_run_at: Option<i64>,
}

/// Whether the pair's last run found its folder gone and nothing notes that yet: the person asked for that
/// run, or it was before the service started. Noted once for each run, so that one skipped after the
/// folder came back, which leaves the pair's status as it was, isn't tried again and again.
fn found_gone(p: &Pair, noted: Option<&Held>) -> bool {
    p.status.last_status == Some(RunStatus::Failed)
        && p.status.last_error_kind == Some(ErrorKind::FolderMissing)
        && noted.is_none_or(|h| h.folder == Folder::There && h.last_run_at != p.status.last_run_at)
}

impl Held {
    /// Takes the answer of a look for the folder, and says whether the folder came back.
    fn looked(&mut self, there: Option<bool>) -> bool {
        self.folder = match (there, self.folder) {
            (None, was) => was,
            (Some(false), _) => Folder::Gone,
            (Some(true), Folder::Gone) => Folder::Back,
            (Some(true), _) => Folder::There,
        };
        self.folder == Folder::Back
    }

    /// Whether the folder came back and nothing has changed in it for `settle`.
    fn back_and_quiet(&self, last_change: Option<Instant>, now: Instant, settle: Duration) -> bool {
        let last = last_change.map_or(self.since, |t| t.max(self.since));
        self.folder == Folder::Back && now.saturating_duration_since(last) >= settle
    }
}

/// The pair's own folder, as far as its last run and the looks since then tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Folder {
    There,
    /// The run failed on this device's files; the first look says whether the folder itself is why.
    Unsure,
    /// It can't be opened.
    Gone,
    /// It opens again, and the pair runs once it is quiet.
    Back,
}

impl Folder {
    fn after(failure: Option<ErrorKind>) -> Folder {
        match failure {
            Some(ErrorKind::FolderMissing) => Folder::Gone,
            Some(ErrorKind::Permission | ErrorKind::Io) => Folder::Unsure,
            _ => Folder::There,
        }
    }
}

/// Looks for folders that weren't there. A place that is slow or hangs (a network drive) holds up a
/// thread of its own and never the schedule: each folder, by its path, has at most one look on its way.
#[derive(Default)]
struct Looks(Arc<Mutex<HashMap<String, Look>>>);

#[derive(Default)]
struct Look {
    looking: bool,
    /// When the last look that ended began, and whether the folder opened.
    last: Option<(Instant, bool)>,
    next: Option<Instant>,
}

impl Looks {
    /// Whether the folder opened when it was looked for after `since`; `None` while that isn't known.
    /// Looks again with `opens` unless a look is on its way. A place that takes long to answer is left
    /// alone for ten times as long, up to a minute.
    fn there(
        &self,
        root: &str,
        since: Instant,
        opens: impl FnOnce() -> bool + Send + 'static,
    ) -> Option<bool> {
        let mut all = lock(&self.0);
        let look = all.entry(root.to_owned()).or_default();
        let known = look
            .last
            .filter(|(began, _)| *began >= since)
            .map(|(_, there)| there);
        let began = Instant::now();
        if known != Some(true) && !look.looking && look.next.is_none_or(|t| began >= t) {
            let (looks, root) = (self.0.clone(), root.to_owned());
            let thread = std::thread::Builder::new().spawn(move || {
                let there = opens();
                let ended = Instant::now();
                let look = Look {
                    looking: false,
                    last: Some((began, there)),
                    next: Some(ended + (10 * (ended - began)).min(Duration::from_secs(60))),
                };
                lock(&looks).insert(root, look);
            });
            look.looking = thread.is_ok();
        }
        known
    }
}

/// The answers about deletions between devices that wait in `p` for a run to carry them out: the device
/// each is about, or "" for files gone from here.
fn answers(daemon: &Daemon, p: &Pair) -> HashSet<String> {
    if p.route == wasl_core::Route::Drive {
        return HashSet::new();
    }
    let holds = daemon.store.lock().device_holds(&p.id).unwrap_or_default();
    let from = holds.from.into_iter().filter(|(_, r)| r.answer.is_some());
    let here = holds.here_answer.map(|_| String::new());
    from.map(|(d, _)| d).chain(here).collect()
}

/// Whether there is an answer no run was started for. One about a device that is away stays until that
/// is back, and starts no run after run.
fn newly_answered(
    started: &mut HashMap<String, HashSet<String>>,
    id: &str,
    answers: HashSet<String>,
) -> bool {
    let new = started
        .get(id)
        .map_or(!answers.is_empty(), |s| !answers.is_subset(s));
    match answers.is_empty() {
        true => started.remove(id),
        false => started.insert(id.to_owned(), answers),
    };
    new
}

/// When each watched folder is looked over for changes its watcher missed.
#[derive(Default)]
struct Checks(HashMap<String, Check>);

/// What goes on in a folder while its next look waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Seeing {
    /// Its watcher has given events: the looks start over.
    Events,
    /// A run is on or about to start. One that brings no events changed nothing here, so the looks go
    /// on where they were.
    Run,
    Nothing,
}

struct Check {
    next: Instant,
    /// How long after this look the next one comes.
    pause: Duration,
    looking: Option<Looking>,
    /// The differences a run was started for already. A run can leave some for good (a name that
    /// clashes), and they are no reason to start another.
    known: Option<u64>,
}

/// A look on its way, on a thread of its own: a slow place never holds up the schedule.
struct Looking {
    began: Instant,
    answer: mpsc::Receiver<Option<u64>>,
    /// Something went on in the folder meanwhile, so what the look finds says nothing. It is still
    /// waited for: a place that hangs gets one look at a time.
    stale: bool,
}

impl Checks {
    /// Whether the last look at `p`'s folder found something its watcher missed. Starts the next look
    /// when it is time: `first` after the last events, then twice as long after each, until `last`, when
    /// the pair's interval does the same.
    fn missed(
        &mut self,
        p: &Pair,
        seeing: Seeing,
        now: Instant,
        first: Duration,
        last: Duration,
        look: impl FnOnce() -> Option<u64> + Send + 'static,
    ) -> bool {
        let check = self.0.entry(p.id.clone()).or_insert_with(|| Check {
            next: now + first,
            pause: first,
            looking: None,
            known: None,
        });
        if seeing != Seeing::Nothing {
            check.next = check.next.max(now + first);
            if let Some(l) = &mut check.looking {
                l.stale = true;
            }
        }
        if seeing == Seeing::Events {
            (check.next, check.pause) = (now + first, first);
        }
        if let Some(l) = &check.looking {
            let differs = match l.answer.try_recv() {
                Err(mpsc::TryRecvError::Empty) => return false,
                other => other.ok().flatten(),
            };
            // A folder that takes long to look over is left alone for much longer.
            let long = now.saturating_duration_since(l.began) * 100;
            let stale = l.stale;
            check.looking = None;
            if stale {
                check.next = check.next.max(now + long);
                return false;
            }
            check.pause = (check.pause * 2).max(long);
            check.next = now + check.pause;
            let new = differs.is_some() && differs != check.known;
            check.known = differs;
            return new;
        }
        if seeing == Seeing::Nothing && now >= check.next && check.pause < last {
            let (tx, answer) = mpsc::channel();
            let thread = std::thread::Builder::new().spawn(move || {
                let _ = tx.send(look());
            });
            if thread.is_ok() {
                check.looking = Some(Looking {
                    began: now,
                    answer,
                    stale: false,
                });
            }
        }
        false
    }
}

/// What a person can do that ends a wait early, as it stood when the run began: something done while
/// the run was on its way counts too.
struct Standing {
    /// The pair as the person set it, without its status.
    settings: Pair,
    hold_for_preview: bool,
    approve_once: bool,
    /// A stop waits for the person: a yes to one between devices ends it without `approve_once`.
    pending_approval: bool,
    last_success_at: Option<i64>,
    signed_out: bool,
}

impl Standing {
    fn of(p: &Pair, signed_out: &HashSet<String>) -> Standing {
        Standing {
            settings: Pair {
                status: Default::default(),
                ..p.clone()
            },
            hold_for_preview: p.status.hold_for_preview,
            approve_once: p.status.approve_once,
            pending_approval: p.status.pending_approval,
            last_success_at: p.status.last_success_at,
            signed_out: p.account_id.as_ref().is_some_and(|a| signed_out.contains(a)),
        }
    }

    /// Whether the wait is over: the pair was changed, paused, resumed, approved or started, a run
    /// succeeded, or its account was signed in again. The other way round (a run used up the
    /// approval, the account now needs signing in) is no reason to try again, and is kept so that
    /// the next approval or sign-in is seen.
    fn ended_by(&mut self, now: &Standing) -> bool {
        let over = self.settings != now.settings
            || self.last_success_at != now.last_success_at
            || (self.hold_for_preview && !now.hold_for_preview)
            || (!self.approve_once && now.approve_once)
            || (self.pending_approval && !now.pending_approval)
            || (self.signed_out && !now.signed_out);
        self.hold_for_preview = now.hold_for_preview;
        self.approve_once = now.approve_once;
        self.pending_approval = now.pending_approval;
        self.signed_out = now.signed_out;
        over
    }
}

/// The accounts waiting to be signed in again.
fn signed_out(daemon: &Daemon) -> HashSet<String> {
    daemon
        .store
        .lock()
        .accounts_to_sign_in()
        .map(|accounts| accounts.into_iter().map(|(id, _)| id).collect())
        .unwrap_or_default()
}

/// How long a pair waits after its `failures`th run in a row that got nowhere: with a `skip_wait`
/// of a minute, 1, 2, 5 and then 15 minutes.
fn backoff(skip_wait: Duration, failures: u32) -> Duration {
    const STEPS: [u32; 4] = [1, 2, 5, 15];
    let step = usize::try_from(failures.saturating_sub(1)).unwrap_or(usize::MAX);
    skip_wait * STEPS[step.min(STEPS.len() - 1)]
}

/// Books a run's outcome and says whether the pair waits before trying again. A run that finished
/// (in full or in part) took what was seen before it began at `start`; a partial one waits. A run
/// that failed, was blocked or cancelled, or was skipped took nothing and waits, unless the skip
/// was for a run already in flight, which is followed like any run. One that is retried after a pause
/// of its own (`retried`: by the policy, or by the devices) takes no `skip_wait`.
fn after_run(
    seen: Option<&mut Seen>,
    outcome: &wasl_engine::RunOutcome,
    start: Instant,
    retried: bool,
) -> bool {
    match outcome.status {
        RunStatus::Success | RunStatus::Partial | RunStatus::Blocked
            if retried || outcome.status != RunStatus::Blocked =>
        {
            if let Some(seen) = seen {
                seen.taken_by_run(start);
            }
            outcome.status == RunStatus::Partial && !retried
        }
        RunStatus::Skipped => outcome.message.as_deref() != Some(wasl_engine::ALREADY_RUNNING),
        RunStatus::Failed if retried => false,
        _ => true,
    }
}

/// Whether the pair's folder changed and has been quiet for `settle` since. The paths as the last
/// sync left them go first; when nothing is left, there is nothing to run for. They are checked
/// off the lock, so the watcher's callbacks don't wait on the store and the disk.
fn settled(
    daemon: &Daemon,
    changed: &Mutex<HashMap<String, Seen>>,
    id: &str,
    now: Instant,
    settle: Duration,
) -> bool {
    let snapshot: Vec<(String, Instant)> = {
        let ch = lock(changed);
        let Some(seen) = ch.get(id) else {
            return false;
        };
        if seen
            .latest()
            .is_none_or(|t| now.saturating_duration_since(t) < settle)
        {
            return false;
        }
        if seen.unnamed.is_some() {
            return true;
        }
        seen.paths.iter().map(|(r, t)| (r.clone(), *t)).collect()
    };
    let synced: Vec<(String, Instant)> = snapshot
        .into_iter()
        .filter(|(rel, _)| daemon.engine.as_last_synced(id, rel))
        .collect();
    let mut ch = lock(changed);
    let Some(seen) = ch.get_mut(id) else {
        return false;
    };
    seen.drop_synced(&synced);
    if seen.is_empty() {
        ch.remove(id);
        return false;
    }
    true
}

/// A watcher only sees what happens after it starts, and the pair's last run scanned before that:
/// a file saved in between would wait for the interval (issue #38). So a new watcher on a pair at
/// rest notes one change that names no path, and the pair runs once after the settle time to catch
/// up. This also covers a daemon that was not running, and a pair that was paused or had instant
/// sync off.
fn catch_up(changed: &Mutex<HashMap<String, Seen>>, id: &str, now: Instant) {
    lock(changed).entry(id.to_owned()).or_default().note(None, now);
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Keeps a pair marked started until its run task ends, even if the run panics.
struct Started(Arc<Mutex<HashSet<String>>>, String);

impl Drop for Started {
    fn drop(&mut self) {
        lock(&self.0).remove(&self.1);
    }
}

/// `path` relative to the first of `roots` it is under, with `/`; `None` outside them.
fn rel_in(roots: &[PathBuf], path: &Path) -> Option<String> {
    let rest = roots.iter().find_map(|r| path.strip_prefix(r).ok())?;
    let parts: Option<Vec<&str>> = rest
        .components()
        .map(|c| match c {
            Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect();
    Some(parts?.join("/"))
}

fn is_part(p: &Path) -> bool {
    p.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with(wasl_fs::PART_SUFFIX))
}

/// The watcher of `id`'s folder once it has started. It is started on a thread of its own, waited for
/// only a moment: a slow or hanging place takes as long as it likes and the schedule goes on.
fn started_watcher(
    starting: &mut HashMap<String, (String, mpsc::Receiver<Option<Watching>>)>,
    id: &str,
    root: &str,
    changed: &Changes,
) -> Option<Watching> {
    let answer = match starting.get(id) {
        Some((_, watcher)) => watcher.try_recv().map_err(|e| e == mpsc::TryRecvError::Empty),
        None => {
            let (tx, watcher) = mpsc::channel();
            let (i, r, ch) = (id.to_owned(), root.to_owned(), changed.clone());
            let thread = std::thread::Builder::new().spawn(move || {
                let _ = tx.send(watch(&i, &r, ch));
            });
            thread.ok()?;
            let answer = watcher
                .recv_timeout(Duration::from_millis(50))
                .map_err(|e| e == mpsc::RecvTimeoutError::Timeout);
            starting.insert(id.to_owned(), (root.to_owned(), watcher));
            answer
        }
    };
    // Still on its way: asked again on the next tick.
    if answer.as_ref().is_err_and(|waiting| *waiting) {
        return None;
    }
    starting.remove(id);
    answer.ok().flatten()
}

fn watch(pair_id: &str, root: &str, changed: Changes) -> Option<Watching> {
    let id = pair_id.to_owned();
    // Events can name the folder by its resolved path (macOS gives /private/var for /var).
    let mut roots = vec![PathBuf::from(root)];
    if let Ok(real) = std::fs::canonicalize(root)
        && real != roots[0]
    {
        roots.push(real);
    }
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        // A watcher error may have lost events: it counts as a rescan.
        let named: Option<Vec<String>> = match res {
            Err(_) => None,
            Ok(ev) => {
                if matches!(ev.kind, notify::EventKind::Access(_)) {
                    return;
                }
                // Wasl's own partial downloads are not changes.
                if !ev.paths.is_empty() && ev.paths.iter().all(|p| is_part(p)) {
                    return;
                }
                if ev.need_rescan() || ev.paths.is_empty() {
                    None
                } else {
                    ev.paths
                        .iter()
                        .filter(|p| !is_part(p))
                        .map(|p| rel_in(&roots, p))
                        .collect()
                }
            }
        };
        let now = Instant::now();
        let mut ch = changed.lock().unwrap_or_else(|e| e.into_inner());
        ch.entry(id.clone()).or_default().note(named, now);
    })
    .ok()?;
    watcher.watch(Path::new(root), RecursiveMode::Recursive).ok()?;
    Some(Watching {
        root: PathBuf::from(root),
        _watcher: watcher,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn pair(interval: u32, last: Option<i64>) -> Pair {
        let mut p = Pair::new("p", "P", "/tmp/p");
        p.interval_minutes = interval;
        p.status.last_run_at = last;
        p
    }

    #[test]
    fn a_pair_is_due_on_its_interval_or_the_global_one() {
        let now = 10_000_000;
        assert!(due(&pair(5, None), None, now), "never ran");
        assert!(!due(&pair(5, Some(now - 4 * 60_000)), None, now));
        assert!(due(&pair(5, Some(now - 5 * 60_000)), None, now));
        assert!(
            !due(&pair(0, Some(now - 14 * 60_000)), None, now),
            "global default 15"
        );
        assert!(due(&pair(0, Some(now - 30 * 60_000)), Some(30), now));
        let mut paused = pair(5, None);
        paused.paused = true;
        assert!(!due(&paused, None, now));
        let mut held = pair(5, None);
        held.status.hold_for_preview = true;
        assert!(!due(&held, None, now), "a new pair waits for its preview");
        held.status.approve_once = true;
        assert!(due(&held, None, now), "its start stands until it is done");
    }

    /// The looks a folder at rest gets: at which second each began, with `answers` as what they find, and
    /// the seconds at which something was missed.
    fn checked(p: &Pair, answers: &[Option<u64>], seconds: u64) -> (Vec<u64>, Vec<u64>) {
        let (mut checks, t0) = (Checks::default(), Instant::now());
        let (first, last) = (Duration::from_secs(30), Duration::from_secs(900));
        let looked = Arc::new(AtomicUsize::new(0));
        let (mut began, mut missed) = (Vec::new(), Vec::new());
        for s in 0..seconds {
            let now = t0 + Duration::from_secs(s);
            let (n, all) = (looked.clone(), answers.to_vec());
            let look = move || {
                let i = n.fetch_add(1, Ordering::SeqCst);
                all.get(i).copied().flatten()
            };
            // The first five seconds have the last run's events, and a scheduled run every 15 minutes
            // finds nothing.
            let seeing = match s {
                0..5 => Seeing::Events,
                _ if s % 900 < 3 => Seeing::Run,
                _ => Seeing::Nothing,
            };
            if checks.missed(p, seeing, now, first, last, look) {
                missed.push(s);
            }
            if let Some(l) = checks.0.get("p").and_then(|c| c.looking.as_ref())
                && l.began == now
            {
                began.push(s);
                while looked.load(Ordering::SeqCst) < began.len() {
                    std::thread::sleep(Duration::from_millis(1));
                }
                // The answer is sent right after.
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        (began, missed)
    }

    #[test]
    fn a_quiet_folder_is_looked_over_a_few_times_and_then_left_to_its_interval() {
        let (began, missed) = checked(&pair(15, Some(1)), &[], 4 * 3600);
        assert_eq!(Vec::<u64>::new(), missed);
        assert_eq!(34, began[0], "half a minute after its last events");
        assert!((3..=6).contains(&began.len()), "{began:?}");
        assert!(*began.last().unwrap() < 1800, "{began:?}");
    }

    #[test]
    fn an_answer_starts_one_run() {
        let mut started = HashMap::new();
        let mut each =
            |a: &[&str]| newly_answered(&mut started, "p", a.iter().map(|d| (*d).to_owned()).collect());
        assert!(!each(&[]));
        assert!(each(&["away"]));
        assert!(!each(&["away"]), "its device is away, and the answer stays");
        assert!(each(&["away", ""]), "a second one");
        assert!(!each(&["away"]));
        assert!(each(&["other"]), "one went and another came between two looks");
        assert!(!each(&[]));
        assert!(each(&["other"]));
    }

    #[test]
    fn a_folder_that_hangs_gets_one_look_at_a_time() {
        let (mut checks, t0, p) = (Checks::default(), Instant::now(), pair(15, Some(1)));
        let (first, last) = (Duration::from_secs(30), Duration::from_secs(900));
        let looks = Arc::new(AtomicUsize::new(0));
        let (hold, held) = mpsc::channel::<()>();
        let held = Arc::new(Mutex::new(held));
        for s in 0..600 {
            // Events come and go while the first look hangs.
            let seeing = if s % 100 < 5 {
                Seeing::Events
            } else {
                Seeing::Nothing
            };
            let (n, h) = (looks.clone(), held.clone());
            let look = move || {
                n.fetch_add(1, Ordering::SeqCst);
                let _ = lock(&h).recv();
                Some(1)
            };
            assert!(!checks.missed(&p, seeing, t0 + Duration::from_secs(s), first, last, look));
        }
        while looks.load(Ordering::SeqCst) == 0 {
            std::thread::sleep(Duration::from_millis(5));
        }
        // Time for a second one to show itself.
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(1, looks.load(Ordering::SeqCst));
        drop(hold);
    }

    #[test]
    fn what_the_watcher_missed_is_found_once() {
        // Found at the second look; what a run can't settle is still there after it.
        let (began, missed) = checked(&pair(15, Some(1)), &[None, Some(7), Some(7), Some(8)], 3600);
        assert_eq!(2, missed.len(), "7 once, then 8: {missed:?} of {began:?}");
        assert_eq!(began[1] + 1, missed[0]);
        assert_eq!(began[3] + 1, missed[1]);
    }

    fn seen(paths: &[(&str, Instant)], unnamed: Option<Instant>) -> Seen {
        Seen {
            paths: paths.iter().map(|(p, t)| ((*p).to_owned(), *t)).collect(),
            unnamed,
        }
    }

    #[test]
    fn a_run_takes_what_was_seen_before_it_began_and_leaves_the_rest() {
        let start = Instant::now();
        let (before, during) = (start - Duration::from_secs(1), start + Duration::from_secs(1));
        let mut s = seen(&[("a.txt", before), ("b.txt", during)], Some(before));
        s.taken_by_run(start);
        assert_eq!(vec!["b.txt"], s.paths.keys().collect::<Vec<_>>());
        assert_eq!(None, s.unnamed);
        assert_eq!(Some(during), s.latest());
        s.taken_by_run(during + Duration::from_secs(1));
        assert!(
            s.is_empty(),
            "the follow-up run takes the change made during the first"
        );
    }

    #[test]
    fn a_runs_own_writes_are_dropped_and_a_persons_edits_are_kept() {
        let t = Instant::now();
        let mut s = seen(&[("downloaded.txt", t), ("edited.txt", t)], None);
        s.drop_synced(&[("downloaded.txt".to_owned(), t)]);
        assert_eq!(vec!["edited.txt"], s.paths.keys().collect::<Vec<_>>());
        s.drop_synced(&[("edited.txt".to_owned(), t)]);
        assert!(s.is_empty());
    }

    #[test]
    fn a_path_seen_again_while_it_was_checked_is_kept() {
        let t = Instant::now();
        let later = t + Duration::from_millis(10);
        let mut s = seen(&[("a.txt", later)], None);
        s.drop_synced(&[("a.txt".to_owned(), t)]);
        assert_eq!(vec!["a.txt"], s.paths.keys().collect::<Vec<_>>());
    }

    #[test]
    fn an_event_that_names_no_path_is_never_taken_for_an_own_write() {
        let t = Instant::now();
        let mut s = seen(&[("downloaded.txt", t)], Some(t));
        s.drop_synced(&[("downloaded.txt".to_owned(), t)]);
        assert!(!s.is_empty(), "a rescan still runs the pair");
        assert_eq!(Some(t), s.latest());
    }

    #[test]
    fn a_new_watcher_leaves_one_change_that_names_no_path_for_the_pair_to_catch_up_on() {
        let changed = Mutex::new(HashMap::new());
        let t = Instant::now();
        catch_up(&changed, "p", t);
        let ch = lock(&changed);
        let seen = &ch["p"];
        assert_eq!(Some(t), seen.unnamed, "settled() runs the pair for it");
        assert!(seen.paths.is_empty());
    }

    #[test]
    fn a_flood_of_paths_counts_as_one_event_that_names_none() {
        let t = Instant::now();
        let mut s = Seen::default();
        s.note(Some((0..MAX_PATHS).map(|i| format!("{i}.txt")).collect()), t);
        assert_eq!(MAX_PATHS, s.paths.len());
        assert_eq!(None, s.unnamed);
        let later = t + Duration::from_millis(10);
        s.note(Some(vec!["one-more.txt".to_owned()]), later);
        assert!(s.paths.is_empty(), "the paths are let go");
        assert_eq!(Some(later), s.unnamed);
        s.note(None, later);
        assert_eq!(Some(later), s.latest());
    }

    fn outcome(status: RunStatus, message: Option<&str>) -> wasl_engine::RunOutcome {
        wasl_engine::RunOutcome {
            run_id: String::new(),
            status,
            message: message.map(str::to_owned),
            summary: None,
            error_kind: None,
            blocker: None,
        }
    }

    #[test]
    fn a_skipped_run_takes_no_changes_and_the_pair_waits_before_trying_again() {
        let start = Instant::now();
        let mut s = seen(&[("a.txt", start - Duration::from_secs(1))], None);
        let skipped = outcome(RunStatus::Skipped, Some(wasl_engine::CONDITIONS_MESSAGE));
        assert!(after_run(Some(&mut s), &skipped, start, false), "the pair waits");
        assert!(!s.is_empty(), "the change waits for a run that happens");
        let done = outcome(RunStatus::Success, None);
        assert!(!after_run(Some(&mut s), &done, start, false));
        assert!(s.is_empty(), "the run took it");
        assert!(!after_run(None, &done, start, false));
    }

    #[test]
    fn a_run_that_did_not_finish_takes_no_changes_and_the_pair_waits() {
        let start = Instant::now();
        for status in [RunStatus::Failed, RunStatus::Blocked, RunStatus::Cancelled] {
            let mut s = seen(&[("a.txt", start - Duration::from_secs(1))], None);
            assert!(
                after_run(Some(&mut s), &outcome(status, None), start, false),
                "{status:?}"
            );
            assert!(
                !s.is_empty(),
                "{status:?} keeps the change for a run that finishes"
            );
        }
    }

    #[test]
    fn a_partial_run_takes_the_changes_and_the_pair_waits() {
        let start = Instant::now();
        let mut s = seen(&[("a.txt", start - Duration::from_secs(1))], None);
        let partial = outcome(RunStatus::Partial, Some("1 item failed"));
        assert!(
            after_run(Some(&mut s), &partial, start, false),
            "no retry on every tick"
        );
        assert!(s.is_empty());
        assert!(
            !after_run(Some(&mut s), &partial, start, true),
            "it has its own pause"
        );
    }

    #[test]
    fn a_failure_the_policy_retries_waits_by_the_policy_not_by_skip_wait() {
        let start = Instant::now();
        let mut s = seen(&[("a.txt", start - Duration::from_secs(1))], None);
        let failed = outcome(RunStatus::Failed, Some("offline"));
        assert!(!after_run(Some(&mut s), &failed, start, true));
        assert!(!s.is_empty(), "the change waits for a run that finishes");
        assert!(
            after_run(Some(&mut s), &failed, start, false),
            "once it has given up"
        );
    }

    fn failing(kind: wasl_proto::ErrorKind, failures: u32, at: i64) -> Pair {
        let mut p = pair(5, Some(at));
        p.status.last_status = Some(RunStatus::Failed);
        p.status.last_error_kind = Some(kind);
        p.status.consecutive_failures = failures;
        p
    }

    #[test]
    fn a_passing_failure_is_planned_by_the_policy_and_a_lasting_one_is_not() {
        let policy = RetryPolicy::DEFAULT;
        let net = failing(wasl_proto::ErrorKind::Network, 1, 1_000);
        assert_eq!(Some(31_000), policy.plan(&net.status).and_then(|r| r.next_at));
        let auth = failing(wasl_proto::ErrorKind::Auth, 1, 1_000);
        assert_eq!(None, policy.plan(&auth.status));
        let done = failing(
            wasl_proto::ErrorKind::Network,
            wasl_proto::retry::MAX_TRIES,
            1_000,
        );
        assert_eq!(None, policy.plan(&done.status), "it gave up");
    }

    #[test]
    fn the_interval_does_not_cut_the_pause_of_a_run_in_part_short() {
        const MIN: i64 = 60_000;
        let policy = RetryPolicy::DEFAULT;
        let mut p = failing(wasl_proto::ErrorKind::Network, 4, 0);
        p.status.last_status = Some(RunStatus::Partial);
        assert!(due(&p, None, 20 * MIN) && paused(&policy, &p, 20 * MIN));
        assert!(!paused(&policy, &p, 30 * MIN), "the fifth try comes");
        p.status.last_error_kind = Some(wasl_proto::ErrorKind::Other);
        assert!(!paused(&policy, &p, 20 * MIN), "a Drive run keeps its interval");
    }

    #[test]
    fn each_failure_in_a_row_waits_longer_up_to_a_limit() {
        let minute = Duration::from_secs(60);
        let waits: Vec<u64> = (1..=6).map(|n| backoff(minute, n).as_secs() / 60).collect();
        assert_eq!(vec![1, 2, 5, 15, 15, 15], waits);
        assert_eq!(15 * minute, backoff(minute, u32::MAX));
    }

    fn held(kind: ErrorKind) -> Held {
        let since = Instant::now();
        Held {
            since,
            until: since + Duration::from_secs(900),
            failures: 4,
            as_of: Standing::of(&pair(5, None), &HashSet::new()),
            folder: Folder::after(Some(kind)),
            last_run_at: None,
        }
    }

    #[test]
    fn only_a_folder_that_was_not_there_can_come_back() {
        let mut unplugged = held(ErrorKind::FolderMissing);
        assert!(!unplugged.looked(None), "not known yet");
        assert!(!unplugged.looked(Some(false)));
        assert!(unplugged.looked(Some(true)));

        let mut closed = held(ErrorKind::Permission);
        assert!(!closed.looked(Some(false)));
        assert!(closed.looked(Some(true)), "made readable");

        // The folder opens, so something else failed the run: nothing to look for.
        let mut one_file = held(ErrorKind::Io);
        assert!(!one_file.looked(Some(true)));
        assert_eq!(Folder::There, one_file.folder);
        assert_eq!(Folder::There, held(ErrorKind::Quota).folder);
    }

    #[test]
    fn a_folder_still_being_copied_back_is_left_alone_until_it_is_quiet() {
        let s = Duration::from_secs(1);
        let mut h = held(ErrorKind::FolderMissing);
        let back = h.since;
        assert!(!h.back_and_quiet(None, back + 60 * s, 5 * s), "not back yet");
        assert!(h.looked(Some(true)));
        assert!(!h.back_and_quiet(None, back + 4 * s, 5 * s));
        assert!(h.back_and_quiet(None, back + 5 * s, 5 * s));
        assert!(!h.back_and_quiet(Some(back + 57 * s), back + 60 * s, 5 * s));
        assert!(h.back_and_quiet(Some(back + 57 * s), back + 62 * s, 5 * s));
    }

    /// Counts its looks; each says the folder isn't there.
    fn counted(looks: &Arc<AtomicUsize>) -> impl FnOnce() -> bool + Send + 'static {
        let looks = looks.clone();
        move || {
            looks.fetch_add(1, Ordering::SeqCst);
            false
        }
    }

    /// Asks until the look on its way has ended.
    fn known(looks: &Looks, since: Instant, again: &Arc<AtomicUsize>) -> bool {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(there) = looks.there("p", since, counted(again)) {
                return there;
            }
            assert!(Instant::now() < deadline, "not within a minute");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_place_that_hangs_is_looked_at_once_and_not_waited_for() {
        let (looks, since) = (Looks::default(), Instant::now());
        let (answer, wait) = mpsc::channel::<bool>();
        let again = Arc::new(AtomicUsize::new(0));
        assert_eq!(None, looks.there("p", since, move || wait.recv().unwrap()));
        for _ in 0..50 {
            assert_eq!(None, looks.there("p", since, counted(&again)));
        }
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(0, again.load(Ordering::SeqCst), "one look at a time");
        answer.send(true).unwrap();
        assert!(known(&looks, since, &again));
    }

    #[test]
    fn a_look_from_before_the_run_failed_says_nothing_and_a_slow_place_is_left_alone() {
        let (looks, since) = (Looks::default(), Instant::now());
        let slow = || {
            std::thread::sleep(Duration::from_millis(500));
            false
        };
        let again = Arc::new(AtomicUsize::new(0));
        assert_eq!(None, looks.there("p", since, slow));
        assert!(!known(&looks, since, &again));
        // Half a second to answer: left alone for five, also by the wait of a later run.
        assert_eq!(None, looks.there("p", Instant::now(), counted(&again)));
        assert_eq!(Some(false), looks.there("p", since, counted(&again)));
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(0, again.load(Ordering::SeqCst), "too soon");
        let next = lock(&looks.0)["p"].next.unwrap();
        assert!(next > since + Duration::from_secs(5) && next < Instant::now() + Duration::from_secs(61));
    }

    #[test]
    fn a_wait_ends_with_what_a_person_does_and_not_with_a_failed_run() {
        let (none, a_out) = (HashSet::new(), HashSet::from(["a".to_owned()]));
        let mut p = pair(5, Some(1_000));
        p.account_id = Some("a".into());

        for change in [
            (|p: &mut Pair| p.enabled = false) as fn(&mut Pair),
            |p| p.paused = true,
            |p| p.size_limit += 1,
            |p| p.status.approve_once = true,
            |p| p.status.last_success_at = Some(3_000),
        ] {
            let mut q = p.clone();
            change(&mut q);
            assert!(Standing::of(&p, &none).ended_by(&Standing::of(&q, &none)));
        }

        // A run that began with an approval, used it up, was blocked and found no sign-in.
        p.status.approve_once = true;
        let mut wait = Standing::of(&p, &none);
        p.status.approve_once = false;
        p.status.last_run_at = Some(2_000);
        p.status.last_error = Some("failed again".into());
        p.status.pending_approval = true;
        assert!(
            !wait.ended_by(&Standing::of(&p, &a_out)),
            "a failed run ends nothing"
        );
        assert!(wait.ended_by(&Standing::of(&p, &none)), "signed in again");
        p.status.approve_once = true;
        assert!(wait.ended_by(&Standing::of(&p, &none)), "approved again");
    }

    #[test]
    fn a_skip_for_a_run_already_in_flight_does_not_make_the_pair_wait() {
        let start = Instant::now();
        let mut s = seen(&[("a.txt", start - Duration::from_secs(1))], None);
        let busy = outcome(RunStatus::Skipped, Some(wasl_engine::ALREADY_RUNNING));
        assert!(!after_run(Some(&mut s), &busy, start, false));
        assert!(!s.is_empty(), "the run in flight is followed like any run");
    }

    #[test]
    fn event_paths_are_made_relative_to_the_folder_or_its_resolved_path() {
        let roots = [PathBuf::from("/var/x/Sync"), PathBuf::from("/private/var/x/Sync")];
        assert_eq!(
            Some("a/b.txt".to_owned()),
            rel_in(&roots, Path::new("/private/var/x/Sync/a/b.txt"))
        );
        assert_eq!(
            Some("c.txt".to_owned()),
            rel_in(&roots, Path::new("/var/x/Sync/c.txt"))
        );
        assert_eq!(Some(String::new()), rel_in(&roots, Path::new("/var/x/Sync")));
        assert_eq!(None, rel_in(&roots, Path::new("/var/x/Other/c.txt")));
    }
}
