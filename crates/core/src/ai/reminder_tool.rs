//! Aurora-only Reminder creation for the speaker or ID-backed Recent Chat users.
//! Main-channel requests share chat's persisted store, limits and German refusals.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use llm::{ToolCall, ToolDefinition, ToolResultMessage};
use serde::Deserialize;
use serde_json::json;

use crate::ai::toolbox::{
    self, AiTool, Audience, Limit, OnShutdown, ToolRules, TurnScope, ViewerToolInfo,
};
use crate::ai::turn_input::TurnSpeaker;
use crate::reminders::{
    ReminderError, ReminderHandle, format_due, is_bot_target, msg, parse_local,
};
use crate::twitch::echo::EchoGuard;

pub const SET_REMINDER_TOOL_NAME: &str = "set_reminder";

pub(crate) struct SetReminderTool {
    pub reminders: ReminderHandle,
    pub echo: Arc<EchoGuard>,
    pub bot_username: String,
    /// The only channel Reminders can be set from.
    pub primary_channel: String,
}

#[async_trait]
impl AiTool for SetReminderTool {
    fn definition(&self) -> ToolDefinition {
        set_reminder_tool()
    }

    fn rules(&self) -> ToolRules {
        ToolRules {
            audience: Audience::Aurora,
            needs_viewer: true,
            // The store limits Reminders per setter.
            limit: Limit::None,
            on_shutdown: OnShutdown::Finish,
            public: Some(ViewerToolInfo {
                display_name: "Erinnerungen",
                description: "Setzt eine einmalige Erinnerung zu einer Zeit oder beim nächsten Chat der Zielperson; ohne Zeit gilt nächster Chat.",
                example: "!ai Erinnere mich morgen um 09:00 ans Trinken.",
            }),
        }
    }

    async fn run(&self, call: &ToolCall, turn: &TurnScope<'_>) -> String {
        // A Reminder belongs to the person who asked for it.
        let Some(viewer) = turn.input.viewer() else {
            return toolbox::msg::UNKNOWN_TOOL.to_owned();
        };
        execute_set_reminder(
            &self.reminders,
            &viewer.speaker,
            turn.recent_users,
            &self.bot_username,
            &self.echo,
            turn.input.channel_login == self.primary_channel,
            call,
        )
        .await
        .content
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetReminderArgs {
    pub target: String,
    pub when: Option<String>,
    pub mode: Option<ReminderMode>,
    pub text: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReminderMode {
    Scheduled,
    NextChat,
}

pub fn set_reminder_tool() -> ToolDefinition {
    ToolDefinition {
        name: SET_REMINDER_TOOL_NAME.into(),
        description: "Setze ausdrücklich gewünschte Erinnerungen für den Sprecher oder ID-gesicherte Recent-Chat-Nutzer, niemals Bots. mode: scheduled mit when (Berliner YYYY-MM-DD HH:MM, mindestens 60 Sekunden voraus), oder next_chat ohne when: sobald das Ziel das nächste Mal im Hauptchat schreibt, ohne Ablauf. Fehlt beim Wunsch eine Zeit, nutze next_chat; erfinde keine Zeit und frage nicht allein deshalb nach. Unklare oder ungültige Zeitabsichten erst klären, niemals still als next_chat behandeln. Bestehende when-Argumente ohne mode bleiben scheduled. Sommerzeitlücken werden nach vorn verschoben; doppelte Zeiten nutzen die nächste zukünftige Ausführung. text: 1–300 Zeichen ohne Steuerzeichen. Verwaltung über !remind.".into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "target": {"type": "string"},
                "mode": {"type": "string", "enum": ["scheduled", "next_chat"]},
                "when": {"type": "string", "description": "Berliner Zeit: YYYY-MM-DD HH:MM"},
                "text": {"type": "string", "minLength": 1, "maxLength": 300}
            },
            "required": ["target", "text"],
            "additionalProperties": false
        }),
    }
}

pub(crate) async fn execute_set_reminder(
    handle: &ReminderHandle,
    speaker: &TurnSpeaker,
    recent_users: &BTreeMap<String, String>,
    bot_username: &str,
    echo: &EchoGuard,
    is_primary_channel: bool,
    call: &ToolCall,
) -> ToolResultMessage {
    let reject =
        |message: &str| ToolResultMessage::for_call(call, json!({"error": message}).to_string());
    if !is_primary_channel {
        return reject(msg::WRONG_CHANNEL);
    }
    let Ok(args) = serde_json::from_value::<SetReminderArgs>(call.arguments.clone()) else {
        return reject(msg::INVALID_ARGUMENTS);
    };
    if call.arguments_parse_error.is_some() {
        return reject(msg::INVALID_ARGUMENTS);
    }
    let target = crate::commands::normalize_username(&args.target);
    if !crate::ping::is_valid_twitch_login(&target) {
        return reject(msg::INVALID_TARGET);
    }
    if is_bot_target("", &target, bot_username, echo) {
        return reject(msg::BOT_TARGET);
    }
    let target_id = if target.eq_ignore_ascii_case(&speaker.login) {
        &speaker.user_id
    } else if let Some(id) = recent_users.get(&target) {
        id
    } else {
        return reject(msg::RECENT_ONLY);
    };
    if target_id.is_empty()
        || !target_id.bytes().all(|b| b.is_ascii_digit())
        || speaker.user_id.is_empty()
        || !speaker.user_id.bytes().all(|b| b.is_ascii_digit())
    {
        return reject(msg::IDENTITY_UNAVAILABLE);
    }
    if is_bot_target(target_id, &target, bot_username, echo) {
        return reject(msg::BOT_TARGET);
    }
    let due_at = match (&args.mode, &args.when) {
        (Some(ReminderMode::NextChat), None) | (None, None) => None,
        (Some(ReminderMode::NextChat), Some(_)) | (Some(ReminderMode::Scheduled), None) => {
            return reject(msg::INVALID_LOCAL);
        }
        (_, Some(when)) => match parse_local(when, handle.now_utc()) {
            Some(due) => Some(due),
            None => return reject(msg::INVALID_LOCAL),
        },
    };
    let setter = (speaker.user_id.as_str(), speaker.login.as_str());
    let target = (target_id.as_str(), target.as_str());
    let result = match due_at {
        Some(due) => handle.add(setter, target, due, &args.text).await,
        None => handle.add_next_chat(setter, target, &args.text).await,
    };
    match result
    {
        Ok(id) => ToolResultMessage::for_call(
            call,
            json!({
                "id": id,
                "due_berlin": due_at.map(format_due),
                "message": match due_at { Some(due) => msg::confirmation(id, due), None => msg::next_chat_confirmation(id) }
            })
            .to_string(),
        ),
        Err(error) => reject(match error {
            ReminderError::InvalidIdentity => msg::IDENTITY_UNAVAILABLE,
            ReminderError::TooSoon => msg::TOO_SOON,
            ReminderError::InvalidText => msg::INVALID_TEXT,
            ReminderError::LimitReached => msg::LIMIT,
            ReminderError::NotFound => msg::NOT_FOUND,
            ReminderError::Denied => msg::DENIED,
            ReminderError::IdExhausted => msg::ID_EXHAUSTED,
            ReminderError::Persist(error) => {
                crate::log_handled!(error, error, "reminder tool persistence failed");
                msg::PERSIST_FAILED
            }
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::memory::types::Role;
    use crate::twitch::{echo::MouthIdentities, mouth::Agent};
    use crate::util::clock::Clock;
    use jiff::Timestamp;
    use std::sync::Arc;

    struct FixedClock;
    #[async_trait::async_trait]
    impl Clock for FixedClock {
        fn now_utc(&self) -> Timestamp {
            "2026-12-15T11:00:00Z".parse().unwrap()
        }
        async fn sleep_until(&self, _: Timestamp) {
            std::future::pending::<()>().await;
        }
    }

    #[tokio::test]
    async fn reminders_reject_unsafe_identity_bot_and_ritual_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let handle = ReminderHandle::load(
            dir.path(),
            crate::settings::test_handle(),
            Arc::new(FixedClock),
        )
        .await
        .unwrap();
        let mut mouths = MouthIdentities::default();
        mouths.register(Agent::Aurora, "aurorabot", Some("99"));
        let echo = EchoGuard::new(mouths, "utility");
        let recent = BTreeMap::from([
            ("noid".into(), "".into()),
            ("nonnumeric".into(), "abc".into()),
            ("renamedbot".into(), "99".into()),
        ]);
        for (target, id, role, primary, expected) in [
            ("utility", "11", Role::Regular, true, msg::BOT_TARGET),
            ("aurorabot", "11", Role::Regular, true, msg::BOT_TARGET),
            ("renamedbot", "11", Role::Regular, true, msg::BOT_TARGET),
            ("noid", "11", Role::Regular, true, msg::IDENTITY_UNAVAILABLE),
            (
                "nonnumeric",
                "11",
                Role::Regular,
                true,
                msg::IDENTITY_UNAVAILABLE,
            ),
            ("alice", "", Role::Regular, true, msg::IDENTITY_UNAVAILABLE),
            (
                "alice",
                "abc",
                Role::Regular,
                true,
                msg::IDENTITY_UNAVAILABLE,
            ),
            ("alice", "11", Role::Regular, false, msg::WRONG_CHANNEL),
            ("sheetonly", "11", Role::Regular, true, msg::RECENT_ONLY),
        ] {
            let speaker = TurnSpeaker {
                login: "alice".into(),
                display_name: "Alice".into(),
                user_id: id.into(),
                role,
            };
            let call = ToolCall {
                id: "r".into(),
                name: SET_REMINDER_TOOL_NAME.into(),
                arguments: json!({"target": target, "when": "2026-12-15 12:02", "text": "x"}),
                arguments_parse_error: None,
            };
            let result =
                execute_set_reminder(&handle, &speaker, &recent, "utility", &echo, primary, &call)
                    .await;
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&result.content).unwrap(),
                json!({"error": expected})
            );
        }
        assert!(handle.list("11").await.is_empty());
    }
}
