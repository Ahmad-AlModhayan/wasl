//! Asking whether a folder is one Syncthing kept in step, and what its rules become.

use crate::error::Result;
use std::io::Read;
use wasl_fs::LocalFs;
use wasl_ignore::syncthing::{Problem, ReadError, Reason, STFOLDER, STIGNORE, System, import};
use wasl_proto::syncthing::{SyncthingFolder, SyncthingRuleProblem, SyncthingRuleReason};
use wasl_proto::words::{self, Lang, Values};

/// Largest rule file read, as for `.waslignore`.
const MAX_FILE: u64 = 1 << 20;

/// Reads the folder's `.stignore`, with the reasons in `lang`. Nothing in the folder is changed.
pub fn syncthing_folder(fs: &dyn LocalFs, lang: Lang) -> Result<SyncthingFolder> {
    let text = read_text(fs, STIGNORE);
    // The folder itself must be there: one that can't be read isn't "not Syncthing's".
    let names: Vec<String> = fs.list("")?.into_iter().map(|e| e.name).collect();
    let has = |name: &str| names.iter().any(|n| n == name);
    let is_syncthing = has(STFOLDER) || text != Err(ReadError::Missing);
    if !is_syncthing {
        return Ok(SyncthingFolder::default());
    }
    let out = import(System::here(), &mut |rel| read_text(fs, rel));
    Ok(SyncthingFolder {
        is_syncthing,
        rules: out.rules,
        problems: out.problems.into_iter().map(|p| worded(p, lang)).collect(),
    })
}

fn read_text(fs: &dyn LocalFs, rel: &str) -> std::result::Result<String, ReadError> {
    match fs.stat(rel) {
        Ok(Some(e)) if !e.is_dir => {}
        // A link isn't followed: `stat` shows none, and opening it is refused as invalid input. Any
        // other failure to open what isn't there is a file that isn't there (Android has its own).
        Ok(None) => {
            return Err(match fs.open_read(rel) {
                Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => ReadError::Unreadable,
                _ => ReadError::Missing,
            });
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(ReadError::Missing),
        _ => return Err(ReadError::Unreadable),
    }
    let mut bytes = Vec::new();
    fs.open_read(rel)
        .and_then(|r| r.take(MAX_FILE + 1).read_to_end(&mut bytes))
        .map_err(|_| ReadError::Unreadable)?;
    if bytes.len() as u64 > MAX_FILE {
        return Err(ReadError::Unreadable);
    }
    String::from_utf8(bytes).map_err(|_| ReadError::Unreadable)
}

fn worded(p: Problem, lang: Lang) -> SyncthingRuleProblem {
    use SyncthingRuleReason as R;
    let reason = match p.reason {
        Reason::BadPattern => R::BadPattern,
        Reason::IncludeMissing => R::IncludeMissing,
        Reason::IncludeOutside => R::IncludeOutside,
        Reason::IncludeTwice => R::IncludeTwice,
        Reason::Unreadable => R::Unreadable,
        Reason::BadEscape => R::BadEscape,
        Reason::TooMany => R::TooMany,
        Reason::KeepsIgnored => R::KeepsIgnored,
    };
    SyncthingRuleProblem {
        words: words::render(reason.key(), &Values::default(), lang, None, &[], &mut |_| {}),
        carried: p.reason.carried(),
        file: p.file,
        line: p.line as u32,
        text: p.text,
        reason,
    }
}
