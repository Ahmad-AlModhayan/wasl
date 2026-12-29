//! Sync between any number of participants with version vectors (SRS FR-C4–C6,
//! docs/DEVICE_SYNC.md §4). Pure: no I/O. Each participant keeps an [`Index`] of its files; a scan
//! of the folder turns local edits into new versions ([`Index::apply_scan`]), and comparing with
//! another participant's index yields [`Step`]s to apply ([`plan_with`]).
//!
//! Rules, the same on every participant so they all end in one state:
//! - A version whose vector descends from ours replaces ours (edit, delete or folder change).
//! - Versions that changed independently but hold the same content merge without a conflict.
//! - Otherwise it is a conflict: a change beats a delete; between two different contents the newer
//!   modification time wins, then the higher author id, then the larger hash.
//! - **Only the participant holding the losing content resolves a conflict**: it keeps that
//!   content as a conflict copy ([`ConflictMode::KeepBoth`]) or sends it to the bin
//!   ([`ConflictMode::NewestWins`]), takes the winner and records the merged vector. A participant
//!   whose content wins changes nothing, and only gives its entry a new sequence number, so the
//!   loser reads it again. (The loser may have read past it while its own version still won. Without
//!   that, both would wait for each other for good.) The merged version reaches it later from the
//!   loser's side.
//!   (If the winning side merged too, its merged vector would dominate the loser's version on a
//!   third participant, which would then overwrite the losing content without saving it. The
//!   property tests found exactly that.)
//! - A **deletion that loses to a file** is forgotten when the file came from what it deleted: its holder
//!   takes the file as it is, without the merged vector. With that, someone who deletes the file before
//!   reading of the merge would seem not to know it, and the file came back (#126). Nothing older than
//!   the file can come back for it: the file has seen all that the deletion had. A file that hasn't is
//!   recorded with both, as above. One count of a participant is then gone from the vector, so a new version
//!   it makes goes by its sequence number and never has the same count again ([`Index::ticked`]); a
//!   deletion has just one more than what it deleted.
//! - Merging the same content keeps the later of the two authored times and its author on both
//!   sides, so equivalent copies of a version look alike to everyone who compares with them.
//! - Equal vectors with different content can still arise when resolutions race on different
//!   participants. That is repaired by a rule that looks at content only (a change beats a delete,
//!   then the larger hash wins), which every participant computes the same way; the losing
//!   content is kept like any conflict's.

use crate::names::added_name;
use crate::vv::{Causality, ShortId, VersionVector};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};

/// One version of a file or folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Version {
    pub is_dir: bool,
    pub deleted: bool,
    /// BLAKE3 of the content (hex); `None` for folders and deletions.
    pub hash: Option<String>,
    pub size: u64,
    /// The modification time the version was made with. Part of the version: it never changes
    /// while the vector stays the same, so every participant orders conflicts the same way.
    pub mtime: i64,
    pub vv: VersionVector,
    /// The participant that made this version (its last tick).
    pub author: ShortId,
}

impl Version {
    /// Same content: both gone, both folders, or files with one hash.
    pub fn same_content(&self, other: &Version) -> bool {
        match (self.deleted, other.deleted) {
            (true, true) => true,
            (false, false) => self.is_dir == other.is_dir && (self.is_dir || self.hash == other.hash),
            _ => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexEntry {
    pub version: Version,
    /// The owner's sequence number when this entry last changed (for "changes since N").
    pub seq: u64,
    /// Size and mtime of the file on this participant's disk when last seen: a touched file
    /// (same content, new mtime) updates these, never the version.
    pub local_size: u64,
    pub local_mtime: i64,
    /// The file was read or written so soon after its own time ([`RACY_MS`]) that a later save can
    /// carry the same time: the next scan reads it again (git's racy-clean rule).
    #[serde(default)]
    pub read_again: bool,
    /// A deletion a person said yes to when Wasl stopped to ask, here or on the device it came from.
    /// Any new version, a file that is back among them, starts without it.
    #[serde(default)]
    pub asked: bool,
}

/// How near a file's modification time may be to the moment it was read before that time stops
/// telling a later save apart: the coarsest file clock Wasl meets (FAT's 2 s).
pub const RACY_MS: i64 = 2_000;

/// Whether a file with this modification time, read at `now`, has to be read again: a later save
/// could carry the same time. A time far ahead is a wrong date, which no later save has.
pub fn is_racy(mtime: i64, now: i64) -> bool {
    (now - RACY_MS + 1..now + 3_600_000).contains(&mtime)
}

/// What one participant knows about a pair: every key it has, had (tombstones) or received.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Index {
    /// The participant this index's own changes are counted under. One per index, not per device: a
    /// device that starts a new index counts from 1 again, and under its old id its first versions
    /// would look older than the ones others remember. It changes when files stop being left out by
    /// a rule ([`Index::start_over`]), for the same reason.
    pub me: ShortId,
    pub seq: u64,
    pub entries: BTreeMap<String, IndexEntry>,
}

/// A file or folder as a scan found it. Files carry their BLAKE3; [`Index::needs_hash`] says which
/// ones must be hashed (new, or size/mtime changed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scanned {
    pub key: String,
    pub is_dir: bool,
    /// The size of the content.
    pub size: u64,
    /// The size the disk lists for it. Nearly always the same, but Android may go on listing a file it
    /// has just written as empty (#214).
    pub listed: u64,
    pub mtime: i64,
    pub hash: Option<String>,
}

/// What a scan changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanChanges {
    pub changed: Vec<String>,
    /// A file that disappeared and one that appeared with the same content: (from, to).
    pub moves: Vec<(String, String)>,
    /// The ones of `changed` that were files before. What they are now, the index says.
    pub were_files: HashSet<String>,
}

impl Index {
    pub fn new(me: ShortId) -> Self {
        Index {
            me,
            ..Self::default()
        }
    }

    /// An empty index whose first change gets the number after `seq`.
    pub fn starting_after(me: ShortId, seq: u64) -> Self {
        Index { seq, ..Self::new(me) }
    }

    pub fn get(&self, key: &str) -> Option<&Version> {
        self.entries.get(key).map(|e| &e.version)
    }

    /// Whether a scanned file must be hashed: unknown, gone before, or size or mtime differ. Also
    /// one whose version has another size than the file: it was recorded wrongly
    /// ([`Index::apply_scan`] makes it again).
    pub fn needs_hash(&self, key: &str, size: u64, mtime: i64) -> bool {
        match self.entries.get(key) {
            Some(e) if !e.version.deleted && !e.version.is_dir => {
                e.read_again || e.local_size != size || e.local_mtime != mtime || e.version.size != size
            }
            _ => true,
        }
    }

    /// The version at `key`, when the file is as it was last recorded and the disk only lists another size
    /// for it than its content has. Whoever can tell that the version is right needn't hash it again
    /// ([`Index::needs_hash`]).
    pub fn listed_otherwise(&self, key: &str, listed: u64, mtime: i64) -> Option<&Version> {
        let e = self.entries.get(key)?;
        let file = !e.version.deleted && !e.version.is_dir && !e.read_again;
        (file && (e.local_size, e.local_mtime) == (listed, mtime) && e.version.size != listed)
            .then_some(&e.version)
    }

    /// The vector of a new version made here of a file or folder that is there, from one with `base`.
    pub fn ticked(&self, base: &VersionVector) -> VersionVector {
        base.counted(self.me, self.seq + 1)
    }

    fn put(&mut self, key: &str, version: Version) {
        self.seq += 1;
        let (local_size, local_mtime) = (version.size, version.mtime);
        self.entries.insert(
            key.to_string(),
            IndexEntry {
                version,
                seq: self.seq,
                local_size,
                local_mtime,
                read_again: false,
                asked: false,
            },
        );
    }

    /// Records a version received from another participant (or resolved with it).
    pub fn record(&mut self, key: &str, version: Version) {
        self.put(key, version);
    }

    /// Keeps the entry at `key` as it is without reporting it to anyone (sequence 0): a rule leaves
    /// it out now. Once the rule goes, [`Index::count_on`] or [`Index::start_over`] ends that.
    /// Returns whether that changed anything.
    pub fn set_aside(&mut self, key: &str) -> bool {
        self.entries
            .get_mut(key)
            .is_some_and(|e| std::mem::replace(&mut e.seq, 0) != 0)
    }

    /// Goes on with the entry at `key`: no rule leaves it out any more, and what is here still has
    /// the content the entry names. It gets one more version of this participant, reported to all.
    ///
    /// That version replaces only the ones this participant saw before the rule, so a later deletion
    /// here is one for them too. It isn't older than what others made meanwhile, so a deletion there
    /// doesn't reach what the rule kept here.
    pub fn count_on(&mut self, key: &str) {
        let (me, seq) = (self.me, self.seq + 1);
        if let Some(e) = self.entries.get_mut(key) {
            e.version.vv = e.version.vv.counted(me, seq);
            e.version.author = me;
            e.seq = seq;
            self.seq = seq;
        }
    }

    /// Drops the entries of `keys`, which no rule leaves out any more and which aren't here as the
    /// entries name them, and counts this participant's changes under the new id `me` from here on.
    /// What is there now gets a first version at the next [`Index::apply_scan`], and what isn't comes
    /// from whoever has it.
    ///
    /// The old history can't go on: nobody was told what happened here under the rule, and a version
    /// that continued it would replace the others' text without a conflict. The same goes for the
    /// old id: its count on a dropped entry would start at 1 again, and look like a change others
    /// already have.
    pub fn start_over(&mut self, keys: &[String], me: ShortId) {
        for k in keys {
            self.entries.remove(k);
        }
        self.me = me;
    }

    /// Whether the entry at `key` was [set aside](Index::set_aside).
    pub fn is_aside(&self, key: &str) -> bool {
        self.entries.get(key).is_some_and(|e| e.seq == 0)
    }

    /// Entries changed after `seq` (what a peer asks for).
    pub fn changes_since(&self, seq: u64) -> Vec<(String, Version)> {
        let mut out: Vec<(u64, String, Version)> = self
            .entries
            .iter()
            .filter(|(_, e)| e.seq > seq)
            .map(|(k, e)| (e.seq, k.clone(), e.version.clone()))
            .collect();
        out.sort_by_key(|(s, _, _)| *s);
        out.into_iter().map(|(_, k, v)| (k, v)).collect()
    }

    /// What [`Index::apply_scan`] would record as deleted for `scan`: the files, and the folders. A
    /// file that only has another name now is not among them: the scan has its content under a name
    /// that is new or had another content.
    pub fn gone(&self, scan: &[Scanned]) -> (Vec<String>, Vec<String>) {
        let seen: HashSet<&str> = scan.iter().map(|s| s.key.as_str()).collect();
        let mut appeared: HashMap<&str, usize> = HashMap::new();
        for s in scan.iter().filter(|s| !s.is_dir) {
            let Some(h) = s.hash.as_deref() else { continue };
            let same = self
                .get(&s.key)
                .is_some_and(|v| !v.deleted && !v.is_dir && v.hash.as_deref() == Some(h) && v.size == s.size);
            if !same {
                *appeared.entry(h).or_default() += 1;
            }
        }
        let (mut files, mut folders) = (Vec::new(), Vec::new());
        // In the order of `apply_scan`, so both pair the same names.
        for (k, e) in self.entries.iter().rev() {
            if e.version.deleted || seen.contains(k.as_str()) {
                continue;
            }
            if e.version.is_dir {
                folders.push(k.clone());
                continue;
            }
            match e.version.hash.as_deref().and_then(|h| appeared.get_mut(h)) {
                Some(n) if *n > 0 => *n -= 1,
                _ => files.push(k.clone()),
            }
        }
        (files, folders)
    }

    /// Marks the deletions of `keys` as ones a person agreed to.
    pub fn mark_asked<'a>(&mut self, keys: impl IntoIterator<Item = &'a String>) {
        for k in keys {
            if let Some(e) = self.entries.get_mut(k).filter(|e| e.version.deleted) {
                e.asked = true;
            }
        }
    }

    /// Turns the folder as scanned into versions: a new or changed item gets a version ticked by
    /// this participant, an item no longer there becomes a tombstone. A file whose content is
    /// unchanged (same hash, only the mtime moved) is updated without a new version. `now` (ms)
    /// stamps tombstones: a deletion's time is when it was seen, not the file's last mtime, so a
    /// long-untouched file deleted today keeps its tombstone for the full retention.
    pub fn apply_scan(&mut self, scan: &[Scanned], now: i64) -> ScanChanges {
        let me = self.me;
        let mut changes = ScanChanges::default();
        let mut seen: HashMap<&str, ()> = HashMap::with_capacity(scan.len());
        let mut appeared: Vec<(String, String)> = Vec::new(); // (key, hash) of new files
        for s in scan {
            seen.insert(&s.key, ());
            let old = self.entries.get(&s.key).cloned();
            // `now` is when the scan began, so before the file was read.
            let read_again = s.hash.is_some() && is_racy(s.mtime, now);
            let content_same = match &old {
                Some(e) if !e.version.deleted && e.version.is_dir == s.is_dir => {
                    s.is_dir
                        || (s.hash.is_none() && e.local_size == s.listed && e.local_mtime == s.mtime)
                        // A version with its content's hash and another size was recorded wrongly
                        // by an earlier release, and the others refused it: it is made again.
                        || (e.version.hash == s.hash && e.version.size == s.size)
                }
                _ => false,
            };
            if content_same {
                if !s.is_dir
                    && let Some(e) = self.entries.get_mut(&s.key)
                {
                    // Touched, not changed: the version stays as it was; only what this disk shows moves.
                    e.local_size = s.listed;
                    e.local_mtime = s.mtime;
                    if s.hash.is_some() {
                        e.read_again = read_again;
                    }
                }
                continue;
            }
            if old
                .as_ref()
                .is_some_and(|e| !e.version.deleted && !e.version.is_dir)
            {
                changes.were_files.insert(s.key.clone());
            }
            let base = old.map(|e| e.version.vv).unwrap_or_default();
            let version = Version {
                is_dir: s.is_dir,
                deleted: false,
                hash: if s.is_dir { None } else { s.hash.clone() },
                size: if s.is_dir { 0 } else { s.size },
                mtime: s.mtime,
                vv: self.ticked(&base),
                author: me,
            };
            if !s.is_dir
                && let Some(h) = &s.hash
            {
                appeared.push((s.key.clone(), h.clone()));
            }
            self.put(&s.key, version);
            if let Some(e) = self.entries.get_mut(&s.key) {
                e.local_size = if s.is_dir { 0 } else { s.listed };
                e.read_again = read_again;
            }
            changes.changed.push(s.key.clone());
        }
        // What was in a folder before the folder itself: whoever reads only the first part of these
        // changes must not find a folder gone and its files still there.
        let gone: Vec<(String, Version)> = self
            .entries
            .iter()
            .rev()
            .filter(|(k, e)| !e.version.deleted && !seen.contains_key(k.as_str()))
            .map(|(k, e)| (k.clone(), e.version.clone()))
            .collect();
        for (key, v) in gone {
            if !v.is_dir
                && let Some(h) = &v.hash
                && let Some(i) = appeared.iter().position(|(_, ah)| ah == h)
            {
                let (to, _) = appeared.remove(i);
                changes.moves.push((key.clone(), to));
            }
            self.put(
                &key,
                Version {
                    is_dir: v.is_dir,
                    deleted: true,
                    hash: None,
                    size: 0,
                    mtime: now.max(v.mtime),
                    vv: v.vv.ticked(me),
                    author: me,
                },
            );
            if !v.is_dir {
                changes.were_files.insert(key.clone());
            }
            changes.changed.push(key);
        }
        changes
    }

    /// Drops tombstones whose deletion was seen before `before` (ms, the unit of every mtime here). A peer that was away longer than that may bring
    /// a deleted file back; the default keeps them 90 days (docs/DEVICE_SYNC.md §4).
    pub fn prune_tombstones(&mut self, before: i64) -> usize {
        let old: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, e)| e.version.deleted && e.version.mtime < before)
            .map(|(k, _)| k.clone())
            .collect();
        for k in &old {
            self.entries.remove(k);
        }
        old.len()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ConflictMode {
    /// The losing content stays next to the file as a conflict copy.
    #[default]
    KeepBoth,
    /// The losing content goes to the bin.
    NewestWins,
}

/// What to do for one key after comparing with another participant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Step {
    /// Make the local copy match `version` (download its content, create the folder, or delete
    /// the local item to the bin), then record it.
    Take { key: String, version: Version },
    /// The content already matches: only record the merged vector, and the canonical authored
    /// time and author (the later of the two versions'). Also our own version unchanged, when it
    /// wins: recording it makes the other side read it again.
    Adopt {
        key: String,
        vv: VersionVector,
        mtime: i64,
        author: ShortId,
    },
    /// Changed on both sides and the local content lost: move the local content aside (to
    /// `copy_key`, or to the bin when `copy_key` is `None`), then take `winner`, whose vector is
    /// the merged one, and record it.
    Conflict {
        key: String,
        winner: Version,
        copy_key: Option<String>,
    },
}

/// Which of two different contents wins, the same answer on every participant.
fn wins(a: &Version, b: &Version) -> bool {
    match (a.deleted, b.deleted) {
        (false, true) => return true,
        (true, false) => return false,
        _ => {}
    }
    (a.mtime, a.author, a.hash.as_deref().unwrap_or(""), !a.is_dir)
        > (b.mtime, b.author, b.hash.as_deref().unwrap_or(""), !b.is_dir)
}

/// Whether `gone`, a deletion that loses to `file`, says nothing the file doesn't know: the file has seen
/// everything it deleted. One that was joined with another deletion isn't taken apart.
fn forgettable(gone: &Version, file: &Version) -> bool {
    gone.deleted && !gone.is_dir && !file.is_dir && file.vv.descends_from(&gone.vv.before_last(gone.author))
}

/// The equal-vector repair: content only, identical on every participant.
fn wins_by_content(a: &Version, b: &Version) -> bool {
    match (a.deleted, b.deleted) {
        (false, true) => return true,
        (true, false) => return false,
        _ => {}
    }
    (!a.is_dir, a.hash.as_deref().unwrap_or("")) > (!b.is_dir, b.hash.as_deref().unwrap_or(""))
}

/// The name a losing version keeps: `report (conflict 1a2b 9f3c07d2).txt`, after its author and its
/// content, so two conflicts the same device lost on one file get two names (#141) and every
/// participant names the same losing version the same way. Eight hex digits of the hash make two
/// different losing contents share a name about once in four billion; a name already taken here
/// gets a number on the device that makes the copy.
pub fn conflict_key(key: &str, loser: &Version) -> String {
    let (dir, name) = match key.rsplit_once('/') {
        Some((d, n)) => (Some(d), n),
        None => (None, key),
    };
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() && !loser.is_dir => (s, Some(e)),
        _ => (name, None),
    };
    let content = loser.hash.as_deref().map_or("0", |h| h.get(..8).unwrap_or(h));
    let tag = format!("{:04x} {content}", loser.author & 0xffff);
    let ext = ext.map_or_else(String::new, |e| format!(".{e}"));
    let file = added_name(stem, &format!(" (conflict {tag})"), &ext);
    match dir {
        Some(d) => format!("{d}/{file}"),
        None => file,
    }
}

/// `copy`, a [`conflict_key`], with the number `n` after its tag, for a device where something else
/// holds that name. Still a name a disk takes.
pub fn numbered_conflict_key(copy: &str, n: u32) -> String {
    let (dir, name) = match copy.rsplit_once('/') {
        Some((d, name)) => (Some(d), name),
        None => (None, copy),
    };
    let parts = name.rfind(" (conflict ").and_then(|at| {
        let end = at + name[at..].find(')')?;
        Some((&name[..at], &name[at..end], &name[end + 1..]))
    });
    // Every conflict key has its tag.
    let (stem, tag, ext) = parts.unwrap_or((name, " (conflict", ""));
    let file = added_name(stem, &format!("{tag} {n})"), ext);
    match dir {
        Some(d) => format!("{d}/{file}"),
        None => file,
    }
}

/// Records `ours` as it is, so its sequence number is new and the others read it again.
fn say_again(key: &str, ours: &Version) -> Step {
    Step::Adopt {
        key: key.to_owned(),
        vv: ours.vv.clone(),
        mtime: ours.mtime,
        author: ours.author,
    }
}

/// Steps that bring `local` up to date with what `remote` reported, in key order.
pub fn plan_with(local: &Index, remote: &[(String, Version)], mode: ConflictMode) -> Vec<Step> {
    let mut steps = Vec::new();
    for (key, r) in remote {
        let Some(l) = local.get(key) else {
            steps.push(Step::Take {
                key: key.clone(),
                version: r.clone(),
            });
            continue;
        };
        match l.vv.compare(&r.vv) {
            Causality::Equal if !l.same_content(r) && !wins_by_content(l, r) => {
                let copy_key =
                    (!l.deleted && !l.is_dir && mode == ConflictMode::KeepBoth).then(|| conflict_key(key, l));
                steps.push(Step::Conflict {
                    key: key.clone(),
                    winner: r.clone(),
                    copy_key,
                });
            }
            Causality::Equal if !l.same_content(r) => steps.push(say_again(key, l)),
            Causality::Equal | Causality::Dominates => {}
            Causality::DominatedBy => steps.push(Step::Take {
                key: key.clone(),
                version: r.clone(),
            }),
            Causality::Concurrent => {
                let merged = l.vv.merged(&r.vv);
                if l.same_content(r) {
                    let (mtime, author) = (l.mtime, l.author).max((r.mtime, r.author));
                    steps.push(Step::Adopt {
                        key: key.clone(),
                        vv: merged,
                        mtime,
                        author,
                    });
                    continue;
                }
                if wins(l, r) {
                    // Ours wins: the side holding the other content resolves (see the module docs).
                    steps.push(say_again(key, l));
                    continue;
                }
                let vv = match forgettable(l, r) {
                    true => r.vv.clone(),
                    false => merged,
                };
                // Content worth keeping is a file that loses; a lost delete or folder needs no copy.
                let copy_key =
                    (!l.deleted && !l.is_dir && mode == ConflictMode::KeepBoth).then(|| conflict_key(key, l));
                steps.push(Step::Conflict {
                    key: key.clone(),
                    winner: Version { vv, ..r.clone() },
                    copy_key,
                });
            }
        }
    }
    steps
}
