//! Three-way merge between the baseline, the local tree and the Drive tree (SRS FR-E2).
//!
//! The planner is a pure function. 1.1.4 hashed files lazily through a callback while planning;
//! here hashing is the caller's job: [`Planner::plan`] either returns a plan or the exact set of
//! local files whose hash it needs (the same files 1.1.4 would have hashed), and the caller plans
//! again with those hashes. [`Planner::try_plan_with`] runs that loop with a caller-supplied hasher.

use crate::docs::{export_distinct_name, export_local_name, export_target, is_export_distinct_name};
use crate::guards::{self, GuardConfig, GuardInput};
use crate::identity::name_key;
use crate::model::{
    Action, BaselineEntry, ConflictPolicy, DocsFormat, LocalEntry, PlanInput, PlanSummary, RemoteEntry,
    SyncMode, SyncPlan,
};
use crate::names::{NameRules, to_local_name_with};
use crate::paths::{depth, name_of, parent_of};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use wasl_proto::words::Values;
use wasl_proto::{Note, PlanReason};

/// Content hashes of local files by local relative path (MD5 hex on Drive pairs).
pub type Hashes = BTreeMap<String, String>;

/// Why the planner leaves a file out for its size; `wasl ignore --explain` says the same.
pub const SIZE_LIMIT_SKIP: &str = "larger than the pair's size limit";

/// Whether the pair's size limit (`0`: none) keeps a local file of `size` bytes out. As in 1.1.4,
/// only a file that was never synced is skipped. The planner and `wasl ignore --explain` both ask.
pub fn over_size_limit(limit: u64, size: u64, synced_before: bool) -> bool {
    limit > 0 && size > limit && !synced_before
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannerConfig {
    pub mode: SyncMode,
    pub conflict_policy: ConflictPolicy,
    pub propagate_deletions: bool,
    /// Files above this size are not synced if they were never synced before; 0 means no limit.
    pub max_file_size: u64,
    pub docs_export: bool,
    pub docs_format: DocsFormat,
    pub guards: GuardConfig,
    /// What the pair's disk refuses in a name: Drive names are mapped under these rules.
    pub name_rules: NameRules,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[allow(clippy::large_enum_variant)] // one value per run or line, never held in bulk
pub enum PlanOutcome {
    Ready(SyncPlan),
    /// Hash these local files (by local relative path) and plan again.
    NeedHashes(BTreeSet<String>),
}

pub struct Planner {
    cfg: PlannerConfig,
}

impl Planner {
    pub fn new(cfg: PlannerConfig) -> Planner {
        Planner { cfg }
    }

    pub fn config(&self) -> &PlannerConfig {
        &self.cfg
    }

    /// Plans with the hashes known so far.
    pub fn plan(&self, input: &PlanInput, hashes: &Hashes) -> PlanOutcome {
        let mut ctx = Ctx::new(&self.cfg, input, hashes);
        let mut keys: Vec<&str> = input
            .baseline
            .keys()
            .chain(input.local.keys())
            .chain(input.remote.keys())
            .map(String::as_str)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        // parity: 1.1.4 sorted by depth, then by UTF-16 order; byte order differs only for
        // characters above U+FFFF against U+E000..U+FFFF, which only reorders independent actions.
        keys.sort_by(|a, b| depth(a).cmp(&depth(b)).then_with(|| a.cmp(b)));
        for key in &keys {
            // A key that needs a hash is left out of this pass; nothing was recorded for it yet.
            let _ = ctx.plan_key(key);
        }
        if !ctx.missing.is_empty() {
            return PlanOutcome::NeedHashes(ctx.missing);
        }
        PlanOutcome::Ready(ctx.finish(&keys))
    }

    /// Plans, asking `hasher` for each hash the planner needs. Each file is hashed at most once.
    pub fn try_plan_with<E>(
        &self,
        input: &PlanInput,
        mut hasher: impl FnMut(&LocalEntry) -> Result<String, E>,
    ) -> Result<SyncPlan, E> {
        let by_rel: BTreeMap<&str, &LocalEntry> = input.local.values().map(|l| (l.rel.as_str(), l)).collect();
        let mut hashes = Hashes::new();
        loop {
            match self.plan(input, &hashes) {
                PlanOutcome::Ready(plan) => return Ok(plan),
                PlanOutcome::NeedHashes(rels) => {
                    for rel in rels {
                        let entry = by_rel
                            .get(rel.as_str())
                            .expect("the planner only asks for scanned files");
                        let hash = hasher(entry)?;
                        hashes.insert(rel, hash);
                    }
                }
            }
        }
    }

    /// [`Planner::try_plan_with`] for hashers that cannot fail.
    pub fn plan_with(&self, input: &PlanInput, mut hasher: impl FnMut(&LocalEntry) -> String) -> SyncPlan {
        match self.try_plan_with(input, |l| Ok::<_, std::convert::Infallible>(hasher(l))) {
            Ok(plan) => plan,
        }
    }
}

/// Maps every path segment of `key` to a local name, reusing already-mapped parents when known.
pub fn mapped_local_rel(key: &str, input: &PlanInput) -> String {
    mapped_local_rel_with(key, input, NameRules::PORTABLE)
}

/// [`mapped_local_rel`] under the rules of the disk the names land on.
pub fn mapped_local_rel_with(key: &str, input: &PlanInput, rules: NameRules) -> String {
    let parent = parent_of(key);
    let parent_local = if parent.is_empty() {
        String::new()
    } else {
        input
            .local_rel_by_key
            .get(parent)
            .or_else(|| input.baseline.get(parent).map(|b| &b.local_rel))
            .cloned()
            .unwrap_or_else(|| mapped_local_rel_with(parent, input, rules))
    };
    join(&parent_local, &to_local_name_with(name_of(key), rules))
}

/// Export mirror path: derived from the Drive name, so switching formats yields `notes.pdf`, not
/// `notes.docx.pdf`.
pub fn export_local_rel(
    parent_local_rel: &str,
    remote_name: &str,
    target: crate::docs::ExportTarget,
    rules: NameRules,
) -> String {
    join(
        parent_local_rel,
        &export_local_name(&to_local_name_with(remote_name, rules), target),
    )
}

/// [`export_local_rel`] for a Google file whose plain export name is another item's local name:
/// `Report (Google Doc).docx` next to a real `Report.docx`, then `Report (Google Doc 2).docx`
/// (#139).
pub fn export_distinct_local_rel(
    parent_local_rel: &str,
    remote_name: &str,
    google_mime: &str,
    target: crate::docs::ExportTarget,
    n: u32,
    rules: NameRules,
) -> String {
    join(
        parent_local_rel,
        &export_distinct_name(&to_local_name_with(remote_name, rules), google_mime, target, n),
    )
}

fn join(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_owned()
    } else {
        format!("{parent}/{name}")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side<'a, T> {
    Unchanged(&'a T),
    Changed(&'a T),
    New(&'a T),
    Deleted,
    Absent,
}

impl<T> Side<'_, T> {
    fn is_unchanged(&self) -> bool {
        matches!(self, Side::Unchanged(_))
    }

    fn is_changed(&self) -> bool {
        matches!(self, Side::Changed(_))
    }
}

/// The planner needs a hash it doesn't have yet.
struct NeedHash;

#[derive(Default)]
struct Counts {
    uploads: u32,
    upload_bytes: u64,
    downloads: u32,
    download_bytes: u64,
    exports: u32,
    delete_local: u32,
    delete_remote: u32,
    conflicts: u32,
    mkdirs: u32,
    skips: u32,
}

const MAX_DELETE_SAMPLES: usize = 10;

struct Ctx<'a> {
    cfg: &'a PlannerConfig,
    input: &'a PlanInput,
    hashes: &'a Hashes,
    actions: Vec<Action>,
    warnings: Vec<Note>,
    delete_samples: Vec<String>,
    n: Counts,
    missing: BTreeSet<String>,
    /// Local name under [`name_key`] -> the keys that hold it: items on Drive, on the device or in the
    /// baseline, and the empty key for a name in [`PlanInput::taken`]. Built on the first export.
    claims: Option<HashMap<String, Vec<&'a str>>>,
}

impl<'a> Ctx<'a> {
    fn new(cfg: &'a PlannerConfig, input: &'a PlanInput, hashes: &'a Hashes) -> Self {
        Ctx {
            cfg,
            input,
            hashes,
            actions: Vec::new(),
            warnings: Vec::new(),
            delete_samples: Vec::new(),
            n: Counts::default(),
            missing: BTreeSet::new(),
            claims: None,
        }
    }

    /// Whether an item on Drive, on the device or in the baseline other than `key` holds the local
    /// name `rel` (compared by [`name_key`], as on a case-insensitive device folder). A real file
    /// only on the device counts: it keeps its name and the export takes another (#139).
    fn claimed_by_other(&mut self, key: &str, rel: &str) -> bool {
        let input = self.input;
        let claims = self.claims.get_or_insert_with(|| {
            let mut m: HashMap<String, Vec<&'a str>> = HashMap::new();
            let rels = input
                .remote
                .keys()
                .filter_map(|k| input.local_rel_by_key.get(k).map(|r| (k, r)))
                .chain(input.local.iter().map(|(k, l)| (k, &l.rel)))
                .chain(input.baseline.iter().map(|(k, b)| (k, &b.local_rel)));
            for (k, r) in rels {
                m.entry(name_key(r)).or_default().push(k.as_str());
            }
            for r in &input.taken {
                m.entry(name_key(r)).or_default().push("");
            }
            m
        });
        claims
            .get(&name_key(rel))
            .is_some_and(|keys| keys.iter().any(|k| *k != key))
    }

    /// Whether `key` has the row of an export at `rel` (a [`name_key`]), and its Google file is on Drive.
    fn exported_at(&self, key: &str, rel: &str) -> (bool, bool) {
        let row = self.input.baseline.get(key);
        let google = |r: &RemoteEntry| r.google_mime.is_some();
        (
            row.is_some_and(|b| b.export_mime.is_some() && name_key(&b.local_rel) == rel),
            self.input.remote.get(key).is_some_and(google),
        )
    }

    /// Whether the export of `key` keeps the name `rel` its row shares with other exports: an earlier
    /// version could give two one name. The first whose Google file is on Drive keeps it and the
    /// others move, so the shared file is never left behind as a new one.
    fn keeps_shared(&self, key: &str, rel: &str) -> bool {
        let rel = name_key(rel);
        let others = self.claims.as_ref().and_then(|c| c.get(&rel));
        self.exported_at(key, &rel).0
            && others.into_iter().flatten().filter(|k| **k != key).all(|k| {
                let (shares, on_drive) = self.exported_at(k, &rel);
                shares && (*k > key || !on_drive)
            })
    }

    /// Whether another Google file on Drive has the file of this export's row `b` as its export too.
    fn shared_with_a_live_export(&self, key: &str, b: &BaselineEntry) -> bool {
        let rel = name_key(&b.local_rel);
        self.input
            .baseline
            .keys()
            .any(|k| k != key && self.exported_at(k, &rel) == (true, true))
    }

    /// Holds `rel` for the export of `key` for the rest of the plan.
    fn claim(&mut self, key: &'a str, rel: &str) {
        if let Some(claims) = &mut self.claims {
            claims.entry(name_key(rel)).or_default().push(key);
        }
    }

    /// The local name of a Google file's export: its plain name unless another item holds it, else
    /// the first free distinct name. An export already under a distinct name keeps it.
    fn pick_export_rel(
        &mut self,
        key: &str,
        base: Option<&BaselineEntry>,
        parent: &str,
        google_mime: &str,
        target: crate::docs::ExportTarget,
    ) -> String {
        let name = name_of(key);
        if let Some(b) = base
            && b.export_mime.is_some()
            && parent_of(&b.local_rel) == parent
            && is_export_distinct_name(
                name_of(&b.local_rel),
                &to_local_name_with(name, self.cfg.name_rules),
                google_mime,
                target,
            )
            && (!self.claimed_by_other(key, &b.local_rel) || self.keeps_shared(key, &b.local_rel))
        {
            return b.local_rel.clone();
        }
        let plain = export_local_rel(parent, name, target, self.cfg.name_rules);
        if !self.claimed_by_other(key, &plain) || self.keeps_shared(key, &plain) {
            return plain;
        }
        let mut n = 1;
        loop {
            let rel = export_distinct_local_rel(parent, name, google_mime, target, n, self.cfg.name_rules);
            if !self.claimed_by_other(key, &rel) {
                return rel;
            }
            n += 1;
        }
    }

    /// A pair from 0.4.x where this export already overwrote a real file: the real file's row
    /// holds the export's name and bytes. Nothing here can tell what Drive kept, so the run says it.
    fn note_export_under_a_real_row(&mut self, key: &str, base: Option<&BaselineEntry>) {
        let Some(b) = base else { return };
        let Some(hash) = b.local_hash.as_deref() else {
            return;
        };
        let rel = name_key(&b.local_rel);
        let hit = self.input.baseline.iter().find(|(k, o)| {
            k.as_str() != key
                && o.export_mime.is_none()
                && !o.is_dir
                && name_key(&o.local_rel) == rel
                && o.local_hash.as_deref() == Some(hash)
        });
        if let Some((_, o)) = hit {
            self.warnings.push(Note::new(
                "note.may_hold_google_copy",
                Values::default().file(o.local_rel.clone()).other(key),
                format!(
                    "'{}' may hold an export of the Google file '{key}' that an earlier version of Wasl wrote over it. If it isn't the real file, restore it from Drive's version history (Drive keeps 30 days).",
                    o.local_rel
                ),
            ));
        }
    }

    fn hash_of(&mut self, l: &LocalEntry) -> Result<&'a str, NeedHash> {
        match self.hashes.get(&l.rel) {
            Some(h) => Ok(h),
            None => {
                self.missing.insert(l.rel.clone());
                Err(NeedHash)
            }
        }
    }

    /// True when the local file has the same content as the Drive file (MD5, case-insensitive).
    fn same_content(&mut self, l: Option<&LocalEntry>, r: Option<&RemoteEntry>) -> Result<bool, NeedHash> {
        match (l, r) {
            // Different sizes are different content: no need to read the file. One listed as empty is read:
            // it costs nothing when it is, and Android may list a file it has just written so (#214).
            (
                Some(l),
                Some(RemoteEntry {
                    size: Some(size),
                    md5: Some(_),
                    ..
                }),
            ) if *size != l.size && l.size != 0 => Ok(false),
            (Some(l), Some(RemoteEntry { md5: Some(md5), .. })) => {
                Ok(self.hash_of(l)?.eq_ignore_ascii_case(md5))
            }
            _ => Ok(false),
        }
    }

    /// True when Drive has a file under `dir` that is new or changed since the last sync.
    fn drive_changed_under(&self, dir: &str) -> bool {
        let prefix = format!("{dir}/");
        self.input
            .remote
            .range(prefix.clone()..)
            .take_while(|(k, _)| k.starts_with(&prefix))
            .any(|(k, r)| {
                if r.is_dir {
                    return false;
                }
                match self.input.baseline.get(k) {
                    None => true,
                    Some(b) => !remote_unchanged_by_identity(r, b),
                }
            })
    }

    /// The device side of [`Ctx::drive_changed_under`]: a file under `dir` is new or changed here, or
    /// a folder under it is new here.
    fn device_changed_under(&mut self, dir: &str) -> Result<bool, NeedHash> {
        let prefix = format!("{dir}/");
        let input = self.input;
        for (k, l) in input
            .local
            .range(prefix.clone()..)
            .take_while(|(k, _)| k.starts_with(&prefix))
        {
            let changed = match input.baseline.get(k) {
                None => true,
                Some(_) if l.is_dir => false,
                Some(b) if l.size == b.local_size && l.mtime == b.local_mtime => false,
                Some(b) => Some(self.hash_of(l)?) != b.local_hash.as_deref(),
            };
            if changed {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn sample_delete(&mut self, what: String) {
        if self.delete_samples.len() < MAX_DELETE_SAMPLES {
            self.delete_samples.push(what);
        }
    }

    fn upload(&mut self, key: &str, l: &LocalEntry, r: Option<&RemoteEntry>, why: PlanReason) {
        self.n.uploads += 1;
        self.n.upload_bytes += l.size;
        self.actions.push(Action::Upload {
            key: key.to_owned(),
            local: l.clone(),
            existing_remote_id: r.map(|r| r.id.clone()),
            parent_key: parent_of(key).to_owned(),
            name: name_of(key).to_owned(),
            reason: why.text().to_owned(),
            why: Some(why),
        });
    }

    fn download(
        &mut self,
        key: &str,
        r: &RemoteEntry,
        l: Option<&LocalEntry>,
        local_rel: &str,
        why: PlanReason,
    ) {
        self.n.downloads += 1;
        self.n.download_bytes += r.size.unwrap_or(0);
        self.actions.push(Action::Download {
            key: key.to_owned(),
            remote: r.clone(),
            local_rel: local_rel.to_owned(),
            overwrites: l.is_some(),
            reason: why.text().to_owned(),
            why: Some(why),
        });
    }

    fn delete_local(&mut self, key: &str, local_rel: &str, is_dir: bool, why: PlanReason) {
        self.n.delete_local += 1;
        if !is_dir {
            self.sample_delete(format!("device: {local_rel}"));
        }
        self.actions.push(Action::DeleteLocal {
            key: key.to_owned(),
            local_rel: local_rel.to_owned(),
            is_dir,
            reason: why.text().to_owned(),
            why: Some(why),
        });
    }

    fn delete_remote(&mut self, key: &str, r: &RemoteEntry, is_dir: bool, why: PlanReason) {
        self.n.delete_remote += 1;
        if !is_dir {
            self.sample_delete(format!("Drive: {key}"));
        }
        self.actions.push(Action::DeleteRemote {
            key: key.to_owned(),
            remote_id: r.id.clone(),
            is_dir,
            reason: why.text().to_owned(),
            why: Some(why),
        });
    }

    fn mkdir_local(&mut self, key: &str, local_rel: &str) {
        self.n.mkdirs += 1;
        self.actions.push(Action::MkdirLocal {
            key: key.to_owned(),
            local_rel: local_rel.to_owned(),
        });
    }

    fn mkdir_remote(&mut self, key: &str) {
        self.n.mkdirs += 1;
        self.actions.push(Action::MkdirRemote {
            key: key.to_owned(),
            parent_key: parent_of(key).to_owned(),
            name: name_of(key).to_owned(),
        });
    }

    fn skip(&mut self, key: &str, why: PlanReason, warn: bool) {
        self.skip_as(key, why, why.text().to_owned(), warn);
    }

    /// `reason` is the older English, for the one reason that names a value in it.
    fn skip_as(&mut self, key: &str, why: PlanReason, reason: String, warn: bool) {
        self.n.skips += 1;
        self.actions.push(Action::Skip {
            key: key.to_owned(),
            reason,
            why: Some(why),
            warn,
        });
    }

    fn conflict_action(&mut self, key: &str, l: &LocalEntry, r: &RemoteEntry, local_rel: &str) {
        self.n.conflicts += 1;
        self.actions.push(Action::Conflict {
            key: key.to_owned(),
            local: l.clone(),
            remote: r.clone(),
            local_rel: local_rel.to_owned(),
            parent_key: parent_of(key).to_owned(),
        });
    }

    /// Adopts when both sides exist and have the same content; returns whether it did.
    fn adopt_if_same(
        &mut self,
        key: &str,
        l: Option<&LocalEntry>,
        r: Option<&RemoteEntry>,
        local_rel: &str,
    ) -> Result<bool, NeedHash> {
        match (l, r) {
            (Some(l), Some(r)) if self.same_content(Some(l), Some(r))? => {
                self.adopt(key, l, r, local_rel);
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn adopt(&mut self, key: &str, l: &LocalEntry, r: &RemoteEntry, local_rel: &str) {
        self.actions.push(Action::Adopt {
            key: key.to_owned(),
            local: l.clone(),
            remote: r.clone(),
            local_rel: local_rel.to_owned(),
        });
    }

    fn forget(&mut self, key: &str) {
        self.actions.push(Action::Forget { key: key.to_owned() });
    }

    fn refresh(&mut self, key: &str, l: Option<&LocalEntry>, r: Option<&RemoteEntry>, local_rel: &str) {
        self.actions.push(Action::RefreshState {
            key: key.to_owned(),
            local: l.cloned(),
            remote: r.cloned(),
            local_rel: local_rel.to_owned(),
            export_mime: None,
        });
    }

    fn plan_key(&mut self, key: &'a str) -> Result<(), NeedHash> {
        let input = self.input;
        let base = input.baseline.get(key);
        let l = input.local.get(key);
        let r = input.remote.get(key);
        let local_rel = input
            .local_rel_by_key
            .get(key)
            .or(base.map(|b| &b.local_rel))
            .cloned()
            .unwrap_or_else(|| mapped_local_rel_with(key, input, self.cfg.name_rules));

        if l.is_some_and(|l| l.is_dir) || r.is_some_and(|r| r.is_dir) || base.is_some_and(|b| b.is_dir) {
            return self.plan_dir(key, base, l, r, &local_rel);
        }
        if r.is_some_and(|r| r.google_mime.is_some()) || base.is_some_and(|b| b.export_mime.is_some()) {
            self.plan_export(key, base, l, r, &local_rel);
            return Ok(());
        }
        self.plan_file(key, base, l, r, &local_rel)
    }

    fn plan_dir(
        &mut self,
        key: &str,
        base: Option<&BaselineEntry>,
        l: Option<&LocalEntry>,
        r: Option<&RemoteEntry>,
        local_rel: &str,
    ) -> Result<(), NeedHash> {
        let mode = self.cfg.mode;
        let propagate = self.cfg.propagate_deletions;
        let base_dir = base.is_some_and(|b| b.is_dir);
        match (l, r) {
            (Some(l), Some(r)) if l.is_dir && r.is_dir => {
                // Also one marked as gone on Drive by a run that was stopped: it is on both sides.
                if !base_dir || base.is_some_and(|b| b.remote_id.is_none()) {
                    self.refresh(key, Some(l), Some(r), local_rel);
                }
            }
            (Some(l), None)
                if l.is_dir
                    && base_dir
                    && mode == SyncMode::TwoWay
                    && propagate
                    && self.device_changed_under(key)? =>
            {
                // Removing the folder here would leave the device's new files with nowhere to go on
                // Drive, run after run (#142). The folder is made again on Drive for them; the synced
                // files in it are deleted one by one.
                self.mkdir_remote(key);
            }
            (Some(l), None) if l.is_dir => {
                if base_dir
                    && mode.downloads()
                    && propagate
                    && matches!(mode, SyncMode::TwoWay | SyncMode::DownloadMirror)
                {
                    self.delete_local(key, local_rel, true, PlanReason::FolderRemovedOnDrive);
                } else if mode == SyncMode::DownloadMirror {
                    self.delete_local(key, local_rel, true, PlanReason::MirrorFolderNotOnDrive);
                } else if mode.uploads() {
                    if base.is_some() && mode == SyncMode::TwoWay && propagate {
                        // parity: reached when the baseline row was a file; 1.1.4 plans a folder
                        // deletion here (the executor only removes empty folders).
                        self.delete_local(key, local_rel, true, PlanReason::FolderRemovedOnDrive);
                    } else {
                        self.mkdir_remote(key);
                    }
                }
            }
            // Wasl was stopped as it removed the folder here because Drive no longer had it
            // (`Store::mark_gone_on_drive`), and it is back there: nobody deleted it here.
            (None, Some(r))
                if r.is_dir
                    && mode == SyncMode::TwoWay
                    && base.is_some_and(|b| b.is_dir && b.remote_id.is_none()) =>
            {
                self.mkdir_local(key, local_rel);
            }
            (None, Some(r)) if r.is_dir => {
                if base_dir && mode == SyncMode::TwoWay && propagate && self.drive_changed_under(key) {
                    // Trashing the folder would take Drive's new files with it (after downloading them, so
                    // they would then be deleted on the device too). The synced files in it are deleted
                    // one by one; the folder stays.
                    self.skip(key, PlanReason::FolderKeptOnDrive, true);
                } else if base_dir
                    && mode.uploads()
                    && propagate
                    && matches!(mode, SyncMode::TwoWay | SyncMode::UploadMirror)
                {
                    self.delete_remote(key, r, true, PlanReason::FolderRemovedHere);
                } else if mode == SyncMode::UploadMirror {
                    self.delete_remote(key, r, true, PlanReason::MirrorFolderNotHere);
                } else if mode.downloads() {
                    self.mkdir_local(key, local_rel);
                }
            }
            (None, None) => self.forget(key),
            // A file on one side and a folder on the other: keep both by renaming the local one.
            (Some(l), Some(r)) => self.conflict_action(key, l, r, local_rel),
            // parity: a baseline folder that is now a file on one side and gone on the other is left
            // alone, as in 1.1.4.
            _ => {}
        }
        Ok(())
    }

    /// A Google file took the name of a synced real file and is not exported: the file's row goes, or
    /// it would read as deleted on Drive once the Google file has another name.
    fn forget_real_row(&mut self, key: &str, base: Option<&BaselineEntry>) {
        if base.is_some_and(|b| b.export_mime.is_none()) {
            self.forget(key);
        }
    }

    fn plan_export(
        &mut self,
        key: &'a str,
        base: Option<&BaselineEntry>,
        l: Option<&LocalEntry>,
        r: Option<&RemoteEntry>,
        local_rel: &str,
    ) {
        if let Some(r) = r
            && r.google_mime.is_none()
        {
            // A regular file now sits where a Google Doc used to be: drop the export mirror; the file
            // syncs normally on the next run.
            if l.is_some() && base.is_some_and(|b| !self.shared_with_a_live_export(key, b)) {
                self.delete_local(key, local_rel, false, PlanReason::GoogleFileReplaced);
            } else {
                self.forget(key);
            }
            return;
        }
        if !self.cfg.mode.downloads() || !self.cfg.docs_export {
            if r.is_some() {
                self.forget_real_row(key, base);
                self.skip(key, PlanReason::GoogleFileLeftOut, false);
            } else if l.is_none() {
                self.forget(key);
            }
            return;
        }
        let Some(r) = r else {
            // The doc was removed on Drive: remove the local export too (it is never the source of truth).
            if l.is_some() && base.is_some_and(|b| !self.shared_with_a_live_export(key, b)) {
                self.delete_local(key, local_rel, false, PlanReason::GoogleFileRemoved);
            } else {
                self.forget(key);
            }
            return;
        };
        let google_mime = r.google_mime.as_deref().unwrap_or_default();
        let Some(target) = export_target(google_mime, self.cfg.docs_format == DocsFormat::Pdf) else {
            self.forget_real_row(key, base);
            let why = PlanReason::GoogleFileNoFormat;
            self.skip_as(key, why, format!("{} {google_mime}", why.text()), false);
            return;
        };
        // A Google file never takes another item's local name: the export would overwrite that
        // file here and then read as its edit and be uploaded over it on Drive (#139).
        self.note_export_under_a_real_row(key, base);
        // Where its folder is here now: the export it had may still be where the Google file was before.
        let folder = mapped_local_rel_with(key, self.input, self.cfg.name_rules);
        let export_rel = self.pick_export_rel(key, base, parent_of(&folder), google_mime, target);
        // Two exports of one run never share a name either.
        self.claim(key, &export_rel);
        let drifted = match (l, base) {
            (Some(l), Some(b)) => l.size != b.local_size || l.mtime != b.local_mtime,
            _ => false,
        };
        let changed = match base {
            None => true,
            Some(b) => {
                b.remote_version != r.version
                    || b.remote_mtime != Some(r.mtime)
                    || l.is_none()
                    || b.local_rel != export_rel
            }
        };
        if drifted {
            let was = base.map_or(export_rel.as_str(), |b| b.local_rel.as_str());
            let claimed = self
                .claims
                .as_ref()
                .and_then(|c| c.get(&name_key(was)))
                .is_some_and(|keys| keys.iter().any(|k| *k != key && !k.is_empty()));
            let (words, becomes) = if name_key(was) == name_key(&export_rel) {
                (
                    "note.google_copy_edited_binned",
                    "the edited copy goes to the recycle bin and the Drive version is exported again"
                        .to_owned(),
                )
            } else if claimed {
                (
                    "note.google_copy_edited_name_taken",
                    format!(
                        "the edited copy goes to the recycle bin if another file takes that name here, and stays otherwise. The Drive version is exported to '{export_rel}'"
                    ),
                )
            } else if self.cfg.mode == SyncMode::DownloadMirror {
                (
                    "note.google_copy_edited_mirror",
                    format!(
                        "the Drive version is exported to '{export_rel}'. This pair mirrors Drive, so the next sync moves the edited copy to the recycle bin"
                    ),
                )
            } else {
                (
                    "note.google_copy_edited_kept",
                    format!(
                        "it stays there as a file of its own and the Drive version is exported to '{export_rel}'"
                    ),
                )
            };
            self.warnings.push(Note::new(
                words,
                Values::default().file(was).other(export_rel.clone()),
                format!(
                    "Local copy of exported doc '{was}' was modified on the device; {becomes} (Google Docs cannot be uploaded back)."
                ),
            ));
        }
        if changed || drifted {
            let why = if drifted {
                PlanReason::GoogleCopyEdited
            } else {
                PlanReason::GoogleFileChanged
            };
            self.n.exports += 1;
            self.actions.push(Action::Export {
                key: key.to_owned(),
                remote: r.clone(),
                local_rel: export_rel,
                mime: target.mime.to_owned(),
                reason: why.text().to_owned(),
                why: Some(why),
            });
        }
    }

    fn plan_file(
        &mut self,
        key: &str,
        base: Option<&BaselineEntry>,
        l: Option<&LocalEntry>,
        r: Option<&RemoteEntry>,
        local_rel: &str,
    ) -> Result<(), NeedHash> {
        let cfg = self.cfg;
        let limit = cfg.max_file_size;
        if limit > 0 {
            // A Drive file is skipped only when there is no local copy either.
            let synced = base.is_some_and(|b| b.local_hash.is_some());
            let local_too_big = l.is_some_and(|l| over_size_limit(limit, l.size, synced));
            let remote_too_big =
                l.is_none() && r.is_some_and(|r| r.size.unwrap_or(0) > limit) && base.is_none();
            if local_too_big || remote_too_big {
                self.skip(key, PlanReason::SizeLimit, false);
                return Ok(());
            }
        }

        let local_side = match (l, base) {
            (None, None) => Side::Absent,
            (None, Some(_)) => Side::Deleted,
            (Some(l), None) => Side::New(l),
            (Some(l), Some(b)) if l.size == b.local_size && l.mtime == b.local_mtime => Side::Unchanged(l),
            (Some(l), Some(b)) => {
                if Some(self.hash_of(l)?) == b.local_hash.as_deref() {
                    Side::Unchanged(l)
                } else {
                    Side::Changed(l)
                }
            }
        };
        let remote_side = match (r, base) {
            (None, None) => Side::Absent,
            (None, Some(_)) => Side::Deleted,
            (Some(r), None) => Side::New(r),
            (Some(r), Some(b)) => {
                if remote_unchanged_by_identity(r, b) || (r.md5.is_some() && r.md5 == b.remote_md5) {
                    Side::Unchanged(r)
                } else {
                    Side::Changed(r)
                }
            }
        };

        // Same content under a new size or time (a git checkout, a copy back): record the new stat
        // once, or the file is hashed again on every run.
        let stat_drifted = local_side.is_unchanged()
            && remote_side.is_unchanged()
            && matches!((l, base), (Some(l), Some(b)) if l.size != b.local_size || l.mtime != b.local_mtime);
        // An unchanged file whose row has no MD5 yet but whose listing has one: record it, so the
        // MD5 decides from now on and a version Drive raises by itself is not read as a change.
        let md5_learned = local_side.is_unchanged()
            && remote_side.is_unchanged()
            && matches!((r, base), (Some(r), Some(b)) if r.md5.is_some() && b.remote_md5.is_none());
        let planned = self.actions.len();
        let result = self.plan_by_mode(key, base, l, r, local_rel, local_side, remote_side);
        if result.is_ok() && (stat_drifted || md5_learned) && self.actions.len() == planned {
            self.refresh(key, l, r, local_rel);
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_by_mode(
        &mut self,
        key: &str,
        base: Option<&BaselineEntry>,
        l: Option<&LocalEntry>,
        r: Option<&RemoteEntry>,
        local_rel: &str,
        local_side: Side<'_, LocalEntry>,
        remote_side: Side<'_, RemoteEntry>,
    ) -> Result<(), NeedHash> {
        let cfg = self.cfg;
        use Side::*;
        match cfg.mode {
            SyncMode::TwoWay => match local_side {
                Absent => match remote_side {
                    New(r) | Changed(r) | Unchanged(r) => {
                        self.download(key, r, l, local_rel, PlanReason::NewOnDrive)
                    }
                    Deleted | Absent => self.forget(key),
                },
                New(l_entry) => match remote_side {
                    Absent | Deleted => self.upload(key, l_entry, r, PlanReason::NewHere),
                    New(r_entry) | Changed(r_entry) | Unchanged(r_entry) => {
                        self.adopt_or_conflict(key, l_entry, r_entry, local_rel)?
                    }
                },
                Unchanged(l_entry) => match remote_side {
                    Unchanged(_) => {
                        if base.is_some_and(|b| b.local_rel != local_rel) {
                            self.refresh(key, l, r, local_rel);
                        }
                    }
                    Changed(r_entry) | New(r_entry) => {
                        if !self.adopt_if_same(key, l, r, local_rel)? {
                            self.download(key, r_entry, l, local_rel, PlanReason::ChangedOnDrive);
                        }
                    }
                    Deleted => {
                        if cfg.propagate_deletions {
                            self.delete_local(key, local_rel, false, PlanReason::DeletedOnDrive);
                        } else {
                            self.upload(key, l_entry, r, PlanReason::DeletedOnDriveSentAgain);
                        }
                    }
                    Absent => self.upload(key, l_entry, r, PlanReason::MissingOnDrive),
                },
                Changed(l_entry) => match remote_side {
                    Unchanged(_) | Absent | Deleted => self.upload(key, l_entry, r, PlanReason::ChangedHere),
                    Changed(r_entry) | New(r_entry) => {
                        self.adopt_or_conflict(key, l_entry, r_entry, local_rel)?
                    }
                },
                Deleted => match remote_side {
                    Unchanged(r_entry) => {
                        if cfg.propagate_deletions {
                            self.delete_remote(key, r_entry, false, PlanReason::DeletedHere);
                        } else {
                            self.download(key, r_entry, l, local_rel, PlanReason::DeletedHereBroughtBack);
                        }
                    }
                    Changed(r_entry) | New(r_entry) => {
                        self.download(key, r_entry, l, local_rel, PlanReason::ChangedOnDriveAfterDelete)
                    }
                    Deleted | Absent => self.forget(key),
                },
            },
            SyncMode::UploadOnly | SyncMode::UploadThenDelete => match local_side {
                New(l_entry) | Changed(l_entry) => {
                    if !self.adopt_if_same(key, l, r, local_rel)? {
                        self.upload(key, l_entry, r, PlanReason::NewOrChangedHere);
                    }
                }
                Unchanged(_) => {
                    if r.is_none() && base.is_some_and(|b| b.remote_id.is_some()) {
                        // Already uploaded once; Drive deleted it on purpose.
                        self.skip(key, PlanReason::AlreadyUploaded, false);
                    } else if r.is_some() && remote_side.is_changed() {
                        self.refresh(key, l, r, local_rel);
                    }
                }
                Deleted => self.forget(key),
                Absent => {
                    if r.is_none() {
                        self.forget(key);
                    }
                }
            },
            SyncMode::UploadMirror => match local_side {
                New(l_entry) | Changed(l_entry) => {
                    if !self.adopt_if_same(key, l, r, local_rel)? {
                        self.upload(key, l_entry, r, PlanReason::MirrorHere);
                    }
                }
                Unchanged(l_entry) => match remote_side {
                    Changed(_) | New(_) => {
                        if !self.adopt_if_same(key, l, r, local_rel)? {
                            self.upload(key, l_entry, r, PlanReason::MirrorHereOverDrive);
                        }
                    }
                    Deleted | Absent => self.upload(key, l_entry, r, PlanReason::MirrorMissingOnDrive),
                    Unchanged(_) => {}
                },
                Deleted | Absent => match r {
                    Some(r) => self.delete_remote(key, r, false, PlanReason::MirrorNotHere),
                    None => self.forget(key),
                },
            },
            SyncMode::DownloadOnly | SyncMode::DownloadThenDelete => match remote_side {
                New(r_entry) | Changed(r_entry) => {
                    if !self.adopt_if_same(key, l, r, local_rel)? {
                        self.download(key, r_entry, l, local_rel, PlanReason::NewOrChangedOnDrive);
                    }
                }
                Unchanged(_) => {
                    if l.is_none() && base.is_some_and(|b| b.local_hash.is_some()) {
                        self.skip(key, PlanReason::AlreadyDownloaded, false);
                    } else if l.is_some() && local_side.is_changed() {
                        self.refresh(key, l, r, local_rel);
                    }
                }
                Deleted => self.forget(key),
                Absent => {
                    if l.is_none() {
                        self.forget(key);
                    }
                }
            },
            SyncMode::DownloadMirror => match remote_side {
                New(r_entry) | Changed(r_entry) => {
                    if !self.adopt_if_same(key, l, r, local_rel)? {
                        self.download(key, r_entry, l, local_rel, PlanReason::MirrorDrive);
                    }
                }
                Unchanged(r_entry) => match local_side {
                    Changed(_) | New(_) => {
                        if !self.adopt_if_same(key, l, r, local_rel)? {
                            self.download(key, r_entry, l, local_rel, PlanReason::MirrorDriveOverHere);
                        }
                    }
                    Deleted | Absent => {
                        self.download(key, r_entry, l, local_rel, PlanReason::MirrorMissingHere)
                    }
                    Unchanged(_) => {}
                },
                Deleted | Absent => {
                    if l.is_some() {
                        self.delete_local(key, local_rel, false, PlanReason::MirrorNotOnDrive);
                    } else {
                        self.forget(key);
                    }
                }
            },
        }
        Ok(())
    }

    /// Both sides changed (or are new): identical content is adopted, anything else is a conflict
    /// resolved by the pair's policy.
    fn adopt_or_conflict(
        &mut self,
        key: &str,
        l: &LocalEntry,
        r: &RemoteEntry,
        local_rel: &str,
    ) -> Result<(), NeedHash> {
        if self.same_content(Some(l), Some(r))? {
            self.adopt(key, l, r, local_rel);
            return Ok(());
        }
        match self.cfg.conflict_policy {
            ConflictPolicy::KeepBoth => self.conflict_action(key, l, r, local_rel),
            ConflictPolicy::LocalWins => self.upload(key, l, Some(r), PlanReason::ConflictHereWins),
            ConflictPolicy::RemoteWins => {
                self.download(key, r, Some(l), local_rel, PlanReason::ConflictDriveWins)
            }
            ConflictPolicy::NewerWins => {
                if l.mtime >= r.mtime {
                    self.upload(key, l, Some(r), PlanReason::ConflictHereNewer);
                } else {
                    self.download(key, r, Some(l), local_rel, PlanReason::ConflictDriveNewer);
                }
            }
            ConflictPolicy::Skip => self.skip(key, PlanReason::ChangedOnBothSides, true),
        }
        Ok(())
    }

    /// One local path, two items: one of them is gone from Drive and another lands where it was (a file
    /// restored under the name of a Google file's old export, two Drive names this disk gives one name).
    /// Deletions run last and would take the new item along, and the next run would read that as a
    /// person's deletion on every device. So the old item only loses its record. And where the old one
    /// was changed here and goes back to Drive, nothing is written over it.
    fn one_item_per_place(&mut self) {
        let sent: HashSet<String> = self
            .actions
            .iter()
            .filter_map(|a| match a {
                Action::Upload { local, .. } => Some(local.rel.clone()),
                _ => None,
            })
            .collect();
        let why = PlanReason::ChangedOnBothSides;
        for a in &mut self.actions {
            if let Action::Download {
                key,
                remote,
                local_rel,
                ..
            } = a
                && sent.contains(local_rel.as_str())
            {
                self.n.downloads -= 1;
                self.n.download_bytes -= remote.size.unwrap_or(0);
                self.n.skips += 1;
                *a = Action::Skip {
                    key: std::mem::take(key),
                    reason: why.text().to_owned(),
                    why: Some(why),
                    warn: true,
                };
            }
        }
        let mut written: HashSet<(bool, String)> = self
            .actions
            .iter()
            .filter_map(|a| match a {
                Action::Download { local_rel, .. }
                | Action::Export { local_rel, .. }
                | Action::Conflict { local_rel, .. } => Some((false, local_rel.clone())),
                Action::MkdirLocal { local_rel, .. } => Some((true, local_rel.clone())),
                _ => None,
            })
            .collect();
        let respelled = |rel: &String| self.input.respelled.get(rel).cloned();
        let old: Vec<String> = written.iter().filter_map(|(_, rel)| respelled(rel)).collect();
        written.extend(old.into_iter().map(|rel| (false, rel)));
        for a in &mut self.actions {
            if let Action::DeleteLocal {
                key,
                local_rel,
                is_dir,
                ..
            } = a
                && written.contains(&(*is_dir, local_rel.clone()))
            {
                self.n.delete_local -= 1;
                let sample = format!("device: {local_rel}");
                self.delete_samples.retain(|s| *s != sample);
                *a = Action::Forget {
                    key: std::mem::take(key),
                };
            }
        }
    }

    fn finish(mut self, keys: &[&str]) -> SyncPlan {
        self.one_item_per_place();
        let Ctx {
            input,
            cfg,
            actions,
            warnings,
            delete_samples,
            n,
            ..
        } = self;

        let mut ordered: Vec<Action> = Vec::with_capacity(actions.len());
        let mut mkdirs: Vec<&Action> = actions.iter().filter(|a| a.is_mkdir()).collect();
        mkdirs.sort_by_key(|a| depth(a.key()));
        let mut deletes: Vec<&Action> = actions.iter().filter(|a| a.is_delete()).collect();
        deletes.sort_by_key(|a| std::cmp::Reverse(depth(a.key())));
        ordered.extend(mkdirs.into_iter().cloned());
        ordered.extend(
            actions
                .iter()
                .filter(|a| !a.is_mkdir() && !a.is_delete())
                .cloned(),
        );
        ordered.extend(deletes.into_iter().cloned());

        let count_files = |it: &mut dyn Iterator<Item = bool>| it.filter(|is_dir| !is_dir).count() as u32;
        let local_files = count_files(&mut input.local.values().map(|l| l.is_dir));
        let remote_files = count_files(&mut input.remote.values().map(|r| r.is_dir));
        let baseline_files = count_files(&mut input.baseline.values().map(|b| b.is_dir));
        let delete_local_files = actions
            .iter()
            .filter(|a| matches!(a, Action::DeleteLocal { is_dir: false, .. }))
            .count() as u32;
        let delete_remote_files = actions
            .iter()
            .filter(|a| matches!(a, Action::DeleteRemote { is_dir: false, key, .. } if !input.asked.contains(key)))
            .count() as u32;
        let mut going = actions.iter().filter_map(|a| match a {
            Action::DeleteLocal {
                is_dir: false, key, ..
            } => Some(key),
            Action::DeleteRemote {
                is_dir: false, key, ..
            } => Some(key).filter(|k| !input.asked.contains(*k)),
            _ => None,
        });
        // A yes is for the files it was asked about, and a file that was asked about waits for it.
        let asks = match &input.approved {
            Some(approved) if cfg.guards.approved_once => going.any(|k| !approved.contains(k)),
            _ => !cfg.guards.approved_once && going.any(|k| input.held.contains(k)),
        };
        let mut guards = if asks {
            cfg.guards.still_asking()
        } else {
            cfg.guards
        };
        if input.started && !actions.iter().any(Action::is_delete) {
            guards.first_merge_guard = false;
        }
        let block = guards::evaluate(
            &guards,
            &GuardInput {
                baseline_files,
                local_files,
                remote_files,
                delete_local_files,
                delete_remote_files,
            },
        );

        // Files that already match and will not be touched (the preview's headline number).
        let touched: HashSet<&str> = actions
            .iter()
            .filter(|a| {
                matches!(
                    a,
                    Action::Upload { .. }
                        | Action::Download { .. }
                        | Action::Export { .. }
                        | Action::DeleteLocal { .. }
                        | Action::DeleteRemote { .. }
                        | Action::Conflict { .. }
                        | Action::Skip { .. }
                )
            })
            .map(Action::key)
            .collect();
        let unchanged = keys
            .iter()
            .filter(|k| {
                !touched.contains(**k)
                    && (input.local.get(**k).is_some_and(|l| !l.is_dir)
                        || input.remote.get(**k).is_some_and(|r| !r.is_dir))
            })
            .count() as u32;

        let blocked = block.is_some();
        let held = block
            .as_ref()
            .map(|b| guards::held(b, delete_local_files, delete_remote_files));
        let summary = PlanSummary {
            held,
            not_compared: 0,
            uploads: n.uploads,
            upload_bytes: n.upload_bytes,
            downloads: n.downloads,
            download_bytes: n.download_bytes,
            exports: n.exports,
            delete_local: n.delete_local,
            delete_remote: n.delete_remote,
            conflicts: n.conflicts,
            mkdirs: n.mkdirs,
            skips: n.skips,
            local_files,
            remote_files,
            warnings: warnings.iter().map(|w| w.text.clone()).collect(),
            warning_words: warnings.into_iter().map(|w| w.words).collect(),
            sample_deletes: delete_samples,
            unchanged,
            blocked_kind: block.as_ref().map(|b| b.kind),
            blocked_side: block.as_ref().and_then(|b| b.side),
            blocked_percent: block.as_ref().map_or(0, |b| b.percent),
            blocked_count: block.as_ref().map_or(0, |b| b.count),
            blocked_reason: block.map(|b| b.reason),
            moved_after_transfer: match cfg.mode {
                SyncMode::UploadThenDelete => n.uploads,
                SyncMode::DownloadThenDelete => n.downloads,
                _ => 0,
            },
        };
        SyncPlan {
            actions: ordered,
            summary,
            blocked,
        }
    }
}

/// Same Drive file and same content as the baseline: same id and MD5, or same version when the
/// baseline has no MD5. A row recorded without one (Drive reported none then, as vaults did
/// before 2026-11) keeps its version identity once the listing reports an MD5, so an upgrade
/// transfers nothing; `plan_file` then records the MD5.
pub(crate) fn remote_unchanged_by_identity(r: &RemoteEntry, b: &BaselineEntry) -> bool {
    Some(&r.id) == b.remote_id.as_ref()
        && match (&r.md5, &b.remote_md5) {
            (Some(now), Some(then)) => now == then,
            (None, Some(_)) => false,
            // A version Drive left out proves nothing.
            (_, None) => r.version.is_some() && r.version == b.remote_version,
        }
}
