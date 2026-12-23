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

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use wasl_chunk::{ChunkList, ChunkLocation, ChunkParams, ChunkSource, Hash, plan_fetch};
use wasl_core::names::{NameRules, to_local_name_with};
use wasl_core::nway::{ConflictMode, Index, IndexEntry, Scanned, Step, Version, plan_with};
use wasl_core::vv::{Causality, ShortId, VersionVector};
use wasl_core::{Action, LocalEntry, PlanSummary, RemoteEntry, SyncPlan};
use wasl_fs::LocalFs;
use wasl_ignore::{FileKind, IgnoreRules};
use wasl_net::{DeviceId, IndexPage, Offer, PeerError, PeerLink, PeerResult, PeerService, ShareId};
use wasl_store::{OLD_INDEX_LIMIT, OVERWRITTEN, Pair, SharedStore, Store};

use crate::apply::Apply;
use crate::engine::Preview;
use crate::error::{EngineError, Result};
use crate::support::{Clock, new_id};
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

/// What a scan changed.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ScanReport {
    pub changed: usize,
    pub moves: usize,
    pub hashed: usize,
    /// Entries of the folder the ignore rules left out ([`wasl_store::RunStats::ignored`]).
    pub ignored: u32,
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
    /// Conflicts resolved here (the losing content kept as a copy or binned).
    pub conflicts: usize,
    /// Changes left for later: the local file changed since the last scan, or a step failed.
    pub deferred: usize,
    /// The peer had more changes than one pull collects ([`MAX_PULL_ENTRIES`]); the next pull
    /// continues from where this one stopped.
    pub truncated: bool,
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
    /// The spellings of names held twice, here or on the peer (ADR-0004 rule 2): everything with
    /// those names stays out of the pull, and is read again, until one is renamed. Their steps
    /// count in `deferred` too.
    pub clashes: Vec<String>,
    /// Files a change was planned for that were edited here after the plan was made, and so were
    /// left alone (the Drive side's `CHANGED_SINCE_PLANNED`). They count in `deferred` too.
    pub changed_since_planned: Vec<String>,
    pub bytes_fetched: u64,
    pub bytes_local: u64,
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
    /// The rules the last scan compiled, rule files included.
    rules: Mutex<Option<Arc<IgnoreRules>>>,
    /// Most entries and bytes one pull collects from a peer.
    pull_limit: (usize, usize),
    #[cfg(any(test, feature = "test-support"))]
    fault: Option<Arc<crate::fault::FaultPlan>>,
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
            rules: Mutex::new(None),
            pull_limit: (MAX_PULL_ENTRIES, MAX_PULL_BYTES),
            #[cfg(any(test, feature = "test-support"))]
            fault: None,
        }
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
    /// or after it, unless that was a deletion old enough to be dropped, a rule there leaves it out
    /// now, or the pair waits for its preview there; reading from the start once more does no harm
    /// then.
    async fn read_so_far(&self, link: &dyn PeerLink) -> Result<u64> {
        let peer = link.peer().to_string();
        let since = self.store.lock().peer_since(&self.pair.id, &peer)?;
        if since == 0 {
            return Ok(0);
        }
        let last = link
            .changes_since(self.share, since - 1, 1)
            .await
            .map_err(peer_error)?;
        // An entry kept back (its deletion waits there) isn't in the page, but the page reaches it.
        if !last.entries.is_empty() || last.next_since >= since {
            return Ok(since);
        }
        // Saved now, not when the pull ends: one that leaves something for later keeps the mark it
        // began with, and the new index may have grown past the old mark by the next.
        self.store.lock().set_peer_since(&self.pair.id, &peer, 0)?;
        Ok(0)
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
        let (store, fs, pair_id, now) = (
            self.store.clone(),
            self.fs.clone(),
            self.pair.id.clone(),
            self.clock.now_ms(),
        );
        let mut index = self.load_index()?;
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
        let (report, rules) = tokio::task::spawn_blocking(move || {
            let key_of = |rel: &str| reverse.get(rel).cloned().unwrap_or_else(|| rel.to_owned());
            let scan = wasl_fs::scan(fs.as_ref(), builder, &key_of, || false)?;
            if !scan.unreadable.is_empty() {
                // A folder that could not be read would look deleted: record nothing this time.
                return Err(EngineError::Io(format!(
                    "couldn't read {} folder(s); the scan was not recorded",
                    scan.unreadable.len()
                )));
            }
            let mut report = ScanReport {
                ignored: scan.ignored,
                ..ScanReport::default()
            };
            let rules_now = rules_mark(&pair, &scan.rule_files);
            let scan_rules = Arc::new(scan.rules);
            let mut touched: Vec<String> = Vec::new();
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
                    size: index.entries[rel].local_size,
                    mtime: index.entries[rel].local_mtime,
                    hash: None,
                })
            };
            let mut held_seen: Vec<Scanned> = held.iter().filter_map(|rel| as_indexed(rel)).collect();
            // Files cut before the medium tier (one chunk up to 16 MiB) are cut again once, so an
            // edit to them costs a small chunk from then on. Their content is the same, so this
            // makes no new version.
            let tier_key = format!("chunk_tier:{pair_id}");
            let recut = store.lock().setting(&tier_key)?.as_deref() != Some(CHUNK_TIER);
            let medium = u64::from(ChunkParams::MEDIUM.max())..=wasl_chunk::TIER_LIMIT;
            for e in scan.entries {
                if wasl_fs::is_internal_name(name_of(&e.rel)) || held.contains(&e.rel) {
                    continue;
                }
                let key = key_of(&e.rel);
                let stale_cut = recut && !e.is_dir && medium.contains(&e.size);
                let hash = if e.is_dir || !(stale_cut || index.needs_hash(&key, e.size, e.mtime)) {
                    None
                } else {
                    let params = ChunkParams::for_size(e.size);
                    let list = wasl_chunk::chunk_reader(fs.open_read(&e.rel)?, &params)?;
                    remember_chunks(&store, &pair_id, &key, &list)?;
                    report.hashed += 1;
                    touched.push(key.clone());
                    Some(wasl_chunk::to_hex(&list.blake3))
                };
                scanned.push(Scanned {
                    key,
                    is_dir: e.is_dir,
                    size: e.size,
                    mtime: e.mtime,
                    hash,
                });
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
            for k in &forgotten {
                store.lock().forget_chunks(&pair_id, k)?;
            }
            fresh.extend(forgotten.iter().cloned());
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
            let changes = index.apply_scan(&scanned, now);
            report.changed = changes.changed.len() + same.len();
            report.moves = changes.moves.len();
            for k in &changes.changed {
                if index.get(k).is_some_and(|v| v.deleted) {
                    store.lock().forget_chunks(&pair_id, k)?;
                }
            }
            let before = now - TOMBSTONE_RETENTION_MS;
            let mut pruned: Vec<String> = index
                .entries
                .iter()
                .filter(|(_, e)| e.version.deleted && e.version.mtime < before)
                .map(|(k, _)| k.clone())
                .collect();
            index.prune_tombstones(before);
            pruned.extend(forgotten);
            touched.extend(changes.changed);
            touched.extend(same);
            // What the others changed under a rule was read and turned down. With other rules, or once
            // a file isn't left out any more, they are read from the start again.
            let rules_key = format!("rules:{pair_id}");
            {
                let mut s = store.lock();
                let before = s.setting(&rules_key)?;
                let read_again = back || before.is_some_and(|b| b != rules_now);
                let note = (rules_key.as_str(), rules_now.as_str());
                s.save_scan(&pair_id, &index, &touched, &pruned, note, read_again)?;
            }
            if recut {
                store.lock().set_setting(&tier_key, CHUNK_TIER)?;
            }
            Ok::<_, EngineError>((report, scan_rules))
        })
        .await
        .map_err(|e| EngineError::Other(e.to_string()))??;
        *self.rules.lock().unwrap_or_else(|p| p.into_inner()) = Some(rules);
        Ok(report)
    }

    /// What `link` reports past `since`: the entries, the sequence they reach, and whether it has
    /// more than one pull collects.
    async fn collect(
        &self,
        link: &dyn PeerLink,
        mut since: u64,
    ) -> Result<(BTreeMap<String, Version>, u64, bool)> {
        let mut remote: BTreeMap<String, Version> = BTreeMap::new();
        let (max_entries, max_bytes) = self.pull_limit;
        let (mut collected, mut bytes, mut truncated) = (0usize, 0usize, false);
        loop {
            let page: IndexPage = link
                .changes_since(self.share, since, PAGE)
                .await
                .map_err(peer_error)?;
            for (k, v) in page.entries {
                // A key that could leave the folder (absolute, `..`, backslash, NUL) is the peer's
                // bug and stops the pull. A drive-like prefix (`a:b.txt`) is a fine name on
                // some disks: whether this one takes it is judged per item below.
                if k.is_empty()
                    || wasl_fs::check_rel_on(&k, false)
                        .err()
                        .is_some_and(|e| wasl_fs::unsafe_path_why(&e) != Some("drive prefix"))
                {
                    return Err(EngineError::Integrity(format!("peer sent a bad name: {k:?}")));
                }
                collected += 1;
                bytes += entry_bytes(&k, &v);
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
        Ok((remote, since, truncated))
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
    pub async fn preview(&self, links: &[&dyn PeerLink]) -> Result<(Preview, Vec<DeviceId>)> {
        let index = self.load_index()?;
        let mine = |k: &str| index.entries.get(k).filter(|e| !e.version.deleted);
        let file = |v: &Version| !v.deleted && !v.is_dir;
        let mut out: BTreeMap<String, Action> = BTreeMap::new();
        let mut same: BTreeSet<String> = BTreeSet::new();
        let mut theirs: BTreeSet<String> = BTreeSet::new();
        let (mut clashes, mut silent, mut notes) = (BTreeSet::new(), Vec::new(), Vec::new());
        for link in links {
            let (remote, _, truncated) = self.collect(*link, 0).await?;
            let mut report = PullReport::default();
            // Deleted here after the last change there: its next pull deletes it too, also when a rule
            // leaves it out here by now.
            let gone: Vec<(String, bool)> = index
                .entries
                .iter()
                .filter(|(_, e)| e.version.deleted && e.seq > 0)
                .filter_map(|(k, e)| {
                    let v = remote.get(k).filter(|v| !v.deleted)?;
                    (e.version.vv.compare(&v.vv) == Causality::Dominates).then(|| (k.clone(), v.is_dir))
                })
                .collect();
            let remote = self.allowed(remote, &mut report)?;
            if !report.refused.is_empty() {
                notes.push(format!(
                    "This device can't hold these names, so they are left out: {}",
                    report.refused.join(", ")
                ));
            }
            if !remote.iter().any(|(_, v)| file(v)) {
                silent.push(link.peer());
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
            for (key, is_dir) in gone {
                if !self.held(&clashing, &key) {
                    out.entry(key.clone()).or_insert_with(|| Action::DeleteRemote {
                        key,
                        remote_id: String::new(),
                        is_dir,
                        reason: "deleted here".into(),
                        why: None,
                    });
                }
            }
            let mut not_read = 0;
            for (k, e) in &index.entries {
                if e.seq == 0 || e.version.deleted || self.held(&clashing, k) {
                    continue;
                }
                let here = local_entry(&self.lp(k), &e.version, e.local_size, e.local_mtime);
                match live.get(k.as_str()) {
                    // It has another version: ours is newer, or both changed and ours is kept.
                    Some(v) if !v.deleted => {
                        if !e.version.same_content(v) {
                            let action = match e.version.vv.compare(&v.vv) {
                                Causality::Dominates => sent(k, here, "changed here"),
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
                    _ => {
                        out.entry(k.clone()).or_insert_with(|| sent(k, here, "new here"));
                    }
                }
            }
            if truncated {
                notes.push(format!(
                    "Only the first {} items on the other device were compared. {not_read} more items here aren't counted.",
                    remote.len()
                ));
            }
            for step in steps {
                let key = step_key(&step).to_owned();
                if self.held(&clashing, &key) {
                    continue;
                }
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
                        why: None,
                    }
                } else if version.is_dir {
                    Action::MkdirLocal {
                        key: key.clone(),
                        local_rel,
                    }
                } else {
                    let overwrites = mine(&key).is_some();
                    Action::Download {
                        remote: peer_entry(&key, &version),
                        local_rel,
                        overwrites,
                        reason: if overwrites {
                            "changed on the other device"
                        } else if index.entries.contains_key(&key) {
                            "deleted here, still on the other device"
                        } else {
                            "new on the other device"
                        }
                        .into(),
                        why: None,
                        key: key.clone(),
                    }
                };
                out.insert(key, action);
            }
        }
        for key in &clashes {
            out.insert(
                key.clone(),
                Action::Skip {
                    key: key.clone(),
                    reason: "the same name is spelled in two ways".into(),
                    why: None,
                    warn: true,
                },
            );
        }
        if !clashes.is_empty() {
            notes.push(same_names_note(&clashes));
        }
        let mut s = PlanSummary {
            local_files: index
                .entries
                .values()
                .filter(|e| e.seq > 0 && file(&e.version))
                .count() as u32,
            remote_files: theirs.len() as u32,
            unchanged: same.iter().filter(|k| !out.contains_key(*k)).count() as u32,
            warnings: notes.clone(),
            ..PlanSummary::default()
        };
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
                    sizes.insert(key.clone(), mine(key).map_or(0, |e| e.local_size));
                }
                Action::DeleteRemote { .. } => s.delete_remote += 1,
                Action::Skip { key, .. } => {
                    s.skips += 1;
                    if let Some(e) = mine(key) {
                        sizes.insert(key.clone(), e.local_size);
                    }
                }
                _ => {}
            }
        }
        let plan = SyncPlan {
            actions: out.into_values().collect(),
            summary: s,
            blocked: false,
        };
        // The catalogue has no words yet for what another device does: the English stands alone.
        let preview = Preview {
            plan,
            note_words: Vec::new(),
            reason_words: Vec::new(),
            notes,
            infos: Vec::new(),
            sizes,
        };
        Ok((preview, silent))
    }

    /// Applies what `link`'s device changed since the last pull from it.
    pub async fn pull(&self, link: &dyn PeerLink) -> Result<PullReport> {
        let peer = link.peer().to_string();
        let start = self.read_so_far(link).await?;
        let (remote, since, truncated) = self.collect(link, start).await?;
        let mut report = PullReport {
            truncated,
            ..PullReport::default()
        };
        let remote = self.allowed(remote, &mut report)?;
        let mut index = self.load_index()?;
        let mut changed: Vec<String> = Vec::new();
        let steps = self
            .same_names(link, &mut index, &remote, &mut changed, &mut report)
            .await;
        // A rename in place that was stopped is the end of the run, not a step that failed: the
        // steps after it must not run on a disk the process has left.
        if self.killed() {
            return Err(EngineError::Other("fault plan: the pull was stopped".into()));
        }

        // Merged histories first, then folders (parents first), files, and deletions (children
        // first), so a file's folder exists and a folder is empty when it goes.
        let mut ordered: Vec<Step> = steps;
        ordered.sort_by_key(step_order);
        let theirs: HashMap<&str, &Version> = remote.iter().map(|(k, v)| (k.as_str(), v)).collect();
        let wanted: HashSet<&str> = remote
            .iter()
            .filter(|(_, v)| !v.deleted)
            .filter_map(|(_, v)| v.hash.as_deref())
            .collect();
        let put_off = self.put_off(&index, &theirs, &peer);
        // How many files here hold each content a put-off deletion takes away: counted once, when
        // the first deletion comes, after every file step.
        let mut copies: Option<HashMap<String, usize>> = None;
        for step in ordered {
            let key = step_key(&step).to_owned();
            let outcome = match step {
                Step::Adopt {
                    key,
                    vv,
                    mtime,
                    author,
                } => {
                    if let Some(e) = index.entries.get(&key).cloned() {
                        let mut v = e.version;
                        v.vv = vv;
                        v.mtime = mtime;
                        v.author = author;
                        record(&mut index, &key, v, e.local_size, e.local_mtime);
                    }
                    report.adopted += 1;
                    Ok(())
                }
                Step::Take { key, version } => {
                    let hash = put_off
                        .get(&key)
                        .filter(|h| index.get(&key).is_some_and(|v| still_put_off(v, h)))
                        .filter(|h| version.deleted && !h.is_empty());
                    let mut others = hash.map(|h| {
                        copies
                            .get_or_insert_with(|| live_copies(&index, &put_off))
                            .entry(h.clone())
                            .or_default()
                    });
                    // Its new copy could not be made yet: the only one here stays until it is.
                    if others.as_ref().is_some_and(|n| **n < 2)
                        && hash.is_some_and(|h| wanted.contains(h.as_str()))
                    {
                        Err(Deferred::Later)
                    } else {
                        let done = self.take(link, &mut index, &key, &version, &mut report).await;
                        if let (Ok(()), Some(n)) = (&done, others.as_mut()) {
                            **n -= 1;
                        }
                        done
                    }
                }
                Step::Conflict {
                    key,
                    winner,
                    copy_key,
                } => {
                    let r = self
                        .resolve(&mut index, &key, copy_key.as_deref(), &mut changed)
                        .await;
                    match r {
                        Ok(()) => {
                            report.conflicts += 1;
                            self.take(link, &mut index, &key, &winner, &mut report).await
                        }
                        Err(e) => Err(e),
                    }
                }
            };
            if self.killed() {
                return Err(EngineError::Other("fault plan: the pull was stopped".into()));
            }
            match outcome {
                Ok(()) => changed.push(key),
                Err(Deferred::Later) => report.deferred += 1,
                // Something the peer got wrong: skipped for good, it does not hold back the rest.
                Err(Deferred::Never) => report.rejected += 1,
                // A name this disk refuses: skipped and named, and not read again.
                Err(Deferred::Refused) => {
                    report.rejected += 1;
                    report.refused.push(key);
                }
            }
        }
        report.refused.sort();
        report.refused.dedup();
        // A file that could not be deleted yet (it is open) is tried again, with its folder.
        let mut left = self.put_off(&index, &theirs, &peer);
        let files: Vec<String> = left
            .iter()
            .filter(|(_, hash)| !hash.is_empty())
            .map(|(k, _)| k.clone())
            .collect();
        left.retain(|k, hash| !hash.is_empty() || files.iter().any(|f| above(f).any(|dir| dir == k)));
        self.save_put_off(&left, &peer)?;
        let dropped: Vec<String> = changed
            .iter()
            .filter(|k| !index.entries.contains_key(*k))
            .cloned()
            .collect();
        {
            let mut s = self.store.lock();
            s.save_index(&self.pair.id, &index, Some(&changed), &dropped)?;
            // Read again from the same point next time unless everything was applied.
            if report.deferred == 0 {
                s.set_peer_since(&self.pair.id, &peer, since)?;
            }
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
    async fn same_names(
        &self,
        link: &dyn PeerLink,
        index: &mut Index,
        remote: &[(String, Version)],
        changed: &mut Vec<String>,
        report: &mut PullReport,
    ) -> Vec<Step> {
        use wasl_core::identity::name_key;
        let mut steps = plan_with(index, remote, self.mode);
        let peer = PeerPage::new(remote, report.truncated, |k| name_key(&self.lp(k)));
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
        let mut clashing: HashSet<String> = HashSet::new(); // name keys
        let mut waiting: HashSet<String> = HashSet::new(); // name keys
        for (nk, spellings) in &names {
            if above(nk).any(|dir| waiting.contains(dir)) {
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
                // Each side renamed to the name the other left: one of the two follows, the same
                // one on both. A peer that knew this very version when it left the name has nothing
                // to follow.
                let peer_done = how == Some(Causality::DominatedBy);
                if peer_renamed && one_folder && !to_file && (!we_renamed || peer_done || new > old) {
                    match self
                        .follow_rename(link, index, (old, new), &peer, changed, report)
                        .await
                    {
                        Follow::Done(moved) => {
                            renamed.extend(moved);
                            continue;
                        }
                        // Something in it changed since the scan, or is open: the steps would
                        // take the folder apart, so all of it waits for the next pull.
                        Follow::Later => {
                            waiting.insert(nk.clone());
                            continue;
                        }
                        // The steps would delete the one item there is: the person is told
                        // the two names instead.
                        Follow::CannotTell => {}
                    }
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
            steps = plan_with(index, remote, self.mode);
        }
        // Moved along to be deleted now that the file steps can copy them, in this pull or in one
        // that was stopped. Where the peer has news of its own under the name, that decides.
        let put_off = self.put_off(index, theirs, &link.peer().to_string());
        let planned: HashSet<String> = steps
            .iter()
            .map(|s| step_key(s).to_owned())
            .filter(|k| put_off.contains_key(k))
            .collect();
        for key in put_off.into_keys().filter(|k| !planned.contains(k)) {
            if let Some(mine) = index.get(&key) {
                let mut vv = mine.vv.clone();
                if let Some(t) = theirs.get(key.as_str()) {
                    vv.merge(&t.vv);
                }
                let version = self.tombstone(index, mine, vv.ticked(index.me));
                steps.push(Step::Take { key, version });
            }
        }
        // A key is held when its name, or a folder above it, clashes or waits.
        let stays_out = |nk: &str| clashing.contains(nk) || waiting.contains(nk);
        if !clashing.is_empty() || !waiting.is_empty() {
            steps.retain(|s| {
                let nk = local_key(step_key(s));
                let out = stays_out(&nk) || above(&nk).any(stays_out);
                report.deferred += usize::from(out);
                !out
            });
        }
        steps
    }

    /// The deletions put off by a rename followed from `peer` that still stand: the item is here
    /// with the content it had, and the peer has nothing of its own under its name. They wait for
    /// that peer: only its page says where the content went.
    fn put_off(
        &self,
        index: &Index,
        theirs: &HashMap<&str, &Version>,
        peer: &str,
    ) -> BTreeMap<String, String> {
        let mut all = load_put_off(&self.store, &self.pair.id)
            .remove(peer)
            .unwrap_or_default();
        let elsewhere: HashSet<&str> = theirs
            .iter()
            .filter(|(k, t)| !t.deleted && !all.contains_key(**k))
            .filter_map(|(_, t)| t.hash.as_deref())
            .collect();
        all.retain(|k, hash| match index.entries.get(k) {
            Some(e) if !e.version.deleted => {
                // Another device passed this very version on to the peer: no news of its own, as
                // long as it has the content under another name too.
                let passed_on = |t: &Version| {
                    (hash.is_empty() || elsewhere.contains(hash.as_str()))
                        && matches!(
                            t.vv.compare(&e.version.vv),
                            Causality::DominatedBy | Causality::Equal
                        )
                };
                // One a rule leaves out by now is not touched.
                e.seq > 0
                    && still_put_off(&e.version, hash)
                    && theirs.get(k.as_str()).is_none_or(|t| t.deleted || passed_on(t))
            }
            // The peer's folder is not followed here yet: the item is under the old spelling of it.
            _ => {
                let live = |v: Option<&Version>| v.is_some_and(|v| !v.deleted);
                let name = self.local_key(k);
                above(k).any(|dir| live(theirs.get(dir).copied()) && !live(index.get(dir)))
                    && index.entries.iter().any(|(old, e)| {
                        still_put_off(&e.version, hash)
                            && name_of(old) == name_of(k)
                            && self.local_key(old) == name
                    })
            }
        });
        all
    }

    fn save_put_off(&self, mine: &BTreeMap<String, String>, peer: &str) -> Result<()> {
        let mut all = load_put_off(&self.store, &self.pair.id);
        let before = all.remove(peer).unwrap_or_default();
        if before == *mine {
            return Ok(());
        }
        if !mine.is_empty() {
            all.insert(peer.to_owned(), mine.clone());
        }
        let json = serde_json::to_string(&all).map_err(|e| EngineError::Other(e.to_string()))?;
        Ok(self
            .store
            .lock()
            .set_setting(&put_off_key(&self.pair.id), &json)?)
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
    ///   along and is deleted after the file steps, which can then copy it instead of fetching it.
    ///   That is written down before the rename, so a stop does not turn it into a new file.
    /// - An item changed here, or one the peer never saw, moves along with its content. It is a
    ///   new version under the new name, as if this device had made the rename. It does not
    ///   descend from what the peer has there: the peer may have changed the file as well as
    ///   renamed it, so the usual conflict rule decides and neither content is lost.
    ///
    /// Items inside are renamed before the folder that holds them, so a stop in between leaves
    /// spellings that the next pull recognizes. [`Follow::Later`]: something is not as indexed, or
    /// the disk refused; deletions made until then are recorded, and renames made inside are found
    /// by the next scan.
    async fn follow_rename(
        &self,
        link: &dyn PeerLink,
        index: &mut Index,
        (old, new): (&str, &str),
        peer: &PeerPage<'_>,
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
            if !self.clean(index, k).unwrap_or(false) {
                return Follow::Later;
            }
            let dest = if k == old {
                new.to_owned()
            } else {
                let dir = parent_of(k)
                    .and_then(|p| to.get(p).cloned())
                    .unwrap_or_else(|| format!("{new}{}", &k[old.len()..k.len() - name_of(k).len() - 1]));
                let nk = name_key(&self.lp(k));
                let theirs_here: Vec<&str> = peer
                    .spelled
                    .get(&nk)
                    .filter(|_| spellings[&nk] == 1)
                    .into_iter()
                    .flatten()
                    .copied()
                    .filter(|t| parent_of(t) == Some(&dir))
                    .collect();
                match theirs_here.as_slice() {
                    [one] => (*one).to_owned(),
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
        // Deletions first, deepest first. A folder that still holds something moves along.
        let mut holds: HashSet<&str> = HashSet::new();
        let mut later: HashSet<&str> = HashSet::new();
        let mut holds_later: HashSet<&str> = HashSet::new();
        for (k, e) in moving.iter().rev() {
            let k = k.as_str();
            if dropped.contains(k) && !(e.version.is_dir && holds.contains(k)) {
                let moved_on = e
                    .version
                    .hash
                    .as_deref()
                    .is_some_and(|h| peer.contents.contains(h));
                if moved_on || holds_later.contains(k) {
                    later.insert(k);
                    holds_later.extend(parent_of(k));
                    continue;
                }
                let gone = theirs[k].clone();
                match self.take(link, index, k, &gone, report).await {
                    Ok(()) => {
                        changed.push(k.to_owned());
                        continue;
                    }
                    Err(_) if e.version.is_dir && !self.killed() => {}
                    Err(_) => return Follow::Later,
                }
            }
            dropped.remove(k);
            holds.extend(parent_of(k));
        }
        if !later.is_empty() {
            let from = link.peer().to_string();
            let mut all = self.put_off(index, theirs, &from);
            for (k, e) in moving.iter().filter(|(k, _)| later.contains(k.as_str())) {
                all.insert(to[k.as_str()].clone(), e.version.hash.clone().unwrap_or_default());
            }
            if self.save_put_off(&all, &from).is_err() {
                return Follow::Later;
            }
        }
        let gone_already = |k: &str| dropped.contains(k) && !later.contains(k);
        let mut last = None;
        for (k, _) in moving.iter().rev() {
            if gone_already(k) {
                continue;
            }
            let name = name_of(&to[k.as_str()]);
            let there = parent_of(k).map_or_else(|| name.to_owned(), |p| format!("{p}/{name}"));
            let apply = self.apply_for(index, &[k.as_str()]);
            if self.lp(k) != self.lp(&there)
                && !matches!(apply.rename(&self.lp(k), &self.lp(&there)).await, Ok(true))
            {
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
            let base = index.get(dest).map(|v| v.vv.clone()).unwrap_or_default();
            let (there, gone) = (theirs.get(dest.as_str()), theirs.get(from.as_str()));
            let same = unchanged(from, e);
            let version = match there {
                Some(t) if same && t.same_content(&e.version) => (*t).clone(),
                // Only what the peer changed besides: its version is taken over this one.
                Some(t) if same && !t.deleted => Version {
                    vv: base,
                    ..e.version.clone()
                },
                // Its deletion follows, or the peer's version may be in a page not read yet.
                _ if same && (later.contains(from.as_str()) || peer.truncated) => Version {
                    vv: base,
                    ..e.version.clone()
                },
                _ => Version {
                    vv: base.ticked(index.me),
                    author: index.me,
                    ..e.version.clone()
                },
            };
            let mut seen = e.version.vv.clone();
            if let Some(t) = gone {
                seen.merge(&t.vv);
            }
            let tomb = match gone {
                Some(t) if same => (*t).clone(),
                _ => self.tombstone(index, &e.version, seen.ticked(index.me)),
            };
            record(index, dest, version, e.local_size, e.local_mtime);
            if e.seq == 0 {
                // A rule leaves it out here: told to no one, under either name. The old one goes
                // without a trace; the new one starts over once the rule goes.
                index.set_aside(dest);
                index.entries.remove(from);
            } else {
                record(index, from, tomb, 0, 0);
            }
            self.move_chunks(from, dest);
            changed.extend([from.clone(), dest.clone()]);
        }
        let moved = moving
            .iter()
            .map(|(k, _)| (k.clone(), to[k.as_str()].clone()))
            .collect();
        Follow::Done(moved)
    }

    /// The chunk list of the file at `from` now belongs to `to`.
    fn move_chunks(&self, from: &str, to: &str) {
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
        let _ = self.store.lock().forget_chunks(&self.pair.id, from);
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

    async fn take(
        &self,
        link: &dyn PeerLink,
        index: &mut Index,
        key: &str,
        v: &Version,
        report: &mut PullReport,
    ) -> Result<(), Deferred> {
        if v.deleted && index.get(key).is_none_or(|l| l.deleted) {
            // Nothing here under that key to delete: only its history is recorded. The disk is
            // not looked at, so on a folder that folds names the deletion of a spelling never
            // reaches another spelling's file; a file made here meanwhile is a newer version at
            // the next scan.
            record(index, key, v.clone(), 0, 0);
            return Ok(());
        }
        if !self.clean(index, key).map_err(later)? {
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
            let was_here = exists.is_some();
            match exists {
                Some(d) if d.is_dir => {
                    // Only an empty folder goes; anything left in it keeps it.
                    if !apply.remove_empty_dir(&rel).await.map_err(later)? {
                        return Err(Deferred::Later);
                    }
                }
                Some(_) => {
                    let removed = apply.delete(key, &rel, "DELETED").await.map_err(later)?;
                    if !removed {
                        report.changed_since_planned.push(key.to_owned());
                        return Err(Deferred::Later);
                    }
                }
                None => {}
            }
            apply.before_record().map_err(later)?;
            let _ = self.store.lock().forget_chunks(&self.pair.id, key);
            record(index, key, v.clone(), 0, 0);
            report.taken += 1;
            report.deleted += usize::from(was_here);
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
            record(index, key, v.clone(), 0, 0);
            report.taken += 1;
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
        let list = self.chunk_list(link, key, blake3).await.ok_or(Deferred::Later)?;
        if list.size != v.size {
            return Err(Deferred::Never);
        }
        let staged = self
            .build(link, key, &list, report)
            .await
            .ok_or(Deferred::Later)?;
        if let Some(parent) = parent_of(&rel)
            && let Err(e) = apply.mkdir(parent).await
        {
            let _ = std::fs::remove_file(&staged);
            return Err(later(e));
        }
        if exists.as_ref().is_some_and(|d| d.is_dir) && !apply.remove_empty_dir(&rel).await.map_err(later)? {
            let _ = std::fs::remove_file(&staged);
            return Err(Deferred::Later);
        }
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
        record(index, key, v.clone(), installed.size, installed.mtime_ms);
        report.taken += 1;
        report.received += 1;
        Ok(())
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
        };
        let plan = plan_fetch(list, &source);
        let staged = self.fs.staging_path(&self.lp(key)).ok()?;
        let spool = spool_dir(&staged, &new_id(self.clock.as_ref()));
        // Exclusive: never reuse (or later delete) a folder this pull did not make.
        std::fs::create_dir(&spool).ok()?;
        // Fetch what is not here, checked as it arrives; then assemble without the network. A
        // local chunk that turns out stale is fetched and the assembly runs again.
        let mut wanted: Vec<Hash> = plan.to_fetch().iter().map(|c| c.hash).collect();
        let mut result = None;
        // Several chunks in flight hide the round trip of each request (most of the time on an
        // internet path); fewer for large chunks, so memory stays bounded.
        let in_flight = if list.size <= wasl_chunk::TIER_LIMIT {
            FETCH_AHEAD_SMALL
        } else {
            FETCH_AHEAD_LARGE
        };
        for _ in 0..2 {
            let todo: Vec<Hash> = wanted
                .drain(..)
                .collect::<HashSet<_>>()
                .into_iter()
                .filter(|h| !spool.join(wasl_chunk::to_hex(h)).exists())
                .collect();
            let mut fetches = futures_util::stream::iter(todo)
                .map(|h| async move { (h, link.chunk(self.share, h).await) })
                .buffer_unordered(in_flight);
            while let Some((h, got)) = fetches.next().await {
                let Ok(bytes) = got else {
                    let _ = std::fs::remove_dir_all(&spool);
                    return None;
                };
                if *blake3::hash(&bytes).as_bytes() != h {
                    let _ = std::fs::remove_dir_all(&spool);
                    return None;
                }
                report.bytes_fetched += bytes.len() as u64;
                if std::fs::write(spool.join(wasl_chunk::to_hex(&h)), &bytes).is_err() {
                    let _ = std::fs::remove_dir_all(&spool);
                    return None;
                }
            }
            let (fs, plan2, staged2, spool2) = (self.fs.clone(), plan.clone(), staged.clone(), spool.clone());
            let outcome = tokio::task::spawn_blocking(move || {
                let mut out = io::BufWriter::new(File::create(&staged2)?);
                let stats = wasl_chunk::assemble(
                    &plan2,
                    |at| read_at(fs.as_ref(), at),
                    |h| std::fs::read(spool2.join(wasl_chunk::to_hex(h))),
                    &mut out,
                );
                out.flush()?;
                Ok::<_, io::Error>(stats)
            })
            .await
            .ok()?
            .ok()?;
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
        let _ = std::fs::remove_dir_all(&spool);
        if result.is_none() {
            let _ = std::fs::remove_file(&staged);
        }
        result
    }

    /// Before taking the winner of a conflict: keeps the local (losing) content as a conflict
    /// copy, or bins it.
    async fn resolve(
        &self,
        index: &mut Index,
        key: &str,
        copy_key: Option<&str>,
        changed: &mut Vec<String>,
    ) -> Result<(), Deferred> {
        if !self.clean(index, key).map_err(later)? {
            return Err(Deferred::Later);
        }
        let Some(local) = index.entries.get(key).cloned() else {
            return Ok(());
        };
        let disk = self.fs.stat(&self.lp(key)).map_err(later)?;
        let apply = self.apply_for(index, &[key]);
        match (copy_key, disk) {
            (Some(copy), Some(d)) if !d.is_dir => {
                let copy = self.free_copy_name(index, copy)?;
                let copy = copy.as_str();
                // The copy's name is made here, not the peer's: if the disk refuses it, the peer's
                // item is not at fault, so it waits like any other failed step.
                if !apply
                    .rename(&self.lp(key), &self.lp(copy))
                    .await
                    .map_err(|_| Deferred::Later)?
                {
                    return Err(Deferred::Later);
                }
                // The copy is a new file here, with the losing content. Its vector descends from
                // whatever the index held at that name (an earlier copy's tombstone), so no old
                // deletion of that name can bin it (#141).
                let mut v = local.version.clone();
                v.vv = index
                    .get(copy)
                    .map(|old| old.vv.clone())
                    .unwrap_or_default()
                    .ticked(index.me);
                v.author = index.me;
                record(index, copy, v, local.local_size, local.local_mtime);
                let old_list = {
                    let s = self.store.lock();
                    s.chunked_blake3(&self.pair.id, key)
                        .ok()
                        .flatten()
                        .and_then(|b| s.chunk_list(&self.pair.id, key, &b).ok().flatten())
                };
                if let Some(list) = old_list.and_then(|bytes| ChunkList::from_bytes(&bytes).ok()) {
                    let _ = remember_chunks(&self.store, &self.pair.id, copy, &list);
                }
                let _ = self.store.lock().forget_chunks(&self.pair.id, key);
                // The key is empty now; the index must say so before the winner is taken.
                let mut gone = local.version;
                gone.deleted = true;
                record(index, key, gone, 0, 0);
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
            }
            _ => {}
        }
        Ok(())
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
        let (stem, ext) = match copy.rsplit_once(')') {
            Some((s, e)) => (s, e),
            None => (copy, ""),
        };
        for n in 2..100 {
            let name = format!("{stem} {n}){ext}");
            if !taken(&name)? {
                return Ok(name);
            }
        }
        Err(Deferred::Later)
    }
}

/// What a pull read from the peer, looked up in each way the name rule needs.
struct PeerPage<'a> {
    versions: HashMap<&'a str, &'a Version>,
    /// The live keys by name key.
    spelled: HashMap<String, Vec<&'a str>>,
    /// The hashes of the live files.
    contents: HashSet<&'a str>,
    /// More was left to read: a key that is not here may still exist on the peer.
    truncated: bool,
}

impl<'a> PeerPage<'a> {
    fn new(remote: &'a [(String, Version)], truncated: bool, name_key: impl Fn(&str) -> String) -> Self {
        let mut spelled: HashMap<String, Vec<&str>> = HashMap::new();
        let live = || remote.iter().filter(|(_, v)| !v.deleted);
        for (k, _) in live() {
            spelled.entry(name_key(k)).or_default().push(k);
        }
        PeerPage {
            versions: remote.iter().map(|(k, v)| (k.as_str(), v)).collect(),
            spelled,
            contents: live().filter_map(|(_, v)| v.hash.as_deref()).collect(),
            truncated,
        }
    }
}

/// How following a peer's rename by case or accents ended ([`DeviceSync::follow_rename`]).
enum Follow {
    /// Renamed: each old key with its new one.
    Done(Vec<(String, String)>),
    /// Not now: nothing under the name may be touched in this pull.
    Later,
    /// This folder cannot rename the item in place.
    CannotTell,
}

/// A step not applied: `Later` is read again at the next pull (a local file changed since the
/// scan, the peer was unreachable); `Never` was the peer's mistake and is skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Deferred {
    Later,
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
    format!(
        "These names are the same name, so they don't sync until one is renamed: {}",
        names.join(", ")
    )
}

fn local_entry(rel: &str, v: &Version, size: u64, mtime: i64) -> LocalEntry {
    LocalEntry {
        rel: rel.to_owned(),
        is_dir: v.is_dir,
        size,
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

/// What another device takes from here on its next pull.
fn sent(key: &str, local: LocalEntry, reason: &str) -> Action {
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
        why: None,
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

fn record(index: &mut Index, key: &str, v: Version, local_size: u64, local_mtime: i64) {
    index.record(key, v);
    if let Some(e) = index.entries.get_mut(key) {
        e.local_size = local_size;
        e.local_mtime = local_mtime;
    }
}

fn step_key(s: &Step) -> &str {
    match s {
        Step::Take { key, .. } | Step::Adopt { key, .. } | Step::Conflict { key, .. } => key,
    }
}

/// Adopt, then folders by depth, files, deletions deepest first.
fn step_order(s: &Step) -> (u8, i64, String) {
    let depth = step_key(s).matches('/').count() as i64;
    let key = step_key(s).to_owned();
    match s {
        Step::Adopt { .. } => (0, 0, key),
        Step::Take { version, .. } | Step::Conflict { winner: version, .. } => {
            if version.deleted {
                (3, -depth, key)
            } else if version.is_dir {
                (1, depth, key)
            } else {
                (2, 0, key)
            }
        }
    }
}

/// The deletions a followed rename put off, by the device that made the rename, then by key: the
/// hash of the file, or nothing for a folder.
type PutOff = BTreeMap<String, BTreeMap<String, String>>;

fn put_off_key(pair_id: &str) -> String {
    format!("put_off_deletions:{pair_id}")
}

fn load_put_off(store: &SharedStore, pair_id: &str) -> PutOff {
    let saved = store.lock().setting(&put_off_key(pair_id)).ok().flatten();
    saved
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default()
}

/// Whether `v` is still the item whose deletion was put off, with the content `hash`.
fn still_put_off(v: &Version, hash: &str) -> bool {
    !v.deleted && v.hash.as_deref().unwrap_or("") == hash
}

/// How many live files hold each content in `put_off`.
fn live_copies(index: &Index, put_off: &BTreeMap<String, String>) -> HashMap<String, usize> {
    let mut copies: HashMap<String, usize> = put_off.values().map(|h| (h.clone(), 0)).collect();
    for e in index.entries.values().filter(|e| !e.version.deleted) {
        if let Some(n) = e.version.hash.as_ref().and_then(|h| copies.get_mut(h)) {
            *n += 1;
        }
    }
    copies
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
        e => EngineError::Io(e.to_string()),
    }
}

/// `<staged>.<id>.wasl-part`: next to the staging file, named so scans skip it.
fn spool_dir(staged: &Path, id: &str) -> PathBuf {
    let mut name = staged.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{id}"));
    name.push(wasl_fs::PART_SUFFIX);
    staged.with_file_name(name)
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

/// The local path of an index key on `fs`: each part named as this disk accepts it (see
/// [`NameRules::device`]). A disk that accepts every name a peer's disk did gets the key back.
fn local_path(fs: &dyn LocalFs, key: &str) -> String {
    let rules = NameRules::device(fs.name_rules().windows);
    if !rules.windows {
        return key.to_owned();
    }
    key.split('/')
        .map(|part| to_local_name_with(part, rules))
        .collect::<Vec<_>>()
        .join("/")
}

/// Reads one chunk from a local file.
fn read_at(fs: &dyn LocalFs, at: &ChunkLocation) -> io::Result<Vec<u8>> {
    let readable = fs.readable_path(&local_path(fs, &at.file))?;
    let mut f = File::open(&readable.path)?;
    f.seek(SeekFrom::Start(at.offset))?;
    let mut buf = vec![0u8; at.len as usize];
    f.read_exact(&mut buf)?;
    Ok(buf)
}

/// Chunks of the pair's local files, as the store's chunk table places them.
struct StoreChunks {
    store: SharedStore,
    pair_id: String,
}

impl ChunkSource for StoreChunks {
    fn locate(&self, hash: &Hash) -> Option<ChunkLocation> {
        let rows = self.store.lock().locate_chunks(&self.pair_id, hash).ok()?;
        rows.into_iter().next().map(|r| ChunkLocation {
            file: r.key,
            offset: r.offset,
            len: u32::try_from(r.len).unwrap_or(u32::MAX),
        })
    }
}

/// Opens a pair's local folder.
type OpenFolder = dyn Fn(&Pair) -> Result<Arc<dyn LocalFs>> + Send + Sync;

/// Answers peers for every shared pair of this device.
pub struct DeviceService {
    store: SharedStore,
    local_fs: Arc<OpenFolder>,
    on_notify: Arc<dyn Fn(DeviceId, String, u64) + Send + Sync>,
    /// Where the request being answered came from (`None`: in process, or not known).
    remote: Option<SocketAddr>,
    nets: wasl_net::Nets,
    counts: Arc<FolderCounts>,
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

impl DeviceService {
    /// `local_fs` opens a pair's folder; `on_notify(peer, pair_id, seq)` is called when a peer
    /// says a pair changed (start a pull).
    pub fn new(
        store: SharedStore,
        local_fs: impl Fn(&Pair) -> Result<Arc<dyn LocalFs>> + Send + Sync + 'static,
        on_notify: impl Fn(DeviceId, String, u64) + Send + Sync + 'static,
    ) -> Self {
        Self {
            store,
            local_fs: Arc::new(local_fs),
            on_notify: Arc::new(on_notify),
            remote: None,
            nets: wasl_net::Nets::system(),
            counts: Arc::default(),
        }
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
    /// Tailscale network (security review 2026-10, FR-N11).
    fn pair(&self, share: ShareId, peer: DeviceId) -> PeerResult<Pair> {
        // Asked before the store is locked: it may look at the network interfaces.
        let beyond = self
            .remote
            .is_some_and(|a| self.nets.kind(a.ip()) == wasl_net::NetKind::Public);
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
        if pair.reach == wasl_core::Reach::Lan && beyond {
            return Err(PeerError::NotShared);
        }
        Ok(pair)
    }

    /// [`DeviceService::pair`] for a request for the files themselves: `None` while the pair waits
    /// for its preview. It is still listed and offered then, but nothing of it leaves this device,
    /// also when it has an index from an earlier share. Once the person starts it the hold can stay
    /// a while longer, until a Drive run gets past its plan; this device takes files then, so it
    /// gives them too.
    fn started(&self, share: ShareId, peer: DeviceId) -> PeerResult<Option<Pair>> {
        let pair = self.pair(share, peer)?;
        let waits = pair.status.hold_for_preview && !pair.status.approve_once;
        Ok((!waits).then_some(pair))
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

    /// The pairs that list `peer` by name and would be served to it now (§3.3): their name, and
    /// files and bytes on this device ([`DeviceService::totals`]).
    async fn offers(&self, peer: DeviceId) -> Vec<Offer> {
        let listed = self
            .store
            .lock()
            .shares_offered_to(&peer.to_string())
            .unwrap_or_default();
        let mut out = Vec::new();
        let until = tokio::time::Instant::now() + COUNT_WAIT;
        for (_, share) in listed {
            let Some(share) = ShareId::from_hex(&share) else {
                continue;
            };
            let Ok(pair) = self.pair(share, peer) else {
                continue;
            };
            let (files, bytes) = self.totals(&pair, until).await;
            // The person may have stopped sharing it while it was counted.
            if self.pair(share, peer).is_err() {
                continue;
            }
            out.push(Offer {
                share,
                name: wasl_net::peer::offer_name(&pair.name),
                files,
                bytes,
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
        let Some(pair) = self.started(pair, peer)? else {
            return Ok(IndexPage {
                entries: Vec::new(),
                next_since: since,
                more: false,
            });
        };
        let (rows, more) = self
            .store
            .lock()
            .index_changes_since(&pair.id, since, limit)
            .map_err(|e| PeerError::Remote(e.to_string()))?;
        let mut next_since = rows.last().map_or(since, |(_, _, seq)| *seq);
        // A deletion that waits for this peer is not offered to it: it would take the file back.
        // The others hear of the file, or they would take it for deleted.
        let put_off = load_put_off(&self.store, &pair.id)
            .remove(&peer.to_string())
            .unwrap_or_default();
        if !more {
            // Read on from before the first one kept back, so it is heard of if it stays after all.
            for (k, hash) in &put_off {
                let seq = self
                    .store
                    .lock()
                    .live_index_seq(&pair.id, k, hash)
                    .map_err(|e| PeerError::Remote(e.to_string()))?;
                next_since = seq.map_or(next_since, |seq| next_since.min(seq.saturating_sub(1)));
            }
        }
        Ok(IndexPage {
            entries: rows
                .into_iter()
                .filter(|(k, v, _)| !put_off.get(k).is_some_and(|hash| still_put_off(v, hash)))
                .map(|(k, v, _)| (k, v))
                .collect(),
            next_since,
            more,
        })
    }

    async fn chunk_list(
        &self,
        peer: DeviceId,
        pair: ShareId,
        key: &str,
        blake3: Hash,
    ) -> PeerResult<ChunkList> {
        let pair = self.started(pair, peer)?.ok_or(PeerError::Gone)?;
        let bytes = self
            .store
            .lock()
            .chunk_list(&pair.id, key, &blake3)
            .map_err(|e| PeerError::Remote(e.to_string()))?
            .ok_or(PeerError::Gone)?;
        ChunkList::from_bytes(&bytes).map_err(|_| PeerError::Gone)
    }

    async fn chunk(&self, peer: DeviceId, pair: ShareId, hash: Hash) -> PeerResult<Vec<u8>> {
        let pair = self.started(pair, peer)?.ok_or(PeerError::Gone)?;
        let fs = (self.local_fs)(&pair).map_err(|e| PeerError::Remote(e.to_string()))?;
        let rows = self
            .store
            .lock()
            .locate_chunks(&pair.id, &hash)
            .map_err(|e| PeerError::Remote(e.to_string()))?;
        tokio::task::spawn_blocking(move || {
            for r in rows {
                let at = ChunkLocation {
                    file: r.key,
                    offset: r.offset,
                    len: u32::try_from(r.len).unwrap_or(u32::MAX),
                };
                // The file may have changed since it was chunked: send only what still matches.
                if let Ok(bytes) = read_at(fs.as_ref(), &at)
                    && *blake3::hash(&bytes).as_bytes() == hash
                {
                    return Ok(bytes);
                }
            }
            Err(PeerError::Gone)
        })
        .await
        .map_err(|e| PeerError::Remote(e.to_string()))?
    }

    async fn notify(&self, peer: DeviceId, pair: ShareId, seq: u64) {
        if let Ok(p) = self.pair(pair, peer) {
            (self.on_notify)(peer, p.id, seq);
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
