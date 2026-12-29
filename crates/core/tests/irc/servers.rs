use super::common;

use std::time::Duration;

use common::{TestBot, TestBotBuilder};
use twitch_1337_core::commands::{reply_emotes::msg::COOLDOWN_PREFIX, servers::msg};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

const INSTANCES: &str = include_str!("../../src/amp/fixtures/get_instances.json");

fn json(body: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.as_bytes().to_vec(), "application/json")
}

/// Mock AMP (login + `GetInstances`) and a bot pointed at it. The server is
/// returned so it outlives the test body; `expected_instance_calls` pins how
/// often `GetInstances` may be hit.
async fn spawn_with_amp(expected_instance_calls: u64) -> (MockServer, TestBot) {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/API/Core/Login"))
        .respond_with(json(r#"{"success":true,"sessionID":"s1"}"#))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/API/ADSModule/GetInstances"))
        .respond_with(json(INSTANCES))
        .expect(expected_instance_calls)
        .mount(&server)
        .await;

    let bot = TestBotBuilder::new()
        .with_amp_base_url(server.uri())
        .spawn()
        .await;
    (server, bot)
}

#[tokio::test]
async fn servers_has_per_user_cooldown() {
    let (_server, mut bot) = spawn_with_amp(3).await;

    // An ambiguous name does not start the cooldown.
    bot.send("alice", "!servers vintage").await;
    let reply = bot.expect_reply(Duration::from_secs(2)).await;
    assert!(reply.starts_with(&msg::many("")), "got: {reply}");
    bot.send("alice", "!servers").await;
    let reply = bot.expect_reply(Duration::from_secs(2)).await;
    assert!(reply.starts_with(&msg::online("")), "got: {reply}");
    bot.send("alice", "!servers gregtech").await;
    let reply = bot.expect_reply(Duration::from_secs(2)).await;
    assert!(reply.starts_with(COOLDOWN_PREFIX), "got: {reply}");
    // Other users are not throttled by alice.
    bot.send("bob", "!servers").await;
    let reply = bot.expect_reply(Duration::from_secs(2)).await;
    assert!(reply.starts_with(&msg::online("")), "got: {reply}");

    bot.shutdown().await;
}
