use super::common;

use std::time::Duration;

use common::TestBotBuilder;
use twitch_1337_core::commands::{aktien, reply_emotes};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path, query_param},
};

const TIMEOUT: Duration = Duration::from_secs(5);

fn quote(c: f64, dp: Option<f64>) -> ResponseTemplate {
    let dp = dp.map_or("null".to_owned(), |dp| dp.to_string());
    ResponseTemplate::new(200).set_body_string(format!(
        r#"{{"c":{c},"d":null,"dp":{dp},"h":0,"l":0,"o":0,"pc":0,"t":0}}"#
    ))
}

/// The provider timeout is longer than the shutdown drain window.
#[tokio::test]
async fn shutdown_drops_a_stalled_quote_lookup() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(quote(1.0, None).set_delay(Duration::from_secs(600)))
        .mount(&server)
        .await;
    let bot = TestBotBuilder::new()
        .with_finnhub_base_url(server.uri())
        .spawn()
        .await;
    bot.send("alice", "!aktien NVDA").await;
    while server.received_requests().await.unwrap().is_empty() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    bot.shutdown().await;
}

#[tokio::test]
async fn stocks_alias_replies_with_the_picks() {
    let server = MockServer::start().await;
    for (symbol, dp) in [("NVDA", 4.19), ("GME", 3.08), ("SAP", -5.3), ("AAPL", 0.4)] {
        Mock::given(method("GET"))
            .and(path("/quote"))
            .and(query_param("symbol", symbol))
            .respond_with(quote(100.0, Some(dp)))
            .with_priority(1)
            .mount(&server)
            .await;
    }
    // The rest of the baked pool has no data.
    Mock::given(method("GET"))
        .and(path("/quote"))
        .respond_with(quote(0.0, None))
        .mount(&server)
        .await;

    let mut bot = TestBotBuilder::new()
        .with_finnhub_base_url(server.uri())
        .spawn()
        .await;

    bot.send("alice", "!stocks").await;
    let reply = bot.expect_reply(TIMEOUT).await;
    assert_eq!(
        reply,
        aktien::msg::picks("NVDA", "+4,2%", "GME", "+3,1%", "SAP", "-5,3%")
    );

    bot.send("alice", "!aktien").await;
    let reply = bot.expect_reply(TIMEOUT).await;
    assert!(
        reply.starts_with(reply_emotes::msg::COOLDOWN_PREFIX),
        "got: {reply}"
    );

    bot.shutdown().await;
}

#[tokio::test]
async fn argument_quotes_that_one_stock() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/quote"))
        .and(query_param("symbol", "PLTR"))
        .respond_with(quote(150.0, Some(-2.0)))
        .expect(1)
        .mount(&server)
        .await;

    let mut bot = TestBotBuilder::new()
        .with_finnhub_base_url(server.uri())
        .spawn()
        .await;

    bot.send("alice", "!aktien pltr").await;
    let reply = bot.expect_reply(TIMEOUT).await;
    assert_eq!(reply, aktien::msg::single("PLTR", "150,00", "-2,0%", true));

    bot.shutdown().await;
}
