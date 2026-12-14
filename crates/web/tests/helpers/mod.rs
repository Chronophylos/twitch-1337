//! Shared fixtures for route-level integration tests in `crates/web/tests/`.
//!
//! `auth` and `routes` (and e2e via `e2e_support/harness.rs`) include this
//! module once per test crate. `#![allow(dead_code)]` still applies: not every
//! grouped crate uses every helper.

#![allow(
    dead_code,
    reason = "shared by several test crates; each uses a different subset"
)]

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use jiff::{SignedDuration, Timestamp};
use secrecy::SecretString;
use tempfile::TempDir;
use twitch_1337_web::WebState;
use twitch_1337_web::auth::OAuthCtx;
use twitch_1337_web::clock::Clock;
use twitch_1337_web::helix::{HelixClient, HelixUser};
use twitch_1337_web::state::WebTestConfig;

pub struct FixedClock(pub Timestamp);

impl Clock for FixedClock {
    fn now(&self) -> Timestamp {
        self.0
    }
}

/// A clock that advances by one second on every call to `now()`.
/// The first call returns `T0`, the second `T0 + 1s`, etc.
/// Used to ensure that `elapsed > role_check_refresh` evaluates to `true`
/// even when `role_check_refresh` is `Duration::ZERO`.
pub struct StepClock {
    base: Timestamp,
    counter: AtomicI64,
}

impl StepClock {
    pub fn new(base: Timestamp) -> Self {
        Self {
            base,
            counter: AtomicI64::new(0),
        }
    }
}

impl Clock for StepClock {
    fn now(&self) -> Timestamp {
        let n = self.counter.fetch_add(1, Ordering::Relaxed);
        self.base + SignedDuration::from_secs(n)
    }
}

pub struct FakeHelix {
    pub users: HashMap<String, HelixUser>,
}

#[async_trait]
impl HelixClient for FakeHelix {
    async fn fetch_user_by_id(&self, id: &str) -> eyre::Result<Option<HelixUser>> {
        Ok(self.users.get(id).cloned())
    }
    async fn fetch_user_by_login(&self, login: &str) -> eyre::Result<Option<HelixUser>> {
        Ok(self.users.values().find(|u| u.login == login).cloned())
    }
}

pub fn install_crypto() {
    twitch_1337_core::install_crypto_provider();
}

pub async fn build_state(helix: Arc<dyn HelixClient>) -> WebState {
    let (state, _td_pings, _td_memory) = build_state_with_dirs(helix).await;
    // Test data dirs leak intentionally via TempDir's Drop running here. For
    // tests that just need WebState (without persistent mutations), we accept
    // that the underlying tempdirs are removed. The ping_manager / memory
    // store keep their in-memory state, so this only affects atomic
    // save+rename targets, which existing auth tests do not exercise.
    state
}

/// Like [`build_state`] but points the OAuth token + Helix callback endpoints
/// at `upstream_base` (a wiremock URI) so `/auth/callback` integration tests
/// can stub Twitch without touching the live API.
pub async fn build_state_with_oauth_upstream(
    helix: Arc<dyn HelixClient>,
    upstream_base: &str,
) -> WebState {
    let mut state = build_state(helix).await;
    point_oauth_at(&mut state, upstream_base);
    state
}

/// Like [`build_state_with_oauth_upstream`] but every request runs the role
/// recheck (`mod_check_refresh` 0 plus a [`StepClock`]), so Mod rechecks hit
/// the wiremock token + Helix endpoints.
pub async fn build_state_rechecking_against(upstream_base: &str) -> (WebState, TempDir, TempDir) {
    let helix: Arc<dyn HelixClient> = Arc::new(FakeHelix {
        users: HashMap::new(),
    });
    let (mut state, td_pings, td_memory) =
        build_state_with_overrides(helix, Duration::from_secs(0)).await;
    point_oauth_at(&mut state, upstream_base);
    (state, td_pings, td_memory)
}

fn point_oauth_at(state: &mut WebState, upstream_base: &str) {
    let upstream = upstream_base.trim_end_matches('/');
    state.oauth = Arc::new(
        OAuthCtx::with_endpoints(
            "test-client-id",
            &SecretString::new("test-secret".to_owned().into()),
            &state.config.public_url,
            &format!("{upstream}/oauth2/token"),
            upstream,
        )
        .expect("test oauth"),
    );
}

/// Variant that returns the ping data dir so callers can keep it alive while
/// exercising persistent ping CRUD paths. Memory data dir is dropped — use
/// [`build_state_with_dirs`] when both are needed.
pub async fn build_state_with_ping_dir(helix: Arc<dyn HelixClient>) -> (WebState, TempDir) {
    let (state, td_pings, _td_memory) = build_state_with_dirs(helix).await;
    (state, td_pings)
}

/// Variant that returns both the ping and memory tempdirs so callers can
/// keep them alive while exercising persistent CRUD paths.
pub async fn build_state_with_dirs(helix: Arc<dyn HelixClient>) -> (WebState, TempDir, TempDir) {
    let clock: Arc<dyn Clock> = Arc::new(FixedClock(
        "2026-01-01T00:00:00Z".parse::<Timestamp>().unwrap(),
    ));
    build_state_inner(helix, 300, clock).await
}

/// Like [`build_state_with_dirs`] but lets the caller override the
/// `mod_check_refresh_secs` window (read live from settings).
///
/// Uses a [`StepClock`] that increments by one second on each `now()` call so
/// that `elapsed > mod_check_refresh` evaluates to `true` even when
/// `mod_check_refresh_secs` is `0` — the session is inserted at `T0`
/// and the first middleware check sees `T0 + Ns` where `N ≥ 1`.
pub async fn build_state_with_overrides(
    helix: Arc<dyn HelixClient>,
    role_check_refresh: Duration,
) -> (WebState, TempDir, TempDir) {
    let clock: Arc<dyn Clock> = Arc::new(StepClock::new(
        "2026-01-01T00:00:00Z".parse::<Timestamp>().unwrap(),
    ));
    build_state_inner(helix, role_check_refresh.as_secs(), clock).await
}

/// Variant that returns the ping, memory, and settings tempdirs so callers
/// can keep all three alive while exercising persistent CRUD paths — used
/// by `/settings` tests which actually hit `settings_store.apply/reset`.
pub async fn build_state_with_all_dirs(
    helix: Arc<dyn HelixClient>,
) -> (WebState, TempDir, TempDir, TempDir) {
    let clock: Arc<dyn Clock> = Arc::new(FixedClock(
        "2026-01-01T00:00:00Z".parse::<Timestamp>().unwrap(),
    ));
    build_state_inner_keep_settings(helix, 300, clock).await
}

async fn build_state_inner(
    helix: Arc<dyn HelixClient>,
    mod_check_refresh_secs: u64,
    clock: Arc<dyn Clock>,
) -> (WebState, TempDir, TempDir) {
    let (state, td_p, td_m, td_s) =
        build_state_inner_keep_settings(helix, mod_check_refresh_secs, clock).await;
    // Settings tempdir is intentionally dropped here; helper-driven tests
    // that need the on-disk `settings.ron` to survive should use
    // [`build_state_with_all_dirs`] instead.
    drop(td_s);
    (state, td_p, td_m)
}

async fn build_state_inner_keep_settings(
    helix: Arc<dyn HelixClient>,
    mod_check_refresh_secs: u64,
    clock: Arc<dyn Clock>,
) -> (WebState, TempDir, TempDir, TempDir) {
    let pings_dir = TempDir::new().expect("pings tempdir");
    let memory_dir = TempDir::new().expect("memory tempdir");
    let settings_dir = TempDir::new().expect("settings tempdir");
    let state = WebState::for_tests(WebTestConfig {
        users: Arc::new(twitch_1337_web::state::StubUserLookup(helix.clone())),
        helix,
        clock,
        ping_dir: pings_dir.path().to_path_buf(),
        memory_dir: memory_dir.path().to_path_buf(),
        settings_dir: settings_dir.path().to_path_buf(),
        owner: None,
        irc_connected: true,
        channel: "testchannel".into(),
        bind_addr: "127.0.0.1:0".into(),
        public_url: "https://test.invalid".into(),
    })
    .await
    .expect("build web test state");
    // Inject web timing values into the live in-memory settings snapshot.
    // `mod_check_refresh_secs` may be 0 (force-recheck) which is below the
    // validator's 30 s floor; we write the live snapshot via
    // `SettingsHandle::store` (bypassing `SettingsStore::apply`'s
    // validation) in tests, the same way `set_owner` writes the owner slot.
    // `session_ttl_secs` is fixed at 7200 s (2 h) for all tests.
    {
        let mut s = (*state.settings.load()).clone();
        s.web.mod_check_refresh_secs = mod_check_refresh_secs;
        s.web.session_ttl_secs = 7200;
        state.settings.store(std::sync::Arc::new(s));
    }
    (state, pings_dir, memory_dir, settings_dir)
}

/// Insert a session for `(user_id, user_login)` and return
/// `(signed_sid_for_cookie, signed_csrf_for_cookie, bare_csrf_for_form_field)`.
/// Used by ping/memory route tests to skip the OAuth round-trip; cookie
/// headers must carry the signed values (HMAC tag + payload) because the
/// production OAuth callback writes them via `cookies.signed(&key)`. The
/// bare csrf is what the user's browser fills into the `_csrf=` form field
/// or `X-Csrf-Token` header — `crate::auth::csrf::verify` compares the bare
/// hex against `session.csrf_value`.
pub fn insert_session(
    state: &WebState,
    user_id: &str,
    user_login: &str,
) -> (String, String, String) {
    insert_session_as(state, user_id, user_login, twitch_1337_web::auth::Role::Mod)
}

/// Like [`insert_session`] but lets the caller specify the role.
pub fn insert_session_as(
    state: &WebState,
    user_id: &str,
    user_login: &str,
    role: twitch_1337_web::auth::Role,
) -> (String, String, String) {
    let (sid, csrf) = state
        .sessions
        .insert(twitch_1337_web::auth::session::NewSession {
            user_id: user_id.to_owned(),
            user_login: user_login.to_owned(),
            role,
            avatar_url: None,
            is_broadcaster: false,
            refresh_token: None,
        })
        .expect("insert session");
    let bare_csrf = hex::encode(csrf);
    let signed_sid = sign_for_tests(state, "tw1337_sid", &sid);
    let signed_csrf = sign_for_tests(state, "tw1337_csrf", &bare_csrf);
    (signed_sid, signed_csrf, bare_csrf)
}

/// Sign a cookie value against `state.signed_key` so handlers see a cookie
/// the signed extractor will accept. Round-trips through an in-memory
/// `Cookies` jar so we get the exact signed string the production
/// `Set-Cookie` path emits.
pub fn sign_for_tests(state: &WebState, name: &str, value: &str) -> String {
    use tower_cookies::Cookies;
    let cookies = Cookies::default();
    let signed = cookies.signed(&state.signed_key);
    signed.add(
        tower_cookies::Cookie::build((name.to_owned(), value.to_owned()))
            .path("/")
            .build(),
    );
    cookies
        .get(name)
        .expect("cookie present after signed add")
        .value()
        .to_owned()
}

/// `Cookie:` header value combining sid + csrf, matching what the browser
/// would send after a successful login. Tests inject the *signed* values,
/// because that's what hits the server in production.
pub fn cookie_header(signed_sid: &str, signed_csrf: &str) -> String {
    format!("tw1337_sid={signed_sid}; tw1337_csrf={signed_csrf}")
}

/// Set the owner in `state.owner` (bootstrap owner from config.toml).
/// `WebState.owner` is `Arc<ArcSwap<Option<String>>>` so this write is
/// immediately visible to all clones that share the same `Arc`.
pub fn set_owner(state: &WebState, owner: Option<&str>) {
    state
        .owner
        .store(std::sync::Arc::new(owner.map(str::to_owned)));
}

/// User id of `alice` in [`admin_helix`].
pub const ALICE_ID: &str = "4242";

/// Returns a `FakeHelix` that knows `user_id` (login `admin`), for route
/// tests that render the user's name or avatar, and `alice` ([`ALICE_ID`]),
/// a user a dashboard form can name.
pub fn admin_helix(user_id: &str) -> Arc<dyn HelixClient> {
    let users = [(user_id, "admin"), (ALICE_ID, "alice")]
        .into_iter()
        .map(|(id, login)| {
            let user = HelixUser {
                id: id.to_owned(),
                login: login.into(),
                display_name: login.into(),
                profile_image_url: None,
            };
            (id.to_owned(), user)
        })
        .collect();
    Arc::new(FakeHelix { users })
}
