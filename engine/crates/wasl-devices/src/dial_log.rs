//! What came of each dial to another device, in the log: which device, by which kind of way, and why
//! not. Never an address. A device by its tag alone, and only one that is meant or proved who it is:
//! whoever else answers is "unknown".

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Mutex;
use std::time::Duration;

use tokio::time::Instant;
use wasl_net::{DeviceId, NetKind, Nets, PeerLink, QuicError, QuicLink};
use wasl_store::{LogValue, SharedStore};

/// The same result for the same device is written once in this time, with how many there were: a
/// device that is away is dialed at every address it has, again and again, and strangers on the network
/// can make this device dial. Neither may push the rest out of the log.
const SAME_AGAIN: Duration = Duration::from_secs(600);

/// A device (`None`: unknown), a kind of way and a result.
type Key = (Option<DeviceId>, &'static str, &'static str);

struct Said {
    at: Instant,
    /// Those since then that are not written yet.
    more: u64,
}

pub(crate) struct DialLog {
    store: SharedStore,
    nets: Nets,
    said: Mutex<HashMap<Key, Said>>,
}

impl DialLog {
    pub(crate) fn new(store: SharedStore, nets: Nets) -> DialLog {
        DialLog {
            store,
            nets,
            said: Mutex::default(),
        }
    }

    /// The dial of `addr` ended so (`None`: nobody answered in time). It was meant for `id`, if for one,
    /// and the address was `typed` by the person here or came from the device itself.
    pub(crate) fn dialed(
        &self,
        id: Option<DeviceId>,
        addr: SocketAddr,
        typed: bool,
        result: Option<&Result<QuicLink, QuicError>>,
    ) {
        let (proved, word) = match result {
            None => (None, "no_answer"),
            Some(Ok(link)) => (Some(link.peer()), "connected"),
            Some(Err(e)) => why(e),
        };
        self.note((id.or(proved), self.way(addr, typed), word));
    }

    /// `addr` was not dialed: it leads out to the internet now, as when Tailscale went down.
    pub(crate) fn not_dialed(&self, id: DeviceId, addr: SocketAddr, typed: bool) {
        self.note((Some(id), self.way(addr, typed), "not_on_this_network"));
    }

    fn way(&self, addr: SocketAddr, typed: bool) -> &'static str {
        match self.nets.kind(addr.ip()) {
            _ if typed => "typed",
            NetKind::Home => "home",
            NetKind::Private => "tailscale",
            NetKind::Public => "internet",
        }
    }

    fn note(&self, key: Key) {
        let mut lines = Vec::new();
        let mut said = self.said.lock().unwrap_or_else(|p| p.into_inner());
        if let (Some(_), _, "connected") = key {
            // What comes after this is news again. Those that were only counted come first.
            said.retain(|k, s| {
                if k.0 == key.0 && s.more > 0 {
                    lines.push((*k, s.more));
                }
                k.0 != key.0
            });
            lines.push((key, 1));
        } else {
            let before = said.get_mut(&key);
            let more = match before {
                Some(s) if s.at.elapsed() < SAME_AGAIN => {
                    s.more += 1;
                    return;
                }
                Some(s) => s.more,
                None => 0,
            };
            let at = Instant::now();
            said.insert(key, Said { at, more: 0 });
            lines.push((key, more + 1));
        }
        drop(said);
        let Some(log) = self.store.lock().log().cloned() else {
            return;
        };
        for ((id, way, result), times) in lines {
            let device = id.map_or(LogValue::Word("unknown"), |id| LogValue::device(&id.to_string()));
            log.event(
                "dial",
                &[
                    ("device", device),
                    ("way", LogValue::Word(way)),
                    ("result", LogValue::Word(result)),
                    ("times", LogValue::Num(times)),
                ],
            );
        }
    }
}

/// Why a dial failed, and who is known to have answered.
fn why(e: &QuicError) -> (Option<DeviceId>, &'static str) {
    match e {
        QuicError::NotTrusted { .. } | QuicError::WrongPeer { .. } => (None, "another_device"),
        QuicError::NeedsUpdate { peer, .. } => (Some(*peer), "needs_update"),
        QuicError::Removed { by } => (Some(*by), "removed_this_device"),
        QuicError::Connect(said) if said.contains("timed out") || said.contains("did not answer") => {
            (None, "no_answer")
        }
        QuicError::Connect(said) if said.contains("by peer") || said.contains("the peer closed") => {
            (None, "refused")
        }
        QuicError::Bind(_) | QuicError::Tls(_) | QuicError::Connect(_) | QuicError::Protocol(_) => {
            (None, "failed")
        }
    }
}
