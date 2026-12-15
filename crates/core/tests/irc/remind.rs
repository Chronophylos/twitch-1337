use super::common;

use async_trait::async_trait;
use common::{TestBot, TestBotBuilder};
use jiff::{SignedDuration, Timestamp};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::Semaphore;
use twitch_1337_core::{
    reminders::{Reminder, ReminderHandle, msg},
    settings::{Actor, SettingsOverrides},
    twitch::{
        chat_sender::{MAX_OUTBOUND_BYTES, fits_outbound_reply},
        helix_users::{UserLookup, UserLookupError},
    },
    util::clock::Clock,
};

const WAIT: Duration = Duration::from_secs(2);

fn now() -> Timestamp {
    "2026-12-15T14:00:00Z".parse().unwrap()
}
fn reminder(due_at: Timestamp, text: &str) -> Reminder {
    Reminder {
        setter_id: "11".into(),
        setter_login: "alice".into(),
        target_id: "22".into(),
        target_login: "someuser".into(),
        created_at: now() - SignedDuration::from_hours(12),
        due_at,
        next_chat: false,
        created_sequence: 0,
        text: text.into(),
    }
}
async fn reply(bot: &mut TestBot, user: &str, id: &str, text: &str) -> String {
    // Keep every output outside twitch-irc's five-message burst window.
    tokio::time::sleep(Duration::from_millis(180)).await;
    bot.send_privmsg_as(user, id, text).await;
    bot.expect_reply(WAIT).await
}
async fn empty(bot: &TestBot) {
    tokio::time::timeout(WAIT, async {
        while !bot.reminders.list("11").await.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("reminder was not removed");
}
async fn reopen(bot: &TestBot) -> ReminderHandle {
    ReminderHandle::load(bot.data_dir.path(), bot.settings.clone(), bot.clock.clone())
        .await
        .unwrap()
}

#[derive(Default)]
struct Lookup {
    forwards: HashMap<String, String>,
    backwards: HashMap<String, String>,
    fail: bool,
    calls: AtomicUsize,
    forward_entered: Option<Arc<Semaphore>>,
    forward_blocked: Option<Arc<Semaphore>>,
    entered: Option<Arc<Semaphore>>,
    blocked: Option<Arc<Semaphore>>,
}
#[async_trait]
impl UserLookup for Lookup {
    async fn user_id_by_login(&self, login: &str) -> Result<Option<String>, UserLookupError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(entered) = &self.forward_entered {
            entered.add_permits(1);
        }
        if let Some(blocked) = &self.forward_blocked {
            blocked.acquire().await.unwrap().forget();
        }
        if self.fail {
            return Err(UserLookupError::MissingToken);
        }
        Ok(self.forwards.get(login).cloned())
    }
    async fn logins_by_ids(
        &self,
        ids: &[&str],
    ) -> Result<HashMap<String, String>, UserLookupError> {
        for (index, id) in ids.iter().enumerate() {
            assert!(!ids[..index].contains(id));
        }
        if let Some(entered) = &self.entered {
            entered.add_permits(1);
        }
        if let Some(blocked) = &self.blocked {
            blocked.acquire().await.unwrap().forget();
        }
        if self.fail {
            return Err(UserLookupError::MissingToken);
        }
        Ok(ids
            .iter()
            .filter_map(|id| {
                self.backwards
                    .get(*id)
                    .map(|name| ((*id).to_owned(), name.clone()))
            })
            .collect())
    }
}

#[tokio::test]
async fn remind_self_alias_and_raw_reply_note_fire_once() {
    for command in ["!remind me", "!remindme"] {
        let mut bot = TestBotBuilder::new().at(now()).spawn().await;
        let out = reply(
            &mut bot,
            "alice",
            "11",
            &format!("{command} in 2m Äpfel  Trinken"),
        )
        .await;
        assert_eq!(
            out,
            msg::confirmation(1, now() + SignedDuration::from_mins(2))
        );
        assert_eq!(bot.reminders.list("11").await[0].1.text, "Äpfel  Trinken");
        bot.clock.advance(SignedDuration::from_mins(2));
        assert_eq!(
            bot.expect_reply(WAIT).await,
            "@alice Erinnerung: Äpfel Trinken"
        );
        bot.clock.advance(SignedDuration::from_hours(1));
        bot.expect_silent(Duration::from_millis(100)).await;
        assert!(reopen(&bot).await.list("11").await.is_empty());
        bot.shutdown().await;
    }
}

#[tokio::test]
async fn remind_other_normalizes_login_and_resolves_live_names() {
    let lookup = Lookup {
        forwards: [("someuser".into(), "22".into())].into(),
        backwards: [
            ("11".into(), "renamedalice".into()),
            ("22".into(), "renamedtarget".into()),
        ]
        .into(),
        ..Default::default()
    };
    let mut bot = TestBotBuilder::new()
        .at(now())
        .with_user_lookup(Arc::new(lookup))
        .spawn()
        .await;
    let out = reply(&mut bot, "alice", "11", "!remind @SomeUser 18:00 x").await;
    assert_eq!(
        out,
        msg::confirmation(1, "2026-12-15T17:00:00Z".parse().unwrap())
    );
    bot.clock.set("2026-12-15T17:00:00Z".parse().unwrap());
    assert_eq!(
        bot.expect_reply(WAIT).await,
        "@renamedtarget Erinnerung von @renamedalice: x"
    );
    bot.shutdown().await;
}

#[tokio::test]
async fn remind_refusals_and_reserved_tokens_do_not_lookup() {
    let lookup = Arc::new(Lookup::default());
    let mut bot = TestBotBuilder::new()
        .at(now())
        .with_user_lookup(lookup.clone())
        .with_mouth_identity("aurora", "33")
        .spawn()
        .await;
    for (command, expected) in [
        ("!remind", msg::USAGE),
        ("!remindme in 2x list", msg::INVALID_WHEN),
        ("!remind @LIST extra extra", msg::USAGE),
        ("!remindme --", msg::INVALID_TEXT),
        ("!remind @DEL 0", msg::USAGE),
        ("!remind bot in 2m text", msg::BOT_TARGET),
        ("!remind aurora in 2m text", msg::BOT_TARGET),
        ("!remind bad-name in 2m text", msg::INVALID_TARGET),
        ("!remind me in 2m a\tb", msg::INVALID_TEXT),
        ("!remind me in 2m", msg::INVALID_TEXT),
        ("!remind del 1 extra", msg::USAGE),
    ] {
        assert!(
            reply(&mut bot, "alice", "11", command)
                .await
                .contains(expected),
            "{command}"
        );
    }
    assert_eq!(
        reply(&mut bot, "alice", "11", "!remind @ME in 2m text").await,
        msg::confirmation(1, now() + SignedDuration::from_mins(2))
    );
    assert!(
        reply(&mut bot, "alice", "notnumeric", "!remind list")
            .await
            .contains(msg::IDENTITY_UNAVAILABLE)
    );
    assert_eq!(lookup.calls.load(Ordering::SeqCst), 0);
    assert!(
        reply(&mut bot, "alice", "11", "!remind unknown in 2m text")
            .await
            .contains(msg::UNKNOWN_TARGET)
    );
    assert_eq!(lookup.calls.load(Ordering::SeqCst), 1);
    bot.shutdown().await;
}

#[tokio::test]
async fn remind_lookup_failure_still_allows_self_and_rejects_mouth_id() {
    let mut bot = TestBotBuilder::new()
        .at(now())
        .with_user_lookup(Arc::new(Lookup {
            fail: true,
            ..Default::default()
        }))
        .spawn()
        .await;
    assert!(
        reply(&mut bot, "alice", "11", "!remind other in 2m x")
            .await
            .contains(msg::LOOKUP_UNAVAILABLE)
    );
    assert_eq!(
        reply(&mut bot, "alice", "11", "!remind me in 2m x").await,
        msg::confirmation(1, now() + SignedDuration::from_mins(2))
    );
    bot.shutdown().await;
    let mut bot = TestBotBuilder::new()
        .at(now())
        .with_users(&[("oldmouth", "33")])
        .with_mouth_identity("newmouth", "33")
        .spawn()
        .await;
    assert!(
        reply(&mut bot, "alice", "11", "!remind oldmouth in 2m x")
            .await
            .contains(msg::BOT_TARGET)
    );
    bot.shutdown().await;
}

#[tokio::test]
async fn remind_list_delete_ownership_is_immutable_identity() {
    let mut bot = TestBotBuilder::new()
        .at(now())
        .with_users(&[("alice", "11")])
        .spawn()
        .await;
    assert!(
        reply(&mut bot, "alice", "11", "!remind me in 2m secret")
            .await
            .contains("#1")
    );
    assert!(
        reply(&mut bot, "alice", "99", "!remind list")
            .await
            .contains(msg::EMPTY)
    );
    assert!(
        reply(&mut bot, "alice", "99", "!remind del 1")
            .await
            .contains(msg::DENIED)
    );
    assert!(
        reply(&mut bot, "someuser", "22", "!remind list alice")
            .await
            .contains(twitch_1337_core::commands::msg::ADMIN_DENIED)
    );
    let listing = reply(&mut bot, "renamed", "11", "!remind list").await;
    assert!(listing.contains("#1 15.12.2026 15:02:00 CET"));
    assert!(!listing.contains("secret"));
    assert_eq!(
        reply(&mut bot, "renamed", "11", "!remind del 1").await,
        msg::deletion(1)
    );
    assert!(
        reply(&mut bot, "renamed", "11", "!remind del 1")
            .await
            .contains(msg::NOT_FOUND)
    );
    bot.shutdown().await;
}

#[tokio::test]
async fn remind_all_moderator_roles_can_list_and_delete_other_setters() {
    for role in ["mod", "broadcaster", "hidden"] {
        let mut bot = TestBotBuilder::new()
            .at(now())
            .with_users(&[("alice", "11")])
            .with_settings(|o| {
                o.twitch.hidden_admins = Some(if role == "hidden" {
                    vec!["67890".into()]
                } else {
                    vec![]
                });
            })
            .with_seeded_reminders(
                2,
                [(1, reminder(now() + SignedDuration::from_hours(1), "secret"))].into(),
            )
            .spawn()
            .await;
        for command in ["!remind list alice", "!remind del 1"] {
            tokio::time::sleep(Duration::from_millis(180)).await;
            match role {
                "mod" => bot.send_as_mod("moderator", command).await,
                "broadcaster" => bot.send_as_broadcaster("broadcaster", command).await,
                _ => bot.send("hidden", command).await,
            }
            let out = bot.expect_reply(WAIT).await;
            assert!(out.contains("#1"), "{role}: {out}");
            assert!(!out.contains("secret"));
        }
        assert!(bot.reminders.list("11").await.is_empty());
        bot.shutdown().await;
    }
}

#[tokio::test]
async fn remind_list_packs_all_ids_in_due_order_and_help_resolves_alias() {
    let entries: BTreeMap<_, _> = (1..=35)
        .map(|id| {
            (
                id,
                reminder(now() + SignedDuration::from_mins(40 - id as i64), "hidden"),
            )
        })
        .collect();
    let mut bot = TestBotBuilder::new()
        .at(now())
        .with_seeded_reminders(36, entries)
        .spawn()
        .await;
    bot.send_privmsg_as("alice", "11", "!remind list").await;
    let mut ids = Vec::new();
    while ids.len() < 35 {
        let line = bot.expect_reply(WAIT).await;
        assert!(fits_outbound_reply(&line));
        assert!(!line.contains("hidden"));
        ids.extend(line.split(" | ").map(|entry| {
            entry
                .split_whitespace()
                .next()
                .unwrap()
                .trim_start_matches('#')
                .parse::<u64>()
                .unwrap()
        }));
    }
    assert_eq!(ids, (1..=35).rev().collect::<Vec<_>>());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        reply(&mut bot, "alice", "11", "!help remindme")
            .await
            .contains("!remind")
    );
    bot.shutdown().await;
}

#[tokio::test]
async fn remind_admin_channel_creation_is_denied_but_management_is_allowed() {
    let mut bot = TestBotBuilder::new()
        .at(now())
        .with_settings(|o| o.twitch.admin_channel = Some(Some("adminchan".into())))
        .with_seeded_reminders(
            2,
            [(1, reminder(now() + SignedDuration::from_hours(1), "public"))].into(),
        )
        .spawn()
        .await;
    // Startup announce precedes command replies.
    let _ = bot.expect_reply(WAIT).await;
    for (text, expected) in [
        ("!remind me in 2m private", msg::WRONG_CHANNEL),
        ("!remind del 1", "gelöscht."),
    ] {
        let raw = common::irc_line::privmsg_as_broadcaster("adminchan", "owner", text);
        bot.transport.inject.send(raw).await.unwrap();
        assert!(bot.expect_reply(WAIT).await.contains(expected));
        tokio::time::sleep(Duration::from_millis(180)).await;
    }
    assert!(bot.reminders.list("67890").await.is_empty());
    bot.clock.advance(SignedDuration::from_hours(2));
    bot.expect_silent(Duration::from_millis(100)).await;
    bot.shutdown().await;
}

#[tokio::test]
async fn remind_restart_cutoff_and_fractional_lateness() {
    for (age, expected) in [
        (
            SignedDuration::from_millis(500),
            Some("@someuser Erinnerung von @alice: note"),
        ),
        (
            SignedDuration::from_secs(1),
            Some("@someuser Erinnerung von @alice: note (verspätet)"),
        ),
        (
            SignedDuration::from_hours(6),
            Some("@someuser Erinnerung von @alice: note (verspätet)"),
        ),
        (
            SignedDuration::from_hours(6) + SignedDuration::from_nanos(1),
            None,
        ),
    ] {
        let mut bot = TestBotBuilder::new()
            .at(now())
            .with_seeded_reminders(2, [(1, reminder(now() - age, "note"))].into())
            .spawn()
            .await;
        if let Some(expected) = expected {
            assert_eq!(bot.expect_reply(WAIT).await, expected);
        } else {
            empty(&bot).await;
            bot.expect_silent(Duration::from_millis(100)).await;
        }
        assert!(reopen(&bot).await.list("11").await.is_empty());
        bot.shutdown().await;
    }
}

#[tokio::test]
async fn remind_unicode_truncation_and_independent_lookup_fallbacks() {
    for (backwards, fail, expected_prefix) in [
        (
            [
                ("11".into(), "newsetter".into()),
                ("22".into(), "bad-login".into()),
            ]
            .into(),
            false,
            "@someuser Erinnerung von @newsetter: ",
        ),
        (HashMap::new(), true, "@someuser Erinnerung von @alice: "),
    ] {
        let mut bot = TestBotBuilder::new()
            .at(now())
            .with_user_lookup(Arc::new(Lookup {
                backwards,
                fail,
                ..Default::default()
            }))
            .with_seeded_reminders(
                2,
                [(
                    1,
                    reminder(now() - SignedDuration::from_secs(1), &"🙂".repeat(300)),
                )]
                .into(),
            )
            .spawn()
            .await;
        let out = bot.expect_reply(WAIT).await;
        assert!(out.starts_with(expected_prefix));
        assert!(out.ends_with("… (verspätet)"));
        assert!(out.len() <= MAX_OUTBOUND_BYTES);
        bot.expect_silent(Duration::from_millis(100)).await;
        bot.shutdown().await;
    }
}

#[tokio::test]
async fn remind_remove_is_persisted_before_lookup_and_shutdown_never_replays() {
    let entered = Arc::new(Semaphore::new(0));
    let blocked = Arc::new(Semaphore::new(0));
    let bot = TestBotBuilder::new()
        .at(now())
        .with_user_lookup(Arc::new(Lookup {
            entered: Some(entered.clone()),
            blocked: Some(blocked),
            ..Default::default()
        }))
        .with_seeded_reminders(2, [(1, reminder(now(), "never sent"))].into())
        .spawn()
        .await;
    tokio::time::timeout(WAIT, entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    assert!(reopen(&bot).await.list("11").await.is_empty());
    let dir = bot.data_dir.path().to_owned();
    let settings = bot.settings.clone();
    let clock = bot.clock.clone();
    // Hold the temp directory while shutdown consumes the bot.
    let persisted = tokio::fs::read(dir.join("reminders.ron")).await.unwrap();
    bot.shutdown().await;
    let restored = tempfile::tempdir().unwrap();
    twitch_1337_core::util::persist::atomic_write_bytes_async(
        &persisted,
        &restored.path().join("reminders.ron"),
        "reminders.ron",
    )
    .await
    .unwrap();
    let reopened = ReminderHandle::load(restored.path(), settings, clock)
        .await
        .unwrap();
    assert!(reopened.list("11").await.is_empty());
}

#[tokio::test]
async fn remind_changes_reset_sleep_and_live_cutoff_is_used() {
    let mut bot = TestBotBuilder::new().at(now()).spawn().await;
    let late = bot
        .reminders
        .add(
            ("11", "alice"),
            ("22", "someuser"),
            now() + SignedDuration::from_hours(1),
            "deleted",
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    bot.reminders
        .add(
            ("11", "alice"),
            ("22", "someuser"),
            now() + SignedDuration::from_secs(60),
            "early",
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    bot.clock.advance(SignedDuration::from_secs(60));
    assert_eq!(
        bot.expect_reply(WAIT).await,
        "@someuser Erinnerung von @alice: early"
    );
    bot.reminders.delete(late, "11", false).await.unwrap();
    bot.reminders
        .add(
            ("11", "alice"),
            ("22", "someuser"),
            bot.clock.now_utc() + SignedDuration::from_secs(60),
            "drop",
        )
        .await
        .unwrap();
    let mut patch = SettingsOverrides::default();
    patch.reminders.late_cutoff_secs = Some(0);
    bot.settings_store
        .apply(
            patch,
            Actor {
                user_id: "11".into(),
                user_login: "alice".into(),
            },
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    bot.clock.advance(SignedDuration::from_secs(61));
    empty(&bot).await;
    bot.clock.advance(SignedDuration::from_hours(2));
    bot.expect_silent(Duration::from_millis(100)).await;
    bot.shutdown().await;
}

#[tokio::test]
async fn remind_failed_due_save_preserves_note_and_retry_waits() {
    let mut bot = TestBotBuilder::new().at(now()).spawn().await;
    bot.reminders
        .add(
            ("11", "alice"),
            ("22", "someuser"),
            now() + SignedDuration::from_secs(60),
            "retry",
        )
        .await
        .unwrap();
    let path = bot.data_dir.path().join("reminders.ron");
    tokio::fs::remove_file(&path).await.unwrap();
    tokio::fs::create_dir(&path).await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    bot.clock.advance(SignedDuration::from_secs(60));
    bot.expect_silent(Duration::from_millis(100)).await;
    assert_eq!(bot.reminders.list("11").await[0].1.text, "retry");
    tokio::fs::remove_dir(&path).await.unwrap();
    bot.clock.advance(SignedDuration::from_secs(1));
    assert_eq!(
        bot.expect_reply(WAIT).await,
        "@someuser Erinnerung von @alice: retry (verspätet)"
    );
    assert!(reopen(&bot).await.list("11").await.is_empty());
    bot.shutdown().await;
}

#[tokio::test]
async fn remind_delivery_self_uses_ids_not_login_snapshots() {
    for same_id in [true, false] {
        let mut entry = reminder(now(), "identity");
        if same_id {
            entry.target_id = entry.setter_id.clone();
            entry.target_login = "renamed".into();
        } else {
            entry.target_login = entry.setter_login.clone();
        }
        let mut bot = TestBotBuilder::new()
            .at(now())
            .with_seeded_reminders(2, [(1, entry)].into())
            .spawn()
            .await;
        let line = bot.expect_reply(WAIT).await;
        assert_eq!(
            line,
            if same_id {
                "@renamed Erinnerung: identity"
            } else {
                "@alice Erinnerung von @alice: identity"
            }
        );
        bot.shutdown().await;
    }
}

#[tokio::test]
async fn remind_target_cannot_delete_and_reply_mentions_are_skipped() {
    let mut bot = TestBotBuilder::new()
        .at(now())
        .with_seeded_reminders(
            2,
            [(
                1,
                reminder(
                    now() + SignedDuration::from_hours(1),
                    "target cannot delete",
                ),
            )]
            .into(),
        )
        .spawn()
        .await;
    assert!(
        reply(&mut bot, "someuser", "22", "!remind del 1")
            .await
            .contains(msg::DENIED)
    );
    bot.send_reply(
        "alice",
        "@parent !remindme in 2m Reply  Note",
        "parent",
        "hi",
    )
    .await;
    assert!(bot.expect_reply(WAIT).await.contains("#2"));
    assert_eq!(bot.reminders.list("67890").await[0].1.text, "Reply  Note");
    bot.shutdown().await;
}

#[tokio::test]
async fn remind_real_registry_publishes_command_and_alias_not_tools_in_json() {
    let bot = TestBotBuilder::new()
        .at(now())
        .with_web("127.0.0.1:0")
        .spawn()
        .await;
    let catalog: serde_json::Value = reqwest::get(bot.web_url("/commands.json"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let entry = catalog["commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == "!remind")
        .unwrap();
    assert_eq!(entry["aliases"], serde_json::json!(["!remindme"]));
    assert_eq!(entry["permission"], "everyone");
    assert_eq!(entry["description"], msg::DESCRIPTION);
    assert_eq!(entry["usage"], msg::USAGE);
    assert!(!catalog.to_string().contains("set_reminder"));
    bot.shutdown().await;
}

#[tokio::test]
async fn remind_empty_and_future_sleep_shutdown_cleanly() {
    TestBotBuilder::new()
        .at(now())
        .spawn()
        .await
        .shutdown()
        .await;
    TestBotBuilder::new()
        .at(now())
        .with_seeded_reminders(
            2,
            [(
                1,
                reminder(now() + SignedDuration::from_hours(24), "future"),
            )]
            .into(),
        )
        .spawn()
        .await
        .shutdown()
        .await;
}

#[tokio::test]
async fn remind_command_cap_and_failed_save_never_confirm() {
    let mut bot = TestBotBuilder::new()
        .at(now())
        .with_settings(|o| o.reminders.max_pending_per_setter = Some(1))
        .spawn()
        .await;
    assert!(
        reply(&mut bot, "alice", "11", "!remind me in 2m one")
            .await
            .contains("#1")
    );
    assert!(
        reply(&mut bot, "renamed", "11", "!remind me in 3m two")
            .await
            .contains(msg::LIMIT)
    );
    let path = bot.data_dir.path().join("reminders.ron");
    tokio::fs::remove_file(&path).await.unwrap();
    tokio::fs::create_dir(&path).await.unwrap();
    assert!(
        reply(&mut bot, "alice", "11", "!remind del 1")
            .await
            .contains(msg::PERSIST_FAILED)
    );
    assert_eq!(bot.reminders.list("11").await[0].0, 1);
    assert!(
        reply(&mut bot, "other", "22", "!remind me in 2m failed")
            .await
            .contains(msg::PERSIST_FAILED)
    );
    assert!(bot.reminders.list("22").await.is_empty());
    tokio::fs::remove_dir(path).await.unwrap();
    bot.shutdown().await;
}

#[tokio::test]
async fn remind_deleting_earliest_recomputes_future_wait() {
    let mut bot = TestBotBuilder::new().at(now()).spawn().await;
    let first = bot
        .reminders
        .add(
            ("11", "alice"),
            ("22", "someuser"),
            now() + SignedDuration::from_secs(60),
            "deleted first",
        )
        .await
        .unwrap();
    bot.reminders
        .add(
            ("11", "alice"),
            ("22", "someuser"),
            now() + SignedDuration::from_secs(120),
            "remaining",
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    bot.reminders.delete(first, "11", false).await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    bot.clock.advance(SignedDuration::from_secs(60));
    bot.expect_silent(Duration::from_millis(50)).await;
    bot.clock.advance(SignedDuration::from_secs(60));
    assert_eq!(
        bot.expect_reply(WAIT).await,
        "@someuser Erinnerung von @alice: remaining"
    );
    bot.shutdown().await;
}

#[tokio::test]
async fn remind_command_rejects_oversize_and_control_notes_without_mutating() {
    let mut bot = TestBotBuilder::new().at(now()).spawn().await;
    for note in [
        "🙂".repeat(301),
        "control\u{0007}note".into(),
        "    ".into(),
    ] {
        assert!(
            reply(&mut bot, "alice", "11", &format!("!remind me in 2m {note}"))
                .await
                .contains(msg::INVALID_TEXT)
        );
        assert!(bot.reminders.list("11").await.is_empty());
    }
    assert!(
        reply(
            &mut bot,
            "alice",
            "11",
            &format!("!remindme in 2m {}", "🙂".repeat(300))
        )
        .await
        .contains("#1")
    );
    assert_eq!(
        bot.reminders.list("11").await[0].1.text.chars().count(),
        300
    );
    bot.shutdown().await;
}

#[tokio::test]
async fn remind_shutdown_interrupts_a_flush_blocked_send_without_replaying() {
    let mut bot = TestBotBuilder::new().at(now()).spawn().await;
    let gate = bot.transport.send_gate.clone();
    gate.block();
    let due = now() + SignedDuration::from_secs(60);
    let first = bot
        .reminders
        .add(("11", "alice"), ("22", "someuser"), due, "blocked send")
        .await
        .unwrap();
    let second = bot
        .reminders
        .add(("11", "alice"), ("22", "someuser"), due, "still pending")
        .await
        .unwrap();
    bot.clock.set(due);
    tokio::time::timeout(WAIT, gate.wait_until_blocked())
        .await
        .expect("delivery never reached transport flush");
    // send_message's acknowledgement follows poll_flush; the fire loop must still
    // await its first say, rather than removing the second due Reminder.
    assert_eq!(
        bot.reminders
            .list("11")
            .await
            .iter()
            .map(|(id, _)| *id)
            .collect::<Vec<_>>(),
        vec![second]
    );
    let disk = reopen(&bot).await;
    assert_eq!(
        disk.list("11")
            .await
            .iter()
            .map(|(id, _)| *id)
            .collect::<Vec<_>>(),
        vec![second]
    );
    assert_ne!(first, second);
    bot.expect_silent(Duration::from_millis(30)).await;
    let saved = tokio::fs::read(bot.data_dir.path().join("reminders.ron"))
        .await
        .unwrap();
    let settings = bot.settings.clone();
    let clock = bot.clock.clone();
    tokio::time::timeout(WAIT, bot.shutdown())
        .await
        .expect("shutdown waited on the blocked IRC send");
    gate.release();
    let restart_dir = tempfile::tempdir().unwrap();
    twitch_1337_core::util::persist::atomic_write_bytes_async(
        &saved,
        &restart_dir.path().join("reminders.ron"),
        "reminders.ron",
    )
    .await
    .unwrap();
    let restarted = ReminderHandle::load(restart_dir.path(), settings, clock)
        .await
        .unwrap();
    assert_eq!(
        restarted
            .list("11")
            .await
            .iter()
            .map(|(id, _)| *id)
            .collect::<Vec<_>>(),
        vec![second]
    );
}

#[tokio::test]
async fn remind_missing_sender_id_refuses_at_command_boundary() {
    use twitch_1337_core::commands::{Command, CommandCancellation, CommandContext, UserKey};
    use twitch_1337_core::twitch::{ChatSender, echo::EchoGuard};
    use twitch_irc::{
        ClientConfig, TwitchIRCClient,
        login::StaticLoginCredentials,
        message::{IRCMessage, PrivmsgMessage},
    };

    let mut bot = TestBotBuilder::new().at(now()).spawn().await;
    let mut transport = common::fake_transport::install().await;
    let credentials = StaticLoginCredentials::new("bot".into(), None);
    let (_incoming, client) = TwitchIRCClient::<common::fake_transport::FakeTransport, _>::new(
        ClientConfig::new_simple(credentials),
    );
    let text = "!remind me in 2m never stored";
    let raw = common::irc_line::privmsg("test", "alice", text);
    let mut message = PrivmsgMessage::try_from(IRCMessage::parse(&raw).unwrap()).unwrap();
    // The IRC parser requires user-id, so exercise the command's independently
    // required identity boundary on the constructed message instead.
    message.sender.id.clear();
    let context = CommandContext {
        privmsg: message,
        sender: ChatSender::new(Arc::new(client)),
        settings: bot.settings.clone(),
        trigger: "!remind".into(),
        args: vec!["me".into(), "in".into(), "2m".into(), "never stored".into()],
        cancellation: CommandCancellation::new(),
        user_key: UserKey::Login("alice".into()),
    };
    let command = twitch_1337_core::commands::remind::RemindCommand::new(
        bot.reminders.clone(),
        Arc::new(Lookup::default()),
        "test".into(),
        "bot".into(),
        Arc::new(EchoGuard::new(Default::default())),
    );
    command.execute(context).await.unwrap();
    let line = tokio::time::timeout(WAIT, async {
        loop {
            let line = transport.capture.recv().await.unwrap();
            if line.contains("PRIVMSG") {
                break line;
            }
        }
    })
    .await
    .unwrap();
    assert!(line.contains(msg::IDENTITY_UNAVAILABLE));
    assert!(bot.reminders.list("").await.is_empty());
    bot.expect_silent(Duration::from_millis(30)).await;
    bot.shutdown().await;
}

#[tokio::test]
async fn remind_next_chat_management_precedes_delivery_and_creation_is_excluded() {
    let mut bot = TestBotBuilder::new().at(now()).spawn().await;
    assert_eq!(
        reply(&mut bot, "alice", "11", "!remindme -- morgen Wasser").await,
        msg::next_chat_confirmation(1)
    );
    bot.expect_silent(Duration::from_millis(50)).await;
    assert_eq!(
        reply(&mut bot, "alice", "11", "!remind list").await,
        msg::next_chat_entry(1)
    );
    assert_eq!(
        bot.expect_reply(WAIT).await,
        "@alice Erinnerung: morgen Wasser"
    );
    assert_eq!(
        reply(&mut bot, "alice", "11", "!remind me first").await,
        msg::next_chat_confirmation(2)
    );
    assert_eq!(
        reply(&mut bot, "alice", "11", "!remindme second").await,
        msg::next_chat_confirmation(3)
    );
    assert_eq!(bot.expect_reply(WAIT).await, "@alice Erinnerung: first");
    assert_eq!(
        reply(&mut bot, "alice", "11", "!remind del 3").await,
        msg::deletion(3)
    );
    bot.expect_silent(Duration::from_millis(50)).await;
    assert!(reopen(&bot).await.list("11").await.is_empty());
    bot.shutdown().await;
}

#[tokio::test]
async fn remind_next_chat_other_identity_all_oldest_first_and_no_expiry() {
    let lookup = Lookup {
        forwards: [("someuser".into(), "22".into())].into(),
        ..Default::default()
    };
    let mut bot = TestBotBuilder::new()
        .at(now())
        .with_user_lookup(Arc::new(lookup))
        .spawn()
        .await;
    for (id, command) in [
        (1, "!remind someuser note one"),
        (2, "!remind someuser -- morgen note two"),
    ] {
        assert_eq!(
            reply(&mut bot, "alice", "11", command).await,
            msg::next_chat_confirmation(id)
        );
    }
    let other_channel =
        common::irc_line::privmsg_with("other_channel", "someuser", "hi", &[("user-id", "22")]);
    bot.transport.inject.send(other_channel).await.unwrap();
    bot.expect_silent(Duration::from_millis(50)).await;
    bot.send_privmsg_as("someuser", "99", "wrong identity")
        .await;
    bot.expect_silent(Duration::from_millis(50)).await;
    bot.send_privmsg_as("renamed", "22", "!unknown").await;
    assert_eq!(
        bot.expect_reply(WAIT).await,
        "@renamed Erinnerung von @alice: note one"
    );
    assert_eq!(
        bot.expect_reply(WAIT).await,
        "@renamed Erinnerung von @alice: morgen note two"
    );
    bot.send_privmsg_as("renamed", "22", "again").await;
    bot.expect_silent(Duration::from_millis(50)).await;
    assert!(reopen(&bot).await.list("11").await.is_empty());
    let mut entry = reminder(now() - SignedDuration::from_hours(24 * 365), "restored");
    entry.next_chat = true;
    let mut restored = TestBotBuilder::new()
        .at(now())
        .with_seeded_reminders(2, [(1, entry)].into())
        .spawn()
        .await;
    restored.send_privmsg_as("renamed", "22", "hello").await;
    assert_eq!(
        restored.expect_reply(WAIT).await,
        "@renamed Erinnerung von @alice: restored"
    );
    restored.shutdown().await;
    bot.shutdown().await;
}

async fn expect_help_during_lookup(bot: &mut TestBot, entered: &Semaphore) {
    tokio::time::timeout(WAIT, entered.acquire())
        .await
        .expect("lookup never started")
        .unwrap()
        .forget();
    bot.send_privmsg_as("viewer", "99", "!help remindme").await;
    assert!(bot.expect_reply(WAIT).await.contains("!remind"));
}

#[tokio::test]
async fn remind_target_lookup_does_not_block_unrelated_help() {
    let entered = Arc::new(Semaphore::new(0));
    let blocked = Arc::new(Semaphore::new(0));
    let mut bot = TestBotBuilder::new()
        .at(now())
        .with_user_lookup(Arc::new(Lookup {
            forwards: [("someuser".into(), "22".into())].into(),
            forward_entered: Some(entered.clone()),
            forward_blocked: Some(blocked.clone()),
            ..Default::default()
        }))
        .spawn()
        .await;
    bot.send_privmsg_as("alice", "11", "!remind someuser water")
        .await;
    expect_help_during_lookup(&mut bot, &entered).await;
    blocked.add_permits(1);
    assert_eq!(bot.expect_reply(WAIT).await, msg::next_chat_confirmation(1));
    bot.shutdown().await;
}

#[tokio::test]
async fn remind_next_chat_batches_setters_without_blocking_unrelated_help() {
    let entered = Arc::new(Semaphore::new(0));
    let blocked = Arc::new(Semaphore::new(0));
    let entries = [(1, "11", "one"), (2, "33", "two"), (3, "11", "three")]
        .into_iter()
        .map(|(id, setter, text)| {
            let mut entry = reminder(now(), text);
            entry.next_chat = true;
            entry.setter_id = setter.into();
            entry.created_at = now() - SignedDuration::from_secs(5 - id as i64);
            (id, entry)
        })
        .collect();
    let mut bot = TestBotBuilder::new()
        .at(now())
        .with_seeded_reminders(4, entries)
        .with_user_lookup(Arc::new(Lookup {
            backwards: [
                ("11".into(), "first".into()),
                ("33".into(), "second".into()),
            ]
            .into(),
            entered: Some(entered.clone()),
            blocked: Some(blocked.clone()),
            ..Default::default()
        }))
        .spawn()
        .await;
    bot.send_privmsg_as("renamed", "22", "hello").await;
    expect_help_during_lookup(&mut bot, &entered).await;
    let persisted = reopen(&bot).await;
    assert_eq!(persisted.list("11").await.len(), 2);
    assert_eq!(persisted.list("33").await.len(), 1);
    blocked.add_permits(1);
    for (setter, text) in [("first", "one"), ("second", "two"), ("first", "three")] {
        assert_eq!(
            bot.expect_reply(WAIT).await,
            format!("@renamed Erinnerung von @{setter}: {text}")
        );
    }
    assert_eq!(entered.available_permits(), 0);
    bot.shutdown().await;
}

#[tokio::test]
async fn remind_next_chat_self_uses_current_login_without_lookup() {
    let entered = Arc::new(Semaphore::new(0));
    let mut bot = TestBotBuilder::new()
        .at(now())
        .with_user_lookup(Arc::new(Lookup {
            entered: Some(entered.clone()),
            blocked: Some(Arc::new(Semaphore::new(0))),
            ..Default::default()
        }))
        .spawn()
        .await;
    assert_eq!(
        reply(&mut bot, "alice", "11", "!remindme water").await,
        msg::next_chat_confirmation(1)
    );
    bot.send_privmsg_as("renamed", "11", "hello").await;
    assert_eq!(bot.expect_reply(WAIT).await, "@renamed Erinnerung: water");
    assert_eq!(entered.available_permits(), 0);
    bot.shutdown().await;
}
