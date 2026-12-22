//! AI memory v2: per-user sheets (`users/<id>.md`), chat `LORE.md` and bot
//! `SOUL.md` as markdown under `$DATA_DIR/memories/`, plus sibling Scratch
//! (`memories/scratch/`), not a tier of Memory (ADR-0003, CONTEXT.md).
//!
//! Permissions: [`Writer::may_write`](writer::Writer) decides who may write
//! what. SOUL is dreamer-only, never in Grok's manifest and never writable from
//! any chat turn. Grok is read-only: it gets no bodies, only a paths-only
//! manifest and `read_memory(path)` allowlisted against it. In Aurora turns
//! LORE needs moderator+, a regular writes only their own sheet, and regulars
//! write/delete only scratch they created.
//!
//! Sheet ids are never minted by the model: `write_file` refuses an id that
//! is not in this turn's chat (for the dreamer, the transcript lines
//! `HH:MM:SS  login#<user-id>: text`) or an existing sheet. Without this the
//! dreamer invented ids for logins it read, creating duplicate sheets no
//! Twitch account owns.
//!
//! Backups: each Ritual first copies Memory and Scratch to
//! `memories/backups/<date>/`, the date of the Transcript it is about to read,
//! and keeps seven nights. Restore a file by pasting it into the dashboard
//! editor. Forget deletes the sheet from every copy.
//!
//! Dreamer: `enabled`/`run_at` are re-read when the sleep ends; a date already
//! rotated is never rotated again (a later `run_at` would rename today.md
//! over it). A night that fails before its first write is retried twice, five
//! minutes apart; one that fails later is not, since the day is partly in
//! memory already. A file that fails to parse is skipped with a `warn`, never
//! failing a turn or the dashboard list.
//!
//! Recap is not Memory: its notes (`chat-recap.ron`) are viewer-steerable, so
//! they go nonce-fenced into the user message before Recent Chat, never the
//! system message.

pub mod frontmatter;
pub mod inject;
pub mod ritual;
pub mod sanitize;
pub mod store;
pub mod tools;
pub mod transcript;
pub mod types;
pub mod writer;

pub use ritual::{run_ritual, spawn_ritual};
pub use store::{MemoryStore, WriteError};
pub use tools::{
    MemoryExecutor, MemoryExecutorOpts, chat_turn_tools, dreamer_tools, grok_chat_turn_tools,
};
pub use transcript::TranscriptWriter;
pub use types::{Caps, FileKind, Frontmatter, MemoryFile, Role};
pub use writer::Writer;

/// Memory v2 bundle: store handle and transcript writer.
#[derive(Clone)]
pub struct AiMemoryV2 {
    pub store: MemoryStore,
    pub transcript: TranscriptWriter,
}

/// Construct the AI memory v2 bundle. `None` when `[ai]` is absent from
/// `config.toml`.
///
/// `store` is built once in main.rs (or by tests) and shared with the web
/// dashboard via [`crate::Services::memory_store`]. Sharing the same `Arc`-
/// backed store keeps the per-path mutex map coherent across the bot's
/// IRC handlers, the dreamer ritual, and the dashboard editor — two
/// distinct stores would silently race past each other's locks and break
/// byte-cap enforcement.
pub async fn build_ai_memory_v2(
    ai_present: bool,
    store: MemoryStore,
) -> eyre::Result<Option<AiMemoryV2>> {
    if !ai_present {
        return Ok(None);
    }

    let transcript = TranscriptWriter::open(store.memories_dir()).await?;
    Ok(Some(AiMemoryV2 { store, transcript }))
}
