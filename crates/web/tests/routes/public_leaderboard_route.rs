//! `GET /1337`: the public, standalone 1337 ranking linked from `!1337`.
//! Driven through the production `build_router`, without a session, so the
//! route is proven to sit in the public group.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use jiff::civil::date;
use tower::ServiceExt as _;
use twitch_1337_core::commands::leaderboard::PersonalBest;
use twitch_1337_core::{LeaderboardSeason, PersonalWorst};
use twitch_1337_web::{WebState, build_router};

use super::helpers::{admin_helix, build_state, cookie_header, insert_session, install_crypto};

fn get(uri: &str) -> Request<Body> {
    Request::builder().uri(uri).body(Body::empty()).unwrap()
}

async fn body(res: axum::response::Response) -> String {
    String::from_utf8(
        to_bytes(res.into_body(), 256 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap()
}

async fn state() -> WebState {
    install_crypto();
    build_state(admin_helix("42")).await
}

/// Twelve entries, more than `!1337` shows, with a tie (`dora`/`carl` at
/// 300 ms) that only the login tie-break orders. Inserted out of order.
async fn seed(state: &WebState) {
    let mut lb = state.leaderboard.write().await;
    for (login, ms) in [
        ("lena", 1200),
        ("dora", 300),
        ("anna", 100),
        ("kurt", 1100),
        ("carl", 300),
        ("bert", 200),
        ("emil", 500),
        ("fritz", 600),
        ("gerd", 700),
        ("hans", 800),
        ("ida", 900),
        ("jan", 1000),
    ] {
        lb.insert(
            format!("id-{login}"),
            PersonalBest {
                ms,
                date: date(2026, 3, 7),
                login: login.to_owned(),
            },
        );
    }
}

const ORDER: [&str; 12] = [
    "anna", "bert", "carl", "dora", "emil", "fritz", "gerd", "hans", "ida", "jan", "kurt", "lena",
];

/// Logins in the order their user cells appear in the page.
fn rendered_order(html: &str, label: &str) -> Vec<String> {
    let marker = format!("data-label=\"{label}\">");
    html.split(&marker)
        .skip(1)
        .map(|rest| rest.split('<').next().unwrap().trim().to_owned())
        .collect()
}

#[tokio::test]
async fn public_page_lists_the_full_ranking_without_a_session() {
    let state = state().await;
    seed(&state).await;

    let res = build_router(state).oneshot(get("/1337")).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let html = body(res).await;

    assert_eq!(rendered_order(&html, "Name"), ORDER);
    // Rank, time and German date per row.
    assert!(html.contains("data-label=\"#\">12<"), "{html}");
    assert!(html.contains("1200 ms"), "{html}");
    assert!(html.contains("07.03.2026"), "{html}");
}

#[tokio::test]
async fn public_page_shows_finished_seasons_below_the_current_one() {
    let state = state().await;
    seed(&state).await;
    for (number, winner) in [(1, "otto"), (2, "paul")] {
        let bests = [(winner, 0), ("rosa", 40)].map(|(login, ms)| {
            let date = date(2026, 2, 1);
            let login = login.to_owned();
            (format!("id-{login}"), PersonalBest { ms, date, login })
        });
        state
            .leaderboard_seasons
            .write()
            .await
            .push(LeaderboardSeason {
                number,
                ended: date(2026, 2, 14),
                leaderboard: bests.into(),
                hall_of_shame: Default::default(),
            });
    }

    let res = build_router(state).oneshot(get("/1337")).await.unwrap();
    let html = body(res).await;

    let mut expected = ORDER.to_vec();
    expected.extend(["paul", "rosa", "otto", "rosa"]);
    assert_eq!(rendered_order(&html, "Name"), expected);
    let heading = |number: u32| {
        html.find(&format!("Season {number} "))
            .unwrap_or_else(|| panic!("Season {number} missing: {html}"))
    };
    assert!(heading(3) < heading(2) && heading(2) < heading(1), "{html}");
    assert!(html.contains("14.02.2026"), "{html}");
}

#[tokio::test]
async fn dashboard_leaderboard_still_needs_login_and_ranks_the_same() {
    let state = state().await;
    seed(&state).await;
    let app = build_router(state.clone());

    let anonymous = app.clone().oneshot(get("/leaderboard")).await.unwrap();
    assert_ne!(anonymous.status(), StatusCode::OK);
    assert!(
        anonymous.status() == StatusCode::SEE_OTHER
            || anonymous.status() == StatusCode::UNAUTHORIZED,
        "got {}",
        anonymous.status()
    );

    let (sid, csrf, _bare) = insert_session(&state, "42", "admin");
    let req = Request::builder()
        .uri("/leaderboard")
        .header(header::COOKIE, cookie_header(&sid, &csrf))
        .body(Body::empty())
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let dashboard = rendered_order(&body(res).await, "User");

    let public = rendered_order(
        &body(app.oneshot(get("/1337")).await.unwrap()).await,
        "Name",
    );
    assert_eq!(dashboard, ORDER);
    assert_eq!(dashboard, public);
}

/// Each season names its own slowest time; one without any says nothing.
#[tokio::test]
async fn public_page_names_the_slowest_time_of_each_season() {
    let shame = |entries: &[(&str, u64)]| {
        let entry = |&(login, ms): &(&str, u64)| {
            let date = date(2026, 3, 7);
            let login = login.to_owned();
            (format!("id-{login}"), PersonalWorst { ms, date, login })
        };
        entries.iter().map(entry).collect()
    };
    let state = state().await;
    // zora and yves tie.
    *state.hall_of_shame.write().await =
        shame(&[("zora", 58_800), ("yves", 58_800), ("xeno", 55_000)]);
    for (number, hall_of_shame) in [(1, shame(&[])), (2, shame(&[("wanda", 59_950)]))] {
        state
            .leaderboard_seasons
            .write()
            .await
            .push(LeaderboardSeason {
                number,
                ended: date(2026, 2, 14),
                leaderboard: Default::default(),
                hall_of_shame,
            });
    }

    let res = build_router(state).oneshot(get("/1337")).await.unwrap();
    let html = body(res).await;

    let (current, finished) = html.split_once("Season 2 ").expect("season 2");
    let (second, first) = finished.split_once("Season 1 ").expect("season 1");
    assert!(current.contains("yves mit 1.2s übrig"), "{current}");
    assert!(
        !current.contains("zora") && !current.contains("xeno"),
        "{current}"
    );
    assert!(second.contains("wanda mit 50ms übrig"), "{second}");
    assert!(!first.contains("übrig"), "{first}");
}
