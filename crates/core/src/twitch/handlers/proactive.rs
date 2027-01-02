//! Runs [`Engine`] on live chat. It asks the Decision model and shows the answers
//! on `/aurora`. In Active it also runs Aurora's Turn and sends what she wrote.
//!
//! One task owns all state. It polls the running request or Turn next to its
//! other inputs, so a moderation event is never held up by a model. Whatever
//! leaves the task unsure ends in silence: an unusable profile switches it
//! off, and after skipped messages or a new IRC connection older chat is
//! treated as removed. A panic in a Turn ends the runtime (ADR-0012).
//!
//! The task also runs while Disabled, because a removed line must stay removed
//! when a Mod switches the mode on.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use eyre::{Result, WrapErr as _};
use futures_util::future::BoxFuture;
use jiff::Timestamp;
use llm::LlmError;
use llm::decision::DecisionResponse;
use tokio::sync::{broadcast, mpsc};
use tokio::task::{JoinError, JoinSet};
use tracing::{Instrument as _, Span, debug, error, field::Empty, info, info_span, warn};
use twitch_irc::login::LoginCredentials;
use twitch_irc::message::{ClearChatAction, PrivmsgMessage, ServerMessage};
use twitch_irc::transport::Transport;

use super::Inbound;
use crate::Services;
use crate::ai::command::AI_SUSPEND_KEY;
use crate::ai::memory::types::FileKind;
use crate::ai::proactive::daily::DailyFile;
use crate::ai::proactive::eligibility::{Message, ReplyTo, is_candidate};
use crate::ai::proactive::speech;
use crate::ai::proactive::{
    AgentEvent, Author, Batch, Block, DayCount, Decided, Engine, Evaluation, Line, Mode,
    Moderation, Outcome, Priced, RunState, Selected, Status, Tick, Verdict, decision,
};
use crate::ai::turn::{Said, TurnOutcome, TurnRunner};
use crate::ai::turn_input::{ObservedMessage, TurnInput, TurnOrigin};
use crate::commands::{CommandCancellation, CommandTaskGroup};
use crate::lifecycle::Lifecycle;
use crate::llm_factory::DecisionCall;
use crate::twitch::ChatSender;
use crate::twitch::clanker::should_flag_usage;
use crate::twitch::mouth::{Agent, SpeakRequest, SpokenMessage};
use crate::util::observability::metrics;

/// How long an explicit Turn may have to wait for a message on its way.
const SEND_TIMEOUT: Duration = Duration::from_secs(10);

/// The pause after a 429 that does not say how long to wait.
const DEFAULT_PAUSE: Duration = Duration::from_mins(1);
/// The provider's wait counts up to here, so an odd one cannot silence her for days.
const MAX_PAUSE: Duration = Duration::from_hours(1);

/// What Active needs on top of Observe.
#[derive(Clone)]
pub struct Active {
    /// The one the `!ai` command uses.
    pub turns: Arc<TurnRunner>,
    pub channel: Arc<dyn MainChannel>,
}

/// The bot's IRC connection to the main channel.
#[async_trait]
pub trait MainChannel: Send + Sync {
    /// Without it, nobody would tell us about removed messages.
    async fn is_joined(&self) -> bool;
    /// Speak as Utility, for an Aurora without a Mouth. Returns whether the line
    /// was handed to IRC.
    async fn say(&self, text: &str) -> bool;
}

pub struct IrcChannel<T: Transport, L: LoginCredentials> {
    pub sender: Arc<ChatSender<T, L>>,
    pub login: String,
}

#[async_trait]
impl<T, L> MainChannel for IrcChannel<T, L>
where
    T: Transport + Send + Sync + 'static,
    L: LoginCredentials + Send + Sync + 'static,
{
    async fn is_joined(&self) -> bool {
        self.sender.is_joined(self.login.clone()).await
    }

    async fn say(&self, text: &str) -> bool {
        self.sender
            .say_no_byte_clamp(self.login.clone(), text)
            .await
    }
}

/// `ai.agent` of the Decision requests.
const DECISION_AGENT: &str = "aurora_decision";

/// `active` is `None` when nothing can run Turns. Active then counts as Disabled.
pub async fn run_proactive(
    services: Arc<Services>,
    chat: broadcast::Receiver<Inbound>,
    active: Option<Active>,
    lifecycle: Lifecycle,
) -> Result<()> {
    let http = twitch_1337_outbound::client()
        .build()
        .wrap_err("build proactive decision HTTP client")?;
    let clock = services.clock.clone();
    let mut inputs = Inputs {
        chat,
        events: services.proactive.listen(),
        lifecycle,
    };
    let mut settings_changes = services.settings.subscribe();
    let mut suspension_changes = services.suspension.subscribe();
    let (daily, day) = DailyFile::open(&services.data_dir, clock.now_utc()).await?;
    let mut observer = Observer::new(services, http, active, daily, day);
    observer.apply_settings();
    observer.apply_suspension().await;
    let mut next_tick = observer.next_tick();
    let blocking_work = observer.blocking_work.clone();

    loop {
        observer.publish();
        tokio::select! {
            // What stops work comes before what uses its result.
            biased;
            _ = inputs.lifecycle.wait_for_cancellation() => break,
            () = settings_changes.next() => {
                let interval = observer.engine.limits().interval;
                observer.apply_settings();
                if observer.engine.limits().interval != interval {
                    next_tick = observer.next_tick();
                }
            }
            Ok(()) = suspension_changes.changed() => observer.apply_suspension().await,
            Some(event) = inputs.events.recv() => observer.agent_event(event),
            message = inputs.chat.recv() => match message {
                Ok(inbound) => observer.chat_message(&inbound).await,
                Err(broadcast::error::RecvError::Lagged(skipped)) => observer.missed(skipped),
                Err(broadcast::error::RecvError::Closed) => break,
            },
            response = answer(&mut observer.running) => {
                observer.finish(response, &inputs.lifecycle);
            }
            ended = turn_ended(&mut observer.turn) => {
                observer.finish_turn(ended, &mut inputs).await?;
            }
            error = blocking_work.blocking_failure() => {
                return Err(error).wrap_err("blocking work of a proactive Turn");
            }
            () = clock.sleep_until(next_tick) => {
                // Nothing tells us when a suspension runs out.
                observer.apply_suspension().await;
                observer.tick();
                next_tick = observer.next_tick();
            }
        }
    }
    observer.shut_down().await
}

struct Inputs {
    chat: broadcast::Receiver<Inbound>,
    events: mpsc::UnboundedReceiver<AgentEvent>,
    lifecycle: Lifecycle,
}

/// The running request. Dropping it is safe, it changes nothing.
struct Running {
    batch: Batch,
    call: Arc<DecisionCall>,
    priced: Option<Priced>,
    span: Span,
    response: BoxFuture<'static, Result<DecisionResponse, Failure>>,
}

enum Failure {
    Soul(eyre::Report),
    Request(LlmError),
}

impl Failure {
    fn is_same_reason(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Soul(_), Self::Soul(_)) => true,
            (Self::Request(error), Self::Request(other)) => error.is_same_reason(other),
            _ => false,
        }
    }

    /// How long to ask nothing after it.
    fn pause(&self) -> Option<Duration> {
        match self {
            Self::Request(LlmError::Provider {
                status: 429,
                reason,
            }) => Some(reason.retry_after().unwrap_or(DEFAULT_PAUSE).min(MAX_PAUSE)),
            _ => None,
        }
    }
}

/// Failures of one profile since its last answer.
struct Outage {
    since: Timestamp,
    failures: u32,
    /// End of the pause after the last 429.
    limited_until: Option<Timestamp>,
    /// One of each reason, at most [`MAX_LOGGED_REASONS`].
    logged: Vec<Failure>,
}

/// Limits the lines of one outage, however often its reason changes.
const MAX_LOGGED_REASONS: usize = 8;

async fn answer(running: &mut Option<Running>) -> Result<DecisionResponse, Failure> {
    match running {
        Some(running) => running.response.as_mut().await,
        None => std::future::pending().await,
    }
}

/// Aurora's running Turn. It is never dropped to stop it, because a tool may be
/// writing: `cancellation` ends it before its next step.
struct RunningTurn {
    /// The row for the dashboard, still without its outcome.
    evaluation: Evaluation,
    span: Span,
    cancellation: CommandCancellation,
    writes: Arc<AtomicUsize>,
    /// One task of its own: writes go on while the loop is busy, and a panic
    /// stays in there.
    task: JoinSet<TurnEnd>,
}

struct TurnEnd {
    /// The observed line in chat history.
    seq: Option<u64>,
    outcome: Result<TurnOutcome>,
}

async fn turn_ended(turn: &mut Option<RunningTurn>) -> Result<TurnEnd, JoinError> {
    if let Some(turn) = turn
        && let Some(ended) = turn.task.join_next().await
    {
        return ended;
    }
    std::future::pending().await
}

struct Observer {
    services: Arc<Services>,
    http: reqwest::Client,
    engine: Engine,
    /// What the settings ask for. A suspension comes on top.
    state: RunState,
    suspended: bool,
    call: Option<Arc<DecisionCall>>,
    priced: Option<Priced>,
    running: Option<Running>,
    turn: Option<RunningTurn>,
    active: Option<Active>,
    /// For tools that parse or compute on a blocking thread.
    blocking_work: CommandTaskGroup,
    daily: DailyFile,
    /// Twitch's id of the main channel, from the last message in it.
    channel_id: String,
    outage: Option<Outage>,
}

impl Observer {
    fn new(
        services: Arc<Services>,
        http: reqwest::Client,
        active: Option<Active>,
        daily: DailyFile,
        day: Option<DayCount>,
    ) -> Self {
        let limits = services.settings.load().ai.proactive.limits();
        let engine = Engine::new(limits, day, services.clock.now_utc());
        services.proactive.remove_hidden(engine.hidden());
        Self {
            services,
            http,
            engine,
            state: RunState::Disabled,
            suspended: false,
            call: None,
            priced: None,
            running: None,
            turn: None,
            active,
            blocking_work: CommandTaskGroup::new(),
            daily,
            channel_id: String::new(),
            outage: None,
        }
    }

    fn now(&self) -> Timestamp {
        self.services.clock.now_utc()
    }

    fn next_tick(&self) -> Timestamp {
        self.now() + self.engine.limits().interval
    }

    fn is_on(&self) -> bool {
        matches!(self.state, RunState::Observing | RunState::Active)
    }

    /// The end of the running pause.
    fn limited_until(&self, now: Timestamp) -> Option<Timestamp> {
        self.outage.as_ref()?.limited_until.filter(|end| now < *end)
    }

    fn publish(&self) {
        let now = self.now();
        let limits = self.engine.limits();
        self.services.proactive.publish(Status {
            state: if self.suspended && self.is_on() {
                RunState::Suspended
            } else {
                self.state
            },
            paused: self.engine.is_paused(),
            limited_until: self.limited_until(now),
            waiting: self.engine.waiting(now),
            writing: self.turn.is_some(),
            real: self.engine.real().remaining(limits, now),
            simulated: self.engine.simulated().remaining(limits, now),
        });
    }

    fn apply_settings(&mut self) {
        let settings = self.services.settings.load();
        let proactive = &settings.ai.proactive;
        self.engine.set_limits(proactive.limits());
        // Also while Disabled: the page shows the price before Observe is on.
        let priced = settings.ai.by_name(&proactive.profile).map(Priced::from);
        if priced != self.priced {
            self.services.proactive.reset_billing();
            self.priced = priced;
        }

        let wanted = match proactive.mode {
            Mode::Disabled => None,
            Mode::Observe => Some(RunState::Observing),
            Mode::Active => self.active.as_ref().map(|_| RunState::Active),
        };
        let (state, call) = match wanted {
            None => (RunState::Disabled, None),
            Some(state) => match self
                .services
                .llm
                .decision_call(&settings, &proactive.profile)
            {
                Ok(call) => (state, Some(Arc::new(call))),
                Err(error) => {
                    if self.state != RunState::NoProfile {
                        warn!(?error, profile = %proactive.profile, "ai.proactive.profile is not usable, proactive Aurora stays off");
                    }
                    (RunState::NoProfile, None)
                }
            },
        };
        if !self.is_current(call.as_deref()) {
            self.outage = None;
        }
        self.call = call;
        if state != self.state {
            info!(?state, "Proactive Aurora changed state");
            self.state = state;
        }
        let mode = match state {
            RunState::Observing => Mode::Observe,
            RunState::Active => Mode::Active,
            RunState::Disabled | RunState::NoProfile | RunState::Suspended => Mode::Disabled,
        };
        if self.engine.set_mode(mode) {
            self.stop();
        }
    }

    /// Whether `call` uses the profile that is in use now.
    fn is_current(&self, call: Option<&DecisionCall>) -> bool {
        let current = self.call.as_ref().map(|current| &current.profile);
        current == call.map(|call| &call.profile)
    }

    async fn apply_suspension(&mut self) {
        let suspension = &self.services.suspension;
        let suspended = suspension.is_suspended(AI_SUSPEND_KEY).await.is_some();
        if suspended == self.suspended {
            return;
        }
        self.suspended = suspended;
        self.outage = None;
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
                if self.is_on()
                    && message.channel_login == *channel
                    && inbound.origin().await.is_heard_by_aurora()
                {
                    self.channel_id.clone_from(&message.channel_id);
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

    fn missed(&mut self, skipped: u64) {
        metrics::broadcast_lagged("proactive", skipped);
        self.moderate(Moderation::Missed, self.now());
    }

    fn moderate(&mut self, event: Moderation, at: Timestamp) {
        let stop = self.engine.moderate(event, at, self.now());
        self.services.proactive.remove_hidden(self.engine.hidden());
        if stop {
            self.stop();
        }
    }

    fn tick(&mut self) {
        let now = self.now();
        if self.engine.stop_if_stale(now) {
            self.stop();
        }
        let tick = if self.limited_until(now).is_some() {
            self.engine.tick_limited(now)
        } else {
            self.engine.tick(now)
        };
        match tick {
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
        let used = call.clone();
        let input = batch.clone();
        let response = async move {
            let soul = store
                .read_kind(&FileKind::Soul)
                .await
                .map_err(Failure::Soul)?;
            let watchlist = store.watchlist().await.map(|file| file.body);
            let request = decision::request(
                &call.profile.model,
                &soul.body,
                watchlist.as_deref(),
                &input,
            );
            call.send(&http, DECISION_AGENT, &request)
                .await
                .map_err(Failure::Request)
        };
        self.running = Some(Running {
            batch,
            call: used,
            priced: self.priced.clone(),
            response: Box::pin(response.instrument(span.clone())),
            span,
        });
    }

    /// End the running request or Turn because the engine said so.
    fn stop(&mut self) {
        if let Some(running) = self.running.take() {
            // A stopped operation cannot start a Turn.
            self.conclude(running, None, Outcome::Failed);
        }
        if let Some(turn) = &self.turn {
            turn.cancellation.cancel();
        }
    }

    fn finish(&mut self, response: Result<DecisionResponse, Failure>, lifecycle: &Lifecycle) {
        let Some(running) = self.running.take() else {
            return;
        };
        let _entered = running.span.clone().entered();
        // The profile may have changed since. How the old one did says nothing
        // about the new one.
        let current = self.is_current(Some(&running.call));
        let response = match response {
            Ok(response) => response,
            Err(failure) => {
                if current {
                    self.request_failed(failure);
                } else {
                    debug!("Decision request of the previous profile failed");
                }
                self.conclude(running, None, Outcome::Failed);
                return;
            }
        };
        if current && let Some(outage) = self.outage.take() {
            info!(
                failures = outage.failures,
                outage_secs = self.now().duration_since(outage.since).as_secs(),
                "Decision requests work again"
            );
        }
        if running.priced == self.priced
            && let Some(cost) = response.usage.as_ref().and_then(|usage| usage.cost)
        {
            self.services.proactive.count_cost(cost);
        }
        let turn = match decision::verdict(&response.answers, &running.batch) {
            Ok(verdict) => self.conclude(running, Some(&verdict), Outcome::Silent),
            Err(error) => {
                warn!(?error, "Decision answer unusable");
                self.conclude(running, None, Outcome::Unusable)
            }
        };
        if let Some((line, evaluation, span)) = turn {
            self.start_turn(line, evaluation, span, lifecycle);
        }
    }

    /// Report the end to the engine, and to the dashboard unless a Turn has to
    /// start now. `silent` says why nothing would be said unless the engine has
    /// another reason.
    fn conclude(
        &mut self,
        running: Running,
        verdict: Option<&Verdict>,
        silent: Outcome,
    ) -> Option<(Arc<Line>, Evaluation, Span)> {
        let selected = verdict.and_then(|verdict| verdict.selected.clone());
        let mut evaluation = Evaluation {
            at: self.now(),
            candidates: running.batch.candidates.len(),
            answer: verdict.map(|verdict| (verdict.choice, verdict.probability)),
            selected: selected.map_or(Selected::Nothing, Selected::Line),
            outcome: silent,
            writes: 0,
        };
        match self.engine.decided(verdict, self.now()) {
            Decided::Silent => {}
            Decided::Suppressed(block) => evaluation.outcome = Outcome::Suppressed(block),
            Decided::WouldSpeak(_) => evaluation.outcome = Outcome::WouldSpeak,
            Decided::StartTurn(line) => return Some((line, evaluation, running.span)),
        }
        self.record(evaluation, &running.span);
        None
    }

    fn record(&self, mut evaluation: Evaluation, span: &Span) {
        span.record("aurora.outcome", tracing::field::debug(evaluation.outcome));
        // Removed while the Turn ran.
        if let Selected::Line(line) = &evaluation.selected
            && self.engine.hidden().hides(line)
        {
            evaluation.selected = Selected::Removed;
        }
        self.services.proactive.record(evaluation);
    }

    fn start_turn(
        &mut self,
        line: Arc<Line>,
        evaluation: Evaluation,
        span: Span,
        lifecycle: &Lifecycle,
    ) {
        // The engine is only in Active while there is one.
        let Some(active) = &self.active else {
            self.engine.end_operation();
            return;
        };
        let cancellation =
            CommandCancellation::from_token(lifecycle.cancellation_token().child_token());
        let writes = Arc::<AtomicUsize>::default();
        let mut input = TurnInput {
            origin: TurnOrigin::Autonomous(ObservedMessage {
                author: line.display_name.clone(),
                text: line.text.clone(),
                seq: None,
                removals: self.services.proactive.clone(),
                writes: writes.clone(),
            }),
            channel_login: self.services.channel.clone(),
            channel_id: self.channel_id.clone(),
            cancellation: cancellation.clone(),
        };
        let turns = active.turns.clone();
        let chat = self.services.chat_ctx.clone();
        let work = async move {
            let seq = match (&chat, &line.author) {
                (Some(chat), Author::Chatter { user_id: Some(id) }) => {
                    let history = chat.primary_history.lock().await;
                    history.seq_of_text(id, &line.text)
                }
                _ => None,
            };
            if let TurnOrigin::Autonomous(message) = &mut input.origin {
                message.seq = seq;
            }
            let outcome = turns.run_turn(input).await;
            TurnEnd { seq, outcome }
        };
        let mut task = JoinSet::new();
        task.spawn(self.blocking_work.scope(work.instrument(span.clone())));
        self.turn = Some(RunningTurn {
            evaluation,
            span,
            cancellation,
            writes,
            task,
        });
    }

    /// Fails if the Turn panicked.
    async fn finish_turn(
        &mut self,
        ended: Result<TurnEnd, JoinError>,
        inputs: &mut Inputs,
    ) -> Result<()> {
        let Some(turn) = self.turn.take() else {
            return Ok(());
        };
        let ended = ended.wrap_err("proactive Turn")?;
        let span = turn.span.clone();
        async {
            let outcome = match ended {
                TurnEnd {
                    seq,
                    outcome:
                        Ok(TurnOutcome::Reply {
                            text,
                            display_name,
                            reasoning,
                            ..
                        }),
                } if !speech::is_command(&text) => {
                    self.deliver(inputs, seq, text, display_name, reasoning)
                        .await
                }
                ended => {
                    let stopped = self.engine.end_operation();
                    stopped.map_or_else(|| without_message(ended.outcome), Outcome::Suppressed)
                }
            };
            self.close_turn(turn, outcome);
        }
        .instrument(span)
        .await;
        Ok(())
    }

    fn close_turn(&self, turn: RunningTurn, outcome: Outcome) {
        let writes = turn.writes.load(Ordering::Relaxed);
        info!(?outcome, writes, "Proactive Turn ended");
        let evaluation = Evaluation {
            outcome,
            writes,
            ..turn.evaluation
        };
        self.record(evaluation, &turn.span);
    }

    /// Its lifecycle token is already cancelled, so the Turn only finishes the
    /// writes it has started. Nothing is sent.
    async fn shut_down(&mut self) -> Result<()> {
        if let Some(mut turn) = self.turn.take() {
            turn.cancellation.cancel();
            while let Some(ended) = turn.task.join_next().await {
                ended.wrap_err("proactive Turn")?;
            }
            self.close_turn(turn, Outcome::Suppressed(Block::ModeChanged));
        }
        self.blocking_work
            .join_all()
            .await
            .wrap_err("blocking work of a proactive Turn")
    }

    /// Send Aurora's message, if it may still be sent. The order matters: it is
    /// counted on disk first, then everything that happened meanwhile is
    /// taken in, and after the last check nothing can stop the message.
    async fn deliver(
        &mut self,
        inputs: &mut Inputs,
        seq: Option<u64>,
        text: String,
        display_name: String,
        reasoning: Option<String>,
    ) -> Outcome {
        let Some(active) = self.active.clone() else {
            self.engine.end_operation();
            return Outcome::TurnFailed;
        };
        let day = match self.engine.reserve_message(self.now()) {
            Ok(day) => day,
            Err(block) => return Outcome::Suppressed(block),
        };
        if !self.save(day).await {
            self.engine.end_operation();
            return Outcome::CountNotSaved;
        }
        // Until the message is in chat history, so an explicit Turn that starts
        // now knows about it.
        let Ok(_slot) = active.turns.aurora_slot().try_lock() else {
            return self.withdraw(Block::ExplicitTurn).await;
        };
        if !active.channel.is_joined().await {
            self.moderate(Moderation::Missed, self.now());
        }
        self.catch_up(inputs).await;
        if inputs.lifecycle.is_cancelled() {
            return self.withdraw(Block::ModeChanged).await;
        }
        match self.engine.confirm_send(self.now()) {
            Err(block) => return self.withdraw(block).await,
            // Midnight: the new day has no saved count for it.
            Ok(confirmed) if confirmed != day => return self.withdraw(Block::Stale).await,
            Ok(_) => {}
        }

        let sent = tokio::time::timeout(SEND_TIMEOUT, self.send(&active, &text))
            .await
            .unwrap_or_else(|_elapsed| {
                warn!("Proactive message not confirmed in time, counted as sent");
                Err(Outcome::Unconfirmed)
            });
        if let Err(Outcome::Refused) = sent {
            self.engine.refused(self.now());
            self.save(self.engine.day_count(self.now())).await;
            return Outcome::Refused;
        }
        let at = self.now();
        let spoken = sent.as_ref().ok();
        self.engine.finish_send(Some(Arc::new(Line {
            at,
            message_id: spoken.and_then(|spoken| spoken.message_id.clone()),
            author: Author::Aurora,
            // Also of an unconfirmed one: a mod may remove it.
            login: spoken
                .map_or(active.turns.aurora_login(), |spoken| &spoken.login)
                .to_owned(),
            display_name: display_name.clone(),
            text: text.clone(),
        })));
        match sent {
            Ok(spoken) => {
                let said = Said {
                    display_name: &display_name,
                    line: &text,
                    reasoning,
                    answers: seq,
                };
                active
                    .turns
                    .record_reply(Agent::Aurora, &spoken, said, at)
                    .await
                    .ok();
                Outcome::Sent
            }
            Err(outcome) => outcome,
        }
    }

    /// Everything that happened up to now, so the last check knows about it.
    async fn catch_up(&mut self, inputs: &mut Inputs) {
        self.apply_settings();
        self.apply_suspension().await;
        while let Ok(event) = inputs.events.try_recv() {
            self.agent_event(event);
        }
        loop {
            match inputs.chat.try_recv() {
                Ok(inbound) => self.chat_message(&inbound).await,
                Err(broadcast::error::TryRecvError::Lagged(skipped)) => self.missed(skipped),
                Err(
                    broadcast::error::TryRecvError::Empty | broadcast::error::TryRecvError::Closed,
                ) => return,
            }
        }
    }

    /// Give a saved count back, because the message is not sent.
    async fn withdraw(&mut self, block: Block) -> Outcome {
        self.engine.finish_send(None);
        self.save(self.engine.day_count(self.now())).await;
        Outcome::Suppressed(block)
    }

    /// `&mut self` here and in [`Self::send`], because the running request is not
    /// `Sync`.
    async fn save(&mut self, day: DayCount) -> bool {
        match self.daily.save(day).await {
            Ok(()) => true,
            Err(error) => {
                crate::log_handled!(error, error, "aurora_daily.ron save failed");
                false
            }
        }
    }

    /// The error is [`Outcome::Refused`] or [`Outcome::Unconfirmed`].
    async fn send(&mut self, active: &Active, text: &str) -> Result<SpokenMessage, Outcome> {
        let request = SpeakRequest {
            broadcaster_id: &self.channel_id,
            channel_login: &self.services.channel,
            text: text.to_owned(),
            reply_parent_message_id: None,
        };
        match active.turns.speak(Agent::Aurora, request).await {
            Ok(Some(spoken)) => Ok(spoken),
            Ok(None) if active.channel.say(text).await => Ok(SpokenMessage {
                message_id: None,
                login: active.turns.bot_username().to_owned(),
            }),
            Ok(None) => Err(Outcome::Unconfirmed),
            Err(error) => {
                let outcome = if error.is_refusal() {
                    Outcome::Refused
                } else {
                    Outcome::Unconfirmed
                };
                crate::log_handled!(error, error, ?outcome, "Proactive message not sent");
                Err(outcome)
            }
        }
    }

    /// Count and log it, and pause after a 429.
    ///
    /// Each reason is logged once per outage: a wrong key would otherwise repeat
    /// every interval, and so would two reasons that take turns. Of an error
    /// only what holds no chat, because a provider can quote what it was sent.
    fn request_failed(&mut self, failure: Failure) {
        let now = self.now();
        let pause = failure.pause();
        let outage = self.outage.get_or_insert_with(|| Outage {
            since: now,
            failures: 0,
            limited_until: None,
            logged: Vec::new(),
        });
        outage.failures += 1;
        if let Some(pause) = pause {
            outage.limited_until = Some(now + pause);
        }
        if outage.logged.len() >= MAX_LOGGED_REASONS
            || outage
                .logged
                .iter()
                .any(|logged| logged.is_same_reason(&failure))
        {
            debug!("Decision request failed again");
            return;
        }
        match &failure {
            Failure::Soul(error) => error!(?error, "SOUL not readable, chat not judged"),
            Failure::Request(error) => {
                let kind = error.variant_name();
                match error {
                    LlmError::Provider { status, reason } if *status < 500 && *status != 429 => {
                        error!(kind, status, %reason, "Decision request refused");
                    }
                    LlmError::Provider { status, reason } => {
                        let pause_secs = pause.map(|pause| pause.as_millis().div_ceil(1000));
                        warn!(kind, status, %reason, pause_secs, "Decision request failed");
                    }
                    _ => warn!(kind, "Decision request failed"),
                }
            }
        }
        outage.logged.push(failure);
    }
}

/// A Turn that ended by itself.
fn without_message(outcome: Result<TurnOutcome>) -> Outcome {
    match outcome {
        Ok(TurnOutcome::Silent) => Outcome::TurnSilent,
        Ok(TurnOutcome::Reply { .. }) => Outcome::Command,
        // A notice is for a viewer who asked.
        Ok(TurnOutcome::Failed | TurnOutcome::Notice { .. }) => Outcome::TurnFailed,
        Err(error) => {
            crate::log_handled!(error, error, "Proactive Turn failed");
            Outcome::TurnFailed
        }
    }
}
