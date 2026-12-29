//! The commands. Each returns the process exit code, or a [`Fail`] with its code and message.

use crate::out::{self, Tone, paint};
use crate::{AccountCmd, BinCmd, Cmd, DaemonCmd, DeviceCmd, PairCmd, ServiceCmd, Target, VaultCmd, ViewCmd};
use std::collections::HashMap;
use std::io::{BufRead, IsTerminal, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use wasl_cli::{i18n, service, t, words};
use wasl_ipc::{
    Account, Client, ClientError, DaemonStatus, ErrorKind, Event, LocalChangeKind, Overall, PairState, Paths,
    RemoteError,
};
use wasl_proto::syncthing::SyncthingFolder;
use wasl_proto::{
    Action, BinEntry, BinSide, Pair, Phase, PlanSummary, Progress, Route, RunOutcome, RunStatus, SyncMode,
    Trigger,
};
use wasl_proto::{Rendered, Values};

pub const OK: u8 = 0;
pub const GENERAL: u8 = 1;
pub const USAGE: u8 = 2;
pub const NOT_RUNNING: u8 = 3;
pub const NOT_FOUND: u8 = 4;
pub const AUTH: u8 = 5;
/// Ended by Ctrl+C.
pub const INTERRUPTED: u8 = 130;
/// `wasl problems` found something for the person to do.
pub const NEEDS_YOU: u8 = 6;

#[derive(Debug)]
pub struct Fail {
    pub code: u8,
    pub message: String,
    /// The raw cause, made safe; printed only behind `--details`.
    pub details: Option<String>,
}

impl Fail {
    pub fn new(code: u8, message: String) -> Fail {
        Fail {
            code,
            message,
            details: None,
        }
    }

    /// A failure worded by the catalogue.
    pub fn said(code: u8, r: Rendered) -> Fail {
        Fail {
            code,
            message: r.text,
            details: r.details.filter(|_| words::details_wanted()),
        }
    }
}

impl From<ClientError> for Fail {
    fn from(e: ClientError) -> Fail {
        let none = Values::default();
        match e {
            ClientError::NotRunning => Fail::said(NOT_RUNNING, words::say("daemon.not_running", &none, None)),
            ClientError::Untrusted => Fail::said(GENERAL, words::say("daemon.untrusted", &none, None)),
            ClientError::NeedsUpdate { behind } => {
                let (key, raw) = match behind {
                    wasl_ipc::Behind::This => (
                        "daemon.client_needs_update",
                        "this wasl needs an update to talk to the running wasld",
                    ),
                    wasl_ipc::Behind::Peer => (
                        "daemon.daemon_needs_update",
                        "the running wasld needs an update to talk to this wasl",
                    ),
                };
                Fail::said(GENERAL, words::say(key, &none, Some(raw)))
            }
            ClientError::Io(e) => Fail::said(
                GENERAL,
                words::say("daemon.connection_lost", &none, Some(&e.to_string())),
            ),
            // A device that is too old, or this one is: the typed reason, worded here in the
            // CLI's language with the device's name (an older daemon sends none, and its answer
            // reads as the network failure below).
            ClientError::Remote(RemoteError {
                needs_update: Some(n),
                message,
                ..
            }) => {
                let shown = n.name.clone().unwrap_or_else(|| n.device.clone());
                Fail::said(
                    GENERAL,
                    words::say(n.behind.key(), &Values::default().device(shown), Some(&message)),
                )
            }
            // One of the two devices was reset since they were paired.
            ClientError::Remote(RemoteError {
                was_reset: Some(r),
                message,
                ..
            }) => Fail::said(
                GENERAL,
                words::say(r.side.key(), &Values::default().device(r.name), Some(&message)),
            ),
            // A folder change a pair rule refused (wasl#61): the catalogue's entry, worded here in
            // the CLI's language from its key and values (an older daemon sends none, and its
            // English answer reads as the invalid request below).
            ClientError::Remote(RemoteError {
                kind,
                pair_rule: Some(w),
                ..
            }) => {
                let code = if kind == ErrorKind::NotFound {
                    NOT_FOUND
                } else {
                    USAGE
                };
                Fail::said(code, words::say(&w.key, &w.values, None))
            }
            ClientError::Remote(r) => {
                let code = match r.kind {
                    ErrorKind::NotFound => NOT_FOUND,
                    ErrorKind::Auth => AUTH,
                    ErrorKind::Invalid | ErrorKind::Unsupported => USAGE,
                    _ => GENERAL,
                };
                // The daemon's typed reason, worded here in the CLI's language from its key and
                // values; an older daemon sends none and the kind words it.
                let (key, values) = match &r.entry {
                    Some(e) => (e.key.as_str(), e.values.clone()),
                    None => (r.kind.key(), none),
                };
                Fail::said(code, words::say(key, &values, Some(&r.message)))
            }
        }
    }
}

pub(crate) type R<T> = Result<T, Fail>;

fn paths() -> R<Paths> {
    Paths::for_user().map_err(|e| Fail::new(GENERAL, e.to_string()))
}

/// Connects to this user's wasld, and follows its language setting unless `WASL_LANG` is set.
pub(crate) async fn connect() -> R<Client> {
    let c = Client::connect(&paths()?).await?;
    // The accounts and folders it reports are kept out of every cause shown from here on.
    if let Ok(st) = c.status().await {
        words::learn(&st);
    }
    if !i18n::forced()
        && let Ok(Some(lang)) = c.setting("language").await
    {
        i18n::apply_setting(&lang);
    }
    Ok(c)
}

pub async fn run(cmd: Cmd) -> R<u8> {
    match cmd {
        Cmd::Status { json } => status(json).await,
        Cmd::Diagnostics => diagnostics().await,
        Cmd::Agent(a) => crate::agent::run(a).await,
        Cmd::Oplog(o) => crate::oplog::run(o).await,
        Cmd::Sync { pair, wait } => sync(pair, wait).await,
        Cmd::Pause(target) => pause(target, true).await,
        Cmd::Resume(target) => pause(target, false).await,
        Cmd::Pair(PairCmd::List { json }) => pair_list(json).await,
        Cmd::Pair(PairCmd::Add {
            local_folder,
            drive_path,
            with,
            all_devices,
            account,
            name,
            method,
            create_drive_folder,
            gitignore,
            presets,
            hidden,
        }) => {
            let rules = Rules {
                gitignore,
                presets,
                hidden,
            };
            let to = Destination {
                drive_path,
                account,
                create: create_drive_folder,
                with,
                all_devices,
            };
            pair_add(&local_folder, to, name, method.mode(), rules).await
        }
        Cmd::Pair(PairCmd::AddDrive {
            pair,
            drive_path,
            account,
            create_drive_folder,
        }) => pair_add_drive(&pair, &drive_path, account.as_deref(), create_drive_folder).await,
        Cmd::Pair(PairCmd::Remove { pair, yes }) => pair_remove(&pair, yes).await,
        Cmd::Pair(PairCmd::Preview { pair, limit, start }) => pair_preview(&pair, limit, start).await,
        Cmd::Ignore { explain, pair, path } => ignore(explain, &pair, &path).await,
        Cmd::Account(AccountCmd::List { json }) => account_list(json).await,
        Cmd::Account(AccountCmd::Add) => account_add().await,
        Cmd::Account(AccountCmd::Remove { email }) => account_remove(&email).await,
        Cmd::History {
            pair,
            limit,
            run,
            json,
        } => match run {
            Some(run) => history_run(&run, json).await,
            None => history(pair, limit, json).await,
        },
        Cmd::Problems { json } => problems(json).await,
        Cmd::Bin(BinCmd::List { pair, limit, json }) => bin_list(pair, limit, json).await,
        Cmd::Bin(BinCmd::Restore { ids }) => bin_restore(ids).await,
        Cmd::Bin(BinCmd::Empty { yes }) => bin_empty(yes).await,
        Cmd::Daemon(DaemonCmd::Start) => daemon_start().await,
        Cmd::Daemon(DaemonCmd::Stop) => daemon_stop().await,
        Cmd::Daemon(DaemonCmd::Status) => daemon_status().await,
        Cmd::Service(ServiceCmd::Install) => service_install(),
        Cmd::Service(ServiceCmd::Uninstall) => service_uninstall(),
        Cmd::Service(ServiceCmd::Status) => service_status(),
        Cmd::Device(DeviceCmd::List { json }) => device_list(json).await,
        Cmd::Device(DeviceCmd::Remove { device, yes }) => device_remove(&device, yes).await,
        Cmd::Device(DeviceCmd::Name { name, json }) => device_name(name.as_deref(), json).await,
        Cmd::Device(DeviceCmd::Port { port, json }) => device_port(port.as_deref(), json).await,
        Cmd::Device(DeviceCmd::Connect { address }) => device_connect(&address).await,
        Cmd::Device(DeviceCmd::Add { yes, json }) => device_pair(None, &[], yes, json).await,
        Cmd::Device(DeviceCmd::Join {
            code,
            yes,
            address,
            json,
        }) => device_pair(Some(&code), &address, yes, json).await,
        Cmd::Device(DeviceCmd::Offers { json, all }) => device_offers(json, all).await,
        Cmd::Device(DeviceCmd::Accept {
            offer,
            folder,
            from,
            name,
        }) => device_accept(&offer, &folder, from.as_deref(), name.as_deref()).await,
        Cmd::Device(DeviceCmd::Decline { offer, from }) => device_decline(&offer, from.as_deref()).await,
        Cmd::Device(DeviceCmd::Keep { device }) => device_keep(&device).await,
        Cmd::Pair(PairCmd::Share { pair, code, with }) => pair_share(&pair, code.as_deref(), &with).await,
        Cmd::Pair(PairCmd::Unshare { pair }) => pair_unshare(&pair).await,
        Cmd::Vault(VaultCmd::Decrypt {
            folder,
            output,
            passphrase_stdin,
            overwrite,
        }) => crate::vault::decrypt(&folder, &output, passphrase_stdin, overwrite),
        Cmd::Vault(VaultCmd::List { json }) => vault_list(json).await,
        Cmd::Vault(VaultCmd::Create {
            drive_folder,
            name,
            account,
            passphrase_stdin,
        }) => vault_create(&drive_folder, name, account.as_deref(), passphrase_stdin).await,
        Cmd::Vault(VaultCmd::Unlock {
            vault,
            account,
            passphrase_stdin,
        }) => vault_unlock(&vault, account.as_deref(), passphrase_stdin).await,
        Cmd::Vault(VaultCmd::Lock { vault }) => vault_lock(&vault).await,
        Cmd::Vault(VaultCmd::Upgrade {
            vault,
            drive_folder,
            account,
            passphrase_stdin,
        }) => vault_upgrade(&vault, &drive_folder, account.as_deref(), passphrase_stdin).await,
        Cmd::View(ViewCmd::List { json }) => view_list(json).await,
        Cmd::View(ViewCmd::Add {
            drive_folder,
            local_path,
            name,
            account,
            cache_limit,
        }) => view_add(&drive_folder, &local_path, name, account.as_deref(), cache_limit).await,
        Cmd::View(ViewCmd::Remove {
            view,
            keep_files,
            yes,
        }) => view_remove(&view, keep_files, yes).await,
        Cmd::View(ViewCmd::Pin { path }) => view_pin(&path, true).await,
        Cmd::View(ViewCmd::Unpin { path }) => view_pin(&path, false).await,
        Cmd::View(ViewCmd::Refresh { view }) => view_refresh(&view).await,
        Cmd::Pin { .. } => Err(Fail::new(USAGE, t!(PinLater))),
    }
}

/// Prints `value` as `--json`, with every catalogue sentence's Details left out unless `--details`
/// asked for them.
fn print_json_safe<T: serde::Serialize>(value: &T) -> R<u8> {
    let mut v = serde_json::to_value(value).map_err(|e| Fail::new(GENERAL, e.to_string()))?;
    words::hide_details(&mut v);
    print_json(&v)
}

pub(crate) fn print_json<T: serde::Serialize>(value: &T) -> R<u8> {
    let s = serde_json::to_string_pretty(value).map_err(|e| Fail::new(GENERAL, e.to_string()))?;
    println!("{s}");
    Ok(OK)
}

// ------------------------------------------------------------------- pair references

/// Finds a pair by exact id, exact name (any case) or a unique id prefix of 4+ characters.
pub fn find_pair<'a>(pairs: &'a [Pair], reference: &str) -> R<&'a Pair> {
    if let Some(p) = pairs.iter().find(|p| p.id == reference) {
        return Ok(p);
    }
    let lower = reference.to_lowercase();
    let by_name: Vec<&Pair> = pairs.iter().filter(|p| p.name.to_lowercase() == lower).collect();
    let candidates = match by_name.len() {
        1 => return Ok(by_name[0]),
        0 if reference.chars().count() >= 4 => pairs.iter().filter(|p| p.id.starts_with(reference)).collect(),
        0 => Vec::new(),
        _ => by_name,
    };
    match candidates.len() {
        0 => Err(Fail::new(NOT_FOUND, t!(NoSuchPair, reference))),
        1 => Ok(candidates[0]),
        _ => {
            let list: Vec<String> = candidates
                .iter()
                .map(|p| format!("  {}  {}", p.id, p.name))
                .collect();
            Err(Fail::new(USAGE, t!(AmbiguousPair, reference, list.join("\n"))))
        }
    }
}

/// The id of the removed folder `reference` names among the bin's `entries`, matched as
/// [`find_pair`] matches a folder.
fn removed_in_bin(entries: &[BinEntry], reference: &str) -> R<Option<String>> {
    let lower = reference.to_lowercase();
    let mut all: Vec<(&str, &str)> = entries
        .iter()
        .map(|b| {
            let name = b.entry.pair_name.as_deref().unwrap_or_default();
            (b.entry.pair_id.as_str(), name)
        })
        .collect();
    all.sort_unstable();
    all.dedup_by_key(|(id, _)| *id);
    if let Some((id, _)) = all.iter().find(|(id, _)| *id == reference) {
        return Ok(Some((*id).to_owned()));
    }
    let mut found: Vec<_> = all
        .iter()
        .filter(|(_, name)| name.to_lowercase() == lower)
        .collect();
    if found.is_empty() && reference.chars().count() >= 4 {
        found = all.iter().filter(|(id, _)| id.starts_with(reference)).collect();
    }
    match found.as_slice() {
        [] => Ok(None),
        [(id, _)] => Ok(Some((*id).to_owned())),
        many => {
            let list: Vec<String> = many
                .iter()
                .map(|(id, name)| format!("  {id}  {}", i18n::clean(name)))
                .collect();
            Err(Fail::new(USAGE, t!(AmbiguousPair, reference, list.join("\n"))))
        }
    }
}

async fn resolve(c: &Client, reference: &str) -> R<Pair> {
    let pairs = c.pairs().await?;
    find_pair(&pairs, reference).cloned()
}

// ------------------------------------------------------------------- labels

fn method_label(m: SyncMode) -> String {
    match m {
        SyncMode::TwoWay => t!(MethodTwoWay),
        SyncMode::UploadOnly => t!(MethodUploadOnly),
        SyncMode::UploadThenDelete => t!(MethodUploadThenDelete),
        SyncMode::UploadMirror => t!(MethodMirrorUp),
        SyncMode::DownloadOnly => t!(MethodDownloadOnly),
        SyncMode::DownloadThenDelete => t!(MethodDownloadThenDelete),
        SyncMode::DownloadMirror => t!(MethodMirrorDown),
    }
}

fn arrow(m: SyncMode) -> &'static str {
    match (m.uploads(), m.downloads()) {
        (true, true) => "↔",
        (true, false) => "→",
        _ => "←",
    }
}

fn folders(p: &Pair) -> String {
    let other = if p.remote_path.is_empty() {
        t!(YourDevices)
    } else {
        p.remote_path.clone()
    };
    format!("{} {} {}", p.local_root, arrow(p.method), other)
}

fn overall_label(o: Overall) -> (String, Tone) {
    match o {
        Overall::UpToDate => (words::text("overall.synced"), Tone::Good),
        Overall::Syncing => (words::text("overall.syncing"), Tone::Busy),
        Overall::Paused => (words::text("overall.paused"), Tone::Quiet),
        Overall::Waiting => (words::text("overall.waiting"), Tone::Quiet),
        Overall::NeedsYou => (words::text("overall.needs_you"), Tone::Bad),
        Overall::Idle => (words::text("overall.idle"), Tone::Quiet),
    }
}

fn phase_label(p: Phase) -> String {
    match p {
        Phase::Starting => t!(PhaseStarting),
        Phase::ListingRemote => t!(PhaseListingRemote),
        Phase::ScanningLocal => t!(PhaseScanningLocal),
        Phase::Planning => t!(PhasePlanning),
        Phase::Transferring => t!(PhaseTransferring),
        Phase::Deleting => t!(PhaseDeleting),
        Phase::Finishing => t!(PhaseFinishing),
    }
}

fn run_status_label(s: RunStatus) -> (String, Tone) {
    match s {
        RunStatus::Running => (t!(RunRunning), Tone::Busy),
        RunStatus::Success => (t!(RunSuccess), Tone::Good),
        RunStatus::Partial => (t!(RunPartial), Tone::Bad),
        RunStatus::Failed => (t!(RunFailed), Tone::Bad),
        RunStatus::Blocked => (t!(RunBlocked), Tone::Bad),
        RunStatus::Skipped => (t!(RunSkipped), Tone::Quiet),
        RunStatus::Cancelled => (t!(RunCancelled), Tone::Quiet),
    }
}

fn progress_text(p: &Progress) -> String {
    let mut s = phase_label(p.phase);
    if p.total_actions > 0 {
        let pct = p
            .bytes_done
            .saturating_mul(100)
            .checked_div(p.bytes_total)
            .unwrap_or_else(|| p.done_actions.saturating_mul(100) / p.total_actions);
        s.push_str(&format!(" {pct}% · "));
        s.push_str(&t!(FilesOf, p.done_actions, p.total_actions));
        if p.bytes_total > 0 {
            s.push_str(&format!(
                " · {} / {}",
                out::size(p.bytes_done),
                out::size(p.bytes_total)
            ));
        }
    } else if p.checked > 0 {
        s.push_str(" · ");
        s.push_str(&t!(Checked, p.checked));
    }
    s
}

fn overall_tone(state: wasl_proto::OverallState) -> Tone {
    use wasl_proto::OverallState as O;
    match state {
        O::Synced => Tone::Good,
        O::Syncing => Tone::Busy,
        O::Idle | O::Paused | O::Waiting => Tone::Quiet,
        O::PartlySynced | O::NeedsYou => Tone::Bad,
    }
}

/// A folder's line from the status the daemon decided: what needs the person when something does,
/// else the state's words; the live progress while it runs. Nothing here decides a state.
fn folder_line(ps: &PairState, fs: &wasl_proto::FolderStatus) -> (String, Tone) {
    use wasl_proto::FolderState as F;
    let tone = match fs.state {
        F::Synced => Tone::Good,
        F::Syncing => Tone::Busy,
        F::Waiting | F::Off => Tone::Quiet,
        F::PartlySynced | F::NeedsYou | F::Failed => Tone::Bad,
    };
    if fs.state == F::Syncing
        && let Some(pr) = &ps.progress
    {
        return (progress_text(pr), tone);
    }
    if fs.needs_you.is_empty() {
        return (fs.words.text.clone(), tone);
    }
    let items: Vec<&str> = fs.needs_you.iter().map(|r| r.text.as_str()).collect();
    (items.join("; "), tone)
}

/// One word or phrase for where a pair is, with its tone. Only for a daemon that sends no folder
/// status (an older one).
fn pair_state(ps: &PairState, accounts: &[Account]) -> (String, Tone) {
    let p = &ps.pair;
    if ps.running {
        return match &ps.progress {
            Some(pr) => (progress_text(pr), Tone::Busy),
            None => (words::text("overall.syncing"), Tone::Busy),
        };
    }
    if !p.enabled {
        return (t!(StateOff), Tone::Quiet);
    }
    if p.paused {
        return (words::text("overall.paused"), Tone::Quiet);
    }
    if let Some(a) = accounts
        .iter()
        .find(|a| Some(&a.id) == p.account_id.as_ref() && a.auth_error.is_some())
    {
        return (t!(StateSignIn, a.email), Tone::Bad);
    }
    if ps.blocked || p.status.pending_approval {
        return (t!(StateApprove), Tone::Bad);
    }
    if ps.open_conflicts > 0 {
        return (t!(StateConflicts, ps.open_conflicts), Tone::Bad);
    }
    if p.status.only_drive_waits() {
        return (t!(StateDriveWaitingPreview), Tone::Quiet);
    }
    if p.status.hold_for_preview {
        return (t!(StateWaitingPreview), Tone::Quiet);
    }
    match p.status.last_status {
        Some(RunStatus::Failed) => {
            let raw = p.status.last_error.clone().unwrap_or_default();
            let cause = words::run_cause(false, p.status.last_error_kind, &raw, &p.name).text;
            (t!(StateFailed, cause), Tone::Bad)
        }
        Some(RunStatus::Partial) => match &p.status.last_error {
            Some(raw) => (words::run_cause(true, None, raw, &p.name).text, Tone::Bad),
            None => (t!(RunPartial), Tone::Bad),
        },
        Some(RunStatus::Blocked) => (t!(StateApprove), Tone::Bad),
        None => (t!(StateNeverSynced), Tone::Quiet),
        _ => (words::text("overall.synced"), Tone::Good),
    }
}

fn changes(uploaded: u32, downloaded: u32, deleted: u32) -> String {
    t!(Changes, uploaded, downloaded, deleted)
}

/// [`changes`] of a run in the history, then what else it did, when it did.
fn run_changes(s: &wasl_proto::RunStats) -> String {
    let mut text = changes(
        s.uploaded,
        s.downloaded + s.exported,
        s.deleted_local + s.deleted_remote,
    );
    let more = [
        (s.renamed > 0).then(|| t!(ChangesRenamed, s.renamed)),
        (s.folders > 0).then(|| t!(ChangesFolders, s.folders)),
        (s.changed_here > 0).then(|| t!(ChangesHere, s.changed_here)),
        (s.waiting > 0).then(|| t!(ChangesWaiting, s.waiting)),
    ];
    for part in more.into_iter().flatten() {
        text.push_str(if words::lang() == wasl_proto::Lang::Ar {
            "، "
        } else {
            ", "
        });
        text.push_str(&part);
    }
    text
}

fn summary_changes(s: &PlanSummary) -> String {
    changes(
        s.uploads,
        s.downloads + s.exports,
        s.delete_local + s.delete_remote,
    )
}

// ------------------------------------------------------------------- status

async fn diagnostics() -> R<u8> {
    let c = connect().await?;
    print!("{}", c.diagnostics().await?);
    Ok(0)
}

async fn status(json: bool) -> R<u8> {
    let c = connect().await?;
    // The daemon words each folder's status in the language this command speaks, so `--json` and the
    // table below carry the same sentences.
    let mut st: DaemonStatus = c.status_in(words::lang()).await?;
    if json {
        // The daemon's value, its raw causes redacted, an account's sign-in problem worded beside
        // the daemon's own fields, and every sentence's Details behind `--details`.
        for p in &mut st.pairs {
            if let Some(e) = &mut p.pair.status.last_error {
                *e = words::plain(e);
            }
        }
        let mut v = serde_json::to_value(&st).map_err(|e| Fail::new(GENERAL, e.to_string()))?;
        v["accounts"] = st.accounts.iter().map(words::account_json).collect();
        words::hide_details(&mut v);
        return print_json(&v);
    }
    let (overall, tone) = match &st.overall_status {
        Some(o) => (o.words.text.clone(), overall_tone(o.state)),
        None => overall_label(st.overall),
    };
    println!("{}", paint(&t!(StatusHeader, st.version, overall), tone));
    for a in st.accounts.iter().filter(|a| a.auth_error.is_some()) {
        println!("{}", paint(&t!(AccountNeedsSignIn, a.email), Tone::Bad));
    }
    if st.pairs.is_empty() {
        println!("{}", t!(NoPairs));
        return Ok(OK);
    }
    println!();
    let mut rows = vec![vec![t!(ColName), t!(ColFolders), t!(ColState), t!(ColLastSync)]];
    for ps in &st.pairs {
        let (state, tone) = match &ps.status {
            Some(fs) => folder_line(ps, fs),
            None => pair_state(ps, &st.accounts),
        };
        rows.push(vec![
            ps.pair.name.clone(),
            folders(&ps.pair),
            out::styled(&state, tone),
            ps.pair
                .status
                .last_success_at
                .map(out::when)
                .unwrap_or_else(|| t!(Never)),
        ]);
    }
    print!("{}", out::table(&rows));
    let others: Vec<&wasl_proto::DeviceStatus> = st.devices.iter().filter(|d| !d.this_device).collect();
    if !others.is_empty() {
        println!();
        let mut rows = vec![vec![t!(ColName), t!(ColState)]];
        for d in others {
            let (words, tone) = device_words(d);
            rows.push(vec![i18n::clean(&d.name), out::styled(&words, tone)]);
        }
        print!("{}", out::table(&rows));
    }
    Ok(OK)
}

/// A device's state as the engine worded it, and its tone. Nothing here decides a state.
fn device_words(d: &wasl_proto::DeviceStatus) -> (String, Tone) {
    use wasl_proto::DevicePresence as P;
    let tone = match d.state {
        P::Online | P::Syncing => Tone::Good,
        P::LastSeen => Tone::Quiet,
        P::CantReach => Tone::Bad,
    };
    (d.words.text.clone(), tone)
}

// ------------------------------------------------------------------- sync

fn outcome_code(o: &RunOutcome) -> u8 {
    match o.status {
        RunStatus::Success => OK,
        _ if o.error_kind == Some(wasl_proto::ErrorKind::Auth) => AUTH,
        _ => GENERAL,
    }
}

/// A run's line and, behind `--details`, the redacted cause: the raw text stays out of the line.
fn outcome_line(name: &str, o: &RunOutcome) -> (String, Option<String>) {
    let (msg, details) = match &o.message {
        // A successful run's message counts what moved between devices; nothing went wrong.
        Some(raw) if o.status == RunStatus::Success => (String::new(), Some(words::plain(raw))),
        Some(raw) => {
            let r = words::run_cause(o.status == RunStatus::Partial, o.error_kind, raw, name);
            (r.text, r.details)
        }
        None => (
            o.blocker.as_ref().map(|b| format!("{b:?}")).unwrap_or_default(),
            None,
        ),
    };
    let (line, tone) = match o.status {
        RunStatus::Success => (
            t!(
                OutcomeSuccess,
                name,
                o.summary
                    .as_ref()
                    .map(summary_changes)
                    .unwrap_or_else(|| changes(0, 0, 0))
            ),
            Tone::Good,
        ),
        RunStatus::Partial => (t!(OutcomePartial, name, msg), Tone::Bad),
        RunStatus::Failed => (t!(OutcomeFailed, name, msg), Tone::Bad),
        RunStatus::Blocked => (t!(OutcomeBlocked, name, msg), Tone::Bad),
        RunStatus::Skipped => (t!(OutcomeSkipped, name, msg), Tone::Quiet),
        RunStatus::Cancelled => (t!(OutcomeCancelled, name), Tone::Quiet),
        RunStatus::Running => (t!(OutcomeRunning, name), Tone::Busy),
    };
    (paint(line.trim_end_matches([' ', ':']), tone), details)
}

/// Prints an outcome's line, and its cause when `--details` asked for it.
fn print_outcome(name: &str, o: &RunOutcome) {
    let (line, details) = outcome_line(name, o);
    println!("{line}");
    if let Some(d) = details.filter(|_| words::details_wanted()) {
        eprintln!("{}", t!(DetailsLine, d));
    }
}

async fn sync(pair: Option<String>, wait: bool) -> R<u8> {
    run_pairs(pair, wait, Trigger::Manual).await
}

/// Starts one pair (or all) and, with `wait`, follows it to the end. A pair that is already
/// running is followed too, instead of reporting that it did not start.
async fn run_pairs(pair: Option<String>, wait: bool, trigger: Trigger) -> R<u8> {
    let c = connect().await?;
    let pairs = c.pairs().await?;
    let names: HashMap<String, String> = pairs.iter().map(|p| (p.id.clone(), p.name.clone())).collect();
    let target = match &pair {
        Some(r) => Some(find_pair(&pairs, r)?.clone()),
        None if pairs.is_empty() => {
            println!("{}", t!(NoPairs));
            return Ok(OK);
        }
        None => None,
    };
    let mut events = c.subscribe().await?;
    let c = Arc::new(c);
    let mut call = {
        let c = c.clone();
        let id = target.as_ref().map(|p| p.id.clone());
        tokio::spawn(async move {
            match id {
                Some(id) => c.sync(&id, trigger).await.map(|o| vec![o]),
                None => c.sync_all(trigger).await,
            }
        })
    };
    let relevant = |pair_id: &str| target.as_ref().is_none_or(|p| p.id == pair_id);
    let name_of = |pair_id: &str| names.get(pair_id).cloned().unwrap_or_else(|| pair_id.to_owned());
    let tty = out::tty();
    let mut events_open = true;
    let mut last_line: HashMap<String, (Phase, Instant)> = HashMap::new();
    // Set when the pair was already running: the answer came at once, the end comes as an event.
    let mut following = false;
    loop {
        tokio::select! {
            res = &mut call, if !following => {
                let outcomes = res.map_err(|e| Fail::new(GENERAL, e.to_string()))??;
                let busy = target.is_some()
                    && outcomes.first().is_some_and(|o| {
                        o.status == RunStatus::Skipped && o.message.as_deref() == Some(wasl_proto::ALREADY_RUNNING)
                    });
                if busy && wait && events_open {
                    following = true;
                    continue;
                }
                out::finish_progress_line();
                return Ok(report_outcomes(target.as_ref(), &outcomes));
            }
            ev = events.recv(), if events_open => match ev {
                None => events_open = false,
                Some(Event::Progress { progress }) if relevant(&progress.pair_id) => {
                    if !wait {
                        match &target {
                            Some(p) => println!("{}", t!(SyncStarted, p.name)),
                            None => println!("{}", t!(SyncStartedAll)),
                        }
                        println!("{}", t!(SyncFollow));
                        return Ok(OK);
                    }
                    let line = format!("{}: {}", name_of(&progress.pair_id), progress_text(&progress));
                    if tty {
                        out::progress_line(&line);
                    } else {
                        let due = match last_line.get(&progress.pair_id) {
                            Some((phase, at)) => *phase != progress.phase || at.elapsed() >= Duration::from_secs(5),
                            None => true,
                        };
                        if due {
                            println!("{}", out::clean(&line));
                            last_line.insert(progress.pair_id.clone(), (progress.phase, Instant::now()));
                        }
                    }
                }
                Some(Event::RunFinished { pair_id, outcome, .. }) if following && relevant(&pair_id) => {
                    out::finish_progress_line();
                    return Ok(report_outcomes(target.as_ref(), &[outcome]));
                }
                Some(Event::RunFinished { pair_id, outcome, .. }) if wait && target.is_none() => {
                    out::finish_progress_line();
                    print_outcome(&name_of(&pair_id), &outcome);
                }
                Some(Event::ShuttingDown) => {
                    out::finish_progress_line();
                    return Err(Fail::new(GENERAL, t!(DaemonShuttingDown)));
                }
                Some(_) => {}
            }
        }
    }
}

fn report_outcomes(target: Option<&Pair>, outcomes: &[RunOutcome]) -> u8 {
    match target {
        Some(p) => {
            let o = outcomes.first();
            match o {
                Some(o) => {
                    print_outcome(&p.name, o);
                    if o.status == RunStatus::Blocked {
                        println!("{}", t!(SeePreview, p.name));
                    }
                    if o.status == RunStatus::Skipped
                        && o.message.as_deref() == Some(wasl_proto::HOLD_MESSAGE)
                    {
                        println!("{}", t!(StartWithPreview, p.name));
                    }
                    outcome_code(o)
                }
                None => OK,
            }
        }
        None => {
            let ok = outcomes.iter().filter(|o| o.status == RunStatus::Success).count();
            let bad = outcomes.len() - ok;
            println!("{}", t!(SyncAllSummary, ok, bad));
            outcomes.iter().map(outcome_code).max().unwrap_or(OK)
        }
    }
}

// ------------------------------------------------------------------- pause / resume

async fn pause(target: Target, paused: bool) -> R<u8> {
    let c = connect().await?;
    let pairs = c.pairs().await?;
    let chosen: Vec<&Pair> = if target.all {
        pairs.iter().collect()
    } else {
        let r = target.pair.as_deref().unwrap_or_default();
        vec![find_pair(&pairs, r)?]
    };
    if chosen.is_empty() {
        println!("{}", t!(NoPairs));
    }
    for p in chosen {
        c.set_paused(&p.id, paused, None).await?;
        if paused {
            println!("{}", t!(Paused, p.name));
        } else {
            println!("{}", t!(Resumed, p.name));
        }
    }
    Ok(OK)
}

// ------------------------------------------------------------------- pairs

async fn pair_list(json: bool) -> R<u8> {
    let c = connect().await?;
    let pairs = c.pairs().await?;
    if json {
        return print_json(&pairs);
    }
    if pairs.is_empty() {
        println!("{}", t!(NoPairs));
        return Ok(OK);
    }
    let mut rows = vec![vec![
        t!(ColId),
        t!(ColName),
        t!(ColMethod),
        t!(ColLocal),
        t!(ColDrive),
        t!(ColState),
    ]];
    for p in &pairs {
        let state = if !p.enabled {
            t!(StateOff)
        } else if p.paused {
            words::text("overall.paused")
        } else {
            t!(StateOn)
        };
        rows.push(vec![
            out::short_id(&p.id),
            p.name.clone(),
            method_label(p.method),
            p.local_root.clone(),
            // A folder of your devices alone has none.
            if p.remote_path.is_empty() {
                "-".to_owned()
            } else {
                p.remote_path.clone()
            },
            state,
        ]);
    }
    print!("{}", out::table(&rows));
    Ok(OK)
}

/// "Photos" → "My Drive/Photos"; paths already under My Drive or a shared drive stay.
pub fn normalise_drive_path(path: &str) -> String {
    let p = path
        .trim()
        .trim_matches(|c| c == '/' || c == '\\')
        .replace('\\', "/");
    let lower = p.to_lowercase();
    if lower == "my drive" || lower.starts_with("my drive/") || lower.starts_with("shared drives/") {
        p
    } else if p.is_empty() {
        "My Drive".into()
    } else {
        format!("My Drive/{p}")
    }
}

fn new_id() -> R<String> {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).map_err(|e| Fail::new(GENERAL, e.to_string()))?;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    ))
}

/// The account named (by email or id), or the only one signed in.
fn pick_account<'a>(accounts: &'a [Account], account: Option<&str>) -> R<&'a Account> {
    match account {
        Some(email) => accounts
            .iter()
            .find(|a| a.email.eq_ignore_ascii_case(email) || a.id == email)
            .ok_or_else(|| Fail::new(NOT_FOUND, t!(NoSuchAccount, email))),
        None => match accounts {
            [] => Err(Fail::new(AUTH, t!(NoAccounts))),
            [one] => Ok(one),
            many => {
                let list: Vec<String> = many.iter().map(|a| format!("  {}", a.email)).collect();
                Err(Fail::new(USAGE, t!(ChooseAccount, list.join("\n"))))
            }
        },
    }
}

/// What `pair add` leaves out besides `.waslignore` files.
struct Rules {
    gitignore: bool,
    presets: Vec<String>,
    hidden: bool,
}

/// Where `pair add` syncs the folder to.
struct Destination {
    drive_path: Option<String>,
    account: Option<String>,
    create: bool,
    with: Vec<String>,
    all_devices: bool,
}

async fn pair_add(
    local: &str,
    to: Destination,
    name: Option<String>,
    method: SyncMode,
    rules: Rules,
) -> R<u8> {
    for p in &rules.presets {
        if !wasl_proto::is_valid_preset_id(p) {
            return Err(Fail::new(USAGE, t!(UnknownPreset, p)));
        }
    }
    let c = connect().await?;
    let folder = std::path::absolute(local).map_err(|e| Fail::new(USAGE, e.to_string()))?;
    if !folder.is_dir() {
        return Err(Fail::new(NOT_FOUND, t!(NoSuchFolder, folder.display())));
    }
    // Before anything is made, so that a wrong name leaves nothing behind.
    let shared = to.all_devices || !to.with.is_empty();
    // As for a service that can't share a folder with devices: asked only after the Drive folder
    // was made, it would leave that folder behind.
    let share_since = wasl_ipc::Request::SharePairWith {
        id: String::new(),
        share: None,
        all: false,
        devices: Vec::new(),
    }
    .since();
    if shared && c.protocol < share_since {
        return Err(ClientError::NeedsUpdate {
            behind: wasl_ipc::Behind::Peer,
        }
        .into());
    }
    let (devices, waiting) = if to.all_devices {
        other_devices(&c).await?
    } else {
        (named_devices(&c, &to.with).await?, Vec::new())
    };
    let name = name.unwrap_or_else(|| {
        folder
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| folder.display().to_string())
    });
    // Asked before a Drive folder is made: a failure here leaves nothing behind.
    let syncthing = syncthing_rules(&c, &folder).await?;
    let root = folder.display().to_string();
    let mut pair = Pair::new(&new_id()?, &name, &root);
    if let Some(drive_path) = &to.drive_path {
        let accounts = c.accounts().await?;
        let account = pick_account(&accounts, to.account.as_deref())?;
        let drive_path = normalise_drive_path(drive_path);
        let drive = c.resolve_drive_path(&account.id, &drive_path, to.create).await?;
        pair.account_id = Some(account.id.clone());
        pair.drive_folder_id = Some(drive.id);
        pair.drive_id = drive.drive_id;
        pair.remote_path = drive_path;
    } else {
        pair.route = Route::Devices;
    }
    pair.method = method;
    pair.honor_gitignore = rules.gitignore;
    pair.presets = rules.presets;
    pair.sync_hidden = rules.hidden;
    if let Some(found) = &syncthing {
        pair.ordered_rules = Some(found.rules.clone()).filter(|r| !r.is_empty());
        // Syncthing syncs hidden files, and they stay in step.
        pair.sync_hidden = true;
    }
    let now = out::now_ms();
    pair.created_at = now;
    pair.updated_at = now;
    c.create_pair(pair.clone()).await?;
    if shared
        && let Err(e) = c
            .share_pair_with(&pair.id, None, to.all_devices, ids_of(&devices))
            .await
    {
        // A folder that reaches no device is not what was asked for: taken back.
        if c.delete_pair(&pair.id).await.is_err() {
            eprintln!("{}", t!(PairStays, pair.name));
        }
        return Err(e.into());
    }
    println!(
        "{}",
        t!(PairAdded, pair.name, folders(&pair), method_label(method))
    );
    if let Some(found) = &syncthing {
        say_syncthing(found);
    }
    if to.all_devices {
        println!("{}", t!(PairForAll, pair.name, names_of(&devices)));
        if !waiting.is_empty() {
            println!("{}", t!(PairNotForNew, names_of(&waiting)));
        }
    } else if shared {
        println!("{}", t!(PairOffered, pair.name, names_of(&devices)));
    }
    println!("{}", t!(PairAddedNext, pair.name));
    Ok(OK)
}

/// What Syncthing's `.stignore` in `folder` becomes, when the folder is one Syncthing kept.
async fn syncthing_rules(c: &wasl_ipc::Client, folder: &Path) -> R<Option<SyncthingFolder>> {
    // A folder with neither mark is not asked about, so an older service still takes it.
    if !folder.join(".stignore").exists() && !folder.join(".stfolder").exists() {
        return Ok(None);
    }
    let found = c
        .syncthing_folder(&folder.to_string_lossy(), words::lang())
        .await?;
    Ok(Some(found).filter(|f| f.is_syncthing))
}

fn say_syncthing(found: &SyncthingFolder) {
    println!("{}", t!(SyncthingCarried, found.rules.len()));
    if found.problems.is_empty() {
        return;
    }
    println!("{}", t!(SyncthingNotCarried));
    for p in &found.problems {
        let file = i18n::clean(&p.file);
        match p.line {
            0 => println!("{}", t!(SyncthingFile, file, p.words.text)),
            line => println!(
                "{}",
                t!(SyncthingLine, file, line, i18n::clean(&p.text), p.words.text)
            ),
        }
    }
}

async fn pair_add_drive(reference: &str, drive_path: &str, account: Option<&str>, create: bool) -> R<u8> {
    let c = connect().await?;
    let p = resolve(&c, reference).await?;
    let accounts = c.accounts().await?;
    let account = pick_account(&accounts, account)?;
    let path = normalise_drive_path(drive_path);
    let p = c
        .add_drive(&p.id, &account.id, &path, create, words::lang())
        .await?;
    println!("{}", t!(DriveAdded, p.name, path));
    println!("{}", t!(PairAddedNext, p.name));
    Ok(OK)
}

/// Asks on a terminal; without one, the command needs `--yes`.
pub(crate) fn confirm(question: &str) -> R<bool> {
    if !std::io::stdin().is_terminal() {
        return Err(Fail::new(USAGE, t!(NeedsYes)));
    }
    asked(std::io::stdout(), std::io::stdin().lock(), question)
}

/// The question, written to `to`, and whether what `from` answers is a yes. A question that could
/// not be shown is not answered: whatever is typed was not typed to it.
fn asked(mut to: impl Write, mut from: impl BufRead, question: &str) -> R<bool> {
    if write!(to, "{question} {} ", t!(YesNo))
        .and_then(|()| to.flush())
        .is_err()
    {
        return Ok(false);
    }
    let mut answer = String::new();
    from.read_line(&mut answer)
        .map_err(|e| Fail::new(GENERAL, e.to_string()))?;
    let a = answer.trim().to_lowercase();
    Ok(matches!(a.as_str(), "y" | "yes" | "ن" | "نعم"))
}

async fn pair_remove(reference: &str, yes: bool) -> R<u8> {
    let c = connect().await?;
    let p = resolve(&c, reference).await?;
    println!("{}", t!(RemoveWhat, p.name, folders(&p)));
    println!("{}", t!(FilesNotTouched));
    if !yes && !confirm(&t!(RemoveAsk))? {
        println!("{}", t!(NothingChanged));
        return Ok(OK);
    }
    c.delete_pair(&p.id).await?;
    println!("{}", t!(PairRemoved, p.name));
    Ok(OK)
}

/// `devices`: a pair synced with devices only, whose other side is not Drive.
fn action_line(a: &Action, sizes: &HashMap<String, u64>, devices: bool) -> Option<(String, String, String)> {
    let size_of = |key: &str| sizes.get(key).map(|s| out::size(*s)).unwrap_or_default();
    Some(match a {
        Action::Upload { key, local, .. } => {
            let act = if devices { t!(ActSend) } else { t!(ActUpload) };
            (act, key.clone(), out::size(local.size))
        }
        Action::Download { key, remote, .. } => (
            t!(ActDownload),
            key.clone(),
            remote.size.map(out::size).unwrap_or_default(),
        ),
        Action::Export { key, .. } => (t!(ActExport), key.clone(), String::new()),
        Action::DeleteLocal { key, .. } => (t!(ActDeleteLocal), key.clone(), size_of(key)),
        Action::DeleteRemote { key, .. } => {
            let act = if devices {
                t!(ActDeleteThere)
            } else {
                t!(ActDeleteRemote)
            };
            (act, key.clone(), size_of(key))
        }
        Action::Conflict { key, .. } => (t!(ActConflict), key.clone(), String::new()),
        Action::MkdirLocal { key, .. } => (t!(ActMkdirLocal), key.clone(), String::new()),
        Action::MkdirRemote { key, .. } => {
            let act = if devices {
                t!(ActMkdirThere)
            } else {
                t!(ActMkdirRemote)
            };
            (act, key.clone(), String::new())
        }
        Action::Skip { key, reason, why, .. } => {
            let why = why
                .filter(|w| *w != wasl_proto::PlanReason::Other)
                .map(|w| words::text(&format!("reason.{}", w.code())));
            (t!(ActSkip), key.clone(), why.unwrap_or_else(|| reason.clone()))
        }
        Action::Adopt { .. } | Action::Forget { .. } | Action::RefreshState { .. } => return None,
    })
}

/// `--start`: the plan was shown, so start it (Trigger::Preview also lifts a new pair's hold).
async fn start_after_preview(reference: &str, start: bool) -> R<u8> {
    if !start {
        return Ok(OK);
    }
    println!();
    run_pairs(Some(reference.to_owned()), true, Trigger::Preview).await
}

/// The catalogue's words for `texts`, in the caller's language; the English itself from an older daemon,
/// and for an entry only a newer daemon knows.
fn in_words(texts: &[String], entries: &[wasl_proto::Rendered]) -> Vec<String> {
    if texts.len() != entries.len() {
        return texts.to_vec();
    }
    entries
        .iter()
        .zip(texts)
        .map(|(w, text)| match wasl_proto::words::entry(&w.key) {
            Some(_) => i18n::clean(&words::say(&w.key, &w.values, None).text).to_string(),
            None => i18n::clean(text).to_string(),
        })
        .collect()
}

async fn pair_preview(reference: &str, limit: usize, start: bool) -> R<u8> {
    let c = connect().await?;
    let p = resolve(&c, reference).await?;
    let devices = p.route == wasl_proto::Route::Devices;
    let pv = c.preview(&p.id).await?;
    let s = &pv.plan.summary;
    println!("{}", t!(PreviewOf, p.name, folders(&p)));
    if devices {
        println!("{}", t!(PreviewDevicesOnly, p.name));
    }
    println!();
    let rows = vec![
        vec![
            if devices {
                t!(SumSendDevices)
            } else {
                t!(SumUploads)
            },
            t!(FilesSized, s.uploads, out::size(s.upload_bytes)),
        ],
        vec![
            if devices {
                t!(SumFromDevices)
            } else {
                t!(SumDownloads)
            },
            t!(FilesSized, s.downloads + s.exports, out::size(s.download_bytes)),
        ],
        vec![t!(SumDeleteLocal), s.delete_local.to_string()],
        vec![
            if devices {
                t!(SumDeleteThere)
            } else {
                t!(SumDeleteRemote)
            },
            s.delete_remote.to_string(),
        ],
        vec![t!(SumConflicts), s.conflicts.to_string()],
        vec![t!(SumUnchanged), s.unchanged.to_string()],
    ];
    let mut rows = rows;
    // "Then delete" methods remove what they sent: the preview says so (E2E 2026-10).
    if s.moved_after_transfer > 0 {
        let label = match p.method {
            SyncMode::DownloadThenDelete => t!(SumMovedOffDrive),
            _ => t!(SumMovedOffHere),
        };
        rows.insert(4, vec![label, s.moved_after_transfer.to_string()]);
    }
    // No header row: indent every line.
    for line in out::table(
        &[vec![String::new(), String::new()]]
            .into_iter()
            .chain(rows)
            .collect::<Vec<_>>(),
    )
    .lines()
    .skip(1)
    {
        println!("  {line}");
    }
    if pv.plan.blocked || s.blocked_reason.is_some() {
        println!();
        println!(
            "{}",
            paint(
                &t!(
                    PreviewBlocked,
                    match &s.held {
                        Some(h) => words::say(&h.key, &h.values, None).text,
                        None => s.blocked_reason.clone().unwrap_or_default(),
                    }
                ),
                Tone::Bad
            )
        );
    }
    let warnings = in_words(&s.warnings, &s.warning_words);
    for w in &warnings {
        println!("{}", t!(Warning, w));
    }
    // The warnings are among the notes too: each is said once.
    let notes = in_words(&pv.notes, &pv.note_words);
    for n in notes.iter().filter(|n| !warnings.contains(n)).chain(&pv.infos) {
        println!("{}", t!(Note, n));
    }
    // Every item a note is about, which the apps list in its details.
    if words::details_wanted() {
        for details in pv
            .note_words
            .iter()
            .filter_map(|w| w.in_lang(words::lang()).details)
        {
            for name in details.lines() {
                println!("  {}", i18n::clean(name));
            }
        }
    }
    let lines: Vec<(String, String, String)> = pv
        .plan
        .actions
        .iter()
        .filter_map(|a| action_line(a, &pv.sizes, devices))
        .collect();
    println!();
    if lines.is_empty() {
        // Not so while files wait to be compared: the note above says it.
        if s.not_compared == 0 {
            println!("{}", t!(NothingToDo));
        }
        return start_after_preview(reference, start).await;
    }
    println!("{}", t!(FirstChanges, lines.len().min(limit), lines.len()));
    let rows: Vec<Vec<String>> = std::iter::once(vec![String::new(); 3])
        .chain(lines.into_iter().take(limit).map(|(a, b, c)| vec![a, b, c]))
        .collect();
    for line in out::table(&rows).lines().skip(1) {
        println!("  {line}");
    }
    start_after_preview(reference, start).await
}

// ------------------------------------------------------------------- ignore

/// A path as the engine keys it: relative to the pair's folder, `/`-separated.
pub fn relative_key(local_root: &str, path: &str) -> String {
    let norm = |s: &str| s.replace('\\', "/");
    let root = norm(local_root).trim_end_matches('/').to_owned();
    let p = norm(path);
    let rel = if !root.is_empty()
        && p.len() > root.len()
        && p[..root.len()].eq_ignore_ascii_case(&root)
        && p.as_bytes()[root.len()] == b'/'
    {
        p[root.len() + 1..].to_owned()
    } else {
        p
    };
    rel.trim_start_matches("./").trim_matches('/').to_owned()
}

async fn ignore(explain: bool, reference: &str, path: &str) -> R<u8> {
    if !explain {
        return Err(Fail::new(USAGE, t!(IgnoreNeedsExplain)));
    }
    let c = connect().await?;
    let p = resolve(&c, reference).await?;
    let key = relative_key(&p.local_root, path);
    let e = c.ignore_explain(&p.id, &key).await?;
    if e.ignored {
        println!("{}", t!(IsIgnored, key));
    } else if e.note.is_some() {
        // Explain checked this device only; the note says what Drive may still decide.
        println!("{}", t!(NotIgnoredHere, key));
    } else {
        println!("{}", t!(NotIgnored, key));
    }
    if let Some(rule) = &e.rule {
        println!("  {}", t!(IgnoreRule, rule));
    }
    if let Some(src) = &e.source {
        println!("  {}", t!(IgnoreSource, src));
    }
    if let Some(note) = &e.note {
        println!("  {note}");
    }
    Ok(OK)
}

// ------------------------------------------------------------------- accounts

async fn account_list(json: bool) -> R<u8> {
    let c = connect().await?;
    let accounts = c.accounts().await?;
    if json {
        return print_json_safe(&accounts.iter().map(words::account_json).collect::<Vec<_>>());
    }
    if accounts.is_empty() {
        println!("{}", t!(NoAccounts));
        return Ok(OK);
    }
    let mut rows = vec![vec![t!(ColAccount), t!(ColState)]];
    let mut details = Vec::new();
    for a in &accounts {
        rows.push(vec![
            a.email.clone(),
            match words::account_problem(a) {
                Some(w) => {
                    details.extend(w.details.clone().map(|d| (a.email.clone(), d)));
                    out::styled(&w.text, Tone::Bad)
                }
                None => out::styled(&t!(SignedIn), Tone::Good),
            },
        ]);
    }
    print!("{}", out::table(&rows));
    if words::details_wanted() {
        for (email, d) in details {
            eprintln!("{email}: {}", t!(DetailsLine, d));
        }
    }
    Ok(OK)
}

async fn account_add() -> R<u8> {
    let c = connect().await?;
    let mut events = c.subscribe().await?;
    let url = c.add_account().await?;
    println!("{}", t!(SignInBrowser));
    println!("{}", t!(SignInUrl, url));
    let wait = async {
        while let Some(ev) = events.recv().await {
            match ev {
                Event::AccountAdded { account } => {
                    println!("{}", t!(AccountAdded, account.email));
                    return Ok(OK);
                }
                Event::AccountFailed { message } => {
                    return Err(Fail::new(AUTH, t!(AccountFailed, message)));
                }
                Event::ShuttingDown => return Err(Fail::new(GENERAL, t!(DaemonShuttingDown))),
                _ => {}
            }
        }
        Err(Fail::new(
            GENERAL,
            words::say("daemon.connection_lost", &Values::default(), None).text,
        ))
    };
    match tokio::time::timeout(Duration::from_secs(300), wait).await {
        Ok(r) => r,
        Err(_) => Err(Fail::new(GENERAL, t!(SignInTimeout))),
    }
}

async fn account_remove(email: &str) -> R<u8> {
    let c = connect().await?;
    let accounts = c.accounts().await?;
    let a = accounts
        .iter()
        .find(|a| a.email.eq_ignore_ascii_case(email) || a.id == email)
        .ok_or_else(|| Fail::new(NOT_FOUND, t!(NoSuchAccount, email)))?;
    c.remove_account(&a.id).await?;
    println!("{}", t!(AccountRemoved, a.email));
    Ok(OK)
}

// ------------------------------------------------------------------- history, problems

// ------------------------------------------------------------------------------ devices

async fn device_list(json: bool) -> R<u8> {
    let c = connect().await?;
    let info = c.devices().await?;
    if json {
        return print_json(&info);
    }
    // The same words the status shows (None from an older daemon: the older labels below).
    let worded: Vec<wasl_proto::DeviceStatus> = c
        .status_in(words::lang())
        .await
        .map(|st| st.devices)
        .unwrap_or_default();
    if !info.enabled {
        println!("{}", t!(DevicesOff));
        return Ok(OK);
    }
    let mut rows = vec![vec![t!(ColName), t!(ColKind), t!(ColId), t!(ColState)]];
    for d in &info.devices {
        let state = if !d.known && !d.this_device {
            out::styled(&t!(DeviceNew), Tone::Bad)
        } else if d.this_device {
            out::styled(&t!(ThisDevice), Tone::Good)
        } else if let Some(ds) = worded.iter().find(|w| w.id == d.id) {
            let (words, tone) = device_words(ds);
            let how = match d.path.filter(|_| d.connected) {
                Some(wasl_ipc::LinkPath::Lan) => format!(" ({})", t!(PathLan)),
                Some(wasl_ipc::LinkPath::Private) => format!(" ({})", t!(PathPrivate)),
                Some(wasl_ipc::LinkPath::Direct) => format!(" ({})", t!(PathDirect)),
                Some(wasl_ipc::LinkPath::Punched) => format!(" ({})", t!(PathPunched)),
                None => String::new(),
            };
            out::styled(&format!("{words}{how}"), tone)
        } else if d.connected {
            let how = match d.path {
                Some(wasl_ipc::LinkPath::Lan) => t!(PathLan),
                Some(wasl_ipc::LinkPath::Private) => t!(PathPrivate),
                Some(wasl_ipc::LinkPath::Direct) => t!(PathDirect),
                Some(wasl_ipc::LinkPath::Punched) => t!(PathPunched),
                None => String::new(),
            };
            let label = if how.is_empty() {
                t!(Connected)
            } else {
                format!("{} ({how})", t!(Connected))
            };
            out::styled(&label, Tone::Good)
        } else {
            out::styled(&t!(NotConnected), Tone::Quiet)
        };
        let kind = match d.kind {
            Some(wasl_ipc::DeviceKind::Desktop) => t!(KindDesktop),
            Some(wasl_ipc::DeviceKind::Laptop) => t!(KindLaptop),
            Some(wasl_ipc::DeviceKind::Phone) => t!(KindPhone),
            None => "-".into(),
        };
        rows.push(vec![i18n::clean(&d.name), kind, d.id.clone(), state]);
    }
    print!("{}", out::table(&rows));
    if let Some(port) = info
        .listen
        .as_deref()
        .and_then(|a| a.parse::<std::net::SocketAddr>().ok())
        .map(|a| a.port())
    {
        println!("{}", t!(ListeningOn, port));
    }
    if info.devices.len() == 1 {
        println!("{}", t!(OnlyThisDevice));
    }
    for d in not_kept(&info) {
        println!("{}", arrival(&info, d));
    }
    Ok(OK)
}

/// The devices another one added that this computer hasn't kept yet.
fn not_kept(info: &wasl_ipc::DevicesInfo) -> impl Iterator<Item = &wasl_ipc::DeviceInfo> {
    info.devices.iter().filter(|d| !d.known && !d.this_device)
}

/// Who added `d`, and what to do about it.
fn arrival(info: &wasl_ipc::DevicesInfo, d: &wasl_ipc::DeviceInfo) -> String {
    let name = i18n::clean(&d.name);
    // The device that started the group was added by none.
    let Some(id) = d.added_by.as_deref() else {
        return t!(DeviceWaiting, name);
    };
    let by = info
        .devices
        .iter()
        .find(|by| by.id == id)
        .map_or_else(|| id.to_string(), |by| i18n::clean(&by.name));
    t!(DeviceArrived, by, name)
}

async fn device_name(typed: Option<&str>, json: bool) -> R<u8> {
    let c = connect().await?;
    let named = match typed {
        None => c.device_name().await?,
        Some(typed) => c.set_device_name(typed).await?,
    };
    if json {
        return print_json(&named);
    }
    println!("{}", t!(DeviceNamed, i18n::clean(&named.name)));
    Ok(OK)
}

async fn device_port(port: Option<&str>, json: bool) -> R<u8> {
    let c = connect().await?;
    let p = match port {
        None => c.device_port(words::lang()).await?,
        Some(p) => {
            let port = match p {
                "default" => None,
                n => Some(
                    n.parse()
                        .ok()
                        .filter(|p: &u16| *p >= 1024)
                        .ok_or_else(|| Fail::new(USAGE, t!(BadPort, i18n::clean(n))))?,
                ),
            };
            c.set_device_port(port, words::lang()).await?
        }
    };
    if json {
        return print_json(&p);
    }
    println!("{}", t!(ListeningOn, p.listening));
    if let Some(w) = &p.words {
        println!("{}", w.text);
    }
    if p.restart_needed {
        println!("{}", t!(PortNextStart, p.chosen));
    }
    Ok(OK)
}

/// A device of the group by ID (any case), else by exact name. A device chooses its own name, so
/// two can have the same one: then only the ID says which.
fn find_device<'a>(info: &'a wasl_ipc::DevicesInfo, reference: &str) -> R<&'a wasl_ipc::DeviceInfo> {
    if let Some(d) = info.devices.iter().find(|d| d.id.eq_ignore_ascii_case(reference)) {
        return Ok(d);
    }
    let named: Vec<&wasl_ipc::DeviceInfo> = info.devices.iter().filter(|d| d.name == reference).collect();
    match named[..] {
        [] => Err(Fail::new(NOT_FOUND, t!(NoSuchDevice, reference))),
        [one] => Ok(one),
        _ => {
            let list: Vec<String> = named
                .iter()
                .map(|d| format!("  {}  {}", d.id, i18n::clean(&d.name)))
                .collect();
            Err(Fail::new(
                USAGE,
                t!(AmbiguousDevice, i18n::clean(reference), list.join("\n")),
            ))
        }
    }
}

/// The devices a `--with` names, as (ID, name to print).
async fn named_devices(c: &Client, with: &[String]) -> R<Vec<(String, String)>> {
    if with.is_empty() {
        return Ok(Vec::new());
    }
    let info = c.devices().await?;
    with.iter()
        .map(|w| {
            let d = find_device(&info, w)?;
            if d.this_device {
                return Err(Fail::new(USAGE, t!(PickOtherDevice)));
            }
            Ok((d.id.clone(), i18n::clean(&d.name)))
        })
        .collect()
}

/// Devices by ID and name.
type Named = Vec<(String, String)>;

/// The devices `--all-devices` offers the folder to now: every other one kept here. They are also
/// named on the folder, which puts it first when there are more than one answer holds.
/// Second, the ones not kept yet.
async fn other_devices(c: &Client) -> R<(Named, Named)> {
    let info = c.devices().await?;
    let named = |d: &wasl_ipc::DeviceInfo| (d.id.clone(), i18n::clean(&d.name));
    let others: Named = info
        .devices
        .iter()
        .filter(|d| !d.this_device && d.known)
        .map(named)
        .collect();
    let waiting: Named = not_kept(&info).map(named).collect();
    if others.is_empty() {
        let why = if waiting.is_empty() {
            t!(OnlyThisDevice)
        } else {
            t!(NoDeviceKept, names_of(&waiting))
        };
        return Err(Fail::new(NOT_FOUND, why));
    }
    Ok((others, waiting))
}

fn ids_of(devices: &[(String, String)]) -> Vec<String> {
    devices.iter().map(|(id, _)| id.clone()).collect()
}

fn names_of(devices: &[(String, String)]) -> String {
    let names: Vec<&str> = devices.iter().map(|(_, n)| n.as_str()).collect();
    names.join(", ")
}

async fn device_keep(reference: &str) -> R<u8> {
    let c = connect().await?;
    let info = c.devices().await?;
    let d = find_device(&info, reference)?;
    c.keep_device(&d.id).await?;
    println!("{}", t!(DeviceKept, i18n::clean(&d.name)));
    Ok(OK)
}

async fn device_offers(json: bool, all: bool) -> R<u8> {
    let c = connect().await?;
    let offers: Vec<wasl_ipc::OfferInfo> = c
        .offers()
        .await?
        .into_iter()
        .filter(|o| all || o.status == wasl_ipc::OfferStatus::New)
        .collect();
    if json {
        return print_json(&offers);
    }
    if offers.is_empty() {
        println!("{}", t!(NoOffers));
        return Ok(OK);
    }
    let mut rows = vec![vec![t!(ColName), t!(ColFrom), t!(ColFiles), t!(ColCode)]];
    for o in &offers {
        let mut name = i18n::clean(&o.name);
        match o.status {
            wasl_ipc::OfferStatus::New => {}
            wasl_ipc::OfferStatus::Declined => name = format!("{name} ({})", t!(OfferDeclined)),
            wasl_ipc::OfferStatus::Accepted => name = format!("{name} ({})", t!(OfferAccepted)),
        }
        rows.push(vec![
            name,
            i18n::clean(&o.from_name),
            t!(OfferSize, o.files, out::size(o.bytes)),
            o.share.clone(),
        ]);
    }
    print!("{}", out::table(&rows));
    println!("{}", t!(OffersNext));
    Ok(OK)
}

/// The offer `reference` names (its code, a prefix of 4+ characters of it, or its folder name),
/// from the device `from` names when given.
async fn find_offer(c: &wasl_ipc::Client, reference: &str, from: Option<&str>) -> R<wasl_ipc::OfferInfo> {
    let from = match from {
        Some(f) => Some(find_device(&c.devices().await?, f)?.id.clone()),
        None => None,
    };
    let lower = reference.to_lowercase();
    let found: Vec<wasl_ipc::OfferInfo> = c
        .offers()
        .await?
        .into_iter()
        .filter(|o| from.as_ref().is_none_or(|f| *f == o.from_device))
        .filter(|o| {
            o.share == lower
                || (reference.chars().count() >= 4 && o.share.starts_with(&lower))
                || o.name == reference
        })
        .collect();
    let mut iter = found.into_iter();
    match (iter.next(), iter.next()) {
        (None, _) => Err(Fail::new(NOT_FOUND, t!(NoSuchOffer, reference))),
        (Some(one), None) => Ok(one),
        (Some(first), Some(second)) => {
            let list: Vec<String> = [first, second]
                .into_iter()
                .chain(iter)
                .map(|o| {
                    format!(
                        "  {}  {}  {}",
                        o.share,
                        i18n::clean(&o.name),
                        i18n::clean(&o.from_name)
                    )
                })
                .collect();
            Err(Fail::new(USAGE, t!(AmbiguousOffer, reference, list.join("\n"))))
        }
    }
}

async fn device_accept(reference: &str, folder: &str, from: Option<&str>, name: Option<&str>) -> R<u8> {
    let c = connect().await?;
    let o = find_offer(&c, reference, from).await?;
    let root = std::path::absolute(folder).map_err(|e| Fail::new(USAGE, e.to_string()))?;
    let syncthing = syncthing_rules(&c, &root).await?;
    // A folder that has a pair here already joins the offer, and keeps its own rules.
    let had: Vec<String> = match &syncthing {
        Some(_) => c.pairs().await?.into_iter().map(|p| p.id).collect(),
        None => Vec::new(),
    };
    let pair = c
        .accept_offer(&o.share, &o.from_device, &root.to_string_lossy(), name)
        .await?;
    let joined = had.contains(&pair.id);
    let kept_own = joined
        && syncthing
            .as_ref()
            .is_some_and(|f| !f.rules.is_empty() && pair.ordered_rules.as_ref() != Some(&f.rules));
    let syncthing = syncthing.filter(|_| !joined);
    if let Some(found) = &syncthing {
        // The new pair waits for its preview, so nothing moves before its rules are in.
        let mut changes = serde_json::json!({ "sync_hidden": true });
        if !found.rules.is_empty() {
            changes["ordered_rules"] = serde_json::json!(found.rules);
        }
        if let Err(e) = c.patch_pair_in(&pair.id, changes, words::lang()).await {
            // Taken back, so that accepting again starts over, with the rules.
            let name = i18n::clean(&pair.name);
            match c.delete_pair(&pair.id).await {
                Ok(()) => eprintln!("{}", t!(SyncthingTakenBack, name)),
                Err(_) => eprintln!("{}", t!(SyncthingNotSaved, name)),
            }
            return Err(e.into());
        }
    }
    println!(
        "{}",
        t!(
            OfferAcceptedNext,
            i18n::clean(&pair.name),
            root.display(),
            pair.id
        )
    );
    if let Some(found) = &syncthing {
        say_syncthing(found);
    }
    if kept_own {
        println!("{}", t!(SyncthingKeptOwn, i18n::clean(&pair.name)));
    }
    if o.with_drive && pair.route == wasl_proto::Route::Devices {
        let from = Values::default().device(i18n::clean(&o.from_name));
        println!("{}", words::say("folder.drive_kept_by", &from, None).text);
    }
    Ok(OK)
}

async fn device_decline(reference: &str, from: Option<&str>) -> R<u8> {
    let c = connect().await?;
    let o = find_offer(&c, reference, from).await?;
    c.decline_offer(&o.share, &o.from_device).await?;
    println!(
        "{}",
        t!(OfferDeclinedDone, i18n::clean(&o.name), i18n::clean(&o.from_name))
    );
    Ok(OK)
}

async fn device_remove(reference: &str, yes: bool) -> R<u8> {
    let c = connect().await?;
    let info = c.devices().await?;
    let d = find_device(&info, reference)?;
    println!("{}", t!(RemoveDeviceWhat, i18n::clean(&d.name), d.id));
    if !yes && !confirm(&t!(RemoveAsk))? {
        println!("{}", t!(NothingChanged));
        return Ok(OK);
    }
    c.remove_device(&d.id).await?;
    println!("{}", t!(DeviceRemoved, i18n::clean(&d.name)));
    Ok(OK)
}

/// Adds a device (`code` is `None`: this computer shows the code) or joins one: waits for both
/// devices to prove the code, asks whether the four words match, and waits for the other side.
/// One stage of a pairing as a line of JSON: the daemon's status with the failure worded in this
/// command's language. The keys are stable (`stage`, `code`, `short_code`, `expires_at`, `words`,
/// `peer_name`, `peer_id`, `failure`, `message`).
fn pairing_line(s: &wasl_ipc::PairingStatus) -> R<()> {
    let mut v = serde_json::to_value(s).map_err(|e| Fail::new(GENERAL, e.to_string()))?;
    if let (Some(key), Some(obj)) = (s.failure.as_deref(), v.as_object_mut()) {
        obj.insert(
            "message".into(),
            serde_json::Value::String(words::say(key, &Values::default(), None).text),
        );
    }
    println!(
        "{}",
        serde_json::to_string(&v).map_err(|e| Fail::new(GENERAL, e.to_string()))?
    );
    Ok(())
}

/// A failed pairing, in words.
fn pairing_failure(s: &wasl_ipc::PairingStatus) -> Fail {
    match s.failure.as_deref() {
        Some(key) => Fail::said(GENERAL, words::say(key, &Values::default(), None)),
        None => Fail::new(GENERAL, s.message.clone().unwrap_or_default()),
    }
}

async fn device_pair(code: Option<&str>, addresses: &[String], yes: bool, json: bool) -> R<u8> {
    // A JSON stream has no room for a question: the agent says yes up front.
    if json && !yes {
        return Err(Fail::new(USAGE, t!(NeedsYes)));
    }
    let c = connect().await?;
    let start = async {
        Ok(match code {
            None => Some(c.invite_device().await?),
            Some(code) => {
                c.join_device_at(code, addresses).await?;
                None
            }
        })
    };
    let rest = async |invited: Option<wasl_ipc::PairingStatus>| {
        match invited {
            Some(s) if json => pairing_line(&s)?,
            Some(s) => {
                println!("{}", t!(PairShowCode));
                println!();
                println!("    {}", s.short_code.clone().unwrap_or_default());
                println!();
                println!("{}", t!(PairShowQr));
                println!();
                println!("    {}", s.code.unwrap_or_default());
                println!();
                println!("{}", t!(PairCodeNext));
            }
            None if !json => println!("{}", t!(PairReaching)),
            None => {}
        }
        finish_pairing(&c, yes, json).await
    };
    let interrupted = async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    one_pairing(start, rest, interrupted, cancel_open_pairing).await
}

/// How long an interrupted command waits for the answer to the request that opens a pairing.
const START_WAIT: Duration = Duration::from_secs(5);

/// One pairing, from `start` (the request that opens it) to the end of `rest`.
async fn one_pairing<T>(
    start: impl Future<Output = R<T>>,
    rest: impl AsyncFnOnce(T) -> R<u8>,
    interrupted: impl Future<Output = ()>,
    cancel: impl AsyncFnOnce(),
) -> R<u8> {
    let mut start = std::pin::pin!(start);
    let mut interrupted = std::pin::pin!(interrupted);
    let started = tokio::select! {
        // Ctrl+C is listened for before the request is sent.
        biased;
        () = &mut interrupted => {
            // What the request opens is cancelled once it has answered. A refused one opened
            // nothing, and one already open is another command's.
            if !matches!(tokio::time::timeout(START_WAIT, start).await, Ok(Err(_))) {
                cancel().await;
            }
            return Ok(INTERRUPTED);
        }
        started = &mut start => started?,
    };
    // The pairing is this command's from here on: whichever way it ends, one still open is
    // cancelled, or no other could start until the code expires.
    let end = tokio::select! {
        end = rest(started) => end,
        // As a shell reports a command ended by Ctrl+C.
        () = interrupted => Ok(INTERRUPTED),
    };
    cancel().await;
    end
}

/// Cancels the pairing if it is still open. On a connection of its own: Ctrl+C may have cut a
/// request on the command's.
async fn cancel_open_pairing() {
    use wasl_ipc::PairingStage::{Confirm, Waiting};
    let Ok(c) = async { Ok::<_, Fail>(Client::connect(&paths()?).await?) }.await else {
        return;
    };
    if let Ok(s) = c.pairing_status().await
        && matches!(s.stage, Waiting | Confirm)
    {
        let _ = c.cancel_pairing().await;
    }
}

/// [`confirm`] on a thread of its own, so Ctrl+C is heard at the question. Not one of the
/// runtime's, which it would wait for on the way out.
async fn confirm_aside(question: String) -> R<bool> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = tx.send(confirm(&question));
    });
    rx.await.unwrap_or(Ok(false))
}

/// The rest of [`device_pair`]: the words, the answer, and the other device's.
async fn finish_pairing(c: &Client, yes: bool, json: bool) -> R<u8> {
    use wasl_ipc::PairingStage;
    let wait_for = |want: &'static [PairingStage]| async move {
        loop {
            let s = c.pairing_status().await?;
            if want.contains(&s.stage) || s.stage == PairingStage::Failed {
                return Ok::<_, Fail>(s);
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    };
    let s = wait_for(&[PairingStage::Confirm]).await?;
    if s.stage == PairingStage::Failed {
        if json {
            pairing_line(&s)?;
            return Ok(GENERAL);
        }
        return Err(pairing_failure(&s));
    }
    if json {
        pairing_line(&s)?;
    } else {
        println!("{}", t!(PairWords));
        println!();
        println!("    {}", s.words.join("  "));
        println!();
    }
    let same = yes || confirm_aside(t!(PairWordsAsk).to_string()).await?;
    let s = c.confirm_pairing(same).await?;
    if !same {
        if !json {
            println!("{}", t!(PairNotAdded));
        }
        return Ok(GENERAL);
    }
    if s.stage != PairingStage::Paired && !json {
        println!("{}", t!(PairWaitingOther));
    }
    let s = wait_for(&[PairingStage::Paired]).await?;
    if json {
        pairing_line(&s)?;
        return Ok(if s.stage == PairingStage::Paired {
            OK
        } else {
            GENERAL
        });
    }
    match s.stage {
        PairingStage::Paired => {
            println!(
                "{}",
                t!(PairDone, i18n::clean(s.peer_name.as_deref().unwrap_or("?")))
            );
            Ok(OK)
        }
        _ => Err(pairing_failure(&s)),
    }
}

async fn device_connect(address: &str) -> R<u8> {
    let c = connect().await?;
    let id = c.connect_device(address).await?;
    println!("{}", t!(DeviceConnected, id, address));
    Ok(OK)
}

async fn pair_share(reference: &str, code: Option<&str>, with: &[String]) -> R<u8> {
    let c = connect().await?;
    let p = resolve(&c, reference).await?;
    let devices = named_devices(&c, with).await?;
    if !devices.is_empty() {
        c.share_pair_with(&p.id, code, false, ids_of(&devices)).await?;
        println!("{}", t!(PairOffered, p.name, names_of(&devices)));
        return Ok(OK);
    }
    // With all devices, or, shared already, with whom it was chosen: decided in the service, so a
    // choice made at this moment stays.
    let share = c.share_pair(&p.id, code).await?;
    if code.is_some() {
        println!("{}", t!(PairJoinedShare, p.name));
    } else {
        println!("{}", t!(PairShared, p.name));
        println!("{}", t!(ShareCodeNext, share));
    }
    Ok(OK)
}

async fn pair_unshare(reference: &str) -> R<u8> {
    let c = connect().await?;
    let p = resolve(&c, reference).await?;
    c.unshare_pair(&p.id).await?;
    println!("{}", t!(PairUnshared, p.name));
    Ok(OK)
}

// ------------------------------------------------------------------- vaults

/// Finds a vault by exact id, exact name (any case) or a unique id prefix of 4+ characters;
/// `None` when nothing matches.
pub fn find_vault<'a>(
    vaults: &'a [wasl_ipc::VaultInfo],
    reference: &str,
) -> R<Option<&'a wasl_ipc::VaultInfo>> {
    if let Some(v) = vaults.iter().find(|v| v.id == reference) {
        return Ok(Some(v));
    }
    let lower = reference.to_lowercase();
    let by_name: Vec<&wasl_ipc::VaultInfo> =
        vaults.iter().filter(|v| v.name.to_lowercase() == lower).collect();
    let candidates = match by_name.len() {
        1 => return Ok(Some(by_name[0])),
        0 if reference.chars().count() >= 4 => {
            vaults.iter().filter(|v| v.id.starts_with(reference)).collect()
        }
        0 => Vec::new(),
        _ => by_name,
    };
    match candidates.len() {
        0 => Ok(None),
        1 => Ok(Some(candidates[0])),
        _ => {
            let list: Vec<String> = candidates
                .iter()
                .map(|v| format!("  {}  {}", v.id, i18n::clean(&v.name)))
                .collect();
            Err(Fail::new(USAGE, t!(AmbiguousVault, reference, list.join("\n"))))
        }
    }
}

/// A daemon refusal, with a wrong passphrase said in the person's language.
fn vault_fail(e: ClientError) -> Fail {
    match &e {
        ClientError::Remote(r)
            if r.kind == ErrorKind::Invalid && r.message.starts_with("Wrong passphrase") =>
        {
            Fail::new(AUTH, t!(VaultWrongPass))
        }
        _ => Fail::from(e),
    }
}

fn wasl_passphrase(p: zeroize::Zeroizing<String>) -> R<wasl_ipc::Passphrase> {
    if p.is_empty() {
        return Err(Fail::new(USAGE, t!(VaultPassEmpty)));
    }
    Ok(wasl_ipc::Passphrase::new(p.as_str()))
}

async fn vault_list(json: bool) -> R<u8> {
    let c = connect().await?;
    let vaults = c.vaults().await?;
    if json {
        return print_json(&vaults);
    }
    if vaults.is_empty() {
        println!("{}", t!(NoVaults));
        return Ok(OK);
    }
    let mut rows = vec![vec![
        t!(ColId),
        t!(ColName),
        t!(ColFormat),
        t!(ColState),
        t!(ColDrive),
    ]];
    for v in &vaults {
        rows.push(vec![
            out::short_id(&v.id),
            i18n::clean(&v.name),
            if v.format.is_empty() {
                format!("v{}", v.version)
            } else {
                format!("v{}", v.format)
            },
            if v.unlocked {
                out::styled(&t!(VaultUnlockedHere), Tone::Good)
            } else {
                out::styled(&t!(VaultLockedHere), Tone::Quiet)
            },
            i18n::clean(&v.remote_path),
        ]);
    }
    print!("{}", out::table(&rows));
    Ok(OK)
}

async fn vault_create(
    drive_folder: &str,
    name: Option<String>,
    account: Option<&str>,
    passphrase_stdin: bool,
) -> R<u8> {
    let c = connect().await?;
    let accounts = c.accounts().await?;
    let account = pick_account(&accounts, account)?;
    let drive_path = normalise_drive_path(drive_folder);
    let Some((parent, folder_name)) = drive_path
        .rsplit_once('/')
        .filter(|(p, n)| !n.trim().is_empty() && !p.eq_ignore_ascii_case("shared drives"))
    else {
        return Err(Fail::new(USAGE, t!(VaultNeedsFolder)));
    };
    // The parent must exist; only the vault's own folder is made.
    let parent = c.resolve_drive_path(&account.id, parent, false).await?;
    let name = name.unwrap_or_else(|| folder_name.to_owned());
    if !passphrase_stdin {
        println!("{}", t!(VaultLoseWarning));
    }
    let passphrase = wasl_passphrase(crate::vault::read_new_passphrase(passphrase_stdin)?)?;
    if passphrase.expose().chars().count() < 8 {
        return Err(Fail::new(USAGE, t!(VaultPassShort)));
    }
    let folder = c.resolve_drive_path(&account.id, &drive_path, true).await?;
    println!("{}", t!(VaultMakingKeys));
    let made = c
        .create_vault(wasl_ipc::NewVault {
            account_id: account.id.clone(),
            drive_id: folder.drive_id.or(parent.drive_id),
            parent_id: parent.id,
            folder_id: Some(folder.id),
            remote_path: drive_path.clone(),
            name,
            passphrase,
        })
        .await?;
    println!(
        "{}",
        t!(VaultCreated, i18n::clean(&made.name), i18n::clean(&drive_path))
    );
    Ok(OK)
}

async fn vault_unlock(reference: &str, account: Option<&str>, passphrase_stdin: bool) -> R<u8> {
    let c = connect().await?;
    let vaults = c.vaults().await?;
    let known = find_vault(&vaults, reference)?.cloned();
    let folder = match &known {
        Some(_) => None,
        None => {
            let accounts = c.accounts().await?;
            let account = pick_account(&accounts, account)?;
            let drive_path = normalise_drive_path(reference);
            let found = c
                .resolve_drive_path(&account.id, &drive_path, false)
                .await
                .map_err(|e| match e.kind() {
                    Some(ErrorKind::NotFound) => Fail::new(NOT_FOUND, t!(NoSuchVault, reference)),
                    _ => Fail::from(e),
                })?;
            Some(wasl_ipc::VaultFolder {
                account_id: account.id.clone(),
                folder_id: found.id,
                drive_id: found.drive_id,
                remote_path: drive_path,
            })
        }
    };
    let passphrase = wasl_passphrase(crate::vault::read_passphrase(passphrase_stdin)?)?;
    println!("{}", t!(VaultChecking));
    let opened = match (known, folder) {
        (Some(v), _) => c.unlock_vault(&v.id, passphrase).await,
        (None, Some(f)) => c.unlock_vault_folder(f, passphrase).await,
        (None, None) => return Err(Fail::new(NOT_FOUND, t!(NoSuchVault, reference))),
    }
    .map_err(vault_fail)?;
    println!("{}", t!(VaultUnlocked, i18n::clean(&opened.name)));
    Ok(OK)
}

async fn vault_upgrade(
    reference: &str,
    drive_folder: &str,
    account: Option<&str>,
    passphrase_stdin: bool,
) -> R<u8> {
    let c = connect().await?;
    let vaults = c.vaults().await?;
    let v =
        find_vault(&vaults, reference)?.ok_or_else(|| Fail::new(NOT_FOUND, t!(NoSuchVault, reference)))?;
    let accounts = c.accounts().await?;
    let account = pick_account(&accounts, account)?;
    let drive_path = normalise_drive_path(drive_folder);
    let Some((parent, _)) = drive_path
        .rsplit_once('/')
        .filter(|(p, n)| !n.trim().is_empty() && !p.eq_ignore_ascii_case("shared drives"))
    else {
        return Err(Fail::new(USAGE, t!(VaultNeedsFolder)));
    };
    c.resolve_drive_path(&account.id, parent, false).await?;
    // The new vault keeps the old vault's passphrase (wasld checks it against the old vault), so
    // this asks once for the passphrase people already type, not for a new one.
    let passphrase = wasl_passphrase(crate::vault::read_passphrase(passphrase_stdin)?)?;
    let folder = c.resolve_drive_path(&account.id, &drive_path, true).await?;
    println!("{}", t!(VaultUpgrading, i18n::clean(&v.name)));
    let r = c
        .upgrade_vault(
            &v.id,
            wasl_ipc::VaultFolder {
                account_id: account.id.clone(),
                folder_id: folder.id,
                drive_id: folder.drive_id,
                remote_path: drive_path.clone(),
            },
            passphrase,
        )
        .await?;
    println!(
        "{}",
        t!(
            VaultUpgraded,
            i18n::clean(&v.name),
            i18n::clean(&drive_path),
            r.files,
            out::size(r.bytes),
            r.already_there
        )
    );
    for key in r.left_out.iter().chain(&r.failed) {
        println!("  {}", t!(VaultNotCopied, i18n::clean(key)));
    }
    println!("{}", t!(VaultUpgradeNext));
    Ok(if r.left_out.is_empty() && r.failed.is_empty() {
        OK
    } else {
        GENERAL
    })
}

async fn vault_lock(reference: &str) -> R<u8> {
    let c = connect().await?;
    let vaults = c.vaults().await?;
    let v =
        find_vault(&vaults, reference)?.ok_or_else(|| Fail::new(NOT_FOUND, t!(NoSuchVault, reference)))?;
    c.lock_vault(&v.id).await?;
    println!("{}", t!(VaultLocked, i18n::clean(&v.name)));
    Ok(OK)
}

// ------------------------------------------------------------------- views

/// Finds a view by exact id, exact name (any case) or a unique id prefix of 4+ characters.
pub fn find_view<'a>(views: &'a [wasl_ipc::View], reference: &str) -> R<&'a wasl_ipc::View> {
    if let Some(v) = views.iter().find(|v| v.id == reference) {
        return Ok(v);
    }
    let lower = reference.to_lowercase();
    let by_name: Vec<&wasl_ipc::View> = views.iter().filter(|v| v.name.to_lowercase() == lower).collect();
    let candidates = match by_name.len() {
        1 => return Ok(by_name[0]),
        0 if reference.chars().count() >= 4 => views.iter().filter(|v| v.id.starts_with(reference)).collect(),
        0 => Vec::new(),
        _ => by_name,
    };
    match candidates.len() {
        0 => Err(Fail::new(NOT_FOUND, t!(NoSuchView, reference))),
        1 => Ok(candidates[0]),
        _ => {
            let list: Vec<String> = candidates
                .iter()
                .map(|v| format!("  {}  {}", v.id, i18n::clean(&v.name)))
                .collect();
            Err(Fail::new(USAGE, t!(AmbiguousView, reference, list.join("\n"))))
        }
    }
}

/// Why a view last failed, in the caller's language; the daemon's own sentence where the
/// catalogue has only a general one, since that says less.
fn view_error(s: &wasl_ipc::ViewState, english: &str) -> String {
    match &s.last_error_words {
        Some(w) if !w.key.starts_with("request.") => words::say(&w.key, &w.values, None).text,
        _ => english.to_owned(),
    }
}

fn view_state(s: &wasl_ipc::ViewState) -> String {
    let v = &s.view;
    if !v.enabled {
        out::styled(&t!(StateOff), Tone::Quiet)
    } else if let Some(e) = &v.last_error {
        out::styled(&t!(ViewNotShowing, i18n::clean(&view_error(s, e))), Tone::Bad)
    } else if s.mounted {
        let when = v.last_refresh_at.map_or_else(|| t!(Never), out::when);
        out::styled(&t!(ViewShowing, s.files, when), Tone::Good)
    } else {
        out::styled(&t!(ViewStarting), Tone::Busy)
    }
}

async fn view_list(json: bool) -> R<u8> {
    let c = connect().await?;
    let info = c.views().await?;
    if json {
        return print_json(&info);
    }
    if !info.supported {
        println!("{}", t!(ViewsUnsupported));
        return Ok(OK);
    }
    if info.views.is_empty() {
        println!("{}", t!(NoViews));
        return Ok(OK);
    }
    let mut rows = vec![vec![
        t!(ColId),
        t!(ColName),
        t!(ColDrive),
        t!(ColLocal),
        t!(ColState),
        t!(ColOnComputer),
    ]];
    for s in &info.views {
        let v = &s.view;
        rows.push(vec![
            out::short_id(&v.id),
            i18n::clean(&v.name),
            i18n::clean(&v.remote_path),
            i18n::clean(&v.local_path),
            view_state(s),
            t!(
                CacheUse,
                out::binary_size(s.cache_used),
                out::binary_size(v.cache_limit),
                out::binary_size(s.pinned_bytes)
            ),
        ]);
    }
    print!("{}", out::table(&rows));
    for s in info.views.iter().filter(|s| !s.local_changes.is_empty()) {
        println!();
        println!(
            "{}",
            t!(ViewLocalChanges, i18n::clean(&s.view.name), s.local_changes.len())
        );
        for ch in s.local_changes.iter().take(20) {
            let why = match ch.kind {
                Some(LocalChangeKind::OnlyHere) => t!(ChangeOnlyHere),
                Some(LocalChangeKind::ChangedHere) => t!(ChangeChangedHere),
                Some(LocalChangeKind::Differs) => t!(ChangeDiffers),
                Some(LocalChangeKind::Unsupported) => t!(ChangeUnsupported),
                Some(LocalChangeKind::Failed) => t!(ChangeFailed, i18n::clean(&ch.reason)),
                Some(LocalChangeKind::Restored) => t!(ChangeRestored, i18n::clean(&ch.reason)),
                None => i18n::clean(&ch.reason),
            };
            println!("  {}  ({why})", i18n::clean(&ch.path));
        }
    }
    Ok(OK)
}

async fn view_add(
    drive_folder: &str,
    local: &str,
    name: Option<String>,
    account: Option<&str>,
    cache_limit: Option<u64>,
) -> R<u8> {
    let c = connect().await?;
    let folder = std::path::absolute(local).map_err(|e| Fail::new(USAGE, e.to_string()))?;
    let accounts = c.accounts().await?;
    let account = pick_account(&accounts, account)?;
    let drive_path = normalise_drive_path(drive_folder);
    let drive = c.resolve_drive_path(&account.id, &drive_path, false).await?;
    let name = name.unwrap_or_else(|| {
        drive_path
            .rsplit('/')
            .next()
            .filter(|n| !n.is_empty())
            .unwrap_or("Drive")
            .to_owned()
    });
    let view = c
        .add_view(wasl_ipc::NewView {
            name,
            account_id: account.id.clone(),
            drive_folder_id: drive.id,
            drive_id: drive.drive_id,
            remote_path: drive_path.clone(),
            local_path: folder.display().to_string(),
            cache_limit,
        })
        .await?;
    println!(
        "{}",
        t!(
            ViewAdded,
            i18n::clean(&view.name),
            i18n::clean(&drive_path),
            i18n::clean(&view.local_path)
        )
    );
    match &view.last_error {
        Some(e) => {
            println!("{}", t!(ViewAddedNotYet, i18n::clean(e)));
            Ok(GENERAL)
        }
        None => Ok(OK),
    }
}

async fn view_remove(reference: &str, keep_files: bool, yes: bool) -> R<u8> {
    let c = connect().await?;
    let views: Vec<wasl_ipc::View> = c.views().await?.views.into_iter().map(|s| s.view).collect();
    let v = find_view(&views, reference)?;
    println!(
        "{}",
        t!(ViewRemoveWhat, i18n::clean(&v.name), i18n::clean(&v.local_path))
    );
    println!(
        "{}",
        if keep_files {
            t!(ViewRemoveKeep)
        } else {
            t!(ViewRemoveFiles)
        }
    );
    if !yes && !confirm(&t!(RemoveAsk))? {
        println!("{}", t!(NothingChanged));
        return Ok(OK);
    }
    c.remove_view(&v.id, keep_files).await?;
    println!("{}", t!(ViewRemoved, i18n::clean(&v.name)));
    Ok(OK)
}

async fn view_pin(path: &str, pinned: bool) -> R<u8> {
    let c = connect().await?;
    let full = std::path::absolute(path).map_err(|e| Fail::new(USAGE, e.to_string()))?;
    let shown = i18n::clean(&full.display().to_string());
    let full = full.display().to_string();
    if pinned {
        c.pin_path(&full).await?;
        println!("{}", t!(ViewPinned, shown));
    } else {
        c.unpin_path(&full).await?;
        println!("{}", t!(ViewUnpinned, shown));
    }
    Ok(OK)
}

async fn view_refresh(reference: &str) -> R<u8> {
    let c = connect().await?;
    let views: Vec<wasl_ipc::View> = c.views().await?.views.into_iter().map(|s| s.view).collect();
    let v = find_view(&views, reference)?;
    c.refresh_view(&v.id).await?;
    println!("{}", t!(ViewRefreshed, i18n::clean(&v.name)));
    Ok(OK)
}

async fn history(pair: Option<String>, limit: u32, json: bool) -> R<u8> {
    let c = connect().await?;
    let pairs = c.pairs().await?;
    let only = match &pair {
        Some(r) => Some(find_pair(&pairs, r)?.id.clone()),
        None => None,
    };
    let runs = c.runs(only.as_deref(), limit).await?;
    let names: HashMap<&str, &str> = pairs.iter().map(|p| (p.id.as_str(), p.name.as_str())).collect();
    let engine_words = engine_run_words(&c).await;
    let worded: Vec<(wasl_proto::RunRecord, Option<wasl_proto::Rendered>)> = runs
        .into_iter()
        .map(|r| {
            let name = names.get(r.pair_id.as_str()).copied().unwrap_or(&r.pair_id);
            let w = run_words(&r, name, engine_words.get(&r.id));
            (r, w)
        })
        .collect();
    if json {
        return print_json_safe(
            &worded
                .into_iter()
                .map(|(r, words)| HistoryRun {
                    words,
                    run: wasl_proto::RunRecord {
                        message: r.message.as_deref().map(words::plain),
                        // Said once, by `HistoryRun::words`.
                        words: None,
                        ..r
                    },
                })
                .collect::<Vec<_>>(),
        );
    }
    if worded.is_empty() {
        println!("{}", t!(NoHistory));
        return Ok(OK);
    }
    let mut rows = vec![vec![
        t!(ColId),
        t!(ColStarted),
        t!(ColPair),
        t!(ColResult),
        t!(ColChanges),
        t!(ColMessage),
    ]];
    let mut details = Vec::new();
    for (r, w) in &worded {
        let (status, tone) = run_status_label(r.status);
        rows.push(vec![
            i18n::clean(&r.id),
            out::when(r.started_at),
            names
                .get(r.pair_id.as_str())
                .copied()
                .unwrap_or(&r.pair_id)
                .to_owned(),
            out::styled(&status, tone),
            run_changes(&r.stats),
            w.as_ref().map(|w| w.text.clone()).unwrap_or_default(),
        ]);
        if let Some(d) = w.as_ref().and_then(|w| w.details.clone()) {
            details.push((out::when(r.started_at), d));
        }
    }
    print!("{}", out::table(&rows));
    println!("{}", t!(HistoryRunHint));
    if words::details_wanted() {
        for (when, d) in details {
            eprintln!("{when}: {}", t!(DetailsLine, d));
        }
    }
    Ok(OK)
}

/// The runs the engine has worded itself: its folder statuses keep the latest ones, with their typed
/// cause. The rest are worded from what the history holds.
async fn engine_run_words(c: &Client) -> HashMap<String, wasl_proto::Rendered> {
    match c.status_in(words::lang()).await {
        Ok(st) => st
            .pairs
            .into_iter()
            .filter_map(|p| p.status)
            .flat_map(|s| s.last_runs)
            .filter_map(|r| r.words.map(|w| (r.run_id, w)))
            .collect(),
        Err(_) => HashMap::new(),
    }
}

/// A run by its exact ID, or by the start of it (4+ characters) when only one matches.
fn find_run<'a>(runs: &'a [wasl_proto::RunRecord], reference: &str) -> R<&'a wasl_proto::RunRecord> {
    if let Some(r) = runs.iter().find(|r| r.id == reference) {
        return Ok(r);
    }
    let found: Vec<&wasl_proto::RunRecord> = if reference.chars().count() >= 4 {
        runs.iter().filter(|r| r.id.starts_with(reference)).collect()
    } else {
        Vec::new()
    };
    match found.len() {
        0 => Err(Fail::new(NOT_FOUND, t!(NoSuchRun, i18n::clean(reference)))),
        1 => Ok(found[0]),
        _ => {
            let list: Vec<String> = found
                .iter()
                .map(|r| format!("  {}", i18n::clean(&r.id)))
                .collect();
            Err(Fail::new(
                USAGE,
                t!(AmbiguousRun, i18n::clean(reference), list.join("\n")),
            ))
        }
    }
}

/// `wasl history --run`: how one run ended, and each file it left out with what to do about it.
async fn history_run(reference: &str, json: bool) -> R<u8> {
    let c = connect().await?;
    let pairs = c.pairs().await?;
    let runs = c.runs(None, 1000).await?;
    let run = find_run(&runs, reference)?.clone();
    let folder = pairs
        .iter()
        .find(|p| p.id == run.pair_id)
        .map_or(run.pair_id.as_str(), |p| p.name.as_str());
    let items = c.run_items(&run.id, words::lang()).await?;
    let engine_words = engine_run_words(&c).await;
    let said = run_words(&run, folder, engine_words.get(&run.id));
    if json {
        return print_json_safe(&RunDetail {
            run: HistoryRun {
                words: said,
                run: wasl_proto::RunRecord {
                    message: run.message.as_deref().map(words::plain),
                    words: None,
                    ..run
                },
            },
            items,
        });
    }
    let (status, tone) = run_status_label(run.status);
    println!(
        "{}",
        t!(
            RunHeader,
            i18n::clean(folder),
            out::when(run.started_at),
            out::styled(&status, tone)
        )
    );
    if let Some(w) = &said {
        println!("  {}", i18n::clean(&w.text));
    }
    if items.is_empty() {
        println!("{}", t!(NoRunItems));
    }
    for item in &items {
        println!("  - {}", i18n::clean(&item.words.text));
        if let Some(fix) = &item.fix_words {
            println!("    {}", t!(ItemWhatToDo, i18n::clean(fix)));
        }
    }
    if words::details_wanted() {
        let all = said
            .iter()
            .filter_map(|w| w.details.clone())
            .chain(items.iter().filter_map(|i| i.words.details.clone()));
        for d in all {
            eprintln!("{}", t!(DetailsLine, words::plain(&d)));
        }
    }
    Ok(OK)
}

/// A run and its files left out, as `wasl history --run --json` prints them: the run as the history
/// lists it, and beside it each item with its key, values, fix and the words for it.
#[derive(serde::Serialize)]
struct RunDetail {
    run: HistoryRun,
    items: Vec<wasl_proto::RunItem>,
}

/// A run as `--json` prints it: the history's fields (the raw message redacted), and beside them
/// the catalogue's key, words, values and fix for how it ended.
#[derive(serde::Serialize)]
struct HistoryRun {
    #[serde(flatten)]
    run: wasl_proto::RunRecord,
    #[serde(skip_serializing_if = "Option::is_none")]
    words: Option<wasl_proto::Rendered>,
}

/// How a run ended, in the catalogue's words: a failed or partial one says why (the engine's own
/// words when its folder status kept them, else the cause the history holds), a stopped one says it
/// waits for the person. A skipped one whose message is one the catalogue knows says why it did not
/// start. The rest need no sentence; their result column says it.
fn run_words(
    r: &wasl_proto::RunRecord,
    folder: &str,
    engine: Option<&wasl_proto::Rendered>,
) -> Option<wasl_proto::Rendered> {
    let raw = r.message.as_deref().unwrap_or_default();
    match r.status {
        RunStatus::Failed => Some(match engine {
            Some(w) => w.clone(),
            // The kind the run kept (issue #57); a run stored before runs kept it reads as the
            // generic sentence, or the specific one an I/O number in its cause names.
            None => {
                let kind = r.error_kind.unwrap_or(wasl_proto::ErrorKind::Other);
                let key = wasl_proto::words::classify(kind, raw);
                let values = Values::default().folder(folder);
                let values = wasl_proto::plan_words::failure_values(&values, Some(raw));
                words::say_quiet(key, &values, Some(raw))
            }
        }),
        RunStatus::Partial => Some(words::run_cause(true, None, raw, folder)),
        RunStatus::Blocked => Some(words::say_quiet(
            "folder.needs_approval",
            &Values::default().folder(folder),
            None,
        )),
        RunStatus::Skipped => wasl_proto::words::not_started_key(raw)
            .map(|key| words::say_quiet(key, &Values::default().folder(folder), Some(raw))),
        _ => None,
    }
}

#[derive(serde::Serialize)]
struct PairProblem {
    pair_id: String,
    name: String,
    problem: &'static str,
    /// The daemon's raw cause, redacted.
    message: Option<String>,
    /// The catalogue's key, words, values and fix for it (Details only with `--details`).
    #[serde(skip_serializing_if = "Option::is_none")]
    words: Option<wasl_proto::Rendered>,
}

#[derive(serde::Serialize)]
struct Problems {
    accounts: Vec<serde_json::Value>,
    pairs: Vec<PairProblem>,
    conflicts: Vec<wasl_proto::ConflictRecord>,
    /// Agent changesets waiting for a decision (docs/AGENT_CHANGES.md).
    agent_changes: Vec<wasl_proto::Changeset>,
    /// Devices another one added, waiting to be kept here.
    new_devices: Vec<wasl_ipc::DeviceInfo>,
}

/// The engine is still retrying this folder's passing failure: it isn't a problem for the person
/// until the retry policy gives up (`wasl_proto::retry`). An older daemon sends no folder status, and
/// then every failed run is listed as before.
fn retrying(ps: &wasl_ipc::PairState) -> bool {
    ps.status.as_ref().is_some_and(|s| s.retry.is_some())
}

/// What a folder whose last run didn't fail asks of the person all the same: to be started, a new name
/// for one of two that clash, or to add this device again.
fn asks_for(status: &wasl_proto::FolderStatus) -> Option<&wasl_proto::Rendered> {
    const ITEMS: [&str; 5] = [
        "folder.first_preview",
        "folder.drive_first_preview",
        "folder.device_removed",
        "folder.device_removed_add",
        "folder.names_clash",
    ];
    // A folder that syncs with Drive too goes on, and says it beside its state.
    let said = status.needs_you.iter().chain(&status.route_note);
    said.into_iter().find(|w| ITEMS.contains(&w.key.as_str()))
}

async fn problems(json: bool) -> R<u8> {
    let c = connect().await?;
    let st = c.status().await?;
    let conflicts = c.open_conflicts(None).await?;
    let accounts: Vec<Account> = st
        .accounts
        .iter()
        .filter(|a| a.auth_error.is_some())
        .cloned()
        .collect();
    let mut pairs = Vec::new();
    for ps in &st.pairs {
        let p = &ps.pair;
        // Between devices only, a question ends without a run when nobody is there to run with.
        let drive_blocked = p.route != wasl_proto::Route::Devices
            && !p.status.only_drive_waits()
            && p.status.last_status == Some(RunStatus::Blocked);
        let asks = ps.status.as_ref().and_then(asks_for);
        let problem = if ps.blocked || p.status.pending_approval || drive_blocked {
            "blocked"
        } else if p.status.last_status == Some(RunStatus::Failed) && !retrying(ps) {
            "failed"
        } else if let Some(item) = asks {
            pairs.push(PairProblem {
                pair_id: p.id.clone(),
                name: p.name.clone(),
                problem: "needs_you",
                message: p.status.last_error.as_deref().map(words::plain),
                words: Some(item.in_lang(words::lang())),
            });
            continue;
        } else {
            continue;
        };
        let words = (problem == "failed").then(|| {
            let raw = p.status.last_error.clone().unwrap_or_default();
            // A sign-in that can't be read says so, as the account's own line does.
            let cause = p
                .account_id
                .as_ref()
                .and_then(|id| st.accounts.iter().find(|a| &a.id == id))
                .and_then(|a| a.sign_in)
                .filter(|_| p.status.last_error_kind == Some(wasl_proto::ErrorKind::Auth));
            match cause {
                Some(c) => words::say(c.folder_key(), &Values::default().folder(&p.name), Some(&raw)),
                None => words::run_cause(false, p.status.last_error_kind, &raw, &p.name),
            }
        });
        pairs.push(PairProblem {
            pair_id: p.id.clone(),
            name: p.name.clone(),
            problem,
            // A clash has an entry of its own.
            message: (p.status.last_error.as_deref())
                .filter(|m| problem != "blocked" || wasl_proto::words::names_clash(m).is_none())
                .map(words::plain),
            words,
        });
        if let Some(item) = asks.filter(|_| problem == "blocked") {
            // Waits for the person beside the question.
            pairs.push(PairProblem {
                pair_id: p.id.clone(),
                name: p.name.clone(),
                problem: "needs_you",
                message: p.status.last_error.as_deref().map(words::plain),
                words: Some(item.in_lang(words::lang())),
            });
        }
    }
    let agent_changes: Vec<wasl_proto::Changeset> = c
        .agent_changesets(None, false)
        .await?
        .into_iter()
        .filter(|cs| cs.status == wasl_proto::ChangesetStatus::Held)
        .collect();
    let devices = c.devices().await?;
    let account_words: Vec<(String, Option<wasl_proto::Rendered>)> = accounts
        .iter()
        .map(|a| (a.email.clone(), words::account_problem(a)))
        .collect();
    let found = Problems {
        accounts: accounts.iter().map(words::account_json).collect(),
        pairs,
        conflicts,
        agent_changes,
        new_devices: not_kept(&devices).cloned().collect(),
    };
    let code = if found.accounts.is_empty()
        && found.pairs.is_empty()
        && found.conflicts.is_empty()
        && found.agent_changes.is_empty()
        && found.new_devices.is_empty()
    {
        OK
    } else {
        NEEDS_YOU
    };
    if json {
        print_json_safe(&found)?;
        return Ok(code);
    }
    if code == OK {
        println!("{}", paint(&t!(NoProblems), Tone::Good));
        return Ok(code);
    }
    for (email, w) in &account_words {
        println!("{}", t!(AccountNeedsSignIn, email));
        if let Some(w) = w {
            println!("  {}", w.text);
        }
    }
    for p in &found.pairs {
        if p.problem == "blocked" {
            println!("{}", t!(ProblemBlocked, p.name));
        } else if p.problem == "needs_you" {
            let msg = p.words.as_ref().map(|w| w.text.clone()).unwrap_or_default();
            println!("{}", out::clean(&msg));
        } else {
            let msg = p.words.as_ref().map(|w| w.text.clone()).unwrap_or_default();
            println!("{}", t!(ProblemFailed, p.name, msg).trim_end_matches([' ', ':']));
        }
    }
    if words::details_wanted() {
        let shown = account_words
            .iter()
            .filter_map(|(_, w)| w.as_ref())
            .chain(found.pairs.iter().filter_map(|p| p.words.as_ref()));
        for d in shown.filter_map(|w| w.details.clone()) {
            eprintln!("{}", t!(DetailsLine, d));
        }
    }
    if !found.agent_changes.is_empty() {
        println!("{}", t!(ProblemAgentChanges, found.agent_changes.len()));
    }
    for d in &found.new_devices {
        println!("{}", arrival(&devices, d));
    }
    if !found.conflicts.is_empty() {
        let names: HashMap<&str, &str> = st
            .pairs
            .iter()
            .map(|p| (p.pair.id.as_str(), p.pair.name.as_str()))
            .collect();
        println!();
        println!("{}", t!(ConflictsHeader, found.conflicts.len()));
        let mut rows = vec![vec![t!(ColPair), t!(ColPath), t!(ColDetected)]];
        for k in &found.conflicts {
            rows.push(vec![
                names
                    .get(k.pair_id.as_str())
                    .copied()
                    .unwrap_or(&k.pair_id)
                    .to_owned(),
                k.key.clone(),
                out::when(k.detected_at),
            ]);
        }
        print!("{}", out::table(&rows));
    }
    Ok(code)
}

// ------------------------------------------------------------------- bin

async fn bin_list(pair: Option<String>, limit: Option<u32>, json: bool) -> R<u8> {
    let c = connect().await?;
    let pairs = c.pairs().await?;
    let only = match &pair {
        Some(r) => Some(match find_pair(&pairs, r) {
            Ok(p) => p.id.clone(),
            // A removed folder is known only by what its files in the bin say of it.
            Err(e) if e.code == NOT_FOUND => removed_in_bin(&c.bin_entries(None).await?, r)?.ok_or(e)?,
            Err(e) => return Err(e),
        }),
        None => None,
    };
    let mut entries = c.bin_entries(only.as_deref()).await?;
    // Newest first, as the daemon sends them.
    let all = entries.len();
    entries.truncate(limit.map_or(all, |n| n as usize));
    if json {
        return print_json(&entries);
    }
    if entries.is_empty() {
        println!("{}", t!(BinEmptyAlready));
        return Ok(OK);
    }
    let names: HashMap<&str, &str> = pairs.iter().map(|p| (p.id.as_str(), p.name.as_str())).collect();
    let mut rows = vec![vec![
        t!(ColId),
        t!(ColPair),
        t!(ColWhere),
        t!(ColPath),
        t!(ColDeleted),
        t!(ColSize),
    ]];
    for b in &entries {
        let e = &b.entry;
        rows.push(vec![
            e.id.clone(),
            e.pair_name
                .clone()
                .or_else(|| names.get(e.pair_id.as_str()).map(|s| (*s).to_owned()))
                .unwrap_or_else(|| e.pair_id.clone()),
            match e.side {
                BinSide::Local => t!(ThisDevice),
                BinSide::Drive => "Drive".to_owned(),
            },
            e.key.clone(),
            out::when(e.deleted_at),
            out::size(e.size),
        ]);
    }
    print!("{}", out::table(&rows));
    if entries.len() < all {
        eprintln!("{}", t!(BinMore, entries.len(), all));
    }
    Ok(OK)
}

async fn bin_restore(ids: Vec<String>) -> R<u8> {
    let c = connect().await?;
    let r = c.restore_bin(ids).await?;
    for b in &r.restored {
        println!("{}", t!(Restored, b.entry.key));
    }
    for f in &r.failed {
        eprintln!("{}", paint(&t!(RestoreFailed, f.entry_id, f.message), Tone::Bad));
    }
    Ok(if r.failed.is_empty() { OK } else { GENERAL })
}

async fn bin_empty(yes: bool) -> R<u8> {
    let c = connect().await?;
    if !yes && !confirm(&t!(EmptyAsk))? {
        println!("{}", t!(NothingChanged));
        return Ok(OK);
    }
    let n = c.empty_bin().await?;
    println!("{}", t!(BinEmptied, n));
    Ok(OK)
}

// ------------------------------------------------------------------- daemon, service

/// A service that holds its pipe and doesn't answer: hung, not gone.
fn unanswered(e: &ClientError) -> bool {
    matches!(e, ClientError::Io(e) if e.kind() == std::io::ErrorKind::TimedOut)
}

async fn daemon_start() -> R<u8> {
    let paths = paths()?;
    match Client::connect(&paths).await {
        Ok(c) => {
            println!("{}", t!(DaemonAlreadyRunning, c.daemon_version));
            return Ok(OK);
        }
        // Something holds the pipe and says nothing: a second service could not take it.
        Err(e) if unanswered(&e) => return Err(e.into()),
        Err(_) => {}
    }
    let exe = service::find_daemon().ok_or_else(|| Fail::new(GENERAL, t!(DaemonNotFound)))?;
    let mut cmd = std::process::Command::new(&exe);
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| Fail::new(GENERAL, t!(DaemonSpawnFailed, exe.display(), e)))?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Ok(c) = Client::connect(&paths).await {
            println!("{}", t!(DaemonStarted, c.daemon_version));
            return Ok(OK);
        }
        if let Ok(Some(code)) = child.try_wait() {
            return Err(Fail::new(GENERAL, t!(DaemonExited, code)));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Err(Fail::new(GENERAL, t!(DaemonStartTimeout)))
}

async fn daemon_stop() -> R<u8> {
    let paths = paths()?;
    let c = Client::connect(&paths).await?;
    match c.shutdown().await {
        // The daemon may go before its answer arrives.
        Ok(()) | Err(ClientError::Io(_)) => {}
        Err(e) => return Err(e.into()),
    }
    drop(c);
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if Client::connect(&paths).await.is_err_and(|e| !unanswered(&e)) {
            println!("{}", t!(DaemonStopped));
            return Ok(OK);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Err(Fail::new(GENERAL, t!(DaemonStopTimeout)))
}

async fn daemon_status() -> R<u8> {
    let c = connect().await?;
    println!("{}", t!(DaemonRunning, c.daemon_version));
    Ok(OK)
}

fn service_install() -> R<u8> {
    let exe = service::find_daemon().ok_or_else(|| Fail::new(GENERAL, t!(DaemonNotFound)))?;
    service::install(&exe).map_err(|e| Fail::new(GENERAL, t!(ServiceFailed, e)))?;
    println!("{}", t!(ServiceInstalled, exe.display()));
    Ok(OK)
}

fn service_uninstall() -> R<u8> {
    service::uninstall().map_err(|e| Fail::new(GENERAL, t!(ServiceFailed, e)))?;
    println!("{}", t!(ServiceUninstalled));
    Ok(OK)
}

fn service_status() -> R<u8> {
    match service::status().map_err(|e| Fail::new(GENERAL, t!(ServiceFailed, e)))? {
        service::ServiceState::Installed { location } => {
            println!("{}", t!(ServiceIsInstalled, location));
        }
        service::ServiceState::NotInstalled => println!("{}", t!(ServiceNotInstalled)),
    }
    Ok(OK)
}

#[cfg(test)]
mod tests {
    /// A Ctrl+C that nobody listens for ends the process, and what the request opened stays open.
    #[tokio::test]
    async fn ctrl_c_is_heard_from_the_request_that_opens_a_pairing() {
        use std::cell::Cell;
        use std::time::Duration;
        // How the request answers, and how often the pairing is then cancelled.
        for (opens, cancelled) in [(true, 1), (false, 0)] {
            let (listening, cancels) = (Cell::new(false), Cell::new(0));
            let start = async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                assert!(listening.get(), "nobody hears Ctrl+C yet");
                if opens {
                    Ok(())
                } else {
                    Err(super::Fail::new(1, "already open".into()))
                }
            };
            let interrupted = async {
                listening.set(true);
                tokio::time::sleep(Duration::from_millis(10)).await;
            };
            let rest = async |()| panic!("an interrupted command goes no further");
            let cancel = async || cancels.set(cancels.get() + 1);
            let end = super::one_pairing(start, rest, interrupted, cancel).await;
            assert_eq!(Some(super::INTERRUPTED), end.ok());
            assert_eq!(cancelled, cancels.get(), "opens: {opens}");
        }
    }

    #[test]
    fn a_note_only_a_newer_daemon_knows_is_shown_as_it_was_sent() {
        let known = wasl_proto::Note::about("note.same_name_on_drive", &["a"], "old").words;
        let mut newer = known.clone();
        newer.key = "note.from_a_newer_wasl".into();
        let said = super::in_words(&["old".into(), "Sent as it is.".into()], &[known, newer]);
        assert_ne!("old", said[0]);
        assert_eq!("Sent as it is.", said[1]);
    }

    #[test]
    fn a_question_nobody_can_see_is_answered_no() {
        struct Closed;
        impl std::io::Write for Closed {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
        }
        assert!(!super::asked(Closed, &b"y\n"[..], "Remove it?").unwrap());
        let mut seen = Vec::new();
        assert!(super::asked(&mut seen, &b"y\n"[..], "Remove it?").unwrap());
        assert!(String::from_utf8(seen).unwrap().starts_with("Remove it? "));
    }

    use super::*;

    fn pair(id: &str, name: &str) -> Pair {
        Pair::new(id, name, "/x")
    }

    /// A device chooses its own name, so a name two devices have says which of neither.
    #[test]
    fn a_name_two_devices_have_picks_neither() {
        let device = |id: &str, name: &str| wasl_ipc::DeviceInfo {
            id: id.into(),
            name: name.into(),
            this_device: false,
            connected: false,
            path: None,
            added_at: 0,
            added_by: None,
            known: true,
            kind: None,
        };
        let info = wasl_ipc::DevicesInfo {
            enabled: true,
            listen: None,
            devices: vec![
                device("WASL-AAAA", "Desk"),
                device("WASL-BBBB", "Desk"),
                device("WASL-CCCC", "Phone"),
            ],
        };
        assert_eq!("WASL-CCCC", find_device(&info, "Phone").unwrap().id);
        assert_eq!("WASL-BBBB", find_device(&info, "wasl-bbbb").unwrap().id);
        let refused = find_device(&info, "Desk").unwrap_err();
        assert_eq!(USAGE, refused.code);
        for id in ["WASL-AAAA", "WASL-BBBB"] {
            assert!(refused.message.contains(id), "{}", refused.message);
        }
    }

    #[test]
    fn pairs_are_found_by_id_name_or_prefix() {
        let pairs = vec![
            pair("abcd1234", "Photos"),
            pair("abcd9999", "Work"),
            pair("ffff0000", "work"),
        ];
        assert_eq!("abcd1234", find_pair(&pairs, "abcd1234").unwrap().id);
        assert_eq!("abcd1234", find_pair(&pairs, "photos").unwrap().id);
        assert_eq!("ffff0000", find_pair(&pairs, "ffff").unwrap().id);
        // Too short for a prefix.
        assert_eq!(NOT_FOUND, find_pair(&pairs, "fff").unwrap_err().code);
        // Two prefixes, two names.
        assert_eq!(USAGE, find_pair(&pairs, "abcd").unwrap_err().code);
        assert_eq!(USAGE, find_pair(&pairs, "WORK").unwrap_err().code);
    }

    #[test]
    fn drive_paths_default_to_my_drive() {
        assert_eq!("My Drive/Photos", normalise_drive_path("Photos"));
        assert_eq!("My Drive/Photos", normalise_drive_path("/Photos/"));
        assert_eq!("My Drive/a/b", normalise_drive_path("My Drive/a/b"));
        assert_eq!(
            "Shared drives/Team/x",
            normalise_drive_path("Shared drives/Team/x")
        );
        assert_eq!("My Drive", normalise_drive_path(""));
    }

    #[test]
    fn paths_become_keys_relative_to_the_folder() {
        assert_eq!(
            "a/b.txt",
            relative_key(r"C:\Users\me\Docs", r"C:\Users\me\Docs\a\b.txt")
        );
        assert_eq!("a/b.txt", relative_key("/home/me/Docs/", "/home/me/Docs/a/b.txt"));
        assert_eq!(
            "node_modules/x",
            relative_key("/home/me/Docs", "./node_modules/x")
        );
        assert_eq!(
            "/other/x",
            "/".to_owned() + &relative_key("/home/me/Docs", "/other/x")
        );
    }

    fn view(id: &str, name: &str) -> wasl_ipc::View {
        wasl_ipc::View {
            id: id.into(),
            name: name.into(),
            account_id: "me@example.com".into(),
            drive_folder_id: "F".into(),
            drive_id: None,
            remote_path: "My Drive/x".into(),
            local_path: "/x".into(),
            vault_id: None,
            cache_limit: 0,
            enabled: true,
            created_at: 0,
            last_refresh_at: None,
            last_error: None,
        }
    }

    #[test]
    fn views_are_found_by_id_name_or_prefix() {
        let views = vec![view("abcd1234", "Photos"), view("abcd9999", "Work")];
        assert_eq!("abcd1234", find_view(&views, "photos").unwrap().id);
        assert_eq!("abcd9999", find_view(&views, "abcd9").unwrap().id);
        assert_eq!(USAGE, find_view(&views, "abcd").unwrap_err().code);
        assert_eq!(NOT_FOUND, find_view(&views, "Music").unwrap_err().code);
    }

    #[test]
    fn sizes_parse_in_binary_units() {
        use crate::parse_size;
        assert_eq!(Ok(20 << 30), parse_size("20G"));
        assert_eq!(Ok(20 << 30), parse_size("20GiB"));
        assert_eq!(Ok(500 << 20), parse_size("500m"));
        assert_eq!(Ok(500 << 20), parse_size(" 500 MB "));
        assert_eq!(Ok(3 << 29), parse_size("1.5G"));
        assert_eq!(Ok(4096), parse_size("4096"));
        assert_eq!(Ok(64 << 10), parse_size("64K"));
        assert!(parse_size("lots").is_err());
        assert!(parse_size("-1G").is_err());
        assert!(parse_size("").is_err());
    }

    #[test]
    fn view_commands_parse() {
        use crate::{Cli, ViewCmd};
        use clap::Parser;
        let cli = Cli::try_parse_from([
            "wasl",
            "view",
            "add",
            "Photos",
            "/home/me/Photos on demand",
            "--name",
            "Photos",
            "--cache-limit",
            "2G",
        ])
        .unwrap();
        match cli.cmd {
            Cmd::View(ViewCmd::Add {
                drive_folder,
                local_path,
                name,
                account,
                cache_limit,
            }) => {
                assert_eq!("Photos", drive_folder);
                assert_eq!("/home/me/Photos on demand", local_path);
                assert_eq!(Some("Photos".into()), name);
                assert_eq!(None, account);
                assert_eq!(Some(2 << 30), cache_limit);
            }
            other => panic!("{other:?}"),
        }
        // #148: the words can be confirmed without a terminal, as the "add --yes" hint says.
        let cli = Cli::try_parse_from(["wasl", "device", "add", "--yes"]).unwrap();
        assert!(matches!(cli.cmd, Cmd::Device(DeviceCmd::Add { yes: true, .. })));
        let cli = Cli::try_parse_from(["wasl", "device", "join", "ABCD-EFGH", "--yes"]).unwrap();
        assert!(matches!(cli.cmd, Cmd::Device(DeviceCmd::Join { yes: true, .. })));
        // The short code, typed any way, with an address to try and one JSON object per stage.
        let cli = Cli::try_parse_from([
            "wasl",
            "device",
            "join",
            "abcd efgh",
            "--address",
            "192.168.1.5:4242",
            "--json",
            "--yes",
        ])
        .unwrap();
        match cli.cmd {
            Cmd::Device(DeviceCmd::Join {
                code,
                address,
                json: true,
                yes: true,
            }) => {
                assert_eq!("abcd efgh", code);
                assert_eq!(vec!["192.168.1.5:4242".to_string()], address);
            }
            other => panic!("{other:?}"),
        }
        let cli = Cli::try_parse_from(["wasl", "view", "remove", "Photos", "--keep-files", "--yes"]).unwrap();
        assert!(matches!(
            cli.cmd,
            Cmd::View(ViewCmd::Remove {
                keep_files: true,
                yes: true,
                ..
            })
        ));
        let cli = Cli::try_parse_from(["wasl", "view", "pin", "a/b.jpg"]).unwrap();
        assert!(matches!(cli.cmd, Cmd::View(ViewCmd::Pin { path }) if path == "a/b.jpg"));
        let cli = Cli::try_parse_from(["wasl", "view", "unpin", "a"]).unwrap();
        assert!(matches!(cli.cmd, Cmd::View(ViewCmd::Unpin { .. })));
        assert!(
            Cli::try_parse_from(["wasl", "view", "add", "Photos", "/x", "--cache-limit", "huge"]).is_err()
        );
        assert!(Cli::try_parse_from(["wasl", "view", "list", "--json"]).is_ok());
    }

    fn vault(id: &str, name: &str) -> wasl_ipc::VaultInfo {
        wasl_ipc::VaultInfo {
            id: id.into(),
            name: name.into(),
            version: 2,
            format: "2.0".into(),
            unlocked: false,
            account_id: None,
            drive_folder_id: None,
            drive_id: None,
            remote_path: String::new(),
            created_at: 0,
        }
    }

    #[test]
    fn vaults_are_found_by_id_name_or_prefix_and_otherwise_not_at_all() {
        let vaults = vec![vault("abcd1234", "Private"), vault("abcd9999", "Taxes")];
        assert_eq!("abcd1234", find_vault(&vaults, "private").unwrap().unwrap().id);
        assert_eq!("abcd9999", find_vault(&vaults, "abcd9").unwrap().unwrap().id);
        assert_eq!(USAGE, find_vault(&vaults, "abcd").unwrap_err().code);
        // Not a vault here: `wasl vault unlock` then takes it as a Drive folder.
        assert!(find_vault(&vaults, "My Drive/Old vault").unwrap().is_none());
    }

    #[test]
    fn vault_commands_parse_and_never_take_a_passphrase_argument() {
        use crate::{Cli, VaultCmd};
        use clap::Parser;
        let cli =
            Cli::try_parse_from(["wasl", "vault", "create", "My Drive/Private", "--name", "Mine"]).unwrap();
        match cli.cmd {
            Cmd::Vault(VaultCmd::Create {
                drive_folder,
                name,
                account,
                passphrase_stdin,
            }) => {
                assert_eq!("My Drive/Private", drive_folder);
                assert_eq!(Some("Mine".into()), name);
                assert_eq!(None, account);
                assert!(!passphrase_stdin);
            }
            other => panic!("{other:?}"),
        }
        let cli = Cli::try_parse_from(["wasl", "vault", "unlock", "Private", "--passphrase-stdin"]).unwrap();
        assert!(matches!(
            cli.cmd,
            Cmd::Vault(VaultCmd::Unlock { vault, passphrase_stdin: true, .. }) if vault == "Private"
        ));
        let cli = Cli::try_parse_from(["wasl", "vault", "lock", "abcd"]).unwrap();
        assert!(matches!(cli.cmd, Cmd::Vault(VaultCmd::Lock { vault }) if vault == "abcd"));
        let cli = Cli::try_parse_from([
            "wasl",
            "vault",
            "upgrade",
            "Private",
            "My Drive/Private 2.1",
            "--passphrase-stdin",
        ])
        .unwrap();
        assert!(
            matches!(cli.cmd, Cmd::Vault(VaultCmd::Upgrade { vault, drive_folder, passphrase_stdin: true, .. })
            if vault == "Private" && drive_folder == "My Drive/Private 2.1")
        );
        assert!(Cli::try_parse_from(["wasl", "vault", "list", "--json"]).is_ok());
        for cmd in ["create", "unlock"] {
            assert!(
                Cli::try_parse_from(["wasl", "vault", cmd, "Private", "--passphrase", "secret"]).is_err(),
                "{cmd}"
            );
        }
        assert!(Cli::try_parse_from(["wasl", "vault", "unlock", "Private", "extra secret"]).is_err());
    }

    #[test]
    fn ids_look_like_uuids() {
        let id = new_id().unwrap();
        assert_eq!(36, id.len());
        assert_eq!(Some('4'), id.chars().nth(14));
    }
}
