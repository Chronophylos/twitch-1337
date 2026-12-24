//! Aurora's Viewer-Facing Tools for the public `/commands` page, and the tools
//! that are not an [`AiTool`](super::toolbox::AiTool) yet.
//!
//! The Turn runner fills the [`AuroraToolCatalog`] with the tools it offers
//! Aurora, so a backing integration cannot be advertised when Aurora did not
//! receive it. Model-facing prompt instructions stay in the individual tool
//! modules; [`ViewerToolInfo`] is deliberately public copy.

use std::sync::{Arc, OnceLock};

use llm::ToolDefinition;

use super::toolbox::ViewerToolInfo;

/// Backing integrations that are optional for the tools in [`ViewerTool`].
/// Tools without a field here are available on every Aurora Turn.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AuroraToolAvailability {
    pub dhl: bool,
    /// `[finnhub]` is configured: `lookup_stock`.
    pub stocks: bool,
    pub web: bool,
    pub emotes: bool,
    pub emote_stats: bool,
}

/// Public copy of Aurora's tools, published when the Turn runner is built.
///
/// Clones refer to the same cell. Before initialization (for example, when AI
/// is disabled or the bot is still composing commands) it is empty.
#[derive(Clone, Debug, Default)]
pub struct AuroraToolCatalog {
    tools: Arc<OnceLock<Vec<ViewerToolInfo>>>,
}

impl AuroraToolCatalog {
    /// Publish the tools Aurora is offered, in display order. The first runner
    /// wins; production constructs one runner per process.
    pub fn initialize(&self, tools: Vec<ViewerToolInfo>) {
        let _published = self.tools.get_or_init(|| tools);
    }

    /// Public metadata for the enabled Viewer-Facing Tools.
    pub fn enabled_metadata(&self) -> impl Iterator<Item = ViewerToolInfo> {
        self.tools.get().into_iter().flatten().copied()
    }
}

/// The Viewer-Facing Tools that are not in the toolbox yet. Internal
/// Memory/Scratch maintenance and command discovery have no variant here.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ViewerTool {
    DrawTarot,
    PlanFlight,
    SearchPackages,
    LookupNetwork,
    RunBash,
    SetReminder,
    RunCommand,
    TrackShipment,
    LookupStock,
    WebSearch,
    ReadUrl,
    SearchEmotes,
    EmoteStats,
}

impl ViewerTool {
    pub const ALL: [Self; 13] = [
        Self::DrawTarot,
        Self::PlanFlight,
        Self::SearchPackages,
        Self::LookupNetwork,
        Self::RunBash,
        Self::SetReminder,
        Self::RunCommand,
        Self::TrackShipment,
        Self::LookupStock,
        Self::WebSearch,
        Self::ReadUrl,
        Self::SearchEmotes,
        Self::EmoteStats,
    ];

    /// The available tools in stable display and registration order.
    pub(crate) fn enabled(availability: AuroraToolAvailability) -> impl Iterator<Item = Self> {
        Self::ALL
            .into_iter()
            .filter(move |tool| tool.is_enabled(availability))
    }

    /// Friendly public copy, kept separate from the operational prompt text.
    pub const fn metadata(self) -> ViewerToolInfo {
        let (display_name, description, example) = match self {
            Self::DrawTarot => (
                "Tarotkarten",
                "Zieht eine Tageskarte oder ein Tarotbild zu einer Frage.",
                "!ai Zieh eine Tarot-Tageskarte für mich.",
            ),
            Self::PlanFlight => (
                "Flugplaner",
                "Plant eine Simulatorroute mit Flughäfen, Flugzeug und SimBrief-Link.",
                "!ai Plane einen zweistündigen Flug ab Frankfurt.",
            ),
            Self::SearchPackages => (
                "Paketsuche",
                "Sucht Softwarepakete in Repositories wie AUR, Debian, Ubuntu und winget.",
                "!ai Welche Version von ripgrep ist in Debian?",
            ),
            Self::LookupNetwork => (
                "Netzwerk-Lookup",
                "Schlägt öffentliche IPs, AS-Nummern und Domains in Registry-Daten nach.",
                "!ai Schlag die Domain twitch.tv nach.",
            ),
            Self::RunBash => (
                "Bash-Sandbox",
                "Führt kleine Bash-Skripte ohne Netz- oder Host-Zugriff in einer wegwerfbaren Sandbox aus.",
                "!ai Rechne mit der Bash-Sandbox die ersten zehn Fibonacci-Zahlen aus.",
            ),
            Self::SetReminder => (
                "Erinnerungen",
                "Setzt eine einmalige Erinnerung zu einer Zeit oder beim nächsten Chat der Zielperson; ohne Zeit gilt nächster Chat.",
                "!ai Erinnere mich morgen um 09:00 ans Trinken.",
            ),
            Self::RunCommand => (
                "Befehle ausführen",
                "Führt einen Chat-Befehl für dich aus, immer nur mit normalen Zuschauerrechten.",
                "!ai Trag mich in den Ping kaffee ein.",
            ),
            Self::TrackShipment => (
                "DHL-Sendung",
                "Fragt Status und letzte Stationen einer DHL-Sendung ab.",
                "!ai Wo ist mein DHL-Paket mit der Sendungsnummer 00340434161094042557?",
            ),
            Self::LookupStock => (
                "Aktienkurs",
                "Zeigt Tageskurs und Veränderung einer an einer US-Börse notierten Aktie oder ADR.",
                "!ai Wie steht die Nvidia-Aktie heute?",
            ),
            Self::WebSearch => (
                "Websuche",
                "Findet aktuelle Informationen und passende Quellen im Web.",
                "!ai Such nach dem aktuellen Rust-Release und nenne mir die Quelle.",
            ),
            Self::ReadUrl => (
                "URL lesen",
                "Öffnet einen Link und fasst Webseiten, Dokumente oder Medien zusammen.",
                "!ai Fass https://www.rust-lang.org/de für den Chat zusammen.",
            ),
            Self::SearchEmotes => (
                "Emote-Suche",
                "Findet passende 7TV-Emotes nach Code, Aussehen oder Bedeutung.",
                "!ai Welches Channel-Emote passt zu sarkastischem Applaus?",
            ),
            Self::EmoteStats => (
                "Emote-Statistik",
                "Zeigt Nutzungsranglisten und Set-Änderungen der Channel-Emotes.",
                "!ai Welche fünf Emotes wurden diese Woche am häufigsten genutzt?",
            ),
        };
        ViewerToolInfo {
            display_name,
            description,
            example,
        }
    }

    /// The single conditional-availability decision shared by execution and
    /// public documentation.
    const fn is_enabled(self, availability: AuroraToolAvailability) -> bool {
        match self {
            Self::TrackShipment => availability.dhl,
            Self::LookupStock => availability.stocks,
            Self::WebSearch | Self::ReadUrl => availability.web,
            Self::SearchEmotes => availability.emotes,
            Self::EmoteStats => availability.emote_stats,
            Self::DrawTarot
            | Self::PlanFlight
            | Self::SearchPackages
            | Self::LookupNetwork
            | Self::RunBash
            | Self::SetReminder
            | Self::RunCommand => true,
        }
    }

    /// Aurora-only tools are omitted from Grok Turns. Shared tools use the
    /// same integration availability but have no separate public Grok entry.
    pub(crate) const fn is_aurora_only(self) -> bool {
        matches!(
            self,
            Self::DrawTarot
                | Self::PlanFlight
                | Self::SearchPackages
                | Self::LookupNetwork
                | Self::RunBash
                | Self::SetReminder
                | Self::RunCommand
                | Self::TrackShipment
                | Self::LookupStock
        )
    }

    /// Preserve the existing model-facing definitions and schemas.
    pub(crate) fn definition(self) -> ToolDefinition {
        match self {
            Self::DrawTarot => super::tarot_tool::tarot_tool(),
            Self::PlanFlight => super::flight_tool::plan_flight_tool(),
            Self::SearchPackages => super::packages_tool::search_packages_tool(),
            Self::LookupNetwork => super::network_tool::lookup_network_tool(),
            Self::RunBash => super::bash_tool::run_bash_tool(),
            Self::SetReminder => super::reminder_tool::set_reminder_tool(),
            Self::RunCommand => super::run_command_tool::run_command_tool(),
            Self::TrackShipment => super::dhl_tool::track_shipment_tool(),
            Self::LookupStock => super::stock_tool::lookup_stock_tool(),
            Self::WebSearch => super::content::tools::web_search_tool(),
            Self::ReadUrl => super::content::tools::read_url_tool(),
            Self::SearchEmotes => super::emote_tool::search_emotes_tool(),
            Self::EmoteStats => super::emote_stats_tool::emote_stats_tool(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    /// Names as registered with the model.
    fn ids(availability: AuroraToolAvailability) -> Vec<String> {
        ViewerTool::enabled(availability)
            .map(|t| t.definition().name)
            .collect()
    }

    #[test]
    fn uninitialized_catalog_has_no_enabled_tools() {
        assert_eq!(AuroraToolCatalog::default().enabled_metadata().count(), 0);
    }

    #[test]
    fn optional_integrations_control_exactly_their_own_tools() {
        let baseline = vec![
            "draw_tarot",
            "plan_flight",
            "search_packages",
            "lookup_network",
            "run_bash",
            "set_reminder",
            "run_command",
        ];
        assert_eq!(ids(AuroraToolAvailability::default()), baseline);

        let cases = [
            (
                AuroraToolAvailability {
                    dhl: true,
                    ..Default::default()
                },
                vec!["track_shipment"],
            ),
            (
                AuroraToolAvailability {
                    stocks: true,
                    ..Default::default()
                },
                vec!["lookup_stock"],
            ),
            (
                AuroraToolAvailability {
                    web: true,
                    ..Default::default()
                },
                vec!["web_search", "read_url"],
            ),
            (
                AuroraToolAvailability {
                    emotes: true,
                    ..Default::default()
                },
                vec!["search_emotes"],
            ),
            (
                AuroraToolAvailability {
                    emote_stats: true,
                    ..Default::default()
                },
                vec!["emote_stats"],
            ),
        ];
        for (availability, additions) in cases {
            let mut expected = baseline.clone();
            expected.extend(additions);
            assert_eq!(ids(availability), expected);
        }
    }

    #[test]
    fn internal_memory_scratch_and_discovery_tools_are_never_public() {
        let internal: BTreeSet<String> = super::super::memory::tools::chat_turn_tools()
            .into_iter()
            .chain(super::super::memory::tools::grok_chat_turn_tools())
            .chain(std::iter::once(
                super::super::commands_tool::list_commands_tool(),
            ))
            .map(|tool| tool.name)
            .collect();
        assert!(internal.contains("list_commands"));

        for tool in ViewerTool::ALL {
            let name = tool.definition().name;
            assert!(
                !internal.contains(&name),
                "{name} is internal but entered the Viewer-Facing inventory"
            );
        }
    }
}
