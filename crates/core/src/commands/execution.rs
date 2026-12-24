//! `CommandExecutionManager`: admission and scheduling of Background commands.
//!
//! An invocation starts when the global, per-user and per-command active
//! counts are all below their limits; otherwise it joins one pending queue,
//! and a full queue (any of the three) answers `zu viel zu tun`. Refill starts
//! the oldest queued invocation that may start now, so an entry held back by
//! its own user's or command's limit never stalls the others behind it. A
//! pending limit of 0 means no queue.
//!
//! The limits are live `commands.execution.*` knobs: every check reads the
//! current snapshot and the manager refills on settings changes, so a raised
//! limit starts queued work at once. A lowered one never cancels a running
//! command or drops a queued one; it only gates new starts and admissions.
//! The admission handoff capacity stays a constant.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::Arc;
use std::task::{Poll, Waker};

use eyre::Result;
use parking_lot::Mutex;
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};
use tokio::task::{JoinError, JoinSet};
use tokio_util::sync::CancellationToken;
use tracing::{Instrument as _, Span, debug, info, warn};
use twitch_irc::{login::LoginCredentials, message::PrivmsgMessage, transport::Transport};

use super::{
    Command, CommandId, CommandRegistry, ExecutionClass, normalize_username,
    reply_emotes::{ReplyEmoteCategory, error_reply},
};
use crate::settings::{CommandExecutionSettings, SettingsHandle};
use crate::twitch::ChatSender;

/// User-facing wording for this module.
pub mod msg {
    /// Generic capacity response emitted by the execution layer.
    pub const CAPACITY_REJECTION: &str = "zu viel zu tun";
    /// Chat fallback for a command whose `execute` returned a non-cancellation
    /// `Err` (ADR-0012 rule 7).
    pub const COMMAND_FAILURE: &str = "Da ist was schiefgelaufen";
}

/// Capacity of the task-to-task admission handoff.
pub const COMMAND_ADMISSION_CAPACITY: usize = 256;

/// Upper bound on a capacity reply attempt before the manager resumes scheduling.
const CAPACITY_REPLY_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(100);
/// Maximum number of login/ID pairs retained only for discrepancy tracing.
const MAX_TRACKED_LOGIN_IDS: usize = 256;

/// Cancellation capability checked at command operation boundaries.
///
/// The manager receives this from Candidate 08. It deliberately carries no
/// process-wide lifecycle state and has no deadline of its own.
#[derive(Clone, Debug, Default)]
pub struct CommandCancellation(CancellationToken);

impl CommandCancellation {
    pub fn new() -> Self {
        Self(CancellationToken::new())
    }

    /// Derive command cancellation from the application lifecycle's single
    /// latched stop token. Production composition uses this constructor so
    /// command ingress, execution, and operation-boundary cancellation cannot
    /// drift onto independent shutdown signals.
    pub(crate) fn from_token(token: CancellationToken) -> Self {
        Self(token)
    }

    pub fn cancel(&self) {
        self.0.cancel();
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.is_cancelled()
    }

    /// Wait until graceful shutdown starts cancelling command work.
    pub async fn cancelled(&self) {
        self.0.cancelled().await;
    }

    /// Wait on a remote service, or stop as soon as shutdown starts: such a
    /// wait can outlast the supervisor's drain window. Only for work that is
    /// safe to drop halfway, never around a file write.
    pub async fn race<F: Future>(
        &self,
        work: F,
    ) -> std::result::Result<F::Output, CommandCancelled> {
        tokio::select! {
            biased;
            () = self.cancelled() => Err(CommandCancelled),
            output = work => Ok(output),
        }
    }

    /// Stop an invocation before its next externally visible operation.
    pub fn check(&self) -> std::result::Result<(), CommandCancelled> {
        if self.is_cancelled() {
            Err(CommandCancelled)
        } else {
            Ok(())
        }
    }
}

/// Operation-boundary cancellation returned by a command that stopped cleanly.
#[derive(Clone, Copy, Debug, Error, Eq, PartialEq)]
#[error("command cancelled")]
pub struct CommandCancelled;

/// Stable identity used by per-user admission counters.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum UserKey {
    TwitchId(String),
    Login(String),
}

impl UserKey {
    /// Prefer Twitch's immutable user ID and fall back to the normalized login.
    pub fn from_privmsg(privmsg: &PrivmsgMessage) -> std::result::Result<Self, UserKeyError> {
        let id = privmsg.sender.id.trim();
        if !id.is_empty() {
            return Ok(Self::TwitchId(id.to_owned()));
        }

        let login = normalize_username(privmsg.sender.login.trim());
        if login.is_empty() {
            Err(UserKeyError)
        } else {
            Ok(Self::Login(login))
        }
    }
}

impl fmt::Display for UserKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TwitchId(id) => write!(f, "twitch:{id}"),
            Self::Login(login) => write!(f, "login:{login}"),
        }
    }
}

/// A PRIVMSG has neither a usable user ID nor login.
#[derive(Clone, Copy, Debug, Error, Eq, PartialEq)]
#[error("command sender has neither a Twitch user ID nor a login")]
pub struct UserKeyError;

/// Fully owned data available for one command execution.
#[derive(Clone)]
pub struct CommandContext<T, L>
where
    T: Transport,
    L: LoginCredentials,
{
    /// The complete chat message that triggered the command.
    pub privmsg: PrivmsgMessage,
    /// Shared sanitizing sender owned by the process composition seam.
    pub sender: Arc<ChatSender<T, L>>,
    /// Live runtime settings, read again whenever a reply is formatted.
    pub settings: SettingsHandle,
    /// The first word that matched the command.
    pub trigger: String,
    /// Remaining words after the command name.
    pub args: Vec<String>,
    /// Lifecycle cancellation derived from Candidate 08.
    pub cancellation: CommandCancellation,
    /// Stable key used for admission and tracing.
    pub user_key: UserKey,
    /// Aurora runs this command for the viewer (ADR-0026).
    pub delegated: bool,
}

impl<T, L> CommandContext<T, L>
where
    T: Transport,
    L: LoginCredentials,
{
    /// Whether the invoker may use admin rights: a broadcaster or moderator
    /// badge, or a user id in `twitch.hidden_admins`. Never in a delegated run,
    /// so every admin check in a command must go through here.
    pub fn is_admin(&self) -> bool {
        !self.delegated
            && (self
                .privmsg
                .badges
                .iter()
                .any(|badge| badge.name == "broadcaster" || badge.name == "moderator")
                || self
                    .settings
                    .load()
                    .twitch
                    .hidden_admins
                    .contains(&self.privmsg.sender.id))
    }
}

/// A resolved command ID and its owned execution context.
pub struct CommandInvocation<T, L>
where
    T: Transport,
    L: LoginCredentials,
{
    pub command_id: CommandId,
    pub context: CommandContext<T, L>,
    /// The `command` span of this invocation. Execution runs inside it,
    /// including after the handoff to the background manager.
    pub span: Span,
    pub(crate) reminder_completion: Option<oneshot::Sender<()>>,
}

impl<T, L> CommandInvocation<T, L>
where
    T: Transport,
    L: LoginCredentials,
{
    /// Build an invocation after the caller has resolved the canonical ID.
    #[expect(
        clippy::too_many_arguments,
        reason = "constructor assembles the complete owned command invocation"
    )]
    pub fn new(
        command_id: CommandId,
        privmsg: PrivmsgMessage,
        sender: Arc<ChatSender<T, L>>,
        settings: SettingsHandle,
        trigger: String,
        args: Vec<String>,
        cancellation: CommandCancellation,
        span: Span,
    ) -> std::result::Result<Self, UserKeyError> {
        let user_key = UserKey::from_privmsg(&privmsg)?;
        Ok(Self {
            command_id,
            context: CommandContext {
                privmsg,
                sender,
                settings,
                trigger,
                args,
                cancellation,
                user_key,
                delegated: false,
            },
            span,
            reminder_completion: None,
        })
    }

    async fn reject_capacity(self, reason: CapacityRejection) {
        reject_capacity(&self, reason).await;
    }
}

/// Result of one admitted command task.
#[derive(Debug)]
pub struct TaskCompletion {
    pub command_id: CommandId,
    pub user_key: UserKey,
    pub result: TaskResult,
}

/// Command-local completion state. Errors other than cancellation do not fail
/// the manager; a `Failed` command has already been sent the chat fallback.
#[derive(Debug)]
pub enum TaskResult {
    Succeeded,
    Failed(eyre::Report),
    Cancelled,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CapacityRejection {
    AdmissionChannel,
    PendingQueue,
    UserPending,
    CommandPending,
}

impl CapacityRejection {
    const fn as_str(self) -> &'static str {
        match self {
            Self::AdmissionChannel => "admission_channel_full",
            Self::PendingQueue => "pending_queue_full",
            Self::UserPending => "user_pending_full",
            Self::CommandPending => "command_pending_full",
        }
    }
}

async fn reject_capacity<T, L>(invocation: &CommandInvocation<T, L>, reason: CapacityRejection)
where
    T: Transport,
    L: LoginCredentials,
{
    async {
        warn!(
            command_id = %invocation.command_id,
            execution_class = ?ExecutionClass::Background,
            trigger = %invocation.context.trigger,
            user_key = %invocation.context.user_key,
            reason = reason.as_str(),
            CAPACITY_REJECTION_MESSAGE = msg::CAPACITY_REJECTION,
            "command invocation rejected for capacity"
        );
        if tokio::time::timeout(
            CAPACITY_REPLY_TIMEOUT,
            invocation.context.sender.reply(
                &invocation.context.privmsg,
                error_reply(
                    &invocation.context.settings,
                    ReplyEmoteCategory::Limit,
                    msg::CAPACITY_REJECTION,
                ),
            ),
        )
        .await
        .is_err()
        {
            warn!(
                timeout_ms = CAPACITY_REPLY_TIMEOUT.as_millis(),
                "capacity rejection reply did not complete before the scheduling bound"
            );
        }
    }
    .instrument(invocation.span.clone())
    .await;
}

/// Reply the chat fallback for a failed command. Silent once lifecycle
/// cancellation has started: no cancelled invocation crosses its reply
/// boundary.
pub(crate) async fn reply_command_failure<T, L>(
    sender: &ChatSender<T, L>,
    privmsg: &PrivmsgMessage,
    settings: &SettingsHandle,
    cancellation: &CommandCancellation,
) where
    T: Transport,
    L: LoginCredentials,
{
    if cancellation.is_cancelled() {
        return;
    }
    sender
        .reply(
            privmsg,
            error_reply(settings, ReplyEmoteCategory::Failure, msg::COMMAND_FAILURE),
        )
        .await;
}

/// Non-blocking send side of the bounded ingress-to-manager handoff.
pub struct CommandAdmissionSender<T, L>
where
    T: Transport,
    L: LoginCredentials,
{
    sender: mpsc::Sender<CommandInvocation<T, L>>,
}

impl<T, L> CommandAdmissionSender<T, L>
where
    T: Transport,
    L: LoginCredentials,
{
    /// Try to hand off without waiting for queue capacity. A full channel sends
    /// the exact generic busy response through the invocation's `ChatSender`.
    pub async fn try_admit(
        &self,
        invocation: CommandInvocation<T, L>,
    ) -> std::result::Result<(), CommandAdmissionError> {
        match self.sender.try_send(invocation) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(invocation)) => {
                invocation
                    .reject_capacity(CapacityRejection::AdmissionChannel)
                    .await;
                Err(CommandAdmissionError::Capacity)
            }
            Err(mpsc::error::TrySendError::Closed(_)) => Err(CommandAdmissionError::Closed),
        }
    }
}

/// Receiving half owned by `CommandExecutionManager`.
pub struct CommandAdmissionReceiver<T, L>
where
    T: Transport,
    L: LoginCredentials,
{
    receiver: mpsc::Receiver<CommandInvocation<T, L>>,
}

impl<T, L> CommandAdmissionReceiver<T, L>
where
    T: Transport,
    L: LoginCredentials,
{
    async fn recv(&mut self) -> Option<CommandInvocation<T, L>> {
        self.receiver.recv().await
    }

    pub fn close(&mut self) {
        self.receiver.close();
    }
}

/// Why an invocation could not cross the admission boundary.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CommandAdmissionError {
    Capacity,
    Closed,
}

/// Create the production bounded admission channel.
pub fn command_admission_channel<T, L>()
-> (CommandAdmissionSender<T, L>, CommandAdmissionReceiver<T, L>)
where
    T: Transport,
    L: LoginCredentials,
{
    command_admission_channel_with_capacity(COMMAND_ADMISSION_CAPACITY)
}

fn command_admission_channel_with_capacity<T, L>(
    capacity: usize,
) -> (CommandAdmissionSender<T, L>, CommandAdmissionReceiver<T, L>)
where
    T: Transport,
    L: LoginCredentials,
{
    assert!(capacity > 0, "command admission capacity must be non-zero");
    let (sender, receiver) = mpsc::channel(capacity);
    (
        CommandAdmissionSender { sender },
        CommandAdmissionReceiver { receiver },
    )
}

#[derive(Clone, Copy, Default)]
struct UserCounters {
    active: usize,
    pending: usize,
}

/// Concrete bounded manager for accepted background command invocations.
///
/// Its admission limits are the live `commands.execution` settings: every
/// admission and start decision reads the current snapshot, and a settings
/// change triggers a refill so a raised limit starts queued work at once.
/// Lowering a limit never cancels running work or drops queued work.
pub struct CommandExecutionManager<T, L>
where
    T: Transport,
    L: LoginCredentials,
{
    admission: CommandAdmissionReceiver<T, L>,
    registry: Arc<CommandRegistry<T, L>>,
    settings: SettingsHandle,
    pending: VecDeque<CommandInvocation<T, L>>,
    users: HashMap<UserKey, UserCounters>,
    active_per_command: HashMap<CommandId, usize>,
    recent_login_ids: VecDeque<(String, String)>,
    active: usize,
    task_group: CommandTaskGroup,
}

impl<T, L> CommandExecutionManager<T, L>
where
    T: Transport + Send + Sync + 'static,
    L: LoginCredentials + Send + Sync + 'static,
{
    pub fn new(
        admission: CommandAdmissionReceiver<T, L>,
        registry: Arc<CommandRegistry<T, L>>,
        settings: SettingsHandle,
    ) -> Self {
        Self {
            admission,
            registry,
            settings,
            pending: VecDeque::new(),
            users: HashMap::new(),
            active_per_command: HashMap::new(),
            recent_login_ids: VecDeque::new(),
            active: 0,
            task_group: CommandTaskGroup::new(),
        }
    }

    /// Admission limits from the current settings snapshot.
    fn limits(&self) -> CommandExecutionSettings {
        self.settings.load().commands.execution.clone()
    }

    /// A clonable adapter Candidate 08 can join or abort while this manager is
    /// owned by its supervised task.
    pub fn task_group(&self) -> CommandTaskGroup {
        self.task_group.clone()
    }

    /// Run until Candidate 08 cancellation causes ingress to close admission.
    pub async fn run(mut self, cancellation: CommandCancellation) -> Result<()> {
        if self.task_group.is_closed() {
            return self.fail(ExecutionError::TaskGroupClosed).await;
        }

        // Armed before the first refill, so a dashboard edit committed while
        // the loop is busy is still seen at the next `select!`.
        let mut settings_changes = self.settings.subscribe();
        loop {
            if let Err(error) = self.refill_pending() {
                return self.fail(error).await;
            }
            if self.task_group.is_closed() {
                return self.fail(ExecutionError::TaskGroupClosed).await;
            }

            tokio::select! {
                biased;
                event = async {
                    if self.task_group.is_empty() {
                        std::future::pending::<TaskGroupEvent>().await
                    } else {
                        self.task_group.join_next_event().await
                    }
                } => {
                    if let Err(error) = self.handle_task_group_event(event) {
                        return self.fail(error).await;
                    }
                }
                () = settings_changes.next() => {
                    // The loop top refills against the new snapshot, so a
                    // raised limit starts queued work without waiting for a
                    // completion. A lowered one only gates future starts.
                    debug!(
                        active = self.active,
                        pending = self.pending.len(),
                        "settings changed, re-checking queued command invocations"
                    );
                }
                incoming = self.admission.recv() => {
                    let Some(invocation) = incoming else {
                        if !cancellation.is_cancelled() {
                            return self.fail(ExecutionError::AdmissionClosedWhileRunning).await;
                        }
                        break;
                    };

                    if let Err(error) = self.admit(invocation).await {
                        return self.fail(error).await;
                    }
                    if let Err(error) = self.refill_pending() {
                        return self.fail(error).await;
                    }
                }
            }
        }

        info!(
            pending_discarded = self.pending.len(),
            active = self.active,
            "command execution manager draining"
        );
        self.discard_pending();
        while !self.task_group.is_empty() {
            match self.task_group.join_next_event().await {
                TaskGroupEvent::Command(Some(Ok(completion))) => {
                    if let Err(error) = self.finish(completion) {
                        return self.fail(error).await;
                    }
                }
                TaskGroupEvent::Command(Some(Err(join_error))) => {
                    return self
                        .fail(
                            eyre::Report::new(join_error).wrap_err(ExecutionError::CommandPanicked),
                        )
                        .await;
                }
                TaskGroupEvent::Command(None) => {}
                TaskGroupEvent::Blocking(result) => {
                    if let Err(join_error) = result {
                        let error = if join_error.is_panic() {
                            ExecutionError::BlockingChildPanicked
                        } else {
                            ExecutionError::TaskGroupCleanupFailed
                        };
                        return self
                            .fail(eyre::Report::new(join_error).wrap_err(error))
                            .await;
                    }
                }
                TaskGroupEvent::Child(result) => {
                    if let Err(join_error) = result {
                        let error = if join_error.is_panic() {
                            ExecutionError::ApplicationChildPanicked
                        } else {
                            ExecutionError::TaskGroupCleanupFailed
                        };
                        return self
                            .fail(eyre::Report::new(join_error).wrap_err(error))
                            .await;
                    }
                }
                TaskGroupEvent::Closed => {
                    return self.fail(ExecutionError::TaskGroupClosed).await;
                }
            }
        }
        if let Err(group_error) = self.task_group.join_all().await {
            return self.fail(ExecutionError::from(group_error)).await;
        }
        info!("command execution manager drained");
        Ok(())
    }

    /// Classify one task-group event. Failures carry the join error as their
    /// source and are not logged here: [`Self::fail`] owns the one report.
    fn handle_task_group_event(&mut self, event: TaskGroupEvent) -> Result<()> {
        let joined = |join_error: JoinError, error: ExecutionError| -> Result<()> {
            Err(eyre::Report::new(join_error).wrap_err(error))
        };
        match event {
            TaskGroupEvent::Command(Some(Ok(completion))) => Ok(self.finish(completion)?),
            TaskGroupEvent::Command(Some(Err(join_error))) if join_error.is_panic() => {
                joined(join_error, ExecutionError::CommandPanicked)
            }
            TaskGroupEvent::Command(Some(Err(join_error))) => {
                joined(join_error, ExecutionError::CommandAborted)
            }
            TaskGroupEvent::Command(None) => Ok(()),
            TaskGroupEvent::Blocking(Err(join_error)) if join_error.is_panic() => {
                joined(join_error, ExecutionError::BlockingChildPanicked)
            }
            TaskGroupEvent::Blocking(Err(join_error)) => {
                joined(join_error, ExecutionError::TaskGroupCleanupFailed)
            }
            TaskGroupEvent::Blocking(Ok(())) => Ok(()),
            TaskGroupEvent::Child(Err(join_error)) if join_error.is_panic() => {
                joined(join_error, ExecutionError::ApplicationChildPanicked)
            }
            TaskGroupEvent::Child(Err(join_error)) => {
                joined(join_error, ExecutionError::TaskGroupCleanupFailed)
            }
            TaskGroupEvent::Child(Ok(())) => Ok(()),
            TaskGroupEvent::Closed => Err(ExecutionError::TaskGroupClosed.into()),
        }
    }

    /// The single invariant/teardown cleanup path. Pending work is discarded,
    /// task admission is closed, and all command/application-owned children are
    /// aborted and joined before the manager returns an error.
    ///
    /// The returned error is a process fault: the lifecycle supervisor logs it
    /// once (ADR-0012 rule 5), so this only marks the span. When cleanup fails,
    /// the cleanup error replaces it, so the original is logged here instead.
    async fn fail(&mut self, error: impl Into<eyre::Report>) -> Result<()> {
        let error = error.into();
        crate::util::observability::mark_span_error(&error);
        self.task_group.close();
        self.discard_pending();
        if let Err(group_error) = self.task_group.abort_and_join().await {
            crate::log_handled!(error, error, "command execution manager failed");
            return Err(ExecutionError::TaskGroup(group_error).into());
        }
        Err(error)
    }

    async fn admit(&mut self, invocation: CommandInvocation<T, L>) -> Result<(), ExecutionError> {
        let entry = self
            .registry
            .get(&invocation.command_id)
            .ok_or(ExecutionError::UnknownCommandId(invocation.command_id))?;
        if entry.execution_policy() != ExecutionClass::Background {
            return Err(ExecutionError::InlineCommandAdmitted(invocation.command_id));
        }
        let command = entry.command().clone();

        let limits = self.limits();
        if self.can_start(&invocation, &limits) {
            self.record_identity(&invocation.context);
            self.trace_accepted(&invocation);
            self.start(command, invocation, false)?;
            return Ok(());
        }

        // Judged against the current limits only: a queue already longer
        // than a lowered limit keeps its entries, and new admissions are
        // rejected until it drains below the limit.
        let rejection = if self.pending.len() >= limits.max_pending {
            Some(CapacityRejection::PendingQueue)
        } else if self.per_user_pending(&invocation.context.user_key) >= limits.max_pending_per_user
        {
            Some(CapacityRejection::UserPending)
        } else if self.per_command_pending(&invocation.command_id) >= limits.max_pending_per_command
        {
            Some(CapacityRejection::CommandPending)
        } else {
            None
        };

        if let Some(reason) = rejection {
            warn!(
                command_id = %invocation.command_id,
                execution_class = ?ExecutionClass::Background,
                trigger = %invocation.context.trigger,
                user_key = %invocation.context.user_key,
                active = self.active,
                pending = self.pending.len(),
                per_command_active = self.per_command_active(&invocation.command_id),
                per_user_active = self.per_user_active(&invocation.context.user_key),
                reason = reason.as_str(),
                "command invocation rejected for capacity"
            );
            reject_capacity(&invocation, reason).await;
            return Ok(());
        }

        self.record_identity(&invocation.context);
        self.trace_accepted(&invocation);
        self.increment_pending(&invocation.command_id, &invocation.context.user_key);
        self.pending.push_back(invocation);
        Ok(())
    }

    fn trace_accepted(&self, invocation: &CommandInvocation<T, L>) {
        debug!(
            command_id = %invocation.command_id,
            execution_class = ?ExecutionClass::Background,
            trigger = %invocation.context.trigger,
            user_key = %invocation.context.user_key,
            active = self.active,
            pending = self.pending.len(),
            per_command_active = self.per_command_active(&invocation.command_id),
            per_user_active = self.per_user_active(&invocation.context.user_key),
            "command invocation accepted"
        );
    }

    fn refill_pending(&mut self) -> Result<(), ExecutionError> {
        let limits = self.limits();
        while self.active < limits.max_active {
            // The oldest invocation that may start now, not only the head: a
            // head held back by its user's or its command's limit must not
            // stall queued work from everyone else. Startable entries still
            // start in FIFO order.
            let Some((index, invocation)) = self
                .pending
                .iter()
                .enumerate()
                .find(|(_, invocation)| self.can_start(invocation, &limits))
            else {
                break;
            };

            // Resolve before removing the accepted pending invocation. A lookup
            // failure must leave queue/counter ownership intact for cleanup.
            let entry = self
                .registry
                .get(&invocation.command_id)
                .ok_or(ExecutionError::UnknownCommandId(invocation.command_id))?;
            if entry.execution_policy() != ExecutionClass::Background {
                return Err(ExecutionError::InlineCommandAdmitted(invocation.command_id));
            }
            let command = entry.command().clone();
            #[expect(
                clippy::expect_used,
                reason = "find() returned this index above and nothing touched the queue since"
            )]
            let invocation = self
                .pending
                .remove(index)
                .expect("index found by the capacity scan");
            self.start(command, invocation, true)?;
        }
        Ok(())
    }

    fn start(
        &mut self,
        command: Arc<dyn Command<T, L>>,
        invocation: CommandInvocation<T, L>,
        was_pending: bool,
    ) -> Result<(), ExecutionError> {
        let command_id = invocation.command_id;
        let user_key = invocation.context.user_key.clone();
        if was_pending {
            self.decrement_pending(&command_id, &user_key);
        }
        self.increment_active(&command_id, &user_key);
        debug!(
            command_id = %command_id,
            execution_class = ?ExecutionClass::Background,
            trigger = %invocation.context.trigger,
            user_key = %user_key,
            active = self.active,
            pending = self.pending.len(),
            per_command_active = self.per_command_active(&command_id),
            per_user_active = self.per_user_active(&user_key),
            "command invocation started"
        );
        if let Err(error) = self.task_group.spawn_command(command, invocation) {
            self.decrement_active(&command_id, &user_key);
            return Err(error.into());
        }
        Ok(())
    }

    fn finish(&mut self, completion: TaskCompletion) -> Result<(), ExecutionError> {
        let TaskCompletion {
            command_id,
            user_key,
            result,
        } = completion;
        self.decrement_active(&command_id, &user_key);

        match result {
            TaskResult::Succeeded => {
                debug!(
                    command_id = %command_id,
                    user_key = %user_key,
                    active = self.active,
                    pending = self.pending.len(),
                    "command invocation completed"
                );
            }
            TaskResult::Failed(error) => {
                crate::log_handled!(
                    error,
                    error,
                    command_id = %command_id,
                    user_key = %user_key,
                    active = self.active,
                    pending = self.pending.len(),
                    "command invocation failed"
                );
            }
            TaskResult::Cancelled => {
                debug!(
                    command_id = %command_id,
                    user_key = %user_key,
                    active = self.active,
                    pending = self.pending.len(),
                    "command invocation cancelled"
                );
            }
        }
        Ok(())
    }

    fn discard_pending(&mut self) {
        while let Some(invocation) = self.pending.pop_front() {
            self.decrement_pending(&invocation.command_id, &invocation.context.user_key);
        }
    }

    fn can_start(
        &self,
        invocation: &CommandInvocation<T, L>,
        limits: &CommandExecutionSettings,
    ) -> bool {
        self.active < limits.max_active
            && self.per_user_active(&invocation.context.user_key) < limits.max_active_per_user
            && self.per_command_active(&invocation.command_id) < limits.max_active_per_command
    }

    fn per_user_active(&self, key: &UserKey) -> usize {
        self.users.get(key).map_or(0, |counts| counts.active)
    }

    fn per_user_pending(&self, key: &UserKey) -> usize {
        self.users.get(key).map_or(0, |counts| counts.pending)
    }

    fn per_command_active(&self, id: &CommandId) -> usize {
        self.active_per_command.get(id).copied().unwrap_or(0)
    }

    fn per_command_pending(&self, id: &CommandId) -> usize {
        self.pending
            .iter()
            .filter(|invocation| invocation.command_id == *id)
            .count()
    }

    fn increment_active(&mut self, id: &CommandId, key: &UserKey) {
        self.active += 1;
        *self.active_per_command.entry(*id).or_default() += 1;
        self.users.entry(key.clone()).or_default().active += 1;
    }

    #[expect(
        clippy::expect_used,
        clippy::panic,
        reason = "counters are only released for invocations previously counted; underflow is a scheduler bug"
    )]
    fn decrement_active(&mut self, id: &CommandId, key: &UserKey) {
        self.active = self
            .active
            .checked_sub(1)
            .expect("global active command counter released below zero");
        let remove_command = if let Some(count) = self.active_per_command.get_mut(id) {
            *count = count
                .checked_sub(1)
                .expect("active command counter released below zero");
            *count == 0
        } else {
            panic!("active command counter is missing")
        };
        if remove_command {
            self.active_per_command.remove(id);
        }
        let remove_user = if let Some(counts) = self.users.get_mut(key) {
            counts.active = counts
                .active
                .checked_sub(1)
                .expect("per-user active command counter released below zero");
            counts.active == 0 && counts.pending == 0
        } else {
            panic!("per-user active command counter is missing")
        };
        if remove_user {
            self.users.remove(key);
        }
    }

    fn increment_pending(&mut self, id: &CommandId, key: &UserKey) {
        self.users.entry(key.clone()).or_default().pending += 1;
        debug!(
            command_id = %id,
            execution_class = ?ExecutionClass::Background,
            user_key = %key,
            active = self.active,
            pending = self.pending.len() + 1,
            per_command_active = self.per_command_active(id),
            per_user_active = self.per_user_active(key),
            "command invocation queued"
        );
    }

    #[expect(
        clippy::expect_used,
        clippy::panic,
        reason = "pending counters are only released for invocations previously queued; underflow is a scheduler bug"
    )]
    fn decrement_pending(&mut self, _id: &CommandId, key: &UserKey) {
        let remove_user = if let Some(counts) = self.users.get_mut(key) {
            counts.pending = counts
                .pending
                .checked_sub(1)
                .expect("per-user pending command counter released below zero");
            counts.active == 0 && counts.pending == 0
        } else {
            panic!("per-user pending command counter is missing")
        };
        if remove_user {
            self.users.remove(key);
        }
    }

    fn record_identity(&mut self, context: &CommandContext<T, L>) {
        let id = context.privmsg.sender.id.trim();
        if id.is_empty() {
            return;
        }
        let login = normalize_username(context.privmsg.sender.login.trim());
        if login.is_empty() {
            return;
        }
        if let Some((_, previous)) = self
            .recent_login_ids
            .iter()
            .find(|(known_login, _)| known_login == &login)
        {
            if previous != id {
                warn!(
                    login,
                    previous_user_id = previous,
                    user_id = id,
                    "Twitch login observed with multiple user IDs; using the ID as the stable key"
                );
            }
            return;
        }
        if self.recent_login_ids.len() == MAX_TRACKED_LOGIN_IDS {
            self.recent_login_ids.pop_front();
        }
        self.recent_login_ids.push_back((login, id.to_owned()));
    }
}

#[derive(Clone)]
pub struct CommandTaskGroup {
    inner: Arc<CommandTaskGroupInner>,
}

struct CommandTaskGroupInner {
    tasks: Mutex<CommandTasks>,
}

struct CommandTasks {
    active: JoinSet<TaskCompletion>,
    blocking: JoinSet<()>,
    children: JoinSet<()>,
    closed: bool,
    /// Waker of the pending [`CommandTaskGroup::join_next_event`]. A `JoinSet`
    /// only wakes its poller for tasks it held when polled, so a spawn into a
    /// set that was empty, or a close, has to wake the poller itself.
    waker: Option<Waker>,
}

impl CommandTasks {
    fn wake(&mut self) {
        if let Some(waker) = self.waker.take() {
            waker.wake();
        }
    }
}

enum TaskGroupEvent {
    Command(Option<Result<TaskCompletion, JoinError>>),
    Blocking(Result<(), JoinError>),
    Child(Result<(), JoinError>),
    Closed,
}

impl Default for CommandTaskGroup {
    fn default() -> Self {
        Self {
            inner: Arc::new(CommandTaskGroupInner {
                tasks: Mutex::new(CommandTasks {
                    active: JoinSet::new(),
                    blocking: JoinSet::new(),
                    children: JoinSet::new(),
                    closed: false,
                    waker: None,
                }),
            }),
        }
    }
}

impl std::fmt::Debug for CommandTaskGroup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CommandTaskGroup")
            .field("active", &self.active_len())
            .field("blocking", &self.blocking_len())
            .field("children", &self.child_len())
            .field("closed", &self.is_closed())
            .finish()
    }
}

impl CommandTaskGroup {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn spawn_command<T, L>(
        &self,
        command: Arc<dyn Command<T, L>>,
        invocation: CommandInvocation<T, L>,
    ) -> std::result::Result<(), TaskGroupError>
    where
        T: Transport + Send + Sync + 'static,
        L: LoginCredentials + Send + Sync + 'static,
    {
        let CommandInvocation {
            command_id,
            context,
            span,
            reminder_completion,
        } = invocation;
        let user_key = context.user_key.clone();
        let task = async move {
            let _reminder_completion = reminder_completion;
            // `execute` consumes the context; keep what the fallback reply needs.
            let privmsg = context.privmsg.clone();
            let sender = context.sender.clone();
            let settings = context.settings.clone();
            let cancellation = context.cancellation.clone();
            // The one start check: a completion during the drain may still
            // start a queued command.
            let executed = match cancellation.check() {
                Ok(()) => command.execute(context).await,
                Err(cancelled) => Err(cancelled.into()),
            };
            let result = match executed {
                Ok(()) => TaskResult::Succeeded,
                Err(error) if error.downcast_ref::<CommandCancelled>().is_some() => {
                    TaskResult::Cancelled
                }
                Err(error) => {
                    // Replied from the command task so a slow send never
                    // stalls the manager; `finish` logs the error.
                    reply_command_failure(&sender, &privmsg, &settings, &cancellation).await;
                    TaskResult::Failed(error)
                }
            };
            TaskCompletion {
                command_id,
                user_key,
                result,
            }
        }
        .instrument(span);
        let task = CURRENT_COMMAND_TASK_GROUP.scope(self.clone(), task);
        let mut tasks = self.inner.tasks.lock();
        if tasks.closed {
            return Err(TaskGroupError::Closed);
        }
        tasks.active.spawn(task);
        tasks.wake();
        Ok(())
    }

    /// Register blocking work with this group and return its result receiver.
    /// Dropping or aborting the command parent does not detach the blocking
    /// handle: `join_all` / `abort_and_join` still own and join it.
    pub(crate) fn spawn_blocking<F, R>(
        &self,
        task: F,
    ) -> std::result::Result<oneshot::Receiver<R>, TaskGroupError>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        let (sender, receiver) = oneshot::channel();
        let mut tasks = self.inner.tasks.lock();
        if tasks.closed {
            return Err(TaskGroupError::Closed);
        }
        // The blocking child is the command's work, so it stays in its span.
        let span = Span::current();
        tasks.blocking.spawn_blocking(move || {
            span.in_scope(|| sender.send(task()).ok());
        });
        tasks.wake();
        Ok(receiver)
    }

    /// Register an asynchronous application-owned child of a command.
    pub(crate) fn spawn_child<F, R>(
        &self,
        task: F,
    ) -> std::result::Result<oneshot::Receiver<R>, TaskGroupError>
    where
        F: std::future::Future<Output = R> + Send + 'static,
        R: Send + 'static,
    {
        let (sender, receiver) = oneshot::channel();
        let mut tasks = self.inner.tasks.lock();
        if tasks.closed {
            return Err(TaskGroupError::Closed);
        }
        tasks.children.spawn(
            async move {
                sender.send(task.await).ok();
            }
            .in_current_span(),
        );
        tasks.wake();
        Ok(receiver)
    }

    pub(crate) fn current() -> Option<Self> {
        CURRENT_COMMAND_TASK_GROUP.try_with(Clone::clone).ok()
    }

    #[cfg(test)]
    pub(crate) fn scope<F>(&self, future: F) -> impl std::future::Future<Output = F::Output>
    where
        F: std::future::Future,
    {
        CURRENT_COMMAND_TASK_GROUP.scope(self.clone(), future)
    }

    /// Permanently close admission to command and application-owned child work.
    pub fn close(&self) {
        let mut tasks = self.inner.tasks.lock();
        if !tasks.closed {
            tasks.closed = true;
            tasks.wake();
        }
    }

    pub fn is_closed(&self) -> bool {
        self.inner.tasks.lock().closed
    }

    pub fn is_empty(&self) -> bool {
        let tasks = self.inner.tasks.lock();
        tasks.active.is_empty() && tasks.blocking.is_empty() && tasks.children.is_empty()
    }

    pub fn active_len(&self) -> usize {
        self.inner.tasks.lock().active.len()
    }

    pub fn blocking_len(&self) -> usize {
        self.inner.tasks.lock().blocking.len()
    }

    pub fn child_len(&self) -> usize {
        self.inner.tasks.lock().children.len()
    }

    async fn join_next_event(&self) -> TaskGroupEvent {
        std::future::poll_fn(|cx| {
            let mut tasks = self.inner.tasks.lock();
            // An empty set answers `Ready(None)` without registering the
            // waker; `CommandTasks::wake` on spawn covers that set.
            if let Poll::Ready(Some(result)) = tasks.active.poll_join_next(cx) {
                return Poll::Ready(TaskGroupEvent::Command(Some(result)));
            }
            if let Poll::Ready(Some(result)) = tasks.blocking.poll_join_next(cx) {
                return Poll::Ready(TaskGroupEvent::Blocking(result));
            }
            if let Poll::Ready(Some(result)) = tasks.children.poll_join_next(cx) {
                return Poll::Ready(TaskGroupEvent::Child(result));
            }
            if tasks.closed
                && tasks.active.is_empty()
                && tasks.blocking.is_empty()
                && tasks.children.is_empty()
            {
                return Poll::Ready(TaskGroupEvent::Closed);
            }
            tasks.waker = Some(cx.waker().clone());
            Poll::Pending
        })
        .await
    }

    /// Close admission, then wait for every command and application-owned child.
    pub async fn join_all(&self) -> std::result::Result<(), TaskGroupError> {
        let (mut active, mut blocking, mut children) = self.close_and_take();
        Self::join_active(&mut active, false).await?;
        Self::join_blocking(&mut blocking).await?;
        Self::join_children(&mut children, false).await
    }

    /// Close admission, abort dynamic command/application children where
    /// cancellation is possible, then join every task and blocking child. Tokio
    /// cannot abort an already-running blocking closure, so this may wait for it.
    pub async fn abort_and_join(&self) -> std::result::Result<(), TaskGroupError> {
        let (mut active, mut blocking, mut children) = self.close_and_take();
        active.abort_all();
        children.abort_all();
        Self::join_active(&mut active, true).await?;
        Self::join_blocking(&mut blocking).await?;
        Self::join_children(&mut children, true).await
    }

    fn close_and_take(&self) -> (JoinSet<TaskCompletion>, JoinSet<()>, JoinSet<()>) {
        let mut tasks = self.inner.tasks.lock();
        tasks.closed = true;
        let sets = (
            std::mem::take(&mut tasks.active),
            std::mem::take(&mut tasks.blocking),
            std::mem::take(&mut tasks.children),
        );
        tasks.wake();
        drop(tasks);
        sets
    }

    async fn join_active(
        active: &mut JoinSet<TaskCompletion>,
        cancellation_expected: bool,
    ) -> std::result::Result<(), TaskGroupError> {
        while let Some(result) = active.join_next().await {
            match result {
                Ok(_) => {}
                Err(error) if error.is_panic() => {
                    return Err(TaskGroupError::CommandPanicked);
                }
                Err(error) if cancellation_expected && error.is_cancelled() => {}
                Err(_) => return Err(TaskGroupError::CleanupFailed),
            }
        }
        Ok(())
    }

    async fn join_blocking(blocking: &mut JoinSet<()>) -> std::result::Result<(), TaskGroupError> {
        while let Some(result) = blocking.join_next().await {
            if let Err(error) = result {
                return if error.is_panic() {
                    Err(TaskGroupError::BlockingChildPanicked)
                } else {
                    Err(TaskGroupError::CleanupFailed)
                };
            }
        }
        Ok(())
    }

    async fn join_children(
        children: &mut JoinSet<()>,
        cancellation_expected: bool,
    ) -> std::result::Result<(), TaskGroupError> {
        while let Some(result) = children.join_next().await {
            if let Err(error) = result {
                if error.is_panic() {
                    return Err(TaskGroupError::ApplicationChildPanicked);
                }
                if !(cancellation_expected && error.is_cancelled()) {
                    return Err(TaskGroupError::CleanupFailed);
                }
            }
        }
        Ok(())
    }
}

tokio::task_local! {
    static CURRENT_COMMAND_TASK_GROUP: CommandTaskGroup;
}

/// Failure while spawning into or explicitly joining the command task group.
#[derive(Clone, Copy, Debug, Error, Eq, PartialEq)]
pub enum TaskGroupError {
    #[error("the command task group is closed")]
    Closed,
    #[error("command task group cleanup failed")]
    CleanupFailed,
    #[error("a command task panicked")]
    CommandPanicked,
    #[error("an application-owned blocking command child panicked")]
    BlockingChildPanicked,
    #[error("an application-owned command child panicked")]
    ApplicationChildPanicked,
}

/// Manager invariant or teardown failure.
#[derive(Clone, Copy, Debug, Error, Eq, PartialEq)]
pub enum ExecutionError {
    #[error("admission channel closed while command execution was running")]
    AdmissionClosedWhileRunning,
    #[error("unknown command ID `{0}`")]
    UnknownCommandId(CommandId),
    #[error("inline command `{0}` was admitted to the background manager")]
    InlineCommandAdmitted(CommandId),
    #[error("a command task panicked")]
    CommandPanicked,
    #[error("an application-owned blocking command child panicked")]
    BlockingChildPanicked,
    #[error("an application-owned command child panicked")]
    ApplicationChildPanicked,
    #[error("a command task was aborted while execution was running")]
    CommandAborted,
    #[error("the command task group was closed while the manager was running")]
    TaskGroupClosed,
    #[error("the command task group cleanup failed")]
    TaskGroupCleanupFailed,
    #[error("command task group failure: {0}")]
    TaskGroup(TaskGroupError),
}

impl From<TaskGroupError> for ExecutionError {
    fn from(error: TaskGroupError) -> Self {
        match error {
            TaskGroupError::Closed => Self::TaskGroupClosed,
            TaskGroupError::CleanupFailed => Self::TaskGroupCleanupFailed,
            TaskGroupError::CommandPanicked => Self::CommandPanicked,
            TaskGroupError::BlockingChildPanicked => Self::BlockingChildPanicked,
            TaskGroupError::ApplicationChildPanicked => Self::ApplicationChildPanicked,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::convert::TryFrom;
    use std::fmt;
    use std::io;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::task::{Context as TaskContext, Poll};

    use async_trait::async_trait;
    use either::Either;
    use futures_util::{sink::Sink, stream::Pending};
    use tokio::sync::{Mutex as AsyncMutex, Notify, Semaphore, mpsc};
    use tokio::time::{Duration, timeout};
    use twitch_irc::login::StaticLoginCredentials;
    use twitch_irc::message::{AsRawIRC, IRCMessage, IRCParseError, PrivmsgMessage};
    use twitch_irc::transport::Transport;
    use twitch_irc::{ClientConfig, TwitchIRCClient};

    use super::*;
    use crate::commands::{Command, CommandRegistry, ExecutionClass};

    type TestTransport = CaptureTransport;
    type TestLogin = StaticLoginCredentials;
    type TestChat = ChatSender<TestTransport, TestLogin>;

    struct CaptureOutput {
        id: u64,
        sender: mpsc::UnboundedSender<String>,
        flush_gate: Option<Arc<Semaphore>>,
    }

    #[derive(Debug)]
    struct CaptureTransport {
        output: mpsc::UnboundedSender<String>,
        flush_gate: Option<Arc<Semaphore>>,
    }

    #[derive(Debug)]
    struct CaptureConnectError;

    impl fmt::Display for CaptureConnectError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("capture transport connection error")
        }
    }

    impl std::error::Error for CaptureConnectError {}

    struct CaptureSink {
        output: mpsc::UnboundedSender<String>,
        flush_gate: Option<Arc<Semaphore>>,
    }

    impl Sink<IRCMessage> for CaptureSink {
        type Error = io::Error;

        fn poll_ready(
            self: Pin<&mut Self>,
            _: &mut TaskContext<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        #[expect(
            clippy::map_err_ignore,
            reason = "SendError only returns the unsent item; the cause is the closed receiver"
        )]
        fn start_send(self: Pin<&mut Self>, item: IRCMessage) -> Result<(), Self::Error> {
            self.output
                .send(item.as_raw_irc())
                .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "capture receiver closed"))
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _: &mut TaskContext<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            if self
                .flush_gate
                .as_ref()
                .is_some_and(|gate| gate.available_permits() == 0)
            {
                return Poll::Pending;
            }
            Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: Pin<&mut Self>,
            _: &mut TaskContext<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    #[async_trait]
    impl Transport for CaptureTransport {
        type ConnectError = CaptureConnectError;
        type IncomingError = io::Error;
        type OutgoingError = io::Error;
        type Incoming = Pending<Result<IRCMessage, Either<io::Error, IRCParseError>>>;
        type Outgoing = CaptureSink;

        async fn new() -> Result<Self, Self::ConnectError> {
            let capture = CAPTURE_OUTPUTS
                .lock()
                .pop_front()
                .ok_or(CaptureConnectError)?;
            Ok(Self {
                output: capture.sender,
                flush_gate: capture.flush_gate,
            })
        }

        fn split(self) -> (Self::Incoming, Self::Outgoing) {
            (
                futures_util::stream::pending(),
                CaptureSink {
                    output: self.output,
                    flush_gate: self.flush_gate,
                },
            )
        }
    }

    // `Transport::new` has no arguments. Keep one capture sender queued per
    // test and hold TEST_LOCK until the client has consumed it; this makes
    // parallel unit tests independent without sharing an IRC connection.
    static CAPTURE_OUTPUTS: Mutex<VecDeque<CaptureOutput>> = Mutex::new(VecDeque::new());
    static NEXT_CAPTURE_ID: AtomicU64 = AtomicU64::new(1);
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    struct TestSender {
        id: u64,
        sender: Arc<TestChat>,
        _output: mpsc::UnboundedReceiver<String>,
        _lock: parking_lot::MutexGuard<'static, ()>,
    }

    fn test_sender() -> TestSender {
        test_sender_with_flush_gate(None)
    }

    fn test_sender_with_flush_gate(flush_gate: Option<Arc<Semaphore>>) -> TestSender {
        let lock = TEST_LOCK.lock();
        let (output_tx, output) = mpsc::unbounded_channel();
        let id = NEXT_CAPTURE_ID.fetch_add(1, Ordering::Relaxed);
        CAPTURE_OUTPUTS.lock().push_back(CaptureOutput {
            id,
            sender: output_tx,
            flush_gate,
        });
        let config = ClientConfig::new_simple(StaticLoginCredentials::new(
            "bot".to_owned(),
            Some("token".to_owned()),
        ));
        let (incoming, client) = TwitchIRCClient::<TestTransport, TestLogin>::new(config);
        drop(incoming);
        TestSender {
            id,
            sender: ChatSender::new(Arc::new(client), None),
            _output: output,
            _lock: lock,
        }
    }

    impl Drop for TestSender {
        fn drop(&mut self) {
            CAPTURE_OUTPUTS
                .lock()
                .retain(|capture| capture.id != self.id);
        }
    }

    impl TestSender {
        async fn next_output(&mut self) -> String {
            timeout(Duration::from_secs(1), self._output.recv())
                .await
                .expect("timed out waiting for captured IRC output")
                .expect("captured IRC output sender closed")
        }

        /// Body of the next captured PRIVMSG, without the duplicate-bypass
        /// prefix.
        async fn next_reply(&mut self) -> String {
            loop {
                let line = self.next_output().await;
                if line.contains(" PRIVMSG #test :") {
                    let body = line.rsplit_once(" :").expect("PRIVMSG body").1;
                    return body.trim_prefix(". ").to_owned();
                }
            }
        }
    }

    fn privmsg(login: &str, id: &str) -> PrivmsgMessage {
        let raw = format!(
            "@badge-info=;badges=;color=;display-name={login};emotes=;flags=;id=msg-1;mod=0;room-id=1;subscriber=0;tmi-sent-ts=1700000000000;user-id={id};user-type= :{login}!{login}@{login}.tmi.twitch.tv PRIVMSG #test :hello"
        );
        PrivmsgMessage::try_from(IRCMessage::parse(&raw).unwrap()).unwrap()
    }

    struct TestCommand {
        id: &'static str,
        name: &'static str,
        policy: ExecutionClass,
        started: Arc<AsyncMutex<Vec<String>>>,
        started_notify: Arc<Notify>,
        gate: Option<Arc<Semaphore>>,
        fail: bool,
        panic: bool,
        observe_cancellation: bool,
    }

    impl TestCommand {
        fn background(
            id: &'static str,
            name: &'static str,
            started: Arc<AsyncMutex<Vec<String>>>,
            started_notify: Arc<Notify>,
            gate: Option<Arc<Semaphore>>,
        ) -> Arc<dyn Command<TestTransport, TestLogin>> {
            Arc::new(Self {
                id,
                name,
                policy: ExecutionClass::Background,
                started,
                started_notify,
                gate,
                fail: false,
                panic: false,
                observe_cancellation: false,
            })
        }

        fn failing(
            id: &'static str,
            name: &'static str,
            started: Arc<AsyncMutex<Vec<String>>>,
            started_notify: Arc<Notify>,
        ) -> Arc<dyn Command<TestTransport, TestLogin>> {
            Arc::new(Self {
                id,
                name,
                policy: ExecutionClass::Background,
                started,
                started_notify,
                gate: None,
                fail: true,
                panic: false,
                observe_cancellation: false,
            })
        }

        fn panicking(
            id: &'static str,
            name: &'static str,
            started: Arc<AsyncMutex<Vec<String>>>,
            started_notify: Arc<Notify>,
        ) -> Arc<dyn Command<TestTransport, TestLogin>> {
            Arc::new(Self {
                id,
                name,
                policy: ExecutionClass::Background,
                started,
                started_notify,
                gate: None,
                fail: false,
                panic: true,
                observe_cancellation: false,
            })
        }

        fn cancelling(
            id: &'static str,
            name: &'static str,
            started: Arc<AsyncMutex<Vec<String>>>,
            started_notify: Arc<Notify>,
        ) -> Arc<dyn Command<TestTransport, TestLogin>> {
            Arc::new(Self {
                id,
                name,
                policy: ExecutionClass::Background,
                started,
                started_notify,
                gate: None,
                fail: false,
                panic: false,
                observe_cancellation: true,
            })
        }
    }

    #[async_trait]
    impl Command<TestTransport, TestLogin> for TestCommand {
        fn id(&self) -> &'static str {
            self.id
        }

        fn name(&self) -> &str {
            self.name
        }

        fn execution_policy(&self) -> ExecutionClass {
            self.policy
        }

        fn description(&self) -> &str {
            "test"
        }

        fn usage(&self) -> &str {
            "test"
        }

        async fn execute(&self, ctx: CommandContext<TestTransport, TestLogin>) -> Result<()> {
            self.started.lock().await.push(ctx.trigger.clone());
            self.started_notify.notify_one();
            if let Some(gate) = &self.gate {
                gate.acquire().await.expect("gate remains open").forget();
            }
            if self.panic {
                panic!("intentional command panic");
            }
            if self.observe_cancellation {
                ctx.cancellation.check()?;
                ctx.sender
                    .reply(&ctx.privmsg, "cancelled command must not reply")
                    .await;
            }
            if self.fail {
                return Err(eyre::eyre!("intentional command error"));
            }
            Ok(())
        }
    }

    fn registry(
        commands: Vec<Arc<dyn Command<TestTransport, TestLogin>>>,
    ) -> Arc<CommandRegistry<TestTransport, TestLogin>> {
        let catch_all: Arc<dyn Command<TestTransport, TestLogin>> = Arc::new(TestCommand {
            id: "ping_trigger",
            name: "!<ping>",
            policy: ExecutionClass::Inline,
            started: Arc::new(AsyncMutex::new(Vec::new())),
            started_notify: Arc::new(Notify::new()),
            gate: None,
            fail: false,
            panic: false,
            observe_cancellation: false,
        });
        Arc::new(
            CommandRegistry::from_commands(commands.into_iter().chain(std::iter::once(catch_all)))
                .unwrap(),
        )
    }

    struct BlockingPanicCommand;

    #[async_trait]
    impl Command<TestTransport, TestLogin> for BlockingPanicCommand {
        fn id(&self) -> &'static str {
            "ai"
        }

        fn name(&self) -> &'static str {
            "!ai"
        }

        fn execution_policy(&self) -> ExecutionClass {
            ExecutionClass::Background
        }

        fn description(&self) -> &str {
            "test"
        }

        fn usage(&self) -> &str {
            "test"
        }

        async fn execute(&self, _ctx: CommandContext<TestTransport, TestLogin>) -> Result<()> {
            let group = CommandTaskGroup::current().expect("command task group");
            group
                .spawn_blocking(|| panic!("intentional blocking panic"))
                .unwrap();
            Ok(())
        }
    }

    fn invocation(
        sender: Arc<TestChat>,
        id: &'static str,
        user: &str,
        trigger: &str,
    ) -> CommandInvocation<TestTransport, TestLogin> {
        let mut settings = crate::settings::Settings::compiled_defaults();
        settings.reply_emotes.limit.clear();
        settings.reply_emotes.failure.clear();
        CommandInvocation::new(
            CommandId::new(id).unwrap(),
            privmsg(user, &format!("id-{user}")),
            sender,
            crate::settings::SettingsHandle::from_settings(settings),
            trigger.to_owned(),
            vec![trigger.to_owned()],
            CommandCancellation::new(),
            Span::none(),
        )
        .unwrap()
    }

    fn make_manager(
        registry: Arc<CommandRegistry<TestTransport, TestLogin>>,
        limits: CommandExecutionSettings,
    ) -> (
        CommandAdmissionSender<TestTransport, TestLogin>,
        CommandExecutionManager<TestTransport, TestLogin>,
    ) {
        make_manager_with_settings(registry, limits_handle(limits))
    }

    fn make_manager_with_settings(
        registry: Arc<CommandRegistry<TestTransport, TestLogin>>,
        settings: SettingsHandle,
    ) -> (
        CommandAdmissionSender<TestTransport, TestLogin>,
        CommandExecutionManager<TestTransport, TestLogin>,
    ) {
        let (sender, receiver) = command_admission_channel_with_capacity(8);
        (
            sender,
            CommandExecutionManager::new(receiver, registry, settings),
        )
    }

    fn settings_with(limits: CommandExecutionSettings) -> crate::settings::Settings {
        let mut settings = crate::settings::Settings::compiled_defaults();
        settings.commands.execution = limits;
        settings
    }

    /// Ad-hoc handle whose snapshot carries `limits`; nothing notifies it.
    fn limits_handle(limits: CommandExecutionSettings) -> SettingsHandle {
        SettingsHandle::from_settings(settings_with(limits))
    }

    /// Swap the live limits the way a dashboard commit does, without
    /// notifying subscribers.
    fn set_limits(handle: &SettingsHandle, limits: CommandExecutionSettings) {
        let mut settings = (*handle.load()).clone();
        settings.commands.execution = limits;
        handle.store(Arc::new(settings));
    }

    async fn wait_started(notify: &Notify) {
        timeout(Duration::from_secs(1), notify.notified())
            .await
            .expect("command did not start");
    }

    async fn next_command_completion(group: &CommandTaskGroup) -> TaskCompletion {
        match group.join_next_event().await {
            TaskGroupEvent::Command(Some(Ok(completion))) => completion,
            TaskGroupEvent::Command(Some(Err(error))) => panic!("command task failed: {error}"),
            TaskGroupEvent::Command(None) => panic!("command completion unexpectedly absent"),
            TaskGroupEvent::Blocking(Ok(())) => panic!("blocking child completed first"),
            TaskGroupEvent::Child(Ok(())) => panic!("application child completed first"),
            TaskGroupEvent::Blocking(Err(error)) | TaskGroupEvent::Child(Err(error)) => {
                panic!("application child failed: {error}")
            }
            TaskGroupEvent::Closed => panic!("task group closed while waiting for a command"),
        }
    }

    #[tokio::test]
    async fn user_key_prefers_twitch_id_and_normalizes_login_fallback() {
        let id_message = privmsg("Alice", "123");
        assert_eq!(
            UserKey::from_privmsg(&id_message).unwrap(),
            UserKey::TwitchId("123".to_owned())
        );

        let mut fallback = privmsg("Alice", "placeholder");
        fallback.sender.id.clear();
        fallback.sender.login = "@ALICE".to_owned();
        assert_eq!(
            UserKey::from_privmsg(&fallback).unwrap(),
            UserKey::Login("alice".to_owned())
        );

        fallback.sender.login.clear();
        assert_eq!(UserKey::from_privmsg(&fallback), Err(UserKeyError));
    }

    #[tokio::test]
    async fn full_admission_channel_is_rejected_without_blocking() {
        let mut test_sender = test_sender();
        let (sender, _receiver) =
            command_admission_channel_with_capacity::<TestTransport, TestLogin>(1);
        sender
            .sender
            .try_send(invocation(test_sender.sender.clone(), "ai", "one", "first"))
            .unwrap();
        let result = sender
            .try_admit(invocation(
                test_sender.sender.clone(),
                "ai",
                "two",
                "second",
            ))
            .await;
        assert_eq!(result, Err(CommandAdmissionError::Capacity));
        assert_eq!(test_sender.next_reply().await, msg::CAPACITY_REJECTION);
    }

    #[tokio::test]
    async fn manager_capacity_reply_is_time_bounded() {
        let flush_gate = Arc::new(Semaphore::new(0));
        let test_sender = test_sender_with_flush_gate(Some(flush_gate.clone()));
        let command_gate = Arc::new(Semaphore::new(0));
        let command = TestCommand::background(
            "ai",
            "!ai",
            Arc::new(AsyncMutex::new(Vec::new())),
            Arc::new(Notify::new()),
            Some(command_gate),
        );
        let limits = CommandExecutionSettings {
            max_active: 1,
            max_pending: 0,
            max_active_per_user: 1,
            max_pending_per_user: 0,
            max_active_per_command: 1,
            max_pending_per_command: 0,
        };
        let (_sender, mut manager) = make_manager(registry(vec![command]), limits);
        manager
            .admit(invocation(
                test_sender.sender.clone(),
                "ai",
                "one",
                "active",
            ))
            .await
            .unwrap();

        timeout(
            Duration::from_secs(1),
            manager.admit(invocation(
                test_sender.sender.clone(),
                "ai",
                "two",
                "rejected",
            )),
        )
        .await
        .expect("capacity reply blocked the manager scheduling path")
        .unwrap();

        flush_gate.add_permits(1);
        manager.task_group.abort_and_join().await.unwrap();
    }

    #[tokio::test]
    async fn per_command_pending_limit_is_independent_from_user_limit() {
        let mut test_sender = test_sender();
        let command_gate = Arc::new(Semaphore::new(0));
        let command = TestCommand::background(
            "ai",
            "!ai",
            Arc::new(AsyncMutex::new(Vec::new())),
            Arc::new(Notify::new()),
            Some(command_gate),
        );
        let limits = CommandExecutionSettings {
            max_active: 1,
            max_pending: 4,
            max_active_per_user: 3,
            max_pending_per_user: 3,
            max_active_per_command: 1,
            max_pending_per_command: 2,
        };
        let (_sender, mut manager) = make_manager(registry(vec![command]), limits);
        manager
            .admit(invocation(
                test_sender.sender.clone(),
                "ai",
                "one",
                "active",
            ))
            .await
            .unwrap();
        for user in ["two", "three", "four"] {
            manager
                .admit(invocation(test_sender.sender.clone(), "ai", user, "queued"))
                .await
                .unwrap();
        }
        assert_eq!(manager.pending.len(), 2);
        assert_eq!(test_sender.next_reply().await, msg::CAPACITY_REJECTION);
        manager.task_group.abort_and_join().await.unwrap();
    }

    #[tokio::test]
    async fn pending_queue_is_fifo_and_refills_in_order() {
        let test_sender = test_sender();
        let started = Arc::new(AsyncMutex::new(Vec::new()));
        let notify = Arc::new(Notify::new());
        let gate = Arc::new(Semaphore::new(0));
        let command = TestCommand::background(
            "ai",
            "!ai",
            started.clone(),
            notify.clone(),
            Some(gate.clone()),
        );
        let limits = CommandExecutionSettings {
            max_active: 1,
            max_pending: 2,
            max_active_per_user: 10,
            max_pending_per_user: 10,
            max_active_per_command: 10,
            max_pending_per_command: 10,
        };
        let (_sender, mut manager) = make_manager(registry(vec![command]), limits);
        manager
            .admit(invocation(test_sender.sender.clone(), "ai", "one", "one"))
            .await
            .unwrap();
        wait_started(&notify).await;
        manager
            .admit(invocation(test_sender.sender.clone(), "ai", "two", "two"))
            .await
            .unwrap();
        manager
            .admit(invocation(
                test_sender.sender.clone(),
                "ai",
                "three",
                "three",
            ))
            .await
            .unwrap();
        assert_eq!(manager.pending.len(), 2);

        for _ in 0..3 {
            gate.add_permits(1);
            let completion = next_command_completion(&manager.task_group).await;
            manager.finish(completion).unwrap();
            manager.refill_pending().unwrap();
        }
        assert_eq!(*started.lock().await, ["one", "two", "three"]);
    }

    /// A queue head held back by its user's limit must not stall a queued
    /// invocation from someone else that could start.
    #[tokio::test]
    async fn blocked_queue_head_does_not_stall_other_users() {
        let test_sender = test_sender();
        let started = Arc::new(AsyncMutex::new(Vec::new()));
        let notify = Arc::new(Notify::new());
        let ai_gate = Arc::new(Semaphore::new(0));
        let news_gate = Arc::new(Semaphore::new(0));
        let ai = TestCommand::background(
            "ai",
            "!ai",
            started.clone(),
            notify.clone(),
            Some(ai_gate.clone()),
        );
        let news = TestCommand::background(
            "news",
            "!news",
            started.clone(),
            notify.clone(),
            Some(news_gate.clone()),
        );
        let limits = CommandExecutionSettings {
            max_active: 2,
            max_pending: 10,
            max_active_per_user: 1,
            max_pending_per_user: 10,
            max_active_per_command: 10,
            max_pending_per_command: 10,
        };
        let (_sender, mut manager) = make_manager(registry(vec![ai, news]), limits);
        for (id, user, trigger) in [("ai", "alice", "a1"), ("news", "bob", "b1")] {
            manager
                .admit(invocation(test_sender.sender.clone(), id, user, trigger))
                .await
                .unwrap();
            wait_started(&notify).await;
        }
        // alice is at her limit, then the global limit is full for carol.
        for (user, trigger) in [("alice", "a2"), ("carol", "c1")] {
            manager
                .admit(invocation(test_sender.sender.clone(), "ai", user, trigger))
                .await
                .unwrap();
        }
        assert_eq!(manager.pending.len(), 2);

        // bob finishes while alice's first command still runs.
        news_gate.add_permits(1);
        let completion = next_command_completion(&manager.task_group).await;
        manager.finish(completion).unwrap();
        manager.refill_pending().unwrap();
        wait_started(&notify).await;

        assert_eq!(*started.lock().await, ["a1", "b1", "c1"]);
        assert_eq!(manager.pending.len(), 1);
        ai_gate.add_permits(10);
        manager.task_group.abort_and_join().await.unwrap();
    }

    #[tokio::test]
    async fn manager_rejects_global_pending_capacity_without_execution() {
        let test_sender = test_sender();
        let started = Arc::new(AsyncMutex::new(Vec::new()));
        let notify = Arc::new(Notify::new());
        let gate = Arc::new(Semaphore::new(0));
        let command = TestCommand::background(
            "ai",
            "!ai",
            started.clone(),
            notify.clone(),
            Some(gate.clone()),
        );
        let limits = CommandExecutionSettings {
            max_active: 1,
            max_pending: 1,
            max_active_per_user: 10,
            max_pending_per_user: 10,
            max_active_per_command: 10,
            max_pending_per_command: 10,
        };
        let (_sender, mut manager) = make_manager(registry(vec![command]), limits);
        manager
            .admit(invocation(test_sender.sender.clone(), "ai", "one", "one"))
            .await
            .unwrap();
        wait_started(&notify).await;
        manager
            .admit(invocation(test_sender.sender.clone(), "ai", "two", "two"))
            .await
            .unwrap();
        manager
            .admit(invocation(
                test_sender.sender.clone(),
                "ai",
                "three",
                "three",
            ))
            .await
            .unwrap();
        assert_eq!(manager.pending.len(), 1);
        assert_eq!(*started.lock().await, ["one"]);
        gate.add_permits(1);
        manager.task_group.abort_and_join().await.unwrap();
    }

    #[tokio::test]
    async fn per_user_and_per_command_limits_queue_then_release() {
        let test_sender = test_sender();
        let started = Arc::new(AsyncMutex::new(Vec::new()));
        let notify = Arc::new(Notify::new());
        let gate = Arc::new(Semaphore::new(0));
        let command = TestCommand::background(
            "ai",
            "!ai",
            started.clone(),
            notify.clone(),
            Some(gate.clone()),
        );
        let limits = CommandExecutionSettings {
            max_active: 4,
            max_pending: 4,
            max_active_per_user: 1,
            max_pending_per_user: 1,
            max_active_per_command: 1,
            max_pending_per_command: 1,
        };
        let (_sender, mut manager) = make_manager(registry(vec![command]), limits);
        manager
            .admit(invocation(
                test_sender.sender.clone(),
                "ai",
                "same",
                "first",
            ))
            .await
            .unwrap();
        wait_started(&notify).await;
        manager
            .admit(invocation(
                test_sender.sender.clone(),
                "ai",
                "same",
                "second",
            ))
            .await
            .unwrap();
        assert_eq!(manager.pending.len(), 1);
        assert_eq!(
            manager.per_user_active(&UserKey::TwitchId("id-same".to_owned())),
            1
        );
        assert_eq!(
            manager.per_command_active(&CommandId::new("ai").unwrap()),
            1
        );
        gate.add_permits(2);
        timeout(Duration::from_secs(1), async {
            while !manager.task_group.is_empty() {
                let completion = next_command_completion(&manager.task_group).await;
                manager.finish(completion).unwrap();
                manager.refill_pending().unwrap();
            }
        })
        .await
        .unwrap();
        assert!(manager.users.is_empty());
        assert_eq!(manager.active, 0);
    }

    /// `max_pending = 0` disables the queue: an invocation that cannot start
    /// is answered with the capacity reply at once and leaves no trace.
    #[tokio::test]
    async fn zero_pending_rejects_immediately_and_queues_nothing() {
        let mut test_sender = test_sender();
        let started = Arc::new(AsyncMutex::new(Vec::new()));
        let notify = Arc::new(Notify::new());
        let gate = Arc::new(Semaphore::new(0));
        let command = TestCommand::background(
            "ai",
            "!ai",
            started.clone(),
            notify.clone(),
            Some(gate.clone()),
        );
        let limits = CommandExecutionSettings {
            max_active: 1,
            max_pending: 0,
            max_active_per_user: 1,
            max_pending_per_user: 0,
            max_active_per_command: 1,
            max_pending_per_command: 0,
        };
        let (_sender, mut manager) = make_manager(registry(vec![command]), limits);
        manager
            .admit(invocation(
                test_sender.sender.clone(),
                "ai",
                "one",
                "active",
            ))
            .await
            .unwrap();
        wait_started(&notify).await;
        manager
            .admit(invocation(
                test_sender.sender.clone(),
                "ai",
                "two",
                "rejected",
            ))
            .await
            .unwrap();
        assert!(manager.pending.is_empty());
        let rejected_user = UserKey::TwitchId("id-two".to_owned());
        assert!(!manager.users.contains_key(&rejected_user));
        assert_eq!(test_sender.next_reply().await, msg::CAPACITY_REJECTION);

        gate.add_permits(1);
        let completion = next_command_completion(&manager.task_group).await;
        manager.finish(completion).unwrap();
        manager.refill_pending().unwrap();
        assert_eq!(manager.active, 0);
        assert_eq!(*started.lock().await, ["active"]);
    }

    /// A settings change wakes the running manager, which refills against
    /// the raised limit while the active invocation is still running.
    #[tokio::test]
    async fn raising_active_limit_starts_queued_work_without_a_completion() {
        let mut test_sender = test_sender();
        let started = Arc::new(AsyncMutex::new(Vec::new()));
        let notify = Arc::new(Notify::new());
        let gate = Arc::new(Semaphore::new(0));
        let command = TestCommand::background(
            "ai",
            "!ai",
            started.clone(),
            notify.clone(),
            Some(gate.clone()),
        );
        let limits = CommandExecutionSettings {
            max_active: 1,
            max_pending: 1,
            max_active_per_user: 1,
            max_pending_per_user: 1,
            max_active_per_command: 1,
            max_pending_per_command: 1,
        };
        let changes = Arc::new(Notify::new());
        let handle = SettingsHandle::with_changes(settings_with(limits.clone()), changes.clone());
        let (sender, manager) = make_manager_with_settings(registry(vec![command]), handle.clone());
        let cancellation = CommandCancellation::new();
        let run = tokio::spawn(manager.run(cancellation.clone()));

        sender
            .try_admit(invocation(test_sender.sender.clone(), "ai", "one", "first"))
            .await
            .unwrap();
        wait_started(&notify).await;
        sender
            .try_admit(invocation(
                test_sender.sender.clone(),
                "ai",
                "two",
                "second",
            ))
            .await
            .unwrap();
        // The full queue bounces a third invocation; its reply proves the
        // second one is queued behind the still-running first.
        sender
            .try_admit(invocation(
                test_sender.sender.clone(),
                "ai",
                "three",
                "third",
            ))
            .await
            .unwrap();
        assert_eq!(test_sender.next_reply().await, msg::CAPACITY_REJECTION);
        assert_eq!(*started.lock().await, ["first"]);

        set_limits(
            &handle,
            CommandExecutionSettings {
                max_active: 2,
                max_active_per_command: 2,
                ..limits
            },
        );
        changes.notify_waiters();
        wait_started(&notify).await;
        assert_eq!(*started.lock().await, ["first", "second"]);

        gate.add_permits(2);
        cancellation.cancel();
        drop(sender);
        timeout(Duration::from_secs(1), run)
            .await
            .expect("manager did not drain")
            .unwrap()
            .unwrap();
    }

    /// Refill reads the current snapshot, so a raised per-user limit lets
    /// that user's queued invocation start on the next refill.
    #[tokio::test]
    async fn raising_per_user_limit_starts_queued_work_on_refill() {
        let test_sender = test_sender();
        let started = Arc::new(AsyncMutex::new(Vec::new()));
        let notify = Arc::new(Notify::new());
        let gate = Arc::new(Semaphore::new(0));
        let command = TestCommand::background(
            "ai",
            "!ai",
            started.clone(),
            notify.clone(),
            Some(gate.clone()),
        );
        let limits = CommandExecutionSettings {
            max_active: 4,
            max_pending: 4,
            max_active_per_user: 1,
            max_pending_per_user: 4,
            max_active_per_command: 4,
            max_pending_per_command: 4,
        };
        let (_sender, mut manager) = make_manager(registry(vec![command]), limits.clone());
        for trigger in ["first", "second"] {
            manager
                .admit(invocation(
                    test_sender.sender.clone(),
                    "ai",
                    "same",
                    trigger,
                ))
                .await
                .unwrap();
        }
        wait_started(&notify).await;
        assert_eq!(manager.pending.len(), 1);

        set_limits(
            &manager.settings,
            CommandExecutionSettings {
                max_active_per_user: 2,
                ..limits
            },
        );
        manager.refill_pending().unwrap();
        wait_started(&notify).await;
        assert!(manager.pending.is_empty());
        assert_eq!(manager.active, 2);
        assert_eq!(*started.lock().await, ["first", "second"]);
        gate.add_permits(2);
        manager.task_group.abort_and_join().await.unwrap();
    }

    /// Lowering `max_active` below the running count cancels nothing; new
    /// work waits until the count falls below the new limit.
    #[tokio::test]
    async fn lowering_active_limit_cancels_nothing_and_gates_new_starts() {
        let test_sender = test_sender();
        let started = Arc::new(AsyncMutex::new(Vec::new()));
        let notify = Arc::new(Notify::new());
        let gate = Arc::new(Semaphore::new(0));
        let command = TestCommand::background(
            "ai",
            "!ai",
            started.clone(),
            notify.clone(),
            Some(gate.clone()),
        );
        let limits = CommandExecutionSettings {
            max_active: 2,
            max_pending: 4,
            max_active_per_user: 2,
            max_pending_per_user: 4,
            max_active_per_command: 2,
            max_pending_per_command: 4,
        };
        let (_sender, mut manager) = make_manager(registry(vec![command]), limits.clone());
        for (user, trigger) in [("one", "first"), ("two", "second")] {
            manager
                .admit(invocation(test_sender.sender.clone(), "ai", user, trigger))
                .await
                .unwrap();
            wait_started(&notify).await;
        }
        assert_eq!(manager.active, 2);

        set_limits(
            &manager.settings,
            CommandExecutionSettings {
                max_active: 1,
                max_active_per_user: 1,
                max_active_per_command: 1,
                ..limits
            },
        );
        manager.refill_pending().unwrap();
        assert_eq!(manager.active, 2, "running invocations keep running");
        assert_eq!(manager.task_group.active_len(), 2);

        manager
            .admit(invocation(
                test_sender.sender.clone(),
                "ai",
                "three",
                "third",
            ))
            .await
            .unwrap();
        assert_eq!(manager.pending.len(), 1);

        // One completion brings the count to the new limit, not below it.
        gate.add_permits(1);
        let completion = next_command_completion(&manager.task_group).await;
        manager.finish(completion).unwrap();
        manager.refill_pending().unwrap();
        assert_eq!(manager.active, 1);
        assert_eq!(manager.pending.len(), 1);
        assert_eq!(*started.lock().await, ["first", "second"]);

        gate.add_permits(1);
        let completion = next_command_completion(&manager.task_group).await;
        manager.finish(completion).unwrap();
        manager.refill_pending().unwrap();
        wait_started(&notify).await;
        assert!(manager.pending.is_empty());
        assert_eq!(*started.lock().await, ["first", "second", "third"]);

        gate.add_permits(1);
        let completion = next_command_completion(&manager.task_group).await;
        manager.finish(completion).unwrap();
        assert_eq!(manager.active, 0);
        assert!(manager.users.is_empty());
    }

    /// Lowering `max_pending` below the queue length drops nothing; new
    /// admissions are rejected until the queue drains below the new limit.
    #[tokio::test]
    async fn lowering_pending_limit_keeps_queue_and_rejects_new_admissions() {
        let mut test_sender = test_sender();
        let started = Arc::new(AsyncMutex::new(Vec::new()));
        let notify = Arc::new(Notify::new());
        let gate = Arc::new(Semaphore::new(0));
        let command = TestCommand::background(
            "ai",
            "!ai",
            started.clone(),
            notify.clone(),
            Some(gate.clone()),
        );
        let limits = CommandExecutionSettings {
            max_active: 1,
            max_pending: 3,
            max_active_per_user: 1,
            max_pending_per_user: 3,
            max_active_per_command: 1,
            max_pending_per_command: 3,
        };
        let (_sender, mut manager) = make_manager(registry(vec![command]), limits.clone());
        manager
            .admit(invocation(test_sender.sender.clone(), "ai", "one", "first"))
            .await
            .unwrap();
        wait_started(&notify).await;
        for (user, trigger) in [("two", "second"), ("three", "third"), ("four", "fourth")] {
            manager
                .admit(invocation(test_sender.sender.clone(), "ai", user, trigger))
                .await
                .unwrap();
        }
        assert_eq!(manager.pending.len(), 3);

        set_limits(
            &manager.settings,
            CommandExecutionSettings {
                max_pending: 1,
                max_pending_per_user: 1,
                max_pending_per_command: 1,
                ..limits
            },
        );
        manager.refill_pending().unwrap();
        assert_eq!(
            manager.pending.len(),
            3,
            "queued invocations keep their place"
        );

        manager
            .admit(invocation(
                test_sender.sender.clone(),
                "ai",
                "five",
                "rejected",
            ))
            .await
            .unwrap();
        assert_eq!(manager.pending.len(), 3);
        assert_eq!(test_sender.next_reply().await, msg::CAPACITY_REJECTION);

        // Drain the old queue in FIFO order.
        for _ in 0..3 {
            gate.add_permits(1);
            let completion = next_command_completion(&manager.task_group).await;
            manager.finish(completion).unwrap();
            manager.refill_pending().unwrap();
            wait_started(&notify).await;
        }
        assert!(manager.pending.is_empty());
        assert_eq!(
            *started.lock().await,
            ["first", "second", "third", "fourth"]
        );

        // Below the lowered limit again: the next admission queues.
        manager
            .admit(invocation(test_sender.sender.clone(), "ai", "six", "late"))
            .await
            .unwrap();
        assert_eq!(manager.pending.len(), 1);
        gate.add_permits(2);
        manager.task_group.abort_and_join().await.unwrap();
    }

    #[tokio::test]
    async fn identity_discrepancy_tracking_is_bounded() {
        let test_sender = test_sender();
        let (_sender, mut manager) = make_manager(
            registry(vec![TestCommand::background(
                "ai",
                "!ai",
                Arc::new(AsyncMutex::new(Vec::new())),
                Arc::new(Notify::new()),
                None,
            )]),
            CommandExecutionSettings::default(),
        );
        for index in 0..(MAX_TRACKED_LOGIN_IDS * 2) {
            let invocation = invocation(
                test_sender.sender.clone(),
                "ai",
                &format!("user-{index}"),
                "identity",
            );
            manager.record_identity(&invocation.context);
        }
        assert_eq!(manager.recent_login_ids.len(), MAX_TRACKED_LOGIN_IDS);
    }

    #[tokio::test]
    async fn duplicate_active_completion_panics_instead_of_saturating() {
        let test_sender = test_sender();
        let (_sender, mut manager) = make_manager(
            registry(vec![TestCommand::background(
                "ai",
                "!ai",
                Arc::new(AsyncMutex::new(Vec::new())),
                Arc::new(Notify::new()),
                None,
            )]),
            CommandExecutionSettings::default(),
        );
        let invocation = invocation(test_sender.sender.clone(), "ai", "user", "done");
        let command_id = invocation.command_id;
        let user_key = invocation.context.user_key.clone();
        manager.increment_active(&command_id, &user_key);
        let completion = TaskCompletion {
            command_id,
            user_key,
            result: TaskResult::Succeeded,
        };
        manager.finish(completion).unwrap();
        let duplicate = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "finish panics before returning"
            )]
            let _ = manager.finish(TaskCompletion {
                command_id: CommandId::new("ai").unwrap(),
                user_key: UserKey::TwitchId("id-user".to_owned()),
                result: TaskResult::Succeeded,
            });
        }));
        assert!(duplicate.is_err());
    }

    #[tokio::test]
    async fn mismatched_completion_identity_panics_instead_of_saturating() {
        let (_sender, mut manager) = make_manager(
            registry(vec![TestCommand::background(
                "ai",
                "!ai",
                Arc::new(AsyncMutex::new(Vec::new())),
                Arc::new(Notify::new()),
                None,
            )]),
            CommandExecutionSettings::default(),
        );
        let id = CommandId::new("ai").unwrap();
        manager.increment_active(&id, &UserKey::TwitchId("id-actual".to_owned()));
        let mismatch = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "finish panics before returning"
            )]
            let _ = manager.finish(TaskCompletion {
                command_id: id,
                user_key: UserKey::TwitchId("id-other".to_owned()),
                result: TaskResult::Succeeded,
            });
        }));
        assert!(mismatch.is_err());
    }

    #[tokio::test]
    async fn success_error_and_cancellation_release_counters() {
        for fail in [false, true] {
            let test_sender = test_sender();
            let started = Arc::new(AsyncMutex::new(Vec::new()));
            let notify = Arc::new(Notify::new());
            let command = if fail {
                TestCommand::failing("ai", "!ai", started.clone(), notify.clone())
            } else {
                TestCommand::background("ai", "!ai", started.clone(), notify.clone(), None)
            };
            let (_sender, mut manager) =
                make_manager(registry(vec![command]), CommandExecutionSettings::default());
            manager
                .admit(invocation(test_sender.sender.clone(), "ai", "user", "done"))
                .await
                .unwrap();
            timeout(Duration::from_secs(1), async {
                let completion = next_command_completion(&manager.task_group).await;
                manager.finish(completion).unwrap();
            })
            .await
            .unwrap();
            assert_eq!(manager.active, 0);
            assert!(manager.users.is_empty());
        }

        let mut test_sender = test_sender();
        let started = Arc::new(AsyncMutex::new(Vec::new()));
        let notify = Arc::new(Notify::new());
        let command = TestCommand::cancelling("ai", "!ai", started, notify);
        let (_sender, mut manager) =
            make_manager(registry(vec![command]), CommandExecutionSettings::default());
        let invocation = invocation(test_sender.sender.clone(), "ai", "user", "cancelled");
        invocation.context.cancellation.cancel();
        manager.admit(invocation).await.unwrap();
        let completion = next_command_completion(&manager.task_group).await;
        manager.finish(completion).unwrap();
        assert_eq!(manager.active, 0);
        assert!(manager.users.is_empty());
        assert!(
            test_sender._output.try_recv().is_err(),
            "cancelled command crossed its reply boundary"
        );
    }

    #[tokio::test]
    async fn shutdown_discard_releases_pending_counters() {
        let test_sender = test_sender();
        let started = Arc::new(AsyncMutex::new(Vec::new()));
        let notify = Arc::new(Notify::new());
        let gate = Arc::new(Semaphore::new(0));
        let command =
            TestCommand::background("ai", "!ai", started, notify.clone(), Some(gate.clone()));
        let limits = CommandExecutionSettings {
            max_active: 1,
            max_pending: 1,
            max_active_per_user: 10,
            max_pending_per_user: 10,
            max_active_per_command: 10,
            max_pending_per_command: 10,
        };
        let (_sender, mut manager) = make_manager(registry(vec![command]), limits);
        manager
            .admit(invocation(
                test_sender.sender.clone(),
                "ai",
                "one",
                "active",
            ))
            .await
            .unwrap();
        wait_started(&notify).await;
        manager
            .admit(invocation(
                test_sender.sender.clone(),
                "ai",
                "two",
                "discard",
            ))
            .await
            .unwrap();
        assert_eq!(manager.pending.len(), 1);
        manager.discard_pending();
        assert!(manager.pending.is_empty());

        gate.add_permits(1);
        let completion = next_command_completion(&manager.task_group).await;
        manager.finish(completion).unwrap();
        assert!(manager.users.is_empty());
        assert_eq!(manager.active, 0);
    }

    #[tokio::test]
    async fn manager_result_distinguishes_running_close_and_graceful_drain() {
        let _sender_bundle = test_sender();
        let command = TestCommand::background(
            "ai",
            "!ai",
            Arc::new(AsyncMutex::new(Vec::new())),
            Arc::new(Notify::new()),
            None,
        );
        let (sender, manager) =
            make_manager(registry(vec![command]), CommandExecutionSettings::default());
        let cancellation = CommandCancellation::new();
        let task = tokio::spawn(manager.run(cancellation.clone()));
        drop(sender);
        let error = task.await.unwrap().unwrap_err();
        assert!(matches!(
            error.downcast_ref::<ExecutionError>(),
            Some(ExecutionError::AdmissionClosedWhileRunning)
        ));
        drop(_sender_bundle);

        let _sender_bundle = test_sender();
        let command = TestCommand::background(
            "ai",
            "!ai",
            Arc::new(AsyncMutex::new(Vec::new())),
            Arc::new(Notify::new()),
            None,
        );
        let (sender, manager) =
            make_manager(registry(vec![command]), CommandExecutionSettings::default());
        let cancellation = CommandCancellation::new();
        cancellation.cancel();
        drop(_sender_bundle);
        let task = tokio::spawn(manager.run(cancellation));
        drop(sender);
        task.await.unwrap().unwrap();
    }

    /// Graceful shutdown joins an in-flight command instead of only
    /// cancelling it: the manager returns only after the command finished.
    #[tokio::test]
    async fn graceful_drain_joins_an_in_flight_command() {
        let test_sender = test_sender();
        let gate = Arc::new(Semaphore::new(0));
        let started = Arc::new(AsyncMutex::new(Vec::new()));
        let started_notify = Arc::new(Notify::new());
        let command = TestCommand::background(
            "ai",
            "!ai",
            started.clone(),
            started_notify.clone(),
            Some(gate.clone()),
        );
        let (sender, manager) =
            make_manager(registry(vec![command]), CommandExecutionSettings::default());
        let group = manager.task_group();
        sender
            .sender
            .try_send(invocation(test_sender.sender.clone(), "ai", "user", "!ai"))
            .unwrap();
        let cancellation = CommandCancellation::new();
        let mut task = tokio::spawn(manager.run(cancellation.clone()));
        started_notify.notified().await;

        cancellation.cancel();
        drop(sender);
        assert!(
            timeout(Duration::from_millis(200), &mut task)
                .await
                .is_err(),
            "drain must wait for the in-flight command"
        );

        gate.add_permits(1);
        timeout(Duration::from_secs(5), task)
            .await
            .expect("drain finishes once the command does")
            .unwrap()
            .unwrap();
        assert!(group.is_empty());
    }

    struct BlockingWaitCommand {
        release: parking_lot::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        finished: Arc<std::sync::atomic::AtomicBool>,
        spawned: Arc<Notify>,
    }

    #[async_trait]
    impl Command<TestTransport, TestLogin> for BlockingWaitCommand {
        fn id(&self) -> &'static str {
            "ai"
        }

        fn name(&self) -> &'static str {
            "!ai"
        }

        fn execution_policy(&self) -> ExecutionClass {
            ExecutionClass::Background
        }

        fn description(&self) -> &str {
            "test"
        }

        fn usage(&self) -> &str {
            "test"
        }

        /// Returns at once, leaving its blocking child running; the receiver
        /// is dropped, so only the group still owns the child.
        async fn execute(&self, _ctx: CommandContext<TestTransport, TestLogin>) -> Result<()> {
            let release = self.release.lock().take().expect("executed once");
            let finished = self.finished.clone();
            let group = CommandTaskGroup::current().expect("command task group");
            drop(
                group
                    .spawn_blocking(move || {
                        release.recv().ok();
                        finished.store(true, std::sync::atomic::Ordering::SeqCst);
                    })
                    .unwrap(),
            );
            self.spawned.notify_one();
            Ok(())
        }
    }

    /// A blocking child outliving its command is still joined by the graceful
    /// drain: the manager does not return while it runs.
    #[tokio::test]
    async fn graceful_drain_joins_a_blocking_child_that_outlives_its_command() {
        let test_sender = test_sender();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let spawned = Arc::new(Notify::new());
        let command = Arc::new(BlockingWaitCommand {
            release: parking_lot::Mutex::new(Some(release_rx)),
            finished: finished.clone(),
            spawned: spawned.clone(),
        });
        let (sender, manager) =
            make_manager(registry(vec![command]), CommandExecutionSettings::default());
        sender
            .sender
            .try_send(invocation(test_sender.sender.clone(), "ai", "user", "!ai"))
            .unwrap();
        let cancellation = CommandCancellation::new();
        let mut task = tokio::spawn(manager.run(cancellation.clone()));
        spawned.notified().await;

        cancellation.cancel();
        drop(sender);
        assert!(
            timeout(Duration::from_millis(200), &mut task)
                .await
                .is_err(),
            "drain must wait for the blocking child"
        );

        release_tx.send(()).unwrap();
        timeout(Duration::from_secs(5), task)
            .await
            .expect("drain finishes once the blocking child does")
            .unwrap()
            .unwrap();
        assert!(finished.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn invariant_failure_uses_single_cleanup_path() {
        let test_sender = test_sender();
        let command_gate = Arc::new(Semaphore::new(0));
        let command = TestCommand::background(
            "ai",
            "!ai",
            Arc::new(AsyncMutex::new(Vec::new())),
            Arc::new(Notify::new()),
            Some(command_gate),
        );
        let (sender, manager) =
            make_manager(registry(vec![command]), CommandExecutionSettings::default());
        let group = manager.task_group();
        sender
            .sender
            .try_send(invocation(
                test_sender.sender.clone(),
                "ai",
                "active-user",
                "active",
            ))
            .unwrap();
        sender
            .sender
            .try_send(invocation(
                test_sender.sender.clone(),
                "missing",
                "bad-user",
                "unknown",
            ))
            .unwrap();
        drop(sender);

        let error = manager.run(CommandCancellation::new()).await.unwrap_err();
        assert!(matches!(
            error.downcast_ref::<ExecutionError>(),
            Some(ExecutionError::UnknownCommandId(_))
        ));
        assert!(group.is_closed());
        assert!(group.is_empty());
    }

    #[tokio::test]
    async fn manager_escalates_blocking_panic_while_running() {
        let test_sender = test_sender();
        let (sender, manager) = make_manager(
            registry(vec![Arc::new(BlockingPanicCommand)]),
            CommandExecutionSettings::default(),
        );
        sender
            .sender
            .try_send(invocation(
                test_sender.sender.clone(),
                "ai",
                "user",
                "blocking-panic",
            ))
            .unwrap();

        let error = manager.run(CommandCancellation::new()).await.unwrap_err();
        assert!(
            error
                .downcast_ref::<ExecutionError>()
                .is_some_and(|error| *error == ExecutionError::BlockingChildPanicked),
            "unexpected error: {error:?}"
        );
    }

    #[tokio::test]
    async fn manager_escalates_a_panicking_command() {
        let sender_bundle = test_sender();
        let command = TestCommand::panicking(
            "ai",
            "!ai",
            Arc::new(AsyncMutex::new(Vec::new())),
            Arc::new(Notify::new()),
        );
        let (sender, manager) =
            make_manager(registry(vec![command]), CommandExecutionSettings::default());
        sender
            .sender
            .try_send(invocation(
                sender_bundle.sender.clone(),
                "ai",
                "user",
                "panic",
            ))
            .unwrap();
        drop(sender);
        let cancellation = CommandCancellation::new();
        cancellation.cancel();
        let error = manager.run(cancellation).await.unwrap_err();
        assert!(matches!(
            error.downcast_ref::<ExecutionError>(),
            Some(ExecutionError::CommandPanicked)
        ));
    }

    #[tokio::test]
    async fn completed_blocking_child_is_reaped_without_an_empty_event_hot_loop() {
        let group = CommandTaskGroup::new();
        let receiver = group.spawn_blocking(|| 7_u8).unwrap();
        assert_eq!(receiver.await.unwrap(), 7);
        assert_eq!(group.blocking_len(), 1);
        assert!(matches!(
            timeout(Duration::from_secs(1), group.join_next_event())
                .await
                .expect("manager completion event timed out"),
            TaskGroupEvent::Blocking(Ok(()))
        ));
        assert_eq!(group.blocking_len(), 0);
        assert!(group.is_empty());
    }

    #[tokio::test]
    async fn abort_and_join_closes_group_and_rejects_new_work() {
        let test_sender = test_sender();
        let group = CommandTaskGroup::new();
        group.abort_and_join().await.unwrap();
        assert!(group.is_closed());
        assert_eq!(
            group.spawn_blocking(|| 1_u8).unwrap_err(),
            TaskGroupError::Closed
        );
        assert_eq!(
            group.spawn_child(async { 1_u8 }).unwrap_err(),
            TaskGroupError::Closed
        );

        let command = TestCommand::background(
            "ai",
            "!ai",
            Arc::new(AsyncMutex::new(Vec::new())),
            Arc::new(Notify::new()),
            None,
        );
        assert_eq!(
            group.spawn_command(
                command,
                invocation(test_sender.sender.clone(), "ai", "user", "late"),
            ),
            Err(TaskGroupError::Closed)
        );
    }

    #[tokio::test]
    async fn task_group_distinguishes_blocking_and_application_child_panics() {
        let blocking = CommandTaskGroup::new();
        let receiver = blocking
            .spawn_blocking(|| panic!("intentional blocking panic"))
            .unwrap();
        assert!(receiver.await.is_err());
        assert!(matches!(
            timeout(Duration::from_secs(1), blocking.join_next_event())
                .await
                .unwrap(),
            TaskGroupEvent::Blocking(Err(ref error)) if error.is_panic()
        ));
        blocking.join_all().await.unwrap();
        assert_ne!(
            ExecutionError::from(TaskGroupError::BlockingChildPanicked),
            ExecutionError::from(TaskGroupError::ApplicationChildPanicked)
        );

        let child = CommandTaskGroup::new();
        let receiver = child
            .spawn_child(async { panic!("intentional child panic") })
            .unwrap();
        assert!(receiver.await.is_err());
        assert!(matches!(
            timeout(Duration::from_secs(1), child.join_next_event())
                .await
                .unwrap(),
            TaskGroupEvent::Child(Err(ref error)) if error.is_panic()
        ));
        child.join_all().await.unwrap();
        assert_eq!(
            ExecutionError::from(TaskGroupError::ApplicationChildPanicked),
            ExecutionError::ApplicationChildPanicked
        );
    }

    #[tokio::test]
    async fn task_group_joins_blocking_children_and_aborts_commands() {
        let group = CommandTaskGroup::new();
        let receiver = group.spawn_blocking(|| 7_u8).unwrap();
        assert_eq!(receiver.await.unwrap(), 7);
        group.join_all().await.unwrap();
        assert!(group.is_empty());

        let started = Arc::new(AsyncMutex::new(Vec::new()));
        let notify = Arc::new(Notify::new());
        let gate = Arc::new(Semaphore::new(0));
        let test_sender = test_sender();
        let command = TestCommand::background("ai", "!ai", started, notify.clone(), Some(gate));
        let group = CommandTaskGroup::new();
        group
            .spawn_command(
                command,
                invocation(test_sender.sender.clone(), "ai", "user", "blocked"),
            )
            .unwrap();
        wait_started(&notify).await;
        // An aborted child is the expected outcome, not a cleanup failure.
        drop(group.spawn_child(std::future::pending::<()>()).unwrap());
        group.abort_and_join().await.unwrap();
        assert!(group.is_empty());

        // A command that panicked is reported by the join, not swallowed.
        let command = TestCommand::panicking(
            "ai",
            "!ai",
            Arc::new(AsyncMutex::new(Vec::new())),
            Arc::new(Notify::new()),
        );
        let group = CommandTaskGroup::new();
        group
            .spawn_command(
                command,
                invocation(test_sender.sender.clone(), "ai", "user", "panic"),
            )
            .unwrap();
        assert_eq!(group.join_all().await, Err(TaskGroupError::CommandPanicked));
    }
}
