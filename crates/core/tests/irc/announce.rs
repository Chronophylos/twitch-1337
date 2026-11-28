use super::common;

use std::time::Duration;

use common::TestBotBuilder;
use twitch_1337_core::twitch::announce;

const TIMEOUT: Duration = Duration::from_secs(2);

#[tokio::test]
async fn startup_announce_posts_to_admin_channel() {
    let mut bot = TestBotBuilder::new()
        .with_settings(|o| o.twitch.admin_channel = Some(Some("adminchan".into())))
        .spawn()
        .await;

    let (channel, body) = bot.expect_say_full(TIMEOUT).await;
    assert_eq!(
        channel, "adminchan",
        "startup announce went to wrong channel"
    );
    // TwitchIRCClient::say() prepends ". " to defeat command injection.
    let stripped = body.trim_prefix(". ");
    assert_eq!(
        stripped,
        announce::msg::startup(announce::version_line()),
        "unexpected startup body: {body}"
    );

    bot.shutdown().await;
}
