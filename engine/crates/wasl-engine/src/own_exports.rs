//! Which files on the device are the exports Wasl wrote, looked at before a run is planned: a stopped
//! run can leave an export its record doesn't know yet, and a person can put a file of their own where
//! an export was. An export is never uploaded, and a file of the person's own is never taken for one.

use crate::support::{Copies, HashCache};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use wasl_core::{BaselineEntry, LocalEntry};
use wasl_fs::LocalFs;

/// The device time in the record of an export that is about to take a name that was free. The record
/// holds the content's hash; the time follows once the file is in place.
pub(crate) const NOT_IN_PLACE_YET: i64 = -1;

#[derive(Default)]
pub(crate) struct Looked {
    /// Records of exports a stopped run put in place, now with the file's time.
    pub finished: Vec<BaselineEntry>,
    /// Keys of records whose file here is a person's own.
    pub replaced: Vec<String>,
    /// Exports with other content than Wasl gave them, by their path here.
    pub edited: Vec<String>,
}

/// Looks at every export in `baseline` that is not as it was recorded. Reads only files of which the
/// size alone doesn't tell.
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
    // `None`: it can't be read now.
    let md5 = |e: &LocalEntry| hashes.hash_blocking(fs, e, &copies).ok().map(|h| h.md5);
    let is = |hash: &Option<String>, md5: &str| hash.as_deref().is_some_and(|h| h.eq_ignore_ascii_case(md5));
    for (key, b) in baseline.iter().filter(|(_, b)| b.export_mime.is_some()) {
        let Some(l) = here.get(b.local_rel.as_str()) else {
            continue;
        };
        if (l.size, l.mtime) == (b.local_size, b.local_mtime) {
            continue;
        }
        let same_size = l.size == b.local_size;
        if b.local_mtime == NOT_IN_PLACE_YET {
            match same_size.then(|| md5(l)) {
                Some(Some(m)) if is(&b.local_hash, &m) => out.finished.push(BaselineEntry {
                    local_mtime: l.mtime,
                    ..b.clone()
                }),
                // As big as the export and unreadable now: the next run looks again.
                Some(None) => {}
                _ => out.replaced.push(key.clone()),
            }
            continue;
        }
        // A synced file gone from its place here, with this very content: it was moved onto the export.
        let mut gone = baseline
            .values()
            .filter(|o| {
                !o.is_dir
                    && o.export_mime.is_none()
                    && o.local_hash.is_some()
                    && o.local_size == l.size
                    && !here.contains_key(o.local_rel.as_str())
            })
            .peekable();
        if gone.peek().is_none() && !same_size {
            out.edited.push(b.local_rel.clone());
            continue;
        }
        match md5(l) {
            Some(m) if gone.any(|o| is(&o.local_hash, &m)) => out.replaced.push(key.clone()),
            Some(m) if !is(&b.local_hash, &m) => out.edited.push(b.local_rel.clone()),
            _ => {}
        }
    }
    out
}
