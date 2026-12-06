//! Finnhub stock client backing `!aktien` and Aurora's `lookup_stock`.
//! `/quote` prices one symbol; `/search` maps a company name to a symbol.
//! The free tier has no top-movers endpoint, so the command quotes a baked
//! pool and ranks it itself. Free tier: US listings only, 60 calls/min.

use std::time::Duration;

use eyre::{Result, WrapErr};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, de::DeserializeOwned};

use crate::APP_USER_AGENT;
use crate::util::http::{BodyError, SendTraced as _, read_capped};

pub const DEFAULT_BASE_URL: &str = "https://finnhub.io/api/v1";
const TIMEOUT: Duration = Duration::from_secs(10);
/// Body cap. A quote is ~150 bytes of JSON, a search answer a few KiB.
const MAX_BODY_BYTES: u64 = 64 * 1024;

/// Why a quote request failed. Every variant is an upstream failure; the
/// command answers all of them with the same chat line, so the cause is for
/// the log only.
#[derive(Debug, thiserror::Error)]
pub enum FinnhubError {
    #[error("finnhub request failed")]
    Request(#[source] reqwest::Error),
    #[error("finnhub returned {0}")]
    Status(reqwest::StatusCode),
    #[error("finnhub response body could not be read")]
    Body(#[source] BodyError),
    #[error("finnhub response did not parse")]
    Parse(#[source] serde_json::Error),
}

/// `/quote` body. Finnhub answers an unknown symbol with 200 and all zeros
/// (`dp` null), so every field is optional.
#[derive(Debug, Deserialize)]
struct WireQuote {
    c: Option<f64>,
    d: Option<f64>,
    dp: Option<f64>,
    h: Option<f64>,
    l: Option<f64>,
    o: Option<f64>,
    pc: Option<f64>,
}

/// A usable quote: a live price and the day's percent change. The other
/// fields are `None` when Finnhub omits them or sends a non-finite value.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Quote {
    pub price: f64,
    pub change_percent: f64,
    pub change: Option<f64>,
    pub open: Option<f64>,
    pub high: Option<f64>,
    pub low: Option<f64>,
    pub previous_close: Option<f64>,
}

impl WireQuote {
    /// `None` unless the quote carries a live price and a finite change.
    fn into_quote(self) -> Option<Quote> {
        let finite = |v: Option<f64>| v.filter(|v| v.is_finite());
        Some(Quote {
            price: self.c.filter(|c| c.is_finite() && *c > 0.0)?,
            change_percent: finite(self.dp)?,
            change: finite(self.d),
            open: finite(self.o),
            high: finite(self.h),
            low: finite(self.l),
            previous_close: finite(self.pc),
        })
    }
}

/// `/search` body: `{count, result: [{description, displaySymbol, symbol, type}]}`.
#[derive(Debug, Deserialize)]
struct WireSearch {
    #[serde(default)]
    result: Vec<WireHit>,
}

#[derive(Debug, Deserialize)]
struct WireHit {
    #[serde(default)]
    description: String,
    symbol: String,
    #[serde(default, rename = "type")]
    kind: String,
}

/// A search hit the free tier can quote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHit {
    pub symbol: String,
    /// Company name as Finnhub spells it (e.g. `NVIDIA CORP`); may be empty.
    pub description: String,
}

pub struct FinnhubClient {
    http: reqwest::Client,
    base_url: String,
    api_key: SecretString,
}

impl FinnhubClient {
    pub fn new(api_key: SecretString) -> Result<Self> {
        Ok(Self {
            http: http_client()?,
            base_url: DEFAULT_BASE_URL.to_owned(),
            api_key,
        })
    }

    /// Test hook: custom base URL (e.g. wiremock). Caller supplies the HTTP
    /// client; production [`Self::new`] uses [`http_client`].
    pub fn with_base_url(
        http: reqwest::Client,
        base_url: impl Into<String>,
        api_key: SecretString,
    ) -> Self {
        Self {
            http,
            base_url: base_url.into(),
            api_key,
        }
    }

    /// The day's quote for `symbol`. `Ok(None)` when Finnhub has no usable
    /// quote: an unknown symbol or one without data (all zeros), or a symbol
    /// the key's plan may not read (403, e.g. a non-US listing on the free
    /// tier).
    pub async fn quote(&self, symbol: &str) -> Result<Option<Quote>, FinnhubError> {
        let wire: Option<WireQuote> = self.get("quote", &[("symbol", symbol)]).await?;
        Ok(wire.and_then(WireQuote::into_quote))
    }

    /// First US common stock or ADR matching `query` (name, symbol, ISIN).
    /// Foreign listings carry a `.` suffix (`BMW.DE`) the free tier cannot
    /// quote, so they are skipped like warrants and funds.
    pub async fn search(&self, query: &str) -> Result<Option<SearchHit>, FinnhubError> {
        let wire: Option<WireSearch> = self
            .get("search", &[("q", query), ("exchange", "US")])
            .await?;
        Ok(wire.into_iter().flat_map(|w| w.result).find_map(|hit| {
            (matches!(hit.kind.as_str(), "Common Stock" | "ADR") && !hit.symbol.contains('.'))
                .then_some(SearchHit {
                    symbol: hit.symbol,
                    description: hit.description,
                })
        }))
    }

    /// GET `{base}/{endpoint}`. `Ok(None)` on 403: the plan may not read it.
    async fn get<T: DeserializeOwned>(
        &self,
        endpoint: &str,
        query: &[(&str, &str)],
    ) -> Result<Option<T>, FinnhubError> {
        let url = format!("{}/{endpoint}", self.base_url.trim_end_matches('/'));
        let resp = self
            .http
            .get(url)
            .header("X-Finnhub-Token", self.api_key.expose_secret())
            .query(query)
            .send_traced()
            .await
            .map_err(FinnhubError::Request)?;

        let status = resp.status();
        if status == reqwest::StatusCode::FORBIDDEN {
            tracing::debug!(endpoint, "finnhub denied the request for this plan");
            return Ok(None);
        }
        if !status.is_success() {
            return Err(FinnhubError::Status(status));
        }

        let body = read_capped(resp, MAX_BODY_BYTES)
            .await
            .map_err(FinnhubError::Body)?;
        serde_json::from_slice(&body)
            .map(Some)
            .map_err(FinnhubError::Parse)
    }
}

/// The key rides in the custom `X-Finnhub-Token` header, which reqwest does
/// not strip on a cross-host redirect. Finnhub answers `/quote` and `/search`
/// directly, so redirects are refused.
fn http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(APP_USER_AGENT)
        .timeout(TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .wrap_err("failed to build finnhub HTTP client")
}

#[cfg(test)]
mod tests {
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{header, method, path, query_param},
    };

    use super::*;

    fn client(server: &MockServer) -> FinnhubClient {
        crate::install_crypto_provider();
        FinnhubClient::with_base_url(
            reqwest::Client::new(),
            server.uri(),
            SecretString::new("key".into()),
        )
    }

    #[tokio::test]
    async fn quote_sends_token_header_and_parses() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/quote"))
            .and(query_param("symbol", "NVDA"))
            .and(header("X-Finnhub-Token", "key"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                r#"{"c":181.5,"d":7.3,"dp":4.19,"h":182,"l":175,"o":176,"pc":174.2,"t":1763650000}"#,
            ))
            .expect(1)
            .mount(&server)
            .await;
        let quote = client(&server).quote("NVDA").await.expect("ok");
        assert_eq!(
            quote,
            Some(Quote {
                price: 181.5,
                change_percent: 4.19,
                change: Some(7.3),
                open: Some(176.0),
                high: Some(182.0),
                low: Some(175.0),
                previous_close: Some(174.2),
            })
        );
    }

    #[tokio::test]
    async fn search_skips_foreign_listings_and_non_stocks() {
        let server = MockServer::start().await;
        Mock::given(path("/search"))
            .and(query_param("q", "porsche"))
            .and(query_param("exchange", "US"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                r#"{"count":4,"result":[
                    {"description":"PORSCHE AG","displaySymbol":"P911.DE","symbol":"P911.DE","type":"Common Stock"},
                    {"description":"PORSCHE WARRANT","displaySymbol":"POAHW","symbol":"POAHW","type":"Warrant"},
                    {"description":"PORSCHE AUTOMOBIL-UNSP ADR","displaySymbol":"POAHY","symbol":"POAHY","type":"ADR"},
                    {"description":"OTHER","displaySymbol":"OTHR","symbol":"OTHR","type":"Common Stock"}
                ]}"#,
            ))
            .mount(&server)
            .await;
        Mock::given(path("/search"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"count":0,"result":[]}"#))
            .mount(&server)
            .await;
        let c = client(&server);
        assert_eq!(
            c.search("porsche").await.expect("ok"),
            Some(SearchHit {
                symbol: "POAHY".into(),
                description: "PORSCHE AUTOMOBIL-UNSP ADR".into(),
            })
        );
        assert_eq!(c.search("nothing").await.expect("ok"), None);
    }

    #[tokio::test]
    async fn zero_quote_and_forbidden_symbol_are_none() {
        let server = MockServer::start().await;
        Mock::given(path("/quote"))
            .and(query_param("symbol", "NOPE"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(
                    r#"{"c":0,"d":null,"dp":null,"h":0,"l":0,"o":0,"pc":0,"t":0}"#,
                ),
            )
            .mount(&server)
            .await;
        Mock::given(path("/quote"))
            .and(query_param("symbol", "SAP.DE"))
            .respond_with(
                ResponseTemplate::new(403)
                    .set_body_string(r#"{"error":"You don't have access to this resource."}"#),
            )
            .mount(&server)
            .await;
        let c = client(&server);
        assert_eq!(c.quote("NOPE").await.expect("ok"), None);
        assert_eq!(c.quote("SAP.DE").await.expect("ok"), None);
    }

    #[tokio::test]
    async fn rate_limit_is_an_error() {
        let server = MockServer::start().await;
        Mock::given(path("/quote"))
            .respond_with(ResponseTemplate::new(429))
            .mount(&server)
            .await;
        let err = client(&server).quote("GME").await.expect_err("429");
        assert!(
            matches!(err, FinnhubError::Status(s) if s == reqwest::StatusCode::TOO_MANY_REQUESTS),
            "{err:?}"
        );
    }
}
