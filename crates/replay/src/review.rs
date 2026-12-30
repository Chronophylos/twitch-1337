//! `review`: a person rates batches without knowing what any model said.
//!
//! The only place that shows chat, and only on a terminal. The run file gets the
//! rating and the positions of the marked messages.

use std::collections::{HashMap, HashSet};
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
use crate::inputs::{Inputs, sha256};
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
    let mut index = 0;
    let mut saved = 0;
    while let Some(sha256) = queue.get(index) {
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
        let answer = ask(
            "[g]ood, [a]cceptable, [b]ad, [s]kip, [u]ndo the last one or [q]uit: ",
            answers,
            terminal,
            |answer| match answer {
                "g" => Some(Answer::Rate(Rating::Good)),
                "a" => Some(Answer::Rate(Rating::Acceptable)),
                "b" => Some(Answer::Rate(Rating::Bad)),
                "s" => Some(Answer::Rate(Rating::Skip)),
                "u" if index > 0 => Some(Answer::Undo),
                "q" => Some(Answer::Quit),
                _ => None,
            },
        )?;
        let rating = match answer {
            Some(Answer::Rate(rating)) => rating,
            // Shows it again. Its verdict counts until there is a new one.
            Some(Answer::Undo) => {
                index -= 1;
                continue;
            }
            Some(Answer::Quit) | None => break,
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
        if saved == 0 {
            out.review_starts()?;
        }
        out.judgment(Judgment {
            batch_sha256: (*sha256).to_owned(),
            rating,
            suitable,
        })?;
        index += 1;
        saved = saved.max(index);
    }
    writeln!(terminal, "\n{saved} verdicts saved.")?;
    Ok(())
}

enum Answer {
    Rate(Rating),
    Undo,
    Quit,
}

/// Up to `count` batches without a verdict, half of them ignored by every
/// model. Hashes choose and order them: random, but the same each time.
fn queue(file: &RunFile, count: usize) -> Result<Vec<&str>> {
    let mut picked = Vec::new();
    let mut ignored = Vec::new();
    let mut known = HashSet::new();
    for batch in file.batches()? {
        if let Some(judgment) = file.judgment(&batch.sha256) {
            if judgment.rating != Rating::Skip {
                known.insert(file.history(&batch.sha256));
            }
            continue;
        }
        match Stratum::of(file, batch)? {
            Some(Stratum::Picked) => picked.push(batch.sha256.as_str()),
            Some(Stratum::Ignored) => ignored.push(batch.sha256.as_str()),
            None => {}
        }
    }
    for group in [&mut picked, &mut ignored] {
        group.sort_unstable();
        // One of every kind without a verdict first, or its weight is unknown.
        let (first, later): (Vec<_>, Vec<_>) = group
            .drain(..)
            .partition(|sha256| known.insert(file.history(sha256)));
        *group = [first, later].concat();
    }
    // For an odd count, a hash decides which group gets one more. It is of both
    // groups: one that is not shown would decide the same again and again.
    let next = [&picked, &ignored].map(|group| group.first().copied().unwrap_or_default());
    let extra = order(&next.concat()).as_str() < "8";
    let half = if extra { count.div_ceil(2) } else { count / 2 };
    // What one half lacks, the other fills.
    let from_ignored = half
        .max(count.saturating_sub(picked.len()))
        .min(ignored.len());
    picked.truncate(count - from_ignored);
    ignored.truncate(from_ignored);
    let mut queue = [picked, ignored].concat();
    // Not by the hash that chose them: the bigger group has the lower ones, so
    // the order would show what the models said.
    queue.sort_by_cached_key(|sha256| order(sha256));
    Ok(queue)
}

fn order(batch_sha256: &str) -> String {
    sha256(batch_sha256.as_bytes())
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
        fixture_with(40, 4).await
    }

    /// Every `nth` batch is about trains.
    async fn fixture_with(batches: usize, nth: usize) -> Fixture {
        let provider = MockServer::start().await;
        Mock::given(wiremock::matchers::any())
            .respond_with(answer)
            .mount(&provider)
            .await;
        let [data, work] = [(); 2].map(|()| tempfile::tempdir().unwrap());
        test_data::data_dir(data.path(), &provider.uri());
        let line = |n| {
            let topic = if n % nth == 0 {
                "\u{1b}[2JZug"
            } else {
                "Wetter"
            };
            let (hour, minute) = (13 + n / 60, n % 60);
            format!("{hour}:{minute:02}:01  alice#1: {topic} {n:02}\n")
        };
        let chat: String = (0..batches).map(line).collect();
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
            let result =
                classify::run(&self.input, &selection, Some(&target), &mut Vec::new()).await;
            // Hundreds of quick answers can use up tokio's budget for this turn.
            // Dropping a `MockServer` then hangs, so start a new turn first:
            // https://github.com/LukeMathWalker/wiremock-rs/issues/180
            tokio::task::yield_now().await;
            result.unwrap();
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
        // Two asked twice more, for a 2, a 0 and a word.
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
            "Precision, right to speak: about 100%, likely 72 to 100% (weighted; 10 of the 10 reviewed were right, too few to rely on)",
            "Recall, good moments found: about 100% (10 found, 0 missed, too few to rely on; 30 of 30 silent batches reviewed, each stands for about 1; one missed moment among them would make it about 91%)",
            "Selected a suitable message, if there were several: unknown (no verdicts)",
            "They are chosen and measured on the same verdicts",
            "The model is 90% sure on average (90 to 100%): about 100%, likely 72",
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
            "50%: speaks 40, precision about 25%, likely 14 to 40% (weighted; 10 of the 40 reviewed were right), recall 100%, it speaks on every batch",
            "Cost: not reported",
            "Output tokens: not reported",
            "Custom (80% right): none reaches it with 30 verdicts. The best is 50% with precision about 25%, likely",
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
        assert!(without.contains("$0.0400") && without.contains("10 of the 10 reviewed"));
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

    /// `P` for a batch about trains, which the model wants to answer, else `i`.
    fn order_shown(shown: &str) -> String {
        let numbered = shown.lines().filter(|l| l.starts_with("   1  "));
        numbered
            .map(|l| if l.contains("Zug") { 'P' } else { 'i' })
            .collect()
    }

    /// A reviewer must not learn from the order what the model said.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_order_shows_nothing_about_the_model() {
        let f = fixture_with(300, 10).await;
        f.classify(&["judge"]).await;
        for round in 1..=2 {
            let order = order_shown(&f.review(20, &"s\n".repeat(20)).unwrap());
            assert_eq!(order.matches('P').count(), 10, "{order}");
            let halves = order.split_at(10);
            for half in [halves.0, halves.1] {
                assert!(
                    (2..=8).contains(&half.matches('P').count()),
                    "{round}: {order}"
                );
            }
        }
        // One at a time from the start, which hashes only the lowest of each group.
        let f = fixture_with(300, 10).await;
        f.classify(&["judge"]).await;
        let singles: String = (0..20)
            .map(|_| order_shown(&f.review(1, "s\n").unwrap()))
            .collect();
        assert!(
            (5..=15).contains(&singles.matches('P').count()),
            "{singles}"
        );
    }

    /// Half of the verdicts are on the few picked batches. For a model that
    /// always speaks, they still count for only those.
    #[tokio::test(flavor = "multi_thread")]
    async fn verdicts_keep_their_weight_when_a_model_is_added() {
        for (trains_are_good, expected) in [(true, "10%"), (false, "90%")] {
            let f = fixture_with(120, 10).await;
            f.classify(&["judge"]).await;
            let review = || {
                let shown = f.review(1, "").unwrap();
                let good = (order_shown(&shown) == "P") == trains_are_good;
                f.review(1, if good { "g\n1\n" } else { "b\n\n" }).unwrap();
            };
            (0..20).for_each(|_| review());
            f.classify(&["judge", "other"]).await;
            let precision = format!("50%: speaks 120, precision about {expected}, likely ");
            let before = f.report(None);
            assert!(before.contains(&precision), "{precision}: {before}");
            assert!(
                before.contains("of the 20 reviewed were right, too few to rely on)"),
                "{before}"
            );
            (0..20).for_each(|_| review());
            let after = f.report(None);
            assert!(after.contains(&precision), "{precision}: {after}");
            assert!(after.contains("of the 40 reviewed were right)"), "{after}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_kind_without_a_verdict_is_shown_first() {
        let f = fixture_with(120, 10).await;
        f.classify(&["judge"]).await;
        for _ in 0..10 {
            let shown = f.review(1, "").unwrap();
            let is_train = order_shown(&shown) == "P";
            f.review(1, if is_train { "s\n" } else { "b\n\n" }).unwrap();
        }
        // Now all are in one group, and trains are few there.
        f.classify(&["judge", "other"]).await;
        assert_eq!(order_shown(&f.review(1, "").unwrap()), "P");
    }

    /// Nobody can rate it any more, so it must not hide the other rates.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_kind_with_only_skipped_batches_is_left_out() {
        let f = fixture_with(40, 40).await;
        f.classify(&["judge"]).await;
        for _ in 0..4 {
            let shown = f.review(1, "").unwrap();
            let is_train = order_shown(&shown) == "P";
            f.review(1, if is_train { "s\n" } else { "g\n\n" }).unwrap();
        }
        let report = f.report(None);
        for expected in [
            "1 batches are left out of all rates",
            "Precision, right to speak: unknown (no verdicts)",
            "Recall, good moments found: about 0% (0 found, 3 missed",
        ] {
            assert!(report.contains(expected), "{expected}: {report}");
        }
    }

    /// The first review drew from one group, the second from two.
    #[tokio::test(flavor = "multi_thread")]
    async fn every_review_counts_with_its_own_groups() {
        let f = fixture_with(120, 10).await;
        f.classify(&["other"]).await;
        f.review(10, &"g\n\n".repeat(10)).unwrap();
        f.classify(&["judge"]).await;
        f.review(20, &"g\n\n".repeat(20)).unwrap();
        // All are good, and it speaks on 12 of 120.
        let report = f.report(None);
        assert!(
            report.contains("Recall, good moments found: about 10% ("),
            "{report}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_last_verdict_wins_and_old_ones_have_no_weight() {
        let f = fixture().await;
        f.classify(&["judge"]).await;
        // Nothing to undo at first. Then one is rated again, and one is undone
        // but keeps its verdict.
        let shown = f.review(2, "u\ns\nu\nb\n\ns\nu\nq\n").unwrap();
        assert!(shown.contains("2 verdicts saved"), "{shown}");
        let ratings: Vec<_> = f.verdicts().into_iter().map(|v| v.0).collect();
        assert_eq!(ratings, ["skip", "bad", "skip"]);
        let report = f.report(None);
        assert!(report.contains("Skipped by the reviewer: 1."), "{report}");

        // One group has no verdict yet, and the new model speaks on both.
        f.classify(&["judge", "other"]).await;
        let report = f.report(None);
        let other = report.split_once("== other").unwrap().1;
        for expected in ["50%: speaks 40, precision", "(60 to 70%):"] {
            let expected = format!(
                "{expected} unknown until the next review: it also speaks on batches nobody has rated yet"
            );
            assert!(other.contains(&expected), "{expected}: {other}");
        }

        // A file from before reviews were marked.
        let mark = "{\"type\":\"review\"}\n";
        assert_eq!(f.stored().matches(mark).count(), 1);
        let old = f.stored().replace(mark, "");
        test_data::write(f.run.parent().unwrap(), "run.jsonl", &old);
        let report = f.report(None);
        assert!(report.contains("nobody knows how many batches"), "{report}");
        for rate in ["Precision, right to speak:", "Recall, good moments found:"] {
            let expected = format!("{rate} unknown (verdicts from an older version)");
            assert!(report.contains(&expected), "{expected}: {report}");
        }
        assert!(!report.contains("likely"), "{report}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn review_writes_nothing_into_the_data_dir() {
        let f = fixture().await;
        f.classify(&["judge"]).await;
        let inside = f.input.data_dir.join("run.jsonl");
        std::fs::copy(&f.run, &inside).unwrap();
        let mut out = Vec::new();
        let refused = run(&f.input, &inside, 1, &mut "s\n".as_bytes(), &mut out);
        let refused = refused.unwrap_err().to_string();
        assert!(refused.contains("outside the data dir"), "{refused}");
        assert_eq!(
            std::fs::read(&inside).unwrap(),
            std::fs::read(&f.run).unwrap()
        );
    }
}
