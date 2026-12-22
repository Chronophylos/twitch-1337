//! Rolling chat-history rendering for the `## Recent chat (#login)` section.

use std::collections::{BTreeMap, BTreeSet};

use jiff::SignedDuration;

use crate::ai::chat_history::{ChatHistoryEntry, ChatHistorySource, eligible, is_own, n_not_own};
use crate::twitch::mouth::Agent;

use super::BuildOpts;

/// A silence this long ends the conversation: Aurora is shown only the lines
/// after it. With older lines in view she answers an unrelated message with
/// whatever chat was about before the silence, and no prompt rule stopped that.
/// `search_chat` still reaches them.
const CONVERSATION_PAUSE: SignedDuration = SignedDuration::from_mins(15);

/// Rendered rolling chat for one turn, plus the lowercased logins that survived.
/// Shared by the Aurora and grok context builders.
pub(super) struct RecentChat {
    pub(super) body: String,
    pub(super) mentioned: std::collections::BTreeSet<String>,
    pub(super) users: BTreeMap<String, String>,
}

pub(super) async fn render_recent_chat(opts: &BuildOpts) -> RecentChat {
    render_recent_section(opts)
        .await
        .unwrap_or_else(|| RecentChat {
            body: String::new(),
            mentioned: BTreeSet::new(),
            users: BTreeMap::new(),
        })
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

/// Render the `## Recent chat (#login)` section from the N-not-own window plus
/// the latest own line, with optional Recap stretch, cut at the last
/// [`CONVERSATION_PAUSE`] unless Grok is speaking. `mentioned` holds the
/// lowercased usernames of every line that survived. Returns `None` for a
/// missing or empty buffer.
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
            if is_own(entry, current_agent, self_logins) {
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
    let chosen_seqs: std::collections::BTreeSet<u64> = chosen.iter().map(|e| e.seq).collect();

    if let Some(latest_own) = snapshot
        .iter()
        .rev()
        .find(|e| is_own(e, current_agent, self_logins))
        && !chosen_seqs.contains(&latest_own.seq)
    {
        chosen.push(latest_own);
    }

    chosen.sort_by_key(|e| e.seq);

    if current_agent != Agent::Grok
        && let Some(before) = chosen.windows(2).rposition(|pair| {
            pair[1].timestamp.duration_since(pair[0].timestamp) >= CONVERSATION_PAUSE
        })
    {
        chosen.drain(..=before);
    }

    if chosen.is_empty() {
        return None;
    }

    let mut mentioned: BTreeSet<String> = BTreeSet::new();
    let mut users: BTreeMap<String, String> = BTreeMap::new();
    let mut lines: Vec<String> = Vec::with_capacity(chosen.len());
    for entry in chosen {
        lines.push(format_entry_line(entry, current_agent, self_logins));
        mentioned.insert(entry.username.to_ascii_lowercase());
        let login = entry.username.to_ascii_lowercase();
        if entry.source == ChatHistorySource::User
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

    let mut body = format!("## Recent chat (#{})\n", opts.primary_login);
    body.push_str(&lines.join("\n"));
    Some(RecentChat {
        body,
        mentioned,
        users,
    })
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
    // Tagged rows are authoritative. Untagged ones only come from prefill, where
    // the speaking agent was never recorded, so fall back to the login.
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
            ("utility", Some("99")),
            ("bad-name", Some("14")),
        ] {
            history.push_user_with_identity(login, None, id, "visible");
        }
        history.push_bot("bot", "bot line", Agent::Grok);
        let mut opts = BuildOpts {
            inject_byte_budget: 4096,
            nonce: "test".into(),
            primary_history: Some(Arc::new(Mutex::new(history))),
            primary_login: "chan".into(),
            current_agent: Agent::Aurora,
            self_logins: vec!["utility".into()],
            speaker_login: "speaker".into(),
            speaker_user_id: String::new(),
            recap_sheet_logins: BTreeSet::from(["recaponly".into()]),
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
