use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use tower::ServiceExt as _;
use twitch_1337_web::routes::health::router;

async fn probe(app: &Router, path: &str, expected: StatusCode) -> Value {
    let req = Request::builder().uri(path).body(Body::empty()).unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), expected, "{path}");
    assert_eq!(res.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(res.headers()[header::CONTENT_TYPE], "application/json");
    let body = to_bytes(res.into_body(), 1024).await.unwrap();
    serde_json::from_slice(&body).unwrap()
}

#[tokio::test]
async fn only_readiness_tracks_irc_connectivity() {
    let flag = Arc::new(AtomicBool::new(false));
    let app = router(flag.clone());
    for (connected, code, status) in [
        (false, StatusCode::SERVICE_UNAVAILABLE, "not_ready"),
        (true, StatusCode::OK, "ready"),
    ] {
        flag.store(connected, Ordering::Relaxed);
        assert_eq!(
            probe(&app, "/healthz", StatusCode::OK).await,
            json!({
                "status": "healthy",
                "build": env!("BUILD_NUM"),
                "revision": env!("GIT_SHA_FULL"),
            })
        );
        assert_eq!(
            probe(&app, "/readyz", code).await,
            json!({"status": status, "irc_connected": connected})
        );
    }
}
