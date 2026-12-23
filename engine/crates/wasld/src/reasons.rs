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
    (
        " is still working; end the session first",
        "refused.session_working",
    ),
    (
        " works in a watched folder, not a pair",
        "refused.session_not_pair",
    ),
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
    ("A device is already being added.", "pair.already_open"),
    ("This computer has no network address", "pair.no_network"),
    ("No device is waiting to be added.", "pair.none_waiting"),
    ("no watch ", "refused.no_watch"),
    ("Choose a port from ", "refused.bad_port"),
    ("This folder isn't shared yet.", "refused.share_first"),
    (
        "Another pair here already syncs this folder.",
        "refused.share_in_use",
    ),
    (
        "This pair is already shared with other devices.",
        "refused.already_shared",
    ),
    ("agent name ", "refused.bad_agent_name"),
    (
        "agent changes are not set up on this device",
        "refused.agent_changes_unavailable",
    ),
    (
        "agent undo is not set up on this device",
        "refused.agent_changes_unavailable",
    ),
    ("this changeset was already decided", "refused.already_decided"),
];

const CONTAINS: &[(&str, &str)] = &[
    ("isn't one of your devices", "refused.not_group_member"),
    (" is already working in ", "refused.agent_already_working"),
];

/// The entry and values that word `message`, when it is a sentence this knows.
fn reason(message: &str) -> Option<(&'static str, Values)> {
    let values = Values::default();
    if let Some((_, key)) = STARTS.iter().find(|(s, _)| message.starts_with(s)) {
        return Some((key, values));
    }
    if let Some((folder, rest)) = message.split_once(" is in or around ") {
        if let Some(other) = rest.strip_suffix(", which is watched already. Unwatch it first.") {
            return Some(("refused.watch_overlaps", values.folder(folder).other(other)));
        }
        if rest.contains("where Wasl keeps its own data") {
            return Some(("pair.own_data", values.folder(folder)));
        }
    }
    if let Some((head, key)) = ENDS
        .iter()
        .find_map(|(end, key)| message.strip_suffix(end).map(|head| (head, *key)))
    {
        let head = head.trim_matches('"').to_owned();
        let values = match key {
            "pair.bad_address" => values.device(head),
            "refused.bad_ignore_pattern" => values.file(head),
            "refused.watch_whole_disk" | "refused.not_a_folder" | "refused.already_watched" => {
                values.folder(head)
            }
            _ => values,
        };
        return Some((key, values));
    }
    CONTAINS
        .iter()
        .find(|(part, _)| message.contains(part))
        .map(|(_, key)| (*key, values))
}

/// A request refused as invalid with the sentence `message`, typed. An unknown one keeps the
/// sentence as its details.
pub(crate) fn refusal(message: String) -> RemoteError {
    let (key, values) = reason(&message).unwrap_or(("error.invalid", Values::default()));
    RemoteError::refused(ErrorKind::Invalid, key, values, message)
}

/// A failure of `kind` with the sentence `message`, typed when the sentence is known. `inner` is
/// the sentence without what the error type adds around it.
pub(crate) fn typed(kind: ErrorKind, inner: &str, message: String) -> RemoteError {
    match reason(inner) {
        Some((key, values)) => RemoteError::refused(kind, key, values, message),
        None => RemoteError::new(kind, message),
    }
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
                "A device is already being added. Finish or cancel that first.",
                "pair.already_open",
            ),
            ("No device is waiting to be added.", "pair.none_waiting"),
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
            ("Choose a port from 1024 to 65535.", "refused.bad_port"),
            (
                "D:\\a is in or around D:\\a\\b, which is watched already. Unwatch it first.",
                "refused.watch_overlaps",
            ),
            (
                "c1 is still working; end the session first",
                "refused.session_working",
            ),
            (
                "this changeset was already decided (kept)",
                "refused.already_decided",
            ),
            (
                "x is already working in \"/\" of this pair (changeset c). End that session first.",
                "refused.agent_already_working",
            ),
            (
                "This folder isn't shared yet. Share it first, then choose its devices.",
                "refused.share_first",
            ),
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
