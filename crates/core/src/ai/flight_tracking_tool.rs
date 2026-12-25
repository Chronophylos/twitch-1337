//! `track_flight` and `untrack_flight`: `!track` and `!untrack` with typed
//! arguments. Both run the chat command through [`run_line`], so its limits,
//! ownership and suspension apply (ADR-0026).

use async_trait::async_trait;
use jiff::civil::Date;
use llm::{ToolCall, ToolDefinition};
use serde::Deserialize;
use serde_json::json;

use crate::ai::run_command_tool::run_line;
use crate::ai::toolbox::{
    AiTool, Audience, Limit, OnShutdown, ToolRules, TurnScope, ViewerToolInfo,
};
use crate::aviation::FlightIdentifier;
use crate::aviation::tracker::MAX_FLIGHTS_PER_USER;

pub(crate) struct TrackFlightTool;
pub(crate) struct UntrackFlightTool;

#[derive(Deserialize)]
struct TrackArgs {
    flight: String,
    date: Option<Date>,
    #[serde(default)]
    ping: bool,
}

#[derive(Deserialize)]
struct UntrackArgs {
    flight: String,
}

/// The flight as one chat word: people write "G9 650", the commands want "G9650".
fn parse_flight(flight: &str) -> Option<FlightIdentifier> {
    let compact: String = flight.split_whitespace().collect();
    FlightIdentifier::parse(&compact).ok()
}

fn invalid_flight() -> String {
    json!({"error": "invalid_flight"}).to_string()
}

fn invalid_arguments(error: impl std::fmt::Display) -> String {
    json!({"error": "invalid_arguments", "details": error.to_string()}).to_string()
}

#[async_trait]
impl AiTool for TrackFlightTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "track_flight".into(),
            description: "Verfolgt einen echten Flug live im Chat, für den Sprecher und nur auf \
seinen Wunsch. Dasselbe wie !track, nimm dafür immer dieses Tool. Ein Aufruf pro Flug, bei \
mehreren Flügen mehrere Aufrufe. replies: Antwort des Trackers, die nur du siehst, also selbst \
weitergeben; sie kann auch eine Absage sein. error: der Flug wurde nicht angelegt. Liegt es an \
deinen Argumenten, korrigier sie und ruf das Tool gleich nochmal auf. Läuft der Befehl laut \
notes noch, nicht wiederholen."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "flight": {
                        "type": "string",
                        "description": "Flugnummer, Callsign oder ICAO24-Hex, z.B. LH400, DLH400 oder 3C6589."
                    },
                    "date": {
                        "type": "string",
                        "description": "Abflugdatum als YYYY-MM-DD, von gestern bis in 30 Tagen, nur mit Flugnummer. Angaben wie \"am 30.\" oder \"Samstag\" selbst umrechnen. Weglassen für den aktuellen Flug."
                    },
                    "ping": {
                        "type": "boolean",
                        "description": "true, wenn der Sprecher bei Descent und Landung erwähnt werden will."
                    }
                },
                "required": ["flight"]
            }),
        }
    }

    fn rules(&self) -> ToolRules {
        ToolRules {
            // ADR-0026: Grok never acts for a viewer.
            audience: Audience::Aurora,
            // A call can cost paid Aviationstack requests.
            limit: Limit::PerTurn(MAX_FLIGHTS_PER_USER),
            on_shutdown: OnShutdown::Finish,
            public: Some(ViewerToolInfo {
                display_name: "Flug verfolgen",
                description: "Verfolgt einen Flug live im Chat, auf Wunsch an einem Abflugdatum und mit Ping bei Descent und Landung.",
                example: "!ai Track LH 400 am 27.12. und ping mich.",
            }),
        }
    }

    async fn run(&self, call: &ToolCall, turn: &TurnScope<'_>) -> String {
        let args = match call.parse_args::<TrackArgs>() {
            Ok(args) => args,
            Err(e) => return invalid_arguments(e),
        };
        let Some(flight) = parse_flight(&args.flight) else {
            return invalid_flight();
        };
        let mut line = format!("!track {}", flight.as_str());
        if let Some(date) = args.date {
            line.push_str(&format!(" {date}"));
        }
        if args.ping {
            line.push_str(" ping");
        }
        run_line(
            turn.input.commands.as_ref(),
            &line,
            &turn.input.cancellation,
        )
        .await
    }
}

#[async_trait]
impl AiTool for UntrackFlightTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "untrack_flight".into(),
            description: "Beendet das Verfolgen eines Flugs, den der Sprecher selbst mit !track \
oder track_flight angelegt hat, nur auf seinen Wunsch. Dasselbe wie !untrack, nimm dafür immer \
dieses Tool. replies: Antwort des Trackers, die nur du siehst, also selbst weitergeben; sie kann \
auch eine Absage sein. error: nichts wurde beendet."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "flight": {
                        "type": "string",
                        "description": "Flugnummer, Callsign oder ICAO24-Hex, z.B. LH400, DLH400 oder 3C6589."
                    }
                },
                "required": ["flight"]
            }),
        }
    }

    fn rules(&self) -> ToolRules {
        ToolRules {
            // ADR-0026: Grok never acts for a viewer.
            audience: Audience::Aurora,
            limit: Limit::PerTurn(MAX_FLIGHTS_PER_USER),
            on_shutdown: OnShutdown::Finish,
            public: Some(ViewerToolInfo {
                display_name: "Flug nicht mehr verfolgen",
                description: "Beendet das Verfolgen eines Flugs, den du angelegt hast.",
                example: "!ai LH 400 musst du nicht mehr tracken.",
            }),
        }
    }

    async fn run(&self, call: &ToolCall, turn: &TurnScope<'_>) -> String {
        let args = match call.parse_args::<UntrackArgs>() {
            Ok(args) => args,
            Err(e) => return invalid_arguments(e),
        };
        let Some(flight) = parse_flight(&args.flight) else {
            return invalid_flight();
        };
        let line = format!("!untrack {}", flight.as_str());
        run_line(
            turn.input.commands.as_ref(),
            &line,
            &turn.input.cancellation,
        )
        .await
    }
}
