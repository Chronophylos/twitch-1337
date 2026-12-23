//! The Rat: a viewer whispers `!rat [chat] @x text` and the bot delivers
//! the text to `x` by whisper or in chat without naming the sender
//! (spec `2026-11-28-council-rat-design.md`, ADR-0018).
//!
//! One task processes whispers one at a time, so limiter checks and budget
//! reservations never race. Nothing here records who sent what: no span,
//! log or metric carries a sender or recipient id/login or the text.
//! Rate-limit counters and the shared `WhisperBudget` (Twitch's 40 unique
//! recipients/day, also used by `!news`) live in memory only.
//!
//! No config.toml section: the bot token's `user:manage:whispers` covers
//! sending and the `user.whisper.message` EventSub. All `council.rat`
//! settings apply live; `enabled` is the only off switch, and an empty
//! `guard_profile` turns chat delivery off. `!rat` in public chat is ignored.

pub mod guard;
pub mod length;
pub mod limits;
pub mod messages;
pub mod parse;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use jiff::{SignedDuration, Timestamp};
use reqwest::StatusCode;
use tokio::sync::mpsc;
use tracing::{Instrument as _, debug, field::Empty, info_span};
use twitch_irc::{login::LoginCredentials, transport::Transport};

use crate::lifecycle::Lifecycle;
use crate::llm_factory::LlmRegistry;
use crate::settings::SettingsHandle;
use crate::settings::council::RatSettings;
use crate::twitch::ChatSender;
use crate::twitch::eventsub::InboundWhisper;
use crate::twitch::helix_users::UserLookup;
use crate::twitch::whisper::{WhisperBudget, WhisperCaller, WhisperError, WhisperSender};
use crate::util::clock::Clock;

use self::limits::{Limited, Limiter, Limits};
use self::messages::{Catalog, Courier, Reject};
use self::parse::{Delivery, Parsed};

/// Whispers queued between the EventSub inbox and the Rat handler.
pub const INBOX_CAPACITY: usize = 32;
/// How long a resolved login → id stays cached.
const FOUND_TTL: SignedDuration = SignedDuration::from_hours(1);
/// How long an unknown login stays cached.
const UNKNOWN_TTL: SignedDuration = SignedDuration::from_mins(5);
/// Cached logins before the cache is cleared outright.
const CACHE_CAP: usize = 1024;

/// How one Rat Message ended; [`as_str`](Self::as_str) is `rat.outcome`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    HandedOver,
    Disabled,
    Invalid,
    RateLimited,
    Budget,
    UnknownRecipient,
    ExcludedRecipient,
    GuardBlocked,
    GuardError,
    RecipientBlocksWhispers,
    TwitchError,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HandedOver => "handed_over",
            Self::Disabled => "disabled",
            Self::Invalid => "invalid",
            Self::RateLimited => "rate_limited",
            Self::Budget => "budget",
            Self::UnknownRecipient => "unknown_recipient",
            Self::ExcludedRecipient => "excluded_recipient",
            Self::GuardBlocked => "guard_blocked",
            Self::GuardError => "guard_error",
            Self::RecipientBlocksWhispers => "recipient_blocks_whispers",
            Self::TwitchError => "twitch_error",
        }
    }
}

/// Everything the Rat needs, composed in `spawn.rs`.
pub struct RatDeps<T, L>
where
    T: Transport,
    L: LoginCredentials,
{
    pub chat: Arc<ChatSender<T, L>>,
    pub channel: String,
    pub settings: SettingsHandle,
    pub registry: Arc<LlmRegistry>,
    pub whisper: Arc<dyn WhisperSender>,
    pub users: Arc<dyn UserLookup>,
    pub budget: Arc<WhisperBudget>,
    /// The bot's own login; never a recipient.
    pub bot_login: String,
    /// Lowercased Mouth logins; never recipients.
    pub mouth_logins: HashSet<String>,
    pub clock: Arc<dyn Clock>,
}

/// Process whispers from the inbox until `lifecycle` is cancelled or the
/// inbox hangs up. Cancellation drops an in-flight message at its current
/// await (lookup, guard, whisper, chat send).
pub async fn run_rat<T, L>(
    deps: RatDeps<T, L>,
    mut inbox: mpsc::Receiver<InboundWhisper>,
    lifecycle: Lifecycle,
) where
    T: Transport,
    L: LoginCredentials,
{
    let mut rat = Rat::new(deps);
    loop {
        let whisper = tokio::select! {
            biased;
            _ = lifecycle.wait_for_cancellation() => return,
            whisper = inbox.recv() => match whisper {
                Some(whisper) => whisper,
                None => {
                    debug!("Rat inbox closed");
                    return;
                }
            },
        };
        let handled = Box::pin(rat.handle(whisper));
        tokio::select! {
            biased;
            _ = lifecycle.wait_for_cancellation() => return,
            () = handled => {}
        }
    }
}

/// Login → user id answers, `None` for an unknown login. No `Debug`.
struct RecipientCache {
    entries: HashMap<String, (Option<String>, Timestamp)>,
}

struct Rat<T, L>
where
    T: Transport,
    L: LoginCredentials,
{
    deps: RatDeps<T, L>,
    limiter: Limiter,
    cache: RecipientCache,
}

impl<T, L> Rat<T, L>
where
    T: Transport,
    L: LoginCredentials,
{
    fn new(mut deps: RatDeps<T, L>) -> Self {
        deps.bot_login.make_ascii_lowercase();
        Self {
            deps,
            limiter: Limiter::default(),
            cache: RecipientCache {
                entries: HashMap::new(),
            },
        }
    }

    /// One whisper under its own `rat.message` root span.
    async fn handle(&mut self, whisper: InboundWhisper) {
        let span = info_span!(
            parent: None,
            "rat.message",
            rat.delivery = Empty,
            rat.outcome = Empty,
        );
        let (delivery, outcome) = self.process(&whisper).instrument(span.clone()).await;
        span.record("rat.delivery", delivery.map_or("none", Delivery::as_str));
        span.record("rat.outcome", outcome.as_str());
        debug!(parent: &span, outcome = outcome.as_str(), "Rat message handled");
    }

    async fn process(&mut self, whisper: &InboundWhisper) -> (Option<Delivery>, Outcome) {
        let settings = self.deps.settings.load();
        let rat = &settings.council.rat;
        let catalog = Catalog::new(&rat.emotes);
        let sender = whisper.from_user_id.as_str();

        if !rat.enabled {
            self.reply(rat, sender, &catalog.reject(&Reject::Disabled))
                .await;
            return (None, Outcome::Disabled);
        }

        let request = match crate::council::parse_whisper(&whisper.text) {
            Parsed::Help => {
                self.reply(rat, sender, &catalog.help()).await;
                return (None, Outcome::Invalid);
            }
            Parsed::EmptyText { delivery } => {
                self.reply(rat, sender, &catalog.reject(&Reject::EmptyText))
                    .await;
                return (Some(delivery), Outcome::Invalid);
            }
            Parsed::Request(request) => request,
        };
        let delivery = request.delivery;
        let login = request.recipient.as_str();

        let refused = self
            .deliver(rat, &catalog, whisper, delivery, login, request.text)
            .await;
        let outcome = match refused {
            Ok(()) => Outcome::HandedOver,
            Err(Refusal::Silent(outcome)) => outcome,
            Err(Refusal::Reply(outcome, reject)) => {
                self.reply(rat, sender, &catalog.reject(&reject)).await;
                outcome
            }
        };
        (Some(delivery), outcome)
    }

    /// Steps 3–11 of the pipeline. `Ok` means delivered and confirmed.
    async fn deliver<'r>(
        &mut self,
        rat: &RatSettings,
        catalog: &Catalog<'_>,
        whisper: &InboundWhisper,
        delivery: Delivery,
        login: &'r str,
        text: &str,
    ) -> Result<(), Refusal<'r>> {
        let sender = whisper.from_user_id.as_str();

        if text.chars().any(char::is_control) {
            return Err(Refusal::Reply(Outcome::Invalid, Reject::Multiline));
        }
        if whisper.from_login.eq_ignore_ascii_case(login) {
            return Err(Refusal::Reply(Outcome::ExcludedRecipient, Reject::ToSelf));
        }
        if login == self.deps.bot_login || self.deps.mouth_logins.contains(login) {
            return Err(Refusal::Reply(Outcome::ExcludedRecipient, Reject::Excluded));
        }

        let recipient = match self.resolve(login).await {
            Ok(Some(id)) => id,
            Ok(None) => {
                return Err(Refusal::Reply(
                    Outcome::UnknownRecipient,
                    Reject::UnknownRecipient { login },
                ));
            }
            Err(()) => return Err(Refusal::Reply(Outcome::TwitchError, Reject::TwitchError)),
        };
        if recipient == sender {
            return Err(Refusal::Reply(Outcome::ExcludedRecipient, Reject::ToSelf));
        }

        let courier = Courier::pick(&mut rand::rng());
        let line = match delivery {
            Delivery::Chat => length::chat_line(catalog, courier, login, text),
            Delivery::Whisper => {
                let known = self.deps.whisper.knows_recipient(&recipient).await;
                length::whisper_line(catalog, courier, text, known)
            }
        }
        .map_err(|room| Refusal::Reply(Outcome::Invalid, Reject::TooLong { room }))?;

        let limits = Limits::for_delivery(rat, delivery);
        let now = self.deps.clock.now_utc();
        if let Err(limited) = self
            .limiter
            .check(delivery, &limits, sender, &recipient, now)
        {
            let reject = match limited {
                Limited::SenderInterval => Reject::SenderInterval,
                Limited::SenderDaily => Reject::SenderDaily,
                Limited::RecipientHourly => Reject::RecipientHourly { login },
                Limited::ChatGlobal => Reject::ChatGlobal,
            };
            return Err(Refusal::Reply(Outcome::RateLimited, reject));
        }

        // Whisper delivery needs the recipient's slot and the sender's (for
        // the confirmation); chat delivery only the sender's.
        let cap = cap(rat);
        match delivery {
            Delivery::Whisper => {
                if self
                    .deps
                    .budget
                    .try_reserve(WhisperCaller::Rat, &[&recipient, sender], cap)
                    .is_err()
                {
                    // `reply` drops R9 silently if not even the sender fits.
                    return Err(Refusal::Reply(Outcome::Budget, Reject::Budget));
                }
            }
            Delivery::Chat => {
                if self
                    .deps
                    .budget
                    .try_reserve(WhisperCaller::Rat, &[sender], cap)
                    .is_err()
                {
                    debug!("Rat message dropped: whisper budget exhausted");
                    return Err(Refusal::Silent(Outcome::Budget));
                }
                match guard::screen(&self.deps.registry, &rat.guard_profile, text).await {
                    Ok(verdict) if !verdict.violation => {}
                    Ok(_) => {
                        return Err(Refusal::Reply(Outcome::GuardBlocked, Reject::GuardBlocked));
                    }
                    Err(_) => {
                        // `guard::screen` logged and marked its span.
                        return Err(Refusal::Reply(
                            Outcome::GuardError,
                            Reject::GuardUnavailable,
                        ));
                    }
                }
            }
        }

        let confirmation = match delivery {
            Delivery::Whisper => {
                match self.deps.whisper.send_whisper(&recipient, &line).await {
                    Ok(_) => {}
                    Err(WhisperError::Api { status, .. }) if status == StatusCode::BAD_REQUEST => {
                        debug!("Rat recipient refuses whispers from strangers");
                        return Err(Refusal::Reply(
                            Outcome::RecipientBlocksWhispers,
                            Reject::RecipientBlocks { login },
                        ));
                    }
                    Err(error) => {
                        crate::log_handled!(warn, error, "Rat whisper delivery failed");
                        return Err(Refusal::Reply(Outcome::TwitchError, Reject::TwitchError));
                    }
                }
                catalog.whisper_confirmed()
            }
            Delivery::Chat => {
                // `say` logged the failure.
                if !self.deps.chat.say(self.deps.channel.clone(), line).await {
                    return Err(Refusal::Reply(Outcome::TwitchError, Reject::TwitchError));
                }
                catalog.chat_confirmed()
            }
        };

        self.limiter
            .charge(delivery, sender, &recipient, self.deps.clock.now_utc());
        self.reply(rat, sender, &confirmation).await;
        Ok(())
    }

    /// Whisper `text` to the sender. Dropped silently (`debug`, no ids) when
    /// the whisper budget has no slot for them.
    async fn reply(&self, rat: &RatSettings, to: &str, text: &str) {
        if self
            .deps
            .budget
            .try_reserve(WhisperCaller::Rat, &[to], cap(rat))
            .is_err()
        {
            debug!("Rat reply dropped: whisper budget exhausted");
            return;
        }
        if let Err(error) = self.deps.whisper.send_whisper(to, text).await {
            crate::log_handled!(warn, error, "Rat reply whisper failed");
        }
    }

    /// `login`'s user id through the cache, then Helix. `Err` is a Twitch
    /// failure, already logged; it is not cached.
    async fn resolve(&mut self, login: &str) -> Result<Option<String>, ()> {
        let now = self.deps.clock.now_utc();
        if let Some((id, expires)) = self.cache.entries.get(login)
            && *expires > now
        {
            return Ok(id.clone());
        }
        let id = match self.deps.users.user_id_by_login(login).await {
            Ok(id) => id,
            Err(error) => {
                crate::log_handled!(warn, error, "Rat recipient lookup failed");
                return Err(());
            }
        };
        let entries = &mut self.cache.entries;
        entries.retain(|_, (_, expires)| *expires > now);
        if entries.len() >= CACHE_CAP {
            entries.clear();
        }
        let ttl = if id.is_some() { FOUND_TTL } else { UNKNOWN_TTL };
        entries.insert(login.to_owned(), (id.clone(), now + ttl));
        Ok(id)
    }
}

/// Why `deliver` stopped: reply with a rejection, or stay silent.
enum Refusal<'a> {
    Reply(Outcome, Reject<'a>),
    Silent(Outcome),
}

/// The Rat's share of the whisper budget; `0` means no share cap.
fn cap(rat: &RatSettings) -> Option<u32> {
    (rat.whisper_daily_cap > 0).then_some(rat.whisper_daily_cap)
}
