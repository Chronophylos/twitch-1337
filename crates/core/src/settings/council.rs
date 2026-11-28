//! The Council: `!rat` anonymous whisper-relayed messages (ADR-0018).
//!
//! Every knob is live. A limit of `0` means "no limit".

use serde::{Deserialize, Serialize};

use super::knob::Knobs;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, Knobs)]
#[knobs(overrides = CouncilOverrides)]
pub struct CouncilSettings {
    #[knob(nested)]
    pub rat: RatSettings,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Knobs)]
#[knobs(overrides = RatOverrides)]
pub struct RatSettings {
    pub enabled: bool,
    /// Chat profile that checks chat deliveries. Empty turns chat delivery off.
    pub guard_profile: String,
    /// Outbound whispers the rat may send per day, across all senders.
    #[knob(max = 40)]
    pub whisper_daily_cap: u32,
    #[knob(nested)]
    pub whisper: RatWhisperLimits,
    #[knob(nested)]
    pub chat: RatChatLimits,
    #[knob(nested)]
    pub emotes: RatEmotes,
}

impl Default for RatSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            guard_profile: String::new(),
            whisper_daily_cap: 20,
            whisper: RatWhisperLimits::default(),
            chat: RatChatLimits::default(),
            emotes: RatEmotes::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Knobs)]
#[knobs(overrides = RatWhisperLimitsOverrides)]
pub struct RatWhisperLimits {
    #[knob(max = 86_400)]
    pub sender_interval_secs: u64,
    #[knob(max = 100)]
    pub sender_daily: u32,
    #[knob(max = 100)]
    pub recipient_hourly: u32,
}

impl Default for RatWhisperLimits {
    fn default() -> Self {
        Self {
            sender_interval_secs: 120,
            sender_daily: 10,
            recipient_hourly: 5,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Knobs)]
#[knobs(overrides = RatChatLimitsOverrides)]
pub struct RatChatLimits {
    #[knob(max = 86_400)]
    pub sender_interval_secs: u64,
    #[knob(max = 100)]
    pub sender_daily: u32,
    #[knob(max = 100)]
    pub recipient_hourly: u32,
    #[knob(max = 100)]
    pub global_hourly: u32,
}

impl Default for RatChatLimits {
    fn default() -> Self {
        Self {
            sender_interval_secs: 600,
            sender_daily: 3,
            recipient_hourly: 2,
            global_hourly: 6,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Knobs)]
#[knobs(overrides = RatEmotesOverrides)]
pub struct RatEmotes {
    pub working: String,
    pub sleeping: String,
    pub stern: String,
    pub shake: String,
}

impl Default for RatEmotes {
    fn default() -> Self {
        Self {
            working: "Ratting".into(),
            sleeping: "ratBedge".into(),
            stern: "Ratgebod".into(),
            shake: "RatShake".into(),
        }
    }
}
