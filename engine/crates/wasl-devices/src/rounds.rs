//! When a device that is not connected is looked for again (docs/DEVICE_SYNC.md §7).
//!
//! A device that is switched off answers nothing, and asking it every minute costs battery and
//! mobile data for as long as it stays away. So each round of dials that reaches nobody makes the
//! next wait longer ([`WAITS`]), until something says the device may be back.

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use tokio::time::Instant;
use wasl_net::DeviceId;

const MINUTE: Duration = Duration::from_secs(60);

/// How long to wait after the first round that reached nobody, the second, and so on. The last
/// one stays.
const WAITS: [Duration; 4] = [
    MINUTE,
    MINUTE.saturating_mul(2),
    MINUTE.saturating_mul(5),
    MINUTE.saturating_mul(15),
];

/// A person who asks again sooner than this gets no second round: the first is still under way.
const ASKED_EVERY: Duration = Duration::from_secs(10);
/// A connected device sends something every minute, so one silent for this long was away.
const AWAY: Duration = MINUTE.saturating_mul(2);
/// How often a device is dialed in the first [`SOON_FOR`] after the connection to it was lost: it
/// may only be starting again, or the network may be gone for a moment.
const SOON_EVERY: Duration = Duration::from_secs(5);
const SOON_FOR: Duration = MINUTE;
/// The same for a device that is still away when this one joins another network: three rounds, since
/// the first may come before the network carries anything.
const SOON_AFTER_MOVE: Duration = Duration::from_secs(15);
/// Most such rounds in [`SOON_PER`]: a member that ends every connection to it makes this device dial
/// no more often than that (docs/SECURITY.md S2-5).
const MAX_SOON: usize = 12;
const SOON_PER: Duration = MINUTE.saturating_mul(5);
/// Most rounds one member's messages start in a minute (docs/SECURITY.md S2-5), as for hole
/// punching (S2-3).
const MAX_ANSWERS_PER_MINUTE: usize = 4;

#[derive(Default)]
struct Round {
    /// When the last round started.
    last: Option<Instant>,
    /// Rounds in a row that led to no link.
    failed: usize,
    /// When the device last sent something, over a connection of its own.
    heard: Option<Instant>,
    /// It was away before that, and its addresses were not looked at yet.
    back: bool,
    /// Between when it is dialed often, from when the connection to it was lost. Kept until there is
    /// another.
    lost: Option<(Instant, Instant)>,
    /// When rounds started because of that, the last [`MAX_SOON`] of them.
    soon: VecDeque<Instant>,
    /// When messages of the device's own started a round, in the last minute.
    answered: VecDeque<Instant>,
}

impl Round {
    /// When the next round is due because the connection was lost, while that still counts.
    fn soon(&self) -> Option<Instant> {
        let (from, until) = self.lost?;
        let next = self.last.map_or(from, |t| from.max(t + SOON_EVERY));
        let many = self.soon.len() == MAX_SOON && self.soon.front().is_some_and(|t| next < *t + SOON_PER);
        (next < until && !many).then_some(next)
    }
}

/// The rounds of every device.
#[derive(Default)]
pub(crate) struct Rounds(HashMap<DeviceId, Round>);

impl Rounds {
    /// When to look for `id` next; `None` is at once.
    pub(crate) fn next(&self, id: DeviceId) -> Option<Instant> {
        let r = self.0.get(&id)?;
        if let Some(soon) = r.soon() {
            return Some(soon);
        }
        Some(r.last? + WAITS[r.failed.saturating_sub(1).min(WAITS.len() - 1)])
    }

    /// Whether it is time to look for `id`.
    pub(crate) fn due(&self, id: DeviceId, now: Instant) -> bool {
        self.next(id).is_none_or(|t| now >= t)
    }

    /// A round for `id` starts. It counts as failed until there is a link.
    pub(crate) fn started(&mut self, id: DeviceId, now: Instant) {
        let r = self.0.entry(id).or_default();
        if r.soon().is_some_and(|t| now >= t) {
            if r.soon.len() == MAX_SOON {
                r.soon.pop_front();
            }
            r.soon.push_back(now);
        } else {
            // The longer waits begin after those.
            r.failed += 1;
        }
        r.last = Some(now);
    }

    /// `id` sent something at `now`. If it was away, the waits start again from one minute. One that
    /// goes on reaching this device while no dial reaches it is like one that does not answer: a
    /// firewall there may turn every dial away.
    pub(crate) fn heard(&mut self, id: DeviceId, now: Instant) {
        let r = self.0.entry(id).or_default();
        if r.heard.is_none_or(|t| now - t >= AWAY) {
            (r.failed, r.back) = (0, true);
        }
        r.heard = Some(now);
    }

    /// Whether `id` came back since this was last asked.
    pub(crate) fn came_back(&mut self, id: DeviceId) -> bool {
        self.0.get_mut(&id).is_some_and(|r| std::mem::take(&mut r.back))
    }

    /// `id` has other addresses now: the waits start again from one minute.
    pub(crate) fn moved(&mut self, id: DeviceId) {
        if let Some(r) = self.0.get_mut(&id) {
            r.failed = 0;
        }
    }

    /// A link to `id` was made or lost: the waits start again, and what it sends next counts as a
    /// return.
    pub(crate) fn linked(&mut self, id: DeviceId) {
        if let Some(r) = self.0.get_mut(&id) {
            (r.failed, r.heard) = (0, None);
        }
    }

    /// The connection to `id` was lost at `now`, and there is no other: it is looked for at once, and
    /// for a while more often than one that stays away.
    pub(crate) fn lost(&mut self, id: DeviceId, now: Instant) {
        let r = self.0.entry(id).or_default();
        (r.failed, r.heard, r.lost) = (0, None, Some((now, now + SOON_FOR)));
    }

    /// There is a connection to `id`.
    pub(crate) fn found(&mut self, id: DeviceId) {
        if let Some(r) = self.0.get_mut(&id) {
            r.lost = None;
        }
    }

    /// Whether a message from `id` may start a round of its own now; counts it if so.
    pub(crate) fn answer(&mut self, id: DeviceId, now: Instant) -> bool {
        let answered = &mut self.0.entry(id).or_default().answered;
        answered.retain(|t| now - *t < MINUTE);
        let may = answered.len() < MAX_ANSWERS_PER_MINUTE;
        if may {
            answered.push_back(now);
        }
        may
    }

    /// Everything starts over, with a round now: the network costs something else, or this device slept.
    pub(crate) fn restart(&mut self) {
        for r in self.0.values_mut() {
            (r.last, r.failed) = (None, 0);
        }
    }

    /// This device is on other networks: everything starts over, and one that was connected before is
    /// looked for a few times ([`SOON_AFTER_MOVE`]).
    pub(crate) fn other_networks(&mut self, now: Instant) {
        self.restart();
        for r in self.0.values_mut() {
            r.lost = r.lost.map(|_| (now, now + SOON_AFTER_MOVE));
        }
    }

    /// The next round for `id` is now.
    pub(crate) fn again(&mut self, id: DeviceId) {
        if let Some(r) = self.0.get_mut(&id) {
            (r.last, r.failed) = (None, 0);
        }
    }

    /// A person wants to see the devices now.
    pub(crate) fn asked(&mut self, now: Instant) {
        for r in self.0.values_mut() {
            r.failed = 0;
            r.last = r.last.filter(|t| now - *t < ASKED_EVERY);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id() -> DeviceId {
        DeviceId::from_public_key(&[7; 32])
    }

    /// The minutes in which rounds start, asked once a minute for `minutes`.
    fn minutes(r: &mut Rounds, from: Instant, minutes: u32) -> Vec<u32> {
        (0..minutes)
            .filter(|m| {
                let now = from + MINUTE * *m;
                let due = r.due(id(), now);
                if due {
                    r.started(id(), now);
                }
                due
            })
            .collect()
    }

    #[test]
    fn waits_grow_to_fifteen_minutes_and_start_over() {
        let (mut r, t) = (Rounds::default(), Instant::now());
        assert_eq!(vec![0, 1, 3, 8, 23, 38, 53], minutes(&mut r, t, 60));
        let t = t + MINUTE * 60;
        r.heard(id(), t);
        assert_eq!(vec![0, 1, 3, 8, 23], minutes(&mut r, t, 25));
        let t = t + MINUTE * 25;
        assert!(!r.due(id(), t));
        r.restart();
        assert!(r.due(id(), t));
        r.started(id(), t);
        // Asked for twice in a row by a person: one round.
        r.asked(t + Duration::from_secs(1));
        assert!(!r.due(id(), t + Duration::from_secs(1)));
        r.asked(t + ASKED_EVERY);
        assert!(r.due(id(), t + ASKED_EVERY));
    }

    /// The seconds after `from` in which rounds start, asked every second for `seconds`.
    fn seconds(r: &mut Rounds, from: Instant, seconds: u64) -> Vec<u64> {
        (0..seconds)
            .filter(|s| {
                let now = from + Duration::from_secs(*s);
                let due = r.due(id(), now);
                if due {
                    r.started(id(), now);
                }
                due
            })
            .collect()
    }

    #[test]
    fn a_device_whose_connection_was_lost_is_looked_for_every_five_seconds_for_a_minute() {
        let (mut r, t) = (Rounds::default(), Instant::now());
        r.started(id(), t);
        let t = t + MINUTE * 60;
        r.lost(id(), t);
        let mut expected: Vec<u64> = (0..12).map(|n| n * 5).collect();
        // Then a minute later, and from there as after a first round: one minute, two, five.
        expected.extend([115, 175, 295, 595]);
        assert_eq!(expected, seconds(&mut r, t, 600));
        // Once there is a connection nothing is due soon.
        let t = t + MINUTE * 60;
        r.lost(id(), t);
        r.started(id(), t);
        r.found(id());
        assert!(!r.due(id(), t + SOON_EVERY));
    }

    #[test]
    fn a_device_that_is_long_gone_is_dialed_three_times_on_another_network_and_once_after_a_sleep() {
        let (mut r, t) = (Rounds::default(), Instant::now());
        // One that was never connected: once.
        r.started(id(), t);
        r.other_networks(t + MINUTE);
        assert_eq!(vec![0], seconds(&mut r, t + MINUTE, 59));
        r.lost(id(), t + MINUTE * 2);
        seconds(&mut r, t + MINUTE * 2, 1800);
        let back = t + MINUTE * 60;
        r.other_networks(back);
        assert_eq!(vec![0, 5, 10], seconds(&mut r, back, 69));
        let woke = t + MINUTE * 120;
        r.restart();
        assert_eq!(vec![0], seconds(&mut r, woke, 59));
    }

    #[test]
    fn a_device_that_ends_every_connection_is_not_dialed_all_the_time() {
        let (mut r, t) = (Rounds::default(), Instant::now());
        let mut rounds = 0;
        for s in 0..300 {
            let now = t + Duration::from_secs(s);
            r.lost(id(), now);
            if r.due(id(), now) {
                r.started(id(), now);
                r.found(id());
                rounds += 1;
            }
        }
        // Those, and one a minute as for any device.
        assert!((MAX_SOON..=MAX_SOON + 5).contains(&rounds), "{rounds}");
    }

    #[test]
    fn a_members_messages_start_four_rounds_a_minute() {
        let (mut r, t) = (Rounds::default(), Instant::now());
        let started = |r: &mut Rounds, from: u64| {
            (0..30)
                .filter(|i| r.answer(id(), t + Duration::from_secs(from + i * 2)))
                .count()
        };
        assert_eq!(MAX_ANSWERS_PER_MINUTE, started(&mut r, 0));
        assert_eq!(MAX_ANSWERS_PER_MINUTE, started(&mut r, 60));
    }
}
