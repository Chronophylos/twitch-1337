//! Public types shared across the v2 memory module.

use std::collections::BTreeMap;
use std::path::PathBuf;

use jiff::Timestamp;

use super::writer::AURORA_ID;

/// Twitch role of the viewer who invoked a Turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum Role {
    Regular = 0,
    Moderator = 1,
    Broadcaster = 2,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Regular => "regular",
            Role::Moderator => "moderator",
            Role::Broadcaster => "broadcaster",
        }
    }
}

/// Identifies one file under `memories/`.
///
/// ADR-0003: `Soul`/`Lore`/`User` are Memory; `Scratch` is not. The enum (and
/// `MemoryStore`) deliberately span both — the glossary governs domain
/// language, not type names, and renaming the container would migrate every
/// prod file for no domain gain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileKind {
    Soul,
    Lore,
    User { user_id: String },
    Scratch { slug: String },
}

impl FileKind {
    /// The Scratch note that is Aurora's Watchlist if she owns it, see
    /// [`MemoryFile::is_watchlist`].
    pub fn watchlist() -> Self {
        Self::Scratch {
            slug: WATCHLIST_SLUG.to_owned(),
        }
    }

    pub fn has_watchlist_name(&self) -> bool {
        matches!(self, Self::Scratch { slug } if slug == WATCHLIST_SLUG)
    }

    /// `memory.kind` of signals.
    pub fn metric_label(&self) -> &'static str {
        match self {
            FileKind::Soul => "soul",
            FileKind::Lore => "lore",
            FileKind::User { .. } => "character_sheet",
            FileKind::Scratch { .. } => "scratch",
        }
    }

    pub fn relative_path(&self) -> PathBuf {
        match self {
            FileKind::Soul => PathBuf::from("SOUL.md"),
            FileKind::Lore => PathBuf::from("LORE.md"),
            FileKind::User { user_id } => PathBuf::from(format!("users/{user_id}.md")),
            FileKind::Scratch { slug } => PathBuf::from(format!("scratch/{slug}.md")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frontmatter {
    pub updated_at: Timestamp,
    /// Twitch login (lowercase username). Set on user files; absent on
    /// SOUL/LORE/scratch.
    pub username: Option<String>,
    /// Twitch display name (cased). Set on user files; absent on
    /// SOUL/LORE/scratch.
    pub display_name: Option<String>,
    pub created_by: Option<String>,
    /// Self-declared pronouns, display form ("He/Him"). Stamped from
    /// pronouns.alejo.io when a write resolves the subject's login; nobody
    /// types these by hand. User files only.
    pub pronouns: Option<String>,
    /// Social/profile links, `platform -> url` (steam, github, ...). Free-form
    /// keys so a new platform needs no code change. User files only; empty map
    /// means none. Written from the dashboard, read-only to the model.
    pub links: BTreeMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct MemoryFile {
    pub kind: FileKind,
    pub frontmatter: Frontmatter,
    pub body: String,
}

impl MemoryFile {
    /// This note as the Watchlist that models get. `None` if it is someone
    /// else's, an error if it is over its limit.
    pub fn into_watchlist(self, caps: &Caps) -> eyre::Result<Option<Self>> {
        if !self.is_watchlist() {
            return Ok(None);
        }
        let (bytes, limit) = (self.body.len(), caps.limit_for(&self.kind));
        eyre::ensure!(bytes <= limit, "it has {bytes} bytes, the limit is {limit}");
        Ok(Some(self))
    }

    pub fn is_watchlist(&self) -> bool {
        self.kind.has_watchlist_name() && self.frontmatter.created_by.as_deref() == Some(AURORA_ID)
    }
}

/// Aurora's Watchlist is the Scratch note with this name that she owns.
pub const WATCHLIST_SLUG: &str = "aurora-watchlist";

/// Per-file byte caps and the global scratch-file count cap.
///
/// Byte caps apply to the *full emitted file* (frontmatter + body), so the
/// on-disk size never exceeds the configured limit. The cap is enforced
/// inside the per-path mutex in `MemoryStore::write` / `write_scratch`, so
/// concurrent writes to the same file cannot smuggle an over-cap body past
/// the check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caps {
    pub soul_bytes: usize,
    pub lore_bytes: usize,
    pub user_bytes: usize,
    pub scratch_bytes: usize,
    /// Text of the Watchlist, without frontmatter. `scratch_bytes` applies too.
    pub watchlist_bytes: usize,
    /// Max number of `scratch/<slug>.md` files that may exist at once.
    /// Enforced inside `MemoryStore::write_scratch` under a global
    /// scratch-create lock so two concurrent new-slug writes can't both pass
    /// the cap check.
    pub max_scratch_files: usize,
}

impl Default for Caps {
    fn default() -> Self {
        Self {
            soul_bytes: 4096,
            lore_bytes: 12_288,
            user_bytes: 4096,
            scratch_bytes: 2048,
            watchlist_bytes: 1024,
            max_scratch_files: 16,
        }
    }
}

impl Caps {
    pub fn limit_for(&self, kind: &FileKind) -> usize {
        match kind {
            FileKind::Soul => self.soul_bytes,
            FileKind::Lore => self.lore_bytes,
            FileKind::User { .. } => self.user_bytes,
            kind if kind.has_watchlist_name() => self.watchlist_bytes.min(self.scratch_bytes),
            FileKind::Scratch { .. } => self.scratch_bytes,
        }
    }

    /// Build a `Caps` snapshot from the live settings. Placed here so every
    /// call site (store, tests) can derive caps the same way without depending
    /// on `ai::command`.
    pub fn from_settings(s: &crate::settings::Settings) -> Self {
        let m = &s.ai.memory;
        Self {
            soul_bytes: m.soul_bytes,
            lore_bytes: m.lore_bytes,
            user_bytes: m.user_bytes,
            scratch_bytes: m.scratch_bytes,
            watchlist_bytes: m.watchlist_bytes,
            max_scratch_files: m.max_scratch_files,
        }
    }
}
