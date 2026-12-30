//! Run history (kept 90 days, SRS FR-B6) and conflicts.

use crate::{LogValue, Result, Store, to_i64, to_u64};
use rusqlite::{OptionalExtension, Row, params};
use wasl_core::{ConflictPolicy, ErrorKind, RunStatus};

pub use wasl_proto::store::{ConflictRecord, EventLevel, RunEvent, RunRecord, RunStats};

/// Which files of a conflict between devices are in the folder.
#[derive(Debug, Clone, Copy)]
pub struct ConflictFiles {
    pub original: bool,
    pub copy: bool,
    /// The other version was deleted elsewhere before it came.
    pub original_deleted: bool,
}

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
        words: None,
    })
}

pub(crate) fn conflict_from_row(r: &Row<'_>) -> rusqlite::Result<ConflictRecord> {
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
        between_devices: r.get(10)?,
        other_device: r.get(11)?,
    })
}

/// The trigger as one of its fixed words.
fn trigger_word(trigger: &str) -> &'static str {
    [
        "manual",
        "preview",
        "schedule",
        "instant",
        "automation",
        "restore",
    ]
    .into_iter()
    .find(|w| *w == trigger)
    .unwrap_or("other")
}

impl Store {
    pub fn start_run(&self, id: &str, pair_id: &str, trigger: &str, started_at: i64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO runs (id, pair_id, trigger, status, stats_json, started_at) VALUES (?1, ?2, ?3, 'RUNNING', '{}', ?4)",
            params![id, pair_id, trigger, started_at],
        )?;
        if let Some(log) = self.log() {
            log.event(
                "run.start",
                &[
                    ("folder", LogValue::folder(pair_id)),
                    ("trigger", LogValue::Word(trigger_word(trigger))),
                ],
            );
        }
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
        // A log line that can't be made never fails a run that is already recorded.
        let _ = self.log_run_end(id, status, stats, error_kind, ended_at);
        Ok(())
    }

    /// The run's end as the log has it: counts and fixed words, never its message, which can
    /// name files.
    fn log_run_end(
        &self,
        id: &str,
        status: RunStatus,
        stats: &RunStats,
        error_kind: Option<ErrorKind>,
        ended_at: i64,
    ) -> Result<()> {
        let Some(log) = self.log() else {
            return Ok(());
        };
        let run = self
            .conn
            .query_row("SELECT pair_id, started_at FROM runs WHERE id = ?1", [id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })
            .optional()?;
        let Some((pair_id, started_at)) = run else {
            return Ok(());
        };
        let count = |n: u32| LogValue::Num(u64::from(n));
        log.event(
            "run.end",
            &[
                ("folder", LogValue::folder(&pair_id)),
                ("status", LogValue::Word(status.as_str())),
                (
                    "error",
                    LogValue::Word(error_kind.map_or("none", ErrorKind::as_str)),
                ),
                (
                    "ms",
                    LogValue::Num(u64::try_from(ended_at - started_at).unwrap_or(0)),
                ),
                ("up", count(stats.uploaded)),
                ("down", count(stats.downloaded)),
                ("exported", count(stats.exported)),
                ("deleted_here", count(stats.deleted_local)),
                ("deleted_there", count(stats.deleted_remote)),
                ("conflicts", count(stats.conflicts)),
                ("skipped", count(stats.skipped)),
                ("errors", count(stats.errors)),
                ("bytes_up", LogValue::Num(stats.bytes_up)),
                ("bytes_down", LogValue::Num(stats.bytes_down)),
            ],
        );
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

    /// [`Store::runs`] without the checks that changed nothing: a run the person didn't start (not
    /// a sync, a preview or a restore of theirs) that ended as success or skipped with every count at zero. Running ones stay. The limit
    /// counts what is left. The first good check of a folder after a run that did not succeed stays
    /// too, being what ended the problem (#195); a skipped run says nothing either way.
    pub fn notable_runs(&self, pair_id: Option<&str>, limit: u32) -> Result<Vec<RunRecord>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, pair_id, trigger, status, stats_json, message, started_at, ended_at, error_kind FROM runs
             WHERE (?1 IS NULL OR pair_id = ?1) AND NOT (
                 status IN ('SUCCESS', 'SKIPPED') AND trigger NOT IN ('manual', 'preview', 'restore')
                 AND COALESCE(json_extract(stats_json, '$.uploaded'), 0) = 0
                 AND COALESCE(json_extract(stats_json, '$.downloaded'), 0) = 0
                 AND COALESCE(json_extract(stats_json, '$.exported'), 0) = 0
                 AND COALESCE(json_extract(stats_json, '$.deleted_local'), 0) = 0
                 AND COALESCE(json_extract(stats_json, '$.deleted_remote'), 0) = 0
                 AND COALESCE(json_extract(stats_json, '$.conflicts'), 0) = 0
                 AND COALESCE(json_extract(stats_json, '$.errors'), 0) = 0
                 AND COALESCE(json_extract(stats_json, '$.renamed'), 0) = 0
                 AND COALESCE(json_extract(stats_json, '$.folders'), 0) = 0
                 AND COALESCE(json_extract(stats_json, '$.changed_here'), 0) = 0
                 AND NOT (status = 'SUCCESS' AND COALESCE((
                     SELECT e.status FROM runs e
                     WHERE e.pair_id = runs.pair_id AND e.status NOT IN ('SKIPPED', 'RUNNING')
                       AND (e.started_at, e.rowid) < (runs.started_at, runs.rowid)
                     ORDER BY e.started_at DESC, e.rowid DESC LIMIT 1
                 ), 'SUCCESS') != 'SUCCESS'))
             ORDER BY started_at DESC, rowid DESC LIMIT ?2",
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
                "INSERT INTO run_events (run_id, seq, level, key, message, at, action, detail, bytes, from_device, moved_from)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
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
                    to_i64(e.bytes),
                    e.from_device,
                    e.moved_from
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn run_events(&self, run_id: &str) -> Result<Vec<RunEvent>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT at, level, action, key, message, detail, bytes, from_device, moved_from
             FROM run_events WHERE run_id = ?1 ORDER BY seq",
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
                words: None,
                from_device: r.get(7)?,
                moved_from: r.get(8)?,
            }
            .worded())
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

    /// A small step of removing the runs that started before `before`, with their events, for a
    /// service that goes on using the database: at most `rows` rows in one go. Says whether more are
    /// left. What a folder's status reads stays, however old: its latest runs, and the last one that
    /// went through ([`Store::last_skipped`]).
    pub fn prune_runs_step(&self, before: i64, rows: u32) -> Result<bool> {
        let tx = self.conn.unchecked_transaction()?;
        let pairs: Vec<String> = tx
            .prepare_cached("SELECT DISTINCT pair_id FROM runs")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut room = i64::from(rows);
        for pair in pairs {
            let old: Vec<String> = tx
                .prepare_cached(
                    "SELECT id FROM runs WHERE pair_id = ?1 AND started_at < ?2 AND status != 'RUNNING'
                        AND rowid NOT IN (SELECT rowid FROM runs WHERE pair_id = ?1
                                          ORDER BY started_at DESC, rowid DESC LIMIT ?3)
                        AND rowid NOT IN (SELECT rowid FROM runs
                                          WHERE pair_id = ?1 AND status IN ('SUCCESS', 'PARTIAL')
                                          ORDER BY started_at DESC, rowid DESC LIMIT 1)
                     ORDER BY started_at LIMIT ?4",
                )?
                .query_map(
                    params![pair, before, wasl_proto::status::LAST_RUNS as i64, room],
                    |r| r.get(0),
                )?
                .collect::<rusqlite::Result<_>>()?;
            for id in old {
                // A run can have many thousands of events: they go over several steps, the run last.
                room -= tx.execute(
                    "DELETE FROM run_events WHERE rowid IN
                        (SELECT rowid FROM run_events WHERE run_id = ?1 LIMIT ?2)",
                    params![id, room],
                )? as i64;
                if room > 0 {
                    room -= tx.execute("DELETE FROM runs WHERE id = ?1", [&id])? as i64;
                }
                if room <= 0 {
                    tx.commit()?;
                    return Ok(true);
                }
            }
        }
        tx.commit()?;
        Ok(false)
    }

    pub fn add_conflict(&self, c: &ConflictRecord) -> Result<()> {
        self.conn.execute(
            "INSERT INTO conflicts (id, pair_id, key, detected_at, policy, local_copy_rel, remote_file_id, message, resolved, resolved_at,
                                    between_devices, other_device)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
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
                c.resolved_at,
                c.between_devices,
                c.other_device
            ],
        )?;
        Ok(())
    }

    /// Open conflicts, newest first; for one pair or all.
    pub fn open_conflicts(&self, pair_id: Option<&str>) -> Result<Vec<ConflictRecord>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, pair_id, key, detected_at, policy, local_copy_rel, remote_file_id, message, resolved, resolved_at,
                    between_devices, other_device
             FROM conflicts WHERE resolved = 0 AND (?1 IS NULL OR pair_id = ?1) ORDER BY detected_at DESC, id",
        )?;
        let rows = stmt.query_map([pair_id], conflict_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Records a conflict between devices: `awaited` is the version vector of the other version, which is
    /// still to come.
    pub fn add_device_conflict(&self, c: &ConflictRecord, awaited: &str) -> Result<()> {
        self.add_conflict(c)?;
        self.conn.execute(
            "UPDATE conflicts SET awaited = ?2 WHERE id = ?1",
            [c.id.as_str(), awaited],
        )?;
        // The version that has the name goes to a copy now: for an earlier conflict about the same file, too,
        // the one that gets the name is on its way.
        self.conn.execute(
            "UPDATE conflicts SET both_here = 0
             WHERE pair_id = ?1 AND key = ?2 AND between_devices = 1 AND resolved = 0",
            [c.pair_id.as_str(), c.key.as_str()],
        )?;
        Ok(())
    }

    /// Settles the pair's open conflicts between devices of which one file is gone by now, deleted or
    /// renamed here or elsewhere. The other version may still be on its way: an original counts as gone
    /// once it has been here, or when it was deleted elsewhere before it came. `files` is also given
    /// what [`Store::add_device_conflict`] was told to await.
    pub fn settle_device_conflicts(
        &self,
        pair_id: &str,
        at: i64,
        files: impl Fn(&ConflictRecord, Option<&str>) -> ConflictFiles,
    ) -> Result<()> {
        for c in self.open_conflicts(Some(pair_id))? {
            if !c.between_devices {
                continue;
            }
            let awaited: Option<String> =
                self.conn
                    .query_row("SELECT awaited FROM conflicts WHERE id = ?1", [&c.id], |r| {
                        r.get(0)
                    })?;
            let f = files(&c, awaited.as_deref());
            if f.original && f.copy {
                self.set_both_here(&c.id, true)?;
            } else if !f.copy || f.original_deleted {
                self.resolve_conflict(&c.id, at)?;
            } else {
                self.conn.execute(
                    "UPDATE conflicts SET resolved = 1, resolved_at = ?2 WHERE id = ?1 AND both_here = 1",
                    params![c.id, at],
                )?;
            }
        }
        Ok(())
    }

    /// The files whose version here was put aside for one that is still on its way, each with the name that
    /// version has now.
    pub fn put_aside(&self, pair_id: &str) -> Result<Vec<(String, String)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT key, local_copy_rel FROM conflicts WHERE pair_id = ?1 AND between_devices = 1
             AND resolved = 0 AND both_here = 0 AND local_copy_rel IS NOT NULL",
        )?;
        let rows = stmt.query_map([pair_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Whether both files of a conflict between devices have been in the folder. Set back before a
    /// choice moves one of them, so a choice that is cut short leaves the question open.
    pub fn set_both_here(&self, id: &str, both: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE conflicts SET both_here = ?2 WHERE id = ?1 AND both_here <> ?2",
            params![id, both],
        )?;
        Ok(())
    }

    /// Takes back a conflict that didn't come to be.
    pub fn forget_conflict(&self, id: &str) -> Result<()> {
        self.conn.execute("DELETE FROM conflicts WHERE id = ?1", [id])?;
        Ok(())
    }

    pub fn resolve_conflict(&self, id: &str, at: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE conflicts SET resolved = 1, resolved_at = ?2 WHERE id = ?1",
            params![id, at],
        )?;
        Ok(())
    }
}
