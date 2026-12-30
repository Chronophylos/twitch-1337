//! Who may write which file under `memories/`, and on what condition.
//!
//! [`Writer::may_write`] is the whole table. It names every writer, role and
//! target without a wildcard, so a new writer does not compile until each rule
//! is decided (ADR-0022). What depends on the file itself comes back as a
//! [`WriteCondition`], which the store checks under its lock.

use crate::ai::memory::store::WriteCondition;
use crate::ai::memory::tools::msg;
use crate::ai::memory::types::{Role, WATCHLIST_SLUG};

/// `created_by` of what Aurora owns herself. Twitch ids are numbers, so no
/// viewer can have it.
pub const AURORA_ID: &str = "aurora";

/// On whose authority a memory tool acts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Writer {
    /// The viewer who invoked the Turn. The agent may write what they may.
    Viewer { user_id: String, role: Role },
    /// The nightly Ritual. No Twitch user.
    Dreamer,
    /// Aurora in a Proactive Turn, on her own behalf (ADR-0022). `turn_id` is
    /// the session id of the Turn; every change is logged with it.
    Aurora { turn_id: String },
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Target<'a> {
    Soul,
    Lore,
    Sheet {
        user_id: &'a str,
        state: SheetState,
    },
    Scratch,
    /// The Scratch note [`WATCHLIST_SLUG`]. `is_unseen` like
    /// [`SheetState::NotShown`].
    Watchlist {
        is_unseen: bool,
    },
}

/// What this run knows about a Character Sheet.
#[derive(Debug, Clone, Copy)]
pub(crate) enum SheetState {
    /// On disk when the run read Memory.
    Existing,
    /// On disk too, but its body did not fit the prompt.
    NotShown,
    /// No sheet yet, but the user is known from this run's chat.
    New,
    /// Neither: the model made the id up. The Dreamer used to mint
    /// plausible-looking ids for logins it read in the Transcript.
    Unknown,
}

impl Writer {
    /// Recorded as `created_by` on a new Scratch note.
    pub(crate) fn id(&self) -> &str {
        match self {
            Self::Viewer { user_id, .. } => user_id,
            Self::Dreamer => "dreamer",
            Self::Aurora { .. } => AURORA_ID,
        }
    }

    pub(crate) fn scratch_target(slug: &str, unseen_watchlist: bool) -> Target<'static> {
        if slug == WATCHLIST_SLUG {
            Target::Watchlist {
                is_unseen: unseen_watchlist,
            }
        } else {
            Target::Scratch
        }
    }

    /// The condition under which this writer may write `target`, or the tool
    /// result that refuses it.
    pub(crate) fn may_write(&self, target: Target<'_>) -> Result<WriteCondition<'_>, String> {
        use Role::{Broadcaster, Moderator, Regular};
        let denied = |reason| Err(msg::permission_denied(reason));
        match (self, target) {
            (Self::Dreamer, Target::Soul | Target::Lore)
            | (
                Self::Viewer {
                    role: Moderator | Broadcaster,
                    ..
                },
                Target::Lore,
            ) => Ok(WriteCondition::Always),
            (Self::Viewer { .. }, Target::Soul) => denied(msg::DENY_SOUL),
            (Self::Aurora { .. }, Target::Soul | Target::Lore) => denied(msg::DENY_PROACTIVE),
            (
                Self::Aurora { .. },
                Target::Sheet {
                    state: SheetState::New,
                    ..
                },
            ) => denied(msg::DENY_NEW_SHEET),
            (Self::Viewer { role: Regular, .. }, Target::Lore) => denied(msg::DENY_LORE),
            (
                Self::Viewer {
                    role: Regular,
                    user_id: own,
                },
                Target::Sheet { user_id, .. },
            ) if own != user_id => denied(msg::DENY_OTHER_USER),
            (
                Self::Aurora { .. }
                | Self::Dreamer
                | Self::Viewer {
                    role: Regular | Moderator | Broadcaster,
                    ..
                },
                Target::Sheet { user_id, state },
            ) => match state {
                SheetState::Existing => Ok(WriteCondition::StillExists),
                SheetState::New => Ok(WriteCondition::Always),
                SheetState::NotShown => Err(msg::sheet_not_loaded(user_id)),
                SheetState::Unknown => Err(msg::unknown_user_id(user_id)),
            },
            (
                Self::Viewer {
                    role: Regular,
                    user_id,
                },
                Target::Scratch,
            ) => Ok(WriteCondition::OwnedBy(user_id)),
            (Self::Aurora { .. }, Target::Scratch) => Ok(WriteCondition::OwnedBy(AURORA_ID)),
            (
                Self::Viewer { .. } | Self::Dreamer | Self::Aurora { .. },
                Target::Watchlist { is_unseen: true },
            ) => Err(msg::WATCHLIST_NOT_LOADED.to_owned()),
            // Hers in every Turn. A note someone else made with this name is not
            // the Watchlist, and only the dashboard can remove it.
            (
                Self::Viewer { .. } | Self::Dreamer | Self::Aurora { .. },
                Target::Watchlist { is_unseen: false },
            ) => Ok(WriteCondition::OwnedBy(AURORA_ID)),
            (
                Self::Dreamer
                | Self::Viewer {
                    role: Moderator | Broadcaster,
                    ..
                },
                Target::Scratch,
            ) => Ok(WriteCondition::Always),
        }
    }
}
