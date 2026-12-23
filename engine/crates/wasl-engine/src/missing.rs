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
/// Folders deeper than Drive allows (100 levels): stops a walk that goes in circles.
const DEEPEST: usize = 200;

/// The deletions here that a listing's gaps caused, and what is needed to check them.
#[derive(Default)]
pub(crate) struct Missing {
    /// Key of a deletion → id of the item to ask about: the topmost folder missing with it, or the
    /// file itself.
    ask: HashMap<String, String>,
    /// Ids of everything listed, what the rules leave out too, and of the pair's own folder.
    listed: HashSet<String>,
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
    /// `at` is Drive's item at each key the plan was made from, and `listed` the ids Drive listed.
    pub(crate) fn new(
        plan: &SyncPlan,
        baseline: &BTreeMap<String, BaselineEntry>,
        at: &BTreeMap<String, RemoteEntry>,
        listed: HashSet<String>,
    ) -> Missing {
        let missing = |k: &str| {
            let id = baseline.get(k)?.remote_id.as_ref()?;
            (!at.contains_key(k) && !listed.contains(id)).then(|| id.clone())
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
        Missing { ask, listed }
    }

    /// The item to ask about before `key` is deleted here.
    pub(crate) fn asked_for(&self, key: &str) -> Option<&str> {
        self.ask.get(key).map(String::as_str)
    }
}

impl Executor {
    /// Asks Drive about every missing item, several at once. After a stop, or once Drive can't be
    /// reached, the rest have no answer: asking on would wait and fail for each of them.
    pub(crate) async fn ask_about_missing(self: &Arc<Self>) -> HashMap<String, Answer> {
        let mut answers = HashMap::new();
        let ids: HashSet<String> = self.missing.ask.values().cloned().collect();
        if ids.is_empty() {
            return answers;
        }
        let root = self.remote_id("").unwrap_or_default();
        // My Drive can be named by its alias, while its items name it by its id.
        let real_root = if root == "root" {
            match self.remote.current(&root).await {
                Ok(info) => info.map(|i| i.id),
                Err(e) => {
                    let mut failed = Some(EngineError::from(e));
                    answers.extend(ids.into_iter().map(|id| (id, Answer::Failed(failed.take()))));
                    return answers;
                }
            }
        } else {
            None
        };
        let folders: Arc<Mutex<HashMap<String, bool>>> = Arc::new(Mutex::new(
            [Some(root), real_root]
                .into_iter()
                .flatten()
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
                open.spawn(async move {
                    let answer = tokio::select! {
                        r = me.still_in_folder(&id, &folders) => r,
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

    /// Whether Drive still has the item, outside its bin and somewhere in the synced folder.
    /// `folders` holds what is known of the folders met on the way up.
    async fn still_in_folder(&self, id: &str, folders: &Mutex<HashMap<String, bool>>) -> Result<bool> {
        let mut at = id.to_owned();
        let mut met = Vec::new();
        let mut inside = false;
        while met.len() < DEEPEST {
            let Whereabouts::In(Some(parent)) = self.remote.whereabouts(&at).await? else {
                break;
            };
            let known = self.lock(folders).get(&parent).copied();
            if let Some(known) = known.or_else(|| self.missing.listed.contains(&parent).then_some(true)) {
                inside = known;
                break;
            }
            met.push(parent.clone());
            at = parent;
        }
        self.lock(folders).extend(met.into_iter().map(|f| (f, inside)));
        Ok(inside)
    }
}
