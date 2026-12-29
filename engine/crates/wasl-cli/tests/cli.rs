//! The real `wasl` binary against a fake daemon on a real socket of this OS.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use wasl_ipc::{
    Account, DaemonStatus, DriveFolder, ErrorKind, Event, Handler, IgnoreExplanation, Overall, PairState,
    Paths, RemoteError, Request, Server, ok,
};
use wasl_proto::{Pair, Phase, PlanSummary, Progress, RunOutcome, RunStatus, SyncMode};

const PHOTOS: &str = "aaaa1111-0000-4000-8000-000000000001";
const WORK: &str = "bbbb2222-0000-4000-8000-000000000002";
const MUSIC: &str = "cccc0001-0000-4000-8000-000000000003";
const VIDEOS: &str = "cccc0002-0000-4000-8000-000000000004";
const BROKEN: &str = "dddd4444-0000-4000-8000-000000000005";

#[derive(Default)]
struct Fake {
    events: OnceLock<tokio::sync::broadcast::Sender<Event>>,
    created: Mutex<Option<Pair>>,
    resolved: Mutex<Vec<(String, String, bool)>>,
    paused: Mutex<Vec<(String, bool)>>,
    explained: Mutex<Vec<(String, String)>>,
    added_view: Mutex<Option<wasl_ipc::NewView>>,
    pins: Mutex<Vec<(String, bool)>>,
    removed_views: Mutex<Vec<(String, bool)>>,
    /// Vault requests as (op, vault id or folder, passphrase).
    vault_calls: Mutex<Vec<(String, String, String)>>,
    /// When set, every other run that succeeds says this about itself, as a run between devices
    /// does.
    success_note: Mutex<Option<String>>,
    /// When set, this computer is the only device.
    alone: std::sync::atomic::AtomicBool,
    /// When set, sharing with devices is refused.
    share_refused: std::sync::atomic::AtomicBool,
    /// The folder offered also syncs with Drive on the device that offers it.
    offer_with_drive: std::sync::atomic::AtomicBool,
    /// When set, removing a pair is refused.
    delete_refused: std::sync::atomic::AtomicBool,
    /// When set, a pairing stays waiting for the other device (else the words are shown).
    pairing_waits: std::sync::atomic::AtomicBool,
    /// How often the pairing's status was read, and how often it was cancelled.
    pairing_reads: std::sync::atomic::AtomicUsize,
    pairing_cancels: std::sync::atomic::AtomicUsize,
    /// When set, the request that opens a pairing answers late, and none is open until then.
    pairing_starts_late: std::sync::atomic::AtomicBool,
    /// How often a pairing was asked for, and whether the late one has opened.
    pairing_asked: std::sync::atomic::AtomicUsize,
    pairing_opened: std::sync::atomic::AtomicBool,
    /// Introductions requests, as text (docs/INTRODUCTIONS.md).
    introductions: Mutex<Vec<String>>,
    /// Op-log requests, as JSON.
    oplog_asked: Mutex<Vec<serde_json::Value>>,
    /// When set, the device list can't be read.
    devices_fail: std::sync::atomic::AtomicBool,
    /// Every device is kept here (else `WASL-CCCC` waits).
    all_kept: std::sync::atomic::AtomicBool,
    /// No other device is kept here yet (`WASL-BBBB` waits too).
    none_kept: std::sync::atomic::AtomicBool,
    /// The device waiting started the group, so no device added it.
    waiting_started_the_group: std::sync::atomic::AtomicBool,
    /// When set, both Status and Accounts report no signed-in accounts.
    accounts_empty: std::sync::atomic::AtomicBool,
    /// When set, Photos' last run ended like this (status, kind, message): `wasl status` shows it and
    /// `wasl sync photos` reports it.
    photos_run: Mutex<Option<(RunStatus, wasl_proto::ErrorKind, String)>>,
    /// When set, the device list fails with this kind ("boom").
    request_error: Mutex<Option<ErrorKind>>,
    /// When set, the failing device list says this instead of "boom".
    request_message: Mutex<Option<String>>,
    /// When set, Status carries the engine's folder statuses (as the real daemon does).
    with_status: std::sync::atomic::AtomicBool,
    /// The language each Status request asked for.
    status_langs: Mutex<Vec<Option<wasl_proto::Lang>>>,
    /// When set, the account's sign-in is in trouble: the daemon's raw cause and, when it knows it,
    /// the typed cause.
    account_trouble: Mutex<Option<(String, Option<wasl_proto::SignInCause>)>>,
    /// The entries `Request::BinEntries` returns.
    bin: Mutex<Vec<wasl_proto::BinEntry>>,
    /// The runs `Request::Runs` returns.
    run_history: Mutex<Vec<wasl_proto::RunRecord>>,
    /// When set, creating a pair is refused by this pair rule, as the daemon words it.
    pair_refusal: Mutex<Option<wasl_proto::Rendered>>,
    /// The pair made by accepting an offer, until it is deleted.
    accepted: Mutex<Option<Pair>>,
    /// A note the preview carries besides its own.
    preview_note: Mutex<Option<wasl_proto::plan_words::Note>>,
    /// Every change asked of a pair, as (id, the changed fields).
    patched: Mutex<Vec<(String, serde_json::Value)>>,
    /// When set, a change to a pair is refused.
    patch_refused: std::sync::atomic::AtomicBool,
    /// The events every run in the history has in its log: `Request::RunItems` words them as the
    /// daemon does (the run's folder is Work).
    run_log: Mutex<Vec<wasl_proto::RunEvent>>,
}

impl Fake {
    /// The one pairing, open.
    fn pairing(&self) -> wasl_proto::PairingStatus {
        let waits = self.pairing_waits.load(std::sync::atomic::Ordering::SeqCst);
        let late = self.pairing_starts_late.load(std::sync::atomic::Ordering::SeqCst)
            && !self.pairing_opened.load(std::sync::atomic::Ordering::SeqCst);
        wasl_proto::PairingStatus {
            stage: if late {
                wasl_proto::PairingStage::Idle
            } else if waits {
                wasl_proto::PairingStage::Waiting
            } else {
                wasl_proto::PairingStage::Confirm
            },
            inviting: true,
            code: Some("WASL:CODE".into()),
            short_code: Some("AAAA-BBBB".into()),
            expires_at: None,
            words: ["one", "two", "three", "four"].map(String::from).to_vec(),
            peer_name: None,
            peer_id: None,
            confirmed_here: false,
            message: None,
            failure: None,
            find_by: wasl_proto::FindBy::Automatic,
        }
    }

    /// The signed-in account as the daemon reports it now.
    fn account(&self) -> Account {
        let mut a = account();
        if let Some((raw, cause)) = self.account_trouble.lock().unwrap().clone() {
            a.auth_error = Some(raw);
            a.sign_in = cause;
        }
        a
    }
}

/// The statuses the daemon would send: Photos waits for its first preview, the rest are synced.
/// A device offline for three days and this one, as the daemon's catalogue words them.
fn canned_devices(lang: wasl_proto::Lang) -> Vec<wasl_proto::DeviceStatus> {
    let now = 1_800_000_000_000;
    let facts = |id, name, this, seen: Option<i64>| wasl_proto::DeviceFacts {
        id,
        name,
        this_device: this,
        connected: false,
        syncing: false,
        last_seen_at: seen.map(|ago| now - ago),
        now,
    };
    let day = 24 * 3600 * 1000;
    vec![
        wasl_proto::device_status(&facts("WASL-ME", "Desk", true, None), lang),
        wasl_proto::device_status(&facts("WASL-LAPTOP", "Laptop", false, Some(3 * day)), lang),
    ]
}

fn canned_status(id: &str, name: &str, lang: wasl_proto::Lang) -> wasl_proto::FolderStatus {
    use wasl_proto::{FolderCounts, FolderState, FolderStatus, Values, words::render};
    let v = Values::default().folder(name);
    let say = |key: &str| render(key, &v, lang, None, &[], &mut |_| {});
    let first = id == PHOTOS;
    FolderStatus {
        pair_id: id.into(),
        name: name.into(),
        state: if first {
            FolderState::NeedsYou
        } else {
            FolderState::Synced
        },
        wait: None,
        blocker: None,
        retry: None,
        words: say(if first {
            "folder.needs_you"
        } else {
            "folder.synced"
        }),
        short: None,
        needs_you: if first {
            vec![say("folder.first_preview")]
        } else {
            Vec::new()
        },
        counts: FolderCounts::default(),
        last_synced_at: None,
        last_runs: Vec::new(),
        peers: Vec::new(),
        find_by: Default::default(),
        route_note: None,
    }
}

const DEV: &str = "WASL-0123-4567-89AB-CDEF-GHJK-MNPQ-RSTV";

/// One staged changeset in the Work pair, in the read format (`show` adds its operations).
fn oplog_page(with_ops: bool) -> wasl_proto::OplogPage {
    use wasl_proto::{OplogEntry, OplogOpEntry, format_rfc3339_utc as rfc3339};
    let t0 = 1_790_000_000_000;
    let operations = vec![
        OplogOpEntry {
            origin_device: DEV.into(),
            changeset_id: "1790000000000-1".into(),
            seq: 1,
            entity: format!("file://{WORK}/notes/plan.md"),
            op: "create".into(),
            prev: None,
            next: Some(serde_json::json!({"kind": "file", "size": 12, "mtime_ms": t0})),
            reverts: None,
            outcome: None,
            at: rfc3339(t0 + 1).unwrap(),
        },
        OplogOpEntry {
            origin_device: DEV.into(),
            changeset_id: "1790000000000-1".into(),
            seq: 2,
            entity: format!("file://{WORK}/notes/old.md"),
            op: "delete".into(),
            prev: Some(serde_json::json!({"kind": "file", "size": 3, "mtime_ms": t0})),
            next: None,
            reverts: None,
            outcome: Some(wasl_proto::OpOutcome::Applied),
            at: rfc3339(t0 + 2).unwrap(),
        },
    ];
    wasl_proto::OplogPage {
        version: wasl_proto::OPLOG_FORMAT_VERSION,
        changesets: vec![OplogEntry {
            origin_device: DEV.into(),
            origin_device_name: Some("Studio".into()),
            id: "1790000000000-1".into(),
            actor: "agent:claude-code".into(),
            label: Some("tidy the notes".into()),
            scope: format!("file://{WORK}/notes/"),
            status: wasl_proto::OplogStatus::Staged,
            opened_at: rfc3339(t0).unwrap(),
            closed_at: Some(rfc3339(t0 + 5).unwrap()),
            decided_at: None,
            decided_by: None,
            decided_actor: None,
            imported_at: None,
            op_count: (!with_ops).then_some(2),
            operations: with_ops.then_some(operations),
        }],
    }
}

const VAULT: &str = "ffff6666-0000-4000-8000-000000000007";

fn vault_info(unlocked: bool) -> wasl_ipc::VaultInfo {
    wasl_ipc::VaultInfo {
        id: VAULT.into(),
        name: "Private".into(),
        version: 2,
        format: "2.1".into(),
        unlocked,
        account_id: Some("acc1".into()),
        drive_folder_id: Some("drive:My Drive/Private".into()),
        drive_id: None,
        remote_path: "My Drive/Private".into(),
        created_at: 1,
    }
}

const VIEW: &str = "eeee5555-0000-4000-8000-000000000006";

fn view() -> wasl_ipc::View {
    wasl_ipc::View {
        id: VIEW.into(),
        name: "Archive".into(),
        account_id: "acc1".into(),
        drive_folder_id: "drive:My Drive/Archive".into(),
        drive_id: None,
        remote_path: "My Drive/Archive".into(),
        local_path: "/home/me/Archive".into(),
        vault_id: None,
        cache_limit: 20 << 30,
        enabled: true,
        created_at: 1,
        last_refresh_at: Some(1_760_000_000_000),
        last_error: None,
    }
}

fn pair(id: &str, name: &str) -> Pair {
    let mut p = Pair::new(id, name, &format!("/home/me/{name}"));
    p.account_id = Some("acc1".into());
    p.remote_path = format!("My Drive/{name}");
    p.status.last_success_at = Some(1_760_000_000_000);
    p.status.last_status = Some(RunStatus::Success);
    p
}

fn pairs() -> Vec<Pair> {
    vec![
        pair(PHOTOS, "Photos"),
        pair(WORK, "Work"),
        pair(MUSIC, "Music"),
        pair(VIDEOS, "Videos"),
        pair(BROKEN, "Broken"),
    ]
}

fn outcome(status: RunStatus, message: Option<&str>) -> RunOutcome {
    RunOutcome {
        run_id: "run1".into(),
        status,
        message: message.map(Into::into),
        summary: Some(PlanSummary {
            uploads: 2,
            ..PlanSummary::default()
        }),
        error_kind: None,
        blocker: None,
    }
}

fn progress(pair_id: &str) -> Progress {
    Progress {
        pair_id: pair_id.into(),
        run_id: "run1".into(),
        phase: Phase::Transferring,
        total_actions: 4,
        done_actions: 1,
        bytes_total: 0,
        bytes_done: 0,
        checked: 0,
        errors: 0,
        current_file: None,
    }
}

#[async_trait::async_trait]
impl Handler for Fake {
    async fn handle(&self, request: Request) -> Result<serde_json::Value, RemoteError> {
        match request {
            Request::Status { lang } => {
                self.status_langs.lock().unwrap().push(lang);
                let with_status = self.with_status.load(std::sync::atomic::Ordering::SeqCst);
                let words_lang = lang.unwrap_or(wasl_proto::Lang::En);
                let accounts = if self.accounts_empty.load(std::sync::atomic::Ordering::SeqCst) {
                    Vec::new()
                } else {
                    vec![self.account()]
                };
                ok(DaemonStatus {
                    agent_changes: 0,
                    devices: if with_status {
                        canned_devices(words_lang)
                    } else {
                        Vec::new()
                    },
                    version: "test".into(),
                    protocol: wasl_ipc::PROTOCOL_VERSION,
                    accounts,
                    pairs: pairs()
                        .into_iter()
                        .map(|mut pair| {
                            if let (PHOTOS | WORK, Some((status, kind, message))) =
                                (pair.id.as_str(), self.photos_run.lock().unwrap().clone())
                            {
                                pair.status.last_status = Some(status);
                                pair.status.last_error_kind = Some(kind);
                                pair.status.last_error = Some(message);
                            }
                            pair
                        })
                        .map(|pair| {
                            let status = with_status.then(|| {
                                let mut s = canned_status(&pair.id, &pair.name, words_lang);
                                let said = pair.status.last_error.as_deref();
                                if let Some(names) = said.and_then(wasl_proto::words::names_clash) {
                                    let v = wasl_proto::Values::default().folder(&pair.name).file(names);
                                    let key = "folder.names_clash";
                                    s.needs_you = vec![wasl_proto::words::render(
                                        key,
                                        &v,
                                        words_lang,
                                        None,
                                        &[],
                                        &mut |_| {},
                                    )];
                                }
                                // As the daemon does for a passing failure it is retrying.
                                if pair.status.last_status == Some(RunStatus::Failed)
                                    && pair.status.last_error_kind.is_some_and(|k| k.transient())
                                {
                                    s.needs_you.clear();
                                    s.retry = Some(wasl_proto::RetryInfo {
                                        attempt: 1,
                                        max_tries: wasl_proto::retry::MAX_TRIES,
                                        next_at: None,
                                    });
                                }
                                s
                            });
                            PairState {
                                pair,
                                running: false,
                                progress: None,
                                open_conflicts: 0,
                                blocked: false,
                                folder_bytes: None,
                                skipped: None,
                                peers: Vec::new(),
                                free_bytes: None,
                                status,
                            }
                        })
                        .collect(),
                    overall: Overall::UpToDate,
                    overall_status: with_status.then(|| wasl_proto::OverallStatus {
                        state: wasl_proto::OverallState::NeedsYou,
                        words: wasl_proto::words::render(
                            "overall.needs_you",
                            &wasl_proto::Values::default(),
                            words_lang,
                            None,
                            &[],
                            &mut |_| {},
                        ),
                        needs_you: 1,
                        needs_you_words: None,
                    }),
                })
            }
            Request::Pairs => {
                let mut all = pairs();
                // A pair made here for the devices alone is listed with the others.
                let made = self.created.lock().unwrap().clone();
                all.extend(made.filter(|p| p.route == wasl_proto::Route::Devices));
                all.extend(self.accepted.lock().unwrap().clone());
                ok(all)
            }
            Request::DeletePair { .. } if self.delete_refused.load(std::sync::atomic::Ordering::SeqCst) => {
                Err(RemoteError::new(ErrorKind::Other, "disk is full"))
            }
            Request::AddDrive {
                id,
                account,
                remote_path,
                create,
                lang,
                ..
            } => {
                let asked = format!("add drive {id} {account} {remote_path} {create} {lang:?}");
                self.introductions.lock().unwrap().push(asked);
                ok(pair(&id, "Photos"))
            }
            Request::DeletePair { id, .. } => {
                self.introductions.lock().unwrap().push(format!("delete {id}"));
                self.accepted.lock().unwrap().take_if(|p| p.id == id);
                ok(())
            }
            Request::BinEntries { pair_id } => {
                let mut bin = self.bin.lock().unwrap().clone();
                bin.retain(|b| pair_id.as_ref().is_none_or(|id| *id == b.entry.pair_id));
                ok(bin)
            }
            Request::Accounts => {
                if self.accounts_empty.load(std::sync::atomic::Ordering::SeqCst) {
                    ok(Vec::<Account>::new())
                } else {
                    ok(vec![self.account()])
                }
            }
            Request::Runs { pair_id, limit, .. } => ok(self
                .run_history
                .lock()
                .unwrap()
                .iter()
                .filter(|r| pair_id.as_deref().is_none_or(|id| r.pair_id == id))
                .take(limit as usize)
                .cloned()
                .collect::<Vec<_>>()),
            Request::RunItems { run_id, lang } => {
                if !self.run_history.lock().unwrap().iter().any(|r| r.id == run_id) {
                    return Err(RemoteError {
                        kind: ErrorKind::NotFound,
                        message: format!("run {run_id}"),
                        needs_update: None,
                        was_reset: None,
                        pair_rule: None,
                        entry: None,
                    });
                }
                ok(wasl_proto::run_items(
                    &self.run_log.lock().unwrap(),
                    "Work",
                    lang.unwrap_or(wasl_proto::Lang::En),
                    &["/home/outside/vault"],
                    &["acc1"],
                ))
            }
            Request::Preview { .. } => {
                let mut preview = device_preview();
                if let Some(note) = self.preview_note.lock().unwrap().clone() {
                    preview.notes.push(note.text);
                    preview.note_words.push(note.words);
                }
                ok(preview)
            }
            Request::Devices if self.request_error.lock().unwrap().is_some() => Err(RemoteError {
                kind: self.request_error.lock().unwrap().unwrap(),
                message: self
                    .request_message
                    .lock()
                    .unwrap()
                    .clone()
                    .unwrap_or_else(|| "boom".into()),
                needs_update: None,
                was_reset: None,
                pair_rule: None,
                entry: None,
            }),
            Request::Devices if self.devices_fail.load(std::sync::atomic::Ordering::SeqCst) => {
                Err(RemoteError {
                    kind: ErrorKind::Other,
                    message: "the device list can't be read".into(),
                    needs_update: None,
                    was_reset: None,
                    pair_rule: None,
                    entry: None,
                })
            }
            Request::Devices if self.alone.load(std::sync::atomic::Ordering::SeqCst) => {
                ok(wasl_ipc::DevicesInfo {
                    enabled: true,
                    listen: None,
                    devices: Vec::new(),
                })
            }
            Request::Devices => ok(wasl_ipc::DevicesInfo {
                enabled: true,
                // every address: what a daemon reports; nothing listens there.
                listen: Some("0.0.0.0:51820".into()),
                devices: vec![
                    wasl_ipc::DeviceInfo {
                        id: "WASL-AAAA".into(),
                        name: "Laptop".into(),
                        this_device: true,
                        connected: false,
                        path: None,
                        added_at: 1,
                        added_by: None,
                        known: true,
                        kind: Some(wasl_ipc::DeviceKind::Laptop),
                    },
                    wasl_ipc::DeviceInfo {
                        id: "WASL-BBBB".into(),
                        name: "هاتفي".into(),
                        this_device: false,
                        connected: true,
                        path: Some(wasl_ipc::LinkPath::Lan),
                        added_at: 2,
                        added_by: Some("WASL-AAAA".into()),
                        known: !self.none_kept.load(std::sync::atomic::Ordering::SeqCst),
                        kind: Some(wasl_ipc::DeviceKind::Phone),
                    },
                    wasl_ipc::DeviceInfo {
                        id: "WASL-CCCC".into(),
                        name: "Work laptop".into(),
                        this_device: false,
                        connected: false,
                        path: None,
                        added_at: 3,
                        added_by: (!self
                            .waiting_started_the_group
                            .load(std::sync::atomic::Ordering::SeqCst))
                        .then(|| "WASL-BBBB".into()),
                        known: self.all_kept.load(std::sync::atomic::Ordering::SeqCst),
                        kind: None,
                    },
                ],
            }),
            Request::Offers => ok(vec![wasl_ipc::OfferInfo {
                share: "00112233445566778899aabbccddeeff".into(),
                from_device: "WASL-BBBB".into(),
                from_name: "هاتفي".into(),
                name: "Projects".into(),
                files: 1240,
                bytes: 2_100_000_000,
                first_seen: 1,
                status: wasl_ipc::OfferStatus::New,
                with_drive: self.offer_with_drive.load(std::sync::atomic::Ordering::SeqCst),
            }]),
            Request::KeepDevice { id } => {
                self.introductions.lock().unwrap().push(format!("keep {id}"));
                ok(())
            }
            Request::DeclineOffer { share, from } => {
                self.introductions
                    .lock()
                    .unwrap()
                    .push(format!("decline {share} {from}"));
                ok(())
            }
            Request::AcceptOffer {
                share,
                from,
                local_root,
                name,
                ..
            } => {
                self.introductions
                    .lock()
                    .unwrap()
                    .push(format!("accept {share} {from} {name:?}"));
                // As the daemon does: a folder that has a pair joins the offer with that pair.
                let mut accepted = self.accepted.lock().unwrap();
                if let Some(p) = accepted.as_ref().filter(|p| p.local_root == local_root) {
                    return ok(p.clone());
                }
                let mut p = pair("new-pair", "Projects");
                p.local_root = local_root;
                p.route = wasl_proto::Route::Devices;
                *accepted = Some(p.clone());
                ok(p)
            }
            Request::SharePair { id, .. } => {
                self.introductions.lock().unwrap().push(format!("share {id}"));
                ok("00112233445566778899aabbccddeeff")
            }
            Request::SharePairWith { .. } if self.share_refused.load(std::sync::atomic::Ordering::SeqCst) => {
                Err(RemoteError::new(ErrorKind::Invalid, "not a device of yours"))
            }
            Request::SharePairWith {
                id,
                share,
                all,
                devices,
            } => {
                let code = share.map(|c| format!(" {c}")).unwrap_or_default();
                self.introductions
                    .lock()
                    .unwrap()
                    .push(format!("share {id}{code} {all} {}", devices.join(",")));
                ok("00112233445566778899aabbccddeeff")
            }
            Request::OpenConflicts { .. } => ok(Vec::<wasl_proto::ConflictRecord>::new()),
            Request::AgentChangesets { .. } => ok(Vec::<wasl_proto::Changeset>::new()),
            Request::Setting { .. } => ok(None::<String>),
            Request::DeviceName => ok(wasl_proto::devices::DeviceName {
                name: "Laptop".into(),
                chosen: false,
            }),
            Request::SetDeviceName { name } => ok(wasl_proto::devices::DeviceName { name, chosen: true }),
            Request::Vaults => ok(vec![vault_info(false)]),
            Request::UnlockVault { id, passphrase } => {
                let p = passphrase.expose().to_owned();
                self.vault_calls
                    .lock()
                    .unwrap()
                    .push(("unlock".into(), id, p.clone()));
                if p == "correct horse battery" {
                    ok(vault_info(true))
                } else {
                    Err(RemoteError {
                        kind: ErrorKind::Invalid,
                        message: "Wrong passphrase for this vault.".into(),
                        needs_update: None,
                        was_reset: None,
                        pair_rule: None,
                        entry: None,
                    })
                }
            }
            Request::UnlockVaultFolder { folder, passphrase } => {
                self.vault_calls.lock().unwrap().push((
                    "unlock_folder".into(),
                    folder.folder_id,
                    passphrase.expose().to_owned(),
                ));
                ok(vault_info(true))
            }
            Request::CreateVault { vault } => {
                self.vault_calls.lock().unwrap().push((
                    "create".into(),
                    format!("{:?}|{}|{}", vault.folder_id, vault.name, vault.remote_path),
                    vault.passphrase.expose().to_owned(),
                ));
                ok(vault_info(true))
            }
            Request::LockVault { id } => {
                self.vault_calls
                    .lock()
                    .unwrap()
                    .push(("lock".into(), id, String::new()));
                ok(())
            }
            Request::ResolveDrivePath {
                account,
                path,
                create,
            } => {
                self.resolved
                    .lock()
                    .unwrap()
                    .push((account, path.clone(), create));
                ok(DriveFolder {
                    id: format!("drive:{path}"),
                    name: path,
                    drive_id: None,
                })
            }
            Request::CreatePair { .. } if self.pair_refusal.lock().unwrap().is_some() => {
                let words = self.pair_refusal.lock().unwrap().clone().unwrap();
                Err(RemoteError {
                    kind: ErrorKind::Invalid,
                    message: words.text.clone(),
                    needs_update: None,
                    was_reset: None,
                    pair_rule: Some(Box::new(words)),
                    entry: None,
                })
            }
            Request::CreatePair { pair, .. } => {
                *self.created.lock().unwrap() = Some(pair);
                ok(())
            }
            Request::SyncthingFolder { folder, .. } => {
                use wasl_proto::syncthing::{SyncthingFolder, SyncthingRuleProblem, SyncthingRuleReason};
                assert!(
                    Path::new(&folder).join(".stignore").is_file(),
                    "asked of {folder}"
                );
                ok(SyncthingFolder {
                    is_syncthing: true,
                    rules: vec!["!/Podcasts/keep.mp3".into(), "/Podcasts".into()],
                    problems: vec![SyncthingRuleProblem {
                        file: ".stignore".into(),
                        line: 2,
                        text: "(?d)/Podcasts".into(),
                        reason: SyncthingRuleReason::KeepsIgnored,
                        carried: true,
                        words: wasl_proto::words::render(
                            "syncthing.keeps_ignored",
                            &wasl_proto::words::Values::default(),
                            wasl_proto::Lang::En,
                            None,
                            &[],
                            &mut |_| {},
                        ),
                    }],
                })
            }
            Request::PatchPair { .. } if self.patch_refused.load(std::sync::atomic::Ordering::SeqCst) => {
                Err(RemoteError::new(ErrorKind::Other, "disk is full"))
            }
            Request::PatchPair { id, changes, .. } => {
                if let Some(p) = self.accepted.lock().unwrap().as_mut().filter(|p| p.id == id) {
                    p.ordered_rules = serde_json::from_value(changes["ordered_rules"].clone()).ok();
                }
                self.patched.lock().unwrap().push((id, changes));
                ok(())
            }
            Request::SetPaused { id, paused, .. } => {
                self.paused.lock().unwrap().push((id, paused));
                ok(())
            }
            Request::Sync { id, .. } if id == BROKEN => ok(outcome(RunStatus::Failed, Some("Drive said no"))),
            Request::Sync { id, .. } if id == PHOTOS && self.photos_run.lock().unwrap().is_some() => {
                let (status, kind, message) = self.photos_run.lock().unwrap().clone().unwrap();
                let mut o = outcome(status, Some(&message));
                o.error_kind = Some(kind);
                ok(o)
            }
            Request::Sync { .. } if self.success_note.lock().unwrap().is_some() => {
                let note = self.success_note.lock().unwrap().clone();
                ok(outcome(RunStatus::Success, note.as_deref()))
            }
            Request::Sync { id, .. } => {
                if let Some(tx) = self.events.get() {
                    let _ = tx.send(Event::Progress {
                        progress: progress(&id),
                    });
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
                ok(outcome(RunStatus::Success, None))
            }
            Request::Views => ok(wasl_ipc::ViewsInfo {
                supported: true,
                views: vec![wasl_ipc::ViewState {
                    view: view(),
                    mounted: true,
                    files: 12,
                    bytes: 3 << 30,
                    cache_used: 300 << 20,
                    pinned_bytes: 100 << 20,
                    local_changes: vec![wasl_ipc::LocalChange {
                        path: "notes.txt".into(),
                        reason: "only here: not in the listing".into(),
                        kind: Some(wasl_ipc::LocalChangeKind::OnlyHere),
                    }],
                    last_error_kind: None,
                    last_error_words: None,
                }],
            }),
            Request::AddView { view: new } => {
                *self.added_view.lock().unwrap() = Some(new.clone());
                let mut v = view();
                v.name = new.name;
                v.local_path = new.local_path;
                v.remote_path = new.remote_path;
                v.cache_limit = new.cache_limit.unwrap_or(20 << 30);
                if v.name == "Vaulted" {
                    v.last_error = Some("This folder is an encrypted vault.".into());
                }
                ok(v)
            }
            Request::RemoveView { id, keep_files } => {
                self.removed_views.lock().unwrap().push((id, keep_files));
                ok(())
            }
            Request::PinPath { path } | Request::UnpinPath { path } if path.contains("outside") => {
                Err(RemoteError {
                    kind: ErrorKind::NotFound,
                    message: format!("{path} isn't in a view. See: wasl view list"),
                    needs_update: None,
                    was_reset: None,
                    pair_rule: None,
                    entry: None,
                })
            }
            Request::PinPath { path } => {
                self.pins.lock().unwrap().push((path, true));
                ok(())
            }
            Request::UnpinPath { path } => {
                self.pins.lock().unwrap().push((path, false));
                ok(())
            }
            Request::IgnoreExplain { pair_id, path } => {
                self.explained.lock().unwrap().push((pair_id, path.clone()));
                ok(if path.starts_with("node_modules/") {
                    IgnoreExplanation {
                        ignored: true,
                        rule: Some("node_modules/".into()),
                        source: Some(".waslignore:3".into()),
                        note: None,
                    }
                } else {
                    IgnoreExplanation {
                        ignored: false,
                        rule: None,
                        source: None,
                        note: Some("The size limit was checked against the file on this device only.".into()),
                    }
                })
            }
            Request::OplogList { .. } => {
                self.oplog_asked
                    .lock()
                    .unwrap()
                    .push(serde_json::to_value(&request).unwrap());
                ok(oplog_page(false))
            }
            Request::OplogShow {
                ref origin_device,
                ref id,
            } => {
                self.oplog_asked
                    .lock()
                    .unwrap()
                    .push(serde_json::to_value(&request).unwrap());
                if id != "1790000000000-1" || origin_device.as_deref().is_some_and(|d| d != DEV) {
                    return Err(RemoteError {
                        kind: ErrorKind::NotFound,
                        message: format!("changeset {id}"),
                        needs_update: None,
                        was_reset: None,
                        pair_rule: None,
                        entry: None,
                    });
                }
                ok(oplog_page(true))
            }
            Request::ConnectDevice { address } if address.starts_with("reset") => Err(RemoteError {
                was_reset: Some(Box::new(wasl_proto::DeviceWasReset::new(
                    wasl_proto::ResetSide::Peer,
                    "WASL-OLD",
                    "هاتفي",
                    wasl_proto::Lang::En,
                ))),
                ..RemoteError::new(ErrorKind::Network, "Couldn't reach a device of your group: boom")
            }),
            // wasl#36: a device that needs an update, typed beside the generic network failure
            // an older client reads.
            Request::ConnectDevice { address } => Err(RemoteError {
                was_reset: None,
                kind: ErrorKind::Network,
                message: format!("Couldn't reach a device of your group at {address}: boom"),
                needs_update: Some(Box::new(wasl_proto::DeviceNeedsUpdate::new(
                    if address.starts_with("behind") {
                        wasl_proto::UpdateSide::This
                    } else {
                        wasl_proto::UpdateSide::Peer
                    },
                    "WASL-BBBB",
                    Some("هاتفي".into()),
                    wasl_proto::Lang::En,
                ))),
                pair_rule: None,
                entry: None,
            }),
            Request::InviteDevice { .. } => {
                use std::sync::atomic::Ordering::SeqCst;
                self.pairing_asked.fetch_add(1, SeqCst);
                if self.pairing_starts_late.load(SeqCst) {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    self.pairing_opened.store(true, SeqCst);
                }
                ok(self.pairing())
            }
            Request::JoinDevice { .. } => ok(()),
            Request::PairingStatus => {
                self.pairing_reads
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                ok(self.pairing())
            }
            Request::CancelPairing => {
                self.pairing_cancels
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                ok(())
            }
            _ => Err(RemoteError {
                kind: ErrorKind::Unsupported,
                message: "not in this test".into(),
                needs_update: None,
                was_reset: None,
                pair_rule: None,
                entry: None,
            }),
        }
    }
}

fn account() -> Account {
    Account {
        id: "acc1".into(),
        email: "me@example.com".into(),
        auth_error: None,
        sign_in: None,
    }
}

struct Daemon {
    dir: tempfile::TempDir,
    fake: Arc<Fake>,
}

fn start() -> Daemon {
    let dir = tempfile::tempdir().unwrap();
    let fake = Arc::new(Fake::default());
    let server = Server::bind(&Paths::at(dir.path()), fake.clone(), "test").unwrap();
    let _ = fake.events.set(server.events());
    tokio::spawn(server.serve());
    Daemon { dir, fake }
}

struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

async fn wasl(home: &Path, lang: &str, args: &[&str]) -> Run {
    wasl_with_input(home, lang, args, None).await
}

/// Runs `wasl` with `input` on its standard input (a passphrase for --passphrase-stdin).
async fn wasl_with_input(home: &Path, lang: &str, args: &[&str], input: Option<&str>) -> Run {
    let input = input.map(str::to_owned);
    let home: PathBuf = home.to_owned();
    let lang = lang.to_owned();
    let args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    tokio::task::spawn_blocking(move || {
        let mut child = Command::new(env!("CARGO_BIN_EXE_wasl"))
            .args(&args)
            .env("WASL_HOME", &home)
            .env("WASL_LANG", &lang)
            .env("NO_COLOR", "1")
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        if let Some(text) = input {
            use std::io::Write as _;
            // A command that ends without reading it breaks the pipe: its exit code says how it
            // went.
            if let Err(e) = child.stdin.take().unwrap().write_all(text.as_bytes()) {
                assert_eq!(std::io::ErrorKind::BrokenPipe, e.kind(), "{e}");
            }
        }
        let out = child.wait_with_output().unwrap();
        Run {
            code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8(out.stdout).unwrap(),
            stderr: String::from_utf8(out.stderr).unwrap(),
        }
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn status_shows_the_daemon_and_each_pair() {
    let d = start();
    let r = wasl(d.dir.path(), "en", &["status"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert!(
        r.stdout.contains("Wasl (sync engine test): Synced"),
        "{}",
        r.stdout
    );
    let photos = r.stdout.lines().find(|l| l.starts_with("Photos")).unwrap();
    assert!(photos.contains("/home/me/Photos ↔ My Drive/Photos"), "{photos}");
    assert!(photos.contains("Synced"), "{photos}");
    // Local time, to the minute.
    assert!(photos.contains("2025-10-"), "{photos}");
    assert!(r.stdout.contains("LAST SYNC"));
}

#[tokio::test(flavor = "multi_thread")]
async fn status_json_is_machine_readable() {
    let d = start();
    let r = wasl(d.dir.path(), "ar", &["status", "--json"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    let v: serde_json::Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!("test", v["version"]);
    assert_eq!("up_to_date", v["overall"]);
    assert_eq!(5, v["pairs"].as_array().unwrap().len());
    assert_eq!("Photos", v["pairs"][0]["pair"]["name"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn status_draws_what_the_daemon_decided_in_the_clis_language() {
    let d = start();
    d.fake
        .with_status
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let r = wasl(d.dir.path(), "en", &["status"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert!(
        r.stdout.contains("Wasl (sync engine test): Needs you"),
        "{}",
        r.stdout
    );
    let photos = r.stdout.lines().find(|l| l.starts_with("Photos")).unwrap();
    assert!(
        photos.contains("Look over what Wasl will do in Photos"),
        "{photos}"
    );
    let work = r.stdout.lines().find(|l| l.starts_with("Work")).unwrap();
    assert!(work.contains("Work is up to date."), "{work}");
    let laptop = r.stdout.lines().find(|l| l.starts_with("Laptop")).unwrap();
    assert!(laptop.contains("Last seen 3 days ago"), "{laptop}");
    assert_eq!(
        Some(&Some(wasl_proto::Lang::En)),
        d.fake.status_langs.lock().unwrap().last(),
        "the CLI asks for its own language"
    );

    let r = wasl(d.dir.path(), "ar", &["status"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert_eq!(
        Some(&Some(wasl_proto::Lang::Ar)),
        d.fake.status_langs.lock().unwrap().last()
    );
    assert!(r.stdout.contains("يحتاج إليك"), "{}", r.stdout);
    assert!(r.stdout.contains("آخر ظهور قبل 3 أيام"), "{}", r.stdout);
}

#[tokio::test(flavor = "multi_thread")]
async fn drive_is_added_to_a_folder_by_name() {
    let d = start();
    let args = [
        "pair",
        "add-drive",
        "Photos",
        "/New/Photos",
        "--create-drive-folder",
    ];
    let r = wasl(d.dir.path(), "ar", &args).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    let asked = d.fake.introductions.lock().unwrap().join("\n");
    assert!(asked.contains("My Drive/New/Photos true Some(Ar)"), "{asked}");
    assert!(r.stdout.contains("My Drive/New/Photos"), "{}", r.stdout);
    assert!(
        r.stdout.contains("--start"),
        "how to start the Drive side: {}",
        r.stdout
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn status_json_gives_an_agent_exactly_what_the_daemon_decided() {
    let d = start();
    d.fake
        .with_status
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let r = wasl(d.dir.path(), "en", &["status", "--json"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    let v: serde_json::Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!("needs_you", v["overall_status"]["state"]);
    assert_eq!(1, v["overall_status"]["needs_you"]);
    let photos = &v["pairs"][0]["status"];
    assert_eq!("needs_you", photos["state"]);
    assert_eq!("folder.first_preview", photos["needs_you"][0]["key"]);
    assert_eq!("review", photos["needs_you"][0]["fix"]);
    assert_eq!("synced", v["pairs"][1]["status"]["state"]);
    // The devices come with it: a stable key and the time as a value, for an agent.
    let laptop = &v["devices"][1];
    assert_eq!("last_seen", laptop["state"]);
    assert_eq!("device.last_seen_days", laptop["words"]["key"]);
    assert_eq!(3, laptop["words"]["values"]["count"]);
    // The same value the daemon sent, not a CLI reading of it.
    let sent = canned_status(PHOTOS, "Photos", wasl_proto::Lang::En);
    assert_eq!(serde_json::to_value(&sent).unwrap(), *photos);
}

#[tokio::test(flavor = "multi_thread")]
async fn pair_list_shows_every_pair() {
    let d = start();
    let r = wasl(d.dir.path(), "en", &["pair", "list"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    let line = r.stdout.lines().find(|l| l.contains("Photos")).unwrap();
    assert!(line.starts_with("aaaa1111"), "{line}");
    assert!(line.contains("Two-way") && line.contains("My Drive/Photos") && line.contains("On"));
    assert_eq!(6, r.stdout.lines().count(), "{}", r.stdout);
}

#[tokio::test(flavor = "multi_thread")]
async fn pair_add_creates_the_pair_it_was_asked_for() {
    let d = start();
    let local = tempfile::tempdir().unwrap();
    let folder = local.path().join("Camera");
    std::fs::create_dir(&folder).unwrap();
    let r = wasl(
        d.dir.path(),
        "en",
        &[
            "pair",
            "add",
            folder.to_str().unwrap(),
            "Backups/Camera",
            "--method",
            "upload-only",
            "--name",
            "Phone camera",
        ],
    )
    .await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert!(r.stdout.contains("Added Phone camera"), "{}", r.stdout);
    let p = d.fake.created.lock().unwrap().clone().unwrap();
    assert_eq!("Phone camera", p.name);
    assert_eq!(folder.display().to_string(), p.local_root);
    assert_eq!(Some("drive:My Drive/Backups/Camera".into()), p.drive_folder_id);
    assert_eq!("My Drive/Backups/Camera", p.remote_path);
    assert_eq!(SyncMode::UploadOnly, p.method);
    assert_eq!(Some("acc1".into()), p.account_id);
    assert_eq!(36, p.id.len());
    assert_eq!(
        vec![("acc1".to_owned(), "My Drive/Backups/Camera".to_owned(), false)],
        *d.fake.resolved.lock().unwrap()
    );

    // Defaults: the folder's name, two-way, and the folder is created on request.
    let r = wasl(
        d.dir.path(),
        "en",
        &[
            "pair",
            "add",
            folder.to_str().unwrap(),
            "My Drive/New",
            "--account",
            "ME@example.com",
            "--create-drive-folder",
        ],
    )
    .await;
    assert_eq!(0, r.code, "{}", r.stderr);
    let p = d.fake.created.lock().unwrap().clone().unwrap();
    assert_eq!("Camera", p.name);
    assert_eq!(SyncMode::TwoWay, p.method);
    assert!(d.fake.resolved.lock().unwrap()[1].2);
    assert!(!p.honor_gitignore && p.presets.is_empty() && !p.sync_hidden);

    // E2E 2026-10: the computer offered five of the seven methods, and no way to honour
    // .gitignore, pick a preset or sync hidden files (PRD P0 ignore rules).
    let r = wasl(
        d.dir.path(),
        "en",
        &[
            "pair",
            "add",
            folder.to_str().unwrap(),
            "My Drive/Code",
            "--method",
            "upload-then-delete",
            "--gitignore",
            "--preset",
            "node",
            "--preset",
            "os-junk",
            "--hidden",
        ],
    )
    .await;
    assert_eq!(0, r.code, "{}", r.stderr);
    let p = d.fake.created.lock().unwrap().clone().unwrap();
    assert_eq!(SyncMode::UploadThenDelete, p.method);
    assert!(p.honor_gitignore && p.sync_hidden);
    assert_eq!(vec!["node".to_owned(), "os-junk".to_owned()], p.presets);
    let r = wasl(
        d.dir.path(),
        "en",
        &[
            "pair",
            "add",
            folder.to_str().unwrap(),
            "X",
            "--method",
            "download-then-delete",
            "--preset",
            "nodejs",
        ],
    )
    .await;
    assert_eq!(2, r.code, "{}", r.stderr);
    assert!(r.stderr.contains("No preset is called nodejs"), "{}", r.stderr);

    // A folder that does not exist, an unknown account.
    let r = wasl(d.dir.path(), "en", &["pair", "add", "/no/such/folder/x", "X"]).await;
    assert_eq!(4, r.code);
    let r = wasl(
        d.dir.path(),
        "en",
        &[
            "pair",
            "add",
            folder.to_str().unwrap(),
            "X",
            "--account",
            "you@example.com",
        ],
    )
    .await;
    assert_eq!(4, r.code);
    assert!(r.stderr.contains("you@example.com"), "{}", r.stderr);
}

/// wasl#61: a folder a pair rule refuses is said in the person's language, from the daemon's key
/// and values, with the usage exit code.
#[tokio::test(flavor = "multi_thread")]
async fn pair_add_says_a_pair_rule_refusal_in_the_persons_language() {
    let d = start();
    let local = tempfile::tempdir().unwrap();
    let folder = local.path().join("Camera");
    std::fs::create_dir(&folder).unwrap();
    let values = wasl_proto::Values::default()
        .folder(folder.display().to_string())
        .other("Photos");
    *d.fake.pair_refusal.lock().unwrap() = Some(wasl_proto::words::render(
        "pair.overlaps",
        &values,
        wasl_proto::Lang::En,
        None,
        &[],
        &mut |_| {},
    ));
    let args = ["pair", "add", folder.to_str().unwrap(), "Backups/Camera"];
    let r = wasl(d.dir.path(), "en", &args).await;
    assert_eq!(2, r.code, "{}", r.stderr);
    assert!(
        r.stderr.contains("Photos") && r.stderr.contains("Choose another folder"),
        "{}",
        r.stderr
    );
    let r = wasl(d.dir.path(), "ar", &args).await;
    assert_eq!(2, r.code, "{}", r.stderr);
    assert!(r.stderr.contains("Photos"), "{}", r.stderr);
    assert!(
        r.stderr.chars().any(|c| ('\u{0600}'..='\u{06FF}').contains(&c)),
        "{}",
        r.stderr
    );
    assert!(!r.stderr.contains("Choose another folder"), "{}", r.stderr);
}

#[tokio::test(flavor = "multi_thread")]
async fn pairs_are_named_by_prefix_or_name_and_ambiguity_is_refused() {
    let d = start();
    let r = wasl(d.dir.path(), "en", &["pause", "aaaa"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert_eq!("Paused Photos.\n", r.stdout.replace("\r\n", "\n"));
    let r = wasl(d.dir.path(), "en", &["resume", "WORK"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert!(r.stdout.contains("Resumed Work."));
    assert_eq!(
        vec![(PHOTOS.to_owned(), true), (WORK.to_owned(), false)],
        *d.fake.paused.lock().unwrap()
    );

    let r = wasl(d.dir.path(), "en", &["pause", "cccc"]).await;
    assert_eq!(2, r.code);
    assert!(r.stderr.contains("more than one"), "{}", r.stderr);
    assert!(
        r.stderr.contains(MUSIC) && r.stderr.contains(VIDEOS),
        "{}",
        r.stderr
    );

    let r = wasl(d.dir.path(), "en", &["pause", "nope"]).await;
    assert_eq!(4, r.code);
    assert!(
        r.stderr.contains("No folder pair matches \"nope\""),
        "{}",
        r.stderr
    );
    assert_eq!(2, d.fake.paused.lock().unwrap().len());
}

#[tokio::test(flavor = "multi_thread")]
async fn pause_and_resume_all() {
    let d = start();
    let r = wasl(d.dir.path(), "en", &["pause", "--all"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    let r = wasl(d.dir.path(), "en", &["resume", "--all"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    let calls = d.fake.paused.lock().unwrap().clone();
    assert_eq!(10, calls.len());
    assert!(calls[..5].iter().all(|(_, p)| *p));
    assert!(calls[5..].iter().all(|(_, p)| !*p));
    // Neither a pair nor --all is a usage error.
    let r = wasl(d.dir.path(), "en", &["pause"]).await;
    assert_eq!(2, r.code);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_sync_exits_non_zero() {
    let d = start();
    let r = wasl(d.dir.path(), "en", &["sync", "broken"]).await;
    assert_eq!(1, r.code, "{}{}", r.stdout, r.stderr);
    assert!(
        r.stdout
            .contains("Broken: sync failed: Something went wrong syncing Broken."),
        "{}",
        r.stdout
    );
    assert!(!r.stdout.contains("Drive said no"), "{}", r.stdout);
    // A daemon that names no kind gets the same words and the same one log line as any unknown cause,
    // in Arabic too.
    assert_eq!(
        1,
        r.stderr.matches("wasl: no specific catalogue entry").count(),
        "{}",
        r.stderr
    );
    assert!(r.stderr.contains("Drive said no"), "{}", r.stderr);
    let r = wasl(d.dir.path(), "ar", &["sync", "broken"]).await;
    assert!(r.stdout.contains("حدث خطأ أثناء مزامنة Broken."), "{}", r.stdout);
    let r = wasl(d.dir.path(), "en", &["sync", "broken", "--wait"]).await;
    assert_eq!(1, r.code);
}

#[tokio::test(flavor = "multi_thread")]
async fn sync_wait_shows_progress_until_the_end() {
    let d = start();
    let r = wasl(d.dir.path(), "en", &["sync", "Photos", "--wait"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert!(
        r.stdout.contains("Photos: Transferring 25% · 1/4 files"),
        "{}",
        r.stdout
    );
    assert!(
        r.stdout.contains("Photos: synced (2 up, 0 down, 0 deleted)"),
        "{}",
        r.stdout
    );

    // Without --wait it returns once the run has started.
    let r = wasl(d.dir.path(), "en", &["sync", "photos"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert!(r.stdout.contains("Sync started for Photos."), "{}", r.stdout);
}

#[tokio::test(flavor = "multi_thread")]
async fn ignore_explains_the_rule() {
    let d = start();
    let r = wasl(
        d.dir.path(),
        "en",
        &[
            "ignore",
            "--explain",
            "photos",
            "/home/me/Photos/node_modules/x.js",
        ],
    )
    .await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert!(r.stdout.contains("node_modules/x.js is ignored."), "{}", r.stdout);
    assert!(r.stdout.contains("Rule: node_modules/"));
    assert!(r.stdout.contains("From: .waslignore:3"));
    assert_eq!(
        (PHOTOS.to_owned(), "node_modules/x.js".to_owned()),
        d.fake.explained.lock().unwrap()[0]
    );

    let r = wasl(d.dir.path(), "en", &["ignore", "photos", "a/b.jpg"]).await;
    assert_eq!(2, r.code);
}

#[tokio::test(flavor = "multi_thread")]
async fn with_a_note_explain_does_not_say_the_file_syncs() {
    let d = start();
    let r = wasl(d.dir.path(), "en", &["ignore", "--explain", "photos", "a/b.jpg"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert!(
        r.stdout.contains("a/b.jpg is not ignored on this device.") && !r.stdout.contains("it syncs"),
        "a note means Drive may still decide: {}",
        r.stdout
    );
    assert!(
        r.stdout
            .contains("  The size limit was checked against the file on this device only."),
        "the engine's note is shown: {}",
        r.stdout
    );
}

/// An error from the daemon reads in catalogue words in the chosen language, the exit code still follows
/// its kind, and the cause (tokens and outside paths left out) shows for requests and behind `--details`.
#[tokio::test(flavor = "multi_thread")]
async fn a_daemon_error_is_worded_by_the_catalogue() {
    let d = start();
    let r = wasl(d.dir.path(), "en", &["view", "pin", "/outside/x"]).await;
    assert_eq!(4, r.code, "not found keeps exit code 4");
    assert!(
        r.stderr.contains("Error: Wasl couldn't find what you asked for."),
        "{}",
        r.stderr
    );
    assert!(!r.stderr.contains("Details:"), "no flag, no cause: {}", r.stderr);
    let r = wasl(d.dir.path(), "en", &["--details", "view", "pin", "/outside/x"]).await;
    assert!(
        r.stderr
            .contains("Details: … isn't in a view. See: wasl view list"),
        "{}",
        r.stderr
    );
    assert!(!r.stderr.contains("/outside"), "{}", r.stderr);
    let r = wasl(d.dir.path(), "ar", &["view", "pin", "/outside/x"]).await;
    assert_eq!(4, r.code);
    assert!(
        r.stderr.contains("خطأ: تعذّر على وصل العثور على ما طلبته."),
        "{}",
        r.stderr
    );
    // A passing kind's cause stays behind the flag.
    d.fake
        .devices_fail
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let r = wasl(d.dir.path(), "en", &["device", "list"]).await;
    assert_eq!(1, r.code, "{}", r.stderr);
    assert!(
        r.stderr
            .contains("Error: Something went wrong with that request."),
        "a request never reads as a sync: {}",
        r.stderr
    );
    // The unknown cause is logged once, with the cause itself.
    assert_eq!(
        1,
        r.stderr.matches("wasl: no specific catalogue entry").count(),
        "{}",
        r.stderr
    );
    assert!(r.stderr.contains("the device list can't be read"), "{}", r.stderr);
}

/// A sign-in or network failure of a request has its own words, not the words of a sync.
#[tokio::test(flavor = "multi_thread")]
async fn a_request_that_needs_sign_in_or_the_network_has_request_words() {
    let d = start();
    for (kind, want) in [
        (
            ErrorKind::Auth,
            "Error: Wasl isn't signed in to that Google account, or the sign-in has ended.",
        ),
        (
            ErrorKind::Network,
            "Error: Wasl couldn't reach Google Drive for that. Check the connection and try again.",
        ),
    ] {
        *d.fake.request_error.lock().unwrap() = Some(kind);
        let r = wasl(d.dir.path(), "en", &["device", "list"]).await;
        assert!(r.stderr.contains(want), "{kind:?}: {}", r.stderr);
        assert!(!r.stderr.contains("syncing"), "{}", r.stderr);
        assert!(!r.stderr.contains("Details:"), "{kind:?}: {}", r.stderr);
        let r = wasl(d.dir.path(), "en", &["--details", "device", "list"]).await;
        assert!(r.stderr.contains("Details: boom"), "{kind:?}: {}", r.stderr);
    }
}

/// The cause of a request failure shows only behind `--details`, whatever the kind, the invalid and the
/// unknown ones included.
#[tokio::test(flavor = "multi_thread")]
async fn no_request_failure_shows_its_cause_without_details() {
    let d = start();
    for kind in [
        ErrorKind::Invalid,
        ErrorKind::Other,
        ErrorKind::NotFound,
        ErrorKind::Auth,
        ErrorKind::Network,
        ErrorKind::Permission,
        ErrorKind::Locked,
        ErrorKind::Busy,
        ErrorKind::Unsupported,
    ] {
        *d.fake.request_error.lock().unwrap() = Some(kind);
        let r = wasl(d.dir.path(), "en", &["device", "list"]).await;
        assert!(!r.stderr.contains("Details:"), "{kind:?}: {}", r.stderr);
        assert!(r.stderr.contains("Error:"), "{kind:?}: {}", r.stderr);
        let r = wasl(d.dir.path(), "en", &["--details", "device", "list"]).await;
        assert!(r.stderr.contains("Details: boom"), "{kind:?}: {}", r.stderr);
    }
}

/// The account ids and folder roots the daemon reports never reach the screen or the log, by what
/// the redactor was told, not by how the text looks.
#[tokio::test(flavor = "multi_thread")]
async fn the_accounts_and_folders_the_daemon_reports_are_hidden_from_a_cause() {
    let d = start();
    *d.fake.request_message.lock().unwrap() =
        Some("account acc1 refused /home/me/Photos/docs/a.txt and /home/me/Work/b.txt".into());
    for kind in [ErrorKind::Network, ErrorKind::Other] {
        *d.fake.request_error.lock().unwrap() = Some(kind);
        let r = wasl(d.dir.path(), "en", &["--details", "device", "list"]).await;
        assert!(
            r.stderr
                .contains("Details: account [hidden] refused Photos/…/a.txt and Work/b.txt"),
            "{kind:?}: {}",
            r.stderr
        );
        assert!(!r.stderr.contains("acc1"), "{kind:?}: {}", r.stderr);
        assert!(!r.stderr.contains("/home/me"), "{kind:?}: {}", r.stderr);
    }
}

/// A failure the engine is still retrying is not a problem; a lasting one is, at once (issue #30).
#[tokio::test(flavor = "multi_thread")]
async fn problems_leaves_out_a_failure_the_engine_is_retrying() {
    let d = start();
    d.fake.all_kept.store(true, std::sync::atomic::Ordering::SeqCst);
    d.fake
        .with_status
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let failed_pairs = |r: &str| -> Vec<String> {
        let v: serde_json::Value = serde_json::from_str(r).unwrap();
        v["pairs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["problem"].as_str().unwrap().to_owned())
            .collect()
    };
    *d.fake.photos_run.lock().unwrap() = Some((
        RunStatus::Failed,
        wasl_proto::ErrorKind::Network,
        "connection reset".into(),
    ));
    let r = wasl(d.dir.path(), "en", &["problems", "--json"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert!(failed_pairs(&r.stdout).is_empty(), "{}", r.stdout);

    *d.fake.photos_run.lock().unwrap() =
        Some((RunStatus::Failed, wasl_proto::ErrorKind::NotFound, "gone".into()));
    let r = wasl(d.dir.path(), "en", &["problems", "--json"]).await;
    assert_eq!(vec!["failed"; 2], failed_pairs(&r.stdout), "{}", r.stdout);
}

/// Two names that clash ask for a new name: the sync's own line and `problems` say which.
#[tokio::test(flavor = "multi_thread")]
async fn names_that_clash_are_a_problem_that_names_them() {
    let d = start();
    d.fake.all_kept.store(true, std::sync::atomic::Ordering::SeqCst);
    d.fake
        .with_status
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let clash = wasl_proto::words::names_clash_message(&["Song.mp3".into(), "song.mp3".into()]);
    *d.fake.photos_run.lock().unwrap() = Some((
        RunStatus::Partial,
        wasl_proto::ErrorKind::Other,
        format!("0 change(s) here, 5 received from 1 device(s). {clash}"),
    ));
    let r = wasl(d.dir.path(), "en", &["sync", "photos"]).await;
    assert!(r.stdout.contains("Song.mp3, song.mp3"), "{}", r.stdout);
    assert!(!r.stdout.contains("try again"), "{}", r.stdout);
    for (lang, says) in [("en", "clash"), ("ar", "متعارضة")] {
        let r = wasl(d.dir.path(), lang, &["problems"]).await;
        assert!(r.stdout.contains(says), "{lang}: {}", r.stdout);
        assert_eq!(6, r.code, "{}{}", r.stdout, r.stderr);
        assert!(r.stdout.contains("Song.mp3, song.mp3"), "{}", r.stdout);
    }
    let r = wasl(d.dir.path(), "en", &["problems", "--json"]).await;
    let v: serde_json::Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!("needs_you", v["pairs"][0]["problem"]);
    assert_eq!("folder.names_clash", v["pairs"][0]["words"]["key"]);

    // Beside a question about deletions: both are listed.
    *d.fake.photos_run.lock().unwrap() = Some((RunStatus::Blocked, wasl_proto::ErrorKind::Other, clash));
    let r = wasl(d.dir.path(), "en", &["problems", "--json"]).await;
    let v: serde_json::Value = serde_json::from_str(&r.stdout).unwrap();
    let listed = |i: usize| v["pairs"][i]["problem"].as_str().unwrap_or_default().to_owned();
    assert_eq!(["blocked", "needs_you"], [listed(0), listed(1)], "{}", r.stdout);
    assert_eq!("folder.names_clash", v["pairs"][1]["words"]["key"]);
}

/// A run's cause stays out of the line but shows behind `--details`, redacted; a partial run says how
/// many items did not sync, and a status of unknown trouble logs once however many folders show it.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_outcome_keeps_its_cause_for_details_and_a_partial_run_its_count() {
    let d = start();
    *d.fake.photos_run.lock().unwrap() = Some((
        RunStatus::Partial,
        wasl_proto::ErrorKind::Other,
        "2 items couldn't sync. First: a.txt: Couldn't upload for user@example.com".into(),
    ));
    let r = wasl(d.dir.path(), "en", &["sync", "photos"]).await;
    assert_eq!(1, r.code, "{}{}", r.stdout, r.stderr);
    assert!(
        r.stdout
            .contains("Photos: 2 items in Photos didn't sync. Wasl will try again at the next sync."),
        "{}",
        r.stdout
    );
    assert!(!r.stderr.contains("Details:"), "{}", r.stderr);
    let r = wasl(d.dir.path(), "en", &["--details", "sync", "photos"]).await;
    assert!(
        r.stderr
            .contains("Details: 2 items couldn't sync. First: a.txt: Couldn't upload for [hidden]"),
        "{}",
        r.stderr
    );
    assert!(!r.stderr.contains("user@example.com"), "{}", r.stderr);

    // A partial run whose message carries no count claims no number.
    *d.fake.photos_run.lock().unwrap() =
        Some((RunStatus::Partial, wasl_proto::ErrorKind::Other, "boom".into()));
    let r = wasl(d.dir.path(), "en", &["sync", "photos"]).await;
    assert!(
        r.stdout
            .contains("Photos: Wasl couldn't sync everything in Photos. It will try again at the next sync."),
        "{}",
        r.stdout
    );
    assert!(!r.stdout.contains("1 item"), "{}", r.stdout);

    // A failed run: the same, with the unknown cause logged once.
    *d.fake.photos_run.lock().unwrap() = Some((
        RunStatus::Failed,
        wasl_proto::ErrorKind::Other,
        "weird failure at /home/user/Secret/x.txt".into(),
    ));
    let r = wasl(d.dir.path(), "en", &["--details", "sync", "photos"]).await;
    assert!(
        r.stdout
            .contains("Photos: sync failed: Something went wrong syncing Photos."),
        "{}",
        r.stdout
    );
    assert!(r.stderr.contains("Details: weird failure at …"), "{}", r.stderr);
    assert!(!r.stderr.contains("Secret"), "{}", r.stderr);

    // `wasl status` with several folders (Photos and Work) in the same trouble logs the unknown cause once.
    let r = wasl(d.dir.path(), "en", &["status"]).await;
    assert_eq!(
        1,
        r.stderr.matches("wasl: no specific catalogue entry").count(),
        "{}",
        r.stderr
    );
    assert!(
        r.stdout.contains("Failed: Something went wrong syncing Photos."),
        "{}",
        r.stdout
    );
}

// ---- Issues #33 and #44: failures in the person's words, in every command that shows them ----

/// What the daemon would hand over raw: a token, an account id, the account's address and a path in a
/// folder that is not one of the pairs'.
const RAW: &str = "INTERNAL_FAILURE token=ya29.SECRETTOKEN123 for acc1 at /home/outside/vault/a.txt";

fn run_record(id: &str, pair: &str, status: RunStatus, message: &str) -> wasl_proto::RunRecord {
    wasl_proto::RunRecord {
        id: id.into(),
        pair_id: pair.into(),
        trigger: "manual".into(),
        status,
        stats: wasl_proto::RunStats::default(),
        message: Some(message.into()),
        error_kind: None,
        started_at: 1_760_000_000_000,
        ended_at: Some(1_760_000_060_000),
        words: None,
    }
}

/// A daemon whose account can't sign in, whose Photos run failed and whose history holds failed,
/// partial and blocked runs, all with the raw text above.
fn a_daemon_in_trouble() -> Daemon {
    let d = start();
    *d.fake.account_trouble.lock().unwrap() = Some((RAW.into(), None));
    *d.fake.photos_run.lock().unwrap() = Some((RunStatus::Failed, wasl_proto::ErrorKind::Auth, RAW.into()));
    *d.fake.run_history.lock().unwrap() = vec![
        run_record("r1", PHOTOS, RunStatus::Failed, RAW),
        run_record(
            "r2",
            WORK,
            RunStatus::Partial,
            &format!("2 items couldn't sync. First: {RAW}"),
        ),
        run_record("r3", MUSIC, RunStatus::Blocked, RAW),
    ];
    d
}

/// Nothing a person or an agent reads carries the raw text, the token, the account id or a path
/// outside the pair's folder (`--details` aside, which still redacts them).
fn assert_clean(what: &str, text: &str, raw_text_too: bool) {
    // An account's id is a field an agent reads in `--json`; it must not show anywhere else.
    let text = &text
        .replace("\"id\": \"acc1\"", "")
        .replace("\"account_id\": \"acc1\"", "");
    for bad in ["ya29", "SECRETTOKEN", "acc1", "/home/outside", "outside/vault"] {
        assert!(!text.contains(bad), "{what} shows {bad}:\n{text}");
    }
    if raw_text_too {
        for bad in ["INTERNAL_FAILURE", "internal_failure", "token="] {
            assert!(!text.contains(bad), "{what} shows {bad}:\n{text}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn no_command_shows_the_daemons_raw_text_in_either_language() {
    let d = a_daemon_in_trouble();
    for lang in ["en", "ar"] {
        for args in [&["problems"][..], &["account", "list"], &["history"], &["status"]] {
            let r = wasl(d.dir.path(), lang, args).await;
            let what = format!("`wasl {}` in {lang}", args.join(" "));
            assert_clean(&what, &format!("{}{}", r.stdout, r.stderr), true);
        }
        // The same with --details: the cause shows, redacted; the secrets still never do.
        for args in [
            &["--details", "problems"][..],
            &["--details", "account", "list"],
            &["--details", "history"],
        ] {
            let r = wasl(d.dir.path(), lang, args).await;
            let what = format!("`wasl {}` in {lang}", args.join(" "));
            assert_clean(&what, &format!("{}{}", r.stdout, r.stderr), false);
            assert!(r.stderr.contains("INTERNAL_FAILURE"), "{what}: {}", r.stderr);
        }
        // --json: an agent reads the key and the values, never prose to parse; the raw message that
        // stays for compatibility is redacted, and the sentence's Details wait for --details.
        for args in [
            &["problems", "--json"][..],
            &["account", "list", "--json"],
            &["history", "--json"],
            &["status", "--json"],
        ] {
            let r = wasl(d.dir.path(), lang, args).await;
            let what = format!("`wasl {}` in {lang}", args.join(" "));
            // A folder in trouble is something for the person to do, in JSON too.
            let code = if args[0] == "problems" { 6 } else { 0 };
            assert_eq!(code, r.code, "{what}: {}", r.stderr);
            assert_clean(&what, &format!("{}{}", r.stdout, r.stderr), false);
            let v: serde_json::Value = serde_json::from_str(&r.stdout).unwrap();
            assert!(!v.to_string().contains("\"details\""), "{what}: {v}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn account_list_says_why_a_sign_in_ended_and_what_to_do() {
    use wasl_proto::SignInCause::{Ended, Unreadable};
    let d = start();
    for (cause, key) in [
        (None, "account.sign_in_ended"),
        (Some(Ended), "account.sign_in_ended"),
        (Some(Unreadable), "account.sign_in_unreadable"),
    ] {
        *d.fake.account_trouble.lock().unwrap() = Some((RAW.into(), cause));
        let r = wasl(d.dir.path(), "en", &["account", "list", "--json"]).await;
        assert_eq!(0, r.code, "{}", r.stderr);
        let v: serde_json::Value = serde_json::from_str(&r.stdout).unwrap();
        let w = &v[0]["words"];
        assert_eq!(key, w["key"], "{cause:?}: {v}");
        assert_eq!("sign_in_again", w["fix"], "{cause:?}: {v}");
        assert!(w["text"].as_str().is_some_and(|t| !t.is_empty()), "{v}");
        assert!(!v[0]["auth_error"].as_str().unwrap().contains("ya29"), "{v}");
        // The human table says the same words.
        let table = wasl(d.dir.path(), "en", &["account", "list"]).await;
        assert!(
            table.stdout.contains(w["text"].as_str().unwrap()),
            "{}",
            table.stdout
        );
    }
    // The two causes read differently, in Arabic too.
    let mut said = Vec::new();
    for cause in [Ended, Unreadable] {
        *d.fake.account_trouble.lock().unwrap() = Some((RAW.into(), Some(cause)));
        let r = wasl(d.dir.path(), "ar", &["account", "list"]).await;
        assert!(
            r.stdout.chars().any(|c| ('\u{600}'..='\u{6ff}').contains(&c)),
            "{}",
            r.stdout
        );
        said.push(r.stdout);
    }
    assert_ne!(said[0], said[1]);
    // A fine account says it is signed in and carries no sentence.
    *d.fake.account_trouble.lock().unwrap() = None;
    let r = wasl(d.dir.path(), "en", &["account", "list", "--json"]).await;
    let v: serde_json::Value = serde_json::from_str(&r.stdout).unwrap();
    assert!(v[0].get("words").is_none(), "{v}");
}

#[tokio::test(flavor = "multi_thread")]
async fn history_words_how_each_run_ended_and_keeps_the_key_for_agents() {
    let d = a_daemon_in_trouble();
    let r = wasl(d.dir.path(), "en", &["history", "--json"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    let v: serde_json::Value = serde_json::from_str(&r.stdout).unwrap();
    let runs = v.as_array().unwrap();
    assert_eq!(3, runs.len(), "{v}");
    // The run's own fields stay (a script that reads them keeps working), the sentence sits beside.
    assert_eq!("r1", runs[0]["id"]);
    assert_eq!("FAILED", runs[0]["status"]);
    assert_eq!(wasl_proto::words::FALLBACK, runs[0]["words"]["key"], "{v}");
    assert_eq!("Photos", runs[0]["words"]["values"]["folder"], "{v}");
    assert_eq!("run.partial", runs[1]["words"]["key"], "{v}");
    assert_eq!(2, runs[1]["words"]["values"]["count"], "{v}");
    assert_eq!("folder.needs_approval", runs[2]["words"]["key"], "{v}");
    // The raw message is redacted, not echoed.
    assert!(!runs[0]["message"].as_str().unwrap().contains("ya29"), "{v}");

    let r = wasl(d.dir.path(), "en", &["history"]).await;
    assert!(
        r.stdout.contains("Something went wrong syncing Photos."),
        "{}",
        r.stdout
    );
    assert!(r.stdout.contains("2 items in Work didn't sync"), "{}", r.stdout);
}

/// A run's log as the engine writes it: two files left out among the routine lines.
fn a_log_with_files_left_out() -> Vec<wasl_proto::RunEvent> {
    let event = |action: &str, key: Option<&str>, message: &str| wasl_proto::RunEvent {
        at: 1_760_000_030_000,
        level: wasl_proto::EventLevel::Warn,
        action: action.into(),
        key: key.map(Into::into),
        message: message.into(),
        detail: None,
        bytes: 0,
        words: None,
        from_device: None,
        moved_from: None,
    };
    vec![
        event("UPLOAD", Some("kept.txt"), "uploaded"),
        event(
            "FILE_GONE",
            Some("Reports/2024/budget.xlsx"),
            "budget.xlsx was moved or deleted at /home/outside/vault/Reports/2024/budget.xlsx",
        ),
        event("INFO", None, "Skipped 2 Google Docs"),
        event("NAME_REFUSED", Some("CON.txt"), &format!("refused: {RAW}")),
    ]
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_says_which_files_it_left_out_and_what_to_do_about_each() {
    let d = a_daemon_in_trouble();
    *d.fake.run_log.lock().unwrap() = a_log_with_files_left_out();

    // The list shows each run's ID and says how to ask about one.
    let r = wasl(d.dir.path(), "en", &["history"]).await;
    assert!(r.stdout.contains("r2"), "{}", r.stdout);
    assert!(r.stdout.contains("wasl history --run"), "{}", r.stdout);

    let r = wasl(d.dir.path(), "en", &["history", "--run", "r2"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    for want in [
        "Work",
        "budget.xlsx was gone before Wasl could sync it, so it was skipped.",
        "Drive or this device won't accept the name of CON.txt, so it was skipped.",
        "What to do: Sync again to try once more.",
        "What to do: Rename the file, then sync again.",
    ] {
        assert!(r.stdout.contains(want), "missing {want:?}:\n{}", r.stdout);
    }
    // The routine lines are not files left out; the path is not part of the words.
    assert!(!r.stdout.contains("Google Docs"), "{}", r.stdout);
    assert!(!r.stdout.contains("Reports/2024"), "{}", r.stdout);
    assert_clean(
        "`wasl history --run r2`",
        &format!("{}{}", r.stdout, r.stderr),
        true,
    );

    // The words come in the caller's language.
    let ar = wasl(d.dir.path(), "ar", &["history", "--run", "r2"]).await;
    assert_eq!(0, ar.code, "{}", ar.stderr);
    assert!(
        ar.stdout.contains("budget.xlsx") && ar.stdout.contains("CON.txt"),
        "{}",
        ar.stdout
    );
    assert!(
        ar.stdout.chars().any(|c| ('\u{600}'..='\u{6ff}').contains(&c)),
        "{}",
        ar.stdout
    );
    assert!(!ar.stdout.contains("What to do"), "{}", ar.stdout);
    assert_clean(
        "`wasl history --run r2` in ar",
        &format!("{}{}", ar.stdout, ar.stderr),
        true,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_runs_items_in_json_have_stable_keys_and_values_and_no_raw_text() {
    let d = a_daemon_in_trouble();
    *d.fake.run_log.lock().unwrap() = a_log_with_files_left_out();
    for lang in ["en", "ar"] {
        let r = wasl(d.dir.path(), lang, &["history", "--run", "r2", "--json"]).await;
        assert_eq!(0, r.code, "{lang}: {}", r.stderr);
        let v: serde_json::Value = serde_json::from_str(&r.stdout).unwrap();
        // The items carry no raw text at all. The run keeps the history's redacted `message`, as
        // `wasl history --json` does, so only the secrets are checked there.
        assert_clean("history --run --json items", &v["items"].to_string(), true);
        assert_clean(
            "history --run --json",
            &format!("{}{}", r.stdout, r.stderr),
            false,
        );
        assert_eq!("r2", v["run"]["id"], "{v}");
        assert_eq!("run.partial", v["run"]["words"]["key"], "{v}");
        let items = v["items"].as_array().unwrap();
        assert_eq!(2, items.len(), "{v}");
        assert_eq!("FILE_GONE", items[0]["action"]);
        assert_eq!("Reports/2024/budget.xlsx", items[0]["path"]);
        assert_eq!("error.file_gone", items[0]["words"]["key"]);
        assert_eq!("budget.xlsx", items[0]["words"]["values"]["file"]);
        assert_eq!("Work", items[0]["words"]["values"]["folder"]);
        assert_eq!("retry", items[0]["words"]["fix"]);
        assert_eq!("NAME_REFUSED", items[1]["action"]);
        assert_eq!("error.name_refused", items[1]["words"]["key"]);
        assert_eq!("open_to_rename", items[1]["words"]["fix"]);
        assert_eq!("CON.txt", items[1]["words"]["values"]["file"]);
        assert!(items.iter().all(|i| i["fix_words"].as_str().is_some()), "{v}");
        // The cause waits for --details, like every other sentence.
        assert!(!r.stdout.contains("\"details\""), "{}", r.stdout);
    }
    // Same keys in both languages; only the sentences differ.
    let en = wasl(d.dir.path(), "en", &["history", "--run", "r2", "--json"]).await;
    let ar = wasl(d.dir.path(), "ar", &["history", "--run", "r2", "--json"]).await;
    let (en, ar): (serde_json::Value, serde_json::Value) = (
        serde_json::from_str(&en.stdout).unwrap(),
        serde_json::from_str(&ar.stdout).unwrap(),
    );
    assert_eq!(en["items"][1]["words"]["key"], ar["items"][1]["words"]["key"]);
    assert_ne!(en["items"][1]["words"]["text"], ar["items"][1]["words"]["text"]);

    // With --details the redacted cause shows, still without the secrets.
    let r = wasl(
        d.dir.path(),
        "en",
        &["--details", "history", "--run", "r2", "--json"],
    )
    .await;
    assert_clean(
        "--details history --run --json",
        &format!("{}{}", r.stdout, r.stderr),
        false,
    );
    assert!(r.stdout.contains("\"details\""), "{}", r.stdout);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_left_nothing_out_says_so_and_an_unknown_run_is_not_found() {
    let d = a_daemon_in_trouble();
    let r = wasl(d.dir.path(), "en", &["history", "--run", "r2"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert!(r.stdout.contains("No file was left out"), "{}", r.stdout);
    let r = wasl(d.dir.path(), "en", &["history", "--run", "r2", "--json"]).await;
    let v: serde_json::Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!(0, v["items"].as_array().unwrap().len(), "{v}");

    let r = wasl(d.dir.path(), "en", &["history", "--run", "nope-nope"]).await;
    assert_eq!(4, r.code, "{}", r.stderr);
    assert!(r.stderr.contains("No sync run matches"), "{}", r.stderr);
    // A reference too short to be an ID prefix matches nothing, not every run.
    let r = wasl(d.dir.path(), "en", &["history", "--run", "r"]).await;
    assert_eq!(4, r.code, "{}", r.stderr);
}

/// Older failed runs read as a generic failure only when the run never kept its kind (issue #57).
#[tokio::test(flavor = "multi_thread")]
async fn history_words_a_failed_run_from_the_kind_it_kept() {
    let d = start();
    let mut kept = run_record("r1", PHOTOS, RunStatus::Failed, "the connection dropped");
    kept.error_kind = Some(wasl_proto::ErrorKind::Network);
    let mut full = run_record("r2", PHOTOS, RunStatus::Failed, "no room");
    full.error_kind = Some(wasl_proto::ErrorKind::Quota);
    // Stored before runs kept a kind: the generic sentence, and nothing invented.
    let old = run_record("r3", PHOTOS, RunStatus::Failed, "the connection dropped");
    *d.fake.run_history.lock().unwrap() = vec![kept, full, old];

    let r = wasl(d.dir.path(), "en", &["history", "--json"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    let v: serde_json::Value = serde_json::from_str(&r.stdout).unwrap();
    let key = |i: usize| v[i]["words"]["key"].as_str().unwrap().to_owned();
    assert_eq!("error.network", key(0), "{v}");
    assert_eq!("NETWORK", v[0]["error_kind"], "{v}");
    assert_eq!("error.quota", key(1), "{v}");
    assert_eq!(wasl_proto::words::FALLBACK, key(2), "{v}");
    assert!(v[2].get("error_kind").is_none(), "{v}");
    // Each reads differently in the table, in English and in Arabic.
    for lang in ["en", "ar"] {
        let r = wasl(d.dir.path(), lang, &["history"]).await;
        let rows: Vec<&str> = r
            .stdout
            .lines()
            .filter(|l| ["r1", "r2", "r3"].iter().any(|id| l.contains(id)))
            .collect();
        assert_eq!(3, rows.len(), "{}", r.stdout);
        assert!(
            rows[0] != rows[1] && rows[1] != rows[2] && rows[0] != rows[2],
            "{lang}: {}",
            r.stdout
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn problems_names_the_failed_folder_with_a_fix_and_an_unreadable_sign_in() {
    use wasl_proto::SignInCause::Unreadable;
    let d = a_daemon_in_trouble();
    *d.fake.account_trouble.lock().unwrap() = Some((RAW.into(), Some(Unreadable)));
    let r = wasl(d.dir.path(), "en", &["problems", "--json"]).await;
    let v: serde_json::Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!(
        "account.sign_in_unreadable", v["accounts"][0]["words"]["key"],
        "{v}"
    );
    let photos = v["pairs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "Photos")
        .unwrap();
    // An Auth failure on a folder whose account's sign-in can't be read says that, with the folder.
    assert_eq!("error.sign_in_unreadable", photos["words"]["key"], "{v}");
    assert_eq!("sign_in_again", photos["words"]["fix"], "{v}");
    assert_eq!("Photos", photos["words"]["values"]["folder"], "{v}");

    let r = wasl(d.dir.path(), "en", &["problems"]).await;
    assert!(r.stdout.contains("must sign in again"), "{}", r.stdout);
    assert!(r.stdout.contains("Photos"), "{}", r.stdout);
}

/// The service keeps a pairing open until it is answered or cancelled, and a second one can't
/// start meanwhile (#191).
#[tokio::test(flavor = "multi_thread")]
async fn a_pairing_left_without_an_answer_is_cancelled() {
    use std::sync::atomic::Ordering::SeqCst;
    for args in [&["device", "add"][..], &["device", "join", "AAAA-BBBB"]] {
        let d = start();
        let r = wasl(d.dir.path(), "en", args).await;
        assert_eq!(2, r.code, "{args:?}: {}", r.stderr);
        assert!(r.stderr.contains("add --yes to confirm"), "{}", r.stderr);
        assert_eq!(1, d.fake.pairing_cancels.load(SeqCst), "{args:?}");
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn ctrl_c_while_a_pairing_waits_cancels_it() {
    use std::sync::atomic::Ordering::SeqCst;
    let d = start();
    d.fake.pairing_waits.store(true, SeqCst);
    let mut child = Command::new(env!("CARGO_BIN_EXE_wasl"))
        .args(["device", "add"])
        .env("WASL_HOME", d.dir.path())
        .env("WASL_LANG", "en")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // Read twice: the command is past its start and waiting.
    for _ in 0..200 {
        if d.fake.pairing_reads.load(SeqCst) >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let sent = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(sent.success());
    let status = tokio::task::spawn_blocking(move || child.wait().unwrap())
        .await
        .unwrap();
    assert_eq!(Some(130), status.code(), "{status:?}");
    assert_eq!(1, d.fake.pairing_cancels.load(SeqCst));
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn ctrl_c_before_the_code_is_shown_cancels_the_pairing() {
    use std::sync::atomic::Ordering::SeqCst;
    let d = start();
    d.fake.pairing_waits.store(true, SeqCst);
    d.fake.pairing_starts_late.store(true, SeqCst);
    let mut child = Command::new(env!("CARGO_BIN_EXE_wasl"))
        .args(["device", "add"])
        .env("WASL_HOME", d.dir.path())
        .env("WASL_LANG", "en")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    for _ in 0..200 {
        if d.fake.pairing_asked.load(SeqCst) >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let sent = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(sent.success());
    let status = tokio::task::spawn_blocking(move || child.wait().unwrap())
        .await
        .unwrap();
    assert_eq!(Some(130), status.code(), "{status:?}");
    assert_eq!(1, d.fake.pairing_cancels.load(SeqCst));
}

/// Waiting for the first preview is no failure (#192).
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_waiting_for_its_first_preview_is_not_called_a_failure() {
    let d = start();
    *d.fake.photos_run.lock().unwrap() = Some((
        RunStatus::Skipped,
        wasl_proto::ErrorKind::Other,
        wasl_proto::HOLD_MESSAGE.into(),
    ));
    for (lang, said) in [
        ("en", "Look over what Wasl will do in Photos, then start syncing."),
        ("ar", "ثم ابدأ المزامنة."),
    ] {
        let r = wasl(d.dir.path(), lang, &["sync", "photos"]).await;
        assert!(r.stdout.contains(said), "{lang}: {}", r.stdout);
        assert!(r.stdout.contains("--start"), "{}", r.stdout);
        assert!(!r.stdout.contains("went wrong"), "{}", r.stdout);
        assert!(!r.stderr.contains("catalogue"), "{}", r.stderr);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_daemon_it_says_how_to_start_one() {
    let empty = tempfile::tempdir().unwrap();
    for args in [
        &["status"][..],
        &["pair", "list"],
        &["daemon", "status"],
        &["sync"],
    ] {
        let r = wasl(empty.path(), "en", args).await;
        assert_eq!(3, r.code, "{args:?}");
        assert!(
            r.stderr
                .contains("Wasl isn't running. Start it with: wasl daemon start"),
            "{}",
            r.stderr
        );
    }
    let r = wasl(empty.path(), "ar", &["status"]).await;
    assert_eq!(3, r.code);
    assert!(
        r.stderr
            .contains("خطأ: وصل لا يعمل. شغّله بالأمر: wasl daemon start"),
        "{}",
        r.stderr
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn arabic_output() {
    let d = start();
    let r = wasl(d.dir.path(), "ar", &["status"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert!(
        r.stdout.contains("وصل (محرك المزامنة test): تمت المزامنة"),
        "{}",
        r.stdout
    );
    assert!(r.stdout.contains("آخر مزامنة"));
    assert!(r.stdout.contains("2025-10-"), "Western digits: {}", r.stdout);

    let r = wasl(d.dir.path(), "ar", &["pause", "nope"]).await;
    assert_eq!(4, r.code);
    assert!(r.stderr.contains("لا يوجد ربط يطابق \"nope\""), "{}", r.stderr);

    let r = wasl(d.dir.path(), "ar", &["pause", "photos"]).await;
    assert!(r.stdout.contains("Photos: متوقف مؤقتًا."), "{}", r.stdout);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_old_pin_command_points_to_views() {
    let d = start();
    let r = wasl(d.dir.path(), "en", &["pin", "list"]).await;
    assert_eq!(2, r.code);
    assert!(r.stderr.contains("wasl view pin"), "{}", r.stderr);
}

#[tokio::test(flavor = "multi_thread")]
async fn views_are_listed_added_pinned_and_removed() {
    let d = start();
    let r = wasl(d.dir.path(), "en", &["view", "list"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    let line = r.stdout.lines().find(|l| l.contains("Archive")).unwrap();
    assert!(line.starts_with("eeee5555"), "{line}");
    assert!(
        line.contains("12 files") && line.contains("/home/me/Archive"),
        "{line}"
    );
    assert!(line.contains("300.0 MB of 20.0 GB (100.0 MB kept)"), "{line}");
    assert!(
        r.stdout.contains("notes.txt"),
        "local changes are reported: {}",
        r.stdout
    );

    let r = wasl(d.dir.path(), "ar", &["view", "list"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert!(r.stdout.contains("على هذا الحاسوب"), "{}", r.stdout);

    let r = wasl(d.dir.path(), "en", &["view", "list", "--json"]).await;
    let v: serde_json::Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!("Archive", v["views"][0]["view"]["name"]);

    let local = tempfile::tempdir().unwrap();
    let folder = local.path().join("Archive here");
    let r = wasl(
        d.dir.path(),
        "en",
        &[
            "view",
            "add",
            "Archive",
            folder.to_str().unwrap(),
            "--cache-limit",
            "5G",
        ],
    )
    .await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert!(
        r.stdout.contains("Archive shows My Drive/Archive"),
        "{}",
        r.stdout
    );
    let added = d.fake.added_view.lock().unwrap().clone().unwrap();
    assert_eq!("Archive", added.name);
    assert_eq!("drive:My Drive/Archive", added.drive_folder_id);
    assert_eq!(folder.display().to_string(), added.local_path);
    assert_eq!(Some(5 << 30), added.cache_limit);
    assert_eq!("acc1", added.account_id);
    // The Drive folder must exist: a view never creates one.
    assert!(!d.fake.resolved.lock().unwrap()[0].2);

    let r = wasl(
        d.dir.path(),
        "en",
        &[
            "view",
            "add",
            "Vault",
            folder.to_str().unwrap(),
            "--name",
            "Vaulted",
        ],
    )
    .await;
    assert_eq!(1, r.code);
    assert!(r.stdout.contains("encrypted vault"), "{}", r.stdout);
    let r = wasl(
        d.dir.path(),
        "en",
        &["view", "add", "X", "/y", "--cache-limit", "lots"],
    )
    .await;
    assert_eq!(2, r.code);

    let pinned = local.path().join("a.jpg");
    let r = wasl(d.dir.path(), "en", &["view", "pin", pinned.to_str().unwrap()]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert!(r.stdout.contains("stays on this computer"), "{}", r.stdout);
    let r = wasl(d.dir.path(), "en", &["view", "unpin", pinned.to_str().unwrap()]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert_eq!(
        vec![
            (pinned.display().to_string(), true),
            (pinned.display().to_string(), false)
        ],
        *d.fake.pins.lock().unwrap()
    );
    let r = wasl(d.dir.path(), "en", &["view", "pin", "/outside/x"]).await;
    assert_eq!(4, r.code);

    let r = wasl(
        d.dir.path(),
        "en",
        &["view", "remove", "archive", "--keep-files", "--yes"],
    )
    .await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert!(r.stdout.contains("Removed the view Archive"), "{}", r.stdout);
    assert_eq!(
        vec![(VIEW.to_owned(), true)],
        *d.fake.removed_views.lock().unwrap()
    );
    let r = wasl(d.dir.path(), "en", &["view", "remove", "nope", "--yes"]).await;
    assert_eq!(4, r.code);
}

#[tokio::test(flavor = "multi_thread")]
async fn devices_are_listed_in_both_languages() {
    let d = start();
    let r = wasl(d.dir.path(), "en", &["device", "list"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert!(
        r.stdout.contains("Laptop") && r.stdout.contains("This computer"),
        "{}",
        r.stdout
    );
    assert!(
        r.stdout.contains("هاتفي") && r.stdout.contains("Connected (same network)"),
        "{}",
        r.stdout
    );
    assert!(r.stdout.contains("port 51820"), "{}", r.stdout);
    for (name, kind) in [
        ("Laptop", " laptop "),
        ("هاتفي", " phone "),
        ("Work laptop", " - "),
    ] {
        let row = r.stdout.lines().find(|l| l.contains(name) && l.contains("WASL-"));
        assert!(row.is_some_and(|l| l.contains(kind)), "{name}: {}", r.stdout);
    }
    let r = wasl(d.dir.path(), "en", &["device", "list", "--json"]).await;
    assert!(r.stdout.contains(r#""kind": "phone""#), "{}", r.stdout);
    let r = wasl(d.dir.path(), "ar", &["device", "list"]).await;
    assert!(
        r.stdout.contains("هذا الحاسوب") && r.stdout.contains("متصل") && r.stdout.contains("هاتف "),
        "{}",
        r.stdout
    );
    let r = wasl(d.dir.path(), "en", &["device", "remove", "nobody", "--yes"]).await;
    assert_eq!(4, r.code, "{}", r.stderr);
}

#[tokio::test(flavor = "multi_thread")]
async fn this_computers_name_is_shown_and_changed() {
    let d = start();
    let r = wasl(d.dir.path(), "en", &["device", "name"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert!(r.stdout.contains("is named Laptop."), "{}", r.stdout);
    let r = wasl(d.dir.path(), "ar", &["device", "name", "مكتب"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert!(r.stdout.contains("اسم هذا الحاسوب مكتب"), "{}", r.stdout);
    let r = wasl(d.dir.path(), "en", &["device", "name", "Study PC", "--json"]).await;
    let named: serde_json::Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!("Study PC", named["name"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_device_is_shown_with_who_added_it_and_can_be_kept() {
    let d = start();
    let r = wasl(d.dir.path(), "en", &["device", "list"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert!(r.stdout.contains("New: not kept here yet"), "{}", r.stdout);
    assert!(
        r.stdout.contains("هاتفي added Work laptop to your devices"),
        "{}",
        r.stdout
    );
    let r = wasl(d.dir.path(), "en", &["device", "keep", "Work laptop"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert_eq!(
        vec!["keep WASL-CCCC".to_string()],
        *d.fake.introductions.lock().unwrap()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn offers_are_listed_accepted_and_declined() {
    let d = start();
    let r = wasl(d.dir.path(), "en", &["device", "offers"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert!(
        r.stdout.contains("Projects") && r.stdout.contains("هاتفي") && r.stdout.contains("1240 files"),
        "{}",
        r.stdout
    );
    let folder = d.dir.path().join("Projects here");
    let r = wasl(
        d.dir.path(),
        "en",
        &["device", "accept", "0011", folder.to_str().unwrap()],
    )
    .await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert!(r.stdout.contains("first preview"), "{}", r.stdout);
    let r = wasl(d.dir.path(), "en", &["device", "decline", "Projects"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    let r = wasl(d.dir.path(), "en", &["device", "decline", "nothing"]).await;
    assert_eq!(4, r.code, "{}", r.stderr);
    assert_eq!(
        vec![
            "accept 00112233445566778899aabbccddeeff WASL-BBBB None".to_string(),
            "decline 00112233445566778899aabbccddeeff WASL-BBBB".to_string()
        ],
        *d.fake.introductions.lock().unwrap()
    );
}

/// A folder Syncthing kept: its skip rules come with it, hidden files sync as they did, and a line
/// that isn't carried over as written is named (#217).
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_syncthing_kept_brings_its_skip_rules() {
    let d = start();
    let local = tempfile::tempdir().unwrap();
    let folder = local.path().join("Music");
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join(".stignore"), "!/Podcasts/keep.mp3\n(?d)/Podcasts\n").unwrap();
    let r = wasl(
        d.dir.path(),
        "en",
        &["pair", "add", folder.to_str().unwrap(), "Music"],
    )
    .await;
    assert_eq!(0, r.code, "{}", r.stderr);
    let p = d.fake.created.lock().unwrap().clone().unwrap();
    let rules = vec!["!/Podcasts/keep.mp3".to_owned(), "/Podcasts".to_owned()];
    assert_eq!(Some(rules.clone()), p.ordered_rules);
    assert!(p.sync_hidden);
    for said in ["2", "Syncthing", ".stignore line 2: (?d)/Podcasts"] {
        assert!(r.stdout.contains(said), "{said}: {}", r.stdout);
    }

    let accept = ["device", "accept", "0011", folder.to_str().unwrap()];
    let r = wasl(d.dir.path(), "en", &accept).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert_eq!(
        vec![(
            "new-pair".to_owned(),
            serde_json::json!({ "ordered_rules": rules, "sync_hidden": true })
        )],
        *d.fake.patched.lock().unwrap()
    );
    assert!(r.stdout.contains(".stignore line 2"), "{}", r.stdout);
}

/// Rules that can't be saved leave no pair behind, so that the command can simply be run again.
#[tokio::test(flavor = "multi_thread")]
async fn an_accept_whose_skip_rules_are_not_saved_is_taken_back() {
    use std::sync::atomic::Ordering::SeqCst;
    let d = start();
    let folder = d.dir.path().join("Music");
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join(".stignore"), "(?d)/Podcasts\n").unwrap();
    let accept = ["device", "accept", "0011", folder.to_str().unwrap()];
    d.fake.patch_refused.store(true, SeqCst);
    let r = wasl(d.dir.path(), "en", &accept).await;
    assert_ne!(0, r.code);
    assert!(r.stderr.contains("was not added"), "{}", r.stderr);
    assert!(!r.stderr.contains("pair remove"), "{}", r.stderr);
    assert!(d.fake.accepted.lock().unwrap().is_none(), "the pair is gone");

    // Run again, once saving works.
    d.fake.patch_refused.store(false, SeqCst);
    let r = wasl(d.dir.path(), "en", &accept).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert_eq!(1, d.fake.patched.lock().unwrap().len());

    // A pair that can't be deleted either is named, with how to remove it.
    d.fake.accepted.lock().unwrap().take();
    d.fake.patch_refused.store(true, SeqCst);
    d.fake.delete_refused.store(true, SeqCst);
    let r = wasl(d.dir.path(), "en", &accept).await;
    assert_ne!(0, r.code);
    assert!(r.stderr.contains("wasl pair remove \"Projects\""), "{}", r.stderr);
}

/// A folder that has a pair already keeps that pair's rules, and says so when its `.stignore` has
/// others.
#[tokio::test(flavor = "multi_thread")]
async fn accepting_onto_a_pair_without_the_rules_says_so() {
    let d = start();
    let folder = d.dir.path().join("Music");
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join(".stignore"), "(?d)/Podcasts\n").unwrap();
    let mut here = pair("here", "Music");
    here.local_root = folder.display().to_string();
    *d.fake.accepted.lock().unwrap() = Some(here.clone());
    let accept = ["device", "accept", "0011", folder.to_str().unwrap()];
    let r = wasl(d.dir.path(), "en", &accept).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    let lines = r.stdout.lines().filter(|l| l.contains(".stignore")).count();
    assert_eq!(1, lines, "{}", r.stdout);
    assert!(d.fake.patched.lock().unwrap().is_empty());

    // With those rules already, there is nothing to say.
    here.ordered_rules = Some(vec!["!/Podcasts/keep.mp3".into(), "/Podcasts".into()]);
    *d.fake.accepted.lock().unwrap() = Some(here);
    let r = wasl(d.dir.path(), "en", &accept).await;
    assert!(!r.stdout.contains(".stignore"), "{}", r.stdout);
}

/// A folder that also syncs with Drive on the other device says so once it is taken here, where it
/// syncs with devices only.
#[tokio::test(flavor = "multi_thread")]
async fn accepting_a_folder_says_who_keeps_its_drive_copy() {
    let d = start();
    let folder = d.dir.path().join("Projects here");
    let accept = ["device", "accept", "0011", folder.to_str().unwrap()];
    let line = "Syncs with your devices; Drive copy is kept by هاتفي";
    let r = wasl(d.dir.path(), "en", &accept).await;
    assert!(!r.stdout.contains("Drive"), "{}", r.stdout);
    d.fake
        .offer_with_drive
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let r = wasl(d.dir.path(), "en", &accept).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert!(r.stdout.contains(line), "{}", r.stdout);
    let r = wasl(d.dir.path(), "en", &["device", "offers", "--json"]).await;
    assert!(r.stdout.contains("\"with_drive\": true"), "{}", r.stdout);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pair_is_shared_with_chosen_devices() {
    let d = start();
    let r = wasl(
        d.dir.path(),
        "en",
        &["pair", "share", "Photos", "--with", "هاتفي"],
    )
    .await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert!(r.stdout.contains("offered to: هاتفي"), "{}", r.stdout);
    let r = wasl(
        d.dir.path(),
        "en",
        &["pair", "share", "Photos", "--with", "nobody"],
    )
    .await;
    assert_eq!(4, r.code, "an unknown device shares nothing");
    let calls = d.fake.introductions.lock().unwrap().clone();
    assert_eq!(1, calls.len(), "one step: {calls:?}");
    assert!(calls[0].ends_with(" false WASL-BBBB"), "{calls:?}");
    // Without --with: as before, a share code.
    let r = wasl(d.dir.path(), "en", &["pair", "share", "Photos"]).await;
    assert!(r.stdout.contains("--code 00112233"), "{}", r.stdout);
    let last = || d.fake.introductions.lock().unwrap().last().unwrap().clone();
    assert_eq!(2, last().split(' ').count(), "no devices with it: {}", last());
    assert_eq!(2, d.fake.introductions.lock().unwrap().len(), "one call");
    // Another device's code and a device, in one step too.
    let code = "ffeeddccbbaa99887766554433221100";
    let args = ["pair", "share", "Photos", "--code", code, "--with", "هاتفي"];
    let r = wasl(d.dir.path(), "en", &args).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert!(
        last().ends_with(&format!(" {code} false WASL-BBBB")),
        "{}",
        last()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn daemon_status_names_the_version() {
    let d = start();
    let r = wasl(d.dir.path(), "en", &["daemon", "status"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert!(r.stdout.contains("wasld is running (version test)."));
}

#[tokio::test(flavor = "multi_thread")]
async fn vaults_are_listed_unlocked_made_and_locked() {
    let d = start();
    let r = wasl(d.dir.path(), "en", &["vault", "list"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    let line = r.stdout.lines().find(|l| l.contains("Private")).unwrap();
    assert!(
        line.starts_with("ffff6666") && line.contains("v2") && line.contains("Locked"),
        "{line}"
    );
    let r = wasl(d.dir.path(), "ar", &["vault", "list"]).await;
    assert!(r.stdout.contains("مقفلة"), "{}", r.stdout);

    // The passphrase comes from standard input (or a prompt without echo), never an argument.
    let r = wasl_with_input(
        d.dir.path(),
        "en",
        &["vault", "unlock", "private", "--passphrase-stdin"],
        Some("correct horse battery\n"),
    )
    .await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert!(
        r.stdout.contains("Private is unlocked on this computer"),
        "{}",
        r.stdout
    );
    assert!(!r.stdout.contains("correct horse") && !r.stderr.contains("correct horse"));
    let r = wasl_with_input(
        d.dir.path(),
        "ar",
        &["vault", "unlock", "ffff", "--passphrase-stdin"],
        Some("wrong one\r\n"),
    )
    .await;
    assert_eq!(5, r.code, "a wrong passphrase: {}", r.stderr);
    assert!(r.stderr.contains("عبارة المرور غير صحيحة"), "{}", r.stderr);
    let r = wasl_with_input(
        d.dir.path(),
        "en",
        &["vault", "unlock", "Private", "--passphrase-stdin"],
        Some("\n"),
    )
    .await;
    assert_eq!(2, r.code, "an empty passphrase: {}", r.stderr);
    // Without a terminal and without --passphrase-stdin there is nowhere to ask.
    let r = wasl(d.dir.path(), "en", &["vault", "unlock", "Private"]).await;
    assert_eq!(2, r.code);
    assert!(r.stderr.contains("--passphrase-stdin"), "{}", r.stderr);

    // A Drive folder this computer doesn't know as a vault yet.
    let r = wasl_with_input(
        d.dir.path(),
        "en",
        &["vault", "unlock", "My Drive/Old vault", "--passphrase-stdin"],
        Some("correct horse battery\n"),
    )
    .await;
    assert_eq!(0, r.code, "{}", r.stderr);

    let r = wasl_with_input(
        d.dir.path(),
        "en",
        &["vault", "create", "Taxes", "--passphrase-stdin"],
        Some("short\n"),
    )
    .await;
    assert_eq!(2, r.code, "{}", r.stderr);
    assert!(r.stderr.contains("at least 8 characters"), "{}", r.stderr);
    let r = wasl_with_input(
        d.dir.path(),
        "en",
        &["vault", "create", "Taxes", "--passphrase-stdin"],
        Some("a long enough passphrase\n"),
    )
    .await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert!(
        r.stdout.contains("Made the vault Private in My Drive/Taxes"),
        "{}",
        r.stdout
    );
    let r = wasl(d.dir.path(), "en", &["vault", "create", "My Drive"]).await;
    assert_eq!(2, r.code, "{}", r.stderr);

    let r = wasl(d.dir.path(), "en", &["vault", "lock", "Private"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert!(
        r.stdout.contains("Private is locked on this computer"),
        "{}",
        r.stdout
    );
    let r = wasl(d.dir.path(), "en", &["vault", "lock", "Nope"]).await;
    assert_eq!(4, r.code);

    let calls = d.fake.vault_calls.lock().unwrap().clone();
    let call = |op: &str, what: &str, pass: &str| (op.to_string(), what.to_string(), pass.to_string());
    assert_eq!(
        vec![
            call("unlock", VAULT, "correct horse battery"),
            call("unlock", VAULT, "wrong one"),
            call(
                "unlock_folder",
                "drive:My Drive/Old vault",
                "correct horse battery"
            ),
            call(
                "create",
                "Some(\"drive:My Drive/Taxes\")|Taxes|My Drive/Taxes",
                "a long enough passphrase"
            ),
            call("lock", VAULT, ""),
        ],
        calls
    );
    // Only the vault's own folder was made; its parent had to exist.
    let resolved = d.fake.resolved.lock().unwrap().clone();
    assert!(
        resolved.contains(&("acc1".into(), "My Drive".into(), false)),
        "{resolved:?}"
    );
    assert!(
        resolved.contains(&("acc1".into(), "My Drive/Taxes".into(), true)),
        "{resolved:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn oplog_list_shows_each_changeset_and_passes_the_filters() {
    let d = start();
    let r = wasl(d.dir.path(), "en", &["oplog", "list"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    let mut lines = r.stdout.lines();
    let head = lines.next().unwrap();
    for col in ["ID", "ACTOR", "PAIR", "SCOPE", "STARTED", "STATE", "CHANGES"] {
        assert!(head.contains(col), "{head}");
    }
    let row = lines.next().unwrap();
    assert!(
        row.starts_with(&format!("{DEV}:1790000000000-1")),
        "another device's changeset names its device, since a bare id means this one: {row}"
    );
    for part in ["agent:claude-code", "Work", "/notes", "staged", " 2"] {
        assert!(row.contains(part), "{part} in {row}");
    }

    let r = wasl(
        d.dir.path(),
        "en",
        &[
            "oplog",
            "list",
            "--actor",
            "agent:gemini",
            "--status",
            "committed",
            "--since",
            "2026-10-01T00:00:00Z",
            "--pair",
            "work",
        ],
    )
    .await;
    assert_eq!(0, r.code, "{}", r.stderr);
    let asked = d.fake.oplog_asked.lock().unwrap().last().cloned().unwrap();
    assert_eq!("agent:gemini", asked["actor"]);
    assert_eq!("committed", asked["status"]);
    assert_eq!(1_790_812_800_000_i64, asked["since"]);
    assert_eq!(WORK, asked["pair"], "the pair is named by name and sent by id");
    assert_eq!(100, asked["limit"], "the newest 100 by default");
    let r = wasl(d.dir.path(), "en", &["oplog", "list", "--limit", "5"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    let asked = d.fake.oplog_asked.lock().unwrap().last().cloned().unwrap();
    assert_eq!(5, asked["limit"]);
    assert!(!r.stderr.contains("--limit"), "{}", r.stderr);
    // As many as asked for: a note on stderr that there may be more; JSON keeps its shape.
    let r = wasl(d.dir.path(), "en", &["oplog", "list", "--limit", "1"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert!(
        r.stderr.contains("Showing the newest 1; use --limit for more."),
        "{}",
        r.stderr
    );
    let r = wasl(d.dir.path(), "en", &["oplog", "list", "--limit", "1", "--json"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert!(!r.stderr.contains("--limit"), "{}", r.stderr);

    let r = wasl(d.dir.path(), "en", &["oplog", "list", "--status", "held"]).await;
    assert_eq!(2, r.code);
    assert!(r.stderr.contains("partly_reverted"), "{}", r.stderr);
    let r = wasl(d.dir.path(), "en", &["oplog", "list", "--since", "soon"]).await;
    assert_eq!(2, r.code);
    for back in ["--since=-7d", "--since=-1m"] {
        let r = wasl(d.dir.path(), "en", &["oplog", "list", back]).await;
        assert_eq!(2, r.code, "a count below zero is in the future: {back}");
        assert!(r.stderr.contains("Can't read the time"), "{}", r.stderr);
    }
    for (arg, back) in [("30m", 1_800_000_i64), ("24h", 86_400_000), ("7d", 604_800_000)] {
        let before = chrono::Utc::now().timestamp_millis();
        let r = wasl(d.dir.path(), "en", &["oplog", "list", "--since", arg]).await;
        let after = chrono::Utc::now().timestamp_millis();
        assert_eq!(0, r.code, "{}", r.stderr);
        let asked = d.fake.oplog_asked.lock().unwrap().last().cloned().unwrap();
        let since = asked["since"].as_i64().unwrap();
        assert!(before - back <= since && since <= after - back, "{arg}: {since}");
    }
    let r = wasl(d.dir.path(), "en", &["oplog", "list", "--since", "2026-10-01"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    let asked = d.fake.oplog_asked.lock().unwrap().last().cloned().unwrap();
    let midnight = chrono::NaiveDate::from_ymd_opt(2026, 10, 1)
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_local_timezone(chrono::Local)
        .earliest()
        .unwrap()
        .timestamp_millis();
    assert_eq!(midnight, asked["since"], "a date is local midnight");

    let r = wasl(d.dir.path(), "ar", &["oplog", "list"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert!(r.stdout.contains("الفاعل"), "{}", r.stdout);
}

#[tokio::test(flavor = "multi_thread")]
async fn oplog_list_takes_an_unknown_pair_as_an_id_and_refuses_an_ambiguous_one() {
    let d = start();
    let r = wasl(d.dir.path(), "en", &["oplog", "list", "--pair", "Gone"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert!(
        r.stderr.contains("No pair named Gone; matching it as a pair id."),
        "{}",
        r.stderr
    );
    let asked = d.fake.oplog_asked.lock().unwrap().last().cloned().unwrap();
    assert_eq!(
        "Gone", asked["pair"],
        "a deleted pair's changesets stay until pruned"
    );

    let asks = d.fake.oplog_asked.lock().unwrap().len();
    let r = wasl(d.dir.path(), "en", &["oplog", "list", "--pair", "cccc"]).await;
    assert_eq!(2, r.code, "{}", r.stdout);
    assert!(
        r.stderr.contains(MUSIC) && r.stderr.contains(VIDEOS),
        "{}",
        r.stderr
    );
    assert_eq!(asks, d.fake.oplog_asked.lock().unwrap().len(), "nothing is asked");
}

#[tokio::test(flavor = "multi_thread")]
async fn oplog_show_names_a_changeset_with_or_without_its_device() {
    let d = start();
    let r = wasl(d.dir.path(), "en", &["oplog", "show", "1790000000000-1"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    let mut lines = r.stdout.lines();
    let head = lines.next().unwrap();
    assert!(
        head.starts_with(&format!("{DEV}:1790000000000-1  agent:claude-code")),
        "{head}"
    );
    assert_eq!("  tidy the notes", lines.next().unwrap());
    assert!(r.stdout.contains("SEQ"), "{}", r.stdout);
    let delete = r.stdout.lines().find(|l| l.contains("old.md")).unwrap();
    assert!(
        delete.starts_with("2 ") && delete.contains("delete") && delete.contains("applied"),
        "{delete}"
    );
    let asked = d.fake.oplog_asked.lock().unwrap().last().cloned().unwrap();
    assert_eq!(
        serde_json::Value::Null,
        asked["origin_device"],
        "a bare id is this device"
    );

    let r = wasl(
        d.dir.path(),
        "en",
        &["oplog", "show", &format!("{DEV}:1790000000000-1")],
    )
    .await;
    assert_eq!(0, r.code, "{}", r.stderr);
    let asked = d.fake.oplog_asked.lock().unwrap().last().cloned().unwrap();
    assert_eq!(DEV, asked["origin_device"]);
    assert_eq!("1790000000000-1", asked["id"]);

    let r = wasl(
        d.dir.path(),
        "en",
        &["oplog", "show", "WASL-OTHER:1790000000000-1"],
    )
    .await;
    assert_eq!(4, r.code, "{}", r.stdout);
}

/// The read format is a contract with Raqeeb, Qasd and Miqyas (ADR-0002): removing or renaming a
/// field must raise `version`, so this list changes only with it.
const CHANGESET_FIELDS: &[&str] = &[
    "origin_device",
    "origin_device_name",
    "id",
    "actor",
    "label",
    "scope",
    "status",
    "opened_at",
    "closed_at",
    "decided_at",
    "decided_by",
    "decided_actor",
    "imported_at",
];
const OPERATION_FIELDS: &[&str] = &[
    "seq",
    "origin_device",
    "changeset_id",
    "entity",
    "op",
    "prev",
    "next",
    "reverts",
    "outcome",
    "at",
];

fn keys(v: &serde_json::Value) -> Vec<String> {
    let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
    k.sort();
    k
}

fn sorted(fields: &[&str], extra: &str) -> Vec<String> {
    let mut k: Vec<String> = fields.iter().chain([&extra]).map(|s| (*s).to_owned()).collect();
    k.sort();
    k
}

#[tokio::test(flavor = "multi_thread")]
async fn oplog_list_fails_when_the_device_list_cannot_be_read() {
    let d = start();
    d.fake
        .devices_fail
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let r = wasl(d.dir.path(), "en", &["oplog", "list"]).await;
    assert_ne!(0, r.code);
    assert_eq!("", r.stdout, "no list whose ids may name the wrong device");
    assert!(r.stderr.contains("the device list can't be read"), "{}", r.stderr);
}

/// The exact text of `list` and `show` for the fake's changeset: a change to either is seen here
/// first. The start time is local, in the zone `wasl` and this test share (chrono reads `TZ` on
/// Unix and the system zone on Windows), so it is worked out here rather than written down.
#[tokio::test(flavor = "multi_thread")]
async fn oplog_list_and_show_print_exactly_this_text() {
    let d = start();
    let started = chrono::DateTime::from_timestamp_millis(1_790_000_000_000)
        .unwrap()
        .with_timezone(&chrono::Local)
        .format("%Y-%m-%d %H:%M")
        .to_string();
    let r = wasl(d.dir.path(), "en", &["oplog", "list"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert_eq!(GOLDEN_LIST.replace("{STARTED}", &started), r.stdout);
    let r = wasl(d.dir.path(), "en", &["oplog", "show", "1790000000000-1"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert_eq!(GOLDEN_SHOW.replace("{WORK}", WORK), r.stdout);
}

/// The exact JSON of `list --json` and `show --json` for the fake's changeset.
#[tokio::test(flavor = "multi_thread")]
async fn oplog_json_prints_exactly_this_object() {
    let d = start();
    let r = wasl(d.dir.path(), "en", &["oplog", "list", "--json"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert_eq!(GOLDEN_LIST_JSON.replace("{WORK}", WORK), r.stdout);
    let r = wasl(
        d.dir.path(),
        "en",
        &["oplog", "show", "1790000000000-1", "--json"],
    )
    .await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert_eq!(GOLDEN_SHOW_JSON.replace("{WORK}", WORK), r.stdout);
}

const GOLDEN_LIST: &str = "\
ID                                                       ACTOR              PAIR  SCOPE   STARTED           STATE   CHANGES
WASL-0123-4567-89AB-CDEF-GHJK-MNPQ-RSTV:1790000000000-1  agent:claude-code  Work  /notes  {STARTED}  staged  2
";
const GOLDEN_SHOW: &str = "\
WASL-0123-4567-89AB-CDEF-GHJK-MNPQ-RSTV:1790000000000-1  agent:claude-code  file://{WORK}/notes/  staged
  tidy the notes
SEQ  CHANGE  ENTITY                                                     RESULT
1    create  file://{WORK}/notes/plan.md
2    delete  file://{WORK}/notes/old.md   applied
";
const GOLDEN_LIST_JSON: &str = r#"{
  "version": 1,
  "changesets": [
    {
      "origin_device": "WASL-0123-4567-89AB-CDEF-GHJK-MNPQ-RSTV",
      "origin_device_name": "Studio",
      "id": "1790000000000-1",
      "actor": "agent:claude-code",
      "label": "tidy the notes",
      "scope": "file://{WORK}/notes/",
      "status": "staged",
      "opened_at": "2026-09-21T14:13:20.000Z",
      "closed_at": "2026-09-21T14:13:20.005Z",
      "decided_at": null,
      "decided_by": null,
      "decided_actor": null,
      "imported_at": null,
      "op_count": 2
    }
  ]
}
"#;
const GOLDEN_SHOW_JSON: &str = r#"{
  "version": 1,
  "changesets": [
    {
      "origin_device": "WASL-0123-4567-89AB-CDEF-GHJK-MNPQ-RSTV",
      "origin_device_name": "Studio",
      "id": "1790000000000-1",
      "actor": "agent:claude-code",
      "label": "tidy the notes",
      "scope": "file://{WORK}/notes/",
      "status": "staged",
      "opened_at": "2026-09-21T14:13:20.000Z",
      "closed_at": "2026-09-21T14:13:20.005Z",
      "decided_at": null,
      "decided_by": null,
      "decided_actor": null,
      "imported_at": null,
      "operations": [
        {
          "origin_device": "WASL-0123-4567-89AB-CDEF-GHJK-MNPQ-RSTV",
          "changeset_id": "1790000000000-1",
          "seq": 1,
          "entity": "file://{WORK}/notes/plan.md",
          "op": "create",
          "prev": null,
          "next": {
            "kind": "file",
            "mtime_ms": 1790000000000,
            "size": 12
          },
          "reverts": null,
          "outcome": null,
          "at": "2026-09-21T14:13:20.001Z"
        },
        {
          "origin_device": "WASL-0123-4567-89AB-CDEF-GHJK-MNPQ-RSTV",
          "changeset_id": "1790000000000-1",
          "seq": 2,
          "entity": "file://{WORK}/notes/old.md",
          "op": "delete",
          "prev": {
            "kind": "file",
            "mtime_ms": 1790000000000,
            "size": 3
          },
          "next": null,
          "reverts": null,
          "outcome": "applied",
          "at": "2026-09-21T14:13:20.002Z"
        }
      ]
    }
  ]
}
"#;

#[tokio::test(flavor = "multi_thread")]
async fn oplog_json_keeps_every_field_of_version_1() {
    let d = start();
    let r = wasl(d.dir.path(), "en", &["oplog", "list", "--json"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    let v: serde_json::Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!(vec!["changesets", "version"], keys(&v));
    assert_eq!(1, v["version"]);
    let cs = &v["changesets"][0];
    assert_eq!(sorted(CHANGESET_FIELDS, "op_count"), keys(cs));
    assert_eq!(DEV, cs["origin_device"]);
    assert_eq!("Studio", cs["origin_device_name"]);
    assert_eq!("staged", cs["status"]);
    assert_eq!("2026-09-21T14:13:20.000Z", cs["opened_at"]);
    assert_eq!(serde_json::Value::Null, cs["decided_actor"]);
    assert_eq!(2, cs["op_count"]);

    let r = wasl(
        d.dir.path(),
        "en",
        &["oplog", "show", "1790000000000-1", "--json"],
    )
    .await;
    assert_eq!(0, r.code, "{}", r.stderr);
    let v: serde_json::Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!(1, v["version"]);
    let cs = &v["changesets"][0];
    assert_eq!(sorted(CHANGESET_FIELDS, "operations"), keys(cs));
    let op = &cs["operations"][0];
    assert_eq!(OPERATION_FIELDS.len(), keys(op).len());
    assert_eq!(sorted(&OPERATION_FIELDS[1..], OPERATION_FIELDS[0]), keys(op));
    assert_eq!(format!("file://{WORK}/notes/plan.md"), op["entity"]);
    assert_eq!(DEV, op["origin_device"]);
    assert_eq!("1790000000000-1", op["changeset_id"]);
    assert_eq!(12, op["next"]["size"], "states are JSON objects, not strings");
    assert_eq!(serde_json::Value::Null, op["prev"]);
    assert_eq!("applied", cs["operations"][1]["outcome"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn status_and_account_list_json_match_when_empty() {
    let d = start();
    d.fake
        .accounts_empty
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let status = wasl(d.dir.path(), "en", &["status", "--json"]).await;
    assert_eq!(0, status.code, "{}", status.stderr);
    let listed = wasl(d.dir.path(), "en", &["account", "list", "--json"]).await;
    assert_eq!(0, listed.code, "{}", listed.stderr);
    let status_json: serde_json::Value = serde_json::from_str(&status.stdout).unwrap();
    let listed_json: serde_json::Value = serde_json::from_str(&listed.stdout).unwrap();
    assert_eq!(serde_json::json!([]), status_json["accounts"]);
    assert_eq!(status_json["accounts"], listed_json);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_daemon_that_needs_a_newer_wasl_says_so_and_exits_with_the_general_code() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Arc::new(Fake::default());
    // A daemon from a later release: it speaks only versions 3 and 4.
    let server = Server::bind(&Paths::at(dir.path()), fake, "test")
        .unwrap()
        .with_protocol_range(wasl_ipc::VersionRange { min: 3, max: 4 });
    tokio::spawn(server.serve());
    let r = wasl(dir.path(), "en", &["status"]).await;
    assert_eq!(1, r.code, "{}", r.stderr);
    assert!(
        r.stderr
            .contains("This Wasl is older than the one running in the background"),
        "{}",
        r.stderr
    );
    assert!(r.stderr.contains("Update Wasl"), "{}", r.stderr);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wasl_that_is_newer_than_the_daemon_says_the_daemon_needs_updating() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Arc::new(Fake::default());
    // A daemon from an earlier release than this wasl's lowest version.
    let server = Server::bind(&Paths::at(dir.path()), fake, "test")
        .unwrap()
        .with_protocol_range(wasl_ipc::VersionRange { min: 0, max: 0 });
    tokio::spawn(server.serve());
    let r = wasl(dir.path(), "en", &["status"]).await;
    assert_eq!(1, r.code, "{}", r.stderr);
    assert!(
        r.stderr
            .contains("The Wasl running in the background is older than this one"),
        "{}",
        r.stderr
    );
}

/// wasl#36: a device that needs an update is worded by the CLI itself, in its language, naming the
/// device and the side that must update, with no cause shown unless asked for.
#[tokio::test(flavor = "multi_thread")]
async fn a_device_that_needs_an_update_or_was_reset_is_worded_in_both_languages() {
    let d = start();
    for (lang, address, want) in [
        (
            "en",
            "behind:1",
            "Error: This device needs an update to sync with هاتفي. Update Wasl on this device.",
        ),
        (
            "en",
            "ahead:1",
            "Error: هاتفي needs an update to sync with this device. Update Wasl on هاتفي.",
        ),
        (
            "ar",
            "behind:1",
            "يحتاج هذا الجهاز إلى تحديث للمزامنة مع هاتفي. حدّث وصل على هذا الجهاز.",
        ),
        (
            "ar",
            "ahead:1",
            "يحتاج هاتفي إلى تحديث للمزامنة مع هذا الجهاز. حدّث وصل على هاتفي.",
        ),
        ("en", "reset:1", "Error: هاتفي was reset. Add it again."),
        ("ar", "reset:1", "أُعيد ضبط هاتفي. أضِفه من جديد."),
    ] {
        let r = wasl(d.dir.path(), lang, &["device", "connect", address]).await;
        assert_ne!(0, r.code);
        assert!(r.stderr.contains(want), "{lang} {address}: {}", r.stderr);
        assert!(!r.stderr.contains("Details:"), "{}", r.stderr);
    }
}

/// What the daemon says a first sync between devices would do.
fn device_preview() -> wasl_proto::Preview {
    use wasl_proto::{Action, LocalEntry, PlanReason, RemoteEntry};
    let local = |rel: &str| LocalEntry {
        rel: rel.into(),
        is_dir: false,
        size: 10,
        mtime: 0,
    };
    let why = |r: PlanReason| (r.text().to_owned(), Some(r));
    let (up, del, skip) = (
        why(PlanReason::NewHere),
        why(PlanReason::DeletedHere),
        why(PlanReason::SameNameTwoSpellings),
    );
    let actions = vec![
        Action::Upload {
            key: "mine.jpg".into(),
            local: local("mine.jpg"),
            existing_remote_id: None,
            parent_key: String::new(),
            name: "mine.jpg".into(),
            reason: up.0,
            why: up.1,
        },
        Action::Download {
            key: "theirs.jpg".into(),
            remote: RemoteEntry {
                key: "theirs.jpg".into(),
                id: String::new(),
                name: "theirs.jpg".into(),
                is_dir: false,
                size: Some(20),
                md5: None,
                mtime: 0,
                version: None,
                google_mime: None,
                parent_id: None,
            },
            local_rel: "theirs.jpg".into(),
            overwrites: false,
            reason: "new on the other device".into(),
            why: Some(PlanReason::NewThere),
        },
        Action::DeleteRemote {
            key: "gone.jpg".into(),
            remote_id: String::new(),
            is_dir: false,
            reason: del.0,
            why: del.1,
        },
        Action::Skip {
            key: "Twice.jpg".into(),
            reason: skip.0,
            why: skip.1,
            warn: true,
        },
    ];
    wasl_proto::Preview {
        plan: wasl_proto::SyncPlan {
            actions,
            summary: PlanSummary {
                uploads: 1,
                upload_bytes: 10,
                downloads: 1,
                download_bytes: 20,
                delete_remote: 1,
                skips: 1,
                // The daemon gives a warning among the notes too.
                warnings: vec!["held back".into()],
                ..PlanSummary::default()
            },
            blocked: false,
        },
        notes: vec!["held back".into()],
        infos: Vec::new(),
        sizes: Default::default(),
        note_words: Vec::new(),
        reason_words: Vec::new(),
    }
}

/// A folder to add, in its own temporary folder.
fn camera() -> (tempfile::TempDir, String) {
    let local = tempfile::tempdir().unwrap();
    let folder = local.path().join("Camera");
    std::fs::create_dir(&folder).unwrap();
    let folder = folder.display().to_string();
    (local, folder)
}

/// What happens on another device is never said to happen on Drive.
#[tokio::test(flavor = "multi_thread")]
async fn a_preview_between_devices_names_the_other_devices_not_drive() {
    let d = start();
    d.fake
        .accounts_empty
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (_local, folder) = camera();
    let r = wasl(
        d.dir.path(),
        "en",
        &["pair", "add", &folder, "--with", "Work laptop"],
    )
    .await;
    assert_eq!(0, r.code, "{}", r.stderr);
    for (lang, sent, gone, skipped, drive) in [
        (
            "en",
            "Send to your other devices",
            "delete there",
            "The same name is spelled in two ways",
            "Drive",
        ),
        (
            "ar",
            "إرسال إلى أجهزتك الأخرى",
            "حذف من هناك",
            "الاسم نفسه مكتوب بطريقتين",
            "Drive",
        ),
    ] {
        let r = wasl(d.dir.path(), lang, &["pair", "preview", "Camera"]).await;
        assert_eq!(0, r.code, "{}", r.stderr);
        for want in [sent, gone, skipped, "mine.jpg", "theirs.jpg", "gone.jpg"] {
            assert!(r.stdout.contains(want), "{lang} {want}: {}", r.stdout);
        }
        assert!(!r.stdout.contains(drive), "{lang}: {}", r.stdout);
        assert_eq!(1, r.stdout.matches("held back").count(), "{}", r.stdout);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn pair_add_without_drive_shares_the_folder_with_the_devices_named() {
    let d = start();
    // No account at all: none is needed.
    d.fake
        .accounts_empty
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (_local, folder) = camera();
    let r = wasl(
        d.dir.path(),
        "en",
        &[
            "pair",
            "add",
            &folder,
            "--with",
            "Work laptop",
            "--with",
            "WASL-BBBB",
        ],
    )
    .await;
    assert_eq!(0, r.code, "{}", r.stderr);
    let p = d.fake.created.lock().unwrap().clone().unwrap();
    assert_eq!("Camera", p.name);
    assert_eq!(wasl_proto::Route::Devices, p.route);
    assert_eq!(None, p.account_id);
    assert_eq!(None, p.drive_folder_id);
    assert_eq!("", p.remote_path);
    assert!(d.fake.resolved.lock().unwrap().is_empty());
    assert_eq!(
        vec![format!("share {} false WASL-CCCC,WASL-BBBB", p.id)],
        *d.fake.introductions.lock().unwrap()
    );
    assert!(r.stdout.contains("your devices"), "{}", r.stdout);
    assert!(
        r.stdout.contains("offered to: Work laptop, هاتفي"),
        "{}",
        r.stdout
    );
    assert!(r.stdout.contains("wasl pair preview"), "{}", r.stdout);
    // It reads the same where folders are listed.
    let r = wasl(d.dir.path(), "en", &["pair", "list"]).await;
    let row = r.stdout.lines().find(|l| l.contains("Camera")).unwrap();
    assert!(row.contains(" - "), "{row}");
}

#[tokio::test(flavor = "multi_thread")]
async fn pair_add_shares_with_all_devices_and_with_a_drive_folder_too() {
    let d = start();
    let (_local, folder) = camera();
    let r = wasl(d.dir.path(), "en", &["pair", "add", &folder, "--all-devices"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    let p = d.fake.created.lock().unwrap().clone().unwrap();
    assert_eq!(wasl_proto::Route::Devices, p.route);
    assert!(
        r.stdout.contains("all your devices and offered to: هاتفي."),
        "{}",
        r.stdout
    );
    assert_eq!(
        format!("share {} true WASL-BBBB", p.id),
        d.fake.introductions.lock().unwrap()[0]
    );
    let r = wasl(d.dir.path(), "ar", &["pair", "add", &folder, "--all-devices"]).await;
    assert!(r.stdout.contains("كل أجهزتك"), "{}", r.stdout);

    // Both: a Drive folder, and the devices named. The daemon turns the route into both.
    d.fake.introductions.lock().unwrap().clear();
    let r = wasl(
        d.dir.path(),
        "en",
        &["pair", "add", &folder, "Backups/Camera", "--with", "هاتفي"],
    )
    .await;
    assert_eq!(0, r.code, "{}{}", r.stdout, r.stderr);
    let p = d.fake.created.lock().unwrap().clone().unwrap();
    assert_eq!("My Drive/Backups/Camera", p.remote_path);
    assert_eq!(Some("acc1".into()), p.account_id);
    assert_eq!(1, d.fake.introductions.lock().unwrap().len());
}

#[tokio::test(flavor = "multi_thread")]
async fn pair_add_that_cannot_share_leaves_no_folder_behind() {
    let d = start();
    let (_local, folder) = camera();
    // A device nobody has: nothing is made.
    let r = wasl(d.dir.path(), "en", &["pair", "add", &folder, "--with", "nobody"]).await;
    assert_eq!(4, r.code, "{}{}", r.stdout, r.stderr);
    assert!(d.fake.created.lock().unwrap().is_none());
    assert!(d.fake.introductions.lock().unwrap().is_empty());

    d.fake
        .share_refused
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let r = wasl(d.dir.path(), "en", &["pair", "add", &folder, "--all-devices"]).await;
    assert_eq!(2, r.code, "{}{}", r.stdout, r.stderr);
    assert!(!r.stdout.contains("Added"), "{}", r.stdout);
    let p = d.fake.created.lock().unwrap().clone().unwrap();
    assert_eq!(
        format!("delete {}", p.id),
        *d.fake.introductions.lock().unwrap().last().unwrap()
    );

    // And when it cannot be taken back either, that is said too.
    d.fake
        .delete_refused
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let r = wasl(d.dir.path(), "en", &["pair", "add", &folder, "--all-devices"]).await;
    assert_eq!(2, r.code, "{}{}", r.stdout, r.stderr);
    assert!(r.stderr.contains("wasl pair remove \"Camera\""), "{}", r.stderr);
    // What was and was not shared by then is not guessed at.
    assert!(!r.stderr.contains("no device"), "{}", r.stderr);
}

#[tokio::test(flavor = "multi_thread")]
async fn pair_add_refuses_this_computer_and_an_empty_group_before_anything_is_made() {
    let d = start();
    let (_local, folder) = camera();
    let args = [
        "pair",
        "add",
        &folder,
        "Backups/Camera",
        "--create-drive-folder",
        "--with",
        "WASL-AAAA",
    ];
    let r = wasl(d.dir.path(), "en", &args).await;
    assert_eq!(2, r.code, "{}{}", r.stdout, r.stderr);
    assert!(r.stderr.contains("another device"), "{}", r.stderr);
    d.fake.alone.store(true, std::sync::atomic::Ordering::SeqCst);
    let r = wasl(d.dir.path(), "en", &["pair", "add", &folder, "--all-devices"]).await;
    assert_eq!(4, r.code, "{}{}", r.stdout, r.stderr);
    assert!(r.stderr.contains("wasl device add"), "{}", r.stderr);
    assert!(d.fake.created.lock().unwrap().is_none());
    assert!(
        d.fake.resolved.lock().unwrap().is_empty(),
        "no Drive folder either"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn pair_add_needs_somewhere_to_sync_to() {
    let d = start();
    let (_local, folder) = camera();
    for args in [
        &["pair", "add", &folder][..],
        &[
            "pair",
            "add",
            &folder,
            "--all-devices",
            "--account",
            "me@example.com",
        ],
        &["pair", "add", &folder, "--all-devices", "--create-drive-folder"],
        &["pair", "add", &folder, "--all-devices", "--with", "WASL-BBBB"],
    ] {
        let r = wasl(d.dir.path(), "en", args).await;
        assert_eq!(2, r.code, "{args:?}: {}{}", r.stdout, r.stderr);
    }
    assert!(d.fake.created.lock().unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_successful_runs_note_is_not_read_as_an_error() {
    let d = start();
    *d.fake.success_note.lock().unwrap() = Some("1 change(s) here, 0 received from 1 device(s)".into());
    let r = wasl(d.dir.path(), "en", &["sync", "Work"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert!(r.stdout.contains("Work: synced"), "{}", r.stdout);
    assert_eq!("", r.stderr);
    // Asked for, it is still there to read.
    let r = wasl(d.dir.path(), "en", &["--details", "sync", "Work"]).await;
    assert!(r.stderr.contains("received from 1 device"), "{}", r.stderr);
    assert!(!r.stderr.contains("catalogue"), "{}", r.stderr);
}

/// `wasl` with one of its streams read by no one, as after `wasl ... | head -1` has had enough: the
/// exit code and what it wrote to the other stream.
async fn wasl_unread(home: &Path, args: &[&str], closed: Closed) -> (i32, String) {
    let home: PathBuf = home.to_owned();
    let args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    tokio::task::spawn_blocking(move || {
        let mut child = Command::new(env!("CARGO_BIN_EXE_wasl"))
            .args(&args)
            .env("WASL_HOME", &home)
            .env("WASL_LANG", "en")
            .env("NO_COLOR", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // Closed before the command has reached the daemon, so before it has anything to say.
        match closed {
            Closed::Output => drop(child.stdout.take()),
            Closed::Errors => drop(child.stderr.take()),
        }
        let out = child.wait_with_output().unwrap();
        let read = match closed {
            Closed::Output => out.stderr,
            Closed::Errors => out.stdout,
        };
        (out.status.code().unwrap_or(-1), String::from_utf8(read).unwrap())
    })
    .await
    .unwrap()
}

#[derive(Clone, Copy)]
enum Closed {
    Output,
    Errors,
}

fn bin_entry(id: &str, key: &str) -> wasl_proto::BinEntry {
    wasl_proto::BinEntry {
        entry: wasl_proto::NewBinEntry {
            id: id.into(),
            pair_id: WORK.into(),
            side: wasl_proto::BinSide::Local,
            key: key.into(),
            reason: "DELETED".into(),
            location: String::new(),
            deleted_at: 1_790_000_000_000,
            expires_at: 1_792_000_000_000,
            size: 10,
            account_id: None,
            remote_file_id: None,
            display_name: None,
            pair_name: Some("Work".into()),
        },
        version_no: 1,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_closed_pipe_ends_quietly_and_keeps_the_exit_code() {
    let d = a_daemon_in_trouble();
    *d.fake.bin.lock().unwrap() = (0..500).map(|i| bin_entry(&format!("b{i}"), "a.txt")).collect();
    for args in [
        &["bin", "list"][..],
        &["bin", "list", "--json"],
        &["status"],
        &["pair", "list"],
    ] {
        let (code, stderr) = wasl_unread(d.dir.path(), args, Closed::Output).await;
        assert_eq!(0, code, "{args:?}: {stderr}");
        assert_eq!("", stderr, "{args:?}");
    }
    // The answer is in the exit code, whether or not anyone read the words.
    let (code, stderr) = wasl_unread(d.dir.path(), &["problems"], Closed::Output).await;
    assert_eq!(6, code, "{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
    let (code, _) = wasl_unread(d.dir.path(), &["pause", "nothing-like-this"], Closed::Errors).await;
    assert_eq!(4, code);
}

#[tokio::test(flavor = "multi_thread")]
async fn problems_exits_6_when_something_needs_you() {
    let d = start();
    d.fake.all_kept.store(true, std::sync::atomic::Ordering::SeqCst);
    for args in [&["problems"][..], &["problems", "--json"]] {
        let r = wasl(d.dir.path(), "en", args).await;
        assert_eq!(0, r.code, "{args:?}: {}{}", r.stdout, r.stderr);
    }
    *d.fake.photos_run.lock().unwrap() =
        Some((RunStatus::Failed, wasl_proto::ErrorKind::NotFound, "gone".into()));
    for args in [&["problems"][..], &["problems", "--json"]] {
        let r = wasl(d.dir.path(), "en", args).await;
        assert_eq!(6, r.code, "{args:?}: {}{}", r.stdout, r.stderr);
        assert!(r.stdout.contains("Photos"), "{}", r.stdout);
        assert_eq!("", r.stderr, "{args:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn help_lists_the_exit_codes_and_names_no_file_of_the_source() {
    let dir = tempfile::tempdir().unwrap();
    let r = wasl(dir.path(), "en", &["--help"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    for line in [
        "Exit codes:",
        "3  Wasl is not running",
        "6  something needs you (wasl problems)",
    ] {
        assert!(r.stdout.contains(line), "{line}: {}", r.stdout);
    }
    assert!(!r.stdout.contains("docs/"), "{}", r.stdout);
    assert!(
        !r.stdout.lines().any(|l| l.trim_start().starts_with("pin ")),
        "{}",
        r.stdout
    );
    for args in [
        &["agent", "--help"][..],
        &["oplog", "--help"],
        &["vault", "upgrade", "--help"],
    ] {
        let r = wasl(dir.path(), "en", args).await;
        assert!(!r.stdout.contains("docs/"), "{args:?}: {}", r.stdout);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_history_of_no_runs_is_refused_rather_than_called_empty() {
    let d = start();
    let r = wasl(d.dir.path(), "en", &["history", "--limit", "0"]).await;
    assert_eq!(2, r.code, "{}{}", r.stdout, r.stderr);
    assert!(!r.stdout.contains("No sync runs yet"), "{}", r.stdout);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_bin_list_can_be_cut_short_and_a_long_path_widens_no_other_row() {
    let d = start();
    let long = format!("{}end.txt", "folder/".repeat(30));
    *d.fake.bin.lock().unwrap() = vec![
        bin_entry("new", "short.txt"),
        bin_entry("mid", &long),
        bin_entry("old", "older.txt"),
    ];
    let r = wasl(d.dir.path(), "en", &["bin", "list"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    // The long path is printed whole, and the other rows are not padded to its length.
    assert!(r.stdout.contains(&long), "{}", r.stdout);
    let short_row = r.stdout.lines().find(|l| l.contains("short.txt")).unwrap();
    assert!(short_row.len() < 150, "{}: {short_row}", short_row.len());

    let r = wasl(d.dir.path(), "en", &["bin", "list", "--limit", "2"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert!(r.stdout.contains("short.txt"), "{}", r.stdout);
    assert!(!r.stdout.contains("older.txt"), "{}", r.stdout);
    assert!(r.stderr.contains("Showing the newest 2 of 3"), "{}", r.stderr);
    let r = wasl(d.dir.path(), "ar", &["bin", "list", "--limit", "2"]).await;
    assert!(r.stderr.contains("تُعرض أحدث 2 من 3"), "{}", r.stderr);
    let r = wasl(d.dir.path(), "en", &["bin", "list", "--limit", "1", "--json"]).await;
    let v: serde_json::Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!(1, v.as_array().unwrap().len(), "{v}");
    let r = wasl(d.dir.path(), "en", &["bin", "list", "--limit", "0"]).await;
    assert_eq!(2, r.code, "{}", r.stdout);
}

#[tokio::test(flavor = "multi_thread")]
async fn problems_lists_a_new_device_waiting_to_be_kept() {
    let d = start();
    let r = wasl(d.dir.path(), "en", &["problems"]).await;
    assert_eq!(6, r.code, "{}{}", r.stdout, r.stderr);
    assert!(
        r.stdout.contains("هاتفي added Work laptop to your devices.")
            && r.stdout.contains("wasl device keep"),
        "{}",
        r.stdout
    );
    assert!(!r.stdout.contains("Nothing needs"), "{}", r.stdout);
    let r = wasl(d.dir.path(), "en", &["problems", "--json"]).await;
    assert_eq!(6, r.code, "{}", r.stderr);
    let found: serde_json::Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!(1, found["new_devices"].as_array().unwrap().len(), "{found}");
    assert_eq!("WASL-CCCC", found["new_devices"][0]["id"]);

    // The device that started the group was added by none: nobody is said to have added it.
    d.fake
        .waiting_started_the_group
        .store(true, std::sync::atomic::Ordering::SeqCst);
    for args in [&["problems"][..], &["device", "list"]] {
        let r = wasl(d.dir.path(), "en", args).await;
        assert!(
            r.stdout.contains("Work laptop is one of your devices") && !r.stdout.contains("? added"),
            "{args:?}: {}",
            r.stdout
        );
    }

    d.fake.all_kept.store(true, std::sync::atomic::Ordering::SeqCst);
    let r = wasl(d.dir.path(), "en", &["problems", "--json"]).await;
    assert_eq!(0, r.code, "{}{}", r.stdout, r.stderr);
}

#[tokio::test(flavor = "multi_thread")]
async fn all_devices_points_to_keeping_a_device_not_yet_kept_here() {
    let d = start();
    let (_local, folder) = camera();
    let r = wasl(d.dir.path(), "en", &["pair", "add", &folder, "--all-devices"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert!(
        r.stdout.contains("Work laptop") && r.stdout.contains("wasl device keep"),
        "{}",
        r.stdout
    );
    d.fake.all_kept.store(true, std::sync::atomic::Ordering::SeqCst);
    let r = wasl(d.dir.path(), "en", &["pair", "add", &folder, "--all-devices"]).await;
    assert!(!r.stdout.contains("wasl device keep"), "{}", r.stdout);

    d.fake.all_kept.store(false, std::sync::atomic::Ordering::SeqCst);
    d.fake.none_kept.store(true, std::sync::atomic::Ordering::SeqCst);
    *d.fake.created.lock().unwrap() = None;
    let r = wasl(d.dir.path(), "en", &["pair", "add", &folder, "--all-devices"]).await;
    assert_eq!(4, r.code, "{}{}", r.stdout, r.stderr);
    assert!(
        r.stderr.contains("هاتفي, Work laptop") && r.stderr.contains("wasl device keep"),
        "{}",
        r.stderr
    );
    assert!(!r.stderr.contains("wasl device add"), "{}", r.stderr);
    assert!(d.fake.created.lock().unwrap().is_none(), "nothing is made");
}

#[tokio::test(flavor = "multi_thread")]
async fn oplog_list_refuses_a_limit_of_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let r = wasl(dir.path(), "en", &["oplog", "list", "--limit", "0"]).await;
    assert_eq!(2, r.code, "{}{}", r.stdout, r.stderr);
    assert!(r.stderr.contains("--limit"), "{}", r.stderr);
}

#[tokio::test(flavor = "multi_thread")]
async fn help_says_folders_sync_between_devices_too() {
    let dir = tempfile::tempdir().unwrap();
    let r = wasl(dir.path(), "en", &["--help"]).await;
    assert!(
        r.stdout
            .contains("sync folders between your devices and with Google Drive"),
        "{}",
        r.stdout
    );
}

/// The desktop app 1.0.0 brought a `wasl` that said 0.5.0, and nothing said that it is another number.
#[tokio::test(flavor = "multi_thread")]
async fn a_version_says_it_is_the_engines() {
    let d = start();
    for (lang, args, says) in [
        ("en", "--version", "the sync engine"),
        ("en", "status", "Wasl (sync engine test)"),
        ("ar", "status", "محرك المزامنة test"),
    ] {
        let r = wasl(d.dir.path(), lang, &[args]).await;
        assert!(r.stdout.contains(says), "{lang} {args}: {}", r.stdout);
    }
    let r = wasl(d.dir.path(), "en", &["--version"]).await;
    let start = format!("wasl {} ", env!("CARGO_PKG_VERSION"));
    assert!(r.stdout.starts_with(&start), "{}", r.stdout);
}

/// `wasl status` said that a new folder waits to be started, and `wasl problems`: "No problems."
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_that_waits_for_its_start_is_among_the_problems() {
    let d = start();
    d.fake.all_kept.store(true, std::sync::atomic::Ordering::SeqCst);
    d.fake
        .with_status
        .store(true, std::sync::atomic::Ordering::SeqCst);
    for (lang, says) in [
        ("en", "Look over what Wasl will do in Photos"),
        ("ar", "راجع ما سيفعله وصل في Photos"),
    ] {
        for command in ["status", "problems"] {
            let r = wasl(d.dir.path(), lang, &[command]).await;
            assert!(r.stdout.contains(says), "{lang} {command}: {}", r.stdout);
        }
        assert_eq!(6, wasl(d.dir.path(), lang, &["problems"]).await.code);
    }
    let r = wasl(d.dir.path(), "en", &["problems", "--json"]).await;
    let v: serde_json::Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!(1, v["pairs"].as_array().unwrap().len(), "{v}");
    assert_eq!("needs_you", v["pairs"][0]["problem"]);
    assert_eq!("folder.first_preview", v["pairs"][0]["words"]["key"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn history_counts_renames_new_folders_and_changes_made_here() {
    let d = start();
    let mut run = run_record("r1", PHOTOS, RunStatus::Success, "done");
    (run.stats.renamed, run.stats.folders, run.stats.changed_here) = (2, 1, 3);
    run.stats.waiting = 4;
    *d.fake.run_history.lock().unwrap() = vec![run];
    for (lang, words) in [
        (
            "en",
            [
                "2 renamed",
                "1 new folder(s)",
                "3 changed here",
                "4 left for the next sync",
            ],
        ),
        (
            "ar",
            [
                "أعيدت تسمية 2",
                "مجلدات جديدة 1",
                "تغيّر هنا 3",
                "بقي للمزامنة التالية 4",
            ],
        ),
    ] {
        let r = wasl(d.dir.path(), lang, &["history"]).await;
        for w in words {
            assert!(r.stdout.contains(w), "{lang}: {w} in {}", r.stdout);
        }
    }
    let r = wasl(d.dir.path(), "en", &["history", "--json"]).await;
    let v: serde_json::Value = serde_json::from_str(&r.stdout).unwrap();
    assert!(
        r.stdout.contains("\"waiting\":4") || r.stdout.contains("\"waiting\": 4"),
        "{v}"
    );
}

/// A folder removed from Wasl still has its files in the bin, and the list is narrowed to it by the
/// name or the id it had (#207).
#[tokio::test(flavor = "multi_thread")]
async fn the_bin_is_filtered_by_a_removed_folder() {
    let d = start();
    let gone = |id: &str, pair: &str, name: &str| {
        let mut b = bin_entry(id, &format!("{id}.txt"));
        b.entry.pair_id = pair.into();
        b.entry.pair_name = Some(name.into());
        b
    };
    *d.fake.bin.lock().unwrap() = vec![
        gone("one", "eeee9999-old-papers", "Old papers"),
        gone("two", "ffff8888-old-music", "Scans"),
        gone("three", "abab7777-old-scans", "Scans"),
    ];
    for reference in ["old PAPERS", "eeee9999-old-papers", "eeee"] {
        let r = wasl(d.dir.path(), "en", &["bin", "list", reference, "--json"]).await;
        assert_eq!(0, r.code, "{reference}: {}", r.stderr);
        let listed: Vec<wasl_proto::BinEntry> = serde_json::from_str(&r.stdout).unwrap();
        let ids: Vec<&str> = listed.iter().map(|b| b.entry.id.as_str()).collect();
        assert_eq!(vec!["one"], ids, "{reference}");
    }
    // Two removed folders had this name: their ids tell them apart.
    let r = wasl(d.dir.path(), "en", &["bin", "list", "Scans"]).await;
    assert_eq!(2, r.code, "{}", r.stderr);
    assert!(r.stderr.contains("abab7777-old-scans"), "{}", r.stderr);
    let r = wasl(d.dir.path(), "en", &["bin", "list", "nothing"]).await;
    assert_eq!(4, r.code, "{}", r.stderr);
}

/// A run that was skipped because no device was connected says so in the list, not only in JSON
/// (#194).
#[tokio::test(flavor = "multi_thread")]
async fn history_says_why_a_run_did_not_start() {
    let d = start();
    *d.fake.run_history.lock().unwrap() = vec![wasl_proto::RunRecord {
        id: "s1".into(),
        pair_id: WORK.into(),
        trigger: "manual".into(),
        status: RunStatus::Skipped,
        stats: Default::default(),
        message: Some(wasl_proto::NO_PEER.into()),
        words: None,
        error_kind: None,
        started_at: 1_790_000_000_000,
        ended_at: Some(1_790_000_000_001),
    }];
    let r = wasl(d.dir.path(), "en", &["history"]).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    let says = "None of the devices Work syncs with is connected now.";
    assert!(r.stdout.contains(says), "{}", r.stdout);
}

/// A service too old to share a folder with devices is found out before anything is made: no empty
/// Drive folder stays behind (#171).
#[tokio::test(flavor = "multi_thread")]
async fn an_older_service_is_asked_before_the_drive_folder_is_made() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Arc::new(Fake::default());
    let server = Server::bind(&Paths::at(dir.path()), fake.clone(), "test")
        .unwrap()
        .with_protocol_range(wasl_ipc::VersionRange { min: 1, max: 1 });
    tokio::spawn(server.serve());
    let folder = dir.path().join("Camera");
    std::fs::create_dir(&folder).unwrap();
    let args = [
        "pair",
        "add",
        folder.to_str().unwrap(),
        "Backups/Camera",
        "--with",
        "هاتفي",
    ];
    let args = [&args[..], &["--create-drive-folder"]].concat();
    let r = wasl(dir.path(), "en", &args).await;
    assert_ne!(0, r.code, "{}", r.stdout);
    assert!(r.stderr.contains("Update Wasl"), "{}", r.stderr);
    assert!(
        fake.resolved.lock().unwrap().is_empty(),
        "no Drive folder was made"
    );
    assert!(fake.created.lock().unwrap().is_none());
}

/// The names behind a note about two Drive items with one name, as the apps show them in its details
/// (#171).
#[tokio::test(flavor = "multi_thread")]
async fn a_previews_note_names_every_item_behind_details() {
    let d = start();
    let names: Vec<String> = (1..=7).map(|n| format!("Trip/photo {n}.jpg")).collect();
    let note = wasl_proto::plan_words::Note::about("note.same_name_on_drive", &names, "twins");
    *d.fake.preview_note.lock().unwrap() = Some(note.naming_all(&names));
    let args = ["pair", "preview", "Photos"];
    let r = wasl(d.dir.path(), "en", &args).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    assert!(!r.stdout.contains("photo 7.jpg"), "{}", r.stdout);
    let r = wasl(d.dir.path(), "en", &[&["--details"], &args[..]].concat()).await;
    assert_eq!(0, r.code, "{}", r.stderr);
    for name in &names {
        let listed = r.stdout.lines().any(|l| l.trim() == name);
        assert!(listed, "{name}: {}", r.stdout);
    }
}

/// A service that stops answering but keeps its pipe: what `daemon` commands see of a hung one.
struct Hangs;

#[async_trait::async_trait]
impl Handler for Hangs {
    async fn handle(&self, request: Request) -> Result<serde_json::Value, RemoteError> {
        if let Request::Shutdown = request {
            tokio::spawn(async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                // The service's one thread: nothing more is answered.
                std::thread::sleep(Duration::from_secs(60));
            });
        }
        ok(())
    }
}

/// [`Hangs`] on a thread of its own, hung from the start when `at_once`.
fn hung_service(home: &Path, at_once: bool) {
    let paths = Paths::at(home);
    let (bound, ready) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let server = Server::bind(&paths, Arc::new(Hangs), "test").unwrap();
            bound.send(()).unwrap();
            if at_once {
                std::thread::sleep(Duration::from_secs(60));
            }
            let _ = server.serve().await;
        });
    });
    ready.recv().unwrap();
}

/// A service that did not stop, and holds its pipe in silence, is not reported as stopped.
#[tokio::test(flavor = "multi_thread")]
async fn a_hung_service_is_not_reported_as_stopped() {
    let dir = tempfile::tempdir().unwrap();
    hung_service(dir.path(), false);
    let r = wasl(dir.path(), "en", &["daemon", "stop"]).await;
    assert_ne!(0, r.code, "{}", r.stdout);
}

/// Nor is a second one started beside it: the connection's failure is said.
#[tokio::test(flavor = "multi_thread")]
async fn start_does_not_start_a_second_service_beside_a_hung_one() {
    let dir = tempfile::tempdir().unwrap();
    hung_service(dir.path(), true);
    let r = wasl(dir.path(), "en", &["daemon", "start"]).await;
    assert_ne!(0, r.code, "{}", r.stdout);
    assert!(r.stderr.contains("Lost the connection to Wasl"), "{}", r.stderr);
}
