//! Introductions (docs/INTRODUCTIONS.md, 2026-10): which devices a shared pair is served to, what
//! this device knows of each member, and the folders other devices offer this one.
//!
//! Device IDs are kept as text (`WASL-XXXX-…`), share IDs as hex. The store does not know the
//! group: callers ignore rows naming a device that is no longer a member.

use crate::{Result, Store, StoreError, to_i64, to_u64};
use rusqlite::{OptionalExtension, params};
use std::collections::{HashMap, HashSet, VecDeque};

/// The settings that keep where a device can be reached start with this, then its ID.
const ADDRESSES: &str = "device_addresses:";

/// The setting that is there while this device joins a group: the peer, then what was noted of it.
const JOINING: &str = "joining_device";

/// Where an offer this device received stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OfferState {
    /// Not answered yet: shown to the person.
    New,
    /// Hidden on this device; the sender sees "not accepted yet" and can withdraw it.
    Declined,
    /// A local pair was made for it; kept even after the sender stops offering it.
    Accepted,
}

impl OfferState {
    pub fn as_str(self) -> &'static str {
        match self {
            OfferState::New => "new",
            OfferState::Declined => "declined",
            OfferState::Accepted => "accepted",
        }
    }

    pub fn parse(s: &str) -> Option<OfferState> {
        [OfferState::New, OfferState::Declined, OfferState::Accepted]
            .into_iter()
            .find(|o| o.as_str() == s)
    }
}

/// An offer as a sender makes it, before this device keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewOffer {
    /// The share ID (hex).
    pub share: String,
    pub name: String,
    pub files: u64,
    pub bytes: u64,
    /// Whether the sender also syncs it with Google Drive.
    pub with_drive: bool,
}

/// A folder another device offered this one (§3.3), one row per (share, sender).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceivedOffer {
    /// The share ID (hex).
    pub share: String,
    /// The device that offered it (`WASL-…`).
    pub from_device: String,
    pub name: String,
    pub files: u64,
    pub bytes: u64,
    /// Unix ms, by this device's clock.
    pub first_seen: i64,
    pub state: OfferState,
    /// Whether the sender also syncs it with Google Drive, as it said last.
    pub with_drive: bool,
}

impl Store {
    /// Whether a pair's share is served to every member known here (shares made before
    /// introductions, and shares made without a device list); `None` when it is not shared.
    pub fn share_all_devices(&self, pair_id: &str) -> Result<Option<bool>> {
        Ok(self
            .conn
            .query_row(
                "SELECT all_devices FROM pair_shares WHERE pair_id = ?1",
                [pair_id],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// The devices a pair is shared with by name, sorted.
    pub fn share_devices(&self, pair_id: &str) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT device_id FROM pair_share_devices WHERE pair_id = ?1 ORDER BY device_id",
        )?;
        let rows = stmt.query_map([pair_id], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Whether `device` is on the pair's list.
    pub fn shared_with(&self, pair_id: &str, device: &str) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM pair_share_devices WHERE pair_id = ?1 AND device_id = ?2",
                params![pair_id, device],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Sets who a shared pair is served to: every known member (`all`) and the listed devices,
    /// replacing the list. The pair must be shared already.
    pub fn set_share_scope(&mut self, pair_id: &str, all: bool, devices: &[String]) -> Result<()> {
        let tx = self.conn.transaction()?;
        let n = tx.execute(
            "UPDATE pair_shares SET all_devices = ?2 WHERE pair_id = ?1",
            params![pair_id, all],
        )?;
        if n == 0 {
            return Err(StoreError::Refused(
                "This folder isn't shared yet. Share it first, then choose its devices.".into(),
            ));
        }
        put_share_devices(&tx, pair_id, devices)?;
        tx.commit()?;
        Ok(())
    }

    /// Shares a pair as `share` and sets who it is served to, in one transaction: no device can see
    /// it shared with anyone else in between. A pair that syncs only with Drive syncs with devices
    /// too from now on.
    pub fn share_pair_with(
        &mut self,
        pair_id: &str,
        share: &str,
        all: bool,
        devices: &[String],
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO pair_shares (pair_id, share_id, all_devices) VALUES (?1, ?2, ?3)
             ON CONFLICT (pair_id) DO UPDATE SET
               share_id = excluded.share_id, all_devices = excluded.all_devices",
            params![pair_id, share, all],
        )?;
        put_share_devices(&tx, pair_id, devices)?;
        tx.execute(
            "UPDATE pairs SET route = CASE WHEN drive_folder_id IS NULL THEN 'devices' ELSE 'drive_and_devices' END
             WHERE id = ?1 AND route = 'drive'",
            [pair_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Whether the shared pair `pair_id` may be synced with `device`, either way
    /// (docs/INTRODUCTIONS.md §3.2): the device is on the pair's list, or the pair is shared with
    /// all devices and the device is known here. The one rule for serving a peer and for choosing
    /// the peers a pair pulls from and tells of changes. False when the pair is not shared.
    pub fn share_allows(&self, pair_id: &str, device: &str) -> Result<bool> {
        Ok(self.shared_with(pair_id, device)?
            || (self.share_all_devices(pair_id)? == Some(true) && self.device_known(device)? == Some(true)))
    }

    /// Accepts `from`'s offer of `share` for `pair_id`, in one transaction: the pair is shared
    /// under that share with `from` only, never "all my devices" (§3.3; the person can widen it
    /// later), its route becomes `route` when given (a Drive pair also syncs with devices), and
    /// the offer is marked accepted. Refused when another pair here uses the share, or when the
    /// pair is already shared under another one: replacing it would cut off the devices syncing
    /// it (review of #28). Either everything happens or nothing does.
    pub fn accept_received_share(
        &mut self,
        pair_id: &str,
        share_id: &str,
        from: &str,
        route: Option<wasl_core::Route>,
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        let other_pair: Option<String> = tx
            .query_row(
                "SELECT pair_id FROM pair_shares WHERE share_id = ?1 AND pair_id <> ?2",
                params![share_id, pair_id],
                |r| r.get(0),
            )
            .optional()?;
        if other_pair.is_some() {
            return Err(StoreError::Refused(
                "Another pair here already syncs this folder. Open that pair to change how it syncs.".into(),
            ));
        }
        let current: Option<String> = tx
            .query_row(
                "SELECT share_id FROM pair_shares WHERE pair_id = ?1",
                [pair_id],
                |r| r.get(0),
            )
            .optional()?;
        if current.as_deref().is_some_and(|c| c != share_id) {
            return Err(StoreError::Refused(
                "This pair is already shared with other devices. Choose another folder for the offered one, or stop sharing this pair first.".into(),
            ));
        }
        tx.execute(
            "INSERT INTO pair_shares (pair_id, share_id, all_devices) VALUES (?1, ?2, 0)
             ON CONFLICT (pair_id) DO UPDATE SET all_devices = 0",
            params![pair_id, share_id],
        )?;
        tx.execute("DELETE FROM pair_share_devices WHERE pair_id = ?1", [pair_id])?;
        tx.execute(
            "INSERT INTO pair_share_devices (pair_id, device_id) VALUES (?1, ?2)",
            params![pair_id, from],
        )?;
        if let Some(route) = route {
            let route = match route {
                wasl_core::Route::Drive => "drive",
                wasl_core::Route::DriveAndDevices => "drive_and_devices",
                wasl_core::Route::Devices => "devices",
            };
            tx.execute(
                "UPDATE pairs SET route = ?2 WHERE id = ?1",
                params![pair_id, route],
            )?;
        }
        // An approval, or a plan stopped for one, from before the offer was joined doesn't cover
        // what the devices would bring.
        tx.execute(
            "UPDATE pairs SET hold_for_preview = 1, pending_approval = 0, approve_once = 0 WHERE id = ?1",
            [pair_id],
        )?;
        tx.execute("DELETE FROM blocked_plans WHERE pair_id = ?1", [pair_id])?;
        tx.execute("DELETE FROM device_holds WHERE pair_id = ?1", [pair_id])?;
        // The devices side is what is new here, so it waits too.
        tx.execute(
            "DELETE FROM settings WHERE key = ?1",
            [crate::pairs::drive_waits_key(pair_id)],
        )?;
        if current.is_none() {
            // How far the devices were read under an earlier share says nothing about this one.
            tx.execute("DELETE FROM peer_progress WHERE pair_id = ?1", [pair_id])?;
        }
        tx.execute(
            "UPDATE received_offers SET state = ?3 WHERE share = ?1 AND from_device = ?2",
            params![share_id, from, OfferState::Accepted.as_str()],
        )?;
        for key in [answered_key(from, share_id), refused_key(from, share_id)] {
            tx.execute("DELETE FROM settings WHERE key = ?1", [key])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// The shared pairs [`Store::share_allows`] with `device`, each once: (pair, share ID). What this
    /// device offers it (docs/INTRODUCTIONS.md §3.3). The ones that name it come first: an answer
    /// holds so many offers and no more, and those were chosen for it.
    pub fn shares_offered_to(&self, device: &str) -> Result<Vec<(String, String)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT s.pair_id, s.share_id FROM pair_shares s
             LEFT JOIN pair_share_devices d ON d.pair_id = s.pair_id AND d.device_id = ?1
             WHERE d.device_id IS NOT NULL
                OR (s.all_devices = 1
                    AND EXISTS (SELECT 1 FROM device_notes n WHERE n.device_id = ?1 AND n.known = 1))
             ORDER BY d.device_id IS NULL, s.pair_id",
        )?;
        let rows = stmt.query_map([device], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Files and bytes in this device's index of a pair (deleted entries, folders and what a rule
    /// leaves out, at sequence 0, not counted).
    ///
    /// `None` when the pair has no index at all: it was never synced with a device, or always empty.
    pub fn index_totals(&self, pair_id: &str) -> Result<Option<(u64, u64)>> {
        let (rows, files, bytes): (i64, i64, i64) = self.conn.query_row(
            "SELECT COUNT(*), COUNT(live), COALESCE(SUM(live), 0) FROM
             (SELECT CASE WHEN deleted = 0 AND is_dir = 0 AND seq > 0 THEN COALESCE(size, 0) END AS live
              FROM device_index WHERE pair_id = ?1)",
            [pair_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        Ok((rows > 0).then(|| (to_u64(files), to_u64(bytes))))
    }

    /// Whether this device has any note on members yet (none before introductions first ran).
    pub fn has_device_notes(&self) -> Result<bool> {
        Ok(self
            .conn
            .query_row("SELECT 1 FROM device_notes LIMIT 1", [], |_| Ok(()))
            .optional()?
            .is_some())
    }

    /// Whether `device` is known here; `None` when there is no note on it.
    pub fn device_known(&self, device: &str) -> Result<Option<bool>> {
        Ok(self
            .conn
            .query_row(
                "SELECT known FROM device_notes WHERE device_id = ?1",
                [device],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Notes `peer`, whose group this device is about to join, as known, and what was noted before
    /// beside it, until [`Store::end_join`]: a stop before the group is saved can then be undone.
    pub fn start_join(&mut self, peer: &str) -> Result<()> {
        let before = match self.device_known(peer)? {
            Some(true) => "known",
            Some(false) => "new",
            None => "none",
        };
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            [JOINING, &format!("{peer} {before}")],
        )?;
        tx.execute(
            "INSERT INTO device_notes (device_id, known) VALUES (?1, 1)
             ON CONFLICT (device_id) DO UPDATE SET known = 1",
            [peer],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// The device whose group this one was joining, while [`Store::end_join`] hasn't been called.
    pub fn join_started(&self) -> Result<Option<String>> {
        let started = self.setting(JOINING)?;
        Ok(started.and_then(|s| Some(s.split_once(' ')?.0.to_owned())))
    }

    /// Ends what [`Store::start_join`] began. Not `joined`, the note on the peer is what it was.
    pub fn end_join(&mut self, joined: bool) -> Result<()> {
        let started = self.setting(JOINING)?;
        let tx = self.conn.transaction()?;
        if let Some((peer, before)) = started.as_deref().and_then(|s| s.split_once(' '))
            && !joined
        {
            match before {
                "known" => 0,
                "new" => tx.execute("UPDATE device_notes SET known = 0 WHERE device_id = ?1", [peer])?,
                _ => tx.execute("DELETE FROM device_notes WHERE device_id = ?1", [peer])?,
            };
        }
        tx.execute("DELETE FROM settings WHERE key = ?1", [JOINING])?;
        tx.commit()?;
        Ok(())
    }

    /// Every note: (device, known).
    pub fn device_notes(&self) -> Result<Vec<(String, bool)>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT device_id, known FROM device_notes ORDER BY device_id")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Keeps what `device` says it is in its note. True if that is new here; a device with no note
    /// keeps none.
    pub fn set_device_kind(&self, device: &str, kind: &str) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE device_notes SET kind = ?2 WHERE device_id = ?1 AND kind IS NOT ?2",
            params![device, kind],
        )? > 0)
    }

    /// What each device that has said is: (device, kind).
    pub fn device_kinds(&self) -> Result<Vec<(String, String)>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT device_id, kind FROM device_notes WHERE kind IS NOT NULL")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Sets the note on `device`.
    pub fn set_device_known(&self, device: &str, known: bool) -> Result<()> {
        self.conn.execute(
            "INSERT INTO device_notes (device_id, known) VALUES (?1, ?2)
             ON CONFLICT (device_id) DO UPDATE SET known = excluded.known",
            params![device, known],
        )?;
        Ok(())
    }

    /// Notes `device` as `known` unless it has a note already. True if a note was made.
    pub fn note_device(&self, device: &str, known: bool) -> Result<bool> {
        Ok(self.conn.execute(
            "INSERT OR IGNORE INTO device_notes (device_id, known) VALUES (?1, ?2)",
            params![device, known],
        )? > 0)
    }

    /// Notes that a connection to `device` was open at `at` (Unix ms). Never moves a time back.
    pub fn note_device_seen(&self, device: &str, at: i64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO device_seen (device_id, last_seen_at) VALUES (?1, ?2)
             ON CONFLICT (device_id) DO UPDATE SET last_seen_at = MAX(last_seen_at, excluded.last_seen_at)",
            params![device, at],
        )?;
        Ok(())
    }

    /// When each device was last connected: (device, Unix ms).
    pub fn devices_seen(&self) -> Result<Vec<(String, i64)>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT device_id, last_seen_at FROM device_seen ORDER BY device_id")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// What is kept about where `device` can be reached, as `wasl-devices` wrote it. A row of the
    /// settings rather than a table: a new table is a new schema version, and the release before
    /// this one would then refuse the store.
    pub fn device_addresses(&self, device: &str) -> Result<Option<String>> {
        self.setting(&format!("{ADDRESSES}{device}"))
    }

    pub fn set_device_addresses(&self, device: &str, addresses: &str) -> Result<()> {
        self.set_setting(&format!("{ADDRESSES}{device}"), addresses)
    }

    /// Drops the addresses of every device not in `devices`.
    pub fn keep_device_addresses_of(&self, devices: &[String]) -> Result<()> {
        let mut stmt = self
            .conn
            .prepare("SELECT key FROM settings WHERE key GLOB 'device_addresses:*'")?;
        let keys = stmt
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        for key in keys {
            if !devices.iter().any(|d| key.strip_prefix(ADDRESSES) == Some(d)) {
                self.remove_setting(&key)?;
            }
        }
        Ok(())
    }

    /// Keeps the name of a device this one was grouped with before it was reset, to say so when
    /// that device is dialled again. Not one of the rows [`Store::forget_all_devices`] clears: it
    /// is in no list, and a second reset must not lose it.
    pub fn keep_former_device(&self, device: &str, name: &str) -> Result<()> {
        self.set_setting(&format!("former_device:{device}"), name)
    }

    /// Drops the name of `device`, which is in the group again, or with none that of all of them.
    pub fn forget_former_devices(&self, device: Option<&str>) -> Result<()> {
        self.conn.execute(
            "DELETE FROM settings WHERE key GLOB 'former_device:*'
             AND (?1 IS NULL OR key = 'former_device:' || ?1)",
            [device],
        )?;
        Ok(())
    }

    /// The name of `device` if this one was grouped with it before it was reset.
    pub fn former_device(&self, device: &str) -> Result<Option<String>> {
        self.setting(&format!("former_device:{device}"))
    }

    /// Forgets everything keyed to `device`: its note, when it was last seen, the folders shared
    /// with it by name, the folders it offered, how far its indexes were read and its addresses. For a device
    /// the group removed (wasl#13): nothing about it may resurface in a list. One transaction.
    pub fn forget_device(&mut self, device: &str) -> Result<()> {
        let tx = self.conn.transaction()?;
        for sql in [
            "DELETE FROM device_notes WHERE device_id = ?1",
            "DELETE FROM device_seen WHERE device_id = ?1",
            "DELETE FROM pair_share_devices WHERE device_id = ?1",
            "DELETE FROM received_offers WHERE from_device = ?1",
            "DELETE FROM peer_progress WHERE peer = ?1",
            "DELETE FROM device_news WHERE device_id = ?1",
            "DELETE FROM settings WHERE key = 'peer_name:' || ?1",
            "DELETE FROM settings WHERE key = 'former_device:' || ?1",
            "DELETE FROM settings WHERE key = 'device_addresses:' || ?1",
        ] {
            tx.execute(sql, [device])?;
        }
        // Offers declined only because of a no to it: another device's no stands for them, or they
        // are asked about now.
        let answered: Vec<(String, String)> = {
            let mut stmt = tx.prepare(
                "SELECT o.share, o.from_device FROM received_offers o
                 JOIN settings n ON n.key = 'offer_answered:' || o.from_device || ':' || o.share
                 WHERE n.value = ?1",
            )?;
            let rows = stmt.query_map([device], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        for (share, from) in answered {
            ask_again(&tx, &share, &from)?;
        }
        drop_notes_of_gone_offers(&tx)?;
        tx.commit()?;
        Ok(())
    }

    /// Forgets every device ([`Store::forget_device`] for all of them): this device was removed
    /// from its group, or reset, and starts a group of its own.
    pub fn forget_all_devices(&mut self) -> Result<()> {
        let tx = self.conn.transaction()?;
        for sql in [
            "DELETE FROM device_notes",
            "DELETE FROM device_seen",
            "DELETE FROM pair_share_devices",
            "DELETE FROM received_offers",
            "DELETE FROM peer_progress",
            "DELETE FROM device_news",
            // The names members said they go by (`peer_name:<id>`).
            "DELETE FROM settings WHERE key >= 'peer_name:' AND key < 'peer_name;'",
            "DELETE FROM settings WHERE key GLOB 'device_addresses:*'",
            "DELETE FROM settings WHERE key GLOB 'peer_has:*'",
            "DELETE FROM settings WHERE key = 'joining_device'",
        ] {
            tx.execute(sql, [])?;
        }
        drop_notes_of_gone_offers(&tx)?;
        tx.commit()?;
        Ok(())
    }

    /// Every offer received, oldest first.
    pub fn received_offers(&self) -> Result<Vec<ReceivedOffer>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT share, from_device, name, files, bytes, first_seen, state,
                    EXISTS (SELECT 1 FROM settings WHERE key = 'offer_with_drive:' || from_device || ':' || share)
             FROM received_offers
             ORDER BY first_seen, share, from_device",
        )?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(offer_row(r)?);
        }
        Ok(out)
    }

    /// The offer of `share` from `from`.
    pub fn received_offer(&self, share: &str, from: &str) -> Result<Option<ReceivedOffer>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT share, from_device, name, files, bytes, first_seen, state,
                    EXISTS (SELECT 1 FROM settings WHERE key = 'offer_with_drive:' || from_device || ':' || share)
             FROM received_offers
             WHERE share = ?1 AND from_device = ?2",
        )?;
        let mut rows = stmt.query(params![share, from])?;
        match rows.next()? {
            Some(r) => Ok(Some(offer_row(r)?)),
            None => Ok(None),
        }
    }

    /// Takes in what `from` offers now. `from` is the device the transport authenticated, never a
    /// value from the offer, and each offer is kept under (share, sender): a member offering
    /// another device's share ID adds its own row beside the real sender's, never in its place
    /// (security review 2026-10). New offers are added as `new`, or as declined when the person
    /// said no to the same folder, by the same name, from another device kept here
    /// ([`answer_by_others_no`]). They are first seen at `now` (this device's clock); known ones
    /// get the latest name and counts, their state and first sighting stay; offers from `from` it
    /// no longer makes are dropped unless accepted. An empty name means there is none to show: such
    /// an offer is still made, so it is not dropped, and nothing in it is taken over. True if
    /// anything changed.
    pub fn put_received_offers(&mut self, from: &str, offers: &[NewOffer], now: i64) -> Result<bool> {
        self.take_offers(from, offers, now, "accepted")
    }

    /// [`Store::put_received_offers`] for an answer that may leave folders out: from beyond the home
    /// network, where `from` leaves out the ones it keeps to it, or a full one, which had no room
    /// for more. A missing one was not withdrawn, so what the person declined stays declined: it
    /// would be asked again as soon as it is back.
    pub fn put_some_received_offers(&mut self, from: &str, offers: &[NewOffer], now: i64) -> Result<bool> {
        self.take_offers(from, offers, now, "declined")
    }

    /// `also_kept`: a state whose offers stay when `from` no longer makes them, besides accepted.
    fn take_offers(&mut self, from: &str, offers: &[NewOffer], now: i64, also_kept: &str) -> Result<bool> {
        let tx = self.conn.transaction()?;
        let mut changed = 0;
        {
            let mut put = tx.prepare_cached(
                "INSERT INTO received_offers (share, from_device, name, files, bytes, first_seen, state)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'new')
                 ON CONFLICT (share, from_device) DO UPDATE SET
                   name = excluded.name, files = excluded.files, bytes = excluded.bytes
                 WHERE (received_offers.name, received_offers.files, received_offers.bytes)
                       IS NOT (excluded.name, excluded.files, excluded.bytes)",
            )?;
            let mut held = tx.prepare_cached(
                "SELECT o.name, o.state, n.value IS NOT NULL FROM received_offers o
                 LEFT JOIN settings n ON n.key = 'offer_answered:' || o.from_device || ':' || o.share
                 WHERE o.share = ?1 AND o.from_device = ?2",
            )?;
            for o in offers.iter().filter(|o| !o.name.is_empty()) {
                let before: Option<(String, String, bool)> = held
                    .query_row(params![o.share, from], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                    .optional()?;
                changed += put.execute(params![
                    o.share,
                    from,
                    o.name,
                    to_i64(o.files),
                    to_i64(o.bytes),
                    now
                ])?;
                changed += note_with_drive(&tx, from, &o.share, o.with_drive)?;
                match before {
                    None => answer_by_others_no(&tx, &o.share, from)?,
                    // Another device's no was to the name it had: ask, unless one is to this name.
                    Some((name, _, true)) if name != o.name => ask_again(&tx, &o.share, from)?,
                    // The person's own no was to the name it had then.
                    Some((name, state, false))
                        if name != o.name && state == OfferState::Declined.as_str() =>
                    {
                        tx.execute(
                            "INSERT OR IGNORE INTO settings (key, value) VALUES (?1, ?2)",
                            [&refused_key(from, &o.share), &name],
                        )?;
                    }
                    Some(_) => {}
                }
            }
            let keep: HashSet<&str> = offers.iter().map(|o| o.share.as_str()).collect();
            let mut stmt = tx.prepare_cached(
                "SELECT share FROM received_offers
                 WHERE from_device = ?1 AND state NOT IN ('accepted', ?2)",
            )?;
            let held: Vec<String> = stmt
                .query_map([from, also_kept], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            let mut del =
                tx.prepare_cached("DELETE FROM received_offers WHERE share = ?1 AND from_device = ?2")?;
            for share in held.iter().filter(|s| !keep.contains(s.as_str())) {
                changed += del.execute(params![share, from])?;
            }
            // One accepted from it that it doesn't offer any more: whether it still syncs the
            // folder with Drive isn't known.
            if also_kept == OfferState::Accepted.as_str() {
                let mut stmt = tx.prepare_cached(
                    "SELECT share FROM received_offers WHERE from_device = ?1 AND state = 'accepted'",
                )?;
                let accepted: Vec<String> = stmt
                    .query_map([from], |r| r.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
                for share in accepted.iter().filter(|s| !keep.contains(s.as_str())) {
                    changed += note_with_drive(&tx, from, share, false)?;
                }
            }
        }
        drop_notes_of_gone_offers(&tx)?;
        tx.commit()?;
        Ok(changed > 0)
    }

    /// Keeps at most `per_device` offers that wait for an answer from each device, then at most
    /// `total` in all. The latest go first: the sender still makes them, so they come when others
    /// were answered. The total is cut from the devices with the most waiting, so one device that
    /// offers a lot cannot push out the others' offers (security review 2026-10).
    ///
    /// Not counted and never cut: an answered offer, as a no that is dropped would be asked again,
    /// and an offer of a folder synced here, which is in no list.
    pub fn trim_received_offers(&mut self, per_device: usize, total: usize) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            // Per device: its count, and its offers in the order they go.
            let mut stmt = tx.prepare_cached(
                "SELECT share, from_device FROM received_offers
                 WHERE state = 'new' AND share NOT IN (SELECT share_id FROM pair_shares)
                 ORDER BY first_seen DESC, share DESC",
            )?;
            let rows: Vec<(String, String)> = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            let mut held: HashMap<String, usize> = HashMap::new();
            let mut removable: HashMap<String, VecDeque<String>> = HashMap::new();
            for (share, from) in rows {
                *held.entry(from.clone()).or_default() += 1;
                removable.entry(from).or_default().push_back(share);
            }
            let mut del =
                tx.prepare_cached("DELETE FROM received_offers WHERE share = ?1 AND from_device = ?2")?;
            // 1. Each device down to `per_device`.
            for (from, n) in held.iter_mut() {
                let queue = removable.entry(from.clone()).or_default();
                while *n > per_device {
                    let Some(share) = queue.pop_front() else { break };
                    del.execute(params![share, from])?;
                    *n -= 1;
                }
            }
            // 2. The total, counted again, from the device holding the most each time.
            let mut all: usize = held.values().sum();
            while all > total {
                let Some(from) = held
                    .iter()
                    .filter(|(f, _)| removable.get(*f).is_some_and(|q| !q.is_empty()))
                    .max_by(|a, b| a.1.cmp(b.1).then_with(|| b.0.cmp(a.0)))
                    .map(|(f, _)| f.clone())
                else {
                    break;
                };
                let Some(share) = removable.get_mut(&from).and_then(VecDeque::pop_front) else {
                    break;
                };
                del.execute(params![share, from])?;
                if let Some(count) = held.get_mut(&from) {
                    *count = count.saturating_sub(1);
                }
                all -= 1;
            }
        }
        drop_notes_of_gone_offers(&tx)?;
        tx.commit()?;
        Ok(())
    }

    /// Answers every offer of `share` with no: the pair here that synced it is gone or not shared
    /// any more, and the devices that still sync it would ask for it back at once.
    pub(crate) fn decline_offers_of(&self, share: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE received_offers SET state = 'declined' WHERE share = ?1",
            [share],
        )?;
        self.conn.execute(
            "DELETE FROM settings
             WHERE key GLOB 'offer_answered:*:' || ?1 OR key GLOB 'offer_refused:*:' || ?1",
            [share],
        )?;
        Ok(())
    }

    /// Sets the state of `from`'s offer of `share`. False if there is no such offer.
    pub fn set_offer_state(&self, share: &str, from: &str, state: OfferState) -> Result<bool> {
        self.remove_setting(&answered_key(from, share))?;
        self.remove_setting(&refused_key(from, share))?;
        Ok(self.conn.execute(
            "UPDATE received_offers SET state = ?3 WHERE share = ?1 AND from_device = ?2",
            params![share, from, state.as_str()],
        )? > 0)
    }
}

/// Replaces the devices a pair is shared with by name.
fn put_share_devices(tx: &rusqlite::Transaction<'_>, pair_id: &str, devices: &[String]) -> Result<()> {
    tx.execute("DELETE FROM pair_share_devices WHERE pair_id = ?1", [pair_id])?;
    let mut put =
        tx.prepare_cached("INSERT OR IGNORE INTO pair_share_devices (pair_id, device_id) VALUES (?1, ?2)")?;
    for d in devices {
        put.execute(params![pair_id, d])?;
    }
    Ok(())
}

/// The setting that says whose no declined `from`'s offer of `share`, when it was not said to
/// `from` itself. A row of the settings for the reason given at [`Store::device_addresses`].
fn answered_key(from: &str, share: &str) -> String {
    format!("offer_answered:{from}:{share}")
}

/// The setting that keeps the name `from`'s offer of `share` had when the person said no to it, once
/// the sender calls it something else.
fn refused_key(from: &str, share: &str) -> String {
    format!("offer_refused:{from}:{share}")
}

/// The setting that is there while `from` says it also syncs the folder it offers as `share` with
/// Google Drive. It outlives the answer to the offer: an accepted folder says who keeps the copy.
fn with_drive_key(from: &str, share: &str) -> String {
    format!("offer_with_drive:{from}:{share}")
}

/// Keeps whether `from` also syncs `share` with Google Drive. 1 if that is new here, else 0.
fn note_with_drive(
    tx: &rusqlite::Transaction<'_>,
    from: &str,
    share: &str,
    with_drive: bool,
) -> Result<usize> {
    let sql = if with_drive {
        "INSERT OR IGNORE INTO settings (key, value) VALUES (?1, '1')"
    } else {
        "DELETE FROM settings WHERE key = ?1"
    };
    Ok(tx.execute(sql, [with_drive_key(from, share)])?)
}

/// Makes `from`'s offer of `share`, declined by a no to another device, new again, unless another
/// no speaks for it.
fn ask_again(tx: &rusqlite::Transaction<'_>, share: &str, from: &str) -> Result<()> {
    tx.execute(
        "UPDATE received_offers SET state = 'new' WHERE share = ?1 AND from_device = ?2",
        [share, from],
    )?;
    answer_by_others_no(tx, share, from)
}

/// Declines `from`'s offer of `share`, which is new, when the person said no to that folder by that
/// name from another device kept here, and notes which one: the no is over when that device is
/// removed. A no to a device that is still new here says nothing about the folder, as it can put
/// any name on any share. Nor does one to another name: the person never heard of this folder.
fn answer_by_others_no(tx: &rusqlite::Transaction<'_>, share: &str, from: &str) -> Result<()> {
    let told: Option<String> = tx
        .query_row(
            "SELECT COALESCE(n.value, o.from_device) AS told FROM received_offers o
             LEFT JOIN settings n ON n.key = 'offer_answered:' || o.from_device || ':' || o.share
             LEFT JOIN settings r ON r.key = 'offer_refused:' || o.from_device || ':' || o.share
             WHERE o.share = ?1 AND o.from_device <> ?2 AND o.state = 'declined'
               AND COALESCE(r.value, o.name) = (SELECT name FROM received_offers WHERE share = ?1 AND from_device = ?2)
               AND EXISTS (SELECT 1 FROM device_notes WHERE device_id = o.from_device AND known = 1)
               AND EXISTS (SELECT 1 FROM device_notes
                           WHERE device_id = COALESCE(n.value, o.from_device) AND known = 1)
             ORDER BY n.value IS NOT NULL, o.first_seen, o.from_device LIMIT 1",
            [share, from],
            |r| r.get(0),
        )
        .optional()?;
    let key = answered_key(from, share);
    let Some(told) = told else {
        tx.execute("DELETE FROM settings WHERE key = ?1", [key])?;
        return Ok(());
    };
    tx.execute(
        "UPDATE received_offers SET state = 'declined' WHERE share = ?1 AND from_device = ?2",
        [share, from],
    )?;
    tx.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2)
         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        [key, told],
    )?;
    Ok(())
}

/// Drops what the settings keep about offers that are gone. Each key (`<what>:<from>:<share>`) is
/// taken apart and its offer looked up: comparing every key with every offer took over a second
/// with many devices.
fn drop_notes_of_gone_offers(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    tx.execute(
        "DELETE FROM settings
         WHERE (key GLOB 'offer_answered:*' OR key GLOB 'offer_refused:*' OR key GLOB 'offer_with_drive:*')
         AND NOT EXISTS (SELECT 1 FROM received_offers
                         WHERE from_device = substr(key, instr(key, ':') + 1,
                                                    instr(substr(key, instr(key, ':') + 1), ':') - 1)
                           AND share = substr(key, instr(key, ':') + 1
                                                   + instr(substr(key, instr(key, ':') + 1), ':')))",
        [],
    )?;
    Ok(())
}

fn offer_row(r: &rusqlite::Row<'_>) -> Result<ReceivedOffer> {
    let state: String = r.get(6)?;
    Ok(ReceivedOffer {
        share: r.get(0)?,
        from_device: r.get(1)?,
        name: r.get(2)?,
        files: to_u64(r.get(3)?),
        bytes: to_u64(r.get(4)?),
        first_seen: r.get(5)?,
        state: OfferState::parse(&state)
            .ok_or_else(|| StoreError::Corrupt(format!("offer state {state}")))?,
        with_drive: r.get(7)?,
    })
}
