//! Three devices, any order of edits, deletions of files and of whole folders, scans and pulls,
//! then quiet: every device ends with the same files and folders, nothing waits, and no text goes
//! that nobody replaced or deleted. Then one deletes a folder, and it is gone everywhere. `SEEDS` and `FROM` choose the runs.

use super::*;
use std::collections::BTreeSet;
use std::time::{Duration, UNIX_EPOCH};

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        ((self.0 >> 11) % n as u64) as usize
    }
}

/// What a person may do between two syncs, besides editing files.
#[derive(Clone, Copy, PartialEq)]
enum With {
    Deletions,
    Folders,
    /// A folder deleted and a file made under its name, and the other way round.
    Swaps,
    /// Swaps, and pulls that are stopped anywhere, as when the process dies.
    Stops,
    /// Stops, and files and folders renamed, by case only or to another name.
    Renames,
    /// Swaps, and rules that leave files out here for a while.
    Rules,
}

fn same(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// The files, without what a stopped transfer left.
fn files(d: &Device) -> BTreeMap<String, String> {
    d.files()
        .into_iter()
        .filter(|(k, _)| !k.contains(".wasl-part"))
        .map(|(k, t)| (k, String::from_utf8(t).unwrap()))
        .collect()
}

fn texts(d: &Device) -> BTreeSet<String> {
    files(d).into_values().collect()
}

/// Every file with its text and every folder.
pub(super) fn everything(d: &Device) -> BTreeMap<String, String> {
    fn dirs(root: &Path, at: &Path, out: &mut BTreeMap<String, String>) {
        for e in std::fs::read_dir(at).unwrap().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if e.path().is_dir() && !name.starts_with(".wasl") && !name.ends_with(".wasl-part") {
                let rel = e
                    .path()
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.insert(format!("{rel}/"), String::new());
                dirs(root, &e.path(), out);
            }
        }
    }
    let mut out = files(d);
    dirs(&d.root, &d.root, &mut out);
    out
}

struct Run {
    d: [Device; 3],
    /// Texts a person replaced or deleted.
    dead: BTreeSet<String>,
    written: BTreeSet<String>,
    log: Vec<String>,
    /// A renamed text goes from its old name on one device before that device hears of the new one:
    /// it only has to be on some device then.
    renames: bool,
    /// The pull that runs may be stopped.
    stopping: bool,
}

impl Run {
    async fn pull(&mut self, i: usize, j: usize) -> Result<PullReport, String> {
        self.d[j].sync.scan().await.unwrap();
        let before = texts(&self.d[i]);
        self.d[i].sync.scan().await.unwrap();
        let link = self.d[i].link_to(&self.d[j]);
        let mut stopped = false;
        let rep = match self.d[i].sync.pull(&link).await {
            Ok(rep) => rep,
            Err(e) if self.stopping => {
                self.log.push(format!("{i} pulls {j}: {e}"));
                stopped = true;
                PullReport::default()
            }
            Err(e) => return Err(format!("{i} pulls {j}: {e}")),
        };
        self.log.push(format!(
            "{i} pulls {j}: taken {} deleted {} conflicts {} deferred {} clashes {:?}",
            rep.taken, rep.deleted, rep.conflicts, rep.deferred, rep.clashes
        ));
        let mut after = texts(&self.d[i]);
        if self.renames {
            after.extend(self.d.iter().flat_map(texts));
        }
        if stopped {
            // A stop can come between a text's old place and the copy that keeps it: until the next
            // pull it is in the bin. That it comes back is checked at the end.
            let bin = std::fs::read_dir(self.d[i].root.with_file_name("bin")).unwrap();
            let bin = bin.flatten().filter(|e| e.path().is_file());
            after.extend(bin.map(|e| std::fs::read_to_string(e.path()).unwrap()));
        }
        match before
            .iter()
            .find(|t| !after.contains(*t) && !self.dead.contains(*t))
        {
            Some(t) => Err(format!("took away {t}")),
            None => Ok(rep),
        }
    }

    /// A pull that is stopped at its `at`th point, if it gets there; a real stop in the middle of a
    /// transfer also leaves its folder of chunks.
    async fn stopped_pull(&mut self, i: usize, j: usize, at: usize, chunks: bool) -> Result<(), String> {
        self.d[i].restart(Some(FaultPlan::stop_at(at)));
        self.stopping = true;
        let pulled = self.pull(i, j).await;
        self.stopping = false;
        self.d[i].restart(None);
        if chunks && self.d[i].root.join("d/e").is_dir() {
            self.d[i].write("d/e/f.txt.wasl-part.1.wasl-part/00", b"a chunk");
            self.log.push(format!("{i} has chunks left in d/e"));
        }
        pulled.map(drop)
    }

    fn remove(&mut self, i: usize, rel: &str) {
        let under = format!("{rel}/");
        let gone = files(&self.d[i])
            .into_iter()
            .filter(|(k, _)| same(k, rel) || k.to_lowercase().starts_with(&under.to_lowercase()));
        self.dead.extend(gone.map(|(_, t)| t));
        let p = self.d[i].root.join(rel);
        if p.is_dir() {
            std::fs::remove_dir_all(p).unwrap();
        } else if p.exists() {
            std::fs::remove_file(p).unwrap();
        } else {
            return;
        }
        self.log.push(format!("{i} deletes {rel}"));
    }

    /// Renames what is at `from`, unless something else has the name `to`.
    fn rename(&mut self, i: usize, from: &str, to: &str) {
        let (f, t) = (self.d[i].root.join(from), self.d[i].root.join(to));
        // Two spellings are one item only where the disk folds case.
        let real = |p: &Path| std::fs::canonicalize(p).ok();
        if f.exists() && t.parent().is_some_and(Path::is_dir) && (!t.exists() || real(&f) == real(&t)) {
            std::fs::rename(f, t).unwrap();
            self.log.push(format!("{i} renames {from} to {to}"));
        }
    }

    /// A person settles the names the devices report: every device spells them in lower case, and gives
    /// a second item of that name another one.
    fn settle_names(&mut self, clashes: &[String]) {
        for i in 0..3 {
            for name in clashes {
                let own = name.rfind('/').map_or(0, |at| at + 1);
                let lower = format!("{}{}", &name[..own], name[own..].to_lowercase());
                self.rename(i, name, &lower);
                let all = everything(&self.d[i]);
                let still = all.contains_key(name) || all.contains_key(&format!("{name}/"));
                if still && *name != lower {
                    self.rename(i, name, &format!("{lower}-{i}"));
                }
            }
        }
    }

    fn write(&mut self, i: usize, rel: &str, text: String, at: u64) {
        let p = self.d[i].root.join(rel);
        if p.is_dir() || p.ancestors().skip(1).any(Path::is_file) {
            return;
        }
        if let Ok(old) = std::fs::read_to_string(&p) {
            self.dead.insert(old);
        }
        self.d[i].write(rel, text.as_bytes());
        let f = std::fs::File::options().write(true).open(&p).unwrap();
        f.set_modified(UNIX_EPOCH + Duration::from_secs(at)).unwrap();
        self.log.push(format!("{i} writes {rel} = {text} at {at}"));
        self.written.insert(text);
    }

    async fn go(&mut self, r: &mut Rng, with: With) -> Result<(), String> {
        let paths = ["x.txt", "d/a.txt", "d/b.txt", "d/e/f.txt"];
        let mut t = 1_700_000_000u64;
        for step in 0..14 + r.below(36) {
            let (i, rel) = (r.below(3), paths[r.below(paths.len())]);
            match r.below(14) {
                0..=3 => {
                    // Times go up, now and then back.
                    t += 10;
                    let at = if r.below(4) == 0 { t - 5000 } else { t };
                    let text = format!("s{step}-{}", "x".repeat(r.below(9)));
                    self.write(i, rel, text, at);
                }
                4 | 5 => self.remove(i, rel),
                6 if with != With::Deletions => self.remove(i, ["d", "d/e"][r.below(2)]),
                7 if !matches!(with, With::Deletions | With::Folders) => {
                    let rel = ["d", "d/e"][r.below(2)];
                    if self.d[i].root.join(rel).is_file() == (r.below(2) == 0) {
                        self.remove(i, rel);
                        t += 10;
                        self.write(i, rel, format!("s{step}-swapped"), t);
                    }
                }
                8 | 9 => {
                    self.d[i].sync.scan().await.unwrap();
                    self.log.push(format!("{i} scans"));
                }
                10 | 11 if with == With::Renames => {
                    let (from, to) = [
                        ("d", "D"),
                        ("D", "d"),
                        ("d/e", "d/E"),
                        ("d/a.txt", "d/A.txt"),
                        ("d", "q"),
                        ("q", "d"),
                        ("d/e", "e"),
                        ("d/a.txt", "d/e/a.txt"),
                    ][r.below(8)];
                    self.rename(i, from, to);
                }
                10 if with == With::Rules => {
                    let rules: &[&str] = [&["b.txt"][..], &["f.txt"], &[]][r.below(3)];
                    set_rules(&mut self.d[i], rules);
                    self.log.push(format!("{i} leaves out {rules:?}"));
                }
                n => {
                    let j = (i + 1 + r.below(2)) % 3;
                    if matches!(with, With::Stops | With::Renames) && n < 13 {
                        let (at, chunks) = (r.below(12), r.below(3) == 0);
                        self.stopped_pull(i, j, at, chunks).await?;
                    } else {
                        self.pull(i, j).await?;
                    }
                }
            }
        }
        if with == With::Rules {
            for d in &mut self.d {
                set_rules(d, &[]);
            }
        }
        self.quiet().await?;
        let kept = texts(&self.d[0]);
        if let Some(t) = self
            .written
            .iter()
            .find(|t| !kept.contains(*t) && !self.dead.contains(*t))
        {
            return Err(format!("lost {t}"));
        }
        let one = r.below(3);
        self.remove(one, "d");
        self.quiet().await?;
        match self.d[0].root.join("d").exists() {
            true => Err("the deleted folder is back".into()),
            false => Ok(()),
        }
    }

    /// Everyone pulls from everyone until there is nothing to do: all have the same then.
    async fn quiet(&mut self) -> Result<(), String> {
        self.log.push("quiet from here".into());
        for round in 1.. {
            let mut busy = false;
            let mut clashes = Vec::new();
            for (i, j) in [(0, 1), (0, 2), (1, 0), (1, 2), (2, 0), (2, 1)] {
                let p = self.pull(i, j).await?;
                busy |= p.taken + p.adopted + p.deferred + p.conflicts + p.deleted + p.rejected > 0;
                clashes.extend(p.clashes);
            }
            // One name settled can bring up the next: a folder's, and then one inside it.
            if round >= 5 && round % 3 == 2 {
                self.settle_names(&clashes);
            }
            if !busy {
                break;
            }
            if round == 18 {
                return Err("never settles".into());
            }
        }
        let all: Vec<_> = self.d.iter().map(everything).collect();
        if all[0] != all[1] || all[1] != all[2] {
            return Err(format!("disagree: {all:?}"));
        }
        Ok(())
    }
}

async fn random_runs(with: With) {
    let number = |name: &str, or: u64| {
        std::env::var(name)
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(or)
    };
    let (seeds, from) = (number("SEEDS", 40), number("FROM", 1));
    let mut bad: Vec<(usize, String, String)> = Vec::new();
    for seed in from..from + seeds {
        let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let mut run = Run {
            d: [Device::new(1), Device::new(2), Device::new(3)],
            dead: BTreeSet::new(),
            written: BTreeSet::new(),
            log: Vec::new(),
            renames: with == With::Renames,
            stopping: false,
        };
        if let Err(e) = run.go(&mut r, with).await {
            run.log.truncate(60);
            bad.push((run.log.len(), format!("seed {seed} {e}"), run.log.join("\n")));
        }
    }
    bad.sort();
    let names: Vec<&str> = bad.iter().map(|b| b.1.split(':').next().unwrap()).collect();
    println!("{} of {seeds} went wrong", bad.len());
    assert!(bad.is_empty(), "{names:?}\nshortest: {}\n{}", bad[0].1, bad[0].2);
}

#[tokio::test(flavor = "multi_thread")]
async fn random_runs_with_deletions_settle() {
    random_runs(With::Deletions).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn random_runs_with_folder_deletions_settle() {
    random_runs(With::Folders).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn random_runs_with_files_and_folders_swapped_settle() {
    random_runs(With::Swaps).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn random_runs_with_stopped_pulls_settle() {
    random_runs(With::Stops).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn random_runs_with_changing_rules_settle() {
    random_runs(With::Rules).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn random_runs_with_renames_settle() {
    random_runs(With::Renames).await;
}
