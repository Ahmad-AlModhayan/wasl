# Device sync (M4): design

This is how Wasl devices sync with each other directly, with or without Google Drive in the
middle (SRS §3.3 FR-C1–C8, §3.6 FR-N1–N12, FR-P2–P3). Wasl's own design; other tools were read for
research only. Each section names the crate that implements it.

## 1. Words

- **Device**: one install of Wasl (a phone, a computer). Identified by its Ed25519 public key.
- **Group**: the devices of one person, listed in a signed `group.json` in the Drive app-data
  folder of one Google account (FR-N3, FR-D5).
- **Pair** (as today) with a **route**: `drive` (today's behaviour), `drive_and_devices`, or
  `devices`; and a **reach**: `lan` or `lan_and_internet` (FR-P3).
- **Participant**: a device, or Drive, holding a copy of a pair's folder.

## 2. Identity and pairing (`wasl-net::identity`, `wasl-net::pairing`)

- First run creates an Ed25519 key pair (FR-N1). The private key lives in the OS keystore
  (Android Keystore-wrapped AES key encrypting the seed; Windows Credential Manager, macOS
  Keychain, Secret Service). **Device ID** = first 16 bytes of BLAKE3(public key), written as
  base32 in groups (`WASL-ABCD-EFGH-…`). Short ID (version vectors) = its first 8 bytes as u64.
- **Pairing** (FR-N2). The existing device shows a code: QR or 8 characters from a 32-symbol
  alphabet without look-alikes. It encodes `(device ID, a 20-byte one-time secret, addresses)`.
  The person can choose how the other device is to reach this one (`InviteDevice.find_by`, `FindBy`): automatic
  (the default: home addresses, then Tailscale's), home network, Tailscale, or a typed `ip:port`. The QR carries
  the addresses that fit, at most 8, in the format earlier releases read; the 8 characters carry none and do not
  change. A way that isn't there is refused before a code is made (`pair.tailscale_off`, `pair.not_at_home`,
  `pair.no_network`, `pair.bad_address`, `pair.address_too_far`).
  The new device connects (LAN, or a rendezvous offer through Drive when both use the same Google
  account) and both run a PAKE-free proof:
  1. Each side sends its public key and a random nonce over a TLS connection whose certificate is
     that key (§6); neither is trusted yet.
  2. Each side proves it knows the secret: `HMAC(secret, "wasl-pair" ‖ own pk ‖ peer pk ‖ nonces)`.
     A wrong code fails here, never adds anything (acceptance test).
  3. Both show **four confirmation words** from a 2048-word list, derived from
     `BLAKE3("wasl-words" ‖ sorted(pkA, pkB) ‖ secret)`. The person checks the words match on both
     screens and confirms on both. Only then does each add the other to `group.json`.
  The secret is single-use and expires after 10 minutes.

  Where it runs (M4): on the inviter's own device endpoint. While a code is open any key may
  complete a TLS handshake, but a gate answers a non-member nothing except pairing rounds, and
  trust is asked again before every request, so a stranger is cut off at its next request once the
  code closes. A device the group removed is disconnected at once (while a code is open it can connect
  again, only to be told that it was removed). The
  joiner pins the inviter's device ID from the code, and the key in the joiner's Hello must be
  the key it proved to TLS. The joiner drives the exchange in rounds (its messages and name; the
  inviter's messages back); once both people confirmed, the inviter adds it and returns every
  group operation, which the joiner adopts with the inviter as the trusted signer.

  **Typing the short code (as built).** The inviter shows the 8 characters beside the QR; the
  joiner types them (any case, dash and spaces optional, 0/O and 1/I folded). A typed code names no
  device, so while a pairing is open the inviter announces `_wasl-pair._udp` on the LAN (a random
  per-boot token and the port, nothing derived from the code; withdrawn when the pairing closes),
  and the joiner dials each device announcing it, with a fresh session each, until the proofs
  fit. Where discovery is blocked the person can give the inviter's address (`ip:port`), which is
  only a place to knock. A mistyped code uses up the invitation (one online guess), and the
  joiner tells the inviter, so its screen does not wait on a dead code. Because the joiner dials
  every device announcing a pairing, a typo can also use up another person's open code on the
  same network. A device that answers but never shows the words gets 15 seconds before the
  joiner moves on. The inviter's screen does not show an `ip:port`, so where discovery is off
  the address must come from elsewhere (the other device's network settings). The Drive rendezvous-file route for a typed code is not built. Failures are
  catalogue entries (`pair.bad_code`, `pair.wrong_code`, `pair.code_expired`, `pair.your_code_expired` on the
  device that showed the code, `pair.code_used`, `pair.this_needs_update`, `pair.other_needs_update`,
  `pair.not_found`, `pair.device_removed`, `pair.cancelled`, `pair.timed_out`, `pair.own_code`,
  `pair.other`), carried in `PairingStatus.failure`.

  **A removed device tries again.** If the group lists the joiner's key as removed, the inviter
  never adds that key back. On the first such attempt for an invitation, the inviter runs one
  proof check in a separate slot without changing the invitation's waiting state or consuming the
  code. If the removed device proves it holds the code, the inviter clears that slot, keeps the
  invitation open with the same code, and refuses with `pair.device_removed`. If the proof fails,
  times out, or aborts, the inviter burns and closes the invitation so a removed device gets at
  most one guess per code. The separate slot has no background timer: if the removed device drops
  off silently after the first round, the invitation stays open until the code expires (and a new
  device can still pair on it); the 30-second proof timeout burns and closes the invitation only if
  the removed device sends another round after 30 seconds. Any later attempt by a removed device on
  the same invitation is refused directly with `pair.device_removed` without sending another proof.
  On the joiner, the four words
  are not shown until its proof is accepted, so a removed device never flashes words before
  `pair.device_removed`. The joiner records the removal and starts over with a new key on its next
  start (wasl#13) only if the refusing device proved the pairing code, was pinned by a scanned QR
  code, or is still a member of the joiner's own group; an unproven short-code peer outside the
  group becomes `pair.other` without noting removal. Joining another group clears the note.

  **A removed device hears of it without pairing too (2026-12).** A member that refuses the key of a
  device its group removed says so to that device: it lets the handshake finish, waits for the hello,
  answers nothing and closes with code 5, where any other key is refused during the handshake as before.
  A connection that is open at the removal is closed with the same code. The refusal of a key nobody
  proved is the same for a member's, a removed one and an unknown one. The removed device believes the
  close only once the other end has confirmed the handshake, because before that anyone on the way could
  have sent it. Nothing else is said, and the group's operations are
  not sent. The removed device believes it only from a member that proved its own key, and not from one
  that turns out to be removed itself. Its folders then say `folder.device_removed`, the member that
  said it `device.removed_this_device`, and at the next start it takes a new key as above; the folders
  say `folder.device_removed_add` until it has a device again. A member that takes its calls after
  all takes back what it said. A device from before this hears a plain refusal, as before, and so does
  one that was added at the same moment as the device that added it was removed: it is on no list.

## 3. The group file (`wasl-net::group`)

**As built (2026-10):** members exchange operations directly: on every link, after the Hello, each run and every minute, a device sends its heads (`Request::Group`) and receives the operations it lacks, parents first; `GroupChanged` asks a member to do it now. Trust updates at once, so a removed device is cut off by every member that has heard of the removal.

**Group files (S2-1, `wasl-devices::board`, `wasl-net::rendezvous`):** for devices that are never online together, each device also writes every operation it holds to its own file in the app-data folder, `group/<group>-<device id>.json` (`<group>`: the first 32 hex digits of the genesis ID), a JSON array of signed operations, parents first, at most 1 MiB (the newest that fit). One file per writer because Drive has no compare-and-swap: a shared file would lose news. A device reads its members' files at start and every minute, by exact name only (never a removed device's or a stranger's), and takes them in through the same checks as operations sent over a link; it rewrites its own file within seconds of any change, and at every read also reads its own file back and writes it again if it differs (whoever holds the account's token, a removed device included, can overwrite or delete it). Only where Drive is already in use for device sync: some enabled pair has route `drive_and_devices`, or route `devices` with reach `lan_and_internet`, and a signed-in account (the first without a sign-in problem; devices on different accounts fall back to peer to peer). A person who keeps every device pair to the LAN sends nothing about the group (device names, keys) to Google. Groups without an account stay peer to peer.

The group is a set of signed operations in the app-data folder, `group/<id>.json`: `create` (the
first device), `add` and `remove`, each `{change, parents, signed_by, signature}`. `parents` are
the operations the signer had seen, so the operations form a graph, and every device holding the
same operations computes the same trusted set whatever order they arrived in. The signature is
Ed25519 over the canonical JSON (keys sorted, no whitespace) without `signature`; an operation's
ID is the BLAKE3 of its canonical JSON. Rules (FR-N3):
- An operation counts only if its signer is a member in its past (added there, not removed).
  Tampered, outsider-signed or second-`create` operations are refused.
- A removal is permanent; a removed device re-pairs with a new key.
- An addition by a device concurrent with that device's removal, or after it, does not count, so
  a device racing its own removal, or forging old parents later, can never stay or bring anyone
  in; devices it added before its removal stay.
- A removal concurrent with its signer's own removal still counts: two devices removing each
  other both leave (fail closed). A removed device can force a device that existed before its
  removal to re-pair, which is no more than it could do as a member.
- Operations that do not count are not stored, and each signer has a bounded share, so a removed
  device cannot fill the group.

**Removals by a device being removed (S2-2, decided 2026-10).** The rule above stays: a removal
concurrent with its signer's own removal counts. Voiding it would lose honest removals (a laptop
offline for a week removes an old tablet while the phone removes the laptop; the tablet would stay
trusted), and every exception tried (only the remover may be removed back; only the signer's
first such removal; only devices it added) depends on which removals count, so a removed device
can set removals against each other until the evaluation stops settling and its own removal is
the one left out. The bound is on reach instead: a device asks only members for operations and
reads only members' group files, so a removed device's forgeries reach only devices that have not
yet heard of its removal, a window the group files close within a minute for devices online on
the same account; anything it forges there costs at most a re-pair and never lets it stay or bring
anyone in. Each signer's new operations are also taken in at most 64 a minute
(`SignerThrottle`), whichever way they arrive; operations over the share come again at the next
exchange. An operation is charged only once its signature checks against the key its signer has
in the group (`GroupOps::screen`): one already kept or waiting for its parents costs nothing, a
forged one is dropped and charged to no one (so whoever can write a group file cannot use up a
member's share in its name), and one from a signer not known yet is charged to a single shared
bucket.

Without Drive (route `devices` only, no account) the group is
kept locally on each device and changed only by pairing.

## 4. The sync model: version vectors (`wasl-core::vv`, `wasl-core::nway`)

Today's planner compares two sides with one baseline. Device sync has N participants, so each
file version carries a **version vector** (FR-C4): a map from an index's short ID to a counter.

- **Local index** per pair on each device: for each key, `{hash (BLAKE3), size, mtime, vv,
  deleted, seq}`. `seq` is a per-device sequence number that grows with each change, so peers ask
  "what changed since seq N".
- **A new index** (a new pair, a pair pointed at another folder, a share accepted again after its
  pair was removed) starts its `seq` above every number this device used before, and counts its
  changes under a short ID of its own. Peers remember how far they read by pair and device, so they
  read the new index from its first change, whatever release they run, and a file in it that has
  the name of an earlier one is a conflict, not an older version.
- **A device on an earlier release** starts at 0 again when it accepts a share again. A peer reads it
  from the start when it finds nothing at or after the point it had read to, or was told meanwhile
  that the device doesn't share the pair. Two things stay as they were for an index
  started on the earlier release, and updating the device later doesn't repair them: changes are missed if its new count passed that point before the peer asked at all, and its own
  file with the name of an earlier one is taken for the older version (its content goes to the bin).
- **A local change** (scan finds size/mtime/hash differs from the index, FR-C1) increments this
  index's counter in the key's vv. A deletion keeps a tombstone (`deleted: true`) with its vv
  for 90 days, so a delete propagates instead of being undone by a peer that still has the file.
- **Comparing a key** between local `L` and remote `R` (FR-C5):
  - `R.vv` dominates (≥ everywhere, > somewhere): take R (download, delete or rename).
  - `L.vv` dominates or equal: nothing to do (the peer pulls from us).
  - Concurrent: if `L.hash == R.hash` (and both deleted or both present), **merge** vvs
    (element-wise max): no conflict copy. Otherwise a **conflict**: the pair's policy picks the
    winner deterministically on every device (newer mtime, then higher device ID), the loser is
    kept as a conflict copy, and the merged vv plus one tick of the resolving device dominates
    both, so every device resolves it the same way exactly once.
    The device that makes the copy writes the conflict down and asks its person which one to keep,
    as for a conflict with Drive; the others say nothing. It is settled by itself once one of the
    two files is deleted or renamed, on any device.
- **Renames and moves**: a key that disappears and a key that appears in the same scan with the
  same hash are one move; on a peer, a move whose content hash is already present locally is
  applied as a local rename (no transfer). On Drive the file id is stable across renames, so a
  rename on Drive is recognised by id (this fixes M3's "download the new name, bin the old one").
- **The version that wins is announced again.** A device whose version wins changes nothing, but
  gives its entry a new `seq`, so the device whose version lost reads it once more. It may have read
  past it while its own version still won, and then replaced or deleted that version.
- **A deletion that loses to an edit is forgotten**, not merged, when the edit came from what was deleted:
  the device takes the edit's version as it is. Merged, the file could not be deleted where it was edited
  before that device had read of the merge: the deletion seemed not to know the file, and it came back
  (#126). To keep two versions one device makes of a file apart, its counter then goes by the index's `seq`;
  a deletion has just one more than what it deleted, which is how the others tell what that was. An earlier
  release still merges, and the devices end the same with one in the group.
- **Folders.** An edit wins over a deletion, so an edited file brings the folders it is in back on
  every device; the rest of the folder stays deleted. A deleted folder that still holds
  something on one device stays, as a version made after the deletion, and is judged only when
  nothing in it waits. That goes for items the rules leave out too: the folder comes back on the
  others, empty. A file put where a folder has to stay is kept beside it as a conflict copy.
- **A pull that is stopped.** Before a pull puts anything where something was deleted here, it notes
  down what (a setting, `arriving:<pair>`), and drops the note once the index is saved. A scan that
  finds the note records the files that had arrived as the versions they are, and removes the folders
  made for what had not. Otherwise both would look new here, and undo a deletion made elsewhere since.
  A folder like that which a program has open can't be removed yet. It stays noted (`unused:<pair>`),
  and every scan leaves it out and tries again. It is given up, and counts like any other folder, once
  something is in it, once a folder is there again for the other devices and no step for it waits here,
  or after a day. When another device has that folder again, it arrives in the empty one's place.
- **What a pull leaves.** A step that waits for something the same pull deals with later is tried once
  more at its end. What is left then (a file open in a program, say) makes the folder run again by
  itself after 15 seconds, then after twice as long each time while nothing arrives, six times at most.
  After that its interval is left. Two spellings of one name don't count: a person has to rename one.
- **What can't be read.** A file or folder that can't be read counts as it was at the last scan, and is
  named in the run's report. The rest of the folder syncs.
- **Limits.** A device on a release before this rule doesn't announce again, so with one in the
  group two versions made at the same time can still stay different until one is edited. A deletion
  of more items than one pull reads (200,000) can bring a deleted folder back, empty.
- **Safety:** every overwrite and delete goes through the bin, and many deletions at once are asked
  about first (§4.1). What Drive would do is judged on its own plan (FR-S*).
- The comparison is pure (no I/O) and property-tested: any interleaving of edits on 3 devices and
  Drive, delivered in any order, converges to one state; no change is lost except as a conflict
  copy; a delete is never undone by a stale peer.
- **A file saved while a sync writes the same name** stays, and the step waits for the next run
  (Drive downloads too). Where nothing was, the new file is put in place without replacing: the
  disk refuses a name that is taken, in whatever spelling it takes for the same name. Where a file
  was, Linux, Android and macOS let the two files change places, and what comes out is looked at:
  if somebody saved it since, they change places again. What is recorded is the arriving file's own
  size and time. A file that is to be deleted and was saved in the moment it went to the bin comes
  back from there, and waits as well. A file read within two seconds of its own time is read once
  more by the next scan, because a coarse clock can give a later save the same time.
- **What is left of that gap** is the time between the last look at a place and the swap, well under
  a millisecond on a disk in this computer:
  - A program that puts a new file over the old one is not noticed on Windows, or on a disk where
    two files can't change places (Android's shared storage, FAT, some network drives).
  - One that writes into the old file is found after the swap there too, and its text put back, if
    the bin could take a link to that file. It can't on Android's shared storage, on FAT, or when
    the bin is on another disk. If another program holds the new file open by then, the text stays
    in the bin.
  - A new file is only looked for, not refused by the disk, on Android's shared storage, on some
    network drives and on FAT disks in a Mac.
  - Folders reached through Android's folder picker have the gap in all these cases, and a file
    saved there in the moment it is deleted is in the bin. With "upload then delete" it is lost.
  - If Wasl is stopped in the same moment, the file can be left in its folder under a name of digits
    that ends in `.wasl-part`. No scan sees it there, and it goes when that folder is deleted.

**Drive as a participant** (route `drive_and_devices`): each file Wasl uploads carries its vv in
`appProperties["wasl.vv"]` (compact: per entry a varint short-ID index into the group's device
list plus a varint counter, base64url; when longer than 124 bytes, `wasl.vv` holds `h:` + a
hash naming an entry in the app-data `index/` file) and `wasl.b3` (BLAKE3). A Drive file whose
MD5 no longer matches its `wasl.b3`-tagged version was changed outside Wasl: it becomes a new
version authored by the pseudo-participant `drive` (short ID 0). A file a device receives that
Drive already has with the same `wasl.b3` or MD5 is marked synced without a transfer (FR-C6).

Route `drive` keeps today's two-sided planner unchanged.

**What ships first** (M4): on route `drive_and_devices` each device runs both syncs, the Drive
planner and the device pull, one after the other. Drive and the devices then meet in the folder:
a file received from a device is uploaded like any local edit, and a file downloaded from Drive
becomes a new version that peers merge without a conflict when the content matches (same BLAKE3).
This converges with the safety of each path, at the cost of some duplicate transfers. Drive as a
participant with `wasl.vv` (above) replaces it later without changing the device protocol.

**Renames on Drive** are followed on every route with Drive: a file whose Drive id is in the
baseline under another path, unchanged on the device since the last sync, with its new place free,
is renamed locally and the baseline moves with it, so nothing is downloaded or binned. Android's
folder picker renames only within one folder; a move there falls back to download and bin.

### 4.1 Many deletions at once

A sync that would delete more than 20 files, or at least 5 that are more than 5% of the folder, or that
would empty a folder that was synced before, asks once before it does. The limits are the settings
`mass_delete_min_files` and `mass_delete_threshold_percent`; a folder can turn the question off
(`mass_delete_guard`). They are the same as for Drive (`wasl_core::guards`).

- **Where the files went missing.** The scan finds them gone. If that is too many, it doesn't record it:
  the index keeps them as they were, so no other device hears of it, and nothing fetches them back. The
  rest of the scan counts as usual. The run ends as `BLOCKED`, and the folder needs the person.
- **Where deletions arrive.** Before a pull changes anything, it counts the files here that it would
  delete and that nobody was asked about. If they are too many they stay, with the folders above them,
  and the rest is taken. The other device's changes are then read again from the same point at every run,
  so the answer reaches all of them, and a device that changed its mind needs none.
  Files that only got another name there wait too, so one file that came can't stand for a second one that
  went in the next run.
- **What doesn't count.** A file that only has another name now: a renamed folder is no question. For that,
  a file with its content has to come in the same reading; a copy that was here before is none. A file a
  rule leaves out. A file that is gone on both sides already. A folder that comes in the place of a file
  does count: the file goes. What Wasl took away itself doesn't: the copy of a conflict that the person chose
  against, and a version put aside for another one that is still on its way.
- **A pull in parts** reads on to the end first, only to count, as soon as one part would delete
  something. The answer is for the whole reading, also when a pull is stopped in the middle.
- **An answer is for the stop that was shown.** Wasl keeps the names of the files each stop is about, and
  which stop the person sees. **Yes** (`approve_once`) is for those files and no others: whatever went
  missing since is counted by itself and asked about if it is too much. With several stops, the next one is
  shown after the first has its answer. An answer ends with the run it was given for: a stop or
  a pause before that run carried it out puts the question back, about what is left of it. A run that is cut
  short otherwise (the folder's drive is unplugged, the connection breaks, a program has a file open) keeps
  the yes for those files, and the next run goes on with it. A file that is put back on the other device
  meanwhile leaves the yes, and a yes to Drive's question that isn't carried out yet, begun or not, ends
  when the way the folder syncs is changed. A folder that leaves Drive asks about those files for the
  devices instead.
- **Which stop the person saw.** Each stop has an id made from its files (`stop_id`, on the review and on the
  stored stop), and an app sends it back with the answer. If the stop is another one by now, nothing is
  approved or restored, and the answer is `refused.stop_changed`. An app that sends none (0.5.0) answers the
  stop there is.
- **The newest "keep" wins.** Restore for one device's deletions takes back a yes for another device's, for
  the files both were about and that are still here. A pull that is carrying the yes out looks again before
  each deletion, and leaves those files for the next run. If the yes was for no other files, it becomes
  a restore too. Otherwise it goes on for the others, and the files taken out of it are a question of that
  device's again, however few they are, unless the restore is done before that device is read. That holds
  too when the device of the restore leaves the folder first. A newer yes doesn't take back a restore.
- **A held file stays held** until the person answers or it is back. That most of the files are back, or that
  the folder grew, answers for nobody, here or in Drive's part: the rest is still a question, however few it
  is about. A restore that ends early leaves what is still missing held too.
- **Yes** records or carries out the deletions. **Restore** brings back what is gone from here, from a
  device that has it, and makes a version newer than the deletion of what is still here, so it goes back to
  the others. A device that is away does its part when it is back, and what it deleted can be looked at and
  answered meanwhile (a stop or a pause of the folder before then puts that question back too). Files put back by hand end the question by themselves.
- **The mark.** Each deletion a person said yes to is marked, and the mark goes along on the index page
  (`asked`: the positions of those entries, left out when there are none). A device that reads a marked
  deletion doesn't count it, and passes the mark on. A file that is back loses its mark.
- **With Drive too.** The same files missing here are one question, Drive's: with its yes, the files Drive's
  run deletes are the ones the devices are told of. Drive's yes too is for the files it asked
  about: if more went missing before the run, it asks again. A stop or a pause ends it as above, for Drive and
  for the devices, also when it comes after the run was cut off. The start of a first sync whose preview showed
  deletions ends the same way, and the folder waits for its preview again, also with the guard off. A run that is
  cut off without a stop (the system ends it, or the app closes) leaves the yes standing for exactly the files
  that are left, and the next run goes on. While those wait for Drive, the devices part doesn't use the yes for
  them: it holds them and asks nothing. Files a failed run left are judged again on both sides. A yes to a stop
  between devices is none for Drive's part of the folder, which leaves the marked deletions out of its own count,
  and only those. A mark counts for the file Drive synced last: one that somebody puts back on Drive is asked
  about again. A stop ends the marks Drive has not come to yet: it asks about those files, however few they are.
  Files restored after Drive's stop are newer than any deletion a device still brings.
- **What is asked although it was small.** Each unmarked deletion counts where it arrives. Two deletions of
  15 files each ask nothing on the device that makes them, but a device that was away gets 30 at once and
  asks.
- **Earlier releases** neither send nor read the mark. Deletions from one are judged where they arrive.
  One that receives them deletes as it always did.
- **What the mark doesn't protect against.** It is the word of a device in the person's own group. One that
  marks deletions nobody agreed to can have them carried out here without a question, as it can already
  replace the text of every file. The files go to this device's bin either way.
- **Preview** judges in the same way and shows the same stop.

### 4.2 What the history says about a sync between devices

A run between devices leaves a row in the history when it met another device or found something
changed here (not for a folder that is also on Drive: its row comes from its Drive run, which lists
what it uploads and downloads). The row's counts are `RunStats`; the files behind them are the run's
events, one for each file, with level `INFO`:

| `action` | The file | `key` | `moved_from` |
|---|---|---|---|
| `ADDED` | is new here | its path | |
| `CHANGED` | has other content, or was sent back after another device deleted it | its path | |
| `MOVED` | has another path | the new path | the old path |
| `REMOVED` | is gone | the path it had | |

- `from_device` is the name of the device the change was fetched from, and is missing for a change made
  on this device. With three devices it is the one that passed the change on, which may not be where the
  file was edited.
- A file that changed in two rounds of one run is one event with what is true at the end. One that came
  and went within the run is none.
- Folders are only counted, in `folders` and `changed_here`.
- A file moved on another device arrives as a new file and a deletion. When both come in one pull and have
  the same content, they are one `MOVED`, and count once in `renamed` instead of in `downloaded` and
  `deleted_local`. One that went and one that came make one move: first the ones that kept their file name,
  then in the order of their names. What is left over stays `ADDED` or `REMOVED`. So do empty files, a file
  that was edited as well, and a move whose two halves came in two pulls. Only the history says so: the old
  name's copy is in the bin as before, and what a run answers right away still counts one received and one
  deleted.
- A file kept twice has its `KEPT_BOTH` event and no other.
- `message` is the action in English and names no file: `key` and `moved_from` do.
- The first look at a folder lists nothing. Files the first sync brings are `ADDED`.
- About 2,000 files are listed for a run at most; `RunStats.files_unlisted` says about how many more there
  were: past that limit a file that changes in two rounds can count twice. The
  events go with their run when the history is cleaned up, and their names are never in the log file or
  the diagnostics report.

## 5. Chunked transfer (`wasl-chunk`)

Files are cut with FastCDC in two tiers (COMPRESSION.md §3.1): up to 16 MiB with min 16 KiB,
average 64 KiB, max 256 KiB (a file of at most 256 KiB is one chunk); above 16 MiB with min 1 MiB,
average 4 MiB, max 16 MiB (FR-N9). Each chunk is named by its BLAKE3. A file version's **chunk
list** travels with its index entry. The receiver builds the new file from chunks it already has (in
any version of any file of the pair, found through a per-pair chunk table) and asks the peer only
for the rest, several at a time (8 small or 3 large chunks in flight); each chunk is verified by
BLAKE3 on arrival; a transfer resumes at chunk granularity. A device that cuts with other sizes (an
older Wasl) still syncs correctly, with less reuse; a pair whose lists predate the two tiers is cut
again once, locally, without a new version.

How small a delta is, honestly: content-defined chunking bounds it with high probability, not for
every input. An edit leaves every chunk before it unchanged and the chunking re-aligns soon after
it; one chunk changes unless a cut point falls among the few positions the edit touched. Measured
over 5,000 random edits (wasl-chunk tests): an overwrite changed one chunk 91% of the time and
three or fewer 99.7%; a small insert changed one chunk 99.6%; no edit cost more than 2 × the
largest chunk. Content crafted against the rolling hash (or long runs of zeros) can do worse, so
the FR-N9 acceptance is tested as a distribution, not a guarantee.
The result is written to a temporary file in the target folder and renamed into place after the
whole-file BLAKE3 matches (FR-N10).

## 6. Transport (`wasl-net::quic`)

QUIC (`quinn`) with TLS 1.3. Each device's certificate is a self-signed X.509 wrapping its Ed25519
key; the verifier accepts exactly the keys in the group (pinned, no CAs; FR-N4), and during
pairing any key (step 2 then decides). One connection per peer; streams:

- `hello`: device ID, version, pairs offered (pair IDs shared with this peer, by name hash).
  The hello carries the lowest and highest protocol version the device supports (`min`, `max`),
  and `version` set to the lowest, so a device from before ranges, which compares `version` with
  its own, still connects. A hello with no range reads as `[version, version]`. Both ends use the
  highest version they share; with none, the connection is refused with a "needs update" reason
  that says which side is behind. The daemon's IPC handshake (`wasl-ipc`) does the same with its
  own version.
- `index`: "changes since seq N" for a pair; answered in pages.
- `chunk`: request chunk hashes, receive bytes (bounded window, cancellable). The request carries
  the zstd level the asker accepts (by path: 1 on the LAN, 3 over the internet, 9 on a metered
  network); the sender, within its own budget (never above level 9, level 1 on battery, at most two
  compressions at once), sends a chunk zstd-compressed when that saves at least 5 %, else raw
  (COMPRESSION.md §2). Requests without the field (older
  devices) get raw bytes.
- `notify`: "pair P changed, seq is now N", so peers pull promptly.
  - What a device hasn't been told yet is kept in the store (`device_news`), saved together with the change.
    It is told when a connection to it is made, so a change made while it was away comes over as soon as it is
    back, also after a restart or a crash. A row goes once the device has answered.
  - The device that is told keeps that too, until it has read everything. It may have no connection of its own
    yet, or stop before it has read: it reads at the next connection.
  - There is news only when something changed or came here. With no news nothing is sent.

Messages are length-prefixed CBOR. Limits on every length; unknown message types close the stream.

## 7. Finding each other (`wasl-net::discover`, `wasl-net::rendezvous`)

- **LAN** (FR-N5): mDNS `_wasl._udp` announcing only a random per-boot token, the port and the
  addresses on that network, never the device ID. (Whoever starts a TLS handshake with the port is
  shown the certificate, and so the ID, before they are refused.) It runs on home networks alone: not
  on mobile data, on Tailscale, on an IPv4 network of four addresses or fewer (many VPNs) or on an
  interface with a public IPv4 address, and over IPv4 only where the router also gives out public
  IPv6 addresses (a network without IPv4 is then left out). Any Wi-Fi with private addresses counts as
  a home network. The interfaces are looked at again every five seconds. Whether it works is judged
  by this device hearing its own announcement, on each interface with that one's own address (over
  IPv4 where it has one): the mDNS library doesn't tell when it couldn't open its sockets. When that
  isn't heard on any of them, or not any more, discovery is started again as it was: 15 seconds after
  the networks changed, and otherwise every five minutes. When only some of them don't hear it, a start
  would interrupt the others: it then comes at least five minutes after the last one, and twice as long
  after each that changed nothing, up to an hour, as an adapter may never hear itself. Diagnostics say `running` when it is
  heard on every home network, `partly_running` on some, `not_running` on none. That is all they say:
  another device may still not hear this one or not be heard, as behind a firewall or a router that
  keeps devices apart. And where IPv4 stops working after a good start while IPv6 goes on on the same
  interface, it stays `running`: the library answers for the IPv4 address over IPv6 too, and doesn't
  tell which way an answer came. A failure at the start does show. A UDP broadcast probe on port
  41414, for networks that block multicast, is written but not used yet.
- **Internet** (reach `lan_and_internet`, FR-N6–N7): each device publishes a signed
  `peers/<id>.json` (LAN addresses, IPv6 addresses, the public address from STUN, a UPnP/NAT-PMP
  mapped port if obtained, expiry ≤ 10 min) in the app-data folder. To connect, a device writes a
  signed `offers/<from>-<to>.json` with a start time; the other device, polling while active,
  answers; both send UDP at the agreed time (hole punching). Order: same LAN → IPv6 → mapped port
  → hole punching. STUN servers are a configurable list of public servers. A member chooses where
  others send packets only within limits (S2-3): one punch or direct attempt goes to at most 4
  addresses (one of each internet kind first, then the best LAN ones), and an answerer runs one
  punch per offerer at a time, at most 4 a minute.
- **No path** (FR-N8): route `drive_and_devices` continues through Drive; route `devices` waits
  ("Can't reach <device> from this network") and accepts a typed address (Tailscale/WireGuard IP, a
  self-hosted `AGPL-3.0-only` relay, or an optional Kahf Managed Relay / Blind-Cache endpoint).
- Reach `lan` never contacts STUN, Drive rendezvous or any internet address (FR-N11).
- **The port**: a device listens on UDP port 29275, for IPv4 and IPv6 (IPv4 alone on a system without
  IPv6), or the one its person chose
  (`wasl device port`), so saved addresses and firewall rules outlive a restart. When another
  program holds that port, the device takes a free one until its next start and says so
  (`device.port_taken`).
- **The device's name**: the name its person chose (`wasl device name`, and the same call on the
  phone), else the one the system gives it; at most 64 characters and 128 bytes. The group's signed
  operations keep the name a device was added under, so a member says what it goes by now over its
  links: `Request::Name` carries the asker's name and `Response::Name` the answerer's, on every link,
  every minute, and at once after a rename. Each device keeps what a member said, and shows it
  instead of the group's name. A device from before this answers with a protocol error and keeps
  the name it was added under. A name reaches devices through links only, not through group files.
- **Who is answered** (`Endpoint::bind_admitting`): the port is open on every interface, but a packet
  from an address that is neither on the home network nor on this device's Tailscale network is
  dropped at the socket, before QUIC sees it, unless an enabled pair shared with devices has reach
  `lan_and_internet` (a paused one counts). QUIC would answer some packets before there is a
  connection to refuse. Changing a pair's reach takes effect within two seconds for new
  connections, or within about eleven if the database is busy just then. For an address in Tailscale's range the
  system is asked for the route, away from the packet path; until the answer is there the packet is
  dropped, and QUIC sends it again. New addresses are asked about at most 1,000 times a second, and so
  are ones let in before when they are due again. Saved addresses of members go first and do not count.
  A device whose address is not saved yet, such as one being paired over Tailscale, can be kept
  waiting by a flood of forged packets for as long as it lasts. An answer is asked for again after 2 seconds and
  kept for 10 at most. Connections that are open already, made from either side, are closed within
  five seconds when their other end is at a public address and no pair may use the internet any more, except to an
  address the person here typed; such a link carries no files of a home-only pair. When a pair may use the internet
  again, this device dials those that are not connected within five seconds; others dial it when their own wait is over. Answers from a device
  this one dials and from the STUN servers it asks are let in.
- **Saved addresses** (`wasl-devices::addresses`): on every link, and every minute, each device sends
  the other its own home-network and Tailscale addresses with the port it really listens on, and
  keeps the other's. They are kept under the ID the sender's key proved, so a member speaks for
  itself only, and only home and Tailscale addresses are kept (at most 8). A device also keeps the
  address that last worked and the ones its person typed. A round of dials goes to home addresses
  first, then Tailscale while it is up here, then typed ones; a typed address beyond both networks
  only while a pair may use the internet. This device's own address and a broadcast address are
  left out. The device that answers must hold that member's key. Removing a device deletes what is
  kept about it. A device from before this answers the request with a protocol error and is found as before.
- **When a device that is away is dialed** (`wasl-devices::rounds`): at start, then 1, 2, 5 and
  15 minutes after each round that reached nobody, and every 15 minutes from then on. The waits start again from one
  minute when a link to the device is made or lost, when a connection the device made itself ends, when it sends something after two minutes of silence, and when it
  sends new addresses. A device that goes on reaching this one while no dial reaches it, behind a firewall for example,
  is dialed less and less like one that is away. A device whose connection was lost is dialed at once and about every 5
  seconds for the first minute, at most 12 times in 5 minutes, before those waits begin: it may only be starting again,
  or the network may be gone for a moment. When this device's networks change, one that is still away is dialed three times
  in 15 seconds. A network that is
  gone for longer without this device noticing (a switch between the two is off) is found again by the longer waits. The waits start again with a round now when a person
  presses Sync now or Connect, when an app says that it was opened (`LookForDevices`), when this device's own
  addresses change or it slept for 5 minutes or more, which is noticed within 5 seconds, and when its network becomes metered or stops being so. On a
  metered network home addresses are left out: a home Wi-Fi marked as metered counts as mobile data, so only discovery
  finds devices at home there; Tailscale addresses, and typed ones outside the home network, are still dialed. Without any network nothing is dialed. A member that is back, or that sends new addresses, is
  dialed at once, at up to 4 of them and at most 4 times a minute (SECURITY.md S2-5).
- **One connection to each device:** when a handshake shows that a device is connected already, the
  new connection is closed and the old one stays, since a transfer may be running on it. The old one gives way
  when it no longer answers (2 seconds), or when it goes beyond the home network and the new one does not.
  A device linked only beyond the home network is therefore still dialed, by the same waits, at its home and Tailscale
  addresses. The addresses of a typed name are dialed nearest first (home, Tailscale, public), 8 at most, and when a
  public one answers first the nearer ones are still tried: a folder kept to the home network never uses such a link.
- **A connection whose other end is gone** (`look_back` in `wasl-devices::devices`): each device makes a connection of its own to the
  other one and asks over that. A device that is killed, or loses its network, closes nothing, so the connection to
  it looks open until it idles out after 30 seconds. So when a member makes a new connection to this device, the one
  this device has to it is asked for a sign, and closed when none comes within 2 seconds; then the member is dialed back at
  the address it came from (home network and Tailscale only, also on a metered network, counted as one of its messages,
  SECURITY.md S2-5). The new
  connection makes this device ask and nothing more: one that works stays, and only a member's proven key leads to the
  question, about that member's own connection. The same question goes to every connection after this device's networks
  changed or it slept for more than 15 seconds. A service that is asked to stop (`Shutdown`) tells the others
  before it ends; one that the system ends is noticed like one that was killed.
- **How a folder's devices find each other** (`Pair.find_by`, the same four choices, saved with `PatchPair`). Automatic
  is all of the above. With another choice the folder syncs only over a connection that is made that way: home
  network, Tailscale, or the typed address (compared without its port, since a router may change it). It is kept on
  each device for itself and holds on both ends: this device dials and pulls that way only, and answers a request
  for the folder that came another way as if it were not shared. So when the two devices choose differently, nothing
  moves in at least one direction: choose the same on both, except that a typed address is where the *other* device is.
  Both then say so (`folder.asked_another_way` where the other device is refused, `folder.refused_way` where this one
  is): a device that finds the folder missing from what a member shares asks whether that is only for the way it asked
  (`Request::OtherWay`). A device on an earlier version doesn't know the question, and neither side says anything.
  A change of the choice holds from the moment it is saved, also for files on their way: a run drops what it asked for
  over a connection that no longer fits and starts another round over one that does (it waits 10 seconds for it), and
  an answer still going out to a member that asked another way is cut. Neither counts as a mistake.
  A save of the whole pair by an app that doesn't know `find_by` leaves it as stored.
  An answer goes to the whole network a typed address is on, since a device may send from another of its addresses.
  A folder is still offered to a new device over any connection it may use.
  The choice only narrows. Members alone are answered, and a typed address on the internet needs reach
  `lan_and_internet` (`pair.address_needs_internet` otherwise). A folder kept to the home network, Tailscale or an address there no longer
  counts as using the internet. A typed address is an IP address, not a name; without a port it gets the usual one.
  When the one connection to a device does not take a folder's way, a further one is made for such folders, with
  waits of its own and after the automatic round (`Devices::redial`), and closed within a minute of no folder
  asking for it. Those waits also start again when the device sends an address it left out the time before, as when
  its Tailscale is back on. If the usual connection ends, the automatic round
  runs at once, and only where it leads nowhere a further one takes its place. Membership news,
  names and addresses keep going over the usual connection. A folder whose way leads to none of its devices says so in one sentence
  (`FolderStatus.route_note`: `folder.none_at_home`, `folder.none_on_tailscale`, `folder.none_at_address`).
- **What a device is**: each member tells the others whether it is a desktop, a laptop or a phone
  (`Request::About`), for the icon beside its name. A computer with a battery of its own is a laptop.
  The answer is kept, so it also shows while the device is away. A device on an earlier version
  doesn't say, and its kind stays unknown.
- **Tailscale counts as the home network** (`wasl-net::nets`): a pair with reach `lan` also syncs over
  a link to an address in `100.64.0.0/10` or `fd7a:115c:a1e0::/48`, on both ends, but only while this
  device has Tailscale's own adapter up and reaches that address through it. Mobile carriers use the same IPv4 range for their customers,
  so otherwise such an address is treated as the internet. The adapter is known by an address in
  Tailscale's IPv6 range or by its name; a Tailscale network without IPv6 is not recognised on
  Android and macOS. Tailscale itself may carry the traffic across the internet, encrypted. Keys are pinned the same way on every link.

### 7.1 Where each device stands (`wasl-proto::status`, `wasl-devices::Devices::device_statuses`)

The engine works out each device's state once, and the daemon (`wasl status --json`, the IPC `status`
reply's `devices`), the phone binding (`WaslDevices.device_statuses`, `WaslEngine.folder_statuses`) and
the CLI all return it with a stable key, the values and the words in the caller's language.

| State | Key | When |
|---|---|---|
| `online` | `device.online` | a link to it is open |
| `syncing` | `device.syncing` | online, and a folder shared with it is running |
| `last_seen` | `device.last_seen_now`, `_minutes`, `_hours`, `_days` | no open link; the time is in `values.count` and `last_seen_at` |
| `cant_reach` | `device.cant_reach` | never reached from here, or not for 30 days |
| `cant_reach` | `device.removed_this_device` | it said that it removed this device |

"Last seen" is kept in `device_seen` when a link opens and closes, every minute while one is open (a device online now is read as seen now). A folder with route `devices` that is up to date, shared with a device that is
offline, reads `waiting` with `folder.waiting_device` (or `folder.cant_reach_device`), naming the
device. A folder that also syncs through Drive stays up to date and lists the device in `peers`.

**While files are copied** (`wasl-engine/src/device_runs.rs`):

- *Here.* From the first file to fetch until the run ends the folder is `syncing`, with the same
  progress as a Drive run (files and bytes done and in all, the current file). Files whose content is
  here already don't count, so a run with nothing to fetch says nothing. The totals grow when more is
  found and never fall; a file another device didn't finish is counted once.
- *There.* While a connected device asks for parts of files the folder is `syncing` with
  `folder.sending`, without numbers: how much of a file that device had already isn't known here. It
  ends when that device has everything, goes away, or asks for nothing for 10 seconds.
- *What a device has.* It asks for "what changed after N" only once it has everything up to N, except
  for the next page of the same answer. After a pull it asks once more, so the sender knows at once. A
  device of an older version doesn't; it is known to have an entry when its own index shows the same
  version. N is kept in the store (`peer_has:<pair>:<device>`). A folder of route `devices` that would
  read up to date reads `waiting` with `folder.device_behind` while a connected device doesn't have the
  folder as it is here: it lacks something, or keeps files deleted here until its person answers (§4.1).
  Before anything is known of a device nothing is said of it.
- *A stop* (stop, pause, quit) ends the run between two files, gives up the file being fetched and
  saves what is done; the state leaves `syncing` at once.

## 8. Phases

1. **Core model**: version vectors, the N-way comparison with renames, its property tests; the
   index table and tombstones in the store. (`wasl-core`, `wasl-store`)
2. **Chunking**: FastCDC, chunk tables, delta reconstruction and its size test. (`wasl-chunk`)
3. **Identity, pairing, group file**: keys in keystores, codes and words, signed group with
   rollback and tamper tests. (`wasl-net`)
4. **Transport and LAN**: QUIC with pinned keys, the protocol, mDNS; two daemons on one machine
   syncing a pair over loopback; Drive + devices on route `drive_and_devices`. (`wasl-net`,
   `wasl-engine`, `wasld`)
5. **Internet reach**: STUN, port mapping, rendezvous through Drive, hole punching; a NAT lab in
   Linux network namespaces in CI. (`wasl-net`)
6. **Clients**: `wasl device add|list|remove`, pairing screens in the tray app and on Android
   (QR), device reachability in Diagnostics (FR-B7), Android participation rules (FR-N12).

## Taking over a folder from Syncthing

`syncthing_folder` (the daemon's `SyncthingFolder`, the phone's binding) says whether a folder has
Syncthing's mark (`.stfolder`) or rules (`.stignore`), and what the rules become. It only reads.

- The rules become the pair's `ordered_rules`: the first that matches decides, and `!` keeps a path.
  `#include`, `#escape=`, comments, `(?i)` and Windows's separator are resolved while reading. A line
  that isn't carried over, or not wholly, is named with a typed reason and its words (`syncthing.*`).
- A folder a rule leaves out is kept, empty, when an earlier `!` rule could keep something in it:
  dropping it once it holds nothing would read as a deletion.
- `(?d)` lets Syncthing delete an ignored file that is in the way of deleting its folder. Wasl never
  deletes ignored files, so the rule is carried over without it and the folder stays.
- The rules belong to the folder they were read in. A pair moved to another folder on this device
  loses them, unless the save brings others or the new folder's `.stignore` says the same; it waits
  for its preview, as any moved pair. A patch sets or clears them (`ordered_rules`).
- Syncthing syncs hidden files; a pair that takes its folder over sets `sync_hidden`. When the pair
  loses the rules in a move, that goes off with them, unless the same save turns it on: files like
  `.env` in the new folder stay out. No hidden file is deleted anywhere by that. A pair taken over from
  a folder without rules has nothing that tells it from another, and keeps the option.
- `.stfolder`, `.stversions` and `.stignore` in the folder's root, and unfinished downloads
  (`.syncthing.*`, `~syncthing~*`) anywhere, never sync, in any pair. Below the root the first three
  sync like any other file, as in Syncthing.
- Files named `*.sync-conflict-*`, which Syncthing makes when both sides changed a file, go on syncing
  like any other file, as they do there.
- Adding, changing or removing a rule never deletes a file on any device, and never replaces one
  without a conflict copy.
  - What a rule covers stays in the index at sequence 0, which no device is told of.
  - A file that stops being left out and still has the content it had keeps its history, and gets one
    more version of this device. So it comes back to a device that deleted it meanwhile, and a text
    changed meanwhile elsewhere is a conflict. Deleting it here from then on deletes it on the others
    too, also on one that was away the whole time. (Known limit, with or without rules: one that
    had deleted it itself and just took it back can return it, wasl#126.)
  - With another content this device starts over with it: a first version, with no history, under a
    participant id this device didn't use before. The same content everywhere merges without a copy.
    A file that differs is a conflict, and both texts are kept, also when only one side changed it.
    Deleting it here before the two have met leaves the other text, which then comes back. The
    preview says "deleted here, still on the other device".
  - What was deleted here while the rule was there, or before the first scan without it, comes back
    from the others. What was deleted before the rule came is still deleted there, and the preview
    shows it.
  - The index, the note of the rules and the order to read the others from the start again (whenever
    the rules change) are saved together, so a stop in between leaves nothing half done.
- The rules belong to the pair on this device, as `.stignore` does: they aren't sent to the others.

The first preview of a pair that syncs only with devices compares the folder with what each connected
device reports: files with the same content count as unchanged whatever their times, and none is sent.
A device whose own folder still waits for its preview gives no file list, and says that it waits
(`waits_for_preview` on the index page, left out otherwise; a device from before it says nothing). Its
files are then not counted as to be sent: the preview says how many here aren't compared yet
(`not_compared`, `wait.not_compared_yet`), and the folder can be started on either device first. Once
it is started here, only the other one is left to start (`wait.start_on_that_device`).
Names that differ only in case or accents are one name (ADR-0004): they are listed and held.

A folder's conditions (only on Wi-Fi, while charging) hold what other devices fetch from it as well as this
device's own runs (FR-P4). While they aren't met the index page is empty and says so (`waits_for_conditions`,
left out otherwise), and a part of a file reads as gone, so the rest of a file on its way waits. A list that
was begun is given to its end. The other device's status is `folder.held_there` and its preview says
`wait.conditions_there`; one from before the field reads an empty page as no news. With either field on a page,
whichever of the list it is, nothing of that reading counts: how far the device was read, a question about its
deletions and the answer to it stay as they are, and the list is read again from there. A run in which no device
gave anything is no failure, and no sync either: the time of the last sync stays. Whoever was refused is
written down as still to be told, and hears so as soon as the conditions are met. **Sync now** on the device
with the conditions opens the folder to the others for five minutes, and for as long as they go on fetching.
A Wi-Fi whose name the system doesn't tell (Android, in the background) holds this device's own runs of a folder
for some networks only, and not what the others fetch: only a network known to be another one does that.
A folder that will stay, because something in it is edited or left out, isn't listed as deleted.

Its notes and reasons are catalogue entries, in English and Arabic. A `wait.*` key is something to
wait for, a `refused.*` key stays until the person changes something; a preview with no device to
compare with is refused with one of them, or with `folder.refused_way` when the other device shares
the folder only another way. The preview is listed like a Drive one
(`preview_progress`, `cancel_preview`): it counts the files it reads, and cancelling it stops the
reading and records nothing.
