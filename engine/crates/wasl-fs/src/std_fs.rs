//! [`LocalFs`] over the operating system's file system (desktop, Android All files access).

use crate::local::{FsEntry, LocalFs, ReadablePath, check_rel, is_internal_name};
use crate::names::MAX_NAME_BYTES;
use crate::{CIPHER_PART_SUFFIX, PART_SUFFIX, own_name};
use filetime::FileTime;
use std::collections::HashSet;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// A pair folder on a plain file system, with its recycle bin in `bin_dir`. Keep the bin on the
/// same volume as the pair so binning is a rename, not a copy.
pub struct StdFs {
    root: PathBuf,
    bin_dir: PathBuf,
    /// Folders on a disk that can't let two files change places. Asking takes two renames.
    no_exchange: Mutex<HashSet<PathBuf>>,
}

/// Bin locations are unique in the process, not per [`StdFs`]: the engine opens a new one for each
/// operation, and two files with one name binned in the same millisecond must not share a location
/// (the second move would replace the first file in the bin).
static BIN_COUNTER: AtomicU64 = AtomicU64::new(0);

impl StdFs {
    pub fn new(root: impl Into<PathBuf>, bin_dir: impl Into<PathBuf>) -> StdFs {
        StdFs {
            root: root.into(),
            bin_dir: bin_dir.into(),
            no_exchange: Mutex::default(),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The path for `rel`, refusing it when any existing component under the root is a symbolic
    /// link or junction: a link made after the scan (or one a Drive folder name lands on) must not
    /// let a read or write leave the pair folder.
    fn path(&self, rel: &str) -> io::Result<PathBuf> {
        let rel = check_rel(rel)?;
        let mut p = self.root.clone();
        let mut exists = true;
        for part in rel.split('/').filter(|s| !s.is_empty()) {
            p.push(part);
            if !exists {
                continue;
            }
            match fs::symlink_metadata(&p) {
                Ok(m) if m.file_type().is_symlink() => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("{rel:?} goes through a symbolic link"),
                    ));
                }
                Ok(_) => {}
                Err(e) if nothing_there(&e) => exists = false,
                Err(e) => return Err(e),
            }
        }
        Ok(p)
    }

    /// Moves the file at `rel` to the bin: its location there, and how it went.
    fn to_bin(&self, rel: &str, seen: Option<&FsEntry>) -> io::Result<(String, Moved)> {
        let src = self.path(rel)?;
        if rel.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the pair root cannot be binned",
            ));
        }
        fs::create_dir_all(&self.bin_dir)?;
        let name = rel.rsplit('/').next().unwrap_or(rel);
        // Never over a binned file, even one another process put there.
        loop {
            let location = bin_location(name);
            let target = self.bin_path(&location)?;
            if fs::symlink_metadata(&target).is_err() {
                let moved = move_file(&src, &target, seen)?;
                return Ok((location, moved));
            }
        }
    }

    /// Makes a folder in the pair's folder, and never that one itself: moved away, or its drive unplugged,
    /// it would be here again with next to nothing in it, and the rest would read as deleted.
    fn make_dirs(&self, dir: &Path) -> io::Result<()> {
        fs::metadata(&self.root)?;
        fs::create_dir_all(dir)
    }

    /// [`exchange`], asked for once in a folder whose disk doesn't offer it.
    fn exchange(&self, staged: &Path, target: &Path) -> io::Result<PathBuf> {
        let refused = || self.no_exchange.lock().unwrap_or_else(|p| p.into_inner());
        let dir = target.parent().unwrap_or(&self.root);
        if refused().contains(dir) {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let done = offered().and_then(|()| exchange(staged, target));
        if done.as_ref().is_err_and(not_offered) {
            refused().insert(dir.to_owned());
        }
        done
    }

    /// Makes the staged file ready to take the name `rel`: its time is set and it is on disk before
    /// it does, so after a power cut the file is the old one or the whole new one, never a name
    /// with nothing behind it. Returns the place and what will be there.
    fn ready(&self, staged: &Path, rel: &str, mtime_ms: Option<i64>) -> io::Result<(PathBuf, FsEntry)> {
        let target = self.path(rel)?;
        if let Some(parent) = target.parent() {
            self.make_dirs(parent)?;
        }
        if let Some(ms) = mtime_ms.filter(|ms| *ms > 0) {
            filetime::set_file_mtime(
                staged,
                FileTime::from_unix_time(ms.div_euclid(1000), (ms.rem_euclid(1000) * 1_000_000) as u32),
            )?;
        }
        flush_file(staged)?;
        let name = rel.rsplit('/').next().unwrap_or(rel).to_owned();
        let new = entry(name, &fs::metadata(staged)?);
        Ok((target, new))
    }

    fn bin_path(&self, location: &str) -> io::Result<PathBuf> {
        // A bin location is one file name we made; anything else is refused.
        if location.is_empty() || location.contains(['/', '\\', '\0']) || location == "." || location == ".."
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("bad bin location {location:?}"),
            ));
        }
        Ok(self.bin_dir.join(location))
    }
}

/// A new location in the bin for a file called `name`.
fn bin_location(name: &str) -> String {
    let n = BIN_COUNTER.fetch_add(1, Ordering::Relaxed);
    own_name(&format!("{}_{n}_{name}", now_ms()), "")
}

/// Whether `e` says that nothing is at a path. For `d/x.txt` where `d` is a file, Windows answers
/// "not found", Linux and macOS "not a directory".
fn nothing_there(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory)
}

fn mtime_ms(meta: &fs::Metadata) -> i64 {
    let t = FileTime::from_last_modification_time(meta);
    t.unix_seconds() * 1000 + i64::from(t.nanoseconds() / 1_000_000)
}

fn entry(name: String, meta: &fs::Metadata) -> FsEntry {
    let is_dir = meta.is_dir();
    FsEntry {
        name,
        is_dir,
        size: if is_dir { 0 } else { meta.len() },
        mtime_ms: mtime_ms(meta),
    }
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis())
}

/// True when `p`'s folder lists an entry spelled exactly as `p`'s last part.
fn listed_exactly(p: &Path) -> bool {
    let (Some(dir), Some(name)) = (p.parent(), p.file_name()) else {
        return false;
    };
    fs::read_dir(dir).is_ok_and(|rd| rd.filter_map(|e| e.ok()).any(|e| e.file_name() == name))
}

/// Runs what a test wants to happen at a named point (see `tests`); nothing in a real build.
#[cfg(test)]
macro_rules! moment {
    ($point:literal) => {
        tests::reached($point)
    };
}
#[cfg(not(test))]
macro_rules! moment {
    ($point:literal) => {};
}

/// Copies all of `from` to `to`. The system's own copy may end at the size the disk lists, and Android may
/// list an old one (wasl#214): what comes after it is copied too.
fn copy_whole(from: &Path, to: &Path) -> io::Result<()> {
    let copied = fs::copy(from, to)?;
    copy_from(from, to, copied)
}

/// Adds to `to` what `from` has after its first `at` bytes.
fn copy_from(from: &Path, to: &Path, at: u64) -> io::Result<()> {
    let mut src = fs::File::open(from)?;
    src.seek(SeekFrom::Start(at))?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut dst = None;
    loop {
        let n = match src.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if dst.is_none() {
            dst = Some(fs::OpenOptions::new().append(true).open(to)?);
        }
        if let Some(dst) = &mut dst {
            dst.write_all(&buf[..n])?;
        }
    }
}

/// How [`move_file`] ended.
#[derive(PartialEq)]
enum Moved {
    /// `to` is the very file `from` was.
    Renamed,
    Copied,
    /// Somebody saved `from` in the meantime: it is still there, and `to` isn't.
    Saved,
}

/// Moves `from` to `to`, copying when they are on different volumes. A copy is of the file as it was
/// `seen`, when given.
fn move_file(from: &Path, to: &Path, seen: Option<&FsEntry>) -> io::Result<Moved> {
    #[cfg(test)]
    let other_disk = tests::OTHER_DISK.get();
    #[cfg(not(test))]
    let other_disk = false;
    if !other_disk && fs::rename(from, to).is_ok() {
        return Ok(Moved::Renamed);
    }
    let before = stamp(from)?;
    if let Some(seen) = seen
        && !is_as_seen(from, seen)?
    {
        return Ok(Moved::Saved);
    }
    // On disk before the original goes, and nothing half copied stays.
    if let Err(e) = copy_whole(from, to).and_then(|_| flush_file(to)) {
        let _ = fs::remove_file(to);
        return Err(e);
    }
    if let Some(dir) = to.parent() {
        flush_dir(dir);
    }
    moment!("after the copy to the bin");
    match remove_if(from, |p| Ok(stamp(p)? == before)) {
        Ok(true) => Ok(Moved::Copied),
        kept => {
            let _ = fs::remove_file(to);
            kept.map(|_| Moved::Saved)
        }
    }
}

/// Removes the file at `p` if `same` finds it is the one meant. It is taken aside for that, so what
/// is looked at is what goes; another one gets its name back. Whether it was removed.
fn remove_if(p: &Path, same: impl Fn(&Path) -> io::Result<bool>) -> io::Result<bool> {
    let held = held_name(p);
    fs::rename(p, &held)?;
    let done = match same(&held) {
        Ok(true) => fs::remove_file(&held).map(|()| true),
        other => other,
    };
    if !matches!(done, Ok(true)) {
        move_own(&held, p).map_err(|e| keep_beside(&held, p, e))?;
    }
    done
}

/// Whether nothing has the name `to`: an error of kind `AlreadyExists` when something has, in
/// whatever spelling the disk takes for the same name.
fn free(to: &Path) -> io::Result<()> {
    match fs::symlink_metadata(to) {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} exists", to.display()),
        )),
        Err(e) if nothing_there(&e) => Ok(()),
        Err(e) => Err(e),
    }
}

/// Gives the staged file `from` the name `to`, which must be [`free`]. The disk decides in one
/// step. Some can't (Android's shared storage, some network drives): there the look right before
/// the move is all there is, and a file made between the two is still replaced. The look comes
/// first everywhere, because Windows lets a name go over another name of the same file.
fn move_new(from: &Path, to: &Path) -> io::Result<()> {
    free(to)?;
    moment!("after the look");
    match offered().and_then(|()| rename_new(from, to)) {
        Err(e) if not_offered(&e) => fs::rename(from, to),
        done => done,
    }
}

/// [`move_new`] for a person's own file or folder. On Windows the look is all there is: the step
/// used for staged files resets a file's attributes.
fn move_own(from: &Path, to: &Path) -> io::Result<()> {
    if cfg!(windows) {
        free(to)?;
        return fs::rename(from, to);
    }
    move_new(from, to)
}

/// The disk's own rename that never replaces.
#[cfg(unix)]
fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    Ok(renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE)?)
}
#[cfg(windows)]
fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    // `MoveFileExW` without its "replace" flag. The value would delete the file when dropped.
    let before = fs::metadata(from)?.permissions();
    let mut file = tempfile::TempPath::try_from_path(long_path(from))?;
    file.disable_cleanup(true);
    file.persist_noclobber(long_path(to)).map_err(|e| {
        // A refusal leaves the file marked "temporary"; this gives it its own attributes back.
        let _ = fs::set_permissions(from, before);
        e.error
    })
}
#[cfg(not(any(unix, windows)))]
fn rename_new(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

/// `p` in the form Windows takes at any length. The standard library does this for its own calls.
#[cfg(windows)]
fn long_path(p: &Path) -> PathBuf {
    if p.as_os_str().len() < 240 {
        return p.to_owned();
    }
    match (p.parent().map(fs::canonicalize), p.file_name()) {
        (Some(Ok(dir)), Some(name)) => dir.join(name),
        _ => p.to_owned(),
    }
}

/// Lets two files change places in one step.
#[cfg(unix)]
fn swap(a: &Path, b: &Path) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    Ok(renameat_with(CWD, a, CWD, b, RenameFlags::EXCHANGE)?)
}
/// Windows has no such step.
#[cfg(not(unix))]
fn swap(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Puts the staged file at `target` and returns where the file that was there is now. That is a
/// name of its own: the staged file's name is written to by the next download, and what is there
/// may share its bytes with a copy in the bin, or be the only copy after a stop right here.
fn exchange(staged: &Path, target: &Path) -> io::Result<PathBuf> {
    if !cfg!(unix) {
        return Err(io::ErrorKind::Unsupported.into());
    }
    let held = held_name(target);
    fs::rename(staged, &held)?;
    match swap(&held, target) {
        Ok(()) => Ok(held),
        Err(e) => {
            fs::rename(&held, staged)?;
            Err(e)
        }
    }
}

/// A name next to `target` that no scan sees and nothing else uses.
fn held_name(target: &Path) -> PathBuf {
    let n = BIN_COUNTER.fetch_add(1, Ordering::Relaxed);
    target.with_file_name(format!("{}_{}_{n}{PART_SUFFIX}", now_ms(), std::process::id()))
}

/// Whether `name` is one [`held_name`] makes. A staged file is called after its target, and the folder
/// with a stopped transfer's chunks after the staged file: those are Wasl's own.
fn is_held_name(name: &str) -> bool {
    let number = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
    name.strip_suffix(PART_SUFFIX)
        .is_some_and(|n| n.split('_').count() == 3 && n.split('_').all(number))
}

/// `held` is a person's file that can't have its name back because of `e`: it gets a name that can
/// be seen, or stays where it is.
fn keep_beside(held: &Path, target: &Path, e: io::Error) -> io::Error {
    let to = beside(target);
    let at = match move_own(held, &to) {
        Ok(()) => to,
        Err(_) => held.to_owned(),
    };
    io::Error::new(
        e.kind(),
        format!("a file saved during the sync was kept as {}: {e}", at.display()),
    )
}

/// A test can take away the steps that not every disk has.
fn offered() -> io::Result<()> {
    #[cfg(test)]
    tests::ASKED.set(tests::ASKED.get() + 1);
    #[cfg(test)]
    if tests::PLAIN_DISK.get() {
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok(())
}

/// Whether `e` says that this disk or system doesn't know the step, not that the step failed. Linux
/// says "invalid argument" for a disk that doesn't, and macOS a code the standard library doesn't
/// name.
fn not_offered(e: &io::Error) -> bool {
    #[cfg(unix)]
    if let Some(code) = rustix::io::Errno::from_io_error(e) {
        use rustix::io::Errno;
        return [Errno::NOTSUP, Errno::OPNOTSUPP, Errno::NOSYS, Errno::INVAL].contains(&code);
    }
    e.kind() == io::ErrorKind::Unsupported
}

/// Whether the file at `p` is still the one seen as `seen`.
fn is_as_seen(p: &Path, seen: &FsEntry) -> io::Result<bool> {
    match fs::symlink_metadata(p) {
        Ok(m) => Ok(m.is_file() && m.len() == seen.size && mtime_ms(&m) == seen.mtime_ms),
        Err(e) if nothing_there(&e) => Ok(false),
        Err(e) => Err(e),
    }
}

/// What tells one saved state of a file from another.
type Stamp = (u64, FileTime);

fn stamp(p: &Path) -> io::Result<Stamp> {
    let m = fs::symlink_metadata(p)?;
    Ok((m.len(), FileTime::from_last_modification_time(&m)))
}

/// `held` is a file somebody saved in the moment it was exchanged for ours (`ours`, now at
/// `target`): they change places again and ours goes. If what comes out isn't ours, somebody saved
/// once more, and that newer file gets the name back in the same way.
fn put_back(held: &Path, target: &Path, ours: Stamp) -> io::Result<()> {
    let mut expected = ours;
    loop {
        let putting = stamp(held)?;
        match swap(held, target) {
            Ok(()) if stamp(held)? == expected => return fs::remove_file(held),
            Ok(()) => expected = putting,
            Err(e) if e.kind() == io::ErrorKind::NotFound => match move_new(held, target) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                done => return done,
            },
            Err(e) => return Err(e),
        }
    }
}

/// A name next to `target` for a file that can't have its own back.
fn beside(target: &Path) -> PathBuf {
    // Short enough to fit where a long name just fits.
    let part = |p: Option<&std::ffi::OsStr>| -> String {
        p.unwrap_or_default().to_string_lossy().chars().take(50).collect()
    };
    let ext = match part(target.extension()) {
        e if e.is_empty() => e,
        e => format!(".{e}"),
    };
    target.with_file_name(format!("{} (saved {}){ext}", part(target.file_stem()), now_ms()))
}

/// The end of an install: the new name is on disk. The entry is the staged file's own, read before
/// it took the name, so a file somebody saves over it right after is not taken for ours.
fn settled(target: &Path, new: FsEntry) -> FsEntry {
    if let Some(parent) = target.parent() {
        flush_dir(parent);
    }
    new
}

/// Writes `p`'s content to disk. Opened for writing, because Windows refuses to flush a handle
/// that can't write; nothing is changed or truncated.
fn flush_file(p: &Path) -> io::Result<()> {
    fs::OpenOptions::new().write(true).open(p)?.sync_all()
}

/// Writes a folder's entries (a new or renamed name) to disk where the platform lets a folder be
/// opened (Unix). Best effort: a folder that can't be flushed is not a failed install.
fn flush_dir(dir: &Path) {
    #[cfg(unix)]
    if let Ok(d) = fs::File::open(dir) {
        let _ = d.sync_all();
    }
    #[cfg(not(unix))]
    let _ = dir;
}

impl LocalFs for StdFs {
    fn list(&self, dir: &str) -> io::Result<Vec<FsEntry>> {
        self.list_with_parts(dir, &mut Vec::new())
    }

    fn list_with_parts(&self, dir: &str, parts: &mut Vec<FsEntry>) -> io::Result<Vec<FsEntry>> {
        let mut out = Vec::new();
        for item in fs::read_dir(self.path(dir)?)? {
            let item = item?;
            let Ok(name) = item.file_name().into_string() else {
                continue;
            }; // not UTF-8: cannot be synced
            if is_internal_name(&name) {
                if name.ends_with(PART_SUFFIX)
                    && let Ok(meta) = item.metadata()
                    && (meta.is_dir() || meta.is_file())
                {
                    parts.push(entry(name, &meta));
                }
                continue;
            }
            // Symlinks are not followed: a link could lead outside the pair folder.
            let ft = item.file_type()?;
            if ft.is_symlink() {
                continue;
            }
            let meta = match item.metadata() {
                Ok(m) => m,
                Err(e) if nothing_there(&e) => continue, // gone since it was listed
                Err(e) => return Err(e),
            };
            if meta.is_dir() || meta.is_file() {
                out.push(entry(name, &meta));
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    fn stat(&self, rel: &str) -> io::Result<Option<FsEntry>> {
        // A link (at any level) counts as nothing there: it is never synced.
        let p = match self.path(rel) {
            Ok(p) => p,
            Err(e) if e.kind() == io::ErrorKind::InvalidInput && check_rel(rel).is_ok() => return Ok(None),
            Err(e) => return Err(e),
        };
        match fs::symlink_metadata(&p) {
            Ok(m) if m.file_type().is_symlink() => Ok(None),
            Ok(m) => Ok(Some(entry(rel.rsplit('/').next().unwrap_or(rel).to_owned(), &m))),
            Err(e) if nothing_there(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn open_read(&self, rel: &str) -> io::Result<Box<dyn Read + Send>> {
        Ok(Box::new(fs::File::open(self.path(rel)?)?))
    }

    fn readable_path(&self, rel: &str) -> io::Result<ReadablePath> {
        Ok(ReadablePath::plain(self.path(rel)?))
    }

    fn staging_path(&self, rel: &str) -> io::Result<PathBuf> {
        let target = self.path(rel)?;
        let name = target.file_name().unwrap_or_default().to_string_lossy();
        // An earlier version used the name in full, which a disk that counts letters instead of bytes
        // takes: what a stopped run left there goes.
        for ending in [PART_SUFFIX, CIPHER_PART_SUFFIX] {
            if name.len() + ending.len() > MAX_NAME_BYTES {
                let _ = fs::remove_file(target.with_file_name(format!("{name}{ending}")));
            }
        }
        Ok(target.with_file_name(own_name(&name, PART_SUFFIX)))
    }

    fn install(&self, staged: &Path, rel: &str, mtime_ms: Option<i64>) -> io::Result<FsEntry> {
        let (target, new) = self.ready(staged, rel, mtime_ms)?;
        // Same folder: an atomic rename, so a crash leaves either the old state or the new file.
        // A rename only, never the copy fallback of `move_file`: the old file may share its bytes
        // with the bin copy (a hard link), and a copy would write through to both. The staged file
        // sits in the target's folder, so there is no other volume to cross. If the rename fails
        // (a program holds the target open) the error goes up and the next run tries again.
        fs::rename(staged, &target)?;
        Ok(settled(&target, new))
    }

    fn install_new(&self, staged: &Path, rel: &str, mtime_ms: Option<i64>) -> io::Result<FsEntry> {
        let (target, new) = self.ready(staged, rel, mtime_ms)?;
        moment!("before the swap");
        move_new(staged, &target)?;
        moment!("after the swap");
        Ok(settled(&target, new))
    }

    fn install_over(
        &self,
        staged: &Path,
        rel: &str,
        mtime_ms: Option<i64>,
        seen: &FsEntry,
        copy: Option<&str>,
    ) -> io::Result<Option<FsEntry>> {
        let (target, new) = self.ready(staged, rel, mtime_ms)?;
        let copy = copy.map(|c| self.bin_path(c)).transpose()?;
        let as_seen = |p: &Path| is_as_seen(p, seen);
        moment!("before the last look");
        if !as_seen(&target)? {
            return Ok(None);
        }
        let ours = stamp(staged)?;
        // The copy is a second name of the file being replaced: what is written into that file up
        // to the swap can be read there after it.
        let linked = copy
            .as_deref()
            .filter(|c| same_file::is_same_file(c, &target).unwrap_or(false));
        moment!("before the swap");
        match self.exchange(staged, &target) {
            // The two files changed places in one step, so what was replaced is there to look at.
            Ok(held) => {
                moment!("after the swap");
                if as_seen(&held).unwrap_or(false) {
                    let _ = fs::remove_file(held);
                    return Ok(Some(settled(&target, new)));
                }
                return match put_back(&held, &target, ours) {
                    Ok(()) => Ok(None),
                    Err(e) => Err(keep_beside(&held, &target, e)),
                };
            }
            Err(e) if not_offered(&e) => {}
            Err(e) => return Err(e),
        }
        // Here the swap can't hand back what it replaced. A program that put another file in the
        // place since the look above is not noticed: that is the gap left on Windows and on disks
        // that can't exchange two files.
        // The look comes again, because a refused step may have taken a while.
        if !as_seen(&target)? {
            return Ok(None);
        }
        moment!("after the last look");
        fs::rename(staged, &target)?;
        moment!("after the swap");
        if let Some(copy) = linked
            && !as_seen(copy).unwrap_or(true)
            && stamp(&target).is_ok_and(|now| now == ours)
        {
            let held = held_name(&target);
            if fs::hard_link(copy, &held).is_ok() && fs::rename(&held, &target).is_ok() {
                return Ok(None);
            }
            // What was saved is in the bin; the live file must not share its bytes.
            let _ = fs::remove_file(&held);
        }
        Ok(Some(settled(&target, new)))
    }

    fn mkdir(&self, rel: &str) -> io::Result<()> {
        let path = self.path(rel)?;
        match rel.is_empty() {
            true => fs::create_dir_all(path),
            false => self.make_dirs(&path),
        }
    }

    fn remove_file(&self, rel: &str) -> io::Result<()> {
        if rel.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the pair root is not a file",
            ));
        }
        fs::remove_file(self.path(rel)?)
    }

    fn remove_dir_if_empty(&self, rel: &str) -> io::Result<bool> {
        let p = self.path(rel)?;
        if rel.is_empty() {
            return Ok(false); // never the pair root
        }
        let entries: Vec<_> = match fs::read_dir(&p) {
            Ok(it) => it.collect::<io::Result<_>>()?,
            Err(e) if nothing_there(&e) => return Ok(false),
            Err(e) => return Err(e),
        };
        let leftovers: Vec<_> = entries
            .iter()
            .filter(|e| !is_internal_name(&e.file_name().to_string_lossy()))
            .collect();
        // What was taken aside is a person's, and may even be a folder.
        let held = |e: &fs::DirEntry| is_held_name(&e.file_name().to_string_lossy());
        if !leftovers.is_empty() || entries.iter().any(held) {
            return Ok(false);
        }
        for e in &entries {
            // A transfer that was stopped leaves its chunks in a folder of Wasl's own.
            let chunks = e.file_name().to_string_lossy().ends_with(crate::PART_SUFFIX)
                && e.file_type().is_ok_and(|t| t.is_dir());
            let _ = match chunks {
                true => fs::remove_dir_all(e.path()),
                false => fs::remove_file(e.path()),
            };
        }
        fs::remove_dir(&p)?;
        Ok(true)
    }

    fn held_files(&self, rel: &str) -> io::Result<Vec<FsEntry>> {
        let entries = match fs::read_dir(self.path(rel)?) {
            Ok(it) => it.collect::<io::Result<Vec<_>>>()?,
            Err(e) if nothing_there(&e) => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut held = Vec::new();
        for e in entries {
            let Ok(name) = e.file_name().into_string() else {
                continue;
            };
            if !is_held_name(&name) {
                continue;
            }
            match e.metadata() {
                Ok(m) if m.is_file() => held.push(entry(name, &m)),
                Ok(_) => {}
                Err(e) if nothing_there(&e) => {} // it has its name back
                Err(e) => return Err(e),
            }
        }
        Ok(held)
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        // `to` may name `from` itself on a folder that folds case or accents (`Foo.txt` →
        // `foo.txt` on Windows or macOS): a rename in place, only when it is that same file.
        let in_place =
            from != to && wasl_core::identity::same_name(from, to) && self.is_same_file(from, to)?;
        let (from, to) = (self.path(from)?, self.path(to)?);
        match in_place {
            true => fs::rename(from, to),
            false => move_own(&from, &to),
        }
    }

    fn is_same_file(&self, a: &str, b: &str) -> io::Result<bool> {
        let (pa, pb) = (self.path(a)?, self.path(b)?);
        if !pa.exists() || !pb.exists() {
            return Ok(false);
        }
        // Some network drives (WebDAV, some NAS) report every file as the same file: two names the
        // folder lists exactly are two entries, whatever the identity says.
        if a != b && listed_exactly(&pa) && listed_exactly(&pb) {
            return Ok(false);
        }
        same_file::is_same_file(pa, pb)
    }

    fn move_to_bin(&self, rel: &str) -> io::Result<String> {
        match self.to_bin(rel, None)? {
            (_, Moved::Saved) => Err(io::Error::other("the file was saved while it was moved")),
            (location, _) => Ok(location),
        }
    }

    fn bin_unless_saved(&self, rel: &str, seen: &FsEntry) -> io::Result<Option<String>> {
        let src = self.path(rel)?;
        if !is_as_seen(&src, seen)? {
            return Ok(None);
        }
        moment!("before the move to the bin");
        let (location, moved) = self.to_bin(rel, Some(seen))?;
        if moved == Moved::Saved {
            return Ok(None);
        }
        // What went is there to look at. If the name is taken again by now, that is a newer save,
        // and this one stays in the bin.
        let binned = self.bin_path(&location)?;
        if moved == Moved::Renamed
            && !is_as_seen(&binned, seen).unwrap_or(true)
            && move_own(&binned, &src).is_ok()
        {
            return Ok(None);
        }
        Ok(Some(location))
    }

    fn remove_unless_saved(&self, rel: &str, seen: &FsEntry) -> io::Result<bool> {
        let p = self.path(rel)?;
        if !is_as_seen(&p, seen)? {
            return Ok(false);
        }
        moment!("before the removal");
        remove_if(&p, |p| is_as_seen(p, seen))
    }

    fn bin_copy(&self, rel: &str) -> io::Result<Option<String>> {
        let src = self.path(rel)?;
        if rel.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the pair root cannot be binned",
            ));
        }
        match fs::symlink_metadata(&src) {
            Ok(m) if m.is_file() => {}
            Ok(_) => return Err(io::Error::new(io::ErrorKind::Unsupported, "not a plain file")),
            Err(e) if nothing_there(&e) => return Ok(None),
            Err(e) => return Err(e),
        }
        fs::create_dir_all(&self.bin_dir)?;
        let name = rel.rsplit('/').next().unwrap_or(rel);
        loop {
            let location = bin_location(name);
            let target = self.bin_path(&location)?;
            if fs::symlink_metadata(&target).is_err() {
                // A second name for the same bytes: the install renames a new file over `src`, and
                // the old content lives on under the bin's name. A copy where links aren't allowed.
                if fs::hard_link(&src, &target).is_err()
                    && let Err(e) = copy_whole(&src, &target).and_then(|_| flush_file(&target))
                {
                    let _ = fs::remove_file(&target);
                    return Err(e);
                }
                // The bin's name is on disk before the swap can take the old one away.
                flush_dir(&self.bin_dir);
                return Ok(Some(location));
            }
        }
    }

    fn restore_from_bin(&self, location: &str, rel: &str) -> io::Result<()> {
        let target = self.path(rel)?;
        if let Some(parent) = target.parent() {
            self.make_dirs(parent)?;
        }
        let binned = self.bin_path(location)?;
        match move_own(&binned, &target) {
            Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {}
            done => return done,
        }
        // The bin is on another volume: a copy next to the place first, then the name.
        let part = self.staging_path(rel)?;
        let done = copy_whole(&binned, &part).and_then(|_| move_new(&part, &target));
        if done.is_err() {
            let _ = fs::remove_file(&part);
            return done;
        }
        fs::remove_file(binned)
    }

    fn purge_from_bin(&self, location: &str) -> io::Result<()> {
        match fs::remove_file(self.bin_path(location)?) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;

    type Saves = HashMap<&'static str, Box<dyn FnOnce()>>;
    thread_local! {
        static SAVES: RefCell<Saves> = RefCell::default();
        pub(super) static PLAIN_DISK: Cell<bool> = const { Cell::new(false) };
        /// How often the disk was asked for such a step.
        pub(super) static ASKED: Cell<u32> = const { Cell::new(0) };
        /// The bin is on another disk than the folder.
        pub(super) static OTHER_DISK: Cell<bool> = const { Cell::new(false) };
    }

    /// Called by the code under test at each named point.
    pub(super) fn reached(point: &'static str) {
        let save = SAVES.with_borrow_mut(|s| s.remove(point));
        if let Some(save) = save {
            save();
        }
    }
    fn at(point: &'static str, save: impl FnOnce() + 'static) {
        SAVES.with_borrow_mut(|s| s.insert(point, Box::new(save)));
    }

    struct Folder {
        fs: StdFs,
        root: PathBuf,
        _dir: tempfile::TempDir,
    }
    impl Folder {
        fn new() -> Folder {
            let dir = tempfile::tempdir().unwrap();
            let (root, bin) = (dir.path().join("folder"), dir.path().join("bin"));
            fs::create_dir_all(&root).unwrap();
            Folder {
                fs: StdFs::new(&root, &bin),
                root,
                _dir: dir,
            }
        }
        fn staged(&self, rel: &str) -> PathBuf {
            let staged = self.fs.staging_path(rel).unwrap();
            fs::write(&staged, "arrived").unwrap();
            staged
        }
        fn read(&self, rel: &str) -> String {
            fs::read_to_string(self.root.join(rel)).unwrap()
        }
        fn names(&self) -> Vec<String> {
            let mut names: Vec<_> = fs::read_dir(&self.root)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        }
        fn can_exchange(&self) -> bool {
            let (x, y) = (self.root.join("x"), self.root.join("y"));
            fs::write(&x, "x").unwrap();
            fs::write(&y, "y").unwrap();
            let can = offered().and_then(|()| swap(&x, &y)).is_ok();
            assert_eq!(can, self.read("x") == "y");
            fs::remove_file(x).unwrap();
            fs::remove_file(y).unwrap();
            can
        }
        /// Replaces `a.txt`, which holds "earlier" and is years old, with "arrived".
        fn replace(&self) -> io::Result<Option<FsEntry>> {
            let a = self.root.join("a.txt");
            fs::write(&a, "earlier").unwrap();
            filetime::set_file_mtime(&a, FileTime::from_unix_time(1_700_000_000, 0)).unwrap();
            let seen = self.fs.stat("a.txt").unwrap().unwrap();
            let copy = self.fs.bin_copy("a.txt").unwrap();
            let staged = self.staged("a.txt");
            self.fs
                .install_over(&staged, "a.txt", Some(1_700_000_500_000), &seen, copy.as_deref())
        }
    }

    /// A program that writes into the file that is there.
    fn write_into(p: &Path, text: &'static str) -> impl FnOnce() + 'static {
        let p = p.to_owned();
        move || fs::write(p, text).unwrap()
    }
    /// A program that writes a new file and renames it over the one that is there.
    fn save_over(p: &Path, text: &'static str) -> impl FnOnce() + 'static {
        let p = p.to_owned();
        move || {
            let new = p.with_extension("new");
            fs::write(&new, text).unwrap();
            fs::rename(new, p).unwrap();
        }
    }

    /// The system's copy may end at the size the disk lists, which can be an old one (#214).
    #[test]
    fn a_copy_that_ended_early_is_finished() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("a.bin"), dir.path().join("b.bin"));
        let all: Vec<u8> = (0..200_000u32).map(|i| i as u8).collect();
        fs::write(&from, &all).unwrap();
        for early in [0, 4096, all.len()] {
            fs::write(&to, &all[..early]).unwrap();
            copy_from(&from, &to, early as u64).unwrap();
            assert!(fs::read(&to).unwrap() == all, "ended after {early}");
        }
        copy_whole(&from, &to).unwrap();
        assert!(fs::read(&to).unwrap() == all);
    }

    #[test]
    fn a_file_made_right_before_a_new_one_takes_its_name_stays() {
        let f = Folder::new();
        let staged = f.staged("a.txt");
        for (plain, point) in [
            (false, "after the look"),
            (false, "before the swap"),
            (true, "before the swap"),
        ] {
            PLAIN_DISK.set(plain);
            at(point, write_into(&f.root.join("a.txt"), "by hand"));
            let err = f.fs.install_new(&staged, "a.txt", None).unwrap_err();
            assert_eq!(io::ErrorKind::AlreadyExists, err.kind(), "{err}");
            assert_eq!("by hand", f.read("a.txt"));
            assert_eq!("arrived", fs::read_to_string(&staged).unwrap());
            fs::remove_file(f.root.join("a.txt")).unwrap();
        }
        f.fs.install_new(&staged, "a.txt", None).unwrap();
        assert_eq!("arrived", f.read("a.txt"));
    }

    /// The disk says what one name is: `A.txt` and `a.txt` are where it folds case.
    #[test]
    fn another_spelling_of_the_name_is_the_same_place_where_the_disk_says_so() {
        for plain in [false, true] {
            PLAIN_DISK.set(plain);
            for (theirs, arriving) in [("A.txt", "a.txt"), ("CAF\u{c9}.txt", "caf\u{e9}.txt")] {
                let f = Folder::new();
                let staged = f.staged(arriving);
                let point = if plain {
                    "before the swap"
                } else {
                    "after the look"
                };
                at(point, write_into(&f.root.join(theirs), "by hand"));
                let done = f.fs.install_new(&staged, arriving, None);
                assert_eq!("by hand", f.read(theirs));
                match done {
                    // Both names are there, so they are two places.
                    Ok(new) => {
                        let folds = cfg!(any(windows, target_os = "macos"));
                        assert!(!folds, "{arriving} beside {theirs}");
                        assert_eq!("arrived", f.read(&new.name));
                    }
                    Err(e) => assert_eq!(io::ErrorKind::AlreadyExists, e.kind(), "{e}"),
                }
            }
        }
    }

    #[test]
    fn a_save_right_after_the_swap_is_not_taken_for_the_file_that_was_put_there() {
        let f = Folder::new();
        let a = f.root.join("a.txt");
        let staged = f.staged("a.txt");
        at("after the swap", save_over(&a, "by hand"));
        let new =
            f.fs.install_new(&staged, "a.txt", Some(1_700_000_500_000))
                .unwrap();
        assert_eq!((7, 1_700_000_500_000), (new.size, new.mtime_ms));
        assert_eq!("by hand", f.read("a.txt"));
        at("after the swap", save_over(&a, "by hand"));
        let new = f.replace().unwrap().unwrap();
        assert_eq!((7, 1_700_000_500_000), (new.size, new.mtime_ms));
        assert_eq!("by hand", f.read("a.txt"));
    }

    #[test]
    fn a_file_nobody_touched_is_replaced_and_kept_in_the_bin() {
        for plain in [false, true] {
            PLAIN_DISK.set(plain);
            let f = Folder::new();
            assert_eq!(7, f.replace().unwrap().unwrap().size);
            assert_eq!("arrived", f.read("a.txt"));
            assert_eq!(vec!["a.txt"], f.names());
            let kept = fs::read_dir(&f.fs.bin_dir).unwrap().next().unwrap().unwrap();
            assert_eq!("earlier", fs::read_to_string(kept.path()).unwrap());
        }
    }

    #[test]
    fn a_file_saved_after_its_bin_copy_is_not_replaced() {
        for plain in [false, true] {
            PLAIN_DISK.set(plain);
            for point in ["before the last look", "before the swap"] {
                let f = Folder::new();
                let a = f.root.join("a.txt");
                at(point, write_into(&a, "by hand!"));
                assert_eq!(None, f.replace().unwrap(), "{plain} {point}");
                assert_eq!("by hand!", f.read("a.txt"), "{plain} {point}");

                let f = Folder::new();
                let a = f.root.join("a.txt");
                at(point, save_over(&a, "by hand!"));
                assert_eq!(None, f.replace().unwrap(), "{plain} {point}");
                assert_eq!("by hand!", f.read("a.txt"), "{plain} {point}");
            }
        }
    }

    #[test]
    fn a_file_saved_in_the_moment_it_is_deleted_stays() {
        for (over, saved) in [(false, true), (true, true), (false, false)] {
            let f = Folder::new();
            let a = f.root.join("a.txt");
            fs::write(&a, "earlier").unwrap();
            filetime::set_file_mtime(&a, FileTime::from_unix_time(1_700_000_000, 0)).unwrap();
            let seen = f.fs.stat("a.txt").unwrap().unwrap();
            match (saved, over) {
                (false, _) => {}
                (_, true) => at("before the move to the bin", save_over(&a, "by hand")),
                (_, false) => at("before the move to the bin", write_into(&a, "by hand")),
            }
            let gone = f.fs.bin_unless_saved("a.txt", &seen).unwrap();
            assert_eq!(!saved, gone.is_some());
            assert_eq!(!saved, f.names().is_empty());
            assert!(!saved || f.read("a.txt") == "by hand");
        }
    }

    /// With the bin on another disk a copy goes there, and only the file that was copied is removed.
    #[test]
    fn a_file_saved_while_it_is_copied_or_removed_stays() {
        OTHER_DISK.set(true);
        let f = Folder::new();
        let a = f.root.join("a.txt");
        let place = |over| -> Box<dyn FnOnce()> {
            match over {
                true => Box::new(save_over(&a, "by hand")),
                false => Box::new(write_into(&a, "by hand")),
            }
        };
        let old = || {
            fs::write(&a, "earlier").unwrap();
            filetime::set_file_mtime(&a, FileTime::from_unix_time(1_700_000_000, 0)).unwrap();
            f.fs.stat("a.txt").unwrap().unwrap()
        };
        let binned = || fs::read_dir(&f.fs.bin_dir).unwrap().count();
        for over in [false, true] {
            for point in ["before the move to the bin", "after the copy to the bin"] {
                let seen = old();
                at(point, place(over));
                assert_eq!(None, f.fs.bin_unless_saved("a.txt", &seen).unwrap(), "{point}");
                assert_eq!("by hand", f.read("a.txt"), "{point}");
                assert_eq!((vec!["a.txt".to_owned()], 0), (f.names(), binned()), "{point}");
            }

            let seen = old();
            at("before the removal", place(over));
            assert!(!f.fs.remove_unless_saved("a.txt", &seen).unwrap());
            assert_eq!("by hand", f.read("a.txt"));
            assert_eq!(vec!["a.txt"], f.names());
        }
        let seen = old();
        assert!(f.fs.remove_unless_saved("a.txt", &seen).unwrap());
        assert!(f.names().is_empty());
        let seen = old();
        assert!(f.fs.bin_unless_saved("a.txt", &seen).unwrap().is_some());
        assert_eq!((0, 1), (f.names().len(), binned()));
    }

    /// The staged file's name is written to by the next download: nothing a person needs may be
    /// there, whatever stops the swap.
    #[test]
    fn a_stop_right_after_the_swap_leaves_nothing_the_next_download_writes_into() {
        for point in ["nowhere", "after the swap"] {
            let f = Folder::new();
            let a = f.root.join("a.txt");
            let save = if f.can_exchange() {
                "before the swap"
            } else {
                "after the last look"
            };
            at(save, write_into(&a, "by hand!"));
            if point == "after the swap" {
                at(point, || panic!("stopped"));
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f.replace())).unwrap_err();
            } else {
                f.replace().unwrap();
            }
            fs::write(f.fs.staging_path("a.txt").unwrap(), "next one").unwrap();
            let kept = fs::read_dir(&f.fs.bin_dir).unwrap().next().unwrap().unwrap();
            assert_eq!("by hand!", fs::read_to_string(kept.path()).unwrap(), "{point}");
        }
    }

    /// Another program has the new file open and doesn't share it, so the save can't go back.
    #[cfg(windows)]
    #[test]
    fn a_save_that_cannot_go_back_stays_in_the_bin() {
        use std::os::windows::fs::OpenOptionsExt;
        let f = Folder::new();
        let a = f.root.join("a.txt");
        at("after the last look", write_into(&a, "by hand!"));
        let busy = std::rc::Rc::new(RefCell::new(None));
        let (slot, place) = (busy.clone(), a.clone());
        at("after the swap", move || {
            let file = fs::OpenOptions::new().read(true).share_mode(1).open(place);
            *slot.borrow_mut() = Some(file.unwrap());
        });
        assert!(f.replace().unwrap().is_some());
        assert_eq!(vec!["a.txt"], f.names());
        let kept = fs::read_dir(&f.fs.bin_dir).unwrap().next().unwrap().unwrap();
        assert_eq!("by hand!", fs::read_to_string(kept.path()).unwrap());
        drop(busy);
    }

    /// Hidden, read-only or a folder's own icon: a rename leaves a person's file as it is.
    #[cfg(windows)]
    #[test]
    fn a_rename_keeps_the_attributes() {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        let f = Folder::new();
        const HIDDEN: u32 = 2;
        let a = f.root.join("a.txt");
        fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .attributes(HIDDEN)
            .open(a)
            .unwrap();
        f.fs.rename("a.txt", "b.txt").unwrap();
        let now = fs::metadata(f.root.join("b.txt")).unwrap().file_attributes();
        assert_eq!(HIDDEN, now & HIDDEN);
    }

    #[cfg(unix)]
    #[test]
    fn every_way_to_say_not_supported_is_understood() {
        use rustix::io::Errno;
        for code in [Errno::NOTSUP, Errno::OPNOTSUPP, Errno::NOSYS, Errno::INVAL] {
            assert!(not_offered(&code.into()), "{code}");
        }
        for code in [Errno::EXIST, Errno::NOENT, Errno::ACCESS, Errno::XDEV] {
            assert!(!not_offered(&code.into()), "{code}");
        }
    }

    /// Where two files can't change places, a save into the old file is found after the swap.
    #[test]
    fn a_save_into_the_old_file_after_the_last_look_is_put_back() {
        PLAIN_DISK.set(true);
        let f = Folder::new();
        let a = f.root.join("a.txt");
        at("after the last look", write_into(&a, "by hand!"));
        assert_eq!(None, f.replace().unwrap());
        assert_eq!("by hand!", f.read("a.txt"));
        assert_eq!(vec!["a.txt"], f.names());
    }

    /// Saved right before the swap and once more right after it: the later one is there.
    #[test]
    fn the_last_of_two_saves_around_the_swap_stays() {
        for plain in [false, true] {
            PLAIN_DISK.set(plain);
            let f = Folder::new();
            let a = f.root.join("a.txt");
            let point = if f.can_exchange() {
                "before the swap"
            } else {
                "after the last look"
            };
            at(point, write_into(&a, "first save"));
            at("after the swap", save_over(&a, "second save"));
            f.replace().unwrap();
            assert_eq!("second save", f.read("a.txt"));
            assert_eq!(vec!["a.txt"], f.names());
        }
    }

    #[test]
    fn a_long_path_is_no_obstacle() {
        let f = Folder::new();
        let dir = ["a long folder name of about fifty letters, or so"; 6].join("/");
        f.fs.mkdir(&dir).unwrap();
        let rel = format!("{dir}/a.txt");
        let staged = f.staged(&rel);
        f.fs.install_new(&staged, &rel, None).unwrap();
        assert_eq!("arrived", f.read(&rel));
        let staged = f.staged(&rel);
        let err = f.fs.install_new(&staged, &rel, None).unwrap_err();
        assert_eq!(io::ErrorKind::AlreadyExists, err.kind(), "{err}");
    }

    /// Asking takes two renames where the answer is no.
    #[test]
    fn a_folder_is_asked_once_whether_two_files_can_change_places() {
        PLAIN_DISK.set(true);
        let f = Folder::new();
        ASKED.set(0);
        f.replace().unwrap().unwrap();
        f.replace().unwrap().unwrap();
        PLAIN_DISK.set(false);
        assert_eq!((1, "arrived"), (ASKED.get(), &*f.read("a.txt")));
    }

    /// Some backup programs skip files with that mark.
    #[cfg(windows)]
    #[test]
    fn a_refused_new_file_is_not_left_marked_temporary() {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        let f = Folder::new();
        let staged = f.staged("a.txt");
        let mut how = fs::OpenOptions::new();
        // Another program has it open and lets nobody move it.
        let open = how.read(true).share_mode(3).open(&staged).unwrap();
        assert!(f.fs.install_new(&staged, "a.txt", None).is_err());
        drop(open);
        assert_eq!(0, fs::metadata(&staged).unwrap().file_attributes() & 0x100);
        f.fs.install(&staged, "a.txt", None).unwrap();
        assert_eq!("arrived", f.read("a.txt"));
    }
}
