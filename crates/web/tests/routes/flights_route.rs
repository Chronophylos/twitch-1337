//! Integration tests for `/flights` read-only route.
//!
//! The route is not yet mounted in `build_router` (Task 14 handles that),
//! so we assemble a minimal `Router<WebState>` locally that merges
//! `routes::flights::router()` behind a `require_mod` layer. This keeps
//! the test self-contained and independent of Task 14.

use super::helpers;

use std::collections::HashMap;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use helpers::{
    FakeHelix, build_state_with_dirs, cookie_header, insert_session, insert_session_as,
    install_crypto,
};
use tokio::sync::mpsc;
use tower::ServiceExt as _;
use twitch_1337_core::aviation::tracker::{TrackedFlightView, TrackerCommand};
use twitch_1337_core::aviation::volanta::VolantaHub;
use twitch_1337_core::aviation::volanta::client::LiveFlight;
use twitch_1337_core::aviation::volanta::state::{Track, VolantaState};
use twitch_1337_web::auth::{Role, require_mod};
use twitch_1337_web::routes::flights;
use twitch_1337_web::{WebState, build_router};

fn mod_helix() -> Arc<FakeHelix> {
    Arc::new(FakeHelix {
        users: Default::default(),
    })
}

fn app(state: twitch_1337_web::WebState) -> Router {
    Router::new()
        .merge(flights::viewer_router())
        .merge(flights::mod_router())
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_mod,
        ))
        .with_state(state)
        .layer(tower_cookies::CookieManagerLayer::new())
}

async fn body_string(res: axum::http::Response<Body>) -> String {
    let bytes = to_bytes(res.into_body(), 128 * 1024).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

/// Neither a missing reply nor a full tracker queue may park the handler: one
/// deadline covers the enqueue and the reply, then the busy placeholder renders.
#[tokio::test]
async fn flights_shows_busy_placeholder_when_tracker_does_not_answer() {
    install_crypto();
    for (label, queue_full) in [("no reply", false), ("full queue", true)] {
        let (mut state, _td_pings, _td_mem) = build_state_with_dirs(mod_helix()).await;
        let (tx, _rx) = mpsc::channel::<TrackerCommand>(1);
        let (filler, _filler_rx) = tokio::sync::oneshot::channel();
        if queue_full {
            tx.try_send(TrackerCommand::Snapshot { reply: filler })
                .expect("fill the only queue slot");
        }
        state.tracker_tx = Some(Arc::new(tx));

        let (sid, csrf, _bare) = insert_session(&state, "42", "admin");
        let req = Request::builder()
            .uri("/flights")
            .method(Method::GET)
            .header(header::COOKIE, cookie_header(&sid, &csrf))
            .body(Body::empty())
            .unwrap();
        let res = tokio::time::timeout(std::time::Duration::from_secs(2), app(state).oneshot(req))
            .await
            .unwrap_or_else(|_| panic!("{label}: handler must not park"))
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "{label}");
        let html = body_string(res).await;
        assert!(
            html.contains("busy"),
            "{label}: expected busy placeholder; got {html}"
        );
        assert!(
            !html.contains("No flights tracked right now"),
            "{label}: must not masquerade as empty list; got {html}"
        );
    }
}

/// Answers every Snapshot with one flight seen `seen_secs` ago.
fn spawn_tracker(state: &mut twitch_1337_web::WebState, seen_secs: u64) {
    let (tx, mut rx) = mpsc::channel::<TrackerCommand>(8);
    state.tracker_tx = Some(Arc::new(tx));
    tokio::spawn(async move {
        while let Some(cmd) = rx.recv().await {
            if let TrackerCommand::Snapshot { reply } = cmd {
                reply
                    .send(vec![TrackedFlightView {
                        identifier: "DLH123".into(),
                        callsign: Some("DLH123".into()),
                        owner_login: "alice".into(),
                        phase: "Cruise".into(),
                        altitude_ft: Some(34000),
                        ground_speed_kts: Some(450.0),
                        last_seen_secs_ago: Some(seen_secs),
                        ..Default::default()
                    }])
                    .ok();
            }
        }
    });
}

fn rows_request(sid: &str, csrf: &str, htmx: bool) -> Request<Body> {
    let mut req = Request::builder()
        .uri("/flights?partial=rows")
        .header(header::COOKIE, cookie_header(sid, csrf));
    if htmx {
        req = req.header("HX-Request", "true");
    }
    req.body(Body::empty()).unwrap()
}

/// The 15s poll gets only the tables plus the out-of-band count.
#[tokio::test]
async fn flights_partial_rows_via_htmx_returns_fragment() {
    install_crypto();
    let (mut state, _td_pings, _td_mem) = build_state_with_dirs(mod_helix()).await;
    spawn_tracker(&mut state, 7);
    let (sid, csrf, _bare) = insert_session(&state, "42", "admin");
    let res = app(state)
        .oneshot(rows_request(&sid, &csrf, true))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers().get(header::VARY).unwrap(), "HX-Request");
    let html = body_string(res).await;
    assert!(!html.contains("<html"), "fragment only; got {html}");
    assert!(html.contains("DLH123"), "got {html}");
    assert!(html.contains(">7s<"), "fresh seen age; got {html}");
    assert!(
        html.contains(r#"<span class="count" id="flights-count" hx-swap-oob="true">(1)</span>"#),
        "heading count out of band; got {html}"
    );
}

/// Without `HX-Request` the poll URL serves the full page, which carries
/// the poller itself.
#[tokio::test]
async fn flights_partial_rows_without_htmx_returns_full_page() {
    install_crypto();
    let (mut state, _td_pings, _td_mem) = build_state_with_dirs(mod_helix()).await;
    spawn_tracker(&mut state, 7);
    let (sid, csrf, _bare) = insert_session(&state, "42", "admin");
    let res = app(state)
        .oneshot(rows_request(&sid, &csrf, false))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers().get(header::VARY).unwrap(), "HX-Request");
    let html = body_string(res).await;
    assert!(html.contains("<html"), "full page; got {html}");
    assert!(html.contains("DLH123"), "got {html}");
    assert!(
        html.contains(r#"hx-get="/flights?partial=rows""#),
        "page polls its rows; got {html}"
    );
    assert!(!html.contains("hx-swap-oob"), "the page itself is not oob");
}

/// Without a tracker (aviation disabled) the page still renders, and since
/// that state can't recover without a restart, nothing polls.
#[tokio::test]
async fn flights_without_tracker_renders_without_polling() {
    install_crypto();
    let (state, _td_pings, _td_mem) = build_state_with_dirs(mod_helix()).await;
    let (sid, csrf, _bare) = insert_session(&state, "42", "admin");
    let req = Request::builder()
        .uri("/flights")
        .header(header::COOKIE, cookie_header(&sid, &csrf))
        .body(Body::empty())
        .unwrap();
    let res = app(state).oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let html = body_string(res).await;
    assert!(!html.contains("hx-get=\"/flights"), "got {html}");
}

/// Who presses the button: `(role, user id, login)`.
type Actor = (Role, &'static str, &'static str);
const ALICE: Actor = (Role::Viewer, "1", "alice");
const BOB: Actor = (Role::Viewer, "2", "bob");
/// Took over the login `bob` after a rename.
const OTHER_BOB: Actor = (Role::Viewer, "3", "bob");
const MOD: Actor = (Role::Mod, "4", "carol");

/// Volanta on, without a cooldown. Anna is flying and tracked by Bob, Emil is
/// not flying, Nobody has no user id, and Gone left the watchlist while Bob
/// tracked them.
async fn volanta_state() -> (WebState, [tempfile::TempDir; 3]) {
    install_crypto();
    let (mut state, pings, memory) = build_state_with_dirs(mod_helix()).await;
    let mut settings = (*state.settings.load()).clone();
    settings.volanta.enabled = true;
    settings.volanta.pilots = ["Anna", "Emil", "Nobody"].map(str::to_owned).into();
    settings.cooldowns.vol = 0;
    state.settings.store(Arc::new(settings));

    let now = state.clock.now();
    let track = |pilot: &str| Track {
        pilot: pilot.into(),
        requested_by: "bob".into(),
        requested_by_id: Some("2".into()),
        tracked_at: now,
        flight: None,
    };
    let volanta = VolantaState {
        ids: ["anna", "emil", "gone"]
            .map(|n| (n.to_owned(), format!("id-{n}")))
            .into(),
        tracks: ["anna", "gone"]
            .map(|n| (format!("id-{n}"), track(n)))
            .into(),
        unsaved: false,
    };
    let anna = LiveFlight {
        id: "f1".into(),
        flight_number: Some("VY1179".into()),
        ..LiveFlight::default()
    };
    let live = HashMap::from([("id-anna".to_owned(), anna)]);
    let dir = tempfile::tempdir().unwrap();
    state.volanta = Arc::new(VolantaHub::for_tests(dir.path(), volanta, Some(live), now));
    (state, [pings, memory, dir])
}

/// The login that tracks `pilot`.
async fn tracked_by(state: &WebState, pilot: &str) -> Option<String> {
    let views = state
        .volanta
        .pilots(&[pilot.to_owned()], state.clock.now())
        .await;
    views[0].track.as_ref().map(|t| t.requested_by.clone())
}

/// Posts the wanted state; `csrf` replaces the valid token.
async fn press(
    state: &WebState,
    (role, id, login): Actor,
    pilot: &str,
    track: bool,
    htmx: bool,
    csrf: Option<&str>,
) -> axum::http::Response<Body> {
    let (sid, cookie, token) = insert_session_as(state, id, login, role);
    let mut req = Request::post("/flights/volanta")
        .header(header::COOKIE, cookie_header(&sid, &cookie))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    if htmx {
        req = req.header("HX-Request", "true");
    }
    let body = format!(
        "_csrf={}&pilot={pilot}&track={track}",
        csrf.unwrap_or(&token)
    );
    build_router(state.clone())
        .oneshot(req.body(Body::from(body)).unwrap())
        .await
        .unwrap()
}

async fn page(state: &WebState, (role, id, login): Actor) -> String {
    let (sid, csrf, _) = insert_session_as(state, id, login, role);
    let req = Request::get("/flights")
        .header(header::COOKIE, cookie_header(&sid, &csrf))
        .body(Body::empty())
        .unwrap();
    body_string(build_router(state.clone()).oneshot(req).await.unwrap()).await
}

/// The rights of `!vol track` and `!vol untrack`, and a wanted state that a
/// second press does not undo. The steps share one state.
#[tokio::test]
async fn volanta_button_follows_chat_rights_and_sets_the_wanted_state() {
    let (state, _dirs) = volanta_state().await;
    for (step, actor, pilot, track, status, by) in [
        ("someone else's", ALICE, "Anna", false, 403, Some("bob")),
        (
            "same login, other user",
            OTHER_BOB,
            "Anna",
            false,
            403,
            Some("bob"),
        ),
        ("already tracked", ALICE, "Anna", true, 200, Some("bob")),
        ("their own", BOB, "Anna", false, 200, None),
        ("their own again", BOB, "Anna", false, 200, None),
        ("a viewer tracks", ALICE, "emil", true, 200, Some("alice")),
        ("the same again", ALICE, "Emil", true, 200, Some("alice")),
        ("and someone else", BOB, "Emil", true, 200, Some("alice")),
        ("a mod stops", MOD, "Emil", false, 200, None),
        ("no user id", MOD, "Nobody", true, 409, None),
        ("off the watchlist", BOB, "Gone", false, 404, Some("bob")),
        ("unknown pilot", MOD, "Stranger", true, 404, None),
    ] {
        let res = press(&state, actor, pilot, track, true, None).await;
        assert_eq!(res.status(), status, "{step}");
        assert_eq!(tracked_by(&state, pilot).await.as_deref(), by, "{step}");
    }
}

#[tokio::test]
async fn volanta_button_needs_a_session_a_token_and_volanta() {
    let (state, _dirs) = volanta_state().await;

    let res = press(&state, MOD, "Emil", true, true, Some("forged")).await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    let res = build_router(state.clone())
        .oneshot(
            Request::post("/flights/volanta")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from("_csrf=x&pilot=Emil&track=true"))
                .unwrap(),
        )
        .await
        .unwrap();
    let location = res.headers()[header::LOCATION].to_str().unwrap();
    assert!(location.starts_with("/login"), "logged out: {location}");
    assert_eq!(tracked_by(&state, "Emil").await, None);

    // Without JavaScript the form goes back to the page.
    let res = press(&state, ALICE, "Emil", true, false, None).await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(res.headers()[header::LOCATION], "/flights");
    assert_eq!(tracked_by(&state, "Emil").await.as_deref(), Some("alice"));

    // As in chat, nobody gets past `!suspend vol`.
    let minute = std::time::Duration::from_secs(60);
    state.suspension.suspend("vol", minute).await;
    for (pilot, track, by) in [("Emil", false, Some("alice")), ("Anna", true, Some("bob"))] {
        let res = press(&state, MOD, pilot, track, true, None).await;
        assert_eq!(res.status(), StatusCode::CONFLICT, "{pilot}");
        assert_eq!(tracked_by(&state, pilot).await.as_deref(), by);
    }
    assert!(!page(&state, MOD).await.contains("id=\"volanta-"));
    state.suspension.unsuspend("vol").await;

    let mut settings = (*state.settings.load()).clone();
    settings.cooldowns.vol = 60;
    state.settings.store(Arc::new(settings.clone()));
    let res = press(&state, ALICE, "Emil", false, true, None).await;
    assert_eq!(res.status(), StatusCode::TOO_MANY_REQUESTS);
    let res = press(&state, MOD, "Anna", false, true, None).await;
    assert_eq!(res.status(), StatusCode::OK, "the cooldown is per user");

    settings.cooldowns.vol = 0;
    settings.volanta.enabled = false;
    state.settings.store(Arc::new(settings));
    let res = press(&state, MOD, "Emil", false, true, None).await;
    assert_eq!(res.status(), StatusCode::CONFLICT);
    assert_eq!(tracked_by(&state, "Emil").await.as_deref(), Some("alice"));
}

/// Each user only gets the buttons the server would accept, and the page is
/// polled for Volanta alone too.
#[tokio::test]
async fn volanta_table_offers_only_what_the_user_may_do() {
    let (state, _dirs) = volanta_state().await;
    let button = |pilot: &str| format!("id=\"volanta-{pilot}\"");
    for (actor, stops_anna) in [(ALICE, false), (OTHER_BOB, false), (BOB, true), (MOD, true)] {
        let (_, id, login) = actor;
        let html = page(&state, actor).await;
        assert!(html.contains("VY1179"), "{html}");
        assert_eq!(html.contains(&button("Anna")), stops_anna, "{id} {login}");
        assert!(html.contains(&button("Emil")), "{id} {login}");
        assert!(!html.contains(&button("Nobody")), "{id} {login}");
        assert!(html.contains("hx-get=\"/flights"), "{html}");
    }
}

/// `/settings` posts every value, so made-up pilots in the settings would end
/// up in the shared dev-data with the next save.
#[tokio::test]
async fn volanta_fixtures_leave_the_settings_alone() {
    let (mut state, dirs) = volanta_state().await;
    let before = state.settings.load().volanta.clone();
    twitch_1337_web::fixtures::seed_volanta(&mut state, dirs[2].path());
    assert_eq!(state.settings.load().volanta, before);
    assert!(tracked_by(&state, "Anna").await.is_some());
}
