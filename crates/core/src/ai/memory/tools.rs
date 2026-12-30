//! Tool args + definitions for the v2 chat-turn and dreamer loops.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;

use llm::{ToolCall, ToolDefinition, ToolExecutor, ToolResultMessage};

use crate::ai::memory::inject::{FenceLabel, fence_block};
use crate::ai::memory::sanitize::{
    PathError, SlugError, WritePath, check_body, parse_read_path, parse_write_path,
    validate_scratch_slug, write_path_to_kind,
};
use crate::ai::memory::store::{MemoryStore, UserIdentity, WriteError};
use crate::ai::memory::types::{FileKind, Role};
use crate::ai::memory::writer::{SheetState, Target, Writer};
use crate::pronouns::PronounsClient;

/// User-facing wording for this module (tool results the model reads).
pub mod msg {
    use std::fmt::Display;

    /// Canonical LLM string for Stable Slug charset / length / date failures.
    pub const INVALID_SLUG: &str = "invalid_slug: slug must be lowercase a-z, 0-9, and dashes, up to 64 chars, and must not end in a -YYYY-MM-DD date suffix";
    pub const RESERVED_SLUG: &str = "reserved_slug: that slug name is reserved";
    /// Operational failures stay in the log (ADR-0012 rule 3): the chain names
    /// data-dir paths, and the model speaks in public chat.
    pub const IO_ERROR: &str = "io_error: the memory store could not be accessed, try again later";
    pub const SCRATCH_FULL: &str =
        "scratch_full: the maximum number of scratch files already exists";
    pub const NOT_OWNER: &str =
        "permission_denied: regulars may only overwrite or delete scratch files they created";
    pub const NOT_YOURS: &str =
        "permission_denied: this note belongs to someone else, leave it as it is";
    pub const DENY_PROACTIVE: &str = "nobody asked you, so SOUL.md and LORE.md stay as they are";
    pub const DENY_NEW_SHEET: &str = "you can only update user files that already exist";
    pub const DENY_SOUL: &str = "SOUL.md is rewritten only by the daily dreamer ritual";
    pub const DENY_LORE: &str = "editing LORE.md requires moderator or higher";
    pub const DENY_OTHER_USER: &str = "regulars may only edit their own user memory file";
    pub const INVALID_ARGUMENTS: &str = "invalid_arguments: could not parse the tool arguments";
    pub const INVALID_WRITE_PATH: &str =
        "invalid_path: path must be SOUL.md, LORE.md, or users/<numeric-id>.md";
    pub const INVALID_READ_PATH: &str =
        "invalid_path: path must be LORE.md, users/<numeric-id>.md, or scratch/<slug>.md";
    pub const INVALID_BODY: &str = "invalid_body: body contains a reserved marker (frontmatter fence, path header, or carriage return)";
    pub const WRITE_QUOTA_EXHAUSTED: &str =
        "write_quota_exhausted: the write limit for this turn is used up";
    pub const UNKNOWN_TOOL: &str = "unknown_tool: no memory tool with that name";
    pub const SHEET_GONE: &str = "sheet_deleted: this memory file was deleted while you were working. Do not write it again.";

    pub const WATCHLIST_NOT_LOADED: &str = "sheet_not_loaded: the Watchlist exists but was not in your prompt, and a write replaces all of it. Leave it for a later run.";

    // Name both numbers: without them the model can only blind-guess how
    // much to trim, and it tends to over-trim (drop facts) to be safe.
    pub fn file_full(actual: impl Display, limit: impl Display) -> String {
        format!(
            "file_full: the file is {actual} bytes with frontmatter, cap is {limit}. \
             Rewrite it under the cap without dropping facts you can compress instead."
        )
    }

    pub fn watchlist_full(actual: impl Display, available: impl Display) -> String {
        format!(
            "file_full: the Watchlist text is {actual} bytes, {available} are available. \
             Shorten it and write it again; nothing was changed."
        )
    }

    pub fn invalid_field(field: impl Display) -> String {
        format!("invalid_field: {field} must be a single line")
    }

    pub fn permission_denied(reason: impl Display) -> String {
        format!("permission_denied: {reason}")
    }

    pub fn unknown_user_id(user_id: impl Display) -> String {
        format!(
            "unknown_user_id: {user_id} has no memory file and is not a Twitch id from this turn. \
             Never invent a user id; write only to ids you were given."
        )
    }

    pub fn sheet_not_loaded(user_id: impl Display) -> String {
        format!(
            "sheet_not_loaded: users/{user_id}.md exists but its body was not in your prompt, \
             and write_file replaces the whole file. Leave it for a later run."
        )
    }

    pub fn not_in_index(path: impl Display, listed: impl Display) -> String {
        format!("invalid_path: {path} is not in this turn's memory index. Readable paths: {listed}")
    }
}

fn map_slug_err(err: SlugError) -> String {
    match err {
        SlugError::Invalid => msg::INVALID_SLUG.into(),
        SlugError::Reserved => msg::RESERVED_SLUG.into(),
    }
}

fn map_write_err(err: WriteError, kind: &FileKind, writer: &Writer) -> String {
    match err {
        WriteError::Full { limit, actual } => msg::file_full(actual, limit),
        WriteError::WatchlistFull { available, actual } => msg::watchlist_full(actual, available),
        WriteError::ScratchFull => msg::SCRATCH_FULL.into(),
        WriteError::InvalidSlug => msg::INVALID_SLUG.into(),
        WriteError::ReservedSlug => msg::RESERVED_SLUG.into(),
        // Whoever made this note, "you created it" does not help here.
        WriteError::NotOwner if kind.has_watchlist_name() => msg::NOT_YOURS.into(),
        WriteError::NotOwner => match writer {
            Writer::Viewer {
                role: Role::Regular,
                ..
            } => msg::NOT_OWNER.into(),
            Writer::Viewer { .. } | Writer::Dreamer | Writer::Aurora { .. } => {
                msg::NOT_YOURS.into()
            }
        },
        WriteError::Gone => msg::SHEET_GONE.into(),
        // Only the dashboard sets identity overrides; kept for exhaustiveness.
        WriteError::InvalidField { field } => msg::invalid_field(field),
        WriteError::Io(error) => {
            tracing::error!(?error, "memory tool write failed");
            msg::IO_ERROR.into()
        }
    }
}

// ---------------------------------------------------------------------------
// Arg structs
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WriteFileArgs {
    pub path: String,
    pub body: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WriteScratchArgs {
    pub slug: String,
    pub body: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DeleteScratchArgs {
    pub slug: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadMemoryArgs {
    pub path: String,
}

// ---------------------------------------------------------------------------
// Tool definitions
// ---------------------------------------------------------------------------

pub fn chat_turn_tools() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition::derived::<WriteFileArgs>(
            "write_file",
            "Überschreib eine Memory-Datei (SOUL.md, LORE.md oder users/<id>.md). body ist der komplette neue Fließtext, kein Diff; das Frontmatter macht der Store. Rechte hängen an der Rolle der sprechenden Person.",
        ),
        ToolDefinition::derived::<WriteScratchArgs>(
            "write_scratch",
            "Leg eine Scratch-Datei unter scratch/<slug>.md an oder überschreib sie. slug ist klein a–z, 0–9 und Bindestriche, maximal 64 Zeichen.",
        ),
        ToolDefinition::derived::<DeleteScratchArgs>(
            "delete_scratch",
            "Lösch eine Scratch-Datei. Regulars dürfen nur Scratch-Dateien löschen, die sie selbst angelegt haben.",
        ),
    ]
}

/// Grok's tools: `read_memory` only. Grok gets a paths-only manifest instead of
/// injected bodies, so it needs a way to pull one; Aurora already has every body
/// in her prompt and would only burn a round-trip. Memory is read-only for grok
/// — writes belong to Aurora and the dreamer.
pub fn grok_chat_turn_tools() -> Vec<ToolDefinition> {
    vec![ToolDefinition::derived::<ReadMemoryArgs>(
        "read_memory",
        "Lies eine Memory-Datei aus dem Memory-Index dieses Turns. path ist ein exakter Pfad aus diesem Index (LORE.md, users/<id>.md oder scratch/<slug>.md). Gibt den Body als Fence zurück. Pfade außerhalb des Index werden abgelehnt.",
    )]
}

pub fn dreamer_tools() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition::derived::<WriteFileArgs>(
            "write_file",
            "Überschreib SOUL.md / LORE.md / users/<id>.md.",
        ),
        ToolDefinition::derived::<WriteScratchArgs>(
            "write_scratch",
            "Überschreib scratch/<slug>.md.",
        ),
        ToolDefinition::derived::<DeleteScratchArgs>(
            "delete_scratch",
            "Lösch eine veraltete Scratch-Datei.",
        ),
    ]
}

// ---------------------------------------------------------------------------
// MemoryExecutor
// ---------------------------------------------------------------------------

pub struct MemoryExecutorOpts {
    pub store: MemoryStore,
    pub writer: Writer,
    /// Maximum write-class tool calls (write_file, write_scratch, delete_scratch)
    /// per turn.
    pub max_writes_per_turn: usize,
    /// Paths `read_memory` may serve, from the turn's memory manifest. Empty for
    /// Aurora turns, which have no `read_memory` tool registered at all.
    pub readable_paths: BTreeSet<String>,
    /// Nonce for fencing `read_memory` results. Same nonce as the turn's
    /// injected blocks so the model sees one consistent fence scheme.
    pub inject_nonce: String,
    /// `user_id -> (login, display_name)` for everyone in this run's chat,
    /// speaker included. They may get a new sheet, and a write to one stamps
    /// the identity: a sheet born nameless stays that way, since every later
    /// write only ever preserves.
    pub known_identities: HashMap<String, (String, String)>,
    /// Pronouns lookup, consulted only when a write resolves the subject's
    /// login. `None` (dreamer, tests) skips the lookup and preserves whatever
    /// is on disk.
    pub pronouns: Option<Arc<PronounsClient>>,
    /// User ids that had a sheet when this run read Memory. One that is gone by
    /// the time of the write was forgotten and stays gone.
    pub existing_sheets: BTreeSet<String>,
    /// Existing sheets whose body did not fit the prompt. `write_file`
    /// replaces the whole body, so these are refused for the run.
    pub unseen_sheets: BTreeSet<String>,
    /// There is a Watchlist, but the prompt does not show it.
    pub unseen_watchlist: bool,
}

/// Runs the memory tools of one Turn or Ritual, as its [`Writer`].
pub struct MemoryExecutor {
    opts: MemoryExecutorOpts,
    write_count: AtomicUsize,
    /// Writes that reached the disk. `write_count` also counts rejected ones.
    applied: AtomicUsize,
}

impl MemoryExecutor {
    pub fn new(opts: MemoryExecutorOpts) -> Self {
        Self {
            opts,
            write_count: AtomicUsize::new(0),
            applied: AtomicUsize::new(0),
        }
    }

    /// Writes and deletes this run has applied.
    pub fn writes(&self) -> usize {
        self.applied.load(Ordering::SeqCst)
    }

    fn sheet_state(&self, user_id: &str) -> SheetState {
        if self.opts.unseen_sheets.contains(user_id) {
            SheetState::NotShown
        } else if self.opts.existing_sheets.contains(user_id) {
            SheetState::Existing
        } else if self.opts.known_identities.contains_key(user_id) {
            SheetState::New
        } else {
            SheetState::Unknown
        }
    }

    /// Attempt to consume one write from the per-turn quota.
    /// Returns `true` if the write is allowed, `false` when the quota is
    /// already exhausted.
    fn try_consume_write_quota(&self) -> bool {
        // fetch_add returns the *previous* value before the increment.
        let used = self.write_count.fetch_add(1, Ordering::SeqCst);
        if used >= self.opts.max_writes_per_turn {
            // Undo the spurious increment so the counter doesn't overflow on
            // repeated exhausted calls.
            self.write_count
                .store(self.opts.max_writes_per_turn, Ordering::SeqCst);
            false
        } else {
            true
        }
    }

    /// The tool result for a store call that took a quota slot.
    fn finish_write(&self, kind: &FileKind, result: Result<(), WriteError>) -> String {
        match result {
            Ok(()) => {
                self.applied.fetch_add(1, Ordering::SeqCst);
                if let Writer::Aurora { turn_id } = &self.opts.writer {
                    // Nobody asked for it, so it must be possible to trace.
                    tracing::info!(
                        memory.kind = kind.metric_label(),
                        ai.turn.session_id = %turn_id,
                        "Aurora changed a memory file in a Proactive Turn"
                    );
                }
                "ok".into()
            }
            Err(e) => {
                if matches!(e, WriteError::NotOwner | WriteError::Gone) {
                    // A denied write is not a write: hand the quota slot back.
                    self.write_count.fetch_sub(1, Ordering::SeqCst);
                }
                map_write_err(e, kind, &self.opts.writer)
            }
        }
    }

    async fn handle_write_file(&self, call: &ToolCall) -> String {
        let args: WriteFileArgs = match call.parse_args() {
            Ok(a) => a,
            Err(_) => return msg::INVALID_ARGUMENTS.into(),
        };
        let path = match parse_write_path(&args.path) {
            Ok(p) => p,
            Err(PathError) => return msg::INVALID_WRITE_PATH.into(),
        };
        let target = match &path {
            WritePath::Soul => Target::Soul,
            WritePath::Lore => Target::Lore,
            WritePath::User { user_id } => Target::Sheet {
                user_id,
                state: self.sheet_state(user_id),
            },
        };
        let condition = match self.opts.writer.may_write(target) {
            Ok(condition) => condition,
            Err(denied) => return denied,
        };
        if check_body(&args.body).is_err() {
            return msg::INVALID_BODY.into();
        }
        if !self.try_consume_write_quota() {
            return msg::WRITE_QUOTA_EXHAUSTED.into();
        }

        let kind = write_path_to_kind(path);
        // Identity for the sheet's *subject*. `None` for someone who is not in
        // this run's chat, which lets the store preserve disk.
        let (login, display) = match &kind {
            FileKind::User { user_id } => self
                .opts
                .known_identities
                .get(user_id)
                .map(|(login, display)| (login.as_str(), display.as_str()))
                .unzip(),
            _ => (None, None),
        };
        // Only ask the pronouns service when we actually resolved a login, so
        // the call rides along with the (rare) writes rather than every turn.
        // Unreachable service or unset pronouns → `None` → prior value kept.
        let pronouns = match (&self.opts.pronouns, login) {
            (Some(client), Some(login)) => client.lookup(login).await,
            _ => None,
        };
        let ident = UserIdentity {
            username: login,
            display_name: display,
            pronouns: pronouns.as_deref(),
        };
        self.finish_write(
            &kind,
            self.opts
                .store
                .write_if(&kind, &args.body, ident, condition)
                .await,
        )
    }

    async fn handle_write_scratch(&self, call: &ToolCall) -> String {
        let args: WriteScratchArgs = match call.parse_args() {
            Ok(a) => a,
            Err(_) => return msg::INVALID_ARGUMENTS.into(),
        };
        // Same predicate the store enforces — checked here only so invalid
        // slugs do not burn write quota before the store rejects them.
        if let Err(e) = validate_scratch_slug(&args.slug) {
            return map_slug_err(e);
        }
        if check_body(&args.body).is_err() {
            return msg::INVALID_BODY.into();
        }
        let condition = match self.opts.writer.may_write(Writer::scratch_target(
            &args.slug,
            self.opts.unseen_watchlist,
        )) {
            Ok(condition) => condition,
            Err(denied) => return denied,
        };
        if !self.try_consume_write_quota() {
            return msg::WRITE_QUOTA_EXHAUSTED.into();
        }

        let kind = FileKind::Scratch { slug: args.slug };
        let creator = Some(self.opts.writer.id());
        self.finish_write(
            &kind,
            self.opts
                .store
                .write_scratch_if(&kind, &args.body, creator, condition)
                .await,
        )
    }

    async fn handle_delete_scratch(&self, call: &ToolCall) -> String {
        let args: DeleteScratchArgs = match call.parse_args() {
            Ok(a) => a,
            Err(_) => return msg::INVALID_ARGUMENTS.into(),
        };
        if let Err(e) = validate_scratch_slug(&args.slug) {
            return map_slug_err(e);
        }
        let condition = match self.opts.writer.may_write(Writer::scratch_target(
            &args.slug,
            self.opts.unseen_watchlist,
        )) {
            Ok(condition) => condition,
            Err(denied) => return denied,
        };
        if !self.try_consume_write_quota() {
            return msg::WRITE_QUOTA_EXHAUSTED.into();
        }

        let kind = FileKind::Scratch {
            slug: args.slug.clone(),
        };
        self.finish_write(
            &kind,
            self.opts
                .store
                .delete_scratch_if(&args.slug, condition)
                .await,
        )
    }

    async fn handle_read_memory(&self, call: &ToolCall) -> String {
        let args: ReadMemoryArgs = match call.parse_args() {
            Ok(a) => a,
            Err(_) => return msg::INVALID_ARGUMENTS.into(),
        };
        // Authorization is the manifest, not the parser: a well-formed path the
        // manifest never listed is refused before the store is touched.
        if !self.opts.readable_paths.contains(&args.path) {
            let listed = self
                .opts
                .readable_paths
                .iter()
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            return msg::not_in_index(&args.path, listed);
        }
        let kind = match parse_read_path(&args.path) {
            Ok(k) => k,
            Err(PathError) => return msg::INVALID_READ_PATH.into(),
        };
        let file = match self.opts.store.read_kind(&kind).await {
            Ok(f) => f,
            Err(error) => {
                tracing::error!(?error, path = %args.path, "read_memory failed");
                return msg::IO_ERROR.into();
            }
        };
        let label = match &kind {
            FileKind::Soul => FenceLabel::Soul,
            FileKind::Lore => FenceLabel::Lore,
            FileKind::User { user_id } => FenceLabel::User {
                id: user_id,
                login: file.frontmatter.username.as_deref(),
                display_name: file.frontmatter.display_name.as_deref(),
                pronouns: file.frontmatter.pronouns.as_deref(),
            },
            FileKind::Scratch { slug } => FenceLabel::Scratch {
                slug,
                updated: crate::util::to_berlin(file.frontmatter.updated_at).date(),
            },
        };
        let body = crate::ai::memory::inject::body_with_links(&file.frontmatter, &file.body);
        fence_block(label, &self.opts.inject_nonce, &body)
    }
}

#[async_trait]
impl ToolExecutor for MemoryExecutor {
    async fn execute(&self, call: &ToolCall) -> ToolResultMessage {
        let content = match call.name.as_str() {
            "write_file" => self.handle_write_file(call).await,
            "write_scratch" => self.handle_write_scratch(call).await,
            "delete_scratch" => self.handle_delete_scratch(call).await,
            "read_memory" => self.handle_read_memory(call).await,
            _ => msg::UNKNOWN_TOOL.to_string(),
        };
        ToolResultMessage::for_call(call, content)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod schema_tests {
    use super::*;

    #[test]
    fn grok_tools_are_read_only() {
        let names: Vec<_> = grok_chat_turn_tools().into_iter().map(|t| t.name).collect();
        assert_eq!(names, vec!["read_memory"]);
    }
}

#[cfg(test)]
mod exec_tests {
    use std::sync::Arc;

    use super::*;
    use crate::ai::memory::store::MemoryStore;
    use crate::ai::memory::types::{Role, WATCHLIST_SLUG};
    use crate::settings::Settings;

    fn test_handle() -> crate::settings::SettingsHandle {
        crate::settings::SettingsHandle::from_settings(Settings::compiled_defaults())
    }

    fn call(name: &str, args: serde_json::Value) -> ToolCall {
        ToolCall {
            id: name.into(),
            name: name.into(),
            arguments: args,
            arguments_parse_error: None,
        }
    }

    fn viewer(user_id: &str, role: Role) -> Writer {
        Writer::Viewer {
            user_id: user_id.into(),
            role,
        }
    }

    async fn make_executor(role: Role, store: MemoryStore, max_writes: usize) -> MemoryExecutor {
        let existing_sheets = store.list_user_ids().await.unwrap();
        MemoryExecutor::new(MemoryExecutorOpts {
            store,
            writer: viewer("12345", role),
            max_writes_per_turn: max_writes,
            readable_paths: Default::default(),
            inject_nonce: "n0".into(),
            known_identities: HashMap::from([(
                "12345".to_string(),
                ("alice".to_string(), "Alice".to_string()),
            )]),
            pronouns: None,
            existing_sheets,
            unseen_sheets: BTreeSet::new(),
            unseen_watchlist: false,
        })
    }

    /// `speakers`: `(user id, login)` from the transcript.
    async fn make_dreamer(
        store: &MemoryStore,
        speakers: &[(&str, &str)],
        unseen: &[&str],
    ) -> MemoryExecutor {
        MemoryExecutor::new(MemoryExecutorOpts {
            store: store.clone(),
            writer: Writer::Dreamer,
            max_writes_per_turn: 32,
            readable_paths: BTreeSet::new(),
            inject_nonce: String::new(),
            known_identities: speakers
                .iter()
                .map(|(id, login)| (id.to_string(), (login.to_string(), String::new())))
                .collect(),
            pronouns: None,
            existing_sheets: store.list_user_ids().await.unwrap(),
            unseen_sheets: unseen.iter().map(ToString::to_string).collect(),
            unseen_watchlist: false,
        })
    }

    #[tokio::test]
    async fn mod_write_to_third_party_sheet_stamps_identity_from_chat_history() {
        let dir = tempfile::tempdir().unwrap();
        let store = MemoryStore::open(dir.path(), test_handle()).await.unwrap();
        let exec = MemoryExecutor::new(MemoryExecutorOpts {
            store: store.clone(),
            writer: viewer("12345", Role::Moderator),
            max_writes_per_turn: 8,
            readable_paths: Default::default(),
            inject_nonce: "n0".into(),
            pronouns: None,
            known_identities: HashMap::from([(
                "99".to_string(),
                ("bobby".to_string(), "BobbyTables".to_string()),
            )]),
            existing_sheets: BTreeSet::new(),
            unseen_sheets: BTreeSet::new(),
            unseen_watchlist: false,
        });
        let r = exec
            .execute(&call(
                "write_file",
                serde_json::json!({"path": "users/99.md", "body": "hi"}),
            ))
            .await;
        assert_eq!(r.content, "ok");
        let mf = store
            .read_kind(&FileKind::User {
                user_id: "99".into(),
            })
            .await
            .unwrap();
        assert_eq!(mf.frontmatter.username.as_deref(), Some("bobby"));
        assert_eq!(mf.frontmatter.display_name.as_deref(), Some("BobbyTables"));
    }

    #[tokio::test]
    async fn write_to_an_id_from_nowhere_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let store = MemoryStore::open(dir.path(), test_handle()).await.unwrap();
        // Moderator: role is not what stops this write, the unknown id is.
        let exec = MemoryExecutor::new(MemoryExecutorOpts {
            store: store.clone(),
            writer: viewer("12345", Role::Moderator),
            max_writes_per_turn: 8,
            readable_paths: Default::default(),
            inject_nonce: "n0".into(),
            known_identities: HashMap::new(),
            pronouns: None,
            existing_sheets: BTreeSet::new(),
            unseen_sheets: BTreeSet::new(),
            unseen_watchlist: false,
        });
        let r = exec
            .execute(&call(
                "write_file",
                serde_json::json!({"path": "users/10000000.md", "body": "hi"}),
            ))
            .await;
        assert_eq!(r.content, msg::unknown_user_id("10000000"));
    }

    #[tokio::test]
    async fn own_sheet_write_stamps_pronouns_and_a_dead_service_preserves_them() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        crate::install_crypto_provider();
        let dir = tempfile::tempdir().unwrap();
        let store = MemoryStore::open(dir.path(), test_handle()).await.unwrap();
        let kind = FileKind::User {
            user_id: "12345".into(),
        };

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/pronouns"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "sheher": {"name": "sheher", "subject": "She", "object": "Her", "singular": false},
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/users/alice"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"id": "12345", "login": "alice", "pronoun_id": "sheher"}),
            ))
            .mount(&server)
            .await;

        let make = |base: String| {
            MemoryExecutor::new(MemoryExecutorOpts {
                store: store.clone(),
                writer: viewer("12345", Role::Regular),
                max_writes_per_turn: 8,
                readable_paths: Default::default(),
                inject_nonce: "n0".into(),
                known_identities: HashMap::from([(
                    "12345".to_string(),
                    ("alice".to_string(), "Alice".to_string()),
                )]),
                pronouns: Some(Arc::new(PronounsClient::with_base_url(
                    twitch_1337_outbound::client().build().unwrap(),
                    base,
                ))),
                existing_sheets: BTreeSet::new(),
                unseen_sheets: BTreeSet::new(),
                unseen_watchlist: false,
            })
        };
        let write = serde_json::json!({"path": "users/12345.md", "body": "hi"});

        let r = make(server.uri())
            .execute(&call("write_file", write.clone()))
            .await;
        assert_eq!(r.content, "ok");
        assert_eq!(
            store
                .read_kind(&kind)
                .await
                .unwrap()
                .frontmatter
                .pronouns
                .as_deref(),
            Some("She/Her")
        );

        // Service unreachable on the next write: the stamped value stays put
        // rather than being blanked by a failed lookup.
        drop(server);
        let r = make("http://127.0.0.1:1/v1".to_string())
            .execute(&call("write_file", write))
            .await;
        assert_eq!(r.content, "ok");
        assert_eq!(
            store
                .read_kind(&kind)
                .await
                .unwrap()
                .frontmatter
                .pronouns
                .as_deref(),
            Some("She/Her")
        );
    }

    /// Every writer against every kind of target. `ok` or the error code.
    #[tokio::test]
    async fn who_may_write_what() {
        const DENIED: &str = "permission_denied";
        // Columns: regular, moderator, broadcaster, dreamer.
        let write = |path: &str| call("write_file", serde_json::json!({"path": path, "body": "x"}));
        let scratch = |slug: &str| {
            call(
                "write_scratch",
                serde_json::json!({"slug": slug, "body": "x"}),
            )
        };
        let delete = |slug: &str| call("delete_scratch", serde_json::json!({"slug": slug}));
        for (call, expected) in [
            (write("SOUL.md"), [DENIED, DENIED, DENIED, "ok"]),
            (write("LORE.md"), [DENIED, "ok", "ok", "ok"]),
            // The speaker's own sheet, new.
            (write("users/12345.md"), ["ok"; 4]),
            // Someone else's, existing.
            (write("users/99.md"), [DENIED, "ok", "ok", "ok"]),
            // An id from nowhere.
            (
                write("users/10000000.md"),
                [
                    DENIED,
                    "unknown_user_id",
                    "unknown_user_id",
                    "unknown_user_id",
                ],
            ),
            (scratch("fresh"), ["ok"; 4]),
            (scratch("mine"), ["ok"; 4]),
            (scratch("theirs"), [DENIED, "ok", "ok", "ok"]),
            (delete("mine"), ["ok"; 4]),
            (delete("theirs"), [DENIED, "ok", "ok", "ok"]),
        ] {
            for (writer, expected) in [
                Some(Role::Regular),
                Some(Role::Moderator),
                Some(Role::Broadcaster),
                None,
            ]
            .into_iter()
            .zip(expected)
            {
                let dir = tempfile::tempdir().unwrap();
                let store = MemoryStore::open(dir.path(), test_handle()).await.unwrap();
                let theirs = FileKind::User {
                    user_id: "99".into(),
                };
                store
                    .write(&theirs, "x", UserIdentity::of("bob", "Bob"))
                    .await
                    .unwrap();
                for (slug, owner) in [("mine", "12345"), ("theirs", "99")] {
                    let note = FileKind::Scratch { slug: slug.into() };
                    store.write_scratch(&note, "x", Some(owner)).await.unwrap();
                }
                let exec = match writer {
                    Some(role) => make_executor(role, store, 8).await,
                    None => make_dreamer(&store, &[("12345", "alice")], &[]).await,
                };
                let out = exec.execute(&call).await.content;
                assert_eq!(
                    out.split(':').next(),
                    Some(expected),
                    "{writer:?} {} {}",
                    call.name,
                    call.arguments
                );
            }
        }
    }

    #[tokio::test]
    async fn invalid_path_and_slug_map_to_error_codes() {
        let dir = tempfile::tempdir().unwrap();
        let store = MemoryStore::open(dir.path(), test_handle()).await.unwrap();
        let exec = make_executor(Role::Regular, store.clone(), 8).await;
        let r = exec
            .execute(&call(
                "write_file",
                serde_json::json!({"path": "../etc/passwd", "body": "x"}),
            ))
            .await;
        assert_eq!(r.content, msg::INVALID_WRITE_PATH);
        let r = exec
            .execute(&call(
                "write_scratch",
                serde_json::json!({"slug": "Foo", "body": "x"}),
            ))
            .await;
        assert_eq!(r.content, msg::INVALID_SLUG);
        let r = exec
            .execute(&call(
                "write_scratch",
                serde_json::json!({"slug": "system", "body": "x"}),
            ))
            .await;
        assert_eq!(r.content, msg::RESERVED_SLUG);
        // Scratch bodies pass the same sanitizer as sheet bodies.
        let r = exec
            .execute(&call(
                "write_scratch",
                serde_json::json!({"slug": "quiz", "body": "x\n---\nupdated_at: bad\n---\ny"}),
            ))
            .await;
        assert_eq!(r.content, msg::INVALID_BODY);
        assert!(!store.memories_dir().join("scratch/quiz.md").exists());
    }

    #[tokio::test]
    async fn write_quota_exhausts_after_n_writes() {
        let dir = tempfile::tempdir().unwrap();
        let store = MemoryStore::open(dir.path(), test_handle()).await.unwrap();
        let exec = make_executor(Role::Regular, store.clone(), 1).await;
        let r1 = exec
            .execute(&call(
                "write_file",
                serde_json::json!({"path": "users/12345.md", "body": "a"}),
            ))
            .await;
        assert_eq!(r1.content, "ok");
        let r2 = exec
            .execute(&call(
                "write_file",
                serde_json::json!({"path": "users/12345.md", "body": "b"}),
            ))
            .await;
        assert_eq!(r2.content, msg::WRITE_QUOTA_EXHAUSTED);
    }

    #[tokio::test]
    async fn read_memory_returns_a_fenced_body() {
        let dir = tempfile::tempdir().unwrap();
        let store = MemoryStore::open(dir.path(), test_handle()).await.unwrap();
        store
            .write(
                &FileKind::Lore,
                "the channel hates mondays",
                UserIdentity::default(),
            )
            .await
            .unwrap();

        let exec = MemoryExecutor::new(MemoryExecutorOpts {
            store: store.clone(),
            writer: viewer("111", Role::Regular),
            max_writes_per_turn: 4,
            readable_paths: ["LORE.md".to_string()].into_iter().collect(),
            inject_nonce: "cafebabecafebabe".into(),
            known_identities: HashMap::new(),
            pronouns: None,
            existing_sheets: BTreeSet::new(),
            unseen_sheets: BTreeSet::new(),
            unseen_watchlist: false,
        });

        let out = exec
            .execute(&call("read_memory", serde_json::json!({"path": "LORE.md"})))
            .await;

        assert!(out.content.contains("the channel hates mondays"));
        assert!(
            out.content
                .contains("<<<FILE kind=lore nonce=cafebabecafebabe>>>")
        );
        assert!(out.content.contains("<<<ENDFILE nonce=cafebabecafebabe>>>"));
    }

    #[tokio::test]
    async fn read_memory_refuses_a_path_outside_the_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let store = MemoryStore::open(dir.path(), test_handle()).await.unwrap();
        store
            .write(
                &FileKind::Soul,
                "aurora self description",
                UserIdentity::default(),
            )
            .await
            .unwrap();

        let exec = MemoryExecutor::new(MemoryExecutorOpts {
            store: store.clone(),
            writer: viewer("111", Role::Regular),
            max_writes_per_turn: 4,
            readable_paths: ["LORE.md".to_string()].into_iter().collect(),
            inject_nonce: "n0".into(),
            known_identities: HashMap::new(),
            pronouns: None,
            existing_sheets: BTreeSet::new(),
            unseen_sheets: BTreeSet::new(),
            unseen_watchlist: false,
        });

        let out = exec
            .execute(&call("read_memory", serde_json::json!({"path": "SOUL.md"})))
            .await;

        assert!(out.content.starts_with("invalid_path:"));
        // The refusal must not leak the body it refused to serve.
        assert!(!out.content.contains("aurora self description"));
    }

    #[tokio::test]
    async fn read_memory_does_not_consume_write_quota() {
        let dir = tempfile::tempdir().unwrap();
        let store = MemoryStore::open(dir.path(), test_handle()).await.unwrap();
        store
            .write(&FileKind::Lore, "body", UserIdentity::default())
            .await
            .unwrap();

        let exec = MemoryExecutor::new(MemoryExecutorOpts {
            store: store.clone(),
            writer: viewer("111", Role::Regular),
            max_writes_per_turn: 1,
            readable_paths: ["LORE.md".to_string()].into_iter().collect(),
            inject_nonce: "n0".into(),
            known_identities: HashMap::new(),
            pronouns: None,
            existing_sheets: BTreeSet::new(),
            unseen_sheets: BTreeSet::new(),
            unseen_watchlist: false,
        });

        for _ in 0..3 {
            let out = exec
                .execute(&call("read_memory", serde_json::json!({"path": "LORE.md"})))
                .await;
            assert!(out.content.contains("body"), "got {}", out.content);
        }

        // The one write is still available after three reads.
        let out = exec
            .execute(&call(
                "write_scratch",
                serde_json::json!({"slug": "quiz", "body": "round 1"}),
            ))
            .await;
        assert_eq!(out.content, "ok");
    }

    #[tokio::test]
    async fn delete_scratch_blocked_for_non_creator_regular() {
        let dir = tempfile::tempdir().unwrap();
        let store = MemoryStore::open(dir.path(), test_handle()).await.unwrap();
        // Pre-seed scratch file owned by user 99.
        store
            .write_scratch(
                &crate::ai::memory::types::FileKind::Scratch { slug: "qz".into() },
                "x",
                Some("99"),
            )
            .await
            .unwrap();
        let exec = make_executor(Role::Regular, store.clone(), 8).await;
        let r = exec
            .execute(&call("delete_scratch", serde_json::json!({"slug": "qz"})))
            .await;
        assert_eq!(r.content, msg::NOT_OWNER);
    }

    #[tokio::test]
    async fn regular_cannot_overwrite_another_users_scratch() {
        let dir = tempfile::tempdir().unwrap();
        let store = MemoryStore::open(dir.path(), test_handle()).await.unwrap();
        // Pre-seed scratch file owned by user 99 (e.g. a moderator).
        store
            .write_scratch(
                &FileKind::Scratch { slug: "qz".into() },
                "mod note",
                Some("99"),
            )
            .await
            .unwrap();

        // Quota of one: the denied write must not use it up.
        let exec = make_executor(Role::Regular, store.clone(), 1).await;
        let r = exec
            .execute(&call(
                "write_scratch",
                serde_json::json!({"slug": "qz", "body": "hijacked"}),
            ))
            .await;
        assert_eq!(r.content, msg::NOT_OWNER);
        let qz = store.read_scratch("qz").await.unwrap();
        assert_eq!(qz.body.trim(), "mod note");
        assert_eq!(qz.frontmatter.created_by.as_deref(), Some("99"));

        let r = exec
            .execute(&call(
                "write_scratch",
                serde_json::json!({"slug": "mine", "body": "v1"}),
            ))
            .await;
        assert_eq!(r.content, "ok");

        // The creator, still a regular, may overwrite their own note.
        let exec = make_executor(Role::Regular, store.clone(), 1).await;
        let r = exec
            .execute(&call(
                "write_scratch",
                serde_json::json!({"slug": "mine", "body": "v2"}),
            ))
            .await;
        assert_eq!(r.content, "ok");
        let mine = store.read_scratch("mine").await.unwrap();
        assert_eq!(mine.body.trim(), "v2");
        assert_eq!(mine.frontmatter.created_by.as_deref(), Some("12345"));
    }

    /// A sheet without a login is invisible to chat turns, which scope sheets
    /// by login, so the dreamer's first write must record it.
    #[tokio::test]
    async fn dreamer_records_the_login_on_a_new_sheet() {
        let dir = tempfile::tempdir().unwrap();
        let store = MemoryStore::open(dir.path(), test_handle()).await.unwrap();
        let exec = make_dreamer(&store, &[("77", "bob")], &[]).await;
        exec.execute(&call(
            "write_file",
            serde_json::json!({"path": "users/77.md", "body": "mag Züge"}),
        ))
        .await;

        let sheets = store.list_users().await.unwrap();
        assert_eq!(sheets.len(), 1);
        assert_eq!(sheets[0].frontmatter.username.as_deref(), Some("bob"));
    }

    #[tokio::test]
    async fn dreamer_refuses_a_user_id_with_no_sheet_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let store = MemoryStore::open(dir.path(), test_handle()).await.unwrap();
        store
            .write(
                &FileKind::User {
                    user_id: "77".into(),
                },
                "existing sheet",
                UserIdentity::of("bob", "Bob"),
            )
            .await
            .unwrap();
        let exec = make_dreamer(&store, &[], &[]).await;

        // Invented id: nothing on disk, no chat context to vouch for it.
        let r = exec
            .execute(&call(
                "write_file",
                serde_json::json!({"path": "users/10000000.md", "body": "x"}),
            ))
            .await;
        assert_eq!(r.content, msg::unknown_user_id("10000000"));
        assert!(
            !dir.path().join("memories/users/10000000.md").exists(),
            "refused write must not create the file"
        );

        // The real sheet still writes.
        let r = exec
            .execute(&call(
                "write_file",
                serde_json::json!({"path": "users/77.md", "body": "x"}),
            ))
            .await;
        assert_eq!(r.content, "ok");
    }

    #[tokio::test]
    async fn dreamer_refuses_a_sheet_whose_body_it_was_not_shown() {
        let dir = tempfile::tempdir().unwrap();
        let store = MemoryStore::open(dir.path(), test_handle()).await.unwrap();
        let sheet = FileKind::User {
            user_id: "77".into(),
        };
        store
            .write(&sheet, "years of history", UserIdentity::of("bob", "Bob"))
            .await
            .unwrap();
        let exec = make_dreamer(&store, &[("78", "carol")], &["77"]).await;

        let r = exec
            .execute(&call(
                "write_file",
                serde_json::json!({"path": "users/77.md", "body": "only today"}),
            ))
            .await;
        assert!(
            r.content.starts_with("sheet_not_loaded:"),
            "got {}",
            r.content
        );
        assert_eq!(
            store.read_kind(&sheet).await.unwrap().body,
            "years of history"
        );

        // A shown sheet and a newcomer still write.
        let r = exec
            .execute(&call(
                "write_file",
                serde_json::json!({"path": "users/78.md", "body": "x"}),
            ))
            .await;
        assert_eq!(r.content, "ok");
    }

    #[tokio::test]
    async fn a_sheet_forgotten_during_the_run_is_not_written_back() {
        let dir = tempfile::tempdir().unwrap();
        let store = MemoryStore::open(dir.path(), test_handle()).await.unwrap();
        let sheet = FileKind::User {
            user_id: "12345".into(),
        };
        let write = call(
            "write_file",
            serde_json::json!({"path": "users/12345.md", "body": "years of history"}),
        );
        for dreamer in [false, true] {
            store
                .write(&sheet, "years of history", UserIdentity::default())
                .await
                .unwrap();
            // The user also spoke, which alone would allow a new sheet.
            let exec = if dreamer {
                make_dreamer(&store, &[("12345", "alice")], &[]).await
            } else {
                make_executor(Role::Regular, store.clone(), 8).await
            };
            assert!(store.forget_user("12345").await.unwrap());

            let r = exec.execute(&write).await;
            assert_eq!(r.content, msg::SHEET_GONE, "dreamer={dreamer}");
            assert!(store.list_user_ids().await.unwrap().is_empty());
        }

        // A later run may start a fresh sheet.
        let exec = make_executor(Role::Regular, store.clone(), 8).await;
        assert_eq!(exec.execute(&write).await.content, "ok");
    }

    /// ADR-0022, for every kind of target. The three other writers keep their
    /// rules; what is new for them is only the Watchlist.
    #[tokio::test]
    async fn aurora_on_her_own_changes_only_what_is_hers_or_already_there() {
        let dir = tempfile::tempdir().unwrap();
        let store = MemoryStore::open(dir.path(), test_handle()).await.unwrap();
        let sheet = |id: &str| FileKind::User { user_id: id.into() };
        let note = |slug: &str| FileKind::Scratch { slug: slug.into() };
        for id in ["77", "88"] {
            let ident = UserIdentity::default();
            store.write(&sheet(id), "alt", ident).await.unwrap();
        }
        for (slug, owner) in [
            ("hers", "aurora"),
            ("viewers", "12345"),
            ("night", "dreamer"),
        ] {
            store
                .write_scratch(&note(slug), "alt", Some(owner))
                .await
                .unwrap();
        }
        let exec = MemoryExecutor::new(MemoryExecutorOpts {
            store: store.clone(),
            writer: Writer::Aurora {
                turn_id: "t".into(),
            },
            max_writes_per_turn: 32,
            readable_paths: BTreeSet::new(),
            inject_nonce: String::new(),
            // Bob spoke but has no sheet.
            known_identities: HashMap::from([(
                "99".to_owned(),
                ("bob".to_owned(), "Bob".to_owned()),
            )]),
            pronouns: None,
            existing_sheets: store.list_user_ids().await.unwrap(),
            unseen_sheets: BTreeSet::from(["88".to_owned()]),
            unseen_watchlist: false,
        });
        let file = |path: &str| {
            let args = serde_json::json!({"path": path, "body": "neu"});
            call("write_file", args)
        };
        let write = |slug: &str| {
            let args = serde_json::json!({"slug": slug, "body": "neu"});
            call("write_scratch", args)
        };
        let delete = |slug: &str| call("delete_scratch", serde_json::json!({"slug": slug}));
        for (call, expected) in [
            (file("SOUL.md"), msg::permission_denied(msg::DENY_PROACTIVE)),
            (file("LORE.md"), msg::permission_denied(msg::DENY_PROACTIVE)),
            (file("users/77.md"), "ok".to_owned()),
            (file("users/88.md"), msg::sheet_not_loaded("88")),
            (
                file("users/99.md"),
                msg::permission_denied(msg::DENY_NEW_SHEET),
            ),
            (file("users/11.md"), msg::unknown_user_id("11")),
            (write("viewers"), msg::NOT_YOURS.to_owned()),
            (delete("viewers"), msg::NOT_YOURS.to_owned()),
            (write("night"), msg::NOT_YOURS.to_owned()),
            (write("fresh"), "ok".to_owned()),
            (write("hers"), "ok".to_owned()),
            (delete("hers"), "ok".to_owned()),
        ] {
            let result = exec.execute(&call).await.content;
            assert_eq!(result, expected, "{} {}", call.name, call.arguments);
        }
        let fresh = store.read_kind(&note("fresh")).await.unwrap();
        assert_eq!(fresh.frontmatter.created_by.as_deref(), Some("aurora"));
        assert_eq!(exec.writes(), 4);
    }

    /// Every writer edits the same Watchlist, and it stays Aurora's.
    #[tokio::test]
    async fn the_watchlist_is_auroras_whoever_asks() {
        for writer in [
            viewer("12345", Role::Regular),
            viewer("12345", Role::Moderator),
            Writer::Dreamer,
            Writer::Aurora {
                turn_id: "t".into(),
            },
        ] {
            let dir = tempfile::tempdir().unwrap();
            let store = MemoryStore::open(dir.path(), test_handle()).await.unwrap();
            let run = async |name: &str, body: Option<&str>| {
                let exec = MemoryExecutor::new(MemoryExecutorOpts {
                    store: store.clone(),
                    writer: writer.clone(),
                    max_writes_per_turn: 1,
                    readable_paths: BTreeSet::new(),
                    inject_nonce: String::new(),
                    known_identities: HashMap::new(),
                    pronouns: None,
                    existing_sheets: BTreeSet::new(),
                    unseen_sheets: BTreeSet::new(),
                    unseen_watchlist: false,
                });
                let args = serde_json::json!({"slug": WATCHLIST_SLUG, "body": body});
                exec.execute(&call(name, args)).await.content
            };
            let text = async || Some(store.watchlist().await?.body);

            assert_eq!(run("write_scratch", Some("Züge")).await, "ok");
            assert_eq!(text().await.as_deref(), Some("Züge"));
            // 513 characters, 1,026 bytes.
            let long = "ü".repeat(513);
            assert_eq!(
                run("write_scratch", Some(&long)).await,
                msg::watchlist_full(1026, 1024)
            );
            assert_eq!(text().await.as_deref(), Some("Züge"), "{writer:?}");
            assert_eq!(run("write_scratch", Some(" \n")).await, "ok");
            assert_eq!(text().await, None);
            assert_eq!(run("write_scratch", Some("Käse")).await, "ok");
            assert_eq!(run("delete_scratch", None).await, "ok");
            assert_eq!(text().await, None);

            // From before the name had a meaning.
            #[expect(clippy::disallowed_methods, reason = "test seeds a foreign note")]
            std::fs::write(
                store.memories_dir().join("scratch/aurora-watchlist.md"),
                "---\nupdated_at: 2026-12-01T00:00:00Z\ncreated_by: 12345\n---\nfremd",
            )
            .unwrap();
            assert_eq!(text().await, None, "{writer:?}");
            for refused in [
                run("write_scratch", Some("neu")).await,
                run("write_scratch", Some("")).await,
                run("delete_scratch", None).await,
            ] {
                assert_eq!(refused, msg::NOT_YOURS, "{writer:?}");
            }
            let left = store.read_scratch(WATCHLIST_SLUG).await.unwrap();
            assert_eq!(left.body, "fremd");
        }
    }
}
