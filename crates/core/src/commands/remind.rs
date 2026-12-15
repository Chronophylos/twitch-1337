//! Chat creation and id-owned management of persisted, one-shot Reminders.

use std::sync::Arc;

use async_trait::async_trait;
use eyre::Result;
use twitch_irc::{login::LoginCredentials, transport::Transport};

use crate::{
    reminders::{ReminderError, ReminderHandle, is_bot_target, msg, parse_schedule},
    twitch::{chat_sender::fits_outbound_reply, echo::EchoGuard, helix_users::UserLookup},
};

use super::{
    Command, CommandContext, ExecutionClass, is_admin, normalize_username,
    reply_emotes::{ReplyEmoteCategory, error_reply},
};

pub struct RemindCommand {
    reminders: ReminderHandle,
    users: Arc<dyn UserLookup>,
    primary_channel: String,
    bot_username: String,
    echo: Arc<EchoGuard>,
}

impl RemindCommand {
    pub fn new(
        reminders: ReminderHandle,
        users: Arc<dyn UserLookup>,
        primary_channel: String,
        bot_username: String,
        echo: Arc<EchoGuard>,
    ) -> Self {
        Self {
            reminders,
            users,
            primary_channel,
            bot_username,
            echo,
        }
    }

    async fn reply<T: Transport, L: LoginCredentials>(
        &self,
        ctx: &CommandContext<T, L>,
        text: String,
    ) {
        if !ctx.cancellation.is_cancelled() {
            tokio::select! {
                biased;
                _ = ctx.cancellation.cancelled() => {},
                _ = ctx.sender.reply(&ctx.privmsg, text) => {},
            }
        }
    }

    async fn refuse<T: Transport, L: LoginCredentials>(
        &self,
        ctx: &CommandContext<T, L>,
        category: ReplyEmoteCategory,
        text: &str,
    ) {
        self.reply(ctx, error_reply(&ctx.settings, category, text))
            .await;
    }

    async fn store_error<T: Transport, L: LoginCredentials>(
        &self,
        ctx: &CommandContext<T, L>,
        error: ReminderError,
    ) {
        use ReplyEmoteCategory::*;
        let (category, text) = match error {
            ReminderError::InvalidIdentity => (Invalid, msg::IDENTITY_UNAVAILABLE),
            ReminderError::TooSoon => (Invalid, msg::TOO_SOON),
            ReminderError::InvalidText => (Invalid, msg::INVALID_TEXT),
            ReminderError::LimitReached => (Limit, msg::LIMIT),
            ReminderError::NotFound => (Invalid, msg::NOT_FOUND),
            ReminderError::Denied => (Denied, msg::DENIED),
            ReminderError::IdExhausted => (Limit, msg::ID_EXHAUSTED),
            ReminderError::Persist(error) => {
                crate::log_handled!(error, error, "Failed to persist reminder command");
                (Failure, msg::PERSIST_FAILED)
            }
        };
        self.refuse(ctx, category, text).await;
    }

    async fn resolve<T: Transport, L: LoginCredentials>(
        &self,
        ctx: &CommandContext<T, L>,
        login: &str,
        reject_bots: bool,
    ) -> Option<String> {
        use ReplyEmoteCategory::*;
        if !crate::ping::is_valid_twitch_login(login) {
            self.refuse(ctx, Invalid, msg::INVALID_TARGET).await;
            return None;
        }
        if reject_bots && is_bot_target("", login, &self.bot_username, &self.echo) {
            self.refuse(ctx, Denied, msg::BOT_TARGET).await;
            return None;
        }
        let result = tokio::select! {
            biased;
            _ = ctx.cancellation.cancelled() => return None,
            result = self.users.user_id_by_login(login) => result,
        };
        match result {
            Ok(Some(id)) => {
                if reject_bots && is_bot_target(&id, login, &self.bot_username, &self.echo) {
                    self.refuse(ctx, Denied, msg::BOT_TARGET).await;
                    None
                } else {
                    Some(id)
                }
            }
            Ok(None) => {
                self.refuse(ctx, Unavailable, msg::UNKNOWN_TARGET).await;
                None
            }
            Err(error) => {
                crate::log_handled!(warn, error, "Failed to resolve reminder target");
                self.refuse(ctx, Unavailable, msg::LOOKUP_UNAVAILABLE).await;
                None
            }
        }
    }
}

/// Preserve the original note instead of rebuilding dispatcher whitespace tokens.
fn token(input: &str) -> Option<(&str, &str)> {
    let input = input.trim_start_matches(char::is_whitespace);
    if input.is_empty() {
        return None;
    }
    let end = input.find(char::is_whitespace).unwrap_or(input.len());
    Some((&input[..end], &input[end..]))
}

fn argument_remainder<'a>(text: &'a str, trigger: &str, reply: bool) -> &'a str {
    let mut rest = text;
    while let Some((word, after)) = token(rest) {
        if word == trigger {
            return after;
        }
        if !reply || !word.starts_with('@') {
            break;
        }
        rest = after;
    }
    ""
}

#[async_trait]
impl<T: Transport, L: LoginCredentials> Command<T, L> for RemindCommand {
    fn id(&self) -> &'static str {
        "remind"
    }
    fn name(&self) -> &str {
        "!remind"
    }
    fn aliases(&self) -> &[&'static str] {
        &["!remindme"]
    }
    fn description(&self) -> &str {
        msg::DESCRIPTION
    }
    fn usage(&self) -> &str {
        msg::USAGE
    }
    fn execution_policy(&self) -> ExecutionClass {
        ExecutionClass::Background
    }

    async fn execute(&self, ctx: CommandContext<T, L>) -> Result<()> {
        use ReplyEmoteCategory::*;
        ctx.cancellation.check()?;
        let raw = argument_remainder(
            &ctx.privmsg.message_text,
            &ctx.trigger,
            ctx.privmsg.reply_parent.is_some(),
        );
        if raw.chars().any(char::is_control) {
            self.refuse(&ctx, Invalid, msg::INVALID_TEXT).await;
            return Ok(());
        }
        let Some((first, rest)) = token(raw) else {
            self.refuse(&ctx, Invalid, msg::USAGE).await;
            return Ok(());
        };
        let sender = &ctx.privmsg.sender;
        if sender.id.is_empty() || !sender.id.bytes().all(|b| b.is_ascii_digit()) {
            self.refuse(&ctx, Invalid, msg::IDENTITY_UNAVAILABLE).await;
            return Ok(());
        }
        let admin = is_admin(&ctx.privmsg, &ctx.settings.load().twitch.hidden_admins);
        let first_normalized = normalize_username(first);
        let alias = ctx.trigger == "!remindme";
        if !alias && first_normalized == "del" {
            let id = token(rest)
                .filter(|(id, tail)| {
                    tail.trim().is_empty() && id.bytes().all(|byte| byte.is_ascii_digit())
                })
                .and_then(|(id, _)| id.parse::<u64>().ok())
                .filter(|id| *id > 0);
            let Some(id) = id else {
                self.refuse(&ctx, Invalid, msg::USAGE).await;
                return Ok(());
            };
            ctx.cancellation.check()?;
            match self.reminders.delete(id, &sender.id, admin).await {
                Ok(()) => self.reply(&ctx, msg::deletion(id)).await,
                Err(error) => self.store_error(&ctx, error).await,
            }
            return Ok(());
        }
        if !alias && first_normalized == "list" {
            let target = token(rest);
            if target.is_some_and(|(_, tail)| !tail.trim().is_empty()) {
                self.refuse(&ctx, Invalid, msg::USAGE).await;
                return Ok(());
            }
            let login = target.map(|(login, _)| normalize_username(login));
            let id = match login.as_deref() {
                None | Some("me") => sender.id.clone(),
                Some(login) if login == sender.login => sender.id.clone(),
                Some(login) => {
                    if !admin {
                        self.refuse(&ctx, Denied, super::msg::ADMIN_DENIED).await;
                        return Ok(());
                    }
                    let Some(id) = self.resolve(&ctx, login, false).await else {
                        return Ok(());
                    };
                    id
                }
            };
            let entries = self.reminders.list(&id).await;
            if entries.is_empty() {
                self.reply(&ctx, msg::EMPTY.to_owned()).await;
            } else {
                let mut line = String::new();
                for (id, reminder) in entries {
                    let entry = if reminder.next_chat {
                        msg::next_chat_entry(id)
                    } else {
                        msg::list_entry(id, reminder.due_at)
                    };
                    let candidate = if line.is_empty() {
                        entry.clone()
                    } else {
                        format!("{line} | {entry}")
                    };
                    if !fits_outbound_reply(&candidate) {
                        self.reply(&ctx, std::mem::take(&mut line)).await;
                        line = entry;
                    } else {
                        line = candidate;
                    }
                }
                if !line.is_empty() {
                    self.reply(&ctx, line).await;
                }
            }
            return Ok(());
        }
        if ctx.privmsg.channel_login != self.primary_channel {
            self.refuse(&ctx, Denied, msg::WRONG_CHANNEL).await;
            return Ok(());
        }
        if !alias && token(rest).is_none() {
            self.refuse(&ctx, Invalid, msg::USAGE).await;
            return Ok(());
        }
        let (target_id, target_login, when) = if alias || first_normalized == "me" {
            (
                sender.id.clone(),
                sender.login.clone(),
                if alias { raw } else { rest },
            )
        } else {
            let Some(id) = self.resolve(&ctx, &first_normalized, true).await else {
                return Ok(());
            };
            (id, first_normalized, rest)
        };
        if is_bot_target(&target_id, &target_login, &self.bot_username, &self.echo) {
            self.refuse(&ctx, Denied, msg::BOT_TARGET).await;
            return Ok(());
        }
        let Some((due, note)) = parse_schedule(when.trim_matches(' '), self.reminders.now_utc())
        else {
            self.refuse(&ctx, Invalid, msg::INVALID_WHEN).await;
            return Ok(());
        };
        ctx.cancellation.check()?;
        let setter = (sender.id.as_str(), sender.login.as_str());
        let target = (target_id.as_str(), target_login.as_str());
        let note = note.trim_matches(' ');
        let result = match due {
            Some(due) => self.reminders.add(setter, target, due, note).await,
            None => self.reminders.add_next_chat(setter, target, note).await,
        };
        match result {
            Ok(id) => {
                self.reply(
                    &ctx,
                    match due {
                        Some(due) => msg::confirmation(id, due),
                        None => msg::next_chat_confirmation(id),
                    },
                )
                .await;
            }
            Err(error) => self.store_error(&ctx, error).await,
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::argument_remainder;

    #[test]
    fn remind_raw_arguments_preserve_controls_and_reply_note_spacing() {
        for text in [
            "!remind me in 2m a\tb",
            "!remind me in 2m a\rb",
            "!remind me in 2m a\nb",
        ] {
            let raw = argument_remainder(text, "!remind", false);
            assert!(raw.chars().any(char::is_control));
        }
        assert_eq!(
            argument_remainder(
                "@parent @other !remindme in 2m Äpfel  Trinken",
                "!remindme",
                true
            ),
            " in 2m Äpfel  Trinken"
        );
        assert_eq!(
            argument_remainder("@parent !remindme in 2m x", "!remindme", false),
            ""
        );
    }
}
