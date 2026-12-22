//! Admin commands for transiently suspending other bot commands.
//!
//! `!suspend <command> [duration]` silences another command for the given
//! duration (defaults to `suspend.default_duration_secs` in settings).
//! `!unsuspend <command>` lifts an active suspension.
//!
//! Both commands are gated to broadcaster/moderator badges or user ids listed
//! in `twitch.hidden_admins`. The commands `suspend`, `unsuspend`, and `p`
//! cannot be suspended (enforced in [`SuspendCommand`]).
//!
//! ## Suspension key contract
//!
//! `SuspendCommand` normalizes the user-supplied command name via
//! [`super::normalize_command_name`] (strip leading `!`s, lowercase), resolves
//! aliases to the command's name through the command catalog, and stores that string in the [`SuspensionManager`]. The
//! dispatcher looks up suspensions by [`super::Command::suspend_key`], which
//! must produce the same string. The default implementation normalizes the
//! dispatched trigger word, which matches what users type for single-trigger
//! commands. Commands with multiple triggers (e.g. `AiCommand` matches both
//! `!ai` and `@grok`) override `suspend_key` to expose a single canonical key
//! — looking up by raw trigger word would miss the alias.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use eyre::Result;
use twitch_irc::{login::LoginCredentials, transport::Transport};

use super::{
    Command, CommandContext, ExecutionClass, Permission, is_admin, normalize_command_name,
    reply_emotes::{ReplyEmoteCategory, error_reply},
};
use crate::ai::commands_tool::CatalogCell;
use crate::cooldown::format_cooldown_remaining;
use crate::settings::SettingsHandle;
use crate::suspend::{SuspensionManager, parse_duration};

/// User-facing wording for this module.
pub mod msg {
    use std::fmt::Display;

    use crate::suspend::ParseDurationError;

    pub use crate::commands::msg::ADMIN_DENIED;

    pub const SUSPEND_USAGE: &str = "Nutze: !suspend <command> [dauer]";
    pub const UNSUSPEND_USAGE: &str = "Nutze: !unsuspend <command>";
    pub const EXEMPT: &str = "Das kann nicht gesperrt werden";

    /// Map a [`ParseDurationError`] to a user-facing German message.
    pub fn duration_error(err: &ParseDurationError) -> &'static str {
        match err {
            ParseDurationError::Empty => "Dauer fehlt. Nutze z.B. 30s, 10m, 2h, 1d",
            ParseDurationError::InvalidNumber => "Ungültige Zahl. Nutze z.B. 30s, 10m, 2h, 1d",
            ParseDurationError::UnknownUnit => "Unbekannte Einheit. Erlaubt: s, m, h, d",
            ParseDurationError::Zero => "Dauer muss größer als 0 sein",
            ParseDurationError::TooLong => "Dauer zu lang (max 7 Tage)",
        }
    }

    pub fn suspended(cmd: impl Display, duration: impl Display) -> String {
        format!("!{cmd} gesperrt für {duration}")
    }
    pub fn unsuspended(cmd: impl Display) -> String {
        format!("!{cmd} entsperrt Okayge")
    }
    pub fn not_suspended(cmd: impl Display) -> String {
        format!("!{cmd} war nicht gesperrt")
    }
}

/// Command names that must never be suspendable. Kept lowercase; the key
/// passed from user input is normalized the same way before comparison.
const EXEMPT_COMMANDS: &[&str] = &["suspend", "unsuspend", "p"];

/// The key the dispatcher checks: the command's own name when `raw` is one of
/// its triggers or aliases, else (a ping, say) the normalized word itself.
fn suspension_key(catalog: &CatalogCell, raw: &str) -> String {
    let word = normalize_command_name(raw);
    match catalog.get().and_then(|catalog| catalog.lookup(&word)) {
        Some(command) => normalize_command_name(&command.name),
        None => word,
    }
}

pub struct SuspendCommand {
    manager: Arc<SuspensionManager>,
    settings: SettingsHandle,
    catalog: CatalogCell,
}

impl SuspendCommand {
    pub fn new(
        manager: Arc<SuspensionManager>,
        settings: SettingsHandle,
        catalog: CatalogCell,
    ) -> Self {
        Self {
            manager,
            settings,
            catalog,
        }
    }
}

#[async_trait]
impl<T, L> Command<T, L> for SuspendCommand
where
    T: Transport,
    L: LoginCredentials,
{
    fn id(&self) -> &'static str {
        "suspend"
    }

    fn name(&self) -> &str {
        "!suspend"
    }

    fn aliases(&self) -> &[&'static str] {
        &["!sus"]
    }

    fn description(&self) -> &str {
        "Command zeitweise stummschalten"
    }

    fn usage(&self) -> &str {
        "!suspend <command> [dauer]"
    }

    fn permission(&self) -> Permission {
        Permission::Moderator
    }

    fn execution_policy(&self) -> ExecutionClass {
        ExecutionClass::Inline
    }

    async fn execute(&self, ctx: CommandContext<T, L>) -> Result<()> {
        let s = self.settings.load();
        let is_admin_user = is_admin(&ctx.privmsg, &s.twitch.hidden_admins);
        let default_duration_secs = s.suspend.default_duration_secs;
        drop(s);

        if !is_admin_user {
            ctx.sender
                .reply(
                    &ctx.privmsg,
                    error_reply(
                        &self.settings,
                        ReplyEmoteCategory::Denied,
                        msg::ADMIN_DENIED,
                    ),
                )
                .await;
            return Ok(());
        }

        let raw_cmd = match ctx.args.first() {
            Some(c) => c.as_str(),
            None => {
                ctx.sender
                    .reply(
                        &ctx.privmsg,
                        error_reply(
                            &self.settings,
                            ReplyEmoteCategory::Invalid,
                            msg::SUSPEND_USAGE,
                        ),
                    )
                    .await;
                return Ok(());
            }
        };

        let cmd = suspension_key(&self.catalog, raw_cmd);

        if EXEMPT_COMMANDS.contains(&cmd.as_str()) {
            ctx.sender
                .reply(
                    &ctx.privmsg,
                    error_reply(&self.settings, ReplyEmoteCategory::Denied, msg::EXEMPT),
                )
                .await;
            return Ok(());
        }

        let duration = match ctx.args.get(1) {
            None => Duration::from_secs(default_duration_secs),
            Some(s) => match parse_duration(s.as_str()) {
                Ok(d) => d,
                Err(err) => {
                    ctx.sender
                        .reply(
                            &ctx.privmsg,
                            error_reply(
                                &self.settings,
                                ReplyEmoteCategory::Invalid,
                                msg::duration_error(&err),
                            ),
                        )
                        .await;
                    return Ok(());
                }
            },
        };

        self.manager.suspend(&cmd, duration).await;

        ctx.sender
            .reply(
                &ctx.privmsg,
                msg::suspended(&cmd, format_cooldown_remaining(duration)),
            )
            .await;

        Ok(())
    }
}

pub struct UnsuspendCommand {
    manager: Arc<SuspensionManager>,
    settings: SettingsHandle,
    catalog: CatalogCell,
}

impl UnsuspendCommand {
    pub fn new(
        manager: Arc<SuspensionManager>,
        settings: SettingsHandle,
        catalog: CatalogCell,
    ) -> Self {
        Self {
            manager,
            settings,
            catalog,
        }
    }
}

#[async_trait]
impl<T, L> Command<T, L> for UnsuspendCommand
where
    T: Transport,
    L: LoginCredentials,
{
    fn id(&self) -> &'static str {
        "unsuspend"
    }

    fn name(&self) -> &str {
        "!unsuspend"
    }

    fn aliases(&self) -> &[&'static str] {
        &["!unsus"]
    }

    fn description(&self) -> &str {
        "Stummschaltung eines Commands aufheben"
    }

    fn usage(&self) -> &str {
        "!unsuspend <command>"
    }

    fn permission(&self) -> Permission {
        Permission::Moderator
    }

    fn execution_policy(&self) -> ExecutionClass {
        ExecutionClass::Inline
    }

    async fn execute(&self, ctx: CommandContext<T, L>) -> Result<()> {
        let s = self.settings.load();
        if !is_admin(&ctx.privmsg, &s.twitch.hidden_admins) {
            ctx.sender
                .reply(
                    &ctx.privmsg,
                    error_reply(
                        &self.settings,
                        ReplyEmoteCategory::Denied,
                        msg::ADMIN_DENIED,
                    ),
                )
                .await;
            return Ok(());
        }
        drop(s);

        let raw_cmd = match ctx.args.first() {
            Some(c) => c.as_str(),
            None => {
                ctx.sender
                    .reply(
                        &ctx.privmsg,
                        error_reply(
                            &self.settings,
                            ReplyEmoteCategory::Invalid,
                            msg::UNSUSPEND_USAGE,
                        ),
                    )
                    .await;
                return Ok(());
            }
        };

        let cmd = suspension_key(&self.catalog, raw_cmd);

        let reply = if self.manager.unsuspend(&cmd).await {
            msg::unsuspended(&cmd)
        } else {
            error_reply(
                &self.settings,
                ReplyEmoteCategory::Invalid,
                msg::not_suspended(&cmd),
            )
        };

        ctx.sender.reply(&ctx.privmsg, reply).await;

        Ok(())
    }
}
