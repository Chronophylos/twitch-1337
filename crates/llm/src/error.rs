//! Error type for the `llm` crate.

use thiserror::Error;
use twitch_1337_outbound::BodyError;

pub type Result<T> = std::result::Result<T, LlmError>;

#[derive(Debug, Error)]
pub enum LlmError {
    #[error("HTTP transport error")]
    Http(#[from] reqwest::Error),

    #[error("invalid header value")]
    Header(#[from] reqwest::header::InvalidHeaderValue),

    #[error("provider returned status {status}: {body}")]
    Provider { status: u16, body: String },

    #[error("provider response is too large")]
    TooLarge(#[source] BodyError),

    #[error("failed to decode response ({stage})")]
    Decode {
        stage: &'static str,
        #[source]
        source: serde_json::Error,
    },

    #[error("provider returned an empty response")]
    EmptyResponse,

    #[error("request timed out")]
    Timeout,

    #[error("request cancelled")]
    Cancelled,
}

impl From<BodyError> for LlmError {
    fn from(error: BodyError) -> Self {
        match error {
            BodyError::Read(error) => Self::Http(error),
            too_large @ BodyError::TooLarge { .. } => Self::TooLarge(too_large),
        }
    }
}

impl LlmError {
    /// Variant name, recorded as `error.type` on the `chat` span. For logs
    /// that must not contain the provider's answer.
    pub fn variant_name(&self) -> &'static str {
        match self {
            Self::Http(_) => "Http",
            Self::Header(_) => "Header",
            Self::Provider { .. } => "Provider",
            Self::TooLarge(_) => "TooLarge",
            Self::Decode { .. } => "Decode",
            Self::EmptyResponse => "EmptyResponse",
            Self::Timeout => "Timeout",
            Self::Cancelled => "Cancelled",
        }
    }
}
