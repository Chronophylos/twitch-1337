use super::common;
use twitch_1337_core as twitch_1337;

use std::time::Duration;

use common::{EmoteMeaningSeed, TestBotBuilder};
use llm::{Role, ToolCall, ToolChatCompletionResponse};
use twitch_1337::ChatHistorySource;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn ai_system_message_is_byte_stable_across_turns() {
    // The production cache claim: consecutive !ai turns must send a
    // byte-identical system message so Gemini's implicit prefix cache hits.
    // Same bot => same per-process nonce; the fake model writes no memory, so
    // durable memory is unchanged between turns. Two different speakers also
    // proves the speaker no longer leaks into the cached system prefix (the
    // {speaker_role} removal) and sidesteps the per-user cooldown.
    let mut bot = TestBotBuilder::new().with_ai().spawn().await;

    bot.llm.push_tool_message("erste antwort");
    bot.send("alice", "!ai erste frage").await;
    assert_eq!(
        bot.expect_reply(Duration::from_secs(2)).await,
        "erste antwort"
    );

    bot.llm.push_tool_message("zweite antwort");
    bot.send("bob", "!ai voellig andere frage").await;
    assert_eq!(
        bot.expect_reply(Duration::from_secs(2)).await,
        "zweite antwort"
    );

    let calls = bot.llm.tool_calls();
    assert_eq!(calls.len(), 2, "expected one LLM call per turn");

    let content = |i: usize, role: Role| {
        calls[i]
            .messages
            .iter()
            .find(|m| m.role == role)
            .unwrap_or_else(|| panic!("turn {i} request missing a {role:?} message"))
            .content
            .clone()
    };

    assert!(
        !content(0, Role::System).is_empty(),
        "system message should not be empty"
    );
    assert_eq!(
        content(0, Role::System),
        content(1, Role::System),
        "system message must be byte-identical across turns (the cache prefix)"
    );
    assert_ne!(
        content(0, Role::User),
        content(1, Role::User),
        "user messages should differ (different speaker + instruction), proving the system equality is real and not two identical turns"
    );

    bot.shutdown().await;
}

/// Two people ask at once. The second turn has to wait for the first answer:
/// started side by side, neither would know what the other was just told.
#[tokio::test]
async fn overlapping_aurora_turns_run_one_after_another() {
    let mut bot = TestBotBuilder::new()
        .with_ai()
        .with_settings(|o| o.ai.history.length = Some(10))
        .spawn()
        .await;
    bot.llm
        .push_delayed_tool_message(Duration::from_millis(300), "erste antwort");
    bot.llm.push_tool_message("zweite antwort");
    let now = jiff::Timestamp::now().as_millisecond();
    bot.send_at("alice", "!ai erste frage", now).await;
    bot.send_at("bob", "!ai zweite frage", now + 1).await;
    for want in ["erste antwort", "zweite antwort"] {
        assert_eq!(bot.expect_reply(Duration::from_secs(2)).await, want);
    }

    let calls = bot.llm.tool_calls();
    let [_, asked, answered, last] = calls[1].messages.as_slice() else {
        panic!("unexpected messages: {:?}", calls[1].messages);
    };
    assert!(asked.content.ends_with("alice: !ai erste frage"));
    assert_eq!(answered.role, Role::Assistant);
    assert_eq!(answered.content, "erste antwort");
    assert!(last.content.ends_with("zweite frage"));

    bot.shutdown().await;
}

/// The reply-delay floor can be a minute; shutdown must not sit it out.
#[tokio::test]
async fn shutdown_cuts_the_response_delay_short() {
    let bot = TestBotBuilder::new()
        .with_ai()
        .with_settings(|o| o.ai.aurora.min_response_delay_ms = Some(60_000))
        .spawn()
        .await;
    bot.llm.push_tool_message("antwort");
    bot.send("alice", "!ai frage").await;
    while bot.llm.tool_calls().is_empty() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;

    bot.shutdown().await;
}

/// Chat has seen the reply, so a stop right after it must not leave it out of
/// the Transcript.
#[tokio::test]
async fn reply_sent_during_a_stop_is_still_transcribed() {
    let mut bot = TestBotBuilder::new()
        .with_ai()
        .with_settings(|o| {
            o.ai.history.length = Some(10);
            o.ai.aurora.min_response_delay_ms = Some(500);
        })
        .spawn()
        .await;
    bot.llm.push_tool_message("letzte worte");
    bot.send("alice", "!ai frage").await;
    while bot.llm.tool_calls().is_empty() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Holds the command between sending and recording the reply.
    let history = bot.primary_history().await;
    let held = history.lock().await;
    assert_eq!(
        bot.expect_reply(Duration::from_secs(5)).await,
        "letzte worte"
    );
    bot.request_stop();
    tokio::time::sleep(Duration::from_millis(100)).await;
    drop(held);

    bot.wait_until_transcript_contains("letzte worte", Duration::from_secs(5))
        .await;
    bot.shutdown().await;
}

#[tokio::test]
async fn ai_command_empty_shows_usage() {
    let mut bot = TestBotBuilder::new().with_ai().spawn().await;

    bot.send("alice", "!ai").await;
    let out = bot.expect_say(Duration::from_secs(2)).await;
    assert!(
        out.contains(twitch_1337::ai::command::msg::USAGE_AI),
        "usage reply: {out}"
    );

    let chat_calls = bot.llm.chat_calls();
    let tool_calls = bot.llm.tool_calls();
    assert!(
        chat_calls.is_empty(),
        "no chat call expected, got: {chat_calls:?}"
    );
    assert!(
        tool_calls.is_empty(),
        "no tool call expected, got: {tool_calls:?}"
    );

    bot.shutdown().await;
}

#[tokio::test]
async fn ai_command_injects_7tv_emote_meanings() {
    let mut bot = TestBotBuilder::new()
        .with_ai()
        .with_settings(|o| {
            o.ai.history.length = Some(10);
            o.ai.emotes.enabled = Some(true);
            o.ai.emotes.include_global = Some(true);
        })
        .with_emote_catalog(&[("channel-local", "LocalEmote"), ("channel-kekw", "KEKW")])
        .with_emote_meanings(&[
            EmoteMeaningSeed {
                emote_id: "channel-local".into(),
                appearance: "lokaler Channel-Insider".into(),
                meaning: None,
                usage: Some("wenn der Chat den Insider anspricht".into()),
                avoid: None,
            },
            EmoteMeaningSeed {
                emote_id: "channel-kekw".into(),
                appearance: "lachen, etwas ist lustig".into(),
                meaning: None,
                usage: Some("bei Witzen oder Fail-Momenten".into()),
                avoid: Some("bei ernsten Themen".into()),
            },
            EmoteMeaningSeed {
                emote_id: "global-kekw".into(),
                appearance: "lachen, etwas ist lustig".into(),
                meaning: None,
                usage: Some("bei Witzen oder Fail-Momenten".into()),
                avoid: Some("bei ernsten Themen".into()),
            },
        ])
        .spawn()
        .await;

    Mock::given(method("GET"))
        .and(path("/emote-sets/global"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "global",
            "emotes": [
                {"id": "global-kekw", "name": "KEKW"},
                {"id": "global-peepo", "name": "peepoHappy"}
            ]
        })))
        .mount(&bot.seventv_mock)
        .await;

    bot.send("bob", "LocalEmote heute stark").await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    bot.llm.push_tool_message("passt KEKW");
    bot.send("alice", "!ai sag etwas lustiges").await;
    let body = bot.expect_reply(Duration::from_secs(2)).await;
    assert_eq!(body, "passt KEKW");

    let calls = bot.llm.tool_calls();
    assert_eq!(calls.len(), 1, "expected exactly one LLM call");
    let user_msg = calls[0]
        .messages
        .iter()
        .find(|m| m.role == Role::User)
        .expect("request has a user message");
    assert!(user_msg.content.contains("7TV emotes available"));
    assert!(user_msg.content.contains("KEKW"));
    assert!(user_msg.content.contains("appearance=lachen"));
    assert!(user_msg.content.contains("LocalEmote"));
    assert!(!user_msg.content.contains("MissingEmote"));
    let local_pos = user_msg.content.find("- LocalEmote;").unwrap();
    let kekw_pos = user_msg.content.find("- KEKW;").unwrap();
    assert!(
        local_pos < kekw_pos,
        "recent chat emote should rank before generic context match:\n{}",
        user_msg.content
    );

    bot.shutdown().await;
}

#[tokio::test]
async fn ai_command_continues_when_7tv_unavailable() {
    let mut bot = TestBotBuilder::new()
        .with_ai()
        .with_settings(|o| {
            o.ai.history.length = Some(0);
            o.ai.emotes.enabled = Some(true);
        })
        .with_emote_tracker()
        .spawn()
        .await;

    Mock::given(method("GET"))
        .and(path("/emote-sets/global"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&bot.seventv_mock)
        .await;

    bot.llm.push_tool_message("weiter ohne emote");
    bot.send("alice", "!ai ping").await;
    let body = bot.expect_reply(Duration::from_secs(2)).await;
    assert_eq!(body, "weiter ohne emote");

    let calls = bot.llm.tool_calls();
    assert_eq!(calls.len(), 1, "expected exactly one LLM call");

    bot.shutdown().await;
}

#[tokio::test]
async fn ai_command_web_tool_flow_search_success() {
    let search = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/search"))
        .and(query_param("format", "json"))
        .and(query_param("q", "rust latest release"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": [
                {
                    "title": "Rust 1.90 released",
                    "url": "https://example.com/rust-190",
                    "content": "Release notes and highlights",
                    "publishedDate": "2026-04-25",
                    "engine": "news"
                }
            ]
        })))
        .mount(&search)
        .await;

    let search_base_url = format!("{}/search", search.uri());
    let mut bot = TestBotBuilder::new()
        .with_ai()
        .with_settings(|o| {
            o.ai.web.enabled = Some(true);
            o.ai.web.base_url = Some(search_base_url);
            o.ai.web.timeout = Some(5);
        })
        .spawn()
        .await;

    bot.llm.push_tool(ToolChatCompletionResponse::ToolCalls {
        calls: vec![ToolCall {
            id: "call_1".into(),
            name: "web_search".into(),
            arguments: serde_json::json!({
                "query": "rust latest release",
                "max_results": 1,
            }),
            arguments_parse_error: None,
        }],
        reasoning_content: None,
    });
    bot.llm
        .push_tool_message("Rust 1.90 just shipped with new language and tooling improvements.");

    bot.send("alice", "!ai any rust news?").await;
    let body = bot.expect_reply(Duration::from_secs(2)).await;
    assert!(body.contains("Rust 1.90"), "reply: {body}");

    let calls = bot.llm.tool_calls();
    assert_eq!(calls.len(), 2, "expected tool loop with two rounds");
    let first_tools: Vec<String> = calls[0].tools.iter().map(|t| t.name.clone()).collect();
    assert!(first_tools.iter().any(|t| t == "web_search"));
    assert!(first_tools.iter().any(|t| t == "read_url"));
    let first_round = calls[1]
        .prior_rounds
        .first()
        .expect("second request includes first round");
    assert_eq!(first_round.results[0].tool_name, "web_search");
    assert!(
        first_round.results[0]
            .content
            .contains("Rust 1.90 released"),
        "tool result: {}",
        first_round.results[0].content
    );

    bot.shutdown().await;
}

#[tokio::test]
async fn ai_command_read_url_round_trip() {
    // Bypass the SSRF guard so the bot can reach local wiremock servers.
    twitch_1337::ai::content::client::ssrf_bypass_for_tests(true);

    // 1. Origin server hosting the URL the bot will fetch.
    let origin = MockServer::start().await;
    let png = vec![
        0x89u8, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D,
    ];
    Mock::given(method("GET"))
        .and(path("/p.png"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "image/png")
                .set_body_bytes(png),
        )
        .mount(&origin)
        .await;

    // 2. Media-model provider (OpenAI-compatible /v1/chat/completions).
    let media = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{
                "message": { "role": "assistant", "content": "A small PNG." }
            }]
        })))
        .mount(&media)
        .await;

    // SearXNG endpoint (unused but needs to exist because cfg.web.enabled = true).
    let search = MockServer::start().await;

    let media_uri = media.uri();
    let search_uri = search.uri();
    let png_url = format!("{}/p.png", origin.uri());

    let media_base_url = format!("{media_uri}/v1");
    let search_base_url_media = format!("{search_uri}/search");
    let mut bot = TestBotBuilder::new()
        .with_ai()
        .with_settings(|o| {
            let list =
                o.ai.profiles
                    .as_mut()
                    .expect("with_ai seeds a default profile");
            list[0].base_url = Some(media_base_url);
            o.ai.web.enabled = Some(true);
            o.ai.web.base_url = Some(search_base_url_media);
            o.ai.web.timeout = Some(5);
        })
        .spawn()
        .await;

    // Round 1: main model calls read_url.
    bot.llm.push_tool(ToolChatCompletionResponse::ToolCalls {
        calls: vec![ToolCall {
            id: "call_1".into(),
            name: "read_url".into(),
            arguments: serde_json::json!({
                "url": png_url,
                "instruction": "describe this image",
            }),
            arguments_parse_error: None,
        }],
        reasoning_content: None,
    });
    // Round 2: main model returns final assistant text.
    bot.llm.push_tool_message("Image seen: A small PNG.");

    bot.send("alice", "!ai please look at the picture").await;
    let body = bot.expect_reply(Duration::from_secs(5)).await;
    assert!(
        body.contains("A small PNG."),
        "reply did not contain media answer: {body}"
    );

    // The second round-trip's prior tool result should carry the answer
    // returned by the media sub-agent.
    let calls = bot.llm.tool_calls();
    assert_eq!(calls.len(), 2, "expected two LLM rounds");
    let first_round = calls[1]
        .prior_rounds
        .first()
        .expect("second request includes first round");
    assert_eq!(first_round.results[0].tool_name, "read_url");
    assert!(
        first_round.results[0].content.contains("A small PNG."),
        "tool result: {}",
        first_round.results[0].content
    );

    bot.shutdown().await;

    // Reset the bypass so subsequent tests (if any run in the same process) are
    // not affected. Serial execution means this is belt-and-suspenders.
    twitch_1337::ai::content::client::ssrf_bypass_for_tests(false);
}

/// `ChatSender` strips control characters so a `\r\n` in the model's reply
/// can't split the outgoing IRC PRIVMSG. The fake transport receives the
/// sanitized form on a single line.
#[tokio::test]
async fn ai_response_with_crlf_is_sanitized_to_single_line() {
    let bot = TestBotBuilder::new().with_ai().spawn().await;
    bot.llm.push_tool_message("hello\r\nworld");

    let mut bot = bot;
    bot.send("alice", "!ai ping").await;
    let body = bot.expect_reply(Duration::from_secs(2)).await;
    assert_eq!(body, "hello world");

    bot.shutdown().await;
}

/// A 490-character ASCII agent reply must not go through the 480-byte IRC
/// clamp used for commands and schedules. Utility fallback is the send path
/// here (no mouth configured).
#[tokio::test]
async fn ai_reply_at_char_limit_is_not_byte_clamped() {
    let draft = "a".repeat(490);
    let bot = TestBotBuilder::new().with_ai().spawn().await;
    bot.llm.push_tool_message(&draft);

    let mut bot = bot;
    bot.send("alice", "!ai ping").await;
    let body = bot.expect_reply(Duration::from_secs(2)).await;
    assert_eq!(body, draft);
    assert_eq!(
        bot.llm.tool_calls().len(),
        1,
        "at-limit replies must not trigger a rewrite"
    );

    bot.shutdown().await;
}

/// Over 490 characters: exactly one follow-up turn rewrites the line, on the
/// same conversation (system prompt kept, draft + nudge appended, no tools),
/// and that rewrite is what chat and history see.
#[tokio::test]
async fn overlong_ai_reply_is_rewritten_once() {
    let draft = "x".repeat(491);
    let bot = TestBotBuilder::new()
        .with_ai()
        .with_settings(|o| {
            o.ai.history.length = Some(10);
        })
        .spawn()
        .await;
    bot.llm.push_tool_message(&draft);
    bot.llm.push_tool_message("rewritten short");

    let mut bot = bot;
    bot.send("alice", "!ai ping").await;
    let body = bot.expect_reply(Duration::from_secs(2)).await;
    assert_eq!(body, "rewritten short");
    let calls = bot.llm.tool_calls();
    assert_eq!(calls.len(), 2);
    assert!(bot.llm.chat_calls().is_empty());
    let rewrite = &calls[1];
    assert!(rewrite.tools.is_empty(), "rewrite must not offer tools");
    assert_eq!(
        rewrite.messages[0].content, calls[0].messages[0].content,
        "rewrite must keep the turn's system prompt"
    );
    assert_eq!(rewrite.tail_messages[0].content, draft);

    let snap = bot.primary_history_snapshot().await;
    let bot_entry = snap
        .iter()
        .rev()
        .find(|e| e.source == ChatHistorySource::Bot)
        .expect("bot history entry");
    assert_eq!(bot_entry.text, "rewritten short");

    bot.shutdown().await;
}

fn run_bash_call(script: &str) -> ToolChatCompletionResponse {
    ToolChatCompletionResponse::ToolCalls {
        calls: vec![ToolCall {
            id: "bash_1".into(),
            name: "run_bash".into(),
            arguments: serde_json::json!({ "script": script }),
            arguments_parse_error: None,
        }],
        reasoning_content: None,
    }
}

/// The script output reaches the model as JSON, not chat; Aurora writes the
/// reply. The run charges neither `cooldowns.bash` nor the `!bash` per-user
/// active set: the same viewer's `!bash` right after runs at once.
#[tokio::test]
async fn run_bash_feeds_the_model_and_leaves_bash_admission_alone() {
    let mut bot = TestBotBuilder::new()
        .with_ai()
        .with_settings(|o| o.cooldowns.bash = Some(600))
        .spawn()
        .await;

    bot.llm.push_tool(run_bash_call("echo $((6 * 7))"));
    bot.llm.push_tool_message("Das ergibt 42.");
    bot.send_privmsg_as("alice", "5001", "!ai was ist 6 mal 7?")
        .await;
    assert_eq!(
        bot.expect_reply(Duration::from_secs(5)).await,
        "Das ergibt 42."
    );

    let calls = bot.llm.tool_calls();
    let result = &calls[1].prior_rounds[0].results[0];
    assert_eq!(result.tool_name, "run_bash");
    let v: serde_json::Value = serde_json::from_str(&result.content)
        .unwrap_or_else(|e| panic!("not JSON ({e}): {}", result.content));
    assert_eq!(v["exit_code"], 0);
    assert_eq!(v["stdout"], "42\n");
    assert_eq!(v["truncated"], false);

    bot.send_privmsg_as("alice", "5001", "!bash printf frei")
        .await;
    assert_eq!(bot.expect_reply(Duration::from_secs(5)).await, "frei");

    bot.shutdown().await;
}

/// `run_bash` takes its permit from the same semaphore `!bash` uses: with
/// the only slot held it waits `bash.timeout_ms`, then reports `bash_busy`.
#[tokio::test]
async fn run_bash_reports_busy_while_the_shared_permit_is_held() {
    let mut bot = TestBotBuilder::new()
        .with_ai()
        .with_settings(|o| o.bash.timeout_ms = Some(200))
        .spawn()
        .await;
    let held = bot
        .bash_permits
        .clone()
        .try_acquire_owned()
        .expect("the only permit is free");

    bot.llm.push_tool(run_bash_call("printf hi"));
    bot.llm.push_tool_message("Sandbox ist gerade voll.");
    bot.send("alice", "!ai rechne was").await;
    assert_eq!(
        bot.expect_reply(Duration::from_secs(5)).await,
        "Sandbox ist gerade voll."
    );
    drop(held);

    let calls = bot.llm.tool_calls();
    let result = &calls[1].prior_rounds[0].results[0];
    assert!(
        result.content.starts_with("bash_busy"),
        "got: {}",
        result.content
    );

    bot.shutdown().await;
}
