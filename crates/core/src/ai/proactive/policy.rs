//! Counters behind the hourly budgets, the cooldown and the daily limit.

use std::collections::VecDeque;

use jiff::{SignedDuration, Timestamp, civil::Date};
use serde::{Deserialize, Serialize};

use super::{Block, Limits};
use crate::util::to_berlin;

const HOUR: SignedDuration = SignedDuration::from_hours(1);

/// Proactive messages sent on one Berlin day. The only counter that survives a
/// restart.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DayCount {
    pub date: Date,
    pub sent: u32,
}

/// Starts of the last hour.
#[derive(Clone, Debug, Default)]
struct RollingHour(VecDeque<Timestamp>);

impl RollingHour {
    fn used(&self, now: Timestamp) -> usize {
        self.0
            .iter()
            .filter(|at| now.duration_since(**at) < HOUR)
            .count()
    }

    fn charge(&mut self, now: Timestamp) {
        self.0.retain(|at| now.duration_since(*at) < HOUR);
        self.0.push_back(now);
    }
}

/// What the limits still allow.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Remaining {
    pub decisions: usize,
    pub turns: usize,
    /// `None` without a daily limit.
    pub messages: Option<u32>,
    /// Zero when there is none.
    pub cooldown: SignedDuration,
}

#[derive(Clone, Debug, Default)]
pub struct Policy {
    decisions: RollingHour,
    turns: RollingHour,
    /// Aurora's last message, explicit or proactive.
    spoke_at: Option<Timestamp>,
    day: Option<DayCount>,
}

impl Policy {
    /// `day` is the count saved before a restart.
    pub fn new(day: Option<DayCount>) -> Self {
        Self {
            day,
            ..Self::default()
        }
    }

    /// Fresh limits, but what Aurora really wrote still starts the cooldown.
    pub fn simulated_from(real: &Self) -> Self {
        Self {
            spoke_at: real.spoke_at,
            ..Self::default()
        }
    }

    /// Count a Decision request, which is about to start.
    pub fn start_decision(&mut self, limits: &Limits, now: Timestamp) -> Result<(), Block> {
        if self.decisions.used(now) >= limits.decisions_per_hour {
            return Err(Block::DecisionBudget);
        }
        self.decisions.charge(now);
        Ok(())
    }

    /// Whether a Turn could start now.
    pub fn may_start_turn(&self, limits: &Limits, now: Timestamp) -> Result<(), Block> {
        self.may_send(limits, now)?;
        if self.turns.used(now) >= limits.turns_per_hour {
            return Err(Block::TurnBudget);
        }
        Ok(())
    }

    /// Count a Turn, which is about to start.
    pub fn start_turn(&mut self, limits: &Limits, now: Timestamp) -> Result<(), Block> {
        self.may_start_turn(limits, now)?;
        self.turns.charge(now);
        Ok(())
    }

    pub fn may_send(&self, limits: &Limits, now: Timestamp) -> Result<(), Block> {
        if self.cooldown_left(limits, now).is_positive() {
            return Err(Block::Cooldown);
        }
        if limits.daily_messages > 0 && self.day(now).sent >= limits.daily_messages {
            return Err(Block::DailyLimit);
        }
        Ok(())
    }

    /// One approval of which nothing is executed: a Turn that starts now and
    /// sends its message at once.
    pub fn simulate(&mut self, limits: &Limits, now: Timestamp) -> Result<(), Block> {
        self.start_turn(limits, now)?;
        self.count_message(now);
        self.spoke(now);
        Ok(())
    }

    /// Aurora wrote in chat, so the cooldown starts.
    pub fn spoke(&mut self, now: Timestamp) {
        self.spoke_at = Some(now);
    }

    /// Count a proactive message. Returns the count to save.
    pub fn count_message(&mut self, now: Timestamp) -> DayCount {
        let mut day = self.day(now);
        day.sent = day.sent.saturating_add(1);
        self.day = Some(day);
        day
    }

    /// Take back a message counted on `date` that chat never saw.
    pub fn uncount_message(&mut self, date: Date) {
        if let Some(day) = self.day.as_mut().filter(|day| day.date == date) {
            day.sent = day.sent.saturating_sub(1);
        }
    }

    /// The count of the current Berlin day. If the clock was set back, the later
    /// day stays, or its messages would be forgotten.
    pub fn day(&self, now: Timestamp) -> DayCount {
        let date = to_berlin(now).date();
        self.day
            .filter(|day| day.date >= date)
            .unwrap_or(DayCount { date, sent: 0 })
    }

    fn cooldown_left(&self, limits: &Limits, now: Timestamp) -> SignedDuration {
        self.spoke_at.map_or(SignedDuration::ZERO, |at| {
            (limits.cooldown - now.duration_since(at)).max(SignedDuration::ZERO)
        })
    }

    pub fn remaining(&self, limits: &Limits, now: Timestamp) -> Remaining {
        Remaining {
            decisions: limits
                .decisions_per_hour
                .saturating_sub(self.decisions.used(now)),
            turns: limits.turns_per_hour.saturating_sub(self.turns.used(now)),
            messages: (limits.daily_messages > 0)
                .then(|| limits.daily_messages.saturating_sub(self.day(now).sent)),
            cooldown: self.cooldown_left(limits, now),
        }
    }
}

#[cfg(test)]
mod tests {
    use jiff::ToSpan as _;

    use super::*;

    fn ts(at: &str) -> Timestamp {
        at.parse().unwrap()
    }

    #[test]
    fn budgets_roll_over_one_hour() {
        let limits = Limits {
            decisions_per_hour: 2,
            turns_per_hour: 2,
            ..Limits::default()
        };
        let start = ts("2026-12-29T12:00:00Z");
        let mut policy = Policy::default();
        for (minute, expected) in [
            (0, true),
            (30, true),
            (59, false),
            // The first start has left the hour, the second has not.
            (60, true),
            (89, false),
            (90, true),
        ] {
            let now = start + minute.minutes();
            let decision = policy.start_decision(&limits, now);
            assert_eq!(decision.is_ok(), expected, "decision at {minute}");
            assert_eq!(policy.start_turn(&limits, now).is_ok(), expected);
        }
        assert_eq!(
            Policy::default().start_decision(
                &Limits {
                    decisions_per_hour: 0,
                    ..limits
                },
                start
            ),
            Err(Block::DecisionBudget)
        );
    }

    #[test]
    fn cooldown_ends_exactly_after_its_length() {
        let limits = Limits::default();
        let start = ts("2026-12-29T12:00:00Z");
        let mut policy = Policy::default();
        policy.spoke(start);
        for (secs, expected) in [
            (0, Err(Block::Cooldown)),
            (299, Err(Block::Cooldown)),
            (300, Ok(())),
        ] {
            assert_eq!(policy.may_send(&limits, start + secs.seconds()), expected);
        }
    }

    /// The day is Berlin's, also on the days with 25 and 23 hours, and it
    /// survives a restart.
    #[test]
    fn daily_limit_resets_at_berlin_midnight() {
        let limits = Limits {
            daily_messages: 1,
            ..Limits::default()
        };
        for (sent, still_blocked, free) in [
            (
                "2026-12-29T12:00:00Z",
                "2026-12-29T22:59:59Z",
                "2026-12-29T23:00:00Z",
            ),
            // 25 October: starts in summer time, ends in winter time.
            (
                "2026-10-24T22:00:00Z",
                "2026-10-25T22:59:59Z",
                "2026-10-25T23:00:00Z",
            ),
            // 28 March: the other way round.
            (
                "2027-03-27T23:00:00Z",
                "2027-03-28T21:59:59Z",
                "2027-03-28T22:00:00Z",
            ),
        ] {
            let mut before = Policy::default();
            let saved = before.count_message(ts(sent));
            let policy = Policy::new(Some(saved));
            assert_eq!(
                policy.may_send(&limits, ts(still_blocked)),
                Err(Block::DailyLimit),
                "{still_blocked}"
            );
            assert_eq!(policy.may_send(&limits, ts(free)), Ok(()), "{free}");
            let unlimited = Limits {
                daily_messages: 0,
                ..limits.clone()
            };
            assert_eq!(policy.may_send(&unlimited, ts(still_blocked)), Ok(()));
        }
    }

    /// A send that fails after midnight must not lower the new day's count.
    #[test]
    fn uncounting_only_touches_the_day_it_was_counted_on() {
        let (before, after) = (ts("2026-12-29T22:59:59Z"), ts("2026-12-29T23:00:01Z"));
        let mut policy = Policy::default();
        let old = policy.count_message(before);
        policy.count_message(after);
        policy.uncount_message(old.date);
        assert_eq!(policy.day(after).sent, 1);
        assert_eq!(policy.day(before).sent, 1, "clock set back");
        policy.uncount_message(policy.day(after).date);
        assert_eq!(policy.day(after).sent, 0);
    }
}
