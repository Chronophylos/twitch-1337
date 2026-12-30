//! Provider-agnostic LLM client for twitch-1337.

pub mod agent;
pub mod decision;
pub mod error;
pub mod openai;

mod client;
mod reason;
mod types;
mod usage;
mod util;

pub use agent::{
    AgentOpts, AgentOutcome, IMAGE_REFUSED, TOOL_BUDGET_EXHAUSTED, ToolExecutor, execute_tool,
    run_agent,
};
pub use client::LlmClient;
pub use error::{LlmError, Result};
pub use openai::OpenAiClient;
pub use reason::ProviderReason;
pub use types::{
    ChatCompletionRequest, Message, Role, ToolArgsError, ToolCall, ToolCallRound,
    ToolChatCompletionRequest, ToolChatCompletionResponse, ToolDefinition, ToolImage,
    ToolResultMessage, TraceIds,
};
pub use usage::{TokenUsage, set_usage_hook};
