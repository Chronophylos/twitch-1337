use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use eyre::Result;
use tracing::debug;
use twitch_irc::{login::LoginCredentials, transport::Transport};

use crate::cooldown::PerUserCooldown;
use crate::ping::{PingError, PingHandle};
use crate::settings::{Settings, SettingsHandle};
use crate::twitch::helix_users::UserLookup;

use super::{
    Command, CommandContext, ExecutionClass, is_admin, normalize_username,
    reply_emotes::{ReplyEmoteCategory, cooldown_reply, error_reply},
};

/// User-facing wording for this module.
pub mod msg {
    use std::fmt::Display;

    pub use crate::commands::msg::ADMIN_DENIED;

    pub const EMPTY_NAME: &str = "Gib einen Namen für den Ping an";
    pub const INVALID_NAME: &str = "Erlaubt im Ping-Namen sind a–z, 0–9, - und _";
    pub const CONTROL_CHARS: &str =
        "Die Vorlage darf keine Steuerzeichen wie Zeilenumbrüche enthalten";
    pub const INVALID_MEMBER: &str = "Mitglieder müssen gültige Twitch-Namen sein (a-z, 0-9, _)";
    pub const PERSIST_FAILED: &str = "Die Änderung am Ping konnte nicht gespeichert werden";
    pub const LOOKUP_FAILED: &str = "Ich konnte den Twitch-Namen nicht prüfen";
    pub const NO_PINGS: &str = "Du bist in keiner Ping-Gruppe";
    pub const SELF_OP_DONE: &str = "Mitgliedschaft geändert";
    pub const ALREADY_JOINED: &str = "Du bist schon in dieser Ping-Gruppe";
    pub const NOT_JOINED: &str = "Du bist nicht in dieser Ping-Gruppe";
    pub const USAGE_CREATE: &str = "Nutze !p create <name> <vorlage>";
    pub const USAGE_DELETE: &str = "Nutze !p delete <name>";
    pub const USAGE_EDIT: &str = "Nutze !p edit <name> <vorlage>";
    pub const USAGE: &str =
        "Nutze !p join <name>, !p leave <name> oder !p list. Weitere Optionen mit !help p";

    pub fn not_found(name: impl Display) -> String {
        format!("Ping \"{name}\" gibt es nicht")
    }
    pub fn unknown_user(user: impl Display) -> String {
        format!("Twitch-Namen {user} nicht gefunden")
    }
    pub fn already_exists(name: impl Display) -> String {
        format!("Ping \"{name}\" gibt es schon")
    }
    pub fn reserved_command(name: impl Display) -> String {
        format!("Der Name \"{name}\" ist für einen Befehl reserviert")
    }
    pub fn already_member(user: impl Display, ping: impl Display) -> String {
        format!("{user} ist schon in \"{ping}\"")
    }
    pub fn not_member(user: impl Display, ping: impl Display) -> String {
        format!("{user} ist nicht in \"{ping}\"")
    }
    pub fn created(name: impl Display) -> String {
        format!("Ping \"{name}\" erstellt")
    }
    pub fn deleted(name: impl Display) -> String {
        format!("Ping \"{name}\" gelöscht")
    }
    pub fn updated(name: impl Display) -> String {
        format!("Ping \"{name}\" aktualisiert")
    }
    pub fn member_added(user: impl Display, name: impl Display) -> String {
        format!("{user} zu \"{name}\" hinzugefügt")
    }
    pub fn member_removed(user: impl Display, name: impl Display) -> String {
        format!("{user} aus \"{name}\" entfernt")
    }
    /// Usage for `add`/`remove`.
    pub fn usage_member(subcommand: impl Display) -> String {
        format!("Nutze !p {subcommand} <name> <user>")
    }
    /// Usage for `join`/`leave`.
    pub fn usage_self(subcommand: impl Display) -> String {
        format!("Nutze !p {subcommand} <name>")
    }
}

fn membership_cooldown_duration(s: &Settings) -> Duration {
    Duration::from_secs(s.cooldowns.ping_membership)
}

/// Chat wording for a ping failure. `Persist` details are logged, never shown.
fn chat_error(settings: &SettingsHandle, e: &PingError) -> String {
    let (category, text) = match e {
        PingError::NotFound { name } => (ReplyEmoteCategory::Invalid, msg::not_found(name)),
        PingError::AlreadyExists { name } => {
            (ReplyEmoteCategory::Invalid, msg::already_exists(name))
        }
        PingError::ReservedCommand { name } => {
            (ReplyEmoteCategory::Invalid, msg::reserved_command(name))
        }
        PingError::EmptyName => (ReplyEmoteCategory::Invalid, msg::EMPTY_NAME.to_string()),
        PingError::InvalidName => (ReplyEmoteCategory::Invalid, msg::INVALID_NAME.to_string()),
        PingError::ControlChars => (ReplyEmoteCategory::Invalid, msg::CONTROL_CHARS.to_string()),
        PingError::InvalidMember { .. } => {
            (ReplyEmoteCategory::Invalid, msg::INVALID_MEMBER.to_string())
        }
        PingError::AlreadyMember { ping, user } => {
            (ReplyEmoteCategory::Invalid, msg::already_member(user, ping))
        }
        PingError::NotMember { ping, user } => {
            (ReplyEmoteCategory::Invalid, msg::not_member(user, ping))
        }
        PingError::Persist(_) => {
            crate::log_handled!(error, e, "Failed to persist ping change");
            (ReplyEmoteCategory::Failure, msg::PERSIST_FAILED.to_string())
        }
    };
    error_reply(settings, category, text)
}

pub struct PingAdminCommand {
    ping: PingHandle,
    settings: SettingsHandle,
    /// Resolves the login a Mod types for `add`/`remove` (ADR-0021).
    users: Arc<dyn UserLookup>,
    /// Throttles `!p join` / `!p leave`: each toggle rewrites pings.ron.
    membership_cooldown: PerUserCooldown,
}

impl PingAdminCommand {
    pub fn new(ping: PingHandle, settings: SettingsHandle, users: Arc<dyn UserLookup>) -> Self {
        let membership_cooldown =
            PerUserCooldown::live(settings.clone(), membership_cooldown_duration);
        Self {
            ping,
            settings,
            users,
            membership_cooldown,
        }
    }
}

#[async_trait]
impl<T, L> Command<T, L> for PingAdminCommand
where
    T: Transport,
    L: LoginCredentials,
{
    fn id(&self) -> &'static str {
        "ping_admin"
    }

    fn name(&self) -> &str {
        "!p"
    }

    fn description(&self) -> &str {
        "Tritt einer Ping-Gruppe bei, verlasse sie oder zeige deine Gruppen an"
    }

    fn usage(&self) -> &str {
        "!p join <name> | !p leave <name> | !p list · Nur Mods: !p create <name> <vorlage> | !p edit <name> <vorlage> | !p delete <name> | !p add <name> <user> | !p remove <name> <user>"
    }

    fn execution_policy(&self) -> ExecutionClass {
        ExecutionClass::Inline
    }

    async fn execute(&self, ctx: CommandContext<T, L>) -> Result<()> {
        let subcommand = ctx.args.first().map(String::as_str).unwrap_or("");
        let mod_only = matches!(subcommand, "create" | "delete" | "edit" | "add" | "remove");
        if mod_only && !is_admin(&ctx.privmsg, &self.settings.load().twitch.hidden_admins) {
            let denied = error_reply(
                &self.settings,
                ReplyEmoteCategory::Denied,
                msg::ADMIN_DENIED,
            );
            ctx.sender.reply(&ctx.privmsg, denied).await;
            return Ok(());
        }
        let args = &ctx.args;
        match subcommand {
            "create" => match (args.get(1), args.get(2..).filter(|rest| !rest.is_empty())) {
                (Some(name), Some(template)) => {
                    let result = self
                        .ping
                        .create_ping(
                            name.clone(),
                            template.join(" "),
                            ctx.privmsg.sender.id.clone(),
                            ctx.privmsg.sender.login.clone(),
                        )
                        .await;
                    self.reply_result(&ctx, result, msg::created(name)).await;
                }
                _ => self.usage(&ctx, msg::USAGE_CREATE).await,
            },
            "delete" => match args.get(1) {
                Some(name) => {
                    let result = self.ping.delete_ping(name.clone()).await;
                    self.reply_result(&ctx, result, msg::deleted(name)).await;
                }
                None => self.usage(&ctx, msg::USAGE_DELETE).await,
            },
            "edit" => match (args.get(1), args.get(2..).filter(|rest| !rest.is_empty())) {
                (Some(name), Some(template)) => {
                    let result = self
                        .ping
                        .edit_template(name.clone(), template.join(" "))
                        .await;
                    self.reply_result(&ctx, result, msg::updated(name)).await;
                }
                _ => self.usage(&ctx, msg::USAGE_EDIT).await,
            },
            "add" | "remove" => match (args.get(1), args.get(2)) {
                (Some(name), Some(user)) => {
                    let user = normalize_username(user);
                    let user_id = match self.users.user_id_by_login(&user).await {
                        Ok(user_id) => user_id,
                        Err(error) => {
                            crate::log_handled!(warn, error, "Failed to resolve ping member login");
                            let reply = error_reply(
                                &self.settings,
                                ReplyEmoteCategory::Failure,
                                msg::LOOKUP_FAILED,
                            );
                            ctx.sender.reply(&ctx.privmsg, reply).await;
                            return Ok(());
                        }
                    };
                    if subcommand == "add" {
                        let Some(user_id) = user_id else {
                            self.usage(&ctx, msg::unknown_user(&user)).await;
                            return Ok(());
                        };
                        let result = self.ping.add_member(name.clone(), user_id, user.clone());
                        self.reply_result(&ctx, result.await, msg::member_added(&user, name))
                            .await;
                    } else {
                        // An unknown login falls back to the stored snapshot,
                        // so a Mod can still drop a renamed-away member.
                        let result = self.ping.remove_member(name.clone(), user_id, user.clone());
                        let result = result.await.map(drop);
                        self.reply_result(&ctx, result, msg::member_removed(&user, name))
                            .await;
                    }
                }
                _ => self.usage(&ctx, msg::usage_member(subcommand)).await,
            },
            "join" | "leave" => match args.get(1) {
                Some(name) => self.handle_self_op(&ctx, name, subcommand == "join").await,
                None => self.usage(&ctx, msg::usage_self(subcommand)).await,
            },
            "list" => {
                let pings = self.ping.list_for_user(ctx.privmsg.sender.id.clone()).await;
                let response = if pings.is_empty() {
                    msg::NO_PINGS.to_string()
                } else {
                    pings.join(" ")
                };
                ctx.sender.reply(&ctx.privmsg, response).await;
            }
            _ => self.usage(&ctx, msg::USAGE).await,
        }
        Ok(())
    }
}

impl PingAdminCommand {
    async fn usage<T, L>(&self, ctx: &CommandContext<T, L>, text: impl std::fmt::Display + Send)
    where
        T: Transport,
        L: LoginCredentials,
    {
        let reply = error_reply(&self.settings, ReplyEmoteCategory::Invalid, text);
        ctx.sender.reply(&ctx.privmsg, reply).await;
    }

    async fn reply_result<T, L>(
        &self,
        ctx: &CommandContext<T, L>,
        result: Result<(), PingError>,
        ok: String,
    ) where
        T: Transport,
        L: LoginCredentials,
    {
        let reply = match result {
            Ok(()) => ok,
            Err(e) => chat_error(&self.settings, &e),
        };
        ctx.sender.reply(&ctx.privmsg, reply).await;
    }

    /// `!p join` / `!p leave`: the sender adds or removes themselves, behind
    /// the membership cooldown.
    async fn handle_self_op<T, L>(&self, ctx: &CommandContext<T, L>, name: &str, join: bool)
    where
        T: Transport,
        L: LoginCredentials,
    {
        let user = &ctx.privmsg.sender.login;
        if let Err(remaining) = self.membership_cooldown.try_acquire(user).await {
            debug!(user = %user, remaining_secs = remaining.as_secs(), join, "!p join/leave on cooldown");
            ctx.sender
                .reply(&ctx.privmsg, cooldown_reply(&self.settings, remaining))
                .await;
            return;
        }
        let user_id = ctx.privmsg.sender.id.clone();
        let result = if join {
            self.ping
                .add_member(name.to_owned(), user_id, user.clone())
                .await
        } else {
            self.ping
                .remove_member(name.to_owned(), Some(user_id), user.clone())
                .await
                .map(drop)
        };
        let reply = match result {
            Ok(()) => msg::SELF_OP_DONE.to_owned(),
            Err(PingError::AlreadyMember { .. }) if join => error_reply(
                &self.settings,
                ReplyEmoteCategory::Invalid,
                msg::ALREADY_JOINED,
            ),
            Err(PingError::NotMember { .. }) if !join => {
                error_reply(&self.settings, ReplyEmoteCategory::Invalid, msg::NOT_JOINED)
            }
            Err(e) => chat_error(&self.settings, &e),
        };
        ctx.sender.reply(&ctx.privmsg, reply).await;
    }
}
