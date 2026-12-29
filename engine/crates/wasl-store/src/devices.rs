//! What device sync keeps per pair (docs/DEVICE_SYNC.md §4–5): the share ID, this device's
//! index of versions, how far each peer has been read, and the chunk table of local files.

use crate::{Result, Store, StoreError, to_i64, to_u64};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::{BTreeMap, BTreeSet};
use wasl_core::nway::{Index, IndexEntry, Version};
use wasl_core::vv::VersionVector;

/// An index entry with its sequence number: (key, version, seq).
pub type IndexRow = (String, Version, u64);

/// Where one chunk of a local file sits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkRow {
    pub key: String,
    pub offset: u64,
    pub len: u64,
}

/// The setting that holds where the newest index started ([`Store::next_index_start`]).
const INDEX_START: &str = "device_index_start";

/// Indexes of earlier releases count from 0 and stay far below this; newer ones start above it.
pub const OLD_INDEX_LIMIT: u64 = 1 << 40;

/// Added to the local time of an entry that is to be read again. No file has such a time, so an
/// earlier release that reads the row finds the file changed and reads it, which is right too.
const READ_AGAIN: i64 = 1 << 60;

fn stored_time(mtime: i64, read_again: bool) -> i64 {
    if read_again {
        mtime.saturating_add(READ_AGAIN)
    } else {
        mtime
    }
}

fn local_time(stored: i64) -> (i64, bool) {
    if stored > READ_AGAIN / 2 {
        (stored - READ_AGAIN, true)
    } else {
        (stored, false)
    }
}

impl Store {
    /// The share ID of a pair, if it is shared with devices.
    pub fn share_id(&self, pair_id: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT share_id FROM pair_shares WHERE pair_id = ?1",
                [pair_id],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn set_share_id(&self, pair_id: &str, share_id: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO pair_shares (pair_id, share_id) VALUES (?1, ?2)
             ON CONFLICT (pair_id) DO UPDATE SET share_id = excluded.share_id",
            params![pair_id, share_id],
        )?;
        Ok(())
    }

    /// Stops sharing a pair with devices; its device index stays (sharing again resumes it). Its
    /// device list goes with the share: sharing again starts from "all my devices". Other devices'
    /// offers of the same folder count as declined.
    pub fn remove_share_id(&self, pair_id: &str) -> Result<()> {
        if let Some(share) = self.share_id(pair_id)? {
            self.decline_offers_of(&share)?;
        }
        self.conn
            .execute("DELETE FROM pair_shares WHERE pair_id = ?1", [pair_id])?;
        self.conn
            .execute("DELETE FROM pair_share_devices WHERE pair_id = ?1", [pair_id])?;
        self.conn
            .execute("DELETE FROM device_news WHERE pair_id = ?1", [pair_id])?;
        // Nobody is left to answer about.
        if self.device_holds(pair_id)?.shown.is_some() {
            self.conn
                .execute("UPDATE pairs SET pending_approval = 0 WHERE id = ?1", [pair_id])?;
            self.delete_blocked_plan(pair_id)?;
        }
        crate::device_holds::forget_all(&self.conn, pair_id)?;
        // Without devices beside it, a Drive side that waits is the whole folder waiting.
        crate::pairs::forget_drive_marks(&self.conn, pair_id)
    }

    /// The pair shared under `share_id`.
    pub fn pair_for_share(&self, share_id: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT pair_id FROM pair_shares WHERE share_id = ?1",
                [share_id],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Every (pair, share ID).
    pub fn shares(&self) -> Result<Vec<(String, String)>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT pair_id, share_id FROM pair_shares ORDER BY pair_id")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// This device's index of a pair; `None` before the first scan.
    pub fn load_index(&self, pair_id: &str) -> Result<Option<Index>> {
        let meta: Option<(i64, i64)> = self
            .conn
            .query_row(
                "SELECT me, seq FROM device_index_meta WHERE pair_id = ?1",
                [pair_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((me, seq)) = meta else {
            return Ok(None);
        };
        let mut stmt = self.conn.prepare_cached(
            "SELECT key, is_dir, deleted, hash, size, mtime, vv, author, seq, local_size, local_mtime, asked
             FROM device_index WHERE pair_id = ?1",
        )?;
        let mut rows = stmt.query([pair_id])?;
        let mut entries = BTreeMap::new();
        while let Some(r) = rows.next()? {
            let key: String = r.get(0)?;
            let vv: String = r.get(6)?;
            let vv: VersionVector =
                serde_json::from_str(&vv).map_err(|e| StoreError::Corrupt(format!("vv of {key}: {e}")))?;
            let version = Version {
                is_dir: r.get(1)?,
                deleted: r.get(2)?,
                hash: r.get(3)?,
                size: to_u64(r.get(4)?),
                mtime: r.get(5)?,
                vv,
                author: r.get::<_, i64>(7)? as u64,
            };
            let (local_mtime, read_again) = local_time(r.get(10)?);
            entries.insert(
                key,
                IndexEntry {
                    version,
                    seq: to_u64(r.get(8)?),
                    local_size: to_u64(r.get(9)?),
                    local_mtime,
                    read_again,
                    asked: r.get(11)?,
                },
            );
        }
        Ok(Some(Index {
            me: me as u64,
            seq: to_u64(seq),
            entries,
        }))
    }

    /// Writes the index's counters and its entries at `only` (every entry when `None`), and
    /// deletes the entries at `removed` (pruned tombstones), in one transaction.
    pub fn save_index(
        &mut self,
        pair_id: &str,
        index: &Index,
        only: Option<&[String]>,
        removed: &[String],
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        write_index(&tx, pair_id, index, only, removed)?;
        tx.commit()?;
        Ok(())
    }

    /// [`Store::save_index`] for a scan, with what must not be saved without it. All of it is saved
    /// or none: a stop can't leave files set aside for a rule while the note says otherwise.
    pub fn save_scan(
        &mut self,
        pair_id: &str,
        index: &Index,
        only: &[String],
        removed: &[String],
        notes: ScanNotes<'_>,
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        write_index(&tx, pair_id, index, Some(only), removed)?;
        if notes.read_again {
            forget_progress(&tx, pair_id)?;
        }
        crate::settings::put(&tx, notes.rules.0, notes.rules.1)?;
        if notes.news {
            put_news(&tx, pair_id, EVERYONE, false)?;
        }
        crate::device_holds::put_scan(
            &tx,
            pair_id,
            notes.answered,
            notes.renewed,
            notes.unseen,
            &notes.here,
            notes.chosen,
        )?;
        tx.commit()?;
        Ok(())
    }

    /// [`Store::save_index`] for a pull from `from`: also how far its index was read, unless some of
    /// it waits (`since`), and that the others are to be told (`news`). All of it or nothing.
    /// `only` and `removed` are the ones of [`Store::save_index`]. `reading`: how the device's changes
    /// go on being read, when this pull was not all of it.
    #[allow(clippy::too_many_arguments)]
    pub fn save_pull(
        &mut self,
        pair_id: &str,
        index: &Index,
        (only, removed): (&[String], &[String]),
        from: &str,
        since: Option<u64>,
        news: bool,
        reading: crate::ReadingNote,
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        write_index(&tx, pair_id, index, Some(only), removed)?;
        if let Some(since) = since {
            put_since(&tx, pair_id, from, since)?;
        }
        crate::device_holds::put_reading(&tx, pair_id, from, reading)?;
        if news {
            put_news(&tx, pair_id, EVERYONE, false)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Writes news that is for everyone down for each of `members` the folder is shared with.
    /// `pair_id`: of this folder only.
    pub fn spread_device_news(&mut self, pair_id: Option<&str>, members: &[String]) -> Result<()> {
        let mut rows = Vec::new();
        for (pair, device, _) in self.device_news(pair_id)? {
            if device == EVERYONE {
                let mut told = Vec::new();
                for m in members {
                    if self.share_allows(&pair, m)? {
                        told.push(m);
                    }
                }
                rows.push((pair, told));
            }
        }
        if rows.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        for (pair, told) in rows {
            for m in told {
                put_news(&tx, &pair, m, false)?;
            }
            tx.execute(
                "DELETE FROM device_news WHERE pair_id = ?1 AND device_id = ?2",
                [pair.as_str(), EVERYONE],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// The devices still to be told that a folder changed here: (pair, device, count). `pair_id`: of
    /// this folder only.
    pub fn device_news(&self, pair_id: Option<&str>) -> Result<Vec<(String, String, i64)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT pair_id, device_id, n FROM device_news
             WHERE theirs = 0 AND (?1 IS NULL OR pair_id = ?1) ORDER BY pair_id, device_id",
        )?;
        let rows = stmt.query_map([pair_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Every device the folder is shared with is to be told of it, also when none of its files changed.
    pub fn note_news(&self, pair_id: &str) -> Result<()> {
        put_news(&self.conn, pair_id, EVERYONE, false)
    }

    /// `device` alone is to be told of it: it was refused what it asked for.
    pub fn note_news_for(&self, pair_id: &str, device: &str) -> Result<()> {
        put_news(&self.conn, pair_id, device, false)
    }

    /// `device` was told of the pair's news up to `n`; what came up since then stays.
    pub fn device_told(&self, pair_id: &str, device: &str, n: i64) -> Result<()> {
        self.conn.execute(
            "DELETE FROM device_news WHERE pair_id = ?1 AND device_id = ?2 AND theirs = 0 AND n <= ?3",
            params![pair_id, device, n],
        )?;
        Ok(())
    }

    /// `device` said that the pair changed there: kept until it was read ([`Store::news_read`]).
    pub fn note_news_from(&self, pair_id: &str, device: &str) -> Result<()> {
        put_news(&self.conn, pair_id, device, true)
    }

    /// The pairs `device` said changed there and that haven't been read since, with their count.
    pub fn news_from(&self, device: &str) -> Result<Vec<(String, i64)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT pair_id, n FROM device_news WHERE theirs = 1 AND device_id = ?1 ORDER BY pair_id",
        )?;
        let rows = stmt.query_map([device], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// What `device` said of the pair up to `n` has been read; what it said since then stays.
    pub fn news_read(&self, pair_id: &str, device: &str, n: i64) -> Result<()> {
        self.conn.execute(
            "DELETE FROM device_news WHERE pair_id = ?1 AND device_id = ?2 AND theirs = 1 AND n <= ?3",
            params![pair_id, device, n],
        )?;
        Ok(())
    }

    /// Whether this device's index of the pair has something at the local path `rel`. The index goes
    /// by the names the devices share: a name this disk holds in another form (`a：b` for `a:b`) can't
    /// be told from here, and counts as held.
    pub fn index_may_hold(&self, pair_id: &str, rel: &str) -> Result<bool> {
        let held: bool = self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM device_index WHERE pair_id = ?1 AND key = ?2 AND deleted = 0)",
            params![pair_id, rel],
            |r| r.get(0),
        )?;
        let another_form = || {
            let keyed = self.index_seq(pair_id)?.is_some();
            Ok::<_, StoreError>(keyed && wasl_core::names::may_stand_for_another(rel))
        };
        Ok(held || another_form()?)
    }

    /// The number this device's index of the pair is at.
    pub fn index_seq(&self, pair_id: &str) -> Result<Option<u64>> {
        let seq: Option<i64> = self
            .conn
            .query_row(
                "SELECT seq FROM device_index_meta WHERE pair_id = ?1",
                [pair_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(seq.map(to_u64))
    }

    /// Where a new index of any pair starts counting: above every number an index of this device
    /// used before. Another device remembers how far it read by (its pair, this device), not by
    /// index, so an index that started at 0 again would have its first changes skipped there.
    ///
    /// The clock keeps that true after the database is lost. The last start, kept in the settings,
    /// keeps it true when the clock is set back.
    pub fn next_index_start(&self, now_ms: i64) -> Result<u64> {
        // A million numbers for each millisecond: no index grows faster than its clock.
        let by_clock = to_u64(now_ms).saturating_mul(1 << 20).min(1 << 62);
        let last = match self.setting(INDEX_START)? {
            Some(s) => s
                .parse::<u64>()
                .map_err(|e| StoreError::Corrupt(format!("{INDEX_START}: {e}")))?,
            None => 0,
        };
        let start = by_clock.max(last.saturating_add(OLD_INDEX_LIMIT));
        self.set_setting(INDEX_START, &start.to_string())?;
        Ok(start)
    }

    /// How far this device has read `peer`'s index of a pair.
    pub fn peer_since(&self, pair_id: &str, peer: &str) -> Result<u64> {
        let since: Option<i64> = self
            .conn
            .query_row(
                "SELECT since FROM peer_progress WHERE pair_id = ?1 AND peer = ?2",
                params![pair_id, peer],
                |r| r.get(0),
            )
            .optional()?;
        Ok(since.map_or(0, to_u64))
    }

    pub fn set_peer_since(&self, pair_id: &str, peer: &str, since: u64) -> Result<()> {
        put_since(&self.conn, pair_id, peer, since)
    }

    /// Forgets how far `peer`'s index of the pair was read: it is read from its start again.
    pub fn forget_progress_of(&self, pair_id: &str, peer: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM peer_progress WHERE pair_id = ?1 AND peer = ?2",
            params![pair_id, peer],
        )?;
        self.remove_setting(&peer_has_key(pair_id, peer))
    }

    /// Forgets how far every peer's index of the pair was read: each is read from its start again.
    pub fn forget_peer_progress(&self, pair_id: &str) -> Result<()> {
        forget_progress(&self.conn, pair_id)
    }

    /// Records the chunk list (wire form) of the local file at `key` and where its chunks sit.
    pub fn put_chunk_list(
        &mut self,
        pair_id: &str,
        key: &str,
        blake3: &[u8; 32],
        list: &[u8],
        chunks: &[([u8; 32], u64, u64)],
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO chunk_lists (pair_id, key, blake3, list) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (pair_id, key) DO UPDATE SET blake3 = excluded.blake3, list = excluded.list",
            params![pair_id, key, &blake3[..], list],
        )?;
        tx.execute(
            "DELETE FROM chunks WHERE pair_id = ?1 AND key = ?2",
            params![pair_id, key],
        )?;
        {
            let mut put = tx.prepare_cached(
                "INSERT INTO chunks (pair_id, hash, key, offset, len) VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for (hash, offset, len) in chunks {
                put.execute(params![pair_id, &hash[..], key, to_i64(*offset), to_i64(*len)])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// The chunk list (wire form) of the local file at `key`, if its content is `blake3`.
    pub fn chunk_list(&self, pair_id: &str, key: &str, blake3: &[u8; 32]) -> Result<Option<Vec<u8>>> {
        Ok(self
            .conn
            .query_row(
                "SELECT list FROM chunk_lists WHERE pair_id = ?1 AND key = ?2 AND blake3 = ?3",
                params![pair_id, key, &blake3[..]],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Where a chunk sits among the pair's local files (any one place).
    pub fn locate_chunks(&self, pair_id: &str, hash: &[u8; 32]) -> Result<Vec<ChunkRow>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT key, offset, len FROM chunks WHERE pair_id = ?1 AND hash = ?2 LIMIT 8")?;
        let rows = stmt.query_map(params![pair_id, &hash[..]], |r| {
            Ok(ChunkRow {
                key: r.get(0)?,
                offset: to_u64(r.get(1)?),
                len: to_u64(r.get(2)?),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The whole-file BLAKE3 recorded for `key`.
    pub fn chunked_blake3(&self, pair_id: &str, key: &str) -> Result<Option<[u8; 32]>> {
        let b: Option<Vec<u8>> = self
            .conn
            .query_row(
                "SELECT blake3 FROM chunk_lists WHERE pair_id = ?1 AND key = ?2",
                params![pair_id, key],
                |r| r.get(0),
            )
            .optional()?;
        Ok(b.and_then(|b| b.try_into().ok()))
    }

    /// Up to which sequence number of this device's index of the pair `peer` is known to have
    /// everything; `None` when nothing is known.
    pub fn peer_has(&self, pair_id: &str, peer: &str) -> Result<Option<u64>> {
        let kept = self.setting(&peer_has_key(pair_id, peer))?;
        Ok(kept.and_then(|v| v.parse().ok()))
    }

    pub fn set_peer_has(&self, pair_id: &str, peer: &str, seq: u64) -> Result<()> {
        self.set_setting(&peer_has_key(pair_id, peer), &seq.to_string())
    }

    /// Whether the pair's index has nothing above `seq`.
    pub fn index_ends_at(&self, pair_id: &str, seq: u64) -> Result<bool> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT 1 FROM device_index WHERE pair_id = ?1 AND seq > ?2 LIMIT 1")?;
        Ok(!stmt.exists(params![pair_id, to_i64(seq)])?)
    }

    /// The highest sequence number of the pair's index up to which every entry above `from` is one of
    /// `these`; `from` when the first one isn't.
    pub fn index_had_up_to(&self, pair_id: &str, from: u64, these: &BTreeSet<u64>) -> Result<u64> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT seq FROM device_index WHERE pair_id = ?1 AND seq > ?2 ORDER BY seq")?;
        let mut rows = stmt.query(params![pair_id, to_i64(from)])?;
        let mut up_to = from;
        while let Some(r) = rows.next()? {
            let seq = to_u64(r.get(0)?);
            if !these.contains(&seq) {
                break;
            }
            up_to = seq;
        }
        Ok(up_to)
    }

    /// Index entries of a pair with a sequence number above `since`, in sequence order, at most
    /// `limit`, and whether more follow (what a peer asks for, read straight from the table).
    pub fn index_changes_since(
        &self,
        pair_id: &str,
        since: u64,
        limit: usize,
    ) -> Result<(Vec<IndexRow>, bool)> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT key, is_dir, deleted, hash, size, mtime, vv, author, seq
             FROM device_index WHERE pair_id = ?1 AND seq > ?2 ORDER BY seq LIMIT ?3",
        )?;
        let mut rows = stmt.query(params![pair_id, to_i64(since), to_i64(limit as u64 + 1)])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let key: String = r.get(0)?;
            let vv: String = r.get(6)?;
            let vv: VersionVector =
                serde_json::from_str(&vv).map_err(|e| StoreError::Corrupt(format!("vv of {key}: {e}")))?;
            let version = Version {
                is_dir: r.get(1)?,
                deleted: r.get(2)?,
                hash: r.get(3)?,
                size: to_u64(r.get(4)?),
                mtime: r.get(5)?,
                vv,
                author: r.get::<_, i64>(7)? as u64,
            };
            out.push((key, version, to_u64(r.get(8)?)));
        }
        let more = out.len() > limit;
        out.truncate(limit);
        Ok((out, more))
    }

    /// A local file of the pair whose content is `blake3`, and its chunk list (wire form).
    pub fn chunk_list_by_content(
        &self,
        pair_id: &str,
        blake3: &[u8; 32],
    ) -> Result<Option<(String, Vec<u8>)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT key, list FROM chunk_lists WHERE pair_id = ?1 AND blake3 = ?2 LIMIT 1",
                params![pair_id, &blake3[..]],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }
}

/// What is saved together with the index of a scan ([`Store::save_scan`]).
#[derive(Debug, Clone)]
pub struct ScanNotes<'a> {
    /// The rules it went by: a setting, its key and value.
    pub rules: (&'a str, &'a str),
    /// Every peer's index is to be read from its start.
    pub read_again: bool,
    /// Every device the folder is shared with is to be told ([`Store::device_news`]), however this
    /// run ends.
    pub news: bool,
    /// It carried out the answer about what is gone from here.
    pub answered: bool,
    /// Restored files ([`Store::restoring`]) that are newer now.
    pub renewed: &'a [String],
    /// Files that wait for the person: held by this scan, or not to be looked at.
    pub unseen: &'a [String],
    /// The files it found.
    pub here: std::collections::HashSet<&'a str>,
    /// The files a choice had taken away ([`Store::chosen`]) when it began.
    pub chosen: &'a std::collections::HashSet<String>,
}

fn write_index(
    tx: &Connection,
    pair_id: &str,
    index: &Index,
    only: Option<&[String]>,
    removed: &[String],
) -> Result<()> {
    tx.execute(
        "INSERT INTO device_index_meta (pair_id, me, seq) VALUES (?1, ?2, ?3)
         ON CONFLICT (pair_id) DO UPDATE SET me = excluded.me, seq = excluded.seq",
        params![pair_id, index.me as i64, to_i64(index.seq)],
    )?;
    {
        let mut put = tx.prepare_cached(
            "INSERT INTO device_index
               (pair_id, key, is_dir, deleted, hash, size, mtime, vv, author, seq, local_size, local_mtime,
                asked)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT (pair_id, key) DO UPDATE SET
               is_dir = excluded.is_dir, deleted = excluded.deleted, hash = excluded.hash,
               size = excluded.size, mtime = excluded.mtime, vv = excluded.vv,
               author = excluded.author, seq = excluded.seq,
               local_size = excluded.local_size, local_mtime = excluded.local_mtime,
               asked = excluded.asked",
        )?;
        let picked: Vec<(&String, &IndexEntry)> = match only {
            None => index.entries.iter().collect(),
            Some(keys) => keys
                .iter()
                .filter_map(|k| index.entries.get_key_value(k))
                .collect(),
        };
        for (key, e) in picked {
            let v = &e.version;
            put.execute(params![
                pair_id,
                key,
                v.is_dir,
                v.deleted,
                v.hash,
                to_i64(v.size),
                v.mtime,
                serde_json::to_string(&v.vv).expect("a vector is JSON"),
                v.author as i64,
                to_i64(e.seq),
                to_i64(e.local_size),
                stored_time(e.local_mtime, e.read_again),
                e.asked,
            ])?;
        }
        let mut del = tx.prepare_cached("DELETE FROM device_index WHERE pair_id = ?1 AND key = ?2")?;
        for key in removed {
            del.execute(params![pair_id, key])?;
        }
        // The chunk list of a file goes with the entry that said it was here, never before it: with
        // the old entry back after a stop, the file would be offered and could not be sent.
        let mut lists = tx.prepare_cached("DELETE FROM chunk_lists WHERE pair_id = ?1 AND key = ?2")?;
        let mut chunks = tx.prepare_cached("DELETE FROM chunks WHERE pair_id = ?1 AND key = ?2")?;
        let is_file = |k: &String| index.get(k).is_some_and(|v| !v.deleted && !v.is_dir);
        for key in only
            .unwrap_or_default()
            .iter()
            .chain(removed)
            .filter(|k| !is_file(k))
        {
            lists.execute(params![pair_id, key])?;
            chunks.execute(params![pair_id, key])?;
        }
    }
    Ok(())
}

/// The device of the row in `device_news` that is for all of them.
const EVERYONE: &str = "";

fn put_news(c: &Connection, pair_id: &str, device: &str, theirs: bool) -> Result<()> {
    c.execute(
        "INSERT INTO device_news (pair_id, device_id, theirs, n) VALUES (?1, ?2, ?3, 1)
         ON CONFLICT (pair_id, device_id, theirs) DO UPDATE SET n = n + 1",
        params![pair_id, device, theirs],
    )?;
    Ok(())
}

fn put_since(c: &Connection, pair_id: &str, peer: &str, since: u64) -> Result<()> {
    c.execute(
        "INSERT INTO peer_progress (pair_id, peer, since) VALUES (?1, ?2, ?3)
         ON CONFLICT (pair_id, peer) DO UPDATE SET since = excluded.since",
        params![pair_id, peer, to_i64(since)],
    )?;
    Ok(())
}

fn forget_progress(c: &Connection, pair_id: &str) -> Result<()> {
    c.execute("DELETE FROM peer_progress WHERE pair_id = ?1", [pair_id])?;
    forget_what_peers_have(c, pair_id)
}

fn peer_has_key(pair_id: &str, peer: &str) -> String {
    format!("peer_has:{pair_id}:{peer}")
}

/// Forgets what the other devices are known to have of the pair.
pub(crate) fn forget_what_peers_have(c: &Connection, pair_id: &str) -> Result<()> {
    c.execute(
        "DELETE FROM settings WHERE substr(key, 1, length(?1)) = ?1",
        [peer_has_key(pair_id, "")],
    )?;
    Ok(())
}
