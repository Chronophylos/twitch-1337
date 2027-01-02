pub const PRESET: &str = include_str!("../assets/prompts/preset.ron");
pub const DREAMER: &str = include_str!("../assets/prompts/dreamer.md");
pub const EMOTES_AGENT: &str = include_str!("../assets/prompts/emotes_agent.md");
pub const RECAP: &str = include_str!("../assets/prompts/recap.md");
pub const SEED_SOUL: &str = include_str!("../assets/prompts/seed_soul.md");
/// Aurora's second look at her own reply (system message).
pub const AURORA_CHECK: &str = include_str!("../assets/prompts/aurora/check.md");
/// Rat guard policy (system message): classifies one anonymous chat line.
pub const COUNCIL_GUARD: &str = include_str!("../assets/prompts/council/guard.md");

/// Bodies referenced by `File(...)` entries in [`PRESET`], keyed by the path
/// the preset names. Baked, not read from disk — a new `File(...)` entry needs
/// a line here or the preset fails to resolve.
pub const PRESET_FILES: &[(&str, &str)] = &[
    (
        "aurora/core.md",
        include_str!("../assets/prompts/aurora/core.md"),
    ),
    (
        "aurora/instructions.md",
        include_str!("../assets/prompts/aurora/instructions.md"),
    ),
    (
        "aurora/observed.md",
        include_str!("../assets/prompts/aurora/observed.md"),
    ),
    (
        "grok/core.md",
        include_str!("../assets/prompts/grok/core.md"),
    ),
    (
        "grok/instructions.md",
        include_str!("../assets/prompts/grok/instructions.md"),
    ),
];

/// Decision question for `!spoiler`: instruction plus one description per
/// category key; `{{ game }}` is substituted at runtime.
pub const SPOILER_QUESTION: &str = include_str!("../assets/prompts/spoiler/question.ron");
