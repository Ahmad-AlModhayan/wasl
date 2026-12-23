//! Running a pair across its route: Drive, this person's devices, or both, as one result.

use crate::Pairs;
use wasl_core::{Route, RunStatus};
use wasl_devices::Devices;
use wasl_engine::{Engine, EngineError, HOLD_MESSAGE, Preview, RunOutcome, STOPPED, Trigger};
use wasl_store::Pair;

/// Why a Devices-only pair didn't run: this device takes no part in device sync now.
pub const DEVICES_OFF: &str = "Device sync is off on this device.";

/// How long the start of a Drive side waits for a run with devices to end.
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
    /// The pair syncs only with devices and this device takes no part in device sync now: it waits.
    pub waits_for_devices: bool,
}

impl PairRun {
    fn drive(outcome: RunOutcome) -> PairRun {
        PairRun {
            drive_message: outcome.message.clone(),
            devices_message: None,
            waits_for_devices: false,
            outcome,
        }
    }

    fn devices(outcome: RunOutcome) -> PairRun {
        PairRun {
            drive_message: None,
            devices_message: outcome.message.clone(),
            waits_for_devices: false,
            outcome,
        }
    }
}

impl Pairs {
    /// Runs the pair once by its route: through Drive, with the connected devices, or both, Drive
    /// first. `devices` is this device in the group, `None` while it takes no part. A pair held for
    /// its preview runs only on [`Trigger::Preview`] (or an approval given before); while only its
    /// Drive side waits for it, the devices part runs alone.
    pub async fn run(
        &self,
        engine: &Engine,
        devices: Option<&Devices>,
        pair_id: &str,
        trigger: Trigger,
    ) -> PairRun {
        let pair = self.store.lock().get_pair(pair_id).ok().flatten();
        if let Some(pair) = pair {
            let drive_waits = pair.status.only_drive_waits();
            if pair.route == Route::Devices || (drive_waits && trigger != Trigger::Preview) {
                return self.run_with_devices_only(devices, &pair, trigger).await;
            }
            // The devices sync all the while: a start pressed during one of their runs takes its
            // turn after it.
            if drive_waits {
                if !engine.wait_turn(pair_id, DEVICES_RUN_WAIT).await {
                    let mut stopped = skipped(STOPPED);
                    stopped.status = RunStatus::Cancelled;
                    return PairRun::drive(stopped);
                }
                // The start was for what the person saw: not for a folder turned off, paused or
                // given another Drive folder while it waited.
                let now = self.store.lock().get_pair(pair_id).ok().flatten();
                let same = now.is_some_and(|now| {
                    now.enabled
                        && (pair.paused || !now.paused)
                        && now.status.hold_for_preview
                        && now.status.drive_waits
                        && !wasl_store::repointed(&pair, &now)
                });
                if !same {
                    return PairRun::drive(skipped(HOLD_MESSAGE));
                }
            }
        }
        let drive = engine.sync(pair_id, trigger).await;
        let Some(devices) = devices else {
            return PairRun::drive(drive);
        };
        // Stop, or a pause during the Drive part, stops the whole run.
        if drive.status == RunStatus::Cancelled {
            return PairRun::drive(drive);
        }
        // Read again: Drive may have run for hours, and the pair may have been turned off, moved
        // or unshared since.
        let pair = self.store.lock().get_pair(pair_id).ok().flatten();
        let Some(pair) = pair.filter(|p| p.route == Route::DriveAndDevices && stopped(p, trigger).is_none())
        else {
            return PairRun::drive(drive);
        };
        let with_devices = devices.sync_pair(&pair, trigger).await;
        PairRun {
            drive_message: drive.message.clone(),
            devices_message: with_devices.message.clone(),
            waits_for_devices: false,
            outcome: merge(drive, with_devices),
        }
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

    async fn run_with_devices_only(
        &self,
        devices: Option<&Devices>,
        pair: &Pair,
        trigger: Trigger,
    ) -> PairRun {
        if let Some(why) = stopped(pair, trigger) {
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
        }
        PairRun::devices(devices.sync_pair(pair, trigger).await)
    }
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

/// Drive's outcome, with a devices failure counted as partial and the devices part's message after
/// Drive's, unless both say the same (a pair held for its preview).
fn merge(drive: RunOutcome, devices: RunOutcome) -> RunOutcome {
    let mut out = drive;
    if matches!(devices.status, RunStatus::Failed | RunStatus::Partial) && out.status == RunStatus::Success {
        out.status = RunStatus::Partial;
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
