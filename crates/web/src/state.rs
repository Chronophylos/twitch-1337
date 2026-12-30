//! Shared application state for axum handlers.
//!
//! Constructed in the bin (or by integration tests) and passed to
//! [`crate::build_router`]. Every handler clones individual `Arc`s out of
//! this struct.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use arc_swap::ArcSwap;
use eyre::WrapErr as _;
use eyre::eyre;
use secrecy::ExposeSecret;
use secrecy::SecretString;
use tokio::sync::RwLock;
use tower_cookies::Key;
use twitch_1337_core::ai::memory::store::MemoryStore;
use twitch_1337_core::ai::recap::RecapHandle;
use twitch_1337_core::aviation::TrackerCommand;
use twitch_1337_core::aviation::volanta::VolantaHub;
use twitch_1337_core::commands::leaderboard::PersonalBest;
use twitch_1337_core::cooldown::PerUserCooldown;
use twitch_1337_core::ping::PingHandle;
use twitch_1337_core::settings::FileAuditLog;
use twitch_1337_core::suspend::SuspensionManager;
use twitch_1337_core::{LeaderboardSeason, PersonalWorst};

use crate::auth::OAuthCtx;
use crate::auth::session::SessionTable;
use crate::clock::Clock;
use crate::config::WebConfig;
use crate::helix::{AvatarCache, HelixClient};

#[derive(Clone)]
pub struct WebState {
    pub sessions: Arc<SessionTable>,
    pub helix: Arc<dyn HelixClient>,
    pub irc_connected: Arc<AtomicBool>,
    pub config: Arc<WebConfig>,
    pub clock: Arc<dyn Clock>,
    /// primary channel login (lowercase Twitch login).
    pub channel: Arc<str>,
    /// resolved at startup via helix users by login.
    pub broadcaster_id: Arc<str>,
    /// Twitch developer-app client id (used in `Client-Id` headers when the
    /// callback fetches the caller's user record).
    pub client_id: SecretString,
    pub oauth: Arc<OAuthCtx>,
    /// Shared ping manager (same instance the bot uses for `!p` / `!<ping>`
    /// commands). Wrapped in a tokio `RwLock` because writes (create/edit/
    /// delete) persist to disk and must serialize against IRC handler
    /// triggers.
    pub ping_actor: PingHandle,
    /// Live public command catalog, set by `run_bot` once the registry is
    /// built. Empty until then; `/commands.json` answers 503 meanwhile.
    pub command_catalog:
        Arc<std::sync::OnceLock<Arc<dyn twitch_1337_core::commands::CommandCatalog>>>,
    /// Viewer-Facing Tools published from Aurora's executable dependencies.
    /// Empty while AI is disabled or the Turn runner has not been built.
    pub aurora_tools: twitch_1337_core::ai::viewer_tools::AuroraToolCatalog,
    /// Shared v2 memory store (same `Arc`-backed instance the bot's `!ai`
    /// turn / dreamer ritual writes through). Sharing the store keeps the
    /// per-path mutex map coherent — two independent stores against the
    /// same on-disk tree would silently race past each other's locks.
    pub memory_store: MemoryStore,
    /// Append-only audit log for dashboard memory mutations
    /// (`$DATA_DIR/memory_audit.log`). Sibling of the settings audit log;
    /// written best-effort by the `/memory/*` write/create/delete routes.
    pub memory_audit: Arc<FileAuditLog>,
    /// HMAC key for signed cookies (sid + csrf). Derived from
    /// `[web].session_secret` in the bin so tampering with sid is detected
    /// on the next request rather than handled by HashMap miss alone.
    pub signed_key: Key,
    /// Shared 1337 leaderboard (same `Arc` the tracker handler writes
    /// through). `None`-valued entries mean the user was removed. Read-only
    /// from web handlers; mutations happen only inside the IRC tracker.
    pub leaderboard: Arc<RwLock<HashMap<String, PersonalBest>>>,
    /// Shared 1337 hall of shame (same `Arc` the tracker handler writes through).
    pub hall_of_shame: Arc<RwLock<HashMap<String, PersonalWorst>>>,
    /// Finished 1337 seasons, oldest first (same `Arc` the tracker handler
    /// writes through). Lock order when holding several: `leaderboard`,
    /// `hall_of_shame`, this.
    pub leaderboard_seasons: Arc<RwLock<Vec<LeaderboardSeason>>>,
    /// Sender half of the flight-tracker command channel. `None` when
    /// aviation is disabled at startup; the `/flights` handler then renders
    /// the disabled placeholder instead of awaiting a snapshot.
    pub tracker_tx: Option<Arc<tokio::sync::mpsc::Sender<TrackerCommand>>>,
    /// Volanta tracks and the last feed snapshot (same `Arc` the poller and
    /// `!vol` use).
    pub volanta: Arc<VolantaHub>,
    /// Per user, as long as the one of `!vol`.
    pub volanta_cooldown: Arc<PerUserCooldown>,
    /// Commands suspended with `!suspend` (same `Arc` the dispatcher asks).
    pub suspension: Arc<SuspensionManager>,
    /// Shared emote-tracker handle (same `Arc` the bot's usage ingest writes
    /// through). `None` when SQLite open/migrate failed at startup; emote
    /// dashboard routes then render the disabled placeholder.
    pub emote_tracker: Option<Arc<twitch_1337_core::emote_tracker::EmoteTrackerHandle>>,
    /// Non-blocking Emotes generation queue for Regenerate and owner Run now.
    pub emotes_agent: twitch_1337_core::ai::emotes_agent::EmotesAgentHandle,
    /// TTL cache for Twitch helix `profile_image_url` lookups. Shared
    /// across handlers so repeat `/memory/users` loads don't re-issue
    /// the same helix batch call.
    pub avatar_cache: Arc<AvatarCache>,
    /// Twitch user ID with full dashboard access (settings page). Loaded from
    /// `config.toml` at startup (bootstrap-only). `None` → no owner, settings
    /// page returns 403. Stored behind `Arc<ArcSwap<…>>` so tests can mutate
    /// it after construction without cloning the whole state.
    pub owner: Arc<ArcSwap<Option<String>>>,
    /// Shared provider registry, including the bootstrap `[ai.keys]` needed
    /// when the owner tests an unsaved profile.
    pub llm: Arc<twitch_1337_core::llm_factory::LlmRegistry>,
    /// Live settings handle (arc-swap snapshot of resolved `Settings`). Cloned
    /// into handlers that need the current effective config.
    pub settings: twitch_1337_core::settings::SettingsHandle,
    /// Owning store for settings — apply/reset go through this. Web handlers
    /// for `/settings` post-back via `store.apply(...)`.
    pub settings_store: Arc<twitch_1337_core::settings::SettingsStore>,
    /// Per-schedule runtime state (last_fired_at, fires_today, day_anchor).
    /// Shared with the IRC scheduler (`schedule_runner`) so the dashboard
    /// surfaces live fire counters.
    pub schedule_runtime: Arc<twitch_1337_core::schedule::ScheduleRuntimeStore>,
    /// Shared chat-recap handle (same `Arc` the bot's recap batcher writes
    /// through). `None` when AI / LLM is disabled at startup.
    pub recap: Option<Arc<RecapHandle>>,
    /// Recent INFO+ tracing events (same ring the bin's subscriber fills).
    /// Read by the owner-only `/logs` page.
    pub log_ring: Arc<twitch_1337_core::util::log_ring::LogRing>,
    /// Shared feedback inbox (same hub the `!fb` command and the feedback
    /// handler write through). Read and mutated by the mod-only `/feedback`
    /// page.
    pub feedback: Arc<twitch_1337_core::feedback::FeedbackHub>,
    /// State and decisions of the proactive task, for `/aurora`.
    pub proactive: Arc<twitch_1337_core::ai::proactive::ProactiveHandle>,
    /// Runtime lifecycle; the owner's restart button requests a graceful
    /// stop through it. A fresh placeholder until [`crate::spawn_web_runtime`]
    /// (or web-dev) swaps in the supervisor's lifecycle.
    pub lifecycle: twitch_1337_core::lifecycle::Lifecycle,
}

/// Web-owned construction inputs for [`WebState::new`]: everything the
/// dashboard needs that is not a bot handle. Built once by the bin (or
/// test fixture) at startup.
pub struct WebBoot {
    pub sessions: Arc<SessionTable>,
    pub helix: Arc<dyn HelixClient>,
    pub config: Arc<WebConfig>,
    pub clock: Arc<dyn Clock>,
    /// Resolved at startup via helix users by login.
    pub broadcaster_id: Arc<str>,
    /// Twitch developer-app client id (used in `Client-Id` headers when the
    /// callback fetches the caller's user record).
    pub client_id: SecretString,
    pub oauth: Arc<OAuthCtx>,
    /// HMAC key for signed cookies (sid + csrf), derived from
    /// `[web].session_secret` via [`derive_session_key`].
    pub signed_key: Key,
    pub avatar_cache: Arc<AvatarCache>,
    /// Twitch user ID with full dashboard access (bootstrap-only).
    pub owner: Arc<ArcSwap<Option<String>>>,
    /// Append-only audit log for dashboard memory mutations.
    pub memory_audit: Arc<FileAuditLog>,
}

fn volanta_cooldown(settings: twitch_1337_core::settings::SettingsHandle) -> Arc<PerUserCooldown> {
    Arc::new(PerUserCooldown::live(settings, |s| {
        std::time::Duration::from_secs(s.cooldowns.vol)
    }))
}

impl WebState {
    /// Build the dashboard state from the bot's `Services` plus the
    /// web-owned inputs. Every bot handle (settings, ping, memory,
    /// leaderboard, hall_of_shame, tracker, schedule_runtime, recap, irc_connected, channel) is
    /// cloned from `core`, so the dashboard and the bot share one source
    /// of truth. Typeable without generics: `WebState` stores zero
    /// generic fields.
    pub fn new(core: &twitch_1337_core::Services, web: WebBoot) -> Self {
        Self {
            sessions: web.sessions,
            helix: web.helix,
            irc_connected: core.irc_connected.clone(),
            config: web.config,
            clock: web.clock,
            channel: Arc::from(core.channel.as_str()),
            broadcaster_id: web.broadcaster_id,
            client_id: web.client_id,
            oauth: web.oauth,
            ping_actor: core.ping.clone(),
            command_catalog: core.command_catalog.clone(),
            aurora_tools: core.aurora_tools.clone(),
            memory_store: core.memory_store.clone(),
            memory_audit: web.memory_audit,
            signed_key: web.signed_key,
            leaderboard: core.leaderboard.clone(),
            hall_of_shame: core.hall_of_shame.clone(),
            leaderboard_seasons: core.leaderboard_seasons.clone(),
            tracker_tx: core.aviation_tracker_tx.clone(),
            volanta: core.volanta.clone(),
            suspension: core.suspension.clone(),
            volanta_cooldown: volanta_cooldown(core.settings.clone()),
            emote_tracker: core.emote_tracker.clone(),
            emotes_agent: core.emotes_agent.clone(),
            avatar_cache: web.avatar_cache,
            owner: web.owner,
            llm: core.llm.clone(),
            settings: core.settings.clone(),
            settings_store: core.settings_store.clone(),
            schedule_runtime: core.schedule_runtime.clone(),
            recap: core.recap.clone(),
            log_ring: core.log_ring.clone(),
            feedback: core.feedback.clone(),
            proactive: core.proactive.clone(),
            lifecycle: twitch_1337_core::lifecycle::Lifecycle::new(),
        }
    }
    /// Stub-backed dashboard state for tests and the dev-login bin: owns its
    /// ping actor (spawned internally from `ping_dir`), opens settings/memory
    /// stores from the given dirs, and uses fixed test OAuth/client-id values.
    /// Callers keep the temp dirs alive.
    ///
    /// Gated `cfg(any(test, feature = "testing", feature = "dev-login"))` so
    /// the hardcoded test keys stay out of the production library: unit tests
    /// see it via `cfg(test)`, integration tests via the self dev-dependency
    /// enabling `testing`, and the dev bin via `dev-login`.
    #[cfg(any(test, feature = "testing", feature = "dev-login"))]
    pub async fn for_tests(cfg: WebTestConfig) -> eyre::Result<WebState> {
        let ping_actor = twitch_1337_core::ping::PingHandle::load(&cfg.ping_dir, cfg.users)
            .await
            .wrap_err("load pings")?;

        let sessions = Arc::new(SessionTable::new(cfg.clock.clone()));
        let oauth = Arc::new(
            OAuthCtx::new(
                "test-client-id",
                &SecretString::new("test-secret".to_owned().into()),
                "https://test.invalid",
            )
            .wrap_err("build test oauth ctx")?,
        );
        let config = Arc::new(WebConfig {
            bind_addr: cfg.bind_addr.clone(),
            public_url: cfg.public_url.clone(),
            session_secret: SecretString::new("0".repeat(64).into()),
        });
        // Tests don't need a real production secret; a fixed key keeps
        // signed-cookie round-trips deterministic across reruns.
        let signed_key = Key::from(&[0x42u8; 64]);

        let audit: Arc<dyn twitch_1337_core::settings::AuditLog> = Arc::new(FileAuditLog::new(
            cfg.settings_dir.join("settings_audit.log"),
        ));
        let (settings_store, settings) =
            twitch_1337_core::settings::SettingsStore::open(&cfg.settings_dir, audit, &cfg.channel)
                .wrap_err("open settings store")?;
        let memory_store = MemoryStore::open(&cfg.memory_dir, settings.clone())
            .await
            .wrap_err("open memory store")?;
        let memory_audit = Arc::new(FileAuditLog::new(cfg.memory_dir.join("memory_audit.log")));
        // Reuse ping_dir for the schedule runtime store: it only writes on flush,
        // and ping_dir is owned by the caller so it stays alive for the test.
        let schedule_runtime =
            twitch_1337_core::schedule::ScheduleRuntimeStore::open(&cfg.ping_dir)?;
        // Same reasoning for the feedback inbox (`feedback.ron`); no GitHub,
        // so Promote/Attach answer `GithubUnconfigured`.
        let feedback =
            twitch_1337_core::feedback::FeedbackHub::open(&cfg.ping_dir, None, settings.clone())
                .await
                .wrap_err("open feedback hub")?;

        Ok(WebState {
            sessions,
            helix: cfg.helix,
            irc_connected: Arc::new(AtomicBool::new(cfg.irc_connected)),
            config,
            clock: cfg.clock,
            channel: Arc::from(cfg.channel.as_str()),
            broadcaster_id: Arc::from("100"),
            client_id: SecretString::new("test-client-id".to_owned().into()),
            oauth,
            ping_actor,
            command_catalog: Arc::default(),
            aurora_tools: twitch_1337_core::ai::viewer_tools::AuroraToolCatalog::default(),
            memory_store,
            memory_audit,
            signed_key,
            leaderboard: Arc::new(RwLock::new(HashMap::new())),
            hall_of_shame: Arc::default(),
            leaderboard_seasons: Arc::default(),
            tracker_tx: None,
            suspension: Arc::default(),
            volanta: Arc::new(VolantaHub::load(&cfg.ping_dir).wrap_err("load Volanta tracks")?),
            volanta_cooldown: volanta_cooldown(settings.clone()),
            emote_tracker: None,
            emotes_agent: Default::default(),
            avatar_cache: Arc::new(crate::helix::AvatarCache::new(
                std::time::Duration::from_secs(3600),
            )),
            owner: Arc::new(ArcSwap::from_pointee(cfg.owner)),
            llm: Arc::new(twitch_1337_core::llm_factory::LlmRegistry::new(
                None,
                settings.clone(),
            )),
            settings,
            settings_store,
            schedule_runtime,
            recap: None,
            log_ring: Arc::default(),
            feedback,
            proactive: Arc::default(),
            lifecycle: twitch_1337_core::lifecycle::Lifecycle::new(),
        })
    }
}

/// Stub-backed construction inputs for [`for_tests`]: which stub helix /
/// clock to use and which on-disk dirs back the ping, memory, and settings
/// stores.
#[cfg(any(test, feature = "testing", feature = "dev-login"))]
pub struct WebTestConfig {
    pub helix: Arc<dyn HelixClient>,
    /// Core user lookup for the ping store (legacy-file migration, mentions).
    pub users: Arc<dyn twitch_1337_core::twitch::helix_users::UserLookup>,
    pub clock: Arc<dyn Clock>,
    /// Ping store dir; also hosts the schedule runtime store.
    pub ping_dir: std::path::PathBuf,
    /// Memory-tree dir.
    pub memory_dir: std::path::PathBuf,
    /// settings.ron dir.
    pub settings_dir: std::path::PathBuf,
    pub owner: Option<String>,
    pub irc_connected: bool,
    pub channel: String,
    /// Reported in `WebConfig.bind_addr` so the dev bin reflects where the
    /// process actually listens; tests pass a throwaway value.
    pub bind_addr: String,
    /// Reported in `WebConfig.public_url` (base for OAuth redirect URIs).
    pub public_url: String,
}

/// Core user lookup over a stub [`HelixClient`], so the ping store a test
/// loads resolves users the way its routes do.
#[cfg(any(test, feature = "testing", feature = "dev-login"))]
pub struct StubUserLookup(pub Arc<dyn HelixClient>);

#[cfg(any(test, feature = "testing", feature = "dev-login"))]
#[async_trait::async_trait]
impl twitch_1337_core::twitch::helix_users::UserLookup for StubUserLookup {
    async fn user_id_by_login(
        &self,
        login: &str,
    ) -> Result<Option<String>, twitch_1337_core::twitch::helix_users::UserLookupError> {
        let user = self
            .0
            .fetch_user_by_login(login)
            .await
            .map_err(stub_error)?;
        Ok(user.map(|user| user.id))
    }

    async fn logins_by_ids(
        &self,
        ids: &[&str],
    ) -> Result<HashMap<String, String>, twitch_1337_core::twitch::helix_users::UserLookupError>
    {
        let users = self.0.fetch_users_by_ids(ids).await.map_err(stub_error)?;
        Ok(users
            .into_iter()
            .map(|user| (user.id, user.login))
            .collect())
    }
}

/// Stub clients do not fail; should one, its error rides the only opaque
/// variant.
#[cfg(any(test, feature = "testing", feature = "dev-login"))]
fn stub_error(error: eyre::Report) -> twitch_1337_core::twitch::helix_users::UserLookupError {
    twitch_1337_core::twitch::helix_users::UserLookupError::Credentials(error.into())
}

/// Derive the signed-cookie [`Key`] from `[web].session_secret`.
///
/// The secret is hex; HKDF gets the decoded bytes so "32 bytes" means the
/// same here as in config validation. `Key::derive_from` panics on input
/// shorter than 32 bytes; this helper turns that into a typed `eyre` error so
/// the bin can surface a clean startup failure instead of crashing.
pub fn derive_session_key(secret: &SecretString) -> eyre::Result<Key> {
    let bytes = hex::decode(secret.expose_secret()).wrap_err("web.session_secret must be hex")?;
    if bytes.len() < 32 {
        return Err(eyre!(
            "web.session_secret must be at least 32 bytes of hex (got {})",
            bytes.len()
        ));
    }
    Ok(cookie::Key::derive_from(&bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derive_session_key_needs_32_hex_bytes() {
        assert!(derive_session_key(&SecretString::from("ab".repeat(31))).is_err());
        assert!(derive_session_key(&SecretString::from("ab".repeat(32))).is_ok());
        assert!(derive_session_key(&SecretString::from("z".repeat(64))).is_err());
    }
}
