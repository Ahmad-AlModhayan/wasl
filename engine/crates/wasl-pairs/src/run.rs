//! Running a pair across its route: Drive, this person's devices, or both, as one result.

use crate::Pairs;
use std::collections::HashMap;
use wasl_core::{Route, RunStatus, SyncMode};
use wasl_devices::Devices;
use wasl_engine::{
    Clock, DeletionReview, Engine, EngineError, HOLD_MESSAGE, Preview, RunOutcome, STOPPED, SystemClock,
    Trigger,
};
use wasl_store::Pair;

/// Why a Devices-only pair didn't run: this device takes no part in device sync now.
pub const DEVICES_OFF: &str = "Device sync is off on this device.";

/// The start of a Drive side didn't come to its turn yet: a run with devices is still going. The
/// start stands, and the pair's next run begins with it.
pub const DRIVE_STARTS_NEXT: &str = "Google Drive starts when the sync with your devices ends";

/// How long the start of a Drive side waits for a run with devices to end before it answers.
const DEVICES_RUN_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// How a pair's run ended across its route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairRun {
    /// The one result the person sees: Drive's for a pair that syncs with both, partial when Drive
    /// succeeded and the devices part didn't, with both messages.
    pub outcome: RunOutcome,
    /// What each part said, apart, for an app that words the engine's messages itself.
    pub drive_message: Option<String>,
    pub devices_message: Option<String>,
    /// How the Drive part ended; `None` when this run had none.
    pub drive: Option<RunOutcome>,
    /// How the devices part ended; `None` when this run had none that ended (it was
    /// stopped before that, say, or the pair syncs only with Drive).
    pub devices: Option<RunOutcome>,
    /// The pair syncs only with devices and this device takes no part in device sync now: it waits.
    pub waits_for_devices: bool,
}

impl PairRun {
    fn drive(outcome: RunOutcome) -> PairRun {
        PairRun {
            drive_message: outcome.message.clone(),
            devices_message: None,
            drive: Some(outcome.clone()),
            devices: None,
            waits_for_devices: false,
            outcome,
        }
    }

    fn devices(outcome: RunOutcome) -> PairRun {
        PairRun {
            drive_message: None,
            devices_message: outcome.message.clone(),
            drive: None,
            devices: Some(outcome.clone()),
            waits_for_devices: false,
            outcome,
        }
    }

    /// The same, when the devices had their turn `before` the Drive part and none after it.
    fn after(self, before: Option<RunOutcome>) -> PairRun {
        PairRun {
            devices: before,
            ..self
        }
    }
}

/// A run of a pair, also one whose caller drops it: a stop takes back what is left of the person's answers
/// for the devices, whichever part was on. Without one (the app closes, the system ends a worker) they
/// stand, as Drive's do.
struct Stopped<'a> {
    pairs: &'a Pairs,
    pair_id: &'a str,
    stop: std::sync::Arc<wasl_engine::CancelToken>,
    finished: bool,
}

impl Stopped<'_> {
    fn take_answers_back(&self) {
        let s = self.pairs.store.lock();
        if self.stop.is_cancelled()
            && s.take_answers_back(self.pair_id).unwrap_or(false)
            && let Ok(Some(pair)) = s.get_pair(self.pair_id)
        {
            let nothing = wasl_core::PlanSummary::default();
            let _ = wasl_engine::settle_stop(&s, &pair, &nothing, SystemClock.now_ms());
        }
    }
}

impl Drop for Stopped<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.take_answers_back();
        }
    }
}

impl Pairs {
    /// Runs the devices part of a pair alone, for an app that runs Drive's itself. Turned off, or
    /// paused and not started by the person, it doesn't run.
    pub async fn run_devices_part(&self, devices: &Devices, pair: &Pair, trigger: Trigger) -> RunOutcome {
        match stopped(pair, trigger) {
            Some(why) => {
                self.end_answer(pair);
                skipped(why)
            }
            None => devices.sync_pair(pair, trigger).await,
        }
    }

    /// The devices part a person's answer was for doesn't come: the answer ends with this run, and the
    /// question is asked again.
    fn end_answer(&self, pair: &Pair) {
        let s = self.store.lock();
        if s.device_holds(&pair.id).is_ok_and(|h| h.here_answer.is_some()) {
            let _ = s.drop_answer_here(&pair.id);
            let nothing = wasl_core::PlanSummary::default();
            let _ = wasl_engine::settle_stop(&s, pair, &nothing, SystemClock.now_ms());
        }
    }

    /// Whether a start of the pair's Drive side has to wait for a run with devices that is on now. It
    /// is saved as started then ([`wasl_store::PairStatus::drive_start_waits`]), so the folder's
    /// status says so at once and the start isn't lost. [`Pairs::run`] asks this itself; a service
    /// asks first, to tell its apps.
    pub fn start_waits(&self, engine: &Engine, pair_id: &str) -> bool {
        let s = self.store.lock();
        let waits = matches!(s.get_pair(pair_id), Ok(Some(p)) if p.enabled && p.status.only_drive_waits());
        waits
            && engine.pair_locks().is_held(pair_id)
            && s.set_approve_once(pair_id).is_ok()
            // For what its preview showed, also when its run comes after a restart.
            && engine.start_from_preview(&s, pair_id).is_ok()
    }

    /// Runs the pair once by its route: through Drive, with the connected devices, or both, Drive
    /// first. Until the first sync with a Drive side added beside devices went through, the devices
    /// go before it too: what they deleted is not sent to Drive. `devices` is this device in the
    /// group, `None` while it takes no part. A pair held for its preview runs only on
    /// [`Trigger::Preview`] (or an approval given before); while only its Drive side waits for it,
    /// the devices part runs alone.
    pub async fn run(
        &self,
        engine: &Engine,
        devices: Option<&Devices>,
        pair_id: &str,
        trigger: Trigger,
    ) -> PairRun {
        let mut part = Stopped {
            pairs: self,
            pair_id,
            stop: engine.stop_pressed(pair_id),
            finished: false,
        };
        let done = self.run_parts(engine, devices, pair_id, trigger).await;
        part.finished = true;
        // A start that takes its turn after a run of the devices still has its run to come.
        let waits = done.outcome.message.as_deref() == Some(DRIVE_STARTS_NEXT);
        if done.outcome.status == RunStatus::Cancelled {
            // Whichever part was on: the devices part takes its own back ([`Devices::sync_pair`]).
            part.take_answers_back();
        } else if (done.devices.is_none() || done.waits_for_devices) && !waits {
            let pair = self.store.lock().get_pair(pair_id);
            if let Ok(Some(pair)) = pair {
                self.end_answer(&pair);
            }
        }
        done
    }

    async fn run_parts(
        &self,
        engine: &Engine,
        devices: Option<&Devices>,
        pair_id: &str,
        trigger: Trigger,
    ) -> PairRun {
        let pair = self.store.lock().get_pair(pair_id).ok().flatten();
        let mut before = None;
        if let Some(pair) = pair {
            let starts =
                trigger == Trigger::Preview && pair.status.hold_for_preview && pair.status.drive_waits;
            if pair.route == Route::Devices || (pair.status.only_drive_waits() && !starts) {
                return self.run_with_devices_only(devices, &pair, trigger).await;
            }
            // The devices sync all the while: a start pressed during one of their runs takes its
            // turn after it.
            if starts {
                self.start_waits(engine, pair_id);
            }
            let first = stopped(&pair, trigger).is_none()
                && matches!(self.store.lock().first_drive_sync(pair_id), Ok(true));
            let ready = engine.unless_stopped(pair_id, async {
                let locks = engine.pair_locks();
                !starts || locks.acquire_within(pair_id, DEVICES_RUN_WAIT).await.is_some()
            });
            let stop = engine.stop_pressed(pair_id);
            let mut ready = ready.await;
            if let (Some(true), true, Some(devices)) = (ready, first, devices) {
                // Not dropped by a stop: it ends by itself, between two files.
                before = Some(devices.sync_pair(&pair, trigger).await);
                ready = (!stop.is_cancelled()).then_some(true);
            }
            match ready {
                None => {
                    let mut stopped = skipped(STOPPED);
                    stopped.status = RunStatus::Cancelled;
                    return PairRun::drive(stopped).after(before);
                }
                Some(false) => return PairRun::drive(skipped(DRIVE_STARTS_NEXT)),
                Some(true) => {}
            }
            if starts {
                // The start was for what the person saw: not for a folder turned off, paused or
                // given another Drive folder while it waited.
                let s = self.store.lock();
                let same = s.get_pair(pair_id).ok().flatten().is_some_and(|now| {
                    now.enabled
                        && (pair.paused || !now.paused)
                        && now.status.hold_for_preview
                        && now.status.drive_waits
                        && !wasl_store::repointed(&pair, &now)
                });
                if !same {
                    let _ = s.drop_waiting_start(pair_id);
                    return PairRun::drive(skipped(HOLD_MESSAGE)).after(before);
                }
            }
        }
        let stop = engine.stop_pressed(pair_id);
        let mut drive = engine.sync(pair_id, trigger).await;
        let Some(devices) = devices else {
            return PairRun::drive(drive);
        };
        // Stop, or a pause during the Drive part, stops the whole run.
        if drive.status == RunStatus::Cancelled {
            return PairRun::drive(drive).after(before);
        }
        // Read again: Drive may have run for hours, and the pair may have been turned off, moved
        // or unshared since.
        let pair = self.store.lock().get_pair(pair_id).ok().flatten();
        let Some(pair) = pair.filter(|p| p.route == Route::DriveAndDevices && stopped(p, trigger).is_none())
        else {
            return PairRun::drive(drive).after(before);
        };
        // A run that went through but for some items (a file a program holds open, one Drive refuses)
        // leaves those as they are, run after run: only what the devices change now counts below.
        let left = if drive.status == RunStatus::Partial {
            self.apart_from_drive(&pair).await
        } else {
            HashMap::new()
        };
        if stop.is_cancelled() {
            return PairRun::drive(drive).after(before);
        }
        let with_devices = devices.sync_pair(&pair, trigger).await;
        // What the devices deleted or replaced here reaches Drive in this same run. Left for the next
        // one, it would be undone by a device that starts with this Drive folder meanwhile, and the two
        // could go on deleting and sending the file, or exchanging its two versions, by turns.
        // Only after a run that Drive went through with. One that failed would fail again (signed out,
        // no network, Drive full), and the next one that works sends it. One that stopped to ask waits
        // for the person's answer, and one that was skipped wasn't to run: nothing starts Drive here
        // that the person's own choices hold back.
        let (deleted, received) = with_devices
            .summary
            .as_ref()
            .map_or((false, false), |s| (s.delete_local > 0, s.downloads > 0));
        let deleted = deleted
            && pair.propagate_deletions
            && matches!(pair.method, SyncMode::TwoWay | SyncMode::UploadMirror);
        let went = matches!(drive.status, RunStatus::Success | RunStatus::Partial);
        // It asked about deletions here, and the devices have brought deletions since: the person may
        // have agreed to the same ones on another device. Drive judges again what is left of them.
        let here = |s: &wasl_core::PlanSummary| s.blocked_side == Some(wasl_core::BlockSide::Device);
        let agreed_elsewhere = drive.status == RunStatus::Blocked
            && with_devices.summary.as_ref().is_some_and(|s| s.delete_local > 0)
            && drive.summary.as_ref().is_some_and(here);
        if agreed_elsewhere || went && (deleted || (received && self.replaced_here(&pair, &left).await)) {
            // Not as a start from the preview: that would approve deletions nobody has seen.
            let again = match trigger {
                Trigger::Preview => Trigger::Manual,
                other => other,
            };
            // Stopped, paused, turned off or moved while the devices synced: Drive is left alone.
            let now = self.store.lock().get_pair(pair_id).ok().flatten();
            let wanted = !stop.is_cancelled()
                && now.is_some_and(|now| {
                    stopped(&now, trigger).is_none()
                        && (pair.paused || !now.paused)
                        && now.route == pair.route
                        && !wasl_store::repointed(&pair, &now)
                });
            if wanted {
                drive = then(drive, engine.sync(pair_id, again).await);
            }
        }
        // Their turn before Drive counts when they had none after it.
        let with_devices = match before {
            Some(b) if with_devices.status == RunStatus::Skipped && b.status != RunStatus::Skipped => b,
            _ => with_devices,
        };
        PairRun {
            drive_message: drive.message.clone(),
            devices_message: with_devices.message.clone(),
            drive: Some(drive.clone()),
            devices: Some(with_devices.clone()),
            waits_for_devices: false,
            outcome: merge(drive, with_devices),
        }
    }

    /// Whether a file here is another one than was last synced with Drive, and wasn't so already in
    /// `left`. Files that only came new don't count: the device they come from sends them, and sent
    /// from here in the same moment they could end up on Drive twice.
    async fn replaced_here(&self, pair: &Pair, left: &HashMap<String, (u64, i64)>) -> bool {
        let uploads = !matches!(
            pair.method,
            SyncMode::DownloadOnly | SyncMode::DownloadThenDelete | SyncMode::DownloadMirror
        );
        uploads
            && self
                .apart_from_drive(pair)
                .await
                .iter()
                .any(|(rel, now)| left.get(rel) != Some(now))
    }

    /// The files here that are other ones than were last synced with Drive, with their size and time.
    async fn apart_from_drive(&self, pair: &Pair) -> HashMap<String, (u64, i64)> {
        let Ok(rows) = self.store.lock().load_baseline(&pair.id) else {
            return HashMap::new();
        };
        let root = std::path::PathBuf::from(&pair.local_root);
        let looked = tokio::task::spawn_blocking(move || {
            let files = rows.into_values().filter(|b| !b.is_dir);
            files
                .filter_map(|b| {
                    let m = std::fs::metadata(root.join(&b.local_rel)).ok()?;
                    let since = |t: std::time::SystemTime| t.duration_since(std::time::UNIX_EPOCH).ok();
                    let changed = m.modified().ok().and_then(since);
                    let changed = changed.map_or(b.local_mtime, |t| t.as_millis() as i64);
                    let now = (m.len(), changed);
                    (now != (b.local_size, b.local_mtime)).then_some((b.local_rel, now))
                })
                .collect()
        });
        looked.await.unwrap_or_default()
    }

    /// The dry run of a pair by its route. One that syncs only with devices is compared with the
    /// connected ones ([`Devices::preview`]); any other as [`Engine::preview`] does, with Drive.
    pub async fn preview(
        &self,
        engine: &Engine,
        devices: Option<&Devices>,
        pair_id: &str,
    ) -> wasl_engine::Result<Preview> {
        let pair = self.store.lock().get_pair(pair_id)?;
        match pair.filter(|p| p.route == Route::Devices) {
            Some(pair) => match devices {
                Some(d) => {
                    let listed = engine.watch_preview(pair_id);
                    d.preview_watched(&pair, listed.watch()).await
                }
                None => Err(EngineError::said("refused.devices_off", Default::default())),
            },
            None => engine.preview(pair_id).await,
        }
    }

    /// Everything the pair's next run would delete, for "Review deletions".
    pub async fn deletion_review(
        &self,
        engine: &Engine,
        devices: Option<&Devices>,
        pair_id: &str,
    ) -> wasl_engine::Result<DeletionReview> {
        let pair = {
            let s = self.store.lock();
            if let Some(review) = wasl_engine::held_deletions(&s, pair_id)? {
                return Ok(review);
            }
            s.get_pair(pair_id)?
        };
        match pair.filter(|p| p.route == Route::Devices) {
            Some(pair) => with(devices)?.deletion_review(&pair).await,
            None => engine.deletion_review(pair_id).await,
        }
    }

    /// Takes back what a stopped run would delete: every file goes back to where it is missing.
    /// Returns how many files came back. `stop_id`: the stop the person saw; if it is another one by now,
    /// nothing is restored.
    pub async fn restore_deletions(
        &self,
        engine: &Engine,
        devices: Option<&Devices>,
        pair_id: &str,
        stop_id: Option<&str>,
    ) -> wasl_engine::Result<u32> {
        let (pair, holds) = {
            let s = self.store.lock();
            if stop_id.is_some() && s.shown_id(pair_id)?.as_deref() != stop_id {
                return Err(EngineError::said("refused.stop_changed", Default::default()));
            }
            (s.get_pair(pair_id)?, s.device_holds(pair_id)?)
        };
        let Some(pair) = pair.filter(|p| p.route != Route::Drive) else {
            return engine.restore_deletions(pair_id).await;
        };
        // Drive's own stop is the one that is shown: files that are gone from here come back from there.
        if pair.route == Route::DriveAndDevices && holds.shown.is_none() {
            return engine.restore_deletions(pair_id).await;
        }
        with(devices)?.restore_deletions(&pair).await
    }

    async fn run_with_devices_only(
        &self,
        devices: Option<&Devices>,
        pair: &Pair,
        trigger: Trigger,
    ) -> PairRun {
        if let Some(why) = stopped(pair, trigger) {
            self.end_answer(pair);
            return PairRun::devices(skipped(why));
        }
        let held = pair.status.hold_for_preview;
        let Some(devices) = devices else {
            if held && trigger != Trigger::Preview && !pair.status.approve_once {
                return PairRun::devices(skipped(HOLD_MESSAGE));
            }
            return PairRun {
                waits_for_devices: true,
                ..PairRun::devices(skipped(DEVICES_OFF))
            };
        };
        // Starting from the preview is the approval the first sync waits for, as in `Engine::sync`;
        // `Devices::sync_pair` uses it up.
        if held && trigger == Trigger::Preview {
            let s = self.store.lock();
            // Drive added a moment ago: this start was not for its side.
            let same = matches!(s.get_pair(&pair.id), Ok(Some(p)) if p.route == Route::Devices);
            if let Err(e) = if same {
                s.set_approve_once(&pair.id)
            } else {
                Ok(())
            } {
                return PairRun::devices(skipped(&e.to_string()));
            }
        } else if trigger == Trigger::Preview {
            // Started from a preview that shows the stop: that is the answer to it, as with Drive.
            let shown = self
                .store
                .lock()
                .device_holds(&pair.id)
                .ok()
                .and_then(|h| h.shown);
            if shown.is_some_and(|s| devices.in_preview(pair, &s.at))
                && let Err(e) = self.store.lock().approve_shown(&pair.id, None)
            {
                return PairRun::devices(skipped(&e.to_string()));
            }
        }
        PairRun::devices(devices.sync_pair(pair, trigger).await)
    }
}

/// This device in the group, or why nothing can be done with the others.
fn with(devices: Option<&Devices>) -> wasl_engine::Result<&Devices> {
    devices.ok_or_else(|| EngineError::said("refused.devices_off", Default::default()))
}

/// Why the person's own switches keep the pair from running, by the rule `Engine::sync` applies.
fn stopped(pair: &Pair, trigger: Trigger) -> Option<&str> {
    if !pair.enabled {
        return Some("Turned off");
    }
    (pair.paused && !trigger.manual()).then(|| pair.pause_reason.as_deref().unwrap_or("Paused"))
}

fn skipped(message: &str) -> RunOutcome {
    RunOutcome {
        run_id: String::new(),
        status: RunStatus::Skipped,
        message: Some(message.to_owned()),
        summary: None,
        error_kind: None,
        blocker: None,
    }
}

/// The outcome of a run's two passes with Drive: how things stand after the second, with what both
/// did. A second pass that didn't run changes nothing.
fn then(first: RunOutcome, second: RunOutcome) -> RunOutcome {
    match second.status {
        RunStatus::Skipped => first,
        // The first did nothing but ask.
        _ if first.status == RunStatus::Blocked => second,
        RunStatus::Success | RunStatus::Partial => {
            // What failed in the first pass is in the second one's counts again: not added twice.
            let retried = first.status == RunStatus::Partial;
            let both = |a: u64, b: u64| if retried { a.max(b) } else { a + b };
            let few = |a: u32, b: u32| both(a.into(), b.into()).try_into().unwrap_or(u32::MAX);
            let mut summary = first.summary.clone();
            if let (Some(all), Some(more)) = (&mut summary, &second.summary) {
                all.uploads = few(all.uploads, more.uploads);
                all.upload_bytes = both(all.upload_bytes, more.upload_bytes);
                all.delete_remote = few(all.delete_remote, more.delete_remote);
            }
            let last = if first.status == second.status && !retried {
                first
            } else {
                second
            };
            RunOutcome { summary, ..last }
        }
        _ => second,
    }
}

/// Drive's outcome, with a devices failure counted as partial and the devices part's message after
/// Drive's, unless both say the same (a pair held for its preview).
fn merge(drive: RunOutcome, devices: RunOutcome) -> RunOutcome {
    let mut out = drive;
    // One question for both: said once.
    if devices.status == RunStatus::Blocked && out.status == RunStatus::Blocked {
        return out;
    }
    // The devices stopped to ask: that is what the person has to see of this run.
    if devices.status == RunStatus::Blocked && !matches!(out.status, RunStatus::Blocked | RunStatus::Failed) {
        return devices;
    }
    if matches!(devices.status, RunStatus::Failed | RunStatus::Partial) && out.status == RunStatus::Success {
        out.status = RunStatus::Partial;
        // A passing cause is retried only for a pair whose runs are the devices' own.
        out.error_kind = devices.error_kind.filter(|k| !k.transient());
    }
    if let Some(m) = devices.message
        && out.message.as_deref() != Some(m.as_str())
    {
        out.message = Some(match out.message.take() {
            Some(d) => format!("{d} Devices: {m}"),
            None => format!("Devices: {m}"),
        });
    }
    out
}
