#![allow(
    dead_code,
    unused_imports,
    reason = "shared by several test binaries; each uses a different subset"
)]

pub mod fake_adsb_provider;
pub mod fake_clock;
pub mod fake_llm;
pub mod fake_transport;
pub mod irc_line;
pub mod test_bot;

pub use test_bot::{EmoteMeaningSeed, TestBot, TestBotBuilder};

/// Generous failure deadline for the "poll until a condition holds" and
/// "wait for output" waits scattered across the integration tests. These loops
/// return the instant the condition is met, so a large budget costs nothing on
/// the happy path — it only governs how long to wait before declaring failure.
/// Sized to absorb a heavily loaded CI runner (coverage instrumentation +
/// nextest parallelism) without spurious red; the waits measure liveness, not
/// correctness, so the tolerance is correctness-irrelevant.
// ponytail: one knob for every test wait deadline, not a per-call-site number.
pub const GENEROUS_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// The user id the 1337 fixtures give `login`: records are keyed by id.
pub fn user_id(login: &str) -> String {
    format!("id-{login}")
}

/// Build a leaderboard fixture from `(login, ms, date)` tuples, keyed by
/// [`user_id`], for
/// [`TestBotBuilder::with_seeded_leaderboard`]. Replaces the per-file
/// hand-rolled `HashMap<String, PersonalBest>` seeds.
pub fn seed_leaderboard(
    entries: &[(&str, u64, jiff::civil::Date)],
) -> std::collections::HashMap<String, twitch_1337_core::PersonalBest> {
    entries
        .iter()
        .map(|(user, ms, date)| {
            (
                user_id(user),
                twitch_1337_core::PersonalBest {
                    ms: *ms,
                    date: *date,
                    login: (*user).to_string(),
                },
            )
        })
        .collect()
}

/// Build a hall-of-shame fixture from `(user, ms, date)` tuples for
/// [`TestBotBuilder::with_seeded_hall_of_shame`].
pub fn seed_hall_of_shame(
    entries: &[(&str, u64, jiff::civil::Date)],
) -> std::collections::HashMap<String, twitch_1337_core::PersonalWorst> {
    entries
        .iter()
        .map(|(user, ms, date)| {
            (
                user_id(user),
                twitch_1337_core::PersonalWorst {
                    ms: *ms,
                    date: *date,
                    login: (*user).to_string(),
                },
            )
        })
        .collect()
}

/// Assert that the next PRIVMSG from the bot contains `text`. Returns the full
/// line so callers can do further assertions.
pub async fn wait_for_say(bot: &mut TestBot, text: &str, timeout: std::time::Duration) -> String {
    let line = bot.expect_say(timeout).await;
    assert!(
        line.contains(text),
        "expected substring {text:?} in {line:?}"
    );
    line
}
