//! Runs a chat command for the viewer Aurora is talking to (ADR-0026).
//!
//! The run keeps the viewer's identity, so limits and ownership are theirs,
//! but it skips their cooldowns ([`CommandContext::try_acquire_cooldown`]) and
//! never has their admin rights ([`CommandContext::is_admin`]). Replies
//! are captured for the model; lines a command posts to the channel, such as a
//! ping's mentions, still reach chat. The command runs inside the `!ai` task,
//! so it shares that task's [`CommandTaskGroup`](super::CommandTaskGroup) and
//! takes no slot of its own in the execution manager.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use tracing::{Instrument as _, info_span};
use twitch_irc::{login::LoginCredentials, message::PrivmsgMessage, transport::Transport};

use super::{
    CommandCancellation, CommandCancelled, CommandContext, CommandRegistry, Permission, UserKey,
};
use crate::settings::SettingsHandle;
use crate::suspend::SuspensionManager;
use crate::twitch::{ChatSender, chat_sender::CapturedOutput};

/// Twitch's limit for one chat message: a delegated line can carry nothing the
/// viewer could not have typed.
pub const MAX_LINE_CHARS: usize = 500;

/// `!track` runs in one Turn, whichever tool asks for them.
/// Each can cost an Aviationstack request, and the free plan has 100 a month.
pub const MAX_TRACKS_PER_TURN: usize = 3;

/// How long to wait for an answer another task still owes, e.g. the flight
/// tracker's to `!track`. A later answer goes to chat.
const OUTPUT_WAIT: Duration = Duration::from_secs(30);

/// Shared cell filled by `spawn_handlers` once the registry exists; the `!ai`
/// command is itself in the registry, so it cannot hold the delegate directly.
pub type DelegateCell = Arc<OnceLock<Arc<dyn CommandDelegate>>>;

/// Why a delegated line ran no command, or ran one that failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DelegateError {
    /// Empty, too long, or not a single chat line.
    InvalidLine,
    /// No enabled command has this trigger.
    UnknownCommand,
    /// `!ai` and `@grok`: a Turn never starts another one.
    AiCommand,
    ModeratorOnly,
    Suspended,
    /// [`MAX_TRACKS_PER_TURN`] is used up.
    TrackLimit,
    /// The command returned an error, already logged.
    Failed,
    Cancelled,
}

/// What a delegated command did.
#[derive(Debug)]
pub struct DelegatedRun {
    pub outputs: Vec<CapturedOutput>,
    /// [`OUTPUT_WAIT`] passed; the rest of the answer goes to chat.
    pub still_running: bool,
}

/// Generic-erased view of the registry for the Turn.
#[async_trait]
pub trait CommandDelegate: Send + Sync {
    async fn run(
        &self,
        viewer: &PrivmsgMessage,
        user_key: &UserKey,
        line: &str,
        tracks: &AtomicUsize,
        cancellation: &CommandCancellation,
    ) -> Result<DelegatedRun, DelegateError>;
}

/// The delegate bound to the message that started the Turn.
pub struct ViewerCommands {
    delegate: Arc<dyn CommandDelegate>,
    privmsg: PrivmsgMessage,
    user_key: UserKey,
    /// `!track` runs of this Turn so far.
    tracks: AtomicUsize,
}

impl ViewerCommands {
    pub fn new<T, L>(delegate: Arc<dyn CommandDelegate>, ctx: &CommandContext<T, L>) -> Self
    where
        T: Transport,
        L: LoginCredentials,
    {
        Self {
            delegate,
            privmsg: ctx.privmsg.clone(),
            user_key: ctx.user_key.clone(),
            tracks: AtomicUsize::new(0),
        }
    }

    pub async fn run(
        &self,
        line: &str,
        cancellation: &CommandCancellation,
    ) -> Result<DelegatedRun, DelegateError> {
        self.delegate
            .run(
                &self.privmsg,
                &self.user_key,
                line,
                &self.tracks,
                cancellation,
            )
            .await
    }
}

/// The production [`CommandDelegate`] over the dispatcher's registry.
pub struct RegistryDelegate<T, L>
where
    T: Transport,
    L: LoginCredentials,
{
    pub registry: Arc<CommandRegistry<T, L>>,
    pub sender: Arc<ChatSender<T, L>>,
    pub settings: SettingsHandle,
    pub suspension: Arc<SuspensionManager>,
}

#[async_trait]
impl<T, L> CommandDelegate for RegistryDelegate<T, L>
where
    T: Transport + Send + Sync + 'static,
    L: LoginCredentials + Send + Sync + 'static,
{
    async fn run(
        &self,
        viewer: &PrivmsgMessage,
        user_key: &UserKey,
        line: &str,
        tracks: &AtomicUsize,
        cancellation: &CommandCancellation,
    ) -> Result<DelegatedRun, DelegateError> {
        let line = line.trim();
        if line.chars().any(char::is_control) || line.chars().count() > MAX_LINE_CHARS {
            return Err(DelegateError::InvalidLine);
        }
        let line = if line.starts_with(['!', '@']) {
            line.to_owned()
        } else {
            format!("!{line}")
        };
        let mut words = line.split_whitespace().map(str::to_owned);
        let trigger = words
            .next()
            .filter(|word| word != "!")
            .ok_or(DelegateError::InvalidLine)?;
        let args: Vec<String> = words.collect();

        let (command_id, entry) = self
            .registry
            .find_enabled(&trigger)
            .ok_or(DelegateError::UnknownCommand)?;
        let command = entry.command();
        if command_id.as_str() == "ai" {
            return Err(DelegateError::AiCommand);
        }
        if command.permission() == Permission::Moderator {
            return Err(DelegateError::ModeratorOnly);
        }
        if self
            .suspension
            .is_suspended(&command.suspend_key(&trigger))
            .await
            .is_some()
        {
            return Err(DelegateError::Suspended);
        }
        if command_id.as_str() == "track"
            && tracks.fetch_add(1, Ordering::Relaxed) >= MAX_TRACKS_PER_TURN
        {
            return Err(DelegateError::TrackLimit);
        }

        let mut privmsg = viewer.clone();
        // `is_admin` already refuses a delegated run; without badges a check
        // that forgets to use it fails too.
        privmsg.badges.clear();
        // Some commands parse the raw line instead of `args`.
        privmsg.message_text = line;

        let span = info_span!(
            "command",
            bot.command.name = command_id.as_str(),
            twitch.user.login = %viewer.sender.login,
        );
        let (sender, mut captured) = self.sender.capturing();
        let context = CommandContext {
            privmsg,
            sender,
            settings: self.settings.clone(),
            trigger,
            args,
            cancellation: cancellation.clone(),
            user_key: user_key.clone(),
            delegated: true,
        };

        async {
            if cancellation.is_cancelled() {
                return Err(DelegateError::Cancelled);
            }
            if let Err(e) = command.execute(context).await {
                if e.downcast_ref::<CommandCancelled>().is_some() {
                    return Err(DelegateError::Cancelled);
                }
                crate::log_handled!(
                    error,
                    e,
                    user = %viewer.sender.login,
                    command = command_id.as_str(),
                    "Error handling delegated command"
                );
                return Err(DelegateError::Failed);
            }

            let mut outputs = Vec::new();
            let finished = tokio::select! {
                biased;
                () = cancellation.cancelled() => return Err(DelegateError::Cancelled),
                drained = tokio::time::timeout(OUTPUT_WAIT, async {
                    while let Some(output) = captured.recv().await {
                        outputs.push(output);
                    }
                }) => drained.is_ok(),
            };
            if !finished {
                // From here on replies go to chat; keep what already arrived.
                captured.close();
                while let Some(output) = captured.recv().await {
                    outputs.push(output);
                }
            }
            Ok(DelegatedRun {
                outputs,
                still_running: !finished,
            })
        }
        .instrument(span)
        .await
    }
}
