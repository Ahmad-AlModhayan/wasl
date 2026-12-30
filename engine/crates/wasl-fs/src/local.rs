//! The local file access the engine needs, and the path check every implementation applies.

use std::io::{self, Read};
use std::path::{Path, PathBuf};
use wasl_core::names::{NameRules, is_windows_device_name, looks_like_short_name};

/// One child of a folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    /// Milliseconds since the Unix epoch.
    pub mtime_ms: i64,
}

/// A path the Drive transport can read a file from. Some back ends (Android SAF) must keep a handle
/// open while it is used; `guard` holds it until the value is dropped.
pub struct ReadablePath {
    pub path: PathBuf,
    pub guard: Option<Box<dyn Send>>,
    /// `path` is a copy made for this reader, deleted with `guard`: it stays as it is while the
    /// file goes on changing, and making another one costs the whole file again.
    pub copied: bool,
}

impl ReadablePath {
    pub fn plain(path: PathBuf) -> ReadablePath {
        ReadablePath {
            path,
            guard: None,
            copied: false,
        }
    }

    /// A copy made for this reader; dropping `guard` deletes it.
    pub fn copy(path: PathBuf, guard: Box<dyn Send>) -> ReadablePath {
        ReadablePath {
            path,
            guard: Some(guard),
            copied: true,
        }
    }
}

/// Access to one pair's local folder. Paths are `/`-separated and relative to the pair root
/// (`""` is the root). Implementations must reject any path [`check_rel`] rejects.
pub trait LocalFs: Send + Sync {
    /// The children of folder `dir`.
    fn list(&self, dir: &str) -> io::Result<Vec<FsEntry>>;

    /// [`LocalFs::list`] that also puts what it leaves out as Wasl's own working files
    /// ([`crate::PART_SUFFIX`]) into `parts`, in the same look. A folder whose files are put together
    /// elsewhere has none.
    fn list_with_parts(&self, dir: &str, _parts: &mut Vec<FsEntry>) -> io::Result<Vec<FsEntry>> {
        self.list(dir)
    }

    /// The entry at `rel`, or `None` when nothing is there.
    fn stat(&self, rel: &str) -> io::Result<Option<FsEntry>>;

    fn open_read(&self, rel: &str) -> io::Result<Box<dyn Read + Send>>;

    /// A path the Drive transport can read `rel` from while the returned value lives.
    fn readable_path(&self, rel: &str) -> io::Result<ReadablePath>;

    /// Where a download for `rel` is written before [`LocalFs::install`] puts it in place. On a
    /// plain file system this sits next to the target, so installing is an atomic rename. The same
    /// name every time, within what a disk takes ([`crate::own_name`]).
    fn staging_path(&self, rel: &str) -> io::Result<PathBuf>;

    /// Puts the staged file at `rel` (replacing a file already there in one atomic step), after
    /// flushing the staged file to disk. Sets the modification time when given. Returns the
    /// installed entry.
    fn install(&self, staged: &Path, rel: &str, mtime_ms: Option<i64>) -> io::Result<FsEntry>;

    /// [`LocalFs::install`] where nothing was found: never over a file somebody made in the
    /// meantime. An error of kind `AlreadyExists` means the name is taken and nothing has changed.
    /// The entry returned is the installed file's, not that of a file saved over it since.
    ///
    /// This default looks right before it installs, and a file made between the two is still
    /// replaced. A file system that can do both in one step overrides it.
    fn install_new(&self, staged: &Path, rel: &str, mtime_ms: Option<i64>) -> io::Result<FsEntry> {
        if self.stat(rel)?.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{rel} exists"),
            ));
        }
        self.install(staged, rel, mtime_ms)
    }

    /// [`LocalFs::install`] over the file the caller saw as `seen`, whose bin copy
    /// ([`LocalFs::bin_copy`]) is at `copy`. `None`: somebody saved it since, their file is at
    /// `rel`, and nothing was installed.
    ///
    /// This default looks right before it installs, and a file saved between the two is still
    /// replaced.
    fn install_over(
        &self,
        staged: &Path,
        rel: &str,
        mtime_ms: Option<i64>,
        seen: &FsEntry,
        _copy: Option<&str>,
    ) -> io::Result<Option<FsEntry>> {
        match self.stat(rel)? {
            Some(now) if (now.is_dir, now.size, now.mtime_ms) == (seen.is_dir, seen.size, seen.mtime_ms) => {
                self.install(staged, rel, mtime_ms).map(Some)
            }
            _ => Ok(None),
        }
    }

    /// Creates folder `rel` and any missing parents.
    fn mkdir(&self, rel: &str) -> io::Result<()>;

    /// Deletes the file at `rel` outright. Only for "upload then delete", where Drive holds the
    /// verified copy; every other removal goes through [`LocalFs::move_to_bin`].
    fn remove_file(&self, rel: &str) -> io::Result<()>;

    /// Removes folder `rel` if it is empty (ignoring leftover part files). Returns whether it did.
    /// One of the [`LocalFs::held_files`] in it keeps it.
    fn remove_dir_if_empty(&self, rel: &str) -> io::Result<bool>;

    /// The files directly in folder `rel` that have a private name and may be somebody's: putting a
    /// file in place takes what was there aside for a moment, and a stop in that moment leaves it so.
    /// They go to the bin before the folder can be removed. A file system that never takes a file
    /// aside has none.
    fn held_files(&self, _rel: &str) -> io::Result<Vec<FsEntry>> {
        Ok(Vec::new())
    }

    /// Renames `from` to `to` (used for conflict copies; both in the same folder).
    fn rename(&self, from: &str, to: &str) -> io::Result<()>;
    /// True when `a` and `b` name one existing item, as `Foo.txt` and `foo.txt` do on a folder
    /// that folds case. A folder that cannot tell says false.
    fn is_same_file(&self, _a: &str, _b: &str) -> io::Result<bool> {
        Ok(false)
    }

    /// Puts a copy of the file at `rel` in the recycle bin and leaves the file where it is, so the
    /// caller can replace it atomically and still keep the old content (a hard link where the
    /// volume allows, a copy otherwise). `None` when nothing is there. An error of kind
    /// `Unsupported` means this file system (or this kind of item) can't, and the caller moves the
    /// old item to the bin with [`LocalFs::move_to_bin`] before installing instead.
    fn bin_copy(&self, _rel: &str) -> io::Result<Option<String>> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this file system cannot copy to the bin",
        ))
    }

    /// What this disk refuses in a name, for the one function that maps remote names to local ones
    /// ([`wasl_core::names::to_local_name_with`]). A plain disk follows the OS it runs on; a back end
    /// with other limits says so.
    fn name_rules(&self) -> NameRules {
        NameRules::drive(cfg!(windows))
    }

    /// Moves the file at `rel` to the recycle bin. Returns an opaque location for restoring it.
    fn move_to_bin(&self, rel: &str) -> io::Result<String>;

    /// [`LocalFs::move_to_bin`] for the file the caller saw as `seen`. `None`: somebody saved it
    /// since, and it stays.
    ///
    /// This default looks right before it moves the file. One saved between the two is in the bin.
    fn bin_unless_saved(&self, rel: &str, seen: &FsEntry) -> io::Result<Option<String>> {
        match self.stat(rel)? {
            Some(now) if (now.is_dir, now.size, now.mtime_ms) == (seen.is_dir, seen.size, seen.mtime_ms) => {
                self.move_to_bin(rel).map(Some)
            }
            _ => Ok(None),
        }
    }

    /// [`LocalFs::remove_file`] for the file the caller saw as `seen`. `false`: somebody saved it
    /// since, and it stays.
    ///
    /// This default looks right before it removes the file. One saved between the two is lost.
    fn remove_unless_saved(&self, rel: &str, seen: &FsEntry) -> io::Result<bool> {
        match self.stat(rel)? {
            Some(now) if (now.is_dir, now.size, now.mtime_ms) == (seen.is_dir, seen.size, seen.mtime_ms) => {
                self.remove_file(rel).map(|()| true)
            }
            _ => Ok(false),
        }
    }

    /// Puts a binned file back at `rel` (which must not exist).
    fn restore_from_bin(&self, location: &str, rel: &str) -> io::Result<()>;

    /// Deletes a binned file for good (after the retention period).
    fn purge_from_bin(&self, location: &str) -> io::Result<()>;
}

/// Why [`check_rel`] refused a path. Carried inside the `InvalidInput` error it returns, so a caller
/// that must tell "this name is refused" from any other invalid input asks [`is_unsafe_path`]
/// instead of reading the message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsafePath {
    pub rel: String,
    pub why: &'static str,
}

impl std::fmt::Display for UnsafePath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "unsafe path {:?}: {}", self.rel, self.why)
    }
}

impl std::error::Error for UnsafePath {}

/// True when `e` is the refusal [`check_rel`] gives (or one a [`LocalFs`] passes on from it).
pub fn is_unsafe_path(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|inner| inner.is::<UnsafePath>())
}

/// The reason [`check_rel`] gave, when `e` is its refusal.
pub fn unsafe_path_why(e: &io::Error) -> Option<&'static str> {
    e.get_ref()?.downcast_ref::<UnsafePath>().map(|u| u.why)
}

/// Checks a pair-relative path: `/`-separated, no empty, `.` or `..` components, no backslash,
/// no NUL, not absolute. Every [`LocalFs`] method applies it, so a hostile Drive name or a corrupt
/// baseline row can never reach outside the pair folder.
pub fn check_rel(rel: &str) -> io::Result<&str> {
    check_rel_on(rel, cfg!(windows))
}

/// [`check_rel`] with Windows' extra rules switched on or off (for tests on any OS). On Windows a
/// component must not be a reserved device name (`CON`, `NUL`, `COM1`…, with any extension),
/// contain `:` (alternate data streams) or end in `.` or a space (Windows drops them, so two names
/// would point at one file).
pub fn check_rel_on(rel: &str, windows: bool) -> io::Result<&str> {
    let bad = |why: &'static str| {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            UnsafePath {
                rel: rel.to_owned(),
                why,
            },
        ))
    };
    if rel.is_empty() {
        return Ok(rel);
    }
    if rel.contains('\0') {
        return bad("NUL");
    }
    if rel.contains('\\') {
        return bad("backslash");
    }
    if rel.starts_with('/') {
        return bad("absolute");
    }
    // A drive letter or a UNC/verbatim prefix would make Path::join replace the root on Windows.
    if rel.len() >= 2 && rel.as_bytes()[1] == b':' {
        return bad("drive prefix");
    }
    for part in rel.split('/') {
        match part {
            "" => return bad("empty component"),
            "." | ".." => return bad("dot component"),
            _ => {}
        }
        if windows {
            if part.contains(':') {
                return bad("colon");
            }
            if part.ends_with('.') || part.ends_with(' ') {
                return bad("trailing dot or space");
            }
            if is_windows_device_name(part) {
                return bad("reserved device name");
            }
            if looks_like_short_name(part) {
                return bad("looks like an 8.3 short name, which can stand for another file");
            }
        }
    }
    Ok(rel)
}

/// Names the engine creates for itself and never syncs.
pub fn is_internal_name(name: &str) -> bool {
    // Ignoring case as Unicode maps it: on a case-insensitive disk `x.WASL-PART`, or `x.waſl-part`
    // with a long s (upper case `S`), is the same file as Wasl's own `x.wasl-part`.
    let same = |a: char, b: char| {
        a == b || a.to_uppercase().eq(b.to_uppercase()) || a.to_lowercase().eq(b.to_lowercase())
    };
    let ends = |suffix: &str| {
        let mut tail = name.chars().rev();
        suffix
            .chars()
            .rev()
            .all(|s| tail.next().is_some_and(|c| same(c, s)))
    };
    ends(crate::PART_SUFFIX) || wasl_ignore::legacy::INTERNAL_SUFFIXES.iter().any(|s| ends(s))
}

#[cfg(test)]
mod internal_name_tests {
    use super::is_internal_name;

    #[test]
    fn internal_names_match_in_any_case() {
        for n in [
            "a.wasl-part",
            "a.WASL-PART",
            "b.DriveSync-Part",
            "c.drivesync-tmp",
            "d.wa\u{17F}l-part",
            "e.\u{212A}.wasl-par\u{54}",
        ] {
            assert!(is_internal_name(n), "{n}");
        }
        for n in ["a.txt", "wasl-part", "é.wasl-par", ""] {
            assert!(!is_internal_name(n), "{n}");
        }
    }
}
