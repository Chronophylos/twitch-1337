//! Emotes agent: writes German Emote Meanings from a static 7TV frame, the
//! name, post-window usage count and up to 20 matched transcript lines
//! (ADR-0014). Needs a vision-capable Chat profile, resolved per call via
//! `LlmRegistry`. Runs on add, at its Berlin `run_at`, on Regenerate and on
//! owner Run now; `enabled`, `batch_size`, `min_usages` and `tryout_hours`
//! apply live. Editor changes set Curated Field bits; automatic writes never
//! replace curated fields until Unlock.

mod context;
mod generator;
mod queue;
mod scheduler;

use std::sync::Arc;

use eyre::Result;
use jiff::SignedDuration;
use jiff::civil::Time;
use tracing::{Instrument as _, info, info_span, warn};

use crate::emote_tracker::{EmoteTrackerHandle, PostWindowFilter};
use crate::lifecycle::Lifecycle;
use crate::llm_factory::LlmRegistry;
use crate::settings::SettingsHandle;
use crate::util::clock::Clock;
use crate::util::to_berlin;

pub use queue::EmotesAgentHandle;
pub use scheduler::EmoteWork;

const DISABLED_RECHECK_SECS: i64 = 300;
const THIRTY_DAYS_MS: i64 = 30 * 24 * 60 * 60 * 1000;

/// Background worker for on-add, manual and nightly generation. All expensive
/// work happens here; producers only use the bounded [`EmotesAgentHandle`].
pub struct EmotesAgent {
    handle: EmotesAgentHandle,
    generator: generator::Generator,
    tracker: Arc<EmoteTrackerHandle>,
    settings: SettingsHandle,
    clock: Arc<dyn Clock>,
    lifecycle: Lifecycle,
}

impl EmotesAgent {
    #[expect(
        clippy::too_many_arguments,
        reason = "composition root wires shared agent dependencies once"
    )]
    pub fn new(
        handle: EmotesAgentHandle,
        registry: Arc<LlmRegistry>,
        settings: SettingsHandle,
        tracker: Arc<EmoteTrackerHandle>,
        clock: Arc<dyn Clock>,
        transcripts_dir: std::path::PathBuf,
        http: reqwest::Client,
        cdn_http: reqwest::Client,
        lifecycle: Lifecycle,
    ) -> Self {
        let generator = generator::Generator::new(
            registry,
            settings.clone(),
            tracker.clone(),
            clock.clone(),
            transcripts_dir,
            http,
            cdn_http,
        );
        Self {
            handle,
            generator,
            tracker,
            settings,
            clock,
            lifecycle,
        }
    }

    pub fn spawn(self) -> tokio::task::JoinHandle<()> {
        tokio::spawn(self.run())
    }

    async fn run(self) {
        let mut added = self.tracker.subscribe_added();
        let mut settings_changes = self.settings.subscribe();
        loop {
            if self.lifecycle.is_cancelled() {
                return;
            }
            let snapshot = self.settings.load();
            let enabled = snapshot.ai.emotes_agent.enabled;
            let run_at = snapshot.ai.emotes_agent.run_at.clone();
            drop(snapshot);
            let now = self.clock.now_utc();
            let target = if enabled {
                match Time::strptime("%H:%M", &run_at) {
                    Ok(time) => scheduler::next_run_at(to_berlin(now), time),
                    Err(error) => {
                        warn!(?error, %run_at, "invalid ai.emotes_agent.run_at; Emotes agent paused");
                        None
                    }
                }
            } else {
                None
            };
            let wake_at = target.unwrap_or(now + SignedDuration::from_secs(DISABLED_RECHECK_SECS));

            enum Wake {
                Added(crate::emote_tracker::EmoteAdded),
                Request(queue::EmoteAgentRequest),
                Nightly,
                Settings,
                Closed,
            }
            let wake = tokio::select! {
                biased;
                _ = self.lifecycle.wait_for_cancellation() => return,
                _ = settings_changes.next() => Wake::Settings,
                notice = added.recv() => match notice {
                    Ok(notice) => Wake::Added(notice),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        crate::util::observability::metrics::broadcast_lagged("emotes_agent", skipped);
                        continue;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => Wake::Closed,
                },
                request = self.handle.recv() => request.map_or(Wake::Closed, Wake::Request),
                _ = self.clock.sleep_until(wake_at) => Wake::Nightly,
            };
            if self.lifecycle.is_cancelled() {
                return;
            }
            if matches!(wake, Wake::Closed) {
                return;
            }
            let work = async {
                match wake {
                    Wake::Added(notice) => {
                        self.generate_logged(EmoteWork {
                            emote_id: notice.emote_id,
                            name: notice.name,
                        })
                        .await;
                    }
                    Wake::Request(queue::EmoteAgentRequest::Emote { emote_id, name }) => {
                        self.generate_logged(EmoteWork { emote_id, name }).await;
                    }
                    Wake::Request(queue::EmoteAgentRequest::RunNow) | Wake::Nightly => {
                        async {
                            if let Err(error) = self.run_nightly_batch().await {
                                crate::log_handled!(warn, error, "Emotes nightly batch failed");
                            }
                        }
                        .instrument(info_span!(parent: None, "emotes.batch", ai.agent = "emotes"))
                        .await;
                    }
                    Wake::Settings | Wake::Closed => {}
                }
            };
            // One image or model request can outlast the drain window. An
            // emote dropped here is queued again by the next nightly batch.
            tokio::select! {
                biased;
                _ = self.lifecycle.wait_for_cancellation() => return,
                () = work => {}
            }
        }
    }

    async fn generate_logged(&self, work: EmoteWork) {
        let id = work.emote_id.clone();
        async {
            if let Err(error) = self.generator.generate(&work.emote_id, &work.name).await {
                crate::log_handled!(warn, error, emote_id = %work.emote_id, "Emotes generation failed");
            }
        }
        .instrument(info_span!(
            parent: None,
            "emotes.generate",
            ai.agent = "emotes",
            emote.id = %id,
        ))
        .await;
    }

    /// Run one live-configured, capped priority batch. Individual generation
    /// failures leave their rows unchanged and do not abort the rest.
    pub async fn run_nightly_batch(&self) -> Result<usize> {
        let snapshot = self.settings.load();
        let config = snapshot.ai.emotes_agent.clone();
        let deny_user_ids = snapshot.twitch.emote_usage_deny_list.clone();
        drop(snapshot);
        if !config.enabled || self.lifecycle.is_cancelled() {
            return Ok(0);
        }
        let now = self.clock.now_utc().as_millisecond();
        let filter = PostWindowFilter {
            since_ms: now.saturating_sub(THIRTY_DAYS_MS),
            tryout_ms: i64::from(config.tryout_hours).saturating_mul(3_600_000),
            deny_user_ids,
        };
        let active = self.tracker.list_active_emotes().await?;
        let meanings = self.tracker.list_all_emote_meanings().await?;
        let counts = self.tracker.post_window_usage_counts(filter).await?;
        let globals = match self.generator.global_emotes().await {
            Ok(globals) => globals,
            Err(error) => {
                warn!(
                    ?error,
                    "Emotes global set fetch failed; skipping global tier"
                );
                Vec::new()
            }
        };
        let work = scheduler::select_batch(
            &active,
            &meanings,
            &counts,
            &globals,
            now,
            config.min_usages,
            config.batch_size,
        );
        let mut generated = 0;
        for item in work {
            if self.lifecycle.is_cancelled() || !self.settings.load().ai.emotes_agent.enabled {
                break;
            }
            match self.generator.generate(&item.emote_id, &item.name).await {
                Ok(true) => generated += 1,
                Ok(false) => {}
                Err(error) => {
                    crate::log_handled!(warn, error, emote_id = %item.emote_id, "Emotes batch item failed");
                }
            }
        }
        if generated > 0 {
            info!(generated, "Emotes meanings generated");
        }
        Ok(generated)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use jiff::Timestamp;
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[derive(Clone)]
    struct FixedClock(Timestamp);

    #[async_trait]
    impl Clock for FixedClock {
        fn now_utc(&self) -> Timestamp {
            self.0
        }
        async fn sleep_until(&self, target: Timestamp) {
            let delay = std::time::Duration::try_from(target - Timestamp::now())
                .unwrap_or(std::time::Duration::ZERO);
            tokio::time::sleep(delay).await;
        }
    }

    const DAY_MS: i64 = 86_400_000;

    /// Agent on a fixed clock, every HTTP backend on `server`, with one
    /// active channel emote `id`. The vision model answers `appearance: neu`;
    /// `global` is the 7TV global-set response, fetched once per batch.
    async fn agent(
        server: &MockServer,
        dir: &tempfile::TempDir,
        id: &str,
        min_usages: u32,
        global: ResponseTemplate,
    ) -> (EmotesAgent, Arc<EmoteTrackerHandle>, Timestamp) {
        crate::install_crypto_provider();
        let tracker = Arc::new(EmoteTrackerHandle::open(&dir.path().join("emotes.db")).unwrap());
        tracker.upsert_emote(id, "Kappa", true, 1).await.unwrap();
        let mut settings = crate::settings::Settings::compiled_defaults();
        settings.ai.emotes_agent.enabled = true;
        settings.ai.emotes_agent.min_usages = min_usages;
        settings.ai.emotes = Some(crate::settings::AiEmotes {
            base_url: Some(server.uri()),
            ..Default::default()
        });
        settings.ai.profiles[0].provider = crate::settings::AiProvider::OpenAiCompatible;
        settings.ai.profiles[0].key = Some("k".into());
        settings.ai.profiles[0].base_url = Some(format!("{}/v1", server.uri()));
        settings.ai.profiles[0].model = "vision-test".into();
        let settings = SettingsHandle::from_settings(settings);
        let fixed = Timestamp::from_millisecond(50 * DAY_MS).unwrap();
        let clock: Arc<dyn Clock> = Arc::new(FixedClock(fixed));
        let mut agent = EmotesAgent::new(
            EmotesAgentHandle::default(),
            Arc::new(LlmRegistry::new(None, settings.clone()).with_keys(
                std::collections::HashMap::from([(
                    "k".to_string(),
                    secrecy::SecretString::from("test-key"),
                )]),
            )),
            settings,
            tracker.clone(),
            clock,
            dir.path().join("transcripts"),
            reqwest::Client::new(),
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("redirect-free CDN client"),
            Lifecycle::new(),
        );
        agent.generator.cdn_base = format!("{}/emote", server.uri());

        Mock::given(method("GET"))
            .and(path("/emote-sets/global"))
            .respond_with(global)
            .expect(1)
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/emote/{id}/2x_static.webp")))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "image/webp")
                    .set_body_bytes(b"webp"),
            )
            .mount(server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{"message": {"content": "{\"appearance\":\"neu\",\"meaning\":null,\"usage\":null,\"avoid\":null}"}}]
            })))
            .mount(server)
            .await;
        (agent, tracker, fixed)
    }

    #[tokio::test]
    async fn global_fetch_failure_does_not_abort_channel_generation() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let (agent, tracker, _) = agent(&server, &dir, "new", 10, ResponseTemplate::new(500)).await;

        assert_eq!(agent.run_nightly_batch().await.unwrap(), 1);
        assert_eq!(
            tracker
                .get_emote_meaning("new")
                .await
                .unwrap()
                .unwrap()
                .appearance,
            "neu"
        );
    }

    #[tokio::test]
    async fn shutdown_drops_a_stalled_batch() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let stalled = ResponseTemplate::new(200).set_delay(std::time::Duration::from_secs(600));
        let (agent, _tracker, _) = agent(&server, &dir, "new", 10, stalled).await;
        let lifecycle = agent.lifecycle.clone();
        let run = tokio::spawn(agent.run());
        while server.received_requests().await.unwrap().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        lifecycle.request_graceful_stop();
        tokio::time::timeout(std::time::Duration::from_secs(5), run)
            .await
            .expect("Emotes agent outlived shutdown")
            .unwrap();
    }

    /// Chat usage from the last 30 days counts toward the regeneration floor:
    /// a row generated without context is redone once the emote is used.
    #[tokio::test]
    async fn recent_usage_queues_a_contextless_row() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let global = ResponseTemplate::new(200).set_body_json(json!({"emotes": []}));
        let (agent, tracker, now) = agent(&server, &dir, "ctx", 1, global).await;
        tracker
            .apply_generated_meaning(crate::emote_tracker::GeneratedMeaning {
                emote_id: "ctx".into(),
                name: "Kappa".into(),
                appearance: "alt".into(),
                meaning: None,
                usage: None,
                avoid: None,
                generated_at: now.as_millisecond() - 10 * DAY_MS,
                context_lines: 0,
                usage_count: 0,
            })
            .await
            .unwrap();
        tracker
            .insert_usage_events(vec![crate::emote_tracker::NewUsageEvent {
                message_id: None,
                at: now.as_millisecond() - 2 * DAY_MS,
                emote_id: "ctx".into(),
                twitch_user_id: "42".into(),
                login: Some("alice".into()),
                flagged: false,
            }])
            .await
            .unwrap();

        assert_eq!(agent.run_nightly_batch().await.unwrap(), 1);
        let row = tracker.get_emote_meaning("ctx").await.unwrap().unwrap();
        assert_eq!(row.appearance, "neu");
    }
}
