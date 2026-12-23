//! What a run with Drive looks at first in a folder that syncs with this person's devices too: the
//! other devices put things on Drive, and bring things here, that this device didn't make itself.

use crate::error::Result;
use crate::remote::{Listing, Remote};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use wasl_core::docs::export_target;
use wasl_core::names::NameRules;
use wasl_core::paths::{name_of, parent_of};
use wasl_core::planner::{export_distinct_local_rel, export_local_rel, mapped_local_rel_with};
use wasl_core::{BaselineEntry, LocalEntry, PlanInput, RemoteEntry};

/// How many of the names an export takes beside a real file of its own name are looked for.
const OTHER_NAMES: u32 = 3;
/// How far apart two times of one file may be: some disks keep only every second one.
const SAME_TIME_MS: u64 = 2_000;

/// Two devices can make the same folder on Drive at the same moment, and a listing goes by the newest
/// of the two. In a folder like this the one made first counts, as it does for the device that makes
/// one ([`crate::Named::made`]); one this device synced already stays the one it syncs. The other is
/// still reported as a second item with this name.
pub(crate) async fn list_the_folder_that_counts(
    remote: &dyn Remote,
    root_id: &str,
    drive_id: Option<&str>,
    baseline: &BTreeMap<String, BaselineEntry>,
    listing: &mut Listing,
) -> Result<()> {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    // From the top: another folder of a name brings its own names below it.
    while let Some(key) = listing
        .duplicates
        .iter()
        .filter(|k| !seen.contains(*k))
        .min_by_key(|k| k.len())
        .cloned()
    {
        seen.insert(key.clone());
        let Some(listed) = listing.entries.iter().find(|e| e.key == key && e.is_dir) else {
            continue;
        };
        let synced = baseline
            .get(&key)
            .filter(|b| b.is_dir)
            .and_then(|b| b.remote_id.as_deref());
        if synced == Some(listed.id.as_str()) {
            continue;
        }
        let parent = listed.parent_id.as_deref().unwrap_or(root_id).to_owned();
        let mut found = remote.named(&parent, &listed.name, drive_id).await?;
        found.retain(|n| n.is_dir);
        let counts = found
            .iter()
            .find(|n| synced == Some(n.info.id.as_str()))
            .or_else(|| found.iter().min_by(|a, b| a.made().cmp(&b.made())));
        let Some(id) = counts.map(|n| n.info.id.clone()).filter(|id| *id != listed.id) else {
            continue;
        };
        let Some(now) = remote.take_in(&parent, &id).await? else {
            continue;
        };
        let inside = remote.list_subtree(&id, drive_id).await?;
        let below = format!("{key}/");
        listing.entries.retain(|e| !e.key.starts_with(&below));
        listing.duplicates.retain(|k| !k.starts_with(&below));
        listing.shortcuts.retain(|k| !k.starts_with(&below));
        if let Some(folder) = listing.entries.iter_mut().find(|e| e.key == key) {
            folder.id = now.id;
            folder.mtime = now.mtime;
            folder.version = now.version;
        }
        listing
            .entries
            .extend(inside.entries.into_iter().map(|e| RemoteEntry {
                key: format!("{below}{}", e.key),
                ..e
            }));
        let under = |k: String| format!("{below}{k}");
        listing
            .duplicates
            .extend(inside.duplicates.into_iter().map(under));
        listing.shortcuts.extend(inside.shortcuts.into_iter().map(under));
        listing.properties.extend(inside.properties);
    }
    Ok(())
}

/// The files here that are the exports of Google documents, brought by another device that syncs the
/// folder with Drive too: a row for each, as if this device had exported it. Without one the file
/// reads as a file of the person's own, goes to Drive as such, and the document is exported beside it.
///
/// An export carries the time its document was last changed, to the millisecond, and the devices keep
/// it. That time, a name its export would get, and no other item with that name are what tells it
/// from a file of the person's own, which this must never take for an export.
pub(crate) async fn exports_brought(
    remote: &dyn Remote,
    input: &PlanInput,
    scanned: &[LocalEntry],
    key_of: &(dyn Fn(&str) -> String + Send + Sync),
    prefer_pdf: bool,
    rules: NameRules,
) -> Vec<BaselineEntry> {
    let here: HashMap<&str, &LocalEntry> = scanned
        .iter()
        .filter(|e| !e.is_dir)
        .map(|e| (e.rel.as_str(), e))
        .collect();
    let rows: BTreeSet<&str> = input.baseline.values().map(|b| b.local_rel.as_str()).collect();
    let mut out: Vec<BaselineEntry> = Vec::new();
    for r in input.remote.values() {
        let Some(google) = r.google_mime.as_deref() else {
            continue;
        };
        let Some(target) = export_target(google, prefer_pdf) else {
            continue;
        };
        let row = input.baseline.get(&r.key);
        let names = match row {
            Some(b) if b.export_mime.as_deref() == Some(target.mime) => vec![b.local_rel.clone()],
            Some(_) => continue,
            None => {
                let mapped = mapped_local_rel_with(&r.key, input, rules);
                let (dir, name) = (parent_of(&mapped), name_of(&r.key));
                let other = |n| export_distinct_local_rel(dir, name, google, target, n, rules);
                let plain = export_local_rel(dir, name, target, rules);
                std::iter::once(plain)
                    .chain((1..=OTHER_NAMES).map(other))
                    .collect()
            }
        };
        let known = |rel: &str, e: &LocalEntry| match row {
            Some(b) => (b.local_size, b.local_mtime) == (e.size, e.mtime),
            None => {
                let real = key_of(rel);
                rows.contains(rel)
                    || (real != r.key && input.remote.contains_key(&real))
                    || out.iter().any(|o| o.local_rel == rel)
            }
        };
        let near = |t: i64, e: &LocalEntry| t.abs_diff(e.mtime) <= SAME_TIME_MS;
        let mut found: Vec<(String, &LocalEntry)> = names
            .into_iter()
            .filter_map(|rel| here.get(rel.as_str()).map(|e| (rel, *e)))
            .filter(|(rel, e)| !known(rel, e))
            .collect();
        // A file of the person's own may have the first name.
        found.sort_by_key(|(_, e)| !near(r.mtime, e));
        let Some((rel, e)) = found.into_iter().next() else {
            continue;
        };
        let (remote_mtime, remote_version) = if near(r.mtime, e) {
            (r.mtime, r.version)
        } else if row.is_none()
            && e.mtime < r.mtime
            && let Ok(earlier) = remote.list_revisions(&r.id).await
            && earlier.iter().any(|v| near(v.modified_ms, e))
        {
            // The document as it was before its last change: this run exports it again.
            (e.mtime, None)
        } else {
            continue;
        };
        out.push(BaselineEntry {
            key: r.key.clone(),
            local_rel: rel,
            is_dir: false,
            local_size: e.size,
            local_mtime: e.mtime,
            local_hash: None,
            remote_id: Some(r.id.clone()),
            remote_md5: None,
            remote_size: r.size,
            remote_mtime: Some(remote_mtime),
            remote_version,
            export_mime: Some(target.mime.to_owned()),
        });
    }
    out
}
