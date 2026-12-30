//! The proactive task on a running bot. The Decision model is wiremock.

use super::common;
use twitch_1337_core as twitch_1337;

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::irc_line::{privmsg_with, reply_privmsg_with_parent_id};
use common::{TestBot, TestBotBuilder};
use jiff::SignedDuration;
use serde_json::{Value, json};
use tokio::sync::broadcast;
use twitch_1337::ai::proactive::{
    Block, Evaluation, Mode, Outcome, RunState, Selected, Snapshot, Status,
};
use twitch_1337::lifecycle::Lifecycle;
use twitch_1337::settings::{Actor, SettingsOverrides, ai::ProfileKind, provider::AiProvider};
use twitch_1337::twitch::handlers::{Inbound, proactive::run_proactive};
use twitch_1337::twitch::mouth::{Agent, SpokenMessage};
use twitch_1337::util::clock::Clock as _;
use twitch_irc::message::IRCMessage;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

pub fn answer(choice: &str, probability: f64, message: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "model": "decider",
        "answers": {
            "participation": {
                "type": "choice", "choice": choice, "probabilities": {choice: probability}
            },
            "message": {"type": "choice", "choice": message}
        },
        "usage": {"input_tokens": 900, "cost": 0.0001}
    }))
}

pub struct Fixture {
    pub bot: TestBot,
    provider: MockServer,
}

/// A bot that observes, with a Mouth for Aurora. `configure` runs last.
async fn spawn(
    response: impl wiremock::Respond + 'static,
    configure: impl FnOnce(&mut SettingsOverrides) + 'static,
) -> Fixture {
    let builder =
        TestBotBuilder::new().with_fake_mouth(Agent::Aurora, "aurora_bot", "42", "sent-1");
    spawn_with(builder, response, configure).await
}

pub async fn spawn_with(
    builder: TestBotBuilder,
    response: impl wiremock::Respond + 'static,
    configure: impl FnOnce(&mut SettingsOverrides) + 'static,
) -> Fixture {
    let provider = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/decisions"))
        .respond_with(response)
        .mount(&provider)
        .await;
    let base_url = format!("{}/v1", provider.uri());
    let mut bot = builder
        .with_ai()
        .with_settings(move |o| {
            o.ai.profiles
                .as_mut()
                .unwrap()
                .push(twitch_1337::settings::ai::AiProfile {
                    name: "dec".into(),
                    key: Some("test".into()),
                    provider: AiProvider::OpenRouter,
                    base_url: Some(base_url),
                    model: "decider".into(),
                    kind: ProfileKind::Decision,
                    ..Default::default()
                });
            o.ai.proactive.mode = Some(Mode::Observe);
            o.ai.proactive.profile = Some("dec".into());
            configure(o);
        })
        .spawn()
        .await;
    // Startup lines go out before anything a test does.
    while tokio::time::timeout(Duration::from_millis(50), bot.transport.capture.recv())
        .await
        .is_ok()
    {}
    let fixture = Fixture { bot, provider };
    // Chat at the start time itself counts as from before the start, and the task
    // reads that time only after it has loaded its file.
    fixture.status("the started task", |_| true).await;
    fixture.bot.clock.advance(SignedDuration::from_secs(1));
    fixture
}

impl Fixture {
    /// Poll the dashboard state until `check` finds what it waits for.
    #[track_caller]
    pub fn until<T>(
        &self,
        what: &'static str,
        check: impl Fn(&Snapshot) -> Option<T>,
    ) -> impl Future<Output = T> {
        let handle = Arc::clone(&self.bot.proactive);
        async move {
            let deadline = tokio::time::Instant::now() + common::GENEROUS_WAIT;
            loop {
                let snapshot = handle.snapshot();
                if let Some(found) = check(&snapshot) {
                    return found;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "never saw {what}: {snapshot:?}"
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    }

    pub async fn status(&self, what: &'static str, check: impl Fn(&Status) -> bool) {
        self.until(what, |s| s.status.filter(&check).map(drop))
            .await;
    }

    /// The `n`th evaluation, once there is one.
    pub async fn evaluation(&self, n: usize) -> Evaluation {
        self.until("an evaluation", |s| {
            (s.evaluations.len() >= n).then(|| s.evaluations[0].clone())
        })
        .await
    }

    pub async fn line(&self, user: &str, text: &str) {
        let line = privmsg_with(
            &self.bot.channel,
            user,
            text,
            &[
                ("id", &format!("id-{}", text.replace(' ', "-"))),
                ("user-id", &user_id(user)),
                (
                    "tmi-sent-ts",
                    &self.bot.clock.now_utc().as_millisecond().to_string(),
                ),
            ],
        );
        self.raw(line).await;
    }

    pub async fn raw(&self, line: String) {
        self.bot.transport.inject.send(line).await.unwrap();
    }

    /// Send `text` as a candidate and end the interval.
    pub async fn judge(&self, user: &str, text: &str) {
        self.line(user, text).await;
        self.status("a waiting candidate", |s| s.waiting > 0).await;
        self.bot.clock.advance(SignedDuration::from_secs(10));
    }

    /// Go past the pause after a 429, to the next interval.
    async fn wait_out_pause(&self) {
        let end = self
            .until("a pause", |s| s.status.and_then(|s| s.limited_until))
            .await;
        let left = end.duration_since(self.bot.clock.now_utc());
        self.bot.clock.advance(left);
        self.status("the end of the pause", |s| s.limited_until.is_none())
            .await;
    }

    pub async fn requests(&self) -> Vec<Value> {
        let requests = self.provider.received_requests().await.unwrap();
        requests
            .iter()
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect()
    }

    /// Wait until the provider has request `n`, which a slow answer keeps open.
    async fn request_open(&self, n: usize) {
        let deadline = tokio::time::Instant::now() + common::GENEROUS_WAIT;
        while self.requests().await.len() < n {
            assert!(tokio::time::Instant::now() < deadline, "no request {n}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    pub async fn apply(&self, edit: impl FnOnce(&mut SettingsOverrides)) {
        let mut patch = SettingsOverrides::default();
        edit(&mut patch);
        let actor = Actor {
            user_id: "1".into(),
            user_login: "mod".into(),
        };
        self.bot.settings_store.apply(patch, actor).await.unwrap();
    }
}

pub fn user_id(user: &str) -> String {
    user.bytes().map(|b| b.to_string()).collect()
}

/// Every file below `dir` except the Transcript, which records chat anyway.
fn files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else if !path.ends_with("transcripts/today.md") {
                found.insert(path.display().to_string(), std::fs::read(&path).unwrap());
            }
        }
    }
    found
}

fn slow() -> ResponseTemplate {
    answer("speak", 0.9, "m1").set_delay(Duration::from_secs(600))
}

/// From chat over the request to the simulated limits: Observe reads and asks,
/// and does nothing else.
#[tokio::test]
async fn a_full_observe_run_only_asks_the_decision_model() {
    let mut f = spawn(answer("speak", 0.93, "m2"), |_| {}).await;
    let before = files(f.bot.data_dir.path());

    f.line("alice", "!gibtsnicht").await;
    f.line("supibot", "ich bin ein bot").await;
    f.line("aurora_bot", "das war ich selbst").await;
    f.raw(privmsg_with("other", "eve", "falscher channel", &[]))
        .await;
    f.line("bob", "wer kocht heute").await;
    f.line("alice", "aurora bestimmt nicht").await;
    f.status("two candidates", |s| s.waiting == 2).await;
    f.bot.clock.advance(SignedDuration::from_secs(10));

    let first = f.evaluation(1).await;
    assert_eq!(first.outcome, Outcome::WouldSpeak);
    assert_eq!(first.candidates, 2);
    let Selected::Line(line) = &first.selected else {
        panic!("nothing selected: {first:?}");
    };
    assert_eq!(line.text, "aurora bestimmt nicht");

    let state = &f.requests().await[0]["state"][0];
    let soul = f.bot.read_memory_file("SOUL.md").await;
    assert!(soul.ends_with(state["soul"].as_str().unwrap()));
    let candidates = state["candidates"].as_str().unwrap();
    assert_eq!(candidates.lines().count(), 2, "{candidates}");
    let context = state["context"].as_str().unwrap();
    assert!(context.contains("!gibtsnicht") && context.contains("ein bot"));
    assert!(!context.contains("selbst") && !context.contains("falscher"));

    // The simulated message started the simulated cooldown, not the real one.
    for n in 2..=3 {
        f.judge("bob", &format!("runde {n}")).await;
        let next = f.evaluation(n).await;
        assert_eq!(next.outcome, Outcome::Suppressed(Block::Cooldown));
    }
    let snapshot = f.bot.proactive.snapshot();
    let status = snapshot.status.unwrap();
    assert_eq!(status.simulated.messages, Some(9));
    assert_eq!((status.real.messages, status.real.turns), (Some(10), 15));
    assert!(status.real.cooldown.is_zero());
    assert_eq!(status.real.decisions, 57);
    assert_eq!(snapshot.billing.priced, 3);

    f.bot.expect_silent(Duration::from_millis(200)).await;
    assert!(f.bot.llm.tool_calls().is_empty() && f.bot.llm.chat_calls().is_empty());
    assert_eq!(files(f.bot.data_dir.path()), before);
    let history = f.bot.primary_history_snapshot().await;
    assert!(history.iter().all(|entry| entry.agent.is_none()));
    f.bot.shutdown().await;
}

/// Any supplied line counts, also context, and new connections count as a gap.
#[tokio::test]
async fn moderation_stops_a_request_and_removes_text_from_the_list() {
    let channel = TestBotBuilder::new().spawn().await.channel.clone();
    let bob = user_id("bob");
    let ban = |tags: &str| {
        format!(
            "@{tags}room-id=1;target-user-id={bob};tmi-sent-ts=1 :tmi.twitch.tv CLEARCHAT #{channel} :bob"
        )
    };
    let cases = [
        format!(
            "@login=bob;target-msg-id=id-!kontext;tmi-sent-ts=1 :tmi.twitch.tv CLEARMSG #{channel} :!kontext"
        ),
        ban(""),
        ban("ban-duration=60;"),
        format!("@room-id=1;tmi-sent-ts=1 :tmi.twitch.tv CLEARCHAT #{channel}"),
        format!(":bot!bot@bot.tmi.twitch.tv JOIN #{channel}"),
        ":tmi.twitch.tv RECONNECT".to_owned(),
    ];
    for event in cases {
        let f = spawn(slow(), |_| {}).await;
        f.line("bob", "!kontext").await;
        f.judge("alice", "frage").await;
        f.request_open(1).await;
        f.raw(event.clone()).await;
        let stopped = f.evaluation(1).await;
        assert_eq!(
            stopped.outcome,
            Outcome::Suppressed(Block::Moderated),
            "{event}"
        );
        // The attempt stays counted.
        f.status("the charged attempt", |s| s.real.decisions == 59)
            .await;
        f.bot.shutdown().await;
    }

    let f = spawn(answer("ignore", 0.9, "m1"), |_| {}).await;
    // Her answer is reported after the chat with it was cleared.
    let sent = f.bot.clock.now_utc();
    f.bot.clock.advance(SignedDuration::from_secs(1));
    f.line("bob", "davor").await;
    f.status("a waiting candidate", |s| s.waiting == 1).await;
    f.raw(format!(
        "@room-id=1;tmi-sent-ts=1 :tmi.twitch.tv CLEARCHAT #{channel}"
    ))
    .await;
    f.status("the cleared chat", |s| s.waiting == 0).await;
    f.bot.clock.advance(SignedDuration::from_secs(1));
    let spoken = SpokenMessage {
        message_id: None,
        login: "aurora_bot".into(),
    };
    let proactive = &f.bot.proactive;
    proactive.agent_spoke(Agent::Aurora, &spoken, "Aurora", "zu spät", sent);
    f.judge("bob", "böse").await;
    f.evaluation(1).await;
    assert!(!f.requests().await[0].to_string().contains("zu spät"));
    f.apply(|o| o.ai.proactive.mode = Some(Mode::Disabled))
        .await;
    f.status("Disabled", |s| s.state == RunState::Disabled)
        .await;
    f.raw(ban("")).await;
    f.until("the text to go", |s| {
        matches!(s.evaluations[0].selected, Selected::Removed).then_some(())
    })
    .await;
    assert_eq!(f.evaluation(1).await.candidates, 1);
    f.bot.shutdown().await;
}

#[tokio::test]
async fn explicit_aurora_suspension_and_mode_stop_a_request_but_grok_does_not() {
    let mut f = spawn(slow(), |_| {}).await;
    f.bot.llm.push_tool_message("grok sagt was");
    f.judge("bob", "eins").await;
    f.request_open(1).await;
    f.line("carol", "@grok hallo").await;
    f.bot.expect_reply(common::GENEROUS_WAIT).await;
    assert!(f.bot.proactive.snapshot().evaluations.is_empty());

    // A Follow-up. The Turn waits for the model while the state is checked.
    f.bot
        .llm
        .push_delayed_tool_message(Duration::from_millis(500), "aurora sagt was");
    f.raw(reply_privmsg_with_parent_id(
        &f.bot.channel,
        "dave",
        "@aurora_bot na du",
        "aurora_bot",
        "42",
        "moin",
    ))
    .await;
    let stopped = f.evaluation(1).await;
    assert_eq!(stopped.outcome, Outcome::Suppressed(Block::ExplicitTurn));
    f.status("the pause", |s| s.paused).await;
    f.judge("bob", "zwei").await;
    f.status("the end of the pause", |s| !s.paused).await;
    // Her answer starts both cooldowns. What came during the pause waits.
    f.status("the cooldowns", |s| {
        s.real.cooldown.is_positive() && s.simulated.cooldown.is_positive()
    })
    .await;
    assert_eq!(f.requests().await.len(), 1);
    f.bot.clock.advance(SignedDuration::from_secs(10));
    f.request_open(2).await;
    let state = f.requests().await[1]["state"][0].clone();
    let context = state["context"].to_string();
    assert!(context.contains("Aurora herself") && context.contains("another bot"));
    // Aurora answers the Follow-up already, so it is only context.
    assert!(context.contains("na du"), "{state}");
    assert!(!state["candidates"].to_string().contains("na du"));

    f.bot.send_as_mod("mod", "!suspend ai 60").await;
    let stopped = f.evaluation(2).await;
    assert_eq!(stopped.outcome, Outcome::Suppressed(Block::Suspended));
    f.status("the suspension", |s| s.state == RunState::Suspended)
        .await;
    f.line("bob", "während der pause").await;
    f.bot.send_as_mod("mod", "!unsuspend ai").await;
    f.status("the resume", |s| {
        s.state == RunState::Observing && s.waiting == 0
    })
    .await;

    // One that runs out sends no signal.
    let suspension = &f.bot.services.suspension;
    suspension.suspend("ai", Duration::from_millis(100)).await;
    f.status("the short suspension", |s| s.state == RunState::Suspended)
        .await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    f.bot.clock.advance(SignedDuration::from_secs(10));
    f.status("its end", |s| s.state == RunState::Observing)
        .await;

    f.judge("bob", "drei").await;
    f.request_open(3).await;
    assert!(!f.requests().await[2].to_string().contains("während"));
    f.apply(|o| o.ai.proactive.mode = Some(Mode::Disabled))
        .await;
    let stopped = f.evaluation(3).await;
    assert_eq!(stopped.outcome, Outcome::Suppressed(Block::ModeChanged));
    f.bot.shutdown().await;
}

/// The page shows a price for the current model only, and a profile that stops
/// working stops the request.
#[tokio::test]
async fn profile_changes_reset_the_price_or_stop_observing() {
    let response = answer("ignore", 0.9, "m1").set_delay(Duration::from_millis(500));
    let f = spawn(response, |_| {}).await;
    let change = async |edit: fn(&mut twitch_1337::settings::ai::AiProfile)| {
        let mut profiles = f.bot.services.settings.load().ai.profiles.clone();
        edit(&mut profiles[1]);
        f.apply(|o| o.ai.profiles = Some(profiles)).await;
    };
    f.judge("bob", "eins").await;
    f.evaluation(1).await;
    assert_eq!(f.bot.proactive.snapshot().billing.priced, 1);
    change(|p| p.model = "teurer".into()).await;
    f.until("the reset", |s| (s.billing.priced == 0).then_some(()))
        .await;

    // This answer still comes from the old model.
    f.judge("bob", "zwei").await;
    f.request_open(2).await;
    change(|p| p.model = "noch teurer".into()).await;
    assert_eq!(f.evaluation(2).await.outcome, Outcome::Silent);
    assert_eq!(f.bot.proactive.snapshot().billing.priced, 0);

    f.judge("bob", "drei").await;
    f.request_open(3).await;
    change(|p| p.key = Some("fehlt".into())).await;
    let stopped = f.evaluation(3).await;
    assert_eq!(stopped.outcome, Outcome::Suppressed(Block::ModeChanged));
    f.status("no profile", |s| s.state == RunState::NoProfile)
        .await;
    f.bot.shutdown().await;
}

/// Off by default, and off whenever something is missing.
#[tokio::test]
async fn nothing_is_asked_without_a_running_mode_and_a_usable_profile() {
    type Configure = fn(&mut SettingsOverrides);
    let cases: [(Configure, RunState); 2] = [
        (|o| o.ai.proactive = Default::default(), RunState::Disabled),
        (
            |o| o.ai.profiles.as_mut().unwrap()[1].key = Some("fehlt".into()),
            RunState::NoProfile,
        ),
    ];
    for (configure, state) in cases {
        let f = spawn(answer("speak", 0.9, "m1"), configure).await;
        f.status("the state", |s| s.state == state).await;
        f.line("bob", "hallo").await;
        // The bot has read the line once it is in the history.
        while f.bot.primary_history_len().await == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        f.bot.clock.advance(SignedDuration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(f.requests().await.is_empty(), "{state:?}");
        f.bot.shutdown().await;
    }
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A provider can quote the request in its error, and that is chat.
#[tokio::test]
async fn failed_requests_are_silent_and_leave_no_chat_in_the_log() {
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_env_filter("twitch_1337_core::twitch::handlers::proactive=trace,llm=trace,info")
        .with_writer(move || writer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let quoting = json!({"error": {"message": "bad input: geheimnis"}});
    let odd = json!({"answers": {"participation": {"type": "choice", "choice": "geheimnis"}}});
    for (response, outcome) in [
        (
            ResponseTemplate::new(400).set_body_json(&quoting),
            Outcome::Failed,
        ),
        (
            ResponseTemplate::new(200).set_body_string("geheimnis"),
            Outcome::Failed,
        ),
        (
            ResponseTemplate::new(200).set_body_json(&odd),
            Outcome::Unusable,
        ),
    ] {
        let f = spawn(response, |_| {}).await;
        f.judge("bob", "geheimnis").await;
        assert_eq!(f.evaluation(1).await.outcome, outcome);
        f.bot.shutdown().await;
    }

    let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert!(log.contains("Decision request refused"), "{log}");
    assert!(log.contains("Decision answer unusable"), "{log}");
    assert!(!log.contains("geheimnis"), "{log}");
}

fn limit(source: &str, wait: &str) -> ResponseTemplate {
    ResponseTemplate::new(429)
        .insert_header("Retry-After", wait)
        .set_body_json(json!({"error": {"code": 429, "metadata": {"limit_source": source}}}))
}

/// Answers with one response after the other.
fn in_turn(responses: Vec<ResponseTemplate>) -> impl wiremock::Respond + 'static {
    let next = std::sync::atomic::AtomicUsize::new(0);
    move |_: &wiremock::Request| {
        responses[next.fetch_add(1, std::sync::atomic::Ordering::SeqCst)].clone()
    }
}

fn decision_log() -> (Log, tracing::subscriber::DefaultGuard) {
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_env_filter("twitch_1337_core::twitch::handlers::proactive=info")
        .with_writer(move || writer.clone())
        .finish();
    (log, tracing::subscriber::set_default(subscriber))
}

impl Log {
    fn decisions(&self) -> Vec<String> {
        let log = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
        log.lines()
            .filter(|line| line.contains("Decision request"))
            .map(str::to_owned)
            .collect()
    }
}

/// During the pause nothing is asked or counted. Afterwards only recent chat is
/// judged.
#[tokio::test]
async fn a_429_pauses_requests() {
    let limited = |wait: &str| limit("openrouter_new_account", wait);
    let secs = SignedDuration::from_secs;
    for (name, mode, response, pause) in [
        ("provider's wait", Mode::Observe, limited("120"), 120),
        ("in Active", Mode::Active, limited("120"), 120),
        ("no wait", Mode::Observe, ResponseTemplate::new(429), 60),
        ("odd wait", Mode::Observe, limited("9000000"), 3600),
    ] {
        let responses = in_turn(vec![response, answer("ignore", 0.9, "m1")]);
        let f = spawn(responses, move |o| {
            o.ai.proactive.mode = Some(mode);
            // "alt" and "neu" are only judged if they count as two windows.
            o.ai.proactive.fast_chat_max = Some(1);
        })
        .await;
        f.judge("bob", "eins").await;
        f.evaluation(1).await;
        let end = f.bot.clock.now_utc() + secs(pause);
        f.status(name, |s| s.limited_until == Some(end)).await;

        // Any other setting leaves the pause alone.
        f.apply(|o| o.ai.proactive.min_speak = Some(33)).await;
        f.judge("bob", "alt").await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        f.bot.clock.advance(secs(pause - 11));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(f.requests().await.len(), 1, "{name}");
        let snapshot = f.bot.proactive.snapshot();
        assert_eq!(snapshot.billing.requests, 1, "{name}");
        assert_eq!(snapshot.status.unwrap().real.decisions, 59, "{name}");

        // The pause of 60 s ends before "alt" is too old.
        let recent = usize::from(pause == 60);
        f.status("only recent chat", |s| s.waiting == recent).await;
        f.line("bob", "neu").await;
        f.status("the new line", |s| s.waiting == recent + 1).await;
        f.bot.clock.advance(secs(10));
        assert_eq!(f.evaluation(2).await.candidates, 1, "{name}");
        let candidates = f.requests().await[1]["state"][0]["candidates"].to_string();
        assert!(candidates.contains("neu"), "{name}: {candidates}");
        f.bot.shutdown().await;
    }

    // Neither of these pauses, so the next interval asks again.
    let unavailable = ResponseTemplate::new(503).insert_header("Retry-After", "120");
    for response in [limited("0"), unavailable] {
        let f = spawn(response, |_| {}).await;
        for n in 1..=2 {
            f.judge("bob", "frage").await;
            f.evaluation(n).await;
        }
        f.bot.shutdown().await;
    }
}

/// A profile starts without the failures and the pause of the one before, and
/// time in which nothing is asked is no outage.
#[tokio::test]
async fn an_outage_ends_with_its_profile_and_when_observing_stops() {
    let (log, _guard) = decision_log();
    let same = || limit("openrouter_new_account", "50");
    let f = spawn(
        in_turn(vec![
            same(),
            same(),
            same(),
            same(),
            answer("ignore", 0.9, "m1"),
        ]),
        |_| {},
    )
    .await;
    f.judge("bob", "eins").await;
    f.evaluation(1).await;

    let mut profiles = f.bot.services.settings.load().ai.profiles.clone();
    profiles[1].model = "anderes".into();
    f.apply(|o| o.ai.profiles = Some(profiles)).await;
    f.until("the new profile", |s| {
        (s.billing.requests == 0).then_some(())
    })
    .await;
    f.judge("bob", "zwei").await;
    f.evaluation(2).await;
    assert_eq!(log.decisions().len(), 2, "after a new profile");

    f.apply(|o| o.ai.proactive.mode = Some(Mode::Disabled))
        .await;
    f.status("off", |s| s.state == RunState::Disabled).await;
    f.apply(|o| o.ai.proactive.mode = Some(Mode::Observe)).await;
    f.status("on", |s| s.state == RunState::Observing).await;
    f.bot.clock.advance(SignedDuration::from_secs(1));
    f.judge("bob", "drei").await;
    f.evaluation(3).await;
    assert_eq!(log.decisions().len(), 3, "after off and on");

    f.bot.send_as_mod("mod", "!suspend ai 60").await;
    f.status("the suspension", |s| s.state == RunState::Suspended)
        .await;
    f.bot.send_as_mod("mod", "!unsuspend ai").await;
    f.status("the resume", |s| s.state == RunState::Observing)
        .await;
    f.bot.clock.advance(SignedDuration::from_secs(1));
    f.judge("bob", "vier").await;
    f.evaluation(4).await;
    f.wait_out_pause().await;
    f.judge("bob", "fünf").await;
    f.evaluation(5).await;
    f.bot.shutdown().await;

    let lines = log.decisions();
    assert_eq!(lines.len(), 5, "{lines:?}");
    assert!(
        lines[4].contains("failures=1 outage_secs=60"),
        "{}",
        lines[4]
    );
}

/// Its failure would hide the same one of the new profile, and pause it.
#[tokio::test]
async fn a_late_failure_of_the_previous_profile_is_not_logged() {
    let (log, _guard) = decision_log();
    let same = limit("openrouter_new_account", "50").set_delay(Duration::from_millis(500));
    let f = spawn(same, |_| {}).await;
    f.judge("bob", "eins").await;
    f.request_open(1).await;
    let mut profiles = f.bot.services.settings.load().ai.profiles.clone();
    profiles[1].model = "anderes".into();
    f.apply(|o| o.ai.profiles = Some(profiles)).await;
    f.evaluation(1).await;
    assert_eq!(log.decisions(), Vec::<String>::new());

    f.judge("bob", "zwei").await;
    f.evaluation(2).await;
    assert_eq!(log.decisions().len(), 1);
    f.bot.shutdown().await;
}

/// A new reason is news, one that was there before is not, and the end is
/// logged once.
#[tokio::test]
async fn an_outage_is_logged_per_reason_and_when_it_ends() {
    let (log, _guard) = decision_log();
    let upstream = |name: &str| {
        ResponseTemplate::new(429)
            .set_body_json(json!({"error": {"code": 429, "metadata": {"provider_name": name}}}))
    };
    let responses = vec![
        ResponseTemplate::new(404).set_body_json(json!({"error": {"code": 404}})),
        limit("openrouter_new_account", "50"),
        limit("openrouter_new_account", "40"),
        limit("openrouter_guardrail_rate_limit", "30"),
        upstream("DeepInfra"),
        upstream("Novita"),
        limit("openrouter_new_account", "20"),
        upstream("DeepInfra"),
        limit("openrouter_new_account", "10"),
        answer("ignore", 0.9, "m1"),
        answer("ignore", 0.9, "m1"),
    ];
    let count = responses.len();
    let f = spawn(in_turn(responses), |_| {}).await;
    for n in 1..=count {
        f.judge("bob", "frage").await;
        f.evaluation(n).await;
        // All but the 404 and the two answers are a 429.
        if (2..=count - 2).contains(&n) {
            f.wait_out_pause().await;
        }
    }
    f.bot.shutdown().await;

    let lines = log.decisions();
    let expected = [
        ["ERROR", "status=404", "error_code=404"],
        ["WARN", "openrouter_new_account", "pause_secs=50"],
        ["WARN", "openrouter_guardrail_rate_limit", "pause_secs=30"],
        ["WARN", "provider_name=\"DeepInfra\"", "pause_secs=60"],
        ["INFO", "work again", "failures=9"],
    ];
    assert_eq!(lines.len(), expected.len(), "{lines:?}");
    for (line, parts) in lines.iter().zip(expected) {
        assert!(parts.iter().all(|part| line.contains(part)), "{line}");
    }
    assert!(!lines[4].contains("outage_secs=0"), "{lines:?}");
}

/// Skipped messages can include a removal. A second task with its own channel,
/// because the bot's channel never overflows in a test.
#[tokio::test]
async fn lag_stops_a_request() {
    let mut f = spawn(slow(), |_| {}).await;
    f.bot.proactive = Arc::default();
    let mut services = f.bot.services.clone();
    services.proactive = f.bot.proactive.clone();
    let echo = services.echo.clone();
    let (tx, rx) = broadcast::channel(1);
    let lifecycle = Lifecycle::new();
    let task = tokio::spawn(run_proactive(
        Arc::new(services),
        rx,
        None,
        lifecycle.clone(),
    ));
    f.status("the second task", |s| s.state == RunState::Observing)
        .await;
    f.bot.clock.advance(SignedDuration::from_secs(1));

    let chat = |text| {
        let line = privmsg_with(&f.bot.channel, "bob", text, &[]);
        let message = IRCMessage::parse(line.trim_end()).unwrap();
        Inbound::new(message.try_into().unwrap(), echo.clone())
    };
    tx.send(chat("frage")).unwrap();
    f.status("a waiting candidate", |s| s.waiting > 0).await;
    f.bot.clock.advance(SignedDuration::from_secs(10));
    f.request_open(1).await;
    // The channel holds one, and the task cannot run between these two.
    tx.send(chat("eins")).unwrap();
    tx.send(chat("zwei")).unwrap();
    let stopped = f.evaluation(1).await;
    assert_eq!(stopped.outcome, Outcome::Suppressed(Block::Moderated));

    lifecycle.request_graceful_stop();
    task.await.unwrap().unwrap();
    f.bot.shutdown().await;
}
