//! Integration tests for /ai-profiles CRUD (owner-gated — issue I1: a
//! profile carries `base_url`/`key`, the same credential surface that was
//! owner-only on `main`).

use std::{collections::HashMap, fs, sync::Arc};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use secrecy::SecretString;
use tower::ServiceExt as _;
use twitch_1337_core::settings::{Actor, AiProfile, AiProvider, SettingsOverrides};
use twitch_1337_web::build_router;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_partial_json, header as request_header, method, path},
};

use super::helpers;
use helpers::{
    FakeHelix, build_state_with_all_dirs, cookie_header, insert_session_as, install_crypto,
};

fn empty_helix() -> Arc<FakeHelix> {
    Arc::new(FakeHelix {
        users: Default::default(),
    })
}

async fn body_string(res: axum::http::Response<Body>) -> String {
    let bytes = to_bytes(res.into_body(), 1024 * 1024).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn profile(name: &str) -> AiProfile {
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

/// Apply profiles via the store so we can seed pre-test state without going
/// through the dashboard.
async fn seed_profiles(state: &twitch_1337_web::WebState, rows: Vec<AiProfile>, active: &str) {
    state
        .settings_store
        .apply(
            SettingsOverrides {
                ai: twitch_1337_core::settings::AiOverrides {
                    profiles: Some(rows),
                    aurora: twitch_1337_core::settings::AiAuroraOverrides {
                        profile: Some(Some(active.to_owned())),
                        ..Default::default()
                    },
                    grok: twitch_1337_core::settings::AiGrokOverrides {
                        profile: Some(Some(active.to_owned())),
                        ..Default::default()
                    },
                    dreamer: twitch_1337_core::settings::AiDreamerOverrides {
                        profile: Some(Some(active.to_owned())),
                        ..Default::default()
                    },
                    emotes_agent: twitch_1337_core::settings::AiEmotesAgentOverrides {
                        profile: Some(Some(active.to_owned())),
                        ..Default::default()
                    },
                    media: twitch_1337_core::settings::AiMediaOverrides {
                        profile: Some(Some(active.to_owned())),
                        ..Default::default()
                    },
                    recap: twitch_1337_core::settings::AiRecapOverrides {
                        profile: Some(None),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                ..Default::default()
            },
            Actor {
                user_id: "test".into(),
                user_login: "test".into(),
            },
        )
        .await
        .expect("seed profiles");
}

#[tokio::test]
async fn delete_refuses_to_remove_the_last_profile() {
    install_crypto();
    let (state, _td_p, _td_m, _td_s) = build_state_with_all_dirs(empty_helix()).await;
    Box::pin(seed_profiles(&state, vec![profile("only")], "only")).await;
    let (sid, csrf_cookie, bare_csrf) =
        insert_session_as(&state, "999", "owner", twitch_1337_web::auth::Role::Owner);
    let app = build_router(state.clone());

    let body = format!("_csrf={csrf}", csrf = urlencoding::encode(&bare_csrf));
    let req = Request::builder()
        .method("POST")
        .uri("/ai-profiles/only/delete")
        .header(header::COOKIE, cookie_header(&sid, &csrf_cookie))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK); // re-rendered with an error
    assert_eq!(state.settings.load().ai.profiles.len(), 1);
}

/// I1: `/ai-profiles` moved from mod-gated to owner-gated because a profile
/// carries `base_url` and `key`, the same credential surface `/settings`
/// kept owner-only on `main`. A mod (who was admitted here before this fix)
/// must now be refused; an owner must still be admitted.
#[tokio::test]
async fn the_page_is_owner_gated() {
    install_crypto();
    let (state, _td_p, _td_m, _td_s) = build_state_with_all_dirs(empty_helix()).await;

    let (sid, csrf_cookie, _bare_csrf) =
        insert_session_as(&state, "111", "viewer", twitch_1337_web::auth::Role::Viewer);
    let app = build_router(state.clone());
    let req = Request::builder()
        .uri("/ai-profiles")
        .header(header::COOKIE, cookie_header(&sid, &csrf_cookie))
        .body(Body::empty())
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(
        res.status(),
        StatusCode::FORBIDDEN,
        "a viewer must be refused"
    );

    let (sid, csrf_cookie, _bare_csrf) =
        insert_session_as(&state, "999", "mod", twitch_1337_web::auth::Role::Mod);
    let app = build_router(state.clone());
    let req = Request::builder()
        .uri("/ai-profiles")
        .header(header::COOKIE, cookie_header(&sid, &csrf_cookie))
        .body(Body::empty())
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN, "a mod must be refused");

    let (sid, csrf_cookie, _bare_csrf) =
        insert_session_as(&state, "123", "owner", twitch_1337_web::auth::Role::Owner);
    let app = build_router(state.clone());
    let req = Request::builder()
        .uri("/ai-profiles")
        .header(header::COOKIE, cookie_header(&sid, &csrf_cookie))
        .body(Body::empty())
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK, "an owner must be admitted");
}

#[tokio::test]
async fn edit_renaming_profile_rewrites_every_pointer() {
    install_crypto();
    let (state, _td_p, _td_m, td_s) = build_state_with_all_dirs(empty_helix()).await;
    Box::pin(seed_profiles(&state, vec![profile("old")], "old")).await;
    state
        .settings_store
        .apply(
            SettingsOverrides {
                ai: twitch_1337_core::settings::AiOverrides {
                    recap: twitch_1337_core::settings::AiRecapOverrides {
                        profile: Some(Some("old".into())),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                ..Default::default()
            },
            Actor {
                user_id: "test".into(),
                user_login: "test".into(),
            },
        )
        .await
        .expect("seed recap pointer");
    let mut rat = SettingsOverrides::default();
    rat.council.rat.guard_profile = Some("old".into());
    state
        .settings_store
        .apply(
            rat,
            Actor {
                user_id: "test".into(),
                user_login: "test".into(),
            },
        )
        .await
        .expect("seed Rat guard pointer");
    let settings_path = td_s.path().join("settings.ron");
    let (sid, csrf_cookie, bare_csrf) =
        insert_session_as(&state, "999", "owner", twitch_1337_web::auth::Role::Owner);
    let app = build_router(state.clone());

    let body = format!(
        "_csrf={csrf}&name=renamed&provider=open_router&model=some-model&timeout=30&key=k",
        csrf = urlencoding::encode(&bare_csrf),
    );
    let req = Request::builder()
        .method("POST")
        .uri("/ai-profiles/old/edit")
        .header(header::COOKIE, cookie_header(&sid, &csrf_cookie))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    let status = res.status();
    let html = body_string(res).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{html}");
    let settings = state.settings.load();
    assert_eq!(settings.ai.profiles.len(), 1);
    assert_eq!(settings.ai.profiles[0].name, "renamed");
    assert_eq!(settings.ai.aurora.profile, "renamed");
    assert_eq!(settings.ai.grok.profile, "renamed");
    assert_eq!(settings.ai.dreamer.profile, "renamed");
    assert_eq!(settings.ai.emotes_agent.profile, "renamed");
    assert_eq!(settings.ai.media.profile, "renamed");
    assert_eq!(settings.ai.recap.profile.as_deref(), Some("renamed"));
    assert_eq!(settings.council.rat.guard_profile, "renamed");

    let persisted: SettingsOverrides =
        ron::from_str(&fs::read_to_string(settings_path).unwrap()).unwrap();
    assert_eq!(persisted.ai.aurora.profile, Some(Some("renamed".into())));
    assert_eq!(persisted.ai.grok.profile, Some(Some("renamed".into())));
    assert_eq!(persisted.ai.dreamer.profile, Some(Some("renamed".into())));
    assert_eq!(
        persisted.ai.emotes_agent.profile,
        Some(Some("renamed".into()))
    );
    assert_eq!(persisted.ai.media.profile, Some(Some("renamed".into())));
    assert_eq!(persisted.ai.recap.profile, Some(Some("renamed".into())));
}

#[tokio::test]
async fn delete_refuses_every_referenced_agent_pointer() {
    for pointer in [
        "aurora",
        "grok",
        "dreamer",
        "emotes_agent",
        "media",
        "recap",
        "spoiler",
        "feedback",
        "proactive",
    ] {
        install_crypto();
        let (state, _td_p, _td_m, _td_s) = build_state_with_all_dirs(empty_helix()).await;
        let b = match pointer {
            "spoiler" | "feedback" | "proactive" => decision("b"),
            _ => profile("b"),
        };
        Box::pin(seed_profiles(&state, vec![profile("a"), b], "a")).await;
        let mut overrides = SettingsOverrides::default();
        let ai = &mut overrides.ai;
        match pointer {
            "aurora" => ai.aurora.profile = Some(Some("b".into())),
            "grok" => ai.grok.profile = Some(Some("b".into())),
            "dreamer" => ai.dreamer.profile = Some(Some("b".into())),
            "emotes_agent" => ai.emotes_agent.profile = Some(Some("b".into())),
            "media" => ai.media.profile = Some(Some("b".into())),
            "recap" => ai.recap.profile = Some(Some("b".into())),
            "proactive" => ai.proactive.profile = Some("b".into()),
            "spoiler" => overrides.spoiler.profile = Some("b".into()),
            "feedback" => overrides.feedback.profile = Some("b".into()),
            _ => unreachable!(),
        }
        state
            .settings_store
            .apply(
                overrides,
                Actor {
                    user_id: "test".into(),
                    user_login: "test".into(),
                },
            )
            .await
            .expect("seed agent pointer");
        let (sid, csrf_cookie, bare_csrf) =
            insert_session_as(&state, "999", "owner", twitch_1337_web::auth::Role::Owner);
        let app = build_router(state.clone());

        let body = format!("_csrf={csrf}", csrf = urlencoding::encode(&bare_csrf));
        let req = Request::builder()
            .method("POST")
            .uri("/ai-profiles/b/delete")
            .header(header::COOKIE, cookie_header(&sid, &csrf_cookie))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(body))
            .unwrap();
        let res = app.oneshot(req).await.unwrap();
        assert_eq!(
            res.status(),
            StatusCode::OK,
            "{pointer} reference must block delete"
        );
        assert_eq!(
            state.settings.load().ai.profiles.len(),
            2,
            "{pointer} reference must preserve the profile"
        );
    }
}

#[tokio::test]
async fn delete_allows_unreferenced_profile_when_recap_is_off() {
    install_crypto();
    let (state, _td_p, _td_m, _td_s) = build_state_with_all_dirs(empty_helix()).await;
    Box::pin(seed_profiles(&state, vec![profile("a"), profile("b")], "a")).await;
    let (sid, csrf_cookie, bare_csrf) =
        insert_session_as(&state, "999", "owner", twitch_1337_web::auth::Role::Owner);
    let app = build_router(state.clone());

    let body = format!("_csrf={csrf}", csrf = urlencoding::encode(&bare_csrf));
    let req = Request::builder()
        .method("POST")
        .uri("/ai-profiles/b/delete")
        .header(header::COOKIE, cookie_header(&sid, &csrf_cookie))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let settings = state.settings.load();
    assert_eq!(settings.ai.profiles.len(), 1);
    assert_eq!(settings.ai.profiles[0].name, "a");
    assert_eq!(settings.ai.recap.profile, None);
}

/// A rename that also trips store-level validation (an unsupported
/// `reasoning_effort` here) must re-render the edit form pointed at the
/// ORIGINAL name, not the rejected rename — otherwise the user's fix-up
/// resubmit POSTs to a profile that was never created and is told it was
/// deleted.
#[tokio::test]
async fn edit_rename_with_rejected_field_reopens_under_the_original_name_then_succeeds() {
    install_crypto();
    let (state, _td_p, _td_m, _td_s) = build_state_with_all_dirs(empty_helix()).await;
    Box::pin(seed_profiles(&state, vec![profile("old")], "old")).await;
    let (sid, csrf_cookie, bare_csrf) =
        insert_session_as(&state, "999", "owner", twitch_1337_web::auth::Role::Owner);
    let app = build_router(state.clone());

    // Step 1: rename "old" -> "renamed" while also picking an effort the
    // provider (open_ai, which stops at high) does not support. The store
    // rejects this; the re-rendered form must still target "old".
    let bad_body = format!(
        "_csrf={csrf}&name=renamed&provider=open_ai&model=gpt-5&timeout=30&key=k&reasoning_effort=xhigh",
        csrf = urlencoding::encode(&bare_csrf),
    );
    let req = Request::builder()
        .method("POST")
        .uri("/ai-profiles/old/edit")
        .header(header::COOKIE, cookie_header(&sid, &csrf_cookie))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(bad_body))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK, "validation error re-renders");
    let html = body_string(res).await;
    assert!(
        html.contains("action=\"/ai-profiles/old/edit\""),
        "re-rendered edit form must still target the original name, not the \
         rejected rename; body was: {html}"
    );
    assert!(
        !html.contains("action=\"/ai-profiles/renamed/edit\""),
        "must not target the nonexistent renamed profile"
    );
    let settings = state.settings.load();
    assert_eq!(settings.ai.profiles.len(), 1);
    assert_eq!(
        settings.ai.profiles[0].name, "old",
        "rejected rename must not persist"
    );
    assert_eq!(settings.ai.aurora.profile, "old");

    // Step 2: resubmit the corrected edit to the action the page actually
    // rendered (still "/ai-profiles/old/edit") — the rename must land, and
    // Since Aurora named "old", its pointer must follow it.
    let good_body = format!(
        "_csrf={csrf}&name=renamed&provider=open_ai&model=gpt-5&timeout=30&key=k",
        csrf = urlencoding::encode(&bare_csrf),
    );
    let req = Request::builder()
        .method("POST")
        .uri("/ai-profiles/old/edit")
        .header(header::COOKIE, cookie_header(&sid, &csrf_cookie))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(good_body))
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let settings = state.settings.load();
    assert_eq!(settings.ai.profiles.len(), 1);
    assert_eq!(
        settings.ai.profiles[0].name, "renamed",
        "rename must actually land"
    );
    assert_eq!(settings.ai.aurora.profile, "renamed");
}

/// Someone else deleted the profile while its edit form was open.
#[tokio::test]
async fn edit_of_a_deleted_profile_keeps_the_input_and_says_so() {
    install_crypto();
    let (state, _td_p, _td_m, _td_s) = build_state_with_all_dirs(empty_helix()).await;
    Box::pin(seed_profiles(&state, vec![profile("a")], "a")).await;
    let (sid, csrf_cookie, bare_csrf) =
        insert_session_as(&state, "999", "owner", twitch_1337_web::auth::Role::Owner);

    let body = format!(
        "_csrf={csrf}&name=typed-name&provider=open_router&model=kept-model&timeout=42&key=k",
        csrf = urlencoding::encode(&bare_csrf),
    );
    let res = post_form(
        build_router(state.clone()),
        &sid,
        &csrf_cookie,
        "/ai-profiles/gone/edit",
        body,
    )
    .await;
    assert_eq!(res.status(), StatusCode::OK, "re-renders, no redirect");
    let html = body_string(res).await;
    let summary = error_summary(&html);
    assert!(summary.contains("gone"), "names the profile: {summary}");
    assert_summary_has_no_storage_paths(summary);
    assert!(
        html.contains("action=\"/ai-profiles/add\""),
        "input moves to the new-profile form; got {html}"
    );
    for kept in ["typed-name", "kept-model", "42"] {
        assert!(
            html.contains(&format!("value=\"{kept}\"")),
            "{kept} must be preserved; got {html}"
        );
    }
    let settings = state.settings.load();
    assert_eq!(settings.ai.profiles.len(), 1);
    assert_eq!(settings.ai.profiles[0].name, "a");
}

/// Profile names are only checked for being non-blank. The rendered edit
/// action must reach the same profile through the router when the name holds
/// `/`, `%` or `#`, instead of 404ing or matching a different profile.
#[tokio::test]
async fn edit_form_action_round_trips_names_with_reserved_chars() {
    install_crypto();
    let name = "a/b 50%#x";
    let (state, _td_p, _td_m, _td_s) = build_state_with_all_dirs(empty_helix()).await;
    Box::pin(seed_profiles(
        &state,
        vec![profile(name), profile("a")],
        "a",
    ))
    .await;
    let (sid, csrf_cookie, bare_csrf) =
        insert_session_as(&state, "999", "owner", twitch_1337_web::auth::Role::Owner);
    let app = build_router(state.clone());

    let req = Request::builder()
        .uri(format!("/ai-profiles?edit={}", urlencoding::encode(name)))
        .header(header::COOKIE, cookie_header(&sid, &csrf_cookie))
        .body(Body::empty())
        .unwrap();
    let html = body_string(app.clone().oneshot(req).await.unwrap()).await;
    let action = html
        .split("action=\"")
        .skip(1)
        .filter_map(|s| s.split('"').next())
        .find(|a| a.ends_with("/edit"))
        .unwrap_or_else(|| panic!("no edit form action rendered; body was: {html}"))
        .to_owned();

    let body = format!(
        "_csrf={csrf}&name=renamed&provider=open_router&model=m2&timeout=30&key=k",
        csrf = urlencoding::encode(&bare_csrf),
    );
    let res = post_form(app, &sid, &csrf_cookie, &action, body).await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER, "POST {action}");
    let settings = state.settings.load();
    let mut names: Vec<_> = settings
        .ai
        .profiles
        .iter()
        .map(|p| p.name.as_str())
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        ["a", "renamed"],
        "POST {action} must rename {name:?}"
    );
}

fn decision(name: &str) -> AiProfile {
    AiProfile {
        kind: twitch_1337_core::settings::ProfileKind::Decision,
        ..profile(name)
    }
}

async fn post_form(
    app: axum::Router,
    sid: &str,
    csrf_cookie: &str,
    uri: &str,
    body: String,
) -> axum::http::Response<Body> {
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::COOKIE, cookie_header(sid, csrf_cookie))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .unwrap();
    app.oneshot(req).await.unwrap()
}

fn model_listing_form(
    csrf: &str,
    provider: &str,
    base_url: &str,
    key: &str,
    timeout: u64,
) -> String {
    format!(
        "_csrf={}&name=draft&provider={}&base_url={}&key={}&model=manual-model&timeout={timeout}",
        urlencoding::encode(csrf),
        urlencoding::encode(provider),
        urlencoding::encode(base_url),
        urlencoding::encode(key),
    )
}

async fn post_models(
    app: axum::Router,
    sid: &str,
    csrf_cookie: &str,
    body: String,
) -> axum::http::Response<Body> {
    let req = Request::builder()
        .method("POST")
        .uri("/ai-profiles/models")
        .header(header::COOKIE, cookie_header(sid, csrf_cookie))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header("HX-Request", "true")
        .body(Body::from(body))
        .unwrap();
    app.oneshot(req).await.unwrap()
}

fn use_listing_key(state: &mut twitch_1337_web::WebState) {
    state.llm = Arc::new(
        twitch_1337_core::llm_factory::LlmRegistry::new(None, state.settings.clone()).with_keys(
            HashMap::from([("k".to_owned(), SecretString::from("test-secret"))]),
        ),
    );
}

async fn assert_safe_listing_error(res: axum::http::Response<Body>, forbidden: &[&str]) {
    assert!(
        res.status().is_client_error() || res.status().is_server_error(),
        "listing failures must not be swapped as successful fragments"
    );
    let content_type = res
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    assert!(content_type.starts_with("text/plain"), "{content_type}");
    let text = body_string(res).await;
    assert!(!text.is_empty());
    assert!(text.len() <= 300, "toast text must stay short: {text}");
    assert!(!text.contains("<input"), "{text}");
    assert!(!text.contains("manual-model"), "{text}");
    for value in forbidden {
        assert!(!text.contains(value), "sensitive value leaked: {text}");
    }
}

async fn point_spoiler_at(state: &twitch_1337_web::WebState, name: &str) {
    let mut o = SettingsOverrides::default();
    o.spoiler.profile = Some(name.to_owned());
    state
        .settings_store
        .apply(
            o,
            Actor {
                user_id: "test".into(),
                user_login: "test".into(),
            },
        )
        .await
        .expect("point spoiler");
}

#[tokio::test]
async fn add_decision_profile_on_open_router_persists_kind() {
    install_crypto();
    let (state, _td_p, _td_m, _td_s) = build_state_with_all_dirs(empty_helix()).await;
    Box::pin(seed_profiles(&state, vec![profile("a")], "a")).await;
    let (sid, cc, csrf) =
        insert_session_as(&state, "999", "owner", twitch_1337_web::auth::Role::Owner);
    let body = format!(
        "_csrf={}&name=dec&kind=decision&provider=open_router&model=m&timeout=30&key=k",
        urlencoding::encode(&csrf)
    );
    let res = post_form(
        build_router(state.clone()),
        &sid,
        &cc,
        "/ai-profiles/add",
        body,
    )
    .await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let s = state.settings.load();
    let p = s.ai.profiles.iter().find(|p| p.name == "dec").unwrap();
    assert_eq!(p.kind, twitch_1337_core::settings::ProfileKind::Decision);
}

/// An unchecked box is missing from the POST, and a Decision profile never
/// keeps the switches.
#[tokio::test]
async fn checkboxes_are_saved_shown_and_cleared() {
    install_crypto();
    let (state, _td_p, _td_m, _td_s) = build_state_with_all_dirs(empty_helix()).await;
    Box::pin(seed_profiles(&state, vec![profile("a")], "a")).await;
    let (sid, cc, csrf) =
        insert_session_as(&state, "999", "owner", twitch_1337_web::auth::Role::Owner);
    const ALL: &str = "view_images=true&keep_reasoning=true&check_replies=true";
    for (path, fields, expected) in [
        ("add", format!("kind=chat&{ALL}"), [true; 3]),
        ("eyes/edit", "kind=chat".into(), [false; 3]),
        (
            "eyes/edit",
            "kind=chat&keep_reasoning=true".into(),
            [false, true, false],
        ),
        (
            "eyes/edit",
            "kind=chat&check_replies=true".into(),
            [false, false, true],
        ),
        ("eyes/edit", format!("kind=chat&{ALL}"), [true; 3]),
        ("eyes/edit", format!("kind=decision&{ALL}"), [false; 3]),
    ] {
        let body = format!(
            "_csrf={}&name=eyes&provider=open_router&model=m&timeout=30&key=k&{fields}",
            urlencoding::encode(&csrf)
        );
        let res = post_form(
            build_router(state.clone()),
            &sid,
            &cc,
            &format!("/ai-profiles/{path}"),
            body,
        )
        .await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER, "{fields}");
        let settings = state.settings.load();
        let saved = settings.ai.by_name("eyes").unwrap();
        let saved = [saved.view_images, saved.keep_reasoning, saved.check_replies];
        assert_eq!(saved, expected, "{fields}");

        let req = Request::builder()
            .uri("/ai-profiles?edit=eyes")
            .header(header::COOKIE, cookie_header(&sid, &cc))
            .body(Body::empty())
            .unwrap();
        let res = build_router(state.clone()).oneshot(req).await.unwrap();
        let html = body_string(res).await;
        for (name, expected) in ["view_images", "keep_reasoning", "check_replies"]
            .iter()
            .zip(expected)
        {
            let checkbox = tags_containing(&html, &format!("name=\"{name}\""));
            assert_eq!(checkbox[0].contains("checked"), expected, "{checkbox:?}");
        }
    }
}

/// Renaming a fallback keeps the link; nothing may delete it or turn it into a
/// Decision profile while another profile needs it.
#[tokio::test]
async fn a_fallback_is_saved_shown_followed_and_protected() {
    install_crypto();
    let (state, _td_p, _td_m, _td_s) = build_state_with_all_dirs(empty_helix()).await;
    let rows = vec![profile("main"), profile("local"), profile("cloud")];
    Box::pin(seed_profiles(&state, rows, "main")).await;
    let (sid, cc, csrf) =
        insert_session_as(&state, "999", "owner", twitch_1337_web::auth::Role::Owner);
    let csrf = urlencoding::encode(&csrf).into_owned();
    let fallback = || {
        state
            .settings
            .load()
            .ai
            .by_name("local")
            .unwrap()
            .fallback
            .clone()
    };
    let post = |path: &'static str, fields: &'static str| {
        let body = format!("_csrf={csrf}&provider=open_router&model=m&timeout=30&key=k&{fields}");
        let app = build_router(state.clone());
        let (sid, cc) = (&sid, &cc);
        async move { post_form(app, sid, cc, &format!("/ai-profiles/{path}"), body).await }
    };

    let res = post("local/edit", "name=local&kind=chat&fallback=cloud").await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(fallback().as_deref(), Some("cloud"));

    let req = Request::builder()
        .uri("/ai-profiles?edit=local")
        .header(header::COOKIE, cookie_header(&sid, &cc))
        .body(Body::empty())
        .unwrap();
    let res = build_router(state.clone()).oneshot(req).await.unwrap();
    let html = body_string(res).await;
    let cloud = tags_containing(&html, "value=\"cloud\"");
    assert!(cloud[0].contains("selected"), "{cloud:?}");
    assert!(!html.contains("<option value=\"local\""), "{html}");

    let res = post("cloud/edit", "name=paid&kind=chat").await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(fallback().as_deref(), Some("paid"));

    for (path, fields) in [
        ("paid/delete", ""),
        ("paid/edit", "name=paid&kind=decision"),
        ("local/edit", "name=local&kind=chat&fallback=local"),
        ("local/edit", "name=local&kind=chat&fallback=gone"),
    ] {
        let res = post(path, fields).await;
        assert_eq!(res.status(), StatusCode::OK, "{path} {fields}");
        assert_eq!(fallback().as_deref(), Some("paid"), "{path} {fields}");
        assert!(state.settings.load().ai.by_name("paid").is_some());
    }

    let res = post("local/edit", "name=local&kind=chat&fallback=").await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(fallback(), None);
}

#[tokio::test]
async fn edit_form_preselects_the_profile_kind() {
    install_crypto();
    let (state, _td_p, _td_m, _td_s) = build_state_with_all_dirs(empty_helix()).await;
    Box::pin(seed_profiles(
        &state,
        vec![profile("a"), decision("dec")],
        "a",
    ))
    .await;
    let (sid, cc, _) =
        insert_session_as(&state, "999", "owner", twitch_1337_web::auth::Role::Owner);
    let req = Request::builder()
        .uri("/ai-profiles?edit=dec")
        .header(header::COOKIE, cookie_header(&sid, &cc))
        .body(Body::empty())
        .unwrap();
    let res = build_router(state.clone()).oneshot(req).await.unwrap();
    let html = body_string(res).await;
    assert!(html.contains("name=\"kind\""), "{html}");
    assert!(
        html.contains("value=\"decision\" selected"),
        "decision must be preselected"
    );
}

#[tokio::test]
async fn renaming_a_decision_profile_rewrites_its_pointers() {
    install_crypto();
    let (state, _td_p, _td_m, _td_s) = build_state_with_all_dirs(empty_helix()).await;
    Box::pin(seed_profiles(
        &state,
        vec![profile("a"), decision("dec")],
        "a",
    ))
    .await;
    Box::pin(point_spoiler_at(&state, "dec")).await;
    Box::pin(point_feedback_and_proactive_at(&state, "dec")).await;
    let (sid, cc, csrf) =
        insert_session_as(&state, "999", "owner", twitch_1337_web::auth::Role::Owner);
    let body = format!(
        "_csrf={}&name=dec2&kind=decision&provider=open_router&model=m&timeout=30&key=k",
        urlencoding::encode(&csrf)
    );
    let res = post_form(
        build_router(state.clone()),
        &sid,
        &cc,
        "/ai-profiles/dec/edit",
        body,
    )
    .await;
    let status = res.status();
    assert_eq!(status, StatusCode::SEE_OTHER, "{}", body_string(res).await);
    assert_eq!(state.settings.load().spoiler.profile, "dec2");
    assert_eq!(state.settings.load().feedback.profile, "dec2");
    assert_eq!(state.settings.load().ai.proactive.profile, "dec2");
}

async fn point_feedback_and_proactive_at(state: &twitch_1337_web::WebState, name: &str) {
    let mut o = SettingsOverrides::default();
    o.feedback.profile = Some(name.to_owned());
    o.ai.proactive.profile = Some(name.to_owned());
    state
        .settings_store
        .apply(
            o,
            Actor {
                user_id: "test".into(),
                user_login: "test".into(),
            },
        )
        .await
        .expect("point feedback and proactive");
}

#[tokio::test]
async fn test_connection_uses_unsaved_values_without_persisting_the_profile() {
    install_crypto();
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{ "message": { "content": "OK" } }]
        })))
        .expect(1)
        .mount(&upstream)
        .await;

    let (mut state, _td_p, _td_m, _td_s) = build_state_with_all_dirs(empty_helix()).await;
    use_listing_key(&mut state);
    Box::pin(seed_profiles(&state, vec![profile("a")], "a")).await;
    let (sid, cc, csrf) =
        insert_session_as(&state, "999", "owner", twitch_1337_web::auth::Role::Owner);
    let body = format!(
        "_csrf={}&name=draft&provider=open_ai_compatible&base_url={}&model=unsaved-model&timeout=30&key=k",
        urlencoding::encode(&csrf),
        urlencoding::encode(&upstream.uri()),
    );
    let res = post_form(
        build_router(state.clone()),
        &sid,
        &cc,
        "/ai-profiles/test",
        body,
    )
    .await;

    assert_eq!(res.status(), StatusCode::OK);
    let html = body_string(res).await;
    assert!(html.contains("value=\"unsaved-model\""), "{html}");
    assert_eq!(state.settings.load().ai.profiles.len(), 1);
    assert_eq!(state.settings.load().ai.profiles[0].name, "a");
}

/// Decision profiles have no chat endpoint; testing one there reported a
/// working profile as broken.
#[tokio::test]
async fn test_connection_asks_a_decision_profile_for_a_decision() {
    install_crypto();
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/decisions"))
        .and(body_partial_json(
            serde_json::json!({ "model": "draft-decision" }),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "answers": { "test": { "type": "choice", "choice": "yes" } }
        })))
        .expect(1)
        .mount(&upstream)
        .await;

    let (mut state, _td_p, _td_m, _td_s) = build_state_with_all_dirs(empty_helix()).await;
    use_listing_key(&mut state);
    let (sid, cc, csrf) =
        insert_session_as(&state, "999", "owner", twitch_1337_web::auth::Role::Owner);
    let body = format!(
        "_csrf={}&name=draft&kind=decision&provider=open_router&base_url={}&model=draft-decision&timeout=30&key=k",
        urlencoding::encode(&csrf),
        urlencoding::encode(&format!("{}/api/v1", upstream.uri())),
    );
    let res = post_form(build_router(state), &sid, &cc, "/ai-profiles/test", body).await;

    assert_eq!(res.status(), StatusCode::OK);
}

/// The wait is only in a header, so the answer alone does not show it.
#[tokio::test]
async fn test_connection_says_why_the_provider_refused() {
    install_crypto();
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("Retry-After", "42")
                .set_body_json(serde_json::json!({"error": {"code": 429, "metadata": {
                    "limit_source": "openrouter_new_account",
                }}})),
        )
        .mount(&upstream)
        .await;

    let (mut state, _td_p, _td_m, _td_s) = build_state_with_all_dirs(empty_helix()).await;
    use_listing_key(&mut state);
    let (sid, cc, csrf) =
        insert_session_as(&state, "999", "owner", twitch_1337_web::auth::Role::Owner);
    let body = format!(
        "_csrf={}&name=draft&kind=decision&provider=open_router&base_url={}&model=m&timeout=30&key=k",
        urlencoding::encode(&csrf),
        urlencoding::encode(&upstream.uri()),
    );
    let res = post_form(build_router(state), &sid, &cc, "/ai-profiles/test", body).await;

    let html = body_string(res).await;
    assert!(
        html.contains("limit_source=openrouter_new_account retry_after_secs=42"),
        "{html}"
    );
}

#[tokio::test]
async fn test_connection_sends_openrouter_credentials_and_advanced_options() {
    install_crypto();
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(request_header("authorization", "Bearer test-secret"))
        .and(body_partial_json(serde_json::json!({
            "model": "draft-openrouter",
            "messages": [{ "role": "user", "content": "Reply with OK." }],
            "reasoning": { "effort": "high" },
            "service_tier": "priority"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{ "message": { "content": "OK" } }]
        })))
        .expect(1)
        .mount(&upstream)
        .await;

    let (mut state, _td_p, _td_m, _td_s) = build_state_with_all_dirs(empty_helix()).await;
    state.llm = Arc::new(
        twitch_1337_core::llm_factory::LlmRegistry::new(None, state.settings.clone()).with_keys(
            HashMap::from([("k".to_owned(), SecretString::from("test-secret"))]),
        ),
    );
    Box::pin(seed_profiles(&state, vec![profile("a")], "a")).await;
    let (sid, cc, csrf) =
        insert_session_as(&state, "999", "owner", twitch_1337_web::auth::Role::Owner);
    let body = format!(
        "_csrf={}&name=draft&provider=open_router&base_url={}&model=draft-openrouter&timeout=30&key=k&reasoning_effort=high&service_tier=priority",
        urlencoding::encode(&csrf),
        urlencoding::encode(&upstream.uri()),
    );
    let res = post_form(
        build_router(state.clone()),
        &sid,
        &cc,
        "/ai-profiles/test",
        body,
    )
    .await;

    assert_eq!(res.status(), StatusCode::OK);
    let html = body_string(res).await;
    assert!(
        !html.contains("test-secret"),
        "API secret must not be rendered"
    );
    assert_eq!(state.settings.load().ai.profiles.len(), 1);
}

#[tokio::test]
async fn load_models_returns_openrouter_datalist_without_caching() {
    install_crypto();
    let upstream = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .and(request_header("authorization", "Bearer test-secret"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [
                {
                    "id": "vendor/vision",
                    "name": "Vision Model",
                    "context_length": 131072,
                    "architecture": {
                        "input_modalities": ["text", "image"],
                        "output_modalities": ["text"]
                    }
                },
                {
                    "id": "vendor/image-only",
                    "name": "Image Only",
                    "context_length": 8192,
                    "architecture": {
                        "input_modalities": ["text"],
                        "output_modalities": ["image"]
                    }
                }
            ]
        })))
        .expect(2)
        .mount(&upstream)
        .await;
    let (mut state, _td_p, _td_m, _td_s) = build_state_with_all_dirs(empty_helix()).await;
    use_listing_key(&mut state);
    Box::pin(seed_profiles(&state, vec![profile("a")], "a")).await;
    let (sid, cc, csrf) =
        insert_session_as(&state, "999", "owner", twitch_1337_web::auth::Role::Owner);
    let app = build_router(state.clone());
    let body = model_listing_form(&csrf, "open_router", &upstream.uri(), "k", 30);

    let res = post_models(app.clone(), &sid, &cc, body.clone()).await;
    assert_eq!(res.status(), StatusCode::OK);
    let html = body_string(res).await;
    assert!(
        html.contains("<datalist id=\"profile-new-model-options\">"),
        "{html}"
    );
    assert!(html.contains("value=\"vendor/vision\""), "{html}");
    assert!(!html.contains("vendor/image-only"), "{html}");
    assert!(!html.contains("test-secret"), "{html}");
    assert!(!html.contains("name=\"model\""), "{html}");

    let second = post_models(app, &sid, &cc, body).await;
    assert_eq!(second.status(), StatusCode::OK);
}

#[tokio::test]
async fn model_listing_errors_are_short_plain_text_and_do_not_replace_the_input() {
    install_crypto();
    let (mut state, _td_p, _td_m, _td_s) = build_state_with_all_dirs(empty_helix()).await;
    use_listing_key(&mut state);
    let (sid, cc, csrf) =
        insert_session_as(&state, "999", "owner", twitch_1337_web::auth::Role::Owner);
    let app = build_router(state.clone());

    let not_found = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(ResponseTemplate::new(404).set_body_string("UPSTREAM-404-BODY test-secret"))
        .expect(1)
        .mount(&not_found)
        .await;
    let res = post_models(
        app.clone(),
        &sid,
        &cc,
        model_listing_form(&csrf, "open_ai_compatible", &not_found.uri(), "k", 30),
    )
    .await;
    assert_safe_listing_error(res, &["test-secret", "UPSTREAM-404-BODY"]).await;

    let unauthorized = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(ResponseTemplate::new(401).set_body_string("UPSTREAM-401-BODY test-secret"))
        .expect(1)
        .mount(&unauthorized)
        .await;
    let res = post_models(
        app.clone(),
        &sid,
        &cc,
        model_listing_form(&csrf, "open_ai", &unauthorized.uri(), "k", 30),
    )
    .await;
    assert_safe_listing_error(res, &["test-secret", "UPSTREAM-401-BODY"]).await;

    let malformed = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string("UPSTREAM-MALFORMED-BODY test-secret"),
        )
        .expect(1)
        .mount(&malformed)
        .await;
    let res = post_models(
        app.clone(),
        &sid,
        &cc,
        model_listing_form(&csrf, "open_ai", &malformed.uri(), "k", 30),
    )
    .await;
    assert_safe_listing_error(res, &["test-secret", "UPSTREAM-MALFORMED-BODY"]).await;

    let res = post_models(
        app.clone(),
        &sid,
        &cc,
        model_listing_form(&csrf, "open_ai", "", "missing", 30),
    )
    .await;
    assert_safe_listing_error(res, &["test-secret"]).await;

    let res = post_models(
        app.clone(),
        &sid,
        &cc,
        model_listing_form(&csrf, "open_ai", "", "", 30),
    )
    .await;
    assert_safe_listing_error(res, &["test-secret"]).await;

    let slow = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(ResponseTemplate::new(200).set_delay(std::time::Duration::from_secs(2)))
        .expect(1)
        .mount(&slow)
        .await;
    let res = post_models(
        app,
        &sid,
        &cc,
        model_listing_form(&csrf, "open_ai", &slow.uri(), "k", 1),
    )
    .await;
    assert_safe_listing_error(res, &["test-secret"]).await;
}

#[tokio::test]
async fn profile_routes_are_csrf_checked() {
    install_crypto();
    let (state, _td_p, _td_m, _td_s) = build_state_with_all_dirs(empty_helix()).await;
    Box::pin(seed_profiles(&state, vec![profile("a"), profile("b")], "a")).await;
    let before = state.settings.load().ai.profiles.clone();
    let (sid, cc, _) =
        insert_session_as(&state, "123", "owner", twitch_1337_web::auth::Role::Owner);
    for uri in [
        "/ai-profiles/add",
        "/ai-profiles/test",
        "/ai-profiles/models",
        "/ai-profiles/b/edit",
        "/ai-profiles/b/delete",
    ] {
        let res = post_form(
            build_router(state.clone()),
            &sid,
            &cc,
            uri,
            model_listing_form("wrong-csrf", "open_router", "http://127.0.0.1:9", "k", 1),
        )
        .await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "{uri}");
    }
    assert_eq!(
        state.settings.load().ai.profiles,
        before,
        "bad CSRF must not change profiles"
    );
}

// ─── Inline field errors (#677) ──────────────────────────────────────────────

/// Opening tags (`<input …>`, `<select …>`, `<div …>`) that contain `needle`.
fn tags_containing<'a>(html: &'a str, needle: &str) -> Vec<&'a str> {
    html.match_indices(needle)
        .filter_map(|(at, _)| {
            let start = html[..at].rfind('<')?;
            let end = at + html[at..].find('>')?;
            Some(&html[start..=end])
        })
        .collect()
}

/// Exactly one control matching `needle` is marked invalid, and it points
/// `aria-describedby` at `error_id`.
fn assert_invalid_control(html: &str, needle: &str, error_id: &str) {
    let invalid: Vec<&str> = tags_containing(html, needle)
        .into_iter()
        .filter(|tag| tag.contains("aria-invalid=\"true\""))
        .collect();
    assert_eq!(
        invalid.len(),
        1,
        "expected one invalid {needle} control: {html}"
    );
    assert!(
        invalid[0].contains(&format!("aria-describedby=\"{error_id}\"")),
        "{needle} must be described by #{error_id}: {}",
        invalid[0]
    );
}

/// The inline error element with `id`, up to its closing tag.
fn error_element<'a>(html: &'a str, id: &str) -> &'a str {
    let needle = format!("id=\"{id}\"");
    let at = html
        .find(&needle)
        .unwrap_or_else(|| panic!("missing error element #{id}: {html}"));
    let end = at + html[at..].find("</p>").unwrap();
    let start = html[..at].rfind('<').unwrap();
    assert!(
        html[start..at].contains("class=\"field-error\""),
        "#{id} must be styled as a field error"
    );
    &html[at..end]
}

/// The top-of-page validation summary.
fn error_summary(html: &str) -> &str {
    let at = html
        .find("data-error-summary")
        .unwrap_or_else(|| panic!("missing error summary: {html}"));
    let end = at + html[at..].find("</div>").unwrap();
    &html[at..end]
}

fn assert_summary_has_no_storage_paths(summary: &str) {
    assert!(!summary.contains("row "), "no `row N` wording: {summary}");
    assert!(
        !summary.contains("ai.profiles"),
        "no raw storage paths: {summary}"
    );
    assert!(!summary.contains("form."), "no raw form paths: {summary}");
}

/// A rejected profile form shows its error beside the right control, keeps
/// what was typed and saves nothing.
#[tokio::test]
async fn rejected_field_is_flagged_beside_its_control() {
    struct Case {
        /// Stored profiles; the first one is active.
        seed: &'static [&'static str],
        uri: &'static str,
        body: &'static str,
        control: &'static str,
        error_id: &'static str,
        /// Typed value or form target that must survive the re-render.
        kept: &'static str,
        advanced_open: bool,
    }
    let cases = [
        // Store validation flags the appended row (`ai.profiles[1].name`);
        // that is the create form's row.
        Case {
            seed: &["a"],
            uri: "/ai-profiles/add",
            body: "name=a&provider=open_router&model=kept-model&timeout=30&key=k",
            control: "name=\"name\"",
            error_id: "profile-new-name-error",
            kept: "value=\"kept-model\"",
            advanced_open: false,
        },
        // Renaming onto an existing name is flagged on the *other* row (the
        // later duplicate); the fix still belongs in this form's Name input.
        Case {
            seed: &["a", "b"],
            uri: "/ai-profiles/a/edit",
            body: "name=b&provider=open_router&model=m&timeout=30&key=k",
            control: "name=\"name\"",
            error_id: "profile-edit-name-error",
            kept: "action=\"/ai-profiles/a/edit\"",
            advanced_open: true,
        },
        // `ProfileForm::to_profile` rejects a non-numeric timeout
        // (`form.timeout`) before the store runs.
        Case {
            seed: &["a"],
            uri: "/ai-profiles/add",
            body: "name=fresh&provider=open_router&model=m&timeout=soon&key=k",
            control: "name=\"timeout\"",
            error_id: "profile-new-timeout-error",
            kept: "value=\"soon\"",
            advanced_open: true,
        },
        // Every provider group ships a tier select; only the active one is
        // flagged.
        Case {
            seed: &["other", "a"],
            uri: "/ai-profiles/a/edit",
            body: "name=a&provider=open_router&model=m&timeout=30&key=k&service_tier=turbo",
            control: "name=\"service_tier\"",
            error_id: "profile-edit-service_tier-error",
            kept: "action=\"/ai-profiles/a/edit\"",
            advanced_open: true,
        },
        // The connection-test route re-renders through the same path; the
        // edit form keeps its original target.
        Case {
            seed: &["a"],
            uri: "/ai-profiles/test",
            body: "_edit_target=a&name=a&provider=open_ai&model=gpt-5&timeout=30",
            control: "name=\"key\"",
            error_id: "profile-edit-key-error",
            kept: "action=\"/ai-profiles/a/edit\"",
            advanced_open: true,
        },
    ];
    install_crypto();
    for case in cases {
        let label = format!("{} {}", case.uri, case.body);
        eprintln!("{label}");
        let (state, _td_p, _td_m, _td_s) = build_state_with_all_dirs(empty_helix()).await;
        let seed = case.seed.iter().map(|name| profile(name)).collect();
        Box::pin(seed_profiles(&state, seed, case.seed[0])).await;
        let before = state.settings.load().ai.profiles.clone();
        let (sid, cc, csrf) =
            insert_session_as(&state, "999", "owner", twitch_1337_web::auth::Role::Owner);
        let res = post_form(
            build_router(state.clone()),
            &sid,
            &cc,
            case.uri,
            format!("_csrf={}&{}", urlencoding::encode(&csrf), case.body),
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK, "{label}");
        let html = body_string(res).await;

        assert_invalid_control(&html, case.control, case.error_id);
        error_element(&html, case.error_id);
        assert!(html.contains(case.kept), "{label}: {html}");
        let details = tags_containing(&html, "class=\"profile-advanced\"");
        assert_eq!(details.len(), 1, "{label}: {html}");
        assert_eq!(
            details[0].contains("open"),
            case.advanced_open,
            "{label}: Advanced section open"
        );
        let summary = error_summary(&html);
        assert!(
            !summary.contains("<li>"),
            "{label}: inline errors are not repeated: {summary}"
        );
        assert_summary_has_no_storage_paths(summary);
        assert_eq!(state.settings.load().ai.profiles, before, "{label}");
    }
}

/// An error for a control the selected provider does not render (OpenAI has
/// no service tier) must still reach the user, via the summary.
#[tokio::test]
async fn error_for_a_hidden_control_falls_back_to_the_summary() {
    install_crypto();
    let (state, _td_p, _td_m, _td_s) = build_state_with_all_dirs(empty_helix()).await;
    Box::pin(seed_profiles(&state, vec![profile("a")], "a")).await;
    let (sid, cc, csrf) =
        insert_session_as(&state, "999", "owner", twitch_1337_web::auth::Role::Owner);
    let body = format!(
        "_csrf={}&name=a&provider=open_ai&model=gpt-5&timeout=30&key=k&service_tier=flex",
        urlencoding::encode(&csrf)
    );
    let res = post_form(
        build_router(state.clone()),
        &sid,
        &cc,
        "/ai-profiles/a/edit",
        body,
    )
    .await;
    assert_eq!(res.status(), StatusCode::OK);
    let html = body_string(res).await;

    let summary = error_summary(&html);
    assert!(summary.contains("Service tier"), "{summary}");
    assert_summary_has_no_storage_paths(summary);
    assert!(!html.contains("aria-invalid"), "{html}");
}

/// Keyless local servers use a dummy `[ai.keys]` entry: an OpenAI-compatible
/// profile without a key name must not save.
#[tokio::test]
async fn open_ai_compatible_profile_without_key_is_rejected() {
    install_crypto();
    let (state, _td_p, _td_m, _td_s) = build_state_with_all_dirs(empty_helix()).await;
    Box::pin(seed_profiles(&state, vec![profile("a")], "a")).await;
    let (sid, cc, csrf) =
        insert_session_as(&state, "999", "owner", twitch_1337_web::auth::Role::Owner);
    let body = format!(
        "_csrf={}&name=local&provider=open_ai_compatible&base_url=http%3A%2F%2F127.0.0.1%3A8080%2Fv1&model=m&timeout=30",
        urlencoding::encode(&csrf)
    );
    let res = post_form(
        build_router(state.clone()),
        &sid,
        &cc,
        "/ai-profiles/add",
        body,
    )
    .await;
    assert_eq!(res.status(), StatusCode::OK);
    let html = body_string(res).await;
    assert!(html.contains("must name an [ai.keys] entry"), "{html}");
    assert_eq!(state.settings.load().ai.profiles.len(), 1);
}
