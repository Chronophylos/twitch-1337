//! AI subsection of dashboard settings.
//!
//! Mirrors the runtime shape of the old `core::config::AiConfig`
//! minus the `api_key` secret. Defaults intentionally match the
//! pre-hoist behavior so existing deployments see no drift after
//! the schema bump.

use jiff::SignedDuration;
use serde::{Deserialize, Serialize};

use super::knob::Knobs;
use super::provider::AiProvider;
use crate::ai::proactive::{Limits, Mode};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Knobs)]
#[knobs(overrides = AiOverrides)]
pub struct AiSettings {
    /// Named provider configurations. Agent profile changes are dashboard
    /// actions; no restart, no config.toml edit. Whole-list override,
    /// managed on `/ai-profiles`.
    #[knob(form = false)]
    pub profiles: Vec<AiProfile>,
    #[knob(nested)]
    pub aurora: AiAurora,
    #[knob(nested)]
    pub proactive: AiProactive,
    #[knob(nested)]
    pub grok: AiGrok,
    #[knob(nested)]
    pub recap: AiRecap,
    #[knob(nested)]
    pub dreamer: AiDreamer,
    #[knob(nested)]
    pub emotes_agent: AiEmotesAgent,
    #[knob(nested)]
    pub media: AiMedia,
    #[knob(nested)]
    pub history: AiHistory,
    #[knob(nested)]
    pub memory: AiMemory,
    #[knob(nested)]
    pub paste: AiPaste,
    /// Was `prefill` before the archive tool shared it; the alias reads older
    /// settings.ron files and the next dashboard save rewrites the key.
    #[serde(alias = "prefill")]
    #[knob(presence, restart)]
    pub chat_logs: Option<AiChatLogs>,
    #[knob(presence, restart)]
    pub web: Option<AiWeb>,
    #[knob(presence, restart)]
    pub emotes: Option<AiEmotes>,
}

/// What a profile is for. `Chat` profiles drive agents through an
/// `LlmClient`; `Decision` profiles are single-shot structured-choice
/// endpoints (OpenRouter decisions) and never back a chat client. See
/// ADR-0010.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum ProfileKind {
    #[default]
    Chat,
    Decision,
}

impl ProfileKind {
    pub const ALL: [Self; 2] = [Self::Chat, Self::Decision];

    /// Stable string form, matches the serde output; used by the web form.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Decision => "decision",
        }
    }
}

/// One named provider configuration.
///
/// `key` names an entry in config.toml's `[ai.keys]`; the secret itself
/// never touches settings.ron. Required for every provider.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AiProfile {
    pub name: String,
    #[serde(default)]
    pub key: Option<String>,
    pub provider: AiProvider,
    pub base_url: Option<String>,
    pub model: String,
    pub timeout: u64,
    pub reasoning_effort: Option<String>,
    /// Service tier hint. Only honored when `provider.caps().service_tier`.
    pub service_tier: Option<String>,
    #[serde(default)]
    pub kind: ProfileKind,
    /// The model accepts image input, so Aurora or Grok on this profile get an
    /// image from `read_url` itself instead of the media model's description.
    #[serde(default)]
    pub view_images: bool,
    /// Send the reasoning behind Aurora's earlier replies back with them. Qwen4
    /// expects that; other models are documented to want it left out.
    #[serde(default)]
    pub keep_reasoning: bool,
    /// Let the model read each of Aurora's replies again before it is sent, and
    /// rewrite one that chat would not understand.
    #[serde(default)]
    pub check_replies: bool,
    /// Chat Profile to use while this one's endpoint is down. The fallback of
    /// that Profile is ignored.
    #[serde(default)]
    pub fallback: Option<String>,
}

impl Default for AiProfile {
    fn default() -> Self {
        Self {
            name: "default".to_string(),
            key: None,
            provider: AiProvider::OpenRouter,
            base_url: None,
            model: String::new(),
            timeout: 30,
            reasoning_effort: None,
            service_tier: None,
            kind: ProfileKind::Chat,
            view_images: false,
            keep_reasoning: false,
            check_replies: false,
            fallback: None,
        }
    }
}

impl AiSettings {
    pub fn by_name(&self, name: &str) -> Option<&AiProfile> {
        self.profiles.iter().find(|p| p.name == name)
    }
}

impl Default for AiSettings {
    fn default() -> Self {
        Self {
            profiles: vec![AiProfile::default()],
            aurora: AiAurora::default(),
            proactive: AiProactive::default(),
            grok: AiGrok::default(),
            recap: AiRecap::default(),
            dreamer: AiDreamer::default(),
            emotes_agent: AiEmotesAgent::default(),
            media: AiMedia::default(),
            history: AiHistory::default(),
            memory: AiMemory::default(),
            paste: AiPaste::default(),
            chat_logs: None,
            web: None,
            emotes: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Knobs)]
pub struct AiAurora {
    #[knob(required_profile)]
    pub profile: String,
    #[knob(min = 1, max = 20)]
    pub max_turn_rounds: usize,
    #[knob(min = 1, max = 64)]
    pub max_writes_per_turn: usize,
    /// Persona name the bot uses in chat-history identity push and chat-line
    /// rendering. Defaults to `"Aurora"`. Missing in pre-existing settings.ron
    /// files is handled by `#[serde(default = ...)]` so v2 reads stay forward-
    /// compatible without a new migration sentinel.
    #[serde(default = "default_persona_name")]
    pub persona_name: String,
    /// Artificial floor on how long a turn takes before the reply is spoken.
    /// The model usually answers faster than a human would type, which reads
    /// as a bot; padding the tail makes it look like it thought about it.
    /// `0` disables the padding.
    #[serde(default)]
    #[knob(max = 60_000)]
    pub min_response_delay_ms: u64,
    /// What Aurora is told to aim for in `system.md` (`{reply_target}`).
    #[serde(default = "default_reply_target_chars")]
    #[knob(min = 1, max = 500)]
    pub reply_target_chars: usize,
    /// Rewrite once if the cleaned reply is longer than this.
    #[serde(default = "default_reply_soft_chars")]
    #[knob(min = 1, max = 500)]
    pub reply_soft_chars: usize,
    /// Ellipsis-clamp if the line is still longer after the rewrite.
    #[serde(default = "default_reply_hard_chars")]
    #[knob(min = 1, max = 500)]
    pub reply_hard_chars: usize,
}

/// When Aurora may join chat unasked (`ai::proactive`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Knobs)]
pub struct AiProactive {
    /// Switched by Mods on `/aurora`, not on the settings page.
    #[knob(form = false)]
    pub mode: Mode,
    /// Decision profile name; needed while a mode is on.
    pub profile: String,
    /// The max is the min of `candidate_age_secs`: a longer interval would
    /// let candidates expire before they are judged.
    #[knob(min = 5, max = 60)]
    pub interval_secs: u32,
    #[knob(min = 60, max = 600)]
    pub candidate_age_secs: u32,
    #[knob(min = 1, max = 50)]
    pub max_candidates: usize,
    /// 0 turns the check off.
    #[knob(max = 100)]
    pub fast_chat_max: usize,
    #[knob(max = 50)]
    pub context_messages: usize,
    #[knob(min = 1, max = 120)]
    pub context_age_mins: u32,
    /// Percent.
    #[knob(min = 1, max = 100)]
    pub min_speak: u8,
    #[knob(min = 1, max = 360)]
    pub decisions_per_hour: usize,
    #[knob(min = 1, max = 60)]
    pub turns_per_hour: usize,
    #[knob(max = 1440)]
    pub cooldown_mins: u32,
    /// Per Berlin day; 0 is no limit.
    #[knob(max = 100)]
    pub daily_messages: u32,
}

impl AiProactive {
    pub fn limits(&self) -> Limits {
        Limits {
            interval: SignedDuration::from_secs(self.interval_secs.into()),
            max_candidates: self.max_candidates,
            fast_chat_max: self.fast_chat_max,
            context_messages: self.context_messages,
            context_age: SignedDuration::from_mins(self.context_age_mins.into()),
            candidate_age: SignedDuration::from_secs(self.candidate_age_secs.into()),
            min_speak: self.min_speak,
            decisions_per_hour: self.decisions_per_hour,
            turns_per_hour: self.turns_per_hour,
            cooldown: SignedDuration::from_mins(self.cooldown_mins.into()),
            daily_messages: self.daily_messages,
        }
    }
}

fn default_persona_name() -> String {
    "Aurora".to_string()
}

fn default_reply_target_chars() -> usize {
    480
}

fn default_reply_soft_chars() -> usize {
    490
}

fn default_reply_hard_chars() -> usize {
    490
}

/// Upper bound for `ai.history.length` and `ai.history.n`.
pub const MAX_HISTORY_LENGTH: u64 = 5_000;
pub const DEFAULT_HISTORY_LENGTH: u64 = 200;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Knobs)]
pub struct AiHistory {
    #[knob(max = MAX_HISTORY_LENGTH)]
    pub length: u64,
    #[serde(default)]
    #[knob(min = 1, max = MAX_HISTORY_LENGTH)]
    pub n: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Knobs)]
pub struct AiRecap {
    /// Profile Recap paraphrases on. `None` / empty = Recap off.
    #[serde(default)]
    pub profile: Option<String>,
    #[knob(min = 1)]
    pub batch_size: u64,
    #[knob(min = 1)]
    pub max_notes: u64,
    pub merge_width: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Knobs)]
pub struct AiMemory {
    #[knob(min = 1)]
    pub soul_bytes: usize,
    #[knob(min = 1)]
    pub lore_bytes: usize,
    #[knob(min = 1)]
    pub user_bytes: usize,
    /// ADR-0003 renamed `state` to `scratch`. The alias reads settings.ron
    /// files written before the rename; the next dashboard save rewrites them
    /// under the new key, so no migration pass is needed.
    #[serde(alias = "state_bytes")]
    #[knob(min = 1)]
    pub scratch_bytes: usize,
    /// Text of Aurora's Watchlist, a Scratch note.
    #[knob(min = 1)]
    pub watchlist_bytes: usize,
    #[knob(min = 1)]
    pub inject_byte_budget: usize,
    #[serde(alias = "max_state_files")]
    pub max_scratch_files: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Knobs)]
pub struct AiDreamer {
    pub enabled: bool,
    /// Required profile name to run this agent on.
    #[knob(required_profile)]
    pub profile: String,
    pub run_at: String,
    /// Per model call. A night's rewrite is 9k to 29k output tokens, which a
    /// 60 tokens/s model cannot finish in the old 120 s. The max is what the
    /// LLM client allows (`OpenAiClient::MAX_CALL`).
    #[knob(min = 300, max = 600)]
    pub timeout_secs: u64,
    #[knob(min = 1, max = 200)]
    pub max_rounds: usize,
    /// Changes one Ritual may make: file writes, Scratch writes and deletes,
    /// and most rejected ones. Separate from the chat-turn cap
    /// (`AiAurora::max_writes_per_turn`): the dreamer may touch every file in
    /// one pass, so it defaults to the maximum.
    #[knob(min = 1, max = 64)]
    pub max_writes_per_turn: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Knobs)]
pub struct AiEmotesAgent {
    pub enabled: bool,
    /// Required Chat profile; its model must accept image input.
    #[knob(required_profile)]
    pub profile: String,
    /// Berlin-local wallclock for the priority batch.
    pub run_at: String,
    #[knob(min = 1, max = 500)]
    pub batch_size: usize,
    #[knob(min = 1)]
    pub min_usages: u32,
    #[knob(min = 1)]
    pub tryout_hours: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Knobs)]
pub struct AiGrok {
    /// Required profile name to run this agent on.
    #[knob(required_profile)]
    pub profile: String,
    /// Persona name for the `@grok` alias, used in chat-history identity push
    /// and chat-line rendering (mirrors `AiAurora::persona_name` for
    /// Aurora). Defaults to `"Grok"`. `#[serde(default = ...)]` keeps v1
    /// settings.ron reads forward-compatible without a migration sentinel.
    #[serde(default = "default_grok_persona_name")]
    pub persona_name: String,
}

impl Default for AiGrok {
    fn default() -> Self {
        Self {
            profile: "default".into(),
            persona_name: default_grok_persona_name(),
        }
    }
}

fn default_grok_persona_name() -> String {
    "Grok".to_string()
}

impl Default for AiProactive {
    fn default() -> Self {
        Self {
            mode: Mode::Disabled,
            profile: String::new(),
            interval_secs: 10,
            candidate_age_secs: 60,
            max_candidates: 20,
            fast_chat_max: 5,
            context_messages: 10,
            context_age_mins: 15,
            min_speak: 80,
            decisions_per_hour: 60,
            turns_per_hour: 15,
            cooldown_mins: 5,
            daily_messages: 10,
        }
    }
}

/// Rustlog-compatible chat-log API: startup prefill and the
/// `search_chat_archive` tool. `prefill_threshold` is `f64` compared as bits
/// to allow `Eq`.
#[derive(Debug, Clone, Serialize, Deserialize, Knobs)]
#[knobs(presence)]
pub struct AiChatLogs {
    /// Read once when the prefill and archive clients are built at startup.
    #[knob(restart)]
    pub base_url: String,
    #[serde(alias = "threshold")]
    pub prefill_threshold: f64,
}

impl PartialEq for AiChatLogs {
    fn eq(&self, other: &Self) -> bool {
        self.base_url == other.base_url
            && self.prefill_threshold.to_bits() == other.prefill_threshold.to_bits()
    }
}

impl Eq for AiChatLogs {}

/// PrivateBin's expiry keys. A service offers its own selection of them.
pub const PASTE_EXPIRES: &[&str] = &[
    "5min", "10min", "1hour", "1day", "1week", "1month", "1year", "never",
];

/// Aurora's `create_paste` tool.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Knobs)]
pub struct AiPaste {
    pub enabled: bool,
    /// Address of a PrivateBin service; the link in chat starts with it.
    pub base_url: String,
    /// One of [`PASTE_EXPIRES`].
    pub expires: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Knobs)]
#[knobs(presence)]
pub struct AiWeb {
    #[knob(restart)]
    pub base_url: String,
    #[knob(min = 1, restart)]
    pub timeout: u64,
    #[knob(min = 1, max = 10)]
    pub max_results: usize,
    #[knob(min = 1, max = 6)]
    pub max_rounds: usize,
    #[knob(restart)]
    pub cache_ttl_secs: u64,
    #[knob(min = 1, restart)]
    pub cache_capacity: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Knobs)]
#[knobs(presence)]
pub struct AiEmotes {
    pub include_global: bool,
    #[knob(min = 1)]
    pub refresh_interval_secs: u64,
    #[knob(min = 1, max = 200)]
    pub max_prompt_emotes: usize,
    pub min_baseline_emotes: usize,
    /// Emote codes always injected into the per-turn block (the persona's
    /// reflex emotes from the live persona prompt). Names absent from the
    /// baked glossary are dropped with a warning; the list must not exceed
    /// `max_prompt_emotes`. Owner-managed; not auto-synced from SOUL.md.
    #[serde(default = "default_pinned_emotes")]
    pub pinned_emotes: Vec<String>,
    pub base_url: Option<String>,
}

/// Seed pins to the documented soul-reflex codes that exist in the baked
/// glossary, so the reported "persona told to use emotes it isn't given" bug
/// is fixed out of the box. Owner extends via the dashboard.
fn default_pinned_emotes() -> Vec<String> {
    vec!["PepeLa".to_string(), "okjj".to_string()]
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Knobs)]
pub struct AiMedia {
    /// Required profile name to run this agent on.
    #[knob(required_profile)]
    pub profile: String,
    #[knob(min = 1)]
    pub timeout: u64,
    #[knob(min = bytesize::ByteSize::b(1))]
    pub max_image_size: bytesize::ByteSize,
    #[knob(min = bytesize::ByteSize::b(1))]
    pub max_pdf_size: bytesize::ByteSize,
    #[knob(min = bytesize::ByteSize::b(1))]
    pub max_audio_size: bytesize::ByteSize,
    #[knob(min = bytesize::ByteSize::b(1))]
    pub max_video_size: bytesize::ByteSize,
    #[knob(min = bytesize::ByteSize::b(1))]
    pub max_text_size: bytesize::ByteSize,
}

impl Default for AiAurora {
    fn default() -> Self {
        Self {
            profile: "default".into(),
            max_turn_rounds: 4,
            max_writes_per_turn: 8,
            persona_name: default_persona_name(),
            min_response_delay_ms: 0,
            reply_target_chars: default_reply_target_chars(),
            reply_soft_chars: default_reply_soft_chars(),
            reply_hard_chars: default_reply_hard_chars(),
        }
    }
}

impl Default for AiHistory {
    fn default() -> Self {
        Self {
            length: DEFAULT_HISTORY_LENGTH,
            n: 20,
        }
    }
}

impl Default for AiRecap {
    fn default() -> Self {
        Self {
            profile: None,
            batch_size: 40,
            max_notes: 8,
            merge_width: 3,
        }
    }
}

impl Default for AiMemory {
    fn default() -> Self {
        Self {
            soul_bytes: 4096,
            lore_bytes: 12_288,
            user_bytes: 4096,
            scratch_bytes: 2048,
            watchlist_bytes: 1024,
            inject_byte_budget: 24_576,
            max_scratch_files: 16,
        }
    }
}

impl Default for AiDreamer {
    fn default() -> Self {
        Self {
            enabled: true,
            profile: "default".into(),
            run_at: "04:00".into(),
            timeout_secs: 600,
            max_rounds: 20,
            max_writes_per_turn: 64,
        }
    }
}

impl Default for AiEmotesAgent {
    fn default() -> Self {
        Self {
            enabled: false,
            profile: "default".into(),
            run_at: "04:30".into(),
            batch_size: 50,
            min_usages: 10,
            tryout_hours: 72,
        }
    }
}

impl Default for AiChatLogs {
    fn default() -> Self {
        Self {
            base_url: "https://logs.zonian.dev".into(),
            prefill_threshold: 0.5,
        }
    }
}

impl Default for AiPaste {
    fn default() -> Self {
        Self {
            enabled: true,
            base_url: "https://paste.dismail.de/".into(),
            expires: "1week".into(),
        }
    }
}

impl Default for AiWeb {
    fn default() -> Self {
        Self {
            // SearXNG's own default port. 8080 is the bot's dashboard, so that
            // default could only ever 404 against ourselves.
            base_url: "http://localhost:8888/search".into(),
            timeout: 15,
            max_results: 5,
            max_rounds: 3,
            cache_ttl_secs: 300,
            cache_capacity: 100,
        }
    }
}

impl Default for AiEmotes {
    fn default() -> Self {
        Self {
            include_global: true,
            refresh_interval_secs: 3600,
            max_prompt_emotes: 20,
            min_baseline_emotes: 4,
            pinned_emotes: default_pinned_emotes(),
            base_url: None,
        }
    }
}

impl Default for AiMedia {
    fn default() -> Self {
        Self {
            profile: "default".into(),
            timeout: 60,
            max_image_size: bytesize::ByteSize::mib(10),
            max_pdf_size: bytesize::ByteSize::mib(25),
            max_audio_size: bytesize::ByteSize::mib(25),
            max_video_size: bytesize::ByteSize::mib(50),
            max_text_size: bytesize::ByteSize::mib(1),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_without_kind_deserializes_as_chat() {
        let p: AiProfile = ron::from_str(
            r#"(name: "x", provider: open_router, base_url: None, model: "m", timeout: 30, reasoning_effort: None, service_tier: None)"#,
        )
        .expect("legacy profile must parse");
        assert_eq!(p.kind, ProfileKind::Chat);
    }

    /// ADR-0003 renamed state -> scratch. Every settings.ron in the wild was
    /// written with the old keys; without the serde aliases they'd fail to
    /// parse (or silently fall back to defaults), quietly discarding whatever
    /// caps the operator had configured.
    #[test]
    fn ai_memory_reads_pre_adr0003_state_keys() {
        let legacy = r#"(
            soul_bytes: 1,
            lore_bytes: 2,
            user_bytes: 3,
            state_bytes: 4,
            watchlist_bytes: 7,
            inject_byte_budget: 5,
            max_state_files: 6,
        )"#;
        let m: AiMemory = ron::from_str(legacy).expect("legacy state_* keys must still parse");
        assert_eq!(m.scratch_bytes, 4);
        assert_eq!(m.max_scratch_files, 6);
    }

    /// `ai.prefill` became `ai.chat_logs` (and `threshold` became
    /// `prefill_threshold`). Without the aliases a stored override would
    /// parse as absent and silently switch prefill off.
    #[test]
    fn ai_overrides_read_legacy_prefill_section() {
        let legacy = r#"(prefill: (enabled: Some(true), threshold: Some(0.3)))"#;
        let o: AiOverrides = ron::from_str(legacy).expect("legacy prefill key must parse");
        assert_eq!(o.chat_logs.enabled, Some(true));
        assert_eq!(o.chat_logs.prefill_threshold, Some(0.3));
    }
}
