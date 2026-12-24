use super::common;

use std::time::Duration;

use common::TestBotBuilder;
use common::irc_line::privmsg_with;
use jiff::{SignedDuration, Timestamp, civil};
use twitch_1337_core::commands::leaderboard;
use twitch_1337_core::twitch::handlers::tracker_1337::{RaceDay, msg};
use twitch_1337_core::{load_hall_of_shame, load_leaderboard, load_leaderboard_seasons};

use crate::common::test_bot::TestBot;

/// ms timestamp for 2026-04-18 13:37:00 Berlin (UTC+2 in April).
/// 2026-04-18 13:37:00 Berlin = 2026-04-18 11:37:00 UTC
const TMI_TS_13_37_BERLIN: i64 = 1_776_512_220_000;

fn berlin(y: i16, mo: i8, d: i8, h: i8, mi: i8, s: i8) -> Timestamp {
    civil::date(y, mo, d)
        .at(h, mi, s, 0)
        .in_tz("Europe/Berlin")
        .unwrap()
        .timestamp()
}

/// A PRIVMSG from `user` (user id [`common::user_id`]) stamped `tmi_ts_ms`.
fn privmsg_at(channel: &str, user: &str, text: &str, tmi_ts_ms: i64) -> String {
    privmsg_with(
        channel,
        user,
        text,
        &[
            ("tmi-sent-ts", &tmi_ts_ms.to_string()),
            ("user-id", &common::user_id(user)),
        ],
    )
}

async fn yield_a_bit() {
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    tokio::time::sleep(Duration::from_millis(30)).await;
}

/// Advance the clock through the 13:35→13:36:30 window, consume the reminder,
/// and return the bot ready for message injection in the 13:36:30–13:38 window.
async fn advance_to_1337_window(bot: &mut TestBot) {
    // 13:35 → 13:36: handler wakes from wait_until_schedule and spawns monitor.
    bot.clock.advance(SignedDuration::from_secs(60));
    yield_a_bit().await;

    // 13:36 → 13:36:30: handler wakes from sleep_until_hms(13:36:30) and says reminder.
    bot.clock.advance(SignedDuration::from_secs(30));
    yield_a_bit().await;

    let reminder = bot.expect_say(Duration::from_secs(2)).await;
    assert!(
        reminder.contains(msg::REMINDER),
        "expected PausersHype reminder, got: {reminder}"
    );
}

#[tokio::test]
async fn tracker_1337_posts_reminder_and_stats() {
    let mut bot = TestBotBuilder::new()
        .at(berlin(2026, 4, 18, 13, 35, 0))
        .spawn()
        .await;

    advance_to_1337_window(&mut bot).await;

    // Inject with tmi-sent-ts=13:37 Berlin so the monitor's hour/minute guard passes.
    let msg_alice = privmsg_at(&bot.channel, "alice", "1337", TMI_TS_13_37_BERLIN);
    let msg_charlie = privmsg_at(&bot.channel, "charlie", "DANKIES", TMI_TS_13_37_BERLIN);
    bot.transport
        .inject
        .send(msg_alice)
        .await
        .expect("inject alice");
    bot.transport
        .inject
        .send(msg_charlie)
        .await
        .expect("inject charlie");
    yield_a_bit().await;

    // 13:36:30 → 13:38:01: grace window ends, handler aborts monitor, posts stats.
    bot.clock.advance(SignedDuration::from_secs(91));
    yield_a_bit().await;

    let stats = bot.expect_say(Duration::from_secs(3)).await;
    // Two users counted (DANKIES counts too).
    // twitch-irc say() prepends ". " to prevent slash-command execution.
    assert!(
        stats.trim_start_matches(". ").starts_with('2'),
        "expected 2-user stats, got: {stats:?}"
    );

    bot.shutdown().await;
}

#[tokio::test]
async fn tracker_1337_first_sub_second_time_is_announced_and_persisted() {
    let mut bot = TestBotBuilder::new()
        .at(berlin(2026, 4, 18, 13, 35, 0))
        .spawn()
        .await;

    advance_to_1337_window(&mut bot).await;

    // Inject "1337" with tmi-sent-ts at 13:37:00.234 Berlin. The monitor
    // computes ms_since_minute = seconds*1000 + subsec_millis; alice should
    // be recorded as 234ms and persisted to leaderboard.ron. bob at exactly
    // one second is not sub-second and stays off the leaderboard.
    for (user, ms) in [("alice", 234), ("bob", 1_000)] {
        let msg = privmsg_at(&bot.channel, user, "1337", TMI_TS_13_37_BERLIN + ms);
        bot.transport.inject.send(msg).await.expect("inject");
    }
    yield_a_bit().await;

    // Advance past the 13:38:01 grace end so the handler computes stats + persists leaderboard.
    bot.clock.advance(SignedDuration::from_secs(91));
    yield_a_bit().await;

    // Empty leaderboard: any sub-second time is the new all-time record.
    let stats = bot.expect_say(Duration::from_secs(3)).await;
    assert!(
        stats.contains(msg::NEW_RECORD) && !stats.contains(msg::NEW_PB),
        "expected overall-record announce, got: {stats}"
    );

    // leaderboard.ron written under DATA_DIR.
    let lb_path = bot.data_dir.path().join("leaderboard.ron");
    let contents = tokio::fs::read_to_string(&lb_path)
        .await
        .expect("read leaderboard.ron");
    assert!(
        contents.contains("alice"),
        "leaderboard missing alice: {contents}"
    );
    assert!(
        contents.contains("ms:234") || contents.contains("ms: 234"),
        "leaderboard missing sub-second time 234: {contents}"
    );
    assert!(
        !contents.contains("bob"),
        "1000ms is not sub-second: {contents}"
    );

    bot.shutdown().await;
}

/// `!1337` contains the race keyword, but asking for the board is not playing.
#[tokio::test]
async fn tracker_1337_ignores_the_1337_command() {
    let mut bot = TestBotBuilder::new()
        .at(berlin(2026, 4, 18, 13, 35, 0))
        .spawn()
        .await;

    advance_to_1337_window(&mut bot).await;
    for (user, text) in [
        ("alice", "!1337"),
        ("bob", "!1337 alice1337"),
        ("carol", "@bob !1337"),
        ("dave", "!!1337!!"),
    ] {
        let line = privmsg_at(&bot.channel, user, text, TMI_TS_13_37_BERLIN + 234);
        bot.transport.inject.send(line).await.expect("inject");
    }
    // The command still answers; carol's line is chat, not a reply.
    for answer in [
        leaderboard::msg::EMPTY.to_owned(),
        leaderboard::msg::no_times("alice1337"),
    ] {
        common::wait_for_say(&mut bot, &answer, Duration::from_secs(2)).await;
    }
    yield_a_bit().await;
    bot.clock.advance(SignedDuration::from_secs(91));
    common::wait_for_say(&mut bot, "dave", Duration::from_secs(3)).await;

    let bests = load_leaderboard(bot.data_dir.path()).unwrap();
    let logins: Vec<_> = bests.values().map(|pb| pb.login.as_str()).collect();
    assert_eq!(logins, ["dave"]);

    bot.shutdown().await;
}

/// Every finished window is stored with all its times, also those that set no
/// record and days nobody played.
#[tokio::test]
async fn tracker_1337_stores_every_window_in_the_race_history() {
    let mut bot = TestBotBuilder::new()
        .at(berlin(2026, 4, 18, 13, 35, 0))
        .spawn()
        .await;

    advance_to_1337_window(&mut bot).await;
    for (user, ms) in [("carol", 55_000), ("bob", 30_000), ("alice", 234)] {
        let line = privmsg_at(&bot.channel, user, "1337", TMI_TS_13_37_BERLIN + ms);
        bot.transport.inject.send(line).await.expect("inject");
    }
    yield_a_bit().await;
    bot.clock.advance(SignedDuration::from_secs(91));
    bot.expect_say(Duration::from_secs(3)).await;
    yield_a_bit().await;

    // The next day, nobody plays.
    bot.clock.set(berlin(2026, 4, 19, 13, 35, 0));
    advance_to_1337_window(&mut bot).await;
    bot.clock.advance(SignedDuration::from_secs(91));
    bot.expect_say(Duration::from_secs(3)).await;

    let contents = tokio::fs::read_to_string(bot.data_dir.path().join("race_history.ron"))
        .await
        .expect("read race_history.ron");
    let history: Vec<RaceDay> = ron::from_str(&contents).expect("parse race_history.ron");
    let days: Vec<_> = history
        .iter()
        .map(|day| {
            let times: Vec<_> = day
                .participants
                .iter()
                .map(|p| (p.user_id.clone(), p.login.as_str(), p.ms))
                .collect();
            (day.date, times)
        })
        .collect();
    assert_eq!(
        days,
        [
            (
                civil::date(2026, 4, 18),
                vec![
                    (common::user_id("alice"), "alice", 234),
                    (common::user_id("bob"), "bob", 30_000),
                    (common::user_id("carol"), "carol", 55_000),
                ]
            ),
            (civil::date(2026, 4, 19), vec![]),
        ]
    );

    bot.shutdown().await;
}

/// The day's times exist only in memory until they are saved, and the next
/// window is tomorrow: a stop in between must not lose them.
#[tokio::test]
async fn tracker_1337_saves_records_when_stopped_after_counting() {
    let mut bot = TestBotBuilder::new()
        .at(berlin(2026, 4, 18, 13, 35, 0))
        .spawn()
        .await;
    advance_to_1337_window(&mut bot).await;
    let line = privmsg_at(&bot.channel, "alice", "1337", TMI_TS_13_37_BERLIN + 234);
    bot.transport.inject.send(line).await.expect("inject");
    yield_a_bit().await;

    // Holds the handler between counting and saving.
    let leaderboard = bot.leaderboard.clone();
    let held = leaderboard.write().await;
    bot.clock.advance(SignedDuration::from_secs(91));
    yield_a_bit().await;
    bot.request_stop();
    yield_a_bit().await;
    drop(held);

    let path = bot.data_dir.path().join("leaderboard.ron");
    tokio::time::timeout(Duration::from_secs(5), async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("today's record was not saved");

    bot.shutdown().await;
}

#[tokio::test]
async fn tracker_1337_announces_personal_best_when_record_is_held_by_another() {
    use common::seed_leaderboard;

    let date = civil::date(2026, 1, 1);
    // bob holds the all-time record; alice has a slower standing best.
    let seeded = seed_leaderboard(&[("bob", 100, date), ("alice", 400, date)]);

    let mut bot = TestBotBuilder::new()
        .at(berlin(2026, 4, 18, 13, 35, 0))
        .with_seeded_leaderboard(seeded)
        .spawn()
        .await;

    advance_to_1337_window(&mut bot).await;

    // alice improves her own best (400 → 250) but does not beat bob's 100ms record.
    let msg_alice = privmsg_at(&bot.channel, "alice", "1337", TMI_TS_13_37_BERLIN + 250);
    bot.transport
        .inject
        .send(msg_alice)
        .await
        .expect("inject alice");
    yield_a_bit().await;

    bot.clock.advance(SignedDuration::from_secs(91));
    yield_a_bit().await;

    let stats = bot.expect_say(Duration::from_secs(3)).await;
    assert!(
        stats.contains(msg::NEW_PB),
        "expected personal-best announce, got: {stats}"
    );
    assert!(
        !stats.contains(msg::NEW_RECORD),
        "beating only one's own best must not announce a record, got: {stats}"
    );

    bot.shutdown().await;
}

#[tokio::test]
async fn tracker_1337_persists_qualifying_personal_worst() {
    let mut bot = TestBotBuilder::new()
        .at(berlin(2026, 4, 18, 13, 35, 0))
        .spawn()
        .await;

    advance_to_1337_window(&mut bot).await;

    let ts_alice_49999ms = TMI_TS_13_37_BERLIN + 49_999;
    let ts_charlie_58700ms = TMI_TS_13_37_BERLIN + 58_700;
    let msg_alice = privmsg_at(&bot.channel, "alice", "1337", ts_alice_49999ms);
    let msg_charlie = privmsg_at(&bot.channel, "charlie", "DANKIES", ts_charlie_58700ms);
    bot.transport
        .inject
        .send(msg_alice)
        .await
        .expect("inject alice");
    bot.transport
        .inject
        .send(msg_charlie)
        .await
        .expect("inject charlie");
    yield_a_bit().await;

    bot.clock.advance(SignedDuration::from_secs(91));
    yield_a_bit().await;

    let stats = bot.expect_say(Duration::from_secs(3)).await;
    assert!(
        stats.contains(&msg::slowest("charlie", "1.3s")),
        "expected slowest remaining as tenths of seconds, got: {stats}"
    );

    let shame_path = bot.data_dir.path().join("hall_of_shame.ron");
    let contents = tokio::fs::read_to_string(&shame_path)
        .await
        .expect("read hall_of_shame.ron");
    assert!(
        contents.contains("charlie"),
        "hall of shame missing charlie: {contents}"
    );
    assert!(
        contents.contains("ms:58700") || contents.contains("ms: 58700"),
        "hall of shame missing elapsed 58700: {contents}"
    );
    assert!(
        !contents.contains("alice"),
        "alice below 50s threshold must not be persisted: {contents}"
    );

    bot.shutdown().await;
}

#[tokio::test]
async fn tracker_1337_zero_ms_ends_the_season_for_both_boards() {
    let date = civil::date(2026, 1, 1);
    let mut bot = TestBotBuilder::new()
        .at(berlin(2026, 4, 18, 13, 35, 0))
        .with_seeded_leaderboard(common::seed_leaderboard(&[("bob", 100, date)]))
        .with_seeded_hall_of_shame(common::seed_hall_of_shame(&[("dave", 55_000, date)]))
        .spawn()
        .await;

    advance_to_1337_window(&mut bot).await;
    for (user, ms) in [("alice", 0), ("charlie", 58_700)] {
        let line = privmsg_at(&bot.channel, user, "1337", TMI_TS_13_37_BERLIN + ms);
        bot.transport.inject.send(line).await.expect("inject");
    }
    yield_a_bit().await;
    bot.clock.advance(SignedDuration::from_secs(91));
    yield_a_bit().await;

    let stats = bot.expect_say(Duration::from_secs(3)).await;
    assert!(
        stats.contains(&msg::season_ended("alice", 1)),
        "season end not announced: {stats}"
    );

    // The archive holds the old entries and today's.
    let seasons = load_leaderboard_seasons(bot.data_dir.path()).unwrap();
    assert_eq!(seasons.len(), 1);
    assert_eq!(seasons[0].number, 1);
    assert_eq!(seasons[0].ended, civil::date(2026, 4, 18));
    let bests = &seasons[0].leaderboard;
    assert_eq!(bests.len(), 2);
    assert_eq!(bests[&common::user_id("alice")].ms, 0);
    assert_eq!(bests[&common::user_id("bob")].ms, 100);
    let worsts = &seasons[0].hall_of_shame;
    assert_eq!(worsts.len(), 2);
    assert_eq!(worsts[&common::user_id("charlie")].ms, 58_700);
    assert_eq!(worsts[&common::user_id("dave")].ms, 55_000);

    // Both boards start over, on disk and for the commands.
    assert!(load_leaderboard(bot.data_dir.path()).unwrap().is_empty());
    assert!(load_hall_of_shame(bot.data_dir.path()).unwrap().is_empty());
    bot.send("alice", "!1337").await;
    common::wait_for_say(&mut bot, leaderboard::msg::EMPTY, Duration::from_secs(2)).await;
    for user in ["alice", "charlie"] {
        bot.send_privmsg_as(user, &common::user_id(user), &format!("!1337 {user}"))
            .await;
        let empty = leaderboard::msg::no_times(user);
        common::wait_for_say(&mut bot, &empty, Duration::from_secs(2)).await;
    }

    bot.shutdown().await;
}

/// The board that already held 0 ms when seasons were introduced.
#[tokio::test]
async fn tracker_1337_board_with_zero_ms_becomes_season_1_silently_at_startup() {
    let date = civil::date(2026, 1, 1);
    let mut bot = TestBotBuilder::new()
        .at(berlin(2026, 4, 18, 10, 0, 0))
        .with_seeded_leaderboard(common::seed_leaderboard(&[
            ("alice", 0, date),
            ("bob", 100, date),
        ]))
        .with_seeded_hall_of_shame(common::seed_hall_of_shame(&[("dave", 55_000, date)]))
        .spawn()
        .await;

    tokio::time::timeout(common::GENEROUS_WAIT, async {
        while !bot.leaderboard.read().await.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the board was not frozen at startup");

    let seasons = load_leaderboard_seasons(bot.data_dir.path()).unwrap();
    assert_eq!(seasons.len(), 1);
    assert_eq!(seasons[0].number, 1);
    assert_eq!(seasons[0].leaderboard.len(), 2);
    assert_eq!(seasons[0].hall_of_shame.len(), 1);
    assert!(load_leaderboard(bot.data_dir.path()).unwrap().is_empty());
    assert!(load_hall_of_shame(bot.data_dir.path()).unwrap().is_empty());
    bot.expect_silent(Duration::from_millis(200)).await;

    bot.shutdown().await;
}

#[tokio::test]
async fn tracker_1337_slower_run_updates_personal_worst() {
    use common::seed_hall_of_shame;

    let date_d1 = civil::date(2026, 1, 1);
    let seeded = seed_hall_of_shame(&[("alice", 55_000, date_d1)]);

    let mut bot = TestBotBuilder::new()
        .at(berlin(2026, 4, 18, 13, 35, 0))
        .with_seeded_hall_of_shame(seeded)
        .spawn()
        .await;

    advance_to_1337_window(&mut bot).await;

    let msg_alice = privmsg_at(&bot.channel, "alice", "1337", TMI_TS_13_37_BERLIN + 56_000);
    bot.transport
        .inject
        .send(msg_alice)
        .await
        .expect("inject alice");
    yield_a_bit().await;

    bot.clock.advance(SignedDuration::from_secs(91));
    yield_a_bit().await;

    let _stats = bot.expect_say(Duration::from_secs(3)).await;

    let shame_path = bot.data_dir.path().join("hall_of_shame.ron");
    let contents = tokio::fs::read_to_string(&shame_path)
        .await
        .expect("read hall_of_shame.ron");
    assert!(
        contents.contains("ms:56000") || contents.contains("ms: 56000"),
        "alice slower run should update to 56000: {contents}"
    );
    assert!(
        contents.contains("2026-04-18"),
        "updated entry should carry today's date: {contents}"
    );

    bot.shutdown().await;
}

#[tokio::test]
async fn tracker_1337_does_not_post_slowest_before_final_ten_seconds() {
    let mut bot = TestBotBuilder::new()
        .at(berlin(2026, 4, 18, 13, 35, 0))
        .spawn()
        .await;

    advance_to_1337_window(&mut bot).await;

    let ts_alice_1200ms = TMI_TS_13_37_BERLIN + 1_200;
    let ts_charlie_49999ms = TMI_TS_13_37_BERLIN + 49_999;
    let msg_alice = privmsg_at(&bot.channel, "alice", "1337", ts_alice_1200ms);
    let msg_charlie = privmsg_at(&bot.channel, "charlie", "DANKIES", ts_charlie_49999ms);
    bot.transport
        .inject
        .send(msg_alice)
        .await
        .expect("inject alice");
    bot.transport
        .inject
        .send(msg_charlie)
        .await
        .expect("inject charlie");
    yield_a_bit().await;

    bot.clock.advance(SignedDuration::from_secs(91));
    yield_a_bit().await;

    let stats = bot.expect_say(Duration::from_secs(3)).await;
    assert!(
        !stats.contains("charlie"),
        "did not expect slowest before final ten seconds, got: {stats}"
    );

    bot.shutdown().await;
}

#[tokio::test]
async fn tracker_1337_zero_users_posts_erm_or_fuh() {
    let mut bot = TestBotBuilder::new()
        .at(berlin(2026, 4, 18, 13, 35, 0))
        .spawn()
        .await;

    advance_to_1337_window(&mut bot).await;

    // 13:36:30 → 13:38:01 with no messages injected.
    bot.clock.advance(SignedDuration::from_secs(91));
    yield_a_bit().await;

    let stats = bot.expect_say(Duration::from_secs(3)).await;
    // twitch-irc say() prepends ". " to prevent slash-command execution.
    let stats_body = stats.trim_start_matches(". ").trim();
    assert!(
        stats_body == "Erm" || stats_body == "fuh",
        "expected zero-user stats (Erm/fuh), got: {stats:?}"
    );

    bot.shutdown().await;
}

/// Regression: latency compensation must not close the scoring window early.
///
/// With expected_latency=200 the compensated wake is 13:37:59.800. A message
/// stamped at 13:37:59.900 (still inside :37) that arrives after that wake
/// must still count — otherwise hall-of-shame finishes get dropped.
#[tokio::test]
async fn tracker_1337_counts_message_after_compensated_wake_before_true_138() {
    let mut bot = TestBotBuilder::new()
        .at(berlin(2026, 4, 18, 13, 35, 0))
        .with_settings(|o| {
            o.twitch.expected_latency = Some(200);
        })
        .spawn()
        .await;

    advance_to_1337_window(&mut bot).await;

    // 13:36:30 → 13:37:59.800 (past compensated 13:38−200ms, before true :00).
    bot.clock.advance(SignedDuration::from_millis(89_800));
    yield_a_bit().await;

    let msg_late = privmsg_at(
        &bot.channel,
        "chronophylos",
        "1337 DANKIES",
        TMI_TS_13_37_BERLIN + 59_900,
    );
    bot.transport
        .inject
        .send(msg_late)
        .await
        .expect("inject late window message");
    yield_a_bit().await;

    // Reach true 13:38:00 + 1s grace — monitor closes, stats post.
    bot.clock.advance(SignedDuration::from_millis(1_200));
    yield_a_bit().await;

    let stats = bot.expect_say(Duration::from_secs(3)).await;
    assert!(
        stats.contains(&msg::slowest("chronophylos", "100ms")),
        "late-window chatter must be counted despite latency compensation, got: {stats}"
    );

    bot.shutdown().await;
}

/// Regression: a message stamped inside :37 but delivered after the 13:38:00
/// wall must still be scored.
///
/// Real-world shape (2026-09-08, prod channel): a viewer's
/// message carried `tmi-sent-ts=13:37:59.952` but arrived on the wire at
/// 13:38:00.156 (rm-received-ts). The old handler aborted the monitor exactly
/// at 13:38:00.000, so the qualifying message was never read. With the grace
/// window the monitor keeps collecting; the server_timestamp minute guard
/// rejects anything stamped outside :37.
#[tokio::test]
async fn tracker_1337_scores_message_delivered_after_1338_wall() {
    let mut bot = TestBotBuilder::new()
        .at(berlin(2026, 4, 18, 13, 35, 0))
        .spawn()
        .await;

    advance_to_1337_window(&mut bot).await;

    // Past the 13:38:00 wall — under the old logic the monitor is already
    // dead here.
    bot.clock.advance(SignedDuration::from_millis(90_100));
    yield_a_bit().await;

    let msg_late = privmsg_at(
        &bot.channel,
        "magie",
        "1337 DANKIES",
        TMI_TS_13_37_BERLIN + 59_952,
    );
    bot.transport
        .inject
        .send(msg_late)
        .await
        .expect("inject post-wall message stamped inside :37");
    yield_a_bit().await;

    // Past the 13:38:01 grace end — monitor aborts, stats post.
    bot.clock.advance(SignedDuration::from_millis(900));
    yield_a_bit().await;

    let stats = bot.expect_say(Duration::from_secs(3)).await;
    assert!(
        stats.contains(&msg::slowest("magie", "48ms")),
        "post-wall message stamped inside :37 must be scored, got: {stats}"
    );

    bot.shutdown().await;
}
