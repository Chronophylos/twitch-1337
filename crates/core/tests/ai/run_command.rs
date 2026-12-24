//! Aurora's `run_command`: a chat command run for the viewer who asked.

use super::common::{
    TestBot, TestBotBuilder,
    irc_line::{privmsg_as_broadcaster, privmsg_with},
};
use std::time::Duration;

use llm::{ToolCall, ToolChatCompletionResponse};
use serde_json::{Value, json};
use twitch_1337_core::ai::run_command_tool::msg;
use twitch_1337_core::aviation::tracker::commands::msg as tracker_msg;
use twitch_1337_core::commands::{ping_admin, reply_emotes};
use twitch_1337_core::twitch::announce::version_line;

const WAIT: Duration = Duration::from_secs(5);
const DONE: &str = "erledigt oder auch nicht";

/// Make the next Turn call `run_command` once per line, then answer [`DONE`].
fn script(bot: &TestBot, lines: &[&str]) {
    bot.llm.push_tool(ToolChatCompletionResponse::ToolCalls {
        calls: lines
            .iter()
            .enumerate()
            .map(|(i, line)| ToolCall {
                id: format!("cmd{i}"),
                name: "run_command".into(),
                arguments: json!({ "command": line }),
                arguments_parse_error: None,
            })
            .collect(),
        reasoning_content: None,
    });
    bot.llm.push_tool_message(DONE);
}

/// Raw tool results of the last Turn, in call order.
fn results(bot: &TestBot) -> Vec<String> {
    let calls = bot.llm.tool_calls();
    calls.last().unwrap().prior_rounds[0]
        .results
        .iter()
        .map(|result| result.content.clone())
        .collect()
}

fn parse(content: &str) -> Value {
    serde_json::from_str(content).unwrap_or_else(|e| panic!("not JSON ({e}): {content}"))
}

fn reply(content: &str) -> String {
    parse(content)["replies"][0]
        .as_str()
        .unwrap_or_else(|| panic!("no reply: {content}"))
        .to_owned()
}

async fn create_ping(bot: &mut TestBot) {
    bot.send_as_broadcaster("broadcaster", "!p create hi yo {mentions}")
        .await;
    let out = bot.expect_reply(WAIT).await;
    assert!(out.contains(&ping_admin::msg::created("hi")), "{out}");
}

fn pings(bot: &TestBot) -> String {
    std::fs::read_to_string(bot.data_dir.path().join("pings.ron")).unwrap()
}

/// The viewer's membership and cooldown change, replies reach only the model,
/// and a fired ping still mentions people in chat. Chat History holds only
/// what was posted.
#[tokio::test]
async fn viewer_joins_and_fires_a_ping_through_aurora() {
    let mut bot = TestBotBuilder::new().with_ai().spawn().await;
    create_ping(&mut bot).await;

    script(&bot, &["p join hi", "!p leave hi", "!hi"]);
    bot.send_privmsg_as("alice", "5001", "!ai trag mich in hi ein und ping mal")
        .await;
    let mentions = bot.expect_reply(WAIT).await;
    assert!(mentions.contains("@alice"), "{mentions}");
    assert_eq!(bot.expect_reply(WAIT).await, DONE);
    bot.expect_silent(Duration::from_millis(100)).await;

    let results = results(&bot);
    assert_eq!(reply(&results[0]), ping_admin::msg::SELF_OP_DONE);
    let cooldown = reply(&results[1]);
    assert!(
        cooldown.contains(reply_emotes::msg::COOLDOWN_PREFIX),
        "{cooldown}"
    );
    assert_eq!(parse(&results[2])["posted_to_chat"], json!([mentions]));
    let history = bot.primary_history_snapshot().await;
    let utility: Vec<_> = history
        .iter()
        .filter(|entry| entry.is_utility())
        .map(|entry| entry.text.as_str())
        .collect();
    assert_eq!(
        utility,
        [ping_admin::msg::created("hi").as_str(), mentions.as_str()]
    );
    assert!(pings(&bot).contains("5001"));

    bot.shutdown().await;
}

/// Neither a badge nor a hidden admin's user id counts in a delegated run.
#[tokio::test]
async fn admins_have_only_viewer_rights_through_aurora() {
    let mut bot = TestBotBuilder::new()
        .with_ai()
        .with_settings(|o| o.twitch.hidden_admins = Some(vec!["999".into()]))
        .spawn()
        .await;
    create_ping(&mut bot).await;

    for (user, tags) in [
        (
            "modbert",
            [("user-id", "777"), ("badges", "moderator/1"), ("mod", "1")],
        ),
        ("sneaky", [("user-id", "999"), ("badges", ""), ("mod", "0")]),
    ] {
        script(&bot, &["!p create evil x", "!p delete hi", "!suspend v"]);
        let line = privmsg_with(&bot.channel, user, "!ai räum mal auf", &tags);
        bot.transport.inject.send(line).await.unwrap();
        assert_eq!(bot.expect_reply(WAIT).await, DONE);

        let results = results(&bot);
        for denied in &results[..2] {
            let denied = reply(denied);
            assert!(
                denied.contains(ping_admin::msg::ADMIN_DENIED),
                "{user}: {denied}"
            );
        }
        assert_eq!(parse(&results[2]), json!({"error": "moderator_only"}));
    }

    let pings = pings(&bot);
    assert!(
        pings.contains("\"hi\"") && !pings.contains("evil"),
        "{pings}"
    );
    bot.send("alice", "!v").await;
    let out = bot.expect_reply(WAIT).await;
    assert!(out.contains(&version_line()), "{out}");

    bot.shutdown().await;
}

#[tokio::test]
async fn refused_lines_run_nothing_and_name_the_reason() {
    let mut bot = TestBotBuilder::new().with_ai().spawn().await;
    bot.send_as_broadcaster("broadcaster", "!suspend remind 1m")
        .await;
    bot.expect_reply(WAIT).await;

    for (user, lines, errors) in [
        (
            "alice",
            // An alias shares its command's suspension.
            ["!remindme in 5m Tee", "!gibtsnicht", "!ai sag hallo"],
            [
                "command_suspended",
                "unknown_command",
                "ai_command_not_allowed",
            ],
        ),
        (
            "bob",
            ["@grok sag hallo", "!v\n!v", "!"],
            [
                "ai_command_not_allowed",
                "invalid_arguments",
                "invalid_arguments",
            ],
        ),
    ] {
        let before = bot.llm.tool_calls().len();
        script(&bot, &lines);
        bot.send(user, "!ai mach mal").await;
        assert_eq!(bot.expect_reply(WAIT).await, DONE);
        for (result, error) in results(&bot).iter().zip(errors) {
            assert_eq!(parse(result), json!({ "error": error }));
        }
        assert_eq!(
            bot.llm.tool_calls().len() - before,
            2,
            "a nested Turn asked the model"
        );
    }
    assert!(bot.reminders.list("67890").await.is_empty());

    bot.shutdown().await;
}

#[tokio::test]
async fn commands_past_the_turn_budget_are_not_run() {
    let mut bot = TestBotBuilder::new().with_ai().spawn().await;
    script(
        &bot,
        &["!v", "!v", "!v", "!remind me in 5m nicht speichern"],
    );
    bot.send_privmsg_as("alice", "5001", "!ai mach alles").await;
    assert_eq!(bot.expect_reply(WAIT).await, DONE);

    let results = results(&bot);
    assert!(reply(&results[2]).contains(&version_line()));
    assert!(
        results[3].starts_with("command_budget_exhausted"),
        "{}",
        results[3]
    );
    assert!(bot.reminders.list("5001").await.is_empty());

    bot.shutdown().await;
}

/// The flight tracker answers from its own task, and `!tldr` by whisper.
#[tokio::test]
async fn answers_on_other_routes_are_reported_truthfully() {
    let mut bot = TestBotBuilder::new().with_ai().spawn().await;
    bot.llm.push_chat("viel los");
    script(&bot, &["!flight DLH9", "!tldr"]);
    bot.send_at(
        "alice",
        "!ai was macht DLH9, und tldr bitte",
        jiff::Timestamp::now().as_millisecond(),
    )
    .await;
    assert_eq!(bot.expect_reply(WAIT).await, DONE);

    let results = results(&bot);
    let status = reply(&results[0]);
    assert!(status.contains(&tracker_msg::not_found("DLH9")), "{status}");
    assert_eq!(
        parse(&results[1]),
        json!({"replies": [], "posted_to_chat": [], "notes": [msg::WHISPERED]})
    );
    assert!(bot.expect_whisper(WAIT).await.message.contains("viel los"));

    bot.shutdown().await;
}

/// The admin channel stays out of the main channel's Chat History and the
/// Transcript, also for what a command run by Aurora answers or posts there.
#[tokio::test]
async fn commands_in_the_admin_channel_leave_no_trace_in_the_main_channel() {
    let mut bot = TestBotBuilder::new()
        .with_ai()
        .with_settings(|o| {
            o.ai.history.length = Some(10);
            o.twitch.admin_channel = Some(Some("adminchan".into()));
        })
        .spawn()
        .await;
    let admin = |text: &str| privmsg_as_broadcaster("adminchan", "owner", text);

    let create = admin("!p create hi yo {mentions}");
    bot.transport.inject.send(create).await.unwrap();
    // The startup announce goes to the same channel.
    let created = ping_admin::msg::created("hi");
    while !bot.expect_reply(WAIT).await.contains(&created) {}

    script(&bot, &["!p join hi", "!hi"]);
    let ask = admin("!ai trag mich ein und ping");
    bot.transport.inject.send(ask).await.unwrap();
    let (channel, mentions) = bot.expect_say_full(WAIT).await;
    assert_eq!(channel, "adminchan");
    assert!(mentions.contains("@owner"), "{mentions}");
    assert_eq!(bot.expect_reply(WAIT).await, DONE);
    assert_eq!(reply(&results(&bot)[0]), ping_admin::msg::SELF_OP_DONE);

    // Aurora answers one Turn at a time, so the first is fully done by now.
    bot.llm.push_tool_message("moin");
    bot.send("viewer", "!ai sag hallo").await;
    assert_eq!(bot.expect_reply(WAIT).await, "moin");
    bot.wait_until_transcript_contains("moin", WAIT).await;

    let history = bot.primary_history_snapshot().await;
    let texts: Vec<_> = history.iter().map(|entry| entry.text.as_str()).collect();
    assert_eq!(texts, ["!ai sag hallo", "moin"]);
    let transcript = std::fs::read_to_string(bot.transcripts_dir().join("today.md")).unwrap();
    for leaked in [mentions.as_str(), ping_admin::msg::SELF_OP_DONE, DONE] {
        assert!(!transcript.contains(leaked), "{transcript}");
    }

    bot.shutdown().await;
}
