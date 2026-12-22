//! The folders offered when a synced folder is added: the person's own, where this computer keeps
//! them (a moved `Documents` is found where it is now).

use std::path::PathBuf;
use wasl_ipc::{SuggestedFolder, SuggestedKind};
use wasl_store::Pair;

/// This computer's own folders for the person, in the order they are offered.
pub fn user_folders() -> Vec<(SuggestedKind, PathBuf)> {
    use SuggestedKind::{Desktop, Documents, Downloads, Music, Pictures, Videos};
    [
        (Documents, dirs::document_dir()),
        (Pictures, dirs::picture_dir()),
        (Desktop, dirs::desktop_dir()),
        (Music, dirs::audio_dir()),
        (Videos, dirs::video_dir()),
        (Downloads, dirs::download_dir()),
    ]
    .into_iter()
    .filter_map(|(kind, path)| Some((kind, path?)))
    .collect()
}

/// Those of `candidates` that exist and a new pair could take now: the same rules that would
/// refuse it on creation (a folder another pair syncs, or around Wasl's own data).
pub(crate) fn folders(
    pairs: &wasl_pairs::Pairs,
    candidates: &[(SuggestedKind, PathBuf)],
) -> Vec<SuggestedFolder> {
    candidates
        .iter()
        .filter(|(_, path)| path.is_dir())
        .filter_map(|(kind, path)| {
            let (path, name) = (path.to_str()?, path.file_name()?.to_str()?);
            // Only the folder is being asked about: a devices-only pair needs nothing else to pass.
            // An id no client gives a pair: the rules skip the pair of the same id.
            let mut pair = Pair::new("\u{1}suggested", name, path);
            pair.route = wasl_core::Route::Devices;
            pairs.check(&pair).ok()?;
            Some(SuggestedFolder {
                kind: *kind,
                path: path.to_owned(),
                name: name.to_owned(),
            })
        })
        .collect()
}
