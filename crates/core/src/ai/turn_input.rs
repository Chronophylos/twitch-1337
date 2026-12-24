//! What a Turn is asked: the invocation, free of Twitch types. Its own module
//! so tools can read it without importing the Turn that runs them.

use crate::ai::memory::types::Role;
use crate::commands::CommandCancellation;
use crate::twitch::mouth::Agent;

/// Who is speaking this turn.
pub struct TurnSpeaker {
    pub login: String,
    /// Raw Twitch display name. Empty when Twitch sent none; the login is
    /// substituted for the prompt but the raw value still reaches the
    /// memory executor, which is what a user sheet records.
    pub display_name: String,
    pub user_id: String,
    pub role: Role,
}

/// The message this turn replies to, when the invocation was a Twitch reply.
pub struct TurnReplyParent {
    pub user_id: String,
    pub login: String,
    pub text: String,
}

/// Everything the turn needs from the invocation. No `twitch_irc` types: the
/// dreamer and any future agent have no privmsg to hand over.
pub struct TurnInput {
    pub agent: Agent,
    pub instruction: String,
    pub speaker: TurnSpeaker,
    pub channel_login: String,
    pub channel_id: String,
    pub reply_parent: Option<TurnReplyParent>,
    /// The trigger's own line in chat history
    /// ([`TurnRunner::trigger_seq`](crate::ai::turn::TurnRunner::trigger_seq)).
    pub trigger_seq: Option<u64>,
    /// Runs chat commands for the speaker. `None` when no viewer asked.
    pub commands: Option<crate::commands::delegate::ViewerCommands>,
    pub cancellation: CommandCancellation,
}
