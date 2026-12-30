//! Pure data the planner reads and produces.

use std::net::{IpAddr, SocketAddr};

use crate::plan_words::PlanReason;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The seven sync methods (SRS FR-P2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum SyncMode {
    /// Changes and deletions on either side are mirrored to the other.
    TwoWay,
    /// New and changed device files go to Drive. Nothing is deleted on Drive.
    UploadOnly,
    /// Move files from the device to Drive.
    UploadThenDelete,
    /// The Drive folder becomes an exact copy of the device folder.
    UploadMirror,
    /// New and changed Drive files come to the device. Nothing is deleted locally.
    DownloadOnly,
    /// Move files from Drive to the device.
    DownloadThenDelete,
    /// The device folder becomes an exact copy of the Drive folder.
    DownloadMirror,
}

impl SyncMode {
    /// The mode's name as people see it, in English and Arabic: the CLI's labels and the engine's
    /// notes both read it, so the two never drift.
    pub const fn names(self) -> (&'static str, &'static str) {
        match self {
            SyncMode::TwoWay => ("Two-way", "مزامنة باتجاهين"),
            SyncMode::UploadOnly => ("Upload only", "رفع فقط"),
            SyncMode::UploadThenDelete => ("Upload, then delete here", "رفع ثم الحذف من هنا"),
            SyncMode::UploadMirror => ("Mirror to Drive", "نسخة مطابقة في Drive"),
            SyncMode::DownloadOnly => ("Download only", "تنزيل فقط"),
            SyncMode::DownloadThenDelete => ("Download, then delete on Drive", "تنزيل ثم الحذف من Drive"),
            SyncMode::DownloadMirror => ("Mirror from Drive", "نسخة مطابقة من Drive"),
        }
    }

    pub const ALL: [SyncMode; 7] = [
        SyncMode::TwoWay,
        SyncMode::UploadOnly,
        SyncMode::UploadThenDelete,
        SyncMode::UploadMirror,
        SyncMode::DownloadOnly,
        SyncMode::DownloadThenDelete,
        SyncMode::DownloadMirror,
    ];

    pub fn uploads(self) -> bool {
        matches!(
            self,
            SyncMode::TwoWay | SyncMode::UploadOnly | SyncMode::UploadThenDelete | SyncMode::UploadMirror
        )
    }

    pub fn downloads(self) -> bool {
        matches!(
            self,
            SyncMode::TwoWay
                | SyncMode::DownloadOnly
                | SyncMode::DownloadThenDelete
                | SyncMode::DownloadMirror
        )
    }
}

/// What to do when a file changed on both sides (SRS FR-P5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum ConflictPolicy {
    KeepBoth,
    NewerWins,
    LocalWins,
    RemoteWins,
    Skip,
}

impl ConflictPolicy {
    pub const ALL: [ConflictPolicy; 5] = [
        ConflictPolicy::KeepBoth,
        ConflictPolicy::NewerWins,
        ConflictPolicy::LocalWins,
        ConflictPolicy::RemoteWins,
        ConflictPolicy::Skip,
    ];
}

/// Export format for Google Docs, Sheets and Slides mirrors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum DocsFormat {
    Office,
    Pdf,
}

/// The last synced state of one key (1.1.4 `FileStateEntity` without the pair id and timestamp).
///
/// Times are milliseconds since the Unix epoch. `local_hash` and `remote_md5` are MD5 hex strings on
/// Drive pairs, so a local file and its Drive copy compare directly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct BaselineEntry {
    /// Canonical relative path using Drive names.
    pub key: String,
    /// Local relative path; differs from `key` only when names were mapped.
    pub local_rel: String,
    pub is_dir: bool,
    pub local_size: u64,
    pub local_mtime: i64,
    pub local_hash: Option<String>,
    pub remote_id: Option<String>,
    pub remote_md5: Option<String>,
    pub remote_size: Option<u64>,
    pub remote_mtime: Option<i64>,
    pub remote_version: Option<i64>,
    /// Set for Google Docs export mirrors, which are never uploaded back.
    pub export_mime: Option<String>,
}

/// A local file or folder as the scanner saw it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct LocalEntry {
    /// Relative path with local names.
    pub rel: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: i64,
}

/// A Drive file or folder inside the pair's folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct RemoteEntry {
    /// Relative path with Drive names, `/`-separated.
    pub key: String,
    pub id: String,
    pub name: String,
    pub is_dir: bool,
    pub size: Option<u64>,
    pub md5: Option<String>,
    pub mtime: i64,
    pub version: Option<i64>,
    /// Set for Google-native documents, which are exported and never uploaded.
    pub google_mime: Option<String>,
    pub parent_id: Option<String>,
}

/// Everything the planner reads. Keys are canonical (Drive-name) relative paths.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PlanInput {
    pub baseline: BTreeMap<String, BaselineEntry>,
    /// Local entries by canonical key (after un-mapping local names).
    pub local: BTreeMap<String, LocalEntry>,
    /// Canonical key → local relative path, for keys whose local name is known.
    pub local_rel_by_key: BTreeMap<String, String>,
    pub remote: BTreeMap<String, RemoteEntry>,
    /// Local paths of items that are not in this plan but keep their names, so no export is written
    /// there: a device file a rule ignores, a name left out as a clash, a synced file held back.
    #[serde(default)]
    pub taken: std::collections::BTreeSet<String>,
    /// Keys whose deletion here a person agreed to when Wasl stopped to ask, on this device or
    /// another: the guard doesn't ask about them again.
    pub asked: std::collections::HashSet<String>,
    /// Files the person was asked about, whose deletion waits for the answer.
    #[serde(default)]
    pub held: std::collections::HashSet<String>,
    /// With an approval: the files it is for. `None` when nothing was asked, as for the start of a
    /// folder from its preview.
    #[serde(default)]
    pub approved: Option<std::collections::HashSet<String>>,
    /// The person started the folder, and nothing is known of what they saw then: a yes to the first
    /// sync of two folders that both have files, if it deletes none.
    #[serde(default)]
    pub started: bool,
    /// Old exports that a file from Drive replaces under another spelling of the name, by the local path
    /// of that file: the disk says that both are one file.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub respelled: BTreeMap<String, String>,
}

impl PlanInput {
    /// Drops every key `ignored(key, is_dir)` rejects from all three trees, so the planner never
    /// sees it: an ignored file is not uploaded, downloaded or deleted on any side, and adding a rule
    /// never deletes copies that already exist elsewhere (SRS FR-G4, FR-G5). Baseline rows are only
    /// hidden from this plan, not removed from the store.
    pub fn without_ignored(mut self, mut ignored: impl FnMut(&str, bool) -> bool) -> PlanInput {
        let mut is_dir: BTreeMap<String, bool> = BTreeMap::new();
        for (k, b) in &self.baseline {
            is_dir.insert(k.clone(), b.is_dir);
        }
        for (k, r) in &self.remote {
            is_dir.insert(k.clone(), r.is_dir);
        }
        for (k, l) in &self.local {
            is_dir.insert(k.clone(), l.is_dir);
        }
        let dropped: std::collections::BTreeSet<String> = is_dir
            .into_iter()
            .filter(|(k, d)| ignored(k, *d))
            .map(|(k, _)| k)
            .collect();
        if !dropped.is_empty() {
            let rows = self.baseline.iter().filter(|(k, _)| dropped.contains(*k));
            self.taken.extend(rows.map(|(_, b)| b.local_rel.clone()));
            self.baseline.retain(|k, _| !dropped.contains(k));
            self.local.retain(|k, _| !dropped.contains(k));
            self.remote.retain(|k, _| !dropped.contains(k));
            self.local_rel_by_key.retain(|k, _| !dropped.contains(k));
        }
        self
    }
}

/// One unit of work decided by the planner. `why` is the typed reason (a preview lists its words once,
/// in `Preview::reason_words`); `reason` is the older English. None from an older daemon.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum Action {
    MkdirLocal {
        key: String,
        local_rel: String,
    },
    MkdirRemote {
        key: String,
        parent_key: String,
        name: String,
    },
    Upload {
        key: String,
        local: LocalEntry,
        existing_remote_id: Option<String>,
        parent_key: String,
        name: String,
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        why: Option<PlanReason>,
    },
    Download {
        key: String,
        remote: RemoteEntry,
        local_rel: String,
        overwrites: bool,
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        why: Option<PlanReason>,
    },
    Export {
        key: String,
        remote: RemoteEntry,
        local_rel: String,
        mime: String,
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        why: Option<PlanReason>,
    },
    DeleteLocal {
        key: String,
        local_rel: String,
        is_dir: bool,
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        why: Option<PlanReason>,
    },
    DeleteRemote {
        key: String,
        remote_id: String,
        is_dir: bool,
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        why: Option<PlanReason>,
    },
    Conflict {
        key: String,
        local: LocalEntry,
        remote: RemoteEntry,
        local_rel: String,
        parent_key: String,
    },
    /// Both sides are identical: just record the baseline.
    Adopt {
        key: String,
        local: LocalEntry,
        remote: RemoteEntry,
        local_rel: String,
    },
    /// Gone on both sides: drop the baseline row.
    Forget {
        key: String,
    },
    Skip {
        key: String,
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        why: Option<PlanReason>,
        warn: bool,
    },
    /// Metadata drift only: update the baseline row.
    RefreshState {
        key: String,
        local: Option<LocalEntry>,
        remote: Option<RemoteEntry>,
        local_rel: String,
        export_mime: Option<String>,
    },
}

impl Action {
    pub fn key(&self) -> &str {
        match self {
            Action::MkdirLocal { key, .. }
            | Action::MkdirRemote { key, .. }
            | Action::Upload { key, .. }
            | Action::Download { key, .. }
            | Action::Export { key, .. }
            | Action::DeleteLocal { key, .. }
            | Action::DeleteRemote { key, .. }
            | Action::Conflict { key, .. }
            | Action::Adopt { key, .. }
            | Action::Forget { key }
            | Action::Skip { key, .. }
            | Action::RefreshState { key, .. } => key,
        }
    }

    /// The typed reason, for the actions that have one.
    pub fn why(&self) -> Option<PlanReason> {
        match self {
            Action::Upload { why, .. }
            | Action::Download { why, .. }
            | Action::Export { why, .. }
            | Action::DeleteLocal { why, .. }
            | Action::DeleteRemote { why, .. }
            | Action::Skip { why, .. } => *why,
            _ => None,
        }
    }

    /// The variant name, e.g. `"Upload"`.
    pub fn kind(&self) -> &'static str {
        match self {
            Action::MkdirLocal { .. } => "MkdirLocal",
            Action::MkdirRemote { .. } => "MkdirRemote",
            Action::Upload { .. } => "Upload",
            Action::Download { .. } => "Download",
            Action::Export { .. } => "Export",
            Action::DeleteLocal { .. } => "DeleteLocal",
            Action::DeleteRemote { .. } => "DeleteRemote",
            Action::Conflict { .. } => "Conflict",
            Action::Adopt { .. } => "Adopt",
            Action::Forget { .. } => "Forget",
            Action::Skip { .. } => "Skip",
            Action::RefreshState { .. } => "RefreshState",
        }
    }

    pub fn is_mkdir(&self) -> bool {
        matches!(self, Action::MkdirLocal { .. } | Action::MkdirRemote { .. })
    }

    pub fn is_delete(&self) -> bool {
        matches!(self, Action::DeleteLocal { .. } | Action::DeleteRemote { .. })
    }
}

/// Why a plan stopped to ask.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum BlockKind {
    #[serde(rename = "deletions")]
    Deletions,
    #[serde(rename = "wipe")]
    Wipe,
    #[serde(rename = "first-merge")]
    FirstMerge,
}

/// Where a blocked plan would delete files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum BlockSide {
    #[serde(rename = "drive")]
    Drive,
    /// The local folder (1.1.4 stored it as "phone").
    #[serde(rename = "phone")]
    Device,
    /// The person's other devices: the files are gone from this one.
    #[serde(rename = "devices")]
    Devices,
}

/// Counts and samples for the preview and the run history. Serialised like 1.1.4's `PlanSummary`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct PlanSummary {
    pub uploads: u32,
    pub upload_bytes: u64,
    pub downloads: u32,
    pub download_bytes: u64,
    pub exports: u32,
    pub delete_local: u32,
    pub delete_remote: u32,
    pub conflicts: u32,
    pub mkdirs: u32,
    pub skips: u32,
    pub local_files: u32,
    pub remote_files: u32,
    pub warnings: Vec<String>,
    pub blocked_reason: Option<String>,
    pub sample_deletes: Vec<String>,
    /// Files that already match and will not be touched.
    pub unchanged: u32,
    pub blocked_kind: Option<BlockKind>,
    pub blocked_side: Option<BlockSide>,
    pub blocked_percent: u32,
    pub blocked_count: u32,
    /// Why the plan is held, as the catalogue's entry (`plan.held_*`); `blocked_reason` is the
    /// older English. None for a plan that isn't held, and from an older daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ffi", uniffi(default = None))]
    pub held: Option<crate::words::Rendered>,
    /// [`PlanSummary::warnings`] as catalogue entries (`note.*`), one for each, in the same order.
    /// Empty from an older daemon.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ffi", uniffi(default = []))]
    pub warning_words: Vec<crate::words::Rendered>,
    /// Files the method removes from the sending side once they arrived: every upload of "upload
    /// then delete" (to this device's bin) and every download of "download then delete" (to
    /// Drive's bin). Not counted in `delete_*`, so the mass-delete guard does not stop them.
    #[serde(default)]
    pub moved_after_transfer: u32,
    /// Files here not compared yet with a device that waits for its first preview of this folder:
    /// they aren't counted as to be sent to it, and the ones the same on both are never copied
    /// again. 0 when no device waits, and from an older daemon.
    #[serde(default)]
    #[cfg_attr(feature = "ffi", uniffi(default = 0))]
    pub not_compared: u32,
}

impl PlanSummary {
    /// The same summary with its catalogue entries in `lang`; the older English stays as it is.
    pub fn in_lang(mut self, lang: crate::words::Lang) -> PlanSummary {
        self.held = self.held.map(|h| h.in_lang(lang));
        self.warning_words = self.warning_words.iter().map(|w| w.in_lang(lang)).collect();
        self
    }

    /// Adds a warning in both forms.
    pub fn warn(&mut self, note: crate::plan_words::Note) {
        self.warnings.push(note.text);
        self.warning_words.push(note.words);
    }

    /// True when the plan moves, deletes or creates nothing (bookkeeping only).
    pub fn is_empty(&self) -> bool {
        self.uploads
            + self.downloads
            + self.exports
            + self.delete_local
            + self.delete_remote
            + self.conflicts
            + self.mkdirs
            == 0
    }
}

/// An ordered list of actions: folders first (shallow first), then transfers, then deletions
/// (deepest first), so parents are never removed before their children.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct SyncPlan {
    pub actions: Vec<Action>,
    pub summary: PlanSummary,
    /// A safety guard stopped this plan; the actions are still listed for the preview.
    pub blocked: bool,
}

/// Where a pair syncs (SRS FR-P3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum Route {
    Drive,
    DriveAndDevices,
    Devices,
}

impl Route {
    pub fn as_str(self) -> &'static str {
        match self {
            Route::Drive => "drive",
            Route::DriveAndDevices => "drive_and_devices",
            Route::Devices => "devices",
        }
    }
}

/// Where device sync may connect (SRS FR-P3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum Reach {
    Lan,
    LanAndInternet,
}

impl Reach {
    pub fn as_str(self) -> &'static str {
        match self {
            Reach::Lan => "lan",
            Reach::LanAndInternet => "lan_and_internet",
        }
    }
}

/// How devices find each other: for one folder, or for the device a pairing code is for. A choice
/// of route only: who is answered, and whether the internet may be used, are decided elsewhere.
///
/// On the wire and in the database it is one text: `automatic`, `home_network`, `tailscale`, or
/// the typed address itself.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum FindBy {
    /// The home network first, then Tailscale, then typed addresses.
    #[default]
    Automatic,
    HomeNetwork,
    Tailscale,
    /// At an address the person typed, as typed: `192.168.1.5:29275`, `[fd00::5]:29275`, or
    /// without a port. Any text that is none of the other words lands here; one that can't be an
    /// address is refused with words where it is saved ([`FindBy::socket_addr`]).
    Address {
        address: String,
    },
}

impl FindBy {
    pub fn as_str(&self) -> &str {
        match self {
            FindBy::Automatic => "automatic",
            FindBy::HomeNetwork => "home_network",
            FindBy::Tailscale => "tailscale",
            FindBy::Address { address } => address,
        }
    }

    pub fn is_automatic(&self) -> bool {
        *self == FindBy::Automatic
    }

    /// The typed address, with `port` when none was typed. `None` for the other choices, and for
    /// text no single device can be at: a name, the "any" address, a group's address, or one that
    /// only means something together with a network adapter.
    pub fn socket_addr(&self, port: u16) -> Option<SocketAddr> {
        let FindBy::Address { address } = self else {
            return None;
        };
        let text = address.trim();
        let bare = text
            .strip_prefix('[')
            .and_then(|t| t.strip_suffix(']'))
            .unwrap_or(text);
        let addr = match text.parse::<SocketAddr>() {
            Ok(a) => a,
            Err(_) => SocketAddr::new(bare.parse::<IpAddr>().ok()?, port),
        };
        let ip = addr.ip().to_canonical();
        let nobodys = match ip {
            IpAddr::V4(v4) => v4.is_broadcast() || v4.is_link_local() || v4.octets()[0] == 0,
            IpAddr::V6(v6) => (v6.segments()[0] & 0xffc0) == 0xfe80,
        };
        let usable = addr.port() != 0 && !ip.is_unspecified() && !ip.is_multicast() && !nobodys;
        usable.then(|| SocketAddr::new(ip, addr.port()))
    }
}

impl From<String> for FindBy {
    fn from(s: String) -> Self {
        match s.trim() {
            "automatic" => FindBy::Automatic,
            "home_network" => FindBy::HomeNetwork,
            "tailscale" => FindBy::Tailscale,
            typed => FindBy::Address {
                address: typed.to_owned(),
            },
        }
    }
}

impl From<FindBy> for String {
    fn from(f: FindBy) -> String {
        f.as_str().to_owned()
    }
}

#[cfg(test)]
mod find_by_tests {
    use super::FindBy;

    fn at(s: &str) -> Option<String> {
        let typed = FindBy::Address { address: s.into() };
        typed.socket_addr(29275).map(|a| a.to_string())
    }

    #[test]
    fn a_choice_is_one_text_and_reads_back() {
        for s in ["automatic", "home_network", "tailscale", "192.168.1.5:4242"] {
            let f: FindBy = serde_json::from_value(serde_json::json!(s)).unwrap();
            assert_eq!(serde_json::json!(s), serde_json::to_value(&f).unwrap());
        }
        assert!(FindBy::from("automatic".to_owned()).is_automatic());
    }

    #[test]
    fn only_an_address_one_device_can_be_at_is_read() {
        for (typed, read) in [
            (" 192.168.1.5:4242 ", "192.168.1.5:4242"),
            ("100.64.0.7", "100.64.0.7:29275"),
            ("fd00::5", "[fd00::5]:29275"),
            ("[fd00::5]", "[fd00::5]:29275"),
            ("[fd00::5]:1234", "[fd00::5]:1234"),
            ("[::ffff:192.168.1.5]:9", "192.168.1.5:9"),
        ] {
            assert_eq!(Some(read.to_owned()), at(typed), "{typed}");
        }
        for s in [
            "",
            "desk",
            "desk:4242",
            "192.168.1:4242",
            "192.168.1.5:0",
            "192.168.1.5:70000",
            "0.0.0.0:4242",
            "[::]:4242",
            "255.255.255.255:4242",
            "224.0.0.251:5353",
            "[fe80::1]:4242",
            "169.254.1.1:4242",
        ] {
            assert_eq!(None, at(s), "{s}");
        }
    }
}
