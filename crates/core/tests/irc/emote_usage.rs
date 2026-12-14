use super::common;

use common::TestBotBuilder;
use std::time::Duration;

#[tokio::test]
async fn records_one_row_per_matching_token() {
    let bot = TestBotBuilder::new()
        .with_emote_catalog(&[("e1", "Kappa")])
        .spawn()
        .await;
    bot.send_privmsg_as("alice", "1001", "hello Kappa world")
        .await;
    bot.wait_usage_events(1, Duration::from_secs(3))
        .await
        .expect("usage row");
    assert_eq!(bot.usage_flagged_count().unwrap(), 0);
    bot.shutdown().await;
}

#[tokio::test]
async fn flags_clanker_and_deny_list() {
    let bot = TestBotBuilder::new()
        .with_emote_catalog(&[("e1", "Kappa")])
        .with_settings(|s| {
            s.twitch.emote_usage_deny_list = Some(vec!["8".into()]);
        })
        .spawn()
        .await;
    bot.send_privmsg_as("supibot", "9", "Kappa").await;
    // The deny list holds the user id, so a rename keeps the flag.
    bot.send_privmsg_as("renamedbot", "8", "Kappa").await;
    bot.wait_usage_events(2, Duration::from_secs(3))
        .await
        .expect("flagged rows");
    assert_eq!(bot.usage_flagged_count().unwrap(), 2);
    bot.shutdown().await;
}

#[tokio::test]
async fn ignores_non_main_channel() {
    let bot = TestBotBuilder::new()
        .with_emote_catalog(&[("e1", "Kappa")])
        .spawn()
        .await;
    // A clanker's row would be flagged; the later main-channel row proves the
    // in-order writer already handled the other-channel message.
    bot.send_privmsg_to("otherchan", "supibot", "Kappa").await;
    bot.send_privmsg_as("alice", "1001", "Kappa").await;
    bot.wait_usage_events(1, Duration::from_secs(3))
        .await
        .expect("main-channel row");
    assert_eq!(bot.usage_flagged_count().unwrap(), 0);
    bot.shutdown().await;
}
