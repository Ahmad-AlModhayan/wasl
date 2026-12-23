# Introductions: bringing a new device into your folders

Design, 2026-10. Wasl's own design; Syncthing's introducer was read for research only. It builds on
the device group and pairing of [DEVICE_SYNC.md](DEVICE_SYNC.md) §2–§3.

## 1. The problem

**Syncthing's introducer.** You mark a remote device as an introducer. From then on:

- your device adds every device the introducer shares a folder with you;
- it removes them again when the introducer does;
- folders those devices offer still have to be accepted, unless "auto accept" is on.

It saves typing device IDs, but it has known weak spots:

- **The flag is invisible.** Devices appear on a machine nobody touched, and the person there can't tell where they came from.
- **Trust is all or nothing and passes on.** An introducer can bring in any device, and that device is trusted at once, for every folder it is offered.
- **Removals cascade by surprise.** Removing a device on the introducer removes it everywhere, and re-adding it there brings it back.
- **The words are technical.** "Introducer", "auto accept" and "device ID" mean nothing to most people.

**Wasl today (0.3.1) is less safe than the introducer, not more.** All devices of a person form one signed group. Any member's `add` is trusted by every member (DEVICE_SYNC.md §3), so every device is effectively an introducer, and silently. Then:

1. **A new device is trusted at once.** No other device tells its person.
2. **It can read every shared folder.** "Every member of the group may sync every shared pair" (`DeviceService::pair`). A device that was paired through a lost phone can read every folder the laptop shares, without anyone on the laptop agreeing.
3. **Sharing a folder means carrying a code by hand.** You copy a share code on one device, then create a pair on the other and paste the code there. No device ever offers a folder.
4. **A device can be in only one group.** Joining replaces the joiner's group, so two people's devices can't be merged into one (unchanged here, see §7).

## 2. Goals

- **No surprises.** Every device says which devices joined, who brought them in and when. Until someone on this device agrees, no folder on this device is open to a device it didn't add itself.
- **Clear consent, on each side.** Folders are *offered* to a named device and *accepted* there. The person accepting picks where the folder goes and sees the usual first-sync preview. Nothing syncs before that.
- **Revocable, one step each:**
  - stop sharing a folder with one device;
  - withdraw an offer that hasn't been accepted;
  - decline an offer;
  - remove a device from all of them (the existing group removal).
- **Understandable words.** No "introducer", "device ID" or "share code" in the main path. The text reads, for example, "Your phone added *Work laptop*", "*Laptop* offers you *Projects*".
- **Compatible.** Devices on 0.3.1 keep syncing with upgraded ones, and folders already shared keep working.

## 3. The design

### 3.1 Who brought this device (arrivals)

Every member already carries `added_by` and `added_at` in its signed group operation. Each device keeps a local note per member, `device_notes(device_id, known)`:

- **Already known (`known = 1`):**
  - this device itself;
  - a device this device added (its person checked the four words here);
  - the device this one joined through;
  - every member present when this design first runs, so upgrading changes nothing for devices that already sync.
- **New (`known = 0`):** any other member that arrives through the group. The device's list shows it under "New" with "Added by *Phone* · 29 Oct". Pairs and Problems show one notice: "*Phone* added *Work laptop* to your devices. If it isn't yours, remove it."
  - **Keep** marks it known, on this device only, and offers it the folders shared with all devices here (§3.3). Each device's person decides for that device.
  - **Remove** signs the group removal, which reaches every member as today.

**What "new" changes.** A new device is a full group member for the transport and the group (removals keep working). It just gets no folder from this device yet:

- it is left out of `shared()`;
- every pair request from it is refused (`NotShared`);
- this holds even for folders shared with "all my devices", until it is kept on this device or offered a folder here.

This is what closes problem 2. A device added through a lost phone reaches nothing on the laptop until the laptop's person says so.

### 3.2 Folders are shared with chosen devices

A shared pair now has a scope, stored with its share (`pair_shares.all_devices`, `pair_share_devices(pair_id, device_id)`):

- **Chosen devices (new shares).** The pair is served only to the devices on its list.
- **All my devices (shares made before this design).** The pair is served and offered to every member that is known on this device (§3.1), also one added later. The UI shows this as "All my devices" and offers to switch to chosen devices.

The two combine: a pair served to all known devices may also list devices, which are then offered it and served it even while new here. A device that is both known and listed is offered it once, so an app that names each device on such a pair does no harm. In the store a share starts as "all my devices" (`all_devices` defaults to 1), so a share made by code, by `wasl pair share` without `--with`, or by a client from before this design keeps today's meaning; choosing devices is a second step (`ShareWith`).

**In one step** (2026-12). Between those two calls the pair is shared with all devices, so a device that wasn't chosen could be served it and offered it. `SharePairWith{id, share, all, devices}` (phone: `share_pair_with`) shares the pair, under another device's code when `share` gives one, and sets its devices in one transaction, then tells the connected devices to ask for their offers. On a pair shared already it keeps the share code, unless given one, and replaces the devices. With `all` false and no devices the pair is shared with no device yet. Two calls at once on a pair not shared yet return the same code. Screens use this call, after the person has chosen; the two older calls stay for apps that make them, and `wasl pair share` without `--with` makes the first one: it leaves the devices of a pair shared already as they are. After `SharePair` alone, the connected devices hear at their next exchange, within a minute.

`DeviceService` checks the asking device on every request:
- `shared`, `changes_since`, `chunk_list`, `chunk` and `notify`: the peer must be allowed for that pair, besides the existing reach and route checks;
- the transport's members-only gate is unchanged.

**One rule, both ways** (security review 2026-10). "Allowed" is one check (`Store::share_allows`): the device is on the pair's list, or the pair is shared with all devices and the device is known here. It decides whom a pair is served to and also whom this device syncs it with: a run pulls only from, and tells of changes only, the connected devices it allows, and a `notify` from any other device is ignored. So a device new here, or off a pair's list, neither reads the pair here nor feeds files into it.

**A received share starts narrow.** A pair made by accepting an offer (§3.3) is shared with the offering device only (`all_devices = 0`, the sender listed), set in the same transaction as its share ID. Accepting a folder never makes it reach this device's other devices; only the person widening it here does.

**Removing a device from a pair's list** stops it at its next request; there is no data to call back. That device's own copy of the pair stays on it and shows "*Laptop* stopped sharing *Projects* with this device".

### 3.3 Offers instead of codes

**Offering.** An offer is a pair this device would serve to that peer, by the one rule of §3.2: the peer is on the pair's list, or the pair is shared with all devices and the peer is known here. Nothing else is kept about it. So (2026-12; before, only the list counted, and a device added later was served the pair but never told of it):

- A device added later is offered every pair shared with all devices, whichever of the two showed the pairing code: each knows the other once the words were checked.
- A device that arrived through another device is offered nothing until the person here keeps it (§3.1), then the same pairs. Keeping it tells it to ask now. Showing it a pairing code here keeps it too: the words were checked.
- A pair shared with chosen devices is offered to those and no others.
- A removed device is offered nothing from that moment: its requests are refused, and its note and its places on lists are gone.
- With more pairs than one answer holds (64), the ones that list the peer come first, then the others in a fixed order. Pairs past the 64th are not offered, also not after the first ones were answered: the sender doesn't know the answers. Sharing such a pair with the device by name brings it to the front, and a share code always works.

**On the wire.**
- A new request, `Request::Offers`, answered with `Response::Offers(Vec<Offer>)`.
- An offer is `{share, name, files, bytes, with_drive}`. `with_drive` (2026-12) says that the sender also syncs the pair with Google Drive; a version before it doesn't send it, which reads as no, and ignores it when it is sent. The name is at most 128 bytes, the counts come from the pair's index (before the first sync, from the folder itself, looked through at most every 10 minutes), and there are at most 64 offers.
- Only members ask and only members answer. An offer goes only to a device the sender would serve the pair to. Besides what that device would get anyway, it says only whether the sender also keeps the pair on Drive: never the account or the Drive folder.

**Receiving.**
- A device asks each connected peer for its offers:
  - when the link comes up;
  - on every group exchange (each minute);
  - when the peer says something changed (`GroupChanged` is reused, so no new request is needed). Changing a pair's list sends it to every connected member.
- New offers are kept in `received_offers(share, from_device, name, files, bytes, first_seen, state)`, one row per share *and sender*, whose state is `new`, `declined` or `accepted`.
  - `from_device` is the peer the transport authenticated on the link the offer came over, never a value in the offer.
  - `first_seen` is this device's clock when the offer first arrived.
  - Two devices offering the same share make two offers, shown apart with their senders; accepting or declining names the sender. A member offering another device's share ID (security review 2026-10) adds its own offer beside the real sender's and can never replace it.
- **Asked once.** Every pair shared with all devices is in each answer, so what the person said has to last:
  - An answer that came from beyond the home network leaves out the pairs the sender keeps to it. A declined offer that is missing from such an answer stays declined; otherwise it would come back as new after every trip.
  - A full answer (64) had no room for more, so it is treated the same: what is missing from it was not withdrawn.
  - An offer whose name has nothing to show (only control or direction characters) keeps the name and the answer it had. The first time, there is nothing to show, and it is left out until it has a name.
  - Several devices can offer one share. **A no belongs to the device it was said to, and speaks for the folder only as far as the person knew it.** A device that starts offering the share later is kept as declined too, if the no was said to a device that is kept here (§3.1) and the folder has the same name. So once a person has said no to *Family*, the next devices that have it don't ask again. In all other cases they are asked:
    - The no was said to a device still new here. It can put any name on any share, so a no to it says nothing about the folder.
    - The folder has another name than the one the person said no to. They refused *Old stuff* and were never told of *Family*. A device that was told no itself and then renames the folder doesn't ask again.
    - The device the no was said to is removed. Its no goes with it: an offer declined only because of it becomes new, unless the person also said no to another device that is kept here. The same goes for the devices of a group this one left for another. A device that withdraws its offer takes the no along for devices that start offering the folder later; the offers already declined because of it stay declined.
  - Offers of the share that are on screen already stay when one of them is declined, each with its sender: the person may be choosing which device to take it from.
  - Removing the pair here, or stopping its share, marks every offer of that share as declined. The other devices still sync the folder and still offer it. It can be accepted again from the declined ones (`wasl device offers --all`).
- An offer the sender no longer makes, asked at home, is dropped, unless it was accepted. Offered again on purpose, a declined one is new again, unless a no to another device speaks for it (above). (Not built yet: an accepted pair saying the sharing stopped; its pulls are refused with `NotShared`.)

**What the person sees:**
- "*Laptop* offers you *Projects* (1,240 files, 2.1 GB)".
- **Accept** opens the normal "add a pair" flow, pre-filled: route Devices, the share already set, the name proposed. The person picks the local folder and sees the first-sync preview. The pair is created only when they confirm.
  - As built (2026-12): every device accepts with the pairs module's one call (`Pairs::accept_offer`, ADR-0001), given the folder the person picked. The daemon's `AcceptOffer` and the phone's `accept_offer_as` only translate to and from it.
    - A pair already on exactly that folder joins the offer: Devices is added to its route (Drive becomes Drive and devices) and it keeps its name and options.
    - Otherwise a new pair is made: route Devices, reach LAN like any new device pair, no account needed, the folder created if missing. If the person chose a Drive folder with it, its route is Drive and devices.
    - Either way the share is with the offering device only (§3.2, "A received share starts narrow"), never with "all my devices", and the pair waits for its preview. The share, the route, the hold and the accepted offer are saved together (a new pair is recorded just before, held and not shared yet). A joined pair starts over with its devices: what was read of them under an earlier share, and a plan stopped for approval, are dropped.
    - Refused, each with typed words: an offer no longer made, a share a pair here already syncs, a folder whose pair is shared under another share (it is never re-keyed), and a folder that is syncing right now. The pair rules apply as for any pair.
    - A Devices-only pair held for its preview runs only when started from the preview (`Trigger::Preview`); scheduled, notified and "sync now" runs skip it. `wasl pair preview <pair>` shows what its first sync would do with the other devices, and `--start` then starts it; with no device to compare with it says why and starts nothing.
    - The phone's older `accept_offer(pair, share, from)` stays for apps that make the pair first; it applies the same rules to that pair.
  - **A pair that also syncs with Drive** (2026-12) is accepted the same way on a device with no Google account: there it syncs with devices only, straight with the offering device, and the sender's pair keeps its route.
    - The offer says so before it is accepted: apps show it beside the offer (`OfferInfo.with_drive`, words `offer.also_with_drive`), `wasl device offers` only with `--json`. The accepted pair says "Syncs with your devices; Drive copy is kept by *Laptop*" (`folder.drive_kept_by`), from `Sharing{id}`: its `drive_kept_by` is the name of that device.
    - It is there only while it holds: the pair here has the route Devices and is still shared with the device its offer was accepted from, and that device said at the last exchange that it syncs the folder with Drive. When it says no, the line goes. When it stops offering the folder, the line goes after an answer that leaves nothing out (asked at home, fewer than 64 offers). A pair joined with a share code took no offer, so it has no such line, also when it had one before its share was stopped here.
    - What a sender said is kept in the settings, `offer_with_drive:<from>:<share>`, beside its row in `received_offers` and gone with it. The answer to the offer doesn't touch it.
  - A held pair is listed and offered to the devices it is shared with, but serves none of its files until its preview is started.
  - Held for its preview on every device: the device side of a run skips a held pair until the person starts it from the preview (`approve_once`), so nothing comes from the offering device before then.
  - A device isn't offered a folder a pair of its own already syncs: after accepting, the receiver lists the sender on its pair, which would otherwise read on the sender as an offer of its own folder.
- **Decline** hides it on this device. The sender sees "Not accepted yet" and can withdraw it.
- Accepting a share that some local pair already uses is refused. This is the existing rule for share codes.

Share codes stay available under "More" for devices that can't ask for offers (0.3.1).

### 3.4 Introducing a new device to your folders (the introducer, done Wasl's way)

**At pairing.** When pairing succeeds on the device that showed the code, its last screen lists the folders it shares:

> **Work laptop is now one of your devices.**
> Offer it folders? ☐ Projects ☐ Photos ☐ Invoices
> [Offer selected] [Not now]

- Each ticked folder is offered (§3.3).
- The new device sees the offers at once, since it is connected, and accepts each one or not.
- The device that showed the code is the introducer, for this device only, and only for what its person ticked.
- The pairs shared with all devices are offered without a tick (§3.3): that is what their person chose for every device, "now and later". Nothing else is offered by default. No device keeps an "introducer" flag that could act later without a person.

**Arrivals are visible everywhere.**
- The other devices see the new device as new (§3.1), with who introduced it.
- If they share folders with "all my devices", it is offered them only once their person keeps it.
- Their person can also offer it folders of their own.

**Compared with Syncthing's introducer:**

| | Syncthing introducer | Wasl introductions |
|---|---|---|
| Who can bring in a device | Devices marked introducer, forever | The person pairing, once, after checking four words |
| Other devices learn of it | Silently added | Shown as new, with who added it and when |
| Folder access of the new device | Whatever it is offered, auto-accepted if set | Only folders offered to it by name or shared with all devices, accepted there; on other devices, nothing until kept |
| Undo | Remove on the introducer, may come back | Stop sharing, withdraw, decline, or remove (signed, permanent, reaches all) |
| Words | Introducer, auto accept, device ID | "Added by", "offers you", "Keep / Remove" |

## 4. Security notes

- **Offers are data, not commands.**
  - An offer never creates a pair, picks a folder or writes a file.
  - Its name is shown as text, cut to 128 bytes, and stripped of control and bidi characters, as for device names (`clean_name`).
  - Counts are informational.
- **Every request is checked again.**
  - A request for a pair from a device that is no longer allowed is refused.
  - So is a request from one still "new" here, from a stranger, or from beyond the LAN for a LAN pair.
  - The check uses the peer ID the transport authenticated, never anything in the request.
- **A removed device loses everything at once.** It leaves the transport's trusted set as today, and every list and note naming it is ignored.
- **A rogue member can forge little.**
  - It can offer folders, and those are just as visible and still need acceptance.
  - It can make itself "added by" someone, but only within what the group rules already allow (DEVICE_SYNC.md §3 S2-2). The note shows the signer of its `add`, which the group checked.
- **Limits.** At most 64 offers wait for an answer per peer and 256 in all, cut in two passes (security review 2026-10):
  1. each device is cut to 64 on its own, its latest offers first;
  2. the total is counted again and cut to 256, one offer at a time from the device with the most waiting, so a device that offers a lot cannot push out other devices' offers.

  What was cut is still offered and comes when others were answered. "Latest" is by this device's clock.
  - Answered offers are neither counted nor cut (2026-12). Before, declined ones went first, so once the space was full a declined folder was asked about again at each exchange, without end. They can't pile up by themselves: a person answered each one, or answered the same folder from another device, and they go when the sender withdraws the offer or is removed.
  - Offers of folders a pair here already syncs are not counted either: they are in no list, and a person with several devices has one from each for every folder.
- **Names.** Device names and offer names alike lose control and bidi characters (`clean_name`, now also on device names).

## 5. Compatibility

- **An older device (0.3.1) asked for offers** fails to decode `Request::Offers` and answers with a protocol error; the link keeps serving. The asker keeps the offers it already had from that device (none, from a device that never offered). A protocol error is never read as "offers nothing": that dropped the offers kept from the device, so a declined offer came back as new (review of #28).
- **An older device sharing with an upgraded one** keeps working:
  - its shares are "all my devices";
  - the upgraded device serves them to members it knows, and every member present at upgrade is known.
- **An upgraded device sharing with an older one:**
  - the older one asks `Shared` and gets the pairs it is allowed;
  - it can't see offers, so its person uses a share code (still available under "More").
- **A device from before offers followed "all my devices"** (2026-12) offers only the pairs that list the peer, so its app names each device on them; that works with every version. As a receiver it shows the new offers like any other, but asks again about a declined one after a trip, and about one it removed.
- **Store migration 0010** (the next free number; 0006 was taken by the time this was built) adds `pair_shares.all_devices` (default 1), `pair_share_devices`, `device_notes` and `received_offers`.
  - The store does not know the group, so `device_notes` is filled where the group is loaded (`wasl-devices`, `Devices::open`): when there are no notes at all, every member present is noted as known; afterwards each member without a note is noted as new. This device is always known.
  - Unsharing a pair drops its device list with its share; sharing it again starts from "all my devices".

## 6. Surfaces

**Engine.**
- `wasl-store`: the tables above.
- `wasl-net`: `Request::Offers`, `Response::Offers`, `Offer`, `PeerService::offers`, `PeerLink::offers`.
- `wasl-engine` `DeviceService`: per-peer checks and offers.
- `wasl-devices`: fetching offers, notes on arrival, `offers()`, `decline_offer`, `share_pair_with`, `share_with`, `keep_device`.

**Daemon and CLI.**
- IPC: `Offers`, `DeclineOffer{share, from}`, `AcceptOffer{share, from, local_root, name}`, `SharePairWith{id, share, all, devices}`, `ShareWith{id, all, devices}`, `Sharing{id}`, `KeepDevice{id}`; `DeviceInfo` gains `added_by` and `known` (`added_at` was there), both read with defaults from an older daemon. `OfferInfo.with_drive` and `PairSharing.drive_kept_by` (2026-12) are read with defaults too. Offers name their sender because one share can be offered by several devices (§3.3).
- CLI: `wasl device offers`, `wasl device accept`, `wasl device decline`, `wasl device keep`, `wasl pair share --with <device>`; `wasl device list` shows what each device is, new devices and who added them.
- Phone binding (`WaslDevices`): `offers`, `decline_offer`, `accept_offer_as` (and the older `accept_offer`), `keep_device`, `share_pair_with`, `share_with`, `sharing`; `info` carries `added_by`, `known` and `kind`.

**Native UI clients** (separate repositories communicating across `wasl-ipc` / `wasl-ffi`).
- **Devices:**
  - A new device shows "New", who added it, and Keep beside Remove.
  - "Offered to this computer" lists offers with Accept and Decline. Accept asks for the folder, then opens the new pair's preview.
- **A pair's sharing row:** "Shared with …" and a device chooser (All my devices, or chosen ones).
- **Pairing done, on the device that showed the code:** "Offer folders to *name*", none ticked.

**Android** (`ui/devices/Introductions.kt`).
- **Devices:** the same New note with Keep, and "Offered to this phone".
- **The pair screen's Devices section:** "Devices it syncs with" and the same chooser.
- **Pairing done:** "Offer folders to *name*".
- **Accept on the phone** opens the usual new-pair editor, with the offer named at the top. On save the app calls `accept_offer_as` with the pair as edited (§3.3); a Drive folder is optional ([DEVICES_ONLY.md](DEVICES_ONLY.md)). The app's older flow, a pair with a Drive folder and then `accept_offer`, works until it moves over.

**Not built yet:** the "*Laptop* stopped sharing *Projects*" line (§3.2). Today the pair's device runs just fail with "not shared".

## 7. Not in this design

- **Offers through Drive group files**, for devices that are never online together. Offers are only fetched over a link, so both devices must meet once. Group files could carry them later, signed by the sender.
- **Limiting which devices may add others** (group-level roles). That needs a new signed operation every member understands, and it is the next step if wanted. Until then, the arrivals gate (§3.1) bounds what a device added by surprise can reach.
- **Merging two existing groups** (two people's devices). Unchanged: joining replaces the joiner's group.
