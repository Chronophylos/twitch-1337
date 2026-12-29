//! Builds the [`Toolbox`] Aurora and Grok get their tools from.

use std::sync::Arc;

use eyre::{Result, WrapErr as _};

use crate::Services;
use crate::ai::bash_tool::RunBashTool;
use crate::ai::chat_log_tool::{ChatArchive, SearchChatArchiveTool, SearchChatTool};
use crate::ai::commands_tool::ListCommandsTool;
use crate::ai::content::ContentToolExecutor;
use crate::ai::content::client::public_service_client;
use crate::ai::content::tools::{ReadUrlTool, WebSearchTool};
use crate::ai::dhl_tool::ShipmentTool;
use crate::ai::emote_stats_tool::EmoteStatsTool;
use crate::ai::emote_tool::SearchEmotesTool;
use crate::ai::external_commands::{Catalogs, SearchExternalCommandsTool};
use crate::ai::flight_tool::PlanFlightTool;
use crate::ai::flight_tracking_tool::{
    ListTrackedFlightsTool, SetFlightPingTool, TrackFlightTool, UntrackFlightTool,
};
use crate::ai::network_tool::LookupNetworkTool;
use crate::ai::packages_tool::SearchPackagesTool;
use crate::ai::paste_tool::CreatePasteTool;
use crate::ai::reminder_tool::SetReminderTool;
use crate::ai::run_command_tool::RunCommandTool;
use crate::ai::stock_tool::StockTool;
use crate::ai::tarot_tool::DrawTarotTool;
use crate::ai::toolbox::Toolbox;
use crate::rdap::RdapClient;
use crate::repology::RepologyClient;
use crate::settings::Settings;

/// Every tool whose backend is configured. The order here is the order in the
/// model request, after the Memory tools, and on `/commands`; adding a tool
/// invalidates the prompt cache once.
pub(super) fn ai_tools(
    services: &Services,
    settings: &Settings,
    web: Option<Arc<ContentToolExecutor>>,
) -> Result<Toolbox> {
    let mut toolbox = Toolbox::default();
    toolbox.add(ListCommandsTool(services.command_catalog.clone()));
    if let Some(catalogs) = Catalogs::new() {
        toolbox.add(SearchExternalCommandsTool(catalogs));
    }
    toolbox.add(DrawTarotTool);
    toolbox.add(PlanFlightTool);
    toolbox.add(SearchPackagesTool(
        RepologyClient::new().wrap_err("build repology HTTP client for AI tools")?,
    ));
    toolbox.add(LookupNetworkTool {
        rdap: RdapClient::new().wrap_err("build RDAP HTTP client for AI tools")?,
        ipinfo: services.ipinfo.clone(),
    });
    toolbox.add(RunBashTool {
        permits: services.bash_permits.clone(),
        settings: services.settings.clone(),
    });
    toolbox.add(SetReminderTool {
        reminders: services.reminders.clone(),
        echo: services.echo.clone(),
        bot_username: services.bot_username.clone(),
        primary_channel: services.channel.clone(),
    });
    toolbox.add(RunCommandTool);
    toolbox.add(CreatePasteTool {
        http: public_service_client().wrap_err("build paste HTTP client for AI tools")?,
        settings: services.settings.clone(),
    });
    if let Some(tracker) = &services.aviation_tracker_tx {
        toolbox.add(TrackFlightTool);
        toolbox.add(UntrackFlightTool);
        toolbox.add(SetFlightPingTool(tracker.clone()));
        toolbox.add(ListTrackedFlightsTool(tracker.clone()));
    }
    if let Some(dhl) = &services.dhl {
        toolbox.add(ShipmentTool(dhl.clone()));
    }
    if let Some(finnhub) = &services.finnhub {
        toolbox.add(StockTool(finnhub.clone()));
    }
    if let Some(web) = web {
        toolbox.add(WebSearchTool(web.clone()));
        toolbox.add(ReadUrlTool(web));
    }
    if let Some(emotes) = &services.emote_provider {
        toolbox.add(SearchEmotesTool(emotes.clone()));
    }
    if let Some(tracker) = &services.emote_tracker {
        toolbox.add(EmoteStatsTool(tracker.clone()));
    }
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
    Ok(toolbox)
}
