//! A look at a pair's folder without a sync: does it hold anything the last sync didn't leave there?
//! For what the folder's watcher missed. No file is read and nothing is written.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};

use wasl_core::nway::Index;
use wasl_core::{Route, SyncMode};

use crate::Engine;

/// What the last sync left at one local path.
struct Left {
    is_dir: bool,
    size: u64,
    mtime: i64,
}

impl Engine {
    /// Compares the names, sizes and times in the pair's folder with what the last sync left (what
    /// [`Engine::as_last_synced`] asks for one path) and returns a number that stands for the
    /// differences: the same ones give the same number. `None` without any, before the first sync, and
    /// when the folder can't be read. Something that stays different after a sync (a name that clashes,
    /// a file that can't be read) is a difference too, so the caller keeps the number.
    /// Lists the whole folder: may block for as long as the place it is on does.
    pub fn changed_since_last_sync(&self, pair_id: &str) -> Option<u64> {
        let pair = self.pair(pair_id).ok()?;
        let fs = self.env.local_fs(&pair).ok()?;
        if crate::support::root_gone(fs.as_ref()).is_some() {
            return None;
        }
        // Per side the pair syncs with, the local paths and what they were. The key each stands for.
        let mut sides: Vec<BTreeMap<String, Left>> = Vec::new();
        let mut keys: HashMap<String, String> = HashMap::new();
        {
            let s = self.store.lock();
            if pair.route != Route::Drive
                && let Some(index) = s.load_index(pair_id).ok()?
            {
                sides.push(index_side(fs.as_ref(), index, &mut keys));
            }
            // Of a folder whose changes here don't stay in step with Drive (it only downloads, or files
            // leave it once they are uploaded) every one would be a difference for good.
            let in_step = matches!(
                pair.method,
                SyncMode::TwoWay | SyncMode::UploadOnly | SyncMode::UploadMirror
            );
            if pair.route != Route::Devices && in_step && !pair.status.only_drive_waits() {
                let base = s.load_baseline(pair_id).ok()?;
                sides.push(
                    base.into_values()
                        .map(|b| {
                            let left = Left {
                                is_dir: b.is_dir,
                                size: b.local_size,
                                mtime: b.local_mtime,
                            };
                            if b.local_rel != b.key {
                                keys.insert(b.local_rel.clone(), b.key);
                            }
                            (b.local_rel, left)
                        })
                        .collect(),
                );
            }
        }
        if sides.is_empty() || pair.status.last_run_at.is_none() {
            return None;
        }
        let key_of = |rel: &str| keys.get(rel).cloned().unwrap_or_else(|| rel.to_owned());
        let scan = wasl_fs::scan(fs.as_ref(), crate::engine::rules_builder(&pair), &key_of, || {
            false
        })
        .ok()?;
        let mut differ: Vec<(&str, u64, i64)> = Vec::new();
        for left in &sides {
            for e in &scan.entries {
                let name = e.rel.rsplit('/').next().unwrap_or(&e.rel);
                let same = left.get(&e.rel).is_some_and(|l| {
                    l.is_dir == e.is_dir && (e.is_dir || (l.size == e.size && l.mtime == e.mtime))
                });
                if !same && !wasl_fs::is_internal_name(name) {
                    differ.push((&e.rel, e.size, e.mtime));
                }
            }
            let there: HashSet<&str> = scan.entries.iter().map(|e| e.rel.as_str()).collect();
            // Nothing is known of what is in a folder that can't be read.
            let hidden = |rel: &str| {
                scan.unreadable
                    .iter()
                    .any(|d| rel.strip_prefix(d.as_str()).is_some_and(|r| r.starts_with('/')))
            };
            for (rel, l) in left {
                if !there.contains(rel.as_str())
                    && !hidden(rel)
                    && !scan.rules.is_ignored(&key_of(rel), l.is_dir)
                {
                    differ.push((rel, 0, i64::MIN));
                }
            }
        }
        if differ.is_empty() {
            return None;
        }
        differ.sort_unstable();
        let mut h = DefaultHasher::new();
        differ.hash(&mut h);
        Some(h.finish())
    }
}

/// What this device's index says is here, by local path; `keys` takes the names this disk holds in
/// another form. What a rule left out is told to no one, so its entry says nothing about a change.
fn index_side(
    fs: &dyn wasl_fs::LocalFs,
    index: Index,
    keys: &mut HashMap<String, String>,
) -> BTreeMap<String, Left> {
    let live = index
        .entries
        .into_iter()
        .filter(|(_, e)| !e.version.deleted && e.seq != 0);
    live.map(|(key, e)| {
        let rel = crate::devices::local_path(fs, &key);
        if rel != key {
            keys.insert(rel.clone(), key);
        }
        let left = Left {
            is_dir: e.version.is_dir,
            size: e.local_size,
            mtime: e.local_mtime,
        };
        (rel, left)
    })
    .collect()
}
