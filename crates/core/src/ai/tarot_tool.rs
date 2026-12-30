use async_trait::async_trait;
use llm::{ToolCall, ToolDefinition, ToolResultMessage};
use rand::rng;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::ai::toolbox::{
    AiTool, Audience, Limit, OnShutdown, ToolRules, TurnScope, ViewerToolInfo,
};
use crate::tarot::{
    Arcana, DrawnCard, Orientation, SpreadKind, draw_single_card, draw_three_card, guide_for,
    parse_spread,
};

/// User-facing wording for this module.
pub mod msg {
    pub const MISSING_QUESTION: &str = "guidance and future require a non-empty question";
}

pub const TAROT_TOOL_NAME: &str = "draw_tarot";

pub(crate) struct DrawTarotTool;

#[async_trait]
impl AiTool for DrawTarotTool {
    fn definition(&self) -> ToolDefinition {
        tarot_tool()
    }

    fn rules(&self) -> ToolRules {
        ToolRules {
            audience: Audience::Aurora,
            needs_viewer: false,
            limit: Limit::None,
            on_shutdown: OnShutdown::Finish,
            public: Some(ViewerToolInfo {
                display_name: "Tarotkarten",
                description: "Zieht eine Tageskarte oder ein Tarotbild zu einer Frage.",
                example: "!ai Zieh eine Tarot-Tageskarte für mich.",
            }),
        }
    }

    async fn run(&self, call: &ToolCall, _: &TurnScope<'_>) -> String {
        execute_draw_tarot(call).await.content
    }
}

#[derive(Debug, Deserialize)]
struct DrawTarotArgs {
    #[serde(default)]
    spread: Option<String>,
    #[serde(default)]
    question: Option<String>,
}

pub fn tarot_tool() -> ToolDefinition {
    ToolDefinition {
        name: TAROT_TOOL_NAME.into(),
        description: "Tarot ziehen statt Karten erfinden. Zuerst den richtigen Spread wählen:\n\
            - Tageskarte / \"für heute\" / daily → spread \"single\" (question optional).\n\
            - Rat zu einem Thema / Blockade / \"was soll ich tun\" → \"guidance\" \
(Ursache, Hindernis, Rat). question Pflicht.\n\
            - Zukunft / Verlauf / \"was kommt\" → \"future\" (Vergangenheit, Gegenwart, Zukunft; \
default). question Pflicht.\n\
            Alias: \"three_card\" → future. Die guide im Result gilt nur für den gewählten Spread."
            .into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "spread": {
                    "type": "string",
                    "description": "\"single\" | \"guidance\" | \"future\" (default). Alias: \"three_card\" → future."
                },
                "question": {
                    "type": "string",
                    "description": "Frage / Thema der Asker-Person. Pflicht bei guidance und future; bei single optional. Ändert den Shuffle nicht."
                }
            }
        }),
    }
}

fn arcana_json(card: &crate::tarot::Card) -> &'static str {
    match card.arcana {
        Arcana::Major => "major",
        Arcana::Minor => "minor",
    }
}

fn position_json(p: &DrawnCard) -> Value {
    json!({
        "label": p.label,
        "id": p.card.id,
        "card": p.card.name,
        "arcana": arcana_json(p.card),
        "orientation": match p.orientation {
            Orientation::Upright => "upright",
            Orientation::Reversed => "reversed",
        },
        "meaning": p.meaning(),
    })
}

fn normalized_question(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|s| !s.is_empty())
}

fn question_required(spread: SpreadKind) -> bool {
    matches!(spread, SpreadKind::Guidance | SpreadKind::Future)
}

pub async fn execute_draw_tarot(call: &ToolCall) -> ToolResultMessage {
    let args = match call.parse_args::<DrawTarotArgs>() {
        Ok(a) => a,
        Err(e) => {
            return ToolResultMessage::for_call(
                call,
                json!({"error": "invalid_arguments", "details": e.to_string()}).to_string(),
            );
        }
    };

    let Ok(spread) = parse_spread(args.spread.as_deref()) else {
        return ToolResultMessage::for_call(
            call,
            json!({"error": "unsupported_spread"}).to_string(),
        );
    };

    let question = normalized_question(args.question.as_deref());
    if question_required(spread) && question.is_none() {
        return ToolResultMessage::for_call(
            call,
            json!({
                "error": "missing_question",
                "spread": spread.as_str(),
                "details": msg::MISSING_QUESTION,
            })
            .to_string(),
        );
    }

    let mut rng = rng();
    let positions = match spread.three_card_labels() {
        None => {
            let draw = draw_single_card(&mut rng);
            vec![position_json(&draw.card)]
        }
        Some(labels) => {
            let draw = draw_three_card(&mut rng, labels);
            draw.positions.iter().map(position_json).collect()
        }
    };

    let mut body = json!({
        "spread": spread.as_str(),
        "positions": positions,
        "guide": guide_for(spread),
    });
    if let Some(q) = question {
        body["question"] = json!(q);
    }

    ToolResultMessage::for_call(call, body.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use llm::ToolCall;
    use serde_json::json;

    fn call(args: serde_json::Value) -> ToolCall {
        ToolCall {
            id: "call_1".into(),
            name: TAROT_TOOL_NAME.into(),
            arguments: args,
            arguments_parse_error: None,
        }
    }

    async fn run(args: serde_json::Value) -> serde_json::Value {
        serde_json::from_str(&execute_draw_tarot(&call(args)).await.content).unwrap()
    }

    #[tokio::test]
    async fn spreads_draw_their_own_positions_and_guide() {
        for (args, spread) in [
            (
                json!({"spread": "future", "question": "was kommt?"}),
                SpreadKind::Future,
            ),
            (
                json!({"spread": "guidance", "question": "jobwechsel?"}),
                SpreadKind::Guidance,
            ),
            (json!({"spread": "single"}), SpreadKind::Single),
        ] {
            let v = run(args.clone()).await;
            assert_eq!(v["spread"], spread.as_str(), "{args}");
            assert_eq!(v["question"], args["question"], "{args}");
            let labels: Vec<_> = v["positions"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| p["label"].as_str().unwrap().to_owned())
                .collect();
            match spread.three_card_labels() {
                Some(expected) => assert_eq!(labels, expected, "{args}"),
                None => assert_eq!(labels.len(), 1, "{args}"),
            }
            assert_eq!(v["guide"].as_str().unwrap(), guide_for(spread), "{args}");
        }
    }

    #[tokio::test]
    async fn bad_requests_are_refused() {
        for (args, error) in [
            (json!({}), "missing_question"),
            (json!({"spread": "guidance"}), "missing_question"),
            (
                json!({"spread": "future", "question": "   "}),
                "missing_question",
            ),
            (json!({"spread": "celtic_cross"}), "unsupported_spread"),
            (json!({"spread": 123}), "invalid_arguments"),
        ] {
            let v = run(args.clone()).await;
            assert_eq!(v["error"], error, "{args}");
            assert!(v.get("positions").is_none(), "{args}");
        }
    }
}
