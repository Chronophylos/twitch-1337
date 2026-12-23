//! Rolling chat-history rendering for the `## Recent chat (#login)` section.

use std::collections::{BTreeMap, BTreeSet};

use jiff::SignedDuration;
use llm::{Message, Role};

use crate::ai::chat_history::{ChatHistoryEntry, eligible, is_own, n_not_own};
use crate::twitch::mouth::Agent;

use super::BuildOpts;

/// A silence this long ends the conversation: Aurora is shown only the lines
/// after it. With older lines in view she answers an unrelated message with
/// whatever chat was about before the silence, and no prompt rule stopped that.
/// `search_chat` still reaches them.
const CONVERSATION_PAUSE: SignedDuration = SignedDuration::from_mins(15);

/// Rendered rolling chat for one turn, plus the lowercased logins that survived.
/// Shared by the Aurora and grok context builders.
#[derive(Default)]
pub(super) struct RecentChat {
    pub(super) body: String,
    /// Aurora only: what follows `body` from her first answer on.
    pub(super) exchanges: Vec<Message>,
    pub(super) mentioned: std::collections::BTreeSet<String>,
    pub(super) users: BTreeMap<String, String>,
}

pub(super) async fn render_recent_chat(opts: &BuildOpts) -> RecentChat {
    render_recent_section(opts).await.unwrap_or_default()
}

/// Packing tier for character sheets: speaker (0), chat-window (1), recap-only (2).
pub(super) fn user_pack_tier(
    login_lc: &str,
    speaker_lc: &str,
    mentioned: &BTreeSet<String>,
    recap_sheet_logins: &BTreeSet<String>,
) -> u8 {
    if !speaker_lc.is_empty() && login_lc == speaker_lc {
        0
    } else if mentioned.contains(login_lc) {
        1
    } else if recap_sheet_logins.contains(login_lc) {
        2
    } else {
        3
    }
}

/// Render the `## Recent chat (#login)` section from the N-not-own window, with
/// optional Recap stretch, plus own lines: Grok's latest one, or every line
/// Aurora wrote since the window starts (at least her latest). Aurora's is cut
/// at the last [`CONVERSATION_PAUSE`]. Utility's lines since the oldest line of
/// someone else are added last: they neither count toward N nor keep a
/// conversation going.
/// `mentioned` holds the lowercased usernames of every line that survived.
/// Returns `None` for a missing or empty buffer.
async fn render_recent_section(opts: &BuildOpts) -> Option<RecentChat> {
    let buf = opts.primary_history.as_ref()?;
    let snapshot: Vec<ChatHistoryEntry> = buf.lock().await.snapshot();
    if snapshot.is_empty() {
        return None;
    }

    let current_agent = opts.current_agent;
    let self_logins = &opts.self_logins;
    let batch_size = opts.batch_size;
    let n = opts.n;

    let mut others: Vec<&ChatHistoryEntry> = n_not_own(&snapshot, n, current_agent, self_logins);

    if opts.recap_enabled {
        let stretch = eligible(&snapshot, n, opts.recap_through_seq, self_logins);
        let mut seen: std::collections::BTreeSet<u64> = others.iter().map(|e| e.seq).collect();
        for entry in stretch {
            if entry.is_utility() || is_own(entry, current_agent, self_logins) {
                continue;
            }
            if seen.insert(entry.seq) {
                others.push(entry);
            }
        }
        others.sort_by_key(|e| e.seq);
        let cap = n + batch_size;
        if others.len() > cap {
            let keep = cap;
            let drop = others.len() - keep;
            others.drain(..drop);
        }
    }

    let mut chosen: Vec<&ChatHistoryEntry> = others;
    let own: Vec<&ChatHistoryEntry> = snapshot.iter().filter(|e| opts.is_own_line(e)).collect();
    let in_window = match chosen.first() {
        Some(oldest) if current_agent != Agent::Grok => own.partition_point(|e| e.seq < oldest.seq),
        _ => own.len(),
    };
    chosen.extend(&own[in_window.min(own.len().saturating_sub(1))..]);
    chosen.sort_by_key(|e| e.seq);

    if current_agent != Agent::Grok
        && let Some(before) = chosen.windows(2).rposition(|pair| {
            pair[1].timestamp.duration_since(pair[0].timestamp) >= CONVERSATION_PAUSE
        })
    {
        chosen.drain(..=before);
    }

    // An own line can be far older than the window. Starting there would show
    // every Utility line since, without the chat between them.
    let first = *chosen
        .iter()
        .find(|e| !opts.is_own_line(e))
        .or(chosen.first())?;
    let (before, after) = snapshot.split_at(snapshot.partition_point(|e| e.seq < first.seq));
    // Someone may be asking about an alert posted right before they spoke.
    let mut next = first;
    for entry in before.iter().rev() {
        if !entry.is_utility()
            || next.timestamp.duration_since(entry.timestamp) >= CONVERSATION_PAUSE
        {
            break;
        }
        chosen.push(entry);
        next = entry;
    }
    chosen.extend(after.iter().filter(|e| e.is_utility()));
    chosen.sort_by_key(|e| e.seq);

    let mut mentioned: BTreeSet<String> = BTreeSet::new();
    let mut users: BTreeMap<String, String> = BTreeMap::new();
    for entry in &chosen {
        mentioned.insert(entry.username.to_ascii_lowercase());
        let login = entry.username.to_ascii_lowercase();
        if entry.agent.is_none()
            && let Some(id) = entry.user_id.as_deref()
            && !id.is_empty()
            && id.bytes().all(|b| b.is_ascii_digit())
            && crate::ping::is_valid_twitch_login(&login)
            && !self_logins
                .iter()
                .any(|own| own.eq_ignore_ascii_case(&login))
        {
            users.retain(|_, previous_id| previous_id.as_str() != id);
            users.insert(login, id.to_owned());
        }
    }

    let heading = format!("## Recent chat (#{})\n", opts.primary_login);
    let (body, exchanges) = if current_agent == Agent::Grok {
        let lines: Vec<String> = chosen
            .iter()
            .map(|e| format_entry_line(e, current_agent, self_logins))
            .collect();
        (heading + &lines.join("\n"), Vec::new())
    } else {
        split_at_own_lines(&heading, &chosen, &snapshot, opts)
    };
    Some(RecentChat {
        body,
        exchanges,
        mentioned,
        users,
    })
}

/// Turn Aurora's window into a conversation: her lines become assistant
/// messages, and the line each one answers moves right before it, also when
/// that line itself is older than the window. As one flat log she lost track
/// of which question she had answered, and repeated herself. The trigger is
/// left out, the prompt ends with it anyway.
///
/// Returns the text up to her first line, then the messages from there on.
fn split_at_own_lines(
    heading: &str,
    chosen: &[&ChatHistoryEntry],
    snapshot: &[ChatHistoryEntry],
    opts: &BuildOpts,
) -> (String, Vec<Message>) {
    // Only hers: a question Grok answered is not repeated below.
    let answered: BTreeSet<u64> = chosen
        .iter()
        .filter(|e| opts.is_own_line(e))
        .filter_map(|e| e.answers)
        .collect();
    let mut messages = vec![Message::user(heading)];
    let mut push = |role: Role, line: &str| match messages.last_mut() {
        Some(last) if last.role == role => {
            if !last.content.ends_with('\n') {
                last.content.push('\n');
            }
            last.content.push_str(line);
        }
        _ => messages.push(Message {
            role,
            content: line.to_owned(),
        }),
    };
    let viewer_line =
        |e: &ChatHistoryEntry| format_entry_line(e, opts.current_agent, &opts.self_logins);
    for entry in chosen {
        if opts.is_own_line(entry) {
            if let Some(seq) = entry.answers
                && let Some(question) = snapshot.iter().find(|e| e.seq == seq)
            {
                push(Role::User, &viewer_line(question));
            }
            push(Role::Assistant, &entry.text);
        } else if Some(entry.seq) != opts.trigger_seq && !answered.contains(&entry.seq) {
            push(Role::User, &viewer_line(entry));
        }
    }
    let body = messages.remove(0).content;
    if body == heading && messages.is_empty() {
        return (String::new(), messages);
    }
    (body, messages)
}

pub(crate) fn format_entry_line(
    entry: &ChatHistoryEntry,
    current_agent: Agent,
    self_logins: &[String],
) -> String {
    let ts = crate::util::to_berlin(entry.timestamp).strftime("%H:%M");
    let name = entry
        .display_name
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(entry.username.as_str());
    // Tagged rows are authoritative. Untagged ones are people, except for what
    // someone typed by hand from the utility account.
    let is_self = match entry.agent {
        Some(agent) => agent == current_agent,
        None => self_logins
            .iter()
            .any(|l| l.eq_ignore_ascii_case(&entry.username)),
    };
    if is_self {
        return format!("[{ts}] {name} (self): {}", entry.text);
    }
    format!("[{ts}] {name}: {}", entry.text)
}

#[cfg(test)]
mod reminder_tests {
    use super::*;
    use crate::ai::chat_history::ChatHistoryBuffer;
    use std::sync::Arc;
    use tokio::sync::Mutex;

    #[tokio::test]
    async fn reminders_only_use_numeric_user_identities_in_the_rendered_window() {
        let mut history = ChatHistoryBuffer::new(crate::settings::test_handle());
        for (login, id) in [
            ("oldname", Some("11")),
            ("NewName", Some("11")),
            ("reused", Some("12")),
            ("Reused", Some("13")),
            ("noid", None),
            ("badid", Some("id")),
            ("bad-name", Some("14")),
        ] {
            history.push_user_with_identity(login, None, id, "visible");
        }
        history.push_bot("utility", "visible", Agent::Utility);
        history.push_bot("bot", "bot line", Agent::Grok);
        let mut opts = BuildOpts {
            inject_byte_budget: 4096,
            nonce: "test".into(),
            primary_history: Some(Arc::new(Mutex::new(history))),
            primary_login: "chan".into(),
            current_agent: Agent::Aurora,
            self_logins: vec!["utility".into()],
            agent_login: String::new(),
            trigger_seq: None,
            speaker_login: "speaker".into(),
            speaker_user_id: String::new(),
            recap_sheet_logins: BTreeSet::from(["recaponly".into()]),
            current_logins: BTreeMap::new(),
            n: 20,
            batch_size: 1,
            recap_through_seq: 0,
            recap_enabled: false,
        };
        let recent = render_recent_chat(&opts).await;
        assert_eq!(
            recent.users,
            BTreeMap::from([
                ("newname".into(), "11".into()),
                ("reused".into(), "13".into()),
            ])
        );
        assert!(recent.body.contains("noid"));
        opts.n = 1;
        assert!(render_recent_chat(&opts).await.users.is_empty());
    }
}
