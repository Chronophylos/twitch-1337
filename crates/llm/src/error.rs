//! Error type for the `llm` crate.

use reqwest::header::HeaderMap;
use serde_json::Value;
use thiserror::Error;
use twitch_1337_outbound::{BodyError, TracedResponse};

use crate::reason::ProviderReason;

pub type Result<T> = std::result::Result<T, LlmError>;

#[derive(Debug, Error)]
pub enum LlmError {
    #[error("HTTP transport error")]
    Http(#[from] reqwest::Error),

    #[error("invalid header value")]
    Header(#[from] reqwest::header::InvalidHeaderValue),

    #[error("provider returned status {status}: {reason}")]
    Provider {
        status: u16,
        reason: Box<ProviderReason>,
    },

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
    /// A [`Self::Provider`] in our own words, so without chat in `message`.
    pub fn provider(status: u16, message: impl Into<String>) -> Self {
        Self::Provider {
            status,
            reason: Box::new(message.into().into()),
        }
    }

    /// The error of a response with an error status. `api_key` is cut out of
    /// what the provider wrote.
    pub async fn from_response(response: TracedResponse, api_key: &str) -> Self {
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        // Without a body, the status and the headers still say something.
        let answer = response.text().await.unwrap_or_default();
        let reason = ProviderReason::new(status, &headers, &answer, api_key);
        Self::Provider {
            status,
            reason: Box::new(reason),
        }
    }

    /// The error inside an HTTP 200 answer, or `None` for a normal one.
    /// OpenRouter puts it at the top level, or on the choice next to what the
    /// model had written so far. In the second case such a partial answer is
    /// still an answer.
    pub fn in_answer(body: &Value, api_key: &str) -> Option<Self> {
        let choice = &body["choices"][0];
        let message = &choice["message"];
        let partial = message["content"]
            .as_str()
            .is_some_and(|text| !text.trim().is_empty())
            || message["tool_calls"]
                .as_array()
                .is_some_and(|calls| !calls.is_empty());
        // An `error` with nothing useful inside is not an error.
        let useful = |error: &&Value| {
            error["message"].is_string()
                || error.get("code").is_some()
                || error.get("metadata").is_some()
        };
        let error = Some(&body["error"])
            .filter(useful)
            .or_else(|| (!partial).then_some(&choice["error"]).filter(useful))?;
        // The `code` if that is an HTTP error status, as on OpenRouter.
        let status = error["code"]
            .as_u64()
            .and_then(|code| u16::try_from(code).ok())
            .filter(|code| (400..=599).contains(code))
            .unwrap_or(200);
        let reason = ProviderReason::from_json(
            status,
            &HeaderMap::new(),
            body,
            error,
            &error.to_string(),
            api_key,
        );
        Some(Self::Provider {
            status,
            reason: Box::new(reason),
        })
    }

    /// serde quotes a string that has the wrong type, and it can be chat.
    pub(crate) fn decode(stage: &'static str, source: serde_json::Error) -> Self {
        let text = source.to_string();
        let source = match (text.find('"'), text.rfind('"')) {
            (Some(start), Some(end)) if start < end => {
                serde::de::Error::custom(format!("{}...{}", &text[..=start], &text[end..]))
            }
            _ => source,
        };
        Self::Decode { stage, source }
    }

    /// Whether `other` fails for the same reason, so a caller that repeats a
    /// request need not log it again.
    pub fn is_same_reason(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Provider { status, reason },
                Self::Provider {
                    status: other_status,
                    reason: other_reason,
                },
            ) => status == other_status && reason.is_same(other_reason),
            _ => self.variant_name() == other.variant_name(),
        }
    }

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
