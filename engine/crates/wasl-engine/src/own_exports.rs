//! Which files on the device are the exports Wasl wrote, looked at before a run is planned: a stopped
//! run can leave an export its record doesn't know yet, and a person can put a file of their own where
//! an export was. An export is never uploaded, and a file of the person's own is never taken for one.

use crate::support::{Copies, HashCache};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use wasl_core::docs::export_target;
use wasl_core::identity::name_key;
use wasl_core::names::NameRules;
use wasl_core::paths::{name_of, parent_of};
use wasl_core::planner::{export_local_rel, mapped_local_rel_with};
use wasl_core::{BaselineEntry, LocalEntry, PlanInput, RemoteEntry};
use wasl_fs::LocalFs;

/// The device time in the record of an export that is about to take a name that was free. The record
/// holds the content's hash; the time follows once the file is in place.
pub(crate) const NOT_IN_PLACE_YET: i64 = -1;

#[derive(Default)]
pub(crate) struct Looked {
    /// Records of exports that hold what Wasl gave them, now with the size and time the disk lists: a
    /// stopped run put them in place, or only the listing changed.
    pub finished: Vec<BaselineEntry>,
    /// Keys of records whose file here is a person's own from now on, and syncs like one.
    pub own: Vec<String>,
    /// Other exports with content Wasl didn't give them, by their path here.
    pub edited: Vec<String>,
    /// Exports that can't be read now, so nothing tells whether they were edited: key, path here, why.
    pub unread: Vec<(String, String, String)>,
}

/// Looks at every export in `baseline` that is not listed as it was recorded, and reads it: a size
/// proves nothing, as Android may list a file it has just written as empty (#214).
///
/// An edited export is a person's own file once Drive has nothing that stands for it: its Google file is
/// gone, or (`exports` off) a real file on Drive has its name. Taken for an export still, it would go to
/// the bin with the edit.
pub(crate) fn look(
    fs: &Arc<dyn LocalFs>,
    hashes: &HashCache,
    baseline: &BTreeMap<String, BaselineEntry>,
    scanned: &[LocalEntry],
    remote: &BTreeMap<String, RemoteEntry>,
    exports: bool,
) -> Looked {
    let mut out = Looked::default();
    let here: HashMap<&str, &LocalEntry> = scanned
        .iter()
        .filter(|e| !e.is_dir)
        .map(|e| (e.rel.as_str(), e))
        .collect();
    let copies = Copies::default();
    // By name: one that only got another spelling is still that Google file.
    let google: HashSet<String> = remote
        .values()
        .filter(|r| r.google_mime.is_some())
        .map(|r| name_key(&r.key))
        .collect();
    let real: HashSet<String> = match exports {
        true => HashSet::new(),
        false => {
            let real = remote.values().filter(|r| r.google_mime.is_none());
            real.map(|r| name_key(&r.key)).collect()
        }
    };
    let left_alone = |key: &str, b: &BaselineEntry| {
        !google.contains(&name_key(key)) || real.contains(&name_key(&b.local_rel))
    };
    for (key, b) in baseline.iter().filter(|(_, b)| b.export_mime.is_some()) {
        let Some(l) = here.get(b.local_rel.as_str()) else {
            continue;
        };
        if (l.size, l.mtime) == (b.local_size, b.local_mtime) {
            continue;
        }
        let now = match hashes.hash_blocking(fs, l, &copies) {
            Ok(now) => now,
            Err(e) => {
                out.unread.push((key.clone(), l.rel.clone(), e.to_string()));
                continue;
            }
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
        } else if b.local_mtime == NOT_IN_PLACE_YET || left_alone(key, b) || moved_here() {
            out.own.push(key.clone());
        } else {
            out.edited.push(b.local_rel.clone());
        }
    }
    out
}

/// Records of exports whose Google file is in another place of the pair now, by the key they had: with the
/// key of the new place, so that the next export goes there and takes the old one away. Read as a
/// deletion and a new Google file, a folder of them renamed on Drive would ask about every one (#84).
///
/// `input` has the records and their local names, `left` says which keys this run leaves out. A file at
/// the new place already (another device brought it) leaves a record as it is.
pub(crate) fn moved(
    input: &PlanInput,
    remote: &BTreeMap<String, RemoteEntry>,
    scanned: &[LocalEntry],
    prefer_pdf: bool,
    rules: NameRules,
    left: impl Fn(&str) -> bool,
) -> Vec<(String, BaselineEntry)> {
    let gone = input
        .baseline
        .values()
        .filter(|b| b.export_mime.is_some() && !remote.contains_key(&b.key) && !left(&b.key));
    let mut by_id: HashMap<&str, Vec<&BaselineEntry>> = HashMap::new();
    for b in gone {
        if let Some(id) = b.remote_id.as_deref() {
            by_id.entry(id).or_default().push(b);
        }
    }
    if by_id.is_empty() {
        return Vec::new();
    }
    let here: HashSet<String> = scanned.iter().map(|e| name_key(&e.rel)).collect();
    let mut places: HashMap<&str, Vec<&RemoteEntry>> = HashMap::new();
    for r in remote.values().filter(|r| by_id.contains_key(r.id.as_str())) {
        places.entry(r.id.as_str()).or_default().push(r);
    }
    let mut out = Vec::new();
    for (id, rows) in by_id {
        // In several places, nothing tells which of them this one became.
        let (&[b], Some(&[r])) = (rows.as_slice(), places.get(id).map(Vec::as_slice)) else {
            continue;
        };
        let target = r
            .google_mime
            .as_deref()
            .and_then(|m| export_target(m, prefer_pdf));
        let Some(target) = target else { continue };
        let mapped = mapped_local_rel_with(&r.key, input, rules);
        let goes_to = name_key(&export_local_rel(
            parent_of(&mapped),
            name_of(&r.key),
            target,
            rules,
        ));
        if left(&r.key)
            || input.baseline.contains_key(&r.key)
            // Another spelling of its name is followed with the other files'.
            || name_key(&r.key) == name_key(&b.key)
            || (here.contains(&goes_to) && goes_to != name_key(&b.local_rel))
        {
            continue;
        }
        let key = r.key.clone();
        out.push((b.key.clone(), BaselineEntry { key, ..b.clone() }));
    }
    out
}

/// Records of files a stopped run was about to remove here, because Drive no longer had them, that are
/// back on Drive as they were synced while the person changed or renamed the file here: with what Drive
/// has now, so that the change here counts, not Drive's. A file gone from here without a trace, or one
/// that run moved to the bin, stays marked: a file like it under another name is a copy.
///
/// `binned` has the time of the newest deletion of each key in the bin. One from before the mark is an
/// earlier deletion of the file, which came back since (#228). Without the time of the mark, any is taken
/// for that run's: one more copy of a file is better than a copy taken for the file itself.
pub(crate) fn still_here(
    fs: &Arc<dyn LocalFs>,
    hashes: &HashCache,
    baseline: &BTreeMap<String, BaselineEntry>,
    scanned: &[LocalEntry],
    remote: &BTreeMap<String, RemoteEntry>,
    binned: &HashMap<String, i64>,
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
            let went = || {
                let at = binned.get(&b.key);
                at.is_some_and(|at| wasl_store::marked_at(b).is_none_or(|marked| *at >= marked))
            };
            let is_renamed = || !went() && files().any(renamed);
            (files().any(|e| e.rel == b.local_rel) || is_renamed()).then(|| BaselineEntry {
                remote_id: Some(r.id.clone()),
                remote_md5: r.md5.clone(),
                remote_version: r.version,
                remote_mtime: Some(r.mtime),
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
