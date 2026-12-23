//! `!flight`/`!flights` reach the tracker; `!vol` answers from its hub.

use super::common;

use std::sync::Arc;
use std::time::Duration;

use common::TestBotBuilder;
use common::fake_transport::FakeTransport;
use twitch_1337_core as twitch_1337;
use twitch_irc::login::StaticLoginCredentials;

use twitch_1337::aviation::commands::{flights, vol};
use twitch_1337::aviation::tracker::{commands as tracker_cmds, format as tracker_fmt};
use twitch_1337::aviation::volanta::VolantaHub;
use twitch_1337::aviation::volanta::state::{Track, VolantaState};
use twitch_1337::commands::{Command, CommandContext, CommandRegistry, ExecutionClass};
use twitch_1337::settings::{Settings, SettingsHandle};

const WAIT: Duration = Duration::from_secs(5);

type Cmd = dyn Command<FakeTransport, StaticLoginCredentials>;

/// The registry requires the ping catch-all last; this one stays silent.
struct CatchAll;

#[async_trait::async_trait]
impl Command<FakeTransport, StaticLoginCredentials> for CatchAll {
    fn id(&self) -> &'static str {
        "ping_trigger"
    }
    fn name(&self) -> &str {
        "!<ping>"
    }
    fn execution_policy(&self) -> ExecutionClass {
        ExecutionClass::Inline
    }
    fn description(&self) -> &str {
        ""
    }
    fn usage(&self) -> &str {
        ""
    }
    async fn execute(
        &self,
        _: CommandContext<FakeTransport, StaticLoginCredentials>,
    ) -> eyre::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn flight_commands_reach_the_tracker() {
    let mut bot = TestBotBuilder::new().spawn().await;

    bot.send("alice", "!flight").await;
    assert!(bot.expect_reply(WAIT).await.contains(flights::msg::USAGE));

    bot.send("alice", "!flight DLH9").await;
    let out = bot.expect_reply(WAIT).await;
    assert!(out.contains(&tracker_cmds::msg::not_found("DLH9")), "{out}");

    bot.send("alice", "!flights").await;
    let out = bot.expect_reply(WAIT).await;
    assert!(out.contains(tracker_fmt::msg::NO_FLIGHTS), "{out}");

    bot.shutdown().await;
}

/// `!vol` is built on its own settings (enabled, Chris listed) so the bot's
/// Volanta poller stays off and never reaches the real API.
#[tokio::test]
async fn vol_untrack_checks_watchlist_and_owner_or_admin() {
    let dir = tempfile::tempdir().unwrap();
    let mut state = VolantaState::default();
    for (pilot, id) in [("Chris", "u1"), ("Dora", "u2")] {
        state.ids.insert(pilot.to_ascii_lowercase(), id.into());
        state.tracks.insert(
            id.into(),
            Track {
                pilot: pilot.into(),
                requested_by: "bob".into(),
                requested_by_id: None,
                tracked_at: jiff::Timestamp::now(),
                flight: None,
            },
        );
    }
    #[expect(clippy::disallowed_methods, reason = "test fixture seeds the file")]
    std::fs::write(
        dir.path().join(twitch_1337::aviation::volanta::FILENAME),
        ron::to_string(&state).unwrap(),
    )
    .unwrap();

    let mut settings = Settings::compiled_defaults();
    settings.volanta.enabled = true;
    settings.volanta.pilots = vec!["Chris".into(), "Dora".into()];
    settings.cooldowns.vol = 0;
    let command: Arc<Cmd> = Arc::new(vol::VolCommand::new(
        Arc::new(VolantaHub::load(dir.path()).unwrap()),
        SettingsHandle::from_settings(settings),
        Arc::new(twitch_1337::util::clock::SystemClock),
    ));
    let registry = Arc::new(CommandRegistry::from_commands([command, Arc::new(CatchAll)]).unwrap());
    let mut bot = TestBotBuilder::new()
        .with_command_registry(registry)
        .with_settings(|o| {
            o.twitch.hidden_admins = Some(vec!["67890".into()]);
        })
        .spawn()
        .await;

    bot.send("alice", "!vol untrack nobody").await;
    let out = bot.expect_reply(WAIT).await;
    assert!(out.contains(&vol::msg::not_listed("nobody")), "{out}");

    bot.send_privmsg_as("alice", "1001", "!vol untrack chris")
        .await;
    let out = bot.expect_reply(WAIT).await;
    assert!(out.contains(&vol::msg::untrack_denied("bob")), "{out}");

    bot.send_as_mod("carol", "!vol untrack chris").await;
    let out = bot.expect_reply(WAIT).await;
    assert!(out.contains(&vol::msg::untracked("Chris")), "{out}");

    // `send` carries user-id 67890, the hidden admin, and no badges.
    bot.send("sneaky", "!vol untrack dora").await;
    let out = bot.expect_reply(WAIT).await;
    assert!(out.contains(&vol::msg::untracked("Dora")), "{out}");

    bot.shutdown().await;
}
