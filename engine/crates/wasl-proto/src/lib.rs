//! Public wire DTOs, protocol constants, and schema rules for Wasl.

#![cfg_attr(not(test), deny(clippy::unwrap_used))]
#![forbid(unsafe_code)]

#[cfg(feature = "ffi")]
uniffi::setup_scaffolding!();

pub mod conditions;
pub mod devices;
pub mod engine;
pub mod model;
pub mod oplog;
pub mod plan_words;
pub mod presets;
pub mod retry;
pub mod run;
pub mod run_items;
pub mod status;
pub mod store;
pub mod syncthing;
pub mod words;

pub use conditions::{Blocker, Conditions, DeviceState, blocker};
pub use devices::{
    DeviceInfo, DeviceKind, DeviceNeedsUpdate, DevicePort, DeviceWasReset, DevicesInfo, LinkPath, OfferInfo,
    OfferStatus, PairSharing, PairingStage, PairingStatus, ResetSide, UpdateSide,
};
pub use engine::{
    AGENT_REVERT, ALREADY_RUNNING, ChangesetDetails, ConflictChoice, ConflictDetails, ConflictSide,
    ConflictUndo, DEVICE_REMOVED, DEVICE_REMOVED_ADD, DeletionReview, FileVersions, HOLD_MESSAGE,
    INTERRUPTED, JournalReport, NO_PEER, PendingDeletion, Phase, Preview, Progress, RestoreFailure,
    RestoreResult, RevertReport, RunOutcome, SAVING_MESSAGE, STALLED, STOPPED, Trigger, Version,
    VersionEntry, VersionRef, VersionSource,
};
pub use model::{
    Action, BaselineEntry, BlockKind, BlockSide, ConflictPolicy, DocsFormat, FindBy, LocalEntry, PlanInput,
    PlanSummary, Reach, RemoteEntry, Route, SyncMode, SyncPlan,
};
pub use oplog::{
    Decision, ImportOp, NewChangeset, NewOp, OPLOG_FORMAT_VERSION, OPLOG_HISTORY_MS, OpOutcome,
    OplogChangeset, OplogEntry, OplogError, OplogFilter, OplogKey, OplogListed, OplogOp, OplogOpEntry,
    OplogPage, OplogStatus, check_actor, check_device, check_entity_uri, check_move, check_op, check_outcome,
    file_uri, file_uri_parts, folder_uri, format_rfc3339_utc, inverse_op, move_allowed, outcome_allowed,
    revert_result,
};
pub use plan_words::{Note, PlanReason, ReasonWords, exports_replaced_note, logged_note};
pub use presets::{PRESET_IDS, is_valid_preset_id};
pub use retry::{RetryInfo, RetryPolicy};
pub use run::{ErrorKind, RunStatus};
pub use run_items::{RunItem, fix_words, run_items};
pub use status::{
    CANT_REACH_AFTER_MS, DeviceFacts, DevicePresence, DeviceStatus, Facts, FolderCounts, FolderPeer,
    FolderState, FolderStatus, LastRun, OtherWay, OverallState, OverallStatus, WaitReason, device_status,
    folder_status, overall_status, removed_this_device, with_held_there, with_no_device,
    with_not_started_there, with_not_there, with_other_way, with_peers, with_removal, with_route,
    with_what_they_have,
};
pub use store::{
    AgentEntry, BinEntry, BinSide, Changeset, ChangesetStatus, ConflictRecord, DEFAULT_WATCH_IGNORES,
    EarlierVersion, EntryKind, EventLevel, JournalEntry, ManifestRow, NewBinEntry, NextMeta, Pair,
    PairStatus, RunEvent, RunRecord, RunStats, SavedCopy, SnapshotOrigin, SnapshotRow, StatKey, StorageMode,
    View, Watch, WatchGap,
};
pub use words::{Fix, Lang, Rendered, SignInCause, Values};

/// Bytes as B, KB, MB, GB or TB, counting in 1000 as the apps do, with one decimal from KB up.
pub fn size_text(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1000 {
        return format!("{bytes} B");
    }
    let mut v = bytes as f64 / 1000.0;
    let mut unit = 0;
    // 999.95 would be written as "1000.0".
    while v >= 999.95 && unit + 1 < UNITS.len() {
        v /= 1000.0;
        unit += 1;
    }
    format!("{v:.1} {}", UNITS[unit])
}
