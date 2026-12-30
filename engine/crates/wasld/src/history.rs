//! Old runs leave the history, so it doesn't grow for good: the service keeps as many days of it as
//! the phone does.

use crate::daemon::Daemon;
use std::sync::Arc;
use std::time::Duration;
use wasl_engine::Clock as _;

/// How long a run stays in the history (docs/SRS.md, FR-B6).
const KEPT_MS: i64 = 90 * 24 * 3600 * 1000;
const EVERY: Duration = Duration::from_secs(24 * 3600);
/// The rows removed in one go, and the pause after it: syncs and the apps use the database meanwhile.
const ROWS: u32 = 500;
const PAUSE: Duration = Duration::from_millis(50);

/// Removes old runs at start and once a day, until the daemon shuts down.
pub async fn run(daemon: Arc<Daemon>) {
    let mut day = tokio::time::interval(EVERY);
    loop {
        day.tick().await;
        let before = wasl_engine::SystemClock.now_ms() - KEPT_MS;
        loop {
            let store = daemon.store.clone();
            let step = tokio::task::spawn_blocking(move || store.lock().prune_runs_step(before, ROWS));
            match step.await {
                Ok(Ok(true)) => tokio::time::sleep(PAUSE).await,
                Ok(Ok(false)) => break,
                // Not lost: tried again the next day.
                Ok(Err(e)) => {
                    eprintln!("wasld: removing old runs from the history: {e}");
                    break;
                }
                Err(_) => break,
            }
        }
    }
}
