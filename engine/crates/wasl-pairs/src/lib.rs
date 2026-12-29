//! The rules for pairs and the operations on them, one copy for every app (ADR-0001,
//! `docs/adr/0001-pair-rules-in-one-module.md`; the words are defined in `CONTEXT.md`).
//!
//! The desktop service and the phone used to keep their own copies, and they drifted: the phone
//! saved a pair without checking it, the desktop checked it and held it for its preview. Apps now
//! call [`Pairs`] and only translate its answers into their transport. A broken rule comes back
//! typed ([`Problem`]); the engine's catalogue words it in the caller's language
//! ([`Problem::words`], ADR-0003), so no app keeps wording of its own. What differs between apps
//! (where it keeps its own data, how it finds a vault) comes in through [`PairsEnv`].

#![cfg_attr(not(test), deny(clippy::unwrap_used))]

mod drive;
mod offers;
mod run;

pub use drive::DriveSide;
pub use run::{DEVICES_OFF, DRIVE_STARTS_NEXT, PairRun};

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use wasl_core::{FindBy, Reach, Route};
use wasl_engine::{Engine, EngineError, Guarded};
use wasl_proto::words::{self, Lang, Rendered, Values};
use wasl_store::{Pair, SharedStore, Store, StoreError};

/// Why a pair breaks the pair rules. A typed reason, never a sentence: the catalogue words it
/// ([`Problem::words`]: a stable key, the folders as values, English and Arabic). Its `Display` is
/// the English.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    /// The pair's ID isn't one plain name.
    InvalidId,
    /// No folder on this device was chosen (neither a full path nor a folder picked with the
    /// system's folder picker).
    NoFolder,
    /// The address typed for the pair's devices can't be one.
    BadAddress { address: String },
    /// The address typed for the pair's devices is on the internet, which the pair doesn't use.
    AddressNeedsInternet { pair: String, address: String },
    /// A pair that syncs with Drive needs its account and Drive folder.
    NoDriveFolder,
    /// The folder is in or around one where Wasl keeps its own data (its database, key files,
    /// staged files): syncing it would upload them, and downloads could overwrite them. `own` is
    /// the data folder in the way; the words don't show it (a path the person has no use for).
    OwnData { folder: String, own: String },
    /// The folder is in or around a view's folder, which is read-only.
    AroundView { folder: String, view: String },
    /// The folder is another pair's, or in or around it: two pairs on the same files undo each
    /// other's work. `pair` is the other pair's name.
    Overlaps { folder: String, pair: String },
    /// An ordered ignore rule can't be read. Left out silently, a `!` rule would no longer keep what
    /// a later one leaves out.
    BadRule { rule: String },
    /// The change points the pair at other files while it syncs: the run would write the old
    /// files' state back after the reset. `pair` is the pair's name.
    Syncing { pair: String },
    /// An agent's changes on the pair wait for review: the pair can't be removed or pointed at
    /// other files until they are accepted or reverted.
    AgentChanges,
    /// The chosen folder can't be made; `why` is the system's reason.
    CantUseFolder { folder: String, why: String },
    /// The device doesn't offer the folder (any more).
    OfferGone,
    /// The pair named here already syncs the offered folder.
    OfferSynced { pair: String },
    /// The pair on the chosen folder is shared under another share: joining the offer would cut
    /// off the devices that sync it.
    OfferShared { pair: String },
    /// The pair on the chosen folder syncs right now.
    OfferSyncing { pair: String },
    /// Drive can't be added: the pair syncs with it already.
    HasDrive { pair: String },
    /// Drive can't be added while the pair syncs.
    DriveSyncing { pair: String },
    /// Drive can't be added while an agent's changes on the pair wait for review.
    DriveAgentChanges { pair: String },
    /// Drive can't be added: the chosen account isn't signed in.
    DriveSignedOut { pair: String },
    /// Drive can't be added: the account can't open the chosen Drive folder.
    DriveNoAccess,
    /// The chosen Drive folder is another pair's, or in or around it. `folder` is its path on Drive,
    /// `pair` the other pair's name.
    DriveOverlaps { folder: String, pair: String },
}

impl Problem {
    /// The catalogue entry that words it (`pair.*` or `refused.*`, `docs/STATUS_WORDS.md`): stable, for scripts
    /// and agents.
    pub fn key(&self) -> &'static str {
        match self {
            Problem::InvalidId => "pair.invalid_id",
            Problem::NoFolder => "pair.no_folder",
            Problem::NoDriveFolder => "pair.no_drive_folder",
            Problem::BadAddress { .. } => "pair.bad_address",
            Problem::AddressNeedsInternet { .. } => "pair.address_needs_internet",
            Problem::OwnData { .. } => "pair.own_data",
            Problem::AroundView { .. } => "pair.around_view",
            Problem::Overlaps { .. } => "pair.overlaps",
            Problem::BadRule { .. } => "pair.bad_rule",
            Problem::Syncing { .. } => "pair.syncing",
            Problem::AgentChanges => "pair.agent_changes",
            Problem::OfferGone => "refused.offer_gone",
            Problem::CantUseFolder { .. } => "refused.cant_use_folder",
            Problem::OfferSynced { .. } => "pair.offer_synced",
            Problem::OfferShared { .. } => "refused.already_shared",
            Problem::OfferSyncing { .. } => "pair.offer_syncing",
            Problem::HasDrive { .. } => "pair.has_drive",
            Problem::DriveSyncing { .. } => "pair.drive_syncing",
            Problem::DriveAgentChanges { .. } => "pair.drive_agent_changes",
            Problem::DriveSignedOut { .. } => "pair.drive_signed_out",
            Problem::DriveNoAccess => "pair.drive_no_access",
            Problem::DriveOverlaps { .. } => "pair.drive_overlaps",
        }
    }

    /// The folders the words name, typed: the folder the person chose (or the pair being changed)
    /// and the pair or view in the way.
    pub fn values(&self) -> Values {
        match self {
            Problem::InvalidId
            | Problem::NoFolder
            | Problem::NoDriveFolder
            | Problem::AgentChanges
            | Problem::OfferGone
            | Problem::DriveNoAccess
            | Problem::OfferShared { .. } => Values::default(),
            Problem::BadAddress { address } => Values::default().device(address),
            Problem::AddressNeedsInternet { pair, address } => Values::default().folder(pair).device(address),
            Problem::CantUseFolder { folder, .. } => Values::default().folder(folder),
            Problem::OwnData { folder, .. } => Values::default().folder(folder),
            Problem::AroundView { folder, view } => Values::default().folder(folder).other(view),
            Problem::Overlaps { folder, pair } | Problem::DriveOverlaps { folder, pair } => {
                Values::default().folder(folder).other(pair)
            }
            Problem::BadRule { rule } => Values::default().other(rule),
            Problem::Syncing { pair }
            | Problem::OfferSynced { pair }
            | Problem::OfferSyncing { pair }
            | Problem::HasDrive { pair }
            | Problem::DriveSyncing { pair }
            | Problem::DriveAgentChanges { pair }
            | Problem::DriveSignedOut { pair } => Values::default().folder(pair),
        }
    }

    /// The refusal for a person in `lang`: the key, the sentence, the values and the fix.
    pub fn words(&self, lang: Lang) -> Rendered {
        let details = match self {
            Problem::CantUseFolder { why, .. } => Some(why.as_str()),
            _ => None,
        };
        words::render(self.key(), &self.values(), lang, details, &[], &mut |_| {})
    }
}

impl std::fmt::Display for Problem {
    /// The English words.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.words(Lang::En).text)
    }
}

impl std::error::Error for Problem {}

/// Why an operation on a pair didn't happen.
#[derive(Debug, thiserror::Error)]
pub enum PairError {
    /// The pair breaks a rule.
    #[error(transparent)]
    Rule(#[from] Problem),
    /// A pair on a vault's folder couldn't be linked to its vault: the app's own error, kept
    /// whole so the app answers as it always has (its kind, its words).
    #[error("{0}")]
    Vault(Box<dyn std::error::Error + Send + Sync>),
    /// The engine or the store refused in a way no rule above names: their words, kept whole.
    #[error("{0}")]
    Refused(String),
    /// Any other failure of the engine's save, kept whole so the app answers as it always has.
    #[error(transparent)]
    Engine(EngineError),
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl PairError {
    /// The words for a broken rule in `lang`; `None` for any other failure, which has no entry
    /// of its own and keeps the words it came with.
    pub fn words(&self, lang: Lang) -> Option<Rendered> {
        match self {
            PairError::Rule(p) => Some(p.words(lang)),
            _ => None,
        }
    }
}

/// What differs between the apps in front of the module.
#[async_trait::async_trait]
pub trait PairsEnv: Send + Sync {
    /// Folders and files where this app keeps its own data, which no pair may be in or around.
    fn own_dirs(&self) -> Vec<PathBuf>;

    /// Links a pair on a vault's folder to its vault before it is recorded, or refuses it when
    /// that can't be told. The default leaves the pair as it is.
    async fn link_vault(&self, _pair: &mut Pair) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Ok(())
    }
}

/// The pairs on this device, through their rules.
pub struct Pairs {
    store: SharedStore,
    env: Arc<dyn PairsEnv>,
}

impl Pairs {
    pub fn new(store: SharedStore, env: Arc<dyn PairsEnv>) -> Pairs {
        Pairs { store, env }
    }

    /// Whether `pair` keeps the pair rules on this device, as it would be saved: the first rule
    /// it breaks. The same answer a save gives, so an editor can warn before saving. A save
    /// checks the rules that read the store again under the lock it saves with, so a pair made a
    /// moment ago by another caller is caught too (#60).
    pub fn check(&self, pair: &Pair) -> Result<(), PairError> {
        check_without_store(pair, &self.env.own_dirs())?;
        check_in_store(&self.store.lock(), pair)
    }

    /// Records a new pair: checked against the pair rules, linked to its vault when its folder is
    /// one, and held for its first preview (nothing moves until the person has seen the first plan
    /// and started it), whichever app made it. Returns the pair as recorded.
    pub async fn create(&self, mut pair: Pair) -> Result<Pair, PairError> {
        // Advisory, ahead of the vault's remote call: a refusal afterwards would leave a vault
        // linked on Drive.
        self.check(&pair)?;
        self.env.link_vault(&mut pair).await.map_err(PairError::Vault)?;
        pair.status.hold_for_preview = true;
        // The rules that read the store are checked again under the lock the pair is saved with:
        // another create or edit may have landed while the vault was linked (#60).
        let s = self.store.lock();
        check_in_store(&s, &pair)?;
        s.create_pair(&pair)?;
        Ok(pair)
    }

    /// Saves a pair's options, whichever app made the change: checked against the same rules as
    /// a new pair, and the pair's status stays the engine's. Another folder, Drive folder or vault
    /// starts the pair over and holds it for its preview; that is refused while the pair syncs
    /// and while an agent's changes on it wait (`Engine::update_pair`). A pair on a new vault's
    /// folder is linked first, as when it is created. Moved to another folder on this device it
    /// leaves the ordered rules of the old one behind, unless the save brings others or the new
    /// folder's `.stignore` says the same ones; hidden files, which came with those rules, then stay out
    /// too. Returns whether the pair moved.
    pub async fn update(&self, engine: &Engine, pair: Pair) -> Result<bool, PairError> {
        self.save(engine, pair, false).await
    }

    /// [`Pairs::update`] for an app that names the ordered rules on purpose: they are saved as given,
    /// also for a pair that moves and when they are the ones it had.
    pub async fn update_with_rules(&self, engine: &Engine, pair: Pair) -> Result<bool, PairError> {
        self.save(engine, pair, true).await
    }

    async fn save(&self, engine: &Engine, mut pair: Pair, brings_rules: bool) -> Result<bool, PairError> {
        self.check(&pair)?;
        let before = self.store.lock().get_pair(&pair.id)?;
        if !brings_rules
            && let Some(b) = &before
            && rules_stay_behind(engine, b, &pair)
        {
            pair.ordered_rules = Some(Vec::new());
            // The takeover that brought the rules turned this on, for that folder. In another one it would
            // send files like `.env` out unseen. Turned on with this very save, it is the person's choice.
            pair.sync_hidden &= !b.sync_hidden;
        }
        let moved = before.as_ref().is_none_or(|b| {
            (&b.account_id, &b.drive_folder_id, &b.drive_id, &b.vault_id)
                != (
                    &pair.account_id,
                    &pair.drive_folder_id,
                    &pair.drive_id,
                    &pair.vault_id,
                )
        });
        // Advisory, ahead of the vault's remote call: a move refused afterwards would leave a vault
        // linked on Drive. `Engine::update_pair` decides under the lock a run takes (#134).
        if before.as_ref().is_some_and(|b| repointed(b, &pair))
            && self.store.lock().pair_has_agent_changes(&pair.id)?
        {
            return Err(Problem::AgentChanges.into());
        }
        if moved {
            if engine.is_syncing(&pair.id) {
                return Err(Problem::Syncing { pair: pair.name }.into());
            }
            self.env.link_vault(&mut pair).await.map_err(PairError::Vault)?;
        }
        // The rules that read the store run again under the lock the save takes (#60).
        engine
            .update_pair_guarded(&pair, |s| check_in_store(s, &pair))
            .map_err(|e| match e {
                Guarded::Refused(e) => e,
                Guarded::Engine(e) => refused(e),
            })
    }

    /// Removes a pair and everything that belongs to it, whichever app asks. Refused while an
    /// agent's changes on it wait; a running sync is stopped only once the pair is gone.
    pub fn delete(&self, engine: &Engine, id: &str) -> Result<(), PairError> {
        match self.store.lock().delete_pair(id) {
            Err(StoreError::AgentChangesPending) => return Err(Problem::AgentChanges.into()),
            other => other?,
        }
        engine.cancel(id);
        Ok(())
    }
}

/// Whether the pair moves to another folder on this device with nothing but its old folder's ordered
/// rules. They were read in that folder, and no app shows them: taken along, they would leave files of
/// the new one out unseen. An app that saves the whole pair sends the stored rules back with it, so
/// the same ones count as brought only where the new folder has them. The moved pair waits for its
/// preview, which shows what syncs now.
fn rules_stay_behind(engine: &Engine, before: &Pair, after: &Pair) -> bool {
    let Some(old) = before.ordered_rules.as_ref().filter(|r| !r.is_empty()) else {
        return false;
    };
    comparable(&before.local_root) != comparable(&after.local_root)
        && after.ordered_rules.as_ref().is_none_or(|r| r == old)
        && engine.rules_there(after).as_ref() != Some(old)
}

/// The rules that don't read the store: the ID, the folder, the Drive folder, Wasl's own data.
fn check_without_store(pair: &Pair, own_dirs: &[PathBuf]) -> Result<(), Problem> {
    if pair.id.is_empty() || pair.id.contains(['/', '\\', ':']) || pair.id == "." || pair.id == ".." {
        return Err(Problem::InvalidId);
    }
    let Some(root) = comparable(&pair.local_root) else {
        return Err(Problem::NoFolder);
    };
    if pair.route != Route::Devices && !has_drive(pair) {
        return Err(Problem::NoDriveFolder);
    }
    if let FindBy::Address { address } = &pair.find_by {
        if pair.find_by.socket_addr(wasl_devices::DEFAULT_PORT).is_none() {
            return Err(Problem::BadAddress {
                address: address.clone(),
            });
        }
        if pair.reach == Reach::Lan && wasl_net::nets::may_leave_home(&pair.find_by) {
            return Err(Problem::AddressNeedsInternet {
                pair: pair.name.clone(),
                address: address.clone(),
            });
        }
    }
    let rules = pair.ordered_rules.iter().flatten();
    if let Some(rule) = rules
        .into_iter()
        .find(|r| wasl_ignore::ordered::check_rule(r).is_err())
    {
        return Err(Problem::BadRule { rule: rule.clone() });
    }
    for own in own_dirs {
        for own_form in forms(own) {
            for root_form in forms(&root) {
                if near(&own_form, &root_form) {
                    return Err(Problem::OwnData {
                        folder: pair.local_root.clone(),
                        own: own.display().to_string(),
                    });
                }
            }
        }
    }
    Ok(())
}

/// Whether the pair names the account and folder it needs to sync with Drive.
fn has_drive(pair: &Pair) -> bool {
    !pair.drive_folder_id.as_deref().unwrap_or("").is_empty() && pair.account_id.is_some()
}

/// The rules that read the store: no view and no other pair in or around the folder. Run on the
/// store a save writes to, under its lock, so the answer is still true when the pair is saved.
fn check_in_store(s: &Store, pair: &Pair) -> Result<(), PairError> {
    let Some(root) = comparable(&pair.local_root) else {
        return Err(Problem::NoFolder.into());
    };
    for v in s.views()? {
        if comparable(&v.local_path).is_some_and(|view| near(&view, &root)) {
            return Err(Problem::AroundView {
                folder: pair.local_root.clone(),
                view: v.name,
            }
            .into());
        }
    }
    for other in s.list_pairs()? {
        if other.id != pair.id && comparable(&other.local_root).is_some_and(|theirs| near(&theirs, &root)) {
            return Err(Problem::Overlaps {
                folder: pair.local_root.clone(),
                pair: other.name,
            }
            .into());
        }
    }
    Ok(())
}

fn near(a: &Path, b: &Path) -> bool {
    contains(a, b) || contains(b, a)
}

/// What the engine's refusal of a save is, in this module's terms.
fn refused(e: EngineError) -> PairError {
    match e {
        EngineError::PairSyncing { pair } => Problem::Syncing { pair }.into(),
        EngineError::Store(StoreError::AgentChangesPending) => Problem::AgentChanges.into(),
        EngineError::Store(StoreError::Refused(m)) | EngineError::Other(m) => PairError::Refused(m),
        other => PairError::Engine(other),
    }
}

/// Re-exported from the store, which applies it on every save (`Store::update_pair`).
pub use wasl_store::repointed;

pub use wasl_core::paths::comparable;

/// A path as given and, where it exists, with links and short names resolved.
fn forms(p: &Path) -> Vec<PathBuf> {
    let mut v = vec![p.to_path_buf()];
    if let Ok(c) = std::fs::canonicalize(p) {
        v.push(c);
    }
    v
}

/// `inner` is `outer` or inside it, compared as the OS compares names (case-insensitively on
/// Windows).
fn contains(outer: &Path, inner: &Path) -> bool {
    let (o, i) = (parts(outer), parts(inner));
    i.len() >= o.len() && i[..o.len()] == o[..]
}

fn parts(p: &Path) -> Vec<String> {
    p.components()
        .filter(|c| !matches!(c, Component::CurDir))
        .map(|c| {
            let s = c.as_os_str().to_string_lossy().into_owned();
            if cfg!(windows) { s.to_lowercase() } else { s }
        })
        .collect()
}
