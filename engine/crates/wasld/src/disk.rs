//! Free space on the drive holding a folder, for the desktop's sidebar (#91). The system calls
//! go through safe wrappers: `nix`'s statvfs, and `wasl-vfs-windows` (the one crate where Win32
//! calls are allowed) on Windows.
//!
//! A drive can take very long to answer, or never (a network mount whose server is gone), and
//! status is asked for all the time. So status never waits on it: [`FreeSpace`] keeps the last
//! answer for each volume and asks again on a thread of its own.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How old an answer may be before the volume is asked again.
const MAX_AGE: Duration = Duration::from_secs(30);
/// How long a question may take before the last answer is no longer shown.
const TIMEOUT: Duration = Duration::from_secs(10);
/// How long status waits for a question it has just put, so a healthy drive's answer is never an
/// old one. A drive slower than this is waited for once per question.
const WAIT: Duration = Duration::from_millis(200);

/// What a question to the system found: which volume holds the folder, and its free bytes.
type Answer = Option<(String, u64)>;
type Probe = Arc<dyn Fn(&str) -> Answer + Send + Sync>;

/// The last known free space of each volume holding a pair's folder.
pub struct FreeSpace {
    probe: Mutex<Probe>,
    max_age: Duration,
    timeout: Duration,
    wait: Duration,
    state: Arc<(Mutex<State>, Condvar)>,
}

#[derive(Default)]
struct State {
    /// The volume each folder was found on.
    volume_of: HashMap<String, String>,
    /// By volume; by folder until its volume is known.
    volumes: HashMap<String, Volume>,
}

#[derive(Default)]
struct Volume {
    free: Option<u64>,
    answered: Option<Instant>,
    /// Since when a question has been waiting for its answer. One at a time, so a drive that
    /// never answers holds one thread, not one per status.
    asking: Option<Instant>,
}

fn locked(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|p| p.into_inner())
}

impl Default for FreeSpace {
    fn default() -> FreeSpace {
        FreeSpace::with(Arc::new(ask), MAX_AGE, TIMEOUT, WAIT)
    }
}

impl FreeSpace {
    fn with(probe: Probe, max_age: Duration, timeout: Duration, wait: Duration) -> FreeSpace {
        FreeSpace {
            probe: Mutex::new(probe),
            max_age,
            timeout,
            wait,
            state: Arc::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn answer_with(&self, probe: impl Fn(&str) -> Answer + Send + Sync + 'static) {
        *self.probe.lock().unwrap_or_else(|p| p.into_inner()) = Arc::new(probe);
    }

    /// Free bytes this user may write on the drive holding `folder`, as last answered. None
    /// while it isn't known: not answered yet, taking too long, or the system can't tell.
    pub fn get(&self, folder: &str) -> Option<u64> {
        let (lock, answered) = &*self.state;
        let mut state = locked(lock);
        let key = state
            .volume_of
            .get(folder)
            .map_or(folder, String::as_str)
            .to_owned();
        let volume = state.volumes.entry(key.clone()).or_default();
        if volume.asking.is_none() && volume.answered.is_none_or(|at| at.elapsed() >= self.max_age) {
            volume.asking = Some(Instant::now());
            self.ask_apart(key.clone(), folder.to_owned());
            state = answered
                .wait_timeout_while(state, self.wait, |s| {
                    s.volumes.get(&key).is_some_and(|v| v.asking.is_some())
                })
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
        let key = state.volume_of.get(folder).map_or(folder, String::as_str);
        let volume = state.volumes.get(key)?;
        if let Some(since) = volume.asking {
            // Overdue, or the last answer is from long ago: not knowing beats showing it.
            let stale = self.max_age + self.timeout;
            if since.elapsed() >= self.timeout || volume.answered.is_some_and(|at| at.elapsed() >= stale) {
                return None;
            }
        }
        volume.free
    }

    fn ask_apart(&self, key: String, folder: String) {
        let probe = self.probe.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let state = self.state.clone();
        std::thread::spawn(move || {
            let answer = probe(&folder);
            let (lock, answered) = &*state;
            let mut state = locked(lock);
            let now = Some(Instant::now());
            if let Some(asked) = state.volumes.get_mut(&key) {
                asked.asking = None;
            }
            match answer {
                Some((volume, free)) => {
                    // The folder's first question was kept under the folder itself.
                    if key == folder && key != volume {
                        state.volumes.remove(&key);
                    }
                    let found = state.volumes.entry(volume.clone()).or_default();
                    found.free = Some(free);
                    found.answered = now;
                    state.volume_of.insert(folder, volume);
                }
                None if key == folder => {
                    if let Some(asked) = state.volumes.get_mut(&key) {
                        asked.free = None;
                        asked.answered = now;
                    }
                }
                // This folder can't be told any more: asked about on its own from now on, and
                // the volume's other folders keep their answer.
                None => {
                    state.volume_of.remove(&folder);
                }
            }
            answered.notify_all();
        });
    }
}

/// Asks the system about the drive holding `folder`, or the drive of its nearest existing parent
/// while the folder isn't there yet. None when it can't be told: no folder on this computer by a
/// full path, or the system refused to say. May block for as long as the drive does.
fn ask(folder: &str) -> Answer {
    let path = Path::new(folder);
    if !path.is_absolute() {
        return None;
    }
    let existing = path.ancestors().find(|p| p.exists())?;
    Some((volume(existing)?, available(existing)?))
}

#[cfg(unix)]
fn volume(path: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    Some(format!("dev {}", std::fs::metadata(path).ok()?.dev()))
}

#[cfg(windows)]
fn volume(path: &Path) -> Option<String> {
    let root = wasl_vfs_windows::volume::root(path).ok()?;
    Some(root.to_string_lossy().to_lowercase())
}

#[cfg(not(any(unix, windows)))]
fn volume(_path: &Path) -> Option<String> {
    None
}

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)] // the field types differ by OS
fn available(path: &Path) -> Option<u64> {
    let st = nix::sys::statvfs::statvfs(path).ok()?;
    (st.blocks_available() as u64).checked_mul(st.fragment_size() as u64)
}

#[cfg(windows)]
fn available(path: &Path) -> Option<u64> {
    wasl_vfs_windows::volume::free_bytes(path).ok()
}

#[cfg(not(any(unix, windows)))]
fn available(_path: &Path) -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;

    const SHORT: Duration = Duration::from_millis(20);
    const LONG: Duration = Duration::from_secs(60);

    /// A drive that answers only when told to: each question waits for one send.
    fn held(volume: &'static str, free: u64) -> (Probe, mpsc::Sender<()>, Arc<AtomicUsize>) {
        let (go, wait) = mpsc::channel::<()>();
        let wait = Mutex::new(wait);
        let asked = Arc::new(AtomicUsize::new(0));
        let count = asked.clone();
        let probe: Probe = Arc::new(move |_: &str| {
            count.fetch_add(1, Ordering::SeqCst);
            wait.lock().unwrap().recv().ok()?;
            Some((volume.to_owned(), free))
        });
        (probe, go, asked)
    }

    fn until(what: impl Fn() -> bool) {
        let deadline = Instant::now() + LONG;
        while !what() {
            assert!(Instant::now() < deadline, "not within a minute");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_slow_drive_is_not_waited_for_and_shows_once_it_answers() {
        let (probe, go, asked) = held("v", 7);
        let free = FreeSpace::with(probe, LONG, LONG, SHORT);
        let before = Instant::now();
        assert_eq!(None, free.get("/sync"));
        assert_eq!(None, free.get("/sync"));
        assert!(before.elapsed() < LONG, "status went on without the answer");
        until(|| asked.load(Ordering::SeqCst) == 1);
        go.send(()).unwrap();
        until(|| free.get("/sync") == Some(7));
        assert_eq!(
            1,
            asked.load(Ordering::SeqCst),
            "one question, and its answer kept"
        );
    }

    #[test]
    fn a_drive_that_stops_answering_is_no_longer_shown_and_is_asked_only_once() {
        let (probe, go, asked) = held("v", 7);
        go.send(()).unwrap();
        // Every answer is old at once, and a question is overdue after 3 s.
        let free = FreeSpace::with(probe, Duration::ZERO, Duration::from_secs(3), SHORT);
        until(|| free.get("/sync") == Some(7));
        assert_eq!(
            Some(7),
            free.get("/sync"),
            "the last answer while it is asked again"
        );
        until(|| free.get("/sync").is_none());
        for _ in 0..5 {
            assert_eq!(None, free.get("/sync"));
        }
        assert_eq!(2, asked.load(Ordering::SeqCst));
        go.send(()).unwrap();
        until(|| free.get("/sync") == Some(7));
    }

    #[test]
    fn an_old_answer_is_asked_again_before_it_is_shown() {
        let free_now = Arc::new(AtomicUsize::new(0));
        let read = free_now.clone();
        let probe: Probe =
            Arc::new(move |_: &str| Some(("v".to_owned(), read.load(Ordering::SeqCst) as u64)));
        let free = FreeSpace::with(probe, Duration::ZERO, LONG, LONG);
        assert_eq!(Some(0), free.get("/sync"));
        // The drive has room again: a healthy one says so at once, not at the call after.
        free_now.store(7, Ordering::SeqCst);
        assert_eq!(Some(7), free.get("/sync"));
    }

    #[test]
    fn an_answer_from_long_ago_is_not_shown_while_the_drive_is_slow() {
        let (probe, go, _) = held("v", 7);
        go.send(()).unwrap();
        let free = FreeSpace::with(probe, Duration::ZERO, Duration::from_secs(2), SHORT);
        until(|| free.get("/sync") == Some(7));
        // Nobody asks for a while; then the drive takes its time to say again.
        std::thread::sleep(Duration::from_millis(2100));
        assert_eq!(None, free.get("/sync"));
    }

    #[test]
    fn folders_of_one_volume_share_its_answer() {
        let asked = Arc::new(AtomicUsize::new(0));
        let count = asked.clone();
        let probe: Probe = Arc::new(move |_: &str| {
            count.fetch_add(1, Ordering::SeqCst);
            Some(("v".to_owned(), 7))
        });
        let free = FreeSpace::with(probe, Duration::from_millis(300), LONG, LONG);
        assert_eq!(Some(7), free.get("/a"));
        assert_eq!(Some(7), free.get("/b"), "its volume is learnt by asking once");
        assert_eq!(2, asked.load(Ordering::SeqCst));
        std::thread::sleep(Duration::from_millis(350));
        free.get("/a");
        free.get("/b");
        until(|| asked.load(Ordering::SeqCst) == 3);
        std::thread::sleep(SHORT);
        assert_eq!(3, asked.load(Ordering::SeqCst), "asked once for the volume");
    }

    #[test]
    fn a_folder_on_this_computer_has_free_space() {
        let dir = tempfile::tempdir().unwrap();
        let free = FreeSpace::default();
        let folder = dir.path().to_str().unwrap().to_owned();
        until(|| free.get(&folder).is_some_and(|b| b > 0));
    }

    #[test]
    fn a_folder_not_made_yet_reads_its_parents_drive() {
        let dir = tempfile::tempdir().unwrap();
        let later = dir.path().join("not-yet").join("deeper");
        assert!(ask(later.to_str().unwrap()).is_some_and(|(_, b)| b > 0));
    }

    #[test]
    fn a_picked_folder_uri_has_no_answer() {
        assert_eq!(
            None,
            ask("content://com.android.externalstorage/tree/primary%3ASync")
        );
        assert_eq!(None, ask(""));
    }
}
