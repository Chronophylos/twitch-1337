use super::common::{TestBot, TestBotBuilder};
use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
use llm::{ToolCall, ToolChatCompletionResponse};
use serde_json::{Value, json};
use twitch_1337_core::reminders::msg;

fn now() -> Timestamp {
    "2026-12-15T11:00:00Z".parse().unwrap()
}

fn call(arguments: Value) -> ToolChatCompletionResponse {
    ToolChatCompletionResponse::ToolCalls {
        calls: vec![ToolCall {
            id: "reminder1".into(),
            name: "set_reminder".into(),
            arguments,
            arguments_parse_error: None,
        }],
        reasoning_content: None,
    }
}

fn args(target: &str) -> Value {
    json!({"target": target, "when": "2026-12-15 12:02", "text": "Trinken"})
}

async fn turn(bot: &mut TestBot, arguments: Value) -> Value {
    bot.llm.push_tool(call(arguments));
    bot.llm.push_tool_message("gesetzt oder abgelehnt");
    bot.send_privmsg_as(
        "alice",
        "5001",
        "!ai Erinnere mich in zwei Minuten ans Trinken.",
    )
    .await;
    assert_eq!(
        bot.expect_reply(Duration::from_secs(5)).await,
        "gesetzt oder abgelehnt"
    );
    let calls = bot.llm.tool_calls();
    serde_json::from_str(&calls.last().unwrap().prior_rounds[0].results[0].content).unwrap()
}

#[tokio::test]
async fn reminders_self_without_history_uses_clock_and_delivers_through_utility() {
    let mut bot = TestBotBuilder::new()
        .with_ai()
        .at(now())
        .with_settings(|o| o.ai.history.length = Some(0))
        .spawn()
        .await;
    let result = turn(&mut bot, args("@Alice")).await;
    assert_eq!(
        result,
        json!({
            "id": 1,
            "due_berlin": "15.12.2026 12:02:00 CET",
            "message": "Erinnerung #1 für 15.12.2026 12:02:00 CET gesetzt."
        })
    );
    let calls = bot.llm.tool_calls();
    assert!(
        calls[0]
            .messages
            .iter()
            .any(|m| m.content.contains("2026-12-15 12:00"))
    );
    assert_eq!(bot.reminders.list("5001").await[0].1.target_id, "5001");
    bot.clock.advance(SignedDuration::from_secs(120));
    assert!(
        bot.expect_say(Duration::from_secs(5))
            .await
            .ends_with("@alice Erinnerung: Trinken")
    );
    assert!(bot.reminders.list("5001").await.is_empty());
    bot.shutdown().await;
}

#[tokio::test]
async fn reminders_reject_bad_arguments_targets_times_and_text_without_mutation() {
    let cases = [
        (json!({}), msg::INVALID_ARGUMENTS),
        (
            json!({"target": 1, "when": "2026-12-15 12:02", "text": "x"}),
            msg::INVALID_ARGUMENTS,
        ),
        (
            json!({"target": "alice", "when": "2026-12-15 12:02", "text": "x", "setter": "bob"}),
            msg::INVALID_ARGUMENTS,
        ),
        (args("bad-name"), msg::INVALID_TARGET),
        (args("unseen"), msg::RECENT_ONLY),
        (
            json!({"target": "alice", "when": "morgen", "text": "x"}),
            msg::INVALID_LOCAL,
        ),
        (
            json!({"target": "alice", "when": "2026-12-15 11:59", "text": "x"}),
            msg::INVALID_LOCAL,
        ),
        (
            json!({"target": "alice", "when": "2026-12-15 12:02", "text": ""}),
            msg::INVALID_TEXT,
        ),
        (
            json!({"target": "alice", "when": "2026-12-15 12:02", "text": "  "}),
            msg::INVALID_TEXT,
        ),
        (
            json!({"target": "alice", "when": "2026-12-15 12:02", "text": "a\nb"}),
            msg::INVALID_TEXT,
        ),
        (
            json!({"target": "alice", "when": "2026-12-15 12:02", "text": "a\tb"}),
            msg::INVALID_TEXT,
        ),
        (
            json!({"target": "alice", "when": "2026-12-15 12:02", "text": "😀".repeat(301)}),
            msg::INVALID_TEXT,
        ),
    ];
    for (arguments, expected) in cases {
        let mut bot = TestBotBuilder::new().with_ai().at(now()).spawn().await;
        assert_eq!(turn(&mut bot, arguments).await, json!({"error": expected}));
        assert!(bot.reminders.list("5001").await.is_empty());
        bot.shutdown().await;
    }
}

#[tokio::test]
async fn reminders_recent_identity_is_allowed_and_charged_to_speaker() {
    let mut bot = TestBotBuilder::new()
        .with_ai()
        .at(now())
        .with_settings(|o| o.reminders.max_pending_per_setter = Some(1))
        .spawn()
        .await;
    bot.send_privmsg_as("bob", "5002", "hallo").await;
    assert_eq!(turn(&mut bot, args("@Bob")).await["id"], 1);
    let pending = bot.reminders.list("5001").await;
    assert_eq!(pending[0].1.target_id, "5002");
    assert!(bot.reminders.list("5002").await.is_empty());
    bot.send_privmsg_as("alice", "5001", "!remind me in 2m noch eins")
        .await;
    assert!(
        bot.expect_reply(Duration::from_secs(5))
            .await
            .contains(msg::LIMIT)
    );
    bot.shutdown().await;
}

#[tokio::test]
async fn reminders_buffered_user_outside_rendered_window_is_ineligible() {
    let mut bot = TestBotBuilder::new()
        .with_ai()
        .at(now())
        .with_settings(|o| {
            o.ai.history.length = Some(20);
            o.ai.history.n = Some(1);
        })
        .spawn()
        .await;
    bot.send_privmsg_as("bob", "5002", "alte Nachricht").await;
    bot.send_privmsg_as("carol", "5003", "neuere Nachricht")
        .await;
    assert_eq!(
        turn(&mut bot, args("bob")).await,
        json!({"error": msg::RECENT_ONLY})
    );
    assert!(
        bot.primary_history_snapshot()
            .await
            .iter()
            .any(|e| e.username == "bob")
    );
    assert!(bot.reminders.list("5001").await.is_empty());
    bot.shutdown().await;
}

#[tokio::test]
async fn reminders_grok_forged_tool_never_mutates_store() {
    let mut bot = TestBotBuilder::new().with_ai().at(now()).spawn().await;
    bot.llm.push_tool(call(args("alice")));
    bot.llm.push_tool_message("nicht erlaubt");
    bot.send_privmsg_as("alice", "5001", "@grok erinnere mich")
        .await;
    assert_eq!(
        bot.expect_reply(Duration::from_secs(5)).await,
        "nicht erlaubt"
    );
    let calls = bot.llm.tool_calls();
    assert!(!calls[0].tools.iter().any(|t| t.name == "set_reminder"));
    assert_eq!(calls[1].prior_rounds[0].results[0].content, "unknown_tool");
    assert!(bot.reminders.list("5001").await.is_empty());
    bot.shutdown().await;
}

#[tokio::test]
async fn reminders_production_public_catalog_lists_command_and_friendly_tool_only() {
    let bot = TestBotBuilder::new()
        .with_ai()
        .with_web("127.0.0.1:0")
        .spawn()
        .await;
    let client = twitch_1337_outbound::client().build().unwrap();
    let catalog: Value = client
        .get(bot.web_url("/commands.json"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let commands = catalog
        .as_array()
        .or_else(|| catalog["commands"].as_array())
        .unwrap();
    let command = commands.iter().find(|c| c["name"] == "!remind").unwrap();
    assert_eq!(command["aliases"], json!(["!remindme"]));
    assert_eq!(command["description"], msg::DESCRIPTION);
    assert_eq!(command["usage"], msg::USAGE);
    assert_eq!(command["permission"], "everyone");
    assert!(!catalog.to_string().contains("set_reminder"));
    let html = client
        .get(bot.web_url("/commands"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(html.contains("Erinnerungen"));
    assert!(!html.contains("set_reminder"));
    bot.shutdown().await;
}

#[tokio::test]
async fn reminders_tool_refuses_utility_and_mouth_accounts_without_lookup() {
    let mut bot = TestBotBuilder::new()
        .with_ai()
        .at(now())
        .with_mouth_identity("aurorabot", "99")
        .spawn()
        .await;
    assert_eq!(
        turn(&mut bot, args("aurorabot")).await,
        json!({"error": msg::BOT_TARGET})
    );
    assert!(bot.reminders.list("5001").await.is_empty());
    bot.shutdown().await;
}

#[tokio::test]
async fn reminders_accept_300_unicode_scalars_without_changing_note() {
    let mut bot = TestBotBuilder::new().with_ai().at(now()).spawn().await;
    let mut arguments = args("alice");
    let text = "😀".repeat(300);
    arguments["text"] = json!(text);
    assert_eq!(turn(&mut bot, arguments).await["id"], 1);
    assert_eq!(bot.reminders.list("5001").await[0].1.text, text);
    bot.shutdown().await;
}

#[tokio::test]
async fn reminders_admin_channel_tool_cannot_publish_private_notes() {
    let mut bot = TestBotBuilder::new()
        .with_ai()
        .at(now())
        .with_settings(|o| o.twitch.admin_channel = Some(Some("adminchan".into())))
        .spawn()
        .await;
    let _ = bot.expect_reply(Duration::from_secs(5)).await;
    bot.llm.push_tool(call(args("owner")));
    bot.llm.push_tool_message("nicht im Hauptkanal");
    let raw = super::common::irc_line::privmsg_as_broadcaster(
        "adminchan",
        "owner",
        "!ai erinnere mich an privat",
    );
    bot.transport.inject.send(raw).await.unwrap();
    assert_eq!(
        bot.expect_reply(Duration::from_secs(5)).await,
        "nicht im Hauptkanal"
    );
    let calls = bot.llm.tool_calls();
    assert_eq!(
        serde_json::from_str::<Value>(&calls[1].prior_rounds[0].results[0].content).unwrap(),
        json!({"error": msg::WRONG_CHANNEL})
    );
    assert!(bot.reminders.list("67890").await.is_empty());
    bot.clock.advance(SignedDuration::from_hours(1));
    bot.expect_silent(Duration::from_millis(100)).await;
    bot.shutdown().await;
}

#[tokio::test]
async fn reminders_unspecified_and_explicit_next_chat_share_limits_and_deliver_later() {
    for mode in [None, Some("next_chat")] {
        let mut bot = TestBotBuilder::new()
            .with_ai()
            .at(now())
            .with_settings(|o| o.reminders.max_pending_per_setter = Some(1))
            .spawn()
            .await;
        let mut arguments = json!({"target": "alice", "text": "Wasser"});
        if let Some(mode) = mode {
            arguments["mode"] = json!(mode);
        }
        let result = turn(&mut bot, arguments).await;
        assert_eq!(result["id"], 1);
        assert_eq!(result["message"], msg::next_chat_confirmation(1));
        let pending = bot.reminders.list("5001").await;
        assert!(pending[0].1.next_chat);
        assert!(matches!(
            bot.reminders
                .add(
                    ("5001", "alice"),
                    ("5002", "bob"),
                    now() + SignedDuration::from_secs(60),
                    "scheduled"
                )
                .await,
            Err(twitch_1337_core::reminders::ReminderError::LimitReached)
        ));
        bot.send_privmsg_as("alice", "5001", "!unknown").await;
        assert!(
            bot.expect_say(Duration::from_secs(5))
                .await
                .ends_with("@alice Erinnerung: Wasser")
        );
        assert!(bot.reminders.list("5001").await.is_empty());
        bot.shutdown().await;
    }
}

#[tokio::test]
async fn reminders_explicit_mode_rejects_missing_conflicting_and_invalid_schedules() {
    for arguments in [
        json!({"target": "alice", "mode": "scheduled", "text": "x"}),
        json!({"target": "alice", "mode": "next_chat", "when": "2026-12-15 12:02", "text": "x"}),
        json!({"target": "alice", "mode": "scheduled", "when": "morgen 25:00", "text": "x"}),
    ] {
        let mut bot = TestBotBuilder::new().with_ai().at(now()).spawn().await;
        assert_eq!(
            turn(&mut bot, arguments).await,
            json!({"error": msg::INVALID_LOCAL})
        );
        assert!(bot.reminders.list("5001").await.is_empty());
        bot.shutdown().await;
    }
}
