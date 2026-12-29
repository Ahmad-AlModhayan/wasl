//! Drive can hold two folders of one name in one place. A listing has one of them, the newest, and what
//! is in the other would read as not on Drive. These look inside the others, only to know which files
//! are still there (#82).

use crate::error::Result;
use crate::remote::{Listing, Remote};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use wasl_core::identity::name_key;
use wasl_core::{BaselineEntry, LocalEntry};

/// In how many places the folders left out are looked into in one run. Past it nothing goes that may be
/// in one: Drive is asked about a synced file before it is removed, and a place with a file here that has
/// no record waits. The next run goes on after the ones this run looked into.
pub(crate) const LOOKED_INTO: usize = 20;

/// What is in the folders of one name that a listing left out.
#[derive(Default)]
struct Inside {
    /// Drive ids of all of it, and of the folders themselves.
    ids: HashSet<String>,
    /// The paths in the folder, by their [`name_key`].
    files: HashSet<String>,
    /// Paths that are there twice again: what they hold is not known.
    twice: Vec<String>,
}

/// The folders left out, by the place they share with a listed one.
#[derive(Default)]
pub(crate) struct LeftOut(BTreeMap<String, Inside>);

/// The folder `dir` holds the path `key`: the path in it.
fn inside<'a>(key: &'a str, dir: &str) -> Option<&'a str> {
    key.strip_prefix(dir)?.strip_prefix('/')
}

/// The places one run looks into, from the `from`th on and around, and the others.
fn in_turn(mut places: Vec<&String>, from: usize) -> (Vec<&String>, Vec<&String>) {
    if places.len() <= LOOKED_INTO {
        return (places, Vec::new());
    }
    let start = from % places.len();
    places.rotate_left(start);
    let later = places.split_off(LOOKED_INTO);
    (places, later)
}

impl LeftOut {
    async fn look_into(
        &mut self,
        remote: &dyn Remote,
        root_id: &str,
        drive_id: Option<&str>,
        listing: &Listing,
        place: &str,
    ) -> Result<()> {
        let Some(listed) = listing.entries.iter().find(|e| e.is_dir && e.key == place) else {
            return Ok(());
        };
        if self.0.contains_key(place) {
            return Ok(());
        }
        let parent = listed.parent_id.as_deref().unwrap_or(root_id);
        let mut found = Inside::default();
        for other in remote.named(parent, &listed.name, drive_id).await? {
            if !other.is_dir || other.info.id == listed.id {
                continue;
            }
            let below = match remote.list_subtree(&other.info.id, drive_id).await {
                // Gone since the listing.
                Err(wasl_drive::DriveError::NotFound(_)) => continue,
                below => below?,
            };
            found.ids.insert(other.info.id);
            found.ids.extend(below.entries.iter().map(|e| e.id.clone()));
            let files = below.entries.iter().filter(|e| !e.is_dir);
            found.files.extend(files.map(|e| name_key(&e.key)));
            found.twice.extend(below.duplicates.iter().map(|k| name_key(k)));
        }
        self.0.insert(place.to_owned(), found);
        Ok(())
    }

    /// Looks into the folders left out at `places` when a synced item is no longer listed anywhere.
    pub(crate) async fn for_missing(
        remote: &dyn Remote,
        root_id: &str,
        drive_id: Option<&str>,
        listing: &Listing,
        places: &[String],
        synced: &BTreeMap<String, BaselineEntry>,
        from: usize,
    ) -> Result<LeftOut> {
        let mut out = LeftOut::default();
        let listed: HashSet<&str> = listing.entries.iter().map(|e| e.id.as_str()).collect();
        let missing = |(k, b): (&String, &BaselineEntry)| {
            b.remote_id.as_deref().is_some_and(|id| !listed.contains(id))
                && !places.iter().any(|p| inside(k, p).is_some())
        };
        if synced.iter().any(missing) {
            let folders: HashSet<&str> = listing
                .entries
                .iter()
                .filter(|e| e.is_dir)
                .map(|e| e.key.as_str())
                .collect();
            let places: BTreeSet<&String> = places.iter().filter(|p| folders.contains(p.as_str())).collect();
            for place in in_turn(places.into_iter().collect(), from).0 {
                out.look_into(remote, root_id, drive_id, listing, place).await?;
            }
        }
        Ok(out)
    }

    /// The synced files that are in one of those folders now: that place on Drive, and where the file is
    /// here, or the topmost folder with it that went there.
    pub(crate) fn moved_into(
        &self,
        synced: &BTreeMap<String, BaselineEntry>,
        syncs: impl Fn(&str, &BaselineEntry) -> bool,
    ) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for (place, there) in &self.0 {
            let went = |k: &str| {
                let id = synced.get(k).and_then(|b| b.remote_id.as_deref());
                id.is_some_and(|id| there.ids.contains(id))
            };
            for (k, _) in synced
                .iter()
                .filter(|(k, b)| !b.is_dir && inside(k, place).is_none() && went(k) && syncs(k, b))
            {
                let folder = k.match_indices('/').map(|(i, _)| &k[..i]).find(|dir| went(dir));
                out.push((place.clone(), folder.unwrap_or(k).to_owned()));
            }
        }
        out
    }

    /// The `places` with a file here that has no record and isn't listed, but is in the folder left out.
    #[allow(clippy::too_many_arguments)] // where to look, and at what
    pub(crate) async fn with_unknown_files(
        &mut self,
        remote: &dyn Remote,
        root_id: &str,
        drive_id: Option<&str>,
        listing: &Listing,
        places: &[String],
        unknown: &[(&String, &LocalEntry)],
        from: usize,
    ) -> Result<Vec<String>> {
        let files_in = |place: &str| -> Vec<String> {
            let inside = unknown.iter().filter_map(|(k, _)| inside(k, place));
            inside.map(name_key).collect()
        };
        let places: BTreeSet<&String> = places.iter().filter(|p| !files_in(p).is_empty()).collect();
        let (now, later) = in_turn(places.into_iter().collect(), from);
        let mut out: Vec<String> = later.into_iter().cloned().collect();
        for place in now {
            let here = files_in(place);
            self.look_into(remote, root_id, drive_id, listing, place).await?;
            let there = self.0.get(place.as_str());
            if there.is_some_and(|t| {
                here.iter()
                    .any(|k| t.files.contains(k) || t.twice.iter().any(|d| k == d || inside(k, d).is_some()))
            }) {
                out.push(place.clone());
            }
        }
        Ok(out)
    }
}
