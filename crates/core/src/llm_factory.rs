//! Resolves a profile name to a live [`LlmClient`].
//!
//! Every chat AI client is resolved per call, cached by (provider, base_url,
//! key name), so editing a profile or changing an agent's profile selection
//! applies on the next turn without a restart. Profiles store a key *name*
//! from `[ai.keys]` in config.toml, never the secret, so switching providers
//! from the dashboard never touches config.toml. Agents never override a
//! profile's model / effort / tier; pick another profile instead.
//!
//! A profile may name a fallback, for a server that is not always on. Its
//! endpoint is then checked before use (`GET /models`, reused for
//! [`AVAILABILITY_TTL`]), and while it is down callers get the fallback
//! profile and its client. The switch happens here and not after a failed
//! request, so the timeout, image support and price of a Turn always belong
//! to the model that answers it. An endpoint that goes down in between fails
//! that one request.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use indexmap::IndexMap;
use llm::decision::{
    DecisionRequest, DecisionResponse, Question, StatePart, decide, decisions_endpoint,
};
use llm::{ChatCompletionRequest, LlmClient, LlmError, Message, OpenAiClient, TraceIds};
use parking_lot::Mutex;
use reqwest::StatusCode;
use reqwest::header::{AUTHORIZATION, HeaderValue};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use thiserror::Error;
use tokio::time::Instant;
use tracing::{error, info, warn};

use crate::config::AiBootstrap;
use crate::settings::ai::{AiProfile, ProfileKind};
use crate::settings::provider::{AiProvider, ModelListing};
use crate::settings::{Settings, SettingsHandle};
use twitch_1337_outbound::{BodyError, SendTraced as _, read_capped};

/// One client per endpoint identity. Model, timeout, effort and tier are
/// per-request, so two profiles differing only in those share a client.
type CacheKey = (AiProvider, Option<String>, Option<String>);

fn cache_key(prof: &AiProfile) -> CacheKey {
    (prof.provider, prof.base_url.clone(), prof.key.clone())
}

/// How long one check of an endpoint counts.
const AVAILABILITY_TTL: Duration = Duration::from_secs(30);
/// A viewer waits for this check.
const AVAILABILITY_TIMEOUT: Duration = Duration::from_secs(2);

struct Availability {
    up: bool,
    checked_at: Instant,
}

/// A failed non-persisting profile check. Key-selection failures stay typed so
/// each Surface can explain them without inspecting log strings.
#[derive(Debug, Error)]
pub enum ProfileTestError {
    #[error("profile names key {0:?}, but config.toml has no matching [ai.keys] entry")]
    UnknownKey(String),
    #[error("provider requires an API key")]
    MissingKey,
    #[error("profile request failed")]
    Llm(#[from] LlmError),
}

/// Why a feature's Decision profile cannot be called.
#[derive(Debug, Error)]
pub enum DecisionProfileError {
    #[error("no Decision profile with this name")]
    NotADecisionProfile,
    #[error("the profile has no model")]
    NoModel,
    #[error("the profile has no key in [ai.keys]")]
    NoKey,
    #[error("the profile has an unusable base URL")]
    BaseUrl(#[source] LlmError),
}

/// A Decision profile (ADR-0010) that is ready to call: kind, model, key and
/// endpoint all check out.
pub struct DecisionCall {
    pub profile: AiProfile,
    endpoint: String,
    key: SecretString,
}

impl DecisionCall {
    /// Send `request` within the profile's timeout. `agent` is the `ai.agent`
    /// label of the call. `http` needs no SSRF guard: the owner configures the
    /// endpoint.
    pub async fn send(
        &self,
        http: &reqwest::Client,
        agent: &'static str,
        request: &DecisionRequest,
    ) -> llm::Result<DecisionResponse> {
        crate::util::observability::metrics::with_llm_scope(
            agent,
            &self.profile.name,
            decide(
                http,
                &self.endpoint,
                Some(self.key.expose_secret()),
                request,
                Duration::from_secs(self.profile.timeout),
            ),
        )
        .await
    }
}

const MAX_LISTED_MODELS: usize = 2000;
const MAX_MODEL_LIST_BYTES: u64 = 8 * 1024 * 1024;
const DECISION_BASE_URL: &str = "https://openrouter.ai/api/v1";

/// One native autocomplete suggestion. `label` carries optional provider
/// metadata; the input value always remains the exact upstream model id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedModel {
    pub id: String,
    pub label: Option<String>,
}

/// A model-listing failure reduced to non-sensitive kinds. In particular,
/// provider bodies, reqwest errors and key material are deliberately not
/// retained: dashboard responses and logs must never expose them.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ModelListingError {
    #[error("unknown key name")]
    UnknownKey,
    #[error("provider requires an API key")]
    MissingKey,
    #[error("provider requires a base URL")]
    MissingBaseUrl,
    #[error("provider does not support model listing")]
    Unsupported,
    #[error("invalid provider request")]
    InvalidRequest,
    #[error("model listing timed out")]
    Timeout,
    #[error("provider connection failed")]
    Connect,
    #[error("provider request failed")]
    Transport,
    #[error("provider returned HTTP status {0}")]
    HttpStatus(u16),
    #[error("provider returned a malformed model list")]
    MalformedResponse,
    #[error("provider model list exceeded the 8 MiB limit")]
    ResponseTooLarge,
}

impl ModelListingError {
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::UnknownKey => "unknown_key",
            Self::MissingKey => "missing_key",
            Self::MissingBaseUrl => "missing_base_url",
            Self::Unsupported => "unsupported",
            Self::InvalidRequest => "invalid_request",
            Self::Timeout => "timeout",
            Self::Connect => "connect",
            Self::Transport => "transport",
            Self::HttpStatus(_) => "http_status",
            Self::MalformedResponse => "malformed_response",
            Self::ResponseTooLarge => "response_too_large",
        }
    }

    pub const fn status(&self) -> Option<u16> {
        match self {
            Self::HttpStatus(status) => Some(*status),
            _ => None,
        }
    }
}

#[derive(Deserialize)]
struct OpenRouterModels {
    data: Vec<OpenRouterModel>,
}

#[derive(Deserialize)]
struct OpenRouterModel {
    id: String,
    name: String,
    context_length: Option<u64>,
    architecture: OpenRouterArchitecture,
}

#[derive(Deserialize)]
struct OpenRouterArchitecture {
    input_modalities: Vec<String>,
    output_modalities: Vec<String>,
}

#[derive(Deserialize)]
struct OpenAiModels {
    data: Vec<OpenAiModel>,
}

#[derive(Deserialize)]
struct OpenAiModel {
    id: String,
}

fn model_request_failure(error: reqwest::Error) -> ModelListingError {
    if error.is_timeout() {
        ModelListingError::Timeout
    } else if error.is_connect() {
        ModelListingError::Connect
    } else if error.is_builder() {
        ModelListingError::InvalidRequest
    } else {
        ModelListingError::Transport
    }
}

fn log_model_listing_failure(error: &ModelListingError) {
    if let Some(status) = error.status() {
        warn!(
            kind = error.kind(),
            status = status,
            "AI model listing failed"
        );
    } else {
        warn!(kind = error.kind(), "AI model listing failed");
    }
}

fn sort_and_truncate_models(mut models: Vec<ListedModel>) -> Vec<ListedModel> {
    models.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    models.truncate(MAX_LISTED_MODELS);
    models
}

pub struct LlmRegistry {
    keys: HashMap<String, SecretString>,
    settings: SettingsHandle,
    // ponytail: no invalidation. Entries are keyed by endpoint identity and
    // a reqwest client is cheap to keep; a profile edited into nonexistence
    // just leaves a few idle connection pools behind until restart.
    cache: Mutex<HashMap<CacheKey, Arc<dyn LlmClient>>>,
    /// Only endpoints of profiles with a fallback.
    availability: Mutex<HashMap<CacheKey, Availability>>,
    /// Set by [`LlmRegistry::fixed`] — bypasses construction entirely.
    fixed: Option<Arc<dyn LlmClient>>,
}

impl LlmRegistry {
    pub fn new(bootstrap: Option<&AiBootstrap>, settings: SettingsHandle) -> Self {
        if let Some(boot) = bootstrap
            && boot
                .api_key
                .as_ref()
                .is_some_and(|k| !k.expose_secret().trim().is_empty())
        {
            warn!("[ai].api_key is ignored; move it to [ai.keys] and set each profile's key name");
        }
        Self {
            keys: bootstrap.map(|b| b.keys.clone()).unwrap_or_default(),
            settings,
            cache: Mutex::new(HashMap::new()),
            availability: Mutex::new(HashMap::new()),
            fixed: None,
        }
    }

    /// Test-injection constructor: every successful [`Self::resolve_named`]
    /// returns `client`, paired with the named profile. Public because the
    /// integration tests in `crates/core/tests/` cannot reach `#[cfg(test)]`
    /// items in this crate.
    pub fn fixed(client: Arc<dyn LlmClient>, settings: SettingsHandle) -> Self {
        Self {
            keys: HashMap::new(),
            settings,
            cache: Mutex::new(HashMap::new()),
            availability: Mutex::new(HashMap::new()),
            fixed: Some(client),
        }
    }

    /// Resolve a profile by name, or its fallback while its endpoint is down.
    /// The returned profile is the one to use, so its name can differ from
    /// `name`. Missing and blank names return `None`.
    pub async fn resolve_named(&self, name: &str) -> Option<(Arc<dyn LlmClient>, AiProfile)> {
        let settings = self.settings.load();
        let primary = self.resolve_in(&settings, name)?;
        let Some(fallback) = primary.1.fallback.as_deref() else {
            return Some(primary);
        };
        if self.is_available(&primary.1).await {
            return Some(primary);
        }
        self.resolve_in(&settings, fallback).or(Some(primary))
    }

    /// Resolve exactly the profile `name`, without checking its endpoint.
    pub fn resolve_without_fallback(&self, name: &str) -> Option<(Arc<dyn LlmClient>, AiProfile)> {
        self.resolve_in(&self.settings.load(), name)
    }

    fn resolve_in(
        &self,
        snapshot: &Settings,
        name: &str,
    ) -> Option<(Arc<dyn LlmClient>, AiProfile)> {
        let name = name.trim();
        if name.is_empty() {
            return None;
        }
        let Some(prof) = snapshot.ai.by_name(name).cloned() else {
            warn!(profile = name, "named profile not found");
            return None;
        };
        if prof.kind == ProfileKind::Decision {
            warn!(
                profile = %prof.name,
                "decision profile has no chat client, named resolve skipped"
            );
            return None;
        }
        if prof.model.trim().is_empty() {
            error!(
                profile = %prof.name,
                "AI profile has an empty model, named resolve skipped (set it at /ai-profiles)"
            );
            return None;
        }
        let client = self.client_for(&prof)?;
        Some((client, prof))
    }

    async fn is_available(&self, prof: &AiProfile) -> bool {
        let key = cache_key(prof);
        let known = self
            .availability
            .lock()
            .get(&key)
            .filter(|known| known.checked_at.elapsed() < AVAILABILITY_TTL)
            .map(|known| known.up);
        if let Some(up) = known {
            return up;
        }
        let answer = self.probe(prof).await;
        // A proxy in front of a server that is off answers with a 5xx. A 4xx
        // is a wrong key or URL, which a fallback must not hide.
        let up = matches!(&answer, Ok(status) if !status.is_server_error());
        let checked_at = Instant::now();
        let previous = self
            .availability
            .lock()
            .insert(key, Availability { up, checked_at });
        let was_up = previous.is_none_or(|previous| previous.up);
        if was_up && !up {
            warn!(
                profile = %prof.name,
                fallback = prof.fallback.as_deref(),
                ?answer,
                "AI profile is unavailable, using its fallback"
            );
        } else if !was_up && up {
            info!(profile = %prof.name, "AI profile is available again");
        }
        up
    }

    async fn probe(&self, prof: &AiProfile) -> reqwest::Result<StatusCode> {
        let base_url = prof
            .base_url
            .as_deref()
            .or(prof.provider.caps().default_base_url)
            .unwrap_or_default();
        let mut request = twitch_1337_outbound::client()
            .timeout(AVAILABILITY_TIMEOUT)
            .build()?
            .get(format!("{}/models", base_url.trim_end_matches('/')));
        // A proxy may check the key before it notices that the server is off.
        if let Some(secret) = self.secret_for(prof) {
            request = request.bearer_auth(secret.expose_secret());
        }
        Ok(request.send_traced().await?.status())
    }

    /// Make one minimal completion with `prof` exactly as supplied, without
    /// resolving or mutating saved settings. Returns the provider round-trip
    /// latency; request construction and response parsing use the same clients
    /// as normal turns, including reasoning effort and service tier.
    pub async fn test_profile(&self, prof: &AiProfile) -> Result<Duration, ProfileTestError> {
        let result = self.send_test(prof).await;
        if let Err(ProfileTestError::Llm(error)) = &result {
            warn!(?error, profile = %prof.name, "AI profile test failed");
        }
        result
    }

    #[expect(
        clippy::map_err_ignore,
        reason = "tokio Elapsed carries no information beyond the profile timeout"
    )]
    async fn send_test(&self, prof: &AiProfile) -> Result<Duration, ProfileTestError> {
        if prof.kind == ProfileKind::Decision {
            return self.test_decision_profile(prof).await;
        }
        let client = self.build_client(prof)?;
        let request = ChatCompletionRequest {
            model: prof.model.clone(),
            messages: vec![Message::user("Reply with OK.")],
            reasoning_effort: prof.reasoning_effort.clone(),
            service_tier: prof.service_tier.clone(),
            trace: TraceIds::default(),
        };
        let started = tokio::time::Instant::now();
        tokio::time::timeout(
            Duration::from_secs(prof.timeout),
            crate::util::observability::metrics::with_llm_scope(
                "profile_test",
                &prof.name,
                client.chat_completion(request),
            ),
        )
        .await
        .map_err(|_| ProfileTestError::Llm(LlmError::Timeout))??;
        Ok(started.elapsed())
    }

    /// Decision profiles do not speak chat completions (ADR-0010), so they are
    /// tested with one minimal decision.
    async fn test_decision_profile(&self, prof: &AiProfile) -> Result<Duration, ProfileTestError> {
        let secret = self
            .key_for(prof)
            .map_err(|()| ProfileTestError::UnknownKey(prof.key.clone().unwrap_or_default()))?
            .ok_or(ProfileTestError::MissingKey)?;
        let endpoint = decisions_endpoint(
            prof.base_url
                .as_deref()
                .or(prof.provider.caps().default_base_url)
                .unwrap_or_default(),
        )?;
        let http = twitch_1337_outbound::client()
            .build()
            .map_err(LlmError::Http)?;
        let request = DecisionRequest {
            model: prof.model.clone(),
            state: vec![StatePart::Text("OK".into())],
            questions: BTreeMap::from([(
                "test".to_owned(),
                Question::Choice {
                    instructions: "Pick yes.".into(),
                    criteria: IndexMap::from([
                        ("yes".to_owned(), "always".to_owned()),
                        ("no".to_owned(), "never".to_owned()),
                    ]),
                },
            )]),
        };
        let started = tokio::time::Instant::now();
        crate::util::observability::metrics::with_llm_scope(
            "profile_test",
            &prof.name,
            decide(
                &http,
                &endpoint,
                Some(secret.expose_secret()),
                &request,
                Duration::from_secs(prof.timeout),
            ),
        )
        .await?;
        Ok(started.elapsed())
    }

    /// Fetch a fresh model list using the submitted profile, without saving
    /// the profile or caching either the HTTP client or the returned models.
    pub async fn list_models(
        &self,
        prof: &AiProfile,
    ) -> Result<Vec<ListedModel>, ModelListingError> {
        let result =
            match tokio::time::timeout(Duration::from_secs(prof.timeout), self.fetch_models(prof))
                .await
            {
                Ok(result) => result,
                Err(_) => Err(ModelListingError::Timeout),
            };
        if let Err(error) = &result {
            log_model_listing_failure(error);
        }
        result
    }

    #[expect(
        clippy::map_err_ignore,
        reason = "model listing deliberately erases provider details so keys and response bodies cannot leak"
    )]
    async fn fetch_models(&self, prof: &AiProfile) -> Result<Vec<ListedModel>, ModelListingError> {
        let capability = prof.provider.caps().model_listing;
        let suffix = match capability {
            ModelListing::OpenRouter | ModelListing::OpenAiStyle => "/models",
            ModelListing::None => return Err(ModelListingError::Unsupported),
        };
        let base_url = prof
            .base_url
            .as_deref()
            .or(prof.provider.caps().default_base_url)
            .ok_or(ModelListingError::MissingBaseUrl)?;
        let url = format!("{}{suffix}", base_url.trim_end_matches('/'));

        // Resolve directly rather than through `key_for`: that helper logs
        // unknown key names itself, while listing has one sanitized warn at
        // its outer boundary.
        let secret = match &prof.key {
            Some(name) => Some(self.keys.get(name).ok_or(ModelListingError::UnknownKey)?),
            None => None,
        };
        if matches!(
            prof.provider,
            AiProvider::OpenAi | AiProvider::OpenAiCompatible
        ) && secret.is_none()
        {
            return Err(ModelListingError::MissingKey);
        }

        let http = twitch_1337_outbound::client()
            .timeout(Duration::from_secs(prof.timeout))
            .build()
            .map_err(model_request_failure)?;
        let mut request = http.get(url);
        if let Some(secret) = secret {
            let mut authorization =
                HeaderValue::from_str(&format!("Bearer {}", secret.expose_secret()))
                    .map_err(|_| ModelListingError::InvalidRequest)?;
            authorization.set_sensitive(true);
            request = request.header(AUTHORIZATION, authorization);
        }

        let response = request.send_traced().await.map_err(model_request_failure)?;
        if !response.status().is_success() {
            return Err(ModelListingError::HttpStatus(response.status().as_u16()));
        }
        let body =
            read_capped(response, MAX_MODEL_LIST_BYTES)
                .await
                .map_err(|error| match error {
                    BodyError::TooLarge { .. } => ModelListingError::ResponseTooLarge,
                    BodyError::Read(error) => model_request_failure(error),
                })?;
        match capability {
            ModelListing::OpenRouter => {
                let listing: OpenRouterModels = serde_json::from_slice(&body)
                    .map_err(|_| ModelListingError::MalformedResponse)?;
                let models = listing
                    .data
                    .into_iter()
                    .filter(|model| {
                        model
                            .architecture
                            .output_modalities
                            .iter()
                            .any(|modality| modality == "text")
                    })
                    .map(|model| {
                        let context = match model.context_length {
                            Some(length) => format!("{length} tokens"),
                            None => "unknown context".to_owned(),
                        };
                        let image_input = model
                            .architecture
                            .input_modalities
                            .iter()
                            .any(|modality| modality == "image");
                        let image_marker = if image_input { " · image input" } else { "" };
                        let label =
                            format!("{} — {} · {context}{image_marker}", model.id, model.name);
                        ListedModel {
                            id: model.id,
                            label: Some(label),
                        }
                    })
                    .collect();
                Ok(sort_and_truncate_models(models))
            }
            ModelListing::OpenAiStyle => {
                let listing: OpenAiModels = serde_json::from_slice(&body)
                    .map_err(|_| ModelListingError::MalformedResponse)?;
                let models = listing
                    .data
                    .into_iter()
                    .map(|model| ListedModel {
                        id: model.id,
                        label: None,
                    })
                    .collect();
                Ok(sort_and_truncate_models(models))
            }
            ModelListing::None => Err(ModelListingError::Unsupported),
        }
    }

    /// The API key a profile should use: a named `[ai.keys]` entry.
    /// `Err` means a named key was requested but has no `[ai.keys]` entry
    /// (a hard failure); `Ok(None)` means no key is configured at all, which
    /// callers reject. Shared by
    /// `client_for` and [`Self::secret_for`] so the two lookups cannot drift.
    fn key_for(&self, prof: &AiProfile) -> Result<Option<&SecretString>, ()> {
        match &prof.key {
            Some(name) => match self.keys.get(name) {
                Some(s) => Ok(Some(s)),
                None => {
                    error!(
                        profile = %prof.name,
                        key = %name,
                        "profile names a key with no [ai.keys] entry in config.toml"
                    );
                    Err(())
                }
            },
            None => Ok(None),
        }
    }

    /// Test-injection companion to [`Self::fixed`]: give it `[ai.keys]` so
    /// [`Self::secret_for`] resolves named keys.
    pub fn with_keys(mut self, keys: HashMap<String, SecretString>) -> Self {
        self.keys = keys;
        self
    }

    /// The API key a profile should use, by the same rules `client_for`
    /// applies: a named `[ai.keys]` entry. `MediaClient` needs the raw secret
    /// because it posts to `/chat/completions` itself rather than going
    /// through `LlmClient`.
    pub fn secret_for(&self, prof: &AiProfile) -> Option<SecretString> {
        self.key_for(prof).ok().flatten().cloned()
    }

    /// Prepare the Decision profile `name` from the caller's `settings`
    /// snapshot.
    pub fn decision_call(
        &self,
        settings: &Settings,
        name: &str,
    ) -> Result<DecisionCall, DecisionProfileError> {
        let profile = settings
            .ai
            .by_name(name.trim())
            .filter(|p| p.kind == ProfileKind::Decision)
            .ok_or(DecisionProfileError::NotADecisionProfile)?;
        if profile.model.trim().is_empty() {
            return Err(DecisionProfileError::NoModel);
        }
        let key = self
            .secret_for(profile)
            .ok_or(DecisionProfileError::NoKey)?;
        let base_url = profile.base_url.as_deref().unwrap_or(DECISION_BASE_URL);
        Ok(DecisionCall {
            endpoint: decisions_endpoint(base_url).map_err(DecisionProfileError::BaseUrl)?,
            profile: profile.clone(),
            key,
        })
    }

    fn client_for(&self, prof: &AiProfile) -> Option<Arc<dyn LlmClient>> {
        if let Some(fixed) = &self.fixed {
            return Some(fixed.clone());
        }
        let key = cache_key(prof);
        let mut cache = self.cache.lock();
        if let Some(hit) = cache.get(&key) {
            return Some(hit.clone());
        }

        match self.build_client(prof) {
            Ok(client) => {
                info!(
                    profile = %prof.name,
                    provider = prof.provider.as_str(),
                    model = %prof.model,
                    "LLM client initialized"
                );
                cache.insert(key, client.clone());
                Some(client)
            }
            Err(e) => {
                crate::log_handled!(error, e, profile = %prof.name, "Failed to initialize LLM client");
                None
            }
        }
    }

    /// Build an uncached client while retaining the reason construction failed.
    /// Normal named resolution turns this into `None`; the dashboard profile
    /// test instead presents the typed rejection to its owner.
    fn build_client(&self, prof: &AiProfile) -> Result<Arc<dyn LlmClient>, ProfileTestError> {
        if let Some(fixed) = &self.fixed {
            return Ok(fixed.clone());
        }
        let secret = self
            .key_for(prof)
            .map_err(|()| ProfileTestError::UnknownKey(prof.key.clone().unwrap_or_default()))?;

        let secret = secret.ok_or(ProfileTestError::MissingKey)?;
        Ok(Arc::new(OpenAiClient::new(
            secret.expose_secret(),
            prof.base_url
                .as_deref()
                .or(prof.provider.caps().default_base_url),
            prof.provider.is_openrouter(),
            prof.provider.as_str(),
        )?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header as request_header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn handle(profiles: Vec<AiProfile>, aurora: &str) -> SettingsHandle {
        let mut s = crate::settings::Settings::compiled_defaults();
        s.ai.profiles = profiles;
        s.ai.aurora.profile = aurora.to_string();
        SettingsHandle::from_settings(s)
    }

    fn p(name: &str, provider: AiProvider, model: &str) -> AiProfile {
        AiProfile {
            name: name.into(),
            key: Some("alt".into()),
            provider,
            base_url: Some("https://example.test/v1".into()),
            model: model.into(),
            timeout: 30,
            reasoning_effort: None,
            service_tier: None,
            ..Default::default()
        }
    }

    fn boot() -> AiBootstrap {
        AiBootstrap {
            api_key: None,
            keys: HashMap::from([("alt".to_string(), SecretString::from("alt-key"))]),
        }
    }

    fn listing_registry() -> LlmRegistry {
        LlmRegistry::new(Some(&boot()), handle(Vec::new(), ""))
    }

    #[test]
    fn resolve_named_refuses_unusable_profiles() {
        crate::install_crypto_provider();
        let mut decision = p("decision", AiProvider::OpenRouter, "m-d");
        decision.kind = ProfileKind::Decision;
        let mut keyless = p("keyless", AiProvider::OpenRouter, "m");
        keyless.key = None;
        let mut unknown_key = p("unknown-key", AiProvider::OpenRouter, "m");
        unknown_key.key = Some("missing".into());
        let profiles = vec![
            p("a", AiProvider::OpenAi, "m-a"),
            decision,
            p("empty", AiProvider::OpenAi, ""),
            keyless,
            unknown_key,
        ];
        let mut boot = boot();
        // A leftover `[ai].api_key` must not stand in for a named `[ai.keys]` entry.
        boot.api_key = Some(SecretString::from("legacy-root"));
        let r = LlmRegistry::new(Some(&boot), handle(profiles.clone(), "a"));
        for name in [
            "deleted",
            "",
            "   ",
            "decision",
            "empty",
            "keyless",
            "unknown-key",
        ] {
            assert!(r.resolve_without_fallback(name).is_none(), "{name:?}");
        }
        let no_bootstrap = LlmRegistry::new(None, handle(profiles, "a"));
        assert!(no_bootstrap.resolve_without_fallback("a").is_none());
    }

    #[test]
    fn a_different_endpoint_gets_its_own_client() {
        crate::install_crypto_provider();
        let mut other = p("b", AiProvider::OpenRouter, "m-b");
        other.base_url = Some("https://other.test/v1".into());
        let r = LlmRegistry::new(
            Some(&boot()),
            handle(vec![p("a", AiProvider::OpenRouter, "m-a"), other], "a"),
        );
        let (c1, _) = r.resolve_without_fallback("a").unwrap();
        let (c2, _) = r.resolve_without_fallback("b").unwrap();
        assert!(!Arc::ptr_eq(&c1, &c2));
    }

    /// `(registry, server)` with `local` on `server`, falling back to `cloud`.
    async fn registry_with_fallback() -> (LlmRegistry, MockServer) {
        crate::install_crypto_provider();
        let server = MockServer::start().await;
        let mut local = p("local", AiProvider::OpenAiCompatible, "m-local");
        local.base_url = Some(server.uri());
        local.fallback = Some("cloud".into());
        let cloud = p("cloud", AiProvider::OpenRouter, "m-cloud");
        let registry = LlmRegistry::new(Some(&boot()), handle(vec![local, cloud], "local"));
        (registry, server)
    }

    async fn answer_with(server: &MockServer, response: ResponseTemplate) {
        server.reset().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .and(request_header("authorization", "Bearer alt-key"))
            .respond_with(response)
            .mount(server)
            .await;
    }

    async fn resolved(registry: &LlmRegistry) -> String {
        registry.resolve_named("local").await.unwrap().1.name
    }

    #[tokio::test]
    async fn the_fallback_replaces_only_an_endpoint_that_is_down() {
        for (status, expected) in [
            (200, "local"),
            (401, "local"),
            (404, "local"),
            (502, "cloud"),
            (503, "cloud"),
        ] {
            let (registry, server) = registry_with_fallback().await;
            answer_with(&server, ResponseTemplate::new(status)).await;
            assert_eq!(resolved(&registry).await, expected, "{status}");
        }

        let (registry, server) = registry_with_fallback().await;
        let hangs = ResponseTemplate::new(200).set_delay(AVAILABILITY_TIMEOUT * 5);
        answer_with(&server, hangs).await;
        assert_eq!(resolved(&registry).await, "cloud", "no answer in time");

        // Nothing listens on port 1.
        let mut local = p("local", AiProvider::OpenAiCompatible, "m-local");
        local.base_url = Some("http://127.0.0.1:1".into());
        local.fallback = Some("cloud".into());
        let mut cloud = p("cloud", AiProvider::OpenRouter, "m-cloud");
        for (fallback_key, expected) in [("alt", "cloud"), ("missing", "local")] {
            cloud.key = Some(fallback_key.into());
            let profiles = vec![local.clone(), cloud.clone()];
            let registry = LlmRegistry::new(Some(&boot()), handle(profiles, "local"));
            assert_eq!(resolved(&registry).await, expected, "key {fallback_key}");
        }
    }

    #[tokio::test]
    async fn an_endpoint_is_checked_again_only_after_the_ttl() {
        async fn pass(time: Duration) {
            tokio::time::pause();
            tokio::time::advance(time).await;
            tokio::time::resume();
        }

        let (registry, server) = registry_with_fallback().await;
        answer_with(&server, ResponseTemplate::new(503)).await;
        assert_eq!(resolved(&registry).await, "cloud");
        answer_with(&server, ResponseTemplate::new(200)).await;
        assert_eq!(resolved(&registry).await, "cloud");
        assert!(server.received_requests().await.unwrap().is_empty());

        pass(AVAILABILITY_TTL).await;
        assert_eq!(resolved(&registry).await, "local");
        answer_with(&server, ResponseTemplate::new(503)).await;
        assert_eq!(resolved(&registry).await, "local");
        pass(AVAILABILITY_TTL).await;
        assert_eq!(resolved(&registry).await, "cloud");
    }

    #[tokio::test]
    async fn openrouter_listing_works_without_a_key_or_authorization_header() {
        crate::install_crypto_provider();
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": []
            })))
            .expect(1)
            .mount(&server)
            .await;
        let mut prof = p("draft", AiProvider::OpenRouter, "unused");
        prof.base_url = Some(server.uri());
        prof.key = None;

        let models = listing_registry().list_models(&prof).await.unwrap();
        assert!(models.is_empty());
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].headers.get("authorization").is_none());
    }

    #[tokio::test]
    async fn model_listing_is_sorted_and_truncated_to_two_thousand() {
        crate::install_crypto_provider();
        let server = MockServer::start().await;
        let data: Vec<_> = (0..2005)
            .rev()
            .map(|n| {
                serde_json::json!({
                    "id": format!("model-{n:04}"),
                    "object": "model",
                    "created": 1686935002,
                    "owned_by": "test"
                })
            })
            .collect();
        Mock::given(method("GET"))
            .and(path("/models"))
            .and(request_header("authorization", "Bearer alt-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "object": "list",
                "data": data
            })))
            .expect(1)
            .mount(&server)
            .await;
        let mut prof = p("draft", AiProvider::OpenAiCompatible, "unused");
        prof.base_url = Some(server.uri());

        let models = listing_registry().list_models(&prof).await.unwrap();
        assert_eq!(models.len(), MAX_LISTED_MODELS);
        assert_eq!(models.first().unwrap().id, "model-0000");
        assert_eq!(models.last().unwrap().id, "model-1999");
        assert!(models.windows(2).all(|pair| pair[0].id < pair[1].id));
    }

    #[tokio::test]
    async fn chunked_oversized_model_listing_is_rejected_at_the_byte_ceiling() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        crate::install_crypto_provider();
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            let _bytes_read = socket.read(&mut request).await.unwrap();
            if socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                )
                .await
                .is_err()
            {
                return;
            }

            let chunk = [b' '; 16 * 1024];
            let mut remaining = usize::try_from(MAX_MODEL_LIST_BYTES).unwrap() + 1;
            while remaining > 0 {
                let len = remaining.min(chunk.len());
                if socket
                    .write_all(format!("{len:X}\r\n").as_bytes())
                    .await
                    .is_err()
                    || socket.write_all(&chunk[..len]).await.is_err()
                    || socket.write_all(b"\r\n").await.is_err()
                {
                    return;
                }
                remaining -= len;
            }
            let _write_result = socket.write_all(b"0\r\n\r\n").await;
        });
        let mut prof = p("draft", AiProvider::OpenAiCompatible, "unused");
        prof.base_url = Some(format!("http://{address}"));

        let error = listing_registry().list_models(&prof).await.unwrap_err();
        assert_eq!(error, ModelListingError::ResponseTooLarge);
        server.await.unwrap();
    }

    /// The client logs that a request failed, its caller logs why.
    #[tokio::test]
    async fn a_failed_test_logs_its_reason_once() {
        use tracing_subscriber::layer::SubscriberExt as _;

        crate::install_crypto_provider();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(429).set_body_json(serde_json::json!({
                "error": {"code": 429, "metadata": {"limit_source": "openrouter_new_account"}},
            })))
            .mount(&server)
            .await;
        let mut prof = p("draft", AiProvider::OpenAi, "m");
        prof.base_url = Some(server.uri());
        let ring = Arc::new(crate::util::log_ring::LogRing::new(10));
        let subscriber = tracing_subscriber::registry()
            .with(crate::util::log_ring::LogRingLayer::new(ring.clone()));
        let _default = tracing::subscriber::set_default(subscriber);

        listing_registry().test_profile(&prof).await.unwrap_err();

        let logs = format!("{:?}", ring.snapshot());
        assert_eq!(logs.matches("status: 429").count(), 1, "{logs}");
        assert_eq!(logs.matches("openrouter_new_account").count(), 1, "{logs}");
    }

    #[tokio::test]
    async fn listing_errors_and_logs_exclude_keys_and_provider_bodies() {
        use tracing_subscriber::layer::SubscriberExt as _;

        crate::install_crypto_provider();
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(
                ResponseTemplate::new(401)
                    .set_body_string("UPSTREAM-PRIVATE-BODY: alt-key must never be repeated"),
            )
            .expect(1)
            .mount(&server)
            .await;
        let mut prof = p("draft", AiProvider::OpenAi, "unused");
        prof.base_url = Some(server.uri());
        let ring = Arc::new(crate::util::log_ring::LogRing::new(10));
        let subscriber = tracing_subscriber::registry()
            .with(crate::util::log_ring::LogRingLayer::new(ring.clone()));
        let _default = tracing::subscriber::set_default(subscriber);

        let error = listing_registry().list_models(&prof).await.unwrap_err();
        assert_eq!(error, ModelListingError::HttpStatus(401));
        assert!(!format!("{error:?}").contains("alt-key"));
        assert!(!format!("{error:?}").contains("UPSTREAM-PRIVATE-BODY"));

        let entries: Vec<_> = ring
            .snapshot()
            .into_iter()
            .filter(|entry| entry.message == "AI model listing failed")
            .collect();
        assert_eq!(entries.len(), 1, "one click must produce one warning");
        assert_eq!(entries[0].level, tracing::Level::WARN);
        assert!(
            entries[0]
                .fields
                .iter()
                .all(|(name, _)| matches!(name.as_str(), "kind" | "status"))
        );
        let logs = format!("{entries:?}");
        assert!(!logs.contains("alt-key"), "{logs}");
        assert!(!logs.contains("UPSTREAM-PRIVATE-BODY"), "{logs}");
    }
}
