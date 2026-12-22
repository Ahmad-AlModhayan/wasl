# Wasl user guide

Wasl keeps folders on your devices in sync with Google Drive, with your other devices, or both. The Android, Windows
and Mac apps are free.

## First run

On Android, open the app and follow the setup: allow All files access and notifications, and turn off battery
optimization for Wasl. Location is optional. Wasl needs it only for rules that name Wi-Fi networks.

On a computer, open Wasl after installing it.

To sync with Google Drive, add your Google account. Syncing only between your own devices needs no Google account.

## Add a device

1. On the first device, open **Devices** (on Android it is under **Settings**) and choose **Add a device**.
2. On the other device, choose **Join a device**. Scan the code or enter it.
3. Both devices show four words. Confirm only if they are the same, in the same order.

## Add a folder

Wasl calls a synced folder a **folder pair**.

1. Choose **New pair** on Android, or **Add folder pair** on a computer.
2. Choose the folder and where it syncs: a Drive folder, your devices, or both.
3. For a Drive folder, choose a method:

| Method | Use it for |
|---|---|
| Two-way | Folders you edit on both sides |
| Upload only | Photo backup, recordings, exports |
| Upload then delete | Moving files off this device |
| Upload mirror | Drive always matches this folder |
| Download only | Files you want offline |
| Download then delete | Moving files from Drive to this device |
| Download mirror | This folder always matches Drive |

4. Check the preview and start the sync. A new pair moves nothing before that.

Mirror and "then delete" methods remove files. Read the preview first.

## Folder settings

Each pair can have rules for when it runs (Wi-Fi, metered network, roaming, charging, battery level), which files it
takes (patterns, subfolders, size), and what to do in a conflict.

Google Docs, Sheets and Slides are saved as Office files or PDF. These copies are never uploaded back.

## Keeping your files safe

- **Conflicts:** when a file changed on both sides, the default is to keep both. One gets a name like
  `report (conflicted copy from Pixel, 2026-09-30 14-03).docx`. Look under **Problems**.
- **Recycle bin:** a file that a sync removes or replaces on your device goes to Wasl's recycle bin first. It stays
  there for the time you set. Files removed on Drive go to Drive's own bin.
- **Large deletions:** if a sync would delete many files, it stops and asks you first.
- **Versions:** on Android, a file in Drive has a **Versions** screen where you can restore an older one.

## Status

Each pair shows whether it is up to date, syncing, waiting, paused or needs you, and what to do. On Android, a
notification shows the same while a pair is on. From a terminal, `wasl status` prints it.

## Encryption vaults (Android: Settings → Vaults)

A vault is a Drive folder whose file names and contents are encrypted on your device before upload. Create it with a
passphrase, then create a pair on an **empty** Drive folder and choose the vault. If you lose the passphrase, the data
is lost. There is no recovery. See [ENCRYPTION.md](ENCRYPTION.md).

## More on Android

- **Instant sync** (Settings): picks up changes on the phone within seconds. Without it, pairs run on a schedule.
- **Drive in the Files app:** Wasl appears as a location. You can also browse Drive from **Settings → Browse Drive**.
- **Backup and restore** (Settings): saves your pairs and settings to Drive or to a file.

## AI agents (computer)

Connect an AI agent to Wasl and its changes in a synced folder stay **on this computer** until you decide. Connect
Claude Code from the **Agent changes** screen. Start any other command-line agent through Wasl, in the folder it
should work in:

```sh
wasl agent run --as gemini -- gemini
```

Then, under **Agent changes**, look at each file and choose:

- **Accept:** the changes sync everywhere.
- **Revert:** the files go back to how they were. The agent's versions go to the recycle bin. A file you changed
  after the agent finished is left alone.

Wasl does not hold changes from an agent that is not connected this way. See [AGENT_CHANGES.md](AGENT_CHANGES.md).

## If something does not sync

Look under **Problems**. On Android, **Settings → Diagnostics** checks permissions, battery settings, background work
and the connection to Drive.
