//! What Drive's listing lacks is asked about before it is deleted here: a listing can leave out a
//! file that is there, one uploaded seconds ago for instance.

use crate::error::{EngineError, Result};
use crate::executor::Executor;
use crate::remote::Whereabouts;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use wasl_core::{Action, BaselineEntry, RemoteEntry, SyncPlan};

/// How many questions are open at once. They are small, and Drive allows far more in a minute.
const ASKED_AT_ONCE: usize = 16;

/// One question to Drive.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct Asked {
    /// The item: the topmost folder missing with a deletion, or the file itself.
    id: String,
    /// The one folder it is asked about, by its id. The item was in several folders of the pair and
    /// is still listed in another, so being somewhere in the pair says nothing. `None`: anywhere in
    /// the pair.
    folder: Option<String>,
}

/// The deletions here that a listing's gaps caused, and what is needed to check them.
#[derive(Default)]
pub(crate) struct Missing {
    /// Key of a deletion → what to ask before it.
    ask: HashMap<String, Asked>,
    /// Ids of everything listed, what the rules leave out too, with in how many places, and of the
    /// pair's own folder.
    listed: HashMap<String, usize>,
    /// Ids of the items Drive lists in more than one place of the pair, and whether this plan leaves
    /// them in one of those.
    several: HashMap<String, bool>,
    /// Keys of those folders this plan deletes on Drive.
    leaving: HashSet<String>,
}

/// What Drive said about one missing item.
pub(crate) enum Answer {
    /// In the bin, gone, or no longer in the synced folder. Also when this remote cannot tell.
    Gone,
    /// Still in the synced folder.
    Still,
    /// It couldn't be asked. The error is reported once, however much the item holds.
    Failed(Option<EngineError>),
}

impl Missing {
    /// `at` is Drive's item at each key the plan was made from, `listed` the ids Drive listed, and
    /// `root` the id the pair's own folder was listed by.
    pub(crate) fn new(
        plan: &SyncPlan,
        baseline: &BTreeMap<String, BaselineEntry>,
        at: &BTreeMap<String, RemoteEntry>,
        listed: HashMap<String, usize>,
        root: &str,
    ) -> Missing {
        // Synced in more than one place of the pair, and still listed in one of them.
        let mut places: HashMap<&str, usize> = HashMap::new();
        for id in baseline.values().filter_map(|b| b.remote_id.as_deref()) {
            *places.entry(id).or_default() += 1;
        }
        let elsewhere: HashSet<&str> = baseline
            .iter()
            .filter_map(|(k, b)| Some((k, b.remote_id.as_deref()?)))
            .filter(|(_, id)| places[id] > 1)
            .filter(|(k, id)| at.get(*k).is_some_and(|r| r.id == *id))
            .map(|(_, id)| id)
            .collect();
        // Where each of those is listed, by the folder's id: a renamed folder is the same one.
        let there: HashSet<(&str, &str)> = at
            .values()
            .filter(|r| elsewhere.contains(r.id.as_str()))
            .filter_map(|r| Some((r.id.as_str(), r.parent_id.as_deref()?)))
            .collect();
        let missing = |k: &str| {
            let id = baseline.get(k)?.remote_id.as_ref()?;
            if at.contains_key(k) {
                return None;
            }
            let folder = if !listed.contains_key(id) {
                None
            } else if elsewhere.contains(id.as_str()) {
                let folder = match k.rsplit_once('/') {
                    Some((dir, _)) => baseline.get(dir)?.remote_id.as_deref()?,
                    None => root,
                };
                // Listed in that very folder, it is there under another name, and this one is gone.
                if there.contains(&(id.as_str(), folder)) {
                    return None;
                }
                Some(folder.to_owned())
            } else {
                return None;
            };
            Some(Asked {
                id: id.clone(),
                folder,
            })
        };
        let ask = plan
            .actions
            .iter()
            .filter(|a| matches!(a, Action::DeleteLocal { .. }))
            .filter_map(|a| {
                let key = a.key();
                let above = key.match_indices('/').find_map(|(i, _)| missing(&key[..i]));
                Some((key.to_owned(), above.or_else(|| missing(key))?))
            })
            .collect();
        let mut deleted: HashMap<&str, usize> = HashMap::new();
        for a in &plan.actions {
            if let Action::DeleteRemote { remote_id, .. } = a {
                *deleted.entry(remote_id).or_default() += 1;
            }
        }
        // For each item in several places, whether this plan leaves it in one.
        let several: HashMap<String, bool> = listed
            .iter()
            .filter(|(_, places)| **places > 1)
            .map(|(id, places)| {
                (
                    id.clone(),
                    *places > deleted.get(id.as_str()).copied().unwrap_or(0),
                )
            })
            .collect();
        let leaving = plan
            .actions
            .iter()
            .filter_map(|a| match a {
                Action::DeleteRemote {
                    key,
                    remote_id,
                    is_dir: true,
                    ..
                } if several.contains_key(remote_id) => Some(key.clone()),
                _ => None,
            })
            .collect();
        Missing {
            ask,
            listed,
            several,
            leaving,
        }
    }

    /// Whether Drive lists the item in more than one place of the pair.
    pub(crate) fn in_several(&self, id: &str) -> bool {
        self.several.contains_key(id)
    }

    /// Whether one of those places stays after this plan: then the item must not go to Drive's bin,
    /// which would take it from there too.
    pub(crate) fn stays_elsewhere(&self, id: &str) -> bool {
        self.several.get(id).copied().unwrap_or(false)
    }

    /// Whether `key` is in a folder this plan takes out of one place while it stays in another: what
    /// is inside stays in it.
    pub(crate) fn goes_with_folder(&self, key: &str) -> bool {
        key.match_indices('/')
            .any(|(i, _)| self.leaving.contains(&key[..i]))
    }

    /// What to ask before `key` is deleted here.
    pub(crate) fn asked_for(&self, key: &str) -> Option<&Asked> {
        self.ask.get(key)
    }
}

impl Executor {
    /// Asks Drive about every missing item, several at once. After a stop, or once Drive can't be
    /// reached, the rest have no answer: asking on would wait and fail for each of them.
    pub(crate) async fn ask_about_missing(self: &Arc<Self>) -> HashMap<Asked, Answer> {
        let mut answers = HashMap::new();
        let ids: HashSet<Asked> = self.missing.ask.values().cloned().collect();
        if ids.is_empty() {
            return answers;
        }
        let root = self.remote_id("").unwrap_or_default();
        // My Drive can be named by its alias, while its items name it by its id.
        let real_root = match self.remote.real_id(&root).await {
            Ok(id) => id,
            Err(e) => {
                let mut failed = Some(EngineError::from(e));
                answers.extend(ids.into_iter().map(|id| (id, Answer::Failed(failed.take()))));
                return answers;
            }
        };
        let folders: Arc<Mutex<HashMap<String, bool>>> = Arc::new(Mutex::new(
            [root.clone(), real_root.clone()]
                .into_iter()
                .map(|id| (id, true))
                .collect(),
        ));
        let mut ids = ids.into_iter();
        let mut open = tokio::task::JoinSet::new();
        loop {
            while open.len() < ASKED_AT_ONCE
                && let Some(id) = ids.next()
            {
                let me = self.clone();
                let folders = folders.clone();
                let one = id
                    .folder
                    .clone()
                    .map(|f| if f == root { real_root.clone() } else { f });
                open.spawn(async move {
                    let asked = async {
                        match one {
                            Some(folder) => me.still_in(&id.id, &folder).await,
                            None => me.still_in_folder(&id.id, &folders).await,
                        }
                    };
                    let answer = tokio::select! {
                        r = asked => r,
                        _ = me.cancel.cancelled() => Err(EngineError::Cancelled),
                    };
                    (id, answer)
                });
            }
            let Some(done) = open.join_next().await else { break };
            let Ok((id, answer)) = done else { continue };
            let over = answer
                .as_ref()
                .is_err_and(|e| e.is_fatal() || e.kind().transient() || matches!(e, EngineError::Cancelled));
            let answer = match answer {
                Ok(true) => Answer::Still,
                Ok(false) => Answer::Gone,
                Err(e) => Answer::Failed(Some(e)),
            };
            answers.insert(id, answer);
            // The run moves on, though no file did: thousands of answers can take a while.
            self.tracker.update(|_| {});
            if over {
                break;
            }
        }
        answers
    }

    /// Whether Drive still has the item directly in this one folder.
    async fn still_in(&self, id: &str, folder: &str) -> Result<bool> {
        Ok(match self.remote.whereabouts(id).await? {
            Whereabouts::In(folders) => folders.iter().any(|f| f == folder),
            _ => false,
        })
    }

    /// Whether Drive still has the item, outside its bin and somewhere in the synced folder: an item
    /// in several folders is when one of them is. `folders` holds what is known of the folders met on
    /// the way up.
    async fn still_in_folder(&self, id: &str, folders: &Mutex<HashMap<String, bool>>) -> Result<bool> {
        // Each folder met, once, with the place in this list of the one that is in it.
        let mut met: Vec<(String, Option<usize>)> = Vec::new();
        let mut at: (String, Option<usize>) = (id.to_owned(), None);
        let mut next = 0;
        loop {
            let above = match self.remote.whereabouts(&at.0).await? {
                Whereabouts::In(above) => above,
                _ => Vec::new(),
            };
            for folder in above {
                let known = self.lock(folders).get(&folder).copied();
                match known.or_else(|| self.missing.listed.contains_key(&folder).then_some(true)) {
                    Some(true) => {
                        let mut below = at.1;
                        while let Some(i) = below {
                            let (folder, from) = met[i].clone();
                            self.lock(folders).insert(folder, true);
                            below = from;
                        }
                        return Ok(true);
                    }
                    Some(false) => {}
                    None if met.iter().any(|(f, _)| *f == folder) => {}
                    None => met.push((folder, at.1)),
                }
            }
            let Some((folder, _)) = met.get(next) else { break };
            at = (folder.clone(), Some(next));
            next += 1;
        }
        // None of them is in it, nor anything above them.
        self.lock(folders)
            .extend(met.into_iter().map(|(f, _)| (f, false)));
        Ok(false)
    }
}
