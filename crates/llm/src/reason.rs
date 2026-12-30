//! Why a provider refused a request, in a form that may be logged.
//!
//! A provider can quote the chat it was sent, in its message and in its
//! metadata (`flagged_input`, `patterns`, `raw`). So this is an allowlist:
//!
//! - Codes, the parameter, the limit, the upstream's name and the wait are
//!   always kept. A code must look like one, so a sentence in its place is
//!   dropped.
//! - The message is kept only for statuses about the account, a limit or the
//!   model. The provider writes those before or without reading the input.
//! - The answer itself is only available through [`ProviderReason::answer`].
//!
//! The field names are OpenRouter's:
//! <https://openrouter.ai/docs/api_reference/errors-and-debugging.md>. Other
//! providers, plain text and broken JSON just give fewer fields.

use std::fmt;
use std::time::Duration;

use jiff::Timestamp;
use reqwest::header::HeaderMap;
use serde_json::Value;

use crate::util::{truncate_for_echo, without_base64};

const MAX_NAME: usize = 64;
const MAX_MESSAGE: usize = 300;
const MAX_ANSWER: usize = 2000;
/// Shorter keys only exist in tests, and would cut up normal words.
const MIN_KEY: usize = 8;

/// `Display` and `Debug` are the same `name=value` list and hold no chat.
#[derive(Default)]
pub struct ProviderReason {
    code: Option<String>,
    param: Option<String>,
    limit_source: Option<String>,
    error_type: Option<String>,
    blocked_by: Option<&'static str>,
    provider_name: Option<String>,
    provider_code: Option<String>,
    retry_after: Option<Duration>,
    should_retry: Option<bool>,
    message: Option<String>,
    answer: String,
}

impl ProviderReason {
    /// From an error answer. `api_key` is cut out wherever the provider
    /// repeats it.
    pub(crate) fn new(status: u16, headers: &HeaderMap, answer: &str, api_key: &str) -> Self {
        let body = serde_json::from_str(answer).unwrap_or_default();
        Self::from_json(status, headers, &body, &body["error"], answer, api_key)
    }

    /// `error` is the error object somewhere in `body`.
    pub(crate) fn from_json(
        status: u16,
        headers: &HeaderMap,
        body: &Value,
        error: &Value,
        answer: &str,
        api_key: &str,
    ) -> Self {
        // As it is, and as JSON writes it, with `/` escaped or not.
        let key_json = Value::from(api_key).to_string();
        let key_json = key_json.trim_matches('"');
        let clean = |text: &str| {
            if api_key.len() < MIN_KEY {
                return text.to_owned();
            }
            text.replace(api_key, "<key>")
                .replace(key_json, "<key>")
                .replace(&key_json.replace('/', "\\/"), "<key>")
        };
        let code = |value: &Value| match value {
            Value::Number(number) => Some(number.to_string()),
            Value::String(text) => Some(clean(text)).filter(|text| is_code(text, "")),
            _ => None,
        };
        // Can be a path like `tools[3].function.parameters`.
        let param = |value: &Value| Some(clean(value.as_str()?)).filter(|text| is_code(text, "[]"));
        let text = |value: &Value, max| {
            let text = clean(value.as_str()?.trim());
            (!text.is_empty()).then(|| truncate_for_echo(&text, max))
        };
        let metadata = &error["metadata"];
        // The upstream's own answer. Its message can quote the request.
        let raw: Value = metadata["raw"]
            .as_str()
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or_default();
        let raw = &raw["error"];
        // `type` is where OpenAI and its clones put it.
        let error_type = code(&metadata["error_type"]).or_else(|| code(&error["type"]));
        // A missing image is named by its URL, which can come from chat.
        let about_input = error_type
            .as_ref()
            .is_some_and(|error_type| error_type.starts_with("image_"));
        let message = (matches!(status, 401 | 402 | 404 | 429) && !about_input)
            // Some providers send just a string.
            .then(|| text(&error["message"], MAX_MESSAGE).or_else(|| text(error, MAX_MESSAGE)))
            .flatten();
        Self {
            code: code(&error["code"]),
            param: param(&error["param"]).or_else(|| param(&raw["param"])),
            limit_source: code(&metadata["limit_source"]),
            error_type,
            // OpenRouter names neither of them, but only they have these.
            blocked_by: if metadata.get("flagged_input").is_some() {
                Some("moderation")
            } else if metadata.get("patterns").is_some() {
                Some("guardrail")
            } else {
                None
            },
            provider_name: text(&metadata["provider_name"], MAX_NAME)
                .or_else(|| text(&body["provider"], MAX_NAME)),
            provider_code: code(&metadata["provider_code"]).or_else(|| code(&raw["code"])),
            retry_after: retry_after(headers, metadata),
            should_retry: header(headers, "x-should-retry"),
            message,
            answer: truncate_for_echo(&without_base64(&clean(answer)), MAX_ANSWER),
        }
    }

    /// The provider's answer, which can quote the request. Never log it, and
    /// show it only when the request held no chat.
    pub fn answer(&self) -> &str {
        &self.answer
    }

    /// How long the provider wants no more requests, if it says so. Not limited,
    /// so an odd answer can mean years.
    pub fn retry_after(&self) -> Option<Duration> {
        self.retry_after
    }

    /// Whether the content of the prompt was refused, not the key or the
    /// account.
    pub fn is_content_block(&self) -> bool {
        self.blocked_by.is_some()
            || matches!(
                self.error_type.as_deref(),
                Some("content_policy_violation" | "refusal")
            )
    }

    /// Whether both are the same trouble. The wait and the message hold
    /// numbers that change. OpenRouter may try another upstream each time, so
    /// it only counts whether there was one.
    pub(crate) fn is_same(&self, other: &Self) -> bool {
        let from_upstream =
            |reason: &Self| reason.provider_name.is_some() || reason.provider_code.is_some();
        self.code == other.code
            && self.param == other.param
            && self.limit_source == other.limit_source
            && self.error_type == other.error_type
            && self.blocked_by == other.blocked_by
            && from_upstream(self) == from_upstream(other)
    }
}

/// An error in our own words.
impl From<String> for ProviderReason {
    fn from(message: String) -> Self {
        Self {
            message: Some(message),
            ..Self::default()
        }
    }
}

/// `also` are characters it may hold besides those of a normal code.
fn is_code(text: &str, also: &str) -> bool {
    (1..=MAX_NAME).contains(&text.len())
        && text.bytes().all(|b| {
            b.is_ascii_alphanumeric() || b"_-.".contains(&b) || also.as_bytes().contains(&b)
        })
}

fn header<T: std::str::FromStr>(headers: &HeaderMap, name: &str) -> Option<T> {
    headers.get(name)?.to_str().ok()?.trim().parse().ok()
}

/// `Retry-After` in seconds, else the time until `X-RateLimit-Reset` (Unix
/// milliseconds) or until a spent budget resets.
fn retry_after(headers: &HeaderMap, metadata: &Value) -> Option<Duration> {
    if let Some(seconds) = header(headers, "retry-after") {
        return Duration::try_from_secs_f64(seconds).ok();
    }
    let reset = match header(headers, "x-ratelimit-reset") {
        Some(millis) => Timestamp::from_millisecond(millis).ok()?,
        None => metadata["resets_at"].as_str()?.parse().ok()?,
    };
    // Negative, so none, for providers that send seconds in this header.
    reset.duration_since(Timestamp::now()).try_into().ok()
}

impl fmt::Display for ProviderReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // `Debug` of a string escapes quotes and control characters.
        let quoted = |text: &Option<String>| text.as_ref().map(|text| format!("{text:?}"));
        // Not `code`: the log redacts the value of that name.
        let fields = [
            ("error_code", self.code.clone()),
            ("param", self.param.clone()),
            ("limit_source", self.limit_source.clone()),
            ("error_type", self.error_type.clone()),
            ("blocked_by", self.blocked_by.map(str::to_owned)),
            ("provider_name", quoted(&self.provider_name)),
            ("provider_code", self.provider_code.clone()),
            (
                "retry_after_secs",
                self.retry_after
                    .map(|wait| wait.as_secs_f64().ceil().to_string()),
            ),
            ("should_retry", self.should_retry.map(|b| b.to_string())),
            ("message", quoted(&self.message)),
        ];
        let known: Vec<_> = fields
            .into_iter()
            .filter_map(|(name, value)| Some(format!("{name}={}", value?)))
            .collect();
        if known.is_empty() {
            return f.write_str("no reason given");
        }
        f.write_str(&known.join(" "))
    }
}

impl fmt::Debug for ProviderReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    use serde_json::json;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::decision::{DecisionRequest, StatePart, decide};
    use crate::{
        ChatCompletionRequest, LlmClient as _, LlmError, Message, OpenAiClient,
        ToolChatCompletionRequest, TraceIds,
    };

    const CHAT: &str = "das geheimnis von bob";
    const KEY: &str = "sk-or-v1-0123456789abcdef";

    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<u8>>>);

    impl Write for Log {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(bytes)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// The error of a decision, a plain and a tool completion.
    async fn errors(response: ResponseTemplate) -> [LlmError; 3] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(response)
            .mount(&server)
            .await;
        // Installs the crypto provider that both clients need.
        rustls::crypto::aws_lc_rs::default_provider()
            .install_default()
            .ok();
        let decision = DecisionRequest {
            model: "m".into(),
            state: vec![StatePart::Text(CHAT.into())],
            questions: Default::default(),
        };
        let http = twitch_1337_outbound::client().build().unwrap();
        let limit = Duration::from_secs(5);
        let client = OpenAiClient::new(KEY, Some(&server.uri()), true, "open_router").unwrap();
        let chat = ChatCompletionRequest {
            model: "m".into(),
            messages: vec![Message::user(CHAT)],
            reasoning_effort: None,
            service_tier: None,
            trace: TraceIds::default(),
        };
        let tools = ToolChatCompletionRequest {
            model: "m".into(),
            messages: vec![Message::user(CHAT)],
            tools: vec![],
            reasoning_effort: None,
            service_tier: None,
            prior_rounds: vec![],
            tail_messages: vec![],
            required_tool: None,
            trace: TraceIds::default(),
        };
        [
            decide(&http, &server.uri(), Some(KEY), &decision, limit)
                .await
                .unwrap_err(),
            client.chat_completion(chat).await.unwrap_err(),
            client.chat_completion_with_tools(tools).await.unwrap_err(),
        ]
    }

    /// The bodies are from OpenRouter's documentation, with chat and the key
    /// added where a provider could repeat them.
    #[tokio::test]
    async fn the_log_has_the_reason_but_no_chat_and_no_key() {
        let error =
            |status, error| ResponseTemplate::new(status).set_body_json(json!({ "error": error }));
        let in_a_minute = Timestamp::now().as_millisecond() + 60_000;
        let cases = [
            (
                "new account",
                error(
                    429,
                    json!({
                        "code": 429,
                        "message": "Rate limit reached: new accounts are limited to 20 requests",
                        "metadata": {"limit_source": "openrouter_new_account"},
                    }),
                )
                .insert_header("X-RateLimit-Reset", in_a_minute.to_string()),
                429,
                vec![
                    "error_code=429 limit_source=openrouter_new_account",
                    "retry_after_secs=",
                    r#"message="Rate limit reached: new accounts are limited to 20 requests""#,
                ],
            ),
            (
                "guardrail limit, request too large",
                error(
                    429,
                    json!({"code": 429, "message": "Too many tokens", "metadata": {
                        "limit_source": "openrouter_guardrail_rate_limit",
                    }}),
                )
                .insert_header("X-Should-Retry", "false"),
                429,
                vec!["limit_source=openrouter_guardrail_rate_limit should_retry=false"],
            ),
            (
                "account",
                error(
                    429,
                    json!({"code": 429, "message": "Rate limit exceeded", "metadata": {
                        "error_type": "rate_limit_exceeded",
                    }}),
                )
                .insert_header("Retry-After", "42"),
                429,
                vec!["error_type=rate_limit_exceeded retry_after_secs=42"],
            ),
            (
                "upstream",
                error(
                    429,
                    json!({"code": 429, "message": "Provider returned error", "metadata": {
                        "error_type": "rate_limit_exceeded",
                        "provider_name": "Amazon\nBedrock",
                        "provider_code": "throttled",
                        "raw": format!("slow down: {CHAT}"),
                    }}),
                ),
                429,
                vec![
                    r#"error_type=rate_limit_exceeded provider_name="Amazon\nBedrock" provider_code=throttled"#,
                ],
            ),
            (
                "credits",
                error(
                    402,
                    json!({"code": 402, "message": "Insufficient credits", "metadata": {
                        "limit_source": "openrouter_credits",
                    }}),
                ),
                402,
                vec![r#"limit_source=openrouter_credits message="Insufficient credits""#],
            ),
            (
                "wrong key",
                error(
                    401,
                    json!({"code": 401, "message": format!("No such key: {KEY}")}),
                ),
                401,
                vec![r#"message="No such key: <key>""#],
            ),
            (
                "unknown model",
                error(
                    404,
                    json!({"code": 404, "message": "No endpoints found for a/b."}),
                ),
                404,
                vec![r#"error_code=404 message="No endpoints found for a/b.""#],
            ),
            (
                "image URL from chat",
                error(
                    404,
                    json!({"code": 404, "message": format!("not found: {CHAT}"), "metadata": {
                        "error_type": "image_not_found",
                    }}),
                ),
                404,
                vec!["error_type=image_not_found"],
            ),
            (
                "moderation",
                error(
                    403,
                    json!({"code": 403, "message": format!("flagged: {CHAT}"), "metadata": {
                        "reasons": [CHAT], "flagged_input": CHAT, "provider_name": "OpenAI",
                    }}),
                ),
                403,
                vec![r#"error_code=403 blocked_by=moderation provider_name="OpenAI""#],
            ),
            (
                "guardrail",
                error(
                    403,
                    json!({"code": 403, "message": "Request blocked", "metadata": {
                        "patterns": [CHAT],
                    }}),
                ),
                403,
                vec!["blocked_by=guardrail"],
            ),
            (
                "budget",
                error(
                    403,
                    json!({"code": 403, "message": "Budget limit exceeded", "metadata": {
                        "limit_source": "openrouter_key_limit",
                        "resets_at": "2999-01-01T00:00:00.000Z",
                    }}),
                ),
                403,
                vec!["limit_source=openrouter_key_limit retry_after_secs="],
            ),
            (
                "quoted input",
                error(
                    400,
                    json!({"code": CHAT, "type": "invalid_request_error", "message": CHAT}),
                ),
                400,
                vec!["status 400: error_type=invalid_request_error"],
            ),
            (
                "plain text",
                ResponseTemplate::new(429)
                    .set_body_string(CHAT)
                    .insert_header("Retry-After", "7"),
                429,
                vec!["status 429: retry_after_secs=7"],
            ),
            (
                "broken JSON",
                ResponseTemplate::new(502).set_body_string(format!(r#"{{"error": "{CHAT}"#)),
                502,
                vec!["status 502: no reason given"],
            ),
            (
                "inside a 200",
                ResponseTemplate::new(200).set_body_json(json!({
                    "id": "gen-1", "provider": "DeepInfra",
                    "error": {"code": 429, "message": "Rate limit exceeded"},
                })),
                429,
                vec![r#"error_code=429 provider_name="DeepInfra" message="Rate limit exceeded""#],
            ),
            (
                "inside a 200, on the choice",
                ResponseTemplate::new(200).set_body_json(json!({"choices": [{
                    "message": {"role": "assistant", "content": ""},
                    "finish_reason": "error",
                    "error": {"code": 502, "message": CHAT, "metadata": {
                        "error_type": "provider_unavailable",
                    }},
                }]})),
                502,
                vec!["error_code=502 error_type=provider_unavailable"],
            ),
        ];

        let log = Log::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(move || writer.clone())
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        for (name, response, want_status, reason) in cases {
            for error in errors(response).await {
                assert!(
                    matches!(error, LlmError::Provider { status, .. } if status == want_status),
                    "{name}: {error:?}"
                );
                // How our logs write an error, and how `eyre` writes a chain.
                tracing::warn!(?error, "{error}");
                for part in &reason {
                    assert!(error.to_string().contains(part), "{name}: {error}");
                }
            }
        }
        let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        assert!(log.contains("limit_source=openrouter_new_account"), "{log}");
        assert!(!log.contains("geheimnis"), "{log}");
        assert!(!log.contains(KEY), "{log}");
    }

    /// The log of a 400 names the parameter, also behind OpenRouter.
    #[test]
    fn a_wrong_parameter_is_named() {
        let raw = |error: Value| {
            json!({"code": 400, "message": "Provider returned error", "metadata": {
                "provider_name": "OpenAI", "raw": json!({"error": error}).to_string(),
            }})
        };
        for (error, logged) in [
            (
                json!({"code": "unsupported_value", "param": "reasoning_effort", "message": CHAT}),
                "error_code=unsupported_value param=reasoning_effort",
            ),
            (
                raw(json!({
                    "code": "invalid_schema", "param": "tools[3].function.parameters",
                    "message": CHAT,
                })),
                "error_code=400 param=tools[3].function.parameters provider_name=\"OpenAI\" \
                 provider_code=invalid_schema",
            ),
            (
                raw(json!({"code": CHAT, "param": CHAT})),
                "error_code=400 provider_name=\"OpenAI\"",
            ),
        ] {
            let answer = json!({ "error": error }).to_string();
            let reason = ProviderReason::new(400, &HeaderMap::new(), &answer, KEY);
            assert_eq!(reason.to_string(), logged);
        }
    }

    #[test]
    fn a_key_escaped_as_json_is_cut_out() {
        let key = "abc/def\"ghi/jkl";
        for escaped in [r#"abc/def\"ghi/jkl"#, r#"abc\/def\"ghi\/jkl"#] {
            let answer = format!(r#"{{"error": {{"message": "no {escaped}"}}}}"#);
            let reason = ProviderReason::new(401, &HeaderMap::new(), &answer, key);
            assert_eq!(reason.answer(), r#"{"error": {"message": "no <key>"}}"#);
            assert_eq!(reason.to_string(), r#"message="no <key>""#);
        }
    }

    #[test]
    fn an_error_that_is_a_string_is_the_message() {
        let answer = r#"{"error": "model 'x' not found"}"#;
        for (status, logged) in [
            (404, r#"message="model 'x' not found""#),
            (400, "no reason given"),
        ] {
            let reason = ProviderReason::new(status, &HeaderMap::new(), answer, KEY);
            assert_eq!(reason.to_string(), logged);
        }
    }

    /// serde quotes a string that has the wrong type.
    #[tokio::test]
    async fn an_unreadable_answer_is_not_quoted() {
        let body = json!({"answers": CHAT, "choices": CHAT});
        for error in errors(ResponseTemplate::new(200).set_body_json(body)).await {
            let logged = format!("{error:?}");
            assert!(logged.contains("expected a"), "{logged}");
            assert!(!logged.contains("geheimnis"), "{logged}");
        }
    }

    /// The model had written something, and that stays the answer.
    #[test]
    fn a_partial_answer_is_no_error() {
        let body = json!({"choices": [{
            "message": {"content": "partial"}, "error": {"code": 502, "message": "gone"},
        }]});
        assert!(LlmError::in_answer(&body, KEY).is_none());
    }
}
