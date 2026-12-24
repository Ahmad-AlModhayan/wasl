//! Device sync for the phone (docs/DEVICE_SYNC.md, SRS FR-N12): this phone in the group, pairing,
//! and running pairs with the devices it is connected to.
//!
//! The app decides when the phone takes part: it opens a [`WaslDevices`] while the app is open,
//! while charging on Wi-Fi (when the person allows it) and during a sync session the person
//! started, and closes it otherwise. Outside those windows a pair synced only with devices waits;
//! the app says "Waiting for <device>". While open, the phone listens for its devices, finds them
//! on the LAN (the app holds a multicast lock) and, when a pair asks for it, beyond the LAN through
//! Drive.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use wasl_devices::{
    DEFAULT_PORT, DeviceConfig, DevicePort, Devices, DevicesInfo, OfferInfo, PairSharing, Pairing,
    PairingStatus, ReachPolicy,
};
use wasl_engine::RunOutcome;
use wasl_net::{IdentityError, KeyStore};
use wasl_store::Pair;
use zeroize::Zeroizing;

use crate::{PairRuleError, WaslEngine, WaslError, failed, other, pair_err, pair_rule_err, right_away};

/// Why [`WaslDevices::connect_typed`] didn't connect.
// A uniffi error enum can't box a record, and the refusal is returned once per tap.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum ConnectError {
    /// The device and this one share no protocol version: one of them needs an update. The words
    /// say which, in the language asked for, with a stable key and the device in the values.
    #[error("{}", update.words.text)]
    NeedsUpdate { update: wasl_proto::DeviceNeedsUpdate },
    /// The device's key was refused, and one of the two was reset since they were paired. For the
    /// other device, `reset.device` is the old entry: offer to remove it
    /// ([`WaslDevices::remove_device`]) and to pair again, and ask first.
    #[error("{}", reset.words.text)]
    WasReset { reset: wasl_proto::DeviceWasReset },
    /// Anything else (not found, not reachable, not one of the group's devices), in English.
    #[error("{detail}")]
    Failed { detail: String },
}

/// Why [`WaslDevices::invite_by`] made no code.
// A uniffi error enum can't box a record, and the refusal is returned once per tap.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum InviteError {
    /// The catalogue's entry (`pair.*`), in the language asked for.
    #[error("{}", words.text)]
    Refused { words: wasl_proto::Rendered },
}

/// Where the phone keeps its device key's 32-byte seed: wrapped by an Android Keystore key, so it
/// never leaves the device in the clear.
#[uniffi::export(with_foreign)]
pub trait DeviceKeyStore: Send + Sync {
    /// The stored seed, if any.
    fn load(&self) -> Result<Option<Vec<u8>>, WaslError>;
    /// Stores the seed, replacing any previous one.
    fn save(&self, seed: Vec<u8>) -> Result<(), WaslError>;
}

struct KeyStoreBridge(Arc<dyn DeviceKeyStore>);

impl KeyStore for KeyStoreBridge {
    fn load(&self) -> Result<Option<Zeroizing<[u8; 32]>>, IdentityError> {
        let Some(seed) = self
            .0
            .load()
            .map_err(|e| IdentityError::KeyStore(e.to_string()))?
        else {
            return Ok(None);
        };
        let seed = Zeroizing::new(seed);
        let arr: [u8; 32] = seed
            .as_slice()
            .try_into()
            .map_err(|_| IdentityError::KeyStore("the stored device key is damaged".into()))?;
        Ok(Some(Zeroizing::new(arr)))
    }

    fn save(&self, seed: &[u8; 32]) -> Result<(), IdentityError> {
        self.0
            .save(seed.to_vec())
            .map_err(|e| IdentityError::KeyStore(e.to_string()))
    }
}

/// Is told about changes the screens show (pairing stages, devices, a peer's news).
#[uniffi::export(with_foreign)]
pub trait DeviceEvents: Send + Sync {
    /// Pairing or the device list changed: read [`WaslDevices::pairing_status`] / `info` again.
    fn changed(&self);
    /// A device says `pair_id` changed there: sync it, as [`wasl_engine::Trigger::Instant`].
    fn pair_changed(&self, pair_id: String);
}

/// Where and how the phone takes part.
#[derive(Debug, Clone, uniffi::Record)]
pub struct DevicesInit {
    /// The app's private files folder (the group file lives here).
    pub data_dir: String,
    pub device_name: String,
    /// The UDP port to listen on. 0: the usual one (`WaslDevices.port`), or with `bind_address` a
    /// free one. A port saved with `WaslDevices.set_port` goes first.
    pub port: u16,
    /// The address to listen on; `None` is every interface, IPv4 and IPv6 (tests use 127.0.0.1).
    pub bind_address: Option<String>,
    /// Announce and look for devices on the LAN (needs a multicast lock held by the app).
    pub discover: bool,
}

/// This phone as a device.
#[derive(uniffi::Object)]
pub struct WaslDevices {
    devices: Arc<Devices>,
    pairing: Arc<Pairing>,
    engine: Arc<WaslEngine>,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// The runtime the object was opened on: calls from the app's threads enter it, so work
    /// they start (pairing, timers) has a reactor.
    rt: tokio::runtime::Handle,
}

#[uniffi::export(async_runtime = "tokio")]
impl WaslDevices {
    /// Starts taking part: loads (or creates) the key and the group, listens, and looks for the
    /// group's devices. Close it when the phone should stop.
    #[uniffi::constructor]
    pub async fn open(
        engine: Arc<WaslEngine>,
        init: DevicesInit,
        key_store: Arc<dyn DeviceKeyStore>,
        events: Arc<dyn DeviceEvents>,
    ) -> Result<Arc<WaslDevices>, WaslError> {
        let env = engine.env.clone();
        let open: wasl_devices::OpenFolder = Arc::new(move |p| {
            use wasl_engine::Environment as _;
            env.local_fs(p)
        });
        let cfg = DeviceConfig {
            listen: match &init.bind_address {
                Some(ip) => SocketAddr::new(ip.parse().map_err(other)?, init.port),
                // every address: the app's default. Tests set `bind_address`.
                None => wasl_net::every_address(if init.port == 0 { DEFAULT_PORT } else { init.port }),
            },
            discover: init.discover,
            nets: wasl_net::Nets::system(),
            kind: wasl_proto::DeviceKind::Phone,
        };
        // On a thread of its own: it may wait a moment for the port, and an app may open its
        // devices from its main thread.
        let store = engine.engine.store().clone();
        let device_name = init.device_name.clone();
        let data_dir = init.data_dir.clone();
        let (devices, mut notified) = tokio::task::spawn_blocking(move || {
            Devices::open(
                std::path::Path::new(&data_dir),
                &KeyStoreBridge(key_store),
                store,
                open,
                &device_name,
                &cfg,
            )
        })
        .await
        .map_err(other)?
        .map_err(other)?;
        // The phone's Drive call and device call take one lock per pair (wasl#20).
        devices.set_pair_locks(engine.engine.pair_locks());
        let env = engine.env.clone();
        devices.set_device_state(move || {
            use wasl_engine::Environment as _;
            env.device_state()
        });
        // Arrivals and offers change on their own (docs/INTRODUCTIONS.md).
        // A device coming or going moves the statuses of the folders shared with it (issue #32).
        engine.set_devices(Some(devices.clone()));
        let (ev, status) = (events.clone(), Arc::downgrade(&engine));
        devices.on_change(Arc::new(move || {
            ev.changed();
            if let Some(engine) = status.upgrade() {
                engine.poke_status();
            }
        }));
        let ev = events.clone();
        let pairing = Arc::new(Pairing::new(devices.clone(), Arc::new(move || ev.changed())));
        let mut tasks = Vec::new();
        let ev = events.clone();
        tasks.push(tokio::spawn(async move {
            while let Some(pair_id) = notified.recv().await {
                ev.pair_changed(pair_id);
            }
        }));
        let policy = Arc::new(ReachPolicy::new(
            engine.engine.store().clone(),
            engine.env.client.clone(),
            std::path::PathBuf::from(&engine.env.init.staging_dir).join("rendezvous"),
        ));
        // The group files in Drive's app-data folder, for members never online together with
        // this phone (docs/SECURITY.md S2-1).
        let board = policy.clone();
        tasks.push(tokio::spawn(wasl_devices::board::run(
            devices.clone(),
            move || board.board(),
            wasl_devices::BoardTiming::default(),
        )));
        tasks.push(tokio::spawn(wasl_devices::reach::run(
            devices.clone(),
            move || policy.current(),
            wasl_net::stun::DEFAULT_SERVERS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            wasl_devices::ReachTiming::default(),
        )));
        Ok(Arc::new(WaslDevices {
            devices,
            pairing,
            engine,
            tasks: Mutex::new(tasks),
            rt: tokio::runtime::Handle::current(),
        }))
    }

    /// Where each device of the group stands in `lang`: online, syncing, last seen (the time is a
    /// value of the words, and `last_seen_at` is the moment) or can't reach, with a stable key. The
    /// same states the desktop's `wasl status --json` gives.
    pub fn device_statuses(&self, lang: wasl_proto::Lang) -> Vec<wasl_proto::DeviceStatus> {
        let _rt = self.rt.enter();
        self.devices.device_statuses(lang)
    }

    /// This phone and the group's devices, with who is connected and how.
    pub fn info(&self) -> DevicesInfo {
        let _rt = self.rt.enter();
        let d = &self.devices;
        DevicesInfo {
            enabled: true,
            listen: d.local_addr().ok().map(|a| a.to_string()),
            devices: d.device_infos(),
        }
    }

    /// The port this phone listens on, for the advanced settings.
    pub fn port(&self, lang: wasl_proto::Lang) -> DevicePort {
        let _rt = self.rt.enter();
        self.devices.port(lang)
    }

    /// Saves the port to listen on (`None`: the usual one). It takes effect the next time the
    /// phone's devices are opened.
    pub fn set_port(&self, port: Option<u16>) -> Result<(), WaslError> {
        let _rt = self.rt.enter();
        self.devices.set_port(port).map_err(other)
    }

    /// Opens a pairing code (shown as a QR) for a new device.
    pub fn invite(&self) -> Result<PairingStatus, WaslError> {
        let _rt = self.rt.enter();
        self.pairing.invite().map_err(|e| other(e.to_string()))
    }

    /// [`WaslDevices::invite`] with a code that leads to this phone one chosen way. A way that
    /// isn't there now (Tailscale is off, the address can't be one) is refused with the
    /// catalogue's words in `lang`, before a code is made.
    // A uniffi error enum can't box a record, and the refusal is returned once per tap.
    #[allow(clippy::result_large_err)]
    pub fn invite_by(
        &self,
        find_by: wasl_core::FindBy,
        lang: wasl_proto::Lang,
    ) -> Result<PairingStatus, InviteError> {
        let _rt = self.rt.enter();
        self.pairing
            .invite_by(&find_by)
            .map_err(|e| InviteError::Refused { words: e.words(lang) })
    }

    /// Joins the device whose code was scanned, or whose 8 characters were typed (any case, dash
    /// and spaces optional). Follow it with `pairing_status`: a code that can't be read, doesn't
    /// match or has expired ends as `Failed` with a catalogue key in `failure`.
    pub fn join(&self, code: String) -> Result<(), WaslError> {
        self.join_at(code, Vec::new())
    }

    /// [`WaslDevices::join`] for a network where discovery is blocked: for a typed code, also tries
    /// `addresses` (`ip:port` of the device showing the code) first.
    pub fn join_at(&self, code: String, addresses: Vec<String>) -> Result<(), WaslError> {
        let _rt = self.rt.enter();
        self.pairing.join_at(&code, &addresses).map_err(other)
    }

    pub fn pairing_status(&self) -> PairingStatus {
        let _rt = self.rt.enter();
        self.pairing.status()
    }

    /// The person says the four words match (`accept`), or not.
    pub fn confirm_pairing(&self, accept: bool) -> Result<PairingStatus, WaslError> {
        let _rt = self.rt.enter();
        self.pairing.confirm(accept).map_err(other)
    }

    pub fn cancel_pairing(&self) {
        let _rt = self.rt.enter();
        self.pairing.cancel();
    }

    /// What device sync may spend on compression (docs/COMPRESSION.md §2.3): on a metered network
    /// it asks peers to compress harder; on battery it compresses what it sends only lightly. Call
    /// when the network or the charger changes.
    pub fn set_budget(&self, metered: bool, on_battery: bool) {
        let _rt = self.rt.enter();
        self.devices.set_budget(metered, on_battery);
    }

    /// Looks for the devices that are not connected now. Call when the person opens the app: a
    /// device that stays away is otherwise looked for less and less often.
    pub fn look_for_devices(&self) {
        let _rt = self.rt.enter();
        self.devices.look_for_devices();
    }

    /// Removes another device from the group.
    pub fn remove_device(&self, id: String) -> Result<(), WaslError> {
        let _rt = self.rt.enter();
        let id = wasl_net::DeviceId::parse(&id).map_err(other)?;
        if id == self.devices.id() {
            return Err(other("Remove this phone from another of your devices."));
        }
        self.devices.remove_member(id).map_err(other)?;
        Ok(())
    }

    /// Connects to a device of the group at `host:port`. A device that needs an update, or this
    /// one, comes back as a generic network failure; [`WaslDevices::connect_typed`] names it.
    pub async fn connect(&self, address: String) -> Result<String, WaslError> {
        let addrs: Vec<SocketAddr> = tokio::net::lookup_host(address.as_str())
            .await
            .map_err(other)?
            .collect();
        let detail = match self.devices.connect_any(&addrs).await {
            Some(Ok(id)) => return Ok(id.to_string()),
            Some(Err(e)) => e.to_string(),
            None => format!("Can't find {address}"),
        };
        Err(WaslError::Network { detail })
    }

    /// [`WaslDevices::connect`] with its reasons typed: a device that can't be connected because
    /// one of the two needs an update (the two share no protocol version) is
    /// [`ConnectError::NeedsUpdate`], with the device's ID and name, which side is behind, and
    /// the words for a person in `lang` (the same words as the desktop's). One refused because it
    /// or this device was reset is [`ConnectError::WasReset`]. Any other failure is
    /// [`ConnectError::Failed`]. Added beside `connect` so existing app code keeps working.
    // A uniffi error enum can't box a record, and the reason is returned once per tap.
    #[allow(clippy::result_large_err)]
    pub async fn connect_typed(
        &self,
        address: String,
        lang: wasl_proto::Lang,
    ) -> Result<String, ConnectError> {
        let addrs: Vec<SocketAddr> = tokio::net::lookup_host(address.as_str())
            .await
            .map_err(|e| ConnectError::Failed {
                detail: e.to_string(),
            })?
            .collect();
        match self.devices.connect_any(&addrs).await {
            Some(Ok(id)) => Ok(id.to_string()),
            Some(Err(wasl_devices::ConnectError::NeedsUpdate(n))) => Err(ConnectError::NeedsUpdate {
                update: n.in_lang(lang),
            }),
            Some(Err(wasl_devices::ConnectError::WasReset(r))) => Err(ConnectError::WasReset {
                reset: r.in_lang(lang),
            }),
            Some(Err(wasl_devices::ConnectError::Removed(_))) => Err(ConnectError::Failed {
                detail: wasl_proto::words::render(
                    "pair.device_removed",
                    &wasl_proto::words::Values::default(),
                    lang,
                    None,
                    &[],
                    &mut |_| {},
                )
                .text,
            }),
            Some(Err(e)) => Err(ConnectError::Failed {
                detail: e.to_string(),
            }),
            None => Err(ConnectError::Failed {
                detail: format!("Can't find {address}"),
            }),
        }
    }

    /// Shares a pair with the group under a new code, or under `code` from another device;
    /// a pair already shared keeps its code. Returns the code.
    pub fn share_pair(&self, pair_id: String, code: Option<String>) -> Result<String, WaslError> {
        let _rt = self.rt.enter();
        let store = self.engine.engine.store().clone();
        let s = store.lock();
        let (share, pair) = share_to_use(&s, &pair_id, code)?;
        s.set_share_id(&pair_id, &share.to_hex())?;
        if pair.route == wasl_core::Route::Drive {
            let route = if pair.drive_folder_id.is_some() {
                wasl_core::Route::DriveAndDevices
            } else {
                wasl_core::Route::Devices
            };
            s.set_pair_route(&pair_id, route)?;
        }
        Ok(share.to_hex())
    }

    pub fn share_code(&self, pair_id: String) -> Result<Option<String>, WaslError> {
        let _rt = self.rt.enter();
        Ok(self.engine.engine.store().lock().share_id(&pair_id)?)
    }

    /// Stops syncing a pair with devices; a pair with a Drive folder goes back to Drive only.
    pub fn unshare_pair(&self, pair_id: String) -> Result<(), WaslError> {
        let _rt = self.rt.enter();
        let store = self.engine.engine.store().clone();
        let s = store.lock();
        s.remove_share_id(&pair_id)?;
        if let Some(pair) = s.get_pair(&pair_id)?
            && pair.route != wasl_core::Route::Drive
            && pair.drive_folder_id.is_some()
        {
            s.set_pair_route(&pair_id, wasl_core::Route::Drive)?;
        }
        Ok(())
    }

    /// Keeps a device another device added (docs/INTRODUCTIONS.md §3.1): it is known on this
    /// phone and gets the folders shared with all devices.
    pub fn keep_device(&self, id: String) -> Result<(), WaslError> {
        let _rt = self.rt.enter();
        let id = wasl_net::DeviceId::parse(&id).map_err(other)?;
        self.devices.keep_device(id).map_err(other)
    }

    /// Who a shared pair is served to; `None` when it isn't shared.
    pub fn sharing(&self, pair_id: String) -> Result<Option<PairSharing>, WaslError> {
        let _rt = self.rt.enter();
        self.devices.sharing(&pair_id).map_err(other)
    }

    /// Sets who a pair shared with `share_pair` is served to (§3.2): every device known here
    /// (`all_devices`), and the `devices` named (`WASL-…`), each of which is offered the pair.
    pub fn share_with(
        &self,
        pair_id: String,
        all_devices: bool,
        devices: Vec<String>,
    ) -> Result<(), WaslError> {
        let _rt = self.rt.enter();
        let ids = devices
            .iter()
            .map(|d| wasl_net::DeviceId::parse(d).map_err(other))
            .collect::<Result<Vec<_>, _>>()?;
        self.devices
            .share_with(&pair_id, all_devices, &ids)
            .map_err(other)
    }

    /// Shares a pair and says with whom, like `share_pair` and then `share_with` but in one step:
    /// a device that isn't chosen never sees it, and the connected devices are told at once.
    /// `code` is as for `share_pair`; without it a pair shared already keeps its code and only its
    /// devices change. With `all_devices` false and no
    /// `devices` it is shared, with no device yet. Returns the code.
    pub fn share_pair_with(
        &self,
        pair_id: String,
        code: Option<String>,
        all_devices: bool,
        devices: Vec<String>,
    ) -> Result<String, WaslError> {
        let _rt = self.rt.enter();
        let ids = devices
            .iter()
            .map(|d| wasl_net::DeviceId::parse(d).map_err(other))
            .collect::<Result<Vec<_>, _>>()?;
        let given = code.is_some();
        let (share, _) = share_to_use(&self.engine.engine.store().lock(), &pair_id, code)?;
        let share = self
            .devices
            .share_pair_with(&pair_id, given.then_some(share), all_devices, &ids)
            .map_err(other)?;
        Ok(share.to_hex())
    }

    /// The folders the group's devices offer this phone (§3.3), each sender apart.
    pub fn offers(&self) -> Vec<OfferInfo> {
        let _rt = self.rt.enter();
        self.devices.offers()
    }

    /// Hides `from`'s offer of `share` on this phone.
    pub fn decline_offer(&self, share: String, from: String) -> Result<(), WaslError> {
        let _rt = self.rt.enter();
        let from = wasl_net::DeviceId::parse(&from).map_err(other)?;
        self.devices.decline_offer(&share, from).map_err(other)
    }

    /// Accepts `from`'s offer of `share` on the folder `wanted` names, the same call and the same
    /// rules as the desktop (`wasl_pairs::Pairs::accept_offer`). A pair already on that folder
    /// joins the offer, keeping its own options; otherwise `wanted` is recorded as a new pair that
    /// syncs with devices, and with Drive too when it names an account and a Drive folder. An empty
    /// name takes the offered one, and a folder given by its path is made if missing. The pair is
    /// shared with the offering device only and held for its preview. Returns the pair as recorded.
    /// A refusal is typed and worded in `lang`.
    // A uniffi error enum can't box a record, and the refusal is returned once per tap.
    #[allow(clippy::result_large_err)]
    pub fn accept_offer_as(
        &self,
        share: String,
        from: String,
        wanted: Pair,
        lang: wasl_proto::Lang,
    ) -> Result<Pair, PairRuleError> {
        let _rt = self.rt.enter();
        let (share, from) = offer_ids(&share, &from).map_err(failed)?;
        let accepted = right_away(self.engine.pairs.accept_offer(
            &self.engine.engine,
            &self.devices,
            share,
            from,
            wanted,
        ))
        .map_err(failed)?
        .map_err(|e| pair_rule_err(e, lang));
        self.engine.touched();
        accepted
    }

    /// Accepts `from`'s offer of `share` for the pair `pair_id`, which the app made first. Kept for
    /// apps that don't call [`WaslDevices::accept_offer_as`] yet; the rules are the same.
    pub fn accept_offer(&self, pair_id: String, share: String, from: String) -> Result<(), WaslError> {
        let _rt = self.rt.enter();
        let (share, from) = offer_ids(&share, &from)?;
        if self.engine.engine.store().lock().get_pair(&pair_id)?.is_none() {
            return Err(WaslError::NotFound {
                detail: format!("No pair {pair_id}"),
            });
        }
        let joined = self
            .engine
            .pairs
            .join_offer(&self.engine.engine, &self.devices, share, from, &pair_id)
            .map(|_| ())
            .map_err(pair_err);
        self.engine.touched();
        joined
    }

    /// Syncs a pair with the connected devices only, because the person asked, and looks for the
    /// devices that are away. Only for the person's own "Sync now": it goes on whatever the folder's
    /// conditions say. Anything else calls [`WaslDevices::sync_pair_as`].
    pub async fn sync_pair(&self, pair_id: String) -> Result<RunOutcome, WaslError> {
        self.sync_pair_as(pair_id, wasl_engine::Trigger::Manual).await
    }

    /// Syncs a pair with the connected devices only, and says what started it: after
    /// [`DeviceEvents::pair_changed`], a change here or a device that appeared it is
    /// `Trigger::Instant`, and by the folder's interval `Trigger::Schedule`. Those wait for the
    /// folder's conditions (only on Wi-Fi, charging): the outcome is then skipped, with its
    /// `blocker`. So does one of a paused folder. `WaslEngine::run_pair` runs the pair's whole route.
    pub async fn sync_pair_as(
        &self,
        pair_id: String,
        trigger: wasl_engine::Trigger,
    ) -> Result<RunOutcome, WaslError> {
        let pair = self
            .engine
            .engine
            .store()
            .lock()
            .get_pair(&pair_id)?
            .ok_or_else(|| WaslError::NotFound {
                detail: format!("No pair {pair_id}"),
            })?;
        Ok(self
            .engine
            .pairs
            .run_devices_part(&self.devices, &pair, trigger)
            .await)
    }

    /// Stops taking part (named apart from Kotlin's `close`, which frees the object): closes the endpoint, discovery and the background work.
    pub fn shutdown(&self) {
        let _rt = self.rt.enter();
        self.pairing.cancel();
        for t in self.tasks.lock().unwrap_or_else(|p| p.into_inner()).drain(..) {
            t.abort();
        }
        self.devices.close();
        self.engine.set_devices(None);
        self.engine.poke_status();
    }
}

fn offer_ids(share: &str, from: &str) -> Result<(wasl_net::ShareId, wasl_net::DeviceId), WaslError> {
    Ok((
        wasl_net::ShareId::from_hex(share.trim()).ok_or_else(|| other("Not a share code"))?,
        wasl_net::DeviceId::parse(from).map_err(other)?,
    ))
}

/// The code to share a pair as: `code` when given, else the one it has, else a new one. Refused when
/// it is no code or another pair here uses it. And the pair.
fn share_to_use(
    s: &wasl_store::Store,
    pair_id: &str,
    code: Option<String>,
) -> Result<(wasl_net::ShareId, wasl_store::Pair), WaslError> {
    let pair = s.get_pair(pair_id)?.ok_or_else(|| WaslError::NotFound {
        detail: format!("No pair {pair_id}"),
    })?;
    let existing = s.share_id(pair_id)?;
    let share = match (code, existing) {
        (Some(c), _) => wasl_net::ShareId::from_hex(c.trim()).ok_or_else(|| other("Not a share code"))?,
        (None, Some(old)) => {
            wasl_net::ShareId::from_hex(&old).ok_or_else(|| other("This pair's share code is damaged"))?
        }
        (None, None) => wasl_net::ShareId::random(),
    };
    if let Some(other_pair) = s.pair_for_share(&share.to_hex())?
        && other_pair != pair_id
    {
        return Err(other("Another pair on this phone already uses that share code."));
    }
    Ok((share, pair))
}
