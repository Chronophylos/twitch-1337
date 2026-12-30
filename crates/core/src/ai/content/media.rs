//! Multimodal sub-agent client for `read_url`. Posts an OpenAI-compatible
//! chat completion with content parts; returns the assistant's text answer.
//!
//! Why isolated here: the `llm` crate only shows a model the images its own
//! tools returned (`llm::ToolImage`). PDFs, audio, video, and images for an
//! agent whose model cannot view them need this one-shot request instead.

use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use llm::{LlmError, TraceIds};
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};
use tracing::{Span, field::Empty, instrument};

use crate::ai::content::client::Payload;
use crate::settings::ai::AiProfile;
use twitch_1337_outbound::{BodyError, SendTraced as _};

/// Why a media analysis call failed. `Display` is for logs only.
#[derive(Debug, thiserror::Error)]
pub enum MediaError {
    #[error("media chat-completions request timed out")]
    Timeout(#[source] reqwest::Error),
    #[error("media chat-completions request failed")]
    Upstream(#[source] reqwest::Error),
    #[error("media chat-completions request refused")]
    Provider(#[source] LlmError),
    #[error("media chat-completions response could not be read")]
    Body(#[source] BodyError),
    #[error("media chat-completions response is not JSON")]
    Decode(#[from] serde_json::Error),
    #[error("media response missing assistant content")]
    EmptyAnswer,
}

impl From<reqwest::Error> for MediaError {
    fn from(error: reqwest::Error) -> Self {
        if error.is_timeout() {
            Self::Timeout(error)
        } else {
            Self::Upstream(error)
        }
    }
}

impl MediaError {
    /// Variant name, recorded as `error.type`.
    fn variant_name(&self) -> &'static str {
        match self {
            Self::Timeout(_) => "Timeout",
            Self::Upstream(_) => "Upstream",
            Self::Provider(_) => "Provider",
            Self::Body(_) => "Body",
            Self::Decode(_) => "Decode",
            Self::EmptyAnswer => "EmptyAnswer",
        }
    }
}

// German: the answer is fed straight back into the bot's German turn, so an
// English one would force a translation round the model does not always make.
const SYSTEM_PROMPT: &str = "Du analysierst URLs für einen Twitch-Chatbot. \
Beantworte die Anweisung ausschließlich aus dem gelieferten Inhalt. Fass dich kurz. \
Ohne Anweisung beschreibst du den Inhalt. Antworte auf Deutsch.";

pub(super) fn data_url(content_type: &str, bytes: &[u8]) -> String {
    let prefix = "data:";
    let mid = ";base64,";
    let mut data_url = String::with_capacity(
        prefix.len() + content_type.len() + mid.len() + base64_len(bytes.len()),
    );
    data_url.push_str(prefix);
    data_url.push_str(content_type);
    data_url.push_str(mid);
    BASE64.encode_string(bytes, &mut data_url);
    data_url
}

/// Content type and bytes of a [`data_url`].
pub(super) fn parse_data_url(url: &str) -> Option<(&str, Vec<u8>)> {
    let (content_type, data) = url.strip_prefix("data:")?.split_once(";base64,")?;
    Some((content_type, BASE64.decode(data).ok()?))
}

/// Length of `bytes` bytes as padded base64.
pub(super) fn base64_len(bytes: usize) -> usize {
    bytes.div_ceil(3) * 4
}

pub struct MediaClient {
    http: reqwest::Client,
    base_url: String,
    api_key: Option<SecretString>,
    timeout: Duration,
    profile: AiProfile,
}

impl MediaClient {
    /// `timeout` bounds each call instead of `profile.timeout`: the Media
    /// tool has its own time limit.
    pub fn new(
        http: reqwest::Client,
        base_url: String,
        api_key: Option<SecretString>,
        timeout: Duration,
        profile: AiProfile,
    ) -> Self {
        Self {
            http,
            base_url,
            api_key,
            timeout,
            profile,
        }
    }

    pub fn model(&self) -> &str {
        &self.profile.model
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub async fn analyze(
        &self,
        content_type: &str,
        payload: &Payload,
        instruction: Option<&str>,
        trace: &TraceIds,
    ) -> Result<String, MediaError> {
        self.analyze_inner(content_type, payload, instruction, SYSTEM_PROMPT, trace)
            .await
    }

    /// Analyze media with a feature-owned system prompt while keeping the
    /// provider wire format, tracing, usage accounting and error handling in
    /// this one vision client.
    pub async fn analyze_with_system(
        &self,
        content_type: &str,
        payload: &Payload,
        instruction: Option<&str>,
        system_prompt: &str,
        trace: &TraceIds,
    ) -> Result<String, MediaError> {
        self.analyze_inner(content_type, payload, instruction, system_prompt, trace)
            .await
    }

    #[instrument(
        skip_all,
        name = "chat",
        fields(
            gen_ai.operation.name = "chat",
            gen_ai.provider.name = self.profile.provider.as_str(),
            gen_ai.request.model = %self.profile.model,
            gen_ai.usage.input_tokens = Empty,
            gen_ai.usage.output_tokens = Empty,
            error.type = Empty,
            otel.status_code = Empty,
        ),
    )]
    async fn analyze_inner(
        &self,
        content_type: &str,
        payload: &Payload,
        instruction: Option<&str>,
        system_prompt: &str,
        trace: &TraceIds,
    ) -> Result<String, MediaError> {
        let result = self
            .request_answer(content_type, payload, instruction, system_prompt, trace)
            .await;
        if let Err(error) = &result {
            let span = Span::current();
            span.record("error.type", error.variant_name());
            span.record("otel.status_code", "ERROR");
        }
        result
    }

    async fn request_answer(
        &self,
        content_type: &str,
        payload: &Payload,
        instruction: Option<&str>,
        system_prompt: &str,
        trace: &TraceIds,
    ) -> Result<String, MediaError> {
        let body = self.build_request_with_system(
            content_type,
            payload,
            instruction,
            system_prompt,
            trace,
        );

        let url = format!("{}/chat/completions", self.base_url.trim_end_matches('/'));
        let mut req = self.http.post(&url).timeout(self.timeout).json(&body);
        let api_key = self.api_key.as_ref().map(ExposeSecret::expose_secret);
        if let Some(key) = api_key {
            req = req.bearer_auth(key);
        }
        let api_key = api_key.unwrap_or_default();
        let response = req.send_traced().await?;
        if !response.status().is_success() {
            let error = LlmError::from_response(response, api_key).await;
            return Err(MediaError::Provider(error));
        }

        let body = response.bytes().await.map_err(|error| match error {
            BodyError::Read(error) => error.into(),
            error @ BodyError::TooLarge { .. } => MediaError::Body(error),
        })?;
        let value: Value = serde_json::from_slice(&body)?;

        if let Some(usage) = value.get("usage") {
            let span = Span::current();
            let input = usage.get("prompt_tokens").and_then(Value::as_u64);
            let output = usage.get("completion_tokens").and_then(Value::as_u64);
            if let Some(n) = input {
                span.record("gen_ai.usage.input_tokens", n);
            }
            if let Some(n) = output {
                span.record("gen_ai.usage.output_tokens", n);
            }
            let tokens = |n: Option<u64>| n.map_or(0, |n| u32::try_from(n).unwrap_or(u32::MAX));
            crate::util::observability::metrics::record_llm_usage_on_profile(
                &self.profile.name,
                &llm::TokenUsage {
                    input_tokens: tokens(input),
                    output_tokens: tokens(output),
                    cost_usd: usage.get("cost").and_then(Value::as_f64),
                },
            );
        }

        let answer = value
            .get("choices")
            .and_then(|c| c.get(0))
            .and_then(|c| c.get("message"))
            .and_then(|m| m.get("content"))
            .and_then(|c| c.as_str())
            .map(str::to_string);

        match answer {
            Some(s) if !s.trim().is_empty() => Ok(s),
            _ => Err(LlmError::in_answer(&value, api_key)
                .map_or(MediaError::EmptyAnswer, MediaError::Provider)),
        }
    }

    #[cfg(test)]
    fn build_request(
        &self,
        content_type: &str,
        payload: &Payload,
        instruction: Option<&str>,
        trace: &TraceIds,
    ) -> Value {
        self.build_request_with_system(content_type, payload, instruction, SYSTEM_PROMPT, trace)
    }

    fn build_request_with_system(
        &self,
        content_type: &str,
        payload: &Payload,
        instruction: Option<&str>,
        system_prompt: &str,
        trace: &TraceIds,
    ) -> Value {
        let prompt = instruction
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Describe the contents.");

        let media_part = match payload {
            Payload::Text(t) => json!({ "type": "text", "text": t }),
            Payload::Bytes(b) => {
                json!({ "type": "image_url", "image_url": { "url": data_url(content_type, b) } })
            }
        };

        let mut body = json!({
            "model": self.profile.model,
            "messages": [
                { "role": "system", "content": system_prompt },
                {
                    "role": "user",
                    "content": [
                        { "type": "text", "text": prompt },
                        media_part,
                    ],
                },
            ],
        });
        // Same wire format as `llm::OpenAiClient`.
        if let Some(effort) = &self.profile.reasoning_effort {
            if self.profile.provider.is_openrouter() {
                body["reasoning"] = json!({ "effort": effort });
            } else {
                body["reasoning_effort"] = Value::String(effort.clone());
            }
        }
        if let Some(tier) = &self.profile.service_tier {
            body["service_tier"] = Value::String(tier.clone());
        }
        if let Some(user) = &trace.user {
            body["user"] = Value::String(user.clone());
        }
        if let Some(session_id) = &trace.session_id {
            body["session_id"] = Value::String(session_id.clone());
        }
        body
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::AiProvider;

    fn profile() -> AiProfile {
        AiProfile {
            name: "media".into(),
            provider: AiProvider::OpenAiCompatible,
            model: "test-model".into(),
            ..Default::default()
        }
    }

    fn client(profile: AiProfile) -> MediaClient {
        crate::install_crypto_provider();
        MediaClient::new(
            twitch_1337_outbound::client().build().unwrap(),
            "https://example.invalid/v1".to_string(),
            None,
            Duration::from_secs(1),
            profile,
        )
    }

    #[test]
    fn build_request_sends_profile_effort_and_tier_in_provider_dialect() {
        for (provider, effort, tier, expected) in [
            (
                AiProvider::OpenRouter,
                Some("high"),
                Some("flex"),
                json!({ "reasoning": { "effort": "high" }, "service_tier": "flex" }),
            ),
            (
                AiProvider::OpenAiCompatible,
                Some("high"),
                Some("flex"),
                json!({ "reasoning_effort": "high", "service_tier": "flex" }),
            ),
            (
                AiProvider::OpenAi,
                Some("high"),
                None,
                json!({ "reasoning_effort": "high" }),
            ),
            (AiProvider::OpenRouter, None, None, json!({})),
            (AiProvider::OpenAiCompatible, None, None, json!({})),
        ] {
            let c = client(AiProfile {
                provider,
                reasoning_effort: effort.map(str::to_string),
                service_tier: tier.map(str::to_string),
                ..profile()
            });
            let mut req = c.build_request(
                "text/plain",
                &Payload::Text("Hello".into()),
                None,
                &TraceIds::default(),
            );
            // What is left is exactly the optional fields: unset ones must be
            // omitted, not sent as null.
            let fields = req.as_object_mut().expect("object");
            fields.remove("model");
            fields.remove("messages");
            assert_eq!(req, expected, "{provider:?} {effort:?} {tier:?}");
        }
    }

    #[test]
    fn build_request_image_uses_data_url() {
        let c = client(profile());
        let req = c.build_request(
            "image/png",
            &Payload::Bytes(vec![1, 2, 3]),
            Some("what is shown?"),
            &TraceIds::default(),
        );
        let parts = &req["messages"][1]["content"];
        assert_eq!(parts[0]["type"], "text");
        assert_eq!(parts[0]["text"], "what is shown?");
        assert_eq!(parts[1]["type"], "image_url");
        let url = parts[1]["image_url"]["url"].as_str().expect("url");
        assert!(url.starts_with("data:image/png;base64,"), "{url}");
        // Unset trace ids are omitted, not sent as null.
        assert!(req.get("user").is_none());
        assert!(req.get("session_id").is_none());
    }

    #[test]
    fn build_request_text_inlines_and_forwards_trace_ids() {
        let c = client(profile());
        let trace = TraceIds {
            user: Some("nikolai".into()),
            session_id: Some("turn-9".into()),
        };
        let req = c.build_request("text/html", &Payload::Text("Hello".into()), None, &trace);
        let parts = &req["messages"][1]["content"];
        assert_eq!(parts[1]["type"], "text");
        assert_eq!(parts[1]["text"], "Hello");
        assert_eq!(req["user"], "nikolai");
        assert_eq!(req["session_id"], "turn-9");
    }

    #[tokio::test]
    async fn analyze_extracts_choices_message_content() {
        crate::install_crypto_provider();
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/v1/chat/completions"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "choices": [{
                        "message": { "role": "assistant", "content": "It is a cat." }
                    }]
                })),
            )
            .mount(&server)
            .await;

        let c = MediaClient::new(
            twitch_1337_outbound::client().build().unwrap(),
            format!("{}/v1", server.uri()),
            None,
            Duration::from_secs(2),
            profile(),
        );
        let answer = c
            .analyze(
                "image/png",
                &Payload::Bytes(vec![1, 2]),
                Some("what?"),
                &TraceIds::default(),
            )
            .await
            .expect("ok");
        assert_eq!(answer, "It is a cat.");
    }

    #[tokio::test]
    async fn oversized_answer_is_refused() {
        crate::install_crypto_provider();
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "choices": [{ "message": { "content": "x".repeat(5 * 1024 * 1024) } }]
                })),
            )
            .mount(&server)
            .await;
        let c = MediaClient::new(
            twitch_1337_outbound::client().build().unwrap(),
            server.uri(),
            None,
            Duration::from_secs(10),
            profile(),
        );
        let result = c
            .request_answer(
                "text/plain",
                &Payload::Text("x".into()),
                None,
                "system",
                &TraceIds::default(),
            )
            .await;
        assert!(matches!(result, Err(MediaError::Body(_))));
    }

    /// With the reason, also for an error inside a 200, but not the quote.
    #[tokio::test]
    async fn analyze_surfaces_provider_error() {
        crate::install_crypto_provider();
        for http in [429, 200] {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .respond_with(wiremock::ResponseTemplate::new(http).set_body_json(json!({
                    "error": {"code": 429, "message": "Provider returned error", "metadata": {
                        "provider_name": "DeepInfra", "raw": "geheimnis",
                    }},
                })))
                .mount(&server)
                .await;

            let c = MediaClient::new(
                twitch_1337_outbound::client().build().unwrap(),
                format!("{}/v1", server.uri()),
                None,
                Duration::from_secs(2),
                profile(),
            );
            let error = c
                .analyze(
                    "text/plain",
                    &Payload::Text("geheimnis".into()),
                    None,
                    &TraceIds::default(),
                )
                .await
                .unwrap_err();
            let logged = format!("{error:?}");
            assert!(logged.contains("status: 429"), "{http}: {logged}");
            assert!(logged.contains(r#"provider_name="DeepInfra""#), "{logged}");
            assert!(!logged.contains("geheimnis"), "{logged}");
        }
    }
}
