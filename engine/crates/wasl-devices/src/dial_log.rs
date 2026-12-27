//! What came of each dial to another device, in the log: which device, by which kind of way, and why
//! not. Never an address. A device by its tag alone, and only one that is meant or proved who it is:
//! whoever else answers is "unknown".

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Mutex;
use std::time::Duration;

use tokio::time::Instant;
use wasl_net::{DeviceId, NetKind, Nets, PeerLink, QuicError, QuicLink};
use wasl_store::{LogValue, SharedStore};

/// The same result for the same device is written once in this time, with how many there were: a
/// device that is away is dialed at every address it has, again and again, and strangers on the network
/// can make this device dial, a member too: its address is no secret there. Neither may push the rest
/// out of the log.
///
/// One line comes sooner: the first connection after a failure that was written. As that failure was
/// itself one in this time, failures and connections in turn stay as few.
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
    said: Mutex<Lines>,
}

#[derive(Default)]
struct Lines {
    last: HashMap<Key, Said>,
    /// Devices with a failure written since their last connection was.
    failed: HashSet<DeviceId>,
}

impl Lines {
    /// One more of these: what to write now, and how many each line stands for.
    fn note(&mut self, key: Key) -> Vec<(Key, u64)> {
        let (id, _, result) = key;
        let connected = result == "connected";
        let back = connected && id.is_some_and(|id| self.failed.contains(&id));
        if let Some(s) = self.last.get_mut(&key)
            && s.at.elapsed() < SAME_AGAIN
            && !back
        {
            s.more += 1;
            return Vec::new();
        }
        let mut lines = Vec::new();
        if back {
            // What was only counted until then comes first.
            for (k, s) in &mut self.last {
                if k.0 == id && *k != key && s.more > 0 {
                    lines.push((*k, std::mem::take(&mut s.more)));
                }
            }
        }
        let at = Instant::now();
        let before = self.last.insert(key, Said { at, more: 0 });
        lines.push((key, before.map_or(0, |s| s.more) + 1));
        if let Some(id) = id {
            if connected {
                self.failed.remove(&id);
            } else {
                self.failed.insert(id);
            }
        }
        lines
    }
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
        let lines = self.said.lock().unwrap_or_else(|p| p.into_inner()).note(key);
        if lines.is_empty() {
            return;
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use wasl_store::{Log, Store};

    struct World {
        dials: DialLog,
        dir: tempfile::TempDir,
    }

    impl World {
        fn new() -> World {
            let dir = tempfile::tempdir().unwrap();
            let store = SharedStore::new(Store::open_in_memory().unwrap());
            store.lock().set_log(Log::in_dir(dir.path().join("logs")));
            let nets = Nets::new(Arc::new(|| Ok(Vec::new())), Arc::new(|_| None));
            World {
                dials: DialLog::new(store, nets),
                dir,
            }
        }

        /// A dial of the device made from this number, over the home network.
        fn dial(&self, device: u8, result: &'static str) {
            self.dials.note((Some(id(device)), "home", result));
        }

        /// The lines so far of that device: result and times.
        fn lines(&self, device: u8) -> Vec<String> {
            let log =
                std::fs::read_to_string(self.dir.path().join("logs").join("wasl.log")).unwrap_or_default();
            let tag = format!(" dial device={} way=", LogValue::device(&id(device).to_string()));
            let lines = log.lines().filter_map(|l| l.split_once(&tag));
            lines
                .map(|(_, l)| l.split_once(" result=").unwrap().1.replace(" times=", " "))
                .collect()
        }
    }

    fn id(n: u8) -> DeviceId {
        DeviceId::from_public_key(&[n; 32])
    }

    async fn minutes(n: u64) {
        tokio::time::advance(Duration::from_secs(n * 60)).await;
    }

    /// A stranger can announce a member's real address again and again, and each dial succeeds.
    #[tokio::test(start_paused = true)]
    async fn connections_made_again_and_again_are_counted_like_any_other_result() {
        let w = World::new();
        for _ in 0..200 {
            w.dial(1, "connected");
        }
        assert_eq!(["connected 1"], w.lines(1)[..]);
        minutes(11).await;
        w.dial(1, "connected");
        assert_eq!(["connected 1", "connected 200"], w.lines(1)[..]);
    }

    #[tokio::test(start_paused = true)]
    async fn the_first_connection_after_a_failure_is_written_at_once_after_what_was_counted() {
        let w = World::new();
        w.dial(1, "connected");
        w.dial(1, "connected");
        for _ in 0..3 {
            w.dial(1, "no_answer");
        }
        // Another device's results are its own.
        w.dial(2, "refused");
        w.dial(2, "refused");
        w.dial(1, "connected");
        w.dial(1, "connected");
        let one = ["connected 1", "no_answer 1", "no_answer 2", "connected 2"];
        assert_eq!(one, w.lines(1)[..]);
        assert_eq!(["refused 1"], w.lines(2)[..]);
        // Nothing is lost or told twice.
        minutes(11).await;
        w.dial(1, "no_answer");
        w.dial(1, "connected");
        w.dial(2, "refused");
        assert_eq!(["no_answer 1", "connected 2"], w.lines(1)[4..]);
        assert_eq!(["refused 1", "refused 2"], w.lines(2)[..]);
    }

    #[tokio::test(start_paused = true)]
    async fn failures_and_connections_in_turn_do_not_fill_the_log() {
        let w = World::new();
        for _ in 0..200 {
            for result in ["no_answer", "connected", "refused", "connected"] {
                w.dial(1, result);
            }
        }
        let lines = w.lines(1);
        let first = ["no_answer 1", "connected 1", "refused 1", "connected 1"];
        assert_eq!(first, lines[..]);
        minutes(11).await;
        for result in ["no_answer", "refused", "connected"] {
            w.dial(1, result);
        }
        assert_eq!(["no_answer 200", "refused 200", "connected 399"], w.lines(1)[4..]);
    }
}
