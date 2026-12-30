#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test crate: helper fns outside #[test] still trip these; a panic is a test failure"
)]
#[path = "../common/mod.rs"]
mod common;

mod ai;
mod ai_followup;
mod ai_mouth;
mod ai_profile_switching;
mod grok;
mod helix_mouth;
mod memory_v2;
mod proactive;
mod proactive_active;
mod reminders;
mod run_command;
mod spoiler;
