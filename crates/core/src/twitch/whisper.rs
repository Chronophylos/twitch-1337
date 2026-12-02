use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};

use async_trait::async_trait;
use eyre::{Result, WrapErr as _};
use jiff::civil;
use reqwest::StatusCode;
use serde_json::json;
use tokio::{fs, sync::Mutex};
use tracing::warn;
use twitch_irc::login::LoginCredentials;

use crate::util::{
    APP_USER_AGENT, clock::Clock, http::SendTraced as _, to_berlin, truncate_response,
};

pub const FIRST_WHISPER_MAX_CHARS: usize = 500;
pub const WHISPER_MAX_CHARS: usize = 10_000;

#[derive(Debug, thiserror::Error)]
pub enum WhisperError {
    #[error("missing user access token for whisper API")]
    MissingToken,
    #[error("failed to obtain Twitch credentials")]
    Credentials(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("whisper message is empty")]
    EmptyMessage,
    #[error("Twitch whisper API returned {status}: {body}")]
    Api { status: StatusCode, body: String },
    /// Transport failure. The URL is stripped: its query names the recipient.
    #[error("Twitch whisper API request failed")]
    Http(#[source] reqwest::Error),
    #[error("whisper unavailable: {0}")]
    Unavailable(String),
}

impl WhisperError {
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self::Unavailable(reason.into())
    }
}

#[async_trait]
pub trait WhisperSender: Send + Sync {
    /// Sends a whisper and returns the actual text submitted to Twitch.
    async fn send_whisper(&self, to_user_id: &str, message: &str) -> Result<String, WhisperError>;

    /// Whether the bot has whispered `to_user_id` before, so Twitch allows
    /// the long [`WHISPER_MAX_CHARS`] limit instead of
    /// [`FIRST_WHISPER_MAX_CHARS`].
    async fn knows_recipient(&self, _to_user_id: &str) -> bool {
        false
    }
}

/// Twitch's cap on unique whisper recipients per sending account and day.
pub const DAILY_WHISPER_RECIPIENTS: usize = 40;

/// Feature that whispers through the shared [`WhisperBudget`]; its
/// [`as_str`](Self::as_str) is the `whisper.caller` metric label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WhisperCaller {
    Rat,
    News,
}

impl WhisperCaller {
    pub const ALL: [Self; 2] = [Self::Rat, Self::News];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rat => "rat",
            Self::News => "news",
        }
    }
}

/// A reservation would exceed the global daily recipient budget or the
/// caller's share of it.
#[derive(Debug, thiserror::Error)]
#[error("daily whisper recipient budget exhausted")]
pub struct BudgetExhausted;

/// Unique whisper recipients per Berlin day, across every caller.
///
/// Twitch allows [`DAILY_WHISPER_RECIPIENTS`] per day and has no higher
/// tier. Whispering a user already counted today is free, whoever counted
/// them. In memory only: after a restart Twitch's `429` is the backstop.
/// No `Debug`: it holds user ids (ADR-0018).
pub struct WhisperBudget {
    clock: Arc<dyn Clock>,
    day: parking_lot::Mutex<BudgetDay>,
}

#[derive(Default)]
struct BudgetDay {
    date: Option<civil::Date>,
    /// Recipient id → the caller that counted them first today.
    recipients: HashMap<String, WhisperCaller>,
}

impl WhisperBudget {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            day: parking_lot::Mutex::new(BudgetDay::default()),
        }
    }

    fn today(&self) -> civil::Date {
        to_berlin(self.clock.now_utc()).date()
    }

    /// Count every id in `user_ids` for `caller`, all or none. Fails when
    /// the new ids would push today's total past [`DAILY_WHISPER_RECIPIENTS`]
    /// or `caller`'s own count past `caller_cap` (`None`: no share cap).
    pub fn try_reserve(
        &self,
        caller: WhisperCaller,
        user_ids: &[&str],
        caller_cap: Option<u32>,
    ) -> Result<(), BudgetExhausted> {
        let today = self.today();
        let mut day = self.day.lock();
        if day.date != Some(today) {
            day.date = Some(today);
            day.recipients.clear();
        }
        let mut fresh: Vec<&str> = user_ids
            .iter()
            .copied()
            .filter(|id| !day.recipients.contains_key(*id))
            .collect();
        fresh.sort_unstable();
        fresh.dedup();
        if day.recipients.len() + fresh.len() > DAILY_WHISPER_RECIPIENTS {
            return Err(BudgetExhausted);
        }
        if let Some(cap) = caller_cap {
            let used = day.recipients.values().filter(|c| **c == caller).count();
            if used + fresh.len() > cap as usize {
                return Err(BudgetExhausted);
            }
        }
        for id in fresh {
            day.recipients.insert(id.to_owned(), caller);
        }
        Ok(())
    }

    /// Recipients `caller` counted today (`whisper.budget.used`).
    pub fn used(&self, caller: WhisperCaller) -> u64 {
        let today = self.today();
        let day = self.day.lock();
        if day.date != Some(today) {
            return 0;
        }
        day.recipients.values().filter(|c| **c == caller).count() as u64
    }
}

pub fn truncate_whisper_message(message: &str, known_recipient: bool) -> String {
    let limit = if known_recipient {
        WHISPER_MAX_CHARS
    } else {
        FIRST_WHISPER_MAX_CHARS
    };
    truncate_response(message, limit)
}

pub struct HelixWhisperSender<L>
where
    L: LoginCredentials,
{
    http: reqwest::Client,
    credentials: L,
    client_id: String,
    from_user_id: String,
    known_recipients: Arc<Mutex<HashSet<String>>>,
    store_path: PathBuf,
}

impl<L> HelixWhisperSender<L>
where
    L: LoginCredentials,
{
    pub async fn new(
        credentials: L,
        client_id: String,
        from_user_id: String,
        data_dir: impl AsRef<Path>,
    ) -> Result<Self> {
        let store_path = data_dir.as_ref().join("whisper_recipients.ron");
        let known_recipients = load_known_recipients(&store_path).await;
        let http = reqwest::Client::builder()
            .user_agent(APP_USER_AGENT)
            .build()
            .wrap_err("failed to build Twitch whisper HTTP client")?;

        Ok(Self {
            http,
            credentials,
            client_id,
            from_user_id,
            known_recipients: Arc::new(Mutex::new(known_recipients)),
            store_path,
        })
    }

    async fn remember_recipient(&self, to_user_id: &str) {
        // Hold the lock across the save: `atomic_save_ron_async` writes one
        // shared `.ron.tmp` per destination, so two overlapping saves tear it.
        let mut guard = self.known_recipients.lock().await;
        if !guard.insert(to_user_id.to_owned()) {
            return;
        }
        if let Err(error) = save_known_recipients(&self.store_path, &guard).await {
            crate::log_handled!(warn, error, path = %self.store_path.display(),
            "Failed to persist successful whisper recipient");
        }
    }
}

#[async_trait]
impl<L> WhisperSender for HelixWhisperSender<L>
where
    L: LoginCredentials,
    L::Error: std::error::Error + 'static,
{
    async fn send_whisper(&self, to_user_id: &str, message: &str) -> Result<String, WhisperError> {
        let known_recipient = self.known_recipients.lock().await.contains(to_user_id);
        let message = truncate_whisper_message(message, known_recipient);
        if message.trim().is_empty() {
            return Err(WhisperError::EmptyMessage);
        }

        let credentials = self
            .credentials
            .get_credentials()
            .await
            .map_err(|error| WhisperError::Credentials(Box::new(error)))?;
        let token = credentials.token.ok_or(WhisperError::MissingToken)?;

        let response = self
            .http
            .post("https://api.twitch.tv/helix/whispers")
            .query(&[
                ("from_user_id", self.from_user_id.as_str()),
                ("to_user_id", to_user_id),
            ])
            .header("Client-Id", &self.client_id)
            .bearer_auth(token)
            .json(&json!({ "message": message }))
            .send_traced()
            .await
            .map_err(|error| WhisperError::Http(error.without_url()))?;

        if response.status() == StatusCode::NO_CONTENT {
            self.remember_recipient(to_user_id).await;
            return Ok(message);
        }

        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        Err(WhisperError::Api { status, body })
    }

    async fn knows_recipient(&self, to_user_id: &str) -> bool {
        self.known_recipients.lock().await.contains(to_user_id)
    }
}

/// The store only decides whether a whisper may use the long length limit,
/// so an unreadable or corrupt file costs a few shorter first whispers, never
/// startup.
async fn load_known_recipients(path: &Path) -> HashSet<String> {
    let contents = match fs::read_to_string(path).await {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return HashSet::new(),
        Err(error) => {
            warn!(?error, path = %path.display(), "Failed to read whisper recipients; starting empty");
            return HashSet::new();
        }
    };
    ron::from_str(&contents).unwrap_or_else(|error| {
        warn!(?error, path = %path.display(), "Failed to parse whisper recipients; starting empty");
        HashSet::new()
    })
}

async fn save_known_recipients(path: &Path, recipients: &HashSet<String>) -> Result<()> {
    crate::util::persist::atomic_save_ron_async(recipients, path)
        .await
        .wrap_err("Failed to save whisper recipients")
}

#[cfg(test)]
mod tests {
    use twitch_irc::login::StaticLoginCredentials;

    use super::*;

    struct StepClock(parking_lot::Mutex<jiff::Timestamp>);

    #[async_trait]
    impl Clock for StepClock {
        fn now_utc(&self) -> jiff::Timestamp {
            *self.0.lock()
        }

        async fn sleep_until(&self, _target: jiff::Timestamp) {}
    }

    fn budget_at(at: &str) -> (Arc<StepClock>, WhisperBudget) {
        let clock = Arc::new(StepClock(parking_lot::Mutex::new(
            at.parse().expect("timestamp"),
        )));
        let budget = WhisperBudget::new(clock.clone());
        (clock, budget)
    }

    fn ids(range: std::ops::Range<usize>) -> Vec<String> {
        range.map(|i| i.to_string()).collect()
    }

    fn reserve(
        budget: &WhisperBudget,
        caller: WhisperCaller,
        ids: &[String],
        cap: Option<u32>,
    ) -> bool {
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        budget.try_reserve(caller, &ids, cap).is_ok()
    }

    #[test]
    fn rewhispering_a_counted_user_is_free() {
        let (_, budget) = budget_at("2026-11-28T10:00:00Z");
        assert!(reserve(&budget, WhisperCaller::Rat, &ids(0..2), Some(2)));
        // Both already counted: free even at the cap.
        assert!(reserve(&budget, WhisperCaller::Rat, &ids(0..2), Some(2)));
        assert!(!reserve(&budget, WhisperCaller::Rat, &ids(1..3), Some(2)));
        // Counted by the Rat, so `!news` whispering them costs nothing.
        assert!(reserve(&budget, WhisperCaller::News, &ids(0..1), None));
        assert_eq!(budget.used(WhisperCaller::Rat), 2);
        assert_eq!(budget.used(WhisperCaller::News), 0);
    }

    #[test]
    fn rat_cap_and_global_forty() {
        let (_, budget) = budget_at("2026-11-28T10:00:00Z");
        assert!(reserve(&budget, WhisperCaller::News, &ids(0..30), None));
        // The Rat's 20 would fit its share but not the global 40.
        assert!(!reserve(
            &budget,
            WhisperCaller::Rat,
            &ids(100..111),
            Some(20)
        ));
        assert!(reserve(
            &budget,
            WhisperCaller::Rat,
            &ids(100..110),
            Some(20)
        ));
        assert!(!reserve(&budget, WhisperCaller::News, &ids(200..201), None));
        assert_eq!(budget.used(WhisperCaller::Rat), 10);
        assert_eq!(budget.used(WhisperCaller::News), 30);
    }

    #[test]
    fn reservation_is_all_or_nothing() {
        let (_, budget) = budget_at("2026-11-28T10:00:00Z");
        assert!(reserve(&budget, WhisperCaller::Rat, &ids(0..1), Some(2)));
        // Recipient + sender would need 2 more slots of a cap of 2: refused,
        // and the free sender-only slot is still there afterwards.
        assert!(!reserve(&budget, WhisperCaller::Rat, &ids(1..3), Some(2)));
        assert_eq!(budget.used(WhisperCaller::Rat), 1);
        assert!(reserve(&budget, WhisperCaller::Rat, &ids(2..3), Some(2)));
        // Duplicates in one call count once.
        let (_, fresh) = budget_at("2026-11-28T10:00:00Z");
        assert!(reserve(
            &fresh,
            WhisperCaller::Rat,
            &["7".into(), "7".into()],
            Some(1)
        ));
    }

    #[test]
    fn budget_resets_at_berlin_midnight() {
        // 22:30 UTC on Nov 28 is 23:30 in Berlin.
        let (clock, budget) = budget_at("2026-11-28T22:30:00Z");
        assert!(reserve(&budget, WhisperCaller::Rat, &ids(0..40), None));
        assert!(!reserve(&budget, WhisperCaller::Rat, &ids(40..41), None));
        *clock.0.lock() = "2026-11-28T23:00:00Z".parse().expect("timestamp");
        assert_eq!(budget.used(WhisperCaller::Rat), 0);
        assert!(reserve(&budget, WhisperCaller::Rat, &ids(40..41), None));
    }

    async fn sender(dir: &Path) -> Arc<HelixWhisperSender<StaticLoginCredentials>> {
        crate::install_crypto_provider();
        let creds = StaticLoginCredentials::new("bot".into(), Some("token".into()));
        Arc::new(
            HelixWhisperSender::new(creds, "client".into(), "1".into(), dir)
                .await
                .expect("sender"),
        )
    }

    /// Rounds of overlapping first whispers. After every round the store must
    /// parse (the old unlocked save tore the shared `.ron.tmp`) and hold every
    /// recipient so far (a stale snapshot must never win the last rename).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_recipients_never_tear_the_store() {
        const ROUNDS: usize = 300;
        const WRITERS: usize = 4;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("whisper_recipients.ron");
        let sender = sender(dir.path()).await;
        for round in 0..ROUNDS {
            let tasks: Vec<_> = (0..WRITERS)
                .map(|w| {
                    let sender = sender.clone();
                    let id = format!("{round}-{w}");
                    tokio::spawn(async move { sender.remember_recipient(&id).await })
                })
                .collect();
            for task in tasks {
                task.await.expect("task");
            }
            let stored = fs::read_to_string(&path).await.expect("store written");
            let parsed: HashSet<String> = ron::from_str(&stored)
                .unwrap_or_else(|error| panic!("round {round}: store torn: {error}"));
            assert_eq!(parsed.len(), (round + 1) * WRITERS, "round {round}");
        }
    }

    #[tokio::test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture seeds a corrupt file directly"
    )]
    async fn corrupt_store_does_not_block_startup() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("whisper_recipients.ron"),
            "[\n]   \"1\",\n]",
        )
        .expect("seed");
        let sender = sender(dir.path()).await;
        assert!(sender.known_recipients.lock().await.is_empty());
    }

    /// Known recipients get the long whisper limit, also after a restart.
    #[tokio::test]
    async fn remembered_recipient_is_known_after_restart() {
        let dir = tempfile::tempdir().expect("tempdir");
        let first = sender(dir.path()).await;
        assert!(!first.knows_recipient("7").await);
        first.remember_recipient("7").await;
        assert!(first.knows_recipient("7").await);

        let restarted = sender(dir.path()).await;
        assert!(restarted.knows_recipient("7").await);
        assert!(!restarted.knows_recipient("8").await);
    }
}
