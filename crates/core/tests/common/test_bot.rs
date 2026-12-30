//! One-stop integration test fixture. Assembles FakeTransport + FakeClock +
//! FakeLlm + wiremock + tempdir into a live bot running behind `run_bot`.

use twitch_1337_core as twitch_1337;

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32};
use std::time::Duration;

use async_trait::async_trait;
use eyre::Result as EyreResult;
use jiff::Timestamp;
use tempfile::TempDir;
use tokio::sync::{Mutex, Notify, oneshot};
use tokio::task::JoinHandle;
use wiremock::MockServer;

use llm::LlmClient;
use twitch_1337::{
    PersonalBest, PersonalWorst, Services,
    aviation::AviationClient,
    config::{AiBootstrap, Configuration},
    load_hall_of_shame, load_leaderboard, load_leaderboard_seasons, run_bot,
    twitch::echo::{EchoGuard, MouthIdentities},
    twitch::eventsub::{InboundWhisper, WhisperInbox},
    twitch::helix_users::{UserLookup, UserLookupError},
    twitch::mouth::{Agent, Mouth, MouthRouter, SpeakError, SpeakRequest, SpokenMessage},
    twitch::whisper::{self, WhisperError, WhisperSender},
};
use twitch_irc::login::StaticLoginCredentials;
use twitch_irc::{ClientConfig, TwitchIRCClient};

use super::fake_clock::FakeClock;
use super::fake_llm::FakeLlm;
use super::fake_transport::{self, FakeTransport, TransportHandle};
use super::irc_line::{
    parse_privmsg_text, privmsg, privmsg_as_broadcaster, privmsg_as_mod, privmsg_at, privmsg_with,
    reply_privmsg, reply_privmsg_with_parent_id,
};

/// Minimum wall-clock budget for the "wait for bot output" helpers
/// (`expect_say`/`expect_reply`/`expect_say_full`/`expect_whisper`). These
/// return the instant a message arrives, so the timeout is only a failure
/// deadline — a generous floor is free on the happy path. Call sites pass 2s,
/// which flakes under `cargo llvm-cov` coverage instrumentation + nextest
/// parallelism on a small CI runner; the floor gives ample headroom.
// ponytail: floor in one place, not a timeout bump across 70+ call sites.
// `expect_silent` is deliberately excluded — there a longer wait means a slower
// happy path, so it must honor its caller's exact duration.
const MIN_OUTPUT_TIMEOUT: Duration = super::GENEROUS_WAIT;

/// Integration tests often override `history.length` without touching the new
/// Recap knobs. Shrink `n` / `batch_size` so `length >= n + batch_size` still
/// holds after resolve against compiled defaults.
fn normalize_test_history_overrides(o: &mut twitch_1337::settings::SettingsOverrides) {
    let Some(length) = o.ai.history.length else {
        return;
    };
    if length == 0 {
        return;
    }
    let defaults = twitch_1337::settings::Settings::compiled_defaults();
    let n = o.ai.history.n.unwrap_or(defaults.ai.history.n);
    let batch =
        o.ai.recap
            .batch_size
            .unwrap_or(defaults.ai.recap.batch_size);
    if length < n.saturating_add(batch) {
        o.ai.history.n = Some(1);
        o.ai.recap.batch_size = Some(1);
    }
}

pub struct TestBot {
    pub transport: TransportHandle,
    pub clock: Arc<FakeClock>,
    pub data_dir: TempDir,
    pub adsb_mock: MockServer,
    pub seventv_mock: MockServer,
    pub llm: Arc<FakeLlm>,
    whisper: Arc<FakeWhisperSender>,
    /// Feeds the Rat's fake EventSub inbox; `None` without `with_rat`.
    rat_inbox: Option<tokio::sync::mpsc::Sender<InboundWhisper>>,
    pub channel: String,
    pub irc_connected: Arc<AtomicBool>,
    /// Filled by the commands handler when AI + chat history are enabled; lets
    /// tests inspect chat-history entries (display_name / user_id / source).
    primary_history_tap: Arc<Mutex<Option<twitch_1337::ai::chat_history::ChatHistory>>>,
    /// Shared schedule runtime store; exposes in-memory schedule fire counts for tests
    /// without requiring on-disk flush.
    pub schedule_runtime: Arc<twitch_1337::schedule::ScheduleRuntimeStore>,
    /// Live settings handle. Exposes the overrides applied via `with_settings`
    /// so that helpers such as `run_ritual_for` read the same config the bot uses.
    pub settings: twitch_1337::settings::SettingsHandle,
    /// Owner of `settings.ron`. Tests call `.apply()` on it to simulate
    /// dashboard edits and observe live-apply behavior.
    pub settings_store: Arc<twitch_1337::settings::SettingsStore>,
    /// Shared EMA latency cell — the same `Arc<AtomicU32>` the latency
    /// handler re-bases and the 1337 handler reads.
    latency_value: Arc<AtomicU32>,
    /// Interpreter permits shared by `!bash` and Aurora's `run_bash`
    /// (`Services::bash_permits`). Tests hold one to occupy the sandbox.
    pub bash_permits: Arc<tokio::sync::Semaphore>,
    /// The Feedback Inbox `!fb` files into (`Services::feedback`).
    pub feedback: Arc<twitch_1337::feedback::FeedbackHub>,
    pub reminders: twitch_1337::reminders::ReminderHandle,
    /// What the bot runs on, for a test that starts one handler itself.
    pub services: Services,
    /// What `/aurora` shows (`Services::proactive`).
    pub proactive: Arc<twitch_1337::ai::proactive::ProactiveHandle>,
    /// Shared by the fake Mouths.
    pub mouth_script: Arc<MouthScript>,
    pub leaderboard: Arc<tokio::sync::RwLock<HashMap<String, PersonalBest>>>,
    /// Address the dashboard listener actually bound (`with_web`), so a test
    /// can bind port 0 and still reach it.
    web_addr: Option<std::net::SocketAddr>,
    shutdown: Option<oneshot::Sender<()>>,
    bot_task: Option<JoinHandle<EyreResult<()>>>,
}

#[derive(Clone)]
pub struct EmoteMeaningSeed {
    pub emote_id: String,
    pub appearance: String,
    pub meaning: Option<String>,
    pub usage: Option<String>,
    pub avoid: Option<String>,
}

pub struct TestBotBuilder {
    config: Configuration,
    now: Timestamp,
    seeded_leaderboard: Option<HashMap<String, PersonalBest>>,
    seeded_hall_of_shame: Option<HashMap<String, PersonalWorst>>,
    whisper_failure: bool,
    /// User ids whose whispers fail with Helix `400` (blocks strangers).
    whisper_blocked: HashSet<String>,
    /// Login → user id known to the fake Helix user lookup.
    users: HashMap<String, String>,
    user_lookup: Option<Arc<dyn UserLookup>>,
    seeded_reminders: Option<(
        u64,
        std::collections::BTreeMap<u64, twitch_1337::reminders::Reminder>,
    )>,
    /// Wire the Rat (fake EventSub inbox).
    rat: bool,
    dhl_base_url: Option<String>,
    amp_base_url: Option<String>,
    finnhub_base_url: Option<String>,
    settings_overrides: Option<twitch_1337::settings::SettingsOverrides>,
    open_emote_tracker: bool,
    emote_catalog_seed: Vec<(String, String)>,
    emote_meanings_seed: Vec<EmoteMeaningSeed>,
    emote_set_event_seed: Vec<twitch_1337::emote_tracker::NewSetEvent>,
    mouth_identity: Option<(String, String)>,
    fake_mouths: Vec<(Agent, FakeMouth)>,
    mouth_script: Arc<MouthScript>,
    data_files: Vec<(&'static str, &'static str)>,
    /// Test-only concrete registry injected at the production composition seam.
    command_registry:
        Option<Arc<twitch_1337::commands::CommandRegistry<FakeTransport, StaticLoginCredentials>>>,
}

impl TestBotBuilder {
    pub fn new() -> Self {
        Self {
            config: Configuration::test_default(),
            now: "2026-04-18T11:00:00Z".parse().unwrap(),
            seeded_leaderboard: None,
            seeded_hall_of_shame: None,
            whisper_failure: false,
            whisper_blocked: HashSet::new(),
            users: HashMap::new(),
            user_lookup: None,
            seeded_reminders: None,
            rat: false,
            dhl_base_url: None,
            amp_base_url: None,
            finnhub_base_url: None,
            settings_overrides: None,
            open_emote_tracker: false,
            emote_catalog_seed: Vec::new(),
            emote_meanings_seed: Vec::new(),
            emote_set_event_seed: Vec::new(),
            mouth_identity: None,
            fake_mouths: Vec::new(),
            mouth_script: Arc::default(),
            data_files: Vec::new(),
            command_registry: None,
        }
    }

    /// Seed `emote_meanings` rows for integration tests. Implies
    /// [`Self::with_emote_tracker`].
    pub fn with_emote_meanings(mut self, entries: &[EmoteMeaningSeed]) -> Self {
        self.open_emote_tracker = true;
        self.emote_meanings_seed = entries.to_vec();
        self
    }

    pub fn with_ai(mut self) -> Self {
        if self.config.ai.is_none() {
            // AiBootstrap holds named `[ai.keys]` secrets. All other AI knobs
            // (model, timeout, history, memory, etc.) live in the settings
            // store and are read from SettingsHandle at runtime.
            self.config.ai = Some(AiBootstrap {
                api_key: None,
                keys: std::collections::HashMap::from([(
                    "test".into(),
                    secrecy::SecretString::new("test".into()),
                )]),
            });
            // Bake a recognizable test model into a named profile so tests
            // that assert on `calls[0].model` get a stable value instead of
            // the empty-string production default. `key` names the
            // `[ai.keys]` entry above — leftover `[ai].api_key` is unused.
            let o = self.settings_overrides.get_or_insert_with(Default::default);
            if o.ai.profiles.is_none() {
                o.ai.profiles = Some(vec![twitch_1337::settings::ai::AiProfile {
                    name: "default".into(),
                    key: Some("test".into()),
                    // OpenRouter would make every turn fetch its live model
                    // catalog for the `{model}` display name.
                    provider: twitch_1337::settings::provider::AiProvider::OpenAiCompatible,
                    base_url: Some("http://127.0.0.1:1".into()),
                    model: "test-model".into(),
                    timeout: 30,
                    reasoning_effort: None,
                    service_tier: None,
                    ..Default::default()
                }]);
            }
        }
        self
    }

    pub fn at(mut self, now: Timestamp) -> Self {
        self.now = now;
        self
    }

    pub fn with_config(mut self, f: impl FnOnce(&mut Configuration)) -> Self {
        f(&mut self.config);
        self
    }

    /// Pre-populate settings.ron before the bot spawns.
    pub fn with_settings(
        mut self,
        f: impl FnOnce(&mut twitch_1337::settings::SettingsOverrides),
    ) -> Self {
        let mut o = self.settings_overrides.take().unwrap_or_default();
        f(&mut o);
        self.settings_overrides = Some(o);
        self
    }

    pub fn with_seeded_leaderboard(mut self, entries: HashMap<String, PersonalBest>) -> Self {
        self.seeded_leaderboard = Some(entries);
        self
    }

    pub fn with_seeded_hall_of_shame(mut self, entries: HashMap<String, PersonalWorst>) -> Self {
        self.seeded_hall_of_shame = Some(entries);
        self
    }

    pub fn with_failing_whispers(mut self) -> Self {
        self.whisper_failure = true;
        self
    }

    /// Teach the fake Helix user lookup `users` (`(login, user_id)`).
    pub fn with_users(mut self, users: &[(&str, &str)]) -> Self {
        self.users.extend(
            users
                .iter()
                .map(|(login, id)| (login.to_ascii_lowercase(), (*id).to_owned())),
        );
        self
    }

    pub fn with_user_lookup(mut self, users: Arc<dyn UserLookup>) -> Self {
        self.user_lookup = Some(users);
        self
    }

    pub fn with_seeded_reminders(
        mut self,
        next_id: u64,
        entries: std::collections::BTreeMap<u64, twitch_1337::reminders::Reminder>,
    ) -> Self {
        self.seeded_reminders = Some((next_id, entries));
        self
    }

    /// Wire the Rat: a channel-fed fake EventSub inbox and a fake Helix user
    /// lookup knowing `users` (`(login, user_id)`). Drive it with
    /// [`TestBot::whisper_to_bot`].
    pub fn with_rat(mut self, users: &[(&str, &str)]) -> Self {
        self.rat = true;
        self.with_users(users)
    }

    /// Whispers to `user_id` fail with Helix `400`, like a recipient who
    /// blocks whispers from strangers.
    pub fn with_whispers_blocked_by(mut self, user_id: &str) -> Self {
        self.whisper_blocked.insert(user_id.to_owned());
        self
    }

    /// Enable the embedded web dashboard for the duration of this test. Sets
    /// a 32-byte hex session secret and a placeholder HTTPS public URL so
    /// `validate_config` accepts the configuration.
    pub fn with_web(mut self, bind: &str) -> Self {
        self.config.web.enabled = true;
        self.config.web.bind_addr = bind.into();
        self.config.web.session_secret = secrecy::SecretString::new("0".repeat(64).into());
        self.config.web.public_url = "https://test.invalid".into();
        self
    }

    /// Enables `track_shipment` against a stub base URL. Registration does
    /// not perform a request, so an unreachable URL is fine for tool-list
    /// assertions.
    pub fn with_dhl_base_url(mut self, base: impl Into<String>) -> Self {
        self.dhl_base_url = Some(base.into());
        self
    }

    /// Registers `!servers` against a stub AMP controller (user `bot`, password `pw`).
    pub fn with_amp_base_url(mut self, base: impl Into<String>) -> Self {
        self.amp_base_url = Some(base.into());
        self
    }

    /// Offers `lookup_stock` against a stub Finnhub API (key `test`). Startup
    /// does not perform a request, so an unreachable URL is fine when nothing
    /// is looked up.
    pub fn with_finnhub_base_url(mut self, base: impl Into<String>) -> Self {
        self.finnhub_base_url = Some(base.into());
        self
    }

    /// Register a fixed AI-mouth identity (login + user id) in the
    /// `EchoGuard` for this test, bypassing production `build_mouths` (which
    /// does live Helix I/O tests can't perform). The `MouthRouter` itself is
    /// wired empty (`aurora: None, grok: None`) since these tests only need
    /// echo suppression, not an actual speak path.
    pub fn with_mouth_identity(mut self, login: &str, user_id: &str) -> Self {
        self.mouth_identity = Some((login.to_string(), user_id.to_string()));
        self
    }

    /// Install a stub `Mouth` for `agent` that reports every send as
    /// delivered under `login` with Helix message id `message_id`, and
    /// register `{login, user_id}` in the `EchoGuard` identities the way
    /// production `build_mouths` would. Replaces the real Helix adapter so
    /// the reply path can be driven end to end without network I/O.
    pub fn with_fake_mouth(
        mut self,
        agent: Agent,
        login: &str,
        user_id: &str,
        message_id: &str,
    ) -> Self {
        self.fake_mouths.push((
            agent,
            FakeMouth {
                login: login.to_string(),
                user_id: user_id.to_string(),
                message_id: message_id.to_string(),
                script: self.mouth_script.clone(),
            },
        ));
        self
    }

    /// Write a file into the data directory before the bot starts.
    pub fn with_data_file(mut self, name: &'static str, content: &'static str) -> Self {
        self.data_files.push((name, content));
        self
    }

    /// Inject fake commands through the production `CommandRegistry` seam.
    /// Candidate 08 will supervise the same ingress and concrete manager.
    pub fn with_command_registry(
        mut self,
        registry: Arc<
            twitch_1337::commands::CommandRegistry<FakeTransport, StaticLoginCredentials>,
        >,
    ) -> Self {
        self.command_registry = Some(registry);
        self
    }

    pub fn with_emote_tracker(mut self) -> Self {
        self.open_emote_tracker = true;
        self
    }

    pub fn with_emote_catalog(mut self, entries: &[(&str, &str)]) -> Self {
        self.open_emote_tracker = true;
        self.emote_catalog_seed = entries
            .iter()
            .map(|(id, name)| (id.to_string(), name.to_string()))
            .collect();
        self
    }

    pub fn with_emote_set_events(
        mut self,
        events: Vec<twitch_1337::emote_tracker::NewSetEvent>,
    ) -> Self {
        self.open_emote_tracker = true;
        self.emote_set_event_seed = events;
        self
    }

    /// Returns a boxed future: the builder chain produces a very large
    /// future and every test awaits it inline; boxing keeps each call
    /// site pointer-sized (also silences clippy::large_futures for all
    /// 26 test call sites).
    pub fn spawn(mut self) -> std::pin::Pin<Box<impl std::future::Future<Output = TestBot>>> {
        Box::pin(async move {
            let data_dir = TempDir::new().expect("tempdir");
            if let Some((next_id, reminders)) = &self.seeded_reminders {
                #[derive(serde::Serialize)]
                struct State<'a> {
                    next_id: u64,
                    reminders:
                        &'a std::collections::BTreeMap<u64, twitch_1337::reminders::Reminder>,
                }
                let state = State {
                    next_id: *next_id,
                    reminders,
                };
                twitch_1337::util::persist::atomic_save_ron_async(
                    &state,
                    &data_dir.path().join("reminders.ron"),
                )
                .await
                .expect("seed reminders");
            }

            if let Some(entries) = &self.seeded_leaderboard {
                let path = data_dir.path().join("leaderboard.ron");
                let contents = ron::ser::to_string(entries).expect("serialize leaderboard");
                #[expect(
                    clippy::disallowed_methods,
                    reason = "test fixtures seed files directly"
                )]
                std::fs::write(&path, contents).expect("write leaderboard.ron");
            }

            if let Some(entries) = &self.seeded_hall_of_shame {
                let path = data_dir.path().join("hall_of_shame.ron");
                let contents = ron::ser::to_string(entries).expect("serialize hall of shame");
                #[expect(
                    clippy::disallowed_methods,
                    reason = "test fixtures seed files directly"
                )]
                std::fs::write(&path, contents).expect("write hall_of_shame.ron");
            }

            for (name, content) in &self.data_files {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "test fixtures seed files directly"
                )]
                std::fs::write(data_dir.path().join(name), content).expect("seed data file");
            }

            let (adsb_mock, seventv_mock) = tokio::join!(MockServer::start(), MockServer::start());
            // When the test enables aviationstack via settings overrides and uses the
            // default base_url, redirect to the mock server so tests don't hit the
            // real API.
            if let Some(ref mut o) = self.settings_overrides
                && o.aviationstack.enabled == Some(true)
                && o.aviationstack.base_url.is_none()
            {
                o.aviationstack.base_url = Some(adsb_mock.uri());
            }
            // If the test enabled emotes via settings overrides but hasn't set a
            // base_url, redirect the 7TV API call to the wiremock server.
            if self
                .settings_overrides
                .as_ref()
                .and_then(|o| o.ai.emotes.enabled)
                == Some(true)
            {
                let o = self.settings_overrides.get_or_insert_with(Default::default);
                if o.ai.emotes.base_url.is_none() {
                    o.ai.emotes.base_url = Some(Some(seventv_mock.uri()));
                }
            }
            let llm = Arc::new(FakeLlm::new());
            let whisper = Arc::new(FakeWhisperSender::new(
                self.whisper_failure,
                std::mem::take(&mut self.whisper_blocked),
            ));
            let user_lookup: Arc<dyn UserLookup> = self.user_lookup.take().unwrap_or_else(|| {
                Arc::new(FakeUserLookup {
                    users: std::mem::take(&mut self.users),
                })
            });
            let leaderboard = Arc::new(tokio::sync::RwLock::new(
                load_leaderboard(data_dir.path()).unwrap(),
            ));
            let hall_of_shame = load_hall_of_shame(data_dir.path()).unwrap();
            let (rat_inbox, whisper_inbox) = if self.rat {
                let (tx, rx) = tokio::sync::mpsc::channel(16);
                (
                    Some(tx),
                    Some(Arc::new(FakeWhisperInbox {
                        rx: Mutex::new(Some(rx)),
                    }) as Arc<dyn WhisperInbox>),
                )
            } else {
                (None, None)
            };
            let clock = FakeClock::new(self.now);
            let channel = self.config.twitch.channel.clone();

            let transport = fake_transport::install().await;

            let mut client_cfg = ClientConfig::new_simple(StaticLoginCredentials::new(
                "bot".to_owned(),
                Some("test-token".to_owned()),
            ));
            // By default five sends within 150 ms open a second connection, which `FakeTransport` cannot serve.
            // The sixth message would be lost.
            client_cfg.time_per_message = Duration::ZERO;
            let (incoming, client) =
                TwitchIRCClient::<FakeTransport, StaticLoginCredentials>::new(client_cfg);
            let client = Arc::new(client);
            client.join(channel.clone()).expect("join");

            twitch_1337::install_crypto_provider();

            // Open settings first so we can read runtime values (e.g. aviationstack)
            // before constructing the aviation client.
            let audit = Arc::new(twitch_1337::settings::MemoryAuditLog::new());
            let (settings_store, settings_handle) =
                twitch_1337::settings::SettingsStore::open(data_dir.path(), audit, "test_chan")
                    .expect("open settings");
            // F1 reminders are on by default and poll the live Jolpica API on
            // the first tick or settings change; keep tests off the network.
            let mut o = self.settings_overrides.take().unwrap_or_default();
            o.alerts.f1.enabled.get_or_insert(false);
            normalize_test_history_overrides(&mut o);
            let actor = twitch_1337::settings::Actor {
                user_id: "test".into(),
                user_login: "test".into(),
            };
            settings_store
                .apply(o, actor)
                .await
                .expect("apply test overrides");

            let http = twitch_1337_outbound::client().build().unwrap();
            let av_settings = settings_handle.load().aviationstack.clone();
            let aviation = AviationClient::new_with_base_url(
                adsb_mock.uri(),
                adsb_mock.uri(), // adsbdb shares the same mock server in tests
                http,
            )
            .with_aviationstack(
                self.config
                    .aviationstack
                    .as_ref()
                    .map(|b| b.api_key.clone()),
                av_settings.base_url.clone(),
                av_settings.timeout_secs,
            );

            let irc_connected = Arc::new(AtomicBool::new(false));

            let ping_handle =
                twitch_1337::ping::PingHandle::load(data_dir.path(), user_lookup.clone())
                    .await
                    .expect("load pings");
            let reminders = twitch_1337::reminders::ReminderHandle::load(
                data_dir.path(),
                settings_handle.clone(),
                clock.clone(),
            )
            .await
            .expect("load reminders");

            let memory_store = twitch_1337::ai::memory::store::MemoryStore::open(
                data_dir.path(),
                settings_handle.clone(),
            )
            .await
            .expect("open memory store");

            let ai_memory = twitch_1337::ai::memory::build_ai_memory_v2(
                self.config.ai.is_some(),
                memory_store.clone(),
            )
            .await
            .expect("build ai memory v2");

            let schedule_runtime =
                twitch_1337::schedule::ScheduleRuntimeStore::open(data_dir.path()).unwrap();

            let recap_handle = if self.config.ai.is_some() {
                Some(Arc::new(
                    twitch_1337::ai::recap::RecapHandle::load(data_dir.path().to_path_buf())
                        .unwrap(),
                ))
            } else {
                None
            };

            let (aviation_tracker_tx, aviation_tracker_rx) = {
                let (tx, rx) =
                    tokio::sync::mpsc::channel::<twitch_1337::aviation::TrackerCommand>(32);
                (Some(Arc::new(tx)), Some(rx))
            };

            let primary_history_tap: Arc<
                Mutex<Option<twitch_1337::ai::chat_history::ChatHistory>>,
            > = Arc::new(Mutex::new(None));

            let emote_tracker = if !self.open_emote_tracker {
                None
            } else {
                let path = data_dir
                    .path()
                    .join(twitch_1337::emote_tracker::DB_FILENAME);
                let handle = Arc::new(
                    twitch_1337::emote_tracker::EmoteTrackerHandle::open(&path)
                        .expect("open test emote tracker"),
                );
                for (id, name) in &self.emote_catalog_seed {
                    handle
                        .upsert_emote(id, name, true, 0)
                        .await
                        .expect("seed catalog");
                }
                for meaning in &self.emote_meanings_seed {
                    handle
                        .upsert_emote_meaning(
                            &meaning.emote_id,
                            &meaning.appearance,
                            meaning.meaning.as_deref(),
                            meaning.usage.as_deref(),
                            meaning.avoid.as_deref(),
                            0,
                        )
                        .await
                        .expect("seed emote meaning");
                }
                for event in &self.emote_set_event_seed {
                    handle
                        .insert_set_event(event.clone())
                        .await
                        .expect("seed set event");
                }
                Some(handle)
            };

            // Per-agent mouths + echo suppression. Tests with a configured
            // mouth identity / fake mouths bypass production `build_mouths`
            // (which performs live Helix I/O) via the stub pair.
            let (mouths, echo) = match build_mouths_override(
                self.mouth_identity,
                self.fake_mouths,
                &self.config.twitch.username,
            ) {
                Some(pair) => pair,
                None => {
                    twitch_1337::twitch::mouth_setup::build_mouths(&self.config, data_dir.path())
                        .await
                }
            };

            let rows = twitch_1337::ai::chat_context::ChatContext::fetch(
                &settings_handle,
                self.config.ai.is_some(),
                &channel,
            )
            .await;
            let chat_ctx = twitch_1337::ai::chat_context::ChatContext::build(
                &settings_handle,
                rows,
                &echo,
                &channel,
                recap_handle.as_deref(),
            )
            .await;

            // 7TV emote grounding; `None` unless AI + `ai.emotes` + tracker.
            let emote_provider = twitch_1337::twitch::seventv::build_emote_provider(
                self.config.ai.is_some(),
                &settings_handle,
                emote_tracker.clone(),
            );

            let suspension = Arc::new(twitch_1337::suspend::SuspensionManager::new());
            let proactive: Arc<twitch_1337::ai::proactive::ProactiveHandle> = Arc::default();
            let started_at = std::time::Instant::now();

            // Shared latency cell, seeded from the (already-applied) settings.
            // Composed in `Services` so tests observe the same cell the
            // latency handler re-bases.
            let latency_value = Arc::new(AtomicU32::new(
                settings_handle.load().twitch.expected_latency,
            ));
            let bash_permits = twitch_1337::commands::bash::shared_permits(&settings_handle);
            let feedback_hub = twitch_1337::feedback::FeedbackHub::open(
                data_dir.path(),
                None,
                settings_handle.clone(),
            )
            .await
            .expect("open feedback inbox");
            let services = Services {
                clock: clock.clone(),
                llm: Arc::new(
                    twitch_1337::llm_factory::LlmRegistry::fixed(
                        llm.clone() as Arc<dyn LlmClient>,
                        settings_handle.clone(),
                    )
                    .with_keys(
                        self.config
                            .ai
                            .as_ref()
                            .map(|a| a.keys.clone())
                            .unwrap_or_default(),
                    ),
                ),
                aviation: Some(aviation),
                dhl: self.dhl_base_url.as_ref().map(|base| {
                    std::sync::Arc::new(twitch_1337::dhl::DhlClient::with_base_url(
                        twitch_1337_outbound::client().build().unwrap(),
                        base.clone(),
                        secrecy::SecretString::new("test".into()),
                    ))
                }),
                ipinfo: None,
                amp: self.amp_base_url.as_ref().map(|base| {
                    std::sync::Arc::new(twitch_1337::amp::AmpClient::with_http(
                        twitch_1337_outbound::client().build().unwrap(),
                        base.clone(),
                        "bot".to_owned(),
                        secrecy::SecretString::new("pw".into()),
                    ))
                }),
                finnhub: self.finnhub_base_url.as_ref().map(|base| {
                    std::sync::Arc::new(twitch_1337::finnhub::FinnhubClient::with_base_url(
                        twitch_1337_outbound::client().build().unwrap(),
                        base.clone(),
                        secrecy::SecretString::new("test".into()),
                    ))
                }),
                parallel_api_key: None,
                whisper: Some(whisper.clone() as Arc<dyn WhisperSender>),
                whisper_inbox,
                user_lookup,
                whisper_budget: Arc::new(twitch_1337::twitch::whisper::WhisperBudget::new(
                    clock.clone(),
                )),
                data_dir: data_dir.path().to_path_buf(),
                settings: settings_handle.clone(),
                settings_store: settings_store.clone(),
                irc_connected: irc_connected.clone(),
                latency_value: latency_value.clone(),
                channel: channel.clone(),
                bot_username: self.config.twitch.username.clone(),
                public_url: self
                    .config
                    .web
                    .enabled
                    .then(|| self.config.web.public_url.clone()),
                ai_enabled: self.config.ai.is_some(),
                started_at,
                ping: ping_handle,
                reminders: reminders.clone(),
                command_catalog: Default::default(),
                command_delegate: Default::default(),
                aurora_tools: Default::default(),
                memory_store,
                ai_memory,
                chat_ctx,
                emote_provider,
                leaderboard: leaderboard.clone(),
                hall_of_shame: Arc::new(tokio::sync::RwLock::new(hall_of_shame)),
                leaderboard_seasons: Arc::new(tokio::sync::RwLock::new(
                    load_leaderboard_seasons(data_dir.path()).unwrap(),
                )),
                aviation_tracker_tx,
                primary_history_tap: Some(primary_history_tap.clone()),
                schedule_runtime: schedule_runtime.clone(),
                emote_tracker,
                emotes_agent: Default::default(),
                twitch_channel_id: None,
                mouths,
                echo,
                suspension,
                recap: recap_handle.clone(),
                bash_permits: bash_permits.clone(),
                volanta: Arc::new(
                    twitch_1337::aviation::volanta::VolantaHub::load(data_dir.path()).unwrap(),
                ),
                github: None,
                feedback: feedback_hub.clone(),
                log_ring: Default::default(),
                proactive: proactive.clone(),
            };
            let shared_services = services.clone();
            let mut web_addr = None;
            let web_spawner = if self.config.web.enabled {
                let bind_addr: std::net::SocketAddr = self
                    .config
                    .web
                    .bind_addr
                    .parse()
                    .expect("test web.bind_addr");
                let listener = twitch_1337_web::bind(bind_addr).await.expect("bind web");
                web_addr = Some(listener.local_addr().expect("web local addr"));
                let web_clock = Arc::new(twitch_1337_web::clock::SystemClock);
                let state = twitch_1337_web::WebState::new(
                    &services,
                    twitch_1337_web::state::WebBoot {
                        sessions: Arc::new(twitch_1337_web::auth::session::SessionTable::new(
                            web_clock.clone(),
                        )),
                        helix: Arc::new(DenyHelix),
                        config: Arc::new(twitch_1337_web::config::WebConfig {
                            bind_addr: self.config.web.bind_addr.clone(),
                            public_url: self.config.web.public_url.clone(),
                            session_secret: self.config.web.session_secret.clone(),
                        }),
                        clock: web_clock,
                        broadcaster_id: Arc::from("0"),
                        client_id: secrecy::SecretString::new("test-client-id".to_owned().into()),
                        oauth: Arc::new(
                            twitch_1337_web::auth::OAuthCtx::new(
                                "test-client-id",
                                &secrecy::SecretString::new("test-secret".to_owned().into()),
                                "https://test.invalid",
                            )
                            .expect("test oauth"),
                        ),
                        signed_key: tower_cookies::Key::from(&[0x42u8; 64]),
                        avatar_cache: Arc::new(twitch_1337_web::helix::AvatarCache::new(
                            std::time::Duration::from_secs(3600),
                        )),
                        owner: Arc::new(arc_swap::ArcSwap::from_pointee(
                            self.config.twitch.owner.clone(),
                        )),
                        memory_audit: Arc::new(twitch_1337::settings::FileAuditLog::new(
                            services.memory_store.root().join("memory_audit.log"),
                        )),
                    },
                );
                let spawner: twitch_1337::WebSpawner = Box::new(move |lifecycle| {
                    let deps = twitch_1337_web::WebDeps { bind_addr, state };
                    twitch_1337_web::spawn_web_runtime(listener, deps, lifecycle)
                });
                Some(spawner)
            } else {
                None
            };

            let (shutdown_tx, shutdown_rx) = oneshot::channel();
            let mut bot_task = if let Some(registry) = self.command_registry.take() {
                tokio::spawn(twitch_1337::run_bot_with_command_registry(
                    client,
                    incoming,
                    services,
                    aviation_tracker_rx,
                    web_spawner,
                    shutdown_rx,
                    registry,
                ))
            } else {
                tokio::spawn(run_bot(
                    client,
                    incoming,
                    services,
                    aviation_tracker_rx,
                    web_spawner,
                    tracing::Span::none(),
                    shutdown_rx,
                ))
            };

            // Wait for startup instead of sleeping a fixed interval: the latency
            // handler flips `irc_connected` as its first action, and it is spawned
            // *after* `spawn_handlers` created the command handler's broadcast
            // receiver — so once the flag is set, injected messages can no longer
            // be lost to a not-yet-subscribed handler.
            let ready_deadline = tokio::time::Instant::now() + super::GENEROUS_WAIT;
            while !irc_connected.load(std::sync::atomic::Ordering::Relaxed) {
                assert!(
                    tokio::time::Instant::now() < ready_deadline,
                    "bot did not become ready within {:?}",
                    super::GENEROUS_WAIT
                );
                tokio::select! {
                    result = &mut bot_task => {
                        panic!("bot stopped before becoming ready: {result:?}");
                    }
                    () = tokio::time::sleep(Duration::from_millis(1)) => {}
                }
            }

            TestBot {
                transport,
                clock,
                data_dir,
                adsb_mock,
                seventv_mock,
                llm,
                whisper,
                rat_inbox,
                channel,
                irc_connected,
                primary_history_tap,
                schedule_runtime,
                settings: settings_handle,
                settings_store: settings_store.clone(),
                latency_value,
                bash_permits,
                feedback: feedback_hub,
                reminders,
                services: shared_services,
                proactive,
                mouth_script: self.mouth_script,
                leaderboard,
                web_addr,
                shutdown: Some(shutdown_tx),
                bot_task: Some(bot_task),
            }
        })
    }
}

impl Default for TestBotBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl TestBot {
    /// Shared EMA latency cell. The latency handler re-bases this on
    /// dashboard edits of `twitch.expected_latency`; tests poll it to
    /// observe live-apply.
    pub fn latency_value(&self) -> Arc<AtomicU32> {
        Arc::clone(&self.latency_value)
    }

    /// `http://<bound addr><path>` of the dashboard. Panics without `with_web`.
    pub fn web_url(&self, path: &str) -> String {
        let addr = self.web_addr.expect("bot spawned without with_web");
        format!("http://{addr}{path}")
    }

    pub async fn send(&self, user: &str, text: &str) {
        let line = privmsg(&self.channel, user, text);
        self.transport.inject.send(line).await.expect("inject");
    }

    /// Inject a PRIVMSG into a specific channel (not necessarily the primary).
    pub async fn send_to(&self, channel: &str, user: &str, text: &str) {
        let line = privmsg(channel, user, text);
        self.transport.inject.send(line).await.expect("inject");
    }

    /// Alias for [`Self::send_to`] matching emote-usage test naming.
    pub async fn send_privmsg_to(&self, channel: &str, user: &str, text: &str) {
        self.send_to(channel, user, text).await;
    }

    pub async fn send_reply(&self, user: &str, text: &str, parent_user: &str, parent_text: &str) {
        let line = reply_privmsg(&self.channel, user, text, parent_user, parent_text);
        self.transport.inject.send(line).await.expect("inject");
    }

    /// Reply whose parent identity is a known mouth (login + user id).
    pub async fn send_reply_to_mouth(
        &self,
        user: &str,
        text: &str,
        parent_user: &str,
        parent_user_id: &str,
        parent_text: &str,
    ) {
        // Twitch reply UI prefixes the body with `@parent`. Tests must send
        // that shape or they hide command-vs-follow-up bugs.
        let body = format!("@{parent_user} {text}");
        let line = reply_privmsg_with_parent_id(
            &self.channel,
            user,
            &body,
            parent_user,
            parent_user_id,
            parent_text,
        );
        self.transport.inject.send(line).await.expect("inject");
    }

    pub async fn send_at(&self, user: &str, text: &str, tmi_ts_ms: i64) {
        let line = privmsg_at(&self.channel, user, text, tmi_ts_ms);
        self.transport.inject.send(line).await.expect("inject");
    }

    /// Inject a PRIVMSG with a caller-supplied `user-id` IRCv3 tag. Used by
    /// memory tests to drive the extractor's permission matrix, which gates
    /// on the numeric speaker id rather than the display name.
    pub async fn send_privmsg_as(&self, user: &str, user_id: &str, text: &str) {
        let line = privmsg_with(&self.channel, user, text, &[("user-id", user_id)]);
        self.transport.inject.send(line).await.expect("inject");
    }

    /// Inject a PRIVMSG with caller-supplied `user-id` and `id` (the Twitch
    /// message id) tags. Used by echo tests to replay a message the bot's own
    /// mouth sent, carrying the message id Helix reported back.
    pub async fn send_privmsg_with_id(
        &self,
        user: &str,
        user_id: &str,
        message_id: &str,
        text: &str,
    ) {
        let line = privmsg_with(
            &self.channel,
            user,
            text,
            &[("user-id", user_id), ("id", message_id)],
        );
        self.transport.inject.send(line).await.expect("inject");
    }

    pub async fn send_as_broadcaster(&self, user: &str, text: &str) {
        let line = privmsg_as_broadcaster(&self.channel, user, text);
        self.transport.inject.send(line).await.expect("inject");
    }

    pub async fn send_as_mod(&self, user: &str, text: &str) {
        let line = privmsg_as_mod(&self.channel, user, text);
        self.transport.inject.send(line).await.expect("inject");
    }

    pub async fn expect_say(&mut self, timeout: Duration) -> String {
        let timeout = timeout.max(MIN_OUTPUT_TIMEOUT);
        loop {
            let raw = tokio::time::timeout(timeout, self.transport.capture.recv())
                .await
                .expect("timed out waiting for outgoing message")
                .expect("transport closed");
            // Filter out handshake + JOIN/CAP/PASS/NICK noise — tests care about PRIVMSGs.
            if raw.contains("PRIVMSG") {
                return parse_privmsg_text(&raw);
            }
        }
    }

    /// `expect_say` with the leading `". "` stripped that `say_in_reply_to`
    /// inserts to defeat command injection. Use when assertions don't care
    /// about the prefix.
    pub async fn expect_reply(&mut self, timeout: Duration) -> String {
        let out = self.expect_say(timeout).await;
        out.strip_prefix(". ").map(str::to_owned).unwrap_or(out)
    }

    /// Wait for an outgoing PRIVMSG and return `(channel, body)`. The channel
    /// is the IRC `#chan` argument with the leading `#` stripped.
    pub async fn expect_say_full(&mut self, timeout: Duration) -> (String, String) {
        let timeout = timeout.max(MIN_OUTPUT_TIMEOUT);
        loop {
            let raw = tokio::time::timeout(timeout, self.transport.capture.recv())
                .await
                .expect("timed out waiting for outgoing message")
                .expect("transport closed");
            if !raw.contains("PRIVMSG") {
                continue;
            }
            // PRIVMSG #chan :body  (no tags on outbound from TwitchIRCClient::say)
            let after = raw.split_once("PRIVMSG ").expect("PRIVMSG format").1;
            let (chan_with_hash, rest) = after.split_once(' ').expect("PRIVMSG channel/body");
            let channel = chan_with_hash.trim_start_matches('#').to_owned();
            let body = rest
                .trim_start_matches(':')
                .trim_end_matches(['\r', '\n'])
                .to_owned();
            return (channel, body);
        }
    }

    pub async fn expect_whisper(&self, timeout: Duration) -> WhisperRecord {
        self.whisper.expect(timeout.max(MIN_OUTPUT_TIMEOUT)).await
    }

    /// Deliver a whisper to the bot through the Rat's fake EventSub inbox.
    /// Panics without `with_rat`.
    pub async fn whisper_to_bot(&self, from_user_id: &str, from_login: &str, text: &str) {
        self.rat_inbox
            .as_ref()
            .expect("bot spawned without with_rat")
            .send(InboundWhisper {
                from_user_id: from_user_id.to_owned(),
                from_login: from_login.to_owned(),
                text: text.to_owned(),
                whisper_id: format!("w-{from_user_id}-{}", text.len()),
            })
            .await
            .expect("rat inbox");
    }

    pub async fn expect_silent(&mut self, dur: Duration) {
        let deadline = tokio::time::Instant::now() + dur;
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(
                deadline - tokio::time::Instant::now(),
                self.transport.capture.recv(),
            )
            .await
            {
                Err(_) => return, // no message => silence => pass
                Ok(None) => panic!("transport closed"),
                Ok(Some(raw)) => {
                    if raw.contains("PRIVMSG") {
                        panic!("expected silence, got PRIVMSG: {raw}");
                    }
                    // Ignore non-PRIVMSG framing noise.
                }
            }
        }
    }

    /// The live primary chat-history buffer. Holding its lock pauses whoever
    /// records next. Panics when AI / chat history are disabled.
    pub async fn primary_history(&self) -> twitch_1337::ai::chat_history::ChatHistory {
        let tap = self.primary_history_tap.lock().await;
        tap.clone().expect("chat history enabled")
    }

    /// Snapshot the primary chat-history buffer. Returns an empty `Vec` when
    /// AI / chat history are disabled (the tap is never filled in that case).
    /// Used to assert chat-history identity (`display_name`, `user_id`, etc.).
    pub async fn primary_history_snapshot(
        &self,
    ) -> Vec<twitch_1337::ai::chat_history::ChatHistoryEntry> {
        let tap = self.primary_history_tap.lock().await;
        match tap.as_ref() {
            Some(history) => history.lock().await.snapshot(),
            None => Vec::new(),
        }
    }

    /// Entry count of the primary chat-history buffer. Used by echo-guard
    /// tests that only need to assert "did this message get recorded at
    /// all", not inspect specific entries.
    pub async fn primary_history_len(&self) -> usize {
        self.primary_history_snapshot().await.len()
    }

    /// Send the stop signal without waiting; [`Self::shutdown`] still has to
    /// be awaited.
    pub fn request_stop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            tx.send(()).ok();
        }
    }

    /// Wait for a bot that ends by itself. Panics with its error.
    pub async fn expect_exit(&mut self) {
        let handle = self.bot_task.take().expect("bot runs");
        match tokio::time::timeout(super::GENEROUS_WAIT, handle).await {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(e))) => panic!("bot exited with error: {e:?}"),
            Ok(Err(e)) => panic!("bot task panicked: {e:?}"),
            Err(_) => panic!("bot did not exit"),
        }
    }

    /// Stop the bot and wait for it. Panics when the stop uses up the
    /// supervisor's drain window: production then aborts the leftover tasks
    /// with a warning, but here it means that some wait ignores the stop.
    pub async fn shutdown(mut self) {
        const DRAIN_WINDOW: Duration = Duration::from_secs(5);
        self.request_stop();
        if let Some(handle) = self.bot_task.take() {
            match tokio::time::timeout(DRAIN_WINDOW, handle).await {
                Ok(Ok(Ok(()))) => {}
                Ok(Ok(Err(e))) => panic!("bot exited with error: {e:?}"),
                Ok(Err(e)) => panic!("bot task panicked: {e:?}"),
                Err(_) => panic!("bot shutdown used up its drain window"),
            }
        }
    }

    // -------------------------------------------------------------------------
    // T16 helpers: v2 memory filesystem accessors
    // -------------------------------------------------------------------------

    /// Path to `$DATA_DIR/memories/`.
    pub fn memories_dir(&self) -> std::path::PathBuf {
        self.data_dir.path().join("memories")
    }

    /// Path to `$DATA_DIR/memories/transcripts/`.
    pub fn transcripts_dir(&self) -> std::path::PathBuf {
        self.memories_dir().join("transcripts")
    }

    /// Read a memory file at `$DATA_DIR/memories/<rel>` and strip the
    /// frontmatter header (`---\n…\n---\n`), returning only the body.
    /// Panics if the file is unreadable.
    pub async fn read_memory_file(&self, rel: &str) -> String {
        let raw = tokio::fs::read_to_string(self.memories_dir().join(rel))
            .await
            .unwrap_or_default();
        raw.split_once("\n---\n")
            .map(|(_, body)| body.to_string())
            .unwrap_or(raw)
    }

    /// Poll `$DATA_DIR/memories/transcripts/today.md` until it contains
    /// `text` or `timeout` elapses (panics on timeout).
    pub async fn wait_until_transcript_contains(&self, text: &str, timeout: Duration) {
        // Floor the caller's budget to the shared generous deadline: this only
        // bounds how long to wait before failing, so widening it never weakens
        // the assertion (returns the instant the text appears).
        let timeout = timeout.max(super::GENEROUS_WAIT);
        let path = self.transcripts_dir().join("today.md");
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if tokio::fs::read_to_string(&path)
                .await
                .is_ok_and(|s| s.contains(text))
            {
                return;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("transcript did not contain {text:?} within {timeout:?}");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Poll `usage_events` until at least `min_count` rows exist or `timeout`
    /// elapses.
    pub async fn wait_usage_events(&self, min_count: usize, timeout: Duration) -> EyreResult<()> {
        let path = self
            .data_dir
            .path()
            .join(twitch_1337::emote_tracker::DB_FILENAME);
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let n = count_usage_events_sync(&path)?;
            if n >= min_count {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                eyre::bail!("timed out waiting for {min_count} usage rows (got {n})");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Return the number of `usage_events` rows with `flagged = 1`.
    pub fn usage_flagged_count(&self) -> EyreResult<usize> {
        let path = self
            .data_dir
            .path()
            .join(twitch_1337::emote_tracker::DB_FILENAME);
        flagged_usage_count_sync(&path)
    }

    /// Open fresh v2 memory handles on the same `data_dir` and run the
    /// dreamer ritual for `yesterday`. Uses `self.settings` so that any
    /// `with_settings` overrides applied at build time are visible to the
    /// ritual (e.g. `ai.dreamer.max_writes_per_turn`).
    pub async fn run_ritual_for(&self, yesterday: jiff::civil::Date) {
        use twitch_1337::ai::memory::{
            run_ritual, store::MemoryStore as StoreV2, transcript::TranscriptWriter,
        };

        let store = StoreV2::open(self.data_dir.path(), self.settings.clone())
            .await
            .expect("open store for ritual");
        let transcript = TranscriptWriter::open(store.memories_dir())
            .await
            .expect("open transcript for ritual");

        let registry = twitch_1337::llm_factory::LlmRegistry::fixed(
            self.llm.clone() as Arc<dyn llm::LlmClient>,
            self.settings.clone(),
        );
        run_ritual(&registry, &store, &transcript, &self.settings, yesterday)
            .await
            .expect("ritual ok");
    }
}

/// Stub `Mouth`: performs no I/O and reports every send as delivered under a
/// fixed login + Helix message id, so tests can drive the post-speak
/// bookkeeping (history row, `EchoGuard::register`) without a Helix server.
pub struct FakeMouth {
    login: String,
    user_id: String,
    message_id: String,
    script: Arc<MouthScript>,
}

/// What the fake Mouths were told to say, and how their next sends go.
#[derive(Default)]
pub struct MouthScript {
    pub requests: std::sync::Mutex<Vec<SpokenRequest>>,
    /// Errors for the next sends.
    pub failures: std::sync::Mutex<std::collections::VecDeque<SpeakError>>,
    /// Lock it to keep a send open.
    pub gate: tokio::sync::Mutex<()>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SpokenRequest {
    pub broadcaster_id: String,
    pub text: String,
    pub reply_to: Option<String>,
}

#[async_trait]
impl Mouth for FakeMouth {
    async fn speak(&self, req: SpeakRequest<'_>) -> std::result::Result<SpokenMessage, SpeakError> {
        // Mirror HelixMouth: a trim-empty payload never hits the wire.
        if req.text.trim().is_empty() {
            return Err(SpeakError::Empty);
        }
        self.script.requests.lock().unwrap().push(SpokenRequest {
            broadcaster_id: req.broadcaster_id.to_owned(),
            text: req.text,
            reply_to: req.reply_parent_message_id,
        });
        drop(self.script.gate.lock().await);
        if let Some(error) = self.script.failures.lock().unwrap().pop_front() {
            return Err(error);
        }
        Ok(SpokenMessage {
            message_id: Some(self.message_id.clone()),
            login: self.login.clone(),
        })
    }

    fn login(&self) -> &str {
        &self.login
    }
}

/// Assemble the fixed `MouthRouter` + `EchoGuard` pair injected into
/// `Services` from the builder's mouth configuration. `None` when the test
/// configured neither — the builder then falls back to production
/// `build_mouths`.
fn build_mouths_override(
    identity: Option<(String, String)>,
    fake_mouths: Vec<(Agent, FakeMouth)>,
    utility_login: &str,
) -> Option<(Arc<MouthRouter>, Arc<EchoGuard>)> {
    if identity.is_none() && fake_mouths.is_empty() {
        return None;
    }

    let mut identities = MouthIdentities::default();
    if let Some((login, user_id)) = &identity {
        // Echo-only identity: still filtered by `is_mouth`, but no agent
        // mapping so a reply to it cannot start a Follow-up.
        identities.logins.insert(login.to_ascii_lowercase());
        identities.user_ids.insert(user_id.to_owned());
    }
    for (agent, mouth) in &fake_mouths {
        identities.register(*agent, &mouth.login, Some(&mouth.user_id));
    }

    let mut router = MouthRouter {
        aurora: None,
        grok: None,
    };
    for (agent, mouth) in fake_mouths {
        let mouth: Arc<dyn Mouth> = Arc::new(mouth);
        match agent {
            Agent::Aurora => router.aurora = Some(mouth),
            Agent::Grok => router.grok = Some(mouth),
            Agent::Utility => panic!("Agent::Utility has no mouth — it speaks over utility IRC"),
        }
    }

    Some((
        Arc::new(router),
        Arc::new(EchoGuard::new(identities, utility_login)),
    ))
}

#[derive(Debug, Clone)]
pub struct WhisperRecord {
    pub to_user_id: String,
    pub message: String,
}

#[derive(Default)]
struct FakeWhisperState {
    known_recipients: HashSet<String>,
    records: VecDeque<WhisperRecord>,
}

pub struct FakeWhisperSender {
    state: Mutex<FakeWhisperState>,
    notify: Notify,
    fail: bool,
    blocked: HashSet<String>,
}

impl FakeWhisperSender {
    fn new(fail: bool, blocked: HashSet<String>) -> Self {
        Self {
            state: Mutex::new(FakeWhisperState::default()),
            notify: Notify::new(),
            fail,
            blocked,
        }
    }

    async fn expect(&self, timeout: Duration) -> WhisperRecord {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Some(record) = self.state.lock().await.records.pop_front() {
                return record;
            }

            let now = tokio::time::Instant::now();
            assert!(now < deadline, "timed out waiting for whisper");
            tokio::time::timeout(deadline - now, self.notify.notified())
                .await
                .expect("timed out waiting for whisper");
        }
    }
}

#[async_trait]
impl WhisperSender for FakeWhisperSender {
    async fn send_whisper(
        &self,
        to_user_id: &str,
        message: &str,
    ) -> std::result::Result<String, WhisperError> {
        if self.fail {
            return Err(WhisperError::unavailable(
                "test whisper sender is not authenticated",
            ));
        }
        if self.blocked.contains(to_user_id) {
            return Err(WhisperError::Api {
                status: reqwest::StatusCode::BAD_REQUEST,
                body: "the recipient's settings prevent this sender from whispering them".into(),
            });
        }

        let mut state = self.state.lock().await;
        let known_recipient = state.known_recipients.contains(to_user_id);
        let message = whisper::truncate_whisper_message(message, known_recipient);
        state.known_recipients.insert(to_user_id.to_owned());
        state.records.push_back(WhisperRecord {
            to_user_id: to_user_id.to_owned(),
            message: message.clone(),
        });
        self.notify.notify_waiters();
        Ok(message)
    }

    async fn knows_recipient(&self, to_user_id: &str) -> bool {
        self.state
            .lock()
            .await
            .known_recipients
            .contains(to_user_id)
    }
}

/// Channel-fed stand-in for the EventSub whisper inbox.
struct FakeWhisperInbox {
    rx: Mutex<Option<tokio::sync::mpsc::Receiver<InboundWhisper>>>,
}

#[async_trait]
impl WhisperInbox for FakeWhisperInbox {
    async fn run(
        &self,
        tx: tokio::sync::mpsc::Sender<InboundWhisper>,
        lifecycle: twitch_1337::lifecycle::Lifecycle,
    ) {
        let Some(mut rx) = self.rx.lock().await.take() else {
            lifecycle.wait_for_cancellation().await;
            return;
        };
        loop {
            tokio::select! {
                biased;
                _ = lifecycle.wait_for_cancellation() => return,
                whisper = rx.recv() => match whisper {
                    Some(whisper) => {
                        if tx.send(whisper).await.is_err() {
                            return;
                        }
                    }
                    // The test dropped its sender: idle until shutdown, as
                    // the real inbox never returns early.
                    None => {
                        lifecycle.wait_for_cancellation().await;
                        return;
                    }
                },
            }
        }
    }

    fn connected(&self) -> bool {
        true
    }
}

/// Helix user lookup over a fixed login → id table.
struct FakeUserLookup {
    users: HashMap<String, String>,
}

#[async_trait]
impl UserLookup for FakeUserLookup {
    async fn user_id_by_login(
        &self,
        login: &str,
    ) -> std::result::Result<Option<String>, UserLookupError> {
        Ok(self.users.get(login).cloned())
    }

    async fn logins_by_ids(
        &self,
        ids: &[&str],
    ) -> std::result::Result<HashMap<String, String>, UserLookupError> {
        Ok(self
            .users
            .iter()
            .filter(|(_, id)| ids.contains(&id.as_str()))
            .map(|(login, id)| (id.clone(), login.clone()))
            .collect())
    }
}

fn count_usage_events_sync(path: &std::path::Path) -> EyreResult<usize> {
    let conn = rusqlite::Connection::open(path)?;
    let n: i64 = conn.query_row("SELECT COUNT(*) FROM usage_events", [], |r| r.get(0))?;
    Ok(n as usize)
}

fn flagged_usage_count_sync(path: &std::path::Path) -> EyreResult<usize> {
    let conn = rusqlite::Connection::open(path)?;
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM usage_events WHERE flagged = 1",
        [],
        |r| r.get(0),
    )?;
    Ok(n as usize)
}

/// Stub `HelixClient` that knows no users. Core tests only reach public
/// pages, which never look a user up.
struct DenyHelix;

#[async_trait]
impl twitch_1337_web::helix::HelixClient for DenyHelix {
    async fn fetch_user_by_id(
        &self,
        _id: &str,
    ) -> eyre::Result<Option<twitch_1337_web::helix::HelixUser>> {
        Ok(None)
    }

    async fn fetch_user_by_login(
        &self,
        _login: &str,
    ) -> eyre::Result<Option<twitch_1337_web::helix::HelixUser>> {
        Ok(None)
    }
}
