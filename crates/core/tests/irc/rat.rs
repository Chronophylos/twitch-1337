//! The Rat end to end: whispers in through the fake EventSub inbox, deliveries
//! and confirmations out through the fake whisper sender and IRC transport.

use super::common;

use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use common::{TestBot, TestBotBuilder};
use llm::Role;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};
use tracing_subscriber::registry::LookupSpan;
use twitch_1337_core::council::rat::messages::{Catalog, Courier, Reject};
use twitch_1337_core::settings::council::RatEmotes;
use twitch_1337_core::twitch::mouth::Agent;

const ALICE_ID: &str = "100";
const BOB_ID: &str = "200";
const GUARD_OK: &str = r#"{"violation": 0, "category": "none"}"#;

/// A bot with the Rat on, the guard on the test profile, and Alice + Bob
/// known to Helix.
fn rat_bot() -> TestBotBuilder {
    TestBotBuilder::new()
        .with_ai()
        .with_rat(&[("alice", ALICE_ID), ("bob", BOB_ID)])
        .with_settings(|o| {
            o.council.rat.enabled = Some(true);
            o.council.rat.guard_profile = Some("default".into());
        })
}

async fn expect_whisper(bot: &TestBot, to: &str, message: &str) {
    let out = bot.expect_whisper(Duration::from_secs(2)).await;
    assert_eq!(
        (out.to_user_id.as_str(), out.message.as_str()),
        (to, message)
    );
}

/// D2 of `text` to `to`, by whichever courier was drawn.
async fn expect_delivery(bot: &TestBot, to: &str, text: &str) {
    let out = bot.expect_whisper(Duration::from_secs(2)).await;
    assert_eq!(out.to_user_id, to);
    assert!(
        Courier::all().any(|c| rat().whisper_delivery(c, text) == out.message),
        "not a delivery of {text:?}: {}",
        out.message
    );
}

/// `!help` always answers in chat; a Rat line posted earlier would arrive first.
async fn assert_no_chat_line(bot: &mut TestBot, text: &str) {
    bot.send("alice", "!help").await;
    let line = bot.expect_say(Duration::from_secs(2)).await;
    assert!(!line.contains(text), "{line}");
}

/// Rat wording under the default emotes the test bot runs with.
fn rat() -> Catalog<'static> {
    static EMOTES: LazyLock<RatEmotes> = LazyLock::new(RatEmotes::default);
    Catalog::new(&EMOTES)
}

#[tokio::test]
async fn whisper_delivery_confirms_c1() {
    let mut bot = rat_bot().spawn().await;

    bot.whisper_to_bot(ALICE_ID, "alice", "!rat @Bob du bist super")
        .await;

    expect_delivery(&bot, BOB_ID, "du bist super").await;
    expect_whisper(&bot, ALICE_ID, &rat().whisper_confirmed()).await;
    assert_no_chat_line(&mut bot, "du bist super").await;
    assert!(bot.llm.chat_calls().is_empty(), "whispers are not screened");
    bot.shutdown().await;
}

#[tokio::test]
async fn chat_delivery_posts_d1_and_confirms_c2() {
    let mut bot = rat_bot().spawn().await;
    bot.llm.push_chat(format!("```json\n{GUARD_OK}\n```"));

    bot.whisper_to_bot(ALICE_ID, "alice", "!rat chat @bob du bist toll")
        .await;

    // `say` prefixes ". " so no chat line can run a Twitch command.
    let line = bot.expect_say(Duration::from_secs(2)).await;
    assert!(
        Courier::all()
            .any(|c| line == format!(". {}", rat().chat_delivery(c, "bob", "du bist toll"))),
        "{line}"
    );
    expect_whisper(&bot, ALICE_ID, &rat().chat_confirmed()).await;

    // Chat saw the line, so the agents may read it. Nothing says who sent it.
    let entries = bot.primary_history_snapshot().await;
    assert_eq!(entries.len(), 1, "{entries:?}");
    let entry = &entries[0];
    assert_eq!(entry.agent, Some(Agent::Utility));
    assert_eq!(Some(entry.text.as_str()), line.strip_prefix(". "));
    assert_eq!(entry.user_id, None);
    assert_eq!(entry.display_name, None);
    for secret in ["alice", ALICE_ID] {
        assert!(!entry.username.contains(secret), "{entry:?}");
        assert!(!entry.text.contains(secret), "{entry:?}");
    }

    let calls = bot.llm.chat_calls();
    assert_eq!(calls.len(), 1);
    let messages = &calls[0].messages;
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].role, Role::System);
    assert_eq!(
        messages[0].content,
        twitch_1337_data::prompts::COUNCIL_GUARD
    );
    assert_eq!(messages[1].role, Role::User);
    assert_eq!(
        messages[1].content, "du bist toll",
        "guard sees the text only"
    );
    assert_eq!(calls[0].reasoning_effort.as_deref(), Some("low"));
    assert!(
        calls[0].trace.user.is_none(),
        "no user reaches the provider"
    );
    bot.shutdown().await;
}

#[tokio::test]
async fn failed_chat_delivery_is_refused_and_not_charged() {
    let mut bot = rat_bot().spawn().await;
    bot.llm.push_chat(GUARD_OK);
    bot.llm.push_chat(GUARD_OK);

    // Twitch drops the connection while the line is still unsent.
    let gate = bot.transport.send_gate.clone();
    gate.block();
    bot.whisper_to_bot(ALICE_ID, "alice", "!rat chat @bob eins")
        .await;
    tokio::time::timeout(common::GENEROUS_WAIT, gate.wait_until_blocked())
        .await
        .expect("chat line never reached the transport");
    let reconnected = common::fake_transport::install().await;
    bot.transport
        .inject
        .send(":tmi.twitch.tv RECONNECT".to_owned())
        .await
        .expect("inject");
    bot.transport = reconnected;
    expect_whisper(&bot, ALICE_ID, &rat().reject(&Reject::TwitchError)).await;
    assert!(bot.primary_history_snapshot().await.is_empty());

    // The clock stands still, so a charge would hit the sender interval.
    bot.whisper_to_bot(ALICE_ID, "alice", "!rat chat @bob zwei")
        .await;
    expect_whisper(&bot, ALICE_ID, &rat().chat_confirmed()).await;
    let line = bot.expect_say(Duration::from_secs(2)).await;
    assert!(line.ends_with("zwei"), "{line}");
    bot.shutdown().await;
}

#[tokio::test]
async fn disabled_rat_answers_r1() {
    let bot = rat_bot()
        .with_settings(|o| o.council.rat.enabled = Some(false))
        .spawn()
        .await;

    bot.whisper_to_bot(ALICE_ID, "alice", "!rat @bob hallo")
        .await;

    expect_whisper(&bot, ALICE_ID, &rat().reject(&Reject::Disabled)).await;
    bot.shutdown().await;
}

#[tokio::test]
async fn guard_violation_answers_r12_and_posts_nothing() {
    let mut bot = rat_bot().spawn().await;
    bot.llm
        .push_chat(r#"{"violation": 1, "category": "harassment"}"#);

    bot.whisper_to_bot(ALICE_ID, "alice", "!rat chat @bob du bist doof")
        .await;

    expect_whisper(&bot, ALICE_ID, &rat().reject(&Reject::GuardBlocked)).await;
    assert_no_chat_line(&mut bot, "du bist doof").await;
    bot.shutdown().await;
}

#[tokio::test]
async fn no_guard_profile_answers_r13() {
    let bot = rat_bot()
        .with_settings(|o| o.council.rat.guard_profile = Some(String::new()))
        .spawn()
        .await;

    bot.whisper_to_bot(ALICE_ID, "alice", "!rat chat @bob hallo")
        .await;

    expect_whisper(&bot, ALICE_ID, &rat().reject(&Reject::GuardUnavailable)).await;
    assert!(bot.llm.chat_calls().is_empty());
    bot.shutdown().await;
}

#[tokio::test]
async fn recipient_blocking_strangers_answers_r14() {
    let bot = rat_bot().with_whispers_blocked_by(BOB_ID).spawn().await;

    bot.whisper_to_bot(ALICE_ID, "alice", "!rat @bob hallo")
        .await;

    expect_whisper(
        &bot,
        ALICE_ID,
        &rat().reject(&Reject::RecipientBlocks { login: "bob" }),
    )
    .await;
    bot.shutdown().await;
}

#[tokio::test]
async fn whispering_yourself_answers_r11a() {
    let bot = rat_bot().spawn().await;

    bot.whisper_to_bot(ALICE_ID, "Alice", "!rat @alice hallo ich")
        .await;

    expect_whisper(&bot, ALICE_ID, &rat().reject(&Reject::ToSelf)).await;
    bot.shutdown().await;
}

#[tokio::test]
async fn whispering_a_mouth_is_excluded() {
    let bot = rat_bot()
        .with_mouth_identity("Aurora_Bot", "300")
        .spawn()
        .await;

    bot.whisper_to_bot(ALICE_ID, "alice", "!rat @aurora_bot hallo")
        .await;

    expect_whisper(&bot, ALICE_ID, &rat().reject(&Reject::Excluded)).await;
    bot.shutdown().await;
}

#[tokio::test]
async fn unknown_recipient_answers_r10() {
    let bot = rat_bot().spawn().await;

    bot.whisper_to_bot(ALICE_ID, "alice", "!rat @ghost hallo")
        .await;

    expect_whisper(
        &bot,
        ALICE_ID,
        &rat().reject(&Reject::UnknownRecipient { login: "ghost" }),
    )
    .await;
    bot.shutdown().await;
}

#[tokio::test]
async fn sender_interval_answers_r5() {
    let bot = rat_bot().spawn().await;

    bot.whisper_to_bot(ALICE_ID, "alice", "!rat @bob eins")
        .await;
    expect_delivery(&bot, BOB_ID, "eins").await;
    expect_whisper(&bot, ALICE_ID, &rat().whisper_confirmed()).await;

    bot.whisper_to_bot(ALICE_ID, "alice", "!rat @bob zwei")
        .await;
    expect_whisper(&bot, ALICE_ID, &rat().reject(&Reject::SenderInterval)).await;

    // The interval (120 s) passes on the bot clock.
    bot.clock.advance(jiff::SignedDuration::from_secs(120));
    bot.whisper_to_bot(ALICE_ID, "alice", "!rat @bob drei")
        .await;
    expect_delivery(&bot, BOB_ID, "drei").await;
    bot.shutdown().await;
}

#[tokio::test]
async fn help_and_empty_text() {
    let bot = rat_bot().spawn().await;

    bot.whisper_to_bot(ALICE_ID, "alice", "hallo bot").await;
    expect_whisper(&bot, ALICE_ID, &rat().help()).await;
    bot.whisper_to_bot(ALICE_ID, "alice", "!rat chat @bob")
        .await;
    expect_whisper(&bot, ALICE_ID, &rat().reject(&Reject::EmptyText)).await;
    bot.shutdown().await;
}

/// Every field, message and span name a `tracing` run records from our
/// crates, except inside the guard's `chat` span (whose prompt is exported
/// by design, ADR-0018).
#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<String>>>);

struct Fields<'a>(&'a mut Vec<String>);

impl Visit for Fields<'_> {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.push(format!("{}={value}", field.name()));
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.0.push(format!("{}={value:?}", field.name()));
    }
}

fn ours(target: &str) -> bool {
    target.starts_with("twitch_1337") || target.starts_with("llm")
}

impl<S> Layer<S> for Capture
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let meta = attrs.metadata();
        if !ours(meta.target()) || in_chat(ctx.span_scope(id)) {
            return;
        }
        let mut seen = self.0.lock().unwrap();
        seen.push(format!("span {}", meta.name()));
        attrs.record(&mut Fields(&mut seen));
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else { return };
        if !ours(span.metadata().target()) || in_chat(ctx.span_scope(id)) {
            return;
        }
        values.record(&mut Fields(&mut self.0.lock().unwrap()));
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        if !ours(event.metadata().target()) || in_chat(ctx.event_scope(event)) {
            return;
        }
        event.record(&mut Fields(&mut self.0.lock().unwrap()));
    }
}

fn in_chat<'a, R: LookupSpan<'a>>(
    scope: Option<tracing_subscriber::registry::Scope<'a, R>>,
) -> bool {
    scope.is_some_and(|mut scope| scope.any(|span| span.name() == "chat"))
}

/// A full Rat run (one whisper and one chat delivery, plus a rejection)
/// records no sender or recipient identity and no text anywhere in our
/// spans and logs (ADR-0018).
#[tokio::test]
async fn rat_run_records_no_identity_or_text() {
    const SENDER_ID: &str = "84211337";
    const SENDER_LOGIN: &str = "sneakyrat";
    const RECIPIENT_ID: &str = "73311248";
    const RECIPIENT_LOGIN: &str = "victimbob";
    const WHISPER_TEXT: &str = "geheimnis-xyz-4711";
    const CHAT_TEXT: &str = "verraeter-qrs-0815";

    let capture = Capture::default();
    let subscriber = tracing_subscriber::registry().with(
        capture
            .clone()
            .with_filter(tracing_subscriber::filter::LevelFilter::TRACE),
    );
    let _guard = tracing::subscriber::set_default(subscriber);

    let mut bot = TestBotBuilder::new()
        .with_ai()
        .with_rat(&[(SENDER_LOGIN, SENDER_ID), (RECIPIENT_LOGIN, RECIPIENT_ID)])
        .with_settings(|o| {
            o.council.rat.enabled = Some(true);
            o.council.rat.guard_profile = Some("default".into());
            o.council.rat.whisper.sender_interval_secs = Some(0);
            o.council.rat.chat.sender_interval_secs = Some(0);
        })
        .spawn()
        .await;
    bot.llm.push_chat(GUARD_OK);

    bot.whisper_to_bot(
        SENDER_ID,
        SENDER_LOGIN,
        &format!("!rat @{RECIPIENT_LOGIN} {WHISPER_TEXT}"),
    )
    .await;
    bot.expect_whisper(Duration::from_secs(2)).await;
    expect_whisper(&bot, SENDER_ID, &rat().whisper_confirmed()).await;

    bot.whisper_to_bot(
        SENDER_ID,
        SENDER_LOGIN,
        &format!("!rat chat @{RECIPIENT_LOGIN} {CHAT_TEXT}"),
    )
    .await;
    let line = bot.expect_say(Duration::from_secs(2)).await;
    assert!(line.ends_with(CHAT_TEXT));
    expect_whisper(&bot, SENDER_ID, &rat().chat_confirmed()).await;

    bot.whisper_to_bot(SENDER_ID, SENDER_LOGIN, "!rat @nobody_here x")
        .await;
    bot.expect_whisper(Duration::from_secs(2)).await;
    bot.shutdown().await;

    let seen = capture.0.lock().unwrap();
    assert!(
        seen.iter().any(|s| s == "span rat.message"),
        "capture saw no rat.message span: {seen:?}"
    );
    assert!(
        seen.iter().any(|s| s == "rat.outcome=handed_over"),
        "capture saw no outcome: {seen:?}"
    );
    for secret in [
        SENDER_ID,
        SENDER_LOGIN,
        RECIPIENT_ID,
        RECIPIENT_LOGIN,
        WHISPER_TEXT,
        CHAT_TEXT,
        "nobody_here",
    ] {
        let leaks: Vec<&String> = seen.iter().filter(|s| s.contains(secret)).collect();
        assert!(
            leaks.is_empty(),
            "{secret:?} leaked into signals: {leaks:?}"
        );
    }
}
