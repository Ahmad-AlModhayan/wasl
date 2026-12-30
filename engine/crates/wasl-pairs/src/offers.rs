//! Accepting the folders this person's other devices offer (CONTEXT.md, "Accepting an offer").

use crate::contains;
use crate::{PairError, Pairs, Problem, check_in_store, check_without_store, comparable, has_drive};
use wasl_core::Route;
use wasl_devices::Devices;
use wasl_engine::Engine;
use wasl_net::{DeviceId, ShareId};
use wasl_store::{Pair, Store};

impl Pairs {
    /// Accepts `from`'s offer of `share` on the folder `wanted` names. A pair already on that
    /// folder joins the offer: Devices is added to its route and the rest of it stays, so
    /// `wanted`'s other options don't apply. Otherwise `wanted` is recorded as a new pair, named as
    /// offered when it has no name, on route Devices (or Drive and Devices, when the app had the
    /// person choose a Drive folder too), its folder made if missing.
    ///
    /// Either way the share starts narrow, with the offering device only, and the pair is held for
    /// its preview. Returns the pair as recorded; a refusal changes nothing.
    pub async fn accept_offer(
        &self,
        engine: &Engine,
        devices: &Devices,
        share: ShareId,
        from: DeviceId,
        mut wanted: Pair,
    ) -> Result<Pair, PairError> {
        let share = share.to_hex();
        let offered = self.offered_name(devices, &share, from, "")?;
        if let Some(here) = self.pair_on(&wanted.local_root)? {
            return self.join(engine, devices, &share, from, &here.id);
        }
        if wanted.name.trim().is_empty() {
            wanted.name = offered;
        }
        wanted.route = if has_drive(&wanted) {
            Route::DriveAndDevices
        } else {
            Route::Devices
        };
        wanted.status.hold_for_preview = true;
        // Ahead of the vault's remote call and the folder, so a refusal leaves neither behind.
        self.check(&wanted)?;
        if has_drive(&wanted) {
            self.env.link_vault(&mut wanted).await.map_err(PairError::Vault)?;
        }
        make_folder(&wanted.local_root)?;
        let accept = || -> Result<(), PairError> {
            // The rules again under the lock the pair is saved with, as in `create` (#60).
            let mut s = self.store.lock();
            check_in_store(&s, &wanted)?;
            check_share(&s, &share, &wanted.id)?;
            s.create_pair(&wanted)?;
            if let Err(e) = s.accept_received_share(&wanted.id, &share, &from.to_string(), None) {
                let _ = s.delete_pair(&wanted.id);
                return Err(e.into());
            }
            Ok(())
        };
        // Its sender may have been removed meanwhile: linking the vault asks Drive.
        devices.while_member(from, accept).ok_or(Problem::OfferGone)??;
        devices.changed();
        Ok(wanted)
    }

    /// Accepts `from`'s offer of `share` for the pair `id`, which is on this device already: what
    /// [`Pairs::accept_offer`] does for a folder that has a pair. Accepted for that pair already, it
    /// stays as it is.
    pub fn join_offer(
        &self,
        engine: &Engine,
        devices: &Devices,
        share: ShareId,
        from: DeviceId,
        id: &str,
    ) -> Result<Pair, PairError> {
        let share = share.to_hex();
        self.offered_name(devices, &share, from, id)?;
        self.join(engine, devices, &share, from, id)
    }

    fn join(
        &self,
        engine: &Engine,
        devices: &Devices,
        share: &str,
        from: DeviceId,
        id: &str,
    ) -> Result<Pair, PairError> {
        // Every run of the pair holds this lock, and a Drive run lifts the hold when it starts on
        // its plan: joining in the middle of one would lose the preview.
        let lock = engine.pair_locks().try_acquire(id);
        let accept = || -> Result<Pair, PairError> {
            let mut s = self.store.lock();
            let mut pair = s
                .get_pair(id)?
                .ok_or_else(|| PairError::Refused(format!("No pair {id}")))?;
            check_share(&s, share, id)?;
            match s.share_id(id)? {
                Some(same) if same == share => return Ok(pair),
                Some(_) => return Err(Problem::OfferShared { pair: pair.name }.into()),
                None => {}
            }
            if lock.is_none() {
                return Err(Problem::OfferSyncing { pair: pair.name }.into());
            }
            if pair.route == Route::Drive {
                pair.route = if has_drive(&pair) {
                    Route::DriveAndDevices
                } else {
                    Route::Devices
                };
            }
            check_without_store(&pair, &self.env.own_dirs())?;
            check_in_store(&s, &pair)?;
            s.accept_received_share(id, share, &from.to_string(), Some(pair.route))?;
            Ok(s.get_pair(id)?.unwrap_or(pair))
        };
        let pair = devices.while_member(from, accept).ok_or(Problem::OfferGone)??;
        drop(lock);
        devices.changed();
        Ok(pair)
    }

    /// The name `from` offers `share` under, or why it can't be accepted. A share a pair other than
    /// `id` already syncs isn't offered any more, so that is asked first: it says more.
    fn offered_name(
        &self,
        devices: &Devices,
        share: &str,
        from: DeviceId,
        id: &str,
    ) -> Result<String, PairError> {
        check_share(&self.store.lock(), share, id)?;
        Ok(devices.offer(share, from).ok_or(Problem::OfferGone)?.name)
    }

    /// The pair on exactly this folder.
    fn pair_on(&self, local_root: &str) -> Result<Option<Pair>, PairError> {
        let Some(root) = comparable(local_root) else {
            return Err(Problem::NoFolder.into());
        };
        Ok(self.store.lock().list_pairs()?.into_iter().find(|p| {
            comparable(&p.local_root)
                .is_some_and(|theirs| contains(&theirs, &root) && contains(&root, &theirs))
        }))
    }
}

/// One share, one pair: refused when a pair other than `id` syncs it.
fn check_share(s: &Store, share: &str, id: &str) -> Result<(), PairError> {
    match s.pair_for_share(share)? {
        Some(other) if other != id => {
            let pair = s.get_pair(&other)?.map_or(other, |p| p.name);
            Err(Problem::OfferSynced { pair }.into())
        }
        _ => Ok(()),
    }
}

/// Makes the folder the person named when it isn't there yet. One picked with Android's folder
/// picker is there already and has no path to make.
fn make_folder(local_root: &str) -> Result<(), PairError> {
    if local_root.starts_with("content://") {
        return Ok(());
    }
    std::fs::create_dir_all(local_root).map_err(|e| {
        Problem::CantUseFolder {
            folder: local_root.to_owned(),
            why: e.to_string(),
        }
        .into()
    })
}
