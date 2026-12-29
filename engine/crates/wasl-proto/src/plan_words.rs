//! The typed reasons and notes of a plan: why each item moves or is left out, and what a preview or
//! a run says beside it. The planner and the engine set the type; the words come from the catalogue.
//! The English strings older clients read are kept beside them, unchanged.

use crate::words::{self, Lang, Rendered, Values};
use serde::{Deserialize, Serialize};

macro_rules! reasons {
    ($($name:ident => $code:literal, $text:literal;)*) => {
        /// Why a plan or a run does what it does with one item. On the wire it is its code (`size_limit`);
        /// a code this version doesn't know reads as [`PlanReason::Other`], never as an error: an app
        /// then shows the action's older `reason`, since several unknown codes read the same.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(from = "String", into = "&'static str")]
        #[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
        pub enum PlanReason {
            $($name,)*
            /// From a newer Wasl.
            Other,
        }

        impl PlanReason {
            /// Every reason this version gives.
            pub const ALL: &'static [PlanReason] = &[$(PlanReason::$name,)*];

            /// The stable code; the catalogue's key is `reason.<code>`.
            pub fn code(self) -> &'static str {
                match self {
                    $(PlanReason::$name => $code,)*
                    PlanReason::Other => "other",
                }
            }

            /// The English an older client reads, and what a run's log keeps.
            pub fn text(self) -> &'static str {
                match self {
                    $(PlanReason::$name => $text,)*
                    PlanReason::Other => "",
                }
            }
        }
    };
}

reasons! {
    FolderRemovedOnDrive => "folder_removed_on_drive", "folder removed on Drive";
    MirrorFolderNotOnDrive => "mirror_folder_not_on_drive", "mirror: folder not on Drive";
    FolderKeptOnDrive => "folder_kept_on_drive", "kept on Drive: it has new or changed files";
    FolderRemovedHere => "folder_removed_here", "folder removed on device";
    MirrorFolderNotHere => "mirror_folder_not_here", "mirror: folder not on device";
    GoogleFileReplaced => "google_file_replaced", "Google Doc replaced by a regular file on Drive";
    GoogleFileLeftOut => "google_file_left_out", "Google Docs file ignored (export disabled or upload mode)";
    GoogleFileRemoved => "google_file_removed", "exported Google Doc removed on Drive";
    GoogleFileNoFormat => "google_file_no_format", "no export format for";
    GoogleCopyEdited => "google_copy_edited", "restoring Google Doc export (local copy modified)";
    GoogleFileChanged => "google_file_changed", "Google Doc changed on Drive";
    SizeLimit => "size_limit", "larger than the pair's size limit";
    NewOnDrive => "new_on_drive", "new on Drive";
    NewHere => "new_here", "new on device";
    ChangedOnDrive => "changed_on_drive", "changed on Drive";
    DeletedOnDrive => "deleted_on_drive", "deleted on Drive";
    DeletedOnDriveSentAgain => "deleted_on_drive_sent_again", "re-uploading: deleted on Drive but deletions are not propagated";
    MissingOnDrive => "missing_on_drive", "missing on Drive";
    ChangedHere => "changed_here", "changed on device";
    DeletedHere => "deleted_here", "deleted on device";
    DeletedHereBroughtBack => "deleted_here_brought_back", "restoring: deleted on device but deletions are not propagated";
    ChangedOnDriveAfterDelete => "changed_on_drive_after_delete", "changed on Drive after local delete";
    NewOrChangedHere => "new_or_changed_here", "new or changed on device";
    DeletedThere => "deleted_on_other_device", "deleted on the other device";
    ChangedThere => "changed_on_other_device", "changed on the other device";
    NewThere => "new_on_other_device", "new on the other device";
    DeletedHereChangedThere => "deleted_here_changed_there", "deleted here, still on the other device";
    SameNameTwoSpellings => "same_name_two_spellings", "the same name is spelled in two ways";
    AlreadyUploaded => "already_uploaded", "already uploaded once; not re-uploading after Drive deletion";
    MirrorHere => "mirror_here", "mirror: device version";
    MirrorHereOverDrive => "mirror_here_over_drive", "mirror: overwriting Drive change";
    MirrorMissingOnDrive => "mirror_missing_on_drive", "mirror: missing on Drive";
    MirrorNotHere => "mirror_not_here", "mirror: not on device";
    NewOrChangedOnDrive => "new_or_changed_on_drive", "new or changed on Drive";
    AlreadyDownloaded => "already_downloaded", "already downloaded once; device copy was removed";
    MirrorDrive => "mirror_drive", "mirror: Drive version";
    MirrorDriveOverHere => "mirror_drive_over_here", "mirror: overwriting device change";
    MirrorMissingHere => "mirror_missing_here", "mirror: missing on device";
    MirrorNotOnDrive => "mirror_not_on_drive", "mirror: not on Drive";
    ConflictHereWins => "conflict_here_wins", "conflict: device wins";
    ConflictDriveWins => "conflict_drive_wins", "conflict: Drive wins";
    ConflictHereNewer => "conflict_here_newer", "conflict: device copy is newer";
    ConflictDriveNewer => "conflict_drive_newer", "conflict: Drive copy is newer";
    ChangedOnBothSides => "changed_on_both_sides", "modified on both sides";
    RestoredAfterStop => "restored_after_stop", "restored after a stopped deletion";
    FlaggedByDrive => "flagged_by_drive", "Google Drive flagged this file as malware or spam and only serves it to its owner. Download it from Drive's website if you trust it.";
    ChangedOnDriveDuringSync => "changed_on_drive_during_sync", "Not uploaded: it changed on Drive during this sync. The next sync keeps both versions";
    DeletedWhileUploading => "deleted_while_uploading", "Deleted on the device while it was uploading. The next sync treats it as deleted";
    ChangedWhileUploading => "changed_while_uploading", "Changed while it was uploading (still being saved). The next sync uploads the latest version";
    KeptChangedWhileUploading => "kept_changed_while_uploading", "Kept on the device: it changed while it was uploading";
    ChangedWhileDownloading => "changed_while_downloading", "Changed on Drive while it was downloading. The next sync downloads the latest version";
    FolderNotEmpty => "folder_not_empty", "Folder not empty on the device; left in place";
    ChangedSincePlanned => "changed_since_planned", "Changed on the device after the plan was made, so it was left alone. The next sync plans it again";
}

impl From<String> for PlanReason {
    fn from(code: String) -> PlanReason {
        PlanReason::ALL
            .iter()
            .copied()
            .find(|r| r.code() == code)
            .unwrap_or(PlanReason::Other)
    }
}

impl From<PlanReason> for &'static str {
    fn from(r: PlanReason) -> &'static str {
        r.code()
    }
}

impl PlanReason {
    /// The reason a run's log line gives, by the exact text the planner wrote: the log keeps the
    /// text alone, so this also words runs from before reasons had a type.
    pub fn of_text(text: &str) -> Option<PlanReason> {
        // The one reason whose text ends with a value (the kind of Google file).
        if text.starts_with(PlanReason::GoogleFileNoFormat.text()) {
            return Some(PlanReason::GoogleFileNoFormat);
        }
        PlanReason::ALL.iter().copied().find(|r| r.text() == text)
    }

    /// The reason in words.
    pub fn words(self, lang: Lang) -> Rendered {
        say(&format!("reason.{}", self.code()), &Values::default(), lang)
    }
}

/// A reason with its words: a preview lists each reason its plan gives once, not on every item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct ReasonWords {
    pub reason: PlanReason,
    pub words: Rendered,
}

/// Something a preview or a run says beside the plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    /// The English an older client reads, and what the run's log keeps.
    pub text: String,
    /// The catalogue's entry (`note.*`), in English; [`Rendered::in_lang`] words it again.
    pub words: Rendered,
}

/// How many names a note lists.
pub const NOTE_NAMES: usize = 5;
/// How many names a note's details list, one per line. A run keeps them with its log.
pub const NOTE_DETAILS: usize = 100;

impl Note {
    pub fn new(key: &str, values: Values, text: impl Into<String>) -> Note {
        Note {
            text: text.into(),
            words: say(key, &values, Lang::En),
        }
    }

    /// A note about several items: how many there are, and the first few by name.
    pub fn about<S: AsRef<str>>(key: &str, names: &[S], text: impl Into<String>) -> Note {
        let first: Vec<&str> = names.iter().take(NOTE_NAMES).map(AsRef::as_ref).collect();
        let values = Values::default().count(names.len() as u64).file(first.join(", "));
        Note::new(key, values, text)
    }

    /// The same note with all of `names` in its details, one per line; past [`NOTE_DETAILS`] of them
    /// the last line says how many more there are.
    pub fn naming_all<S: AsRef<str>>(mut self, names: &[S]) -> Note {
        // A name can hold a line break on Drive; here it stays on its line.
        let mut lines: Vec<String> = names
            .iter()
            .take(NOTE_DETAILS)
            .map(|n| n.as_ref().replace(char::is_control, " "))
            .collect();
        if names.len() > NOTE_DETAILS {
            lines.push(and_more((names.len() - NOTE_DETAILS) as u64, Lang::En));
        }
        self.words.details = Some(lines.join("\n")).filter(|d| !d.is_empty());
        self
    }
}

const EXPORTS_REPLACED: &str = "note.google_copies_replaced";

/// What a run says about the copies of Google files, `names`, that files from Drive replaced.
pub fn exports_replaced_note(names: &[String]) -> Note {
    let note = Note::about(EXPORTS_REPLACED, names, "").naming_all(names);
    Note {
        text: note.words.text.clone(),
        ..note
    }
}

/// The words of a line [`exports_replaced_note`] left in a run's log, which keeps only the English.
pub fn logged_note(e: &crate::RunEvent, lang: Lang) -> Option<Rendered> {
    let names = e.detail.as_deref().filter(|_| e.key.is_none())?;
    let count = e.message.split(' ').next()?.replace(',', "").parse().ok()?;
    let first: Vec<&str> = names.lines().take(NOTE_NAMES).collect();
    let values = Values::default().count(count).file(first.join(", "));
    let mut words = say(EXPORTS_REPLACED, &values, Lang::En);
    if words.text != e.message {
        return None;
    }
    words.details = Some(names.to_owned());
    Some(words.in_lang(lang))
}

fn and_more(count: u64, lang: Lang) -> String {
    say("note.and_more", &Values::default().count(count), lang).text
}

/// The details of `r` for `lang`: they stay as they are, but for the line [`Note::naming_all`] ends a
/// long list with. Only a list past the limit has a line more than the limit.
pub(crate) fn details_in_lang(r: &Rendered, lang: Lang) -> Option<String> {
    let details = r.details.as_deref()?;
    if r.key.starts_with("note.")
        && details.lines().count() == NOTE_DETAILS + 1
        && let Some((names, last)) = details.rsplit_once('\n')
    {
        // Arabic writes one and two without a number.
        let number = last.chars().filter(char::is_ascii_digit).collect::<String>();
        let more = number
            .parse()
            .into_iter()
            .chain([1, 2])
            .find(|&n| [Lang::En, Lang::Ar].iter().any(|&l| and_more(n, l) == last));
        if let Some(more) = more {
            return Some(format!("{names}\n{}", and_more(more, lang)));
        }
    }
    Some(details.to_owned())
}

/// The folder starting with a dot that `key` is, or is inside, by its name: `.git` for
/// `code/.git/HEAD`. Programs keep such folders for themselves. A file's own name doesn't count.
pub fn dot_folder(key: &str, is_dir: bool) -> Option<&str> {
    let folders = if is_dir { key } else { key.rsplit_once('/')?.0 };
    folders.split('/').find(|n| n.starts_with('.'))
}

/// Puts `names` in the order a note gives them: a person's own files first, what is in a folder
/// starting with a dot last, each by name.
pub fn own_files_first(names: &mut [String], is_dir: impl Fn(&str) -> bool) {
    names.sort_by_cached_key(|n| (dot_folder(n, is_dir(n)).is_some(), n.to_lowercase(), n.clone()));
}

fn say(key: &str, values: &Values, lang: Lang) -> Rendered {
    words::render(key, values, lang, None, &[], &mut |_| {})
}

/// What a plain folder says when its Drive folder holds a `vault.json` that can't be read.
pub const PLAIN_ON_DAMAGED_VAULT: &str = "This pair's Drive folder has a vault.json that is damaged or too \
     large to read, so it may be an encrypted vault: Wasl synced nothing, so no file went up \
     unencrypted. Check the folder on Drive.";
/// What a plain folder says when its Drive folder holds a vault.
pub const PLAIN_ON_VAULT: &str = "This pair's Drive folder is an encrypted vault, but the pair isn't \
     linked to it, so Wasl synced nothing: no file went up unencrypted. Remove the pair and add it \
     again to sync through the vault.";
const NESTED: (&str, &str) = (
    "The folder ",
    " inside this pair's Drive folder is an encrypted vault, so Wasl synced nothing: no file went up \
     unencrypted. Exclude that folder from this pair (Excluded subfolders) and sync it as its own vault \
     pair.",
);
/// What a plain folder says when a folder inside it holds a vault.
pub fn plain_on_nested_vault(folder: &str) -> String {
    format!("{}{folder}{}", NESTED.0, NESTED.1)
}

/// The entry for a plain folder that stopped at a vault, from the failure's whole text. The run keeps
/// a kind and that text alone, and the sentences are the engine's own, compared from end to end, so
/// no file's name can be taken for one.
pub fn plain_vault_key(raw: &str) -> Option<&'static str> {
    let raw = raw
        .strip_prefix("Transferred data did not verify: ")
        .unwrap_or(raw);
    match raw {
        PLAIN_ON_VAULT => Some("vault.plain_folder"),
        PLAIN_ON_DAMAGED_VAULT => Some("vault.plain_folder_damaged"),
        _ if nested_vault(raw).is_some() => Some("vault.plain_folder_inside"),
        _ => None,
    }
}

/// The folder a [`plain_on_nested_vault`] sentence names.
pub fn nested_vault(raw: &str) -> Option<&str> {
    let raw = raw
        .strip_prefix("Transferred data did not verify: ")
        .unwrap_or(raw);
    raw.strip_prefix(NESTED.0)?.strip_suffix(NESTED.1)
}

/// `values` with what a failure's text names beside the folder: the vault inside it.
pub fn failure_values(values: &Values, raw: Option<&str>) -> Values {
    match raw.and_then(nested_vault) {
        Some(inside) => values.clone().other(inside),
        None => values.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_reason_has_words_in_both_languages_and_reads_back() {
        for r in PlanReason::ALL.iter().copied() {
            let key = format!("reason.{}", r.code());
            assert_eq!(key, r.words(Lang::En).key);
            assert_ne!(r.words(Lang::En).text, r.words(Lang::Ar).text, "{key}");
            assert_eq!(Some(r), PlanReason::of_text(r.text()), "{key}");
            let wire = serde_json::to_value(r).unwrap();
            assert_eq!(serde_json::json!(r.code()), wire);
            assert_eq!(r, serde_json::from_value(wire).unwrap());
        }
        assert_eq!(
            Some(PlanReason::GoogleFileNoFormat),
            PlanReason::of_text("no export format for application/vnd.google-apps.map")
        );
        assert_eq!(None, PlanReason::of_text("a reason nobody wrote"));
        assert_eq!(None, PlanReason::of_text(""));
    }

    /// A plan from a newer daemon is still read.
    #[test]
    fn a_reason_from_a_newer_wasl_is_other() {
        let r: PlanReason = serde_json::from_str("\"moon_phase\"").unwrap();
        assert_eq!(PlanReason::Other, r);
        assert_eq!("reason.other", r.words(Lang::Ar).key);
    }

    #[test]
    fn a_note_counts_all_and_names_the_first_five() {
        let names = ["a", "b", "c", "d", "e", "f"];
        let n = Note::about("note.same_name_on_drive", &names, "old");
        assert_eq!("old", n.text);
        assert_eq!(Some(6), n.words.values.count);
        assert_eq!(Some("a, b, c, d, e"), n.words.values.file.as_deref());
        assert!(n.words.text.starts_with("6 items on Drive"), "{}", n.words.text);
        let ar = n.words.in_lang(Lang::Ar);
        assert!(ar.text.contains("6 عناصر"), "{}", ar.text);
        assert!(ar.text.ends_with("a, b, c, d, e"), "{}", ar.text);
        assert_eq!(None, n.words.details);
    }

    #[test]
    fn a_note_names_all_in_its_details_up_to_a_limit() {
        let names = |n: usize| (1..=n).map(|i| format!("f{i}")).collect::<Vec<_>>();
        let note = |n: usize| {
            let names = names(n);
            Note::about("note.same_name_on_drive", &names, "old").naming_all(&names)
        };
        assert_eq!(Some("f1\nf2"), note(2).words.details.as_deref());
        let full = note(NOTE_DETAILS).words;
        assert_eq!(Some(names(NOTE_DETAILS).join("\n")), full.details);
        assert_eq!(full.details, full.in_lang(Lang::Ar).details);

        let long = note(NOTE_DETAILS + 12).words;
        let listed = names(NOTE_DETAILS).join("\n");
        assert_eq!(Some(format!("{listed}\nand 12 more")), long.details);
        let ar = long.in_lang(Lang::Ar);
        assert_eq!(Some(format!("{listed}\nو12 عنصرًا آخر")), ar.details);
        assert_eq!(long, ar.in_lang(Lang::En));
        for more in [1, 2, 3] {
            let long = note(NOTE_DETAILS + more).words;
            assert!(
                long.details
                    .as_deref()
                    .unwrap()
                    .ends_with(&format!("\nand {more} more"))
            );
            assert_eq!(long, long.in_lang(Lang::Ar).in_lang(Lang::En));
        }

        let odd = Note::about("note.same_name_on_drive", &["a\nb"], "old").naming_all(&["a\nb"]);
        assert_eq!(Some("a b"), odd.words.details.as_deref(), "one name, one line");
    }

    #[test]
    fn a_note_gives_a_persons_own_files_first() {
        let mut names = [
            ".git/HEAD",
            "b.txt",
            ".env",
            "code/.idea/a.xml",
            "A.txt",
            "src/.git",
        ]
        .map(String::from);
        own_files_first(&mut names, |n| n == "src/.git");
        assert_eq!(
            [
                ".env",
                "A.txt",
                "b.txt",
                ".git/HEAD",
                "code/.idea/a.xml",
                "src/.git"
            ],
            names.each_ref().map(String::as_str)
        );
        assert_eq!(Some(".git"), dot_folder("code/.git/refs/head", false));
        assert_eq!(None, dot_folder("code/.gitignore", false));
    }

    /// The log keeps the English line alone, with its count written "1,234".
    #[test]
    fn a_logged_note_is_said_again_in_arabic_however_many_files_it_counts() {
        for n in [1, 2, 7, 999, 1_000, 1_234_567] {
            let names: Vec<String> = (0..n.min(200)).map(|i| format!("G{i}.docx")).collect();
            let mut note = exports_replaced_note(&names);
            // The names past the first hundred are only counted.
            let first = names[..names.len().min(NOTE_NAMES)].join(", ");
            let values = Values::default().count(n).file(first);
            note.text = say(EXPORTS_REPLACED, &values, Lang::En).text;
            let line = crate::RunEvent {
                at: 0,
                level: crate::EventLevel::Info,
                action: "INFO".into(),
                key: None,
                message: note.text,
                detail: note.words.details,
                bytes: 0,
                words: None,
                from_device: None,
                moved_from: None,
            };
            let said = logged_note(&line, Lang::Ar).unwrap_or_else(|| panic!("no words for {n}"));
            assert_eq!(say(EXPORTS_REPLACED, &values, Lang::Ar).text, said.text);
        }
    }
}
