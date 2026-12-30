//! `report`: what the stored answers and verdicts say. Works without the
//! Transcripts, except for the simulation.

use std::io::Write;
use std::path::Path;

use eyre::Result;
use twitch_1337_core::ai::proactive::Limits;

use crate::limits::LimitArgs;
use crate::metrics::{Advice, Case, ENOUGH, Sample, Score, Stratum, advise, calibration, latency};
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
        let cases = cases(&file, &decisions)?;
        writeln!(terminal, "\n== {} ({}) ==", profile.name, profile.model)?;
        requests(run, &decisions, terminal)?;
        let score = Score::of(&cases, &sample, limits.min_speak);
        print_score(limits.min_speak, &score, terminal)?;
        print_calibration(&cases, terminal)?;
        sweep(
            profile, &file, &cases, &sample, &replay, &limits, targets, terminal,
        )?;
        answered.push((profile, decisions));
    }
    disagreements(&answered, limits.min_speak, terminal)?;
    if replay.is_ok() {
        writeln!(terminal, "\n{ASSUMPTIONS}")?;
    }
    writeln!(terminal, "\n{LIMITS_OF_REPLAY}")?;
    Ok(())
}

fn cases<'a>(file: &'a RunFile, decisions: &[Option<&Decision>]) -> Result<Vec<Case<'a>>> {
    let mut cases = Vec::new();
    for (batch, decision) in file.batches()?.iter().zip(decisions) {
        let (Some(stratum), Some(decision)) = (
            Stratum::of(file, batch)?,
            decision.filter(|decision| decision.is_answer()),
        ) else {
            continue;
        };
        cases.push(Case {
            stratum,
            speak: decision.speak(),
            judgment: file
                .judgment(&batch.sha256)
                .filter(|judgment| judgment.rating != Rating::Skip),
        });
    }
    Ok(cases)
}

/// Never a rate without its counts.
fn rate(part: usize, whole: usize) -> String {
    if whole == 0 {
        return "unknown (no verdicts)".to_owned();
    }
    let percent = 100.0 * part as f64 / whole as f64;
    let warning = if whole < ENOUGH {
        ", too few to rely on"
    } else {
        ""
    };
    format!("{percent:.0}% ({part} of {whole}{warning})")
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
        "Verdicts are opinions, and these days need not be typical. Review after the last classification: a later one can move batches between the groups."
    )?;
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

fn recall(score: &Score) -> String {
    match score.recall {
        None => "unknown (needs verdicts from both groups)".to_owned(),
        Some(recall) => {
            let positive = score.right + score.missed;
            let warning = if positive < ENOUGH {
                ", too few to rely on"
            } else {
                ""
            };
            format!(
                "about {:.0}% (estimated from {} found and {} missed{warning})",
                100.0 * recall,
                score.right,
                score.missed
            )
        }
    }
}

fn print_score(min_speak: u8, score: &Score, terminal: &mut impl Write) -> Result<()> {
    writeln!(terminal, "At {min_speak}%:")?;
    writeln!(
        terminal,
        "  Wants to speak: {} times, {} of them reviewed",
        score.speaks,
        score.reviewed()
    )?;
    writeln!(
        terminal,
        "  Precision, right to speak: {}",
        rate(score.right, score.reviewed())
    )?;
    writeln!(terminal, "  Recall, good moments found: {}", recall(score))?;
    writeln!(
        terminal,
        "  Missed good moments in the review: {}",
        score.missed
    )?;
    writeln!(
        terminal,
        "  Selected a suitable message: {}",
        rate(score.selected_right, score.marked)
    )?;
    Ok(())
}

fn print_calibration(cases: &[Case<'_>], terminal: &mut impl Write) -> Result<()> {
    writeln!(terminal, "Calibration, how often it was right to speak:")?;
    let bins = calibration(cases);
    if bins.is_empty() {
        writeln!(terminal, "  unknown (no verdicts)")?;
    }
    for bin in bins {
        writeln!(
            terminal,
            "  The model is {:.0}% sure on average ({} to {}%): {}",
            bin.claimed(),
            bin.from,
            bin.from + 10,
            rate(bin.right, bin.verdicts)
        )?;
    }
    Ok(())
}

#[expect(clippy::too_many_arguments, reason = "one table from everything")]
fn sweep(
    profile: &Profile,
    file: &RunFile,
    cases: &[Case<'_>],
    sample: &Sample,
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
        let score = Score::of(cases, sample, min_speak);
        let mut line = format!(
            "  {min_speak}%: speaks {}, precision {}, recall {}",
            score.speaks,
            rate(score.right, score.reviewed()),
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
                rate(score.right, score.reviewed()),
                recall(&score)
            ),
            Advice::TooFewVerdicts(most) => format!(
                "none, not enough verdicts: {most} on messages it wanted to send, {ENOUGH} are needed"
            ),
            Advice::TooImprecise(at, score) => format!(
                "none reaches it with {ENOUGH} verdicts. The best is {at}% with precision {}",
                rate(score.right, score.reviewed())
            ),
        };
        writeln!(terminal, "  {name} ({target}% right): {advice}")?;
    }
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
