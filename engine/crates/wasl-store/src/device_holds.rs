//! What the mass-delete guard holds in a folder that syncs with devices, and what the person said.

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

/// How another device's changes are being read, while a reading takes several pulls or its deletions
/// are held.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Reading {
    /// Where the reading began. While something of it is held, the next one begins here again.
    pub begun: u64,
    /// Its deletions are held, for this reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<Stop>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<Answer>,
}

/// One folder's stops between devices.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DeviceHolds {
    /// Files are gone here, and the other devices aren't told.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub here: Option<Stop>,
    /// The answer the next scan carries out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub here_answer: Option<Answer>,
    /// By device.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub from: BTreeMap<String, Reading>,
    /// Approved before a run came to it: whatever the devices bring in the next one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub next_run: bool,
    /// The folder's stored stop (`blocked_plans`) is this one, not Drive's.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shown: bool,
}

impl DeviceHolds {
    /// What the person still has to answer. Files deleted here come before files gone from here, as
    /// in [`wasl_core::guards::evaluate`].
    pub fn open(&self) -> Option<&Stop> {
        let unanswered = |r: &&Reading| r.answer.is_none();
        self.from
            .values()
            .filter(unanswered)
            .find_map(|r| r.stop.as_ref())
            .or(self.here.as_ref().filter(|_| self.here_answer.is_none()))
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

    /// Answers what is held in a folder between its devices. Each held reading begins again, so the
    /// answer reaches all of it; a device that is away now gets it when it is back.
    pub fn answer_device_holds(&self, pair_id: &str, answer: Answer) -> Result<()> {
        let mut holds = self.device_holds(pair_id)?;
        let tx = self.conn.unchecked_transaction()?;
        for (peer, reading) in holds.from.iter_mut().filter(|(_, r)| r.stop.is_some()) {
            reading.answer = Some(answer);
            tx.execute(
                "UPDATE peer_progress SET since = ?3 WHERE pair_id = ?1 AND peer = ?2 AND since > ?3",
                params![pair_id, peer, crate::to_i64(reading.begun)],
            )?;
        }
        if answer == Answer::Approve || holds.here.is_some() {
            holds.here_answer = Some(answer);
        }
        // With Drive too, the preview a start comes from shows nothing of what the devices will bring.
        let devices_only: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM pairs WHERE id = ?1 AND route = ?2)",
            params![pair_id, wasl_core::Route::Devices.as_str()],
            |r| r.get(0),
        )?;
        holds.next_run |= answer == Answer::Approve && devices_only;
        save(&tx, pair_id, &holds)?;
        tx.commit()?;
        Ok(())
    }

    /// Forgets what is held of the devices `of` picks: there is nothing to ask about them any more.
    /// What was held is read again if they are read again.
    pub fn drop_device_stops(&self, pair_id: &str, of: impl Fn(&str) -> bool) -> Result<()> {
        let mut holds = self.device_holds(pair_id)?;
        let tx = self.conn.unchecked_transaction()?;
        for (peer, reading) in holds.from.iter().filter(|(p, r)| r.stop.is_some() && of(p)) {
            tx.execute(
                "UPDATE peer_progress SET since = ?3 WHERE pair_id = ?1 AND peer = ?2 AND since > ?3",
                params![pair_id, peer, crate::to_i64(reading.begun)],
            )?;
        }
        holds.from.retain(|p, r| r.stop.is_none() || !of(p));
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
pub(crate) fn put_reading(
    conn: &Connection,
    pair_id: &str,
    peer: &str,
    reading: Option<Reading>,
) -> Result<()> {
    let before = load(conn, pair_id)?;
    let mut holds = before.clone();
    match reading {
        Some(r) => holds.from.insert(peer.to_owned(), r),
        None => holds.from.remove(peer),
    };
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
