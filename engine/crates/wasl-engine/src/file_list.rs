//! Which files a run between devices changed, one row for each file with what is true at the end.

use std::collections::BTreeMap;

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRow {
    pub action: FileAction,
    /// The file's size, 0 once it is gone.
    pub bytes: u64,
    pub moved_from: Option<String>,
    /// The device it came from; `None` for a change made here.
    pub from_device: Option<String>,
    /// It moved, and its content is another one too: back at its old name it is still changed.
    edited: bool,
}

/// The files changed so far, by key: at most [`MAX_LISTED_FILES`], and how many more there were.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FileList {
    rows: BTreeMap<String, FileRow>,
    unlisted: usize,
}

impl FileList {
    pub fn added(&mut self, key: &str, bytes: u64) {
        self.note(key, FileRow::new(FileAction::Added, bytes));
    }

    pub fn changed(&mut self, key: &str, bytes: u64) {
        self.note(key, FileRow::new(FileAction::Changed, bytes));
    }

    pub fn removed(&mut self, key: &str) {
        self.note(key, FileRow::new(FileAction::Removed, 0));
    }

    pub fn moved(&mut self, from: &str, to: &str, bytes: u64) {
        let before = self.rows.remove(from);
        let row = FileRow {
            moved_from: Some(from.to_owned()),
            ..FileRow::new(FileAction::Moved, bytes)
        };
        self.note_move(to, row, before);
    }

    /// The rows by key, and the number of files beyond them.
    pub fn rows(&self) -> impl Iterator<Item = (&str, &FileRow)> {
        self.rows.iter().map(|(k, r)| (k.as_str(), r))
    }

    pub fn unlisted(&self) -> usize {
        self.unlisted
    }

    /// Adds what a later part of the run did. `device`: the one it came from, `None` for this one.
    pub fn absorb(&mut self, later: &FileList, device: Option<&str>) {
        let row = |r: &FileRow| FileRow {
            from_device: device.map(str::to_owned),
            ..r.clone()
        };
        // Its moves happened side by side: every file leaves its old place before one takes a new place.
        let moves: Vec<(&String, FileRow, Option<FileRow>)> = later
            .rows
            .iter()
            .filter_map(|(to, r)| {
                let from = r.moved_from.as_ref()?;
                Some((to, row(r), self.rows.remove(from)))
            })
            .collect();
        for (to, new, before) in moves {
            self.note_move(to, new, before);
        }
        for (key, r) in later.rows.iter().filter(|(_, r)| r.moved_from.is_none()) {
            self.note(key, row(r));
        }
        self.unlisted += later.unlisted;
    }

    fn note(&mut self, key: &str, new: FileRow) {
        use FileAction::*;
        let Some(old) = self.rows.remove(key) else {
            self.insert(key, new);
            return;
        };
        match (old.action, new.action) {
            // Nobody had it before, and nobody has it now.
            (Added, Removed) => {}
            (Moved, Removed) => {
                let was = old.moved_from.unwrap_or_else(|| key.to_owned());
                match self.rows.get_mut(&was) {
                    // Another file has the name it had.
                    Some(other) => other.action = Changed,
                    None => self.put(&was, new),
                }
            }
            (_, Removed) => self.put(key, new),
            (Added, _) => self.put(key, FileRow { action: Added, ..new }),
            (Moved, _) => {
                let moved = FileRow {
                    action: Moved,
                    moved_from: old.moved_from,
                    edited: true,
                    ..new
                };
                self.put(key, moved);
            }
            (Changed | Removed, _) => self.put(
                key,
                FileRow {
                    action: Changed,
                    ..new
                },
            ),
        }
    }

    /// `before`: the row the file had under the name it left.
    fn note_move(&mut self, to: &str, new: FileRow, before: Option<FileRow>) {
        use FileAction::*;
        let Some(old) = before else {
            self.insert(to, new);
            return;
        };
        let edited = new.edited || old.edited || old.action == Changed;
        let (action, moved_from) = match old.action {
            Added => (Added, None),
            Moved if old.moved_from.as_deref() == Some(to) => {
                if !edited {
                    return; // Back where it was.
                }
                (Changed, None)
            }
            Moved => (Moved, old.moved_from),
            Changed | Removed => (Moved, new.moved_from),
        };
        let row = FileRow {
            action,
            moved_from,
            edited,
            bytes: new.bytes,
            from_device: new.from_device,
        };
        self.put(to, row);
    }

    /// A file with no row yet. Once one was left out, no other gets a row: it may be that one.
    fn insert(&mut self, key: &str, row: FileRow) {
        if self.rows.contains_key(key) || (self.unlisted == 0 && self.rows.len() < MAX_LISTED_FILES) {
            self.put(key, row);
        } else {
            self.unlisted += 1;
        }
    }

    fn put(&mut self, key: &str, row: FileRow) {
        self.rows.insert(key.to_owned(), row);
    }
}

impl FileRow {
    fn new(action: FileAction, bytes: u64) -> FileRow {
        FileRow {
            action,
            bytes,
            moved_from: None,
            from_device: None,
            edited: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn told(l: &FileList) -> Vec<String> {
        l.rows()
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
            assert_eq!((MAX_LISTED_FILES, 5), (l.rows().count(), l.unlisted()));
            run.absorb(&l, None);
        }
        assert_eq!(MAX_LISTED_FILES, run.rows().count());
        assert_eq!(MAX_LISTED_FILES + 10, run.unlisted());
        // A listed one that changes again stays; room that comes free goes to nobody: what is changed
        // later may be one of the unlisted.
        run.changed("0/00000", 9);
        run.removed("0/00001");
        run.changed("1/00000", 9);
        assert_eq!(MAX_LISTED_FILES - 1, run.rows().count());
        assert_eq!(MAX_LISTED_FILES + 11, run.unlisted());
    }
}
