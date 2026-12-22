use super::common;

use std::time::Duration;

use common::TestBotBuilder;
use llm::Role;
use twitch_1337_core::commands::{haiku::msg, reply_emotes::msg::COOLDOWN_PREFIX};

#[tokio::test]
async fn haiku_command_includes_history_and_excludes_trigger() {
    let mut bot = TestBotBuilder::new()
        .with_ai()
        .with_settings(|o| {
            o.ai.history.length = Some(10);
        })
        .spawn()
        .await;

    bot.send("bob", "topic one").await;
    bot.send("carol", "topic two").await;
    bot.send("dave", "topic three").await;

    tokio::time::sleep(Duration::from_millis(100)).await;

    let haiku = "Zeile eins / Zeile zwei / Zeile drei";
    bot.llm.push_chat(haiku);
    bot.send("alice", "!haiku").await;
    assert_eq!(bot.expect_reply(Duration::from_secs(2)).await, haiku);

    let calls = bot.llm.chat_calls();
    let user_msg = calls[0]
        .messages
        .iter()
        .find(|m| m.role == Role::User)
        .expect("request has a user message");

    assert!(
        user_msg.content.contains("bob: topic one"),
        "missing bob line: {}",
        user_msg.content
    );
    assert!(
        user_msg.content.contains("carol: topic two"),
        "missing carol line: {}",
        user_msg.content
    );
    assert!(
        user_msg.content.contains("dave: topic three"),
        "missing dave line: {}",
        user_msg.content
    );
    assert!(
        !user_msg.content.contains("!haiku"),
        "included triggering command: {}",
        user_msg.content
    );
    assert_eq!(calls.len(), 1, "expected exactly one chat completion call");

    bot.shutdown().await;
}

/// Both run on Aurora's Profile, so its effort and tier apply to them too.
#[tokio::test]
async fn haiku_and_news_use_the_profile_effort_and_tier() {
    for command in ["!haiku", "!news"] {
        let bot = TestBotBuilder::new()
            .with_ai()
            .with_settings(|o| {
                o.ai.history.length = Some(10);
                for profile in o.ai.profiles.iter_mut().flatten() {
                    profile.reasoning_effort = Some("high".into());
                    profile.service_tier = Some("flex".into());
                }
            })
            .spawn()
            .await;
        bot.send("bob", "topic one").await;
        tokio::time::sleep(Duration::from_millis(100)).await;

        bot.llm.push_chat("Zeile eins / Zeile zwei / Zeile drei");
        bot.send("alice", command).await;
        tokio::time::timeout(Duration::from_secs(2), async {
            while bot.llm.chat_calls().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("command calls the LLM");

        let call = &bot.llm.chat_calls()[0];
        assert_eq!(call.reasoning_effort.as_deref(), Some("high"), "{command}");
        assert_eq!(call.service_tier.as_deref(), Some("flex"), "{command}");
        bot.shutdown().await;
    }
}

#[tokio::test]
async fn haiku_command_uses_only_last_80_messages() {
    let mut bot = TestBotBuilder::new()
        .with_ai()
        .with_settings(|o| {
            o.ai.history.length = Some(200);
        })
        .spawn()
        .await;

    bot.send("bob", "ancient context").await;
    for i in 0..85 {
        bot.send("carol", &format!("filler {i}")).await;
    }

    tokio::time::sleep(Duration::from_millis(100)).await;

    bot.llm
        .push_chat("Nur der Schwanz / Achtzig Zeilen tief / Haiku entsteht");
    bot.send("alice", "!haiku").await;
    let _ = bot.expect_reply(Duration::from_secs(2)).await;

    let calls = bot.llm.chat_calls();
    let user_msg = calls[0]
        .messages
        .iter()
        .find(|m| m.role == Role::User)
        .expect("request has a user message");

    assert!(
        !user_msg.content.contains("ancient context"),
        "included content outside 80-message window: {}",
        user_msg.content
    );
    assert!(
        !user_msg.content.contains("filler 0"),
        "included message before tail window: {}",
        user_msg.content
    );
    assert!(
        user_msg.content.contains("carol: filler 84"),
        "missing last filler line: {}",
        user_msg.content
    );
    assert!(
        user_msg.content.contains("carol: filler 5"),
        "missing early tail line: {}",
        user_msg.content
    );

    bot.shutdown().await;
}

#[tokio::test]
async fn haiku_command_without_history_does_not_call_llm() {
    let mut bot = TestBotBuilder::new()
        .with_ai()
        .with_settings(|o| {
            o.ai.history.length = Some(0);
        })
        .spawn()
        .await;

    bot.send("bob", "this will not be recorded").await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    bot.send("alice", "!haiku").await;
    let out = bot.expect_reply(Duration::from_secs(2)).await;
    assert!(
        out.contains(msg::EMPTY_HISTORY),
        "unexpected empty-history reply: {out}"
    );

    let calls = bot.llm.chat_calls();
    assert!(calls.is_empty(), "no LLM call expected, got: {calls:?}");

    bot.shutdown().await;
}

#[tokio::test]
async fn haiku_command_llm_failure_applies_cooldown() {
    let mut bot = TestBotBuilder::new()
        .with_ai()
        .with_settings(|o| {
            o.ai.history.length = Some(10);
            o.cooldowns.news = Some(60);
        })
        .spawn()
        .await;

    bot.send("bob", "chat context").await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    bot.send("alice", "!haiku").await;
    let out = bot.expect_reply(Duration::from_secs(2)).await;
    assert!(
        out.contains(msg::LLM_ERROR),
        "expected error reply, got: {out}"
    );

    bot.send("alice", "!haiku").await;
    let out = bot.expect_reply(Duration::from_secs(2)).await;
    assert!(
        out.contains(COOLDOWN_PREFIX),
        "expected cooldown reply, got: {out}"
    );

    let calls = bot.llm.chat_calls();
    assert_eq!(calls.len(), 1, "retry should not call LLM again");

    bot.shutdown().await;
}

#[tokio::test]
async fn haiku_command_rejects_invalid_model_output() {
    let mut bot = TestBotBuilder::new()
        .with_ai()
        .with_settings(|o| {
            o.ai.history.length = Some(10);
            o.cooldowns.news = Some(60);
        })
        .spawn()
        .await;

    bot.send("bob", "chat context").await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    bot.llm
        .push_chat("ICYMI: this is a long news summary not a haiku at all");
    bot.send("alice", "!haiku").await;
    let out = bot.expect_reply(Duration::from_secs(2)).await;
    assert!(
        out.contains(msg::LLM_ERROR),
        "expected validation error, got: {out}"
    );

    bot.llm.push_chat("Retry / Works / Now");
    bot.send("alice", "!haiku").await;
    let out = bot.expect_reply(Duration::from_secs(2)).await;
    assert!(
        out.contains(COOLDOWN_PREFIX),
        "expected cooldown reply, got: {out}"
    );

    let calls = bot.llm.chat_calls();
    assert_eq!(
        calls.len(),
        1,
        "invalid model output should still consume cooldown"
    );

    bot.shutdown().await;
}

#[tokio::test]
async fn haiku_shares_cooldown_with_news() {
    let mut bot = TestBotBuilder::new()
        .with_ai()
        .with_settings(|o| {
            o.ai.history.length = Some(10);
            o.cooldowns.news = Some(60);
        })
        .spawn()
        .await;

    bot.send("bob", "topic for summary").await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    bot.llm.push_chat("icymi: short summary");
    bot.send("alice", "!news").await;
    let _ = bot.expect_whisper(Duration::from_secs(2)).await;

    bot.llm.push_chat("Eins / Zwei / Drei");
    bot.send("alice", "!haiku").await;
    let out = bot.expect_reply(Duration::from_secs(2)).await;
    assert!(
        out.contains(COOLDOWN_PREFIX),
        "expected shared cooldown with !news, got: {out}"
    );

    let calls = bot.llm.chat_calls();
    assert_eq!(
        calls.len(),
        1,
        "!haiku should not call LLM while on cooldown"
    );

    bot.shutdown().await;
}
