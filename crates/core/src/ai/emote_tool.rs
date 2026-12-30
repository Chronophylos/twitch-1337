//! On-demand `search_emotes` chat-turn tool.
//!
//! Lets the model reach the full channel 7TV set (≈982 entries) without
//! carrying the whole catalog in every prompt. Offered only when the emote
//! provider is active.

use std::sync::Arc;

use async_trait::async_trait;
use llm::{ToolCall, ToolDefinition, ToolResultMessage};
use serde::Deserialize;
use serde_json::json;

use crate::ai::toolbox::{
    AiTool, Audience, Limit, OnShutdown, ToolRules, TurnScope, ViewerToolInfo,
};
use crate::twitch::seventv::SevenTvEmoteProvider;

/// User-facing wording for this module.
pub mod msg {
    pub const EMPTY_QUERY: &str = "Provide a non-empty query describing the emote you want.";
}

pub const SEARCH_EMOTES_TOOL_NAME: &str = "search_emotes";

pub(crate) struct SearchEmotesTool(pub Arc<SevenTvEmoteProvider>);

#[async_trait]
impl AiTool for SearchEmotesTool {
    fn definition(&self) -> ToolDefinition {
        search_emotes_tool()
    }

    fn rules(&self) -> ToolRules {
        ToolRules {
            audience: Audience::Both,
            needs_viewer: false,
            limit: Limit::None,
            // A search can wait on 7TV to refresh the catalog.
            on_shutdown: OnShutdown::Drop,
            public: Some(ViewerToolInfo {
                display_name: "Emote-Suche",
                description: "Findet passende 7TV-Emotes nach Code, Aussehen oder Bedeutung.",
                example: "!ai Welches Channel-Emote passt zu sarkastischem Applaus?",
            }),
        }
    }

    async fn run(&self, call: &ToolCall, _: &TurnScope<'_>) -> String {
        execute_search_emotes(&self.0, call).await.content
    }
}

#[derive(Debug, Deserialize)]
struct SearchEmotesArgs {
    query: String,
}

pub fn search_emotes_tool() -> ToolDefinition {
    ToolDefinition {
        name: SEARCH_EMOTES_TOOL_NAME.into(),
        description: "Durchsuch das komplette 7TV-Set des Channels nach Bedeutung oder nach \
            Code-Fragment und krieg die besten Treffer zurück (exakter Code + Aussehen + Bedeutung \
            + Verwendung). Ruf das auf, wenn du ein Emote für ein Gefühl oder einen Moment willst, \
            das nicht in den Emotes dieses Turns steht — erfind niemals Emote-Codes. Maximal 20 \
            Treffer, nach Relevanz sortiert."
            .into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Freitext für das gesuchte Emote (z.B. \"lachen\", \"zustimmung\", \"sarkastischer applaus\") oder ein Teil eines Emote-Codes.",
                }
            },
            "required": ["query"]
        }),
    }
}

/// Execute a `search_emotes` call against the live emote provider. Always
/// returns a `ToolResultMessage` — malformed args and no-match cases degrade
/// to a plain instructional string rather than erroring.
pub async fn execute_search_emotes(
    provider: &SevenTvEmoteProvider,
    call: &ToolCall,
) -> ToolResultMessage {
    let args = match call.parse_args::<SearchEmotesArgs>() {
        Ok(a) => a,
        Err(e) => {
            return ToolResultMessage::for_call(
                call,
                json!({"error": "invalid_arguments", "details": e.to_string()}).to_string(),
            );
        }
    };

    let query = args.query.trim();
    if query.is_empty() {
        return ToolResultMessage::for_call(call, msg::EMPTY_QUERY.to_string());
    }

    let block = provider.search_emotes(query).await;
    ToolResultMessage::for_call(call, block)
}
