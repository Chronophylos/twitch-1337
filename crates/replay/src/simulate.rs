//! `simulate`: Hard Policy in Active mode over stored answers.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

use eyre::{Result, ensure, eyre};
use jiff::SignedDuration;
use jiff::civil::Date;
use twitch_1337_core::ai::proactive::{
    Author, Block, Choice, Limits, Policy, Verdict, is_fast, is_recent,
};
use twitch_1337_core::util::to_berlin;

use crate::batches::{Interval, reconstruct};
use crate::classify::{build_request, fingerprint};
use crate::inputs::{Chat, Inputs};
use crate::limits::LimitArgs;
use crate::run_file::{Decision, Outcome, Run, RunFile};
use crate::{InputArgs, LIMITS_OF_REPLAY};

/// An interval, and its stored answer if it was judged.
type Step<'a> = (&'a Interval, Option<&'a Decision>);

#[derive(Debug, Default, Eq, PartialEq)]
struct Totals {
    /// Decision requests that Active would send.
    requests: usize,
    silent: usize,
    failed: usize,
    /// Reasons before a request.
    skipped: BTreeMap<&'static str, usize>,
    /// Reasons after a confident speak.
    suppressed: BTreeMap<&'static str, usize>,
    messages: BTreeMap<Date, usize>,
}

pub fn run(
    input: &InputArgs,
    path: &Path,
    limits: &LimitArgs,
    terminal: &mut impl Write,
) -> Result<()> {
    let file = RunFile::read(path)?;
    let stored = file.last_run().ok_or_else(|| eyre!("empty run file"))?;
    let limits = limits.apply(stored.limits.apply(Limits::default()));
    let inputs = Inputs::load(input)?;
    let dates: Vec<Date> = stored.sources.iter().map(|source| source.date).collect();
    let chat = inputs.chat(dates.iter().copied())?;
    for date in &dates {
        ensure!(
            chat.sources.iter().any(|source| source.date == *date),
            "the Transcript of {date} is gone, so its answers cannot be used"
        );
    }
    // Profiles can have changed since, the answers belong to the stored ones.
    file.check(&Run::new(
        &inputs,
        chat.sources.clone(),
        stored.limits.clone(),
        stored.profiles.clone(),
    ))?;

    for note in &chat.notes {
        writeln!(terminal, "{note}")?;
    }
    let intervals = reconstruct(&chat.entries, &limits);
    for profile in &stored.profiles {
        let mut steps: Vec<Step<'_>> = Vec::new();
        let mut unanswered = 0;
        for interval in &intervals {
            let mut decision = None;
            if let Ok(batch) = &interval.outcome {
                let request = build_request(&inputs, &profile.model, batch);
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
        let result = simulate(&steps, &chat, &limits);
        print(&profile.name, &limits, &result, terminal)?;
    }
    writeln!(
        terminal,
        "\nActive mode. Every approved message counts as sent at once, and writing it takes no time.\nThe cost of Aurora's Turns is not part of this.\n\n{LIMITS_OF_REPLAY}"
    )?;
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
        let (choice, probability, selected) = match &decision.result {
            Outcome::Answered {
                choice,
                probability,
                selected,
                ..
            } => (choice, *probability, selected),
            Outcome::Unusable | Outcome::Failed { .. } => {
                result.failed += 1;
                continue;
            }
        };
        let verdict = Verdict {
            choice: Choice::Speak,
            probability,
            selected: None,
        };
        if choice != Choice::Speak.key() || !verdict.reaches(limits.min_speak) {
            result.silent += 1;
            continue;
        }
        let latency = i64::try_from(decision.latency_ms).unwrap_or(i64::MAX);
        let now = interval.at + SignedDuration::from_millis(latency);
        let line = chat
            .entries
            .iter()
            .find(|entry| Some(entry.position) == *selected);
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
            Ok(()) => *result.messages.entry(to_berlin(now).date()).or_default() += 1,
            Err(block) => *result.suppressed.entry(reason(block)).or_default() += 1,
        }
    }
    result
}

fn print(profile: &str, limits: &Limits, result: &Totals, terminal: &mut impl Write) -> Result<()> {
    let messages: usize = result.messages.values().sum();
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
    for (date, count) in &result.messages {
        writeln!(terminal, "  {date}: {count} messages")?;
    }
    Ok(())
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
}
