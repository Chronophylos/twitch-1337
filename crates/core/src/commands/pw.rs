use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use eyre::{Result, WrapErr as _};
use tokio::sync::RwLock;
use twitch_irc::{login::LoginCredentials, transport::Transport};

use super::{Command, CommandContext, ExecutionClass, normalize_username};
use crate::twitch::handlers::tracker_1337::{PersonalWorst, format_remaining};
use crate::twitch::helix_users::UserLookup;

/// User-facing wording for this module.
pub mod msg {
    use std::fmt::Display;

    pub const NONE_SELF: &str = "Du hast noch keinen PW";

    pub fn own(remaining: impl Display, date: impl Display) -> String {
        format!("Dein PW vom {date}: {remaining} Restzeit")
    }
    pub fn other(target: impl Display, remaining: impl Display, date: impl Display) -> String {
        format!("PW von {target} vom {date}: {remaining} Restzeit")
    }
    pub fn none_other(target: impl Display) -> String {
        format!("{target} hat noch keinen PW")
    }
}

pub struct PwCommand {
    /// Keyed by user id.
    hall_of_shame: Arc<RwLock<HashMap<String, PersonalWorst>>>,
    user_lookup: Arc<dyn UserLookup>,
}

impl PwCommand {
    pub fn new(
        hall_of_shame: Arc<RwLock<HashMap<String, PersonalWorst>>>,
        user_lookup: Arc<dyn UserLookup>,
    ) -> Self {
        Self {
            hall_of_shame,
            user_lookup,
        }
    }
}

#[async_trait]
impl<T, L> Command<T, L> for PwCommand
where
    T: Transport,
    L: LoginCredentials,
{
    fn id(&self) -> &'static str {
        "pw"
    }

    fn name(&self) -> &str {
        "!pw"
    }

    fn description(&self) -> &str {
        "Langsamster 1337 (Personal Worst) von dir oder einem User"
    }

    fn usage(&self) -> &str {
        "!pw [user]"
    }

    fn execution_policy(&self) -> ExecutionClass {
        ExecutionClass::Inline
    }

    async fn execute(&self, ctx: CommandContext<T, L>) -> Result<()> {
        let target = ctx
            .args
            .first()
            .map(|arg| normalize_username(arg))
            .unwrap_or_else(|| ctx.privmsg.sender.login.clone());
        let is_self = target == ctx.privmsg.sender.login;
        let target_id = if is_self {
            Some(ctx.privmsg.sender.id.clone())
        } else {
            self.user_lookup
                .user_id_by_login(&target)
                .await
                .wrap_err("failed to resolve PwCommand target")?
        };

        let pw = match target_id {
            Some(id) => self.hall_of_shame.read().await.get(&id).cloned(),
            None => None,
        };

        let response = match (pw, is_self) {
            (Some(pw), true) => msg::own(format_remaining(pw.ms), pw.date.strftime("%d.%m.%Y")),
            (Some(pw), false) => msg::other(
                &target,
                format_remaining(pw.ms),
                pw.date.strftime("%d.%m.%Y"),
            ),
            (None, true) => msg::NONE_SELF.to_string(),
            (None, false) => msg::none_other(&target),
        };

        ctx.sender.reply(&ctx.privmsg, response).await;

        Ok(())
    }
}
