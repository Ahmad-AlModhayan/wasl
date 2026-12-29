//! SQLite store: schema, migrations and every table the engine keeps (SRS §6, FR-B3).
//!
//! The baseline is stored one row per side (`local`, `drive`; device ids from M4), so a key's
//! state on each side can be committed on its own. [`Store::put_baseline`] writes all sides of one
//! key in one transaction: an interrupted run keeps every file it finished.
//!
//! [`Store`] is a single connection. [`SharedStore`] wraps it for the engine's threads and also
//! implements the Drive crate's [`wasl_drive::NodeStore`] and [`wasl_drive::SessionStore`], so the
//! Drive metadata cache and resumable uploads survive restarts.

#![cfg_attr(not(test), deny(clippy::unwrap_used))]

#[cfg(feature = "ffi")]
uniffi::setup_scaffolding!();

mod agent;
mod agent_undo;
mod backup;
mod baseline;
mod bin;
mod device_holds;
mod devices;
mod drive_cache;
mod history;
mod introductions;
mod log;
mod oplog;
mod pairs;
mod queries;
mod settings;
mod vault_orphans;
mod vault_versions;
mod vaults;
mod views;

use rusqlite::Connection;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};

pub use agent::{
    AgentEntry, Changeset, ChangesetExt, ChangesetStatus, EarlierVersion, EntryKind, ManifestRow, SavedCopy,
};
pub use agent_undo::{
    DEFAULT_WATCH_IGNORES, JournalEntry, NextMeta, SnapshotOrigin, SnapshotRow, StatKey, Watch, WatchGap,
};
pub use baseline::{RACY_MS, marked_at};
pub use bin::{BinEntry, BinSide, NewBinEntry, OVERWRITTEN};
pub use device_holds::{Answer, DeviceHolds, Reading, ReadingNote, Shown, StopAt};
pub use devices::{ChunkRow, IndexRow, OLD_INDEX_LIMIT, ScanNotes};
pub use history::{ConflictFiles, ConflictRecord, EventLevel, RunEvent, RunRecord, RunStats};
pub use introductions::{NewOffer, OfferState, ReceivedOffer};
pub use log::{Log, Value as LogValue, stamp as log_stamp};
pub use oplog::{
    Decision, ImportOp, NewChangeset, NewOp, OPLOG_HISTORY_MS, OpOutcome, OplogChangeset, OplogError,
    OplogFilter, OplogKey, OplogListed, OplogOp, OplogStatus, check_actor, check_entity_uri, file_uri,
    file_uri_parts, folder_uri,
};
pub use pairs::{Pair, PairStatus, StorageMode, repointed};
pub use queries::{PairEvent, PairTotals};
pub use vaults::VaultRecord;
pub use views::View;

/// Schema migrations, applied in order. Index + 1 is the schema version (`PRAGMA user_version`).
const MIGRATIONS: &[&str] = &[
    include_str!("../migrations/0001_initial.sql"),
    include_str!("../migrations/0002_engine.sql"),
    include_str!("../migrations/0003_devices.sql"),
    include_str!("../migrations/0004_vault_versions.sql"),
    include_str!("../migrations/0005_views.sql"),
    include_str!("../migrations/0006_vaults_desktop.sql"),
    include_str!("../migrations/0007_vault_orphans.sql"),
    include_str!("../migrations/0008_agent_changesets.sql"),
    include_str!("../migrations/0009_agent_integrity.sql"),
    include_str!("../migrations/0010_introductions.sql"),
    include_str!("../migrations/0011_oplog.sql"),
    include_str!("../migrations/0012_agent_undo.sql"),
    include_str!("../migrations/0013_device_seen.sql"),
    include_str!("../migrations/0014_run_error_kind.sql"),
    include_str!("../migrations/0015_device_kind.sql"),
    include_str!("../migrations/0016_ordered_rules.sql"),
    include_str!("../migrations/0017_find_by.sql"),
    include_str!("../migrations/0018_device_news.sql"),
    include_str!("../migrations/0019_other_parents.sql"),
    include_str!("../migrations/0020_between_devices.sql"),
    include_str!("../migrations/0021_bin_outlives_folder.sql"),
    include_str!("../migrations/0022_run_files.sql"),
];

/// Schema versions whose migration rebuilds a table other tables point at. SQLite's way: foreign
/// keys off while it runs (it can't be changed inside a transaction), checked before it commits
/// (https://sqlite.org/lang_altertable.html#otheralter).
const REBUILDS: [i64; 1] = [12];

pub const SIDE_LOCAL: &str = "local";
pub const SIDE_DRIVE: &str = "drive";

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error("the database was written by a newer Wasl (schema {found}, this build knows {known})")]
    TooNew { found: i64, known: i64 },
    /// A migration failed. The database was put back as it was before the attempt (`restored`),
    /// so the data is unchanged; `reason` is what SQLite or the check said.
    #[error("upgrading the database from schema {from} to {to} failed: {reason}")]
    MigrationFailed {
        from: i64,
        to: i64,
        restored: bool,
        reason: String,
    },
    /// Another Wasl (a second daemon, the command line, the phone's engine) has this database
    /// open. Two writers would corrupt each other's runs, so the second one stays out.
    #[error("another Wasl is already running on {}", .path.display())]
    AlreadyOpen { path: std::path::PathBuf },
    /// The data folder or its lock file could not be used.
    #[error("the data folder could not be used: {0}")]
    Io(std::io::Error),
    #[error("time {0} ms is outside the range the store can hold")]
    TimeOutOfRange(i64),
    #[error("stored value is invalid: {0}")]
    Corrupt(String),
    /// A change the store turns down because of what is stored (the caller's request, not
    /// damaged data). The message says what to do.
    #[error("{0}")]
    Refused(String),
    /// An agent's changes on the pair wait for review: it can't be removed or pointed at other
    /// files until they are accepted or reverted. Typed, so the pair rules (`wasl-pairs`) don't
    /// recognise it by its words (#60).
    #[error("{}", wasl_proto::words::english("pair.agent_changes", &Default::default()))]
    AgentChangesPending,
    /// An op-log write ADR-0002 doesn't allow.
    #[error(transparent)]
    Oplog(#[from] OplogError),
}

pub type Result<T> = std::result::Result<T, StoreError>;

pub struct Store {
    conn: Connection,
    /// This device's id, which the engine hands over at start ([`Store::set_oplog_device`]):
    /// agent changes are written to the op-log under it. `None` (no device key yet): only the
    /// agent tables are written, and the one-time copy brings those changesets in later.
    oplog_device: Option<String>,
    /// Where runs are noted for diagnostics ([`Store::set_log`]).
    log: Option<Log>,
    /// The speed limits, as the settings have them: handed to whatever moves file bytes.
    up: wasl_drive::BandwidthLimiter,
    down: wasl_drive::BandwidthLimiter,
    /// The operating system's lock on the data folder, held until the store is dropped (or the
    /// process dies: the system then releases it, so a crash leaves nothing stale). `None` for an
    /// in-memory store.
    _lock: Option<std::fs::File>,
}

impl Store {
    /// Opens (creating if needed) and migrates the database at `path`.
    ///
    /// When migrations are pending, the database file is copied beside itself first; if one
    /// fails, the copy is put back and the open fails with [`StoreError::MigrationFailed`]. The
    /// copy is deleted once the new schema is in place.
    pub fn open(path: impl AsRef<Path>) -> Result<Store> {
        let store = Self::open_with(path.as_ref(), MIGRATIONS)?;
        store.load_speed_limits()?;
        Ok(store)
    }

    fn open_with(path: &Path, migrations: &[&str]) -> Result<Store> {
        let known = migrations.len() as i64;
        let lock = lock_data_folder(path)?;
        let conn = Connection::open(path)?;
        let found: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if found > known {
            return Err(StoreError::TooNew { found, known });
        }
        // A fresh database has nothing to lose; an up-to-date one needs no copy.
        let copy = if found > 0 && found < known {
            // Fold the write-ahead log into the file so the copy opens on its own.
            let busy: i64 = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
            if busy != 0 {
                return Err(StoreError::MigrationFailed {
                    from: found,
                    to: known,
                    restored: true,
                    reason: "the database is in use, so nothing was changed".into(),
                });
            }
            let fail = |reason: String| StoreError::MigrationFailed {
                from: found,
                to: known,
                restored: true,
                reason: format!("the database could not be copied first, so nothing was changed: {reason}"),
            };
            backup::prune(path);
            Some(backup::take(path, found).map_err(|e| fail(e.to_string()))?)
        } else {
            None
        };
        let opened = (|| {
            conn.pragma_update(None, "journal_mode", "WAL")?;
            conn.pragma_update(None, "synchronous", "NORMAL")?;
            Self::init_with(conn, migrations)
        })();
        match (opened, copy) {
            (Ok(mut store), _) => {
                backup::prune(path);
                store._lock = Some(lock);
                Ok(store)
            }
            (Err(e), Some(copy)) => {
                // The failed attempt's connection was dropped when the closure returned.
                let (restored, reason) = match backup::restore(path, &copy) {
                    Ok(()) => (true, e.to_string()),
                    Err(re) => {
                        let kept = backup::keep(path, &copy, found);
                        (
                            false,
                            format!(
                                "{e}; putting the copy back failed too ({re}), it is kept at {}",
                                kept.display()
                            ),
                        )
                    }
                };
                Err(StoreError::MigrationFailed {
                    from: found,
                    to: known,
                    restored,
                    reason,
                })
            }
            (Err(e), None) => Err(e),
        }
    }

    pub fn open_in_memory() -> Result<Store> {
        let store = Self::init(Connection::open_in_memory()?)?;
        store.load_speed_limits()?;
        Ok(store)
    }

    fn init(conn: Connection) -> Result<Store> {
        Self::init_with(conn, MIGRATIONS)
    }

    fn init_with(mut conn: Connection, migrations: &[&str]) -> Result<Store> {
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        migrate(&mut conn, migrations)?;
        Ok(Store {
            conn,
            oplog_device: None,
            log: None,
            up: Default::default(),
            down: Default::default(),
            _lock: None,
        })
    }

    /// From now on each run's start and end are written to `log`.
    pub fn set_log(&mut self, log: Log) {
        self.log = Some(log);
    }

    pub fn log(&self) -> Option<&Log> {
        self.log.as_ref()
    }

    /// Runs `f` with nothing written to the log: for history brought in from elsewhere, which
    /// would read as if it had just happened.
    pub fn unlogged<T>(&mut self, f: impl FnOnce(&mut Store) -> T) -> T {
        let log = self.log.take();
        let out = f(self);
        self.log = log;
        out
    }

    /// Sets the device id (`DeviceKey::id()`, as Wasl writes it) that agent changes are recorded
    /// under in the op-log (ADR-0002: the store doesn't hold the device key, so the engine passes
    /// the id in). `None` turns the op-log writes of agent changes off.
    pub fn set_oplog_device(&mut self, device_id: Option<String>) {
        self.oplog_device = device_id;
    }

    /// The device id agent changes are recorded under, when one was set.
    pub fn oplog_device(&self) -> Option<&str> {
        self.oplog_device.as_deref()
    }

    /// The schema version of the open database.
    pub fn schema_version(&self) -> Result<i64> {
        Ok(self.conn.pragma_query_value(None, "user_version", |r| r.get(0))?)
    }

    /// Direct access, for tests and tools.
    pub fn connection(&self) -> &Connection {
        &self.conn
    }
}

/// Takes the exclusive lock on the data folder: a lock file beside the database, locked with the
/// operating system's advisory file lock (`flock` on Linux, macOS and Android, `LockFileEx` on
/// Windows). The lock belongs to the open file, so it is released when the store is dropped or
/// the process ends, however it ends. Taken before the database is touched.
fn lock_data_folder(db: &Path) -> Result<std::fs::File> {
    let mut name = db.as_os_str().to_owned();
    name.push(".lock");
    let lock_path = std::path::PathBuf::from(name);
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(StoreError::Io)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(StoreError::AlreadyOpen {
            path: db.parent().map(Path::to_path_buf).unwrap_or_default(),
        }),
        Err(std::fs::TryLockError::Error(e)) => Err(StoreError::Io(e)),
    }
}

fn migrate(conn: &mut Connection, migrations: &[&str]) -> Result<()> {
    let known = migrations.len() as i64;
    let found: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if found > known {
        return Err(StoreError::TooNew { found, known });
    }
    for (i, sql) in migrations.iter().enumerate().skip(found as usize) {
        let version = i as i64 + 1;
        let rebuild = REBUILDS.contains(&version);
        if rebuild {
            conn.pragma_update(None, "foreign_keys", "OFF")?;
        }
        let applied = apply(conn, sql, version, rebuild);
        if rebuild {
            conn.pragma_update(None, "foreign_keys", "ON")?;
        }
        applied?;
    }
    Ok(())
}

fn apply(conn: &mut Connection, sql: &str, version: i64, check_keys: bool) -> Result<()> {
    let tx = conn.transaction()?;
    // Rows that pointed at missing rows before the migration are not its doing: only new ones fail it.
    let before = if check_keys {
        key_violations(&tx)?
    } else {
        HashMap::new()
    };
    tx.execute_batch(sql)?;
    if check_keys
        && let Some(((table, parent, _), _)) = key_violations(&tx)?
            .into_iter()
            .find(|(k, n)| *n > before.get(k).copied().unwrap_or(0))
    {
        return Err(StoreError::Corrupt(format!(
            "schema v{version} would leave rows of {table} pointing at missing rows of {parent}"
        )));
    }
    tx.pragma_update(None, "user_version", version)?;
    tx.commit()?;
    Ok(())
}

/// Rows pointing at missing rows, counted by (table, the table it points at, the values that
/// point). By values, not rowid: a rebuilt table's rows get new rowids, and a count per table alone
/// misses a new orphan next to an old one.
fn key_violations(c: &Connection) -> Result<HashMap<(String, String, String), u64>> {
    let mut stmt = c.prepare("PRAGMA foreign_key_check")?;
    let found = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<i64>>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut out = HashMap::new();
    for (table, rowid, parent, fk) in found {
        let values = match rowid {
            Some(rowid) => {
                let mut cols = c.prepare(&format!(
                    "SELECT \"from\" FROM pragma_foreign_key_list('{}') WHERE id = ?1 ORDER BY seq",
                    table.replace('\'', "''")
                ))?;
                let cols = cols
                    .query_map([fk], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                let quoted: Vec<String> = cols
                    .iter()
                    .map(|col| format!("quote(\"{}\")", col.replace('"', "\"\"")))
                    .collect();
                c.query_row(
                    &format!(
                        "SELECT {} FROM \"{}\" WHERE rowid = ?1",
                        quoted.join(" || ',' || "),
                        table.replace('"', "\"\"")
                    ),
                    [rowid],
                    |r| r.get::<_, String>(0),
                )?
            }
            // A table without rowids: counted with the others of its table.
            None => String::new(),
        };
        *out.entry((table, parent, values)).or_insert(0) += 1;
    }
    Ok(out)
}

/// The store shared by the engine's tasks. Each call takes the lock for one short statement or
/// transaction.
#[derive(Clone)]
pub struct SharedStore(Arc<Mutex<Store>>);

impl SharedStore {
    pub fn new(store: Store) -> SharedStore {
        SharedStore(Arc::new(Mutex::new(store)))
    }

    /// Locks the store. A panic in another holder does not make the data unusable.
    pub fn lock(&self) -> MutexGuard<'_, Store> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The store, if nobody else holds it now: for code that must not wait.
    pub fn try_lock(&self) -> Option<MutexGuard<'_, Store>> {
        match self.0.try_lock() {
            Ok(s) => Some(s),
            Err(TryLockError::Poisoned(p)) => Some(p.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        }
    }
}

/// SQLite integers are signed 64-bit; sizes above i64::MAX (8 EiB) do not occur.
pub(crate) fn to_i64(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

pub(crate) fn to_u64(n: i64) -> u64 {
    u64::try_from(n).unwrap_or(0)
}

/// Stored like 1.1.4's Room enums, so a migrated database reads the same.
pub fn mode_str(m: wasl_core::SyncMode) -> &'static str {
    use wasl_core::SyncMode::*;
    match m {
        TwoWay => "TWO_WAY",
        UploadOnly => "UPLOAD_ONLY",
        UploadThenDelete => "UPLOAD_THEN_DELETE",
        UploadMirror => "UPLOAD_MIRROR",
        DownloadOnly => "DOWNLOAD_ONLY",
        DownloadThenDelete => "DOWNLOAD_THEN_DELETE",
        DownloadMirror => "DOWNLOAD_MIRROR",
    }
}

pub fn parse_mode(s: &str) -> Option<wasl_core::SyncMode> {
    wasl_core::SyncMode::ALL.into_iter().find(|m| mode_str(*m) == s)
}

pub fn policy_str(p: wasl_core::ConflictPolicy) -> &'static str {
    use wasl_core::ConflictPolicy::*;
    match p {
        KeepBoth => "KEEP_BOTH",
        NewerWins => "NEWER_WINS",
        LocalWins => "LOCAL_WINS",
        RemoteWins => "REMOTE_WINS",
        Skip => "SKIP",
    }
}

pub fn parse_policy(s: &str) -> Option<wasl_core::ConflictPolicy> {
    wasl_core::ConflictPolicy::ALL
        .into_iter()
        .find(|p| policy_str(*p) == s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn orphans() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        // As `migrate` runs a rebuild: keys unchecked until `apply` compares them.
        c.execute_batch(
            "PRAGMA foreign_keys = OFF;
             CREATE TABLE parent (id TEXT PRIMARY KEY);
             CREATE TABLE child (n INTEGER, parent_id TEXT REFERENCES parent(id));
             INSERT INTO child VALUES (1, 'gone');",
        )
        .unwrap();
        c
    }

    #[test]
    fn a_migration_that_adds_an_orphan_next_to_an_old_one_fails() {
        let mut c = orphans();
        let sql = "INSERT INTO child VALUES (2, 'also gone');";
        assert!(matches!(
            apply(&mut c, sql, 99, true),
            Err(StoreError::Corrupt(_))
        ));
    }

    #[test]
    fn a_migration_that_rebuilds_a_table_with_its_old_orphan_succeeds() {
        let mut c = orphans();
        let sql = "CREATE TABLE child2 (n INTEGER, parent_id TEXT REFERENCES parent(id));
                   INSERT INTO child2 SELECT n + 10, parent_id FROM child;
                   DROP TABLE child;
                   ALTER TABLE child2 RENAME TO child;";
        apply(&mut c, sql, 99, true).unwrap();
    }

    /// Every table, index and column with its type, and what each column is when nothing is said.
    fn schema(s: &Store) -> Vec<String> {
        let list = |sql: &str| -> Vec<String> {
            let mut q = s.conn.prepare(sql).unwrap();
            let rows = q.query_map([], |r| r.get(0)).unwrap();
            rows.map(|r| r.unwrap()).collect()
        };
        list(
            "SELECT m.type || ' ' || m.name || ' ' || COALESCE(c.name || ' ' || c.type || ' ' || c.\"notnull\" || ' ' || COALESCE(c.dflt_value, '-'), '')
             FROM sqlite_schema m LEFT JOIN pragma_table_info(m.name) c ORDER BY 1",
        )
    }

    /// The schema of release 0.5.0.
    const V0_5_0: usize = 14;

    #[test]
    fn a_database_of_the_last_release_and_an_empty_one_end_up_the_same() {
        let dir = tempfile::tempdir().unwrap();
        let empty = Store::open(dir.path().join("new.db")).unwrap();
        let path = dir.path().join("old.db");
        {
            let old = Store::open_with(&path, &MIGRATIONS[..V0_5_0]).unwrap();
            old.conn
                .execute_batch(
                    "INSERT INTO pairs (id, name, local_root, route, reach, method, conflict_policy)
                     VALUES ('p', 'Photos', 'C:/x', 'devices', 'lan', 'two_way', 'keep_both');
                     INSERT INTO conflicts (id, pair_id, key, detected_at, policy, message)
                     VALUES ('c', 'p', 'a.txt', 5, 'keep_both', 'm');
                     INSERT INTO blocked_plans (pair_id, reason, summary_json) VALUES ('p', 'r', '{}');
                     INSERT INTO device_index (pair_id, key, is_dir, deleted, size, mtime, vv, author, seq, local_size, local_mtime)
                     VALUES ('p', 'a.txt', 0, 0, 1, 1, '[]', 1, 3, 1, 1);",
                )
                .unwrap();
        }
        let old = Store::open(&path).unwrap();
        assert_eq!(MIGRATIONS.len() as i64, old.schema_version().unwrap());
        assert_eq!(schema(&empty), schema(&old));

        let open = old.open_conflicts(Some("p")).unwrap();
        assert_eq!(1, open.len());
        assert_eq!(
            (false, None),
            (open[0].between_devices, open[0].other_device.as_deref())
        );
        let one = |sql: &str| -> i64 { old.conn.query_row(sql, [], |r| r.get(0)).unwrap() };
        assert_eq!(
            1,
            one("SELECT COUNT(*) FROM device_index WHERE key = 'a.txt' AND seq = 3 AND asked = 0")
        );
        assert_eq!(1, one("SELECT COUNT(*) FROM blocked_plans WHERE stop_id IS NULL"));
        assert_eq!(
            0,
            one("SELECT COUNT(*) FROM device_held") + one("SELECT COUNT(*) FROM device_holds")
        );
    }

    /// The schema before runs between devices listed their files (#211).
    const BEFORE_RUN_FILES: usize = 21;

    #[test]
    fn events_from_before_files_were_listed_read_as_they_were() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.db");
        {
            let old = Store::open_with(&path, &MIGRATIONS[..BEFORE_RUN_FILES]).unwrap();
            old.conn
                .execute_batch(
                    "INSERT INTO pairs (id, name, local_root, route, reach, method, conflict_policy)
                     VALUES ('p', 'Photos', 'C:/x', 'devices', 'lan', 'two_way', 'keep_both');
                     INSERT INTO runs (id, pair_id, trigger, status, stats_json, started_at)
                     VALUES ('r', 'p', 'manual', 'SUCCESS', '{\"downloaded\":1}', 5);
                     INSERT INTO run_events (run_id, seq, level, key, message, at, action, bytes)
                     VALUES ('r', 1, 'WARN', 'a.txt', 'm', 5, 'KEPT_BOTH', 0);",
                )
                .unwrap();
        }
        let s = Store::open(&path).unwrap();
        let events = s.run_events("r").unwrap();
        assert_eq!(1, events.len());
        assert_eq!(
            (None, None),
            (events[0].from_device.clone(), events[0].moved_from.clone())
        );
        assert_eq!(0, s.run("r").unwrap().unwrap().stats.files_unlisted);
    }

    /// A database at schema 2 holding one row, closed (so the file is all of it).
    fn old_db(dir: &Path) -> std::path::PathBuf {
        let path = dir.join("wasl.db");
        let m = ["CREATE TABLE a (n INTEGER);", "INSERT INTO a VALUES (7);"];
        drop(Store::open_with(&path, &m).unwrap());
        path
    }

    fn copies(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.contains(".pre-v") && n.ends_with(".bak"))
            .collect();
        v.sort();
        v
    }

    const GOOD: [&str; 3] = [
        "CREATE TABLE a (n INTEGER);",
        "INSERT INTO a VALUES (7);",
        "CREATE TABLE b (n INTEGER);",
    ];
    const BAD: [&str; 4] = [
        "CREATE TABLE a (n INTEGER);",
        "INSERT INTO a VALUES (7);",
        "CREATE TABLE b (n INTEGER);",
        "CREATE TABLE c (n INTEGER); THIS IS NOT SQL;",
    ];

    #[test]
    fn a_failed_migration_leaves_the_file_as_it_was_and_says_which_versions() {
        let dir = tempfile::tempdir().unwrap();
        let path = old_db(dir.path());
        let before = std::fs::read(&path).unwrap();
        match Store::open_with(&path, &BAD) {
            Err(StoreError::MigrationFailed {
                from: 2,
                to: 4,
                restored: true,
                ..
            }) => {}
            other => panic!("expected MigrationFailed, got {:?}", other.err()),
        }
        assert_eq!(before, std::fs::read(&path).unwrap());
        assert!(copies(dir.path()).is_empty(), "the used copy is gone");
        assert!(!dir.path().join("wasl.db-wal").exists());
        // And the old data still opens at the old schema.
        let s = Store::open_with(&path, &BAD[..2]).unwrap();
        assert_eq!(2, s.schema_version().unwrap());
    }

    #[test]
    fn a_successful_migration_keeps_the_data_and_leaves_no_copy() {
        let dir = tempfile::tempdir().unwrap();
        let path = old_db(dir.path());
        // The copy a run takes is a database on its own: it opens at the schema it was taken at.
        let c = backup::take(&path, 2).unwrap();
        assert_eq!(
            2,
            Store::open_with(&c, &GOOD[..2])
                .unwrap()
                .schema_version()
                .unwrap()
        );
        std::fs::remove_file(&c).unwrap();
        let s = Store::open_with(&path, &GOOD).unwrap();
        assert_eq!(3, s.schema_version().unwrap());
        let n: i64 = s
            .connection()
            .query_row("SELECT n FROM a", [], |r| r.get(0))
            .unwrap();
        assert_eq!(7, n);
        assert!(copies(dir.path()).is_empty());
    }

    #[test]
    fn nothing_pending_makes_no_copy_and_a_fresh_database_makes_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wasl.db");
        drop(Store::open_with(&path, &GOOD).unwrap());
        assert!(copies(dir.path()).is_empty());
        // Up to date now: opening again with a failing list would only matter if one were pending.
        drop(Store::open_with(&path, &GOOD).unwrap());
        assert!(copies(dir.path()).is_empty());
    }

    #[test]
    fn a_leftover_copy_is_deleted_by_the_next_start_and_never_restored() {
        let dir = tempfile::tempdir().unwrap();
        let path = old_db(dir.path());
        // An interrupted run left a copy of schema 1 behind (an older, smaller database).
        std::fs::write(dir.path().join("wasl.db.pre-v1.bak"), b"stale").unwrap();
        std::fs::write(dir.path().join("wasl.db.pre-v9.bak"), b"stale").unwrap();
        std::fs::write(dir.path().join("wasl.db.pre-vx.bak"), b"not ours").unwrap();
        let before = std::fs::read(&path).unwrap();
        assert!(Store::open_with(&path, &BAD).is_err());
        assert_eq!(
            before,
            std::fs::read(&path).unwrap(),
            "restored the new copy, not a stale one"
        );
        let s = Store::open_with(&path, &GOOD).unwrap();
        assert_eq!(3, s.schema_version().unwrap());
        assert_eq!(vec!["wasl.db.pre-vx.bak".to_string()], copies(dir.path()));
    }

    #[test]
    fn a_database_from_a_newer_build_makes_no_copy() {
        let dir = tempfile::tempdir().unwrap();
        let path = old_db(dir.path());
        assert!(matches!(
            Store::open_with(&path, &GOOD[..1]),
            Err(StoreError::TooNew { found: 2, known: 1 })
        ));
        assert!(copies(dir.path()).is_empty());
    }
}
