//! On-demand `lookup_stock` chat-turn tool: one stock's day quote from
//! Finnhub, resolved exactly like `!aktien <Aktie>` (pool name, ticker, then
//! symbol search; see [`crate::commands::aktien::lookup`]).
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
use crate::commands::aktien::{LookupError, lookup};
use crate::finnhub::FinnhubClient;

/// User-facing wording for this module.
pub mod msg {
    pub const NOT_FOUND: &str = "keine an einer US-Börse notierte Aktie oder ADR gefunden, \
        oder Finnhub hat gerade keinen Kurs dafür";
}

pub const LOOKUP_STOCK_TOOL_NAME: &str = "lookup_stock";

pub(crate) struct StockTool(pub Arc<FinnhubClient>);

#[async_trait]
impl AiTool for StockTool {
    fn definition(&self) -> ToolDefinition {
        lookup_stock_tool()
    }

    fn rules(&self) -> ToolRules {
        ToolRules {
            audience: Audience::Aurora,
            // Each call costs up to three Finnhub requests against the 60
            // calls/min free tier shared with `!aktien`.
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
