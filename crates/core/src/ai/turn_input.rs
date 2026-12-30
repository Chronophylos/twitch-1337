//! What a Turn is about, free of Twitch types. Its own module so tools can
//! read it without importing the Turn that runs them.
//!
//! [`TurnOrigin`] keeps the two kinds of Turn apart. A viewer's request has a
//! speaker with a user id and a role. An observed message has neither, so a
//! Proactive Turn cannot act for its author (ADR-0022): whatever needs a
//! person goes through [`TurnInput::viewer`] and has to handle `None`.

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use crate::ai::memory::types::Role;
use crate::ai::proactive::ProactiveHandle;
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
    pub origin: TurnOrigin,
    pub channel_login: String,
    pub channel_id: String,
    pub cancellation: CommandCancellation,
}

pub enum TurnOrigin {
    Viewer(Box<ViewerRequest>),
    /// A Proactive Turn: Aurora noticed this message, nobody asked her.
    Autonomous(ObservedMessage),
}

pub struct ViewerRequest {
    pub agent: Agent,
    pub instruction: String,
    pub speaker: TurnSpeaker,
    pub reply_parent: Option<TurnReplyParent>,
    /// The trigger's own line in chat history
    /// ([`TurnRunner::trigger_seq`](crate::ai::turn::TurnRunner::trigger_seq)).
    pub trigger_seq: Option<u64>,
    /// Runs chat commands for the speaker.
    pub commands: Option<crate::commands::delegate::ViewerCommands>,
}

/// No user id, login, role or badges, on purpose.
pub struct ObservedMessage {
    /// Display name, for the prompt only.
    pub author: String,
    pub text: String,
    /// Its line in chat history.
    pub seq: Option<u64>,
    /// Knows what mods have removed, also while the Turn runs.
    pub removals: Arc<ProactiveHandle>,
    /// Set to the number of memory files changed, also when the Turn is stopped.
    pub writes: Arc<AtomicUsize>,
}

impl TurnInput {
    pub fn agent(&self) -> Agent {
        match &self.origin {
            TurnOrigin::Viewer(request) => request.agent,
            TurnOrigin::Autonomous(_) => Agent::Aurora,
        }
    }

    /// The person who asked. `None` in a Proactive Turn.
    pub fn viewer(&self) -> Option<&ViewerRequest> {
        match &self.origin {
            TurnOrigin::Viewer(request) => Some(request),
            TurnOrigin::Autonomous(_) => None,
        }
    }

    /// The message the Turn is about.
    pub fn text(&self) -> &str {
        match &self.origin {
            TurnOrigin::Viewer(request) => &request.instruction,
            TurnOrigin::Autonomous(message) => &message.text,
        }
    }

    pub(crate) fn seq(&self) -> Option<u64> {
        match &self.origin {
            TurnOrigin::Viewer(request) => request.trigger_seq,
            TurnOrigin::Autonomous(message) => message.seq,
        }
    }

    /// Where to ask whether a mod removed a message. Only a Proactive Turn leaves
    /// such messages out.
    pub(crate) fn removals(&self) -> Option<&Arc<ProactiveHandle>> {
        match &self.origin {
            TurnOrigin::Viewer(_) => None,
            TurnOrigin::Autonomous(message) => Some(&message.removals),
        }
    }
}

#[cfg(test)]
impl TurnInput {
    /// A regular, Alice with the id 111, asks `agent`.
    pub(crate) fn asked(agent: Agent, instruction: &str) -> Self {
        Self::in_test_channel(TurnOrigin::Viewer(Box::new(ViewerRequest {
            agent,
            instruction: instruction.into(),
            speaker: TurnSpeaker {
                login: "alice".into(),
                display_name: "Alice".into(),
                user_id: "111".into(),
                role: Role::Regular,
            },
            reply_parent: None,
            trigger_seq: None,
            commands: None,
        })))
    }

    /// Aurora noticed a message from Alice. Nobody listens for removals.
    pub(crate) fn observed(text: &str) -> Self {
        Self::in_test_channel(TurnOrigin::Autonomous(ObservedMessage {
            author: "Alice".into(),
            text: text.into(),
            seq: None,
            removals: Arc::default(),
            writes: Arc::default(),
        }))
    }

    fn in_test_channel(origin: TurnOrigin) -> Self {
        Self {
            origin,
            channel_login: "testchan".into(),
            channel_id: "222".into(),
            cancellation: CommandCancellation::new(),
        }
    }
}
