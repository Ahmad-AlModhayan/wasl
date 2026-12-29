//! The messages. One request gets one response with the same `id`; events arrive on connections
//! that subscribed, between responses, with no id.

use serde::{Deserialize, Serialize};
use wasl_proto::{
    BinEntry, ConflictChoice, ConflictUndo, DeviceStatus, FindBy, FolderStatus, Lang, OplogStatus,
    OverallState, OverallStatus, Pair, Progress, RunOutcome, SignInCause, Trigger, VersionRef,
};
pub use wasl_proto::{
    DeviceInfo, DeviceKind, DevicePort, DevicesInfo, LinkPath, OfferInfo, OfferStatus, PairSharing,
    PairingStage, PairingStatus, View,
};

/// The most changesets one [`Request::OplogList`] answer holds, and its `limit` when a request
/// leaves it out.
pub const OPLOG_LIST_MAX: u32 = 1000;

fn oplog_list_max() -> u32 {
    OPLOG_LIST_MAX
}

/// The newest protocol version this build speaks. Bumped when a message changes meaning, or a
/// request is added that a client must not send to an older daemon; a client and a daemon talk at
/// the highest version both support (see [`VersionRange`]).
///
/// [`Request::since`] says which requests came with which version.
pub const PROTOCOL_VERSION: u32 = 2;
/// The oldest protocol version this build still speaks.
pub const MIN_PROTOCOL_VERSION: u32 = 1;

/// The lowest and highest protocol version one side supports (both inclusive).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VersionRange {
    pub min: u32,
    pub max: u32,
}

/// Which side of a refused connection needs an update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Behind {
    /// This side speaks only versions older than the other side's.
    This,
    /// The other side speaks only versions older than this side's.
    Peer,
}

impl VersionRange {
    /// The versions this build speaks.
    pub const CURRENT: VersionRange = VersionRange {
        min: MIN_PROTOCOL_VERSION,
        max: PROTOCOL_VERSION,
    };

    /// The highest version both ranges contain, if any.
    pub fn highest_common(self, other: VersionRange) -> Option<u32> {
        let top = self.max.min(other.max);
        (top >= self.min.max(other.min)).then_some(top)
    }

    /// For ranges with nothing in common: who is behind.
    pub fn behind(self, other: VersionRange) -> Behind {
        if self.max < other.min {
            Behind::This
        } else {
            Behind::Peer
        }
    }
}

/// A pair as a client saves it whole: on the wire the same object as [`Pair`]. An app from before
/// `find_by` leaves that field out, and so says nothing about it. (Every other field is required, or
/// has "as stored" as its empty value.)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WholePair {
    pair: Pair,
    knows_find_by: bool,
}

impl WholePair {
    /// The pair to save over `stored`: what the client said nothing about is as stored.
    pub fn over(self, stored: Option<&Pair>) -> Pair {
        let mut pair = self.pair;
        if let Some(stored) = stored.filter(|_| !self.knows_find_by) {
            pair.find_by = stored.find_by.clone();
        }
        pair
    }

    pub fn id(&self) -> &str {
        &self.pair.id
    }
}

impl From<Pair> for WholePair {
    fn from(pair: Pair) -> Self {
        Self {
            pair,
            knows_find_by: true,
        }
    }
}

impl Serialize for WholePair {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.pair.serialize(s)
    }
}

impl<'de> Deserialize<'de> for WholePair {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let fields = serde_json::Value::deserialize(d)?;
        let knows_find_by = fields.get("find_by").is_some();
        let pair = serde_json::from_value(fields).map_err(serde::de::Error::custom)?;
        Ok(Self { pair, knows_find_by })
    }
}

/// The catalogue's entry for a daemon too old for what a client asks: the daemon answers a request it
/// can't read with it, and the client reads it as [`crate::ClientError::NeedsUpdate`].
pub(crate) const DAEMON_BEHIND: &str = "daemon.daemon_needs_update";

/// Settings a daemon of protocol 1 stores and never reads.
const SETTINGS_SINCE_2: [&str; 5] = [
    "bin_retention_days",
    "local_versions_kept",
    "speed_limit_up",
    "speed_limit_down",
    "device_port",
];

impl Request {
    /// The protocol version a daemon must speak to do what this request asks. A daemon of version 1
    /// stops reading its connection at a request it can't read, and drops a field it doesn't know
    /// without a word, so a client never sends it either ([`crate::ClientError::NeedsUpdate`]).
    ///
    /// Every request is named here on purpose: a new one doesn't compile without its version. A
    /// field added to an old request counts when leaving it out would do something else than the
    /// person asked for.
    pub fn since(&self) -> u32 {
        match self {
            Request::PatchPair { .. }
            | Request::AddDrive { .. }
            | Request::PreviewProgress { .. }
            | Request::CancelPreview { .. }
            | Request::EmptyBinExpecting { .. }
            | Request::SuggestedFolders
            | Request::SyncthingFolder { .. }
            | Request::SpeedLimits
            | Request::SetSpeedLimits { .. }
            | Request::DeviceName
            | Request::SetDeviceName { .. }
            | Request::DevicePort { .. }
            | Request::SetDevicePort { .. }
            | Request::LookForDevices
            | Request::SharePairWith { .. }
            | Request::Diagnostics => 2,
            // Saved without them, the devices would meet another way than chosen, or files the rules
            // leave out would sync.
            Request::CreatePair { pair, .. } => pair_since(pair),
            Request::UpdatePair { pair, .. } => pair_since(&pair.pair),
            // The code would be opened to every way.
            Request::InviteDevice { find_by } if !find_by.is_automatic() => 2,
            Request::SetSetting { key, .. } if SETTINGS_SINCE_2.contains(&key.as_str()) => 2,
            Request::Status { .. }
            | Request::Pairs
            | Request::Pair { .. }
            | Request::DeletePair { .. }
            | Request::SetPaused { .. }
            | Request::Preview { .. }
            | Request::Sync { .. }
            | Request::SyncAll { .. }
            | Request::Cancel { .. }
            | Request::ApproveOnce { .. }
            | Request::BlockedPlan { .. }
            | Request::ClearBlockedPlan { .. }
            | Request::Runs { .. }
            | Request::RunEvents { .. }
            | Request::RunItems { .. }
            | Request::OpenConflicts { .. }
            | Request::ConflictDetails { .. }
            | Request::ResolveConflict { .. }
            | Request::UndoConflict { .. }
            | Request::DeletionReview { .. }
            | Request::RestoreDeletions { .. }
            | Request::FileVersions { .. }
            | Request::RestoreVersion { .. }
            | Request::BinEntries { .. }
            | Request::RestoreBin { .. }
            | Request::UndoBinRestore { .. }
            | Request::DeleteBinForever { .. }
            | Request::EmptyBin
            | Request::IgnoreExplain { .. }
            | Request::Accounts
            | Request::AddAccount
            | Request::RemoveAccount { .. }
            | Request::DriveFolders { .. }
            | Request::ResolveDrivePath { .. }
            | Request::Devices
            | Request::RemoveDevice { .. }
            | Request::ConnectDevice { .. }
            | Request::SharePair { .. }
            | Request::ShareCode { .. }
            | Request::UnsharePair { .. }
            | Request::Sharing { .. }
            | Request::ShareWith { .. }
            | Request::Offers
            | Request::DeclineOffer { .. }
            | Request::AcceptOffer { .. }
            | Request::KeepDevice { .. }
            | Request::InviteDevice { .. }
            | Request::JoinDevice { .. }
            | Request::PairingStatus
            | Request::ConfirmPairing { .. }
            | Request::CancelPairing
            | Request::Views
            | Request::AddView { .. }
            | Request::RemoveView { .. }
            | Request::SetViewEnabled { .. }
            | Request::SetViewCacheLimit { .. }
            | Request::RefreshView { .. }
            | Request::PinPath { .. }
            | Request::UnpinPath { .. }
            | Request::ProviderItem { .. }
            | Request::ProviderList { .. }
            | Request::ProviderChanges { .. }
            | Request::ProviderFetch { .. }
            | Request::Vaults
            | Request::CreateVault { .. }
            | Request::UnlockVaultFolder { .. }
            | Request::UnlockVault { .. }
            | Request::UpgradeVault { .. }
            | Request::LockVault { .. }
            | Request::AgentBegin { .. }
            | Request::AgentSave { .. }
            | Request::AgentEnd { .. }
            | Request::AgentChangesets { .. }
            | Request::AgentChangeset { .. }
            | Request::AgentJournal { .. }
            | Request::AgentDiff { .. }
            | Request::AgentAccept { .. }
            | Request::AgentRevert { .. }
            | Request::AgentWatch { .. }
            | Request::AgentUnwatch { .. }
            | Request::AgentWatches
            | Request::AgentWatchIgnores { .. }
            | Request::OplogList { .. }
            | Request::OplogShow { .. }
            | Request::Setting { .. }
            | Request::SetSetting { .. }
            | Request::Subscribe { .. }
            | Request::Shutdown => 1,
        }
    }
}

/// [`Request::since`] of saving this pair whole.
fn pair_since(pair: &Pair) -> u32 {
    let rules = pair.ordered_rules.as_ref().is_some_and(|r| !r.is_empty());
    if rules || !pair.find_by.is_automatic() {
        2
    } else {
        1
    }
}

/// What a client asks. Results are typed per request (see `Client`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    /// The daemon at a glance: version, accounts, pairs with their state and live progress. With a
    /// `lang` the folder statuses and the overall status carry their words in that language
    /// (English without one); the keys and values are the same in every language.
    Status {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lang: Option<Lang>,
    },
    Pairs,
    Pair {
        id: String,
    },
    /// With a `lang`, a refusal by a pair rule carries its words in that language
    /// ([`RemoteError::pair_rule`]); English without one. The key and values are the same in
    /// every language.
    CreatePair {
        pair: Pair,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lang: Option<Lang>,
    },
    /// As [`Request::CreatePair`] for the `lang`. A field the client leaves out because it doesn't
    /// know it stays as stored ([`WholePair`]).
    UpdatePair {
        pair: WholePair,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lang: Option<Lang>,
    },
    /// Saves only the fields of a pair that `changes` names: an object of [`Pair`] fields with
    /// their new values (`null` clears an optional one; `conditions` is replaced whole, and so are
    /// `ordered_rules`, which an empty list clears; an older daemon keeps them on `null`). What it doesn't name stays as stored,
    /// but for the `ordered_rules` of a pair that moves to another folder ([`Pair`]). `id`, `status`, `created_at` and unknown names are refused.
    /// The pair rules and the `lang` are as for [`Request::UpdatePair`].
    PatchPair {
        id: String,
        changes: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lang: Option<Lang>,
    },
    /// Adds Google Drive to a pair that syncs with devices only. Its share, devices, options and
    /// what it knows of the other devices' files stay, and it goes on syncing with them; the Drive
    /// side waits for the usual first preview (`drive_waits` and `hold_for_preview` in the pair's
    /// status), started like a new pair's. The Drive folder is `folder_id` (with `drive_id` for one
    /// in a shared drive), or, without it, the one at `remote_path`, made on the way with `create`
    /// as [`Request::ResolveDrivePath`] does, once nothing about the pair itself is in the way.
    /// Answers with the pair. A refusal changes nothing; the `lang` is as for
    /// [`Request::CreatePair`].
    AddDrive {
        id: String,
        account: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        folder_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        drive_id: Option<String>,
        /// The folder's path on Drive, e.g. "My Drive/Photos".
        remote_path: String,
        #[serde(default)]
        create: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lang: Option<Lang>,
    },
    /// As [`Request::CreatePair`] for the `lang`.
    DeletePair {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lang: Option<Lang>,
    },
    SetPaused {
        id: String,
        paused: bool,
        reason: Option<String>,
    },
    Preview {
        id: String,
    },
    /// The step of the pair's preview while it is made, and the files read so far: a [`Progress`],
    /// or null when none is being made. It is not a run.
    PreviewProgress {
        id: String,
    },
    /// Stops the pair's preview; its [`Request::Preview`] then fails as cancelled.
    CancelPreview {
        id: String,
    },
    Sync {
        id: String,
        trigger: Trigger,
    },
    SyncAll {
        trigger: Trigger,
    },
    Cancel {
        id: String,
    },
    ApproveOnce {
        id: String,
        /// Which stop the person saw (`stop_id` of the review or the stopped plan). If it is another one
        /// by now, nothing is done and the answer is `refused.stop_changed`. Without it, the answer is for
        /// the stop there is.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stop_id: Option<String>,
    },
    BlockedPlan {
        id: String,
    },
    ClearBlockedPlan {
        id: String,
    },
    Runs {
        pair_id: Option<String>,
        limit: u32,
        /// Leave out the checks that changed nothing: runs the person did not start (their
        /// trigger is not `manual`, `preview` or `restore`) that ended as success or skipped with
        /// `uploaded`, `downloaded`, `exported`, `deleted_local`, `deleted_remote`, `conflicts`,
        /// `errors`, `renamed`, `folders` and `changed_here` all zero. The limit counts what is
        /// left. A daemon from before this answers with every run.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        notable: bool,
    },
    /// A run's log, in order: for a sync between devices also each file it changed, up to a limit
    /// ([`wasl_proto::RunStats::files_unlisted`] says how many more).
    RunEvents {
        run_id: String,
    },
    /// The files a run left out or could not sync, worded in `lang` (English without one): each
    /// with its key, values and fix, and what to do about it. The reply is a list of
    /// [`wasl_proto::RunItem`], empty for a run that left nothing out.
    RunItems {
        run_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lang: Option<Lang>,
    },
    OpenConflicts {
        pair_id: Option<String>,
    },
    ConflictDetails {
        id: String,
    },
    ResolveConflict {
        id: String,
        choice: ConflictChoice,
    },
    UndoConflict {
        undo: ConflictUndo,
    },
    DeletionReview {
        pair_id: String,
    },
    RestoreDeletions {
        pair_id: String,
        /// Which stop the person saw (`stop_id` of the review or the stopped plan). If it is another one
        /// by now, nothing is done and the answer is `refused.stop_changed`. Without it, the answer is for
        /// the stop there is.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stop_id: Option<String>,
    },
    FileVersions {
        pair_id: String,
        key: String,
    },
    RestoreVersion {
        pair_id: String,
        key: String,
        version: VersionRef,
    },
    BinEntries {
        pair_id: Option<String>,
    },
    RestoreBin {
        ids: Vec<String>,
    },
    UndoBinRestore {
        restored: Vec<BinEntry>,
    },
    DeleteBinForever {
        ids: Vec<String>,
    },
    EmptyBin,
    /// [`Request::EmptyBin`] only while the bin holds the `expected` number of items, the ones
    /// the person was shown; otherwise refused (`refused.bin_changed`, with the number it holds)
    /// and nothing is deleted. A request of its own, so a daemon that doesn't know it deletes
    /// nothing rather than emptying blind.
    EmptyBinExpecting {
        expected: u32,
        /// The ids of the items shown ([`BinEntry`]'s), all of them: one in the bin that isn't
        /// named refuses the request as a wrong count does. None from an app that sends the
        /// count alone, and a daemon from before this reads only the count.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        shown: Option<Vec<String>>,
    },
    /// The person's own folders a new synced folder could take now, as a list of
    /// [`SuggestedFolder`]: those that exist and break no pair rule.
    SuggestedFolders,
    /// Why a path in a pair is ignored or not (FR-A3 `wasl ignore --explain`).
    IgnoreExplain {
        pair_id: String,
        path: String,
    },
    /// Whether a folder on this computer is one Syncthing kept in step, and what its rules become
    /// in a pair ([`wasl_proto::syncthing::SyncthingFolder`]). Changes nothing.
    SyncthingFolder {
        folder: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lang: Option<Lang>,
    },
    Accounts,
    /// Starts Google sign-in in the browser; the result arrives as `Event::AccountAdded` or
    /// `Event::AccountFailed`. Returns the URL in case the browser could not be opened.
    AddAccount,
    RemoveAccount {
        id: String,
    },
    /// Drive folders under `parent_id` ("root" for My Drive), for choosing a pair's folder.
    DriveFolders {
        account: String,
        parent_id: String,
    },
    /// A Drive folder from a path like "My Drive/Photos/2026", created when `create` is set.
    ResolveDrivePath {
        account: String,
        path: String,
        create: bool,
    },
    /// This computer as a device and the devices in its group.
    Devices,
    /// The speed limits on sending and receiving ([`wasl_proto::engine::SpeedLimits`]).
    SpeedLimits,
    /// Sets both, for transfers already running too. Answers like [`Request::SpeedLimits`], with
    /// what now holds.
    SetSpeedLimits {
        limits: wasl_proto::engine::SpeedLimits,
    },
    /// The name this computer goes by ([`wasl_proto::devices::DeviceName`]), with device sync on
    /// or off.
    DeviceName,
    /// Chooses that name; devices already paired learn it. Answers like [`Request::DeviceName`].
    /// A name with nothing in it, or too long, is refused in the request's language.
    SetDeviceName {
        name: String,
    },
    /// The port this computer listens on for its other devices ([`DevicePort`]).
    DevicePort {
        lang: Lang,
    },
    /// Chooses that port from the daemon's next start (`None`: the usual one). Answers like
    /// [`Request::DevicePort`].
    SetDevicePort {
        port: Option<u16>,
        lang: Lang,
    },
    /// Removes a device from the group: its key is never trusted again.
    RemoveDevice {
        id: String,
    },
    /// Looks for the devices that are not connected now: an app was opened. One that stays away is
    /// otherwise looked for less and less often.
    LookForDevices,
    /// Connects to a group member at a typed address (`host:port`), where discovery cannot.
    ConnectDevice {
        address: String,
    },
    /// Shares a pair with the group's devices under a new share code, or under `share`, the code
    /// another device made for the same folder. Returns the code.
    SharePair {
        id: String,
        share: Option<String>,
    },
    /// The pair's share code, if it is shared with devices.
    ShareCode {
        id: String,
    },
    /// Stops syncing a pair with devices.
    UnsharePair {
        id: String,
    },
    /// Who a shared pair is served to: a [`PairSharing`], or null when it isn't shared.
    Sharing {
        id: String,
    },
    /// Sets who a shared pair is served to (docs/INTRODUCTIONS.md §3.2): every device known here
    /// (`all`), and the `devices` named (`WASL-…`), each of which is offered the pair. Replaces the
    /// list; a device left off it is refused at its next request.
    ShareWith {
        id: String,
        #[serde(default)]
        all: bool,
        #[serde(default)]
        devices: Vec<String>,
    },
    /// Shares a pair and says with whom, like `SharePair` and then `ShareWith` but in one step
    /// (docs/INTRODUCTIONS.md §3.2): a device that isn't chosen never sees it, and the connected
    /// devices are told at once. `share` is as for `SharePair`; without it a pair shared already
    /// keeps its code and only its devices change. With `all` false and no `devices` it is shared,
    /// with no device yet. Returns the share code.
    SharePairWith {
        id: String,
        #[serde(default)]
        share: Option<String>,
        #[serde(default)]
        all: bool,
        #[serde(default)]
        devices: Vec<String>,
    },
    /// The folders the group's devices offer this computer ([`OfferInfo`], each sender apart).
    Offers,
    /// Hides `from`'s offer of `share` on this computer.
    DeclineOffer {
        share: String,
        from: String,
    },
    /// Accepts `from`'s offer of `share` on the folder `local_root` (a full path). A pair already
    /// on that folder joins the offer: Devices is added to its route, and it keeps its name and
    /// options. Otherwise a new pair synced with devices is made there, named `name` or the offered
    /// name. Either way the pair is shared with `from` only and waits for its preview. Returns the
    /// [`Pair`]. Refused when a pair here already syncs that share.
    AcceptOffer {
        share: String,
        from: String,
        local_root: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// The language a refusal by a pair rule is worded in ([`RemoteError::pair_rule`]);
        /// English without one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lang: Option<Lang>,
    },
    /// Keeps a device another device added (docs/INTRODUCTIONS.md §3.1): it is known on this
    /// computer and gets the folders shared with all devices.
    KeepDevice {
        id: String,
    },
    /// Opens a pairing code for a new device to join this computer's group.
    InviteDevice {
        /// How that device is to reach this one: `automatic` (also when absent, as an older app
        /// asks), `home_network`, `tailscale` or a typed address.
        #[serde(default, skip_serializing_if = "FindBy::is_automatic")]
        find_by: FindBy,
    },
    /// Joins the device whose code was scanned or pasted.
    JoinDevice {
        code: String,
        /// Where to look for a typed code (`ip:port`) when discovery is blocked on this network.
        #[serde(default)]
        addresses: Vec<String>,
    },
    /// Where the open pairing stands (also after `Event::Changed`).
    PairingStatus,
    /// The person here says the four words match (`accept`), or not.
    ConfirmPairing {
        accept: bool,
    },
    CancelPairing,
    /// Read-only on-demand views (docs/ON_DEMAND.md §2.3) with their state.
    Views,
    /// Shows a Drive folder at a folder on this computer, read-only. Returns the new [`View`].
    AddView {
        view: NewView,
    },
    /// Stops showing a view. Its placeholders go, except pinned files, which stay as ordinary
    /// files; with `keep_files` every file is fetched and kept. Local changes are never touched.
    RemoveView {
        id: String,
        keep_files: bool,
    },
    SetViewEnabled {
        id: String,
        enabled: bool,
    },
    /// Bytes of unpinned content the view may keep on this computer.
    SetViewCacheLimit {
        id: String,
        limit: u64,
    },
    /// Reads the view's Drive folder again now.
    RefreshView {
        id: String,
    },
    /// Keeps a file (or every file of a folder) of a view on this computer: `path` is a full
    /// path inside a view's folder.
    PinPath {
        path: String,
    },
    /// Lets a pinned file's content go again when space is needed.
    UnpinPath {
        path: String,
    },
    /// The macOS File Provider extension asks (docs/ON_DEMAND.md §2.6), on its own socket in the
    /// app group's container: one item of a view (`id` is its path in the view, `""` the root).
    /// Returns a [`ProviderItem`].
    ProviderItem {
        view: String,
        id: String,
    },
    /// The children of a folder of a view (`""` the root), or with no `parent` every item of it
    /// (the system's working set). Returns a [`ProviderListing`].
    ProviderList {
        view: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent: Option<String>,
    },
    /// What changed in a view since `anchor` (from a listing or an earlier change set). Returns
    /// [`ProviderChanges`].
    ProviderChanges {
        view: String,
        anchor: String,
    },
    /// Writes a file's content (all of it, or `len` bytes from `offset`) to a new file the
    /// extension can hand to the system. Returns [`ProviderContent`].
    ProviderFetch {
        view: String,
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offset: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        len: Option<u64>,
    },
    /// Encrypted vaults known on this computer, each with whether it is unlocked here.
    Vaults,
    /// Makes a new vault (format v2) in a new or empty Drive folder and unlocks it on this
    /// computer. Returns its [`VaultInfo`]. Slow on purpose (Argon2id).
    CreateVault {
        vault: NewVault,
    },
    /// Unlocks the vault (v1 or v2) a Drive folder holds on this computer, and records the vault
    /// when it is new here. Returns its [`VaultInfo`]; a wrong passphrase is `Invalid`.
    UnlockVaultFolder {
        folder: VaultFolder,
        passphrase: Passphrase,
    },
    /// Unlocks a vault this computer knows. Returns its [`VaultInfo`]; a wrong passphrase is
    /// `Invalid`.
    UnlockVault {
        id: String,
        passphrase: Passphrase,
    },
    /// Copies an unlocked vault (format v1 or 2.0) into a new vault of the current format in
    /// `folder`, a new or empty Drive folder, with `passphrase` (security review S4-2). The old
    /// vault, its pairs and views are not touched. Returns a [`VaultUpgrade`]. Slow: it moves
    /// every file through this computer.
    UpgradeVault {
        id: String,
        folder: VaultFolder,
        passphrase: Passphrase,
    },
    /// Forgets the vault's keys on this computer: its pairs and views wait until it is unlocked
    /// again. Nothing on Drive changes.
    LockVault {
        id: String,
    },
    /// An agent starts working in `path` (a folder in a pair, or the pair's folder). Returns the
    /// open [`wasl_proto::Changeset`]; with a `session` already open, that one.
    /// docs/AGENT_CHANGES.md.
    AgentBegin {
        path: String,
        actor: String,
        label: Option<String>,
        session: Option<String>,
    },
    /// An agent is about to write the file at `path`: Wasl keeps its current content. Returns
    /// whether a copy was made (false outside any agent session).
    AgentSave {
        path: String,
        session: Option<String>,
    },
    /// Ends a session, found by changeset id, by agent session id, or by the folder it began in.
    /// Returns the held changeset, or null when the agent changed nothing.
    AgentEnd {
        id: Option<String>,
        session: Option<String>,
        path: Option<String>,
    },
    /// Open and held changesets (every one with `all`), newest first.
    AgentChangesets {
        pair_id: Option<String>,
        all: bool,
    },
    /// One changeset with its files ([`wasl_proto::ChangesetDetails`]).
    AgentChangeset {
        id: String,
    },
    /// What a session changed in watched folders and what it missed
    /// ([`wasl_proto::JournalReport`], docs/AGENT_UNDO.md UND-3, UND-4).
    AgentJournal {
        id: String,
    },
    /// A unified diff of one file of a changeset (`rel` relative to the pair).
    AgentDiff {
        id: String,
        rel: String,
    },
    /// Asks to keep the agent's work. Nothing is accepted yet: the daemon has the Wasl app show a
    /// confirmation to the person, and accepts (the work then syncs at once) only when they
    /// confirm there; the answer is an [`AcceptConfirmation`] with the code the dialog shows.
    /// Nothing a client sends over this protocol can stand in for that confirmation
    /// (docs/AGENT_CHANGES.md §5, security review S3-1). Refused at once when `agent` is set: the
    /// client found an agent marker in its environment. `client` is recorded with the decision.
    AgentAccept {
        id: String,
        /// Which client asks: "cli", "desktop". Absent from older clients.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client: Option<String>,
        /// The agent marker the client found (for example `CLAUDECODE`), if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<String>,
    },
    /// Puts back what the session changed. Returns a [`wasl_proto::RevertReport`].
    AgentRevert {
        id: String,
    },
    /// Adds a folder to agent undo's watch list (docs/AGENT_UNDO.md, UND-1). Returns the
    /// [`wasl_proto::Watch`]. A disk's top folder, Wasl's data folder (or one around it) and a
    /// folder in or around a watched one are refused.
    AgentWatch {
        path: String,
    },
    /// Takes a folder off the watch list, by watch id or path. Returns the removed
    /// [`wasl_proto::Watch`].
    AgentUnwatch {
        watch: String,
    },
    /// The watch list, by path ([`wasl_proto::Watch`]s).
    AgentWatches,
    /// Sets the default ignores a watch (id or path) still applies; one left out stops applying.
    AgentWatchIgnores {
        watch: String,
        ignores: Vec<String>,
    },
    /// The op-log's changesets that match, newest first, each with its `op_count`
    /// ([`wasl_proto::OplogPage`], ADR-0002 Read format). Read-only, like `OplogShow`.
    OplogList {
        actor: Option<String>,
        status: Option<OplogStatus>,
        /// Opened at or after this, milliseconds.
        since: Option<i64>,
        /// A pair id: changesets in that pair.
        pair: Option<String>,
        /// At most this many, the newest; the daemon caps it at [`OPLOG_LIST_MAX`], which is
        /// also what a request without `limit` gets.
        #[serde(default = "oplog_list_max")]
        limit: u32,
    },
    /// One changeset with its operations ([`wasl_proto::OplogPage`] with one changeset). No
    /// `origin_device`: this device. One whose answer would pass [`crate::transport::MAX_LINE`]
    /// is refused with an error that says so.
    OplogShow {
        origin_device: Option<String>,
        id: String,
    },
    /// Versions, each folder's state and the log, as text for the person to send themselves
    /// (`Response` value: a string). No names, contents, addresses or tokens; nothing is sent.
    Diagnostics,
    Setting {
        key: String,
    },
    SetSetting {
        key: String,
        value: String,
    },
    /// From now on this connection also receives events. With `status_lang` it also receives
    /// [`Event::FolderStatus`], worded in that language; without it that event is never sent (a
    /// client that doesn't know it could not read it).
    Subscribe {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status_lang: Option<Lang>,
    },
    /// Stops the daemon (after the running syncs are cancelled cleanly).
    Shutdown,
}

/// Why a request failed, in a form a client can act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    NotFound,
    Invalid,
    Auth,
    Network,
    Permission,
    Locked,
    Busy,
    Unsupported,
    Other,
}

#[cfg(test)]
mod error_key_tests {
    use super::ErrorKind;
    use wasl_proto::words;

    #[test]
    fn every_daemon_error_kind_has_its_entry() {
        let want = [
            (ErrorKind::NotFound, "request.not_found"),
            (ErrorKind::Invalid, "error.invalid"),
            (ErrorKind::Auth, "request.auth"),
            (ErrorKind::Network, "request.network"),
            (ErrorKind::Permission, "request.permission"),
            (ErrorKind::Locked, "request.locked"),
            (ErrorKind::Busy, "error.busy"),
            (ErrorKind::Unsupported, "error.unsupported"),
            (ErrorKind::Other, words::REQUEST_FALLBACK),
        ];
        for (kind, key) in want {
            assert_eq!(kind.key(), key);
            assert!(words::entry(key).is_some(), "{key} is not in the catalogue");
        }
    }
}

impl ErrorKind {
    /// The catalogue entry (`wasl_proto::words`) that words this kind of error.
    pub fn key(self) -> &'static str {
        match self {
            ErrorKind::NotFound => "request.not_found",
            ErrorKind::Invalid => "error.invalid",
            ErrorKind::Auth => "request.auth",
            ErrorKind::Network => "request.network",
            ErrorKind::Permission => "request.permission",
            ErrorKind::Locked => "request.locked",
            ErrorKind::Busy => "error.busy",
            ErrorKind::Unsupported => "error.unsupported",
            ErrorKind::Other => wasl_proto::words::REQUEST_FALLBACK,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{message}")]
pub struct RemoteError {
    pub kind: ErrorKind,
    pub message: String,
    /// Set when the request failed because one of two devices needs an update (a device
    /// connection refused for no shared protocol version, wasl#36). The `kind` and `message`
    /// stay the generic network failure they have always been, so a client from before this
    /// field still reads the answer; a newer one words the typed reason. Boxed: it is large and
    /// every `ClientError` carries a `RemoteError`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needs_update: Option<Box<wasl_proto::DeviceNeedsUpdate>>,
    /// Set when a device connection was refused and one of the two devices was reset since they
    /// were paired: which one, and the entry to offer to remove. Beside `kind` and `message` as
    /// `needs_update` is, and never set with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub was_reset: Option<Box<wasl_proto::DeviceWasReset>>,
    /// Set when the request was refused by a pair rule (a folder that overlaps another, a view, a
    /// sync running, an agent's changes waiting; wasl#61): the catalogue's entry for the refusal,
    /// with its stable `key`, the folders in its `values` and the sentence in the language the
    /// request asked for (English without one). The `kind` and `message` stay what they have
    /// always been (`Invalid` and the English words), so a client from before this field still
    /// reads the answer; a newer one words it again in its own language with
    /// [`wasl_proto::Rendered::in_lang`]. Boxed so every `ClientError` stays small.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pair_rule: Option<Box<wasl_proto::Rendered>>,
    /// The catalogue's entry for this failure: its stable `key`, the sentence in the language the
    /// request frame asked for (English without one), the suggested `fix` and the `details`. Every
    /// failed request from this daemon carries one; `message` stays the plain English an older
    /// client reads. None from an older daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<Box<wasl_proto::Rendered>>,
}

impl RemoteError {
    /// A failure with no specific entry yet: [`RemoteError::worded`] words it by its kind.
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> RemoteError {
        RemoteError {
            kind,
            message: message.into(),
            needs_update: None,
            was_reset: None,
            pair_rule: None,
            entry: None,
        }
    }

    /// A refusal with its typed reason: the catalogue entry `key` with `values`. `message` is the
    /// English an older client reads, and the entry's details when it says more than the entry.
    pub fn refused(
        kind: ErrorKind,
        key: &str,
        values: wasl_proto::words::Values,
        message: impl Into<String>,
    ) -> RemoteError {
        let mut err = RemoteError::new(kind, message);
        let words =
            |raw: Option<&str>| wasl_proto::words::render(key, &values, Lang::En, raw, &[], &mut |_| {});
        let mut entry = words(None);
        if entry.text != err.message {
            entry = words(Some(&err.message));
        }
        err.entry = Some(Box::new(entry));
        err
    }

    /// This failure with its `entry` filled and in `lang`; without a `lang` in the words it
    /// already has (a pair rule's are in the language its request named).
    pub fn worded(mut self, lang: Option<Lang>) -> RemoteError {
        let typed = (self.pair_rule.as_deref())
            .or(self.needs_update.as_deref().map(|n| &n.words))
            .or(self.was_reset.as_deref().map(|r| &r.words));
        let entry = match (self.entry.take(), typed) {
            (Some(entry), _) => *entry,
            (None, Some(typed)) => typed.clone(),
            (None, None) => wasl_proto::words::render(
                self.kind.key(),
                &Default::default(),
                Lang::En,
                Some(&self.message),
                &[],
                &mut |_| {},
            ),
        };
        self.entry = Some(Box::new(match lang {
            Some(lang) => entry.in_lang(lang),
            None => entry,
        }));
        self
    }
}

/// Which of the person's own folders a suggestion is, for the app's icon and label.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuggestedKind {
    Documents,
    Pictures,
    Desktop,
    Music,
    Videos,
    Downloads,
}

/// A folder to offer when a synced folder is added.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuggestedFolder {
    pub kind: SuggestedKind,
    pub path: String,
    /// The folder's own name on this computer.
    pub name: String,
}

/// A pair as the status line shows it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairState {
    pub pair: Pair,
    pub running: bool,
    pub progress: Option<Progress>,
    pub open_conflicts: u32,
    pub blocked: bool,
    /// Bytes in the pair's folder at its last sync (its baseline's sizes for this device), not a
    /// fresh walk. None before the first sync, and from an older daemon.
    #[serde(default)]
    pub folder_bytes: Option<u64>,
    /// What the last finished run left alone on purpose: the planner's skips (names that can't be
    /// held, files over the size limit) and the files and folders the ignore rules left out, a
    /// left-out folder once. None before the first finished run, and from an older daemon (which
    /// doesn't count the ignored ones).
    #[serde(default)]
    pub skipped: Option<u32>,
    /// The other devices the pair syncs with, and whether each is connected now. Empty for a pair
    /// that only syncs with Drive, when device sync is off, and from an older daemon.
    #[serde(default)]
    pub peers: Vec<PeerState>,
    /// Free bytes for this user on the drive holding the pair's folder (its nearest existing
    /// parent while the folder isn't there). None when it can't be told, and from an older daemon.
    #[serde(default)]
    pub free_bytes: Option<u64>,
    /// The folder's status, decided once by the engine ([`wasl_proto::status`]): what a screen
    /// draws and an agent reads. None from an older daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<FolderStatus>,
}

/// Another device a pair syncs with, as the status line names it ("Waiting for …").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerState {
    /// `WASL-XXXX-…`.
    pub id: String,
    pub name: String,
    /// Connected to this device now.
    pub online: bool,
}

/// The tray's whole state: one icon state plus per-pair detail (FR-B5).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub version: String,
    pub protocol: u32,
    pub accounts: Vec<Account>,
    pub pairs: Vec<PairState>,
    pub overall: Overall,
    /// Agent changesets waiting for a decision (docs/AGENT_CHANGES.md).
    #[serde(default)]
    pub agent_changes: u32,
    /// The whole app's status, worked out from the folder statuses by the same rules. `overall`
    /// above is its older form: the same decision, in the states older clients know. None from an
    /// older daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overall_status: Option<OverallStatus>,
    /// Where each device in the group stands (online, syncing, last seen, can't reach), in the
    /// caller's language, worked out once in the engine's catalogue. Empty from an older daemon and
    /// when device sync is off.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub devices: Vec<DeviceStatus>,
}

/// The tray icon's states (FR-B5). The older form of [`OverallState`], kept so older clients still
/// read the reply: a state they don't know ("partly synced") reads as the nearest they do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Overall {
    UpToDate,
    Syncing,
    Paused,
    Waiting,
    NeedsYou,
    /// No pairs yet.
    Idle,
}

impl From<OverallState> for Overall {
    fn from(s: OverallState) -> Overall {
        match s {
            OverallState::Idle => Overall::Idle,
            OverallState::Synced => Overall::UpToDate,
            OverallState::Syncing => Overall::Syncing,
            OverallState::Paused => Overall::Paused,
            // The files that didn't move are tried again at the next sync: waiting, as far as an
            // older client can say it.
            OverallState::Waiting | OverallState::PartlySynced => Overall::Waiting,
            OverallState::NeedsYou => Overall::NeedsYou,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    pub id: String,
    pub email: String,
    /// Set when the account must sign in again. The raw cause, for Details; the words and the fix
    /// are the catalogue's, chosen by `sign_in`.
    pub auth_error: Option<String>,
    /// Why the account must sign in again, typed by the engine: Google no longer accepts the
    /// sign-in, or the one saved on this device can't be read. None when it needn't, and from an
    /// older daemon (a problem with no cause reads as the first).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sign_in: Option<SignInCause>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriveFolder {
    pub id: String,
    pub name: String,
    pub drive_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IgnoreExplanation {
    pub ignored: bool,
    /// The rule that decided, as written, with where it came from ("pair settings", ".waslignore:3").
    pub rule: Option<String>,
    pub source: Option<String>,
    /// What explain could not check, e.g. the size of a file that is only on Drive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// What [`Request::AddView`] takes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewView {
    pub name: String,
    pub account_id: String,
    pub drive_folder_id: String,
    pub drive_id: Option<String>,
    /// Display path of the Drive folder, e.g. `My Drive/Photos`.
    pub remote_path: String,
    /// Where the view appears: a full path to a new or empty folder.
    pub local_path: String,
    /// Bytes of unpinned content to keep; `None` is the default (20 GiB).
    pub cache_limit: Option<u64>,
}

/// A vault passphrase on its way to the daemon. Never printed (`Debug` hides it), wiped from
/// memory when dropped, and never stored: the daemon derives the keys and lets it go.
#[derive(Clone, Default)]
pub struct Passphrase(zeroize::Zeroizing<String>);

impl Passphrase {
    pub fn new(passphrase: impl Into<String>) -> Passphrase {
        Passphrase(zeroize::Zeroizing::new(passphrase.into()))
    }

    /// The passphrase itself, for deriving keys.
    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::fmt::Debug for Passphrase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Passphrase(..)")
    }
}

impl Serialize for Passphrase {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Passphrase {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Passphrase, D::Error> {
        String::deserialize(d).map(Passphrase::new)
    }
}

/// What [`Request::CreateVault`] takes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewVault {
    pub account_id: String,
    pub drive_id: Option<String>,
    /// Where the vault goes: a folder named `name` in this one (`root` for My Drive), made when
    /// missing; one that exists must be empty.
    pub parent_id: String,
    /// The vault's own folder instead, when the client already chose a new or empty one
    /// (`parent_id` is then not used).
    #[serde(default)]
    pub folder_id: Option<String>,
    /// Display path of the vault's folder, e.g. `My Drive/Private`.
    pub remote_path: String,
    /// The vault's name (in its `vault.json`, and its folder's name when one is made).
    pub name: String,
    pub passphrase: Passphrase,
}

/// What [`Request::UpgradeVault`] did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultUpgrade {
    /// The new vault.
    pub vault: VaultInfo,
    pub folders: usize,
    pub files: usize,
    pub bytes: u64,
    /// Files an earlier, interrupted upgrade already copied.
    pub already_there: usize,
    /// Items the old vault's listing could not place (same names in one folder, …).
    pub left_out: Vec<String>,
    /// Files of the old vault that did not decrypt.
    pub failed: Vec<String>,
}

/// A Drive folder that holds a vault.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultFolder {
    pub account_id: String,
    pub folder_id: String,
    pub drive_id: Option<String>,
    /// Display path, e.g. `My Drive/Private`.
    pub remote_path: String,
}

/// A vault known on this computer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultInfo {
    pub id: String,
    pub name: String,
    /// 1 or 2 (docs/ENCRYPTION.md §11).
    pub version: u32,
    /// "1", "2.0" or "2.1", for people (empty from a wasld before 0.3.0).
    #[serde(default)]
    pub format: String,
    /// Its keys are on this computer: its pairs sync and its views show files.
    pub unlocked: bool,
    /// The Drive folder it was made in or unlocked from.
    pub account_id: Option<String>,
    pub drive_folder_id: Option<String>,
    pub drive_id: Option<String>,
    pub remote_path: String,
    pub created_at: i64,
}

/// Read-only views and whether this computer can show them.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ViewsInfo {
    /// False where files on demand are not available (macOS without the File Provider extension).
    pub supported: bool,
    pub views: Vec<ViewState>,
}

/// A view with what it shows now. Its last refresh and error are in [`View`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ViewState {
    pub view: View,
    /// Its folder is set up and serving files.
    pub mounted: bool,
    /// Files and their total size in the last listing.
    pub files: u64,
    pub bytes: u64,
    /// Content on this computer: all of it, and the pinned part.
    pub cache_used: u64,
    pub pinned_bytes: u64,
    /// Things in the folder Wasl left alone: never uploaded, never deleted.
    pub local_changes: Vec<LocalChange>,
    /// What kind of failure [`View::last_error`] is, when this run of the service saw it: lets a
    /// client say it in its own words and language.
    #[serde(default)]
    pub last_error_kind: Option<ErrorKind>,
    /// Why the view last failed, as the catalogue's entry, in the language the request asked for.
    /// Set whenever [`View::last_error`] is; None from an older daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error_words: Option<wasl_proto::Rendered>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalChange {
    /// Relative to the view's folder, `/`-separated.
    pub path: String,
    /// Why, in English (for the CLI and logs); clients that translate use [`LocalChange::kind`].
    pub reason: String,
    #[serde(default)]
    pub kind: Option<LocalChangeKind>,
}

/// An accept waits for the person (answer to [`Request::AgentAccept`]): the Wasl app shows a
/// dialog with `code`, and the changeset is accepted only if they confirm it there within
/// `expires_in_secs`. A client says so and may watch the changeset's status.
///
/// When `retry_in_secs` is set, no dialog was opened (and `code` is empty): this changeset's last
/// confirmation was declined or timed out, and another may be asked for after that many seconds.
/// The wait grows with each refusal, so an agent asking in a loop cannot keep a dialog on screen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptConfirmation {
    /// Shown in the dialog and by the client that asked, so the person can tell the dialog
    /// belongs to what they asked for. Not a secret.
    pub code: String,
    pub expires_in_secs: u64,
    /// Absent from older daemons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_in_secs: Option<u64>,
}

/// One file or folder of a view, as the File Provider extension shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderItem {
    /// Its path in the view, `/`-separated; `""` is the view's root.
    pub id: String,
    /// The folder it is in (`""` for the root's children and the root itself).
    pub parent: String,
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    /// Milliseconds since the Unix epoch.
    pub mtime_ms: i64,
    /// Changes whenever the content does (empty for a folder).
    pub version: String,
    /// Kept on this computer: the system downloads it and keeps it downloaded.
    pub pinned: bool,
}

/// The children of a folder, with the anchor to ask for changes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderListing {
    pub anchor: String,
    pub items: Vec<ProviderItem>,
}

/// What changed since an anchor. With `expired`, the daemon can't tell (it restarted, or more
/// than one refresh happened since): the extension lists everything again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderChanges {
    pub anchor: String,
    pub updated: Vec<ProviderItem>,
    pub deleted: Vec<String>,
    pub expired: bool,
}

/// A file's content, written to `path` (in the app group's container): `len` bytes from `offset`
/// of `item`. The extension hands the file to the system, which takes it over.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderContent {
    pub path: String,
    pub item: ProviderItem,
    pub offset: u64,
    pub len: u64,
}

/// Why something in a view was left alone (wasl-vfs `KeptKind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalChangeKind {
    OnlyHere,
    ChangedHere,
    Differs,
    Unsupported,
    Failed,
    /// A file of a read-only view that was changed here: Drive's version was put back, and the
    /// changed copy set aside in Wasl's data folder; [`LocalChange::reason`] is where (security
    /// review S3-2).
    Restored,
}

/// The answer to [`Request::Sync`], and each entry of [`Request::SyncAll`]'s: the run's one result, and
/// beside it how each part of the folder's route ended. A client that reads a [`RunOutcome`] reads the
/// one result, and an older service's answer reads as one without the parts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairOutcome {
    #[serde(flatten)]
    pub outcome: RunOutcome,
    /// How the Drive part ended; `None` when the run had none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drive: Option<RunOutcome>,
    /// How the devices part ended; `None` when the run had none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub devices: Option<RunOutcome>,
}

impl PairOutcome {
    /// The same with every summary's catalogue entries in `lang`.
    pub fn in_lang(self, lang: Lang) -> PairOutcome {
        PairOutcome {
            outcome: self.outcome.in_lang(lang),
            drive: self.drive.map(|o| o.in_lang(lang)),
            devices: self.devices.map(|o| o.in_lang(lang)),
        }
    }
}

/// Something happened that a subscribed client may want to show.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)] // one value per run or line, never held in bulk
pub enum Event {
    Progress {
        progress: Progress,
    },
    RunFinished {
        pair_id: String,
        outcome: RunOutcome,
        /// How the Drive part ended; `None` when the run had none, and from an older service.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        drive: Option<RunOutcome>,
        /// How the devices part ended; `None` when the run had none, and from an older service.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        devices: Option<RunOutcome>,
    },
    /// Pairs, settings, history or the bin changed: re-read what is on screen.
    Changed,
    AccountAdded {
        account: Account,
    },
    AccountFailed {
        message: String,
    },
    ShuttingDown,
    /// A folder's status changed. Sent only to connections that asked for it
    /// ([`Request::Subscribe::status_lang`]), with the new status in their language.
    FolderStatus {
        pair_id: String,
        status: Box<FolderStatus>,
    },
}

/// One line on the wire.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
#[allow(clippy::large_enum_variant)] // one value per run or line, never held in bulk
pub enum Frame {
    Request {
        id: u64,
        request: Box<Request>,
        /// The language the answer's words are asked in (a failure's `entry`, a held plan's
        /// reason). An older daemon ignores it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lang: Option<Lang>,
    },
    Ok {
        id: u64,
        ok: serde_json::Value,
    },
    Err {
        id: u64,
        err: RemoteError,
    },
    Event {
        event: Event,
    },
}

#[cfg(test)]
mod tests {
    use super::{DaemonStatus, ErrorKind, Event, OPLOG_LIST_MAX, Overall, PairOutcome, RemoteError, Request};
    use std::collections::BTreeSet;
    use wasl_proto::FindBy;
    use wasl_proto::OverallState;
    use wasl_proto::{RunOutcome, RunStatus};

    /// Every request by the protocol version it came with. Version 1 is release 0.5.0's.
    const BY_VERSION: [(u32, &str); 2] = [
        (
            1,
            "status pairs pair create_pair update_pair delete_pair set_paused preview sync sync_all \
         cancel approve_once blocked_plan clear_blocked_plan runs run_events run_items \
         open_conflicts conflict_details resolve_conflict undo_conflict deletion_review \
         restore_deletions file_versions restore_version bin_entries restore_bin undo_bin_restore \
         delete_bin_forever empty_bin ignore_explain accounts add_account remove_account \
         drive_folders resolve_drive_path devices remove_device connect_device share_pair \
         share_code unshare_pair sharing share_with offers decline_offer accept_offer keep_device \
         invite_device join_device pairing_status confirm_pairing cancel_pairing views add_view \
         remove_view set_view_enabled set_view_cache_limit refresh_view pin_path unpin_path \
         provider_item provider_list provider_changes provider_fetch vaults create_vault \
         unlock_vault_folder unlock_vault upgrade_vault lock_vault agent_begin agent_save \
         agent_end agent_changesets agent_changeset agent_journal agent_diff agent_accept \
         agent_revert agent_watch agent_unwatch agent_watches agent_watch_ignores oplog_list \
         oplog_show setting set_setting subscribe shutdown",
        ),
        (
            2,
            "patch_pair add_drive preview_progress cancel_preview empty_bin_expecting suggested_folders \
         syncthing_folder speed_limits set_speed_limits device_name set_device_name device_port \
         set_device_port look_for_devices share_pair_with diagnostics",
        ),
    ];

    /// A new request belongs in the list above, under a version no release has had yet: once one is
    /// out with the newest, raise [`super::PROTOCOL_VERSION`] first. The names come from serde itself.
    #[test]
    fn every_request_has_the_protocol_version_it_came_with() {
        let known = serde_json::from_str::<Request>(r#"{"op":"-"}"#)
            .unwrap_err()
            .to_string();
        let named: BTreeSet<&str> = known.split('`').skip(3).step_by(2).collect();
        assert!(named.contains("status") && named.contains("shutdown"), "{known}");
        let listed: BTreeSet<&str> = BY_VERSION.iter().flat_map(|(_, ops)| ops.split(' ')).collect();
        assert_eq!(
            listed, named,
            "a request without its version, or one that is gone"
        );
        assert_eq!(super::PROTOCOL_VERSION, BY_VERSION.last().unwrap().0);
        let first = BY_VERSION[0].1.split(' ').count();
        assert_eq!(90, first, "version 1 is out: nothing can join it");

        let made = |op: &str| {
            let mut fields = serde_json::json!({
                "id": "p", "changes": {}, "expected": 1, "folder": "f", "name": "n", "lang": "en",
                "port": 1, "limits": {"up": 0, "down": 0}, "account": "a", "remote_path": "My Drive/F",
            });
            fields["op"] = op.into();
            serde_json::from_value::<Request>(fields)
        };
        for op in BY_VERSION[1].1.split(' ') {
            let request = made(op).unwrap_or_else(|e| panic!("give {op} its fields here: {e}"));
            assert_eq!(2, request.since(), "{op}");
        }
        for op in BY_VERSION[0].1.split(' ') {
            if let Ok(request) = made(op) {
                assert_eq!(1, request.since(), "{op}");
            }
        }
    }

    /// What an older daemon would leave out without a word needs the newer one; the same request
    /// without it doesn't.
    #[test]
    fn an_old_request_with_a_new_field_needs_the_newer_version() {
        let plain = wasl_proto::Pair::new("p", "P", "/p");
        let mut rules = plain.clone();
        rules.ordered_rules = Some(vec!["*.tmp".into()]);
        let mut cleared = plain.clone();
        cleared.ordered_rules = Some(Vec::new());
        let mut way = plain.clone();
        way.find_by = FindBy::Tailscale;
        for (want, pair) in [(1, plain), (1, cleared), (2, rules), (2, way)] {
            let create = Request::CreatePair {
                pair: pair.clone(),
                lang: None,
            };
            let update = Request::UpdatePair {
                pair: pair.into(),
                lang: None,
            };
            assert_eq!((want, want), (create.since(), update.since()), "{create:?}");
        }
        let invite = |find_by| Request::InviteDevice { find_by }.since();
        assert_eq!((1, 2), (invite(FindBy::Automatic), invite(FindBy::HomeNetwork)));
        let set = |key: &str| {
            let (key, value) = (key.into(), "1".into());
            Request::SetSetting { key, value }.since()
        };
        assert_eq!((1, 2), (set("device_name"), set("bin_retention_days")));
    }

    #[test]
    fn an_older_apps_request_for_a_code_still_asks_for_automatic() {
        let old = r#"{"op":"invite_device"}"#;
        let Request::InviteDevice { find_by } = serde_json::from_str(old).unwrap() else {
            panic!("another request");
        };
        assert_eq!(FindBy::Automatic, find_by);
        // And automatic is asked for as an older daemon reads it.
        let sent = serde_json::to_string(&Request::InviteDevice { find_by }).unwrap();
        assert_eq!(old, sent);
        let find_by = FindBy::Tailscale;
        let chosen = serde_json::to_value(Request::InviteDevice { find_by }).unwrap();
        assert_eq!("tailscale", chosen["find_by"]);
    }

    #[test]
    fn an_oplog_list_request_without_limit_gets_the_daemon_cap() {
        let r: Request = serde_json::from_value(serde_json::json!({"op": "oplog_list"})).unwrap();
        assert!(
            matches!(
                r,
                Request::OplogList {
                    actor: None,
                    status: None,
                    since: None,
                    pair: None,
                    limit: OPLOG_LIST_MAX,
                }
            ),
            "{r:?}"
        );
        let r: Request = serde_json::from_value(serde_json::json!({"op": "oplog_list", "limit": 5})).unwrap();
        assert!(matches!(r, Request::OplogList { limit: 5, .. }), "{r:?}");
    }
    // ---- additive compatibility of the status layer (issue #29)

    /// What an older client's reader looked like: only the fields it knew.
    #[derive(serde::Deserialize)]
    #[allow(dead_code)]
    struct OlderStatus {
        version: String,
        protocol: u32,
        pairs: Vec<OlderPairState>,
        overall: Overall,
    }
    #[derive(serde::Deserialize)]
    #[allow(dead_code)]
    struct OlderPairState {
        pair: wasl_proto::Pair,
        running: bool,
        open_conflicts: u32,
        blocked: bool,
    }

    /// wasl#36: what a client from before `needs_update` reads of an error answer (a copy of the
    /// previous release's shape, so it stays that when `RemoteError` grows again).
    #[derive(serde::Deserialize)]
    #[allow(dead_code)]
    struct OlderRemoteError {
        kind: super::ErrorKind,
        message: String,
    }

    #[test]
    fn a_needs_update_answer_reads_as_a_network_failure_to_an_older_client() {
        use super::{ErrorKind, Frame, RemoteError};
        use wasl_proto::{DeviceNeedsUpdate, Lang, UpdateSide};
        let n = DeviceNeedsUpdate::new(UpdateSide::Peer, "abc", Some("Phone".into()), Lang::En);
        let err = RemoteError {
            kind: ErrorKind::Network,
            message: "Couldn't reach a device of your group at x: Phone needs an update".into(),
            needs_update: Some(Box::new(n.clone())),
            was_reset: None,
            pair_rule: None,
            entry: None,
        };
        let wire = serde_json::to_value(Frame::Err {
            id: 7,
            err: err.clone(),
        })
        .unwrap();
        // An older client's reader ignores the new field and sees a network failure.
        let old: OlderRemoteError = serde_json::from_value(wire["err"].clone()).unwrap();
        assert_eq!(ErrorKind::Network, old.kind);
        assert_eq!(err.message, old.message);
        // A new client reads the typed reason back.
        let back: RemoteError = serde_json::from_value(wire["err"].clone()).unwrap();
        assert_eq!(Some(Box::new(n)), back.needs_update);
        // An answer without the reason is the old shape on the wire, and reads back without one.
        let plain = RemoteError {
            needs_update: None,
            was_reset: None,
            pair_rule: None,
            entry: None,
            ..err
        };
        let wire = serde_json::to_value(&plain).unwrap();
        assert!(wire.get("needs_update").is_none(), "{wire}");
        let back: RemoteError =
            serde_json::from_value(serde_json::json!({"kind": "network", "message": "m"})).unwrap();
        assert!(back.needs_update.is_none());
    }

    /// wasl#61: a pair rule's refusal rides beside the answer an older client reads, and the pair
    /// requests older clients send (no `lang`) still parse and say nothing more than before.
    #[test]
    fn a_pair_rule_refusal_is_typed_beside_the_answer_an_older_client_reads() {
        use wasl_proto::words::{Lang, Values, render};
        let words = render(
            "pair.overlaps",
            &Values::default().folder("/photos/2026").other("Camera"),
            Lang::En,
            None,
            &[],
            &mut |_| {},
        );
        let err = RemoteError {
            kind: ErrorKind::Invalid,
            message: words.text.clone(),
            needs_update: None,
            was_reset: None,
            pair_rule: Some(Box::new(words.clone())),
            entry: None,
        };
        let wire = serde_json::to_value(&err).unwrap();
        assert_eq!("invalid", wire["kind"]);
        assert_eq!("pair.overlaps", wire["pair_rule"]["key"]);
        assert_eq!("Camera", wire["pair_rule"]["values"]["other"]);
        let back: RemoteError = serde_json::from_value(wire).unwrap();
        assert_eq!(Some(Box::new(words)), back.pair_rule);
        // From an older daemon: no field, no words.
        let old: RemoteError =
            serde_json::from_value(serde_json::json!({"kind": "invalid", "message": "m"})).unwrap();
        assert!(old.pair_rule.is_none());
        assert!(serde_json::to_value(&old).unwrap().get("pair_rule").is_none());

        let r: Request = serde_json::from_value(serde_json::json!({"op": "delete_pair", "id": "p"})).unwrap();
        assert!(matches!(r, Request::DeletePair { lang: None, .. }), "{r:?}");
        assert_eq!(
            serde_json::json!({"op": "delete_pair", "id": "p"}),
            serde_json::to_value(Request::DeletePair {
                id: "p".into(),
                lang: None
            })
            .unwrap()
        );
        let r: Request =
            serde_json::from_value(serde_json::json!({"op": "delete_pair", "id": "p", "lang": "ar"}))
                .unwrap();
        assert!(
            matches!(
                r,
                Request::DeletePair {
                    lang: Some(Lang::Ar),
                    ..
                }
            ),
            "{r:?}"
        );
    }

    #[test]
    fn the_status_requests_older_clients_send_still_parse() {
        let r: Request = serde_json::from_value(serde_json::json!({"op": "status"})).unwrap();
        assert!(matches!(r, Request::Status { lang: None }), "{r:?}");
        let r: Request = serde_json::from_value(serde_json::json!({"op": "subscribe"})).unwrap();
        assert!(matches!(r, Request::Subscribe { status_lang: None }), "{r:?}");
        // And the new ones, with no language asked, say nothing more than the old ones did.
        assert_eq!(
            serde_json::json!({"op": "status"}),
            serde_json::to_value(Request::Status { lang: None }).unwrap()
        );
        assert_eq!(
            serde_json::json!({"op": "subscribe"}),
            serde_json::to_value(Request::Subscribe { status_lang: None }).unwrap()
        );
        let r: Request = serde_json::from_value(serde_json::json!({"op": "status", "lang": "ar"})).unwrap();
        assert!(
            matches!(
                r,
                Request::Status {
                    lang: Some(wasl_proto::Lang::Ar)
                }
            ),
            "{r:?}"
        );
    }

    #[test]
    fn the_run_items_request_names_a_run_and_may_name_a_language() {
        let r: Request =
            serde_json::from_value(serde_json::json!({"op": "run_items", "run_id": "r1"})).unwrap();
        assert!(
            matches!(&r, Request::RunItems { run_id, lang: None } if run_id == "r1"),
            "{r:?}"
        );
        assert_eq!(
            serde_json::json!({"op": "run_items", "run_id": "r1", "lang": "ar"}),
            serde_json::to_value(Request::RunItems {
                run_id: "r1".into(),
                lang: Some(wasl_proto::Lang::Ar)
            })
            .unwrap()
        );
    }

    #[test]
    fn a_reply_from_an_older_daemon_reads_without_the_new_fields() {
        let reply = serde_json::json!({
            "version": "0.9", "protocol": 3, "accounts": [], "pairs": [], "overall": "up_to_date"
        });
        let st: DaemonStatus = serde_json::from_value(reply).unwrap();
        assert!(st.overall_status.is_none());
        assert_eq!(Overall::UpToDate, st.overall);
    }

    #[test]
    fn the_devices_in_a_status_are_optional_both_ways() {
        let reply = serde_json::json!({
            "version": "0.9", "protocol": 3, "accounts": [], "pairs": [], "overall": "up_to_date"
        });
        let st: DaemonStatus = serde_json::from_value(reply).unwrap();
        assert!(st.devices.is_empty());
        // No devices: the field is left out, so an older client sees the reply it knew.
        let json = serde_json::to_value(&st).unwrap();
        assert!(json.get("devices").is_none(), "{json}");
        let with = serde_json::json!({
            "version": "1.0", "protocol": 3, "accounts": [], "pairs": [], "overall": "up_to_date",
            "devices": [{
                "id": "WASL-AAAA", "name": "Laptop", "this_device": false, "state": "last_seen",
                "words": {"key": "device.last_seen_days", "text": "Last seen 3 days ago",
                          "values": {"device": "Laptop", "count": 3}},
                "last_seen_at": 1_700_000_000_000_i64
            }]
        });
        let st: DaemonStatus = serde_json::from_value(with).unwrap();
        assert_eq!(1, st.devices.len());
        assert_eq!("device.last_seen_days", st.devices[0].words.key);
        assert_eq!(Some(3), st.devices[0].words.values.count);
    }

    #[test]
    fn the_new_reply_reads_as_an_older_client_would() {
        let mut out = serde_json::json!({
            "version": "1.0", "protocol": 3, "accounts": [], "pairs": [], "overall": "waiting",
            "overall_status": {
                "state": "partly_synced",
                "words": {"key": "overall.partly_synced", "text": "Partly synced"},
                "needs_you": 0
            }
        });
        let st: DaemonStatus = serde_json::from_value(out.clone()).unwrap();
        assert_eq!(OverallState::PartlySynced, st.overall_status.unwrap().state);
        let old: OlderStatus = serde_json::from_value(out.take()).unwrap();
        assert_eq!(
            Overall::Waiting,
            old.overall,
            "a state an older client lacks reads as the nearest it knows"
        );
    }

    #[test]
    fn the_older_overall_never_names_a_state_older_clients_lack() {
        for (state, older) in [
            (OverallState::Idle, Overall::Idle),
            (OverallState::Synced, Overall::UpToDate),
            (OverallState::Syncing, Overall::Syncing),
            (OverallState::Paused, Overall::Paused),
            (OverallState::Waiting, Overall::Waiting),
            (OverallState::PartlySynced, Overall::Waiting),
            (OverallState::NeedsYou, Overall::NeedsYou),
        ] {
            assert_eq!(older, Overall::from(state), "{state:?}");
            let wire = serde_json::to_value(Overall::from(state)).unwrap();
            assert!(
                ["idle", "up_to_date", "syncing", "paused", "waiting", "needs_you"]
                    .contains(&wire.as_str().unwrap()),
                "{wire}"
            );
        }
    }

    /// The parts of a run are beside the fields an older app or service knows, not in their place.
    #[test]
    fn a_runs_parts_are_read_by_old_and_new() {
        let ended = |status, message: &str| RunOutcome {
            run_id: "r1".into(),
            status,
            message: Some(message.into()),
            summary: None,
            error_kind: None,
            blocker: None,
        };
        let done = PairOutcome {
            outcome: ended(RunStatus::Partial, "Devices: no answer"),
            drive: Some(ended(RunStatus::Success, "")),
            devices: Some(ended(RunStatus::Failed, "no answer")),
        };
        let wire = serde_json::to_string(&done).unwrap();
        assert_eq!(
            done.outcome,
            serde_json::from_str::<RunOutcome>(&wire).unwrap(),
            "{wire}"
        );
        assert_eq!(
            done,
            serde_json::from_str::<PairOutcome>(&wire).unwrap(),
            "{wire}"
        );
        // An older service answers without them.
        let old = serde_json::to_string(&done.outcome).unwrap();
        let read: PairOutcome = serde_json::from_str(&old).unwrap();
        assert_eq!(
            (&done.outcome, None, None),
            (&read.outcome, read.drive, read.devices)
        );
        let event = format!(r#"{{"event":"run_finished","pair_id":"p","outcome":{old}}}"#);
        let event: Event = serde_json::from_str(&event).unwrap();
        assert!(matches!(
            event,
            Event::RunFinished {
                drive: None,
                devices: None,
                ..
            }
        ));
    }
}
