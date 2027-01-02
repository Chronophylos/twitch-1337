//! Prepare a user-facing agent chat line.
//!
//! After the tool loop, Aurora's text is read again by the model if her profile
//! asks for it ([`check_agent_reply`]). Then the final text is sanitized,
//! rewritten once if it exceeds [`ReplyLimits::soft`], and clamped to
//! [`ReplyLimits::hard`] only as a fallback. The 480-byte IRC clamp must not run
//! on this path.

use std::time::Duration;

use llm::{
    ChatCompletionRequest, LlmClient, Message, Role, ToolCallRound, ToolChatCompletionRequest,
    ToolChatCompletionResponse, TraceIds,
};
use tracing::{debug, warn};

use crate::ai::proactive::speech;
use crate::twitch::chat_sender::collapse_control_and_whitespace;

/// Character ceilings for one agent reply: reword above `soft`, trim above `hard`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplyLimits {
    /// Rewrite once if the cleaned draft is longer than this.
    pub soft: usize,
    /// Ellipsis-clamp if the line is still longer after the rewrite (or if it failed).
    pub hard: usize,
}

impl ReplyLimits {
    /// Grok keeps today's shared 490/490 reword-and-clamp. Aurora reads
    /// `ai.aurora.reply_{soft,hard}_chars` instead.
    pub const GROK: Self = Self {
        soft: 490,
        hard: 490,
    };
}

pub struct RewordOpts {
    pub model: String,
    pub timeout: Duration,
    pub reasoning_effort: Option<String>,
    pub service_tier: Option<String>,
    pub trace: TraceIds,
    /// Turn messages (system + user) that produced the draft, reused so the
    /// rewrite keeps the agent's persona, formatting rules, and prompt cache.
    pub messages: Vec<Message>,
    /// Tool-call rounds executed before the draft, preserved ahead of the
    /// draft assistant turn.
    pub prior_rounds: Vec<ToolCallRound>,
}

/// Collapse control chars, then trim. Whitespace-only drafts become empty
/// so the caller can stay silent instead of sending a single space to Helix
/// (which rejects it as [`crate::twitch::mouth::SpeakError::Empty`]).
fn collapse_user_facing_line(draft: &str) -> String {
    collapse_control_and_whitespace(clean_user_facing_ai_response(draft))
        .trim()
        .to_string()
}

/// Most of the chat [`check_agent_reply`] shows, counted from its end.
const CHECK_CHAT_BYTES: usize = 5_000;
/// Most of one tool result it shows.
const CHECK_TOOL_RESULT_BYTES: usize = 2_000;

/// What a reply is checked against, besides the turn's tool results.
pub struct CheckMaterial<'a> {
    /// Recent Chat up to Aurora's first answer.
    pub recent_chat: &'a str,
    /// What follows it.
    pub exchanges: &'a [Message],
    /// Fenced sheet of whoever asked. Empty if there is none.
    pub speaker_sheet: &'a str,
    /// Who wrote `message`.
    pub author: &'a str,
    pub message: &'a str,
}

fn check_prompt(material: &CheckMaterial<'_>, rounds: &[ToolCallRound], line: &str) -> String {
    let mut chat = material.recent_chat.to_owned();
    for message in material.exchanges {
        chat.push('\n');
        if message.role == Role::Assistant {
            chat.push_str("Aurora: ");
        }
        chat.push_str(&message.content);
    }
    let start = chat.ceil_char_boundary(chat.len().saturating_sub(CHECK_CHAT_BYTES));
    let mut prompt = chat[start..].trim().to_owned();
    if !material.speaker_sheet.is_empty() {
        prompt.push_str("\n\n## Notizen zum Sprecher\n");
        prompt.push_str(material.speaker_sheet);
    }
    let mut results = rounds.iter().flat_map(|round| &round.results).peekable();
    if results.peek().is_some() {
        prompt.push_str("\n\n## Tool-Ergebnisse");
    }
    for result in results {
        let end = result.content.floor_char_boundary(CHECK_TOOL_RESULT_BYTES);
        prompt.push_str(&format!(
            "\n{}: {}",
            result.tool_name,
            &result.content[..end]
        ));
        if end < result.content.len() {
            prompt.push_str(" … (gekürzt)");
        }
    }
    prompt.push_str(&format!(
        "\n\nNachricht von {}:\n\n{}\n\n## Auroras Zeile\n{line}",
        material.author, material.message
    ));
    prompt
}

/// Let the model read Aurora's `draft` again, without her memory and persona,
/// and return what it makes of it. Qwen4 reaches for jokes nobody can follow,
/// and sees that only in a fresh conversation. The draft is kept if the check
/// fails or answers with a remark or a command, and if the draft itself is a
/// command or nothing to say.
pub async fn check_agent_reply(
    llm: &dyn LlmClient,
    draft: &str,
    material: &CheckMaterial<'_>,
    opts: &RewordOpts,
) -> String {
    let line = collapse_user_facing_line(draft);
    let is_reply =
        |line: &str| !line.is_empty() && !speech::is_command(line) && !speech::is_silence(line);
    if !is_reply(&line) {
        return line;
    }
    let request = ChatCompletionRequest {
        model: opts.model.clone(),
        messages: vec![
            Message::system(twitch_1337_data::prompts::AURORA_CHECK.trim()),
            Message::user(check_prompt(material, &opts.prior_rounds, &line)),
        ],
        reasoning_effort: opts.reasoning_effort.clone(),
        service_tier: opts.service_tier.clone(),
        trace: opts.trace.clone(),
    };
    let checked = match tokio::time::timeout(opts.timeout, llm.chat_completion(request)).await {
        Ok(Ok(text)) => collapse_user_facing_line(&text),
        Ok(Err(error)) => {
            warn!(?error, "reply check failed, sending the draft");
            return line;
        }
        Err(_) => {
            warn!(
                timeout_s = opts.timeout.as_secs(),
                "reply check timed out, sending the draft"
            );
            return line;
        }
    };
    let keeps_links = line
        .split(' ')
        .filter(|word| word.contains("https://"))
        .all(|link| checked.contains(link.trim_end_matches(['.', ',', ')'])));
    if !is_reply(&checked) || !keeps_links {
        return line;
    }
    checked
}

/// Sanitize `draft`, optionally rewrite it once if it is over `limits.soft`
/// characters, then clamp to `limits.hard`.
pub async fn prepare_agent_reply(
    llm: &dyn LlmClient,
    draft: &str,
    opts: &RewordOpts,
    limits: &ReplyLimits,
) -> String {
    let cleaned = collapse_user_facing_line(draft);
    if cleaned.chars().count() <= limits.soft {
        return cleaned;
    }

    debug!(
        chars = cleaned.chars().count(),
        soft = limits.soft,
        hard = limits.hard,
        "agent reply over soft limit, requesting one rewrite"
    );

    let mut tail_messages = Vec::with_capacity(2);
    tail_messages.push(Message::assistant(cleaned.clone()));
    tail_messages.push(Message::user(format!(
        "Your reply is {} characters, over the {} character limit. Shorten it to at most {} characters in the same voice, language, and formatting rules (including emote spacing). Copy any link unchanged. Reply with only the shortened single-line message.",
        cleaned.chars().count(),
        limits.soft,
        limits.soft
    )));

    let request = ToolChatCompletionRequest {
        model: opts.model.clone(),
        messages: opts.messages.clone(),
        tools: Vec::new(),
        reasoning_effort: opts.reasoning_effort.clone(),
        service_tier: opts.service_tier.clone(),
        prior_rounds: opts.prior_rounds.clone(),
        tail_messages,
        required_tool: None,
        trace: opts.trace.clone(),
    };

    let rewritten =
        match tokio::time::timeout(opts.timeout, llm.chat_completion_with_tools(request)).await {
            Ok(Ok(ToolChatCompletionResponse::Message { text, .. })) => {
                let line = collapse_user_facing_line(&text);
                if line.is_empty() {
                    warn!("agent rewrite returned empty, clamping original");
                    None
                } else {
                    Some(line)
                }
            }
            Ok(Ok(ToolChatCompletionResponse::ToolCalls { .. })) => {
                warn!("agent rewrite returned tool calls unexpectedly, clamping original");
                None
            }
            Ok(Err(error)) => {
                warn!(?error, "agent rewrite failed, clamping original");
                None
            }
            Err(_) => {
                warn!(
                    timeout_s = opts.timeout.as_secs(),
                    "agent rewrite timed out, clamping original"
                );
                None
            }
        };
    let to_send = rewritten.unwrap_or(cleaned);
    if to_send.chars().count() <= limits.hard {
        to_send
    } else {
        clamp_chars(&to_send, limits.hard)
    }
}

fn clean_user_facing_ai_response(text: &str) -> &str {
    let trimmed = text.trim_start();
    for marker in ["thought", "analysis", "final"] {
        let Some(prefix) = trimmed.get(..marker.len()) else {
            continue;
        };
        if !prefix.eq_ignore_ascii_case(marker) {
            continue;
        }

        let rest = &trimmed[marker.len()..];
        if !rest.starts_with(char::is_whitespace) {
            continue;
        }

        if let Some((_, message)) = rest.trim_start().split_once('|') {
            return message.trim_start();
        }
    }

    text
}

/// Cut `text` to `max_chars` with an ellipsis. If the cut would damage or drop
/// the last link, the text before the link is cut instead: half a link is
/// useless. Not for a link that would take most of the reply, and not if that
/// cut would hit another link.
fn clamp_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    const ELLIPSIS: char = '…';
    let keep = max_chars.saturating_sub(1);
    if let Some(at) = text.rfind("https://") {
        let start = text[..at].rfind(' ').map_or(0, |space| space + 1);
        let end = text[at..].find(' ').map_or(text.len(), |len| at + len);
        let link = &text[start..end];
        let link_chars = link.chars().count();
        if text[..end].chars().count() >= keep && link_chars <= max_chars / 2 {
            let before: String = text.chars().take(max_chars - link_chars - 2).collect();
            let word = before.rfind(' ').map_or(0, |space| space + 1);
            let cuts_a_link = text[word..]
                .split(' ')
                .next()
                .is_some_and(|word| word.contains("https://"));
            if !cuts_a_link {
                return format!("{before}{ELLIPSIS} {link}");
            }
        }
    }
    let mut out: String = text.chars().take(keep).collect();
    out.push(ELLIPSIS);
    out
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use async_trait::async_trait;
    use llm::{
        ChatCompletionRequest, LlmClient, LlmError, ToolChatCompletionRequest,
        ToolChatCompletionResponse, TraceIds,
    };

    use super::*;

    enum Scripted {
        Text(String),
        Error,
        Sleep(Duration),
    }

    struct ScriptedClient {
        queue: Mutex<Vec<Scripted>>,
        tool_calls: Mutex<Vec<ToolChatCompletionRequest>>,
    }

    impl ScriptedClient {
        fn new(steps: Vec<Scripted>) -> Self {
            Self {
                queue: Mutex::new(steps),
                tool_calls: Mutex::new(Vec::new()),
            }
        }

        fn tool_calls(&self) -> Vec<ToolChatCompletionRequest> {
            self.tool_calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl LlmClient for ScriptedClient {
        async fn chat_completion(&self, _request: ChatCompletionRequest) -> llm::Result<String> {
            let step = self.queue.lock().unwrap().pop();
            match step {
                Some(Scripted::Text(s)) => Ok(s),
                Some(Scripted::Error) => Err(LlmError::EmptyResponse),
                Some(Scripted::Sleep(d)) => {
                    tokio::time::sleep(d).await;
                    Ok("late".into())
                }
                None => Err(LlmError::provider(0, "no response queued")),
            }
        }

        async fn chat_completion_with_tools(
            &self,
            request: ToolChatCompletionRequest,
        ) -> llm::Result<ToolChatCompletionResponse> {
            self.tool_calls.lock().unwrap().push(request);
            let step = self.queue.lock().unwrap().pop();
            match step {
                Some(Scripted::Text(s)) => Ok(ToolChatCompletionResponse::text(s)),
                Some(Scripted::Error) => Err(LlmError::EmptyResponse),
                Some(Scripted::Sleep(d)) => {
                    tokio::time::sleep(d).await;
                    Ok(ToolChatCompletionResponse::text("late".into()))
                }
                None => Err(LlmError::provider(0, "no response queued")),
            }
        }
    }

    fn opts() -> RewordOpts {
        RewordOpts {
            model: "test-model".into(),
            timeout: Duration::from_secs(5),
            reasoning_effort: Some("low".into()),
            service_tier: None,
            trace: TraceIds {
                user: Some("alice".into()),
                session_id: Some("sess".into()),
            },
            messages: vec![Message::system("aurora system"), Message::user("hi")],
            prior_rounds: Vec::new(),
        }
    }

    /// A bad check must never cost chat the reply, a link or a command.
    #[tokio::test]
    async fn a_checked_reply_falls_back_to_the_draft() {
        let material = CheckMaterial {
            recent_chat: "## Recent chat (#chan)\n[12:00] alice: moin",
            exchanges: &[],
            speaker_sheet: "",
            author: "Alice",
            message: "wie gehts",
        };
        let text = |s: &str| Scripted::Text(s.into());
        let sleep = Scripted::Sleep(Duration::from_secs(5));
        let link = "schau: https://a.example/x#Key9.";
        for (draft, step, want) in [
            ("wirr", text("klar\n"), "klar"),
            ("wirr", text(" \n"), "wirr"),
            ("wirr", Scripted::Error, "wirr"),
            ("wirr", sleep, "wirr"),
            ("wirr", text("(unverändert)"), "wirr"),
            (
                "probier !gamba all",
                text("!gamba all"),
                "probier !gamba all",
            ),
            (link, text("schau selbst"), link),
            (
                link,
                text("da: https://a.example/x#Key9"),
                "da: https://a.example/x#Key9",
            ),
            ("!afk essen", text("afk"), "!afk essen"),
            ("(schweigt)", text("moin"), "(schweigt)"),
        ] {
            let llm = ScriptedClient::new(vec![step]);
            let opts = RewordOpts {
                timeout: Duration::from_millis(50),
                ..opts()
            };
            let out = check_agent_reply(&llm, draft, &material, &opts).await;
            assert_eq!(out, want, "{draft}");
        }
    }

    #[tokio::test]
    async fn blank_rewrite_clamps_original() {
        for rewrite in ["", "  \n\t  "] {
            let draft = "z".repeat(ReplyLimits::GROK.hard + 5);
            let llm = ScriptedClient::new(vec![Scripted::Text(rewrite.into())]);
            let out = prepare_agent_reply(&llm, &draft, &opts(), &ReplyLimits::GROK).await;
            assert_eq!(out.chars().count(), ReplyLimits::GROK.hard, "{rewrite:?}");
            assert!(out.starts_with('z'), "{rewrite:?}");
            assert!(out.ends_with('…'), "{rewrite:?}");
        }
    }

    #[tokio::test]
    async fn rewrite_that_is_still_overlong_is_clamped() {
        let original = "a".repeat(ReplyLimits::GROK.hard + 50);
        let rewrite = "b".repeat(ReplyLimits::GROK.hard + 10);
        let llm = ScriptedClient::new(vec![Scripted::Text(rewrite)]);
        let out = prepare_agent_reply(&llm, &original, &opts(), &ReplyLimits::GROK).await;
        assert_eq!(out.chars().count(), ReplyLimits::GROK.hard);
        assert!(out.starts_with('b'), "clamp the rewrite, not the original");
        assert!(out.ends_with('…'));
        assert!(!out.contains('a'));
    }

    #[tokio::test]
    async fn timeout_clamps_original() {
        let draft = "t".repeat(ReplyLimits::GROK.hard + 5);
        let llm = ScriptedClient::new(vec![Scripted::Sleep(Duration::from_secs(5))]);
        let opts = RewordOpts {
            timeout: Duration::from_millis(20),
            ..opts()
        };
        let out = prepare_agent_reply(&llm, &draft, &opts, &ReplyLimits::GROK).await;
        assert!(out.starts_with('t'));
        assert_eq!(out.chars().count(), ReplyLimits::GROK.hard);
        assert!(out.ends_with('…'));
    }

    /// The fragment of a paste link is its key, so one lost character makes
    /// the link useless.
    #[tokio::test]
    async fn a_link_survives_sanitizing_and_the_clamp() {
        let link = "https://paste.example/bin/?f487e5fcb6dd7283#4kRt9mWc2XhVbN7sQzPq8LdYgJf3TaUe6BwHrC5xKoMi";
        let hard = ReplyLimits::GROK.hard;
        let long = "ä ".repeat(hard);
        let source = "https://source.example/article/about/cheese";
        let before_489 = "a".repeat(hard - 2 - link.len());
        for (draft, clamped) in [
            (format!("kurz gesagt:\n{link} PepeLa"), false),
            (format!("{long}{link}"), true),
            (format!("{} {link} und mehr", "a".repeat(hard - 20)), true),
            (format!("{link} {long}"), true),
            (format!("{before_489} {link} und mehr"), true),
            (format!("{} {link} {source}", "a".repeat(380)), true),
        ] {
            let llm = ScriptedClient::new(vec![Scripted::Error]);
            let out = prepare_agent_reply(&llm, &draft, &opts(), &ReplyLimits::GROK).await;
            assert!(out.split(' ').any(|word| word == link), "{out}");
            assert!(out.chars().count() <= hard, "{out}");
            assert_eq!(out.contains('…'), clamped, "{out}");
        }

        // Keeping a very long link would leave little or nothing of the answer.
        for len in [300, 488] {
            let url = format!("https://{}", "x".repeat(len - "https://".len()));
            let draft = format!("{} {url}", "a".repeat(400));
            let llm = ScriptedClient::new(vec![Scripted::Error]);
            let out = prepare_agent_reply(&llm, &draft, &opts(), &ReplyLimits::GROK).await;
            assert_eq!(out, format!("{}…", &draft[..hard - 1]), "{len}");
        }
    }

    /// Cleaning runs before the length check and never costs a rewrite.
    /// Whitespace-only must end up truly empty: collapse alone leaves one
    /// space, which the command path used to hand to Helix, which then
    /// failed with `SpeakError::Empty` and logged `error=Empty`.
    #[tokio::test]
    async fn drafts_are_cleaned_without_a_rewrite() {
        let long_newlines = format!("hello{}\nworld", "\n".repeat(ReplyLimits::GROK.hard));
        for (draft, want) in [
            ("  hello chat  ", "hello chat"),
            (long_newlines.as_str(), "hello world"),
            ("thought scratch | hello there", "hello there"),
            ("  \n\t  ", ""),
        ] {
            let llm = ScriptedClient::new(vec![]);
            let out = prepare_agent_reply(&llm, draft, &opts(), &ReplyLimits::GROK).await;
            assert_eq!(out, want, "{draft:?}");
            assert!(llm.tool_calls().is_empty(), "{draft:?}");
        }
    }

    #[tokio::test]
    async fn clamp_lands_on_a_char_boundary() {
        let draft = "ä".repeat(ReplyLimits::GROK.hard + 10);
        let llm = ScriptedClient::new(vec![Scripted::Error]);
        let out = prepare_agent_reply(&llm, &draft, &opts(), &ReplyLimits::GROK).await;
        assert_eq!(out.chars().count(), ReplyLimits::GROK.hard);
        assert!(out.ends_with('…'));
    }

    fn split_limits() -> ReplyLimits {
        ReplyLimits {
            soft: 100,
            hard: 200,
        }
    }

    #[tokio::test]
    async fn over_soft_triggers_one_rewrite_reusing_turn_context() {
        let draft = "x".repeat(101);
        let llm = ScriptedClient::new(vec![Scripted::Text("short".into())]);
        let out = prepare_agent_reply(&llm, &draft, &opts(), &split_limits()).await;
        assert_eq!(out, "short");
        assert_eq!(llm.tool_calls().len(), 1);
        let call = &llm.tool_calls()[0];
        assert!(call.tools.is_empty(), "rewrite must not offer tools");
        assert_eq!(call.messages.len(), 2);
        assert_eq!(call.messages[0].content, "aurora system");
        assert_eq!(call.tail_messages.len(), 2);
        assert_eq!(call.tail_messages[0].role, llm::Role::Assistant);
        assert_eq!(call.tail_messages[0].content, draft);
        assert_eq!(call.tail_messages[1].role, llm::Role::User);
        assert!(
            call.tail_messages[1]
                .content
                .contains("at most 100 characters"),
            "rewrite must aim at soft, got {call:?}"
        );
    }

    #[tokio::test]
    async fn rewrite_between_soft_and_hard_is_sent_without_clamp() {
        let draft = "a".repeat(150);
        let rewrite = "b".repeat(150);
        let llm = ScriptedClient::new(vec![Scripted::Text(rewrite.clone())]);
        let out = prepare_agent_reply(&llm, &draft, &opts(), &split_limits()).await;
        assert_eq!(out, rewrite);
        assert!(!out.ends_with('…'));
        assert_eq!(out.chars().count(), 150);
    }

    #[tokio::test]
    async fn at_soft_does_not_reword() {
        let draft = "x".repeat(100);
        let llm = ScriptedClient::new(vec![]);
        let out = prepare_agent_reply(&llm, &draft, &opts(), &split_limits()).await;
        assert_eq!(out, draft);
        assert!(llm.tool_calls().is_empty());
    }
}
