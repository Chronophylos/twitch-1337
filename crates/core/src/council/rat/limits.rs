//! In-memory Rat rate limits (spec § Limits). Keyed by user id, never linked
//! to content, reset on restart (ADR-0018). Days are Berlin days; a limit of
//! `0` is off. Only a delivered message is charged.

use std::collections::{HashMap, VecDeque};

use jiff::{SignedDuration, Timestamp, civil};

use crate::settings::council::RatSettings;
use crate::util::to_berlin;

use super::parse::Delivery;

const HOUR: SignedDuration = SignedDuration::from_hours(1);
/// Sender state older than this can no longer limit anything: the interval
/// is at most a day and a Berlin day is at most 25 hours.
const SENDER_RETENTION: SignedDuration = SignedDuration::from_hours(48);

/// The limits for one delivery kind, from live settings.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub sender_interval: SignedDuration,
    pub sender_daily: u32,
    pub recipient_hourly: u32,
    /// Chat only; whisper delivery has no global window (`0`).
    pub global_hourly: u32,
}

impl Limits {
    pub fn for_delivery(rat: &RatSettings, delivery: Delivery) -> Self {
        match delivery {
            Delivery::Whisper => Self {
                sender_interval: secs(rat.whisper.sender_interval_secs),
                sender_daily: rat.whisper.sender_daily,
                recipient_hourly: rat.whisper.recipient_hourly,
                global_hourly: 0,
            },
            Delivery::Chat => Self {
                sender_interval: secs(rat.chat.sender_interval_secs),
                sender_daily: rat.chat.sender_daily,
                recipient_hourly: rat.chat.recipient_hourly,
                global_hourly: rat.chat.global_hourly,
            },
        }
    }
}

fn secs(secs: u64) -> SignedDuration {
    SignedDuration::from_secs(i64::try_from(secs).unwrap_or(i64::MAX))
}

/// The first limit a message hits, in check order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Limited {
    SenderInterval,
    SenderDaily,
    RecipientHourly,
    ChatGlobal,
}

struct SenderState {
    last: Timestamp,
    day: civil::Date,
    count: u32,
}

/// Counters of one delivery kind.
#[derive(Default)]
struct KindCounters {
    senders: HashMap<String, SenderState>,
    recipients: HashMap<String, VecDeque<Timestamp>>,
}

/// Counters per delivery kind. No `Debug`: it holds user ids.
#[derive(Default)]
pub struct Limiter {
    whisper: KindCounters,
    chat: KindCounters,
    chat_global: VecDeque<Timestamp>,
}

impl Limiter {
    /// The first limit `sender` → `recipient` by `delivery` would break at
    /// `now`: sender interval, sender daily, recipient hourly, chat global
    /// hourly.
    pub fn check(
        &mut self,
        delivery: Delivery,
        limits: &Limits,
        sender: &str,
        recipient: &str,
        now: Timestamp,
    ) -> Result<(), Limited> {
        self.prune(now);
        let today = to_berlin(now).date();
        let kind = self.kind(delivery);
        if let Some(state) = kind.senders.get(sender) {
            if limits.sender_interval.is_positive() && now - state.last < limits.sender_interval {
                return Err(Limited::SenderInterval);
            }
            if limits.sender_daily > 0 && state.day == today && state.count >= limits.sender_daily {
                return Err(Limited::SenderDaily);
            }
        }
        if limits.recipient_hourly > 0
            && kind
                .recipients
                .get(recipient)
                .is_some_and(|sent| sent.len() >= limits.recipient_hourly as usize)
        {
            return Err(Limited::RecipientHourly);
        }
        if delivery == Delivery::Chat
            && limits.global_hourly > 0
            && self.chat_global.len() >= limits.global_hourly as usize
        {
            return Err(Limited::ChatGlobal);
        }
        Ok(())
    }

    /// Count one delivered message.
    pub fn charge(&mut self, delivery: Delivery, sender: &str, recipient: &str, now: Timestamp) {
        let today = to_berlin(now).date();
        let kind = self.kind_mut(delivery);
        let state = kind
            .senders
            .entry(sender.to_owned())
            .or_insert(SenderState {
                last: now,
                day: today,
                count: 0,
            });
        if state.day != today {
            state.day = today;
            state.count = 0;
        }
        state.last = now;
        state.count = state.count.saturating_add(1);
        kind.recipients
            .entry(recipient.to_owned())
            .or_default()
            .push_back(now);
        if delivery == Delivery::Chat {
            self.chat_global.push_back(now);
        }
    }

    fn kind(&self, delivery: Delivery) -> &KindCounters {
        match delivery {
            Delivery::Whisper => &self.whisper,
            Delivery::Chat => &self.chat,
        }
    }

    fn kind_mut(&mut self, delivery: Delivery) -> &mut KindCounters {
        match delivery {
            Delivery::Whisper => &mut self.whisper,
            Delivery::Chat => &mut self.chat,
        }
    }

    fn prune(&mut self, now: Timestamp) {
        for kind in [&mut self.whisper, &mut self.chat] {
            kind.senders
                .retain(|_, state| now - state.last < SENDER_RETENTION);
            kind.recipients.retain(|_, sent| {
                drop_older_than_hour(sent, now);
                !sent.is_empty()
            });
        }
        drop_older_than_hour(&mut self.chat_global, now);
    }
}

fn drop_older_than_hour(sent: &mut VecDeque<Timestamp>, now: Timestamp) {
    while sent.front().is_some_and(|at| now - *at >= HOUR) {
        sent.pop_front();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits() -> Limits {
        Limits {
            sender_interval: SignedDuration::from_secs(120),
            sender_daily: 2,
            recipient_hourly: 2,
            global_hourly: 3,
        }
    }

    fn at(ts: &str) -> Timestamp {
        ts.parse().expect("timestamp")
    }

    fn ok(l: &mut Limiter, d: Delivery, lim: &Limits, s: &str, r: &str, now: Timestamp) -> bool {
        l.check(d, lim, s, r, now).is_ok()
    }

    #[test]
    fn sender_interval_then_reopens() {
        let mut l = Limiter::default();
        let lim = limits();
        let t0 = at("2026-11-28T10:00:00Z");
        l.charge(Delivery::Whisper, "s", "r1", t0);
        assert_eq!(
            l.check(
                Delivery::Whisper,
                &lim,
                "s",
                "r2",
                t0 + SignedDuration::from_secs(119)
            ),
            Err(Limited::SenderInterval)
        );
        assert!(ok(
            &mut l,
            Delivery::Whisper,
            &lim,
            "s",
            "r2",
            t0 + SignedDuration::from_secs(120)
        ));
        // Kinds are independent.
        assert!(ok(&mut l, Delivery::Chat, &lim, "s", "r2", t0));
    }

    #[test]
    fn sender_daily_resets_at_berlin_midnight() {
        let mut l = Limiter::default();
        let lim = limits();
        // 21:00 and 22:00 UTC on Nov 28 are 22:00 and 23:00 in Berlin.
        l.charge(Delivery::Whisper, "s", "a", at("2026-11-28T21:00:00Z"));
        l.charge(Delivery::Whisper, "s", "b", at("2026-11-28T22:00:00Z"));
        assert_eq!(
            l.check(
                Delivery::Whisper,
                &lim,
                "s",
                "c",
                at("2026-11-28T22:50:00Z")
            ),
            Err(Limited::SenderDaily)
        );
        // 23:00 UTC is midnight in Berlin: a new day.
        assert!(ok(
            &mut l,
            Delivery::Whisper,
            &lim,
            "s",
            "c",
            at("2026-11-28T23:00:00Z")
        ));
    }

    #[test]
    fn recipient_hourly_slides() {
        let mut l = Limiter::default();
        let lim = Limits {
            sender_interval: SignedDuration::ZERO,
            sender_daily: 0,
            ..limits()
        };
        let t0 = at("2026-11-28T10:00:00Z");
        l.charge(Delivery::Whisper, "a", "r", t0);
        l.charge(
            Delivery::Whisper,
            "b",
            "r",
            t0 + SignedDuration::from_mins(30),
        );
        assert_eq!(
            l.check(
                Delivery::Whisper,
                &lim,
                "c",
                "r",
                t0 + SignedDuration::from_mins(59)
            ),
            Err(Limited::RecipientHourly)
        );
        assert!(ok(
            &mut l,
            Delivery::Whisper,
            &lim,
            "c",
            "r",
            t0 + SignedDuration::from_mins(60)
        ));
        assert!(ok(
            &mut l,
            Delivery::Chat,
            &lim,
            "c",
            "r",
            t0 + SignedDuration::from_mins(59)
        ));
    }

    #[test]
    fn chat_global_hourly_counts_chat_only() {
        let mut l = Limiter::default();
        let lim = Limits {
            sender_interval: SignedDuration::ZERO,
            sender_daily: 0,
            recipient_hourly: 0,
            global_hourly: 3,
        };
        let t0 = at("2026-11-28T10:00:00Z");
        for (s, r) in [("a", "x"), ("b", "y"), ("c", "z")] {
            l.charge(Delivery::Chat, s, r, t0);
            l.charge(Delivery::Whisper, s, r, t0);
        }
        assert_eq!(
            l.check(Delivery::Chat, &lim, "d", "w", t0),
            Err(Limited::ChatGlobal)
        );
        assert!(ok(&mut l, Delivery::Whisper, &lim, "d", "w", t0));
        assert!(ok(&mut l, Delivery::Chat, &lim, "d", "w", t0 + HOUR));
    }

    #[test]
    fn zero_disables_every_limit() {
        let mut l = Limiter::default();
        let off = Limits {
            sender_interval: SignedDuration::ZERO,
            sender_daily: 0,
            recipient_hourly: 0,
            global_hourly: 0,
        };
        let t0 = at("2026-11-28T10:00:00Z");
        for _ in 0..50 {
            assert!(ok(&mut l, Delivery::Chat, &off, "s", "r", t0));
            l.charge(Delivery::Chat, "s", "r", t0);
        }
    }

    #[test]
    fn check_order_reports_the_sender_first() {
        let mut l = Limiter::default();
        let lim = limits();
        let t0 = at("2026-11-28T10:00:00Z");
        l.charge(Delivery::Chat, "s", "r", t0);
        l.charge(Delivery::Chat, "t", "r", t0);
        assert_eq!(
            l.check(Delivery::Chat, &lim, "s", "r", t0),
            Err(Limited::SenderInterval)
        );
        assert_eq!(
            l.check(Delivery::Chat, &lim, "u", "r", t0),
            Err(Limited::RecipientHourly)
        );
    }
}
