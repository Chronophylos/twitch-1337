//! Live eval for `!spoiler`: classifies hand-written fixtures through the real
//! Decisions endpoint and prints a confusion matrix. Run manually:
//! `cargo nextest run -p twitch-1337-core --test ai spoiler_eval --run-ignored only --no-capture`
//! Set `SPOILER_EVAL_REVERSE=1` to send the options in reverse order; decision
//! models lean toward the first option, so both orders should agree.
#![expect(
    clippy::print_stdout,
    reason = "manual eval prints its confusion matrix"
)]

use twitch_1337_core as twitch_1337;

use std::collections::BTreeMap;
use std::time::Duration;

use llm::decision::{Answer, DecisionRequest, Question, decide, decisions_endpoint};
use twitch_1337::spoiler::verdict::{Category, build_question, state};

const DEFAULT_MODEL: &str = "nace-ai/drex-max";

const FIXTURES: [(&str, &str); 28] = [
    ("unrelated_1", include_str!("spoiler_eval/unrelated_1.txt")),
    ("unrelated_2", include_str!("spoiler_eval/unrelated_2.txt")),
    ("unrelated_3", include_str!("spoiler_eval/unrelated_3.txt")),
    ("unrelated_4", include_str!("spoiler_eval/unrelated_4.txt")),
    ("marketing_1", include_str!("spoiler_eval/marketing_1.txt")),
    ("marketing_2", include_str!("spoiler_eval/marketing_2.txt")),
    ("marketing_3", include_str!("spoiler_eval/marketing_3.txt")),
    ("marketing_4", include_str!("spoiler_eval/marketing_4.txt")),
    ("news_1", include_str!("spoiler_eval/news_1.txt")),
    ("news_2", include_str!("spoiler_eval/news_2.txt")),
    ("news_3", include_str!("spoiler_eval/news_3.txt")),
    ("news_4", include_str!("spoiler_eval/news_4.txt")),
    ("gameplay_1", include_str!("spoiler_eval/gameplay_1.txt")),
    ("gameplay_2", include_str!("spoiler_eval/gameplay_2.txt")),
    ("gameplay_3", include_str!("spoiler_eval/gameplay_3.txt")),
    ("gameplay_4", include_str!("spoiler_eval/gameplay_4.txt")),
    ("gameplay_5", include_str!("spoiler_eval/gameplay_5.txt")),
    ("story_1", include_str!("spoiler_eval/story_1.txt")),
    ("story_2", include_str!("spoiler_eval/story_2.txt")),
    ("story_3", include_str!("spoiler_eval/story_3.txt")),
    ("story_4", include_str!("spoiler_eval/story_4.txt")),
    ("story_5", include_str!("spoiler_eval/story_5.txt")),
    ("story_6", include_str!("spoiler_eval/story_6.txt")),
    ("story_7", include_str!("spoiler_eval/story_7.txt")),
    (
        "insufficient_1",
        include_str!("spoiler_eval/insufficient_1.txt"),
    ),
    (
        "insufficient_2",
        include_str!("spoiler_eval/insufficient_2.txt"),
    ),
    (
        "insufficient_3",
        include_str!("spoiler_eval/insufficient_3.txt"),
    ),
    (
        "insufficient_4",
        include_str!("spoiler_eval/insufficient_4.txt"),
    ),
];

fn category_index(key: &str) -> Option<usize> {
    Category::ALL.iter().position(|c| c.key() == key)
}

#[tokio::test]
#[ignore = "live: needs OPENROUTER_API_KEY and network"]
async fn spoiler_eval_live() {
    let Ok(key) = std::env::var("OPENROUTER_API_KEY") else {
        println!("OPENROUTER_API_KEY not set, skipping spoiler live eval");
        return;
    };
    let model = std::env::var("SPOILER_EVAL_MODEL").unwrap_or_else(|_| DEFAULT_MODEL.to_owned());
    twitch_1337::util::install_crypto_provider();
    let http = twitch_1337_outbound::client().build().unwrap();
    let mut question = build_question();
    if std::env::var_os("SPOILER_EVAL_REVERSE").is_some() {
        let Question::Choice { criteria, .. } = &mut question;
        criteria.reverse();
    }
    let endpoint = decisions_endpoint("https://openrouter.ai/api/v1").expect("endpoint");

    // matrix[expected][predicted]; last column counts refusals/errors.
    let mut matrix = [[0usize; 7]; 6];
    let mut misses: Vec<String> = Vec::new();

    for (name, raw) in FIXTURES {
        let (first, text) = raw.split_once('\n').expect("fixture has a game line");
        let game = first.strip_prefix("game: ").expect("game: prefix").trim();
        let expected_key = name.rsplit_once('_').expect("name").0;
        let expected = category_index(expected_key).expect("known category");

        let req = DecisionRequest {
            model: model.clone(),
            state: vec![state(game, text)],
            questions: BTreeMap::from([("spoiler".to_owned(), question.clone())]),
        };
        let resp = decide(&http, &endpoint, Some(&key), &req, Duration::from_secs(60))
            .await
            .unwrap_or_else(|e| panic!("{name}: decision call failed: {e:?}"));
        let answer = resp.answers.get("spoiler");
        let (predicted, note) = match answer {
            Some(Answer::Choice {
                choice,
                probabilities,
                ..
            }) => {
                let p = probabilities.get(choice.as_str()).copied().unwrap_or(0.0);
                (category_index(choice), format!("{choice} p={p:.2}"))
            }
            other => (None, format!("no choice: {other:?}")),
        };
        println!("{name:<16} {note}");
        matrix[expected][predicted.unwrap_or(6)] += 1;
        if predicted != Some(expected) {
            misses.push(format!("{name}: expected {expected_key}, got {note}"));
        }
    }

    println!("\nrows = expected, cols = predicted");
    print!("{:<14}", "");
    for c in Category::ALL {
        print!("{:>13}", c.key());
    }
    println!("{:>13}", "refusal/err");
    for (i, c) in Category::ALL.iter().enumerate() {
        print!("{:<14}", c.key());
        for n in matrix[i] {
            print!("{n:>13}");
        }
        println!();
    }
    let correct: usize = (0..6).map(|i| matrix[i][i]).sum();
    println!(
        "\naccuracy: {correct}/{} ({:.0}%)",
        FIXTURES.len(),
        correct as f64 * 100.0 / FIXTURES.len() as f64
    );
    for m in &misses {
        println!("MISS {m}");
    }
}
