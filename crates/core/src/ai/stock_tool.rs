//! On-demand `lookup_stock` chat-turn tool: one stock's day quote from
//! Finnhub. The free tier quotes US listings only, so [`lookup`] tries a German
//! name with a known US listing, then the input as a ticker, then symbol search.
//!
//! Offered to Aurora only when `[finnhub]` is configured; Grok never gets it.
//! No per-tool settings toggle; adding or removing `[finnhub]` needs a bot
//! restart.

use std::sync::Arc;

use async_trait::async_trait;
use llm::{ToolCall, ToolDefinition, ToolResultMessage};
use serde::Deserialize;
use serde_json::json;

use crate::ai::toolbox::{
    AiTool, Audience, Limit, OnShutdown, ToolRules, TurnScope, ViewerToolInfo,
};
use crate::finnhub::{FinnhubClient, FinnhubError, Quote};

/// User-facing wording for this module.
pub mod msg {
    pub const NOT_FOUND: &str = "keine an einer US-Börse notierte Aktie oder ADR gefunden, \
        oder Finnhub hat gerade keinen Kurs dafür";
}

pub const LOOKUP_STOCK_TOOL_NAME: &str = "lookup_stock";

/// German names and the US listing or ADR that stands in for them.
const US_LISTINGS: &[(&str, &str)] = &[
    ("Siemens", "SIEGY"),
    ("Allianz", "ALIZY"),
    ("Telekom", "DTEGY"),
    ("Mercedes", "MBGYY"),
    ("BMW", "BMWYY"),
    ("VW", "VWAGY"),
    ("Bayer", "BAYRY"),
    ("BASF", "BASFY"),
    ("Adidas", "ADDYY"),
    ("Infineon", "IFNNY"),
    ("Rheinmetall", "RNMBY"),
    ("Deutsche Bank", "DB"),
];

/// Longer input is not a stock name; it never reaches Finnhub.
const MAX_QUERY_CHARS: usize = 40;
/// Longest input still tried as a ticker before searching.
const MAX_TICKER_CHARS: usize = 10;

/// One stock resolved by [`lookup`].
#[derive(Debug, Clone, PartialEq)]
struct Lookup {
    symbol: String,
    /// [`US_LISTINGS`] name or Finnhub's company name; `None` for a bare ticker hit.
    name: Option<String>,
    quote: Quote,
}

#[derive(Debug, thiserror::Error)]
enum LookupError {
    #[error("no quotable stock matches the query")]
    NotFound,
    #[error("finnhub lookup failed")]
    Upstream(#[source] FinnhubError),
}

/// Keeps what a stock name can contain and collapses whitespace.
fn normalize_query(raw: &str) -> String {
    let kept: String = raw
        .chars()
        .filter(|c| c.is_alphanumeric() || c.is_whitespace() || matches!(c, '.' | '-' | '&'))
        .collect();
    kept.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Resolve `raw` to one quoted stock: a name in [`US_LISTINGS`], else the
/// input as a ticker when it is one token of `A–Z0–9.-`, else the first US
/// stock or ADR from symbol search. A direct hit without a usable quote
/// still falls through to search.
async fn lookup(finnhub: &FinnhubClient, raw: &str) -> Result<Lookup, LookupError> {
    let query = normalize_query(raw);
    if query.is_empty() || query.chars().count() > MAX_QUERY_CHARS {
        return Err(LookupError::NotFound);
    }
    let listing = US_LISTINGS
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(&query));
    let direct = if let Some((name, symbol)) = listing {
        Some(((*symbol).to_owned(), Some((*name).to_owned())))
    } else if query.len() <= MAX_TICKER_CHARS
        && query
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
    {
        Some((query.to_ascii_uppercase(), None))
    } else {
        None
    };
    if let Some((symbol, name)) = direct
        && let Some(quote) = finnhub
            .quote(&symbol)
            .await
            .map_err(LookupError::Upstream)?
    {
        return Ok(Lookup {
            symbol,
            name,
            quote,
        });
    }
    let hit = finnhub
        .search(&query)
        .await
        .map_err(LookupError::Upstream)?
        .ok_or(LookupError::NotFound)?;
    let quote = finnhub
        .quote(&hit.symbol)
        .await
        .map_err(LookupError::Upstream)?
        .ok_or(LookupError::NotFound)?;
    Ok(Lookup {
        name: (!hit.description.is_empty()).then_some(hit.description),
        symbol: hit.symbol,
        quote,
    })
}

pub(crate) struct StockTool(pub Arc<FinnhubClient>);

#[async_trait]
impl AiTool for StockTool {
    fn definition(&self) -> ToolDefinition {
        lookup_stock_tool()
    }

    fn rules(&self) -> ToolRules {
        ToolRules {
            audience: Audience::Aurora,
            needs_viewer: false,
            // Each call costs up to three Finnhub requests against the 60
            // calls/min free tier.
            limit: Limit::PerTurn(3),
            on_shutdown: OnShutdown::Drop,
            public: Some(ViewerToolInfo {
                display_name: "Aktienkurs",
                description: "Zeigt Tageskurs und Veränderung einer an einer US-Börse notierten Aktie oder ADR.",
                example: "!ai Wie steht die Nvidia-Aktie heute?",
            }),
        }
    }

    async fn run(&self, call: &ToolCall, _: &TurnScope<'_>) -> String {
        execute_lookup_stock(&self.0, call).await.content
    }
}

#[derive(Debug, Deserialize)]
struct LookupStockArgs {
    query: String,
}

pub fn lookup_stock_tool() -> ToolDefinition {
    ToolDefinition {
        name: LOOKUP_STOCK_TOOL_NAME.into(),
        description: "Schlag den aktuellen Tageskurs einer Aktie nach (Finnhub). Nutz das bei \
            Fragen wie „wie steht Nvidia?“ oder „was macht die Rheinmetall-Aktie heute?“. \
            Liefert Symbol, Name, Kurs, Veränderung absolut und in Prozent, Eröffnung, \
            Tageshoch, Tagestief und Vortagesschluss, alles in USD. Nur US-Börsennotierungen: \
            deutsche Werte kommen über ihre US-ADRs (Siemens → SIEGY), daher der Dollarkurs. \
            not_found heißt: keine passende US-Aktie oder gerade kein Kurs. Nenn nie einen Kurs, \
            den das Tool nicht geliefert hat."
            .into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Ticker (NVDA) oder Firmenname (Nvidia, Siemens, Deutsche Bank).",
                }
            },
            "required": ["query"]
        }),
    }
}

pub async fn execute_lookup_stock(finnhub: &FinnhubClient, call: &ToolCall) -> ToolResultMessage {
    let args = match call.parse_args::<LookupStockArgs>() {
        Ok(a) => a,
        Err(e) => {
            return ToolResultMessage::for_call(
                call,
                json!({ "error": "invalid_arguments", "details": e.to_string() }).to_string(),
            );
        }
    };
    let body = match lookup(finnhub, &args.query).await {
        Ok(found) => {
            let q = found.quote;
            json!({
                "symbol": found.symbol,
                "name": found.name,
                "currency": "USD",
                "price": q.price,
                "change": q.change,
                "change_percent": q.change_percent,
                "open": q.open,
                "high": q.high,
                "low": q.low,
                "previous_close": q.previous_close,
            })
        }
        Err(LookupError::NotFound) => json!({ "error": "not_found", "details": msg::NOT_FOUND }),
        Err(error @ LookupError::Upstream(_)) => {
            tracing::warn!(?error, "lookup_stock failed");
            json!({ "error": "upstream_error" })
        }
    };
    ToolResultMessage::for_call(call, body.to_string())
}

#[cfg(test)]
mod tests {
    use secrecy::SecretString;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path, query_param},
    };

    use super::*;

    fn client(server: &MockServer) -> FinnhubClient {
        crate::install_crypto_provider();
        FinnhubClient::with_base_url(
            twitch_1337_outbound::client().build().unwrap(),
            server.uri(),
            SecretString::new("key".into()),
        )
    }

    fn quote(c: f64, dp: Option<f64>) -> ResponseTemplate {
        let dp = dp.map_or("null".to_owned(), |dp| dp.to_string());
        ResponseTemplate::new(200).set_body_string(format!(
            r#"{{"c":{c},"d":null,"dp":{dp},"h":0,"l":0,"o":0,"pc":0,"t":0}}"#
        ))
    }

    async fn mount(server: &MockServer, symbol: &str, response: ResponseTemplate) {
        Mock::given(method("GET"))
            .and(path("/quote"))
            .and(query_param("symbol", symbol))
            .respond_with(response)
            .expect(1)
            .mount(server)
            .await;
    }

    async fn mount_search(server: &MockServer, q: &str, body: &str) {
        Mock::given(path("/search"))
            .and(query_param("q", q))
            .respond_with(ResponseTemplate::new(200).set_body_string(body.to_owned()))
            .expect(1)
            .mount(server)
            .await;
    }

    /// Any request a case does not mount answers 404, which fails the lookup,
    /// so each case also pins which requests it makes.
    #[tokio::test]
    async fn lookup_resolves_german_names_tickers_and_search_hits() {
        let server = MockServer::start().await;
        mount(&server, "BMWYY", quote(30.5, Some(1.0))).await;
        mount(&server, "PLTR", quote(150.0, Some(-2.0))).await;
        // Ticker-shaped but no data: falls through to search.
        mount(&server, "NVIDIA", quote(0.0, None)).await;
        mount_search(
            &server,
            "nvidia",
            r#"{"count":1,"result":[{"description":"NVIDIA CORP","displaySymbol":"NVDA","symbol":"NVDA","type":"Common Stock"}]}"#,
        )
        .await;
        mount(&server, "NVDA", quote(181.5, Some(4.2))).await;
        // Not ticker-shaped: straight to search, no quote for the input.
        mount_search(
            &server,
            "porsche holding",
            r#"{"count":1,"result":[{"description":"PORSCHE AUTOMOBIL-UNSP ADR","displaySymbol":"POAHY","symbol":"POAHY","type":"ADR"}]}"#,
        )
        .await;
        mount(&server, "POAHY", quote(4.0, Some(-0.5))).await;
        let finnhub = client(&server);

        for (input, symbol, name) in [
            ("bmw", "BMWYY", Some("BMW")),
            ("pltr", "PLTR", None),
            ("nvidia", "NVDA", Some("NVIDIA CORP")),
            (
                "  porsche   holding ",
                "POAHY",
                Some("PORSCHE AUTOMOBIL-UNSP ADR"),
            ),
        ] {
            let found = lookup(&finnhub, input).await.expect(input);
            assert_eq!(
                (found.symbol.as_str(), found.name.as_deref()),
                (symbol, name),
                "{input}"
            );
        }
    }

    #[tokio::test]
    async fn lookup_without_a_match_is_not_found() {
        let server = MockServer::start().await;
        mount_search(&server, "nix da", r#"{"count":0,"result":[]}"#).await;
        let finnhub = client(&server);
        for input in ["nix da", "\u{E0000}", &"x".repeat(MAX_QUERY_CHARS + 1)] {
            assert!(
                matches!(lookup(&finnhub, input).await, Err(LookupError::NotFound)),
                "{input}"
            );
        }
    }
}
