//! The client side, for the CLI and the tray app: typed calls plus an event stream.

use crate::auth::{self, ClientProof, DaemonProof, Hello, Opening, Token, Welcome};
use crate::paths::Paths;
use crate::proto::PairOutcome;
use crate::proto::{
    AcceptConfirmation, Account, Behind, DaemonStatus, DevicePort, DevicesInfo, DriveFolder, ErrorKind,
    Event, Frame, IgnoreExplanation, NewVault, NewView, OfferInfo, PairSharing, PairingStatus, Passphrase,
    RemoteError, Request, SuggestedFolder, VaultFolder, VaultInfo, VaultUpgrade, View, ViewsInfo,
};
use crate::proto::{DAEMON_BEHIND, VersionRange};
use crate::transport::{self, LineWriter};
use serde::de::DeserializeOwned;
use std::collections::HashMap;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::{Mutex, mpsc, oneshot};
use wasl_proto::devices::DeviceName;
use wasl_proto::engine::SpeedLimits;
use wasl_proto::syncthing::SyncthingFolder;
use wasl_proto::{
    BinEntry, Changeset, ChangesetDetails, ConflictChoice, ConflictDetails, ConflictRecord, ConflictUndo,
    DeletionReview, FileVersions, FindBy, JournalReport, Lang, OplogFilter, OplogPage, Pair, Preview,
    Progress, RestoreResult, RevertReport, RunEvent, RunItem, RunOutcome, RunRecord, Trigger, VersionRef,
    Watch,
};

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// The daemon is not running (or not reachable for this user).
    #[error("wasld is not running")]
    NotRunning,
    #[error("the daemon did not prove it is this user's wasld")]
    Untrusted,
    /// The client and the daemon share no protocol version; `behind` is the side to update.
    #[error("{}", match behind {
        Behind::This => "this client needs an update to talk to wasld",
        Behind::Peer => "wasld needs an update to talk to this client",
    })]
    NeedsUpdate { behind: Behind },
    #[error(transparent)]
    Remote(#[from] RemoteError),
    #[error("connection to wasld lost: {0}")]
    Io(#[from] io::Error),
}

impl ClientError {
    pub fn kind(&self) -> Option<ErrorKind> {
        match self {
            ClientError::Remote(e) => Some(e.kind),
            _ => None,
        }
    }
}

/// A failure before the service has proven anything: a connection it closed, however the system
/// says so, is one with nobody there yet.
fn before_proof(e: io::Error) -> ClientError {
    use io::ErrorKind::{BrokenPipe, ConnectionReset, UnexpectedEof};
    match e.kind() {
        BrokenPipe | ConnectionReset | UnexpectedEof => ClientError::NotRunning,
        _ => ClientError::Io(e),
    }
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<serde_json::Value, RemoteError>>>>>;

/// How often [`Client::connect`] asks a service that closes before answering, and how long apart.
const CONNECT_TRIES: u32 = 10;
const CONNECT_PAUSE: std::time::Duration = std::time::Duration::from_millis(200);
/// How long one try waits for the pipe and the handshake. The service gives its side 5 seconds,
/// so only a holder that stays silent takes this long.
const HANDSHAKE_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// One authenticated connection. Calls may run concurrently; events go to the receiver from
/// [`Client::subscribe`].
pub struct Client {
    writer: Mutex<LineWriter>,
    pending: Pending,
    next_id: AtomicU64,
    events: Mutex<Option<mpsc::UnboundedReceiver<Event>>>,
    pub daemon_version: String,
    /// The protocol version this connection speaks: the highest the client and the daemon share.
    pub protocol: u32,
    /// The language requests ask their answers' words in.
    lang: Option<Lang>,
}

impl Client {
    /// Asks every later request's words (a failure's entry, a held plan's reason) in `lang`.
    pub fn with_lang(mut self, lang: Lang) -> Client {
        self.lang = Some(lang);
        self
    }

    pub async fn connect(paths: &Paths) -> Result<Client, ClientError> {
        Client::connect_with_range(paths, VersionRange::CURRENT).await
    }

    /// Connects offering `range` instead of the versions this build speaks. For tests that play a
    /// client from another release.
    #[doc(hidden)]
    pub async fn connect_with_range(paths: &Paths, range: VersionRange) -> Result<Client, ClientError> {
        // A service that is starting can close a connection before it has said anything. That
        // proves nothing either way, so ask again for a moment. A wrong proof is refused at once.
        let mut tries = 0;
        loop {
            let token = Token::read(&paths.token()).map_err(|_| ClientError::NotRunning)?;
            tries += 1;
            let answer = tokio::time::timeout(HANDSHAKE_WAIT, async {
                let stream = transport::connect(paths).await.ok()?;
                Some(Client::handshake(stream, &token, range).await)
            })
            .await;
            let done = match answer {
                Ok(Some(done)) => done,
                // No pipe at all: nobody is there, and asking again would only take time.
                Ok(None) => return Err(ClientError::NotRunning),
                Err(_) => Err(ClientError::Io(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "wasld did not answer",
                ))),
            };
            let again = match done {
                Err(ClientError::NotRunning) => true,
                // A starting service holds the pipe before it writes its token: with another one
                // on disk now, what was read was the last start's.
                Err(ClientError::Untrusted) => Token::read(&paths.token()).is_ok_and(|now| now != token),
                _ => false,
            };
            if !again || tries >= CONNECT_TRIES {
                return done;
            }
            tokio::time::sleep(CONNECT_PAUSE).await;
        }
    }

    pub(crate) async fn handshake(
        stream: transport::BoxStream,
        token: &Token,
        ours: VersionRange,
    ) -> Result<Client, ClientError> {
        let (mut reader, mut writer) = transport::split(stream);
        let mine = auth::nonce()?;
        writer
            .write(&Opening::Hello(Hello::offering(ours, mine.clone())))
            .await
            .map_err(before_proof)?;
        // Closed with no proof given: nobody to trust or mistrust yet, and nothing more is sent.
        let proof = reader.read().await.map_err(before_proof)?;
        let theirs: DaemonProof = proof.ok_or(ClientError::NotRunning)?;
        if !token.verify(auth::DAEMON_ROLE, &mine, &theirs.proof) {
            return Err(ClientError::Untrusted);
        }
        writer
            .write(&ClientProof {
                proof: token.proof(auth::CLIENT_ROLE, &theirs.nonce),
            })
            .await?;
        let welcome: Welcome = reader.read().await?.ok_or(ClientError::Untrusted)?;
        let theirs = welcome.range();
        let Some(protocol) = ours.highest_common(theirs) else {
            return Err(ClientError::NeedsUpdate {
                behind: ours.behind(theirs),
            });
        };

        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let (tx, rx) = mpsc::unbounded_channel();
        let p = pending.clone();
        tokio::spawn(async move {
            while let Ok(Some(frame)) = reader.read::<Frame>().await {
                match frame {
                    Frame::Ok { id, ok } => {
                        if let Some(s) = p.lock().await.remove(&id) {
                            let _ = s.send(Ok(ok));
                        }
                    }
                    Frame::Err { id, err } => {
                        if let Some(s) = p.lock().await.remove(&id) {
                            let _ = s.send(Err(err));
                        }
                    }
                    Frame::Event { event } => {
                        let _ = tx.send(event);
                    }
                    Frame::Request { .. } => {}
                }
            }
            // Connection gone: every waiting call fails.
            p.lock().await.clear();
        });
        Ok(Client {
            writer: Mutex::new(writer),
            pending,
            next_id: AtomicU64::new(1),
            events: Mutex::new(Some(rx)),
            daemon_version: welcome.version,
            protocol,
            lang: None,
        })
    }

    /// Any request, with its result decoded as `T`. One the daemon is too old for is not sent
    /// ([`Request::since`]): [`ClientError::NeedsUpdate`].
    pub async fn call<T: DeserializeOwned>(&self, request: Request) -> Result<T, ClientError> {
        if self.protocol < request.since() {
            return Err(ClientError::NeedsUpdate { behind: Behind::Peer });
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);
        self.writer
            .lock()
            .await
            .write(&Frame::Request {
                id,
                request: Box::new(request),
                lang: self.lang,
            })
            .await?;
        let value = rx
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "wasld closed the connection"))?
            .map_err(|e| match &e.entry {
                Some(entry) if entry.key == DAEMON_BEHIND => {
                    ClientError::NeedsUpdate { behind: Behind::Peer }
                }
                _ => ClientError::Remote(e),
            })?;
        serde_json::from_value(value)
            .map_err(|e| ClientError::Io(io::Error::new(io::ErrorKind::InvalidData, e)))
    }

    /// Starts the event stream; call once per connection.
    pub async fn subscribe(&self) -> Result<mpsc::UnboundedReceiver<Event>, ClientError> {
        self.subscribe_with(None).await
    }

    /// [`Client::subscribe`], also receiving [`Event::FolderStatus`] with the words in `lang`.
    pub async fn subscribe_statuses(
        &self,
        lang: Lang,
    ) -> Result<mpsc::UnboundedReceiver<Event>, ClientError> {
        self.subscribe_with(Some(lang)).await
    }

    async fn subscribe_with(
        &self,
        status_lang: Option<Lang>,
    ) -> Result<mpsc::UnboundedReceiver<Event>, ClientError> {
        self.call::<()>(Request::Subscribe { status_lang }).await?;
        self.events
            .lock()
            .await
            .take()
            .ok_or_else(|| ClientError::Io(io::Error::other("already subscribed")))
    }

    // ---------------------------------------------------------------- typed calls

    pub async fn status(&self) -> Result<DaemonStatus, ClientError> {
        self.call(Request::Status { lang: None }).await
    }
    /// [`Client::status`] with the folder statuses and the overall status worded in `lang`.
    pub async fn status_in(&self, lang: Lang) -> Result<DaemonStatus, ClientError> {
        self.call(Request::Status { lang: Some(lang) }).await
    }
    pub async fn pairs(&self) -> Result<Vec<Pair>, ClientError> {
        self.call(Request::Pairs).await
    }
    pub async fn pair(&self, id: &str) -> Result<Option<Pair>, ClientError> {
        self.call(Request::Pair { id: id.into() }).await
    }
    pub async fn create_pair(&self, pair: Pair) -> Result<(), ClientError> {
        self.call(Request::CreatePair { pair, lang: None }).await
    }
    /// [`Client::create_pair`] with a refusal by a pair rule worded in `lang`
    /// ([`RemoteError::pair_rule`]).
    pub async fn create_pair_in(&self, pair: Pair, lang: Lang) -> Result<(), ClientError> {
        self.call(Request::CreatePair {
            pair,
            lang: Some(lang),
        })
        .await
    }
    pub async fn update_pair(&self, pair: Pair) -> Result<(), ClientError> {
        self.call(Request::UpdatePair {
            pair: pair.into(),
            lang: None,
        })
        .await
    }
    /// Saves only the fields of the pair that `changes` names ([`Request::PatchPair`]).
    pub async fn patch_pair(&self, id: &str, changes: serde_json::Value) -> Result<(), ClientError> {
        self.call(Request::PatchPair {
            id: id.into(),
            changes,
            lang: None,
        })
        .await
    }
    /// [`Client::patch_pair`] with a refusal by a pair rule worded in `lang`.
    pub async fn patch_pair_in(
        &self,
        id: &str,
        changes: serde_json::Value,
        lang: Lang,
    ) -> Result<(), ClientError> {
        self.call(Request::PatchPair {
            id: id.into(),
            changes,
            lang: Some(lang),
        })
        .await
    }
    /// [`Client::update_pair`] with a refusal by a pair rule worded in `lang`.
    pub async fn update_pair_in(&self, pair: Pair, lang: Lang) -> Result<(), ClientError> {
        self.call(Request::UpdatePair {
            pair: pair.into(),
            lang: Some(lang),
        })
        .await
    }
    /// Adds Google Drive, the folder at `path`, to a pair that syncs with devices only
    /// ([`Request::AddDrive`]). An older daemon can't be asked: [`ClientError::NeedsUpdate`].
    pub async fn add_drive(
        &self,
        id: &str,
        account: &str,
        path: &str,
        create: bool,
        lang: Lang,
    ) -> Result<Pair, ClientError> {
        self.call(Request::AddDrive {
            id: id.into(),
            account: account.into(),
            folder_id: None,
            drive_id: None,
            remote_path: path.into(),
            create,
            lang: Some(lang),
        })
        .await
    }
    pub async fn delete_pair(&self, id: &str) -> Result<(), ClientError> {
        self.call(Request::DeletePair {
            id: id.into(),
            lang: None,
        })
        .await
    }
    /// [`Client::delete_pair`] with a refusal by a pair rule worded in `lang`.
    pub async fn delete_pair_in(&self, id: &str, lang: Lang) -> Result<(), ClientError> {
        self.call(Request::DeletePair {
            id: id.into(),
            lang: Some(lang),
        })
        .await
    }
    pub async fn set_paused(
        &self,
        id: &str,
        paused: bool,
        reason: Option<String>,
    ) -> Result<(), ClientError> {
        self.call(Request::SetPaused {
            id: id.into(),
            paused,
            reason,
        })
        .await
    }
    pub async fn preview(&self, id: &str) -> Result<Preview, ClientError> {
        self.call(Request::Preview { id: id.into() }).await
    }
    /// The progress of the preview [`Client::preview`] is making, on this connection or another;
    /// None when none is being made. Of two made at once of one pair, only the newer is reported and
    /// stopped. An older daemon can't be asked: [`ClientError::NeedsUpdate`].
    pub async fn preview_progress(&self, id: &str) -> Result<Option<Progress>, ClientError> {
        self.call(Request::PreviewProgress { id: id.into() }).await
    }
    /// Stops the pair's preview; [`Client::preview`] then fails as cancelled. An older daemon can't
    /// be asked: [`ClientError::NeedsUpdate`].
    pub async fn cancel_preview(&self, id: &str) -> Result<(), ClientError> {
        self.call(Request::CancelPreview { id: id.into() }).await
    }
    pub async fn sync(&self, id: &str, trigger: Trigger) -> Result<RunOutcome, ClientError> {
        self.call(Request::Sync {
            id: id.into(),
            trigger,
        })
        .await
    }
    /// [`Client::sync`], with how the Drive part and the devices part ended beside the one result.
    pub async fn sync_parts(&self, id: &str, trigger: Trigger) -> Result<PairOutcome, ClientError> {
        self.call(Request::Sync {
            id: id.into(),
            trigger,
        })
        .await
    }
    pub async fn sync_all(&self, trigger: Trigger) -> Result<Vec<RunOutcome>, ClientError> {
        self.call(Request::SyncAll { trigger }).await
    }
    pub async fn cancel(&self, id: &str) -> Result<(), ClientError> {
        self.call(Request::Cancel { id: id.into() }).await
    }
    pub async fn approve_once(&self, id: &str) -> Result<(), ClientError> {
        self.call(Request::ApproveOnce {
            id: id.into(),
            stop_id: None,
        })
        .await
    }
    /// [`Client::approve_once`] for the stop the person saw, and no other.
    pub async fn approve_stop(&self, id: &str, stop_id: &str) -> Result<(), ClientError> {
        self.call(Request::ApproveOnce {
            id: id.into(),
            stop_id: Some(stop_id.into()),
        })
        .await
    }
    pub async fn runs(&self, pair_id: Option<&str>, limit: u32) -> Result<Vec<RunRecord>, ClientError> {
        self.call(Request::Runs {
            pair_id: pair_id.map(Into::into),
            limit,
            notable: false,
        })
        .await
    }
    /// [`Client::runs`] without the checks that changed nothing.
    pub async fn notable_runs(
        &self,
        pair_id: Option<&str>,
        limit: u32,
    ) -> Result<Vec<RunRecord>, ClientError> {
        self.call(Request::Runs {
            pair_id: pair_id.map(Into::into),
            limit,
            notable: true,
        })
        .await
    }
    pub async fn run_events(&self, run_id: &str) -> Result<Vec<RunEvent>, ClientError> {
        self.call(Request::RunEvents {
            run_id: run_id.into(),
        })
        .await
    }
    /// The files run `run_id` left out or could not sync, worded in `lang` (issue #56).
    pub async fn run_items(&self, run_id: &str, lang: Lang) -> Result<Vec<RunItem>, ClientError> {
        self.call(Request::RunItems {
            run_id: run_id.into(),
            lang: Some(lang),
        })
        .await
    }
    pub async fn open_conflicts(&self, pair_id: Option<&str>) -> Result<Vec<ConflictRecord>, ClientError> {
        self.call(Request::OpenConflicts {
            pair_id: pair_id.map(Into::into),
        })
        .await
    }
    pub async fn conflict_details(&self, id: &str) -> Result<Option<ConflictDetails>, ClientError> {
        self.call(Request::ConflictDetails { id: id.into() }).await
    }
    pub async fn resolve_conflict(
        &self,
        id: &str,
        choice: ConflictChoice,
    ) -> Result<ConflictUndo, ClientError> {
        self.call(Request::ResolveConflict {
            id: id.into(),
            choice,
        })
        .await
    }
    pub async fn undo_conflict(&self, undo: ConflictUndo) -> Result<(), ClientError> {
        self.call(Request::UndoConflict { undo }).await
    }
    pub async fn deletion_review(&self, pair_id: &str) -> Result<DeletionReview, ClientError> {
        self.call(Request::DeletionReview {
            pair_id: pair_id.into(),
        })
        .await
    }
    pub async fn restore_deletions(&self, pair_id: &str) -> Result<u32, ClientError> {
        self.call(Request::RestoreDeletions {
            pair_id: pair_id.into(),
            stop_id: None,
        })
        .await
    }
    /// [`Client::restore_deletions`] for the stop the person saw, and no other.
    pub async fn restore_stop(&self, pair_id: &str, stop_id: &str) -> Result<u32, ClientError> {
        self.call(Request::RestoreDeletions {
            pair_id: pair_id.into(),
            stop_id: Some(stop_id.into()),
        })
        .await
    }
    pub async fn file_versions(&self, pair_id: &str, key: &str) -> Result<FileVersions, ClientError> {
        self.call(Request::FileVersions {
            pair_id: pair_id.into(),
            key: key.into(),
        })
        .await
    }
    pub async fn restore_version(
        &self,
        pair_id: &str,
        key: &str,
        version: VersionRef,
    ) -> Result<(), ClientError> {
        self.call(Request::RestoreVersion {
            pair_id: pair_id.into(),
            key: key.into(),
            version,
        })
        .await
    }
    pub async fn agent_begin(
        &self,
        path: &str,
        actor: &str,
        label: Option<&str>,
        session: Option<&str>,
    ) -> Result<Changeset, ClientError> {
        self.call(Request::AgentBegin {
            path: path.into(),
            actor: actor.into(),
            label: label.map(Into::into),
            session: session.map(Into::into),
        })
        .await
    }
    pub async fn agent_save(&self, path: &str, session: Option<&str>) -> Result<bool, ClientError> {
        self.call(Request::AgentSave {
            path: path.into(),
            session: session.map(Into::into),
        })
        .await
    }
    pub async fn agent_end(
        &self,
        id: Option<&str>,
        session: Option<&str>,
        path: Option<&str>,
    ) -> Result<Option<Changeset>, ClientError> {
        self.call(Request::AgentEnd {
            id: id.map(Into::into),
            session: session.map(Into::into),
            path: path.map(Into::into),
        })
        .await
    }
    pub async fn agent_changesets(
        &self,
        pair_id: Option<&str>,
        all: bool,
    ) -> Result<Vec<Changeset>, ClientError> {
        self.call(Request::AgentChangesets {
            pair_id: pair_id.map(Into::into),
            all,
        })
        .await
    }
    pub async fn agent_changeset(&self, id: &str) -> Result<ChangesetDetails, ClientError> {
        self.call(Request::AgentChangeset { id: id.into() }).await
    }
    pub async fn agent_journal(&self, id: &str) -> Result<JournalReport, ClientError> {
        self.call(Request::AgentJournal { id: id.into() }).await
    }
    /// The changesets `f` matches, newest first; `f.limit` `None` is as many as the daemon gives.
    pub async fn oplog_list(&self, f: &OplogFilter) -> Result<OplogPage, ClientError> {
        self.call(Request::OplogList {
            actor: f.actor.clone(),
            status: f.status,
            since: f.since,
            pair: f.pair.clone(),
            limit: f.limit.unwrap_or(crate::proto::OPLOG_LIST_MAX),
        })
        .await
    }
    /// One changeset with its operations; `origin_device` `None` is the daemon's own device.
    pub async fn oplog_show(&self, origin_device: Option<&str>, id: &str) -> Result<OplogPage, ClientError> {
        self.call(Request::OplogShow {
            origin_device: origin_device.map(Into::into),
            id: id.into(),
        })
        .await
    }
    pub async fn agent_diff(&self, id: &str, rel: &str) -> Result<String, ClientError> {
        self.call(Request::AgentDiff {
            id: id.into(),
            rel: rel.into(),
        })
        .await
    }
    pub async fn agent_accept(&self, id: &str) -> Result<AcceptConfirmation, ClientError> {
        self.agent_accept_as(id, None, None).await
    }
    /// Asks to accept, saying which client asks and the agent marker found in its environment,
    /// if any (the daemon refuses when there is one). Accepted only once the person confirms in
    /// the Wasl app's dialog, which shows the returned code.
    pub async fn agent_accept_as(
        &self,
        id: &str,
        client: Option<&str>,
        agent: Option<&str>,
    ) -> Result<AcceptConfirmation, ClientError> {
        self.call(Request::AgentAccept {
            id: id.into(),
            client: client.map(Into::into),
            agent: agent.map(Into::into),
        })
        .await
    }
    pub async fn agent_revert(&self, id: &str) -> Result<RevertReport, ClientError> {
        self.call(Request::AgentRevert { id: id.into() }).await
    }
    pub async fn agent_watch(&self, path: &str) -> Result<Watch, ClientError> {
        self.call(Request::AgentWatch { path: path.into() }).await
    }
    /// `watch` is a watch id or the folder's path.
    pub async fn agent_unwatch(&self, watch: &str) -> Result<Watch, ClientError> {
        self.call(Request::AgentUnwatch { watch: watch.into() }).await
    }
    pub async fn agent_watches(&self) -> Result<Vec<Watch>, ClientError> {
        self.call(Request::AgentWatches).await
    }
    pub async fn agent_watch_ignores(&self, watch: &str, ignores: Vec<String>) -> Result<(), ClientError> {
        self.call(Request::AgentWatchIgnores {
            watch: watch.into(),
            ignores,
        })
        .await
    }
    pub async fn bin_entries(&self, pair_id: Option<&str>) -> Result<Vec<BinEntry>, ClientError> {
        self.call(Request::BinEntries {
            pair_id: pair_id.map(Into::into),
        })
        .await
    }
    pub async fn restore_bin(&self, ids: Vec<String>) -> Result<RestoreResult, ClientError> {
        self.call(Request::RestoreBin { ids }).await
    }
    pub async fn delete_bin_forever(&self, ids: Vec<String>) -> Result<u32, ClientError> {
        self.call(Request::DeleteBinForever { ids }).await
    }
    pub async fn empty_bin(&self) -> Result<u32, ClientError> {
        self.call(Request::EmptyBin).await
    }
    /// [`Client::empty_bin`] only while the bin holds the items `shown` (by id) and no other.
    pub async fn empty_bin_shown(&self, shown: Vec<String>) -> Result<u32, ClientError> {
        let expected = u32::try_from(shown.len()).unwrap_or(u32::MAX);
        self.call(Request::EmptyBinExpecting {
            expected,
            shown: Some(shown),
        })
        .await
    }
    /// [`Client::empty_bin`] only while the bin holds `expected` items
    /// ([`Request::EmptyBinExpecting`]).
    pub async fn empty_bin_expecting(&self, expected: u32) -> Result<u32, ClientError> {
        self.call(Request::EmptyBinExpecting {
            expected,
            shown: None,
        })
        .await
    }
    pub async fn suggested_folders(&self) -> Result<Vec<SuggestedFolder>, ClientError> {
        self.call(Request::SuggestedFolders).await
    }
    pub async fn ignore_explain(&self, pair_id: &str, path: &str) -> Result<IgnoreExplanation, ClientError> {
        self.call(Request::IgnoreExplain {
            pair_id: pair_id.into(),
            path: path.into(),
        })
        .await
    }
    /// Whether `folder` is one Syncthing kept in step, and what its rules become in a pair.
    pub async fn syncthing_folder(&self, folder: &str, lang: Lang) -> Result<SyncthingFolder, ClientError> {
        self.call(Request::SyncthingFolder {
            folder: folder.into(),
            lang: Some(lang),
        })
        .await
    }
    pub async fn devices(&self) -> Result<DevicesInfo, ClientError> {
        self.call(Request::Devices).await
    }
    /// The name this computer goes by, with device sync on or off.
    /// An older daemon can't be asked: [`ClientError::NeedsUpdate`].
    pub async fn speed_limits(&self) -> Result<SpeedLimits, ClientError> {
        self.call(Request::SpeedLimits).await
    }

    /// Sets both limits and answers what now holds. An older daemon can't be asked:
    /// [`ClientError::NeedsUpdate`].
    pub async fn set_speed_limits(&self, limits: SpeedLimits) -> Result<SpeedLimits, ClientError> {
        self.call(Request::SetSpeedLimits { limits }).await
    }

    pub async fn device_name(&self) -> Result<DeviceName, ClientError> {
        self.call(Request::DeviceName).await
    }
    /// Chooses that name; devices already paired learn it.
    pub async fn set_device_name(&self, name: &str) -> Result<DeviceName, ClientError> {
        self.call(Request::SetDeviceName { name: name.into() }).await
    }
    /// The port this computer listens on for its other devices.
    pub async fn device_port(&self, lang: Lang) -> Result<DevicePort, ClientError> {
        self.call(Request::DevicePort { lang }).await
    }
    /// Chooses that port from the daemon's next start (`None`: the usual one).
    pub async fn set_device_port(&self, port: Option<u16>, lang: Lang) -> Result<DevicePort, ClientError> {
        self.call(Request::SetDevicePort { port, lang }).await
    }
    pub async fn remove_device(&self, id: &str) -> Result<(), ClientError> {
        self.call(Request::RemoveDevice { id: id.into() }).await
    }
    /// Looks for the devices that are not connected now, as when an app is opened.
    pub async fn look_for_devices(&self) -> Result<(), ClientError> {
        self.call(Request::LookForDevices).await
    }
    /// Returns the ID of the device reached.
    pub async fn connect_device(&self, address: &str) -> Result<String, ClientError> {
        self.call(Request::ConnectDevice {
            address: address.into(),
        })
        .await
    }
    /// Returns the share code.
    pub async fn share_pair(&self, id: &str, share: Option<&str>) -> Result<String, ClientError> {
        self.call(Request::SharePair {
            id: id.into(),
            share: share.map(Into::into),
        })
        .await
    }
    pub async fn share_code(&self, id: &str) -> Result<Option<String>, ClientError> {
        self.call(Request::ShareCode { id: id.into() }).await
    }
    pub async fn unshare_pair(&self, id: &str) -> Result<(), ClientError> {
        self.call(Request::UnsharePair { id: id.into() }).await
    }
    pub async fn sharing(&self, id: &str) -> Result<Option<PairSharing>, ClientError> {
        self.call(Request::Sharing { id: id.into() }).await
    }
    pub async fn share_with(&self, id: &str, all: bool, devices: Vec<String>) -> Result<(), ClientError> {
        self.call(Request::ShareWith {
            id: id.into(),
            all,
            devices,
        })
        .await
    }
    /// Shares a pair and says with whom, in one step. Returns the share code. An older daemon can't
    /// be asked: [`ClientError::NeedsUpdate`].
    pub async fn share_pair_with(
        &self,
        id: &str,
        share: Option<&str>,
        all: bool,
        devices: Vec<String>,
    ) -> Result<String, ClientError> {
        self.call(Request::SharePairWith {
            id: id.into(),
            share: share.map(Into::into),
            all,
            devices,
        })
        .await
    }
    pub async fn offers(&self) -> Result<Vec<OfferInfo>, ClientError> {
        self.call(Request::Offers).await
    }
    pub async fn decline_offer(&self, share: &str, from: &str) -> Result<(), ClientError> {
        self.call(Request::DeclineOffer {
            share: share.into(),
            from: from.into(),
        })
        .await
    }
    pub async fn accept_offer(
        &self,
        share: &str,
        from: &str,
        local_root: &str,
        name: Option<&str>,
    ) -> Result<Pair, ClientError> {
        self.call(Request::AcceptOffer {
            share: share.into(),
            from: from.into(),
            local_root: local_root.into(),
            name: name.map(Into::into),
            lang: None,
        })
        .await
    }
    /// [`Client::accept_offer`] with a refusal by a pair rule worded in `lang`
    /// ([`RemoteError::pair_rule`]).
    pub async fn accept_offer_in(
        &self,
        share: &str,
        from: &str,
        local_root: &str,
        name: Option<&str>,
        lang: Lang,
    ) -> Result<Pair, ClientError> {
        self.call(Request::AcceptOffer {
            share: share.into(),
            from: from.into(),
            local_root: local_root.into(),
            name: name.map(Into::into),
            lang: Some(lang),
        })
        .await
    }
    pub async fn keep_device(&self, id: &str) -> Result<(), ClientError> {
        self.call(Request::KeepDevice { id: id.into() }).await
    }
    pub async fn invite_device(&self) -> Result<PairingStatus, ClientError> {
        self.invite_device_by(FindBy::Automatic).await
    }
    /// [`Client::invite_device`] with a code that leads to this computer one chosen way.
    pub async fn invite_device_by(&self, find_by: FindBy) -> Result<PairingStatus, ClientError> {
        self.call(Request::InviteDevice { find_by }).await
    }
    pub async fn join_device(&self, code: &str) -> Result<(), ClientError> {
        self.join_device_at(code, &[]).await
    }
    /// Joins with a scanned or typed code, trying `addresses` (`ip:port`) first for a typed code.
    pub async fn join_device_at(&self, code: &str, addresses: &[String]) -> Result<(), ClientError> {
        self.call(Request::JoinDevice {
            code: code.into(),
            addresses: addresses.to_vec(),
        })
        .await
    }
    pub async fn pairing_status(&self) -> Result<PairingStatus, ClientError> {
        self.call(Request::PairingStatus).await
    }
    pub async fn confirm_pairing(&self, accept: bool) -> Result<PairingStatus, ClientError> {
        self.call(Request::ConfirmPairing { accept }).await
    }
    pub async fn cancel_pairing(&self) -> Result<(), ClientError> {
        self.call(Request::CancelPairing).await
    }
    pub async fn accounts(&self) -> Result<Vec<Account>, ClientError> {
        self.call(Request::Accounts).await
    }
    /// Returns the sign-in URL (also opened in the browser by the daemon).
    pub async fn add_account(&self) -> Result<String, ClientError> {
        self.call(Request::AddAccount).await
    }
    pub async fn remove_account(&self, id: &str) -> Result<(), ClientError> {
        self.call(Request::RemoveAccount { id: id.into() }).await
    }
    pub async fn drive_folders(
        &self,
        account: &str,
        parent_id: &str,
    ) -> Result<Vec<DriveFolder>, ClientError> {
        self.call(Request::DriveFolders {
            account: account.into(),
            parent_id: parent_id.into(),
        })
        .await
    }
    pub async fn resolve_drive_path(
        &self,
        account: &str,
        path: &str,
        create: bool,
    ) -> Result<DriveFolder, ClientError> {
        self.call(Request::ResolveDrivePath {
            account: account.into(),
            path: path.into(),
            create,
        })
        .await
    }
    pub async fn views(&self) -> Result<ViewsInfo, ClientError> {
        self.call(Request::Views).await
    }
    pub async fn add_view(&self, view: NewView) -> Result<View, ClientError> {
        self.call(Request::AddView { view }).await
    }
    pub async fn remove_view(&self, id: &str, keep_files: bool) -> Result<(), ClientError> {
        self.call(Request::RemoveView {
            id: id.into(),
            keep_files,
        })
        .await
    }
    pub async fn set_view_enabled(&self, id: &str, enabled: bool) -> Result<(), ClientError> {
        self.call(Request::SetViewEnabled {
            id: id.into(),
            enabled,
        })
        .await
    }
    pub async fn set_view_cache_limit(&self, id: &str, limit: u64) -> Result<(), ClientError> {
        self.call(Request::SetViewCacheLimit { id: id.into(), limit })
            .await
    }
    pub async fn refresh_view(&self, id: &str) -> Result<(), ClientError> {
        self.call(Request::RefreshView { id: id.into() }).await
    }
    pub async fn pin_path(&self, path: &str) -> Result<(), ClientError> {
        self.call(Request::PinPath { path: path.into() }).await
    }
    pub async fn unpin_path(&self, path: &str) -> Result<(), ClientError> {
        self.call(Request::UnpinPath { path: path.into() }).await
    }
    pub async fn vaults(&self) -> Result<Vec<VaultInfo>, ClientError> {
        self.call(Request::Vaults).await
    }
    pub async fn create_vault(&self, vault: NewVault) -> Result<VaultInfo, ClientError> {
        self.call(Request::CreateVault { vault }).await
    }
    pub async fn unlock_vault(&self, id: &str, passphrase: Passphrase) -> Result<VaultInfo, ClientError> {
        self.call(Request::UnlockVault {
            id: id.into(),
            passphrase,
        })
        .await
    }
    pub async fn unlock_vault_folder(
        &self,
        folder: VaultFolder,
        passphrase: Passphrase,
    ) -> Result<VaultInfo, ClientError> {
        self.call(Request::UnlockVaultFolder { folder, passphrase }).await
    }
    pub async fn upgrade_vault(
        &self,
        id: &str,
        folder: VaultFolder,
        passphrase: Passphrase,
    ) -> Result<VaultUpgrade, ClientError> {
        self.call(Request::UpgradeVault {
            id: id.into(),
            folder,
            passphrase,
        })
        .await
    }
    pub async fn lock_vault(&self, id: &str) -> Result<(), ClientError> {
        self.call(Request::LockVault { id: id.into() }).await
    }
    /// What "Copy diagnostics" copies ([`Request::Diagnostics`]).
    pub async fn diagnostics(&self) -> Result<String, ClientError> {
        self.call(Request::Diagnostics).await
    }
    pub async fn setting(&self, key: &str) -> Result<Option<String>, ClientError> {
        self.call(Request::Setting { key: key.into() }).await
    }
    pub async fn set_setting(&self, key: &str, value: &str) -> Result<(), ClientError> {
        self.call(Request::SetSetting {
            key: key.into(),
            value: value.into(),
        })
        .await
    }
    pub async fn shutdown(&self) -> Result<(), ClientError> {
        self.call(Request::Shutdown).await
    }
}
