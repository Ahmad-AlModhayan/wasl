//! Which files a run between devices changed, one row for each file with what is true at the end.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use wasl_core::nway::Version;

/// How many files one run lists. More than a person reads through, and still one short write (about
/// 300 KB) while the database is held. The run says how many more there were.
pub const MAX_LISTED_FILES: usize = 2_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileAction {
    Added,
    Changed,
    Moved,
    Removed,
}

impl FileAction {
    /// The action of the run's event.
    pub fn as_str(self) -> &'static str {
        match self {
            FileAction::Added => "ADDED",
            FileAction::Changed => "CHANGED",
            FileAction::Moved => "MOVED",
            FileAction::Removed => "REMOVED",
        }
    }
}

/// One file of the list, as it is at the end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRow {
    pub action: FileAction,
    /// The file's size, 0 once it is gone.
    pub bytes: u64,
    pub moved_from: Option<String>,
    /// The device it came from; `None` for a change made here.
    pub from_device: Option<String>,
}

/// A file that is there now.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Now {
    /// Its name when the run began; `None` for a file that wasn't there.
    began: Option<String>,
    /// Its content is not the one it began with.
    edited: bool,
    bytes: u64,
    device: Option<String>,
}

/// The files changed so far: at most [`MAX_LISTED_FILES`], and how many more there were. It keeps where
/// each file was when the run began, and what became of it is read off at the end.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FileList {
    /// By the name they have now.
    files: BTreeMap<String, Now>,
    /// The names of files that were there when the run began and are gone, with the device that said so.
    gone: BTreeMap<String, Option<String>>,
    unlisted: usize,
    /// The last file counted there: a conflict takes a file away and puts another in its place, once.
    last_unlisted: Option<String>,
}

impl FileList {
    pub fn added(&mut self, key: &str, bytes: u64) {
        self.set(key, None, bytes, None);
    }

    pub fn changed(&mut self, key: &str, bytes: u64) {
        self.set(key, Some(key), bytes, None);
    }

    pub fn removed(&mut self, key: &str) {
        self.remove(key, None);
    }

    pub fn moved(&mut self, from: &str, to: &str, bytes: u64) {
        let file = self.take(from);
        self.place(to, file, bytes, false, None);
    }

    /// The rows, by key.
    pub fn rows(&self) -> Vec<(&str, FileRow)> {
        let there = self.files.iter().filter_map(|(key, f)| {
            let (action, moved_from) = match &f.began {
                Some(began) if began != key => (FileAction::Moved, Some(began.clone())),
                Some(_) if !f.edited => return None, // Back where it was.
                // Another file had this name when the run began.
                None if !self.gone.contains_key(key) => (FileAction::Added, None),
                _ => (FileAction::Changed, None),
            };
            let row = FileRow {
                action,
                bytes: f.bytes,
                moved_from,
                from_device: f.device.clone(),
            };
            Some((key.as_str(), row))
        });
        let gone = self.gone.iter().filter(|(key, _)| !self.files.contains_key(*key));
        let gone = gone.map(|(key, device)| {
            let row = FileRow {
                action: FileAction::Removed,
                bytes: 0,
                moved_from: None,
                from_device: device.clone(),
            };
            (key.as_str(), row)
        });
        let mut rows: Vec<_> = there.chain(gone).collect();
        rows.sort_unstable_by_key(|(key, _)| *key);
        rows
    }

    /// The number of files beyond the rows.
    pub fn unlisted(&self) -> usize {
        self.unlisted
    }

    /// Adds what a later part of the run did. `device`: the one it came from, `None` for this one.
    pub fn absorb(&mut self, later: &FileList, device: Option<&str>) {
        // Its moves happened side by side: every file leaves its old place before one takes a new place.
        let moves: Vec<(&String, &Now, Now)> = later
            .files
            .iter()
            .filter_map(|(to, f)| {
                let from = f.began.as_ref().filter(|b| *b != to)?;
                Some((to, f, self.take(from)))
            })
            .collect();
        for key in later.gone.keys() {
            self.remove(key, device);
        }
        for (to, f, file) in moves {
            self.place(to, file, f.bytes, f.edited, device);
        }
        for (key, f) in &later.files {
            if f.began.is_none() || (f.edited && f.began.as_ref() == Some(key)) {
                self.set(key, f.began.as_deref(), f.bytes, device);
            }
        }
        self.unlisted += later.unlisted;
    }

    /// The file `key` has this content now. `began`: its name before the run, for one not seen yet.
    fn set(&mut self, key: &str, began: Option<&str>, bytes: u64, device: Option<&str>) {
        let device = device.map(str::to_owned);
        if let Some(f) = self.files.get_mut(key) {
            (f.edited, f.bytes, f.device) = (true, bytes, device);
            return;
        }
        if !self.has_room(key) {
            return;
        }
        // The one that began there is gone: this is another.
        let began = began.filter(|_| !self.gone.contains_key(key)).map(str::to_owned);
        let file = Now {
            began,
            edited: true,
            bytes,
            device,
        };
        self.files.insert(key.to_owned(), file);
    }

    fn remove(&mut self, key: &str, device: Option<&str>) {
        let began = match self.files.remove(key) {
            Some(f) => f.began,
            None if self.gone.contains_key(key) || !self.has_room(key) => return,
            None => Some(key.to_owned()),
        };
        if let Some(began) = began {
            self.gone.insert(began, device.map(str::to_owned));
        }
    }

    /// Takes the file at `from` out of the list, to be put at its new name.
    fn take(&mut self, from: &str) -> Now {
        self.files.remove(from).unwrap_or_else(|| {
            // It was there after all.
            self.gone.remove(from);
            Now {
                began: Some(from.to_owned()),
                edited: false,
                bytes: 0,
                device: None,
            }
        })
    }

    fn place(&mut self, to: &str, file: Now, bytes: u64, edited: bool, device: Option<&str>) {
        // What it takes the place of is gone.
        if self.files.contains_key(to) {
            self.remove(to, device);
        }
        if self.has_room(to) {
            let file = Now {
                edited: file.edited || edited,
                bytes,
                device: device.map(str::to_owned),
                ..file
            };
            self.files.insert(to.to_owned(), file);
        }
    }

    /// Whether `key` may have a row. Once one was left out, no other gets one: it may be that one.
    fn has_room(&mut self, key: &str) -> bool {
        // A file in the place of one that is gone is one row; that is only looked at near the limit.
        let mut kept = self.files.len() + self.gone.len();
        if self.unlisted == 0 && kept >= MAX_LISTED_FILES {
            kept -= self.gone.keys().filter(|k| self.files.contains_key(*k)).count();
        }
        if self.files.contains_key(key)
            || self.gone.contains_key(key)
            || (self.unlisted == 0 && kept < MAX_LISTED_FILES)
        {
            return true;
        }
        if self.last_unlisted.as_deref() != Some(key) {
            self.unlisted += 1;
            self.last_unlisted = Some(key.to_owned());
        }
        false
    }
}

/// The files one pull brought and deleted, until it is over: only then it shows which of them another
/// device just moved. A move arrives as a file that comes and one that goes ([`Pulled::list`]).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Pulled {
    came: Vec<Came>,
    /// The name each deleted file had, and its content.
    went: Vec<(String, Option<String>)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Came {
    key: String,
    content: Option<String>,
    bytes: u64,
    /// It took the place of another file.
    replaced: bool,
}

/// What tells the content of a file from that of any other. Empty files are all the same, which says
/// nothing.
fn content(v: &Version) -> Option<String> {
    v.hash.clone().filter(|_| v.size > 0)
}

fn name(key: &str) -> &str {
    key.rsplit('/').next().unwrap_or(key)
}

impl Pulled {
    pub fn came(&mut self, key: &str, v: &Version, replaced: bool) {
        self.came.push(Came {
            key: key.to_owned(),
            content: content(v),
            bytes: v.size,
            replaced,
        });
    }

    /// `v`: what was here.
    pub fn went(&mut self, key: &str, v: &Version) {
        self.went.push((key.to_owned(), content(v)));
    }

    /// Puts all of it into `files`, and returns how many of the files only moved: one that went and one
    /// that came with its content, each in one move at most. `apart`: files with a line of their own in
    /// the history, which are nobody's new place.
    pub fn list(mut self, files: &mut FileList, apart: &[String]) -> usize {
        // New files before replaced ones, and both sides by name, so that a renamed folder with copies of
        // one file in it is told as it was renamed.
        self.came
            .sort_by(|a, b| (a.replaced, &a.key).cmp(&(b.replaced, &b.key)));
        self.went.sort();
        let went: HashSet<&str> = self.went.iter().filter_map(|(_, c)| c.as_deref()).collect();
        let apart: HashSet<&str> = apart.iter().map(String::as_str).collect();
        let mut named: HashMap<(&str, &str), VecDeque<usize>> = HashMap::new();
        let mut any: HashMap<&str, VecDeque<usize>> = HashMap::new();
        for (i, c) in self.came.iter().enumerate() {
            let content = c.content.as_deref().filter(|c| went.contains(c));
            if let Some(content) = content.filter(|_| !apart.contains(c.key.as_str())) {
                named.entry((content, name(&c.key))).or_default().push_back(i);
                any.entry(content).or_default().push_back(i);
            }
        }
        // Where each file that went is now: first the ones that kept their name in another folder.
        let mut to: Vec<Option<usize>> = vec![None; self.went.len()];
        let mut taken: HashSet<usize> = HashSet::new();
        for same_name in [true, false] {
            for ((from, content), to) in self.went.iter().zip(&mut to).filter(|(_, to)| to.is_none()) {
                let Some(content) = content.as_deref() else {
                    continue;
                };
                let left = match same_name {
                    true => named.get_mut(&(content, name(from))),
                    false => any.get_mut(content),
                };
                *to = left.and_then(|l| std::iter::from_fn(|| l.pop_front()).find(|i| taken.insert(*i)));
            }
        }
        for ((from, _), to) in self.went.iter().zip(&to) {
            let Some(c) = to.map(|i| &self.came[i]) else {
                files.removed(from);
                continue;
            };
            if c.replaced {
                files.removed(&c.key);
            }
            files.moved(from, &c.key, c.bytes);
        }
        for (_, c) in self.came.iter().enumerate().filter(|(i, _)| !taken.contains(i)) {
            match c.replaced {
                true => files.changed(&c.key, c.bytes),
                false => files.added(&c.key, c.bytes),
            }
        }
        taken.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(hash: &str, size: u64) -> Version {
        Version {
            is_dir: false,
            deleted: false,
            hash: Some(hash.into()),
            size,
            mtime: 0,
            vv: Default::default(),
            author: Default::default(),
        }
    }

    /// `came` and `went` are (path, content), `replaced` the paths that had another file before.
    fn pulled(went: &[(&str, &str)], came: &[(&str, &str)], replaced: &[&str]) -> Vec<String> {
        let (mut p, mut files) = (Pulled::default(), FileList::default());
        let v = |hash: &str| text(hash, if hash == "empty" { 0 } else { 5 });
        for (key, hash) in came {
            p.came(key, &v(hash), replaced.contains(key));
        }
        for (key, hash) in went {
            p.went(key, &v(hash));
        }
        let moves = p.list(&mut files, &["kept".to_owned()]);
        let rows = told(&files);
        assert_eq!(moves, rows.iter().filter(|r| r.starts_with("MOVED")).count());
        rows
    }

    #[test]
    fn a_file_that_goes_and_comes_with_one_content_moved() {
        assert_eq!(
            ["MOVED new/a from old/a 5"],
            *pulled(&[("old/a", "x")], &[("new/a", "x")], &[])
        );
        // Another content, and one that only has the same size.
        assert_eq!(
            ["REMOVED a 0", "ADDED b 5"],
            *pulled(&[("a", "x")], &[("b", "y")], &[])
        );
        // Every empty file is like any other.
        assert_eq!(
            ["REMOVED a 0", "ADDED b 0"],
            *pulled(&[("a", "empty")], &[("b", "empty")], &[])
        );
        // Moved over another file: one row, as on the device that did it.
        assert_eq!(
            ["MOVED b from a 5"],
            *pulled(&[("a", "x")], &[("b", "x")], &["b"])
        );
        // The one kept twice has its own line, so the other one's is not to be lost in it.
        assert_eq!(
            ["REMOVED a 0", "ADDED kept 5"],
            *pulled(&[("a", "x")], &[("kept", "x")], &[])
        );
    }

    #[test]
    fn files_with_one_content_are_paired_one_to_one() {
        assert_eq!(
            ["MOVED c from a 5", "ADDED d 5"],
            *pulled(&[("a", "x")], &[("d", "x"), ("c", "x")], &[])
        );
        assert_eq!(
            ["REMOVED b 0", "MOVED c from a 5"],
            *pulled(&[("b", "x"), ("a", "x")], &[("c", "x")], &[])
        );
        // A name that was kept says more than the order.
        assert_eq!(
            ["MOVED n/1 from o/2 5", "MOVED n/3 from o/3 5"],
            *pulled(&[("o/3", "x"), ("o/2", "x")], &[("n/1", "x"), ("n/3", "x")], &[])
        );
        // A new file before one that was there.
        assert_eq!(
            ["CHANGED b 5", "MOVED c from a 5"],
            *pulled(&[("a", "x")], &[("b", "x"), ("c", "x")], &["b"])
        );
    }

    #[test]
    fn more_moves_than_a_run_lists_are_all_counted() {
        let (mut p, mut files) = (Pulled::default(), FileList::default());
        let all = MAX_LISTED_FILES + 500;
        for i in 0..all {
            p.came(&format!("new/{i:05}"), &text(&(i / 2).to_string(), 1), false);
            p.went(&format!("old/{i:05}"), &text(&(i / 2).to_string(), 1));
        }
        assert_eq!(all, p.list(&mut files, &[]));
        assert_eq!((MAX_LISTED_FILES, 500), (files.rows().len(), files.unlisted()));
        for (key, row) in files.rows() {
            let from = row.moved_from.unwrap();
            assert_eq!((name(key), FileAction::Moved), (name(&from), row.action));
        }
    }

    fn told(l: &FileList) -> Vec<String> {
        l.rows()
            .iter()
            .map(|(k, r)| {
                let from = r
                    .moved_from
                    .as_deref()
                    .map_or(String::new(), |f| format!(" from {f}"));
                let by = r
                    .from_device
                    .as_deref()
                    .map_or(String::new(), |d| format!(" by {d}"));
                format!("{} {k}{from} {}{by}", r.action.as_str(), r.bytes)
            })
            .collect()
    }

    fn list(steps: &[&dyn Fn(&mut FileList)]) -> Vec<String> {
        // In one part of a run, and with every step in a round of its own.
        let (mut one, mut rounds) = (FileList::default(), FileList::default());
        for step in steps {
            step(&mut one);
            let mut part = FileList::default();
            step(&mut part);
            rounds.absorb(&part, None);
        }
        assert_eq!(told(&one), told(&rounds));
        told(&one)
    }

    #[test]
    fn a_file_that_changes_twice_is_one_row_with_what_is_true_at_the_end() {
        let none: [&str; 0] = [];
        assert_eq!(
            ["ADDED a 2"],
            *list(&[&|l| l.added("a", 1), &|l| l.changed("a", 2)])
        );
        assert_eq!(none, *list(&[&|l| l.added("a", 1), &|l| l.removed("a")]));
        assert_eq!(
            ["CHANGED a 3"],
            *list(&[&|l| l.changed("a", 2), &|l| l.changed("a", 3)])
        );
        assert_eq!(
            ["REMOVED a 0"],
            *list(&[&|l| l.changed("a", 2), &|l| l.removed("a")])
        );
        assert_eq!(
            ["CHANGED a 3"],
            *list(&[&|l| l.removed("a"), &|l| l.added("a", 3)])
        );
    }

    #[test]
    fn a_moved_file_keeps_the_place_it_had_when_the_run_began() {
        let none: [&str; 0] = [];
        let mv = |f: &'static str, t: &'static str| move |l: &mut FileList| l.moved(f, t, 1);
        assert_eq!(["MOVED b from a 1"], *list(&[&mv("a", "b")]));
        assert_eq!(["MOVED c from a 1"], *list(&[&mv("a", "b"), &mv("b", "c")]));
        assert_eq!(none, *list(&[&mv("a", "b"), &mv("b", "a")]));
        assert_eq!(["ADDED b 1"], *list(&[&|l| l.added("a", 1), &mv("a", "b")]));
        assert_eq!(["REMOVED a 0"], *list(&[&mv("a", "b"), &|l| l.removed("b")]));
        assert_eq!(
            ["MOVED b from a 5"],
            *list(&[&mv("a", "b"), &|l| l.changed("b", 5)])
        );
        assert_eq!(
            ["CHANGED a 1"],
            *list(&[&mv("a", "b"), &|l| l.changed("b", 5), &mv("b", "a")])
        );
        // Another file at the old name.
        assert_eq!(
            ["ADDED a 7", "MOVED b from a 1"],
            *list(&[&mv("a", "b"), &|l| l.added("a", 7)])
        );
        assert_eq!(
            ["CHANGED a 7"],
            *list(&[&mv("a", "b"), &|l| l.added("a", 7), &|l| l.removed("b")])
        );
    }

    #[test]
    fn a_name_used_again_says_what_became_of_the_file_that_had_it() {
        let mv = |f: &'static str, t: &'static str| move |l: &mut FileList| l.moved(f, t, 1);
        assert_eq!(
            ["MOVED a from x 1"],
            *list(&[&mv("a", "b"), &mv("x", "a"), &|l| l.removed("b")])
        );
        assert_eq!(
            ["CHANGED b 1"],
            *list(&[&|l| l.removed("b"), &|l| l.added("a", 3), &mv("a", "b")])
        );
        let none: [&str; 0] = [];
        assert_eq!(none, *list(&[&mv("a", "b"), &|l| l.added("a", 7), &mv("b", "a")]));
        assert_eq!(
            ["REMOVED a 0", "REMOVED x 0"],
            *list(&[&|l| l.removed("a"), &mv("x", "a"), &|l| l.removed("a")])
        );
        assert_eq!(
            ["MOVED a from b 1", "MOVED b from a 1"],
            *list(&[&mv("a", "t"), &mv("b", "a"), &mv("t", "b")])
        );
    }

    #[test]
    fn a_conflict_past_the_limit_is_one_file() {
        let mut l = FileList::default();
        for i in 0..MAX_LISTED_FILES + 10 {
            let key = format!("{i:05}");
            l.removed(&key);
            l.added(&key, 1);
        }
        assert_eq!((MAX_LISTED_FILES, 10), (l.rows().len(), l.unlisted()));
    }

    #[test]
    fn the_moves_of_one_round_do_not_run_into_each_other() {
        let (mut run, mut round) = (FileList::default(), FileList::default());
        run.added("a", 1);
        round.moved("b", "c", 2);
        round.moved("a", "b", 1);
        round.added("a", 3);
        run.absorb(&round, Some("Desktop"));
        assert_eq!(
            [
                "ADDED a 3 by Desktop",
                "ADDED b 1 by Desktop",
                "MOVED c from b 2 by Desktop"
            ],
            *told(&run)
        );
    }

    #[test]
    fn beyond_the_limit_files_are_only_counted() {
        let mut run = FileList::default();
        for part in 0..2 {
            let mut l = FileList::default();
            for i in 0..MAX_LISTED_FILES + 5 {
                l.added(&format!("{part}/{i:05}"), 1);
            }
            assert_eq!((MAX_LISTED_FILES, 5), (l.rows().len(), l.unlisted()));
            run.absorb(&l, None);
        }
        assert_eq!(MAX_LISTED_FILES, run.rows().len());
        assert_eq!(MAX_LISTED_FILES + 10, run.unlisted());
        // A listed one that changes again stays; room that comes free goes to nobody: what is changed
        // later may be one of the unlisted.
        run.changed("0/00000", 9);
        run.removed("0/00001");
        run.changed("1/00000", 9);
        assert_eq!(MAX_LISTED_FILES - 1, run.rows().len());
        assert_eq!(MAX_LISTED_FILES + 11, run.unlisted());
    }
}
