//! `/pings?filter=…&sort=…` list filtering and ordering.
//!
//! Fixture (session user id `9001`, login `Admin`; both creator and members
//! match by user id, `admin` / `ADMIN` being the session user):
//!
//! | ping  | created_by | members                    | fired            |
//! |-------|------------|----------------------------|------------------|
//! | alpha | admin      | bob                        | once (older)     |
//! | beta  | carol      | admin, bob, dave           | twice (newest)   |
//! | delta | ADMIN      | admin + 5 others (6 total) | never            |
//! | gamma | carol      | —                          | never            |

use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use tower::ServiceExt as _;
use twitch_1337_core::ping::TriggerDecision;
use twitch_1337_web::WebState;
use twitch_1337_web::auth::Role;
use twitch_1337_web::build_router;

use super::helpers::{
    FakeHelix, build_state_with_ping_dir, cookie_header, insert_session_as, install_crypto,
};

const USER_ID: &str = "9001";

async fn create(state: &WebState, name: &str, created_by: &str, members: &[&str]) {
    let creator_id = if created_by.eq_ignore_ascii_case("admin") {
        USER_ID.to_owned()
    } else {
        created_by.bytes().map(|b| b.to_string()).collect()
    };
    state
        .ping_actor
        .create_ping(
            name.into(),
            "{mentions}".into(),
            creator_id,
            created_by.into(),
        )
        .await
        .unwrap();
    for m in members {
        // `admin` is the session user; the others get distinct digit ids.
        let id = match *m {
            "admin" => USER_ID.to_owned(),
            other => other.bytes().map(|b| b.to_string()).collect(),
        };
        state
            .ping_actor
            .add_member(name.into(), id, (*m).into())
            .await
            .unwrap();
    }
}

async fn fire(state: &WebState, name: &str) {
    let decision = state
        .ping_actor
        .try_record_trigger(name.into(), None, "someone".into(), Duration::ZERO, true)
        .await;
    assert!(
        matches!(decision, TriggerDecision::Fire(_)),
        "fixture ping {name} must fire"
    );
}

async fn seeded() -> (WebState, tempfile::TempDir) {
    install_crypto();
    let helix = Arc::new(FakeHelix {
        users: Default::default(),
    });
    let (state, td) = build_state_with_ping_dir(helix).await;
    create(&state, "alpha", "admin", &["bob"]).await;
    create(&state, "beta", "carol", &["admin", "bob", "dave"]).await;
    create(
        &state,
        "delta",
        "ADMIN",
        &["admin", "u1", "u2", "u3", "u4", "u5"],
    )
    .await;
    create(&state, "gamma", "carol", &[]).await;
    fire(&state, "alpha").await;
    fire(&state, "beta").await;
    fire(&state, "beta").await;
    (state, td)
}

async fn get_as(state: WebState, login: &str, uri: &str) -> String {
    let (sid, csrf, _) = insert_session_as(&state, USER_ID, login, Role::Mod);
    let req = Request::builder()
        .uri(uri)
        .header(header::COOKIE, cookie_header(&sid, &csrf))
        .body(Body::empty())
        .unwrap();
    let res = build_router(state).oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK, "GET {uri}");
    let bytes = to_bytes(res.into_body(), 1024 * 1024).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

/// Ping names in table order.
fn row_names(html: &str) -> Vec<&str> {
    html.split(r#"class="ping-name" href="/pings/"#)
        .skip(1)
        .map(|s| &s[..s.find('"').unwrap()])
        .collect()
}

/// The `<a …>…</a>` chip in the filter bar whose href is exactly `href`.
/// Searches only the filter `<nav>` so the sidebar's `/pings` link can't
/// match; askama escapes `&` as `&#38;`.
fn chip<'a>(html: &'a str, href: &str) -> &'a str {
    let nav_start = html.find(r#"<nav class="filters""#).unwrap();
    let nav = &html[nav_start..];
    let nav = &nav[..nav.find("</nav>").unwrap()];
    let needle = format!(r#"href="{}""#, href.replace('&', "&#38;"));
    let at = nav
        .find(&needle)
        .unwrap_or_else(|| panic!("no chip {needle}; got {nav}"));
    let start = nav[..at].rfind("<a ").unwrap();
    let end = at + nav[at..].find("</a>").unwrap();
    &nav[start..end]
}

fn is_active(chip: &str) -> bool {
    chip.contains("chip active")
}

/// Each count shows once: the ping total sits in the heading, so the All
/// chip has no badge and the other chips count their matches.
fn assert_filter_chips(html: &str, active_href: &str) {
    assert!(
        html.contains(r#"<span class="count" id="pings-total">(4)</span>"#),
        "heading carries the ping total"
    );
    let all = chip(html, "/pings");
    assert!(
        !all.contains("chip-n"),
        "All chip has no count badge: {all}"
    );
    assert_eq!(
        is_active(all),
        active_href == "/pings",
        "active state of All"
    );
    for (href, count) in [
        ("/pings?filter=mine", 2),
        ("/pings?filter=joined", 2),
        ("/pings?filter=fired", 2),
    ] {
        let c = chip(html, href);
        let key = href.strip_prefix("/pings?filter=").unwrap();
        assert!(
            c.contains(&format!(
                r#"<span class="chip-n" id="ping-chip-n-{key}">{count}</span>"#
            )),
            "chip {href} must count {count}; got {c}"
        );
        assert_eq!(is_active(c), href == active_href, "active state of {href}");
    }
}

#[tokio::test]
async fn filters_and_sorts_order_rows() {
    let (state, _td) = seeded().await;
    for (uri, rows) in [
        ("/pings", &["alpha", "beta", "delta", "gamma"][..]),
        (
            "/pings?filter=public&sort=bogus",
            &["alpha", "beta", "delta", "gamma"],
        ),
        ("/pings?filter=mine", &["alpha", "delta"]),
        ("/pings?filter=joined", &["beta", "delta"]),
        ("/pings?filter=fired", &["beta", "alpha"]),
        ("/pings?filter=fired&sort=bogus", &["beta", "alpha"]),
        ("/pings?filter=fired&sort=name", &["alpha", "beta"]),
        ("/pings?sort=fired", &["beta", "alpha", "delta", "gamma"]),
        ("/pings?sort=members", &["delta", "beta", "alpha", "gamma"]),
        ("/pings?filter=mine&sort=members", &["delta", "alpha"]),
    ] {
        let html = get_as(state.clone(), "Admin", uri).await;
        assert_eq!(row_names(&html), rows, "{uri}");
    }
}

#[tokio::test]
async fn chips_count_matches_and_mark_the_active_one() {
    let (state, _td) = seeded().await;
    for (uri, active_filter) in [
        ("/pings", "/pings"),
        ("/pings?filter=public&sort=bogus", "/pings"),
        ("/pings?filter=mine", "/pings?filter=mine"),
        ("/pings?filter=joined", "/pings?filter=joined"),
        ("/pings?filter=fired", "/pings?filter=fired"),
    ] {
        let html = get_as(state.clone(), "Admin", uri).await;
        assert_filter_chips(&html, active_filter);
    }
    for (uri, active_sort) in [
        ("/pings", "/pings?sort=name"),
        ("/pings?filter=fired", "/pings?filter=fired&sort=fired"),
        (
            "/pings?filter=fired&sort=name",
            "/pings?filter=fired&sort=name",
        ),
        ("/pings?sort=fired", "/pings?sort=fired"),
        ("/pings?sort=members", "/pings?sort=members"),
    ] {
        let html = get_as(state.clone(), "Admin", uri).await;
        assert!(is_active(chip(&html, active_sort)), "{uri}: {active_sort}");
    }
}

#[tokio::test]
async fn chips_keep_the_other_param() {
    let (state, _td) = seeded().await;
    let html = get_as(state, "Admin", "/pings?filter=mine&sort=members").await;
    // Filter chips carry the explicit sort; sort chips carry the filter.
    assert!(!is_active(chip(&html, "/pings?sort=members")));
    assert!(is_active(chip(&html, "/pings?filter=mine&sort=members")));
    chip(&html, "/pings?filter=joined&sort=members");
    chip(&html, "/pings?filter=mine&sort=name");
    chip(&html, "/pings?filter=mine&sort=fired");
}
