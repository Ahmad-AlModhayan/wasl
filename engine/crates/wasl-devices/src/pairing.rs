//! Pairing a new device (docs/DEVICE_SYNC.md §2) over the network.
//!
//! The inviter opens pairing on its device endpoint (while the code is open any key may connect,
//! and may do nothing but pair) and shows a code naming this device and where to reach it. The joiner connects with
//! the inviter's device ID pinned, and the two run [`wasl_net::Session`]s in rounds: the joiner
//! sends its messages, the inviter answers with its own. Both people see four words and confirm
//! on both devices; then the inviter adds the joiner to the group and hands it the group's
//! operations, which the joiner adopts.
//!
//! The joiner's key in the pairing messages must be the key it proved in the TLS handshake, so a
//! relay in the middle cannot pair its own key. One code, one non-removed attempt: the first
//! non-removed connection uses the invitation up, whatever happens next. A device the group
//! removed gets at most one separate proof check per invitation (burning the code if its proof
//! fails, or keeping it open if its proof checks out).

use std::collections::{HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::status::{PairingStage, PairingStatus};
use async_trait::async_trait;
use futures_util::StreamExt as _;
use wasl_net::pairing::{Invitation, JoinCode, PairingCode, Session, ShortCode, State};
use wasl_net::{
    DeviceId, Endpoint, IndexPage, PairReply, PairRound, PeerError, PeerLink, PeerResult, PeerService,
    ShareId, Trust,
};

use crate::devices::{Devices, clean_name, one_after_another};
use wasl_core::FindBy;
use wasl_net::pairing::MAX_ADDRS;
use wasl_proto::words::{Rendered, Values, render};
use wasl_proto::{Lang, UpdateSide};

/// How often the joiner asks the inviter for news.
const POLL: Duration = Duration::from_millis(300);
/// How long a joiner holding a typed code looks for a device with a pairing open.
const FIND_WAIT: Duration = Duration::from_secs(20);
/// How long one device found for a typed code gets to show the words.
const CANDIDATE_WAIT: Duration = Duration::from_secs(15);

/// The catalogue words of a pairing failure, in English: what `PairingStatus::message` carries.
fn words_en(key: &str) -> String {
    render(key, &Values::default(), Lang::En, None, &[], &mut |_| {}).text
}

/// Why a join stopped.
enum Stop {
    /// The person cancelled: the status is already idle.
    Cancelled,
    /// Ended with the catalogue entry `key`.
    Failed(&'static str),
    /// A device answered but one of the two is too old for the other.
    Update(UpdateSide),
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn idle() -> PairingStatus {
    PairingStatus {
        stage: PairingStage::Idle,
        inviting: false,
        code: None,
        short_code: None,
        expires_at: None,
        words: Vec::new(),
        peer_name: None,
        peer_id: None,
        confirmed_here: false,
        message: None,
        failure: None,
        find_by: FindBy::Automatic,
    }
}

/// Why no pairing code was made: a catalogue entry (`pair.*`) and its values. Its `Display` is the
/// English.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotInvited {
    pub key: &'static str,
    pub values: Box<Values>,
}

impl NotInvited {
    fn new(key: &'static str) -> Self {
        Self {
            key,
            values: Box::default(),
        }
    }

    pub fn words(&self, lang: Lang) -> Rendered {
        render(self.key, &self.values, lang, None, &[], &mut |_| {})
    }
}

impl std::fmt::Display for NotInvited {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.words(Lang::En).text)
    }
}

impl std::error::Error for NotInvited {}

/// The one pairing this daemon runs at a time, and what the screens show about it.
pub struct Pairing {
    devices: Arc<Devices>,
    status: Arc<Mutex<PairingStatus>>,
    /// The inviter's or joiner's session.
    session: Arc<Mutex<Option<Session>>>,
    /// Messages produced here (the local confirmation) waiting for the next round.
    outbox: Arc<Mutex<Vec<wasl_net::pairing::Message>>>,
    on_change: Arc<dyn Fn() + Send + Sync>,
    /// Counts pairings started and cancelled, so a join task that was cancelled never touches the
    /// pairing that came after it.
    epoch: Arc<AtomicU64>,
}

impl Pairing {
    pub fn new(devices: Arc<Devices>, on_change: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self {
            devices,
            status: Arc::new(Mutex::new(idle())),
            session: Arc::new(Mutex::new(None)),
            outbox: Arc::new(Mutex::new(Vec::new())),
            on_change,
            epoch: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn status(&self) -> PairingStatus {
        self.status.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Whether the join started as `epoch` is still the pairing in charge.
    fn current(&self, epoch: u64) -> bool {
        self.epoch.load(Ordering::SeqCst) == epoch
    }

    fn busy(&self) -> bool {
        matches!(self.status().stage, PairingStage::Waiting | PairingStage::Confirm)
    }

    /// [`Pairing::invite_by`] with the way left to the devices.
    pub fn invite(&self) -> Result<PairingStatus, NotInvited> {
        self.invite_by(&FindBy::Automatic)
    }

    /// Opens an invitation: a pairing endpoint on every interface, and the code to show. The code
    /// (not the 8 characters, which carry no address) holds the addresses that fit `find_by`: all
    /// of this device's by default, at home first and then over Tailscale. Without one that fits
    /// nothing is opened. Who is answered does not depend on it.
    pub fn invite_by(&self, find_by: &FindBy) -> Result<PairingStatus, NotInvited> {
        if self.busy() {
            return Err(NotInvited::new("pair.already_open"));
        }
        let addrs = self.devices.invite_addrs(find_by, MAX_ADDRS).map_err(|key| {
            let mut e = NotInvited::new(key);
            if let FindBy::Address { address } = find_by {
                *e.values = Values::default().device(address.clone());
            }
            e
        })?;
        let epoch = self.epoch.fetch_add(1, Ordering::SeqCst) + 1;
        let mut invitation =
            Invitation::new(self.devices.id(), addrs, now()).map_err(|_| NotInvited::new("pair.other"))?;
        // The same invitation also reads as 8 characters a person can type.
        let short = invitation.enable_short_code().to_string();
        let code = invitation.code().to_qr();
        let expires_at = invitation.expires_at();
        let host = Arc::new(Host {
            state: Mutex::new(HostState {
                invitation: Some(invitation),
                peer: None,
                removed_check: None,
            }),
            epoch,
            current_epoch: self.epoch.clone(),
            session: self.session.clone(),
            outbox: self.outbox.clone(),
            status: self.status.clone(),
            devices: self.devices.clone(),
            on_change: self.on_change.clone(),
        });
        *self.session.lock().unwrap_or_else(|p| p.into_inner()) = None;
        self.outbox.lock().unwrap_or_else(|p| p.into_inner()).clear();
        let service: Arc<dyn PeerService> = host.clone();
        self.devices.open_pairing(service.clone());
        // The code stops working at its expiry whatever else happens. It also ends when the group
        // removes the device that came for it: its connection is closed then, so no round of its
        // comes to say so.
        let (devices, status, change) = (self.devices.clone(), self.status.clone(), self.on_change.clone());
        let wait = Duration::from_secs(expires_at.saturating_sub(now()));
        tokio::spawn(async move {
            let ends = tokio::time::Instant::now() + wait;
            let key = loop {
                let left = ends.saturating_duration_since(tokio::time::Instant::now());
                tokio::time::sleep(left.min(POLL)).await;
                if !devices.pairing_host_is(&service) {
                    return;
                }
                let joiner = host
                    .state
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .peer
                    .as_ref()
                    .map(|p| p.0);
                if joiner.is_some_and(|id| devices.group_removed(&id)) {
                    break "pair.other";
                }
                if tokio::time::Instant::now() >= ends {
                    break expired_key(true);
                }
            };
            devices.close_pairing();
            let mut st = status.lock().unwrap_or_else(|p| p.into_inner());
            if matches!(st.stage, PairingStage::Waiting | PairingStage::Confirm) {
                st.stage = PairingStage::Failed;
                st.code = None;
                st.short_code = None;
                st.words.clear();
                st.failure = Some(key.into());
                st.message = Some(words_en(key));
            }
            drop(st);
            change();
        });
        let status = PairingStatus {
            stage: PairingStage::Waiting,
            inviting: true,
            code: Some(code),
            short_code: Some(short),
            expires_at: Some(expires_at),
            find_by: find_by.clone(),
            ..idle()
        };
        *self.status.lock().unwrap_or_else(|p| p.into_inner()) = status.clone();
        (self.on_change)();
        Ok(status)
    }

    /// Joins the device whose code was scanned or typed, with no address to try first
    /// ([`Pairing::join_at`]).
    pub fn join(self: &Arc<Self>, code: &str) -> Result<(), String> {
        self.join_at(code, &[])
    }

    /// Joins the device whose code was scanned (the long `WASL:` code) or typed (8 characters,
    /// any case, with or without a dash or spaces). Runs in the background; follow it with
    /// [`Pairing::status`], where a code that can't be read, or doesn't match, ends as a
    /// `Failed` pairing with a catalogue key.
    ///
    /// `hints` are addresses (`ip:port`) to try for a typed code, for a network where
    /// discovery is blocked. They only say where to knock: the code still has to prove itself.
    pub fn join_at(self: &Arc<Self>, code: &str, hints: &[String]) -> Result<(), String> {
        if self.busy() {
            return Err("A device is already being added. Finish or cancel that first.".into());
        }
        let hints = hints
            .iter()
            .map(|h| {
                h.trim()
                    .parse::<SocketAddr>()
                    .map_err(|_| format!("{h:?} is not an address like 192.168.1.5:4242."))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let code = code.trim();
        let plan = if code.get(..5).is_some_and(|p| p.eq_ignore_ascii_case("WASL:")) {
            match PairingCode::from_qr(code) {
                Ok(c) => Plan::Qr(c),
                Err(_) => {
                    self.fail("pair.bad_code");
                    return Ok(());
                }
            }
        } else {
            match ShortCode::parse(code) {
                Ok(c) => Plan::Short(c, hints),
                Err(_) => {
                    self.fail("pair.bad_code");
                    return Ok(());
                }
            }
        };
        if let Plan::Qr(c) = &plan
            && c.device_id == self.devices.id()
        {
            self.fail("pair.own_code");
            return Ok(());
        }
        let epoch = self.epoch.fetch_add(1, Ordering::SeqCst) + 1;
        let peer_id = match &plan {
            Plan::Qr(c) => Some(c.device_id.to_string()),
            Plan::Short(..) => None,
        };
        *self.session.lock().unwrap_or_else(|p| p.into_inner()) = None;
        self.outbox.lock().unwrap_or_else(|p| p.into_inner()).clear();
        self.set(PairingStatus {
            stage: PairingStage::Waiting,
            inviting: false,
            peer_id,
            ..idle()
        });
        let me = self.clone();
        tokio::spawn(async move {
            match me.run_join(plan, epoch).await {
                Ok(()) | Err(Stop::Cancelled) => {}
                Err(Stop::Failed(key)) if me.current(epoch) => me.fail(key),
                Err(Stop::Update(behind)) if me.current(epoch) => me.fail(update_key(behind)),
                Err(Stop::Failed(_) | Stop::Update(_)) => {}
            }
        });
        Ok(())
    }

    /// Starts this device's side with `code` and queues the Hello to send first.
    fn start_session(&self, code: &JoinCode) -> Result<(), Stop> {
        let (session, hello) =
            Session::join(code, self.devices.public_key(), now()).map_err(|_| Stop::Failed("pair.other"))?;
        *self.session.lock().unwrap_or_else(|p| p.into_inner()) = Some(session);
        let mut out = self.outbox.lock().unwrap_or_else(|p| p.into_inner());
        out.clear();
        out.push(hello);
        Ok(())
    }

    /// An endpoint that only dials, from the addresses this device listens on: it hears the devices
    /// it dials and nobody else.
    fn dialing_endpoint(&self, trust: Trust) -> Result<Endpoint, Stop> {
        let listen = self.devices.local_addr();
        let from = SocketAddr::new(listen.map_err(|_| Stop::Failed("pair.other"))?.ip(), 0);
        Endpoint::bind_admitting(
            from,
            self.devices.key(),
            trust,
            Arc::new(|_| false),
            Some(Arc::new(|_| false)),
        )
        .map_err(|_| Stop::Failed("pair.other"))
    }

    async fn run_join(&self, plan: Plan, epoch: u64) -> Result<(), Stop> {
        match plan {
            Plan::Qr(code) => {
                self.start_session(&JoinCode::Qr(code.clone()))?;
                // Only the device the code names may answer.
                let inviter = code.device_id;
                let trust: Trust = Arc::new(move |pk| DeviceId::from_public_key(pk) == inviter);
                let endpoint = self.dialing_endpoint(trust)?;
                let result = self
                    .try_inviter(&endpoint, &code.addrs, Some(inviter), epoch, None, false)
                    .await;
                endpoint.close();
                result.map_err(|e| e.unwrap_or(Stop::Failed("pair.not_found")))
            }
            Plan::Short(code, hints) => self.run_short(code, hints, epoch).await,
        }
    }

    /// A typed code does not say who made it: try the hints, then every device announcing an open
    /// pairing, each with a fresh session. A device that answers wrongly costs only its own
    /// invitation, and nothing the joiner sends before the inviter proves itself depends on the
    /// code.
    async fn run_short(&self, code: ShortCode, hints: Vec<SocketAddr>, epoch: u64) -> Result<(), Stop> {
        let endpoint = self.dialing_endpoint(Arc::new(|_| true))?;
        let mut browser = self.devices.browse_pairing();
        let mut end = tokio::time::Instant::now() + FIND_WAIT;
        // With each, whether the person here typed it.
        let mut queue: VecDeque<(Vec<SocketAddr>, bool)> =
            hints.into_iter().map(|h| (vec![h], true)).collect();
        let mut seen: HashSet<SocketAddr> = HashSet::new();
        let mut answered: Option<&'static str> = None;
        // A device too old for this one (or the other way round): said if nothing else answers.
        let mut outdated: Option<UpdateSide> = None;
        let result = loop {
            if !self.busy() || !self.current(epoch) {
                break Err(Stop::Cancelled);
            }
            let Some((addrs, typed)) = queue.pop_front() else {
                let Some(b) = browser.as_mut() else {
                    break Err(none_fit(answered, outdated));
                };
                match tokio::time::timeout_at(end, b.next()).await {
                    Ok(Some(found)) if found.token != self.devices.token() => {
                        let fresh: Vec<_> = found.addrs.into_iter().filter(|a| seen.insert(*a)).collect();
                        if !fresh.is_empty() {
                            queue.push_back((fresh, false));
                        }
                        continue;
                    }
                    Ok(Some(_)) => continue,
                    // Discovery was started again meanwhile: look on with that one. There is none once
                    // it is over.
                    Ok(None) => {
                        browser = self.devices.browse_pairing();
                        continue;
                    }
                    Err(_) => break Err(none_fit(answered, outdated)),
                }
            };
            if let Err(stop) = self.start_session(&JoinCode::Short(code.clone())) {
                break Err(stop);
            }
            match self
                .try_inviter(&endpoint, &addrs, None, epoch, Some(CANDIDATE_WAIT), typed)
                .await
            {
                Ok(()) => break Ok(()),
                // Nobody answered there: look on.
                Err(None) => {}
                // Refused before anything was used up, and for good: no other device matters.
                Err(Some(Stop::Failed("pair.device_removed"))) => {
                    break Err(Stop::Failed("pair.device_removed"));
                }
                Err(Some(Stop::Cancelled)) => break Err(Stop::Cancelled),
                Err(Some(Stop::Update(n))) => {
                    outdated.get_or_insert(n);
                }
                // A device answered and the code did not fit it: the next may be the right one.
                Err(Some(Stop::Failed(key))) => {
                    answered.get_or_insert(key);
                    // Someone is there: a late second announcement gets a moment, not the
                    // whole wait.
                    end = end.min(tokio::time::Instant::now() + Duration::from_millis(1500));
                }
            }
        };
        endpoint.close();
        result
    }

    /// Reaches the inviter at whichever of `addrs` answers first and runs the rounds to the end.
    /// `typed`: the person here typed them, so the one that answers is kept.
    /// `Err(None)`: no address answered at all, so nothing was used up anywhere.
    async fn try_inviter(
        &self,
        endpoint: &Endpoint,
        addrs: &[SocketAddr],
        pinned: Option<DeviceId>,
        epoch: u64,
        budget: Option<Duration>,
        typed: bool,
    ) -> Result<(), Option<Stop>> {
        let mut link = None;
        let mut update = None;
        let mut dials = one_after_another(addrs, |addr| endpoint.connect(addr, pinned));
        while let Some(dialed) = dials.next().await {
            match dialed {
                Ok(l) => {
                    link = Some(l);
                    break;
                }
                Err(wasl_net::QuicError::NeedsUpdate { behind, .. }) => {
                    let behind = match behind {
                        wasl_net::proto::Behind::This => UpdateSide::This,
                        wasl_net::proto::Behind::Peer => UpdateSide::Peer,
                    };
                    update = Some(behind);
                }
                Err(_) => {}
            }
        }
        drop(dials);
        let Some(link) = link else {
            return Err(update.map(Stop::Update));
        };
        let result = self.rounds(&link, pinned, epoch, budget, typed).await;
        link.close();
        result.map_err(Some)
    }

    /// `budget`: how long a device may keep this join waiting before it has shown the words. A
    /// device that answers and never proves itself must not hold up the one that would.
    async fn rounds(
        &self,
        link: &wasl_net::QuicLink,
        pinned: Option<DeviceId>,
        epoch: u64,
        budget: Option<Duration>,
        typed: bool,
    ) -> Result<(), Stop> {
        let inviter = link.peer();
        let deadline = now() + wasl_net::pairing::CODE_TTL_SECS;
        let started = tokio::time::Instant::now();
        let mut code_proved = false;
        let mut has_outgoing = false;
        loop {
            if !self.current(epoch) {
                return Err(Stop::Cancelled);
            }
            if let Some(b) = budget
                && !has_outgoing
                && started.elapsed() > b
                && self.status().stage != PairingStage::Confirm
            {
                return Err(Stop::Failed("pair.timed_out"));
            }
            let msgs = std::mem::take(&mut *self.outbox.lock().unwrap_or_else(|p| p.into_inner()));
            let reply = match link
                .pair(PairRound {
                    msgs,
                    name: Some(self.devices.name()),
                })
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    // A device removed while the words show has its connection closed saying so.
                    let key = if link.closed_as_removed() {
                        "pair.device_removed"
                    } else {
                        remote_key(&e)
                    };
                    if key == "pair.device_removed" {
                        let trusted = code_proved
                            || pinned == Some(inviter)
                            || self.devices.members().iter().any(|m| m.id == inviter);
                        if trusted {
                            // A device that proved the pairing code, was pinned by a scanned QR
                            // code, or is a member of this device's own group says its key was
                            // removed: the next start gives it a new key and a clean group.
                            let _ = self.devices.note_removed();
                            return Err(Stop::Failed("pair.device_removed"));
                        }
                        return Err(Stop::Failed("pair.other"));
                    }
                    return Err(Stop::Failed(key));
                }
            };
            // The inviter's key in its Hello must be the key it proved to TLS.
            let swapped = reply.msgs.iter().any(|m| {
                matches!(m, wasl_net::pairing::Message::Hello { pk, .. } if DeviceId::from_public_key(pk) != inviter)
            });
            if swapped {
                return Err(Stop::Failed("pair.other"));
            }
            let state = {
                let mut guard = self.session.lock().unwrap_or_else(|p| p.into_inner());
                let Some(s) = guard.as_mut() else {
                    return Err(Stop::Cancelled);
                };
                let mut out = Vec::new();
                for m in &reply.msgs {
                    out.extend(s.handle(m, now()));
                }
                out.extend(s.tick(now()));
                if s.words().is_some() {
                    code_proved = true;
                }
                has_outgoing = {
                    let mut outbox = self.outbox.lock().unwrap_or_else(|p| p.into_inner());
                    outbox.extend(out);
                    !outbox.is_empty()
                };
                let state = s.state();
                // Hold off showing the four words until Proof_J has been sent and accepted, so a
                // removed device never flashes words before pair.device_removed. Also avoid writing
                // Failed on Aborted here so run_short can still try remaining candidates.
                if !has_outgoing && !matches!(state, State::Aborted(_)) {
                    self.show(s);
                }
                state
            };
            match state {
                State::Paired if !reply.ops.is_empty() => {
                    let inviter_pk = {
                        let guard = self.session.lock().unwrap_or_else(|p| p.into_inner());
                        guard.as_ref().and_then(|s| s.paired_peer()).map(|p| p.pk)
                    }
                    .ok_or(Stop::Failed("pair.other"))?;
                    self.devices
                        .join(&reply.ops, &inviter_pk)
                        .map_err(|_| Stop::Failed("pair.other"))?;
                    let _ = self.devices.dial(link.remote_addr(), typed).await;
                    let name = self
                        .devices
                        .members()
                        .into_iter()
                        .find(|d| d.id == inviter)
                        .map(|d| d.name);
                    self.set(PairingStatus {
                        stage: PairingStage::Paired,
                        peer_name: name,
                        peer_id: Some(inviter.to_string()),
                        ..idle()
                    });
                    return Ok(());
                }
                State::Aborted(reason) => {
                    // Tell the inviter (best effort), so its screen does not wait on a dead code.
                    let msgs = std::mem::take(&mut *self.outbox.lock().unwrap_or_else(|p| p.into_inner()));
                    if !msgs.is_empty() {
                        let _ = link.pair(PairRound { msgs, name: None }).await;
                    }
                    return Err(Stop::Failed(abort_key(reason, false)));
                }
                _ => {}
            }
            if now() > deadline {
                return Err(Stop::Failed("pair.code_expired"));
            }
            if !has_outgoing {
                tokio::time::sleep(POLL).await;
            }
        }
    }

    /// The person here says the words match (`true`) or not.
    pub fn confirm(&self, accept: bool) -> Result<PairingStatus, String> {
        let mut guard = self.session.lock().unwrap_or_else(|p| p.into_inner());
        let s = guard.as_mut().ok_or("No device is waiting to be added.")?;
        let msgs = if accept { s.confirm(now()) } else { s.reject() };
        self.outbox.lock().unwrap_or_else(|p| p.into_inner()).extend(msgs);
        if accept {
            self.status
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .confirmed_here = true;
            self.show(s);
        }
        drop(guard);
        if !accept {
            self.fail_with(
                "pair.cancelled",
                "You said the words don't match. Nothing was added.".into(),
            );
        }
        (self.on_change)();
        Ok(self.status())
    }

    /// Closes any open invitation or join.
    pub fn cancel(&self) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
        if let Some(s) = self.session.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
            let abort = s.reject();
            self.outbox
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .extend(abort);
        }
        self.devices.close_pairing();
        self.set(idle());
    }

    fn show(&self, s: &Session) {
        show(&self.status, s);
        (self.on_change)();
    }

    fn set(&self, status: PairingStatus) {
        *self.status.lock().unwrap_or_else(|p| p.into_inner()) = status;
        (self.on_change)();
    }

    /// Ends the pairing with the catalogue entry `key`.
    fn fail(&self, key: &'static str) {
        self.fail_with(key, words_en(key));
    }

    fn fail_with(&self, key: &'static str, message: String) {
        *self.session.lock().unwrap_or_else(|p| p.into_inner()) = None;
        self.devices.close_pairing();
        let inviting = self.status().inviting;
        self.set(PairingStatus {
            stage: PairingStage::Failed,
            inviting,
            message: Some(message),
            failure: Some(key.to_owned()),
            ..idle()
        });
    }
}

/// Why a typed code found nobody: a device that answered wrongly says why, else one that is too
/// old or too new, else that nobody was there.
fn none_fit(answered: Option<&'static str>, outdated: Option<UpdateSide>) -> Stop {
    match (answered, outdated) {
        (Some(key), _) => Stop::Failed(key),
        (None, Some(n)) => Stop::Update(n),
        (None, None) => Stop::Failed("pair.not_found"),
    }
}

/// What a join starts from.
enum Plan {
    /// A scanned code: names the inviter and where it is.
    Qr(PairingCode),
    /// A typed code, and addresses to try before looking on the network.
    Short(ShortCode, Vec<SocketAddr>),
}

/// What the inviter says when it refuses a device the group removed. Checked by text on the
/// joiner, which is all a refusal carries.
const REMOVED: &str = "device was removed";

/// The catalogue entry for a failure the inviter answered a round with.
fn remote_key(e: &PeerError) -> &'static str {
    let text = e.to_string();
    if text.contains(REMOVED) {
        "pair.device_removed"
    } else if text.contains("expired") {
        "pair.code_expired"
    } else if text.contains("already used")
        || text.contains("not shared")
        || text.contains("belongs to another")
    {
        "pair.code_used"
    } else {
        "pair.other"
    }
}

/// The words, once both proofs checked out.
fn show(status: &Mutex<PairingStatus>, s: &Session) {
    let mut st = status.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(words) = s.words() {
        st.words = words.iter().map(|w| (*w).to_owned()).collect();
    }
    match s.state() {
        State::AwaitingConfirm { .. } => st.stage = PairingStage::Confirm,
        State::Aborted(reason) => {
            let key = abort_key(reason, st.inviting);
            st.stage = PairingStage::Failed;
            st.message = Some(words_en(key));
            st.failure = Some(key.to_owned());
        }
        _ => {}
    }
}

/// The entry for a code that ran out: the device that showed it makes the new one.
fn expired_key(inviting: bool) -> &'static str {
    if inviting {
        "pair.your_code_expired"
    } else {
        "pair.code_expired"
    }
}

/// The entry for a device too old to pair with the other. It names no device: the version is
/// checked before either has said its name.
fn update_key(behind: UpdateSide) -> &'static str {
    match behind {
        UpdateSide::This => "pair.this_needs_update",
        UpdateSide::Peer => "pair.other_needs_update",
    }
}

fn abort_key(reason: wasl_net::pairing::AbortReason, inviting: bool) -> &'static str {
    use wasl_net::pairing::AbortReason::*;
    match reason {
        Expired => expired_key(inviting),
        ProofFailed | WrongDevice => "pair.wrong_code",
        Rejected | PeerAborted => "pair.cancelled",
        Timeout => "pair.timed_out",
        _ => "pair.other",
    }
}

struct HostState {
    invitation: Option<Invitation>,
    /// The joiner this attempt belongs to: the device of the first non-removed connection.
    peer: Option<(DeviceId, Option<String>)>,
    /// One-shot proof-check session for a previously removed peer, kept separate from `peer`,
    /// `session`, and `status`.
    removed_check: Option<(DeviceId, Session)>,
}

/// The inviter's side: answers pairing rounds on the pairing endpoint, nothing else.
struct Host {
    state: Mutex<HostState>,
    epoch: u64,
    current_epoch: Arc<AtomicU64>,
    session: Arc<Mutex<Option<Session>>>,
    outbox: Arc<Mutex<Vec<wasl_net::pairing::Message>>>,
    status: Arc<Mutex<PairingStatus>>,
    devices: Arc<Devices>,
    on_change: Arc<dyn Fn() + Send + Sync>,
}

impl Host {
    fn active(&self) -> bool {
        self.current_epoch.load(Ordering::SeqCst) == self.epoch
    }

    fn burn_removed_check(&self, reason: wasl_net::pairing::AbortReason) {
        let burned = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.peer.is_some() {
                false
            } else {
                state.removed_check = None;
                if let Some(inv) = state.invitation.as_mut() {
                    inv.burn();
                }
                if !self.active() {
                    false
                } else {
                    let key = abort_key(reason, true);
                    let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
                    if !self.active() {
                        false
                    } else {
                        if matches!(st.stage, PairingStage::Waiting | PairingStage::Confirm) {
                            st.stage = PairingStage::Failed;
                            st.code = None;
                            st.short_code = None;
                            st.words.clear();
                            st.failure = Some(key.to_owned());
                            st.message = Some(words_en(key));
                        }
                        true
                    }
                }
            }
        };
        if burned && self.active() {
            self.devices.close_pairing();
            (self.on_change)();
        }
    }
}

#[async_trait]
impl PeerService for Host {
    async fn shared(&self, _peer: DeviceId) -> Vec<ShareId> {
        Vec::new()
    }

    async fn changes_since(&self, _: DeviceId, _: ShareId, _: u64, _: usize) -> PeerResult<IndexPage> {
        Err(PeerError::NotShared)
    }

    async fn chunk_list(
        &self,
        _: DeviceId,
        _: ShareId,
        _: &str,
        _: wasl_chunk::Hash,
    ) -> PeerResult<wasl_chunk::ChunkList> {
        Err(PeerError::NotShared)
    }

    async fn chunk(&self, _: DeviceId, _: ShareId, _: wasl_chunk::Hash) -> PeerResult<Vec<u8>> {
        Err(PeerError::NotShared)
    }

    async fn notify(&self, _: DeviceId, _: ShareId, _: u64) {}

    async fn pair(&self, peer: DeviceId, round: PairRound) -> PeerResult<PairReply> {
        enum Action {
            RemovedRound1(Session),
            RemovedRound2(Session),
            Normal(Option<Session>),
        }

        let refuse = || PeerError::Protocol("this pairing belongs to another device".into());
        let removed_err = || PeerError::Remote(format!("this {REMOVED} from the group"));
        // The key in the joiner's Hello must be the key it proved to TLS.
        let mut hello = false;
        for m in &round.msgs {
            if let wasl_net::pairing::Message::Hello { pk, .. } = m {
                if DeviceId::from_public_key(pk) != peer {
                    return Err(refuse());
                }
                hello = true;
            }
        }
        if !self.active() {
            return Err(refuse());
        }
        let action = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            match state.peer.as_ref() {
                Some((id, _)) if *id != peer => return Err(refuse()),
                Some(_) => Action::Normal(None),
                // A device the group removed never pairs on its old key. The first such attempt
                // runs one proof check in a separate slot so it can learn the code matches before
                // rotating its key, while keeping the invitation open if it proves the code.
                None if self.devices.group_removed(&peer) => {
                    if hello {
                        let Some(inv) = state.invitation.as_mut() else {
                            return Err(refuse());
                        };
                        match inv.check_removed(self.devices.public_key(), now()) {
                            Ok(Some(s)) => Action::RemovedRound1(s),
                            Ok(None) => {
                                if state.removed_check.as_ref().is_some_and(|(id, _)| *id == peer) {
                                    state.removed_check = None;
                                }
                                return Err(removed_err());
                            }
                            Err(e) => {
                                drop(state);
                                if self.active() {
                                    self.devices.close_pairing();
                                }
                                return Err(PeerError::Remote(e.to_string()));
                            }
                        }
                    } else if state.removed_check.as_ref().is_some_and(|(id, _)| *id == peer) {
                        let Some((_, s)) = state.removed_check.take() else {
                            return Err(refuse());
                        };
                        Action::RemovedRound2(s)
                    } else {
                        return Err(refuse());
                    }
                }
                // The invitation goes to the first connection that opens with a proper Hello;
                // anything else is refused without using it up.
                None if !hello => return Err(refuse()),
                None => {
                    if !self.active() {
                        return Err(refuse());
                    }
                    let started = match state
                        .invitation
                        .as_mut()
                        .ok_or_else(refuse)?
                        .start(self.devices.public_key(), now())
                    {
                        Ok(s) => s,
                        Err(e) => {
                            drop(state);
                            if self.active() {
                                self.devices.close_pairing();
                            }
                            return Err(PeerError::Remote(e.to_string()));
                        }
                    };
                    state.removed_check = None;
                    // The joiner's name is the one in its first round, kept from then on: it
                    // cannot change what the person here sees after the words are shown
                    // (security review 2026-10).
                    let name = round.name.as_deref().and_then(clean_name);
                    state.peer = Some((peer, name.clone()));
                    let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
                    if !self.active() {
                        return Err(refuse());
                    }
                    st.peer_id = Some(peer.to_string());
                    st.peer_name = name;
                    Action::Normal(Some(started))
                }
            }
        };
        let started = match action {
            Action::RemovedRound1(mut s) => {
                let mut out = Vec::new();
                for m in &round.msgs {
                    out.extend(s.handle(m, now()));
                }
                out.extend(s.tick(now()));
                match s.state() {
                    State::AwaitingProof => {
                        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        if state.peer.is_none() && state.invitation.as_ref().is_some_and(|i| !i.is_used()) {
                            state.removed_check = Some((peer, s));
                            drop(state);
                            return Ok(PairReply {
                                msgs: out,
                                ops: Vec::new(),
                            });
                        }
                        return Err(refuse());
                    }
                    State::Aborted(reason) => {
                        self.burn_removed_check(reason);
                        return Ok(PairReply {
                            msgs: out,
                            ops: Vec::new(),
                        });
                    }
                    _ => {
                        self.burn_removed_check(wasl_net::pairing::AbortReason::Unexpected);
                        return Ok(PairReply {
                            msgs: out,
                            ops: Vec::new(),
                        });
                    }
                }
            }
            Action::RemovedRound2(mut s) => {
                let mut out = Vec::new();
                for m in &round.msgs {
                    out.extend(s.handle(m, now()));
                }
                out.extend(s.tick(now()));
                match s.state() {
                    State::AwaitingConfirm { .. } => {
                        // Proof_J checked out: keep the invitation open and refuse so the joiner
                        // knows it was removed and can restart with a new key.
                        return Err(removed_err());
                    }
                    State::AwaitingProof => {
                        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        if state.peer.is_none() && state.invitation.as_ref().is_some_and(|i| !i.is_used()) {
                            state.removed_check = Some((peer, s));
                            drop(state);
                            return Ok(PairReply {
                                msgs: out,
                                ops: Vec::new(),
                            });
                        }
                        return Err(refuse());
                    }
                    State::Aborted(reason) => {
                        self.burn_removed_check(reason);
                        return Ok(PairReply {
                            msgs: out,
                            ops: Vec::new(),
                        });
                    }
                    State::AwaitingHello | State::Paired => {
                        self.burn_removed_check(wasl_net::pairing::AbortReason::Unexpected);
                        return Ok(PairReply {
                            msgs: out,
                            ops: Vec::new(),
                        });
                    }
                }
            }
            Action::Normal(started) => started,
        };
        if !self.active() {
            return Err(refuse());
        }
        let (msgs, paired, ended) = {
            let mut guard = self.session.lock().unwrap_or_else(|e| e.into_inner());
            if !self.active() {
                return Err(refuse());
            }
            let s = match started {
                Some(s) => guard.insert(s),
                None => guard.as_mut().ok_or_else(refuse)?,
            };
            let mut out = std::mem::take(&mut *self.outbox.lock().unwrap_or_else(|e| e.into_inner()));
            for m in &round.msgs {
                out.extend(s.handle(m, now()));
            }
            out.extend(s.tick(now()));
            if self.active() {
                show(&self.status, s);
            }
            let paired = matches!(s.state(), State::Paired)
                .then(|| s.paired_peer())
                .flatten()
                .filter(|p| p.id == peer);
            (out, paired, matches!(s.state(), State::Aborted(_)))
        };
        if !self.active() {
            return Err(refuse());
        }
        if ended {
            // Over without pairing: nobody else may connect on this code.
            self.devices.close_pairing();
        }
        (self.on_change)();
        let Some(paired) = paired else {
            return Ok(PairReply {
                msgs,
                ops: Vec::new(),
            });
        };
        if !self.active() {
            return Err(refuse());
        }
        // Both confirmed: add the joiner (once) and hand over the group.
        let name = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .peer
            .as_ref()
            .and_then(|(_, n)| n.clone())
            .unwrap_or_else(|| "New device".into());
        let added = if self.devices.members().iter().any(|d| d.id == paired.id) {
            // Added by another device before: the words checked here say it is this person's.
            self.devices.keep_device(paired.id)
        } else {
            self.devices.add_member(paired.pk, &name, now()).map(drop)
        };
        if let Err(e) = added {
            // Removed since this round began: the joiner is told that, not just that it failed.
            return Err(if self.devices.group_removed(&peer) {
                removed_err()
            } else {
                PeerError::Remote(e)
            });
        }
        if self.active() {
            self.devices.close_pairing();
            let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
            if self.active() {
                st.stage = PairingStage::Paired;
                st.peer_name = Some(name);
                st.code = None;
                st.short_code = None;
            }
            drop(st);
            (self.on_change)();
        }
        Ok(PairReply {
            msgs,
            ops: self.devices.group_ops(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wasl_net::pairing::AbortReason;
    use wasl_proto::words::entry;

    #[test]
    fn every_pairing_failure_has_a_catalogue_entry_in_both_languages() {
        for key in [
            "pair.bad_code",
            "pair.wrong_code",
            "pair.code_expired",
            "pair.your_code_expired",
            "pair.this_needs_update",
            "pair.other_needs_update",
            "pair.code_used",
            "pair.not_found",
            "pair.device_removed",
            "pair.cancelled",
            "pair.timed_out",
            "pair.own_code",
            "pair.other",
        ] {
            let e = entry(key).unwrap_or_else(|| panic!("{key} is not in the catalogue"));
            assert!(!e.en.other.is_empty() && !e.ar.other.is_empty(), "{key}");
            assert_eq!(e.en.other, words_en(key));
        }
    }

    #[test]
    fn the_other_devices_answers_map_to_typed_failures() {
        let remote = |t: &str| remote_key(&PeerError::Remote(t.into()));
        assert_eq!("pair.code_expired", remote("this pairing code has expired"));
        assert_eq!("pair.code_used", remote("this pairing code was already used"));
        assert_eq!(
            "pair.device_removed",
            remote(&format!("this {REMOVED} from the group"))
        );
        // A pairing that is closed, or taken by another device, is a used code.
        assert_eq!(
            "pair.code_used",
            remote("this pair is not shared with that device")
        );
        assert_eq!("pair.code_used", remote("this pairing belongs to another device"));
        assert_eq!("pair.other", remote("disk on fire"));
        assert_eq!("pair.wrong_code", abort_key(AbortReason::ProofFailed, false));
        assert_eq!("pair.code_expired", abort_key(AbortReason::Expired, false));
        assert_eq!("pair.your_code_expired", abort_key(AbortReason::Expired, true));
        assert_eq!("pair.cancelled", abort_key(AbortReason::PeerAborted, false));
        assert_eq!("pair.timed_out", abort_key(AbortReason::Timeout, false));
    }
}
