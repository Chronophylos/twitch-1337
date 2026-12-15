//! One-shot Reminder runtime settings.

use serde::{Deserialize, Serialize};

use super::knob::Knobs;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Knobs)]
#[knobs(overrides = RemindersOverrides)]
pub struct RemindersSettings {
    #[knob(min = 1)]
    pub max_pending_per_setter: usize,
    #[knob(min = 0)]
    pub late_cutoff_secs: u64,
}

impl Default for RemindersSettings {
    fn default() -> Self {
        Self {
            max_pending_per_setter: 20,
            late_cutoff_secs: 21_600,
        }
    }
}
