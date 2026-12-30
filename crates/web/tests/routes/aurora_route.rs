//! `/aurora`: who may switch the mode, and what the page shows.

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use tempfile::TempDir;
use tower::ServiceExt as _;
use twitch_1337_core::ai::proactive::{Hidden, Mode, Moderation, Priced};
use twitch_1337_core::config::AiBootstrap;
use twitch_1337_core::llm_factory::LlmRegistry;
use twitch_1337_core::settings::{Actor, AiProfile, ProfileKind};
use twitch_1337_web::auth::Role;
use twitch_1337_web::{WebState, build_router, fixtures};

use super::helpers;
use helpers::{
    FakeHelix, build_state_with_all_dirs, cookie_header, insert_session_as, install_crypto,
    set_owner,
};

struct Fixture {
    state: WebState,
    _dirs: [TempDir; 3],
}

/// Decision profile `dec` is set, with key `k` if `keyed`.
async fn fixture(keyed: bool) -> Fixture {
    install_crypto();
    let helix = Arc::new(FakeHelix {
        users: HashMap::new(),
    });
    let (mut state, pings, memory, settings) = build_state_with_all_dirs(helix).await;
    set_owner(&state, Some("999"));
    let mut keys = HashMap::new();
    if keyed {
        keys.insert("k".to_owned(), "secret".to_owned().into());
    }
    let boot = AiBootstrap {
        api_key: None,
        keys: keys.into_iter().collect(),
    };
    state.llm = Arc::new(LlmRegistry::new(Some(&boot), state.settings.clone()));
    let dec = AiProfile {
        name: "dec".into(),
        key: Some("k".into()),
        model: "decider".into(),
        kind: ProfileKind::Decision,
        ..Default::default()
    };
    save(&state, move |o| {
        let chat = AiProfile {
            key: Some("k".into()),
            model: "chat".into(),
            ..Default::default()
        };
        o.ai.profiles = Some(vec![chat, dec]);
        o.ai.proactive.profile = Some("dec".into());
    })
    .await;
    Fixture {
        state,
        _dirs: [pings, memory, settings],
    }
}

async fn save(
    state: &WebState,
    edit: impl FnOnce(&mut twitch_1337_core::settings::SettingsOverrides) + Send + 'static,
) {
    let actor = Actor {
        user_id: "test".into(),
        user_login: "test".into(),
    };
    state
        .settings_store
        .apply_with(
            move |o| {
                edit(o);
                Ok(())
            },
            actor,
        )
        .await
        .unwrap();
}

impl Fixture {
    fn mode(&self) -> Mode {
        self.state.settings.load().ai.proactive.mode
    }

    /// `body` posts to `/aurora/mode` with a valid token unless it has one.
    async fn request(&self, role: Role, uri: &str, body: Option<&str>) -> (StatusCode, String) {
        let user = if matches!(role, Role::Owner) {
            "999"
        } else {
            "42"
        };
        let (sid, cookie, csrf) = insert_session_as(&self.state, user, "someone", role);
        let mut req = Request::builder()
            .uri(uri)
            .header(header::COOKIE, cookie_header(&sid, &cookie))
            .header("HX-Request", "true");
        let mut form = String::new();
        if let Some(body) = body {
            req = req
                .method("POST")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
            form = body.to_owned();
            if !body.contains("_csrf") {
                form += &format!("&_csrf={}", urlencoding::encode(&csrf));
            }
        }
        let res = build_router(self.state.clone())
            .oneshot(req.body(Body::from(form)).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let bytes = to_bytes(res.into_body(), 1024 * 1024).await.unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    async fn post(&self, role: Role, body: &str) -> StatusCode {
        self.request(role, "/aurora/mode", Some(body)).await.0
    }
}

#[tokio::test]
async fn mods_switch_the_mode_and_active_needs_a_second_yes() {
    let f = fixture(true).await;
    for refused in ["mode=", "mode=observe&_csrf=wrong"] {
        let status = f.post(Role::Mod, refused).await;
        assert!(status.is_client_error(), "{refused}: {status}");
        assert_eq!(f.mode(), Mode::Disabled, "{refused}");
    }
    assert!(!f.post(Role::Viewer, "mode=observe").await.is_success());
    assert_eq!(f.mode(), Mode::Disabled);

    assert_eq!(
        f.post(Role::Mod, "mode=observe").await,
        StatusCode::SEE_OTHER
    );
    assert_eq!(f.mode(), Mode::Observe);

    for unconfirmed in ["mode=active", "mode=active&confirm=no"] {
        let (status, html) = f
            .request(Role::Mod, "/aurora/mode", Some(unconfirmed))
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(f.mode(), Mode::Observe, "{unconfirmed}");
        for text in [
            "Aurora writes in chat on her own",
            "at most 10 unasked messages a day",
            // 15 an hour, and the test provider has no price yet.
            "15 turns an hour and 360 a day",
            "the cost is unknown",
            "Keep Observe",
        ] {
            assert!(html.contains(text), "{text}: {html}");
        }
    }
    let confirmed = "mode=active&confirm=yes";
    assert!(!f.post(Role::Viewer, confirmed).await.is_success());
    assert_eq!(f.mode(), Mode::Observe);
    assert_eq!(f.post(Role::Mod, confirmed).await, StatusCode::SEE_OTHER);
    assert_eq!(f.mode(), Mode::Active);
    // Saving it again changes nothing, so there is nothing to confirm.
    assert_eq!(
        f.post(Role::Mod, "mode=active").await,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        f.post(Role::Mod, "mode=disabled").await,
        StatusCode::SEE_OTHER
    );
    assert_eq!(f.mode(), Mode::Disabled);

    let keyless = fixture(false).await;
    for mode in ["mode=observe", "mode=active&confirm=yes"] {
        let status = keyless.post(Role::Mod, mode).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{mode}");
        assert_eq!(keyless.mode(), Mode::Disabled);
    }
    let mut profiles = f.state.settings.load().ai.profiles.clone();
    profiles[0].key = None;
    save(&f.state, |o| o.ai.profiles = Some(profiles)).await;
    let status = f.post(Role::Mod, "mode=active&confirm=yes").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(f.mode(), Mode::Disabled);
}

/// Real numbers while she writes, and the price of her own model only.
#[tokio::test]
async fn active_shows_real_limits_and_what_her_turns_cost() {
    let f = fixture(true).await;
    fixtures::seed_proactive(&f.state);
    let html = async || f.request(Role::Mod, "/aurora", None).await.1;
    assert!(html().await.contains("Simulated messages left"));
    save(&f.state, |o| o.ai.proactive.mode = Some(Mode::Active)).await;
    assert!(!html().await.contains("Simulated"));

    let priced = |f: &Fixture| Priced::from(&f.state.settings.load().ai.profiles[0]);
    let model = priced(&f);
    f.state.proactive.count_turn(model.clone(), Some(0.01));
    f.state.proactive.count_turn(model, None);
    // 15 turns an hour for 24 hours at one cent.
    assert!(html().await.contains("$3.60 a day"));
    let other = AiProfile {
        model: "teurer".into(),
        ..AiProfile::default()
    };
    f.state
        .proactive
        .count_turn(Priced::from(&other), Some(1.0));
    assert!(html().await.contains("the cost is unknown"));
}

#[tokio::test]
async fn page_warns_and_drops_removed_text() {
    let f = fixture(true).await;
    fixtures::seed_proactive(&f.state);
    let (_, html) = f.request(Role::Mod, "/aurora", None).await;
    assert!(html.contains("send ordinary chat to the model provider"));
    // 60 requests an hour for 24 hours at 0.0002 dollars.
    assert!(html.contains("$0.29 a day"), "{html}");
    assert!(html.contains("Kichererbsen") && !html.contains("<b>rum"));

    let mut hidden = Hidden::new("2020-01-01T00:00:00Z".parse().unwrap());
    let now = jiff::Timestamp::now();
    hidden.record(
        Moderation::UserRemoved {
            user_id: String::new(),
            login: "anna".into(),
        },
        now,
    );
    f.state.proactive.remove_hidden(&hidden);
    let (_, partial) = f.request(Role::Mod, "/aurora?partial=live", None).await;
    assert!(!partial.contains("Kichererbsen") && !partial.contains("<html"));
    assert!(partial.contains("Hamburg"));
}
