//! `review`: a person rates batches without knowing what any model said.
//!
//! The only place that shows chat, and only on a terminal. The run file gets the
//! rating and the positions of the marked messages.

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::Path;
use std::sync::Arc;

use eyre::Result;
use twitch_1337_core::ai::proactive::{Batch, Limits, Line};
use twitch_1337_core::twitch::chat_sender::collapse_control_and_whitespace;
use twitch_1337_core::util::to_berlin;

use crate::InputArgs;
use crate::batches::reconstruct;
use crate::classify::{batch_sha256, position};
use crate::inputs::Inputs;
use crate::metrics::Stratum;
use crate::run_file::{Appender, Judgment, Rating, RunFile, allowed_path};

pub fn run(
    input: &InputArgs,
    path: &Path,
    count: usize,
    answers: &mut impl BufRead,
    terminal: &mut impl Write,
) -> Result<()> {
    let inputs = Inputs::load(input)?;
    let path = allowed_path(path, inputs.data_dir())?;
    let (locked, file) = RunFile::read_locked(&path)?;
    let queue = queue(&file, count)?;
    let chat = file.chat(&inputs)?;
    let limits = file.last_run()?.limits.apply(Limits::default());
    let intervals = reconstruct(&chat.entries, &limits);
    let mut batches: HashMap<String, &Batch> = HashMap::new();
    for batch in intervals.iter().filter_map(|i| i.outcome.as_ref().ok()) {
        batches.insert(batch_sha256(&inputs, batch)?, batch);
    }

    let mut out = Appender::review(locked, &file)?;
    writeln!(
        terminal,
        "{} batches to review. Would it have been good if Aurora had joined in, reacting to one of the numbered messages?\nEvery verdict is saved at once.",
        queue.len()
    )?;
    let mut saved = 0;
    for (index, sha256) in queue.iter().enumerate() {
        let Some(batch) = batches.get(*sha256) else {
            eyre::bail!("a batch of this run cannot be rebuilt");
        };
        writeln!(terminal, "\n--- {} of {} ---", index + 1, queue.len())?;
        for line in &batch.context {
            writeln!(terminal, "      {}", show(line))?;
        }
        for (number, line) in batch.candidates.iter().enumerate() {
            writeln!(terminal, "{:>4}  {}", number + 1, show(line))?;
        }
        let Some(rating) = ask(
            "[g]ood, [a]cceptable, [b]ad, [s]kip or [q]uit: ",
            answers,
            terminal,
            |answer| match answer {
                "g" => Some(Some(Rating::Good)),
                "a" => Some(Some(Rating::Acceptable)),
                "b" => Some(Some(Rating::Bad)),
                "s" => Some(Some(Rating::Skip)),
                "q" => Some(None),
                _ => None,
            },
        )?
        .flatten() else {
            break;
        };
        let mut suitable = Vec::new();
        if rating != Rating::Skip {
            let Some(marked) = ask(
                "Suitable messages, like 1 3 (empty for none): ",
                answers,
                terminal,
                |answer| marked(answer, &batch.candidates),
            )?
            else {
                break;
            };
            for line in marked {
                suitable.push(position(&chat.entries, line)?);
            }
        }
        out.judgment(Judgment {
            batch_sha256: (*sha256).to_owned(),
            rating,
            suitable,
        })?;
        saved += 1;
    }
    writeln!(terminal, "\n{saved} verdicts saved.")?;
    Ok(())
}

/// Up to `count` batches without a verdict, half of them ignored by every
/// model. The hash orders them: random, but the same each time, and it says
/// nothing about which half a batch is from.
fn queue(file: &RunFile, count: usize) -> Result<Vec<&str>> {
    let mut picked = Vec::new();
    let mut ignored = Vec::new();
    for batch in file.batches()? {
        if file.judgment(&batch.sha256).is_some() {
            continue;
        }
        match Stratum::of(file, batch)? {
            Some(Stratum::Picked) => picked.push(batch.sha256.as_str()),
            Some(Stratum::Ignored) => ignored.push(batch.sha256.as_str()),
            None => {}
        }
    }
    picked.sort_unstable();
    ignored.sort_unstable();
    // What one half lacks, the other fills.
    let from_ignored = (count / 2)
        .max(count.saturating_sub(picked.len()))
        .min(ignored.len());
    picked.truncate(count - from_ignored);
    ignored.truncate(from_ignored);
    let mut queue = [picked, ignored].concat();
    queue.sort_unstable();
    Ok(queue)
}

fn show(line: &Line) -> String {
    let time = to_berlin(line.at).strftime("%H:%M:%S");
    // Chat could hold escape sequences for the terminal.
    let text = collapse_control_and_whitespace(&line.text);
    format!("{time} {}: {text}", line.display_name)
}

fn marked<'a>(answer: &str, candidates: &'a [Arc<Line>]) -> Option<Vec<&'a Arc<Line>>> {
    let mut numbers: Vec<usize> = answer
        .split([' ', ','])
        .filter(|word| !word.is_empty())
        .map(|word| word.parse().ok())
        .collect::<Option<_>>()?;
    numbers.sort_unstable();
    numbers.dedup();
    let line = |number: usize| candidates.get(number.checked_sub(1)?);
    numbers.into_iter().map(line).collect()
}

/// Repeats the question until `read` accepts the answer. `None` at the end of
/// the input.
fn ask<T>(
    question: &str,
    answers: &mut impl BufRead,
    terminal: &mut impl Write,
    read: impl Fn(&str) -> Option<T>,
) -> Result<Option<T>> {
    loop {
        write!(terminal, "{question}")?;
        terminal.flush()?;
        let mut answer = String::new();
        if answers.read_line(&mut answer)? == 0 {
            return Ok(None);
        }
        if let Some(value) = read(answer.trim()) {
            return Ok(Some(value));
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    use super::*;
    use crate::limits::LimitArgs;
    use crate::{Selection, Target, classify, report, test_data};

    /// `decider` speaks about trains and reports a price, `decider-2` always
    /// speaks, is less sure and reports none.
    fn answer(request: &Request) -> ResponseTemplate {
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        let first = body["model"] == "decider";
        let train = body["state"][0]["candidates"]
            .as_str()
            .unwrap()
            .contains("Zug");
        let (choice, probability) = match (first, train) {
            (true, true) => ("speak", 0.9),
            (true, false) => ("ignore", 0.8),
            (false, _) => ("speak", 0.6),
        };
        let mut usage = json!({"input_tokens": 100});
        if first {
            usage["cost"] = json!(0.001);
        }
        ResponseTemplate::new(200).set_body_json(json!({
            "answers": {"participation": {
                "type": "choice", "choice": choice, "probabilities": {choice: probability}
            }},
            "usage": usage
        }))
    }

    struct Fixture {
        input: InputArgs,
        run: std::path::PathBuf,
        _provider: MockServer,
        _dirs: [tempfile::TempDir; 2],
    }

    /// Batches of one message each, a minute apart: 10 about trains, 30 not.
    async fn fixture() -> Fixture {
        let provider = MockServer::start().await;
        Mock::given(wiremock::matchers::any())
            .respond_with(answer)
            .mount(&provider)
            .await;
        let [data, work] = [(); 2].map(|()| tempfile::tempdir().unwrap());
        test_data::data_dir(data.path(), &provider.uri());
        let line = |n| {
            let topic = if n % 4 == 0 { "\u{1b}[2JZug" } else { "Wetter" };
            format!("13:{n:02}:01  alice#1: {topic} {n:02}\n")
        };
        let chat: String = (0..40).map(line).collect();
        test_data::write(data.path(), "memories/transcripts/2026-12-01.md", &chat);
        Fixture {
            input: InputArgs {
                data_dir: data.path().to_owned(),
                config: None,
            },
            run: work.path().join("run.jsonl"),
            _provider: provider,
            _dirs: [data, work],
        }
    }

    impl Fixture {
        async fn classify(&self, profiles: &[&str]) {
            let selection = Selection {
                from: "2026-12-01".parse().unwrap(),
                to: None,
                profiles: profiles.iter().map(|p| (*p).to_owned()).collect(),
                limits: LimitArgs::default(),
            };
            let target = Target {
                out: self.run.clone(),
                send_to_provider: true,
                max_requests: 1000,
            };
            classify::run(&self.input, &selection, Some(&target), &mut Vec::new())
                .await
                .unwrap();
        }

        fn review(&self, count: usize, answers: &str) -> Result<String> {
            let mut out = Vec::new();
            run(
                &self.input,
                &self.run,
                count,
                &mut answers.as_bytes(),
                &mut out,
            )?;
            Ok(String::from_utf8(out).unwrap())
        }

        fn report(&self, input: Option<&InputArgs>) -> String {
            let mut out = Vec::new();
            report::run(input, &self.run, &LimitArgs::default(), &[80], &mut out).unwrap();
            String::from_utf8(out).unwrap()
        }

        fn stored(&self) -> String {
            std::fs::read_to_string(&self.run).unwrap()
        }

        /// Ratings and numbers of marked messages.
        fn verdicts(&self) -> Vec<(String, usize)> {
            let lines = self.stored();
            let lines = lines
                .lines()
                .map(|line| serde_json::from_str(line).unwrap());
            lines
                .filter(|line: &serde_json::Value| line["type"] == "judgment")
                .map(|line| {
                    let marked = line["suitable"].as_array().unwrap().len();
                    (line["rating"].as_str().unwrap().to_owned(), marked)
                })
                .collect()
        }
    }

    /// Good for trains, bad for everything else: rates what is on the screen.
    fn rate_all(shown: &str) -> String {
        let batches = shown.split("---\n").skip(1);
        batches
            .map(|batch| {
                let candidate = batch.lines().find(|l| l.starts_with("   1  ")).unwrap();
                if candidate.contains("Zug") {
                    "g\n1\n"
                } else {
                    "b\n\n"
                }
            })
            .collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn review_is_blind_and_samples_what_models_ignored() {
        let f = fixture().await;
        f.classify(&["judge"]).await;
        // Unknown answers ask again. The end of the input is a quit.
        let shown = f
            .review(8, "gut\ng\n2\n0\neins\n1 1\na\n\nb\n1\ns\nq\n")
            .unwrap();
        assert_eq!(shown.matches("[g]ood").count(), 6, "{shown}");
        assert_eq!(shown.matches("Suitable").count(), 6);
        let expected = [("good", 1), ("acceptable", 0), ("bad", 1), ("skip", 0)];
        assert_eq!(f.verdicts(), expected.map(|(r, n)| (r.to_owned(), n)));
        for hint in [
            "speak", "ignore", "judge", "decider", "0.9", "90", "%", "\u{1b}",
        ] {
            assert!(!shown.contains(hint), "{hint}: {shown}");
        }

        // Half of a queue is ignored chat, and what has a verdict is not asked
        // again. An empty input saves nothing.
        let next = f.review(6, &"s\n".repeat(6)).unwrap();
        let candidates = |shown: &str, topic: &str| {
            let numbered = shown.lines().filter(|l| l.starts_with("   1  "));
            numbered.filter(|l| l.contains(topic)).count()
        };
        assert_eq!(
            (candidates(&next, "Zug"), candidates(&next, "Wetter")),
            (3, 3)
        );
        let rest = f.review(100, &"s\n".repeat(100)).unwrap();
        assert!(rest.contains("30 batches to review"), "{rest}");
        assert_eq!(f.verdicts().len(), 40);
        assert!(f.review(100, "").unwrap().contains("0 batches"));
        // Three verdicts, whichever group they are from. Skipped ones are none.
        let report = f.report(None);
        let numbers = |marker: &str| -> Vec<usize> {
            let found = report.split(marker).skip(1);
            let number = |rest: &str| {
                let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
                digits.parse().unwrap()
            };
            found.map(number).collect()
        };
        assert_eq!(numbers("Skipped by the reviewer: "), [37], "{report}");
        let verdicts = numbers("wanted to speak: 10, ")[0] + numbers("stayed silent: 30, ")[0];
        assert_eq!(verdicts, 3, "{report}");
        assert!(numbers("Wants to speak: 10 times, ")[0] <= 3, "{report}");
        assert!(!f.stored().contains("Zug") && !f.stored().contains("alice"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn verdicts_hold_for_other_models_and_totals_without_the_chat() {
        let f = fixture().await;
        f.classify(&["judge"]).await;
        let empty = f.report(None);
        for expected in ["Precision, right to speak: unknown", "TOO FEW VERDICTS"] {
            assert!(empty.contains(expected), "{expected}: {empty}");
        }
        // One verdict at a time: an empty input shows the next batch and saves
        // nothing, so the answer can follow from what is on the screen.
        for _ in 0..40 {
            let shown = f.review(1, "").unwrap();
            f.review(1, &rate_all(&shown)).unwrap();
        }
        assert_eq!(f.verdicts().len(), 40);
        assert_eq!(f.verdicts().iter().filter(|v| v.0 == "good").count(), 10);

        f.classify(&["judge", "other"]).await;
        let report = f.report(Some(&f.input));
        let (judge, other) = report.split_once("== other").unwrap();
        for expected in [
            "Precision, right to speak: 100% (10 of 10, too few to rely on)",
            "Recall, good moments found: about 100% (estimated from 10 found and 0 missed",
            "Selected a suitable message: 100% (10 of 10",
            "The model is 90% sure on average (90 to 100%): 100% (10 of 10",
            "Cost: $0.0400, reported by 40 of 40 answers. About $1.20 a month",
            "95%: speaks 0, precision unknown",
            "Adventurous (75% right): none, not enough verdicts: 10 on",
            "judge at 80%: 5 messages",
            "Between two messages: at least 8 min, median 8 min",
        ] {
            assert!(judge.contains(expected), "{expected}: {judge}");
        }
        for expected in [
            "At 80%:\n  Wants to speak: 0 times",
            "Missed good moments in the review: 10",
            "50%: speaks 40, precision 25% (10 of 40), recall about 100%",
            "Cost: not reported",
            "Output tokens: not reported",
            "Custom (80% right): none reaches it with 30 verdicts. The best is 50% with precision 25% (10 of 40)",
            "of 40 batches, only judge speaks in 10, only other in 0",
        ] {
            assert!(other.contains(expected), "{expected}: {other}");
        }
        assert!(!report.contains("Zug") && !report.contains("alice"));

        // Without the chat only the simulation goes.
        let without = f.report(None);
        let transcript = f.input.data_dir.join("memories/transcripts/2026-12-01.md");
        test_data::write(&f.input.data_dir, "memories/transcripts/2026-12-01.md", "");
        let changed = f.report(Some(&f.input));
        assert!(
            changed.contains("No simulated messages: changed since"),
            "{changed}"
        );
        assert!(f.review(1, "").is_err());
        std::fs::remove_file(&transcript).unwrap();
        let gone = f.report(Some(&f.input));
        assert!(f.review(1, "").is_err());
        let after_reason = |text: &str| text.split_once("== judge").unwrap().1.to_owned();
        assert_eq!(after_reason(&gone), after_reason(&without));
        assert_eq!(after_reason(&changed), after_reason(&without));
        assert!(without.contains("$0.0400") && without.contains("100% (10 of 10"));
        assert!(!without.contains("messages within the limits"));
    }

    /// The first version did not store the batches.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_of_the_first_version_is_completed_for_free() {
        let f = fixture().await;
        f.classify(&["judge"]).await;
        let mut lines: Vec<serde_json::Value> = f
            .stored()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        lines[0].as_object_mut().unwrap().remove("batches");
        let old: String = lines.iter().map(|line| format!("{line}\n")).collect();
        test_data::write(f.run.parent().unwrap(), "run.jsonl", &old);
        let refused = f.review(1, "").unwrap_err().to_string();
        assert!(refused.contains("Run its `classify` command again"));
        let sent = f._provider.received_requests().await.unwrap().len();
        f.classify(&["judge"]).await;
        assert_eq!(f._provider.received_requests().await.unwrap().len(), sent);
        assert!(f.review(1, "").unwrap().contains("1 batches"));
    }
}
