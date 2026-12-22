//! Persisted seen-event ids, so a restart does not replay the feed window.
//!
//! ponytail: linear `contains` over a capped `VecDeque` — a set plus a
//! queue would be two structures to keep in sync. BfS's 2,000 cap makes a
//! nationwide event ~3M short compares per poll, a few ms; add the
//! `HashSet` if a cap grows another digit.

use std::collections::VecDeque;
use std::path::Path;

use serde::{Deserialize, Serialize};
use tracing::info;

pub const FILENAME: &str = "alerts.ron";

/// Ids retained per feed unless the feed sets its own cap. Comfortably
/// longer than any plausible catch-up batch.
pub const MAX_SEEN: usize = 500;

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeenState {
    #[serde(default)]
    pub quake: VecDeque<String>,
    #[serde(default)]
    pub solar: VecDeque<String>,
    #[serde(default)]
    pub cme: VecDeque<String>,
    /// Race-Week Reminder ids: `season-round-race_date`.
    #[serde(default)]
    pub f1: VecDeque<String>,
    /// Radiation ids: `station:berlin-date`.
    #[serde(default)]
    pub bfs: VecDeque<String>,
    #[serde(default)]
    pub paa: VecDeque<String>,
    /// The last write failed, so the file lacks ids chat already saw.
    #[serde(skip)]
    pub unsaved: bool,
}

impl SeenState {
    /// Load from `$DATA_DIR/alerts.ron`. A missing or unreadable file starts
    /// empty: losing the dedupe set costs at most one repeated announcement,
    /// which is not worth refusing to start over.
    pub fn load(data_dir: &Path) -> Self {
        let path = data_dir.join(FILENAME);
        let data = match std::fs::read_to_string(&path) {
            Ok(data) => data,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                info!("No alerts.ron found, starting with empty alert state");
                return Self::default();
            }
            Err(error) => {
                crate::log_handled!(warn, error, "alerts.ron could not be read, starting empty");
                return Self::default();
            }
        };
        match ron::from_str::<Self>(&data) {
            Ok(state) => {
                info!(
                    quake = state.quake.len(),
                    solar = state.solar.len(),
                    cme = state.cme.len(),
                    f1 = state.f1.len(),
                    "Loaded alert state"
                );
                state
            }
            Err(error) => {
                crate::log_handled!(warn, error, "alerts.ron did not parse, starting empty");
                Self::default()
            }
        }
    }

    /// Persist atomically, before the tick's alerts go to chat. A failed write
    /// is logged, never propagated: the in-memory set still dedupes while
    /// running, and the next poll rewrites the file.
    pub async fn save(&mut self, data_dir: &Path) {
        let path = data_dir.join(FILENAME);
        let saved = crate::util::persist::atomic_save_ron_async(self, &path).await;
        self.unsaved = saved.is_err();
        if let Err(error) = saved {
            crate::log_handled!(warn, error, "Failed to save alerts.ron");
        }
    }
}

/// Record `id` as seen. Returns `false` when it was already seen.
pub fn mark(feed: &mut VecDeque<String>, id: String) -> bool {
    if feed.contains(&id) {
        return false;
    }
    feed.push_back(id);
    true
}

/// Evict the oldest ids beyond `cap`. Run after a whole poll is marked, so
/// one large batch never evicts its own ids and re-announces next poll.
pub fn trim(feed: &mut VecDeque<String>, cap: usize) {
    while feed.len() > cap {
        feed.pop_front();
    }
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "test fixtures seed files directly"
)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn round_trips_through_disk() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut s = SeenState::default();
        mark(&mut s.quake, "a".into());
        mark(&mut s.solar, "b".into());
        mark(&mut s.cme, "c".into());
        mark(&mut s.f1, "2026-21-2026-11-22".into());
        s.save(dir.path()).await;

        let loaded = SeenState::load(dir.path());
        assert_eq!(loaded, s);
    }

    #[test]
    fn old_file_without_cme_field_loads_empty_cme() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join(FILENAME),
            "(quake: [\"q\"], solar: [\"s\"])",
        )
        .expect("write");
        let s = SeenState::load(dir.path());
        assert_eq!(s.quake.front().map(String::as_str), Some("q"));
        assert_eq!(s.solar.front().map(String::as_str), Some("s"));
        assert!(
            s.cme.is_empty(),
            "missing cme must default, not fail the file"
        );
        assert!(
            s.f1.is_empty(),
            "missing f1 must default, not fail the file"
        );
    }

    #[test]
    fn corrupt_file_loads_empty_rather_than_panicking() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join(FILENAME), "definitely not ron").expect("write");
        let s = SeenState::load(dir.path());
        assert!(s.quake.is_empty());
    }

    #[test]
    fn trim_evicts_oldest_first() {
        let mut feed = VecDeque::new();
        for i in 0..(MAX_SEEN + 10) {
            mark(&mut feed, i.to_string());
        }
        trim(&mut feed, MAX_SEEN);
        assert_eq!(feed.len(), MAX_SEEN);
        assert_eq!(feed.front().map(String::as_str), Some("10"));
        assert!(!feed.contains(&"9".to_string()));
    }

    #[test]
    fn mark_does_not_duplicate() {
        let mut feed = VecDeque::new();
        mark(&mut feed, "a".into());
        mark(&mut feed, "a".into());
        assert_eq!(feed.len(), 1);
    }
}
