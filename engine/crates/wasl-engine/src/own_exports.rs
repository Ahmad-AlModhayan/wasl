//! Which files on the device are the exports Wasl wrote, looked at before a run is planned: a stopped
//! run can leave an export its record doesn't know yet, and a person can put a file of their own where
//! an export was. An export is never uploaded, and a file of the person's own is never taken for one.

use crate::support::{Copies, HashCache};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use wasl_core::planner::is_kept_export;
use wasl_core::{BaselineEntry, LocalEntry, RemoteEntry};
use wasl_fs::LocalFs;

/// The device time in the record of an export that is about to take a name that was free. The record
/// holds the content's hash; the time follows once the file is in place.
pub(crate) const NOT_IN_PLACE_YET: i64 = -1;

#[derive(Default)]
pub(crate) struct Looked {
    /// Records of exports that hold what Wasl gave them, now with the size and time the disk lists: a
    /// stopped run put them in place, or only the listing changed.
    pub finished: Vec<BaselineEntry>,
    /// Keys of records whose file here is a person's own.
    pub replaced: Vec<String>,
    /// Exports with other content than Wasl gave them, by their path here.
    pub edited: Vec<String>,
}

/// Looks at every export in `baseline` that is not listed as it was recorded, and reads it: a size
/// proves nothing, as Android may list a file it has just written as empty (#214).
pub(crate) fn look(
    fs: &Arc<dyn LocalFs>,
    hashes: &HashCache,
    baseline: &BTreeMap<String, BaselineEntry>,
    scanned: &[LocalEntry],
) -> Looked {
    let mut out = Looked::default();
    let here: HashMap<&str, &LocalEntry> = scanned
        .iter()
        .filter(|e| !e.is_dir)
        .map(|e| (e.rel.as_str(), e))
        .collect();
    let copies = Copies::default();
    for (key, b) in baseline.iter().filter(|(_, b)| b.export_mime.is_some()) {
        let Some(l) = here.get(b.local_rel.as_str()) else {
            continue;
        };
        if (l.size, l.mtime) == (b.local_size, b.local_mtime) {
            continue;
        }
        // It can't be read now: the next run looks again.
        let Ok(now) = hashes.hash_blocking(fs, l, &copies) else {
            continue;
        };
        let is = |o: &BaselineEntry| {
            let hash = o.local_hash.as_deref();
            hash.is_some_and(|h| h.eq_ignore_ascii_case(&now.md5))
        };
        // A synced file gone from its place here, with this very content, was moved onto the export.
        let moved_here = || {
            baseline
                .values()
                .filter(|o| !o.is_dir && o.export_mime.is_none())
                .any(|o| is(o) && !here.contains_key(o.local_rel.as_str()))
        };
        if is(b) {
            out.finished.push(BaselineEntry {
                local_size: l.size,
                local_mtime: l.mtime,
                ..b.clone()
            });
        } else if b.local_mtime == NOT_IN_PLACE_YET || moved_here() {
            out.replaced.push(key.clone());
        } else if !is_kept_export(b) {
            out.edited.push(b.local_rel.clone());
        }
    }
    out
}

/// Records of files a stopped run was about to remove here, because Drive no longer had them, that are
/// back on Drive as they were synced while the person changed or renamed the file here: with what Drive
/// has now, so that the change here counts, not Drive's. A file gone from here without a trace was
/// removed by that run, and stays marked.
pub(crate) fn still_here(
    fs: &Arc<dyn LocalFs>,
    hashes: &HashCache,
    baseline: &BTreeMap<String, BaselineEntry>,
    scanned: &[LocalEntry],
    remote: &BTreeMap<String, RemoteEntry>,
) -> Vec<BaselineEntry> {
    let same = |a: &Option<String>, b: &Option<String>| matches!((a, b), (Some(a), Some(b)) if a.eq_ignore_ascii_case(b));
    let copies = Copies::default();
    let known: HashSet<&str> = baseline.values().map(|b| b.local_rel.as_str()).collect();
    let marked = baseline.values().filter(|b| is_marked(b));
    marked
        .filter_map(|b| {
            let r = remote.get(&b.key).filter(|r| same(&r.md5, &b.local_hash))?;
            let files = || scanned.iter().filter(|e| !e.is_dir);
            // A rename keeps the size and the time.
            let renamed = |e: &LocalEntry| {
                (e.size, e.mtime) == (b.local_size, b.local_mtime)
                    && !known.contains(e.rel.as_str())
                    && hashes
                        .hash_blocking(fs, e, &copies)
                        .is_ok_and(|h| same(&Some(h.md5), &b.local_hash))
            };
            (files().any(|e| e.rel == b.local_rel) || files().any(renamed)).then(|| BaselineEntry {
                remote_id: Some(r.id.clone()),
                remote_md5: r.md5.clone(),
                remote_version: r.version,
                ..b.clone()
            })
        })
        .collect()
}

/// Whether `b` is a file's record as [`wasl_store::Store::mark_gone_on_drive`] leaves it.
pub(crate) fn is_marked(b: &BaselineEntry) -> bool {
    !b.is_dir
        && b.export_mime.is_none()
        && b.remote_id.is_some()
        && b.remote_md5.is_none()
        && b.remote_version.is_none()
}
