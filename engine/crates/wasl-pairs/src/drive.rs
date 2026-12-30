//! Adding Google Drive to a pair that syncs with devices only (CONTEXT.md, "Also sync with Drive").

use crate::{PairError, Pairs, Problem, check_in_store, has_drive, refused};
use std::collections::HashMap;
use wasl_core::Route;
use wasl_drive::DriveError;
use wasl_engine::{Clock, Engine, EngineError, SystemClock};
use wasl_store::{Pair, Store};

/// The Drive side to give a pair: an account and a folder on its Drive that exists already.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveSide {
    pub account_id: String,
    pub folder_id: String,
    /// The shared drive the folder is in, if any.
    pub drive_id: Option<String>,
    /// The folder's path on Drive for the person, e.g. `My Drive/Photos`.
    pub remote_path: String,
    /// The vault the folder is, for an app that tells vaults itself (the phone); `None` where
    /// [`crate::PairsEnv::link_vault`] finds it.
    pub vault_id: Option<String>,
}

impl Pairs {
    /// Whether Drive can be added to the pair `id` now, whatever Drive folder is chosen: the first
    /// thing in the way. For an app to ask before it makes a new Drive folder for it, so that a
    /// refusal leaves none behind. [`Pairs::add_drive`] asks again.
    pub fn can_add_drive(&self, engine: &Engine, id: &str) -> Result<Pair, PairError> {
        let free = engine.pair_locks().try_acquire(id).is_some();
        ready(&self.store.lock(), id, free)
    }

    /// As [`Pairs::can_add_drive`], for a new Drive folder to be made in the folder `parent` names:
    /// also refused when that is another pair's Drive folder or inside one.
    pub async fn can_add_drive_in(
        &self,
        engine: &Engine,
        id: &str,
        parent: &DriveSide,
    ) -> Result<(), PairError> {
        let mut pair = self.can_add_drive(engine, id)?;
        side(&mut pair, parent);
        let place = self.drive_place(engine, &pair).await?;
        self.drive_overlaps(engine, &pair, &place, &mut Places::new(), false)
            .await
    }

    /// Adds Drive to a pair that syncs with devices only. The devices side stays as it is (its
    /// share, the devices on it, reach, method, and all this device knows of the others' files)
    /// and goes on syncing. The Drive side starts with no record and waits for the first preview:
    /// nothing is read from or written to the Drive folder for the pair until the person starts it.
    /// Returns the pair as recorded; a refusal changes nothing.
    ///
    /// The Drive folder may not be one another pair here uses, or be in or around one.
    pub async fn add_drive(&self, engine: &Engine, id: &str, to: DriveSide) -> Result<Pair, PairError> {
        let mut wanted = self.can_add_drive(engine, id)?;
        side(&mut wanted, &to);
        if !has_drive(&wanted) {
            return Err(Problem::NoDriveFolder.into());
        }
        self.check(&wanted)?;
        // My Drive itself is chosen by its alias; the pair keeps the ID Drive's listings name.
        let place = self.drive_place(engine, &wanted).await?;
        let folder_id = place.first().cloned().ok_or(Problem::DriveNoAccess)?;
        let mut others = Places::new();
        self.drive_overlaps(engine, &wanted, &place, &mut others, true)
            .await?;
        wanted.drive_folder_id = Some(folder_id.clone());
        // The last remote call, as in `create`: a refusal before it leaves no vault linked.
        self.env.link_vault(&mut wanted).await.map_err(PairError::Vault)?;

        loop {
            {
                // Every run of the pair holds this lock, with Drive or with devices: none reads the
                // pair as it was and writes over it.
                let lock = engine.pair_locks().try_acquire(id);
                let s = self.store.lock();
                // Every other pair with Drive as it is now was looked at above. One that isn't was
                // given its Drive folder meanwhile, and only Drive can say where that is.
                if with_drive(&s, id)?
                    .iter()
                    .all(|p| others.contains_key(&place_key(p)))
                {
                    // The pair as it is now: its options may have been changed meanwhile.
                    let mut pair = ready(&s, id, lock.is_some())?;
                    side(&mut pair, &to);
                    pair.drive_folder_id = Some(folder_id);
                    pair.vault_id = wanted.vault_id;
                    pair.updated_at = SystemClock.now_ms();
                    check_in_store(&s, &pair)?;
                    // A preview of the devices side alone no longer says what a start would do.
                    engine.cancel_preview(id);
                    s.add_drive(&pair)?;
                    return Ok(s.get_pair(id)?.unwrap_or(pair));
                }
            }
            self.drive_overlaps(engine, &wanted, &place, &mut others, true)
                .await?;
        }
    }

    /// The pair's Drive folder and the folders above it, by their own IDs; refused when the account
    /// can't open it.
    async fn drive_place(&self, engine: &Engine, pair: &Pair) -> Result<Vec<String>, PairError> {
        let above = engine.drive_folders_above(pair).await;
        above.map_err(|e| no_folder(e, pair))
    }

    /// Refuses `pair`, whose Drive folder is at `place`, when another pair's Drive folder is the
    /// same, above it or (`below`) below it. Asks Drive where each one that isn't in `known` is, and
    /// adds it there.
    async fn drive_overlaps(
        &self,
        engine: &Engine,
        pair: &Pair,
        place: &[String],
        known: &mut Places,
        below: bool,
    ) -> Result<(), PairError> {
        let others = with_drive(&self.store.lock(), &pair.id)?;
        for other in others {
            let key = place_key(&other);
            if known.contains_key(&key) {
                continue;
            }
            // Where the other folder can't be asked for (another account, signed out, or the folder
            // is gone), its own ID still tells whether it is the chosen one or above it.
            let theirs = match engine.drive_folders_above(&other).await {
                Ok(ids) => ids,
                Err(_) => other.drive_folder_id.clone().into_iter().collect(),
            };
            let inside = theirs.first().is_some_and(|id| place.contains(id));
            let around = place.first().is_some_and(|id| theirs.contains(id));
            if inside || (below && around) {
                return Err(overlaps(pair, other));
            }
            known.insert(key, theirs);
        }
        Ok(())
    }
}

/// Where other pairs' Drive folders are ([`place_key`]), as Drive said.
type Places = HashMap<(String, Option<String>, Option<String>), Vec<String>>;

/// A pair with the Drive folder it has now.
fn place_key(p: &Pair) -> (String, Option<String>, Option<String>) {
    (p.id.clone(), p.account_id.clone(), p.drive_folder_id.clone())
}

fn side(pair: &mut Pair, to: &DriveSide) {
    pair.account_id = Some(to.account_id.trim().to_owned()).filter(|a| !a.is_empty());
    pair.drive_folder_id = Some(to.folder_id.trim().to_owned());
    pair.drive_id = to.drive_id.clone().filter(|d| !d.is_empty());
    pair.remote_path = to.remote_path.clone();
    pair.route = Route::DriveAndDevices;
    pair.vault_id = to.vault_id.clone();
}

/// The pair, when Drive can be added to it. `free`: no run of it is on.
fn ready(s: &Store, id: &str, free: bool) -> Result<Pair, PairError> {
    let pair = s
        .get_pair(id)?
        .ok_or_else(|| PairError::Refused(format!("No pair {id}")))?;
    let name = || pair.name.clone();
    if pair.route != Route::Devices {
        return Err(Problem::HasDrive { pair: name() }.into());
    }
    if s.pair_has_agent_changes(id)? {
        return Err(Problem::DriveAgentChanges { pair: name() }.into());
    }
    if !free {
        return Err(Problem::DriveSyncing { pair: name() }.into());
    }
    Ok(pair)
}

/// The other pairs that sync with Drive.
fn with_drive(s: &Store, id: &str) -> Result<Vec<Pair>, PairError> {
    let mut pairs = s.list_pairs()?;
    pairs.retain(|p| p.id != id && p.route != Route::Devices && has_drive(p));
    Ok(pairs)
}

fn overlaps(pair: &Pair, other: Pair) -> PairError {
    let folder = if pair.remote_path.trim().is_empty() {
        pair.name.clone()
    } else {
        pair.remote_path.clone()
    };
    Problem::DriveOverlaps {
        folder,
        pair: other.name,
    }
    .into()
}

/// Why Drive didn't show the chosen folder, in this module's terms.
fn no_folder(e: EngineError, pair: &Pair) -> PairError {
    match e {
        EngineError::Drive(DriveError::Auth { .. }) => Problem::DriveSignedOut {
            pair: pair.name.clone(),
        }
        .into(),
        EngineError::Drive(DriveError::NotFound(_) | DriveError::Http { code: 403, .. }) => {
            Problem::DriveNoAccess.into()
        }
        other => refused(other),
    }
}
