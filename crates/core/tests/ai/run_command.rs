//! Aurora's `run_command`: a chat command run for the viewer who asked.

use super::common::{
    TestBot, TestBotBuilder,
    irc_line::{privmsg_as_broadcaster, privmsg_with},
};
use std::time::Duration;

use llm::{ToolCall, ToolChatCompletionResponse};
use secrecy::SecretString;
use serde_json::{Value, json};
use twitch_1337_core::ai::run_command_tool::COMMAND_LIMIT;
use twitch_1337_core::ai::toolbox;
use twitch_1337_core::aviation::tracker::commands::msg as tracker_msg;
use twitch_1337_core::commands::{ping_admin, reply_emotes};
use twitch_1337_core::config::AviationstackBootstrap;
use twitch_1337_core::twitch::announce::version_line;
use wiremock::matchers::{method, path_regex};
use wiremock::{Mock, ResponseTemplate};

const WAIT: Duration = Duration::from_secs(5);
const DONE: &str = "erledigt oder auch nicht";

/// Make the next Turn call `run_command` once per line, then answer [`DONE`].
fn script(bot: &TestBot, lines: &[&str]) {
    let calls: Vec<_> = lines
        .iter()
        .map(|line| ("run_command", json!({ "command": line })))
        .collect();
    push_round(bot, &calls);
    bot.llm.push_tool_message(DONE);
}

/// Make the next Turn call these tools in one round.
fn push_round(bot: &TestBot, calls: &[(&str, Value)]) {
    bot.llm.push_tool(ToolChatCompletionResponse::ToolCalls {
        calls: calls
            .iter()
            .enumerate()
            .map(|(i, (name, arguments))| ToolCall {
                id: format!("call{i}"),
                name: (*name).into(),
                arguments: arguments.clone(),
                arguments_parse_error: None,
            })
            .collect(),
        reasoning_content: None,
    });
}

/// Raw tool results of the last Turn's first round, in call order.
fn results(bot: &TestBot) -> Vec<String> {
    round_results(bot, 0)
}

fn round_results(bot: &TestBot, round: usize) -> Vec<String> {
    let calls = bot.llm.tool_calls();
    calls.last().unwrap().prior_rounds[round]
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

/// The viewer's membership changes without their cooldown, replies reach only
/// the model, and a fired ping still mentions people in chat, but only once
/// per ping cooldown. Chat History holds only what was posted.
#[tokio::test]
async fn viewer_joins_and_fires_a_ping_through_aurora() {
    let mut bot = TestBotBuilder::new().with_ai().spawn().await;
    create_ping(&mut bot).await;

    script(
        &bot,
        &["p join hi", "!p leave hi", "!p join hi", "!hi", "!hi"],
    );
    bot.send_privmsg_as("alice", "5001", "!ai trag mich in hi ein und ping mal")
        .await;
    let mentions = bot.expect_reply(WAIT).await;
    assert!(mentions.contains("@alice"), "{mentions}");
    assert_eq!(bot.expect_reply(WAIT).await, DONE);
    bot.expect_silent(Duration::from_millis(100)).await;

    let results = results(&bot);
    for own in &results[..3] {
        assert_eq!(reply(own), ping_admin::msg::SELF_OP_DONE);
    }
    assert_eq!(parse(&results[3])["posted_to_chat"], json!([mentions]));
    let cooldown = reply(&results[4]);
    assert!(
        cooldown.contains(reply_emotes::msg::COOLDOWN_PREFIX),
        "{cooldown}"
    );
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

/// All tools that run a chat command share one limit, and `!track` has a lower one of its own.
#[tokio::test]
async fn commands_past_the_turn_budget_are_not_run() {
    let mut bot = TestBotBuilder::new().with_ai().spawn().await;
    let command = |line: &str| ("run_command", json!({ "command": line }));
    push_round(
        &bot,
        &[
            ("track_flight", json!({ "flight": "3C6581" })),
            ("track_flight", json!({ "flight": "3C6582" })),
            command("!track 3C6583"),
            command("!track 3C6584"),
            ("untrack_flight", json!({ "flight": "3C6581" })),
            command("!v"),
            command("!remind me in 5m nicht speichern"),
        ],
    );
    bot.llm.push_tool_message(DONE);
    bot.send_privmsg_as("alice", "5001", "!ai mach alles").await;
    assert_eq!(bot.expect_reply(WAIT).await, DONE);

    let results = results(&bot);
    for ran in &results[..3] {
        reply(ran);
    }
    assert_eq!(parse(&results[3]), json!({ "error": "track_limit" }));
    assert!(reply(&results[5]).contains(&version_line()));
    assert_eq!(results[6], toolbox::msg::call_limit_reached(COMMAND_LIMIT));
    assert!(bot.reminders.list("5001").await.is_empty());

    bot.shutdown().await;
}

/// "G9 650" works, one Turn handles several flights, and the tracker's answers
/// from its own task reach the model.
#[tokio::test]
async fn aurora_manages_several_tracked_flights_in_one_turn() {
    let mut bot = TestBotBuilder::new()
        .at("2026-12-25T19:00:00Z".parse().unwrap())
        .with_ai()
        .with_config(|c| {
            c.aviationstack = Some(AviationstackBootstrap {
                api_key: SecretString::new("test-key".into()),
            });
        })
        .with_settings(|o| {
            o.aviationstack.enabled = Some(true);
            // Four rounds of tools and the answer.
            o.ai.aurora.max_turn_rounds = Some(5);
        })
        .spawn()
        .await;
    // A known route, so a flight without a schedule is not a pending-unknown one.
    Mock::given(method("GET"))
        .and(path_regex("^/callsign/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "response": { "flightroute": {
                "origin": { "iata_code": "SHJ", "icao_code": "OMSJ", "latitude": 25.3, "longitude": 55.5 },
                "destination": { "iata_code": "CAI", "icao_code": "HECA", "latitude": 30.1, "longitude": 31.4 }
            } }
        })))
        .mount(&bot.adsb_mock)
        .await;

    push_round(
        &bot,
        &[
            (
                "track_flight",
                json!({ "flight": "G9 650", "date": "2026-12-30" }),
            ),
            (
                "track_flight",
                json!({ "flight": "g9 682", "date": "2027-01-14", "ping": true }),
            ),
            ("track_flight", json!({ "flight": " ", "ping": true })),
            ("track_flight", json!({ "flight": "G9650", "date": "30." })),
        ],
    );
    push_round(
        &bot,
        &[
            (
                "set_flight_ping",
                json!({ "flight": "G9 650", "ping": true }),
            ),
            (
                "set_flight_ping",
                json!({ "flight": "G9682", "ping": false }),
            ),
            ("set_flight_ping", json!({ "flight": "DLH9", "ping": true })),
        ],
    );
    push_round(&bot, &[("list_tracked_flights", json!({}))]);
    push_round(
        &bot,
        &[
            ("untrack_flight", json!({ "flight": "G9 650" })),
            ("untrack_flight", json!({ "flight": "DLH9" })),
        ],
    );
    bot.llm.push_tool_message(DONE);
    bot.send_privmsg_as("alice", "5001", "!ai track mal, dann vergiss G9 650")
        .await;
    assert_eq!(bot.expect_reply(WAIT).await, DONE);

    let tracked = results(&bot);
    for (result, date) in tracked.iter().zip(["2026-12-30", "2027-01-14"]) {
        let answer = reply(result);
        let waiting = tracker_msg::awaiting_schedule(date.parse().unwrap());
        assert!(answer.contains(&waiting), "{answer}");
    }
    assert!(reply(&tracked[1]).contains(tracker_msg::OWNER_PING));
    assert_eq!(parse(&tracked[2]), json!({"error": "invalid_flight"}));
    assert_eq!(parse(&tracked[3])["error"], "invalid_arguments");

    let pings: Vec<_> = round_results(&bot, 1).iter().map(|r| parse(r)).collect();
    assert_eq!(
        pings,
        [
            json!({ "flight": "G9650", "ping": true }),
            json!({ "flight": "G9682", "ping": false }),
            json!({ "error": "not_tracked" }),
        ]
    );
    let listed = parse(&round_results(&bot, 2)[0]);
    let expected = [
        ("G9650", "2026-12-30", true),
        ("G9682", "2027-01-14", false),
    ];
    for (i, (flight, date, ping)) in expected.into_iter().enumerate() {
        let entry = &listed["flights"][i];
        assert_eq!(entry["requested"], flight, "{listed}");
        assert_eq!(entry["owner_login"], "alice", "{listed}");
        assert_eq!(entry["flight_date"], date, "{listed}");
        assert_eq!(entry["arrival_ping"], ping, "{listed}");
    }

    let untracked = round_results(&bot, 3);
    let flights = std::fs::read_to_string(bot.data_dir.path().join("flights.ron")).unwrap();
    assert!(
        !flights.contains("G9650") && flights.contains("G9682"),
        "{untracked:?} {flights}"
    );
    let answer = reply(&untracked[1]);
    assert!(answer.contains(&tracker_msg::not_found("DLH9")), "{answer}");

    // Only the owner may change the ping, also when a mod asks.
    push_round(
        &bot,
        &[(
            "set_flight_ping",
            json!({ "flight": "G9682", "ping": true }),
        )],
    );
    bot.llm.push_tool_message(DONE);
    let tags = [("user-id", "777"), ("badges", "moderator/1"), ("mod", "1")];
    let line = privmsg_with(&bot.channel, "modbert", "!ai ping alice", &tags);
    bot.transport.inject.send(line).await.unwrap();
    assert_eq!(bot.expect_reply(WAIT).await, DONE);
    assert_eq!(
        parse(&results(&bot)[0]),
        json!({ "error": "not_your_flight" })
    );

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
