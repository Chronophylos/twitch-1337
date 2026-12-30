//! `report`: what the stored answers and verdicts say. Works without the
//! Transcripts, except for the simulation.

use std::io::Write;
use std::path::Path;

use eyre::Result;
use twitch_1337_core::ai::proactive::Limits;

use crate::limits::LimitArgs;
use crate::metrics::{
    Advice, Case, ENOUGH, Sample, Score, Share, Unknown, advise, calibration, latency,
};
use crate::run_file::{Decision, Outcome, Profile, Rating, Run, RunFile};
use crate::simulate::{ASSUMPTIONS, Replay};
use crate::{InputArgs, LIMITS_OF_REPLAY};

const SWEEP: std::ops::RangeInclusive<u8> = 50..=95;
const TARGETS: [(&str, u8); 3] = [("Adventurous", 75), ("Balanced", 85), ("Conservative", 95)];
const DAYS_PER_MONTH: f64 = 30.0;

pub fn run(
    input: Option<&InputArgs>,
    path: &Path,
    limits: &LimitArgs,
    targets: &[u8],
    terminal: &mut impl Write,
) -> Result<()> {
    let file = RunFile::read(path)?;
    let run = file.last_run()?;
    let batches = file.batches()?;
    let limits = limits.apply(run.limits.apply(Limits::default()));
    let sample = Sample::of(&file)?;
    writeln!(
        terminal,
        "{} Transcripts, {} batches, prompt version {}.",
        run.sources.len(),
        batches.len(),
        run.prompt_version
    )?;
    print_sample(&sample, terminal)?;

    let replay = match input {
        Some(input) => Replay::load(input, &file, &limits),
        None => Err(eyre::eyre!("no --data-dir")),
    };
    if let Err(reason) = &replay {
        writeln!(
            terminal,
            "\nNo simulated messages: {reason:#}\nAll other numbers come from the run file and stay valid for the chat it was made from."
        )?;
    }

    let mut answered = Vec::new();
    for (index, profile) in run.profiles.iter().enumerate() {
        let decisions: Vec<Option<&Decision>> = batches
            .iter()
            .map(|batch| file.decision(&profile.name, batch.requests.get(index)?))
            .collect();
        let cases = cases(&file, &sample, &decisions)?;
        writeln!(terminal, "\n== {} ({}) ==", profile.name, profile.model)?;
        requests(run, &decisions, terminal)?;
        let score = Score::of(&cases, limits.min_speak);
        print_score(limits.min_speak, &score, terminal)?;
        print_calibration(&cases, terminal)?;
        sweep(profile, &file, &cases, &replay, &limits, targets, terminal)?;
        answered.push((profile, decisions));
    }
    disagreements(&answered, limits.min_speak, terminal)?;
    if replay.is_ok() {
        writeln!(terminal, "\n{ASSUMPTIONS}")?;
    }
    writeln!(terminal, "\n{LIMITS_OF_REPLAY}")?;
    Ok(())
}

fn cases<'a>(
    file: &'a RunFile,
    sample: &Sample,
    decisions: &[Option<&Decision>],
) -> Result<Vec<Case<'a>>> {
    let mut cases = Vec::new();
    for (batch, decision) in file.batches()?.iter().zip(decisions) {
        let Some(decision) = decision.filter(|decision| decision.is_answer()) else {
            continue;
        };
        cases.push(Case {
            weight: sample.weight(file, &batch.sha256),
            speak: decision.speak(),
            judgment: file
                .judgment(&batch.sha256)
                .filter(|judgment| judgment.rating != Rating::Skip),
            messages: decision.candidates.len(),
        });
    }
    Ok(cases)
}

/// Never a rate without its counts and what else it could be.
fn rate(share: &Share, unknown: Option<Unknown>) -> String {
    if let Some(why) = unknown {
        return why_unknown(why, "it also speaks on");
    }
    let (Some(value), Some((low, high))) = (share.value(), share.range()) else {
        return "unknown (no verdicts)".to_owned();
    };
    format!(
        "about {:.0}%, likely {:.0} to {:.0}% (weighted; {} of the {} reviewed were right{})",
        100.0 * value,
        100.0 * low,
        100.0 * high,
        share.yes,
        share.all,
        warning(share.all)
    )
}

fn why_unknown(why: Unknown, does: &str) -> String {
    match why {
        Unknown::Unreviewed => {
            format!("unknown until the next review: {does} batches nobody has rated yet")
        }
        Unknown::OldVersion => "unknown (verdicts from an older version)".to_owned(),
    }
}

fn warning(verdicts: usize) -> &'static str {
    if verdicts < ENOUGH {
        ", too few to rely on"
    } else {
        ""
    }
}

fn print_sample(sample: &Sample, terminal: &mut impl Write) -> Result<()> {
    for (what, group) in [
        ("a model wanted to speak", sample.picked),
        ("every model stayed silent", sample.ignored),
    ] {
        writeln!(
            terminal,
            "Batches where {what}: {}, {} with a verdict, {} not reviewed or skipped.",
            group.batches,
            group.verdicts,
            group.batches - group.verdicts
        )?;
    }
    writeln!(
        terminal,
        "Skipped by the reviewer: {}. Batches without a verdict count neither as right nor as wrong.",
        sample.skipped
    )?;
    if [sample.picked, sample.ignored]
        .iter()
        .any(|group| group.batches > 0 && group.verdicts < ENOUGH)
    {
        writeln!(
            terminal,
            "TOO FEW VERDICTS: below {ENOUGH} in one of the groups, so the rates below are only a hint."
        )?;
    }
    writeln!(
        terminal,
        "Verdicts are opinions, and these days need not be typical. Each verdict counts for the batches it stands for, so rates can differ from the plain counts next to them."
    )?;
    if sample.is_old {
        writeln!(
            terminal,
            "This file has verdicts from an older version, and nobody knows how many batches they stand for. No rates and no recommendation; review again with a new file."
        )?;
    } else if sample.unknown > 0 && sample.unknown < sample.picked.batches + sample.ignored.batches
    {
        writeln!(
            terminal,
            "{} batches are of a kind without a verdict, for example after another classification. A review shows one of each kind first.",
            sample.unknown
        )?;
    }
    if sample.left_out > 0 {
        writeln!(
            terminal,
            "{} batches are left out of all rates, because every one of their kind was skipped.",
            sample.left_out
        )?;
    }
    Ok(())
}

/// The client reads missing token counts as 0, and no answer uses none.
fn reported(tokens: Option<u64>) -> Option<u64> {
    tokens.filter(|tokens| *tokens > 0)
}

fn requests(run: &Run, decisions: &[Option<&Decision>], terminal: &mut impl Write) -> Result<()> {
    let known: Vec<&Decision> = decisions.iter().flatten().copied().collect();
    let count = |wanted: fn(&Outcome) -> bool| known.iter().filter(|d| wanted(&d.result)).count();
    writeln!(
        terminal,
        "Requests: {} answered, {} with an unusable answer, {} failed, {} not asked.",
        count(|o| matches!(o, Outcome::Answered { .. })),
        count(|o| matches!(o, Outcome::Unusable)),
        count(|o| matches!(o, Outcome::Failed { .. })),
        decisions.len() - known.len(),
    )?;
    let answers: Vec<_> = known.iter().filter(|d| d.is_answer()).collect();
    if let Some((mean, p95)) = latency(answers.iter().map(|d| d.latency_ms).collect()) {
        writeln!(
            terminal,
            "Latency: mean {mean} ms, 95% within {p95} ms ({} answers).",
            answers.len()
        )?;
    }
    for (what, tokens) in [
        (
            "Input",
            answers
                .iter()
                .filter_map(|d| reported(d.input_tokens))
                .collect(),
        ),
        (
            "Output",
            answers
                .iter()
                .filter_map(|d| reported(d.output_tokens))
                .collect::<Vec<_>>(),
        ),
    ] {
        if tokens.is_empty() {
            writeln!(terminal, "{what} tokens: not reported.")?;
        } else {
            writeln!(
                terminal,
                "{what} tokens: {}, reported by {} of {} answers.",
                tokens.iter().sum::<u64>(),
                tokens.len(),
                answers.len()
            )?;
        }
    }
    let costs: Vec<f64> = answers.iter().filter_map(|d| d.cost_usd).collect();
    if costs.is_empty() {
        writeln!(
            terminal,
            "Cost: not reported, which does not mean free. No monthly cost."
        )?;
    } else {
        let total: f64 = costs.iter().sum();
        let average = total / costs.len() as f64;
        let per_day = decisions.len() as f64 / run.sources.len().max(1) as f64;
        writeln!(
            terminal,
            "Cost: ${total:.4}, reported by {} of {} answers. About ${:.2} a month if every batch is judged; the hourly limit and Active ask for fewer. Aurora's Turns come on top and are not known here.",
            costs.len(),
            answers.len(),
            average * per_day * DAYS_PER_MONTH
        )?;
    }
    Ok(())
}

/// What nobody found is only known from the silent batches in the review, and
/// those are few.
fn recall(score: &Score) -> String {
    if score.recall_unknown != Some(Unknown::OldVersion) && score.speaks > 0 && score.silent == 0 {
        return "100%, it speaks on every batch".to_owned();
    }
    if let Some(why) = score.recall_unknown {
        let does = match score.precision_unknown {
            Some(_) => "it also speaks on",
            None => "it stays silent on",
        };
        return why_unknown(why, does);
    }
    let Some(value) = score.recall.value() else {
        return "unknown (no good moment in the review)".to_owned();
    };
    let reviewed = score.silent_verdicts;
    let missed = score.recall.all - score.recall.yes;
    let mut each = String::new();
    if reviewed > 0 {
        each = format!(
            ", each stands for about {:.0}",
            score.silent as f64 / reviewed as f64
        );
        if missed == 0 {
            each += &format!(
                "; one missed moment among them would make it about {:.0}%",
                100.0 * score.recall_with_a_miss()
            );
        }
    }
    format!(
        "about {:.0}% ({} found, {missed} missed{}; {reviewed} of {} silent batches reviewed{each})",
        100.0 * value,
        score.recall.yes,
        warning(score.recall.all.min(reviewed)),
        score.silent,
    )
}

fn print_score(min_speak: u8, score: &Score, terminal: &mut impl Write) -> Result<()> {
    writeln!(terminal, "At {min_speak}%:")?;
    writeln!(
        terminal,
        "  Wants to speak: {} times, {} of them reviewed",
        score.speaks, score.precision.all
    )?;
    writeln!(
        terminal,
        "  Precision, right to speak: {}",
        rate(&score.precision, score.precision_unknown)
    )?;
    writeln!(terminal, "  Recall, good moments found: {}", recall(score))?;
    writeln!(
        terminal,
        "  Missed good moments in the review: {}",
        score.recall.all - score.recall.yes
    )?;
    writeln!(
        terminal,
        "  Selected a suitable message, if there were several: {}",
        rate(&score.selection, score.precision_unknown)
    )?;
    Ok(())
}

fn print_calibration(cases: &[Case<'_>], terminal: &mut impl Write) -> Result<()> {
    writeln!(terminal, "Calibration, how often it was right to speak:")?;
    let bins = calibration(cases);
    if bins.is_empty() {
        let is_old = cases
            .iter()
            .any(|case| case.weight == Err(Unknown::OldVersion));
        let why = rate(&Share::default(), is_old.then_some(Unknown::OldVersion));
        writeln!(terminal, "  {why}")?;
    }
    for bin in bins {
        writeln!(
            terminal,
            "  The model is {:.0}% sure on average ({} to {}%): {}",
            bin.claimed(),
            bin.from,
            bin.from + 10,
            rate(&bin.right, bin.unknown)
        )?;
    }
    Ok(())
}

fn sweep(
    profile: &Profile,
    file: &RunFile,
    cases: &[Case<'_>],
    replay: &Result<Replay>,
    limits: &Limits,
    targets: &[u8],
    terminal: &mut impl Write,
) -> Result<()> {
    let steps = match replay {
        Ok(replay) => Some((replay, replay.steps(file, profile))),
        Err(_) => None,
    };
    writeln!(terminal, "Thresholds:")?;
    let mut scores = Vec::new();
    for min_speak in SWEEP.step_by(5) {
        let score = Score::of(cases, min_speak);
        let mut line = format!(
            "  {min_speak}%: speaks {}, precision {}, recall {}",
            score.speaks,
            rate(&score.precision, score.precision_unknown),
            recall(&score)
        );
        if let Some((replay, Ok(steps))) = &steps {
            let limits = Limits {
                min_speak,
                ..limits.clone()
            };
            let messages = replay.simulate(steps, &limits).messages.len();
            line += &format!(", {messages} messages within the limits");
        }
        writeln!(terminal, "{line}")?;
        scores.push((min_speak, score));
    }
    writeln!(
        terminal,
        "Recommended thresholds for a wanted precision, only from the verdicts above. Nothing is changed:"
    )?;
    let custom = targets.iter().map(|target| ("Custom", *target));
    for (name, target) in TARGETS.into_iter().chain(custom) {
        let advice = match advise(&scores, target) {
            Advice::Threshold(at, score) => format!(
                "{at}%, with precision {} and recall {}",
                rate(&score.precision, score.precision_unknown),
                recall(&score)
            ),
            Advice::Unknown => {
                "none until the next review: it also speaks on batches nobody has rated yet"
                    .to_owned()
            }
            Advice::TooFewVerdicts(most) => format!(
                "none, not enough verdicts: {most} on messages it wanted to send, {ENOUGH} are needed"
            ),
            Advice::TooImprecise(at, score) => format!(
                "none reaches it with {ENOUGH} verdicts. The best is {at}% with precision {}",
                rate(&score.precision, score.precision_unknown)
            ),
        };
        writeln!(terminal, "  {name} ({target}% right): {advice}")?;
    }
    writeln!(
        terminal,
        "They are chosen and measured on the same verdicts, so expect less in live chat."
    )?;
    match steps {
        Some((replay, Ok(steps))) => {
            let totals = replay.simulate(&steps, limits);
            replay.print(&profile.name, limits, &totals, terminal)?;
        }
        Some((_, Err(reason))) => writeln!(terminal, "No simulated messages: {reason:#}")?,
        None => {}
    }
    Ok(())
}

/// Compared where both have answered.
fn disagreements(
    answered: &[(&Profile, Vec<Option<&Decision>>)],
    min_speak: u8,
    terminal: &mut impl Write,
) -> Result<()> {
    for (index, (a, of_a)) in answered.iter().enumerate() {
        for (b, of_b) in answered.iter().skip(index + 1) {
            let (mut both, mut only_a, mut only_b, mut other_line) = (0, 0, 0, 0);
            for (a, b) in of_a.iter().zip(of_b) {
                let (Some(a), Some(b)) = (a, b) else { continue };
                if !a.is_answer() || !b.is_answer() {
                    continue;
                }
                both += 1;
                let speaks = |d: &Decision| d.speak().filter(|s| s.reaches(min_speak));
                match (speaks(a), speaks(b)) {
                    (Some(a), Some(b)) => other_line += usize::from(a.selected != b.selected),
                    (Some(_), None) => only_a += 1,
                    (None, Some(_)) => only_b += 1,
                    (None, None) => {}
                }
            }
            writeln!(
                terminal,
                "\n{} and {} at {min_speak}%: of {both} batches, only {} speaks in {only_a}, only {} in {only_b}, both but about different messages in {other_line}.",
                a.name, b.name, a.name, b.name
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inputs::Position;

    #[test]
    fn disagreements_count_other_messages_only_if_both_speak() {
        let decision = |speaks: Option<usize>, probability| Decision {
            profile: String::new(),
            request_sha256: String::new(),
            at: "2026-12-29T12:00:00Z".parse().unwrap(),
            candidates: Vec::new(),
            latency_ms: 0,
            input_tokens: None,
            output_tokens: None,
            cost_usd: None,
            result: Outcome::Answered {
                choice: if speaks.is_some() { "speak" } else { "ignore" }.into(),
                probability,
                probabilities: Default::default(),
                selected: speaks.map(|line| Position {
                    date: "2026-12-29".parse().unwrap(),
                    line,
                }),
            },
        };
        let failed = Decision {
            result: Outcome::Failed {
                reason: "timeout".into(),
            },
            ..decision(None, 0.9)
        };
        let of_a = [
            decision(Some(1), 0.9),
            decision(Some(1), 0.9),
            decision(Some(1), 0.9),
            decision(None, 0.9),
            decision(Some(1), 0.9),
        ];
        let of_b = [
            decision(Some(1), 0.9),
            decision(Some(2), 0.9),
            // Not sure enough.
            decision(Some(2), 0.7),
            decision(Some(2), 0.9),
            failed,
        ];
        let profile = |name: &str| Profile {
            name: name.into(),
            model: String::new(),
            endpoint: None,
        };
        let (a, b) = (profile("a"), profile("b"));
        let answered = [
            (&a, of_a.iter().map(Some).collect()),
            (&b, of_b.iter().map(Some).collect()),
        ];
        let mut out = Vec::new();
        disagreements(&answered, 80, &mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(
            out.contains("of 4 batches, only a speaks in 1, only b in 1, both but about different messages in 1."),
            "{out}"
        );
    }
}
