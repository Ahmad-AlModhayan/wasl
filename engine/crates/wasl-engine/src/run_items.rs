//! The files a run left out, in words (issue #56): the engine reads the run's per-file events and
//! words them once, so the daemon, the phone binding and the command line all say the same thing.

use crate::engine::Engine;
use crate::error::{EngineError, Result};
use std::collections::HashMap;
use wasl_proto::{Lang, RunEvent, RunItem, RunRecord, run_items};
use wasl_store::Pair;

impl Engine {
    /// The files run `run_id` left out or could not sync, in `lang`, in the order they happened.
    /// Empty when the run left nothing out; [`EngineError::NotFound`] when there is no such run (a
    /// run older than the history's 90 days is gone). The causes behind the words are redacted of
    /// the folder's own path and of its account's id.
    pub fn run_items(&self, run_id: &str, lang: Lang) -> Result<Vec<RunItem>> {
        let s = self.store.lock();
        let run = s
            .run(run_id)?
            .ok_or_else(|| EngineError::NotFound(format!("run {run_id}")))?;
        let events = s.run_events(run_id)?;
        // A pair removed since still has its history until pruned; its name is then not known.
        let pair = s.get_pair(&run.pair_id)?;
        drop(s);
        let (name, root, account) = match &pair {
            Some(p) => (p.name.as_str(), p.local_root.as_str(), p.account_id.as_deref()),
            None => (run.pair_id.as_str(), "", None),
        };
        let roots: Vec<&str> = Some(root).filter(|r| !r.is_empty()).into_iter().collect();
        let secrets: Vec<&str> = account.into_iter().collect();
        Ok(run_items(&events, name, lang, &roots, &secrets))
    }

    /// The latest runs, newest first, of one pair or of all, each with the words of its outcome.
    /// `notable`: without the checks that changed nothing ([`wasl_store::Store::notable_runs`]).
    pub fn run_history(
        &self,
        pair_id: Option<&str>,
        limit: u32,
        notable: bool,
        lang: Lang,
    ) -> Result<Vec<RunRecord>> {
        let s = self.store.lock();
        let mut runs = if notable {
            s.notable_runs(pair_id, limit)?
        } else {
            s.runs(pair_id, limit)?
        };
        let mut pairs: HashMap<String, Pair> = HashMap::new();
        for run in &runs {
            if !pairs.contains_key(&run.pair_id) {
                let pair = s.get_pair(&run.pair_id)?;
                pairs.insert(run.pair_id.clone(), pair.unwrap_or_else(|| gone(&run.pair_id)));
            }
        }
        drop(s);
        for run in &mut runs {
            run.words = wasl_proto::status::run_words(&pairs[&run.pair_id], run, lang);
        }
        Ok(runs)
    }

    /// One run, as [`Engine::run_history`] gives it.
    pub fn run_record(&self, run_id: &str, lang: Lang) -> Result<Option<RunRecord>> {
        let s = self.store.lock();
        let Some(mut run) = s.run(run_id)? else {
            return Ok(None);
        };
        let pair = s.get_pair(&run.pair_id)?.unwrap_or_else(|| gone(&run.pair_id));
        run.words = wasl_proto::status::run_words(&pair, &run, lang);
        Ok(Some(run))
    }

    /// A run's log. A line has words when it names an item that was left out: for a reason Wasl
    /// knows, or as one of [`Engine::run_items`]. The routine lines have none.
    pub fn run_log(&self, run_id: &str, lang: Lang) -> Result<Vec<RunEvent>> {
        let s = self.store.lock();
        let mut events = s.run_events(run_id)?;
        let pair = match s.run(run_id)? {
            Some(run) => s.get_pair(&run.pair_id)?.unwrap_or_else(|| gone(&run.pair_id)),
            None => return Ok(events),
        };
        drop(s);
        let roots: Vec<&str> = Some(pair.local_root.as_str())
            .filter(|r| !r.is_empty())
            .into_iter()
            .collect();
        let secrets: Vec<&str> = pair.account_id.as_deref().into_iter().collect();
        for e in &mut events {
            e.words = match e.words.take() {
                Some(w) => Some(w.in_lang(lang)),
                None => wasl_proto::words::render_event(
                    &e.action,
                    e.key.as_deref(),
                    &pair.name,
                    lang,
                    Some(&e.message),
                    &roots,
                    &secrets,
                )
                .or_else(|| wasl_proto::logged_note(e, lang)),
            };
        }
        Ok(events)
    }
}

/// Stands in for a pair removed since: its history stays until it is pruned, its name is not known.
fn gone(pair_id: &str) -> Pair {
    Pair::new(pair_id, pair_id, "")
}
