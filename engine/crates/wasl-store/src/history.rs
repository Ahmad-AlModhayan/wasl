//! Run history (kept 90 days, SRS FR-B6) and conflicts.

use crate::{Result, Store, to_i64, to_u64};
use rusqlite::{OptionalExtension, Row, params};
use wasl_core::{ConflictPolicy, ErrorKind, RunStatus};

pub use wasl_proto::store::{ConflictRecord, EventLevel, RunEvent, RunRecord, RunStats};

fn run_from_row(r: &Row<'_>) -> rusqlite::Result<RunRecord> {
    let status: String = r.get(3)?;
    let stats: String = r.get(4)?;
    Ok(RunRecord {
        id: r.get(0)?,
        pair_id: r.get(1)?,
        trigger: r.get(2)?,
        status: RunStatus::parse(&status).unwrap_or(RunStatus::Failed),
        stats: serde_json::from_str(&stats).unwrap_or_default(),
        message: r.get(5)?,
        // A name this build doesn't know (written by a newer one) reads as no kind.
        error_kind: r.get::<_, Option<String>>(8)?.and_then(|k| ErrorKind::parse(&k)),
        started_at: r.get(6)?,
        ended_at: r.get(7)?,
    })
}

fn conflict_from_row(r: &Row<'_>) -> rusqlite::Result<ConflictRecord> {
    let policy: String = r.get(4)?;
    Ok(ConflictRecord {
        id: r.get(0)?,
        pair_id: r.get(1)?,
        key: r.get(2)?,
        detected_at: r.get(3)?,
        policy: crate::parse_policy(&policy).unwrap_or(ConflictPolicy::KeepBoth),
        local_copy_rel: r.get(5)?,
        remote_file_id: r.get(6)?,
        message: r.get(7)?,
        resolved: r.get(8)?,
        resolved_at: r.get(9)?,
    })
}

impl Store {
    pub fn start_run(&self, id: &str, pair_id: &str, trigger: &str, started_at: i64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO runs (id, pair_id, trigger, status, stats_json, started_at) VALUES (?1, ?2, ?3, 'RUNNING', '{}', ?4)",
            params![id, pair_id, trigger, started_at],
        )?;
        Ok(())
    }

    pub fn finish_run(
        &self,
        id: &str,
        status: RunStatus,
        stats: &RunStats,
        message: Option<&str>,
        ended_at: i64,
    ) -> Result<()> {
        self.finish_run_with_kind(id, status, stats, message, None, ended_at)
    }

    /// [`Store::finish_run`] for a run that failed, keeping the kind of its failure (issue #57).
    pub fn finish_run_with_kind(
        &self,
        id: &str,
        status: RunStatus,
        stats: &RunStats,
        message: Option<&str>,
        error_kind: Option<ErrorKind>,
        ended_at: i64,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE runs SET status = ?2, stats_json = ?3, message = ?4, ended_at = ?5, error_kind = ?6 WHERE id = ?1",
            params![
                id,
                status.as_str(),
                serde_json::to_string(stats).unwrap_or_else(|_| "{}".into()),
                message,
                ended_at,
                error_kind.map(ErrorKind::as_str)
            ],
        )?;
        // What the status line shows as the folder's size, whatever kind of run this was. Only
        // something to show: the run is recorded even when this can't be.
        let pair = self
            .conn
            .query_row("SELECT pair_id FROM runs WHERE id = ?1", [id], |r| {
                r.get::<_, String>(0)
            });
        if let Ok(pair) = pair
            && self.store_folder_bytes(&pair).is_err()
        {
            // Better added up again at the next status than left old.
            let _ = self.remove_setting(&crate::pairs::folder_bytes_key(&pair));
        }
        Ok(())
    }

    pub fn run(&self, id: &str) -> Result<Option<RunRecord>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, pair_id, trigger, status, stats_json, message, started_at, ended_at, error_kind FROM runs WHERE id = ?1",
                [id],
                run_from_row,
            )
            .optional()?)
    }

    /// Runs newest first; for one pair or all.
    pub fn runs(&self, pair_id: Option<&str>, limit: u32) -> Result<Vec<RunRecord>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, pair_id, trigger, status, stats_json, message, started_at, ended_at, error_kind FROM runs
             WHERE ?1 IS NULL OR pair_id = ?1 ORDER BY started_at DESC, rowid DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![pair_id, limit], run_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Closes runs left `RUNNING` by a process that died (SRS FR-B4).
    pub fn close_stale_runs(&self, message: &str, ended_at: i64) -> Result<usize> {
        // A run cut off part way moved files without storing the size: add it up again.
        let mut stale = self
            .conn
            .prepare("SELECT pair_id FROM runs WHERE status = 'RUNNING'")?;
        for pair in stale.query_map([], |r| r.get::<_, String>(0))? {
            self.remove_setting(&crate::pairs::folder_bytes_key(&pair?))?;
        }
        Ok(self.conn.execute(
            "UPDATE runs SET status = 'CANCELLED', message = ?1, ended_at = ?2 WHERE status = 'RUNNING'",
            params![message, ended_at],
        )?)
    }

    /// Appends events to a run's log, in order.
    pub fn append_events(&mut self, run_id: &str, events: &[RunEvent]) -> Result<()> {
        if events.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        let mut seq: i64 = tx.query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM run_events WHERE run_id = ?1",
            [run_id],
            |r| r.get(0),
        )?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO run_events (run_id, seq, level, key, message, at, action, detail, bytes)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )?;
            for e in events {
                seq += 1;
                stmt.execute(params![
                    run_id,
                    seq,
                    e.level.as_str(),
                    e.key,
                    e.message,
                    e.at,
                    e.action,
                    e.detail,
                    to_i64(e.bytes)
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn run_events(&self, run_id: &str) -> Result<Vec<RunEvent>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT at, level, action, key, message, detail, bytes FROM run_events WHERE run_id = ?1 ORDER BY seq",
        )?;
        let rows = stmt.query_map([run_id], |r| {
            let level: String = r.get(1)?;
            Ok(RunEvent {
                at: r.get(0)?,
                level: match level.as_str() {
                    "WARN" => EventLevel::Warn,
                    "ERROR" => EventLevel::Error,
                    _ => EventLevel::Info,
                },
                action: r.get(2)?,
                key: r.get(3)?,
                message: r.get(4)?,
                detail: r.get(5)?,
                bytes: to_u64(r.get(6)?),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Deletes runs (and their events) that started before `before` (SRS FR-B6: 90 days).
    pub fn prune_runs(&self, before: i64) -> Result<usize> {
        Ok(self.conn.execute(
            "DELETE FROM runs WHERE started_at < ?1 AND status != 'RUNNING'",
            [before],
        )?)
    }

    pub fn add_conflict(&self, c: &ConflictRecord) -> Result<()> {
        self.conn.execute(
            "INSERT INTO conflicts (id, pair_id, key, detected_at, policy, local_copy_rel, remote_file_id, message, resolved, resolved_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                c.id,
                c.pair_id,
                c.key,
                c.detected_at,
                crate::policy_str(c.policy),
                c.local_copy_rel,
                c.remote_file_id,
                c.message,
                c.resolved,
                c.resolved_at
            ],
        )?;
        Ok(())
    }

    /// Open conflicts, newest first; for one pair or all.
    pub fn open_conflicts(&self, pair_id: Option<&str>) -> Result<Vec<ConflictRecord>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, pair_id, key, detected_at, policy, local_copy_rel, remote_file_id, message, resolved, resolved_at
             FROM conflicts WHERE resolved = 0 AND (?1 IS NULL OR pair_id = ?1) ORDER BY detected_at DESC, id",
        )?;
        let rows = stmt.query_map([pair_id], conflict_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn resolve_conflict(&self, id: &str, at: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE conflicts SET resolved = 1, resolved_at = ?2 WHERE id = ?1",
            params![id, at],
        )?;
        Ok(())
    }
}
