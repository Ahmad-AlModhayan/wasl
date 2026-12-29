//! The N-way model on simulated devices (docs/DEVICE_SYNC.md §4): folders as maps, a scan that
//! turns them into versions, and a small executor applying [`Step`]s. Property: any edits on 3
//! devices, synced in any order, end in one state on all of them.

use proptest::prelude::*;
use std::collections::{BTreeMap, HashSet};
use wasl_core::nway::{ConflictMode, Index, Scanned, Step, Version, plan_with};
use wasl_core::vv::Causality;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Node {
    Dir,
    /// Content (stands in for bytes; its "hash" is the content itself) and mtime.
    File(String, i64),
}

#[derive(Debug, Clone)]
struct Device {
    idx: Index,
    fs: BTreeMap<String, Node>,
    clock: i64,
    /// Versions the person here replaced on purpose (edited or deleted the file while the index
    /// held that version): (key, vector they built on).
    replaced: Vec<(String, wasl_core::vv::VersionVector)>,
    /// What the person here deleted: (key, content).
    deleted: Vec<(String, String)>,
    /// The keys where a text lost to one that didn't come from it, or a deletion to one that hadn't seen
    /// what was deleted, or where two deletions were joined: that one isn't taken apart again.
    apart: Vec<String>,
    /// Where the text of each file comes from: who made it, and their count then. A version that was joined
    /// with another can have a higher count of its author than that.
    made: BTreeMap<String, (u64, u64)>,
    /// On a release from before a deletion that loses was forgotten: it joins the two histories.
    old: bool,
}

impl Device {
    fn new(id: u64) -> Self {
        Device {
            idx: Index::new(id),
            fs: BTreeMap::new(),
            clock: 1_000 * id as i64,
            replaced: Vec::new(),
            deleted: Vec::new(),
            apart: Vec::new(),
            made: BTreeMap::new(),
            old: false,
        }
    }

    fn tick(&mut self) -> i64 {
        self.clock += 7;
        self.clock
    }

    fn ensure_parents(&mut self, key: &str) {
        let mut acc = String::new();
        let parts: Vec<&str> = key.split('/').collect();
        for p in &parts[..parts.len() - 1] {
            if !acc.is_empty() {
                acc.push('/');
            }
            acc.push_str(p);
            self.fs.insert(acc.clone(), Node::Dir);
        }
    }

    fn write(&mut self, key: &str, content: &str) {
        // A folder cannot be overwritten by a file in place; editing a folder's key is skipped.
        if matches!(self.fs.get(key), Some(Node::Dir)) {
            return;
        }
        if self.fs.keys().any(|k| k.starts_with(&format!("{key}/"))) {
            return;
        }
        self.ensure_parents(key);
        let t = self.tick();
        self.fs.insert(key.into(), Node::File(content.into(), t));
    }

    fn delete(&mut self, key: &str) {
        if matches!(self.fs.get(key), Some(Node::File(..))) {
            self.fs.remove(key);
        }
    }

    fn scan(&mut self) {
        for (k, e) in &self.idx.entries {
            if e.version.deleted || e.version.is_dir {
                continue;
            }
            let same =
                matches!(self.fs.get(k), Some(Node::File(c, _)) if e.version.hash.as_deref() == Some(c));
            if !same {
                self.replaced.push((k.clone(), e.version.vv.clone()));
            }
            if !self.fs.contains_key(k) {
                self.deleted.push((k.clone(), e.version.hash.clone().unwrap()));
            }
        }
        let scan: Vec<Scanned> = self
            .fs
            .iter()
            .map(|(k, n)| match n {
                Node::Dir => Scanned {
                    key: k.clone(),
                    is_dir: true,
                    size: 0,
                    listed: 0,
                    mtime: 0,
                    hash: None,
                },
                Node::File(c, t) => Scanned {
                    key: k.clone(),
                    is_dir: false,
                    size: c.len() as u64,
                    listed: c.len() as u64,
                    mtime: *t,
                    hash: Some(c.clone()),
                },
            })
            .collect();
        for k in self.idx.apply_scan(&scan, self.clock).changed {
            let n = self.idx.get(&k).unwrap().vv.get(self.idx.me);
            self.made.insert(k, (self.idx.me, n));
        }
    }

    fn materialise(&mut self, key: &str, v: &Version) {
        if v.deleted {
            match self.fs.get(key) {
                Some(Node::File(..)) => {
                    self.fs.remove(key);
                }
                Some(Node::Dir) if !self.fs.keys().any(|k| k.starts_with(&format!("{key}/"))) => {
                    self.fs.remove(key);
                }
                _ => {}
            }
        } else if v.is_dir {
            if !matches!(self.fs.get(key), Some(Node::File(..))) {
                self.ensure_parents(key);
                self.fs.insert(key.into(), Node::Dir);
            }
        } else if !matches!(self.fs.get(key), Some(Node::Dir)) {
            self.ensure_parents(key);
            self.fs
                .insert(key.into(), Node::File(v.hash.clone().unwrap(), v.mtime));
        }
    }

    /// A local file the index does not know as it is (written since the last scan). Like the real
    /// executor, the simulator never overwrites one: the step waits for the next scan and sync.
    fn dirty(&self, key: &str) -> bool {
        match self.fs.get(key) {
            Some(Node::File(c, _)) => self
                .idx
                .get(key)
                .is_none_or(|v| v.deleted || v.hash.as_deref() != Some(c)),
            _ => false,
        }
    }

    fn unique(&self, key: &str) -> String {
        let mut k = key.to_string();
        let mut n = 2;
        while self.fs.contains_key(&k) {
            k = format!("{key} {n}");
            n += 1;
        }
        k
    }

    /// Pulls everything `other` knows and applies it; returns how many steps there were.
    fn pull(&mut self, other: &Device, mode: ConflictMode) -> usize {
        let remote = other.idx.changes_since(0);
        let steps = plan_with(&self.idx, &remote, mode);
        let n = steps.len();
        for s in steps {
            match s {
                Step::Take { key, version } => {
                    if self.dirty(&key) {
                        continue;
                    }
                    self.materialise(&key, &version);
                    self.idx.record(&key, version);
                    self.made.insert(key.clone(), other.made[&key]);
                }
                Step::Adopt {
                    key,
                    vv,
                    mtime,
                    author,
                } => {
                    let mut v = self.idx.get(&key).unwrap().clone();
                    if (mtime, author) != (v.mtime, v.author) {
                        self.made.insert(key.clone(), other.made[&key]);
                    }
                    if v.deleted && v.vv != vv {
                        self.apart.push(key.clone());
                    }
                    v.vv = vv;
                    v.mtime = mtime;
                    v.author = author;
                    self.idx.record(&key, v);
                }
                Step::Conflict {
                    key,
                    mut winner,
                    copy_key,
                } => {
                    if self.old {
                        winner.vv.merge(&self.idx.get(&key).unwrap().vv);
                    }
                    if self.dirty(&key) {
                        continue;
                    }
                    let theirs = &other.idx.get(&key).unwrap().vv;
                    let had = self.replaced.iter().rev().find(|(k, _)| *k == key);
                    let knew = had.is_some_and(|(_, had)| theirs.descends_from(had));
                    if !(knew && self.idx.get(&key).unwrap().deleted) {
                        self.apart.push(key.clone());
                    }
                    if let (Some(copy), Some(Node::File(c, t))) = (copy_key, self.fs.get(&key).cloned()) {
                        let copy = self.unique(&copy);
                        self.fs.insert(copy, Node::File(c, t));
                    }
                    if matches!(self.fs.get(&key), Some(Node::File(..))) {
                        self.fs.remove(&key);
                    }
                    self.materialise(&key, &winner);
                    self.idx.record(&key, winner);
                    self.made.insert(key.clone(), other.made[&key]);
                }
            }
        }
        self.scan();
        n
    }
}

/// Syncs every device with every other until nothing changes (at most 12 rounds).
fn settle(devs: &mut [Device], mode: ConflictMode) {
    for _ in 0..12 {
        let mut moved = 0;
        for i in 0..devs.len() {
            for j in 0..devs.len() {
                if i != j {
                    let other = devs[j].clone();
                    moved += devs[i].pull(&other, mode);
                }
            }
        }
        if moved == 0 {
            return;
        }
    }
    panic!("did not settle in 12 rounds");
}

fn live(d: &Device) -> BTreeMap<String, (bool, Option<String>)> {
    d.idx
        .entries
        .iter()
        .filter(|(_, e)| !e.version.deleted)
        .map(|(k, e)| (k.clone(), (e.version.is_dir, e.version.hash.clone())))
        .collect()
}

fn contents(d: &Device) -> Vec<String> {
    d.fs.values()
        .filter_map(|n| match n {
            Node::File(c, _) => Some(c.clone()),
            Node::Dir => None,
        })
        .collect()
}

fn assert_converged(devs: &[Device]) {
    for d in &devs[1..] {
        assert_eq!(
            devs[0].fs.keys().collect::<Vec<_>>(),
            d.fs.keys().collect::<Vec<_>>(),
            "same names"
        );
        assert_eq!(contents(&devs[0]), contents(d), "same contents");
        assert_eq!(live(&devs[0]), live(d), "same index");
    }
}

#[test]
fn an_edit_travels_and_a_stale_device_never_undoes_a_delete() {
    let mut d = vec![Device::new(1), Device::new(2), Device::new(3)];
    d[0].write("a.txt", "v1");
    d[0].scan();
    settle(&mut d, ConflictMode::KeepBoth);
    assert!(d.iter().all(|x| x.fs.get("a.txt") == d[0].fs.get("a.txt")));

    // Device 1 deletes; device 3 is offline. When 3 comes back it must not bring a.txt back.
    d[0].delete("a.txt");
    d[0].scan();
    let one = d[0].clone();
    d[1].pull(&one, ConflictMode::KeepBoth);
    let two = d[1].clone();
    let stale = d[2].clone();
    d[0].pull(&stale, ConflictMode::KeepBoth); // stale peer first
    d[2].pull(&two, ConflictMode::KeepBoth);
    settle(&mut d, ConflictMode::KeepBoth);
    assert!(d.iter().all(|x| !x.fs.contains_key("a.txt")), "{:?}", d[2].fs);
}

#[test]
fn concurrent_different_edits_keep_both_contents() {
    let mut d = vec![Device::new(1), Device::new(2)];
    d[0].write("r.txt", "base");
    d[0].scan();
    settle(&mut d, ConflictMode::KeepBoth);
    d[0].write("r.txt", "from one");
    d[0].scan();
    d[1].write("r.txt", "from two");
    d[1].scan();
    settle(&mut d, ConflictMode::KeepBoth);
    assert_converged(&d);
    let all = contents(&d[0]);
    assert!(
        all.contains(&"from one".into()) && all.contains(&"from two".into()),
        "{all:?}"
    );
    assert_eq!(2, d[0].fs.len(), "one file and one conflict copy: {:?}", d[0].fs);
}

#[test]
fn the_same_edit_on_two_devices_is_not_a_conflict() {
    let mut d = vec![Device::new(1), Device::new(2)];
    d[0].write("s.txt", "same");
    d[0].scan();
    d[1].write("s.txt", "same");
    d[1].scan();
    settle(&mut d, ConflictMode::KeepBoth);
    assert_converged(&d);
    assert_eq!(1, d[0].fs.len(), "no conflict copy: {:?}", d[0].fs);
}

#[test]
fn a_change_beats_a_concurrent_delete() {
    let mut d = vec![Device::new(1), Device::new(2)];
    d[0].write("k.txt", "base");
    d[0].scan();
    settle(&mut d, ConflictMode::KeepBoth);
    d[0].delete("k.txt");
    d[0].scan();
    d[1].write("k.txt", "edited");
    d[1].scan();
    settle(&mut d, ConflictMode::KeepBoth);
    assert_converged(&d);
    assert_eq!(
        Some(&Node::File(
            "edited".into(),
            d[1].fs
                .get("k.txt")
                .map(|n| match n {
                    Node::File(_, t) => *t,
                    _ => 0,
                })
                .unwrap()
        )),
        d[0].fs.get("k.txt")
    );
}

#[test]
fn newest_wins_mode_resolves_without_a_copy() {
    let mut d = vec![Device::new(1), Device::new(2)];
    d[0].write("n.txt", "base");
    d[0].scan();
    settle(&mut d, ConflictMode::NewestWins);
    d[0].write("n.txt", "older");
    d[0].scan();
    d[1].clock += 1_000_000;
    d[1].write("n.txt", "newer");
    d[1].scan();
    settle(&mut d, ConflictMode::NewestWins);
    assert_converged(&d);
    assert_eq!(vec!["newer".to_string()], contents(&d[0]));
}

#[test]
fn a_move_is_detected_by_content() {
    let mut idx = Index::new(1);
    let f = |k: &str| Scanned {
        key: k.into(),
        is_dir: false,
        size: 3,
        listed: 3,
        mtime: 5,
        hash: Some("h1".into()),
    };
    idx.apply_scan(&[f("old/name.txt")], 0);
    let ch = idx.apply_scan(&[f("new/name.txt")], 0);
    assert_eq!(
        vec![("old/name.txt".to_string(), "new/name.txt".to_string())],
        ch.moves
    );
}

#[test]
fn a_touch_without_a_content_change_is_not_a_new_version() {
    let mut idx = Index::new(1);
    let s = |t| Scanned {
        key: "t.txt".into(),
        is_dir: false,
        size: 3,
        listed: 3,
        mtime: t,
        hash: Some("h".into()),
    };
    idx.apply_scan(&[s(5)], 0);
    let vv = idx.get("t.txt").unwrap().vv.clone();
    let ch = idx.apply_scan(&[s(9)], 60_000);
    assert!(ch.changed.is_empty());
    assert_eq!(vv, idx.get("t.txt").unwrap().vv);
    assert_eq!(
        5,
        idx.get("t.txt").unwrap().mtime,
        "the version keeps its own mtime"
    );
    assert_eq!(
        9, idx.entries["t.txt"].local_mtime,
        "what the disk shows is noted apart"
    );
    assert!(!idx.needs_hash("t.txt", 3, 9));
}

#[derive(Debug, Clone)]
enum Op {
    Write(usize, usize, usize),
    Delete(usize, usize),
    Scan(usize),
    Pull(usize, usize),
}

const KEYS: [&str; 5] = ["a.txt", "b.txt", "d/c.txt", "d/e/f.txt", "g"];
const CONTENTS: [&str; 4] = ["one", "two", "three", "four"];

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => (0..3usize, 0..KEYS.len(), 0..CONTENTS.len()).prop_map(|(d, k, c)| Op::Write(d, k, c)),
        1 => (0..3usize, 0..KEYS.len()).prop_map(|(d, k)| Op::Delete(d, k)),
        2 => (0..3usize).prop_map(Op::Scan),
        3 => (0..3usize, 0..3usize).prop_map(|(a, b)| Op::Pull(a, b)),
    ]
}

/// `WASL_NWAY_CASES` runs more of them, after a change to the rules.
fn cases() -> u32 {
    let more = std::env::var("WASL_NWAY_CASES").ok();
    more.and_then(|n| n.parse().ok()).unwrap_or(400)
}

/// #126: B's deletion loses to A's edit, and A deletes the file before it has read of that.
#[test]
fn a_file_that_won_against_a_deletion_can_be_deleted_at_once() {
    let mode = ConflictMode::KeepBoth;
    let mut d = vec![Device::new(1), Device::new(2), Device::new(3)];
    d[0].write("x.txt", "text");
    d[0].scan();
    settle(&mut d, mode);
    d[0].write("x.txt", "edited");
    d[0].scan();
    d[1].delete("x.txt");
    d[1].scan();
    // The third one only ever heard of the deletion.
    let two = d[1].clone();
    d[2].pull(&two, mode);
    let one = d[0].clone();
    d[1].pull(&one, mode);
    assert!(d[1].fs.contains_key("x.txt"), "the edit wins");
    d[0].delete("x.txt");
    d[0].scan();
    settle(&mut d, mode);
    assert_converged(&d);
    assert!(d[0].fs.is_empty(), "it came back: {:?}", d[0].fs);
}

/// What B writes after its deletion lost is newer than that deletion, for one that only knows this, and
/// never looks like it: a count used twice would give two versions one vector.
#[test]
fn what_follows_a_forgotten_deletion_is_a_version_of_its_own() {
    let mode = ConflictMode::KeepBoth;
    let mut d = vec![Device::new(1), Device::new(2), Device::new(3)];
    d[0].write("x.txt", "text");
    d[0].scan();
    settle(&mut d, mode);
    d[0].write("x.txt", "edited");
    d[0].scan();
    d[1].delete("x.txt");
    d[1].scan();
    let lost = d[1].idx.get("x.txt").unwrap().clone();
    let one = d[0].clone();
    d[1].pull(&one, mode);
    d[1].write("x.txt", "more");
    d[1].scan();
    let made = d[1].idx.get("x.txt").unwrap().clone();
    assert!(made.vv.get(2) > lost.vv.get(2), "{made:?} after {lost:?}");
    // A release from before this joined the two instead. Its version is older than what came after.
    let joined = lost.vv.merged(&one.idx.get("x.txt").unwrap().vv);
    assert_eq!(Causality::Dominates, made.vv.compare(&joined));
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(cases()))]

    /// What one of two devices deleted while it had it is gone for good, whatever the other did meanwhile
    /// (#126). Left out: a file both wrote, or both deleted, apart: there the two histories are joined.
    #[test]
    fn a_version_that_was_deleted_stays_deleted(ops in proptest::collection::vec(op(), 1..60)) {
        let mode = ConflictMode::KeepBoth;
        let mut d = vec![Device::new(0x11), Device::new(0x22)];
        for (n, o) in ops.into_iter().enumerate() {
            match o {
                // No two alike, so a text says which version it is.
                Op::Write(i, k, _) => d[i % 2].write(KEYS[k], &format!("text {n}")),
                Op::Delete(i, k) => d[i % 2].delete(KEYS[k]),
                Op::Scan(i) => d[i % 2].scan(),
                Op::Pull(a, b) if a % 2 != b % 2 => {
                    let (a, b) = (a % 2, b % 2);
                    d[a].scan();
                    let other = d[b].clone();
                    d[a].pull(&other, mode);
                }
                Op::Pull(..) => {}
            }
        }
        for x in d.iter_mut() {
            x.scan();
        }
        settle(&mut d, mode);
        assert_converged(&d);
        let apart: HashSet<&String> = d.iter().flat_map(|x| x.apart.iter()).collect();
        for (key, node) in d[0].fs.iter().filter(|(k, _)| !apart.contains(k)) {
            let Node::File(text, _) = node else { continue };
            let gone = d.iter().any(|x| x.deleted.contains(&(key.clone(), text.clone())));
            prop_assert!(!gone, "{text:?} at {key} came back");
        }
    }

    /// Any history on 3 devices, synced in any order, converges once everyone has met everyone, whichever
    /// of them are on an earlier release.
    #[test]
    fn three_devices_converge(ops in proptest::collection::vec(op(), 1..60), newest in any::<bool>(), old in any::<[bool; 3]>()) {
        let mode = if newest { ConflictMode::NewestWins } else { ConflictMode::KeepBoth };
        let mut d = vec![Device::new(0x11), Device::new(0x22), Device::new(0x33)];
        for (x, old) in d.iter_mut().zip(old) {
            x.old = old;
        }
        for o in ops {
            match o {
                Op::Write(i, k, c) => d[i].write(KEYS[k], CONTENTS[c]),
                Op::Delete(i, k) => d[i].delete(KEYS[k]),
                Op::Scan(i) => d[i].scan(),
                Op::Pull(a, b) if a != b => {
                    d[a].scan();
                    let other = d[b].clone();
                    d[a].pull(&other, mode);
                }
                Op::Pull(..) => {}
            }
        }
        for x in d.iter_mut() {
            x.scan();
        }
        settle(&mut d, mode);
        assert_converged(&d);
    }

    /// Content written last on some device before everyone met survives somewhere (KeepBoth).
    #[test]
    fn keep_both_loses_no_final_content(ops in proptest::collection::vec(op(), 1..40), old in any::<[bool; 3]>()) {
        let mut d = vec![Device::new(0x11), Device::new(0x22), Device::new(0x33)];
        for (x, old) in d.iter_mut().zip(old) {
            x.old = old;
        }
        for o in ops {
            match o {
                Op::Write(i, k, c) => d[i].write(KEYS[k], CONTENTS[c]),
                Op::Delete(i, k) => d[i].delete(KEYS[k]),
                Op::Scan(i) => d[i].scan(),
                Op::Pull(a, b) if a != b => {
                    d[a].scan();
                    let other = d[b].clone();
                    d[a].pull(&other, ConflictMode::KeepBoth);
                }
                Op::Pull(..) => {}
            }
        }
        for x in d.iter_mut() {
            x.scan();
        }
        // Every file content a device holds now must exist after settling, unless someone
        // deliberately edited or deleted that key after having seen the content.
        // A content's origin is its author's tick ("dot"): (author, counter).
        let before: Vec<(String, String, (u64, u64))> = d
            .iter()
            .flat_map(|x| {
                x.fs.iter()
                    .filter_map(|(k, n)| match n {
                        Node::File(c, _) => {
                            Some((k.clone(), c.clone(), x.made[k]))
                        }
                        Node::Dir => None,
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
        settle(&mut d, ConflictMode::KeepBoth);
        let after = contents(&d[0]);
        for (k, c, (author, n)) in before {
            // Replaced on purpose by someone who had already seen this content's origin.
            let replaced = d
                .iter()
                .flat_map(|x| x.replaced.iter())
                .any(|(rk, base)| *rk == k && base.get(author) >= n);
            prop_assert!(replaced || after.contains(&c), "lost {c:?} at {k}");
        }
    }
}

#[test]
fn a_tombstone_ages_from_when_the_delete_was_seen() {
    let mut idx = Index::new(1);
    let old_file = Scanned {
        key: "old.txt".into(),
        is_dir: false,
        size: 1,
        listed: 1,
        mtime: 1_000,
        hash: Some("h".into()),
    };
    idx.apply_scan(&[old_file], 1_000);
    let day = 86_400_000;
    let deleted_at = 400 * day;
    idx.apply_scan(&[], deleted_at);
    // Pruning everything older than a day before the delete keeps it, though the file itself is
    // 400 days old.
    assert_eq!(
        0,
        idx.prune_tombstones(deleted_at - day),
        "a fresh tombstone stays"
    );
    assert!(idx.get("old.txt").unwrap().deleted);
    assert_eq!(1, idx.prune_tombstones(deleted_at + 1));
}

#[test]
fn two_conflicts_lost_by_one_device_get_two_copy_names() {
    // #141 H3: the copy name followed the author only.
    let lost = |hash: &str| Version {
        is_dir: false,
        deleted: false,
        hash: Some(hash.to_owned()),
        size: 1,
        mtime: 1,
        vv: Default::default(),
        author: 7,
    };
    let one = wasl_core::nway::conflict_key("d/f.txt", &lost("aa11bb22cc33"));
    let two = wasl_core::nway::conflict_key("d/f.txt", &lost("aa11bb23cc33"));
    assert_eq!("d/f (conflict 0007 aa11bb22).txt", one);
    assert_ne!(one, two);
}

/// An earlier release could record a file saved during its scan with the old size and the new
/// content. The others refuse that version, so it is read and made again, once.
#[test]
fn a_version_recorded_with_a_wrong_size_is_made_again() {
    let seen = |size| Scanned {
        key: "x.txt".into(),
        is_dir: false,
        size,
        listed: size,
        mtime: 100,
        hash: Some("ab".repeat(32)),
    };
    let mut index = Index::new(1);
    index.apply_scan(&[seen(5)], 60_000);
    // That release's next scan: same content, so only what the disk shows was updated.
    let entry = index.entries.get_mut("x.txt").unwrap();
    entry.local_size = 13;
    assert!(index.needs_hash("x.txt", 13, 100));
    assert_eq!(vec!["x.txt"], index.apply_scan(&[seen(13)], 61_000).changed);
    assert_eq!(13, index.get("x.txt").unwrap().size);
    assert!(!index.needs_hash("x.txt", 13, 100));
    assert!(index.apply_scan(&[seen(13)], 3000).changed.is_empty());
}

#[test]
fn a_file_no_rule_leaves_out_any_more_goes_on_from_what_was_seen_before_the_rule() {
    use wasl_core::vv::Causality::{Concurrent, Dominates};
    let mut a = Device::new(1);
    a.write("x.txt", "text");
    a.scan();
    let before = a.idx.get("x.txt").unwrap().vv.clone();
    assert!(a.idx.set_aside("x.txt"));
    let (deleted_there, seq) = (before.ticked(2), a.idx.seq);
    a.idx.count_on("x.txt");
    assert_eq!(1, a.idx.changes_since(seq).len());
    let back = a.idx.get("x.txt").unwrap().vv.clone();
    assert_eq!(
        (Dominates, Concurrent),
        (back.compare(&before), back.compare(&deleted_there))
    );
    a.delete("x.txt");
    a.scan();
    let gone = a.idx.get("x.txt").unwrap();
    assert!(gone.deleted);
    assert_eq!(
        (Dominates, Concurrent),
        (gone.vv.compare(&before), gone.vv.compare(&deleted_there))
    );
}

/// A file read within two seconds of its own time can be saved again with the same size and time (a
/// memory card counts in steps of two seconds), so it is read once more.
#[test]
fn a_file_read_right_after_it_was_saved_is_read_once_more() {
    let seen = |mtime| Scanned {
        key: "x.txt".into(),
        is_dir: false,
        size: 5,
        listed: 5,
        mtime,
        hash: Some("ab".repeat(32)),
    };
    let mut index = Index::new(1);
    index.apply_scan(&[seen(100_000)], 101_000);
    assert!(index.needs_hash("x.txt", 5, 100_000));
    let again = index.apply_scan(&[seen(100_000)], 102_000);
    assert!(again.changed.is_empty(), "the same content is no new version");
    assert!(!index.needs_hash("x.txt", 5, 100_000), "old enough by now");
    // A wrong date years ahead must not mean reading the file at every scan.
    index.apply_scan(&[seen(4_000_000_000_000)], 103_000);
    assert!(!index.needs_hash("x.txt", 5, 4_000_000_000_000));
}

#[test]
fn the_copy_of_a_very_long_name_still_fits_on_a_disk() {
    // #175: what is added to the name took it past 255 bytes, and the conflict stayed open.
    let lost = Version {
        is_dir: false,
        deleted: false,
        hash: Some("aa11bb22cc33".to_owned()),
        size: 1,
        mtime: 1,
        vv: Default::default(),
        author: 7,
    };
    let long = format!("d/a{}.txt", "م".repeat(125));
    let key = wasl_core::nway::conflict_key(&long, &lost);
    let name = key.strip_prefix("d/").unwrap();
    assert!(name.len() <= 255, "{}", name.len());
    assert!(
        name.starts_with("aمم") && name.ends_with("م (conflict 0007 aa11bb22).txt"),
        "{name}"
    );
}

/// A dot early in a long name is no extension when keeping it whole leaves no room: the name is
/// cut. One that fits stays as every version names it.
#[test]
fn a_long_ending_after_a_dot_is_cut_only_when_the_copy_would_not_fit() {
    let lost = Version {
        is_dir: false,
        deleted: false,
        hash: Some("aa11bb22cc33".to_owned()),
        size: 1,
        mtime: 1,
        vv: Default::default(),
        author: 7,
    };
    let tag = " (conflict 0007 aa11bb22)";
    let fits = "b".repeat(220);
    let key = wasl_core::nway::conflict_key(&format!("d/a.{fits}"), &lost);
    assert_eq!(format!("d/a{tag}.{fits}"), key);

    let long = format!("a.{}", "b".repeat(240));
    let key = wasl_core::nway::conflict_key(&format!("d/{long}"), &lost);
    let name = key.strip_prefix("d/").unwrap();
    assert_eq!(format!("{}{tag}", &long[..255 - tag.len()]), name);

    // The number counts too, also where only it makes the ending too long.
    for ending in [220, 231, 240] {
        let key = wasl_core::nway::conflict_key(&format!("d/a.{}", "b".repeat(ending)), &lost);
        let numbered = wasl_core::nway::numbered_conflict_key(&key, 2);
        let name = numbered.strip_prefix("d/").unwrap();
        assert!(name.len() <= 255, "{ending}: {}", name.len());
        assert!(name.contains(" (conflict 0007 aa11bb22 2)"), "{ending}: {name}");
    }
    let arabic = wasl_core::nway::conflict_key(&format!("a{}.txt", "م".repeat(125)), &lost);
    let numbered = wasl_core::nway::numbered_conflict_key(&arabic, 99);
    assert!(numbered.len() <= 255, "{}", numbered.len());
    assert!(
        numbered.ends_with("م (conflict 0007 aa11bb22 99).txt"),
        "{numbered}"
    );
    assert_eq!(
        "d/f (conflict 0007 aa11bb22 2).txt",
        wasl_core::nway::numbered_conflict_key("d/f (conflict 0007 aa11bb22).txt", 2)
    );
}

/// Android may go on showing the size a file had when it was made, 0, after all of it is there (#214).
#[test]
fn a_file_listed_with_a_wrong_size_is_known_by_what_the_disk_shows() {
    let read = Scanned {
        key: "x.txt".into(),
        is_dir: false,
        size: 33,
        listed: 0,
        mtime: 100,
        hash: Some("ab".repeat(32)),
    };
    let mut index = Index::new(1);
    index.apply_scan(
        &[Scanned {
            listed: 33,
            ..read.clone()
        }],
        60_000,
    );
    assert!(
        index
            .apply_scan(std::slice::from_ref(&read), 61_000)
            .changed
            .is_empty(),
        "the same content is no new version"
    );
    let e = &index.entries["x.txt"];
    assert_eq!((33, 0), (e.version.size, e.local_size));
    assert_eq!(Some(33), index.listed_otherwise("x.txt", 0, 100).map(|v| v.size));
    // Any other size or time is a change, and a file listed rightly is none.
    assert!(index.listed_otherwise("x.txt", 5, 100).is_none());
    assert!(index.listed_otherwise("x.txt", 0, 101).is_none());
    assert_eq!(1, Index::new(2).apply_scan(&[read], 60_000).changed.len());
}
