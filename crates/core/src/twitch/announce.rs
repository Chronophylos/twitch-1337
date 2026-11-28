//! Build-identity helpers and lifecycle chat announces.
//!
//! `version_line` / `format_uptime` are pure and unit-tested here.
//! `announce_startup` / `announce_shutdown` are thin `client.say` wrappers
//! exercised by integration tests (`tests/irc/announce.rs`).

use std::time::Duration;

use tokio::time::timeout;
use tracing::{debug, warn};
use twitch_irc::{TwitchIRCClient, login::LoginCredentials, transport::Transport};

/// User-facing wording for this module.
pub mod msg {
    use std::fmt::Display;

    /// Graceful-shutdown announce body.
    pub const SHUTDOWN: &str = "Bravo 6 going dark RatgeNV";
    /// Crash/fault announce body — used when a handler exited unexpectedly,
    /// so operators don't read the graceful [`SHUTDOWN`] as an intentional stop.
    pub const CRASH: &str = "Mayday — Bravo 6 is down PANIC";

    /// Startup announce body.
    pub fn startup(version: impl Display) -> String {
        format!("I'm up KOK · {version}")
    }
    /// `!v` reply body.
    pub fn version_reply(version: impl Display, uptime: impl Display) -> String {
        format!("billyReady · {version} · up {uptime}")
    }
}

/// Upper bound on a single announce `say`. The shutdown sequence is otherwise
/// bounded (web drain 5s, ping-actor drain 500ms); without this a saturated
/// outgoing buffer could stall the graceful-exit path on an unbounded send.
const ANNOUNCE_SEND_TIMEOUT: Duration = Duration::from_secs(2);

/// `{BUILD_NUM} · {GIT_SHA_SHORT}` — baked at compile time by `build.rs`.
/// `BUILD_NUM` already carries the `b` prefix in CI (e.g. `b123`, matching the
/// image tag); emit it verbatim so we don't double it up (`bb123`).
pub fn version_line() -> String {
    format!(
        "{} · {}",
        option_env!("BUILD_NUM").unwrap_or("dev"),
        option_env!("GIT_SHA_SHORT").unwrap_or("unknown")
    )
}

/// Compact uptime: the first non-zero unit and up to two more non-zero units
/// (largest first), e.g. `2d 3h 14m`, `5m 12s`, `42s`. Zero → `0s`.
pub fn format_uptime(d: Duration) -> String {
    let secs = d.as_secs();
    let parts = [
        (secs / 86_400, "d"),
        ((secs % 86_400) / 3_600, "h"),
        ((secs % 3_600) / 60, "m"),
        (secs % 60, "s"),
    ];
    let mut out: Vec<String> = parts
        .iter()
        .filter(|(v, _)| *v > 0)
        .map(|(v, u)| format!("{v}{u}"))
        .collect();
    out.truncate(3);
    if out.is_empty() {
        "0s".to_owned()
    } else {
        out.join(" ")
    }
}

/// Post `body` to `admin_channel`. Empty/None channel → skip + debug log; send
/// errors are logged, never propagated (announces are best-effort). `context`
/// (e.g. "startup"/"shutdown") labels the log lines.
async fn announce<T, L>(
    client: &TwitchIRCClient<T, L>,
    admin_channel: Option<&str>,
    body: String,
    context: &str,
) where
    T: Transport,
    L: LoginCredentials,
{
    let Some(channel) = admin_channel.map(str::trim).filter(|c| !c.is_empty()) else {
        debug!("No admin_channel configured; skipping {context} announce");
        return;
    };
    match timeout(ANNOUNCE_SEND_TIMEOUT, client.say(channel.to_owned(), body)).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => warn!(?error, "{context} announce failed"),
        Err(_) => warn!("{context} announce timed out"),
    }
}

/// Post the startup line to `admin_channel`. Empty/None channel → skip + debug log.
pub async fn announce_startup<T, L>(client: &TwitchIRCClient<T, L>, admin_channel: Option<&str>)
where
    T: Transport,
    L: LoginCredentials,
{
    announce(
        client,
        admin_channel,
        msg::startup(version_line()),
        "startup",
    )
    .await;
}

/// Post the shutdown line to `admin_channel`. Empty/None channel → skip + debug log.
pub async fn announce_shutdown<T, L>(client: &TwitchIRCClient<T, L>, admin_channel: Option<&str>)
where
    T: Transport,
    L: LoginCredentials,
{
    announce(client, admin_channel, msg::SHUTDOWN.to_owned(), "shutdown").await;
}

/// Post the crash/fault line to `admin_channel` (a handler exited unexpectedly).
/// Empty/None channel → skip + debug log.
pub async fn announce_crash<T, L>(client: &TwitchIRCClient<T, L>, admin_channel: Option<&str>)
where
    T: Transport,
    L: LoginCredentials,
{
    announce(client, admin_channel, msg::CRASH.to_owned(), "crash").await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_uptime_cases() {
        let cases: &[(u64, &str)] = &[
            (0, "0s"),
            (42, "42s"),
            (5 * 60 + 12, "5m 12s"),
            // Truncated to the three largest non-zero units.
            (2 * 86_400 + 3 * 3_600 + 14 * 60 + 7, "2d 3h 14m"),
            // Interior zero units are skipped.
            (2 * 86_400 + 7, "2d 7s"),
        ];
        for &(secs, expected) in cases {
            assert_eq!(
                format_uptime(Duration::from_secs(secs)),
                expected,
                "{secs}s"
            );
        }
    }

    #[test]
    fn version_line_shape() {
        let v = version_line();
        // `BUILD_NUM` is the canonical build identity verbatim (CI bakes the
        // `b` prefix, e.g. `b123`). `version_line` must not prepend another —
        // a regression once produced `bb123`.
        assert!(v.starts_with(env!("BUILD_NUM")), "got {v}");
        assert!(!v.starts_with("bb"), "double-b prefix: {v}");
        assert!(v.contains(" · "), "got {v}");
    }
}
