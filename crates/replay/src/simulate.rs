//! `simulate`: Hard Policy in Active mode over stored answers.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

use eyre::{Result, ensure};
use jiff::civil::Date;
use jiff::{SignedDuration, Timestamp};
use twitch_1337_core::ai::proactive::{Author, Block, Limits, Policy, is_fast, is_recent};
use twitch_1337_core::util::to_berlin;

use crate::batches::{Interval, reconstruct};
use crate::classify::{build_request, fingerprint};
use crate::inputs::{Chat, Inputs};
use crate::limits::LimitArgs;
use crate::run_file::{Decision, Outcome, Profile, RunFile};
use crate::{InputArgs, LIMITS_OF_REPLAY};

pub const ASSUMPTIONS: &str = "\
Active mode. Every approved message counts as sent at once, and writing it takes no time.
The cost of Aurora's Turns is not part of this.";

/// An interval, and its stored answer if it was judged.
pub type Step<'a> = (&'a Interval, Option<&'a Decision>);

#[derive(Debug, Default, Eq, PartialEq)]
pub struct Totals {
    /// Decision requests that Active would send.
    requests: usize,
    silent: usize,
    failed: usize,
    /// Reasons before a request.
    skipped: BTreeMap<&'static str, usize>,
    /// Reasons after a confident speak.
    suppressed: BTreeMap<&'static str, usize>,
    pub messages: Vec<Timestamp>,
}

/// The chat of a run and the intervals that some limits make of it.
pub struct Replay {
    inputs: Inputs,
    chat: Chat,
    intervals: Vec<Interval>,
}

impl Replay {
    /// Refused if a source of the run is missing or has changed.
    pub fn load(input: &InputArgs, file: &RunFile, limits: &Limits) -> Result<Self> {
        let inputs = Inputs::load(input)?;
        let chat = file.chat(&inputs)?;
        let intervals = reconstruct(&chat.entries, limits);
        Ok(Self {
            inputs,
            chat,
            intervals,
        })
    }

    pub fn notes(&self) -> &[String] {
        &self.chat.notes
    }

    pub fn steps<'a>(&'a self, file: &'a RunFile, profile: &Profile) -> Result<Vec<Step<'a>>> {
        let mut steps = Vec::new();
        let mut unanswered = 0;
        for interval in &self.intervals {
            let mut decision = None;
            if let Ok(batch) = &interval.outcome {
                let request = build_request(&self.inputs, &profile.model, batch);
                decision = file.decision(&profile.name, &fingerprint(&request)?.0);
                unanswered += usize::from(decision.is_none());
            }
            steps.push((interval, decision));
        }
        ensure!(
            unanswered == 0,
            "{unanswered} batches have no stored answer from {:?}. Classify them with the same limits first.",
            profile.name
        );
        Ok(steps)
    }

    pub fn simulate(&self, steps: &[Step<'_>], limits: &Limits) -> Totals {
        simulate(steps, &self.chat, limits)
    }

    pub fn print(
        &self,
        profile: &str,
        limits: &Limits,
        result: &Totals,
        terminal: &mut impl Write,
    ) -> Result<()> {
        let ordinary = self.chat.entries.iter().filter(|e| e.is_candidate).count();
        print(profile, limits, result, ordinary, terminal)
    }
}

pub fn run(
    input: &InputArgs,
    path: &Path,
    limits: &LimitArgs,
    terminal: &mut impl Write,
) -> Result<()> {
    let file = RunFile::read(path)?;
    let stored = file.last_run()?;
    let limits = limits.apply(stored.limits.apply(Limits::default()));
    let replay = Replay::load(input, &file, &limits)?;
    for note in replay.notes() {
        writeln!(terminal, "{note}")?;
    }
    for profile in &stored.profiles {
        let steps = replay.steps(&file, profile)?;
        let result = replay.simulate(&steps, &limits);
        replay.print(&profile.name, &limits, &result, terminal)?;
    }
    writeln!(terminal, "\n{ASSUMPTIONS}\n\n{LIMITS_OF_REPLAY}")?;
    Ok(())
}

fn simulate(steps: &[Step<'_>], chat: &Chat, limits: &Limits) -> Totals {
    let mut policy = Policy::default();
    let mut result = Totals::default();
    let mut explicit = chat
        .entries
        .iter()
        .filter(|entry| entry.line.author == Author::Aurora)
        .map(|entry| entry.line.at)
        .peekable();
    for (interval, decision) in steps {
        while let Some(at) = explicit.next_if(|at| *at <= interval.at) {
            policy.spoke(at);
        }
        // As in `Engine::tick`: no Decision without a Turn it could start.
        let ready = match &interval.outcome {
            Err(block) => Err(*block),
            Ok(_) => policy
                .may_start_turn(limits, interval.at)
                .and_then(|()| policy.start_decision(limits, interval.at)),
        };
        if let Err(block) = ready {
            *result.skipped.entry(reason(block)).or_default() += 1;
            continue;
        }
        result.requests += 1;
        let Some(decision) = decision else {
            continue;
        };
        if matches!(decision.result, Outcome::Unusable | Outcome::Failed { .. }) {
            result.failed += 1;
            continue;
        }
        let Some(speak) = decision.speak().filter(|s| s.reaches(limits.min_speak)) else {
            result.silent += 1;
            continue;
        };
        let latency = i64::try_from(decision.latency_ms).unwrap_or(i64::MAX);
        let now = interval.at + SignedDuration::from_millis(latency);
        let line = chat
            .entries
            .iter()
            .find(|entry| Some(entry.position) == speak.selected);
        let sent = match line {
            Some(entry) if is_recent(entry.line.at, now, limits.candidate_age) => {
                // As right before a live send.
                let arrivals = chat
                    .entries
                    .iter()
                    .filter(|entry| entry.is_candidate && entry.line.at <= now)
                    .map(|entry| entry.line.at);
                if is_fast(arrivals, limits, now) {
                    Err(Block::FastChat)
                } else {
                    policy.simulate(limits, now)
                }
            }
            _ => Err(Block::Stale),
        };
        match sent {
            Ok(()) => result.messages.push(now),
            Err(block) => *result.suppressed.entry(reason(block)).or_default() += 1,
        }
    }
    result
}

fn print(
    profile: &str,
    limits: &Limits,
    result: &Totals,
    ordinary: usize,
    terminal: &mut impl Write,
) -> Result<()> {
    let messages = result.messages.len();
    writeln!(
        terminal,
        "\n{profile} at {}%: {messages} messages, {} requests, {} silent, {} failed.",
        limits.min_speak, result.requests, result.silent, result.failed,
    )?;
    for (what, reasons) in [
        ("Not judged", &result.skipped),
        ("Not sent", &result.suppressed),
    ] {
        for (reason, count) in reasons {
            writeln!(terminal, "  {what}, {reason}: {count}")?;
        }
    }
    let mut days: BTreeMap<Date, usize> = BTreeMap::new();
    for at in &result.messages {
        *days.entry(to_berlin(*at).date()).or_default() += 1;
    }
    for (date, count) in &days {
        writeln!(terminal, "  {date}: {count} messages")?;
    }
    if messages > 0 {
        writeln!(
            terminal,
            "  Most within one hour: {}",
            most_in_an_hour(&result.messages)
        )?;
        writeln!(
            terminal,
            "  Compared with {ordinary} ordinary messages: {:.1}%",
            100.0 * messages as f64 / ordinary as f64
        )?;
    }
    if let Some((shortest, median)) = spacing(&result.messages) {
        writeln!(
            terminal,
            "  Between two messages: at least {} min, median {} min",
            minutes(shortest),
            minutes(median)
        )?;
    }
    Ok(())
}

/// Rounded, because the time of an answer adds a little.
fn minutes(length: SignedDuration) -> i64 {
    (length.as_secs() + 30) / 60
}

fn most_in_an_hour(messages: &[Timestamp]) -> usize {
    let within = |start: &Timestamp| {
        let hour = SignedDuration::from_hours(1);
        let later = messages.iter().filter(|at| *at >= start);
        later.filter(|at| at.duration_since(*start) < hour).count()
    };
    messages.iter().map(within).max().unwrap_or_default()
}

/// The shortest and the median gap.
fn spacing(messages: &[Timestamp]) -> Option<(SignedDuration, SignedDuration)> {
    let mut gaps: Vec<_> = messages
        .windows(2)
        .map(|pair| pair[1].duration_since(pair[0]))
        .collect();
    gaps.sort_unstable();
    Some((*gaps.first()?, *gaps.get(gaps.len() / 2)?))
}

fn reason(block: Block) -> &'static str {
    match block {
        Block::FastChat => "chat too fast",
        Block::Stale => "message too old",
        Block::DecisionBudget => "hourly decisions used up",
        Block::TurnBudget => "hourly turns used up",
        Block::Cooldown => "cooldown",
        Block::DailyLimit => "daily limit",
        // Only a running bot has these.
        Block::ModeChanged | Block::Suspended | Block::ExplicitTurn | Block::Moderated => "stopped",
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use jiff::Timestamp;
    use twitch_1337_core::ai::proactive::{Batch, Line};

    use super::*;
    use crate::inputs::{Entry, Position};

    const START: Timestamp = Timestamp::constant(1_798_545_600, 0);

    fn at(secs: i64) -> Timestamp {
        START + SignedDuration::from_secs(secs)
    }

    /// Six messages at second 12 follow the judged one at second 0.
    fn chat() -> Chat {
        let entries = [0, 12, 12, 12, 12, 12, 12].into_iter().zip(1..);
        let entries = entries.map(|(secs, line)| Entry {
            line: Arc::new(Line {
                at: at(secs),
                message_id: None,
                author: Author::Chatter { user_id: None },
                login: "alice".into(),
                display_name: "alice".into(),
                text: "hi".into(),
            }),
            is_candidate: true,
            position: Position {
                date: "2026-12-29".parse().unwrap(),
                line,
            },
        });
        Chat {
            entries: entries.collect(),
            ..Chat::default()
        }
    }

    fn judged(chat: &Chat, secs: i64, choice: &str, latency_ms: u64) -> (Interval, Decision) {
        let first = &chat.entries[0];
        let batch = Batch {
            context: Vec::new(),
            candidates: vec![Arc::clone(&first.line)],
            dropped: 0,
        };
        let interval = Interval {
            at: at(secs),
            outcome: Ok(batch),
        };
        let decision = Decision {
            profile: "judge".into(),
            request_sha256: String::new(),
            at: at(secs),
            candidates: vec![first.position],
            latency_ms,
            input_tokens: None,
            output_tokens: None,
            cost_usd: None,
            result: Outcome::Answered {
                choice: choice.into(),
                probability: 0.9,
                probabilities: BTreeMap::new(),
                selected: Some(first.position),
            },
        };
        (interval, decision)
    }

    /// Both checks run when the answer is there, not when it was asked for.
    #[test]
    fn speed_and_age_are_checked_after_the_answer_time() {
        let chat = chat();
        for (latency_ms, blocked) in [
            (0, None),
            (2_000, Some("chat too fast")),
            (11_999, Some("chat too fast")),
            (12_000, None),
            (50_000, None),
            (50_001, Some("message too old")),
        ] {
            let (interval, decision) = judged(&chat, 10, "speak", latency_ms);
            let result = simulate(&[(&interval, Some(&decision))], &chat, &Limits::default());
            let reasons: Vec<_> = result.suppressed.into_keys().collect();
            assert_eq!(reasons, Vec::from_iter(blocked), "{latency_ms}");
            assert_eq!(result.messages.len(), usize::from(blocked.is_none()));
        }
    }

    #[test]
    fn requests_stop_at_the_hourly_limit() {
        let chat = chat();
        let limits = Limits {
            decisions_per_hour: 1,
            ..Limits::default()
        };
        let judged = [10, 20, 3_610].map(|secs| judged(&chat, secs, "ignore", 0));
        let steps: Vec<Step<'_>> = judged.iter().map(|(i, d)| (i, Some(d))).collect();
        let result = simulate(&steps, &chat, &limits);
        assert_eq!((result.requests, result.silent), (2, 2));
        assert_eq!(result.skipped["hourly decisions used up"], 1);
    }

    #[test]
    fn spacing_and_busiest_hour() {
        // (seconds of the messages, most in an hour, shortest and median gap in minutes)
        for (secs, most, gaps) in [
            (&[][..], 0, None),
            (&[0], 1, None),
            (&[0, 3_599], 2, Some((60, 60))),
            (&[0, 3_600], 1, Some((60, 60))),
            (&[0, 600, 3_000, 9_000], 3, Some((10, 40))),
        ] {
            let messages: Vec<_> = secs.iter().map(|s| at(*s)).collect();
            assert_eq!(most_in_an_hour(&messages), most, "{secs:?}");
            let found = spacing(&messages).map(|(a, b)| (minutes(a), minutes(b)));
            assert_eq!(found, gaps, "{secs:?}");
        }
    }
}
