//! Builds the [`Toolbox`] Aurora and Grok get their tools from.

use crate::Services;
use crate::ai::chat_log_tool::{ChatArchive, SearchChatArchiveTool, SearchChatTool};
use crate::ai::toolbox::Toolbox;
use crate::settings::Settings;

/// Every tool whose backend is configured. The order here is the order in the
/// model request and on `/commands`; adding a tool in the middle invalidates
/// the prompt cache once.
pub(super) fn ai_tools(services: &Services, settings: &Settings) -> Toolbox {
    let mut toolbox = Toolbox::default();
    if let Some(chat) = &services.chat_ctx {
        toolbox.add(SearchChatTool(chat.primary_history.clone()));
    }
    if let Some(logs) = &settings.ai.chat_logs {
        // A failed archive client disables only the tool.
        match ChatArchive::new(&logs.base_url, services.channel.clone()) {
            Ok(archive) => toolbox.add(SearchChatArchiveTool(archive)),
            Err(error) => crate::log_handled!(warn, error, "Chat archive disabled"),
        }
    }
    toolbox
}
