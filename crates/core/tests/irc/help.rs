//! `!help` (`!commands`, `!hilfe`) against the production registry, so the
//! visibility rules under test are the real ones.
//!
//! Each bot is held to four replies: twitch-irc's rate limiter (about five
//! sends per 150 ms per connection, JOIN included) opens a second connection
//! past that, which `FakeTransport` cannot serve. See
//! `RATE_LIMIT_DRAIN_DELAY` in `suspend.rs`.

use super::common;

use std::time::Duration;

use common::{TestBot, TestBotBuilder};
use twitch_1337_core::commands::help::msg;
use twitch_1337_core::commands::reply_emotes::msg::COOLDOWN_PREFIX;

const TIMEOUT: Duration = Duration::from_secs(2);

async fn ask(bot: &mut TestBot, user: &str, text: &str) -> String {
    bot.send(user, text).await;
    bot.expect_reply(TIMEOUT).await
}

/// Members-only by default (`pings.public = false`).
async fn create_hi_ping(bot: &mut TestBot) {
    bot.send_as_broadcaster("broadcaster", "!p create hi yo {mentions}")
        .await;
    bot.expect_say(TIMEOUT).await;
}

#[tokio::test]
async fn hidden_and_unknown_commands_get_the_same_reply() {
    let mut bot = TestBotBuilder::new()
        .with_settings(|o| o.reply_emotes.invalid = Some(Vec::new()))
        .spawn()
        .await;
    create_hi_ping(&mut bot).await;

    let unknown = ask(&mut bot, "alice", "!help gibtsnicht").await;
    // `!spoiler` without a decision profile is disabled.
    let disabled = ask(&mut bot, "bob", "!help spoiler").await;
    // `hi` exists but pings are members-only.
    let members_only = ask(&mut bot, "carol", "!help hi").await;

    assert_eq!(unknown, msg::UNKNOWN);
    assert_eq!(disabled, msg::UNKNOWN);
    assert_eq!(members_only, msg::UNKNOWN);

    bot.shutdown().await;
}

#[tokio::test]
async fn public_ping_is_found_without_members_or_template() {
    let mut bot = TestBotBuilder::new()
        .with_settings(|o| o.pings.public = Some(true))
        .spawn()
        .await;
    create_hi_ping(&mut bot).await;

    let reply = ask(&mut bot, "alice", "!help hi").await;
    assert!(reply.starts_with("!hi"), "got: {reply}");
    assert!(
        !reply.contains("yo") && !reply.contains("broadcaster"),
        "got: {reply}"
    );

    bot.shutdown().await;
}

/// The catalog carries `!suspend`'s moderator permission; clients and
/// `!help` show it from there.
#[tokio::test]
async fn moderator_commands_are_marked() {
    let mut bot = TestBotBuilder::new().spawn().await;

    let reply = ask(&mut bot, "alice", "!help suspend").await;
    assert!(reply.contains(msg::MOD_MARKER), "got: {reply}");

    bot.shutdown().await;
}

#[tokio::test]
async fn help_has_a_per_user_cooldown_shared_by_its_aliases() {
    let mut bot = TestBotBuilder::new().spawn().await;

    ask(&mut bot, "alice", "!help").await;
    let again = ask(&mut bot, "alice", "!hilfe lb").await;
    assert!(again.starts_with(COOLDOWN_PREFIX), "got: {again}");
    assert_eq!(ask(&mut bot, "bob", "!help").await, msg::USAGE);

    bot.shutdown().await;
}
