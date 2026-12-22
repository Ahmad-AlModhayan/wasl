//! Explorer's "Always keep on this device" and "Free up space" only set a pin state on the file
//! (the PINNED / UNPINNED attributes); the provider is expected to act on it. A thread watches the
//! folder's attribute changes and hands each changed path to a worker, which pins and hydrates,
//! or unpins and dehydrates (see [`Shared::apply_pin_state`]). Acting is idempotent, so the
//! changes the worker itself causes settle after one round.
//!
//! Changes are recorded from the moment [`Watcher::start`] returns. A state set before that (Wasl
//! was not running), or not carried out (offline), is caught up with by the next sync of the
//! folder's tree.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::{Shared, cf};

pub struct Watcher {
    stop: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
    worker: Option<JoinHandle<()>>,
    tx: Option<mpsc::Sender<PathBuf>>,
    shared: Arc<Shared>,
    cancel: Option<cf::Cancel>,
}

impl Watcher {
    pub fn start(shared: Arc<Shared>) -> std::io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        shared.stopping.store(false, Ordering::Release);
        let (tx, rx) = mpsc::channel::<PathBuf>();
        let worker = {
            let shared = shared.clone();
            thread::Builder::new()
                .name("wasl-cf-pins".into())
                .spawn(move || {
                    while let Ok(first) = rx.recv() {
                        // Take everything queued, once each, in path order (folders first).
                        let mut batch: BTreeSet<PathBuf> = BTreeSet::from([first]);
                        batch.extend(rx.try_iter());
                        for p in batch {
                            if shared.stopping() {
                                return;
                            }
                            shared.apply_pin_state(&p);
                        }
                    }
                })?
        };
        // The reader opens the watch itself (Windows ends a thread's pending requests with the
        // thread) and says when changes are being recorded.
        let (ready, opened) = mpsc::sync_channel(1);
        let owner = shared.clone();
        let reader = {
            let (stop, tx) = (stop.clone(), tx.clone());
            thread::Builder::new()
                .name("wasl-cf-watch".into())
                .spawn(move || {
                    let mut changes = match cf::Changes::open(&shared.root) {
                        Ok(c) => c,
                        Err(e) => {
                            let _ = ready.send(Err(e));
                            return;
                        }
                    };
                    let _ = ready.send(Ok(changes.canceller()));
                    // After an error, changes may have been lost: look at everything.
                    let mut lost = false;
                    while !stop.load(Ordering::Acquire) {
                        match changes.wait() {
                            // Too many changes at once, or some lost: look at everything.
                            Ok((_, n)) if n == 0 || lost => {
                                let _ = tx.send(shared.root.clone());
                            }
                            Ok((buf, n)) => {
                                for rel in parse(&buf, n) {
                                    let _ = tx.send(shared.root.join(rel));
                                }
                            }
                            Err(e) => {
                                if stop.load(Ordering::Acquire) {
                                    break;
                                }
                                if !lost {
                                    shared.problem(format!("watching pin states: {e}"));
                                    let _ = tx.send(shared.root.clone());
                                }
                                thread::sleep(Duration::from_millis(200));
                                lost = true;
                                continue;
                            }
                        }
                        lost = false;
                    }
                })?
        };
        let mut me = Self {
            stop,
            reader: Some(reader),
            worker: Some(worker),
            tx: Some(tx),
            shared: owner,
            cancel: None,
        };
        let gone = || std::io::Error::other("the watching thread ended");
        me.cancel = Some(opened.recv().map_err(|_| gone())??);
        Ok(me)
    }

    /// Queues a path as if its attributes had changed (a placeholder created in a pinned folder).
    pub fn poke(&self, path: PathBuf) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(path);
        }
    }

    /// Stops both threads. A pin being fetched and those still queued are given up.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.shared.stopping.store(true, Ordering::Release);
        if let Some(reader) = self.reader.take() {
            // The reader sits in a wait for changes; cancel it until it notices.
            let deadline = Instant::now() + Duration::from_secs(5);
            while !reader.is_finished() && Instant::now() < deadline {
                if let Some(c) = &self.cancel {
                    c.cancel();
                }
                thread::sleep(Duration::from_millis(5));
            }
            if reader.is_finished() {
                let _ = reader.join();
            }
        }
        self.tx = None;
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The relative paths in a buffer of FILE_NOTIFY_INFORMATION records.
fn parse(buf: &[u32], len: usize) -> Vec<PathBuf> {
    let bytes: Vec<u8> = buf.iter().flat_map(|w| w.to_ne_bytes()).take(len).collect();
    let u32_at = |o: usize| {
        bytes
            .get(o..o + 4)
            .map(|b| u32::from_ne_bytes(b.try_into().expect("4")) as usize)
    };
    let mut out = Vec::new();
    let mut at = 0usize;
    while let (Some(next), Some(name_len)) = (u32_at(at), u32_at(at + 8)) {
        if let Some(name) = bytes.get(at + 12..at + 12 + name_len) {
            let units: Vec<u16> = name
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_ne_bytes([c[0], c[1]]))
                .collect();
            out.push(PathBuf::from(String::from_utf16_lossy(&units)));
        }
        if next == 0 {
            break;
        }
        at += next;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A change made as soon as the watch is open is seen, however late the reader gets to it.
    #[test]
    fn a_change_made_before_the_first_wait_is_seen() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("a.txt");
        std::fs::write(&file, b"x").unwrap();
        let (tx, rx) = mpsc::channel();
        let (ready, opened) = mpsc::channel();
        let dir = tmp.path().to_path_buf();
        let reader = thread::spawn(move || {
            let mut changes = cf::Changes::open(&dir).unwrap();
            let mut p = std::fs::metadata(&file).unwrap().permissions();
            p.set_readonly(true);
            std::fs::set_permissions(&file, p).unwrap();
            ready.send(changes.canceller()).unwrap();
            let (buf, n) = changes.wait().unwrap();
            tx.send(parse(&buf, n)).unwrap();
            // Nothing more changes: waits until cancelled.
            changes.wait().map(|(_, n)| n)
        });
        let cancel = opened.recv().unwrap();
        let seen = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the change was lost");
        assert_eq!(vec![PathBuf::from("a.txt")], seen);
        while !reader.is_finished() {
            cancel.cancel();
            thread::sleep(Duration::from_millis(5));
        }
        assert!(reader.join().unwrap().is_err(), "a cancelled wait is an error");
    }

    #[test]
    fn parses_notify_records() {
        let mut bytes = Vec::new();
        for (i, name) in ["a.txt", r"dir\b.bin"].iter().enumerate() {
            let units: Vec<u16> = name.encode_utf16().collect();
            let rec_len = (12 + units.len() * 2).div_ceil(4) * 4;
            let next = if i == 0 { rec_len as u32 } else { 0 };
            bytes.extend_from_slice(&next.to_ne_bytes());
            bytes.extend_from_slice(&3u32.to_ne_bytes());
            bytes.extend_from_slice(&((units.len() * 2) as u32).to_ne_bytes());
            for u in &units {
                bytes.extend_from_slice(&u.to_ne_bytes());
            }
            bytes.resize(bytes.len().div_ceil(4) * 4, 0);
        }
        let words: Vec<u32> = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_ne_bytes(*c))
            .collect();
        assert_eq!(
            vec![PathBuf::from("a.txt"), PathBuf::from(r"dir\b.bin")],
            parse(&words, bytes.len())
        );
    }
}
