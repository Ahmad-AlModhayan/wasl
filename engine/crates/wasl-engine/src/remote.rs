//! The remote side of a pair, as the executor sees it. [`crate::DriveRemote`] implements it over
//! Google Drive; [`crate::MemoryRemote`] is an in-memory Drive for tests and demos. Later routes
//! (devices, vaults) implement the same trait.

use async_trait::async_trait;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use wasl_core::RemoteEntry;
use wasl_drive::Result;

/// Everything under a pair's remote folder.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Listing {
    pub entries: Vec<RemoteEntry>,
    /// Keys of same-named siblings that were left out (FR-C8).
    pub duplicates: Vec<String>,
    /// Keys of shortcuts, which are not followed (FR-C8).
    pub shortcuts: Vec<String>,
    /// Item properties (Drive `appProperties`) by item id, for the listed items that have any.
    /// Vault v2 keeps its folder ids and listing blobs there; remotes that cannot report them
    /// leave this empty and vault v2 falls back to reading its objects.
    pub properties: HashMap<String, BTreeMap<String, String>>,
}

/// A metadata change of one item, applied at once ([`Remote::update_item`]).
#[derive(Debug, Clone, Copy, Default)]
pub struct ItemUpdate<'a> {
    pub name: Option<&'a str>,
    /// Move from the first parent to the second.
    pub parents: Option<(&'a str, &'a str)>,
    /// Properties to set (others are kept).
    pub properties: &'a [(&'a str, &'a str)],
}

/// A file or folder the remote just created or updated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteInfo {
    pub id: String,
    pub name: String,
    pub size: Option<u64>,
    pub md5: Option<String>,
    pub mtime: i64,
    pub version: Option<i64>,
}

/// Where an item is, asked by its id ([`Remote::whereabouts`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Whereabouts {
    /// This remote cannot tell.
    Unknown,
    /// In the bin, or no longer there for this account.
    Gone,
    /// There, in these folders: one, or several for some old items on Drive. None: in no folder this
    /// account can see.
    In(Vec<String>),
}

/// One upload.
pub struct UploadSpec<'a> {
    pub src: &'a Path,
    pub name: &'a str,
    pub parent_id: &'a str,
    /// Replace this file's content instead of creating a new file.
    pub existing_id: Option<&'a str>,
    pub mtime_ms: i64,
    /// How many bytes there were when the file was read last, if it was ([`wasl_drive::UploadRequest::size`]).
    pub size: Option<u64>,
    /// Key for a resumable session; a changed file must get a different key.
    pub session_key: Option<&'a str>,
}

/// A stored version of a remote file (Drive keeps 30 days or 100 versions; FR-F6).
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct Revision {
    pub id: String,
    pub modified_ms: i64,
    pub size: Option<u64>,
    pub md5: Option<String>,
    pub keep_forever: bool,
    /// Who made it, when the remote knows (another person on a shared folder).
    pub modified_by: Option<String>,
}

/// An item found by its name in one folder ([`Remote::named`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Named {
    pub info: RemoteInfo,
    pub is_dir: bool,
    /// When the remote made it (ms).
    pub created: i64,
}

impl Named {
    /// Which of several items with one name in one folder counts: the one with the least of this,
    /// made first (and of two made in one moment, by the ID). Every device picks the same one, and
    /// one made later never takes its place.
    pub fn made(&self) -> (i64, &str) {
        (self.created, &self.info.id)
    }
}

/// Bytes moved so far in one transfer.
pub type ProgressFn<'a> = &'a (dyn Fn(u64) + Send + Sync);

#[async_trait]
pub trait Remote: Send + Sync {
    /// False when content is transformed on the way (vaults): the remote's MD5 cannot be compared
    /// with local hashes.
    fn plaintext_hashes(&self) -> bool {
        true
    }

    /// Runs before every listing of a pair's folder. Wrappers use it to check the folder is theirs
    /// (a vault verifies or creates its `vault.json`). The default does nothing.
    async fn prepare(&self, _root_id: &str, _drive_id: Option<&str>) -> Result<()> {
        Ok(())
    }

    /// Everything under `root_id`. A root that no longer exists fails with `NotFound`, never lists
    /// as empty (which would read as "everything deleted").
    async fn list_subtree(&self, root_id: &str, drive_id: Option<&str>) -> Result<Listing>;

    /// The items directly in `folder_id`, keyed by name, for checks that look at one level only
    /// (whether a folder holds a vault, whether it is empty). The default lists the subtree and
    /// keeps its top level; [`crate::DriveRemote`] reads just the one folder, which stays quick
    /// however big the folder is.
    async fn list_top_level(&self, folder_id: &str, drive_id: Option<&str>) -> Result<Listing> {
        let mut listing = self.list_subtree(folder_id, drive_id).await?;
        // A top-level item's key is its own name; anything deeper has a parent's in front.
        listing.entries.retain(|e| e.key == e.name);
        listing.duplicates.retain(|k| !k.contains('/'));
        listing.shortcuts.retain(|k| !k.contains('/'));
        let kept: HashSet<&str> = listing.entries.iter().map(|e| e.id.as_str()).collect();
        listing.properties.retain(|id, _| kept.contains(id.as_str()));
        Ok(listing)
    }

    async fn download(&self, entry: &RemoteEntry, dest: &Path, progress: ProgressFn<'_>) -> Result<()>;

    /// True when the last download of `id` went through only because the remote's malware/spam
    /// flag was acknowledged (the user's own file), so the run log can say so.
    fn flagged_by_remote(&self, _id: &str) -> bool {
        false
    }

    /// Exports a Google document to `dest` as `mime`.
    async fn export(
        &self,
        entry: &RemoteEntry,
        mime: &str,
        dest: &Path,
        progress: ProgressFn<'_>,
    ) -> Result<()>;

    async fn upload(&self, spec: UploadSpec<'_>, progress: ProgressFn<'_>) -> Result<RemoteInfo>;

    /// The item as Drive has it now, read past any listing cache, so an upload can check nothing
    /// replaced it since the listing. `None` when this remote cannot tell; a gone item fails with
    /// `NotFound`.
    async fn current(&self, _id: &str) -> Result<Option<RemoteInfo>> {
        Ok(None)
    }

    /// The folder `id` and the folders above it, nearest first, by their real IDs. A folder that
    /// is gone or in the remote's bin, or an item that isn't a folder, fails with `NotFound`. The
    /// default knows only the folder it was asked for.
    async fn folders_above(&self, id: &str) -> Result<Vec<String>> {
        Ok(vec![id.to_owned()])
    }

    /// The items called exactly `name` directly in `parent_id`, read past any listing cache. The
    /// default, and a remote whose names can't be asked for (a vault), finds none.
    async fn named(&self, _parent_id: &str, _name: &str, _drive_id: Option<&str>) -> Result<Vec<Named>> {
        Ok(Vec::new())
    }

    /// The item as the remote has it now, read past any listing cache, and part of every listing
    /// from here on, like one this device made: what [`Remote::named`] found can be recorded as
    /// synced only then, or a listing that lags behind would read it as deleted. `None` when it is
    /// gone, in the bin, or no longer in `parent_id`.
    async fn take_in(&self, _parent_id: &str, _id: &str) -> Result<Option<RemoteInfo>> {
        Ok(None)
    }

    /// Whether nothing is in the folder `id` now, not even in the bin: also asked of a folder that is
    /// in the bin itself, about what was put in it meanwhile. The default can't tell, and says no.
    async fn is_empty_folder(&self, _id: &str, _drive_id: Option<&str>) -> Result<bool> {
        Ok(false)
    }

    /// The folder's own ID, which is what [`Remote::whereabouts`] names it by: a folder saved by
    /// Drive's alias for My Drive has another. A wrapper passes it on.
    async fn real_id(&self, folder_id: &str) -> Result<String> {
        Ok(folder_id.to_owned())
    }

    /// Where the item is now, read past any listing cache: a listing can leave out an item that is
    /// there, so one that is missing from it is asked about before anything is deleted for it. For
    /// files and folders. A gone item is an answer, not an error.
    async fn whereabouts(&self, _id: &str) -> Result<Whereabouts> {
        Ok(Whereabouts::Unknown)
    }

    async fn create_folder(&self, parent_id: &str, name: &str) -> Result<RemoteInfo>;

    /// [`Self::upload`] that also sets item properties in the same write. The default drops the
    /// properties: they are a listing cache whose readers fall back to the content.
    async fn upload_with_properties(
        &self,
        spec: UploadSpec<'_>,
        _properties: &[(&str, &str)],
        progress: ProgressFn<'_>,
    ) -> Result<RemoteInfo> {
        self.upload(spec, progress).await
    }

    /// [`Self::create_folder`] that also sets item properties. The default drops them, like
    /// [`Self::upload_with_properties`].
    async fn create_folder_with_properties(
        &self,
        parent_id: &str,
        name: &str,
        _properties: &[(&str, &str)],
    ) -> Result<RemoteInfo> {
        self.create_folder(parent_id, name).await
    }

    /// Renames, moves and/or sets properties of an item in one write, keeping its id.
    async fn update_item(&self, _id: &str, _update: ItemUpdate<'_>) -> Result<RemoteInfo> {
        Err(wasl_drive::DriveError::Unknown(
            "this remote cannot rename or move items".into(),
        ))
    }

    /// Periodic upkeep, run with the recycle-bin purge (vault v2 sweeps unreferenced chunks).
    /// The default does nothing.
    async fn housekeeping(&self, _root_id: &str, _drive_id: Option<&str>) -> Result<()> {
        Ok(())
    }

    /// Takes an item that is in several folders out of `folder`. `false`: that is its only one, and
    /// nothing was done. `true`: it isn't in `folder` now, also when it wasn't before. The default
    /// knows of no item in several.
    async fn leave_folder(&self, _id: &str, _folder: &str) -> Result<bool> {
        Ok(false)
    }

    /// Moves to the remote's bin (recoverable).
    async fn trash(&self, id: &str) -> Result<()>;

    /// Bytes `offset..offset+len` of a file's stored content (fewer at its end), for views (files
    /// on demand). `expect` is the content the caller listed ([`wasl_vfs::FileRef::version`]: the
    /// MD5 or the Drive version): bytes are returned only if they belong to it, so a file that
    /// changes between two reads fails with [`DriveError::Integrity`] instead of mixing versions.
    /// The default refuses.
    async fn read_range(&self, _id: &str, _expect: &str, _offset: u64, _len: u64) -> Result<Vec<u8>> {
        Err(wasl_drive::DriveError::Unknown(
            "this remote cannot read part of a file".into(),
        ))
    }

    /// Takes a file back out of the remote's bin.
    async fn untrash(&self, id: &str) -> Result<()>;

    /// Deletes for good, bypassing the bin ("Delete forever" in the recycle bin only).
    async fn delete_permanently(&self, _id: &str) -> Result<()> {
        Err(wasl_drive::DriveError::Unknown(
            "this remote cannot delete permanently".into(),
        ))
    }

    /// Stored versions of a file, oldest first.
    async fn list_revisions(&self, _id: &str) -> Result<Vec<Revision>> {
        Ok(Vec::new())
    }

    async fn download_revision(&self, _id: &str, _revision_id: &str, _dest: &Path) -> Result<()> {
        Err(wasl_drive::DriveError::Unknown(
            "this remote has no revisions".into(),
        ))
    }

    /// Keeps a revision past the remote's retention, or lets it expire again.
    async fn keep_revision(&self, _id: &str, _revision_id: &str, _keep: bool) -> Result<()> {
        Err(wasl_drive::DriveError::Unknown(
            "this remote has no revisions".into(),
        ))
    }
}
