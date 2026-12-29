//! Aurora's Viewer-Facing Tools for the public `/commands` page.
//!
//! The Turn runner fills the [`AuroraToolCatalog`] with the tools it offers
//! Aurora, so a backing integration cannot be advertised when Aurora did not
//! receive it. Model-facing prompt instructions stay in the individual tool
//! modules; [`ViewerToolInfo`] is deliberately public copy.

use std::sync::{Arc, OnceLock};

use super::toolbox::ViewerToolInfo;

type PublicInfos = Box<dyn Fn() -> Vec<ViewerToolInfo> + Send + Sync>;

/// Public copy of Aurora's tools, published when the Turn runner is built.
///
/// Clones refer to the same cell. Before initialization (for example, when AI
/// is disabled or the bot is still composing commands) it is empty.
#[derive(Clone, Default)]
pub struct AuroraToolCatalog {
    tools: Arc<OnceLock<PublicInfos>>,
}

impl AuroraToolCatalog {
    /// Publish the tools Aurora is offered, in display order. `tools` runs on
    /// every read, because a setting can switch a tool off. The first runner
    /// wins; production constructs one runner per process.
    pub fn initialize(&self, tools: impl Fn() -> Vec<ViewerToolInfo> + Send + Sync + 'static) {
        self.tools.set(Box::new(tools)).ok();
    }

    /// Public metadata for the enabled Viewer-Facing Tools.
    pub fn enabled_metadata(&self) -> impl Iterator<Item = ViewerToolInfo> {
        self.tools.get().into_iter().flat_map(|tools| tools())
    }
}
