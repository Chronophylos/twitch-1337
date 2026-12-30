//! What the proactive task shares: agent events come in from explicit Turns,
//! status and recent evaluations go out to the dashboard. In memory only.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use jiff::Timestamp;
use parking_lot::Mutex;
use tokio::sync::mpsc;

use super::{Block, Choice, Hidden, Line, Remaining};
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
}

#[derive(Clone, Copy, Debug)]
pub struct Status {
    pub state: RunState,
    /// An explicit Turn runs.
    pub paused: bool,
    /// Candidates kept for the next batch.
    pub waiting: usize,
    pub real: Remaining,
    pub simulated: Remaining,
}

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
}

/// Decision requests to the current model and what the provider said they cost.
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
}

#[derive(Default)]
struct Monitor {
    status: Option<Status>,
    evaluations: VecDeque<Evaluation>,
    skipped: BTreeMap<Block, u64>,
    billing: Billing,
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

    /// Drop moderated text and keep the rest of the evaluation.
    pub fn remove_hidden(&self, hidden: &Hidden) {
        for evaluation in &mut self.monitor.lock().evaluations {
            if let Selected::Line(line) = &evaluation.selected
                && hidden.hides(line)
            {
                evaluation.selected = Selected::Removed;
            }
        }
    }
}

/// Pauses proactive Aurora until dropped.
pub struct ExplicitTurn(Arc<ProactiveHandle>);

impl Drop for ExplicitTurn {
    fn drop(&mut self) {
        self.0.send(AgentEvent::ExplicitEnded);
    }
}
