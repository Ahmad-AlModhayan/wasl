//! What goes on between a folder and the other devices now: what a run here fetches, how far it is,
//! how it is stopped, and what each other device is known to have of the folder. The engine's status
//! and progress are answered from here for such a run, as they are from its own runs for Drive.

use crate::support::{CancelToken, ProgressListener, Tracker};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};
use wasl_net::DeviceId;
use wasl_proto::engine::{Phase, Progress};
use wasl_store::SharedStore;

/// At most one progress event of a folder in this time, however many files and chunks arrive.
const PROGRESS_EVERY: Duration = Duration::from_millis(100);
/// How long a run that ended with more to read stays "syncing" for its next part, which starts at once.
const NEXT_PART: Duration = Duration::from_secs(5);
/// A device that asked for nothing in this time isn't being sent to: it was paused, say, and doesn't
/// tell.
const QUIET: Duration = Duration::from_secs(10);
/// How soon after a page of the index the next one is asked for by a device that is reading it.
const READS_ON: Duration = Duration::from_secs(30);

/// What another device is known to have of a folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    /// Nothing is known: it hasn't asked for this folder since that is noted down.
    Unknown,
    /// All that is here.
    Has,
    /// It is fetching from this device now.
    Fetching,
    /// Not all that is here, and it isn't fetching.
    Behind,
}

/// Whether discovery on the home networks works, as far as this device can tell alone: it hears its own
/// announcement. Not whether another device hears it, or it another: a firewall or a router that keeps
/// devices apart doesn't show here.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Discovery {
    /// This device doesn't look for others there, or takes no part in a group.
    #[default]
    Off,
    /// It was started a moment ago.
    Starting,
    /// This device hears its own announcement on every one of its home networks, over IPv4 where that has
    /// it. A loss of IPv4 after a good start doesn't show while IPv6 still works there.
    Running,
    /// It hears it on some of them, not on all.
    Partly,
    /// This device is on no home network.
    NoNetwork,
    /// It was started, and this device hears itself on none of them.
    NotRunning,
}

impl Discovery {
    /// Its word in the diagnostics and the log.
    pub fn word(self) -> &'static str {
        match self {
            Discovery::Off => "off",
            Discovery::Starting => "starting",
            Discovery::Running => "running",
            Discovery::Partly => "partly_running",
            Discovery::NoNetwork => "no_home_network",
            Discovery::NotRunning => "not_running",
        }
    }
}

/// The runs with other devices, shared by the engine and this device's part in its group.
#[derive(Clone, Default)]
pub struct DeviceRuns(Arc<Shared>);

#[derive(Default)]
struct Shared {
    runs: Mutex<HashMap<String, Arc<Run>>>,
    listener: Mutex<Option<ProgressListener>>,
    changed: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    peers: Mutex<HashMap<(String, DeviceId), Peer>>,
    /// Folders whose last run left something the others have.
    lacking: Mutex<HashSet<String>>,
    quiet: Mutex<Option<Duration>>,
    discovery: Mutex<Discovery>,
}

struct Run {
    stop: Arc<CancelToken>,
    /// From the first file to fetch on.
    tracker: Mutex<Option<Arc<Tracker>>>,
    /// The files to fetch that are not here yet.
    left: Mutex<HashMap<String, Left>>,
    /// The run is over and its next part is to come before this.
    next_part: Mutex<Option<Instant>>,
}

struct Left {
    size: u64,
    /// Its bytes that the progress counts already.
    counted: u64,
}

/// How far it has the index here in one piece is in the store ([`wasl_store::Store::peer_has`]).
#[derive(Default)]
struct Peer {
    /// What it has above that.
    above: BTreeSet<u64>,
    /// The last number it asked from, other than for a next page.
    from: Option<u64>,
    /// Where the page after the last one it was given begins.
    next_page: Option<u64>,
    /// When it was given that one.
    paged: Option<Instant>,
    /// While it fetches: how many of its requests are open, and when the last one began or ended.
    fetching: Option<(usize, Instant)>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Calls `f` for at most one of the snapshots in each [`PROGRESS_EVERY`], the first at once.
fn now_and_then(f: ProgressListener) -> ProgressListener {
    let last: Mutex<Option<Instant>> = Mutex::new(None);
    Arc::new(move |p: &Progress| {
        {
            let mut last = lock(&last);
            if last.is_some_and(|t| t.elapsed() < PROGRESS_EVERY) {
                return;
            }
            *last = Some(Instant::now());
        }
        f(p);
    })
}

impl DeviceRuns {
    /// Who hears the progress of what is fetched.
    pub(crate) fn set_listener(&self, f: Option<ProgressListener>) {
        *lock(&self.0.listener) = f;
    }

    /// Whether devices on the home network can be found now, for the diagnostics.
    pub fn discovery(&self) -> Discovery {
        *lock(&self.0.discovery)
    }

    pub fn set_discovery(&self, now: Discovery) {
        *lock(&self.0.discovery) = now;
    }

    /// Called when a folder begins or ends to sync with devices, or another device's part in it changes.
    pub fn on_change(&self, f: Arc<dyn Fn() + Send + Sync>) {
        *lock(&self.0.changed) = Some(f);
    }

    /// Test seam: how long a device may ask for nothing before it isn't sent to.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_quiet(&self, quiet: Duration) {
        *lock(&self.0.quiet) = Some(quiet);
    }

    fn changed(&self) {
        let f = lock(&self.0.changed).clone();
        if let Some(f) = f {
            f();
        }
    }

    /// How far the fetching of `pair_id` is; `None` while nothing is fetched.
    pub fn progress(&self, pair_id: &str) -> Option<Progress> {
        let run = lock(&self.0.runs).get(pair_id).cloned()?;
        if run.stop.is_cancelled() || lock(&run.next_part).is_some_and(|until| until <= Instant::now()) {
            return None;
        }
        let tracker = lock(&run.tracker).clone()?;
        Some(tracker.snapshot())
    }

    /// Stops the run of `pair_id`: it ends before its next file, and the one being fetched is given up.
    pub fn stop(&self, pair_id: &str) {
        let run = lock(&self.0.runs).get(pair_id).cloned();
        if let Some(run) = run {
            run.stop.cancel();
            self.changed();
        }
    }

    pub fn stop_all(&self) {
        let runs: Vec<Arc<Run>> = lock(&self.0.runs).values().cloned().collect();
        for run in &runs {
            run.stop.cancel();
        }
        if !runs.is_empty() {
            self.changed();
        }
    }

    /// A run of `pair_id` begins, or goes on with the next part of the last one. One at a time. The next
    /// part of a run that was stopped is stopped too, unless the person asks for it (`by_hand`).
    pub fn begin(&self, pair_id: &str, by_hand: bool) -> DeviceRun {
        let mut runs = lock(&self.0.runs);
        let before = runs.remove(pair_id);
        let stopped = before.as_ref().filter(|r| r.stop.is_cancelled());
        let stop = stopped.filter(|_| !by_hand).map(|r| r.stop.clone());
        let before = before.filter(|r| !r.stop.is_cancelled());
        let run = Arc::new(Run {
            stop: stop.unwrap_or_default(),
            tracker: Mutex::new(before.as_ref().and_then(|r| lock(&r.tracker).clone())),
            left: Mutex::new(
                before
                    .map(|r| std::mem::take(&mut *lock(&r.left)))
                    .unwrap_or_default(),
            ),
            next_part: Mutex::default(),
        });
        runs.insert(pair_id.to_owned(), run.clone());
        drop(runs);
        DeviceRun {
            runs: self.clone(),
            pair_id: pair_id.to_owned(),
            run,
            goes_on: false,
        }
    }

    fn end(&self, pair_id: &str, run: &Arc<Run>) {
        {
            let mut runs = lock(&self.0.runs);
            if !runs.get(pair_id).is_some_and(|r| Arc::ptr_eq(r, run)) {
                return;
            }
            runs.remove(pair_id);
        }
        if lock(&run.tracker).is_some() {
            self.changed();
        }
    }

    /// Notes whether the run of `pair_id` that ends now left something another device has.
    pub fn note_lacking(&self, pair_id: &str, lacks: bool) {
        let mut lacking = lock(&self.0.lacking);
        if lacks {
            lacking.insert(pair_id.to_owned());
        } else {
            lacking.remove(pair_id);
        }
    }

    /// Whether this device lacks something of the folder that a device it reached has.
    pub fn lacks(&self, pair_id: &str) -> bool {
        lock(&self.0.lacking).contains(pair_id)
    }

    /// The device asked for what changed after `since`: it has everything up to there, unless this is
    /// only the next page of what it is reading. `answer` is where the page it gets ends, and whether
    /// there is more.
    pub(crate) fn asked(
        &self,
        store: &SharedStore,
        pair_id: &str,
        peer: DeviceId,
        since: u64,
        answer: (u64, bool),
    ) {
        self.learn(store, pair_id, peer, |p, has| {
            let next_page = p.next_page == Some(since);
            p.next_page = answer.1.then_some(answer.0);
            p.paged = answer.1.then(Instant::now);
            if next_page {
                return has;
            }
            // It went back: something it had passed over is not there after all. By one only, it makes
            // sure this is still the index it was reading.
            let back = p.from.replace(since).is_some_and(|from| since + 1 < from);
            match since {
                // It begins again: what it had doesn't count.
                0 => {
                    p.above.clear();
                    Some(0)
                }
                _ if back => Some(since),
                _ => Some(has.map_or(since, |h| h.max(since))),
            }
        });
    }

    /// Whether the device is in the middle of reading the index, and asks for the page after the one it
    /// was given a moment ago.
    pub(crate) fn reads_on(&self, pair_id: &str, peer: DeviceId, since: u64) -> bool {
        let peers = lock(&self.0.peers);
        let next = peers.get(&(pair_id.to_owned(), peer));
        next.is_some_and(|p| p.next_page == Some(since) && p.paged.is_some_and(|at| at.elapsed() < READS_ON))
    }

    /// The device has the entries here with these sequence numbers: its own index says the same of them.
    pub(crate) fn says_the_same(&self, store: &SharedStore, pair_id: &str, peer: DeviceId, seqs: Vec<u64>) {
        if !seqs.is_empty() {
            self.learn(store, pair_id, peer, |p, has| {
                p.above.extend(seqs);
                has
            });
        }
    }

    fn learn(
        &self,
        store: &SharedStore,
        pair_id: &str,
        peer: DeviceId,
        f: impl FnOnce(&mut Peer, Option<u64>) -> Option<u64>,
    ) {
        let name = peer.to_string();
        let tell = {
            let s = store.lock();
            let mut peers = lock(&self.0.peers);
            let p = peers.entry((pair_id.to_owned(), peer)).or_default();
            let before = s.peer_has(pair_id, &name).unwrap_or_default();
            let mut has = f(p, before);
            if !p.above.is_empty() {
                let from = has.unwrap_or(0);
                p.above = p.above.split_off(&(from + 1));
                if let Ok(up_to) = s.index_had_up_to(pair_id, from, &p.above) {
                    p.above = p.above.split_off(&(up_to + 1));
                    has = has.or((up_to > 0).then_some(0)).map(|_| up_to);
                }
            }
            let Some(now) = has.filter(|_| has != before) else {
                return;
            };
            let _ = s.set_peer_has(pair_id, &name, now);
            let all = s.index_ends_at(pair_id, now).unwrap_or(false);
            if all {
                p.fetching = None;
            }
            all || before.is_none()
        };
        if tell {
            self.changed();
        }
    }

    /// The device asks for a part of a file. Kept until the part is on its way.
    pub(crate) fn sends(&self, pair_id: &str, peer: DeviceId) -> Sends {
        let key = (pair_id.to_owned(), peer);
        let begins = {
            let mut peers = lock(&self.0.peers);
            let p = peers.entry(key.clone()).or_default();
            let open = p.fetching.map_or(0, |(open, _)| open);
            p.fetching.replace((open + 1, Instant::now())).is_none()
        };
        if begins {
            self.changed();
            self.watch_quiet(key.clone());
        }
        Sends {
            runs: Arc::downgrade(&self.0),
            key,
        }
    }

    /// Ends "sending" once the device has asked for nothing for a while.
    fn watch_quiet(&self, key: (String, DeviceId)) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let quiet = lock(&self.0.quiet).unwrap_or(QUIET);
        let weak = Arc::downgrade(&self.0);
        rt.spawn(async move {
            let mut pause = quiet;
            loop {
                tokio::time::sleep(pause).await;
                let Some(runs) = weak.upgrade().map(DeviceRuns) else {
                    return;
                };
                {
                    let mut peers = lock(&runs.0.peers);
                    let Some(p) = peers.get_mut(&key) else { return };
                    let Some((open, at)) = p.fetching else { return };
                    if open > 0 || at.elapsed() < quiet {
                        let left = quiet.saturating_sub(at.elapsed());
                        pause = if open > 0 {
                            quiet
                        } else {
                            left.max(Duration::from_millis(10))
                        };
                        continue;
                    }
                    p.fetching = None;
                }
                runs.changed();
                return;
            }
        });
    }

    /// The device went away: no connection to it is left.
    pub fn gone(&self, peer: DeviceId) {
        let mut was = false;
        for ((_, id), p) in lock(&self.0.peers).iter_mut() {
            if *id == peer {
                was |= p.fetching.take().is_some();
            }
        }
        if was {
            self.changed();
        }
    }

    /// What `peer` has of the folder now.
    pub fn standing(&self, store: &SharedStore, pair_id: &str, peer: DeviceId) -> Standing {
        let s = store.lock();
        let fetching = |p: &Peer| p.fetching.is_some();
        if lock(&self.0.peers)
            .get(&(pair_id.to_owned(), peer))
            .is_some_and(fetching)
        {
            return Standing::Fetching;
        }
        match s.peer_has(pair_id, &peer.to_string()) {
            Ok(Some(has)) => match s.index_ends_at(pair_id, has) {
                Ok(true) => Standing::Has,
                Ok(false) => Standing::Behind,
                Err(_) => Standing::Unknown,
            },
            _ => Standing::Unknown,
        }
    }
}

/// One request for a part of a file, being answered.
pub(crate) struct Sends {
    runs: Weak<Shared>,
    key: (String, DeviceId),
}

impl Drop for Sends {
    fn drop(&mut self) {
        if let Some(runs) = self.runs.upgrade()
            && let Some(p) = lock(&runs.peers).get_mut(&self.key)
            && let Some((open, at)) = &mut p.fetching
        {
            (*open, *at) = (open.saturating_sub(1), Instant::now());
        }
    }
}

/// One run of a folder with its devices. The folder is syncing from the first file to fetch until this
/// is dropped, however the run ends.
pub struct DeviceRun {
    runs: DeviceRuns,
    pair_id: String,
    run: Arc<Run>,
    goes_on: bool,
}

impl DeviceRun {
    pub fn is_stopped(&self) -> bool {
        self.run.stop.is_cancelled()
    }

    /// `work`, or `None` once the run is stopped: what is under way of it is dropped then.
    pub async fn unless_stopped<T>(&self, work: impl Future<Output = T>) -> Option<T> {
        tokio::select! {
            biased;
            () = self.run.stop.cancelled() => None,
            done = work => Some(done),
        }
    }

    /// The next part comes at once as a run of its own: the folder goes on syncing until then, and the
    /// numbers go on from here. A stop that came at the very end is for that part too.
    pub fn goes_on(mut self) {
        self.goes_on = self.is_stopped() || lock(&self.run.tracker).is_some();
    }

    /// Tells which other device has the entries here with these sequence numbers.
    pub(crate) fn runs(&self) -> &DeviceRuns {
        &self.runs
    }

    /// These files are to be fetched: their names and sizes. One that is on the list already, because
    /// another device left before it was here, is not counted twice.
    pub(crate) fn expect(&self, files: &[(&str, u64)]) {
        if files.is_empty() {
            return;
        }
        let (mut new, mut bytes) = (0u64, 0u64);
        {
            let mut left = lock(&self.run.left);
            for (key, size) in files {
                if let Some(f) = left.get_mut(*key) {
                    bytes += size.saturating_sub(f.size);
                    f.size = f.size.max(*size);
                    continue;
                }
                new += 1;
                bytes += size;
                let (size, counted) = (*size, 0);
                left.insert((*key).to_owned(), Left { size, counted });
            }
        }
        let (tracker, begins) = {
            let mut t = lock(&self.run.tracker);
            let begins = t.is_none();
            let tracker = t.get_or_insert_with(|| {
                let f = lock(&self.runs.0.listener).clone().map(now_and_then);
                Arc::new(Tracker::new(&self.pair_id, "", f))
            });
            (tracker.clone(), begins)
        };
        tracker.update(|p| {
            p.phase = Phase::Transferring;
            p.total_actions += new;
            p.bytes_total += bytes;
        });
        if begins {
            self.runs.changed();
        }
    }

    fn tell(&self, f: impl FnOnce(&mut Progress)) {
        let tracker = lock(&self.run.tracker).clone();
        if let Some(t) = tracker {
            t.update(f);
        }
    }

    /// The file `key`, at `rel` here, is fetched now.
    pub(crate) fn fetches(&self, key: &str, rel: &str) {
        if lock(&self.run.left).contains_key(key) {
            self.tell(|p| p.current_file = Some(rel.to_owned()));
        }
    }

    /// `have` bytes of the file `key` are here.
    pub(crate) fn have(&self, key: &str, have: u64) {
        let more = {
            let mut left = lock(&self.run.left);
            let Some(f) = left.get_mut(key) else { return };
            let more = have.min(f.size).saturating_sub(f.counted);
            f.counted += more;
            more
        };
        if more > 0 {
            self.tell(|p| p.bytes_done += more);
        }
    }

    /// The file `key` is dealt with: it is here, or `refused` for good.
    pub(crate) fn done(&self, key: &str, refused: bool) {
        let file = lock(&self.run.left).remove(key);
        if let Some(f) = file {
            self.tell(|p| {
                p.done_actions += 1;
                p.bytes_done += f.size - f.counted;
                p.errors += u64::from(refused);
            });
        }
    }
}

impl Drop for DeviceRun {
    fn drop(&mut self) {
        if !self.goes_on {
            self.runs.end(&self.pair_id, &self.run);
            return;
        }
        *lock(&self.run.next_part) = Some(Instant::now() + NEXT_PART);
        // Not for good, should the next part not come (the folder was paused, say).
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let (runs, id, run) = (self.runs.clone(), self.pair_id.clone(), self.run.clone());
            rt.spawn(async move {
                tokio::time::sleep(NEXT_PART).await;
                runs.end(&id, &run);
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    fn heard() -> (DeviceRuns, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let runs = DeviceRuns::default();
        let (changes, events) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (c, e) = (changes.clone(), events.clone());
        runs.on_change(Arc::new(move || {
            c.fetch_add(1, SeqCst);
        }));
        runs.set_listener(Some(Arc::new(move |_| {
            e.fetch_add(1, SeqCst);
        })));
        (runs, changes, events)
    }

    #[tokio::test]
    async fn a_run_that_fetches_nothing_says_nothing() {
        let (runs, changes, events) = heard();
        let run = runs.begin("p", true);
        run.expect(&[]);
        run.have("a", 5);
        run.done("a", false);
        assert_eq!(None, runs.progress("p"));
        drop(run);
        assert_eq!((0, 0), (changes.load(SeqCst), events.load(SeqCst)));
    }

    #[tokio::test]
    async fn a_file_left_for_another_device_is_counted_once() {
        let (runs, changes, _) = heard();
        let run = runs.begin("p", true);
        run.expect(&[("a", 10), ("b", 20)]);
        run.have("a", 10);
        run.done("a", false);
        run.have("b", 15);
        // The device left; another one has b, and one more.
        run.expect(&[("b", 20), ("c", 5)]);
        run.have("b", 4);
        let of = |p: Progress| {
            (
                p.total_actions,
                p.done_actions,
                p.bytes_total,
                p.bytes_done,
                p.errors,
            )
        };
        assert_eq!((3, 1, 35, 25, 0), of(runs.progress("p").unwrap()));
        run.done("b", false);
        run.done("c", true);
        assert_eq!((3, 3, 35, 35, 1), of(runs.progress("p").unwrap()));
        drop(run);
        assert_eq!(None, runs.progress("p"));
        assert_eq!(2, changes.load(SeqCst), "it began and it ended");
    }

    #[tokio::test]
    async fn the_next_part_goes_on_with_the_numbers_and_a_stop_ends_them_at_once() {
        let (runs, _, events) = heard();
        let run = runs.begin("p", true);
        let names: Vec<String> = (0..1000).map(|i| format!("f{i}")).collect();
        let files: Vec<(&str, u64)> = names.iter().map(|k| (k.as_str(), 1)).collect();
        run.expect(&files);
        names.iter().for_each(|k| run.done(k, false));
        assert!(events.load(SeqCst) < 50, "told now and then");
        run.goes_on();
        assert_eq!(1000, runs.progress("p").unwrap().done_actions, "in between");
        let run = runs.begin("p", true);
        run.expect(&[("x", 1)]);
        assert_eq!(1001, runs.progress("p").unwrap().total_actions);
        runs.stop("p");
        assert!(run.is_stopped());
        assert_eq!(None, runs.progress("p"), "before the run has ended");
        run.goes_on();
        assert_eq!(None, runs.progress("p"));
        let run = runs.begin("p", true);
        assert!(!run.is_stopped());
        assert_eq!(None, runs.progress("p"), "a new run begins with nothing");
        // Stopped between two parts: the next one, which comes by itself, doesn't go on.
        run.expect(&[("y", 1)]);
        run.goes_on();
        runs.stop("p");
        assert_eq!(None, runs.progress("p"));
        assert!(runs.begin("p", false).is_stopped());
        assert!(!runs.begin("p", false).is_stopped(), "only that one");
    }
}
