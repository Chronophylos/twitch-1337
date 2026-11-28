//! Login → user id through Helix `GET /users?login=`.
//!
//! The Rat resolves recipients with it (and caches the answers itself). The
//! URL carries the login, so transport errors are stored without it
//! (ADR-0018: no recipient login in logs).

use async_trait::async_trait;
use eyre::{Result, WrapErr as _};
use reqwest::StatusCode;
use serde::Deserialize;
use twitch_irc::login::LoginCredentials;

use crate::util::{APP_USER_AGENT, http::SendTraced as _};

const HELIX_BASE: &str = "https://api.twitch.tv/helix";

#[derive(Debug, thiserror::Error)]
pub enum UserLookupError {
    #[error("missing user access token for Helix users")]
    MissingToken,
    #[error("failed to obtain Twitch credentials")]
    Credentials(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("Helix users returned {status}")]
    Api { status: StatusCode },
    /// Transport or decode failure. The URL is stripped: its query is the
    /// login.
    #[error("Helix users request failed")]
    Http(#[source] reqwest::Error),
}

#[async_trait]
pub trait UserLookup: Send + Sync {
    /// The user id of `login`, `None` when no such user exists.
    async fn user_id_by_login(&self, login: &str) -> Result<Option<String>, UserLookupError>;
}

pub struct HelixUserLookup<L>
where
    L: LoginCredentials,
{
    http: reqwest::Client,
    credentials: L,
    client_id: String,
    base: String,
}

impl<L> HelixUserLookup<L>
where
    L: LoginCredentials,
{
    pub fn new(credentials: L, client_id: String) -> Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent(APP_USER_AGENT)
            .build()
            .wrap_err("failed to build Helix users HTTP client")?;
        Ok(Self {
            http,
            credentials,
            client_id,
            base: HELIX_BASE.to_owned(),
        })
    }

    /// Test seam: a Helix base URL other than Twitch's.
    pub fn with_base_url(mut self, base: impl Into<String>) -> Self {
        self.base = base.into();
        self
    }
}

#[derive(Deserialize)]
struct UsersResponse {
    data: Vec<UserRow>,
}

#[derive(Deserialize)]
struct UserRow {
    id: String,
}

#[async_trait]
impl<L> UserLookup for HelixUserLookup<L>
where
    L: LoginCredentials,
    L::Error: std::error::Error + Send + Sync + 'static,
{
    async fn user_id_by_login(&self, login: &str) -> Result<Option<String>, UserLookupError> {
        let credentials = self
            .credentials
            .get_credentials()
            .await
            .map_err(|error| UserLookupError::Credentials(Box::new(error)))?;
        let token = credentials.token.ok_or(UserLookupError::MissingToken)?;

        let response = self
            .http
            .get(format!("{}/users", self.base))
            .query(&[("login", login)])
            .header("Client-Id", &self.client_id)
            .bearer_auth(token)
            .send_traced()
            .await
            .map_err(|error| UserLookupError::Http(error.without_url()))?;

        let status = response.status();
        // Helix answers 400 for a login it considers malformed: no such user.
        if status == StatusCode::BAD_REQUEST {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(UserLookupError::Api { status });
        }
        let users: UsersResponse = response
            .json()
            .await
            .map_err(|error| UserLookupError::Http(error.without_url()))?;
        Ok(users.data.into_iter().next().map(|user| user.id))
    }
}

#[cfg(test)]
mod tests {
    use twitch_irc::login::StaticLoginCredentials;
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn lookup(server: &MockServer) -> HelixUserLookup<StaticLoginCredentials> {
        crate::install_crypto_provider();
        let creds = StaticLoginCredentials::new("bot".into(), Some("token".into()));
        HelixUserLookup::new(creds, "client".into())
            .expect("lookup")
            .with_base_url(server.uri())
    }

    #[tokio::test]
    async fn resolves_known_and_unknown_logins() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/users"))
            .and(query_param("login", "alice"))
            .and(header("Client-Id", "client"))
            .and(header("Authorization", "Bearer token"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({ "data": [{ "id": "42", "login": "alice" }] }),
                ),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/users"))
            .and(query_param("login", "ghost"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "data": [] })),
            )
            .mount(&server)
            .await;

        let lookup = lookup(&server);
        assert_eq!(
            lookup.user_id_by_login("alice").await.expect("alice"),
            Some("42".to_owned())
        );
        assert_eq!(lookup.user_id_by_login("ghost").await.expect("ghost"), None);
    }

    #[tokio::test]
    async fn server_error_is_an_error_without_the_login() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;

        let error = lookup(&server)
            .user_id_by_login("secretlogin")
            .await
            .expect_err("503");
        assert!(matches!(error, UserLookupError::Api { .. }));
        assert!(!format!("{error:?}").contains("secretlogin"));
    }
}
