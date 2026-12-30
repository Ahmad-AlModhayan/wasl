//! What the screens show about devices and pairing (sent over the daemon's protocol and the
//! phone's bindings).

use crate::words::{self, Lang, Rendered, Values};
use serde::{Deserialize, Serialize};

/// Where a pairing stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum PairingStage {
    Idle,
    /// The code is open (inviter) or the other device is being reached (joiner).
    Waiting,
    /// Both devices proved the code: show the words and ask.
    Confirm,
    Paired,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct PairingStatus {
    pub stage: PairingStage,
    /// This computer made the code.
    pub inviting: bool,
    /// The code to show as a QR (inviter, while waiting).
    pub code: Option<String>,
    /// The same invitation as the 8 characters a person can type (`XXXX-XXXX`), shown beside the
    /// QR (inviter, while waiting).
    #[serde(default)]
    pub short_code: Option<String>,
    /// Unix seconds.
    pub expires_at: Option<u64>,
    /// The four words both screens must show.
    pub words: Vec<String>,
    pub peer_name: Option<String>,
    /// The other device's ID (`WASL-XXXX-…`), known from its first message: the inviter shows it
    /// beside the words, so the person can tell which device is asking (security review 2026-10).
    #[serde(default)]
    pub peer_id: Option<String>,
    /// The person here already confirmed; waiting for the other device.
    pub confirmed_here: bool,
    /// Why a pairing failed in plain English; for screens that keep no wording of their own it is
    /// worded in the catalogue (`failure`).
    pub message: Option<String>,
    /// The catalogue key of the failure (`pair.wrong_code`, `pair.code_expired`,
    /// `pair.device_removed`, ...), set with `message` when the stage is `Failed`. Scripts and
    /// agents read this, not the sentence.
    #[serde(default)]
    pub failure: Option<String>,
    /// How the other device is to reach this one, as chosen when the code was made (inviter).
    #[serde(default)]
    pub find_by: crate::FindBy,
}

/// What a device is, for the icon and the word beside its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum DeviceKind {
    Desktop,
    Laptop,
    Phone,
}

impl DeviceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            DeviceKind::Desktop => "desktop",
            DeviceKind::Laptop => "laptop",
            DeviceKind::Phone => "phone",
        }
    }

    /// The kind named `s`; `None` for one this version doesn't know.
    pub fn parse(s: &str) -> Option<DeviceKind> {
        [DeviceKind::Desktop, DeviceKind::Laptop, DeviceKind::Phone]
            .into_iter()
            .find(|k| k.as_str() == s)
    }
}

/// One device of the group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "DeviceInfoWire", into = "DeviceInfoWire")]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct DeviceInfo {
    /// `WASL-XXXX-…`.
    pub id: String,
    pub name: String,
    pub this_device: bool,
    pub connected: bool,
    /// How the connection reached it, while connected (FR-B7).
    pub path: Option<LinkPath>,
    /// Unix seconds.
    pub added_at: u64,
    /// The device that added it (`WASL-…`); `None` for the device that started the group.
    pub added_by: Option<String>,
    /// Known on this device (docs/INTRODUCTIONS.md §3.1). A member another device added is new
    /// until its person keeps it here; until then it gets no folder from this device. Absent from
    /// an older daemon, which knows every member.
    pub known: bool,
    /// `None` until the device has said, as one on an earlier version never does.
    #[cfg_attr(feature = "ffi", uniffi(default = None))]
    pub kind: Option<DeviceKind>,
}

/// [`DeviceInfo`] as JSON. The clients of earlier releases don't know [`LinkPath::Private`] and
/// would refuse the whole answer, so it travels as `"path": "direct"` with
/// `"private_network": true` beside it.
#[derive(Serialize, Deserialize)]
struct DeviceInfoWire {
    id: String,
    name: String,
    this_device: bool,
    connected: bool,
    path: Option<LinkPath>,
    #[serde(default)]
    private_network: bool,
    added_at: u64,
    #[serde(default)]
    added_by: Option<String>,
    #[serde(default = "yes")]
    known: bool,
    /// Text, so a kind a later version adds reads as not known here instead of failing the answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kind: Option<String>,
}

impl From<DeviceInfo> for DeviceInfoWire {
    fn from(d: DeviceInfo) -> Self {
        let private_network = d.path == Some(LinkPath::Private);
        Self {
            id: d.id,
            name: d.name,
            this_device: d.this_device,
            connected: d.connected,
            path: if private_network {
                Some(LinkPath::Direct)
            } else {
                d.path
            },
            private_network,
            added_at: d.added_at,
            added_by: d.added_by,
            known: d.known,
            kind: d.kind.map(|k| k.as_str().to_owned()),
        }
    }
}

impl From<DeviceInfoWire> for DeviceInfo {
    fn from(w: DeviceInfoWire) -> Self {
        Self {
            id: w.id,
            name: w.name,
            this_device: w.this_device,
            connected: w.connected,
            path: if w.private_network {
                Some(LinkPath::Private)
            } else {
                w.path
            },
            added_at: w.added_at,
            added_by: w.added_by,
            known: w.known,
            kind: w.kind.as_deref().and_then(DeviceKind::parse),
        }
    }
}

fn yes() -> bool {
    true
}

/// Where an offer stands on this device (docs/INTRODUCTIONS.md §3.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum OfferStatus {
    /// Not answered yet: show it.
    New,
    /// Hidden here.
    Declined,
    /// A pair here syncs it.
    Accepted,
}

/// A folder another device offers this one (Introductions, 2026-10). Data to show, never a
/// command: accepting it is the person's choice, with the usual first-sync preview.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct OfferInfo {
    /// The share ID (hex): what the pair made on accepting it syncs.
    pub share: String,
    /// The device offering it (`WASL-…`), as the connection authenticated it.
    pub from_device: String,
    /// That device's name in the group.
    pub from_name: String,
    /// The folder's name there (cleaned: no control or bidi characters, at most 128 bytes).
    pub name: String,
    /// Files and bytes there (informational).
    pub files: u64,
    pub bytes: u64,
    /// When this device first saw it, Unix ms.
    pub first_seen: i64,
    pub status: OfferStatus,
    /// Whether that device also syncs the folder with Google Drive (words: `offer.also_with_drive`).
    /// A device with no Google account can take it all the same, to sync with devices only. False
    /// too when the device is on an earlier version, which doesn't say.
    #[serde(default)]
    #[cfg_attr(feature = "ffi", uniffi(default = false))]
    pub with_drive: bool,
}

/// Who a shared pair is served to (docs/INTRODUCTIONS.md §3.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct PairSharing {
    /// The share ID (hex), as share codes show it.
    pub share: String,
    /// Every member known on this device ("All my devices").
    pub all_devices: bool,
    /// The devices it is shared with by name (`WASL-…`); each is offered the pair.
    pub devices: Vec<String>,
    /// The name of the device that keeps the Drive copy, for a pair that syncs only with devices
    /// here and was accepted from one that also syncs it with Drive (words: `folder.drive_kept_by`).
    /// `None` when there is nothing to say.
    #[serde(default)]
    #[cfg_attr(feature = "ffi", uniffi(default = None))]
    pub drive_kept_by: Option<String>,
}

/// How a connection to a device was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum LinkPath {
    /// On the same local network.
    Lan,
    /// Over the private network this device and the other one share (Tailscale). A pair kept to
    /// the home network syncs over it.
    Private,
    /// Straight to a public, IPv6 or mapped address (or a typed one).
    Direct,
    /// Through a hole punched in both routers.
    Punched,
}

/// Longest device name, in characters.
pub const MAX_DEVICE_NAME_CHARS: usize = 64;
/// Longest device name, in bytes: what the group holds (docs/DEVICE_SYNC.md §3).
pub const MAX_DEVICE_NAME_BYTES: usize = 128;
/// The name of a device whose system gives none.
pub const UNNAMED_DEVICE: &str = "Wasl device";

/// This device's own name, known with device sync on or off.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct DeviceName {
    pub name: String,
    /// The person chose it; false while it is the name the system gives this device.
    pub chosen: bool,
}

/// Why a typed device name is not taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameRefused {
    /// Nothing in it that can be seen.
    Empty,
    TooLong,
}

impl NameRefused {
    /// Its entry in the error catalogue.
    pub fn key(self) -> &'static str {
        match self {
            NameRefused::Empty => "refused.device_name_empty",
            NameRefused::TooLong => "refused.device_name_long",
        }
    }
}

/// `name` without control characters, bidi controls (they could make a name read as another) and
/// the spaces around it. `None` when nothing in it can be seen.
fn visible_name(name: &str) -> Option<String> {
    let bidi = |c| matches!(c, '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}');
    let name: String = name.chars().filter(|c| !c.is_control() && !bidi(*c)).collect();
    let name = name.trim();
    // Joiners and selectors stay inside a name (emoji, Arabic); alone, they and the blank
    // letters and symbols show nothing.
    let unseen = |c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '\u{00AD}' | '\u{034F}' | '\u{115F}' | '\u{1160}' | '\u{17B4}' | '\u{17B5}'
                    | '\u{180B}'..='\u{180F}' | '\u{200B}'..='\u{200D}' | '\u{2060}'..='\u{2064}'
                    | '\u{2800}' | '\u{3164}' | '\u{FE00}'..='\u{FE0F}' | '\u{FEFF}' | '\u{FFA0}'
                    | '\u{E0000}'..='\u{E0FFF}'
            )
    };
    (!name.chars().all(unseen)).then(|| name.to_owned())
}

/// A name a person typed for this device, as it is kept.
pub fn typed_name(typed: &str) -> Result<String, NameRefused> {
    let name = visible_name(typed).ok_or(NameRefused::Empty)?;
    if name.chars().count() > MAX_DEVICE_NAME_CHARS || name.len() > MAX_DEVICE_NAME_BYTES {
        return Err(NameRefused::TooLong);
    }
    Ok(name)
}

/// A name nobody can be asked to change (the system's, or one another device sent), cut to fit.
pub fn fit_name(name: &str) -> Option<String> {
    let mut out = String::new();
    for c in visible_name(name)?.chars().take(MAX_DEVICE_NAME_CHARS) {
        if out.len() + c.len_utf8() > MAX_DEVICE_NAME_BYTES {
            break;
        }
        out.push(c);
    }
    visible_name(&out)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct DevicesInfo {
    /// Device sync runs in this daemon.
    pub enabled: bool,
    /// Where other devices reach this one.
    pub listen: Option<String>,
    pub devices: Vec<DeviceInfo>,
}

/// The UDP port this device listens on for its other devices.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct DevicePort {
    /// The port it listens on now.
    pub listening: u16,
    /// The port it uses from the next start: the one the person chose, or the usual one.
    pub chosen: u16,
    /// The port used when the person chose none.
    pub default_port: u16,
    /// The port it wanted was in use when it started, so it listens on a free one until its next
    /// start. False again once the person chooses that one.
    pub taken: bool,
    /// `chosen` changed after this start and takes effect at the next one.
    pub restart_needed: bool,
    /// What to tell the person while `taken` (`device.port_taken`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub words: Option<Rendered>,
}

impl DevicePort {
    pub fn new(
        listening: u16,
        chosen: u16,
        default_port: u16,
        taken: bool,
        restart_needed: bool,
        lang: Lang,
    ) -> Self {
        let words = taken.then(|| {
            let none = Values::default();
            words::render("device.port_taken", &none, lang, None, &[], &mut |_| {})
        });
        DevicePort {
            listening,
            chosen,
            default_port,
            taken,
            restart_needed,
            words,
        }
    }
}

/// Which side of a refused device connection has to update Wasl: the two share no protocol
/// version (wasl#34), so one of them is too old for the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum UpdateSide {
    /// This device speaks only versions older than the other device's.
    This,
    /// The other device speaks only versions older than this device's.
    Peer,
}

impl UpdateSide {
    /// The catalogue entry that words it.
    pub fn key(self) -> &'static str {
        match self {
            UpdateSide::This => "device.this_needs_update",
            UpdateSide::Peer => "device.peer_needs_update",
        }
    }
}

/// A device that couldn't be connected because one of the two needs an update: a typed reason
/// the apps and agents read, with the words for a person beside it (docs/STATUS_WORDS.md,
/// `device.this_needs_update` and `device.peer_needs_update`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct DeviceNeedsUpdate {
    /// Who is behind.
    pub behind: UpdateSide,
    /// The other device's ID (`WASL-XXXX-…`).
    pub device: String,
    /// Its name in the group, where this device has it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The words, in the language asked for (English until [`DeviceNeedsUpdate::in_lang`]): the
    /// key is stable and the device is in its values, so a script never parses the sentence.
    pub words: Rendered,
}

impl DeviceNeedsUpdate {
    /// The refusal for `device` (named `name` when known), worded in `lang`. The words name the
    /// device by its name, or by its ID when this device has no name for it.
    pub fn new(behind: UpdateSide, device: impl Into<String>, name: Option<String>, lang: Lang) -> Self {
        let device = device.into();
        let shown = name.clone().unwrap_or_else(|| device.clone());
        let words = words::render(
            behind.key(),
            &Values::default().device(shown),
            lang,
            None,
            &[],
            &mut |_| {},
        );
        DeviceNeedsUpdate {
            behind,
            device,
            name,
            words,
        }
    }

    /// The same refusal in another language: its side, device and name stay.
    pub fn in_lang(&self, lang: Lang) -> Self {
        DeviceNeedsUpdate {
            words: self.words.in_lang(lang),
            ..self.clone()
        }
    }
}

/// Which of the two devices was reset, seen from this one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum ResetSide {
    /// This device: it has a new key, and the other one knows only its old one.
    This,
    /// The other device: a device with another key answered at an address saved for it.
    Peer,
}

impl ResetSide {
    /// The catalogue entry that words it.
    pub fn key(self) -> &'static str {
        match self {
            ResetSide::This => "device.this_was_reset",
            ResetSide::Peer => "device.peer_was_reset",
        }
    }
}

/// A device that couldn't be connected because one of the two was reset and has a new key: the
/// key was refused, and this names the likely reason (docs/STATUS_WORDS.md,
/// `device.this_was_reset` and `device.peer_was_reset`). It is read from the addresses saved for
/// the device, so another device that took that address reads the same: an app offers to
/// remove the old entry and asks first, and never removes or trusts anything by this alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct DeviceWasReset {
    /// Who was reset.
    pub side: ResetSide,
    /// The other device's ID as it was known here (`WASL-XXXX-…`). For [`ResetSide::Peer`] this is
    /// the old entry, still in the group, that an app can offer to remove; for
    /// [`ResetSide::This`] this device's list no longer has it.
    pub device: String,
    /// Its name.
    pub name: String,
    /// The words, in the language asked for (English until [`DeviceWasReset::in_lang`]).
    pub words: Rendered,
}

impl DeviceWasReset {
    pub fn new(side: ResetSide, device: impl Into<String>, name: impl Into<String>, lang: Lang) -> Self {
        let name = name.into();
        let values = Values::default().device(&name);
        DeviceWasReset {
            side,
            device: device.into(),
            words: words::render(side.key(), &values, lang, None, &[], &mut |_| {}),
            name,
        }
    }

    /// The same reason in another language: its side, device and name stay.
    pub fn in_lang(&self, lang: Lang) -> Self {
        DeviceWasReset {
            words: self.words.in_lang(lang),
            ..self.clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "WASL-AAAA-BBBB-CCCC-DDDD-EEEE-FFFF-GGGG";

    #[test]
    fn a_device_that_is_behind_is_worded_with_its_name_and_a_fix_for_this_device_only() {
        let this = DeviceNeedsUpdate::new(UpdateSide::This, ID, Some("Pixel".into()), Lang::En);
        assert_eq!("device.this_needs_update", this.words.key);
        assert_eq!(
            "This device needs an update to sync with Pixel. Update Wasl on this device.",
            this.words.text
        );
        assert_eq!(Some(crate::words::Fix::UpdateWasl), this.words.fix);
        assert_eq!(Some("Pixel".into()), this.words.values.device);

        let peer = DeviceNeedsUpdate::new(UpdateSide::Peer, ID, Some("Pixel".into()), Lang::En);
        assert_eq!("device.peer_needs_update", peer.words.key);
        assert_eq!(
            "Pixel needs an update to sync with this device. Update Wasl on Pixel.",
            peer.words.text
        );
        assert_eq!(None, peer.words.fix, "the update happens on the other device");
        assert_eq!((ID, Some("Pixel".to_owned())), (peer.device.as_str(), peer.name));
    }

    #[test]
    fn a_device_with_no_name_here_is_worded_by_its_id() {
        let n = DeviceNeedsUpdate::new(UpdateSide::Peer, ID, None, Lang::En);
        assert!(n.words.text.starts_with(ID), "{}", n.words.text);
        assert_eq!(Some(ID.to_owned()), n.words.values.device);
    }

    #[test]
    fn the_same_refusal_is_worded_in_arabic_with_the_same_key_and_values() {
        let en = DeviceNeedsUpdate::new(UpdateSide::This, ID, Some("Pixel".into()), Lang::En);
        let ar = en.in_lang(Lang::Ar);
        assert_eq!(
            "يحتاج هذا الجهاز إلى تحديث للمزامنة مع Pixel. حدّث وصل على هذا الجهاز.",
            ar.words.text
        );
        assert_eq!(
            (en.behind, &en.device, &en.words.key, &en.words.values),
            (ar.behind, &ar.device, &ar.words.key, &ar.words.values)
        );
    }

    #[test]
    fn a_reset_is_worded_by_the_side_it_happened_on_in_both_languages() {
        let peer = DeviceWasReset::new(ResetSide::Peer, ID, "Pixel", Lang::En);
        assert_eq!(
            ("device.peer_was_reset", "Pixel was reset. Add it again."),
            (peer.words.key.as_str(), peer.words.text.as_str())
        );
        let this = DeviceWasReset::new(ResetSide::This, ID, "Pixel", Lang::En);
        assert_eq!(
            (
                "device.this_was_reset",
                "This device was reset. Add it to your devices again."
            ),
            (this.words.key.as_str(), this.words.text.as_str())
        );
        let ar = peer.in_lang(Lang::Ar);
        assert_eq!("أُعيد ضبط Pixel. أضِفه من جديد.", ar.words.text);
        assert_eq!(
            (ID, "Pixel", None),
            (ar.device.as_str(), ar.name.as_str(), ar.words.fix)
        );
    }

    #[test]
    fn a_tailscale_path_reads_as_direct_to_an_earlier_client() {
        let info = DeviceInfo {
            id: "WASL-A".into(),
            name: "Desktop".into(),
            this_device: false,
            connected: true,
            path: Some(LinkPath::Private),
            added_at: 1,
            added_by: None,
            known: true,
            kind: Some(DeviceKind::Laptop),
        };
        let json = serde_json::to_value(&info).unwrap();
        assert_eq!("laptop", json["kind"]);
        assert_eq!("direct", json["path"]);
        assert_eq!(true, json["private_network"]);
        assert_eq!(info, serde_json::from_value(json).unwrap());
        // And an earlier daemon's answer still reads.
        let old = r#"{"id":"WASL-A","name":"Desktop","this_device":false,"connected":true,"path":"lan","added_at":1}"#;
        let old: DeviceInfo = serde_json::from_str(old).unwrap();
        assert_eq!((Some(LinkPath::Lan), true, None), (old.path, old.known, old.kind));
        // So does a later one's, with a kind this version has no word for.
        let mut later = serde_json::to_value(&info).unwrap();
        later["kind"] = "watch".into();
        assert_eq!(None, serde_json::from_value::<DeviceInfo>(later).unwrap().kind);
    }
}

#[cfg(test)]
mod name_tests {
    use super::{NameRefused, fit_name, typed_name};

    #[test]
    fn a_typed_name_is_trimmed_and_keeps_arabic_and_emoji() {
        assert_eq!(Ok("حاسوب المكتب".into()), typed_name("  حاسوب المكتب \n"));
        assert_eq!(Ok("👩‍💻 Desk".into()), typed_name("👩‍💻 Desk"));
        assert_eq!(Ok("evil.exe".into()), typed_name("\u{202E}evil.exe\u{7}"));
    }

    #[test]
    fn a_name_with_nothing_to_see_is_refused() {
        for typed in ["", "   ", "\u{200F}\n", "\u{200D}\u{200B} \u{FEFF}"] {
            assert_eq!(Err(NameRefused::Empty), typed_name(typed), "{typed:?}");
        }
    }

    #[test]
    fn blank_looking_characters_alone_are_not_a_name() {
        for typed in [
            "\u{3164}",
            "\u{2800}",
            "\u{00AD}\u{034F}",
            "\u{180E}",
            "\u{FE0F}",
            "\u{FFA0}",
            "\u{E0041}",
        ] {
            assert_eq!(Err(NameRefused::Empty), typed_name(typed), "{typed:?}");
        }
        assert_eq!(Ok("❤\u{FE0F}".into()), typed_name("❤\u{FE0F}"));
    }

    #[test]
    fn a_name_is_bounded_in_characters_and_in_bytes() {
        assert!(typed_name(&"x".repeat(64)).is_ok());
        assert!(typed_name(&"م".repeat(64)).is_ok());
        assert_eq!(Err(NameRefused::TooLong), typed_name(&"x".repeat(65)));
        // 33 four-byte characters pass the 64 characters and not the group's 128 bytes.
        assert_eq!(Err(NameRefused::TooLong), typed_name(&"🎵".repeat(33)));
    }

    #[test]
    fn a_name_nobody_typed_is_cut_to_fit() {
        assert_eq!(Some("🎵".repeat(32)), fit_name(&"🎵".repeat(40)));
        assert_eq!(Some("x".repeat(64)), fit_name(&"x".repeat(100)));
        assert_eq!(None, fit_name(" \u{200F} "));
    }
}
