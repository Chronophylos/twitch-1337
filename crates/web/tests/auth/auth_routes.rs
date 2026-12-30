//! End-to-end tests for the auth router and mod-gate middleware.
//!
//! Drives `build_router` with a fake helix client through `tower::ServiceExt::oneshot`.

use std::collections::HashMap;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use tower::ServiceExt as _;
use twitch_1337_web::build_router;
use twitch_1337_web::helix::HelixClient;

use super::helpers;
use helpers::{FakeHelix, build_state, install_crypto};

fn fake_helix() -> Arc<dyn HelixClient> {
    Arc::new(FakeHelix {
        users: HashMap::new(),
    })
}

async fn app() -> Router {
    install_crypto();
    build_router(build_state(fake_helix()).await)
}

#[tokio::test]
async fn root_redirects_to_pings_for_authed_request_only() {
    let app = app().await;

    // Without a session, `/` redirects to /login without a `next` param —
    // `/` itself is just a role-based redirect post-login, so deep-linking
    // back to it would only produce another redirect.
    let req = Request::builder().uri("/").body(Body::empty()).unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let location = res
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap();
    assert_eq!(
        location, "/login",
        "unauth root must redirect to bare /login (no useless next=%2F)"
    );
}

#[tokio::test]
async fn login_landing_threads_next_through_to_auth_start() {
    let app = app().await;

    let req = Request::builder()
        .uri("/login?next=%2Fmemory%2Fsoul")
        .body(Body::empty())
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = axum::body::to_bytes(res.into_body(), 64 * 1024)
        .await
        .unwrap();
    let html = std::str::from_utf8(&body).unwrap();
    assert!(
        html.contains("/auth/start?next=%2Fmemory%2Fsoul"),
        "landing button must forward `next` URL-encoded, got: {html}"
    );
}

#[tokio::test]
async fn auth_start_redirects_to_twitch() {
    let app = app().await;

    let req = Request::builder()
        .uri("/auth/start")
        .body(Body::empty())
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let location = res
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(
        location.starts_with("https://id.twitch.tv/oauth2/authorize"),
        "expected twitch authorize URL, got {location}"
    );
    let url = url::Url::parse(location).unwrap();
    let q: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
    assert_eq!(q["response_type"], "code");
    assert_eq!(q["scope"], "user:read:email user:read:moderated_channels");
    assert!(q["redirect_uri"].ends_with("/auth/callback"));
    let set_cookie = res
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|v| v.to_str().unwrap())
        .find(|c| c.starts_with("tw1337_oauth_state="))
        .expect("oauth state cookie");
    assert!(
        set_cookie.starts_with(&format!("tw1337_oauth_state={};", q["state"])),
        "state param must match the cookie; cookie={set_cookie}"
    );
}

/// Twitch comes back without a `code` when the login did not happen. Each case
/// gets a full page, only a valid state gets past the state check, and nothing
/// from the URL shows up in the page.
#[tokio::test]
async fn callback_without_a_code_renders_an_auth_page() {
    let app = app().await;
    let get = async |query: &str, cookie: Option<&str>| {
        let mut req = Request::builder().uri(format!("/auth/callback?{query}"));
        if let Some(value) = cookie {
            req = req.header(header::COOKIE, format!("tw1337_oauth_state={value}"));
        }
        let res = app
            .clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let state_cleared = res
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .any(|c| c.starts_with("tw1337_oauth_state=;") && c.contains("Max-Age=0"));
        let body = axum::body::to_bytes(res.into_body(), 64 * 1024)
            .await
            .unwrap();
        let html = String::from_utf8(body.to_vec()).unwrap();
        assert!(html.contains("href=\"/login\""), "{query}: no way to retry");
        assert!(!html.contains("REFLECTED"), "{query}: reflects the URL");
        (status, state_cleared, html)
    };

    let cancelled = get(
        "error=access_denied&error_description=REFLECTED&state=s",
        Some("s"),
    )
    .await;
    assert_eq!(cancelled.0, StatusCode::FORBIDDEN);
    assert!(cancelled.1, "the state must not be usable twice");
    let with_code = get("code=c&error=access_denied&state=s", Some("s")).await;
    assert_eq!(with_code, cancelled, "`error` wins over `code`");

    let unknown = get("error=REFLECTED&state=s", Some("s")).await;
    assert_eq!(unknown.0, StatusCode::BAD_GATEWAY);
    assert_eq!(get("state=s", Some("s")).await, unknown);

    let wrong_state = get("error=access_denied&state=REFLECTED", Some("s")).await;
    assert_eq!(wrong_state.0, StatusCode::FORBIDDEN);
    assert_eq!(wrong_state.2, unknown.2, "a bad state is a failed login");
    assert_eq!(get("error=access_denied", Some("s")).await, wrong_state);
    assert_eq!(get("error=access_denied&state=s", None).await, wrong_state);
}

#[tokio::test]
async fn operational_probes_are_public() {
    let app = app().await;

    for path in ["/healthz", "/readyz"] {
        let req = Request::builder().uri(path).body(Body::empty()).unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK, "{path}");
    }
}

#[tokio::test]
async fn assets_serve_embedded_files() {
    let app = app().await;

    let req = Request::builder()
        .uri("/assets/app.css")
        .body(Body::empty())
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers().get(header::CONTENT_TYPE).unwrap(), "text/css");
}
