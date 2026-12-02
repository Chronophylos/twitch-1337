use llm::ToolDefinition;

pub const WEB_SEARCH_TOOL_NAME: &str = "web_search";
pub const READ_URL_TOOL_NAME: &str = "read_url";

const WEB_TOOL_NAMES: &[&str] = &[WEB_SEARCH_TOOL_NAME, READ_URL_TOOL_NAME];

pub fn is_web_tool(name: &str) -> bool {
    WEB_TOOL_NAMES.contains(&name)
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
