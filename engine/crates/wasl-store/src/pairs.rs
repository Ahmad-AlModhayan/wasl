//! Folder pairs: their options (what the user set) and status (what the engine last saw).

use crate::{
    Result, SIDE_LOCAL, Store, StoreError, mode_str, parse_mode, parse_policy, policy_str, to_i64, to_u64,
};
use rusqlite::{OptionalExtension, Row, params};
use std::collections::HashSet;
use wasl_core::{DocsFormat, ErrorKind, Reach, Route, RunStatus};

pub use wasl_proto::store::{Pair, PairStatus, StorageMode};
const COLUMNS: &str =
    "id, name, account_id, local_root, storage_mode, drive_folder_id, remote_path, drive_id,
    route, reach, method, conflict_policy, enabled, paused, pause_reason, conditions_json,
    include_patterns, exclude_patterns, excluded_subfolders, sync_hidden, size_limit,
    propagate_deletions, mass_delete_guard, docs_export, docs_format, preserve_mtime, vault_id,
    gitignore, presets_json, interval_minutes, instant_sync, created_at, updated_at,
    last_run_at, last_success_at, last_status, last_error, last_error_kind, consecutive_failures,
    pending_approval, approve_once, hold_for_preview,
    ordered_rules, find_by";

/// [`COLUMNS`] as read back, with whether only the Drive side waits for the first preview: the
/// mark [`Store::add_drive`] left, as long as the folder is still the one it was left for (the same
/// share, account and Drive folder). A row of `settings`, not a column, so a build without it opens
/// the database unchanged and holds the whole folder. Such a build leaves the mark behind when it
/// lifts the hold; one for another share or Drive folder says nothing.
fn read_columns() -> String {
    format!(
        "{COLUMNS}, hold_for_preview AND EXISTS (SELECT 1 FROM settings
            WHERE key = 'drive_waits:' || pairs.id AND value = {DRIVE_WAITS_FOR}) AS drive_waits"
    )
}

/// What the mark of a waiting Drive side names; NULL, which matches nothing, for a pair without a
/// share or without a Drive folder.
const DRIVE_WAITS_FOR: &str = "((SELECT share_id FROM pair_shares WHERE pair_id = pairs.id)
    || '|' || account_id || '|' || drive_folder_id)";

/// The settings row that says only the Drive side of a pair waits.
pub(crate) fn drive_waits_key(pair_id: &str) -> String {
    format!("drive_waits:{pair_id}")
}

/// The settings row of a pair Drive was added to, until its first sync with Drive went through
/// ([`Store::first_drive_sync`]).
fn first_drive_key(pair_id: &str) -> String {
    format!("drive_first:{pair_id}")
}

/// The settings row with what the last preview of a pair would delete ([`Store::note_preview`]).
fn preview_key(pair_id: &str) -> String {
    format!("preview_deletes:{pair_id}")
}

/// What that row names: the folders and the way they sync, as they were for the preview. NULL, which
/// matches nothing, without a Drive folder.
const PREVIEWED: &str = "(method || '|' || drive_folder_id || '|' || local_root)";

/// Drops what says that Drive was added to a pair beside its devices.
pub(crate) fn forget_drive_marks(conn: &rusqlite::Connection, pair_id: &str) -> Result<()> {
    for key in [drive_waits_key(pair_id), first_drive_key(pair_id)] {
        conn.execute("DELETE FROM settings WHERE key = ?1", [key])?;
    }
    Ok(())
}

/// What this device recorded about the Drive side of a pair: the baseline, the vault's version and
/// orphan records, conflicts, and a stopped plan.
const DRIVE_TABLES: [&str; 5] = [
    "file_state",
    "vault_versions",
    "vault_orphans",
    "conflicts",
    "blocked_plans",
];

/// Drops a pair's rows in `tables` and its resumable uploads.
fn forget(conn: &rusqlite::Connection, pair_id: &str, tables: &[&str]) -> Result<()> {
    for table in tables {
        conn.execute(&format!("DELETE FROM {table} WHERE pair_id = ?1"), [pair_id])?;
    }
    // Session keys are `pair|key|md5` (wasl-engine's executor).
    conn.execute(
        "DELETE FROM upload_sessions WHERE substr(session_key, 1, length(?1) + 1) = ?1 || '|'",
        [pair_id],
    )?;
    Ok(())
}

fn lines(v: &[String]) -> String {
    v.join("\n")
}

fn unlines(s: String) -> Vec<String> {
    s.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect()
}

fn corrupt(what: &str, value: &str) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(Box::new(StoreError::Corrupt(format!("{what} {value:?}"))))
}

fn from_row(r: &Row<'_>) -> rusqlite::Result<Pair> {
    let storage: String = r.get(4)?;
    let route: String = r.get(8)?;
    let reach: String = r.get(9)?;
    let method: String = r.get(10)?;
    let policy: String = r.get(11)?;
    let conditions: String = r.get(15)?;
    let docs: String = r.get(24)?;
    let presets: String = r.get(28)?;
    let last_status: Option<String> = r.get(35)?;
    let last_kind: Option<String> = r.get(37)?;
    Ok(Pair {
        id: r.get(0)?,
        name: r.get(1)?,
        account_id: r.get(2)?,
        local_root: r.get(3)?,
        storage_mode: if storage == "saf" {
            StorageMode::Saf
        } else {
            StorageMode::Files
        },
        drive_folder_id: r.get(5)?,
        remote_path: r.get(6)?,
        drive_id: r.get(7)?,
        route: match route.as_str() {
            "drive" => Route::Drive,
            "drive_and_devices" => Route::DriveAndDevices,
            "devices" => Route::Devices,
            other => return Err(corrupt("route", other)),
        },
        reach: if reach == "lan_and_internet" {
            Reach::LanAndInternet
        } else {
            Reach::Lan
        },
        find_by: r.get::<_, String>(43)?.into(),
        method: parse_mode(&method).ok_or_else(|| corrupt("method", &method))?,
        conflict_policy: parse_policy(&policy).ok_or_else(|| corrupt("policy", &policy))?,
        enabled: r.get(12)?,
        paused: r.get(13)?,
        pause_reason: r.get(14)?,
        conditions: serde_json::from_str(&conditions).unwrap_or_default(),
        include_patterns: unlines(r.get(16)?),
        exclude_patterns: unlines(r.get(17)?),
        excluded_subfolders: unlines(r.get(18)?),
        sync_hidden: r.get(19)?,
        size_limit: to_u64(r.get(20)?),
        propagate_deletions: r.get(21)?,
        mass_delete_guard: r.get(22)?,
        docs_export: r.get(23)?,
        docs_format: if docs == "PDF" {
            DocsFormat::Pdf
        } else {
            DocsFormat::Office
        },
        preserve_mtime: r.get(25)?,
        vault_id: r.get(26)?,
        honor_gitignore: r.get(27)?,
        presets: serde_json::from_str(&presets).unwrap_or_default(),
        interval_minutes: r.get::<_, i64>(29)?.clamp(0, i64::from(u32::MAX)) as u32,
        instant_sync: r.get(30)?,
        created_at: r.get(31)?,
        updated_at: r.get(32)?,
        status: PairStatus {
            last_run_at: r.get(33)?,
            last_success_at: r.get(34)?,
            last_status: last_status.as_deref().and_then(RunStatus::parse),
            last_error: r.get(36)?,
            last_error_kind: last_kind.as_deref().and_then(ErrorKind::parse),
            consecutive_failures: r.get::<_, i64>(38)?.clamp(0, i64::from(u32::MAX)) as u32,
            pending_approval: r.get(39)?,
            approve_once: r.get(40)?,
            hold_for_preview: r.get(41)?,
            drive_waits: r.get("drive_waits")?,
        },
        ordered_rules: r.get::<_, Option<String>>(42)?.map(unlines),
    })
}

/// Whether saving `after` over `before` points the pair at other files: another folder on this
/// device, another Google account, Drive folder or shared drive, or another vault. Such a pair
/// starts over like a new one: its sync state is dropped and it waits for its preview
/// (`Store::update_pair`), since comparing the new folder with the old one's baseline would read
/// every old file as deleted. A new name, method or schedule keeps the state.
pub fn repointed(before: &Pair, after: &Pair) -> bool {
    wasl_core::paths::comparable(&before.local_root) != wasl_core::paths::comparable(&after.local_root)
        || (
            &before.account_id,
            &before.drive_folder_id,
            &before.drive_id,
            &before.vault_id,
        ) != (
            &after.account_id,
            &after.drive_folder_id,
            &after.drive_id,
            &after.vault_id,
        )
}

/// The settings row holding a pair's folder size. A row of `settings`, not a column, so a build
/// without it opens the database unchanged.
pub(crate) fn folder_bytes_key(pair_id: &str) -> String {
    format!("folder_bytes:{pair_id}")
}

impl Store {
    /// Creates a pair with its options and status.
    pub fn create_pair(&self, p: &Pair) -> Result<()> {
        self.ensure_account(p)?;
        self.conn.execute(
            &format!("INSERT INTO pairs ({COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13,
                ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30, ?31, ?32,
                ?33, ?34, ?35, ?36, ?37, ?38, ?39, ?40, ?41, ?42, ?43, ?44)"),
            rusqlite::params_from_iter(values(p)),
        )?;
        Ok(())
    }

    /// Saves a pair's options (everything but its status). Returns whether the save pointed the
    /// pair at other files ([`repointed`]): another folder on this device, another Drive folder or
    /// vault. Such a pair starts its sync state over in the same transaction: the baseline, this
    /// device's index for other devices and what it read of theirs, chunk records, the vault's
    /// version and orphan records, resumable uploads, open conflicts and a stopped plan all
    /// described the old files. Without that, the next run would compare the new folder with the
    /// old one's baseline and read every old file as deleted (#94). Its share with other devices
    /// goes too: they still hold the old folder, and a share kept under the same pair would merge
    /// their old files into the new folder once the preview is approved. Sharing again offers the
    /// new folder. The pair is held for its preview, like a new pair. History, the bin and the
    /// op-log are kept. The next devices index starts above this one
    /// ([`Store::next_index_start`]), so other devices still read what this device indexes next;
    /// the old entries go without tombstones, so nothing is deleted on them.
    ///
    /// Every save goes through here, so no app can move a pair without the reset. A run in flight
    /// would write the old files' state back after it: the engine's `Engine::update_pair` refuses
    /// the move while the pair runs, and apps save through it.
    pub fn update_pair(&self, p: &Pair) -> Result<bool> {
        self.ensure_account(p)?;
        let tx = self.conn.unchecked_transaction()?;
        let before = tx
            .query_row(
                &format!("SELECT {} FROM pairs WHERE id = ?1", read_columns()),
                [&p.id],
                from_row,
            )
            .optional()?;
        let moved = before.as_ref().is_some_and(|b| repointed(b, p));
        let another_way = |b: &Pair| b.method != p.method || b.route != p.route;
        if moved || before.as_ref().is_some_and(another_way) {
            // A yes a dropped run left was to deletions on the other side, or in another folder. With the
            // devices alone nothing would come of it, and the files it is about would go on being held
            // without a word (#213).
            let kept = "id = ?1 AND EXISTS (SELECT 1 FROM settings WHERE key = 'kept_yes:' || pairs.id)";
            tx.execute(
                &format!("UPDATE pairs SET approve_once = 0 WHERE {kept}"),
                [&p.id],
            )?;
            // The same for a yes to Drive's question that no run has begun with.
            let asks = crate::device_holds::drive_asks(&tx, &p.id)?;
            if asks {
                tx.execute("UPDATE pairs SET approve_once = 0 WHERE id = ?1", [&p.id])?;
            }
            if !moved && p.route == Route::Devices {
                crate::device_holds::ask_here_instead_of_drive(&tx, &p.id)?;
                if asks {
                    // Left there, it would hide the devices' own question, and take the answer to it.
                    tx.execute("DELETE FROM blocked_plans WHERE pair_id = ?1", [&p.id])?;
                    tx.execute("UPDATE pairs SET pending_approval = 0 WHERE id = ?1", [&p.id])?;
                }
            }
            crate::device_holds::forget_kept_yes(&tx, &p.id)?;
        }
        if !moved {
            save_options(&tx, p)?;
            if p.route != Route::DriveAndDevices {
                forget_drive_marks(&tx, &p.id)?;
            }
            let waited = |b: &Pair| b.status.hold_for_preview && b.status.drive_waits;
            if p.route == Route::Devices && before.as_ref().is_some_and(waited) {
                // Only the Drive side waited, and it goes before it began: the pair is again what it
                // was before Drive was added. Drive chosen again later is new, and waits again.
                tx.execute(
                    "UPDATE pairs SET account_id = NULL, drive_folder_id = NULL, drive_id = NULL,
                        remote_path = '', vault_id = NULL,
                        hold_for_preview = 0, pending_approval = 0, approve_once = 0
                     WHERE id = ?1",
                    [&p.id],
                )?;
            }
            tx.commit()?;
            return Ok(false);
        }
        let shared: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM pair_shares WHERE pair_id = ?1)",
            [&p.id],
            |r| r.get(0),
        )?;
        let mut p = p.clone();
        if shared && p.route != Route::Drive && p.drive_folder_id.is_some() {
            // Like stopping a share by hand: a pair that also syncs with Drive keeps doing that. A
            // device-only pair stays one (a pair with no Drive folder can't have the Drive route,
            // wasl-pairs): its preview lifts the hold and it waits to be shared again.
            p.route = Route::Drive;
        }
        save_options(&tx, &p)?;
        forget(&tx, &p.id, &DRIVE_TABLES)?;
        forget(
            &tx,
            &p.id,
            &[
                "device_index",
                "device_index_meta",
                "device_holds",
                "device_held",
                "peer_progress",
                "device_news",
                "chunk_lists",
                "chunks",
                "ignore_hits",
                "pair_shares",
                "pair_share_devices",
            ],
        )?;
        forget_drive_marks(&tx, &p.id)?;
        tx.execute(
            "UPDATE pairs SET hold_for_preview = 1, pending_approval = 0, approve_once = 0 WHERE id = ?1",
            [&p.id],
        )?;
        tx.execute("DELETE FROM settings WHERE key = ?1", [folder_bytes_key(&p.id)])?;
        crate::devices::forget_what_peers_have(&tx, &p.id)?;
        tx.commit()?;
        Ok(true)
    }

    /// Adds a Drive side to a pair that syncs with devices only: saves `p`'s account, Drive folder
    /// and vault, and its route. Nothing of the devices side is touched: the folder, the share and
    /// its device list, this device's index and what it read of the others' stay, so the devices
    /// go on as before and nothing is sent again.
    ///
    /// The Drive side starts with no record (one left from an earlier Drive folder would read every
    /// old file as deleted) and waits for its preview. The devices side waits with it only where it
    /// was waiting already, or where the pair isn't shared. A pair that isn't shared takes the
    /// Drive route, as one that stops being shared does; sharing it adds devices again.
    pub fn add_drive(&self, p: &Pair) -> Result<()> {
        self.ensure_account(p)?;
        let tx = self.conn.unchecked_transaction()?;
        let before = tx.query_row(
            &format!("SELECT {} FROM pairs WHERE id = ?1", read_columns()),
            [&p.id],
            from_row,
        )?;
        let shared: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM pair_shares WHERE pair_id = ?1)",
            [&p.id],
            |r| r.get(0),
        )?;
        let route = if shared {
            Route::DriveAndDevices
        } else {
            Route::Drive
        };
        tx.execute(
            "UPDATE pairs SET account_id = ?2, drive_folder_id = ?3, drive_id = ?4, remote_path = ?5,
                vault_id = ?6, route = ?7, updated_at = ?8,
                hold_for_preview = 1, pending_approval = 0, approve_once = 0
             WHERE id = ?1",
            params![
                p.id,
                p.account_id,
                p.drive_folder_id,
                p.drive_id,
                p.remote_path,
                p.vault_id,
                route.as_str(),
                p.updated_at,
            ],
        )?;
        forget(&tx, &p.id, &DRIVE_TABLES)?;
        let key = drive_waits_key(&p.id);
        tx.execute("DELETE FROM settings WHERE key = ?1", [&key])?;
        if shared {
            tx.execute(
                "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, '1')",
                [first_drive_key(&p.id)],
            )?;
        }
        if shared && !before.status.waits_for_preview() {
            self.mark_drive_waits(&p.id)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Only the Drive side of the pair waits for its preview, while the pair is held for one: it goes on
    /// syncing with its devices ([`PairStatus::drive_waits`]). Says nothing of a pair without a share.
    pub fn mark_drive_waits(&self, pair_id: &str) -> Result<()> {
        self.conn.execute(
            &format!(
                "INSERT OR REPLACE INTO settings (key, value) SELECT ?2, {DRIVE_WAITS_FOR} FROM pairs
                 WHERE id = ?1 AND {DRIVE_WAITS_FOR} IS NOT NULL"
            ),
            [pair_id, &drive_waits_key(pair_id)],
        )?;
        Ok(())
    }

    /// Keeps what the last preview of a pair would delete, also over a restart: its start is a yes to that
    /// and to nothing else. A row of `settings`, as for a Drive side that waits.
    pub fn note_preview(&self, pair_id: &str, deletes: &HashSet<String>) -> Result<()> {
        match self.previewed_as(pair_id)? {
            Some(of) => {
                let row = serde_json::to_string(&(of, deletes)).expect("names are JSON");
                self.set_setting(&preview_key(pair_id), &row)
            }
            None => self.forget_preview(pair_id),
        }
    }

    pub fn forget_preview(&self, pair_id: &str) -> Result<()> {
        self.remove_setting(&preview_key(pair_id))
    }

    /// What the last preview of the pair, as it is now, would delete ([`Store::note_preview`]). `None` when
    /// that isn't known.
    pub fn previewed(&self, pair_id: &str) -> Result<Option<HashSet<String>>> {
        let row = self.setting(&preview_key(pair_id))?;
        let row = row.and_then(|r| serde_json::from_str::<(String, HashSet<String>)>(&r).ok());
        let now = self.previewed_as(pair_id)?;
        Ok(row.filter(|(of, _)| now.as_ref() == Some(of)).map(|(_, d)| d))
    }

    /// The folders and the direction a preview is of.
    fn previewed_as(&self, pair_id: &str) -> Result<Option<String>> {
        let of = self
            .conn
            .query_row(
                &format!("SELECT {PREVIEWED} FROM pairs WHERE id = ?1"),
                [pair_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(of.flatten())
    }

    /// Whether Drive was added to a pair that syncs with devices ([`Store::add_drive`]) and no run
    /// has brought the whole folder in line with Drive yet. Its other devices hold the same files,
    /// and may be putting them on Drive at the same time.
    pub fn first_drive_sync(&self, pair_id: &str) -> Result<bool> {
        Ok(self.setting(&first_drive_key(pair_id))?.is_some())
    }

    /// A run brought the whole folder in line with Drive ([`Store::first_drive_sync`]).
    pub fn end_first_drive_sync(&self, pair_id: &str) -> Result<()> {
        self.remove_setting(&first_drive_key(pair_id))?;
        Ok(())
    }

    /// Bytes in the pair's folder at its last sync, as stored when that run ended
    /// ([`Store::store_folder_bytes`]), so every status answer can carry it without adding up
    /// every file. With nothing stored (before the first run ends, or a pair synced by an older
    /// build) it is added up here, and not kept: only the end of a run stores it. None before
    /// the first sync.
    pub fn folder_bytes(&self, pair_id: &str) -> Result<Option<u64>> {
        match self
            .setting(&folder_bytes_key(pair_id))?
            .and_then(|v| v.parse().ok())
        {
            Some(bytes) => Ok(Some(bytes)),
            None => self.sum_folder_bytes(pair_id),
        }
    }

    /// Works the folder's size out and stores it for [`Store::folder_bytes`]: the sizes the
    /// pair's baseline records for this device's side, or the devices index for a pair that only
    /// syncs with devices. Called when a run ends, and by device sync, which records no run of its
    /// own for a pair that also syncs with Drive.
    pub fn store_folder_bytes(&self, pair_id: &str) -> Result<Option<u64>> {
        let bytes = self.sum_folder_bytes(pair_id)?;
        match bytes {
            Some(b) => self.set_setting(&folder_bytes_key(pair_id), &b.to_string())?,
            None => self.remove_setting(&folder_bytes_key(pair_id))?,
        }
        Ok(bytes)
    }

    fn sum_folder_bytes(&self, pair_id: &str) -> Result<Option<u64>> {
        let (rows, bytes): (i64, i64) = self.conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(CASE WHEN is_dir = 0 THEN size END), 0)
             FROM file_state WHERE pair_id = ?1 AND side = ?2",
            params![pair_id, SIDE_LOCAL],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if rows > 0 {
            return Ok(Some(to_u64(bytes)));
        }
        let (rows, bytes): (i64, i64) = self.conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(CASE WHEN is_dir = 0 THEN local_size END), 0)
             FROM device_index WHERE pair_id = ?1 AND deleted = 0 AND seq > 0",
            [pair_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok((rows > 0).then(|| to_u64(bytes)))
    }

    /// What the last run that carried out its plan (a success or a partial run) left alone on
    /// purpose: the planner's skips (names Drive or this device can't hold, files over the size
    /// limit, and the like) and what the ignore rules left out ([`crate::RunStats::ignored`]).
    /// Runs that stopped, failed or were blocked never finished a plan and don't count. None
    /// before such a run, or when its stats can't be read.
    pub fn last_skipped(&self, pair_id: &str) -> Result<Option<u32>> {
        let stats: Option<String> = self
            .conn
            .query_row(
                "SELECT stats_json FROM runs WHERE pair_id = ?1 AND status IN ('SUCCESS', 'PARTIAL')
                 ORDER BY started_at DESC, rowid DESC LIMIT 1",
                [pair_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(stats.and_then(|s| {
            serde_json::from_str::<crate::RunStats>(&s)
                .ok()
                .map(|st| st.skipped.saturating_add(st.ignored))
        }))
    }

    /// A pair names its Google account; make sure the account row exists (its email may come later).
    fn ensure_account(&self, p: &Pair) -> Result<()> {
        if let Some(a) = &p.account_id {
            self.conn
                .execute("INSERT OR IGNORE INTO accounts (id, email) VALUES (?1, ?1)", [a])?;
        }
        Ok(())
    }

    pub fn get_pair(&self, id: &str) -> Result<Option<Pair>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {} FROM pairs WHERE id = ?1", read_columns()),
                [id],
                from_row,
            )
            .optional()?)
    }

    pub fn list_pairs(&self) -> Result<Vec<Pair>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {} FROM pairs ORDER BY created_at, name",
            read_columns()
        ))?;
        let rows = stmt.query_map([], from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Removes a pair and everything that belongs to it (baseline, runs…), unless an
    /// agent's changeset on it is open or held: its rows would go with the pair, and a pair made
    /// again on the same folders would sync the agent's files with no hold (security review M1,
    /// #134). The check is part of the delete statement, so nothing can open a changeset between
    /// the two.
    ///
    /// Its files in this device's bin stay there for their time, and where they go back to is kept
    /// beside them ([`Store::bin_pair`]), also when the bin has none: a file on its way there as the
    /// pair goes still arrives. What is in Drive's bin is left to Drive: the account may go next.
    ///
    /// Other devices' offers of the same folder count as declined.
    pub fn delete_pair(&self, pair_id: &str) -> Result<()> {
        let share = self.share_id(pair_id)?;
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO removed_pairs (id, name, local_root, storage_mode)
             SELECT id, name, local_root, storage_mode FROM pairs WHERE id = ?1",
            [pair_id],
        )?;
        let deleted = tx.execute(
            "DELETE FROM pairs WHERE id = ?1 AND NOT EXISTS (
                 SELECT 1 FROM agent_changesets WHERE pair_id = ?1 AND status IN ('open', 'held'))",
            [pair_id],
        )?;
        if deleted == 0 && self.pair_has_agent_changes(pair_id)? {
            return Err(StoreError::AgentChangesPending);
        }
        tx.execute(
            "DELETE FROM trash WHERE pair_id = ?1 AND side = ?2",
            [pair_id, crate::SIDE_DRIVE],
        )?;
        tx.commit()?;
        if let Some(share) = share {
            self.decline_offers_of(&share)?;
        }
        self.remove_setting(&folder_bytes_key(pair_id))?;
        self.forget_preview(pair_id)?;
        self.drop_kept_yes(pair_id)?;
        crate::devices::forget_what_peers_have(&self.conn, pair_id)?;
        forget_drive_marks(&self.conn, pair_id)
    }

    /// Whether an agent's changeset on the pair is open or held.
    pub fn pair_has_agent_changes(&self, pair_id: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM agent_changesets
                             WHERE pair_id = ?1 AND status IN ('open', 'held'))",
            [pair_id],
            |r| r.get(0),
        )?)
    }

    pub fn set_paused(&self, pair_id: &str, paused: bool, reason: Option<&str>) -> Result<()> {
        self.conn.execute(
            "UPDATE pairs SET paused = ?2, pause_reason = ?3 WHERE id = ?1",
            params![pair_id, paused, if paused { reason } else { None }],
        )?;
        Ok(())
    }

    /// Marks the pair's next run as approved, leaving the rest of its status as it is.
    pub fn set_approve_once(&self, pair_id: &str) -> Result<()> {
        let new = self.conn.execute(
            "UPDATE pairs SET approve_once = 1 WHERE id = ?1 AND approve_once = 0",
            [pair_id],
        )?;
        if new > 0 {
            self.drop_kept_yes(pair_id)?;
        }
        Ok(())
    }

    /// Takes back a yes no run has used up yet, leaving the rest of the pair's status as it is.
    pub fn take_approval_back(&self, pair_id: &str) -> Result<()> {
        self.conn
            .execute("UPDATE pairs SET approve_once = 0 WHERE id = ?1", [pair_id])?;
        self.drop_kept_yes(pair_id)
    }

    /// The person's yes to the stop that is shown; `stop`: which one they saw ([`Store::shown_id`]). Returns
    /// whether that is still the one, otherwise nothing is approved. One between devices is answered for
    /// its own files; Drive's part of the folder gets no approval from that. Without a stop there is
    /// nothing to say yes to but the start of a folder that waits for its preview.
    pub fn approve_shown(&self, pair_id: &str, stop: Option<&str>) -> Result<bool> {
        if stop.is_some() && self.shown_id(pair_id)?.as_deref() != stop {
            return Ok(false);
        }
        let Some(pair) = self.get_pair(pair_id)? else {
            return Ok(true);
        };
        if self.device_holds(pair_id)?.shown.is_some() {
            if !self.answer_device_holds(pair_id, crate::Answer::Approve)? {
                return Ok(stop.is_none());
            }
            if pair.route == Route::Devices {
                self.set_approve_once(pair_id)?;
            } else {
                self.conn
                    .execute("UPDATE pairs SET pending_approval = 0 WHERE id = ?1", [pair_id])?;
                self.delete_blocked_plan(pair_id)?;
            }
        } else if pair.status.hold_for_preview || self.blocked_plan(pair_id)?.is_some() {
            self.set_approve_once(pair_id)?;
        }
        Ok(true)
    }

    /// Takes back the start of a Drive side that waits for its turn
    /// ([`wasl_proto::PairStatus::drive_start_waits`]); it waits for its preview again.
    pub fn drop_waiting_start(&self, pair_id: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE pairs SET approve_once = 0 WHERE id = ?1 AND hold_for_preview = 1
                AND EXISTS (SELECT 1 FROM settings WHERE key = ?2)",
            [pair_id, &drive_waits_key(pair_id)],
        )?;
        Ok(())
    }

    /// Writes a pair's status (the engine's view after a run or a guard decision).
    /// Sets only a pair's route, for sharing and unsharing: no folder changes, so no reset.
    pub fn set_pair_route(&self, pair_id: &str, route: Route) -> Result<()> {
        self.conn.execute(
            "UPDATE pairs SET route = ?2 WHERE id = ?1",
            params![pair_id, route.as_str()],
        )?;
        Ok(())
    }

    /// The pair's folder is there again, and the run for it waits for something else (another device, its
    /// conditions): a last run that couldn't find the folder no longer speaks for the pair. Until the
    /// next one the pair would go on saying that the folder is gone. Returns whether it did.
    pub fn folder_is_back(&self, id: &str) -> Result<bool> {
        let Some(mut st) = self.get_pair(id)?.map(|p| p.status) else {
            return Ok(false);
        };
        if st.last_status != Some(RunStatus::Failed) || st.last_error_kind != Some(ErrorKind::FolderMissing) {
            return Ok(false);
        }
        st.last_status = Some(RunStatus::Skipped);
        st.last_error = None;
        st.last_error_kind = None;
        st.consecutive_failures = 0;
        self.set_pair_status(id, &st)?;
        Ok(true)
    }

    pub fn set_pair_status(&self, pair_id: &str, s: &PairStatus) -> Result<()> {
        self.conn.execute(
            "UPDATE pairs SET last_run_at = ?2, last_success_at = ?3, last_status = ?4, last_error = ?5,
                last_error_kind = ?6, consecutive_failures = ?7, pending_approval = ?8, approve_once = ?9,
                hold_for_preview = ?10
             WHERE id = ?1",
            params![
                pair_id,
                s.last_run_at,
                s.last_success_at,
                s.last_status.map(RunStatus::as_str),
                s.last_error,
                s.last_error_kind.map(ErrorKind::as_str),
                s.consecutive_failures,
                s.pending_approval,
                s.approve_once,
                s.hold_for_preview,
            ],
        )?;
        if !s.approve_once {
            self.drop_kept_yes(pair_id)?;
        }
        if !(s.hold_for_preview && s.drive_waits) {
            self.remove_setting(&drive_waits_key(pair_id))?;
        }
        Ok(())
    }

    /// Saves the plan a guard stopped, for the "Needs you" screen.
    pub fn put_blocked_plan(&self, pair_id: &str, reason: &str, summary_json: &str, at: i64) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO blocked_plans (pair_id, reason, summary_json, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![pair_id, reason, summary_json, at],
        )?;
        Ok(())
    }

    /// (reason, summary JSON, created at) of the stopped plan.
    pub fn blocked_plan(&self, pair_id: &str) -> Result<Option<(String, String, i64)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT reason, summary_json, created_at FROM blocked_plans WHERE pair_id = ?1",
                [pair_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?)
    }

    pub fn delete_blocked_plan(&self, pair_id: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM blocked_plans WHERE pair_id = ?1", [pair_id])?;
        Ok(())
    }
}

/// Writes the options columns of `pairs` (everything but the status) from `p`.
fn save_options(conn: &rusqlite::Connection, p: &Pair) -> Result<()> {
    let mut v = values(p);
    // After the options come the status, then the ordered rules (`None` keeps the stored ones) and
    // the way the devices find each other.
    let last = v.split_off(v.len() - 2);
    v.truncate(33);
    v.extend(last);
    conn.execute(
        "UPDATE pairs SET name = ?2, account_id = ?3, local_root = ?4, storage_mode = ?5, drive_folder_id = ?6,
            remote_path = ?7, drive_id = ?8, route = ?9, reach = ?10, method = ?11, conflict_policy = ?12,
            enabled = ?13, paused = ?14, pause_reason = ?15, conditions_json = ?16, include_patterns = ?17,
            exclude_patterns = ?18, excluded_subfolders = ?19, sync_hidden = ?20, size_limit = ?21,
            propagate_deletions = ?22, mass_delete_guard = ?23, docs_export = ?24, docs_format = ?25,
            preserve_mtime = ?26, vault_id = ?27, gitignore = ?28, presets_json = ?29, interval_minutes = ?30,
            instant_sync = ?31, updated_at = ?33,
            ordered_rules = COALESCE(?34, ordered_rules), find_by = ?35
         WHERE id = ?1",
        rusqlite::params_from_iter(v),
    )?;
    Ok(())
}

fn values(p: &Pair) -> Vec<rusqlite::types::Value> {
    use rusqlite::types::Value::{self, Integer, Null, Text};
    let text = |s: &str| Text(s.to_owned());
    let opt = |s: &Option<String>| s.clone().map_or(Null, Text);
    let int = |n: i64| Integer(n);
    let flag = |b: bool| Integer(i64::from(b));
    let opt_int = |n: Option<i64>| n.map_or(Null, Integer);
    let s = &p.status;
    let v: Vec<Value> = vec![
        text(&p.id),
        text(&p.name),
        opt(&p.account_id),
        text(&p.local_root),
        text(p.storage_mode.as_str()),
        opt(&p.drive_folder_id),
        text(&p.remote_path),
        opt(&p.drive_id),
        text(p.route.as_str()),
        text(p.reach.as_str()),
        text(mode_str(p.method)),
        text(policy_str(p.conflict_policy)),
        flag(p.enabled),
        flag(p.paused),
        opt(&p.pause_reason),
        Text(serde_json::to_string(&p.conditions).unwrap_or_else(|_| "{}".into())),
        Text(lines(&p.include_patterns)),
        Text(lines(&p.exclude_patterns)),
        Text(lines(&p.excluded_subfolders)),
        flag(p.sync_hidden),
        int(to_i64(p.size_limit)),
        flag(p.propagate_deletions),
        flag(p.mass_delete_guard),
        flag(p.docs_export),
        text(if p.docs_format == DocsFormat::Pdf {
            "PDF"
        } else {
            "OFFICE"
        }),
        flag(p.preserve_mtime),
        opt(&p.vault_id),
        flag(p.honor_gitignore),
        Text(serde_json::to_string(&p.presets).unwrap_or_else(|_| "[]".into())),
        int(i64::from(p.interval_minutes)),
        flag(p.instant_sync),
        int(p.created_at),
        int(p.updated_at),
        opt_int(s.last_run_at),
        opt_int(s.last_success_at),
        s.last_status.map_or(Null, |x| text(x.as_str())),
        opt(&s.last_error),
        s.last_error_kind.map_or(Null, |x| text(x.as_str())),
        int(i64::from(s.consecutive_failures)),
        flag(s.pending_approval),
        flag(s.approve_once),
        flag(s.hold_for_preview),
        p.ordered_rules.as_deref().map_or(Null, |r| Text(lines(r))),
        text(p.find_by.as_str()),
    ];
    v
}
