use async_trait::async_trait;
use reqwest::header::{self, HeaderValue};
use serde::{Deserialize, Serialize};
use tracing::field::Empty;
use tracing::{Span, debug, error, instrument, trace, warn};
use twitch_1337_outbound::{JsonError, SendTraced as _, TracedResponse};

use crate::client::LlmClient;
use crate::error::{LlmError, Result};
use crate::types::{
    ChatCompletionRequest, Message, Role, ToolArgsError, ToolCall, ToolCallRound,
    ToolChatCompletionRequest, ToolChatCompletionResponse, TraceIds,
};
use crate::usage::TokenUsage;
use crate::util::{
    ChatOutcome, record_completion, record_prompt, record_usage, reported_usage,
    tool_response_text, truncate_for_echo, without_base64,
};

// --- Internal serde types for OpenAI-compatible API ---

#[derive(Debug, Serialize)]
struct ApiMessage {
    role: String,
    content: String,
}

#[derive(Debug, Serialize)]
struct ApiRequest {
    model: String,
    messages: Vec<ApiMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<ApiReasoning>,
    #[serde(skip_serializing_if = "Option::is_none")]
    service_tier: Option<String>,
    #[serde(flatten)]
    trace: TraceIds,
}

#[derive(Debug, Serialize)]
struct ApiReasoning {
    effort: String,
}

#[derive(Debug, Deserialize)]
struct ApiResponseMessage {
    content: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ApiChoice {
    message: ApiResponseMessage,
}

#[derive(Debug, Deserialize)]
struct ApiResponse {
    choices: Vec<ApiChoice>,
    #[serde(default)]
    usage: Option<ApiUsage>,
}

#[derive(Debug, Deserialize, Default)]
struct ApiUsage {
    prompt_tokens: Option<u32>,
    completion_tokens: Option<u32>,
    input_tokens: Option<u32>,
    output_tokens: Option<u32>,
    /// OpenRouter billed USD. Other OpenAI-compatible hosts omit it.
    cost: Option<f64>,
}

impl ApiUsage {
    fn to_token_usage(&self) -> Option<TokenUsage> {
        let input = self.prompt_tokens.or(self.input_tokens);
        let output = self.completion_tokens.or(self.output_tokens);
        if input.is_none() && output.is_none() && self.cost.is_none() {
            return None;
        }
        Some(TokenUsage {
            input_tokens: input.unwrap_or(0),
            output_tokens: output.unwrap_or(0),
            cost_usd: self.cost,
        })
    }
}

// --- Tool-calling serde types ---

#[derive(Debug, Serialize)]
struct ApiTool {
    r#type: String,
    function: ApiFunction,
}

#[derive(Debug, Serialize)]
struct ApiFunction {
    name: String,
    description: String,
    parameters: serde_json::Value,
}

#[derive(Serialize)]
#[serde(untagged)]
enum WireMessage<'a> {
    Json(serde_json::Value),
    /// Borrows the image data, which can be megabytes.
    Parts {
        role: Role,
        content: Vec<ContentPart<'a>>,
    },
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ContentPart<'a> {
    Text { text: &'a str },
    ImageUrl { image_url: ImageUrl<'a> },
}

#[derive(Serialize)]
struct ImageUrl<'a> {
    url: &'a str,
}

#[derive(Serialize)]
struct ApiToolRequest<'a> {
    model: String,
    messages: Vec<WireMessage<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<ApiTool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<ApiReasoning>,
    #[serde(skip_serializing_if = "Option::is_none")]
    service_tier: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<serde_json::Value>,
    #[serde(flatten)]
    trace: TraceIds,
}

#[derive(Debug, Deserialize)]
struct ApiToolCall {
    id: String,
    function: ApiToolCallFunction,
}

#[derive(Debug, Deserialize)]
struct ApiToolCallFunction {
    name: String,
    arguments: String,
}

#[derive(Debug, Deserialize)]
struct ApiToolChoice {
    message: ApiToolResponseMessage,
}

#[derive(Debug, Deserialize)]
struct ApiToolResponseMessage {
    content: Option<String>,
    tool_calls: Option<Vec<ApiToolCall>>,
    // DeepSeek/OpenRouter returns this as "reasoning"; standard field is "reasoning_content"
    #[serde(default, alias = "reasoning")]
    reasoning_content: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ApiToolResponse {
    choices: Vec<ApiToolChoice>,
    #[serde(default)]
    usage: Option<ApiUsage>,
}

// --- Message serialization ---

/// Build the `messages` array for an OpenAI-compatible tool request.
///
/// Per the OpenAI spec, `tool_calls[].function.arguments` is a JSON-encoded
/// **string** (not an object), so we re-stringify the parsed `Value` from the
/// response.
///
/// A `tool` message holds only text in OpenAI's Chat Completions, and hosts
/// that copy the API follow it. So the images of a round go into one `user`
/// message after its results.
fn build_openai_messages<'a>(
    messages: &[Message],
    prior_rounds: &'a [ToolCallRound],
    tail_messages: &[Message],
) -> Vec<WireMessage<'a>> {
    let plain = |m: &Message| {
        let mut message = serde_json::json!({
            "role": m.role.to_string(),
            "content": m.content,
        });
        if let Some(reasoning) = &m.reasoning_content {
            message["reasoning_content"] = serde_json::json!(reasoning);
        }
        WireMessage::Json(message)
    };
    let mut wire: Vec<WireMessage<'a>> = messages.iter().map(plain).collect();

    for round in prior_rounds {
        let tool_calls: Vec<serde_json::Value> = round
            .calls
            .iter()
            .map(|tc| {
                serde_json::json!({
                    "id": tc.id,
                    "type": "function",
                    "function": {
                        "name": tc.name,
                        "arguments": tc.arguments.to_string(),
                    },
                })
            })
            .collect();

        let mut assistant_msg = serde_json::json!({
            "role": "assistant",
            "content": null,
            "tool_calls": tool_calls,
        });
        if let Some(rc) = &round.reasoning_content {
            assistant_msg["reasoning_content"] = serde_json::Value::String(rc.clone());
        }
        wire.push(WireMessage::Json(assistant_msg));

        for tr in &round.results {
            wire.push(WireMessage::Json(serde_json::json!({
                "role": "tool",
                "tool_call_id": tr.tool_call_id,
                "content": tr.content,
            })));
        }

        let content: Vec<_> = round
            .results
            .iter()
            .filter_map(|tr| tr.image.as_ref())
            .flat_map(|image| {
                [
                    ContentPart::Text {
                        text: image.caption(),
                    },
                    ContentPart::ImageUrl {
                        image_url: ImageUrl {
                            url: image.data_url(),
                        },
                    },
                ]
            })
            .collect();
        if !content.is_empty() {
            wire.push(WireMessage::Parts {
                role: Role::User,
                content,
            });
        }
    }

    wire.extend(tail_messages.iter().map(plain));
    wire
}

/// Parse the `arguments` string from an OpenAI-compatible tool call. Returns
/// the parsed `Value` on success; on failure, returns `Value::Null` plus a
/// `ToolArgsError` with the parse error and a truncated copy of the raw
/// payload, and emits a `warn!` tracing event. Executors use the error to
/// surface a useful tool-result to the model instead of silently dropping.
fn parse_tool_call_arguments(
    tool: &str,
    id: &str,
    raw: &str,
) -> (serde_json::Value, Option<ToolArgsError>) {
    match serde_json::from_str::<serde_json::Value>(raw) {
        Ok(v) => (v, None),
        Err(e) => {
            // Not the arguments: they can hold a whole text the model wrote.
            warn!(tool, id, error = ?e, raw_bytes = raw.len(), "invalid tool-call JSON arguments");
            let err = ToolArgsError::Provider {
                error: e.to_string(),
                raw: truncate_for_echo(raw, 512),
            };
            (serde_json::Value::Null, Some(err))
        }
    }
}

async fn read_json(response: TracedResponse, stage: &'static str) -> Result<serde_json::Value> {
    response.json().await.map_err(|error| match error {
        JsonError::Body(error) => error.into(),
        JsonError::Decode(source) => LlmError::Decode { stage, source },
    })
}

/// If `TWITCH_1337_DUMP_LLM_REQUEST` is a writable path, persist the outbound
/// JSON so a provider 5xx can be replayed. Opt-in: the body carries chat and
/// memory. Structural fields are always logged. Images and other unbroken runs
/// over 256 characters are cut out: put data back in before a replay.
///
/// Not the reason: whoever handles the error logs that.
fn log_failed_request(url: &str, model: &str, n_messages: usize, n_tools: usize, req_json: &str) {
    error!(
        url,
        model,
        n_messages,
        n_tools,
        body_bytes = req_json.len(),
        "OpenAI-compatible API request failed"
    );
    let Ok(path) = std::env::var("TWITCH_1337_DUMP_LLM_REQUEST") else {
        return;
    };
    if path.is_empty() {
        return;
    }
    #[expect(
        clippy::disallowed_methods,
        reason = "opt-in debug dump outside DATA_DIR; a torn file is harmless"
    )]
    match std::fs::write(&path, without_base64(req_json)) {
        Ok(()) => error!(path, "dumped failed LLM request body"),
        Err(error) => error!(path, ?error, "failed to dump LLM request body"),
    }
}

// --- Client ---

/// HTTP client for any OpenAI-compatible API (OpenRouter, OpenAI, etc.).
#[derive(Debug, Clone)]
pub struct OpenAiClient {
    http: reqwest::Client,
    base_url: String,
    /// `Bearer <key>`, marked as sensitive, so `Debug` hides it.
    auth: HeaderValue,
    is_openrouter: bool,
    /// `gen_ai.provider.name` span attribute.
    provider_name: &'static str,
}

const DEFAULT_BASE_URL: &str = "https://openrouter.ai/api/v1";

impl OpenAiClient {
    fn map_reasoning(&self, effort: Option<String>) -> (Option<String>, Option<ApiReasoning>) {
        if self.is_openrouter {
            (None, effort.map(|effort| ApiReasoning { effort }))
        } else {
            (effort, None)
        }
    }

    /// Callers bound each call with their profile's timeout, which settings
    /// cap at this. The client only has to allow it.
    const MAX_CALL: std::time::Duration = std::time::Duration::from_secs(600);

    /// `is_openrouter` selects the reasoning dialect. It is an explicit
    /// argument rather than a URL sniff because a self-hosted proxy can
    /// speak OpenRouter's dialect from any hostname, and because the
    /// caller (a settings profile) already knows which provider it picked.
    /// `provider_name` is that profile's provider name, recorded as
    /// `gen_ai.provider.name` on chat spans.
    pub fn new(
        api_key: &str,
        base_url: Option<&str>,
        is_openrouter: bool,
        provider_name: &'static str,
    ) -> Result<Self> {
        let base_url = base_url.unwrap_or(DEFAULT_BASE_URL).trim_end_matches('/');

        let mut headers = header::HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );

        let mut auth_value = HeaderValue::from_str(&format!("Bearer {api_key}"))?;
        auth_value.set_sensitive(true);
        headers.insert(header::AUTHORIZATION, auth_value.clone());

        // OpenRouter headers — harmless for other providers, required for OpenRouter
        headers.insert(
            "HTTP-Referer",
            HeaderValue::from_static("https://github.com/chronophylos/twitch-1337"),
        );
        headers.insert("X-Title", HeaderValue::from_static("twitch-1337"));

        let http = twitch_1337_outbound::client()
            .timeout(Self::MAX_CALL)
            .default_headers(headers)
            .build()?;

        Ok(Self {
            http,
            base_url: base_url.to_string(),
            auth: auth_value,
            is_openrouter,
            provider_name,
        })
    }

    /// The model may have worked before the error, so its usage counts.
    fn error_in_answer(&self, body: &serde_json::Value) -> Option<LlmError> {
        let error = LlmError::in_answer(body, self.api_key())?;
        if let Ok(usage) = ApiUsage::deserialize(&body["usage"])
            && let Some(usage) = usage.to_token_usage()
        {
            record_usage(&Span::current(), &usage);
        }
        Some(error)
    }

    /// To cut it out of what a provider answers.
    fn api_key(&self) -> &str {
        let auth = self.auth.to_str().unwrap_or_default();
        auth.trim_start_matches("Bearer ")
    }

    async fn chat_completion_untraced(
        &self,
        request: ChatCompletionRequest,
    ) -> Result<(String, Option<TokenUsage>)> {
        let url = format!("{}/chat/completions", self.base_url);

        let ChatCompletionRequest {
            model,
            messages,
            reasoning_effort,
            service_tier,
            trace,
        } = request;
        let (reasoning_effort, reasoning) = self.map_reasoning(reasoning_effort);
        let api_request = ApiRequest {
            model,
            messages: messages
                .into_iter()
                .map(|m| ApiMessage {
                    role: m.role.to_string(),
                    content: m.content,
                })
                .collect(),
            reasoning_effort,
            reasoning,
            service_tier,
            trace,
        };

        debug!(model = %api_request.model, "Sending request to OpenAI-compatible API");

        let req_json = serde_json::to_string(&api_request).unwrap_or_default();
        let response = self
            .http
            .post(&url)
            .json(&api_request)
            .send_traced()
            .await?;

        if !response.status().is_success() {
            log_failed_request(
                &url,
                &api_request.model,
                api_request.messages.len(),
                0,
                &req_json,
            );
            return Err(LlmError::from_response(response, self.api_key()).await);
        }

        let body = read_json(response, "openai chat response").await?;
        if let Some(error) = self.error_in_answer(&body) {
            return Err(error);
        }
        let api_response: ApiResponse = serde_json::from_value(body)
            .map_err(|source| LlmError::decode("openai chat response", source))?;
        let usage = api_response
            .usage
            .as_ref()
            .and_then(ApiUsage::to_token_usage);

        let choice = api_response
            .choices
            .into_iter()
            .next()
            .ok_or(LlmError::EmptyResponse)?;

        // Every plain caller needs text; only the tools path may stay silent on purpose.
        let content = choice
            .message
            .content
            .filter(|c| !c.trim().is_empty())
            .ok_or(LlmError::EmptyResponse)?;
        Ok((content, usage))
    }

    async fn chat_completion_with_tools_untraced(
        &self,
        request: ToolChatCompletionRequest,
    ) -> Result<(ToolChatCompletionResponse, Option<TokenUsage>)> {
        let url = format!("{}/chat/completions", self.base_url);

        let ToolChatCompletionRequest {
            model,
            messages,
            tools,
            reasoning_effort,
            service_tier,
            prior_rounds,
            tail_messages,
            required_tool,
            trace,
        } = request;
        let (reasoning_effort, reasoning) = self.map_reasoning(reasoning_effort);
        let wire_messages = build_openai_messages(&messages, &prior_rounds, &tail_messages);

        let api_tools: Vec<ApiTool> = tools
            .iter()
            .map(|t| ApiTool {
                r#type: "function".to_string(),
                function: ApiFunction {
                    name: t.name.clone(),
                    description: t.description.clone(),
                    parameters: t.parameters.clone(),
                },
            })
            .collect();

        let api_request = ApiToolRequest {
            model,
            messages: wire_messages,
            tools: api_tools,
            reasoning_effort,
            reasoning,
            service_tier,
            tool_choice: required_tool.map(
                |name| serde_json::json!({ "type": "function", "function": { "name": name } }),
            ),
            trace,
        };

        // Only for the log: `json` below serializes on its own.
        let req_json = || serde_json::to_string(&api_request).unwrap_or_default();
        trace!(
            request_body = %without_base64(&req_json()),
            "Sending tool request to OpenAI-compatible API"
        );

        let response = self
            .http
            .post(&url)
            .json(&api_request)
            .send_traced()
            .await?;

        if !response.status().is_success() {
            log_failed_request(
                &url,
                &api_request.model,
                api_request.messages.len(),
                api_request.tools.len(),
                &req_json(),
            );
            return Err(LlmError::from_response(response, self.api_key()).await);
        }

        let body = read_json(response, "openai tool response").await?;
        trace!(response_body = %without_base64(&body.to_string()), "OpenAI-compatible API raw tool response");
        if let Some(error) = self.error_in_answer(&body) {
            return Err(error);
        }
        let api_response: ApiToolResponse = serde_json::from_value(body)
            .map_err(|source| LlmError::decode("openai tool response", source))?;
        let usage = api_response
            .usage
            .as_ref()
            .and_then(ApiUsage::to_token_usage);

        let choice = api_response
            .choices
            .into_iter()
            .next()
            .ok_or(LlmError::EmptyResponse)?;

        debug!(
            content = ?choice.message.content,
            reasoning_content = ?choice.message.reasoning_content,
            has_tool_calls = choice.message.tool_calls.is_some(),
            "Parsed assistant message from tool response"
        );

        if let Some(tool_calls) = choice.message.tool_calls
            && !tool_calls.is_empty()
        {
            let calls = tool_calls
                .into_iter()
                .map(|tc| {
                    let (arguments, arguments_parse_error) = parse_tool_call_arguments(
                        &tc.function.name,
                        &tc.id,
                        &tc.function.arguments,
                    );
                    ToolCall {
                        id: tc.id,
                        name: tc.function.name,
                        arguments,
                        arguments_parse_error,
                    }
                })
                .collect();
            return Ok((
                ToolChatCompletionResponse::ToolCalls {
                    calls,
                    reasoning_content: choice.message.reasoning_content,
                },
                usage,
            ));
        }

        let content = choice.message.content.ok_or(LlmError::EmptyResponse)?;
        Ok((
            ToolChatCompletionResponse::Message {
                text: content,
                reasoning_content: choice.message.reasoning_content,
            },
            usage,
        ))
    }
}

#[async_trait]
impl LlmClient for OpenAiClient {
    #[instrument(
        skip_all,
        name = "chat",
        fields(
            gen_ai.operation.name = "chat",
            gen_ai.provider.name = self.provider_name,
            gen_ai.request.model = %request.model,
            gen_ai.usage.input_tokens = Empty,
            gen_ai.usage.output_tokens = Empty,
            error.type = Empty,
            otel.status_code = Empty,
        ),
    )]
    async fn chat_completion(&self, request: ChatCompletionRequest) -> Result<String> {
        let outcome = ChatOutcome::start();
        record_prompt(&request.messages);
        let result = self.chat_completion_untraced(request).await;
        if let Ok((text, _)) = &result {
            record_completion(|| text.clone());
        }
        outcome.finish(&result, reported_usage(&result));
        result.map(|(text, _)| text)
    }

    #[instrument(
        skip_all,
        name = "chat",
        fields(
            gen_ai.operation.name = "chat",
            gen_ai.provider.name = self.provider_name,
            gen_ai.request.model = %request.model,
            gen_ai.usage.input_tokens = Empty,
            gen_ai.usage.output_tokens = Empty,
            error.type = Empty,
            otel.status_code = Empty,
        ),
    )]
    async fn chat_completion_with_tools(
        &self,
        request: ToolChatCompletionRequest,
    ) -> Result<ToolChatCompletionResponse> {
        let outcome = ChatOutcome::start();
        record_prompt(&request.messages);
        let result = self.chat_completion_with_tools_untraced(request).await;
        if let Ok((response, _)) = &result {
            record_completion(|| tool_response_text(response));
        }
        outcome.finish(&result, reported_usage(&result));
        result.map(|(response, _)| response)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Once;

    use super::*;
    use crate::agent::{AgentOpts, AgentOutcome, ToolExecutor, run_agent};
    use crate::types::{ToolImage, ToolResultMessage};

    static CRYPTO: Once = Once::new();

    fn ensure_crypto_provider() {
        CRYPTO.call_once(|| {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "Err only means a crypto provider is already installed"
            )]
            let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        });
    }

    fn req_with_rounds(rounds: Vec<ToolCallRound>) -> ToolChatCompletionRequest {
        ToolChatCompletionRequest {
            model: "test-model".to_string(),
            messages: vec![Message::system("sys"), Message::user("hi")],
            tools: vec![],
            reasoning_effort: None,
            service_tier: None,
            tail_messages: vec![],
            prior_rounds: rounds,
            required_tool: None,
            trace: TraceIds::default(),
        }
    }

    /// A tool response with neither tool calls nor content, and a plain
    /// completion with blank content, must surface `EmptyResponse`, never an
    /// empty answer, which would post a blank reply.
    #[tokio::test]
    async fn missing_or_blank_content_is_empty_response_error() {
        ensure_crypto_provider();
        for content in [None, Some(""), Some(" \n\t")] {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({
                        "choices": [{ "message": { "role": "assistant", "content": content } }]
                    }),
                ))
                .mount(&server)
                .await;
            let client = OpenAiClient::new("k", Some(&server.uri()), false, "open_ai").unwrap();
            let request = ChatCompletionRequest {
                model: "m".to_string(),
                messages: vec![Message::user("hi")],
                reasoning_effort: None,
                service_tier: None,
                trace: TraceIds::default(),
            };
            let err = client.chat_completion_untraced(request).await.unwrap_err();
            assert!(
                matches!(err, LlmError::EmptyResponse),
                "{content:?}: {err:?}"
            );

            if content.is_none() {
                let err = client
                    .chat_completion_with_tools_untraced(req_with_rounds(vec![]))
                    .await
                    .unwrap_err();
                assert!(matches!(err, LlmError::EmptyResponse), "{err:?}");
            }
        }
    }

    /// A completion whose caller times out closes its `chat` span as failed:
    /// status Error `dropped`, `error.type = cancelled`.
    #[tokio::test]
    async fn timed_out_completion_marks_chat_span_failed() {
        use opentelemetry::trace::{Status, TracerProvider as _};
        use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider};
        use tracing_subscriber::layer::SubscriberExt as _;

        ensure_crypto_provider();
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_delay(std::time::Duration::from_secs(10)),
            )
            .mount(&server)
            .await;
        let client = OpenAiClient::new("k", Some(&server.uri()), false, "open_ai").unwrap();
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let subscriber = tracing_subscriber::registry()
            .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("test")));
        let _default = tracing::subscriber::set_default(subscriber);

        let request = ChatCompletionRequest {
            model: "m".to_string(),
            messages: vec![Message::user("hi")],
            reasoning_effort: None,
            service_tier: None,
            trace: TraceIds::default(),
        };
        let call = crate::client::LlmClient::chat_completion(&client, request);
        let timeout = std::time::Duration::from_millis(50);
        assert!(tokio::time::timeout(timeout, call).await.is_err());

        let spans = exporter.get_finished_spans().unwrap();
        let chat = spans.iter().find(|s| s.name == "chat").expect("chat span");
        assert_eq!(chat.status, Status::error("dropped"));
        assert!(
            chat.attributes
                .iter()
                .any(|kv| kv.key.as_str() == "error.type" && kv.value.as_str() == "cancelled"),
            "{:?}",
            chat.attributes
        );
    }

    /// A provider error after the model has worked is paid for.
    #[tokio::test]
    async fn an_error_on_the_choice_still_reports_its_usage() {
        use opentelemetry::trace::TracerProvider as _;
        use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider};
        use tracing_subscriber::layer::SubscriberExt as _;

        ensure_crypto_provider();
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "choices": [{ "message": { "content": "" }, "error": { "code": 502 } }],
                    "usage": { "prompt_tokens": 7, "completion_tokens": 3, "cost": 0.5 },
                })),
            )
            .mount(&server)
            .await;
        let client = OpenAiClient::new("k", Some(&server.uri()), true, "open_router").unwrap();
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let subscriber = tracing_subscriber::registry()
            .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("test")));
        let _default = tracing::subscriber::set_default(subscriber);

        let error = client
            .chat_completion_with_tools(req_with_rounds(vec![]))
            .await
            .unwrap_err();

        assert!(
            matches!(error, LlmError::Provider { status: 502, .. }),
            "{error:?}"
        );
        let spans = exporter.get_finished_spans().unwrap();
        let chat = spans.iter().find(|s| s.name == "chat").expect("chat span");
        let value = |key: &str| {
            let found = chat.attributes.iter().find(|kv| kv.key.as_str() == key);
            found.map(|kv| kv.value.to_string())
        };
        assert_eq!(value("gen_ai.usage.cost").as_deref(), Some("0.5"));
        assert_eq!(value("gen_ai.usage.input_tokens").as_deref(), Some("7"));
    }

    fn wire_json(req: &ToolChatCompletionRequest) -> Vec<serde_json::Value> {
        build_openai_messages(&req.messages, &req.prior_rounds, &req.tail_messages)
            .iter()
            .map(|message| serde_json::to_value(message).unwrap())
            .collect()
    }

    /// Answers every call with an image, and has a text for a refused one.
    struct ImageTool;

    const IMAGE_DATA: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAAB";

    #[async_trait]
    impl ToolExecutor for ImageTool {
        async fn execute(&self, call: &ToolCall) -> ToolResultMessage {
            ToolResultMessage {
                image: Some(ToolImage::new(
                    format!("data:image/png;base64,{IMAGE_DATA}"),
                    format!("image {}", call.id),
                )),
                ..ToolResultMessage::for_call(call, "shown")
            }
        }

        async fn image_refused(&self, call: &ToolCall, _: ToolImage) -> String {
            format!("description {}", call.id)
        }
    }

    fn image_call(id: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: "read_url".into(),
            arguments: serde_json::json!({}),
            arguments_parse_error: None,
        }
    }

    /// Every result must directly follow the assistant turn, so the images
    /// wait until after the last one.
    #[tokio::test]
    async fn images_of_a_round_follow_its_tool_results_in_a_user_message() {
        let calls = vec![image_call("a"), image_call("b")];
        let results = vec![
            ImageTool.execute(&calls[0]).await,
            ImageTool.execute(&calls[1]).await,
        ];
        let msgs = wire_json(&req_with_rounds(vec![ToolCallRound {
            calls,
            results,
            reasoning_content: None,
        }]));

        let roles: Vec<_> = msgs.iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(
            roles,
            ["system", "user", "assistant", "tool", "tool", "user"]
        );
        assert_eq!(msgs[3]["content"], "shown");
        let image = serde_json::json!({
            "type": "image_url",
            "image_url": { "url": format!("data:image/png;base64,{IMAGE_DATA}") },
        });
        assert_eq!(
            msgs[5]["content"],
            serde_json::json!([
                { "type": "text", "text": "image a" },
                image,
                { "type": "text", "text": "image b" },
                image,
            ])
        );
    }

    /// The host quotes the request in its error, as some do. At trace level
    /// every log line is an event on the exported spans, so they show both.
    #[tokio::test]
    async fn a_refused_image_is_replaced_by_text_and_never_recorded() {
        use opentelemetry::trace::TracerProvider as _;
        use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider};
        use tracing_subscriber::layer::SubscriberExt as _;

        ensure_crypto_provider();
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(|request: &wiremock::Request| {
                let body = String::from_utf8_lossy(&request.body).into_owned();
                if body.contains("image_url") {
                    wiremock::ResponseTemplate::new(400).set_body_string(body)
                } else if body.contains("description") {
                    wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "choices": [{ "message": { "content": "done" } }]
                    }))
                } else {
                    wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "choices": [{ "message": { "tool_calls": [{
                            "id": "a",
                            "function": { "name": "read_url", "arguments": "{}" },
                        }] } }]
                    }))
                }
            })
            .mount(&server)
            .await;
        let client = OpenAiClient::new("k", Some(&server.uri()), false, "open_ai").unwrap();
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let subscriber = tracing_subscriber::registry()
            .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("test")));
        let _default = tracing::subscriber::set_default(subscriber);

        // Two rounds only: the retry must not use one up.
        let opts = AgentOpts {
            max_rounds: 2,
            per_round_timeout: None,
            max_calls_per_round: None,
            deadline: None,
        };
        let outcome = run_agent(&client, req_with_rounds(vec![]), &ImageTool, opts)
            .await
            .unwrap();

        let AgentOutcome::Text {
            text, prior_rounds, ..
        } = outcome
        else {
            panic!("{outcome:?}");
        };
        assert_eq!(text, "done");
        assert_eq!(prior_rounds[0].results[0].content, "description a");
        assert_eq!(server.received_requests().await.unwrap().len(), 3);
        let spans = exporter.get_finished_spans().unwrap();
        let tool_results: Vec<_> = spans
            .iter()
            .filter(|span| span.name == "execute_tool")
            .flat_map(|span| &span.attributes)
            .filter(|kv| kv.key.as_str() == "gen_ai.tool.call.result")
            .map(|kv| kv.value.as_str())
            .collect();
        assert_eq!(tool_results, ["shown", "description a"]);
        let spans = format!("{spans:?}");
        assert!(spans.contains("request_body") && spans.contains("retrying without them"));
        assert!(!spans.contains(IMAGE_DATA), "{spans}");
    }

    const IMAGE_CALL: &str = r#"{"choices":[{"message":{"tool_calls":[
        {"id":"a","function":{"name":"read_url","arguments":"{}"}}]}}]}"#;

    fn four_rounds() -> AgentOpts {
        AgentOpts {
            max_rounds: 4,
            per_round_timeout: None,
            max_calls_per_round: None,
            deadline: None,
        }
    }

    /// An empty account or a rate limit says nothing about the image, so the
    /// bot must not pay for a description. It counts in both forms: as the HTTP
    /// status, and as a `code` in an HTTP 200 answer.
    #[tokio::test]
    async fn account_errors_are_no_image_refusal() {
        ensure_crypto_provider();
        for (http, code, status, falls_back) in [
            (401, 0, 401, false),
            (402, 0, 402, false),
            (429, 0, 429, false),
            (200, 401, 401, false),
            (200, 402, 402, false),
            (200, 429, 429, false),
            (200, 400, 400, true),
            (200, 1234, 200, true),
            (500, 0, 500, true),
        ] {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .respond_with(move |request: &wiremock::Request| {
                    if String::from_utf8_lossy(&request.body).contains("tool_call_id") {
                        wiremock::ResponseTemplate::new(http)
                            .set_body_json(serde_json::json!({ "error": { "code": code } }))
                    } else {
                        wiremock::ResponseTemplate::new(200).set_body_string(IMAGE_CALL)
                    }
                })
                .mount(&server)
                .await;
            let client = OpenAiClient::new("k", Some(&server.uri()), false, "open_ai").unwrap();

            let error = run_agent(&client, req_with_rounds(vec![]), &ImageTool, four_rounds())
                .await
                .unwrap_err();

            assert!(
                matches!(error, LlmError::Provider { status: got, .. } if got == status),
                "{http} {code}: {error:?}"
            );
            let requests = server.received_requests().await.unwrap().len();
            assert_eq!(requests, if falls_back { 3 } else { 2 }, "{http} {code}");
        }
    }

    /// A host may close the connection on a body it finds too big, instead of
    /// answering 413. One that takes no connection is just down.
    #[tokio::test]
    async fn a_closed_connection_is_an_image_refusal_but_a_dead_host_is_not() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        ensure_crypto_provider();
        for host_dies in [false, true] {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let answers = [
                    Some(IMAGE_CALL),
                    None,
                    Some(r#"{"choices":[{"message":{"content":"done"}}]}"#),
                ];
                for answer in answers.into_iter().take(if host_dies { 1 } else { 3 }) {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    // The whole request, so that closing is a clean end.
                    let mut request = Vec::new();
                    while !request.ends_with(b"}") {
                        socket.read_buf(&mut request).await.unwrap();
                    }
                    if let Some(body) = answer {
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: {}\r\n\r\n",
                            body.len()
                        );
                        socket.write_all(head.as_bytes()).await.unwrap();
                        socket.write_all(body.as_bytes()).await.unwrap();
                    }
                }
            });
            let client = OpenAiClient::new("k", Some(&url), false, "open_ai").unwrap();
            let refused = std::sync::atomic::AtomicBool::new(false);
            struct Watched<'a>(&'a std::sync::atomic::AtomicBool);
            #[async_trait]
            impl ToolExecutor for Watched<'_> {
                async fn execute(&self, call: &ToolCall) -> ToolResultMessage {
                    ImageTool.execute(call).await
                }

                async fn image_refused(&self, _: &ToolCall, _: ToolImage) -> String {
                    self.0.store(true, std::sync::atomic::Ordering::SeqCst);
                    "description".into()
                }
            }

            let request = req_with_rounds(vec![]);
            let outcome = run_agent(&client, request, &Watched(&refused), four_rounds()).await;

            assert_eq!(outcome.is_err(), host_dies, "{outcome:?}");
            assert_eq!(refused.into_inner(), !host_dies);
            server.await.unwrap();
        }
    }

    #[test]
    fn build_messages_orders_rounds_and_tail() {
        let round1 = ToolCallRound {
            calls: vec![ToolCall {
                id: "X".to_string(),
                name: "save_memory".to_string(),
                arguments: serde_json::json!({"key": "k1", "fact": "f1"}),
                arguments_parse_error: None,
            }],
            results: vec![ToolResultMessage {
                tool_call_id: "X".to_string(),
                tool_name: "save_memory".to_string(),
                content: "Saved memory 'k1'".to_string(),
                image: None,
            }],
            reasoning_content: None,
        };
        let round2 = ToolCallRound {
            calls: vec![ToolCall {
                id: "Y".to_string(),
                name: "delete_memory".to_string(),
                arguments: serde_json::json!({"key": "k2"}),
                arguments_parse_error: None,
            }],
            results: vec![ToolResultMessage {
                tool_call_id: "Y".to_string(),
                tool_name: "delete_memory".to_string(),
                content: "Deleted memory 'k2'".to_string(),
                image: None,
            }],
            reasoning_content: Some("k2 is outdated.".to_string()),
        };

        let mut req = req_with_rounds(vec![round1, round2]);
        req.tail_messages = vec![
            Message {
                reasoning_content: Some("keep it short".into()),
                ..Message::assistant("too long draft")
            },
            Message::user("shorten it"),
        ];
        let msgs = wire_json(&req);

        // Expected layout:
        // [0] system, [1] user,
        // [2] assistant(tool_calls=[X]), [3] tool(tool_call_id=X),
        // [4] assistant(tool_calls=[Y]), [5] tool(tool_call_id=Y),
        // [6] assistant(draft), [7] user(nudge)
        assert_eq!(msgs.len(), 8);
        assert_eq!(msgs[0]["role"], "system");
        assert_eq!(msgs[1]["role"], "user");
        assert!(msgs[1].get("reasoning_content").is_none());
        assert_eq!(msgs[6]["reasoning_content"], "keep it short");

        assert_eq!(msgs[2]["role"], "assistant");
        assert!(msgs[2]["content"].is_null());
        let calls1 = msgs[2]["tool_calls"].as_array().expect("tool_calls array");
        assert_eq!(calls1.len(), 1);
        assert_eq!(calls1[0]["id"], "X");
        assert_eq!(calls1[0]["type"], "function");
        assert_eq!(calls1[0]["function"]["name"], "save_memory");
        // Arguments must be a JSON-encoded *string* per OpenAI spec.
        let args1_str = calls1[0]["function"]["arguments"]
            .as_str()
            .expect("arguments must be a string");
        let args1_parsed: serde_json::Value = serde_json::from_str(args1_str).unwrap();
        assert_eq!(args1_parsed, serde_json::json!({"key": "k1", "fact": "f1"}));

        assert_eq!(msgs[3]["role"], "tool");
        assert_eq!(msgs[3]["tool_call_id"], "X");
        assert_eq!(msgs[3]["content"], "Saved memory 'k1'");

        assert_eq!(msgs[4]["role"], "assistant");
        let calls2 = msgs[4]["tool_calls"].as_array().expect("tool_calls array");
        assert_eq!(calls2[0]["id"], "Y");
        assert_eq!(
            msgs[4]["reasoning_content"], "k2 is outdated.",
            "reasoning_content must be echoed back in the assistant turn"
        );

        assert_eq!(msgs[5]["role"], "tool");
        assert_eq!(msgs[5]["tool_call_id"], "Y");
        assert_eq!(msgs[5]["content"], "Deleted memory 'k2'");

        assert_eq!(msgs[6]["role"], "assistant");
        assert_eq!(msgs[6]["content"], "too long draft");
        assert_eq!(msgs[7]["role"], "user");
        assert_eq!(msgs[7]["content"], "shorten it");
    }

    #[tokio::test]
    async fn empty_tools_omits_tools_field_on_wire() {
        ensure_crypto_provider();
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "choices": [{ "message": { "role": "assistant", "content": "ok" } }]
                })),
            )
            .mount(&server)
            .await;
        let client =
            OpenAiClient::new("k", Some(&format!("{}/v1", server.uri())), false, "open_ai")
                .unwrap();
        let mut req = req_with_rounds(vec![]);
        req.tail_messages = vec![Message::assistant("draft"), Message::user("shorter")];
        crate::client::LlmClient::chat_completion_with_tools(&client, req)
            .await
            .unwrap();
        let received = server.received_requests().await.expect("recorded requests");
        let body: serde_json::Value = serde_json::from_slice(&received[0].body).expect("json body");
        assert!(
            body.get("tools").is_none(),
            "empty tools must be omitted: {body}"
        );
        assert_eq!(body["messages"][2]["role"], "assistant");
        assert_eq!(body["messages"][3]["role"], "user");
    }

    #[test]
    fn parse_tool_call_arguments_malformed_json_returns_error() {
        let raw = r#"{"key":"k" "fact":"f"}"#; // missing comma
        let (args, err) = parse_tool_call_arguments("save_memory", "X", raw);
        assert_eq!(args, serde_json::Value::Null);
        let err = err.expect("parse error must be set");
        let ToolArgsError::Provider {
            error,
            raw: returned_raw,
        } = err
        else {
            panic!("expected Provider variant");
        };
        assert!(!error.is_empty());
        assert_eq!(returned_raw, raw);

        let (_, err) = parse_tool_call_arguments("save_memory", "X", &"x".repeat(1024));
        let Some(ToolArgsError::Provider { raw, .. }) = err else {
            panic!("expected Provider variant");
        };
        assert!(raw.starts_with(&"x".repeat(512)), "{raw}");
        assert!(raw.contains("more chars"), "{raw}");
        assert!(raw.chars().count() < 1024, "{raw}");
    }

    #[test]
    fn openrouter_dialect_is_explicit_not_sniffed() {
        ensure_crypto_provider();
        // A self-hosted OpenRouter-compatible proxy has no "openrouter.ai" in
        // its URL but still speaks the reasoning-object dialect.
        let c =
            OpenAiClient::new("k", Some("https://proxy.internal/v1"), true, "open_router").unwrap();
        let (flat, obj) = c.map_reasoning(Some("high".into()));
        assert!(flat.is_none());
        assert_eq!(obj.map(|r| r.effort), Some("high".to_string()));
    }

    #[test]
    fn plain_openai_dialect_even_on_an_openrouter_url() {
        ensure_crypto_provider();
        let c =
            OpenAiClient::new("k", Some("https://openrouter.ai/api/v1"), false, "open_ai").unwrap();
        let (flat, obj) = c.map_reasoning(Some("high".into()));
        assert_eq!(flat, Some("high".to_string()));
        assert!(obj.is_none());
    }

    /// Regression: the wire layer must not re-introduce an OpenRouter-only
    /// tier gate. Settings validation is the single gate; a compatible
    /// (non-OpenRouter) client sends the tier verbatim.
    #[tokio::test]
    async fn compatible_dialect_sends_service_tier_verbatim() {
        ensure_crypto_provider();
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/v1/chat/completions"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "choices": [{ "message": { "role": "assistant", "content": "ok" } }]
                })),
            )
            .mount(&server)
            .await;
        let client =
            OpenAiClient::new("k", Some(&format!("{}/v1", server.uri())), false, "open_ai")
                .unwrap();
        let req = ChatCompletionRequest {
            model: "m".to_string(),
            messages: vec![crate::types::Message::user("hi")],
            reasoning_effort: None,
            service_tier: Some("flex".to_string()),
            trace: TraceIds::default(),
        };
        let text = crate::client::LlmClient::chat_completion(&client, req)
            .await
            .unwrap();
        assert_eq!(text, "ok");
        let received = server.received_requests().await.expect("recorded requests");
        assert_eq!(received.len(), 1);
        let body: serde_json::Value = serde_json::from_slice(&received[0].body).expect("json body");
        assert_eq!(body["service_tier"], "flex");
    }

    #[tokio::test]
    async fn required_tool_is_sent_as_named_tool_choice() {
        ensure_crypto_provider();
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "choices": [{ "message": { "role": "assistant", "content": "ok" } }]
                })),
            )
            .mount(&server)
            .await;
        let client =
            OpenAiClient::new("k", Some(&format!("{}/v1", server.uri())), false, "open_ai")
                .unwrap();
        let mut req = req_with_rounds(vec![]);
        req.required_tool = Some("web_search".into());
        crate::client::LlmClient::chat_completion_with_tools(&client, req)
            .await
            .unwrap();
        let received = server.received_requests().await.expect("recorded requests");
        let body: serde_json::Value = serde_json::from_slice(&received[0].body).expect("json body");
        assert_eq!(body["tool_choice"]["function"]["name"], "web_search");
    }

    #[test]
    fn api_usage_parses_openrouter_cost() {
        let usage: ApiUsage = serde_json::from_value(serde_json::json!({
            "prompt_tokens": 194,
            "completion_tokens": 2,
            "total_tokens": 196,
            "cost": 0.0125
        }))
        .unwrap();
        let parsed = usage.to_token_usage().expect("usage present");
        assert_eq!(parsed.input_tokens, 194);
        assert_eq!(parsed.output_tokens, 2);
        assert_eq!(parsed.cost_usd, Some(0.0125));
    }

    #[test]
    fn api_usage_cost_only_is_still_usage() {
        let usage: ApiUsage = serde_json::from_value(serde_json::json!({
            "cost": 0.0
        }))
        .unwrap();
        let parsed = usage.to_token_usage().expect("zero cost is usage");
        assert_eq!(parsed.input_tokens, 0);
        assert_eq!(parsed.output_tokens, 0);
        assert_eq!(parsed.cost_usd, Some(0.0));
    }
}
