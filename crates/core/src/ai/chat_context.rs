//! The shared primary chat-history buffer, built once at composition and
//! cloned by every consumer (`!ai`, `!news`, `!haiku`, history recording,
//! the recap batcher).

use std::sync::Arc;

use crate::ai::chat_history::{ChatHistory, ChatHistoryBuffer};
use crate::ai::prefill::{HistoryPrefillConfig, PrefilledMessage, prefill_chat_history};
use crate::ai::recap::RecapHandle;
use crate::settings::SettingsHandle;
use crate::twitch::echo::EchoGuard;

/// Chat history buffer and channel login for `!ai`.
#[derive(Clone)]
pub struct ChatContext {
    pub primary_history: ChatHistory,
    pub primary_login: String,
}

impl ChatContext {
    /// Read the recent chat for [`Self::build`] from the log service. Separate
    /// from it because this part is slow and can run beside the Mouth setup.
    ///
    /// `None` when AI is disabled or chat history is off, empty without
    /// `ai.chat_logs`.
    pub async fn fetch(
        settings: &SettingsHandle,
        ai_enabled: bool,
        channel: &str,
    ) -> Option<Vec<PrefilledMessage>> {
        let snapshot = settings.load();
        if !(ai_enabled && snapshot.ai.history.length > 0) {
            return None;
        }
        let Some(chat_logs) = &snapshot.ai.chat_logs else {
            return Some(Vec::new());
        };
        tracing::info!("ai.chat_logs configured; fetching history before startup continues");
        let history_length = snapshot.ai.history.length as usize;
        let cfg = HistoryPrefillConfig::from(chat_logs);
        let rows = prefill_chat_history(channel, history_length, &cfg).await;
        Some(rows.into())
    }

    /// Build the shared chat-history buffer once at composition (main /
    /// `TestBotBuilder`). Every consumer — `!ai`, `!news`, `!haiku`, the
    /// dispatcher's history recording, and the recap batcher — clones the
    /// same buffer out of `Services` instead of relaying it through handler
    /// configs.
    ///
    /// `rows` comes from [`Self::fetch`]; `None` stays `None`. `echo` tells the
    /// bot's own lines from people's. Rebinds `recap` to the freshly built
    /// buffer so a restart resumes the recap without a gap.
    pub async fn build(
        settings: &SettingsHandle,
        rows: Option<Vec<PrefilledMessage>>,
        echo: &EchoGuard,
        channel: &str,
        recap: Option<&RecapHandle>,
    ) -> Option<ChatContext> {
        let buffer = ChatHistoryBuffer::from_prefill(settings.clone(), rows?, echo);
        let primary_history: ChatHistory = Arc::new(tokio::sync::Mutex::new(buffer));

        if let Some(handle) = recap {
            let entries = primary_history.lock().await.snapshot();
            handle.rebind_primary(&entries).await;
        }

        Some(ChatContext {
            primary_history,
            primary_login: channel.to_owned(),
        })
    }
}
