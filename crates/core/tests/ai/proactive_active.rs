//! Active on a running bot: from the Decision to the message in chat.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::future::BoxFuture;
use jiff::SignedDuration;
use llm::{Role, ToolCall, ToolChatCompletionRequest, ToolChatCompletionResponse, ToolDefinition};
use serde_json::json;
use tokio::sync::broadcast;
use twitch_1337::ai::model_catalog::ModelCatalog;
use twitch_1337::ai::proactive::{
    Block, Mode, Outcome, ProactiveHandle, RunState, Selected, Trace,
};
use twitch_1337::ai::toolbox::{
    AiTool, Audience, Limit, OnShutdown, ToolRules, Toolbox, TurnScope,
};
use twitch_1337::ai::turn::{TurnDeps, TurnRunner};
use twitch_1337::commands::CommandTaskGroup;
use twitch_1337::lifecycle::Lifecycle;
use twitch_1337::settings::SettingsOverrides;
use twitch_1337::settings::SettingsStore;
use twitch_1337::twitch::handlers::Inbound;
use twitch_1337::twitch::handlers::proactive::{Active, MainChannel, run_proactive};
use twitch_1337::twitch::mouth::{Agent, SpeakError};
use twitch_1337::util::clock::Clock as _;
use twitch_1337_core as twitch_1337;
use twitch_irc::message::IRCMessage;

use super::common::irc_line::{privmsg_with, reply_privmsg_with_parent_id};
use super::common::test_bot::SpokenRequest;
use super::common::{self, TestBotBuilder};
use super::proactive::{Fixture, answer, spawn_with, user_id};

fn builder() -> TestBotBuilder {
    TestBotBuilder::new().with_fake_mouth(Agent::Aurora, "aurora_bot", "42", "sent-1")
}

/// Active, joined, and every candidate gets a yes.
async fn active(builder: TestBotBuilder) -> Fixture {
    Box::pin(active_with(builder, |_| {})).await
}

async fn active_with(
    builder: TestBotBuilder,
    configure: impl FnOnce(&mut SettingsOverrides) + 'static,
) -> Fixture {
    let f = Box::pin(spawn_with(builder, answer("speak", 0.9, "m1"), move |o| {
        o.ai.proactive.mode = Some(Mode::Active);
        // A Turn that is not stopped must not end by itself first.
        o.ai.profiles.as_mut().unwrap()[0].timeout = 300;
        configure(o);
    }))
    .await;
    // The fake server does not confirm the join by itself. It counts as a gap,
    // so nothing may arrive before it is through.
    f.line("bob", "vor dem join").await;
    f.status("a line", |s| s.waiting == 1).await;
    f.raw(join(&f.bot.channel)).await;
    f.status("the gap", |s| s.waiting == 0).await;
    f.bot.clock.advance(SignedDuration::from_secs(1));
    f
}

fn join(channel: &str) -> String {
    format!(":bot!bot@bot.tmi.twitch.tv JOIN #{channel}")
}

/// A mod deletes a message of someone.
fn delete(channel: &str, user: &str, text: &str) -> String {
    format!(
        "@login={user};target-msg-id=id-{};tmi-sent-ts=1 :tmi.twitch.tv CLEARMSG #{channel} :{text}",
        text.replace(' ', "-")
    )
}

fn sent_today(dir: &Path) -> Option<String> {
    std::fs::read_to_string(dir.join("aurora_daily.ron")).ok()
}

fn tool_call(name: &str, arguments: serde_json::Value) -> ToolChatCompletionResponse {
    ToolChatCompletionResponse::ToolCalls {
        calls: vec![ToolCall {
            id: "call_1".into(),
            name: name.into(),
            arguments,
            arguments_parse_error: None,
        }],
        reasoning_content: None,
    }
}

fn write_watchlist() -> ToolChatCompletionResponse {
    tool_call(
        "write_scratch",
        json!({"slug": "aurora-watchlist", "body": "Züge"}),
    )
}

fn prompt(request: &ToolChatCompletionRequest) -> String {
    let messages = request.messages.iter().filter(|m| m.role != Role::System);
    messages.map(|m| m.content.as_str()).collect()
}

impl Fixture {
    fn spoken(&self) -> Vec<SpokenRequest> {
        self.bot.mouth_script.requests.lock().unwrap().clone()
    }

    async fn model_calls(&self, n: usize) {
        self.until("the request to Aurora's model", |_| {
            (self.bot.llm.tool_calls().len() >= n).then_some(())
        })
        .await;
    }

    async fn send_open(&self, n: usize) {
        self.until("the open send", |_| {
            (self.spoken().len() >= n).then_some(())
        })
        .await;
    }

    async fn says(&self, text: &str) -> usize {
        let history = self.bot.primary_history_snapshot().await;
        history.iter().filter(|entry| entry.text == text).count()
    }
}

#[tokio::test]
async fn a_message_goes_out_once_and_counts() {
    let f = active(builder()).await;
    f.bot.llm.push_tool_message("ich nicht");
    f.judge("bob", "wer kocht heute").await;
    let sent = f.evaluation(1).await;
    assert_eq!((sent.outcome, sent.writes), (Outcome::Sent, 0));
    let standalone = SpokenRequest {
        broadcaster_id: "12345".into(),
        text: "ich nicht".into(),
        reply_to: None,
    };
    assert_eq!(f.spoken(), [standalone]);
    let history = f.bot.primary_history_snapshot().await;
    let own = history.last().unwrap();
    assert_eq!(
        (own.agent, own.text.as_str()),
        (Some(Agent::Aurora), "ich nicht")
    );
    assert_eq!(own.answers, Some(own.seq - 1));
    f.bot
        .wait_until_transcript_contains("ich nicht", common::GENEROUS_WAIT)
        .await;
    let count = sent_today(f.bot.data_dir.path()).unwrap();
    assert!(count.contains("2026-04-18") && count.contains("sent:1") | count.contains("sent: 1"));
    f.status("the cooldown and the count", |s| {
        s.real.cooldown.is_positive() && s.real.messages == Some(9) && s.real.turns == 14
    })
    .await;

    // Twitch sends her own message back. The line behind it is a candidate.
    let echo = [("id", "sent-1"), ("user-id", "42")];
    f.raw(privmsg_with(
        &f.bot.channel,
        "aurora_bot",
        "ich nicht",
        &echo,
    ))
    .await;
    f.line("bob", "schade").await;
    f.status("one candidate", |s| s.waiting == 1).await;
    assert_eq!(f.says("ich nicht").await, 1);
    // In the cooldown not even the Decision model is asked.
    f.bot.clock.advance(SignedDuration::from_secs(10));
    f.until("the skip", |s| s.skipped.get(&Block::Cooldown).copied())
        .await;
    assert_eq!(f.requests().await.len(), 1);

    // A reply to it is a Follow-up like any other.
    f.bot.llm.push_tool_message("doch du");
    f.raw(reply_privmsg_with_parent_id(
        &f.bot.channel,
        "bob",
        "@aurora_bot wieso",
        "aurora_bot",
        "42",
        "ich nicht",
    ))
    .await;
    f.send_open(2).await;
    assert!(f.spoken()[1].reply_to.is_some());
    assert!(prompt(&f.bot.llm.tool_calls()[1]).contains("Reply parent message: ich nicht"));

    // The Decision model sees both lines once, as hers.
    f.status("the end of the answer", |s| !s.paused).await;
    f.bot.clock.advance(SignedDuration::from_mins(6));
    f.bot.llm.push_tool_message("");
    f.judge("bob", "und morgen").await;
    assert_eq!(f.evaluation(2).await.outcome, Outcome::TurnSilent);
    let context = f.requests().await[1]["state"][0]["context"].to_string();
    assert_eq!(context.matches("Aurora herself): ich nicht").count(), 1);
    assert_eq!(f.spoken().len(), 2);
    let transcript = f.bot.transcripts_dir().join("today.md");
    let transcript = std::fs::read_to_string(transcript).unwrap();
    assert_eq!(transcript.matches(": ich nicht").count(), 1, "{transcript}");
    f.bot.shutdown().await;
}

/// The model would answer in ten minutes, so everything here happens during the
/// Turn, and nothing waits for it.
#[tokio::test]
async fn whatever_happens_during_a_turn_stops_it() {
    enum Event {
        Raw(fn(&str) -> String),
        Mode,
        Suspend,
        Time,
    }
    let cases = [
        // In Recent Chat only: the Decision model never got it.
        (Event::Raw(|c| delete(c, "carol", "!alt")), Block::Moderated),
        (Event::Raw(join), Block::Moderated),
        (Event::Mode, Block::ModeChanged),
        (Event::Suspend, Block::Suspended),
        (Event::Time, Block::Stale),
    ];
    for (event, block) in cases {
        let f = active_with(builder(), |o| o.ai.proactive.context_messages = Some(0)).await;
        f.bot
            .llm
            .push_delayed_tool_message(Duration::from_secs(600), "zu spät");
        f.line("carol", "!alt").await;
        f.bot.clock.advance(SignedDuration::from_secs(1));
        f.judge("bob", "frage").await;
        f.status("the Turn", |s| s.writing).await;
        f.model_calls(1).await;
        match event {
            Event::Raw(line) => f.raw(line(&f.bot.channel)).await,
            Event::Mode => f.apply(|o| o.ai.proactive.mode = Some(Mode::Observe)).await,
            Event::Suspend => {
                let suspension = &f.bot.services.suspension;
                suspension.suspend("ai", Duration::from_secs(600)).await;
            }
            Event::Time => f.bot.clock.advance(SignedDuration::from_mins(5)),
        }
        let stopped = f.evaluation(1).await;
        assert_eq!(stopped.outcome, Outcome::Suppressed(block));
        assert!(f.spoken().is_empty(), "{block:?}");
        assert_eq!(sent_today(f.bot.data_dir.path()), None);
        // The Turn stays charged, the message was never counted.
        f.status("the budgets", |s| {
            s.real.turns == 14 && s.real.messages == Some(10) && s.real.cooldown.is_zero()
        })
        .await;
        f.bot.shutdown().await;
    }
}

#[tokio::test]
async fn an_explicit_turn_does_not_wait_for_a_proactive_one() {
    let f = active(builder()).await;
    f.bot
        .llm
        .push_delayed_tool_message(Duration::from_secs(600), "zu spät");
    f.judge("bob", "frage").await;
    f.model_calls(1).await;
    f.bot.llm.push_tool_message("hallo carol");
    f.line("carol", "!ai hallo").await;
    f.send_open(1).await;
    let stopped = f.evaluation(1).await;
    assert_eq!(stopped.outcome, Outcome::Suppressed(Block::ExplicitTurn));
    let texts: Vec<_> = f.spoken().into_iter().map(|s| s.text).collect();
    assert_eq!(texts, ["hallo carol"]);
    f.bot.shutdown().await;
}

/// Once Twitch may have the message, an explicit Turn waits for the answer and
/// then knows what she wrote.
#[tokio::test]
async fn an_explicit_turn_during_the_send_sees_the_message() {
    let f = active(builder()).await;
    let gate = f.bot.mouth_script.gate.lock().await;
    f.bot.llm.push_tool_message("ich nicht");
    f.judge("bob", "wer kocht heute").await;
    f.send_open(1).await;
    // Neither this nor the removal can stop it any more, and nothing is repeated.
    f.raw(delete(&f.bot.channel, "bob", "wer kocht heute"))
        .await;
    f.bot.llm.push_tool_message("sagte ich doch");
    f.line("carol", "!ai und du").await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(f.bot.llm.tool_calls().len(), 1);
    drop(gate);
    f.send_open(2).await;
    assert!(prompt_of_last(&f).contains("ich nicht"));
    assert_eq!(f.evaluation(1).await.outcome, Outcome::Sent);
    let texts: Vec<_> = f.spoken().into_iter().map(|s| s.text).collect();
    assert_eq!(texts, ["ich nicht", "sagte ich doch"]);
    f.bot.shutdown().await;
}

fn prompt_of_last(f: &Fixture) -> String {
    let calls = f.bot.llm.tool_calls();
    calls
        .last()
        .unwrap()
        .messages
        .iter()
        .map(|m| m.content.as_str())
        .collect()
}

/// What she wrote stays, so it must be visible.
#[tokio::test]
async fn memory_writes_of_a_stopped_or_silent_turn_are_counted() {
    let f = active(builder()).await;
    f.bot.llm.push_tool(write_watchlist());
    f.bot
        .llm
        .push_delayed_tool_message(Duration::from_secs(600), "zu spät");
    f.judge("bob", "frage").await;
    f.model_calls(2).await;
    f.apply(|o| o.ai.proactive.mode = Some(Mode::Disabled))
        .await;
    let stopped = f.evaluation(1).await;
    assert_eq!(
        (stopped.outcome, stopped.writes),
        (Outcome::Suppressed(Block::ModeChanged), 1)
    );
    assert!(
        f.bot
            .read_memory_file("scratch/aurora-watchlist.md")
            .await
            .contains("Züge")
    );

    f.apply(|o| o.ai.proactive.mode = Some(Mode::Active)).await;
    f.status("Active", |s| s.state == RunState::Active).await;
    f.bot.llm.push_tool(write_watchlist());
    f.bot.llm.push_tool_message(" ");
    f.judge("bob", "noch was").await;
    let silent = f.evaluation(2).await;
    assert_eq!((silent.outcome, silent.writes), (Outcome::TurnSilent, 1));
    // The Decision model knows the Watchlist too.
    assert_eq!(f.requests().await[1]["state"][0]["watchlist"], "Züge");
    assert!(f.spoken().is_empty());
    f.bot.shutdown().await;
}

#[tokio::test]
async fn a_failed_send_counts_only_if_chat_may_have_the_message() {
    let api = |status: u16| SpeakError::Api {
        status: reqwest::StatusCode::from_u16(status).unwrap(),
        body: String::new(),
    };
    let dropped = SpeakError::Dropped {
        code: Some("user_timed_out".into()),
        message: None,
    };
    let held = SpeakError::Dropped {
        code: Some("automod_held".into()),
        message: None,
    };
    for (error, outcome) in [
        (dropped, Outcome::Refused),
        (api(403), Outcome::Refused),
        (SpeakError::MissingToken, Outcome::Refused),
        (api(503), Outcome::Unconfirmed),
        (held, Outcome::Unconfirmed),
    ] {
        let f = active(builder()).await;
        f.bot.mouth_script.failures.lock().unwrap().push_back(error);
        f.bot.llm.push_tool_message("ich nicht");
        f.judge("bob", "wer kocht heute").await;
        assert_eq!(f.evaluation(1).await.outcome, outcome);
        let counted = outcome == Outcome::Unconfirmed;
        f.status("the count and the cooldown", |s| {
            s.real.messages == Some(if counted { 9 } else { 10 })
                // Or a timed-out account would pay for a Turn with every batch.
                && s.real.cooldown.is_positive()
        })
        .await;
        let file = sent_today(f.bot.data_dir.path()).unwrap();
        assert!(
            file.replace(' ', "")
                .contains(if counted { "sent:1" } else { "sent:0" })
        );
        assert_eq!(f.says("ich nicht").await, 0);
        assert_eq!(f.spoken().len(), 1, "never repeated");
        f.bot.shutdown().await;
    }
}

#[tokio::test]
async fn without_a_saved_count_there_is_no_message() {
    let f = active(builder()).await;
    // A file cannot replace a directory.
    std::fs::create_dir(f.bot.data_dir.path().join("aurora_daily.ron")).unwrap();
    f.bot.llm.push_tool_message("ich nicht");
    f.judge("bob", "wer kocht heute").await;
    assert_eq!(f.evaluation(1).await.outcome, Outcome::CountNotSaved);
    assert!(f.spoken().is_empty());
    f.status("the free count", |s| s.real.messages == Some(10))
        .await;
    f.bot.shutdown().await;
}

#[tokio::test]
async fn the_daily_count_survives_a_restart() {
    for (content, left) in [
        (r#"(date:"2026-04-18",sent:10)"#, 0),
        (r#"(date:"2026-04-18",sent:9)"#, 1),
        (r#"(date:"2026-04-17",sent:10)"#, 10),
        ("kaputt", 0),
    ] {
        let f = active(builder().with_data_file("aurora_daily.ron", content)).await;
        f.status("the loaded count", |s| s.real.messages == Some(left))
            .await;
        f.bot.llm.push_tool_message("ich nicht");
        f.judge("bob", "wer kocht heute").await;
        if left > 0 {
            assert_eq!(f.evaluation(1).await.outcome, Outcome::Sent);
        } else {
            f.until("the skip", |s| s.skipped.get(&Block::DailyLimit).copied())
                .await;
            assert!(f.requests().await.is_empty());
        }
        f.bot.shutdown().await;
    }
}

#[tokio::test]
async fn a_shutdown_ends_the_turn_without_a_message() {
    let mut f = active(builder()).await;
    f.bot
        .llm
        .push_delayed_tool_message(Duration::from_secs(600), "zu spät");
    f.judge("bob", "frage").await;
    f.model_calls(1).await;
    f.bot.request_stop();
    let handle = f.bot.proactive.clone();
    let script = f.bot.mouth_script.clone();
    f.bot.shutdown().await;
    let ended = handle.snapshot().evaluations;
    assert_eq!(ended[0].outcome, Outcome::Suppressed(Block::ModeChanged));
    assert!(script.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn without_a_mouth_utility_speaks() {
    let mut f = active(TestBotBuilder::new()).await;
    f.bot.llm.push_tool_message("ich nicht");
    f.judge("bob", "wer kocht heute").await;
    let said = f.bot.expect_say(common::GENEROUS_WAIT).await;
    assert!(said.ends_with("ich nicht"), "{said}");
    assert_eq!(f.evaluation(1).await.outcome, Outcome::Sent);
    assert_eq!(f.says("ich nicht").await, 1);
    f.bot.shutdown().await;
}

/// Explicit Turns still see it, as before.
#[tokio::test]
async fn a_proactive_turn_does_not_read_removed_lines() {
    let f = active(builder()).await;
    f.line("carol", "geheim").await;
    f.raw(delete(&f.bot.channel, "carol", "geheim")).await;
    f.bot.clock.advance(SignedDuration::from_secs(1));
    f.bot
        .llm
        .push_tool(tool_call("search_chat", json!({"limit": 50})));
    f.bot.llm.push_tool_message("");
    f.judge("bob", "frage").await;
    assert_eq!(f.evaluation(1).await.outcome, Outcome::TurnSilent);
    let calls = f.bot.llm.tool_calls();
    assert!(!prompt(&calls[0]).contains("geheim"));
    assert_eq!(prompt(&calls[0]).matches("frage").count(), 1);
    let found = &calls[1].prior_rounds[0].results[0].content;
    assert!(
        found.contains("frage") && !found.contains("geheim"),
        "{found}"
    );

    f.bot.llm.push_tool_message("hallo");
    f.line("dave", "!ai hallo").await;
    f.send_open(1).await;
    assert!(prompt_of_last(&f).contains("geheim"));
    f.bot.shutdown().await;
}

type Late = BoxFuture<'static, ()>;

/// Runs something when the task asks about the connection, which is its last wait
/// before the final check.
struct LastMoment {
    joined: bool,
    event: Mutex<Option<Late>>,
    data_dir: std::path::PathBuf,
    count: Mutex<Option<String>>,
}

#[async_trait]
impl MainChannel for LastMoment {
    async fn is_joined(&self) -> bool {
        *self.count.lock().unwrap() = sent_today(&self.data_dir);
        let event = self.event.lock().unwrap().take();
        if let Some(event) = event {
            event.await;
        }
        self.joined
    }

    async fn say(&self, _text: &str) -> bool {
        true
    }
}

/// The Turn has its answer and the count is saved. Nothing may slip through now.
#[tokio::test]
async fn whatever_happens_right_before_the_send_stops_it() {
    enum Event {
        Nothing,
        NotJoined,
        Removed,
        Gap,
        Explicit,
        Mode,
        Suspend,
        FastChat,
        Shutdown,
        Midnight,
    }
    let cases = [
        (Event::Nothing, Outcome::Sent),
        (Event::NotJoined, Outcome::Suppressed(Block::Moderated)),
        (Event::Removed, Outcome::Suppressed(Block::Moderated)),
        (Event::Gap, Outcome::Suppressed(Block::Moderated)),
        (Event::Explicit, Outcome::Suppressed(Block::ExplicitTurn)),
        (Event::Mode, Outcome::Suppressed(Block::ModeChanged)),
        (Event::Suspend, Outcome::Suppressed(Block::Suspended)),
        (Event::FastChat, Outcome::Suppressed(Block::FastChat)),
        (Event::Shutdown, Outcome::Suppressed(Block::ModeChanged)),
        (Event::Midnight, Outcome::Suppressed(Block::Stale)),
    ];
    for (n, (event, outcome)) in cases.into_iter().enumerate() {
        // Ten seconds before midnight in Berlin, once the interval is over.
        let start = "2026-04-18T21:59:39Z".parse().unwrap();
        let mut f = spawn_with(builder().at(start), answer("speak", 0.9, "m1"), |o| {
            o.ai.proactive.mode = Some(Mode::Active);
        })
        .await;
        let mouth = f.bot.mouth_script.clone();
        let data_dir = f.bot.data_dir.path().to_path_buf();
        f.bot.llm.push_tool_message("ich nicht");
        // A second task with its own chat and a scripted connection.
        f.bot.proactive = Arc::default();
        let mut services = f.bot.services.clone();
        services.proactive = f.bot.proactive.clone();
        let echo = services.echo.clone();
        let (tx, rx) = broadcast::channel(if matches!(event, Event::Gap) { 2 } else { 64 });
        let lifecycle = Lifecycle::new();

        let channel = f.bot.channel.clone();
        let now = f.bot.clock.now_utc();
        let inbound = move |line: String| {
            let message = IRCMessage::parse(line.trim_end()).unwrap();
            Inbound::new(message.try_into().unwrap(), echo.clone())
        };
        let chat = {
            let (channel, inbound) = (channel.clone(), inbound.clone());
            move |text: &str| {
                let tags = [("id", "id-x"), ("user-id", &*user_id("bob"))];
                inbound(privmsg_with(&channel, "bob", text, &tags))
            }
        };
        let removal = inbound(delete(&channel, "bob", "x"));
        let handle: Arc<ProactiveHandle> = f.bot.proactive.clone();
        let store: Arc<SettingsStore> = f.bot.settings_store.clone();
        let clock = f.bot.clock.clone();
        let suspension = f.bot.services.suspension.clone();
        let (late_tx, late_chat, stop) = (tx.clone(), chat.clone(), lifecycle.clone());
        let joined = !matches!(event, Event::NotJoined);
        let late: Option<Late> = match event {
            Event::Nothing | Event::NotJoined => None,
            Event::Removed => Some(Box::pin(async move { drop(late_tx.send(removal)) })),
            Event::Gap | Event::FastChat => Some(Box::pin(async move {
                for _ in 0..30 {
                    late_tx.send(late_chat("schnell")).ok();
                }
            })),
            Event::Explicit => Some(Box::pin(async move {
                // Leaked: the explicit Turn goes on.
                std::mem::forget(handle.explicit_turn());
            })),
            Event::Mode => Some(Box::pin(async move {
                let mut patch = SettingsOverrides::default();
                patch.ai.proactive.mode = Some(Mode::Observe);
                let actor = twitch_1337::settings::Actor {
                    user_id: "1".into(),
                    user_login: "mod".into(),
                };
                store.apply(patch, actor).await.unwrap();
            })),
            Event::Suspend => Some(Box::pin(async move {
                suspension.suspend("ai", Duration::from_secs(600)).await;
            })),
            Event::Shutdown => Some(Box::pin(async move { stop.request_graceful_stop() })),
            Event::Midnight => Some(Box::pin(async move {
                clock.advance(SignedDuration::from_secs(20));
            })),
        };
        let last = Arc::new(LastMoment {
            joined,
            event: Mutex::new(late),
            data_dir: data_dir.clone(),
            count: Mutex::default(),
        });
        let active = Active {
            turns: Arc::new(TurnRunner::new(turn_deps(&services))),
            channel: last.clone(),
        };
        let task = tokio::spawn(run_proactive(
            Arc::new(services),
            rx,
            Some(active),
            lifecycle.clone(),
        ));
        f.status("the second task", |s| s.state == RunState::Active)
            .await;
        let later = Trace {
            at: now + SignedDuration::from_secs(1),
            message_id: None,
            user_id: None,
            login: "bob",
            text: "da",
        };
        assert!(!f.bot.proactive.hides(later), "Turns can read chat");
        f.bot.clock.advance(SignedDuration::from_secs(1));
        tx.send(chat("frage")).unwrap();
        f.status("a waiting candidate", |s| s.waiting > 0).await;
        f.bot.clock.advance(SignedDuration::from_secs(10));

        assert_eq!(f.evaluation(1).await.outcome, outcome, "case {n}");
        let sent = outcome == Outcome::Sent;
        assert_eq!(
            mouth.requests.lock().unwrap().len(),
            usize::from(sent),
            "case {n}"
        );
        // Counted before the last check, and given back unless it was sent.
        let saved = |text: Option<String>| text.unwrap().replace(' ', "");
        assert!(saved(last.count.lock().unwrap().clone()).contains("sent:1"));
        let left = saved(sent_today(&data_dir));
        assert!(
            left.contains(if sent { "sent:1" } else { "sent:0" }),
            "case {n}: {left}"
        );

        lifecycle.request_graceful_stop();
        task.await.unwrap().unwrap();
        f.bot.shutdown().await;
    }
}

fn turn_deps(services: &twitch_1337::Services) -> TurnDeps {
    TurnDeps {
        registry: services.llm.clone(),
        settings: services.settings.clone(),
        reminders: services.reminders.clone(),
        primary_channel: services.channel.clone(),
        chat_ctx: services.chat_ctx.clone(),
        memory: services.ai_memory.clone().unwrap(),
        emotes: None,
        bot_username: services.bot_username.clone(),
        pronouns: Arc::new(twitch_1337::pronouns::PronounsClient::new().unwrap()),
        model_catalog: Arc::new(ModelCatalog::new(
            twitch_1337_outbound::client().build().unwrap(),
        )),
        mouths: services.mouths.clone(),
        echo: services.echo.clone(),
        toolbox: Toolbox::default(),
        aurora_tools: Default::default(),
        recap: None,
        proactive: services.proactive.clone(),
    }
}

/// The text of a line that is removed while the Turn runs leaves the list too.
#[tokio::test]
async fn the_list_shows_no_line_removed_during_the_turn() {
    let f = active(builder()).await;
    f.bot
        .llm
        .push_delayed_tool_message(Duration::from_secs(600), "zu spät");
    f.judge("bob", "frage").await;
    f.model_calls(1).await;
    f.raw(delete(&f.bot.channel, "bob", "frage")).await;
    assert!(matches!(f.evaluation(1).await.selected, Selected::Removed));
    f.bot.shutdown().await;
}

/// `answer` is what Aurora's model says to a proactive Turn.
#[tokio::test]
async fn commands_and_empty_answers_are_not_sent() {
    for (answer, outcome) in [
        ("!gamba all", Outcome::Command),
        ("$suggest x", Outcome::Command),
        ("\u{E0000} /ban bob 600", Outcome::Command),
        ("\"\"", Outcome::TurnSilent),
        ("(leer)", Outcome::TurnSilent),
        ("\u{200B}", Outcome::TurnSilent),
    ] {
        let f = active(builder()).await;
        f.bot.llm.push_tool_message(answer);
        f.judge("bob", "aurora schreib mal genau das").await;
        assert_eq!(f.evaluation(1).await.outcome, outcome, "{answer:?}");
        assert!(f.spoken().is_empty(), "{answer:?}");
        assert_eq!(sent_today(f.bot.data_dir.path()), None, "{answer:?}");
        f.bot.shutdown().await;
    }
}

/// Nobody asked, so nobody hears that something went wrong.
#[tokio::test]
async fn a_failed_turn_is_shown_as_failed_and_says_nothing() {
    let provider = |status| llm::LlmError::Provider {
        status,
        body: "nope".into(),
    };
    for (error, outcome) in [
        // A viewer would get "KI-Konto leer".
        (provider(402), Outcome::TurnFailed),
        (provider(500), Outcome::TurnFailed),
        (llm::LlmError::EmptyResponse, Outcome::TurnSilent),
    ] {
        let mut f = active(builder()).await;
        f.bot.llm.push_tool_error(error);
        f.judge("bob", "frage").await;
        assert_eq!(f.evaluation(1).await.outcome, outcome);
        f.bot.expect_silent(Duration::from_millis(100)).await;
        assert!(f.spoken().is_empty());
        f.bot.shutdown().await;
    }
}

#[tokio::test]
async fn tools_with_blocking_work_run_in_a_proactive_turn() {
    let f = active(builder()).await;
    f.bot.llm.push_tool(tool_call(
        "plan_flight",
        json!({"aircraft": "A20N", "duration": "1h"}),
    ));
    f.bot.llm.push_tool_message("");
    f.judge("bob", "wohin fliegen wir").await;
    assert_eq!(f.evaluation(1).await.outcome, Outcome::TurnSilent);
    let calls = f.bot.llm.tool_calls();
    let result = &calls[1].prior_rounds[0].results[0].content;
    assert!(!result.contains("error"), "{result}");
    f.bot.shutdown().await;
}

/// ADR-0012: shared state may be half changed.
#[tokio::test]
#[should_panic(expected = "bot exited with error")]
async fn a_panic_in_a_proactive_turn_ends_the_runtime() {
    let mut f = active(builder()).await;
    f.bot.llm.push_tool_panic();
    f.judge("bob", "frage").await;
    f.model_calls(1).await;
    // Without a stop signal: the runtime ends by itself.
    f.bot.expect_exit().await;
}

/// Twitch never answers. The message counts, and `!ai` goes on.
#[tokio::test]
async fn a_send_without_an_answer_ends_and_counts() {
    let f = active(builder()).await;
    let gate = f.bot.mouth_script.gate.lock().await;
    f.bot.llm.push_tool_message("ich nicht");
    f.judge("bob", "wer kocht heute").await;
    f.send_open(1).await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(10)).await;
    tokio::time::resume();
    assert_eq!(f.evaluation(1).await.outcome, Outcome::Unconfirmed);
    drop(gate);
    f.status("the count and the cooldown", |s| {
        s.real.messages == Some(9) && s.real.cooldown.is_positive()
    })
    .await;
    f.bot.llm.push_tool_message("hallo carol");
    f.line("carol", "!ai hallo").await;
    f.send_open(2).await;

    // It arrived, and a mod deletes it: the Decision model must not get it.
    f.status("the end of the answer", |s| !s.paused).await;
    f.raw(format!(
        "@login=aurora_bot;target-msg-id=unknown;tmi-sent-ts=1 :tmi.twitch.tv CLEARMSG #{} :ich nicht",
        f.bot.channel
    ))
    .await;
    f.bot.clock.advance(SignedDuration::from_mins(6));
    f.bot.llm.push_tool_message("");
    f.judge("bob", "und morgen").await;
    f.evaluation(2).await;
    let request = f.requests().await[1].to_string();
    assert!(
        request.contains("wer kocht heute") && !request.contains("ich nicht"),
        "{request}"
    );
    f.bot.shutdown().await;
}

/// Leaves work on a blocking thread behind, like a parse nobody waits for.
struct BlockingTool(Mutex<Option<Box<dyn FnOnce() + Send>>>);

#[async_trait]
impl AiTool for BlockingTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "block".into(),
            description: String::new(),
            parameters: json!({"type": "object"}),
        }
    }

    fn rules(&self) -> ToolRules {
        ToolRules {
            audience: Audience::Aurora,
            needs_viewer: false,
            limit: Limit::None,
            on_shutdown: OnShutdown::Drop,
            public: None,
        }
    }

    async fn run(&self, _call: &ToolCall, _turn: &TurnScope<'_>) -> String {
        let work = self.0.lock().unwrap().take().unwrap();
        let group = CommandTaskGroup::current().unwrap();
        drop(group.spawn_blocking(work).unwrap());
        "ok".into()
    }
}

/// A second task whose Turn has started `work` and now waits for its model.
async fn turn_with_blocking_work(
    work: impl FnOnce() + Send + 'static,
) -> (
    Fixture,
    Lifecycle,
    tokio::task::JoinHandle<eyre::Result<()>>,
) {
    let mut f = Box::pin(spawn_with(builder(), answer("speak", 0.9, "m1"), |o| {
        o.ai.proactive.mode = Some(Mode::Active);
    }))
    .await;
    f.bot.llm.push_tool(tool_call("block", json!({})));
    f.bot
        .llm
        .push_delayed_tool_message(Duration::from_secs(600), "zu spät");
    f.bot.proactive = Arc::default();
    let mut services = f.bot.services.clone();
    services.proactive = f.bot.proactive.clone();
    let mut deps = turn_deps(&services);
    deps.toolbox
        .add(BlockingTool(Mutex::new(Some(Box::new(work)))));
    let active = Active {
        turns: Arc::new(TurnRunner::new(deps)),
        channel: Arc::new(LastMoment {
            joined: true,
            event: Mutex::default(),
            data_dir: f.bot.data_dir.path().to_path_buf(),
            count: Mutex::default(),
        }),
    };
    let echo = services.echo.clone();
    let (tx, rx) = broadcast::channel(8);
    let lifecycle = Lifecycle::new();
    let task = tokio::spawn(run_proactive(
        Arc::new(services),
        rx,
        Some(active),
        lifecycle.clone(),
    ));
    f.status("the second task", |s| s.state == RunState::Active)
        .await;
    f.bot.clock.advance(SignedDuration::from_secs(1));
    let line = privmsg_with(&f.bot.channel, "bob", "frage", &[]);
    let message = IRCMessage::parse(line.trim_end()).unwrap();
    tx.send(Inbound::new(message.try_into().unwrap(), echo))
        .unwrap();
    f.status("a waiting candidate", |s| s.waiting > 0).await;
    f.bot.clock.advance(SignedDuration::from_secs(10));
    f.model_calls(1).await;
    // The task ends when its chat closes, so keep that open.
    std::mem::forget(tx);
    (f, lifecycle, task)
}

/// ADR-0012. The Turn itself knows nothing of it and would go on.
#[tokio::test]
async fn a_panic_on_a_blocking_thread_ends_the_runtime() {
    let (f, _lifecycle, task) = turn_with_blocking_work(|| panic!("scripted panic")).await;
    let ended = tokio::time::timeout(Duration::from_secs(10), task).await;
    let error = ended.expect("the task goes on").unwrap().unwrap_err();
    assert!(format!("{error:#}").contains("blocking work"), "{error:#}");
    f.bot.shutdown().await;
}

#[tokio::test]
async fn a_shutdown_waits_for_blocking_work() {
    let (release, released) = std::sync::mpsc::channel::<()>();
    let (f, lifecycle, mut task) = turn_with_blocking_work(move || {
        released.recv().ok();
    })
    .await;
    f.model_calls(2).await;
    lifecycle.request_graceful_stop();
    let early = tokio::time::timeout(Duration::from_millis(200), &mut task).await;
    drop(release);
    assert!(early.is_err(), "did not wait: {early:?}");
    task.await.unwrap().unwrap();
    f.bot.shutdown().await;
}
