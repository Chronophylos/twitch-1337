use super::common;

use std::time::Duration;

use common::TestBotBuilder;
use llm::{Role, ToolCall, ToolChatCompletionResponse};
use twitch_1337::settings::ai::AiProfile;
use twitch_1337::settings::provider::AiProvider;
use twitch_1337_core as twitch_1337;
use twitch_1337_data::prompts;
use wiremock::matchers::{any, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn profile(name: &str, model: &str) -> AiProfile {
    AiProfile {
        name: name.into(),
        key: Some("test".into()),
        // Not OpenRouter: see `TestBotBuilder::with_ai`.
        provider: AiProvider::OpenAiCompatible,
        base_url: Some("http://127.0.0.1:1".into()),
        model: model.into(),
        timeout: 30,
        reasoning_effort: None,
        service_tier: None,
        ..Default::default()
    }
}

#[tokio::test]
async fn ai_reply_includes_parent_message() {
    let bot = TestBotBuilder::new()
        .with_ai()
        .with_settings(|o| {
            o.ai.history.length = Some(0);
        })
        .spawn()
        .await;
    bot.llm.push_tool_message("Nein, das ist Quatsch.");

    let mut bot = bot;
    bot.send_reply("alice", "!ai stimmt das", "bob", "Die Erde ist flach")
        .await;

    let body = bot.expect_reply(Duration::from_secs(2)).await;
    assert_eq!(body, "Nein, das ist Quatsch.");

    let calls = bot.llm.tool_calls();
    assert_eq!(calls.len(), 1, "expected exactly one LLM call");
    let user_message = calls[0]
        .messages
        .iter()
        .find(|message| message.role == Role::User)
        .expect("request has a user message");
    assert!(user_message.content.contains("stimmt das"));
    assert!(user_message.content.contains("Die Erde ist flach"));
    assert!(user_message.content.contains("bob"));

    bot.shutdown().await;
}

#[tokio::test]
async fn grok_reply_with_leading_mention_triggers_alias() {
    let bot = TestBotBuilder::new()
        .with_ai()
        .with_settings(|o| {
            o.ai.history.length = Some(0);
        })
        .spawn()
        .await;
    bot.llm.push_tool_message("Nein, Chat, das ist Quatsch.");

    let mut bot = bot;
    bot.send_reply(
        "alice",
        "@bob @grok stimmt das",
        "bob",
        "Die Erde ist flach",
    )
    .await;

    let body = bot.expect_reply(Duration::from_secs(2)).await;
    assert_eq!(body, "Nein, Chat, das ist Quatsch.");

    let calls = bot.llm.tool_calls();
    assert_eq!(calls.len(), 1, "expected exactly one LLM call");
    let user_message = calls[0]
        .messages
        .iter()
        .find(|message| message.role == Role::User)
        .expect("request has a user message");
    assert!(user_message.content.contains("stimmt das"));
    assert!(user_message.content.contains("Replied-to author: bob"));
    assert!(
        user_message
            .content
            .contains("Replied-to message: Die Erde ist flach")
    );

    bot.shutdown().await;
}

#[tokio::test]
async fn grok_empty_reply_with_leading_mention_uses_default_instruction() {
    let bot = TestBotBuilder::new()
        .with_ai()
        .with_settings(|o| {
            o.ai.history.length = Some(0);
        })
        .spawn()
        .await;
    bot.llm.push_tool_message("Kurz: nein.");

    let mut bot = bot;
    bot.send_reply("alice", "@bob @grok", "bob", "Berlin liegt auf dem Mond")
        .await;

    let body = bot.expect_reply(Duration::from_secs(2)).await;
    assert_eq!(body, "Kurz: nein.");

    let calls = bot.llm.tool_calls();
    assert_eq!(calls.len(), 1, "expected exactly one LLM call");
    let user_message = calls[0]
        .messages
        .iter()
        .find(|message| message.role == Role::User)
        .expect("request has a user message");
    assert!(
        user_message
            .content
            .contains("Replied-to message: Berlin liegt auf dem Mond")
    );

    bot.shutdown().await;
}

#[tokio::test]
async fn grok_strips_visible_reasoning_prefix_from_response() {
    let bot = TestBotBuilder::new()
        .with_ai()
        .with_settings(|o| {
            o.ai.history.length = Some(0);
        })
        .spawn()
        .await;
    bot.llm.push_tool_message("thought test_channel|Hallo Chat");

    let mut bot = bot;
    bot.send("alice", "@grok sag hallo").await;

    let body = bot.expect_reply(Duration::from_secs(2)).await;
    assert_eq!(body, "Hallo Chat");

    bot.shutdown().await;
}

#[tokio::test]
async fn grok_uses_web_tools_when_enabled() {
    let search = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": [
                {
                    "title": "Berlin weather",
                    "url": "https://example.com/berlin-weather",
                    "content": "Berlin hat heute keine 40 Grad",
                    "engine": "test"
                }
            ]
        })))
        .mount(&search)
        .await;

    let search_base_url = format!("{}/search", search.uri());
    let bot = TestBotBuilder::new()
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
            id: "ws1".into(),
            name: "web_search".into(),
            arguments: serde_json::json!({
                "query": "Berlin Temperatur heute",
                "objective": "Ist es in Berlin heute 40 Grad?",
            }),
            arguments_parse_error: None,
        }],
        reasoning_content: None,
    });
    bot.llm.push_tool_message("Web sagt: nope.");

    let mut bot = bot;
    bot.send_reply(
        "alice",
        "@grok stimmt das aktuell",
        "bob",
        "Berlin hat heute 40 Grad",
    )
    .await;

    let body = bot.expect_reply(Duration::from_secs(2)).await;
    assert_eq!(body, "Web sagt: nope.");

    let calls = bot.llm.tool_calls();
    assert_eq!(calls.len(), 2, "search round, then the answer");
    // Only the opening call is forced; otherwise the model could never answer.
    assert_eq!(calls[0].required_tool.as_deref(), Some("web_search"));
    assert_eq!(calls[1].required_tool, None);
    let search_result = &calls[1].prior_rounds[0].results[0];
    assert!(
        search_result
            .content
            .contains("Berlin hat heute keine 40 Grad"),
        "web result: {}",
        search_result.content
    );
    let user_message = calls[0]
        .messages
        .iter()
        .find(|message| message.role == Role::User)
        .expect("request has a user message");
    assert!(user_message.content.contains("Berlin hat heute 40 Grad"));
    assert!(user_message.content.contains("stimmt das aktuell"));

    bot.shutdown().await;
}

#[tokio::test]
async fn grok_uses_its_own_profile_model_effort_and_tier() {
    let bot = TestBotBuilder::new()
        .with_ai()
        .with_settings(|o| {
            o.ai.history.length = Some(0);
            let mut grok = profile("grok", "x-ai/grok-4");
            grok.reasoning_effort = Some("high".into());
            grok.service_tier = Some("flex".into());
            o.ai.profiles = Some(vec![profile("default", "test-model"), grok]);
            o.ai.grok.profile = Some(Some("grok".into()));
        })
        .spawn()
        .await;
    bot.llm.push_tool_message("ok");
    bot.llm.push_tool_message("ok");

    let mut bot = bot;
    bot.send("alice", "@grok sag hallo").await;
    let _ = bot.expect_reply(Duration::from_secs(2)).await;
    // Different speaker sidesteps the per-user cooldown.
    bot.send("bob", "!ai sag hallo").await;
    let _ = bot.expect_reply(Duration::from_secs(2)).await;

    let calls = bot.llm.tool_calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].model, "x-ai/grok-4");
    assert_eq!(calls[0].reasoning_effort.as_deref(), Some("high"));
    assert_eq!(calls[0].service_tier.as_deref(), Some("flex"));
    assert_eq!(
        calls[1].model, "test-model",
        "!ai must ignore grok's profile"
    );

    // The resolved model reaches grok's System core prompt
    // (`{{ model.display }}` / `{{ model.id }}`).
    let system = calls[0]
        .messages
        .iter()
        .find(|m| m.role == Role::System)
        .expect("system message");
    assert!(
        system.content.contains("x-ai/grok-4"),
        "expected resolved model in grok's system prompt; got: {}",
        system.content
    );

    bot.shutdown().await;
}

/// Run a `@grok` turn then an `!ai` turn and return each request's tool names.
/// Chat history is off unless `builder` sets its length.
async fn grok_and_aurora_tools(builder: TestBotBuilder) -> (Vec<String>, Vec<String>) {
    let mut bot = builder
        .with_ai()
        .with_settings(|o| {
            o.ai.history.length.get_or_insert(0);
        })
        .spawn()
        .await;
    bot.llm.push_tool_message("checked");
    bot.llm.push_tool_message("ok");

    bot.send("alice", "@grok check this").await;
    let _ = bot.expect_reply(Duration::from_secs(2)).await;
    // Different speaker sidesteps the per-user cooldown, so this second turn
    // reaches the LLM.
    bot.send("bob", "!ai sag hallo").await;
    let _ = bot.expect_reply(Duration::from_secs(2)).await;

    let calls = bot.llm.tool_calls();
    let names =
        |i: usize| -> Vec<String> { calls[i].tools.iter().map(|t| t.name.clone()).collect() };
    let tools = (names(0), names(1));
    bot.shutdown().await;
    tools
}

#[tokio::test]
async fn grok_user_message_has_a_manifest_not_memory_bodies() {
    // The distinctive string only ever lives in alice's user-file BODY. If it
    // shows up in any message, grok injected a body instead of just
    // listing the path — which is the whole thing this design forbids. Testing
    // for the body text (not the "<<<FILE" fence marker) avoids a false collision
    // with grok/core.md, which documents the fence format with its own example.
    const BODY_MARKER: &str = "user-body-marker-do-not-inject";

    let mut bot = TestBotBuilder::new()
        .with_ai()
        .with_settings(|o| {
            o.ai.history.length = Some(0);
        })
        .spawn()
        .await;

    // Turn 1: seed user 22222's own file with the marker body. 22222 is the id
    // that send_reply stamps as the reply parent, so turn 2 will pull this file
    // into grok's manifest via reply-target scoping.
    bot.llm.push_tool(ToolChatCompletionResponse::ToolCalls {
        calls: vec![ToolCall {
            id: "wf1".into(),
            name: "write_file".into(),
            arguments: serde_json::json!({
                "path": "users/22222.md",
                "body": BODY_MARKER,
            }),
            arguments_parse_error: None,
        }],
        reasoning_content: None,
    });
    bot.llm
        .push_tool(ToolChatCompletionResponse::Message("seeded".into()));
    bot.send_privmsg_as("victim", "22222", "!ai remember this")
        .await;
    let _ = bot.expect_reply(Duration::from_secs(2)).await;

    let deadline = tokio::time::Instant::now() + common::GENEROUS_WAIT;
    loop {
        if bot
            .read_memory_file("users/22222.md")
            .await
            .contains(BODY_MARKER)
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "users/22222.md never received the seeded body"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // Turn 2: a different user (bob, dodging the per-user cooldown) replies to
    // user 22222 via @grok. The reply target's file is now in manifest scope.
    bot.llm.push_tool_message("checked");
    bot.send_reply(
        "bob",
        "@grok is the earth flat",
        "victim",
        "the earth is flat",
    )
    .await;
    let _ = bot.expect_reply(Duration::from_secs(2)).await;

    let calls = bot.llm.tool_calls();
    let messages = &calls.last().expect("at least one call").messages;
    let user = messages
        .iter()
        .find(|m| m.role == Role::User)
        .expect("request has a user message");

    assert!(user.content.contains("## Memory index"));
    assert!(user.content.contains("users/22222.md"));
    assert!(
        messages.iter().all(|m| !m.content.contains(BODY_MARKER)),
        "grok's prompt must list the path but never inject the body"
    );

    bot.shutdown().await;
}

/// Every tool each agent gets with every backend configured, in request order.
/// The order is part of the prompt-cache prefix. Aurora has memory bodies
/// injected, so a `read_memory` round-trip would be waste; Grok is the neutral
/// fact-checker and gets no tarot or package tools.
///
/// Also checks the names prompt blocks ask for (`"web_search" in tools`): a
/// misspelled one would hide its section without an error.
#[tokio::test]
async fn every_tool_is_offered_in_a_fixed_order_per_agent() {
    let (grok, aurora) = grok_and_aurora_tools(
        TestBotBuilder::new()
            .with_dhl_base_url("http://127.0.0.1:1")
            .with_finnhub_base_url("http://127.0.0.1:1")
            .with_emote_tracker()
            .with_settings(|o| {
                o.ai.history.length = Some(10);
                o.ai.chat_logs.enabled = Some(true);
                o.ai.chat_logs.base_url = Some("http://127.0.0.1:1".into());
                o.ai.web.enabled = Some(true);
                o.ai.web.base_url = Some("http://127.0.0.1:1/search".into());
                o.ai.emotes.enabled = Some(true);
            }),
    )
    .await;

    assert_eq!(
        aurora,
        [
            "write_file",
            "write_scratch",
            "delete_scratch",
            "list_commands",
            "search_external_commands",
            "draw_tarot",
            "plan_flight",
            "search_packages",
            "lookup_network",
            "run_bash",
            "set_reminder",
            "run_command",
            "track_flight",
            "untrack_flight",
            "set_flight_ping",
            "list_tracked_flights",
            "track_shipment",
            "lookup_stock",
            "web_search",
            "read_url",
            "search_emotes",
            "emote_stats",
            "search_chat",
            "search_chat_archive",
        ]
    );
    assert_eq!(
        grok,
        [
            "read_memory",
            "list_commands",
            "web_search",
            "read_url",
            "search_emotes",
            "emote_stats",
            "search_chat",
            "search_chat_archive",
        ]
    );

    let bodies = prompts::PRESET_FILES
        .iter()
        .map(|(_, body)| *body)
        .chain([prompts::PRESET]);
    let mut checked = 0;
    for tag in bodies.flat_map(|body| body.split("{%").skip(1)) {
        let tag = tag.split("%}").next().unwrap();
        for (at, _) in tag.match_indices(" in tools") {
            let name = tag[..at]
                .trim_end_matches(" not")
                .strip_suffix('"')
                .and_then(|quoted| quoted.rsplit('"').next())
                .unwrap_or_else(|| panic!("not a quoted tool name: {tag}"));
            assert!(
                aurora.iter().chain(&grok).any(|tool| tool == name),
                "no tool is called {name}: {tag}"
            );
            checked += 1;
        }
    }
    assert!(checked > 0, "no prompt block asks for a tool");
}

/// An unconfigured backend (no DHL or Finnhub key, closed emote tracker) must
/// hide its tool entirely rather than register one that always fails.
#[tokio::test]
async fn backend_tools_are_absent_when_unconfigured() {
    let (grok, aurora) = grok_and_aurora_tools(TestBotBuilder::new()).await;

    for tool in ["track_shipment", "lookup_stock", "emote_stats"] {
        assert!(!grok.iter().any(|t| t == tool), "grok {tool}: {grok:?}");
        assert!(
            !aurora.iter().any(|t| t == tool),
            "aurora {tool}: {aurora:?}"
        );
    }
}

/// Grok is never offered these tools, so a model that emits one anyway gets
/// `unknown_tool` back and nothing runs: no lookup, no command, no Reminder.
#[tokio::test]
async fn grok_cannot_call_an_aurora_only_tool() {
    let backend = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(500))
        .mount(&backend)
        .await;

    let mut bot = TestBotBuilder::new()
        .with_dhl_base_url(backend.uri())
        .with_finnhub_base_url(backend.uri())
        .with_ai()
        .with_settings(|o| {
            o.ai.history.length = Some(0);
        })
        .spawn()
        .await;
    let forged = [
        (
            "track_shipment",
            serde_json::json!({ "tracking_number": "00340434161094042557" }),
        ),
        ("lookup_stock", serde_json::json!({ "query": "NVDA" })),
        (
            "run_command",
            serde_json::json!({ "command": "!remind me in 5m Tee" }),
        ),
        (
            "set_reminder",
            serde_json::json!({ "target": "alice", "text": "Tee" }),
        ),
        ("run_bash", serde_json::json!({ "script": "echo hi" })),
    ];
    bot.llm.push_tool(ToolChatCompletionResponse::ToolCalls {
        calls: forged
            .iter()
            .map(|(name, arguments)| ToolCall {
                id: format!("{name}_1"),
                name: (*name).into(),
                arguments: arguments.clone(),
                arguments_parse_error: None,
            })
            .collect(),
        reasoning_content: None,
    });
    bot.llm.push_tool_message("geht nicht");

    bot.send_privmsg_as("alice", "5001", "@grok mach mal alles")
        .await;
    assert_eq!(bot.expect_reply(Duration::from_secs(2)).await, "geht nicht");

    let calls = bot.llm.tool_calls();
    let results = &calls
        .last()
        .expect("a follow-up round")
        .prior_rounds
        .last()
        .expect("the forged round")
        .results;
    let results: Vec<_> = results
        .iter()
        .map(|r| (r.tool_name.as_str(), r.content.as_str()))
        .collect();
    let refused = forged.each_ref().map(|(name, _)| (*name, "unknown_tool"));
    assert_eq!(results, refused);
    assert!(
        backend
            .received_requests()
            .await
            .unwrap_or_default()
            .is_empty(),
        "no lookup may leave a grok turn"
    );
    assert!(bot.reminders.list("5001").await.is_empty());

    bot.shutdown().await;
}
