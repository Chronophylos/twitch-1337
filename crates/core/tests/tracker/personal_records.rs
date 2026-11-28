//! `!pb` and `!pw` share lookup semantics (self vs. other, `@`/case
//! normalisation, empty state); each test runs both commands against one bot.
use super::common;
use twitch_1337_core as twitch_1337;

use std::collections::HashMap;
use std::time::Duration;

use common::TestBotBuilder;
use common::test_bot::TestBot;
use jiff::civil;
use twitch_1337::commands::{pb, pw};
use twitch_1337::{PersonalBest, PersonalWorst};

const DATE: &str = "17.04.2026";

/// Expected wording per command for the seeded alice record.
struct Expect {
    cmd: &'static str,
    own: String,
    other_alice: String,
    none_self: &'static str,
    none_bob: String,
}

fn commands() -> [Expect; 2] {
    [
        Expect {
            cmd: "!pb",
            own: pb::msg::own(234, DATE),
            other_alice: pb::msg::other("alice", 234, DATE),
            none_self: pb::msg::NONE_SELF,
            none_bob: pb::msg::none_other("bob"),
        },
        Expect {
            cmd: "!pw",
            own: pw::msg::own("1.2s", DATE),
            other_alice: pw::msg::other("alice", "1.2s", DATE),
            none_self: pw::msg::NONE_SELF,
            none_bob: pw::msg::none_other("bob"),
        },
    ]
}

async fn seeded_alice_bot() -> TestBot {
    let date = civil::date(2026, 4, 17);
    let pbs = HashMap::from([("alice".to_owned(), PersonalBest { ms: 234, date })]);
    let pws = HashMap::from([("alice".to_owned(), PersonalWorst { ms: 58_791, date })]);
    TestBotBuilder::new()
        .with_seeded_leaderboard(pbs)
        .with_seeded_hall_of_shame(pws)
        .spawn()
        .await
}

#[tokio::test]
async fn returns_callers_own_record() {
    let mut bot = seeded_alice_bot().await;

    for e in commands() {
        bot.send("alice", e.cmd).await;
        let out = bot.expect_say(Duration::from_secs(2)).await;
        assert!(out.contains(&e.own), "{}: got: {out}", e.cmd);
    }

    bot.shutdown().await;
}

#[tokio::test]
async fn returns_other_users_record() {
    let mut bot = seeded_alice_bot().await;

    for e in commands() {
        bot.send("bob", &format!("{} alice", e.cmd)).await;
        let out = bot.expect_say(Duration::from_secs(2)).await;
        assert!(out.contains(&e.other_alice), "{}: got: {out}", e.cmd);
    }

    bot.shutdown().await;
}

#[tokio::test]
async fn handles_at_prefix_and_case() {
    let mut bot = seeded_alice_bot().await;

    for e in commands() {
        bot.send("bob", &format!("{} @ALICE", e.cmd)).await;
        let out = bot.expect_say(Duration::from_secs(2)).await;
        assert!(out.contains(&e.other_alice), "{}: got: {out}", e.cmd);
    }

    bot.shutdown().await;
}

#[tokio::test]
async fn empty_state_distinguishes_self_and_other() {
    let mut bot = TestBotBuilder::new().spawn().await;

    for e in commands() {
        bot.send("alice", e.cmd).await;
        let out = bot.expect_say(Duration::from_secs(2)).await;
        assert!(
            out.contains(e.none_self),
            "{}: expected empty self message, got: {out}",
            e.cmd
        );

        bot.send("alice", &format!("{} bob", e.cmd)).await;
        let out = bot.expect_say(Duration::from_secs(2)).await;
        assert!(
            out.contains(&e.none_bob),
            "{}: expected empty other message, got: {out}",
            e.cmd
        );
    }

    bot.shutdown().await;
}
