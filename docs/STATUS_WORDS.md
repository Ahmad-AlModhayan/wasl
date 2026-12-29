# Status and error words

Generated from `engine/crates/wasl-proto/src/words.rs`; do not edit by hand. Run
`WASL_BLESS=1 cargo test -p wasl-proto words` after changing the catalogue.

Every status and error Wasl shows is one of these entries. The key is stable: a script or an
agent acts on the key, the typed values and the fix, never on the sentence. Values in the words
are written `{name}`; the engine fills them and renders the entry in the caller's language,
falling back to English.

## `overall.synced`

- Note: Short status of the whole app when every folder is up to date.
- Values: none
- Fix: none
- English: Synced
- Arabic: تمت المزامنة

## `overall.syncing`

- Note: Short status of the whole app while any folder is syncing.
- Values: none
- Fix: none
- English: Syncing
- Arabic: تجري المزامنة

## `overall.paused`

- Note: Short status of the whole app when syncing is paused.
- Values: none
- Fix: none
- English: Paused
- Arabic: متوقف مؤقتًا

## `overall.waiting`

- Note: Short status of the whole app when folders wait (no network, a schedule, a first preview).
- Values: none
- Fix: none
- English: Waiting
- Arabic: في الانتظار

## `overall.needs_you`

- Note: Short status of the whole app when something needs the person.
- Values: none
- Fix: none
- English: Needs you
- Arabic: يحتاج إليك

## `overall.idle`

- Note: Short status of the whole app before any folder is added.
- Values: none
- Fix: none
- English: No folders yet
- Arabic: لا توجد مجلدات بعد

## `status.folders_need_you`

- Note: Badge or heading on the home screen. {count} is the number of folders that need the person.
- Values: count
- Fix: none
- English (one): {count} folder needs you
- English (other): {count} folders need you
- Arabic (zero): لا مجلدات تحتاج إليك
- Arabic (one): مجلد واحد يحتاج إليك
- Arabic (two): مجلدان يحتاجان إليك
- Arabic (few): {count} مجلدات تحتاج إليك
- Arabic (many): {count} مجلدًا يحتاج إليك
- Arabic (other): {count} مجلد يحتاج إليك

## `overall.partly_synced`

- Note: Short status of the whole app when a folder's last run moved some files and not others. Not 'synced', not 'failed'.
- Values: none
- Fix: none
- English: Partly synced
- Arabic: تمت المزامنة جزئيًا

## `status.items_need_you`

- Note: Badge or heading on the home screen. {count} is the number of needs-you items across all folders (one folder can hold several).
- Values: count
- Fix: none
- English (one): {count} thing needs you
- English (other): {count} things need you
- Arabic (zero): لا شيء يحتاج إليك
- Arabic (one): شيء واحد يحتاج إليك
- Arabic (two): شيئان يحتاجان إليك
- Arabic (few): {count} أشياء تحتاج إليك
- Arabic (many): {count} شيئًا يحتاج إليك
- Arabic (other): {count} شيء يحتاج إليك

## `folder.synced`

- Note: A folder whose last run moved everything and which has nothing waiting.
- Values: folder
- Fix: none
- English: {folder} is up to date.
- Arabic: {folder} محدَّث.

## `folder.syncing`

- Note: A folder is syncing now.
- Values: folder
- Fix: none
- English: Syncing {folder}…
- Arabic: تجري مزامنة {folder}…

## `folder.sending`

- Note: Another device is getting files of the folder from this one now. {device} is that device's name.
- Values: folder, device
- Fix: none
- English: Sending {folder} to {device}…
- Arabic: يجري إرسال {folder} إلى {device}…

## `folder.device_behind`

- Note: A folder that syncs only between devices: {device} is connected, isn't getting files now, and doesn't have the folder as it is here: it lacks files, or keeps ones deleted here until its person is asked.
- Values: folder, device
- Fix: none
- English: {folder} isn't up to date on {device} yet.
- Arabic: لم يُحدَّث {folder} على {device} بعد.

## `folder.off`

- Note: The person turned the folder off; nothing syncs.
- Values: folder
- Fix: none
- English: {folder} is turned off.
- Arabic: {folder} غير مفعّل.

## `folder.paused`

- Note: The person paused the folder; it syncs again when resumed.
- Values: folder
- Fix: none
- English: {folder} is paused.
- Arabic: {folder} متوقف مؤقتًا.

## `folder.waiting_no_network`

- Note: The device is offline, or the last run couldn't reach Google Drive. Nothing is lost; the next sync carries on.
- Values: folder
- Fix: `retry`
- English: {folder} will sync when Wasl is back online.
- Arabic: ستتم مزامنة {folder} عندما يعود وصل إلى الاتصال بالإنترنت.

## `folder.waiting_schedule`

- Note: The folder's own conditions hold the next run (Wi-Fi, charging, battery, VPN), or its first sync hasn't come round yet.
- Values: folder
- Fix: none
- English: {folder} is waiting for the right time to sync.
- Arabic: {folder} ينتظر الوقت المناسب للمزامنة.

## `folder.waiting_device`

- Note: A folder that syncs only between devices waits for a device that is offline now. {device} is that device's name.
- Values: folder, device
- Fix: none
- English: {folder} will sync when {device} is back online.
- Arabic: ستتم مزامنة {folder} عندما يعود {device} إلى الاتصال.

## `folder.cant_reach_device`

- Note: A folder that syncs only between devices has a device Wasl hasn't reached for a long time (or never). {device} is that device's name.
- Values: folder, device
- Fix: none
- English: Wasl can't reach {device}, so {folder} isn't synced there.
- Arabic: لا يستطيع وصل الوصول إلى {device}، لذلك لم تتم مزامنة {folder} هناك.

## `folder.none_at_home`

- Note: The folder's devices are to find each other on the home network only, and none is there.
- Values: folder
- Fix: none
- English: None of the devices {folder} syncs with is on your home network now.
- Arabic: لا يوجد الآن على شبكة منزلك أي من الأجهزة التي تتزامن معها {folder}.

## `folder.none_on_tailscale`

- Note: The folder's devices are to find each other over Tailscale only, and none is reached that way: Tailscale is off here or there, or the device is.
- Values: folder
- Fix: none
- English: None of the devices {folder} syncs with can be reached over Tailscale now.
- Arabic: لا يمكن الآن الوصول عبر Tailscale إلى أي من الأجهزة التي تتزامن معها {folder}.

## `folder.none_at_address`

- Note: The folder's devices are to find each other at a typed address, and nobody is reached there. `{device}` is the address.
- Values: folder, device
- Fix: none
- English: No device answers at {device}, so {folder} isn't syncing with your devices.
- Arabic: لا يستجيب أي جهاز على العنوان {device}، لذلك لا تتم مزامنة {folder} مع أجهزتك.

## `folder.asked_another_way`

- Note: Beside a folder's status on the device whose person chose how the folder's devices find each other. {device} asked for the folder another way and was refused, so this device's changes don't get there. It goes away when {device} syncs the folder again.
- Values: folder, device
- Fix: none
- English: {device} looks for {folder} another way than you chose here, so your files don't reach it. Choose the same way on both devices.
- Arabic: يبحث {device} عن {folder} بطريقة غير التي اخترتها هنا، لذلك لا تصل إليه ملفاتك. اختر الطريقة نفسها على الجهازين.

## `folder.refused_way`

- Note: Beside a folder's status on the device that was refused: the person of {device} chose another way for the folder's devices to find each other than the one this device uses. It goes away when the folder syncs again.
- Values: folder, device
- Fix: none
- English: {device} shares {folder} only the way chosen there, so its files don't reach this device. Choose the same way on both devices.
- Arabic: يشارك {device} المجلد {folder} بالطريقة المختارة عليه فقط، لذلك لا تصل ملفاته إلى هذا الجهاز. اختر الطريقة نفسها على الجهازين.

## `folder.drive_kept_by`

- Note: A line that says how a folder syncs, on a device where it syncs only with the person's other devices. {device} is the name of the one that also syncs it with Google Drive.
- Values: device
- Fix: none
- English: Syncs with your devices; Drive copy is kept by {device}
- Arabic: يتزامن مع أجهزتك، ويتولى {device} النسخة المحفوظة على Drive

## `offer.also_with_drive`

- Note: Beside a folder another device offers, before the person accepts it, on a device with no Google account. {device} is the name of the device that offers it.
- Values: device
- Fix: none
- English: {device} also syncs this folder with Google Drive. You don't need a Google account here: it can sync with your devices only.
- Arabic: يزامن {device} هذا المجلد مع Google Drive أيضًا. لا تحتاج إلى حساب Google هنا، إذ يمكن أن يتزامن المجلد مع أجهزتك فقط.

## `device.online`

- Note: Status of a device in the list of the person's devices: connected now and not syncing.
- Values: device
- Fix: none
- English: Online
- Arabic: متصل

## `device.syncing`

- Note: Status of a device in the list of the person's devices: connected now and a folder is syncing with it.
- Values: device
- Fix: none
- English: Syncing
- Arabic: تجري المزامنة

## `device.last_seen_now`

- Note: Status of a device that is offline and was connected less than a minute ago.
- Values: device
- Fix: none
- English: Last seen a moment ago
- Arabic: آخر ظهور قبل لحظات

## `device.last_seen_minutes`

- Note: Status of a device that is offline: when it was last connected, in minutes (1 to 59). {count} is the number of minutes.
- Values: device, count
- Fix: none
- English (one): Last seen {count} minute ago
- English (other): Last seen {count} minutes ago
- Arabic (zero): آخر ظهور قبل أقل من دقيقة
- Arabic (one): آخر ظهور قبل دقيقة واحدة
- Arabic (two): آخر ظهور قبل دقيقتين
- Arabic (few): آخر ظهور قبل {count} دقائق
- Arabic (many): آخر ظهور قبل {count} دقيقة
- Arabic (other): آخر ظهور قبل {count} دقيقة

## `device.last_seen_hours`

- Note: Status of a device that is offline: when it was last connected, in hours (1 to 23). {count} is the number of hours.
- Values: device, count
- Fix: none
- English (one): Last seen {count} hour ago
- English (other): Last seen {count} hours ago
- Arabic (zero): آخر ظهور قبل أقل من ساعة
- Arabic (one): آخر ظهور قبل ساعة واحدة
- Arabic (two): آخر ظهور قبل ساعتين
- Arabic (few): آخر ظهور قبل {count} ساعات
- Arabic (many): آخر ظهور قبل {count} ساعة
- Arabic (other): آخر ظهور قبل {count} ساعة

## `device.last_seen_days`

- Note: Status of a device that is offline: when it was last connected, in days (1 to 30). {count} is the number of days.
- Values: device, count
- Fix: none
- English (one): Last seen {count} day ago
- English (other): Last seen {count} days ago
- Arabic (zero): آخر ظهور قبل أقل من يوم
- Arabic (one): آخر ظهور قبل يوم واحد
- Arabic (two): آخر ظهور قبل يومين
- Arabic (few): آخر ظهور قبل {count} أيام
- Arabic (many): آخر ظهور قبل {count} يومًا
- Arabic (other): آخر ظهور قبل {count} يوم

## `device.cant_reach`

- Note: Status of a device that was never reached from here, or not for more than 30 days.
- Values: device
- Fix: none
- English: Can't reach
- Arabic: تعذّر الوصول إليه

## `device.removed_this_device`

- Note: Status of another device that said this one was removed from its devices. This device can't connect to it any more.
- Values: device
- Fix: none
- English: Removed this device
- Arabic: أزال جهازك هذا من أجهزته

## `pair.bad_code`

- Note: The person typed something that isn't an 8-character pairing code (or a scanned code). Case, spaces and dashes don't matter. Shown beside the code field.
- Values: none
- Fix: none
- English: That isn't a code for adding a device. The code is 8 letters and numbers, like K7QM-2XNP.
- Arabic: هذا ليس رمز إضافة جهاز. الرمز 8 أحرف وأرقام، مثل K7QM-2XNP.

## `pair.wrong_code`

- Note: The other device did not prove it knows the code: a typo. A mistyped code is used up, so the person makes a new one.
- Values: none
- Fix: none
- English: That code didn't match. Check the 8 characters, or make a new code on the other device and try again.
- Arabic: لم يتطابق هذا الرمز. تحقق من الأحرف الثمانية، أو أنشئ رمزًا جديدًا على الجهاز الآخر وحاول مجددًا.

## `pair.code_expired`

- Note: A pairing code works for 10 minutes. Shown on the device the code was scanned or typed on.
- Values: none
- Fix: none
- English: That code has expired. Make a new code on the other device and try again.
- Arabic: انتهت صلاحية هذا الرمز. أنشئ رمزًا جديدًا على الجهاز الآخر وحاول مجددًا.

## `pair.your_code_expired`

- Note: A pairing code works for 10 minutes. Shown on the device that showed the code.
- Values: none
- Fix: none
- English: That code has expired. Make a new code here and try again.
- Arabic: انتهت صلاحية هذا الرمز. أنشئ رمزًا جديدًا هنا وحاول مجددًا.

## `pair.this_needs_update`

- Note: Pairing was refused because this device's Wasl is too old for the other device. No name: the two have not told each other their names yet.
- Values: none
- Fix: `update_wasl`
- English: This device needs an update before you can add the other one. Update Wasl on this device.
- Arabic: يحتاج هذا الجهاز إلى تحديث قبل إضافة الجهاز الآخر. حدّث وصل على هذا الجهاز.

## `pair.other_needs_update`

- Note: Pairing was refused because the other device's Wasl is too old for this one. No name: the two have not told each other their names yet. No fix here: the update happens on the other device.
- Values: none
- Fix: none
- English: The other device needs an update before you can add it. Update Wasl on the other device.
- Arabic: يحتاج الجهاز الآخر إلى تحديث قبل إضافته. حدّث وصل على الجهاز الآخر.

## `pair.code_used`

- Note: A pairing code works once, even when the first try failed.
- Values: none
- Fix: none
- English: That code was already used. Make a new code on the other device and try again.
- Arabic: استُخدم هذا الرمز من قبل. أنشئ رمزًا جديدًا على الجهاز الآخر وحاول مجددًا.

## `pair.not_found`

- Note: The device typing the code found nobody open for pairing, or could not reach who it found.
- Values: none
- Fix: none
- English: Couldn't find a device showing that code. Check that both devices are on the same network and the code is still on its screen.
- Arabic: تعذّر العثور على جهاز يعرض هذا الرمز. تأكد أن الجهازين على الشبكة نفسها وأن الرمز لا يزال ظاهرًا على شاشته.

## `pair.device_removed`

- Note: A removed device tried to pair with its old identity. Nothing was used up on the other device. It starts clean on restart.
- Values: none
- Fix: none
- English: This device was removed from your group. Restart Wasl on it, then add it again as a new device.
- Arabic: أُزيل هذا الجهاز من مجموعتك. أعد تشغيل وصل عليه، ثم أضِفه من جديد كجهاز جديد.

## `pair.cancelled`

- Note: The person said the words don't match, cancelled, or the other device stopped pairing.
- Values: none
- Fix: none
- English: Adding the device was stopped on one of the two devices. A mistyped code stops it too. Make a new code to try again.
- Arabic: أُوقفت إضافة الجهاز على أحد الجهازين. وإدخال رمز خاطئ يوقفها أيضًا. أنشئ رمزًا جديدًا للمحاولة مجددًا.

## `pair.timed_out`

- Note: A device answered a typed code but never got as far as showing the words, or the pairing ran out of time.
- Values: none
- Fix: none
- English: No device answered in time. Check that both are on the same network and the code is still showing, then try again.
- Arabic: لم يردّ أي جهاز في الوقت المناسب. تأكد أن الجهازين على الشبكة نفسها وأن الرمز ما زال ظاهرًا، ثم حاول مرة أخرى.

## `pair.own_code`

- Note: The person scanned or typed a QR code that this very device made.
- Values: none
- Fix: none
- English: That code was made on this device. Type the code shown on the other device.
- Arabic: هذا الرمز أُنشئ على هذا الجهاز. اكتب الرمز الظاهر على الجهاز الآخر.

## `pair.other`

- Note: Catch-all for a pairing that ended for a reason the catalogue doesn't name (the other device went quiet, the network broke).
- Values: none
- Fix: none
- English: The device couldn't be added. Make a new code and try again.
- Arabic: تعذّرت إضافة الجهاز. أنشئ رمزًا جديدًا وحاول مجددًا.

## `device.port_taken`

- Note: Beside the port in advanced device settings: the port this device listens on was in use when Wasl started. Devices still find each other; only a firewall rule or an address typed with the usual port may not reach this one.
- Values: none
- Fix: none
- English: Another app is using Wasl's port, so Wasl is using a different one until it starts again.
- Arabic: يستخدم تطبيق آخر منفذ وصل، لذلك يستخدم وصل منفذًا آخر حتى يبدأ من جديد.

## `device.this_needs_update`

- Note: A connection to another device was refused because this device's Wasl is too old for it. {device} is the other device's name, or its ID when this device has no name for it.
- Values: device
- Fix: `update_wasl`
- English: This device needs an update to sync with {device}. Update Wasl on this device.
- Arabic: يحتاج هذا الجهاز إلى تحديث للمزامنة مع {device}. حدّث وصل على هذا الجهاز.

## `device.peer_needs_update`

- Note: A connection to another device was refused because that device's Wasl is too old for this one. {device} is its name, or its ID when this device has no name for it. No fix here: the update happens on the other device.
- Values: device
- Fix: none
- English: {device} needs an update to sync with this device. Update Wasl on {device}.
- Arabic: يحتاج {device} إلى تحديث للمزامنة مع هذا الجهاز. حدّث وصل على {device}.

## `device.this_was_reset`

- Note: A connection to a device this one was paired with was refused because this device has a new key since (its key was cleared, or Wasl was installed again on its old data). The other device still lists the old one.
- Values: none
- Fix: none
- English: This device was reset. Add it to your devices again.
- Arabic: أُعيد ضبط هذا الجهاز. أضِفه إلى أجهزتك من جديد.

## `device.peer_was_reset`

- Note: A connection to one of the person's devices was refused because a device with another key answered at an address saved for {device}. {device} is the old entry's name; the app offers to remove that entry and asks first.
- Values: device
- Fix: none
- English: {device} was reset. Add it again.
- Arabic: أُعيد ضبط {device}. أضِفه من جديد.

## `folder.needs_you`

- Note: Heading of a folder that has needs-you items; each item has its own entry.
- Values: folder
- Fix: none
- English: {folder} needs you.
- Arabic: {folder} يحتاج إليك.

## `folder.first_preview`

- Note: A new folder waits for the person to start it from the first preview. Nothing moves until then.
- Values: folder
- Fix: `review`
- English: Look over what Wasl will do in {folder}, then start syncing.
- Arabic: راجع ما سيفعله وصل في {folder} ثم ابدأ المزامنة.

## `folder.drive_first_preview`

- Note: Google Drive was added to a folder that syncs with devices. The devices go on; only the Drive side waits for the person to start it from the first preview.
- Values: folder
- Fix: `review`
- English: Look over what Wasl will do between {folder} and Google Drive, then start syncing with it. Your devices don't wait for this.
- Arabic: راجع ما سيفعله وصل بين {folder} وGoogle Drive ثم ابدأ المزامنة معه. أجهزتك لا تنتظر ذلك.

## `folder.drive_starts_next`

- Note: The person started the Google Drive side of a folder that also syncs with devices. It begins now, or as soon as the run with the devices ends.
- Values: folder
- Fix: none
- English: {folder} is starting with Google Drive. If your devices are syncing it now, Drive comes right after them.
- Arabic: يبدأ {folder} المزامنة مع Google Drive. إن كانت أجهزتك تزامنه الآن فسيأتي دور Drive بعدها مباشرة.

## `folder.needs_approval`

- Note: A safety guard (many deletions, for example) stopped the run and waits for the person's yes.
- Values: folder
- Fix: `review`
- English: Wasl stopped {folder} to check with you before a large change.
- Arabic: أوقف وصل {folder} ليسألك قبل إجراء تغيير كبير.

## `folder.conflicts`

- Note: Open conflicts wait for the person. {count} is the number of files.
- Values: folder, count
- Fix: `review`
- English (one): {count} file in {folder} was changed in two places and needs your choice.
- English (other): {count} files in {folder} were changed in two places and need your choice.
- Arabic (zero): لا ملفات في {folder} تحتاج إلى اختيارك.
- Arabic (one): ملف واحد في {folder} تغيّر في مكانين ويحتاج إلى اختيارك.
- Arabic (two): ملفان في {folder} تغيّرا في مكانين ويحتاجان إلى اختيارك.
- Arabic (few): {count} ملفات في {folder} تغيّرت في مكانين وتحتاج إلى اختيارك.
- Arabic (many): {count} ملفًا في {folder} تغيّرت في مكانين وتحتاج إلى اختيارك.
- Arabic (other): {count} ملف في {folder} تغيّرت في مكانين وتحتاج إلى اختيارك.

## `run.kept_both`

- Note: A line in a run's log, for a folder that syncs between the person's devices. {file} is the file's name; the word conflict is part of the second file's name and stays in English.
- Values: file
- Fix: none
- English: {file} was changed on two devices, so Wasl kept both versions. One of them has "conflict" in its name.
- Arabic: تغيّر {file} على جهازين، فاحتفظ وصل بالنسختين. في اسم إحداهما كلمة «conflict».

## `run.partial`

- Note: Shown after a run that finished with some items failing. {count} is how many items failed; Details has the first cause.
- Values: folder, count
- Fix: `retry`
- English (one): {count} item in {folder} didn't sync. Wasl will try again at the next sync.
- English (other): {count} items in {folder} didn't sync. Wasl will try again at the next sync.
- Arabic (zero): لا عناصر في {folder} لم تتم مزامنتها. سيحاول وصل مجددًا في المزامنة التالية.
- Arabic (one): عنصر واحد في {folder} لم تتم مزامنته. سيحاول وصل مجددًا في المزامنة التالية.
- Arabic (two): عنصران في {folder} لم تتم مزامنتهما. سيحاول وصل مجددًا في المزامنة التالية.
- Arabic (few): {count} عناصر في {folder} لم تتم مزامنتها. سيحاول وصل مجددًا في المزامنة التالية.
- Arabic (many): {count} عنصرًا في {folder} لم تتم مزامنتها. سيحاول وصل مجددًا في المزامنة التالية.
- Arabic (other): {count} عنصر في {folder} لم تتم مزامنتها. سيحاول وصل مجددًا في المزامنة التالية.

## `run.partial_some`

- Note: Shown after a run that finished with some items failing when the message doesn't say how many (one failing item, or an older engine). Details has the first cause.
- Values: folder
- Fix: `retry`
- English: Wasl couldn't sync everything in {folder}. It will try again at the next sync.
- Arabic: تعذّر على وصل مزامنة كل شيء في {folder}. سيحاول مجددًا في المزامنة التالية.

## `run.file_open`

- Note: Shown after a sync between devices that left files a program on this device has open. {count} is how many; Details names them. The rest of the folder synced.
- Values: folder, count
- Fix: `retry`
- English (one): {count} file in {folder} is open in another program on this device, so it can't sync yet. Wasl keeps trying. Close it to let it sync.
- English (other): {count} files in {folder} are open in another program on this device, so they can't sync yet. Wasl keeps trying. Close them to let them sync.
- Arabic (zero): لا ملفات في {folder} مفتوحة في برنامج آخر على هذا الجهاز.
- Arabic (one): ملف واحد في {folder} مفتوح في برنامج آخر على هذا الجهاز، لذلك لا تمكن مزامنته بعد. يواصل وصل المحاولة. أغلقه لتتم مزامنته.
- Arabic (two): ملفان في {folder} مفتوحان في برنامج آخر على هذا الجهاز، لذلك لا تمكن مزامنتهما بعد. يواصل وصل المحاولة. أغلقهما لتتم مزامنتهما.
- Arabic (few): {count} ملفات في {folder} مفتوحة في برنامج آخر على هذا الجهاز، لذلك لا تمكن مزامنتها بعد. يواصل وصل المحاولة. أغلقها لتتم مزامنتها.
- Arabic (many): {count} ملفًا في {folder} مفتوحة في برنامج آخر على هذا الجهاز، لذلك لا تمكن مزامنتها بعد. يواصل وصل المحاولة. أغلقها لتتم مزامنتها.
- Arabic (other): {count} ملف في {folder} مفتوحة في برنامج آخر على هذا الجهاز، لذلك لا تمكن مزامنتها بعد. يواصل وصل المحاولة. أغلقها لتتم مزامنتها.

## `folder.names_clash`

- Note: The headline and needs-you item of a folder synced between devices that has the same name twice, spelled in two ways (`Song.mp3` and `song.mp3`). {file} is up to five of the names, separated by commas. Trying again doesn't help; a new name does.
- Values: folder, file
- Fix: `open_to_rename`
- English: These names in {folder} clash: {file}. Your devices can't tell them apart, so they don't sync until you rename one.
- Arabic: هذه الأسماء في {folder} متعارضة: {file}. لا تميّز أجهزتك بينها، لذلك لن تتم مزامنتها حتى تغيّر أحدها.

## `run.name_clash`

- Note: A line in the report of a sync between devices, one for each name of a clash (`folder.names_clash`).
- Values: file
- Fix: `open_to_rename`
- English: {file} wasn't synced, because another item in its folder has the same name in another spelling. Rename one of the two.
- Arabic: لم تتم مزامنة {file}، لأن عنصرًا آخر في مجلده يحمل الاسم نفسه بكتابة مختلفة. غيّر أحد الاسمين.

## `folder.device_removed`

- Note: The headline and needs-you item of a folder on a device that another one of the group says was removed. The restart gives the device a new identity, which it needs to be added again.
- Values: folder
- Fix: none
- English: This device was removed from your devices, so {folder} no longer syncs with them. Restart Wasl here, then add this device again.
- Arabic: أُزيل هذا الجهاز من أجهزتك، لذلك لم تعد {folder} تتزامن معها. أعد تشغيل وصل هنا، ثم أضِف هذا الجهاز من جديد.

## `folder.device_removed_add`

- Note: `folder.device_removed` once Wasl has been restarted on the removed device.
- Values: folder
- Fix: none
- English: This device was removed from your devices, so {folder} no longer syncs with them. Add this device again to go on.
- Arabic: أُزيل هذا الجهاز من أجهزتك، لذلك لم تعد {folder} تتزامن معها. أضِف هذا الجهاز من جديد للمتابعة.

## `folder.no_device_connected`

- Note: Why a sync asked for by hand did nothing: the folder syncs with devices only, and none that has it is connected.
- Values: folder
- Fix: none
- English: None of the devices {folder} syncs with is connected now.
- Arabic: لا يوجد الآن أي جهاز متصل من الأجهزة التي تتزامن معها {folder}.

## `folder.no_other_device`

- Note: A folder that syncs only between devices, when none of the others has it: it was never shared, or the device that had it was removed.
- Values: folder
- Fix: none
- English: None of your other devices syncs {folder}. Add a device, or choose one for this folder.
- Arabic: لا يوجد جهاز آخر يزامن {folder}. أضِف جهازًا، أو اختر جهازًا لهذا المجلد.

## `folder.not_there`

- Note: A folder that syncs only between devices, when none of those it is shared with syncs it: it was offered and not added there yet, removed or turned off there, or kept there to other devices. {device} is one of them.
- Values: folder, device
- Fix: none
- English: {device} doesn't sync {folder} with this device. Open Wasl there to add the folder, or to choose this device for it.
- Arabic: {device} لا يزامن {folder} مع هذا الجهاز. افتح وصل هناك لإضافة المجلد، أو لاختيار هذا الجهاز له.

## `folder.start_there`

- Note: A folder that syncs only between devices, when every other device that has it still waits for its first preview to be started. {device} is one of them.
- Values: folder, device
- Fix: none
- English: {device} hasn't started syncing {folder} yet. Open Wasl there and start it.
- Arabic: لم يبدأ {device} مزامنة {folder} بعد. افتح وصل هناك وابدأها.

## `folder.held_there`

- Note: A folder that syncs only between devices, when a connected device sends nothing of it because the conditions set there (Wi-Fi, charging, battery, VPN) don't hold now. {device} is that device's name.
- Values: folder, device
- Fix: none
- English: {folder} will sync when its conditions on {device} are met, such as Wi-Fi or charging.
- Arabic: ستتم مزامنة {folder} عندما تتحقق شروطه على {device}، مثل Wi-Fi أو الشحن.

## `folder.device_retry`

- Note: A sync between devices was broken off by the connection or by the other device, and Wasl tries again by itself. Details names the device.
- Values: folder
- Fix: `retry`
- English: Wasl couldn't finish syncing {folder} with another device. It will try again soon.
- Arabic: لم يتمكن وصل من إكمال مزامنة {folder} مع جهاز آخر. سيحاول مجددًا قريبًا.

## `folder.device_gave_up`

- Note: Several syncs in a row between devices were broken off, so the folder needs the person. Details names the device.
- Values: folder
- Fix: `retry`
- English: Wasl still can't finish syncing {folder} with another device. Check that Wasl is open and connected on both, then try again.
- Arabic: ما زال وصل لا يستطيع إكمال مزامنة {folder} مع جهاز آخر. تأكد من أن وصل مفتوح ومتصل على الجهازين، ثم حاول مجددًا.

## `error.auth`

- Note: Shown on a folder or in a notification when Google no longer accepts the saved sign-in.
- Values: folder
- Fix: `sign_in_again`
- English: Your Google sign-in has ended, so {folder} can't sync.
- Arabic: انتهى تسجيل دخولك إلى Google، لذلك لا يمكن مزامنة {folder}.

## `error.permission`

- Note: The folder or the account refused Wasl access; the run stops (a fatal error). {folder} is the synced folder.
- Values: folder
- Fix: `grant_access_again`
- English: Wasl isn't allowed to use {folder} any more, so it stopped syncing there.
- Arabic: لم يعد وصل مسموحًا له باستخدام {folder}، لذلك توقفت المزامنة هناك.

## `error.quota`

- Note: The person's Drive storage is full (not this device's disk).
- Values: folder
- Fix: `open_drive_storage`
- English: Google Drive is full, so {folder} can't send more files.
- Arabic: مساحة Google Drive ممتلئة، لذلك لا يستطيع {folder} رفع المزيد من الملفات.

## `error.not_found`

- Note: Something the run needed (a Drive folder, an upload) is gone. Not one vanished file: that is error.file_gone.
- Values: folder
- Fix: `retry`
- English: Wasl couldn't find something it needed for {folder}.
- Arabic: تعذّر على وصل العثور على شيء يحتاجه لـ {folder}.

## `error.locked`

- Note: A vault folder whose keys this device doesn't hold (locked, or its keys unusable). Not a file held open by another program.
- Values: folder
- Fix: `unlock_vault`
- English: Wasl can't sync {folder}: it is encrypted and locked on this device. Unlock it, then try again.
- Arabic: لا يستطيع وصل مزامنة {folder}: فهو مشفّر ومقفل على هذا الجهاز. افتح قفله ثم حاول مجددًا.

## `error.network`

- Note: A run ended because Google Drive couldn't be reached. The only promise made is the next sync.
- Values: none
- Fix: `retry`
- English: Wasl can't reach Google Drive right now. It will try again at the next sync.
- Arabic: لا يستطيع وصل الوصول إلى Google Drive الآن. سيحاول مجددًا في المزامنة التالية.

## `error.rate_limit`

- Note: Google answered with 'too many requests'.
- Values: none
- Fix: `retry`
- English: Google Drive asked Wasl to slow down. It will try again in a moment.
- Arabic: طلب Google Drive من وصل أن يبطئ. سيحاول مجددًا بعد قليل.

## `error.server`

- Note: Google answered with a server error.
- Values: none
- Fix: `retry`
- English: Google Drive had a problem on its side. Wasl will try again at the next sync.
- Arabic: واجه Google Drive مشكلة من جانبه. سيحاول وصل مجددًا في المزامنة التالية.

## `error.io`

- Note: A local file operation failed for a reason Wasl can't name more exactly.
- Values: folder
- Fix: `open_folder`
- English: Wasl couldn't read or write a file in {folder}. It will try again at the next sync.
- Arabic: تعذّر على وصل قراءة ملف في {folder} أو الكتابة فيه. سيحاول مجددًا في المزامنة التالية.

## `error.integrity`

- Note: A downloaded or received file failed its check.
- Values: folder
- Fix: `retry`
- English: A file in {folder} didn't arrive intact, so Wasl didn't keep it. It will be tried again.
- Arabic: لم يصل ملف في {folder} سليمًا، لذلك لم يحتفظ به وصل. ستتم محاولته مجددًا.

## `request.not_found`

- Note: The engine has no folder, device, file or vault by that name. Details carries the engine's own message.
- Values: none
- Fix: none
- English: Wasl couldn't find what you asked for.
- Arabic: تعذّر على وصل العثور على ما طلبته.

## `request.auth`

- Note: A request needed a Google sign-in the engine doesn't have. Details carries the engine's own message.
- Values: none
- Fix: `sign_in_again`
- English: Wasl isn't signed in to that Google account, or the sign-in has ended.
- Arabic: وصل غير مسجّل الدخول إلى حساب Google هذا، أو انتهى تسجيل الدخول.

## `request.network`

- Note: A request needed Google Drive and the network failed. Details carries the engine's own message.
- Values: none
- Fix: `retry`
- English: Wasl couldn't reach Google Drive for that. Check the connection and try again.
- Arabic: تعذّر على وصل الوصول إلى Google Drive لتنفيذ ذلك. تحقق من الاتصال وحاول مجددًا.

## `request.other`

- Note: Catch-all for a request failure the catalogue can't name; each one is logged. Details carries the engine's own message.
- Values: none
- Fix: `retry`
- English: Something went wrong with that request.
- Arabic: حدث خطأ أثناء تنفيذ هذا الطلب.

## `request.permission`

- Note: The engine refused a request the person isn't allowed to make. Details carries the engine's own message.
- Values: none
- Fix: none
- English: Wasl isn't allowed to do that.
- Arabic: لا يملك وصل الإذن لتنفيذ ذلك.

## `request.locked`

- Note: A vault, or a view of one, is locked on this device so the engine can't do the request. Details carries the engine's message.
- Values: none
- Fix: `unlock_vault`
- English: That is locked on this device. Unlock it, then try again.
- Arabic: هذا مقفل على هذا الجهاز. افتح قفله ثم حاول مجددًا.

## `error.file_gone`

- Note: A file was deleted or moved between Wasl listing it and reading it. Not a problem; the next sync is clean. The engine records it as a FILE_GONE run event ([`event_key`]); {file} is the file's name, not its path.
- Values: file
- Fix: `retry`
- English: {file} was gone before Wasl could sync it, so it was skipped.
- Arabic: اختفى {file} قبل أن يتمكن وصل من مزامنته، لذلك تم تخطيه.

## `error.disk_full`

- Note: The disk or phone storage on THIS device is full (contrast error.quota: the person's Drive is full).
- Values: file, folder
- Fix: `open_storage_settings`
- English: This device's storage is full, so Wasl couldn't save {file} in {folder}.
- Arabic: مساحة التخزين في هذا الجهاز ممتلئة، لذلك تعذّر على وصل حفظ {file} في {folder}.

## `error.disk_quota`

- Note: A per-user disk quota on THIS device is used up (EDQUOT), though the disk itself may have room. Not error.disk_full (the device is full) and not error.quota (the person's Drive is full).
- Values: file, folder
- Fix: none
- English: The storage limit set for you on this device is reached, so Wasl couldn't save {file} in {folder}. Free some space, or ask whoever set the limit.
- Arabic: تم بلوغ حدّ التخزين المحدد لك على هذا الجهاز، لذلك تعذّر على وصل حفظ {file} في {folder}. حرّر بعض المساحة أو اطلب من الجهة التي حدّدت الحدّ رفعه.

## `error.name_refused`

- Note: The file name is too long, has a character or a reserved name that one side refuses. Wasl never renames it.
- Values: file
- Fix: `open_to_rename`
- English: Drive or this device won't accept the name of {file}, so it was skipped.
- Arabic: لا يقبل Drive أو هذا الجهاز اسم {file}، لذلك تم تخطيه.

## `error.folder_missing`

- Note: The synced folder itself is gone from THIS device (a card taken out, the folder deleted or moved), so the run stopped. Not one vanished file (error.file_gone) and not a refused permission (error.permission). Nothing was deleted on Drive.
- Values: folder
- Fix: `open_folder`
- English: {folder} can't be found on this device. If it is on a memory card or an external drive, reconnect it; otherwise choose the folder again.
- Arabic: تعذّر العثور على {folder} في هذا الجهاز. إن كان على بطاقة ذاكرة أو قرص خارجي فأعد توصيله، وإلا فاختر المجلد من جديد.

## `error.sign_in_unreadable`

- Note: No usable sign-in is saved on this device: it was never saved here, or the system's keychain no longer gives it up. Contrast error.auth: Google no longer accepts a sign-in Wasl can read.
- Values: folder
- Fix: `sign_in_again`
- English: Wasl has no usable Google sign-in saved on this device, so {folder} can't sync. Sign in again.
- Arabic: ليس لدى وصل تسجيل دخول صالح إلى Google محفوظ على هذا الجهاز، لذلك لا يمكن مزامنة {folder}. سجّل الدخول مجددًا.

## `account.sign_in_ended`

- Note: A row of the account list, or a problem listed without a folder: the account's session ended on Google's side. The account's email is shown beside these words, not inside them.
- Values: none
- Fix: `sign_in_again`
- English: Google no longer accepts this account's sign-in. Sign in again.
- Arabic: لم تعد Google تقبل تسجيل الدخول لهذا الحساب. سجّل الدخول مجددًا.

## `account.sign_in_unreadable`

- Note: A row of the account list, or a problem listed without a folder: no usable sign-in is saved on this device (never saved here, or the keychain no longer gives it up). The account's email is shown beside these words, not inside them.
- Values: none
- Fix: `sign_in_again`
- English: Wasl has no usable sign-in saved for this account on this device. Sign in again.
- Arabic: ليس لدى وصل تسجيل دخول صالح محفوظ لهذا الحساب على هذا الجهاز. سجّل الدخول مجددًا.

## `error.invalid`

- Note: Shown for a request the engine refused; Details carries the engine's own message.
- Values: none
- Fix: none
- English: Wasl couldn't do that: the request wasn't valid.
- Arabic: تعذّر على وصل تنفيذ ذلك: الطلب غير صالح.

## `error.busy`

- Note: The folder is in the middle of a sync or another change.
- Values: none
- Fix: `retry`
- English: Wasl is busy with that folder right now. Try again in a moment.
- Arabic: وصل مشغول بهذا المجلد الآن. حاول مجددًا بعد قليل.

## `error.unsupported`

- Note: The engine doesn't support the request (usually an older engine).
- Values: none
- Fix: `update_wasl`
- English: This version of Wasl can't do that yet.
- Arabic: هذا الإصدار من وصل لا يستطيع تنفيذ ذلك بعد.

## `error.unknown`

- Note: Fallback for any error the catalogue doesn't know. Always has Details; each unknown error is logged.
- Values: folder
- Fix: `retry`
- English: Something went wrong syncing {folder}. Wasl will try again at the next sync.
- Arabic: حدث خطأ أثناء مزامنة {folder}. سيحاول وصل مجددًا في المزامنة التالية.

## `pair.invalid_id`

- Note: Refusing to save a folder whose ID isn't one plain name. People never type an ID; scripts and agents do.
- Values: none
- Fix: none
- English: A folder's ID must be one plain name, with no slashes or colons. Choose another ID.
- Arabic: يجب أن يكون معرّف المجلد اسمًا واحدًا بسيطًا، دون شرطات مائلة أو نقطتين رأسيتين. اختر معرّفًا آخر.

## `pair.no_folder`

- Note: Refusing to save a folder when none was chosen on this device (empty, or not a full path).
- Values: none
- Fix: none
- English: Wasl needs the folder on this device to sync. Choose it by its full path.
- Arabic: يحتاج وصل إلى المجلد على هذا الجهاز ليزامنه. اختره بمساره الكامل.

## `pair.no_drive_folder`

- Note: Refusing to save a folder that syncs with Drive but has no account or no Drive folder.
- Values: none
- Fix: none
- English: This folder needs a Google account and a Drive folder to sync with. Choose both.
- Arabic: يحتاج هذا المجلد إلى حساب Google ومجلد على Drive ليزامن معهما. اختر الاثنين.

## `pair.own_data`

- Note: Refusing a folder in or around Wasl's own data (its database, key files, staged files). `{folder}` is the folder the person chose.
- Values: folder
- Fix: none
- English: {folder} is in or around where Wasl keeps its own data. Syncing it could upload that data or overwrite it. Choose another folder.
- Arabic: {folder} داخل المكان الذي يحفظ فيه وصل بياناته أو حوله. مزامنته قد ترفع تلك البيانات أو تكتب فوقها. اختر مجلدًا آخر.

## `pair.around_view`

- Note: Refusing a folder in or around a view's folder (views are read-only). `{folder}` is the folder the person chose; `{other}` is the view's name.
- Values: folder, other
- Fix: none
- English: {folder} is in or around {other}, a read-only view. Choose another folder.
- Arabic: {folder} داخل {other} أو حوله، وهو مجلد للقراءة فقط. اختر مجلدًا آخر.

## `pair.overlaps`

- Note: Refusing a folder that overlaps another synced folder. `{folder}` is the folder the person chose; `{other}` is the other pair's name.
- Values: folder, other
- Fix: none
- English: {folder} is the same as, inside or around the folder Wasl already syncs as {other}. Two synced folders on the same files can undo each other's changes. Choose another folder.
- Arabic: {folder} هو نفسه المجلد الذي يزامنه وصل باسم {other} أو داخله أو حوله. قد يتعارض مجلدان متزامنان على الملفات نفسها فيلغي أحدهما عمل الآخر. اختر مجلدًا آخر.

## `pair.syncing`

- Note: Refusing to point a folder at other files (another device folder, Drive folder or vault) while it syncs. `{folder}` is the pair's name. The words say "folders" because the change is to its device folder or its Drive folder.
- Values: folder
- Fix: none
- English: {folder} is syncing right now. Let it finish or stop it, then change its folders.
- Arabic: {folder} قيد المزامنة الآن. دعها تنتهِ أو أوقفها، ثم غيّر مجلداتها.

## `pair.bad_rule`

- Note: Saving a folder with an ordered ignore rule that isn't valid. `{other}` is the rule.
- Values: other
- Fix: none
- English: Wasl can't read the rule {other}. Correct it or delete it.
- Arabic: لا يستطيع وصل قراءة القاعدة {other}. صححها أو احذفها.

## `pair.agent_changes`

- Note: Refusing to remove a folder, or point it at other files, while an agent's changes on it wait. Review is where the person accepts or reverts them.
- Values: none
- Fix: `review`
- English: This folder has an agent's changes waiting for your review. Accept or revert them in the Wasl app first.
- Arabic: لدى هذا المجلد تغييرات من وكيل بانتظار مراجعتك. اقبلها أو تراجع عنها في تطبيق وصل أولًا.

## `pair.has_drive`

- Note: Refusing to add Google Drive to a folder that already syncs with it. `{folder}` is the synced folder's name.
- Values: folder
- Fix: none
- English: {folder} already syncs with Google Drive.
- Arabic: {folder} يتزامن مع Google Drive بالفعل.

## `pair.drive_syncing`

- Note: Refusing to add Google Drive to a folder while it syncs. `{folder}` is the synced folder's name.
- Values: folder
- Fix: none
- English: {folder} is syncing right now. Let it finish or stop it, then add Google Drive.
- Arabic: {folder} قيد المزامنة الآن. دعه ينتهِ أو أوقفه، ثم أضف Google Drive.

## `pair.drive_agent_changes`

- Note: Refusing to add Google Drive to a folder while an agent's changes on it wait. Review is where the person accepts or reverts them.
- Values: folder
- Fix: `review`
- English: {folder} has an agent's changes waiting for your review. Accept or revert them, then add Google Drive.
- Arabic: في {folder} تغييرات من وكيل بانتظار مراجعتك. اقبلها أو تراجع عنها، ثم أضف Google Drive.

## `pair.drive_signed_out`

- Note: Refusing to add Google Drive to a folder when the chosen account isn't signed in, or its sign-in has ended.
- Values: folder
- Fix: `sign_in_again`
- English: Wasl isn't signed in to this Google account. Sign in, then add Google Drive to {folder}.
- Arabic: لم يُسجَّل دخول وصل إلى حساب Google هذا. سجّل الدخول، ثم أضف Google Drive إلى {folder}.

## `pair.drive_no_access`

- Note: Refusing to add Google Drive to a folder when the account can't open the chosen Drive folder: gone, in the bin, not shared with it, or access to Drive wasn't given.
- Values: none
- Fix: none
- English: This Google account can't open the Drive folder you chose. It may be deleted or not shared with this account. Choose another Drive folder.
- Arabic: لا يستطيع حساب Google هذا فتح مجلد Drive الذي اخترته. ربما حُذف أو لم يُشارَك مع هذا الحساب. اختر مجلدًا آخر على Drive.

## `pair.drive_overlaps`

- Note: Refusing a Drive folder that another synced folder on this device uses. `{folder}` is the chosen Drive folder; `{other}` is the other synced folder's name.
- Values: folder, other
- Fix: none
- English: {folder} on Drive is the same as, inside or around the Drive folder Wasl already syncs as {other}. Choose another Drive folder.
- Arabic: المجلد {folder} على Drive هو نفسه مجلد Drive الذي يزامنه وصل باسم {other} أو داخله أو حوله. اختر مجلدًا آخر على Drive.

## `pair.offer_synced`

- Note: Refusing to accept an offer of a folder a pair here already syncs. `{folder}` is that pair's name.
- Values: folder
- Fix: none
- English: {folder} already syncs the offered folder on this device. Open it to change how it syncs.
- Arabic: {folder} يزامن المجلد المعروض على هذا الجهاز بالفعل. افتحه لتغيير طريقة مزامنته.

## `pair.offer_syncing`

- Note: Refusing to accept an offer onto a folder while it syncs. `{folder}` is the pair's name.
- Values: folder
- Fix: none
- English: {folder} is syncing right now. Let it finish or stop it, then accept the offer again.
- Arabic: {folder} قيد المزامنة الآن. دعها تنتهِ أو أوقفها، ثم اقبل العرض من جديد.

## `daemon.not_running`

- Note: The command line couldn't find the background program. The command stays in English.
- Values: none
- Fix: none
- English: Wasl isn't running. Start it with: wasl daemon start
- Arabic: وصل لا يعمل. شغّله بالأمر: wasl daemon start

## `daemon.untrusted`

- Note: Whatever answers on Wasl's local address didn't prove it is this user's Wasl.
- Values: none
- Fix: none
- English: The program answering is not this user's Wasl.
- Arabic: البرنامج الذي يجيب ليس وصل الخاص بهذا المستخدم.

## `daemon.client_needs_update`

- Note: The command line or app speaks only older protocol versions than the background program. Details says which side is behind.
- Values: none
- Fix: `update_wasl`
- English: This Wasl is older than the one running in the background, so they can't talk to each other. Update Wasl.
- Arabic: هذا الإصدار من وصل أقدم من الذي يعمل في الخلفية، لذلك لا يستطيعان التخاطب. حدّث وصل.

## `daemon.daemon_needs_update`

- Note: The background program speaks only older protocol versions than the command line or app. Details says which side is behind.
- Values: none
- Fix: `update_wasl`
- English: The Wasl running in the background is older than this one, so they can't talk to each other. Update Wasl and start it again.
- Arabic: وصل العامل في الخلفية أقدم من هذا الإصدار، لذلك لا يستطيعان التخاطب. حدّث وصل وأعد تشغيله.

## `daemon.connection_lost`

- Note: The link to the background program broke in the middle of a request.
- Values: none
- Fix: `retry`
- English: Lost the connection to Wasl. Try again.
- Arabic: انقطع الاتصال بوصل. حاول مجددًا.

## `refused.path_not_full`

- Note: A command was given a relative path.
- Values: file
- Fix: none
- English: {file} is not a full path. Give the whole path, starting from the drive or the root.
- Arabic: {file} ليس مسارًا كاملًا. اكتب المسار كله بدءًا من القرص أو الجذر.

## `refused.path_not_synced`

- Note: A command about a file that is outside every synced folder.
- Values: file
- Fix: none
- English: {file} is not in a folder Wasl syncs.
- Arabic: {file} ليس في مجلد يزامنه وصل.

## `refused.stop_changed`

- Note: An answer to a question about deletions that is another question by now. Nothing was approved or restored.
- Values: none
- Fix: none
- English: This changed while you were looking. Look again.
- Arabic: تغيّر هذا وأنت تنظر إليه. انظر مرة أخرى.

## `refused.devices_off`

- Note: A device command while device sync is off.
- Values: none
- Fix: none
- English: Device sync is off on this computer.
- Arabic: المزامنة بين الأجهزة متوقفة على هذا الحاسوب.

## `refused.device_name_empty`

- Note: Naming this computer or phone with nothing in the name.
- Values: none
- Fix: none
- English: Type a name for this device.
- Arabic: اكتب اسمًا لهذا الجهاز.

## `refused.device_name_long`

- Note: Naming this computer or phone with more than a device name can hold.
- Values: none
- Fix: none
- English: That name is too long. Type a shorter one.
- Arabic: هذا الاسم طويل. اكتب اسمًا أقصر.

## `syncthing.bad_pattern`

- Note: A line of `.stignore` that isn't a valid pattern.
- Values: none
- Fix: none
- English: Syncthing can't read this rule either, so it wasn't carried over. Correct it or delete it.
- Arabic: لا يستطيع Syncthing قراءة هذه القاعدة أيضًا، لذا لم تُنقل. صححها أو احذفها.

## `syncthing.include_missing`

- Note: `#include` in `.stignore` of a file that isn't there.
- Values: none
- Fix: none
- English: The file this line includes isn't in the folder, so its rules weren't carried over.
- Arabic: الملف الذي يضمّه هذا السطر ليس في المجلد، لذا لم تُنقل قواعده.

## `syncthing.include_outside`

- Note: `#include` in `.stignore` of a file outside the synced folder.
- Values: none
- Fix: none
- English: This line includes a file outside the folder. Copy its rules into .stignore to carry them over.
- Arabic: يضمّ هذا السطر ملفًا خارج المجلد. انسخ قواعده إلى .stignore حتى تُنقل.

## `syncthing.include_twice`

- Note: `#include` in `.stignore` of a file a second time.
- Values: none
- Fix: none
- English: This file is already included, so its rules were carried over once.
- Arabic: هذا الملف مضموم من قبل، لذا نُقلت قواعده مرة واحدة.

## `syncthing.unreadable`

- Note: `.stignore`, or a file it includes, that is too large, isn't text or is a link.
- Values: none
- Fix: none
- English: Wasl can't read this file, so its rules weren't carried over.
- Arabic: لا يستطيع وصل قراءة هذا الملف، لذا لم تُنقل قواعده.

## `syncthing.bad_escape`

- Note: An `#escape=` line in `.stignore` that Syncthing refuses.
- Values: none
- Fix: none
- English: This line doesn't name one escape character at the top of the file, so it was left out.
- Arabic: لا يحدد هذا السطر رمز إفلات واحدًا في أول الملف، لذا تُرك.

## `syncthing.too_many`

- Note: A line of `.stignore` past the most rules a folder can hold.
- Values: none
- Fix: none
- English: This folder has more rules than Wasl can carry over, so this one was left out.
- Arabic: في هذا المجلد قواعد أكثر مما يستطيع وصل نقله، لذا تُركت هذه القاعدة.

## `syncthing.keeps_ignored`

- Note: A `(?d)` rule in `.stignore`: carried over without the permission to delete.
- Values: none
- Fix: none
- English: This rule was carried over. Wasl doesn't delete ignored files, so a deleted folder that still holds some stays.
- Arabic: نُقلت هذه القاعدة. لا يحذف وصل الملفات المتجاهَلة، لذا يبقى المجلد المحذوف الذي ما زال يحتوي على بعضها.

## `refused.bad_share_code`

- Note: Joining a folder with a code that cannot be read.
- Values: none
- Fix: none
- English: That is not a share code. Copy the whole code and try again.
- Arabic: هذا ليس رمز مشاركة. انسخ الرمز كاملًا ثم أعد المحاولة.

## `refused.share_code_damaged`

- Note: The stored code of a shared folder cannot be read.
- Values: none
- Fix: none
- English: This folder's share code is damaged. Stop sharing it and share it again.
- Arabic: رمز مشاركة هذا المجلد تالف. أوقف مشاركته ثم شاركه من جديد.

## `refused.bin_changed`

- Note: Emptying the bin was asked for with the number of items shown, and the bin holds another number now. {count} is what it holds now.
- Values: count
- Fix: none
- English (one): The bin changed since you looked: it now holds {count} item. Nothing was deleted. Look again, then empty it.
- English (other): The bin changed since you looked: it now holds {count} items. Nothing was deleted. Look again, then empty it.
- Arabic (zero): تغيّرت السلة منذ أن نظرت إليها: لم يعد فيها شيء. لم يُحذف شيء.
- Arabic (one): تغيّرت السلة منذ أن نظرت إليها: فيها الآن عنصر واحد. لم يُحذف شيء. راجعها ثم أفرغها.
- Arabic (two): تغيّرت السلة منذ أن نظرت إليها: فيها الآن عنصران. لم يُحذف شيء. راجعها ثم أفرغها.
- Arabic (few): تغيّرت السلة منذ أن نظرت إليها: فيها الآن {count} عناصر. لم يُحذف شيء. راجعها ثم أفرغها.
- Arabic (many): تغيّرت السلة منذ أن نظرت إليها: فيها الآن {count} عنصرًا. لم يُحذف شيء. راجعها ثم أفرغها.
- Arabic (other): تغيّرت السلة منذ أن نظرت إليها: فيها الآن {count} عنصر. لم يُحذف شيء. راجعها ثم أفرغها.

## `refused.share_in_use`

- Note: Accepting or joining a share this computer already has.
- Values: none
- Fix: none
- English: A folder on this computer already syncs that share. Open it to change how it syncs.
- Arabic: يوجد على هذا الحاسوب مجلد يزامن هذه المشاركة بالفعل. افتحه لتغيير طريقة مزامنته.

## `refused.cant_use_folder`

- Note: The folder picked for an accepted offer cannot be made.
- Values: folder
- Fix: none
- English: Wasl can't use {folder}. Choose another folder.
- Arabic: لا يستطيع وصل استخدام {folder}. اختر مجلدًا آخر.

## `refused.no_drive_folder_named`

- Note: A Drive path that names a missing folder. `{file}` is the missing name, `{folder}` the folder searched.
- Values: file, folder
- Fix: none
- English: There is no folder named {file} in {folder} on Drive.
- Arabic: لا يوجد مجلد باسم {file} داخل {folder} على Drive.

## `refused.no_session`

- Note: Ending an agent session without naming it.
- Values: none
- Fix: none
- English: Say which session to end.
- Arabic: حدّد الجلسة التي تريد إنهاءها.

## `refused.agent_cant_accept`

- Note: An agent tried to accept its own changes.
- Values: none
- Fix: none
- English: Agents can't accept changes. Accept them in the Wasl app or in your own terminal.
- Arabic: لا يستطيع الوكلاء قبول التغييرات. اقبلها من تطبيق وصل أو من طرفيتك.

## `refused.needs_app`

- Note: Accept was asked for and no app can show the confirmation.
- Values: none
- Fix: none
- English: Accepting an agent's changes needs the Wasl app, which shows the confirmation. Install or open it, then accept again.
- Arabic: قبول تغييرات الوكيل يحتاج إلى تطبيق وصل الذي يعرض التأكيد. ثبّته أو افتحه ثم اقبل من جديد.

## `refused.confirm_waiting`

- Note: Only one confirmation waits at a time.
- Values: none
- Fix: none
- English: Another agent's changes are waiting for you to confirm in the Wasl app. Answer that first.
- Arabic: تغييرات وكيل آخر تنتظر تأكيدك في تطبيق وصل. أجب عليها أولًا.

## `refused.confirm_cooling`

- Note: Asking again too soon after a refused confirmation.
- Values: none
- Fix: none
- English: A confirmation was just refused. Wait a moment before asking again.
- Arabic: رُفض تأكيد قبل قليل. انتظر لحظة ثم أعد الطلب.

## `refused.account_has_views`

- Note: Removing a Google account that views still use.
- Values: none
- Fix: none
- English: This account still has views. Remove them first.
- Arabic: ما زالت لهذا الحساب عروض. أزلها أولًا.

## `refused.account_has_pairs`

- Note: Removing a Google account that synced folders still use.
- Values: none
- Fix: none
- English: This account still has synced folders. Remove them first.
- Arabic: ما زالت لهذا الحساب مجلدات متزامنة. أزلها أولًا.

## `refused.bad_device_id`

- Note: A command naming a device with an unreadable ID.
- Values: none
- Fix: none
- English: That is not a device ID.
- Arabic: هذا ليس معرّف جهاز.

## `refused.remove_self`

- Note: Trying to remove this computer from the group on itself.
- Values: none
- Fix: none
- English: To remove this computer, remove it from another of your devices.
- Arabic: لإزالة هذا الحاسوب، أزله من جهاز آخر من أجهزتك.

## `refused.address_not_found`

- Note: Connecting to an address that cannot be resolved. `{device}` is the address typed.
- Values: device
- Fix: none
- English: Can't find {device}. Check the address and that both devices are on the same network.
- Arabic: تعذّر العثور على {device}. تحقق من العنوان ومن أن الجهازين على الشبكة نفسها.

## `refused.group_unreachable`

- Note: Connecting by address found no device of the group. `{device}` is the address typed.
- Values: device
- Fix: none
- English: Couldn't reach a device of your group at {device}. Check that Wasl is open there and both are on the same network.
- Arabic: تعذّر الوصول إلى جهاز من مجموعتك على {device}. تأكد أن وصل مفتوح هناك وأن الجهازين على الشبكة نفسها.

## `refused.not_group_member`

- Note: A command naming a device that is not in the group.
- Values: none
- Fix: none
- English: That device is not in your group. Add it first.
- Arabic: هذا الجهاز ليس في مجموعتك. أضفه أولًا.

## `refused.no_pair`

- Note: A command naming a folder pair that does not exist.
- Values: none
- Fix: none
- English: That synced folder is not on this computer.
- Arabic: هذا المجلد المتزامن غير موجود على هذا الحاسوب.

## `refused.no_view`

- Note: A command naming a view that does not exist.
- Values: none
- Fix: none
- English: That view is not on this computer.
- Arabic: هذا العرض غير موجود على هذا الحاسوب.

## `refused.view_needs_name`

- Note: Creating a view without a name.
- Values: none
- Fix: none
- English: A view needs a name.
- Arabic: يحتاج العرض إلى اسم.

## `refused.view_needs_folder`

- Note: Creating a view without choosing where it comes from.
- Values: none
- Fix: none
- English: Choose a Google account and a Drive folder.
- Arabic: اختر حساب Google ومجلدًا على Drive.

## `refused.view_whole_drive`

- Note: Creating a view of a whole drive.
- Values: none
- Fix: none
- English: A view can't be a whole drive. Choose a folder in it.
- Arabic: لا يمكن أن يكون العرض قرصًا كاملًا. اختر مجلدًا داخله.

## `refused.view_folder_unusable`

- Note: The folder picked for a view cannot be used.
- Values: folder
- Fix: none
- English: Wasl can't use {folder} for this view. Choose another folder.
- Arabic: لا يستطيع وصل استخدام {folder} لهذا العرض. اختر مجلدًا آخر.

## `refused.view_cache`

- Note: The local cache of a view fails to open.
- Values: none
- Fix: `retry`
- English: The view's cache can't be opened. Check the free space on this computer and try again.
- Arabic: تعذّر فتح ذاكرة العرض المؤقتة. تحقق من المساحة المتاحة على هذا الحاسوب وأعد المحاولة.

## `refused.view_off`

- Note: A command on a view that is turned off. `{folder}` is the view name.
- Values: folder
- Fix: none
- English: {folder} is turned off. Turn it on first.
- Arabic: {folder} متوقف. شغّله أولًا.

## `refused.not_in_view`

- Note: A file asked for that the view does not hold.
- Values: file
- Fix: none
- English: {file} isn't in this view on Drive.
- Arabic: {file} غير موجود في هذا العرض على Drive.

## `refused.already_watched`

- Note: Watching a folder twice.
- Values: folder
- Fix: none
- English: {folder} is watched already.
- Arabic: {folder} مراقَب بالفعل.

## `refused.bad_ignore_pattern`

- Note: An ignore rule that cannot be read. `{file}` is the pattern.
- Values: file
- Fix: none
- English: {file} is not an ignore pattern. Fix it and try again.
- Arabic: {file} ليس نمط تجاهل صالحًا. صحّحه وأعد المحاولة.

## `refused.no_watch`

- Note: A command naming a watched folder that does not exist.
- Values: none
- Fix: none
- English: That watched folder is not on this computer.
- Arabic: هذا المجلد المراقَب غير موجود على هذا الحاسوب.

## `refused.session_not_open`

- Note: A command on a session that has ended or never started.
- Values: none
- Fix: none
- English: That agent session is not open.
- Arabic: جلسة الوكيل هذه غير مفتوحة.

## `vault.unknown`

- Note: A command naming a vault this computer does not know.
- Values: none
- Fix: none
- English: This computer doesn't have that vault.
- Arabic: هذه الخزنة غير موجودة على هذا الحاسوب.

## `vault.needs_name`

- Note: Creating a vault without a name.
- Values: none
- Fix: none
- English: A vault needs a name.
- Arabic: تحتاج الخزنة إلى اسم.

## `vault.bad_name`

- Note: Creating a vault with a name that is not a folder name.
- Values: none
- Fix: none
- English: A vault's name can't contain / or \.
- Arabic: لا يمكن أن يحتوي اسم الخزنة على / أو \.

## `vault.passphrase_missing`

- Note: An empty passphrase.
- Values: none
- Fix: none
- English: Type the vault's passphrase.
- Arabic: اكتب عبارة مرور الخزنة.

## `vault.wrong_passphrase`

- Note: Unlocking with the wrong passphrase.
- Values: none
- Fix: `unlock_vault`
- English: Wrong passphrase for this vault. Type it again.
- Arabic: عبارة المرور غير صحيحة لهذه الخزنة. اكتبها من جديد.

## `vault.damaged`

- Note: The vault manifest cannot be used.
- Values: none
- Fix: none
- English: This vault's vault.json is damaged or can't be read, so Wasl didn't open it. Restore vault.json from Drive's version history.
- Arabic: ملف vault.json لهذه الخزنة تالف أو لا يمكن قراءته، فلم يفتحها وصل. استعد الملف من سجل الإصدارات في Drive.

## `vault.not_a_vault`

- Note: A plain folder where a vault is expected.
- Values: folder
- Fix: none
- English: {folder} isn't a vault: it has no vault.json. Choose a vault's folder.
- Arabic: {folder} ليس خزنة، إذ لا يحتوي على vault.json. اختر مجلد خزنة.

## `vault.not_kept_unlocked`

- Note: The system keychain refused the vault key. `{folder}` is the vault name.
- Values: folder
- Fix: `unlock_vault`
- English: {folder} can't be kept unlocked on this computer. Check the system keychain and unlock it again.
- Arabic: تعذّر إبقاء الخزنة {folder} مفتوحة على هذا الحاسوب. تحقق من سلسلة مفاتيح النظام ثم افتحها من جديد.

## `vault.locked`

- Note: Something needed the vault keys while it is locked.
- Values: none
- Fix: `unlock_vault`
- English: This vault is locked. Unlock it with its passphrase.
- Arabic: هذه الخزنة مقفلة. افتحها بعبارة مرورها.

## `vault.keys_damaged`

- Note: The keychain holds something that is not the vault keys.
- Values: none
- Fix: `unlock_vault`
- English: This vault's keys on this computer can't be used. Lock the vault and unlock it again.
- Arabic: تعذّر استخدام مفاتيح هذه الخزنة على هذا الحاسوب. اقفلها ثم افتحها من جديد.

## `vault.keys_unreadable`

- Note: The system keychain, where a vault's keys are kept, could not be read this time.
- Values: none
- Fix: `retry`
- English: The system's keychain couldn't be read just now, so this vault's keys can't be used. Try again in a moment.
- Arabic: تعذّرت قراءة سلسلة مفاتيح النظام الآن، فلا يمكن استخدام مفاتيح هذه الخزنة. أعد المحاولة بعد قليل.

## `vault.check_failed`

- Note: Drive did not answer while checking for a vault.
- Values: folder
- Fix: `retry`
- English: Wasl couldn't check whether {folder} on Drive is an encrypted vault, so it stopped there. Try again when Drive can be reached.
- Arabic: تعذّر على وصل التحقق مما إذا كان {folder} على Drive خزنة مشفّرة، فتوقف هنا. أعد المحاولة عند الوصول إلى Drive.

## `vault.folder_unknown`

- Note: A vault whose Drive folder was never recorded. `{folder}` is the vault name.
- Values: folder
- Fix: none
- English: Wasl doesn't know where {folder} is on Drive. Unlock it from its folder first.
- Arabic: لا يعرف وصل مكان الخزنة {folder} على Drive. افتحها من مجلدها أولًا.

## `vault.upgrade_same_folder`

- Note: Upgrading a vault into itself.
- Values: none
- Fix: none
- English: The upgraded vault needs a new Drive folder, not the vault's own.
- Arabic: تحتاج الخزنة المُرقّاة إلى مجلد جديد على Drive غير مجلدها.

## `vault.unlock_first`

- Note: Upgrading a locked vault. `{folder}` is the vault name.
- Values: folder
- Fix: `unlock_vault`
- English: Unlock {folder} on this computer before upgrading it.
- Arabic: افتح الخزنة {folder} على هذا الحاسوب قبل ترقيتها.

## `vault.folder_not_empty`

- Note: The folder for a new or upgraded vault is in use.
- Values: folder
- Fix: none
- English: {folder} already holds files. Choose an empty folder for the vault.
- Arabic: {folder} يحتوي على ملفات بالفعل. اختر مجلدًا فارغًا للخزنة.

## `pair.already_open`

- Note: Starting a second pairing.
- Values: none
- Fix: none
- English: A device is already being added. Finish or cancel that first.
- Arabic: توجد عملية إضافة جهاز مفتوحة. أكملها أو ألغها أولًا.

## `pair.no_network`

- Note: Adding a device while offline.
- Values: none
- Fix: `retry`
- English: This computer has no network address other devices could reach. Connect it to a network and try again.
- Arabic: ليس لهذا الحاسوب عنوان شبكة تستطيع الأجهزة الأخرى الوصول إليه. صِله بشبكة وأعد المحاولة.

## `pair.bad_address`

- Note: A typed address that cannot be read. `{device}` is what was typed.
- Values: device
- Fix: none
- English: {device} is not an address like 192.168.1.5:4242.
- Arabic: {device} ليس عنوانًا على صورة 192.168.1.5:4242.

## `pair.tailscale_off`

- Note: Making a code to add a device over Tailscale while Tailscale is off on this device.
- Values: none
- Fix: `retry`
- English: Tailscale isn't on here. Turn it on and try again, or choose another way to reach this device.
- Arabic: Tailscale غير مفعّل هنا. فعّله وأعد المحاولة، أو اختر طريقة أخرى للوصول إلى هذا الجهاز.

## `pair.not_at_home`

- Note: Making a code to add a device over the home network while this device is on none.
- Values: none
- Fix: `retry`
- English: This device isn't on a home network now. Connect it to one and try again, or choose another way to reach it.
- Arabic: هذا الجهاز غير متصل بشبكة منزلية الآن. صِله بواحدة وأعد المحاولة، أو اختر طريقة أخرى للوصول إليه.

## `pair.address_too_far`

- Note: Making a code with a typed address on the internet while no folder uses the internet. `{device}` is the address.
- Values: device
- Fix: none
- English: {device} is outside your home network and Tailscale, so a new device can't be added there.
- Arabic: {device} خارج شبكة منزلك وخارج Tailscale، لذلك لا يمكن إضافة جهاز جديد عبره.

## `pair.address_needs_internet`

- Note: Saving a typed address on the internet for a folder that is kept to the home network. `{device}` is the address.
- Values: device
- Fix: none
- English: {device} is outside your home network and Tailscale. Type an address on your home network or its Tailscale address.
- Arabic: {device} خارج شبكة منزلك وخارج Tailscale. اكتب عنوانًا على شبكة منزلك، أو عنوانه في Tailscale.

## `plan.held_delete_drive`

- Note: A first look at a held sync: it would delete `{count}` files on Drive.
- Values: count
- Fix: `review`
- English (one): This sync would delete {count} file on Drive, so Wasl stopped to ask. Drive keeps it until you decide.
- English (other): This sync would delete {count} files on Drive, so Wasl stopped to ask. Drive keeps them until you decide.
- Arabic (zero): لن تحذف هذه المزامنة أي ملف على Drive، لكن وصل توقف ليسألك.
- Arabic (one): ستحذف هذه المزامنة ملفًا واحدًا على Drive، فتوقف وصل ليسألك. يبقى الملف على Drive حتى تقرر.
- Arabic (two): ستحذف هذه المزامنة ملفين على Drive، فتوقف وصل ليسألك. يبقيان على Drive حتى تقرر.
- Arabic (few): ستحذف هذه المزامنة {count} ملفات على Drive، فتوقف وصل ليسألك. تبقى على Drive حتى تقرر.
- Arabic (many): ستحذف هذه المزامنة {count} ملفًا على Drive، فتوقف وصل ليسألك. تبقى على Drive حتى تقرر.
- Arabic (other): ستحذف هذه المزامنة {count} ملف على Drive، فتوقف وصل ليسألك. تبقى على Drive حتى تقرر.

## `plan.held_delete_device`

- Note: A held sync that would delete `{count}` files on this device.
- Values: count
- Fix: `review`
- English (one): This sync would delete {count} file on this device, so Wasl stopped to ask. This device keeps it until you decide.
- English (other): This sync would delete {count} files on this device, so Wasl stopped to ask. This device keeps them until you decide.
- Arabic (zero): لن تحذف هذه المزامنة أي ملف على هذا الجهاز، لكن وصل توقف ليسألك.
- Arabic (one): ستحذف هذه المزامنة ملفًا واحدًا على هذا الجهاز، فتوقف وصل ليسألك. يبقى الملف على الجهاز حتى تقرر.
- Arabic (two): ستحذف هذه المزامنة ملفين على هذا الجهاز، فتوقف وصل ليسألك. يبقيان على الجهاز حتى تقرر.
- Arabic (few): ستحذف هذه المزامنة {count} ملفات على هذا الجهاز، فتوقف وصل ليسألك. تبقى على الجهاز حتى تقرر.
- Arabic (many): ستحذف هذه المزامنة {count} ملفًا على هذا الجهاز، فتوقف وصل ليسألك. تبقى على الجهاز حتى تقرر.
- Arabic (other): ستحذف هذه المزامنة {count} ملف على هذا الجهاز، فتوقف وصل ليسألك. تبقى على الجهاز حتى تقرر.

## `plan.held_empty_folder`

- Note: A held sync: the local folder is empty.
- Values: none
- Fix: `review`
- English: The folder on this device is empty but was synced before, so Wasl won't empty Drive to match it. Look at the changes first.
- Arabic: المجلد على هذا الجهاز فارغ مع أنه زومن من قبل، لذلك لن يُفرغ وصل Drive ليطابقه. راجع التغييرات أولًا.

## `plan.held_empty_drive`

- Note: A held sync: the Drive folder is empty.
- Values: none
- Fix: `review`
- English: The Drive folder is empty but was synced before, so Wasl won't empty this device's folder to match it. Look at the changes first.
- Arabic: مجلد Drive فارغ مع أنه زومن من قبل، لذلك لن يُفرغ وصل مجلد هذا الجهاز ليطابقه. راجع التغييرات أولًا.

## `plan.held_delete_devices`

- Note: A held sync between devices: `{count}` files are gone here and would be deleted on the others.
- Values: count
- Fix: `review`
- English (one): This sync would delete {count} file on your other devices, so Wasl stopped to ask. They keep it until you decide.
- English (other): This sync would delete {count} files on your other devices, so Wasl stopped to ask. They keep them until you decide.
- Arabic (zero): لن تحذف هذه المزامنة أي ملف على أجهزتك الأخرى، لكن وصل توقف ليسألك.
- Arabic (one): ستحذف هذه المزامنة ملفًا واحدًا على أجهزتك الأخرى، فتوقف وصل ليسألك. يبقى الملف عليها حتى تقرر.
- Arabic (two): ستحذف هذه المزامنة ملفين على أجهزتك الأخرى، فتوقف وصل ليسألك. يبقيان عليها حتى تقرر.
- Arabic (few): ستحذف هذه المزامنة {count} ملفات على أجهزتك الأخرى، فتوقف وصل ليسألك. تبقى عليها حتى تقرر.
- Arabic (many): ستحذف هذه المزامنة {count} ملفًا على أجهزتك الأخرى، فتوقف وصل ليسألك. تبقى عليها حتى تقرر.
- Arabic (other): ستحذف هذه المزامنة {count} ملف على أجهزتك الأخرى، فتوقف وصل ليسألك. تبقى عليها حتى تقرر.

## `plan.held_empty_folder_devices`

- Note: A held sync between devices: the folder here is empty.
- Values: none
- Fix: `review`
- English: The folder on this device is empty but was synced before, so Wasl won't empty it on your other devices to match. Look at the changes first.
- Arabic: المجلد على هذا الجهاز فارغ مع أنه زومن من قبل، لذلك لن يُفرغه وصل على أجهزتك الأخرى ليطابقه. راجع التغييرات أولًا.

## `plan.held_empty_devices`

- Note: A held sync between devices: the folder is empty on another device.
- Values: none
- Fix: `review`
- English: This folder was emptied on another device, so Wasl won't empty it here to match. Look at the changes first.
- Arabic: أُفرغ هذا المجلد على جهاز آخر، لذلك لن يُفرغه وصل هنا ليطابقه. راجع التغييرات أولًا.

## `plan.held_first_merge`

- Note: A held first sync of two folders that both have files.
- Values: none
- Fix: `review`
- English: Both folders already have files. Look at what the first sync will do before it starts.
- Arabic: في المجلدين ملفات بالفعل. راجع ما ستفعله المزامنة الأولى قبل أن تبدأ.

## `vault.passphrase_short`

- Note: A new vault with a passphrase that is too short. `{count}` is the minimum.
- Values: count
- Fix: none
- English (one): A vault's passphrase needs at least {count} character. Choose a longer one.
- English (other): A vault's passphrase needs at least {count} characters. Choose a longer one.
- Arabic (zero): يجب ألا تكون عبارة مرور الخزنة فارغة. اختر عبارة أطول.
- Arabic (one): تحتاج عبارة مرور الخزنة إلى حرف واحد على الأقل. اختر عبارة أطول.
- Arabic (two): تحتاج عبارة مرور الخزنة إلى حرفين على الأقل. اختر عبارة أطول.
- Arabic (few): تحتاج عبارة مرور الخزنة إلى {count} أحرف على الأقل. اختر عبارة أطول.
- Arabic (many): تحتاج عبارة مرور الخزنة إلى {count} حرفًا على الأقل. اختر عبارة أطول.
- Arabic (other): تحتاج عبارة مرور الخزنة إلى {count} حرف على الأقل. اختر عبارة أطول.

## `refused.offer_gone`

- Note: Accepting or declining an offer that is gone.
- Values: none
- Fix: none
- English: That device no longer offers this folder. Ask on that device to share it with this one again.
- Arabic: لم يعد ذلك الجهاز يعرض هذا المجلد. اطلب منه أن يشاركه مع هذا الجهاز من جديد.

## `refused.other_version_not_here`

- Note: Refused choice for a file changed on two devices: the person wants to keep the other device's version, which is still on its way. Nothing was changed.
- Values: file
- Fix: none
- English: The other version of {file} hasn't arrived on this device yet. Choose again after the next sync.
- Arabic: لم تصل النسخة الأخرى من {file} إلى هذا الجهاز بعد. اختر من جديد بعد المزامنة التالية.

## `refused.not_shared`

- Note: A sharing command on a folder that is shared with no device.
- Values: none
- Fix: none
- English: This folder isn't shared with any device yet.
- Arabic: هذا المجلد غير مشارك مع أي جهاز بعد.

## `refused.already_syncs_here`

- Note: Declining an offer for a folder that already syncs here.
- Values: none
- Fix: none
- English: That folder already syncs here. Remove it here to stop it.
- Arabic: هذا المجلد يُزامَن هنا بالفعل. أزله من هنا لإيقافه.

## `refused.pick_other_devices`

- Note: Sharing a folder with this device itself.
- Values: none
- Fix: none
- English: A folder is always on this device. Pick other devices.
- Arabic: المجلد موجود على هذا الجهاز دائمًا. اختر أجهزة أخرى.

## `refused.share_first`

- Note: A sharing command before the folder is shared.
- Values: none
- Fix: none
- English: Share this folder with your devices first.
- Arabic: شارك هذا المجلد مع أجهزتك أولًا.

## `refused.group_not_ready`

- Note: Joining a group before it has added this computer.
- Values: none
- Fix: `retry`
- English: That group doesn't list this computer yet. Try again in a moment.
- Arabic: هذه المجموعة لا تضم هذا الحاسوب بعد. أعد المحاولة بعد لحظة.

## `pair.none_waiting`

- Note: Confirming when no pairing is open.
- Values: none
- Fix: none
- English: No device is waiting to be added.
- Arabic: لا يوجد جهاز ينتظر إضافته.

## `refused.watch_whole_disk`

- Note: Watching a whole disk.
- Values: folder
- Fix: none
- English: {folder} is the top of a disk. Watch the folders an agent works in instead.
- Arabic: {folder} هو أعلى القرص. راقب المجلدات التي يعمل فيها الوكيل بدلًا منه.

## `refused.not_a_folder`

- Note: Watching something that is not a folder.
- Values: folder
- Fix: none
- English: {folder} is not a folder.
- Arabic: {folder} ليس مجلدًا.

## `refused.views_unsupported`

- Note: Views are not supported on this system.
- Values: none
- Fix: none
- English: This computer can't show views.
- Arabic: لا يستطيع هذا الحاسوب عرض العروض.

## `refused.view_overlaps`

- Note: A view folder that overlaps a synced folder or another view. `{other}` is its name.
- Values: folder, other
- Fix: none
- English: {folder} is in or around {other}, which Wasl already uses. A view needs a folder of its own.
- Arabic: {folder} داخل {other} أو حوله، ووصل يستخدمه بالفعل. يحتاج العرض إلى مجلد خاص به.

## `refused.view_not_empty`

- Note: The folder picked for a view holds files.
- Values: folder
- Fix: none
- English: {folder} isn't empty. Choose a new or empty folder for the view.
- Arabic: {folder} ليس فارغًا. اختر مجلدًا جديدًا أو فارغًا للعرض.

## `refused.not_waiting`

- Note: Accepting a changeset that is not held.
- Values: none
- Fix: none
- English: Only changes that wait for you can be accepted. The agent session has to end first.
- Arabic: لا يمكن قبول إلا التغييرات التي تنتظرك. يجب أن تنتهي جلسة الوكيل أولًا.

## `vault.already_a_vault`

- Note: Creating a vault where one already is.
- Values: folder
- Fix: none
- English: {folder} already holds a vault. Unlock it instead.
- Arabic: {folder} يحتوي على خزنة بالفعل. افتحها بدلًا من ذلك.

## `vault.already_newest`

- Note: Upgrading a vault that needs none. `{folder}` is the vault name.
- Values: folder
- Fix: none
- English: {folder} is already in the newest format.
- Arabic: {folder} بأحدث صيغة بالفعل.

## `vault.holds_other_vault`

- Note: The folder for an upgraded vault holds a different vault.
- Values: folder
- Fix: none
- English: {folder} already holds another vault. Choose a new or empty folder.
- Arabic: {folder} يحتوي على خزنة أخرى بالفعل. اختر مجلدًا جديدًا أو فارغًا.

## `refused.not_in_any_view`

- Note: Keeping or freeing a file that no view holds.
- Values: file
- Fix: none
- English: {file} isn't in a view.
- Arabic: {file} ليس داخل أي عرض.

## `refused.view_not_showing`

- Note: A view that is not mounted. `{folder}` is the view name.
- Values: folder
- Fix: none
- English: {folder} isn't showing its files right now. Open Wasl to see why.
- Arabic: لا يعرض {folder} ملفاته حاليًا. افتح وصل لمعرفة السبب.

## `refused.watch_overlaps`

- Note: Watching a folder that overlaps a watched one.
- Values: folder, other
- Fix: none
- English: {folder} is in or around {other}, which is watched already. Stop watching that one first.
- Arabic: {folder} داخل {other} أو حوله، وهو مراقَب بالفعل. أوقف مراقبته أولًا.

## `refused.no_such_folder`

- Note: Watching a folder that is not there or cannot be read.
- Values: folder
- Fix: none
- English: Wasl can't open {folder}. Check that the folder is there and try again.
- Arabic: لا يستطيع وصل فتح {folder}. تأكد من وجود المجلد ثم أعد المحاولة.

## `refused.already_shared`

- Note: Accepting an offer into a folder that is already shared.
- Values: none
- Fix: none
- English: This folder is already shared with other devices. Choose another folder, or stop sharing this one first.
- Arabic: هذا المجلد مشارك مع أجهزة أخرى بالفعل. اختر مجلدًا آخر، أو أوقف مشاركة هذا أولًا.

## `refused.agent_already_working`

- Note: Starting a second agent session on the same files.
- Values: none
- Fix: none
- English: An agent is already working in this folder. End that session first.
- Arabic: يعمل وكيل في هذا المجلد بالفعل. أنهِ تلك الجلسة أولًا.

## `refused.session_working`

- Note: Deciding on changes before the session ended.
- Values: none
- Fix: none
- English: That agent session is still working. End it first.
- Arabic: جلسة الوكيل هذه ما زالت تعمل. أنهِها أولًا.

## `refused.already_decided`

- Note: Deciding on the same changes twice.
- Values: none
- Fix: none
- English: These changes were already accepted or discarded.
- Arabic: سبق قبول هذه التغييرات أو تجاهلها.

## `refused.bad_agent_name`

- Note: An agent name with other characters.
- Values: none
- Fix: none
- English: That agent name can't be used. Use letters, digits, dots, dashes or underscores.
- Arabic: لا يمكن استخدام اسم الوكيل هذا. استخدم الحروف والأرقام والنقاط والشرطات العادية أو السفلية.

## `refused.agent_changes_unavailable`

- Note: An agent command where there is no agent folder.
- Values: none
- Fix: none
- English: Agent changes are not set up on this device.
- Arabic: تغييرات الوكلاء غير مُعدّة على هذا الجهاز.

## `refused.session_not_pair`

- Note: A command that needs a synced folder, given a watched-folder session.
- Values: none
- Fix: none
- English: That agent session works in a watched folder, not a synced folder.
- Arabic: تعمل جلسة الوكيل هذه في مجلد مراقَب، لا في مجلد متزامن.

## `vault.check_failed_data`

- Note: A vault operation stopped on a damaged or unexpected item. The details carry the cause.
- Values: none
- Fix: none
- English: Something in this vault on Drive didn't pass its check, so Wasl stopped. The details say what.
- Arabic: لم يجتز شيء في هذه الخزنة على Drive الفحص، فتوقف وصل. التفاصيل توضح ما هو.

## `plan.held_first_merge_removes_here`

- Note: A held first sync of a mirror that removes files on this device.
- Values: count
- Fix: `review`
- English (one): Both folders already have files. The first sync would move {count} file that is only on this device to its bin. Look at it before it starts.
- English (other): Both folders already have files. The first sync would move {count} files that are only on this device to its bin. Look at it before it starts.
- Arabic (zero): في المجلدين ملفات بالفعل. ستنقل المزامنة الأولى صفر ملف موجود على هذا الجهاز فقط إلى سلة محذوفاته. راجعها قبل أن تبدأ.
- Arabic (one): في المجلدين ملفات بالفعل. ستنقل المزامنة الأولى ملفًا واحدًا موجودًا على هذا الجهاز فقط إلى سلة محذوفاته. راجعها قبل أن تبدأ.
- Arabic (two): في المجلدين ملفات بالفعل. ستنقل المزامنة الأولى ملفين موجودين على هذا الجهاز فقط إلى سلة محذوفاته. راجعها قبل أن تبدأ.
- Arabic (few): في المجلدين ملفات بالفعل. ستنقل المزامنة الأولى {count} ملفات موجودةً على هذا الجهاز فقط إلى سلة محذوفاته. راجعها قبل أن تبدأ.
- Arabic (many): في المجلدين ملفات بالفعل. ستنقل المزامنة الأولى {count} ملفًا موجودًا على هذا الجهاز فقط إلى سلة محذوفاته. راجعها قبل أن تبدأ.
- Arabic (other): في المجلدين ملفات بالفعل. ستنقل المزامنة الأولى {count} ملف موجود على هذا الجهاز فقط إلى سلة محذوفاته. راجعها قبل أن تبدأ.

## `plan.held_first_merge_removes_drive`

- Note: A held first sync of a mirror that removes files on Drive.
- Values: count
- Fix: `review`
- English (one): Both folders already have files. The first sync would move {count} file that is only on Drive to Drive's bin. Look at it before it starts.
- English (other): Both folders already have files. The first sync would move {count} files that are only on Drive to Drive's bin. Look at it before it starts.
- Arabic (zero): في المجلدين ملفات بالفعل. ستنقل المزامنة الأولى صفر ملف موجود على Drive فقط إلى سلة محذوفات Drive. راجعها قبل أن تبدأ.
- Arabic (one): في المجلدين ملفات بالفعل. ستنقل المزامنة الأولى ملفًا واحدًا موجودًا على Drive فقط إلى سلة محذوفات Drive. راجعها قبل أن تبدأ.
- Arabic (two): في المجلدين ملفات بالفعل. ستنقل المزامنة الأولى ملفين موجودين على Drive فقط إلى سلة محذوفات Drive. راجعها قبل أن تبدأ.
- Arabic (few): في المجلدين ملفات بالفعل. ستنقل المزامنة الأولى {count} ملفات موجودةً على Drive فقط إلى سلة محذوفات Drive. راجعها قبل أن تبدأ.
- Arabic (many): في المجلدين ملفات بالفعل. ستنقل المزامنة الأولى {count} ملفًا موجودًا على Drive فقط إلى سلة محذوفات Drive. راجعها قبل أن تبدأ.
- Arabic (other): في المجلدين ملفات بالفعل. ستنقل المزامنة الأولى {count} ملف موجود على Drive فقط إلى سلة محذوفات Drive. راجعها قبل أن تبدأ.

## `refused.view_not_shown`

- Note: The file system extension asked about a view that is not mounted.
- Values: none
- Fix: none
- English: Wasl isn't showing this view right now. Open Wasl to see why.
- Arabic: لا يعرض وصل هذا العرض حاليًا. افتح وصل لمعرفة السبب.

## `refused.bad_port`

- Note: Setting the device port below the lowest one allowed.
- Values: none
- Fix: none
- English: Choose a port from 1024 to 65535.
- Arabic: اختر منفذًا من 1024 إلى 65535.

## `overall.off`

- Note: Short status of one folder the person turned off. Never the whole app's.
- Values: none
- Fix: none
- English: Off
- Arabic: غير مفعّل

## `note.folders_unreadable`

- Note: A line under a preview or in a run's report. {file} is up to five names, separated by commas; {count} is how many there are.
- Values: count, file
- Fix: `grant_access_again`
- English (one): {count} folder on this device couldn't be read, so what is in there wasn't synced this time. Check that Wasl still has access: {file}
- English (other): {count} folders on this device couldn't be read, so what is in there wasn't synced this time. Check that Wasl still has access: {file}
- Arabic (zero): لم تتعذّر قراءة أي مجلد على هذا الجهاز، فلم تجرِ مزامنة ما هناك هذه المرة. تأكد من أن وصل ما زال مسموحًا له بالوصول: {file}
- Arabic (one): تعذّرت قراءة مجلد واحد على هذا الجهاز، فلم تجرِ مزامنة ما هناك هذه المرة. تأكد من أن وصل ما زال مسموحًا له بالوصول: {file}
- Arabic (two): تعذّرت قراءة مجلدين على هذا الجهاز، فلم تجرِ مزامنة ما هناك هذه المرة. تأكد من أن وصل ما زال مسموحًا له بالوصول: {file}
- Arabic (few): تعذّرت قراءة {count} مجلدات على هذا الجهاز، فلم تجرِ مزامنة ما هناك هذه المرة. تأكد من أن وصل ما زال مسموحًا له بالوصول: {file}
- Arabic (many): تعذّرت قراءة {count} مجلدًا على هذا الجهاز، فلم تجرِ مزامنة ما هناك هذه المرة. تأكد من أن وصل ما زال مسموحًا له بالوصول: {file}
- Arabic (other): تعذّرت قراءة {count} مجلد على هذا الجهاز، فلم تجرِ مزامنة ما هناك هذه المرة. تأكد من أن وصل ما زال مسموحًا له بالوصول: {file}

## `note.files_unreadable`

- Note: A line under a preview or in a run's report. {file} is up to five names, separated by commas; {count} is how many there are.
- Values: count, file
- Fix: none
- English (one): {count} file on this device couldn't be read this time. It stays as it is on both sides until the next sync: {file}
- English (other): {count} files on this device couldn't be read this time. They stay as they are on both sides until the next sync: {file}
- Arabic (zero): لم تتعذّر قراءة أي ملف على هذا الجهاز هذه المرة. يبقى كل شيء كما هو على الطرفين حتى المزامنة التالية: {file}
- Arabic (one): تعذّرت قراءة ملف واحد على هذا الجهاز هذه المرة. يبقى كل شيء كما هو على الطرفين حتى المزامنة التالية: {file}
- Arabic (two): تعذّرت قراءة ملفين على هذا الجهاز هذه المرة. يبقى كل شيء كما هو على الطرفين حتى المزامنة التالية: {file}
- Arabic (few): تعذّرت قراءة {count} ملفات على هذا الجهاز هذه المرة. يبقى كل شيء كما هو على الطرفين حتى المزامنة التالية: {file}
- Arabic (many): تعذّرت قراءة {count} ملفًا على هذا الجهاز هذه المرة. يبقى كل شيء كما هو على الطرفين حتى المزامنة التالية: {file}
- Arabic (other): تعذّرت قراءة {count} ملف على هذا الجهاز هذه المرة. يبقى كل شيء كما هو على الطرفين حتى المزامنة التالية: {file}

## `note.folder_twice`

- Note: A line under a preview or in a run's report. {file} is up to five names, separated by commas; {count} is how many there are.
- Values: count, file
- Fix: none
- English (one): {count} folder wasn't synced, because Drive has another item with the same name in the same place. Wasl left what is in there alone on both sides. On Drive, rename one of them, or move everything into one and remove the other: {file}
- English (other): {count} folders weren't synced, because Drive has another item with the same name in the same place. Wasl left what is in there alone on both sides. On Drive, rename one of them, or move everything into one and remove the other: {file}
- Arabic (zero): لم يبقَ أي مجلد دون مزامنة، لأن على Drive عنصرًا آخر بالاسم نفسه في المكان نفسه. ترك وصل ما هناك كما هو على الطرفين. على Drive، غيّر اسم أحدهما، أو انقل كل شيء إلى أحدهما ثم احذف الآخر: {file}
- Arabic (one): بقي مجلد واحد دون مزامنة، لأن على Drive عنصرًا آخر بالاسم نفسه في المكان نفسه. ترك وصل ما هناك كما هو على الطرفين. على Drive، غيّر اسم أحدهما، أو انقل كل شيء إلى أحدهما ثم احذف الآخر: {file}
- Arabic (two): بقي مجلدان دون مزامنة، لأن على Drive عنصرًا آخر بالاسم نفسه في المكان نفسه. ترك وصل ما هناك كما هو على الطرفين. على Drive، غيّر اسم أحدهما، أو انقل كل شيء إلى أحدهما ثم احذف الآخر: {file}
- Arabic (few): بقيت {count} مجلدات دون مزامنة، لأن على Drive عنصرًا آخر بالاسم نفسه في المكان نفسه. ترك وصل ما هناك كما هو على الطرفين. على Drive، غيّر اسم أحدهما، أو انقل كل شيء إلى أحدهما ثم احذف الآخر: {file}
- Arabic (many): بقي {count} مجلدًا دون مزامنة، لأن على Drive عنصرًا آخر بالاسم نفسه في المكان نفسه. ترك وصل ما هناك كما هو على الطرفين. على Drive، غيّر اسم أحدهما، أو انقل كل شيء إلى أحدهما ثم احذف الآخر: {file}
- Arabic (other): بقي {count} مجلد دون مزامنة، لأن على Drive عنصرًا آخر بالاسم نفسه في المكان نفسه. ترك وصل ما هناك كما هو على الطرفين. على Drive، غيّر اسم أحدهما، أو انقل كل شيء إلى أحدهما ثم احذف الآخر: {file}

## `note.folder_twice_vault`

- Note: A line under a preview or in a run's report. {file} is up to five names, separated by commas; {count} is how many there are. The folder syncs through a vault.
- Values: count, file
- Fix: none
- English (one): {count} folder wasn't synced, because Drive has another item with the same name in the same place. Wasl left what is in there alone on both sides. On Drive, put the one that came back in the bin again, and don't move files between them, because an encrypted file can't be read in another folder: {file}
- English (other): {count} folders weren't synced, because Drive has another item with the same name in the same place. Wasl left what is in there alone on both sides. On Drive, put the one that came back in the bin again, and don't move files between them, because an encrypted file can't be read in another folder: {file}
- Arabic (zero): لم يبقَ أي مجلد دون مزامنة، لأن على Drive عنصرًا آخر بالاسم نفسه في المكان نفسه. ترك وصل ما هناك كما هو على الطرفين. على Drive، أعد المجلد الذي رجع إلى سلة المحذوفات، ولا تنقل الملفات بينهما، لأن الملف المشفّر لا يُقرأ في مجلد آخر: {file}
- Arabic (one): بقي مجلد واحد دون مزامنة، لأن على Drive عنصرًا آخر بالاسم نفسه في المكان نفسه. ترك وصل ما هناك كما هو على الطرفين. على Drive، أعد المجلد الذي رجع إلى سلة المحذوفات، ولا تنقل الملفات بينهما، لأن الملف المشفّر لا يُقرأ في مجلد آخر: {file}
- Arabic (two): بقي مجلدان دون مزامنة، لأن على Drive عنصرًا آخر بالاسم نفسه في المكان نفسه. ترك وصل ما هناك كما هو على الطرفين. على Drive، أعد المجلد الذي رجع إلى سلة المحذوفات، ولا تنقل الملفات بينهما، لأن الملف المشفّر لا يُقرأ في مجلد آخر: {file}
- Arabic (few): بقيت {count} مجلدات دون مزامنة، لأن على Drive عنصرًا آخر بالاسم نفسه في المكان نفسه. ترك وصل ما هناك كما هو على الطرفين. على Drive، أعد المجلد الذي رجع إلى سلة المحذوفات، ولا تنقل الملفات بينهما، لأن الملف المشفّر لا يُقرأ في مجلد آخر: {file}
- Arabic (many): بقي {count} مجلدًا دون مزامنة، لأن على Drive عنصرًا آخر بالاسم نفسه في المكان نفسه. ترك وصل ما هناك كما هو على الطرفين. على Drive، أعد المجلد الذي رجع إلى سلة المحذوفات، ولا تنقل الملفات بينهما، لأن الملف المشفّر لا يُقرأ في مجلد آخر: {file}
- Arabic (other): بقي {count} مجلد دون مزامنة، لأن على Drive عنصرًا آخر بالاسم نفسه في المكان نفسه. ترك وصل ما هناك كما هو على الطرفين. على Drive، أعد المجلد الذي رجع إلى سلة المحذوفات، ولا تنقل الملفات بينهما، لأن الملف المشفّر لا يُقرأ في مجلد آخر: {file}

## `note.same_name_on_drive`

- Note: A line under a preview or in a run's report. {file} is up to five names, separated by commas; {count} is how many there are.
- Values: count, file
- Fix: none
- English (one): {count} item on Drive wasn't synced, because another item in the same Drive folder has the same name. Rename or remove one of them on Drive, and the next sync picks it up: {file}
- English (other): {count} items on Drive weren't synced, because another item in the same Drive folder has the same name. Rename or remove one of each on Drive, and the next sync picks them up: {file}
- Arabic (zero): لم يبقَ أي عنصر على Drive دون مزامنة، لأن في مجلد Drive نفسه عنصرًا آخر بالاسم نفسه. غيّر اسم أحدهما على Drive أو احذفه، وستشمله المزامنة التالية: {file}
- Arabic (one): بقي عنصر واحد على Drive دون مزامنة، لأن في مجلد Drive نفسه عنصرًا آخر بالاسم نفسه. غيّر اسم أحدهما على Drive أو احذفه، وستشمله المزامنة التالية: {file}
- Arabic (two): بقي عنصران على Drive دون مزامنة، لأن في مجلد Drive نفسه عنصرًا آخر بالاسم نفسه. غيّر اسم أحدهما على Drive أو احذفه، وستشمله المزامنة التالية: {file}
- Arabic (few): بقيت {count} عناصر على Drive دون مزامنة، لأن في مجلد Drive نفسه عنصرًا آخر بالاسم نفسه. غيّر اسم أحدهما على Drive أو احذفه، وستشمله المزامنة التالية: {file}
- Arabic (many): بقي {count} عنصرًا على Drive دون مزامنة، لأن في مجلد Drive نفسه عنصرًا آخر بالاسم نفسه. غيّر اسم أحدهما على Drive أو احذفه، وستشمله المزامنة التالية: {file}
- Arabic (other): بقي {count} عنصر على Drive دون مزامنة، لأن في مجلد Drive نفسه عنصرًا آخر بالاسم نفسه. غيّر اسم أحدهما على Drive أو احذفه، وستشمله المزامنة التالية: {file}

## `note.same_name_on_drive_dot`

- Note: note.same_name_on_drive when more than half of the items are inside folders whose names start with a dot, which programs keep for themselves. {other} is the name of the one that holds the most, like .git; a skip rule is a rule that leaves files out of the sync.
- Values: count, file, other
- Fix: none
- English (one): {count} item on Drive wasn't synced, because another item in the same Drive folder has the same name. It is inside {other}. If you don't need that folder synced, leave it out with a skip rule. Otherwise rename or remove one of the two on Drive, and the next sync picks it up: {file}
- English (other): {count} items on Drive weren't synced, because another item in the same Drive folder has the same name. Most of them are inside folders like {other}. If you don't need those synced, leave them out with a skip rule. Otherwise rename or remove one of each on Drive, and the next sync picks them up: {file}
- Arabic (zero): لم يبقَ أي عنصر على Drive دون مزامنة، لأن في مجلد Drive نفسه عنصرًا آخر بالاسم نفسه. معظمها داخل مجلدات مثل {other}، فإن لم تكن تحتاج إلى مزامنتها فأضف قاعدة تستثنيها. وإلا فغيّر اسم أحد العنصرين على Drive أو احذفه، وستشمله المزامنة التالية: {file}
- Arabic (one): بقي عنصر واحد على Drive دون مزامنة، لأن في مجلد Drive نفسه عنصرًا آخر بالاسم نفسه. وهو داخل {other}، فإن لم تكن تحتاج إلى مزامنة هذا المجلد فأضف قاعدة تستثنيه. وإلا فغيّر اسم أحد العنصرين على Drive أو احذفه، وستشمله المزامنة التالية: {file}
- Arabic (two): بقي عنصران على Drive دون مزامنة، لأن في مجلد Drive نفسه عنصرًا آخر بالاسم نفسه. وهما داخل مجلدات مثل {other}، فإن لم تكن تحتاج إلى مزامنتها فأضف قاعدة تستثنيها. وإلا فغيّر اسم أحد العنصرين على Drive أو احذفه، وستشمله المزامنة التالية: {file}
- Arabic (few): بقيت {count} عناصر على Drive دون مزامنة، لأن في مجلد Drive نفسه عنصرًا آخر بالاسم نفسه. معظمها داخل مجلدات مثل {other}، فإن لم تكن تحتاج إلى مزامنتها فأضف قاعدة تستثنيها. وإلا فغيّر اسم أحد العنصرين على Drive أو احذفه، وستشمله المزامنة التالية: {file}
- Arabic (many): بقي {count} عنصرًا على Drive دون مزامنة، لأن في مجلد Drive نفسه عنصرًا آخر بالاسم نفسه. معظمها داخل مجلدات مثل {other}، فإن لم تكن تحتاج إلى مزامنتها فأضف قاعدة تستثنيها. وإلا فغيّر اسم أحد العنصرين على Drive أو احذفه، وستشمله المزامنة التالية: {file}
- Arabic (other): بقي {count} عنصر على Drive دون مزامنة، لأن في مجلد Drive نفسه عنصرًا آخر بالاسم نفسه. معظمها داخل مجلدات مثل {other}، فإن لم تكن تحتاج إلى مزامنتها فأضف قاعدة تستثنيها. وإلا فغيّر اسم أحد العنصرين على Drive أو احذفه، وستشمله المزامنة التالية: {file}

## `note.and_more`

- Note: The last line of a long list of names, one per line, in a note's details. {count} is how many are not in the list.
- Values: count
- Fix: none
- English (one): and {count} more
- English (other): and {count} more
- Arabic (zero): ولا شيء غيرها
- Arabic (one): وعنصر واحد آخر
- Arabic (two): وعنصران آخران
- Arabic (few): و{count} عناصر أخرى
- Arabic (many): و{count} عنصرًا آخر
- Arabic (other): و{count} عنصر آخر

## `note.moved_into_waiting`

- Note: A line under a preview or in a run's report. {file} is up to five names, separated by commas; {count} is how many there are.
- Values: count, file
- Fix: none
- English (one): {count} file moved into a folder that isn't syncing now, so the other side keeps it where it was: {file}
- English (other): {count} files moved into a folder that isn't syncing now, so the other side keeps them where they were: {file}
- Arabic (zero): لم يُنقل أي ملف إلى مجلد لا تجري مزامنته الآن، فيبقى كل شيء في مكانه على الطرف الآخر: {file}
- Arabic (one): نُقل ملف واحد إلى مجلد لا تجري مزامنته الآن، فيبقى كل شيء في مكانه على الطرف الآخر: {file}
- Arabic (two): نُقل ملفان إلى مجلد لا تجري مزامنته الآن، فيبقى كل شيء في مكانه على الطرف الآخر: {file}
- Arabic (few): نُقلت {count} ملفات إلى مجلد لا تجري مزامنته الآن، فيبقى كل شيء في مكانه على الطرف الآخر: {file}
- Arabic (many): نُقل {count} ملفًا إلى مجلد لا تجري مزامنته الآن، فيبقى كل شيء في مكانه على الطرف الآخر: {file}
- Arabic (other): نُقل {count} ملف إلى مجلد لا تجري مزامنته الآن، فيبقى كل شيء في مكانه على الطرف الآخر: {file}

## `note.same_as_google_file`

- Note: A line under a preview or in a run's report. {file} is up to five names, separated by commas; {count} is how many there are.
- Values: count, file
- Fix: none
- English (one): {count} file on this device wasn't synced, because a Google file on Drive has the same name. Rename one of them, on Drive or here, and the next sync picks it up: {file}
- English (other): {count} files on this device weren't synced, because a Google file on Drive has the same name. Rename one of each, on Drive or here, and the next sync picks them up: {file}
- Arabic (zero): لم يبقَ أي ملف على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. غيّر اسم أحدهما على Drive أو هنا، وستشمله المزامنة التالية: {file}
- Arabic (one): بقي ملف واحد على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. غيّر اسم أحدهما على Drive أو هنا، وستشمله المزامنة التالية: {file}
- Arabic (two): بقي ملفان على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. غيّر اسم أحدهما على Drive أو هنا، وستشمله المزامنة التالية: {file}
- Arabic (few): بقيت {count} ملفات على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. غيّر اسم أحدهما على Drive أو هنا، وستشمله المزامنة التالية: {file}
- Arabic (many): بقي {count} ملفًا على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. غيّر اسم أحدهما على Drive أو هنا، وستشمله المزامنة التالية: {file}
- Arabic (other): بقي {count} ملف على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. غيّر اسم أحدهما على Drive أو هنا، وستشمله المزامنة التالية: {file}

## `note.same_as_google_file_mirror`

- Note: A line under a preview or in a run's report. {file} is up to five names, separated by commas; {count} is how many there are. The folder mirrors Drive.
- Values: count, file
- Fix: none
- English (one): {count} file on this device wasn't synced, because a Google file on Drive has the same name. This device follows Drive, so if the Google file goes or gets another name, the next sync moves the file here to the recycle bin: {file}
- English (other): {count} files on this device weren't synced, because a Google file on Drive has the same name. This device follows Drive, so if the Google file goes or gets another name, the next sync moves the file here to the recycle bin: {file}
- Arabic (zero): لم يبقَ أي ملف على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. هذا الجهاز يتبع Drive، فإذا حُذف ملف Google أو تغيّر اسمه، تنقل المزامنة التالية الملف الموجود هنا إلى سلة المحذوفات: {file}
- Arabic (one): بقي ملف واحد على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. هذا الجهاز يتبع Drive، فإذا حُذف ملف Google أو تغيّر اسمه، تنقل المزامنة التالية الملف الموجود هنا إلى سلة المحذوفات: {file}
- Arabic (two): بقي ملفان على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. هذا الجهاز يتبع Drive، فإذا حُذف ملف Google أو تغيّر اسمه، تنقل المزامنة التالية الملف الموجود هنا إلى سلة المحذوفات: {file}
- Arabic (few): بقيت {count} ملفات على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. هذا الجهاز يتبع Drive، فإذا حُذف ملف Google أو تغيّر اسمه، تنقل المزامنة التالية الملف الموجود هنا إلى سلة المحذوفات: {file}
- Arabic (many): بقي {count} ملفًا على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. هذا الجهاز يتبع Drive، فإذا حُذف ملف Google أو تغيّر اسمه، تنقل المزامنة التالية الملف الموجود هنا إلى سلة المحذوفات: {file}
- Arabic (other): بقي {count} ملف على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. هذا الجهاز يتبع Drive، فإذا حُذف ملف Google أو تغيّر اسمه، تنقل المزامنة التالية الملف الموجود هنا إلى سلة المحذوفات: {file}

## `note.same_as_google_file_download`

- Note: A line under a preview or in a run's report. {file} is up to five names, separated by commas; {count} is how many there are. The folder only downloads.
- Values: count, file
- Fix: none
- English (one): {count} file on this device wasn't synced, because a Google file on Drive has the same name. This folder only downloads, so nothing here is uploaded: {file}
- English (other): {count} files on this device weren't synced, because a Google file on Drive has the same name. This folder only downloads, so nothing here is uploaded: {file}
- Arabic (zero): لم يبقَ أي ملف على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. هذا المجلد للتنزيل فقط، فلا يُرفع منه شيء: {file}
- Arabic (one): بقي ملف واحد على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. هذا المجلد للتنزيل فقط، فلا يُرفع منه شيء: {file}
- Arabic (two): بقي ملفان على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. هذا المجلد للتنزيل فقط، فلا يُرفع منه شيء: {file}
- Arabic (few): بقيت {count} ملفات على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. هذا المجلد للتنزيل فقط، فلا يُرفع منه شيء: {file}
- Arabic (many): بقي {count} ملفًا على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. هذا المجلد للتنزيل فقط، فلا يُرفع منه شيء: {file}
- Arabic (other): بقي {count} ملف على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. هذا المجلد للتنزيل فقط، فلا يُرفع منه شيء: {file}

## `note.folder_same_as_google_file`

- Note: A line under a preview or in a run's report. {file} is up to five names, separated by commas; {count} is how many there are.
- Values: count, file
- Fix: none
- English (one): {count} folder on this device wasn't synced, because a Google file on Drive has the same name. It stays here as it is until the folder or the Google file has another name: {file}
- English (other): {count} folders on this device weren't synced, because a Google file on Drive has the same name. They stay here as they are until the folder or the Google file has another name: {file}
- Arabic (zero): لم يبقَ أي مجلد على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. يبقى هنا كما هو إلى أن يتغيّر اسم المجلد أو اسم ملف Google: {file}
- Arabic (one): بقي مجلد واحد على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. يبقى هنا كما هو إلى أن يتغيّر اسم المجلد أو اسم ملف Google: {file}
- Arabic (two): بقي مجلدان على هذا الجهاز دون مزامنة، لأن على Drive ملفَي Google بالاسمين نفسيهما. يبقيان هنا كما هما إلى أن يتغيّر اسم المجلد أو اسم ملف Google: {file}
- Arabic (few): بقيت {count} مجلدات على هذا الجهاز دون مزامنة، لأن على Drive ملفات Google بالأسماء نفسها. تبقى هنا كما هي إلى أن يتغيّر اسم المجلد أو اسم ملف Google: {file}
- Arabic (many): بقي {count} مجلدًا على هذا الجهاز دون مزامنة، لأن على Drive ملفات Google بالأسماء نفسها. تبقى هنا كما هي إلى أن يتغيّر اسم المجلد أو اسم ملف Google: {file}
- Arabic (other): بقي {count} مجلد على هذا الجهاز دون مزامنة، لأن على Drive ملفات Google بالأسماء نفسها. تبقى هنا كما هي إلى أن يتغيّر اسم المجلد أو اسم ملف Google: {file}

## `note.folder_same_as_google_file_mirror`

- Note: A line under a preview or in a run's report. {file} is up to five names, separated by commas; {count} is how many there are. The folder mirrors Drive.
- Values: count, file
- Fix: none
- English (one): {count} folder on this device wasn't synced, because a Google file on Drive has the same name. This device follows Drive, so if the Google file goes or gets another name, the next sync moves what is in the folder here to the recycle bin: {file}
- English (other): {count} folders on this device weren't synced, because a Google file on Drive has the same name. This device follows Drive, so if the Google file goes or gets another name, the next sync moves what is in the folder here to the recycle bin: {file}
- Arabic (zero): لم يبقَ أي مجلد على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. هذا الجهاز يتبع Drive، فإذا حُذف ملف Google أو تغيّر اسمه، تنقل المزامنة التالية ما في المجلد هنا إلى سلة المحذوفات: {file}
- Arabic (one): بقي مجلد واحد على هذا الجهاز دون مزامنة، لأن على Drive ملف Google بالاسم نفسه. هذا الجهاز يتبع Drive، فإذا حُذف ملف Google أو تغيّر اسمه، تنقل المزامنة التالية ما في المجلد هنا إلى سلة المحذوفات: {file}
- Arabic (two): بقي مجلدان على هذا الجهاز دون مزامنة، لأن على Drive ملفَي Google بالاسمين نفسيهما. هذا الجهاز يتبع Drive، فإذا حُذف ملف Google أو تغيّر اسمه، تنقل المزامنة التالية ما في المجلد هنا إلى سلة المحذوفات: {file}
- Arabic (few): بقيت {count} مجلدات على هذا الجهاز دون مزامنة، لأن على Drive ملفات Google بالأسماء نفسها. هذا الجهاز يتبع Drive، فإذا حُذف ملف Google أو تغيّر اسمه، تنقل المزامنة التالية ما في المجلد هنا إلى سلة المحذوفات: {file}
- Arabic (many): بقي {count} مجلدًا على هذا الجهاز دون مزامنة، لأن على Drive ملفات Google بالأسماء نفسها. هذا الجهاز يتبع Drive، فإذا حُذف ملف Google أو تغيّر اسمه، تنقل المزامنة التالية ما في المجلد هنا إلى سلة المحذوفات: {file}
- Arabic (other): بقي {count} مجلد على هذا الجهاز دون مزامنة، لأن على Drive ملفات Google بالأسماء نفسها. هذا الجهاز يتبع Drive، فإذا حُذف ملف Google أو تغيّر اسمه، تنقل المزامنة التالية ما في المجلد هنا إلى سلة المحذوفات: {file}

## `note.waits_for_google_file`

- Note: A line under a preview or in a run's report. {file} is up to five names, separated by commas; {count} is how many there are.
- Values: count, file
- Fix: none
- English (one): {count} file on this device waits for a later sync, because the Google file with the same name is no longer in its place on Drive but its copy is still here: {file}
- English (other): {count} files on this device wait for a later sync, because the Google file with the same name is no longer in its place on Drive but its copy is still here: {file}
- Arabic (zero): لا ينتظر أي ملف مزامنة لاحقة، لأن ملف Google الذي يحمل الاسم نفسه لم يعد في مكانه على Drive ونسخته ما زالت هنا: {file}
- Arabic (one): ينتظر ملف واحد مزامنة لاحقة، لأن ملف Google الذي يحمل الاسم نفسه لم يعد في مكانه على Drive ونسخته ما زالت هنا: {file}
- Arabic (two): ينتظر ملفان مزامنة لاحقة، لأن ملف Google الذي يحمل الاسم نفسه لم يعد في مكانه على Drive ونسخته ما زالت هنا: {file}
- Arabic (few): تنتظر {count} ملفات مزامنة لاحقة، لأن ملف Google الذي يحمل الاسم نفسه لم يعد في مكانه على Drive ونسخته ما زالت هنا: {file}
- Arabic (many): ينتظر {count} ملفًا مزامنة لاحقة، لأن ملف Google الذي يحمل الاسم نفسه لم يعد في مكانه على Drive ونسخته ما زالت هنا: {file}
- Arabic (other): ينتظر {count} ملف مزامنة لاحقة، لأن ملف Google الذي يحمل الاسم نفسه لم يعد في مكانه على Drive ونسخته ما زالت هنا: {file}

## `note.same_name_twice`

- Note: A line under a preview or in a run's report. {file} is up to five names, separated by commas; {count} is how many there are.
- Values: count, file
- Fix: none
- English (one): {count} name wasn't synced, because one folder has the same name twice, with only capital letters, accents or special characters different. Rename one of each, and the next sync picks them up: {file}
- English (other): {count} names weren't synced, because one folder has the same name twice, with only capital letters, accents or special characters different. Rename one of each, and the next sync picks them up: {file}
- Arabic (zero): لم يبقَ أي اسم دون مزامنة، لأن في المجلد الواحد الاسم نفسه مرتين، ولا يختلفان إلا في حالة الأحرف أو التشكيل أو الرموز الخاصة. غيّر أحد الاسمين، وستشملهما المزامنة التالية: {file}
- Arabic (one): بقي اسم واحد دون مزامنة، لأن في المجلد الواحد الاسم نفسه مرتين، ولا يختلفان إلا في حالة الأحرف أو التشكيل أو الرموز الخاصة. غيّر أحد الاسمين، وستشملهما المزامنة التالية: {file}
- Arabic (two): بقي اسمان دون مزامنة، لأن في المجلد الواحد الاسم نفسه مرتين، ولا يختلفان إلا في حالة الأحرف أو التشكيل أو الرموز الخاصة. غيّر أحد الاسمين، وستشملهما المزامنة التالية: {file}
- Arabic (few): بقيت {count} أسماء دون مزامنة، لأن في المجلد الواحد الاسم نفسه مرتين، ولا يختلفان إلا في حالة الأحرف أو التشكيل أو الرموز الخاصة. غيّر أحد الاسمين، وستشملهما المزامنة التالية: {file}
- Arabic (many): بقي {count} اسمًا دون مزامنة، لأن في المجلد الواحد الاسم نفسه مرتين، ولا يختلفان إلا في حالة الأحرف أو التشكيل أو الرموز الخاصة. غيّر أحد الاسمين، وستشملهما المزامنة التالية: {file}
- Arabic (other): بقي {count} اسم دون مزامنة، لأن في المجلد الواحد الاسم نفسه مرتين، ولا يختلفان إلا في حالة الأحرف أو التشكيل أو الرموز الخاصة. غيّر أحد الاسمين، وستشملهما المزامنة التالية: {file}

## `note.agent_changes`

- Note: A line under a preview or in a run's report. {file} is up to five names, separated by commas; {count} is how many there are.
- Values: count, file
- Fix: `review`
- English (one): An agent's changes to {count} item wait until you accept or revert them: {file}
- English (other): An agent's changes to {count} items wait until you accept or revert them: {file}
- Arabic (zero): لا تغييرات من وكيل تنتظر قرارك: {file}
- Arabic (one): تغييرات أجراها وكيل على عنصر واحد تنتظر أن تقبلها أو تتراجع عنها: {file}
- Arabic (two): تغييرات أجراها وكيل على عنصرين تنتظر أن تقبلها أو تتراجع عنها: {file}
- Arabic (few): تغييرات أجراها وكيل على {count} عناصر تنتظر أن تقبلها أو تتراجع عنها: {file}
- Arabic (many): تغييرات أجراها وكيل على {count} عنصرًا تنتظر أن تقبلها أو تتراجع عنها: {file}
- Arabic (other): تغييرات أجراها وكيل على {count} عنصر تنتظر أن تقبلها أو تتراجع عنها: {file}

## `note.may_hold_google_copy`

- Note: A line under a preview or in a run's report. {file} is the name of the file on this device. {other} is the Google file.
- Values: file, other
- Fix: none
- English: {file} may hold a copy of the Google file {other} that an earlier version of Wasl saved over it. If it isn't the real file, restore it from Drive's version history, which goes back 30 days.
- Arabic: قد يحتوي {file} على نسخة من ملف Google {other} حفظها إصدار سابق من وصل فوقه. إذا لم يكن الملف الأصلي، فاستعده من سجل الإصدارات في Drive الذي يحتفظ بآخر 30 يومًا.

## `note.google_copy_changed_here`

- Note: A line under a preview or in a run's report. {file} is up to five names, separated by commas; {count} is how many there are. The folder doesn't save copies of Google files any more, but the old ones are still here.
- Values: count, file
- Fix: none
- English (one): {count} file on this device wasn't synced, because it is where Wasl saved a copy of a Google file, and its content is different now. It stays here as it is. If it is a file of your own, give it another name and the next sync picks it up: {file}
- English (other): {count} files on this device weren't synced, because they are where Wasl saved copies of Google files, and their content is different now. They stay here as they are. If one is a file of your own, give it another name and the next sync picks it up: {file}
- Arabic (zero): لم يبقَ أي ملف على هذا الجهاز دون مزامنة، لأن مكانه لنسخة حفظها وصل من ملف Google، ومحتواه الآن مختلف. يبقى هنا كما هو. إن كان ملفًا من ملفاتك فغيّر اسمه وستشمله المزامنة: {file}
- Arabic (one): بقي ملف واحد على هذا الجهاز دون مزامنة، لأن مكانه لنسخة حفظها وصل من ملف Google، ومحتواه الآن مختلف. يبقى هنا كما هو. إن كان ملفًا من ملفاتك فغيّر اسمه وستشمله المزامنة: {file}
- Arabic (two): بقي ملفان على هذا الجهاز دون مزامنة، لأن مكانهما لنسختين حفظهما وصل من ملفات Google، ومحتواهما الآن مختلف. يبقيان هنا كما هما. إن كان أحدهما ملفًا من ملفاتك فغيّر اسمه وستشمله المزامنة: {file}
- Arabic (few): بقيت {count} ملفات على هذا الجهاز دون مزامنة، لأن مكانها لنسخ حفظها وصل من ملفات Google، ومحتواها الآن مختلف. تبقى هنا كما هي. إن كان أحدها ملفًا من ملفاتك فغيّر اسمه وستشمله المزامنة: {file}
- Arabic (many): بقي {count} ملفًا على هذا الجهاز دون مزامنة، لأن مكانها لنسخ حفظها وصل من ملفات Google، ومحتواها الآن مختلف. تبقى هنا كما هي. إن كان أحدها ملفًا من ملفاتك فغيّر اسمه وستشمله المزامنة: {file}
- Arabic (other): بقي {count} ملف على هذا الجهاز دون مزامنة، لأن مكانها لنسخ حفظها وصل من ملفات Google، ومحتواها الآن مختلف. تبقى هنا كما هي. إن كان أحدها ملفًا من ملفاتك فغيّر اسمه وستشمله المزامنة: {file}

## `note.google_copies_replaced`

- Note: A line in a run's report. {file} is up to five names, separated by commas; {count} is how many there are.
- Values: count, file
- Fix: none
- English (one): {count} old copy of a Google file was replaced, because a file on Drive now has its name. The old copy is in the recycle bin: {file}
- English (other): {count} old copies of Google files were replaced, because files on Drive now have their names. The old copies are in the recycle bin: {file}
- Arabic (zero): لم تُستبدل أي نسخة قديمة من ملفات Google: {file}
- Arabic (one): استُبدلت نسخة قديمة واحدة من ملف Google، لأن ملفًا على Drive يحمل اسمها الآن. النسخة القديمة في سلة المحذوفات: {file}
- Arabic (two): استُبدلت نسختان قديمتان من ملفات Google، لأن ملفين على Drive يحملان اسميهما الآن. النسختان القديمتان في سلة المحذوفات: {file}
- Arabic (few): استُبدلت {count} نسخ قديمة من ملفات Google، لأن ملفات على Drive تحمل أسماءها الآن. النسخ القديمة في سلة المحذوفات: {file}
- Arabic (many): استُبدلت {count} نسخة قديمة من ملفات Google، لأن ملفات على Drive تحمل أسماءها الآن. النسخ القديمة في سلة المحذوفات: {file}
- Arabic (other): استُبدلت {count} نسخة قديمة من ملفات Google، لأن ملفات على Drive تحمل أسماءها الآن. النسخ القديمة في سلة المحذوفات: {file}

## `note.google_copy_own_file`

- Note: A line in the report of a restore. {file} is up to five names, separated by commas; {count} is how many there are.
- Values: count, file
- Fix: none
- English (one): {count} Google file couldn't be put back in its place on Drive. Its copy on this device is an ordinary file of yours from now on, and syncs like one: {file}
- English (other): {count} Google files couldn't be put back in their place on Drive. Their copies on this device are ordinary files of yours from now on, and sync like them: {file}
- Arabic (zero): لم تتعذّر إعادة أي ملف Google إلى مكانه على Drive. نسخته على هذا الجهاز صارت ملفًا عاديًا من ملفاتك، وتُزامَن مثلها: {file}
- Arabic (one): تعذّرت إعادة ملف Google واحد إلى مكانه على Drive. نسخته على هذا الجهاز صارت ملفًا عاديًا من ملفاتك، وتُزامَن مثلها: {file}
- Arabic (two): تعذّرت إعادة ملفَي Google إلى مكانهما على Drive. نسختاهما على هذا الجهاز صارتا ملفين عاديين من ملفاتك، وتُزامَنان مثلها: {file}
- Arabic (few): تعذّرت إعادة {count} ملفات Google إلى أماكنها على Drive. نسخها على هذا الجهاز صارت ملفات عادية من ملفاتك، وتُزامَن مثلها: {file}
- Arabic (many): تعذّرت إعادة {count} ملفًا من ملفات Google إلى أماكنها على Drive. نسخها على هذا الجهاز صارت ملفات عادية من ملفاتك، وتُزامَن مثلها: {file}
- Arabic (other): تعذّرت إعادة {count} ملف من ملفات Google إلى أماكنها على Drive. نسخها على هذا الجهاز صارت ملفات عادية من ملفاتك، وتُزامَن مثلها: {file}

## `note.google_copy_goes_mirror`

- Note: A line in the report of a restore. {file} is up to five names, separated by commas; {count} is how many there are.
- Values: count, file
- Fix: none
- English (one): {count} Google file couldn't be put back in its place on Drive. This folder mirrors Drive, so the next sync moves its copy on this device to the recycle bin. To keep it, copy it out of the folder first: {file}
- English (other): {count} Google files couldn't be put back in their place on Drive. This folder mirrors Drive, so the next sync moves their copies on this device to the recycle bin. To keep them, copy them out of the folder first: {file}
- Arabic (zero): لم تتعذّر إعادة أي ملف Google إلى مكانه على Drive. هذا المجلد نسخة مطابقة لما على Drive، فتنقل المزامنة التالية نسخته على هذا الجهاز إلى سلة المحذوفات. للاحتفاظ بها، انسخها خارج المجلد أولًا: {file}
- Arabic (one): تعذّرت إعادة ملف Google واحد إلى مكانه على Drive. هذا المجلد نسخة مطابقة لما على Drive، فتنقل المزامنة التالية نسخته على هذا الجهاز إلى سلة المحذوفات. للاحتفاظ بها، انسخها خارج المجلد أولًا: {file}
- Arabic (two): تعذّرت إعادة ملفَي Google إلى مكانهما على Drive. هذا المجلد نسخة مطابقة لما على Drive، فتنقل المزامنة التالية نسختيهما على هذا الجهاز إلى سلة المحذوفات. للاحتفاظ بهما، انسخهما خارج المجلد أولًا: {file}
- Arabic (few): تعذّرت إعادة {count} ملفات Google إلى أماكنها على Drive. هذا المجلد نسخة مطابقة لما على Drive، فتنقل المزامنة التالية نسخها على هذا الجهاز إلى سلة المحذوفات. للاحتفاظ بها، انسخها خارج المجلد أولًا: {file}
- Arabic (many): تعذّرت إعادة {count} ملفًا من ملفات Google إلى أماكنها على Drive. هذا المجلد نسخة مطابقة لما على Drive، فتنقل المزامنة التالية نسخها على هذا الجهاز إلى سلة المحذوفات. للاحتفاظ بها، انسخها خارج المجلد أولًا: {file}
- Arabic (other): تعذّرت إعادة {count} ملف من ملفات Google إلى أماكنها على Drive. هذا المجلد نسخة مطابقة لما على Drive، فتنقل المزامنة التالية نسخها على هذا الجهاز إلى سلة المحذوفات. للاحتفاظ بها، انسخها خارج المجلد أولًا: {file}

## `note.google_copy_own_file_bin`

- Note: A line in the report of a restore. {file} is up to five names, separated by commas; {count} is how many there are.
- Values: count, file
- Fix: none
- English (one): {count} Google file couldn't be put back in its place on Drive, and may still be in Drive's bin. Its copy on this device is an ordinary file of yours from now on, and syncs like one. If you restore the Google file on Drive yourself, Wasl saves a new copy beside the old one: {file}
- English (other): {count} Google files couldn't be put back in their place on Drive, and may still be in Drive's bin. Their copies on this device are ordinary files of yours from now on, and sync like them. If you restore a Google file on Drive yourself, Wasl saves a new copy beside the old one: {file}
- Arabic (zero): لم تتعذّر إعادة أي ملف Google إلى مكانه على Drive، وقد يكون ما زال في سلة محذوفات Drive. نسخته على هذا الجهاز صارت ملفًا عاديًا من ملفاتك، وتُزامَن مثلها. إذا استعدت ملف Google بنفسك على Drive، يحفظ وصل نسخة جديدة منه بجانب القديمة: {file}
- Arabic (one): تعذّرت إعادة ملف Google واحد إلى مكانه على Drive، وقد يكون ما زال في سلة محذوفات Drive. نسخته على هذا الجهاز صارت ملفًا عاديًا من ملفاتك، وتُزامَن مثلها. إذا استعدت ملف Google بنفسك على Drive، يحفظ وصل نسخة جديدة منه بجانب القديمة: {file}
- Arabic (two): تعذّرت إعادة ملفَي Google إلى مكانهما على Drive، وقد يكونان ما زالا في سلة محذوفات Drive. نسختاهما على هذا الجهاز صارتا ملفين عاديين من ملفاتك، وتُزامَنان مثلها. إذا استعدت ملف Google بنفسك على Drive، يحفظ وصل نسخة جديدة منه بجانب القديمة: {file}
- Arabic (few): تعذّرت إعادة {count} ملفات Google إلى أماكنها على Drive، وقد تكون ما زالت في سلة محذوفات Drive. نسخها على هذا الجهاز صارت ملفات عادية من ملفاتك، وتُزامَن مثلها. إذا استعدت ملف Google بنفسك على Drive، يحفظ وصل نسخة جديدة منه بجانب القديمة: {file}
- Arabic (many): تعذّرت إعادة {count} ملفًا من ملفات Google إلى أماكنها على Drive، وقد تكون ما زالت في سلة محذوفات Drive. نسخها على هذا الجهاز صارت ملفات عادية من ملفاتك، وتُزامَن مثلها. إذا استعدت ملف Google بنفسك على Drive، يحفظ وصل نسخة جديدة منه بجانب القديمة: {file}
- Arabic (other): تعذّرت إعادة {count} ملف من ملفات Google إلى أماكنها على Drive، وقد تكون ما زالت في سلة محذوفات Drive. نسخها على هذا الجهاز صارت ملفات عادية من ملفاتك، وتُزامَن مثلها. إذا استعدت ملف Google بنفسك على Drive، يحفظ وصل نسخة جديدة منه بجانب القديمة: {file}

## `note.google_copy_edited_binned`

- Note: A line under a preview or in a run's report. {file} is the name of the file on this device.
- Values: file
- Fix: none
- English: {file} is a copy of a Google file, and it was edited on this device. Such edits can't go back to Drive, so the edited copy goes to the recycle bin and the Drive version is saved again.
- Arabic: عُدّل {file} على هذا الجهاز، وهو نسخة من ملف Google. لا يمكن رفع هذا التعديل إلى Drive، لذلك تنتقل النسخة المعدّلة إلى سلة المحذوفات وتُحفظ نسخة Drive من جديد.

## `note.google_copy_edited_name_taken`

- Note: A line under a preview or in a run's report. {file} is the name of the file on this device. {other} is the new copy.
- Values: file, other
- Fix: none
- English: {file} is a copy of a Google file, and it was edited on this device. Such edits can't go back to Drive, so the Drive version is saved as {other}. The edited copy stays, unless another file takes its name here: then it goes to the recycle bin.
- Arabic: عُدّل {file} على هذا الجهاز، وهو نسخة من ملف Google. لا يمكن رفع هذا التعديل إلى Drive، لذلك تُحفظ نسخة Drive باسم {other}. تبقى النسخة المعدّلة، إلا إذا أخذ ملف آخر اسمها هنا، فتنتقل عندها إلى سلة المحذوفات.

## `note.google_copy_edited_mirror`

- Note: A line under a preview or in a run's report. {file} is the name of the file on this device. {other} is the new copy.
- Values: file, other
- Fix: none
- English: {file} is a copy of a Google file, and it was edited on this device. Such edits can't go back to Drive, so the Drive version is saved as {other}. This device follows Drive, so the next sync moves the edited copy to the recycle bin.
- Arabic: عُدّل {file} على هذا الجهاز، وهو نسخة من ملف Google. لا يمكن رفع هذا التعديل إلى Drive، لذلك تُحفظ نسخة Drive باسم {other}. هذا الجهاز يتبع Drive، فتنقل المزامنة التالية النسخة المعدّلة إلى سلة المحذوفات.

## `note.google_copy_edited_kept`

- Note: A line under a preview or in a run's report. {file} is the name of the file on this device. {other} is the new copy.
- Values: file, other
- Fix: none
- English: {file} is a copy of a Google file, and it was edited on this device. Such edits can't go back to Drive, so the edited copy stays as a file of its own and the Drive version is saved as {other}.
- Arabic: عُدّل {file} على هذا الجهاز، وهو نسخة من ملف Google. لا يمكن رفع هذا التعديل إلى Drive، لذلك تبقى النسخة المعدّلة ملفًا مستقلًا وتُحفظ نسخة Drive باسم {other}.

## `note.changed_since_planned`

- Note: A line under a run between devices. {file} is up to five names, separated by commas; {count} is how many there are.
- Values: count, file
- Fix: none
- English (one): {count} file changed on this device while Wasl was getting ready, so Wasl left it alone until the next sync: {file}
- English (other): {count} files changed on this device while Wasl was getting ready, so Wasl left them alone until the next sync: {file}
- Arabic (zero): لم يتغير أي ملف على هذا الجهاز أثناء تحضير المزامنة، فتأجل ذلك إلى المزامنة التالية: {file}
- Arabic (one): تغيّر ملف واحد على هذا الجهاز أثناء تحضير المزامنة، فتأجل ذلك إلى المزامنة التالية: {file}
- Arabic (two): تغيّر ملفان على هذا الجهاز أثناء تحضير المزامنة، فتأجل ذلك إلى المزامنة التالية: {file}
- Arabic (few): تغيّرت {count} ملفات على هذا الجهاز أثناء تحضير المزامنة، فتأجل ذلك إلى المزامنة التالية: {file}
- Arabic (many): تغيّر {count} ملفًا على هذا الجهاز أثناء تحضير المزامنة، فتأجل ذلك إلى المزامنة التالية: {file}
- Arabic (other): تغيّر {count} ملف على هذا الجهاز أثناء تحضير المزامنة، فتأجل ذلك إلى المزامنة التالية: {file}

## `note.cant_hold_names`

- Note: A line under a preview between devices. {file} is up to five names, separated by commas; {count} is how many there are.
- Values: count, file
- Fix: none
- English (one): This device can't hold this name, so it is left out: {file}
- English (other): This device can't hold these names, so they are left out: {file}
- Arabic (zero): لا يوجد اسم لا يستطيع هذا الجهاز حفظه: {file}
- Arabic (one): لا يستطيع هذا الجهاز حفظ هذا الاسم، لذلك يُترك خارج المزامنة: {file}
- Arabic (two): لا يستطيع هذا الجهاز حفظ هذين الاسمين، لذلك يُتركان خارج المزامنة: {file}
- Arabic (few): لا يستطيع هذا الجهاز حفظ هذه الأسماء، لذلك تُترك خارج المزامنة: {file}
- Arabic (many): لا يستطيع هذا الجهاز حفظ هذه الأسماء، لذلك تُترك خارج المزامنة: {file}
- Arabic (other): لا يستطيع هذا الجهاز حفظ هذه الأسماء، لذلك تُترك خارج المزامنة: {file}

## `note.other_device_partly_compared`

- Note: A line under a preview between devices that holds more items than one preview reads. {other} is how many were compared; {count} is how many here are not counted.
- Values: count, other
- Fix: none
- English (one): Only the first {other} items on the other device were compared. {count} more item here isn't counted.
- English (other): Only the first {other} items on the other device were compared. {count} more items here aren't counted.
- Arabic (zero): قورنت أول {other} من العناصر على الجهاز الآخر فقط. لا عناصر أخرى هنا خارج العدّ.
- Arabic (one): قورنت أول {other} من العناصر على الجهاز الآخر فقط. عنصر واحد آخر هنا غير محسوب.
- Arabic (two): قورنت أول {other} من العناصر على الجهاز الآخر فقط. عنصران آخران هنا غير محسوبين.
- Arabic (few): قورنت أول {other} من العناصر على الجهاز الآخر فقط. {count} عناصر أخرى هنا غير محسوبة.
- Arabic (many): قورنت أول {other} من العناصر على الجهاز الآخر فقط. {count} عنصرًا آخر هنا غير محسوب.
- Arabic (other): قورنت أول {other} من العناصر على الجهاز الآخر فقط. {count} عنصر آخر هنا غير محسوب.

## `wait.start_there_first`

- Note: A line under a preview between devices: wait for the other device, then look again. {device} is its name.
- Values: device
- Fix: `retry`
- English: {device} reports no files in this folder yet. If the folder waits for its preview there, start it there first, then look here again.
- Arabic: لا يذكر {device} أي ملفات في هذا المجلد بعد. إن كان المجلد ينتظر معاينته هناك، فابدأه هناك أولًا، ثم انظر هنا من جديد.

## `wait.not_started_there`

- Note: A line under a preview between devices when this device has no files in the folder: the other device still waits for its own preview, so what it has isn't known here. {device} is its name.
- Values: device
- Fix: `retry`
- English: {device} hasn't started this folder yet, so its files aren't listed here. Start the folder on {device} too.
- Arabic: لم يبدأ {device} هذا المجلد بعد، لذلك لا تظهر ملفاته هنا. ابدأ المجلد على {device} أيضًا.

## `wait.conditions_there`

- Note: A line under a preview between devices: the other device sends nothing of the folder while the conditions set there (Wi-Fi, charging, battery, VPN) don't hold, so what it has isn't known here. {device} is its name.
- Values: device
- Fix: `retry`
- English: {device} waits until this folder's conditions there are met, such as Wi-Fi or charging, so its files aren't listed here yet.
- Arabic: ينتظر {device} أن تتحقق شروط هذا المجلد لديه، مثل Wi-Fi أو الشحن، لذلك لا تظهر ملفاته هنا بعد.

## `wait.not_compared_yet`

- Note: A line under a preview between devices: the other device still waits for its own preview, so the files here aren't counted as to be sent to it. {device} is its name; {count} is how many files are here.
- Values: count, device
- Fix: `retry`
- English (one): {device} still waits for its preview of this folder, so the one file here isn't compared with it yet. Files that are the same on both aren't copied again. Start the folder on either device first.
- English (other): {device} still waits for its preview of this folder, so the {count} files here aren't compared with it yet. Files that are the same on both aren't copied again. Start the folder on either device first.
- Arabic (zero): لا يزال {device} ينتظر معاينته لهذا المجلد، ولا ملفات هنا للمقارنة. ابدأ المجلد على أيٍّ من الجهازين أولًا.
- Arabic (one): لا يزال {device} ينتظر معاينته لهذا المجلد، لذلك لم يُقارَن معه بعد الملف الموجود هنا. الملفات المتطابقة على الجهازين لا تُنسخ من جديد. ابدأ المجلد على أيٍّ من الجهازين أولًا.
- Arabic (two): لا يزال {device} ينتظر معاينته لهذا المجلد، لذلك لم يُقارَن معه بعد الملفان الموجودان هنا. الملفات المتطابقة على الجهازين لا تُنسخ من جديد. ابدأ المجلد على أيٍّ من الجهازين أولًا.
- Arabic (few): لا يزال {device} ينتظر معاينته لهذا المجلد، لذلك لم تُقارَن معه بعد {count} ملفات موجودة هنا. الملفات المتطابقة على الجهازين لا تُنسخ من جديد. ابدأ المجلد على أيٍّ من الجهازين أولًا.
- Arabic (many): لا يزال {device} ينتظر معاينته لهذا المجلد، لذلك لم يُقارَن معه بعد {count} ملفًا موجودًا هنا. الملفات المتطابقة على الجهازين لا تُنسخ من جديد. ابدأ المجلد على أيٍّ من الجهازين أولًا.
- Arabic (other): لا يزال {device} ينتظر معاينته لهذا المجلد، لذلك لم يُقارَن معه بعد {count} ملف موجود هنا. الملفات المتطابقة على الجهازين لا تُنسخ من جديد. ابدأ المجلد على أيٍّ من الجهازين أولًا.

## `wait.start_on_that_device`

- Note: A line under a preview between devices: this folder is started here and the other device still waits for its own preview, so the files here aren't counted as to be sent to it. {device} is its name; {count} is how many files are here.
- Values: count, device
- Fix: `retry`
- English (one): {device} still waits for its preview of this folder, so the one file here isn't compared with it yet. Files that are the same on both aren't copied again. Start the folder on {device}.
- English (other): {device} still waits for its preview of this folder, so the {count} files here aren't compared with it yet. Files that are the same on both aren't copied again. Start the folder on {device}.
- Arabic (zero): لا يزال {device} ينتظر معاينته لهذا المجلد، ولا ملفات هنا للمقارنة. ابدأ المجلد على {device}.
- Arabic (one): لا يزال {device} ينتظر معاينته لهذا المجلد، لذلك لم يُقارَن معه بعد الملف الموجود هنا. الملفات المتطابقة على الجهازين لا تُنسخ من جديد. ابدأ المجلد على {device}.
- Arabic (two): لا يزال {device} ينتظر معاينته لهذا المجلد، لذلك لم يُقارَن معه بعد الملفان الموجودان هنا. الملفات المتطابقة على الجهازين لا تُنسخ من جديد. ابدأ المجلد على {device}.
- Arabic (few): لا يزال {device} ينتظر معاينته لهذا المجلد، لذلك لم تُقارَن معه بعد {count} ملفات موجودة هنا. الملفات المتطابقة على الجهازين لا تُنسخ من جديد. ابدأ المجلد على {device}.
- Arabic (many): لا يزال {device} ينتظر معاينته لهذا المجلد، لذلك لم يُقارَن معه بعد {count} ملفًا موجودًا هنا. الملفات المتطابقة على الجهازين لا تُنسخ من جديد. ابدأ المجلد على {device}.
- Arabic (other): لا يزال {device} ينتظر معاينته لهذا المجلد، لذلك لم يُقارَن معه بعد {count} ملف موجود هنا. الملفات المتطابقة على الجهازين لا تُنسخ من جديد. ابدأ المجلد على {device}.

## `wait.device_not_connected`

- Note: No preview yet, wait: the devices that sync the folder are not connected. {device} is their names, separated by commas.
- Values: device
- Fix: `retry`
- English: Not connected: {device}. Open Wasl there, then look again.
- Arabic: غير متصل: {device}. افتح وصل هناك، ثم انظر من جديد.

## `wait.device_no_answer`

- Note: No preview yet, wait: the device {device} is connected but couldn't answer, or the connection to it broke again and again.
- Values: folder, device
- Fix: `retry`
- English: Wasl couldn't finish comparing {folder} with {device}. Look again in a moment.
- Arabic: لم يتمكن وصل من إكمال مقارنة {folder} مع {device}. انظر من جديد بعد قليل.

## `wait.folder_not_accepted`

- Note: No preview yet, wait: a connected device has not accepted the folder. {device} is the names of the devices, separated by commas.
- Values: device
- Fix: `retry`
- English: Waiting for this folder to be accepted on {device}. Accept it there, then look again.
- Arabic: بانتظار قبول هذا المجلد على {device}. اقبله هناك، ثم انظر من جديد.

## `wait.already_syncing`

- Note: No preview yet, wait: the folder is syncing or saving.
- Values: folder
- Fix: `retry`
- English: {folder} is syncing right now. Look again when it finishes.
- Arabic: {folder} قيد المزامنة الآن. انظر من جديد عند انتهائها.

## `refused.no_device_for_folder`

- Note: No preview, and none will come until the person adds or picks a device.
- Values: none
- Fix: none
- English: This folder isn't offered to any device. Add a device, or offer it to one.
- Arabic: هذا المجلد غير معروض على أي جهاز. أضف جهازًا، أو اعرضه على أحد الأجهزة.

## `note.names_read_the_same`

- Note: A line under a run between devices. {file} is up to five names, separated by commas; {count} is how many there are.
- Values: count, file
- Fix: none
- English (one): {count} name wasn't synced, because your devices can't tell it apart from another name in the same folder. Rename one of them, and the next sync picks them up: {file}
- English (other): {count} names weren't synced, because your devices can't tell them apart from other names in the same folder. Rename one of each, and the next sync picks them up: {file}
- Arabic (zero): لم يبقَ أي اسم دون مزامنة، لأن أجهزتك لا تميّز بين الاسم واسم آخر في المجلد نفسه. غيّر أحد الاسمين، وستشملهما المزامنة التالية: {file}
- Arabic (one): بقي اسم واحد دون مزامنة، لأن أجهزتك لا تميّز بين الاسم واسم آخر في المجلد نفسه. غيّر أحد الاسمين، وستشملهما المزامنة التالية: {file}
- Arabic (two): بقي اسمان دون مزامنة، لأن أجهزتك لا تميّز بين الاسم واسم آخر في المجلد نفسه. غيّر أحد الاسمين، وستشملهما المزامنة التالية: {file}
- Arabic (few): بقيت {count} أسماء دون مزامنة، لأن أجهزتك لا تميّز بين الاسم واسم آخر في المجلد نفسه. غيّر أحد الاسمين، وستشملهما المزامنة التالية: {file}
- Arabic (many): بقي {count} اسمًا دون مزامنة، لأن أجهزتك لا تميّز بين الاسم واسم آخر في المجلد نفسه. غيّر أحد الاسمين، وستشملهما المزامنة التالية: {file}
- Arabic (other): بقي {count} اسم دون مزامنة، لأن أجهزتك لا تميّز بين الاسم واسم آخر في المجلد نفسه. غيّر أحد الاسمين، وستشملهما المزامنة التالية: {file}

## `vault.locked_files_set_aside`

- Note: A view of a vault was locked while it held changed files. {other} is the folder they are in.
- Values: other
- Fix: `unlock_vault`
- English: This vault is locked. Files you had changed in it were set aside on this computer without encryption, in {other}. Delete them when you no longer need them.
- Arabic: هذه الخزنة مقفلة. نُقلت الملفات التي عدّلتها فيها إلى {other} على هذا الحاسوب دون تشفير. احذفها عندما لا تعود بحاجة إليها.

## `vault.plain_folder`

- Note: A plain folder's Drive side turned out to be a vault. The run stopped before anything moved. {folder} is the synced folder.
- Values: folder
- Fix: none
- English: The Drive folder of {folder} is an encrypted vault, but {folder} isn't linked to it. Wasl synced nothing, so no file went up unencrypted. Remove {folder} from Wasl and add it again to sync through the vault.
- Arabic: مجلد Drive الخاص بـ {folder} خزنة مشفّرة، لكن {folder} غير مرتبط بها. لم يزامن وصل شيئًا، فلم يُرفع أي ملف دون تشفير. أزل {folder} من وصل ثم أضفه من جديد لتجري مزامنته عبر الخزنة.

## `vault.plain_folder_damaged`

- Note: A plain folder's Drive side turned out to be a folder with a vault.json that can't be read. The run stopped before anything moved. {folder} is the synced folder.
- Values: folder
- Fix: none
- English: The Drive folder of {folder} has a vault.json that is damaged or too large to read, so it may be an encrypted vault. Wasl synced nothing, so no file went up unencrypted. Check the folder on Drive.
- Arabic: في مجلد Drive الخاص بـ {folder} ملف vault.json تالف أو أكبر من أن يُقرأ، فقد يكون خزنة مشفّرة. لم يزامن وصل شيئًا، فلم يُرفع أي ملف دون تشفير. افحص المجلد على Drive.

## `vault.plain_folder_inside`

- Note: A plain folder's Drive side turned out to be around a vault. The run stopped before anything moved. {folder} is the synced folder. {other} is the folder inside.
- Values: folder, other
- Fix: none
- English: The folder {other}, inside the Drive folder of {folder}, is an encrypted vault. Wasl synced nothing, so no file went up unencrypted. Leave {other} out of {folder} and sync it as a vault of its own.
- Arabic: المجلد {other}، داخل مجلد Drive الخاص بـ {folder}، خزنة مشفّرة. لم يزامن وصل شيئًا، فلم يُرفع أي ملف دون تشفير. استثنِ {other} من {folder} وزامِنه كخزنة مستقلة.

## `reason.folder_removed_on_drive`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: This folder was removed on Drive
- Arabic: حُذف هذا المجلد من Drive

## `reason.mirror_folder_not_on_drive`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: This device follows Drive, and this folder isn't there
- Arabic: هذا الجهاز يتبع Drive، وهذا المجلد غير موجود هناك

## `reason.folder_kept_on_drive`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: Kept on Drive because it has new or changed files
- Arabic: بقي على Drive لأن فيه ملفات جديدة أو معدّلة

## `reason.folder_removed_here`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: This folder was removed on this device
- Arabic: حُذف هذا المجلد من هذا الجهاز

## `reason.mirror_folder_not_here`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: Drive follows this device, and this folder isn't here
- Arabic: يتبع Drive هذا الجهاز، وهذا المجلد غير موجود هنا

## `reason.google_file_replaced`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: A regular file took the place of this Google file on Drive
- Arabic: حلّ ملف عادي محل ملف Google هذا على Drive

## `reason.google_file_left_out`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: Google files in this folder aren't copied to this device
- Arabic: ملفات Google في هذا المجلد لا تُنسخ إلى هذا الجهاز

## `reason.google_file_removed`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: The Google file this copy was made from was removed on Drive
- Arabic: حُذف من Drive ملف Google الذي أُخذت منه هذه النسخة

## `reason.google_file_no_format`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: This kind of Google file can't be saved as a file on this device
- Arabic: لا يمكن حفظ هذا النوع من ملفات Google على هذا الجهاز

## `reason.google_copy_edited`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: The copy here was edited, so the Google file is saved here again
- Arabic: عُدّلت النسخة الموجودة هنا، لذلك يُحفظ ملف Google هنا من جديد

## `reason.google_file_changed`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: This Google file is new or changed on Drive
- Arabic: ملف Google هذا جديد أو معدّل على Drive

## `reason.size_limit`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: Larger than the size limit set for this folder
- Arabic: أكبر من حد الحجم المحدد لهذا المجلد

## `reason.new_on_drive`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: New on Drive
- Arabic: جديد على Drive

## `reason.new_here`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: New on this device
- Arabic: جديد على هذا الجهاز

## `reason.changed_on_drive`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: Changed on Drive
- Arabic: عُدّل على Drive

## `reason.deleted_on_drive`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: Deleted on Drive
- Arabic: حُذف من Drive

## `reason.deleted_on_drive_sent_again`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: Deleted on Drive, but this folder doesn't pass deletions on, so it is uploaded again
- Arabic: حُذف من Drive، لكن هذا المجلد لا ينقل الحذف، لذلك يُرفع من جديد

## `reason.missing_on_drive`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: Not on Drive
- Arabic: غير موجود على Drive

## `reason.changed_here`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: Changed on this device
- Arabic: عُدّل على هذا الجهاز

## `reason.deleted_here`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: Deleted on this device
- Arabic: حُذف من هذا الجهاز

## `reason.deleted_here_brought_back`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: Deleted on this device, but this folder doesn't pass deletions on, so it is downloaded again
- Arabic: حُذف من هذا الجهاز، لكن هذا المجلد لا ينقل الحذف، لذلك يُنزَّل من جديد

## `reason.changed_on_drive_after_delete`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: Changed on Drive after it was deleted here
- Arabic: عُدّل على Drive بعد حذفه من هنا

## `reason.new_or_changed_here`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: New or changed on this device
- Arabic: جديد أو معدّل على هذا الجهاز

## `reason.already_uploaded`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: Uploaded before and then deleted on Drive, so it isn't uploaded again
- Arabic: رُفع من قبل ثم حُذف من Drive، لذلك لا يُرفع مرة أخرى

## `reason.mirror_here`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: Drive follows this device, so this version is uploaded
- Arabic: يتبع Drive هذا الجهاز، لذلك تُرفع هذه النسخة

## `reason.mirror_here_over_drive`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: Drive follows this device, so this version replaces the change made on Drive
- Arabic: يتبع Drive هذا الجهاز، لذلك تحل هذه النسخة محل ما عُدّل على Drive

## `reason.mirror_missing_on_drive`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: Drive follows this device, and this file is missing there, so it is uploaded
- Arabic: يتبع Drive هذا الجهاز، وهذا الملف غير موجود هناك، لذلك يُرفع

## `reason.mirror_not_here`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: Drive follows this device, and this file isn't here
- Arabic: يتبع Drive هذا الجهاز، وهذا الملف غير موجود هنا

## `reason.new_or_changed_on_drive`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: New or changed on Drive
- Arabic: جديد أو معدّل على Drive

## `reason.already_downloaded`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: Downloaded before and then removed here, so it isn't downloaded again
- Arabic: نُزّل من قبل ثم حُذف من هنا، لذلك لا يُنزَّل مرة أخرى

## `reason.mirror_drive`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: This device follows Drive, so the Drive version is downloaded
- Arabic: هذا الجهاز يتبع Drive، لذلك تُنزَّل نسخة Drive

## `reason.mirror_drive_over_here`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: This device follows Drive, so the Drive version replaces the change made here
- Arabic: هذا الجهاز يتبع Drive، لذلك تحل نسخة Drive محل ما عُدّل هنا

## `reason.mirror_missing_here`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: This device follows Drive, and this file is missing here, so it is downloaded
- Arabic: هذا الجهاز يتبع Drive، وهذا الملف غير موجود هنا، لذلك يُنزَّل

## `reason.mirror_not_on_drive`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: This device follows Drive, and this file isn't there
- Arabic: هذا الجهاز يتبع Drive، وهذا الملف غير موجود هناك

## `reason.conflict_here_wins`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: Changed on both sides, and this folder keeps this device's version
- Arabic: عُدّل على الطرفين، وهذا المجلد يُبقي نسخة هذا الجهاز

## `reason.conflict_drive_wins`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: Changed on both sides, and this folder keeps the Drive version
- Arabic: عُدّل على الطرفين، وهذا المجلد يُبقي نسخة Drive

## `reason.conflict_here_newer`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: Changed on both sides, and the copy on this device is newer
- Arabic: عُدّل على الطرفين، والنسخة على هذا الجهاز أحدث

## `reason.conflict_drive_newer`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: Changed on both sides, and the copy on Drive is newer
- Arabic: عُدّل على الطرفين، والنسخة على Drive أحدث

## `reason.changed_on_both_sides`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: Changed on both sides, so Wasl left both copies as they are
- Arabic: عُدّل على الطرفين، لذلك ترك وصل النسختين كما هما

## `reason.restored_after_stop`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: Brought back instead of being deleted
- Arabic: أُعيد بدلًا من حذفه

## `reason.flagged_by_drive`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: Google Drive flagged this file as malware or spam, and only its owner can download it
- Arabic: صنّف Google Drive هذا الملف كبرنامج ضار أو محتوى مزعج، ولا يستطيع تنزيله إلا مالكه

## `reason.changed_on_drive_during_sync`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: Changed on Drive during this sync, so it wasn't uploaded. The next sync keeps both versions
- Arabic: عُدّل على Drive أثناء هذه المزامنة، لذلك لم يُرفع. ستُبقي المزامنة التالية النسختين

## `reason.deleted_while_uploading`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: Deleted on this device while it was uploading. The next sync treats it as deleted
- Arabic: حُذف من هذا الجهاز أثناء رفعه. ستعدّه المزامنة التالية محذوفًا

## `reason.changed_while_uploading`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: Changed while it was uploading. The next sync uploads the latest version
- Arabic: عُدّل أثناء رفعه. سترفع المزامنة التالية أحدث نسخة

## `reason.kept_changed_while_uploading`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: Kept on this device because it changed while it was uploading
- Arabic: بقي على هذا الجهاز لأنه عُدّل أثناء رفعه

## `reason.changed_while_downloading`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: Changed on Drive while it was downloading. The next sync downloads the latest version
- Arabic: عُدّل على Drive أثناء تنزيله. ستُنزّل المزامنة التالية أحدث نسخة

## `reason.folder_not_empty`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: This folder isn't empty on this device, so it was left in place
- Arabic: هذا المجلد ليس فارغًا على هذا الجهاز، لذلك بقي في مكانه

## `reason.changed_since_planned`

- Note: Why a preview or a run moves, deletes or skips one item; a short line beside its name.
- Values: none
- Fix: none
- English: Changed on this device while Wasl was getting ready. The next sync picks it up
- Arabic: عُدّل على هذا الجهاز أثناء تحضير المزامنة. ستشمله المزامنة التالية

## `reason.deleted_on_other_device`

- Note: Beside a file or folder in the first preview of a folder that syncs between devices.
- Values: none
- Fix: none
- English: Deleted on the other device
- Arabic: حُذف من الجهاز الآخر

## `reason.changed_on_other_device`

- Note: Beside a file in the preview of a folder that syncs between devices.
- Values: none
- Fix: none
- English: Changed on the other device
- Arabic: عُدّل على الجهاز الآخر

## `reason.new_on_other_device`

- Note: Beside a file in the preview of a folder that syncs between devices.
- Values: none
- Fix: none
- English: New on the other device
- Arabic: جديد على الجهاز الآخر

## `reason.deleted_here_changed_there`

- Note: Beside a file in the preview of a folder that syncs between devices.
- Values: none
- Fix: none
- English: Deleted here and changed on the other device, so it comes back
- Arabic: حُذف من هنا وعُدّل على الجهاز الآخر، فيعود

## `reason.same_name_two_spellings`

- Note: Beside a skipped item in the preview of a folder that syncs between devices.
- Values: none
- Fix: none
- English: The same name is spelled in two ways, so it doesn't sync until one is renamed
- Arabic: الاسم نفسه مكتوب بطريقتين، فلا يُزامَن حتى تُعاد تسمية أحدهما

## `reason.other`

- Note: A plan from a newer Wasl gave a reason this one has no words for.
- Values: none
- Fix: none
- English: A reason this version of Wasl doesn't know
- Arabic: سبب لا تعرفه هذه النسخة من وصل

# Suggested fixes

The words of each `fix` a run item or a status carries (`fix_words` on a run item). The fix
is typed; an app maps it to a button, and the CLI and agents use these sentences.

## `retry`

- English: Sync again to try once more.
- Arabic: زامِن مجددًا للمحاولة مرة أخرى.

## `sign_in_again`

- English: Sign in to your Google account again.
- Arabic: سجّل الدخول إلى حساب Google مجددًا.

## `open_folder`

- English: Open the folder and check it is there.
- Arabic: افتح المجلد وتأكد من وجوده.

## `open_storage_settings`

- English: Free some space in this device's storage settings.
- Arabic: حرّر بعض المساحة من إعدادات التخزين في هذا الجهاز.

## `open_drive_storage`

- English: Free some space in your Google Drive, then sync again.
- Arabic: حرّر بعض المساحة في Google Drive، ثم زامِن مجددًا.

## `open_to_rename`

- English: Rename the file, then sync again. Wasl never renames your files.
- Arabic: غيّر اسم الملف ثم زامِن مجددًا. لا يغيّر وصل أسماء ملفاتك أبدًا.

## `unlock_vault`

- English: Unlock the vault.
- Arabic: افتح قفل الخزنة.

## `grant_access_again`

- English: Give Wasl access to the folder again.
- Arabic: امنح وصل صلاحية الوصول إلى المجلد مجددًا.

## `update_wasl`

- English: Update Wasl.
- Arabic: حدّث وصل.

## `review`

- English: Review what is waiting for your decision.
- Arabic: راجع ما ينتظر قرارك.

