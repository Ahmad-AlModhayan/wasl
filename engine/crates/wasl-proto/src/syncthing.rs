//! What a folder that Syncthing kept in step brings along when Wasl takes it over.

use crate::words::Rendered;
use serde::{Deserialize, Serialize};

/// Whether a folder is one of Syncthing's, and what its `.stignore` becomes. Asking changes nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct SyncthingFolder {
    /// Syncthing's folder mark or its rules are in the folder.
    pub is_syncthing: bool,
    /// The rules carried over, in order: give them to the new pair as its `ordered_rules`.
    /// Syncthing syncs hidden files, so a pair that takes its folder over sets `sync_hidden` too.
    pub rules: Vec<String>,
    /// Every line of `.stignore`, and of the files it includes, that isn't carried over or not
    /// wholly.
    pub problems: Vec<SyncthingRuleProblem>,
}

/// A line of `.stignore` that isn't carried over as it stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct SyncthingRuleProblem {
    /// The file the line is in, from the folder's root.
    pub file: String,
    /// From 1; 0 for the file as a whole.
    pub line: u32,
    /// The line as written.
    pub text: String,
    pub reason: SyncthingRuleReason,
    /// The rule itself is carried over; the words say what of it isn't.
    pub carried: bool,
    /// The reason for a person, in the language asked for.
    pub words: Rendered,
}

/// Why a line isn't carried over as it stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum SyncthingRuleReason {
    /// Not a pattern Syncthing reads.
    BadPattern,
    /// It includes a file that isn't there.
    IncludeMissing,
    /// It includes a file outside the folder.
    IncludeOutside,
    /// It includes a file a second time.
    IncludeTwice,
    /// The file is too large, isn't text or is a link.
    Unreadable,
    /// It sets the escape character in a way Syncthing refuses.
    BadEscape,
    /// There are more rules than a pair can hold.
    TooMany,
    /// Carried over without its `(?d)`: Wasl doesn't delete ignored files.
    KeepsIgnored,
}

impl SyncthingRuleReason {
    /// Its entry in the catalogue.
    pub fn key(self) -> &'static str {
        use SyncthingRuleReason as R;
        match self {
            R::BadPattern => "syncthing.bad_pattern",
            R::IncludeMissing => "syncthing.include_missing",
            R::IncludeOutside => "syncthing.include_outside",
            R::IncludeTwice => "syncthing.include_twice",
            R::Unreadable => "syncthing.unreadable",
            R::BadEscape => "syncthing.bad_escape",
            R::TooMany => "syncthing.too_many",
            R::KeepsIgnored => "syncthing.keeps_ignored",
        }
    }
}
