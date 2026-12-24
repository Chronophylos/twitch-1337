use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use tokio::sync::Mutex;

use super::*;
use crate::ai::chat_history::{ChatHistoryBuffer, ChatHistoryEntry, ChatHistorySource};
use crate::ai::memory::store::{MemoryStore, UserIdentity};
use crate::ai::memory::types::FileKind;
use crate::settings::test_handle;
use crate::twitch::mouth::Agent;

#[test]
fn grok_line_on_aurora_turn_is_not_self() {
    use crate::twitch::mouth::Agent;
    let ts = jiff::Timestamp::now();
    let grok_entry = ChatHistoryEntry {
        seq: 1,
        username: "grok_bot".into(),
        display_name: Some("Grok".into()),
        user_id: None,
        text: "nuh uh".into(),
        source: ChatHistorySource::Bot,
        agent: Some(Agent::Grok),
        answers: None,
        timestamp: ts,
    };
    let line = format_entry_line(&grok_entry, Agent::Aurora, &[]);
    assert!(line.ends_with(" Grok: nuh uh"), "got: {line}");

    let aurora_entry = ChatHistoryEntry {
        agent: Some(Agent::Aurora),
        ..grok_entry.clone()
    };
    let line = format_entry_line(&aurora_entry, Agent::Aurora, &[]);
    assert!(line.contains(" Grok (self): "), "got: {line}");
}

async fn test_store() -> (MemoryStore, tempfile::TempDir) {
    let tmp = tempfile::tempdir().unwrap();
    let store = MemoryStore::open(tmp.path(), test_handle()).await.unwrap();
    (store, tmp)
}

fn history_buffer() -> Arc<Mutex<ChatHistoryBuffer>> {
    Arc::new(Mutex::new(ChatHistoryBuffer::new(test_handle())))
}

/// Baseline options: no history, no speaker, 16 KiB budget, Recap off.
/// Tests override only the fields they exercise.
fn build_opts() -> BuildOpts {
    BuildOpts {
        inject_byte_budget: 16 * 1024,
        nonce: "n00000000000000nn".into(),
        primary_history: None,
        primary_login: "chan".into(),
        current_agent: Agent::Aurora,
        self_logins: Vec::new(),
        agent_login: String::new(),
        trigger_seq: None,
        speaker_login: String::new(),
        speaker_user_id: String::new(),
        recap_sheet_logins: BTreeSet::new(),
        current_logins: BTreeMap::new(),
        n: 200,
        batch_size: 40,
        recap_through_seq: 0,
        recap_enabled: false,
    }
}

/// Shared scenario: five-line history where grok's older self-line is
/// superseded; returns the built context for the speaker "carol".
async fn ctx_with_history(recap_enabled: bool) -> ChatTurnContext {
    let (store, _tmp) = test_store().await;
    let buf = history_buffer();
    {
        let mut h = buf.lock().await;
        h.push_user("alice", "hi");
        h.push_bot_with_identity("grok", Some("Grok"), Agent::Grok, "old joke");
        h.push_user("bob", "yo");
        h.push_bot_with_identity("grok", Some("Grok"), Agent::Grok, "new joke");
        h.push_user("carol", "ok");
    }
    build_chat_turn_context(
        &store,
        BuildOpts {
            primary_history: Some(buf),
            current_agent: Agent::Grok,
            self_logins: vec!["grok".into()],
            speaker_login: "carol".into(),
            n: 2,
            recap_enabled,
            ..build_opts()
        },
    )
    .await
    .unwrap()
}

/// Holds with Recap off (plain tail) and on (stretch must skip own lines too).
#[tokio::test]
async fn grok_tail_keeps_only_latest_own_line() {
    for recap_enabled in [false, true] {
        let ctx = ctx_with_history(recap_enabled).await;
        assert!(ctx.recent_chat.contains("new joke"));
        assert!(!ctx.recent_chat.contains("old joke"));
        let self_hits = ctx.recent_chat.matches("(self)").count();
        assert_eq!(self_hits, 1, "recap_enabled={recap_enabled}");
    }
}

/// A streak: two viewers ask before the first answer is out. Aurora must see
/// each question right before her answer to it, and only her own lines as hers:
/// recovered command output of the utility bot is not her talking,
/// and a question to Grok stays where it was asked.
#[tokio::test]
async fn aurora_sees_her_answers_as_a_conversation() {
    let (store, _tmp) = test_store().await;
    let now = jiff::Timestamp::now();
    let buf = history_buffer();
    let trigger_seq = {
        let mut h = buf.lock().await;
        h.push_user_at("alice", "morgen", now);
        h.push_bot_at("mouth", "recovered answer", Agent::Aurora, now);
        h.push_bot_at("utility", "command output", Agent::Utility, now);
        h.push_user_with_identity_at("lesh", None, Some("1"), "!ai year in review?", now);
        h.push_user_with_identity_at("jan", None, Some("2"), "!ai der track?", now);
        for (id, text) in [("1", "alex adams"), ("2", "guter drop")] {
            let answers = h.seq_of(id, now);
            h.push_bot_with_identity_at("mouth", None, Agent::Aurora, text, answers, now);
        }
        h.push_user_at("lesh", "UM", now);
        h.push_user_with_identity_at("jan", None, Some("4"), "@grok stimmt das?", now);
        let answers = h.seq_of("4", now);
        h.push_bot_with_identity_at("grok", Some("Grok"), Agent::Grok, "ja", answers, now);
        h.push_user_with_identity_at("lesh", None, Some("3"), "!ai mehr dazu", now);
        h.seq_of("3", now)
    };
    let ctx = build_chat_turn_context(
        &store,
        BuildOpts {
            primary_history: Some(buf),
            self_logins: vec!["utility".into(), "mouth".into()],
            agent_login: "mouth".into(),
            speaker_login: "lesh".into(),
            trigger_seq,
            ..build_opts()
        },
    )
    .await
    .unwrap();

    let ts = crate::util::to_berlin(now).strftime("%H:%M").to_string();
    assert_eq!(
        ctx.recent_chat,
        format!("## Recent chat (#chan)\n[{ts}] alice: morgen")
    );
    let got: Vec<_> = ctx
        .exchanges
        .iter()
        .map(|m| (m.role, m.content.replace(&format!("[{ts}] "), "")))
        .collect();
    use llm::Role::{Assistant, User};
    let want = [
        (Assistant, "recovered answer"),
        (User, "utility: command output\nlesh: !ai year in review?"),
        (Assistant, "alex adams"),
        (User, "jan: !ai der track?"),
        (Assistant, "guter drop"),
        (User, "lesh: UM\njan: @grok stimmt das?\nGrok: ja"),
    ];
    assert_eq!(got, want.map(|(role, text)| (role, text.to_owned())));
}

/// Without the author on each recovered line, a restart turned the bot's own
/// posts into a stranger's, and one agent's answers into the other's.
#[tokio::test]
async fn prefilled_lines_know_their_author() {
    use crate::ai::chat_log_tool::{SEARCH_CHAT_TOOL_NAME, execute_search_chat};
    use crate::ai::prefill::PrefilledMessage;
    use crate::ai::recap::{format_batch_line, identities_from_batch};
    use crate::twitch::echo::{EchoGuard, MouthIdentities};
    use llm::Role::{Assistant, User};

    let (store, _tmp) = test_store().await;
    let now = jiff::Timestamp::now();
    let settings = test_handle().load();
    let aurora = settings.ai.aurora.persona_name.as_str();
    let grok = settings.ai.grok.persona_name.as_str();

    let mut mouths = MouthIdentities::default();
    mouths.register(Agent::Aurora, "aurorabot", Some("42"));
    mouths.register(Agent::Grok, "grokbot", Some("77"));
    let echo = EchoGuard::new(mouths, "UtilityBot");
    let row = |name: &str, id: &str, reply_to: Option<&str>, text: &str| PrefilledMessage {
        login: name.to_ascii_lowercase(),
        display_name: name.into(),
        user_id: Some(id.into()),
        reply_to: reply_to.map(str::to_owned),
        text: text.into(),
        timestamp: now,
    };
    let rows = [
        row("Lesh", "1", Some("Jan"), "@Jan moin"),
        row("UtilityBot", "99", Some("Lesh"), "@Lesh platz 3"),
        row("GrokBot", "77", Some("Lesh"), "@Lesh stimmt"),
        // Only the mention Twitch added goes, in whatever casing.
        row("AuroraBot", "42", Some("Lesh"), "@lesh @Lesh hallo"),
        row("Jan", "2", None, "ok"),
    ];
    let buffer = ChatHistoryBuffer::from_prefill(test_handle(), rows, &echo);
    let history = Arc::new(Mutex::new(buffer));

    let ts = format!("[{}] ", crate::util::to_berlin(now).strftime("%H:%M"));
    let context = async |agent: Agent| {
        let opts = BuildOpts {
            primary_history: Some(history.clone()),
            current_agent: agent,
            ..build_opts()
        };
        build_chat_turn_context(&store, opts).await.unwrap()
    };
    let ctx = context(Agent::Aurora).await;
    assert_eq!(
        ctx.recent_chat.replace(&ts, ""),
        format!("## Recent chat (#chan)\nLesh: @Jan moin\nutilitybot: platz 3\n{grok}: stimmt")
    );
    let exchanges: Vec<_> = ctx
        .exchanges
        .iter()
        .map(|m| (m.role, m.content.replace(&ts, "")))
        .collect();
    assert_eq!(
        exchanges,
        [
            (Assistant, "@Lesh hallo".to_owned()),
            (User, "Jan: ok".to_owned()),
        ]
    );
    assert_eq!(
        context(Agent::Grok).await.recent_chat.replace(&ts, ""),
        format!(
            "## Recent chat (#chan)\nLesh: @Jan moin\nutilitybot: platz 3\n\
             {grok} (self): stimmt\n{aurora}: @Lesh hallo\nJan: ok"
        )
    );

    let call = llm::ToolCall {
        id: "call_1".into(),
        name: SEARCH_CHAT_TOOL_NAME.into(),
        arguments: serde_json::json!({ "limit": 10 }),
        arguments_parse_error: None,
    };
    for (agent, name) in [(Agent::Aurora, aurora), (Agent::Grok, grok)] {
        let found = execute_search_chat(&history, agent, &[], "n", &call)
            .await
            .content;
        assert_eq!(found.matches("(self)").count(), 1, "{found}");
        assert!(found.contains(&format!("{name} (self): ")), "{found}");
    }

    let entries = history.lock().await.snapshot();
    let batch: Vec<_> = entries
        .iter()
        .map(|e| format_batch_line(e, &[]).replace(&ts, ""))
        .collect();
    assert_eq!(
        batch,
        [
            "Lesh: @Jan moin",
            "bot: platz 3",
            "Grok: stimmt",
            "Aurora: @Lesh hallo",
            "Jan: ok",
        ]
    );
    let people: Vec<_> = identities_from_batch(&entries.iter().collect::<Vec<_>>())
        .into_iter()
        .map(|i| i.login)
        .collect();
    assert_eq!(people, ["lesh", "jan"]);
}

/// A restart swaps the live lines for the log service's. Aurora must read the
/// same chat before and after it.
#[tokio::test]
async fn live_and_prefilled_lines_render_alike() {
    use crate::ai::prefill::PrefilledMessage;
    use crate::twitch::UtilityLog;
    use crate::twitch::echo::{EchoGuard, MouthIdentities};

    let (store, _tmp) = test_store().await;
    let now = jiff::Timestamp::now();
    let settings = test_handle().load();
    let aurora = settings.ai.aurora.persona_name.as_str();
    let grok = settings.ai.grok.persona_name.as_str();

    let live = history_buffer();
    let utility = UtilityLog {
        history: live.clone(),
        channel: "chan".into(),
        login: "utilitybot".into(),
    };
    {
        let mut h = live.lock().await;
        h.push_user_with_identity_at("lesh", Some("Lesh"), Some("1"), "!lb", now);
    }
    utility.record("platz 3".into()).await;
    {
        let mut h = live.lock().await;
        h.push_user_with_identity_at("jan", Some("Jan"), Some("2"), "!ai wer führt?", now);
        let question = h.seq_of("2", now);
        h.push_bot_with_identity_at(
            "aurorabot",
            Some(aurora),
            Agent::Aurora,
            "moom",
            question,
            now,
        );
        h.push_user_with_identity_at("lesh", Some("Lesh"), Some("1"), "@grok stimmt das?", now);
        h.push_bot_with_identity_at("grokbot", Some(grok), Agent::Grok, "ja", None, now);
    }

    let mut mouths = MouthIdentities::default();
    mouths.register(Agent::Aurora, "aurorabot", Some("42"));
    mouths.register(Agent::Grok, "grokbot", Some("77"));
    let echo = EchoGuard::new(mouths, "utilitybot");
    let row = |name: &str, id: &str, reply_to: Option<&str>, text: &str| PrefilledMessage {
        login: name.to_ascii_lowercase(),
        display_name: name.into(),
        user_id: Some(id.into()),
        reply_to: reply_to.map(str::to_owned),
        text: text.into(),
        timestamp: now,
    };
    let rows = [
        row("Lesh", "1", None, "!lb"),
        row("UtilityBot", "99", Some("Lesh"), "@Lesh platz 3"),
        row("Jan", "2", None, "!ai wer führt?"),
        row("AuroraBot", "42", Some("Jan"), "@Jan moom"),
        row("Lesh", "1", None, "@grok stimmt das?"),
        row("GrokBot", "77", Some("Lesh"), "@Lesh ja"),
    ];
    let prefilled = ChatHistoryBuffer::from_prefill(test_handle(), rows, &echo);

    // The live Utility line carries its own time, so compare without times.
    let without_times = |text: &str| {
        let lines: Vec<_> = text
            .lines()
            .map(|line| line.split_once("] ").map_or(line, |(_, rest)| rest))
            .collect();
        lines.join("\n")
    };
    let render = async |history: Arc<Mutex<ChatHistoryBuffer>>| {
        let opts = BuildOpts {
            primary_history: Some(history),
            ..build_opts()
        };
        let ctx = build_chat_turn_context(&store, opts).await.unwrap();
        let mut messages = vec![(llm::Role::User, without_times(&ctx.recent_chat))];
        for m in &ctx.exchanges {
            messages.push((m.role, without_times(&m.content)));
        }
        messages
    };
    let before = render(live).await;
    let after = render(Arc::new(Mutex::new(prefilled))).await;
    assert!(before[0].1.contains("utilitybot: platz 3"), "{before:?}");
    assert_eq!(before, after);
}

/// Command output and ads must not push viewers out of the window, nor tie two
/// conversations together. The line someone is asking about still shows.
#[tokio::test]
async fn utility_lines_neither_fill_the_window_nor_bridge_a_pause() {
    struct Case {
        agents: &'static [Agent],
        n: usize,
        recap_enabled: bool,
        /// Author, minutes ago, text.
        lines: &'static [(&'static str, i64, &'static str)],
        want: &'static [&'static str],
    }
    let cases = [
        Case {
            agents: &[Agent::Aurora, Agent::Grok],
            n: 2,
            recap_enabled: false,
            lines: &[
                ("viewer", 6, "outside the window"),
                ("viewer", 5, "one"),
                ("utility", 4, "ad 1"),
                ("utility", 3, "ad 2"),
                ("utility", 2, "ad 3"),
                ("viewer", 0, "two"),
            ],
            want: &["one", "ad 1", "ad 2", "ad 3", "two"],
        },
        // The Recap stretch must not add a Utility line a second time.
        Case {
            agents: &[Agent::Aurora, Agent::Grok],
            n: 1,
            recap_enabled: true,
            lines: &[
                ("viewer", 3, "one"),
                ("utility", 2, "ad"),
                ("viewer", 1, "two"),
                ("viewer", 0, "three"),
            ],
            want: &["one", "ad", "two", "three"],
        },
        Case {
            agents: &[Agent::Aurora],
            n: 20,
            recap_enabled: false,
            lines: &[
                ("viewer", 25, "old topic"),
                ("utility", 12, "ad"),
                ("viewer", 0, "new topic"),
            ],
            want: &["ad", "new topic"],
        },
        Case {
            agents: &[Agent::Aurora],
            n: 20,
            recap_enabled: false,
            lines: &[
                ("viewer", 40, "old topic"),
                ("utility", 20, "old ad"),
                ("utility", 1, "alert"),
                ("viewer", 0, "what is that?"),
            ],
            want: &["alert", "what is that?"],
        },
        // Posts all night long must not chain back from the first question.
        Case {
            agents: &[Agent::Aurora, Agent::Grok],
            n: 20,
            recap_enabled: false,
            lines: &[
                ("utility", 30, "ad 1"),
                ("utility", 20, "ad 2"),
                ("utility", 10, "ad 3"),
                ("viewer", 0, "morning"),
            ],
            want: &["ad 3", "morning"],
        },
        // Grok's latest line is kept however old it is, the ads after it are not.
        Case {
            agents: &[Agent::Grok],
            n: 2,
            recap_enabled: false,
            lines: &[
                ("grok", 9, "own answer"),
                ("utility", 8, "old ad 1"),
                ("utility", 7, "old ad 2"),
                ("viewer", 6, "outside the window"),
                ("viewer", 2, "one"),
                ("utility", 1, "ad"),
                ("viewer", 0, "two"),
            ],
            want: &["own answer", "one", "ad", "two"],
        },
    ];

    let (store, _tmp) = test_store().await;
    let now = jiff::Timestamp::now();
    for case in &cases {
        let buf = history_buffer();
        {
            let mut h = buf.lock().await;
            for &(author, mins, text) in case.lines {
                let at = now - jiff::SignedDuration::from_mins(mins);
                match author {
                    "utility" => h.push_bot_at(author, text, Agent::Utility, at),
                    "grok" => h.push_bot_at(author, text, Agent::Grok, at),
                    _ => h.push_user_at(author, text, at),
                }
            }
        }
        for &agent in case.agents {
            let opts = BuildOpts {
                primary_history: Some(buf.clone()),
                current_agent: agent,
                n: case.n,
                recap_enabled: case.recap_enabled,
                ..build_opts()
            };
            let ctx = build_chat_turn_context(&store, opts).await.unwrap();
            let shown: Vec<_> = ctx
                .recent_chat
                .lines()
                .filter_map(|line| line.split_once(": "))
                .map(|(_, text)| text)
                .collect();
            assert_eq!(shown, case.want, "{agent:?}");
        }
    }
}

#[tokio::test]
async fn grok_tail_keeps_grok_not_aurora() {
    let (store, _tmp) = test_store().await;
    let buf = history_buffer();
    {
        let mut h = buf.lock().await;
        h.push_user("alice", "hi");
        h.push_bot_with_identity("aurora", Some("Aurora"), Agent::Aurora, "aurora line");
        h.push_user("bob", "yo");
        h.push_bot_with_identity("grok", Some("Grok"), Agent::Grok, "grok line");
        h.push_user("carol", "ok");
    }
    let ctx = build_chat_turn_context(
        &store,
        BuildOpts {
            primary_history: Some(buf),
            current_agent: Agent::Grok,
            self_logins: vec!["aurora".into(), "grok".into()],
            speaker_login: "carol".into(),
            // Three non-own lines reach back to Aurora's, so its tag is checked.
            n: 3,
            ..build_opts()
        },
    )
    .await
    .unwrap();
    assert!(ctx.recent_chat.contains("grok line"));
    let self_hits = ctx.recent_chat.matches("(self)").count();
    assert_eq!(self_hits, 1);
    assert!(ctx.recent_chat.contains("Grok (self): grok line"));
    assert!(!ctx.recent_chat.contains("Aurora (self):"));
    assert!(
        ctx.recent_chat.contains("Aurora: aurora line"),
        "aurora line must be present and not tagged (self): {}",
        ctx.recent_chat
    );
}

#[tokio::test]
async fn stretch_caps_at_n_plus_batch_size() {
    let (store, _tmp) = test_store().await;
    let buf = history_buffer();
    {
        let mut h = buf.lock().await;
        for i in 0..20 {
            h.push_user(format!("viewer{i}"), format!("line{i}"));
        }
    }
    let ctx = build_chat_turn_context(
        &store,
        BuildOpts {
            primary_history: Some(buf),
            speaker_login: "viewer19".into(),
            n: 2,
            batch_size: 3,
            recap_enabled: true,
            ..build_opts()
        },
    )
    .await
    .unwrap();
    let other_lines = ctx
        .recent_chat
        .lines()
        .filter(|line| !line.starts_with("##") && !line.contains("(self)"))
        .count();
    assert!(
        other_lines <= 5,
        "expected <= 5 other lines, got {other_lines}"
    );
}

#[tokio::test]
async fn recap_off_keeps_only_tail_and_latest_own_line() {
    let (store, _tmp) = test_store().await;
    let buf = history_buffer();
    {
        let mut h = buf.lock().await;
        h.push_user("old", "old line");
        h.push_user("alice", "tail one");
        h.push_user("bob", "tail two");
        h.push_bot_with_identity("aurora", Some("Aurora"), Agent::Aurora, "own line");
    }
    let ctx = build_chat_turn_context(
        &store,
        BuildOpts {
            primary_history: Some(buf),
            self_logins: vec!["aurora".into()],
            speaker_login: "bob".into(),
            n: 2,
            ..build_opts()
        },
    )
    .await
    .unwrap();
    assert!(!ctx.recent_chat.contains("old line"));
    assert!(ctx.recent_chat.contains("tail one"));
    assert!(ctx.recent_chat.contains("tail two"));
    assert_eq!(ctx.exchanges.len(), 1);
    assert_eq!(ctx.exchanges[0].content, "own line");
}

/// Aurora must not answer with the topic from before a long silence. Grok
/// checks claims, so it keeps the whole window.
#[tokio::test]
async fn aurora_sees_only_chat_after_the_last_long_pause() {
    let (store, _tmp) = test_store().await;
    let now = jiff::Timestamp::now();
    let ago = |mins: i64| now - jiff::SignedDuration::from_mins(mins);
    for (agent, sees_old) in [(Agent::Aurora, false), (Agent::Grok, true)] {
        let buf = history_buffer();
        {
            let mut h = buf.lock().await;
            h.push_user_at("moom", "older topic", ago(80));
            h.push_bot_at("bot", "own old line", agent, ago(60));
            h.push_user_at("moom", "shopping list", ago(30));
            h.push_user_at("jan", "short lull", ago(14));
            h.push_user_at("jan", "trigger", now);
        }
        let ctx = build_chat_turn_context(
            &store,
            BuildOpts {
                primary_history: Some(buf),
                current_agent: agent,
                speaker_login: "jan".into(),
                ..build_opts()
            },
        )
        .await
        .unwrap();
        let mut chat = ctx.recent_chat;
        for m in &ctx.exchanges {
            chat.push_str(&m.content);
        }
        for old in ["older topic", "own old line", "shopping list"] {
            assert_eq!(chat.contains(old), sees_old, "{agent:?} {old}: {chat}");
        }
        for new in ["short lull", "trigger"] {
            assert!(chat.contains(new), "{agent:?} {new}: {chat}");
        }
    }
}

#[tokio::test]
async fn grok_manifest_lists_paths_without_bodies() {
    let (store, _tmp) = test_store().await;
    store
        .write(&FileKind::Lore, "lore body text", UserIdentity::default())
        .await
        .unwrap();
    store
        .write(
            &FileKind::User {
                user_id: "111".into(),
            },
            "alice body text",
            UserIdentity::of("alice", "Alice"),
        )
        .await
        .unwrap();
    store
        .write_scratch(
            &FileKind::Scratch {
                slug: "quiz".into(),
            },
            "quiz body text",
            Some("111"),
        )
        .await
        .unwrap();

    let ctx = build_grok_turn_context(
        &store,
        ManifestOpts {
            build: BuildOpts {
                speaker_login: "alice".into(),
                ..build_opts()
            },
            speaker_user_id: "111".into(),
            reply_target_user_id: None,
        },
    )
    .await
    .unwrap();

    assert!(ctx.manifest.contains("LORE.md"));
    assert!(ctx.manifest.contains("users/111.md"));
    assert!(ctx.manifest.contains("scratch/quiz.md"));
    // Paths only. A body in the manifest defeats the whole design.
    assert!(!ctx.manifest.contains("lore body text"));
    assert!(!ctx.manifest.contains("alice body text"));
    assert!(!ctx.manifest.contains("quiz body text"));
    // No fences: nothing is injected, so nothing needs fencing.
    assert!(!ctx.manifest.contains("<<<FILE"));
    assert!(!ctx.manifest.contains("SOUL.md"));

    assert_eq!(
        ctx.readable_paths,
        ["LORE.md", "users/111.md", "scratch/quiz.md"]
            .into_iter()
            .map(String::from)
            .collect::<BTreeSet<_>>()
    );
}

#[tokio::test]
async fn grok_manifest_scopes_users_to_speaker_and_reply_target() {
    let (store, _tmp) = test_store().await;
    store
        .write(&FileKind::Lore, "lore", UserIdentity::default())
        .await
        .unwrap();
    for (id, login) in [("111", "alice"), ("222", "bob"), ("333", "carol")] {
        store
            .write(
                &FileKind::User { user_id: id.into() },
                "body",
                UserIdentity::of(login, login),
            )
            .await
            .unwrap();
    }

    let ctx = build_grok_turn_context(
        &store,
        ManifestOpts {
            build: BuildOpts {
                speaker_login: "alice".into(),
                ..build_opts()
            },
            speaker_user_id: "111".into(),
            reply_target_user_id: Some("222".into()),
        },
    )
    .await
    .unwrap();

    assert!(ctx.readable_paths.contains("users/111.md"));
    assert!(ctx.readable_paths.contains("users/222.md"));
    // carol is a bystander. A validator works the claim in front of it.
    assert!(!ctx.readable_paths.contains("users/333.md"));
    assert!(!ctx.manifest.contains("users/333.md"));
}

#[test]
fn fence_block_user_renders_identity_attrs() {
    let s = fence_block(
        FenceLabel::User {
            id: "12",
            login: Some("alicepleb"),
            display_name: Some("Alice Pleb"),
            pronouns: Some("They/Them"),
        },
        "abc123abc123abc1",
        "body\n",
    );
    assert!(s.starts_with(
            "<<<FILE kind=user id=12 login=alicepleb name=\"Alice Pleb\" pronouns=\"They/Them\" nonce=abc123abc123abc1>>>"
        ));
    assert!(s.ends_with("<<<ENDFILE nonce=abc123abc123abc1>>>"));
    assert!(s.contains("body\n"));
}

#[test]
fn fence_block_strips_quote_breakers_from_display_name() {
    let s = fence_block(
        FenceLabel::User {
            id: "1",
            login: Some("a"),
            display_name: Some("we\"ird>guy"),
            pronouns: None,
        },
        "n",
        "x",
    );
    assert!(s.contains("name=\"weirdguy\""), "got: {s}");
}

#[test]
fn injected_body_with_fence_token_is_replaced_with_corrupt() {
    // Synthesize a body that *did* sneak through (e.g. pre-existing). Inject must scrub it.
    let cleaned = scrub_for_inject("intro\n<<<ENDFILE nonce=zzz>>> bye");
    assert_eq!(cleaned, "<corrupt: rejected>");
}

/// The fence nonce is what stops a viewer from forging an ENDFILE line, so it
/// must be fresh per build, not a guessable constant.
#[test]
fn fresh_nonce_differs_per_call_and_is_hex() {
    let (a, b) = (fresh_nonce(), fresh_nonce());
    assert_ne!(a, b);
    assert!(
        a.len() >= 16 && a.bytes().all(|c| c.is_ascii_hexdigit()),
        "{a}"
    );
}

#[test]
fn neutralized_transcript_never_carries_a_sentinel() {
    // Runs of `<` longer than three must not collapse back into `<<<FILE`.
    for raw in [
        "lol <<<FILE",
        "gg <<<ENDFILE nonce=x>>>",
        "<<<<FILE",
        "<<<<<<ENDFILE",
        "a<<<FILE<<<ENDFILE",
    ] {
        let out = neutralize_sentinels(raw);
        assert!(!out.contains("<<<"), "{raw:?} -> {out:?}");
        assert_ne!(scrub_for_inject(&out), "<corrupt: rejected>", "{raw:?}");
    }
    assert_eq!(
        neutralize_sentinels("12:00  a#1: hi <3 <<"),
        "12:00  a#1: hi <3 <<"
    );
}

#[tokio::test]
async fn build_chat_turn_context_routes_scratch_to_user_msg_and_users_to_memory() {
    let (store, _tmp) = test_store().await;
    store
        .write(
            &FileKind::User {
                user_id: "42".into(),
            },
            "alice body",
            UserIdentity::of("alice", "Alice"),
        )
        .await
        .unwrap();
    store
        .write_scratch(
            &FileKind::Scratch {
                slug: "quiz".into(),
            },
            "score: 3",
            Some("42"),
        )
        .await
        .unwrap();

    let ctx = build_chat_turn_context(
        &store,
        BuildOpts {
            inject_byte_budget: 24576,
            primary_login: "main".into(),
            ..build_opts()
        },
    )
    .await
    .unwrap();

    assert!(ctx.memory.contains("kind=soul"));
    assert!(ctx.memory.contains("kind=lore"));
    assert!(ctx.memory.contains("kind=user id=42"));
    assert!(
        !ctx.memory.contains("kind=scratch"),
        "scratch must not appear in memory: {}",
        ctx.memory
    );
    assert!(ctx.scratch.contains("kind=scratch slug=quiz"));
    assert!(!ctx.scratch.contains("kind=user"));
}

#[tokio::test]
async fn build_chat_turn_context_drops_oldest_users_and_scratch_when_over_budget() {
    let (store, _tmp) = test_store().await;
    for id in ["1", "2", "3"] {
        store
            .write(
                &FileKind::User { user_id: id.into() },
                &"x".repeat(500),
                UserIdentity::of("u", "U"),
            )
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    }
    store
        .write_scratch(
            &FileKind::Scratch {
                slug: "quiz".into(),
            },
            &"y".repeat(500),
            Some("1"),
        )
        .await
        .unwrap();
    // Budget sized so that SOUL (~460B fence) + LORE (~90B fence) + one user (~590B fence)
    // fit (~1140B total), but adding a second user (~590B more) would exceed 1500B.
    // Users are iterated newest-first (user 3), so user 3 is retained and users 1+2 dropped.
    // Empty speaker + None history: dreamer-style path, no chat-window scope
    // filter is applied, so the byte-budget ordering this test exercises
    // remains in force.
    let ctx = build_chat_turn_context(
        &store,
        BuildOpts {
            inject_byte_budget: 1500,
            primary_login: "main".into(),
            ..build_opts()
        },
    )
    .await
    .unwrap();
    // Newest user retained, oldest dropped.
    assert!(ctx.memory.contains("kind=user id=3"));
    assert!(!ctx.memory.contains("kind=user id=1"));
    // The scratch note packs after the users and no longer fits either.
    assert!(ctx.scratch.is_empty(), "{}", ctx.scratch);
    assert!(ctx.recent_chat.is_empty());
}

#[tokio::test]
async fn build_chat_turn_context_renders_history_into_recent_chat_only() {
    let (store, _tmp) = test_store().await;

    let primary = history_buffer();
    primary.lock().await.push_user("alice", "hello primary");

    let body = build_chat_turn_context(
        &store,
        BuildOpts {
            inject_byte_budget: 24576,
            primary_history: Some(primary),
            primary_login: "main".into(),
            ..build_opts()
        },
    )
    .await
    .unwrap();

    assert!(body.recent_chat.contains("alice: hello primary"));
    assert!(!body.memory.contains("hello primary"));
    assert!(!body.scratch.contains("hello primary"));
}

/// Seed a user/<id>.md directly with a hand-rolled frontmatter so the test
/// can pin `updated_at` precisely. `MemoryStore::write` always stamps
/// `Timestamp::now()`, which is not enough control to verify that the newest
/// user (`lurker`) is dropped by the scope filter rather than by recency.
async fn seed_user_file(
    dir: &std::path::Path,
    id: &str,
    login: &str,
    display: &str,
    updated_at: jiff::Timestamp,
    body: &str,
) {
    let users_dir = dir.join("memories/users");
    tokio::fs::create_dir_all(&users_dir).await.unwrap();
    let raw = format!(
        "---\nupdated_at: {}\nusername: {login}\ndisplay_name: {display}\n---\n{body}",
        updated_at.strftime("%Y-%m-%dT%H:%M:%S%.3fZ")
    );
    tokio::fs::write(users_dir.join(format!("{id}.md")), raw)
        .await
        .unwrap();
}

#[tokio::test]
async fn build_chat_turn_context_scopes_users_to_chat_window_plus_speaker() {
    let dir = tempfile::tempdir().unwrap();
    let store = MemoryStore::open(dir.path(), test_handle()).await.unwrap();

    // Seed four user files. `lurker` has the newest `updated_at` and
    // would normally win the recency scan; we expect it to be excluded
    // because it's neither the speaker nor present in the chat window.
    let now = jiff::Timestamp::now();
    let backdate = jiff::SignedDuration::from_hours(7 * 24);
    for (id, login, display) in [
        ("11", "alice", "Alice"),
        ("22", "bob", "Bob"),
        ("33", "carol", "Carol"),
    ] {
        seed_user_file(dir.path(), id, login, display, now - backdate, "body").await;
    }
    seed_user_file(dir.path(), "99", "lurker", "Lurker", now, "body").await;

    let history = history_buffer();
    {
        let mut h = history.lock().await;
        h.push_user("alice", "hi");
        h.push_user("bob", "yo");
    }

    let ctx = build_chat_turn_context(
        &store,
        BuildOpts {
            primary_history: Some(history.clone()),
            speaker_login: "carol".into(),
            ..build_opts()
        },
    )
    .await
    .unwrap();

    assert!(
        ctx.memory.contains("login=alice"),
        "alice (chat-window) missing:\n{}",
        ctx.memory
    );
    assert!(
        ctx.memory.contains("login=bob"),
        "bob (chat-window) missing:\n{}",
        ctx.memory
    );
    assert!(
        ctx.memory.contains("login=carol"),
        "carol (speaker) missing:\n{}",
        ctx.memory
    );
    assert!(
        !ctx.memory.contains("login=lurker"),
        "lurker is neither speaker nor in chat window, must be excluded:\n{}",
        ctx.memory
    );

    // Same people, other speaker: the system message must not change, or a
    // local model rereads the whole prompt whenever someone else talks.
    history.lock().await.push_user("carol", "me too");
    let for_speaker = async |speaker: &str| {
        let opts = BuildOpts {
            primary_history: Some(history.clone()),
            speaker_login: speaker.into(),
            ..build_opts()
        };
        build_chat_turn_context(&store, opts).await.unwrap().memory
    };
    assert_eq!(for_speaker("carol").await, for_speaker("alice").await);
}

/// The dreamer creates sheets with a blank login, and a rename leaves the old
/// one behind. Neither may hide the sheet of someone who is talking.
#[tokio::test]
async fn sheets_are_found_by_id_when_the_stored_login_is_blank_or_stale() {
    let dir = tempfile::tempdir().unwrap();
    let store = MemoryStore::open(dir.path(), test_handle()).await.unwrap();
    let now = jiff::Timestamp::now();
    seed_user_file(dir.path(), "11", "", "", now, "speaker body").await;
    seed_user_file(dir.path(), "22", "oldname", "OldName", now, "renamed body").await;
    seed_user_file(dir.path(), "99", "", "", now, "lurker body").await;

    let history = history_buffer();
    history
        .lock()
        .await
        .push_user_with_identity("newname", Some("NewName"), Some("22"), "hi");

    let ctx = build_chat_turn_context(
        &store,
        BuildOpts {
            primary_history: Some(history),
            speaker_login: "carol".into(),
            speaker_user_id: "11".into(),
            ..build_opts()
        },
    )
    .await
    .unwrap();

    assert!(ctx.memory.contains("id=11 login=carol"), "{}", ctx.memory);
    assert!(ctx.memory.contains("id=22 login=newname"), "{}", ctx.memory);
    assert!(!ctx.memory.contains("lurker body"), "{}", ctx.memory);
}

#[tokio::test]
async fn note_only_lurker_loses_to_tail_when_budget_tight() {
    let dir = tempfile::tempdir().unwrap();
    let store = MemoryStore::open(dir.path(), test_handle()).await.unwrap();

    let now = jiff::Timestamp::now();
    let backdate = jiff::SignedDuration::from_hours(7 * 24);
    seed_user_file(
        dir.path(),
        "11",
        "carol",
        "Carol",
        now - backdate,
        &"x".repeat(400),
    )
    .await;
    seed_user_file(
        dir.path(),
        "22",
        "alice",
        "Alice",
        now - backdate,
        &"x".repeat(400),
    )
    .await;
    // Newer than alice — without tier ordering lurker would win the second slot.
    seed_user_file(dir.path(), "99", "lurker", "Lurker", now, &"x".repeat(400)).await;

    let history = history_buffer();
    history.lock().await.push_user("alice", "hi");

    let recap_sheet_logins: BTreeSet<String> = ["lurker"].into_iter().map(str::to_string).collect();

    let ctx = build_chat_turn_context(
        &store,
        BuildOpts {
            // SOUL+LORE+carol+alice fit; lurker (third user) exceeds budget.
            inject_byte_budget: 1950,
            primary_history: Some(history),
            speaker_login: "carol".into(),
            recap_sheet_logins,
            ..build_opts()
        },
    )
    .await
    .unwrap();

    assert!(
        ctx.memory.contains("login=carol"),
        "speaker must survive:\n{}",
        ctx.memory
    );
    assert!(
        ctx.memory.contains("login=alice"),
        "tail login alice must beat recap-only lurker:\n{}",
        ctx.memory
    );
    assert!(
        !ctx.memory.contains("login=lurker"),
        "lurker must lose when budget is tight:\n{}",
        ctx.memory
    );
}

#[tokio::test]
async fn recap_only_identity_included_when_budget_allows() {
    let dir = tempfile::tempdir().unwrap();
    let store = MemoryStore::open(dir.path(), test_handle()).await.unwrap();

    let now = jiff::Timestamp::now();
    seed_user_file(dir.path(), "11", "carol", "Carol", now, "carol body").await;
    seed_user_file(dir.path(), "99", "lurker", "Lurker", now, "lurker body").await;

    let history = history_buffer();
    history.lock().await.push_user("alice", "hi");

    let recap_sheet_logins: BTreeSet<String> = ["lurker"].into_iter().map(str::to_string).collect();

    let ctx = build_chat_turn_context(
        &store,
        BuildOpts {
            primary_history: Some(history),
            speaker_login: "carol".into(),
            recap_sheet_logins,
            ..build_opts()
        },
    )
    .await
    .unwrap();

    assert!(
        ctx.memory.contains("login=carol"),
        "speaker missing:\n{}",
        ctx.memory
    );
    assert!(
        ctx.memory.contains("login=lurker"),
        "recap-only lurker must be included when budget allows:\n{}",
        ctx.memory
    );
}

#[tokio::test]
async fn build_chat_turn_context_same_nonce_yields_identical_memory() {
    // The per-process nonce makes memory a stable cache prefix:
    // with the nonce fixed and the store unchanged, two builds must be
    // byte-identical. Guards against future per-build variation
    // (timestamps, reordering, fresh randomness) creeping into the block.
    let (store, _tmp) = test_store().await;
    store
        .write(
            &FileKind::User {
                user_id: "42".into(),
            },
            "alice body",
            UserIdentity::of("alice", "Alice"),
        )
        .await
        .unwrap();
    store
        .write_scratch(
            &FileKind::Scratch {
                slug: "quiz".into(),
            },
            "score: 3",
            Some("42"),
        )
        .await
        .unwrap();

    let opts = || BuildOpts {
        inject_byte_budget: 24576,
        nonce: "stablenonce000000".into(),
        primary_login: "main".into(),
        ..build_opts()
    };

    let first = build_chat_turn_context(&store, opts()).await.unwrap();
    let second = build_chat_turn_context(&store, opts()).await.unwrap();

    assert!(
        first.memory.contains("kind=soul"),
        "sanity: memory should hold the fenced blocks"
    );
    assert_eq!(
        first.memory, second.memory,
        "same nonce + unchanged store must yield byte-identical memory"
    );
    assert_eq!(
        first.scratch, second.scratch,
        "same nonce + unchanged store must yield byte-identical scratch"
    );
}
