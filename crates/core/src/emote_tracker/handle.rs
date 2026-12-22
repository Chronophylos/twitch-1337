use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use eyre::{Result, WrapErr};
use rusqlite::Connection;
use thiserror::Error;
use tokio::sync::{Mutex, broadcast, mpsc, oneshot};

use super::db::{
    MeaningEditError, apply_generated_meaning, apply_meaning_edit, apply_set_changes,
    catalog_is_empty, count_usage_events, deactivate_emote, ensure_global_emotes, get_emote,
    get_emote_meaning, insert_set_event, insert_usage_events, least_used_emotes,
    list_active_emotes, list_all_emote_meanings, list_emote_meanings_for_ids, list_set_events,
    list_usage_events, post_window_usage_count, post_window_usage_counts, resolve_active_name,
    resolve_viewer_twitch_id, sample_post_window_usage, top_usage_counts, top_users_by_usage,
    unlock_meaning_field, upsert_emote, upsert_emote_meaning, usage_counts_for_user,
    usage_counts_of_emote,
};
use super::migrate;
use super::rest::GlobalCatalogEmote;
use super::types::{
    EmoteMeaningRow, EmoteRow, EmoteUsageCount, GeneratedMeaning, LeastUsedEmote, MeaningField,
    NewSetEvent, NewUsageEvent, PostWindowFilter, SetChangeBatch, SetEventKind, SetEventListFilter,
    SetEventRow, UsageEventListFilter, UsageEventRow, UsageSample, UserUsageCount,
};

/// Buffered add notices; a lagging subscriber loses the oldest, which the
/// Emotes agent's nightly "no row" tier picks up anyway.
const ADDED_CAPACITY: usize = 256;

/// An emote entered the channel set (an `add` set event was committed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmoteAdded {
    pub emote_id: String,
    pub name: String,
}

enum StoreCmd {
    UpsertEmote {
        emote_id: String,
        name: String,
        active: bool,
        updated_at: i64,
        reply: oneshot::Sender<Result<()>>,
    },
    EnsureGlobalEmotes {
        emotes: Vec<GlobalCatalogEmote>,
        updated_at: i64,
        reply: oneshot::Sender<Result<()>>,
    },
    DeactivateEmote {
        emote_id: String,
        updated_at: i64,
        reply: oneshot::Sender<Result<()>>,
    },
    InsertSetEvent {
        event: NewSetEvent,
        reply: oneshot::Sender<Result<i64>>,
    },
    InsertUsageEvents {
        events: Vec<NewUsageEvent>,
        reply: oneshot::Sender<Result<()>>,
    },
    ListActiveEmotes {
        reply: oneshot::Sender<Result<Vec<EmoteRow>>>,
    },
    GetEmote {
        emote_id: String,
        reply: oneshot::Sender<Result<Option<EmoteRow>>>,
    },
    ResolveActiveName {
        name: String,
        reply: oneshot::Sender<Result<Option<EmoteRow>>>,
    },
    ApplySetChanges {
        batch: SetChangeBatch,
        reply: oneshot::Sender<Result<()>>,
    },
    CatalogIsEmpty {
        reply: oneshot::Sender<Result<bool>>,
    },
    ResolveEmoteQuery {
        query: String,
        reply: oneshot::Sender<Result<Option<EmoteRow>>>,
    },
    LatestLifecycleEvent {
        emote_id: String,
        reply: oneshot::Sender<Result<Option<SetEventRow>>>,
    },
    ListSetEvents {
        filter: SetEventListFilter,
        reply: oneshot::Sender<Result<Vec<SetEventRow>>>,
    },
    ListUsageEvents {
        filter: UsageEventListFilter,
        reply: oneshot::Sender<Result<Vec<UsageEventRow>>>,
    },
    CountUsageEvents {
        filter: UsageEventListFilter,
        reply: oneshot::Sender<Result<u64>>,
    },
    TopUsageCounts {
        since_ms: Option<i64>,
        limit: u32,
        reply: oneshot::Sender<Result<Vec<EmoteUsageCount>>>,
    },
    TopUsers {
        since_ms: Option<i64>,
        limit: u32,
        reply: oneshot::Sender<Result<Vec<UserUsageCount>>>,
    },
    LeastUsedEmotes {
        since_ms: Option<i64>,
        limit: u32,
        reply: oneshot::Sender<Result<(i64, Vec<LeastUsedEmote>)>>,
    },
    ResolveViewerTwitchId {
        login: String,
        reply: oneshot::Sender<Result<Option<String>>>,
    },
    UsageCountsForUser {
        twitch_user_id: String,
        since_ms: Option<i64>,
        limit: u32,
        reply: oneshot::Sender<Result<(i64, Vec<EmoteUsageCount>)>>,
    },
    UsageCountsOfEmote {
        emote_id: String,
        since_ms: Option<i64>,
        limit: u32,
        reply: oneshot::Sender<Result<(i64, Vec<UserUsageCount>)>>,
    },
    UpsertEmoteMeaning {
        emote_id: String,
        appearance: String,
        meaning: Option<String>,
        usage: Option<String>,
        avoid: Option<String>,
        updated_at: i64,
        reply: oneshot::Sender<Result<()>>,
    },
    GetEmoteMeaning {
        emote_id: String,
        reply: oneshot::Sender<Result<Option<EmoteMeaningRow>>>,
    },
    ListEmoteMeaningsForIds {
        ids: Vec<String>,
        reply: oneshot::Sender<Result<Vec<EmoteMeaningRow>>>,
    },
    ListAllEmoteMeanings {
        reply: oneshot::Sender<Result<Vec<EmoteMeaningRow>>>,
    },
    ApplyGeneratedMeaning {
        meaning: GeneratedMeaning,
        reply: oneshot::Sender<Result<()>>,
    },
    ApplyMeaningEdit {
        emote_id: String,
        name: Option<String>,
        edits: Vec<(MeaningField, Option<String>)>,
        at: i64,
        reply: oneshot::Sender<Result<std::result::Result<(), MeaningEditError>>>,
    },
    UnlockMeaningField {
        emote_id: String,
        field: MeaningField,
        reply: oneshot::Sender<Result<bool>>,
    },
    PostWindowUsageCounts {
        filter: PostWindowFilter,
        reply: oneshot::Sender<Result<std::collections::HashMap<String, i64>>>,
    },
    PostWindowUsageCount {
        emote_id: String,
        filter: PostWindowFilter,
        reply: oneshot::Sender<Result<i64>>,
    },
    SamplePostWindowUsage {
        emote_id: String,
        filter: PostWindowFilter,
        limit: u32,
        reply: oneshot::Sender<Result<Vec<UsageSample>>>,
    },
    Close(oneshot::Sender<()>),
}

#[derive(Debug, Error)]
pub enum EmoteTrackerFinalizeError {
    #[error("emote tracker SQLite writer closed before the close command was accepted")]
    CloseCommandFailed,

    #[error("emote tracker SQLite writer closed before close acknowledgement")]
    CloseReplyFailed,

    #[error("failed to schedule emote tracker SQLite writer join")]
    JoinTaskFailed(#[source] tokio::task::JoinError),

    #[error("emote tracker SQLite writer thread panicked: {message}")]
    WriterPanicked { message: String },
}

struct WriterOwner {
    handle: Mutex<Option<thread::JoinHandle<()>>>,
}

impl Drop for WriterOwner {
    fn drop(&mut self) {
        // Normal runtime ownership takes the handle in `close_and_join`. If
        // composition unwinds before finalization, the last handle can still
        // synchronously confirm the named thread has terminated.
        if let Ok(mut handle) = self.handle.try_lock()
            && let Some(handle) = handle.take()
            && let Err(payload) = handle.join()
        {
            tracing::error!(
                panic = %panic_message(payload.as_ref()),
                "emote tracker SQLite writer thread panicked"
            );
        }
    }
}

/// Best-effort text of a thread panic payload (`&str` or `String` messages).
fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "non-string panic payload".to_owned())
}

#[derive(Clone)]
pub struct EmoteTrackerHandle {
    tx: Arc<mpsc::UnboundedSender<StoreCmd>>,
    writer: Arc<WriterOwner>,
    added: broadcast::Sender<EmoteAdded>,
}

impl EmoteTrackerHandle {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).wrap_err_with(|| {
                format!("create emote tracker DB parent dir {}", parent.display())
            })?;
        }

        let conn = Connection::open(path)
            .wrap_err_with(|| format!("open emote tracker DB at {}", path.display()))?;
        conn.busy_timeout(Duration::from_millis(5000))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
     PRAGMA foreign_keys = ON;",
        )?;
        migrate(&conn)?;

        let (tx, mut rx) = mpsc::unbounded_channel();

        let writer = thread::Builder::new()
            .name("emote-tracker-sqlite".into())
            .spawn(move || run_writer(conn, &mut rx))
            .wrap_err("spawn emote-tracker-sqlite thread")?;

        Ok(Self {
            tx: Arc::new(tx),
            writer: Arc::new(WriterOwner {
                handle: Mutex::new(Some(writer)),
            }),
            added: broadcast::channel(ADDED_CAPACITY).0,
        })
    }

    /// Subscribe to committed `add` set events. Publishing never blocks the
    /// ingest path.
    pub fn subscribe_added(&self) -> broadcast::Receiver<EmoteAdded> {
        self.added.subscribe()
    }

    #[expect(
        clippy::map_err_ignore,
        reason = "SendError only returns the unsent command and oneshot RecvError only means the reply sender dropped; both just mean the writer exited"
    )]
    async fn send<R>(
        &self,
        make_cmd: impl FnOnce(oneshot::Sender<Result<R>>) -> StoreCmd,
    ) -> Result<R> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(make_cmd(reply_tx))
            .map_err(|_| eyre::eyre!("emote tracker writer thread exited"))?;
        reply_rx
            .await
            .map_err(|_| eyre::eyre!("emote tracker writer dropped reply"))?
    }

    pub async fn upsert_emote(
        &self,
        emote_id: &str,
        name: &str,
        active: bool,
        updated_at: i64,
    ) -> Result<()> {
        let emote_id = emote_id.to_owned();
        let name = name.to_owned();
        self.send(|reply| StoreCmd::UpsertEmote {
            emote_id,
            name,
            active,
            updated_at,
            reply,
        })
        .await
    }

    /// Ensure global usage FK targets without making them active channel emotes.
    pub async fn ensure_global_emotes(
        &self,
        emotes: Vec<GlobalCatalogEmote>,
        updated_at: i64,
    ) -> Result<()> {
        self.send(|reply| StoreCmd::EnsureGlobalEmotes {
            emotes,
            updated_at,
            reply,
        })
        .await
    }

    pub async fn deactivate_emote(&self, emote_id: &str, updated_at: i64) -> Result<()> {
        let emote_id = emote_id.to_owned();
        self.send(|reply| StoreCmd::DeactivateEmote {
            emote_id,
            updated_at,
            reply,
        })
        .await
    }

    pub async fn insert_set_event(&self, event: NewSetEvent) -> Result<i64> {
        self.send(|reply| StoreCmd::InsertSetEvent { event, reply })
            .await
    }

    pub async fn insert_usage_events(&self, events: Vec<NewUsageEvent>) -> Result<()> {
        self.send(|reply| StoreCmd::InsertUsageEvents { events, reply })
            .await
    }

    pub async fn list_active_emotes(&self) -> Result<Vec<EmoteRow>> {
        self.send(|reply| StoreCmd::ListActiveEmotes { reply })
            .await
    }

    pub async fn get_emote(&self, emote_id: &str) -> Result<Option<EmoteRow>> {
        let emote_id = emote_id.to_owned();
        self.send(|reply| StoreCmd::GetEmote { emote_id, reply })
            .await
    }

    pub async fn resolve_active_name(&self, name: &str) -> Result<Option<EmoteRow>> {
        let name = name.to_owned();
        self.send(|reply| StoreCmd::ResolveActiveName { name, reply })
            .await
    }

    pub async fn apply_set_changes(&self, batch: SetChangeBatch) -> Result<()> {
        let added: Vec<EmoteAdded> = batch
            .events
            .iter()
            .filter(|e| e.kind == SetEventKind::Add)
            .filter_map(|e| {
                Some(EmoteAdded {
                    emote_id: e.emote_id.clone()?,
                    name: e.new_name.clone().unwrap_or_default(),
                })
            })
            .collect();
        self.send(|reply| StoreCmd::ApplySetChanges { batch, reply })
            .await?;
        for notice in added {
            // No subscriber (Emotes agent off) is fine.
            self.added.send(notice).ok();
        }
        Ok(())
    }

    pub async fn catalog_is_empty(&self) -> Result<bool> {
        self.send(|reply| StoreCmd::CatalogIsEmpty { reply }).await
    }

    pub async fn resolve_emote_query(&self, query: &str) -> Result<Option<EmoteRow>> {
        let query = query.to_owned();
        self.send(|reply| StoreCmd::ResolveEmoteQuery { query, reply })
            .await
    }

    pub async fn latest_lifecycle_event(&self, emote_id: &str) -> Result<Option<SetEventRow>> {
        let emote_id = emote_id.to_owned();
        self.send(|reply| StoreCmd::LatestLifecycleEvent { emote_id, reply })
            .await
    }

    pub async fn list_set_events(&self, filter: SetEventListFilter) -> Result<Vec<SetEventRow>> {
        self.send(|reply| StoreCmd::ListSetEvents { filter, reply })
            .await
    }

    pub async fn list_usage_events(
        &self,
        filter: UsageEventListFilter,
    ) -> Result<Vec<UsageEventRow>> {
        self.send(|reply| StoreCmd::ListUsageEvents { filter, reply })
            .await
    }

    /// Events matching `filter`, ignoring its cursor and limit.
    pub async fn count_usage_events(&self, filter: UsageEventListFilter) -> Result<u64> {
        self.send(|reply| StoreCmd::CountUsageEvents { filter, reply })
            .await
    }

    /// Top emotes by unflagged use count within a window.
    pub async fn top_usage_events(
        &self,
        since_ms: Option<i64>,
        limit: u32,
    ) -> Result<Vec<EmoteUsageCount>> {
        self.send(|reply| StoreCmd::TopUsageCounts {
            since_ms,
            limit,
            reply,
        })
        .await
    }

    /// Viewers ranked by unflagged emote uses across all emotes.
    pub async fn top_users(
        &self,
        since_ms: Option<i64>,
        limit: u32,
    ) -> Result<Vec<UserUsageCount>> {
        self.send(|reply| StoreCmd::TopUsers {
            since_ms,
            limit,
            reply,
        })
        .await
    }

    /// Active emotes least-used first, plus the count of never-used ones.
    pub async fn least_used_emotes(
        &self,
        since_ms: Option<i64>,
        limit: u32,
    ) -> Result<(i64, Vec<LeastUsedEmote>)> {
        self.send(|reply| StoreCmd::LeastUsedEmotes {
            since_ms,
            limit,
            reply,
        })
        .await
    }

    /// Resolve a viewer login to their stable Twitch user id (`None` if never seen).
    pub async fn resolve_viewer(&self, login: &str) -> Result<Option<String>> {
        let login = login.to_owned();
        self.send(|reply| StoreCmd::ResolveViewerTwitchId { login, reply })
            .await
    }

    /// Per-emote unflagged counts for one viewer plus total across all emotes.
    pub async fn usage_count_by_user(
        &self,
        twitch_user_id: &str,
        since_ms: Option<i64>,
        limit: u32,
    ) -> Result<(i64, Vec<EmoteUsageCount>)> {
        let twitch_user_id = twitch_user_id.to_owned();
        self.send(|reply| StoreCmd::UsageCountsForUser {
            twitch_user_id,
            since_ms,
            limit,
            reply,
        })
        .await
    }

    /// Total uses of one emote plus per-viewer ranking.
    pub async fn usage_count_by_emote(
        &self,
        emote_id: &str,
        since_ms: Option<i64>,
        limit: u32,
    ) -> Result<(i64, Vec<UserUsageCount>)> {
        let emote_id = emote_id.to_owned();
        self.send(|reply| StoreCmd::UsageCountsOfEmote {
            emote_id,
            since_ms,
            limit,
            reply,
        })
        .await
    }

    pub async fn upsert_emote_meaning(
        &self,
        emote_id: &str,
        appearance: &str,
        meaning: Option<&str>,
        usage: Option<&str>,
        avoid: Option<&str>,
        updated_at: i64,
    ) -> Result<()> {
        let emote_id = emote_id.to_owned();
        let appearance = appearance.to_owned();
        let meaning = meaning.map(str::to_owned);
        let usage = usage.map(str::to_owned);
        let avoid = avoid.map(str::to_owned);
        self.send(|reply| StoreCmd::UpsertEmoteMeaning {
            emote_id,
            appearance,
            meaning,
            usage,
            avoid,
            updated_at,
            reply,
        })
        .await
    }

    pub async fn get_emote_meaning(&self, emote_id: &str) -> Result<Option<EmoteMeaningRow>> {
        let emote_id = emote_id.to_owned();
        self.send(|reply| StoreCmd::GetEmoteMeaning { emote_id, reply })
            .await
    }

    pub async fn list_emote_meanings_for_ids(
        &self,
        ids: &[String],
    ) -> Result<Vec<EmoteMeaningRow>> {
        let ids = ids.to_vec();
        self.send(|reply| StoreCmd::ListEmoteMeaningsForIds { ids, reply })
            .await
    }

    pub async fn list_all_emote_meanings(&self) -> Result<Vec<EmoteMeaningRow>> {
        self.send(|reply| StoreCmd::ListAllEmoteMeanings { reply })
            .await
    }

    /// Write generator output; curated fields are left untouched.
    pub async fn apply_generated_meaning(&self, meaning: GeneratedMeaning) -> Result<()> {
        self.send(|reply| StoreCmd::ApplyGeneratedMeaning { meaning, reply })
            .await
    }

    /// Apply a mod's edits; every listed field becomes curated. The outer
    /// error is the writer being gone, the inner one a refused or failed
    /// write.
    pub async fn apply_meaning_edit(
        &self,
        emote_id: &str,
        name: Option<&str>,
        edits: Vec<(MeaningField, Option<String>)>,
        at: i64,
    ) -> Result<std::result::Result<(), MeaningEditError>> {
        let emote_id = emote_id.to_owned();
        let name = name.map(str::to_owned);
        self.send(|reply| StoreCmd::ApplyMeaningEdit {
            emote_id,
            name,
            edits,
            at,
            reply,
        })
        .await
    }

    /// Return one field to automation; `false` when no row exists.
    pub async fn unlock_meaning_field(&self, emote_id: &str, field: MeaningField) -> Result<bool> {
        let emote_id = emote_id.to_owned();
        self.send(|reply| StoreCmd::UnlockMeaningField {
            emote_id,
            field,
            reply,
        })
        .await
    }

    /// Post-window messages per emote id (see [`PostWindowFilter`]).
    pub async fn post_window_usage_counts(
        &self,
        filter: PostWindowFilter,
    ) -> Result<std::collections::HashMap<String, i64>> {
        self.send(|reply| StoreCmd::PostWindowUsageCounts { filter, reply })
            .await
    }

    /// Post-window message count for one emote.
    pub async fn post_window_usage_count(
        &self,
        emote_id: &str,
        filter: PostWindowFilter,
    ) -> Result<i64> {
        let emote_id = emote_id.to_owned();
        self.send(|reply| StoreCmd::PostWindowUsageCount {
            emote_id,
            filter,
            reply,
        })
        .await
    }

    /// Newest post-window messages using `emote_id`, newest first.
    pub async fn sample_post_window_usage(
        &self,
        emote_id: &str,
        filter: PostWindowFilter,
        limit: u32,
    ) -> Result<Vec<UsageSample>> {
        let emote_id = emote_id.to_owned();
        self.send(|reply| StoreCmd::SamplePostWindowUsage {
            emote_id,
            filter,
            limit,
            reply,
        })
        .await
    }

    /// Drain queued commands, stop the named SQLite writer, and synchronously
    /// join its thread. This operation is idempotent across cloned handles.
    pub async fn close_and_join(&self) -> Result<(), EmoteTrackerFinalizeError> {
        let mut writer = self.writer.handle.lock().await;
        if writer.is_none() {
            return Ok(());
        }

        let (close_tx, close_rx) = oneshot::channel();
        let command_result = self.tx.send(StoreCmd::Close(close_tx));
        #[expect(
            clippy::map_err_ignore,
            reason = "oneshot RecvError carries nothing beyond the dropped close acknowledgement"
        )]
        let close_result = match command_result {
            Ok(()) => close_rx
                .await
                .map_err(|_| EmoteTrackerFinalizeError::CloseReplyFailed),
            Err(_) => Err(EmoteTrackerFinalizeError::CloseCommandFailed),
        };

        // Even when command acknowledgement fails, take and join the retained
        // thread handle. Returning must not leave an application-owned writer
        // detached.
        #[expect(
            clippy::expect_used,
            reason = "the is_none early return above runs under the same held lock"
        )]
        let handle = writer
            .take()
            .expect("writer handle was present before close began");
        let join_result = tokio::task::spawn_blocking(move || handle.join())
            .await
            .map_err(EmoteTrackerFinalizeError::JoinTaskFailed)?;
        let join_result =
            join_result.map_err(|payload| EmoteTrackerFinalizeError::WriterPanicked {
                message: panic_message(payload.as_ref()),
            });

        close_result.and(join_result)
    }
}

fn run_writer(conn: Connection, rx: &mut mpsc::UnboundedReceiver<StoreCmd>) {
    while let Some(cmd) = rx.blocking_recv() {
        match cmd {
            StoreCmd::UpsertEmote {
                emote_id,
                name,
                active,
                updated_at,
                reply,
            } => {
                reply
                    .send(upsert_emote(&conn, &emote_id, &name, active, updated_at))
                    .ok();
            }
            StoreCmd::EnsureGlobalEmotes {
                emotes,
                updated_at,
                reply,
            } => {
                reply
                    .send(ensure_global_emotes(&conn, &emotes, updated_at))
                    .ok();
            }
            StoreCmd::DeactivateEmote {
                emote_id,
                updated_at,
                reply,
            } => {
                reply
                    .send(deactivate_emote(&conn, &emote_id, updated_at))
                    .ok();
            }
            StoreCmd::InsertSetEvent { event, reply } => {
                reply.send(insert_set_event(&conn, &event)).ok();
            }
            StoreCmd::InsertUsageEvents { events, reply } => {
                reply.send(insert_usage_events(&conn, &events)).ok();
            }
            StoreCmd::ListActiveEmotes { reply } => {
                reply.send(list_active_emotes(&conn)).ok();
            }
            StoreCmd::GetEmote { emote_id, reply } => {
                reply.send(get_emote(&conn, &emote_id)).ok();
            }
            StoreCmd::ResolveActiveName { name, reply } => {
                reply.send(resolve_active_name(&conn, &name)).ok();
            }
            StoreCmd::ApplySetChanges { batch, reply } => {
                reply.send(apply_set_changes(&conn, &batch)).ok();
            }
            StoreCmd::CatalogIsEmpty { reply } => {
                reply.send(catalog_is_empty(&conn)).ok();
            }
            StoreCmd::ResolveEmoteQuery { query, reply } => {
                reply
                    .send(super::lookup::resolve_emote_query(&conn, &query))
                    .ok();
            }
            StoreCmd::LatestLifecycleEvent { emote_id, reply } => {
                reply
                    .send(super::db::latest_lifecycle_event(&conn, &emote_id))
                    .ok();
            }
            StoreCmd::ListSetEvents { filter, reply } => {
                reply.send(list_set_events(&conn, &filter)).ok();
            }
            StoreCmd::ListUsageEvents { filter, reply } => {
                reply.send(list_usage_events(&conn, &filter)).ok();
            }
            StoreCmd::CountUsageEvents { filter, reply } => {
                reply.send(count_usage_events(&conn, &filter)).ok();
            }
            StoreCmd::TopUsageCounts {
                since_ms,
                limit,
                reply,
            } => {
                reply.send(top_usage_counts(&conn, since_ms, limit)).ok();
            }
            StoreCmd::TopUsers {
                since_ms,
                limit,
                reply,
            } => {
                reply.send(top_users_by_usage(&conn, since_ms, limit)).ok();
            }
            StoreCmd::LeastUsedEmotes {
                since_ms,
                limit,
                reply,
            } => {
                reply.send(least_used_emotes(&conn, since_ms, limit)).ok();
            }
            StoreCmd::ResolveViewerTwitchId { login, reply } => {
                reply.send(resolve_viewer_twitch_id(&conn, &login)).ok();
            }
            StoreCmd::UsageCountsForUser {
                twitch_user_id,
                since_ms,
                limit,
                reply,
            } => {
                reply
                    .send(usage_counts_for_user(
                        &conn,
                        &twitch_user_id,
                        since_ms,
                        limit,
                    ))
                    .ok();
            }
            StoreCmd::UsageCountsOfEmote {
                emote_id,
                since_ms,
                limit,
                reply,
            } => {
                reply
                    .send(usage_counts_of_emote(&conn, &emote_id, since_ms, limit))
                    .ok();
            }
            StoreCmd::UpsertEmoteMeaning {
                emote_id,
                appearance,
                meaning,
                usage,
                avoid,
                updated_at,
                reply,
            } => {
                reply
                    .send(upsert_emote_meaning(
                        &conn,
                        &emote_id,
                        &appearance,
                        meaning.as_deref(),
                        usage.as_deref(),
                        avoid.as_deref(),
                        updated_at,
                    ))
                    .ok();
            }
            StoreCmd::GetEmoteMeaning { emote_id, reply } => {
                reply.send(get_emote_meaning(&conn, &emote_id)).ok();
            }
            StoreCmd::ListEmoteMeaningsForIds { ids, reply } => {
                reply.send(list_emote_meanings_for_ids(&conn, &ids)).ok();
            }
            StoreCmd::ListAllEmoteMeanings { reply } => {
                reply.send(list_all_emote_meanings(&conn)).ok();
            }
            StoreCmd::ApplyGeneratedMeaning { meaning, reply } => {
                reply.send(apply_generated_meaning(&conn, &meaning)).ok();
            }
            StoreCmd::ApplyMeaningEdit {
                emote_id,
                name,
                edits,
                at,
                reply,
            } => {
                reply
                    .send(Ok(apply_meaning_edit(
                        &conn,
                        &emote_id,
                        name.as_deref(),
                        &edits,
                        at,
                    )))
                    .ok();
            }
            StoreCmd::UnlockMeaningField {
                emote_id,
                field,
                reply,
            } => {
                reply
                    .send(unlock_meaning_field(&conn, &emote_id, field))
                    .ok();
            }
            StoreCmd::PostWindowUsageCounts { filter, reply } => {
                reply.send(post_window_usage_counts(&conn, &filter)).ok();
            }
            StoreCmd::PostWindowUsageCount {
                emote_id,
                filter,
                reply,
            } => {
                reply
                    .send(post_window_usage_count(&conn, &emote_id, &filter))
                    .ok();
            }
            StoreCmd::SamplePostWindowUsage {
                emote_id,
                filter,
                limit,
                reply,
            } => {
                reply
                    .send(sample_post_window_usage(&conn, &emote_id, &filter, limit))
                    .ok();
            }
            StoreCmd::Close(reply) => {
                reply.send(()).ok();
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emote_tracker::{CatalogMutation, DB_FILENAME, SetEventKind, SetTenure, try_open};

    #[tokio::test]
    async fn close_and_join_retains_named_writer_ownership() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(DB_FILENAME);
        let handle = EmoteTrackerHandle::open(&path).unwrap();

        handle.upsert_emote("e1", "Kappa", true, 1).await.unwrap();
        handle
            .insert_usage_events(vec![NewUsageEvent {
                message_id: None,
                at: 1,
                emote_id: "e1".into(),
                twitch_user_id: "u1".into(),
                login: Some("alice".into()),
                flagged: false,
            }])
            .await
            .unwrap();
        handle.close_and_join().await.unwrap();

        assert!(handle.writer.handle.lock().await.is_none());
        assert!(
            handle
                .catalog_is_empty()
                .await
                .expect_err("closed writer must reject later work")
                .to_string()
                .contains("writer thread exited")
        );
        handle.close_and_join().await.unwrap();
    }

    #[tokio::test]
    async fn committed_add_publishes_background_generation_notice() {
        let dir = tempfile::tempdir().unwrap();
        let handle = EmoteTrackerHandle::open(&dir.path().join(DB_FILENAME)).unwrap();
        let mut added = handle.subscribe_added();
        handle
            .apply_set_changes(SetChangeBatch {
                updated_at: 10,
                mutations: vec![CatalogMutation::Upsert {
                    emote_id: "e1".into(),
                    name: "Kappa".into(),
                    active: true,
                }],
                events: vec![NewSetEvent {
                    at: 10,
                    kind: SetEventKind::Add,
                    emote_id: Some("e1".into()),
                    old_name: None,
                    new_name: Some("Kappa".into()),
                    actor_7tv_id: None,
                    actor_username: None,
                    actor_display_name: None,
                    gap_from: None,
                    gap_to: None,
                    requester_login: None,
                    requester_twitch_id: None,
                    via: None,
                    attribution_method: None,
                }],
            })
            .await
            .unwrap();
        let notice = tokio::time::timeout(Duration::from_secs(1), added.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(notice.emote_id, "e1");
        assert_eq!(notice.name, "Kappa");
    }

    #[tokio::test]
    async fn global_usage_gets_inactive_fk_target_without_add_event() {
        let dir = tempfile::tempdir().unwrap();
        let handle = EmoteTrackerHandle::open(&dir.path().join(DB_FILENAME)).unwrap();
        handle
            .ensure_global_emotes(
                vec![GlobalCatalogEmote {
                    id: "g1".into(),
                    name: "Global".into(),
                }],
                10,
            )
            .await
            .unwrap();
        let row = handle.get_emote("g1").await.unwrap().unwrap();
        assert!(!row.active, "globals must not enter Active Catalog");
        handle
            .insert_usage_events(vec![NewUsageEvent {
                message_id: None,
                at: 20,
                emote_id: "g1".into(),
                twitch_user_id: "u1".into(),
                login: Some("alice".into()),
                flagged: false,
            }])
            .await
            .unwrap();
        let events = handle
            .list_set_events(SetEventListFilter::default())
            .await
            .unwrap();
        assert!(events.is_empty(), "globals have no add Set Event");
    }

    #[test]
    fn try_open_returns_none_when_db_path_is_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(DB_FILENAME)).unwrap();
        assert!(try_open(dir.path()).is_none());
    }

    /// Seeds: emotes KEKW/e1 and Pepe/e2; unflagged use by alice(u1) x3 +
    /// bob(u2) x1 on e1 inside the window, an extra e1 use before the window,
    /// a flagged use (must never count), and one e2 use by alice.
    async fn seed_usage_fixture() -> (EmoteTrackerHandle, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let h = EmoteTrackerHandle::open(&dir.path().join(DB_FILENAME)).unwrap();
        h.upsert_emote("e1", "KEKW", true, 10).await.unwrap();
        h.upsert_emote("e2", "Pepe", true, 10).await.unwrap();
        let ev = |at: i64, emote: &str, uid: &str, login: &str, flagged: bool| NewUsageEvent {
            message_id: None,
            at,
            emote_id: emote.into(),
            twitch_user_id: uid.into(),
            login: Some(login.into()),
            flagged,
        };
        h.insert_usage_events(vec![
            ev(100, "e1", "u1", "Alice", false),
            ev(200, "e1", "u1", "alice", false),
            ev(300, "e1", "u1", "alice", false),
            ev(400, "e1", "u2", "bob", false),
            // Flagged bot spam — excluded from every count.
            ev(500, "e1", "u3", "spam-bot", true),
            e1_before_window(60),
            ev(150, "e2", "u1", "alice", false),
        ])
        .await
        .unwrap();
        (h, dir)
    }

    fn e1_before_window(at: i64) -> NewUsageEvent {
        NewUsageEvent {
            message_id: None,
            at,
            emote_id: "e1".into(),
            twitch_user_id: "u9".into(),
            login: Some("early".into()),
            flagged: false,
        }
    }

    #[tokio::test]
    async fn top_usage_events_ranks_counts_and_respects_window() {
        let (h, _dir) = seed_usage_fixture().await;
        // Window at 100 excludes the pre-window event but keeps all else.
        let top = h.top_usage_events(Some(100), 20).await.unwrap();
        assert_eq!(top.len(), 2);
        assert_eq!(top[0].name, "KEKW");
        assert_eq!(top[0].count, 4); // 3x alice + bob, not flagged, not early
        assert_eq!(top[0].last_used_at, 400);
        assert_eq!(top[1].name, "Pepe");
        // Unbounded window must also pick up the early event.
        let all = h.top_usage_events(None, 20).await.unwrap();
        assert_eq!(all[0].count, 5);
        // Cap truncates the ranking.
        let capped = h.top_usage_events(None, 1).await.unwrap();
        assert_eq!(capped.len(), 1);
        // Dashboard pagination total: flagged rows excluded, emote filter applied.
        let count = |emote_id: Option<&str>| UsageEventListFilter {
            emote_id: emote_id.map(Into::into),
            ..Default::default()
        };
        assert_eq!(h.count_usage_events(count(None)).await.unwrap(), 6);
        assert_eq!(h.count_usage_events(count(Some("e1"))).await.unwrap(), 5);
    }

    #[tokio::test]
    async fn usage_count_by_user_filters_and_sums() {
        let (h, _dir) = seed_usage_fixture().await;
        // Login resolution is case-insensitive.
        let uid = h.resolve_viewer("ALICE").await.unwrap().unwrap();
        assert_eq!(uid, "u1");
        assert!(h.resolve_viewer("never-seen").await.unwrap().is_none());

        let (total, per_emote) = h.usage_count_by_user(&uid, Some(100), 20).await.unwrap();
        assert_eq!(total, 4); // 3x KEKW + Pepe; flags excluded
        assert_eq!(per_emote.len(), 2);
        assert_eq!(per_emote[0].name, "KEKW");
        assert_eq!(per_emote[0].count, 3);
    }

    #[tokio::test]
    async fn usage_count_by_emote_ranks_viewers_within_window() {
        let (h, _dir) = seed_usage_fixture().await;
        let (total, users) = h.usage_count_by_emote("e1", Some(100), 20).await.unwrap();
        assert_eq!(total, 4);
        assert_eq!(users.len(), 2);
        assert_eq!(users[0].twitch_user_id, "u1");
        assert_eq!(users[0].login.as_deref(), Some("alice"));
        assert_eq!(users[0].count, 3);
        assert_eq!(users[1].twitch_user_id, "u2");
        assert!(!users.iter().any(|u| u.twitch_user_id == "u3"));
    }

    /// Lifecycle row with only the fields these tests vary.
    fn set_ev(
        at: i64,
        kind: SetEventKind,
        emote_id: &str,
        old_name: Option<&str>,
        new_name: Option<&str>,
        actor: Option<&str>,
        requester: Option<&str>,
    ) -> NewSetEvent {
        NewSetEvent {
            at,
            kind,
            emote_id: Some(emote_id.into()),
            old_name: old_name.map(Into::into),
            new_name: new_name.map(Into::into),
            actor_7tv_id: None,
            actor_username: actor.map(Into::into),
            actor_display_name: None,
            gap_from: None,
            gap_to: None,
            requester_login: requester.map(Into::into),
            requester_twitch_id: None,
            via: requester.map(|_| "potatbotat".into()),
            attribution_method: None,
        }
    }

    #[tokio::test]
    async fn top_users_sums_across_emotes_and_skips_flagged() {
        let (h, _dir) = seed_usage_fixture().await;
        let users = h.top_users(None, 20).await.unwrap();
        // alice: 3x KEKW + 1x Pepe; label is her newest login, not "Alice".
        assert_eq!(users[0].twitch_user_id, "u1");
        assert_eq!(users[0].count, 4);
        assert_eq!(users[0].login.as_deref(), Some("alice"));
        assert!(!users.iter().any(|u| u.twitch_user_id == "u3"));
        // Window drops the pre-window viewer entirely.
        let windowed = h.top_users(Some(100), 20).await.unwrap();
        assert!(!windowed.iter().any(|u| u.twitch_user_id == "u9"));
    }

    #[tokio::test]
    async fn least_used_ranks_unused_first_and_reports_tenure() {
        let (h, _dir) = seed_usage_fixture().await;
        h.upsert_emote("e3", "Dead", true, 10).await.unwrap();
        h.upsert_emote("e4", "Gone", false, 10).await.unwrap();
        for ev in [
            set_ev(
                5,
                SetEventKind::Bootstrap,
                "e1",
                None,
                Some("KEKW"),
                None,
                None,
            ),
            set_ev(
                5,
                SetEventKind::Bootstrap,
                "e2",
                None,
                Some("Pepe"),
                None,
                None,
            ),
            set_ev(50, SetEventKind::Add, "e3", None, Some("Dead"), None, None),
        ] {
            h.insert_set_event(ev).await.unwrap();
        }
        let (unused, rows) = h.least_used_emotes(None, 20).await.unwrap();
        assert_eq!(unused, 1);
        // Inactive emotes are not "unused", they are gone.
        assert_eq!(
            rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            ["Dead", "Pepe", "KEKW"]
        );
        assert_eq!(rows[0].count, 0);
        assert_eq!(rows[0].last_used_at, None);
        // No actor or requester: a snapshot-diff add, so its time is approximate.
        assert_eq!(
            rows[0].tenure,
            Some(SetTenure::Added {
                at: 50,
                approximate: true
            })
        );
        assert_eq!(rows[1].tenure, Some(SetTenure::TrackingStart));
        // Windowed: KEKW's pre-window use no longer counts, Pepe's still does.
        let (_, windowed) = h.least_used_emotes(Some(100), 20).await.unwrap();
        assert_eq!(windowed[2].count, 4);
    }

    #[tokio::test]
    async fn least_used_breaks_zero_use_ties_by_tenure() {
        let dir = tempfile::tempdir().unwrap();
        let h = EmoteTrackerHandle::open(&dir.path().join(DB_FILENAME)).unwrap();
        // Alphabetical order would put the brand-new "AAAA" first.
        for (id, name) in [("n1", "AAAA"), ("o1", "Old"), ("b1", "Zzz")] {
            h.upsert_emote(id, name, true, 10).await.unwrap();
        }
        for ev in [
            set_ev(
                900,
                SetEventKind::Add,
                "n1",
                None,
                Some("AAAA"),
                Some("chef"),
                None,
            ),
            set_ev(
                100,
                SetEventKind::Add,
                "o1",
                None,
                Some("Old"),
                Some("chef"),
                None,
            ),
            set_ev(
                5,
                SetEventKind::Bootstrap,
                "b1",
                None,
                Some("Zzz"),
                None,
                None,
            ),
        ] {
            h.insert_set_event(ev).await.unwrap();
        }
        let (unused, rows) = h.least_used_emotes(None, 20).await.unwrap();
        assert_eq!(unused, 3);
        assert_eq!(
            rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            ["Zzz", "Old", "AAAA"]
        );
        assert_eq!(
            rows[1].tenure,
            Some(SetTenure::Added {
                at: 100,
                approximate: false
            })
        );
    }

    #[tokio::test]
    async fn usage_counts_mark_removed_emotes_inactive() {
        let (h, _dir) = seed_usage_fixture().await;
        h.deactivate_emote("e2", 20).await.unwrap();
        let top = h.top_usage_events(None, 20).await.unwrap();
        assert!(top.iter().find(|r| r.name == "KEKW").unwrap().active);
        assert!(!top.iter().find(|r| r.name == "Pepe").unwrap().active);
        let (_, per_emote) = h.usage_count_by_user("u1", None, 20).await.unwrap();
        assert!(!per_emote.iter().find(|r| r.name == "Pepe").unwrap().active);
    }

    #[tokio::test]
    async fn set_events_filter_lifecycle_and_user() {
        let (h, _dir) = seed_usage_fixture().await;
        for ev in [
            set_ev(
                5,
                SetEventKind::Bootstrap,
                "e1",
                None,
                Some("KEKW"),
                None,
                None,
            ),
            set_ev(
                60,
                SetEventKind::Add,
                "e2",
                None,
                Some("Pepe"),
                Some("potat"),
                Some("alice"),
            ),
            set_ev(
                70,
                SetEventKind::Remove,
                "e1",
                Some("KEKW"),
                None,
                Some("chef"),
                None,
            ),
        ] {
            h.insert_set_event(ev).await.unwrap();
        }
        let list = |user: Option<&str>| SetEventListFilter {
            lifecycle_only: true,
            user: user.map(Into::into),
            limit: 20,
            ..Default::default()
        };
        let all = h.list_set_events(list(None)).await.unwrap();
        assert_eq!(all.len(), 2, "bootstrap must be dropped");
        let by_requester = h.list_set_events(list(Some("ALICE"))).await.unwrap();
        assert_eq!(by_requester.len(), 1);
        assert_eq!(by_requester[0].kind, SetEventKind::Add);
        let by_actor = h.list_set_events(list(Some("Chef"))).await.unwrap();
        assert_eq!(by_actor.len(), 1);
        assert_eq!(by_actor[0].kind, SetEventKind::Remove);
    }

    #[tokio::test]
    async fn set_events_match_requester_twitch_id_and_swapped_versions() {
        let (h, _dir) = seed_usage_fixture().await;
        let mut add = set_ev(
            60,
            SetEventKind::Add,
            "e2",
            None,
            Some("KEKW"),
            None,
            Some("alice"),
        );
        add.requester_twitch_id = Some("u1".into());
        // Version swap: the old KEKW lived under id e1.
        let remove = set_ev(
            50,
            SetEventKind::Remove,
            "e1",
            Some("KEKW"),
            None,
            None,
            None,
        );
        h.insert_set_event(add).await.unwrap();
        h.insert_set_event(remove).await.unwrap();

        let by_id = h
            .list_set_events(SetEventListFilter {
                user: Some("u1".into()),
                limit: 20,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(by_id.len(), 1);

        let filter = |name: Option<&str>| SetEventListFilter {
            emote_id: Some("e2".into()),
            emote_name: name.map(Into::into),
            limit: 20,
            ..Default::default()
        };
        assert_eq!(h.list_set_events(filter(None)).await.unwrap().len(), 1);
        assert_eq!(
            h.list_set_events(filter(Some("KEKW"))).await.unwrap().len(),
            2
        );
    }
}
