use std::collections::VecDeque;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use twitch_1337_outbound::SendTraced as _;

fn default_base_url() -> String {
    "https://logs.zonian.dev".to_string()
}

fn default_threshold() -> f64 {
    0.5
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct HistoryPrefillConfig {
    #[serde(default = "default_base_url")]
    pub base_url: String,
    #[serde(default = "default_threshold")]
    pub threshold: f64,
}

impl From<&crate::settings::ai::AiChatLogs> for HistoryPrefillConfig {
    fn from(p: &crate::settings::ai::AiChatLogs) -> Self {
        Self {
            base_url: p.base_url.clone(),
            threshold: p.prefill_threshold,
        }
    }
}

#[derive(Deserialize)]
struct LogResponse {
    messages: Vec<LogMessage>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LogMessage {
    display_name: String,
    text: String,
    timestamp: Timestamp,
    #[serde(default)]
    tags: LogTags,
}

#[derive(Deserialize, Default)]
struct LogTags {
    #[serde(rename = "user-id")]
    user_id: Option<String>,
    #[serde(rename = "reply-parent-display-name")]
    reply_to: Option<String>,
}

/// One chat line recovered from the log service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefilledMessage {
    pub login: String,
    pub display_name: String,
    pub user_id: Option<String>,
    /// Display name of the replied-to author. Twitch puts `@name ` in front of
    /// a reply's text.
    pub reply_to: Option<String>,
    pub text: String,
    pub timestamp: Timestamp,
}

impl From<LogMessage> for PrefilledMessage {
    fn from(msg: LogMessage) -> Self {
        // The service sends no login. An ASCII display name is the login in
        // other casing; a localized one is not, so that line gets no id: an
        // id would stamp the wrong login on the sender's Character Sheet.
        let login = msg.display_name.to_ascii_lowercase();
        let is_login = crate::ping::is_valid_twitch_login(&login);
        Self {
            login,
            display_name: msg.display_name,
            user_id: msg.tags.user_id.filter(|_| is_login),
            reply_to: msg.tags.reply_to,
            text: msg.text,
            timestamp: msg.timestamp,
        }
    }
}

/// Fetch messages for a specific date from the rustlog API.
///
/// Returns messages in chronological order (oldest first).
/// On any error, logs a warning and returns an empty Vec.
async fn fetch_messages_for_date(
    http: &reqwest::Client,
    base_url: &str,
    channel: &str,
    date: jiff::civil::Date,
    limit: usize,
) -> Vec<PrefilledMessage> {
    let url = format!(
        "{}/channel/{}/{}/{}/{}?jsonBasic=1&limit={}&reverse=1",
        base_url.trim_end_matches('/'),
        channel,
        date.year(),
        date.month(),
        date.day(),
        limit,
    );

    debug!(url = %url, "Fetching chat history");

    let response = match http.get(&url).send_traced().await {
        Ok(resp) => resp,
        Err(e) => {
            crate::log_handled!(warn, e, url = %url, "Failed to fetch chat history");
            return Vec::new();
        }
    };

    if !response.status().is_success() {
        warn!(
            status = %response.status(),
            url = %url,
            "Chat history API returned non-success status"
        );
        return Vec::new();
    }

    let body = match response.bytes().await {
        Ok(body) => body,
        Err(e) => {
            crate::log_handled!(warn, e, url = %url, "Failed to read chat history response");
            return Vec::new();
        }
    };
    let log_response: LogResponse = match serde_json::from_slice(&body) {
        Ok(parsed) => parsed,
        Err(e) => {
            crate::log_handled!(warn, e, url = %url, "Failed to parse chat history response");
            return Vec::new();
        }
    };

    // API returns newest-first with reverse=1, so reverse to get chronological order.
    log_response
        .messages
        .into_iter()
        .rev()
        .map(PrefilledMessage::from)
        .collect()
}

/// Prefill the chat history buffer by fetching recent messages from a rustlog-compatible API.
///
/// Fetches today's messages. If the count is below `config.threshold * history_length`,
/// also fetches yesterday's messages. Returns at most `history_length` messages in
/// chronological order.
///
/// On any failure, logs a warning and returns what it has (or an empty buffer).
pub async fn prefill_chat_history(
    channel: &str,
    history_length: usize,
    config: &HistoryPrefillConfig,
) -> VecDeque<PrefilledMessage> {
    // The log service is third-party: never follow its redirects (rustlog
    // answers the day URL directly), so it cannot point the bot at an
    // internal host.
    let http = match twitch_1337_outbound::client().build() {
        Ok(client) => client,
        Err(e) => {
            crate::log_handled!(warn, e, "Failed to create HTTP client for history prefill");
            return VecDeque::with_capacity(history_length);
        }
    };

    let now = crate::util::to_berlin(Timestamp::now());
    let today = now.date();
    #[expect(
        clippy::expect_used,
        reason = "yesterday underflows only at jiff's minimum date"
    )]
    let yesterday = today.yesterday().expect("valid prev day");

    // Fetch today's messages
    let today_messages =
        fetch_messages_for_date(&http, &config.base_url, channel, today, history_length).await;

    let threshold_count = (config.threshold * history_length as f64).ceil() as usize;
    let today_count = today_messages.len();

    // If today has fewer messages than the threshold, also fetch yesterday
    let mut all_messages = if today_count < threshold_count {
        debug!(
            today_count,
            threshold_count, "Today's messages below threshold, fetching yesterday"
        );
        let yesterday_messages =
            fetch_messages_for_date(&http, &config.base_url, channel, yesterday, history_length)
                .await;

        let mut combined = yesterday_messages;
        combined.extend(today_messages);
        combined
    } else {
        today_messages
    };

    // Take only the last history_length messages
    if all_messages.len() > history_length {
        all_messages.drain(..all_messages.len() - history_length);
    }

    let count = all_messages.len();
    info!(count, "Prefilled chat history buffer");

    VecDeque::from(all_messages)
}

#[cfg(test)]
mod tests {
    use wiremock::matchers::{method, path, path_regex};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn config(base_url: String) -> HistoryPrefillConfig {
        HistoryPrefillConfig {
            base_url,
            threshold: 0.0,
        }
    }

    #[tokio::test]
    async fn redirect_from_log_service_is_not_followed() {
        crate::install_crypto_provider();
        let internal = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/internal/status"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "messages": [{
                    "displayName": "internal_host",
                    "text": "leaked",
                    "timestamp": "2026-12-22T14:54:52.619Z",
                }]
            })))
            .expect(0)
            .mount(&internal)
            .await;
        let logs = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path_regex("^/channel/"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("Location", format!("{}/internal/status", internal.uri())),
            )
            .mount(&logs)
            .await;

        let rows = prefill_chat_history("somechannel", 10, &config(logs.uri())).await;
        assert!(rows.is_empty(), "{rows:?}");
        // `expect(0)` on `internal` is verified when it drops.
    }

    /// A thin today tops up from yesterday; the result is chronological and
    /// keeps only the newest `history_length` lines. Lines are long enough
    /// that a normal day page is several KiB.
    #[tokio::test]
    async fn thin_day_is_topped_up_from_yesterday_and_capped() {
        crate::install_crypto_provider();
        let logs = MockServer::start().await;
        let today = crate::util::to_berlin(Timestamp::now()).date();
        let day_path = |d: jiff::civil::Date| {
            format!(
                "/channel/somechannel/{}/{}/{}",
                d.year(),
                d.month(),
                d.day()
            )
        };
        // rustlog answers newest-first with `reverse=1`.
        let page = |names: [&str; 3]| {
            let messages: Vec<_> = names
                .iter()
                .map(|n| {
                    serde_json::json!({
                        "displayName": n,
                        "text": "x".repeat(1200),
                        "timestamp": "2026-12-22T14:54:52.619Z",
                    })
                })
                .collect();
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "messages": messages }))
        };
        Mock::given(method("GET"))
            .and(path(day_path(today)))
            .respond_with(page(["t3", "t2", "t1"]))
            .mount(&logs)
            .await;
        Mock::given(method("GET"))
            .and(path(day_path(today.yesterday().unwrap())))
            .respond_with(page(["y3", "y2", "y1"]))
            .mount(&logs)
            .await;

        let cfg = HistoryPrefillConfig {
            base_url: logs.uri(),
            threshold: 1.0,
        };
        let rows = prefill_chat_history("somechannel", 4, &cfg).await;
        let names: Vec<_> = rows.iter().map(|m| m.login.as_str()).collect();
        assert_eq!(names, ["y3", "t1", "t2", "t3"]);
    }

    /// After a restart the recap must continue behind its bookmark. Lines
    /// stamped with the fetch time never matched it, so every restart
    /// summarized the same chat again.
    #[tokio::test]
    async fn recap_bookmark_survives_a_restart() {
        use crate::ai::chat_history::ChatHistoryBuffer;
        use crate::ai::recap::{LineFingerprint, RecapChannelLog, rebind_through_seq};

        crate::install_crypto_provider();
        let logs = MockServer::start().await;
        let line = |name: &str, text: &str, at: &str| {
            serde_json::json!({
                "displayName": name,
                "text": text,
                "timestamp": at,
                "tags": { "user-id": "60587167", "reply-parent-display-name": "Jan" },
            })
        };
        Mock::given(method("GET"))
            .and(path_regex("^/channel/"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "messages": [
                    line("Moom1500", "new", "2026-12-22T15:21:53.713Z"),
                    line("Bieberbutzeman", "recapped", "2026-12-22T15:21:31.799Z"),
                    line("Lesh", "old", "2026-12-22T15:21:16.531Z"),
                ]
            })))
            .mount(&logs)
            .await;

        let rows = prefill_chat_history("somechannel", 10, &config(logs.uri())).await;
        assert_eq!(rows[1].reply_to.as_deref(), Some("Jan"));
        let entries = ChatHistoryBuffer::from_prefill(
            crate::settings::test_handle(),
            rows,
            &crate::twitch::echo::EchoGuard::disabled(),
        )
        .snapshot();
        // What a live line leaves behind: IRC login and server timestamp.
        let at: Timestamp = "2026-12-22T15:21:31.799Z".parse().unwrap();
        let log = RecapChannelLog {
            notes: Vec::new(),
            through_ts: Some(at),
            through_fp: Some(LineFingerprint {
                timestamp: at,
                username: "bieberbutzeman".into(),
                text: "recapped".into(),
            }),
        };
        assert_eq!(rebind_through_seq(&log, &entries), 2);
        assert_eq!(entries[1].user_id.as_deref(), Some("60587167"));
    }
}
