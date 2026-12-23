# Wasl architecture

This page describes the code in this repository: the engine, the desktop daemon, the local protocol, the command line and the phone binding.

## The parts

```
  wasl (CLI)          a desktop app                an Android app
      |                    |                             |
      +---- wasl-ipc ------+                      libwasl (wasl-ffi)
                 |                                       |
               wasld                                     |
                 |                                       |
                 +------ pairs, engine, devices ---------+
                                     |
                Google Drive    other devices    local folders
```

- On a computer, `wasld` owns the engine and the database. It runs one per user. The CLI and any app are clients of it.
- On a phone, the engine runs inside the app's own process, through `libwasl`.
- The engine decides what changes in files. Apps give it file access, access tokens and device state, and show what it reports.

## Crates

The workspace is in `engine/crates/`.

| Layer | Crate | What it does |
|---|---|---|
| Shared types | `wasl-proto` | Data types, constants, and the catalogue of status and error words |
| Rules and formats | `wasl-core` | Three-way planner, version vectors, safety guards, name identity. No I/O, clock or randomness |
| | `wasl-ignore` | Include and exclude rules, `.waslignore`, presets |
| | `wasl-crypto` | Vault formats v1 and v2 |
| | `wasl-chunk` | Content-defined chunking and file assembly |
| Storage and transport | `wasl-fs` | Local files: scan, hash, atomic install, name rules |
| | `wasl-store` | The SQLite database and its migrations |
| | `wasl-drive` | Google Drive REST client |
| | `wasl-net` | Device identity, pairing, signed group, QUIC, discovery, internet reach |
| Engine | `wasl-engine` | Runs pairs, applies changes, agent changesets, undo, op-log |
| | `wasl-pairs` | The rules for pairs and the operations on them, one copy for every app |
| | `wasl-devices` | This device in its group: key, group file, pairing, running device sync |
| Files on demand | `wasl-vfs` | Block cache, pins, byte-range reads |
| | `wasl-vfs-windows` | Windows Cloud Files back end |
| | `wasl-vfs-fuse` | Linux FUSE back end |
| Programs and bindings | `wasld` | The desktop daemon |
| | `wasl-cli` | The `wasl` command |
| | `wasl-ipc` | The local protocol |
| | `wasl-ffi` | UniFFI bindings, built as `libwasl` |

`wasl-proto`, `wasl-ipc` and `wasl-cli` are Apache-2.0. The other crates are AGPL-3.0-only. No Apache crate may depend on an AGPL crate. `engine/scripts/check-license-boundaries.py` checks this.

## Words used here

A **pair** is a folder on this device kept in step with a copy elsewhere. Apps call it a synced folder. Its **route** says where the other copies are: Drive, Devices, or both. Every new pair waits for a preview before anything moves. See [`CONTEXT.md`](../CONTEXT.md).

## Who owns which state

| Store | What it holds | Who writes it |
|---|---|---|
| `wasl.db` (SQLite, in the data folder) | Pairs, settings, accounts, the last synced state of each file, run history, conflicts, plans waiting for approval, bin records, Drive metadata cache, unfinished uploads, device index and chunk lists, device notes and shares, views, vaults, agent changesets, the op-log | `wasl-store`, called by the process that hosts the engine: `wasld`, or the app on a phone |
| `group.json` | The signed list of operations that says which devices are in the group | `wasl-devices` |
| Device key | The seed of this device's identity | `wasl-devices`, through a key store: the OS keychain on a computer, one the app supplies on a phone |
| Google tokens | Access to Drive | Desktop: `wasld`, in the OS keychain. Phone: the app signs in and hands the engine a token when asked |
| Vault keys (computer) | Keys of unlocked vaults | `wasld`, in the OS keychain |
| `ipc.token` | The secret both ends of the local protocol must know | `wasld` creates it. Clients only read it |
| `bin/` | Old copies of deleted and replaced local files | `wasl-engine` |
| `agent/`, `agent-undo/` | Saved content for agent changesets and undo | `wasl-engine` |
| `views/` (computer) | Cache of read-only on-demand views | `wasld` |
| The synced folder itself | The person's files | The person, and `wasl-engine` when it applies a plan |
| The Drive folder | The same files, or encrypted ones plus `vault.json` | `wasl-engine` through `wasl-drive` |
| Drive app-data folder | Signed rendezvous files: `peers/`, `offers/`, `group/` | `wasl-devices` |

The command line does not open the database. It asks `wasld`.

## The two sync pipelines

The route picks the pipeline. On a computer, `wasld` reads it. A pair with both routes runs Drive first, then devices, and reports one result. If the devices deleted or replaced files here, the Drive part runs once more in the same run; and until the first sync with a Drive folder added later has gone through, the devices go before Drive too. On a phone, the app reads the route, runs each pipeline and joins the results.

### Drive

1. `wasl-engine` lists the local folder (`wasl-fs`), the Drive folder (`wasl-drive`, using the Changes feed) and reads the last synced state (`wasl-store`).
2. The planner in `wasl-core` compares the three and returns a plan. Safety guards can stop a plan until the person approves it.
3. The executor in `wasl-engine` carries it out and saves the new state of each file as it finishes, so an interrupted run keeps what it did.

A vault pair uses the same pipeline. Its remote encrypts names and contents with `wasl-crypto`.

### Devices

1. `wasl-engine` scans the folder into this device's index: a hash, a version vector and a chunk list for each file.
2. It asks each connected device for its changes since the last time and plans them with the N-way merge in `wasl-core`.
3. It builds each file from chunks it already has, fetches the rest over QUIC (`wasl-net`), checks every chunk and the whole file, then installs it.

`wasl-devices` keeps the connections. It is the same code on a computer and on a phone.

Devices find each other in these ways:

- mDNS on the local network.
- The addresses each device saved of the others: home network and Tailscale, IPv4 and IPv6.
- Signed records in the Drive app-data folder, with STUN, gateway port mapping (PCP, NAT-PMP) and hole punching to reach across the internet.

Each synced folder has a reach: the home network only, or the home network and the internet. A home-only folder also syncs over the person's own Tailscale network.

Only devices in the signed group can sync. While a pairing code is open, another device can connect, but only to pair.

## The shared apply step

Both pipelines change local files through `wasl-engine`'s apply module. New content is written and flushed before it takes the file's name. Before a file is replaced, the old one is copied to the bin, or moved there where copying is not possible. A file that changed after the plan was made is left alone until the next run.

## The daemon

`wasld` runs pairs on a schedule and when files change, serves the local protocol, keeps on-demand views mounted and records agent sessions.

## The local protocol

`wasl-ipc` is one JSON value per line, over a Unix domain socket or a Windows named pipe. Only the current user can reach either one: the socket is private to the user in a private folder, and `wasld` gives the pipe an access rule for that user and SYSTEM. Before anything else, both ends prove they know the per-user token, which only the current user can read. The protocol has a version number, so a client and a daemon can check they understand each other. Every request names the version it came with (`Request::since`): a client doesn't send one to a daemon that is too old for it, and a daemon answers one it can't read with "needs an update" and reads on.

## The command line

`wasl` asks `wasld` to do the work. It can also start the daemon and set it to start at login. Its messages are in English and Arabic. It depends on `wasl-ipc` and `wasl-proto` only, so it stays Apache-2.0.

## The phone binding

`wasl-ffi` exposes the engine to Android as `libwasl` with UniFFI. The app implements a few interfaces and the engine calls them:

| Interface | What the app supplies |
|---|---|
| `TokenSource` | Drive access tokens |
| `Platform` | Device state and vault access |
| `SafBridge` | File access through the Storage Access Framework |
| `VaultLocks` | Whether a vault is unlocked on this device, for files on demand |
| `DeviceKeyStore` | Where the device key is kept |
| `ProgressSink`, `StatusSink`, `DeviceEvents` | Updates for the screen |

The app passes the paths for the database, the bin and staged downloads. Scheduling background work is the app's job. What happens to each file is decided inside the engine.

## Further reading

- [Device sync](DEVICE_SYNC.md), [vault encryption](ENCRYPTION.md), [files on demand](ON_DEMAND.md)
- [Agent changes](AGENT_CHANGES.md), [agent undo](AGENT_UNDO.md), [status words](STATUS_WORDS.md)
- [Decision records](adr/)
- [Architecture diagrams](diagrams/architecture.json)
