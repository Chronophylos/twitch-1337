use std::sync::Arc;

use async_trait::async_trait;
use secrecy::SecretString;
use serde_json::{Value, json};
use twitch_1337_web::helix::{AccessTokenProvider, HelixClient as _, ReqwestHelixClient};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::helpers;
use helpers::install_crypto;

async fn run_user_moderates_channel(body: Value) -> bool {
    install_crypto();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/helix/moderation/channels"))
        .and(query_param("user_id", "12345"))
        .and(query_param("first", "100"))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .expect(1)
        .mount(&server)
        .await;
    twitch_1337_web::helix::user_moderates_channel(
        &twitch_1337_outbound::client().build().unwrap(),
        &server.uri(),
        "client-id",
        "user-token",
        "12345",
        "100",
        "test ctx",
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn user_moderates_channel_returns_false_when_absent() {
    assert!(
        !run_user_moderates_channel(json!({
            "data": [
                { "broadcaster_id": "200", "broadcaster_login": "bob", "broadcaster_name": "Bob" }
            ]
        }))
        .await
    );
}

struct StaticToken;

#[async_trait]
impl AccessTokenProvider for StaticToken {
    async fn current_access_token(&self) -> eyre::Result<String> {
        Ok("bot-token".to_owned())
    }
}

#[tokio::test]
async fn user_lookup_treats_only_bad_request_as_no_such_user() {
    install_crypto();
    let server = MockServer::start().await;
    for (login, status) in [("alice bob", 400), ("alice", 500)] {
        Mock::given(method("GET"))
            .and(path("/helix/users"))
            .and(query_param("login", login))
            .respond_with(ResponseTemplate::new(status))
            .expect(1)
            .mount(&server)
            .await;
    }
    let client = ReqwestHelixClient::with_base(
        twitch_1337_outbound::client().build().unwrap(),
        SecretString::from("client-id"),
        Arc::new(StaticToken),
        server.uri(),
    );

    assert!(
        client
            .fetch_user_by_login("alice bob")
            .await
            .unwrap()
            .is_none()
    );
    assert!(client.fetch_user_by_login("alice").await.is_err());
}
