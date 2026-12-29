//! What the user does after a run (port of 1.1.4 `actions/`): review and undo a stopped deletion,
//! settle a conflict, restore an old version, work the recycle bin. These touch files and the
//! baseline, so they live in the engine, not in the apps (FR-E3).

use crate::apply::{Apply, BIN_RETENTION_MS, local_versions_kept};
use crate::engine::Engine;
use crate::error::{EngineError, Result};
use crate::executor::Executor;
use crate::missing::Missing;
use crate::remote::Whereabouts;
use crate::support::{CancelToken, Tracker, new_id};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use wasl_core::identity::same_name;
use wasl_core::names::{added_name, conflict_name};
use wasl_core::paths::{name_of, parent_of};
use wasl_core::planner::mapped_local_rel_with;
use wasl_core::{Action, BaselineEntry, PlanInput, PlanSummary, RunStatus, SyncPlan};
use wasl_fs::LocalFs;
use wasl_proto::{Note, PlanReason, Values};
use wasl_store::{BinEntry, BinSide, NewBinEntry, OVERWRITTEN, Pair, RunStats};

pub use wasl_proto::engine::{
    ConflictChoice, ConflictDetails, ConflictSide, ConflictUndo, DeletionReview, FileVersions,
    PendingDeletion, RestoreFailure, RestoreResult, VersionEntry, VersionRef, VersionSource,
};

/// Puts a downloaded revision at `rel`, where nothing is. If something is there by now, that stays
/// and the download goes.
async fn put_revision(
    fs: &Arc<dyn LocalFs>,
    staging: std::path::PathBuf,
    rel: String,
    mtime: Option<i64>,
) -> Result<()> {
    let staged = staging.clone();
    let done = blocking(fs, move |fs| fs.install_new(&staged, &rel, mtime)).await;
    if done.is_err() {
        let _ = std::fs::remove_file(&staging);
    }
    done.map(|_| ())
}

async fn blocking<T: Send + 'static>(
    fs: &Arc<dyn LocalFs>,
    f: impl FnOnce(&dyn LocalFs) -> std::io::Result<T> + Send + 'static,
) -> Result<T> {
    let fs = fs.clone();
    Ok(tokio::task::spawn_blocking(move || f(fs.as_ref()))
        .await
        .map_err(|e| EngineError::Other(e.to_string()))??)
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

impl Engine {
    /// The local relative path of a key: the baseline's, else the mapped Drive name.
    fn local_rel_of(&self, pair: &Pair, key: &str) -> Result<String> {
        let base = self.store.lock().load_baseline(&pair.id)?;
        Ok(match base.get(key) {
            Some(b) => b.local_rel.clone(),
            None => mapped_local_rel_with(
                key,
                &PlanInput {
                    baseline: base,
                    ..PlanInput::default()
                },
                self.env.local_fs(pair)?.name_rules(),
            ),
        })
    }

    /// Where a file from this device's bin goes back to: the place of its key. A Google file and a real
    /// file can have one key, and the real one was not at the export's path: it goes back to the place
    /// its own name gives it.
    fn local_rel_of_binned(&self, pair: &Pair, binned: &NewBinEntry) -> Result<String> {
        let rel = self.local_rel_of(pair, &binned.key)?;
        let baseline = self.store.lock().load_baseline(&pair.id)?;
        let is_export = baseline.get(&binned.key).is_some_and(|b| b.export_mime.is_some());
        let Some(name) = binned
            .display_name
            .as_deref()
            .filter(|n| is_export && *n != name_of(&rel))
        else {
            return Ok(rel);
        };
        let input = PlanInput {
            baseline,
            ..PlanInput::default()
        };
        let own = mapped_local_rel_with(&binned.key, &input, self.env.local_fs(pair)?.name_rules());
        Ok(if name == name_of(&own) { own } else { rel })
    }

    /// The place of the file `version` is one of.
    fn local_rel_of_version(&self, pair: &Pair, key: &str, version: &VersionRef) -> Result<String> {
        let binned = match version {
            VersionRef::Local { bin_entry_id } => self.store.lock().bin_entry(bin_entry_id)?,
            VersionRef::Drive { .. } => None,
        };
        match binned {
            Some(b) => self.local_rel_of_binned(pair, &b.entry),
            None => self.local_rel_of(pair, key),
        }
    }

    /// Clears `rel` for a file of `key` to go back to: what is there goes to the bin, as it may hold an edit
    /// that was never synced. Should that be the export of a Google file, its record goes after it: the
    /// file is the person's own from then on, and the export gets a name beside it. In this order an export
    /// that can't be moved, or a stop on the way, leaves nothing that reads as a person's own file.
    async fn make_way(&self, pair: &Pair, fs: &Arc<dyn LocalFs>, key: &str, rel: &str) -> Result<()> {
        let rows = self.store.lock().load_baseline(&pair.id)?.into_values();
        let mut exports = Vec::new();
        for b in rows.filter(|b| b.export_mime.is_some() && b.key != key && same_name(&b.local_rel, rel)) {
            let (at, to) = (b.local_rel.clone(), rel.to_owned());
            if at == to || blocking(fs, move |fs| fs.is_same_file(&at, &to)).await? {
                exports.push(b.key);
            }
        }
        self.bin_local_file(pair, fs, key, rel, "RESTORED_VERSION")
            .await?;
        for export in exports {
            self.store.lock().remove_baseline(&pair.id, &export)?;
        }
        Ok(())
    }

    /// Moves a local file to the bin and indexes it (reason as in 1.1.4).
    async fn bin_local_file(
        &self,
        pair: &Pair,
        fs: &Arc<dyn LocalFs>,
        key: &str,
        rel: &str,
        reason: &str,
    ) -> Result<Option<String>> {
        let r = rel.to_owned();
        let Some(st) = blocking(fs, move |fs| fs.stat(&r)).await? else {
            return Ok(None);
        };
        let r = rel.to_owned();
        let location = blocking(fs, move |fs| fs.move_to_bin(&r)).await?;
        let now = self.clock.now_ms();
        let id = new_id(self.clock.as_ref());
        self.store.lock().add_to_bin(&NewBinEntry {
            id: id.clone(),
            pair_id: pair.id.clone(),
            side: BinSide::Local,
            key: key.to_owned(),
            reason: reason.to_owned(),
            location,
            deleted_at: now,
            expires_at: now + BIN_RETENTION_MS,
            size: st.size,
            account_id: None,
            remote_file_id: None,
            display_name: Some(name_of(rel).to_owned()),
            pair_name: Some(pair.name.clone()),
        })?;
        Ok(Some(id))
    }

    /// Runs a plan the engine made itself (a restore), recorded as a run with `trigger`.
    async fn run_internal_plan(
        &self,
        pair: &Pair,
        prepared: crate::engine::Prepared,
        plan: SyncPlan,
        trigger: &str,
        notes: &[Note],
    ) -> Result<RunStats> {
        let run_id = new_id(self.clock.as_ref());
        self.store
            .lock()
            .start_run(&run_id, &pair.id, trigger, self.clock.now_ms())?;
        for note in notes {
            self.log_note(&run_id, note);
        }
        let apply = Apply::new(
            self.store.clone(),
            prepared.local.clone(),
            self.clock.clone(),
            pair,
        )
        .expecting(prepared.input.local.values());
        #[cfg(any(test, feature = "test-support"))]
        let apply = apply.with_fault(self.fault());
        let missing = Missing::new(
            &plan,
            &prepared.input.baseline,
            &prepared.input.remote,
            prepared.listed,
            prepared.remote_ids.get("").map_or("", String::as_str),
        );
        let exec = Arc::new(Executor {
            pair: pair.clone(),
            run_id: run_id.clone(),
            store: self.store.clone(),
            local: prepared.local.clone(),
            remote: prepared.remote,
            remote_ids: Mutex::new(prepared.remote_ids),
            several: Default::default(),
            hashes: prepared.hashes,
            copies: prepared.copies,
            apply,
            concurrency: self.config.concurrency,
            first_beside_devices: false,
            device_name: self.config.device_name.clone(),
            clock: self.clock.clone(),
            tracker: Arc::new(Tracker::new(&pair.id, &run_id, None)),
            cancel: Arc::new(CancelToken::default()),
            stats: Mutex::new(RunStats::default()),
            events: Mutex::new(Vec::new()),
            fatal: Mutex::new(None),
            first_error: Mutex::new(None),
            incoming: Mutex::new(Default::default()),
            shared_names: Mutex::new(Default::default()),
            old_exports: Mutex::new(Default::default()),
            replaced: Mutex::new(Default::default()),
            missing,
        });
        exec.execute(&plan).await;
        let stats = exec.stats.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let status = if stats.errors > 0 {
            RunStatus::Partial
        } else {
            RunStatus::Success
        };
        self.store
            .lock()
            .finish_run(&run_id, status, &stats, None, self.clock.now_ms())?;
        if let Some(f) = exec.fatal.lock().unwrap_or_else(|p| p.into_inner()).take() {
            return Err(f);
        }
        Ok(stats)
    }

    // ------------------------------------------------------------------ stopped deletions

    /// Everything the pair's next plan would delete, for "Review deletions" (FR-F3).
    pub async fn deletion_review(&self, pair_id: &str) -> Result<DeletionReview> {
        let pair = self.pair(pair_id)?;
        let tracker = Arc::new(Tracker::new(pair_id, "", None));
        let p = self
            .prepare(&pair, None, &tracker, &Arc::new(CancelToken::default()), false)
            .await?;
        let size_of = |a: &Action| -> u64 {
            let k = a.key();
            let base = p.input.baseline.get(k);
            if matches!(a, Action::DeleteRemote { .. }) {
                p.input
                    .remote
                    .get(k)
                    .and_then(|r| r.size)
                    .or(base.and_then(|b| b.remote_size))
                    .unwrap_or(0)
            } else {
                p.input
                    .local
                    .get(k)
                    .map(|l| l.size)
                    .or(base.map(|b| b.local_size))
                    .unwrap_or(0)
            }
        };
        let mut review = review(&p.plan, size_of, false);
        let s = self.store.lock();
        // What is looked at is what the answer is for: the stored stop follows it.
        let waits = s.get_pair(pair_id)?.is_some_and(|p| p.status.pending_approval);
        if waits && p.plan.blocked && s.device_holds(pair_id)?.shown.is_none() {
            self.store_stop(&s, pair_id, &p, false)?;
        }
        review.stop_id = s.shown_id(pair_id)?;
        Ok(review)
    }

    /// "Restore": brings every file the stopped plan would delete back to the side that lost it, then
    /// clears the stop. A Google file comes out of Drive's bin. The export of one that can't come back is an
    /// ordinary file from then on, and goes to Drive under its own name: it is all that is left of it here,
    /// and as an export it would be asked about again or replaced, with the person's edits. Returns how
    /// many files came back.
    pub async fn restore_deletions(&self, pair_id: &str) -> Result<u32> {
        let pair = self.pair(pair_id)?;
        {
            // This is the person's last word: a yes that no run has used yet is taken back, whatever
            // becomes of the restore.
            let s = self.store.lock();
            if let Some(mut st) = s
                .get_pair(pair_id)?
                .map(|p| p.status)
                .filter(|st| st.approve_once)
            {
                st.approve_once = false;
                s.set_pair_status(pair_id, &st)?;
            }
        }
        // No run beside it: one that began with the yes would delete what isn't back yet.
        let Some(_alone) = self.pair_locks().acquire_within(pair_id, RESTORE_WAIT).await else {
            let folder = wasl_proto::words::Values::default().folder(&pair.name);
            return Err(EngineError::said("wait.already_syncing", folder));
        };
        let tracker = Arc::new(Tracker::new(pair_id, "", None));
        let p = self
            .prepare(&pair, None, &tracker, &Arc::new(CancelToken::default()), false)
            .await?;
        let mut actions = Vec::new();
        let mut google_files = Vec::new();
        // The files the person was asked about; what went missing since is a question of its own.
        let asked = self.store.lock().drive_stop(pair_id)?;
        // An export that was edited since is asked about by its Google file's key still.
        let exports: std::collections::HashMap<String, String> = {
            let rows = self.store.lock().load_baseline(pair_id)?;
            let exports = rows.into_values().filter(|b| b.export_mime.is_some());
            exports.map(|b| (b.local_rel, b.key)).collect()
        };
        let of_an_export = |rel: &String| exports.get(rel).is_some_and(|k| asked.contains(k));
        let mirrors = pair.method == wasl_core::SyncMode::DownloadMirror;
        // Copies the next sync of a folder that mirrors Drive takes away all the same.
        let mut goes = Vec::new();
        let wanted = p.plan.actions.iter().filter(|a| {
            asked.is_empty()
                || asked.contains(a.key())
                || match a {
                    Action::DeleteLocal { local_rel, .. } => of_an_export(local_rel),
                    Action::Download { local_rel, .. } => mirrors && of_an_export(local_rel),
                    _ => false,
                }
        });
        for a in wanted {
            match a {
                Action::Download { local_rel, .. } if mirrors && of_an_export(local_rel) => {
                    goes.push(local_rel.clone());
                }
                // Gone from the device, still on Drive: bring it back down.
                Action::DeleteRemote {
                    key, is_dir: true, ..
                } => actions.push(Action::MkdirLocal {
                    key: key.clone(),
                    local_rel: p
                        .input
                        .local_rel_by_key
                        .get(key)
                        .cloned()
                        .unwrap_or_else(|| key.clone()),
                }),
                Action::DeleteRemote { key, .. } => {
                    if let Some(r) = p.input.remote.get(key) {
                        actions.push(Action::Download {
                            key: key.clone(),
                            remote: r.clone(),
                            local_rel: p
                                .input
                                .local_rel_by_key
                                .get(key)
                                .cloned()
                                .unwrap_or_else(|| key.clone()),
                            overwrites: false,
                            reason: PlanReason::RestoredAfterStop.text().into(),
                            why: Some(PlanReason::RestoredAfterStop),
                        });
                    }
                }
                // Gone from Drive, still on the device: put it back up.
                Action::DeleteLocal {
                    key, is_dir: true, ..
                } => actions.push(Action::MkdirRemote {
                    key: key.clone(),
                    parent_key: parent_of(key).to_owned(),
                    name: name_of(key).to_owned(),
                }),
                // The Google file of an export comes back instead of it.
                Action::DeleteLocal { key, .. } => {
                    if let Some(b) = p.input.baseline.get(key).filter(|b| b.export_mime.is_some()) {
                        google_files.push(b.clone());
                    } else if let Some(l) = p.input.local.get(key) {
                        actions.push(Action::Upload {
                            key: key.clone(),
                            local: l.clone(),
                            existing_remote_id: None,
                            parent_key: parent_of(key).to_owned(),
                            name: name_of(key).to_owned(),
                            reason: PlanReason::RestoredAfterStop.text().into(),
                            why: Some(PlanReason::RestoredAfterStop),
                        });
                    }
                }
                _ => {}
            }
        }
        let mut google_back = 0;
        let (mut ordinary, mut in_bin) = (Vec::new(), Vec::new());
        for b in &google_files {
            let may_be_in_bin = match google_file_back(&p, b).await {
                Ok(GoogleFile::Back) => {
                    google_back += 1;
                    continue;
                }
                Ok(GoogleFile::MayBeInBin) => true,
                Ok(GoogleFile::Elsewhere) => false,
                // Drive can't be reached now: the next sync asks about it again.
                Err(_) => continue,
            };
            self.store.lock().remove_baseline(pair_id, &b.key)?;
            // A pair that only downloads just leaves it here. Where its name is taken, the next sync sees
            // two files of one name and keeps both.
            let key = join(parent_of(&b.key), name_of(&b.local_rel));
            let trees = p.input.remote.keys().chain(p.input.baseline.keys());
            let free = !trees.filter(|k| **k != b.key).any(|k| same_name(k, &key));
            let folder = parent_of(&key);
            let folder_there = p.remote_ids.contains_key(folder)
                || actions
                    .iter()
                    .any(|a| matches!(a, Action::MkdirRemote { key, .. } if key == folder));
            let sends = pair.method.uploads() || mirrors;
            let upload = p
                .input
                .local
                .get(&b.key)
                .filter(|_| free && folder_there && sends);
            match (upload, may_be_in_bin) {
                (None, _) if mirrors => goes.push(b.local_rel.clone()),
                (_, true) => in_bin.push(b.local_rel.clone()),
                (_, false) => ordinary.push(b.local_rel.clone()),
            }
            if let Some(l) = upload {
                actions.push(Action::Upload {
                    parent_key: folder.to_owned(),
                    name: name_of(&key).to_owned(),
                    key,
                    local: l.clone(),
                    existing_remote_id: None,
                    reason: PlanReason::RestoredAfterStop.text().into(),
                    why: Some(PlanReason::RestoredAfterStop),
                });
            }
        }
        let mut notes = Vec::new();
        let names = |files: &[String]| files.iter().take(5).cloned().collect::<Vec<_>>().join(", ");
        if !ordinary.is_empty() {
            let text = format!(
                "{} Google file(s) couldn't be put back in their place on Drive. Their copies on this device are ordinary files from now on, and sync like any other: {}",
                ordinary.len(),
                names(&ordinary)
            );
            notes.push(Note::about("note.google_copy_own_file", &ordinary, text).naming_all(&ordinary));
        }
        if !in_bin.is_empty() {
            let text = format!(
                "{} Google file(s) couldn't be put back in their place on Drive, and may still be in Drive's bin. Their copies on this device are ordinary files from now on, and sync like any other. A Google file you restore on Drive yourself is saved beside its old copy: {}",
                in_bin.len(),
                names(&in_bin)
            );
            notes.push(Note::about("note.google_copy_own_file_bin", &in_bin, text).naming_all(&in_bin));
        }
        if !goes.is_empty() {
            let text = format!(
                "{} Google file(s) couldn't be put back in their place on Drive. This pair mirrors Drive, so the next sync moves their copies here to the recycle bin: {}",
                goes.len(),
                names(&goes)
            );
            notes.push(Note::about("note.google_copy_goes_mirror", &goes, text).naming_all(&goes));
        }
        let back: Vec<String> = actions
            .iter()
            .filter(|a| !a.is_mkdir())
            .map(|a| a.key().to_owned())
            .collect();
        // Folders shallow first, as the executor expects.
        actions.sort_by_key(|a| (!a.is_mkdir(), wasl_core::paths::depth(a.key())));
        let plan = SyncPlan {
            actions,
            summary: PlanSummary::default(),
            blocked: false,
        };
        // Noted first: a device may still bring a deletion of these that is older than the person's choice,
        // also when only some of them come back now.
        if pair.route == wasl_core::Route::DriveAndDevices {
            self.store.lock().restoring(pair_id, &back)?;
        }
        // The files stay the ones the person was asked about until they are back: one that doesn't come now
        // is not deleted by the next run.
        let stats = self.run_internal_plan(&pair, p, plan, "restore", &notes).await?;
        {
            let s = self.store.lock();
            if let Some(mut st) = s.get_pair(pair_id)?.map(|p| p.status) {
                st.pending_approval = false;
                s.set_pair_status(pair_id, &st)?;
            }
            s.delete_blocked_plan(pair_id)?;
            s.change_device_holds(pair_id, |h| (h.here, h.shown) = (None, None))?;
            // A device's own question comes after Drive's.
            crate::devices::settle_stop(&s, &pair, &PlanSummary::default(), self.clock.now_ms())?;
        }
        Ok(stats.uploaded + stats.downloaded + google_back)
    }

    // ------------------------------------------------------------------ conflicts (FR-F4)

    pub async fn conflict_details(&self, conflict_id: &str) -> Result<Option<ConflictDetails>> {
        let Some(c) = self.store.lock().conflict(conflict_id)? else {
            return Ok(None);
        };
        let name = name_of(&c.key).to_owned();
        let folder = parent_of(&c.key).to_owned();
        let Ok(pair) = self.pair(&c.pair_id) else {
            return Ok(Some(ConflictDetails {
                conflict: c,
                name,
                folder,
                device: None,
                drive: None,
            }));
        };
        let fs = self.env.local_fs(&pair)?;
        let original = self.local_rel_of(&pair, &c.key)?;
        let copy = c.local_copy_rel.clone();
        let (o, cp) = (original.clone(), copy.clone());
        let (drive, device) = blocking(&fs, move |fs| {
            let side = |rel: &str| -> std::io::Result<Option<ConflictSide>> {
                Ok(fs.stat(rel)?.filter(|e| !e.is_dir).map(|e| ConflictSide {
                    mtime_ms: e.mtime_ms,
                    size: e.size,
                }))
            };
            Ok((
                side(&o)?,
                match &cp {
                    Some(c) => side(c)?,
                    None => None,
                },
            ))
        })
        .await?;
        Ok(Some(ConflictDetails {
            conflict: c,
            name,
            folder,
            device,
            drive,
        }))
    }

    /// Keep both closes the conflict. Keep device / Keep Drive moves the other copy to the bin; the
    /// next sync carries the choice to Drive.
    pub async fn resolve_conflict(&self, conflict_id: &str, choice: ConflictChoice) -> Result<ConflictUndo> {
        let c = self
            .store
            .lock()
            .conflict(conflict_id)?
            .ok_or_else(|| EngineError::NotFound("This conflict was already resolved.".into()))?;
        let now = self.clock.now_ms();
        let pair = self.pair(&c.pair_id).ok();
        let undo = |bin_entry_id, renamed_from, renamed_to| ConflictUndo {
            conflict_id: conflict_id.to_owned(),
            choice,
            bin_entry_id,
            renamed_from,
            renamed_to,
        };
        let (Some(pair), Some(copy)) = (pair, c.local_copy_rel.clone()) else {
            self.store.lock().resolve_conflict(conflict_id, now)?;
            return Ok(undo(None, None, None));
        };
        if choice == ConflictChoice::KeepBoth {
            self.store.lock().resolve_conflict(conflict_id, now)?;
            return Ok(undo(None, None, None));
        }
        let fs = self.env.local_fs(&pair)?;
        let original = self.local_rel_of(&pair, &c.key)?;
        let cp = copy.clone();
        if blocking(&fs, move |fs| fs.stat(&cp)).await?.is_none() {
            return Err(EngineError::Io(format!(
                "The device copy is no longer at {copy}."
            )));
        }
        let o = original.clone();
        let there = blocking(&fs, move |fs| fs.stat(&o)).await?;
        // Between devices the copy can be the only version here: the other one is still on its way.
        let missing = there.as_ref().is_none_or(|e| e.is_dir);
        if c.between_devices && missing && (choice == ConflictChoice::KeepDrive || there.is_some()) {
            let file = Values::default().file(name_of(&c.key));
            return Err(EngineError::said("refused.other_version_not_here", file));
        }
        let result = match choice {
            ConflictChoice::KeepDrive => {
                // The copy has its own key (it was uploaded under its conflict name); file it there
                // so restoring it puts it back under that name.
                let copy_key = self
                    .store
                    .lock()
                    .baseline_by_local_rel(&pair.id, &copy)?
                    .map_or_else(|| copy.clone(), |b| b.key);
                let id = self
                    .bin_local_file(&pair, &fs, &copy_key, &copy, "CONFLICT")
                    .await?;
                undo(id, None, None)
            }
            ConflictChoice::KeepDevice => {
                // The next look at the folder would take a choice that is cut short for one that is made.
                self.store.lock().set_both_here(conflict_id, false)?;
                let id = self
                    .bin_local_file(&pair, &fs, &c.key, &original, "CONFLICT")
                    .await?;
                let (from, to) = (copy.clone(), original.clone());
                if let Err(e) = blocking(&fs, move |fs| fs.rename(&from, &to)).await {
                    // The copy is open in a program, for example: everything is as it was.
                    if let Some(id) = &id {
                        self.restore_one(id).await?;
                    }
                    return Err(e);
                }
                undo(id, Some(copy.clone()), Some(original))
            }
            ConflictChoice::KeepBoth => unreachable!("handled above"),
        };
        let s = self.store.lock();
        if pair.route != wasl_core::Route::Drive {
            // The copy is gone by the person's own word: no other device is to ask about it.
            s.chosen_away(&pair.id, &copy)?;
        }
        s.resolve_conflict(conflict_id, now)?;
        Ok(result)
    }

    pub async fn undo_conflict(&self, u: &ConflictUndo) -> Result<()> {
        let c = self.store.lock().conflict(&u.conflict_id)?;
        if let Some(c) = &c
            && let Ok(pair) = self.pair(&c.pair_id)
        {
            let fs = self.env.local_fs(&pair)?;
            if let (Some(from), Some(to)) = (u.renamed_from.clone(), u.renamed_to.clone()) {
                blocking(&fs, move |fs| fs.rename(&to, &from)).await?;
            }
            if let Some(id) = &u.bin_entry_id {
                self.restore_one(id).await?;
            }
        }
        let s = self.store.lock();
        if let Some(c) = &c
            && let Some(copy) = &c.local_copy_rel
        {
            s.not_chosen_away(&c.pair_id, copy)?;
        }
        s.unresolve_conflict(&u.conflict_id)?;
        Ok(())
    }

    // ------------------------------------------------------------------ versions (FR-F6)

    pub async fn file_versions(&self, pair_id: &str, key: &str) -> Result<FileVersions> {
        let pair = self.pair(pair_id)?;
        let base = self.store.lock().baseline_entry(pair_id, key)?;
        let remote = self.env.remote(&pair)?;
        let revisions = match base.as_ref().and_then(|b| b.remote_id.clone()) {
            Some(id) => match remote.list_revisions(&id).await {
                Err(wasl_drive::DriveError::NotFound(_)) => Vec::new(),
                other => other?,
            },
            None => Vec::new(),
        };
        let uploaded: Vec<String> = self
            .store
            .lock()
            .uploads_of(pair_id, key, 200)?
            .into_iter()
            .filter_map(|e| {
                e.event
                    .detail
                    .and_then(|d| d.strip_prefix("md5:").map(str::to_lowercase))
            })
            .collect();
        let mut entries: Vec<VersionEntry> = revisions
            .iter()
            .map(|r| {
                let from_device = r
                    .md5
                    .as_ref()
                    .is_some_and(|m| uploaded.contains(&m.to_lowercase()));
                VersionEntry {
                    version: VersionRef::Drive {
                        revision_id: r.id.clone(),
                    },
                    at: r.modified_ms,
                    source: if from_device {
                        VersionSource::Device
                    } else {
                        VersionSource::Drive
                    },
                    size: r.size.unwrap_or(0),
                    note: if from_device { None } else { r.modified_by.clone() },
                    current: false,
                    keep_forever: r.keep_forever,
                }
            })
            .collect();
        let kept = local_versions_kept(&self.store.lock())? as usize;
        // Only ordinary earlier versions are counted, as when the bin trims them.
        let mut counted = 0;
        let local: Vec<VersionEntry> = self
            .store
            .lock()
            .bin_versions(pair_id, key)?
            .into_iter()
            .filter(|b| b.entry.side == BinSide::Local && b.entry.reason != "DELETED")
            .filter(|b| {
                b.entry.reason != OVERWRITTEN || {
                    counted += 1;
                    counted <= kept
                }
            })
            .map(|b| VersionEntry {
                version: VersionRef::Local {
                    bin_entry_id: b.entry.id.clone(),
                },
                at: b.entry.deleted_at,
                source: if b.entry.reason == "CONFLICT" {
                    VersionSource::Conflict
                } else {
                    VersionSource::Device
                },
                size: b.entry.size,
                note: Some("replaced on this device".into()),
                current: false,
                keep_forever: false,
            })
            .collect();
        entries.extend(local);
        entries.sort_by_key(|e| std::cmp::Reverse(e.at));
        if let Some(first) = entries
            .iter_mut()
            .find(|e| matches!(e.version, VersionRef::Drive { .. }))
        {
            first.current = true;
        }
        Ok(FileVersions {
            name: name_of(key).to_owned(),
            path: join(pair.remote_path.trim_end_matches('/'), key),
            pair_name: pair.name.clone(),
            size: base
                .and_then(|b| b.remote_size)
                .or(revisions.last().and_then(|r| r.size)),
            entries,
        })
    }

    /// Makes a version current on this device now, and on Drive at the next sync (the baseline is
    /// left alone, so the next run sees a device change). The replaced file goes to the bin.
    pub async fn restore_version(&self, pair_id: &str, key: &str, version: &VersionRef) -> Result<()> {
        let pair = self.pair(pair_id)?;
        let fs = self.env.local_fs(&pair)?;
        let rel = self.local_rel_of_version(&pair, key, version)?;
        match version {
            VersionRef::Drive { revision_id } => {
                let id = self
                    .store
                    .lock()
                    .baseline_entry(pair_id, key)?
                    .and_then(|b| b.remote_id)
                    .ok_or_else(|| EngineError::NotFound("This file is not on Drive.".into()))?;
                let r = rel.clone();
                let staging = blocking(&fs, move |fs| fs.staging_path(&r)).await?;
                // Never the rest of another revision: a download goes on where the file ends.
                let _ = std::fs::remove_file(&staging);
                self.env
                    .remote(&pair)?
                    .download_revision(&id, revision_id, &staging)
                    .await?;
                self.bin_local_file(&pair, &fs, key, &rel, "RESTORED_VERSION")
                    .await?;
                let r = rel.clone();
                put_revision(&fs, staging, r, None).await?;
            }
            VersionRef::Local { bin_entry_id } => {
                let b = self.store.lock().bin_entry(bin_entry_id)?.ok_or_else(|| {
                    EngineError::NotFound("That version is no longer in the recycle bin.".into())
                })?;
                self.make_way(&pair, &fs, key, &rel).await?;
                let (loc, r) = (b.entry.location.clone(), rel.clone());
                blocking(&fs, move |fs| fs.restore_from_bin(&loc, &r)).await?;
                self.store.lock().remove_from_bin(bin_entry_id)?;
            }
        }
        Ok(())
    }

    /// Saves a version beside the file as `name (version STAMP).ext`; returns its local path. A
    /// version from the local bin moves out of the bin into that copy.
    pub async fn save_version_copy(
        &self,
        pair_id: &str,
        key: &str,
        version: &VersionRef,
        at: i64,
    ) -> Result<String> {
        let pair = self.pair(pair_id)?;
        let fs = self.env.local_fs(&pair)?;
        let rel = self.local_rel_of_version(&pair, key, version)?;
        let name = name_of(&rel);
        let (base, ext) = match name.rfind('.') {
            Some(dot) if dot > 0 => name.split_at(dot),
            _ => (name, ""),
        };
        let named = |added: &str| added_name(base, added, ext);
        let stamp = crate::support::stamp_utc(at);
        let mut copy = join(parent_of(&rel), &named(&format!(" (version {stamp})")));
        let mut n = 2;
        loop {
            let c = copy.clone();
            if blocking(&fs, move |fs| fs.stat(&c)).await?.is_none() {
                break;
            }
            copy = join(parent_of(&rel), &named(&format!(" (version {stamp}) ({n})")));
            n += 1;
        }
        match version {
            VersionRef::Drive { revision_id } => {
                let id = self
                    .store
                    .lock()
                    .baseline_entry(pair_id, key)?
                    .and_then(|b| b.remote_id)
                    .ok_or_else(|| EngineError::NotFound("This file is not on Drive.".into()))?;
                let c = copy.clone();
                let staging = blocking(&fs, move |fs| fs.staging_path(&c)).await?;
                // Never the rest of another revision: a download goes on where the file ends.
                let _ = std::fs::remove_file(&staging);
                self.env
                    .remote(&pair)?
                    .download_revision(&id, revision_id, &staging)
                    .await?;
                let c = copy.clone();
                put_revision(&fs, staging, c, Some(at)).await?;
            }
            VersionRef::Local { bin_entry_id } => {
                let b = self.store.lock().bin_entry(bin_entry_id)?.ok_or_else(|| {
                    EngineError::NotFound("That version is no longer in the recycle bin.".into())
                })?;
                let (loc, c) = (b.entry.location.clone(), copy.clone());
                blocking(&fs, move |fs| fs.restore_from_bin(&loc, &c)).await?;
                self.store.lock().remove_from_bin(bin_entry_id)?;
            }
        }
        Ok(copy)
    }

    /// Keeps a Drive revision past Drive's retention, or lets it expire again.
    pub async fn keep_revision(&self, pair_id: &str, key: &str, revision_id: &str, keep: bool) -> Result<()> {
        let pair = self.pair(pair_id)?;
        let id = self
            .store
            .lock()
            .baseline_entry(pair_id, key)?
            .and_then(|b| b.remote_id)
            .ok_or_else(|| EngineError::NotFound("This file is not on Drive.".into()))?;
        Ok(self
            .env
            .remote(&pair)?
            .keep_revision(&id, revision_id, keep)
            .await?)
    }

    // ------------------------------------------------------------------ recycle bin (FR-F5)

    /// Restores one entry. If a newer file sits where it goes, that file goes into the bin first,
    /// so nothing is ever lost. Returns the entry that was restored.
    pub(crate) async fn restore_one(&self, entry_id: &str) -> Result<BinEntry> {
        let b = self
            .store
            .lock()
            .bin_entry(entry_id)?
            .ok_or_else(|| EngineError::NotFound(format!("bin entry {entry_id}")))?;
        let pair = self.bin_pair(&b.entry.pair_id)?;
        match b.entry.side {
            BinSide::Local => {
                let fs = self.env.local_fs(&pair)?;
                let rel = self.local_rel_of_binned(&pair, &b.entry)?;
                if pair.storage_mode == wasl_store::StorageMode::Files && self.pair(&b.entry.pair_id).is_err()
                {
                    self.place_of_removed(&pair, &rel)?;
                }
                self.make_way(&pair, &fs, &b.entry.key, &rel).await?;
                let (loc, r) = (b.entry.location.clone(), rel);
                blocking(&fs, move |fs| fs.restore_from_bin(&loc, &r)).await?;
            }
            BinSide::Drive => {
                let id = b
                    .entry
                    .remote_file_id
                    .clone()
                    .ok_or_else(|| EngineError::NotFound("No Drive file recorded".into()))?;
                self.env.remote(&pair)?.untrash(&id).await?;
            }
        }
        self.store.lock().remove_from_bin(entry_id)?;
        Ok(b)
    }

    /// Makes the folder of a removed pair again when it was deleted since, for `rel` to go back to.
    /// Only the folder itself, so nothing is put where a drive that isn't connected would be. And
    /// not while the folder of a synced pair is missing that this is, holds or is in: with one file
    /// in it again, the pair's next sync would read all the others as deleted. Nor in an empty folder
    /// that the folder of a synced pair is missing from too: that is how a drive that is out leaves the
    /// place it is mounted at. One picked from another app has no path to make here, so nothing is asked
    /// about it.
    fn place_of_removed(&self, pair: &Pair, rel: &str) -> Result<()> {
        let root = std::path::Path::new(&pair.local_root);
        if root.join(rel).parent().is_some_and(std::path::Path::is_dir) {
            return Ok(());
        }
        let place = real_place(root);
        let empty = there_of(&place).filter(|at| *at != place && is_empty(at));
        let missing = self.store.lock().list_pairs()?.into_iter().find(|p| {
            wasl_core::paths::comparable(&p.local_root).is_some_and(|theirs| {
                let at = real_place(&theirs);
                !theirs.is_dir() && (near(&at, &place) || (empty.is_some() && there_of(&at) == empty))
            })
        });
        if let Some(p) = missing {
            let folder = wasl_proto::words::Values::default().folder(&p.name);
            let words = wasl_proto::words::english("error.folder_missing", &folder);
            return Err(EngineError::FolderMissing(words));
        }
        let _ = std::fs::create_dir(root);
        Ok(())
    }

    /// Restores several entries; each one succeeds or fails on its own.
    pub async fn restore_bin_entries(&self, ids: &[String]) -> Result<RestoreResult> {
        let ids = self.with_folder_contents(ids)?;
        let mut restored = Vec::new();
        let mut failed = Vec::new();
        for id in &ids {
            match self.restore_one(id).await {
                Ok(b) => restored.push(b),
                Err(e) => failed.push(RestoreFailure {
                    entry_id: id.clone(),
                    message: e.to_string(),
                }),
            }
        }
        Ok(RestoreResult { restored, failed })
    }

    /// The entries to restore, with what was deleted along with each folder among them: the
    /// deletions under it, on the same side, binned within ten minutes of it (one sync's deletion;
    /// older versions of a file stay in the bin).
    /// Folders come before what is inside them.
    fn with_folder_contents(&self, ids: &[String]) -> Result<Vec<String>> {
        const SAME_DELETION_MS: i64 = 10 * 60 * 1000;
        let store = self.store.lock();
        let mut out: Vec<(usize, String)> = Vec::new();
        for id in ids {
            let Some(b) = store.bin_entry(id)? else {
                out.push((0, id.clone()));
                continue;
            };
            let depth = b.entry.key.matches('/').count();
            out.push((depth, id.clone()));
            let prefix = format!("{}/", b.entry.key);
            for other in store.bin_entries(Some(&b.entry.pair_id))? {
                let e = &other.entry;
                if e.side == b.entry.side
                    && e.reason == "DELETED"
                    && e.key.starts_with(&prefix)
                    && (e.deleted_at - b.entry.deleted_at).abs() <= SAME_DELETION_MS
                {
                    out.push((e.key.matches('/').count(), e.id.clone()));
                }
            }
        }
        out.sort_by_key(|(depth, _)| *depth);
        let mut seen = std::collections::HashSet::new();
        Ok(out
            .into_iter()
            .filter_map(|(_, id)| seen.insert(id.clone()).then_some(id))
            .collect())
    }

    /// Undo for the restore snackbar: puts the restored files back into the bin.
    pub async fn undo_bin_restore(&self, restored: &[BinEntry]) -> Result<()> {
        // Of a folder forgotten since (removed, and then cleaned up): its files stay where they
        // were put, and that is said after the others went back.
        let mut forgotten = None;
        for b in restored {
            let pair = match self.bin_pair(&b.entry.pair_id) {
                Ok(pair) => pair,
                Err(e) => {
                    forgotten.get_or_insert(e);
                    continue;
                }
            };
            match b.entry.side {
                BinSide::Local => {
                    let fs = self.env.local_fs(&pair)?;
                    let rel = self.local_rel_of_binned(&pair, &b.entry)?;
                    // The restored file may have been edited since.
                    let reason = match b.entry.reason.as_str() {
                        OVERWRITTEN => "RESTORED_VERSION",
                        other => other,
                    };
                    self.bin_local_file(&pair, &fs, &b.entry.key, &rel, reason)
                        .await?;
                }
                BinSide::Drive => {
                    // Of a removed pair, only this device's bin is Wasl's.
                    let Ok(pair) = self.pair(&b.entry.pair_id) else {
                        continue;
                    };
                    if let Some(id) = &b.entry.remote_file_id {
                        self.env.remote(&pair)?.trash(id).await?;
                        self.store.lock().add_to_bin(&NewBinEntry {
                            id: new_id(self.clock.as_ref()),
                            ..b.entry.clone()
                        })?;
                    }
                }
            }
        }
        forgotten.map_or(Ok(()), Err)
    }

    /// Irreversible: removes the files for good (Drive files leave Drive's bin too). One that can't
    /// go now (in use, or its account can't be reached) stays listed and keeps no other: the first
    /// such error is returned at the end.
    pub async fn delete_bin_forever(&self, ids: &[String]) -> Result<u32> {
        let mut n = 0;
        let mut failed = None;
        let mut unreachable = std::collections::HashSet::new();
        for id in ids {
            let Some(b) = self.store.lock().bin_entry(id)? else {
                continue;
            };
            // Drive isn't asked again for each of a pair's files once it couldn't be reached.
            let on_drive = b.entry.side == BinSide::Drive;
            if on_drive && unreachable.contains(&b.entry.pair_id) {
                continue;
            }
            if let Err(e) = self.delete_binned(&b.entry).await {
                use wasl_core::ErrorKind::{Auth, Locked, Network, RateLimit, Server};
                if on_drive && matches!(e.kind(), Auth | Locked | Network | RateLimit | Server) {
                    unreachable.insert(b.entry.pair_id.clone());
                }
                failed.get_or_insert(e);
                continue;
            }
            self.store.lock().remove_from_bin(id)?;
            n += 1;
        }
        failed.map_or(Ok(n), Err)
    }

    async fn delete_binned(&self, e: &NewBinEntry) -> Result<()> {
        let Ok(pair) = self.bin_pair(&e.pair_id) else {
            return Ok(());
        };
        match e.side {
            BinSide::Local => {
                let fs = self.env.local_fs(&pair)?;
                let loc = e.location.clone();
                blocking(&fs, move |fs| fs.purge_from_bin(&loc)).await?;
            }
            BinSide::Drive => {
                // Of a removed pair only the entry goes: Drive empties its own bin.
                if let Some(rid) = &e.remote_file_id
                    && self.pair(&e.pair_id).is_ok()
                {
                    self.env.remote(&pair)?.delete_permanently(rid).await?;
                }
            }
        }
        Ok(())
    }

    pub async fn empty_bin(&self) -> Result<u32> {
        let ids: Vec<String> = self
            .store
            .lock()
            .bin_entries(None)?
            .into_iter()
            .map(|b| b.entry.id)
            .collect();
        self.delete_bin_forever(&ids).await
    }

    /// [`Engine::empty_bin`] only while the bin still holds the `expected` number of items: what
    /// the person was shown. One read decides and names what is deleted, so a file binned while
    /// it empties stays. `Ok(Err(count))`, with nothing deleted, when the bin holds `count`.
    ///
    /// `shown` names those items, when the caller can: a count alone misses one that came as
    /// another went. An item that isn't among them keeps everything.
    pub async fn empty_bin_expecting(
        &self,
        expected: u32,
        shown: Option<&[String]>,
    ) -> Result<std::result::Result<u32, u32>> {
        let ids: Vec<String> = self
            .store
            .lock()
            .bin_entries(None)?
            .into_iter()
            .map(|b| b.entry.id)
            .collect();
        let held = u32::try_from(ids.len()).unwrap_or(u32::MAX);
        let unseen = shown.is_some_and(|shown| {
            let shown: std::collections::HashSet<&String> = shown.iter().collect();
            ids.iter().any(|id| !shown.contains(id))
        });
        if held != expected || unseen {
            return Ok(Err(held));
        }
        Ok(Ok(self.delete_bin_forever(&ids).await?))
    }

    /// The device copy's conflict name for a file, as the executor would make it now.
    pub fn conflict_copy_name(&self, name: &str) -> String {
        conflict_name(name, &self.config.device_name, &self.clock.stamp())
    }
}

/// What became of a Google file that was to come back.
enum GoogleFile {
    /// In its place again.
    Back,
    /// Gone for good, in another place, or another item has its place.
    Elsewhere,
    /// Drive didn't put it back: its folder is in the bin itself, or it isn't this account's to restore.
    MayBeInBin,
}

/// Takes the Google file of the export `b` out of Drive's bin. An error is one that may pass.
async fn google_file_back(p: &crate::engine::Prepared, b: &BaselineEntry) -> Result<GoogleFile> {
    let Some(id) = &b.remote_id else {
        return Ok(GoogleFile::Elsewhere);
    };
    if p.listed.contains_key(id) || p.input.remote.contains_key(&b.key) {
        return Ok(GoogleFile::Elsewhere);
    }
    let Some(folder) = p.remote_ids.get(parent_of(&b.key)) else {
        // Its folder is gone from Drive: out of the bin alone, it would be in no place of this pair.
        return Ok(match p.remote.whereabouts(id).await? {
            Whereabouts::In(_) => GoogleFile::Elsewhere,
            _ => GoogleFile::MayBeInBin,
        });
    };
    let back = async {
        p.remote.untrash(id).await?;
        let folder = p.remote.real_id(folder).await?;
        Ok::<_, wasl_drive::DriveError>(match p.remote.whereabouts(id).await? {
            Whereabouts::In(folders) if folders.contains(&folder) => GoogleFile::Back,
            Whereabouts::In(_) => GoogleFile::Elsewhere,
            _ => GoogleFile::MayBeInBin,
        })
    };
    match back.await.map_err(EngineError::from) {
        Err(e) if e.kind() == wasl_core::ErrorKind::NotFound => Ok(GoogleFile::Elsewhere),
        Err(e) if !e.is_fatal() && !e.kind().transient() => Ok(GoogleFile::MayBeInBin),
        other => other,
    }
}

/// Where `path` is or would be made: what is there of it with its links followed, also a link to
/// something that is gone, then the rest as it is written.
fn real_place(path: &Path) -> PathBuf {
    let mut path = path.to_path_buf();
    // As many links in a row as Linux follows. Two that lead to each other lead nowhere.
    'links: for _ in 0..40 {
        for at in path.ancestors() {
            let rest = path.strip_prefix(at).unwrap_or(Path::new(""));
            if let Ok(there) = at.canonicalize() {
                return there.join(rest);
            }
            if let Ok(to) = std::fs::read_link(at) {
                path = at.parent().unwrap_or(at).join(to).join(rest);
                continue 'links;
            }
        }
        break;
    }
    path
}

/// The nearest folder of `place` that is there.
fn there_of(place: &Path) -> Option<&Path> {
    place.ancestors().find(|at| at.is_dir())
}

/// Whether a folder holds nothing at all. One that can't be read isn't known to.
fn is_empty(folder: &Path) -> bool {
    std::fs::read_dir(folder).is_ok_and(|mut inside| inside.next().is_none())
}

/// Whether two places are one, or one is in the other. Names that differ only in capitals or accents
/// count as one: on many disks they are.
fn near(a: &Path, b: &Path) -> bool {
    let key = |p: &Path| PathBuf::from(wasl_core::identity::name_key(&p.to_string_lossy()));
    let (a, b) = (key(a), key(b));
    a.starts_with(&b) || b.starts_with(&a)
}

/// How long a restore waits for a run of the folder to end.
const RESTORE_WAIT: std::time::Duration = std::time::Duration::from_secs(120);

/// What `plan` would delete, for the person to look at. `between_devices`: what is gone from here
/// would be deleted on the other devices, not on Drive.
pub fn review(plan: &SyncPlan, size_of: impl Fn(&Action) -> u64, between_devices: bool) -> DeletionReview {
    let deletions: Vec<&Action> = plan.actions.iter().filter(|a| a.is_delete()).collect();
    let is_dir = |a: &Action| {
        matches!(
            a,
            Action::DeleteLocal { is_dir: true, .. } | Action::DeleteRemote { is_dir: true, .. }
        )
    };
    let on_drive = |a: &Action| matches!(a, Action::DeleteRemote { .. });
    let dirs: Vec<&str> = deletions.iter().filter(|a| is_dir(a)).map(|a| a.key()).collect();
    let under_deleted_dir = |k: &str| dirs.iter().any(|d| k != *d && k.starts_with(&format!("{d}/")));
    let files: Vec<&&Action> = deletions.iter().filter(|a| !is_dir(a)).collect();
    let mut items = Vec::new();
    for d in deletions
        .iter()
        .filter(|a| is_dir(a) && !under_deleted_dir(a.key()))
    {
        let inside: Vec<&&&Action> = files
            .iter()
            .filter(|f| f.key().starts_with(&format!("{}/", d.key())))
            .collect();
        items.push(PendingDeletion {
            key: d.key().to_owned(),
            name: name_of(d.key()).to_owned(),
            folder: parent_of(d.key()).to_owned(),
            is_dir: true,
            files: inside.len() as u32,
            bytes: inside.iter().map(|f| size_of(f)).sum(),
            on_drive: on_drive(d) && !between_devices,
            on_other_devices: on_drive(d) && between_devices,
        });
    }
    for f in files.iter().filter(|f| !under_deleted_dir(f.key())) {
        items.push(PendingDeletion {
            key: f.key().to_owned(),
            name: name_of(f.key()).to_owned(),
            folder: parent_of(f.key()).to_owned(),
            is_dir: false,
            files: 1,
            bytes: size_of(f),
            on_drive: on_drive(f) && !between_devices,
            on_other_devices: on_drive(f) && between_devices,
        });
    }
    items.sort_by_key(|i| (!i.is_dir, i.key.to_lowercase()));
    let away = files.iter().filter(|f| on_drive(f)).count() as u32;
    DeletionReview {
        summary: plan.summary.clone(),
        files_on_drive: if between_devices { 0 } else { away },
        files_on_device: files.iter().filter(|f| !on_drive(f)).count() as u32,
        bytes: files.iter().map(|f| size_of(f)).sum(),
        files_on_other_devices: if between_devices { away } else { 0 },
        items,
        stop_id: None,
    }
}
