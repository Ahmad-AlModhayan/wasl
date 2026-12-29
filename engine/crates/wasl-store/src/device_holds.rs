//! What the mass-delete guard holds in a folder that syncs with devices, and what the person said.
//!
//! An answer is for the stop that was shown: for the files that were asked about (`device_held`), and
//! for nothing else. Whatever is not among them is judged again. A file the person was asked about stays
//! held until they answer or it is back: no count, time or run answers for them.

use crate::{Result, Store};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use wasl_core::guards::{GuardConfig, Stop, arriving};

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

/// `device_held.peer` for what is gone from here, and for Drive's own stop.
const HERE: &str = "";
const DRIVE: &str = "drive";

/// `device_held.what`.
const ASKED: i64 = 0;
const CAME: i64 = 1;
const ANSWERED: i64 = 2;
const RESTORED: i64 = 3;
const UNSEEN: i64 = 4;
const WANTED: i64 = 5;
const CHOSEN: i64 = 6;

/// The stop between devices that the person sees.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shown {
    pub at: StopAt,
    pub id: String,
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
    /// The stop the answer is about, once a pull has gone by it and left some of it undone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered: Option<Stop>,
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
    /// Files the person's answer was about that are on the other device again: it says nothing more of them.
    pub back: Vec<String>,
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
        if holds.unanswered(&shown.at).is_none() || self.stop_id_of(pair_id, &shown.at)? != shown.id {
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
        forget(&tx, pair_id, shown.at.peer(), ANSWERED)?;
        turn(&tx, pair_id, shown.at.peer(), ASKED, ANSWERED)?;
        if answer == Answer::Restore {
            keep_from_the_others(&tx, pair_id, shown.at.peer(), &mut holds)?;
        }
        save(&tx, pair_id, &holds)?;
        tx.commit()?;
        Ok(true)
    }

    /// The folder syncs with no device any more: nothing is held. Whether the stored stop was one of
    /// theirs is still known, so it can be taken away.
    pub fn forget_device_stops(&self, pair_id: &str) -> Result<()> {
        let shown = self.device_holds(pair_id)?.shown;
        forget_all(&self.conn, pair_id)?;
        self.change_device_holds(pair_id, |h| h.shown = shown)
    }

    /// Which stop one about these files is.
    pub fn stop_id_of(&self, pair_id: &str, at: &StopAt) -> Result<String> {
        Ok(name_stop(at.peer(), &self.asked_about(pair_id, at)?))
    }

    /// What is gone from here waits for the person because of `stop`, `keys`; `None`: nothing does.
    pub fn hold_here(&self, pair_id: &str, stop: Option<Stop>, keys: &[String]) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        let mut holds = load(&tx, pair_id)?;
        holds.here = stop;
        put_asked_about(&tx, pair_id, HERE, keys)?;
        // The scan kept them until now ([`put_scan`]). What is asked about or answered needs no second
        // row, and neither does what another device's deletion settled.
        tx.execute(
            "DELETE FROM device_held WHERE pair_id = ?1 AND peer = ?2 AND what = ?3 AND (
                key IN (SELECT key FROM device_held WHERE pair_id = ?1 AND peer = ?2 AND what IN (?4, ?5))
                OR key IN (SELECT key FROM device_index WHERE pair_id = ?1 AND deleted = 1))",
            params![pair_id, HERE, UNSEEN, ASKED, ANSWERED],
        )?;
        save(&tx, pair_id, &holds)?;
        tx.commit()?;
        Ok(())
    }

    /// The person agreed to these deletions when Drive asked: the scan that finds them gone tells the
    /// other devices without asking again.
    pub fn agreed_with_drive(&self, pair_id: &str, keys: &[String]) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        let mut holds = load(&tx, pair_id)?;
        if holds.here_answer == Some(Answer::Restore) {
            return Ok(());
        }
        if holds.here_answer.is_none() {
            forget(&tx, pair_id, HERE, ANSWERED)?;
        }
        for k in keys {
            tx.prepare_cached(
                "DELETE FROM device_held WHERE pair_id = ?1 AND peer = ?2 AND key = ?3 AND what = ?4",
            )?
            .execute(params![pair_id, HERE, k, ASKED])?;
        }
        put_held(&tx, pair_id, HERE, keys, ANSWERED)?;
        holds.here_answer = Some(Answer::Approve);
        save(&tx, pair_id, &holds)?;
        tx.commit()?;
        Ok(())
    }

    /// Drive asks about these files: a yes for the devices that was about them too waits for that answer.
    pub fn ask_again_here(&self, pair_id: &str, keys: &[String]) -> Result<()> {
        let mut holds = self.device_holds(pair_id)?;
        if holds.here_answer != Some(Answer::Approve) {
            return Ok(());
        }
        let tx = self.conn.unchecked_transaction()?;
        let mut left = held(&tx, pair_id, HERE, ANSWERED)?;
        for k in keys.iter().filter(|k| left.remove(*k)).collect::<Vec<_>>() {
            tx.prepare_cached(
                "UPDATE OR REPLACE device_held SET what = ?5 WHERE pair_id = ?1 AND peer = ?2 AND key = ?3 AND what = ?4",
            )?
            .execute(params![pair_id, HERE, k, ANSWERED, ASKED])?;
        }
        if left.is_empty() {
            holds.here_answer = None;
            save(&tx, pair_id, &holds)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// A run ended before it did all that Drive's yes was for, and nobody took the yes back: it stands for
    /// `keys` alone, while the pair is approved (`approve_once`). `question`: what to ask with once it is
    /// taken back.
    pub fn keep_yes(&self, pair_id: &str, keys: &[String], question: &str) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        forget(&tx, pair_id, DRIVE, ANSWERED)?;
        put_held(&tx, pair_id, DRIVE, keys, ANSWERED)?;
        crate::settings::put(&tx, &kept_key(pair_id), question)?;
        tx.commit()?;
        Ok(())
    }

    /// The files of [`Store::keep_yes`], and its question.
    pub fn kept_yes(&self, pair_id: &str) -> Result<Option<(HashSet<String>, String)>> {
        let approved: Option<bool> = self
            .conn
            .query_row("SELECT approve_once FROM pairs WHERE id = ?1", [pair_id], |r| {
                r.get(0)
            })
            .optional()?;
        match self.setting(&kept_key(pair_id))? {
            Some(question) if approved == Some(true) => {
                Ok(Some((held(&self.conn, pair_id, DRIVE, ANSWERED)?, question)))
            }
            _ => Ok(None),
        }
    }

    /// The files whose yes still waits for Drive: the devices part neither uses that yes nor asks about them.
    pub fn waits_for_drive(&self, pair_id: &str) -> Result<HashSet<String>> {
        Ok(self
            .kept_yes(pair_id)?
            .map(|(files, _)| files)
            .unwrap_or_default())
    }

    /// Drive failed to delete these: the devices don't go by the yes for them either. They are judged as any
    /// other file that is gone.
    pub fn not_agreed_here(&self, pair_id: &str, keys: &[String]) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        leave_out(&tx, pair_id, keys)?;
        let mut holds = load(&tx, pair_id)?;
        if holds.here_answer.is_some() && held(&tx, pair_id, HERE, ANSWERED)?.is_empty() {
            holds.here_answer = None;
            save(&tx, pair_id, &holds)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// The person stopped the folder. Deletions they agreed to for the devices that Drive still has to make
    /// are agreed to no more: Drive asks about them, however few they are.
    pub fn doubt_agreed(&self, pair_id: &str) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        let left = "pair_id = ?1 AND asked = 1 AND deleted = 1
             AND key IN (SELECT key FROM file_state WHERE pair_id = ?1)";
        tx.execute(
            &format!(
                "INSERT OR IGNORE INTO device_held (pair_id, peer, key, what)
                 SELECT ?1, ?2, key, ?3 FROM device_index WHERE {left}"
            ),
            params![pair_id, DRIVE, UNSEEN],
        )?;
        tx.execute(
            &format!("UPDATE device_index SET asked = 0 WHERE {left}"),
            [pair_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Whatever yes comes next is not the one that was kept.
    pub fn drop_kept_yes(&self, pair_id: &str) -> Result<()> {
        forget_kept_yes(&self.conn, pair_id)
    }

    /// The run an answer about what is gone from here was for didn't come to it: the next one asks
    /// again.
    pub fn drop_answer_here(&self, pair_id: &str) -> Result<()> {
        let for_drive: Vec<String> = self.waits_for_drive(pair_id)?.into_iter().collect();
        let tx = self.conn.unchecked_transaction()?;
        leave_out(&tx, pair_id, &for_drive)?;
        let mut holds = load(&tx, pair_id)?;
        holds.here_answer = None;
        save(&tx, pair_id, &holds)?;
        turn(&tx, pair_id, HERE, ANSWERED, ASKED)?;
        tx.commit()?;
        Ok(())
    }

    /// The person stopped the run: every answer it didn't carry out ends, wherever the files are, and the
    /// questions are there again. Returns whether there was one.
    pub fn take_answers_back(&self, pair_id: &str) -> Result<bool> {
        // A yes of Drive's that stands (the app closed) goes on: nothing is asked about its files.
        let for_drive: Vec<String> = self.waits_for_drive(pair_id)?.into_iter().collect();
        let tx = self.conn.unchecked_transaction()?;
        leave_out(&tx, pair_id, &for_drive)?;
        let mut holds = load(&tx, pair_id)?;
        let mut any = holds.here_answer.take().is_some();
        if any {
            turn(&tx, pair_id, HERE, ANSWERED, ASKED)?;
        }
        for (peer, reading) in &mut holds.from {
            if reading.answer.take().is_none() {
                continue;
            }
            any = true;
            begin_again(&tx, pair_id, peer, reading.begun)?;
            if let Some(stop) = reading.answered.take() {
                // Some of it was carried out: the question is about the rest, however few that are, and
                // about what a newer answer took out of it.
                forget_done(&tx, pair_id, peer)?;
                let files =
                    "SELECT COUNT(*) FROM device_index WHERE pair_id = ?1 AND deleted = 0 AND is_dir = 0";
                let left: u32 = tx.query_row(
                    &format!(
                        "{files} AND key IN (SELECT key FROM device_held WHERE pair_id = ?1 AND peer = ?2 AND what IN (?3, ?4))"
                    ),
                    params![pair_id, peer, ANSWERED, ASKED],
                    |r| r.get(0),
                )?;
                let here: u32 = tx.query_row(&format!("{files} AND seq > 0"), [pair_id], |r| r.get(0))?;
                let rest = match stop.0.count == left {
                    true => Some(stop),
                    false => arriving(
                        &GuardConfig::default().still_asking(),
                        here,
                        here.saturating_sub(left),
                        left,
                    ),
                };
                reading.stop = reading.stop.take().or(rest);
            }
            turn(&tx, pair_id, peer, ANSWERED, ASKED)?;
        }
        if any {
            save(&tx, pair_id, &holds)?;
        }
        tx.commit()?;
        // Also what the run saved after the stop was pressed.
        self.doubt_agreed(pair_id)?;
        Ok(any)
    }

    /// The files and folders a stop is about that nobody answered.
    pub fn asked_about(&self, pair_id: &str, at: &StopAt) -> Result<HashSet<String>> {
        held(&self.conn, pair_id, at.peer(), ASKED)
    }

    /// Every file of the folder that waits for the person, whichever stop it is in: nothing may delete it
    /// unasked, however few there are. One they want back waits too, until it is.
    pub fn waiting(&self, pair_id: &str) -> Result<HashSet<String>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT key FROM device_held WHERE pair_id = ?1 AND what IN (?2, ?3, ?4)")?;
        let rows = stmt.query_map(params![pair_id, ASKED, UNSEEN, WANTED], |r| r.get(0))?;
        let mut all = rows.collect::<rusqlite::Result<HashSet<String>>>()?;
        let holds = self.device_holds(pair_id)?;
        let from = holds.from.iter().map(|(p, r)| (p.as_str(), r.answer));
        for (peer, answer) in from.chain([(HERE, holds.here_answer)]) {
            if answer == Some(Answer::Restore) {
                all.extend(held(&self.conn, pair_id, peer, ANSWERED)?);
            }
        }
        Ok(all)
    }

    /// The ones the person's answer is about.
    pub fn answered_about(&self, pair_id: &str, at: &StopAt) -> Result<HashSet<String>> {
        held(&self.conn, pair_id, at.peer(), ANSWERED)
    }

    /// Whether the person's yes to `peer`'s deletion of `key` stands now: a run that goes by it may take a
    /// while, and they can say otherwise meanwhile.
    pub fn still_agreed(&self, pair_id: &str, peer: &str, key: &str) -> Result<bool> {
        let answered = self
            .conn
            .prepare_cached(
                "SELECT 1 FROM device_held WHERE pair_id = ?1 AND peer = ?2 AND what = ?3 AND key = ?4",
            )?
            .exists(params![pair_id, peer, ANSWERED, key])?;
        let holds = self.device_holds(pair_id)?;
        let answer = holds.from.get(peer).and_then(|r| r.answer);
        Ok(answered && answer == Some(Answer::Approve))
    }

    /// Drive's part of a run stopped to ask about the deletion of `keys`; `kind` tells stops apart that
    /// are about no files. Returns whether it is the stop that was there before.
    pub fn put_drive_stop(&self, pair_id: &str, kind: &str, keys: &[String]) -> Result<bool> {
        let id = name_stop(&format!("{DRIVE} {kind}"), &keys.iter().cloned().collect());
        let same = self.shown_id(pair_id)?.as_deref() == Some(id.as_str());
        self.drop_kept_yes(pair_id)?;
        put_asked_about(&self.conn, pair_id, DRIVE, keys)?;
        self.set_stop_id(pair_id, &id)?;
        Ok(same)
    }

    /// The folder has no Drive part any more: nothing of it waits.
    pub fn drop_drive_stop(&self, pair_id: &str) -> Result<()> {
        self.drop_kept_yes(pair_id)?;
        forget(&self.conn, pair_id, DRIVE, ASKED)?;
        forget(&self.conn, pair_id, DRIVE, UNSEEN)
    }

    /// What Drive's own stop is about.
    pub fn drive_stop(&self, pair_id: &str) -> Result<HashSet<String>> {
        held(&self.conn, pair_id, DRIVE, ASKED)
    }

    /// Drive's part looked at the folder again. The files it asked about before that aren't settled, as
    /// `settled` says, and aren't among the ones it asks about now, wait on without being shown: they
    /// were out of its sight this time. `back`: both sides have the file, so nothing is asked about it as
    /// gone from here either.
    pub fn end_drive_stop(
        &self,
        pair_id: &str,
        settled: impl Fn(&str) -> bool,
        back: impl Fn(&str) -> bool,
    ) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        turn(&tx, pair_id, DRIVE, ASKED, UNSEEN)?;
        for k in held(&tx, pair_id, DRIVE, UNSEEN)?.iter().filter(|k| settled(k)) {
            tx.prepare_cached(
                "DELETE FROM device_held WHERE pair_id = ?1 AND peer = ?2 AND what = ?3 AND key = ?4",
            )?
            .execute(params![pair_id, DRIVE, UNSEEN, k])?;
        }
        for what in [ASKED, UNSEEN, WANTED] {
            for k in held(&tx, pair_id, HERE, what)?.iter().filter(|k| back(k)) {
                tx.prepare_cached(
                    "DELETE FROM device_held WHERE pair_id = ?1 AND peer = ?2 AND what = ?3 AND key = ?4",
                )?
                .execute(params![pair_id, HERE, what, k])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Files that go back to where they are missing: the next scan makes the ones the devices know
    /// newer than any deletion a device may still bring.
    pub fn restoring(&self, pair_id: &str, keys: &[String]) -> Result<()> {
        put_held(&self.conn, pair_id, HERE, keys, RESTORED)
    }

    pub fn restored(&self, pair_id: &str) -> Result<HashSet<String>> {
        held(&self.conn, pair_id, HERE, RESTORED)
    }

    /// Files a person's choice in Wasl took away, by their names here: the next scan finds them gone, and
    /// that is no deletion to ask about.
    pub fn chosen_away(&self, pair_id: &str, rel: &str) -> Result<()> {
        put_held(&self.conn, pair_id, HERE, &[rel.to_owned()], CHOSEN)
    }

    /// The choice was undone: the file is one like any other.
    pub fn not_chosen_away(&self, pair_id: &str, rel: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM device_held WHERE pair_id = ?1 AND peer = ?2 AND what = ?3 AND key = ?4",
            params![pair_id, HERE, CHOSEN, rel],
        )?;
        Ok(())
    }

    pub fn chosen(&self, pair_id: &str) -> Result<HashSet<String>> {
        held(&self.conn, pair_id, HERE, CHOSEN)
    }

    /// Which stop `pair_id`'s stored one is. `None` without one, and for one from an earlier release.
    pub fn shown_id(&self, pair_id: &str) -> Result<Option<String>> {
        let id = self
            .conn
            .query_row(
                "SELECT stop_id FROM blocked_plans WHERE pair_id = ?1",
                [pair_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(id.flatten())
    }

    pub fn set_stop_id(&self, pair_id: &str, id: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE blocked_plans SET stop_id = ?2 WHERE pair_id = ?1",
            [pair_id, id],
        )?;
        Ok(())
    }

    /// Files `peer` sends in the reading that is on, with a content that is here under another name:
    /// each may be where one deleted file went. Noted before they are made here.
    pub fn note_came(&self, pair_id: &str, peer: &str, keys: &[String]) -> Result<()> {
        put_held(&self.conn, pair_id, peer, keys, CAME)
    }

    pub fn came(&self, pair_id: &str, peer: &str) -> Result<HashSet<String>> {
        held(&self.conn, pair_id, peer, CAME)
    }

    /// Forgets what is held of the devices `of` picks: there is nothing to ask about them any more.
    /// What was held is read again if they are read again.
    pub fn drop_device_stops(&self, pair_id: &str, of: impl Fn(&str) -> bool) -> Result<()> {
        let mut holds = self.device_holds(pair_id)?;
        let tx = self.conn.unchecked_transaction()?;
        // Another device may have brought the same deletions, agreed to: nothing is left to ask.
        let mut empty: HashSet<String> = HashSet::new();
        for (peer, _) in holds
            .from
            .iter()
            .filter(|(_, r)| r.stop.is_some() && r.answer.is_none())
        {
            let left: bool = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM device_held h JOIN device_index i ON i.pair_id = h.pair_id
                 AND i.key = h.key WHERE h.pair_id = ?1 AND h.peer = ?2 AND h.what = ?3 AND i.deleted = 0)",
                params![pair_id, peer, ASKED],
                |r| r.get(0),
            )?;
            if !left {
                empty.insert(peer.clone());
            }
        }
        let held = |r: &Reading| r.stop.is_some() || r.answered.is_some() || r.left_out;
        let dropped = |p: &str, r: &Reading| held(r) && (of(p) || empty.contains(p));
        for (peer, reading) in holds.from.iter().filter(|(p, r)| dropped(p, r)) {
            begin_again(&tx, pair_id, peer, reading.begun)?;
            forget(&tx, pair_id, peer, ASKED)?;
            forget(&tx, pair_id, peer, ANSWERED)?;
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
}

/// The settings row of [`Store::keep_yes`].
fn kept_key(pair_id: &str) -> String {
    format!("kept_yes:{pair_id}")
}

/// Whether the question the folder waits with is Drive's own, answered or not.
pub(crate) fn drive_asks(conn: &Connection, pair_id: &str) -> Result<bool> {
    let stopped = conn
        .prepare_cached("SELECT 1 FROM blocked_plans WHERE pair_id = ?1")?
        .exists([pair_id])?;
    Ok(stopped && load(conn, pair_id)?.shown.is_none())
}

/// The folder doesn't sync with Drive any more: the files Drive asked about, or whose yes still waited for
/// it, are asked about for the devices, however few they are.
pub(crate) fn ask_here_instead_of_drive(conn: &Connection, pair_id: &str) -> Result<()> {
    let kept = conn
        .prepare_cached("SELECT 1 FROM settings WHERE key = ?1")?
        .exists([kept_key(pair_id)])?;
    let mut keys = HashSet::new();
    if kept {
        keys.extend(held(conn, pair_id, DRIVE, ANSWERED)?);
    }
    if drive_asks(conn, pair_id)? {
        keys.extend(held(conn, pair_id, DRIVE, ASKED)?);
        forget(conn, pair_id, DRIVE, ASKED)?;
    }
    if keys.is_empty() {
        return Ok(());
    }
    let keys: Vec<String> = keys.into_iter().collect();
    leave_out(conn, pair_id, &keys)?;
    put_held(conn, pair_id, HERE, &keys, ASKED)?;
    let mut holds = load(conn, pair_id)?;
    if holds.here_answer.is_some() && held(conn, pair_id, HERE, ANSWERED)?.is_empty() {
        holds.here_answer = None;
        save(conn, pair_id, &holds)?;
    }
    Ok(())
}

pub(crate) fn forget_kept_yes(conn: &Connection, pair_id: &str) -> Result<()> {
    if conn.execute("DELETE FROM settings WHERE key = ?1", [kept_key(pair_id)])? > 0 {
        forget(conn, pair_id, DRIVE, ANSWERED)?;
    }
    Ok(())
}

/// The name of a stop: the same files at the same place have the same one.
fn name_stop(at: &str, keys: &HashSet<String>) -> String {
    let mut sorted: Vec<&String> = keys.iter().collect();
    sorted.sort();
    let mut hash = blake3::Hasher::new();
    hash.update(at.as_bytes());
    for k in sorted {
        hash.update(b"\0").update(k.as_bytes());
    }
    hash.finalize().to_hex()[..16].to_owned()
}

/// Forgets everything held in a folder. What was left out of a reading is read again if the devices are
/// ever read again.
pub(crate) fn forget_all(conn: &Connection, pair_id: &str) -> Result<()> {
    for (peer, reading) in &load(conn, pair_id)?.from {
        begin_again(conn, pair_id, peer, reading.begun)?;
    }
    conn.execute("DELETE FROM device_holds WHERE pair_id = ?1", [pair_id])?;
    conn.execute(
        "DELETE FROM device_held WHERE pair_id = ?1 AND peer <> ?2",
        [pair_id, DRIVE],
    )?;
    Ok(())
}

/// Part of saving a scan: it carried out the answer about what is gone from here (`answered`), made what
/// was restored newer (`renewed`), and holds these files or could not see them (`unseen`): they wait for
/// the person from now on, however the run ends. Files the person wants back wait until they are in
/// `here`, what the scan found. It has seen what became of the files in `chosen`.
pub(crate) fn put_scan(
    conn: &Connection,
    pair_id: &str,
    answered: bool,
    renewed: &[String],
    unseen: &[String],
    here: &HashSet<&str>,
    chosen: &HashSet<String>,
) -> Result<()> {
    for k in chosen {
        conn.prepare_cached(
            "DELETE FROM device_held WHERE pair_id = ?1 AND peer = ?2 AND what = ?3 AND key = ?4",
        )?
        .execute(params![pair_id, HERE, CHOSEN, k])?;
    }
    for k in held(conn, pair_id, HERE, WANTED)? {
        if here.contains(k.as_str()) {
            conn.prepare_cached(
                "DELETE FROM device_held WHERE pair_id = ?1 AND peer = ?2 AND what = ?3 AND key = ?4",
            )?
            .execute(params![pair_id, HERE, WANTED, k])?;
        }
    }
    if answered {
        let mut holds = load(conn, pair_id)?;
        if holds.here_answer == Some(Answer::Restore) {
            turn(conn, pair_id, HERE, ANSWERED, WANTED)?;
        }
        (holds.here, holds.here_answer) = (None, None);
        save(conn, pair_id, &holds)?;
        forget(conn, pair_id, HERE, ANSWERED)?;
    }
    for k in renewed {
        conn.prepare_cached(
            "DELETE FROM device_held WHERE pair_id = ?1 AND peer = ?2 AND what = ?3 AND key = ?4",
        )?
        .execute(params![pair_id, HERE, RESTORED, k])?;
    }
    forget(conn, pair_id, HERE, UNSEEN)?;
    put_held(conn, pair_id, HERE, unseen, UNSEEN)
}

fn begin_again(conn: &Connection, pair_id: &str, peer: &str, begun: u64) -> Result<()> {
    conn.execute(
        "UPDATE peer_progress SET since = ?3 WHERE pair_id = ?1 AND peer = ?2 AND since > ?3",
        params![pair_id, peer, crate::to_i64(begun)],
    )?;
    Ok(())
}

fn held(conn: &Connection, pair_id: &str, peer: &str, what: i64) -> Result<HashSet<String>> {
    let mut stmt =
        conn.prepare_cached("SELECT key FROM device_held WHERE pair_id = ?1 AND peer = ?2 AND what = ?3")?;
    let rows = stmt.query_map(params![pair_id, peer, what], |r| r.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn forget(conn: &Connection, pair_id: &str, peer: &str, what: i64) -> Result<()> {
    conn.execute(
        "DELETE FROM device_held WHERE pair_id = ?1 AND peer = ?2 AND what = ?3",
        params![pair_id, peer, what],
    )?;
    Ok(())
}

/// The answer about what is gone from here is not about `keys`.
fn leave_out(conn: &Connection, pair_id: &str, keys: &[String]) -> Result<()> {
    for k in keys {
        conn.prepare_cached(
            "DELETE FROM device_held WHERE pair_id = ?1 AND peer = ?2 AND what = ?3 AND key = ?4",
        )?
        .execute(params![pair_id, HERE, ANSWERED, k])?;
    }
    Ok(())
}

/// An answer about `peer`'s deletions was carried out for the files that aren't here any more.
fn forget_done(conn: &Connection, pair_id: &str, peer: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM device_held WHERE pair_id = ?1 AND peer = ?2 AND what = ?3 AND key NOT IN
         (SELECT key FROM device_index WHERE pair_id = ?1 AND deleted = 0)",
        params![pair_id, peer, ANSWERED],
    )?;
    Ok(())
}

/// The person wants the files of the stop at `at` kept. An older yes to another device's deletions that
/// wasn't carried out yet is for none of them any more (#224). One that was for nothing else becomes the same
/// answer; else the yes goes on for its other files, and these are a question of that device's again, if they
/// still are to go when it is read: also when the device they are kept from now has left the folder by then.
fn keep_from_the_others(conn: &Connection, pair_id: &str, at: &str, holds: &mut DeviceHolds) -> Result<()> {
    let older = |(peer, r): &(&String, &mut Reading)| *peer != at && r.answer == Some(Answer::Approve);
    for (peer, reading) in holds.from.iter_mut().filter(older) {
        let (theirs, wanted) = (
            "SELECT key FROM device_held WHERE pair_id = ?1 AND peer = ?2 AND what = ?4",
            "SELECT key FROM device_held WHERE pair_id = ?1 AND peer = ?3 AND what = ?4",
        );
        let any = |sql: &str| -> rusqlite::Result<bool> {
            conn.query_row(sql, params![pair_id, peer, at, ANSWERED], |r| r.get(0))
        };
        if !any(&format!("SELECT EXISTS ({theirs} AND key IN ({wanted}))"))? {
            continue;
        }
        let others = any(&format!(
            "SELECT EXISTS (SELECT 1 FROM device_index WHERE pair_id = ?1 AND deleted = 0 AND is_dir = 0
             AND key IN ({theirs}) AND key NOT IN ({wanted}))"
        ))?;
        if others {
            conn.execute(
                &format!(
                    "UPDATE OR REPLACE device_held SET what = ?5
                     WHERE pair_id = ?1 AND peer = ?2 AND what = ?4 AND key IN ({wanted})"
                ),
                params![pair_id, peer, at, ANSWERED, ASKED],
            )?;
        } else {
            reading.answer = Some(Answer::Restore);
        }
        begin_again(conn, pair_id, peer, reading.begun)?;
    }
    Ok(())
}

/// What was one thing about these files is another now.
fn turn(conn: &Connection, pair_id: &str, peer: &str, from: i64, to: i64) -> Result<()> {
    conn.execute(
        "UPDATE OR REPLACE device_held SET what = ?4 WHERE pair_id = ?1 AND peer = ?2 AND what = ?3",
        params![pair_id, peer, from, to],
    )?;
    Ok(())
}

fn put_held(conn: &Connection, pair_id: &str, peer: &str, keys: &[String], what: i64) -> Result<()> {
    let mut put = conn.prepare_cached(
        "INSERT OR IGNORE INTO device_held (pair_id, peer, key, what) VALUES (?1, ?2, ?3, ?4)",
    )?;
    for k in keys {
        put.execute(params![pair_id, peer, k, what])?;
    }
    Ok(())
}

fn put_asked_about(conn: &Connection, pair_id: &str, peer: &str, keys: &[String]) -> Result<()> {
    forget(conn, pair_id, peer, ASKED)?;
    put_held(conn, pair_id, peer, keys, ASKED)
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
        && note.reading.is_some()
    {
        // The answer came while this was read, to the same question: the next pull goes by it. Also when
        // the part that was read had none of its files.
        return begin_again(conn, pair_id, peer, stored.begun);
    }
    for k in &note.used {
        conn.prepare_cached(
            "DELETE FROM device_held WHERE pair_id = ?1 AND peer = ?2 AND key = ?3 AND what = ?4",
        )?
        .execute(params![pair_id, peer, k, CAME])?;
    }
    for k in &note.back {
        conn.prepare_cached(
            "DELETE FROM device_held WHERE pair_id = ?1 AND peer = ?2 AND key = ?3 AND what = ?4",
        )?
        .execute(params![pair_id, peer, k, ANSWERED])?;
    }
    if let Some(ask) = &note.ask {
        put_asked_about(conn, pair_id, peer, ask)?;
    }
    let stored = holds.from.get(peer);
    if let Some(stored) = stored.filter(|r| r.answer == Some(Answer::Restore))
        && note.went_by == Some(Answer::Approve)
    {
        // The yes this went by was taken back meanwhile: the next pull goes by the newer answer.
        return begin_again(conn, pair_id, peer, stored.begun);
    }
    if note.reading.as_ref().is_some_and(|r| r.answer.is_none()) {
        // The answer is carried out: it says nothing about the next question.
        forget(conn, pair_id, peer, ANSWERED)?;
    } else if note.reading.is_some() {
        // Nor does the rest of one say anything about a file that went by it, should that come back.
        forget_done(conn, pair_id, peer)?;
    }
    match note.reading {
        Some(r) => {
            holds.from.insert(peer.to_owned(), r);
        }
        None => {
            holds.from.remove(peer);
            conn.execute(
                "DELETE FROM device_held WHERE pair_id = ?1 AND peer = ?2 AND (what <> ?4 OR NOT ?3)",
                params![pair_id, peer, note.unfinished, CAME],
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
