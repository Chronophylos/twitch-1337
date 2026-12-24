use super::common;
use twitch_1337_core as twitch_1337;

use std::collections::HashMap;
use std::time::Duration;

use common::{TestBot, TestBotBuilder};
use jiff::civil;
use twitch_1337::PersonalBest;
use twitch_1337::commands::reply_emotes::msg::COOLDOWN_PREFIX;
use twitch_1337::commands::suspend::msg;
use twitch_1337::suspend::ParseDurationError;
use twitch_1337::twitch::announce::version_line;

/// twitch-irc's default rate limiter allows 5 msgs / 150 ms per connection.
/// When a test crosses that threshold the client opens a second connection,
/// but FakeTransport's `install()` slot has already been drained — the
/// second connect hangs. Tests that cross the boundary pause long enough
/// for the earlier sends to age out of the rate window.
const RATE_LIMIT_DRAIN_DELAY: Duration = Duration::from_millis(800);

const INVALID_EMOTE: &str = "TestInvalid";
const DENIED_EMOTE: &str = "TestDenied";

fn builder() -> TestBotBuilder {
    TestBotBuilder::new().with_settings(|o| {
        o.reply_emotes.invalid = Some(vec![INVALID_EMOTE.into()]);
        o.reply_emotes.denied = Some(vec![DENIED_EMOTE.into()]);
    })
}

/// Insert a single seeded PB so that `!1337` produces a deterministic reply
/// (instead of the empty-state message).
fn seeded_lb_with_alice() -> HashMap<String, PersonalBest> {
    common::seed_leaderboard(&[("alice", 234, civil::date(2026, 4, 17))])
}

/// Sanity check: `!1337` yields a non-empty leaderboard reply mentioning alice.
/// Used after tests that should NOT actually have suspended the command.
async fn assert_lb_works(bot: &mut TestBot) {
    bot.send("alice", "!1337").await;
    let out = bot.expect_say(Duration::from_secs(2)).await;
    assert!(out.contains("alice"), "expected !1337 to reply, got: {out}");
}

/// Dispatch is in order: when `trigger` is suspended, the next reply is the
/// `!v` sent after it.
async fn assert_suspended(bot: &mut TestBot, user: &str, trigger: &str) {
    bot.send(user, trigger).await;
    bot.send(user, "!v").await;
    let next = bot.expect_reply(Duration::from_secs(2)).await;
    assert!(next.contains(&version_line()), "{trigger} answered: {next}");
}

/// The moderator got a success reply, but `!remind` kept answering.
#[tokio::test]
async fn suspending_an_alias_suspends_the_command() {
    let mut bot = builder().spawn().await;
    bot.send_as_mod("mod", "!suspend remindme 1m").await;
    let out = bot.expect_reply(Duration::from_secs(2)).await;
    assert!(out.contains("!remind "), "{out}");
    assert_suspended(&mut bot, "alice", "!remind").await;

    bot.send_as_mod("mod", "!unsuspend remindme").await;
    let out = bot.expect_reply(Duration::from_secs(2)).await;
    assert!(out.ends_with(&msg::unsuspended("remind")), "{out}");
    bot.shutdown().await;
}

#[tokio::test]
async fn broadcaster_can_suspend_lb_then_unsuspend() {
    let mut bot = builder()
        .with_seeded_leaderboard(seeded_lb_with_alice())
        .spawn()
        .await;

    // Broadcaster suspends !1337 for 1m.
    bot.send_as_broadcaster("broadcaster", "!suspend 1337 1m")
        .await;
    let confirm = bot.expect_say(Duration::from_secs(2)).await;
    assert!(
        confirm.ends_with(&msg::suspended("1337", "1m")),
        "{confirm}"
    );

    assert_suspended(&mut bot, "alice", "!1337").await;

    // Broadcaster unsuspends.
    bot.send_as_broadcaster("broadcaster", "!unsuspend 1337")
        .await;
    let unsusp = bot.expect_say(Duration::from_secs(2)).await;
    assert!(unsusp.ends_with(&msg::unsuspended("1337")), "{unsusp}");

    // Now !1337 works again.
    assert_lb_works(&mut bot).await;

    bot.shutdown().await;
}

#[tokio::test]
async fn mod_can_suspend_lb() {
    let mut bot = builder()
        .with_seeded_leaderboard(seeded_lb_with_alice())
        .spawn()
        .await;

    bot.send_as_mod("modguy", "!suspend 1337 1m").await;
    let confirm = bot.expect_say(Duration::from_secs(2)).await;
    assert!(
        confirm.ends_with(&msg::suspended("1337", "1m")),
        "{confirm}"
    );

    bot.shutdown().await;
}

#[tokio::test]
async fn hidden_admin_can_suspend_lb() {
    // irc_line::privmsg sets user-id=67890; add it as a hidden admin.
    let mut bot = builder()
        .with_seeded_leaderboard(seeded_lb_with_alice())
        .with_settings(|o| {
            o.twitch.hidden_admins = Some(vec!["67890".into()]);
        })
        .spawn()
        .await;

    // Plain send() -> no badges, but user-id matches hidden_admins.
    bot.send("sneaky", "!suspend 1337 1m").await;
    let confirm = bot.expect_say(Duration::from_secs(2)).await;
    assert!(
        confirm.ends_with(&msg::suspended("1337", "1m")),
        "{confirm}"
    );

    bot.shutdown().await;
}

#[tokio::test]
async fn non_admin_cannot_suspend() {
    let mut bot = builder()
        .with_seeded_leaderboard(seeded_lb_with_alice())
        .spawn()
        .await;

    bot.send("random_user", "!suspend 1337").await;
    let rejection = bot.expect_reply(Duration::from_secs(2)).await;
    assert_eq!(rejection, format!("{} {DENIED_EMOTE}", msg::ADMIN_DENIED));

    // !1337 must still work since the suspend never took effect.
    assert_lb_works(&mut bot).await;

    bot.shutdown().await;
}

#[tokio::test]
async fn exempt_commands_rejected() {
    let mut bot = builder().spawn().await;

    for exempt in ["suspend", "unsuspend", "p"] {
        bot.send_as_broadcaster("broadcaster", &format!("!suspend {exempt}"))
            .await;
        let reply = bot.expect_reply(Duration::from_secs(2)).await;
        assert_eq!(
            reply,
            format!("{} {DENIED_EMOTE}", msg::EXEMPT),
            "unexpected exempt rejection for '{exempt}'"
        );
    }

    bot.shutdown().await;
}

#[tokio::test]
async fn custom_default_from_config() {
    let mut bot = builder()
        .with_seeded_leaderboard(seeded_lb_with_alice())
        .with_settings(|o| {
            o.suspend.default_duration_secs = Some(90);
        })
        .spawn()
        .await;

    bot.send_as_broadcaster("broadcaster", "!suspend 1337")
        .await;
    let confirm = bot.expect_say(Duration::from_secs(2)).await;
    assert!(
        confirm.ends_with(&msg::suspended("1337", "1m 30s")),
        "{confirm}"
    );

    bot.shutdown().await;
}

#[tokio::test]
async fn bad_duration_format_rejected() {
    let mut bot = builder()
        .with_seeded_leaderboard(seeded_lb_with_alice())
        .spawn()
        .await;

    bot.send_as_broadcaster("broadcaster", "!suspend 1337 wat")
        .await;
    let reply = bot.expect_reply(Duration::from_secs(2)).await;
    assert_eq!(
        reply,
        format!(
            "{} {INVALID_EMOTE}",
            msg::duration_error(&ParseDurationError::UnknownUnit)
        )
    );

    // Suspend did not take effect.
    assert_lb_works(&mut bot).await;

    bot.shutdown().await;
}

#[tokio::test]
async fn suspending_ai_also_blocks_grok_alias() {
    let bot = builder()
        .with_ai()
        .with_settings(|o| {
            o.ai.history.length = Some(0);
        })
        .spawn()
        .await;
    bot.llm.push_tool_message("should not be sent");

    let mut bot = bot;

    // Broadcaster suspends !ai for 1m.
    bot.send_as_broadcaster("broadcaster", "!suspend ai 1m")
        .await;
    let confirm = bot.expect_say(Duration::from_secs(2)).await;
    assert!(confirm.ends_with(&msg::suspended("ai", "1m")), "{confirm}");

    // @grok shares the suspension key; both are Background, so after the
    // in-order `!v` proof, give a late AI reply time to show up.
    bot.send("alice", "@grok hi").await;
    assert_suspended(&mut bot, "alice", "!ai hi").await;
    bot.expect_silent(Duration::from_millis(500)).await;

    bot.shutdown().await;
}

#[tokio::test]
async fn ping_can_be_suspended() {
    let mut bot = builder().spawn().await;

    // Create ping as broadcaster.
    bot.send_as_broadcaster("broadcaster", "!p create hi yo {mentions}")
        .await;
    let _ = bot.expect_say(Duration::from_secs(2)).await;

    // Both users join so !hi can fire (default `pings.public = false`
    // requires the triggering user to be a member) and has someone to
    // mention.
    bot.send_privmsg_as("alice", "100", "!p join hi").await;
    let _ = bot.expect_say(Duration::from_secs(2)).await;
    bot.send_privmsg_as("bob", "200", "!p join hi").await;
    let _ = bot.expect_say(Duration::from_secs(2)).await;

    // alice triggers !hi -> reply mentioning bob (not sender).
    bot.send_privmsg_as("alice", "100", "!hi").await;
    let before = bot.expect_say(Duration::from_secs(2)).await;
    assert!(
        before.contains("@bob"),
        "expected ping trigger to mention bob, got: {before}"
    );

    tokio::time::sleep(RATE_LIMIT_DRAIN_DELAY).await;

    // Suspend the ping by name. Broadcaster-gated admin command.
    bot.send_as_broadcaster("broadcaster", "!suspend hi 1m")
        .await;
    let confirm = bot.expect_say(Duration::from_secs(2)).await;
    assert!(confirm.ends_with(&msg::suspended("hi", "1m")), "{confirm}");

    assert_suspended(&mut bot, "bob", "!hi").await;

    tokio::time::sleep(RATE_LIMIT_DRAIN_DELAY).await;

    // Unsuspend.
    bot.send_as_broadcaster("broadcaster", "!unsuspend hi")
        .await;
    let unsusp = bot.expect_say(Duration::from_secs(2)).await;
    assert!(unsusp.ends_with(&msg::unsuspended("hi")), "{unsusp}");

    // Bob triggers — the pre-suspend trigger came from alice, so the 300s
    // per-ping cooldown still applies. Assert that the bot routes the
    // trigger through the handler (replying with cooldown message) instead
    // of silently dropping it, which proves the ping is no longer
    // suspended.
    tokio::time::sleep(RATE_LIMIT_DRAIN_DELAY).await;
    bot.send_privmsg_as("bob", "200", "!hi").await;
    let after = bot.expect_say(Duration::from_secs(2)).await;
    assert!(
        after.contains(COOLDOWN_PREFIX) || after.contains("@alice"),
        "expected ping trigger to route after unsuspend (cooldown msg or mention), got: {after}"
    );

    bot.shutdown().await;
}
