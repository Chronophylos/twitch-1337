//! Single sanitizing wrapper around outbound chat sends.
//!
//! Every PRIVMSG the bot emits goes through [`ChatSender`]. The sanitizer
//! strips control characters (so a stray `\r\n` cannot split the IRC line)
//! and collapses the resulting whitespace runs. Non-agent chat is also
//! byte-clamped below Twitch's 500-byte limit with a `…` suffix when
//! truncated. Agent replies skip that byte clamp (see
//! [`ChatSender::reply_no_byte_clamp`]).
//! Send errors are logged, not propagated: a chat hiccup must not abort the
//! caller's task. [`ChatSender::say`] and [`ChatSender::reply_no_byte_clamp`]
//! return whether the line was handed to IRC.
//!
//! What [`ChatSender::say`] and [`ChatSender::reply`] post in the main channel
//! also enters the Chat History as a Utility line (see [`UtilityLog`]).
//!
//! A [capturing](ChatSender::capturing) sender hands replies to its receiver
//! instead of chat, for commands Aurora runs for a viewer (ADR-0026).

use std::sync::Arc;

use tokio::sync::mpsc;
use tracing::{error, warn};
use twitch_irc::{
    TwitchIRCClient, login::LoginCredentials, message::PrivmsgMessage, transport::Transport,
};

use crate::{ai::chat_history::ChatHistory, twitch::mouth::Agent};

/// Maximum byte length of the post-sanitize payload. Twitch enforces a
/// 500-byte PRIVMSG limit; the 480-byte ceiling leaves headroom for IRC
/// framing tags injected by `say_in_reply_to`.
pub const MAX_OUTBOUND_BYTES: usize = 480;

/// `TwitchIRCClient::say_in_reply_to` adds this after sanitization.
const REPLY_PREFIX: &str = ". ";

/// Strip control characters and collapse whitespace runs. Does not trim
/// leading/trailing whitespace and does not length-clamp — callers that
/// need the 480-byte IRC ceiling go through [`sanitize_outbound`].
///
/// Idempotent. Agent replies use this plus a 490-character clamp so a
/// 490-character ASCII line is not cut by the byte ceiling.
pub fn collapse_control_and_whitespace(input: &str) -> String {
    let mut collapsed = String::with_capacity(input.len());
    let mut prev_space = false;
    for ch in input.chars() {
        let is_space = ch.is_whitespace() || ch.is_control();
        if is_space {
            if !prev_space {
                collapsed.push(' ');
            }
            prev_space = true;
        } else {
            collapsed.push(ch);
            prev_space = false;
        }
    }
    collapsed
}

/// Whether `input` passes [`sanitize_outbound`] without the `…` clamp:
/// after control/whitespace collapse it fits [`MAX_OUTBOUND_BYTES`].
/// Replies additionally need [`fits_outbound_reply`] to reserve their prefix.
pub fn fits_outbound(input: &str) -> bool {
    collapse_control_and_whitespace(input).len() <= MAX_OUTBOUND_BYTES
}

/// Whether `input` passes [`ChatSender::reply`] without the `…` clamp or
/// exceeding [`MAX_OUTBOUND_BYTES`] after `say_in_reply_to` adds its prefix.
pub fn fits_outbound_reply(input: &str) -> bool {
    collapse_control_and_whitespace(input).len() + REPLY_PREFIX.len() <= MAX_OUTBOUND_BYTES
}

/// Strip control characters, collapse whitespace runs, and byte-clamp to
/// [`MAX_OUTBOUND_BYTES`] with a `…` (U+2026) suffix on truncation.
///
/// Idempotent: `sanitize_outbound(sanitize_outbound(x)) == sanitize_outbound(x)`.
/// Always truncates on a UTF-8 char boundary. Does not trim leading/trailing
/// whitespace — callers handle that semantically; only collapse is performed here.
pub fn sanitize_outbound(input: &str) -> String {
    let collapsed = collapse_control_and_whitespace(input);

    if collapsed.len() <= MAX_OUTBOUND_BYTES {
        return collapsed;
    }

    // Truncate on a char boundary, reserving 3 bytes for the U+2026 ellipsis.
    const ELLIPSIS: char = '…';
    let ellipsis_len = ELLIPSIS.len_utf8();
    let budget = MAX_OUTBOUND_BYTES - ellipsis_len;

    let mut end = 0;
    for (idx, ch) in collapsed.char_indices() {
        let next = idx + ch.len_utf8();
        if next > budget {
            break;
        }
        end = next;
    }

    let mut out = String::with_capacity(end + ellipsis_len);
    out.push_str(&collapsed[..end]);
    out.push(ELLIPSIS);
    out
}

/// Where the main channel's Utility lines are recorded. An entry holds only
/// the public text, never who caused it (ADR-0018).
pub struct UtilityLog {
    pub history: ChatHistory,
    /// Main channel login. Lines for any other channel are not recorded.
    pub channel: String,
    /// The utility account's login.
    pub login: String,
}

impl UtilityLog {
    pub(crate) async fn record(&self, text: String) {
        let mut history = self.history.lock().await;
        history.push_bot(self.login.as_str(), text, Agent::Utility);
    }
}

/// What a command run through a capturing [`ChatSender`] did with its answer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CapturedOutput {
    /// A reply that was kept out of chat.
    Reply(String),
    /// A line posted to the channel, e.g. a ping's mentions.
    Posted(String),
    /// A line meant for the channel that IRC did not take.
    PostFailed,
}

/// The message to answer, for work that another task finishes. Carries the
/// capture along, which stays open until every holder is dropped.
pub struct ReplyTo {
    pub privmsg: PrivmsgMessage,
    capture: Option<mpsc::UnboundedSender<CapturedOutput>>,
}

/// Sanitizing wrapper around [`TwitchIRCClient`]. The only chat-send API
/// the rest of the bot is allowed to call.
pub struct ChatSender<T, L>
where
    T: Transport,
    L: LoginCredentials,
{
    client: Arc<TwitchIRCClient<T, L>>,
    log: Option<Arc<UtilityLog>>,
    capture: Option<mpsc::UnboundedSender<CapturedOutput>>,
}

impl<T, L> ChatSender<T, L>
where
    T: Transport,
    L: LoginCredentials,
{
    /// `log` is `None` when there is no Chat History to record into.
    pub fn new(client: Arc<TwitchIRCClient<T, L>>, log: Option<UtilityLog>) -> Arc<Self> {
        Arc::new(Self {
            client,
            log: log.map(Arc::new),
            capture: None,
        })
    }

    /// The log and text to record once `cleaned` has been sent to `channel`.
    fn history_line(&self, channel: &str, cleaned: &str) -> Option<(&UtilityLog, String)> {
        let log = self.log.as_deref()?;
        let text = cleaned.trim();
        if text.is_empty() || !log.channel.eq_ignore_ascii_case(channel) {
            return None;
        }
        Some((log, text.to_owned()))
    }

    /// A sender for one command run whose replies go to the returned receiver.
    /// [`Self::say`] still posts. The receiver ends once the command and
    /// everything it handed a [`ReplyTo`] to are done; replies after the
    /// receiver is closed go to chat, so none is lost.
    pub fn capturing(&self) -> (Arc<Self>, mpsc::UnboundedReceiver<CapturedOutput>) {
        let (capture, captured) = mpsc::unbounded_channel();
        (self.with_capture(Some(capture)), captured)
    }

    fn with_capture(&self, capture: Option<mpsc::UnboundedSender<CapturedOutput>>) -> Arc<Self> {
        Arc::new(Self {
            client: self.client.clone(),
            log: self.log.clone(),
            capture,
        })
    }

    /// Hand the answer to `privmsg` to another task.
    pub fn reply_to(&self, privmsg: &PrivmsgMessage) -> ReplyTo {
        ReplyTo {
            privmsg: privmsg.clone(),
            capture: self.capture.clone(),
        }
    }

    /// The sender that answers `reply_to` where its command was started.
    pub fn answering(&self, reply_to: &ReplyTo) -> Arc<Self> {
        self.with_capture(reply_to.capture.clone())
    }

    /// `false` when nobody captures this sender's output (any more).
    fn record(&self, output: CapturedOutput) -> bool {
        self.capture
            .as_ref()
            .is_some_and(|capture| capture.send(output).is_ok())
    }

    /// Send `message` as a PRIVMSG to `channel`. Sanitizes the payload,
    /// drops empty results, and logs (does not propagate) IRC send errors.
    ///
    /// Returns whether the line was handed to IRC, so the Rat only confirms
    /// and charges a delivery that chat could have seen.
    pub async fn say(&self, channel: String, message: impl Into<String>) -> bool {
        let cleaned = sanitize_outbound(&message.into());
        if cleaned.is_empty() {
            warn!(%channel, "outbound message empty after sanitize, dropping");
            return false;
        }
        let line = self.history_line(&channel, &cleaned);
        let posted = self.capture.is_some().then(|| cleaned.clone());
        if let Err(error) = self.client.say(channel, cleaned).await {
            error!(?error, "chat send failed");
            self.record(CapturedOutput::PostFailed);
            return false;
        }
        if let Some((log, text)) = line {
            log.record(text).await;
        }
        if let Some(line) = posted {
            self.record(CapturedOutput::Posted(line));
        }
        true
    }

    /// Reply to `privmsg` with `message`. Sanitizes the payload, drops empty
    /// results, and logs (does not propagate) IRC send errors.
    pub async fn reply(&self, privmsg: &PrivmsgMessage, message: impl Into<String>) {
        let cleaned = sanitize_outbound(&message.into());
        if self.capture.is_some()
            && !cleaned.is_empty()
            && self.record(CapturedOutput::Reply(cleaned.clone()))
        {
            return;
        }
        let line = self.history_line(&privmsg.channel_login, &cleaned);
        if self.send_reply(privmsg, cleaned).await
            && let Some((log, text)) = line
        {
            log.record(text).await;
        }
    }

    /// Like [`Self::reply`], but skips the 480-byte clamp. Agent replies are
    /// character-clamped to 490 before they reach here; applying the byte
    /// ceiling would cut a 490-character ASCII line. A 490-character
    /// multibyte line can still exceed IRC's 500-byte PRIVMSG limit — that
    /// is the trade-off issue #417 accepted so Helix and IRC share one
    /// character policy.
    ///
    /// Returns whether the line was handed to IRC, so agent replies are only
    /// recorded as speech when chat could have seen them. Not recorded here:
    /// `TurnRunner::record_reply` does that, as the agent's own line.
    pub async fn reply_no_byte_clamp(
        &self,
        privmsg: &PrivmsgMessage,
        message: impl Into<String>,
    ) -> bool {
        self.send_reply(privmsg, collapse_control_and_whitespace(&message.into()))
            .await
    }

    /// Like [`Self::say`], but without the clamp and the history line, for an
    /// agent that speaks as Utility: see [`Self::reply_no_byte_clamp`].
    pub async fn say_no_byte_clamp(&self, channel: String, message: &str) -> bool {
        let cleaned = collapse_control_and_whitespace(message);
        if let Err(error) = self.client.say(channel, cleaned).await {
            error!(?error, "chat send failed");
            return false;
        }
        true
    }

    /// Whether Twitch has us in `channel` right now. Not while the connection is
    /// down or being restored.
    pub async fn is_joined(&self, channel: String) -> bool {
        let (_, joined) = self.client.get_channel_status(channel).await;
        joined
    }

    async fn send_reply(&self, privmsg: &PrivmsgMessage, cleaned: String) -> bool {
        if cleaned.is_empty() {
            warn!(channel = %privmsg.channel_login, "outbound reply empty after sanitize, dropping");
            return false;
        }
        if let Err(error) = self.client.say_in_reply_to(privmsg, cleaned).await {
            error!(?error, "chat reply failed");
            return false;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_runs_collapse_to_single_space() {
        assert_eq!(sanitize_outbound("line1\r\nline2"), "line1 line2");
        assert_eq!(sanitize_outbound("a\rb\nc"), "a b c");
        // No trim — left to callers.
        assert_eq!(sanitize_outbound("\0\0\0"), " ");
    }

    #[test]
    fn multibyte_input_clamped_on_char_boundary() {
        // "ä" is 2 bytes UTF-8; 300 of them = 600 bytes. The real check is
        // that slicing inside a multibyte char doesn't panic.
        let input: String = "ä".repeat(300);
        let out = sanitize_outbound(&input);
        assert!(out.len() <= MAX_OUTBOUND_BYTES);
        assert!(out.ends_with('…'));
    }

    #[test]
    fn collapse_does_not_byte_clamp() {
        // Agent replies need the control-char strip without the 480-byte
        // ceiling; a 490-character ASCII line must survive this step.
        let input = "a".repeat(600);
        let out = collapse_control_and_whitespace(&input);
        assert_eq!(out, input);
    }

    #[test]
    fn reply_fit_reserves_say_in_reply_to_prefix() {
        let exact = "a".repeat(MAX_OUTBOUND_BYTES - REPLY_PREFIX.len());
        assert!(fits_outbound(&exact));
        assert!(fits_outbound_reply(&exact));

        let over = format!("{exact}a");
        assert!(fits_outbound(&over));
        assert!(!fits_outbound_reply(&over));
    }

    #[test]
    fn fits_outbound_matches_the_clamp() {
        let exact = "a".repeat(MAX_OUTBOUND_BYTES);
        assert!(fits_outbound(&exact));
        assert_eq!(sanitize_outbound(&exact), exact);

        let over = "a".repeat(MAX_OUTBOUND_BYTES + 1);
        assert!(!fits_outbound(&over));
        let clamped = sanitize_outbound(&over);
        assert_eq!(clamped.len(), MAX_OUTBOUND_BYTES);
        assert!(clamped.ends_with('…'));

        // Measured after collapse, like the send path: a whitespace run
        // that collapses to one space brings the line back under the limit.
        let collapsible = format!("{}\r\n\r\n", "a".repeat(MAX_OUTBOUND_BYTES - 1));
        assert!(fits_outbound(&collapsible));
    }
}
