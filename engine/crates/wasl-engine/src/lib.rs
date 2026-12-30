//! The Wasl sync engine: runs pairs end to end on top of the planner, file access, the store and
//! the remote (SRS FR-E4). Platform apps call [`Engine`]; they never decide what to sync (FR-E3).

#![cfg_attr(not(test), deny(clippy::unwrap_used))]

#[cfg(feature = "ffi")]
uniffi::setup_scaffolding!();

mod actions;
mod agent;
mod apply;
mod beside_devices;
mod device_runs;
mod devices;
mod diagnostics;
mod drive_remote;
mod engine;
mod error;
mod executor;
#[cfg(any(test, feature = "test-support"))]
pub mod fault;
mod file_list;
mod journal;
mod look;
mod memory_remote;
mod missing;
mod on_demand;
mod oplog;
mod own_exports;
mod pair_lock;
pub mod plain_guard;
mod remote;
mod run_items;
mod same_name_folders;
mod status;
mod support;
mod syncthing;
mod undo;
mod vault_remote;
mod vault_v2_remote;

pub use actions::{
    ConflictChoice, ConflictDetails, ConflictSide, ConflictUndo, DeletionReview, FileVersions,
    PendingDeletion, RestoreFailure, RestoreResult, VersionEntry, VersionRef, VersionSource, review,
};
pub use agent::{
    AGENT_HISTORY_MS, AGENT_REVERT, ChangesetDetails, MAX_BEGIN_COPY, MAX_SAVED_FILE, RevertReport, actor_id,
};
pub use apply::{BIN_RETENTION_MS, CHANGED_SINCE_PLANNED, CHANGED_SINCE_PLANNED_MESSAGE, MAX_LOCAL_VERSIONS};
pub use device_runs::{DeviceRun, DeviceRuns, Discovery, Standing};
pub use devices::{
    DeviceService, DeviceSync, Holding, MAX_PULL_BYTES, MAX_PULL_ENTRIES, PullReport, ScanReport,
    TOMBSTONE_RETENTION_MS, held_deletions, same_names_note, settle_stop, shares_by_id,
};
pub use drive_remote::DriveRemote;
pub use engine::{
    ALREADY_RUNNING, CONDITIONS_MESSAGE, Engine, EngineConfig, Environment, GOOGLE_ANY_SIZE, Guarded,
    HOLD_MESSAGE, INTERNAL_SOURCE, IgnoreVerdict, Preview, PreviewGuard, PreviewWatch, RunOutcome,
    SIZE_LIMIT_LOCAL_ONLY, STALLED, STOPPED, Trigger, excluded_by_pair_settings, export_beside_note,
    export_here_note, google_skipped_note, local_only_note, same_title_note,
};
pub use error::{EngineError, FILE_GONE, NAME_REFUSED, Result};
pub use file_list::{FileAction, FileList, FileRow, MAX_LISTED_FILES, Pulled};
pub use journal::{JournalReport, MAX_CAPTURE, Version};
pub use memory_remote::{MemoryRemote, Op, ROOT_ID};
pub use on_demand::{DriveSource, RemoteSource, VaultV1Source, view_tree};
pub use oplog::{OPLOG_FORMAT_VERSION, OplogEntry, OplogOpEntry, OplogPage, rfc3339};
pub use pair_lock::{PairGuard, PairLocks};
pub use plain_guard::PlainGuard;
pub use remote::{
    ItemUpdate, Listing, Named, ProgressFn, Remote, RemoteInfo, Revision, UploadSpec, Whereabouts,
};
pub use support::{
    CancelToken, Clock, Phase, Progress, ProgressListener, SystemClock, look_if_back, stamp_utc,
};
pub use syncthing::syncthing_folder;
pub use undo::{
    KeepBy, SnapshotStats, UndoStore, WatchSnapshots, check_watch_root, hash_clones, snapshot_folder,
};
pub use vault_remote::{
    DIFFERENT_VAULT, DOCS_UNSUPPORTED, ManifestStatus, NEEDS_EMPTY_FOLDER, V1_NO_NEW_FOLDERS, VaultRemote,
    VaultSkips, ensure_manifest,
};
pub use vault_v2_remote::{
    CopyReport, SWEEP_GRACE, StateCheck, SweepReport, V2Skips, VAULT_IS_V1, VAULT_IS_V2, VAULT_ROLLED_BACK,
    VaultV2Remote, copy_vault, ensure_manifest_v2,
};
