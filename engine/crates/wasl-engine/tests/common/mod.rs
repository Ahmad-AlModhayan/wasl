//! A test world: a real temp folder, the in-memory Drive, a controllable clock and device state.
#![allow(dead_code)]

use async_trait::async_trait;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use wasl_core::RemoteEntry;
use wasl_core::conditions::{Conditions, DeviceState};
use wasl_engine::{
    Clock, Engine, EngineConfig, Environment, Listing, MemoryRemote, Progress, ProgressFn, Remote,
    RemoteInfo, UploadSpec, Whereabouts,
};
use wasl_fs::{LocalFs, StdFs};
use wasl_store::{Pair, SharedStore, Store};

pub struct TestClock(pub AtomicI64);

impl Clock for TestClock {
    fn now_ms(&self) -> i64 {
        self.0.fetch_add(1, Ordering::Relaxed)
    }
    fn stamp(&self) -> String {
        "2026-10-20 09-00".into()
    }
}

impl TestClock {
    pub fn advance(&self, ms: i64) {
        self.0.fetch_add(ms, Ordering::Relaxed);
    }
}

pub struct TestEnv {
    pub root: PathBuf,
    pub bin: PathBuf,
    /// Where an app holds each pair's bin; the pair here has its own in `bin`.
    pub bins: PathBuf,
    pub remote: Arc<dyn Remote>,
    pub device: Mutex<DeviceState>,
    /// Set to make every file open slow and counted (a phone's shared storage, to stop mid-way).
    pub slow_opens: Mutex<Option<Arc<SlowOpens>>>,
    /// Set to make the pair's folder fold case and accents on any host (see [`Folding`]).
    pub folding: Mutex<Option<Folding>>,
    /// Set to make the swap of a new file into a folding folder fail (a phone's provider refusing).
    pub failing_swaps: Arc<AtomicBool>,
    /// Set to make the folder refuse names as Windows does, on any host (see [`WindowsNamesFs`]).
    pub windows_names: Mutex<bool>,
    /// Set to make the folder refuse names as Windows does but say nothing of it to the mapper, so
    /// a name reaches the disk unmapped and is refused there (see [`refusing_windows_names_fs`]).
    pub unmapped_windows_names: Mutex<bool>,
}

impl Environment for TestEnv {
    fn bin_root(&self) -> Option<PathBuf> {
        Some(self.bins.clone())
    }
    fn local_fs(&self, _pair: &Pair) -> wasl_engine::Result<Arc<dyn LocalFs>> {
        let fs = Arc::new(StdFs::new(&self.root, &self.bin));
        if *self.windows_names.lock().unwrap() {
            return Ok(windows_names_fs(fs));
        }
        if *self.unmapped_windows_names.lock().unwrap() {
            return Ok(refusing_windows_names_fs(fs));
        }
        if let Some(folding) = *self.folding.lock().unwrap() {
            return Ok(Arc::new(FoldedFs {
                inner: fs,
                root: self.root.clone(),
                folding,
                failing_swaps: self.failing_swaps.clone(),
            }));
        }
        Ok(match self.slow_opens.lock().unwrap().clone() {
            Some(slow) => Arc::new(SlowOpenFs { inner: fs, slow }),
            None => fs,
        })
    }
    fn remote(&self, _pair: &Pair) -> wasl_engine::Result<Arc<dyn Remote>> {
        Ok(self.remote.clone())
    }
    fn device_state(&self) -> DeviceState {
        self.device.lock().unwrap().clone()
    }
}

pub mod kill;

pub struct World {
    pub config: EngineConfig,
    pub dir: tempfile::TempDir,
    pub drive: Arc<MemoryRemote>,
    pub env: Arc<TestEnv>,
    pub clock: Arc<TestClock>,
    pub engine: Engine,
    pub pair_id: String,
    /// The most bytes any progress snapshot showed done, and that snapshot's total.
    pub most_done: Arc<Mutex<(u64, u64)>>,
}

pub const PAIR: &str = "p1";
/// This device's id in every world whose config names none, as the daemon passes it: agent
/// changes are written to the op-log under it (ADR-0002).
pub const DEVICE: &str = "WASL-0123-4567-89AB-CDEF-GHJK-MNPQ-RSTV";

/// Wraps the world's in-memory Drive (to slow it down, make it hang…).
pub type Wrap = Box<dyn FnOnce(Arc<MemoryRemote>) -> Arc<dyn Remote>>;
pub const DAY: i64 = 24 * 3600 * 1000;

impl World {
    pub fn new() -> World {
        Self::with(|_| {}, None)
    }

    /// A world whose pair is adjusted by `edit`; `wrap` wraps the in-memory Drive.
    pub fn with(edit: impl FnOnce(&mut Pair), wrap: Option<Wrap>) -> World {
        Self::with_config(
            edit,
            wrap,
            EngineConfig {
                device_name: "Pixel".into(),
                ..EngineConfig::default()
            },
        )
    }

    pub fn with_config(edit: impl FnOnce(&mut Pair), wrap: Option<Wrap>, config: EngineConfig) -> World {
        Self::on_drive(Arc::new(MemoryRemote::new()), edit, wrap, config)
    }

    /// A world for another device whose pair syncs with this world's Drive folder.
    pub fn another_device(&self, folding: Option<Folding>) -> World {
        let w = Self::on_drive(
            self.drive.clone(),
            |_| {},
            None,
            EngineConfig {
                device_name: "Phone".into(),
                ..EngineConfig::default()
            },
        );
        *w.env.folding.lock().unwrap() = folding;
        w
    }

    fn on_drive(
        drive: Arc<MemoryRemote>,
        edit: impl FnOnce(&mut Pair),
        wrap: Option<Wrap>,
        mut config: EngineConfig,
    ) -> World {
        config.device_id.get_or_insert_with(|| DEVICE.into());
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("pair");
        std::fs::create_dir_all(&root).unwrap();
        let folder = drive.mkdirs("Sync");
        let env = Arc::new(TestEnv {
            root,
            bin: dir.path().join("bin"),
            bins: dir.path().join("bins"),
            remote: match wrap {
                Some(w) => w(drive.clone()),
                None => drive.clone(),
            },
            device: Mutex::new(DeviceState::unrestricted()),
            slow_opens: Mutex::new(None),
            folding: Mutex::new(None),
            failing_swaps: Arc::default(),
            windows_names: Mutex::new(false),
            unmapped_windows_names: Mutex::new(false),
        });
        let store = SharedStore::new(Store::open_in_memory().unwrap());
        let mut pair = Pair::new(PAIR, "Sync", env.root.to_str().unwrap());
        pair.drive_folder_id = Some(folder);
        pair.remote_path = "My Drive/Sync".into();
        pair.account_id = Some("me@example.com".into());
        pair.conditions = Conditions::none();
        edit(&mut pair);
        store.lock().create_pair(&pair).unwrap();
        let clock = Arc::new(TestClock(AtomicI64::new(1_760_000_000_000)));
        let most_done: Arc<Mutex<(u64, u64)>> = Arc::default();
        let listener = {
            let most_done = most_done.clone();
            Arc::new(move |p: &Progress| {
                let mut m = most_done.lock().unwrap();
                if p.bytes_done >= m.0 {
                    *m = (p.bytes_done, p.bytes_total);
                }
            })
        };
        let engine = Engine::new(store, env.clone(), clock.clone(), config.clone(), Some(listener));
        World {
            config,
            dir,
            drive,
            env,
            clock,
            engine,
            pair_id: PAIR.into(),
            most_done,
        }
    }

    /// The process dies and starts again: a new engine over the same store, folder and Drive,
    /// stopping where `fault` says (none: runs to the end). Runs a killed process left open are
    /// closed, as the app does at start-up.
    pub fn reopen(&mut self, fault: Option<Arc<wasl_engine::fault::FaultPlan>>) {
        let store = self.engine.store().clone();
        let mut engine = Engine::new(
            store,
            self.env.clone(),
            self.clock.clone(),
            self.config.clone(),
            None,
        );
        if let Some(plan) = fault {
            engine = engine.with_fault_plan(plan);
        }
        engine.recover().unwrap();
        self.engine = engine;
    }

    pub fn path(&self, rel: &str) -> PathBuf {
        self.env.root.join(rel)
    }

    pub fn write(&self, rel: &str, content: &str) {
        let p = self.path(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, content).unwrap();
        // Distinct modification times, like real edits seconds apart.
        let t = filetime::FileTime::from_unix_time(1_760_000_000 + (self.clock.now_ms() % 1_000_000), 0);
        filetime::set_file_mtime(&p, t).unwrap();
    }

    pub fn read(&self, rel: &str) -> Option<String> {
        std::fs::read_to_string(self.path(rel)).ok()
    }

    pub fn remove(&self, rel: &str) {
        std::fs::remove_file(self.path(rel)).unwrap();
    }

    /// Every local file under the pair as path → content (part files excluded).
    pub fn local_files(&self) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        walk(&self.env.root, "", &mut out);
        out
    }

    /// Every Drive file under the pair's folder as path → content.
    pub fn drive_files(&self) -> BTreeMap<String, String> {
        self.drive
            .files()
            .into_iter()
            .filter_map(|(k, v)| {
                k.strip_prefix("Sync/")
                    .map(|k| (k.to_owned(), String::from_utf8(v).unwrap()))
            })
            .collect()
    }

    pub fn put_drive(&self, rel: &str, content: &str) -> String {
        self.drive.put_file(&format!("Sync/{rel}"), content.as_bytes())
    }

    pub fn pair(&self) -> Pair {
        self.engine
            .store()
            .lock()
            .get_pair(&self.pair_id)
            .unwrap()
            .unwrap()
    }

    pub fn set_pair(&self, edit: impl FnOnce(&mut Pair)) {
        let mut p = self.pair();
        edit(&mut p);
        let s = self.engine.store().lock();
        s.update_pair(&p).unwrap();
        s.set_pair_status(&p.id, &p.status).unwrap();
    }

    pub async fn sync(&self) -> wasl_engine::RunOutcome {
        self.engine
            .sync(&self.pair_id, wasl_engine::Trigger::Manual)
            .await
    }

    /// Syncs, approving the first-merge stop as the preview would.
    pub async fn sync_from_preview(&self) -> wasl_engine::RunOutcome {
        self.engine
            .sync(&self.pair_id, wasl_engine::Trigger::Preview)
            .await
    }
}

fn walk(dir: &Path, prefix: &str, out: &mut BTreeMap<String, String>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.ends_with(".wasl-part") {
            continue;
        }
        let rel = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        if e.file_type().unwrap().is_dir() {
            walk(&e.path(), &rel, out);
        } else {
            out.insert(rel, std::fs::read_to_string(e.path()).unwrap_or_default());
        }
    }
}

pub fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

/// A remote whose first upload finds the device file saved again by another app: just before it
/// reads the file (`before`) and/or just after (`after`).
pub struct Saving {
    pub inner: Arc<MemoryRemote>,
    pub saves: Mutex<Option<(Option<&'static str>, Option<&'static str>)>>,
}

#[async_trait]
impl Remote for Saving {
    async fn list_subtree(&self, root_id: &str, drive_id: Option<&str>) -> wasl_drive::Result<Listing> {
        self.inner.list_subtree(root_id, drive_id).await
    }
    async fn download(
        &self,
        entry: &RemoteEntry,
        dest: &Path,
        progress: ProgressFn<'_>,
    ) -> wasl_drive::Result<()> {
        self.inner.download(entry, dest, progress).await
    }
    async fn export(
        &self,
        entry: &RemoteEntry,
        mime: &str,
        dest: &Path,
        progress: ProgressFn<'_>,
    ) -> wasl_drive::Result<()> {
        self.inner.export(entry, mime, dest, progress).await
    }
    async fn upload(&self, spec: UploadSpec<'_>, progress: ProgressFn<'_>) -> wasl_drive::Result<RemoteInfo> {
        let saves = self.saves.lock().unwrap().take();
        let src = spec.src.to_path_buf();
        if let Some((Some(before), _)) = saves {
            std::fs::write(&src, before).unwrap();
        }
        let info = self.inner.upload(spec, progress).await;
        if let Some((_, Some(after))) = saves {
            std::fs::write(&src, after).unwrap();
        }
        info
    }
    async fn current(&self, id: &str) -> wasl_drive::Result<Option<RemoteInfo>> {
        self.inner.current(id).await
    }
    async fn whereabouts(&self, id: &str) -> wasl_drive::Result<Whereabouts> {
        self.inner.whereabouts(id).await
    }
    async fn create_folder(&self, parent_id: &str, name: &str) -> wasl_drive::Result<RemoteInfo> {
        self.inner.create_folder(parent_id, name).await
    }
    async fn trash(&self, id: &str) -> wasl_drive::Result<()> {
        self.inner.trash(id).await
    }
    async fn untrash(&self, id: &str) -> wasl_drive::Result<()> {
        self.inner.untrash(id).await
    }
}

/// A remote whose uploads of the file named `name` go wrong after the device file was read: the
/// first `damaged` of them store altered bytes (a transfer Drive received damaged), and with
/// `delete_after` the device file is deleted once its first upload is done.
pub struct Damaging {
    pub inner: Arc<MemoryRemote>,
    pub name: &'static str,
    pub damaged: Mutex<usize>,
    pub delete_after: Mutex<bool>,
}

impl Damaging {
    pub fn wrap(name: &'static str, damaged: usize, delete_after: bool) -> Wrap {
        Box::new(move |m| {
            Arc::new(Damaging {
                inner: m,
                name,
                damaged: Mutex::new(damaged),
                delete_after: Mutex::new(delete_after),
            })
        })
    }
}

#[async_trait]
impl Remote for Damaging {
    async fn list_subtree(&self, root_id: &str, drive_id: Option<&str>) -> wasl_drive::Result<Listing> {
        self.inner.list_subtree(root_id, drive_id).await
    }
    async fn download(
        &self,
        entry: &RemoteEntry,
        dest: &Path,
        progress: ProgressFn<'_>,
    ) -> wasl_drive::Result<()> {
        self.inner.download(entry, dest, progress).await
    }
    async fn export(
        &self,
        entry: &RemoteEntry,
        mime: &str,
        dest: &Path,
        progress: ProgressFn<'_>,
    ) -> wasl_drive::Result<()> {
        self.inner.export(entry, mime, dest, progress).await
    }
    async fn upload(&self, spec: UploadSpec<'_>, progress: ProgressFn<'_>) -> wasl_drive::Result<RemoteInfo> {
        if spec.name != self.name {
            return self.inner.upload(spec, progress).await;
        }
        let src = spec.src.to_path_buf();
        let damage = {
            let mut n = self.damaged.lock().unwrap();
            let d = *n > 0;
            *n = n.saturating_sub(1);
            d
        };
        let info = if damage {
            let mut bytes = std::fs::read(&src).unwrap();
            bytes.extend_from_slice(b" (damaged)");
            let altered = src.with_extension("damaged");
            std::fs::write(&altered, bytes).unwrap();
            let info = self
                .inner
                .upload(
                    UploadSpec {
                        src: &altered,
                        ..spec
                    },
                    progress,
                )
                .await;
            let _ = std::fs::remove_file(&altered);
            info
        } else {
            self.inner.upload(spec, progress).await
        };
        if std::mem::take(&mut *self.delete_after.lock().unwrap()) {
            std::fs::remove_file(&src).unwrap();
        }
        info
    }
    async fn current(&self, id: &str) -> wasl_drive::Result<Option<RemoteInfo>> {
        self.inner.current(id).await
    }
    async fn whereabouts(&self, id: &str) -> wasl_drive::Result<Whereabouts> {
        self.inner.whereabouts(id).await
    }
    async fn create_folder(&self, parent_id: &str, name: &str) -> wasl_drive::Result<RemoteInfo> {
        self.inner.create_folder(parent_id, name).await
    }
    async fn trash(&self, id: &str) -> wasl_drive::Result<()> {
        self.inner.trash(id).await
    }
    async fn untrash(&self, id: &str) -> wasl_drive::Result<()> {
        self.inner.untrash(id).await
    }
}

/// A remote that delays every transfer, or hangs forever on downloads, to exercise cancellation,
/// resume and the stall watchdog.
pub struct Slow {
    pub inner: Arc<MemoryRemote>,
    pub delay: Duration,
    pub hang_downloads: bool,
    /// Listing never answers, as a Drive call stuck past every timeout would.
    pub hang_listing: bool,
}

#[async_trait]
impl Remote for Slow {
    async fn list_subtree(&self, root_id: &str, drive_id: Option<&str>) -> wasl_drive::Result<Listing> {
        if self.hang_listing {
            std::future::pending::<()>().await;
        }
        self.inner.list_subtree(root_id, drive_id).await
    }
    async fn download(
        &self,
        entry: &RemoteEntry,
        dest: &Path,
        progress: ProgressFn<'_>,
    ) -> wasl_drive::Result<()> {
        if self.hang_downloads {
            std::future::pending::<()>().await;
        }
        tokio::time::sleep(self.delay).await;
        self.inner.download(entry, dest, progress).await
    }
    async fn export(
        &self,
        entry: &RemoteEntry,
        mime: &str,
        dest: &Path,
        progress: ProgressFn<'_>,
    ) -> wasl_drive::Result<()> {
        self.inner.export(entry, mime, dest, progress).await
    }
    async fn upload(&self, spec: UploadSpec<'_>, progress: ProgressFn<'_>) -> wasl_drive::Result<RemoteInfo> {
        tokio::time::sleep(self.delay).await;
        self.inner.upload(spec, progress).await
    }
    async fn current(&self, id: &str) -> wasl_drive::Result<Option<RemoteInfo>> {
        self.inner.current(id).await
    }
    async fn whereabouts(&self, id: &str) -> wasl_drive::Result<Whereabouts> {
        tokio::time::sleep(self.delay).await;
        self.inner.whereabouts(id).await
    }
    async fn create_folder(&self, parent_id: &str, name: &str) -> wasl_drive::Result<RemoteInfo> {
        self.inner.create_folder(parent_id, name).await
    }
    async fn trash(&self, id: &str) -> wasl_drive::Result<()> {
        tokio::time::sleep(self.delay).await;
        self.inner.trash(id).await
    }
    async fn untrash(&self, id: &str) -> wasl_drive::Result<()> {
        self.inner.untrash(id).await
    }
}

/// How slow each file open is, and how many there were.
#[derive(Default)]
pub struct SlowOpens {
    pub delay: Duration,
    pub opened: std::sync::atomic::AtomicUsize,
    /// Files whose opens fail with `Permission denied`, as Android refuses a file the app may not
    /// open by its path (#127).
    pub denied: Mutex<Vec<String>>,
    /// Files the scan listed but whose opens find nothing, as a file moved or deleted between the
    /// listing and the read (#154).
    pub gone: Mutex<Vec<String>>,
    /// Set to refuse every file by its path, as Android does with a folder chosen in its picker
    /// (#127): each open makes a copy in this folder, deleted once it is no longer used.
    pub copies_in: Mutex<Option<PathBuf>>,
    /// How many copies were made.
    pub copies: std::sync::atomic::AtomicUsize,
    /// Somebody saving a file right after the next copy.
    pub after_copy: Mutex<Option<Save>>,
    /// Listings of the pair's root that still work; after that the root is gone (a card taken out).
    pub root_listings_left: Mutex<Option<usize>>,
    /// Somebody saving a file right before the next one is put in place, or right after it.
    pub before_swap: Mutex<Option<Save>>,
    pub after_swap: Mutex<Option<Save>>,
    /// Files listed as empty though they aren't, as Android may go on listing one it has just written (#214).
    pub listed_empty: Mutex<Vec<String>>,
    /// Files another program holds open: they can't be moved to the bin.
    pub stuck: Mutex<Vec<String>>,
    /// Places nothing can be put back to from the bin.
    pub no_way_back: Mutex<Vec<String>>,
    /// Set to have who reads a file by its path wait for another reader before it is done with it.
    pub together: Mutex<Option<Arc<Together>>>,
}

/// Two readers of files, each of which is done once both have begun. One that has to wait too long was alone.
#[derive(Default)]
pub struct Together {
    begun: Mutex<usize>,
    more: std::sync::Condvar,
    pub alone: AtomicBool,
}

struct Reader(Arc<Together>);
impl Drop for Reader {
    fn drop(&mut self) {
        let begun = self.0.begun.lock().unwrap();
        let wait = Duration::from_secs(5);
        let (_begun, late) = self.0.more.wait_timeout_while(begun, wait, |n| *n < 2).unwrap();
        if late.timed_out() {
            self.0.alone.store(true, Ordering::SeqCst);
        }
    }
}

fn busy(files: &Mutex<Vec<String>>, rel: &str) -> std::io::Result<()> {
    match files.lock().unwrap().iter().any(|f| f == rel) {
        true => Err(std::io::Error::other(format!("{rel} is used by another process"))),
        false => Ok(()),
    }
}

pub type Save = Box<dyn FnOnce() + Send>;

fn run(save: &Mutex<Option<Save>>) {
    let save = save.lock().unwrap().take();
    if let Some(save) = save {
        save();
    }
}

/// A copy made for one reader.
struct Copy(PathBuf);

impl Drop for Copy {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

impl SlowOpens {
    /// Files to be read only through copies made in `dir`.
    pub fn copying(dir: &Path) -> Arc<SlowOpens> {
        std::fs::create_dir_all(dir).unwrap();
        Arc::new(SlowOpens {
            copies_in: Mutex::new(Some(dir.to_owned())),
            ..SlowOpens::default()
        })
    }

    fn copy(&self, inner: &StdFs, rel: &str) -> std::io::Result<Option<wasl_fs::ReadablePath>> {
        let Some(dir) = self.copies_in.lock().unwrap().clone() else {
            return Ok(None);
        };
        let n = self.copies.fetch_add(1, Ordering::SeqCst);
        let copy = Copy(dir.join(format!("copy-{n}")));
        std::fs::copy(inner.readable_path(rel)?.path, &copy.0)?;
        run(&self.after_copy);
        Ok(Some(wasl_fs::ReadablePath::copy(copy.0.clone(), Box::new(copy))))
    }

    /// `e`, at `rel`, as the disk lists it.
    fn listed(&self, rel: &str, mut e: wasl_fs::FsEntry) -> wasl_fs::FsEntry {
        if self.listed_empty.lock().unwrap().iter().any(|l| l == rel) {
            e.size = 0;
        }
        e
    }

    fn check(&self, rel: &str) -> std::io::Result<()> {
        if self.denied.lock().unwrap().iter().any(|d| d == rel) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Permission denied (os error 13)",
            ));
        }
        if self.gone.lock().unwrap().iter().any(|d| d == rel) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("{rel} was moved or deleted while Wasl was reading it"),
            ));
        }
        Ok(())
    }
}

/// `inner` with every open made slow and counted.
pub fn slow_opens_fs(inner: Arc<StdFs>, slow: Arc<SlowOpens>) -> Arc<dyn LocalFs> {
    Arc::new(SlowOpenFs { inner, slow })
}

/// The pair's folder with every open made slow and counted.
struct SlowOpenFs {
    inner: Arc<StdFs>,
    slow: Arc<SlowOpens>,
}

impl SlowOpenFs {
    /// `seen` with the size `inner` lists, which knows nothing of [`SlowOpens::listed_empty`].
    fn seen(&self, rel: &str, seen: &wasl_fs::FsEntry) -> std::io::Result<wasl_fs::FsEntry> {
        let mut seen = seen.clone();
        if self.slow.listed_empty.lock().unwrap().iter().any(|l| l == rel)
            && let Some(e) = self.inner.stat(rel)?
        {
            assert_eq!(0, seen.size, "{rel} is listed as empty");
            seen.size = e.size;
        }
        Ok(seen)
    }
}

impl LocalFs for SlowOpenFs {
    fn list(&self, dir: &str) -> std::io::Result<Vec<wasl_fs::FsEntry>> {
        if dir.is_empty()
            && let Some(left) = self.slow.root_listings_left.lock().unwrap().as_mut()
        {
            if *left == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "No such device",
                ));
            }
            *left -= 1;
        }
        let rel = |e: &wasl_fs::FsEntry| match dir {
            "" => e.name.clone(),
            _ => format!("{dir}/{}", e.name),
        };
        let listing = self.inner.list(dir)?.into_iter();
        Ok(listing.map(|e| self.slow.listed(&rel(&e), e)).collect())
    }
    fn stat(&self, rel: &str) -> std::io::Result<Option<wasl_fs::FsEntry>> {
        Ok(self.inner.stat(rel)?.map(|e| self.slow.listed(rel, e)))
    }
    fn open_read(&self, rel: &str) -> std::io::Result<Box<dyn std::io::Read + Send>> {
        std::thread::sleep(self.slow.delay);
        self.slow.opened.fetch_add(1, Ordering::SeqCst);
        self.slow.check(rel)?;
        if let Some(copy) = self.slow.copy(&self.inner, rel)? {
            return Ok(Box::new(std::io::Cursor::new(std::fs::read(&copy.path)?)));
        }
        self.inner.open_read(rel)
    }
    fn readable_path(&self, rel: &str) -> std::io::Result<wasl_fs::ReadablePath> {
        std::thread::sleep(self.slow.delay);
        self.slow.opened.fetch_add(1, Ordering::SeqCst);
        self.slow.check(rel)?;
        if let Some(copy) = self.slow.copy(&self.inner, rel)? {
            return Ok(copy);
        }
        let mut readable = self.inner.readable_path(rel)?;
        if let Some(together) = self.slow.together.lock().unwrap().clone() {
            *together.begun.lock().unwrap() += 1;
            together.more.notify_all();
            readable.guard = Some(Box::new(Reader(together)));
        }
        Ok(readable)
    }
    fn staging_path(&self, rel: &str) -> std::io::Result<PathBuf> {
        self.inner.staging_path(rel)
    }
    fn install(&self, staged: &Path, rel: &str, mtime_ms: Option<i64>) -> std::io::Result<wasl_fs::FsEntry> {
        self.inner.install(staged, rel, mtime_ms)
    }
    fn install_new(
        &self,
        staged: &Path,
        rel: &str,
        mtime_ms: Option<i64>,
    ) -> std::io::Result<wasl_fs::FsEntry> {
        run(&self.slow.before_swap);
        let r = self.inner.install_new(staged, rel, mtime_ms);
        run(&self.slow.after_swap);
        r
    }
    fn install_over(
        &self,
        staged: &Path,
        rel: &str,
        mtime_ms: Option<i64>,
        seen: &wasl_fs::FsEntry,
        copy: Option<&str>,
    ) -> std::io::Result<Option<wasl_fs::FsEntry>> {
        run(&self.slow.before_swap);
        let r = self
            .inner
            .install_over(staged, rel, mtime_ms, &self.seen(rel, seen)?, copy);
        run(&self.slow.after_swap);
        r
    }
    fn bin_unless_saved(&self, rel: &str, seen: &wasl_fs::FsEntry) -> std::io::Result<Option<String>> {
        run(&self.slow.before_swap);
        self.inner.bin_unless_saved(rel, &self.seen(rel, seen)?)
    }
    fn bin_copy(&self, rel: &str) -> std::io::Result<Option<String>> {
        self.inner.bin_copy(rel)
    }
    fn mkdir(&self, rel: &str) -> std::io::Result<()> {
        self.inner.mkdir(rel)
    }
    fn remove_file(&self, rel: &str) -> std::io::Result<()> {
        self.inner.remove_file(rel)
    }
    fn remove_dir_if_empty(&self, rel: &str) -> std::io::Result<bool> {
        self.inner.remove_dir_if_empty(rel)
    }
    fn held_files(&self, rel: &str) -> std::io::Result<Vec<wasl_fs::FsEntry>> {
        self.inner.held_files(rel)
    }
    fn rename(&self, from: &str, to: &str) -> std::io::Result<()> {
        self.inner.rename(from, to)
    }
    fn move_to_bin(&self, rel: &str) -> std::io::Result<String> {
        busy(&self.slow.stuck, rel)?;
        self.inner.move_to_bin(rel)
    }
    fn restore_from_bin(&self, location: &str, rel: &str) -> std::io::Result<()> {
        busy(&self.slow.no_way_back, rel)?;
        self.inner.restore_from_bin(location, rel)
    }
    fn purge_from_bin(&self, location: &str) -> std::io::Result<()> {
        self.inner.purge_from_bin(location)
    }
}

/// `root` as a folder that folds names (see [`FoldedFs`]), for tests that build their own device.
pub fn folded_fs(root: &Path, bin: &Path, folding: Folding) -> Arc<dyn LocalFs> {
    Arc::new(FoldedFs {
        inner: Arc::new(StdFs::new(root, bin)),
        root: root.to_path_buf(),
        folding,
        failing_swaps: Arc::default(),
    })
}

/// How a [`FoldedFs`] folds names.
#[derive(Clone, Copy, Debug)]
pub struct Folding {
    /// Android's shared storage: creating a file whose name is taken in another case makes
    /// `Name (1).ext` instead, as the system's document provider does (#137).
    pub android: bool,
    /// It cannot say whether two spellings are one item, as a folder grant may not.
    pub cannot_tell: bool,
}

/// The pair's folder as Windows, macOS or Android's shared storage see it, on any host: a name
/// finds the item spelled the same under `wasl_core::identity::name_key` (case and accents
/// folded), and a case-only rename renames in place.
struct FoldedFs {
    inner: Arc<StdFs>,
    root: PathBuf,
    folding: Folding,
    failing_swaps: Arc<AtomicBool>,
}

impl FoldedFs {
    /// `rel` with each part replaced by the existing item it folds to.
    fn resolve(&self, rel: &str) -> String {
        let mut dir = self.root.clone();
        let mut out: Vec<String> = Vec::new();
        for part in rel.split('/').filter(|p| !p.is_empty()) {
            let found = std::fs::read_dir(&dir).ok().and_then(|rd| {
                rd.filter_map(|e| e.ok())
                    .filter_map(|e| e.file_name().into_string().ok())
                    .find(|n| n == part)
                    .or_else(|| {
                        std::fs::read_dir(&dir).ok().and_then(|rd| {
                            rd.filter_map(|e| e.ok())
                                .filter_map(|e| e.file_name().into_string().ok())
                                .find(|n| wasl_core::identity::same_name(n, part))
                        })
                    })
            });
            let name = found.unwrap_or_else(|| part.to_owned());
            dir.push(&name);
            out.push(name);
        }
        out.join("/")
    }
}

impl LocalFs for FoldedFs {
    fn list(&self, dir: &str) -> std::io::Result<Vec<wasl_fs::FsEntry>> {
        self.inner.list(&self.resolve(dir))
    }
    fn stat(&self, rel: &str) -> std::io::Result<Option<wasl_fs::FsEntry>> {
        self.inner.stat(&self.resolve(rel))
    }
    fn open_read(&self, rel: &str) -> std::io::Result<Box<dyn std::io::Read + Send>> {
        self.inner.open_read(&self.resolve(rel))
    }
    fn readable_path(&self, rel: &str) -> std::io::Result<wasl_fs::ReadablePath> {
        self.inner.readable_path(&self.resolve(rel))
    }
    fn staging_path(&self, rel: &str) -> std::io::Result<PathBuf> {
        self.inner.staging_path(&self.resolve(rel))
    }
    fn install(&self, staged: &Path, rel: &str, mtime_ms: Option<i64>) -> std::io::Result<wasl_fs::FsEntry> {
        if self.failing_swaps.load(Ordering::SeqCst) {
            return Err(std::io::Error::other("the swap failed"));
        }
        let found = self.resolve(rel);
        if self.folding.android && found != rel && self.inner.stat(&found)?.is_some() {
            // The provider keeps the other spelling and writes a numbered copy beside it.
            let (stem, ext) = match rel.rsplit_once('.') {
                Some((s, e)) if !s.ends_with('/') && !s.is_empty() => (s, format!(".{e}")),
                _ => (rel, String::new()),
            };
            return self.inner.install(staged, &format!("{stem} (1){ext}"), mtime_ms);
        }
        self.inner.install(staged, &found, mtime_ms)
    }
    fn mkdir(&self, rel: &str) -> std::io::Result<()> {
        self.inner.mkdir(&self.resolve(rel))
    }
    fn remove_file(&self, rel: &str) -> std::io::Result<()> {
        self.inner.remove_file(&self.resolve(rel))
    }
    fn remove_dir_if_empty(&self, rel: &str) -> std::io::Result<bool> {
        self.inner.remove_dir_if_empty(&self.resolve(rel))
    }
    fn held_files(&self, rel: &str) -> std::io::Result<Vec<wasl_fs::FsEntry>> {
        self.inner.held_files(&self.resolve(rel))
    }
    fn rename(&self, from: &str, to: &str) -> std::io::Result<()> {
        let from = self.resolve(from);
        let found = self.resolve(to);
        if found == from {
            // A case-only rename of the file itself.
            let parent = from
                .rsplit_once('/')
                .map(|(p, _)| format!("{p}/"))
                .unwrap_or_default();
            let name = to.rsplit('/').next().unwrap_or(to);
            return self.inner.rename(&from, &format!("{parent}{name}"));
        }
        self.inner.rename(&from, &found)
    }
    fn is_same_file(&self, a: &str, b: &str) -> std::io::Result<bool> {
        let (a, b) = (self.resolve(a), self.resolve(b));
        Ok(!self.folding.cannot_tell && a == b && self.inner.stat(&a)?.is_some())
    }
    fn move_to_bin(&self, rel: &str) -> std::io::Result<String> {
        self.inner.move_to_bin(&self.resolve(rel))
    }
    fn restore_from_bin(&self, location: &str, rel: &str) -> std::io::Result<()> {
        self.inner.restore_from_bin(location, &self.resolve(rel))
    }
    fn purge_from_bin(&self, location: &str) -> std::io::Result<()> {
        self.inner.purge_from_bin(location)
    }
}

/// A remote that runs `hook` once, right after its first download: a person editing the device
/// while the run is under way, after the plan was made.
pub struct Hooked {
    pub inner: Arc<MemoryRemote>,
    pub hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Hooked {
    pub fn wrap(hook: impl FnOnce() + Send + 'static) -> Wrap {
        Box::new(move |m| {
            Arc::new(Hooked {
                inner: m,
                hook: Mutex::new(Some(Box::new(hook))),
            })
        })
    }
}

#[async_trait]
impl Remote for Hooked {
    async fn list_subtree(&self, root_id: &str, drive_id: Option<&str>) -> wasl_drive::Result<Listing> {
        self.inner.list_subtree(root_id, drive_id).await
    }
    async fn download(
        &self,
        entry: &RemoteEntry,
        dest: &Path,
        progress: ProgressFn<'_>,
    ) -> wasl_drive::Result<()> {
        self.inner.download(entry, dest, progress).await?;
        let hook = self.hook.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
        Ok(())
    }
    async fn export(
        &self,
        entry: &RemoteEntry,
        mime: &str,
        dest: &Path,
        progress: ProgressFn<'_>,
    ) -> wasl_drive::Result<()> {
        self.inner.export(entry, mime, dest, progress).await
    }
    async fn upload(&self, spec: UploadSpec<'_>, progress: ProgressFn<'_>) -> wasl_drive::Result<RemoteInfo> {
        self.inner.upload(spec, progress).await
    }
    async fn current(&self, id: &str) -> wasl_drive::Result<Option<RemoteInfo>> {
        self.inner.current(id).await
    }
    async fn whereabouts(&self, id: &str) -> wasl_drive::Result<Whereabouts> {
        self.inner.whereabouts(id).await
    }
    async fn create_folder(&self, parent_id: &str, name: &str) -> wasl_drive::Result<RemoteInfo> {
        self.inner.create_folder(parent_id, name).await
    }
    async fn trash(&self, id: &str) -> wasl_drive::Result<()> {
        self.inner.trash(id).await
    }
    async fn untrash(&self, id: &str) -> wasl_drive::Result<()> {
        self.inner.untrash(id).await
    }
}

/// `inner` as a Windows folder sees names on any host: a path Windows would refuse (a reserved
/// device name, `:`, a trailing dot or space) is refused before it reaches the disk, as `check_rel`
/// does on Windows, and the mapper is told to apply Windows' rules.
pub fn windows_names_fs(inner: Arc<dyn LocalFs>) -> Arc<dyn LocalFs> {
    Arc::new(WindowsNamesFs {
        inner,
        says_windows: true,
    })
}

/// Like [`windows_names_fs`], but the mapper is told the portable rules only: a name Windows
/// refuses (`REPORT~1.DOC`) is not mapped and the disk refuses it (a disk whose rules are not the
/// ones it enforces).
pub fn refusing_windows_names_fs(inner: Arc<dyn LocalFs>) -> Arc<dyn LocalFs> {
    Arc::new(WindowsNamesFs {
        inner,
        says_windows: false,
    })
}

struct WindowsNamesFs {
    inner: Arc<dyn LocalFs>,
    says_windows: bool,
}

fn win(rel: &str) -> std::io::Result<&str> {
    wasl_fs::check_rel_on(rel, true)
}

impl LocalFs for WindowsNamesFs {
    fn name_rules(&self) -> wasl_core::names::NameRules {
        wasl_core::names::NameRules::drive(self.says_windows)
    }
    fn list(&self, dir: &str) -> std::io::Result<Vec<wasl_fs::FsEntry>> {
        self.inner.list(win(dir)?)
    }
    fn stat(&self, rel: &str) -> std::io::Result<Option<wasl_fs::FsEntry>> {
        self.inner.stat(win(rel)?)
    }
    fn open_read(&self, rel: &str) -> std::io::Result<Box<dyn std::io::Read + Send>> {
        self.inner.open_read(win(rel)?)
    }
    fn readable_path(&self, rel: &str) -> std::io::Result<wasl_fs::ReadablePath> {
        self.inner.readable_path(win(rel)?)
    }
    fn staging_path(&self, rel: &str) -> std::io::Result<PathBuf> {
        self.inner.staging_path(win(rel)?)
    }
    fn install(&self, staged: &Path, rel: &str, mtime_ms: Option<i64>) -> std::io::Result<wasl_fs::FsEntry> {
        self.inner.install(staged, win(rel)?, mtime_ms)
    }
    fn mkdir(&self, rel: &str) -> std::io::Result<()> {
        self.inner.mkdir(win(rel)?)
    }
    fn remove_file(&self, rel: &str) -> std::io::Result<()> {
        self.inner.remove_file(win(rel)?)
    }
    fn remove_dir_if_empty(&self, rel: &str) -> std::io::Result<bool> {
        self.inner.remove_dir_if_empty(win(rel)?)
    }
    fn held_files(&self, rel: &str) -> std::io::Result<Vec<wasl_fs::FsEntry>> {
        self.inner.held_files(win(rel)?)
    }
    fn rename(&self, from: &str, to: &str) -> std::io::Result<()> {
        self.inner.rename(win(from)?, win(to)?)
    }
    fn is_same_file(&self, a: &str, b: &str) -> std::io::Result<bool> {
        self.inner.is_same_file(win(a)?, win(b)?)
    }
    fn bin_copy(&self, rel: &str) -> std::io::Result<Option<String>> {
        self.inner.bin_copy(win(rel)?)
    }
    fn move_to_bin(&self, rel: &str) -> std::io::Result<String> {
        self.inner.move_to_bin(win(rel)?)
    }
    fn restore_from_bin(&self, location: &str, rel: &str) -> std::io::Result<()> {
        self.inner.restore_from_bin(location, win(rel)?)
    }
    fn purge_from_bin(&self, location: &str) -> std::io::Result<()> {
        self.inner.purge_from_bin(location)
    }
}
