//! 7TV emote catalog + SQLite meanings for AI prompt grounding.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};

use eyre::{Result, WrapErr as _, bail, eyre};
use serde::Deserialize;
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

use crate::{
    emote_tracker::{EmoteMeaningRow, EmoteTrackerHandle},
    settings::SettingsHandle,
    settings::ai::AiEmotes,
};
use twitch_1337_outbound::SendTraced as _;

/// User-facing wording for this module (`search_emotes` tool results).
pub mod msg {
    pub const CATALOG_UNAVAILABLE: &str = "Emote catalog is unavailable right now; use only the emote codes already provided in this turn's context.";

    pub fn no_match(query: &str) -> String {
        format!(
            "No emotes matched {query:?}. Use only the emote codes already provided in this turn's context; do not invent codes."
        )
    }
    /// `lines` is the newline-joined prompt-line list of `count` emotes.
    pub fn matches(query: &str, count: usize, lines: &str) -> String {
        format!("7TV emotes matching {query:?} ({count} shown). Use the exact codes:\n{lines}")
    }
}

const DEFAULT_BASE_URL: &str = "https://7tv.io/v3";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Max emotes returned by the on-demand `search_emotes` tool. Independent of
/// the per-turn `max_prompt_emotes` window — the tool exists to reach the full
/// catalog without bloating every prompt.
pub const SEARCH_EMOTES_LIMIT: usize = 20;

/// Build the 7TV emote-grounding provider once at startup (composition:
/// main / `TestBotBuilder` via `Services`). Enabled only when AI is on and
/// `ai.emotes` is set; if the emote tracker failed to open, grounding is
/// disabled and the bot continues.
pub fn build_emote_provider(
    ai_enabled: bool,
    settings: &SettingsHandle,
    emote_tracker: Option<Arc<EmoteTrackerHandle>>,
) -> Option<Arc<SevenTvEmoteProvider>> {
    if !ai_enabled || settings.load().ai.emotes.is_none() {
        return None;
    }
    let Some(tracker) = emote_tracker else {
        warn!(
            "ai.emotes is enabled but the emote tracker is unavailable; 7TV emote grounding disabled"
        );
        return None;
    };
    match SevenTvEmoteProvider::new(settings.clone(), tracker) {
        Ok(provider) => {
            info!("7TV emote meanings prompt grounding enabled");
            Some(Arc::new(provider))
        }
        Err(error) => {
            warn!(
                ?error,
                "Failed to initialize 7TV emote provider; emote grounding disabled"
            );
            None
        }
    }
}

/// Lazily refreshes the available 7TV catalog and builds an LLM prompt block
/// from the tracker active catalog and global REST set joined to SQLite meanings.
pub struct SevenTvEmoteProvider {
    settings: SettingsHandle,
    http: reqwest::Client,
    base_url: String,
    emote_tracker: Arc<EmoteTrackerHandle>,
    last_caps: parking_lot::Mutex<EmotesLiveCaps>,
    cache: Mutex<PromptCache>,
}

/// Live-readable knobs snapshotted from [`SettingsHandle`] on each use.
#[derive(Clone)]
struct EmotesLiveCaps {
    include_global: bool,
    refresh_interval: Duration,
    max_prompt_emotes: usize,
    min_baseline_emotes: usize,
    pinned_emotes: Vec<String>,
}

#[derive(Debug, Default)]
struct PromptCache {
    last_refresh: Option<Instant>,
    /// `channel` and `global` merged; what the readers get.
    emotes: Option<Vec<PromptEmote>>,
    /// Last good channel read: emotes, plus every active channel name.
    channel: (Vec<PromptEmote>, HashSet<String>),
    /// Last good global set.
    global: Vec<PromptEmote>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PromptEmote {
    name: String,
    appearance: String,
    meaning: Option<String>,
    usage: Option<String>,
    avoid: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct SevenTvEmoteSet {
    #[serde(default)]
    emotes: Vec<SevenTvEmote>,
}

#[derive(Debug, Clone, Deserialize)]
struct SevenTvEmote {
    id: String,
    name: String,
}

impl From<&AiEmotes> for EmotesLiveCaps {
    fn from(cfg: &AiEmotes) -> Self {
        Self {
            include_global: cfg.include_global,
            refresh_interval: Duration::from_secs(cfg.refresh_interval_secs),
            max_prompt_emotes: cfg.max_prompt_emotes,
            min_baseline_emotes: cfg.min_baseline_emotes.min(cfg.max_prompt_emotes),
            pinned_emotes: cfg.pinned_emotes.clone(),
        }
    }
}

/// Read the live-tunable emote knobs while the section is present.
fn live_caps_from_handle(settings: &SettingsHandle) -> Option<EmotesLiveCaps> {
    let snap = settings.load();
    snap.ai.emotes.as_ref().map(EmotesLiveCaps::from)
}

impl SevenTvEmoteProvider {
    /// Build a provider from a [`SettingsHandle`] and the emote-tracker handle.
    ///
    /// Channel emote names come from the tracker's active catalog joined to
    /// `emote_meanings`; globals are REST global ids ∩ meanings by id.
    ///
    /// `base_url` is resolved once at startup from the current snapshot;
    /// changing it requires a restart. All other emote knobs are read live
    /// per-call via [`Self::live_caps`].
    pub fn new(settings: SettingsHandle, emote_tracker: Arc<EmoteTrackerHandle>) -> Result<Self> {
        let snap = settings.load();
        let cfg = snap
            .ai
            .emotes
            .as_ref()
            .ok_or_else(|| eyre!("emotes not configured"))?;
        let initial_caps = EmotesLiveCaps::from(cfg);

        let http = twitch_1337_outbound::client()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .wrap_err("Failed to build 7TV HTTP client")?;

        let base_url = cfg
            .base_url
            .as_deref()
            .unwrap_or(DEFAULT_BASE_URL)
            .trim_end_matches('/')
            .to_string();

        Ok(Self {
            settings,
            http,
            base_url,
            emote_tracker,
            last_caps: parking_lot::Mutex::new(initial_caps),
            cache: Mutex::new(PromptCache::default()),
        })
    }

    /// Snapshot the live-tunable knobs from the current settings.
    ///
    /// Removing the section requires a restart. Until that happens, keep using
    /// the last configured values instead of silently switching to defaults.
    fn live_caps(&self) -> EmotesLiveCaps {
        let mut last_caps = self.last_caps.lock();
        if let Some(caps) = live_caps_from_handle(&self.settings) {
            *last_caps = caps;
        }
        last_caps.clone()
    }

    /// Return a turn-specific prompt block for the Twitch channel id.
    ///
    /// The backing catalog + meanings are refreshed at most once per
    /// configured interval, but ranking happens per turn so current chat emotes
    /// and the user instruction can influence which entries the model sees.
    pub async fn prompt_block_for_turn(
        &self,
        instruction: &str,
        scoring_chat: &str,
    ) -> Option<String> {
        let caps = self.live_caps();
        let emotes = self.prompt_emotes(&caps).await?;
        build_prompt_block(
            &emotes,
            caps.max_prompt_emotes,
            caps.min_baseline_emotes,
            &caps.pinned_emotes,
            instruction,
            scoring_chat,
        )
    }

    /// Rank the full available emote set against a free-text query for the
    /// on-demand `search_emotes` tool. Returns a chat-tool result string: up to
    /// [`SEARCH_EMOTES_LIMIT`] matches in the prompt-line format, or a graceful
    /// note when nothing matches / the catalog is unavailable. Unlike the
    /// per-turn block this ignores `max_prompt_emotes` and does not dedupe
    /// against the current turn's window.
    pub async fn search_emotes(&self, query: &str) -> String {
        let caps = self.live_caps();
        match self.prompt_emotes(&caps).await {
            Some(emotes) => build_search_block(&emotes, query, SEARCH_EMOTES_LIMIT),
            None => msg::CATALOG_UNAVAILABLE.to_string(),
        }
    }

    async fn prompt_emotes(&self, caps: &EmotesLiveCaps) -> Option<Vec<PromptEmote>> {
        let mut cache = self.cache.lock().await;
        let now = Instant::now();

        if cache
            .last_refresh
            .is_some_and(|last| now.duration_since(last) < caps.refresh_interval)
        {
            return cache.emotes.clone();
        }

        match self.refresh_prompt_emotes(caps, &mut cache).await {
            Ok(emotes) => {
                cache.last_refresh = Some(now);
                cache.emotes = emotes;
            }
            Err(e) => {
                cache.last_refresh = Some(now);
                cache.emotes = None;
                crate::log_handled!(warn, e, "Failed to refresh 7TV emote meanings");
            }
        }

        cache.emotes.clone()
    }

    /// Refresh both sources; one that fails keeps its last good result.
    async fn refresh_prompt_emotes(
        &self,
        caps: &EmotesLiveCaps,
        cache: &mut PromptCache,
    ) -> Result<Option<Vec<PromptEmote>>> {
        let mut had_error = false;
        match self.fetch_channel_prompt_emotes().await {
            Ok(channel) => cache.channel = channel,
            Err(e) => {
                crate::log_handled!(warn, e, "Failed to read channel emote catalog from tracker");
                had_error = true;
            }
        }
        let (mut emotes, channel_names) = cache.channel.clone();

        if caps.include_global {
            match self.fetch_global_prompt_emotes().await {
                Ok(global) => cache.global = global,
                Err(e) => {
                    crate::log_handled!(warn, e, "Failed to fetch global 7TV emotes");
                    had_error = true;
                }
            }
            merge_prompt_emotes(&mut emotes, channel_names, cache.global.clone());
        }

        if emotes.is_empty() {
            if had_error {
                bail!("7TV emote catalog refresh failed and no entries are available");
            }
            debug!("7TV emote pool is empty after joining catalog with meanings");
            return Ok(None);
        }

        Ok(Some(emotes))
    }

    /// Active channel emotes with a usable meaning, plus every active channel
    /// name: one without a meaning still hides a global of the same name.
    async fn fetch_channel_prompt_emotes(&self) -> Result<(Vec<PromptEmote>, HashSet<String>)> {
        let active = self.emote_tracker.list_active_emotes().await?;
        if active.is_empty() {
            return Ok(Default::default());
        }

        let ids: Vec<String> = active.iter().map(|row| row.emote_id.clone()).collect();
        let meanings = self.emote_tracker.list_emote_meanings_for_ids(&ids).await?;
        let meaning_by_id: HashMap<&str, &EmoteMeaningRow> = meanings
            .iter()
            .map(|row| (row.emote_id.as_str(), row))
            .collect();

        let mut emotes = Vec::new();
        let mut names = HashSet::new();
        for row in active {
            let name = row.name.trim();
            if name.is_empty() {
                continue;
            }
            names.insert(name.to_string());
            let Some(meaning) = meaning_by_id.get(row.emote_id.as_str()) else {
                continue;
            };
            if let Some(prompt) = prompt_emote_from_meaning(name, meaning) {
                emotes.push(prompt);
            }
        }

        Ok((emotes, names))
    }

    async fn fetch_global_prompt_emotes(&self) -> Result<Vec<PromptEmote>> {
        let global = self.fetch_global_emotes().await?;
        if global.is_empty() {
            return Ok(Vec::new());
        }

        let ids: Vec<String> = global.iter().map(|emote| emote.id.clone()).collect();
        let meanings = self.emote_tracker.list_emote_meanings_for_ids(&ids).await?;
        let meaning_by_id: HashMap<&str, &EmoteMeaningRow> = meanings
            .iter()
            .map(|row| (row.emote_id.as_str(), row))
            .collect();

        let mut emotes = Vec::new();
        for emote in global {
            let name = emote.name.trim();
            if name.is_empty() {
                continue;
            }
            let Some(meaning) = meaning_by_id.get(emote.id.as_str()) else {
                continue;
            };
            if let Some(prompt) = prompt_emote_from_meaning(name, meaning) {
                emotes.push(prompt);
            }
        }

        Ok(emotes)
    }

    async fn fetch_global_emotes(&self) -> Result<Vec<SevenTvEmote>> {
        let url = format!("{}/emote-sets/global", self.base_url);
        let set: SevenTvEmoteSet = self.get_json(&url).await?;
        Ok(set.emotes)
    }

    async fn get_json<T>(&self, url: &str) -> Result<T>
    where
        T: for<'de> Deserialize<'de>,
    {
        let response = self
            .http
            .get(url)
            .send_traced()
            .await
            .wrap_err_with(|| format!("Failed to send 7TV request to {url}"))?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            bail!("7TV request failed with status {status}: {body}");
        }

        response
            .json()
            .await
            .wrap_err_with(|| format!("Failed to parse 7TV response from {url}"))
    }
}

fn is_usable_meaning(row: &EmoteMeaningRow) -> bool {
    !normalize_prompt_field(&row.appearance).is_empty()
        || row
            .meaning
            .as_deref()
            .is_some_and(|value| !normalize_prompt_field(value).is_empty())
        || row
            .usage
            .as_deref()
            .is_some_and(|value| !normalize_prompt_field(value).is_empty())
}

fn prompt_emote_from_meaning(name: &str, row: &EmoteMeaningRow) -> Option<PromptEmote> {
    if !is_usable_meaning(row) {
        return None;
    }

    let appearance = normalize_prompt_field(&row.appearance);
    let meaning = row
        .meaning
        .as_deref()
        .map(normalize_prompt_field)
        .filter(|value| !value.is_empty());
    let usage = row
        .usage
        .as_deref()
        .map(normalize_prompt_field)
        .filter(|value| !value.is_empty());
    let avoid = row
        .avoid
        .as_deref()
        .map(normalize_prompt_field)
        .filter(|value| !value.is_empty());

    Some(PromptEmote {
        name: name.to_string(),
        appearance,
        meaning,
        usage,
        avoid,
    })
}

/// Append globals whose name is not in `taken`, the active channel names.
fn merge_prompt_emotes(
    channel: &mut Vec<PromptEmote>,
    mut taken: HashSet<String>,
    global: Vec<PromptEmote>,
) {
    for emote in global {
        if taken.insert(emote.name.clone()) {
            channel.push(emote);
        }
    }
}

fn build_prompt_block(
    emotes: &[PromptEmote],
    max_prompt_emotes: usize,
    min_baseline_emotes: usize,
    pinned_emotes: &[String],
    instruction: &str,
    scoring_chat: &str,
) -> Option<String> {
    let lines = select_prompt_emotes(
        emotes,
        max_prompt_emotes,
        min_baseline_emotes,
        pinned_emotes,
        instruction,
        scoring_chat,
    )
    .into_iter()
    .map(format_prompt_emote_line)
    .collect::<Vec<_>>();

    if lines.is_empty() {
        return None;
    }

    // The "do not invent" rule is reconciled with the search_emotes tool: the
    // tool is registered whenever this block is present, so the model is told
    // it may reach for codes beyond the window via the tool — never fabricate.
    Some(format!(
        "\n\n7TV emotes available in this channel:\nUse at most one emote in a normal reply, and only when it fits what you just wrote; a reply without one is fine. Do not reuse the emote from your previous line. Use two emotes only when the chat moment is obviously hype, chaotic, or spammy. Prefer emotes recently used by chat when they fit. Use only the exact emote codes listed below or returned by the search_emotes tool; if you want an emote for a feeling that is not shown, call search_emotes to find one. Never invent or alter emote codes.\n{}",
        lines.join("\n")
    ))
}

/// Pick which emotes to inject this turn, in three deduped layers capped by
/// `max_prompt_emotes`:
/// 1. **Pinned core** — `pinned_emotes`, in list order, for the persona's
///    reflex emotes; only those present in the available set are injected
///    (absent pins are dropped). This guarantees soul-reflex emotes are always
///    in-window when they exist in the catalog.
/// 2. **Scored** — anything seen in recent chat, or whose name/appearance/meaning/usage
///    shares 4+ char terms with the current instruction.
/// 3. **Baseline fill** — pool-order fallbacks, until at least
///    `min_baseline_emotes` total are present, so the model always has a
///    baseline vocabulary.
///
/// No emote appears in more than one layer (deduped by pool index).
fn select_prompt_emotes<'a>(
    emotes: &'a [PromptEmote],
    max_prompt_emotes: usize,
    min_baseline_emotes: usize,
    pinned_emotes: &[String],
    instruction: &str,
    scoring_chat: &str,
) -> Vec<&'a PromptEmote> {
    if max_prompt_emotes == 0 {
        return Vec::new();
    }
    let mut picked: Vec<&PromptEmote> = Vec::with_capacity(max_prompt_emotes);
    let mut picked_indexes: HashSet<usize> = HashSet::new();

    // Layer 1: pinned core.
    for name in pinned_emotes {
        if picked.len() >= max_prompt_emotes {
            break;
        }
        if let Some((index, emote)) = emotes.iter().enumerate().find(|(_, e)| e.name == *name)
            && picked_indexes.insert(index)
        {
            picked.push(emote);
        }
    }

    // Layer 2: scored.
    let context_terms = searchable_terms(instruction);
    let scored: Vec<(usize, usize, usize, &PromptEmote)> = emotes
        .iter()
        .enumerate()
        .map(|(index, emote)| {
            let recent_count = recent_emote_count(scoring_chat, &emote.name);
            let context_score = context_match_score(emote, &context_terms);
            (index, recent_count, context_score, emote)
        })
        .collect();

    let mut scoring: Vec<&(usize, usize, usize, &PromptEmote)> = scored
        .iter()
        .filter(|(_, r, c, _)| *r > 0 || *c > 0)
        .collect();
    scoring.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| a.0.cmp(&b.0))
    });

    for entry in &scoring {
        if picked.len() >= max_prompt_emotes {
            break;
        }
        if picked_indexes.insert(entry.0) {
            picked.push(entry.3);
        }
    }

    // Layer 3: baseline fill.
    let baseline_floor = min_baseline_emotes.min(max_prompt_emotes);
    if picked.len() < baseline_floor {
        for (index, _, _, emote) in &scored {
            if picked.len() >= baseline_floor {
                break;
            }
            if picked_indexes.insert(*index) {
                picked.push(emote);
            }
        }
    }
    picked
}

/// Render the `search_emotes` tool result: up to `limit` ranked matches in the
/// prompt-line format, or a graceful note when nothing matches.
fn build_search_block(emotes: &[PromptEmote], query: &str, limit: usize) -> String {
    let matches = select_search_emotes(emotes, query, limit);
    if matches.is_empty() {
        return msg::no_match(query);
    }
    let lines = matches
        .into_iter()
        .map(format_prompt_emote_line)
        .collect::<Vec<_>>();
    msg::matches(query, lines.len(), &lines.join("\n"))
}

/// Rank the full available set against a free-text query, returning the top
/// `limit` matches. Reuses the prompt-block term scorer (`searchable_terms` +
/// `terms_match`) over name + appearance + meaning + usage, plus a strong bonus
/// for a case-insensitive partial name match so the model can look an emote up
/// by code. Zero-score entries are dropped (graceful empty when nothing matches).
fn select_search_emotes<'a>(
    emotes: &'a [PromptEmote],
    query: &str,
    limit: usize,
) -> Vec<&'a PromptEmote> {
    let terms = searchable_terms(query);
    let query_lc = query.trim().to_lowercase();
    let mut scored: Vec<(usize, usize, &PromptEmote)> = emotes
        .iter()
        .enumerate()
        .map(|(index, emote)| (search_match_score(emote, &terms, &query_lc), index, emote))
        .filter(|(score, _, _)| *score > 0)
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored
        .into_iter()
        .take(limit)
        .map(|(_, _, emote)| emote)
        .collect()
}

fn search_match_score(emote: &PromptEmote, query_terms: &[String], query_lc: &str) -> usize {
    let mut score = 0;
    if query_lc.len() >= 2 && emote.name.to_lowercase().contains(query_lc) {
        score += 10;
    }
    if !query_terms.is_empty() {
        let emote_terms = searchable_terms(&searchable_fields(emote));
        score += query_terms
            .iter()
            .filter(|query| emote_terms.iter().any(|term| terms_match(query, term)))
            .count();
    }
    score
}

fn format_prompt_emote_line(emote: &PromptEmote) -> String {
    let mut line = format!("- {}", emote.name);
    if !emote.appearance.is_empty() {
        line.push_str("; appearance=");
        line.push_str(&emote.appearance);
    }
    if let Some(meaning) = emote.meaning.as_deref() {
        line.push_str("; meaning=");
        line.push_str(meaning);
    }
    if let Some(usage) = emote.usage.as_deref() {
        line.push_str("; use=");
        line.push_str(usage);
    }
    if let Some(avoid) = emote.avoid.as_deref() {
        line.push_str("; avoid=");
        line.push_str(avoid);
    }
    line
}

fn recent_emote_count(recent_chat: &str, emote_name: &str) -> usize {
    recent_chat
        .split_whitespace()
        .filter(|token| token_matches_emote(token, emote_name))
        .count()
}

fn token_matches_emote(token: &str, emote_name: &str) -> bool {
    token == emote_name || trim_wrapping_chat_punctuation(token) == emote_name
}

fn trim_wrapping_chat_punctuation(token: &str) -> &str {
    token.trim_matches(|c| {
        matches!(
            c,
            ',' | '.' | '!' | ';' | '"' | '\'' | '(' | ')' | '[' | ']' | '{' | '}'
        )
    })
}

fn context_match_score(emote: &PromptEmote, context_terms: &[String]) -> usize {
    if context_terms.is_empty() {
        return 0;
    }

    let emote_terms = searchable_terms(&searchable_fields(emote));

    context_terms
        .iter()
        .filter(|query| emote_terms.iter().any(|term| terms_match(query, term)))
        .count()
}

fn searchable_fields(emote: &PromptEmote) -> String {
    let mut fields = emote.name.clone();
    if !emote.appearance.is_empty() {
        fields.push(' ');
        fields.push_str(&emote.appearance);
    }
    if let Some(meaning) = emote.meaning.as_deref() {
        fields.push(' ');
        fields.push_str(meaning);
    }
    if let Some(usage) = emote.usage.as_deref() {
        fields.push(' ');
        fields.push_str(usage);
    }
    fields
}

fn searchable_terms(text: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    text.split(|c: char| !c.is_alphanumeric())
        .map(str::to_lowercase)
        .filter(|term| term.len() >= 4 && !is_context_stopword(term))
        .filter(|term| seen.insert(term.clone()))
        .collect()
}

fn is_context_stopword(term: &str) -> bool {
    matches!(
        term,
        "eine"
            | "einer"
            | "einem"
            | "einen"
            | "etwas"
            | "wenn"
            | "oder"
            | "nicht"
            | "bitte"
            | "reply"
            | "message"
            | "author"
            | "parent"
            | "user"
            | "chat"
            | "channel"
    )
}

fn terms_match(query: &str, term: &str) -> bool {
    query == term
        || (query.len() >= 5
            && term.len() >= 5
            && (query.starts_with(term) || term.starts_with(query)))
}

fn normalize_prompt_field(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prompt_emote(name: &str, appearance: &str) -> PromptEmote {
        PromptEmote {
            name: name.into(),
            appearance: appearance.into(),
            meaning: None,
            usage: None,
            avoid: None,
        }
    }

    fn prompt_emote_full(
        name: &str,
        appearance: &str,
        meaning: Option<&str>,
        usage: Option<&str>,
        avoid: Option<&str>,
    ) -> PromptEmote {
        PromptEmote {
            name: name.into(),
            appearance: appearance.into(),
            meaning: meaning.map(str::to_string),
            usage: usage.map(str::to_string),
            avoid: avoid.map(str::to_string),
        }
    }

    #[test]
    fn prompt_block_picks_and_orders_emotes() {
        struct Case {
            label: &'static str,
            emotes: Vec<PromptEmote>,
            max: usize,
            baseline: usize,
            pinned: &'static [&'static str],
            message: &'static str,
            chat: &'static str,
            /// Names in block order; `None` means no block at all.
            expected: Option<&'static [&'static str]>,
        }
        let local = || {
            prompt_emote_full(
                "LocalEmote",
                "lokaler Channel-Insider",
                None,
                Some("wenn der Chat den Insider anspricht"),
                None,
            )
        };
        let plain = |names: &[&str]| -> Vec<PromptEmote> {
            names
                .iter()
                .map(|name| prompt_emote(name, "platzhalter"))
                .collect()
        };
        let cases = [
            Case {
                label: "emotes seen in recent chat rank first",
                emotes: vec![
                    prompt_emote_full("KEKW", "lachen", None, Some("wenn etwas lustig ist"), None),
                    local(),
                ],
                max: 2,
                baseline: 2,
                pinned: &[],
                message: "sag etwas lustiges",
                chat: "## Recent chat (#main)\n[13:37] bob: LocalEmote",
                expected: Some(&["LocalEmote", "KEKW"]),
            },
            Case {
                label: "a context match outranks pool order",
                emotes: vec![
                    local(),
                    prompt_emote_full(
                        "KEKW",
                        "lachen",
                        Some("etwas ist lustig"),
                        Some("bei Witzen oder Fail-Momenten"),
                        None,
                    ),
                ],
                max: 2,
                baseline: 2,
                pinned: &[],
                message: "sag etwas lustiges",
                chat: "",
                expected: Some(&["KEKW", "LocalEmote"]),
            },
            Case {
                label: "baseline 0 drops zero-score emotes",
                emotes: vec![
                    prompt_emote("Hit", "lustig"),
                    prompt_emote("Idle", "nichts dergleichen"),
                ],
                max: 8,
                baseline: 0,
                pinned: &[],
                message: "etwas lustiges",
                chat: "",
                expected: Some(&["Hit"]),
            },
            Case {
                label: "the baseline fills in pool order without scoring hits",
                emotes: plain(&["First", "Second", "Third"]),
                max: 8,
                baseline: 2,
                pinned: &[],
                message: "hi",
                chat: "",
                expected: Some(&["First", "Second"]),
            },
            Case {
                label: "max 0 yields no block",
                emotes: plain(&["A"]),
                max: 0,
                baseline: 0,
                pinned: &[],
                message: "hi",
                chat: "",
                expected: None,
            },
            Case {
                label: "a pinned emote leads even without scoring",
                emotes: plain(&["First", "Second", "PinnedReflex"]),
                max: 8,
                baseline: 2,
                pinned: &["PinnedReflex"],
                message: "hi",
                chat: "",
                expected: Some(&["PinnedReflex", "First"]),
            },
            Case {
                label: "a pin missing from the catalog is dropped",
                emotes: plain(&["First"]),
                max: 8,
                baseline: 1,
                pinned: &["Ghost"],
                message: "hi",
                chat: "",
                expected: Some(&["First"]),
            },
            Case {
                label: "a pinned, scored and baseline emote appears once",
                emotes: vec![
                    prompt_emote("KEKW", "lustig lachen"),
                    prompt_emote("Filler", "platzhalter"),
                ],
                max: 8,
                baseline: 4,
                pinned: &["KEKW"],
                message: "etwas lustig",
                chat: "KEKW KEKW",
                expected: Some(&["KEKW", "Filler"]),
            },
            Case {
                label: "max also caps the pinned emotes",
                emotes: plain(&["A", "B", "C"]),
                max: 2,
                baseline: 0,
                pinned: &["A", "B", "C"],
                message: "hi",
                chat: "",
                expected: Some(&["A", "B"]),
            },
        ];
        for case in cases {
            let label = case.label;
            let pinned: Vec<String> = case.pinned.iter().map(|name| (*name).into()).collect();
            let prompt = build_prompt_block(
                &case.emotes,
                case.max,
                case.baseline,
                &pinned,
                case.message,
                case.chat,
            );
            let names: Option<Vec<&str>> = prompt.as_deref().map(|prompt| {
                prompt
                    .lines()
                    .filter_map(|line| Some(line.strip_prefix("- ")?.split_once(';')?.0))
                    .collect()
            });
            assert_eq!(names.as_deref(), case.expected, "{label}:\n{prompt:?}");
        }
    }

    #[test]
    fn search_ranks_matches_and_stops_at_the_limit() {
        for (label, emotes, query, limit, expected) in [
            (
                "a name match ranks above a term match",
                vec![
                    prompt_emote("Lachen", "pepe lacht"),
                    prompt_emote("PepeLaugh", "irgendwas"),
                ],
                "pepe",
                10,
                vec!["PepeLaugh", "Lachen"],
            ),
            (
                "an appearance term matches, others are left out",
                vec![
                    prompt_emote("KEKW", "lachen wenn etwas lustig ist"),
                    prompt_emote("Sadge", "traurig sein"),
                ],
                "lustig",
                10,
                vec!["KEKW"],
            ),
            (
                "the limit cuts the list",
                (0..3)
                    .map(|i| prompt_emote(&format!("Laugh{i}"), "lachen lustig moment"))
                    .collect(),
                "lachen",
                2,
                vec!["Laugh0", "Laugh1"],
            ),
        ] {
            let names: Vec<&str> = select_search_emotes(&emotes, query, limit)
                .iter()
                .map(|e| e.name.as_str())
                .collect();
            assert_eq!(names, expected, "{label}");
        }
    }

    fn make_emotes_handle(max_prompt_emotes: usize) -> crate::settings::SettingsHandle {
        use crate::settings::Settings;

        let mut s = Settings::compiled_defaults();
        s.ai.emotes = Some(AiEmotes {
            max_prompt_emotes,
            min_baseline_emotes: 0,
            ..AiEmotes::default()
        });
        SettingsHandle::from_settings(s)
    }

    #[tokio::test]
    async fn provider_keeps_last_live_caps_after_emotes_section_is_removed() {
        crate::install_crypto_provider();
        let dir = tempfile::tempdir().unwrap();
        let tracker = Arc::new(
            EmoteTrackerHandle::open(&dir.path().join(crate::emote_tracker::DB_FILENAME)).unwrap(),
        );
        let settings = make_emotes_handle(5);
        let provider = SevenTvEmoteProvider::new(settings.clone(), tracker).unwrap();
        assert_eq!(provider.live_caps().max_prompt_emotes, 5);

        let mut snapshot = (*settings.load()).clone();
        snapshot.ai.emotes.as_mut().unwrap().max_prompt_emotes = 7;
        settings.store(Arc::new(snapshot));
        assert_eq!(provider.live_caps().max_prompt_emotes, 7);

        let mut snapshot = (*settings.load()).clone();
        snapshot.ai.emotes = None;
        settings.store(Arc::new(snapshot));

        let caps = provider.live_caps();
        assert_eq!(caps.max_prompt_emotes, 7);
        assert_eq!(caps.min_baseline_emotes, 0);
    }

    fn tracker_test_settings(
        mock_uri: &str,
        include_global: bool,
    ) -> crate::settings::SettingsHandle {
        use crate::settings::Settings;

        let mut s = Settings::compiled_defaults();
        s.ai.emotes = Some(AiEmotes {
            base_url: Some(mock_uri.to_string()),
            include_global,
            refresh_interval_secs: 0,
            ..AiEmotes::default()
        });
        SettingsHandle::from_settings(s)
    }

    async fn seed_tracker_emote(
        handle: &EmoteTrackerHandle,
        emote_id: &str,
        name: &str,
        appearance: &str,
        meaning: Option<&str>,
        usage: Option<&str>,
        avoid: Option<&str>,
    ) {
        handle.upsert_emote(emote_id, name, true, 1).await.unwrap();
        handle
            .upsert_emote_meaning(emote_id, appearance, meaning, usage, avoid, 1)
            .await
            .unwrap();
    }

    async fn tracker_test_provider(
        mock_uri: &str,
        tracker: Arc<EmoteTrackerHandle>,
        include_global: bool,
    ) -> SevenTvEmoteProvider {
        let settings = tracker_test_settings(mock_uri, include_global);
        SevenTvEmoteProvider::new(settings, tracker).unwrap()
    }

    #[tokio::test]
    async fn globals_rest_intersect_meanings_by_id() {
        crate::install_crypto_provider();

        let mock = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/emote-sets/global"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "global",
                    "emotes": [
                        {"id": "global-kekw", "name": "KEKW"},
                        {"id": "global-peepo", "name": "peepoHappy"},
                        {"id": "global-silent", "name": "SilentEmote"}
                    ]
                })),
            )
            .expect(1)
            .mount(&mock)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let handle = Arc::new(
            EmoteTrackerHandle::open(&dir.path().join(crate::emote_tracker::DB_FILENAME)).unwrap(),
        );
        seed_tracker_emote(
            &handle,
            "tracker-1",
            "TrackerOnly",
            "from the SQLite catalog",
            None,
            None,
            None,
        )
        .await;
        // Not an active channel emote: only the global path can surface it.
        handle
            .upsert_emote("global-kekw", "KEKW", false, 1)
            .await
            .unwrap();
        handle
            .upsert_emote_meaning("global-kekw", "global emote", None, None, None, 1)
            .await
            .unwrap();
        // Chat renders the channel's SilentEmote, which has no meaning yet, so
        // the global one's meaning would describe the wrong emote.
        handle
            .upsert_emote("channel-silent", "SilentEmote", true, 1)
            .await
            .unwrap();
        handle
            .upsert_emote("global-silent", "SilentEmote", false, 1)
            .await
            .unwrap();
        handle
            .upsert_emote_meaning("global-silent", "another emote", None, None, None, 1)
            .await
            .unwrap();

        let provider = tracker_test_provider(&mock.uri(), handle, true).await;
        let prompt = provider
            .prompt_block_for_turn("hi", "")
            .await
            .expect("prompt block should be available");

        assert!(
            prompt.contains("- TrackerOnly;"),
            "tracker channel emote missing:\n{prompt}"
        );
        assert!(
            prompt.contains("- KEKW;"),
            "global REST emote missing:\n{prompt}"
        );
        assert!(
            !prompt.contains("peepoHappy"),
            "global without meaning row must be omitted:\n{prompt}"
        );
        assert!(
            !prompt.contains("SilentEmote"),
            "global must not describe a channel emote of the same name:\n{prompt}"
        );

        mock.verify().await;
    }

    #[tokio::test]
    async fn failed_source_keeps_its_last_good_emotes() {
        crate::install_crypto_provider();

        let mock = wiremock::MockServer::start().await;
        // One good answer; every later request gets wiremock's 404.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/emote-sets/global"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "global",
                    "emotes": [
                        {"id": "global-kekw", "name": "KEKW"},
                        {"id": "global-silent", "name": "SilentEmote"}
                    ]
                })),
            )
            .up_to_n_times(1)
            .mount(&mock)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join(crate::emote_tracker::DB_FILENAME);
        let handle = Arc::new(EmoteTrackerHandle::open(&db_path).unwrap());
        seed_tracker_emote(
            &handle,
            "tracker-1",
            "TrackerOnly",
            "from the SQLite catalog",
            None,
            None,
            None,
        )
        .await;
        // Active without a meaning: hides the global of the same name.
        handle
            .upsert_emote("channel-silent", "SilentEmote", true, 1)
            .await
            .unwrap();
        for id in ["global-kekw", "global-silent"] {
            handle
                .upsert_emote_meaning(id, "global emote", None, None, None, 1)
                .await
                .unwrap();
        }

        let provider = tracker_test_provider(&mock.uri(), handle, true).await;
        for (step, break_channel) in [
            ("both sources work", false),
            ("7TV fails", false),
            ("channel read fails too", true),
        ] {
            if break_channel {
                rusqlite::Connection::open(&db_path)
                    .unwrap()
                    .execute_batch("ALTER TABLE emotes RENAME TO emotes_gone;")
                    .unwrap();
            }
            let prompt = provider
                .prompt_block_for_turn("hi", "")
                .await
                .expect("prompt block should be available");
            assert!(
                prompt.contains("- TrackerOnly;"),
                "{step}: channel emote missing:\n{prompt}"
            );
            assert!(
                prompt.contains("- KEKW;"),
                "{step}: global emote missing:\n{prompt}"
            );
            assert!(
                !prompt.contains("SilentEmote"),
                "{step}: global must not describe a channel emote of the same name:\n{prompt}"
            );
        }

        let mut snapshot = (*provider.settings.load()).clone();
        snapshot.ai.emotes.as_mut().unwrap().include_global = false;
        provider.settings.store(Arc::new(snapshot));
        let prompt = provider
            .prompt_block_for_turn("hi", "")
            .await
            .expect("channel emotes should stay available");
        assert!(prompt.contains("- TrackerOnly;"));
        assert!(
            !prompt.contains("KEKW"),
            "disabled globals must not come from the cache:\n{prompt}"
        );
    }

    #[tokio::test]
    async fn active_emote_without_usable_meaning_is_excluded() {
        crate::install_crypto_provider();

        let mock = wiremock::MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let handle = Arc::new(
            EmoteTrackerHandle::open(&dir.path().join(crate::emote_tracker::DB_FILENAME)).unwrap(),
        );
        handle
            .upsert_emote("tracker-1", "SilentEmote", true, 1)
            .await
            .unwrap();
        handle
            .upsert_emote_meaning("tracker-1", "   ", None, None, Some("never"), 1)
            .await
            .unwrap();

        let provider = tracker_test_provider(&mock.uri(), handle, false).await;
        assert!(provider.prompt_block_for_turn("hi", "").await.is_none());
    }
}
