//! The CLI's view of the engine's catalogue of status and error words (`wasl_proto::words`): the
//! language comes from the CLI's choice, and nothing here words anything itself.

use crate::i18n;
use std::collections::HashSet;
use std::io::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use wasl_proto::words::{self, Lang, Rendered, Values};

/// What the daemon has told this run about the machine: the folder roots and account ids a cause must
/// never show, however it is worded.
#[derive(Default)]
struct Known {
    roots: Vec<String>,
    secrets: Vec<String>,
}

static KNOWN: Mutex<Known> = Mutex::new(Known {
    roots: Vec::new(),
    secrets: Vec::new(),
});

fn known() -> std::sync::MutexGuard<'static, Known> {
    KNOWN.lock().unwrap_or_else(|p| p.into_inner())
}

/// Takes the daemon's accounts and pair folders into the redaction of every cause shown after this.
pub fn learn(status: &wasl_ipc::DaemonStatus) {
    let mut k = known();
    for a in &status.accounts {
        // An id too short to be one would also cut ordinary words out of a message.
        for s in [&a.id, &a.email] {
            if s.len() >= 4 && !k.secrets.contains(s) {
                k.secrets.push(s.clone());
            }
        }
    }
    for p in &status.pairs {
        let root = &p.pair.local_root;
        if !root.is_empty() && !k.roots.contains(root) {
            k.roots.push(root.clone());
        }
    }
}

static DETAILS: AtomicBool = AtomicBool::new(false);

/// `--details`: print the cause behind an error.
pub fn set_details(on: bool) {
    DETAILS.store(on, Ordering::SeqCst);
}

pub fn details_wanted() -> bool {
    DETAILS.load(Ordering::SeqCst)
}

/// The CLI's language, in the catalogue's terms.
pub fn lang() -> Lang {
    match i18n::current() {
        i18n::Lang::En => Lang::En,
        i18n::Lang::Ar => Lang::Ar,
    }
}

/// The entry `key` in the current language, with its values, fix and Details. A cause the catalogue
/// can't name is logged to standard error once per run, however many folders show it.
pub fn say(key: &str, values: &Values, raw: Option<&str>) -> Rendered {
    static LOGGED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let k = known();
    let roots: Vec<&str> = k.roots.iter().map(String::as_str).collect();
    let secrets: Vec<&str> = k.secrets.iter().map(String::as_str).collect();
    words::render_with(key, values, lang(), raw, &roots, &secrets, &mut |line| {
        let fresh = LOGGED
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(line.clone());
        if fresh {
            // Not `eprintln!`, which ends the program when nobody reads standard error.
            let _ = writeln!(std::io::stderr(), "{line}");
        }
    })
}

/// A cause shown without a run's words: the raw text with tokens and paths taken out.
pub fn plain(raw: &str) -> String {
    let k = known();
    let roots: Vec<&str> = k.roots.iter().map(String::as_str).collect();
    let secrets: Vec<&str> = k.secrets.iter().map(String::as_str).collect();
    words::redact_with(raw, &roots, &secrets)
}

/// Why a run on `folder` ended as it did: the words, and the redacted cause behind them. A
/// partial run counts the items that did not sync when its message says how many. Without a kind (an
/// older daemon) the run reads as one the catalogue can't name: the same words, language and log line.
pub fn run_cause(
    status_partial: bool,
    kind: Option<wasl_proto::ErrorKind>,
    raw: &str,
    folder: &str,
) -> Rendered {
    let values = Values::default().folder(folder);
    if status_partial {
        if let Some(names) = words::names_clash(raw) {
            return say("folder.names_clash", &values.file(names), Some(raw));
        }
        if let Some(n) = words::files_open_count(raw) {
            return say("run.file_open", &values.count(n), Some(raw));
        }
        return match words::partial_count(raw) {
            Some(n) => say("run.partial", &values.count(n), Some(raw)),
            None => say("run.partial_some", &values, Some(raw)),
        };
    }
    let key = words::not_started_key(raw).unwrap_or(match kind {
        Some(kind) => words::classify(kind, raw),
        None => words::FALLBACK,
    });
    say(
        key,
        &wasl_proto::plan_words::failure_values(&values, Some(raw)),
        Some(raw),
    )
}

/// The words of an entry that takes no values (a status label).
pub fn text(key: &str) -> String {
    say(key, &Values::default(), None).text
}

/// [`say`] for a place that lists many causes (the history): an unknown one is not logged.
pub fn say_quiet(key: &str, values: &Values, raw: Option<&str>) -> Rendered {
    let k = known();
    let roots: Vec<&str> = k.roots.iter().map(String::as_str).collect();
    let secrets: Vec<&str> = k.secrets.iter().map(String::as_str).collect();
    words::render_with(key, values, lang(), raw, &roots, &secrets, &mut |_| {})
}

/// An account's sign-in problem in the catalogue's words (its cause typed by the daemon; an older
/// daemon sends none, and that reads as Google no longer accepting the sign-in). None when the
/// account is fine.
pub fn account_problem(a: &wasl_ipc::Account) -> Option<Rendered> {
    let raw = a.auth_error.as_deref()?;
    let cause = a.sign_in.unwrap_or(wasl_proto::SignInCause::Ended);
    Some(say(cause.account_key(), &Values::default(), Some(raw)))
}

/// Takes the Details out of every catalogue sentence (an object with a `key` and a `text`) in a
/// `--json` value, unless `--details` asked for them. Walks the whole value, so a sentence a later
/// version of the daemon adds is covered too.
pub fn hide_details(v: &mut serde_json::Value) {
    if details_wanted() {
        return;
    }
    match v {
        serde_json::Value::Object(o) => {
            if o.contains_key("key") && o.contains_key("text") {
                o.remove("details");
            }
            o.values_mut().for_each(hide_details);
        }
        serde_json::Value::Array(a) => a.iter_mut().for_each(hide_details),
        _ => {}
    }
}

/// An account as `--json` prints it: the daemon's fields (the raw cause redacted), and beside them
/// the catalogue's key, words in this language, values and fix for its sign-in problem.
pub fn account_json(a: &wasl_ipc::Account) -> serde_json::Value {
    let mut v = serde_json::to_value(a).unwrap_or_default();
    if let Some(e) = a.auth_error.as_deref() {
        v["auth_error"] = plain(e).into();
    }
    if let Some(w) = account_problem(a) {
        v["words"] = serde_json::to_value(w).unwrap_or_default();
    }
    v
}
