//! Aurora's Viewer-Facing Tools for the public `/commands` page.
//!
//! The Turn runner fills the [`AuroraToolCatalog`] with the tools it offers
//! Aurora, so a backing integration cannot be advertised when Aurora did not
//! receive it. Model-facing prompt instructions stay in the individual tool
//! modules; [`ViewerToolInfo`] is deliberately public copy.

use std::sync::{Arc, OnceLock};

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uninitialized_catalog_has_no_enabled_tools() {
        assert_eq!(AuroraToolCatalog::default().enabled_metadata().count(), 0);
    }
}
