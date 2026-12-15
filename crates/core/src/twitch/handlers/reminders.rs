//! Utility delivery removes and persists each Reminder before its cancellable network effects.

use std::sync::Arc;

use jiff::SignedDuration;
use twitch_irc::{login::LoginCredentials, transport::Transport};

use crate::{
    Services, lifecycle::Lifecycle, ping::is_valid_twitch_login, reminders::msg, twitch::ChatSender,
};

/// Remove and persist before any network effect: delivery is deliberately at most once.
pub async fn run_reminders<T, L>(
    services: Arc<Services>,
    sender: Arc<ChatSender<T, L>>,
    lifecycle: Lifecycle,
) where
    T: Transport,
    L: LoginCredentials,
{
    let handle = &services.reminders;
    let clock = handle.clock();
    let changes = handle.changes();
    loop {
        if lifecycle.is_cancelled() {
            return;
        }
        let changed = changes.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        let next = handle.next_due().await;
        tokio::select! {
            biased;
            _ = lifecycle.wait_for_cancellation() => return,
            _ = &mut changed => continue,
            _ = async {
                match next {
                    Some(next) => clock.sleep_until(next).await,
                    None => std::future::pending().await,
                }
            } => {}
        }
        if lifecycle.is_cancelled() {
            return;
        }
        let reminder = match handle.take_due(clock.now_utc()).await {
            Ok(Some((id, reminder))) => (id, reminder),
            Ok(None) => continue,
            Err(error) => {
                crate::log_handled!(error, error, "Failed to persist due reminder removal");
                let retry = clock
                    .now_utc()
                    .checked_add(SignedDuration::from_secs(1))
                    .ok();
                tokio::select! {
                    biased;
                    _ = lifecycle.wait_for_cancellation() => return,
                    _ = &mut changed => {},
                    _ = async {
                        match retry {
                            Some(retry) => clock.sleep_until(retry).await,
                            None => std::future::pending().await,
                        }
                    } => {}
                }
                continue;
            }
        };
        let (id, reminder) = reminder;
        let age = clock.now_utc() - reminder.due_at;
        if age.as_nanos()
            > i128::from(services.settings.load().reminders.late_cutoff_secs) * 1_000_000_000
        {
            tracing::warn!(id, "Dropping reminder past late cutoff");
            continue;
        }
        let ids = [reminder.setter_id.as_str(), reminder.target_id.as_str()];
        let ids = if reminder.target_id == reminder.setter_id {
            &ids[..1]
        } else {
            &ids[..]
        };
        let names = tokio::select! {
            biased;
            _ = lifecycle.wait_for_cancellation() => return,
            result = services.user_lookup.logins_by_ids(ids) => match result {
                Ok(names) => names,
                Err(error) => {
                    crate::log_handled!(warn, error, "Failed to resolve reminder identities");
                    Default::default()
                }
            },
        };
        let setter = names
            .get(&reminder.setter_id)
            .filter(|login| is_valid_twitch_login(login))
            .unwrap_or(&reminder.setter_login);
        let target = names
            .get(&reminder.target_id)
            .filter(|login| is_valid_twitch_login(login))
            .unwrap_or(&reminder.target_login);
        let line = msg::delivery(
            &reminder,
            setter,
            target,
            age >= SignedDuration::from_secs(1),
        );
        tokio::select! {
            biased;
            _ = lifecycle.wait_for_cancellation() => return,
            _ = sender.say(services.channel.clone(), line) => {},
        }
    }
}

pub(crate) struct NextChat {
    pub target_id: String,
    pub login: String,
    pub channel: String,
    pub sequence: u64,
    pub completion: Option<tokio::sync::oneshot::Receiver<()>>,
}

/// Bounded delivery work never waits on the command ingress path.
pub(crate) async fn run_next_chat<T: Transport, L: LoginCredentials>(
    services: Arc<Services>,
    sender: Arc<ChatSender<T, L>>,
    mut messages: tokio::sync::mpsc::Receiver<NextChat>,
    cancellation: crate::commands::CommandCancellation,
) -> eyre::Result<()> {
    loop {
        let request = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Ok(()),
            request = messages.recv() => match request {
                Some(request) => request,
                None => return Ok(()),
            },
        };
        if request.channel != services.channel {
            continue;
        }
        if let Some(completion) = request.completion {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => return Ok(()),
                _ = completion => {},
            }
        }
        deliver_next_chat(
            &services,
            &sender,
            &request.target_id,
            &request.login,
            request.sequence,
            &cancellation,
        )
        .await;
    }
}

/// Each removal is durable before its send; never remove a whole batch in advance.
async fn deliver_next_chat<T: Transport, L: LoginCredentials>(
    services: &Services,
    sender: &ChatSender<T, L>,
    target_id: &str,
    login: &str,
    sequence: u64,
    cancellation: &crate::commands::CommandCancellation,
) {
    let ids = services
        .reminders
        .next_chat_setters(target_id, sequence)
        .await;
    let names = if ids.is_empty() {
        Default::default()
    } else {
        let ids: Vec<_> = ids.iter().map(String::as_str).collect();
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => return,
            result = services.user_lookup.logins_by_ids(&ids) => match result {
                Ok(names) => names,
                Err(error) => {
                    crate::log_handled!(warn, error, "Failed to resolve reminder setters");
                    Default::default()
                }
            },
        }
    };
    while !cancellation.is_cancelled() {
        let reminder = match services.reminders.take_next_chat(target_id, sequence).await {
            Ok(Some((_, reminder))) => reminder,
            Ok(None) => return,
            Err(error) => {
                crate::log_handled!(error, error, "Failed to persist next-chat reminder removal");
                return;
            }
        };
        let setter = if reminder.setter_id == target_id {
            login
        } else {
            names
                .get(&reminder.setter_id)
                .filter(|login| is_valid_twitch_login(login))
                .unwrap_or(&reminder.setter_login)
        };
        let line = msg::delivery(&reminder, setter, login, false);
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => return,
            _ = sender.say(services.channel.clone(), line) => {},
        }
    }
}
