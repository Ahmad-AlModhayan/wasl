//! One status per folder, decided once (issue #29).
//!
//! The engine works out each synced folder's state here, with one rule set, and the daemon, the
//! command line (`wasl status --json`) and later the phone binding hand the result out. Every
//! sentence in it is a catalogue entry (`words`): a key, its values, the fix and the words in the
//! caller's language, so an agent reads exactly what an app draws and no app words a status itself.
//!
//! What a person sees, in the order the rules look:
//!
//! 1. A folder turned off is **off**.
//! 2. Something that waits for the person is **needs you**: a sign-in that ended, the first preview
//!    a new folder waits for, a stopped plan that waits for a yes, files changed in two places, a
//!    full local disk. A folder held for its first preview is "needs you", not "waiting".
//! 3. A folder syncing now is **syncing**.
//! 4. A paused folder is **waiting** because it is paused, whatever its last run said.
//! 5. The last run says the rest. A run that failed for a lasting reason (signed out, the Drive
//!    folder gone, a full disk) is **needs you** at once. One that couldn't reach Google (or Google
//!    was busy) is **waiting** while the engine retries it (`retry`), and **needs you** once the
//!    retry policy gives up; any other failure is **failed**. A run that moved some files and not
//!    others is **partly synced**, never "synced" and never "failed".
//! 6. An offline device, or conditions that hold the next run, are **waiting**.
//! 7. Otherwise the folder is **synced**.
//!
//! The whole-app state ([`overall_status`]) is worked out from the folder statuses by the same rules.

use crate::conditions::Blocker;
use crate::model::FindBy;
use crate::plan_words::failure_values;
use crate::retry::{self, RetryInfo, RetryPolicy};
use crate::run::{ErrorKind, RunStatus};
use crate::store::{Pair, RunRecord, RunStats};
use crate::words::{self, Lang, Platform, Rendered, SignInCause, Values};
use serde::{Deserialize, Serialize};

/// How many of a folder's latest runs a status carries.
pub const LAST_RUNS: usize = 3;

/// A folder's state: one closed set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum FolderState {
    Synced,
    Syncing,
    /// Nothing is wrong and nothing is asked of the person; [`FolderStatus::wait`] says why.
    Waiting,
    /// The person has something to do; [`FolderStatus::needs_you`] holds each item.
    NeedsYou,
    /// The last run moved some files and not others.
    PartlySynced,
    /// The last run failed and Wasl can't say what the person should do about it.
    Failed,
    Off,
}

/// Why a [`FolderState::Waiting`] folder waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum WaitReason {
    /// The device is offline, or the last run couldn't reach Google Drive.
    NoNetwork,
    /// The folder's own conditions hold the next run (Wi-Fi, charging, battery, VPN), or its first
    /// sync hasn't come round yet.
    Schedule,
    /// The person paused it.
    Paused,
    /// Google was busy or had a problem; the run tries again on its own.
    Retrying,
    /// A folder that syncs only between devices waits for a device that is offline
    /// ([`FolderStatus::peers`] says which).
    Device,
}

/// Numbers a screen draws beside the words.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct FolderCounts {
    /// Files changed in two places and waiting for the person.
    pub conflicts: u32,
    /// Items the last run did not move (a partial run); 0 otherwise.
    pub not_moved: u32,
    /// What the last run left alone on purpose, ignore rules included (a left-out folder counts
    /// once); None before the first finished run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<u32>,
}

/// One of the folder's latest runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct LastRun {
    pub run_id: String,
    pub status: RunStatus,
    pub trigger: String,
    pub started_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<i64>,
    pub stats: RunStats,
    /// What a partial or failed run says, from the catalogue; absent for a run that went well.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub words: Option<Rendered>,
}

/// A folder's status: the state, why, what needs the person, and the numbers and runs behind it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct FolderStatus {
    pub pair_id: String,
    /// The folder's name, as the words use it.
    pub name: String,
    pub state: FolderState,
    /// Why, for a waiting folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<WaitReason>,
    /// The condition holding the next run, for a folder waiting on one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocker: Option<Blocker>,
    /// For a folder whose last run failed for a passing reason: which try failed, how many the engine
    /// makes and when the next one is (`retry`). Absent otherwise; the apps keep no count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<RetryInfo>,
    /// The headline: one catalogue entry for the state.
    pub words: Rendered,
    /// The state in a word or two (`overall.*`), for a row or a badge. None from an older daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ffi", uniffi(default = None))]
    pub short: Option<Rendered>,
    /// Each thing that needs the person, most urgent first. A failed folder holds its one failure
    /// here too, so the count of items and the overall state agree.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub needs_you: Vec<Rendered>,
    pub counts: FolderCounts,
    /// When the last run that moved everything finished, milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_synced_at: Option<i64>,
    /// The latest runs, newest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub last_runs: Vec<LastRun>,
    /// The other devices the folder is shared with, and where each stands now. Empty for a folder
    /// that isn't shared. Added by [`with_peers`], never by [`folder_status`] (which knows no devices).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub peers: Vec<FolderPeer>,
    /// How the folder's devices find each other. Set by [`with_route`]; automatic otherwise.
    #[serde(default, skip_serializing_if = "FindBy::is_automatic")]
    pub find_by: FindBy,
    /// One sentence for a folder whose chosen way leads to none of its devices now
    /// (`folder.none_at_home`, `folder.none_on_tailscale`, `folder.none_at_address`),
    /// or that one of them is kept from it by the way chosen on one side only
    /// (`folder.asked_another_way`, `folder.refused_way`), or that this device was removed
    /// (`folder.device_removed`, `folder.device_removed_add`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_note: Option<Rendered>,
}

impl FolderStatus {
    /// The same status in another language: every sentence is worded again from its key and values.
    /// The keys, values, fixes and Details are the ones it already has.
    pub fn in_lang(&self, lang: Lang) -> FolderStatus {
        let mut s = self.clone();
        s.words = self.words.in_lang(lang);
        s.short = self.short.as_ref().map(|r| r.in_lang(lang));
        s.needs_you = self.needs_you.iter().map(|r| r.in_lang(lang)).collect();
        s.route_note = self.route_note.as_ref().map(|r| r.in_lang(lang));
        for run in &mut s.last_runs {
            run.words = run.words.as_ref().map(|r| r.in_lang(lang));
        }
        s
    }
}

/// The pause reason the engine stores when it pauses a pair because the account's Drive is full.
pub const DRIVE_FULL_PAUSE: &str = "Your Google Drive is full";

/// One folder's state in the whole app's short words, plus "Off", which only a folder can be.
fn short_words(status: &FolderStatus, lang: Lang) -> Rendered {
    let key = match status.state {
        FolderState::Off => "overall.off",
        FolderState::Synced => "overall.synced",
        FolderState::Syncing => "overall.syncing",
        FolderState::Waiting if status.wait == Some(WaitReason::Paused) => "overall.paused",
        FolderState::Waiting => "overall.waiting",
        FolderState::PartlySynced => "overall.partly_synced",
        FolderState::NeedsYou | FolderState::Failed => "overall.needs_you",
    };
    words::render(key, &Values::default(), lang, None, &[], &mut |_| {})
}

/// What the engine knows about one folder when it decides.
pub struct Facts<'a> {
    pub pair: &'a Pair,
    /// A run is in flight.
    pub running: bool,
    pub open_conflicts: u32,
    /// The pair's Google account must sign in again.
    pub signed_out: bool,
    /// Why, when the engine knows; none reads as Google no longer accepting the sign-in.
    pub sign_in_cause: Option<SignInCause>,
    /// What holds the next run on this device now (offline, Wi-Fi only, …).
    pub blocker: Option<Blocker>,
    /// Free bytes on the drive holding the folder; None when it can't be told.
    pub free_bytes: Option<u64>,
    /// Files the last finished run left alone on purpose.
    pub skipped: Option<u32>,
    /// The folder's latest runs, newest first.
    pub runs: &'a [RunRecord],
}

/// What a run of `pair` says about how it ended, for a list of runs: worded as the folder's status
/// words its latest ones, from the kind and the cause the run kept. `None` for a run that went well.
pub fn run_words(pair: &Pair, run: &RunRecord, lang: Lang) -> Option<Rendered> {
    outcome_words(Platform::current(), pair, run, run.message.as_deref(), None, lang)
}

/// The one place a run's outcome is worded. `failed`: the entry of a failed run where it is known
/// already (`Some(None)`: known to be none); else it comes from the kind the run kept. A run stored
/// before runs kept it (issue #57) reads as the fallback, quietly.
fn outcome_words(
    platform: Platform,
    pair: &Pair,
    run: &RunRecord,
    cause: Option<&str>,
    failed: Option<Option<&'static str>>,
    lang: Lang,
) -> Option<Rendered> {
    let values = Values::default().folder(pair.name.clone());
    // A pair that is gone has no folder to shorten in the Details.
    let roots: Vec<&str> = Some(pair.local_root.as_str())
        .filter(|r| !r.is_empty())
        .into_iter()
        .collect();
    let secrets: Vec<&str> = pair.account_id.as_deref().into_iter().collect();
    let mut say = |key: &str, values: &Values, raw: Option<&str>| {
        words::render_with(key, values, lang, raw, &roots, &secrets, &mut |_| {})
    };
    match run.status {
        RunStatus::Partial => {
            let n = (run.stats.errors > 0).then_some(u64::from(run.stats.errors));
            Some(partial_words(&mut say, &values, n, cause))
        }
        RunStatus::Failed => {
            let key = failed.unwrap_or_else(|| {
                run.error_kind
                    .map(|k| words::classify_for(platform, k, cause.unwrap_or("")))
            });
            Some(say(
                key.unwrap_or(words::FALLBACK),
                &failure_values(&values, cause),
                cause,
            ))
        }
        _ => None,
    }
}

/// Decides one folder's status in `lang`. A cause the catalogue can't name goes to `log` once.
pub fn folder_status(facts: &Facts, lang: Lang, log: &mut dyn FnMut(String)) -> FolderStatus {
    folder_status_for(Platform::current(), facts, lang, log)
}

/// [`folder_status`] for a run whose I/O errors came from `platform`.
pub fn folder_status_for(
    platform: Platform,
    facts: &Facts,
    lang: Lang,
    log: &mut dyn FnMut(String),
) -> FolderStatus {
    let mut status = decide_folder(platform, facts, lang, log);
    status.short = Some(short_words(&status, lang));
    status
}

fn decide_folder(platform: Platform, facts: &Facts, lang: Lang, log: &mut dyn FnMut(String)) -> FolderStatus {
    let pair = facts.pair;
    let st = &pair.status;
    let values = Values::default().folder(pair.name.clone());
    let roots = [pair.local_root.as_str()];
    let secrets: Vec<&str> = pair.account_id.as_deref().into_iter().collect();
    let mut say = |key: &str, values: &Values, raw: Option<&str>| {
        words::render_with(key, values, lang, raw, &roots, &secrets, &mut *log)
    };

    let mut status = FolderStatus {
        pair_id: pair.id.clone(),
        name: pair.name.clone(),
        state: FolderState::Synced,
        wait: None,
        blocker: None,
        retry: None,
        words: say("folder.synced", &values, None),
        short: None,
        needs_you: Vec::new(),
        counts: FolderCounts {
            conflicts: facts.open_conflicts,
            not_moved: 0,
            skipped: facts.skipped,
        },
        last_synced_at: st.last_success_at,
        last_runs: Vec::new(),
        peers: Vec::new(),
        find_by: FindBy::Automatic,
        route_note: None,
    };
    let raw = st.last_error.as_deref();
    let ran = st.last_status;
    let kind = st.last_error_kind.unwrap_or(ErrorKind::Other);
    // The last run's cause as the catalogue names it (a number the system itself printed can make an
    // I/O error a full disk).
    let failed_key =
        (ran == Some(RunStatus::Failed)).then(|| words::classify_for(platform, kind, raw.unwrap_or("")));
    let partial_count = if ran == Some(RunStatus::Partial) {
        raw.and_then(|r| words::partial_count(r).or_else(|| words::files_open_count(r)))
    } else {
        None
    };
    if ran == Some(RunStatus::Partial) {
        status.counts.not_moved = partial_count
            .map(|n| n.min(u64::from(u32::MAX)) as u32)
            .or_else(|| facts.runs.first().map(|r| r.stats.errors).filter(|n| *n > 0))
            .unwrap_or(0);
    }
    status.last_runs = facts
        .runs
        .iter()
        .take(LAST_RUNS)
        .enumerate()
        .map(|(i, r)| {
            // The newest run's cause is kept with the folder.
            let words = if i == 0 {
                outcome_words(platform, pair, r, raw, Some(failed_key), lang)
            } else {
                outcome_words(platform, pair, r, r.message.as_deref(), None, lang)
            };
            LastRun {
                run_id: r.id.clone(),
                status: r.status,
                trigger: r.trigger.clone(),
                started_at: r.started_at,
                ended_at: r.ended_at,
                stats: r.stats.clone(),
                words,
            }
        })
        .collect();

    if !pair.enabled {
        status.state = FolderState::Off;
        status.words = say("folder.off", &values, None);
        return status;
    }

    // What waits for the person whatever the last run said.
    let mut needs: Vec<Rendered> = Vec::new();
    if facts.signed_out {
        needs.push(say(
            facts.sign_in_cause.unwrap_or(SignInCause::Ended).folder_key(),
            &values,
            raw.filter(|_| kind == ErrorKind::Auth),
        ));
    }
    if st.waits_for_preview() {
        needs.push(say("folder.first_preview", &values, None));
    }
    if st.only_drive_waits() {
        needs.push(say("folder.drive_first_preview", &values, None));
        // The devices side runs meanwhile: what stopped it is the person's to see too.
        if ran == Some(RunStatus::Failed) && !kind.transient() {
            let key = failed_key.unwrap_or(words::FALLBACK);
            needs.push(say(key, &failure_values(&values, raw), raw));
        } else if ran == Some(RunStatus::Partial) && retry::plan(st).is_none() {
            needs.push(partial_words(&mut say, &values, partial_count, raw));
        }
    }
    // A question about deletions or a conflict must not hide what else the last run left to the person: a
    // folder that isn't there any more, or names that clash. A paused or running folder says it after that.
    let mut left = None;
    if (st.pending_approval || facts.open_conflicts > 0)
        && needs.is_empty()
        && !(facts.running || pair.paused)
    {
        left = left_by_last_run(platform, facts, &values, failed_key, &mut say);
    }
    if ran == Some(RunStatus::Failed) {
        needs.extend(left.take());
    }
    if st.pending_approval {
        needs.push(say("folder.needs_approval", &values, None));
        // The other thing a sync between devices can leave to the person, in the same run.
        if ran == Some(RunStatus::Blocked)
            && (pair.route == crate::Route::Devices || st.only_drive_waits())
            && let Some(names) = raw.and_then(words::names_clash)
        {
            needs.push(say("folder.names_clash", &values.clone().file(names), raw));
        }
    }
    needs.extend(left);
    if facts.open_conflicts > 0 {
        let v = values.clone().count(u64::from(facts.open_conflicts));
        needs.push(say("folder.conflicts", &v, None));
    }
    if facts.free_bytes == Some(0) && !needs.iter().any(|n| n.key == "error.disk_full") {
        needs.push(say("error.disk_full", &values, None));
    }
    // The engine stopped it, not the person, and only the person can make room on Drive.
    if pair.paused && pair.pause_reason.as_deref() == Some(DRIVE_FULL_PAUSE) {
        needs.push(say(
            "error.quota",
            &values,
            raw.filter(|_| kind == ErrorKind::Quota),
        ));
    }
    if !needs.is_empty() {
        status.state = FolderState::NeedsYou;
        status.words = say("folder.needs_you", &values, None);
        status.needs_you = needs;
        return status;
    }
    if facts.running {
        status.state = FolderState::Syncing;
        status.words = say("folder.syncing", &values, None);
    }
    // After a run that failed the start still stands, and what failed is what there is to say.
    let failed = ran == Some(RunStatus::Failed) && !facts.running;
    if st.drive_start_waits() && !pair.paused && !failed {
        // Said at once: the devices' run it waits for can be a long one.
        if !facts.running {
            status.state = FolderState::Waiting;
            status.wait = Some(WaitReason::Schedule);
        }
        status.words = say("folder.drive_starts_next", &values, None);
        return status;
    }
    if facts.running {
        return status;
    }

    // A paused folder reads paused, whatever its last run said: the person stopped it.
    if pair.paused {
        status.state = FolderState::Waiting;
        status.wait = Some(WaitReason::Paused);
        status.words = say("folder.paused", &values, None);
        return status;
    }

    // The last run says the rest.
    match ran {
        Some(RunStatus::Failed) => {
            let key = failed_key.unwrap_or(words::FALLBACK);
            let transient = kind.transient();
            // A network failure while the device is offline is the offline wait, however many runs
            // it has missed: nothing here is the person's to fix.
            let offline_now = kind == ErrorKind::Network && facts.blocker == Some(Blocker::Offline);
            let retrying = retry::plan(st);
            if transient && (retrying.is_some() || offline_now) {
                status.state = FolderState::Waiting;
                status.retry = retrying;
                if kind == ErrorKind::Network {
                    status.wait = Some(WaitReason::NoNetwork);
                    status.words = say("folder.waiting_no_network", &values, raw);
                } else {
                    status.wait = Some(WaitReason::Retrying);
                    status.words = say(key, &values, raw);
                }
                return status;
            }
            // Wasl has stopped trying (a passing failure that kept failing) or never will (a lasting
            // one): the person has something to do, and the fix is in the entry.
            let item = say(key, &failure_values(&values, raw), raw);
            status.state = if transient || FIXABLE.contains(&key) {
                FolderState::NeedsYou
            } else {
                FolderState::Failed
            };
            status.words = item.clone();
            status.needs_you = vec![item];
            return status;
        }
        // Another device broke it off: only a sync between devices ends in part for a passing cause.
        Some(RunStatus::Partial) if kind.transient() => {
            status.retry = retry::plan(st);
            if status.retry.is_some() {
                status.state = FolderState::Waiting;
                status.wait = Some(WaitReason::Retrying);
                status.words = say("folder.device_retry", &values, raw);
            } else {
                status.state = FolderState::NeedsYou;
                status.words = say("folder.device_gave_up", &values, raw);
                status.needs_you = vec![status.words.clone()];
            }
            return status;
        }
        // A new name helps, trying again doesn't.
        Some(RunStatus::Partial) if raw.and_then(words::names_clash).is_some() => {
            status.state = FolderState::NeedsYou;
            status.words = partial_words(&mut say, &values, partial_count, raw);
            status.needs_you = vec![status.words.clone()];
            return status;
        }
        Some(RunStatus::Partial) => {
            // A Drive run in part has no kind of its own, so only a sync between devices gets here.
            let key = words::classify_for(platform, kind, raw.unwrap_or(""));
            if kind != ErrorKind::Other && FIXABLE.contains(&key) {
                status.state = FolderState::NeedsYou;
                status.words = say(key, &failure_values(&values, raw), raw);
                status.needs_you = vec![status.words.clone()];
                return status;
            }
            let open = raw.and_then(words::files_open_count).is_some();
            if open && st.consecutive_failures >= RetryPolicy::DEFAULT.tries {
                status.state = FolderState::NeedsYou;
                status.words = partial_words(&mut say, &values, partial_count, raw);
                status.needs_you = vec![status.words.clone()];
                return status;
            }
            status.state = FolderState::PartlySynced;
            status.words = partial_words(&mut say, &values, partial_count, raw);
            return status;
        }
        _ => {}
    }

    if let Some(b) = facts.blocker.clone() {
        let offline = b == Blocker::Offline;
        status.state = FolderState::Waiting;
        status.wait = Some(if offline {
            WaitReason::NoNetwork
        } else {
            WaitReason::Schedule
        });
        status.words = say(
            if offline {
                "folder.waiting_no_network"
            } else {
                "folder.waiting_schedule"
            },
            &values,
            None,
        );
        status.blocker = Some(b);
    } else if st.last_success_at.is_none() {
        // Never synced yet, and nothing holds it: its first sync hasn't come round, or no device gave it
        // anything.
        status.state = FolderState::Waiting;
        status.wait = Some(WaitReason::Schedule);
        status.words = say("folder.waiting_schedule", &values, None);
    }
    status
}

/// What the last run left that only the person can put right, for a folder that needs them for
/// something else as well. Alone it is the folder's own state ([`decide_folder`]).
fn left_by_last_run(
    platform: Platform,
    facts: &Facts,
    values: &Values,
    failed_key: Option<&'static str>,
    say: &mut impl FnMut(&str, &Values, Option<&str>) -> Rendered,
) -> Option<Rendered> {
    let st = &facts.pair.status;
    let raw = st.last_error.as_deref();
    let kind = st.last_error_kind.unwrap_or(ErrorKind::Other);
    match st.last_status? {
        RunStatus::Failed if !kind.transient() || retry::plan(st).is_none() => {
            let key = failed_key.unwrap_or(words::FALLBACK);
            Some(say(key, &failure_values(values, raw), raw))
        }
        RunStatus::Partial if !kind.transient() => {
            if raw.and_then(words::names_clash).is_some() {
                return Some(partial_words(say, values, None, raw));
            }
            let key = words::classify_for(platform, kind, raw.unwrap_or(""));
            (kind != ErrorKind::Other && FIXABLE.contains(&key))
                .then(|| say(key, &failure_values(values, raw), raw))
        }
        _ => None,
    }
}

/// The lasting failures a person can do something about; the rest read "failed". A passing failure
/// that the retry policy gave up on needs the person too.
const FIXABLE: &[&str] = &[
    "error.auth",
    "error.permission",
    "error.quota",
    "error.not_found",
    "error.folder_missing",
    "error.locked",
    "error.disk_full",
    "error.disk_quota",
    "error.name_refused",
    "vault.plain_folder",
    "vault.plain_folder_damaged",
    "vault.plain_folder_inside",
];

/// A partial run's words: the count when the message holds one, the first cause as Details.
fn partial_words(
    say: &mut impl FnMut(&str, &Values, Option<&str>) -> Rendered,
    values: &Values,
    count: Option<u64>,
    raw: Option<&str>,
) -> Rendered {
    if let Some(names) = raw.and_then(words::names_clash) {
        return say("folder.names_clash", &values.clone().file(names), raw);
    }
    if let Some(n) = raw.and_then(words::files_open_count) {
        return say("run.file_open", &values.clone().count(n), raw);
    }
    let cause = raw.map(|r| r.split_once(" First: ").map_or(r, |(_, c)| c));
    match count {
        Some(n) => say("run.partial", &values.clone().count(n), cause),
        None => say("run.partial_some", values, cause),
    }
}

/// The whole app's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum OverallState {
    /// No folders yet.
    Idle,
    Synced,
    Syncing,
    Paused,
    Waiting,
    PartlySynced,
    NeedsYou,
}

/// The whole app's status, worked out from the folder statuses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct OverallStatus {
    pub state: OverallState,
    /// The short status words (`overall.*`).
    pub words: Rendered,
    /// The needs-you items across all folders, and what else waits for the person (agent changes
    /// held for a decision, an account that must sign in with no folder on it).
    pub needs_you: u32,
    /// "N things need you", when there are any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needs_you_words: Option<Rendered>,
}

impl OverallStatus {
    /// The same status in another language.
    pub fn in_lang(&self, lang: Lang) -> OverallStatus {
        let mut s = self.clone();
        s.words = self.words.in_lang(lang);
        s.needs_you_words = self.needs_you_words.as_ref().map(|r| r.in_lang(lang));
        s
    }
}

/// Works the whole app's state out of `folders`. `other_items` counts what waits for the person
/// outside any folder (agent changes held, an account to sign in again with no folder showing it).
pub fn overall_status(folders: &[FolderStatus], other_items: u32, lang: Lang) -> OverallStatus {
    use FolderState as F;
    let needs_you = folders.iter().map(|f| f.needs_you.len() as u32).sum::<u32>() + other_items;
    let any = |pred: &dyn Fn(&FolderStatus) -> bool| folders.iter().any(pred);
    let active: Vec<&FolderStatus> = folders.iter().filter(|f| f.state != F::Off).collect();
    let paused = |f: &FolderStatus| f.state == F::Waiting && f.wait == Some(WaitReason::Paused);
    let state = if folders.is_empty() && needs_you == 0 {
        OverallState::Idle
    } else if needs_you > 0 || any(&|f| matches!(f.state, F::NeedsYou | F::Failed)) {
        OverallState::NeedsYou
    } else if any(&|f| f.state == F::Syncing) {
        OverallState::Syncing
    } else if active.iter().all(|f| paused(f)) {
        OverallState::Paused
    } else if any(&|f| f.state == F::PartlySynced) {
        OverallState::PartlySynced
    } else if active.iter().any(|f| f.state == F::Waiting && !paused(f)) {
        OverallState::Waiting
    } else {
        OverallState::Synced
    };
    let key = match state {
        OverallState::Idle => "overall.idle",
        OverallState::Synced => "overall.synced",
        OverallState::Syncing => "overall.syncing",
        OverallState::Paused => "overall.paused",
        OverallState::Waiting => "overall.waiting",
        OverallState::PartlySynced => "overall.partly_synced",
        OverallState::NeedsYou => "overall.needs_you",
    };
    let words = words::render(key, &Values::default(), lang, None, &[], &mut |_| {});
    let needs_you_words = (needs_you > 0).then(|| {
        words::render(
            "status.items_need_you",
            &Values::default().count(u64::from(needs_you)),
            lang,
            None,
            &[],
            &mut |_| {},
        )
    });
    OverallStatus {
        state,
        words,
        needs_you,
        needs_you_words,
    }
}

// ---------------------------------------------------------------- devices (issue #32)

/// An offline device reads "last seen" until it has been out of reach this long (30 days), and
/// "can't reach" after; a device never reached from here reads "can't reach" at once. Milliseconds.
pub const CANT_REACH_AFTER_MS: i64 = 30 * 24 * 3600 * 1000;

/// A device's state: one closed set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum DevicePresence {
    /// Connected now (this device is always online to itself).
    Online,
    /// Connected now, and a folder is syncing with it.
    Syncing,
    /// Offline, but seen recently: [`DeviceStatus::last_seen_at`] says when.
    LastSeen,
    /// Never reached from here, or not for more than [`CANT_REACH_AFTER_MS`].
    CantReach,
}

/// One device in "my devices", its state decided once (docs/STATUS_WORDS.md, `device.*`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct DeviceStatus {
    /// `WASL-XXXX-…`.
    pub id: String,
    pub name: String,
    pub this_device: bool,
    pub state: DevicePresence,
    /// One catalogue entry for the state: the key is stable, the time is in its values.
    pub words: Rendered,
    /// When this device last saw it, Unix milliseconds. For a device online now, when it was
    /// decided. None for a device never reached from here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen_at: Option<i64>,
}

impl DeviceStatus {
    /// The same status in another language: the key, values and state stay.
    pub fn in_lang(&self, lang: Lang) -> DeviceStatus {
        DeviceStatus {
            words: self.words.in_lang(lang),
            ..self.clone()
        }
    }
}

/// What the engine knows about one device when it decides.
pub struct DeviceFacts<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub this_device: bool,
    /// A connection to it is open now.
    pub connected: bool,
    /// A folder is syncing with it now.
    pub syncing: bool,
    /// When it was last connected, Unix milliseconds; None when never.
    pub last_seen_at: Option<i64>,
    /// Now, Unix milliseconds.
    pub now: i64,
}

/// Decides one device's status in `lang`.
pub fn device_status(facts: &DeviceFacts, lang: Lang) -> DeviceStatus {
    let (state, key, count, last_seen_at) = if facts.this_device || facts.connected {
        let state = if facts.syncing {
            DevicePresence::Syncing
        } else {
            DevicePresence::Online
        };
        let key = if facts.syncing {
            "device.syncing"
        } else {
            "device.online"
        };
        (state, key, None, Some(facts.now))
    } else {
        match facts.last_seen_at {
            None => (DevicePresence::CantReach, "device.cant_reach", None, None),
            Some(seen) => {
                let age = (facts.now - seen).max(0);
                let (min, hour, day) = (60_000, 3_600_000, 86_400_000);
                let (key, count) = if age > CANT_REACH_AFTER_MS {
                    ("device.cant_reach", None)
                } else if age < min {
                    ("device.last_seen_now", None)
                } else if age < hour {
                    ("device.last_seen_minutes", Some(age / min))
                } else if age < day {
                    ("device.last_seen_hours", Some(age / hour))
                } else {
                    ("device.last_seen_days", Some(age / day))
                };
                let state = if key == "device.cant_reach" {
                    DevicePresence::CantReach
                } else {
                    DevicePresence::LastSeen
                };
                (state, key, count, Some(seen))
            }
        }
    };
    let mut values = Values::default().device(facts.name);
    if let Some(n) = count {
        values = values.count(n as u64);
    }
    DeviceStatus {
        id: facts.id.to_owned(),
        name: facts.name.to_owned(),
        this_device: facts.this_device,
        state,
        words: words::render(key, &values, lang, None, &[], &mut |_| {}),
        last_seen_at,
    }
}

/// A device a folder is shared with, and where it stands. Only the state: the words with the time
/// are the device's own ([`DeviceStatus`]), so a folder's status doesn't change every minute.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct FolderPeer {
    pub device_id: String,
    pub name: String,
    pub state: DevicePresence,
}

/// Adds the devices a folder is shared with to its status. A folder that syncs only between
/// devices (`only_devices`: no Drive copy keeps it current) and that nothing here holds waits instead
/// for a device that is offline, and says which one: the one last seen recently first, then one
/// that can't be reached. A folder that also syncs with Drive stays synced: its Drive copy is
/// current, and the device catches up when it is back. Either way [`FolderStatus::peers`] lists
/// every device, so a screen can show each one's state.
pub fn with_peers(
    mut status: FolderStatus,
    peers: Vec<FolderPeer>,
    only_devices: bool,
    lang: Lang,
) -> FolderStatus {
    status.peers = peers;
    if nothing_holds(&status) && only_devices {
        let named = [DevicePresence::LastSeen, DevicePresence::CantReach]
            .iter()
            .find_map(|s| status.peers.iter().find(|p| p.state == *s));
        if let Some(p) = named {
            let key = if p.state == DevicePresence::CantReach {
                "folder.cant_reach_device"
            } else {
                "folder.waiting_device"
            };
            let values = Values::default()
                .folder(status.name.clone())
                .device(p.name.clone());
            status.words = words::render(key, &values, lang, None, &[], &mut |_| {});
            status.state = FolderState::Waiting;
            status.wait = Some(WaitReason::Device);
            status.short = Some(short_words(&status, lang));
        }
    }
    status
}

/// Adds, last of all, what the connected devices have of the folder, by their ids. While one of them is
/// `fetching` from this device the folder is syncing, and says to which: nothing in numbers, as how
/// much of it that device has already isn't known here. A folder that syncs only between devices and
/// would read synced waits instead while one lacks something another has: this device, by its name
/// (`here`), or one that is `behind`.
pub fn with_what_they_have(
    mut status: FolderStatus,
    fetching: &[String],
    here: Option<&str>,
    behind: &[String],
    only_devices: bool,
    lang: Lang,
) -> FolderStatus {
    for p in status
        .peers
        .iter_mut()
        .filter(|p| fetching.contains(&p.device_id))
    {
        p.state = DevicePresence::Syncing;
    }
    let first = |ids: &[String]| {
        let named = status.peers.iter().find(|p| ids.contains(&p.device_id));
        named.map(|p| p.name.clone())
    };
    let rests = match status.state {
        FolderState::Synced | FolderState::PartlySynced => true,
        FolderState::Waiting => status.wait != Some(WaitReason::Paused),
        _ => false,
    };
    let (key, device, state, wait) = if let Some(name) = first(fetching).filter(|_| rests) {
        ("folder.sending", name, FolderState::Syncing, None)
    } else if let Some(name) = here
        .map(str::to_owned)
        .or_else(|| first(behind))
        .filter(|_| status.state == FolderState::Synced && only_devices)
    {
        (
            "folder.device_behind",
            name,
            FolderState::Waiting,
            Some(WaitReason::Device),
        )
    } else {
        return status;
    };
    let values = Values::default().folder(status.name.clone()).device(device);
    status.words = words::render(key, &values, lang, None, &[], &mut |_| {});
    status.state = state;
    status.wait = wait;
    status.short = Some(short_words(&status, lang));
    status
}

/// Adds that this device was removed from its group: no device syncs the folder with it any more, and
/// none will when it is back online. `restarted`: Wasl was restarted since, so this device can be added
/// again as it is. A folder that syncs with Drive too goes on, with the sentence as its note.
pub fn with_removal(
    mut status: FolderStatus,
    restarted: bool,
    only_devices: bool,
    lang: Lang,
) -> FolderStatus {
    if status.state == FolderState::Off || status.wait == Some(WaitReason::Paused) {
        return status;
    }
    let key = match restarted {
        true => "folder.device_removed_add",
        false => "folder.device_removed",
    };
    let values = Values::default().folder(status.name.clone());
    let note = words::render(key, &values, lang, None, &[], &mut |_| {});
    if only_devices {
        if status.state != FolderState::NeedsYou {
            status.words = note.clone();
            (status.state, status.wait, status.retry) = (FolderState::NeedsYou, None, None);
            status.blocker = None;
            status.needs_you.clear();
        }
        // First: nothing else helps the folder before this.
        status.needs_you.insert(0, note.clone());
        status.short = Some(short_words(&status, lang));
    }
    status.route_note = Some(note);
    status
}

/// Says of a device that it removed this one, in place of when it was last seen.
pub fn removed_this_device(mut status: DeviceStatus, lang: Lang) -> DeviceStatus {
    let values = Values::default().device(status.name.clone());
    status.words = words::render(
        "device.removed_this_device",
        &values,
        lang,
        None,
        &[],
        &mut |_| {},
    );
    status.state = DevicePresence::CantReach;
    status
}

/// One of a folder's devices is kept from it only by the way its devices are to find each other
/// (`Pair::find_by`), which a person chose on one of the two alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OtherWay {
    /// This device refuses the other one: its changes don't get there.
    RefusedHere,
    /// The other device refuses this one: its changes don't come here.
    RefusedThere,
}

/// Adds, after [`with_route`], that `device` and this one are to find each other another way. Says
/// nothing where the folder already says something about its way, is off or paused.
pub fn with_other_way(
    mut status: FolderStatus,
    device: &str,
    which: OtherWay,
    only_devices: bool,
    lang: Lang,
) -> FolderStatus {
    let off = status.state == FolderState::Off || status.wait == Some(WaitReason::Paused);
    if off || status.route_note.is_some() {
        return status;
    }
    let key = match which {
        OtherWay::RefusedHere => "folder.asked_another_way",
        OtherWay::RefusedThere => "folder.refused_way",
    };
    let values = Values::default().folder(status.name.clone()).device(device);
    let note = words::render(key, &values, lang, None, &[], &mut |_| {});
    waits_with(&mut status, &note, only_devices, lang);
    // The refusal is why that device isn't there, so "when it is back online" would be wrong.
    if which == OtherWay::RefusedThere {
        instead_of_away(&mut status, &note, Some(device), lang);
    }
    status.route_note = Some(note);
    status
}

/// Whether nothing on this device holds the folder: it is synced, or its first sync hasn't come round and
/// nothing is said to keep it. What its devices are up to then says more.
fn nothing_holds(status: &FolderStatus) -> bool {
    let first = status.wait == Some(WaitReason::Schedule) && status.blocker.is_none();
    status.state == FolderState::Synced || (status.state == FolderState::Waiting && first)
}

/// A folder that waits for a device to be back online (for `device`, when given) waits with `note` instead.
fn instead_of_away(status: &mut FolderStatus, note: &Rendered, device: Option<&str>, lang: Lang) {
    let away = ["folder.waiting_device", "folder.cant_reach_device"].contains(&status.words.key.as_str());
    if away && device.is_none_or(|d| status.words.values.device.as_deref() == Some(d)) {
        status.words = note.clone();
        status.short = Some(short_words(status, lang));
    }
}

/// A folder that syncs only between devices and would read synced, or waits for its first sync, waits with
/// `note` instead.
fn waits_with(status: &mut FolderStatus, note: &Rendered, only_devices: bool, lang: Lang) {
    if nothing_holds(status) && only_devices {
        status.words = note.clone();
        status.state = FolderState::Waiting;
        status.wait = Some(WaitReason::Device);
        status.short = Some(short_words(status, lang));
    }
}

/// Adds, after [`with_route`] and [`with_other_way`], that no other device syncs the folder: nothing leaves this
/// device or comes to it, so one that syncs only between devices waits rather than reads synced.
pub fn with_no_device(mut status: FolderStatus, only_devices: bool, lang: Lang) -> FolderStatus {
    if status.peers.is_empty() {
        let values = Values::default().folder(status.name.clone());
        let note = words::render("folder.no_other_device", &values, lang, None, &[], &mut |_| {});
        waits_with(&mut status, &note, only_devices, lang);
    }
    status
}

/// Adds, after [`with_no_device`], that none of the devices the folder is shared with syncs it: `device` is one
/// of them. It was only offered there so far, or is no longer there.
pub fn with_not_there(
    mut status: FolderStatus,
    device: Option<&str>,
    only_devices: bool,
    lang: Lang,
) -> FolderStatus {
    if let Some(device) = device {
        let values = Values::default().folder(status.name.clone()).device(device);
        let note = words::render("folder.not_there", &values, lang, None, &[], &mut |_| {});
        waits_with(&mut status, &note, only_devices, lang);
        instead_of_away(&mut status, &note, None, lang);
    }
    status
}

/// Adds, after [`with_not_there`], that every other device that has the folder still waits for its first preview:
/// `device` is one of them. Nothing it has is known here, so the folder isn't up to date.
pub fn with_not_started_there(
    mut status: FolderStatus,
    device: Option<&str>,
    only_devices: bool,
    lang: Lang,
) -> FolderStatus {
    if let Some(device) = device {
        let values = Values::default().folder(status.name.clone()).device(device);
        let note = words::render("folder.start_there", &values, lang, None, &[], &mut |_| {});
        waits_with(&mut status, &note, only_devices, lang);
        instead_of_away(&mut status, &note, None, lang);
    }
    status
}

/// Adds, after [`with_not_started_there`], that `device`, which is connected, gives nothing of the folder until
/// its own conditions for it hold. What it has that is newer isn't known here, so the folder isn't up to date.
pub fn with_held_there(
    mut status: FolderStatus,
    device: Option<&str>,
    only_devices: bool,
    lang: Lang,
) -> FolderStatus {
    if let Some(device) = device {
        let values = Values::default().folder(status.name.clone()).device(device);
        let note = words::render("folder.held_there", &values, lang, None, &[], &mut |_| {});
        waits_with(&mut status, &note, only_devices, lang);
    }
    status
}

/// Adds how the folder's devices find each other, after [`with_peers`]. With a chosen way that
/// leads to none of them now (`reached` is false) the status says so in one sentence, and a folder
/// that syncs only between devices and would read synced waits with that sentence instead.
pub fn with_route(
    mut status: FolderStatus,
    find_by: FindBy,
    reached: bool,
    only_devices: bool,
    lang: Lang,
) -> FolderStatus {
    let key = match &find_by {
        FindBy::HomeNetwork => Some("folder.none_at_home"),
        FindBy::Tailscale => Some("folder.none_on_tailscale"),
        FindBy::Address { .. } => Some("folder.none_at_address"),
        FindBy::Automatic => None,
    };
    let off = status.state == FolderState::Off || status.wait == Some(WaitReason::Paused);
    if let Some(key) = key.filter(|_| !reached && !off && !status.peers.is_empty()) {
        let mut values = Values::default().folder(status.name.clone());
        if let FindBy::Address { address } = &find_by {
            values = values.device(address.clone());
        }
        let note = words::render(key, &values, lang, None, &[], &mut |_| {});
        waits_with(&mut status, &note, only_devices, lang);
        status.route_note = Some(note);
    }
    status.find_by = find_by;
    status
}

impl Rendered {
    /// The same entry, values and Details in `lang`.
    pub fn in_lang(&self, lang: Lang) -> Rendered {
        let mut r = words::render(&self.key, &self.values, lang, None, &[], &mut |_| {});
        r.details = crate::plan_words::details_in_lang(self, lang);
        // A key this build doesn't know keeps its own key and text rather than the fallback's.
        if words::entry(&self.key).is_none() {
            return self.clone();
        }
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::{ErrorKind, RunStatus};
    use crate::words::Fix;

    fn pair() -> Pair {
        let mut p = Pair::new("p1", "Photos", "/home/me/Photos");
        p.account_id = Some("me@example.com".into());
        p.status.last_status = Some(RunStatus::Success);
        p.status.last_success_at = Some(1_000);
        p
    }

    fn facts(pair: &Pair) -> Facts<'_> {
        Facts {
            pair,
            running: false,
            open_conflicts: 0,
            signed_out: false,
            sign_in_cause: None,
            blocker: None,
            free_bytes: Some(10_000_000),
            skipped: None,
            runs: &[],
        }
    }

    fn decide(f: &Facts) -> FolderStatus {
        folder_status_for(Platform::Linux, f, Lang::En, &mut |_| {})
    }

    fn keys(s: &FolderStatus) -> Vec<&str> {
        s.needs_you.iter().map(|r| r.key.as_str()).collect()
    }

    #[test]
    fn a_folder_that_synced_cleanly_is_synced() {
        let p = pair();
        let s = decide(&facts(&p));
        assert_eq!(FolderState::Synced, s.state);
        assert_eq!("folder.synced", s.words.key);
        assert_eq!("Photos is up to date.", s.words.text);
        assert!(s.needs_you.is_empty());
        assert_eq!(Some(1_000), s.last_synced_at);
    }

    #[test]
    fn a_folder_turned_off_is_off() {
        let mut p = pair();
        p.enabled = false;
        p.status.hold_for_preview = true;
        let s = decide(&facts(&p));
        assert_eq!(FolderState::Off, s.state);
        assert_eq!("folder.off", s.words.key);
    }

    #[test]
    fn a_folder_waiting_for_its_first_preview_needs_you() {
        let mut p = pair();
        p.status = Default::default();
        p.status.hold_for_preview = true;
        let s = decide(&facts(&p));
        assert_eq!(FolderState::NeedsYou, s.state);
        assert_eq!(vec!["folder.first_preview"], keys(&s));
        assert_eq!(Some(Fix::Review), s.needs_you[0].fix);
        assert_eq!(Some("Photos"), s.needs_you[0].values.folder.as_deref());
    }

    #[test]
    fn a_partial_run_is_partly_synced_never_synced_or_failed() {
        let mut p = pair();
        p.status.last_status = Some(RunStatus::Partial);
        p.status.last_error = Some("3 items couldn't sync. First: Drive refused a name".into());
        let s = decide(&facts(&p));
        assert_eq!(FolderState::PartlySynced, s.state);
        assert_eq!("run.partial", s.words.key);
        assert_eq!(3, s.counts.not_moved);
        assert_eq!(Some(3), s.words.values.count);
        assert!(s.needs_you.is_empty(), "nothing is asked of the person");
    }

    #[test]
    fn a_partial_run_that_names_no_count_still_reads_partly_synced() {
        let mut p = pair();
        p.status.last_status = Some(RunStatus::Partial);
        p.status.last_error = Some("one file was refused".into());
        let s = decide(&facts(&p));
        assert_eq!(FolderState::PartlySynced, s.state);
        assert_eq!("run.partial_some", s.words.key);
    }

    #[test]
    fn a_full_local_disk_needs_you_with_the_storage_fix() {
        let mut p = pair();
        p.status.last_status = Some(RunStatus::Failed);
        p.status.last_error_kind = Some(ErrorKind::Io);
        p.status.last_error = Some("No space left on device (os error 28)".into());
        let s = decide(&facts(&p));
        assert_eq!(FolderState::NeedsYou, s.state);
        assert_eq!(vec!["error.disk_full"], keys(&s));
        assert_eq!(Some(Fix::OpenStorageSettings), s.needs_you[0].fix);
    }

    #[test]
    fn no_free_bytes_on_the_drive_is_a_full_disk_too() {
        let p = pair();
        let mut f = facts(&p);
        f.free_bytes = Some(0);
        let s = decide(&f);
        assert_eq!(FolderState::NeedsYou, s.state);
        assert_eq!(vec!["error.disk_full"], keys(&s));
    }

    #[test]
    fn a_signed_out_account_needs_you_with_sign_in_again() {
        let p = pair();
        let mut f = facts(&p);
        f.signed_out = true;
        let s = decide(&f);
        assert_eq!(FolderState::NeedsYou, s.state);
        assert_eq!(vec!["error.auth"], keys(&s));
        assert_eq!(Some(Fix::SignInAgain), s.needs_you[0].fix);
    }

    #[test]
    fn a_sign_in_saved_on_this_device_that_cannot_be_read_says_so() {
        let p = pair();
        let mut f = facts(&p);
        f.signed_out = true;
        f.sign_in_cause = Some(SignInCause::Unreadable);
        let s = decide(&f);
        assert_eq!(FolderState::NeedsYou, s.state);
        assert_eq!(vec!["error.sign_in_unreadable"], keys(&s));
        assert_eq!(Some(Fix::SignInAgain), s.needs_you[0].fix);
        assert!(s.needs_you[0].text.contains("Photos"), "{}", s.needs_you[0].text);
        // Google ending the session is the other cause; no cause given reads as that.
        f.sign_in_cause = Some(SignInCause::Ended);
        assert_eq!(vec!["error.auth"], keys(&decide(&f)));
        f.sign_in_cause = None;
        assert_eq!(vec!["error.auth"], keys(&decide(&f)));
    }

    #[test]
    fn a_missing_folder_needs_you_at_once_with_its_own_words() {
        let mut p = pair();
        p.status.last_status = Some(RunStatus::Failed);
        p.status.last_error_kind = Some(ErrorKind::FolderMissing);
        p.status.last_error = Some("gone (os error 3)".into());
        p.status.consecutive_failures = 1;
        let s = decide(&facts(&p));
        assert_eq!(FolderState::NeedsYou, s.state);
        assert_eq!(vec!["error.folder_missing"], keys(&s));
        assert_eq!(Some(Fix::OpenFolder), s.needs_you[0].fix);
        assert_eq!(None, s.retry);
        assert_eq!(Some("Photos"), s.needs_you[0].values.folder.as_deref());
    }

    #[test]
    fn a_signed_out_account_and_a_failed_auth_run_are_one_item() {
        let mut p = pair();
        p.status.last_status = Some(RunStatus::Failed);
        p.status.last_error_kind = Some(ErrorKind::Auth);
        p.status.last_error = Some("invalid_grant".into());
        let mut f = facts(&p);
        f.signed_out = true;
        assert_eq!(vec!["error.auth"], keys(&decide(&f)));
    }

    /// The engine pauses a folder when Drive is full: the person has to make room, so it is not a
    /// quiet pause.
    #[test]
    fn a_folder_paused_because_drive_is_full_needs_you_and_is_counted() {
        let mut p = pair();
        p.paused = true;
        p.pause_reason = Some("Your Google Drive is full".into());
        p.status.last_status = Some(RunStatus::Failed);
        p.status.last_error_kind = Some(ErrorKind::Quota);
        p.status.last_error = Some("Your Google Drive is full.".into());
        let s = decide(&facts(&p));
        assert_eq!(FolderState::NeedsYou, s.state);
        assert_eq!(vec!["error.quota"], keys(&s));
        assert_eq!("folder.needs_you", s.words.key);
        assert_eq!(Some(Fix::OpenDriveStorage), s.needs_you[0].fix);
        let o = overall_status(&[s], 0, Lang::En);
        assert_eq!((OverallState::NeedsYou, 1), (o.state, o.needs_you));

        // A pause of the person's own stays quiet, whatever the last run said.
        p.pause_reason = None;
        assert_eq!(Some(WaitReason::Paused), decide(&facts(&p)).wait);
    }

    /// One folder's short word is the whole app's word for the same state, in either language.
    #[test]
    fn a_folder_has_its_short_word() {
        let mut p = pair();
        let short = |p: &Pair, lang| {
            let s = folder_status_for(Platform::Linux, &facts(p), lang, &mut |_| {});
            s.short.expect("a short word").text
        };
        assert_eq!("Synced", short(&p, Lang::En));
        assert_eq!("تمت المزامنة", short(&p, Lang::Ar));
        p.paused = true;
        assert_eq!("Paused", short(&p, Lang::En));
        p.pause_reason = Some(DRIVE_FULL_PAUSE.into());
        let s = decide(&facts(&p));
        assert_eq!(
            overall_status(std::slice::from_ref(&s), 0, Lang::En).words,
            s.short.clone().unwrap()
        );
        assert_eq!(
            overall_status(std::slice::from_ref(&s), 0, Lang::Ar).words,
            s.in_lang(Lang::Ar).short.unwrap()
        );
        p.enabled = false;
        assert_eq!("Off", short(&p, Lang::En));
        // Waiting for a device is decided later, and its short word with it.
        let laptop = vec![peer("Laptop", DevicePresence::LastSeen)];
        let s = with_peers(decide(&facts(&pair())), laptop, true, Lang::En);
        assert_eq!("overall.waiting", s.short.unwrap().key);
    }

    #[test]
    fn a_folder_wasl_may_not_use_asks_for_access_again() {
        let mut p = pair();
        p.status.last_status = Some(RunStatus::Failed);
        p.status.last_error_kind = Some(ErrorKind::Permission);
        p.status.last_error = Some("access denied (os error 5)".into());
        let s = decide(&facts(&p));
        assert_eq!(vec!["error.permission"], keys(&s));
        assert_eq!(Some(Fix::GrantAccessAgain), s.needs_you[0].fix);
    }

    /// A plain folder on a vault, on a damaged `vault.json` and around a vault: each has its own words.
    #[test]
    fn a_plain_folder_on_a_vault_says_so() {
        let mut p = pair();
        p.status.last_status = Some(RunStatus::Failed);
        p.status.last_error_kind = Some(ErrorKind::Integrity);
        let not = "Transferred data did not verify: ";
        for (raw, key) in [
            (
                "This pair's Drive folder is an encrypted vault, but the pair isn't linked to it, so Wasl synced \
                 nothing: no file went up unencrypted. Remove the pair and add it again to sync through the vault.",
                "vault.plain_folder",
            ),
            (
                "This pair's Drive folder has a vault.json that is damaged or too large to read, so it may be an \
                 encrypted vault: Wasl synced nothing, so no file went up unencrypted. Check the folder on Drive.",
                "vault.plain_folder_damaged",
            ),
            (
                "The folder Work/Keys inside this pair's Drive folder is an encrypted vault, so Wasl synced \
                 nothing: no file went up unencrypted. Exclude that folder from this pair (Excluded \
                 subfolders) and sync it as its own vault pair.",
                "vault.plain_folder_inside",
            ),
            ("md5 differs", "error.integrity"),
        ] {
            p.status.last_error = Some(format!("{not}{raw}"));
            let s = decide(&facts(&p));
            assert_eq!(key, s.words.key, "{raw}");
            if key == "vault.plain_folder_inside" {
                assert_eq!(Some("Work/Keys"), s.words.values.other.as_deref());
            }
            if key != "error.integrity" {
                assert_eq!(FolderState::NeedsYou, s.state, "{key}");
            }
        }
    }

    #[test]
    fn a_paused_folder_is_waiting_because_paused() {
        let mut p = pair();
        p.paused = true;
        let s = decide(&facts(&p));
        assert_eq!(FolderState::Waiting, s.state);
        assert_eq!(Some(WaitReason::Paused), s.wait);
        assert_eq!("folder.paused", s.words.key);
    }

    #[test]
    fn a_paused_folder_reads_paused_even_after_a_failed_run() {
        let mut p = pair();
        p.paused = true;
        p.status.last_status = Some(RunStatus::Failed);
        p.status.last_error_kind = Some(ErrorKind::Other);
        let s = decide(&facts(&p));
        assert_eq!(
            (FolderState::Waiting, Some(WaitReason::Paused)),
            (s.state, s.wait)
        );
    }

    #[test]
    fn many_missed_runs_while_offline_still_wait_for_the_network() {
        let mut p = pair();
        p.status.last_status = Some(RunStatus::Failed);
        p.status.last_error_kind = Some(ErrorKind::Network);
        p.status.consecutive_failures = retry::MAX_TRIES + 5;
        let mut f = facts(&p);
        f.blocker = Some(Blocker::Offline);
        let s = decide(&f);
        assert_eq!(
            (FolderState::Waiting, Some(WaitReason::NoNetwork)),
            (s.state, s.wait)
        );
        assert!(s.needs_you.is_empty());
        // Online, the same run history is a failure the person is told about.
        let s = decide(&facts(&p));
        assert_eq!(FolderState::NeedsYou, s.state);
    }

    #[test]
    fn an_offline_device_is_waiting_for_the_network() {
        let p = pair();
        let mut f = facts(&p);
        f.blocker = Some(Blocker::Offline);
        let s = decide(&f);
        assert_eq!(FolderState::Waiting, s.state);
        assert_eq!(Some(WaitReason::NoNetwork), s.wait);
        assert_eq!(Some(Blocker::Offline), s.blocker);
        assert_eq!("folder.waiting_no_network", s.words.key);
    }

    #[test]
    fn a_run_that_couldnt_reach_google_waits_for_the_network_until_the_policy_gives_up() {
        let mut p = pair();
        p.status.last_run_at = Some(5_000);
        p.status.last_status = Some(RunStatus::Failed);
        p.status.last_error_kind = Some(ErrorKind::Network);
        p.status.last_error = Some("connection refused".into());
        p.status.consecutive_failures = 1;
        let s = decide(&facts(&p));
        assert_eq!(FolderState::Waiting, s.state);
        assert_eq!(Some(WaitReason::NoNetwork), s.wait);
        assert_eq!(Some("connection refused"), s.words.details.as_deref());
        assert!(s.needs_you.is_empty(), "a passing failure is no problem");
        assert_eq!(
            Some(RetryInfo {
                attempt: 1,
                max_tries: retry::MAX_TRIES,
                next_at: Some(5_000 + 30_000),
            }),
            s.retry
        );

        p.status.consecutive_failures = retry::MAX_TRIES - 1;
        assert_eq!(FolderState::Waiting, decide(&facts(&p)).state, "one try left");

        p.status.consecutive_failures = retry::MAX_TRIES;
        let s = decide(&facts(&p));
        assert_eq!(FolderState::NeedsYou, s.state, "the policy gave up");
        assert_eq!(vec!["error.network"], keys(&s));
        assert_eq!(Some(crate::words::Fix::Retry), s.needs_you[0].fix);
        assert_eq!(None, s.retry);
    }

    /// #197: the folder said it was starting with Google Drive, and nothing asked for the person.
    #[test]
    fn a_start_with_drive_whose_run_failed_says_what_failed() {
        let mut p = pair();
        p.route = crate::Route::DriveAndDevices;
        (p.status.hold_for_preview, p.status.drive_waits) = (true, true);
        p.status.approve_once = true;
        assert_eq!("folder.drive_starts_next", decide(&facts(&p)).words.key);

        p.status.last_run_at = Some(5_000);
        p.status.last_status = Some(RunStatus::Failed);
        p.status.last_error_kind = Some(ErrorKind::NotFound);
        p.status.consecutive_failures = 1;
        let s = decide(&facts(&p));
        assert_eq!(
            (FolderState::NeedsYou, vec!["error.not_found"]),
            (s.state, keys(&s))
        );

        // A passing cause is tried again, as for any other folder, and then given up.
        p.status.last_error_kind = Some(ErrorKind::Network);
        let s = decide(&facts(&p));
        assert_eq!(
            (FolderState::Waiting, Some(WaitReason::NoNetwork)),
            (s.state, s.wait)
        );
        assert_eq!("folder.waiting_no_network", s.words.key);
        assert!(s.retry.is_some());
        p.status.consecutive_failures = retry::MAX_TRIES;
        let s = decide(&facts(&p));
        assert_eq!(
            (FolderState::NeedsYou, vec!["error.network"]),
            (s.state, keys(&s))
        );

        // The start is on again.
        let mut f = facts(&p);
        f.running = true;
        let s = decide(&f);
        assert_eq!(
            (FolderState::Syncing, "folder.drive_starts_next"),
            (s.state, s.words.key.as_str())
        );
    }

    #[test]
    fn a_lasting_failure_needs_you_at_once_without_a_retry() {
        for (kind, key) in [
            (ErrorKind::NotFound, "error.not_found"),
            (ErrorKind::Permission, "error.permission"),
            (ErrorKind::Quota, "error.quota"),
            (ErrorKind::Locked, "error.locked"),
        ] {
            let mut p = pair();
            p.status.last_status = Some(RunStatus::Failed);
            p.status.last_error_kind = Some(kind);
            p.status.consecutive_failures = 1;
            let s = decide(&facts(&p));
            assert_eq!(FolderState::NeedsYou, s.state, "{kind:?}");
            assert_eq!(vec![key], keys(&s), "{kind:?}");
            assert_eq!(None, s.retry, "{kind:?}");
        }
    }

    #[test]
    fn conditions_that_hold_the_next_run_are_the_schedule() {
        let p = pair();
        let mut f = facts(&p);
        f.blocker = Some(Blocker::WaitingForVpn);
        let s = decide(&f);
        assert_eq!(FolderState::Waiting, s.state);
        assert_eq!(Some(WaitReason::Schedule), s.wait);
        assert_eq!(Some(Blocker::WaitingForVpn), s.blocker);
    }

    #[test]
    fn google_being_busy_is_waiting_to_retry() {
        let mut p = pair();
        p.status.last_status = Some(RunStatus::Failed);
        p.status.last_error_kind = Some(ErrorKind::RateLimit);
        p.status.consecutive_failures = 1;
        let s = decide(&facts(&p));
        assert_eq!(
            (FolderState::Waiting, Some(WaitReason::Retrying)),
            (s.state, s.wait)
        );
        assert_eq!("error.rate_limit", s.words.key);
        assert!(s.needs_you.is_empty());
        assert_eq!(Some(1), s.retry.map(|r| r.attempt));
        p.status.consecutive_failures = retry::MAX_TRIES;
        let s = decide(&facts(&p));
        assert_eq!(FolderState::NeedsYou, s.state);
        assert_eq!(vec!["error.rate_limit"], keys(&s));
    }

    #[test]
    fn a_run_that_failed_for_a_reason_wasl_cant_fix_is_failed() {
        let mut p = pair();
        p.status.last_status = Some(RunStatus::Failed);
        p.status.last_error_kind = Some(ErrorKind::Other);
        p.status.last_error = Some("boom at /home/me/Photos/a.txt".into());
        let mut logged = Vec::new();
        let s = folder_status_for(Platform::Linux, &facts(&p), Lang::En, &mut |l| logged.push(l));
        assert_eq!(FolderState::Failed, s.state);
        assert_eq!("error.unknown", s.words.key);
        assert_eq!(
            vec!["error.unknown"],
            keys(&s),
            "a failed folder holds its one failure"
        );
        assert_eq!(
            Some("boom at Photos/a.txt"),
            s.words.details.as_deref(),
            "paths are cut"
        );
        assert_eq!(1, logged.len(), "an unknown error is logged");
    }

    #[test]
    fn open_conflicts_and_a_stopped_plan_each_need_you() {
        let mut p = pair();
        p.status.pending_approval = true;
        let mut f = facts(&p);
        f.open_conflicts = 2;
        let s = decide(&f);
        assert_eq!(FolderState::NeedsYou, s.state);
        assert_eq!(vec!["folder.needs_approval", "folder.conflicts"], keys(&s));
        assert_eq!(Some(2), s.needs_you[1].values.count);
        assert_eq!(2, s.counts.conflicts);
        assert!(s.needs_you[1].text.contains("2 files"));
    }

    /// Two devices can leave three things to the person at once, and an open conflict hides none.
    #[test]
    fn a_conflict_a_clash_and_a_stop_are_said_together() {
        let mut p = pair();
        p.route = crate::Route::Devices;
        p.status.last_error = Some(words::names_clash_message(&["Foo.txt".into(), "foo.txt".into()]));
        p.status.last_error_kind = Some(ErrorKind::Other);
        let decided = |p: &Pair, conflicts| {
            let mut f = facts(p);
            f.open_conflicts = conflicts;
            decide(&f)
        };
        p.status.last_status = Some(RunStatus::Blocked);
        p.status.pending_approval = true;
        let s = decided(&p, 1);
        let all = vec!["folder.needs_approval", "folder.names_clash", "folder.conflicts"];
        assert_eq!((FolderState::NeedsYou, all), (s.state, keys(&s)));
        // Answered: the other two stay.
        p.status.last_status = Some(RunStatus::Partial);
        p.status.pending_approval = false;
        assert_eq!(
            vec!["folder.names_clash", "folder.conflicts"],
            keys(&decided(&p, 1))
        );
        assert_eq!(vec!["folder.names_clash"], keys(&decided(&p, 0)));
        // The names were set right, and the folder is up to date but for the choice.
        p.status.last_status = Some(RunStatus::Success);
        (p.status.last_error, p.status.last_error_kind) = (None, None);
        assert_eq!(vec!["folder.conflicts"], keys(&decided(&p, 1)));
        assert_eq!(FolderState::Synced, decided(&p, 0).state);
    }

    #[test]
    fn a_conflict_does_not_hide_that_the_folder_is_gone() {
        let mut p = pair();
        p.status.last_status = Some(RunStatus::Failed);
        p.status.last_error = Some("The pair's folder on this device isn't there any more (x).".into());
        p.status.last_error_kind = Some(ErrorKind::FolderMissing);
        let mut f = facts(&p);
        let alone = keys(&decide(&f)).join(" ");
        f.open_conflicts = 1;
        assert_eq!(vec![alone.as_str(), "folder.conflicts"], keys(&decide(&f)));
        p.status.pending_approval = true;
        let mut f = facts(&p);
        f.open_conflicts = 1;
        assert_eq!(
            vec![alone.as_str(), "folder.needs_approval", "folder.conflicts"],
            keys(&decide(&f))
        );
        p.status.pending_approval = false;
        // One that is being tried again is no news yet.
        p.status.last_error_kind = Some(ErrorKind::Network);
        p.status.consecutive_failures = 1;
        let mut f = facts(&p);
        f.open_conflicts = 1;
        assert_eq!(vec!["folder.conflicts"], keys(&decide(&f)));
    }

    #[test]
    fn a_running_folder_is_syncing_unless_the_person_is_needed() {
        let mut p = pair();
        p.status.last_status = Some(RunStatus::Failed);
        p.status.last_error_kind = Some(ErrorKind::Other);
        let mut f = facts(&p);
        f.running = true;
        assert_eq!(
            FolderState::Syncing,
            decide(&f).state,
            "a failure being retried is not news"
        );
        f.open_conflicts = 1;
        assert_eq!(FolderState::NeedsYou, decide(&f).state);
    }

    #[test]
    fn a_folder_that_never_synced_waits_for_its_schedule() {
        let mut p = pair();
        p.status = Default::default();
        let s = decide(&facts(&p));
        assert_eq!(
            (FolderState::Waiting, Some(WaitReason::Schedule)),
            (s.state, s.wait)
        );
    }

    #[test]
    fn the_latest_runs_carry_their_words() {
        let p = {
            let mut p = pair();
            p.status.last_status = Some(RunStatus::Partial);
            p.status.last_error = Some("2 items couldn't sync. First: x".into());
            p
        };
        let run = |id: &str, status, errors| RunRecord {
            id: id.into(),
            pair_id: "p1".into(),
            trigger: "manual".into(),
            status,
            stats: RunStats {
                errors,
                ..Default::default()
            },
            message: None,
            error_kind: None,
            started_at: 10,
            ended_at: Some(20),
            words: None,
        };
        let runs = [run("r2", RunStatus::Partial, 2), run("r1", RunStatus::Success, 0)];
        let mut f = facts(&p);
        f.runs = &runs;
        let s = decide(&f);
        assert_eq!(2, s.last_runs.len());
        assert_eq!("run.partial", s.last_runs[0].words.as_ref().unwrap().key);
        assert!(s.last_runs[1].words.is_none());
    }

    /// An older failed run is worded from the kind its own run kept (issue #57); one stored before
    /// runs kept it reads as the generic sentence.
    #[test]
    fn an_older_failed_run_is_worded_from_its_own_kind() {
        let p = {
            let mut p = pair();
            p.status.last_status = Some(RunStatus::Failed);
            p.status.last_error = Some("no route to host".into());
            p.status.last_error_kind = Some(ErrorKind::Network);
            p
        };
        let run = |id: &str, kind: Option<ErrorKind>| RunRecord {
            id: id.into(),
            pair_id: "p1".into(),
            trigger: "manual".into(),
            status: RunStatus::Failed,
            stats: RunStats::default(),
            message: Some("raw cause".into()),
            error_kind: kind,
            started_at: 10,
            ended_at: Some(20),
            words: None,
        };
        let runs = [
            run("r3", Some(ErrorKind::Network)),
            run("r2", Some(ErrorKind::Quota)),
            run("r1", None),
        ];
        let mut f = facts(&p);
        f.runs = &runs;
        let status = decide(&f);
        let keys: Vec<&str> = status
            .last_runs
            .iter()
            .map(|r| r.words.as_ref().unwrap().key.as_str())
            .collect();
        assert_eq!(vec!["error.network", "error.quota", words::FALLBACK], keys);
        // The run list words them the same.
        for (listed, run) in status.last_runs.iter().zip(&runs).skip(1) {
            assert_eq!(listed.words, run_words(&p, run, Lang::En));
        }
    }

    #[test]
    fn the_same_status_in_arabic_has_the_same_keys_and_arabic_words() {
        let mut p = pair();
        p.status.last_status = Some(RunStatus::Partial);
        p.status.last_error = Some("2 items couldn't sync. First: x".into());
        let en = decide(&facts(&p));
        let ar = folder_status_for(Platform::Linux, &facts(&p), Lang::Ar, &mut |_| {});
        assert_eq!(en.words.key, ar.words.key);
        assert_ne!(en.words.text, ar.words.text);
        assert!(ar.words.text.contains("عنصران"), "{}", ar.words.text);
        assert_eq!(
            ar,
            en.in_lang(Lang::Ar),
            "re-wording an English status gives the Arabic one"
        );
    }

    fn st(state: FolderState, wait: Option<WaitReason>, items: usize) -> FolderStatus {
        let p = pair();
        let mut s = decide(&facts(&p));
        s.state = state;
        s.wait = wait;
        s.needs_you = (0..items)
            .map(|_| {
                words::render(
                    "folder.conflicts",
                    &Values::default(),
                    Lang::En,
                    None,
                    &[],
                    &mut |_| {},
                )
            })
            .collect();
        s
    }

    #[test]
    fn the_overall_state_comes_from_the_folder_statuses() {
        use FolderState::*;
        let o = |v: &[FolderStatus], other| overall_status(v, other, Lang::En);
        assert_eq!(OverallState::Idle, o(&[], 0).state);
        assert_eq!(OverallState::Synced, o(&[st(Synced, None, 0)], 0).state);
        assert_eq!(
            OverallState::Syncing,
            o(&[st(Synced, None, 0), st(Syncing, None, 0)], 0).state
        );
        assert_eq!(
            OverallState::PartlySynced,
            o(
                &[
                    st(Waiting, Some(WaitReason::NoNetwork), 0),
                    st(PartlySynced, None, 0)
                ],
                0
            )
            .state
        );
        assert_eq!(
            OverallState::Waiting,
            o(
                &[st(Synced, None, 0), st(Waiting, Some(WaitReason::NoNetwork), 0)],
                0
            )
            .state
        );
        assert_eq!(
            OverallState::Synced,
            o(
                &[st(Synced, None, 0), st(Waiting, Some(WaitReason::Paused), 0)],
                0
            )
            .state,
            "one paused folder among synced ones doesn't make the app wait"
        );
        assert_eq!(
            OverallState::Paused,
            o(&[st(Waiting, Some(WaitReason::Paused), 0), st(Off, None, 0)], 0).state
        );
        assert_eq!(
            OverallState::Paused,
            o(&[st(Off, None, 0)], 0).state,
            "every folder turned off: nothing is syncing, the person stopped it"
        );
        assert_eq!(OverallState::NeedsYou, o(&[st(NeedsYou, None, 1)], 0).state);
        assert_eq!(
            OverallState::NeedsYou,
            o(&[st(Synced, None, 0)], 1).state,
            "an agent change waits"
        );
    }

    #[test]
    fn the_needs_you_count_is_the_number_of_needs_you_items() {
        use FolderState::*;
        let folders = [st(NeedsYou, None, 2), st(Synced, None, 0), st(Failed, None, 1)];
        let o = overall_status(&folders, 1, Lang::En);
        assert_eq!(4, o.needs_you);
        assert_eq!(
            folders.iter().map(|f| f.needs_you.len() as u32).sum::<u32>() + 1,
            o.needs_you
        );
        assert_eq!("4 things need you", o.needs_you_words.as_ref().unwrap().text);
        assert_eq!("overall.needs_you", o.words.key);
        assert_eq!("Needs you", o.words.text);
        let none = overall_status(&[st(Synced, None, 0)], 0, Lang::En);
        assert!(none.needs_you_words.is_none());
        let ar = overall_status(&folders, 1, Lang::Ar);
        assert_eq!(o.words.key, ar.words.key);
        assert_eq!(o.in_lang(Lang::Ar), ar);
    }

    #[test]
    fn a_failed_folder_makes_the_app_need_you() {
        let o = overall_status(&[st(FolderState::Failed, None, 1)], 0, Lang::En);
        assert_eq!(OverallState::NeedsYou, o.state);
    }

    #[test]
    fn a_status_reads_back_from_json_and_older_fields_are_optional() {
        let p = pair();
        let s = decide(&facts(&p));
        let json = serde_json::to_string(&s).unwrap();
        assert_eq!(s, serde_json::from_str::<FolderStatus>(&json).unwrap());
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!("synced", v["state"]);
        assert_eq!("folder.synced", v["words"]["key"]);
        assert!(
            v.get("retry").is_none(),
            "absent unless the folder is being retried"
        );
    }

    #[test]
    fn a_retried_folder_carries_stable_retry_keys() {
        let mut p = pair();
        p.status.last_run_at = Some(5_000);
        p.status.last_status = Some(RunStatus::Failed);
        p.status.last_error_kind = Some(ErrorKind::Server);
        p.status.consecutive_failures = 2;
        let v = serde_json::to_value(decide(&facts(&p))).unwrap();
        assert_eq!("waiting", v["state"]);
        assert_eq!("retrying", v["wait"]);
        assert_eq!(2, v["retry"]["attempt"]);
        assert_eq!(retry::MAX_TRIES, v["retry"]["max_tries"]);
        assert_eq!(5_000 + 120_000, v["retry"]["next_at"]);
        assert_eq!(0, v["needs_you"].as_array().map_or(0, Vec::len));
    }

    // ---- devices (issue #32)

    const NOW: i64 = 1_800_000_000_000;
    const MIN: i64 = 60_000;
    const HOUR: i64 = 60 * MIN;
    const DAY: i64 = 24 * HOUR;

    fn device(connected: bool, syncing: bool, seen_ago: Option<i64>, lang: Lang) -> DeviceStatus {
        device_status(
            &DeviceFacts {
                id: "WASL-AAAA",
                name: "Laptop",
                this_device: false,
                connected,
                syncing,
                last_seen_at: seen_ago.map(|a| NOW - a),
                now: NOW,
            },
            lang,
        )
    }

    #[test]
    fn a_device_is_online_syncing_last_seen_or_unreachable() {
        use DevicePresence::*;
        let cases = [
            (
                device(true, false, None, Lang::En),
                Online,
                "device.online",
                "Online",
            ),
            (
                device(true, true, None, Lang::En),
                Syncing,
                "device.syncing",
                "Syncing",
            ),
            (
                device(false, false, Some(20_000), Lang::En),
                LastSeen,
                "device.last_seen_now",
                "Last seen a moment ago",
            ),
            (
                device(false, false, Some(5 * MIN), Lang::En),
                LastSeen,
                "device.last_seen_minutes",
                "Last seen 5 minutes ago",
            ),
            (
                device(false, false, Some(3 * HOUR + 5 * MIN), Lang::En),
                LastSeen,
                "device.last_seen_hours",
                "Last seen 3 hours ago",
            ),
            (
                device(false, false, Some(3 * DAY), Lang::En),
                LastSeen,
                "device.last_seen_days",
                "Last seen 3 days ago",
            ),
            (
                device(false, false, Some(31 * DAY), Lang::En),
                CantReach,
                "device.cant_reach",
                "Can't reach",
            ),
            (
                device(false, false, None, Lang::En),
                CantReach,
                "device.cant_reach",
                "Can't reach",
            ),
        ];
        for (got, state, key, text) in cases {
            assert_eq!(
                (state, key, text),
                (got.state, got.words.key.as_str(), got.words.text.as_str()),
                "{got:?}"
            );
            assert_eq!(Some("Laptop"), got.words.values.device.as_deref());
        }
    }

    #[test]
    fn last_seen_carries_its_time_as_a_value_and_as_a_timestamp() {
        let d = device(false, false, Some(5 * MIN), Lang::En);
        assert_eq!(Some(5), d.words.values.count);
        assert_eq!(Some(NOW - 5 * MIN), d.last_seen_at);
        let on = device(true, false, Some(5 * MIN), Lang::En);
        assert_eq!(Some(NOW), on.last_seen_at, "online now means seen now");
        let never = device(false, false, None, Lang::En);
        assert_eq!(None, never.last_seen_at);
    }

    #[test]
    fn an_offline_device_stops_being_last_seen_after_thirty_days() {
        let edge = device(false, false, Some(CANT_REACH_AFTER_MS), Lang::En);
        assert_eq!(DevicePresence::LastSeen, edge.state);
        assert_eq!(Some(30), edge.words.values.count);
        let past = device(false, false, Some(CANT_REACH_AFTER_MS + 1), Lang::En);
        assert_eq!(DevicePresence::CantReach, past.state);
        assert_eq!(
            Some(NOW - CANT_REACH_AFTER_MS - 1),
            past.last_seen_at,
            "the time stays for an agent"
        );
        // A clock that moved back never makes a device "seen in the future".
        assert_eq!(
            "device.last_seen_now",
            device(false, false, Some(-5 * MIN), Lang::En).words.key
        );
    }

    #[test]
    fn last_seen_plurals_read_right_in_english() {
        let t = |ago| device(false, false, Some(ago), Lang::En).words.text;
        assert_eq!("Last seen 1 minute ago", t(MIN));
        assert_eq!("Last seen 2 minutes ago", t(2 * MIN + 30_000));
        assert_eq!("Last seen 1 hour ago", t(HOUR));
        assert_eq!("Last seen 23 hours ago", t(23 * HOUR + 59 * MIN));
        assert_eq!("Last seen 1 day ago", t(DAY));
        assert_eq!("Last seen 2 days ago", t(2 * DAY));
    }

    #[test]
    fn last_seen_plurals_and_time_words_read_right_in_arabic() {
        let t = |ago| device(false, false, Some(ago), Lang::Ar).words.text;
        assert_eq!("آخر ظهور قبل لحظات", t(10_000));
        assert_eq!("آخر ظهور قبل دقيقة واحدة", t(MIN));
        assert_eq!("آخر ظهور قبل دقيقتين", t(2 * MIN));
        assert_eq!("آخر ظهور قبل 5 دقائق", t(5 * MIN));
        assert_eq!("آخر ظهور قبل 11 دقيقة", t(11 * MIN));
        assert_eq!("آخر ظهور قبل 59 دقيقة", t(59 * MIN));
        assert_eq!("آخر ظهور قبل ساعة واحدة", t(HOUR));
        assert_eq!("آخر ظهور قبل ساعتين", t(2 * HOUR));
        assert_eq!("آخر ظهور قبل 3 ساعات", t(3 * HOUR));
        assert_eq!("آخر ظهور قبل 12 ساعة", t(12 * HOUR));
        assert_eq!("آخر ظهور قبل يوم واحد", t(DAY));
        assert_eq!("آخر ظهور قبل يومين", t(2 * DAY));
        assert_eq!("آخر ظهور قبل 3 أيام", t(3 * DAY));
        assert_eq!("آخر ظهور قبل 11 يومًا", t(11 * DAY));
        assert_eq!("آخر ظهور قبل 30 يومًا", t(30 * DAY));
        assert_eq!("متصل", device(true, false, None, Lang::Ar).words.text);
        assert_eq!("تجري المزامنة", device(true, true, None, Lang::Ar).words.text);
        assert_eq!(
            "تعذّر الوصول إليه",
            device(false, false, None, Lang::Ar).words.text
        );
    }

    #[test]
    fn the_same_device_in_arabic_has_the_same_state_key_and_values() {
        let en = device(false, false, Some(3 * DAY), Lang::En);
        let ar = device(false, false, Some(3 * DAY), Lang::Ar);
        assert_eq!(
            (en.state, &en.words.key, &en.words.values),
            (ar.state, &ar.words.key, &ar.words.values)
        );
        assert_ne!(en.words.text, ar.words.text);
        assert_eq!(ar, en.in_lang(Lang::Ar));
    }

    fn peer(name: &str, state: DevicePresence) -> FolderPeer {
        FolderPeer {
            device_id: format!("WASL-{name}"),
            name: name.into(),
            state,
        }
    }

    #[test]
    fn a_devices_only_folder_no_other_device_syncs_is_not_up_to_date() {
        let alone = |only, peers| {
            with_no_device(
                with_peers(decide(&facts(&pair())), peers, only, Lang::En),
                only,
                Lang::En,
            )
        };
        let s = alone(true, Vec::new());
        assert_eq!(
            (FolderState::Waiting, Some(WaitReason::Device)),
            (s.state, s.wait)
        );
        assert_eq!(
            "None of your other devices syncs Photos. Add a device, or choose one for this folder.",
            s.words.text
        );
        let ar = s.in_lang(Lang::Ar);
        assert_eq!(
            "لا يوجد جهاز آخر يزامن Photos. أضِف جهازًا، أو اختر جهازًا لهذا المجلد.",
            ar.words.text
        );
        assert_eq!(OverallState::Waiting, overall_status(&[s], 0, Lang::En).state);
        // One device that has it, or Drive, and it is up to date.
        let shared = alone(true, vec![peer("Laptop", DevicePresence::Online)]);
        assert_eq!(FolderState::Synced, shared.state);
        assert_eq!(FolderState::Synced, alone(false, Vec::new()).state);
        // What the folder says for itself comes first.
        let mut paused = pair();
        paused.paused = true;
        let own = decide(&facts(&paused));
        assert_eq!(own.words, with_no_device(own.clone(), true, Lang::En).words);
    }

    #[test]
    fn a_devices_only_folder_that_is_only_offered_so_far_is_not_up_to_date() {
        let offered = |device, only| {
            let peers = vec![peer("Laptop", DevicePresence::Online)];
            let s = with_peers(decide(&facts(&pair())), peers, only, Lang::En);
            with_not_there(s, device, only, Lang::En)
        };
        let s = offered(Some("Laptop"), true);
        assert_eq!(
            (FolderState::Waiting, Some(WaitReason::Device)),
            (s.state, s.wait)
        );
        assert_eq!(
            "Laptop doesn't sync Photos with this device. Open Wasl there to add the folder, or to choose this device for it.",
            s.words.text
        );
        assert_eq!(
            "Laptop لا يزامن Photos مع هذا الجهاز. افتح وصل هناك لإضافة المجلد، أو لاختيار هذا الجهاز له.",
            s.in_lang(Lang::Ar).words.text
        );
        assert_eq!(FolderState::Synced, offered(None, true).state);
        assert_eq!(FolderState::Synced, offered(Some("Laptop"), false).state);

        // A new folder that never synced: what its device is up to, not "the right time". What holds it here
        // comes first.
        let mut new = pair();
        new.status.last_success_at = None;
        new.status.last_status = None;
        let first = |blocker, state, device| {
            let mut f = facts(&new);
            f.blocker = blocker;
            let s = with_peers(decide(&f), vec![peer("Laptop", state)], true, Lang::En);
            with_not_there(s, device, true, Lang::En).words.key
        };
        let on = DevicePresence::Online;
        assert_eq!("folder.waiting_schedule", first(None, on, None));
        assert_eq!("folder.not_there", first(None, on, Some("Laptop")));
        assert_eq!(
            "folder.waiting_device",
            first(None, DevicePresence::LastSeen, None)
        );
        // It said so before it went away: "when it is back online" would promise too much.
        let gone = DevicePresence::LastSeen;
        assert_eq!("folder.not_there", first(None, gone, Some("Laptop")));
        let held = first(Some(Blocker::Offline), DevicePresence::LastSeen, Some("Laptop"));
        assert_eq!("folder.waiting_no_network", held);
    }

    #[test]
    fn a_devices_only_folder_waits_for_the_offline_device_and_names_it() {
        let p = pair();
        let base = decide(&facts(&p));
        let s = with_peers(
            base,
            vec![
                peer("Desktop", DevicePresence::Online),
                peer("Laptop", DevicePresence::LastSeen),
            ],
            true,
            Lang::En,
        );
        assert_eq!(
            (FolderState::Waiting, Some(WaitReason::Device)),
            (s.state, s.wait)
        );
        assert_eq!("folder.waiting_device", s.words.key);
        assert_eq!("Photos will sync when Laptop is back online.", s.words.text);
        assert_eq!(Some("Laptop"), s.words.values.device.as_deref());
        assert_eq!(2, s.peers.len(), "every device is listed");
        let ar = s.in_lang(Lang::Ar);
        assert_eq!("folder.waiting_device", ar.words.key);
        assert_eq!(Some("Laptop"), ar.words.values.device.as_deref());
        assert_eq!("ستتم مزامنة Photos عندما يعود Laptop إلى الاتصال.", ar.words.text);
        let o = overall_status(&[s], 0, Lang::En);
        assert_eq!(OverallState::Waiting, o.state);
        assert_eq!(0, o.needs_you);
    }

    #[test]
    fn a_device_that_cant_be_reached_is_named_as_such() {
        let p = pair();
        let s = with_peers(
            decide(&facts(&p)),
            vec![peer("Old phone", DevicePresence::CantReach)],
            true,
            Lang::En,
        );
        assert_eq!(
            (FolderState::Waiting, Some(WaitReason::Device)),
            (s.state, s.wait)
        );
        assert_eq!("folder.cant_reach_device", s.words.key);
        assert_eq!(
            "Wasl can't reach Old phone, so Photos isn't synced there.",
            s.words.text
        );
        // A device last seen is waited for before one that can't be reached.
        let both = with_peers(
            decide(&facts(&p)),
            vec![
                peer("Old phone", DevicePresence::CantReach),
                peer("Laptop", DevicePresence::LastSeen),
            ],
            true,
            Lang::En,
        );
        assert_eq!("folder.waiting_device", both.words.key);
        assert_eq!(Some("Laptop"), both.words.values.device.as_deref());
    }

    #[test]
    fn what_the_devices_have_moves_a_folder_that_would_read_up_to_date() {
        let p = Pair {
            route: crate::Route::Devices,
            ..pair()
        };
        let there = || {
            vec![
                peer("Phone", DevicePresence::Online),
                peer("Laptop", DevicePresence::Online),
            ]
        };
        let ids: Vec<String> = there().into_iter().map(|p| p.device_id).collect();
        let (phone, laptop) = (&ids[..1], &ids[1..]);
        let base = |p: &Pair, only| with_peers(decide(&facts(p)), there(), only, Lang::En);
        let say = |p: &Pair, f: &[String], here: Option<&str>, b: &[String], only| {
            let s = with_what_they_have(base(p, only), f, here, b, only, Lang::En);
            (s.state, s.words.key.clone(), s.words.values.device.clone())
        };
        let of = |state, key: &str, device: &str| (state, key.to_owned(), Some(device.to_owned()));
        let sending = of(FolderState::Syncing, "folder.sending", "Laptop");
        assert_eq!(sending, say(&p, laptop, None, phone, true));
        assert_eq!(sending, say(&p, laptop, None, phone, false), "with Drive too");
        let behind = |name| of(FolderState::Waiting, "folder.device_behind", name);
        assert_eq!(behind("Phone"), say(&p, &[], None, &ids, true));
        assert_eq!(behind("Tablet"), say(&p, &[], Some("Tablet"), &ids, true));
        assert_eq!(
            base(&p, false),
            with_what_they_have(base(&p, false), &[], None, &ids, false, Lang::En),
            "Drive has it"
        );
        let s = with_what_they_have(base(&p, true), laptop, None, &[], true, Lang::Ar);
        assert_eq!(DevicePresence::Syncing, s.peers[1].state);
        assert_eq!(DevicePresence::Online, s.peers[0].state);
        // The person's own stop and what needs them go first.
        let paused = Pair {
            paused: true,
            ..p.clone()
        };
        assert_eq!(
            base(&paused, true).words,
            with_what_they_have(base(&paused, true), &ids, None, &ids, true, Lang::En).words
        );
        let off = Pair { enabled: false, ..p };
        assert_eq!(FolderState::Off, say(&off, &ids, None, &ids, true).0);
    }

    #[test]
    fn a_chosen_way_with_no_device_on_it_says_so_in_one_sentence() {
        let p = pair();
        let laptop = || vec![peer("Laptop", DevicePresence::Online)];
        let online = || with_peers(decide(&facts(&p)), laptop(), true, Lang::En);
        let typed = || FindBy::from("192.168.1.5:4242".to_owned());
        for (by, key) in [
            (FindBy::HomeNetwork, "folder.none_at_home"),
            (FindBy::Tailscale, "folder.none_on_tailscale"),
            (typed(), "folder.none_at_address"),
        ] {
            let s = with_route(online(), by.clone(), false, true, Lang::En);
            assert_eq!(
                (FolderState::Waiting, Some(WaitReason::Device)),
                (s.state, s.wait)
            );
            assert_eq!(key, s.words.key);
            assert_eq!(by, s.find_by);
            let ar = s.in_lang(Lang::Ar).route_note.unwrap();
            assert_eq!(key, ar.key);
            assert_ne!(s.route_note.unwrap().text, ar.text);
            // Drive keeps the folder current: still synced, with the note beside it.
            let drive = with_route(online(), by.clone(), false, false, Lang::En);
            assert_eq!(FolderState::Synced, drive.state);
            assert_eq!(key, drive.route_note.unwrap().key);
            // A device is there: nothing to say.
            let there = with_route(online(), by, true, true, Lang::En);
            assert_eq!((FolderState::Synced, None), (there.state, there.route_note));
        }
        let at = with_route(online(), typed(), false, true, Lang::En);
        assert_eq!(
            "No device answers at 192.168.1.5:4242, so Photos isn't syncing with your devices.",
            at.words.text
        );
        let auto = with_route(online(), FindBy::Automatic, false, true, Lang::En);
        assert_eq!(None, auto.route_note);
        // A folder that is off, or shared with nobody, has nothing to look for.
        let mut off = p.clone();
        off.enabled = false;
        let off = with_peers(decide(&facts(&off)), laptop(), true, Lang::En);
        for s in [off, decide(&facts(&p))] {
            let s = with_route(s, FindBy::Tailscale, false, true, Lang::En);
            assert_eq!(None, s.route_note);
        }
    }

    #[test]
    fn a_folder_says_that_only_one_of_two_devices_chose_the_way() {
        let p = pair();
        let laptop = || vec![peer("Laptop", DevicePresence::Online)];
        let online = |only| with_peers(decide(&facts(&p)), laptop(), only, Lang::En);
        for (which, key) in [
            (OtherWay::RefusedHere, "folder.asked_another_way"),
            (OtherWay::RefusedThere, "folder.refused_way"),
        ] {
            let s = with_other_way(online(true), "Laptop", which, true, Lang::En);
            let note = s.route_note.clone().unwrap();
            assert_eq!((key, &note), (note.key.as_str(), &s.words));
            assert_eq!(
                (FolderState::Waiting, Some(WaitReason::Device)),
                (s.state, s.wait)
            );
            assert!(note.text.contains("Laptop") && note.text.contains("Photos"));
            let ar = s.in_lang(Lang::Ar).route_note.unwrap();
            assert!(ar.text.contains("Laptop") && ar.text.contains("اختر الطريقة نفسها"));
            // Drive keeps the folder current: still synced, with the note beside it.
            let drive = with_other_way(online(false), "Laptop", which, false, Lang::En);
            assert_eq!(FolderState::Synced, drive.state);
            assert_eq!(key, drive.route_note.unwrap().key);
            // What the folder already says about its way stays.
            let none = with_route(online(true), FindBy::Tailscale, false, true, Lang::En);
            let none = with_other_way(none, "Laptop", which, true, Lang::En);
            assert_eq!("folder.none_on_tailscale", none.route_note.unwrap().key);
            let mut off = p.clone();
            off.enabled = false;
            let off = with_other_way(decide(&facts(&off)), "Laptop", which, true, Lang::En);
            assert_eq!(None, off.route_note);
        }
    }

    #[test]
    fn devices_never_change_a_folder_that_has_other_news_or_a_drive_copy() {
        let p = pair();
        let offline = || vec![peer("Laptop", DevicePresence::LastSeen)];
        // Drive keeps the folder current: still synced, the device is listed.
        let drive = with_peers(decide(&facts(&p)), offline(), false, Lang::En);
        assert_eq!((FolderState::Synced, None), (drive.state, drive.wait));
        assert_eq!(1, drive.peers.len());
        // Online devices change nothing.
        let on = with_peers(
            decide(&facts(&p)),
            vec![peer("Laptop", DevicePresence::Syncing)],
            true,
            Lang::En,
        );
        assert_eq!(FolderState::Synced, on.state);
        // A folder that needs the person keeps saying so.
        let mut held = pair();
        held.status.hold_for_preview = true;
        let needs = with_peers(decide(&facts(&held)), offline(), true, Lang::En);
        assert_eq!(FolderState::NeedsYou, needs.state);
        assert_eq!("folder.needs_you", needs.words.key);
    }

    #[test]
    fn a_status_with_peers_reads_back_from_json_and_an_older_one_has_none() {
        let p = pair();
        let s = with_peers(
            decide(&facts(&p)),
            vec![peer("Laptop", DevicePresence::Online)],
            false,
            Lang::En,
        );
        let json = serde_json::to_string(&s).unwrap();
        assert_eq!(s, serde_json::from_str::<FolderStatus>(&json).unwrap());
        let mut v = serde_json::to_value(&s).unwrap();
        assert_eq!("online", v["peers"][0]["state"]);
        v.as_object_mut().unwrap().remove("peers");
        assert!(
            serde_json::from_value::<FolderStatus>(v)
                .unwrap()
                .peers
                .is_empty()
        );
    }
}
