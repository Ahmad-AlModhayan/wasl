//! Sync between devices (docs/DEVICE_SYNC.md §4–6): turning the pair folder into versions,
//! pulling what a peer changed, and answering peers.
//!
//! A [`DeviceSync`] works on one pair. [`DeviceSync::scan`] hashes what changed on disk (BLAKE3,
//! and a chunk list per file) into this device's index. [`DeviceSync::pull`] reads a peer's
//! changes since the last pull, plans them with [`wasl_core::nway::plan_with`] and applies them:
//! a file is built from chunks already here where it can be (an edit costs its changed chunks;
//! a moved or copied file costs nothing) and from the peer for the rest, checked chunk by chunk
//! and as a whole, then installed in one rename. Nothing local is overwritten or deleted without
//! going through the bin, and a local file that changed since the last scan is left alone until
//! the next scan has recorded it. [`DeviceService`] answers peers from the same store.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use wasl_chunk::{ChunkList, ChunkLocation, ChunkParams, ChunkSource, Hash, plan_fetch};
use wasl_core::guards::{self, Stop};
use wasl_core::names::{NameRules, to_local_name_with};
use wasl_core::nway::{
    ConflictMode, Index, IndexEntry, ScanChanges, Scanned, Step, Version, conflict_key, is_racy,
    numbered_conflict_key, plan_with,
};
use wasl_core::vv::{Causality, ShortId, VersionVector};
use wasl_core::{Action, LocalEntry, PlanSummary, RemoteEntry, SyncPlan};
use wasl_fs::{FsEntry, LocalFs, ReadablePath};
use wasl_ignore::{FileKind, IgnoreRules};
use wasl_net::{DeviceId, IndexPage, Offer, PeerError, PeerLink, PeerResult, PeerService, ShareId};
use wasl_proto::words::{Lang, Values};
use wasl_proto::{Note, PlanReason, ReasonWords};
use wasl_store::{
    Answer, ConflictRecord, OLD_INDEX_LIMIT, OVERWRITTEN, Pair, Reading, ReadingNote, ScanNotes, SharedStore,
    Shown, StopAt, Store,
};

use crate::apply::{Apply, remove_folder};
use crate::device_runs::{DeviceRun, DeviceRuns};
use crate::engine::{Preview, PreviewWatch};
use crate::error::{EngineError, Result};
use crate::file_list::{FileList, Pulled};
use crate::support::{CancelToken, Clock, Phase, SystemClock, new_id};
use futures_util::StreamExt;

/// The chunking scheme a pair's stored chunk lists follow (`wasl_chunk::ChunkParams::for_size`);
/// a pair recorded under an older one is cut again once.
const CHUNK_TIER: &str = "2";

/// Chunks requested at once from a peer while building a file of at most 16 MiB (chunks up to
/// 256 KiB), and while building a larger one (chunks up to 16 MiB).
const FETCH_AHEAD_SMALL: usize = 8;
const FETCH_AHEAD_LARGE: usize = 3;

/// How long a deletion is remembered, so a peer that was away brings nothing back (ms).
pub const TOMBSTONE_RETENTION_MS: i64 = 90 * 24 * 3600 * 1000;

/// Index entries asked for per page.
const PAGE: usize = 1024;

/// Most index entries one pull collects from a peer before acting on them; the rest is read from
/// where it stopped at the next run (security review 2026-10: a peer that never stops paging
/// cannot make this device hold its whole index, or more, in memory).
pub const MAX_PULL_ENTRIES: usize = 200_000;
/// Most bytes of index entries (keys and versions, roughly) one pull collects from a peer.
pub const MAX_PULL_BYTES: usize = 128 << 20;
/// How many times more a pull collects that much, while a renamed folder's old names are still to come.
const MORE_FOR_A_RENAME: usize = 2;

/// What a scan changed.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ScanReport {
    pub changed: usize,
    /// Of those, what was changed on this device since the last scan, a move once
    /// ([`wasl_store::RunStats::changed_here`]): nothing at the first look at the folder.
    pub changed_here: usize,
    /// The files among those.
    pub files: FileList,
    pub moves: usize,
    pub hashed: usize,
    /// Entries of the folder the ignore rules left out ([`wasl_store::RunStats::ignored`]).
    pub ignored: u32,
    /// Files that couldn't be read, or whose name the other devices refuse. They count as they were.
    pub unread_files: Vec<String>,
    /// Folders that couldn't be read. What is in them counts as it was.
    pub unread_folders: Vec<String>,
}

impl ScanReport {
    /// What a person is told about the files and folders this scan couldn't read.
    pub fn unread_notes(&self) -> Vec<Note> {
        let some = |names: &[String]| names.iter().take(5).cloned().collect::<Vec<_>>().join(", ");
        let mut notes = Vec::new();
        if !self.unread_folders.is_empty() {
            let text = format!(
                "Couldn't read {} folder(s) on this device, so what is in there wasn't synced this time: {}",
                self.unread_folders.len(),
                some(&self.unread_folders)
            );
            notes.push(Note::about("note.folders_unreadable", &self.unread_folders, text));
        }
        if !self.unread_files.is_empty() {
            let text = format!(
                "Couldn't read {} file(s) on this device this time; they stay as they are until the next sync: {}",
                self.unread_files.len(),
                some(&self.unread_files)
            );
            notes.push(Note::about("note.files_unreadable", &self.unread_files, text));
        }
        notes
    }
}

/// What a pull did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PullReport {
    /// Files and folders created, replaced or deleted here.
    pub taken: usize,
    /// Of those, the ones deleted here (to the bin, or an empty folder removed).
    pub deleted: usize,
    /// Versions that already matched (only their history was merged).
    pub adopted: usize,
    /// Of those, the ones whose version did not change and is only announced again. A pull that leaves
    /// something for later reads the same again, and announces them again too.
    pub said_again: usize,
    /// Files and folders renamed here because the peer renamed them, or a folder above them, by case or
    /// accents. What was changed or made here moved along under a name only this index has so far.
    pub renamed: usize,
    /// Conflicts resolved here (the losing content kept as a copy or binned).
    pub conflicts: usize,
    /// The files of which two versions are in the folder now: the one of each that has the name.
    pub kept_both: Vec<String>,
    /// Changes left for later: the local file changed since the last scan, or a step failed.
    pub deferred: usize,
    /// Of those, the ones a program on this device has open, by their names here.
    pub open_here: Vec<String>,
    /// Of `deferred`, the ones that wait for a person to rename one of [`PullReport::clashes`].
    pub held: usize,
    /// The keys of the others.
    pub later: Vec<String>,
    /// The peer had more changes than one pull collects ([`MAX_PULL_ENTRIES`]); the next pull
    /// continues from where this one stopped.
    pub truncated: bool,
    /// The device gives nothing of the folder for now: it waits for its preview there, or for its conditions
    /// ([`IndexPage::waits_for_preview`], [`IndexPage::waits_for_conditions`]). Nothing here changed, and what
    /// was read, asked and answered before stands.
    pub waits_there: bool,
    /// The run was stopped, and this pull ended between two of its steps. What was left is `deferred`.
    pub stopped: bool,
    /// Entries a peer sent that this device will not act on (ignored or internal paths,
    /// inconsistent versions).
    pub rejected: usize,
    /// Of those, the peer's names this disk refuses even after mapping (a drive-like prefix
    /// such as `a:b.txt` on a disk that cannot hold it, a name too long): only that item is
    /// skipped, with its name here. It does not hold the peer back; it is read (and listed) again
    /// only while other steps of the pull are deferred.
    pub refused: Vec<String>,
    /// Files received and installed here (new or replaced content).
    pub received: usize,
    /// Folders made here because the peer has them.
    pub folders: usize,
    /// The spellings of names held twice, here or on the peer (ADR-0004 rule 2): everything with
    /// those names stays out of the pull, and is read again, until one is renamed. Their steps
    /// count in `deferred` too.
    pub clashes: Vec<String>,
    /// Files a change was planned for that were edited here after the plan was made, and so were
    /// left alone (the Drive side's `CHANGED_SINCE_PLANNED`). They count in `deferred` too.
    pub changed_since_planned: Vec<String>,
    pub bytes_fetched: u64,
    pub bytes_local: u64,
    /// Files the peer deleted that stay here until the person answers, and ones it changed that are
    /// gone from here while that waits for an answer.
    pub kept: usize,
    /// Files the peer deleted that are newer here now, because the person wanted them back.
    pub restored: usize,
    /// The files that became others here because of the peer.
    pub files: FileList,
    /// Of `received` and of `deleted`, the files the peer only moved: one of each is one file.
    pub moved: usize,
    /// What came and went so far, listed in `files` when the pull ends.
    pub pulled: Pulled,
    /// The files of `restored`: a version made here, for the others to get back.
    pub sent_back: FileList,
    /// Why its deletions wait for an answer.
    pub stop: Option<Stop>,
}

impl PullReport {
    /// Whether the other devices are to be told: something came, or only this device's index says
    /// something anew. What is just announced again, for the others to read once more, waits while
    /// something else does: the next pull reads the same again, and says the same, so two devices
    /// could go on for ever.
    fn news(&self) -> bool {
        self.taken + self.renamed + self.conflicts + self.restored > 0
            || self.adopted > self.said_again
            || (self.said_again > 0 && self.deferred + self.kept == 0)
    }
}

/// One pair's device sync on this device.
pub struct DeviceSync {
    store: SharedStore,
    fs: Arc<dyn LocalFs>,
    pair: Pair,
    share: ShareId,
    me: DeviceId,
    clock: Arc<dyn Clock>,
    mode: ConflictMode,
    /// The other device, when the folder is shared with one ([`DeviceSync::with_other_device`]).
    other_device: Option<String>,
    /// The rules the last scan compiled, rule files included.
    rules: Mutex<Option<Arc<IgnoreRules>>>,
    /// What the last scan found gone and didn't record: the person is asked first. The index still
    /// has it as it was, so the other devices hear nothing.
    gone: Mutex<Arc<HashSet<String>>>,
    /// Most entries and bytes one pull collects from a peer.
    pull_limit: (usize, usize),
    /// The run this is a part of: it is told what is fetched, and it can be stopped.
    run: Option<Arc<DeviceRun>>,
    #[cfg(any(test, feature = "test-support"))]
    fault: Option<Arc<crate::fault::FaultPlan>>,
    #[cfg(any(test, feature = "test-support"))]
    before_scan_saved: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// The person's answer about what is gone from here, and the files it is for: the rest is judged like any
/// other.
fn answer_here(s: &wasl_store::Store, pair_id: &str) -> Result<(Option<Answer>, HashSet<String>)> {
    let answer = s.device_holds(pair_id)?.here_answer;
    let said = match answer {
        Some(_) => s.answered_about(pair_id, &StopAt::Here)?,
        None => HashSet::new(),
    };
    Ok((answer, said))
}

impl DeviceSync {
    pub fn new(
        store: SharedStore,
        fs: Arc<dyn LocalFs>,
        pair: Pair,
        share: ShareId,
        me: DeviceId,
        clock: Arc<dyn Clock>,
    ) -> Self {
        let mode = match pair.conflict_policy {
            wasl_core::ConflictPolicy::KeepBoth => ConflictMode::KeepBoth,
            _ => ConflictMode::NewestWins,
        };
        Self {
            store,
            fs,
            pair,
            share,
            me,
            clock,
            mode,
            other_device: None,
            rules: Mutex::new(None),
            gone: Mutex::default(),
            pull_limit: (MAX_PULL_ENTRIES, MAX_PULL_BYTES),
            run: None,
            #[cfg(any(test, feature = "test-support"))]
            fault: None,
            #[cfg(any(test, feature = "test-support"))]
            before_scan_saved: None,
        }
    }

    /// The name of the one other device that has the folder. With several, a version doesn't say which
    /// of them made it, and none is named.
    pub fn with_other_device(mut self, name: Option<String>) -> Self {
        self.other_device = name;
        self
    }

    /// The run this is a part of.
    pub fn in_run(mut self, run: Arc<DeviceRun>) -> Self {
        self.run = Some(run);
        self
    }

    /// Whether a person, or the end of the program, stopped the run.
    fn stopped(&self) -> bool {
        self.run.as_ref().is_some_and(|r| r.is_stopped())
    }

    /// `work`, or `None` once the run is stopped.
    async fn unless_stopped<T>(&self, work: impl Future<Output = T>) -> Option<T> {
        match &self.run {
            Some(run) => run.unless_stopped(work).await,
            None => Some(work.await),
        }
    }

    fn run(&self, f: impl FnOnce(&DeviceRun)) {
        if let Some(run) = &self.run {
            f(run);
        }
    }

    /// Test seam: what happens elsewhere between a scan's look at the folder and its save.
    #[cfg(any(test, feature = "test-support"))]
    pub fn before_scan_saved(mut self, happens: Arc<dyn Fn() + Send + Sync>) -> Self {
        self.before_scan_saved = Some(happens);
        self
    }

    /// Test seam: stops a pull where `fault` says, as if the process had died there.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_fault(mut self, fault: Arc<crate::fault::FaultPlan>) -> Self {
        self.fault = Some(fault);
        self
    }

    fn killed(&self) -> bool {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(p) = &self.fault {
            return p.is_dead();
        }
        false
    }

    /// The local path of an index key: each part named as this disk accepts it. The key stays the
    /// name every device shares; only the disk sees the mapped one.
    fn lp(&self, key: &str) -> String {
        local_path(self.fs.as_ref(), key)
    }

    /// Whether this disk refuses the local name of `key` even after mapping: a path the file
    /// system's checks reject, or a part over the length limit. A peer's item with such a name
    /// is skipped and reported, never retried.
    fn refuses(&self, key: &str) -> bool {
        let rel = self.lp(key);
        let rules = self.fs.name_rules();
        wasl_fs::check_rel(&rel).is_err()
            || rel
                .split('/')
                .any(|part| wasl_core::names::refusal(part, rules).is_some())
    }

    /// The apply layer for one step, told what the index says is at `keys`: the layer re-checks
    /// each against the disk before it replaces, removes or renames it.
    fn apply_for(&self, index: &Index, keys: &[&str]) -> Apply {
        let seen: Vec<(String, bool, u64, i64)> = keys
            .iter()
            .filter_map(|k| {
                index
                    .entries
                    .get(*k)
                    .filter(|e| !e.version.deleted)
                    .map(|e| (self.lp(k), e.version.is_dir, e.local_size, e.local_mtime))
            })
            .collect();
        let apply = Apply::new(
            self.store.clone(),
            self.fs.clone(),
            self.clock.clone(),
            &self.pair,
        )
        .expecting_entries(seen.iter().map(|(r, d, s, m)| (r.as_str(), *d, *s, *m)));
        #[cfg(any(test, feature = "test-support"))]
        let apply = apply.with_fault(self.fault.clone());
        apply
    }

    /// Collects at most `entries` index entries and `bytes` of them per pull (tests use small
    /// limits; the defaults are [`MAX_PULL_ENTRIES`] and [`MAX_PULL_BYTES`]).
    pub fn with_pull_limit(mut self, entries: usize, bytes: usize) -> Self {
        self.pull_limit = (entries.max(1), bytes.max(1));
        self
    }

    /// The pair's rules as the last scan compiled them, rule files included. A pull before any
    /// scan is refused rather than judged by partial rules.
    fn rules(&self) -> Result<Arc<IgnoreRules>> {
        self.rules
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
            .ok_or_else(|| EngineError::Other("scan the folder before pulling".into()))
    }

    fn load_index(&self) -> Result<Index> {
        let s = self.store.lock();
        if let Some(index) = s.load_index(&self.pair.id)? {
            return Ok(index);
        }
        let (me, start) = new_participant(&s, self.me, self.clock.now_ms())?;
        Ok(Index::starting_after(me, start))
    }

    /// How far `link`'s device has been read: 0 when that was another index of it, or this one
    /// before its database was restored. A device on an earlier release counts from 0 again when it
    /// accepts the same share again. The index a mark was read from always has an entry at the mark
    /// or after it, unless that was a deletion old enough to be dropped, or a rule there leaves it out
    /// now; reading from the start once more does no harm then. None, and the mark stays, when the
    /// device gives nothing for now: that says nothing about its index.
    async fn read_so_far(&self, link: &dyn PeerLink) -> Result<Option<u64>> {
        let peer = link.peer().to_string();
        let since = self.store.lock().peer_since(&self.pair.id, &peer)?;
        if since == 0 {
            return Ok(Some(0));
        }
        let last = link
            .changes_since(self.share, since - 1, 1)
            .await
            .map_err(peer_error)?;
        if waits_there(&last) {
            return Ok(None);
        }
        if !last.entries.is_empty() {
            return Ok(Some(since));
        }
        // Saved now, not when the pull ends: one that leaves something for later keeps the mark it
        // began with, and the new index may have grown past the old mark by the next.
        self.store.lock().set_peer_since(&self.pair.id, &peer, 0)?;
        Ok(Some(0))
    }

    /// `peer` answers that it doesn't share this folder now. On an earlier release it may be about
    /// to accept it again and count from 0, so it is read from the start if it does. The indexes of
    /// this release need no such care, and are read on from where they were.
    pub fn not_shared_by(&self, peer: DeviceId) -> Result<()> {
        let (s, peer) = (self.store.lock(), peer.to_string());
        if (1..OLD_INDEX_LIMIT).contains(&s.peer_since(&self.pair.id, &peer)?) {
            s.set_peer_since(&self.pair.id, &peer, 0)?;
        }
        Ok(())
    }

    /// Records what changed on disk since the last scan.
    pub async fn scan(&self) -> Result<ScanReport> {
        self.scan_with(None, ()).await
    }

    /// [`DeviceSync::scan`] for a preview: `watch` counts the files read, and its stop ends the
    /// scan with [`EngineError::Cancelled`], leaving the index as it was. `hold` is kept until
    /// the reading ends, also when the caller drops this call before: the pair's lock goes here.
    pub async fn scan_watched(&self, watch: &PreviewWatch, hold: impl Send + 'static) -> Result<ScanReport> {
        self.scan_with(Some(watch.clone()), hold).await
    }

    async fn scan_with(&self, watch: Option<PreviewWatch>, hold: impl Send + 'static) -> Result<ScanReport> {
        let (store, fs, pair_id, now) = (
            self.store.clone(),
            self.fs.clone(),
            self.pair.id.clone(),
            self.clock.now_ms(),
        );
        let mut index = self.load_index()?;
        // First, so what a stopped pull brought isn't taken for something made here.
        let removed = self.finish_stopped_removals(&mut index)?;
        let (mut arrived, unused) = self.finish_stopped_pull(&mut index, now).await?;
        arrived.extend(removed);
        // Restored after Drive's stop: newer than a deletion a device may still bring.
        let restored_keys = self.store.lock().restored(&self.pair.id)?;
        for k in &restored_keys {
            if index
                .entries
                .get(k)
                .is_some_and(|e| e.seq > 0 && !e.version.deleted)
            {
                index.count_on(k);
                arrived.push(k.clone());
            }
        }
        let renewed: Vec<String> = restored_keys.into_iter().collect();
        // Before the folder is listed: a choice made meanwhile is the next scan's.
        let chosen = self.store.lock().chosen(&self.pair.id)?;
        let (pair, device) = (self.pair.clone(), self.me);
        let builder = crate::engine::rules_builder(&self.pair);
        // A name this disk maps (`a:b` on Windows) is found on disk under its local name and goes
        // back to the key the index holds it under.
        // Only live entries: a deleted `REPORT~1.DOC`'s tombstone must not claim the name
        // `REPORT～1.DOC` a new file now has. Two live keys with one local name are a clash the
        // pull holds; the smallest key (the map's order) is the one that is found.
        let mut reverse: HashMap<String, String> = HashMap::new();
        for (k, e) in &index.entries {
            if e.version.deleted {
                continue;
            }
            let local = local_path(fs.as_ref(), k);
            if local != *k {
                reverse.entry(local).or_insert_with(|| k.clone());
            }
        }
        #[cfg(any(test, feature = "test-support"))]
        let before_saved = self.before_scan_saved.clone();
        let run = self.run.clone();
        let (report, rules, gone) = tokio::task::spawn_blocking(move || {
            let _hold = hold;
            let key_of = |rel: &str| reverse.get(rel).cloned().unwrap_or_else(|| rel.to_owned());
            let stop = watch.as_ref().map(|w| w.cancel_token().clone());
            let stopped = || stop.as_ref().is_some_and(|c| c.is_cancelled());
            if let Some(w) = &watch {
                w.enter(Phase::ScanningLocal);
            }
            let scan = wasl_fs::scan(fs.as_ref(), builder, &key_of, stopped);
            if stopped() {
                return Err(EngineError::Cancelled);
            }
            // A folder that is gone is said as that, not as a file that can't be read.
            let scan = scan.map_err(|e| crate::support::root_gone(fs.as_ref()).unwrap_or(e))?;
            // Found in passing: this costs no look of its own.
            let root = Path::new(&pair.local_root);
            // A file beside the one it was for, which Wasl knows. Any other could be a person's.
            let known = |rel: &str| {
                index.entries.keys().any(|k| {
                    let of = local_path(fs.as_ref(), k);
                    parent_of(&of) == parent_of(rel)
                        && wasl_fs::own_name(name_of(&of), wasl_fs::PART_SUFFIX) == name_of(rel)
                })
            };
            let here = scan.parts.iter().filter(|p| p.is_dir || known(&p.rel));
            let mut left: Vec<(PathBuf, bool, i64)> = here
                .map(|p| (root.join(&p.rel), p.is_dir, p.mtime))
                .chain(staged_elsewhere(fs.as_ref(), root))
                .collect();
            // Drive's part of the pair puts its files together under such names too, and so does taking
            // back what an agent changed: that goes on beside a scan, while its session waits, and what
            // it puts together can be the only copy.
            let files_too = pair.route == wasl_core::Route::Devices
                && store.lock().changesets(Some(&pair_id), false)?.is_empty();
            left.retain(|(_, is_dir, _)| *is_dir || files_too);
            remove_left_behind(&left, SystemClock.now_ms());
            // One that is gone by now is no trouble: the next scan says so.
            let there = |rel: &String| !matches!(fs.stat(rel), Ok(None));
            let mut report = ScanReport {
                ignored: scan.ignored,
                unread_folders: scan.unreadable.iter().filter(|rel| there(rel)).cloned().collect(),
                ..ScanReport::default()
            };
            let rules_now = rules_mark(&pair, &scan.rule_files);
            let scan_rules = Arc::new(scan.rules);
            let mut touched: Vec<String> = arrived;
            report.changed = touched.len();
            let mut scanned = Vec::with_capacity(scan.entries.len());
            // An agent's changes wait for the user (docs/AGENT_CHANGES.md): a held path is recorded
            // as the index last knew it, so peers see no change, and their changes to it wait too
            // (the file no longer matches the index).
            let held = {
                let local: Vec<&wasl_core::LocalEntry> = scan.entries.iter().collect();
                crate::agent::held_rels(&store.lock(), &pair_id, &local)?
            };
            let as_indexed = |rel: &str| {
                index.get(rel).filter(|v| !v.deleted).map(|v| Scanned {
                    key: rel.to_owned(),
                    is_dir: v.is_dir,
                    size: v.size,
                    listed: index.entries[rel].local_size,
                    mtime: index.entries[rel].local_mtime,
                    hash: None,
                })
            };
            let mut held_seen: Vec<Scanned> = held.iter().filter_map(|rel| as_indexed(rel)).collect();
            // What is in a folder that couldn't be read would look deleted: it stays as it was.
            for dir in &scan.unreadable {
                let under = format!("{}/", key_of(dir));
                let inside = index.entries.range(under.clone()..);
                held_seen.extend(
                    inside
                        .take_while(|(k, _)| k.starts_with(&under))
                        .filter_map(|(k, _)| as_indexed(k)),
                );
            }
            // Files cut before the medium tier (one chunk up to 16 MiB) are cut again once, so an
            // edit to them costs a small chunk from then on. Their content is the same, so this
            // makes no new version.
            let tier_key = format!("chunk_tier:{pair_id}");
            let recut = store.lock().setting(&tier_key)?.as_deref() != Some(CHUNK_TIER);
            let medium = u64::from(ChunkParams::MEDIUM.max())..=wasl_chunk::TIER_LIMIT;
            for e in scan.entries {
                if stopped() {
                    return Err(EngineError::Cancelled);
                }
                if wasl_fs::is_internal_name(name_of(&e.rel)) || held.contains(&e.rel) {
                    continue;
                }
                let key = key_of(&e.rel);
                if e.is_dir && unused.contains(&key) {
                    continue; // Made by a stopped pull, not here.
                }
                // The others would refuse everything because of such a name.
                if !may_be_sent(&key) {
                    match e.is_dir {
                        true if report.unread_folders.contains(&e.rel) => {}
                        true => report.unread_folders.push(e.rel),
                        false => report.unread_files.push(e.rel),
                    }
                    continue;
                }
                let stale_cut = recut && !e.is_dir && medium.contains(&e.size);
                // The size of what was read, not of what was listed: the file may have been saved in
                // between, and the others refuse a version whose size isn't its content's.
                // One the disk lists with another size than it has was read once before (#214), which its
                // chunk list tells.
                let known = index
                    .listed_otherwise(&key, e.size, e.mtime)
                    .filter(|v| chunked_size(&store, &pair_id, &key, v) == Some(v.size))
                    .map(|v| v.size);
                let (hash, size) = if let Some(size) = known {
                    (None, size)
                } else if e.is_dir || !(stale_cut || index.needs_hash(&key, e.size, e.mtime)) {
                    (None, e.size)
                } else {
                    let params = ChunkParams::for_size(e.size);
                    let list = fs
                        .open_read(&e.rel)
                        .and_then(|file| wasl_chunk::chunk_reader(Stoppable(file, stop.as_deref()), &params));
                    // A big file takes long to read: the stop ends it between two reads.
                    if stopped() {
                        return Err(EngineError::Cancelled);
                    }
                    let list = match list {
                        Ok(list) => list,
                        // One file in the way must not hold up the others: it counts as it was, or not
                        // at all when it is gone by now.
                        Err(_) => {
                            if there(&e.rel) {
                                held_seen.extend(as_indexed(&key));
                                report.unread_files.push(e.rel);
                            }
                            continue;
                        }
                    };
                    remember_chunks(&store, &pair_id, &key, &list)?;
                    report.hashed += 1;
                    touched.push(key.clone());
                    (Some(wasl_chunk::to_hex(&list.blake3)), list.size)
                };
                scanned.push(Scanned {
                    key,
                    is_dir: e.is_dir,
                    size,
                    listed: e.size,
                    mtime: e.mtime,
                    hash,
                });
                if let Some(w) = watch.as_ref().filter(|_| !e.is_dir) {
                    w.update(|p| p.checked += 1);
                }
            }
            // Not left out any more, and still here. With the content its entry names (no hash: size
            // and time are as they were) its history goes on; with another it starts over below as a
            // new file.
            let (mut same, mut fresh): (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
            for s in scanned.iter().filter(|s| index.is_aside(&s.key)) {
                let v = &index.entries[&s.key].version;
                let as_named = v.is_dir == s.is_dir && (s.hash.is_none() || s.hash == v.hash);
                if as_named { &mut same } else { &mut fresh }.push(s.key.clone());
            }
            let as_before: HashSet<String> = held_seen.iter().map(|s| s.key.clone()).collect();
            scanned.append(&mut held_seen);
            // What a rule leaves out isn't in the scan, and must not read as deleted: the others
            // would delete their copies (SRS FR-G5). Its entry stays as it is, told to no one.
            let aside: Vec<Scanned> = {
                let seen: HashSet<&str> = scanned.iter().map(|s| s.key.as_str()).collect();
                index
                    .entries
                    .iter()
                    .filter(|(k, e)| !e.version.deleted && !seen.contains(k.as_str()))
                    .filter(|(k, e)| scan_rules.is_ignored(k, e.version.is_dir))
                    .filter_map(|(k, _)| as_indexed(k))
                    .collect()
            };
            // Gone here while a rule left it out, and the rule is gone too: that was no deletion for
            // the others, and it comes back from whoever has it.
            let forgotten: Vec<String> = {
                let kept: HashSet<&str> = scanned.iter().chain(&aside).map(|s| s.key.as_str()).collect();
                index
                    .entries
                    .iter()
                    .filter(|(k, e)| !e.version.deleted && e.seq == 0 && !kept.contains(k.as_str()))
                    .map(|(k, _)| k.clone())
                    .collect()
            };
            fresh.extend(forgotten.iter().cloned());
            if stopped() {
                return Err(EngineError::Cancelled);
            }
            let back = !(same.is_empty() && fresh.is_empty());
            if !fresh.is_empty() {
                let (me, _) = new_participant(&store.lock(), device, now)?;
                index.start_over(&fresh, me);
            }
            for k in &same {
                index.count_on(k);
            }
            for s in &aside {
                if index.set_aside(&s.key) {
                    touched.push(s.key.clone());
                }
            }
            scanned.extend(aside);
            // The mass-delete guard. This is the only place that records what is gone from here, so
            // nothing deleted here reaches another device without passing it. A preview only looks:
            // it leaves an answer to the run.
            let (answer, said) = match &watch {
                Some(_) => (None, HashSet::new()),
                None => answer_here(&store.lock(), &pair_id)?,
            };
            let went_by = (answer, said.clone());
            // Drive has its part of a yes still to do. Used here, that would no longer ask about these files
            // once the person takes the yes back: they are held until Drive is done with them.
            let for_drive = store.lock().waits_for_drive(&pair_id)?;
            let (gone, mut gone_folders) = index.gone(&scanned);
            // What Wasl took away itself is no deletion to ask about: a copy the person chose against, and a
            // version put aside for another one that is still to come.
            let aside_for: HashSet<String> = {
                let there: HashSet<&str> = scanned.iter().map(|s| s.key.as_str()).collect();
                let put = store.lock().put_aside(&pair_id)?.into_iter();
                put.filter(|(_, copy)| there.contains(key_of(copy).as_str()))
                    .map(|(k, _)| k)
                    .collect()
            };
            let against: HashSet<String> = chosen.iter().map(|rel| key_of(rel)).collect();
            let (own, gone): (Vec<String>, Vec<String>) = gone
                .into_iter()
                .partition(|k| aside_for.contains(k) || against.contains(k));
            let (for_drive, gone): (Vec<String>, Vec<String>) =
                gone.into_iter().partition(|k| for_drive.contains(k));
            let (said, gone): (Vec<String>, Vec<String>) = gone.into_iter().partition(|k| said.contains(k));
            let asking = store.lock().waiting(&pair_id)?;
            let mut unseen: Vec<String> = asking.intersection(&as_before).cloned().collect();
            let mut held: HashSet<String> = HashSet::new();
            let mut restored: Vec<String> = Vec::new();
            if !said.is_empty() && answer == Some(Answer::Restore) {
                // It comes back from whoever has it, as what a rule left out does.
                let (me, _) = new_participant(&store.lock(), device, now)?;
                let holding: HashSet<&str> = said.iter().flat_map(|k| above(k)).collect();
                let (back, going) = gone_folders
                    .into_iter()
                    .partition(|k| holding.contains(k.as_str()));
                gone_folders = going;
                restored = said.iter().cloned().chain::<Vec<String>>(back).collect();
                index.start_over(&restored, me);
            }
            let mut wait: Vec<String> = for_drive.clone();
            if !gone.is_empty() {
                let mut cfg = crate::engine::guard_config(&store.lock(), &pair)?;
                // One the person was asked about waits for them, however few are left.
                if gone.iter().any(|k| asking.contains(k)) {
                    cfg = cfg.still_asking();
                }
                let there = scanned.iter().filter(|s| !s.is_dir && !index.is_aside(&s.key));
                let agreed = if answer == Some(Answer::Approve) {
                    said.len()
                } else {
                    0
                };
                let settled = count(agreed + own.len() + for_drive.len());
                let before = live_files(&index).saturating_sub(settled);
                if guards::gone_here(&cfg, before, count(there.count()), count(gone.len())).is_some() {
                    wait.extend(gone);
                }
            }
            if !wait.is_empty() {
                let holding: HashSet<&str> = wait.iter().flat_map(|k| above(k)).collect();
                let folders = gone_folders.iter().filter(|k| holding.contains(k.as_str()));
                held = wait.iter().chain(folders).cloned().collect();
                scanned.extend(held.iter().filter_map(|k| {
                    let e = index.entries.get(k)?;
                    Some(Scanned {
                        key: k.clone(),
                        is_dir: e.version.is_dir,
                        size: e.version.size,
                        listed: e.local_size,
                        mtime: e.local_mtime,
                        hash: None,
                    })
                }));
            }
            // Taken for there, but not seen: what is held, and what couldn't be looked at.
            unseen.extend(held.iter().cloned());
            let not_seen: HashSet<&str> = as_before.iter().chain(&held).map(String::as_str).collect();
            let there = scanned.iter().map(|s| s.key.as_str());
            let there: HashSet<&str> = there.filter(|k| !not_seen.contains(k)).collect();
            let changes = index.apply_scan(&scanned, now);
            if answer == Some(Answer::Approve) {
                index.mark_asked(&said);
            }
            index.mark_asked(own.iter().filter(|k| against.contains(*k)));
            report.changed += changes.changed.len() + same.len();
            report.moves = changes.moves.len();
            // What Wasl put aside for a conflict is counted as that, not as a change made here.
            let mine = changes.changed.iter().filter(|k| !aside_for.contains(*k));
            let changed_here = mine.count().saturating_sub(changes.moves.len());
            let files = files_changed_here(&index, &changes, &aside_for);
            let before = now - TOMBSTONE_RETENTION_MS;
            let mut pruned: Vec<String> = index
                .entries
                .iter()
                .filter(|(_, e)| e.version.deleted && e.version.mtime < before)
                .map(|(k, _)| k.clone())
                .collect();
            index.prune_tombstones(before);
            pruned.extend(forgotten);
            let restoring = !restored.is_empty();
            pruned.extend(restored);
            touched.extend(changes.changed);
            touched.extend(same);
            // What the others changed under a rule was read and turned down. With other rules, or once
            // a file isn't left out any more, they are read from the start again.
            let rules_key = format!("rules:{pair_id}");
            // Gone since it was listed: what couldn't be read then would be saved as deleted.
            if let Some(e) = crate::support::root_gone(fs.as_ref()) {
                return Err(e.into());
            }
            #[cfg(any(test, feature = "test-support"))]
            if let Some(happens) = before_saved {
                happens();
            }
            {
                let mut s = store.lock();
                // The answer was taken back while the folder was looked at: nothing it was used for counts,
                // and the next scan looks again without it. A stop says so before it takes this lock.
                let taken_back = run.is_some_and(|r| r.is_stopped()) || answer_here(&s, &pair_id)? != went_by;
                if answer.is_some() && taken_back {
                    return Err(EngineError::Cancelled);
                }
                let before = s.setting(&rules_key)?;
                // Saved by every scan: without it this is the first, and what it found was there.
                if before.is_some() {
                    report.changed_here = changed_here;
                    report.files = files;
                }
                let read_again = back || restoring || before.is_some_and(|b| b != rules_now);
                let note = (rules_key.as_str(), rules_now.as_str());
                s.save_scan(
                    &pair_id,
                    &index,
                    &touched,
                    &pruned,
                    ScanNotes {
                        rules: note,
                        read_again,
                        news: report.changed > 0,
                        answered: answer.is_some(),
                        renewed: &renewed,
                        unseen: &unseen,
                        here: there,
                        chosen: &chosen,
                    },
                )?;
                save_unused(&s, &pair_id, &unused, now)?;
                settle_conflicts(&s, fs.as_ref(), &pair_id, &index, &HashMap::new(), now)?;
                s.remove_setting(&arriving_key(&pair_id))?;
                s.remove_setting(&removing_key(&pair_id))?;
                s.remove_setting(&renaming_key(&pair_id))?;
            }
            if recut && report.unread_files.is_empty() {
                store.lock().set_setting(&tier_key, CHUNK_TIER)?;
            }
            Ok::<_, EngineError>((report, scan_rules, held))
        })
        .await
        .map_err(|e| EngineError::Other(e.to_string()))??;
        *self.rules.lock().unwrap_or_else(|p| p.into_inner()) = Some(rules);
        *self.gone.lock().unwrap_or_else(|p| p.into_inner()) = Arc::new(gone);
        Ok(report)
    }

    fn gone(&self) -> Arc<HashSet<String>> {
        self.gone.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Whether what is gone from here still waits for the person: the stop, whether anything does, and
    /// what. Asked after the pulls: what another device deleted too needs no answer. What was agreed to
    /// and not carried out yet needs none either. All the rest that the scan held waits for the person.
    pub fn stop_here(&self) -> Result<(Option<Stop>, bool, Vec<String>)> {
        let gone = self.gone();
        if gone.is_empty() {
            return Ok((None, false, Vec::new()));
        }
        let index = self.load_index()?;
        let mut keys: Vec<String> = gone
            .iter()
            .filter(|k| index.get(k).is_some_and(|v| !v.deleted))
            .cloned()
            .collect();
        let files = |keys: &[String]| {
            let files = keys.iter().filter(|k| index.get(k).is_some_and(|v| !v.is_dir));
            count(files.count())
        };
        let all = files(&keys);
        let s = self.store.lock();
        if s.device_holds(&self.pair.id)?.here_answer.is_some() {
            let said = s.answered_about(&self.pair.id, &StopAt::Here)?;
            keys.retain(|k| !said.contains(k));
        }
        let for_drive = s.waits_for_drive(&self.pair.id)?;
        keys.retain(|k| !for_drive.contains(k));
        let left = files(&keys);
        let before = live_files(&index).saturating_sub(all - left);
        let cfg = crate::engine::guard_config(&s, &self.pair)?.still_asking();
        let stop = guards::gone_here(&cfg, before, before.saturating_sub(left), left);
        if stop.is_none() {
            keys.clear();
        }
        Ok((stop, all > left, keys))
    }

    /// What came in the reading that is on from `peer`; with an answer to it, what that is about; and what
    /// waits for one.
    fn noted(&self, peer: &str, answer: Option<Answer>) -> Result<Noted> {
        let s = self.store.lock();
        let at = StopAt::Device(peer.to_owned());
        let said = match answer {
            Some(_) => s.answered_about(&self.pair.id, &at)?,
            None => HashSet::new(),
        };
        Ok((s.came(&self.pair.id, peer)?, said, s.waiting(&self.pair.id)?))
    }

    /// The files here that `remote` would delete and nobody was asked about, and why the person is to
    /// be asked first, if so. A file that only has another name there is not among them, and neither is
    /// one that is gone from here already. When the reading takes several pulls (`truncated`), the rest
    /// is read too, only to count: the answer has to be about all of it.
    async fn judge(&self, link: &dyn PeerLink, index: &Index, read: &PartRead<'_>) -> Result<Judged> {
        let gone = self.gone();
        // A folder in the place of a file deletes the file as well.
        let doomed = |k: &str, v: &Version| -> Option<Option<String>> {
            let e = index
                .entries
                .get(k)
                .filter(|e| (v.deleted || v.is_dir) && e.seq > 0)?;
            let mine = &e.version;
            let goes = !mine.deleted
                && !mine.is_dir
                && !gone.contains(k)
                && mine.vv.compare(&v.vv) == Causality::DominatedBy;
            goes.then(|| mine.hash.clone())
        };
        let note = |s: &mut Sorted, k: &str, v: &Version, asked: bool| {
            // Its later word counts: a file that came and went is no place for another one.
            s.out.remove(k);
            s.came.remove(k);
            s.new.remove(k);
            if let Some(hash) = doomed(k, v) {
                s.out.insert(k.to_owned(), (hash, asked));
            }
            if v.deleted || v.is_dir {
                return;
            }
            let mine = index.get(k).filter(|l| !l.deleted);
            if mine.is_none() {
                s.new.insert(k.to_owned());
            }
            // One that was here already with that content is no other half of a rename, unless this very
            // reading brought it.
            // Nor is an older one that this device's own version stands over.
            let older = mine.is_some_and(|l| l.vv.compare(&v.vv) == Causality::Dominates);
            if read.came.contains(k) || mine.is_none_or(|l| l.is_dir || l.hash != v.hash) && !older {
                s.came.insert(k.to_owned(), v.hash.clone());
            }
        };
        let mut sorted = Sorted::default();
        // What earlier parts of the reading brought is here now.
        for k in read.came {
            if let Some(v) = index.get(k).filter(|l| !l.deleted && !l.is_dir) {
                note(&mut sorted, k, v, false);
            }
        }
        for (k, v) in read.remote {
            note(&mut sorted, k, v, read.asked.contains(k));
        }
        let mut judged = Judged::default();
        if sorted.came.is_empty() && sorted.out.is_empty() {
            return Ok(judged);
        }
        let known: HashSet<&str> = index
            .entries
            .values()
            .filter(|e| !e.version.deleted)
            .filter_map(|e| e.version.hash.as_deref())
            .collect();
        judged.came = sorted
            .came
            .iter()
            .filter(|(k, h)| !read.came.contains(*k) && h.as_deref().is_some_and(|h| known.contains(h)))
            .map(|(k, _)| k.clone())
            .collect();
        let now: HashSet<String> = sorted.out.keys().cloned().collect();
        if now.is_empty() {
            return Ok(judged);
        }
        let mut at = read.next;
        let mut more = read.truncated;
        while more {
            let page = link
                .changes_since(self.share, at, PAGE)
                .await
                .map_err(peer_error)?;
            let asked = asked_on(&page);
            // How many go isn't known then.
            if waits_there(&page) {
                judged.waits = true;
                return Ok(judged);
            }
            for (k, v) in &page.entries {
                note(&mut sorted, k, v, asked.contains(k));
            }
            more = page.more && page.next_since > at;
            at = page.next_since;
        }
        let Sorted { out, came, new } = sorted;
        let names: HashMap<String, &String> = came.keys().map(|k| (self.name(k), k)).collect();
        let mut texts: HashMap<&str, Vec<&String>> = HashMap::new();
        for (k, h) in &came {
            if let Some(h) = h.as_deref().filter(|h| known.contains(h)) {
                texts.entry(h).or_default().push(k);
            }
        }
        let mut taken: HashSet<&String> = HashSet::new();
        let mut by_text = |h: &Option<String>, taken: &mut HashSet<&String>| -> Option<String> {
            let left = texts.get_mut(h.as_deref()?)?;
            while let Some(k) = left.pop() {
                if !taken.contains(k) {
                    return Some(k.clone());
                }
            }
            None
        };
        let unasked = |(_, (_, asked)): &(&String, &(Option<String>, bool))| !*asked;
        // The ones with another spelling now come first: that is where they went, whatever is in them.
        let mut rest: Vec<(&String, &Option<String>)> = Vec::new();
        for (k, (hash, _)) in out.iter().filter(unasked) {
            if read.said.contains(k) {
                if now.contains(k) {
                    judged.said.push(k.clone());
                }
                continue;
            }
            match names.get(&self.name(k)).filter(|to| **to != k) {
                Some(to) if taken.insert(*to) => {
                    if now.contains(k) {
                        judged.renamed.push((k.clone(), (*to).clone()));
                    }
                }
                _ => rest.push((k, hash)),
            }
        }
        for (k, hash) in rest {
            match by_text(hash, &mut taken) {
                Some(to) if now.contains(k) => judged.renamed.push((k.clone(), to)),
                Some(_) => {}
                None => judged.ask.push(k.clone()),
            }
        }
        judged.unasked = judged.ask.iter().filter(|k| now.contains(*k)).cloned().collect();
        if judged.ask.is_empty() {
            return Ok(judged);
        }
        let mut cfg = crate::engine::guard_config(&self.store.lock(), &self.pair)?;
        // One the person was asked about waits for them, however few are left.
        if judged.ask.iter().any(|k| read.asking.contains(k)) {
            cfg = cfg.still_asking();
        }
        let said = out.keys().filter(|k| read.said.contains(*k)).count();
        let here = live_files(index).saturating_sub(count(gone.len() + said));
        // The other devices still have what is only gone from here.
        let left = (live_files(index) + count(new.len())).saturating_sub(count(out.len()));
        judged.stop = guards::arriving(&cfg, here, left, count(judged.ask.len()));
        Ok(judged)
    }

    /// What a stopped pull deleted here before it could save the index is recorded as the deletion the
    /// other device made, with the person's answer to it. Returns the keys.
    fn finish_stopped_removals(&self, index: &mut Index) -> Result<Vec<String>> {
        let Some(note) = self.store.lock().setting(&removing_key(&self.pair.id))? else {
            return Ok(Vec::new());
        };
        let removing: Vec<(String, Version, bool)> = serde_json::from_str(&note).unwrap_or_default();
        let mut done = Vec::new();
        for (key, v, agreed) in removing {
            let older = index
                .get(&key)
                .is_some_and(|l| !l.deleted && l.vv.compare(&v.vv) == Causality::DominatedBy);
            if older && matches!(self.fs.stat(&self.lp(&key)), Ok(None)) {
                record(index, &key, v, 0, 0);
                if agreed {
                    index.mark_asked([&key]);
                }
                done.push(key);
            }
        }
        Ok(done)
    }

    /// Tidies up after a stopped pull (see [`DeviceSync::pull`]): a file that had arrived is recorded
    /// as the version it is, and a folder made for what had not goes again. Without that both would
    /// look new here, and undo a deletion made elsewhere since. An entry that can't be looked at
    /// counts as not there. Returns the keys recorded, and the folders that couldn't be removed yet
    /// ([`unused_key`]).
    async fn finish_stopped_pull(
        &self,
        index: &mut Index,
        now: i64,
    ) -> Result<(Vec<String>, BTreeSet<String>)> {
        let (note, unused) = {
            let s = self.store.lock();
            (
                s.setting(&arriving_key(&self.pair.id))?,
                load_unused(&s, &self.pair.id, now)?,
            )
        };
        if note.is_none() && unused.is_empty() {
            return Ok((Vec::new(), unused));
        }
        let renaming = self.store.lock().setting(&renaming_key(&self.pair.id))?;
        let renaming: Vec<(String, String)> = renaming
            .and_then(|note| serde_json::from_str(&note).ok())
            .unwrap_or_default();
        self.undo_renames(&renaming);
        let note = note.unwrap_or_default();
        // One that can't be read is as good as none, and must not end every scan.
        let mut arriving: Vec<(String, Version)> = serde_json::from_str(&note).unwrap_or_default();
        // Recorded already, and maybe changed since: the stop came after the pull was saved.
        arriving.retain(|(key, v)| {
            !index.get(key).is_some_and(|l| match l.vv.compare(&v.vv) {
                Causality::Equal => l.deleted == v.deleted,
                c => c == Causality::Dominates,
            })
        });
        // A folder that was to be renamed and wasn't yet: a disk that folds names finds it under both.
        let mut listed = HashMap::new();
        arriving.retain(|(key, _)| {
            let rel = self.lp(key);
            !matches!(self.fs.stat(&rel), Ok(Some(_))) || self.spelled_so(&rel, &mut listed)
        });
        let mut files = Vec::new();
        let since = SystemClock.now_ms();
        for (key, v) in arriving.iter().filter(|(_, v)| !v.is_dir) {
            let rel = self.lp(key);
            let found = self.fs.stat(&rel).ok().flatten();
            let Some(found) = found.filter(|d| !d.is_dir && d.size == v.size) else {
                if let Ok(staged) = self.fs.staging_path(&rel) {
                    let _ = std::fs::remove_file(staged);
                }
                continue;
            };
            let fs = self.fs.clone();
            let list = tokio::task::spawn_blocking(move || {
                wasl_chunk::chunk_reader(fs.open_read(&rel)?, &ChunkParams::for_size(found.size))
            })
            .await
            .map_err(|e| EngineError::Other(e.to_string()))?;
            let Ok(list) = list else { continue };
            if v.hash.as_deref().and_then(parse_hash) == Some(list.blake3) {
                remember_chunks(&self.store, &self.pair.id, key, &list)?;
                files.push((key, v, found));
            }
        }
        let above = |f: &str| {
            f.match_indices('/')
                .map(|(i, _)| f[..i].to_owned())
                .collect::<Vec<_>>()
        };
        let holding: HashSet<String> = files.iter().flat_map(|(f, ..)| above(f)).collect();
        let read_at = index.seq;
        for (key, v) in arriving.iter().filter(|(_, v)| v.is_dir) {
            if holding.contains(key) {
                bring_back_folders(index, key);
                record(index, key, v.clone(), 0, 0);
            }
        }
        for (key, v, found) in files {
            bring_back_folders(index, key);
            record_file(index, key, v.clone(), &found, since);
        }
        // One that holds something stays, and the scan counts it.
        let mut made: BTreeSet<String> = arriving
            .iter()
            .filter(|(key, v)| v.is_dir && index.get(key).is_none_or(|l| l.deleted || !l.is_dir))
            .map(|(key, _)| key.clone())
            .collect();
        made.extend(arriving.iter().flat_map(|(key, _)| deleted_above(index, key)));
        made.extend(
            unused
                .into_iter()
                .filter(|k| index.get(k).is_none_or(|l| l.deleted)),
        );
        let unused = self.remove_unused_folders(made);
        Ok((
            index.changes_since(read_at).into_iter().map(|(k, _)| k).collect(),
            unused,
        ))
    }

    /// What `link` reports past `since`: the entries, the sequence they reach, and whether it has
    /// more than one pull collects. Last, whether it stopped giving any for now: what was read is not all
    /// there is then.
    async fn collect(
        &self,
        link: &dyn PeerLink,
        mut since: u64,
        asked: &mut HashSet<String>,
    ) -> Result<(BTreeMap<String, Version>, u64, bool, bool)> {
        let mut remote: BTreeMap<String, Version> = BTreeMap::new();
        let (max_entries, max_bytes) = self.pull_limit;
        let (mut collected, mut bytes, mut truncated) = (0usize, 0usize, false);
        let mut waits = false;
        loop {
            let page: IndexPage = link
                .changes_since(self.share, since, PAGE)
                .await
                .map_err(peer_error)?;
            waits |= waits_there(&page);
            let said = asked_on(&page);
            for (k, v) in page.entries {
                // A key that could leave the folder (absolute, `..`, backslash, NUL) is the peer's
                // bug and stops the pull. A drive-like prefix (`a:b.txt`) is a fine name on
                // some disks: whether this one takes it is judged per item below.
                if !may_be_sent(&k) {
                    return Err(EngineError::Integrity(format!("peer sent a bad name: {k:?}")));
                }
                collected += 1;
                bytes += entry_bytes(&k, &v);
                match said.contains(&k) {
                    true => asked.insert(k.clone()),
                    false => asked.remove(&k),
                };
                remote.insert(k, v);
            }
            if page.next_since <= since && page.more {
                return Err(EngineError::Integrity("peer's index pages do not advance".into()));
            }
            since = page.next_since;
            if !page.more {
                break;
            }
            // Whole pages only, so `since` covers exactly what was collected.
            if collected >= max_entries || bytes >= max_bytes {
                truncated = true;
                break;
            }
        }
        Ok((remote, since, truncated, waits))
    }

    /// Whether `remote` has a new spelling of a name that is here, and nothing yet about the old one:
    /// a rename whose other half wasn't read, or a name clash.
    fn half_a_rename(&self, index: &Index, remote: &BTreeMap<String, Version>) -> bool {
        let new: HashMap<String, &String> = remote
            .iter()
            .filter(|(k, v)| !v.deleted && index.get(k).is_none_or(|l| l.deleted))
            .map(|(k, _)| (self.name(k), k))
            .collect();
        !new.is_empty()
            && index
                .entries
                .iter()
                .filter(|(k, e)| !e.version.deleted && e.seq > 0 && !remote.contains_key(*k))
                .any(|(k, _)| new.contains_key(&self.name(k)))
    }

    /// The names that `remote` has live, that were given up here for another spelling, and of whose other
    /// spelling it says nothing. If the peer gave that one up too, an earlier pull may have read it:
    /// without it, each of the two devices would wait for the other to follow.
    fn both_renamed(&self, index: &Index, remote: &BTreeMap<String, Version>) -> HashSet<String> {
        let back: HashSet<String> = remote
            .iter()
            .filter(|(k, v)| {
                let mine = index.get(k).filter(|l| l.deleted && !v.deleted);
                mine.is_some_and(|l| l.vv.compare(&v.vv) == Causality::Concurrent)
            })
            .map(|(k, _)| self.name(k))
            .collect();
        if back.is_empty() {
            return back;
        }
        let mine = index.entries.iter();
        mine.filter(|(k, e)| !e.version.deleted && e.seq > 0 && !remote.contains_key(*k))
            .map(|(k, _)| self.name(k))
            .filter(|name| back.contains(name))
            .collect()
    }

    /// What `link` reports up to `start` of the items with one of `names`, and of everything in them. None
    /// when it gives nothing for now.
    async fn read_before(
        &self,
        link: &dyn PeerLink,
        start: u64,
        names: &HashSet<String>,
    ) -> Result<Option<BTreeMap<String, Version>>> {
        let mut found = BTreeMap::new();
        let mut at = 0;
        while at < start {
            let page = link
                .changes_since(self.share, at, PAGE)
                .await
                .map_err(peer_error)?;
            if waits_there(&page) {
                return Ok(None);
            }
            for (k, v) in page.entries {
                let name = self.name(&k);
                if may_be_sent(&k) && above(&name).chain([name.as_str()]).any(|n| names.contains(n)) {
                    found.insert(k, v);
                }
            }
            if !page.more || page.next_since <= at {
                break;
            }
            at = page.next_since;
        }
        Ok(Some(found))
    }

    /// Of what a peer sent, the entries this device acts on; the rest are counted in `report`.
    /// The pair's rules apply to what peers send as much as to what the scan finds: an ignored or
    /// internal path, or a file version without a valid hash, is never acted on.
    fn allowed(
        &self,
        remote: BTreeMap<String, Version>,
        report: &mut PullReport,
    ) -> Result<Vec<(String, Version)>> {
        let rules = self.rules()?;
        Ok(remote
            .into_iter()
            .filter(|(k, v)| {
                let ok = acceptable(&rules, k, v);
                if !ok {
                    report.rejected += 1;
                } else if self.refuses(k) {
                    report.rejected += 1;
                    report.refused.push(k.clone());
                    return false;
                }
                ok
            })
            .collect())
    }

    /// Every live name on either side once `steps` ran, by the name it has on this disk (mapped as
    /// the disk needs): (spelling, on the peer's side). Two spellings there are one name.
    fn names(&self, index: &Index, steps: &[Step]) -> BTreeMap<String, BTreeSet<(String, bool)>> {
        let mut names: BTreeMap<String, BTreeSet<(String, bool)>> = BTreeMap::new();
        for (k, e) in &index.entries {
            if !e.version.deleted && e.seq > 0 {
                names
                    .entry(self.local_key(k))
                    .or_default()
                    .insert((k.clone(), false));
            }
        }
        for s in steps {
            let (key, v) = match s {
                Step::Take { key, version } => (key, version),
                Step::Conflict { key, winner, .. } => (key, winner),
                Step::Adopt { .. } => continue,
            };
            if !v.deleted {
                names
                    .entry(self.local_key(key))
                    .or_default()
                    .insert((key.clone(), true));
            }
        }
        names
    }

    fn local_key(&self, key: &str) -> String {
        wasl_core::identity::name_key(&self.lp(key))
    }

    /// Whether the name of `key`, or of a folder above it, is one of the `clashing` ones.
    fn held(&self, clashing: &BTreeSet<String>, key: &str) -> bool {
        !clashing.is_empty()
            && (clashing.contains(&self.local_key(key))
                || key
                    .match_indices('/')
                    .any(|(i, _)| clashing.contains(&self.local_key(&key[..i]))))
    }

    /// What a sync with `links` would do, from the last scan and what each device reports now.
    /// Nothing in the folder changes and no file content is asked for. Also returns the devices
    /// that report no file at all, which is what one still waiting for its own preview does.
    ///
    /// Each device is compared with this one, not with the others: one name spelled in two ways on
    /// two of them shows when it is pulled. A file only renamed to another spelling there shows as
    /// a download and a deletion; the pull renames it in place.
    pub async fn preview(&self, links: &[&dyn PeerLink]) -> Result<(Preview, Vec<DeviceId>, Vec<DeviceId>)> {
        let index = self.load_index()?;
        let mine = |k: &str| index.entries.get(k).filter(|e| !e.version.deleted);
        let file = |v: &Version| !v.deleted && !v.is_dir;
        let mut out: BTreeMap<String, Action> = BTreeMap::new();
        let mut same: BTreeSet<String> = BTreeSet::new();
        let mut theirs: BTreeSet<String> = BTreeSet::new();
        let (mut clashes, mut silent, mut waiting) = (BTreeSet::new(), Vec::new(), Vec::new());
        let mut notes: Vec<Note> = Vec::new();
        let gone_here = self.gone();
        let holds = self.store.lock().device_holds(&self.pair.id)?;
        let mut stop: Option<Stop> = None;
        for link in links {
            let mut asked = HashSet::new();
            let (remote, next, truncated, waits) = self.collect(*link, 0, &mut asked).await?;
            // It gives no list to compare with, which is not the same as holding nothing.
            if waits {
                waiting.push(link.peer());
                continue;
            }
            let mut report = PullReport::default();
            // Deleted here after the last change there: its next pull deletes it too, also when a rule
            // leaves it out here by now.
            let mut gone: Vec<(String, bool)> = index
                .entries
                .iter()
                .filter(|(_, e)| e.version.deleted && e.seq > 0)
                .filter_map(|(k, e)| {
                    let v = remote.get(k).filter(|v| !v.deleted)?;
                    (e.version.vv.compare(&v.vv) == Causality::Dominates).then(|| (k.clone(), v.is_dir))
                })
                .collect();
            // Not recorded yet: the person is asked first.
            gone.extend(gone_here.iter().filter_map(|k| {
                let (mine, v) = (index.get(k)?, remote.get(k).filter(|v| !v.deleted)?);
                let same = matches!(mine.vv.compare(&v.vv), Causality::Dominates | Causality::Equal);
                (same && !mine.deleted).then(|| (k.clone(), v.is_dir))
            }));
            let there: BTreeSet<String> = if gone.is_empty() {
                BTreeSet::new()
            } else {
                let live = remote.iter().filter(|(_, v)| !v.deleted);
                live.map(|(k, _)| k.clone()).collect()
            };
            let remote = self.allowed(remote, &mut report)?;
            if !report.refused.is_empty() {
                notes.push(Note::about(
                    "note.cant_hold_names",
                    &report.refused,
                    format!(
                        "This device can't hold these names, so they are left out: {}",
                        report.refused.join(", ")
                    ),
                ));
            }
            if !remote.iter().any(|(_, v)| file(v)) {
                silent.push(link.peer());
            }
            let peer = link.peer().to_string();
            let answer = holds.from.get(&peer).and_then(|r| r.answer);
            let (came, said, asking) = self.noted(&peer, answer)?;
            let read = PartRead {
                remote: &remote,
                asked: &asked,
                came: &came,
                said: &said,
                asking: &asking,
                next,
                truncated,
            };
            let judged = self.judge(*link, &index, &read).await?;
            if judged.waits {
                waiting.push(link.peer());
                continue;
            }
            stop = stop.or(judged.stop);
            // Reading from the start looks like beginning again there: how far this one is goes last.
            let mark = self
                .store
                .lock()
                .peer_since(&self.pair.id, &link.peer().to_string())?;
            if mark > 0 {
                let _ = link.changes_since(self.share, mark, 1).await;
            }
            let steps = plan_with(&index, &remote, self.mode);
            let live: HashMap<&str, &Version> = remote.iter().map(|(k, v)| (k.as_str(), v)).collect();
            let mut clashing: BTreeSet<String> = BTreeSet::new();
            for (name, spellings) in self.names(&index, &steps) {
                let keys: BTreeSet<&String> = spellings.iter().map(|(k, _)| k).collect();
                // One the peer renamed (the old spelling is gone there) is followed, not held.
                let still = |k: &&&String| live.get(k.as_str()).is_none_or(|v| !v.deleted);
                if keys.iter().filter(still).count() > 1 {
                    clashes.extend(keys.into_iter().cloned());
                    clashing.insert(name);
                }
            }
            for (k, v) in remote.iter().filter(|(_, v)| file(v)) {
                theirs.insert(k.clone());
                if mine(k).is_some_and(|e| e.version.same_content(v)) {
                    same.insert(k.clone());
                }
            }
            // A held name stays there, and so does the folder it is in.
            gone.retain(|(k, _)| !self.held(&clashing, k));
            keeps_no_folder_there(&mut gone, &there);
            for (key, is_dir) in gone {
                out.entry(key.clone()).or_insert_with(|| Action::DeleteRemote {
                    key,
                    remote_id: String::new(),
                    is_dir,
                    reason: "deleted here".into(),
                    why: Some(PlanReason::DeletedHere),
                });
            }
            let mut not_read = 0;
            for (k, e) in &index.entries {
                if e.seq == 0 || e.version.deleted || gone_here.contains(k) || self.held(&clashing, k) {
                    continue;
                }
                let here = local_entry(&self.lp(k), &e.version, e.local_mtime);
                match live.get(k.as_str()) {
                    // It has another version: ours is newer, or both changed and ours is kept.
                    Some(v) if !v.deleted => {
                        if !e.version.same_content(v) {
                            let action = match e.version.vv.compare(&v.vv) {
                                Causality::Dominates => {
                                    sent(k, here, "changed here", PlanReason::ChangedHere)
                                }
                                Causality::DominatedBy => continue,
                                _ => Action::Conflict {
                                    key: k.clone(),
                                    local: here,
                                    remote: peer_entry(k, v),
                                    local_rel: self.lp(k),
                                    parent_key: parent_of(k).unwrap_or("").to_owned(),
                                },
                            };
                            out.insert(k.clone(), action);
                        }
                    }
                    Some(v) if e.version.vv.compare(&v.vv) == Causality::DominatedBy => {}
                    // It may well have this one: its list wasn't read to the end.
                    None if truncated => not_read += 1,
                    there => {
                        // Deleted there, and not seen as deleted here: ours was edited since.
                        let edited =
                            there.is_some_and(|v| e.version.vv.compare(&v.vv) == Causality::Concurrent);
                        let (reason, why) = if edited {
                            ("changed here", PlanReason::ChangedHere)
                        } else {
                            ("new here", PlanReason::NewHere)
                        };
                        out.entry(k.clone()).or_insert_with(|| sent(k, here, reason, why));
                    }
                }
            }
            if truncated {
                notes.push(Note::new(
                    "note.other_device_partly_compared",
                    Values::default().count(not_read).other(remote.len().to_string()),
                    format!(
                        "Only the first {} items on the other device were compared. {not_read} more items here aren't counted.",
                        remote.len()
                    ),
                ));
            }
            for step in steps {
                let key = step_key(&step).to_owned();
                if self.held(&clashing, &key) {
                    continue;
                }
                // Both changed it, and it is deleted here: what the other has comes back.
                let back = matches!(step, Step::Conflict { .. });
                let version = match step {
                    // The same content: only its history is taken over.
                    Step::Take { version, .. }
                        if mine(&key).is_some_and(|e| e.version.same_content(&version)) =>
                    {
                        continue;
                    }
                    Step::Take { version, .. } => version,
                    // Deleted here and changed there: it comes back.
                    Step::Conflict { winner, .. } if mine(&key).is_none() => winner,
                    _ => continue,
                };
                let local_rel = self.lp(&key);
                let action = if version.deleted {
                    let Some(e) = mine(&key) else { continue };
                    Action::DeleteLocal {
                        key: key.clone(),
                        local_rel,
                        is_dir: e.version.is_dir,
                        reason: "deleted on the other device".into(),
                        why: Some(PlanReason::DeletedThere),
                    }
                } else if version.is_dir && mine(&key).is_some_and(|e| !e.version.is_dir) {
                    // A folder comes in the place of the file.
                    Action::DeleteLocal {
                        key: key.clone(),
                        local_rel,
                        is_dir: false,
                        reason: "deleted on the other device".into(),
                        why: Some(PlanReason::DeletedThere),
                    }
                } else if version.is_dir {
                    Action::MkdirLocal {
                        key: key.clone(),
                        local_rel,
                    }
                } else {
                    let overwrites = mine(&key).is_some();
                    let (reason, why) = if overwrites {
                        ("changed on the other device", PlanReason::ChangedThere)
                    } else if back && index.entries.contains_key(&key) {
                        (
                            "deleted here, still on the other device",
                            PlanReason::DeletedHereChangedThere,
                        )
                    } else {
                        ("new on the other device", PlanReason::NewThere)
                    };
                    Action::Download {
                        remote: peer_entry(&key, &version),
                        local_rel,
                        overwrites,
                        reason: reason.into(),
                        why: Some(why),
                        key: key.clone(),
                    }
                };
                out.insert(key, action);
            }
        }
        if links.is_empty() {
            // Nobody to compare with: what is gone from here is still known.
            for key in gone_here.iter() {
                let deletion = Action::DeleteRemote {
                    key: key.clone(),
                    remote_id: String::new(),
                    is_dir: index.get(key).is_some_and(|v| v.is_dir),
                    reason: "deleted here".into(),
                    why: Some(PlanReason::DeletedHere),
                };
                out.insert(key.clone(), deletion);
            }
        }
        for key in &clashes {
            out.insert(
                key.clone(),
                Action::Skip {
                    key: key.clone(),
                    reason: "the same name is spelled in two ways".into(),
                    why: Some(PlanReason::SameNameTwoSpellings),
                    warn: true,
                },
            );
        }
        if !clashes.is_empty() {
            let names: Vec<&String> = clashes.iter().collect();
            notes.push(Note::about(
                "note.names_read_the_same",
                &names,
                same_names_note(&clashes),
            ));
        }
        self.keep_folders_here(&mut out);
        let mut s = PlanSummary {
            local_files: index
                .entries
                .iter()
                .filter(|(k, e)| e.seq > 0 && file(&e.version) && !gone_here.contains(*k))
                .count() as u32,
            remote_files: theirs.len() as u32,
            unchanged: same.iter().filter(|k| !out.contains_key(*k)).count() as u32,
            warnings: notes.iter().map(|n| n.text.clone()).collect(),
            warning_words: notes.iter().map(|n| n.words.clone()).collect(),
            ..PlanSummary::default()
        };
        if !waiting.is_empty() {
            s.not_compared = s.local_files;
        }
        if stop.is_none() {
            stop = self.stop_here()?.0;
        }
        let blocked = stop.is_some();
        if let Some(stop) = stop {
            stopped_by(&mut s, stop);
        }
        let mut sizes = HashMap::new();
        for a in out.values() {
            match a {
                Action::Upload { local, .. } => {
                    s.uploads += 1;
                    s.upload_bytes += local.size;
                }
                Action::Download { remote, .. } => {
                    s.downloads += 1;
                    s.download_bytes += remote.size.unwrap_or(0);
                }
                Action::Conflict { .. } => s.conflicts += 1,
                Action::MkdirLocal { .. } | Action::MkdirRemote { .. } => s.mkdirs += 1,
                Action::DeleteLocal { key, .. } => {
                    s.delete_local += 1;
                    sizes.insert(key.clone(), mine(key).map_or(0, |e| e.version.size));
                }
                Action::DeleteRemote { key, .. } => {
                    s.delete_remote += 1;
                    if let Some(e) = mine(key) {
                        sizes.insert(key.clone(), e.version.size);
                    }
                }
                Action::Skip { key, .. } => {
                    s.skips += 1;
                    if let Some(e) = mine(key) {
                        sizes.insert(key.clone(), e.version.size);
                    }
                }
                _ => {}
            }
        }
        let mut reason_words: Vec<ReasonWords> = Vec::new();
        for reason in out.values().filter_map(Action::why) {
            if reason_words.iter().all(|r| r.reason != reason) {
                reason_words.push(ReasonWords {
                    reason,
                    words: reason.words(Lang::En),
                });
            }
        }
        let (notes, note_words) = notes.into_iter().map(|n| (n.text, n.words)).unzip();
        let plan = SyncPlan {
            actions: out.into_values().collect(),
            summary: s,
            blocked,
        };
        let preview = Preview {
            plan,
            note_words,
            reason_words,
            notes,
            infos: Vec::new(),
            sizes,
        };
        Ok((preview, silent, waiting))
    }

    /// Takes out of a preview the folders that would be deleted here and will stay: a folder is
    /// only removed once it is empty, and something in it may be edited or left out by a rule.
    fn keep_folders_here(&self, out: &mut BTreeMap<String, Action>) {
        let mut going: HashSet<String> = out
            .values()
            .filter_map(|a| match a {
                Action::DeleteLocal { local_rel, .. } => Some(local_rel.clone()),
                _ => None,
            })
            .collect();
        // Deepest first, so a folder that stays keeps the ones above it.
        let folders: Vec<(String, String)> = out
            .values()
            .rev()
            .filter_map(|a| match a {
                Action::DeleteLocal {
                    key,
                    local_rel,
                    is_dir: true,
                    ..
                } => Some((key.clone(), local_rel.clone())),
                _ => None,
            })
            .collect();
        for (key, rel) in folders {
            let stays = self.fs.list(&rel).is_ok_and(|children| {
                children.iter().any(|c| {
                    !wasl_fs::is_internal_name(&c.name) && !going.contains(&format!("{rel}/{}", c.name))
                })
            });
            if stays {
                going.remove(&rel);
                out.remove(&key);
            }
        }
    }

    /// Applies what `link`'s device changed since the last pull from it.
    pub async fn pull(&self, link: &dyn PeerLink) -> Result<PullReport> {
        let peer = link.peer().to_string();
        let arriving_key = arriving_key(&self.pair.id);
        let removing_key = removing_key(&self.pair.id);
        let cut = |key: &str| -> Result<bool> { Ok(self.store.lock().setting(key)?.is_some()) };
        if cut(&arriving_key)? || cut(&removing_key)? {
            self.scan().await?; // An earlier pull was stopped: its note is dealt with first.
        }
        let guarded = self.pair.mass_delete_guard;
        let (before, came) = {
            let s = self.store.lock();
            let before = s.device_holds(&self.pair.id)?.from.remove(&peer);
            (before, s.came(&self.pair.id, &peer)?)
        };
        // Until something here changes: what was read is dropped, and read again when the device gives it.
        let waits = || {
            Ok(PullReport {
                waits_there: true,
                ..PullReport::default()
            })
        };
        let Some(mut start) = self.read_so_far(link).await? else {
            return waits();
        };
        // The guard was turned off: what it held is read again.
        if let Some(r) = before
            .as_ref()
            .filter(|r| !guarded && (r.stop.is_some() || r.answered.is_some() || r.left_out))
        {
            start = start.min(r.begun);
        }
        let mut asked = HashSet::new();
        // Nothing here has changed yet, so a stop is free to drop what is being read.
        let read = self.unless_stopped(self.collect(link, start, &mut asked)).await;
        let (mut remote, mut since, mut truncated, held) = read.ok_or(EngineError::Cancelled)??;
        if held {
            return waits();
        }
        let mut index = self.load_index()?;
        let both = self.both_renamed(&index, &remote);
        if start > 0 && !both.is_empty() {
            let Some(earlier) = self.read_before(link, start, &both).await? else {
                return waits();
            };
            for (k, v) in earlier {
                remote.entry(k).or_insert(v);
            }
        }
        // The old names of a big renamed folder come after all its new ones.
        let mut in_parts = false;
        for _ in 0..MORE_FOR_A_RENAME {
            if !truncated || !self.half_a_rename(&index, &remote) {
                break;
            }
            in_parts = true;
            let (more, held);
            (more, since, truncated, held) = self.collect(link, since, &mut asked).await?;
            if held {
                return waits();
            }
            remote.extend(more);
        }
        let was = |key: &str| index.get(key).filter(|v| v.deleted).map(|v| v.vv.clone());
        // What was deleted elsewhere, and is news here: a deletion of this device's own can come back.
        // Without a text, too: a device that has put its version aside for another keeps the text.
        let gone_there: HashMap<String, VersionVector> = remote
            .iter()
            .filter(|(_, v)| v.deleted && v.hash.is_none())
            .filter(|(k, v)| was(k).is_none_or(|own| !covers(&own, &v.vv)))
            .map(|(k, v)| (k.clone(), v.vv.clone()))
            .collect();
        let mut report = PullReport {
            truncated,
            ..PullReport::default()
        };
        let mut remote = self.allowed(remote, &mut report)?;
        let read_at = index.seq;
        let mut changed: Vec<String> = Vec::new();
        // The mass-delete guard, before anything here changes.
        let answer = before.as_ref().and_then(|r| r.answer);
        let going_on = before.as_ref().filter(|r| start > r.begun);
        let begun = going_on.map_or(start, |r| r.begun);
        let stopped = going_on.and_then(|r| r.stop.clone());
        let (_, said, asking) = self.noted(&peer, answer)?;
        let judged = self
            .judge(
                link,
                &index,
                &PartRead {
                    remote: &remote,
                    asked: &asked,
                    came: &came,
                    said: &said,
                    asking: &asking,
                    next: since,
                    truncated,
                },
            )
            .await?;
        if judged.waits {
            return waits();
        }
        // Files of a yes that are there again: that yes says nothing about a later deletion of theirs.
        let back: Vec<String> = (remote.iter())
            .filter(|(k, v)| !v.deleted && said.contains(k))
            .map(|(k, _)| k.clone())
            .collect();
        if !judged.came.is_empty() {
            self.store.lock().note_came(&self.pair.id, &peer, &judged.came)?;
        }
        // The deletions a person agreed to: what is recorded of them says so.
        let mut agreed: HashSet<String> = asked;
        let mut yes_to: Vec<String> = Vec::new();
        match answer {
            Some(Answer::Approve) => {
                yes_to.clone_from(&judged.said);
                agreed.extend(judged.said);
            }
            Some(Answer::Restore) => {
                let back: HashSet<&str> = judged.said.iter().map(String::as_str).collect();
                let folders: HashSet<&str> = judged.said.iter().flat_map(|k| above(k)).collect();
                remote.retain(|(k, v)| {
                    let wanted = back.contains(k.as_str()) || (v.deleted && folders.contains(k.as_str()));
                    if wanted && let Some(e) = index.entries.get(k).cloned() {
                        // Newer than the deletion, so the others get it back.
                        let mut vv = e.version.vv.clone();
                        vv.merge(&v.vv);
                        let mine = Version {
                            vv: index.ticked(&vv),
                            author: index.me,
                            ..e.version.clone()
                        };
                        record_as(&mut index, k, mine, &e);
                    }
                    !wanted
                });
                report.restored = judged.said.len();
                for k in &judged.said {
                    let size = index.get(k).map_or(0, |v| v.size);
                    report.sent_back.changed(k, size);
                }
            }
            None => {}
        }
        // One stop is for all of a reading, so its later parts wait as the first did.
        report.stop = stopped.clone().filter(|_| guarded).or(judged.stop);
        let mut held: HashSet<String> = HashSet::new();
        let mut waiting_folders: Vec<String> = Vec::new();
        if report.stop.is_some() {
            // Nobody agreed to any of these yet. The ones that only have another name now wait too: the
            // file that came for one of them can't stand for a second one in the next run then.
            held.extend(judged.unasked);
            held.extend(judged.renamed.iter().map(|(k, _)| k.clone()));
            report.kept = held.len();
            // A folder waits with what is in it, and so does what comes in the place of a file.
            remote.retain(|(k, v)| {
                if held.contains(k) || above(k).any(|dir| held.contains(dir)) {
                    return false;
                }
                let under = format!("{k}/");
                let holds_files = v.deleted
                    && index.get(k).is_some_and(|l| l.is_dir && !l.deleted)
                    && index
                        .entries
                        .range(under.clone()..)
                        .take_while(|(f, _)| f.starts_with(&under))
                        .any(|(_, e)| !e.version.deleted && !e.version.is_dir);
                if holds_files {
                    waiting_folders.push(k.clone());
                }
                !holds_files
            });
        }
        // Gone from here and not recorded: a newer version of it waits for the same answer.
        let gone = self.gone();
        if !gone.is_empty() {
            let all = remote.len();
            remote.retain(|(k, v)| {
                let mine = index.get(k).filter(|l| !l.deleted && gone.contains(k));
                v.deleted
                    || mine.is_none_or(|l| {
                        matches!(l.vv.compare(&v.vv), Causality::Equal | Causality::Dominates)
                    })
            });
            report.kept += all - remote.len();
        }
        let yes = Yes {
            peer: &peer,
            files: yes_to.iter().cloned().collect(),
        };
        // Every key not dealt with yet, and in the end the ones left for a later pull: a folder
        // isn't judged while something in it still waits.
        let mut waiting = Waiting::default();
        // The folder went since it was looked at, its drive unplugged, say. Nothing was changed yet: the
        // person's answer, and what was read, are as they were for the run that finds it back.
        if let Some(e) = crate::support::root_gone(self.fs.as_ref()) {
            return Err(e.into());
        }
        // What moved with a followed rename, noted down before the disk changed.
        let mut moved: Vec<(String, Version)> = Vec::new();
        let (steps, leaving) = self
            .same_names(
                &mut index,
                &PeerPage {
                    held: held
                        .iter()
                        .flat_map(|k| above(k).chain([k.as_str()]))
                        .map(|k| self.name(k))
                        .collect(),
                    yes: Some(&yes),
                    ..PeerPage::new(&remote, truncated, in_parts)
                },
                &mut waiting,
                &mut moved,
                &mut changed,
                &mut report,
            )
            .await;
        // A rename in place that was stopped is the end of the run, not a step that failed: the
        // steps after it must not run on a disk the process has left.
        if self.killed() {
            return Err(EngineError::Other("fault plan: the pull was stopped".into()));
        }

        // Merged histories first, then folders (parents first), files, and deletions (children
        // first), so a file's folder exists and a folder is empty when it goes.
        let mut ordered: Vec<Step> = steps;
        // What only moved with a renamed folder goes as soon as its new copy is made: a long download
        // that is cut off then leaves nothing half done.
        let texts: HashSet<&str> = leaving.values().filter_map(|h| h.as_deref()).collect();
        let soon = |s: &Step| match s {
            Step::Take { key, version } if version.deleted => leaving.contains_key(key),
            Step::Take { version, .. } => version.hash.as_deref().is_some_and(|h| texts.contains(h)),
            _ => false,
        };
        ordered.sort_by_key(|s| step_order(s, soon(s)));
        // How many files here hold each text that is leaving a name: counted when the first one goes.
        let mut copies: Option<HashMap<&str, usize>> = None;
        // What arrives where something was deleted here, folders first. The disk changes before the
        // index is saved, so this is noted down for the scan after a stop in between.
        let arriving: Vec<(&str, &Version)> = ordered
            .iter()
            .filter_map(|s| match s {
                Step::Take { key, version: v } | Step::Conflict { key, winner: v, .. } => {
                    Some((key.as_str(), v))
                }
                Step::Adopt { .. } => None,
            })
            // The saved index knows nothing yet of a folder that was renamed here.
            .filter(|(key, v)| !v.deleted && (!moved.is_empty() || made_again(&index, key, v.is_dir)))
            .collect();
        let made_again: HashSet<String> = arriving.iter().map(|(k, _)| (*k).to_owned()).collect();
        if !arriving.is_empty() {
            let all: Vec<(&str, &Version)> = moved
                .iter()
                .map(|(k, v)| (k.as_str(), v))
                .chain(arriving)
                .collect();
            self.note_arriving(&all)?;
        }
        // Files that are about to go: gone but not recorded after a stop, they would look deleted here,
        // and the person would be asked about them once more.
        let removing: Vec<(&str, &Version, bool)> = ordered
            .iter()
            .filter_map(|s| match s {
                Step::Take { key, version } if version.deleted => Some((key.as_str(), version)),
                _ => None,
            })
            .filter(|(k, _)| index.get(k).is_some_and(|l| !l.deleted && !l.is_dir))
            .map(|(k, v)| (k, v, agreed.contains(k)))
            .collect();
        if !removing.is_empty() {
            let note = serde_json::to_string(&removing).map_err(|e| EngineError::Other(e.to_string()))?;
            self.store.lock().set_setting(&removing_key, &note)?;
        }
        let mut unused: BTreeSet<String> = BTreeSet::new();
        // A step that waits for something later in this same pull comes up once more at the end.
        let mut todo: VecDeque<(Step, bool)> = ordered.into_iter().map(|s| (s, false)).collect();
        let mut waited: Vec<Step> = Vec::new();
        let texts_here: HashSet<&str> = index
            .entries
            .values()
            .filter(|e| !e.version.deleted)
            .filter_map(|e| e.version.hash.as_deref())
            .collect();
        let to_fetch: Vec<(&str, u64)> = todo
            .iter()
            .filter_map(|(s, _)| match s {
                Step::Take { key, version }
                | Step::Conflict {
                    key, winner: version, ..
                } => Some((key.as_str(), version)),
                Step::Adopt { .. } => None,
            })
            .filter(|(_, v)| !v.deleted && !v.is_dir)
            .filter(|(_, v)| v.hash.as_deref().is_some_and(|h| !texts_here.contains(h)))
            .map(|(k, v)| (k, v.size))
            .collect();
        self.run(|r| r.expect(&to_fetch));
        let mut both_agreed: Vec<String> = Vec::new();
        while let Some((step, last_try)) = todo.pop_front() {
            if self.stopped() {
                // Between two steps: what is done is saved below, and the rest is read again.
                report.stopped = true;
                report.deferred += 1 + todo.len() + waited.len();
                let rest = todo.iter().map(|(s, _)| s).chain(&waited);
                let rest = std::iter::once(&step).chain(rest);
                report.later.extend(rest.map(|s| step_key(s).to_owned()));
                break;
            }
            let key = step_key(&step).to_owned();
            let again = (!last_try).then(|| step.clone());
            let outcome = match step {
                Step::Adopt {
                    key,
                    vv,
                    mtime,
                    author,
                } => {
                    if let Some(e) = index.entries.get(&key).cloned() {
                        // Both sides' deletions of it were agreed to, so theirs together is too.
                        if e.asked && e.version.deleted && agreed.contains(&key) {
                            both_agreed.push(key.clone());
                        }
                        let mut v = e.version.clone();
                        report.said_again += usize::from(v.vv == vv);
                        v.vv = vv;
                        v.mtime = mtime;
                        v.author = author;
                        record_as(&mut index, &key, v, &e);
                    }
                    report.adopted += 1;
                    Ok(())
                }
                // Asked again right before each: the files that come first can take hours.
                Step::Take { key, version }
                    if (version.deleted || version.is_dir) && !self.yes_stands(&yes, &key) =>
                {
                    Err(Deferred::Later)
                }
                Step::Take { key, version } => {
                    let text = leaving
                        .get(&key)
                        .filter(|_| version.deleted)
                        .and_then(|h| h.as_deref());
                    let others = text.map(|h| {
                        copies
                            .get_or_insert_with(|| live_copies(&index, &texts))
                            .entry(h)
                            .or_default()
                    });
                    match others {
                        // Its new copy isn't here: nobody deleted the text, so this one stays, a file
                        // like any other from now on.
                        Some(n) if *n < 2 => Ok(()),
                        others => {
                            let done = self
                                .take(link, &mut index, &key, &version, &waiting, &mut report)
                                .await;
                            if let (Ok(()), Some(n)) = (&done, others) {
                                *n -= 1;
                            }
                            done
                        }
                    }
                }
                Step::Conflict {
                    key,
                    winner,
                    copy_key,
                } => {
                    // As the other device has it: `winner` has seen the version here too.
                    let theirs = remote.iter().find(|(k, _)| *k == key).map(|(_, v)| &v.vv);
                    let r = self
                        .resolve(
                            &mut index,
                            &key,
                            (&winner, theirs.unwrap_or(&winner.vv)),
                            copy_key.as_deref(),
                            &mut changed,
                            &mut report,
                        )
                        .await;
                    match r {
                        Ok(put_aside) => {
                            let taken = self
                                .take(link, &mut index, &key, &winner, &waiting, &mut report)
                                .await;
                            // One that only waits was not resolved: it would be news at every pull.
                            report.conflicts += usize::from(put_aside || taken.is_ok());
                            taken
                        }
                        Err(e) => Err(e),
                    }
                }
            };
            if self.killed() {
                return Err(EngineError::Other("fault plan: the pull was stopped".into()));
            }
            if !matches!(outcome, Err(Deferred::Later | Deferred::Waits)) {
                waiting.remove(&key, &self.name(&key));
            }
            if outcome.is_err() && made_again.contains(&key) {
                unused.extend(self.remove_unused_folders(deleted_above(&index, &key).collect()));
            }
            match &outcome {
                Ok(()) => self.run(|r| r.done(&key, false)),
                Err(Deferred::Never | Deferred::Refused) => self.run(|r| r.done(&key, true)),
                // Still to fetch, from this device or another one.
                Err(Deferred::Later | Deferred::Waits) => {}
            }
            match (outcome, again) {
                (Err(Deferred::Waits), Some(step)) => waited.push(step),
                (Ok(()), _) => changed.push(key),
                (Err(why @ (Deferred::Later | Deferred::Waits)), _) => {
                    report.deferred += 1;
                    let rel = self.lp(&key);
                    if why == Deferred::Later && self.held_open(&rel) {
                        report.open_here.push(rel);
                    }
                    report.later.push(key);
                }
                // Something the peer got wrong: skipped for good, it does not hold back the rest.
                (Err(Deferred::Never), _) => report.rejected += 1,
                // A name this disk refuses: skipped and named, and not read again.
                (Err(Deferred::Refused), _) => {
                    report.rejected += 1;
                    report.refused.push(key);
                }
            }
            if todo.is_empty() {
                // The deepest first: what waits, waits for what is inside it.
                waited.sort_by_key(|s| std::cmp::Reverse(step_key(s).matches('/').count()));
                todo.extend(waited.drain(..).map(|s| (s, true)));
            }
        }
        report.moved = std::mem::take(&mut report.pulled).list(&mut report.files, &report.kept_both);
        report.refused.sort();
        report.refused.dedup();
        // Folders brought back and copies made on the way are not the key of any step. What a step
        // left half done is not saved: the next scan says what is there.
        let on_the_way = index.changes_since(read_at).into_iter().map(|(k, _)| k);
        changed.extend(on_the_way.filter(|k| !waiting.keys.contains(k)));
        let agreed: Vec<String> = remote
            .iter()
            .filter(|(k, v)| {
                agreed.contains(k)
                    && index
                        .entries
                        .get(k)
                        .is_some_and(|e| e.seq > read_at && e.version.vv == v.vv)
            })
            .map(|(k, _)| k.clone())
            .collect();
        index.mark_asked(agreed.iter().chain(&both_agreed));
        let same_there: Vec<u64> = remote
            .iter()
            .filter_map(|(k, v)| {
                let mine = index.entries.get(k)?;
                (mine.seq > 0 && mine.version.vv == v.vv).then_some(mine.seq)
            })
            .collect();
        let taken_back = self.taken_back(&yes, &index)?;
        // Where something waits for an answer the reading begins again once it is through: each run
        // looks afresh, and the answer reaches all of it.
        let again = report.stop.is_some()
            || report.kept > 0
            || going_on.is_some_and(|r| r.left_out)
            || !taken_back.is_empty();
        // With an answer to some of it, a reading in several parts first carries that out everywhere:
        // what else it holds is asked about when it begins again.
        let asked_later = answer.is_some() && (truncated || going_on.is_some());
        // What the person said yes to and is still here: the run was stopped, the folder went, a program has
        // one open. The yes stays for it, so it is neither lost nor taken for a small deletion later; a stop
        // makes it a question again ([`Store::take_answers_back`]).
        yes_to.retain(|k| {
            let here = index.get(k).is_some_and(|l| !l.deleted && !l.is_dir);
            report.deferred > 0 && here && !taken_back.contains(k)
        });
        let left_out = again && !taken_back.is_empty();
        let yes = before.as_ref().filter(|_| answer.is_some());
        let yes = yes.and_then(|r| r.answered.clone().or(r.stop.clone()));
        // Beside a new question they are asked about once more, with the others.
        let goes_on = !yes_to.is_empty() && (report.stop.is_none() || asked_later);
        yes_to.extend(taken_back.iter().cloned());
        if report.stop.is_some() && stopped.is_none() && !goes_on && !yes_to.is_empty() {
            // The question counts them too.
            let (here, asked) = (live_files(&index), count(judged.ask.len() + yes_to.len()));
            let cfg = guards::GuardConfig::default().still_asking();
            let all = guards::arriving(&cfg, here, here.saturating_sub(asked), asked);
            report.stop = all.or(report.stop);
        }
        let ask = match &report.stop {
            Some(_) if stopped.is_some() => None,
            Some(_) => Some(
                (judged.ask.into_iter())
                    .chain(waiting_folders)
                    .chain(yes_to)
                    .collect(),
            ),
            None if truncated => None,
            None => Some(taken_back.into_iter().collect()),
        };
        let reading = if truncated {
            Some(Reading {
                begun,
                stop: report.stop.clone(),
                answer,
                answered: yes,
                left_out: again,
            })
        } else if goes_on {
            Some(Reading {
                begun,
                stop: None,
                answer,
                answered: yes,
                left_out: again,
            })
        } else {
            again.then(|| Reading {
                begun,
                stop: report.stop.clone().filter(|_| !asked_later),
                left_out,
                ..Reading::default()
            })
        };
        report.truncated |= asked_later && again;
        let is_gone = |k: &String| index.get(k).is_none_or(|l| l.deleted || l.is_dir);
        let used = judged.renamed.into_iter().filter(|(k, _)| is_gone(k));
        let reading = ReadingNote {
            reading,
            ask,
            used: used.map(|(_, to)| to).collect(),
            back,
            went_by: answer,
            unfinished: report.deferred > 0,
        };
        let dropped: Vec<String> = changed
            .iter()
            .filter(|k| !index.entries.contains_key(*k))
            .cloned()
            .collect();
        // Read again from the same point next time unless everything was applied.
        let since = match report.deferred == 0 && (truncated || !again) {
            true => Some(since),
            false => again.then_some(begun),
        };
        {
            let mut s = self.store.lock();
            let keys = (changed.as_slice(), dropped.as_slice());
            s.save_pull(&self.pair.id, &index, keys, &peer, since, report.news(), reading)?;
            let now = self.clock.now_ms();
            settle_conflicts(&s, self.fs.as_ref(), &self.pair.id, &index, &gone_there, now)?;
            if !made_again.is_empty() || !moved.is_empty() {
                let now = self.clock.now_ms();
                unused.extend(load_unused(&s, &self.pair.id, now)?);
                // What the index says of a folder that still waits is not saved.
                unused.retain(|k| waiting.keys.contains(k) || index.get(k).is_none_or(|l| l.deleted));
                save_unused(&s, &self.pair.id, &unused, now)?;
            }
            // Following a rename notes it down also when nothing in the folder was unchanged here.
            s.remove_setting(&arriving_key)?;
            s.remove_setting(&removing_key)?;
            s.remove_setting(&renaming_key(&self.pair.id))?;
        }
        self.run(|r| {
            r.runs()
                .says_the_same(&self.store, &self.pair.id, link.peer(), same_there);
        });
        // Asked once more, now that all of it is here: that tells the other device so.
        if let Some(all) = since.filter(|s| *s > start && !truncated && !again) {
            let _ = self.unless_stopped(link.changes_since(self.share, all, 1)).await;
        }
        Ok(report)
    }

    /// The steps that bring `index` up to date with `remote`, under the name rule (ADR-0004), on
    /// this device's names and the peer's alike:
    /// - A file or folder the peer renamed to another spelling of the same name (`Foo.txt` to
    ///   `foo.txt`, NFD to NFC, in one folder) is renamed here in place ([`Self::follow_rename`]),
    ///   with what was changed in it here.
    /// - One **this** device renamed that way, and the peer changed under its old name meanwhile,
    ///   waits: the peer follows the rename at its own next pull, and its change then arrives
    ///   under the new name.
    /// - A name held twice otherwise is a **name clash**: two spellings live here, two live in
    ///   what the peer sent, or one each that are not a rename. Every key with that name, and
    ///   everything under it, stays out of this pull (and is read again at the next) until one of
    ///   them is renamed; the spellings are listed in [`PullReport::clashes`].
    ///
    /// Every key that still has a step, held or not, goes into `open`.
    async fn same_names(
        &self,
        index: &mut Index,
        peer: &PeerPage<'_>,
        open: &mut Waiting,
        noted: &mut Vec<(String, Version)>,
        changed: &mut Vec<String>,
        report: &mut PullReport,
    ) -> (Vec<Step>, Leaving) {
        let mut steps = plan_with(index, peer.remote, self.mode);
        let theirs = &peer.versions;
        // Every live name on either side, as this disk has it: two keys that the disk would give
        // one name are one name, whatever they look like on the peer.
        let names = self.names(index, &steps);
        let local_key = |key: &str| self.local_key(key);
        // Folders renamed here that way (the old spelling a tombstone, another one live), unless
        // the peer has since brought the old spelling back.
        let left: HashSet<String> = index
            .entries
            .iter()
            .filter(|(k, e)| {
                e.version.deleted
                    && e.version.is_dir
                    && names.get(&local_key(k)).is_some_and(|n| {
                        n.iter()
                            .any(|(o, p)| !p && o != *k && index.get(o).is_some_and(|v| v.is_dir))
                    })
                    && theirs
                        .get(k.as_str())
                        .is_none_or(|t| t.deleted || e.version.vv.compare(&t.vv) != Causality::DominatedBy)
            })
            .map(|(k, _)| k.clone())
            .collect();
        fn left_above<'a>(left: &HashSet<String>, key: &'a str) -> Option<&'a str> {
            above(key).find(|dir| left.contains(*dir))
        }
        let mut renamed: HashMap<String, String> = HashMap::new(); // old key to new key
        let mut leaving = Leaving::new();
        let mut clashing: HashSet<String> = HashSet::new(); // name keys
        let mut waiting: HashSet<String> = HashSet::new(); // name keys
        // What the peer has in a folder that is a file here, spelled another way (`Docs/a.txt` and the
        // file `docs`): neither can be made without the other going, so a person has to choose.
        for s in &steps {
            let (Step::Take { key, version }
            | Step::Conflict {
                key, winner: version, ..
            }) = s
            else {
                continue;
            };
            for dir in above(key).filter(|_| !version.deleted) {
                let nk = local_key(dir);
                let file = names.get(&nk).and_then(|n| {
                    n.iter()
                        .find(|(o, p)| !p && o != dir && index.get(o).is_some_and(|v| !v.is_dir))
                });
                // One the peer made a folder of (`docs` is deleted there) is replaced as usual.
                if let Some((o, _)) = file
                    && theirs.get(o.as_str()).is_none_or(|t| !t.deleted)
                {
                    report.clashes.extend([dir.to_owned(), o.clone()]);
                    clashing.insert(nk);
                }
            }
        }
        for (nk, spellings) in &names {
            if above(nk).any(|dir| waiting.contains(dir)) || clashing.contains(nk) {
                continue;
            }
            let side = |peer: bool| -> Vec<&str> {
                spellings
                    .iter()
                    .filter(|(_, p)| *p == peer)
                    .map(|(k, _)| k.as_str())
                    .collect()
            };
            let (here, there) = (side(false), side(true));
            let keys: BTreeSet<&str> = here.iter().chain(&there).copied().collect();
            if keys.len() < 2 {
                // New on the peer, in a folder renamed here: taken under the old name it would
                // make that folder again on a disk that keeps the two spellings apart.
                if here.is_empty()
                    && let Some(dir) = left_above(&left, there[0])
                    && !matches!(self.fs.stat(&self.lp(dir)), Ok(Some(_)))
                {
                    waiting.insert(nk.clone());
                }
                continue;
            }
            // Following the rename would settle what the person is asked about.
            if peer.held.contains(nk) {
                waiting.insert(nk.clone());
                continue;
            }
            if let ([old], [new]) = (here.as_slice(), there.as_slice()) {
                let (old, new) = (*old, *new);
                if renamed.contains_key(old) {
                    continue;
                }
                let gone = theirs.get(old).filter(|t| t.deleted);
                let how = gone.zip(index.get(old)).map(|(t, mine)| mine.vv.compare(&t.vv));
                let peer_renamed = how.is_some_and(|c| c != Causality::Dominates);
                let we_renamed = left_above(&left, new).is_some()
                    || index.get(new).zip(theirs.get(new)).is_some_and(|(mine, t)| {
                        mine.deleted && mine.vv.compare(&t.vv) == Causality::Concurrent
                    });
                let one_folder = parent_of(old) == parent_of(new);
                let to_file =
                    index.get(old).is_some_and(|v| v.is_dir) && theirs.get(new).is_some_and(|v| !v.is_dir);
                let from_folder =
                    index.get(old).is_some_and(|v| !v.is_dir) && theirs.get(new).is_some_and(|v| v.is_dir);
                // Each side renamed to the name the other left: one of the two follows, the same
                // one on both. A peer that knew this very version when it left the name has nothing
                // to follow. With a folder on one side and a file on the other, it is the file that
                // follows: a folder can't become one.
                let peer_done = how == Some(Causality::DominatedBy);
                if peer_renamed
                    && one_folder
                    && !to_file
                    && (!we_renamed || peer_done || from_folder || new > old)
                {
                    match self
                        .follow_rename(index, (old, new), peer, noted, changed, report)
                        .await
                    {
                        Follow::Done(moved, left) => {
                            renamed.extend(moved);
                            leaving.extend(left);
                            continue;
                        }
                        // Something in it changed since the scan, or is open: the steps would
                        // take the folder apart, so all of it waits for the next pull.
                        Follow::Later => {
                            report.open_here.extend(self.open_inside(old));
                            waiting.insert(nk.clone());
                            continue;
                        }
                        // The steps would delete the one item there is: the person is told
                        // the two names instead.
                        Follow::CannotTell => {}
                    }
                } else if to_file
                    && peer_renamed
                    && !we_renamed
                    && !peer.truncated
                    && self.keeps_something(index, old, theirs)
                    || from_folder && !peer_renamed && left_above(&left, old).is_none()
                {
                    // A file took a folder's place on one device, and the other one's folder is newer
                    // or holds something of its own. That is no rename to follow or to wait for.
                } else if we_renamed || left_above(&left, old).is_some() {
                    waiting.insert(nk.clone());
                    continue;
                } else if peer_renamed && how != Some(Causality::Concurrent) {
                    continue;
                }
            }
            clashing.insert(nk.clone());
            let now_at = |k: &&str| renamed.get(*k).cloned().unwrap_or_else(|| (*k).to_owned());
            report.clashes.extend(keys.iter().map(now_at));
        }
        report.clashes.sort();
        report.clashes.dedup();
        if !changed.is_empty() {
            steps = plan_with(index, peer.remote, self.mode);
        }
        // Moved along, to go once the file steps have copied them. Where the peer has an item of its own
        // under the name, that decides.
        leaving.retain(|k, _| theirs.get(k.as_str()).is_none_or(|t| t.deleted));
        steps.retain(|s| !leaving.contains_key(step_key(s)));
        for key in leaving.keys() {
            if let Some(mine) = index.get(key) {
                let mut vv = mine.vv.clone();
                if let Some(t) = theirs.get(key.as_str()) {
                    vv.merge(&t.vv);
                }
                let version = self.tombstone(index, mine, vv.ticked(index.me));
                steps.push(Step::Take {
                    key: key.clone(),
                    version,
                });
            }
        }
        for s in &steps {
            open.insert(step_key(s), self.name(step_key(s)));
        }
        // A key is held when its name, or a folder above it, clashes or waits.
        if !clashing.is_empty() || !waiting.is_empty() {
            steps.retain(|s| {
                let nk = local_key(step_key(s));
                let any_of = |names: &HashSet<String>| {
                    names.contains(&nk) || above(&nk).any(|dir| names.contains(dir))
                };
                let held = any_of(&clashing);
                let out = held || any_of(&waiting);
                report.held += usize::from(held);
                report.deferred += usize::from(out);
                if out && !held {
                    report.later.push(step_key(s).to_owned());
                }
                !out
            });
        }
        (steps, leaving)
    }

    /// Notes down what a pull is about to put or move here, for the scan after a stop
    /// ([`Self::finish_stopped_pull`]).
    fn note_arriving<K: AsRef<str>, V: std::borrow::Borrow<Version>>(&self, items: &[(K, V)]) -> Result<()> {
        let items: Vec<(&str, &Version)> = items.iter().map(|(k, v)| (k.as_ref(), v.borrow())).collect();
        let note = serde_json::to_string(&items).map_err(|e| EngineError::Other(e.to_string()))?;
        Ok(self
            .store
            .lock()
            .set_setting(&arriving_key(&self.pair.id), &note)?)
    }

    /// Notes down the renames that following one folder takes, for [`Self::undo_renames`] after a stop.
    fn note_renaming(&self, pairs: &[(&str, &str)]) -> Result<()> {
        let note = serde_json::to_string(pairs).map_err(|e| EngineError::Other(e.to_string()))?;
        Ok(self
            .store
            .lock()
            .set_setting(&renaming_key(&self.pair.id), &note)?)
    }

    /// Takes back the renames made inside a folder that did not get its own new name, the last of
    /// `pairs`. Under the new names in the old folder no device knows them, so the next scan would take
    /// them for files made here, and a folder that was deleted meanwhile would come back.
    fn undo_renames<S: AsRef<str>>(&self, pairs: &[(S, S)]) {
        let there = |rel: &str| self.spelled_so(rel, &mut HashMap::new());
        let Some(((old, new), inside)) = pairs.split_last() else {
            return;
        };
        if there(new.as_ref()) && !there(old.as_ref()) {
            return;
        }
        for (from, to) in inside.iter().rev().map(|(f, t)| (f.as_ref(), t.as_ref())) {
            if there(to) && !there(from) {
                // One that can't be renamed now (it is open) keeps the new name, as a file of its own.
                let _ = self.fs.rename(to, from);
            }
        }
    }

    /// Whether the folders down to `rel` list it under exactly this spelling.
    fn spelled_so(&self, rel: &str, listed: &mut HashMap<String, HashSet<String>>) -> bool {
        above(rel).chain([rel]).all(|part| {
            let dir = parent_of(part).unwrap_or("");
            let names = listed.entry(dir.to_owned()).or_insert_with(|| {
                let inside = self.fs.list(dir).unwrap_or_default();
                inside.into_iter().map(|c| c.name).collect()
            });
            names.contains(name_of(part))
        })
    }

    /// Whether the folder at `dir` holds something here that `theirs` doesn't delete, or that the index
    /// doesn't know (a rule leaves it out).
    fn keeps_something(&self, index: &Index, dir: &str, theirs: &HashMap<&str, &Version>) -> bool {
        let under = format!("{dir}/");
        let mut known = HashSet::from([self.lp(dir)]);
        let inside = index.entries.range(under.clone()..);
        for (k, e) in inside.take_while(|(k, _)| k.starts_with(&under)) {
            if e.version.deleted {
                continue;
            }
            let goes = theirs
                .get(k.as_str())
                .is_some_and(|t| t.deleted && t.vv.descends_from(&e.version.vv));
            if !goes {
                return true;
            }
            known.insert(self.lp(k));
        }
        known.iter().any(|rel| {
            self.fs.list(rel).is_ok_and(|inside| {
                inside.iter().any(|c| {
                    !wasl_fs::is_internal_name(&c.name) && !known.contains(&format!("{rel}/{}", c.name))
                })
            })
        })
    }

    /// The deletion of `v`, made now by this device.
    fn tombstone(&self, index: &Index, v: &Version, vv: VersionVector) -> Version {
        Version {
            is_dir: v.is_dir,
            deleted: true,
            hash: None,
            size: 0,
            mtime: self.clock.now_ms().max(v.mtime),
            vv,
            author: index.me,
        }
    }

    /// Renames the local file or folder `old` to `new` (the same name, spelled as the peer now
    /// spells it) in place, and moves the index entries and chunks of everything in it along:
    /// nothing is binned, fetched or sent again because of the rename. In a folder:
    /// - An item the peer also renamed that way takes the peer's spelling with it.
    /// - An item the peer deleted, unchanged here, is deleted first, so it does not come back. If
    ///   the peer still has its content under another name (it was moved, not deleted), it moves
    ///   along as a new file, and this same pull deletes it once that other copy is here. Nothing is
    ///   written down for later: a pull that is cut off, or cannot delete it, leaves a file like any
    ///   other, so the text is under both names until a person deletes one. Nobody deleted it, and
    ///   what a later pull finds elsewhere cannot say that anybody did.
    /// - An item changed here, or one the peer never saw, moves along with its content. It is a
    ///   new version under the new name, as if this device had made the rename. It does not
    ///   descend from what the peer has there: the peer may have changed the file as well as
    ///   renamed it, so the usual conflict rule decides and neither content is lost.
    ///
    /// Items inside are renamed before the folder that holds them, so a stop in between leaves
    /// spellings that the next pull recognizes. What moves is noted in `noted` and in the store
    /// first, so that the scan after a stop doesn't take it for something made here: the peer may
    /// have deleted the folder by then. [`Follow::Later`]: something is not as indexed, or
    /// the disk refused; deletions made until then are recorded, and renames made inside are found
    /// by the next scan. [`Follow::CannotTell`]: the disk can't say whether the two names are one item, or
    /// something was changed here and the rules pick other items under the new names.
    async fn follow_rename(
        &self,
        index: &mut Index,
        (old, new): (&str, &str),
        peer: &PeerPage<'_>,
        noted: &mut Vec<(String, Version)>,
        changed: &mut Vec<String>,
        report: &mut PullReport,
    ) -> Follow {
        use wasl_core::identity::name_key;
        if self.lp(old) != self.lp(new)
            && !matches!(self.fs.stat(&self.lp(new)), Ok(None))
            && !self
                .fs
                .is_same_file(&self.lp(old), &self.lp(new))
                .unwrap_or(false)
        {
            // Something else is at the new name, or the folder cannot say whether it is this item.
            return Follow::CannotTell;
        }
        let theirs = &peer.versions;
        let spelled = peer.spelled(|k| name_key(&self.lp(k)));
        let under = format!("{old}/");
        // Parents before what they hold.
        let moving: Vec<(String, IndexEntry)> = index
            .entries
            .get_key_value(old)
            .into_iter()
            .chain(
                index
                    .entries
                    .range(under.clone()..)
                    .take_while(|(k, _)| k.starts_with(&under)),
            )
            .filter(|(_, e)| !e.version.deleted)
            // One that a rule leaves out may have gone since: then nothing of it moves.
            .filter(|(k, e)| e.seq > 0 || matches!(self.fs.stat(&self.lp(k)), Ok(Some(_))))
            .map(|(k, e)| (k.clone(), e.clone()))
            .collect();
        // Two spellings of one name here keep their own: only one could take the peer's.
        let mut spellings: HashMap<String, usize> = HashMap::new();
        for (k, _) in &moving {
            *spellings.entry(name_key(&self.lp(k))).or_default() += 1;
        }
        let mut to: HashMap<&str, String> = HashMap::new();
        let mut dropped: HashSet<&str> = HashSet::new();
        // Unchanged here since the version the peer gave the old name up from.
        let unchanged = |k: &str, e: &IndexEntry| {
            theirs.get(k).is_some_and(|t| {
                t.deleted
                    && matches!(
                        e.version.vv.compare(&t.vv),
                        Causality::DominatedBy | Causality::Equal
                    )
            })
        };
        let peer_has = |k: &str, e: &IndexEntry| {
            theirs
                .get(k)
                .is_some_and(|t| !t.deleted && t.is_dir == e.version.is_dir)
        };
        for (k, e) in &moving {
            // One that a rule leaves out goes along as it is now, under its own name.
            if e.seq > 0 && !self.clean(index, k).unwrap_or(false) {
                return Follow::Later;
            }
            let dest = if k == old {
                new.to_owned()
            } else {
                let dir = parent_of(k)
                    .and_then(|p| to.get(p).cloned())
                    .unwrap_or_else(|| format!("{new}{}", &k[old.len()..k.len() - name_of(k).len() - 1]));
                let nk = name_key(&self.lp(k));
                let theirs_here: Vec<&str> = spelled
                    .get(&nk)
                    .filter(|_| spellings[&nk] == 1)
                    .into_iter()
                    .flatten()
                    .copied()
                    .filter(|t| parent_of(t) == Some(&dir))
                    .collect();
                match theirs_here.as_slice() {
                    [one] if e.seq > 0 => (*one).to_owned(),
                    _ => format!("{dir}/{}", name_of(k)),
                }
            };
            // Under the old name the peer still has a version this device has not seen.
            if theirs.get(k.as_str()).is_some_and(|t| {
                !t.deleted
                    && !matches!(
                        e.version.vv.compare(&t.vv),
                        Causality::Dominates | Causality::Equal
                    )
            }) {
                return Follow::Later;
            }
            // A pull cut short may not have read the new name yet, and one of two spellings may
            // be the one the peer has: nothing is deleted then. A file the peer did delete can
            // come back that way.
            if unchanged(k, e)
                && !peer_has(&dest, e)
                && !peer.truncated
                && spellings[&name_key(&self.lp(k))] == 1
            {
                dropped.insert(k);
            }
            to.insert(k, dest);
        }
        // What nobody changed here follows as it is. The rest does only if this device's rules pick the
        // same items under both names: if not, it is more than a rename, and a person decides.
        let as_it_is = !peer.in_parts
            && moving.iter().all(|(k, e)| {
                let now = format!("{new}{}", &k[old.len()..]);
                unchanged(k, e)
                    && peer_has(&now, e)
                    && index
                        .get(&now)
                        .is_none_or(|v| v.vv.compare(&theirs[now.as_str()].vv) == Causality::DominatedBy)
            });
        let is_dir = moving.first().is_some_and(|(_, e)| e.version.is_dir);
        if is_dir && !as_it_is && !self.rules_pick_the_same(old, &to) {
            return Follow::CannotTell;
        }
        // Deletions first, deepest first. A folder that still holds something moves along.
        let mut holds: HashSet<&str> = HashSet::new();
        let mut later: HashSet<&str> = HashSet::new();
        let mut holds_later: HashSet<&str> = HashSet::new();
        for (k, e) in moving.iter().rev() {
            let k = k.as_str();
            if dropped.contains(k) && !(e.version.is_dir && holds.contains(k)) {
                let moved_on = e.version.hash.as_deref().is_some_and(|h| peer.has_content(h));
                if moved_on || holds_later.contains(k) {
                    later.insert(k);
                    holds_later.extend(parent_of(k));
                    continue;
                }
                if peer.yes.is_some_and(|yes| !self.yes_stands(yes, k)) {
                    return Follow::Later;
                }
                match self.remove_unchanged(index, k, theirs[k], report).await {
                    Ok(true) => {
                        changed.push(k.to_owned());
                        continue;
                    }
                    // A folder that still holds something the index doesn't know moves along.
                    Ok(false) if e.version.is_dir => {}
                    _ => return Follow::Later,
                }
            }
            dropped.remove(k);
            holds.extend(parent_of(k));
        }
        let gone_already = |k: &str| dropped.contains(k) && !later.contains(k);
        let version_of = |from: &str, e: &IndexEntry, index: &Index| {
            let dest = &to[from];
            let base = index.get(dest).map(|v| v.vv.clone()).unwrap_or_default();
            let there = theirs.get(dest.as_str());
            let same = unchanged(from, e);
            match there {
                Some(t) if same && t.same_content(&e.version) => (*t).clone(),
                // Only what the peer changed besides: its version is taken over this one.
                Some(t) if same && !t.deleted => Version {
                    vv: base,
                    ..e.version.clone()
                },
                // The peer's version may be in a page not read yet.
                _ if same && peer.truncated => Version {
                    vv: base,
                    ..e.version.clone()
                },
                _ => Version {
                    vv: index.ticked(&base),
                    author: index.me,
                    ..e.version.clone()
                },
            }
        };
        let ours_too = |(k, e): &&(String, IndexEntry)| e.seq > 0 && unchanged(k, e) && !gone_already(k);
        noted.extend(
            moving
                .iter()
                .filter(ours_too)
                .map(|(k, e)| (to[k.as_str()].clone(), version_of(k, e, index))),
        );
        if self.note_arriving(noted).is_err() {
            return Follow::Later;
        }
        // What gets another name of its own, in its folder as it is named until then; `old` comes last.
        let renames: Vec<(&str, String, String)> = moving
            .iter()
            .rev()
            .filter(|(k, _)| !gone_already(k))
            .map(|(k, _)| {
                let name = name_of(&to[k.as_str()]);
                let there = parent_of(k).map_or_else(|| name.to_owned(), |p| format!("{p}/{name}"));
                (k.as_str(), self.lp(k), self.lp(&there))
            })
            .filter(|(k, from, there)| from != there || *k == old)
            .collect();
        let pairs: Vec<(&str, &str)> = renames.iter().map(|(_, f, t)| (f.as_str(), t.as_str())).collect();
        if pairs.len() > 1 && self.note_renaming(&pairs).is_err() {
            return Follow::Later;
        }
        let mut last = None;
        for (k, from, there) in &renames {
            let apply = self.apply_for(index, &[k]);
            if from != there && !matches!(apply.rename(from, there).await, Ok(true)) {
                if !self.killed() {
                    self.undo_renames(&pairs);
                }
                return Follow::Later;
            }
            last = Some(apply);
        }
        if last.is_some_and(|apply| apply.before_record().is_err()) {
            return Follow::Later;
        }
        for (from, e) in &moving {
            if gone_already(from) {
                continue;
            }
            let dest = &to[from.as_str()];
            let (gone, same) = (theirs.get(from.as_str()), unchanged(from, e));
            let version = version_of(from, e, index);
            let mut seen = e.version.vv.clone();
            if let Some(t) = gone {
                seen.merge(&t.vv);
            }
            let tomb = match gone {
                Some(t) if same => (*t).clone(),
                _ => self.tombstone(index, &e.version, seen.ticked(index.me)),
            };
            record_as(index, dest, version, e);
            if e.seq == 0 {
                // A rule leaves it out here: told to no one, under either name. The old one goes
                // without a trace; the new one starts over once the rule goes.
                index.set_aside(dest);
                index.entries.remove(from);
            } else {
                record(index, from, tomb, 0, 0);
                report.renamed += 1;
                if !e.version.is_dir {
                    report.files.moved(from, dest, e.version.size);
                }
            }
            self.copy_chunks(from, dest);
            changed.extend([from.clone(), dest.clone()]);
        }
        let left = moving
            .iter()
            .filter(|(k, _)| later.contains(k.as_str()))
            .map(|(k, e)| (to[k.as_str()].clone(), e.version.hash.clone()))
            .collect();
        let moved = moving
            .iter()
            .map(|(k, _)| (k.clone(), to[k.as_str()].clone()))
            .collect();
        Follow::Done(moved, left)
    }

    /// Whether a scan would pick the same items of the folder `old` when each has its new name. `to`: the
    /// new key of what the index knows. What it doesn't know goes along with its folder, and has its path
    /// on this disk as its key, as in a scan.
    fn rules_pick_the_same(&self, old: &str, to: &HashMap<&str, String>) -> bool {
        let keys: HashMap<String, &str> = to.keys().map(|k| (self.lp(k), *k)).collect();
        let new_key = |key: &str| {
            to.get(key).cloned().unwrap_or_else(|| {
                let known = above(key).filter_map(|p| Some((p, *keys.get(p)?))).last();
                known.map_or_else(
                    || key.to_owned(),
                    |(p, k)| format!("{}{}", self.lp(&to[k]), &key[p.len()..]),
                )
            })
        };
        let Ok(rules) = self.rules() else {
            return false;
        };
        let after = rules.renamed(new_key);
        let mut todo = vec![self.lp(old)];
        while let Some(dir) = todo.pop() {
            // What can't be looked into may hold anything.
            let Ok(inside) = self.fs.list(&dir) else {
                return false;
            };
            for c in inside.iter().filter(|c| !wasl_fs::is_internal_name(&c.name)) {
                let rel = format!("{dir}/{}", c.name);
                let key = keys.get(&rel).map_or(rel.as_str(), |k| *k);
                let out = rules.is_ignored(key, c.is_dir);
                if out != after.is_ignored(&new_key(key), c.is_dir) {
                    return false;
                }
                if c.is_dir && !out {
                    todo.push(rel);
                }
            }
        }
        true
    }

    /// Whether `key` may still go, as far as the yes this pull goes by is what lets it.
    fn yes_stands(&self, yes: &Yes<'_>, key: &str) -> bool {
        let stands = || self.store.lock().still_agreed(&self.pair.id, yes.peer, key);
        !yes.files.contains(key) || stands().unwrap_or(false)
    }

    /// The files of the yes that are still here and that a newer answer took out of it while this pull went by
    /// it. None when a stop took the yes back whole: that puts the question back itself.
    fn taken_back(&self, yes: &Yes<'_>, index: &Index) -> Result<HashSet<String>> {
        if yes.files.is_empty() {
            return Ok(HashSet::new());
        }
        let s = self.store.lock();
        let reading = s.device_holds(&self.pair.id)?.from.remove(yes.peer);
        let left = match reading.and_then(|r| r.answer) {
            Some(Answer::Approve) => s.answered_about(&self.pair.id, &StopAt::Device(yes.peer.to_owned()))?,
            Some(Answer::Restore) => HashSet::new(),
            None => return Ok(HashSet::new()),
        };
        let here = |k: &&String| index.get(k).is_some_and(|l| !l.deleted && !l.is_dir);
        let taken = yes.files.iter().filter(|k| !left.contains(*k)).filter(here);
        Ok(taken.cloned().collect())
    }

    /// Deletes the item at `key`, which the peer deleted (`gone`) and which is unchanged here.
    /// `false`: left alone, and nothing is recorded.
    async fn remove_unchanged(
        &self,
        index: &mut Index,
        key: &str,
        gone: &Version,
        report: &mut PullReport,
    ) -> Result<bool> {
        let (rel, apply) = (self.lp(key), self.apply_for(index, &[key]));
        let is_dir = index.get(key).is_some_and(|v| v.is_dir);
        let removed = match is_dir {
            true => apply.remove_empty_dir(&rel).await?,
            false => apply.delete(key, &rel, "DELETED").await?,
        };
        if removed {
            apply.before_record()?;
            if let Some(was) = index.get(key).filter(|_| !is_dir) {
                report.pulled.went(key, was);
            }
            record(index, key, gone.clone(), 0, 0);
            report.taken += 1;
            report.deleted += 1;
        }
        Ok(removed)
    }

    /// The chunk list of the file at `from` is the one of `to` too. The one of `from` goes when the
    /// index that says the file left is saved: a pull cut off before that leaves the old index, and a
    /// file that gets its old name back must still have its list.
    fn copy_chunks(&self, from: &str, to: &str) {
        let list = {
            let s = self.store.lock();
            s.chunked_blake3(&self.pair.id, from)
                .ok()
                .flatten()
                .and_then(|b| s.chunk_list(&self.pair.id, from, &b).ok().flatten())
        };
        if let Some(list) = list.and_then(|bytes| ChunkList::from_bytes(&bytes).ok()) {
            let _ = remember_chunks(&self.store, &self.pair.id, to, &list);
        }
    }

    /// Whether the local item at `key` is as the index last recorded it (or absent where the
    /// index says it is absent).
    fn clean(&self, index: &Index, key: &str) -> io::Result<bool> {
        let disk = self.fs.stat(&self.lp(key))?;
        Ok(match (index.entries.get(key), disk) {
            (None, None) => true,
            (Some(e), None) => e.version.deleted,
            (Some(e), Some(d)) if !e.version.deleted => {
                d.is_dir == e.version.is_dir
                    && (d.is_dir || (d.size == e.local_size && d.mtime_ms == e.local_mtime))
            }
            _ => false,
        })
    }

    /// Whether the folder `v` arrives where only a stopped pull left one ([`unused_key`]): that one is
    /// nobody's, so it is not in the way. Left to wait, `v` would not be recorded while what is in
    /// it is, and the next scan would take the folder for one made here.
    fn unused_here(&self, key: &str, v: &Version) -> io::Result<bool> {
        if v.deleted || !v.is_dir {
            return Ok(false);
        }
        let now = self.clock.now_ms();
        let noted = load_unused(&self.store.lock(), &self.pair.id, now).is_ok_and(|u| u.contains(key));
        Ok(noted && self.fs.stat(&self.lp(key))?.is_some_and(|d| d.is_dir))
    }

    async fn take(
        &self,
        link: &dyn PeerLink,
        index: &mut Index,
        key: &str,
        v: &Version,
        waiting: &Waiting,
        report: &mut PullReport,
    ) -> Result<(), Deferred> {
        let gone_too =
            v.deleted && self.gone().contains(key) && matches!(self.fs.stat(&self.lp(key)), Ok(None));
        if gone_too || v.deleted && index.get(key).is_none_or(|l| l.deleted) {
            // Nothing here under that key to delete: only its history is recorded. The disk is
            // not looked at, so on a folder that folds names the deletion of a spelling never
            // reaches another spelling's file; a file made here meanwhile is a newer version at
            // the next scan.
            record(index, key, v.clone(), 0, 0);
            return Ok(());
        }
        if !self.clean(index, key).map_err(later)? && !self.unused_here(key, v).map_err(later)? {
            return Err(Deferred::Later);
        }
        // Everything below changes the disk only through the apply layer, which looks at the item
        // again first and leaves it alone if it is no longer what the index says.
        let rel = self.lp(key);
        let apply = self.apply_for(index, &[key]);
        let exists = self.fs.stat(&rel).map_err(later)?;
        if !v.deleted {
            // A name the disk can never hold costs no fetch.
            apply.check_name(&rel).map_err(later)?;
        }
        if v.deleted {
            let was_file = exists.as_ref().is_some_and(|d| !d.is_dir);
            match exists {
                Some(d) if d.is_dir => {
                    // Only an empty folder goes; anything left in it keeps it.
                    if !apply.remove_empty_dir(&rel).await.map_err(later)? {
                        return self.keep_folder(index, key, v, waiting, report);
                    }
                }
                Some(_) => {
                    let removed = apply.delete(key, &rel, "DELETED").await.map_err(later)?;
                    if !removed {
                        report.changed_since_planned.push(key.to_owned());
                        return Err(Deferred::Later);
                    }
                }
                // It was there a moment ago. The whole folder may be gone, its drive unplugged: then nothing
                // was deleted, and the next scan says what is here.
                None => return Err(Deferred::Later),
            }
            apply.before_record().map_err(later)?;
            if let Some(was) = index.get(key).filter(|_| was_file) {
                report.pulled.went(key, was);
            }
            record(index, key, v.clone(), 0, 0);
            report.taken += 1;
            report.deleted += 1;
            return Ok(());
        }
        if v.is_dir {
            // The peer deleted the file and made a folder of that name.
            if exists.as_ref().is_some_and(|d| !d.is_dir)
                && !apply.delete(key, &rel, "DELETED").await.map_err(later)?
            {
                report.changed_since_planned.push(key.to_owned());
                return Err(Deferred::Later);
            }
            apply.mkdir(&rel).await.map_err(later)?;
            apply.before_record().map_err(later)?;
            bring_back_folders(index, key);
            record(index, key, v.clone(), 0, 0);
            report.taken += 1;
            report.folders += usize::from(!exists.as_ref().is_some_and(|d| d.is_dir));
            if exists.is_some_and(|d| !d.is_dir) {
                report.files.removed(key);
            }
            return Ok(());
        }
        let blake3 = v.hash.as_deref().and_then(parse_hash).ok_or(Deferred::Never)?;
        let here = self
            .store
            .lock()
            .chunked_blake3(&self.pair.id, key)
            .ok()
            .flatten();
        if let Some(d) = &exists
            && !d.is_dir
            && here == Some(blake3)
        {
            // Already this content (made here too): only the version is new.
            record(index, key, v.clone(), d.size, d.mtime_ms);
            report.taken += 1;
            return Ok(());
        }
        if exists.as_ref().is_some_and(|d| d.is_dir) && waiting.inside(key) {
            return Err(Deferred::Waits);
        }
        self.run(|r| r.fetches(key, &rel));
        let list = self.unless_stopped(self.chunk_list(link, key, blake3)).await;
        let list = list.flatten().ok_or(Deferred::Later)?;
        if list.size != v.size {
            return Err(Deferred::Never);
        }
        // The new file is put together next to its place, so its folder comes first. It may have
        // been deleted here: an edit brings the folders it is in back, once it has arrived.
        if let Some(parent) = parent_of(&rel) {
            apply.mkdir(parent).await.map_err(later)?;
        }
        let Some(staged) = self.build(link, key, &list, report).await else {
            return Err(Deferred::Later);
        };
        if exists.as_ref().is_some_and(|d| d.is_dir) && !apply.remove_empty_dir(&rel).await.map_err(later)? {
            return self
                .keep_folder_and_file(index, key, v, &list, staged, waiting, report)
                .await;
        }
        let since = SystemClock.now_ms();
        // The old copy, if any, goes to the bin from beside the swap, under the one bin policy.
        let Some(installed) = apply
            .install(staged, key, &rel, Some(v.mtime), OVERWRITTEN)
            .await
            .map_err(later)?
        else {
            report.changed_since_planned.push(key.to_owned());
            return Err(Deferred::Later);
        };
        apply.before_record().map_err(later)?;
        remember_chunks(&self.store, &self.pair.id, key, &list).map_err(later)?;
        bring_back_folders(index, key);
        record_file(index, key, v.clone(), &installed, since);
        report.taken += 1;
        report.received += 1;
        report.pulled.came(key, v, exists.is_some_and(|d| !d.is_dir));
        Ok(())
    }

    /// The name `key` has on a disk that folds names: two spellings of one name have the same.
    fn name(&self, key: &str) -> String {
        wasl_core::identity::name_key(&self.lp(key))
    }

    /// The `folders` a pull made go again: what they were for did not arrive, and an empty folder
    /// would look new to the next scan. Returns those that hold nothing and can't be removed now (a
    /// program has one open).
    fn remove_unused_folders(&self, folders: BTreeSet<String>) -> BTreeSet<String> {
        let (mut left, mut left_rels) = (BTreeSet::new(), HashSet::new());
        // Backwards, so what is in a folder comes before the folder.
        for key in folders.into_iter().rev() {
            let rel = self.lp(&key);
            let pair = (self.pair.id.as_str(), self.pair.name.as_str());
            if remove_folder(&self.store, self.fs.as_ref(), self.clock.as_ref(), pair, &rel).unwrap_or(false)
                || !self.fs.stat(&rel).is_ok_and(|d| d.is_some_and(|d| d.is_dir))
            {
                continue;
            }
            let ours = |c: &wasl_fs::FsEntry| left_rels.contains(&format!("{rel}/{}", c.name));
            if self.fs.list(&rel).map_or(true, |inside| inside.iter().all(ours)) {
                left_rels.insert(rel);
                left.insert(key);
            }
        }
        left
    }

    /// The peer deleted the folder `key` (`v`), or put a file in its place, and it still holds
    /// something here that is newer than that or was never the peer's: the folder stays, as a
    /// version made after both, so it comes back everywhere. While something in it waits, so does
    /// the folder.
    fn keep_folder(
        &self,
        index: &mut Index,
        key: &str,
        v: &Version,
        waiting: &Waiting,
        report: &mut PullReport,
    ) -> Result<(), Deferred> {
        // The same folder under another spelling waits too: it was renamed, not deleted.
        if waiting.inside(key) || waiting.other_spelling(key, &self.name(key)) {
            return Err(Deferred::Waits);
        }
        // The folder was changed since the scan: the next one says what it is now.
        let stat = self.fs.stat(&self.lp(key)).map_err(later)?;
        if !stat.is_some_and(|d| d.is_dir) {
            return Err(Deferred::Later);
        }
        report.adopted += 1;
        let ours = index.get(key).map(|l| l.vv.clone()).unwrap_or_default();
        let folder = live_folder(index, &ours.merged(&v.vv), v.mtime);
        record(index, key, folder, 0, 0);
        Ok(())
    }

    /// The peer has a file (`v`, staged) where a folder stays here: the folder keeps the name, and
    /// the file is kept beside it as a conflict copy.
    #[allow(clippy::too_many_arguments)]
    async fn keep_folder_and_file(
        &self,
        index: &mut Index,
        key: &str,
        v: &Version,
        list: &ChunkList,
        staged: PathBuf,
        waiting: &Waiting,
        report: &mut PullReport,
    ) -> Result<(), Deferred> {
        let kept = async {
            let copy = conflict_key(key, v);
            // Another device may have made the same copy already.
            if index.get(&copy).is_none_or(|c| c.deleted || c.hash != v.hash) {
                let copy = self.free_copy_name(index, &copy)?;
                let since = SystemClock.now_ms();
                let installed = self
                    .apply_for(index, &[&copy])
                    .install(staged.clone(), &copy, &self.lp(&copy), Some(v.mtime), OVERWRITTEN)
                    .await
                    .map_err(|_| Deferred::Later)?
                    .ok_or(Deferred::Later)?;
                remember_chunks(&self.store, &self.pair.id, &copy, list).map_err(later)?;
                let before = index.get(&copy).map(|old| old.vv.clone()).unwrap_or_default();
                let version = Version {
                    vv: index.ticked(&before),
                    author: index.me,
                    ..v.clone()
                };
                record_file(index, &copy, version, &installed, since);
                report.kept_both.push(key.to_owned());
            }
            self.keep_folder(index, key, v, waiting, report)
        }
        .await;
        let _ = std::fs::remove_file(&staged);
        kept
    }

    /// The chunk list for `blake3`: from a local file with that content, else from the peer.
    async fn chunk_list(&self, link: &dyn PeerLink, key: &str, blake3: Hash) -> Option<ChunkList> {
        let local = self
            .store
            .lock()
            .chunk_list_by_content(&self.pair.id, &blake3)
            .ok()
            .flatten();
        if let Some((_, bytes)) = local
            && let Ok(list) = ChunkList::from_bytes(&bytes)
            && list.blake3 == blake3
        {
            return Some(list);
        }
        let list = link.chunk_list(self.share, key, blake3).await.ok()?;
        (list.blake3 == blake3 && list.check().is_ok()).then_some(list)
    }

    /// Builds the file `list` describes in a staging file: chunks found here are copied, the
    /// rest fetched from the peer. Returns the staged path.
    async fn build(
        &self,
        link: &dyn PeerLink,
        key: &str,
        list: &ChunkList,
        report: &mut PullReport,
    ) -> Option<PathBuf> {
        let source = StoreChunks {
            store: self.store.clone(),
            pair_id: self.pair.id.clone(),
            fs: self.fs.clone(),
            there: Mutex::default(),
        };
        let plan = plan_fetch(list, &source);
        let staged = self.fs.staging_path(&self.lp(key)).ok()?;
        let spool = spool_dir(&staged, &new_id(self.clock.as_ref()));
        // Exclusive: never reuse (or later delete) a folder this pull did not make.
        std::fs::create_dir(&spool).ok()?;
        let pieces = Pieces(spool.clone());
        // Fetch what is not here, checked as it arrives; then assemble without the network. A
        // local chunk that turns out stale is fetched and the assembly runs again.
        let mut wanted: Vec<Hash> = plan.to_fetch().iter().map(|c| c.hash).collect();
        let mut times: HashMap<Hash, u64> = HashMap::new();
        for h in &wanted {
            *times.entry(*h).or_default() += 1;
        }
        let lens: HashMap<Hash, usize> = list.chunks.iter().map(|c| (c.hash, c.len as usize)).collect();
        let mut result = None;
        let mut have = plan.bytes_local();
        self.run(|r| r.have(key, have));
        // Whether the staging file is this pull's own, to take away again when the file can't be made.
        let mut made = false;
        // Several chunks in flight hide the round trip of each request (most of the time on an
        // internet path); fewer for large chunks, so memory stays bounded.
        let in_flight = if list.size <= wasl_chunk::TIER_LIMIT {
            FETCH_AHEAD_SMALL
        } else {
            FETCH_AHEAD_LARGE
        };
        'tries: for _ in 0..2 {
            let todo: Vec<Hash> = wanted
                .drain(..)
                .collect::<HashSet<_>>()
                .into_iter()
                .filter(|h| !spool.join(wasl_chunk::to_hex(h)).exists())
                .collect();
            // Waited for before asking: the other device answers each request within its time.
            let limit = self.store.lock().download_limiter();
            let mut fetches = futures_util::stream::iter(todo)
                .map(|h| {
                    let (limit, len) = (limit.clone(), lens.get(&h).copied().unwrap_or(0));
                    async move {
                        limit.acquire(len).await;
                        (h, link.chunk(self.share, h).await)
                    }
                })
                .buffer_unordered(in_flight);
            loop {
                let Some(next) = self.unless_stopped(fetches.next()).await else {
                    break 'tries;
                };
                let Some((h, got)) = next else { break };
                let Ok(bytes) = got else {
                    break 'tries;
                };
                if *blake3::hash(&bytes).as_bytes() != h {
                    break 'tries;
                }
                report.bytes_fetched += bytes.len() as u64;
                if std::fs::write(spool.join(wasl_chunk::to_hex(&h)), &bytes).is_err() {
                    break 'tries;
                }
                have += bytes.len() as u64 * times.get(&h).copied().unwrap_or(1);
                self.run(|r| r.have(key, have));
            }
            let (fs, plan2, staged2, spool2) = (self.fs.clone(), plan.clone(), staged.clone(), spool.clone());
            made = true;
            let outcome = tokio::task::spawn_blocking(move || {
                let mut out = io::BufWriter::new(File::create(&staged2)?);
                let stats = wasl_chunk::assemble(
                    &plan2,
                    chunks_of(fs.as_ref()),
                    |h| std::fs::read(spool2.join(wasl_chunk::to_hex(h))),
                    &mut out,
                );
                out.flush()?;
                Ok::<_, io::Error>(stats)
            })
            .await;
            let Ok(Ok(outcome)) = outcome else {
                break;
            };
            match outcome {
                Ok(stats) => {
                    report.bytes_local += plan.bytes_local().saturating_sub(stats.bytes_fetched);
                    result = Some(staged.clone());
                    break;
                }
                Err(wasl_chunk::AssembleError::Fetch { hash, .. }) => {
                    if let Some(h) = parse_hash(&hash) {
                        wanted.push(h);
                    }
                }
                Err(_) => break,
            }
        }
        drop(pieces);
        if made && result.is_none() {
            let _ = std::fs::remove_file(&staged);
        }
        result
    }

    /// Whether a program on this device has the file or folder `rel` open in a way that lets nobody
    /// replace, move or delete it. Only Windows has that.
    #[cfg(windows)]
    pub fn held_open(&self, rel: &str) -> bool {
        use std::os::windows::fs::OpenOptionsExt;
        const DELETE: u32 = 0x0001_0000;
        const SHARE_ALL: u32 = 7;
        const BACKUP_SEMANTICS: u32 = 0x0200_0000; // Opens folders too.
        const SHARING_VIOLATION: i32 = 32;
        std::fs::OpenOptions::new()
            .access_mode(DELETE)
            .share_mode(SHARE_ALL)
            .custom_flags(BACKUP_SEMANTICS)
            .open(Path::new(&self.pair.local_root).join(rel))
            .is_err_and(|e| e.raw_os_error() == Some(SHARING_VIOLATION))
    }

    #[cfg(not(windows))]
    pub fn held_open(&self, _rel: &str) -> bool {
        false
    }

    /// What a program has open ([`Self::held_open`]) of the file or folder `key` and everything in it on
    /// the disk, also what a rule leaves out or no scan has seen: any of it keeps a folder from being
    /// renamed.
    fn open_inside(&self, key: &str) -> Vec<String> {
        let mut found = Vec::new();
        if !cfg!(windows) {
            return found;
        }
        let mut todo = vec![self.lp(key)];
        while let Some(rel) = todo.pop() {
            if self.held_open(&rel) {
                found.push(rel.clone());
            }
            let inside = self.fs.list(&rel).unwrap_or_default();
            let inside = inside.iter().filter(|c| !wasl_fs::is_internal_name(&c.name));
            todo.extend(inside.map(|c| format!("{rel}/{}", c.name)));
        }
        found.sort();
        found
    }

    /// Before taking the winner of a conflict: keeps the local (losing) content as a conflict
    /// copy, or bins it. Whether there was such content.
    async fn resolve(
        &self,
        index: &mut Index,
        key: &str,
        (winner, theirs): (&Version, &VersionVector),
        copy_key: Option<&str>,
        changed: &mut Vec<String>,
        report: &mut PullReport,
    ) -> Result<bool, Deferred> {
        if self.unused_here(key, winner).map_err(later)? {
            return Ok(false); // Nothing of anyone's to keep.
        }
        if !self.clean(index, key).map_err(later)? {
            return Err(Deferred::Later);
        }
        let Some(local) = index.entries.get(key).cloned() else {
            return Ok(false);
        };
        let disk = self.fs.stat(&self.lp(key)).map_err(later)?;
        let apply = self.apply_for(index, &[key]);
        match (copy_key, disk) {
            (Some(copy), Some(d)) if !d.is_dir => {
                let copy = self.free_copy_name(index, copy)?;
                let copy = copy.as_str();
                // Before the rename: after a stop in between, the copy would be a file like any other. A
                // folder that takes the name leaves nothing to choose between.
                let asked = match winner.is_dir {
                    true => None,
                    false => Some(self.ask_which(key, &self.lp(copy), theirs).map_err(later)?),
                };
                // The copy's name is made here, not the peer's: if the disk refuses it, the peer's
                // item is not at fault, so it waits like any other failed step.
                let renamed = apply.rename(&self.lp(key), &self.lp(copy)).await;
                if !matches!(renamed, Ok(true)) {
                    if let Some(id) = asked.filter(|_| !self.killed()) {
                        let forgotten = self.store.lock().forget_conflict(&id);
                        forgotten.map_err(|_| Deferred::Later)?;
                    }
                    return Err(Deferred::Later);
                }
                report.kept_both.push(key.to_owned());
                // The copy is a new file here, with the losing content. Its vector descends from
                // whatever the index held at that name (an earlier copy's tombstone), so no old
                // deletion of that name can bin it (#141).
                let mut v = local.version.clone();
                let before = index.get(copy).map(|old| old.vv.clone()).unwrap_or_default();
                v.vv = index.ticked(&before);
                v.author = index.me;
                record_as(index, copy, v, &local);
                self.copy_chunks(key, copy);
                // The key is empty now; the index must say so before the winner is taken.
                let mut gone = local.version;
                gone.deleted = true;
                record(index, key, gone, 0, 0);
                report.files.removed(key);
                changed.push(copy.to_owned());
            }
            (_, Some(d)) if !d.is_dir => {
                if !apply
                    .delete(key, &self.lp(key), "CONFLICT")
                    .await
                    .map_err(later)?
                {
                    return Err(Deferred::Later);
                }
                let mut gone = local.version;
                gone.deleted = true;
                record(index, key, gone, 0, 0);
                report.files.removed(key);
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// Writes down that `key` was changed on two devices: the version that was here goes to `copy`, and
    /// the other one (`awaited`) gets the name. Returns the conflict's id.
    fn ask_which(&self, key: &str, copy: &str, awaited: &VersionVector) -> Result<String> {
        let c = ConflictRecord {
            id: new_id(self.clock.as_ref()),
            pair_id: self.pair.id.clone(),
            key: key.to_owned(),
            detected_at: self.clock.now_ms(),
            policy: self.pair.conflict_policy,
            local_copy_rel: Some(copy.to_owned()),
            remote_file_id: None,
            message: format!(
                "Changed on two devices. The version that was here is kept as \"{}\"; the other one has the original name.",
                name_of(copy)
            ),
            resolved: false,
            resolved_at: None,
            between_devices: true,
            other_device: self.other_device.clone(),
        };
        let awaited = serde_json::to_string(awaited).map_err(|e| EngineError::Other(e.to_string()))?;
        self.store.lock().add_device_conflict(&c, &awaited)?;
        Ok(c.id)
    }

    /// `copy`, or `copy` numbered (`f (conflict 1a2b 9f3c07d2 2).txt`) when something already holds
    /// that name here, so a conflict never waits for an earlier copy to go (#141).
    fn free_copy_name(&self, index: &Index, copy: &str) -> Result<String, Deferred> {
        let taken = |name: &str| -> Result<bool, Deferred> {
            Ok(index.get(name).is_some_and(|v| !v.deleted)
                || self.fs.stat(&self.lp(name)).map_err(later)?.is_some())
        };
        if !taken(copy)? {
            return Ok(copy.to_owned());
        }
        for n in 2..100 {
            let name = numbered_conflict_key(copy, n);
            if !taken(&name)? {
                return Ok(name);
            }
        }
        Err(Deferred::Later)
    }
}

/// The person's yes to a device's deletions, as a pull began with it.
struct Yes<'a> {
    peer: &'a str,
    files: HashSet<String>,
}

/// What a pull read from the peer, looked up in each way the name rule needs.
struct PeerPage<'a> {
    versions: HashMap<&'a str, &'a Version>,
    remote: &'a [(String, Version)],
    /// The live keys by name key, worked out for the first rename there is to follow.
    spelled: OnceLock<HashMap<String, Vec<&'a str>>>,
    /// The hashes of the live files, worked out for the first file that left a renamed folder.
    contents: OnceLock<HashSet<&'a str>>,
    /// More was left to read: a key that is not here may still exist on the peer.
    truncated: bool,
    /// More than one pull usually reads: read on for the other half of a rename.
    in_parts: bool,
    /// The names of files that wait for the person, and of the folders above them.
    held: HashSet<String>,
    yes: Option<&'a Yes<'a>>,
}

impl<'a> PeerPage<'a> {
    fn new(remote: &'a [(String, Version)], truncated: bool, in_parts: bool) -> Self {
        PeerPage {
            versions: remote.iter().map(|(k, v)| (k.as_str(), v)).collect(),
            remote,
            spelled: OnceLock::new(),
            contents: OnceLock::new(),
            truncated,
            in_parts,
            held: HashSet::new(),
            yes: None,
        }
    }

    fn live(&self) -> impl Iterator<Item = &'a (String, Version)> + use<'a> {
        self.remote.iter().filter(|(_, v)| !v.deleted)
    }

    fn spelled(&self, name_key: impl Fn(&str) -> String) -> &HashMap<String, Vec<&'a str>> {
        self.spelled.get_or_init(|| {
            let mut spelled: HashMap<String, Vec<&str>> = HashMap::new();
            for (k, _) in self.live() {
                spelled.entry(name_key(k)).or_default().push(k);
            }
            spelled
        })
    }

    fn has_content(&self, hash: &str) -> bool {
        let hashes = || self.live().filter_map(|(_, v)| v.hash.as_deref()).collect();
        self.contents.get_or_init(hashes).contains(hash)
    }
}

/// How following a peer's rename by case or accents ended ([`DeviceSync::follow_rename`]).
enum Follow {
    /// Renamed: each old key with its new one, and what is to go from its new one.
    Done(Vec<(String, String)>, Leaving),
    /// Not now: nothing under the name may be touched in this pull.
    Later,
    /// This folder cannot rename the item in place, or it is more than a rename: a person decides.
    CannotTell,
}

/// A step not applied: `Later` is read again at the next pull (a local file changed since the
/// scan, the peer was unreachable); `Waits` too, unless what it waits for is dealt with later in the
/// same pull; `Never` was the peer's mistake and is skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Deferred {
    Later,
    Waits,
    Never,
    /// The disk refuses the item's name even after mapping: skipped and reported, not retried.
    Refused,
}

/// An error that says whether it is the disk refusing a name.
trait NameRefusal {
    fn is_refusal(&self) -> bool;
}

impl NameRefusal for EngineError {
    fn is_refusal(&self) -> bool {
        matches!(self, EngineError::NameRefused(_))
    }
}

impl NameRefusal for io::Error {
    fn is_refusal(&self) -> bool {
        wasl_fs::is_unsafe_path(self)
    }
}

/// A step that failed: a refused name is final, anything else is read again at the next pull.
fn later<E: NameRefusal>(e: E) -> Deferred {
    if e.is_refusal() {
        Deferred::Refused
    } else {
        Deferred::Later
    }
}

/// The names in `clashes` for a person: each is one name spelled in more than one way.
pub fn same_names_note<S: AsRef<str>>(clashes: impl IntoIterator<Item = S>) -> String {
    let names: Vec<String> = clashes.into_iter().map(|c| c.as_ref().to_owned()).collect();
    wasl_proto::words::names_clash_message(&names)
}

fn local_entry(rel: &str, v: &Version, mtime: i64) -> LocalEntry {
    LocalEntry {
        rel: rel.to_owned(),
        is_dir: v.is_dir,
        size: v.size,
        mtime,
    }
}

/// A peer's version in the shape of a plan, which has no Drive ID here.
fn peer_entry(key: &str, v: &Version) -> RemoteEntry {
    RemoteEntry {
        key: key.to_owned(),
        id: String::new(),
        name: key.rsplit('/').next().unwrap_or(key).to_owned(),
        is_dir: v.is_dir,
        size: (!v.is_dir).then_some(v.size),
        md5: None,
        mtime: v.mtime,
        version: None,
        google_mime: None,
        parent_id: None,
    }
}

/// Takes out of `gone` (deleted here, still there) the folders that will stay there: one that
/// holds something the deletion doesn't reach, such as a file edited there.
fn keeps_no_folder_there(gone: &mut Vec<(String, bool)>, there: &BTreeSet<String>) {
    let mut going: HashSet<String> = gone.iter().map(|(k, _)| k.clone()).collect();
    // Deepest first, so a folder that stays keeps the ones above it.
    for (key, _) in gone.iter().rev().filter(|(_, is_dir)| *is_dir) {
        let under = format!("{key}/");
        let stays = there
            .range(under.clone()..)
            .take_while(|k| k.starts_with(&under))
            .any(|k| !going.contains(k));
        if stays {
            going.remove(key);
        }
    }
    gone.retain(|(k, _)| going.contains(k));
}

/// A file being read for a preview that can be stopped.
struct Stoppable<'a, R>(R, Option<&'a CancelToken>);

impl<R: Read> Read for Stoppable<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.1.is_some_and(CancelToken::is_cancelled) {
            return Err(io::Error::other("stopped"));
        }
        self.0.read(buf)
    }
}

/// What another device takes from here on its next pull.
fn sent(key: &str, local: LocalEntry, reason: &str, why: PlanReason) -> Action {
    let (parent_key, name) = (
        parent_of(key).unwrap_or("").to_owned(),
        key.rsplit('/').next().unwrap_or(key).to_owned(),
    );
    if local.is_dir {
        return Action::MkdirRemote {
            key: key.to_owned(),
            parent_key,
            name,
        };
    }
    Action::Upload {
        key: key.to_owned(),
        local,
        existing_remote_id: None,
        parent_key,
        name,
        reason: reason.to_owned(),
        why: Some(why),
    }
}

/// An id no index of this device counted its changes under before, and the number an index that is
/// new altogether starts after: no other start is the same, so it and the device name the id alone.
fn new_participant(s: &Store, device: DeviceId, now_ms: i64) -> Result<(ShortId, u64)> {
    let start = s.next_index_start(now_ms)?;
    let mut h = blake3::Hasher::new();
    h.update(device.to_string().as_bytes());
    h.update(&start.to_be_bytes());
    let id = *h.finalize().as_bytes();
    Ok((ShortId::from_be_bytes(std::array::from_fn(|i| id[i])), start))
}

/// The files among what a scan found changed, as [`ScanReport::changed_here`] counts them: what Wasl put
/// aside for a conflict (`aside`) is none of them.
fn files_changed_here(index: &Index, changes: &ScanChanges, aside: &HashSet<String>) -> FileList {
    let mut files = FileList::default();
    let size = |key: &str| {
        let v = index.get(key).filter(|v| !v.deleted && !v.is_dir)?;
        Some(v.size)
    };
    let mut moved: HashSet<&str> = HashSet::new();
    for (from, to) in &changes.moves {
        moved.extend([from.as_str(), to.as_str()]);
        if !aside.contains(from) && !aside.contains(to) {
            // It took the place of another file.
            if changes.were_files.contains(to) {
                files.removed(to);
            }
            files.moved(from, to, size(to).unwrap_or(0));
        }
    }
    for key in &changes.changed {
        if moved.contains(key.as_str()) || aside.contains(key) {
            continue;
        }
        match (size(key), changes.were_files.contains(key)) {
            (Some(bytes), true) => files.changed(key, bytes),
            (Some(bytes), false) => files.added(key, bytes),
            (None, true) => files.removed(key),
            (None, false) => {} // A folder.
        }
    }
    files
}

/// Changes whenever the rules of the pair do: its own settings, or a rule file in its folder.
fn rules_mark(pair: &Pair, files: &[(String, FileKind, String)]) -> String {
    let mut files: Vec<(&str, &str, &str)> = files
        .iter()
        .map(|(dir, kind, text)| (dir.as_str(), kind.file_name(), text.as_str()))
        .collect();
    files.sort_unstable();
    let all = format!(
        "{:?}",
        (
            (
                &pair.include_patterns,
                &pair.exclude_patterns,
                &pair.excluded_subfolders
            ),
            (pair.sync_hidden, pair.honor_gitignore, &pair.presets),
            pair.ordered_rules.as_deref().unwrap_or_default(),
            files,
        )
    );
    blake3::hash(all.as_bytes()).to_hex().to_string()
}

/// Whether a peer's entry is one this device may act on: no internal name in its path, nothing
/// the pair's rules ignore (the entry or a folder above it), and a file version with a valid hash.
fn acceptable(rules: &IgnoreRules, key: &str, v: &Version) -> bool {
    if key.split('/').any(wasl_fs::is_internal_name) {
        return false;
    }
    let mut at = 0;
    while let Some(i) = key[at..].find('/') {
        if rules.is_ignored(&key[..at + i], true) {
            return false;
        }
        at += i + 1;
    }
    if rules.is_ignored(key, v.is_dir) {
        return false;
    }
    v.deleted || v.is_dir || v.hash.as_deref().and_then(parse_hash).is_some()
}

/// Roughly what one index entry holds in memory: its key, its version's fixed part and hash, and
/// its version vector.
fn entry_bytes(key: &str, v: &Version) -> usize {
    key.len() + 128 + v.vv.entries().count() * 16
}

/// Records `v`, and the size and time this disk shows for it.
fn record(index: &mut Index, key: &str, v: Version, local_size: u64, local_mtime: i64) {
    let marked = index
        .entries
        .get(key)
        .is_some_and(|e| e.read_again && (e.local_size, e.local_mtime) == (local_size, local_mtime));
    index.record(key, v);
    if let Some(e) = index.entries.get_mut(key) {
        e.local_size = local_size;
        e.local_mtime = local_mtime;
        e.read_again = marked;
    }
}

/// [`record`] for a file read or put in place since `since`. Saved again with the same size and, on
/// a coarse clock, the same time it would look untouched, so one this new is read again by the next
/// scan.
fn record_file(index: &mut Index, key: &str, v: Version, file: &FsEntry, since: i64) {
    record(index, key, v, file.size, file.mtime_ms);
    if let Some(e) = index.entries.get_mut(key) {
        e.read_again |= is_racy(file.mtime_ms, since);
    }
}

/// [`record`] for the file `was` describes, which is not read now.
fn record_as(index: &mut Index, key: &str, v: Version, was: &IndexEntry) {
    record(index, key, v, was.local_size, was.local_mtime);
    if let Some(e) = index.entries.get_mut(key) {
        e.read_again |= was.read_again;
    }
}

/// A folder that is there, as this device records it in `index` after everything in `seen`.
fn live_folder(index: &Index, seen: &VersionVector, mtime: i64) -> Version {
    Version {
        is_dir: true,
        deleted: false,
        hash: None,
        size: 0,
        mtime,
        vv: index.ticked(seen),
        author: index.me,
    }
}

/// The folders above `key` that were deleted here are there again, because something came back
/// into them. The next scan would say the same, but the peers read in between must not find
/// them deleted.
fn bring_back_folders(index: &mut Index, key: &str) {
    for (i, _) in key.match_indices('/') {
        if let Some(v) = index.get(&key[..i]).filter(|v| v.deleted) {
            let folder = live_folder(index, &v.vv, v.mtime);
            record(index, &key[..i], folder, 0, 0);
        }
    }
}

/// Whether an item taken at `key` comes where this device has something deleted, or something of the
/// other kind: at `key` itself or at a folder above it.
fn made_again(index: &Index, key: &str, is_dir: bool) -> bool {
    let other = |k: &str, is_dir: bool| index.get(k).is_some_and(|l| l.deleted || l.is_dir != is_dir);
    other(key, is_dir) || key.match_indices('/').any(|(i, _)| other(&key[..i], true))
}

/// The setting that holds the renames a pull makes in a folder it renames, until the index is saved:
/// `[[from, to], ...]`, the folder itself last.
fn renaming_key(pair_id: &str) -> String {
    format!("renaming:{pair_id}")
}

/// The setting that holds the files a pull is about to delete here, until the index is saved:
/// `[[key, deletion, agreed to], ...]`.
fn removing_key(pair_id: &str) -> String {
    format!("removing:{pair_id}")
}

/// The setting that holds what a pull is putting where something was deleted, until the index is
/// saved: `[[key, version], ...]`, folders first.
fn arriving_key(pair_id: &str) -> String {
    format!("arriving:{pair_id}")
}

/// The setting that holds the empty folders a pull made for something that never arrived and that
/// can't be removed yet: `[since, [key, ...]]`. Scans leave them out and try to remove them again. One
/// is given up, and then counts like any other folder, once it holds something, once the index has a
/// folder there again and no step for it waits, or [`UNUSED_FOR_MS`] after it was first noted.
fn unused_key(pair_id: &str) -> String {
    format!("unused:{pair_id}")
}

const UNUSED_FOR_MS: i64 = 24 * 60 * 60 * 1000;

fn unused_note(s: &Store, pair_id: &str, now: i64) -> Result<Option<(i64, BTreeSet<String>)>> {
    let note = s.setting(&unused_key(pair_id))?;
    let note: Option<(i64, BTreeSet<String>)> = note.and_then(|n| serde_json::from_str(&n).ok());
    Ok(note.filter(|(since, _)| (0..UNUSED_FOR_MS).contains(&(now - since))))
}

fn load_unused(s: &Store, pair_id: &str, now: i64) -> Result<BTreeSet<String>> {
    Ok(unused_note(s, pair_id, now)?.map_or_else(BTreeSet::new, |(_, folders)| folders))
}

fn save_unused(s: &Store, pair_id: &str, folders: &BTreeSet<String>, now: i64) -> Result<()> {
    if folders.is_empty() {
        s.remove_setting(&unused_key(pair_id))?;
        return Ok(());
    }
    let since = unused_note(s, pair_id, now)?.map_or(now, |(since, _)| since);
    let note = serde_json::to_string(&(since, folders)).map_err(|e| EngineError::Other(e.to_string()))?;
    s.set_setting(&unused_key(pair_id), &note)?;
    Ok(())
}

/// The folders above `key` that were deleted here, up to the first that was not.
fn deleted_above<'a>(index: &'a Index, key: &'a str) -> impl Iterator<Item = String> + 'a {
    key.rmatch_indices('/')
        .map(|(i, _)| &key[..i])
        .take_while(|dir| index.get(dir).is_some_and(|v| v.deleted))
        .map(str::to_owned)
}

/// Whether the other devices accept `key` as a name. A drive-like prefix (`a:b.txt`) is fine on some
/// disks: each device judges that for itself.
fn may_be_sent(key: &str) -> bool {
    !key.is_empty()
        && wasl_fs::check_rel_on(key, false)
            .err()
            .is_none_or(|e| wasl_fs::unsafe_path_why(&e) == Some("drive prefix"))
}

/// The keys a pull has not dealt with yet, and how many of them share each folded name.
#[derive(Default)]
struct Waiting {
    keys: BTreeSet<String>,
    names: HashMap<String, usize>,
}

impl Waiting {
    fn insert(&mut self, key: &str, name: String) {
        if self.keys.insert(key.to_owned()) {
            *self.names.entry(name).or_default() += 1;
        }
    }

    fn remove(&mut self, key: &str, name: &str) {
        if self.keys.remove(key)
            && let Some(n) = self.names.get_mut(name)
        {
            *n -= 1;
        }
    }

    /// Whether something under `key` still waits.
    fn inside(&self, key: &str) -> bool {
        let under = format!("{key}/");
        let first = self.keys.range(under.clone()..).next();
        first.is_some_and(|k| k.starts_with(&under))
    }

    /// Whether another spelling of `key`, whose folded name is `name`, still waits.
    fn other_spelling(&self, key: &str, name: &str) -> bool {
        self.names.get(name).copied().unwrap_or(0) > usize::from(self.keys.contains(key))
    }
}

fn step_key(s: &Step) -> &str {
    match s {
        Step::Take { key, .. } | Step::Adopt { key, .. } | Step::Conflict { key, .. } => key,
    }
}

/// Adopt, then folders by depth, files, deletions deepest first. `soon`: a file or a deletion that
/// goes before the other files.
fn step_order(s: &Step, soon: bool) -> (u8, i64, String) {
    let depth = step_key(s).matches('/').count() as i64;
    let key = step_key(s).to_owned();
    match s {
        Step::Adopt { .. } => (0, 0, key),
        Step::Take { version, .. } | Step::Conflict { winner: version, .. } => {
            if version.deleted {
                (if soon { 3 } else { 5 }, -depth, key)
            } else if version.is_dir {
                (1, depth, key)
            } else {
                (if soon { 2 } else { 4 }, 0, key)
            }
        }
    }
}

/// What moved along with a folder renamed on the peer, though the peer has it elsewhere: the key, and
/// the hash of a file or nothing for a folder. It goes in the same pull, or it stays for good.
type Leaving = BTreeMap<String, Option<String>>;

/// How many live files that other devices are told of hold each of `texts`.
fn live_copies<'a>(index: &Index, texts: &HashSet<&'a str>) -> HashMap<&'a str, usize> {
    let mut copies = HashMap::new();
    for e in index.entries.values().filter(|e| !e.version.deleted && e.seq > 0) {
        if let Some(h) = e.version.hash.as_deref().and_then(|h| texts.get(h)) {
            *copies.entry(*h).or_default() += 1;
        }
    }
    copies
}

/// Whether `a` has seen everything `b` has.
fn covers(a: &VersionVector, b: &VersionVector) -> bool {
    matches!(a.compare(b), Causality::Equal | Causality::Dominates)
}

/// Settles what nobody needs to be asked any more ([`Store::settle_device_conflicts`]): `index` says
/// which files are here, `gone_there` what was deleted elsewhere since.
fn settle_conflicts(
    s: &Store,
    fs: &dyn LocalFs,
    pair_id: &str,
    index: &Index,
    gone_there: &HashMap<String, VersionVector>,
    now: i64,
) -> Result<()> {
    // One the person wants back comes from another device: it is as good as here, unless it was deleted
    // there as well.
    let waits: HashSet<String> = {
        let waits = s.waiting(pair_id)?.into_iter();
        let comes = waits.filter(|k| index.get(k).is_none_or(|v| !v.deleted));
        comes.map(|k| local_path(fs, &k)).collect()
    };
    // Also asked of the disk: a name this disk can't hold is mapped, a file that a program has open or
    // is saving anew may not be in the index.
    let here = |key: &str, rel: &str| {
        index.get(key).is_some_and(|v| !v.deleted && !v.is_dir)
            || waits.contains(rel)
            || !matches!(
                fs.stat(rel),
                Ok(None | Some(wasl_fs::FsEntry { is_dir: true, .. }))
            )
    };
    s.settle_device_conflicts(pair_id, now, |c, awaited| {
        let copy = c.local_copy_rel.as_deref().unwrap_or_default();
        wasl_store::ConflictFiles {
            original: here(&c.key, &local_path(fs, &c.key)),
            copy: here(copy, copy),
            original_deleted: gone_there.get(&c.key).is_some_and(|gone| {
                let awaited = awaited.and_then(|a| serde_json::from_str::<VersionVector>(a).ok());
                awaited.is_some_and(|a| covers(gone, &a))
            }),
        }
    })?;
    Ok(())
}

fn name_of(rel: &str) -> &str {
    rel.rsplit_once('/').map_or(rel, |(_, n)| n)
}

/// The folders above `rel`, outermost first.
fn above(rel: &str) -> impl Iterator<Item = &str> {
    rel.match_indices('/').map(|(i, _)| &rel[..i])
}

fn parent_of(rel: &str) -> Option<&str> {
    rel.rsplit_once('/').map(|(p, _)| p)
}

fn parse_hash(hex: &str) -> Option<Hash> {
    if hex.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(hex.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(out)
}

fn peer_error(e: PeerError) -> EngineError {
    match e {
        PeerError::NotShared => EngineError::NotFound("this folder is not shared with that device".into()),
        PeerError::Connection(_) | PeerError::Remote(_) => EngineError::DeviceUnreached(e.to_string()),
        e => EngineError::Io(e.to_string()),
    }
}

/// `<staged>.<id>.wasl-part` ([`wasl_fs::own_name`]): next to the staging file, named so scans skip it.
fn spool_dir(staged: &Path, id: &str) -> PathBuf {
    let name = staged.file_name().unwrap_or_default().to_string_lossy();
    staged.with_file_name(wasl_fs::own_name(
        &name,
        &format!(".{id}{}", wasl_fs::PART_SUFFIX),
    ))
}

/// The pieces of one file on its way, gone when it is here and also when its pull is stopped.
struct Pieces(PathBuf);

impl Drop for Pieces {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// How long a file that is being put together may lie untouched before it counts as left behind. What
/// a person restores is put together outside a sync, so a scan can meet one that goes on.
const LEFT_BEHIND_MS: i64 = 60 * 60 * 1000;

/// Whether `name` is one [`spool_dir`] gives: `<staged>.<id>.wasl-part`, where the staging file's own
/// name ends as [`wasl_fs::own_name`] made it, or was cut and ends with a hash.
fn is_spool_name(name: &str) -> bool {
    let hex = |s: &str| !s.is_empty() && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    let Some((staged, id)) = name
        .strip_suffix(wasl_fs::PART_SUFFIX)
        .and_then(|n| n.rsplit_once('.'))
    else {
        return false;
    };
    let cut = |(_, hash): (&str, &str)| hash.len() == 16 && hex(hash);
    id.split_once('-').is_some_and(|(at, n)| hex(at) && hex(n))
        && (staged.ends_with(wasl_fs::PART_SUFFIX) || staged.rsplit_once('.').is_some_and(cut))
}

/// Removes what a transfer that was cut off left. Every pull fetches into a folder of its own, so no
/// later one uses the pieces: they only take up room, as much as the file. The caller holds the pair's
/// lock, so none of `parts` belongs to a pull that goes on.
///
/// Only what Wasl made goes: a folder needs the name and nothing in it but pieces, each named by its
/// hash. Whatever else is in there stays, and keeps the folder.
fn remove_left_behind(parts: &[(PathBuf, bool, i64)], now: i64) {
    for (path, is_dir, mtime) in parts {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if !is_dir {
            if now - mtime > LEFT_BEHIND_MS {
                let _ = std::fs::remove_file(path);
            }
            continue;
        }
        if !is_spool_name(&name) {
            continue;
        }
        let Ok(inside) = std::fs::read_dir(path).and_then(|d| d.collect::<io::Result<Vec<_>>>()) else {
            continue;
        };
        let piece = |e: &std::fs::DirEntry| {
            e.file_type().is_ok_and(|t| t.is_file())
                && e.file_name().to_str().is_some_and(|n| parse_hash(n).is_some())
        };
        if inside.iter().all(piece) {
            for e in inside {
                let _ = std::fs::remove_file(e.path());
            }
            let _ = std::fs::remove_dir(path);
        }
    }
}

/// [`remove_left_behind`] for a folder that isn't put together in place (one from Android's folder
/// picker): what lies where its files are.
fn staged_elsewhere(fs: &dyn LocalFs, root: &Path) -> Vec<(PathBuf, bool, i64)> {
    let Some(dir) = fs
        .staging_path("x")
        .ok()
        .and_then(|p| Some(p.parent()?.to_owned()))
    else {
        return Vec::new();
    };
    if dir == root {
        return Vec::new();
    }
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    let own = entries.filter(|e| e.file_name().to_string_lossy().ends_with(wasl_fs::PART_SUFFIX));
    own.filter_map(|e| {
        let m = e.metadata().ok()?;
        let at = m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
        Some((e.path(), m.is_dir(), at.as_millis() as i64))
    })
    .collect()
}

fn remember_chunks(store: &SharedStore, pair_id: &str, key: &str, list: &ChunkList) -> Result<()> {
    let rows: Vec<(Hash, u64, u64)> = list
        .chunks
        .iter()
        .map(|c| (c.hash, c.offset, u64::from(c.len)))
        .collect();
    store
        .lock()
        .put_chunk_list(pair_id, key, &list.blake3, &list.to_bytes(), &rows)?;
    Ok(())
}

/// The size of `v`'s content as its chunk list has it, which was made by reading the file.
fn chunked_size(store: &SharedStore, pair_id: &str, key: &str, v: &Version) -> Option<u64> {
    let blake3 = parse_hash(v.hash.as_deref()?)?;
    let list = store.lock().chunk_list(pair_id, key, &blake3).ok()??;
    Some(ChunkList::from_bytes(&list).ok()?.size)
}

/// The local path of an index key on `fs`: each part named as this disk accepts it (see
/// [`NameRules::device`]). A disk that accepts every name a peer's disk did gets the key back.
pub(crate) fn local_path(fs: &dyn LocalFs, key: &str) -> String {
    let rules = NameRules::device(fs.name_rules().windows);
    if !rules.windows {
        return key.to_owned();
    }
    key.split('/')
        .map(|part| to_local_name_with(part, rules))
        .collect::<Vec<_>>()
        .join("/")
}

/// Reads the many chunks of one file put together: a file that can only be read through a
/// copy is copied once, not once for each chunk. Whoever puts the file together checks each chunk's
/// hash, so a file that changes meanwhile is noticed as before.
fn chunks_of(fs: &dyn LocalFs) -> impl FnMut(&ChunkLocation) -> io::Result<Vec<u8>> + '_ {
    let mut copy: Option<(String, ReadablePath)> = None;
    move |at| {
        if let Some((_, copy)) = copy.as_ref().filter(|(file, _)| *file == at.file) {
            return read_chunk(copy, at);
        }
        // Dropped before the next one is made: a phone may not have room for both.
        copy = None;
        let readable = fs.readable_path(&local_path(fs, &at.file))?;
        let bytes = read_chunk(&readable, at)?;
        if readable.copied {
            copy = Some((at.file.clone(), readable));
        }
        Ok(bytes)
    }
}

fn read_chunk(readable: &ReadablePath, at: &ChunkLocation) -> io::Result<Vec<u8>> {
    read_part(File::open(&readable.path)?, at)
}

fn read_part(mut f: File, at: &ChunkLocation) -> io::Result<Vec<u8>> {
    f.seek(SeekFrom::Start(at.offset))?;
    let mut buf = vec![0u8; at.len as usize];
    f.read_exact(&mut buf)?;
    Ok(buf)
}

/// How long a copy of a file that can only be read through one stays after the last part another device asked
/// for: each part is a request of its own.
const COPY_STAYS: std::time::Duration = std::time::Duration::from_secs(30);
/// How much room the copies that aren't read just now may take together. The one in use may be larger.
const COPIES_ROOM: u64 = 512 << 20;

/// The copies parts of files are sent from ([`ReadablePath::copied`]), each kept for a short time. What an app
/// that was closed leaves is deleted as any other copy is, when the folder is opened again.
struct KeptCopies {
    files: Mutex<CopiedFiles>,
    stays: std::time::Duration,
    /// How many were made.
    made: std::sync::atomic::AtomicU64,
    /// A task looks after them until none is left.
    watched: std::sync::atomic::AtomicBool,
}

/// The files read now or lately, by pair and path, each with its copy if it needs one.
type CopiedFiles = HashMap<(String, String), Arc<Mutex<Option<KeptCopy>>>>;

struct KeptCopy {
    /// The file it was made of, as its folder listed it.
    size: u64,
    mtime: i64,
    readable: ReadablePath,
    /// Which one it is, of all that were made.
    made: u64,
    used: std::time::Instant,
}

impl KeptCopies {
    fn new(stays: std::time::Duration) -> Arc<Self> {
        Arc::new(Self {
            files: Mutex::default(),
            stays,
            made: std::sync::atomic::AtomicU64::new(0),
            watched: std::sync::atomic::AtomicBool::new(false),
        })
    }

    fn files(&self) -> std::sync::MutexGuard<'_, CopiedFiles> {
        self.files.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The part `at` of a file, if it has `hash`. Requests for one file wait for each other while it is copied,
    /// and not while they read.
    fn read(
        self: &Arc<Self>,
        fs: &dyn LocalFs,
        pair_id: &str,
        at: &ChunkLocation,
        hash: &Hash,
    ) -> Option<Vec<u8>> {
        let rel = local_path(fs, &at.file);
        let id = (pair_id.to_owned(), rel.clone());
        let file = self.files().entry(id).or_default().clone();
        let is = |bytes: &Vec<u8>| blake3::hash(bytes).as_bytes() == hash;
        let now = || fs.stat(&rel).ok().flatten();
        // The copy that was tried, and has something else there.
        let mut other = None;
        loop {
            let mut kept = file.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(copy) = kept.as_mut().filter(|c| other != Some(c.made))
                && let Some(now) = now()
                && (copy.size, copy.mtime) == (now.size, now.mtime_ms)
            {
                copy.used = std::time::Instant::now();
                other = Some(copy.made);
                // Once it is open it can be read to the end, also when the copy is deleted meanwhile.
                let open = File::open(&copy.readable.path);
                drop(kept);
                let bytes = open.and_then(|f| read_part(f, at)).ok().filter(is);
                if bytes.is_some() {
                    return bytes;
                }
                continue;
            }
            // Deleted before another is made: a phone may not have room for both.
            *kept = None;
            let readable = fs.readable_path(&rel).or_else(|e| match e.kind() {
                io::ErrorKind::StorageFull => {
                    self.drop_unused(|_| true);
                    fs.readable_path(&rel)
                }
                _ => Err(e),
            });
            let part = |r: &ReadablePath| read_chunk(r, at).ok().filter(is);
            let bytes = match &readable {
                Ok(readable) if readable.copied => part(readable),
                // It needs no copy: nobody has to wait for this.
                plain => {
                    drop(kept);
                    let bytes = plain.as_ref().ok().and_then(part);
                    self.drop_unused(|copy| copy.is_none());
                    return bytes;
                }
            };
            // Looked at after the copy was made: should it have been saved in between, a part of it has another
            // hash than is asked for, and it is copied again.
            match readable
                .ok()
                .filter(|_| bytes.is_some())
                .and_then(|c| Some((c, now()?)))
            {
                Some((readable, now)) => {
                    *kept = Some(KeptCopy {
                        size: now.size,
                        mtime: now.mtime_ms,
                        readable,
                        made: self.made.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
                        used: std::time::Instant::now(),
                    });
                    self.make_room(now.size);
                    drop(kept);
                    self.watch();
                }
                None => {
                    drop(kept);
                    self.drop_unused(|copy| copy.is_none());
                }
            }
            return bytes;
        }
    }

    /// Forgets the files nobody reads now that `goes` says so of.
    fn drop_unused(&self, goes: impl Fn(Option<&KeptCopy>) -> bool) {
        self.files().retain(|_, file| match file.try_lock() {
            Ok(copy) => !goes(copy.as_ref()),
            Err(_) => true,
        });
    }

    /// The copies used longest ago go, until the others fit beside one of `size`.
    fn make_room(&self, size: u64) {
        let mut others: Vec<(std::time::Instant, u64)> = Vec::new();
        for file in self.files().values() {
            others.extend(
                file.try_lock()
                    .ok()
                    .and_then(|c| c.as_ref().map(|c| (c.used, c.size))),
            );
        }
        others.sort_by_key(|(used, _)| std::cmp::Reverse(*used));
        let mut room = COPIES_ROOM.saturating_sub(size);
        for (used, size) in others {
            match room.checked_sub(size) {
                Some(rest) => room = rest,
                None => return self.drop_unused(|copy| copy.is_some_and(|c| c.used <= used)),
            }
        }
    }

    /// Deletes each copy once no part was asked for in a while.
    fn watch(self: &Arc<Self>) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return self.drop_unused(|_| true);
        };
        if self.watched.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let (me, stays) = (Arc::downgrade(self), self.stays);
        rt.spawn(async move {
            loop {
                tokio::time::sleep(stays / 2).await;
                let Some(me) = me.upgrade() else { return };
                me.drop_unused(|copy| copy.is_none_or(|c| c.used.elapsed() >= stays));
                // Under the lock a new one is put in with: it is either seen here or starts another task.
                let files = me.files();
                if files.is_empty() {
                    me.watched.store(false, std::sync::atomic::Ordering::SeqCst);
                    return;
                }
            }
        });
    }
}

/// Chunks of the pair's local files, as the store's chunk table places them.
struct StoreChunks {
    store: SharedStore,
    pair_id: String,
    fs: Arc<dyn LocalFs>,
    /// The files looked for so far, and whether they are there.
    there: Mutex<HashMap<String, bool>>,
}

impl ChunkSource for StoreChunks {
    fn locate(&self, hash: &Hash) -> Option<ChunkLocation> {
        let rows = self.store.lock().locate_chunks(&self.pair_id, hash).ok()?;
        // A file that was renamed or deleted in this pull keeps its list until the index is saved.
        let mut there = self.there.lock().unwrap_or_else(|p| p.into_inner());
        let mut is_there = |key: &str| {
            *there
                .entry(key.to_owned())
                .or_insert_with(|| matches!(self.fs.stat(&local_path(self.fs.as_ref(), key)), Ok(Some(_))))
        };
        let row = match rows.len() {
            0 | 1 => rows.into_iter().next(),
            _ => rows.into_iter().find(|r| is_there(&r.key)),
        };
        row.map(|r| ChunkLocation {
            file: r.key,
            offset: r.offset,
            len: u32::try_from(r.len).unwrap_or(u32::MAX),
        })
    }
}

/// Whether a folder's own conditions (only on Wi-Fi, while charging) keep it from the other devices now.
pub trait Holding: Send + Sync {
    /// Asked before each answer that has something of `pair` in it.
    fn holds(&self, pair: &Pair, peer: DeviceId) -> bool;
    /// A part of one of its files was sent.
    fn sent(&self, _pair_id: &str) {}
}

/// What this device answers a request for a folder's files with.
enum Gives {
    Files(Box<Pair>),
    /// Nothing: the folder waits here for its first preview.
    WaitsForPreview,
    /// Nothing for now: its conditions don't hold.
    WaitsForConditions(Box<Pair>),
}

impl Gives {
    /// The pair, for a request that only makes sense after the index was given.
    fn files(self) -> PeerResult<Pair> {
        match self {
            Gives::Files(pair) => Ok(*pair),
            Gives::WaitsForPreview | Gives::WaitsForConditions(_) => Err(PeerError::Gone),
        }
    }
}

/// Opens a pair's local folder.
type OpenFolder = dyn Fn(&Pair) -> Result<Arc<dyn LocalFs>> + Send + Sync;

/// Answers peers for every shared pair of this device.
pub struct DeviceService {
    store: SharedStore,
    local_fs: Arc<OpenFolder>,
    on_notify: Arc<dyn Fn(DeviceId, String, bool) + Send + Sync>,
    /// Where the request being answered came from (`None`: in process, or not known).
    remote: Option<SocketAddr>,
    nets: wasl_net::Nets,
    counts: Arc<FolderCounts>,
    /// Sent to after every save of a folder.
    saved: Arc<tokio::sync::watch::Sender<()>>,
    refused: Arc<RefusedWays>,
    /// `refused` changed since it was last asked.
    refusals_changed: Arc<std::sync::atomic::AtomicBool>,
    /// What the other devices fetch and have.
    runs: DeviceRuns,
    copies: Arc<KeptCopies>,
    /// Without it nothing holds a folder.
    holding: Option<Arc<dyn Holding>>,
}

/// What is in the folders offered before their first sync, when there is no index to ask, by pair
/// ID.
type FolderCounts = std::sync::Mutex<HashMap<String, Arc<FolderCount>>>;

#[derive(Default)]
struct FolderCount {
    last: std::sync::Mutex<Option<Counted>>,
    /// Held while the folder is counted: once at a time, however many devices ask.
    counting: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Clone)]
struct Counted {
    /// The pair as it was then: other ignore rules or another folder are another count.
    settings: Pair,
    at: std::time::Instant,
    /// Files and their bytes; `None` when the folder could not be read in full.
    found: Option<(u64, u64)>,
}

/// How long a count stands before the folder is looked through again: a device asks every minute.
const COUNT_STANDS: std::time::Duration = std::time::Duration::from_secs(600);
/// How long an answer to "what do you offer me" waits for folders to be counted. The count goes on
/// after that, and a later answer has it. The asker gives its first exchange 10 seconds in all.
const COUNT_WAIT: std::time::Duration = std::time::Duration::from_secs(4);

impl FolderCount {
    fn last(&self) -> Option<Counted> {
        self.last.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    fn stands_for(&self, settings: &Pair) -> bool {
        self.last()
            .is_some_and(|c| c.settings == *settings && c.at.elapsed() < COUNT_STANDS)
    }
}

/// The files a sync of `pair` would send from this device's folder, and their bytes. A folder that
/// can't be read in full is an error, as it is for the sync.
fn count_folder(fs: &dyn LocalFs, pair: &Pair) -> std::io::Result<(u64, u64)> {
    let scan = wasl_fs::scan(fs, crate::engine::rules_builder(pair), &str::to_owned, || false)?;
    if !scan.unreadable.is_empty() {
        return Err(std::io::Error::other("a folder in it can't be read"));
    }
    let files = scan
        .entries
        .iter()
        .filter(|e| !e.is_dir && !wasl_fs::is_internal_name(name_of(&e.rel)));
    Ok(files.fold((0, 0), |(n, bytes), e| (n + 1, bytes + e.size)))
}

/// Members refused a folder only because of the way they asked for it, and where they asked from.
type RefusedWays = std::sync::Mutex<HashMap<(String, DeviceId), SocketAddr>>;

impl DeviceService {
    /// `local_fs` opens a pair's folder; `on_notify(peer, pair_id, now)` is called when a peer
    /// says a pair changed (start a pull).
    pub fn new(
        store: SharedStore,
        local_fs: impl Fn(&Pair) -> Result<Arc<dyn LocalFs>> + Send + Sync + 'static,
        on_notify: impl Fn(DeviceId, String, bool) + Send + Sync + 'static,
    ) -> Self {
        Self {
            store,
            local_fs: Arc::new(local_fs),
            on_notify: Arc::new(on_notify),
            remote: None,
            nets: wasl_net::Nets::system(),
            counts: Arc::default(),
            saved: Arc::new(tokio::sync::watch::Sender::new(())),
            refused: Arc::default(),
            refusals_changed: Arc::default(),
            runs: DeviceRuns::default(),
            copies: KeptCopies::new(COPY_STAYS),
            holding: None,
        }
    }

    /// The runs with other devices, for the engine ([`crate::Engine::set_device_runs`]) and for the
    /// runs that fetch.
    pub fn runs(&self) -> &DeviceRuns {
        &self.runs
    }

    /// Told of every save of a folder ([`DeviceService::with_saves`]): what is being served looks
    /// again whether it still goes a way its folder takes.
    pub fn with_saves(mut self, saved: Arc<tokio::sync::watch::Sender<()>>) -> Self {
        self.saved = saved;
        self
    }

    /// Keeps a file's copy for `stays` after the last part sent of it (tests; [`COPY_STAYS`] otherwise).
    pub fn with_copies_for(mut self, stays: std::time::Duration) -> Self {
        self.copies = KeptCopies::new(stays);
        self
    }

    /// Asks `holding` before anything of a folder is given to another device.
    pub fn with_holding(mut self, holding: Arc<dyn Holding>) -> Self {
        self.holding = Some(holding);
        self
    }

    /// Whether `peer` was refused `pair` for the way it asked, and as the pair is now would be again.
    /// Forgotten once it is served the pair.
    pub fn refused_way(&self, pair: &Pair, peer: DeviceId) -> bool {
        let at = self.refused().get(&(pair.id.clone(), peer)).copied();
        at.is_some_and(|a| !self.nets.answers(&pair.find_by, a.ip()))
    }

    /// Whether somebody was refused for their way, or is served again, since this was last asked.
    pub fn refusals_changed(&self) -> bool {
        self.refusals_changed
            .swap(false, std::sync::atomic::Ordering::Relaxed)
    }

    fn note_refusals_changed(&self) {
        self.refusals_changed
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    fn refused(&self) -> std::sync::MutexGuard<'_, HashMap<(String, DeviceId), SocketAddr>> {
        self.refused.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The same service, telling home and Tailscale addresses apart from others with `nets`.
    pub fn with_nets(mut self, nets: wasl_net::Nets) -> Self {
        self.nets = nets;
        self
    }

    /// The same service answering a request that came from `remote`.
    pub fn from_remote(&self, remote: SocketAddr) -> DeviceService {
        DeviceService {
            store: self.store.clone(),
            local_fs: self.local_fs.clone(),
            on_notify: self.on_notify.clone(),
            remote: Some(remote),
            nets: self.nets.clone(),
            counts: self.counts.clone(),
            saved: self.saved.clone(),
            refused: self.refused.clone(),
            refusals_changed: self.refusals_changed.clone(),
            runs: self.runs.clone(),
            copies: self.copies.clone(),
            holding: self.holding.clone(),
        }
    }

    /// Files and bytes `pair` holds here: from the index, or, before the first sync has made one,
    /// counted in the folder. A count not done by `until` answers with the last one of the same
    /// folder and rules, else nothing.
    async fn totals(&self, pair: &Pair, until: tokio::time::Instant) -> (u64, u64) {
        if let Ok(Some(indexed)) = self.store.lock().index_totals(&pair.id) {
            return indexed;
        }
        let settings = Pair {
            status: Default::default(),
            ..pair.clone()
        };
        let count = {
            let mut counts = self.counts.lock().unwrap_or_else(|p| p.into_inner());
            counts.entry(pair.id.clone()).or_default().clone()
        };
        if !count.stands_for(&settings)
            && tokio::time::Instant::now() < until
            // One already on its way is not waited for: a folder that hangs would use up the wait
            // of every folder after it.
            && let Ok(one) = count.counting.clone().try_lock_owned()
        {
            let (count, open, settings) = (count.clone(), self.local_fs.clone(), settings.clone());
            // Its own thread, so it goes on when the wait below is over.
            let counted = tokio::task::spawn_blocking(move || {
                let _one = one;
                let found = open(&settings)
                    .ok()
                    .and_then(|fs| count_folder(fs.as_ref(), &settings).ok());
                *count.last.lock().unwrap_or_else(|p| p.into_inner()) = Some(Counted {
                    settings,
                    at: std::time::Instant::now(),
                    found,
                });
            });
            let _ = tokio::time::timeout_at(until, counted).await;
        }
        count
            .last()
            .filter(|c| c.settings == settings)
            .and_then(|c| c.found)
            .unwrap_or((0, 0))
    }

    /// The pair shared as `share`, if `peer` may sync it. The transport only lets members
    /// connect; on top of that (Introductions, 2026-10, docs/INTRODUCTIONS.md §3.2) a pair is
    /// served only to a device on its list, or, when it is shared with all devices, to a member
    /// known on this device: a member another device added stays "new" here and gets nothing until
    /// its person keeps it. The check uses the peer the transport authenticated, on every request.
    /// A pair whose reach is the LAN is never served to a request from beyond it and this device's
    /// Tailscale network (security review 2026-10, FR-N11), nor one whose devices are to find each
    /// other another way ([`Pair::find_by`]) to a request that didn't come that way.
    fn pair(&self, share: ShareId, peer: DeviceId) -> PeerResult<Pair> {
        let pair = self.pair_any_way(share, peer)?;
        if self.came_another_way(&pair) {
            return Err(PeerError::NotShared);
        }
        Ok(pair)
    }

    /// Whether this request came another way than `pair`'s devices are to find each other.
    fn came_another_way(&self, pair: &Pair) -> bool {
        self.remote
            .is_some_and(|a| !self.nets.answers(&pair.find_by, a.ip()))
    }

    /// [`DeviceService::pair`] whichever way the request came, for the list of folders offered:
    /// that is asked for over the usual connection only.
    fn pair_any_way(&self, share: ShareId, peer: DeviceId) -> PeerResult<Pair> {
        let pair = self.pair_from_anywhere(share, peer)?;
        if pair.reach == wasl_core::Reach::Lan
            && self
                .remote
                .is_some_and(|a| self.nets.kind(a.ip()) == wasl_net::NetKind::Public)
        {
            return Err(PeerError::NotShared);
        }
        Ok(pair)
    }

    /// The pair shared as `share`, if it is on here and `peer` is one it is shared with. Nothing of
    /// it is served on this alone.
    fn pair_from_anywhere(&self, share: ShareId, peer: DeviceId) -> PeerResult<Pair> {
        let s = self.store.lock();
        let remote = |e: wasl_store::StoreError| PeerError::Remote(e.to_string());
        let id = s
            .pair_for_share(&share.to_hex())
            .map_err(remote)?
            .ok_or(PeerError::NotShared)?;
        let pair = s.get_pair(&id).map_err(remote)?.ok_or(PeerError::NotShared)?;
        if !pair.enabled || pair.route == wasl_core::Route::Drive {
            return Err(PeerError::NotShared);
        }
        if !s.share_allows(&id, &peer.to_string()).map_err(remote)? {
            return Err(PeerError::NotShared);
        }
        Ok(pair)
    }

    /// [`DeviceService::pair`] for a request for the files themselves: nothing while the pair waits
    /// for its preview. It is still listed and offered then, but nothing of it leaves this device,
    /// also when it has an index from an earlier share. Once the person starts it the hold can stay
    /// a while longer, until a Drive run gets past its plan; this device takes files then, so it
    /// gives them too. A pair whose Drive side alone waits goes on giving them. Nothing leaves it either
    /// while its own conditions hold its runs: another device's fetching uses the same network and battery.
    fn started(&self, share: ShareId, peer: DeviceId) -> PeerResult<Gives> {
        let pair = self.pair(share, peer)?;
        if self.refused().remove(&(pair.id.clone(), peer)).is_some() {
            self.note_refusals_changed();
        }
        if pair.status.waits_for_preview() {
            return Ok(Gives::WaitsForPreview);
        }
        let pair = Box::new(pair);
        Ok(
            match self.holding.as_ref().is_some_and(|h| h.holds(&pair, peer)) {
                true => Gives::WaitsForConditions(pair),
                false => Gives::Files(pair),
            },
        )
    }
}

#[async_trait]
impl PeerService for DeviceService {
    async fn shared(&self, peer: DeviceId) -> Vec<ShareId> {
        let shares = self.store.lock().shares().unwrap_or_default();
        shares
            .into_iter()
            .filter_map(|(_, s)| ShareId::from_hex(&s))
            .filter(|s| self.pair(*s, peer).is_ok())
            .collect()
    }

    /// The pairs shared with `peer` that would be served to it now (§3.3): their name, and
    /// files and bytes on this device ([`DeviceService::totals`]).
    async fn offers(&self, peer: DeviceId) -> Vec<Offer> {
        let shared = self
            .store
            .lock()
            .shares_offered_to(&peer.to_string())
            .unwrap_or_default();
        let mut out = Vec::new();
        let until = tokio::time::Instant::now() + COUNT_WAIT;
        for (_, share) in shared {
            let Some(share) = ShareId::from_hex(&share) else {
                continue;
            };
            let Ok(pair) = self.pair_any_way(share, peer) else {
                continue;
            };
            let (files, bytes) = self.totals(&pair, until).await;
            // The person may have stopped sharing it while it was counted.
            if self.pair_any_way(share, peer).is_err() {
                continue;
            }
            out.push(Offer {
                share,
                name: wasl_net::peer::offer_name(&pair.name),
                files,
                bytes,
                with_drive: pair.route != wasl_core::Route::Devices,
            });
            if out.len() == wasl_net::peer::MAX_OFFERS {
                break;
            }
        }
        out
    }

    async fn changes_since(
        &self,
        peer: DeviceId,
        pair: ShareId,
        since: u64,
        limit: usize,
    ) -> PeerResult<IndexPage> {
        let nothing = IndexPage {
            entries: Vec::new(),
            next_since: since,
            more: false,
            waits_for_preview: false,
            waits_for_conditions: false,
            asked: Vec::new(),
        };
        let pair = match self.started(pair, peer)? {
            Gives::Files(pair) => pair,
            // A list it is in the middle of ends as it began: half of one can have a file that moved as
            // deleted, and not where it went.
            Gives::WaitsForConditions(pair) if self.runs.reads_on(&pair.id, peer, since) => pair,
            Gives::WaitsForPreview => {
                return Ok(IndexPage {
                    waits_for_preview: true,
                    ..nothing
                });
            }
            Gives::WaitsForConditions(_) => {
                return Ok(IndexPage {
                    waits_for_conditions: true,
                    ..nothing
                });
            }
        };
        let failed = |e: wasl_store::StoreError| PeerError::Remote(e.to_string());
        let (rows, more, next_since, asked) = {
            let s = self.store.lock();
            let (rows, more) = s.index_changes_since(&pair.id, since, limit).map_err(failed)?;
            let next_since = rows.last().map_or(since, |(_, _, seq)| *seq);
            let asked = s.asked_deletions(&pair.id, since, next_since).map_err(failed)?;
            (rows, more, next_since, asked)
        };
        self.runs
            .asked(&self.store, &pair.id, peer, since, (next_since, more));
        let asked = (0u32..).zip(&rows).filter(|(_, (k, ..))| asked.contains(k));
        let asked = asked.map(|(i, _)| i).collect();
        Ok(IndexPage {
            entries: rows.into_iter().map(|(k, v, _)| (k, v)).collect(),
            next_since,
            more,
            waits_for_preview: false,
            waits_for_conditions: false,
            asked,
        })
    }

    async fn chunk_list(
        &self,
        peer: DeviceId,
        pair: ShareId,
        key: &str,
        blake3: Hash,
    ) -> PeerResult<ChunkList> {
        let pair = self.started(pair, peer)?.files()?;
        let bytes = self
            .store
            .lock()
            .chunk_list(&pair.id, key, &blake3)
            .map_err(|e| PeerError::Remote(e.to_string()))?
            .ok_or(PeerError::Gone)?;
        ChunkList::from_bytes(&bytes).map_err(|_| PeerError::Gone)
    }

    async fn chunk(&self, peer: DeviceId, pair: ShareId, hash: Hash) -> PeerResult<Vec<u8>> {
        let pair = self.started(pair, peer)?.files()?;
        let _sending = self.runs.sends(&pair.id, peer);
        let fs = (self.local_fs)(&pair).map_err(|e| PeerError::Remote(e.to_string()))?;
        let rows = self
            .store
            .lock()
            .locate_chunks(&pair.id, &hash)
            .map_err(|e| PeerError::Remote(e.to_string()))?;
        let (copies, pair_id) = (self.copies.clone(), pair.id.clone());
        let found = tokio::task::spawn_blocking(move || {
            for r in rows {
                let at = ChunkLocation {
                    file: r.key,
                    offset: r.offset,
                    len: u32::try_from(r.len).unwrap_or(u32::MAX),
                };
                // The file may have changed since it was chunked: send only what still matches.
                if let Some(bytes) = copies.read(fs.as_ref(), &pair_id, &at, &hash) {
                    return Ok(bytes);
                }
            }
            Err(PeerError::Gone)
        })
        .await
        .map_err(|e| PeerError::Remote(e.to_string()))??;
        let limit = self.store.lock().upload_limiter();
        limit.acquire(found.len()).await;
        if let Some(h) = &self.holding {
            h.sent(&pair.id);
        }
        Ok(found)
    }

    async fn other_way(&self, peer: DeviceId, pair: ShareId) -> bool {
        let Ok(pair) = self.pair_from_anywhere(pair, peer) else {
            return false;
        };
        let refused = self.came_another_way(&pair);
        if let Some(at) = self.remote.filter(|_| refused)
            && self.refused().insert((pair.id, peer), at).is_none()
        {
            self.note_refusals_changed();
        }
        refused
    }

    async fn way_left(&self, peer: DeviceId, pair: ShareId) {
        let mut saved = self.saved.subscribe();
        // Asked before the first save too: one may have come since the request was let in.
        loop {
            let next = saved.changed();
            let gone = match self.pair(pair, peer) {
                Err(PeerError::NotShared) => return,
                // A store that can't be read now is no answer: asked again soon.
                Err(_) => tokio::time::timeout(std::time::Duration::from_millis(200), next)
                    .await
                    .is_ok_and(|n| n.is_err()),
                Ok(_) => next.await.is_err(),
            };
            if gone {
                return std::future::pending().await;
            }
        }
    }

    /// News that came another way than the folder takes is passed on too: the sender has no reason to
    /// say it again once there is a connection the folder may use.
    async fn notify(&self, peer: DeviceId, pair: ShareId, _seq: u64) {
        if let Ok(p) = self.pair_from_anywhere(pair, peer) {
            let now = self.pair(pair, peer).is_ok();
            (self.on_notify)(peer, p.id, now);
        }
    }

    fn for_remote(&self, remote: SocketAddr) -> Option<Arc<dyn PeerService>> {
        Some(Arc::new(self.from_remote(remote)))
    }
}

/// Every share ID → pair ID this store holds.
pub fn shares_by_id(store: &SharedStore) -> Result<HashMap<ShareId, String>> {
    Ok(store
        .lock()
        .shares()?
        .into_iter()
        .filter_map(|(p, s)| ShareId::from_hex(&s).map(|s| (s, p)))
        .collect())
}

type Noted = (HashSet<String>, HashSet<String>, HashSet<String>);

/// What a pull read of a peer's changes, for [`DeviceSync::judge`].
struct PartRead<'a> {
    remote: &'a [(String, Version)],
    /// The deletions the peer says a person agreed to.
    asked: &'a HashSet<String>,
    /// Files the same reading brought before.
    came: &'a HashSet<String>,
    /// What the person's answer is about, if there is one.
    said: &'a HashSet<String>,
    /// Everything in the folder that waits for the person.
    asking: &'a HashSet<String>,
    /// Where the next page is.
    next: u64,
    truncated: bool,
}

/// The entries of a reading as [`DeviceSync::judge`] looks at them.
#[derive(Default)]
struct Sorted {
    /// The files here that would go, with their content, and whether a person agreed to it already.
    out: BTreeMap<String, (Option<String>, bool)>,
    /// The files that come: a deletion beside one of them may be half of a rename.
    came: BTreeMap<String, Option<String>>,
    /// The ones that are not here yet.
    new: HashSet<String>,
}

/// What [`DeviceSync::judge`] finds.
#[derive(Default)]
struct Judged {
    /// Why the person is to be asked first.
    stop: Option<Stop>,
    /// The files of all of the reading that would go here and nobody was asked about, and the ones
    /// among them in this part.
    ask: Vec<String>,
    unasked: Vec<String>,
    /// In this part: a file that only has another name there, and that name.
    renamed: Vec<(String, String)>,
    /// In this part: what the person's answer is about.
    said: Vec<String>,
    /// Files of this part whose content is here under another name.
    came: Vec<String>,
    /// The device stopped giving its list before all of it was counted: the rest here says nothing.
    waits: bool,
}

/// Whether the device gives nothing of the folder for now. Such a page has no entries, which doesn't mean
/// that there are none.
fn waits_there(page: &IndexPage) -> bool {
    page.waits_for_preview || page.waits_for_conditions
}

/// The deletions on `page` that a person agreed to.
fn asked_on(page: &IndexPage) -> HashSet<String> {
    let at = page.asked.iter().filter_map(|i| page.entries.get(*i as usize));
    at.filter(|(_, v)| v.deleted).map(|(k, _)| k.clone()).collect()
}

fn count(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// The files of the folder as the other devices know it from this one.
fn live_files(index: &Index) -> u32 {
    let live = |e: &&IndexEntry| e.seq > 0 && !e.version.deleted && !e.version.is_dir;
    count(index.entries.values().filter(live).count())
}

/// Says in `s` that `stop` holds the sync.
pub(crate) fn stopped_by(s: &mut PlanSummary, (block, words): Stop) {
    s.blocked_reason = Some(block.reason);
    s.blocked_kind = Some(block.kind);
    s.blocked_side = block.side;
    s.blocked_percent = block.percent;
    s.blocked_count = block.count;
    s.held = Some(words);
}

/// What the stop that is shown between devices is about, for the person to look at. It needs no other
/// device near. `None`: none is shown.
pub fn held_deletions(s: &Store, pair_id: &str) -> Result<Option<crate::DeletionReview>> {
    let Some(shown) = s.device_holds(pair_id)?.shown else {
        return Ok(None);
    };
    let summary = s
        .blocked_plan(pair_id)?
        .and_then(|(_, json, _)| serde_json::from_str(&json).ok())
        .unwrap_or_default();
    let index = s.load_index(pair_id)?;
    let entry = |k: &str| index.as_ref()?.entries.get(k).filter(|e| !e.version.deleted);
    let mut keys: Vec<String> = s.asked_about(pair_id, &shown.at)?.into_iter().collect();
    keys.sort();
    let actions = keys.into_iter().filter_map(|key| {
        let is_dir = entry(&key)?.version.is_dir;
        Some(match shown.at {
            StopAt::Here => Action::DeleteRemote {
                key,
                remote_id: String::new(),
                is_dir,
                reason: "deleted here".into(),
                why: Some(PlanReason::DeletedHere),
            },
            StopAt::Device(_) => Action::DeleteLocal {
                local_rel: key.clone(),
                key,
                is_dir,
                reason: "deleted on the other device".into(),
                why: Some(PlanReason::DeletedThere),
            },
        })
    });
    let plan = SyncPlan {
        actions: actions.collect(),
        summary,
        blocked: true,
    };
    let size = |a: &Action| entry(a.key()).map_or(0, |e| e.version.size);
    Ok(Some(crate::DeletionReview {
        stop_id: s.shown_id(pair_id)?,
        ..crate::review(&plan, size, true)
    }))
}

/// Brings `pair`'s status and its stored stop in line with what is held between its devices, and
/// returns `summary` (what the run did) with the stop the person still has to answer. A stop of Drive's own stays as it is:
/// one answer is for both.
pub fn settle_stop(s: &Store, pair: &Pair, summary: &PlanSummary, now: i64) -> Result<Option<PlanSummary>> {
    let Some(mut st) = s.get_pair(&pair.id)?.map(|p| p.status) else {
        return Ok(None);
    };
    if pair.route == wasl_core::Route::Drive {
        // It syncs with no device any more.
        s.forget_device_stops(&pair.id)?;
    }
    if pair.route == wasl_core::Route::Devices {
        s.drop_drive_stop(&pair.id)?;
    }
    let (before, holds) = (st.clone(), s.device_holds(&pair.id)?);
    let mut at = StopAt::Here;
    let open = holds.open().map(|(place, stop)| {
        at = place;
        let mut summary = summary.clone();
        stopped_by(&mut summary, stop.clone());
        summary
    });
    match &open {
        Some(summary) => {
            if holds.shown.is_some() || !st.pending_approval || s.blocked_plan(&pair.id)?.is_none() {
                let reason = summary.blocked_reason.clone().unwrap_or_default();
                // What is stored is what would be done, as for Drive; what is returned was done.
                let mut plan = summary.clone();
                (plan.delete_local, plan.delete_remote) = match plan.blocked_side {
                    Some(wasl_core::BlockSide::Devices) => (0, plan.blocked_count),
                    _ => (plan.blocked_count, 0),
                };
                let json = serde_json::to_string(&plan).unwrap_or_default();
                s.put_blocked_plan(&pair.id, &reason, &json, now)?;
                let id = s.stop_id_of(&pair.id, &at)?;
                s.set_stop_id(&pair.id, &id)?;
                s.change_device_holds(&pair.id, |h| h.shown = Some(Shown { at, id }))?;
                st.pending_approval = true;
            }
        }
        None if holds.shown.is_some() || pair.route == wasl_core::Route::Devices => {
            st.pending_approval = false;
            s.delete_blocked_plan(&pair.id)?;
            s.change_device_holds(&pair.id, |h| h.shown = None)?;
        }
        None => {}
    }
    if pair.route == wasl_core::Route::Devices && !st.hold_for_preview {
        st.approve_once = false;
    }
    if st != before {
        s.set_pair_status(&pair.id, &st)?;
    }
    Ok(open)
}
