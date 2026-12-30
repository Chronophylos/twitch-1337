//! What the proactive task shares: agent events come in from explicit Turns,
//! status and recent evaluations go out to the dashboard. In memory only.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use jiff::Timestamp;
use parking_lot::Mutex;
use tokio::sync::mpsc;

use super::{Block, Choice, Hidden, Line, Remaining, Trace};
use crate::settings::{AiProfile, AiProvider};
use crate::twitch::mouth::{Agent, SpokenMessage};

/// Evaluations kept for the dashboard.
const HISTORY: usize = 50;

#[derive(Debug)]
pub enum AgentEvent {
    ExplicitStarted,
    ExplicitEnded,
    /// Aurora or Grok wrote in the main channel.
    Spoke {
        agent: Agent,
        /// Before the send, so a removal seen since then still applies.
        at: Timestamp,
        message_id: Option<String>,
        login: String,
        display_name: String,
        text: String,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RunState {
    Disabled,
    Suspended,
    /// The Decision Profile is missing or cannot be called.
    NoProfile,
    Observing,
    Active,
}

#[derive(Clone, Copy, Debug)]
pub struct Status {
    pub state: RunState,
    /// An explicit Turn runs.
    pub paused: bool,
    /// Until then no requests, because the provider's limit is reached.
    pub limited_until: Option<Timestamp>,
    /// Candidates that are still recent enough for the next batch.
    pub waiting: usize,
    /// A Proactive Turn runs, or its message is on its way.
    pub writing: bool,
    pub real: Remaining,
    pub simulated: Remaining,
}

/// What became of one Decision request, up to the message in chat.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    /// Not a confident enough speak.
    Silent,
    /// The request failed.
    Failed,
    /// The model answered with something else than its choices.
    Unusable,
    WouldSpeak,
    Suppressed(Block),
    /// Aurora read the message and had nothing to say.
    TurnSilent,
    TurnFailed,
    /// She wrote something that could be a command for another bot.
    Command,
    /// The daily count could not be saved, so nothing was sent.
    CountNotSaved,
    Sent,
    /// It may be in chat, so it counts as sent.
    Unconfirmed,
    /// Twitch did not take the message.
    Refused,
}

#[derive(Clone, Debug)]
pub enum Selected {
    Nothing,
    Line(Arc<Line>),
    /// A mod removed it, or may have while we were not listening.
    Removed,
}

/// One Decision request and what became of it.
#[derive(Clone, Debug)]
pub struct Evaluation {
    pub at: Timestamp,
    pub candidates: usize,
    /// `None` without a usable answer.
    pub answer: Option<(Choice, f64)>,
    pub selected: Selected,
    pub outcome: Outcome,
    /// Memory files Aurora changed on the way, also if she was stopped.
    pub writes: usize,
}

/// What the price of a model call depends on.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Priced {
    provider: AiProvider,
    base_url: Option<String>,
    model: String,
}

impl From<&AiProfile> for Priced {
    fn from(profile: &AiProfile) -> Self {
        Self {
            provider: profile.provider,
            base_url: profile.base_url.clone(),
            model: profile.model.clone(),
        }
    }
}

/// Calls of one kind to one model and what the provider said they cost.
#[derive(Clone, Copy, Debug, Default)]
pub struct Billing {
    pub requests: u64,
    /// Requests with a reported cost.
    pub priced: u64,
    pub cost_usd: f64,
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    /// `None` while no task runs.
    pub status: Option<Status>,
    /// Newest first.
    pub evaluations: Vec<Evaluation>,
    /// Intervals with candidates that were not judged.
    pub skipped: BTreeMap<Block, u64>,
    pub billing: Billing,
    /// Aurora's Turns of either kind, with the model they used.
    pub turns: Option<(Priced, Billing)>,
}

#[derive(Default)]
struct Monitor {
    status: Option<Status>,
    evaluations: VecDeque<Evaluation>,
    skipped: BTreeMap<Block, u64>,
    billing: Billing,
    turns: Option<(Priced, Billing)>,
    /// `None` until the task runs.
    hidden: Option<Arc<Hidden>>,
}

#[derive(Default)]
pub struct ProactiveHandle {
    monitor: Mutex<Monitor>,
    /// Set by the task. Without one, events go nowhere.
    events: Mutex<Option<mpsc::UnboundedSender<AgentEvent>>>,
}

impl ProactiveHandle {
    /// Events from now on. The last caller gets them.
    pub fn listen(&self) -> mpsc::UnboundedReceiver<AgentEvent> {
        let (tx, rx) = mpsc::unbounded_channel();
        *self.events.lock() = Some(tx);
        rx
    }

    fn send(&self, event: AgentEvent) {
        if let Some(events) = &*self.events.lock() {
            events.send(event).ok();
        }
    }

    /// Hold the result while an explicit Aurora Turn runs or waits.
    pub fn explicit_turn(self: &Arc<Self>) -> ExplicitTurn {
        self.send(AgentEvent::ExplicitStarted);
        ExplicitTurn(Arc::clone(self))
    }

    pub fn agent_spoke(
        &self,
        agent: Agent,
        spoken: &SpokenMessage,
        display_name: &str,
        text: &str,
        at: Timestamp,
    ) {
        self.send(AgentEvent::Spoke {
            agent,
            at,
            message_id: spoken.message_id.clone(),
            login: spoken.login.clone(),
            display_name: display_name.to_owned(),
            text: text.to_owned(),
        });
    }

    pub fn snapshot(&self) -> Snapshot {
        let monitor = self.monitor.lock();
        Snapshot {
            status: monitor.status,
            evaluations: monitor.evaluations.iter().rev().cloned().collect(),
            skipped: monitor.skipped.clone(),
            billing: monitor.billing,
            turns: monitor.turns.clone(),
        }
    }

    pub fn publish(&self, status: Status) {
        self.monitor.lock().status = Some(status);
    }

    pub fn record(&self, evaluation: Evaluation) {
        let mut monitor = self.monitor.lock();
        if monitor.evaluations.len() == HISTORY {
            monitor.evaluations.pop_front();
        }
        monitor.evaluations.push_back(evaluation);
    }

    pub fn count_skip(&self, block: Block) {
        *self.monitor.lock().skipped.entry(block).or_default() += 1;
    }

    pub fn count_request(&self) {
        self.monitor.lock().billing.requests += 1;
    }

    pub fn count_cost(&self, cost_usd: f64) {
        let billing = &mut self.monitor.lock().billing;
        billing.priced += 1;
        billing.cost_usd += cost_usd;
    }

    /// Another model has another price.
    pub fn reset_billing(&self) {
        self.monitor.lock().billing = Billing::default();
    }

    /// Count one of Aurora's Turns. Another model starts the count again.
    pub fn count_turn(&self, model: Priced, cost_usd: Option<f64>) {
        let turns = &mut self.monitor.lock().turns;
        let (_, billing) = match turns {
            Some(turns) if turns.0 == model => turns,
            _ => turns.insert((model, Billing::default())),
        };
        billing.requests += 1;
        if let Some(cost) = cost_usd {
            billing.priced += 1;
            billing.cost_usd += cost;
        }
    }

    /// Drop moderated text and keep the rest of the evaluation. Running Turns
    /// see the new rules at once.
    pub fn remove_hidden(&self, hidden: &Hidden) {
        let mut monitor = self.monitor.lock();
        for evaluation in &mut monitor.evaluations {
            if let Selected::Line(line) = &evaluation.selected
                && hidden.hides(line)
            {
                evaluation.selected = Selected::Removed;
            }
        }
        monitor.hidden = Some(Arc::new(hidden.clone()));
    }

    fn hidden(&self) -> Option<Arc<Hidden>> {
        self.monitor.lock().hidden.clone()
    }

    /// Whether a mod removed this message, or may have. Yes for all while nobody
    /// listens for removals.
    pub fn hides(&self, message: Trace<'_>) -> bool {
        self.hidden().is_none_or(|h| h.hides_trace(message))
    }

    /// [`Hidden::hides_archived`].
    pub fn hides_archived(&self, message: Trace<'_>) -> bool {
        self.hidden().is_none_or(|h| h.hides_archived(message))
    }
}

/// Pauses proactive Aurora until dropped.
pub struct ExplicitTurn(Arc<ProactiveHandle>);

impl Drop for ExplicitTurn {
    fn drop(&mut self) {
        self.0.send(AgentEvent::ExplicitEnded);
    }
}
