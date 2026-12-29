//! News between devices: telling each one that a folder changed here, and reading what one said of
//! its own once there is a connection for it. What is still to be told or read is in the store
//! (`device_news`), so a device that was away, a restart or a crash only puts it off (wasl#142).

use super::*;
use futures_util::future::join_all;
use tokio::task::JoinSet;

/// How long a device may take to take a message in before it is left for later.
const TELL_WAIT: Duration = Duration::from_secs(5);

/// What makes [`follow_news`] look again.
pub(super) enum Look {
    /// A connection to this device was made.
    Connected(DeviceId),
    /// A folder was saved: another connection may take it now.
    Saved,
    /// Groups are compared now, as every [`GROUP_EVERY`]: what couldn't be told over a connection
    /// that stayed open is tried again. No timer of its own, so an idle device wakes no more often.
    Again,
}

impl Devices {
    /// Tells every device that hasn't been told what changed here, over a connection the folder may
    /// use. One without a connection is told when it has one. `only`: this folder.
    pub(super) async fn tell_news(&self, only: Option<&str>) {
        let to_tell = {
            // With the group locked: no row is written for a device that is being removed.
            let g = self.group();
            let mut ids: HashSet<DeviceId> = g.state().devices().iter().map(|d| d.id).collect();
            ids.remove(&self.key.id());
            let members: Vec<String> = ids.iter().map(DeviceId::to_string).collect();
            let mut s = self.store.lock();
            let _ = s.spread_device_news(only, &members);
            let rows = s.device_news(only).unwrap_or_default();
            ids.retain(|id| rows.iter().any(|(_, to, _)| *to == id.to_string()));
            ids
        };
        join_all(to_tell.into_iter().map(|id| self.tell(id, only))).await;
    }

    /// One at a time for each device: a run that ends as the device connects doesn't tell it twice.
    async fn tell(&self, id: DeviceId, only: Option<&str>) {
        let turn = {
            let mut telling = self.telling.lock().unwrap_or_else(|p| p.into_inner());
            telling.entry(id).or_default().clone()
        };
        let _turn = turn.lock().await;
        let device = id.to_string();
        let mut rows = self.store.lock().device_news(only).unwrap_or_default();
        rows.retain(|(_, to, _)| *to == device);
        for (pair_id, _, n) in rows {
            let (pair, share, seq, allowed) = {
                let s = self.store.lock();
                let share = s.share_id(&pair_id).ok().flatten();
                (
                    s.get_pair(&pair_id).ok().flatten(),
                    share.and_then(|s| ShareId::from_hex(&s)),
                    s.index_seq(&pair_id).ok().flatten(),
                    s.share_allows(&pair_id, &device),
                )
            };
            if let Ok(false) = allowed {
                // No longer shared with it.
                let _ = self.store.lock().device_told(&pair_id, &device, n);
                continue;
            }
            let (Some(pair), Some(share), Some(seq)) = (pair, share, seq) else {
                continue;
            };
            // Nothing of a folder is given before it is started: told now, the other would read nothing.
            // Nor while its conditions hold it: told when they are met, by the run they start, or soon after.
            if !syncs(&pair) || pair.status.waits_for_preview() || self.conditions.keeps(&pair) {
                continue;
            }
            let Some(link) = self.link_for(id, &pair) else {
                continue;
            };
            match tokio::time::timeout(TELL_WAIT, link.notify(share, seq)).await {
                // Dropped after, not before: a stop in between tells it twice, not never.
                Ok(Ok(())) => {
                    let _ = self.store.lock().device_told(&pair_id, &device, n);
                    self.conditions.told(&pair_id, id);
                }
                _ => return,
            }
        }
    }

    /// Runs the folders `id` said changed there and that weren't read since: it can say so before
    /// this device has a connection to read over.
    fn read_news_of(&self, id: DeviceId) {
        let rows = self.store.lock().news_from(&id.to_string());
        for (pair_id, n) in rows.unwrap_or_default() {
            let (pair, allowed) = {
                let s = self.store.lock();
                let device = id.to_string();
                let allowed = s.share_allows(&pair_id, &device);
                if let Ok(false) = allowed {
                    // No longer shared with it: never read.
                    let _ = s.news_read(&pair_id, &device, n);
                }
                (s.get_pair(&pair_id).ok().flatten(), allowed.unwrap_or(false))
            };
            if allowed && pair.is_some_and(|p| syncs(&p) && self.link_for(id, &p).is_some()) {
                let _ = self.run_pair.send(pair_id);
            }
        }
    }
}

/// Tells and reads news when a connection is made or a folder is saved, and tells what is left at
/// [`Look::Again`]. With no news nothing is sent. Ends with the devices.
pub(super) async fn follow_news(devices: Weak<Devices>, mut looks: mpsc::UnboundedReceiver<Look>) {
    // Beside each other: one that doesn't answer holds up nobody else.
    let mut telling = JoinSet::new();
    while let Some(look) = looks.recv().await {
        while telling.try_join_next().is_some() {}
        let Some(d) = devices.upgrade() else { return };
        match look {
            Look::Connected(id) => d.read_news_of(id),
            Look::Saved => d.connected().into_iter().for_each(|id| d.read_news_of(id)),
            Look::Again => {}
        }
        telling.spawn(async move { d.tell_news(None).await });
    }
}
