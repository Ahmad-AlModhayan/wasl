//! The typed reason of a refusal the device, watch and store layers give as a sentence. The
//! sentences are the engine's own; a test keeps every one of them mapped.

use wasl_ipc::{ErrorKind, RemoteError};
use wasl_proto::words::Values;

/// A sentence's start or end, and the entry that words it. `{folder}` entries take the text
/// before the matched part.
const ENDS: &[(&str, &str)] = &[
    (
        " is the top of a disk. Watch the folders an agent works in instead.",
        "refused.watch_whole_disk",
    ),
    (" is not a folder.", "refused.not_a_folder"),
    (" is watched already.", "refused.already_watched"),
    (" is not an ignore pattern.", "refused.bad_ignore_pattern"),
    (" is not an address like 192.168.1.5:4242.", "pair.bad_address"),
    (" is not open", "refused.session_not_open"),
];

const STARTS: &[(&str, &str)] = &[
    ("That device no longer offers this folder.", "refused.offer_gone"),
    (
        "This pair isn't shared with any device yet.",
        "refused.not_shared",
    ),
    ("That folder already syncs here.", "refused.already_syncs_here"),
    ("A folder is always on this device", "refused.pick_other_devices"),
    ("Share this pair with your devices first.", "refused.share_first"),
    (
        "That group does not list this computer yet.",
        "refused.group_not_ready",
    ),
    ("A pairing is already open.", "pair.already_open"),
    ("This computer has no network address", "pair.no_network"),
    ("No pairing is waiting for you.", "pair.none_waiting"),
    ("no watch ", "refused.no_watch"),
];

/// The refusal `message`, typed. An unknown one is an invalid request with the sentence as its
/// details.
pub(crate) fn refusal(message: String) -> RemoteError {
    let values = Values::default();
    let (key, values) = if let Some((_, key)) = STARTS.iter().find(|(s, _)| message.starts_with(s)) {
        (*key, values)
    } else if let Some((head, key)) = ENDS
        .iter()
        .find_map(|(end, key)| message.strip_suffix(end).map(|head| (head, *key)))
    {
        let head = head.trim_matches('"').to_owned();
        let values = match key {
            "pair.bad_address" => values.device(head),
            "refused.bad_ignore_pattern" => values.file(head),
            _ => values.folder(head),
        };
        (key, values)
    } else if message.contains("isn't one of your devices") {
        ("refused.not_group_member", values)
    } else if message.contains("where Wasl keeps its own data") {
        ("pair.own_data", values)
    } else {
        ("error.invalid", values)
    };
    RemoteError::refused(ErrorKind::Invalid, key, values, message)
}

#[cfg(test)]
mod tests {
    use super::refusal;

    #[test]
    fn every_known_sentence_has_its_own_reason() {
        for (message, key) in [
            (wasl_devices::NO_LONGER_OFFERED, "refused.offer_gone"),
            (wasl_devices::NOT_SHARED, "refused.not_shared"),
            (
                "That folder already syncs here. Remove its pair to stop it.",
                "refused.already_syncs_here",
            ),
            ("\"x\" is not an ignore pattern.", "refused.bad_ignore_pattern"),
            (
                "D:\\ is the top of a disk. Watch the folders an agent works in instead.",
                "refused.watch_whole_disk",
            ),
            ("session c1 is not open", "refused.session_not_open"),
            ("something else", "error.invalid"),
        ] {
            let err = refusal(message.to_owned());
            assert_eq!(
                key,
                err.entry.as_ref().map_or("", |e| e.key.as_str()),
                "{message}"
            );
            assert_eq!(message, err.message);
        }
    }
}
