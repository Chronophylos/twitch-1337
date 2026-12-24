use super::common;

use std::time::Duration;

use common::{TestBot, TestBotBuilder};
use twitch_1337_core::ai::chat_history::ChatHistoryEntry;
use twitch_1337_core::twitch::mouth::Agent;

/// Poll the primary chat history until it holds at least `min` entries.
async fn wait_history_len(bot: &TestBot, min: usize) -> Vec<ChatHistoryEntry> {
    let deadline = tokio::time::Instant::now() + common::GENEROUS_WAIT;
    loop {
        let entries = bot.primary_history_snapshot().await;
        if entries.len() >= min {
            return entries;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "chat history never reached {min} entries (got {})",
            entries.len()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// No configured mouth: each trigger falls through to the utility IRC reply,
/// and the chat-history entry still carries the logical agent + persona
/// name, so memory and recap attribute the line to the right agent. The
/// utility account posted it, but it must not appear a second time as Utility's.
#[tokio::test]
async fn fallback_replies_are_tagged_with_their_agent() {
    let mut bot = TestBotBuilder::new()
        .with_ai()
        .with_settings(|o| {
            o.ai.history.length = Some(10);
        })
        .spawn()
        .await;

    // Different viewers sidestep the per-user cooldown.
    for (answered, (viewer, trigger, agent, persona)) in [
        ("viewer", "@grok is the sky blue", Agent::Grok, "Grok"),
        ("viewer2", "!ai sag hallo", Agent::Aurora, "Aurora"),
    ]
    .into_iter()
    .enumerate()
    {
        bot.llm.push_tool_message("nuh uh");
        bot.send(viewer, trigger).await;
        assert_eq!(bot.expect_reply(Duration::from_secs(2)).await, "nuh uh");

        let entries = wait_history_len(&bot, 2 * (answered + 1)).await;
        let own = entries.iter().filter(|e| e.agent.is_some()).count();
        assert_eq!(own, answered + 1, "one entry per answer: {entries:?}");
        let entry = entries
            .iter()
            .rev()
            .find(|e| e.agent.is_some())
            .expect("bot history entry");
        assert_eq!(entry.agent, Some(agent));
        assert_eq!(entry.display_name.as_deref(), Some(persona));
        assert_eq!(entry.user_id, None);
        // The utility account spoke it (`Configuration::test_default`).
        assert_eq!(entry.username, "bot");
    }

    bot.shutdown().await;
}

/// Answers in the admin channel belong neither to the main channel's history
/// nor to the Transcript the Dreamer reads.
#[tokio::test]
async fn admin_channel_answers_are_not_recorded() {
    let mut bot = TestBotBuilder::new()
        .with_ai()
        .with_settings(|o| {
            o.ai.history.length = Some(10);
            o.twitch.admin_channel = Some(Some("adminchan".into()));
        })
        .spawn()
        .await;

    bot.llm.push_tool_message("geheim");
    let line = common::irc_line::privmsg_as_broadcaster("adminchan", "owner", "!ai psst");
    bot.transport.inject.send(line).await.expect("inject");
    // The startup announce goes to the same channel.
    while bot.expect_reply(Duration::from_secs(2)).await != "geheim" {}

    // Aurora answers one Turn at a time, so the first is fully done by now.
    bot.llm.push_tool_message("nuh uh");
    bot.send("viewer", "!ai sag hallo").await;
    assert_eq!(bot.expect_reply(Duration::from_secs(2)).await, "nuh uh");

    bot.wait_until_transcript_contains("nuh uh", Duration::from_secs(5))
        .await;
    let entries = bot.primary_history_snapshot().await;
    let texts: Vec<_> = entries.iter().map(|e| e.text.as_str()).collect();
    assert_eq!(texts, ["!ai sag hallo", "nuh uh"]);
    let transcript = std::fs::read_to_string(bot.transcripts_dir().join("today.md")).unwrap();
    assert!(!transcript.contains("geheim"), "{transcript}");

    bot.shutdown().await;
}

/// A PRIVMSG from a known mouth identity (as if Twitch fanned the bot's own
/// Helix send back over IRC) must be treated as an echo, not fresh chat
/// input: no chat-history entry, and no command dispatch (mouths are
/// speak-only, never command callers). `with_mouth_identity` registers the
/// identity directly in `EchoGuard` via the builder's mouth configuration,
/// since production `build_mouths` does live Helix I/O.
#[tokio::test]
async fn mouth_echo_does_not_double_log_or_run_commands() {
    let mut bot = TestBotBuilder::new()
        .with_ai()
        .with_settings(|o| {
            o.ai.history.length = Some(10);
        })
        .with_mouth_identity("aurora_bot", "42")
        .spawn()
        .await;

    // A PRIVMSG from the mouth login/id, containing a command trigger.
    bot.send_privmsg_as("aurora_bot", "42", "!1337").await;

    // No command output — mouths never dispatch a command.
    bot.expect_silent(Duration::from_millis(400)).await;

    // No history row recorded for the mouth line.
    assert_eq!(
        bot.primary_history_len().await,
        0,
        "mouth echo must not be ingested into chat history"
    );

    bot.shutdown().await;
}

/// End-to-end Helix reply: a configured mouth speaks over Helix (no utility
/// IRC `say`), the turn is recorded once under the mouth's login + logical
/// agent, and when Twitch fans that same message back over the utility bot's
/// IRC connection it is suppressed instead of logged a second time.
///
/// The second echo injection is the load-bearing one: it carries the spoken
/// `message_id` but a *stranger's* login/user-id, so the mouth-identity
/// backstop cannot match it. Only the pending-id path registered by
/// `EchoGuard::register` can suppress it.
#[tokio::test]
async fn helix_reply_records_once_and_suppresses_echo() {
    let bot = TestBotBuilder::new()
        .with_ai()
        .with_settings(|o| {
            o.ai.history.length = Some(10);
        })
        .with_fake_mouth(Agent::Grok, "grok_bot", "77", "spoken-id-1")
        .spawn()
        .await;
    bot.llm.push_tool_message("nuh uh");

    bot.send("viewer", "@grok is water wet").await;

    // Viewer trigger + bot reply. The mouth swallowed the send, so nothing
    // goes out over the utility IRC connection.
    let entries = wait_history_len(&bot, 2).await;
    let entry = entries
        .iter()
        .rev()
        .find(|e| e.agent.is_some())
        .expect("bot history entry");
    assert_eq!(entry.agent, Some(Agent::Grok));
    assert_eq!(entry.username, "grok_bot");
    assert_eq!(entry.text, "nuh uh");
    let n_before = entries.len();

    // Twitch fans the Helix send back over IRC from the mouth account.
    bot.send_privmsg_with_id("grok_bot", "77", "spoken-id-1", "nuh uh")
        .await;
    // Same message id, unknown sender: the identity backstop cannot fire, so
    // this row only stays out if the pending-id registration is live.
    bot.send_privmsg_with_id("relay_account", "999", "spoken-id-1", "nuh uh")
        .await;
    // Barrier: an ordinary line injected after both echoes. Once it lands in
    // history the handler has necessarily drained past them, so the absence
    // of echo rows is a decision, not a race.
    bot.send("viewer", "still here").await;

    let entries = wait_history_len(&bot, n_before + 1).await;
    assert_eq!(
        entries.iter().filter(|e| e.username == "grok_bot").count(),
        1,
        "mouth-account echo must not add a second row: {entries:?}"
    );
    assert!(
        !entries.iter().any(|e| e.username == "relay_account"),
        "pending message id must suppress the echo without the identity backstop: {entries:?}"
    );
    assert_eq!(
        entries.len(),
        n_before + 1,
        "only the barrier line may be appended: {entries:?}"
    );

    bot.shutdown().await;
}

/// A whitespace-only model reply used to reach Helix as a single space
/// (`collapse` does not trim). Helix then returned `SpeakError::Empty`,
/// which Debug-logs as `error=Empty` and told chat the mouth account was
/// broken. Same as a truly empty reply: stay silent.
#[tokio::test]
async fn whitespace_only_mouth_reply_is_silent() {
    let mut bot = TestBotBuilder::new()
        .with_ai()
        .with_fake_mouth(Agent::Aurora, "aurora_bot", "42", "spoken-id-empty")
        .spawn()
        .await;
    bot.llm.push_tool_message("  \n\t  ");

    bot.send("viewer", "!ai sag was").await;
    bot.expect_silent(Duration::from_millis(600)).await;

    let entries = bot.primary_history_snapshot().await;
    assert!(
        !entries.iter().any(|e| e.agent.is_some()),
        "whitespace-only reply must not be spoken or recorded: {entries:?}"
    );

    bot.shutdown().await;
}
