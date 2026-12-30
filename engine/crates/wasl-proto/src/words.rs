//! The catalogue of status and error words (ADR-0003, `docs/STATUS_WORDS.md`).
//!
//! Every sentence Wasl shows about a status or an error lives here, in English and Arabic. An entry
//! has a stable key (the part scripts and agents read), the words with plural forms, the typed values
//! its words take, one suggested fix as a typed action, and a translator's note. [`render`] turns an
//! entry and its values into words in the caller's language; apps and the CLI keep no wording of their own.

use serde::{Deserialize, Serialize};

/// The languages the catalogue speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum Lang {
    En,
    Ar,
}

impl Lang {
    /// `ar`, `ar_SA.UTF-8`, `ar-EG` give Arabic and `en…` gives English. Anything else gives `None`;
    /// callers fall back to English.
    pub fn parse(s: &str) -> Option<Lang> {
        let s = s.trim().to_ascii_lowercase();
        if s.starts_with("ar") {
            Some(Lang::Ar)
        } else if s.starts_with("en") {
            Some(Lang::En)
        } else {
            None
        }
    }
}

/// The one thing an entry suggests doing. Safe, reversible fixes run on one tap; the rest only open
/// the place to act. Never renames, deletes or moves a file for the person.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum Fix {
    Retry,
    SignInAgain,
    OpenFolder,
    OpenStorageSettings,
    OpenDriveStorage,
    OpenToRename,
    UnlockVault,
    GrantAccessAgain,
    UpdateWasl,
    /// Opens the screen that shows what waits for the person's decision: the first preview, a
    /// stopped plan, files changed in two places.
    Review,
}

/// A value an entry's words take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    Folder,
    File,
    Device,
    Count,
    /// A second folder the sentence names: the pair or view that is in the way of the folder the
    /// sentence is about (`pair.*`).
    Other,
}

impl Slot {
    fn name(self) -> &'static str {
        match self {
            Slot::Folder => "folder",
            Slot::File => "file",
            Slot::Device => "device",
            Slot::Count => "count",
            Slot::Other => "other",
        }
    }
}

/// The typed values a rendered entry was filled with, kept beside the words so an agent never
/// parses a sentence. Absent values read as a plain stand-in in the words ("this folder").
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct Values {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other: Option<String>,
}

impl Values {
    pub fn folder(mut self, v: impl Into<String>) -> Values {
        self.folder = Some(v.into());
        self
    }
    pub fn file(mut self, v: impl Into<String>) -> Values {
        self.file = Some(v.into());
        self
    }
    pub fn device(mut self, v: impl Into<String>) -> Values {
        self.device = Some(v.into());
        self
    }
    pub fn count(mut self, v: u64) -> Values {
        self.count = Some(v);
        self
    }
    pub fn other(mut self, v: impl Into<String>) -> Values {
        self.other = Some(v.into());
        self
    }
}

/// One language's words for an entry: the plural forms it uses. `other` is always there.
#[derive(Debug, Clone, Copy)]
pub struct Forms {
    pub zero: Option<&'static str>,
    pub one: Option<&'static str>,
    pub two: Option<&'static str>,
    pub few: Option<&'static str>,
    pub many: Option<&'static str>,
    pub other: &'static str,
}

impl Forms {
    /// A sentence with no plural forms.
    pub const fn single(other: &'static str) -> Forms {
        Forms {
            zero: None,
            one: None,
            two: None,
            few: None,
            many: None,
            other,
        }
    }
    /// English: one and other.
    pub const fn one_other(one: &'static str, other: &'static str) -> Forms {
        Forms {
            zero: None,
            one: Some(one),
            two: None,
            few: None,
            many: None,
            other,
        }
    }
    /// Arabic: zero, one, two, few, many and other.
    pub const fn six(
        zero: &'static str,
        one: &'static str,
        two: &'static str,
        few: &'static str,
        many: &'static str,
        other: &'static str,
    ) -> Forms {
        Forms {
            zero: Some(zero),
            one: Some(one),
            two: Some(two),
            few: Some(few),
            many: Some(many),
            other,
        }
    }

    fn pick(&self, cat: Plural) -> &'static str {
        let chosen = match cat {
            Plural::Zero => self.zero,
            Plural::One => self.one,
            Plural::Two => self.two,
            Plural::Few => self.few,
            Plural::Many => self.many,
            Plural::Other => None,
        };
        chosen.unwrap_or(self.other)
    }

    #[cfg(test)]
    fn all(&self) -> impl Iterator<Item = &'static str> {
        [
            self.zero,
            self.one,
            self.two,
            self.few,
            self.many,
            Some(self.other),
        ]
        .into_iter()
        .flatten()
    }
}

/// CLDR plural categories.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plural {
    Zero,
    One,
    Two,
    Few,
    Many,
    Other,
}

/// The plural category of `n` in `lang`.
pub fn plural(lang: Lang, n: u64) -> Plural {
    match lang {
        Lang::En => {
            if n == 1 {
                Plural::One
            } else {
                Plural::Other
            }
        }
        Lang::Ar => match n {
            0 => Plural::Zero,
            1 => Plural::One,
            2 => Plural::Two,
            _ => match n % 100 {
                3..=10 => Plural::Few,
                11..=99 => Plural::Many,
                _ => Plural::Other,
            },
        },
    }
}

/// One catalogue entry.
#[derive(Debug, Clone, Copy)]
pub struct Entry {
    /// Stable and documented; never reworded once shipped.
    pub key: &'static str,
    pub en: Forms,
    pub ar: Forms,
    /// For translators: where this shows and what the values are.
    pub note: &'static str,
    pub fix: Option<Fix>,
    /// The values the words take.
    pub slots: &'static [Slot],
}

/// The key of the entry an unknown error gets.
pub const FALLBACK: &str = "error.unknown";
/// The key of the entry a request failure the catalogue can't name gets.
pub const REQUEST_FALLBACK: &str = "request.other";

const fn e(
    key: &'static str,
    en: Forms,
    ar: Forms,
    fix: Option<Fix>,
    slots: &'static [Slot],
    note: &'static str,
) -> Entry {
    Entry {
        key,
        en,
        ar,
        note,
        fix,
        slots,
    }
}

use Fix::*;
use Slot::{Count, Device, File, Folder, Other};

/// Every entry. Keep the keys unique; `docs/STATUS_WORDS.md` is generated from this table.
pub const ENTRIES: &[Entry] = &[
    // ---- the whole-app status
    e(
        "overall.synced",
        Forms::single("Synced"),
        Forms::single("تمت المزامنة"),
        None,
        &[],
        "Short status of the whole app when every folder is up to date.",
    ),
    e(
        "overall.syncing",
        Forms::single("Syncing"),
        Forms::single("تجري المزامنة"),
        None,
        &[],
        "Short status of the whole app while any folder is syncing.",
    ),
    e(
        "overall.paused",
        Forms::single("Paused"),
        Forms::single("متوقف مؤقتًا"),
        None,
        &[],
        "Short status of the whole app when syncing is paused.",
    ),
    e(
        "overall.waiting",
        Forms::single("Waiting"),
        Forms::single("في الانتظار"),
        None,
        &[],
        "Short status of the whole app when folders wait (no network, a schedule, a first preview).",
    ),
    e(
        "overall.needs_you",
        Forms::single("Needs you"),
        Forms::single("يحتاج إليك"),
        None,
        &[],
        "Short status of the whole app when something needs the person.",
    ),
    e(
        "overall.idle",
        Forms::single("No folders yet"),
        Forms::single("لا توجد مجلدات بعد"),
        None,
        &[],
        "Short status of the whole app before any folder is added.",
    ),
    e(
        "status.folders_need_you",
        Forms::one_other("{count} folder needs you", "{count} folders need you"),
        Forms::six(
            "لا مجلدات تحتاج إليك",
            "مجلد واحد يحتاج إليك",
            "مجلدان يحتاجان إليك",
            "{count} مجلدات تحتاج إليك",
            "{count} مجلدًا يحتاج إليك",
            "{count} مجلد يحتاج إليك",
        ),
        None,
        &[Count],
        "Badge or heading on the home screen. {count} is the number of folders that need the person.",
    ),
    e(
        "overall.partly_synced",
        Forms::single("Partly synced"),
        Forms::single("تمت المزامنة جزئيًا"),
        None,
        &[],
        "Short status of the whole app when a folder's last run moved some files and not others. Not 'synced', not 'failed'.",
    ),
    e(
        "status.items_need_you",
        Forms::one_other("{count} thing needs you", "{count} things need you"),
        Forms::six(
            "لا شيء يحتاج إليك",
            "شيء واحد يحتاج إليك",
            "شيئان يحتاجان إليك",
            "{count} أشياء تحتاج إليك",
            "{count} شيئًا يحتاج إليك",
            "{count} شيء يحتاج إليك",
        ),
        None,
        &[Count],
        "Badge or heading on the home screen. {count} is the number of needs-you items across all folders (one folder can hold several).",
    ),
    // ---- one folder's status (docs/STATUS_WORDS.md, issue #29)
    e(
        "folder.synced",
        Forms::single("{folder} is up to date."),
        Forms::single("{folder} محدَّث."),
        None,
        &[Folder],
        "A folder whose last run moved everything and which has nothing waiting.",
    ),
    e(
        "folder.syncing",
        Forms::single("Syncing {folder}…"),
        Forms::single("تجري مزامنة {folder}…"),
        None,
        &[Folder],
        "A folder is syncing now.",
    ),
    e(
        "folder.sending",
        Forms::single("Sending {folder} to {device}…"),
        Forms::single("يجري إرسال {folder} إلى {device}…"),
        None,
        &[Folder, Device],
        "Another device is getting files of the folder from this one now. {device} is that device's name.",
    ),
    e(
        "folder.device_behind",
        Forms::single("{folder} isn't up to date on {device} yet."),
        Forms::single("لم يُحدَّث {folder} على {device} بعد."),
        None,
        &[Folder, Device],
        "A folder that syncs only between devices: {device} is connected, isn't getting files now, and doesn't have the folder as it is here: it lacks files, or keeps ones deleted here until its person is asked.",
    ),
    e(
        "folder.off",
        Forms::single("{folder} is turned off."),
        Forms::single("{folder} غير مفعّل."),
        None,
        &[Folder],
        "The person turned the folder off; nothing syncs.",
    ),
    e(
        "folder.paused",
        Forms::single("{folder} is paused."),
        Forms::single("{folder} متوقف مؤقتًا."),
        None,
        &[Folder],
        "The person paused the folder; it syncs again when resumed.",
    ),
    e(
        "folder.waiting_no_network",
        Forms::single("{folder} will sync when Wasl is back online."),
        Forms::single("ستتم مزامنة {folder} عندما يعود وصل إلى الاتصال بالإنترنت."),
        Some(Retry),
        &[Folder],
        "The device is offline, or the last run couldn't reach Google Drive. Nothing is lost; the next sync carries on.",
    ),
    e(
        "folder.waiting_schedule",
        Forms::single("{folder} is waiting for the right time to sync."),
        Forms::single("{folder} ينتظر الوقت المناسب للمزامنة."),
        None,
        &[Folder],
        "The folder's own conditions hold the next run (Wi-Fi, charging, battery, VPN), or its first sync hasn't come round yet.",
    ),
    e(
        "folder.waiting_device",
        Forms::single("{folder} will sync when {device} is back online."),
        Forms::single("ستتم مزامنة {folder} عندما يعود {device} إلى الاتصال."),
        None,
        &[Folder, Device],
        "A folder that syncs only between devices waits for a device that is offline now. {device} is that device's name.",
    ),
    e(
        "folder.cant_reach_device",
        Forms::single("Wasl can't reach {device}, so {folder} isn't synced there."),
        Forms::single("لا يستطيع وصل الوصول إلى {device}، لذلك لم تتم مزامنة {folder} هناك."),
        None,
        &[Folder, Device],
        "A folder that syncs only between devices has a device Wasl hasn't reached for a long time (or never). {device} is that device's name.",
    ),
    e(
        "folder.none_at_home",
        Forms::single("None of the devices {folder} syncs with is on your home network now."),
        Forms::single("لا يوجد الآن على شبكة منزلك أي من الأجهزة التي تتزامن معها {folder}."),
        None,
        &[Folder],
        "The folder's devices are to find each other on the home network only, and none is there.",
    ),
    e(
        "folder.none_on_tailscale",
        Forms::single("None of the devices {folder} syncs with can be reached over Tailscale now."),
        Forms::single("لا يمكن الآن الوصول عبر Tailscale إلى أي من الأجهزة التي تتزامن معها {folder}."),
        None,
        &[Folder],
        "The folder's devices are to find each other over Tailscale only, and none is reached that way: Tailscale is off here or there, or the device is.",
    ),
    e(
        "folder.none_at_address",
        Forms::single("No device answers at {device}, so {folder} isn't syncing with your devices."),
        Forms::single("لا يستجيب أي جهاز على العنوان {device}، لذلك لا تتم مزامنة {folder} مع أجهزتك."),
        None,
        &[Folder, Device],
        "The folder's devices are to find each other at a typed address, and nobody is reached there. `{device}` is the address.",
    ),
    e(
        "folder.asked_another_way",
        Forms::single(
            "{device} looks for {folder} another way than you chose here, so your files don't reach it. Choose the same way on both devices.",
        ),
        Forms::single(
            "يبحث {device} عن {folder} بطريقة غير التي اخترتها هنا، لذلك لا تصل إليه ملفاتك. اختر الطريقة نفسها على الجهازين.",
        ),
        None,
        &[Folder, Device],
        "Beside a folder's status on the device whose person chose how the folder's devices find each other. {device} asked for the folder another way and was refused, so this device's changes don't get there. It goes away when {device} syncs the folder again.",
    ),
    e(
        "folder.refused_way",
        Forms::single(
            "{device} shares {folder} only the way chosen there, so its files don't reach this device. Choose the same way on both devices.",
        ),
        Forms::single(
            "يشارك {device} المجلد {folder} بالطريقة المختارة عليه فقط، لذلك لا تصل ملفاته إلى هذا الجهاز. اختر الطريقة نفسها على الجهازين.",
        ),
        None,
        &[Folder, Device],
        "Beside a folder's status on the device that was refused: the person of {device} chose another way for the folder's devices to find each other than the one this device uses. It goes away when the folder syncs again.",
    ),
    e(
        "folder.drive_kept_by",
        Forms::single("Syncs with your devices; Drive copy is kept by {device}"),
        Forms::single("يتزامن مع أجهزتك، ويتولى {device} النسخة المحفوظة على Drive"),
        None,
        &[Device],
        "A line that says how a folder syncs, on a device where it syncs only with the person's other devices. {device} is the name of the one that also syncs it with Google Drive.",
    ),
    e(
        "offer.also_with_drive",
        Forms::single(
            "{device} also syncs this folder with Google Drive. You don't need a Google account here: it can sync with your devices only.",
        ),
        Forms::single(
            "يزامن {device} هذا المجلد مع Google Drive أيضًا. لا تحتاج إلى حساب Google هنا، إذ يمكن أن يتزامن المجلد مع أجهزتك فقط.",
        ),
        None,
        &[Device],
        "Beside a folder another device offers, before the person accepts it, on a device with no Google account. {device} is the name of the device that offers it.",
    ),
    // ---- a device in "my devices"
    e(
        "device.online",
        Forms::single("Online"),
        Forms::single("متصل"),
        None,
        &[Device],
        "Status of a device in the list of the person's devices: connected now and not syncing.",
    ),
    e(
        "device.syncing",
        Forms::single("Syncing"),
        Forms::single("تجري المزامنة"),
        None,
        &[Device],
        "Status of a device in the list of the person's devices: connected now and a folder is syncing with it.",
    ),
    e(
        "device.last_seen_now",
        Forms::single("Last seen a moment ago"),
        Forms::single("آخر ظهور قبل لحظات"),
        None,
        &[Device],
        "Status of a device that is offline and was connected less than a minute ago.",
    ),
    e(
        "device.last_seen_minutes",
        Forms::one_other("Last seen {count} minute ago", "Last seen {count} minutes ago"),
        Forms::six(
            "آخر ظهور قبل أقل من دقيقة",
            "آخر ظهور قبل دقيقة واحدة",
            "آخر ظهور قبل دقيقتين",
            "آخر ظهور قبل {count} دقائق",
            "آخر ظهور قبل {count} دقيقة",
            "آخر ظهور قبل {count} دقيقة",
        ),
        None,
        &[Device, Count],
        "Status of a device that is offline: when it was last connected, in minutes (1 to 59). {count} is the number of minutes.",
    ),
    e(
        "device.last_seen_hours",
        Forms::one_other("Last seen {count} hour ago", "Last seen {count} hours ago"),
        Forms::six(
            "آخر ظهور قبل أقل من ساعة",
            "آخر ظهور قبل ساعة واحدة",
            "آخر ظهور قبل ساعتين",
            "آخر ظهور قبل {count} ساعات",
            "آخر ظهور قبل {count} ساعة",
            "آخر ظهور قبل {count} ساعة",
        ),
        None,
        &[Device, Count],
        "Status of a device that is offline: when it was last connected, in hours (1 to 23). {count} is the number of hours.",
    ),
    e(
        "device.last_seen_days",
        Forms::one_other("Last seen {count} day ago", "Last seen {count} days ago"),
        Forms::six(
            "آخر ظهور قبل أقل من يوم",
            "آخر ظهور قبل يوم واحد",
            "آخر ظهور قبل يومين",
            "آخر ظهور قبل {count} أيام",
            "آخر ظهور قبل {count} يومًا",
            "آخر ظهور قبل {count} يوم",
        ),
        None,
        &[Device, Count],
        "Status of a device that is offline: when it was last connected, in days (1 to 30). {count} is the number of days.",
    ),
    e(
        "device.cant_reach",
        Forms::single("Can't reach"),
        Forms::single("تعذّر الوصول إليه"),
        None,
        &[Device],
        "Status of a device that was never reached from here, or not for more than 30 days.",
    ),
    e(
        "device.removed_this_device",
        Forms::single("Removed this device"),
        Forms::single("أزال جهازك هذا من أجهزته"),
        None,
        &[Device],
        "Status of another device that said this one was removed from its devices. This device can't connect to it any more.",
    ),
    // ---- pairing a device
    e(
        "pair.bad_code",
        Forms::single(
            "That isn't a code for adding a device. The code is 8 letters and numbers, like K7QM-2XNP.",
        ),
        Forms::single("هذا ليس رمز إضافة جهاز. الرمز 8 أحرف وأرقام، مثل K7QM-2XNP."),
        None,
        &[],
        "The person typed something that isn't an 8-character pairing code (or a scanned code). Case, spaces and dashes don't matter. Shown beside the code field.",
    ),
    e(
        "pair.wrong_code",
        Forms::single(
            "That code didn't match. Check the 8 characters, or make a new code on the other device and try again.",
        ),
        Forms::single(
            "لم يتطابق هذا الرمز. تحقق من الأحرف الثمانية، أو أنشئ رمزًا جديدًا على الجهاز الآخر وحاول مجددًا.",
        ),
        None,
        &[],
        "The other device did not prove it knows the code: a typo. A mistyped code is used up, so the person makes a new one.",
    ),
    e(
        "pair.code_expired",
        Forms::single("That code has expired. Make a new code on the other device and try again."),
        Forms::single("انتهت صلاحية هذا الرمز. أنشئ رمزًا جديدًا على الجهاز الآخر وحاول مجددًا."),
        None,
        &[],
        "A pairing code works for 10 minutes. Shown on the device the code was scanned or typed on.",
    ),
    e(
        "pair.your_code_expired",
        Forms::single("That code has expired. Make a new code here and try again."),
        Forms::single("انتهت صلاحية هذا الرمز. أنشئ رمزًا جديدًا هنا وحاول مجددًا."),
        None,
        &[],
        "A pairing code works for 10 minutes. Shown on the device that showed the code.",
    ),
    e(
        "pair.this_needs_update",
        Forms::single(
            "This device needs an update before you can add the other one. Update Wasl on this device.",
        ),
        Forms::single("يحتاج هذا الجهاز إلى تحديث قبل إضافة الجهاز الآخر. حدّث وصل على هذا الجهاز."),
        Some(UpdateWasl),
        &[],
        "Pairing was refused because this device's Wasl is too old for the other device. No name: the two have not told each other their names yet.",
    ),
    e(
        "pair.other_needs_update",
        Forms::single(
            "The other device needs an update before you can add it. Update Wasl on the other device.",
        ),
        Forms::single("يحتاج الجهاز الآخر إلى تحديث قبل إضافته. حدّث وصل على الجهاز الآخر."),
        None,
        &[],
        "Pairing was refused because the other device's Wasl is too old for this one. No name: the two have not told each other their names yet. No fix here: the update happens on the other device.",
    ),
    e(
        "pair.code_used",
        Forms::single("That code was already used. Make a new code on the other device and try again."),
        Forms::single("استُخدم هذا الرمز من قبل. أنشئ رمزًا جديدًا على الجهاز الآخر وحاول مجددًا."),
        None,
        &[],
        "A pairing code works once, even when the first try failed.",
    ),
    e(
        "pair.not_found",
        Forms::single(
            "Couldn't find a device showing that code. Check that both devices are on the same network and the code is still on its screen.",
        ),
        Forms::single(
            "تعذّر العثور على جهاز يعرض هذا الرمز. تأكد أن الجهازين على الشبكة نفسها وأن الرمز لا يزال ظاهرًا على شاشته.",
        ),
        None,
        &[],
        "The device typing the code found nobody open for pairing, or could not reach who it found.",
    ),
    e(
        "pair.device_removed",
        Forms::single(
            "This device was removed from your group. Restart Wasl on it, then add it again as a new device.",
        ),
        Forms::single("أُزيل هذا الجهاز من مجموعتك. أعد تشغيل وصل عليه، ثم أضِفه من جديد كجهاز جديد."),
        None,
        &[],
        "A removed device tried to pair with its old identity. Nothing was used up on the other device. It starts clean on restart.",
    ),
    e(
        "pair.cancelled",
        Forms::single(
            "Adding the device was stopped on one of the two devices. A mistyped code stops it too. Make a new code to try again.",
        ),
        Forms::single(
            "أُوقفت إضافة الجهاز على أحد الجهازين. وإدخال رمز خاطئ يوقفها أيضًا. أنشئ رمزًا جديدًا للمحاولة مجددًا.",
        ),
        None,
        &[],
        "The person said the words don't match, cancelled, or the other device stopped pairing.",
    ),
    e(
        "pair.timed_out",
        Forms::single(
            "No device answered in time. Check that both are on the same network and the code is still showing, then try again.",
        ),
        Forms::single(
            "لم يردّ أي جهاز في الوقت المناسب. تأكد أن الجهازين على الشبكة نفسها وأن الرمز ما زال ظاهرًا، ثم حاول مرة أخرى.",
        ),
        None,
        &[],
        "A device answered a typed code but never got as far as showing the words, or the pairing ran out of time.",
    ),
    e(
        "pair.own_code",
        Forms::single("That code was made on this device. Type the code shown on the other device."),
        Forms::single("هذا الرمز أُنشئ على هذا الجهاز. اكتب الرمز الظاهر على الجهاز الآخر."),
        None,
        &[],
        "The person scanned or typed a QR code that this very device made.",
    ),
    e(
        "pair.other",
        Forms::single("The device couldn't be added. Make a new code and try again."),
        Forms::single("تعذّرت إضافة الجهاز. أنشئ رمزًا جديدًا وحاول مجددًا."),
        None,
        &[],
        "Catch-all for a pairing that ended for a reason the catalogue doesn't name (the other device went quiet, the network broke).",
    ),
    e(
        "device.port_taken",
        Forms::single(
            "Another app is using Wasl's port, so Wasl is using a different one until it starts again.",
        ),
        Forms::single("يستخدم تطبيق آخر منفذ وصل، لذلك يستخدم وصل منفذًا آخر حتى يبدأ من جديد."),
        None,
        &[],
        "Beside the port in advanced device settings: the port this device listens on was in use when Wasl started. Devices still find each other; only a firewall rule or an address typed with the usual port may not reach this one.",
    ),
    e(
        "device.this_needs_update",
        Forms::single("This device needs an update to sync with {device}. Update Wasl on this device."),
        Forms::single("يحتاج هذا الجهاز إلى تحديث للمزامنة مع {device}. حدّث وصل على هذا الجهاز."),
        Some(UpdateWasl),
        &[Device],
        "A connection to another device was refused because this device's Wasl is too old for it. {device} is the other device's name, or its ID when this device has no name for it.",
    ),
    e(
        "device.peer_needs_update",
        Forms::single("{device} needs an update to sync with this device. Update Wasl on {device}."),
        Forms::single("يحتاج {device} إلى تحديث للمزامنة مع هذا الجهاز. حدّث وصل على {device}."),
        None,
        &[Device],
        "A connection to another device was refused because that device's Wasl is too old for this one. {device} is its name, or its ID when this device has no name for it. No fix here: the update happens on the other device.",
    ),
    e(
        "device.this_was_reset",
        Forms::single("This device was reset. Add it to your devices again."),
        Forms::single("أُعيد ضبط هذا الجهاز. أضِفه إلى أجهزتك من جديد."),
        None,
        &[],
        "A connection to a device this one was paired with was refused because this device has a new key since (its key was cleared, or Wasl was installed again on its old data). The other device still lists the old one.",
    ),
    e(
        "device.peer_was_reset",
        Forms::single("{device} was reset. Add it again."),
        Forms::single("أُعيد ضبط {device}. أضِفه من جديد."),
        None,
        &[Device],
        "A connection to one of the person's devices was refused because a device with another key answered at an address saved for {device}. {device} is the old entry's name; the app offers to remove that entry and asks first.",
    ),
    e(
        "folder.needs_you",
        Forms::single("{folder} needs you."),
        Forms::single("{folder} يحتاج إليك."),
        None,
        &[Folder],
        "Heading of a folder that has needs-you items; each item has its own entry.",
    ),
    e(
        "folder.first_preview",
        Forms::single("Look over what Wasl will do in {folder}, then start syncing."),
        Forms::single("راجع ما سيفعله وصل في {folder} ثم ابدأ المزامنة."),
        Some(Review),
        &[Folder],
        "A new folder waits for the person to start it from the first preview. Nothing moves until then.",
    ),
    e(
        "folder.drive_first_preview",
        Forms::single(
            "Look over what Wasl will do between {folder} and Google Drive, then start syncing with it. Your devices don't wait for this.",
        ),
        Forms::single(
            "راجع ما سيفعله وصل بين {folder} وGoogle Drive ثم ابدأ المزامنة معه. أجهزتك لا تنتظر ذلك.",
        ),
        Some(Review),
        &[Folder],
        "Google Drive was added to a folder that syncs with devices. The devices go on; only the Drive side waits for the person to start it from the first preview.",
    ),
    e(
        "folder.drive_starts_next",
        Forms::single(
            "{folder} is starting with Google Drive. If your devices are syncing it now, Drive comes right after them.",
        ),
        Forms::single(
            "يبدأ {folder} المزامنة مع Google Drive. إن كانت أجهزتك تزامنه الآن فسيأتي دور Drive بعدها مباشرة.",
        ),
        None,
        &[Folder],
        "The person started the Google Drive side of a folder that also syncs with devices. It begins now, or as soon as the run with the devices ends.",
    ),
    e(
        "folder.needs_approval",
        Forms::single("Wasl stopped {folder} to check with you before a large change."),
        Forms::single("أوقف وصل {folder} ليسألك قبل إجراء تغيير كبير."),
        Some(Review),
        &[Folder],
        "A safety guard (many deletions, for example) stopped the run and waits for the person's yes.",
    ),
    e(
        "folder.conflicts",
        Forms::one_other(
            "{count} file in {folder} was changed in two places and needs your choice.",
            "{count} files in {folder} were changed in two places and need your choice.",
        ),
        Forms::six(
            "لا ملفات في {folder} تحتاج إلى اختيارك.",
            "ملف واحد في {folder} تغيّر في مكانين ويحتاج إلى اختيارك.",
            "ملفان في {folder} تغيّرا في مكانين ويحتاجان إلى اختيارك.",
            "{count} ملفات في {folder} تغيّرت في مكانين وتحتاج إلى اختيارك.",
            "{count} ملفًا في {folder} تغيّرت في مكانين وتحتاج إلى اختيارك.",
            "{count} ملف في {folder} تغيّرت في مكانين وتحتاج إلى اختيارك.",
        ),
        Some(Review),
        &[Folder, Count],
        "Open conflicts wait for the person. {count} is the number of files.",
    ),
    e(
        "run.kept_both",
        Forms::single(
            "{file} was changed on two devices, so Wasl kept both versions. One of them has \"conflict\" in its name.",
        ),
        Forms::single("تغيّر {file} على جهازين، فاحتفظ وصل بالنسختين. في اسم إحداهما كلمة «conflict»."),
        None,
        &[File],
        "A line in a run's log, for a folder that syncs between the person's devices. {file} is the file's name; the word conflict is part of the second file's name and stays in English.",
    ),
    // ---- a run that finished but not every item synced
    e(
        "run.partial",
        Forms::one_other(
            "{count} item in {folder} didn't sync. Wasl will try again at the next sync.",
            "{count} items in {folder} didn't sync. Wasl will try again at the next sync.",
        ),
        Forms::six(
            "لا عناصر في {folder} لم تتم مزامنتها. سيحاول وصل مجددًا في المزامنة التالية.",
            "عنصر واحد في {folder} لم تتم مزامنته. سيحاول وصل مجددًا في المزامنة التالية.",
            "عنصران في {folder} لم تتم مزامنتهما. سيحاول وصل مجددًا في المزامنة التالية.",
            "{count} عناصر في {folder} لم تتم مزامنتها. سيحاول وصل مجددًا في المزامنة التالية.",
            "{count} عنصرًا في {folder} لم تتم مزامنتها. سيحاول وصل مجددًا في المزامنة التالية.",
            "{count} عنصر في {folder} لم تتم مزامنتها. سيحاول وصل مجددًا في المزامنة التالية.",
        ),
        Some(Retry),
        &[Folder, Count],
        "Shown after a run that finished with some items failing. {count} is how many items failed; Details has the first cause.",
    ),
    e(
        "run.partial_some",
        Forms::single("Wasl couldn't sync everything in {folder}. It will try again at the next sync."),
        Forms::single("تعذّر على وصل مزامنة كل شيء في {folder}. سيحاول مجددًا في المزامنة التالية."),
        Some(Retry),
        &[Folder],
        "Shown after a run that finished with some items failing when the message doesn't say how many (one failing item, or an older engine). Details has the first cause.",
    ),
    e(
        "run.file_open",
        Forms::one_other(
            "{count} file in {folder} is open in another program on this device, so it can't sync yet. Wasl keeps trying. Close it to let it sync.",
            "{count} files in {folder} are open in another program on this device, so they can't sync yet. Wasl keeps trying. Close them to let them sync.",
        ),
        Forms::six(
            "لا ملفات في {folder} مفتوحة في برنامج آخر على هذا الجهاز.",
            "ملف واحد في {folder} مفتوح في برنامج آخر على هذا الجهاز، لذلك لا تمكن مزامنته بعد. يواصل وصل المحاولة. أغلقه لتتم مزامنته.",
            "ملفان في {folder} مفتوحان في برنامج آخر على هذا الجهاز، لذلك لا تمكن مزامنتهما بعد. يواصل وصل المحاولة. أغلقهما لتتم مزامنتهما.",
            "{count} ملفات في {folder} مفتوحة في برنامج آخر على هذا الجهاز، لذلك لا تمكن مزامنتها بعد. يواصل وصل المحاولة. أغلقها لتتم مزامنتها.",
            "{count} ملفًا في {folder} مفتوحة في برنامج آخر على هذا الجهاز، لذلك لا تمكن مزامنتها بعد. يواصل وصل المحاولة. أغلقها لتتم مزامنتها.",
            "{count} ملف في {folder} مفتوحة في برنامج آخر على هذا الجهاز، لذلك لا تمكن مزامنتها بعد. يواصل وصل المحاولة. أغلقها لتتم مزامنتها.",
        ),
        Some(Retry),
        &[Folder, Count],
        "Shown after a sync between devices that left files a program on this device has open. {count} is how many; Details names them. The rest of the folder synced.",
    ),
    e(
        "folder.names_clash",
        Forms::single(
            "These names in {folder} clash: {file}. Your devices can't tell them apart, so they don't sync until you rename one.",
        ),
        Forms::single(
            "هذه الأسماء في {folder} متعارضة: {file}. لا تميّز أجهزتك بينها، لذلك لن تتم مزامنتها حتى تغيّر أحدها.",
        ),
        Some(OpenToRename),
        &[Folder, File],
        "The headline and needs-you item of a folder synced between devices that has the same name twice, spelled in two ways (`Song.mp3` and `song.mp3`). {file} is up to five of the names, separated by commas. Trying again doesn't help; a new name does.",
    ),
    e(
        "run.name_clash",
        Forms::single(
            "{file} wasn't synced, because another item in its folder has the same name in another spelling. Rename one of the two.",
        ),
        Forms::single(
            "لم تتم مزامنة {file}، لأن عنصرًا آخر في مجلده يحمل الاسم نفسه بكتابة مختلفة. غيّر أحد الاسمين.",
        ),
        Some(OpenToRename),
        &[File],
        "A line in the report of a sync between devices, one for each name of a clash (`folder.names_clash`).",
    ),
    e(
        "folder.device_removed",
        Forms::single(
            "This device was removed from your devices, so {folder} no longer syncs with them. Restart Wasl here, then add this device again.",
        ),
        Forms::single(
            "أُزيل هذا الجهاز من أجهزتك، لذلك لم تعد {folder} تتزامن معها. أعد تشغيل وصل هنا، ثم أضِف هذا الجهاز من جديد.",
        ),
        None,
        &[Folder],
        "The headline and needs-you item of a folder on a device that another one of the group says was removed. The restart gives the device a new identity, which it needs to be added again.",
    ),
    e(
        "folder.device_removed_add",
        Forms::single(
            "This device was removed from your devices, so {folder} no longer syncs with them. Add this device again to go on.",
        ),
        Forms::single(
            "أُزيل هذا الجهاز من أجهزتك، لذلك لم تعد {folder} تتزامن معها. أضِف هذا الجهاز من جديد للمتابعة.",
        ),
        None,
        &[Folder],
        "`folder.device_removed` once Wasl has been restarted on the removed device.",
    ),
    e(
        "folder.no_device_connected",
        Forms::single("None of the devices {folder} syncs with is connected now."),
        Forms::single("لا يوجد الآن أي جهاز متصل من الأجهزة التي تتزامن معها {folder}."),
        None,
        &[Folder],
        "Why a sync asked for by hand did nothing: the folder syncs with devices only, and none that has it is connected.",
    ),
    e(
        "folder.no_other_device",
        Forms::single(
            "None of your other devices syncs {folder}. Add a device, or choose one for this folder.",
        ),
        Forms::single("لا يوجد جهاز آخر يزامن {folder}. أضِف جهازًا، أو اختر جهازًا لهذا المجلد."),
        None,
        &[Folder],
        "A folder that syncs only between devices, when none of the others has it: it was never shared, or the device that had it was removed.",
    ),
    e(
        "folder.not_there",
        Forms::single(
            "{device} doesn't sync {folder} with this device. Open Wasl there to add the folder, or to choose this device for it.",
        ),
        Forms::single(
            "{device} لا يزامن {folder} مع هذا الجهاز. افتح وصل هناك لإضافة المجلد، أو لاختيار هذا الجهاز له.",
        ),
        None,
        &[Folder, Device],
        "A folder that syncs only between devices, when none of those it is shared with syncs it: it was offered and not added there yet, removed or turned off there, or kept there to other devices. {device} is one of them.",
    ),
    e(
        "folder.start_there",
        Forms::single("{device} hasn't started syncing {folder} yet. Open Wasl there and start it."),
        Forms::single("لم يبدأ {device} مزامنة {folder} بعد. افتح وصل هناك وابدأها."),
        None,
        &[Folder, Device],
        "A folder that syncs only between devices, when every other device that has it still waits for its first preview to be started. {device} is one of them.",
    ),
    e(
        "folder.held_there",
        Forms::single(
            "{folder} will sync when its conditions on {device} are met, such as Wi-Fi or charging.",
        ),
        Forms::single("ستتم مزامنة {folder} عندما تتحقق شروطه على {device}، مثل Wi-Fi أو الشحن."),
        None,
        &[Folder, Device],
        "A folder that syncs only between devices, when a connected device sends nothing of it because the conditions set there (Wi-Fi, charging, battery, VPN) don't hold now. {device} is that device's name.",
    ),
    e(
        "folder.device_retry",
        Forms::single("Wasl couldn't finish syncing {folder} with another device. It will try again soon."),
        Forms::single("لم يتمكن وصل من إكمال مزامنة {folder} مع جهاز آخر. سيحاول مجددًا قريبًا."),
        Some(Retry),
        &[Folder],
        "A sync between devices was broken off by the connection or by the other device, and Wasl tries again by itself. Details names the device.",
    ),
    e(
        "folder.device_gave_up",
        Forms::single(
            "Wasl still can't finish syncing {folder} with another device. Check that Wasl is open and connected on both, then try again.",
        ),
        Forms::single(
            "ما زال وصل لا يستطيع إكمال مزامنة {folder} مع جهاز آخر. تأكد من أن وصل مفتوح ومتصل على الجهازين، ثم حاول مجددًا.",
        ),
        Some(Retry),
        &[Folder],
        "Several syncs in a row between devices were broken off, so the folder needs the person. Details names the device.",
    ),
    // ---- errors a run can end with (one per coarse error kind)
    e(
        "error.auth",
        Forms::single("Your Google sign-in has ended, so {folder} can't sync."),
        Forms::single("انتهى تسجيل دخولك إلى Google، لذلك لا يمكن مزامنة {folder}."),
        Some(SignInAgain),
        &[Folder],
        "Shown on a folder or in a notification when Google no longer accepts the saved sign-in.",
    ),
    e(
        "error.permission",
        Forms::single("Wasl isn't allowed to use {folder} any more, so it stopped syncing there."),
        Forms::single("لم يعد وصل مسموحًا له باستخدام {folder}، لذلك توقفت المزامنة هناك."),
        Some(GrantAccessAgain),
        &[Folder],
        "The folder or the account refused Wasl access; the run stops (a fatal error). {folder} is the synced folder.",
    ),
    e(
        "error.quota",
        Forms::single("Google Drive is full, so {folder} can't send more files."),
        Forms::single("مساحة Google Drive ممتلئة، لذلك لا يستطيع {folder} رفع المزيد من الملفات."),
        Some(OpenDriveStorage),
        &[Folder],
        "The person's Drive storage is full (not this device's disk).",
    ),
    e(
        "error.not_found",
        Forms::single("Wasl couldn't find something it needed for {folder}."),
        Forms::single("تعذّر على وصل العثور على شيء يحتاجه لـ {folder}."),
        Some(Retry),
        &[Folder],
        "Something the run needed (a Drive folder, an upload) is gone. Not one vanished file: that is error.file_gone.",
    ),
    e(
        "error.locked",
        Forms::single(
            "Wasl can't sync {folder}: it is encrypted and locked on this device. Unlock it, then try again.",
        ),
        Forms::single(
            "لا يستطيع وصل مزامنة {folder}: فهو مشفّر ومقفل على هذا الجهاز. افتح قفله ثم حاول مجددًا.",
        ),
        Some(UnlockVault),
        &[Folder],
        "A vault folder whose keys this device doesn't hold (locked, or its keys unusable). Not a file held open by another program.",
    ),
    e(
        "error.network",
        Forms::single("Wasl can't reach Google Drive right now. It will try again at the next sync."),
        Forms::single("لا يستطيع وصل الوصول إلى Google Drive الآن. سيحاول مجددًا في المزامنة التالية."),
        Some(Retry),
        &[],
        "A run ended because Google Drive couldn't be reached. The only promise made is the next sync.",
    ),
    e(
        "error.rate_limit",
        Forms::single("Google Drive asked Wasl to slow down. It will try again in a moment."),
        Forms::single("طلب Google Drive من وصل أن يبطئ. سيحاول مجددًا بعد قليل."),
        Some(Retry),
        &[],
        "Google answered with 'too many requests'.",
    ),
    e(
        "error.server",
        Forms::single("Google Drive had a problem on its side. Wasl will try again at the next sync."),
        Forms::single("واجه Google Drive مشكلة من جانبه. سيحاول وصل مجددًا في المزامنة التالية."),
        Some(Retry),
        &[],
        "Google answered with a server error.",
    ),
    e(
        "error.io",
        Forms::single("Wasl couldn't read or write a file in {folder}. It will try again at the next sync."),
        Forms::single("تعذّر على وصل قراءة ملف في {folder} أو الكتابة فيه. سيحاول مجددًا في المزامنة التالية."),
        Some(OpenFolder),
        &[Folder],
        "A local file operation failed for a reason Wasl can't name more exactly.",
    ),
    e(
        "error.integrity",
        Forms::single(
            "A file in {folder} didn't arrive intact, so Wasl didn't keep it. It will be tried again.",
        ),
        Forms::single("لم يصل ملف في {folder} سليمًا، لذلك لم يحتفظ به وصل. ستتم محاولته مجددًا."),
        Some(Retry),
        &[Folder],
        "A downloaded or received file failed its check.",
    ),
    // ---- errors the daemon answers a request with
    e(
        "request.not_found",
        Forms::single("Wasl couldn't find what you asked for."),
        Forms::single("تعذّر على وصل العثور على ما طلبته."),
        None,
        &[],
        "The engine has no folder, device, file or vault by that name. Details carries the engine's own message.",
    ),
    e(
        "request.auth",
        Forms::single("Wasl isn't signed in to that Google account, or the sign-in has ended."),
        Forms::single("وصل غير مسجّل الدخول إلى حساب Google هذا، أو انتهى تسجيل الدخول."),
        Some(SignInAgain),
        &[],
        "A request needed a Google sign-in the engine doesn't have. Details carries the engine's own message.",
    ),
    e(
        "request.network",
        Forms::single("Wasl couldn't reach Google Drive for that. Check the connection and try again."),
        Forms::single("تعذّر على وصل الوصول إلى Google Drive لتنفيذ ذلك. تحقق من الاتصال وحاول مجددًا."),
        Some(Retry),
        &[],
        "A request needed Google Drive and the network failed. Details carries the engine's own message.",
    ),
    e(
        "request.other",
        Forms::single("Something went wrong with that request."),
        Forms::single("حدث خطأ أثناء تنفيذ هذا الطلب."),
        Some(Retry),
        &[],
        "Catch-all for a request failure the catalogue can't name; each one is logged. Details carries the engine's own message.",
    ),
    e(
        "request.permission",
        Forms::single("Wasl isn't allowed to do that."),
        Forms::single("لا يملك وصل الإذن لتنفيذ ذلك."),
        None,
        &[],
        "The engine refused a request the person isn't allowed to make. Details carries the engine's own message.",
    ),
    e(
        "request.locked",
        Forms::single("That is locked on this device. Unlock it, then try again."),
        Forms::single("هذا مقفل على هذا الجهاز. افتح قفله ثم حاول مجددًا."),
        Some(UnlockVault),
        &[],
        "A vault, or a view of one, is locked on this device so the engine can't do the request. Details carries the engine's message.",
    ),
    e(
        "error.file_gone",
        Forms::single("{file} was gone before Wasl could sync it, so it was skipped."),
        Forms::single("اختفى {file} قبل أن يتمكن وصل من مزامنته، لذلك تم تخطيه."),
        Some(Retry),
        &[File],
        "A file was deleted or moved between Wasl listing it and reading it. Not a problem; the next sync is clean. The engine records it as a FILE_GONE run event ([`event_key`]); {file} is the file's name, not its path.",
    ),
    e(
        "error.disk_full",
        Forms::single("This device's storage is full, so Wasl couldn't save {file} in {folder}."),
        Forms::single("مساحة التخزين في هذا الجهاز ممتلئة، لذلك تعذّر على وصل حفظ {file} في {folder}."),
        Some(OpenStorageSettings),
        &[File, Folder],
        "The disk or phone storage on THIS device is full (contrast error.quota: the person's Drive is full).",
    ),
    e(
        "error.disk_quota",
        Forms::single(
            "The storage limit set for you on this device is reached, so Wasl couldn't save {file} in {folder}. Free some space, or ask whoever set the limit.",
        ),
        Forms::single(
            "تم بلوغ حدّ التخزين المحدد لك على هذا الجهاز، لذلك تعذّر على وصل حفظ {file} في {folder}. حرّر بعض المساحة أو اطلب من الجهة التي حدّدت الحدّ رفعه.",
        ),
        None,
        &[File, Folder],
        "A per-user disk quota on THIS device is used up (EDQUOT), though the disk itself may have room. Not error.disk_full (the device is full) and not error.quota (the person's Drive is full).",
    ),
    e(
        "error.name_refused",
        Forms::single("Drive or this device won't accept the name of {file}, so it was skipped."),
        Forms::single("لا يقبل Drive أو هذا الجهاز اسم {file}، لذلك تم تخطيه."),
        Some(OpenToRename),
        &[File],
        "The file name is too long, has a character or a reserved name that one side refuses. Wasl never renames it.",
    ),
    e(
        "error.folder_missing",
        Forms::single(
            "{folder} can't be found on this device. If it is on a memory card or an external drive, reconnect it; otherwise choose the folder again.",
        ),
        Forms::single(
            "تعذّر العثور على {folder} في هذا الجهاز. إن كان على بطاقة ذاكرة أو قرص خارجي فأعد توصيله، وإلا فاختر المجلد من جديد.",
        ),
        Some(OpenFolder),
        &[Folder],
        "The synced folder itself is gone from THIS device (a card taken out, the folder deleted or moved), so the run stopped. Not one vanished file (error.file_gone) and not a refused permission (error.permission). Nothing was deleted on Drive.",
    ),
    e(
        "error.sign_in_unreadable",
        Forms::single(
            "Wasl has no usable Google sign-in saved on this device, so {folder} can't sync. Sign in again.",
        ),
        Forms::single(
            "ليس لدى وصل تسجيل دخول صالح إلى Google محفوظ على هذا الجهاز، لذلك لا يمكن مزامنة {folder}. سجّل الدخول مجددًا.",
        ),
        Some(SignInAgain),
        &[Folder],
        "No usable sign-in is saved on this device: it was never saved here, or the system's keychain no longer gives it up. Contrast error.auth: Google no longer accepts a sign-in Wasl can read.",
    ),
    e(
        "account.sign_in_ended",
        Forms::single("Google no longer accepts this account's sign-in. Sign in again."),
        Forms::single("لم تعد Google تقبل تسجيل الدخول لهذا الحساب. سجّل الدخول مجددًا."),
        Some(SignInAgain),
        &[],
        "A row of the account list, or a problem listed without a folder: the account's session ended on Google's side. The account's email is shown beside these words, not inside them.",
    ),
    e(
        "account.sign_in_unreadable",
        Forms::single("Wasl has no usable sign-in saved for this account on this device. Sign in again."),
        Forms::single("ليس لدى وصل تسجيل دخول صالح محفوظ لهذا الحساب على هذا الجهاز. سجّل الدخول مجددًا."),
        Some(SignInAgain),
        &[],
        "A row of the account list, or a problem listed without a folder: no usable sign-in is saved on this device (never saved here, or the keychain no longer gives it up). The account's email is shown beside these words, not inside them.",
    ),
    e(
        "error.invalid",
        Forms::single("Wasl couldn't do that: the request wasn't valid."),
        Forms::single("تعذّر على وصل تنفيذ ذلك: الطلب غير صالح."),
        None,
        &[],
        "Shown for a request the engine refused; Details carries the engine's own message.",
    ),
    e(
        "error.busy",
        Forms::single("Wasl is busy with that folder right now. Try again in a moment."),
        Forms::single("وصل مشغول بهذا المجلد الآن. حاول مجددًا بعد قليل."),
        Some(Retry),
        &[],
        "The folder is in the middle of a sync or another change.",
    ),
    e(
        "error.unsupported",
        Forms::single("This version of Wasl can't do that yet."),
        Forms::single("هذا الإصدار من وصل لا يستطيع تنفيذ ذلك بعد."),
        Some(UpdateWasl),
        &[],
        "The engine doesn't support the request (usually an older engine).",
    ),
    e(
        FALLBACK,
        Forms::single("Something went wrong syncing {folder}. Wasl will try again at the next sync."),
        Forms::single("حدث خطأ أثناء مزامنة {folder}. سيحاول وصل مجددًا في المزامنة التالية."),
        Some(Retry),
        &[Folder],
        "Fallback for any error the catalogue doesn't know. Always has Details; each unknown error is logged.",
    ),
    // ---- refusing a change to a folder (ADR-0001 pair rules, issue #61): the same sentence on the
    // phone, the desktop and the command line. `{folder}` is the folder the person chose, or the
    // folder being changed; `{other}` is the pair or view in the way.
    e(
        "pair.invalid_id",
        Forms::single("A folder's ID must be one plain name, with no slashes or colons. Choose another ID."),
        Forms::single(
            "يجب أن يكون معرّف المجلد اسمًا واحدًا بسيطًا، دون شرطات مائلة أو نقطتين رأسيتين. اختر معرّفًا آخر.",
        ),
        None,
        &[],
        "Refusing to save a folder whose ID isn't one plain name. People never type an ID; scripts and agents do.",
    ),
    e(
        "pair.no_folder",
        Forms::single("Wasl needs the folder on this device to sync. Choose it by its full path."),
        Forms::single("يحتاج وصل إلى المجلد على هذا الجهاز ليزامنه. اختره بمساره الكامل."),
        None,
        &[],
        "Refusing to save a folder when none was chosen on this device (empty, or not a full path).",
    ),
    e(
        "pair.no_drive_folder",
        Forms::single("This folder needs a Google account and a Drive folder to sync with. Choose both."),
        Forms::single("يحتاج هذا المجلد إلى حساب Google ومجلد على Drive ليزامن معهما. اختر الاثنين."),
        None,
        &[],
        "Refusing to save a folder that syncs with Drive but has no account or no Drive folder.",
    ),
    e(
        "pair.own_data",
        Forms::single(
            "{folder} is in or around where Wasl keeps its own data. Syncing it could upload that data or overwrite it. Choose another folder.",
        ),
        Forms::single(
            "{folder} داخل المكان الذي يحفظ فيه وصل بياناته أو حوله. مزامنته قد ترفع تلك البيانات أو تكتب فوقها. اختر مجلدًا آخر.",
        ),
        None,
        &[Folder],
        "Refusing a folder in or around Wasl's own data (its database, key files, staged files). `{folder}` is the folder the person chose.",
    ),
    e(
        "pair.around_view",
        Forms::single("{folder} is in or around {other}, a read-only view. Choose another folder."),
        Forms::single("{folder} داخل {other} أو حوله، وهو مجلد للقراءة فقط. اختر مجلدًا آخر."),
        None,
        &[Folder, Other],
        "Refusing a folder in or around a view's folder (views are read-only). `{folder}` is the folder the person chose; `{other}` is the view's name.",
    ),
    e(
        "pair.overlaps",
        Forms::single(
            "{folder} is the same as, inside or around the folder Wasl already syncs as {other}. Two synced folders on the same files can undo each other's changes. Choose another folder.",
        ),
        Forms::single(
            "{folder} هو نفسه المجلد الذي يزامنه وصل باسم {other} أو داخله أو حوله. قد يتعارض مجلدان متزامنان على الملفات نفسها فيلغي أحدهما عمل الآخر. اختر مجلدًا آخر.",
        ),
        None,
        &[Folder, Other],
        "Refusing a folder that overlaps another synced folder. `{folder}` is the folder the person chose; `{other}` is the other pair's name.",
    ),
    e(
        "pair.syncing",
        Forms::single("{folder} is syncing right now. Let it finish or stop it, then change its folders."),
        Forms::single("{folder} قيد المزامنة الآن. دعها تنتهِ أو أوقفها، ثم غيّر مجلداتها."),
        None,
        &[Folder],
        "Refusing to point a folder at other files (another device folder, Drive folder or vault) while it syncs. `{folder}` is the pair's name. The words say \"folders\" because the change is to its device folder or its Drive folder.",
    ),
    e(
        "pair.bad_rule",
        Forms::single("Wasl can't read the rule {other}. Correct it or delete it."),
        Forms::single("لا يستطيع وصل قراءة القاعدة {other}. صححها أو احذفها."),
        None,
        &[Other],
        "Saving a folder with an ordered ignore rule that isn't valid. `{other}` is the rule.",
    ),
    e(
        "pair.agent_changes",
        Forms::single(
            "This folder has an agent's changes waiting for your review. Accept or revert them in the Wasl app first.",
        ),
        Forms::single(
            "لدى هذا المجلد تغييرات من وكيل بانتظار مراجعتك. اقبلها أو تراجع عنها في تطبيق وصل أولًا.",
        ),
        Some(Review),
        &[],
        "Refusing to remove a folder, or point it at other files, while an agent's changes on it wait. Review is where the person accepts or reverts them.",
    ),
    // Adding Google Drive to a folder that syncs with devices only.
    e(
        "pair.has_drive",
        Forms::single("{folder} already syncs with Google Drive."),
        Forms::single("{folder} يتزامن مع Google Drive بالفعل."),
        None,
        &[Folder],
        "Refusing to add Google Drive to a folder that already syncs with it. `{folder}` is the synced folder's name.",
    ),
    e(
        "pair.drive_syncing",
        Forms::single("{folder} is syncing right now. Let it finish or stop it, then add Google Drive."),
        Forms::single("{folder} قيد المزامنة الآن. دعه ينتهِ أو أوقفه، ثم أضف Google Drive."),
        None,
        &[Folder],
        "Refusing to add Google Drive to a folder while it syncs. `{folder}` is the synced folder's name.",
    ),
    e(
        "pair.drive_agent_changes",
        Forms::single(
            "{folder} has an agent's changes waiting for your review. Accept or revert them, then add Google Drive.",
        ),
        Forms::single(
            "في {folder} تغييرات من وكيل بانتظار مراجعتك. اقبلها أو تراجع عنها، ثم أضف Google Drive.",
        ),
        Some(Review),
        &[Folder],
        "Refusing to add Google Drive to a folder while an agent's changes on it wait. Review is where the person accepts or reverts them.",
    ),
    e(
        "pair.drive_signed_out",
        Forms::single(
            "Wasl isn't signed in to this Google account. Sign in, then add Google Drive to {folder}.",
        ),
        Forms::single("لم يُسجَّل دخول وصل إلى حساب Google هذا. سجّل الدخول، ثم أضف Google Drive إلى {folder}."),
        Some(SignInAgain),
        &[Folder],
        "Refusing to add Google Drive to a folder when the chosen account isn't signed in, or its sign-in has ended.",
    ),
    e(
        "pair.drive_no_access",
        Forms::single(
            "This Google account can't open the Drive folder you chose. It may be deleted or not shared with this account. Choose another Drive folder.",
        ),
        Forms::single(
            "لا يستطيع حساب Google هذا فتح مجلد Drive الذي اخترته. ربما حُذف أو لم يُشارَك مع هذا الحساب. اختر مجلدًا آخر على Drive.",
        ),
        None,
        &[],
        "Refusing to add Google Drive to a folder when the account can't open the chosen Drive folder: gone, in the bin, not shared with it, or access to Drive wasn't given.",
    ),
    e(
        "pair.drive_overlaps",
        Forms::single(
            "{folder} on Drive is the same as, inside or around the Drive folder Wasl already syncs as {other}. Choose another Drive folder.",
        ),
        Forms::single(
            "المجلد {folder} على Drive هو نفسه مجلد Drive الذي يزامنه وصل باسم {other} أو داخله أو حوله. اختر مجلدًا آخر على Drive.",
        ),
        None,
        &[Folder, Other],
        "Refusing a Drive folder that another synced folder on this device uses. `{folder}` is the chosen Drive folder; `{other}` is the other synced folder's name.",
    ),
    // ---- refusing to accept another device's offer (ADR-0001): `{folder}` is the pair on this device.
    e(
        "pair.offer_synced",
        Forms::single(
            "{folder} already syncs the offered folder on this device. Open it to change how it syncs.",
        ),
        Forms::single("{folder} يزامن المجلد المعروض على هذا الجهاز بالفعل. افتحه لتغيير طريقة مزامنته."),
        None,
        &[Folder],
        "Refusing to accept an offer of a folder a pair here already syncs. `{folder}` is that pair's name.",
    ),
    e(
        "pair.offer_syncing",
        Forms::single(
            "{folder} is syncing right now. Let it finish or stop it, then accept the offer again.",
        ),
        Forms::single("{folder} قيد المزامنة الآن. دعها تنتهِ أو أوقفها، ثم اقبل العرض من جديد."),
        None,
        &[Folder],
        "Refusing to accept an offer onto a folder while it syncs. `{folder}` is the pair's name.",
    ),
    // ---- reaching the engine (the CLI and apps talk to a background program)
    e(
        "daemon.not_running",
        Forms::single("Wasl isn't running. Start it with: wasl daemon start"),
        Forms::single("وصل لا يعمل. شغّله بالأمر: wasl daemon start"),
        None,
        &[],
        "The command line couldn't find the background program. The command stays in English.",
    ),
    e(
        "daemon.untrusted",
        Forms::single("The program answering is not this user's Wasl."),
        Forms::single("البرنامج الذي يجيب ليس وصل الخاص بهذا المستخدم."),
        None,
        &[],
        "Whatever answers on Wasl's local address didn't prove it is this user's Wasl.",
    ),
    e(
        "daemon.client_needs_update",
        Forms::single(
            "This Wasl is older than the one running in the background, so they can't talk to each other. Update Wasl.",
        ),
        Forms::single("هذا الإصدار من وصل أقدم من الذي يعمل في الخلفية، لذلك لا يستطيعان التخاطب. حدّث وصل."),
        Some(UpdateWasl),
        &[],
        "The command line or app speaks only older protocol versions than the background program. Details says which side is behind.",
    ),
    e(
        "daemon.daemon_needs_update",
        Forms::single(
            "The Wasl running in the background is older than this one, so they can't talk to each other. Update Wasl and start it again.",
        ),
        Forms::single(
            "وصل العامل في الخلفية أقدم من هذا الإصدار، لذلك لا يستطيعان التخاطب. حدّث وصل وأعد تشغيله.",
        ),
        Some(UpdateWasl),
        &[],
        "The background program speaks only older protocol versions than the command line or app. Details says which side is behind.",
    ),
    e(
        "daemon.connection_lost",
        Forms::single("Lost the connection to Wasl. Try again."),
        Forms::single("انقطع الاتصال بوصل. حاول مجددًا."),
        Some(Retry),
        &[],
        "The link to the background program broke in the middle of a request.",
    ),
    e(
        "refused.path_not_full",
        Forms::single("{file} is not a full path. Give the whole path, starting from the drive or the root."),
        Forms::single("{file} ليس مسارًا كاملًا. اكتب المسار كله بدءًا من القرص أو الجذر."),
        None,
        &[File],
        "A command was given a relative path.",
    ),
    e(
        "refused.path_not_synced",
        Forms::single("{file} is not in a folder Wasl syncs."),
        Forms::single("{file} ليس في مجلد يزامنه وصل."),
        None,
        &[File],
        "A command about a file that is outside every synced folder.",
    ),
    e(
        "refused.stop_changed",
        Forms::single("This changed while you were looking. Look again."),
        Forms::single("تغيّر هذا وأنت تنظر إليه. انظر مرة أخرى."),
        None,
        &[],
        "An answer to a question about deletions that is another question by now. Nothing was approved or restored.",
    ),
    e(
        "refused.devices_off",
        Forms::single("Device sync is off on this computer."),
        Forms::single("المزامنة بين الأجهزة متوقفة على هذا الحاسوب."),
        None,
        &[],
        "A device command while device sync is off.",
    ),
    e(
        "refused.device_name_empty",
        Forms::single("Type a name for this device."),
        Forms::single("اكتب اسمًا لهذا الجهاز."),
        None,
        &[],
        "Naming this computer or phone with nothing in the name.",
    ),
    e(
        "refused.device_name_long",
        Forms::single("That name is too long. Type a shorter one."),
        Forms::single("هذا الاسم طويل. اكتب اسمًا أقصر."),
        None,
        &[],
        "Naming this computer or phone with more than a device name can hold.",
    ),
    e(
        "syncthing.bad_pattern",
        Forms::single(
            "Syncthing can't read this rule either, so it wasn't carried over. Correct it or delete it.",
        ),
        Forms::single("لا يستطيع Syncthing قراءة هذه القاعدة أيضًا، لذا لم تُنقل. صححها أو احذفها."),
        None,
        &[],
        "A line of `.stignore` that isn't a valid pattern.",
    ),
    e(
        "syncthing.include_missing",
        Forms::single("The file this line includes isn't in the folder, so its rules weren't carried over."),
        Forms::single("الملف الذي يضمّه هذا السطر ليس في المجلد، لذا لم تُنقل قواعده."),
        None,
        &[],
        "`#include` in `.stignore` of a file that isn't there.",
    ),
    e(
        "syncthing.include_outside",
        Forms::single(
            "This line includes a file outside the folder. Copy its rules into .stignore to carry them over.",
        ),
        Forms::single("يضمّ هذا السطر ملفًا خارج المجلد. انسخ قواعده إلى .stignore حتى تُنقل."),
        None,
        &[],
        "`#include` in `.stignore` of a file outside the synced folder.",
    ),
    e(
        "syncthing.include_twice",
        Forms::single("This file is already included, so its rules were carried over once."),
        Forms::single("هذا الملف مضموم من قبل، لذا نُقلت قواعده مرة واحدة."),
        None,
        &[],
        "`#include` in `.stignore` of a file a second time.",
    ),
    e(
        "syncthing.unreadable",
        Forms::single("Wasl can't read this file, so its rules weren't carried over."),
        Forms::single("لا يستطيع وصل قراءة هذا الملف، لذا لم تُنقل قواعده."),
        None,
        &[],
        "`.stignore`, or a file it includes, that is too large, isn't text or is a link.",
    ),
    e(
        "syncthing.bad_escape",
        Forms::single(
            "This line doesn't name one escape character at the top of the file, so it was left out.",
        ),
        Forms::single("لا يحدد هذا السطر رمز إفلات واحدًا في أول الملف، لذا تُرك."),
        None,
        &[],
        "An `#escape=` line in `.stignore` that Syncthing refuses.",
    ),
    e(
        "syncthing.too_many",
        Forms::single("This folder has more rules than Wasl can carry over, so this one was left out."),
        Forms::single("في هذا المجلد قواعد أكثر مما يستطيع وصل نقله، لذا تُركت هذه القاعدة."),
        None,
        &[],
        "A line of `.stignore` past the most rules a folder can hold.",
    ),
    e(
        "syncthing.keeps_ignored",
        Forms::single(
            "This rule was carried over. Wasl doesn't delete ignored files, so a deleted folder that still holds some stays.",
        ),
        Forms::single(
            "نُقلت هذه القاعدة. لا يحذف وصل الملفات المتجاهَلة، لذا يبقى المجلد المحذوف الذي ما زال يحتوي على بعضها.",
        ),
        None,
        &[],
        "A `(?d)` rule in `.stignore`: carried over without the permission to delete.",
    ),
    e(
        "refused.bad_share_code",
        Forms::single("That is not a share code. Copy the whole code and try again."),
        Forms::single("هذا ليس رمز مشاركة. انسخ الرمز كاملًا ثم أعد المحاولة."),
        None,
        &[],
        "Joining a folder with a code that cannot be read.",
    ),
    e(
        "refused.share_code_damaged",
        Forms::single("This folder's share code is damaged. Stop sharing it and share it again."),
        Forms::single("رمز مشاركة هذا المجلد تالف. أوقف مشاركته ثم شاركه من جديد."),
        None,
        &[],
        "The stored code of a shared folder cannot be read.",
    ),
    e(
        "refused.bin_changed",
        Forms::one_other(
            "The bin changed since you looked: it now holds {count} item. Nothing was deleted. Look again, then empty it.",
            "The bin changed since you looked: it now holds {count} items. Nothing was deleted. Look again, then empty it.",
        ),
        Forms::six(
            "تغيّرت السلة منذ أن نظرت إليها: لم يعد فيها شيء. لم يُحذف شيء.",
            "تغيّرت السلة منذ أن نظرت إليها: فيها الآن عنصر واحد. لم يُحذف شيء. راجعها ثم أفرغها.",
            "تغيّرت السلة منذ أن نظرت إليها: فيها الآن عنصران. لم يُحذف شيء. راجعها ثم أفرغها.",
            "تغيّرت السلة منذ أن نظرت إليها: فيها الآن {count} عناصر. لم يُحذف شيء. راجعها ثم أفرغها.",
            "تغيّرت السلة منذ أن نظرت إليها: فيها الآن {count} عنصرًا. لم يُحذف شيء. راجعها ثم أفرغها.",
            "تغيّرت السلة منذ أن نظرت إليها: فيها الآن {count} عنصر. لم يُحذف شيء. راجعها ثم أفرغها.",
        ),
        None,
        &[Count],
        "Emptying the bin was asked for with the number of items shown, and the bin holds another number now. {count} is what it holds now.",
    ),
    e(
        "refused.share_in_use",
        Forms::single("A folder on this computer already syncs that share. Open it to change how it syncs."),
        Forms::single("يوجد على هذا الحاسوب مجلد يزامن هذه المشاركة بالفعل. افتحه لتغيير طريقة مزامنته."),
        None,
        &[],
        "Accepting or joining a share this computer already has.",
    ),
    e(
        "refused.cant_use_folder",
        Forms::single("Wasl can't use {folder}. Choose another folder."),
        Forms::single("لا يستطيع وصل استخدام {folder}. اختر مجلدًا آخر."),
        None,
        &[Folder],
        "The folder picked for an accepted offer cannot be made.",
    ),
    e(
        "refused.no_drive_folder_named",
        Forms::single("There is no folder named {file} in {folder} on Drive."),
        Forms::single("لا يوجد مجلد باسم {file} داخل {folder} على Drive."),
        None,
        &[File, Folder],
        "A Drive path that names a missing folder. `{file}` is the missing name, `{folder}` the folder searched.",
    ),
    e(
        "refused.no_session",
        Forms::single("Say which session to end."),
        Forms::single("حدّد الجلسة التي تريد إنهاءها."),
        None,
        &[],
        "Ending an agent session without naming it.",
    ),
    e(
        "refused.agent_cant_accept",
        Forms::single("Agents can't accept changes. Accept them in the Wasl app or in your own terminal."),
        Forms::single("لا يستطيع الوكلاء قبول التغييرات. اقبلها من تطبيق وصل أو من طرفيتك."),
        None,
        &[],
        "An agent tried to accept its own changes.",
    ),
    e(
        "refused.needs_app",
        Forms::single(
            "Accepting an agent's changes needs the Wasl app, which shows the confirmation. Install or open it, then accept again.",
        ),
        Forms::single(
            "قبول تغييرات الوكيل يحتاج إلى تطبيق وصل الذي يعرض التأكيد. ثبّته أو افتحه ثم اقبل من جديد.",
        ),
        None,
        &[],
        "Accept was asked for and no app can show the confirmation.",
    ),
    e(
        "refused.confirm_waiting",
        Forms::single(
            "Another agent's changes are waiting for you to confirm in the Wasl app. Answer that first.",
        ),
        Forms::single("تغييرات وكيل آخر تنتظر تأكيدك في تطبيق وصل. أجب عليها أولًا."),
        None,
        &[],
        "Only one confirmation waits at a time.",
    ),
    e(
        "refused.confirm_cooling",
        Forms::single("A confirmation was just refused. Wait a moment before asking again."),
        Forms::single("رُفض تأكيد قبل قليل. انتظر لحظة ثم أعد الطلب."),
        None,
        &[],
        "Asking again too soon after a refused confirmation.",
    ),
    e(
        "refused.account_has_views",
        Forms::single("This account still has views. Remove them first."),
        Forms::single("ما زالت لهذا الحساب عروض. أزلها أولًا."),
        None,
        &[],
        "Removing a Google account that views still use.",
    ),
    e(
        "refused.account_has_pairs",
        Forms::single("This account still has synced folders. Remove them first."),
        Forms::single("ما زالت لهذا الحساب مجلدات متزامنة. أزلها أولًا."),
        None,
        &[],
        "Removing a Google account that synced folders still use.",
    ),
    e(
        "refused.bad_device_id",
        Forms::single("That is not a device ID."),
        Forms::single("هذا ليس معرّف جهاز."),
        None,
        &[],
        "A command naming a device with an unreadable ID.",
    ),
    e(
        "refused.remove_self",
        Forms::single("To remove this computer, remove it from another of your devices."),
        Forms::single("لإزالة هذا الحاسوب، أزله من جهاز آخر من أجهزتك."),
        None,
        &[],
        "Trying to remove this computer from the group on itself.",
    ),
    e(
        "refused.address_not_found",
        Forms::single(
            "Can't find {device}. Check the address and that both devices are on the same network.",
        ),
        Forms::single("تعذّر العثور على {device}. تحقق من العنوان ومن أن الجهازين على الشبكة نفسها."),
        None,
        &[Device],
        "Connecting to an address that cannot be resolved. `{device}` is the address typed.",
    ),
    e(
        "refused.group_unreachable",
        Forms::single(
            "Couldn't reach a device of your group at {device}. Check that Wasl is open there and both are on the same network.",
        ),
        Forms::single(
            "تعذّر الوصول إلى جهاز من مجموعتك على {device}. تأكد أن وصل مفتوح هناك وأن الجهازين على الشبكة نفسها.",
        ),
        None,
        &[Device],
        "Connecting by address found no device of the group. `{device}` is the address typed.",
    ),
    e(
        "refused.not_group_member",
        Forms::single("That device is not in your group. Add it first."),
        Forms::single("هذا الجهاز ليس في مجموعتك. أضفه أولًا."),
        None,
        &[],
        "A command naming a device that is not in the group.",
    ),
    e(
        "refused.no_pair",
        Forms::single("That synced folder is not on this computer."),
        Forms::single("هذا المجلد المتزامن غير موجود على هذا الحاسوب."),
        None,
        &[],
        "A command naming a folder pair that does not exist.",
    ),
    e(
        "refused.no_view",
        Forms::single("That view is not on this computer."),
        Forms::single("هذا العرض غير موجود على هذا الحاسوب."),
        None,
        &[],
        "A command naming a view that does not exist.",
    ),
    e(
        "refused.view_needs_name",
        Forms::single("A view needs a name."),
        Forms::single("يحتاج العرض إلى اسم."),
        None,
        &[],
        "Creating a view without a name.",
    ),
    e(
        "refused.view_needs_folder",
        Forms::single("Choose a Google account and a Drive folder."),
        Forms::single("اختر حساب Google ومجلدًا على Drive."),
        None,
        &[],
        "Creating a view without choosing where it comes from.",
    ),
    e(
        "refused.view_whole_drive",
        Forms::single("A view can't be a whole drive. Choose a folder in it."),
        Forms::single("لا يمكن أن يكون العرض قرصًا كاملًا. اختر مجلدًا داخله."),
        None,
        &[],
        "Creating a view of a whole drive.",
    ),
    e(
        "refused.view_folder_unusable",
        Forms::single("Wasl can't use {folder} for this view. Choose another folder."),
        Forms::single("لا يستطيع وصل استخدام {folder} لهذا العرض. اختر مجلدًا آخر."),
        None,
        &[Folder],
        "The folder picked for a view cannot be used.",
    ),
    e(
        "refused.view_cache",
        Forms::single(
            "The view's cache can't be opened. Check the free space on this computer and try again.",
        ),
        Forms::single("تعذّر فتح ذاكرة العرض المؤقتة. تحقق من المساحة المتاحة على هذا الحاسوب وأعد المحاولة."),
        Some(Retry),
        &[],
        "The local cache of a view fails to open.",
    ),
    e(
        "refused.view_off",
        Forms::single("{folder} is turned off. Turn it on first."),
        Forms::single("{folder} متوقف. شغّله أولًا."),
        None,
        &[Folder],
        "A command on a view that is turned off. `{folder}` is the view name.",
    ),
    e(
        "refused.not_in_view",
        Forms::single("{file} isn't in this view on Drive."),
        Forms::single("{file} غير موجود في هذا العرض على Drive."),
        None,
        &[File],
        "A file asked for that the view does not hold.",
    ),
    e(
        "refused.already_watched",
        Forms::single("{folder} is watched already."),
        Forms::single("{folder} مراقَب بالفعل."),
        None,
        &[Folder],
        "Watching a folder twice.",
    ),
    e(
        "refused.bad_ignore_pattern",
        Forms::single("{file} is not an ignore pattern. Fix it and try again."),
        Forms::single("{file} ليس نمط تجاهل صالحًا. صحّحه وأعد المحاولة."),
        None,
        &[File],
        "An ignore rule that cannot be read. `{file}` is the pattern.",
    ),
    e(
        "refused.no_watch",
        Forms::single("That watched folder is not on this computer."),
        Forms::single("هذا المجلد المراقَب غير موجود على هذا الحاسوب."),
        None,
        &[],
        "A command naming a watched folder that does not exist.",
    ),
    e(
        "refused.session_not_open",
        Forms::single("That agent session is not open."),
        Forms::single("جلسة الوكيل هذه غير مفتوحة."),
        None,
        &[],
        "A command on a session that has ended or never started.",
    ),
    e(
        "vault.unknown",
        Forms::single("This computer doesn't have that vault."),
        Forms::single("هذه الخزنة غير موجودة على هذا الحاسوب."),
        None,
        &[],
        "A command naming a vault this computer does not know.",
    ),
    e(
        "vault.needs_name",
        Forms::single("A vault needs a name."),
        Forms::single("تحتاج الخزنة إلى اسم."),
        None,
        &[],
        "Creating a vault without a name.",
    ),
    e(
        "vault.bad_name",
        Forms::single("A vault's name can't contain / or \\."),
        Forms::single("لا يمكن أن يحتوي اسم الخزنة على / أو \\."),
        None,
        &[],
        "Creating a vault with a name that is not a folder name.",
    ),
    e(
        "vault.passphrase_missing",
        Forms::single("Type the vault's passphrase."),
        Forms::single("اكتب عبارة مرور الخزنة."),
        None,
        &[],
        "An empty passphrase.",
    ),
    e(
        "vault.wrong_passphrase",
        Forms::single("Wrong passphrase for this vault. Type it again."),
        Forms::single("عبارة المرور غير صحيحة لهذه الخزنة. اكتبها من جديد."),
        Some(UnlockVault),
        &[],
        "Unlocking with the wrong passphrase.",
    ),
    e(
        "vault.damaged",
        Forms::single(
            "This vault's vault.json is damaged or can't be read, so Wasl didn't open it. Restore vault.json from Drive's version history.",
        ),
        Forms::single(
            "ملف vault.json لهذه الخزنة تالف أو لا يمكن قراءته، فلم يفتحها وصل. استعد الملف من سجل الإصدارات في Drive.",
        ),
        None,
        &[],
        "The vault manifest cannot be used.",
    ),
    e(
        "vault.not_a_vault",
        Forms::single("{folder} isn't a vault: it has no vault.json. Choose a vault's folder."),
        Forms::single("{folder} ليس خزنة، إذ لا يحتوي على vault.json. اختر مجلد خزنة."),
        None,
        &[Folder],
        "A plain folder where a vault is expected.",
    ),
    e(
        "vault.not_kept_unlocked",
        Forms::single(
            "{folder} can't be kept unlocked on this computer. Check the system keychain and unlock it again.",
        ),
        Forms::single(
            "تعذّر إبقاء الخزنة {folder} مفتوحة على هذا الحاسوب. تحقق من سلسلة مفاتيح النظام ثم افتحها من جديد.",
        ),
        Some(UnlockVault),
        &[Folder],
        "The system keychain refused the vault key. `{folder}` is the vault name.",
    ),
    e(
        "vault.locked",
        Forms::single("This vault is locked. Unlock it with its passphrase."),
        Forms::single("هذه الخزنة مقفلة. افتحها بعبارة مرورها."),
        Some(UnlockVault),
        &[],
        "Something needed the vault keys while it is locked.",
    ),
    e(
        "vault.keys_damaged",
        Forms::single(
            "This vault's keys on this computer can't be used. Lock the vault and unlock it again.",
        ),
        Forms::single("تعذّر استخدام مفاتيح هذه الخزنة على هذا الحاسوب. اقفلها ثم افتحها من جديد."),
        Some(UnlockVault),
        &[],
        "The keychain holds something that is not the vault keys.",
    ),
    e(
        "vault.keys_unreadable",
        Forms::single(
            "The system's keychain couldn't be read just now, so this vault's keys can't be used. Try again in a moment.",
        ),
        Forms::single(
            "تعذّرت قراءة سلسلة مفاتيح النظام الآن، فلا يمكن استخدام مفاتيح هذه الخزنة. أعد المحاولة بعد قليل.",
        ),
        Some(Retry),
        &[],
        "The system keychain, where a vault's keys are kept, could not be read this time.",
    ),
    e(
        "vault.check_failed",
        Forms::single(
            "Wasl couldn't check whether {folder} on Drive is an encrypted vault, so it stopped there. Try again when Drive can be reached.",
        ),
        Forms::single(
            "تعذّر على وصل التحقق مما إذا كان {folder} على Drive خزنة مشفّرة، فتوقف هنا. أعد المحاولة عند الوصول إلى Drive.",
        ),
        Some(Retry),
        &[Folder],
        "Drive did not answer while checking for a vault.",
    ),
    e(
        "vault.folder_unknown",
        Forms::single("Wasl doesn't know where {folder} is on Drive. Unlock it from its folder first."),
        Forms::single("لا يعرف وصل مكان الخزنة {folder} على Drive. افتحها من مجلدها أولًا."),
        None,
        &[Folder],
        "A vault whose Drive folder was never recorded. `{folder}` is the vault name.",
    ),
    e(
        "vault.upgrade_same_folder",
        Forms::single("The upgraded vault needs a new Drive folder, not the vault's own."),
        Forms::single("تحتاج الخزنة المُرقّاة إلى مجلد جديد على Drive غير مجلدها."),
        None,
        &[],
        "Upgrading a vault into itself.",
    ),
    e(
        "vault.unlock_first",
        Forms::single("Unlock {folder} on this computer before upgrading it."),
        Forms::single("افتح الخزنة {folder} على هذا الحاسوب قبل ترقيتها."),
        Some(UnlockVault),
        &[Folder],
        "Upgrading a locked vault. `{folder}` is the vault name.",
    ),
    e(
        "vault.folder_not_empty",
        Forms::single("{folder} already holds files. Choose an empty folder for the vault."),
        Forms::single("{folder} يحتوي على ملفات بالفعل. اختر مجلدًا فارغًا للخزنة."),
        None,
        &[Folder],
        "The folder for a new or upgraded vault is in use.",
    ),
    e(
        "pair.already_open",
        Forms::single("A device is already being added. Finish or cancel that first."),
        Forms::single("توجد عملية إضافة جهاز مفتوحة. أكملها أو ألغها أولًا."),
        None,
        &[],
        "Starting a second pairing.",
    ),
    e(
        "pair.no_network",
        Forms::single(
            "This computer has no network address other devices could reach. Connect it to a network and try again.",
        ),
        Forms::single(
            "ليس لهذا الحاسوب عنوان شبكة تستطيع الأجهزة الأخرى الوصول إليه. صِله بشبكة وأعد المحاولة.",
        ),
        Some(Retry),
        &[],
        "Adding a device while offline.",
    ),
    e(
        "pair.bad_address",
        Forms::single("{device} is not an address like 192.168.1.5:4242."),
        Forms::single("{device} ليس عنوانًا على صورة 192.168.1.5:4242."),
        None,
        &[Device],
        "A typed address that cannot be read. `{device}` is what was typed.",
    ),
    e(
        "pair.tailscale_off",
        Forms::single(
            "Tailscale isn't on here. Turn it on and try again, or choose another way to reach this device.",
        ),
        Forms::single(
            "Tailscale غير مفعّل هنا. فعّله وأعد المحاولة، أو اختر طريقة أخرى للوصول إلى هذا الجهاز.",
        ),
        Some(Retry),
        &[],
        "Making a code to add a device over Tailscale while Tailscale is off on this device.",
    ),
    e(
        "pair.not_at_home",
        Forms::single(
            "This device isn't on a home network now. Connect it to one and try again, or choose another way to reach it.",
        ),
        Forms::single(
            "هذا الجهاز غير متصل بشبكة منزلية الآن. صِله بواحدة وأعد المحاولة، أو اختر طريقة أخرى للوصول إليه.",
        ),
        Some(Retry),
        &[],
        "Making a code to add a device over the home network while this device is on none.",
    ),
    e(
        "pair.address_too_far",
        Forms::single(
            "{device} is outside your home network and Tailscale, so a new device can't be added there.",
        ),
        Forms::single("{device} خارج شبكة منزلك وخارج Tailscale، لذلك لا يمكن إضافة جهاز جديد عبره."),
        None,
        &[Device],
        "Making a code with a typed address on the internet while no folder uses the internet. `{device}` is the address.",
    ),
    e(
        "pair.address_needs_internet",
        Forms::single(
            "{device} is outside your home network and Tailscale. Type an address on your home network or its Tailscale address.",
        ),
        Forms::single(
            "{device} خارج شبكة منزلك وخارج Tailscale. اكتب عنوانًا على شبكة منزلك، أو عنوانه في Tailscale.",
        ),
        None,
        &[Device],
        "Saving a typed address on the internet for a folder that is kept to the home network. `{device}` is the address.",
    ),
    e(
        "plan.held_delete_drive",
        Forms::one_other(
            "This sync would delete {count} file on Drive, so Wasl stopped to ask. Drive keeps it until you decide.",
            "This sync would delete {count} files on Drive, so Wasl stopped to ask. Drive keeps them until you decide.",
        ),
        Forms::six(
            "لن تحذف هذه المزامنة أي ملف على Drive، لكن وصل توقف ليسألك.",
            "ستحذف هذه المزامنة ملفًا واحدًا على Drive، فتوقف وصل ليسألك. يبقى الملف على Drive حتى تقرر.",
            "ستحذف هذه المزامنة ملفين على Drive، فتوقف وصل ليسألك. يبقيان على Drive حتى تقرر.",
            "ستحذف هذه المزامنة {count} ملفات على Drive، فتوقف وصل ليسألك. تبقى على Drive حتى تقرر.",
            "ستحذف هذه المزامنة {count} ملفًا على Drive، فتوقف وصل ليسألك. تبقى على Drive حتى تقرر.",
            "ستحذف هذه المزامنة {count} ملف على Drive، فتوقف وصل ليسألك. تبقى على Drive حتى تقرر.",
        ),
        Some(Review),
        &[Count],
        "A first look at a held sync: it would delete `{count}` files on Drive.",
    ),
    e(
        "plan.held_delete_device",
        Forms::one_other(
            "This sync would delete {count} file on this device, so Wasl stopped to ask. This device keeps it until you decide.",
            "This sync would delete {count} files on this device, so Wasl stopped to ask. This device keeps them until you decide.",
        ),
        Forms::six(
            "لن تحذف هذه المزامنة أي ملف على هذا الجهاز، لكن وصل توقف ليسألك.",
            "ستحذف هذه المزامنة ملفًا واحدًا على هذا الجهاز، فتوقف وصل ليسألك. يبقى الملف على الجهاز حتى تقرر.",
            "ستحذف هذه المزامنة ملفين على هذا الجهاز، فتوقف وصل ليسألك. يبقيان على الجهاز حتى تقرر.",
            "ستحذف هذه المزامنة {count} ملفات على هذا الجهاز، فتوقف وصل ليسألك. تبقى على الجهاز حتى تقرر.",
            "ستحذف هذه المزامنة {count} ملفًا على هذا الجهاز، فتوقف وصل ليسألك. تبقى على الجهاز حتى تقرر.",
            "ستحذف هذه المزامنة {count} ملف على هذا الجهاز، فتوقف وصل ليسألك. تبقى على الجهاز حتى تقرر.",
        ),
        Some(Review),
        &[Count],
        "A held sync that would delete `{count}` files on this device.",
    ),
    e(
        "plan.held_empty_folder",
        Forms::single(
            "The folder on this device is empty but was synced before, so Wasl won't empty Drive to match it. Look at the changes first.",
        ),
        Forms::single(
            "المجلد على هذا الجهاز فارغ مع أنه زومن من قبل، لذلك لن يُفرغ وصل Drive ليطابقه. راجع التغييرات أولًا.",
        ),
        Some(Review),
        &[],
        "A held sync: the local folder is empty.",
    ),
    e(
        "plan.held_empty_drive",
        Forms::single(
            "The Drive folder is empty but was synced before, so Wasl won't empty this device's folder to match it. Look at the changes first.",
        ),
        Forms::single(
            "مجلد Drive فارغ مع أنه زومن من قبل، لذلك لن يُفرغ وصل مجلد هذا الجهاز ليطابقه. راجع التغييرات أولًا.",
        ),
        Some(Review),
        &[],
        "A held sync: the Drive folder is empty.",
    ),
    e(
        "plan.held_delete_devices",
        Forms::one_other(
            "This sync would delete {count} file on your other devices, so Wasl stopped to ask. They keep it until you decide.",
            "This sync would delete {count} files on your other devices, so Wasl stopped to ask. They keep them until you decide.",
        ),
        Forms::six(
            "لن تحذف هذه المزامنة أي ملف على أجهزتك الأخرى، لكن وصل توقف ليسألك.",
            "ستحذف هذه المزامنة ملفًا واحدًا على أجهزتك الأخرى، فتوقف وصل ليسألك. يبقى الملف عليها حتى تقرر.",
            "ستحذف هذه المزامنة ملفين على أجهزتك الأخرى، فتوقف وصل ليسألك. يبقيان عليها حتى تقرر.",
            "ستحذف هذه المزامنة {count} ملفات على أجهزتك الأخرى، فتوقف وصل ليسألك. تبقى عليها حتى تقرر.",
            "ستحذف هذه المزامنة {count} ملفًا على أجهزتك الأخرى، فتوقف وصل ليسألك. تبقى عليها حتى تقرر.",
            "ستحذف هذه المزامنة {count} ملف على أجهزتك الأخرى، فتوقف وصل ليسألك. تبقى عليها حتى تقرر.",
        ),
        Some(Review),
        &[Count],
        "A held sync between devices: `{count}` files are gone here and would be deleted on the others.",
    ),
    e(
        "plan.held_empty_folder_devices",
        Forms::single(
            "The folder on this device is empty but was synced before, so Wasl won't empty it on your other devices to match. Look at the changes first.",
        ),
        Forms::single(
            "المجلد على هذا الجهاز فارغ مع أنه زومن من قبل، لذلك لن يُفرغه وصل على أجهزتك الأخرى ليطابقه. راجع التغييرات أولًا.",
        ),
        Some(Review),
        &[],
        "A held sync between devices: the folder here is empty.",
    ),
    e(
        "plan.held_empty_devices",
        Forms::single(
            "This folder was emptied on another device, so Wasl won't empty it here to match. Look at the changes first.",
        ),
        Forms::single("أُفرغ هذا المجلد على جهاز آخر، لذلك لن يُفرغه وصل هنا ليطابقه. راجع التغييرات أولًا."),
        Some(Review),
        &[],
        "A held sync between devices: the folder is empty on another device.",
    ),
    e(
        "plan.held_first_merge",
        Forms::single(
            "Both folders already have files. Look at what the first sync will do before it starts.",
        ),
        Forms::single("في المجلدين ملفات بالفعل. راجع ما ستفعله المزامنة الأولى قبل أن تبدأ."),
        Some(Review),
        &[],
        "A held first sync of two folders that both have files.",
    ),
    e(
        "vault.passphrase_short",
        Forms::one_other(
            "A vault's passphrase needs at least {count} character. Choose a longer one.",
            "A vault's passphrase needs at least {count} characters. Choose a longer one.",
        ),
        Forms::six(
            "يجب ألا تكون عبارة مرور الخزنة فارغة. اختر عبارة أطول.",
            "تحتاج عبارة مرور الخزنة إلى حرف واحد على الأقل. اختر عبارة أطول.",
            "تحتاج عبارة مرور الخزنة إلى حرفين على الأقل. اختر عبارة أطول.",
            "تحتاج عبارة مرور الخزنة إلى {count} أحرف على الأقل. اختر عبارة أطول.",
            "تحتاج عبارة مرور الخزنة إلى {count} حرفًا على الأقل. اختر عبارة أطول.",
            "تحتاج عبارة مرور الخزنة إلى {count} حرف على الأقل. اختر عبارة أطول.",
        ),
        None,
        &[Count],
        "A new vault with a passphrase that is too short. `{count}` is the minimum.",
    ),
    e(
        "refused.offer_gone",
        Forms::single(
            "That device no longer offers this folder. Ask on that device to share it with this one again.",
        ),
        Forms::single("لم يعد ذلك الجهاز يعرض هذا المجلد. اطلب منه أن يشاركه مع هذا الجهاز من جديد."),
        None,
        &[],
        "Accepting or declining an offer that is gone.",
    ),
    e(
        "refused.other_version_not_here",
        Forms::single(
            "The other version of {file} hasn't arrived on this device yet. Choose again after the next sync.",
        ),
        Forms::single("لم تصل النسخة الأخرى من {file} إلى هذا الجهاز بعد. اختر من جديد بعد المزامنة التالية."),
        None,
        &[File],
        "Refused choice for a file changed on two devices: the person wants to keep the other device's version, which is still on its way. Nothing was changed.",
    ),
    e(
        "refused.not_shared",
        Forms::single("This folder isn't shared with any device yet."),
        Forms::single("هذا المجلد غير مشارك مع أي جهاز بعد."),
        None,
        &[],
        "A sharing command on a folder that is shared with no device.",
    ),
    e(
        "refused.already_syncs_here",
        Forms::single("That folder already syncs here. Remove it here to stop it."),
        Forms::single("هذا المجلد يُزامَن هنا بالفعل. أزله من هنا لإيقافه."),
        None,
        &[],
        "Declining an offer for a folder that already syncs here.",
    ),
    e(
        "refused.pick_other_devices",
        Forms::single("A folder is always on this device. Pick other devices."),
        Forms::single("المجلد موجود على هذا الجهاز دائمًا. اختر أجهزة أخرى."),
        None,
        &[],
        "Sharing a folder with this device itself.",
    ),
    e(
        "refused.share_first",
        Forms::single("Share this folder with your devices first."),
        Forms::single("شارك هذا المجلد مع أجهزتك أولًا."),
        None,
        &[],
        "A sharing command before the folder is shared.",
    ),
    e(
        "refused.group_not_ready",
        Forms::single("That group doesn't list this computer yet. Try again in a moment."),
        Forms::single("هذه المجموعة لا تضم هذا الحاسوب بعد. أعد المحاولة بعد لحظة."),
        Some(Retry),
        &[],
        "Joining a group before it has added this computer.",
    ),
    e(
        "pair.none_waiting",
        Forms::single("No device is waiting to be added."),
        Forms::single("لا يوجد جهاز ينتظر إضافته."),
        None,
        &[],
        "Confirming when no pairing is open.",
    ),
    e(
        "refused.watch_whole_disk",
        Forms::single("{folder} is the top of a disk. Watch the folders an agent works in instead."),
        Forms::single("{folder} هو أعلى القرص. راقب المجلدات التي يعمل فيها الوكيل بدلًا منه."),
        None,
        &[Folder],
        "Watching a whole disk.",
    ),
    e(
        "refused.not_a_folder",
        Forms::single("{folder} is not a folder."),
        Forms::single("{folder} ليس مجلدًا."),
        None,
        &[Folder],
        "Watching something that is not a folder.",
    ),
    e(
        "refused.views_unsupported",
        Forms::single("This computer can't show views."),
        Forms::single("لا يستطيع هذا الحاسوب عرض العروض."),
        None,
        &[],
        "Views are not supported on this system.",
    ),
    e(
        "refused.view_overlaps",
        Forms::single(
            "{folder} is in or around {other}, which Wasl already uses. A view needs a folder of its own.",
        ),
        Forms::single("{folder} داخل {other} أو حوله، ووصل يستخدمه بالفعل. يحتاج العرض إلى مجلد خاص به."),
        None,
        &[Folder, Other],
        "A view folder that overlaps a synced folder or another view. `{other}` is its name.",
    ),
    e(
        "refused.view_not_empty",
        Forms::single("{folder} isn't empty. Choose a new or empty folder for the view."),
        Forms::single("{folder} ليس فارغًا. اختر مجلدًا جديدًا أو فارغًا للعرض."),
        None,
        &[Folder],
        "The folder picked for a view holds files.",
    ),
    e(
        "refused.not_waiting",
        Forms::single("Only changes that wait for you can be accepted. The agent session has to end first."),
        Forms::single("لا يمكن قبول إلا التغييرات التي تنتظرك. يجب أن تنتهي جلسة الوكيل أولًا."),
        None,
        &[],
        "Accepting a changeset that is not held.",
    ),
    e(
        "vault.already_a_vault",
        Forms::single("{folder} already holds a vault. Unlock it instead."),
        Forms::single("{folder} يحتوي على خزنة بالفعل. افتحها بدلًا من ذلك."),
        None,
        &[Folder],
        "Creating a vault where one already is.",
    ),
    e(
        "vault.already_newest",
        Forms::single("{folder} is already in the newest format."),
        Forms::single("{folder} بأحدث صيغة بالفعل."),
        None,
        &[Folder],
        "Upgrading a vault that needs none. `{folder}` is the vault name.",
    ),
    e(
        "vault.holds_other_vault",
        Forms::single("{folder} already holds another vault. Choose a new or empty folder."),
        Forms::single("{folder} يحتوي على خزنة أخرى بالفعل. اختر مجلدًا جديدًا أو فارغًا."),
        None,
        &[Folder],
        "The folder for an upgraded vault holds a different vault.",
    ),
    e(
        "refused.not_in_any_view",
        Forms::single("{file} isn't in a view."),
        Forms::single("{file} ليس داخل أي عرض."),
        None,
        &[File],
        "Keeping or freeing a file that no view holds.",
    ),
    e(
        "refused.view_not_showing",
        Forms::single("{folder} isn't showing its files right now. Open Wasl to see why."),
        Forms::single("لا يعرض {folder} ملفاته حاليًا. افتح وصل لمعرفة السبب."),
        None,
        &[Folder],
        "A view that is not mounted. `{folder}` is the view name.",
    ),
    e(
        "refused.watch_overlaps",
        Forms::single(
            "{folder} is in or around {other}, which is watched already. Stop watching that one first.",
        ),
        Forms::single("{folder} داخل {other} أو حوله، وهو مراقَب بالفعل. أوقف مراقبته أولًا."),
        None,
        &[Folder, Other],
        "Watching a folder that overlaps a watched one.",
    ),
    e(
        "refused.no_such_folder",
        Forms::single("Wasl can't open {folder}. Check that the folder is there and try again."),
        Forms::single("لا يستطيع وصل فتح {folder}. تأكد من وجود المجلد ثم أعد المحاولة."),
        None,
        &[Folder],
        "Watching a folder that is not there or cannot be read.",
    ),
    e(
        "refused.already_shared",
        Forms::single(
            "This folder is already shared with other devices. Choose another folder, or stop sharing this one first.",
        ),
        Forms::single("هذا المجلد مشارك مع أجهزة أخرى بالفعل. اختر مجلدًا آخر، أو أوقف مشاركة هذا أولًا."),
        None,
        &[],
        "Accepting an offer into a folder that is already shared.",
    ),
    e(
        "refused.agent_already_working",
        Forms::single("An agent is already working in this folder. End that session first."),
        Forms::single("يعمل وكيل في هذا المجلد بالفعل. أنهِ تلك الجلسة أولًا."),
        None,
        &[],
        "Starting a second agent session on the same files.",
    ),
    e(
        "refused.session_working",
        Forms::single("That agent session is still working. End it first."),
        Forms::single("جلسة الوكيل هذه ما زالت تعمل. أنهِها أولًا."),
        None,
        &[],
        "Deciding on changes before the session ended.",
    ),
    e(
        "refused.already_decided",
        Forms::single("These changes were already accepted or discarded."),
        Forms::single("سبق قبول هذه التغييرات أو تجاهلها."),
        None,
        &[],
        "Deciding on the same changes twice.",
    ),
    e(
        "refused.bad_agent_name",
        Forms::single("That agent name can't be used. Use letters, digits, dots, dashes or underscores."),
        Forms::single(
            "لا يمكن استخدام اسم الوكيل هذا. استخدم الحروف والأرقام والنقاط والشرطات العادية أو السفلية.",
        ),
        None,
        &[],
        "An agent name with other characters.",
    ),
    e(
        "refused.agent_changes_unavailable",
        Forms::single("Agent changes are not set up on this device."),
        Forms::single("تغييرات الوكلاء غير مُعدّة على هذا الجهاز."),
        None,
        &[],
        "An agent command where there is no agent folder.",
    ),
    e(
        "refused.session_not_pair",
        Forms::single("That agent session works in a watched folder, not a synced folder."),
        Forms::single("تعمل جلسة الوكيل هذه في مجلد مراقَب، لا في مجلد متزامن."),
        None,
        &[],
        "A command that needs a synced folder, given a watched-folder session.",
    ),
    e(
        "vault.check_failed_data",
        Forms::single(
            "Something in this vault on Drive didn't pass its check, so Wasl stopped. The details say what.",
        ),
        Forms::single("لم يجتز شيء في هذه الخزنة على Drive الفحص، فتوقف وصل. التفاصيل توضح ما هو."),
        None,
        &[],
        "A vault operation stopped on a damaged or unexpected item. The details carry the cause.",
    ),
    e(
        "plan.held_first_merge_removes_here",
        Forms::one_other(
            "Both folders already have files. The first sync would move {count} file that is only on this device to its bin. Look at it before it starts.",
            "Both folders already have files. The first sync would move {count} files that are only on this device to its bin. Look at it before it starts.",
        ),
        Forms::six(
            "في المجلدين ملفات بالفعل. ستنقل المزامنة الأولى صفر ملف موجود على هذا الجهاز فقط إلى سلة محذوفاته. راجعها قبل أن تبدأ.",
            "في المجلدين ملفات بالفعل. ستنقل المزامنة الأولى ملفًا واحدًا موجودًا على هذا الجهاز فقط إلى سلة محذوفاته. راجعها قبل أن تبدأ.",
            "في المجلدين ملفات بالفعل. ستنقل المزامنة الأولى ملفين موجودين على هذا الجهاز فقط إلى سلة محذوفاته. راجعها قبل أن تبدأ.",
            "في المجلدين ملفات بالفعل. ستنقل المزامنة الأولى {count} ملفات موجودةً على هذا الجهاز فقط إلى سلة محذوفاته. راجعها قبل أن تبدأ.",
            "في المجلدين ملفات بالفعل. ستنقل المزامنة الأولى {count} ملفًا موجودًا على هذا الجهاز فقط إلى سلة محذوفاته. راجعها قبل أن تبدأ.",
            "في المجلدين ملفات بالفعل. ستنقل المزامنة الأولى {count} ملف موجود على هذا الجهاز فقط إلى سلة محذوفاته. راجعها قبل أن تبدأ.",
        ),
        Some(Review),
        &[Count],
        "A held first sync of a mirror that removes files on this device.",
    ),
    e(
        "plan.held_first_merge_removes_drive",
        Forms::one_other(
            "Both folders already have files. The first sync would move {count} file that is only on Drive to Drive's bin. Look at it before it starts.",
            "Both folders already have files. The first sync would move {count} files that are only on Drive to Drive's bin. Look at it before it starts.",
        ),
        Forms::six(
            "في المجلدين ملفات بالفعل. ستنقل المزامنة الأولى صفر ملف موجود على Drive فقط إلى سلة محذوفات Drive. راجعها قبل أن تبدأ.",
            "في المجلدين ملفات بالفعل. ستنقل المزامنة الأولى ملفًا واحدًا موجودًا على Drive فقط إلى سلة محذوفات Drive. راجعها قبل أن تبدأ.",
            "في المجلدين ملفات بالفعل. ستنقل المزامنة الأولى ملفين موجودين على Drive فقط إلى سلة محذوفات Drive. راجعها قبل أن تبدأ.",
            "في المجلدين ملفات بالفعل. ستنقل المزامنة الأولى {count} ملفات موجودةً على Drive فقط إلى سلة محذوفات Drive. راجعها قبل أن تبدأ.",
            "في المجلدين ملفات بالفعل. ستنقل المزامنة الأولى {count} ملفًا موجودًا على Drive فقط إلى سلة محذوفات Drive. راجعها قبل أن تبدأ.",
            "في المجلدين ملفات بالفعل. ستنقل المزامنة الأولى {count} ملف موجود على Drive فقط إلى سلة محذوفات Drive. راجعها قبل أن تبدأ.",
        ),
        Some(Review),
        &[Count],
        "A held first sync of a mirror that removes files on Drive.",
    ),
    e(
        "refused.view_not_shown",
        Forms::single("Wasl isn't showing this view right now. Open Wasl to see why."),
        Forms::single("لا يعرض وصل هذا العرض حاليًا. افتح وصل لمعرفة السبب."),
        None,
        &[],
        "The file system extension asked about a view that is not mounted.",
    ),
    e(
        "refused.bad_port",
        Forms::single("Choose a port from 1024 to 65535."),
        Forms::single("اختر منفذًا من 1024 إلى 65535."),
        None,
        &[],
        "Setting the device port below the lowest one allowed.",
    ),
    // ---- notes, warnings and reasons of a plan (`plan_words`)
    e(
        "overall.off",
        Forms::single("Off"),
        Forms::single("غير مفعّل"),
        None,
        &[],
        "Short status of one folder the person turned off. Never the whole app's.",
    ),
    e(
        "note.folders_unreadable",
        Forms::one_other(
            "{count} folder on this device couldn't be read, so what is in there wasn't synced this time. Check that Wasl still has access: {file}",
            "{count} folders on this device couldn't be read, so what is in there wasn't synced this time. Check that Wasl still has access: {file}",
        ),
        Forms::six(
            "لم تتعذّر قراءة أي مجلد على هذا الجهاز، فلم تجرِ مزامنة ما هناك هذه المرة. تأكد من أن وصل ما زال مسموحًا له بالوصول: {file}",
            "تعذّرت قراءة مجلد واحد على هذا الجهاز، فلم تجرِ مزامنة ما هناك هذه المرة. تأكد من أن وصل ما زال مسموحًا له بالوصول: {file}",
            "تعذّرت قراءة مجلدين على هذا الجهاز، فلم تجرِ مزامنة ما هناك هذه المرة. تأكد من أن وصل ما زال مسموحًا له بالوصول: {file}",
            "تعذّرت قراءة {count} مجلدات على هذا الجهاز، فلم تجرِ مزامنة ما هناك هذه المرة. تأكد من أن وصل ما زال مسموحًا له بالوصول: {file}",
            "تعذّرت قراءة {count} مجلدًا على هذا الجهاز، فلم تجرِ مزامنة ما هناك هذه المرة. تأكد من أن وصل ما زال مسموحًا له بالوصول: {file}",
            "تعذّرت قراءة {count} مجلد على هذا الجهاز، فلم تجرِ مزامنة ما هناك هذه المرة. تأكد من أن وصل ما زال مسموحًا له بالوصول: {file}",
        ),
        Some(GrantAccessAgain),
        &[Count, File],
        "A line under a preview or in a run's report. {file} is up to five names, separated by commas; {count} is how many there are.",
    ),
    e(
        "note.files_unreadable",
        Forms::one_other(
            "{count} file on this device couldn't be read this time. It stays as it is on both sides until the next sync: {file}",
            "{count} files on this device couldn't be read this time. They stay as they are on both sides until the next sync: {file}",
        ),
        Forms::six(
            "لم تتعذّر قراءة أي ملف على هذا الجهاز هذه المرة. يبقى كل شيء كما هو على الطرفين حتى المزامنة التالية: {file}",
            "تعذّرت قراءة ملف واحد على هذا الجهاز هذه المرة. يبقى كل شيء كما هو على الطرفين حتى المزامنة التالية: {file}",
            "تعذّرت قراءة ملفين على هذا الجهاز هذه المرة. يبقى كل شيء كما هو على الطرفين حتى المزامنة التالية: {file}",
            "تعذّرت قراءة {count} ملفات على هذا الجهاز هذه المرة. يبقى كل شيء كما هو على الطرفين حتى المزامنة التالية: {file}",
            "تعذّرت قراءة {count} ملفًا على هذا الجهاز هذه المرة. يبقى كل شيء كما هو على الطرفين حتى المزامنة التالية: {file}",
            "تعذّرت قراءة {count} ملف على هذا الجهاز هذه المرة. يبقى كل شيء كما هو على الطرفين حتى المزامنة التالية: {file}",
        ),
        None,
        &[Count, File],
        "A line under a preview or in a run's report. {file} is up to five names, separated by commas; {count} is how many there are.",
    ),
    e(
        "note.folder_twice",
        Forms::one_other(
            "{count} folder wasn't synced, because Drive has another item with the same name in the same place. Wasl left what is in there alone on both sides. On Drive, rename one of them, or move everything into one and remove the other: {file}",
            "{count} folders weren't synced, because Drive has another item with the same name in the same place. Wasl left what is in there alone on both sides. On Drive, rename one of them, or move everything into one and remove the other: {file}",
        ),
        Forms::six(
            "لم يبقَ أي مجلد دون مزامنة، لأن على Drive عنصرًا آخر بالاسم نفسه في المكان نفسه. ترك وصل ما هناك كما هو على الطرفين. على Drive، غيّر اسم أحدهما، أو انقل كل شيء إلى أحدهما ثم احذف الآخر: {file}",
            "بقي مجلد واحد دون مزامنة، لأن على Drive عنصرًا آخر بالاسم نفسه في المكان نفسه. ترك وصل ما هناك كما هو على الطرفين. على Drive، غيّر اسم أحدهما، أو انقل كل شيء إلى أحدهما ثم احذف الآخر: {file}",
            "بقي مجلدان دون مزامنة، لأن على Drive عنصرًا آخر بالاسم نفسه في المكان نفسه. ترك وصل ما هناك كما هو على الطرفين. على Drive، غيّر اسم أحدهما، أو انقل كل شيء إلى أحدهما ثم احذف الآخر: {file}",
            "بقيت {count} مجلدات دون مزامنة، لأن على Drive عنصرًا آخر بالاسم نفسه في المكان نفسه. ترك وصل ما هناك كما هو على الطرفين. على Drive، غيّر اسم أحدهما، أو انقل كل شيء إلى أحدهما ثم احذف الآخر: {file}",
            "بقي {count} مجلدًا دون مزامنة، لأن على Drive عنصرًا آخر بالاسم نفسه في المكان نفسه. ترك وصل ما هناك كما هو على الطرفين. على Drive، غيّر اسم أحدهما، أو انقل كل شيء إلى أحدهما ثم احذف الآخر: {file}",
            "بقي {count} مجلد دون مزامنة، لأن على Drive عنصرًا آخر بالاسم نفسه في المكان نفسه. ترك وصل ما هناك كما هو على الطرفين. على Drive، غيّر اسم أحدهما، أو انقل كل شيء إلى أحدهما ثم احذف الآخر: {file}",
        ),
        None,
        &[Count, File],
        "A line under a preview or in a run's report. {file} is up to five names, separated by commas; {count} is how many there are.",
    ),
    e(
        "note.folder_twice_vault",
        Forms::one_other(
            "{count} folder wasn't synced, because Drive has another item with the same name in the same place. Wasl left what is in there alone on both sides. On Drive, put the one that came back in the bin again, and don't move files between them, because an encrypted file can't be read in another folder: {file}",
            "{count} folders weren't synced, because Drive has another item with the same name in the same place. Wasl left what is in there alone on both sides. On Drive, put the one that came back in the bin again, and don't move files between them, because an encrypted file can't be read in another folder: {file}",
        ),
        Forms::six(
            "لم يبقَ أي مجلد دون مزامنة، لأن على Drive عنصرًا آخر بالاسم نفسه في المكان نفسه. ترك وصل ما هناك كما هو على الطرفين. على Drive، أعد المجلد الذي رجع إلى سلة المحذوفات، ولا تنقل الملفات بينهما، لأن الملف المشفّر لا يُقرأ في مجلد آخر: {file}",
            "بقي مجلد واحد دون مزامنة، لأن على Drive عنصرًا آخر بالاسم نفسه في المكان نفسه. ترك وصل ما هناك كما هو على الطرفين. على Drive، أعد المجلد الذي رجع إلى سلة المحذوفات، ولا تنقل الملفات بينهما، لأن الملف المشفّر لا يُقرأ في مجلد آخر: {file}",
            "بقي مجلدان دون مزامنة، لأن على Drive عنصرًا آخر بالاسم نفسه في المكان نفسه. ترك وصل ما هناك كما هو على الطرفين. على Drive، أعد المجلد الذي رجع إلى سلة المحذوفات، ولا تنقل الملفات بينهما، لأن الملف المشفّر لا يُقرأ في مجلد آخر: {file}",
            "بقيت {count} مجلدات دون مزامنة، لأن على Drive عنصرًا آخر بالاسم نفسه في المكان نفسه. ترك وصل ما هناك كما هو على الطرفين. على Drive، أعد المجلد الذي رجع إلى سلة المحذوفات، ولا تنقل الملفات بينهما، لأن الملف المشفّر لا يُقرأ في مجلد آخر: {file}",
            "بقي {count} مجلدًا دون مزامنة، لأن على Drive عنصرًا آخر بالاسم نفسه في المكان نفسه. ترك وصل ما هناك كما هو على الطرفين. على Drive، أعد المجلد الذي رجع إلى سلة المحذوفات، ولا تنقل الملفات بينهما، لأن الملف المشفّر لا يُقرأ في مجلد آخر: {file}",
            "بقي {count} مجلد دون مزامنة، لأن على Drive عنصرًا آخر بالاسم نفسه في المكان نفسه. ترك وصل ما هناك كما هو على الطرفين. على Drive، أعد المجلد الذي رجع إلى سلة المحذوفات، ولا تنقل الملفات بينهما، لأن الملف المشفّر لا يُقرأ في مجلد آخر: {file}",
        ),
        None,
        &[Count, File],
        "A line under a preview or in a run's report. {file} is up to five names, separated by commas; {count} is how many there are. The folder syncs through a vault.",
    ),
    e(
        "note.same_name_on_drive",
        Forms::one_other(
            "{count} item on Drive wasn't synced, because another item in the same Drive folder has the same name. Rename or remove one of them on Drive, and the next sync picks it up: {file}",
            "{count} items on Drive weren't synced, because another item in the same Drive folder has the same name. Rename or remove one of each on Drive, and the next sync picks them up: {file}",
        ),
        Forms::six(
            "لم يبقَ أي عنصر على Drive دون مزامنة، لأن في مجلد Drive نفسه عنصرًا آخر بالاسم نفسه. غيّر اسم أحدهما على Drive أو احذفه، وستشمله المزامنة التالية: {file}",
            "بقي عنصر واحد على Drive دون مزامنة، لأن في مجلد Drive نفسه عنصرًا آخر بالاسم نفسه. غيّر اسم أحدهما على Drive أو احذفه، وستشمله المزامنة التالية: {file}",
            "بقي عنصران على Drive دون مزامنة، لأن في مجلد Drive نفسه عنصرًا آخر بالاسم نفسه. غيّر اسم أحدهما على Drive أو احذفه، وستشمله المزامنة التالية: {file}",
            "بقيت {count} عناصر على Drive دون مزامنة، لأن في مجلد Drive نفسه عنصرًا آخر بالاسم نفسه. غيّر اسم أحدهما على Drive أو احذفه، وستشمله المزامنة التالية: {file}",
            "بقي {count} عنصرًا على Drive دون مزامنة، لأن في مجلد Drive نفسه عنصرًا آخر بالاسم نفسه. غيّر اسم أحدهما على Drive أو احذفه، وستشمله المزامنة التالية: {file}",
            "بقي {count} عنصر على Drive دون مزامنة، لأن في مجلد Drive نفسه عنصرًا آخر بالاسم نفسه. غيّر اسم أحدهما على Drive أو احذفه، وستشمله المزامنة التالية: {file}",
        ),
        None,
        &[Count, File],
        "A line under a preview or in a run's report. {file} is up to five names, separated by commas; {count} is how many there are.",
    ),
    e(
        "note.same_name_on_drive_dot",
        Forms::one_other(
            "{count} item on Drive wasn't synced, because another item in the same Drive folder has the same name. It is inside {other}. If you don't need that folder synced, leave it out with a skip rule. Otherwise rename or remove one of the two on Drive, and the next sync picks it up: {file}",
            "{count} items on Drive weren't synced, because another item in the same Drive folder has the same name. Most of them are inside folders like {other}. If you don't need those synced, leave them out with a skip rule. Otherwise rename or remove one of each on Drive, and the next sync picks them up: {file}",
        ),
        Forms::six(
            "لم يبقَ أي عنصر على Drive دون مزامنة، لأن في مجلد Drive نفسه عنصرًا آخر بالاسم نفسه. معظمها داخل مجلدات مثل {other}، فإن لم تكن تحتاج إلى مزامنتها فأضف قاعدة تستثنيها. وإلا فغيّر اسم أحد العنصرين على Drive أو احذفه، وستشمله المزامنة التالية: {file}",
            "بقي عنصر واحد على Drive دون مزامنة، لأن في مجلد Drive نفسه عنصرًا آخر بالاسم نفسه. وهو داخل {other}، فإن لم تكن تحتاج إلى مزامنة هذا المجلد فأضف قاعدة تستثنيه. وإلا فغيّر اسم أحد العنصرين على Drive أو احذفه، وستشمله المزامنة التالية: {file}",
            "بقي عنصران على Drive دون مزامنة، لأن في مجلد Drive نفسه عنصرًا آخر بالاسم نفسه. وهما داخل مجلدات مثل {other}، فإن لم تكن تحتاج إلى مزامنتها فأضف قاعدة تستثنيها. وإلا فغيّر اسم أحد العنصرين على Drive أو احذفه، وستشمله المزامنة التالية: {file}",
            "بقيت {count} عناصر على Drive دون مزامنة، لأن في مجلد Drive نفسه عنصرًا آخر بالاسم نفسه. معظمها داخل مجلدات مثل {other}، فإن لم تكن تحتاج إلى مزامنتها فأضف قاعدة تستثنيها. وإلا فغيّر اسم أحد العنصرين على Drive أو احذفه، وستشمله المزامنة التالية: {file}",
            "بقي {count} عنصرًا على Drive دون مزامنة، لأن في مجلد Drive نفسه عنصرًا آخر بالاسم نفسه. معظمها داخل مجلدات مثل {other}، فإن لم تكن تحتاج إلى مزامنتها فأضف قاعدة تستثنيها. وإلا فغيّر اسم أحد العنصرين على Drive أو احذفه، وستشمله المزامنة التالية: {file}",
            "بقي {count} عنصر على Drive دون مزامنة، لأن في مجلد Drive نفسه عنصرًا آخر بالاسم نفسه. معظمها داخل مجلدات مثل {other}، فإن لم تكن تحتاج إلى مزامنتها فأضف قاعدة تستثنيها. وإلا فغيّر اسم أحد العنصرين على Drive أو احذفه، وستشمله المزامنة التالية: {file}",
        ),
        None,
        &[Count, File, Other],
        "note.same_name_on_drive when more than half of the items are inside folders whose names start with a dot, which programs keep for themselves. {other} is the name of the one that holds the most, like .git; a skip rule is a rule that leaves files out of the sync.",
    ),
    e(
        "note.and_more",
        Forms::one_other("and {count} more", "and {count} more"),
        Forms::six(
            "ولا شيء غيرها",
            "وعنصر واحد آخر",
            "وعنصران آخران",
            "و{count} عناصر أخرى",
            "و{count} عنصرًا آخر",
            "و{count} عنصر آخر",
        ),
        None,
        &[Count],
        "The last line of a long list of names, one per line, in a note's details. {count} is how many are not in the list.",
    ),
    e(
        "note.moved_into_waiting",
        Forms::one_other(
            "{count} file moved into a folder that isn't syncing now, so the other side keeps it where it was: {file}",
            "{count} files moved into a folder that isn't syncing now, so the other side keeps them where they were: {file}",
        ),
        Forms::six(
            "لم يُنقل أي ملف إلى مجلد لا تجري مزامنته الآن، فيبقى كل شيء في مكانه على الطرف الآخر: {file}",
            "نُقل ملف واحد إلى مجلد لا تجري مزامنته الآن، فيبقى كل شيء في مكانه على الطرف الآخر: {file}",
            "نُقل ملفان إلى مجلد لا تجري مزامنته الآن، فيبقى كل شيء في مكانه على الطرف الآخر: {file}",
            "نُقلت {count} ملفات إلى مجلد لا تجري مزامنته الآن، فيبقى كل شيء في مكانه على الطرف الآخر: {file}",
            "نُقل {count} ملفًا إلى مجلد لا تجري مزامنته الآن، فيبقى كل شيء في مكانه على الطرف الآخر: {file}",
            "نُقل {count} ملف إلى مجلد لا تجري مزامنته الآن، فيبقى كل شيء في مكانه على الطرف الآخر: {file}",
        ),
        None,
        &[Count, File],
        "A line under a preview or in a run's report. {file} is up to five names, separated by commas; {count} is how many there are.",
    ),
    e(
        "note.same_as_google_file",
        Forms::one_other(
            "{count} file on this device wasn't synced, because a Google file on Drive has the same name. Rename one of them, on Drive or here, and the next sync picks it up: {file}",
            "{count} files on this device weren't synced, because a Google file on Drive has the same name. Rename one of each, on Drive or here, and the next sync picks them up: {file}",
        ),
        Forms::six(
            "لم يبقَ أي ملف على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. غيّر اسم أحدهما على Drive أو هنا، وستشمله المزامنة التالية: {file}",
            "بقي ملف واحد على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. غيّر اسم أحدهما على Drive أو هنا، وستشمله المزامنة التالية: {file}",
            "بقي ملفان على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. غيّر اسم أحدهما على Drive أو هنا، وستشمله المزامنة التالية: {file}",
            "بقيت {count} ملفات على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. غيّر اسم أحدهما على Drive أو هنا، وستشمله المزامنة التالية: {file}",
            "بقي {count} ملفًا على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. غيّر اسم أحدهما على Drive أو هنا، وستشمله المزامنة التالية: {file}",
            "بقي {count} ملف على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. غيّر اسم أحدهما على Drive أو هنا، وستشمله المزامنة التالية: {file}",
        ),
        None,
        &[Count, File],
        "A line under a preview or in a run's report. {file} is up to five names, separated by commas; {count} is how many there are.",
    ),
    e(
        "note.same_as_google_file_mirror",
        Forms::one_other(
            "{count} file on this device wasn't synced, because a Google file on Drive has the same name. This device follows Drive, so if the Google file goes or gets another name, the next sync moves the file here to the recycle bin: {file}",
            "{count} files on this device weren't synced, because a Google file on Drive has the same name. This device follows Drive, so if the Google file goes or gets another name, the next sync moves the file here to the recycle bin: {file}",
        ),
        Forms::six(
            "لم يبقَ أي ملف على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. هذا الجهاز يتبع Drive، فإذا حُذف ملف Google أو تغيّر اسمه، تنقل المزامنة التالية الملف الموجود هنا إلى سلة المحذوفات: {file}",
            "بقي ملف واحد على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. هذا الجهاز يتبع Drive، فإذا حُذف ملف Google أو تغيّر اسمه، تنقل المزامنة التالية الملف الموجود هنا إلى سلة المحذوفات: {file}",
            "بقي ملفان على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. هذا الجهاز يتبع Drive، فإذا حُذف ملف Google أو تغيّر اسمه، تنقل المزامنة التالية الملف الموجود هنا إلى سلة المحذوفات: {file}",
            "بقيت {count} ملفات على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. هذا الجهاز يتبع Drive، فإذا حُذف ملف Google أو تغيّر اسمه، تنقل المزامنة التالية الملف الموجود هنا إلى سلة المحذوفات: {file}",
            "بقي {count} ملفًا على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. هذا الجهاز يتبع Drive، فإذا حُذف ملف Google أو تغيّر اسمه، تنقل المزامنة التالية الملف الموجود هنا إلى سلة المحذوفات: {file}",
            "بقي {count} ملف على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. هذا الجهاز يتبع Drive، فإذا حُذف ملف Google أو تغيّر اسمه، تنقل المزامنة التالية الملف الموجود هنا إلى سلة المحذوفات: {file}",
        ),
        None,
        &[Count, File],
        "A line under a preview or in a run's report. {file} is up to five names, separated by commas; {count} is how many there are. The folder mirrors Drive.",
    ),
    e(
        "note.same_as_google_file_download",
        Forms::one_other(
            "{count} file on this device wasn't synced, because a Google file on Drive has the same name. This folder only downloads, so nothing here is uploaded: {file}",
            "{count} files on this device weren't synced, because a Google file on Drive has the same name. This folder only downloads, so nothing here is uploaded: {file}",
        ),
        Forms::six(
            "لم يبقَ أي ملف على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. هذا المجلد للتنزيل فقط، فلا يُرفع منه شيء: {file}",
            "بقي ملف واحد على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. هذا المجلد للتنزيل فقط، فلا يُرفع منه شيء: {file}",
            "بقي ملفان على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. هذا المجلد للتنزيل فقط، فلا يُرفع منه شيء: {file}",
            "بقيت {count} ملفات على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. هذا المجلد للتنزيل فقط، فلا يُرفع منه شيء: {file}",
            "بقي {count} ملفًا على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. هذا المجلد للتنزيل فقط، فلا يُرفع منه شيء: {file}",
            "بقي {count} ملف على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. هذا المجلد للتنزيل فقط، فلا يُرفع منه شيء: {file}",
        ),
        None,
        &[Count, File],
        "A line under a preview or in a run's report. {file} is up to five names, separated by commas; {count} is how many there are. The folder only downloads.",
    ),
    e(
        "note.folder_same_as_google_file",
        Forms::one_other(
            "{count} folder on this device wasn't synced, because a Google file on Drive has the same name. It stays here as it is until the folder or the Google file has another name: {file}",
            "{count} folders on this device weren't synced, because a Google file on Drive has the same name. They stay here as they are until the folder or the Google file has another name: {file}",
        ),
        Forms::six(
            "لم يبقَ أي مجلد على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. يبقى هنا كما هو إلى أن يتغيّر اسم المجلد أو اسم ملف Google: {file}",
            "بقي مجلد واحد على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. يبقى هنا كما هو إلى أن يتغيّر اسم المجلد أو اسم ملف Google: {file}",
            "بقي مجلدان على هذا الجهاز دون مزامنة، لأن على Drive ملفَي Google بالاسمين نفسيهما. يبقيان هنا كما هما إلى أن يتغيّر اسم المجلد أو اسم ملف Google: {file}",
            "بقيت {count} مجلدات على هذا الجهاز دون مزامنة، لأن على Drive ملفات Google بالأسماء نفسها. تبقى هنا كما هي إلى أن يتغيّر اسم المجلد أو اسم ملف Google: {file}",
            "بقي {count} مجلدًا على هذا الجهاز دون مزامنة، لأن على Drive ملفات Google بالأسماء نفسها. تبقى هنا كما هي إلى أن يتغيّر اسم المجلد أو اسم ملف Google: {file}",
            "بقي {count} مجلد على هذا الجهاز دون مزامنة، لأن على Drive ملفات Google بالأسماء نفسها. تبقى هنا كما هي إلى أن يتغيّر اسم المجلد أو اسم ملف Google: {file}",
        ),
        None,
        &[Count, File],
        "A line under a preview or in a run's report. {file} is up to five names, separated by commas; {count} is how many there are.",
    ),
    e(
        "note.folder_same_as_google_file_mirror",
        Forms::one_other(
            "{count} folder on this device wasn't synced, because a Google file on Drive has the same name. This device follows Drive, so if the Google file goes or gets another name, the next sync moves what is in the folder here to the recycle bin: {file}",
            "{count} folders on this device weren't synced, because a Google file on Drive has the same name. This device follows Drive, so if the Google file goes or gets another name, the next sync moves what is in the folder here to the recycle bin: {file}",
        ),
        Forms::six(
            "لم يبقَ أي مجلد على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. هذا الجهاز يتبع Drive، فإذا حُذف ملف Google أو تغيّر اسمه، تنقل المزامنة التالية ما في المجلد هنا إلى سلة المحذوفات: {file}",
            "بقي مجلد واحد على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. هذا الجهاز يتبع Drive، فإذا حُذف ملف Google أو تغيّر اسمه، تنقل المزامنة التالية ما في المجلد هنا إلى سلة المحذوفات: {file}",
            "بقي مجلدان على هذا الجهاز دون مزامنة، لأن على Drive ملفَي Google بالاسمين نفسيهما. هذا الجهاز يتبع Drive، فإذا حُذف ملف Google أو تغيّر اسمه، تنقل المزامنة التالية ما في المجلد هنا إلى سلة المحذوفات: {file}",
            "بقيت {count} مجلدات على هذا الجهاز دون مزامنة، لأن على Drive ملفات Google بالأسماء نفسها. هذا الجهاز يتبع Drive، فإذا حُذف ملف Google أو تغيّر اسمه، تنقل المزامنة التالية ما في المجلد هنا إلى سلة المحذوفات: {file}",
            "بقي {count} مجلدًا على هذا الجهاز دون مزامنة، لأن على Drive ملفات Google بالأسماء نفسها. هذا الجهاز يتبع Drive، فإذا حُذف ملف Google أو تغيّر اسمه، تنقل المزامنة التالية ما في المجلد هنا إلى سلة المحذوفات: {file}",
            "بقي {count} مجلد على هذا الجهاز دون مزامنة، لأن على Drive ملفات Google بالأسماء نفسها. هذا الجهاز يتبع Drive، فإذا حُذف ملف Google أو تغيّر اسمه، تنقل المزامنة التالية ما في المجلد هنا إلى سلة المحذوفات: {file}",
        ),
        None,
        &[Count, File],
        "A line under a preview or in a run's report. {file} is up to five names, separated by commas; {count} is how many there are. The folder mirrors Drive.",
    ),
    e(
        "note.waits_for_google_file",
        Forms::one_other(
            "{count} file on this device waits for a later sync, because the Google file with the same name is no longer in its place on Drive but its copy is still here: {file}",
            "{count} files on this device wait for a later sync, because the Google file with the same name is no longer in its place on Drive but its copy is still here: {file}",
        ),
        Forms::six(
            "لا ينتظر أي ملف مزامنة لاحقة، لأن ملف Google الذي يحمل الاسم نفسه لم يعد في مكانه على Drive ونسخته ما زالت هنا: {file}",
            "ينتظر ملف واحد مزامنة لاحقة، لأن ملف Google الذي يحمل الاسم نفسه لم يعد في مكانه على Drive ونسخته ما زالت هنا: {file}",
            "ينتظر ملفان مزامنة لاحقة، لأن ملف Google الذي يحمل الاسم نفسه لم يعد في مكانه على Drive ونسخته ما زالت هنا: {file}",
            "تنتظر {count} ملفات مزامنة لاحقة، لأن ملف Google الذي يحمل الاسم نفسه لم يعد في مكانه على Drive ونسخته ما زالت هنا: {file}",
            "ينتظر {count} ملفًا مزامنة لاحقة، لأن ملف Google الذي يحمل الاسم نفسه لم يعد في مكانه على Drive ونسخته ما زالت هنا: {file}",
            "ينتظر {count} ملف مزامنة لاحقة، لأن ملف Google الذي يحمل الاسم نفسه لم يعد في مكانه على Drive ونسخته ما زالت هنا: {file}",
        ),
        None,
        &[Count, File],
        "A line under a preview or in a run's report. {file} is up to five names, separated by commas; {count} is how many there are.",
    ),
    e(
        "note.same_name_twice",
        Forms::one_other(
            "{count} name wasn't synced, because one folder has the same name twice, with only capital letters, accents or special characters different. Rename one of each, and the next sync picks them up: {file}",
            "{count} names weren't synced, because one folder has the same name twice, with only capital letters, accents or special characters different. Rename one of each, and the next sync picks them up: {file}",
        ),
        Forms::six(
            "لم يبقَ أي اسم دون مزامنة، لأن في المجلد الواحد الاسم نفسه مرتين، ولا يختلفان إلا في حالة الأحرف أو التشكيل أو الرموز الخاصة. غيّر أحد الاسمين، وستشملهما المزامنة التالية: {file}",
            "بقي اسم واحد دون مزامنة، لأن في المجلد الواحد الاسم نفسه مرتين، ولا يختلفان إلا في حالة الأحرف أو التشكيل أو الرموز الخاصة. غيّر أحد الاسمين، وستشملهما المزامنة التالية: {file}",
            "بقي اسمان دون مزامنة، لأن في المجلد الواحد الاسم نفسه مرتين، ولا يختلفان إلا في حالة الأحرف أو التشكيل أو الرموز الخاصة. غيّر أحد الاسمين، وستشملهما المزامنة التالية: {file}",
            "بقيت {count} أسماء دون مزامنة، لأن في المجلد الواحد الاسم نفسه مرتين، ولا يختلفان إلا في حالة الأحرف أو التشكيل أو الرموز الخاصة. غيّر أحد الاسمين، وستشملهما المزامنة التالية: {file}",
            "بقي {count} اسمًا دون مزامنة، لأن في المجلد الواحد الاسم نفسه مرتين، ولا يختلفان إلا في حالة الأحرف أو التشكيل أو الرموز الخاصة. غيّر أحد الاسمين، وستشملهما المزامنة التالية: {file}",
            "بقي {count} اسم دون مزامنة، لأن في المجلد الواحد الاسم نفسه مرتين، ولا يختلفان إلا في حالة الأحرف أو التشكيل أو الرموز الخاصة. غيّر أحد الاسمين، وستشملهما المزامنة التالية: {file}",
        ),
        None,
        &[Count, File],
        "A line under a preview or in a run's report. {file} is up to five names, separated by commas; {count} is how many there are.",
    ),
    e(
        "note.agent_changes",
        Forms::one_other(
            "An agent's changes to {count} item wait until you accept or revert them: {file}",
            "An agent's changes to {count} items wait until you accept or revert them: {file}",
        ),
        Forms::six(
            "لا تغييرات من وكيل تنتظر قرارك: {file}",
            "تغييرات أجراها وكيل على عنصر واحد تنتظر أن تقبلها أو تتراجع عنها: {file}",
            "تغييرات أجراها وكيل على عنصرين تنتظر أن تقبلها أو تتراجع عنها: {file}",
            "تغييرات أجراها وكيل على {count} عناصر تنتظر أن تقبلها أو تتراجع عنها: {file}",
            "تغييرات أجراها وكيل على {count} عنصرًا تنتظر أن تقبلها أو تتراجع عنها: {file}",
            "تغييرات أجراها وكيل على {count} عنصر تنتظر أن تقبلها أو تتراجع عنها: {file}",
        ),
        Some(Review),
        &[Count, File],
        "A line under a preview or in a run's report. {file} is up to five names, separated by commas; {count} is how many there are.",
    ),
    e(
        "note.may_hold_google_copy",
        Forms::single(
            "{file} may hold a copy of the Google file {other} that an earlier version of Wasl saved over it. If it isn't the real file, restore it from Drive's version history, which goes back 30 days.",
        ),
        Forms::single(
            "قد يحتوي {file} على نسخة من ملف Google {other} حفظها إصدار سابق من وصل فوقه. إذا لم يكن الملف الأصلي، فاستعده من سجل الإصدارات في Drive الذي يحتفظ بآخر 30 يومًا.",
        ),
        None,
        &[File, Other],
        "A line under a preview or in a run's report. {file} is the name of the file on this device. {other} is the Google file.",
    ),
    e(
        "note.google_copy_changed_here",
        Forms::one_other(
            "{count} file on this device wasn't synced, because it is where Wasl saved a copy of a Google file, and its content is different now. It stays here as it is. If it is a file of your own, give it another name and the next sync picks it up: {file}",
            "{count} files on this device weren't synced, because they are where Wasl saved copies of Google files, and their content is different now. They stay here as they are. If one is a file of your own, give it another name and the next sync picks it up: {file}",
        ),
        Forms::six(
            "لم يبقَ أي ملف على هذا الجهاز دون مزامنة، لأن مكانه لنسخة حفظها وصل من ملف Google، ومحتواه الآن مختلف. يبقى هنا كما هو. إن كان ملفًا من ملفاتك فغيّر اسمه وستشمله المزامنة: {file}",
            "بقي ملف واحد على هذا الجهاز دون مزامنة، لأن مكانه لنسخة حفظها وصل من ملف Google، ومحتواه الآن مختلف. يبقى هنا كما هو. إن كان ملفًا من ملفاتك فغيّر اسمه وستشمله المزامنة: {file}",
            "بقي ملفان على هذا الجهاز دون مزامنة، لأن مكانهما لنسختين حفظهما وصل من ملفات Google، ومحتواهما الآن مختلف. يبقيان هنا كما هما. إن كان أحدهما ملفًا من ملفاتك فغيّر اسمه وستشمله المزامنة: {file}",
            "بقيت {count} ملفات على هذا الجهاز دون مزامنة، لأن مكانها لنسخ حفظها وصل من ملفات Google، ومحتواها الآن مختلف. تبقى هنا كما هي. إن كان أحدها ملفًا من ملفاتك فغيّر اسمه وستشمله المزامنة: {file}",
            "بقي {count} ملفًا على هذا الجهاز دون مزامنة، لأن مكانها لنسخ حفظها وصل من ملفات Google، ومحتواها الآن مختلف. تبقى هنا كما هي. إن كان أحدها ملفًا من ملفاتك فغيّر اسمه وستشمله المزامنة: {file}",
            "بقي {count} ملف على هذا الجهاز دون مزامنة، لأن مكانها لنسخ حفظها وصل من ملفات Google، ومحتواها الآن مختلف. تبقى هنا كما هي. إن كان أحدها ملفًا من ملفاتك فغيّر اسمه وستشمله المزامنة: {file}",
        ),
        None,
        &[Count, File],
        "A line under a preview or in a run's report. {file} is up to five names, separated by commas; {count} is how many there are. The folder doesn't save copies of Google files any more, but the old ones are still here.",
    ),
    e(
        "note.google_copies_replaced",
        Forms::one_other(
            "{count} old copy of a Google file was replaced, because a file on Drive now has its name. The old copy is in the recycle bin: {file}",
            "{count} old copies of Google files were replaced, because files on Drive now have their names. The old copies are in the recycle bin: {file}",
        ),
        Forms::six(
            "لم تُستبدل أي نسخة قديمة من ملفات Google: {file}",
            "استُبدلت نسخة قديمة واحدة من ملف Google، لأن ملفًا على Drive يحمل اسمها الآن. النسخة القديمة في سلة المحذوفات: {file}",
            "استُبدلت نسختان قديمتان من ملفات Google، لأن ملفين على Drive يحملان اسميهما الآن. النسختان القديمتان في سلة المحذوفات: {file}",
            "استُبدلت {count} نسخ قديمة من ملفات Google، لأن ملفات على Drive تحمل أسماءها الآن. النسخ القديمة في سلة المحذوفات: {file}",
            "استُبدلت {count} نسخة قديمة من ملفات Google، لأن ملفات على Drive تحمل أسماءها الآن. النسخ القديمة في سلة المحذوفات: {file}",
            "استُبدلت {count} نسخة قديمة من ملفات Google، لأن ملفات على Drive تحمل أسماءها الآن. النسخ القديمة في سلة المحذوفات: {file}",
        ),
        None,
        &[Count, File],
        "A line in a run's report. {file} is up to five names, separated by commas; {count} is how many there are.",
    ),
    e(
        "note.google_copy_own_file",
        Forms::one_other(
            "{count} Google file couldn't be put back in its place on Drive. Its copy on this device is an ordinary file of yours from now on, and syncs like one: {file}",
            "{count} Google files couldn't be put back in their place on Drive. Their copies on this device are ordinary files of yours from now on, and sync like them: {file}",
        ),
        Forms::six(
            "لم تتعذّر إعادة أي ملف Google إلى مكانه على Drive. نسخته على هذا الجهاز صارت ملفًا عاديًا من ملفاتك، وتُزامَن مثلها: {file}",
            "تعذّرت إعادة ملف Google واحد إلى مكانه على Drive. نسخته على هذا الجهاز صارت ملفًا عاديًا من ملفاتك، وتُزامَن مثلها: {file}",
            "تعذّرت إعادة ملفَي Google إلى مكانهما على Drive. نسختاهما على هذا الجهاز صارتا ملفين عاديين من ملفاتك، وتُزامَنان مثلها: {file}",
            "تعذّرت إعادة {count} ملفات Google إلى أماكنها على Drive. نسخها على هذا الجهاز صارت ملفات عادية من ملفاتك، وتُزامَن مثلها: {file}",
            "تعذّرت إعادة {count} ملفًا من ملفات Google إلى أماكنها على Drive. نسخها على هذا الجهاز صارت ملفات عادية من ملفاتك، وتُزامَن مثلها: {file}",
            "تعذّرت إعادة {count} ملف من ملفات Google إلى أماكنها على Drive. نسخها على هذا الجهاز صارت ملفات عادية من ملفاتك، وتُزامَن مثلها: {file}",
        ),
        None,
        &[Count, File],
        "A line in the report of a restore. {file} is up to five names, separated by commas; {count} is how many there are.",
    ),
    e(
        "note.google_copy_goes_mirror",
        Forms::one_other(
            "{count} Google file couldn't be put back in its place on Drive. This folder mirrors Drive, so the next sync moves its copy on this device to the recycle bin. To keep it, copy it out of the folder first: {file}",
            "{count} Google files couldn't be put back in their place on Drive. This folder mirrors Drive, so the next sync moves their copies on this device to the recycle bin. To keep them, copy them out of the folder first: {file}",
        ),
        Forms::six(
            "لم تتعذّر إعادة أي ملف Google إلى مكانه على Drive. هذا المجلد نسخة مطابقة لما على Drive، فتنقل المزامنة التالية نسخته على هذا الجهاز إلى سلة المحذوفات. للاحتفاظ بها، انسخها خارج المجلد أولًا: {file}",
            "تعذّرت إعادة ملف Google واحد إلى مكانه على Drive. هذا المجلد نسخة مطابقة لما على Drive، فتنقل المزامنة التالية نسخته على هذا الجهاز إلى سلة المحذوفات. للاحتفاظ بها، انسخها خارج المجلد أولًا: {file}",
            "تعذّرت إعادة ملفَي Google إلى مكانهما على Drive. هذا المجلد نسخة مطابقة لما على Drive، فتنقل المزامنة التالية نسختيهما على هذا الجهاز إلى سلة المحذوفات. للاحتفاظ بهما، انسخهما خارج المجلد أولًا: {file}",
            "تعذّرت إعادة {count} ملفات Google إلى أماكنها على Drive. هذا المجلد نسخة مطابقة لما على Drive، فتنقل المزامنة التالية نسخها على هذا الجهاز إلى سلة المحذوفات. للاحتفاظ بها، انسخها خارج المجلد أولًا: {file}",
            "تعذّرت إعادة {count} ملفًا من ملفات Google إلى أماكنها على Drive. هذا المجلد نسخة مطابقة لما على Drive، فتنقل المزامنة التالية نسخها على هذا الجهاز إلى سلة المحذوفات. للاحتفاظ بها، انسخها خارج المجلد أولًا: {file}",
            "تعذّرت إعادة {count} ملف من ملفات Google إلى أماكنها على Drive. هذا المجلد نسخة مطابقة لما على Drive، فتنقل المزامنة التالية نسخها على هذا الجهاز إلى سلة المحذوفات. للاحتفاظ بها، انسخها خارج المجلد أولًا: {file}",
        ),
        None,
        &[Count, File],
        "A line in the report of a restore. {file} is up to five names, separated by commas; {count} is how many there are.",
    ),
    e(
        "note.google_copy_own_file_bin",
        Forms::one_other(
            "{count} Google file couldn't be put back in its place on Drive, and may still be in Drive's bin. Its copy on this device is an ordinary file of yours from now on, and syncs like one. If you restore the Google file on Drive yourself, Wasl saves a new copy beside the old one: {file}",
            "{count} Google files couldn't be put back in their place on Drive, and may still be in Drive's bin. Their copies on this device are ordinary files of yours from now on, and sync like them. If you restore a Google file on Drive yourself, Wasl saves a new copy beside the old one: {file}",
        ),
        Forms::six(
            "لم تتعذّر إعادة أي ملف Google إلى مكانه على Drive، وقد يكون ما زال في سلة محذوفات Drive. نسخته على هذا الجهاز صارت ملفًا عاديًا من ملفاتك، وتُزامَن مثلها. إذا استعدت ملف Google بنفسك على Drive، يحفظ وصل نسخة جديدة منه بجانب القديمة: {file}",
            "تعذّرت إعادة ملف Google واحد إلى مكانه على Drive، وقد يكون ما زال في سلة محذوفات Drive. نسخته على هذا الجهاز صارت ملفًا عاديًا من ملفاتك، وتُزامَن مثلها. إذا استعدت ملف Google بنفسك على Drive، يحفظ وصل نسخة جديدة منه بجانب القديمة: {file}",
            "تعذّرت إعادة ملفَي Google إلى مكانهما على Drive، وقد يكونان ما زالا في سلة محذوفات Drive. نسختاهما على هذا الجهاز صارتا ملفين عاديين من ملفاتك، وتُزامَنان مثلها. إذا استعدت ملف Google بنفسك على Drive، يحفظ وصل نسخة جديدة منه بجانب القديمة: {file}",
            "تعذّرت إعادة {count} ملفات Google إلى أماكنها على Drive، وقد تكون ما زالت في سلة محذوفات Drive. نسخها على هذا الجهاز صارت ملفات عادية من ملفاتك، وتُزامَن مثلها. إذا استعدت ملف Google بنفسك على Drive، يحفظ وصل نسخة جديدة منه بجانب القديمة: {file}",
            "تعذّرت إعادة {count} ملفًا من ملفات Google إلى أماكنها على Drive، وقد تكون ما زالت في سلة محذوفات Drive. نسخها على هذا الجهاز صارت ملفات عادية من ملفاتك، وتُزامَن مثلها. إذا استعدت ملف Google بنفسك على Drive، يحفظ وصل نسخة جديدة منه بجانب القديمة: {file}",
            "تعذّرت إعادة {count} ملف من ملفات Google إلى أماكنها على Drive، وقد تكون ما زالت في سلة محذوفات Drive. نسخها على هذا الجهاز صارت ملفات عادية من ملفاتك، وتُزامَن مثلها. إذا استعدت ملف Google بنفسك على Drive، يحفظ وصل نسخة جديدة منه بجانب القديمة: {file}",
        ),
        None,
        &[Count, File],
        "A line in the report of a restore. {file} is up to five names, separated by commas; {count} is how many there are.",
    ),
    e(
        "note.google_copy_edited_binned",
        Forms::single(
            "{file} is a copy of a Google file, and it was edited on this device. Such edits can't go back to Drive, so the edited copy goes to the recycle bin and the Drive version is saved again.",
        ),
        Forms::single(
            "عُدّل {file} على هذا الجهاز، وهو نسخة من ملف Google. لا يمكن رفع هذا التعديل إلى Drive، لذلك تنتقل النسخة المعدّلة إلى سلة المحذوفات وتُحفظ نسخة Drive من جديد.",
        ),
        None,
        &[File],
        "A line under a preview or in a run's report. {file} is the name of the file on this device.",
    ),
    e(
        "note.google_copy_edited_name_taken",
        Forms::single(
            "{file} is a copy of a Google file, and it was edited on this device. Such edits can't go back to Drive, so the Drive version is saved as {other}. The edited copy stays, unless another file takes its name here: then it goes to the recycle bin.",
        ),
        Forms::single(
            "عُدّل {file} على هذا الجهاز، وهو نسخة من ملف Google. لا يمكن رفع هذا التعديل إلى Drive، لذلك تُحفظ نسخة Drive باسم {other}. تبقى النسخة المعدّلة، إلا إذا أخذ ملف آخر اسمها هنا، فتنتقل عندها إلى سلة المحذوفات.",
        ),
        None,
        &[File, Other],
        "A line under a preview or in a run's report. {file} is the name of the file on this device. {other} is the new copy.",
    ),
    e(
        "note.google_copy_edited_mirror",
        Forms::single(
            "{file} is a copy of a Google file, and it was edited on this device. Such edits can't go back to Drive, so the Drive version is saved as {other}. This device follows Drive, so the next sync moves the edited copy to the recycle bin.",
        ),
        Forms::single(
            "عُدّل {file} على هذا الجهاز، وهو نسخة من ملف Google. لا يمكن رفع هذا التعديل إلى Drive، لذلك تُحفظ نسخة Drive باسم {other}. هذا الجهاز يتبع Drive، فتنقل المزامنة التالية النسخة المعدّلة إلى سلة المحذوفات.",
        ),
        None,
        &[File, Other],
        "A line under a preview or in a run's report. {file} is the name of the file on this device. {other} is the new copy.",
    ),
    e(
        "note.google_copy_edited_kept",
        Forms::single(
            "{file} is a copy of a Google file, and it was edited on this device. Such edits can't go back to Drive, so the edited copy stays as a file of its own and the Drive version is saved as {other}.",
        ),
        Forms::single(
            "عُدّل {file} على هذا الجهاز، وهو نسخة من ملف Google. لا يمكن رفع هذا التعديل إلى Drive، لذلك تبقى النسخة المعدّلة ملفًا مستقلًا وتُحفظ نسخة Drive باسم {other}.",
        ),
        None,
        &[File, Other],
        "A line under a preview or in a run's report. {file} is the name of the file on this device. {other} is the new copy.",
    ),
    e(
        "note.changed_since_planned",
        Forms::one_other(
            "{count} file changed on this device while Wasl was getting ready, so Wasl left it alone until the next sync: {file}",
            "{count} files changed on this device while Wasl was getting ready, so Wasl left them alone until the next sync: {file}",
        ),
        Forms::six(
            "لم يتغير أي ملف على هذا الجهاز أثناء تحضير المزامنة، فتأجل ذلك إلى المزامنة التالية: {file}",
            "تغيّر ملف واحد على هذا الجهاز أثناء تحضير المزامنة، فتأجل ذلك إلى المزامنة التالية: {file}",
            "تغيّر ملفان على هذا الجهاز أثناء تحضير المزامنة، فتأجل ذلك إلى المزامنة التالية: {file}",
            "تغيّرت {count} ملفات على هذا الجهاز أثناء تحضير المزامنة، فتأجل ذلك إلى المزامنة التالية: {file}",
            "تغيّر {count} ملفًا على هذا الجهاز أثناء تحضير المزامنة، فتأجل ذلك إلى المزامنة التالية: {file}",
            "تغيّر {count} ملف على هذا الجهاز أثناء تحضير المزامنة، فتأجل ذلك إلى المزامنة التالية: {file}",
        ),
        None,
        &[Count, File],
        "A line under a run between devices. {file} is up to five names, separated by commas; {count} is how many there are.",
    ),
    e(
        "note.cant_hold_names",
        Forms::one_other(
            "This device can't hold this name, so it is left out: {file}",
            "This device can't hold these names, so they are left out: {file}",
        ),
        Forms::six(
            "لا يوجد اسم لا يستطيع هذا الجهاز حفظه: {file}",
            "لا يستطيع هذا الجهاز حفظ هذا الاسم، لذلك يُترك خارج المزامنة: {file}",
            "لا يستطيع هذا الجهاز حفظ هذين الاسمين، لذلك يُتركان خارج المزامنة: {file}",
            "لا يستطيع هذا الجهاز حفظ هذه الأسماء، لذلك تُترك خارج المزامنة: {file}",
            "لا يستطيع هذا الجهاز حفظ هذه الأسماء، لذلك تُترك خارج المزامنة: {file}",
            "لا يستطيع هذا الجهاز حفظ هذه الأسماء، لذلك تُترك خارج المزامنة: {file}",
        ),
        None,
        &[Count, File],
        "A line under a preview between devices. {file} is up to five names, separated by commas; {count} is how many there are.",
    ),
    e(
        "note.other_device_partly_compared",
        Forms::one_other(
            "Only the first {other} items on the other device were compared. {count} more item here isn't counted.",
            "Only the first {other} items on the other device were compared. {count} more items here aren't counted.",
        ),
        Forms::six(
            "قورنت أول {other} من العناصر على الجهاز الآخر فقط. لا عناصر أخرى هنا خارج العدّ.",
            "قورنت أول {other} من العناصر على الجهاز الآخر فقط. عنصر واحد آخر هنا غير محسوب.",
            "قورنت أول {other} من العناصر على الجهاز الآخر فقط. عنصران آخران هنا غير محسوبين.",
            "قورنت أول {other} من العناصر على الجهاز الآخر فقط. {count} عناصر أخرى هنا غير محسوبة.",
            "قورنت أول {other} من العناصر على الجهاز الآخر فقط. {count} عنصرًا آخر هنا غير محسوب.",
            "قورنت أول {other} من العناصر على الجهاز الآخر فقط. {count} عنصر آخر هنا غير محسوب.",
        ),
        None,
        &[Count, Other],
        "A line under a preview between devices that holds more items than one preview reads. {other} is how many were compared; {count} is how many here are not counted.",
    ),
    e(
        "wait.start_there_first",
        Forms::single(
            "{device} reports no files in this folder yet. If the folder waits for its preview there, start it there first, then look here again.",
        ),
        Forms::single(
            "لا يذكر {device} أي ملفات في هذا المجلد بعد. إن كان المجلد ينتظر معاينته هناك، فابدأه هناك أولًا، ثم انظر هنا من جديد.",
        ),
        Some(Retry),
        &[Device],
        "A line under a preview between devices: wait for the other device, then look again. {device} is its name.",
    ),
    e(
        "wait.not_started_there",
        Forms::single(
            "{device} hasn't started this folder yet, so its files aren't listed here. Start the folder on {device} too.",
        ),
        Forms::single(
            "لم يبدأ {device} هذا المجلد بعد، لذلك لا تظهر ملفاته هنا. ابدأ المجلد على {device} أيضًا.",
        ),
        Some(Retry),
        &[Device],
        "A line under a preview between devices when this device has no files in the folder: the other device still waits for its own preview, so what it has isn't known here. {device} is its name.",
    ),
    e(
        "wait.conditions_there",
        Forms::single(
            "{device} waits until this folder's conditions there are met, such as Wi-Fi or charging, so its files aren't listed here yet.",
        ),
        Forms::single(
            "ينتظر {device} أن تتحقق شروط هذا المجلد لديه، مثل Wi-Fi أو الشحن، لذلك لا تظهر ملفاته هنا بعد.",
        ),
        Some(Retry),
        &[Device],
        "A line under a preview between devices: the other device sends nothing of the folder while the conditions set there (Wi-Fi, charging, battery, VPN) don't hold, so what it has isn't known here. {device} is its name.",
    ),
    e(
        "wait.not_compared_yet",
        Forms::one_other(
            "{device} still waits for its preview of this folder, so the one file here isn't compared with it yet. Files that are the same on both aren't copied again. Start the folder on either device first.",
            "{device} still waits for its preview of this folder, so the {count} files here aren't compared with it yet. Files that are the same on both aren't copied again. Start the folder on either device first.",
        ),
        Forms::six(
            "لا يزال {device} ينتظر معاينته لهذا المجلد، ولا ملفات هنا للمقارنة. ابدأ المجلد على أيٍّ من الجهازين أولًا.",
            "لا يزال {device} ينتظر معاينته لهذا المجلد، لذلك لم يُقارَن معه بعد الملف الموجود هنا. الملفات المتطابقة على الجهازين لا تُنسخ من جديد. ابدأ المجلد على أيٍّ من الجهازين أولًا.",
            "لا يزال {device} ينتظر معاينته لهذا المجلد، لذلك لم يُقارَن معه بعد الملفان الموجودان هنا. الملفات المتطابقة على الجهازين لا تُنسخ من جديد. ابدأ المجلد على أيٍّ من الجهازين أولًا.",
            "لا يزال {device} ينتظر معاينته لهذا المجلد، لذلك لم تُقارَن معه بعد {count} ملفات موجودة هنا. الملفات المتطابقة على الجهازين لا تُنسخ من جديد. ابدأ المجلد على أيٍّ من الجهازين أولًا.",
            "لا يزال {device} ينتظر معاينته لهذا المجلد، لذلك لم يُقارَن معه بعد {count} ملفًا موجودًا هنا. الملفات المتطابقة على الجهازين لا تُنسخ من جديد. ابدأ المجلد على أيٍّ من الجهازين أولًا.",
            "لا يزال {device} ينتظر معاينته لهذا المجلد، لذلك لم يُقارَن معه بعد {count} ملف موجود هنا. الملفات المتطابقة على الجهازين لا تُنسخ من جديد. ابدأ المجلد على أيٍّ من الجهازين أولًا.",
        ),
        Some(Retry),
        &[Count, Device],
        "A line under a preview between devices: the other device still waits for its own preview, so the files here aren't counted as to be sent to it. {device} is its name; {count} is how many files are here.",
    ),
    e(
        "wait.start_on_that_device",
        Forms::one_other(
            "{device} still waits for its preview of this folder, so the one file here isn't compared with it yet. Files that are the same on both aren't copied again. Start the folder on {device}.",
            "{device} still waits for its preview of this folder, so the {count} files here aren't compared with it yet. Files that are the same on both aren't copied again. Start the folder on {device}.",
        ),
        Forms::six(
            "لا يزال {device} ينتظر معاينته لهذا المجلد، ولا ملفات هنا للمقارنة. ابدأ المجلد على {device}.",
            "لا يزال {device} ينتظر معاينته لهذا المجلد، لذلك لم يُقارَن معه بعد الملف الموجود هنا. الملفات المتطابقة على الجهازين لا تُنسخ من جديد. ابدأ المجلد على {device}.",
            "لا يزال {device} ينتظر معاينته لهذا المجلد، لذلك لم يُقارَن معه بعد الملفان الموجودان هنا. الملفات المتطابقة على الجهازين لا تُنسخ من جديد. ابدأ المجلد على {device}.",
            "لا يزال {device} ينتظر معاينته لهذا المجلد، لذلك لم تُقارَن معه بعد {count} ملفات موجودة هنا. الملفات المتطابقة على الجهازين لا تُنسخ من جديد. ابدأ المجلد على {device}.",
            "لا يزال {device} ينتظر معاينته لهذا المجلد، لذلك لم يُقارَن معه بعد {count} ملفًا موجودًا هنا. الملفات المتطابقة على الجهازين لا تُنسخ من جديد. ابدأ المجلد على {device}.",
            "لا يزال {device} ينتظر معاينته لهذا المجلد، لذلك لم يُقارَن معه بعد {count} ملف موجود هنا. الملفات المتطابقة على الجهازين لا تُنسخ من جديد. ابدأ المجلد على {device}.",
        ),
        Some(Retry),
        &[Count, Device],
        "A line under a preview between devices: this folder is started here and the other device still waits for its own preview, so the files here aren't counted as to be sent to it. {device} is its name; {count} is how many files are here.",
    ),
    e(
        "wait.device_not_connected",
        Forms::single("Not connected: {device}. Open Wasl there, then look again."),
        Forms::single("غير متصل: {device}. افتح وصل هناك، ثم انظر من جديد."),
        Some(Retry),
        &[Device],
        "No preview yet, wait: the devices that sync the folder are not connected. {device} is their names, separated by commas.",
    ),
    e(
        "wait.device_no_answer",
        Forms::single("Wasl couldn't finish comparing {folder} with {device}. Look again in a moment."),
        Forms::single("لم يتمكن وصل من إكمال مقارنة {folder} مع {device}. انظر من جديد بعد قليل."),
        Some(Retry),
        &[Folder, Device],
        "No preview yet, wait: the device {device} is connected but couldn't answer, or the connection to it broke again and again.",
    ),
    e(
        "wait.folder_not_accepted",
        Forms::single(
            "Waiting for this folder to be accepted on {device}. Accept it there, then look again.",
        ),
        Forms::single("بانتظار قبول هذا المجلد على {device}. اقبله هناك، ثم انظر من جديد."),
        Some(Retry),
        &[Device],
        "No preview yet, wait: a connected device has not accepted the folder. {device} is the names of the devices, separated by commas.",
    ),
    e(
        "wait.already_syncing",
        Forms::single("{folder} is syncing right now. Look again when it finishes."),
        Forms::single("{folder} قيد المزامنة الآن. انظر من جديد عند انتهائها."),
        Some(Retry),
        &[Folder],
        "No preview yet, wait: the folder is syncing or saving.",
    ),
    e(
        "refused.no_device_for_folder",
        Forms::single("This folder isn't offered to any device. Add a device, or offer it to one."),
        Forms::single("هذا المجلد غير معروض على أي جهاز. أضف جهازًا، أو اعرضه على أحد الأجهزة."),
        None,
        &[],
        "No preview, and none will come until the person adds or picks a device.",
    ),
    e(
        "note.names_read_the_same",
        Forms::one_other(
            "{count} name wasn't synced, because your devices can't tell it apart from another name in the same folder. Rename one of them, and the next sync picks them up: {file}",
            "{count} names weren't synced, because your devices can't tell them apart from other names in the same folder. Rename one of each, and the next sync picks them up: {file}",
        ),
        Forms::six(
            "لم يبقَ أي اسم دون مزامنة، لأن أجهزتك لا تميّز بين الاسم واسم آخر في المجلد نفسه. غيّر أحد الاسمين، وستشملهما المزامنة التالية: {file}",
            "بقي اسم واحد دون مزامنة، لأن أجهزتك لا تميّز بين الاسم واسم آخر في المجلد نفسه. غيّر أحد الاسمين، وستشملهما المزامنة التالية: {file}",
            "بقي اسمان دون مزامنة، لأن أجهزتك لا تميّز بين الاسم واسم آخر في المجلد نفسه. غيّر أحد الاسمين، وستشملهما المزامنة التالية: {file}",
            "بقيت {count} أسماء دون مزامنة، لأن أجهزتك لا تميّز بين الاسم واسم آخر في المجلد نفسه. غيّر أحد الاسمين، وستشملهما المزامنة التالية: {file}",
            "بقي {count} اسمًا دون مزامنة، لأن أجهزتك لا تميّز بين الاسم واسم آخر في المجلد نفسه. غيّر أحد الاسمين، وستشملهما المزامنة التالية: {file}",
            "بقي {count} اسم دون مزامنة، لأن أجهزتك لا تميّز بين الاسم واسم آخر في المجلد نفسه. غيّر أحد الاسمين، وستشملهما المزامنة التالية: {file}",
        ),
        None,
        &[Count, File],
        "A line under a run between devices. {file} is up to five names, separated by commas; {count} is how many there are.",
    ),
    e(
        "vault.locked_files_set_aside",
        Forms::single(
            "This vault is locked. Files you had changed in it were set aside on this computer without encryption, in {other}. Delete them when you no longer need them.",
        ),
        Forms::single(
            "هذه الخزنة مقفلة. نُقلت الملفات التي عدّلتها فيها إلى {other} على هذا الحاسوب دون تشفير. احذفها عندما لا تعود بحاجة إليها.",
        ),
        Some(UnlockVault),
        &[Other],
        "A view of a vault was locked while it held changed files. {other} is the folder they are in.",
    ),
    e(
        "vault.plain_folder",
        Forms::single(
            "The Drive folder of {folder} is an encrypted vault, but {folder} isn't linked to it. Wasl synced nothing, so no file went up unencrypted. Remove {folder} from Wasl and add it again to sync through the vault.",
        ),
        Forms::single(
            "مجلد Drive الخاص بـ {folder} خزنة مشفّرة، لكن {folder} غير مرتبط بها. لم يزامن وصل شيئًا، فلم يُرفع أي ملف دون تشفير. أزل {folder} من وصل ثم أضفه من جديد لتجري مزامنته عبر الخزنة.",
        ),
        None,
        &[Folder],
        "A plain folder's Drive side turned out to be a vault. The run stopped before anything moved. {folder} is the synced folder.",
    ),
    e(
        "vault.plain_folder_damaged",
        Forms::single(
            "The Drive folder of {folder} has a vault.json that is damaged or too large to read, so it may be an encrypted vault. Wasl synced nothing, so no file went up unencrypted. Check the folder on Drive.",
        ),
        Forms::single(
            "في مجلد Drive الخاص بـ {folder} ملف vault.json تالف أو أكبر من أن يُقرأ، فقد يكون خزنة مشفّرة. لم يزامن وصل شيئًا، فلم يُرفع أي ملف دون تشفير. افحص المجلد على Drive.",
        ),
        None,
        &[Folder],
        "A plain folder's Drive side turned out to be a folder with a vault.json that can't be read. The run stopped before anything moved. {folder} is the synced folder.",
    ),
    e(
        "vault.plain_folder_inside",
        Forms::single(
            "The folder {other}, inside the Drive folder of {folder}, is an encrypted vault. Wasl synced nothing, so no file went up unencrypted. Leave {other} out of {folder} and sync it as a vault of its own.",
        ),
        Forms::single(
            "المجلد {other}، داخل مجلد Drive الخاص بـ {folder}، خزنة مشفّرة. لم يزامن وصل شيئًا، فلم يُرفع أي ملف دون تشفير. استثنِ {other} من {folder} وزامِنه كخزنة مستقلة.",
        ),
        None,
        &[Folder, Other],
        "A plain folder's Drive side turned out to be around a vault. The run stopped before anything moved. {folder} is the synced folder. {other} is the folder inside.",
    ),
    e(
        "reason.folder_removed_on_drive",
        Forms::single("This folder was removed on Drive"),
        Forms::single("حُذف هذا المجلد من Drive"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.mirror_folder_not_on_drive",
        Forms::single("This device follows Drive, and this folder isn't there"),
        Forms::single("هذا الجهاز يتبع Drive، وهذا المجلد غير موجود هناك"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.folder_kept_on_drive",
        Forms::single("Kept on Drive because it has new or changed files"),
        Forms::single("بقي على Drive لأن فيه ملفات جديدة أو معدّلة"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.folder_removed_here",
        Forms::single("This folder was removed on this device"),
        Forms::single("حُذف هذا المجلد من هذا الجهاز"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.mirror_folder_not_here",
        Forms::single("Drive follows this device, and this folder isn't here"),
        Forms::single("يتبع Drive هذا الجهاز، وهذا المجلد غير موجود هنا"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.google_file_replaced",
        Forms::single("A regular file took the place of this Google file on Drive"),
        Forms::single("حلّ ملف عادي محل ملف Google هذا على Drive"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.google_file_left_out",
        Forms::single("Google files in this folder aren't copied to this device"),
        Forms::single("ملفات Google في هذا المجلد لا تُنسخ إلى هذا الجهاز"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.google_file_removed",
        Forms::single("The Google file this copy was made from was removed on Drive"),
        Forms::single("حُذف من Drive ملف Google الذي أُخذت منه هذه النسخة"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.google_file_no_format",
        Forms::single("This kind of Google file can't be saved as a file on this device"),
        Forms::single("لا يمكن حفظ هذا النوع من ملفات Google على هذا الجهاز"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.google_copy_edited",
        Forms::single("The copy here was edited, so the Google file is saved here again"),
        Forms::single("عُدّلت النسخة الموجودة هنا، لذلك يُحفظ ملف Google هنا من جديد"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.google_file_changed",
        Forms::single("This Google file is new or changed on Drive"),
        Forms::single("ملف Google هذا جديد أو معدّل على Drive"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.size_limit",
        Forms::single("Larger than the size limit set for this folder"),
        Forms::single("أكبر من حد الحجم المحدد لهذا المجلد"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.new_on_drive",
        Forms::single("New on Drive"),
        Forms::single("جديد على Drive"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.new_here",
        Forms::single("New on this device"),
        Forms::single("جديد على هذا الجهاز"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.changed_on_drive",
        Forms::single("Changed on Drive"),
        Forms::single("عُدّل على Drive"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.deleted_on_drive",
        Forms::single("Deleted on Drive"),
        Forms::single("حُذف من Drive"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.deleted_on_drive_sent_again",
        Forms::single("Deleted on Drive, but this folder doesn't pass deletions on, so it is uploaded again"),
        Forms::single("حُذف من Drive، لكن هذا المجلد لا ينقل الحذف، لذلك يُرفع من جديد"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.missing_on_drive",
        Forms::single("Not on Drive"),
        Forms::single("غير موجود على Drive"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.changed_here",
        Forms::single("Changed on this device"),
        Forms::single("عُدّل على هذا الجهاز"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.deleted_here",
        Forms::single("Deleted on this device"),
        Forms::single("حُذف من هذا الجهاز"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.deleted_here_brought_back",
        Forms::single(
            "Deleted on this device, but this folder doesn't pass deletions on, so it is downloaded again",
        ),
        Forms::single("حُذف من هذا الجهاز، لكن هذا المجلد لا ينقل الحذف، لذلك يُنزَّل من جديد"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.changed_on_drive_after_delete",
        Forms::single("Changed on Drive after it was deleted here"),
        Forms::single("عُدّل على Drive بعد حذفه من هنا"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.new_or_changed_here",
        Forms::single("New or changed on this device"),
        Forms::single("جديد أو معدّل على هذا الجهاز"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.already_uploaded",
        Forms::single("Uploaded before and then deleted on Drive, so it isn't uploaded again"),
        Forms::single("رُفع من قبل ثم حُذف من Drive، لذلك لا يُرفع مرة أخرى"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.mirror_here",
        Forms::single("Drive follows this device, so this version is uploaded"),
        Forms::single("يتبع Drive هذا الجهاز، لذلك تُرفع هذه النسخة"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.mirror_here_over_drive",
        Forms::single("Drive follows this device, so this version replaces the change made on Drive"),
        Forms::single("يتبع Drive هذا الجهاز، لذلك تحل هذه النسخة محل ما عُدّل على Drive"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.mirror_missing_on_drive",
        Forms::single("Drive follows this device, and this file is missing there, so it is uploaded"),
        Forms::single("يتبع Drive هذا الجهاز، وهذا الملف غير موجود هناك، لذلك يُرفع"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.mirror_not_here",
        Forms::single("Drive follows this device, and this file isn't here"),
        Forms::single("يتبع Drive هذا الجهاز، وهذا الملف غير موجود هنا"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.new_or_changed_on_drive",
        Forms::single("New or changed on Drive"),
        Forms::single("جديد أو معدّل على Drive"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.already_downloaded",
        Forms::single("Downloaded before and then removed here, so it isn't downloaded again"),
        Forms::single("نُزّل من قبل ثم حُذف من هنا، لذلك لا يُنزَّل مرة أخرى"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.mirror_drive",
        Forms::single("This device follows Drive, so the Drive version is downloaded"),
        Forms::single("هذا الجهاز يتبع Drive، لذلك تُنزَّل نسخة Drive"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.mirror_drive_over_here",
        Forms::single("This device follows Drive, so the Drive version replaces the change made here"),
        Forms::single("هذا الجهاز يتبع Drive، لذلك تحل نسخة Drive محل ما عُدّل هنا"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.mirror_missing_here",
        Forms::single("This device follows Drive, and this file is missing here, so it is downloaded"),
        Forms::single("هذا الجهاز يتبع Drive، وهذا الملف غير موجود هنا، لذلك يُنزَّل"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.mirror_not_on_drive",
        Forms::single("This device follows Drive, and this file isn't there"),
        Forms::single("هذا الجهاز يتبع Drive، وهذا الملف غير موجود هناك"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.conflict_here_wins",
        Forms::single("Changed on both sides, and this folder keeps this device's version"),
        Forms::single("عُدّل على الطرفين، وهذا المجلد يُبقي نسخة هذا الجهاز"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.conflict_drive_wins",
        Forms::single("Changed on both sides, and this folder keeps the Drive version"),
        Forms::single("عُدّل على الطرفين، وهذا المجلد يُبقي نسخة Drive"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.conflict_here_newer",
        Forms::single("Changed on both sides, and the copy on this device is newer"),
        Forms::single("عُدّل على الطرفين، والنسخة على هذا الجهاز أحدث"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.conflict_drive_newer",
        Forms::single("Changed on both sides, and the copy on Drive is newer"),
        Forms::single("عُدّل على الطرفين، والنسخة على Drive أحدث"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.changed_on_both_sides",
        Forms::single("Changed on both sides, so Wasl left both copies as they are"),
        Forms::single("عُدّل على الطرفين، لذلك ترك وصل النسختين كما هما"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.restored_after_stop",
        Forms::single("Brought back instead of being deleted"),
        Forms::single("أُعيد بدلًا من حذفه"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.flagged_by_drive",
        Forms::single(
            "Google Drive flagged this file as malware or spam, and only its owner can download it",
        ),
        Forms::single("صنّف Google Drive هذا الملف كبرنامج ضار أو محتوى مزعج، ولا يستطيع تنزيله إلا مالكه"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.changed_on_drive_during_sync",
        Forms::single(
            "Changed on Drive during this sync, so it wasn't uploaded. The next sync keeps both versions",
        ),
        Forms::single("عُدّل على Drive أثناء هذه المزامنة، لذلك لم يُرفع. ستُبقي المزامنة التالية النسختين"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.deleted_while_uploading",
        Forms::single("Deleted on this device while it was uploading. The next sync treats it as deleted"),
        Forms::single("حُذف من هذا الجهاز أثناء رفعه. ستعدّه المزامنة التالية محذوفًا"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.changed_while_uploading",
        Forms::single("Changed while it was uploading. The next sync uploads the latest version"),
        Forms::single("عُدّل أثناء رفعه. سترفع المزامنة التالية أحدث نسخة"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.kept_changed_while_uploading",
        Forms::single("Kept on this device because it changed while it was uploading"),
        Forms::single("بقي على هذا الجهاز لأنه عُدّل أثناء رفعه"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.changed_while_downloading",
        Forms::single(
            "Changed on Drive while it was downloading. The next sync downloads the latest version",
        ),
        Forms::single("عُدّل على Drive أثناء تنزيله. ستُنزّل المزامنة التالية أحدث نسخة"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.folder_not_empty",
        Forms::single("This folder isn't empty on this device, so it was left in place"),
        Forms::single("هذا المجلد ليس فارغًا على هذا الجهاز، لذلك بقي في مكانه"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.changed_since_planned",
        Forms::single("Changed on this device while Wasl was getting ready. The next sync picks it up"),
        Forms::single("عُدّل على هذا الجهاز أثناء تحضير المزامنة. ستشمله المزامنة التالية"),
        None,
        &[],
        "Why a preview or a run moves, deletes or skips one item; a short line beside its name.",
    ),
    e(
        "reason.deleted_on_other_device",
        Forms::single("Deleted on the other device"),
        Forms::single("حُذف من الجهاز الآخر"),
        None,
        &[],
        "Beside a file or folder in the first preview of a folder that syncs between devices.",
    ),
    e(
        "reason.changed_on_other_device",
        Forms::single("Changed on the other device"),
        Forms::single("عُدّل على الجهاز الآخر"),
        None,
        &[],
        "Beside a file in the preview of a folder that syncs between devices.",
    ),
    e(
        "reason.new_on_other_device",
        Forms::single("New on the other device"),
        Forms::single("جديد على الجهاز الآخر"),
        None,
        &[],
        "Beside a file in the preview of a folder that syncs between devices.",
    ),
    e(
        "reason.deleted_here_changed_there",
        Forms::single("Deleted here and changed on the other device, so it comes back"),
        Forms::single("حُذف من هنا وعُدّل على الجهاز الآخر، فيعود"),
        None,
        &[],
        "Beside a file in the preview of a folder that syncs between devices.",
    ),
    e(
        "reason.same_name_two_spellings",
        Forms::single("The same name is spelled in two ways, so it doesn't sync until one is renamed"),
        Forms::single("الاسم نفسه مكتوب بطريقتين، فلا يُزامَن حتى تُعاد تسمية أحدهما"),
        None,
        &[],
        "Beside a skipped item in the preview of a folder that syncs between devices.",
    ),
    e(
        "reason.other",
        Forms::single("A reason this version of Wasl doesn't know"),
        Forms::single("سبب لا تعرفه هذه النسخة من وصل"),
        None,
        &[],
        "A plan from a newer Wasl gave a reason this one has no words for.",
    ),
];

/// The entry a coarse run error kind maps to.
pub fn key_for_kind(kind: crate::run::ErrorKind) -> &'static str {
    use crate::run::ErrorKind as K;
    match kind {
        K::Auth => "error.auth",
        K::Permission => "error.permission",
        K::Quota => "error.quota",
        K::NotFound => "error.not_found",
        K::FolderMissing => "error.folder_missing",
        K::Locked => "error.locked",
        K::Network => "error.network",
        K::RateLimit => "error.rate_limit",
        K::Server => "error.server",
        K::Io => "error.io",
        K::Integrity => "error.integrity",
        K::Other => FALLBACK,
    }
}

/// The operating system an error message came from: the same `(os error N)` number means different
/// things on each (28 is "no space" on Linux and macOS, "out of paper" on Windows).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Windows,
    /// Linux and Android.
    Linux,
    /// macOS and iOS.
    Apple,
}

impl Platform {
    /// The system this program runs on, which is where a local engine's I/O errors come from.
    pub fn current() -> Platform {
        if cfg!(windows) {
            Platform::Windows
        } else if cfg!(any(target_os = "macos", target_os = "ios")) {
            Platform::Apple
        } else {
            Platform::Linux
        }
    }

    /// The error numbers for a full disk, for a used-up quota, and for a name too long or not valid.
    fn tables(self) -> (&'static [i32], &'static [i32], &'static [i32]) {
        match self {
            // ERROR_HANDLE_DISK_FULL, ERROR_DISK_FULL; no per-user quota number; ERROR_INVALID_NAME,
            // ERROR_FILENAME_EXCED_RANGE.
            Platform::Windows => (&[39, 112], &[], &[123, 206]),
            // ENOSPC; EDQUOT; ENAMETOOLONG.
            Platform::Linux => (&[28], &[122], &[36]),
            // ENOSPC; EDQUOT; ENAMETOOLONG.
            Platform::Apple => (&[28], &[69], &[63]),
        }
    }
}

/// The most specific entry for a failure that came as a coarse `kind` and its raw cause, for callers
/// that hold nothing more typed (the CLI and apps read the daemon's reply). It only trusts the numbers
/// the operating system itself puts in an I/O message (`(os error 28)`), read with this system's table,
/// and the engine's own whole sentences for a plain folder on a vault, never a word in a message, so a file called "Disk full notes.txt" can't change the answer.
pub fn classify(kind: crate::run::ErrorKind, raw: &str) -> &'static str {
    classify_for(Platform::current(), kind, raw)
}

/// [`classify`] for errors that came from `platform`.
pub fn classify_for(platform: Platform, kind: crate::run::ErrorKind, raw: &str) -> &'static str {
    use crate::run::ErrorKind as K;
    if matches!(kind, K::Io | K::Other)
        && let Some(code) = os_error_code(raw)
    {
        let (disk_full, disk_quota, name_refused) = platform.tables();
        if disk_full.contains(&code) {
            return "error.disk_full";
        }
        if disk_quota.contains(&code) {
            return "error.disk_quota";
        }
        if name_refused.contains(&code) {
            return "error.name_refused";
        }
    }
    // The engine's own whole sentence, so no file's name can be taken for it.
    if kind == K::Network
        && (raw == english("vault.keys_unreadable", &Values::default()) || raw == KEYS_UNREADABLE_BEFORE)
    {
        return "vault.keys_unreadable";
    }
    if kind == K::Integrity
        && let Some(key) = crate::plan_words::plain_vault_key(raw)
    {
        return key;
    }
    key_for_kind(kind)
}

/// What a run that finished with failing items says in `RunOutcome::message`: the first cause alone
/// for one item, and a count in front for several. [`partial_count`] reads the count back.
pub fn partial_message(errors: u64, first: &str) -> String {
    match errors {
        1 => first.to_owned(),
        n => format!("{n} items couldn't sync. First: {first}"),
    }
}

/// How many items a partial run's message says did not sync; None when it carries no count (one
/// failing item is worded by its cause alone, and an older engine may word it any way), so nothing
/// claims a number the message doesn't hold.
pub fn partial_count(message: &str) -> Option<u64> {
    message
        .split_once(" items couldn't sync. First: ")
        .and_then(|(n, _)| n.parse().ok())
}

/// What a sync between devices says about files a program here has open. [`files_open_count`] reads
/// the count back.
pub fn files_open_message(names: &[String]) -> String {
    format!("{}{FILES_OPEN}{}", names.len(), names.join(", "))
}

/// What a sync between devices says about names that are one name to the devices, spelled in more than
/// one way. [`names_clash`] reads them back.
pub fn names_clash_message(names: &[String]) -> String {
    format!("{NAMES_CLASH}{}", names.join(BETWEEN_NAMES))
}

/// Between two of those names: a comma can be part of one.
const BETWEEN_NAMES: &str = " | ";

/// What `vault.keys_unreadable` said up to 0.5, as runs stored then still say it.
const KEYS_UNREADABLE_BEFORE: &str = "The system's keychain couldn't be read just now, so this vault's keys can't be used. Wasl tries again later.";

const NAMES_CLASH: &str = "These names are the same name, so they don't sync until one is renamed: ";
/// What such a sync says last: the devices it couldn't finish with.
pub const NOT_WITH: &str = "; couldn't sync with ";

/// Up to five of the names a run's message says clash ([`names_clash_message`]), separated by commas.
pub fn names_clash(message: &str) -> Option<String> {
    let (_, names) = message.split_once(NAMES_CLASH)?;
    let names = names.split_once(NOT_WITH).map_or(names, |(n, _)| n);
    let mut parts = names.split(BETWEEN_NAMES);
    let some: Vec<&str> = parts.by_ref().take(5).collect();
    let more = if parts.next().is_some() { ", …" } else { "" };
    Some(format!("{}{more}", some.join(", ")))
}

/// Why a run didn't start, for one that says so in a sentence of its own.
pub fn not_started_key(message: &str) -> Option<&'static str> {
    match message {
        crate::engine::NO_PEER => Some("folder.no_device_connected"),
        crate::engine::DEVICE_REMOVED => Some("folder.device_removed"),
        crate::engine::DEVICE_REMOVED_ADD => Some("folder.device_removed_add"),
        crate::engine::HOLD_MESSAGE => Some("folder.first_preview"),
        _ => None,
    }
}

const FILES_OPEN: &str = " file(s) here are open in another program: ";

/// How many files a run's message says are open in another program ([`files_open_message`]); None
/// when it says what failed with Drive too: that comes first.
pub fn files_open_count(message: &str) -> Option<u64> {
    let (before, _) = message.split_once(FILES_OPEN)?;
    // A folder that syncs with both: Drive's part comes before the devices'.
    if before
        .split_once("Devices: ")
        .is_some_and(|(drive, _)| !drive.is_empty())
    {
        return None;
    }
    before.rsplit(' ').next()?.parse().ok()
}

/// The number in a trailing `(os error N)`, as `std::io::Error` prints it.
pub fn os_error_code(raw: &str) -> Option<i32> {
    let i = raw.rfind("(os error ")?;
    let rest = &raw[i + "(os error ".len()..];
    let end = rest.find(')')?;
    rest[..end].parse().ok()
}

/// Why an account needs to sign in again: the two causes read differently and the fix is the same.
/// Typed where it is known (the engine, when it records the problem); never read back from words.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignInCause {
    /// Google no longer accepts the saved sign-in (revoked, expired, a changed password).
    Ended,
    /// The sign-in saved on this device is missing or can't be read.
    Unreadable,
}

impl SignInCause {
    pub fn as_str(self) -> &'static str {
        match self {
            SignInCause::Ended => "ended",
            SignInCause::Unreadable => "unreadable",
        }
    }

    pub fn parse(s: &str) -> Option<SignInCause> {
        match s {
            "ended" => Some(SignInCause::Ended),
            "unreadable" => Some(SignInCause::Unreadable),
            _ => None,
        }
    }

    /// The entry that words this cause for an account on its own (the account list).
    pub fn account_key(self) -> &'static str {
        match self {
            SignInCause::Ended => "account.sign_in_ended",
            SignInCause::Unreadable => "account.sign_in_unreadable",
        }
    }

    /// The entry that words this cause for a folder that can't sync because of it.
    pub fn folder_key(self) -> &'static str {
        match self {
            SignInCause::Ended => "error.auth",
            SignInCause::Unreadable => "error.sign_in_unreadable",
        }
    }
}

/// The run-event code of a file that vanished between the scan and the read.
pub const EVENT_FILE_GONE: &str = "FILE_GONE";
/// The run-event code of an item whose name Drive or this device refuses.
pub const EVENT_NAME_REFUSED: &str = "NAME_REFUSED";
/// The action of a run event for a name left out because another item there has the same one.
pub const EVENT_NAME_CLASH: &str = "NAME_CLASH";
/// A file changed on two devices, of which both versions are in the folder now.
pub const EVENT_KEPT_BOTH: &str = "KEPT_BOTH";

/// The entry that words a run event of this `action` code, for the codes that are failures people
/// act on; `None` for the routine ones (`UPLOAD`, `SKIP`, …). Typed: the code is the engine's.
pub fn event_key(action: &str) -> Option<&'static str> {
    match action {
        EVENT_FILE_GONE => Some("error.file_gone"),
        EVENT_NAME_REFUSED => Some("error.name_refused"),
        EVENT_NAME_CLASH => Some("run.name_clash"),
        EVENT_KEPT_BOTH => Some("run.kept_both"),
        _ => None,
    }
}

/// A run event in words: its entry filled with the file's own name (the last part of its key, never
/// a path) and the folder's name. `None` when the event isn't one the catalogue words.
pub fn render_event(
    action: &str,
    file_key: Option<&str>,
    folder: &str,
    lang: Lang,
    raw: Option<&str>,
    roots: &[&str],
    secrets: &[&str],
) -> Option<Rendered> {
    let key = event_key(action)?;
    let mut values = Values::default().folder(folder);
    if let Some(name) = file_key.and_then(|k| k.rsplit('/').find(|p| !p.is_empty())) {
        values = values.file(name);
    }
    Some(render_with(key, &values, lang, raw, roots, secrets, &mut |_| {}))
}

/// The English words of `key` with `values`, for the places that must print a sentence without a
/// language to ask for (an error's `Display`, a log line). Apps and the CLI render in the
/// caller's language with [`render`].
pub fn english(key: &str, values: &Values) -> String {
    render(key, values, Lang::En, None, &[], &mut |_| {}).text
}

/// The entry with this key.
pub fn entry(key: &str) -> Option<&'static Entry> {
    ENTRIES.iter().find(|e| e.key == key)
}

/// Words, fix and details for one entry in one language: what a screen draws and an agent reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct Rendered {
    pub key: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix: Option<Fix>,
    #[serde(default, skip_serializing_if = "Values::is_empty")]
    pub values: Values,
    /// The raw cause, made safe by [`redact`]; shown collapsed. For a note about several items
    /// (`note.*`), their names, whole, as in the sentence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<String>,
}

impl Values {
    fn is_empty(&self) -> bool {
        *self == Values::default()
    }
}

fn stand_in(slot: Slot, lang: Lang) -> &'static str {
    match (slot, lang) {
        (Slot::Folder, Lang::En) => "this folder",
        (Slot::Folder, Lang::Ar) => "هذا المجلد",
        (Slot::File, Lang::En) => "a file",
        (Slot::File, Lang::Ar) => "ملف",
        (Slot::Device, Lang::En) => "another device",
        (Slot::Device, Lang::Ar) => "جهاز آخر",
        (Slot::Other, Lang::En) => "another folder",
        (Slot::Other, Lang::Ar) => "مجلد آخر",
        (Slot::Count, _) => "0",
    }
}

/// `n` as the apps write it, in both languages: Western digits, a comma between each three.
fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, d) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(d);
    }
    out
}

fn fill(template: &str, values: &Values, lang: Lang) -> String {
    let mut out = String::with_capacity(template.len() + 24);
    let mut rest = template;
    'scan: while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open..];
        for slot in [Slot::Folder, Slot::File, Slot::Device, Slot::Count, Slot::Other] {
            let tag = format!("{{{}}}", slot.name());
            if after.starts_with(&tag) {
                let v = match slot {
                    Slot::Folder => values.folder.clone(),
                    Slot::File => values.file.clone(),
                    Slot::Device => values.device.clone(),
                    Slot::Count => values.count.map(grouped),
                    Slot::Other => values.other.clone(),
                };
                out.push_str(&v.unwrap_or_else(|| stand_in(slot, lang).to_owned()));
                rest = &after[tag.len()..];
                continue 'scan;
            }
        }
        out.push('{');
        rest = &after[1..];
    }
    out.push_str(rest);
    out
}

/// Renders `key` in `lang`. A key the catalogue doesn't have renders the fallback entry, keeps the
/// requested key out of the result's `key`, and calls `log` once with a line naming it and its
/// redacted cause, so it can be added to the catalogue. The two catch-all entries log the same way. `raw` is the underlying cause; it becomes Details after [`redact`].
pub fn render(
    key: &str,
    values: &Values,
    lang: Lang,
    raw: Option<&str>,
    secrets: &[&str],
    log: &mut dyn FnMut(String),
) -> Rendered {
    render_with(key, values, lang, raw, &[], secrets, log)
}

/// [`render`] for a caller that knows more than the one folder in `values`: every folder root and
/// secret it knows are taken out of the cause ([`redact_with`]).
pub fn render_with(
    key: &str,
    values: &Values,
    lang: Lang,
    raw: Option<&str>,
    roots: &[&str],
    secrets: &[&str],
    log: &mut dyn FnMut(String),
) -> Rendered {
    let redacted = |r: &str| {
        let mut all: Vec<&str> = values.folder_root().into_iter().collect();
        all.extend_from_slice(roots);
        redact_with(r, &all, secrets)
    };
    let ent = entry(key).unwrap_or_else(|| entry(FALLBACK).expect("the fallback entry exists"));
    if ent.key == FALLBACK || ent.key == REQUEST_FALLBACK {
        let cause = raw
            .map(redacted)
            .map(|c| c.chars().take(200).collect::<String>())
            .filter(|c| !c.is_empty());
        log(match cause {
            Some(c) => {
                format!("wasl: no specific catalogue entry for error {key:?} ({c}); showing the fallback")
            }
            None => format!("wasl: no specific catalogue entry for error {key:?}; showing the fallback"),
        });
    }
    let forms = match lang {
        Lang::En => &ent.en,
        Lang::Ar => &ent.ar,
    };
    // A count the caller didn't give reads as zero, in the language's own form for none.
    let cat = plural(lang, values.count.unwrap_or(0));
    let text = fill(forms.pick(cat), values, lang);
    let details = raw.map(redacted).filter(|d| !d.is_empty());
    Rendered {
        key: ent.key.to_owned(),
        text,
        fix: ent.fix,
        values: values.clone(),
        details,
    }
}

impl Values {
    /// The folder's own path, when the caller put one in `folder`; `redact` shortens paths to it.
    fn folder_root(&self) -> Option<&str> {
        self.folder
            .as_deref()
            .filter(|f| f.contains('/') || f.contains('\\'))
    }
}

/// Makes a raw cause safe to show and to copy. Tokens, sign-in codes, `Bearer`/`Basic` credentials,
/// secret-looking `key=value` and JSON pairs, e-mail addresses and every one of `secrets` (account ids
/// and the like) become `[hidden]`. A path inside `folder_root` is cut to `Folder/…/file`; any other
/// absolute path becomes `…`, spaces in it included. The whole text is scanned, not word by word.
pub fn redact(raw: &str, folder_root: Option<&str>, secrets: &[&str]) -> String {
    redact_with(raw, &folder_root.into_iter().collect::<Vec<_>>(), secrets)
}

/// [`redact`] for a caller that knows several folder roots (every pair's folder): a path inside any of
/// them is cut to that folder's own name.
pub fn redact_with(raw: &str, roots: &[&str], secrets: &[&str]) -> String {
    use regex::{Captures, Regex};
    use std::sync::OnceLock;
    struct Rules {
        credential: Regex,
        pair: Regex,
        token: Regex,
        email: Regex,
        marked: Regex,
        windows_path: Regex,
        unix_path: Regex,
    }
    static RULES: OnceLock<Rules> = OnceLock::new();
    let r = RULES.get_or_init(|| {
        // A path runs to the next whitespace; a space stays inside it only when the next piece holds
        // a separator too (`Jane Doe\x.txt`), so words after a path ("isn't in a view") stay.
        let chunk = r#"[^\s'"<>|*?]*"#;
        let tail = format!(r#"{chunk}(?: {chunk}[\\/]{chunk})*"#);
        let re = |p: &str| Regex::new(p).expect("a fixed pattern");
        Rules {
            credential: re(r"(?i)\b(bearer|basic)\s+[A-Za-z0-9._~+/=-]+"),
            pair: re(
                r#"(?i)\b("?(?:[\w-]*(?:access[_-]?token|refresh[_-]?token|id[_-]?token|token|client[_-]?secret|password|passphrase|access[_-]?key(?:[_-]?id)?|api[_-]?key|private[_-]?key|secret(?:[_-]?access[_-]?key)?|authorization|cookie|session[_-]?id|account[_-]?id|permission[_-]?id|email(?:[_-]?address)?|display[_-]?name|user(?:[_-]?(?:name|id))?)|code)"?\s*[:=]\s*)("[^"]*"|'[^']*'|[^\s&,;}]+)"#,
            ),
            token: re(r"(?i)(?:ya29\.|1//|eyJ|gho_|ghp_|sk-|GOCSPX-)[A-Za-z0-9._\-/]+"),
            email: re(r"[\w.+-]+@[\w-]+(?:\.[\w-]+)+"),
            marked: re(&format!("\u{2}R(\\d+)\u{2}({tail})")),
            // The drive letter must not sit inside a word: `s:/` in `https://` is not a drive.
            windows_path: re(&format!(r#"(^|[^A-Za-z0-9])([A-Za-z]:[\\/]{tail})"#)),
            unix_path: re(&format!(r#"(^|[\s'"(=])(/[^\s/]{tail})"#)),
        }
    });
    let mut text = raw.to_owned();
    for s in secrets.iter().filter(|s| !s.is_empty()) {
        text = text.replace(s, "[hidden]");
    }
    text = r.credential.replace_all(&text, "$1 [hidden]").into_owned();
    text = r.pair.replace_all(&text, "${1}[hidden]").into_owned();
    text = r.token.replace_all(&text, "[hidden]").into_owned();
    text = r.email.replace_all(&text, "[hidden]").into_owned();
    // Longest first, so a folder inside another is cut to its own name; each root counts once.
    let mut roots: Vec<&str> = roots
        .iter()
        .map(|f| f.trim_end_matches(['/', '\\']))
        .filter(|f| !f.is_empty())
        .collect();
    roots.sort_by_key(|f| std::cmp::Reverse(f.len()));
    roots.dedup();
    let mut names: Vec<&str> = Vec::new();
    for (i, root) in roots.iter().enumerate() {
        let variants: Vec<String> = [root.to_string(), root.replace('\\', "/"), root.replace('/', "\\")]
            .iter()
            .map(|v| regex::escape(v))
            .collect();
        // The root counts only as a whole name: `/a/Life` is not the start of `/a/LifeOS2/x`.
        let inside =
            Regex::new(&format!(r"(?:{})([\\/]|[^\w\\/.-]|$)", variants.join("|"))).expect("a built pattern");
        let mark = format!("\u{2}R{i}\u{2}${{1}}");
        text = inside.replace_all(&text, mark.as_str()).into_owned();
        names.push(root.rsplit(['/', '\\']).next().unwrap_or(root));
    }
    text = r
        .marked
        .replace_all(&text, |c: &Captures| {
            let name = c[1]
                .parse::<usize>()
                .ok()
                .and_then(|i| names.get(i).copied())
                .unwrap_or("…");
            let (body, rest) = split_punct(&c[2]);
            let parts: Vec<&str> = body.split(['/', '\\']).filter(|p| !p.is_empty()).collect();
            let short = match parts.as_slice() {
                [] => name.to_owned(),
                [one] => format!("{name}/{one}"),
                [.., last] => format!("{name}/…/{last}"),
            };
            format!("{short}{rest}")
        })
        .into_owned();
    text = r
        .windows_path
        .replace_all(&text, |c: &Captures| {
            format!("{}…{}", &c[1], split_punct(&c[2]).1)
        })
        .into_owned();
    text = r
        .unix_path
        .replace_all(&text, |c: &Captures| {
            format!("{}…{}", &c[1], split_punct(&c[2]).1)
        })
        .into_owned();
    text
}

/// Splits trailing sentence punctuation off a matched path: `x.txt:` is `x.txt` and `:`.
fn split_punct(path: &str) -> (&str, &str) {
    let cut = path.trim_end_matches([':', ',', ';', '.', ')']).len();
    path.split_at(cut)
}

/// The reference document: one section per entry, generated from [`ENTRIES`].
pub fn reference_markdown() -> String {
    let mut s = String::from(
        "# Status and error words\n\n\
         Generated from `engine/crates/wasl-proto/src/words.rs`; do not edit by hand. Run\n\
         `WASL_BLESS=1 cargo test -p wasl-proto words` after changing the catalogue.\n\n\
         Every status and error Wasl shows is one of these entries. The key is stable: a script or an\n\
         agent acts on the key, the typed values and the fix, never on the sentence. Values in the words\n\
         are written `{name}`; the engine fills them and renders the entry in the caller's language,\n\
         falling back to English.\n\n",
    );
    for ent in ENTRIES {
        s.push_str(&format!("## `{}`\n\n", ent.key));
        s.push_str(&format!("- Note: {}\n", ent.note));
        let slots: Vec<&str> = ent.slots.iter().map(|x| x.name()).collect();
        s.push_str(&format!(
            "- Values: {}\n",
            if slots.is_empty() {
                "none".into()
            } else {
                slots.join(", ")
            }
        ));
        s.push_str(&format!(
            "- Fix: {}\n",
            ent.fix
                .map_or("none".to_owned(), |f| format!("`{}`", fix_name(f)))
        ));
        for (lang, forms) in [("English", &ent.en), ("Arabic", &ent.ar)] {
            for (cat, text) in [
                ("zero", forms.zero),
                ("one", forms.one),
                ("two", forms.two),
                ("few", forms.few),
                ("many", forms.many),
                ("other", Some(forms.other)),
            ] {
                if let Some(t) = text {
                    if ent.slots.contains(&Slot::Count) {
                        s.push_str(&format!("- {lang} ({cat}): {t}\n"));
                    } else {
                        s.push_str(&format!("- {lang}: {t}\n"));
                    }
                }
            }
        }
        s.push('\n');
    }
    s.push_str(&crate::run_items::fixes_markdown());
    s
}

pub(crate) fn fix_name(f: Fix) -> String {
    serde_json::to_value(f)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quiet() -> impl FnMut(String) {
        |_| {}
    }

    /// As both apps write a number: a title said "2,456" above a sentence that said "2456" (#214).
    #[test]
    fn a_large_number_is_written_in_groups_of_three() {
        let said = |n, lang| fill("{count} x", &Values::default().count(n), lang);
        for (n, text) in [
            (0, "0"),
            (999, "999"),
            (1000, "1,000"),
            (2456, "2,456"),
            (1_234_567, "1,234,567"),
        ] {
            for lang in [Lang::En, Lang::Ar] {
                assert_eq!(format!("{text} x"), said(n, lang));
            }
        }
    }

    #[test]
    fn every_entry_is_complete() {
        let mut seen = std::collections::HashSet::new();
        for ent in ENTRIES {
            assert!(seen.insert(ent.key), "duplicate key {}", ent.key);
            assert!(
                !ent.note.trim().is_empty(),
                "{} has no translator's note",
                ent.key
            );
            for (lang, forms) in [("en", &ent.en), ("ar", &ent.ar)] {
                assert!(!forms.other.trim().is_empty(), "{} lacks {lang} text", ent.key);
                for t in forms.all() {
                    assert!(!t.trim().is_empty(), "{} has an empty {lang} form", ent.key);
                    for slot in [Slot::Folder, Slot::File, Slot::Device, Slot::Count, Slot::Other] {
                        if t.contains(&format!("{{{}}}", slot.name())) {
                            assert!(
                                ent.slots.contains(&slot),
                                "{} {lang} uses {{{}}} without declaring it",
                                ent.key,
                                slot.name()
                            );
                        }
                    }
                }
            }
            let plural_entry = ent.slots.contains(&Slot::Count);
            if plural_entry {
                assert!(ent.en.one.is_some(), "{} needs an English 'one' form", ent.key);
                let a = &ent.ar;
                assert!(
                    a.zero.is_some()
                        && a.one.is_some()
                        && a.two.is_some()
                        && a.few.is_some()
                        && a.many.is_some(),
                    "{} needs all six Arabic forms",
                    ent.key
                );
            } else {
                let forms = [&ent.en, &ent.ar];
                assert!(
                    forms.iter().all(|f| f.zero.is_none()
                        && f.one.is_none()
                        && f.two.is_none()
                        && f.few.is_none()
                        && f.many.is_none()),
                    "{} has plural forms but takes no count",
                    ent.key
                );
            }
        }
    }

    #[test]
    fn plurals_in_english_and_arabic() {
        let r = |n, lang| {
            render(
                "status.folders_need_you",
                &Values::default().count(n),
                lang,
                None,
                &[],
                &mut quiet(),
            )
            .text
        };
        assert_eq!(r(1, Lang::En), "1 folder needs you");
        assert_eq!(r(2, Lang::En), "2 folders need you");
        assert_eq!(r(0, Lang::Ar), "لا مجلدات تحتاج إليك");
        assert_eq!(r(1, Lang::Ar), "مجلد واحد يحتاج إليك");
        assert_eq!(r(2, Lang::Ar), "مجلدان يحتاجان إليك");
        assert_eq!(r(3, Lang::Ar), "3 مجلدات تحتاج إليك");
        assert_eq!(r(11, Lang::Ar), "11 مجلدًا يحتاج إليك");
        assert_eq!(r(100, Lang::Ar), "100 مجلد يحتاج إليك");
        assert_eq!(r(102, Lang::Ar), "102 مجلد يحتاج إليك");
    }

    #[test]
    fn every_run_error_kind_has_its_entry() {
        use crate::run::ErrorKind as K;
        let want = [
            (K::Auth, "error.auth"),
            (K::Permission, "error.permission"),
            (K::Quota, "error.quota"),
            (K::NotFound, "error.not_found"),
            (K::FolderMissing, "error.folder_missing"),
            (K::Locked, "error.locked"),
            (K::Network, "error.network"),
            (K::RateLimit, "error.rate_limit"),
            (K::Server, "error.server"),
            (K::Io, "error.io"),
            (K::Integrity, "error.integrity"),
            (K::Other, FALLBACK),
        ];
        assert_eq!(want.len(), K::ALL.len(), "a kind without a row here");
        for kind in K::ALL {
            assert!(want.iter().any(|(k, _)| *k == kind), "{kind:?} has no row");
        }
        for (kind, key) in want {
            assert_eq!(key_for_kind(kind), key);
            assert!(entry(key).is_some(), "{key} is not in the catalogue");
        }
    }

    /// Issue #33: whatever the cause says, no kind of failure shows a code such as `internal_failure`
    /// (or the system's own words) in either language; the cause is only ever Details.
    #[test]
    fn no_kind_of_failure_shows_a_bare_internal_code() {
        use crate::run::ErrorKind as K;
        let causes = [
            "internal_failure",
            "INTERNAL_FAILURE",
            "E_UNEXPECTED (os error 5)",
            "",
        ];
        for kind in K::ALL {
            for raw in causes {
                for lang in [Lang::En, Lang::Ar] {
                    let key = classify_for(Platform::Linux, kind, raw);
                    let r = render(
                        key,
                        &Values::default().folder("Photos").file("a.txt"),
                        lang,
                        Some(raw),
                        &[],
                        &mut quiet(),
                    );
                    assert!(!r.text.trim().is_empty(), "{kind:?} {lang:?}");
                    for bad in ["internal_failure", "INTERNAL_FAILURE", "E_UNEXPECTED", "os error"] {
                        assert!(!r.text.contains(bad), "{kind:?} {lang:?} shows {bad}: {}", r.text);
                    }
                    assert!(r.fix.is_some() || kind == K::Other, "{kind:?} names no fix");
                }
            }
        }
    }

    #[test]
    fn each_failure_people_hit_has_its_own_entry_with_a_fix_in_both_languages() {
        let cases: [(&str, Fix, &[Slot]); 8] = [
            ("error.file_gone", Retry, &[File]),
            ("error.disk_full", OpenStorageSettings, &[File, Folder]),
            ("error.quota", OpenDriveStorage, &[Folder]),
            ("error.folder_missing", OpenFolder, &[Folder]),
            ("error.name_refused", OpenToRename, &[File]),
            ("error.auth", SignInAgain, &[Folder]),
            ("error.sign_in_unreadable", SignInAgain, &[Folder]),
            ("account.sign_in_unreadable", SignInAgain, &[]),
        ];
        let mut keys = std::collections::HashSet::new();
        for (key, fix, slots) in cases {
            assert!(keys.insert(key), "{key} twice");
            let ent = entry(key).unwrap_or_else(|| panic!("{key} is not in the catalogue"));
            assert_eq!(Some(fix), ent.fix, "{key}");
            assert_eq!(slots, ent.slots, "{key}");
            let v = Values::default().folder("Photos").file("a.txt");
            let en = render(key, &v, Lang::En, None, &[], &mut quiet());
            let ar = render(key, &v, Lang::Ar, None, &[], &mut quiet());
            assert_ne!(en.text, ar.text, "{key} reads the same in both languages");
            assert!(
                ar.text.chars().any(|c| ('\u{600}'..='\u{6ff}').contains(&c)),
                "{key}"
            );
            // What happened and what to do, with the names the person knows.
            if slots.contains(&File) {
                assert!(en.text.contains("a.txt") && ar.text.contains("a.txt"), "{key}");
            }
            if slots.contains(&Folder) {
                assert!(en.text.contains("Photos") && ar.text.contains("Photos"), "{key}");
            }
        }
    }

    #[test]
    fn a_sign_in_cause_is_typed_and_has_its_words_for_an_account_and_for_a_folder() {
        assert_eq!("account.sign_in_ended", SignInCause::Ended.account_key());
        assert_eq!(
            "account.sign_in_unreadable",
            SignInCause::Unreadable.account_key()
        );
        assert_eq!("error.auth", SignInCause::Ended.folder_key());
        assert_eq!("error.sign_in_unreadable", SignInCause::Unreadable.folder_key());
        for cause in [SignInCause::Ended, SignInCause::Unreadable] {
            assert_eq!(Some(cause), SignInCause::parse(cause.as_str()));
            assert_eq!(
                format!("\"{}\"", cause.as_str()),
                serde_json::to_string(&cause).unwrap()
            );
            for key in [cause.account_key(), cause.folder_key()] {
                assert_eq!(Some(Fix::SignInAgain), entry(key).unwrap().fix, "{key}");
            }
        }
        assert_eq!(None, SignInCause::parse("INTERNAL_FAILURE"));
        // The two causes never read alike.
        let say = |c: SignInCause| {
            render(
                c.account_key(),
                &Values::default(),
                Lang::En,
                None,
                &[],
                &mut quiet(),
            )
            .text
        };
        assert_ne!(say(SignInCause::Ended), say(SignInCause::Unreadable));
    }

    /// A vanished file and a refused name are typed run events; their words take the file's name,
    /// never its path, and a routine event has none.
    #[test]
    fn a_run_event_of_a_failure_people_act_on_has_words_with_the_file_name() {
        let words = |action: &str, lang| {
            render_event(
                action,
                Some("Trips/2024/photo one.jpg"),
                "Photos",
                lang,
                Some("No such file (os error 2) at /home/me/Photos/Trips/2024/photo one.jpg"),
                &["/home/me/Photos"],
                &[],
            )
        };
        let gone = words(EVENT_FILE_GONE, Lang::En).unwrap();
        assert_eq!("error.file_gone", gone.key);
        assert_eq!(Some(Fix::Retry), gone.fix);
        assert_eq!(Some("photo one.jpg"), gone.values.file.as_deref());
        assert_eq!(
            "photo one.jpg was gone before Wasl could sync it, so it was skipped.",
            gone.text
        );
        assert!(!gone.text.contains("Trips"), "{}", gone.text);
        assert_eq!(
            Some("No such file (os error 2) at Photos/…/photo one.jpg"),
            gone.details.as_deref()
        );
        let refused = words(EVENT_NAME_REFUSED, Lang::Ar).unwrap();
        assert_eq!("error.name_refused", refused.key);
        assert_eq!(Some(Fix::OpenToRename), refused.fix);
        assert!(refused.text.contains("photo one.jpg"), "{}", refused.text);
        for routine in ["UPLOAD", "DOWNLOAD", "SKIP", "ERROR", "INFO", "CONFLICT"] {
            assert!(words(routine, Lang::En).is_none(), "{routine}");
        }
    }

    #[test]
    fn no_entry_shows_a_bare_internal_code() {
        for ent in ENTRIES {
            for t in ent.en.all().chain(ent.ar.all()) {
                let bare = t
                    .split(|c: char| c.is_whitespace() || "{}.,:'\"".contains(c))
                    .any(|w| w.contains('_') || (w.len() > 2 && w.chars().all(|c| c.is_ascii_uppercase())));
                assert!(!bare, "{} shows a bare code: {t}", ent.key);
            }
        }
    }

    #[test]
    fn missing_language_falls_back_to_english() {
        assert_eq!(Lang::parse("fr_FR"), None);
        assert_eq!(Lang::parse("ar-EG"), Some(Lang::Ar));
    }

    #[test]
    fn an_unknown_key_or_an_other_error_gets_the_fallback_and_one_log_line() {
        let mut lines = Vec::new();
        let r = render(
            "error.never_heard_of_it",
            &Values::default().folder("LifeOS"),
            Lang::En,
            Some("boom"),
            &[],
            &mut |l| lines.push(l),
        );
        assert_eq!(r.key, FALLBACK);
        assert_eq!(
            r.text,
            "Something went wrong syncing LifeOS. Wasl will try again at the next sync."
        );
        assert_eq!(r.fix, Some(Fix::Retry));
        assert_eq!(r.details.as_deref(), Some("boom"));
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("error.never_heard_of_it"));
        // An error kind the engine itself calls Other reaches the fallback by key, and logs too.
        let mut other = Vec::new();
        let r = render(
            key_for_kind(crate::run::ErrorKind::Other),
            &Values::default(),
            Lang::En,
            None,
            &[],
            &mut |l| other.push(l),
        );
        assert_eq!(r.key, FALLBACK);
        assert_eq!(other.len(), 1);
        let mut known = Vec::new();
        render(
            "error.network",
            &Values::default(),
            Lang::En,
            None,
            &[],
            &mut |l| known.push(l),
        );
        assert!(known.is_empty(), "a known key logs nothing");
    }

    #[test]
    fn a_missing_value_reads_plainly_and_a_value_is_not_filled_twice() {
        let r = render(
            "error.disk_full",
            &Values::default(),
            Lang::En,
            None,
            &[],
            &mut quiet(),
        );
        assert_eq!(
            r.text,
            "This device's storage is full, so Wasl couldn't save a file in this folder."
        );
        let r = render(
            "error.disk_full",
            &Values::default().file("{folder}").folder("Docs"),
            Lang::En,
            None,
            &[],
            &mut quiet(),
        );
        assert_eq!(
            r.text,
            "This device's storage is full, so Wasl couldn't save {folder} in Docs."
        );
    }

    #[test]
    fn only_the_operating_systems_error_numbers_pick_the_specific_entries() {
        use crate::run::ErrorKind as K;
        use Platform::*;
        // The same number means different things on each system: 28 is "no space" on Linux and macOS
        // but "out of paper" on Windows; 63 is "name too long" on macOS only; 39 is "disk full" on
        // Windows but "directory not empty" on Linux.
        let cases = [
            (
                Linux,
                K::Io,
                "No space left on device (os error 28)",
                "error.disk_full",
            ),
            (
                Apple,
                K::Io,
                "No space left on device (os error 28)",
                "error.disk_full",
            ),
            (Windows, K::Io, "Out of paper. (os error 28)", "error.io"),
            (
                Windows,
                K::Io,
                "There is not enough space on the disk. (os error 112)",
                "error.disk_full",
            ),
            (
                Windows,
                K::Io,
                "The disk is full. (os error 39)",
                "error.disk_full",
            ),
            (Linux, K::Io, "Directory not empty (os error 39)", "error.io"),
            (Linux, K::Io, "boom (os error 112)", "error.io"),
            (
                Linux,
                K::Io,
                "Disk quota exceeded (os error 122)",
                "error.disk_quota",
            ),
            (
                Apple,
                K::Io,
                "Disk quota exceeded (os error 69)",
                "error.disk_quota",
            ),
            (Apple, K::Io, "boom (os error 122)", "error.io"),
            (
                Windows,
                K::Io,
                "The filename or extension is too long. (os error 206)",
                "error.name_refused",
            ),
            (
                Windows,
                K::Io,
                "The filename is not valid. (os error 123)",
                "error.name_refused",
            ),
            (Windows, K::Io, "File name too long (os error 36)", "error.io"),
            (
                Linux,
                K::Io,
                "File name too long (os error 36)",
                "error.name_refused",
            ),
            (Linux, K::Io, "boom (os error 63)", "error.io"),
            (Linux, K::Io, "boom (os error 123)", "error.io"),
            (
                Apple,
                K::Io,
                "File name too long (os error 63)",
                "error.name_refused",
            ),
            (Apple, K::Io, "boom (os error 36)", "error.io"),
            (Windows, K::Io, "boom (os error 281)", "error.io"),
            // A refused permission stays a permission problem, whatever number it carries.
            (
                Linux,
                K::Permission,
                "File name too long (os error 36)",
                "error.permission",
            ),
            (
                Windows,
                K::Permission,
                "access denied (os error 123)",
                "error.permission",
            ),
            // Drive's quota is not this device's disk.
            (Linux, K::Quota, "quota (os error 28)", "error.quota"),
            (
                Linux,
                K::Permission,
                "Disk full notes.txt: access denied (os error 5)",
                "error.permission",
            ),
            (
                Linux,
                K::Auth,
                "invalid_grant: token has been expired or revoked",
                "error.auth",
            ),
            (
                Linux,
                K::NotFound,
                "This pair has no Drive folder",
                "error.not_found",
            ),
            (Linux, K::Network, "dns error", "error.network"),
        ];
        for (platform, kind, raw, key) in cases {
            assert_eq!(classify_for(platform, kind, raw), key, "{platform:?} {raw}");
            assert!(entry(key).is_some());
        }
        // The caller's own platform is the default.
        assert_eq!(
            classify(K::Io, "boom (os error 281)"),
            classify_for(Platform::current(), K::Io, "boom (os error 281)")
        );
        let fix = |k| entry(k).unwrap().fix;
        assert_eq!(fix("error.disk_full"), Some(Fix::OpenStorageSettings));
        assert_eq!(fix("error.quota"), Some(Fix::OpenDriveStorage));
        assert_eq!(fix("error.name_refused"), Some(Fix::OpenToRename));
    }

    #[test]
    fn a_locked_entry_speaks_of_a_locked_vault_not_a_busy_file() {
        // The engine's Locked is a vault whose keys this device doesn't hold (wasld vaults.rs, ffi).
        for key in ["error.locked", "request.locked"] {
            let ent = entry(key).unwrap();
            assert_eq!(ent.fix, Some(Fix::UnlockVault), "{key}");
            for t in ent.en.all() {
                assert!(t.contains("locked"), "{key}: {t}");
                assert!(
                    !t.contains("another program") && !t.contains("in use"),
                    "{key}: {t}"
                );
            }
            for t in ent.ar.all() {
                assert!(t.contains("مقفل"), "{key}: {t}");
            }
        }
    }

    #[test]
    fn a_request_has_its_own_words_for_every_kind() {
        // A request the person made (a CLI command) never reads as a sync: no "sync", no folder.
        for key in [
            "request.auth",
            "request.network",
            "request.permission",
            "request.not_found",
            "request.locked",
            "request.other",
        ] {
            let ent = entry(key).unwrap_or_else(|| panic!("{key} is not in the catalogue"));
            assert!(ent.slots.is_empty(), "{key} takes no values");
            for t in ent.en.all() {
                assert!(!t.contains("sync"), "{key}: {t}");
            }
        }
        assert_eq!(entry("request.auth").unwrap().fix, Some(Fix::SignInAgain));
        assert_eq!(entry("request.network").unwrap().fix, Some(Fix::Retry));
        // The catch-all for requests is an unknown error too: it logs, with the redacted cause.
        let mut lines = Vec::new();
        let r = render(
            "request.other",
            &Values::default(),
            Lang::En,
            Some("boom for user@example.com"),
            &[],
            &mut |l| lines.push(l),
        );
        assert_eq!(r.key, "request.other");
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("boom for [hidden]"), "{lines:?}");
        assert!(!lines[0].contains("user@example.com"));
    }

    #[test]
    fn a_partial_run_says_how_many_items_did_not_sync() {
        assert_eq!(partial_message(1, "Photo a.jpg: failed"), "Photo a.jpg: failed");
        // One failing item carries no count in its message, so none can be read back.
        assert_eq!(partial_count(&partial_message(1, "Photo a.jpg: failed")), None);
        assert_eq!(partial_count(&partial_message(7, "Photo a.jpg: failed")), Some(7));
        assert_eq!(partial_count("some text with no count"), None);
        let r = |n, lang| {
            render(
                "run.partial",
                &Values::default().folder("Docs").count(n),
                lang,
                Some(&partial_message(n, "x")),
                &[],
                &mut quiet(),
            )
        };
        assert_eq!(
            r(1, Lang::En).text,
            "1 item in Docs didn't sync. Wasl will try again at the next sync."
        );
        assert_eq!(
            r(3, Lang::En).text,
            "3 items in Docs didn't sync. Wasl will try again at the next sync."
        );
        assert!(r(3, Lang::Ar).text.contains('3') && r(3, Lang::Ar).text.contains("Docs"));
        assert!(
            r(3, Lang::En)
                .details
                .unwrap()
                .starts_with("3 items couldn't sync")
        );
    }

    #[test]
    fn a_catch_all_logs_the_cause_it_could_not_name() {
        let mut lines = Vec::new();
        render(
            FALLBACK,
            &Values::default(),
            Lang::En,
            Some("weird failure at C:\\Users\\Jane Doe\\x.txt"),
            &[],
            &mut |l| lines.push(l),
        );
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("weird failure"), "{lines:?}");
        assert!(!lines[0].contains("Jane"), "{lines:?}");
    }

    #[test]
    fn no_entry_claims_what_it_cannot_know() {
        // After a failure the engine may have changed or kept other files, and a run reports only
        // its first cause, so no entry says nothing changed, nothing was lost, or the rest synced.
        for ent in ENTRIES {
            for t in ent.en.all().chain(ent.ar.all()) {
                let lower = t.to_lowercase();
                for claim in [
                    "nothing was changed",
                    "nothing was lost",
                    "the rest",
                    "everything else",
                    "لم يتغير شيء",
                    "لم يضع شيء",
                    "بقية",
                ] {
                    assert!(!lower.contains(claim), "{}: claims {claim:?}: {t}", ent.key);
                }
            }
        }
    }

    fn planted(raw: &str, root: Option<&str>) -> String {
        redact(raw, root, &["acct-7f3"])
    }

    #[test]
    fn details_never_hold_tokens_accounts_or_outside_paths() {
        let cases = [
            "request failed for Bearer ya29.A0planted-token on acct-7f3",
            r#"{"access_token":"ya29.abc","refresh_token":"opaque-refresh-xyz","client_secret":"GOCSPX-planted"}"#,
            "GET /cb?code=4/0AplantedCode&state=x failed",
            "Authorization: Basic dXNlcjpwbGFudGVkcGFzcw==",
            "sent to user@example.com",
            "failed to open C:\\Users\\Jane Doe\\Documents\\x.txt: denied",
            "cannot read /home/user/Secret Stuff/other.txt (os error 5)",
            "path=/home/user/Secret/other.txt",
            "key=acct-7f3",
        ];
        for raw in cases {
            let d = planted(raw, None);
            for leak in [
                "ya29",
                "opaque-refresh",
                "GOCSPX",
                "4/0Aplanted",
                "dXNlcjp",
                "user@example.com",
                "Jane",
                "Doe",
                "Secret",
                "acct-7f3",
                "C:\\Users",
                "/home/user",
            ] {
                assert!(!d.contains(leak), "{leak} leaked from {raw:?}: {d}");
            }
        }
        assert_eq!(
            planted("failed to open C:\\Users\\Jane Doe\\x.txt: denied", None),
            "failed to open …: denied"
        );
    }

    #[test]
    fn a_path_in_the_folder_is_cut_to_the_folder() {
        let d = redact(
            "cannot open C:\\Users\\a b\\LifeOS\\x\\y\\z.txt: denied",
            Some("C:\\Users\\a b\\LifeOS"),
            &[],
        );
        assert_eq!(d, "cannot open LifeOS/…/z.txt: denied");
        let d = redact(
            "bad '/home/user/LifeOS/a/b.txt' and /home/user/Other/c.txt (os error 2)",
            Some("/home/user/LifeOS"),
            &[],
        );
        assert_eq!(d, "bad 'LifeOS/…/b.txt' and … (os error 2)");
        // A sibling that only starts with the folder's name is outside the folder.
        let d = redact(
            "cannot open /home/user/LifeOS2/x/y.txt: denied",
            Some("/home/user/LifeOS"),
            &[],
        );
        assert_eq!(d, "cannot open …: denied");
    }

    #[test]
    fn a_secret_key_is_hidden_in_any_spelling() {
        // Google-style JSON and form bodies: camelCase, snake_case, any case, with or without quotes.
        let hidden = [
            r#"{"refreshToken":"1//0gOpaqueRefresh","accessToken":"ya29.A0Opaque","idToken":"abc.def.ghi"}"#,
            r#"{"access_token": "opaque-1", "refresh_token": "opaque-2", "token_type": "Bearer", "expires_in": 3599}"#,
            r#"{"clientSecret":"opaque-3","client_secret":"opaque-4","apiKey":"opaque-5","api_key":"opaque-6"}"#,
            r#"{"accountId":123456789,"account_id":"opaque-7","emailAddress":"someone@example.com"}"#,
            r#"{"displayName":"JaneDoe","permissionId":"opaque-8","userName":"opaque-9"}"#,
            "request failed: apiKey=opaque-10&alt=json",
            "accountId: 123456789 rejected",
            "REFRESHTOKEN=opaque-11 and Client-Secret: opaque-12",
            "x-api-key: opaque-13",
            "Set-Cookie: sessionId=opaque-14; Path=/",
            "privateKey: opaque-15",
        ];
        for raw in hidden {
            let d = redact(raw, None, &[]);
            for planted in raw
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '.' || c == '/'))
                .filter(|w| {
                    w.starts_with("opaque")
                        || w.starts_with("ya29")
                        || w.starts_with("1//")
                        || *w == "123456789"
                        || *w == "abc.def.ghi"
                        || w.starts_with("someone")
                        || *w == "JaneDoe"
                })
            {
                assert!(!d.contains(planted), "{planted} leaked from {raw:?}: {d}");
            }
            assert!(d.contains("[hidden]"), "{raw:?}: {d}");
        }
        // What is not a secret stays readable.
        let d = redact(
            r#"{"token_type":"Bearer","expires_in":3599,"scope":"drive"}"#,
            None,
            &[],
        );
        assert!(
            d.contains("expires_in") && d.contains("3599") && d.contains("drive"),
            "{d}"
        );
        assert_eq!(
            redact("zipCode: 12345, errorCode: 5", None, &[]),
            "zipCode: 12345, errorCode: 5"
        );
    }

    #[test]
    fn a_url_is_not_read_as_a_windows_path() {
        // `s:/` in `https://` is not a drive letter: no boundary before it, no path.
        for raw in [
            "GET https://www.googleapis.com/drive/v3/files failed: 403",
            "the redirect to http://localhost:8080/cb failed",
            "see (https://example.com/a/b?x=1) and ftp://host/dir/file.txt",
        ] {
            assert_eq!(redact(raw, None, &[]), raw);
        }
        // A real drive path is still cut, at the start, after a space and after a quote.
        assert_eq!(redact(r"C:\Users\user\x.txt: denied", None, &[]), "…: denied");
        assert_eq!(
            redact(r"cannot open C:\Users\user\x.txt: denied", None, &[]),
            "cannot open …: denied"
        );
        assert_eq!(
            redact(r#"open "D:/a/b c/d.txt" failed"#, None, &[]),
            r#"open "…" failed"#
        );
    }

    #[test]
    fn a_secret_key_with_a_prefix_is_hidden_and_a_code_is_not_a_secret() {
        for (raw, planted) in [
            ("oauth_token=opaque-1&x=1", "opaque-1"),
            ("session_token: opaque-2", "opaque-2"),
            ("userAccountId=opaque-3", "opaque-3"),
            ("appSecret=opaque-4", "opaque-4"),
            ("AWS_SECRET_ACCESS_KEY=opaque-5", "opaque-5"),
            ("AWS_ACCESS_KEY_ID=opaque-5b", "opaque-5b"),
            (r#"{"oauth_token":"opaque-6","appSecret":"opaque-7"}"#, "opaque-6"),
            (r#"{"oauth_token":"opaque-6","appSecret":"opaque-7"}"#, "opaque-7"),
            ("x-session-id: opaque-8", "opaque-8"),
            ("userEmail=opaque-9", "opaque-9"),
        ] {
            let d = redact(raw, None, &[]);
            assert!(!d.contains(planted), "{planted} leaked from {raw:?}: {d}");
            assert!(d.contains("[hidden]"), "{raw:?}: {d}");
        }
        // The key stays; only the value goes.
        assert_eq!(
            redact("AWS_SECRET_ACCESS_KEY=opaque-5", None, &[]),
            "AWS_SECRET_ACCESS_KEY=[hidden]"
        );
        // A prefixed `code` is a status, not a secret.
        for raw in [
            "zipCode=94107 errorCode: 404",
            "error_code=17, statusCode=500",
            "ZIP_CODE: 94107",
        ] {
            assert_eq!(redact(raw, None, &[]), raw);
        }
    }

    #[test]
    fn a_locked_entry_without_a_folder_does_not_double_the_noun() {
        let r = |lang, values: &Values| render("error.locked", values, lang, None, &[], &mut quiet()).text;
        let none = Values::default();
        assert_eq!(
            r(Lang::En, &none).matches("folder").count(),
            1,
            "{}",
            r(Lang::En, &none)
        );
        assert_eq!(
            r(Lang::Ar, &none).matches("المجلد").count(),
            1,
            "{}",
            r(Lang::Ar, &none)
        );
        let named = Values::default().folder("Photos");
        assert!(r(Lang::En, &named).contains("Photos"));
        assert!(r(Lang::Ar, &named).contains("Photos"));
        assert_eq!(
            r(Lang::En, &named).matches("folder").count(),
            0,
            "{}",
            r(Lang::En, &named)
        );
    }

    #[test]
    fn every_folder_root_the_caller_knows_is_shortened() {
        let d = redact_with(
            "a /home/me/Photos/docs/x.txt, b /home/me/Work/z.txt, c /home/me/PhotosOld/q.txt",
            &["/home/me/Work", "/home/me/Photos"],
            &[],
        );
        assert_eq!(d, "a Photos/…/x.txt, b Work/z.txt, c …");
        // One root through the older entry point is the same.
        assert_eq!(
            redact("/home/me/Work/z.txt", Some("/home/me/Work"), &[]),
            "Work/z.txt"
        );
    }

    #[test]
    fn a_missing_count_reads_as_a_real_zero() {
        let r = |lang| {
            render(
                "status.folders_need_you",
                &Values::default(),
                lang,
                None,
                &[],
                &mut quiet(),
            )
            .text
        };
        assert_eq!(r(Lang::En), "0 folders need you");
        // Arabic has its own form for none, not "0" under the form for many.
        assert_eq!(r(Lang::Ar), "لا مجلدات تحتاج إليك");
    }

    #[test]
    fn a_partial_run_with_no_count_claims_no_number() {
        let ent = entry("run.partial_some").expect("the entry without a number");
        assert_eq!(ent.slots, &[Slot::Folder]);
        for t in ent.en.all().chain(ent.ar.all()) {
            assert!(!t.contains("{count}"), "{t}");
            assert!(!t.chars().any(|c| c.is_ascii_digit()), "{t}");
        }
        let r = render(
            "run.partial_some",
            &Values::default().folder("Docs"),
            Lang::En,
            Some("boom"),
            &[],
            &mut quiet(),
        );
        assert_eq!(
            r.text,
            "Wasl couldn't sync everything in Docs. It will try again at the next sync."
        );
        assert_eq!(r.fix, Some(Fix::Retry));
    }

    #[test]
    fn a_catch_all_failure_promises_only_what_the_engine_does() {
        // The engine retries a failed run at the next sync. Nothing here says it retries "by itself",
        // right away or in a moment for an error whose cause isn't known.
        for key in ["error.io", "error.network"] {
            let ent = entry(key).unwrap();
            for t in ent.en.all() {
                assert!(t.contains("next sync"), "{key}: {t}");
                assert!(!t.contains("by itself") && !t.contains("moment"), "{key}: {t}");
            }
            for t in ent.ar.all() {
                assert!(t.contains("المزامنة التالية"), "{key}: {t}");
                assert!(!t.contains("من تلقاء نفسه"), "{key}: {t}");
            }
        }
    }

    #[test]
    fn a_disk_quota_is_not_a_full_device() {
        let q = entry("error.disk_quota").expect("an entry for a quota on this device");
        assert_eq!(q.slots, &[File, Folder]);
        for t in q.en.all() {
            assert!(t.contains("limit"), "{t}");
            assert!(!t.contains("is full"), "{t}");
        }
        for t in q.ar.all() {
            assert!(!t.contains("ممتلئة"), "{t}");
        }
        // The disk itself being full keeps its own words.
        assert!(entry("error.disk_full").unwrap().en.other.contains("is full"));
    }

    #[test]
    fn a_locked_entry_uses_the_apps_word_not_vault() {
        for key in ["error.locked", "request.locked"] {
            let ent = entry(key).unwrap();
            for t in ent.en.all() {
                assert!(!t.to_lowercase().contains("vault"), "{key}: {t}");
            }
            for t in ent.ar.all() {
                assert!(!t.contains("الخزنة"), "{key}: {t}");
            }
        }
        assert!(
            entry("error.locked")
                .unwrap()
                .en
                .other
                .contains("encrypted and locked")
        );
    }

    /// Issue #61: a refusal of a folder change names both folders in either language, and the
    /// values ride beside the words for an agent.
    #[test]
    fn a_folder_refusal_names_both_folders_in_either_language() {
        let values = Values::default().folder("/home/me/Photos").other("Camera");
        for key in ["pair.overlaps", "pair.around_view"] {
            for lang in [Lang::En, Lang::Ar] {
                let r = render(key, &values, lang, None, &[], &mut quiet());
                assert_eq!(key, r.key);
                assert!(
                    r.text.contains("/home/me/Photos") && r.text.contains("Camera"),
                    "{key} {lang:?}: {}",
                    r.text
                );
                assert_eq!(values, r.values);
            }
        }
        let ar = render("pair.overlaps", &values, Lang::Ar, None, &[], &mut quiet());
        assert!(
            ar.text.chars().any(|c| ('\u{0600}'..='\u{06FF}').contains(&c)),
            "{}",
            ar.text
        );
        // A sentence that takes no value reads whole without one.
        let r = render(
            "pair.agent_changes",
            &Values::default(),
            Lang::En,
            None,
            &[],
            &mut quiet(),
        );
        assert_eq!(Some(Fix::Review), r.fix);
        assert!(!r.text.contains('{'), "{}", r.text);
    }

    #[test]
    fn open_files_are_counted_unless_drive_has_failures_of_its_own() {
        let open = files_open_message(&["a.txt".into(), "b, c.txt".into()]);
        let run = format!("1 change(s) here, 0 received from 2 device(s). {open}");
        assert_eq!(Some(2), files_open_count(&run));
        assert_eq!(Some(2), files_open_count(&format!("Devices: {run}")));
        for drive in ["The file is too large.", "3 items couldn't sync. First: no room."] {
            assert_eq!(None, files_open_count(&format!("{drive} Devices: {run}")));
        }
        assert_eq!(None, files_open_count("0 change(s) here"));
    }

    #[test]
    fn names_that_clash_are_read_back_from_a_runs_message() {
        let names = |n: usize| (0..n).map(|i| format!("{i}.mp3")).collect::<Vec<_>>();
        let two = names_clash_message(&names(2));
        let run = format!("1 change(s) here, 0 received from 2 device(s). {two}");
        assert_eq!(Some("0.mp3, 1.mp3"), names_clash(&run).as_deref());
        let commas = names_clash_message(&["A, B, C.mp3".into(), "a, b, c.mp3".into()]);
        assert_eq!(Some("A, B, C.mp3, a, b, c.mp3"), names_clash(&commas).as_deref());
        let failed = format!("{run}{NOT_WITH}Phone: no answer");
        assert_eq!(Some("0.mp3, 1.mp3"), names_clash(&failed).as_deref());
        let seven = names_clash(&names_clash_message(&names(7))).unwrap();
        assert_eq!("0.mp3, 1.mp3, 2.mp3, 3.mp3, 4.mp3, …", seven);
        assert_eq!(None, names_clash("0 change(s) here"));
    }

    #[test]
    fn a_run_between_devices_that_found_nobody_says_why() {
        for (said, key) in [
            (crate::NO_PEER, "folder.no_device_connected"),
            (crate::DEVICE_REMOVED, "folder.device_removed"),
            (crate::DEVICE_REMOVED_ADD, "folder.device_removed_add"),
        ] {
            assert_eq!(Some(key), not_started_key(said));
            assert!(entry(key).is_some());
        }
        assert_eq!(None, not_started_key("Already syncing"));
    }

    #[test]
    fn reference_doc_is_current() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../docs/STATUS_WORDS.md");
        let want = reference_markdown();
        if std::env::var_os("WASL_BLESS").is_some() {
            std::fs::write(&path, &want).unwrap();
        }
        let have = std::fs::read_to_string(&path).unwrap_or_default();
        assert_eq!(
            have.replace("\r\n", "\n"),
            want,
            "docs/STATUS_WORDS.md is stale: WASL_BLESS=1 cargo test -p wasl-proto words"
        );
    }
}
