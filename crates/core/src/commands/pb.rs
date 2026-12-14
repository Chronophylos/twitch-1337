use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use eyre::{Result, WrapErr as _};
use tokio::sync::RwLock;
use twitch_irc::{login::LoginCredentials, transport::Transport};

use super::{Command, CommandContext, ExecutionClass, normalize_username};
use crate::twitch::handlers::tracker_1337::PersonalBest;
use crate::twitch::helix_users::UserLookup;

/// User-facing wording for this module.
pub mod msg {
    use std::fmt::Display;

    pub const NONE_SELF: &str = "Du hast noch keinen PB";

    pub fn own(ms: impl Display, date: impl Display) -> String {
        format!("Dein PB ist {ms}ms am {date}")
    }
    pub fn other(target: impl Display, ms: impl Display, date: impl Display) -> String {
        format!("PB von {target}: {ms}ms am {date}")
    }
    pub fn none_other(target: impl Display) -> String {
        format!("{target} hat noch keinen PB")
    }
}

pub struct PbCommand {
    /// Keyed by user id.
    leaderboard: Arc<RwLock<HashMap<String, PersonalBest>>>,
    user_lookup: Arc<dyn UserLookup>,
}

impl PbCommand {
    pub fn new(
        leaderboard: Arc<RwLock<HashMap<String, PersonalBest>>>,
        user_lookup: Arc<dyn UserLookup>,
    ) -> Self {
        Self {
            leaderboard,
            user_lookup,
        }
    }
}

#[async_trait]
impl<T, L> Command<T, L> for PbCommand
where
    T: Transport,
    L: LoginCredentials,
{
    fn id(&self) -> &'static str {
        "pb"
    }

    fn name(&self) -> &str {
        "!pb"
    }

    fn description(&self) -> &str {
        "Schnellster 1337 (Personal Best) von dir oder einem User"
    }

    fn usage(&self) -> &str {
        "!pb [user]"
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
                .wrap_err("failed to resolve PbCommand target")?
        };

        let pb = match target_id {
            Some(id) => self.leaderboard.read().await.get(&id).cloned(),
            None => None,
        };

        let response = match (pb, is_self) {
            (Some(pb), true) => msg::own(pb.ms, pb.date.strftime("%d.%m.%Y")),
            (Some(pb), false) => msg::other(&target, pb.ms, pb.date.strftime("%d.%m.%Y")),
            (None, true) => msg::NONE_SELF.to_string(),
            (None, false) => msg::none_other(&target),
        };

        ctx.sender.reply(&ctx.privmsg, response).await;

        Ok(())
    }
}
