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
use std::time::SystemTime;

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

fn speak(probability: f64) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "answers": {"participation": {
            "type": "choice", "choice": "speak", "probabilities": {"speak": probability}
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

    fn run(&self, args: &[&str]) -> Ran {
        let output = Command::new(env!("CARGO_BIN_EXE_aurora-replay"))
            .args(args)
            .args(["--data-dir", self.data.path().to_str().unwrap()])
            .output()
            .unwrap();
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
        let mut args = vec!["classify", "--from", "2026-12-01", "--to", "2026-12-02"];
        args.extend(["--profile", "judge", "--out", out.to_str().unwrap()]);
        args.extend(extra);
        self.run(&args)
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
        "2026-12-03",
        "--profile",
        "judge",
        "--profile",
        "other",
    ]);
    assert!(estimate.ok, "{}", estimate.out);
    for expected in [
        "judge (decider): 6 requests",
        "other (decider-2): 6 requests",
        "1 left out because chat was too fast",
        "2026-12-01: 1 lines not readable",
        "2026-12-03: no Transcript",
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

    // Cooldown: 13:00:21 after the first one, 14:01:01 after her own line.
    let strict = f.simulate(&[]);
    assert!(
        strict.out.contains("4 messages, 4 requests"),
        "{}",
        strict.out
    );
    assert!(strict.out.contains("Not judged, cooldown: 2"));
    assert!(strict.out.contains("2026-12-01: 2 messages"));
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
    for (name, from, to, reason) in [
        (
            "memories/transcripts/2026-12-02.md",
            "fünf",
            "5",
            "the Transcript of 2026-12-02",
        ),
        ("memories/SOUL.md", "mag", "hasst", "SOUL"),
        (
            "memories/scratch/aurora-watchlist.md",
            "Achte",
            "Schau",
            "the Watchlist",
        ),
        (
            "settings.ron",
            "\"decider\"",
            "\"neu\"",
            "the profile \"judge\"",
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
        // A stored answer belongs to the stored profile, whatever it is now.
        assert_eq!(simulate.ok, name == "settings.ron", "{}", simulate.out);
        write(f.data.path(), name, &original);
    }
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
