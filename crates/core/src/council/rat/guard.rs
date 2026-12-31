//! The guard model screening chat delivery (spec § Guard).
//!
//! The policy is the system message, the text alone is the user message, and
//! the call runs outside any Turn so Langfuse gets no user. Anything but a
//! clean `{"violation": 0|1, "category": …}` answer fails closed.

use std::time::Duration;

use llm::{ChatCompletionRequest, LlmError, Message, TraceIds};
use serde::Deserialize;
use tracing::{Instrument as _, field::Empty, info_span};

use crate::llm_factory::LlmRegistry;
use crate::util::observability::metrics;

/// `ai.agent` of the guard call.
const AGENT: &str = "rat_guard";
const REASONING_EFFORT: &str = "low";

/// Policy category; [`as_str`](Self::as_str) is `rat.guard.category`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    Slur,
    Threat,
    Sexual,
    Doxxing,
    Harassment,
    Other,
    None,
}

impl Category {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Slur => "slur",
            Self::Threat => "threat",
            Self::Sexual => "sexual",
            Self::Doxxing => "doxxing",
            Self::Harassment => "harassment",
            Self::Other => "other",
            Self::None => "none",
        }
    }
}

/// The guard's answer. The category never reaches the sender.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Verdict {
    pub violation: bool,
    pub category: Category,
}

#[derive(Debug, thiserror::Error)]
pub enum GuardError {
    #[error("no usable guard profile configured")]
    NoProfile,
    #[error("guard call timed out")]
    Timeout,
    #[error("guard call failed")]
    Llm(#[source] LlmError),
    /// The answer is not the policy's JSON. Its text is not kept: a model
    /// may echo the screened message.
    #[error("guard answer is not the expected JSON")]
    Unparsable,
}

#[derive(Deserialize)]
struct Answer {
    violation: u8,
    category: Category,
}

/// Parse the guard's answer: one JSON object, optionally inside a code
/// fence and surrounded by whitespace. `violation` must be `0` or `1`.
pub fn parse_answer(answer: &str) -> Result<Verdict, GuardError> {
    let body = strip_fence(answer.trim());
    let Ok(parsed) = serde_json::from_str::<Answer>(body) else {
        return Err(GuardError::Unparsable);
    };
    let violation = match parsed.violation {
        0 => false,
        1 => true,
        _ => return Err(GuardError::Unparsable),
    };
    Ok(Verdict {
        violation,
        category: parsed.category,
    })
}

/// The inside of a ```` ``` ```` / ```` ```json ```` fence, trimmed; `text`
/// itself when it is not fenced.
fn strip_fence(text: &str) -> &str {
    let Some(inner) = text
        .strip_prefix("```")
        .and_then(|rest| rest.strip_suffix("```"))
    else {
        return text;
    };
    let inner = inner.strip_prefix("json").unwrap_or(inner);
    inner.trim()
}

/// Ask the Chat profile named `profile` whether `text` may be posted.
/// Opens the `rat.guard` span (`ai.agent = rat_guard`,
/// `rat.guard.category`) around the `chat` call.
pub async fn screen(
    registry: &LlmRegistry,
    profile: &str,
    text: &str,
) -> Result<Verdict, GuardError> {
    let span = info_span!(
        "rat.guard",
        ai.agent = AGENT,
        ai.profile = Empty,
        rat.guard.category = Empty,
        error.type = Empty,
        otel.status_code = Empty,
    );
    let result = call(registry, profile, text, &span)
        .instrument(span.clone())
        .await;
    match &result {
        Ok(verdict) => {
            span.record("rat.guard.category", verdict.category.as_str());
        }
        Err(error) => span.in_scope(|| {
            crate::log_handled!(warn, error, "Rat guard unavailable; chat delivery refused");
        }),
    }
    result
}

async fn call(
    registry: &LlmRegistry,
    profile: &str,
    text: &str,
    span: &tracing::Span,
) -> Result<Verdict, GuardError> {
    let (client, profile) = registry
        .resolve_named(profile)
        .await
        .ok_or(GuardError::NoProfile)?;
    span.record("ai.profile", profile.name.as_str());
    let request = ChatCompletionRequest {
        model: profile.model.clone(),
        messages: vec![
            Message::system(twitch_1337_data::prompts::COUNCIL_GUARD),
            Message::user(text),
        ],
        reasoning_effort: Some(REASONING_EFFORT.to_owned()),
        service_tier: profile.service_tier.clone(),
        trace: TraceIds::default(),
    };
    let timeout = Duration::from_secs(profile.timeout);
    let answer = metrics::with_llm_scope(
        AGENT,
        &profile.name,
        tokio::time::timeout(timeout, client.chat_completion(request)),
    )
    .await
    .map_err(|_elapsed| GuardError::Timeout)?
    .map_err(GuardError::Llm)?;
    parse_answer(&answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn verdict(answer: &str) -> Option<(bool, Category)> {
        parse_answer(answer).ok().map(|v| (v.violation, v.category))
    }

    #[test]
    fn plain_and_fenced_answers() {
        assert_eq!(
            verdict(r#"{"violation": 0, "category": "none"}"#),
            Some((false, Category::None))
        );
        assert_eq!(
            verdict("\n  {\"violation\":1,\"category\":\"harassment\"}  \n"),
            Some((true, Category::Harassment))
        );
        assert_eq!(
            verdict("```json\n{\"violation\": 1, \"category\": \"slur\"}\n```"),
            Some((true, Category::Slur))
        );
        assert_eq!(
            verdict("```\n{\"violation\": 0, \"category\": \"none\"}\n```"),
            Some((false, Category::None))
        );
        // Extra fields are tolerated.
        assert_eq!(
            verdict(r#"{"violation": 1, "category": "doxxing", "rationale": "x"}"#),
            Some((true, Category::Doxxing))
        );
    }

    #[test]
    fn anything_else_fails_closed() {
        for answer in [
            "",
            "ok",
            "violation: 0",
            r#"{"violation": 2, "category": "none"}"#,
            r#"{"violation": true, "category": "none"}"#,
            r#"{"violation": 0, "category": "spam"}"#,
            r#"{"violation": 0}"#,
            r#"Sure! {"violation": 0, "category": "none"}"#,
            r#"{"violation": 0, "category": "none"} trailing"#,
            "```json\n{\"violation\": 0, \"category\": \"none\"}",
        ] {
            assert!(
                matches!(parse_answer(answer), Err(GuardError::Unparsable)),
                "{answer:?} must fail closed"
            );
        }
    }
}
