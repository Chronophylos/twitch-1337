use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use eyre::WrapErr as _;
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::{Mutex, MutexGuard, Notify};

use crate::settings::SettingsHandle;
use crate::util::clock::Clock;
use crate::util::persist::atomic_save_ron_async;

const FILE_NAME: &str = "reminders.ron";

// Preserve legacy scheduled timestamps; due_at is irrelevant for next-chat notes.
// Receipt fences are process-local, so restored notes accept the first new message.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Reminder {
    pub setter_id: String,
    pub setter_login: String,
    pub target_id: String,
    pub target_login: String,
    pub due_at: Timestamp,
    #[serde(default)]
    pub next_chat: bool,
    #[serde(skip)]
    pub created_sequence: u64,
    pub created_at: Timestamp,
    pub text: String,
}

#[derive(Debug, Error)]
pub enum ReminderError {
    #[error("invalid reminder identity")]
    InvalidIdentity,
    #[error("reminder due too soon")]
    TooSoon,
    #[error("invalid reminder text")]
    InvalidText,
    #[error("pending reminder limit reached")]
    LimitReached,
    #[error("reminder not found")]
    NotFound,
    #[error("reminder operation denied")]
    Denied,
    #[error("reminder ids exhausted")]
    IdExhausted,
    #[error("failed to persist reminders")]
    Persist(#[source] eyre::Report),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct ReminderState {
    next_id: u64,
    reminders: BTreeMap<u64, Reminder>,
}

impl Default for ReminderState {
    fn default() -> Self {
        Self {
            next_id: 1,
            reminders: BTreeMap::new(),
        }
    }
}

#[derive(Clone)]
pub struct ReminderHandle {
    state: Arc<Mutex<ReminderState>>,
    path: Arc<PathBuf>,
    changes: Arc<Notify>,
    settings: SettingsHandle,
    clock: Arc<dyn Clock>,
}

fn valid_identity(id: &str, login: &str) -> bool {
    !id.is_empty()
        && id.bytes().all(|byte| byte.is_ascii_digit())
        && crate::ping::is_valid_twitch_login(login)
}

fn valid_text(text: &str) -> bool {
    !text.trim().is_empty() && !text.chars().any(char::is_control) && text.chars().count() <= 300
}

impl ReminderHandle {
    pub async fn load(
        data_dir: &Path,
        settings: SettingsHandle,
        clock: Arc<dyn Clock>,
    ) -> eyre::Result<Self> {
        let path = data_dir.join(FILE_NAME);
        let state = match tokio::fs::read_to_string(&path).await {
            Ok(body) => {
                ron::from_str::<ReminderState>(&body).wrap_err("failed to parse reminders.ron")?
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => ReminderState::default(),
            Err(error) => return Err(error).wrap_err("failed to read reminders.ron"),
        };
        eyre::ensure!(
            state.next_id > 0
                && state.reminders.iter().all(|(&id, reminder)| {
                    id > 0
                        && id < state.next_id
                        && valid_identity(&reminder.setter_id, &reminder.setter_login)
                        && valid_identity(&reminder.target_id, &reminder.target_login)
                        && valid_text(&reminder.text)
                }),
            "invalid reminder state"
        );
        Ok(Self {
            state: Arc::new(Mutex::new(state)),
            path: Arc::new(path),
            changes: Arc::new(Notify::new()),
            settings,
            clock,
        })
    }

    // Callers await the entire transaction, without racing save against cancellation.
    async fn transaction<R>(
        &self,
        edit: impl FnOnce(&mut ReminderState, &Self) -> Result<(R, bool), ReminderError>,
    ) -> Result<R, ReminderError> {
        self.transaction_locked(self.state.lock().await, edit).await
    }

    async fn transaction_locked<R>(
        &self,
        mut state: MutexGuard<'_, ReminderState>,
        edit: impl FnOnce(&mut ReminderState, &Self) -> Result<(R, bool), ReminderError>,
    ) -> Result<R, ReminderError> {
        let mut candidate = state.clone();
        let (result, changed) = edit(&mut candidate, self)?;
        if changed {
            atomic_save_ron_async(&candidate, &self.path)
                .await
                .map_err(|error| ReminderError::Persist(error.into()))?;
            for reminder in candidate
                .reminders
                .values_mut()
                .filter(|r| r.created_sequence == u64::MAX)
            {
                reminder.created_sequence = crate::twitch::handlers::router::receipt_sequence();
            }
            *state = candidate;
            self.changes.notify_one();
        }
        Ok(result)
    }

    pub async fn add(
        &self,
        setter: (&str, &str),
        target: (&str, &str),
        due_at: Timestamp,
        text: &str,
    ) -> Result<u64, ReminderError> {
        self.add_mode(setter, target, due_at, text, false).await
    }

    pub async fn add_next_chat(
        &self,
        setter: (&str, &str),
        target: (&str, &str),
        text: &str,
    ) -> Result<u64, ReminderError> {
        self.add_mode(setter, target, self.now_utc(), text, true)
            .await
    }

    async fn add_mode(
        &self,
        setter: (&str, &str),
        target: (&str, &str),
        due_at: Timestamp,
        text: &str,
        next_chat: bool,
    ) -> Result<u64, ReminderError> {
        if !valid_identity(setter.0, setter.1) || !valid_identity(target.0, target.1) {
            return Err(ReminderError::InvalidIdentity);
        }
        if !valid_text(text) {
            return Err(ReminderError::InvalidText);
        }
        let mut reminder = Reminder {
            setter_id: setter.0.to_owned(),
            setter_login: setter.1.to_owned(),
            target_id: target.0.to_owned(),
            target_login: target.1.to_owned(),
            due_at,
            next_chat,
            created_sequence: 0,
            created_at: self.now_utc(),
            text: text.to_owned(),
        };
        self.transaction(move |state, handle| {
            let now = handle.now_utc();
            if !next_chat && due_at.duration_since(now) < SignedDuration::from_secs(60) {
                return Err(ReminderError::TooSoon);
            }
            if state
                .reminders
                .values()
                .filter(|entry| entry.setter_id == reminder.setter_id)
                .count()
                >= handle.settings.load().reminders.max_pending_per_setter
            {
                return Err(ReminderError::LimitReached);
            }
            let id = state.next_id;
            state.next_id = id.checked_add(1).ok_or(ReminderError::IdExhausted)?;
            reminder.created_at = now;
            reminder.created_sequence = u64::MAX;
            state.reminders.insert(id, reminder);
            Ok((id, true))
        })
        .await
    }

    pub async fn list(&self, setter_id: &str) -> Vec<(u64, Reminder)> {
        let state = self.state.lock().await;
        let mut entries: Vec<_> = state
            .reminders
            .iter()
            .filter(|(_, reminder)| reminder.setter_id == setter_id)
            .map(|(&id, reminder)| (id, reminder.clone()))
            .collect();
        entries.sort_unstable_by_key(|(id, reminder)| (reminder.next_chat, reminder.due_at, *id));
        entries
    }

    pub async fn delete(
        &self,
        id: u64,
        setter_id: &str,
        is_mod: bool,
    ) -> Result<(), ReminderError> {
        if setter_id.is_empty() || !setter_id.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(ReminderError::InvalidIdentity);
        }
        let setter_id = setter_id.to_owned();
        self.transaction(move |state, _| {
            let reminder = state.reminders.get(&id).ok_or(ReminderError::NotFound)?;
            if !is_mod && reminder.setter_id != setter_id {
                return Err(ReminderError::Denied);
            }
            state.reminders.remove(&id);
            Ok(((), true))
        })
        .await
    }

    pub(crate) async fn next_due(&self) -> Option<Timestamp> {
        self.state
            .lock()
            .await
            .reminders
            .values()
            .filter(|reminder| !reminder.next_chat)
            .map(|reminder| reminder.due_at)
            .min()
    }

    pub(crate) async fn take_due(
        &self,
        now: Timestamp,
    ) -> Result<Option<(u64, Reminder)>, ReminderError> {
        self.transaction(move |state, _| {
            let id = state
                .reminders
                .iter()
                .filter(|(_, reminder)| !reminder.next_chat && reminder.due_at <= now)
                .min_by_key(|(id, reminder)| (reminder.due_at, **id))
                .map(|(&id, _)| id);
            let result =
                id.and_then(|id| state.reminders.remove(&id).map(|reminder| (id, reminder)));
            Ok((result, id.is_some()))
        })
        .await
    }

    pub(crate) async fn take_next_chat(
        &self,
        target_id: &str,
        sequence: u64,
    ) -> Result<Option<(u64, Reminder)>, ReminderError> {
        let state = self.state.lock().await;
        let Some(id) = state
            .reminders
            .iter()
            .find(|(_, reminder)| {
                reminder.next_chat
                    && reminder.target_id == target_id
                    && sequence > reminder.created_sequence
            })
            .map(|(&id, _)| id)
        else {
            return Ok(None);
        };
        self.transaction_locked(state, move |state, _| {
            let reminder = state.reminders.remove(&id).map(|reminder| (id, reminder));
            Ok((reminder, true))
        })
        .await
    }

    pub(crate) async fn next_chat_setters(&self, target_id: &str, sequence: u64) -> Vec<String> {
        let state = self.state.lock().await;
        state
            .reminders
            .values()
            .filter(|reminder| {
                reminder.next_chat
                    && reminder.target_id == target_id
                    && reminder.setter_id != target_id
                    && sequence > reminder.created_sequence
            })
            .map(|reminder| reminder.setter_id.as_str())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(str::to_owned)
            .collect()
    }
    pub(crate) fn now_utc(&self) -> Timestamp {
        self.clock.now_utc()
    }

    pub(crate) fn clock(&self) -> Arc<dyn Clock> {
        Arc::clone(&self.clock)
    }

    pub(crate) fn changes(&self) -> Arc<Notify> {
        Arc::clone(&self.changes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn legacy_scheduled_file_preserves_due_time() {
        let state: ReminderState = ron::from_str(r#"(next_id:2,reminders:{1:(setter_id:"1",setter_login:"alice",target_id:"2",target_login:"bob",due_at:"2026-12-15T11:02:00Z",created_at:"2026-12-15T11:00:00Z",text:"legacy")})"#).unwrap();
        let dir = tempfile::tempdir().unwrap();
        seed(dir.path(), &state).await;
        let handle = open(dir.path()).await;
        let due = "2026-12-15T11:02:00Z".parse().unwrap();
        assert_eq!(handle.next_due().await, Some(due));
        assert!(
            handle
                .take_next_chat("2", u64::MAX)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            handle.take_due(due).await.unwrap().unwrap().1.text,
            "legacy"
        );
    }

    #[tokio::test]
    async fn next_chat_receipt_fence_persistence_and_removal_failure() {
        let dir = tempfile::tempdir().unwrap();
        let handle = open(dir.path()).await;
        let before = crate::twitch::handlers::router::receipt_sequence();
        let first = handle
            .add_next_chat(("1", "alice"), ("2", "bob"), "first")
            .await
            .unwrap();
        assert!(handle.take_next_chat("2", before).await.unwrap().is_none());
        let creation = handle.list("1").await[0].1.created_sequence;
        assert!(
            handle
                .take_next_chat("2", creation)
                .await
                .unwrap()
                .is_none()
        );
        let second = handle
            .add_next_chat(("1", "alice"), ("2", "bob"), "second")
            .await
            .unwrap();
        let scheduled = add(&handle, 60).await.unwrap();
        assert_eq!(
            handle.next_due().await,
            Some(now() + SignedDuration::from_secs(60))
        );
        let later = crate::twitch::handlers::router::receipt_sequence();
        assert!(handle.take_next_chat("3", later).await.unwrap().is_none());
        assert_eq!(
            handle.take_next_chat("2", later).await.unwrap().unwrap().0,
            first
        );
        assert_eq!(
            open(dir.path())
                .await
                .take_next_chat("2", later)
                .await
                .unwrap()
                .unwrap()
                .0,
            second
        );
        let restored = open(dir.path()).await;
        assert_eq!(
            restored
                .take_due(now() + SignedDuration::from_secs(60))
                .await
                .unwrap()
                .unwrap()
                .0,
            scheduled
        );
        assert!(open(dir.path()).await.list("1").await.is_empty());

        let handle = open(dir.path()).await;
        let id = handle
            .add_next_chat(("1", "alice"), ("2", "bob"), "keep")
            .await
            .unwrap();
        std::fs::remove_file(dir.path().join(FILE_NAME)).unwrap();
        std::fs::create_dir(dir.path().join(FILE_NAME)).unwrap();
        let later = crate::twitch::handlers::router::receipt_sequence();
        assert!(matches!(
            handle.take_next_chat("2", later).await,
            Err(ReminderError::Persist(_))
        ));
        assert_eq!(handle.list("1").await[0].0, id);
    }

    #[tokio::test]
    async fn next_chat_setters_filter_deduplicate_and_preserve_receipt_fences() {
        let dir = tempfile::tempdir().unwrap();
        let handle = open(dir.path()).await;
        for (setter, target, text) in [
            (("1", "alice"), ("2", "bob"), "first"),
            (("1", "alice"), ("2", "bob"), "duplicate setter"),
            (("2", "bob"), ("2", "bob"), "self"),
            (("3", "carol"), ("2", "bob"), "another setter"),
            (("4", "dave"), ("3", "carol"), "other target"),
        ] {
            handle.add_next_chat(setter, target, text).await.unwrap();
        }
        handle
            .add(
                ("5", "eve"),
                ("2", "bob"),
                now() + SignedDuration::from_secs(60),
                "scheduled",
            )
            .await
            .unwrap();
        let sequence = crate::twitch::handlers::router::receipt_sequence();
        handle
            .add_next_chat(("6", "frank"), ("2", "bob"), "newer than receipt")
            .await
            .unwrap();
        let creation = handle.list("6").await[0].1.created_sequence;

        assert_eq!(handle.next_chat_setters("2", sequence).await, ["1", "3"]);
        assert_eq!(handle.next_chat_setters("2", creation).await, ["1", "3"]);
        assert_eq!(
            handle.next_chat_setters("2", creation + 1).await,
            ["1", "3", "6"]
        );
        assert!(handle.next_chat_setters("2", 0).await.is_empty());
        assert!(handle.next_chat_setters("7", sequence).await.is_empty());
        assert_eq!(handle.list("1").await[0].1.text, "first");
        assert_eq!(
            open(dir.path()).await.list("6").await[0].1.text,
            "newer than receipt"
        );
    }

    use crate::settings::audit::MemoryAuditLog;
    use crate::settings::{Actor, Settings, SettingsOverrides, SettingsStore};
    use async_trait::async_trait;
    use parking_lot::RwLock;

    struct FakeClock(RwLock<Timestamp>);

    #[async_trait]
    impl Clock for FakeClock {
        fn now_utc(&self) -> Timestamp {
            *self.0.read()
        }

        async fn sleep_until(&self, _: Timestamp) {
            std::future::pending::<()>().await;
        }
    }

    fn now() -> Timestamp {
        "2026-12-15T11:00:00.5Z"
            .parse()
            .expect("valid fixture timestamp")
    }

    fn clock() -> Arc<dyn Clock> {
        Arc::new(FakeClock(RwLock::new(now())))
    }

    fn settings() -> SettingsHandle {
        SettingsHandle::from_settings(Settings::compiled_defaults())
    }

    async fn open(dir: &Path) -> ReminderHandle {
        ReminderHandle::load(dir, settings(), clock())
            .await
            .expect("load fixture reminders")
    }

    async fn add(handle: &ReminderHandle, seconds: i64) -> Result<u64, ReminderError> {
        handle
            .add(
                ("1", "alice"),
                ("2", "bob"),
                now() + SignedDuration::from_secs(seconds),
                "note",
            )
            .await
    }

    async fn seed(dir: &Path, state: &ReminderState) {
        atomic_save_ron_async(state, &dir.join(FILE_NAME))
            .await
            .expect("persist fixture reminders");
    }

    #[tokio::test]
    async fn missing_and_empty_state_load_and_ids_never_reused() {
        let dir = tempfile::tempdir().unwrap();
        let handle = open(dir.path()).await;
        assert!(handle.list("1").await.is_empty());
        assert_eq!(handle.next_due().await, None);
        assert_eq!(add(&handle, 60).await.unwrap(), 1);
        let handle = open(dir.path()).await;
        assert_eq!(handle.list("1").await[0].0, 1);
        handle.delete(1, "1", false).await.unwrap();
        let handle = open(dir.path()).await;
        assert_eq!(add(&handle, 60).await.unwrap(), 2);
        assert_eq!(
            handle
                .take_due(now() + SignedDuration::from_secs(60))
                .await
                .unwrap()
                .unwrap()
                .0,
            2
        );
        let handle = open(dir.path()).await;
        assert_eq!(add(&handle, 60).await.unwrap(), 3);
    }

    #[tokio::test]
    #[expect(
        clippy::disallowed_methods,
        reason = "deliberately write corrupt reminder fixtures without atomic persistence"
    )]
    async fn invalid_loads_preserve_original_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        for body in ["", "not ron", "(next_id:0,reminders:{})"] {
            std::fs::write(&path, body).unwrap();
            assert!(
                ReminderHandle::load(dir.path(), settings(), clock())
                    .await
                    .is_err()
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
        }
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(
            ReminderHandle::load(dir.path(), settings(), clock())
                .await
                .is_err()
        );
        assert!(path.is_dir());
        std::fs::remove_dir(&path).unwrap();
        // Invalid UTF-8 is an unreadable document even when the process owns the file.
        std::fs::write(&path, [0xff]).unwrap();
        assert!(
            ReminderHandle::load(dir.path(), settings(), clock())
                .await
                .is_err()
        );
        assert_eq!(std::fs::read(&path).unwrap(), [0xff]);
    }

    #[tokio::test]
    async fn loaded_records_validate_identities_text_and_counter_but_allow_overdue() {
        let dir = tempfile::tempdir().unwrap();
        let handle = open(dir.path()).await;
        add(&handle, 60).await.unwrap();
        let mut state = handle.state.lock().await.clone();
        state.reminders.get_mut(&1).unwrap().due_at = now() - SignedDuration::from_secs(1);
        seed(dir.path(), &state).await;
        assert!(
            open(dir.path())
                .await
                .take_due(now())
                .await
                .unwrap()
                .is_some()
        );
        for invalid in 0..7 {
            let mut bad = state.clone();
            let reminder = bad.reminders.get_mut(&1).unwrap();
            match invalid {
                0 => bad.next_id = 1,
                1 => reminder.setter_id.clear(),
                2 => reminder.target_id = "not-an-id".into(),
                3 => reminder.setter_login = "@alice".into(),
                4 => reminder.target_login = "bad name".into(),
                5 => reminder.text = "\n".into(),
                _ => reminder.text = "a".repeat(301),
            }
            seed(dir.path(), &bad).await;
            let before = std::fs::read(dir.path().join(FILE_NAME)).unwrap();
            assert!(
                ReminderHandle::load(dir.path(), settings(), clock())
                    .await
                    .is_err()
            );
            assert_eq!(std::fs::read(dir.path().join(FILE_NAME)).unwrap(), before);
        }
    }

    #[tokio::test]
    async fn ownership_and_cap_follow_ids_not_login_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        let mut defaults = Settings::compiled_defaults();
        defaults.reminders.max_pending_per_setter = 1;
        let handle =
            ReminderHandle::load(dir.path(), SettingsHandle::from_settings(defaults), clock())
                .await
                .unwrap();
        let id = add(&handle, 60).await.unwrap();
        assert!(matches!(
            handle
                .add(
                    ("1", "renamed"),
                    ("1", "otheralias"),
                    now() + SignedDuration::from_secs(60),
                    "x"
                )
                .await,
            Err(ReminderError::LimitReached)
        ));
        assert_eq!(handle.list("1").await[0].0, id);
        assert!(handle.list("3").await.is_empty());
        assert!(matches!(
            handle.delete(id, "2", false).await,
            Err(ReminderError::Denied)
        ));
        assert!(matches!(
            handle.delete(id, "3", false).await,
            Err(ReminderError::Denied)
        ));
        handle.delete(id, "1", false).await.unwrap();
        let same = handle
            .add(
                ("1", "renamed"),
                ("1", "different"),
                now() + SignedDuration::from_secs(60),
                "x",
            )
            .await
            .unwrap();
        let different = handle
            .add(
                ("3", "renamed"),
                ("4", "renamed"),
                now() + SignedDuration::from_secs(60),
                "y",
            )
            .await
            .unwrap();
        let entries = handle.list("1").await;
        assert_eq!(entries[0].1.setter_id, entries[0].1.target_id);
        assert_eq!(entries[0].0, same);
        let entries = handle.list("3").await;
        assert_ne!(entries[0].1.setter_id, entries[0].1.target_id);
        assert_eq!(entries[0].0, different);
        handle.delete(different, "99", true).await.unwrap();
        assert!(matches!(
            handle.delete(different, "99", true).await,
            Err(ReminderError::NotFound)
        ));
    }

    #[tokio::test]
    async fn concurrent_adds_commit_only_twenty_unique_ids() {
        let dir = tempfile::tempdir().unwrap();
        let handle = open(dir.path()).await;
        let mut jobs = tokio::task::JoinSet::new();
        for _ in 0..21 {
            let handle = handle.clone();
            jobs.spawn(async move { add(&handle, 60).await });
        }
        let mut ids = std::collections::BTreeSet::new();
        let mut limits = 0;
        while let Some(result) = jobs.join_next().await {
            match result.unwrap() {
                Ok(id) => assert!(ids.insert(id)),
                Err(ReminderError::LimitReached) => limits += 1,
                other => panic!("unexpected add result: {other:?}"),
            }
        }
        assert_eq!(ids, (1..=20).collect());
        assert_eq!(limits, 1);
        assert_eq!(open(dir.path()).await.list("1").await.len(), 20);
    }

    #[tokio::test]
    async fn settings_store_changes_cap_live_without_eviction() {
        let dir = tempfile::tempdir().unwrap();
        let (store, settings) =
            SettingsStore::open(dir.path(), Arc::new(MemoryAuditLog::new()), "test_chan").unwrap();
        let handle = ReminderHandle::load(dir.path(), settings, clock())
            .await
            .unwrap();
        add(&handle, 60).await.unwrap();
        add(&handle, 61).await.unwrap();
        for (cap, allowed) in [(1, false), (3, true)] {
            let mut patch = SettingsOverrides::default();
            patch.reminders.max_pending_per_setter = Some(cap);
            store
                .apply(
                    patch,
                    Actor {
                        user_id: "9".into(),
                        user_login: "moduser".into(),
                    },
                )
                .await
                .unwrap();
            let result = add(&handle, 62).await;
            if allowed {
                assert!(result.is_ok());
            } else {
                assert!(matches!(result, Err(ReminderError::LimitReached)));
                assert_eq!(handle.list("1").await.len(), 2);
            }
        }
        assert_eq!(open(dir.path()).await.list("1").await.len(), 3);
    }

    #[tokio::test]
    async fn text_identity_and_fractional_minimum_are_validated() {
        let dir = tempfile::tempdir().unwrap();
        let handle = open(dir.path()).await;
        let due = now() + SignedDuration::from_secs(60);
        for text in [
            "".to_owned(),
            " \u{2003} ".to_owned(),
            "a".repeat(301),
            "x\ny".into(),
            "x\ry".into(),
            "x\ty".into(),
            "x\0y".into(),
        ] {
            assert!(matches!(
                handle.add(("1", "alice"), ("2", "bob"), due, &text).await,
                Err(ReminderError::InvalidText)
            ));
        }
        for (id, login) in [
            ("", "alice"),
            ("abc", "alice"),
            ("1", "@alice"),
            ("1", "a b"),
        ] {
            assert!(matches!(
                handle.add((id, login), ("2", "bob"), due, "note").await,
                Err(ReminderError::InvalidIdentity)
            ));
            assert!(matches!(
                handle.add(("1", "alice"), (id, login), due, "note").await,
                Err(ReminderError::InvalidIdentity)
            ));
        }
        assert!(matches!(
            add(&handle, 59).await,
            Err(ReminderError::TooSoon)
        ));
        assert!(matches!(
            handle
                .add(
                    ("1", "alice"),
                    ("2", "bob"),
                    due - SignedDuration::from_nanos(1),
                    "note"
                )
                .await,
            Err(ReminderError::TooSoon)
        ));
        let text = format!("  {}  ", "🦀".repeat(296));
        let id = handle
            .add(("1", "alice"), ("2", "bob"), due, &text)
            .await
            .unwrap();
        assert_eq!(handle.list("1").await[0].1.text, text);
        assert_eq!(handle.list("1").await[0].0, id);
        handle
            .add(("1", "alice"), ("2", "bob"), due, &"🦀".repeat(300))
            .await
            .unwrap();
        assert!(add(&handle, 8 * 86400).await.is_ok());
    }

    #[tokio::test]
    async fn lists_and_due_removal_sort_by_time_then_id() {
        let dir = tempfile::tempdir().unwrap();
        let handle = open(dir.path()).await;
        let later = add(&handle, 120).await.unwrap();
        let first = add(&handle, 60).await.unwrap();
        let second = add(&handle, 60).await.unwrap();
        assert_eq!(
            handle
                .list("1")
                .await
                .iter()
                .map(|(id, _)| *id)
                .collect::<Vec<_>>(),
            [first, second, later]
        );
        assert_eq!(
            handle.next_due().await,
            Some(now() + SignedDuration::from_secs(60))
        );
        assert!(handle.take_due(now()).await.unwrap().is_none());
        for id in [first, second] {
            assert_eq!(
                handle
                    .take_due(now() + SignedDuration::from_secs(60))
                    .await
                    .unwrap()
                    .unwrap()
                    .0,
                id
            );
        }
        assert!(
            handle
                .take_due(now() + SignedDuration::from_secs(60))
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(open(dir.path()).await.list("1").await[0].0, later);
    }

    #[tokio::test]
    async fn failed_mutations_preserve_records_counter_and_notifications() {
        let dir = tempfile::tempdir().unwrap();
        let handle = open(dir.path()).await;
        let changes = handle.changes();
        let id = add(&handle, 60).await.unwrap();
        changes.notified().await;
        let path = dir.path().join(FILE_NAME);
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(matches!(
            add(&handle, 61).await,
            Err(ReminderError::Persist(_))
        ));
        assert!(matches!(
            handle.delete(id, "1", false).await,
            Err(ReminderError::Persist(_))
        ));
        assert!(matches!(
            handle.take_due(now() + SignedDuration::from_secs(60)).await,
            Err(ReminderError::Persist(_))
        ));
        assert_eq!(handle.list("1").await[0].0, id);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(1), changes.notified())
                .await
                .is_err()
        );
        std::fs::remove_dir(&path).unwrap();
        assert_eq!(add(&handle, 61).await.unwrap(), 2);
        handle.delete(2, "1", false).await.unwrap();
        assert_eq!(
            handle
                .take_due(now() + SignedDuration::from_secs(60))
                .await
                .unwrap()
                .unwrap()
                .0,
            id
        );
        assert!(open(dir.path()).await.list("1").await.is_empty());
    }

    #[tokio::test]
    async fn exhausted_counter_is_never_wrapped_or_reused() {
        let dir = tempfile::tempdir().unwrap();
        seed(
            dir.path(),
            &ReminderState {
                next_id: u64::MAX,
                reminders: BTreeMap::new(),
            },
        )
        .await;
        let handle = open(dir.path()).await;
        assert!(matches!(
            add(&handle, 60).await,
            Err(ReminderError::IdExhausted)
        ));
        assert_eq!(open(dir.path()).await.state.lock().await.next_id, u64::MAX);
    }
}
