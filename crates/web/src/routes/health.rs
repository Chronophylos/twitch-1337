//! Public, uncached JSON probes (ADR-0023). `/healthz` identifies the running
//! build even during a Twitch outage. Only `/readyz` depends on IRC.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::http::{StatusCode, header};
use axum::routing::get;
use axum::{Json, Router};
use serde::Serialize;

pub const GIT_SHA_FULL: &str = env!("GIT_SHA_FULL");

pub const GIT_SHA: &str = match option_env!("GIT_SHA_SHORT") {
    Some(v) => v,
    None => "unknown",
};
pub const BUILD_NUM: &str = match option_env!("BUILD_NUM") {
    Some(v) => v,
    None => "dev",
};

#[derive(Serialize)]
struct Health {
    status: &'static str,
    build: &'static str,
    revision: &'static str,
}

#[derive(Serialize)]
struct Readiness {
    status: &'static str,
    irc_connected: bool,
}

pub fn router(irc_connected: Arc<AtomicBool>) -> Router {
    Router::new()
        .route(
            "/healthz",
            get(|| async {
                let health = Health {
                    status: "healthy",
                    build: BUILD_NUM,
                    revision: GIT_SHA_FULL,
                };
                ([(header::CACHE_CONTROL, "no-store")], Json(health))
            }),
        )
        .route(
            "/readyz",
            get(move || async move {
                let irc_connected = irc_connected.load(Ordering::Relaxed);
                let (code, status) = if irc_connected {
                    (StatusCode::OK, "ready")
                } else {
                    (StatusCode::SERVICE_UNAVAILABLE, "not_ready")
                };
                let readiness = Readiness {
                    status,
                    irc_connected,
                };
                (code, [(header::CACHE_CONTROL, "no-store")], Json(readiness))
            }),
        )
}
