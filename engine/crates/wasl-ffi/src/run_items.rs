//! The files a run left out, in words (issue #56): what the phone's history screen reads. The
//! engine words them once (`Engine::run_items`), the same as the daemon's `run_items` request.

use crate::{WaslEngine, WaslError};
use wasl_proto::{Lang, Rendered, RunItem};

/// Any catalogue entry the engine gave (a preview's `note_words`, `reason_words` and `held`, a
/// summary's `warning_words`, a run event's `words`, a status) in `lang`, from its key and values.
/// Those records are in English until worded again; the key, values, fix and details stay.
#[uniffi::export]
pub fn words_in(words: Rendered, lang: Lang) -> Rendered {
    words.in_lang(lang)
}

#[uniffi::export]
impl WaslEngine {
    /// The files a run left out or could not sync, worded in `lang`, each with the stable key,
    /// values and fix and what to do about it. Empty when the run left nothing out.
    pub fn run_items(&self, run_id: String, lang: Lang) -> Result<Vec<RunItem>, WaslError> {
        Ok(self.engine.run_items(&run_id, lang)?)
    }
}
