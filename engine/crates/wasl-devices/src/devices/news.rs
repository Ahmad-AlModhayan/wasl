//! News between devices: telling each one that a folder changed here, and reading what one said of
//! its own once there is a connection for it. What is still to be told or read is in the store
//! (`device_news`), so a device that was away, a restart or a crash only puts it off (wasl#142).

use super::*;
use futures_util::future::join_all;
use tokio::task::JoinSet;

/// How long a device may take to take a message in before it is left for later.
const TELL_WAIT: Duration = Duration::from_secs(5);

/// How often what couldn't be told is tried again, for a connection that stayed open meanwhile.
/// Nothing is sent when there is no news.
const TELL_EVERY: Duration = Duration::from_secs(60);

/// What makes [`follow_news`] look again.
pub(super) enum Look {
    /// A connection to this device was made.
    Connected(DeviceId),
    /// A folder was saved: another connection may take it now.
    Saved,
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
            if !syncs(&pair) {
                continue;
            }
            let Some(link) = self.link_for(id, &pair) else {
                continue;
            };
            match tokio::time::timeout(TELL_WAIT, link.notify(share, seq)).await {
                // Dropped after, not before: a stop in between tells it twice, not never.
                Ok(Ok(())) => {
                    let _ = self.store.lock().device_told(&pair_id, &device, n);
                }
                _ => return,
            }
        }
    }

    /// Runs the folders `id` said changed there and that weren't read since: it can say so before
    /// this device has a connection to read over.
    fn read_news_of(&self, id: DeviceId) {
        let rows = self.store.lock().news_from(&id.to_string());
        for (pair_id, _) in rows.unwrap_or_default() {
            let pair = self.store.lock().get_pair(&pair_id).ok().flatten();
            if pair.is_some_and(|p| syncs(&p) && self.link_for(id, &p).is_some()) {
                let _ = self.run_pair.send(pair_id);
            }
        }
    }
}

/// Tells and reads news when a connection is made or a folder is saved, and tells what is left
/// every [`TELL_EVERY`]. Ends with the devices.
pub(super) async fn follow_news(devices: Weak<Devices>, mut looks: mpsc::UnboundedReceiver<Look>) {
    let mut every = tokio::time::interval(TELL_EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Beside each other: one that doesn't answer holds up nobody else.
    let mut telling = JoinSet::new();
    loop {
        let look = tokio::select! {
            look = looks.recv() => match look {
                Some(look) => Some(look),
                None => return,
            },
            _ = every.tick() => None,
        };
        while telling.try_join_next().is_some() {}
        let Some(d) = devices.upgrade() else { return };
        match look {
            Some(Look::Connected(id)) => d.read_news_of(id),
            Some(Look::Saved) => d.connected().into_iter().for_each(|id| d.read_news_of(id)),
            None => {}
        }
        telling.spawn(async move { d.tell_news(None).await });
    }
}
