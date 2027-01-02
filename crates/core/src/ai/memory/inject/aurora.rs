//! Aurora chat-turn context: recent chat + nonce-fenced memory/scratch blocks.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use eyre::Result;
use tokio::sync::Mutex;

use crate::ai::chat_history::ChatHistoryBuffer;
use crate::ai::memory::store::MemoryStore;
use crate::ai::memory::types::FileKind;
use crate::ai::proactive::ProactiveHandle;
use crate::twitch::mouth::Agent;

use super::fence::{FenceLabel, body_with_links, fence_block};
use super::recent_chat::{render_recent_chat, user_pack_tier};

pub struct BuildOpts {
    pub inject_byte_budget: usize,
    pub nonce: String,
    pub primary_history: Option<Arc<Mutex<ChatHistoryBuffer>>>,
    pub primary_login: String,
    /// Which agent is speaking this turn. Drives the `(self)` tag in rendered
    /// recent-chat lines: a line is self iff `entry.agent == Some(current_agent)`.
    pub current_agent: Agent,
    /// `seq` of the message being answered. Aurora's rendered chat omits it.
    pub trigger_seq: Option<u64>,
    /// Lowercased Twitch login of the user that triggered this turn (i.e.
    /// `!ai` invoker). Empty string for the dreamer ritual (no speaker).
    /// Used by [`build_chat_turn_context`] to scope the injected user-file
    /// set down to chat-window users plus the speaker and recap identities.
    pub speaker_login: String,
    /// Numeric Twitch id of that user. Empty for the dreamer ritual.
    pub speaker_user_id: String,
    /// Inject every sheet, not only those of people in the chat window. Only the
    /// Ritual does.
    pub every_sheet: bool,
    /// Lowercased logins stamped on injected Recap Notes (caller-capped).
    /// Third packing tier after speaker and chat-window logins.
    pub recap_sheet_logins: BTreeSet<String>,
    /// Id to current lowercased login, for chatters known from outside the
    /// history buffer: the Ritual reads them from the transcript. Empty in a
    /// chat turn.
    pub current_logins: BTreeMap<String, String>,
    /// Verbatim tail: newest N lines that are not this agent's own.
    pub n: usize,
    /// When Recap is on, eligible lag lines may stretch the tail up to
    /// `n + batch_size` other-people lines (never adds extra own lines).
    pub batch_size: usize,
    /// Recap watermark seq; `0` when Recap is off.
    pub recap_through_seq: u64,
    /// When false, no stretch beyond the N-not-own window.
    pub recap_enabled: bool,
    /// Set in a Proactive Turn. It leaves out lines a mod removed, and the
    /// Watchlist, which has its own block there.
    pub removals: Option<Arc<ProactiveHandle>>,
    /// Return the Watchlist apart from the other notes.
    pub watchlist_apart: bool,
    /// Show Aurora the reasoning behind her earlier answers.
    pub reasoning: bool,
}

/// Result of [`build_chat_turn_context`].
///
/// The three fields exist so callers can route blocks to whichever message
/// maximises prompt-cache hits:
/// - `memory` holds SOUL/LORE/users (changes on dreamer runs only).
///   Lives in the system message so consecutive turns hit the prompt cache.
/// - `scratch` holds the `scratch/<slug>` blocks (every `write_scratch` /
///   `delete_scratch` mutates them). Lives in the user message so it can change
///   freely without invalidating the system-message cache.
/// - `recent_chat` holds the rolling per-turn chat history (volatile by
///   definition). Lives in the user message.
/// - `exchanges` continues it from Aurora's first answer on, as user and
///   assistant messages.
///
/// Any field may be empty.
pub struct ChatTurnContext {
    pub recent_chat: String,
    pub exchanges: Vec<llm::Message>,
    pub recent_users: BTreeMap<String, String>,
    pub memory: String,
    pub scratch: String,
    /// Fenced, with [`BuildOpts::watchlist_apart`]. Empty if there is none or it
    /// did not fit.
    pub watchlist: String,
    /// The Watchlist is in `watchlist` or `scratch`.
    pub shows_watchlist: bool,
    /// Ids of the user sheets whose body made it into `memory`.
    pub packed_user_ids: BTreeSet<String>,
}

/// Build the chat-turn injected context split into a recent-chat section and a
/// memory section. Callers place each in the message that maximizes prompt
/// caching: memory in the system message, recent chat in the user message.
pub async fn build_chat_turn_context(
    store: &MemoryStore,
    opts: BuildOpts,
) -> Result<ChatTurnContext> {
    let recent = render_recent_chat(&opts).await;
    let mentioned = recent.mentioned;

    let soul = store.read_kind(&FileKind::Soul).await?;
    let lore = store.read_kind(&FileKind::Lore).await?;
    let mut users = store.list_users().await?;
    let mut states = store.list_scratch().await?;
    if opts.removals.is_some() {
        states.retain(|f| !f.is_watchlist());
    }

    let mut memory_blocks: Vec<String> = Vec::new();
    memory_blocks.push(fence_block(FenceLabel::Soul, &opts.nonce, &soul.body));
    memory_blocks.push(fence_block(FenceLabel::Lore, &opts.nonce, &lore.body));

    // Scope user files to logins present in the chat window plus the speaker.
    // Users who didn't appear in either are excluded outright: the model only
    // needs character sheets for people it's actually about to talk to or
    // about. Without this filter, lurkers with recent `updated_at` would
    // crowd out the speaker's own file when the budget is tight.
    //
    // The Ritual wants every user file and skips the filter (`every_sheet`).
    let speaker_lc = opts.speaker_login.to_ascii_lowercase();
    // The id is the identity. The login on disk can be blank (a sheet the
    // dreamer created) or from before a rename, so the one seen in chat wins:
    // scoping, packing and the FILE header below all go by login.
    let mut logins: BTreeMap<&str, &str> = opts
        .current_logins
        .iter()
        .map(|(id, login)| (id.as_str(), login.as_str()))
        .collect();
    logins.extend(
        recent
            .users
            .iter()
            .map(|(login, id)| (id.as_str(), login.as_str())),
    );
    if !speaker_lc.is_empty() {
        logins.insert(&opts.speaker_user_id, &speaker_lc);
    }
    for f in &mut users {
        if let FileKind::User { user_id } = &f.kind
            && let Some(login) = logins.get(user_id.as_str())
        {
            f.frontmatter.username = Some((*login).to_string());
        }
    }
    if !opts.every_sheet {
        let mut scope: std::collections::BTreeSet<String> = mentioned.clone();
        if !speaker_lc.is_empty() {
            scope.insert(speaker_lc.clone());
        }
        for login in &opts.recap_sheet_logins {
            scope.insert(login.to_ascii_lowercase());
        }
        users.retain(|f| {
            let Some(login) = f.frontmatter.username.as_deref() else {
                return false;
            };
            scope.contains(&login.to_ascii_lowercase())
        });
    }

    // Pack speaker → chat-window logins → recap-only identities, newest-first
    // within each tier. Ensures the speaker's file always survives the
    // byte-budget packing loop below. When speaker_login is empty (dreamer),
    // tier 0 is unused and this collapses to mentioned → recap → updated_at.
    let recap_lc = &opts.recap_sheet_logins;
    users.sort_by(|a, b| {
        let a_login = a
            .frontmatter
            .username
            .as_deref()
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        let b_login = b
            .frontmatter
            .username
            .as_deref()
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        let a_tier = user_pack_tier(&a_login, &speaker_lc, &mentioned, recap_lc);
        let b_tier = user_pack_tier(&b_login, &speaker_lc, &mentioned, recap_lc);
        a_tier
            .cmp(&b_tier)
            .then_with(|| b.frontmatter.updated_at.cmp(&a.frontmatter.updated_at))
    });
    states.sort_by_key(|f| std::cmp::Reverse(f.frontmatter.updated_at));

    // Pack user blocks until the memory budget is hit. Scratch blocks get
    // whatever budget is left over so heavy LORE/user nights don't crowd them
    // out entirely; remaining scratch still pops as oldest-first drops.
    //
    // Priority only decides what fits. The blocks render in id order: with the
    // speaker first, every change of speaker rewrote the system message and
    // cost a local model a full prompt read (~20 s) in the middle of a streak.
    let mut total: usize = memory_blocks.iter().map(String::len).sum();
    let mut user_blocks: BTreeMap<String, String> = BTreeMap::new();
    for f in users.drain(..) {
        let FileKind::User { user_id } = &f.kind else {
            tracing::error!(?f.kind, "non-user file in user list, skipping");
            continue;
        };
        let label = FenceLabel::User {
            id: user_id,
            login: f.frontmatter.username.as_deref(),
            display_name: f.frontmatter.display_name.as_deref(),
            pronouns: f.frontmatter.pronouns.as_deref(),
        };
        let block = fence_block(
            label,
            &opts.nonce,
            &body_with_links(&f.frontmatter, &f.body),
        );
        if total + block.len() + 1 > opts.inject_byte_budget {
            break;
        }
        total += block.len() + 1;
        user_blocks.insert(user_id.clone(), block);
    }
    let packed_user_ids = user_blocks.keys().cloned().collect();
    memory_blocks.extend(user_blocks.into_values());

    let watchlist_bytes = store.caps().limit_for(&FileKind::watchlist());
    let mut watchlist = String::new();
    let mut shows_watchlist = false;
    let mut scratch_blocks: Vec<String> = Vec::new();
    for f in states.drain(..) {
        let FileKind::Scratch { slug } = &f.kind else {
            tracing::error!(?f.kind, "non-scratch file in scratch list, skipping");
            continue;
        };
        let label = FenceLabel::Scratch {
            slug,
            updated: crate::util::to_berlin(f.frontmatter.updated_at).date(),
        };
        let block = fence_block(label, &opts.nonce, &f.body);
        if total + block.len() + 1 > opts.inject_byte_budget {
            break;
        }
        total += block.len() + 1;
        shows_watchlist |= f.is_watchlist();
        // One that is too big stays an ordinary note, she could not save it back.
        if opts.watchlist_apart && f.is_watchlist() && f.body.len() <= watchlist_bytes {
            watchlist = block;
        } else {
            scratch_blocks.push(block);
        }
    }

    let memory = memory_blocks.join("\n");
    let scratch = scratch_blocks.join("\n");
    let recent_chat = recent.body;
    Ok(ChatTurnContext {
        recent_chat,
        exchanges: recent.exchanges,
        recent_users: recent.users,
        memory,
        scratch,
        watchlist,
        shows_watchlist,
        packed_user_ids,
    })
}
