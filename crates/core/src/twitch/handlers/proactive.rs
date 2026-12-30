//! Runs [`Engine`] on live chat. So far it only observes: it asks the Decision
//! model and shows the answers on `/aurora`. It has no access to a chat model,
//! tools, Memory writes or a way to send.
//!
//! One task owns all state. It polls the running request next to its other
//! inputs, so a moderation event is never held up by the model. Whatever
//! leaves the task unsure ends in silence: an unusable profile switches it
//! off, and after skipped messages or a new IRC connection older chat is
//! treated as removed.
//!
//! The task also runs while Disabled, because a removed line must stay removed
//! when a Mod switches the mode on.

use std::sync::Arc;

use eyre::{Result, WrapErr as _};
use futures_util::future::BoxFuture;
use jiff::Timestamp;
use llm::LlmError;
use llm::decision::DecisionResponse;
use tokio::sync::broadcast;
use tracing::{Instrument as _, Span, debug, error, field::Empty, info, info_span, warn};
use twitch_irc::message::{ClearChatAction, PrivmsgMessage, ServerMessage};

use super::Inbound;
use crate::Services;
use crate::ai::command::AI_SUSPEND_KEY;
use crate::ai::memory::types::FileKind;
use crate::ai::proactive::eligibility::{Message, ReplyTo, is_candidate};
use crate::ai::proactive::{
    AgentEvent, Author, Batch, Block, Decided, Engine, Evaluation, Line, Mode, Moderation, Outcome,
    RunState, Selected, Status, Tick, Verdict, decision,
};
use crate::lifecycle::Lifecycle;
use crate::llm_factory::DecisionCall;
use crate::settings::AiProvider;
use crate::twitch::clanker::should_flag_usage;
use crate::twitch::mouth::Agent;
use crate::util::observability::metrics;

/// `ai.agent` of the Decision requests.
const DECISION_AGENT: &str = "aurora_decision";

pub async fn run_proactive(
    services: Arc<Services>,
    mut chat: broadcast::Receiver<Inbound>,
    lifecycle: Lifecycle,
) -> Result<()> {
    let http = twitch_1337_outbound::client()
        .build()
        .wrap_err("build proactive decision HTTP client")?;
    let clock = services.clock.clone();
    let mut events = services.proactive.listen();
    let mut settings_changes = services.settings.subscribe();
    let mut suspension_changes = services.suspension.subscribe();
    let mut observer = Observer::new(services, http);
    observer.apply_settings();
    observer.apply_suspension().await;
    let mut next_tick = observer.next_tick();

    loop {
        observer.publish();
        tokio::select! {
            // What stops work comes before what uses its result.
            biased;
            _ = lifecycle.wait_for_cancellation() => return Ok(()),
            () = settings_changes.next() => {
                let interval = observer.engine.limits().interval;
                observer.apply_settings();
                if observer.engine.limits().interval != interval {
                    next_tick = observer.next_tick();
                }
            }
            Ok(()) = suspension_changes.changed() => observer.apply_suspension().await,
            Some(event) = events.recv() => observer.agent_event(event),
            message = chat.recv() => match message {
                Ok(inbound) => observer.chat_message(&inbound).await,
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    metrics::broadcast_lagged("proactive", skipped);
                    observer.moderate(Moderation::Missed, clock.now_utc());
                }
                Err(broadcast::error::RecvError::Closed) => return Ok(()),
            },
            response = answer(&mut observer.running) => observer.finish(response),
            () = clock.sleep_until(next_tick) => {
                // Nothing tells us when a suspension runs out.
                observer.apply_suspension().await;
                observer.tick();
                next_tick = observer.next_tick();
            }
        }
    }
}

/// What the price of a request depends on: provider, base URL and model.
type Priced = Option<(AiProvider, Option<String>, String)>;

/// The running request. Dropping it is safe, it changes nothing.
struct Running {
    batch: Batch,
    priced: Priced,
    span: Span,
    response: BoxFuture<'static, Result<DecisionResponse, Failure>>,
}

enum Failure {
    Soul(eyre::Report),
    Request(LlmError),
}

async fn answer(running: &mut Option<Running>) -> Result<DecisionResponse, Failure> {
    match running {
        Some(running) => running.response.as_mut().await,
        None => std::future::pending().await,
    }
}

struct Observer {
    services: Arc<Services>,
    http: reqwest::Client,
    engine: Engine,
    /// What the settings ask for. A suspension comes on top.
    state: RunState,
    suspended: bool,
    call: Option<Arc<DecisionCall>>,
    priced: Priced,
    running: Option<Running>,
    /// The last request failed, so the next failure is not logged again.
    failing: bool,
}

impl Observer {
    fn new(services: Arc<Services>, http: reqwest::Client) -> Self {
        let limits = services.settings.load().ai.proactive.limits();
        let engine = Engine::new(limits, None, services.clock.now_utc());
        Self {
            services,
            http,
            engine,
            state: RunState::Disabled,
            suspended: false,
            call: None,
            priced: None,
            running: None,
            failing: false,
        }
    }

    fn now(&self) -> Timestamp {
        self.services.clock.now_utc()
    }

    fn next_tick(&self) -> Timestamp {
        self.now() + self.engine.limits().interval
    }

    fn publish(&self) {
        let now = self.now();
        let limits = self.engine.limits();
        self.services.proactive.publish(Status {
            state: if self.suspended && self.state == RunState::Observing {
                RunState::Suspended
            } else {
                self.state
            },
            paused: self.engine.is_paused(),
            waiting: self.engine.waiting(),
            real: self.engine.real().remaining(limits, now),
            simulated: self.engine.simulated().remaining(limits, now),
        });
    }

    fn apply_settings(&mut self) {
        let settings = self.services.settings.load();
        let proactive = &settings.ai.proactive;
        self.engine.set_limits(proactive.limits());
        // Also while Disabled: the page shows the price before Observe is on.
        let priced = settings
            .ai
            .by_name(&proactive.profile)
            .map(|p| (p.provider, p.base_url.clone(), p.model.clone()));
        if priced != self.priced {
            self.services.proactive.reset_billing();
            self.priced = priced;
        }

        let (state, call) = match proactive.mode {
            Mode::Observe => match self
                .services
                .llm
                .decision_call(&settings, &proactive.profile)
            {
                Ok(call) => (RunState::Observing, Some(Arc::new(call))),
                Err(error) => {
                    if self.state != RunState::NoProfile {
                        warn!(?error, profile = %proactive.profile, "ai.proactive.profile is not usable, not observing");
                    }
                    (RunState::NoProfile, None)
                }
            },
            // Active does not exist yet. The dashboard does not offer it, but
            // a newer release may have stored it.
            Mode::Disabled | Mode::Active => (RunState::Disabled, None),
        };
        self.call = call;
        if state != self.state {
            info!(?state, "Proactive Aurora changed state");
            self.state = state;
        }
        let mode = if state == RunState::Observing {
            Mode::Observe
        } else {
            Mode::Disabled
        };
        if self.engine.set_mode(mode) {
            self.stop();
        }
    }

    async fn apply_suspension(&mut self) {
        let suspension = &self.services.suspension;
        let suspended = suspension.is_suspended(AI_SUSPEND_KEY).await.is_some();
        if suspended == self.suspended {
            return;
        }
        self.suspended = suspended;
        if self.engine.set_suspended(suspended) {
            self.stop();
        }
    }

    fn agent_event(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::ExplicitStarted => {
                if self.engine.explicit_started() {
                    self.stop();
                }
            }
            AgentEvent::ExplicitEnded => self.engine.explicit_ended(),
            AgentEvent::Spoke {
                agent,
                at,
                message_id,
                login,
                display_name,
                text,
            } => {
                // A time ahead of ours would stretch the cooldown.
                let at = at.min(self.now());
                let line = |author| {
                    Arc::new(Line {
                        at,
                        message_id,
                        author,
                        login,
                        display_name,
                        text,
                    })
                };
                if agent == Agent::Grok {
                    let line = line(Author::Grok);
                    self.engine.push(line, false);
                } else {
                    let line = line(Author::Aurora);
                    self.engine.explicit_sent(line);
                }
            }
        }
    }

    async fn chat_message(&mut self, inbound: &Inbound) {
        let channel = &self.services.channel;
        match &inbound.msg {
            ServerMessage::Privmsg(message) => {
                if self.state == RunState::Observing
                    && message.channel_login == *channel
                    && inbound.origin().await.is_heard_by_aurora()
                {
                    self.viewer_line(message);
                }
            }
            ServerMessage::ClearMsg(clear) if clear.channel_login == *channel => {
                self.moderate(
                    Moderation::Deleted {
                        message_id: clear.message_id.clone(),
                        login: clear.sender_login.clone(),
                        text: clear.message_text.clone(),
                    },
                    clear.server_timestamp,
                );
            }
            ServerMessage::ClearChat(clear) if clear.channel_login == *channel => {
                let event = match &clear.action {
                    ClearChatAction::ChatCleared => Moderation::ChatCleared,
                    ClearChatAction::UserBanned {
                        user_login,
                        user_id,
                    }
                    | ClearChatAction::UserTimedOut {
                        user_login,
                        user_id,
                        ..
                    } => Moderation::UserRemoved {
                        user_id: user_id.clone(),
                        login: user_login.clone(),
                    },
                };
                self.moderate(event, clear.server_timestamp);
            }
            // The bot joins once per connection. Twitch does not repeat what
            // was removed between two of them.
            ServerMessage::Join(join)
                if join.channel_login == *channel
                    && join
                        .user_login
                        .eq_ignore_ascii_case(&self.services.bot_username) =>
            {
                self.moderate(Moderation::Missed, self.now());
            }
            ServerMessage::Reconnect(_) => self.moderate(Moderation::Missed, self.now()),
            _ => {}
        }
    }

    fn viewer_line(&mut self, message: &PrivmsgMessage) {
        let sender = &message.sender;
        let settings = self.services.settings.load();
        let candidate = is_candidate(&Message {
            text: &message.message_text,
            reply_to: match &message.reply_parent {
                None => ReplyTo::Nobody,
                Some(parent) => {
                    let parent = &parent.reply_parent_user;
                    match self.services.echo.agent_for(&parent.id, &parent.login) {
                        Some(Agent::Aurora | Agent::Grok) => ReplyTo::Agent,
                        Some(Agent::Utility) | None => ReplyTo::Someone,
                    }
                }
            },
            own_account: false,
            known_bot: should_flag_usage(
                &sender.login,
                &sender.id,
                &self.services.bot_username,
                &settings.twitch.emote_usage_deny_list,
            ),
        });
        let display_name = if sender.name.is_empty() {
            &sender.login
        } else {
            &sender.name
        };
        let line = Line {
            at: self.now(),
            message_id: Some(message.message_id.clone()),
            author: Author::Chatter {
                user_id: Some(sender.id.clone()).filter(|id| !id.is_empty()),
            },
            login: sender.login.clone(),
            display_name: display_name.clone(),
            text: message.message_text.clone(),
        };
        self.engine.push(Arc::new(line), candidate);
    }

    fn moderate(&mut self, event: Moderation, at: Timestamp) {
        let stop = self.engine.moderate(event, at, self.now());
        self.services.proactive.remove_hidden(self.engine.hidden());
        if stop {
            self.stop();
        }
    }

    fn tick(&mut self) {
        match self.engine.tick(self.now()) {
            Tick::Nothing => {}
            Tick::Skipped(block) => {
                debug!(?block, "Candidates not judged");
                self.services.proactive.count_skip(block);
            }
            Tick::Decide(batch) => self.decide(batch),
        }
    }

    fn decide(&mut self, batch: Batch) {
        // The engine only collects chat while there is a profile.
        let Some(call) = self.call.clone() else {
            self.engine.end_operation();
            return;
        };
        self.services.proactive.count_request();
        let span = info_span!(
            parent: None,
            "aurora.evaluation",
            ai.profile = %call.profile.name,
            aurora.candidates = batch.candidates.len(),
            aurora.outcome = Empty,
        );
        let store = self.services.memory_store.clone();
        let http = self.http.clone();
        let input = batch.clone();
        let response = async move {
            let soul = store
                .read_kind(&FileKind::Soul)
                .await
                .map_err(Failure::Soul)?;
            let request = decision::request(&call.profile.model, &soul.body, None, &input);
            call.send(&http, DECISION_AGENT, &request)
                .await
                .map_err(Failure::Request)
        };
        self.running = Some(Running {
            batch,
            priced: self.priced.clone(),
            response: Box::pin(response.instrument(span.clone())),
            span,
        });
    }

    /// Give up the running request because the engine said so.
    fn stop(&mut self) {
        if let Some(running) = self.running.take() {
            self.conclude(&running, None, Outcome::Failed);
        }
    }

    fn finish(&mut self, response: Result<DecisionResponse, Failure>) {
        let Some(running) = self.running.take() else {
            return;
        };
        let _entered = running.span.clone().entered();
        let response = match response {
            Ok(response) => response,
            Err(failure) => {
                self.log_failure(&failure);
                return self.conclude(&running, None, Outcome::Failed);
            }
        };
        self.failing = false;
        if running.priced == self.priced
            && let Some(cost) = response.usage.as_ref().and_then(|usage| usage.cost)
        {
            self.services.proactive.count_cost(cost);
        }
        match decision::verdict(&response.answers, &running.batch) {
            Ok(verdict) => self.conclude(&running, Some(&verdict), Outcome::Silent),
            Err(error) => {
                warn!(?error, "Decision answer unusable");
                self.conclude(&running, None, Outcome::Unusable);
            }
        }
    }

    /// Report the end to the engine and the dashboard. `silent` says why
    /// nothing would be said unless the engine has another reason.
    fn conclude(&mut self, running: &Running, verdict: Option<&Verdict>, silent: Outcome) {
        let outcome = match self.engine.decided(verdict, self.now()) {
            Decided::Silent => silent,
            Decided::Suppressed(block) => Outcome::Suppressed(block),
            Decided::WouldSpeak(_) => Outcome::WouldSpeak,
            // Only Active starts Turns, and nothing sets it.
            Decided::StartTurn(_) => {
                self.engine.end_operation();
                Outcome::Suppressed(Block::ModeChanged)
            }
        };
        running
            .span
            .record("aurora.outcome", tracing::field::debug(outcome));
        let selected = match verdict.and_then(|verdict| verdict.selected.clone()) {
            None => Selected::Nothing,
            Some(line) => Selected::Line(line),
        };
        self.services.proactive.record(Evaluation {
            at: self.now(),
            candidates: running.batch.candidates.len(),
            answer: verdict.map(|verdict| (verdict.choice, verdict.probability)),
            selected,
            outcome,
        });
    }

    /// Logged once until a request works again: a wrong key would otherwise
    /// repeat every interval. Never the error itself, because a provider can
    /// quote the chat it was sent.
    fn log_failure(&mut self, failure: &Failure) {
        let repeated = std::mem::replace(&mut self.failing, true);
        match failure {
            _ if repeated => debug!("Decision request failed again"),
            Failure::Soul(error) => error!(?error, "SOUL not readable, chat not judged"),
            Failure::Request(error) => {
                let kind = error.variant_name();
                match error {
                    LlmError::Provider { status, .. } if *status < 500 && *status != 429 => {
                        error!(kind, status, "Decision request refused");
                    }
                    LlmError::Provider { status, .. } => {
                        warn!(kind, status, "Decision request failed");
                    }
                    _ => warn!(kind, "Decision request failed"),
                }
            }
        }
    }
}
