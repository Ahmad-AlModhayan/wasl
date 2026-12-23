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
    /// When messages of the device's own started a round, in the last minute.
    answered: VecDeque<Instant>,
}

/// The rounds of every device.
#[derive(Default)]
pub(crate) struct Rounds(HashMap<DeviceId, Round>);

impl Rounds {
    /// When to look for `id` next; `None` is at once.
    pub(crate) fn next(&self, id: DeviceId) -> Option<Instant> {
        let r = self.0.get(&id)?;
        Some(r.last? + WAITS[r.failed.saturating_sub(1).min(WAITS.len() - 1)])
    }

    /// Whether it is time to look for `id`.
    pub(crate) fn due(&self, id: DeviceId, now: Instant) -> bool {
        self.next(id).is_none_or(|t| now >= t)
    }

    /// A round for `id` starts. It counts as failed until there is a link.
    pub(crate) fn started(&mut self, id: DeviceId, now: Instant) {
        let r = self.0.entry(id).or_default();
        r.last = Some(now);
        r.failed += 1;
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

    /// `id` is looked for again at once, and the waits start again. False if it never was looked for.
    pub(crate) fn again(&mut self, id: DeviceId) -> bool {
        let r = self.0.get_mut(&id).filter(|r| r.last.is_some());
        r.map(|r| (r.last, r.failed) = (None, 0)).is_some()
    }

    /// Everything starts over, with a round now: this device's networks changed, or what they cost.
    pub(crate) fn restart(&mut self) {
        for r in self.0.values_mut() {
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
