//! EventSub WebSocket client (ADR-0019): receives whispers to the bot.
//!
//! One session at a time: connect, wait for `session_welcome`, create the
//! subscriptions through Helix, then forward notifications until the socket
//! dies, the keepalive watchdog fires, or the subscription is revoked. A
//! `session_reconnect` opens the new socket and keeps reading the old one
//! until the new welcome arrives; subscriptions carry over, so there is no
//! resubscribe. Twitch may redeliver a notification, so message ids are
//! deduplicated across sessions.
//!
//! Anonymity (ADR-0018): no log line carries a frame, an event, or any field
//! of an [`InboundWhisper`].

mod messages;

#[cfg(test)]
mod tests;

use std::{
    collections::VecDeque,
    convert::Infallible,
    fmt,
    future::Future,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use async_trait::async_trait;
use eyre::{Report, WrapErr as _, eyre};
use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::json;
use tokio::{net::TcpStream, sync::mpsc, time::Instant};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{self, Message},
};
use tracing::{debug, info, warn};
use twitch_irc::login::LoginCredentials;

use self::messages::{Event, Frame, WHISPER_SUBSCRIPTION};
use crate::{
    lifecycle::Lifecycle,
    util::{APP_USER_AGENT, truncate_response},
};
use twitch_1337_outbound::SendTraced as _;

pub const EVENTSUB_WS_URL: &str = "wss://eventsub.wss.twitch.tv/ws";
pub const HELIX_BASE_URL: &str = "https://api.twitch.tv";

/// Notification ids remembered for redelivery dedupe.
const SEEN_CAPACITY: usize = 100;
/// Longest Helix error body kept in a log line.
const ERROR_BODY_CHARS: usize = 200;

type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// One whisper to the bot. `Debug` is hand-written and prints NO field values
/// (ADR-0018: sender id/login and text must never reach logs).
#[derive(Clone)]
pub struct InboundWhisper {
    pub from_user_id: String,
    pub from_login: String,
    pub text: String,
    pub whisper_id: String,
}

impl fmt::Debug for InboundWhisper {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InboundWhisper").finish_non_exhaustive()
    }
}

#[async_trait]
pub trait WhisperInbox: Send + Sync {
    /// Runs until `lifecycle` is cancelled, forwarding every whisper to `tx`.
    /// Connection/subscription failures are handled inside (warn + backoff
    /// + reconnect); it returns only on cancellation (or when `tx` is closed).
    async fn run(&self, tx: mpsc::Sender<InboundWhisper>, lifecycle: Lifecycle);
    /// Whether a session is up with the whisper subscription active.
    fn connected(&self) -> bool;
}

/// Reconnect and watchdog timings; tests shrink them.
#[derive(Debug, Clone, Copy)]
struct Timing {
    /// First delay after a failed or lost session; doubles per failure.
    initial_backoff: Duration,
    max_backoff: Duration,
    /// Delay after Helix refused the subscription (a 4xx or no token).
    refused_backoff: Duration,
    /// Slack on top of the session's `keepalive_timeout_seconds`.
    keepalive_grace: Duration,
    /// Silence allowed before the first welcome and when a welcome names
    /// no keepalive.
    welcome_timeout: Duration,
    connect_timeout: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            initial_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(300),
            refused_backoff: Duration::from_secs(300),
            keepalive_grace: Duration::from_secs(5),
            welcome_timeout: Duration::from_secs(15),
            connect_timeout: Duration::from_secs(15),
        }
    }
}

pub struct EventSubClient<L: LoginCredentials> {
    http: reqwest::Client,
    credentials: L,
    client_id: String,
    bot_user_id: String,
    ws_url: String,
    helix_base: String,
    timing: Timing,
    connected: AtomicBool,
}

impl<L: LoginCredentials> EventSubClient<L> {
    pub fn new(credentials: L, client_id: String, bot_user_id: String) -> eyre::Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent(APP_USER_AGENT)
            .timeout(Duration::from_secs(15))
            .build()
            .wrap_err("failed to build EventSub HTTP client")?;
        Ok(Self {
            http,
            credentials,
            client_id,
            bot_user_id,
            ws_url: EVENTSUB_WS_URL.to_owned(),
            helix_base: HELIX_BASE_URL.to_owned(),
            timing: Timing::default(),
            connected: AtomicBool::new(false),
        })
    }

    /// Test seam: custom WebSocket URL and Helix base URL.
    pub fn with_endpoints(mut self, ws_url: String, helix_base: String) -> Self {
        self.ws_url = ws_url;
        self.helix_base = helix_base;
        self
    }

    #[cfg(test)]
    fn with_timing(mut self, timing: Timing) -> Self {
        self.timing = timing;
        self
    }
}

/// Why a session ended.
enum SessionEnd {
    Cancelled,
    ReceiverClosed,
    /// Connection failure, dead socket, watchdog, revocation, or a Helix
    /// error that may pass: retry with exponential backoff.
    Lost(Report),
    /// Helix refused the subscription: retry after `refused_backoff`.
    Refused(Report),
}

/// Which socket a frame came from during a `session_reconnect` handover.
#[derive(Clone, Copy)]
enum Source {
    Current,
    Pending,
}

/// Notification ids seen recently; Twitch may deliver one more than once.
#[derive(Default)]
struct SeenIds(VecDeque<String>);

impl SeenIds {
    /// Records `id`; false if it was already seen.
    fn insert(&mut self, id: String) -> bool {
        if self.0.contains(&id) {
            return false;
        }
        if self.0.len() == SEEN_CAPACITY {
            self.0.pop_front();
        }
        self.0.push_back(id);
        true
    }
}

/// `None` once `lifecycle` is cancelled, else the output of `fut`.
async fn until_cancelled<F: Future>(lifecycle: &Lifecycle, fut: F) -> Option<F::Output> {
    tokio::select! {
        biased;
        _ = lifecycle.wait_for_cancellation() => None,
        out = fut => Some(out),
    }
}

/// Next frame of an optional socket; never resolves for `None`.
async fn next_frame(stream: &mut Option<WsStream>) -> Option<Result<Message, tungstenite::Error>> {
    match stream {
        Some(stream) => stream.next().await,
        None => std::future::pending().await,
    }
}

impl<L> EventSubClient<L>
where
    L: LoginCredentials,
    L::Error: std::error::Error + Send + Sync + 'static,
{
    async fn connect(&self, url: &str, lifecycle: &Lifecycle) -> Result<WsStream, SessionEnd> {
        let connect = tokio::time::timeout(self.timing.connect_timeout, connect_async(url));
        match until_cancelled(lifecycle, connect).await {
            None => Err(SessionEnd::Cancelled),
            Some(Err(elapsed)) => Err(SessionEnd::Lost(
                Report::new(elapsed).wrap_err("EventSub connect timed out"),
            )),
            Some(Ok(Err(error))) => Err(SessionEnd::Lost(
                Report::new(error).wrap_err("EventSub connect failed"),
            )),
            Some(Ok(Ok((stream, _)))) => Ok(stream),
        }
    }

    /// Create the whisper subscription for `session_id`.
    async fn subscribe(&self, session_id: &str, lifecycle: &Lifecycle) -> Result<(), SessionEnd> {
        let credentials = until_cancelled(lifecycle, self.credentials.get_credentials())
            .await
            .ok_or(SessionEnd::Cancelled)?
            .wrap_err("failed to obtain Twitch credentials for EventSub")
            .map_err(SessionEnd::Lost)?;
        let token = credentials.token.ok_or_else(|| {
            SessionEnd::Refused(eyre!("no user access token for the EventSub subscription"))
        })?;

        let request = self
            .http
            .post(format!("{}/helix/eventsub/subscriptions", self.helix_base))
            .header("Client-Id", &self.client_id)
            .bearer_auth(token)
            .json(&json!({
                "type": WHISPER_SUBSCRIPTION,
                "version": "1",
                "condition": { "user_id": self.bot_user_id },
                "transport": { "method": "websocket", "session_id": session_id },
            }))
            .send_traced();
        let response = until_cancelled(lifecycle, request)
            .await
            .ok_or(SessionEnd::Cancelled)?
            .wrap_err("EventSub subscription request failed")
            .map_err(SessionEnd::Lost)?;

        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        let body = until_cancelled(lifecycle, response.text())
            .await
            .ok_or(SessionEnd::Cancelled)?
            .unwrap_or_default();
        let error = eyre!(
            "Helix answered {status} to the EventSub subscription: {}",
            truncate_response(&body, ERROR_BODY_CHARS)
        );
        Err(if status.is_client_error() {
            SessionEnd::Refused(error)
        } else {
            SessionEnd::Lost(error)
        })
    }

    /// Forward a notification unless it is a redelivery.
    async fn deliver(
        message_id: String,
        event: Event,
        seen: &mut SeenIds,
        tx: &mpsc::Sender<InboundWhisper>,
        lifecycle: &Lifecycle,
    ) -> Result<(), SessionEnd> {
        if !seen.insert(message_id) {
            debug!("Duplicate EventSub notification dropped");
            return Ok(());
        }
        match event {
            Event::Whisper(whisper) => until_cancelled(lifecycle, tx.send(whisper))
                .await
                .ok_or(SessionEnd::Cancelled)?
                .map_err(|_closed| SessionEnd::ReceiverClosed),
            Event::Unsupported(subscription_type) => {
                debug!(%subscription_type, "Unhandled EventSub notification dropped");
                Ok(())
            }
            Event::Malformed => {
                warn!("Malformed EventSub whisper notification dropped");
                Ok(())
            }
        }
    }

    /// One session: connect, subscribe on welcome, then forward
    /// notifications until it ends. Follows `session_reconnect` in place.
    async fn session(
        &self,
        tx: &mpsc::Sender<InboundWhisper>,
        lifecycle: &Lifecycle,
        seen: &mut SeenIds,
    ) -> Result<Infallible, SessionEnd> {
        let mut current = self.connect(&self.ws_url, lifecycle).await?;
        // The reconnect socket, read alongside `current` until its welcome.
        let mut pending: Option<WsStream> = None;
        let mut subscribed = false;
        let mut silence_limit = self.timing.welcome_timeout;
        let mut deadline = Instant::now() + silence_limit;

        loop {
            let (source, frame) = tokio::select! {
                biased;
                _ = lifecycle.wait_for_cancellation() => return Err(SessionEnd::Cancelled),
                () = tokio::time::sleep_until(deadline) => {
                    return Err(SessionEnd::Lost(eyre!(
                        "no EventSub message for {silence_limit:?}"
                    )));
                }
                frame = current.next() => (Source::Current, frame),
                frame = next_frame(&mut pending) => (Source::Pending, frame),
            };
            let message = match frame {
                Some(Ok(message)) => message,
                Some(Err(error)) => {
                    return Err(SessionEnd::Lost(
                        Report::new(error).wrap_err("EventSub socket read failed"),
                    ));
                }
                None => return Err(SessionEnd::Lost(eyre!("EventSub socket ended"))),
            };
            deadline = Instant::now() + silence_limit;

            let text = match message {
                Message::Text(text) => text,
                Message::Ping(payload) => {
                    let socket = match source {
                        Source::Current => Some(&mut current),
                        Source::Pending => pending.as_mut(),
                    };
                    if let Some(socket) = socket {
                        until_cancelled(lifecycle, socket.send(Message::Pong(payload)))
                            .await
                            .ok_or(SessionEnd::Cancelled)?
                            .wrap_err("EventSub pong failed")
                            .map_err(SessionEnd::Lost)?;
                    }
                    continue;
                }
                Message::Close(frame) => {
                    let code = frame.map(|frame| u16::from(frame.code));
                    return Err(SessionEnd::Lost(eyre!(
                        "EventSub closed the socket (code {code:?})"
                    )));
                }
                Message::Binary(_) | Message::Pong(_) | Message::Frame(_) => continue,
            };
            let frame = match messages::parse(&text) {
                Ok(frame) => frame,
                Err(error) => {
                    crate::log_handled!(warn, error, "Undecodable EventSub message dropped");
                    continue;
                }
            };

            match frame {
                Frame::Welcome {
                    session_id,
                    keepalive,
                } => {
                    silence_limit = keepalive.map_or(self.timing.welcome_timeout, |keepalive| {
                        keepalive + self.timing.keepalive_grace
                    });
                    deadline = Instant::now() + silence_limit;
                    match source {
                        Source::Pending => {
                            // The handover is complete; dropping the old
                            // socket closes it. Subscriptions carry over.
                            if let Some(next) = pending.take() {
                                current = next;
                            }
                            debug!("EventSub session handed over");
                        }
                        Source::Current if !subscribed => {
                            self.subscribe(&session_id, lifecycle).await?;
                            subscribed = true;
                            if !self.connected.swap(true, Ordering::SeqCst) {
                                info!("EventSub connected; whisper subscription active");
                            }
                        }
                        Source::Current => debug!("Repeated EventSub welcome ignored"),
                    }
                }
                Frame::Keepalive => {}
                Frame::Notification { message_id, event } => {
                    Self::deliver(message_id, event, seen, tx, lifecycle).await?;
                }
                Frame::Reconnect { url } => {
                    if pending.is_none() {
                        debug!("EventSub requested a reconnect");
                        pending = Some(self.connect(&url, lifecycle).await?);
                    }
                }
                Frame::Revocation {
                    subscription_type,
                    status,
                } => {
                    return Err(SessionEnd::Lost(eyre!(
                        "EventSub revoked the {subscription_type} subscription: {status}"
                    )));
                }
                Frame::Unknown { message_type } => {
                    debug!(%message_type, "Unhandled EventSub message dropped");
                }
            }
        }
    }
}

#[async_trait]
impl<L> WhisperInbox for EventSubClient<L>
where
    L: LoginCredentials,
    L::Error: std::error::Error + Send + Sync + 'static,
{
    async fn run(&self, tx: mpsc::Sender<InboundWhisper>, lifecycle: Lifecycle) {
        let mut seen = SeenIds::default();
        let mut backoff = self.timing.initial_backoff;
        // Repeated refusals warn once, until a session comes up again.
        let mut refused = false;

        loop {
            // Two sockets and a connect live in one session: box it once.
            let Err(end) = Box::pin(self.session(&tx, &lifecycle, &mut seen)).await;
            let was_connected = self.connected.swap(false, Ordering::SeqCst);
            if was_connected {
                backoff = self.timing.initial_backoff;
                refused = false;
            }
            let delay = match end {
                SessionEnd::Cancelled | SessionEnd::ReceiverClosed => return,
                SessionEnd::Lost(error) => {
                    let delay = backoff;
                    backoff = (backoff * 2).min(self.timing.max_backoff);
                    if was_connected {
                        crate::log_handled!(
                            warn,
                            error,
                            retry_secs = delay.as_secs(),
                            "EventSub whisper inbox lost; reconnecting"
                        );
                    } else {
                        crate::log_handled!(
                            warn,
                            error,
                            retry_secs = delay.as_secs(),
                            "EventSub connection failed; retrying"
                        );
                    }
                    delay
                }
                SessionEnd::Refused(error) => {
                    let delay = self.timing.refused_backoff;
                    if refused {
                        debug!(
                            ?error,
                            retry_secs = delay.as_secs(),
                            "EventSub whisper subscription still refused"
                        );
                    } else {
                        crate::log_handled!(
                            warn,
                            error,
                            retry_secs = delay.as_secs(),
                            "EventSub whisper subscription refused; whispers are not received"
                        );
                    }
                    refused = true;
                    delay
                }
            };
            if until_cancelled(&lifecycle, tokio::time::sleep(delay))
                .await
                .is_none()
            {
                return;
            }
        }
    }

    fn connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }
}
