//! Transient command-suspension manager.
//!
//! Tracks per-command suspension expiry timestamps in memory. State is not
//! persisted across restarts. A suspended command is one whose key (the
//! command name without the leading `!`, lowercased) maps to a future
//! `Instant`.
//!
//! Also provides [`parse_duration`] for parsing short human-friendly duration
//! strings used by the admin suspend command (`30s`, `10m`, `2h`, `1d`, or a
//! bare integer meaning seconds).

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{RwLock, watch};
use tracing::debug;

/// Upper bound on a single suspension: 7 days.
pub const MAX_SUSPEND_DURATION: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Transient per-command suspension tracker.
///
/// Cheap to clone: the inner map is shared via `Arc<RwLock<_>>`. Keys are
/// normalized to lowercase on all operations.
#[derive(Clone, Default)]
pub struct SuspensionManager {
    inner: Arc<RwLock<HashMap<String, Instant>>>,
    changes: watch::Sender<()>,
}

impl SuspensionManager {
    /// Create an empty manager.
    pub fn new() -> Self {
        Self::default()
    }

    /// Wakes on every [`Self::suspend`] and [`Self::unsuspend`]. A suspension
    /// that runs out sends nothing.
    pub fn subscribe(&self) -> watch::Receiver<()> {
        self.changes.subscribe()
    }

    /// Suspend `key` for `duration`, overwriting any existing entry.
    pub async fn suspend(&self, key: &str, duration: Duration) {
        let key = key.to_ascii_lowercase();
        let expiry = Instant::now() + duration;
        debug!(key = %key, ?duration, "Command suspended");
        self.inner.write().await.insert(key, expiry);
        self.changes.send_replace(());
    }

    /// Remove any suspension for `key`.
    ///
    /// Returns `true` only if an entry existed AND had not yet expired (i.e.
    /// it was actively suspending the command). Stale entries are removed
    /// silently and reported as `false`.
    pub async fn unsuspend(&self, key: &str) -> bool {
        let key = key.to_ascii_lowercase();
        let removed = self.inner.write().await.remove(&key);
        self.changes.send_replace(());
        match removed {
            Some(expiry) if expiry > Instant::now() => {
                debug!(key = %key, "Command unsuspended");
                true
            }
            _ => false,
        }
    }

    /// Return `Some(remaining)` if `key` is currently suspended, else `None`.
    /// Expired entries are not removed; callers read and ignore them.
    pub async fn is_suspended(&self, key: &str) -> Option<Duration> {
        let key = key.to_ascii_lowercase();
        let guard = self.inner.read().await;
        let expiry = guard.get(&key)?;
        expiry.checked_duration_since(Instant::now())
    }
}

/// Error returned by [`parse_duration`].
#[derive(Debug, PartialEq, Eq)]
pub enum ParseDurationError {
    /// Input was empty or whitespace-only.
    Empty,
    /// Numeric portion was missing, non-ASCII-digit, or overflowed `u64`.
    InvalidNumber,
    /// Unit suffix was not one of `s`, `m`, `h`, `d`.
    UnknownUnit,
    /// Parsed duration was zero.
    Zero,
    /// Parsed duration exceeded [`MAX_SUSPEND_DURATION`].
    TooLong,
}

impl fmt::Display for ParseDurationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "duration is empty"),
            Self::InvalidNumber => write!(f, "invalid number"),
            Self::UnknownUnit => write!(f, "unknown unit (use s, m, h, or d)"),
            Self::Zero => write!(f, "duration must be greater than zero"),
            Self::TooLong => write!(f, "duration exceeds maximum of 7 days"),
        }
    }
}

impl std::error::Error for ParseDurationError {}

/// Parse a short duration string.
///
/// Accepted forms: `30s`, `10m`, `2h`, `1d`, or a bare integer (seconds).
/// Duration must be > 0 and <= [`MAX_SUSPEND_DURATION`] (7 days).
pub fn parse_duration(input: &str) -> Result<Duration, ParseDurationError> {
    let s = input.trim();
    if s.is_empty() {
        return Err(ParseDurationError::Empty);
    }

    let (num_part, multiplier) = match s.as_bytes().last() {
        Some(&b) if b.is_ascii_digit() => (s, 1u64),
        Some(&b's') => (&s[..s.len() - 1], 1u64),
        Some(&b'm') => (&s[..s.len() - 1], 60u64),
        Some(&b'h') => (&s[..s.len() - 1], 3600u64),
        Some(&b'd') => (&s[..s.len() - 1], 86_400u64),
        Some(_) => return Err(ParseDurationError::UnknownUnit),
        None => return Err(ParseDurationError::Empty),
    };

    if num_part.is_empty() || !num_part.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ParseDurationError::InvalidNumber);
    }

    #[expect(
        clippy::map_err_ignore,
        reason = "after the all-digits check ParseIntError can only mean overflow, a plain rejection"
    )]
    let n: u64 = num_part
        .parse()
        .map_err(|_| ParseDurationError::InvalidNumber)?;
    let secs = n
        .checked_mul(multiplier)
        .ok_or(ParseDurationError::InvalidNumber)?;

    if secs == 0 {
        return Err(ParseDurationError::Zero);
    }

    let duration = Duration::from_secs(secs);
    if duration > MAX_SUSPEND_DURATION {
        return Err(ParseDurationError::TooLong);
    }

    Ok(duration)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_duration_accepts_valid_forms() {
        for (input, secs) in [
            ("30s", 30),
            ("10m", 600),
            ("2h", 7200),
            ("1d", 86_400),
            ("90", 90),
            ("  30s  ", 30),
            ("7d", MAX_SUSPEND_DURATION.as_secs()),
        ] {
            assert_eq!(
                parse_duration(input),
                Ok(Duration::from_secs(secs)),
                "{input:?}"
            );
        }
    }

    #[test]
    fn parse_duration_rejects_invalid_forms() {
        use ParseDurationError::*;
        for (input, err) in [
            ("", Empty),
            ("   ", Empty),
            ("abc", UnknownUnit),
            ("1w", UnknownUnit),
            ("-1", InvalidNumber),
            ("s", InvalidNumber),
            ("0", Zero),
            ("0m", Zero),
            ("8d", TooLong),
            ("604801", TooLong),
        ] {
            assert_eq!(parse_duration(input), Err(err), "{input:?}");
        }
    }

    #[tokio::test]
    async fn unsuspend_removes_only_an_active_entry() {
        let mgr = SuspensionManager::new();
        mgr.suspend("ai", Duration::from_secs(60)).await;
        assert!(mgr.unsuspend("ai").await);
        assert!(mgr.is_suspended("ai").await.is_none());
        assert!(!mgr.unsuspend("ai").await);
    }

    #[tokio::test]
    async fn a_shorter_suspend_overwrites_and_expires() {
        let mgr = SuspensionManager::new();
        mgr.suspend("ai", Duration::from_secs(3600)).await;
        mgr.suspend("ai", Duration::from_millis(30)).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(mgr.is_suspended("ai").await.is_none());
        assert!(!mgr.unsuspend("ai").await, "expired entry is not active");
    }

    #[tokio::test]
    async fn keys_are_lowercased() {
        let mgr = SuspensionManager::new();
        mgr.suspend("AI", Duration::from_secs(60)).await;
        assert!(mgr.is_suspended("ai").await.is_some());
        assert!(mgr.is_suspended("Ai").await.is_some());
        assert!(mgr.unsuspend("aI").await);
    }
}
