//! `!1337 <user>`: whose times it shows and what it says without any.
use super::common;
use twitch_1337_core as twitch_1337;

use std::time::Duration;

use common::TestBotBuilder;
use jiff::civil;
use twitch_1337::commands::leaderboard::msg;

const WAIT: Duration = Duration::from_secs(2);
const DATE: &str = "17.04.2026";

/// alice has both times, bob only a best and carol only a worst one.
fn seeded() -> TestBotBuilder {
    let date = civil::date(2026, 4, 17);
    TestBotBuilder::new()
        .with_seeded_leaderboard(common::seed_leaderboard(&[
            ("alice", 234, date),
            ("bob", 567, date),
        ]))
        .with_seeded_hall_of_shame(common::seed_hall_of_shame(&[
            ("alice", 58_791, date),
            ("carol", 55_000, date),
        ]))
}

fn alices_times(login: &str) -> String {
    let times = format!("{}, {}", msg::best(234, DATE), msg::worst("1.2s", DATE));
    msg::times(login, times)
}

#[tokio::test]
async fn shows_the_named_users_times() {
    let ids = ["alice", "bob", "carol"].map(|login| (login, common::user_id(login)));
    let users: Vec<_> = ids.iter().map(|(l, id)| (*l, id.as_str())).collect();
    let mut bot = seeded().with_users(&users).spawn().await;

    for (args, expected) in [
        ("@ALICE", alices_times("alice")),
        ("bob", msg::times("bob", msg::best(567, DATE))),
        ("carol", msg::times("carol", msg::worst("5s", DATE))),
        ("nobody", msg::no_times("nobody")),
    ] {
        bot.send("dave", &format!("!1337 {args}")).await;
        let out = bot.expect_reply(WAIT).await;
        assert_eq!(out, expected, "{args}");
    }

    bot.shutdown().await;
}

/// Chatterino appends an invisible word when a message is sent twice.
#[tokio::test]
async fn an_invisible_argument_still_shows_the_top_places() {
    let mut bot = seeded().spawn().await;

    bot.send("dave", "!1337 \u{E0000}").await;
    let out = bot.expect_reply(WAIT).await;
    assert!(out.starts_with(&msg::first("alice", 234, DATE)), "{out}");

    bot.shutdown().await;
}

#[tokio::test]
async fn times_follow_the_user_id_across_a_rename() {
    // alice renamed to alice_new; a new user took the login alice.
    let alice_id = common::user_id("alice");
    let mut bot = seeded()
        .with_users(&[("alice_new", &alice_id), ("alice", "id-newcomer")])
        .spawn()
        .await;

    for (sender, id, target, expected) in [
        (
            "alice_new",
            alice_id.as_str(),
            "alice_new",
            alices_times("alice_new"),
        ),
        ("dave", "id-dave", "alice_new", alices_times("alice_new")),
        ("dave", "id-dave", "alice", msg::no_times("alice")),
    ] {
        bot.send_privmsg_as(sender, id, &format!("!1337 {target}"))
            .await;
        let out = bot.expect_reply(WAIT).await;
        assert_eq!(out, expected, "{sender} asked for {target}");
    }

    bot.shutdown().await;
}
