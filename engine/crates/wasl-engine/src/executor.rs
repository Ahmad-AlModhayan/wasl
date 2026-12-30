//! Applies a plan (port of 1.1.4 `Executor.kt`). Every action that succeeds updates the baseline at
//! once, so an interrupted run resumes without repeating finished work (FR-B3). Folders first,
//! then bookkeeping, then transfers in parallel, then deletions deepest first.

use crate::apply::{Apply, BIN_RETENTION_MS, CHANGED_SINCE_PLANNED, CHANGED_SINCE_PLANNED_MESSAGE};
use crate::error::{EngineError, FILE_GONE, NAME_REFUSED, Result};
use crate::missing::{Answer, Missing};
use crate::own_exports::NOT_IN_PLACE_YET;
use crate::remote::{Named, Remote, RemoteInfo, UploadSpec};
use crate::support::{CancelToken, Clock, Copies, HashCache, Phase, Tracker, new_id};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use tokio::sync::Semaphore;
use wasl_core::identity::name_key;
use wasl_core::names::{conflict_name, numbered_conflict_name};
use wasl_core::paths::{name_of, parent_of};
use wasl_core::{Action, BaselineEntry, LocalEntry, RemoteEntry, SyncMode, SyncPlan};
use wasl_fs::LocalFs;
use wasl_proto::PlanReason;
use wasl_store::{
    BinSide, ConflictRecord, EventLevel, NewBinEntry, OVERWRITTEN, Pair, RunEvent, RunStats, SharedStore,
};

/// Conflict copies of one file within one minute before the rename is left to fail.
const MAX_CONFLICT_COPIES: u32 = 100;

/// `name` in the folder `parent` (`""` for the pair's top folder).
fn child(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_owned()
    } else {
        format!("{parent}/{name}")
    }
}

/// The start of a failed action's message, in words a user reads.
fn failed_to(a: &Action) -> &'static str {
    match a {
        Action::MkdirLocal { .. } => "Couldn't create the folder on the device.",
        Action::MkdirRemote { .. } => "Couldn't create the folder on Drive.",
        Action::Upload { .. } => "Couldn't upload.",
        Action::Download { .. } | Action::Export { .. } => "Couldn't download.",
        Action::DeleteLocal { .. } => "Couldn't move it to the recycle bin on the device.",
        Action::DeleteRemote { .. } => "Couldn't move it to Drive's bin.",
        Action::Conflict { .. } => "Couldn't keep both versions.",
        Action::Adopt { .. } | Action::Forget { .. } | Action::Skip { .. } | Action::RefreshState { .. } => {
            "Couldn't record it."
        }
    }
}

/// A file still being written while it uploaded. Nothing for the user to do.
pub const CHANGED_WHILE_UPLOADING: &str =
    "Changed while it was uploading (still being saved). The next sync uploads the latest version";
/// A file deleted on the device while it uploaded.
pub const DELETED_WHILE_UPLOADING: &str =
    "Deleted on the device while it was uploading. The next sync treats it as deleted";

/// The run's log words a skip by its exact text (`PlanReason::of_text`), so these must stay the same.
#[cfg(test)]
#[test]
fn every_skip_of_a_run_has_its_typed_reason() {
    let flagged = wasl_drive::DriveError::Http {
        code: 403,
        reason: Some("cannotDownloadAbusiveFile".into()),
        message: String::new(),
    };
    let flagged = EngineError::Drive(flagged).user_message();
    for (text, reason) in [
        (CHANGED_WHILE_UPLOADING, PlanReason::ChangedWhileUploading),
        (DELETED_WHILE_UPLOADING, PlanReason::DeletedWhileUploading),
        (CHANGED_SINCE_PLANNED_MESSAGE, PlanReason::ChangedSincePlanned),
        (flagged.as_str(), PlanReason::FlaggedByDrive),
    ] {
        assert_eq!(Some(reason), PlanReason::of_text(text), "{text}");
    }
}

pub(crate) struct Executor {
    pub pair: Pair,
    pub run_id: String,
    pub store: SharedStore,
    pub local: Arc<dyn LocalFs>,
    pub remote: Arc<dyn Remote>,
    /// Canonical key → Drive id; `""` is the pair's Drive folder.
    pub remote_ids: Mutex<HashMap<String, String>>,
    pub hashes: Arc<HashCache>,
    pub copies: Arc<Copies>,
    pub concurrency: usize,
    pub device_name: String,
    /// The first sync with Drive of a folder that syncs with devices already
    /// ([`wasl_store::Store::first_drive_sync`]): the other devices hold the same files.
    pub first_beside_devices: bool,
    pub clock: Arc<dyn Clock>,
    pub tracker: Arc<Tracker>,
    pub cancel: Arc<CancelToken>,
    pub stats: Mutex<RunStats>,
    pub events: Mutex<Vec<RunEvent>>,
    pub fatal: Mutex<Option<EngineError>>,
    /// The first file that failed and why, for the run's one-line result.
    pub first_error: Mutex<Option<String>>,
    /// Local names this plan's downloads write, by their `name_key`. An export moving off one of them
    /// leaves the old file to that download, which bins it as it installs (#139).
    pub incoming: Mutex<HashMap<String, String>>,
    /// The local names that more than one record holds as the deletions begin, by their `name_key`: the
    /// key and the local name of each.
    pub shared_names: Mutex<HashMap<String, Vec<(String, String)>>>,
    /// The old exports whose place a download takes, by the `name_key` of its local name: the key and the
    /// local name of each. Their records go with the download, so one that fails leaves them exports.
    pub old_exports: Mutex<HashMap<String, Vec<(String, String)>>>,
    /// Local names of the old exports that downloads replaced, now in the recycle bin.
    pub replaced: Mutex<Vec<String>>,
    /// What to ask Drive about before it is deleted here.
    pub missing: Missing,
    /// Held while an item that is in several places of the pair is uploaded: an edit made in another
    /// place must see this one on Drive, or it would replace it.
    pub several: tokio::sync::Mutex<()>,
    /// Every change to a local file goes through here.
    pub apply: Apply,
}

impl Executor {
    pub(crate) async fn execute(self: &Arc<Self>, plan: &SyncPlan) {
        let bytes_total = plan.summary.upload_bytes + plan.summary.download_bytes;
        self.tracker.update(|p| {
            p.phase = Phase::Transferring;
            p.total_actions = plan.actions.len() as u64;
            p.bytes_total = bytes_total;
        });

        let sem = Arc::new(Semaphore::new(self.concurrency.clamp(1, 8)));
        // 1. folders, shallow first: one depth at a time, the folders of a depth in parallel (a
        // first sync of 600 folders made 600 calls one after another; perf audit 2026-10-29)
        let mut by_depth: std::collections::BTreeMap<usize, Vec<Action>> = Default::default();
        for a in plan.actions.iter().filter(|a| a.is_mkdir()) {
            by_depth
                .entry(a.key().matches('/').count())
                .or_default()
                .push(a.clone());
        }
        for level in by_depth.into_values() {
            if self.stopped() {
                return self.flush();
            }
            self.run_all(level, &sem).await;
        }
        // 2. bookkeeping
        let with_downloads = match self.find_old_exports(plan) {
            Ok(keys) => keys,
            Err(e) => {
                *self.lock(&self.fatal) = Some(e);
                return self.flush();
            }
        };
        for a in plan.actions.iter().filter(|a| {
            matches!(
                a,
                Action::Adopt { .. }
                    | Action::Forget { .. }
                    | Action::Skip { .. }
                    | Action::RefreshState { .. }
            )
        }) {
            if self.stopped() {
                return self.flush();
            }
            if with_downloads.contains(a.key()) {
                self.done(a, Ok(()));
                continue;
            }
            self.clone().run(a.clone()).await;
        }
        // 3. transfers in parallel
        *self.lock(&self.incoming) = plan
            .actions
            .iter()
            .filter_map(|a| match a {
                Action::Download { local_rel, .. } => Some((name_key(local_rel), local_rel.clone())),
                _ => None,
            })
            .collect();
        let transfers = plan
            .actions
            .iter()
            .filter(|a| {
                matches!(
                    a,
                    Action::Upload { .. }
                        | Action::Download { .. }
                        | Action::Export { .. }
                        | Action::Conflict { .. }
                )
            })
            .cloned()
            .collect();
        self.run_all(transfers, &sem).await;
        if self.stopped() {
            return self.flush();
        }
        // 4. deletions, deepest first, in order
        self.tracker.update(|p| p.phase = Phase::Deleting);
        if let Err(e) = self.find_shared_names(plan) {
            // Without them nothing tells whether a deletion would take another item along.
            *self.lock(&self.fatal) = Some(e);
            return self.flush();
        }
        let mut answers = self.ask_about_missing().await;
        for a in plan.actions.iter().filter(|a| a.is_delete()) {
            if self.stopped() {
                break;
            }
            let Some(asked) = self.missing.asked_for(a.key()) else {
                self.clone().run(a.clone()).await;
                continue;
            };
            match answers.get_mut(asked) {
                Some(Answer::Gone) => self.clone().run(a.clone()).await,
                Some(Answer::Failed(e)) => self.done(a, e.take().map_or(Ok(()), Err)),
                // Nothing happened to it: the next sync looks again.
                Some(Answer::Still) | None => self.done(a, Ok(())),
            }
        }
        self.flush();
    }

    /// Runs `actions` in parallel, at most the pair's concurrency at once, and waits for them all.
    async fn run_all(self: &Arc<Self>, actions: Vec<Action>, sem: &Arc<Semaphore>) {
        let mut tasks = tokio::task::JoinSet::new();
        for a in actions {
            let me = self.clone();
            let sem = sem.clone();
            tasks.spawn(async move {
                let Ok(_permit) = sem.acquire_owned().await else {
                    return;
                };
                if !me.stopped() {
                    me.run(a).await;
                }
            });
        }
        while tasks.join_next().await.is_some() {}
    }

    fn stopped(&self) -> bool {
        self.cancel.is_cancelled() || self.apply.killed() || self.lock(&self.fatal).is_some()
    }

    pub(crate) fn lock<'a, T>(&self, m: &'a Mutex<T>) -> std::sync::MutexGuard<'a, T> {
        m.lock().unwrap_or_else(|p| p.into_inner())
    }

    async fn run(self: Arc<Self>, a: Action) {
        let result = tokio::select! {
            r = self.handle(&a) => r,
            _ = self.cancel.cancelled() => Err(EngineError::Cancelled),
        };
        let result = match result {
            Err(EngineError::Vanished(m)) => match self.fs(|fs| Ok(crate::support::root_gone(fs))).await {
                Ok(Some(e)) => Err(EngineError::from(e)),
                _ => Err(EngineError::Vanished(m)),
            },
            r => r,
        };
        self.done(&a, result);
    }

    /// Counts and logs how one action ended.
    fn done(&self, a: &Action, result: Result<()>) {
        if let Err(EngineError::Vanished(message)) = &result {
            // Moved or deleted on the device since the scan: the next sync sees what is there.
            self.lock(&self.stats).skipped += 1;
            self.event(EventLevel::Warn, FILE_GONE, Some(a.key()), message, None, 0);
        } else if let Err(e) = &result
            && e.is_flagged_by_drive()
        {
            // Someone else's file Drive will not serve: nothing a retry or the user here can change,
            // so it is skipped with the reason instead of failing every run.
            self.lock(&self.stats).skipped += 1;
            self.event(
                EventLevel::Warn,
                "SKIP",
                Some(a.key()),
                &e.user_message(),
                Some(e.to_string()),
                0,
            );
        } else if let Err(e) = result
            && !matches!(e, EngineError::Cancelled)
        {
            self.lock(&self.stats).errors += 1;
            let message = format!("{} {}", failed_to(a), e.user_message());
            self.lock(&self.first_error)
                .get_or_insert_with(|| format!("{}: {message}", name_of(a.key())));
            let code = if matches!(e, EngineError::NameRefused(_)) {
                NAME_REFUSED
            } else {
                "ERROR"
            };
            self.event(
                EventLevel::Error,
                code,
                Some(a.key()),
                &message,
                Some(e.to_string()),
                0,
            );
            if e.is_fatal() {
                *self.lock(&self.fatal) = Some(e);
            }
        }
        let errors = u64::from(self.lock(&self.stats).errors);
        self.tracker.update(|p| {
            p.done_actions += 1;
            p.errors = errors;
        });
        if self.lock(&self.events).len() >= 20 {
            self.flush();
        }
    }

    async fn handle(&self, a: &Action) -> Result<()> {
        match a {
            Action::MkdirLocal { key, local_rel } => self.mkdir_local(key, local_rel).await,
            Action::MkdirRemote {
                key,
                parent_key,
                name,
            } => self.mkdir_remote(key, parent_key, name).await,
            Action::Upload {
                key,
                local,
                existing_remote_id,
                parent_key,
                name,
                reason,
                ..
            } => {
                self.upload(
                    key,
                    local,
                    existing_remote_id.as_deref(),
                    parent_key,
                    name,
                    reason,
                )
                .await
            }
            Action::Download {
                key,
                remote,
                local_rel,
                reason,
                ..
            } => self.download(key, remote, local_rel, reason).await,
            Action::Export {
                key,
                remote,
                local_rel,
                mime,
                ..
            } => self.export(key, remote, local_rel, mime).await,
            Action::DeleteLocal {
                key,
                local_rel,
                is_dir,
                reason,
                ..
            } => self.delete_local(key, local_rel, *is_dir, reason).await,
            Action::DeleteRemote {
                key,
                remote_id,
                is_dir,
                reason,
                ..
            } => self.delete_remote(key, remote_id, *is_dir, reason).await,
            Action::Conflict {
                key,
                local,
                remote,
                local_rel,
                parent_key,
            } => self.conflict(key, local, remote, local_rel, parent_key).await,
            Action::Adopt {
                key,
                local,
                remote,
                local_rel,
            } => self.adopt(key, local, remote, local_rel).await,
            Action::Forget { key } => Ok(self.store.lock().remove_baseline(&self.pair.id, key)?),
            Action::Skip {
                key, reason, warn, ..
            } => {
                self.lock(&self.stats).skipped += 1;
                let level = if *warn { EventLevel::Warn } else { EventLevel::Info };
                self.event(level, "SKIP", Some(key), reason, None, 0);
                Ok(())
            }
            Action::RefreshState {
                key,
                local,
                remote,
                local_rel,
                export_mime,
            } => {
                self.refresh(
                    key,
                    local.as_ref(),
                    remote.as_ref(),
                    local_rel,
                    export_mime.as_deref(),
                )
                .await
            }
        }
    }

    // ------------------------------------------------------------------ helpers

    /// Runs a blocking file-system call off the async threads.
    async fn fs<T: Send + 'static>(
        &self,
        f: impl FnOnce(&dyn LocalFs) -> std::io::Result<T> + Send + 'static,
    ) -> Result<T> {
        let fs = self.local.clone();
        Ok(tokio::task::spawn_blocking(move || f(fs.as_ref()))
            .await
            .map_err(|e| EngineError::Other(e.to_string()))??)
    }

    /// [`Executor::fs`] on a path made from a Drive name: a path the disk refuses is a
    /// [`EngineError::NameRefused`], reported as `NAME_REFUSED`.
    async fn fs_named<T: Send + 'static>(
        &self,
        f: impl FnOnce(&dyn LocalFs) -> std::io::Result<T> + Send + 'static,
    ) -> Result<T> {
        let fs = self.local.clone();
        tokio::task::spawn_blocking(move || f(fs.as_ref()))
            .await
            .map_err(|e| EngineError::Other(e.to_string()))?
            .map_err(EngineError::from_name_io)
    }

    pub(crate) fn remote_id(&self, key: &str) -> Option<String> {
        self.lock(&self.remote_ids).get(key).cloned()
    }

    fn put_baseline(&self, e: &BaselineEntry) -> Result<()> {
        Ok(self.store.lock().put_baseline(&self.pair.id, e)?)
    }

    fn event(
        &self,
        level: EventLevel,
        action: &str,
        key: Option<&str>,
        message: &str,
        detail: Option<String>,
        bytes: u64,
    ) {
        self.lock(&self.events).push(RunEvent {
            at: self.clock.now_ms(),
            level,
            action: action.to_owned(),
            key: key.map(str::to_owned),
            message: message.to_owned(),
            detail,
            bytes,
            words: None,
            from_device: None,
            moved_from: None,
        });
    }

    pub(crate) fn flush(&self) {
        let events = std::mem::take(&mut *self.lock(&self.events));
        if !events.is_empty() {
            // History is best effort: a full disk must not turn a finished transfer into a failure.
            let _ = self.store.lock().append_events(&self.run_id, &events);
        }
    }

    /// Counts a transfer's bytes toward the run's progress, at most `size` (the file's own size):
    /// a vault remote reports its padded, encrypted bytes, which would push the total past 100%.
    fn progress_fn(&self, size: u64) -> impl Fn(u64) + Send + Sync + '_ {
        let last = std::sync::atomic::AtomicU64::new(0);
        move |done: u64| {
            let done = done.min(size);
            let prev = last.swap(done, std::sync::atomic::Ordering::Relaxed);
            let delta = done.saturating_sub(prev);
            // A transfer that reports no new bytes is not progress: the watchdog must still see it stall.
            if delta > 0 {
                self.tracker.update(|p| p.bytes_done += delta);
            }
        }
    }

    // ------------------------------------------------------------------ handlers

    async fn mkdir_local(&self, key: &str, local_rel: &str) -> Result<()> {
        self.apply.mkdir(local_rel).await?;
        let rel = local_rel.to_owned();
        let st = self.fs_named(move |fs| fs.stat(&rel)).await?;
        let mut e = folder_entry(key, local_rel);
        e.local_mtime = st.map_or(0, |s| s.mtime_ms);
        e.remote_id = self.remote_id(key);
        self.put_baseline(&e)?;
        self.lock(&self.stats).folders += 1;
        self.event(
            EventLevel::Info,
            "MKDIR",
            Some(key),
            "Created folder on device",
            None,
            0,
        );
        Ok(())
    }

    async fn mkdir_remote(&self, key: &str, parent_key: &str, name: &str) -> Result<()> {
        let parent = self
            .remote_id(parent_key)
            .ok_or_else(|| EngineError::NotFound(format!("parent folder for {key} is missing on Drive")))?;
        let info = match self.first_named(&parent, name, None, |n| n.is_dir).await? {
            Some(there) => there,
            None => {
                let made = self.remote.create_folder(&parent, name).await?;
                match self
                    .first_named(&parent, name, Some(&made.id), |n| n.is_dir)
                    .await?
                {
                    // Another device made it a moment earlier: that one is used by all. The one made
                    // here goes, unless a device put something in it already.
                    Some(first) if first.id != made.id => {
                        self.bin_if_empty(&made.id).await?;
                        first
                    }
                    _ => {
                        self.lock(&self.stats).folders += 1;
                        made
                    }
                }
            }
        };
        self.lock(&self.remote_ids)
            .insert(key.to_owned(), info.id.clone());
        let local_rel = self
            .store
            .lock()
            .baseline_entry(&self.pair.id, key)?
            .map_or_else(|| key.to_owned(), |b| b.local_rel);
        let mut e = folder_entry(key, &local_rel);
        e.remote_id = Some(info.id);
        e.remote_mtime = Some(info.mtime);
        self.put_baseline(&e)?;
        self.event(
            EventLevel::Info,
            "MKDIR",
            Some(key),
            "Created folder on Drive",
            None,
            0,
        );
        Ok(())
    }

    /// Records what an upload left on Drive as Wasl's own copy, with the device side unknown, so
    /// the next sync replaces it with the device file (or treats that as deleted) instead of
    /// keeping both as a conflict.
    fn record_own_upload(&self, key: &str, local_rel: &str, info: &RemoteInfo) -> Result<()> {
        self.lock(&self.remote_ids)
            .insert(key.to_owned(), info.id.clone());
        self.put_baseline(&BaselineEntry {
            key: key.to_owned(),
            local_rel: local_rel.to_owned(),
            is_dir: false,
            local_size: 0,
            local_mtime: 0,
            local_hash: None,
            remote_id: Some(info.id.clone()),
            remote_md5: info.md5.clone(),
            remote_size: info.size,
            remote_mtime: Some(info.mtime),
            remote_version: info.version,
            export_mime: None,
        })
    }

    async fn upload(
        &self,
        key: &str,
        local: &LocalEntry,
        existing: Option<&str>,
        parent_key: &str,
        name: &str,
        reason: &str,
    ) -> Result<()> {
        let parent = self
            .remote_id(parent_key)
            .ok_or_else(|| EngineError::NotFound(format!("parent folder for {key} is missing on Drive")))?;
        // `copy`: what was hashed, where the file could only be read through a copy (#127).
        let (hash, mut copy) = match self.copies.take(local) {
            Some((hash, copy)) => (hash, Some(copy)),
            None => self
                .hashes
                .hash_to_send(&self.local, local)
                .await
                .map_err(EngineError::file_read)?,
        };
        let _one_at_a_time = match existing {
            Some(id) if self.missing.in_several(id) => Some(self.several.lock().await),
            _ => None,
        };
        if let Some(id) = existing
            && self.replaced_on_drive(key, id, &hash.md5).await?
        {
            self.lock(&self.stats).skipped += 1;
            self.event(
                EventLevel::Warn,
                "SKIP",
                Some(key),
                PlanReason::ChangedOnDriveDuringSync.text(),
                None,
                0,
            );
            return Ok(());
        }
        // A pair that removes what it uploaded has more to do with the file than record it.
        if existing.is_none() && self.pair.method != SyncMode::UploadThenDelete {
            // Only stored files: a Google document or a shortcut with this title is another item.
            let file = |n: &Named| !n.is_dir && n.info.md5.is_some();
            let there = self.same_named(&parent, name, None, file).await?;
            if let Some(same) = there.iter().find(|n| is_content(&n.info, &hash.md5)) {
                // Another device of this folder uploaded this very file since Drive was listed.
                return self.record_uploaded(key, local, &hash.md5, &same.info);
            }
            if !there.is_empty() {
                // Or another version of it: the next sync, listing it, keeps both.
                self.lock(&self.stats).skipped += 1;
                self.event(
                    EventLevel::Warn,
                    "SKIP",
                    Some(key),
                    PlanReason::ChangedOnDriveDuringSync.text(),
                    None,
                    0,
                );
                return Ok(());
            }
        }
        self.tracker.update(|p| p.current_file = Some(local.rel.clone()));
        let mut hash = hash;
        let mut fresh = None;
        let mut replace = existing.map(str::to_owned);
        let mut attempt = 0;
        let info = loop {
            attempt += 1;
            let (entry, hashed) = (fresh.as_ref().unwrap_or(local).clone(), copy.take());
            let (readable, copied) = self
                .fs(move |fs| Ok(crate::support::source_to_send(fs, &entry, hashed)))
                .await?
                .map_err(EngineError::file_read)?;
            if let Some((read, h)) = copied {
                hash = h;
                fresh = Some(read);
            }
            let session_key = format!("{}|{}|{}", self.pair.id, key, hash.md5);
            let progress = self.progress_fn(hash.size);
            let info = self
                .remote
                .upload(
                    UploadSpec {
                        src: &readable.path,
                        name,
                        parent_id: &parent,
                        existing_id: replace.as_deref(),
                        mtime_ms: fresh.as_ref().unwrap_or(local).mtime,
                        // A second attempt starts over: the first one's session finished.
                        size: Some(hash.size),
                        session_key: (attempt == 1).then_some(session_key.as_str()),
                    },
                    &progress,
                )
                .await?;
            copy = readable.copied.then_some(readable);
            let Some(md5) = info.md5.clone().filter(|_| self.remote.plaintext_hashes()) else {
                break info;
            };
            if md5.eq_ignore_ascii_case(&hash.md5) {
                break info;
            }
            // The bytes of a copy are known: they are the ones hashed.
            let sent = copy.is_some().then(|| hash.clone());
            // Drive has other bytes than the ones hashed. Read the file again to tell why
            // (seen on a phone, 2026-10-29: two .xlsx files stopped the run with nothing the user could do).
            let rel = local.rel.clone();
            let (now, h) = self
                .fs(move |fs| match fs.stat(&rel)? {
                    Some(now) => {
                        let hash = sent.map_or_else(|| crate::support::read_hash(fs, &rel), Ok)?;
                        Ok((Some(now), Some(hash)))
                    }
                    None => Ok((None, None)),
                })
                .await?;
            match (now, h) {
                // Saved again just before the upload read it: Drive has exactly what the device has.
                (Some(now), Some(h)) if md5.eq_ignore_ascii_case(&h.md5) => {
                    fresh = Some(LocalEntry {
                        rel: local.rel.clone(),
                        is_dir: false,
                        size: now.size,
                        mtime: now.mtime_ms,
                    });
                    hash = h;
                    break info;
                }
                // The device file is unchanged, so Drive received it damaged: send it again, over
                // the damaged copy.
                (Some(_), Some(h)) if h.md5.eq_ignore_ascii_case(&hash.md5) => {
                    if attempt < 2 {
                        replace = Some(info.id.clone());
                        continue;
                    }
                    self.record_own_upload(key, &local.rel, &info)?;
                    return Err(EngineError::Integrity(format!(
                        "Drive received it damaged twice (Drive has md5 {md5}, the file is {}). The next sync uploads it again",
                        hash.md5
                    )));
                }
                // Deleted since: the next sync sees it gone and treats it as deleted.
                (None, _) => {
                    self.record_own_upload(key, &local.rel, &info)?;
                    self.lock(&self.stats).skipped += 1;
                    self.event(
                        EventLevel::Warn,
                        "SKIP",
                        Some(key),
                        DELETED_WHILE_UPLOADING,
                        None,
                        0,
                    );
                    return Ok(());
                }
                // Still being written: the next sync uploads the finished file over Wasl's copy.
                _ => {
                    self.record_own_upload(key, &local.rel, &info)?;
                    self.lock(&self.stats).skipped += 1;
                    self.event(
                        EventLevel::Warn,
                        "SKIP",
                        Some(key),
                        CHANGED_WHILE_UPLOADING,
                        None,
                        0,
                    );
                    return Ok(());
                }
            }
        };
        drop(copy);
        let local = fresh.as_ref().unwrap_or(local);
        let info = match existing {
            None => self.keep_one_of(&parent, name, &hash.md5, info).await?,
            Some(_) => info,
        };
        self.record_uploaded(key, local, &hash.md5, &info)?;
        {
            let mut s = self.lock(&self.stats);
            s.uploaded += 1;
            s.bytes_up += hash.size;
        }
        self.event(
            EventLevel::Info,
            "UPLOAD",
            Some(key),
            &format!("Uploaded ({reason})"),
            Some(format!("md5:{}", hash.md5)),
            hash.size,
        );

        if self.pair.method == SyncMode::UploadThenDelete {
            // Only the version that was uploaded may go. A file edited during the upload stays, and
            // the next run uploads the new version.
            if !self
                .apply
                .remove_uploaded(&local.rel, local.size, local.mtime)
                .await?
            {
                self.event(
                    EventLevel::Warn,
                    "SKIP",
                    Some(key),
                    PlanReason::KeptChangedWhileUploading.text(),
                    None,
                    0,
                );
                return Ok(());
            }
            self.apply.before_record()?;
            self.store.lock().remove_baseline(&self.pair.id, key)?;
            self.event(
                EventLevel::Info,
                "DELETE_LOCAL",
                Some(key),
                "Removed from the device after upload",
                None,
                0,
            );
        }
        Ok(())
    }

    /// Records that the device file and the Drive file hold the same content.
    fn record_uploaded(&self, key: &str, local: &LocalEntry, md5: &str, info: &RemoteInfo) -> Result<()> {
        self.lock(&self.remote_ids)
            .insert(key.to_owned(), info.id.clone());
        self.put_baseline(&BaselineEntry {
            key: key.to_owned(),
            local_rel: local.rel.clone(),
            is_dir: false,
            local_size: local.size,
            local_mtime: local.mtime,
            local_hash: Some(md5.to_owned()),
            remote_id: Some(info.id.clone()),
            remote_md5: info.md5.clone(),
            remote_size: info.size,
            remote_mtime: Some(info.mtime),
            remote_version: info.version,
            export_mime: None,
        })
    }

    /// The items called `name` in `parent` that `want` picks, the one made first in front, while a
    /// pair that syncs with devices has its first sync with Drive: its other devices hold the same
    /// files and may put them on Drive at the same moment, after this run listed it. Drive lets two
    /// items in one folder have the same name, so without this look both would stay. No other run
    /// asks. Each is read again before it is relied on, except `mine`, just made here.
    async fn same_named(
        &self,
        parent: &str,
        name: &str,
        mine: Option<&str>,
        want: impl Fn(&Named) -> bool,
    ) -> Result<Vec<Named>> {
        if !self.first_beside_devices || !self.remote.plaintext_hashes() {
            return Ok(Vec::new());
        }
        let drive_id = self.pair.drive_id.as_deref();
        let mut found = Vec::new();
        for mut n in self.remote.named(parent, name, drive_id).await? {
            if !want(&n) {
                continue;
            }
            if mine != Some(n.info.id.as_str()) {
                match self.remote.take_in(parent, &n.info.id).await? {
                    Some(now) if now.name == name => n.info = now,
                    _ => continue,
                }
            }
            if want(&n) {
                found.push(n);
            }
        }
        found.sort_by(|a, b| a.made().cmp(&b.made()));
        Ok(found)
    }

    /// Moves a folder made here to Drive's bin if nothing is in it. Drive has no "only if empty", so
    /// it is looked at again afterwards: what another device put in it in that moment is not lost
    /// with it.
    async fn bin_if_empty(&self, id: &str) -> Result<()> {
        let drive_id = self.pair.drive_id.as_deref();
        if self.remote.is_empty_folder(id, drive_id).await? {
            self.remote.trash(id).await?;
            if !self.remote.is_empty_folder(id, drive_id).await? {
                self.remote.untrash(id).await?;
            }
        }
        Ok(())
    }

    async fn first_named(
        &self,
        parent: &str,
        name: &str,
        mine: Option<&str>,
        want: impl Fn(&Named) -> bool,
    ) -> Result<Option<RemoteInfo>> {
        let found = self.same_named(parent, name, mine, want).await?;
        Ok(found.into_iter().next().map(|n| n.info))
    }

    /// After a new file was uploaded: where another device uploaded the same content under the same
    /// name meanwhile, the copy made first stays and the others go to Drive's bin. Every device
    /// picks the same one, so the one that stays is never binned. Only a copy that still has this
    /// content goes: each is read again, by its ID, right before.
    async fn keep_one_of(&self, parent: &str, name: &str, md5: &str, mine: RemoteInfo) -> Result<RemoteInfo> {
        let mut found = self
            .same_named(parent, name, Some(&mine.id), |n| {
                !n.is_dir && is_content(&n.info, md5)
            })
            .await?
            .into_iter()
            .map(|n| n.info);
        let Some(first) = found.next() else {
            return Ok(mine);
        };
        for extra in found {
            match self.remote.take_in(parent, &extra.id).await? {
                Some(now) if now.name == name && is_content(&now, md5) => {}
                _ => continue,
            }
            match self.remote.trash(&extra.id).await {
                // The other device was quicker.
                Ok(()) | Err(wasl_drive::DriveError::NotFound(_)) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(first)
    }

    /// True when the Drive file an upload would replace is no longer the version last synced, and
    /// not this content either: another device uploaded it after the listing this plan was made
    /// from (Drive's change list reports uploads seconds late). Replacing it would lose that
    /// version; the next sync, listing it, keeps both.
    async fn replaced_on_drive(&self, key: &str, id: &str, local_md5: &str) -> Result<bool> {
        if !self.remote.plaintext_hashes() {
            return Ok(false);
        }
        let Some(synced) = self
            .store
            .lock()
            .baseline_entry(&self.pair.id, key)?
            .and_then(|b| b.remote_md5)
        else {
            return Ok(false);
        };
        let Some(now) = self.remote.current(id).await? else {
            return Ok(false);
        };
        Ok(now
            .md5
            .is_some_and(|m| !m.eq_ignore_ascii_case(&synced) && !m.eq_ignore_ascii_case(local_md5)))
    }

    async fn download(&self, key: &str, remote: &RemoteEntry, local_rel: &str, reason: &str) -> Result<()> {
        self.apply.check_name(local_rel)?;
        let rel = local_rel.to_owned();
        let staging = self.fs_named(move |fs| fs.staging_path(&rel)).await?;
        self.tracker
            .update(|p| p.current_file = Some(local_rel.to_owned()));
        let progress = self.progress_fn(remote.size.unwrap_or(u64::MAX));
        let mut attempt = 0;
        let hash = loop {
            attempt += 1;
            self.remote.download(remote, &staging, &progress).await?;
            let staged = staging.clone();
            let hash = tokio::task::spawn_blocking(move || {
                std::fs::File::open(&staged).and_then(wasl_fs::hash_reader)
            })
            .await
            .map_err(|e| EngineError::Other(e.to_string()))??;
            let Some(md5) = remote.md5.as_ref().filter(|_| self.remote.plaintext_hashes()) else {
                break hash;
            };
            if md5.eq_ignore_ascii_case(&hash.md5) {
                break hash;
            }
            let _ = std::fs::remove_file(&staging);
            // Changed on Drive since it was listed: the next sync sees the new version and gets it.
            let now = self.remote.current(&remote.id).await?;
            if now.is_none_or(|n| n.md5.as_deref().is_none_or(|m| !m.eq_ignore_ascii_case(md5))) {
                self.lock(&self.stats).skipped += 1;
                self.event(
                    EventLevel::Warn,
                    "SKIP",
                    Some(key),
                    PlanReason::ChangedWhileDownloading.text(),
                    None,
                    0,
                );
                return Ok(());
            }
            // Same file on Drive, damaged on the way: fetch it once more.
            if attempt >= 2 {
                return Err(EngineError::Integrity(format!(
                    "The download arrived damaged twice (it hashes to {}, Drive says {md5}). The next sync tries again",
                    hash.md5
                )));
            }
        };
        let mtime = self.pair.preserve_mtime.then_some(remote.mtime);
        let binned_as = if reason.starts_with("conflict:") {
            "CONFLICT"
        } else {
            self.replaced_as(key, local_rel).await?
        };
        let old = self.lock(&self.old_exports).get(&name_key(local_rel)).cloned();
        let old = old.unwrap_or_default();
        let mut there = false;
        if !old.is_empty() {
            let rel = local_rel.to_owned();
            there = self.fs(move |fs| fs.stat(&rel)).await?.is_some();
        }
        let Some(installed) = self
            .apply
            .install(staging, key, local_rel, mtime, binned_as)
            .await?
        else {
            return self.changed_since_planned(key);
        };
        self.apply.before_record()?;
        let row = BaselineEntry {
            key: key.to_owned(),
            local_rel: local_rel.to_owned(),
            is_dir: false,
            local_size: installed.size,
            local_mtime: installed.mtime_ms,
            local_hash: Some(hash.md5),
            remote_id: Some(remote.id.clone()),
            remote_md5: remote.md5.clone(),
            remote_size: remote.size,
            remote_mtime: Some(remote.mtime),
            remote_version: remote.version,
            export_mime: None,
        };
        let (keys, names): (Vec<String>, Vec<String>) = old.into_iter().unzip();
        self.store.lock().put_baseline_over(&self.pair.id, &row, &keys)?;
        if there {
            // Several exports can share one file.
            self.lock(&self.replaced).extend(names.into_iter().take(1));
        }
        {
            let mut s = self.lock(&self.stats);
            s.downloaded += 1;
            s.bytes_down += installed.size;
        }
        self.event(
            EventLevel::Info,
            "DOWNLOAD",
            Some(key),
            &format!("Downloaded ({reason})"),
            None,
            installed.size,
        );
        if self.remote.flagged_by_remote(&remote.id) {
            self.event(
                EventLevel::Warn,
                "INFO",
                Some(key),
                "Google Drive flagged this file as malware or spam. It is yours, so Wasl \
                 downloaded it anyway; Drive's scan is often wrong about code and config files.",
                None,
                0,
            );
        }

        if self.pair.method == SyncMode::DownloadThenDelete {
            // Drive's bin first, then the row: a stop between the two leaves a tracked file whose
            // Drive side is gone, which the planner forgets in this mode (nothing is lost and the
            // Drive copy is already in its bin).
            self.remote.trash(&remote.id).await?;
            self.apply.after_remote_trash()?;
            self.store.lock().remove_baseline(&self.pair.id, key)?;
            self.apply.after_row_removed()?;
            self.event(
                EventLevel::Info,
                "DELETE_REMOTE",
                Some(key),
                "Moved to Drive's bin after download (move mode)",
                None,
                0,
            );
        }
        Ok(())
    }

    /// Whether this pair never sends a file from here to Drive nor puts Drive's version back.
    fn only_downloads(&self) -> bool {
        matches!(
            self.pair.method,
            SyncMode::DownloadOnly | SyncMode::DownloadThenDelete
        )
    }

    /// The bin reason of the file at `local_rel`, about to be replaced: [`OVERWRITTEN`] while it is
    /// what the last sync left there, else `CONFLICT`. An edit that was never synced (a pair that
    /// only mirrors Drive replaces those, and so does exporting a Google file again) exists
    /// nowhere else, so like an edit that lost a conflict it stays until its retention time.
    async fn replaced_as(&self, key: &str, local_rel: &str) -> Result<&'static str> {
        const ONLY_HERE: &str = "CONFLICT";
        let rel = local_rel.to_owned();
        let Some(now) = self.fs(move |fs| fs.stat(&rel)).await?.filter(|s| !s.is_dir) else {
            return Ok(OVERWRITTEN);
        };
        let synced = self.store.lock().baseline_entry(&self.pair.id, key)?;
        let Some(b) = synced.filter(|b| b.local_rel == local_rel && b.local_size == now.size) else {
            return Ok(ONLY_HERE);
        };
        // Rows of pairs that only download, written before those kept what was synced, may hold the
        // edit instead. Its content is not Drive's (the pair may have another method by now); in a
        // vault, where the two can't be compared, its time is not the one a download sets.
        let recorded_edit = if self.remote.plaintext_hashes() {
            matches!((&b.local_hash, &b.remote_md5), (Some(l), Some(r)) if !l.eq_ignore_ascii_case(r))
        } else {
            self.only_downloads() && b.remote_mtime != Some(b.local_mtime)
        };
        if recorded_edit {
            return Ok(ONLY_HERE);
        }
        if b.local_mtime == now.mtime_ms {
            return Ok(OVERWRITTEN);
        }
        let Some(synced) = b.local_hash else {
            return Ok(ONLY_HERE);
        };
        let rel = local_rel.to_owned();
        let hash = self.fs(move |fs| crate::support::read_hash(fs, &rel)).await?;
        Ok(if hash.md5.eq_ignore_ascii_case(&synced) {
            OVERWRITTEN
        } else {
            ONLY_HERE
        })
    }

    /// A file the plan meant to replace or remove was left alone because it changed since.
    fn changed_since_planned(&self, key: &str) -> Result<()> {
        self.lock(&self.stats).skipped += 1;
        self.event(
            EventLevel::Warn,
            CHANGED_SINCE_PLANNED,
            Some(key),
            CHANGED_SINCE_PLANNED_MESSAGE,
            None,
            0,
        );
        Ok(())
    }

    async fn export(&self, key: &str, remote: &RemoteEntry, local_rel: &str, mime: &str) -> Result<()> {
        self.apply.check_name(local_rel)?;
        let rel = local_rel.to_owned();
        let staging = self.fs_named(move |fs| fs.staging_path(&rel)).await?;
        self.tracker
            .update(|p| p.current_file = Some(local_rel.to_owned()));
        let progress = self.progress_fn(u64::MAX);
        self.remote.export(remote, mime, &staging, &progress).await?;
        let staged = staging.clone();
        let hash =
            tokio::task::spawn_blocking(move || std::fs::File::open(&staged).and_then(wasl_fs::hash_reader))
                .await
                .map_err(|e| EngineError::Other(e.to_string()))??;
        // A previous export under another name (the format changed, or a real file took the name)
        // goes to the bin only while it is still that export: another item holds none of its name,
        // and the file there has the size and time the export left (#139). Anything else is a real
        // file, maybe the same file in another case, or one downloaded a moment ago. Where case makes
        // two files, an edited export under the old spelling of the same name goes there too.
        let prev = self.store.lock().baseline_entry(&self.pair.id, key)?;
        if let Some(p) = &prev
            && p.export_mime.is_some()
            && p.local_rel != local_rel
        {
            let mut others = self
                .store
                .lock()
                .local_rels_of_others(&self.pair.id, &p.local_rel, key)?;
            others.extend(self.lock(&self.incoming).get(&name_key(&p.local_rel)).cloned());
            let (rel, new) = (p.local_rel.clone(), local_rel.to_owned());
            let (on_disk, held, respelled) = self
                .fs(move |fs| {
                    let held = others.iter().any(|o| !two_files(fs, &rel, o));
                    let respelled = name_key(&rel) == name_key(&new) && two_files(fs, &rel, &new);
                    Ok((fs.stat(&rel)?, held, respelled))
                })
                .await?;
            match on_disk {
                Some(st)
                    if !held && !st.is_dir && st.size == p.local_size && st.mtime_ms == p.local_mtime =>
                {
                    // Trimmed by the install below, once the new export is in place.
                    self.apply.bin_untrimmed(key, &p.local_rel, OVERWRITTEN).await?;
                }
                Some(st) if !held && !st.is_dir && respelled => {
                    if !self.apply.as_planned(&p.local_rel).await? {
                        let _ = std::fs::remove_file(&staging);
                        return self.changed_since_planned(key);
                    }
                    let reason = self.replaced_as(key, &p.local_rel).await?;
                    self.apply.bin_untrimmed(key, &p.local_rel, reason).await?;
                }
                Some(_) => self.event(
                    EventLevel::Info,
                    "EXPORT",
                    Some(key),
                    &format!(
                        "Left '{}' in place: it is no longer this Google file's export",
                        p.local_rel
                    ),
                    None,
                    0,
                ),
                None => {}
            }
        }
        let binned_as = self.replaced_as(key, local_rel).await?;
        let mtime = self.pair.preserve_mtime.then_some(remote.mtime);
        let mut row = BaselineEntry {
            key: key.to_owned(),
            local_rel: local_rel.to_owned(),
            is_dir: false,
            local_size: hash.size,
            local_mtime: NOT_IN_PLACE_YET,
            local_hash: Some(hash.md5),
            remote_id: Some(remote.id.clone()),
            remote_md5: None,
            remote_size: remote.size,
            remote_mtime: Some(remote.mtime),
            remote_version: remote.version,
            export_mime: Some(mime.to_owned()),
        };
        // The name and the content are recorded before the file takes a free name: a run stopped before
        // the end would leave an export nothing tells from a file of the person's own (#101). Over an
        // earlier export, that one's record does.
        let rel = local_rel.to_owned();
        let free = self.fs(move |fs| fs.stat(&rel)).await?.is_none();
        if free {
            self.put_baseline(&row)?;
        }
        let installed = self
            .apply
            .install(staging, key, local_rel, mtime, binned_as)
            .await;
        if free && !matches!(installed, Ok(Some(_))) && !self.apply.killed() {
            match &prev {
                Some(p) => self.put_baseline(p)?,
                None => self.store.lock().remove_baseline(&self.pair.id, key)?,
            }
        }
        let Some(installed) = installed? else {
            return self.changed_since_planned(key);
        };
        self.apply.before_record()?;
        row.local_size = installed.size;
        row.local_mtime = installed.mtime_ms;
        self.put_baseline(&row)?;
        {
            let mut s = self.lock(&self.stats);
            s.exported += 1;
            s.bytes_down += installed.size;
        }
        let ext = local_rel.rsplit('.').next().unwrap_or_default();
        self.event(
            EventLevel::Info,
            "EXPORT",
            Some(key),
            &format!("Exported Google Doc as {ext}"),
            None,
            installed.size,
        );
        Ok(())
    }

    /// Fills [`Executor::old_exports`]: the exports `plan` forgets because a download takes their place.
    /// Returns their keys.
    fn find_old_exports(&self, plan: &SyncPlan) -> Result<HashSet<String>> {
        let downloads: HashSet<String> = plan
            .actions
            .iter()
            .filter_map(|a| match a {
                Action::Download { local_rel, .. } => Some(name_key(local_rel)),
                _ => None,
            })
            .collect();
        let mut old: HashMap<String, Vec<(String, String)>> = HashMap::new();
        for a in plan.actions.iter().filter(|_| !downloads.is_empty()) {
            let Action::Forget { key } = a else { continue };
            let row = self.store.lock().baseline_entry(&self.pair.id, key)?;
            if let Some(b) = row.filter(|b| b.export_mime.is_some())
                && let name = name_key(&b.local_rel)
                && downloads.contains(&name)
            {
                old.entry(name).or_default().push((key.clone(), b.local_rel));
            }
        }
        let keys = old.values().flatten().map(|(key, _)| key.clone()).collect();
        *self.lock(&self.old_exports) = old;
        Ok(keys)
    }

    /// Fills [`Executor::shared_names`] when `plan` deletes something here.
    fn find_shared_names(&self, plan: &SyncPlan) -> Result<()> {
        if !plan
            .actions
            .iter()
            .any(|a| matches!(a, Action::DeleteLocal { .. }))
        {
            return Ok(());
        }
        let mut names: HashMap<String, Vec<(String, String)>> = HashMap::new();
        for (key, b) in self.store.lock().load_baseline(&self.pair.id)? {
            names
                .entry(name_key(&b.local_rel))
                .or_default()
                .push((key, b.local_rel));
        }
        names.retain(|_, items| items.len() > 1);
        *self.lock(&self.shared_names) = names;
        Ok(())
    }

    /// Whether what is at `local_rel` is another item's than `key`'s, by the records as they are now: this
    /// run may have put it there. Two spellings are one item where the disk folds names.
    async fn is_anothers(&self, key: &str, local_rel: &str) -> Result<bool> {
        let shared = self
            .lock(&self.shared_names)
            .get(&name_key(local_rel))
            .cloned()
            .unwrap_or_default();
        for (other, at) in shared.into_iter().filter(|(k, _)| k != key) {
            if self.store.lock().baseline_entry(&self.pair.id, &other)?.is_none() {
                continue;
            }
            let rel = local_rel.to_owned();
            if !self.fs(move |fs| Ok(two_files(fs, &rel, &at))).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The record says first that Drive no longer has the item: a run stopped before the record goes
    /// must not leave one that reads as deleted by a person here, or the item goes to Drive's bin
    /// should somebody have restored it there meanwhile (#99).
    async fn delete_local(&self, key: &str, local_rel: &str, is_dir: bool, reason: &str) -> Result<()> {
        if self.is_anothers(key, local_rel).await? {
            // The plan keeps such items apart; this is the last look, whatever it missed.
            return Ok(self.store.lock().remove_baseline(&self.pair.id, key)?);
        }
        let was = self.store.lock().baseline_entry(&self.pair.id, key)?;
        let now = self.clock.now_ms();
        self.store.lock().mark_gone_on_drive(&self.pair.id, key, now)?;
        let deleted = self.delete_marked(key, local_rel, is_dir, reason).await;
        let rel = local_rel.to_owned();
        if let Some(was) = was
            && !matches!(deleted, Ok(true))
            && !self.apply.killed()
            && self.fs(move |fs| fs.stat(&rel)).await?.is_some()
        {
            self.store.lock().unmark_gone_on_drive(&self.pair.id, &was)?;
        }
        deleted.map(|_| ())
    }

    /// `false`: it was left where it is.
    async fn delete_marked(&self, key: &str, local_rel: &str, is_dir: bool, reason: &str) -> Result<bool> {
        self.apply.after_marked()?;
        let mut size = 0;
        if is_dir {
            if !self.apply.as_planned(local_rel).await? {
                return self.changed_since_planned(key).map(|()| false);
            }
            let removed = self.apply.remove_empty_dir(local_rel).await?;
            let rel = local_rel.to_owned();
            if !removed && self.fs(move |fs| fs.stat(&rel)).await?.is_some() {
                self.event(
                    EventLevel::Warn,
                    "SKIP",
                    Some(key),
                    PlanReason::FolderNotEmpty.text(),
                    None,
                    0,
                );
                return Ok(false);
            }
            self.store.lock().remove_baseline_subtree(&self.pair.id, key)?;
        } else {
            let rel = local_rel.to_owned();
            size = self.fs(move |fs| fs.stat(&rel)).await?.map_or(0, |s| s.size);
            if !self.apply.delete(key, local_rel, "DELETED").await? {
                return self.changed_since_planned(key).map(|()| false);
            }
            self.apply.before_record()?;
            self.store.lock().remove_baseline(&self.pair.id, key)?;
        }
        self.lock(&self.stats).deleted_local += 1;
        let msg = if is_dir {
            format!("Removed folder on device ({reason})")
        } else {
            format!("Moved to the recycle bin ({reason})")
        };
        self.event(EventLevel::Info, "DELETE_LOCAL", Some(key), &msg, None, size);
        Ok(true)
    }

    async fn delete_remote(&self, key: &str, remote_id: &str, is_dir: bool, reason: &str) -> Result<()> {
        if self.missing.goes_with_folder(key) {
            // It stays in its folder, which leaves this place next, and its record goes then.
            return Ok(());
        }
        let prev = self.store.lock().baseline_entry(&self.pair.id, key)?;
        // In several places of the pair, it goes from this one only.
        let parent = key.rsplit_once('/').map_or("", |(dir, _)| dir);
        let left = match self.remote_id(parent) {
            Some(parent) if self.missing.in_several(remote_id) => {
                self.remote.leave_folder(remote_id, &parent).await?
            }
            _ => false,
        };
        // This folder is the only one it is in, and is itself in several places: the item can't go
        // from one of them. It comes back here with the next sync, unless every copy was deleted.
        let kept = !left && self.missing.stays_elsewhere(remote_id);
        if !left && !kept {
            self.remote.trash(remote_id).await?;
        }
        let now = self.clock.now_ms();
        let size = prev.as_ref().and_then(|p| p.remote_size).unwrap_or(0);
        {
            let s = self.store.lock();
            let binned = NewBinEntry {
                id: new_id(self.clock.as_ref()),
                pair_id: self.pair.id.clone(),
                side: BinSide::Drive,
                key: key.to_owned(),
                reason: "DELETED".into(),
                location: String::new(),
                deleted_at: now,
                expires_at: now + BIN_RETENTION_MS,
                size,
                account_id: self.pair.account_id.clone(),
                remote_file_id: Some(remote_id.to_owned()),
                display_name: Some(name_of(key).to_owned()),
                pair_name: Some(self.pair.name.clone()),
            };
            if !left && !kept {
                s.add_to_bin(&binned)?;
            }
            if is_dir {
                s.remove_baseline_subtree(&self.pair.id, key)?;
            } else {
                s.remove_baseline(&self.pair.id, key)?;
            }
        }
        if kept {
            self.lock(&self.stats).skipped += 1;
            let why = "Kept on Drive: its folder is in several places, and it was deleted in one only";
            self.event(EventLevel::Warn, "SKIP", Some(key), why, None, 0);
            return Ok(());
        }
        self.lock(&self.stats).deleted_remote += 1;
        self.event(
            EventLevel::Info,
            "DELETE_REMOTE",
            Some(key),
            &match left {
                true => format!("Taken out of this folder on Drive, it stays in its others ({reason})"),
                false => format!("Moved to Drive's bin ({reason})"),
            },
            None,
            size,
        );
        Ok(())
    }

    /// Keep both: the local copy is renamed to a conflict name and uploaded; the Drive version takes
    /// the original path.
    async fn conflict(
        &self,
        key: &str,
        local: &LocalEntry,
        remote: &RemoteEntry,
        local_rel: &str,
        parent_key: &str,
    ) -> Result<()> {
        let (name, mut device, mut stamp) = (
            name_of(local_rel).to_owned(),
            self.device_name.clone(),
            self.clock.stamp(),
        );
        let mut by_content = None;
        if self.first_beside_devices && !local.is_dir && !remote.is_dir {
            // Every device of the folder meets this same conflict: named by its content, the copy is
            // one file on all of them, not one more from each.
            let hash = self
                .hashes
                .hash(&self.local, local)
                .await
                .map_err(EngineError::file_read)?;
            device = "your devices".into();
            stamp = hash.md5.chars().take(8).collect();
            by_content = Some(hash.md5);
        }
        let parent_rel = parent_of(local_rel).to_owned();
        let from = local_rel.to_owned();
        let (copy_name, copy_rel, renamed) = self
            .fs(move |fs| {
                let mut copy = conflict_name(&name, &device, &stamp);
                let mut copy_rel = child(&parent_rel, &copy);
                if let Some(md5) = &by_content
                    && fs.stat(&copy_rel)?.is_some_and(|c| !c.is_dir)
                    && crate::support::read_hash(fs, &copy_rel)?.md5 == *md5
                {
                    // Another device kept this very content as this very copy, and it is here
                    // already: Drive's version takes the name, and this one goes to the bin.
                    return Ok((copy, copy_rel, None));
                }
                if fs.stat(&from)?.is_some() {
                    // The stamp is to the minute: a second conflict on this file within it numbers
                    // its copy rather than fail on the first one's name (#145).
                    let mut n = 1;
                    while fs.stat(&copy_rel)?.is_some() && n < MAX_CONFLICT_COPIES {
                        n += 1;
                        copy = numbered_conflict_name(&name, &device, &stamp, n);
                        copy_rel = child(&parent_rel, &copy);
                    }
                    fs.rename(&from, &copy_rel)?;
                }
                let st = fs.stat(&copy_rel)?;
                Ok((copy, copy_rel, st))
            })
            .await?;
        let copy_key = child(parent_key, &copy_name);
        self.lock(&self.stats).conflicts += 1;
        self.store.lock().add_conflict(&ConflictRecord {
            id: new_id(self.clock.as_ref()),
            pair_id: self.pair.id.clone(),
            key: key.to_owned(),
            detected_at: self.clock.now_ms(),
            policy: self.pair.conflict_policy,
            local_copy_rel: Some(copy_rel.clone()),
            remote_file_id: Some(remote.id.clone()),
            message: format!(
                "Modified on both sides. Device version kept as \"{copy_name}\"; Drive version restored to the original name."
            ),
            resolved: false,
            resolved_at: None,
            between_devices: false,
            other_device: None,
        })?;
        self.event(
            EventLevel::Warn,
            "CONFLICT",
            Some(key),
            &format!("Both sides changed. Kept device copy as \"{copy_name}\""),
            None,
            0,
        );
        if remote.is_dir || local.is_dir {
            // A file on one side and a folder on the other: the rename alone resolves it.
            self.store.lock().remove_baseline(&self.pair.id, key)?;
            return Ok(());
        }
        if let Some(st) = renamed.filter(|s| !s.is_dir) {
            let entry = LocalEntry {
                rel: copy_rel,
                is_dir: false,
                size: st.size,
                mtime: st.mtime_ms,
            };
            Box::pin(self.upload(&copy_key, &entry, None, parent_key, &copy_name, "conflict copy")).await?;
        }
        Box::pin(self.download(key, remote, local_rel, "conflict: Drive version")).await
    }

    async fn adopt(
        &self,
        key: &str,
        local: &LocalEntry,
        remote: &RemoteEntry,
        local_rel: &str,
    ) -> Result<()> {
        let hash = self
            .hashes
            .hash(&self.local, local)
            .await
            .map_err(EngineError::file_read)?;
        self.put_baseline(&BaselineEntry {
            key: key.to_owned(),
            local_rel: local_rel.to_owned(),
            is_dir: false,
            local_size: local.size,
            local_mtime: local.mtime,
            local_hash: Some(hash.md5),
            remote_id: Some(remote.id.clone()),
            remote_md5: remote.md5.clone(),
            remote_size: remote.size,
            remote_mtime: Some(remote.mtime),
            remote_version: remote.version,
            export_mime: None,
        })?;
        self.lock(&self.remote_ids)
            .insert(key.to_owned(), remote.id.clone());
        Ok(())
    }

    async fn refresh(
        &self,
        key: &str,
        l: Option<&LocalEntry>,
        r: Option<&RemoteEntry>,
        local_rel: &str,
        export_mime: Option<&str>,
    ) -> Result<()> {
        let prev = self.store.lock().baseline_entry(&self.pair.id, key)?;
        let is_dir = l
            .map(|l| l.is_dir)
            .or(r.map(|r| r.is_dir))
            .or(prev.as_ref().map(|p| p.is_dir))
            .unwrap_or(false);
        let hash = match l {
            Some(l) if !is_dir => Some(
                self.hashes
                    .hash(&self.local, l)
                    .await
                    .map_err(EngineError::file_read)?
                    .md5,
            ),
            _ => prev.as_ref().and_then(|p| p.local_hash.clone()),
        };
        let p = prev.as_ref();
        // A pair that only downloads leaves an edited file alone and never sends it. The row keeps
        // what was synced here, so that the edit is known for one when Drive's next version
        // replaces it.
        let edited = self.only_downloads()
            && p.is_some_and(|p| !is_dir && p.local_hash.is_some() && p.local_hash != hash);
        let (l, hash) = if edited {
            (None, p.and_then(|p| p.local_hash.clone()))
        } else {
            (l, hash)
        };
        self.put_baseline(&BaselineEntry {
            key: key.to_owned(),
            local_rel: local_rel.to_owned(),
            is_dir,
            local_size: l.map(|l| l.size).or(p.map(|p| p.local_size)).unwrap_or(0),
            local_mtime: l.map(|l| l.mtime).or(p.map(|p| p.local_mtime)).unwrap_or(0),
            local_hash: hash,
            remote_id: r.map(|r| r.id.clone()).or(p.and_then(|p| p.remote_id.clone())),
            remote_md5: r
                .and_then(|r| r.md5.clone())
                .or(p.and_then(|p| p.remote_md5.clone())),
            remote_size: r.and_then(|r| r.size).or(p.and_then(|p| p.remote_size)),
            remote_mtime: r.map(|r| r.mtime).or(p.and_then(|p| p.remote_mtime)),
            remote_version: r.and_then(|r| r.version).or(p.and_then(|p| p.remote_version)),
            export_mime: export_mime
                .map(str::to_owned)
                .or(p.and_then(|p| p.export_mime.clone())),
        })?;
        if let Some(r) = r {
            self.lock(&self.remote_ids).insert(key.to_owned(), r.id.clone());
        }
        Ok(())
    }
}

fn is_content(info: &RemoteInfo, md5: &str) -> bool {
    info.md5.as_deref().is_some_and(|m| m.eq_ignore_ascii_case(md5))
}

fn folder_entry(key: &str, local_rel: &str) -> BaselineEntry {
    BaselineEntry {
        key: key.to_owned(),
        local_rel: local_rel.to_owned(),
        is_dir: true,
        local_size: 0,
        local_mtime: 0,
        local_hash: None,
        remote_id: None,
        remote_md5: None,
        remote_size: None,
        remote_mtime: None,
        remote_version: None,
        export_mime: None,
    }
}

/// Whether `other` surely isn't the file at `rel`, though the two may differ only in case: two files
/// on a folder that tells case apart. A folder that can't tell doesn't know its own file either.
fn two_files(fs: &dyn LocalFs, rel: &str, other: &str) -> bool {
    rel != other && fs.is_same_file(rel, rel).unwrap_or(false) && !fs.is_same_file(rel, other).unwrap_or(true)
}
