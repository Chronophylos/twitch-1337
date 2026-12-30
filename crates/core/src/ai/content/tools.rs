//! `web_search` and `read_url`, shared by Aurora and Grok. Both run on one
//! [`ContentToolExecutor`] and share one limit, `ai.web.max_rounds`.
//!
//! `read_url` shows an image to the agent's own model when its Profile says the
//! model can view images. Everything else gets a description from the model in
//! `ai.media.profile`: other media and web pages, an animation, an image over
//! the Turn's limit, and one the provider refused.

use std::sync::Arc;

use async_trait::async_trait;
use llm::{ToolCall, ToolDefinition, ToolImage};

use super::ContentToolExecutor;
use crate::ai::toolbox::{
    AiTool, Audience, Limit, OnShutdown, ToolRules, TurnScope, ViewerToolInfo,
};

pub const WEB_SEARCH_TOOL_NAME: &str = "web_search";
pub const READ_URL_TOOL_NAME: &str = "read_url";

/// Name of the limit both tools share.
pub(crate) const WEB_LIMIT: &str = "web_search/read_url";

pub(crate) const WEB_SEARCH_INFO: ViewerToolInfo = ViewerToolInfo {
    display_name: "Websuche",
    description: "Findet aktuelle Informationen und passende Quellen im Web.",
    example: "!ai Such nach dem aktuellen Rust-Release und nenne mir die Quelle.",
};
pub(crate) const READ_URL_INFO: ViewerToolInfo = ViewerToolInfo {
    display_name: "URL lesen",
    description: "Öffnet einen Link und fasst Webseiten, Dokumente oder Medien zusammen.",
    example: "!ai Fass https://www.rust-lang.org/de für den Chat zusammen.",
};

fn rules(web: &ContentToolExecutor, public: ViewerToolInfo) -> ToolRules {
    ToolRules {
        audience: Audience::Both,
        needs_viewer: false,
        limit: Limit::Shared(WEB_LIMIT, web.max_rounds()),
        on_shutdown: OnShutdown::Drop,
        public: Some(public),
    }
}

pub(crate) struct WebSearchTool(pub Arc<ContentToolExecutor>);

#[async_trait]
impl AiTool for WebSearchTool {
    fn definition(&self) -> ToolDefinition {
        web_search_tool()
    }

    fn rules(&self) -> ToolRules {
        rules(&self.0, WEB_SEARCH_INFO)
    }

    async fn run(&self, call: &ToolCall, _: &TurnScope<'_>) -> String {
        self.0.web_search(call).await
    }
}

pub(crate) struct ReadUrlTool(pub Arc<ContentToolExecutor>);

#[async_trait]
impl AiTool for ReadUrlTool {
    fn definition(&self) -> ToolDefinition {
        read_url_tool()
    }

    fn rules(&self) -> ToolRules {
        rules(&self.0, READ_URL_INFO)
    }

    async fn run(&self, call: &ToolCall, turn: &TurnScope<'_>) -> String {
        let (result, image) = self.0.read_url(call, turn.trace, turn.image_room()).await;
        if let Some(image) = image {
            turn.show_image(image);
        }
        result
    }

    async fn image_refused(
        &self,
        call: &ToolCall,
        image: ToolImage,
        turn: &TurnScope<'_>,
    ) -> String {
        self.0.describe_image(call, &image, turn.trace).await
    }
}

pub fn web_search_tool() -> ToolDefinition {
    ToolDefinition {
        name: WEB_SEARCH_TOOL_NAME.into(),
        description: "Websuche für alles, was du nicht sicher weißt: aktuelles Geschehen, \
Zahlen, Releases, Preise, oder Leute und Projekte, die dir nichts sagen. Lieber suchen als raten \
— dein Wissen hat einen Stichtag, der Chat redet über heute. Liefert kurze Treffer mit URLs; \
zum Reinschauen dann read_url."
            .into(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "Kurze Stichwort-Suchanfrage (3–6 Wörter), keine ganze Frage."},
                "queries": {"type": "array", "items": {"type": "string"}, "maxItems": 2, "description": "Optional: bis zu 2 weitere Stichwort-Suchanfragen aus anderen Blickwinkeln (Synonyme, andere Namen)."},
                "objective": {"type": "string", "description": "Optional: ein eigenständiger Satz, was du herausfinden willst, mit Kontext (z.B. wie aktuell). Nicht einfach query wiederholen."},
                "max_results": {"type": "integer", "minimum": 1, "maximum": 10, "description": "Anzahl Treffer (1–10). Weglassen für den Default."}
            },
            "required": ["query"]
        }),
    }
}

pub fn read_url_tool() -> ToolDefinition {
    ToolDefinition::derived::<super::executor::ReadUrlArgs>(
        READ_URL_TOOL_NAME,
        "Öffne eine URL und schau nach, was da ist: Bilder, Video, Audio, PDFs, Webseiten, \
JSON. Nutz das immer, wenn jemand einen Link postet — gerade bei Kurzlinks wie kappa.lol oder \
i.nuuls.com, deren Inhalt du der URL nicht ansiehst. Optional `instruction` für eine konkrete \
Frage zum Inhalt; ohne bekommst du eine vollständige Beschreibung.",
    )
}
