use std::collections::VecDeque;
use std::sync::Arc;

use jiff::Timestamp;
use serde::Serialize;

use crate::ai::prefill::PrefilledMessage;
use crate::ai::proactive::Trace;
use crate::settings::SettingsHandle;
use crate::twitch::echo::EchoGuard;
use crate::twitch::mouth::Agent;

pub const MAX_TOOL_RESULT_MESSAGES: usize = 200;
const DEFAULT_TOOL_RESULT_MESSAGES: usize = 50;

pub type ChatHistory = Arc<tokio::sync::Mutex<ChatHistoryBuffer>>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChatHistoryEntry {
    pub seq: u64,
    pub username: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    pub text: String,
    /// Which of the bot's accounts wrote it; `None` is a person.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<Agent>,
    /// On a bot reply: `seq` of the line it answers. Replies can land after
    /// other people's lines, so position alone does not tell.
    #[serde(skip)]
    pub answers: Option<u64>,
    /// On Aurora's reply: what the model thought before it, if its profile
    /// keeps that. Only for the model, never for a tool result or a file.
    #[serde(skip)]
    pub reasoning: Option<String>,
    pub timestamp: Timestamp,
}

impl ChatHistoryEntry {
    /// Command output, schedules and reminders: neither a person nor an agent.
    pub fn is_utility(&self) -> bool {
        self.agent == Some(Agent::Utility)
    }
}

impl<'a> From<&'a ChatHistoryEntry> for Trace<'a> {
    fn from(entry: &'a ChatHistoryEntry) -> Self {
        Self {
            at: entry.timestamp,
            message_id: None,
            user_id: entry.user_id.as_deref(),
            login: &entry.username,
            text: &entry.text,
        }
    }
}

#[derive(Debug)]
pub struct ChatHistoryBuffer {
    settings: SettingsHandle,
    next_seq: u64,
    entries: VecDeque<ChatHistoryEntry>,
}

#[derive(Debug, Clone, Default)]
pub struct ChatHistoryQuery {
    pub limit: Option<usize>,
    pub user: Option<String>,
    pub contains: Option<String>,
    pub before_seq: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatHistoryPage {
    pub messages: Vec<ChatHistoryEntry>,
    pub has_more: bool,
    pub next_before_seq: Option<u64>,
}

impl ChatHistoryBuffer {
    pub fn new(settings: SettingsHandle) -> Self {
        Self {
            settings,
            next_seq: 1,
            entries: VecDeque::new(),
        }
    }

    /// Fill a new buffer with recovered lines. `echo` decides whose they are:
    /// the bot's own are tagged like live ones and lose the `@name ` Twitch
    /// put in front of a reply.
    pub fn from_prefill<I>(settings: SettingsHandle, messages: I, echo: &EchoGuard) -> Self
    where
        I: IntoIterator<Item = PrefilledMessage>,
    {
        let current = settings.load();
        let mut buf = Self::new(settings);
        let cap = buf.current_capacity();
        let mut items: Vec<PrefilledMessage> = messages.into_iter().collect();
        if items.len() > cap {
            items.drain(..items.len() - cap);
        }
        for m in items {
            let user_id = m.user_id.as_deref();
            let Some(agent) = echo.agent_for(user_id.unwrap_or_default(), &m.login) else {
                buf.push_user_with_identity_at(
                    m.login,
                    Some(&m.display_name),
                    user_id,
                    m.text,
                    m.timestamp,
                );
                continue;
            };
            let persona = match agent {
                Agent::Aurora => Some(current.ai.aurora.persona_name.as_str()),
                Agent::Grok => Some(current.ai.grok.persona_name.as_str()),
                Agent::Utility => None,
            };
            let text = match &m.reply_to {
                Some(parent) => strip_reply_mention(&m.text, parent),
                None => m.text.as_str(),
            };
            buf.push_bot_with_identity_at(m.login, persona, agent, text, None, m.timestamp);
        }
        buf
    }

    /// Live capacity: `ai.history.length` from the current settings snapshot.
    fn current_capacity(&self) -> usize {
        self.settings.load().ai.history.length as usize
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn push_user(&mut self, username: impl Into<String>, text: impl Into<String>) {
        self.push_user_at(username, text, Timestamp::now());
    }

    pub fn push_user_at(
        &mut self,
        username: impl Into<String>,
        text: impl Into<String>,
        timestamp: Timestamp,
    ) {
        self.push(username, None, None, text, None, None, timestamp);
    }

    pub fn push_user_with_identity(
        &mut self,
        username: impl Into<String>,
        display_name: Option<&str>,
        user_id: Option<&str>,
        text: impl Into<String>,
    ) {
        self.push_user_with_identity_at(username, display_name, user_id, text, Timestamp::now());
    }

    pub fn push_user_with_identity_at(
        &mut self,
        username: impl Into<String>,
        display_name: Option<&str>,
        user_id: Option<&str>,
        text: impl Into<String>,
        timestamp: Timestamp,
    ) {
        self.push(
            username,
            display_name.map(str::to_string),
            user_id.map(str::to_string),
            text,
            None,
            None,
            timestamp,
        );
    }

    pub fn push_bot(&mut self, username: impl Into<String>, text: impl Into<String>, agent: Agent) {
        self.push_bot_at(username, text, agent, Timestamp::now());
    }

    pub fn push_bot_at(
        &mut self,
        username: impl Into<String>,
        text: impl Into<String>,
        agent: Agent,
        timestamp: Timestamp,
    ) {
        self.push(username, None, None, text, Some(agent), None, timestamp);
    }

    pub fn push_bot_with_identity(
        &mut self,
        username: impl Into<String>,
        display_name: Option<&str>,
        agent: Agent,
        text: impl Into<String>,
    ) {
        self.push_bot_with_identity_at(username, display_name, agent, text, None, Timestamp::now());
    }

    pub fn push_bot_with_identity_at(
        &mut self,
        username: impl Into<String>,
        display_name: Option<&str>,
        agent: Agent,
        text: impl Into<String>,
        answers: Option<u64>,
        timestamp: Timestamp,
    ) -> Option<&mut ChatHistoryEntry> {
        self.push(
            username,
            display_name.map(str::to_string),
            None,
            text,
            Some(agent),
            answers,
            timestamp,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "private helper, arity mirrors ChatHistoryEntry's fields 1:1"
    )]
    fn push(
        &mut self,
        username: impl Into<String>,
        display_name: Option<String>,
        user_id: Option<String>,
        text: impl Into<String>,
        agent: Option<Agent>,
        answers: Option<u64>,
        timestamp: Timestamp,
    ) -> Option<&mut ChatHistoryEntry> {
        let cap = self.current_capacity();
        if cap == 0 {
            self.entries.clear();
            return None;
        }
        while self.entries.len() >= cap {
            self.entries.pop_front();
        }
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        self.entries.push_back(ChatHistoryEntry {
            seq,
            username: username.into(),
            display_name,
            user_id,
            text: text.into(),
            agent,
            answers,
            reasoning: None,
            timestamp,
        });
        self.entries.back_mut()
    }

    /// `seq` of the line `user_id` sent at `timestamp`, if still buffered.
    pub fn seq_of(&self, user_id: &str, timestamp: Timestamp) -> Option<u64> {
        self.entries
            .iter()
            .rev()
            .find(|e| e.timestamp == timestamp && e.user_id.as_deref() == Some(user_id))
            .map(|e| e.seq)
    }

    /// `seq` of the newest line with this text from `user_id`.
    pub fn seq_of_text(&self, user_id: &str, text: &str) -> Option<u64> {
        self.entries
            .iter()
            .rev()
            .find(|e| e.user_id.as_deref() == Some(user_id) && e.text == text)
            .map(|e| e.seq)
    }

    pub fn snapshot(&self) -> Vec<ChatHistoryEntry> {
        self.entries.iter().cloned().collect()
    }

    pub fn query(&self, query: ChatHistoryQuery) -> ChatHistoryPage {
        self.query_where(query, |_| true)
    }

    /// [`Self::query`] over the lines `keep` accepts.
    pub fn query_where(
        &self,
        query: ChatHistoryQuery,
        keep: impl Fn(&ChatHistoryEntry) -> bool,
    ) -> ChatHistoryPage {
        let limit = query
            .limit
            .unwrap_or(DEFAULT_TOOL_RESULT_MESSAGES)
            .clamp(1, MAX_TOOL_RESULT_MESSAGES);
        let user = query
            .user
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);
        let contains = query
            .contains
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);

        let mut newest_first = Vec::with_capacity(limit.saturating_add(1));
        for entry in self.entries.iter().rev() {
            if query.before_seq.is_some_and(|seq| entry.seq >= seq) {
                continue;
            }
            if let Some(ref user) = user
                && entry.username.to_ascii_lowercase() != *user
            {
                continue;
            }
            if let Some(ref needle) = contains
                && !entry.text.to_ascii_lowercase().contains(needle)
            {
                continue;
            }
            if !keep(entry) {
                continue;
            }

            newest_first.push(entry.clone());
            if newest_first.len() > limit {
                break;
            }
        }

        let has_more = newest_first.len() > limit;
        if has_more {
            newest_first.truncate(limit);
        }
        newest_first.reverse();

        let next_before_seq = if has_more {
            newest_first.first().map(|entry| entry.seq)
        } else {
            None
        };
        ChatHistoryPage {
            messages: newest_first,
            has_more,
            next_before_seq,
        }
    }
}

/// `text` without one leading `@<parent> `.
fn strip_reply_mention<'a>(text: &'a str, parent: &str) -> &'a str {
    text.strip_prefix('@')
        .and_then(|rest| rest.split_once(' '))
        .filter(|(name, _)| name.eq_ignore_ascii_case(parent))
        .map_or(text, |(_, rest)| rest)
}

// Recap-eligibility windows over a history snapshot. Shared by the Recap
// batcher and the Recent Chat renderer, so they live with the entry type
// rather than in either consumer.
pub fn is_own(entry: &ChatHistoryEntry, agent: Agent) -> bool {
    entry.agent == Some(agent)
}

/// Newest `n` lines that are neither this agent's own nor Utility's,
/// oldest-first.
pub fn n_not_own(entries: &[ChatHistoryEntry], n: usize, agent: Agent) -> Vec<&ChatHistoryEntry> {
    let mut picked: Vec<&ChatHistoryEntry> = Vec::with_capacity(n);
    for entry in entries.iter().rev() {
        if entry.is_utility() || is_own(entry, agent) {
            continue;
        }
        picked.push(entry);
        if picked.len() == n {
            break;
        }
    }
    picked.reverse();
    picked
}

/// Oldest seq among Aurora's N-not-own window and Grok's, whichever is older
/// (smaller seq). `None` if the buffer is empty.
pub fn eligibility_cut_seq(entries: &[ChatHistoryEntry], n: usize) -> Option<u64> {
    if entries.is_empty() {
        return None;
    }
    let aurora_oldest = n_not_own(entries, n, Agent::Aurora).first().map(|e| e.seq);
    let grok_oldest = n_not_own(entries, n, Agent::Grok).first().map(|e| e.seq);
    match (aurora_oldest, grok_oldest) {
        (Some(a), Some(g)) => Some(a.min(g)),
        (Some(a), None) => Some(a),
        (None, Some(g)) => Some(g),
        (None, None) => entries.last().map(|e| e.seq + 1),
    }
}

pub fn eligible(
    entries: &[ChatHistoryEntry],
    n: usize,
    through_seq: u64,
) -> Vec<&ChatHistoryEntry> {
    let Some(cut) = eligibility_cut_seq(entries, n) else {
        return Vec::new();
    };
    entries
        .iter()
        .filter(|e| e.seq < cut && e.seq > through_seq)
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::settings::Settings;

    /// Build a `SettingsHandle` whose `ai.history.length` is set to `cap`.
    fn make_handle(cap: u64) -> SettingsHandle {
        let mut s = Settings::compiled_defaults();
        s.ai.history.length = cap;
        SettingsHandle::from_settings(s)
    }

    fn sample_buffer() -> ChatHistoryBuffer {
        let handle = make_handle(10);
        let mut buffer = ChatHistoryBuffer::new(handle);
        buffer.push_user("alice", "hello chat");
        buffer.push_user("bob", "weather is bad");
        buffer.push_user("alice", "weather got better");
        buffer.push_bot("bot", "I can check that", Agent::Aurora);
        buffer.push_user("carol", "different topic");
        buffer
    }

    #[test]
    fn query_returns_recent_messages_chronologically() {
        let buffer = sample_buffer();
        let page = buffer.query(ChatHistoryQuery {
            limit: Some(3),
            ..ChatHistoryQuery::default()
        });

        assert_eq!(
            page.messages
                .iter()
                .map(|entry| entry.username.as_str())
                .collect::<Vec<_>>(),
            vec!["alice", "bot", "carol"]
        );
        assert!(page.has_more);
        assert_eq!(page.next_before_seq, Some(3));
    }

    #[test]
    fn query_filters_by_user_and_contains() {
        let buffer = sample_buffer();
        let page = buffer.query(ChatHistoryQuery {
            limit: Some(10),
            user: Some("ALICE".into()),
            contains: Some("WEATHER".into()),
            before_seq: None,
        });

        assert_eq!(page.messages.len(), 1);
        assert_eq!(page.messages[0].seq, 3);
        assert_eq!(page.messages[0].text, "weather got better");
        assert!(!page.has_more);
    }

    #[test]
    fn query_pages_with_before_seq() {
        let buffer = sample_buffer();
        let page = buffer.query(ChatHistoryQuery {
            limit: Some(2),
            before_seq: Some(4),
            ..ChatHistoryQuery::default()
        });

        assert_eq!(
            page.messages
                .iter()
                .map(|entry| entry.seq)
                .collect::<Vec<_>>(),
            vec![2, 3]
        );
        assert!(page.has_more);
        assert_eq!(page.next_before_seq, Some(2));
    }

    #[test]
    fn query_clamps_limit_to_tool_maximum() {
        let handle = make_handle(250);
        let mut buffer = ChatHistoryBuffer::new(handle);
        for i in 0..250 {
            buffer.push_user("alice", format!("message {i}"));
        }

        let page = buffer.query(ChatHistoryQuery {
            limit: Some(500),
            ..ChatHistoryQuery::default()
        });

        assert_eq!(page.messages.len(), MAX_TOOL_RESULT_MESSAGES);
        assert!(page.has_more);
        assert_eq!(page.messages[0].seq, 51);
    }

    #[test]
    fn from_prefill_assigns_sequence_numbers_and_leaves_people_untagged() {
        let handle = make_handle(2);
        let buffer = ChatHistoryBuffer::from_prefill(
            handle,
            [("alice", "one"), ("bob", "two"), ("carol", "three")].map(|(login, text)| {
                PrefilledMessage {
                    login: login.into(),
                    display_name: login.into(),
                    user_id: None,
                    reply_to: None,
                    text: text.into(),
                    timestamp: Timestamp::now(),
                }
            }),
            &EchoGuard::disabled(),
        );

        let page = buffer.query(ChatHistoryQuery {
            limit: Some(10),
            ..ChatHistoryQuery::default()
        });
        assert_eq!(page.messages.len(), 2);
        assert_eq!(page.messages[0].seq, 1);
        assert_eq!(page.messages[0].username, "bob");
        assert_eq!(page.messages[1].seq, 2);
        assert_eq!(page.messages[1].agent, None);
    }

    /// Demonstrates live capacity rebinding: fill the buffer, halve the capacity
    /// via the settings handle, push one more entry, observe the buffer trimmed
    /// to the new cap.
    #[test]
    fn live_capacity_rebind_trims_on_next_push() {
        let handle = make_handle(6);
        let mut buffer = ChatHistoryBuffer::new(handle.clone());

        // Fill to capacity.
        for i in 1..=6 {
            buffer.push_user("alice", format!("msg {i}"));
        }
        assert_eq!(buffer.len(), 6);

        // Halve the capacity through the settings handle.
        let mut new_settings = Settings::compiled_defaults();
        new_settings.ai.history.length = 3;
        handle.store(Arc::new(new_settings));

        // Push one more — the buffer should trim to the new cap (3) and then add
        // the new entry, ending up with exactly 3 entries.
        buffer.push_user("alice", "trigger trim");
        assert_eq!(buffer.len(), 3);

        let snap = buffer.snapshot();
        assert_eq!(snap.last().unwrap().text, "trigger trim");

        // Length 0 turns history off: old lines must not stay readable.
        let mut off = Settings::compiled_defaults();
        off.ai.history.length = 0;
        handle.store(Arc::new(off));
        buffer.push_user("alice", "after the switch");
        assert!(buffer.snapshot().is_empty());
    }
}
