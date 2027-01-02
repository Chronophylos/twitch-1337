//! Shared request/response types used by all providers.

use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

/// The conversation role of a [`Message`]. Wire format is the lowercase
/// variant name; matches what every supported provider expects on the
/// `role` field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        })
    }
}

/// A message in a chat completion conversation.
#[derive(Debug, Clone)]
pub struct Message {
    pub role: Role,
    pub content: String,
    /// On an earlier answer of the model: what it thought before it.
    pub reasoning_content: Option<String>,
}

impl Message {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: Role::System,
            content: content.into(),
            reasoning_content: None,
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: content.into(),
            reasoning_content: None,
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: content.into(),
            reasoning_content: None,
        }
    }

    pub fn tool(content: impl Into<String>) -> Self {
        Self {
            role: Role::Tool,
            content: content.into(),
            reasoning_content: None,
        }
    }
}

/// An image a tool result shows to the model. `Debug` leaves the data out, so
/// it cannot reach a log.
#[derive(Clone)]
pub struct ToolImage {
    /// Shared, because every later round of the run sends it again.
    data_url: Arc<String>,
    caption: String,
}

impl ToolImage {
    /// `data_url` is `data:image/...;base64,...`. `caption` is text placed
    /// right before the image, to say where it comes from.
    pub fn new(data_url: String, caption: String) -> Self {
        Self {
            data_url: Arc::new(data_url),
            caption,
        }
    }

    pub fn data_url(&self) -> &str {
        &self.data_url
    }

    pub fn caption(&self) -> &str {
        &self.caption
    }
}

impl fmt::Debug for ToolImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolImage")
            .field("bytes", &self.data_url.len())
            .field("caption", &self.caption)
            .finish()
    }
}

/// A tool result message returned after executing a tool call.
#[derive(Debug, Clone)]
pub struct ToolResultMessage {
    pub tool_call_id: String,
    /// The name of the tool that was invoked.
    pub tool_name: String,
    pub content: String,
    pub image: Option<ToolImage>,
}

impl ToolResultMessage {
    /// Build a tool-result message that mirrors the call's `id` and `name`.
    /// OpenAI matches results to calls by `tool_call_id`.
    pub fn for_call(call: &ToolCall, content: impl Into<String>) -> Self {
        Self {
            tool_call_id: call.id.clone(),
            tool_name: call.name.clone(),
            content: content.into(),
            image: None,
        }
    }
}

/// One round of tool calling: the assistant's `tool_calls` and the matching
/// `tool` role results. Strict providers require the assistant turn carrying
/// `tool_calls` to precede the results referencing its `tool_call_id`s, so
/// multi-round loops must thread both halves back into the next request.
#[derive(Debug, Clone)]
pub struct ToolCallRound {
    pub calls: Vec<ToolCall>,
    pub results: Vec<ToolResultMessage>,
    /// DeepSeek and other thinking models return a `reasoning_content` field
    /// alongside tool calls; they require it to be echoed back verbatim in the
    /// reconstructed assistant turn, or they reject the request with a 400.
    pub reasoning_content: Option<String>,
}

/// Identity hints forwarded as standard OpenAI body fields. OpenRouter's
/// Langfuse broadcast maps `user` to `userId` and `session_id` to Session ID
/// in the trace UI. Providers that don't recognize the fields
/// silently ignore them.
#[derive(Debug, Clone, Default, Serialize)]
pub struct TraceIds {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// Request for a chat completion.
#[derive(Debug, Clone)]
pub struct ChatCompletionRequest {
    pub model: String,
    pub messages: Vec<Message>,
    /// Optional reasoning effort hint (provider/model-specific values).
    pub reasoning_effort: Option<String>,
    /// Optional `service_tier` (`"flex"` | `"priority"`). Accepted by
    /// OpenRouter and OpenAI-compatible aggregators (NanoGPT); gated by
    /// `caps().service_tier` in settings validation, so the wire layer
    /// passes it through verbatim.
    pub service_tier: Option<String>,
    pub trace: TraceIds,
}

/// Request for a chat completion with tool support.
#[derive(Debug, Clone)]
pub struct ToolChatCompletionRequest {
    pub model: String,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolDefinition>,
    /// Optional reasoning effort hint (provider/model-specific values).
    pub reasoning_effort: Option<String>,
    /// Optional OpenRouter `service_tier`. See [`ChatCompletionRequest`].
    pub service_tier: Option<String>,
    /// Prior tool-call rounds, threaded back in order.
    pub prior_rounds: Vec<ToolCallRound>,
    /// Messages appended after `prior_rounds` (e.g. a follow-up user nudge
    /// after the assistant already answered in a multi-round turn).
    pub tail_messages: Vec<Message>,
    /// Force the reply to be a call to this tool (OpenAI `tool_choice`).
    /// [`crate::run_agent`] clears it after the first tool round.
    pub required_tool: Option<String>,
    pub trace: TraceIds,
}

/// Definition of a tool the LLM can call.
#[derive(Debug, Clone, Serialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

impl ToolDefinition {
    /// Build a `ToolDefinition` whose `parameters` schema is derived from
    /// `T` via [`schemars`]. Pairs with [`ToolCall::parse_args`] to keep
    /// the LLM-facing schema and the deserialize target in sync.
    pub fn derived<T: schemars::JsonSchema>(
        name: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        let schema = schemars::schema_for!(T);
        #[expect(
            clippy::expect_used,
            reason = "a schemars Schema is plain JSON; serializing it cannot fail"
        )]
        let parameters = serde_json::to_value(schema)
            .expect("JSON Schema serialization is infallible for derived types");
        Self {
            name: name.into(),
            description: description.into(),
            parameters,
        }
    }
}

/// A single tool call returned by the LLM.
///
/// Executors MUST check `arguments_parse_error` before inspecting `arguments`:
/// when set, the provider returned an unparseable payload and `arguments` is
/// `Value::Null`. Acting on the empty `arguments` would make a malformed call
/// indistinguishable from a genuinely empty one.
#[derive(Debug, Clone, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Value,
    /// Set when the provider delivered `arguments` as an unparseable string
    /// (OpenAI-compatible APIs only).
    #[serde(default)]
    pub arguments_parse_error: Option<ToolArgsError>,
}

impl ToolCall {
    /// Parse the call's `arguments` into a typed struct. If the provider
    /// already flagged the payload as unparseable, the existing
    /// [`ToolArgsError::Provider`] is returned. Otherwise the call's
    /// `arguments` is deserialized into `T`.
    pub fn parse_args<T: serde::de::DeserializeOwned>(&self) -> Result<T, ToolArgsError> {
        if let Some(err) = &self.arguments_parse_error {
            return Err(err.clone());
        }
        serde_json::from_value(self.arguments.clone()).map_err(Into::into)
    }
}

/// Error from interpreting a tool call's `arguments` payload. The `Provider`
/// variant is set programmatically by the OpenAI provider when the LLM
/// returned an unparseable JSON string. The `Deserialize` variant is produced
/// by [`ToolCall::parse_args`] when the caller-supplied target type cannot
/// be built from the parsed JSON value.
#[derive(Debug, Clone, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToolArgsError {
    #[error("provider returned malformed arguments: {error}")]
    Provider { error: String, raw: String },
    #[error("could not deserialize arguments: {error}")]
    Deserialize { error: String },
}

impl From<serde_json::Error> for ToolArgsError {
    fn from(e: serde_json::Error) -> Self {
        ToolArgsError::Deserialize {
            error: e.to_string(),
        }
    }
}

/// Response from a tool-calling chat completion.
#[derive(Debug, Clone)]
pub enum ToolChatCompletionResponse {
    /// The model returned a text response.
    Message {
        text: String,
        reasoning_content: Option<String>,
    },
    ToolCalls {
        calls: Vec<ToolCall>,
        /// Present on thinking/reasoning models (e.g. DeepSeek); must be
        /// echoed back in the assistant turn of subsequent requests.
        reasoning_content: Option<String>,
    },
}

impl ToolChatCompletionResponse {
    /// An answer without reasoning.
    pub fn text(text: String) -> Self {
        Self::Message {
            text,
            reasoning_content: None,
        }
    }
}
