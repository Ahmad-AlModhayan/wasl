//! What the mass-delete guard holds in a folder that syncs with devices, and what the person said.
//!
//! An answer is for the stop that was shown: for the files that were asked about (`device_held`), and
//! for nothing else. Whatever is not among them is judged again.

use crate::{Result, Store};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use wasl_core::guards::Stop;

/// The person's answer to a stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Answer {
    Approve,
    Restore,
}

/// Where the files of a stop went missing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopAt {
    /// They are gone from here, and the other devices aren't told.
    Here,
    /// This device deleted them, and they are still here.
    Device(String),
}

impl StopAt {
    fn peer(&self) -> &str {
        match self {
            StopAt::Here => HERE,
            StopAt::Device(d) => d,
        }
    }
}

/// `device_held.peer` for what is gone from here.
const HERE: &str = "";

/// The stop between devices that the person sees.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shown {
    pub at: StopAt,
    pub count: u32,
}

/// How another device's changes are being read, while a reading takes several pulls or something of
/// it is held.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Reading {
    /// Where the reading began. While something of it is held, the next one begins here again.
    pub begun: u64,
    /// Its deletions are held, for this reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<Stop>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<Answer>,
    /// A part of it that was read already left something out: once through, it begins again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub left_out: bool,
}

/// What a pull says about its reading ([`Store::save_pull`]).
#[derive(Debug, Default)]
pub struct ReadingNote {
    /// `None`: it is through.
    pub reading: Option<Reading>,
    /// The files and folders the person is asked about, if they are others than before.
    pub ask: Option<Vec<String>>,
    /// Files that came ([`Store::note_came`]) and whose old name is gone now.
    pub used: Vec<String>,
    /// The answer the pull went by.
    pub went_by: Option<Answer>,
    /// Some of it wasn't done (the run was stopped, say) and is read again: what came is remembered, as
    /// its old names may go only then.
    pub unfinished: bool,
}

/// One folder's stops between devices.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DeviceHolds {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub here: Option<Stop>,
    /// The answer the next scan carries out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub here_answer: Option<Answer>,
    /// By device.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub from: BTreeMap<String, Reading>,
    /// The folder's stored stop (`blocked_plans`) is this one, not Drive's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shown: Option<Shown>,
}

impl DeviceHolds {
    /// What the person still has to answer. The one that is shown stays until it has its answer; after
    /// it, files deleted here come before files gone from here, as in [`wasl_core::guards::evaluate`].
    pub fn open(&self) -> Option<(StopAt, &Stop)> {
        let shown = self.shown.as_ref().map(|s| s.at.clone());
        let from = self.from.keys().map(|d| StopAt::Device(d.clone()));
        let all = shown.into_iter().chain(from).chain([StopAt::Here]);
        all.into_iter().find_map(|at| {
            let stop = self.unanswered(&at)?;
            Some((at, stop))
        })
    }

    fn unanswered(&self, at: &StopAt) -> Option<&Stop> {
        match at {
            StopAt::Here => self.here.as_ref().filter(|_| self.here_answer.is_none()),
            StopAt::Device(d) => {
                let reading = self.from.get(d).filter(|r| r.answer.is_none())?;
                reading.stop.as_ref()
            }
        }
    }
}

impl Store {
    pub fn device_holds(&self, pair_id: &str) -> Result<DeviceHolds> {
        load(&self.conn, pair_id)
    }

    pub fn change_device_holds(&self, pair_id: &str, change: impl FnOnce(&mut DeviceHolds)) -> Result<()> {
        let mut holds = self.device_holds(pair_id)?;
        let before = holds.clone();
        change(&mut holds);
        if holds == before {
            return Ok(());
        }
        save(&self.conn, pair_id, &holds)
    }

    /// Answers the stop between devices that is shown, and only that one. Its reading begins again, so
    /// the answer reaches all of it; a device that is away now gets it when it is back. Returns whether
    /// there was one to answer: one that has become another meanwhile is shown again first.
    pub fn answer_device_holds(&self, pair_id: &str, answer: Answer) -> Result<bool> {
        let mut holds = self.device_holds(pair_id)?;
        let Some(shown) = holds.shown.clone() else {
            return Ok(false);
        };
        if holds
            .unanswered(&shown.at)
            .is_none_or(|s| s.0.count != shown.count)
        {
            return Ok(false);
        }
        let tx = self.conn.unchecked_transaction()?;
        match &shown.at {
            StopAt::Here => holds.here_answer = Some(answer),
            StopAt::Device(d) => {
                if let Some(reading) = holds.from.get_mut(d) {
                    reading.answer = Some(answer);
                    begin_again(&tx, pair_id, d, reading.begun)?;
                }
            }
        }
        save(&tx, pair_id, &holds)?;
        tx.commit()?;
        Ok(true)
    }

    /// What is gone from here waits for the person because of `stop`, `keys`; `None`: nothing does. An
    /// answer given meanwhile stays, for what it was about.
    pub fn hold_here(&self, pair_id: &str, stop: Option<Stop>, keys: &[String]) -> Result<()> {
        let mut holds = self.device_holds(pair_id)?;
        if holds.here_answer.is_some() {
            return Ok(());
        }
        let tx = self.conn.unchecked_transaction()?;
        holds.here = stop;
        put_asked_about(&tx, pair_id, HERE, keys)?;
        save(&tx, pair_id, &holds)?;
        tx.commit()?;
        Ok(())
    }

    /// The person agreed to these deletions when Drive asked: the scan that finds them gone tells the
    /// other devices without asking again.
    pub fn agreed_with_drive(&self, pair_id: &str, keys: &[String]) -> Result<()> {
        let mut holds = self.device_holds(pair_id)?;
        if holds.here_answer == Some(Answer::Restore) {
            return Ok(());
        }
        let tx = self.conn.unchecked_transaction()?;
        let mut all = match holds.here_answer {
            Some(_) => asked_about(&tx, pair_id, HERE)?,
            None => HashSet::new(),
        };
        all.extend(keys.iter().cloned());
        put_asked_about(&tx, pair_id, HERE, &all.into_iter().collect::<Vec<_>>())?;
        holds.here_answer = Some(Answer::Approve);
        save(&tx, pair_id, &holds)?;
        tx.commit()?;
        Ok(())
    }

    /// The scan carried out the answer about what is gone from here.
    pub fn answered_here(&self, pair_id: &str) -> Result<()> {
        self.change_device_holds(pair_id, |h| (h.here, h.here_answer) = (None, None))?;
        put_asked_about(&self.conn, pair_id, HERE, &[])
    }

    /// The run an answer about what is gone from here was for didn't come to it: the next one asks
    /// again.
    pub fn drop_answer_here(&self, pair_id: &str) -> Result<()> {
        self.change_device_holds(pair_id, |h| h.here_answer = None)
    }

    /// The files and folders a stop is about, or an answer to it.
    pub fn asked_about(&self, pair_id: &str, at: &StopAt) -> Result<HashSet<String>> {
        asked_about(&self.conn, pair_id, at.peer())
    }

    /// Files `peer` sends in the reading that is on, with a content that is here under another name:
    /// each may be where one deleted file went. Noted before they are made here.
    pub fn note_came(&self, pair_id: &str, peer: &str, keys: &[String]) -> Result<()> {
        put_held(&self.conn, pair_id, peer, keys, true)
    }

    pub fn came(&self, pair_id: &str, peer: &str) -> Result<HashSet<String>> {
        held(&self.conn, pair_id, peer, true)
    }

    /// Forgets what is held of the devices `of` picks: there is nothing to ask about them any more.
    /// What was held is read again if they are read again.
    pub fn drop_device_stops(&self, pair_id: &str, of: impl Fn(&str) -> bool) -> Result<()> {
        let mut holds = self.device_holds(pair_id)?;
        let tx = self.conn.unchecked_transaction()?;
        let dropped = |p: &str, r: &Reading| (r.stop.is_some() || r.left_out) && of(p);
        for (peer, reading) in holds.from.iter().filter(|(p, r)| dropped(p, r)) {
            begin_again(&tx, pair_id, peer, reading.begun)?;
            put_asked_about(&tx, pair_id, peer, &[])?;
        }
        holds.from.retain(|p, r| !dropped(p, r));
        save(&tx, pair_id, &holds)?;
        tx.commit()?;
        Ok(())
    }

    /// The deletions a person said yes to that `pair_id`'s index got after `since`, up to `to`.
    pub fn asked_deletions(&self, pair_id: &str, since: u64, to: u64) -> Result<HashSet<String>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT key FROM device_index
             WHERE pair_id = ?1 AND asked = 1 AND deleted = 1 AND seq > ?2 AND seq <= ?3",
        )?;
        let rows = stmt.query_map(params![pair_id, crate::to_i64(since), crate::to_i64(to)], |r| {
            r.get(0)
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Makes the files of `keys` that the devices know newer than any deletion made before now, and
    /// lets the other devices hear of it.
    pub fn renew(&mut self, pair_id: &str, keys: &[String]) -> Result<()> {
        let Some(mut index) = self.load_index(pair_id)? else {
            return Ok(());
        };
        let live = |k: &&String| {
            index
                .entries
                .get(*k)
                .is_some_and(|e| e.seq > 0 && !e.version.deleted)
        };
        let keys: Vec<String> = keys.iter().filter(live).cloned().collect();
        if keys.is_empty() {
            return Ok(());
        }
        for k in &keys {
            index.count_on(k);
        }
        self.save_index(pair_id, &index, Some(&keys), &[])?;
        self.note_news(pair_id)
    }
}

fn begin_again(conn: &Connection, pair_id: &str, peer: &str, begun: u64) -> Result<()> {
    conn.execute(
        "UPDATE peer_progress SET since = ?3 WHERE pair_id = ?1 AND peer = ?2 AND since > ?3",
        params![pair_id, peer, crate::to_i64(begun)],
    )?;
    Ok(())
}

fn held(conn: &Connection, pair_id: &str, peer: &str, came: bool) -> Result<HashSet<String>> {
    let mut stmt =
        conn.prepare_cached("SELECT key FROM device_held WHERE pair_id = ?1 AND peer = ?2 AND came = ?3")?;
    let rows = stmt.query_map(params![pair_id, peer, came], |r| r.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn asked_about(conn: &Connection, pair_id: &str, peer: &str) -> Result<HashSet<String>> {
    held(conn, pair_id, peer, false)
}

fn put_held(conn: &Connection, pair_id: &str, peer: &str, keys: &[String], came: bool) -> Result<()> {
    let mut put = conn.prepare_cached(
        "INSERT OR IGNORE INTO device_held (pair_id, peer, key, came) VALUES (?1, ?2, ?3, ?4)",
    )?;
    for k in keys {
        put.execute(params![pair_id, peer, k, came])?;
    }
    Ok(())
}

fn put_asked_about(conn: &Connection, pair_id: &str, peer: &str, keys: &[String]) -> Result<()> {
    conn.execute(
        "DELETE FROM device_held WHERE pair_id = ?1 AND peer = ?2 AND came = 0",
        [pair_id, peer],
    )?;
    put_held(conn, pair_id, peer, keys, false)
}

fn load(conn: &Connection, pair_id: &str) -> Result<DeviceHolds> {
    let state: Option<String> = conn
        .query_row(
            "SELECT state FROM device_holds WHERE pair_id = ?1",
            [pair_id],
            |r| r.get(0),
        )
        .optional()?;
    // One that can't be read is as good as none: the next run asks again.
    Ok(state
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default())
}

/// Part of saving a pull from `peer`: how far its reading is, or that it is through.
pub(crate) fn put_reading(conn: &Connection, pair_id: &str, peer: &str, note: ReadingNote) -> Result<()> {
    let before = load(conn, pair_id)?;
    let mut holds = before.clone();
    let answered = holds
        .from
        .get(peer)
        .filter(|r| r.answer.is_some() && note.went_by.is_none());
    if let Some(stored) = answered
        && note.reading.as_ref().is_some_and(|r| r.stop.is_some())
    {
        // The answer came while this was read, to the same question: the next pull goes by it.
        return begin_again(conn, pair_id, peer, stored.begun);
    }
    for k in &note.used {
        conn.prepare_cached(
            "DELETE FROM device_held WHERE pair_id = ?1 AND peer = ?2 AND key = ?3 AND came = 1",
        )?
        .execute(params![pair_id, peer, k])?;
    }
    if let Some(ask) = &note.ask {
        put_asked_about(conn, pair_id, peer, ask)?;
    }
    match note.reading {
        Some(r) => {
            holds.from.insert(peer.to_owned(), r);
        }
        None => {
            holds.from.remove(peer);
            conn.execute(
                "DELETE FROM device_held WHERE pair_id = ?1 AND peer = ?2 AND (came = 0 OR NOT ?3)",
                params![pair_id, peer, note.unfinished],
            )?;
        }
    }
    if holds == before {
        return Ok(());
    }
    save(conn, pair_id, &holds)
}

fn save(conn: &Connection, pair_id: &str, holds: &DeviceHolds) -> Result<()> {
    if *holds == DeviceHolds::default() {
        conn.execute("DELETE FROM device_holds WHERE pair_id = ?1", [pair_id])?;
        return Ok(());
    }
    let state = serde_json::to_string(holds).expect("holds are JSON");
    conn.execute(
        "INSERT INTO device_holds (pair_id, state) VALUES (?1, ?2)
         ON CONFLICT (pair_id) DO UPDATE SET state = excluded.state",
        params![pair_id, state],
    )?;
    Ok(())
}
