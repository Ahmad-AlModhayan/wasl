//! `libwasl` for Android (and any UniFFI caller): one [`WaslEngine`] object with the operations of
//! SRS FR-E4, and the interfaces the platform implements (tokens, device state, SAF, progress).
//! No sync decision is made outside the engine (FR-E3).

#![cfg_attr(not(test), deny(clippy::unwrap_used))]

uniffi::setup_scaffolding!();

mod devices;
mod on_demand;
mod run_items;
mod saf;
mod status;
mod vaults;

pub use devices::{ConnectError, DeviceEvents, DeviceKeyStore, DevicesInit, InviteError, WaslDevices};
pub use on_demand::{
    CacheUsage, DEFAULT_CACHE_LIMIT, OnDemandFile, OnDemandOrigin, OnDemandReader, OnDemandRemotes,
    VaultItem, VaultLocks,
};
pub use run_items::words_in;
pub use saf::{SafBridge, SafEntry};
pub use status::StatusSink;
pub use vaults::{NewVault, vault_v2_create, vault_v2_unlock, vault_version};

use async_trait::async_trait;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use wasl_core::BaselineEntry;
use wasl_core::conditions::DeviceState;
use wasl_core::{PlanSummary, RunStatus};
use wasl_drive::{DriveClient, DriveClientConfig, DriveEndpoints, DriveError, DriveNodeCache, TokenProvider};
use wasl_engine::{
    ConflictChoice, ConflictDetails, ConflictUndo, DeletionReview, DriveRemote, Engine, EngineConfig,
    EngineError, Environment, FileVersions, Preview, Progress, Remote, RestoreResult, RunOutcome,
    SystemClock, Trigger, VersionRef,
};
use wasl_fs::{LocalFs, StdFs};
use wasl_proto::devices::{DeviceName, typed_name};
use wasl_proto::engine::SpeedLimits;
use wasl_proto::syncthing::SyncthingFolder;
use wasl_store::{
    BinEntry, BinSide, ConflictRecord, NewBinEntry, Pair, PairEvent, PairTotals, RunEvent, RunRecord,
    SharedStore, StorageMode, Store,
};

/// Errors crossing the boundary. Kotlin implementations return them too.
#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum WaslError {
    #[error("{detail}")]
    Auth { detail: String },
    #[error("{detail}")]
    Network { detail: String },
    #[error("{detail}")]
    Permission { detail: String },
    #[error("{detail}")]
    NotFound { detail: String },
    /// A vault is locked on this device.
    #[error("{detail}")]
    Locked { detail: String },
    #[error("{detail}")]
    Io { detail: String },
    #[error("{detail}")]
    Other { detail: String },
    /// The pair breaks a pair rule (overlaps another pair, in Wasl's own folders, around a view,
    /// no folder or Drive folder chosen), or the change is refused while the pair syncs or an
    /// agent's changes on it wait; `detail` says which, in English. Creating, editing and deleting
    /// a pair give the same refusals, in the same words, as the desktop. To show it in the
    /// person's language, with a stable key and the folders as values, call
    /// `create_pair_typed`, `update_pair_typed` or `delete_pair_typed` ([`PairRuleError`]).
    #[error("{detail}")]
    PairRule { detail: String },
}

/// Why [`WaslEngine::set_device_name`] didn't take the name.
// A uniffi error enum can't box a record, and the refusal is returned once per tap.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum DeviceNameError {
    /// Nothing in the name, or too much of it: the catalogue's entry, in the language asked for.
    #[error("{}", words.text)]
    Refused { words: wasl_proto::Rendered },
    /// Anything else, in English.
    #[error("{detail}")]
    Failed { detail: String },
}

impl From<WaslError> for DeviceNameError {
    fn from(e: WaslError) -> Self {
        DeviceNameError::Failed {
            detail: e.to_string(),
        }
    }
}

/// Why [`WaslEngine::preview_typed`] gave no preview.
// A uniffi error enum can't box a record, and the refusal is returned once per tap.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum PreviewError {
    /// The catalogue's entry in the language asked for. A `wait.*` key is something to wait for
    /// (look again later); a `refused.*` key stays until the person changes something.
    #[error("{}", words.text)]
    Refused { words: wasl_proto::Rendered },
    /// [`WaslEngine::cancel_preview`] stopped it.
    #[error("cancelled")]
    Cancelled,
    /// Anything else, in English.
    #[error("{detail}")]
    Failed { detail: String },
}

/// Why [`WaslEngine::create_pair_typed`], [`WaslEngine::update_pair_typed`] or
/// [`WaslEngine::delete_pair_typed`] didn't happen: the same refusals as `create_pair`,
/// `update_pair` and `delete_pair`, with a pair rule's words typed (wasl#61).
// A uniffi error enum can't box a record, and the refusal is returned once per tap.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum PairRuleError {
    /// A pair rule refused the change (a folder that overlaps another pair, is in Wasl's own
    /// folders or around a view, a sync running, an agent's changes waiting, no folder or Drive
    /// folder chosen). The catalogue's entry for it: a stable `key`, the folders in `values`, and
    /// the one plain sentence in the language asked for, the same words the desktop shows.
    #[error("{}", words.text)]
    Refused { words: wasl_proto::Rendered },
    /// Anything else, in English.
    #[error("{detail}")]
    Failed { detail: String },
}

impl From<EngineError> for WaslError {
    fn from(e: EngineError) -> Self {
        use wasl_core::ErrorKind::*;
        let message = e.to_string();
        match e.kind() {
            Auth => WaslError::Auth { detail: message },
            Network | RateLimit | Server => WaslError::Network { detail: message },
            Permission | FolderMissing => WaslError::Permission { detail: message },
            NotFound => WaslError::NotFound { detail: message },
            Locked => WaslError::Locked { detail: message },
            Io | Integrity | Quota => WaslError::Io { detail: message },
            Other => WaslError::Other { detail: message },
        }
    }
}

impl From<wasl_store::StoreError> for WaslError {
    fn from(e: wasl_store::StoreError) -> Self {
        WaslError::Io {
            detail: e.to_string(),
        }
    }
}

impl From<uniffi::UnexpectedUniFFICallbackError> for WaslError {
    fn from(e: uniffi::UnexpectedUniFFICallbackError) -> Self {
        WaslError::Other { detail: e.reason }
    }
}

/// OAuth access tokens; the platform owns sign-in (Play services on Android).
#[uniffi::export(with_foreign)]
pub trait TokenSource: Send + Sync {
    /// A valid access token for the account. Called from a background thread; may block.
    fn access_token(&self, account: String) -> Result<String, WaslError>;
    /// The token was rejected; the next call must fetch a fresh one.
    fn invalidate(&self, account: String);
}

/// What only the platform knows.
#[uniffi::export(with_foreign)]
pub trait Platform: Send + Sync {
    fn device_state(&self) -> DeviceState;
    /// The SAF bridge, for pairs in SAF mode. `None` where SAF does not exist.
    fn saf(&self) -> Option<Arc<dyn SafBridge>>;
    /// An unlocked vault: its manifest and keys. `None` when the vault is locked on this device.
    fn vault_access(&self, vault_id: String) -> Option<VaultAccess>;
}

/// What the engine needs to sync an encrypted pair. The keys come from the platform's keystore and
/// are never written by the engine.
#[derive(Clone, uniffi::Record)]
pub struct VaultAccess {
    /// The vault's `vault.json`.
    pub manifest_json: String,
    /// The key material: keyEnc || keyName, 64 bytes, for a v1 vault (docs/ENCRYPTION.md); the
    /// Argon2id output, 32 bytes, for a v2 vault (docs/ON_DEMAND.md §1.1).
    pub keys: Vec<u8>,
}

impl std::fmt::Debug for VaultAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("VaultAccess { .. }")
    }
}

/// Receives live progress; called often from background threads.
#[uniffi::export(with_foreign)]
pub trait ProgressSink: Send + Sync {
    fn on_progress(&self, progress: Progress);
}

/// Where the engine keeps its data.
#[derive(Debug, Clone, uniffi::Record)]
pub struct EngineInit {
    /// The SQLite database file.
    pub db_path: String,
    /// Recycle bin for pairs on a plain file system (one folder per pair inside).
    pub bin_dir: String,
    /// Staging for downloads into SAF pairs (the app's cache).
    pub staging_dir: String,
    pub device_name: String,
    /// Drive endpoints; `None` uses Google's. Tests point these at a mock server.
    pub drive_base_url: Option<String>,
    pub drive_upload_url: Option<String>,
}

/// A stopped plan waiting for the user (FR-F3).
#[derive(Debug, Clone, uniffi::Record)]
pub struct BlockedPlan {
    pub reason: String,
    pub summary: Option<PlanSummary>,
    pub created_at: i64,
    /// Which stop it is: sent back with the answer, it is for this stop only. `None` for one from before.
    #[uniffi(default = None)]
    pub stop_id: Option<String>,
}

struct TokenBridge(Arc<dyn TokenSource>);

#[async_trait]
impl TokenProvider for TokenBridge {
    async fn access_token(&self, account: &str) -> Result<String, DriveError> {
        let src = self.0.clone();
        let account = account.to_owned();
        let r = tokio::task::spawn_blocking(move || src.access_token(account))
            .await
            .map_err(|e| DriveError::Unknown(e.to_string()))?;
        r.map_err(|e| match e {
            WaslError::Auth { detail: message } => DriveError::Auth {
                message,
                user_action_required: true,
            },
            WaslError::Network { detail: message } => DriveError::Network(message),
            other => DriveError::Unknown(other.to_string()),
        })
    }

    async fn invalidate(&self, account: &str) {
        let src = self.0.clone();
        let account = account.to_owned();
        let _ = tokio::task::spawn_blocking(move || src.invalidate(account)).await;
    }
}

struct Env {
    store: SharedStore,
    platform: Arc<dyn Platform>,
    init: EngineInit,
    client: Arc<DriveClient>,
    cache: Arc<DriveNodeCache>,
    remotes: Mutex<HashMap<String, Arc<DriveRemote>>>,
}

impl Env {
    /// The account's plain Drive remote, one per account.
    fn drive_remote(&self, account: &str) -> Arc<DriveRemote> {
        let mut map = self.remotes.lock().unwrap_or_else(|p| p.into_inner());
        map.entry(account.to_owned())
            .or_insert_with(|| {
                Arc::new(DriveRemote {
                    account: account.to_owned(),
                    client: self.client.clone(),
                    cache: self.cache.clone(),
                    sessions: Arc::new(self.store.clone()),
                    flagged: Default::default(),
                })
            })
            .clone()
    }
}

/// What an on-demand reader of the app reads through: the engine's Drive, the platform's vault
/// keys, and the platform's cheap lock check when it gives one.
struct AppRemotes {
    env: Arc<Env>,
    locks: Option<Arc<dyn VaultLocks>>,
}

impl OnDemandRemotes for AppRemotes {
    fn remote(&self, account: &str) -> Result<Arc<dyn Remote>, WaslError> {
        Ok(self.env.drive_remote(account))
    }

    fn source(&self, account: &str) -> Result<Arc<dyn wasl_vfs::Source>, WaslError> {
        Ok(Arc::new(wasl_engine::DriveSource::new(
            self.env.client.clone(),
            account,
        )))
    }

    fn vault_access(&self, vault_id: &str) -> Option<VaultAccess> {
        self.env.platform.vault_access(vault_id.to_owned())
    }

    fn vault_unlocked(&self, vault_id: &str) -> bool {
        match &self.locks {
            Some(l) => l.is_unlocked(vault_id.to_owned()),
            None => self.vault_access(vault_id).is_some(),
        }
    }
}

impl Environment for Env {
    fn bin_root(&self) -> Option<PathBuf> {
        Some(PathBuf::from(&self.init.bin_dir))
    }

    fn local_fs(&self, pair: &Pair) -> wasl_engine::Result<Arc<dyn LocalFs>> {
        let bin = PathBuf::from(&self.init.bin_dir).join(&pair.id);
        match pair.storage_mode {
            StorageMode::Files => Ok(Arc::new(StdFs::new(&pair.local_root, bin))),
            StorageMode::Saf => {
                let bridge = self.platform.saf().ok_or_else(|| {
                    EngineError::Permission("This device has no Storage Access Framework".into())
                })?;
                Ok(Arc::new(saf::SafFs::new(
                    bridge,
                    pair.local_root.clone(),
                    PathBuf::from(&self.init.staging_dir).join(&pair.id),
                )))
            }
        }
    }

    fn remote(&self, pair: &Pair) -> wasl_engine::Result<Arc<dyn Remote>> {
        let account = pair
            .account_id
            .clone()
            .ok_or_else(|| EngineError::NotFound("This pair has no Google account".into()))?;
        let r = self.drive_remote(&account);
        let Some(vault_id) = &pair.vault_id else {
            // A plain pair never syncs a vault's folder, as on the computer (E2E 2026-10).
            let tmp = PathBuf::from(&self.init.staging_dir).join("plain").join(&pair.id);
            return Ok(Arc::new(wasl_engine::PlainGuard::new(r, tmp, pair.clone())));
        };
        let access = self.platform.vault_access(vault_id.clone()).ok_or_else(|| {
            EngineError::Locked("The vault is locked on this device. Unlock it to sync this pair.".into())
        })?;
        let tmp = PathBuf::from(&self.init.staging_dir).join("vault").join(&pair.id);
        let unusable =
            |e: &dyn std::fmt::Display| EngineError::Locked(format!("The vault's keys are unusable: {e}"));
        let invalid = |e: &dyn std::fmt::Display| {
            EngineError::Integrity(format!("The vault's manifest is invalid: {e}"))
        };
        if vaults::vault_version(access.manifest_json.clone()) == Some(2) {
            let ikm: [u8; 32] = access
                .keys
                .as_slice()
                .try_into()
                .map_err(|_| unusable(&"a v2 vault keeps 32 bytes"))?;
            let keys = wasl_crypto::v2::VaultKeysV2::from_ikm(&ikm);
            let manifest = wasl_crypto::v2::vault_json::VaultManifestV2::parse(&access.manifest_json)
                .map_err(|e| invalid(&e))?;
            return Ok(Arc::new(
                wasl_engine::VaultV2Remote::new(r, Arc::new(keys), tmp)
                    .with_manifest(manifest)
                    .with_store(self.store.clone(), pair.id.clone()),
            ));
        }
        let keys = wasl_crypto::VaultKeys::from_master(&access.keys).map_err(|e| unusable(&e))?;
        let manifest = wasl_crypto::VaultManifest::parse(&access.manifest_json).map_err(|e| invalid(&e))?;
        Ok(Arc::new(
            wasl_engine::VaultRemote::new(r, Arc::new(keys), tmp).with_manifest(manifest),
        ))
    }

    fn device_state(&self) -> DeviceState {
        self.platform.device_state()
    }
}

/// The engine, as Android sees it.
#[derive(uniffi::Object)]
pub struct WaslEngine {
    engine: Engine,
    env: Arc<Env>,
    /// The pair rules, shared with the desktop (ADR-0001).
    pairs: wasl_pairs::Pairs,
    bin_dir: PathBuf,
    /// On-demand readers by cache folder: one per folder, shared by every caller.
    readers: Mutex<HashMap<PathBuf, Arc<OnDemandReader>>>,
    /// The device group this phone is in while it takes part, so statuses name the devices.
    devices: Mutex<Option<Weak<wasl_devices::Devices>>>,
    /// Who watches folder statuses ([`StatusSink`]).
    watch: Arc<status::StatusWatch>,
}

/// One run of Drive Sync's history with its events, for the import (FR-K2).
#[derive(Debug, Clone, uniffi::Record)]
pub struct ImportedRun {
    pub run: RunRecord,
    pub events: Vec<RunEvent>,
}

/// What an import call wrote; rows already there are not counted.
#[derive(Debug, Clone, Default, PartialEq, Eq, uniffi::Record)]
pub struct ImportCounts {
    pub baseline: u32,
    pub runs: u32,
    pub conflicts: u32,
}

/// An id used as a folder name: one plain path component.
fn safe_id(id: &str) -> Result<(), WaslError> {
    let ok = !id.is_empty()
        && id != "."
        && id != ".."
        && !id
            .chars()
            .any(|c| matches!(c, '/' | '\\' | ':') || c.is_control())
        && id.len() <= 128;
    if ok {
        Ok(())
    } else {
        Err(WaslError::Permission {
            detail: format!("{id:?} is not a valid pair id"),
        })
    }
}

fn io(e: std::io::Error) -> WaslError {
    WaslError::Io {
        detail: e.to_string(),
    }
}

fn other(e: impl std::fmt::Display) -> WaslError {
    WaslError::Other {
        detail: e.to_string(),
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl WaslEngine {
    /// Opens (and migrates) the database and closes runs a killed process left open.
    #[uniffi::constructor]
    pub fn new(
        init: EngineInit,
        tokens: Arc<dyn TokenSource>,
        platform: Arc<dyn Platform>,
        progress: Option<Arc<dyn ProgressSink>>,
    ) -> Result<Arc<WaslEngine>, WaslError> {
        // Beside the database, in the app's private folder; before the database is opened, so a
        // start that fails leaves a line.
        let log = std::path::Path::new(&init.db_path)
            .parent()
            .map(|dir| wasl_store::Log::in_dir(dir.join("logs")));
        if let Some(log) = &log {
            static PANICS: std::sync::Once = std::sync::Once::new();
            PANICS.call_once(|| log.record_panics());
            log.started("phone");
        }
        let store = SharedStore::new(Store::open(&init.db_path).inspect_err(|_| {
            if let Some(log) = &log {
                log.event("error.open_database", &[]);
            }
        })?);
        if let Some(log) = log {
            store.lock().set_log(log);
        }
        let bin_dir = PathBuf::from(&init.bin_dir);
        let defaults = DriveEndpoints::default();
        let endpoints = DriveEndpoints {
            base: init.drive_base_url.clone().unwrap_or(defaults.base),
            upload: init.drive_upload_url.clone().unwrap_or(defaults.upload),
        };
        let client = if init.drive_base_url.is_some() {
            DriveClient::with_http(
                DriveClient::http_client_builder().build().map_err(other)?,
                Arc::new(TokenBridge(tokens)),
                DriveClientConfig {
                    endpoints,
                    ..DriveClientConfig::default()
                },
            )
        } else {
            DriveClient::new(Arc::new(TokenBridge(tokens))).map_err(other)?
        };
        let limits = {
            let s = store.lock();
            (s.upload_limiter(), s.download_limiter())
        };
        let client = Arc::new(client.with_limiters(limits.0, limits.1));
        let cache = Arc::new(DriveNodeCache::new(client.clone(), Arc::new(store.clone())));
        let env = Arc::new(Env {
            store: store.clone(),
            platform,
            init: init.clone(),
            client,
            cache,
            remotes: Mutex::new(HashMap::new()),
        });
        // A run's progress also moves its folder's status (syncing), so it wakes the status watch.
        let watch = Arc::new(status::StatusWatch::default());
        let w = watch.clone();
        let listener: Option<wasl_engine::ProgressListener> = Some(Arc::new(move |p: &Progress| {
            if let Some(sink) = &progress {
                sink.on_progress(p.clone());
            }
            w.poke();
        }));
        let engine = Engine::new(
            store,
            env.clone(),
            Arc::new(SystemClock),
            EngineConfig {
                device_name: init.device_name,
                ..EngineConfig::default()
            },
            listener,
        );
        engine.recover()?;
        // The phone's own data: the database, the bin and the staging folder (the database's
        // folder is the app's private one, which a picked folder can't be).
        let pairs = wasl_pairs::Pairs::new(
            engine.store().clone(),
            Arc::new(PhonePairs {
                own: vec![
                    PathBuf::from(&init.db_path),
                    bin_dir.clone(),
                    PathBuf::from(&init.staging_dir),
                ],
            }),
        );
        let this = Arc::new(WaslEngine {
            engine,
            env,
            pairs,
            bin_dir,
            readers: Mutex::new(HashMap::new()),
            devices: Mutex::new(None),
            watch,
        });
        this.watch.bind(&this);
        Ok(this)
    }

    // ---------------------------------------------------------------- files on demand

    /// The on-demand reader keeping its cache in `cache_dir` (docs/ON_DEMAND.md §2.2): byte ranges
    /// of Drive and vault files through one bounded block cache. Asking again for the same folder
    /// returns the same reader, with `limit` applied. `locks` answers, before every vault read,
    /// whether the vault is still unlocked without unwrapping its keys; without it the reader asks
    /// the platform for the vault's keys each time.
    pub fn on_demand(
        &self,
        cache_dir: String,
        limit: u64,
        locks: Option<Arc<dyn VaultLocks>>,
    ) -> Result<Arc<OnDemandReader>, WaslError> {
        let dir = PathBuf::from(cache_dir);
        let mut readers = self.readers.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(r) = readers.get(&dir) {
            r.set_limit(limit);
            return Ok(r.clone());
        }
        let remotes = Arc::new(AppRemotes {
            env: self.env.clone(),
            locks,
        });
        let reader = OnDemandReader::open(&dir, limit, remotes)?;
        readers.insert(dir, reader.clone());
        Ok(reader)
    }

    // ---------------------------------------------------------------- import from Drive Sync 1.1

    /// Writes a pair's state from Drive Sync 1.1 (FR-K2, docs/MIGRATION.md): its baseline, history
    /// and open conflicts, so its first run in Wasl is incremental. A pair that already has a
    /// baseline keeps it, and runs and conflicts already there are skipped: importing twice changes
    /// nothing.
    pub fn import_pair_state(
        &self,
        pair_id: String,
        baseline: Vec<BaselineEntry>,
        runs: Vec<ImportedRun>,
        conflicts: Vec<ConflictRecord>,
    ) -> Result<ImportCounts, WaslError> {
        let mut s = self.engine.store().lock();
        if s.get_pair(&pair_id)?.is_none() {
            return Err(WaslError::NotFound {
                detail: format!("No pair {pair_id}"),
            });
        }
        safe_id(&pair_id)?;
        let mut counts = ImportCounts::default();
        if s.baseline_file_count(&pair_id)? == 0 && s.load_baseline(&pair_id)?.is_empty() {
            s.put_baselines(&pair_id, &baseline)?;
            counts.baseline = u32::try_from(baseline.len()).unwrap_or(u32::MAX);
        }
        s.unlogged(|s| -> Result<(), WaslError> {
            for r in runs.iter().filter(|r| r.run.pair_id == pair_id) {
                if s.run(&r.run.id)?.is_some() {
                    continue;
                }
                let run = &r.run;
                s.start_run(&run.id, &pair_id, &run.trigger, run.started_at)?;
                // A run Drive Sync never finished ended when the app stopped; it cannot resume here.
                let status = if run.status == RunStatus::Running {
                    RunStatus::Failed
                } else {
                    run.status
                };
                s.finish_run_with_kind(
                    &run.id,
                    status,
                    &run.stats,
                    run.message.as_deref(),
                    run.error_kind,
                    run.ended_at.unwrap_or(run.started_at),
                )?;
                s.append_events(&run.id, &r.events)?;
                counts.runs += 1;
            }
            Ok(())
        })?;
        for c in conflicts.iter().filter(|c| c.pair_id == pair_id && !c.resolved) {
            if s.conflict(&c.id)?.is_none() {
                s.add_conflict(c)?;
                counts.conflicts += 1;
            }
        }
        Ok(counts)
    }

    /// Puts one of Drive Sync's bin entries into Wasl's bin. A phone-side entry needs `source`, the
    /// file from the export, which moves into the pair's bin folder (the location is made here; the
    /// entry's own is ignored). A Drive-side entry points at Drive's bin and needs no file.
    /// Returns false when the entry was imported before.
    pub fn import_bin_entry(&self, entry: NewBinEntry, source: Option<String>) -> Result<bool, WaslError> {
        let s = self.engine.store().lock();
        if s.bin_entry(&entry.id)?.is_some() {
            return Ok(false);
        }
        // The file comes from outside the app: its ids name folders, so they must be plain names.
        let pair = s.get_pair(&entry.pair_id)?.ok_or_else(|| WaslError::NotFound {
            detail: format!("No pair {}", entry.pair_id),
        })?;
        safe_id(&pair.id)?;
        if entry.side == BinSide::Drive && entry.account_id != pair.account_id {
            return Err(WaslError::Permission {
                detail: "A Drive bin entry belongs to its pair's account".into(),
            });
        }
        let mut entry = entry;
        if entry.side == BinSide::Local {
            if pair.storage_mode == StorageMode::Saf {
                return Err(WaslError::Io {
                    detail: "Drive Sync bins hold phone-folder files only".into(),
                });
            }
            let source = source.ok_or_else(|| WaslError::NotFound {
                detail: format!("The export has no file for {}", entry.key),
            })?;
            let name: String = entry
                .key
                .rsplit('/')
                .next()
                .unwrap_or("file")
                .chars()
                .filter(|c| !matches!(c, '/' | '\\' | '\0'))
                .collect();
            let name = if name.is_empty() { "file" } else { &name };
            let location = wasl_fs::own_name(&format!("{}_import_{name}", entry.deleted_at), "");
            let dir = self.bin_dir.join(&pair.id);
            std::fs::create_dir_all(&dir).map_err(io)?;
            let target = dir.join(&location);
            // The export sits in the app's cache, usually another volume: copy, then remove.
            if std::fs::rename(&source, &target).is_err() {
                std::fs::copy(&source, &target).map_err(io)?;
                let _ = std::fs::remove_file(&source);
            }
            entry.location = location;
        } else {
            entry.location = String::new();
        }
        s.add_to_bin(&entry)?;
        Ok(true)
    }

    /// The engine's version, for Diagnostics.
    pub fn version(&self) -> String {
        env!("CARGO_PKG_VERSION").to_owned()
    }

    // ---------------------------------------------------------------- pairs

    pub fn pairs(&self) -> Result<Vec<Pair>, WaslError> {
        Ok(self.engine.store().lock().list_pairs()?)
    }

    /// Removed pairs that may still have files in the bin: where those came from and go back to.
    pub fn removed_pairs(&self) -> Result<Vec<Pair>, WaslError> {
        Ok(self.engine.store().lock().removed_pairs()?)
    }

    pub fn pair(&self, id: String) -> Result<Option<Pair>, WaslError> {
        Ok(self.engine.store().lock().get_pair(&id)?)
    }

    /// Records a new pair through the pair rules (ADR-0001): checked like on the desktop and held
    /// for its first preview. A broken rule is [`WaslError::PairRule`].
    pub fn create_pair(&self, pair: Pair) -> Result<(), WaslError> {
        let made = right_away(self.pairs.create(pair))?.map(|_| ()).map_err(pair_err);
        self.touched();
        made
    }

    /// [`WaslEngine::create_pair`] with a refusal by a pair rule typed: its key, its values (the
    /// folders) and its words in `lang` ([`PairRuleError::Refused`]). Added beside `create_pair`
    /// so existing app code keeps working.
    // A uniffi error enum can't box a record, and the refusal is returned once per tap.
    #[allow(clippy::result_large_err)]
    pub fn create_pair_typed(&self, pair: Pair, lang: wasl_proto::Lang) -> Result<(), PairRuleError> {
        let made = right_away(self.pairs.create(pair))
            .map_err(failed)?
            .map(|_| ())
            .map_err(|e| pair_rule_err(e, lang));
        self.touched();
        made
    }

    /// Saves the pair's options through the pair rules, as the desktop does (`Pairs::update`,
    /// ADR-0001): a pair that would break a rule is refused as [`WaslError::PairRule`] with the
    /// same words as creating it. Its status stays the engine's. Another folder, Drive folder or
    /// vault starts the pair over and holds it for its preview, and is refused while the pair
    /// syncs or an agent's changes on it wait (#94, #134).
    pub fn update_pair(&self, pair: Pair) -> Result<(), WaslError> {
        let saved = right_away(self.pairs.update(&self.engine, pair))?
            .map(|_| ())
            .map_err(pair_err);
        self.folder_saved();
        saved
    }

    /// Removes the pair through the pair rules, as the desktop does: refused while an agent's
    /// changes on it wait ([`WaslError::PairRule`]). A running sync is stopped once it is gone.
    pub fn delete_pair(&self, id: String) -> Result<(), WaslError> {
        let gone = self.pairs.delete(&self.engine, &id).map_err(pair_err);
        self.touched();
        gone
    }

    /// [`WaslEngine::update_pair`] with a refusal by a pair rule typed, as
    /// [`WaslEngine::create_pair_typed`] does.
    // A uniffi error enum can't box a record, and the refusal is returned once per tap.
    #[allow(clippy::result_large_err)]
    pub fn update_pair_typed(&self, pair: Pair, lang: wasl_proto::Lang) -> Result<(), PairRuleError> {
        let saved = right_away(self.pairs.update(&self.engine, pair))
            .map_err(failed)?
            .map(|_| ())
            .map_err(|e| pair_rule_err(e, lang));
        self.folder_saved();
        saved
    }

    /// [`WaslEngine::delete_pair`] with a refusal by a pair rule typed, as
    /// [`WaslEngine::create_pair_typed`] does.
    // A uniffi error enum can't box a record, and the refusal is returned once per tap.
    #[allow(clippy::result_large_err)]
    pub fn delete_pair_typed(&self, id: String, lang: wasl_proto::Lang) -> Result<(), PairRuleError> {
        let gone = self
            .pairs
            .delete(&self.engine, &id)
            .map_err(|e| pair_rule_err(e, lang));
        self.touched();
        gone
    }

    pub fn set_paused(&self, id: String, paused: bool, reason: Option<String>) -> Result<(), WaslError> {
        let set = self
            .engine
            .store()
            .lock()
            .set_paused(&id, paused, reason.as_deref());
        self.touched();
        Ok(set?)
    }

    /// Records why a pair did not run (its conditions), in the user's language, for its card. The
    /// rest of its status stays.
    pub fn record_skip(&self, id: String, reason: String) -> Result<(), WaslError> {
        let s = self.engine.store().lock();
        if let Some(p) = s.get_pair(&id)? {
            let mut st = p.status;
            st.last_status = Some(RunStatus::Skipped);
            st.last_error = Some(reason);
            s.set_pair_status(&id, &st)?;
        }
        Ok(())
    }

    pub fn set_account_email(&self, account: String, email: String) -> Result<(), WaslError> {
        let set = self.engine.store().lock().set_account_email(&account, &email);
        self.touched();
        Ok(set?)
    }

    // ---------------------------------------------------------------- running

    /// Whether a folder is one Syncthing kept in step, and what its rules become in a pair, with
    /// the reasons for what isn't carried over in `lang`. `root` is a path (`Files`) or a tree URI
    /// (`Saf`). Changes nothing.
    pub fn syncthing_folder(
        &self,
        root: String,
        storage_mode: StorageMode,
        lang: wasl_proto::Lang,
    ) -> Result<SyncthingFolder, WaslError> {
        let mut folder = Pair::new("syncthing", "", &root);
        folder.storage_mode = storage_mode;
        let fs = self.env.local_fs(&folder)?;
        Ok(wasl_engine::syncthing_folder(fs.as_ref(), lang)?)
    }

    /// The dry run (FR-F1): against Drive, or against the connected devices for a pair that syncs
    /// only with them. Dropping the call (leaving the preview screen) stops its work.
    pub async fn preview(&self, id: String) -> Result<Preview, WaslError> {
        let devices = self.devices();
        let preview = self.pairs.preview(&self.engine, devices.as_deref(), &id).await;
        self.touched();
        Ok(preview?)
    }

    /// Adds Google Drive to a pair that syncs with devices only: `drive` names the account and a
    /// folder on its Drive that exists (one the app has just made, for a new one). The pair's share,
    /// devices, options and what it knows of the other devices' files stay, and it goes on syncing
    /// with them; the Drive side waits for the usual first preview ([`PairStatus::drive_waits`]),
    /// which `run_pair` with [`Trigger::Preview`] starts. Returns the pair as saved. A refusal
    /// changes nothing and is worded as in [`WaslEngine::create_pair_typed`].
    // A uniffi error enum can't box a record, and the refusal is returned once per tap.
    #[allow(clippy::result_large_err)]
    pub async fn add_drive(
        &self,
        id: String,
        drive: DriveSide,
        lang: wasl_proto::Lang,
    ) -> Result<Pair, PairRuleError> {
        let added = self
            .pairs
            .add_drive(&self.engine, &id, drive.into())
            .await
            .map_err(|e| pair_rule_err(e, lang));
        self.touched();
        added
    }

    /// Whether Drive can be added to the pair now, whatever folder is chosen: asked before making a
    /// new Drive folder for it, so a refusal leaves none behind.
    #[allow(clippy::result_large_err)]
    pub fn can_add_drive(&self, id: String, lang: wasl_proto::Lang) -> Result<(), PairRuleError> {
        self.pairs
            .can_add_drive(&self.engine, &id)
            .map(|_| ())
            .map_err(|e| pair_rule_err(e, lang))
    }

    /// As [`WaslEngine::can_add_drive`], for a new Drive folder to be made in the folder `parent`
    /// names: also refused when that is another pair's Drive folder or inside one. Asks Drive where
    /// the folders are; makes and saves nothing.
    #[allow(clippy::result_large_err)]
    pub async fn can_add_drive_in(
        &self,
        id: String,
        parent: DriveSide,
        lang: wasl_proto::Lang,
    ) -> Result<(), PairRuleError> {
        self.pairs
            .can_add_drive_in(&self.engine, &id, &parent.into())
            .await
            .map_err(|e| pair_rule_err(e, lang))
    }

    /// [`WaslEngine::preview`] in `lang`, saying why there is no preview as a catalogue entry.
    #[allow(clippy::result_large_err)]
    pub async fn preview_typed(&self, id: String, lang: wasl_proto::Lang) -> Result<Preview, PreviewError> {
        let devices = self.devices();
        let preview = self.pairs.preview(&self.engine, devices.as_deref(), &id).await;
        self.touched();
        preview.map(|p| p.in_lang(lang)).map_err(|e| match e {
            EngineError::Said { key, values } => PreviewError::Refused {
                words: wasl_proto::words::render(key, &values, lang, None, &[], &mut |_| {}),
            },
            EngineError::Cancelled => PreviewError::Cancelled,
            e => PreviewError::Failed {
                detail: e.to_string(),
            },
        })
    }

    /// Live progress of a pair's preview: its step and the files checked so far. Not a run, so
    /// it never appears in [`ProgressSink`].
    pub fn preview_progress(&self, id: String) -> Option<Progress> {
        self.engine.preview_progress(&id)
    }

    /// Stops a pair's preview; the preview call then fails as cancelled.
    pub fn cancel_preview(&self, id: String) {
        self.engine.cancel_preview(&id);
    }

    pub async fn sync(&self, id: String, trigger: Trigger) -> RunOutcome {
        let outcome = self.engine.sync(&id, trigger).await;
        self.touched();
        outcome
    }

    /// Runs the pair once across its route, as the desktop does (`wasl_pairs::Pairs::run`): through
    /// Drive, with the devices this phone is connected to while a `WaslDevices` is open, or both,
    /// as one result. Replaces `sync`, then `WaslDevices::sync_pair`, then merging the two.
    pub async fn run_pair(&self, id: String, trigger: Trigger) -> PairRun {
        let devices = self.devices();
        if trigger == Trigger::Preview && self.pairs.start_waits(&self.engine, &id) {
            self.touched();
        }
        let run = self
            .pairs
            .run(&self.engine, devices.as_deref(), &id, trigger)
            .await;
        self.touched();
        run.into()
    }

    /// Runs every enabled pair in turn; returns each outcome.
    pub async fn sync_all(&self, trigger: Trigger) -> Result<Vec<RunOutcome>, WaslError> {
        let ids: Vec<String> = self
            .engine
            .store()
            .lock()
            .list_pairs()?
            .into_iter()
            .filter(|p| p.enabled)
            .map(|p| p.id)
            .collect();
        let mut out = Vec::new();
        for id in ids {
            out.push(self.engine.sync(&id, trigger).await);
            self.touched();
        }
        Ok(out)
    }

    pub fn cancel(&self, id: String) {
        self.engine.cancel(&id);
        self.poke_status();
    }

    pub fn cancel_all(&self) {
        self.engine.cancel_all();
        self.poke_status();
    }

    pub fn is_running(&self, id: String) -> bool {
        self.engine.is_syncing(&id)
    }

    pub fn progress(&self, id: String) -> Option<Progress> {
        self.engine.progress(&id)
    }

    /// The user approved a stopped plan, or started from the preview. `stop_id`: which stop they saw. If it
    /// is another one by now, nothing is approved and the error is `refused.stop_changed`.
    #[uniffi::method(default(stop_id = None))]
    pub fn approve_once(&self, id: String, stop_id: Option<String>) -> Result<(), WaslError> {
        let set = self.engine.approve_stop(&id, stop_id.as_deref());
        self.touched();
        Ok(set?)
    }

    pub fn blocked_plan(&self, id: String) -> Result<Option<BlockedPlan>, WaslError> {
        let s = self.engine.store().lock();
        let stop_id = s.shown_id(&id)?;
        Ok(s.blocked_plan(&id)?
            .map(|(reason, json, created_at)| BlockedPlan {
                reason,
                summary: serde_json::from_str(&json).ok(),
                created_at,
                stop_id,
            }))
    }

    // ---------------------------------------------------------------- history, bin, conflicts

    /// The latest runs, newest first. A partial or failed one says how it ended in
    /// [`RunRecord::words`], in English; `words_in` gives them in another language.
    pub fn runs(&self, pair_id: Option<String>, limit: u32) -> Result<Vec<RunRecord>, WaslError> {
        Ok(self
            .engine
            .run_history(pair_id.as_deref(), limit, false, wasl_proto::Lang::En)?)
    }

    /// [`WaslEngine::runs`] without the checks that changed nothing; the limit counts the rest.
    pub fn notable_runs(&self, pair_id: Option<String>, limit: u32) -> Result<Vec<RunRecord>, WaslError> {
        Ok(self
            .engine
            .run_history(pair_id.as_deref(), limit, true, wasl_proto::Lang::En)?)
    }

    /// A run's log; the lines Wasl has words for carry them as [`WaslEngine::runs`] does.
    pub fn run_events(&self, run_id: String) -> Result<Vec<RunEvent>, WaslError> {
        Ok(self.engine.run_log(&run_id, wasl_proto::Lang::En)?)
    }

    /// Deletes history older than `before` (epoch ms; FR-B6 keeps 90 days).
    pub fn prune_runs(&self, before: i64) -> Result<u32, WaslError> {
        Ok(self.engine.store().lock().prune_runs(before)? as u32)
    }

    pub fn bin_entries(&self, pair_id: Option<String>) -> Result<Vec<BinEntry>, WaslError> {
        Ok(self.engine.store().lock().bin_entries(pair_id.as_deref())?)
    }

    pub fn bin_versions(&self, pair_id: String, key: String) -> Result<Vec<BinEntry>, WaslError> {
        Ok(self.engine.store().lock().bin_versions(&pair_id, &key)?)
    }

    // ---------------------------------------------------------------- actions after a run

    /// Everything a stopped plan would delete ("Review deletions").
    pub async fn deletion_review(&self, pair_id: String) -> Result<DeletionReview, WaslError> {
        let devices = self.devices();
        let review = self
            .pairs
            .deletion_review(&self.engine, devices.as_deref(), &pair_id);
        Ok(review.await?)
    }

    /// Brings everything a stopped plan would delete back to the side that lost it: files are copied, and
    /// Google files come out of Drive's bin. The copy of a Google file that can't come back is an ordinary
    /// file from then on and syncs like one; the restore's run names it. Returns how many files are back.
    /// `stop_id` as for [`WaslEngine::approve_once`].
    #[uniffi::method(default(stop_id = None))]
    pub async fn restore_deletions(
        &self,
        pair_id: String,
        stop_id: Option<String>,
    ) -> Result<u32, WaslError> {
        let devices = self.devices();
        let restored = self
            .pairs
            .restore_deletions(&self.engine, devices.as_deref(), &pair_id, stop_id.as_deref())
            .await;
        self.touched();
        Ok(restored?)
    }

    pub async fn conflict_details(&self, conflict_id: String) -> Result<Option<ConflictDetails>, WaslError> {
        Ok(self.engine.conflict_details(&conflict_id).await?)
    }

    pub async fn resolve_conflict(
        &self,
        conflict_id: String,
        choice: ConflictChoice,
    ) -> Result<ConflictUndo, WaslError> {
        let undo = self.engine.resolve_conflict(&conflict_id, choice).await;
        self.touched();
        Ok(undo?)
    }

    pub async fn undo_conflict(&self, undo: ConflictUndo) -> Result<(), WaslError> {
        let undone = self.engine.undo_conflict(&undo).await;
        self.touched();
        Ok(undone?)
    }

    pub async fn file_versions(&self, pair_id: String, key: String) -> Result<FileVersions, WaslError> {
        Ok(self.engine.file_versions(&pair_id, &key).await?)
    }

    pub async fn restore_version(
        &self,
        pair_id: String,
        key: String,
        version: VersionRef,
    ) -> Result<(), WaslError> {
        Ok(self.engine.restore_version(&pair_id, &key, &version).await?)
    }

    /// Returns the copy's local path, relative to the pair.
    pub async fn save_version_copy(
        &self,
        pair_id: String,
        key: String,
        version: VersionRef,
        at: i64,
    ) -> Result<String, WaslError> {
        Ok(self
            .engine
            .save_version_copy(&pair_id, &key, &version, at)
            .await?)
    }

    pub async fn keep_revision(
        &self,
        pair_id: String,
        key: String,
        revision_id: String,
        keep: bool,
    ) -> Result<(), WaslError> {
        Ok(self
            .engine
            .keep_revision(&pair_id, &key, &revision_id, keep)
            .await?)
    }

    pub async fn restore_bin_entries(&self, ids: Vec<String>) -> Result<RestoreResult, WaslError> {
        Ok(self.engine.restore_bin_entries(&ids).await?)
    }

    pub async fn undo_bin_restore(&self, restored: Vec<BinEntry>) -> Result<(), WaslError> {
        Ok(self.engine.undo_bin_restore(&restored).await?)
    }

    /// Irreversible.
    pub async fn delete_bin_forever(&self, ids: Vec<String>) -> Result<u32, WaslError> {
        Ok(self.engine.delete_bin_forever(&ids).await?)
    }

    /// Irreversible.
    pub async fn empty_bin(&self) -> Result<u32, WaslError> {
        Ok(self.engine.empty_bin().await?)
    }

    /// Irreversible. [`WaslEngine::empty_bin`] only while the bin holds the items `shown` (by id)
    /// and no other: how many were deleted, or none, with nothing deleted, when it changed since.
    pub async fn empty_bin_shown(&self, shown: Vec<String>) -> Result<Option<u32>, WaslError> {
        let expected = u32::try_from(shown.len()).unwrap_or(u32::MAX);
        Ok(self
            .engine
            .empty_bin_expecting(expected, Some(&shown))
            .await?
            .ok())
    }

    pub async fn restore_from_bin(&self, entry_id: String) -> Result<(), WaslError> {
        Ok(self.engine.restore_from_bin(&entry_id).await?)
    }

    pub async fn purge_expired_bin(&self) -> Result<u32, WaslError> {
        Ok(self.engine.purge_expired_bin().await? as u32)
    }

    pub fn open_conflicts(&self, pair_id: Option<String>) -> Result<Vec<ConflictRecord>, WaslError> {
        Ok(self.engine.store().lock().open_conflicts(pair_id.as_deref())?)
    }

    // ---------------------------------------------------------------- screens

    /// The user's own decisions about a pair: approve the next run once, hold it for the preview,
    /// or clear a stop. `None` leaves a flag as it is.
    pub fn set_pair_flags(
        &self,
        id: String,
        approve_once: Option<bool>,
        pending_approval: Option<bool>,
        hold_for_preview: Option<bool>,
    ) -> Result<(), WaslError> {
        {
            let s = self.engine.store().lock();
            if let Some(p) = s.get_pair(&id)? {
                let mut st = p.status;
                if let Some(v) = approve_once {
                    st.approve_once = v;
                }
                if let Some(v) = pending_approval {
                    st.pending_approval = v;
                }
                if let Some(v) = hold_for_preview {
                    st.hold_for_preview = v;
                }
                s.set_pair_status(&id, &st)?;
            }
        }
        self.touched();
        Ok(())
    }

    /// Forgets a stopped plan (the user dealt with it another way).
    pub fn clear_blocked_plan(&self, id: String) -> Result<(), WaslError> {
        self.set_pair_flags(id.clone(), Some(false), Some(false), None)?;
        let gone = self.engine.store().lock().delete_blocked_plan(&id);
        self.touched();
        Ok(gone?)
    }

    pub fn baseline(&self, pair_id: String) -> Result<Vec<BaselineEntry>, WaslError> {
        Ok(self
            .engine
            .store()
            .lock()
            .load_baseline(&pair_id)?
            .into_values()
            .collect())
    }

    pub fn run(&self, run_id: String) -> Result<Option<RunRecord>, WaslError> {
        Ok(self.engine.run_record(&run_id, wasl_proto::Lang::En)?)
    }

    pub fn bin_entry(&self, id: String) -> Result<Option<BinEntry>, WaslError> {
        Ok(self.engine.store().lock().bin_entry(&id)?)
    }

    pub fn pair_totals(&self) -> Result<Vec<PairTotals>, WaslError> {
        Ok(self.engine.store().lock().pair_totals()?)
    }

    pub fn baseline_file_count(&self, pair_id: String) -> Result<u64, WaslError> {
        let s = self.engine.store().lock();
        // A folder that syncs only with devices has no Drive baseline: its files are in the index.
        Ok(match s.baseline_file_count(&pair_id)? {
            0 => s.index_totals(&pair_id)?.map_or(0, |(files, _)| files),
            files => files,
        })
    }

    /// The bytes of the folder's files as last synced, with Drive or with devices; `None` before that.
    pub fn folder_bytes(&self, pair_id: String) -> Result<Option<u64>, WaslError> {
        Ok(self.engine.store().lock().folder_bytes(&pair_id)?)
    }

    pub fn baseline_entry(&self, pair_id: String, key: String) -> Result<Option<BaselineEntry>, WaslError> {
        Ok(self.engine.store().lock().baseline_entry(&pair_id, &key)?)
    }

    pub fn baseline_by_local_rel(
        &self,
        pair_id: String,
        local_rel: String,
    ) -> Result<Option<BaselineEntry>, WaslError> {
        Ok(self
            .engine
            .store()
            .lock()
            .baseline_by_local_rel(&pair_id, &local_rel)?)
    }

    /// Events newest first; for one pair or all, problems only or all, since a time or ever.
    pub fn events(
        &self,
        pair_id: Option<String>,
        problems_only: bool,
        since: Option<i64>,
        limit: u32,
    ) -> Result<Vec<PairEvent>, WaslError> {
        Ok(self
            .engine
            .store()
            .lock()
            .events(pair_id.as_deref(), problems_only, since, limit)?)
    }

    pub fn uploads_of(&self, pair_id: String, key: String, limit: u32) -> Result<Vec<PairEvent>, WaslError> {
        Ok(self.engine.store().lock().uploads_of(&pair_id, &key, limit)?)
    }

    pub fn runs_since(&self, since: i64) -> Result<Vec<RunRecord>, WaslError> {
        Ok(self.engine.store().lock().runs_since(since)?)
    }

    pub fn bin_total_size(&self) -> Result<u64, WaslError> {
        Ok(self.engine.store().lock().bin_total_size()?)
    }

    pub fn bin_entries_before(&self, before: i64) -> Result<Vec<BinEntry>, WaslError> {
        Ok(self.engine.store().lock().bin_entries_before(before)?)
    }

    pub fn conflict(&self, id: String) -> Result<Option<ConflictRecord>, WaslError> {
        Ok(self.engine.store().lock().conflict(&id)?)
    }

    pub fn unresolve_conflict(&self, id: String) -> Result<(), WaslError> {
        let set = self.engine.store().lock().unresolve_conflict(&id);
        self.touched();
        Ok(set?)
    }

    pub fn account_auth_error(&self, account: String) -> Result<Option<String>, WaslError> {
        Ok(self.engine.store().lock().account_auth_error(&account)?)
    }

    // ---------------------------------------------------------------- settings

    pub fn setting(&self, key: String) -> Result<Option<String>, WaslError> {
        Ok(self.engine.store().lock().setting(&key)?)
    }

    pub fn set_setting(&self, key: String, value: String) -> Result<(), WaslError> {
        // The device name keeps its own rules, whichever way it is set.
        if key == wasl_devices::NAME_SETTING {
            let named = self.set_device_name(value, wasl_proto::Lang::En);
            return named.map(drop).map_err(|e| WaslError::Other {
                detail: e.to_string(),
            });
        }
        Ok(self.engine.store().lock().set_setting(&key, &value)?)
    }

    /// The speed limits, in bytes a second; 0 for none.
    pub fn speed_limits(&self) -> SpeedLimits {
        self.engine.store().lock().speed_limits()
    }

    /// Sets both, for transfers already running too, and answers what now holds: a limit below the
    /// lowest there is is raised to it.
    pub fn set_speed_limits(&self, limits: SpeedLimits) -> Result<SpeedLimits, WaslError> {
        let store = self.engine.store().lock();
        store.set_speed_limits(limits)?;
        Ok(store.speed_limits())
    }

    // ---------------------------------------------------------------- this phone's name

    /// The name this phone goes by, with device sync on or off.
    pub fn device_name(&self) -> Result<DeviceName, WaslError> {
        let chosen = self
            .engine
            .store()
            .lock()
            .setting(wasl_devices::NAME_SETTING)?
            .is_some();
        let name = self.engine.device_name()?;
        Ok(DeviceName { name, chosen })
    }

    /// Chooses that name; devices already paired learn it. A name with nothing in it, or too
    /// long, is refused in `lang` ([`DeviceNameError::Refused`]).
    // A uniffi error enum can't box a record, and the refusal is returned once per tap.
    #[allow(clippy::result_large_err)]
    pub fn set_device_name(
        &self,
        name: String,
        lang: wasl_proto::Lang,
    ) -> Result<DeviceName, DeviceNameError> {
        let name = typed_name(&name).map_err(|refused| {
            let words =
                wasl_proto::words::render(refused.key(), &Default::default(), lang, None, &[], &mut |_| {});
            DeviceNameError::Refused { words }
        })?;
        self.engine
            .store()
            .lock()
            .set_setting(wasl_devices::NAME_SETTING, &name)
            .map_err(WaslError::from)?;
        if let Some(devices) = self.devices() {
            devices.name_changed();
        }
        Ok(self.device_name()?)
    }
}

/// How a pair's run ended across its route ([`WaslEngine::run_pair`]).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct PairRun {
    /// The one result the person sees: Drive's for a pair that syncs with both, partial when Drive
    /// succeeded and the devices part didn't, with both messages in English.
    pub outcome: RunOutcome,
    /// What each part said, apart, so the app can word them in the person's language.
    pub drive_message: Option<String>,
    pub devices_message: Option<String>,
    /// How the Drive part ended; `None` when this run had none.
    #[uniffi(default = None)]
    pub drive: Option<RunOutcome>,
    /// How the devices part ended, whatever the Drive part did; `None` when this run had none.
    #[uniffi(default = None)]
    pub devices: Option<RunOutcome>,
    /// The pair syncs only with devices and this phone takes no part in device sync now: it waits.
    pub waits_for_devices: bool,
}

impl From<wasl_pairs::PairRun> for PairRun {
    fn from(r: wasl_pairs::PairRun) -> PairRun {
        PairRun {
            outcome: r.outcome,
            drive_message: r.drive_message,
            devices_message: r.devices_message,
            drive: r.drive,
            devices: r.devices,
            waits_for_devices: r.waits_for_devices,
        }
    }
}

/// True when the outcome means "nothing to worry about" (a skip or success), for notifications.
#[uniffi::export]
pub fn outcome_is_quiet(outcome: &RunOutcome) -> bool {
    matches!(outcome.status, RunStatus::Success | RunStatus::Skipped)
}

/// True when a device run synced nothing because no device that has the pair was connected
/// (`wasl_devices::NO_PEER`), so the app can word it in the person's language.
#[uniffi::export]
pub fn outcome_has_no_peer(outcome: &RunOutcome) -> bool {
    // Nor will one be there for a device that was removed: its folders' statuses say that.
    let nobody = [
        wasl_devices::NO_PEER,
        wasl_proto::DEVICE_REMOVED,
        wasl_proto::DEVICE_REMOVED_ADD,
    ];
    outcome.status == RunStatus::Skipped && outcome.message.as_deref().is_some_and(|m| nobody.contains(&m))
}

/// The phone's side of the pair rules: where it keeps its own data. Vaults are linked by the app
/// before it saves a pair (moving into the module with ticket #38), so linking leaves it as is.
struct PhonePairs {
    own: Vec<PathBuf>,
}

impl wasl_pairs::PairsEnv for PhonePairs {
    fn own_dirs(&self) -> Vec<PathBuf> {
        self.own.clone()
    }
}

/// The Drive side to give a pair ([`WaslEngine::add_drive`]).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct DriveSide {
    pub account_id: String,
    pub folder_id: String,
    /// The shared drive the folder is in, if any.
    pub drive_id: Option<String>,
    /// The folder's path on Drive, e.g. `My Drive/Photos`.
    pub remote_path: String,
    /// The vault the folder is, when it is one, as in a new pair.
    pub vault_id: Option<String>,
}

impl From<DriveSide> for wasl_pairs::DriveSide {
    fn from(d: DriveSide) -> Self {
        wasl_pairs::DriveSide {
            account_id: d.account_id,
            folder_id: d.folder_id,
            drive_id: d.drive_id,
            remote_path: d.remote_path,
            vault_id: d.vault_id,
        }
    }
}

fn pair_err(e: wasl_pairs::PairError) -> WaslError {
    match e {
        wasl_pairs::PairError::Rule(p) => WaslError::PairRule {
            detail: p.to_string(),
        },
        wasl_pairs::PairError::Vault(e) => WaslError::Other {
            detail: e.to_string(),
        },
        wasl_pairs::PairError::Refused(detail) => WaslError::PairRule { detail },
        wasl_pairs::PairError::Engine(e) => e.into(),
        wasl_pairs::PairError::Store(e) => e.into(),
    }
}

/// A pair operation's error with a broken rule typed and worded in `lang`; any other failure
/// keeps the words and kind `create_pair` gives it, as English.
fn pair_rule_err(e: wasl_pairs::PairError, lang: wasl_proto::Lang) -> PairRuleError {
    match e.words(lang) {
        Some(words) => PairRuleError::Refused { words },
        None => failed(pair_err(e)),
    }
}

fn failed(e: WaslError) -> PairRuleError {
    PairRuleError::Failed {
        detail: e.to_string(),
    }
}

/// The result of a future that finishes without waiting, as the phone's pair operations do (its
/// [`PhonePairs`] links no vault, and the store answers at once). The binding's functions stay
/// plain calls for the app; one that would wait is an error, not a hang.
fn right_away<F: std::future::Future>(f: F) -> Result<F::Output, WaslError> {
    let mut f = std::pin::pin!(f);
    match f
        .as_mut()
        .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
    {
        std::task::Poll::Ready(out) => Ok(out),
        std::task::Poll::Pending => Err(WaslError::Other {
            detail: "The pair couldn't be saved right away. Try again.".into(),
        }),
    }
}
