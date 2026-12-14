use super::common;

use std::time::Duration;

use common::{TestBot, TestBotBuilder};
use twitch_1337_core::commands::{ping_admin::msg, reply_emotes};

const INVALID_EMOTE: &str = "TestInvalid";
const DENIED_EMOTE: &str = "TestDenied";
const COOLDOWN_EMOTE: &str = "TestCooldown";
/// Distinct user ids: ping members are keyed by id (ADR-0021).
const ALICE_ID: &str = "100";
const BOB_ID: &str = "200";

fn builder() -> TestBotBuilder {
    TestBotBuilder::new().with_settings(|o| {
        o.reply_emotes.invalid = Some(vec![INVALID_EMOTE.into()]);
        o.reply_emotes.denied = Some(vec![DENIED_EMOTE.into()]);
        o.reply_emotes.cooldown = Some(vec![COOLDOWN_EMOTE.into()]);
    })
}

/// Create a ping named "hi" as broadcaster, then have alice and bob join.
/// Consumes their ack messages so the caller starts with a clean capture queue.
async fn setup_hi_ping(bot: &mut TestBot) {
    bot.send_as_broadcaster("broadcaster", "!p create hi yo {mentions}")
        .await;
    let _ = bot.expect_say(Duration::from_secs(2)).await;

    bot.send_privmsg_as("alice", ALICE_ID, "!p join hi").await;
    let _ = bot.expect_say(Duration::from_secs(1)).await;

    bot.send_privmsg_as("bob", BOB_ID, "!p join hi").await;
    let _ = bot.expect_say(Duration::from_secs(1)).await;
}

/// Create a ping as broadcaster, have two users join, then verify the trigger
/// renders mentions correctly (template has no {sender}, so sender is included).
#[tokio::test]
async fn ping_trigger_renders_template_with_mentions() {
    let mut bot = builder().spawn().await;

    setup_hi_ping(&mut bot).await;

    // Alice triggers !hi. Template "yo {mentions}" has no {sender},
    // so both alice and bob appear in mentions.
    bot.send_privmsg_as("alice", ALICE_ID, "!hi").await;
    let out = bot.expect_say(Duration::from_secs(2)).await;
    assert!(
        out.contains("@bob"),
        "expected @bob in trigger output: {out}"
    );
    assert!(
        out.contains("@alice"),
        "sender alice should be included when template has no {{sender}}: {out}"
    );

    bot.shutdown().await;
}

/// After the first trigger, a second immediate trigger should be blocked by
/// the cooldown and return a "Bitte warte noch … <configured emote>" reply.
#[tokio::test]
async fn ping_cooldown_blocks_second_trigger() {
    let mut bot = builder()
        .with_settings(|o| {
            o.pings.cooldown = Some(60);
        })
        .spawn()
        .await;

    setup_hi_ping(&mut bot).await;

    // First trigger fires successfully.
    bot.send_privmsg_as("alice", ALICE_ID, "!hi").await;
    let first = bot.expect_say(Duration::from_secs(2)).await;
    assert!(
        first.contains("@bob"),
        "first trigger should mention bob: {first}"
    );

    // The handler records the cooldown timestamp after sending the response;
    // yield briefly so the write lands before we fire the second trigger.
    tokio::time::sleep(Duration::from_millis(150)).await;

    // Second trigger while cooldown active.
    // Real reply: "Bitte warte noch {remaining} TestCooldown"
    bot.send_privmsg_as("alice", ALICE_ID, "!hi").await;
    let second = bot.expect_reply(Duration::from_secs(2)).await;
    assert!(
        second.starts_with(&format!("{} ", reply_emotes::msg::COOLDOWN_PREFIX))
            && second.ends_with(&format!(" {COOLDOWN_EMOTE}")),
        "expected cooldown reply, got: {second}"
    );

    bot.shutdown().await;
}

/// A non-admin user attempting `!p create` should be rejected and the ping
/// must not be created (triggering !evil afterward stays silent).
#[tokio::test]
async fn ping_admin_rejects_non_admin_create() {
    let mut bot = builder().spawn().await;

    bot.send("random_user", "!p create evil yo {mentions}")
        .await;
    let rejection = bot.expect_reply(Duration::from_secs(2)).await;
    assert_eq!(rejection, format!("{} {DENIED_EMOTE}", msg::ADMIN_DENIED));

    // The ping was NOT created. A non-member trigger would be skipped either
    // way, so check the store, which the rejection reply already follows.
    let pings = std::fs::read_to_string(bot.data_dir.path().join("pings.ron")).unwrap_or_default();
    assert!(!pings.contains("evil"), "{pings}");

    bot.shutdown().await;
}

/// Joining a ping that does not exist names the missing ping, not the
/// generic "already joined" reply.
#[tokio::test]
async fn ping_join_missing_reports_not_found() {
    let mut bot = builder().spawn().await;

    bot.send("alice", "!p join ghost").await;
    let out = bot.expect_reply(Duration::from_secs(2)).await;
    assert_eq!(out, format!("{} {INVALID_EMOTE}", msg::not_found("ghost")));

    bot.shutdown().await;
}

/// `!p join` / `!p leave` share a per-user cooldown: a second toggle inside
/// the window is refused instead of rewriting pings.ron again.
#[tokio::test]
async fn ping_join_within_cooldown_gets_cooldown_reply() {
    let mut bot = builder().spawn().await;

    bot.send_as_broadcaster("broadcaster", "!p create hi yo {mentions}")
        .await;
    let _ = bot.expect_say(Duration::from_secs(2)).await;

    bot.send("alice", "!p join hi").await;
    let first = bot.expect_say(Duration::from_secs(2)).await;
    assert!(first.contains(msg::SELF_OP_DONE), "first join: {first}");

    bot.send("alice", "!p leave hi").await;
    let second = bot.expect_reply(Duration::from_secs(2)).await;
    assert!(
        second.starts_with(&format!("{} ", reply_emotes::msg::COOLDOWN_PREFIX))
            && second.ends_with(&format!(" {COOLDOWN_EMOTE}")),
        "expected cooldown reply, got: {second}"
    );

    bot.shutdown().await;
}

/// ADR-0021: a renamed member stays in the ping and is mentioned under the
/// new login; whoever takes the old login is no member.
#[tokio::test]
async fn renamed_member_keeps_membership_under_new_login() {
    let mut bot = builder()
        .with_users(&[("alice_new", ALICE_ID), ("bob", BOB_ID)])
        .spawn()
        .await;
    setup_hi_ping(&mut bot).await;

    bot.send_privmsg_as("alice", "999", "!hi").await;
    bot.expect_silent(Duration::from_millis(400)).await;

    bot.send_privmsg_as("alice_new", ALICE_ID, "!hi").await;
    let out = bot.expect_say(Duration::from_secs(2)).await;
    let mentions: Vec<&str> = out.split(' ').filter(|w| w.starts_with('@')).collect();
    assert_eq!(mentions, ["@alice_new", "@bob"], "{out}");

    bot.shutdown().await;
}

/// `!p add` resolves the typed login to a user id and rejects one Helix does
/// not know; `!p remove` of a login Helix no longer knows falls back to the
/// stored login so a Mod can still clean up.
#[tokio::test]
async fn admin_add_and_remove_resolve_logins() {
    let mut bot = builder().with_users(&[("carol", "300")]).spawn().await;
    bot.send_as_broadcaster("broadcaster", "!p create hi yo {mentions}")
        .await;
    let _ = bot.expect_say(Duration::from_secs(2)).await;

    bot.send_as_broadcaster("broadcaster", "!p add hi ghost")
        .await;
    let out = bot.expect_reply(Duration::from_secs(2)).await;
    assert_eq!(
        out,
        format!("{} {INVALID_EMOTE}", msg::unknown_user("ghost"))
    );

    bot.send_as_broadcaster("broadcaster", "!p add hi @Carol")
        .await;
    let out = bot.expect_reply(Duration::from_secs(2)).await;
    assert_eq!(out, msg::member_added("carol", "hi"));

    // The bot's JOIN plus five lines in a row would cross twitch-irc's
    // 5-per-150 ms limiter, which the fake transport cannot follow onto a
    // second connection.
    tokio::time::sleep(Duration::from_millis(800)).await;

    // Alice joined herself, then renamed away: Helix no longer knows "alice".
    bot.send_privmsg_as("alice", ALICE_ID, "!p join hi").await;
    let _ = bot.expect_say(Duration::from_secs(1)).await;
    bot.send_as_broadcaster("broadcaster", "!p remove hi alice")
        .await;
    let out = bot.expect_reply(Duration::from_secs(2)).await;
    assert_eq!(out, msg::member_removed("alice", "hi"));

    bot.send_privmsg_as("carol", "300", "!hi").await;
    let out = bot.expect_say(Duration::from_secs(2)).await;
    assert!(out.ends_with("yo @carol"), "{out}");

    bot.shutdown().await;
}
