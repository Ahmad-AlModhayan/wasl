//! What "Copy diagnostics" gathers: versions, each folder's state and the log, as text the person
//! reads and sends themselves. No folder or file names, no file contents, no addresses and no
//! tokens: a folder is its log tag, and everything else is a fixed word or a number. A new line
//! here keeps to that.

use crate::engine::Engine;
use crate::error::Result;
use wasl_proto::Lang;
use wasl_store::{LogValue, log_stamp};

/// How much of the log is copied.
const LOG_BYTES: usize = 64 * 1024;

impl Engine {
    /// The diagnostics text. Nothing is sent anywhere. What can't be read is named as unreadable,
    /// and the rest is still there: a broken database is when the log is wanted most.
    pub fn diagnostics(&self) -> Result<String> {
        let folders = self.folder_statuses(Lang::En, &|_| None, &mut |_| {});
        let s = self.store.lock();
        let mut out = format!(
            "Wasl diagnostics\nengine {}, database {}, {} {}\n",
            env!("CARGO_PKG_VERSION"),
            s.schema_version().unwrap_or(0),
            std::env::consts::OS,
            std::env::consts::ARCH,
        );
        out.push_str(&format!("discovery: {}\n", self.device_runs().discovery().word()));
        match &folders {
            Ok(folders) => {
                out.push_str(&format!("folders: {}\n", folders.len()));
                for folder in folders {
                    let tag = LogValue::folder(&folder.pair_id);
                    let Ok(Some(pair)) = s.get_pair(&folder.pair_id) else {
                        out.push_str(&format!("folder {tag}: unreadable\n"));
                        continue;
                    };
                    // Keys of the catalogue's entries, never their words, which can name files.
                    let needs: Vec<&str> = folder.needs_you.iter().map(|r| r.key.as_str()).collect();
                    let status = &pair.status;
                    out.push_str(&format!(
                        "folder {tag}: route={:?} method={:?} state={:?} needs=[{}] last_status={} error={} failures={} last_run={} bytes={}\n",
                        pair.route,
                        pair.method,
                        folder.state,
                        needs.join(","),
                        status.last_status.map_or("none", |v| v.as_str()),
                        status.last_error_kind.map_or("none", |v| v.as_str()),
                        status.consecutive_failures,
                        status
                            .last_run_at
                            .map_or("never".into(), |t| log_stamp(u64::try_from(t).unwrap_or(0))),
                        s.folder_bytes(&pair.id).ok().flatten().unwrap_or(0),
                    ));
                }
            }
            Err(_) => out.push_str("folders: unreadable\n"),
        }
        out.push_str("log:\n");
        match s.log() {
            Some(log) => out.push_str(&log.tail(LOG_BYTES)),
            None => out.push_str("off\n"),
        }
        Ok(out)
    }
}
