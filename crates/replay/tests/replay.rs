//! The built program against a made-up data dir and a wiremock provider.
#![expect(
    clippy::unwrap_used,
    reason = "test crate: helper fns outside #[test] still trip this; a panic is a test failure"
)]

#[path = "../src/test_data.rs"]
mod test_data;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use tempfile::TempDir;
use test_data::{SOUL, data_dir, write};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const WATCHLIST: &str = "Achte auf Modelleisenbahnen.";

struct Fixture {
    provider: MockServer,
    data: TempDir,
    work: TempDir,
}

/// Two days: six batches, one more that is too fast, and an answer of Aurora.
async fn fixture(response: ResponseTemplate) -> Fixture {
    let provider = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/alpha/decisions"))
        .respond_with(response)
        .mount(&provider)
        .await;
    let data = tempfile::tempdir().unwrap();
    data_dir(data.path(), &provider.uri());
    write(
        data.path(),
        "memories/scratch/aurora-watchlist.md",
        &format!(
            "---\nupdated_at: 2026-12-01T00:00:00.000Z\ncreated_by: aurora\n---\n{WATCHLIST}\n"
        ),
    );
    let mut first = String::from(
        "13:00:01  alice#1: geheimnis eins\n\
         13:00:21  bob#2: geheimnis zwei\n\
         13:00:22  supibot#3: geheimnis bot\n\
         13:10:01  alice#1: geheimnis drei\n",
    );
    for n in 0..6 {
        first += &format!("13:20:0{n}  bob#2: geheimnis schnell {n}\n");
    }
    first += "14:00:01  aurora_bot: geheimnis aurora\n\
              14:01:01  alice#1: geheimnis vier\n\
              kaputte geheimnis zeile\n";
    write(data.path(), "memories/transcripts/2026-12-01.md", &first);
    write(
        data.path(),
        "memories/transcripts/2026-12-02.md",
        "13:00:01  alice#1: geheimnis fünf\n13:30:01  bob#2: geheimnis sechs\n",
    );
    // Its second line is from the next day, after the Ritual.
    write(
        data.path(),
        "memories/transcripts/2026-12-04.md",
        "13:00:01  alice#1: geheimnis sieben\n05:00:01  bob#2: geheimnis acht\n",
    );
    write(
        data.path(),
        "memories/transcripts/today.md",
        "13:00:01  alice#1: geheimnis heute\n",
    );
    Fixture {
        provider,
        data,
        work: tempfile::tempdir().unwrap(),
    }
}

/// The provider also reports a choice nobody asked about.
fn speak(probability: f64) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "answers": {"participation": {
            "type": "choice", "choice": "speak",
            "probabilities": {"speak": probability, "ignore": 0.05, "geheimnis": 0.01}
        }},
        "usage": {"input_tokens": 100, "cost": 0.001}
    }))
}

struct Ran {
    ok: bool,
    out: String,
}

impl Fixture {
    fn run_file(&self) -> PathBuf {
        self.work.path().join("run.jsonl")
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_aurora-replay"));
        command
            .args(args)
            .args(["--data-dir", self.data.path().to_str().unwrap()]);
        command
    }

    fn run(&self, args: &[&str]) -> Ran {
        let output = self.command(args).output().unwrap();
        let mut out = String::from_utf8(output.stdout).unwrap();
        out += &String::from_utf8(output.stderr).unwrap();
        // The terminal is not for chat either.
        assert!(!out.contains("geheim") && !out.contains("sk-very"), "{out}");
        Ran {
            ok: output.status.success(),
            out,
        }
    }

    fn classify(&self, out: &Path, extra: &[&str]) -> Ran {
        self.run(&[&classify_args(out)[..], extra].concat())
    }

    fn simulate(&self, extra: &[&str]) -> Ran {
        let file = self.run_file();
        let mut args = vec!["simulate", file.to_str().unwrap()];
        args.extend(extra);
        self.run(&args)
    }

    async fn requests(&self) -> Vec<Value> {
        let requests = self.provider.received_requests().await.unwrap();
        requests
            .iter()
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect()
    }
}

fn classify_args(out: &Path) -> [&str; 9] {
    let out = out.to_str().unwrap();
    [
        "classify",
        "--from",
        "2026-12-01",
        "--to",
        "2026-12-02",
        "--profile",
        "judge",
        "--out",
        out,
    ]
}

/// Path, content and time of every file.
fn snapshot(dir: &Path) -> BTreeMap<PathBuf, (Vec<u8>, SystemTime)> {
    let mut found = BTreeMap::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let modified = path.metadata().unwrap().modified().unwrap();
            if path.is_dir() {
                found.insert(path.clone(), (Vec::new(), modified));
                dirs.push(path);
            } else {
                let bytes = std::fs::read(&path).unwrap();
                found.insert(path, (bytes, modified));
            }
        }
    }
    found
}

/// Estimate, refuse to send, send once, then change limits for free.
#[tokio::test(flavor = "multi_thread")]
async fn sends_only_with_the_flag_and_reuses_every_answer() {
    let f = fixture(speak(0.85)).await;
    let before = snapshot(f.data.path());
    let file = f.run_file();

    let estimate = f.run(&[
        "estimate",
        "--from",
        "2026-12-01",
        "--to",
        "2026-12-04",
        "--profile",
        "judge",
        "--profile",
        "other",
    ]);
    assert!(estimate.ok, "{}", estimate.out);
    for expected in [
        "judge (decider): 8 requests",
        "other (decider-2): 8 requests",
        "1 left out because chat was too fast",
        "2026-12-01: 1 lines not readable",
        "2026-12-03: no Transcript",
        "2026-12-04: holds more than one day",
        "Cost unknown",
    ] {
        assert!(
            estimate.out.contains(expected),
            "{expected}: {}",
            estimate.out
        );
    }
    let refused = f.classify(&file, &[]);
    assert!(refused.ok && refused.out.contains("Nothing was sent"));
    let too_many = f.classify(&file, &["--send-to-provider", "--max-requests", "5"]);
    assert!(!too_many.ok && too_many.out.contains("6 requests are needed"));
    assert!(f.requests().await.is_empty());
    assert!(!file.exists());

    let sent = f.classify(&file, &["--send-to-provider"]);
    assert!(sent.ok, "{}", sent.out);
    let requests = f.requests().await;
    assert_eq!(requests.len(), 6);
    let all = serde_json::to_string(&requests).unwrap();
    assert!(all.contains(SOUL) && all.contains(WATCHLIST));
    assert!(!all.contains("geheimnis heute"));

    let text = std::fs::read_to_string(&file).unwrap();
    for secret in ["geheim", "Zugverbindungen", "Modelleisenbahn", "sk-very"] {
        assert!(!text.contains(secret), "{secret}");
    }
    for login in ["alice", "bob", "aurora_bot"] {
        assert!(!text.contains(login), "{login}");
    }
    assert!(text.contains(r#""probabilities":{"participation":{"ignore":0.05,"speak":0.85}}"#));

    // Cooldown: 13:00:21 after the first one, 14:01:01 after her own line.
    let strict = f.simulate(&[]);
    assert!(
        strict.out.contains("4 messages, 4 requests"),
        "{}",
        strict.out
    );
    assert!(strict.out.contains("Not judged, cooldown: 2"));
    assert!(strict.out.contains("2026-12-01: 2 messages"));
    assert!(strict.out.contains("2026-12-01: 1 lines not readable"));
    assert!(strict.out.contains("only totals compare"));
    let free = f.simulate(&["--cooldown-mins", "0", "--daily-messages", "3"]);
    assert!(free.out.contains("5 messages"), "{}", free.out);
    assert!(free.out.contains("daily limit: 1"));
    let high = f.simulate(&["--min-speak", "90"]);
    assert!(high.out.contains("0 messages"), "{}", high.out);

    // Another batch size has no answers yet; a higher maximum needs one more.
    let other_batches = f.simulate(&["--context-messages", "0"]);
    assert!(!other_batches.ok && other_batches.out.contains("no stored answer"));
    let again = f.classify(&file, &["--send-to-provider"]);
    assert!(again.out.contains("0 requests, 6 already answered"));
    assert_eq!(f.requests().await.len(), 6);
    let raised = f.classify(&file, &["--fast-chat-max", "6"]);
    assert!(raised.out.contains("1 requests, 6 already answered"));
    assert!(raised.out.contains("About $0.0010"), "{}", raised.out);

    assert_eq!(f.requests().await.len(), 6);
    assert_eq!(snapshot(f.data.path()), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn answers_about_changed_sources_are_refused() {
    let f = fixture(speak(0.9)).await;
    let file = f.run_file();
    assert!(f.classify(&file, &["--send-to-provider"]).ok);
    let sent = f.requests().await.len();
    let stored = std::fs::read(&file).unwrap();
    // A stored answer belongs to the stored profile, whatever it is now. So
    // `simulate` only refuses the other changes.
    for (name, from, to, reason, simulates) in [
        (
            "memories/transcripts/2026-12-02.md",
            "fünf",
            "5",
            "the Transcript of 2026-12-02",
            false,
        ),
        ("memories/SOUL.md", "mag", "hasst", "SOUL", false),
        (
            "memories/scratch/aurora-watchlist.md",
            "Achte",
            "Schau",
            "the Watchlist",
            false,
        ),
        // Someone else's note with this name is not her Watchlist.
        (
            "memories/scratch/aurora-watchlist.md",
            "created_by: aurora",
            "created_by: 7",
            "the Watchlist",
            false,
        ),
        (
            "settings.ron",
            "ai: (",
            "ai: (dreamer: (run_at: Some(\"14:00\")),",
            "the time of the Ritual",
            false,
        ),
        (
            "settings.ron",
            "\"decider\"",
            "\"neu\"",
            "the profile \"judge\"",
            true,
        ),
        (
            "settings.ron",
            "127.0.0.1",
            "localhost",
            "the profile \"judge\"",
            true,
        ),
    ] {
        let original = std::fs::read_to_string(f.data.path().join(name)).unwrap();
        write(f.data.path(), name, &original.replace(from, to));
        let classify = f.classify(&file, &["--send-to-provider"]);
        assert!(
            !classify.ok && classify.out.contains(reason),
            "{}",
            classify.out
        );
        let simulate = f.simulate(&[]);
        assert_eq!(simulate.ok, simulates, "{}", simulate.out);
        write(f.data.path(), name, &original);
    }
    let old_prompt = String::from_utf8(stored.clone())
        .unwrap()
        .replace("\"prompt_version\":", "\"prompt_version\":9");
    write(f.work.path(), "old.jsonl", &old_prompt);
    let old_prompt = f.classify(&f.work.path().join("old.jsonl"), &["--send-to-provider"]);
    assert!(!old_prompt.ok && old_prompt.out.contains("the prompt version"));
    std::fs::remove_file(f.data.path().join("memories/transcripts/2026-12-02.md")).unwrap();
    assert!(f.simulate(&[]).out.contains("2026-12-02 is gone"));
    assert_eq!(f.requests().await.len(), sent);
    assert_eq!(std::fs::read(&file).unwrap(), stored);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_run_file_outside_the_data_dir_is_written() {
    let f = fixture(speak(0.9)).await;
    let before = snapshot(f.data.path());
    let link = f.work.path().join("link");
    std::os::unix::fs::symlink(f.data.path().join("settings.ron"), &link).unwrap();
    let folder = f.work.path().join("folder");
    std::os::unix::fs::symlink(f.data.path(), &folder).unwrap();
    write(f.work.path(), "notes.txt", "meins\n");
    for out in [
        f.data.path().join("run.jsonl"),
        f.data.path().join("memories/SOUL.md"),
        folder.join("run.jsonl"),
        link,
        f.work.path().join("notes.txt"),
    ] {
        let ran = f.classify(&out, &["--send-to-provider"]);
        assert!(!ran.ok, "{}: {}", out.display(), ran.out);
    }
    assert_eq!(snapshot(f.data.path()), before);
    let notes = std::fs::read_to_string(f.work.path().join("notes.txt")).unwrap();
    assert_eq!(notes, "meins\n");
    assert!(f.requests().await.is_empty());

    // The folder with the Transcripts can itself be a link.
    let real = f.work.path().join("real");
    let memories = f.data.path().join("memories");
    std::fs::rename(&memories, &real).unwrap();
    std::os::unix::fs::symlink(&real, &memories).unwrap();
    let ran = f.classify(&real.join("run.jsonl"), &["--send-to-provider"]);
    assert!(
        !ran.ok && ran.out.contains("outside the data dir"),
        "{}",
        ran.out
    );
}

/// A failed request is asked again, and half a line does not break the file.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_run_stops_early_and_can_be_continued() {
    let quoting = json!({"error": {"message": "bad input: geheimnis eins"}});
    let f = fixture(ResponseTemplate::new(500).set_body_json(quoting)).await;
    let file = f.run_file();
    let failed = f.classify(&file, &["--send-to-provider"]);
    assert!(
        !failed.ok && failed.out.contains("HTTP 500"),
        "{}",
        failed.out
    );
    let mut text = std::fs::read_to_string(&file).unwrap();
    assert!(!text.contains("geheim"));
    text += "{\"type\":\"deci";
    write(f.work.path(), "run.jsonl", &text);
    // Cut inside a letter.
    let mut options = std::fs::File::options();
    let mut cut = options.append(true).open(&file).unwrap();
    std::io::Write::write_all(&mut cut, &[0xC3]).unwrap();

    f.provider.reset().await;
    Mock::given(method("POST"))
        .respond_with(speak(0.9))
        .mount(&f.provider)
        .await;
    let continued = f.classify(&file, &["--send-to-provider"]);
    assert!(continued.ok, "{}", continued.out);
    assert_eq!(f.requests().await.len(), 6);
    let simulated = f.simulate(&[]);
    assert!(simulated.out.contains("0 failed"), "{}", simulated.out);
}

/// The bot leaves such a note out, so replay must too.
#[tokio::test(flavor = "multi_thread")]
#[expect(clippy::disallowed_methods, reason = "a note that is not text")]
async fn an_unusable_watchlist_is_not_sent() {
    let head = "---\nupdated_at: 2026-12-01T00:00:00.000Z\ncreated_by: aurora\n---\n";
    for (note, sent) in [
        (format!("{head}{}", "x".repeat(1024)).into_bytes(), true),
        (format!("{head}{}", "x".repeat(1025)).into_bytes(), false),
        (b"---\nupdated_at: geheim\n---\ngeheim".to_vec(), false),
        // Not UTF-8.
        ([head.as_bytes(), b"geheim \xFF"].concat(), false),
    ] {
        let f = fixture(speak(0.9)).await;
        let path = "memories/scratch/aurora-watchlist.md";
        std::fs::write(f.data.path().join(path), &note).unwrap();
        let ran = f.classify(&f.run_file(), &["--send-to-provider"]);
        assert!(ran.ok, "{}", ran.out);
        assert_eq!(ran.out.contains("The Watchlist is damaged or over"), !sent);
        for request in f.requests().await {
            assert_eq!(request["state"][0].get("watchlist").is_some(), sent);
        }
    }
}

/// An unusable answer was paid for, so it is not asked for again.
#[tokio::test(flavor = "multi_thread")]
async fn an_unusable_answer_is_kept() {
    let odd = json!({"answers": {"participation": {"type": "choice", "choice": "geheimnis"}}});
    let f = fixture(ResponseTemplate::new(200).set_body_json(odd)).await;
    let file = f.run_file();
    for _ in 0..2 {
        assert!(f.classify(&file, &["--send-to-provider"]).ok);
        assert_eq!(f.requests().await.len(), 6);
    }
}

/// Two runs on one file would pay for everything twice.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_run_on_the_same_file_is_refused() {
    let f = fixture(speak(0.9).set_delay(Duration::from_secs(1))).await;
    let file = f.run_file();
    let args = [&classify_args(&file)[..], &["--send-to-provider"]].concat();
    // Once for a new file and once for a continued one.
    for (extra, total) in [(&[][..], 6), (&["--fast-chat-max", "6"], 7)] {
        let before = f.requests().await.len();
        let args = [&args[..], extra].concat();
        let mut first = f
            .command(&args)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        while f.requests().await.len() == before {
            assert!(first.try_wait().unwrap().is_none(), "ended early");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let second = f.run(&args);
        assert!(first.wait().unwrap().success());
        assert!(
            !second.ok && second.out.contains("another run"),
            "{}",
            second.out
        );
        assert_eq!(f.requests().await.len(), total);
    }
}

/// [`Fixture::run`] searches the output for the key.
#[tokio::test(flavor = "multi_thread")]
async fn broken_settings_are_reported_without_their_values() {
    let f = fixture(speak(0.9)).await;
    for (name, from, to, reported) in [
        (
            "settings.ron",
            "timeout: 5",
            "timeout: \"sk-very-secret\"",
            "settings.ron, line 6",
        ),
        (
            "settings.ron",
            "model: \"chat\"",
            "model: \"chat\", base_url: Some(\"http://u:sk-very-secret@\")",
            "invalid setting",
        ),
        (
            "config.toml",
            "[twitch]",
            "ai = \"sk-very-secret\"\n[twitch]",
            "config.toml, line 2",
        ),
    ] {
        let original = std::fs::read_to_string(f.data.path().join(name)).unwrap();
        let broken = original
            .replacen(from, to, 1)
            .replace("[ai.keys]", "[other]");
        write(f.data.path(), name, &broken);
        let ran = f.classify(&f.run_file(), &[]);
        assert!(!ran.ok && ran.out.contains(reported), "{}", ran.out);
        // A newer bot's file gives a warning instead of an error.
        let newer = broken.replace("schema_version: 13", "schema_version: 99");
        write(f.data.path(), name, &newer);
        assert!(!f.classify(&f.run_file(), &[]).ok);
        write(f.data.path(), name, &original);
    }
}

/// Old chat must not end up in a file, and a report needs no data dir.
#[tokio::test(flavor = "multi_thread")]
async fn review_needs_a_terminal_and_report_only_the_run_file() {
    let f = fixture(speak(0.9)).await;
    let before = snapshot(f.data.path());
    let file = f.run_file();
    assert!(f.classify(&file, &["--send-to-provider"]).ok);
    let stored = std::fs::read(&file).unwrap();
    let run = file.to_str().unwrap();
    let refused = f.run(&["review", run]);
    assert!(!refused.ok && refused.out.contains("only runs on a terminal"));
    let full = f.run(&["report", run]);
    assert!(
        full.ok && full.out.contains("Not judged, cooldown: 2"),
        "{}",
        full.out
    );
    let output = Command::new(env!("CARGO_BIN_EXE_aurora-replay"))
        .args(["report", run, "--target", "80"])
        .output()
        .unwrap();
    let alone = String::from_utf8(output.stdout).unwrap();
    assert!(output.status.success() && alone.contains("Custom (80% right)"));
    assert!(alone.contains("no --data-dir"), "{alone}");
    assert_eq!(f.requests().await.len(), 6);
    assert_eq!(std::fs::read(&file).unwrap(), stored);
    assert_eq!(snapshot(f.data.path()), before);
}
