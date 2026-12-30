//! Deciding when Aurora joins ordinary chat unasked (#864, ADR-0022).
//!
//! The rules are pure: no I/O and no clock. Time comes in as an argument or as
//! [`Line::at`], so live operation and replay of a Transcript run the same
//! code. The live task is `twitch::handlers::proactive`; [`ProactiveHandle`]
//! connects it with explicit Turns and the dashboard.
//!
//! [`Engine`] is the live state machine. It owns a [`Batcher`] (which lines are
//! judged together), two [`Policy`] values (real and simulated limits) and the
//! [`Hidden`] rules for moderated text. Replay uses [`Batcher`] and [`Policy`]
//! on their own, since it judges every batch and applies limits afterwards.
//! [`decision`] turns a batch into a Decision request and maps the answer.
//!
//! Attempts are charged when they start and never given back. Every refusal
//! has one [`Block`] reason, which is what mods get to see.
//!
//! The limits assume a clock that only runs forward. After a jump ahead and
//! back, an hourly budget can allow more than its number in one real hour, an
//! old line can pass as recent, and the daily count stays on the later day.

pub mod batch;
pub mod daily;
pub mod decision;
pub mod eligibility;
pub mod engine;
pub mod moderation;
mod monitor;
pub mod policy;
pub mod speech;

use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

pub use batch::{Batch, Batcher, is_fast};
pub use decision::{Choice, InvalidAnswer, Verdict};
pub use engine::{Decided, Engine, Tick};
pub use moderation::{Hidden, Moderation, Trace};
pub use monitor::{
    AgentEvent, Billing, Evaluation, ExplicitTurn, Outcome, Priced, ProactiveHandle, RunState,
    Selected, Snapshot, Status,
};
pub use policy::{DayCount, Policy, Remaining};

/// Chosen by a Mod. Observe decides but never runs a Turn.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Disabled,
    Observe,
    Active,
}

/// Hard Policy: the operational values an Owner can change.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Limits {
    pub interval: SignedDuration,
    /// Newest candidates kept per batch.
    pub max_candidates: usize,
    /// Candidates per interval above which chat is too fast; 0 is off.
    pub fast_chat_max: usize,
    pub context_messages: usize,
    pub context_age: SignedDuration,
    /// Oldest a candidate may be, from arrival to the send.
    pub candidate_age: SignedDuration,
    /// Percent.
    pub min_speak: u8,
    pub decisions_per_hour: usize,
    pub turns_per_hour: usize,
    pub cooldown: SignedDuration,
    /// Messages per Berlin day; 0 is no limit.
    pub daily_messages: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            interval: SignedDuration::from_secs(10),
            max_candidates: 20,
            fast_chat_max: 5,
            context_messages: 10,
            context_age: SignedDuration::from_mins(15),
            candidate_age: SignedDuration::from_secs(60),
            min_speak: 80,
            decisions_per_hour: 60,
            turns_per_hour: 15,
            cooldown: SignedDuration::from_mins(5),
            daily_messages: 10,
        }
    }
}

/// Why nothing was judged, started or sent.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Block {
    ModeChanged,
    Suspended,
    ExplicitTurn,
    Moderated,
    Stale,
    FastChat,
    DecisionBudget,
    TurnBudget,
    Cooldown,
    DailyLimit,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Author {
    /// Anyone who is not one of our agents, other bots included.
    Chatter {
        user_id: Option<String>,
    },
    Aurora,
    Grok,
}

/// One chat line, as the Transcript has it: no Utility lines.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Line {
    /// When it arrived here.
    pub at: Timestamp,
    /// `None` in a Transcript.
    pub message_id: Option<String>,
    pub author: Author,
    pub login: String,
    pub display_name: String,
    pub text: String,
}

/// Within `max` of `now`, the exact age included.
pub fn is_recent(at: Timestamp, now: Timestamp, max: SignedDuration) -> bool {
    now.duration_since(at) <= max
}

#[cfg(test)]
mod test_lines {
    use jiff::ToSpan as _;

    use super::*;

    /// 2026-12-29 13:00 in Berlin.
    pub(super) const START: Timestamp = Timestamp::constant(1_798_545_600, 0);

    /// A line from a person, `secs` after [`START`].
    pub(super) fn line(secs: i64, login: &str, text: &str) -> Line {
        Line {
            at: START + secs.seconds(),
            message_id: Some(format!("{login}-{secs}-{text}")),
            author: Author::Chatter {
                user_id: Some(format!("{login}-id")),
            },
            login: login.into(),
            display_name: login.into(),
            text: text.into(),
        }
    }
}
