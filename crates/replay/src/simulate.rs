//! `simulate`: Hard Policy in Active mode over stored answers.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

use eyre::{Result, ensure, eyre};
use jiff::civil::Date;
use jiff::{SignedDuration, Timestamp};
use twitch_1337_core::ai::proactive::{Author, Block, Choice, Limits, Policy, Verdict};
use twitch_1337_core::util::to_berlin;

use crate::InputArgs;
use crate::batches::{Interval, reconstruct};
use crate::classify::{build_request, fingerprint};
use crate::inputs::{Chat, Entry, Inputs};
use crate::limits::LimitArgs;
use crate::run_file::{Decision, Outcome, Run, RunFile};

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
        "\nActive mode. Every approved message counts as sent at once, and writing it takes no time.\nThe cost of Aurora's Turns is not part of this."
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
            Some(entry) if now.duration_since(entry.line.at) <= limits.candidate_age => {
                if is_fast(&chat.entries, limits, now) {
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

/// The check right before a send, as in `Batcher::is_fast`.
fn is_fast(entries: &[Entry], limits: &Limits, now: Timestamp) -> bool {
    let arrived = entries
        .iter()
        .filter(|entry| entry.is_candidate && entry.line.at <= now)
        .filter(|entry| now.duration_since(entry.line.at) < limits.interval)
        .count();
    limits.fast_chat_max > 0 && arrived > limits.fast_chat_max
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
