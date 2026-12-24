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

/// The Viewer-Facing Tools that are not in the toolbox yet. Every Aurora Turn
/// is offered all of them, a Grok Turn none. Internal Memory/Scratch maintenance
/// and command discovery have no variant here.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ViewerTool {
    DrawTarot,
    PlanFlight,
    SearchPackages,
    LookupNetwork,
}

impl ViewerTool {
    /// In stable display and registration order.
    pub const ALL: [Self; 4] = [
        Self::DrawTarot,
        Self::PlanFlight,
        Self::SearchPackages,
        Self::LookupNetwork,
    ];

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
        };
        ViewerToolInfo {
            display_name,
            description,
            example,
        }
    }

    /// Preserve the existing model-facing definitions and schemas.
    pub(crate) fn definition(self) -> ToolDefinition {
        match self {
            Self::DrawTarot => super::tarot_tool::tarot_tool(),
            Self::PlanFlight => super::flight_tool::plan_flight_tool(),
            Self::SearchPackages => super::packages_tool::search_packages_tool(),
            Self::LookupNetwork => super::network_tool::lookup_network_tool(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn uninitialized_catalog_has_no_enabled_tools() {
        assert_eq!(AuroraToolCatalog::default().enabled_metadata().count(), 0);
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
