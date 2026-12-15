//! Integration tests for the owner-only `/settings` page.
//!
//! Drives `build_router` so the owner middleware + handler chain are
//! exercised end-to-end. The fixture seeds the session table with an
//! `owner_id` that matches the inserted Owner session so the periodic
//! role recheck inside `require_owner` admits cleanly.

use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Request, Response, StatusCode, header};
use tempfile::TempDir;
use tower::ServiceExt as _;
use twitch_1337_core::settings::{
    Actor, AiAuroraOverrides, AiDreamerOverrides, AiEmotesAgentOverrides, AiGrokOverrides,
    AiMediaOverrides, AiOverrides, AiProfile, AiProvider, ProfileKind, Settings, SettingsOverrides,
};
use twitch_1337_web::WebState;
use twitch_1337_web::auth::Role;
use twitch_1337_web::build_router;
use twitch_1337_web::helix::HelixUser;

use super::helpers;
use helpers::{
    FakeHelix, build_state_with_all_dirs, cookie_header, insert_session_as, install_crypto,
    set_owner,
};

const OWNER_ID: &str = "123";

const PILL_EDITOR_PATHS: [&str; 12] = [
    "twitch.hidden_admins",
    "twitch.viewer_allowlist",
    "twitch.emote_usage_deny_list",
    "ai.emotes.pinned_emotes",
    "reply_emotes.invalid",
    "reply_emotes.denied",
    "reply_emotes.cooldown",
    "reply_emotes.timeout",
    "reply_emotes.limit",
    "reply_emotes.failure",
    "reply_emotes.unavailable",
    "volanta.pilots",
];

/// Fresh state owned by [`OWNER_ID`]; keep the tempdirs alive for the test.
async fn owner_state() -> (WebState, (TempDir, TempDir, TempDir)) {
    install_crypto();
    let (state, td_p, td_m, td_s) = build_state_with_all_dirs(fake_helix(&[])).await;
    set_owner(&state, Some(OWNER_ID));
    (state, (td_p, td_m, td_s))
}

/// A Helix that knows `users` as `(id, login)`.
fn fake_helix(users: &[(&str, &str)]) -> Arc<FakeHelix> {
    let users = users
        .iter()
        .map(|&(id, login)| {
            let user = HelixUser {
                id: id.to_owned(),
                login: login.to_owned(),
                display_name: login.to_owned(),
                profile_image_url: None,
            };
            (id.to_owned(), user)
        })
        .collect();
    Arc::new(FakeHelix { users })
}

/// Signed cookies and bare CSRF token of an owner session.
struct Owner {
    sid: String,
    csrf_cookie: String,
    csrf: String,
}

impl Owner {
    fn login(state: &WebState) -> Self {
        let (sid, csrf_cookie, csrf) = insert_session_as(state, OWNER_ID, "owner", Role::Owner);
        Self {
            sid,
            csrf_cookie,
            csrf,
        }
    }

    async fn get(&self, state: &WebState, uri: &str) -> Response<Body> {
        let req = Request::builder()
            .uri(uri)
            .header(header::COOKIE, cookie_header(&self.sid, &self.csrf_cookie))
            .body(Body::empty())
            .unwrap();
        build_router(state.clone()).oneshot(req).await.unwrap()
    }

    async fn post(&self, state: &WebState, uri: &str, body: String) -> Response<Body> {
        let req = Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::COOKIE, cookie_header(&self.sid, &self.csrf_cookie))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(body))
            .unwrap();
        build_router(state.clone()).oneshot(req).await.unwrap()
    }

    /// POST `/settings` with every field at its `base` value plus `extra`.
    async fn save(
        &self,
        state: &WebState,
        base: &Settings,
        extra: &[(&str, &str)],
    ) -> Response<Body> {
        let body = save_form_body(&self.csrf, base, extra);
        self.post(state, "/settings", body).await
    }
}

/// POST `/settings` as a fresh owner session, based on the live settings.
async fn post_settings(state: &WebState, extra: &[(&str, &str)]) -> Response<Body> {
    let current = state.settings.load();
    Owner::login(state).save(state, &current, extra).await
}

async fn body_string(res: Response<Body>) -> String {
    let bytes = to_bytes(res.into_body(), 1024 * 1024).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

/// Return the inner HTML of the first `<select name="…">` with the given name.
fn select_inner<'a>(html: &'a str, name: &str) -> &'a str {
    let marker = format!("name=\"{name}\"");
    let after_name = html
        .split_once(&marker)
        .unwrap_or_else(|| panic!("missing <select {marker}>"))
        .1;
    let after_open = after_name
        .split_once('>')
        .unwrap_or_else(|| panic!("malformed <select {marker}>"))
        .1;
    after_open
        .split_once("</select>")
        .unwrap_or_else(|| panic!("unclosed <select {marker}>"))
        .0
}

/// Build a form body containing every required field at its current value
/// plus any extra (form_field, value) pairs the test wants to submit.
fn save_form_body(bare_csrf: &str, current: &Settings, extra: &[(&str, &str)]) -> String {
    let mut fields = vec![
        ("_csrf".to_owned(), bare_csrf.to_owned()),
        ("cooldowns.ai".to_owned(), current.cooldowns.ai.to_string()),
        (
            "cooldowns.news".to_owned(),
            current.cooldowns.news.to_string(),
        ),
        ("cooldowns.up".to_owned(), current.cooldowns.up.to_string()),
        (
            "cooldowns.feedback".to_owned(),
            current.cooldowns.feedback.to_string(),
        ),
        (
            "pings.cooldown".to_owned(),
            current.pings.cooldown.to_string(),
        ),
        (
            "ai.aurora.profile".to_owned(),
            current.ai.aurora.profile.clone(),
        ),
        (
            "ai.grok.profile".to_owned(),
            current.ai.grok.profile.clone(),
        ),
        (
            "ai.dreamer.profile".to_owned(),
            current.ai.dreamer.profile.clone(),
        ),
        (
            "ai.media.profile".to_owned(),
            current.ai.media.profile.clone(),
        ),
        (
            "bash.max_concurrent".to_owned(),
            current.bash.max_concurrent.to_string(),
        ),
        (
            "bash.timeout_ms".to_owned(),
            current.bash.timeout_ms.to_string(),
        ),
        (
            "bash.max_stdout_bytes".to_owned(),
            current.bash.max_stdout_bytes.to_string(),
        ),
        (
            "bash.max_vfs_bytes".to_owned(),
            current.bash.max_vfs_bytes.to_string(),
        ),
        (
            "cooldowns.bash".to_owned(),
            current.cooldowns.bash.to_string(),
        ),
    ];
    for &(key, value) in extra {
        if let Some((_, current_value)) = fields.iter_mut().find(|(name, _)| name == key) {
            *current_value = value.to_owned();
        } else {
            fields.push((key.to_owned(), value.to_owned()));
        }
    }
    fields
        .into_iter()
        .map(|(key, value)| {
            format!(
                "{}={}",
                urlencoding::encode(&key),
                urlencoding::encode(&value)
            )
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// Pluck the `tw1337_flash` cookie value out of `Set-Cookie` headers.
/// Returns `None` if no flash cookie was emitted on the response.
fn read_flash(res: &Response<Body>) -> Option<String> {
    for c in res.headers().get_all(header::SET_COOKIE) {
        let s = c.to_str().ok()?;
        if let Some(rest) = s.strip_prefix("tw1337_flash=") {
            let value = rest.split(';').next()?;
            return Some(
                urlencoding::decode(value)
                    .map(std::borrow::Cow::into_owned)
                    .unwrap_or_else(|_| value.to_owned()),
            );
        }
    }
    None
}

fn test_actor() -> Actor {
    Actor {
        user_id: "test".into(),
        user_login: "test".into(),
    }
}

fn chat_profile(name: &str) -> AiProfile {
    AiProfile {
        name: name.into(),
        key: Some("k".into()),
        provider: AiProvider::OpenRouter,
        base_url: None,
        model: "some-model".into(),
        timeout: 30,
        reasoning_effort: None,
        service_tier: None,
        ..Default::default()
    }
}

/// Persist chat profiles `names`, with `a` active and backing Aurora,
/// Dreamer, Emotes and Media; Grok points at `grok_profile`.
async fn seed_chat_profiles(state: &WebState, names: &[&str], grok_profile: &str) {
    state
        .settings_store
        .apply(
            SettingsOverrides {
                ai: AiOverrides {
                    profiles: Some(names.iter().copied().map(chat_profile).collect()),
                    aurora: AiAuroraOverrides {
                        profile: Some(Some("a".into())),
                        ..Default::default()
                    },
                    grok: AiGrokOverrides {
                        profile: Some(Some(grok_profile.into())),
                        ..Default::default()
                    },
                    dreamer: AiDreamerOverrides {
                        profile: Some(Some("a".into())),
                        ..Default::default()
                    },
                    emotes_agent: AiEmotesAgentOverrides {
                        profile: Some(Some("a".into())),
                        ..Default::default()
                    },
                    media: AiMediaOverrides {
                        profile: Some(Some("a".into())),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                ..Default::default()
            },
            test_actor(),
        )
        .await
        .expect("seed profiles");
}

#[tokio::test]
async fn owner_can_save_cooldown_and_handle_reflects_change() {
    let (state, _dirs) = owner_state().await;
    // Construct a fully-populated form. The save handler treats every field
    // as authoritative, so we send the current value for everything except
    // the one knob we're changing.
    let defaults = state.settings_store.defaults().clone();
    let res = Owner::login(&state)
        .save(&state, &defaults, &[("cooldowns.ai", "15")])
        .await;
    assert_eq!(
        res.status(),
        StatusCode::SEE_OTHER,
        "owner save should redirect (303)",
    );
    assert_eq!(
        res.headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok()),
        Some("/settings"),
    );
    assert_eq!(
        state.settings.load().cooldowns.ai,
        15,
        "live handle must reflect saved cooldown",
    );
}

#[tokio::test]
async fn settings_reminders_save_live_validate_and_persist() {
    let (state, (_p, _m, settings_dir)) = owner_state().await;
    let handle = state.settings.clone();
    for (cap, cutoff) in [("7", "120"), ("1", "0")] {
        let res = post_settings(
            &state,
            &[
                ("reminders.max_pending_per_setter", cap),
                ("reminders.late_cutoff_secs", cutoff),
            ],
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let flash = read_flash(&res).expect("save flash");
        assert!(!flash.contains("Restart"), "{flash}");
        assert!(!state.lifecycle.is_cancelled());
        assert_eq!(
            handle.load().reminders.max_pending_per_setter.to_string(),
            cap
        );
        assert_eq!(handle.load().reminders.late_cutoff_secs.to_string(), cutoff);
        let (_, reopened) = twitch_1337_core::settings::SettingsStore::open(
            settings_dir.path(),
            Arc::new(twitch_1337_core::settings::MemoryAuditLog::new()),
            "test_chan",
        )
        .expect("reopen settings");
        assert_eq!(reopened.load().reminders, handle.load().reminders);
    }

    let saved = std::fs::read(settings_dir.path().join("settings.ron")).unwrap();
    for (path, value) in [
        ("reminders.max_pending_per_setter", "0"),
        ("reminders.late_cutoff_secs", "-1"),
    ] {
        let res = post_settings(&state, &[(path, value)]).await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST, "{path}");
        assert!(body_string(res).await.contains(path));
        assert_eq!(
            std::fs::read(settings_dir.path().join("settings.ron")).unwrap(),
            saved
        );
    }

    let res = post_settings(&state, &[("cooldowns.ai", "99")]).await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(handle.load().reminders.max_pending_per_setter, 1);
    assert_eq!(handle.load().reminders.late_cutoff_secs, 0);
}

#[tokio::test]
async fn non_owner_get_settings_returns_403() {
    let (state, _dirs) = owner_state().await;
    // Owner is someone else; the mod session must NOT be admitted as owner.
    set_owner(&state, Some("999"));
    let (sid, csrf_cookie, _bare) = insert_session_as(&state, "42", "modder", Role::Mod);

    let app = build_router(state);
    let req = Request::builder()
        .uri("/settings")
        .header(header::COOKIE, cookie_header(&sid, &csrf_cookie))
        .body(Body::empty())
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(
        res.status(),
        StatusCode::FORBIDDEN,
        "Mod session must not satisfy require_owner on /settings",
    );
}

#[tokio::test]
async fn validation_error_renders_form_with_errors() {
    let (state, _dirs) = owner_state().await;
    let before = state.settings.load().cooldowns.ai;
    let defaults = state.settings_store.defaults().clone();
    // The submitted news value (900) is valid and *different* from the
    // default (60), so the re-rendered form must echo it back to verify
    // we don't discard the user's other typed input on a validation error.
    assert_ne!(
        defaults.cooldowns.news, 900,
        "fixture assumes the default news cooldown is not already 900",
    );
    // cooldowns.ai = 0 violates the 1..=3600 bound.
    let res = Owner::login(&state)
        .save(
            &state,
            &defaults,
            &[("cooldowns.ai", "0"), ("cooldowns.news", "900")],
        )
        .await;
    assert_eq!(
        res.status(),
        StatusCode::BAD_REQUEST,
        "validation failure must render form with 400",
    );
    let html = body_string(res).await;
    assert!(
        html.contains("cooldowns.ai"),
        "response must surface the failing field; got: {html}"
    );
    // Submitted-value preservation: the valid sibling field (news=900) must
    // be echoed back into the form, not replaced by the stored default.
    assert!(
        html.contains("value=\"900\""),
        "submitted cooldown_news must be preserved on validation error; got: {html}"
    );
    assert_eq!(
        state.settings.load().cooldowns.ai,
        before,
        "validation rejection must not mutate the live handle",
    );
}

/// Recap's `recap_profile` round-trips through the settings POST.
/// Empty = Recap off (never inherit the active chat profile).
#[tokio::test]
async fn a_recap_profile_round_trips_through_the_settings_post() {
    let (state, _dirs) = owner_state().await;
    Box::pin(seed_chat_profiles(&state, &["a", "b"], "a")).await;

    let owner = Owner::login(&state);
    let current = state.settings.load();
    let res = owner
        .save(&state, &current, &[("ai.recap.profile", "b")])
        .await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        state.settings.load().ai.recap.profile.as_deref(),
        Some("b"),
        "recap.profile must be set to the submitted profile name",
    );

    let current = state.settings.load();
    let res = owner
        .save(&state, &current, &[("ai.recap.profile", "")])
        .await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        state.settings.load().ai.recap.profile,
        None,
        "an empty submission must turn Recap off, not inherit the active profile",
    );
}

#[tokio::test]
async fn post_settings_card_invisible_leaves_toggle_alone() {
    // Regression for the `<path>.__shown` sentinel pattern: a save that
    // does not render a toggle card must NOT inadvertently disable it.
    let (state, _dirs) = owner_state().await;
    let owner = Owner::login(&state);

    // First, enable prefill via a "card visible" save so subsequent saves
    // without the hidden input must preserve that state.
    let defaults = state.settings_store.defaults().clone();
    let res = owner
        .save(
            &state,
            &defaults,
            &[
                ("ai.chat_logs.__shown", "1"),
                ("ai.chat_logs.enabled", "1"),
                ("ai.chat_logs.base_url", "https://logs.zonian.dev"),
                ("ai.chat_logs.prefill_threshold", "0.5"),
            ],
        )
        .await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert!(state.settings.load().ai.chat_logs.is_some());

    // Now save again without rendering the card at all — prefill must stay on.
    let res = owner.save(&state, &defaults, &[]).await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert!(
        state.settings.load().ai.chat_logs.is_some(),
        "a save without the ai.chat_logs.__shown sentinel must NOT clear an enabled card",
    );
}

/// The three permission lists take and show logins but store user ids
/// (ADR-0021): a rename shows the new name and keeps the stored id.
#[tokio::test]
async fn permissions_lists_store_ids_and_show_current_logins() {
    let (mut state, _dirs) = owner_state().await;
    state.helix = fake_helix(&[("111", "alice"), ("222", "bob"), ("333", "evilbot")]);
    let owner = Owner::login(&state);

    let defaults = state.settings_store.defaults().clone();
    let res = owner
        .save(
            &state,
            &defaults,
            &[
                ("twitch.hidden_admins", "alice\nbob"),
                ("twitch.viewer_allowlist", "bob"),
                ("twitch.emote_usage_deny_list", "evilbot"),
            ],
        )
        .await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let s = state.settings.load();
    assert_eq!(s.twitch.hidden_admins, ["111", "222"]);
    assert_eq!(s.twitch.viewer_allowlist, ["222"]);
    assert_eq!(s.twitch.emote_usage_deny_list, ["333"]);

    // `alice` renamed; Helix no longer knows `bob`'s id, so it shows raw.
    state.helix = fake_helix(&[("111", "alice_new"), ("333", "evilbot")]);
    let res = owner.get(&state, "/settings").await;
    assert_eq!(res.status(), StatusCode::OK);
    let html = body_string(res).await;
    for (name, joined) in [
        ("twitch.hidden_admins", "alice_new\n222"),
        ("twitch.viewer_allowlist", "222"),
        ("twitch.emote_usage_deny_list", "evilbot"),
    ] {
        let tag = tag_with_name(&html, name);
        assert!(tag.starts_with("<input"), "{name} must be an input");
        assert_eq!(attr(tag, "type"), Some("hidden"), "{name} canonical input");
        assert_eq!(attr(tag, "value"), Some(joined), "{name} ordered value");
    }

    // Posting the page back keeps the ids (raw one included) and deduplicates
    // case variants and raw-id/login pairs that resolve to the same user.
    let current = state.settings.load();
    let res = owner
        .save(
            &state,
            &current,
            &[
                ("twitch.hidden_admins", "alice_new\nALICE_NEW\n111\n222"),
                ("twitch.viewer_allowlist", "222"),
                ("twitch.emote_usage_deny_list", "evilbot"),
            ],
        )
        .await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let s = state.settings.load();
    assert_eq!(s.twitch.hidden_admins, ["111", "222"]);
    assert_eq!(s.twitch.viewer_allowlist, ["222"]);
    assert_eq!(s.twitch.emote_usage_deny_list, ["333"]);
}

#[tokio::test]
async fn permissions_list_rejects_unknown_login() {
    let (mut state, _dirs) = owner_state().await;
    state.helix = fake_helix(&[("111", "alice")]);
    let res = post_settings(&state, &[("twitch.hidden_admins", "alice\nghost")]).await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert!(body_string(res).await.contains("twitch.hidden_admins[1]"));
    assert!(state.settings.load().twitch.hidden_admins.is_empty());
}

/// A validation error must re-render untouched cards from the *stored*
/// settings, not from compiled defaults: the whole page posts as one form,
/// so a card echoed at its default gets submitted as an explicit
/// "set to default" on the corrective save and wipes settings silently.
#[tokio::test]
async fn validation_error_preserves_stored_ai_settings() {
    let (state, _dirs) = owner_state().await;
    Box::pin(seed_chat_profiles(&state, &["a", "b"], "b")).await;

    let current = state.settings.load();
    // Fail validation on a different card: the inject budget must cover
    // SOUL + LORE, and 1024 bytes does not.
    let res = Owner::login(&state)
        .save(
            &state,
            &current,
            &[("ai.memory.inject_byte_budget", "1024")],
        )
        .await;
    assert_eq!(
        res.status(),
        StatusCode::BAD_REQUEST,
        "too-small inject budget must fail validation",
    );
    let html = body_string(res).await;
    assert!(
        html.contains("inject_byte_budget"),
        "response must surface the failing field; got: {html}",
    );
    assert!(
        html.contains("name=\"ai.grok.profile\"") && html.contains("value=\"b\" selected"),
        "stored grok profile override must survive the validation re-render; got: {html}",
    );
    assert_eq!(
        state.settings.load().ai.grok.profile,
        "b",
        "validation rejection must not mutate stored settings",
    );
}

fn decision_profile(name: &str) -> AiProfile {
    AiProfile {
        name: name.into(),
        key: Some("k".into()),
        provider: AiProvider::OpenRouter,
        model: "decider".into(),
        timeout: 30,
        kind: ProfileKind::Decision,
        ..Default::default()
    }
}

/// Adds a Decision profile named `dec` to the persisted profile list and
/// optionally points `spoiler.profile` at it.
async fn seed_decision_profile(state: &WebState, point_spoiler: bool) {
    let mut profiles = state.settings.load().ai.profiles.clone();
    profiles.push(decision_profile("dec"));
    let mut o = SettingsOverrides::default();
    o.ai.profiles = Some(profiles);
    if point_spoiler {
        o.spoiler.profile = Some("dec".into());
        o.spoiler.default_game = Some("Hades 2".into());
        o.spoiler.confidence_floor = Some(70);
    }
    state
        .settings_store
        .apply(o, test_actor())
        .await
        .expect("seed decision profile");
}

/// The real page always posts the spoiler card, but a form that omits the
/// fields (older tab, hand-rolled client) must leave persisted values alone.
#[tokio::test]
async fn save_without_spoiler_fields_keeps_persisted_spoiler_settings() {
    let (state, _dirs) = owner_state().await;
    Box::pin(seed_decision_profile(&state, true)).await;
    let res = post_settings(&state, &[("cooldowns.ai", "99")]).await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let s = state.settings.load();
    assert_eq!(s.cooldowns.ai, 99);
    assert_eq!(s.spoiler.profile, "dec");
    assert_eq!(s.spoiler.default_game, "Hades 2");
    assert_eq!(s.spoiler.confidence_floor, 70);
}

/// Each profile picker offers only the profiles its agent may use, and an
/// empty "off" option only where the agent is optional.
#[tokio::test]
async fn profile_pickers_list_only_eligible_profiles() {
    let (state, _dirs) = owner_state().await;
    Box::pin(seed_decision_profile(&state, false)).await;
    let res = Owner::login(&state).get(&state, "/settings").await;
    assert_eq!(res.status(), StatusCode::OK);
    let html = body_string(res).await;
    let inner = select_inner(&html, "spoiler.profile");
    assert!(
        inner.contains("value=\"\""),
        "needs the off option: {inner}"
    );
    assert!(inner.contains("value=\"dec\""), "{inner}");
    let chat_names: Vec<String> = state
        .settings
        .load()
        .ai
        .profiles
        .iter()
        .filter(|p| p.kind == ProfileKind::Chat)
        .map(|p| p.name.clone())
        .collect();
    assert!(!chat_names.is_empty());
    for n in &chat_names {
        assert!(
            !inner.contains(&format!("value=\"{n}\"")),
            "chat profile {n} leaked into spoiler dropdown"
        );
    }
    let feedback = select_inner(&html, "feedback.profile");
    assert!(
        feedback.contains("value=\"\""),
        "feedback classifier is optional: {feedback}"
    );
    assert!(feedback.contains("value=\"dec\""), "{feedback}");
    for n in &chat_names {
        assert!(
            !feedback.contains(&format!("value=\"{n}\"")),
            "chat profile {n} leaked into feedback dropdown"
        );
    }
    for agent in [
        "ai.aurora.profile",
        "ai.grok.profile",
        "ai.dreamer.profile",
        "ai.media.profile",
        "ai.recap.profile",
    ] {
        let inner = select_inner(&html, agent);
        assert!(
            !inner.contains("value=\"dec\""),
            "{agent} must not list a Decision profile: {inner}"
        );
    }
    for required in [
        "ai.aurora.profile",
        "ai.grok.profile",
        "ai.dreamer.profile",
        "ai.media.profile",
    ] {
        let inner = select_inner(&html, required);
        assert!(
            !inner.contains("value=\"\""),
            "{required} must not offer an empty profile option; select inner: {inner}"
        );
    }
    assert!(
        select_inner(&html, "ai.recap.profile").contains("value=\"\""),
        "Recap profile picker must retain an empty (off) option",
    );
}

/// Return the opening tag (`<input …>`, `<select …>`, …) that carries
/// `name="{name}"`.
fn tag_with_name<'a>(html: &'a str, name: &str) -> &'a str {
    let marker = format!("name=\"{name}\"");
    let at = html
        .find(&marker)
        .unwrap_or_else(|| panic!("missing element with {marker}"));
    let start = html[..at].rfind('<').expect("tag open");
    let end = at + html[at..].find('>').expect("tag close");
    &html[start..=end]
}

/// The markup between `<form id="settings-form"` and its `</form>`.
fn settings_form(html: &str) -> &str {
    let start = html
        .find("<form id=\"settings-form\"")
        .expect("settings form present");
    let end = start + html[start..].find("</form>").expect("settings form closed");
    &html[start..end]
}

/// Value of `attr="…"` inside a single tag (attributes may be separated by
/// any whitespace).
fn attr<'a>(tag: &'a str, attr: &str) -> Option<&'a str> {
    let marker = format!("{attr}=\"");
    let mut from = 0;
    while let Some(rel) = tag[from..].find(&marker) {
        let at = from + rel;
        if tag[..at].ends_with(char::is_whitespace) {
            let v = &tag[at + marker.len()..];
            return Some(&v[..v.find('"')?]);
        }
        from = at + marker.len();
    }
    None
}

/// POST only `_csrf` plus `fields` (no baseline form fields).
async fn post_raw(state: &WebState, fields: &[(&str, &str)]) -> Response<Body> {
    let owner = Owner::login(state);
    let body = std::iter::once(("_csrf", owner.csrf.as_str()))
        .chain(fields.iter().copied())
        .map(|(k, v)| format!("{}={}", urlencoding::encode(k), urlencoding::encode(v)))
        .collect::<Vec<_>>()
        .join("&");
    owner.post(state, "/settings", body).await
}

/// Every nav link jumps to a card whose id and `data-section` both match
/// the link's `data-target`; app.js looks cards up by either.
#[tokio::test]
async fn settings_nav_links_match_card_ids() {
    let (state, _dirs) = owner_state().await;
    let html = body_string(Owner::login(&state).get(&state, "/settings").await).await;

    let mut seen = 0;
    for (at, _) in html.match_indices("href=\"#sec-") {
        let link_start = html[..at].rfind('<').expect("open tag");
        let link = &html[link_start..at + html[at..].find('>').expect("closed tag")];
        let target = attr(link, "href")
            .expect("href")
            .trim_start_matches("#sec-");
        assert_eq!(attr(link, "data-target"), Some(target), "{link}");

        let id = format!("id=\"sec-{target}\"");
        let card_at = html
            .find(&id)
            .unwrap_or_else(|| panic!("no card with {id}"));
        let card = &html[card_at..card_at + html[card_at..].find('>').expect("closed tag")];
        assert_eq!(attr(card, "data-section"), Some(target), "{card}");
        seen += 1;
    }
    assert!(seen > 0, "no nav links rendered");
}

/// Every form knob in the table has a rendered control, every rendered
/// control is a form knob (or `_csrf` / a `.__shown` sentinel), and number
/// inputs carry exactly the table's min/max.
#[tokio::test]
async fn settings_form_names_match_the_knob_table() {
    let (state, _dirs) = owner_state().await;
    let res = Owner::login(&state).get(&state, "/settings").await;
    assert_eq!(res.status(), StatusCode::OK);
    let html = body_string(res).await;
    let form = settings_form(&html);

    let mut names = std::collections::BTreeSet::new();
    let mut from = 0;
    while let Some(rel) = form[from..].find("name=\"") {
        let at = from + rel;
        let v = &form[at + "name=\"".len()..];
        let end = v.find('"').expect("closed name attr");
        if form[..at].ends_with(char::is_whitespace) {
            names.insert(v[..end].to_owned());
        }
        from = at + "name=\"".len() + end;
    }

    let knobs = twitch_1337_core::settings::knobs();
    let form_paths: std::collections::BTreeSet<&str> = knobs
        .iter()
        .filter(|k| k.form)
        .map(|k| k.path.as_str())
        .collect();
    for path in &form_paths {
        assert!(names.contains(*path), "form knob {path} is not rendered");
    }
    for name in &names {
        assert!(
            form_paths.contains(name.as_str()) || name == "_csrf" || name.ends_with(".__shown"),
            "rendered name {name} is not a form knob path",
        );
    }

    for k in knobs.iter().filter(|k| k.form) {
        let tag = tag_with_name(form, &k.path);
        if attr(tag, "type") != Some("number") {
            continue;
        }
        assert_eq!(attr(tag, "min"), k.min.as_deref(), "{} min", k.path);
        assert_eq!(attr(tag, "max"), k.max.as_deref(), "{} max", k.path);
    }
}

/// #621: a malformed byte size used to parse as "no override" and silently
/// reset the knob to its compiled default.
#[tokio::test]
async fn malformed_media_size_returns_400_and_keeps_saved_value() {
    let (state, (_p, _m, settings_dir)) = owner_state().await;
    let res = post_settings(&state, &[("ai.media.max_image_size", "5 MB")]).await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let settings_ron = settings_dir.path().join("settings.ron");
    let saved = std::fs::read(&settings_ron).expect("settings.ron persisted");

    for bad in ["not-a-size", "5 MBB"] {
        let res = post_settings(&state, &[("ai.media.max_image_size", bad)]).await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST, "{bad}");
        let html = body_string(res).await;
        assert!(
            html.contains("ai.media.max_image_size"),
            "{bad}: response must surface the invalid field; got: {html}",
        );
        assert_eq!(
            state.settings.load().ai.media.max_image_size.as_u64(),
            5_000_000,
            "{bad}"
        );
        assert_eq!(std::fs::read(&settings_ron).unwrap(), saved, "{bad}");
    }
}

const BYTE_SIZE_PATHS: [&str; 10] = [
    "ai.media.max_image_size",
    "ai.media.max_pdf_size",
    "ai.media.max_audio_size",
    "ai.media.max_video_size",
    "ai.media.max_text_size",
    "ai.memory.soul_bytes",
    "ai.memory.lore_bytes",
    "ai.memory.user_bytes",
    "ai.memory.scratch_bytes",
    "ai.memory.inject_byte_budget",
];

/// #640: a 0 byte-size limit rejects every fetch or memory write, so each of
/// the ten byte-size knobs must refuse 0 with a field error and keep the
/// stored settings untouched.
#[tokio::test]
async fn zero_byte_size_returns_400_with_field_error() {
    let (state, (_p, _m, settings_dir)) = owner_state().await;
    let settings_ron = settings_dir.path().join("settings.ron");
    let res = post_settings(&state, &[]).await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let saved = std::fs::read(&settings_ron).expect("settings.ron persisted");
    let before = state.settings.load().ai.clone();

    for path in BYTE_SIZE_PATHS {
        let res = post_settings(&state, &[(path, "0")]).await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST, "{path}");
        let html = body_string(res).await;
        assert!(
            html.contains(path),
            "{path}: response must surface the min-bound field error; got: {html}",
        );
        assert_eq!(state.settings.load().ai, before, "{path}");
        assert_eq!(std::fs::read(&settings_ron).unwrap(), saved, "{path}");
    }
}

#[tokio::test]
async fn changing_a_restart_knob_flashes_its_path() {
    let (state, _dirs) = owner_state().await;
    assert_ne!(state.settings.load().aviationstack.timeout_secs, 20);
    let res = post_raw(
        &state,
        &[
            ("aviationstack.__shown", "1"),
            ("aviationstack.enabled", "1"),
            ("aviationstack.timeout_secs", "20"),
        ],
    )
    .await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let flash = read_flash(&res).expect("save must emit a flash cookie");
    assert!(
        flash.contains("Restart bot to apply: ") && flash.contains("aviationstack.timeout_secs"),
        "restart flash must list the changed knob; got {flash:?}",
    );
}

#[tokio::test]
async fn link_correction_checkboxes_round_trip_both_directions() {
    let (state, _dirs) = owner_state().await;

    // Sentinel posted; only reddit ticked; cap 4. The other two checkboxes
    // are omitted, so they must save as false.
    let res = post_raw(
        &state,
        &[
            ("link_correction.__shown", "1"),
            ("link_correction.reddit", "1"),
            ("link_correction.max_links", "4"),
        ],
    )
    .await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let lc = &state.settings.load().link_correction;
    assert!(!lc.mydealz);
    assert!(lc.reddit);
    assert!(!lc.x_twitter);
    assert_eq!(lc.max_links, 4);

    // Second form flips membership: mydealz + x_twitter ticked, reddit
    // omitted, cap back to 2.
    let res = post_raw(
        &state,
        &[
            ("link_correction.__shown", "1"),
            ("link_correction.mydealz", "1"),
            ("link_correction.x_twitter", "1"),
            ("link_correction.max_links", "2"),
        ],
    )
    .await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let lc = &state.settings.load().link_correction;
    assert!(lc.mydealz);
    assert!(!lc.reddit);
    assert!(lc.x_twitter);
    assert_eq!(lc.max_links, 2);

    // Without the sentinel, an absent checkbox is "no change".
    let res = post_raw(&state, &[("link_correction.max_links", "3")]).await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let lc = &state.settings.load().link_correction;
    assert!(lc.mydealz && lc.x_twitter && !lc.reddit);
    assert_eq!(lc.max_links, 3);
}

/// Every row is labelled with the knob's short name, never its dotted path.
/// Every newline-list knob uses the reusable pill editor in a wide row and
/// keeps its canonical value in a hidden input, not a textarea.
#[tokio::test]
async fn settings_rows_use_short_labels_and_wide_pill_editors() {
    let (state, _dirs) = owner_state().await;
    let res = Owner::login(&state).get(&state, "/settings").await;
    assert_eq!(res.status(), StatusCode::OK);
    let html = body_string(res).await;
    let form = settings_form(&html);

    let mut labels = 0;
    for chunk in form.split("<code class=\"row-key\">").skip(1) {
        let label = &chunk[..chunk.find("</code>").expect("closed row key")];
        assert!(!label.contains('.'), "row label {label:?} is a dotted path");
        labels += 1;
    }
    assert!(labels > 50, "settings form lost its rows ({labels})");
    // #703: hints are escaped exactly once, never as a double-escaped entity.
    assert!(
        !html.contains("&#38;lt;") && !html.contains("&amp;lt;"),
        "double-escaped entity in settings hints"
    );

    for name in PILL_EDITOR_PATHS {
        let canonical = tag_with_name(form, name);
        assert!(
            canonical.starts_with("<input"),
            "{name} must not be a textarea"
        );
        assert_eq!(attr(canonical, "type"), Some("hidden"), "{name}");
        assert_eq!(attr(canonical, "class"), Some("pill-canonical"), "{name}");
        assert!(
            form.contains(&format!("id=\"{name}_entry\"")),
            "{name} entry input missing"
        );

        let marker = format!("data-pill-editor=\"{name}\"");
        let at = form
            .find(&marker)
            .unwrap_or_else(|| panic!("{name} pill editor"));
        let row_start = form[..at].rfind("<div class=\"settings-row").expect("row");
        let row_tag = &form[row_start..row_start + form[row_start..].find('>').expect("row tag")];
        assert!(row_tag.contains("row-wide"), "{name} is not in a wide row");
    }
    assert_eq!(
        form.matches("data-pill-editor=\"").count(),
        PILL_EDITOR_PATHS.len(),
        "unexpected pill editor count"
    );
}

#[tokio::test]
async fn restart_requires_csrf_then_stops_the_lifecycle() {
    let (state, _dirs) = owner_state().await;
    let owner = Owner::login(&state);

    let res = owner
        .post(&state, "/settings/restart", "_csrf=bogus".to_owned())
        .await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    assert!(!state.lifecycle.is_cancelled(), "bad CSRF must not stop");

    let res = owner
        .post(&state, "/settings/restart", format!("_csrf={}", owner.csrf))
        .await;
    assert_eq!(res.status(), StatusCode::OK);
    assert!(res.headers().contains_key(header::REFRESH));
    assert!(state.lifecycle.is_cancelled(), "owner restart must stop");
}

#[tokio::test]
async fn save_requires_csrf() {
    let (state, _dirs) = owner_state().await;
    let owner = Owner::login(&state);
    let before = state.settings.load().cooldowns.ai;
    let defaults = state.settings_store.defaults().clone();
    let bogus = save_form_body("bogus", &defaults, &[("cooldowns.ai", "15")]);
    let missing = bogus.replacen("_csrf=bogus&", "", 1);
    assert_ne!(missing, bogus, "fixture must start with the _csrf field");
    for body in [bogus, missing] {
        let res = owner.post(&state, "/settings", body).await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
    }
    assert_eq!(
        state.settings.load().cooldowns.ai,
        before,
        "bad CSRF must not save"
    );
}
