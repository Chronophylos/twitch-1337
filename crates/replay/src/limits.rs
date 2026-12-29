//! Hard Policy as command line options.

use clap::{Args, value_parser};
use jiff::SignedDuration;
use serde::{Deserialize, Serialize};
use twitch_1337_core::ai::proactive::Limits;

/// Unset options keep the value they are applied to. In a run file all are set.
#[derive(Args, Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LimitArgs {
    /// Changes the batches.
    #[arg(long, value_parser = value_parser!(u32).range(5..=60))]
    interval_secs: Option<u32>,
    /// Changes the batches.
    #[arg(long, value_parser = value_parser!(u32).range(1..=50))]
    max_candidates: Option<u32>,
    /// Changes which batches are judged. 0 turns the check off.
    #[arg(long, value_parser = value_parser!(u32).range(0..=100))]
    fast_chat_max: Option<u32>,
    /// Changes the batches.
    #[arg(long, value_parser = value_parser!(u32).range(0..=50))]
    context_messages: Option<u32>,
    /// Changes the batches.
    #[arg(long, value_parser = value_parser!(u32).range(1..=120))]
    context_age_mins: Option<u32>,
    /// Changes the batches.
    #[arg(long, value_parser = value_parser!(u32).range(60..=600))]
    candidate_age_secs: Option<u32>,
    /// Percent.
    #[arg(long, value_parser = value_parser!(u8).range(1..=100))]
    min_speak: Option<u8>,
    #[arg(long, value_parser = value_parser!(u32).range(1..=360))]
    decisions_per_hour: Option<u32>,
    #[arg(long, value_parser = value_parser!(u32).range(1..=60))]
    turns_per_hour: Option<u32>,
    #[arg(long, value_parser = value_parser!(u32).range(0..=1440))]
    cooldown_mins: Option<u32>,
    /// Per Berlin day. 0 means unlimited.
    #[arg(long, value_parser = value_parser!(u32).range(0..=100))]
    daily_messages: Option<u32>,
}

impl LimitArgs {
    pub fn apply(&self, base: Limits) -> Limits {
        let secs =
            |value: Option<u32>, base| value.map_or(base, |v| SignedDuration::from_secs(v.into()));
        let mins =
            |value: Option<u32>, base| value.map_or(base, |v| SignedDuration::from_mins(v.into()));
        let count = |value: Option<u32>, base| value.map_or(base, |v| v as usize);
        Limits {
            interval: secs(self.interval_secs, base.interval),
            max_candidates: count(self.max_candidates, base.max_candidates),
            fast_chat_max: count(self.fast_chat_max, base.fast_chat_max),
            context_messages: count(self.context_messages, base.context_messages),
            context_age: mins(self.context_age_mins, base.context_age),
            candidate_age: secs(self.candidate_age_secs, base.candidate_age),
            min_speak: self.min_speak.unwrap_or(base.min_speak),
            decisions_per_hour: count(self.decisions_per_hour, base.decisions_per_hour),
            turns_per_hour: count(self.turns_per_hour, base.turns_per_hour),
            cooldown: mins(self.cooldown_mins, base.cooldown),
            daily_messages: self.daily_messages.unwrap_or(base.daily_messages),
        }
    }
}

impl From<&Limits> for LimitArgs {
    fn from(limits: &Limits) -> Self {
        let secs = |length: SignedDuration| u32::try_from(length.as_secs()).ok();
        let mins = |length: SignedDuration| u32::try_from(length.as_mins()).ok();
        let count = |count: usize| u32::try_from(count).ok();
        Self {
            interval_secs: secs(limits.interval),
            max_candidates: count(limits.max_candidates),
            fast_chat_max: count(limits.fast_chat_max),
            context_messages: count(limits.context_messages),
            context_age_mins: mins(limits.context_age),
            candidate_age_secs: secs(limits.candidate_age),
            min_speak: Some(limits.min_speak),
            decisions_per_hour: count(limits.decisions_per_hour),
            turns_per_hour: count(limits.turns_per_hour),
            cooldown_mins: mins(limits.cooldown),
            daily_messages: Some(limits.daily_messages),
        }
    }
}
