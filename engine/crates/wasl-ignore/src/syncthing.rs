//! Taking over a folder that Syncthing kept in step: its `.stignore` read into ordered rules
//! ([`crate::ordered`]) and the names Syncthing keeps for itself.
//!
//! The reading follows Syncthing's own (https://docs.syncthing.net/users/ignoring.html): comments,
//! `#include`, `#escape=`, the marks `!`, `(?i)` and `(?d)`, and the first match deciding. Every
//! line that isn't carried over, or not wholly, comes back named with its reason.

use crate::ordered;
use std::collections::HashSet;

pub const STIGNORE: &str = ".stignore";
pub const STFOLDER: &str = ".stfolder";
const OWN_NAMES: [&str; 3] = [STFOLDER, STIGNORE, ".stversions"];
const TEMP_PREFIXES: [&str; 2] = [".syncthing.", "~syncthing~"];

/// More rules than any hand-written list; each costs time for every file.
pub const MAX_RULES: usize = 2000;

/// Whether `rel` is one of Syncthing's own files, which never sync: each belongs to one device. As
/// in Syncthing, its mark, rules and old versions are its own only in the folder's root, with all
/// that is in them; an unfinished download is one anywhere.
pub fn is_own_path(rel: &str) -> bool {
    let root = rel.split('/').next().unwrap_or(rel);
    let name = rel.rsplit('/').next().unwrap_or(rel);
    OWN_NAMES.iter().any(|n| root.eq_ignore_ascii_case(n))
        || TEMP_PREFIXES.iter().any(|p| {
            name.get(..p.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(p))
        })
}

/// How Syncthing reads `.stignore` on the system it ran on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct System {
    /// Windows: `\` separates folders and `|` escapes.
    pub backslash_separates: bool,
    /// Windows and macOS: every rule ignores case.
    pub ignores_case: bool,
}

impl System {
    /// The one this program runs on.
    pub fn here() -> System {
        System {
            backslash_separates: cfg!(windows),
            ignores_case: cfg!(any(windows, target_os = "macos")),
        }
    }
}

/// Why a line wasn't carried over as it stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Reason {
    /// Not a pattern Syncthing reads.
    BadPattern,
    /// `#include` without a file, or of one that isn't there.
    IncludeMissing,
    /// `#include` of a file outside the folder, which Wasl doesn't read.
    IncludeOutside,
    /// The file is included a second time.
    IncludeTwice,
    /// The file is too large, isn't text or is a link.
    Unreadable,
    /// An `#escape=` line that Syncthing refuses.
    BadEscape,
    /// Past [`MAX_RULES`].
    TooMany,
    /// Carried over without its `(?d)`: Wasl doesn't delete ignored files.
    KeepsIgnored,
}

impl Reason {
    /// Whether the rule itself was carried over.
    pub fn carried(self) -> bool {
        self == Reason::KeepsIgnored
    }
}

/// A line that wasn't carried over, or not wholly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    /// The file the line is in, from the folder's root.
    pub file: String,
    /// From 1; 0 for the file as a whole.
    pub line: usize,
    /// The line as written.
    pub text: String,
    pub reason: Reason,
}

/// What `.stignore` becomes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Import {
    /// Ordered rules, for [`crate::legacy::PathFilter::with_ordered`].
    pub rules: Vec<String>,
    pub problems: Vec<Problem>,
}

/// Why a rule file couldn't be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadError {
    Missing,
    Unreadable,
}

/// Reads `.stignore` and the files it includes through `read` (a path from the folder's root, with
/// `/`). A folder without one has no rules.
pub fn import(system: System, read: &mut dyn FnMut(&str) -> Result<String, ReadError>) -> Import {
    let mut i = Importer {
        system,
        read,
        files: HashSet::from([STIGNORE.to_owned()]),
        lines: HashSet::new(),
        out: Import::default(),
    };
    match (i.read)(STIGNORE) {
        Ok(text) => i.file(STIGNORE, &text),
        Err(ReadError::Missing) => {}
        Err(ReadError::Unreadable) => i.problem(STIGNORE, 0, "", Reason::Unreadable),
    }
    i.out
}

struct Importer<'a> {
    system: System,
    read: &'a mut dyn FnMut(&str) -> Result<String, ReadError>,
    files: HashSet<String>,
    /// Lines read so far, in every file: a repeated one can't decide anything.
    lines: HashSet<String>,
    out: Import,
}

impl Importer<'_> {
    fn problem(&mut self, file: &str, line: usize, text: &str, reason: Reason) {
        self.out.problems.push(Problem {
            file: file.to_owned(),
            line,
            text: text.to_owned(),
            reason,
        });
    }

    fn file(&mut self, file: &str, text: &str) {
        let mut escape = if self.system.backslash_separates {
            '|'
        } else {
            '\\'
        };
        let (mut escape_set, mut rules_seen) = (false, false);
        for (n, raw) in text.trim_start_matches('\u{feff}').lines().enumerate() {
            let (n, raw) = (n + 1, raw.trim());
            if let Some(rest) = raw.strip_prefix("#escape") {
                let mut chars = rest.trim().strip_prefix('=').unwrap_or("").trim().chars();
                match (chars.next(), chars.next()) {
                    (Some(c), None) if !escape_set && !rules_seen => {
                        escape = c;
                        escape_set = true;
                    }
                    _ => self.problem(file, n, raw, Reason::BadEscape),
                }
                continue;
            }
            if raw.is_empty() || raw.starts_with("//") || !self.lines.insert(raw.to_owned()) {
                continue;
            }
            let mut line = raw.to_owned();
            if escape != '\\' {
                if self.system.backslash_separates {
                    line = line.replace('\\', "/");
                }
                line = line.replace(escape, "\\").replace("\\\\", &format!("\\{escape}"));
            }
            if let Some(rest) = line.strip_prefix("#include") {
                self.include(file, n, raw, rest);
            } else {
                rules_seen = true;
                self.rule(file, n, raw, &line);
            }
        }
    }

    fn rule(&mut self, file: &str, n: usize, raw: &str, line: &str) {
        let (marks, pattern) = ordered::marks(line);
        let rule = format!(
            "{}{}{pattern}",
            if marks.keep { "!" } else { "" },
            if marks.fold || self.system.ignores_case {
                "(?i)"
            } else {
                ""
            },
        );
        // A pattern that itself starts like a mark (`!!a`) must not read as one.
        if ordered::check_rule(&rule).is_err() || ordered::marks(&rule).1 != pattern {
            return self.problem(file, n, raw, Reason::BadPattern);
        }
        if self.out.rules.len() >= MAX_RULES {
            return self.problem(file, n, raw, Reason::TooMany);
        }
        self.out.rules.push(rule);
        if marks.deletable && !marks.keep {
            self.problem(file, n, raw, Reason::KeepsIgnored);
        }
    }

    fn include(&mut self, file: &str, n: usize, raw: &str, rest: &str) {
        let name = rest.strip_prefix(' ').unwrap_or("").trim();
        if name.is_empty() {
            return self.problem(file, n, raw, Reason::IncludeMissing);
        }
        let Some(path) = beside(file, name) else {
            return self.problem(file, n, raw, Reason::IncludeOutside);
        };
        if !self.files.insert(path.clone()) {
            return self.problem(file, n, raw, Reason::IncludeTwice);
        }
        match (self.read)(&path) {
            Ok(text) => self.file(&path, &text),
            Err(ReadError::Missing) => self.problem(file, n, raw, Reason::IncludeMissing),
            Err(ReadError::Unreadable) => self.problem(file, n, raw, Reason::Unreadable),
        }
    }
}

/// `name` from the folder that holds `file`; `None` when it leaves the synced folder.
fn beside(file: &str, name: &str) -> Option<String> {
    let mut parts: Vec<&str> = file.split('/').collect();
    parts.pop();
    for p in name.split('/') {
        match p {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            p if p.contains([':', '\\']) => return None,
            p => parts.push(p),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}
