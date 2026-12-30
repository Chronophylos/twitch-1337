//! Integration tests for /schedules CRUD (mod-gated).

use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use tower::ServiceExt as _;
use twitch_1337_core::schedule::{Schedule, Trigger, WeekdaySet};
use twitch_1337_core::settings::{Actor, SettingsOverrides};
use twitch_1337_web::build_router;

use super::helpers;
use helpers::{
    FakeHelix, build_state_with_all_dirs, cookie_header, insert_session, insert_session_as,
    install_crypto,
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

/// Apply schedules via the store so we can seed pre-test state without
/// going through the dashboard.
async fn seed_schedules(state: &twitch_1337_web::WebState, rows: Vec<Schedule>) {
    state
        .settings_store
        .apply(
            SettingsOverrides {
                schedules: Some(rows),
                ..Default::default()
            },
            Actor {
                user_id: "test".into(),
                user_login: "test".into(),
            },
        )
        .await
        .expect("seed schedules");
}

fn interval_schedule(name: &str, message: &str) -> Schedule {
    Schedule {
        ping: None,
        name: name.into(),
        message: message.into(),
        trigger: Trigger::Interval {
            every: Duration::from_secs(3600),
            days: WeekdaySet::default(),
            active_from: None,
            active_to: None,
        },
        start_date: None,
        end_date: None,
        enabled: true,
    }
}

/// Build a URL-encoded form body for a new/updated hourly interval schedule.
fn interval_form(csrf: &str, name: &str, message: &str) -> String {
    interval_form_every(csrf, name, message, "1", "0")
}

/// Interval form body with explicit hours + minutes inputs.
fn interval_form_every(
    csrf: &str,
    name: &str,
    message: &str,
    hours: &str,
    minutes: &str,
) -> String {
    format!(
        "_csrf={csrf}&name={name}&message={message}&kind=interval&interval_hours={hours}&interval_minutes={minutes}&interval_active_from=&interval_active_to=&start_date=&end_date=&enabled=true",
        csrf = urlencoding::encode(csrf),
    )
}

fn interval_secs(state: &twitch_1337_web::WebState, name: &str) -> u64 {
    let rows = state.settings.load().schedules.clone();
    match &rows
        .iter()
        .find(|s| s.name == name)
        .expect("row exists")
        .trigger
    {
        Trigger::Interval { every, .. } => every.as_secs(),
        other => panic!("expected interval trigger, got {other:?}"),
    }
}

/// The interval is two number inputs (hours, minutes). Create stores their
/// sum, the edit form splits it back out, and posting that form unchanged
/// keeps the same interval.
#[tokio::test]
async fn interval_inputs_round_trip_through_create_and_edit() {
    install_crypto();
    let (state, _td_p, _td_m, _td_s) = build_state_with_all_dirs(empty_helix()).await;
    let (sid, csrf_cookie, bare_csrf) = insert_session(&state, "999", "mod");
    let app = build_router(state.clone());
    let post = |uri: &str, body: String| {
        Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::COOKIE, cookie_header(&sid, &csrf_cookie))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(body))
            .unwrap()
    };

    let res = app
        .clone()
        .oneshot(post(
            "/schedules/add",
            interval_form_every(&bare_csrf, "tick", "hi", "1", "30"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(interval_secs(&state, "tick"), 5400);

    let req = Request::builder()
        .uri("/schedules?edit=tick")
        .header(header::COOKIE, cookie_header(&sid, &csrf_cookie))
        .body(Body::empty())
        .unwrap();
    let html = body_string(app.clone().oneshot(req).await.unwrap()).await;
    let value_of = |name: &str| {
        let at = html
            .find(&format!(r#"name="{name}""#))
            .unwrap_or_else(|| panic!("no {name} input"));
        let rest = &html[at..];
        let v = &rest[rest.find(r#"value=""#).unwrap() + 7..];
        v[..v.find('"').unwrap()].to_owned()
    };
    let (hours, minutes) = (value_of("interval_hours"), value_of("interval_minutes"));
    assert_eq!((hours.as_str(), minutes.as_str()), ("1", "30"));

    let res = app
        .clone()
        .oneshot(post(
            "/schedules/tick/edit",
            interval_form_every(&bare_csrf, "tick", "hi", &hours, &minutes),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        interval_secs(&state, "tick"),
        5400,
        "edit keeps the interval"
    );

    // Out-of-range minutes fail validation and leave the row untouched.
    let res = app
        .oneshot(post(
            "/schedules/tick/edit",
            interval_form_every(&bare_csrf, "tick", "hi", "1", "75"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK, "validation error re-renders");
    assert_eq!(interval_secs(&state, "tick"), 5400);
}

/// Errors from the form parser and from the store sit at their control, never
/// under a storage path.
#[tokio::test]
async fn rejected_fields_are_marked_at_their_control() {
    install_crypto();
    let (state, _td_p, _td_m, _td_s) = build_state_with_all_dirs(empty_helix()).await;
    let seeded = vec![
        interval_schedule("a", "first"),
        interval_schedule("b", "second"),
    ];
    Box::pin(seed_schedules(&state, seeded)).await;
    let (sid, csrf_cookie, bare_csrf) = insert_session(&state, "999", "mod");
    let app = build_router(state.clone());

    // Renaming "a" to "b" makes the later row the duplicate, but the name to
    // change is the submitted one.
    for (uri, name, hours, minutes, controls) in [
        ("/schedules/add", "b", "0", "0", &["name", "interval"][..]),
        ("/schedules/a/edit", "b", "1", "0", &["name"]),
        ("/schedules/a/edit", "a", "1", "75", &["interval"]),
    ] {
        let req = Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::COOKIE, cookie_header(&sid, &csrf_cookie))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(interval_form_every(
                &bare_csrf, name, "hi", hours, minutes,
            )))
            .unwrap();
        let html = body_string(app.clone().oneshot(req).await.unwrap()).await;
        let marked: Vec<_> = html
            .split("<p class=\"field-error\" id=\"schedule-")
            .skip(1)
            .filter_map(|s| s.split_once("-error\""))
            .map(|(control, _)| control)
            .collect();
        assert_eq!(marked, controls, "{uri} {name}: {html}");
        for control in controls {
            assert!(
                html.contains(&format!(
                    "aria-invalid=\"true\" aria-describedby=\"schedule-{control}-error\""
                )),
                "{control} is not marked: {html}"
            );
        }
        assert!(!html.contains("trigger."), "storage path shown: {html}");
        assert!(!html.contains("schedules["), "storage path shown: {html}");
    }
}

/// A calendar schedule with exactly ONE weekday selected sends a single
/// `calendar_days=Thu` field. Plain `axum::Form` (serde_urlencoded) rejected
/// that as "invalid type: string, expected a sequence"; the `axum_extra` Form
/// extractor parses a lone occurrence into a 1-element Vec.
#[tokio::test]
async fn add_calendar_schedule_with_single_weekday() {
    install_crypto();
    let (state, _td_p, _td_m, _td_s) = build_state_with_all_dirs(empty_helix()).await;
    let (sid, csrf_cookie, bare_csrf) = insert_session(&state, "999", "mod");
    let app = build_router(state.clone());

    let body = format!(
        "_csrf={csrf}&name=thurs&message=hi&kind=calendar&calendar_at=13%3A37&calendar_days=Thu&start_date=&end_date=&enabled=true",
        csrf = urlencoding::encode(&bare_csrf),
    );
    let req = Request::builder()
        .method("POST")
        .uri("/schedules/add")
        .header(header::COOKIE, cookie_header(&sid, &csrf_cookie))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);

    let v = state.settings.load().schedules.clone();
    assert_eq!(v.len(), 1);
    match &v[0].trigger {
        Trigger::Calendar { days, .. } => {
            assert!(
                days.contains(jiff::civil::Weekday::Thursday),
                "Thu must be set"
            );
            assert!(
                !days.contains(jiff::civil::Weekday::Monday),
                "only Thu selected"
            );
        }
        other => panic!("expected calendar trigger, got {other:?}"),
    }
}

/// A rejected rename must keep the edit form on the schedule it was opened
/// for. Posting to the typed name would overwrite the schedule that owns it.
#[tokio::test]
async fn edit_duplicate_name_returns_error_without_persisting() {
    install_crypto();
    let (state, _td_p, _td_m, _td_s) = build_state_with_all_dirs(empty_helix()).await;
    let seeded = vec![
        interval_schedule("a", "first"),
        interval_schedule("b", "second"),
    ];
    Box::pin(seed_schedules(&state, seeded.clone())).await;
    let (sid, csrf_cookie, bare_csrf) = insert_session(&state, "999", "mod");
    let app = build_router(state.clone());
    let post = |uri: &str, body: String| {
        let req = Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::COOKIE, cookie_header(&sid, &csrf_cookie))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(body))
            .unwrap();
        app.clone().oneshot(req)
    };

    // Rejected by the form parser (75 minutes), then by the store (duplicate
    // name). Each round posts to the action the previous page rendered.
    let mut action = "/schedules/b/edit".to_owned();
    for minutes in ["75", "0"] {
        let body = interval_form_every(&bare_csrf, "a", "typed", "1", minutes);
        let res = post(&action, body).await.unwrap();
        // Validation error renders the list with errors; status is 200, not 303.
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            state.settings.load().schedules,
            seeded,
            "a rejected edit must not persist"
        );
        let html = body_string(res).await;
        assert!(html.contains("value=\"a\""), "typed name stays; got {html}");
        action = html
            .split("action=\"")
            .skip(1)
            .filter_map(|s| s.split('"').next())
            .find(|a| a.ends_with("/edit"))
            .unwrap_or_else(|| panic!("no edit form action rendered; body was: {html}"))
            .to_owned();
    }

    let res = post(&action, interval_form(&bare_csrf, "a2", "typed"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER, "POST {action}");
    let settings = state.settings.load();
    let rows: Vec<_> = settings
        .schedules
        .iter()
        .map(|s| (s.name.as_str(), s.message.as_str()))
        .collect();
    assert_eq!(
        rows,
        [("a", "first"), ("a2", "typed")],
        "POST {action} must rename \"b\" and leave \"a\" alone"
    );
}

/// Someone else deleted the schedule while its edit form was open.
#[tokio::test]
async fn edit_of_a_deleted_schedule_keeps_the_input_and_says_so() {
    install_crypto();
    let (state, _td_p, _td_m, _td_s) = build_state_with_all_dirs(empty_helix()).await;
    Box::pin(seed_schedules(&state, vec![interval_schedule("a", "hi")])).await;
    let (sid, csrf_cookie, bare_csrf) = insert_session(&state, "999", "mod");

    let req = Request::builder()
        .method("POST")
        .uri("/schedules/gone/edit")
        .header(header::COOKIE, cookie_header(&sid, &csrf_cookie))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(interval_form(&bare_csrf, "gone", "keepme")))
        .unwrap();
    let res = build_router(state.clone()).oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK, "re-renders, no redirect");
    let html = body_string(res).await;
    assert!(html.contains("action=\"/schedules/add\""), "got {html}");
    assert!(html.contains("keepme"), "submitted input must be preserved");
    assert_eq!(state.settings.load().schedules.len(), 1);
}

/// A create that fails store-level validation (duplicate name) must restore
/// the editable form with the user's input — NOT render an interactive card
/// for the rejected, never-persisted row (clicking such a card targeted a
/// nonexistent schedule and made the whole thing vanish).
#[tokio::test]
async fn create_duplicate_name_restores_form_without_phantom_card() {
    install_crypto();
    let (state, _td_p, _td_m, _td_s) = build_state_with_all_dirs(empty_helix()).await;
    Box::pin(seed_schedules(
        &state,
        vec![interval_schedule("dup", "original")],
    ))
    .await;
    let (sid, csrf_cookie, bare_csrf) = insert_session(&state, "999", "mod");
    let app = build_router(state.clone());

    let body = interval_form(&bare_csrf, "dup", "keepme");
    let req = Request::builder()
        .method("POST")
        .uri("/schedules/add")
        .header(header::COOKIE, cookie_header(&sid, &csrf_cookie))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(
        res.status().as_u16(),
        200,
        "validation error re-renders, not 303"
    );

    let v = state.settings.load().schedules.clone();
    assert_eq!(v.len(), 1, "rejected row must not persist");

    let html = body_string(res).await;
    // Form restored with the submitted message so the user can fix the name.
    assert!(
        html.contains("action=\"/schedules/add\""),
        "new-schedule form must be restored"
    );
    assert!(html.contains("keepme"), "submitted input must be preserved");
    // Exactly one card for "dup" — the persisted one. A phantom card for the
    // rejected attempt would push this to two.
    assert_eq!(
        html.matches(r#"action="/schedules/dup/toggle""#).count(),
        1,
        "no phantom card for the unsaved row"
    );
}

fn card_post(
    uri: &str,
    sid: &str,
    csrf_cookie: &str,
    bare_csrf: &str,
    htmx: bool,
) -> Request<Body> {
    let mut req = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::COOKIE, cookie_header(sid, csrf_cookie))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    if htmx {
        req = req.header("HX-Request", "true");
    }
    req.body(Body::from(format!(
        "_csrf={}",
        urlencoding::encode(bare_csrf)
    )))
    .unwrap()
}

#[tokio::test]
async fn toggle_without_htmx_redirects() {
    install_crypto();
    let (state, _td_p, _td_m, _td_s) = build_state_with_all_dirs(empty_helix()).await;
    Box::pin(seed_schedules(
        &state,
        vec![
            interval_schedule("flip", "x"),
            interval_schedule("other", "y"),
        ],
    ))
    .await;
    let (sid, csrf_cookie, bare_csrf) = insert_session(&state, "999", "mod");
    let res = build_router(state.clone())
        .oneshot(card_post(
            "/schedules/flip/toggle",
            &sid,
            &csrf_cookie,
            &bare_csrf,
            false,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(res.headers().get(header::LOCATION).unwrap(), "/schedules");
    let rows = state.settings.load().schedules.clone();
    assert!(!rows[0].enabled);
    assert!(rows[1].enabled, "the other schedule stays on");
}

/// Someone else deleted the schedule while its card was still on screen: a
/// plain post must not claim the toggle worked, htmx drops the card.
#[tokio::test]
async fn toggle_of_a_deleted_schedule_does_not_claim_success() {
    install_crypto();
    let (state, _td_p, _td_m, _td_s) = build_state_with_all_dirs(empty_helix()).await;
    Box::pin(seed_schedules(&state, vec![interval_schedule("flip", "x")])).await;
    let (sid, csrf_cookie, bare_csrf) = insert_session(&state, "999", "mod");
    let app = build_router(state.clone());
    let toggle = |name: &str, htmx: bool| {
        app.clone().oneshot(card_post(
            &format!("/schedules/{name}/toggle"),
            &sid,
            &csrf_cookie,
            &bare_csrf,
            htmx,
        ))
    };
    let flash = |res: &axum::http::Response<Body>| {
        res.headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .find_map(|c| {
                let cookie = c.to_str().ok()?.strip_prefix("tw1337_flash=")?;
                cookie.split(';').next().map(str::to_owned)
            })
            .expect("flash cookie")
    };

    let toggled = toggle("flip", false).await.unwrap();
    let gone = toggle("gone", false).await.unwrap();
    assert_eq!(gone.status(), StatusCode::SEE_OTHER);
    let gone_flash = flash(&gone);
    assert!(gone_flash.contains("gone"), "got {gone_flash}");
    assert_ne!(
        gone_flash,
        flash(&toggled).replace("flip", "gone"),
        "a deleted schedule must not flash the success message"
    );

    let res = toggle("gone", true).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let html = body_string(res).await;
    assert!(!html.contains("<article"), "the card drops; got {html}");
    assert!(
        html.contains(r#"id="schedule-stats" hx-swap-oob="true""#),
        "got {html}"
    );
}

/// A file saved before the 24 h limit still loads, but no save accepts it.
/// The toggle must name the offending schedule, not answer with a 500.
#[tokio::test]
async fn toggle_reports_a_schedule_that_no_longer_validates() {
    install_crypto();
    let (state, _td_p, _td_m, td_s) = build_state_with_all_dirs(empty_helix()).await;
    let mut legacy = interval_schedule("legacy", "x");
    legacy.trigger = Trigger::Interval {
        every: Duration::from_secs(48 * 3600),
        days: WeekdaySet::default(),
        active_from: None,
        active_to: None,
    };
    twitch_1337_core::util::persist::atomic_save_ron_async(
        &SettingsOverrides {
            schedules: Some(vec![legacy]),
            ..Default::default()
        },
        &td_s.path().join("settings.ron"),
    )
    .await
    .unwrap();
    let (sid, csrf_cookie, bare_csrf) = insert_session(&state, "999", "mod");
    let res = build_router(state.clone())
        .oneshot(card_post(
            "/schedules/legacy/toggle",
            &sid,
            &csrf_cookie,
            &bare_csrf,
            true,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
}

/// The rejected list lacks the deleted row, so the error's index must not be
/// looked up in the saved list. `/ai-profiles` saves the same file.
#[tokio::test]
async fn rejected_saves_name_the_broken_schedule() {
    install_crypto();
    let (state, _td_p, _td_m, td_s) = build_state_with_all_dirs(empty_helix()).await;
    let mut legacy = interval_schedule("legacy", "x");
    legacy.trigger = Trigger::Interval {
        every: Duration::from_secs(48 * 3600),
        days: WeekdaySet::default(),
        active_from: None,
        active_to: None,
    };
    twitch_1337_core::util::persist::atomic_save_ron_async(
        &SettingsOverrides {
            schedules: Some(vec![interval_schedule("innocent", "x"), legacy]),
            ..Default::default()
        },
        &td_s.path().join("settings.ron"),
    )
    .await
    .unwrap();
    // The store reads the file on a save; the dashboard reads this snapshot.
    let mut settings = (*state.settings.load()).clone();
    settings.schedules = vec![
        interval_schedule("innocent", "x"),
        interval_schedule("legacy", "x"),
    ];
    state.settings.store(Arc::new(settings));
    let (sid, csrf_cookie, bare_csrf) =
        insert_session_as(&state, "999", "owner", twitch_1337_web::auth::Role::Owner);
    let app = build_router(state);

    for htmx in [true, false] {
        let res = app
            .clone()
            .oneshot(card_post(
                "/schedules/innocent/delete",
                &sid,
                &csrf_cookie,
                &bare_csrf,
                htmx,
            ))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST, "htmx: {htmx}");
        let html = body_string(res).await;
        assert!(html.contains("legacy"), "htmx: {htmx}; got {html}");
        assert!(!html.contains("innocent"), "htmx: {htmx}; got {html}");
    }

    let req = Request::builder()
        .method("POST")
        .uri("/ai-profiles/add")
        .header(header::COOKIE, cookie_header(&sid, &csrf_cookie))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(format!(
            "_csrf={}&name=second&provider=open_router&model=m&timeout=30&key=k",
            urlencoding::encode(&bare_csrf)
        )))
        .unwrap();
    let html = body_string(app.oneshot(req).await.unwrap()).await;
    assert!(html.contains("legacy"), "got {html}");
    assert!(!html.contains("schedules["), "storage path shown: {html}");
}

/// htmx delete answers with no card (the `outerHTML` swap removes it) and
/// the out-of-band counts.
#[tokio::test]
async fn delete_via_htmx_returns_only_oob_stats() {
    install_crypto();
    let (state, _td_p, _td_m, _td_s) = build_state_with_all_dirs(empty_helix()).await;
    Box::pin(seed_schedules(&state, vec![interval_schedule("gone", "x")])).await;
    let (sid, csrf_cookie, bare_csrf) = insert_session(&state, "999", "mod");
    let res = build_router(state.clone())
        .oneshot(card_post(
            "/schedules/gone/delete",
            &sid,
            &csrf_cookie,
            &bare_csrf,
            true,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let html = body_string(res).await;
    assert!(!html.contains("<html"), "fragment only; got {html}");
    assert!(
        !html.contains("<article"),
        "no card after delete; got {html}"
    );
    assert!(
        html.contains(r#"<span class="count" id="schedules-total" hx-swap-oob="true">(0)</span>"#),
        "heading count out of band; got {html}"
    );
    assert!(
        html.contains(r#"id="schedule-stats" hx-swap-oob="true""#),
        "got {html}"
    );
    assert!(state.settings.load().schedules.is_empty());
}

/// Schedule validation rejects `/`, `%`, `#` and friends, but other names
/// still need percent-encoding in a path (`;`, `<`, non-ASCII). The rendered
/// edit action must round-trip through the router to the same row.
#[tokio::test]
async fn edit_form_action_round_trips_names_needing_encoding() {
    install_crypto();
    let name = "grüße;<x>";
    let (state, _td_p, _td_m, _td_s) = build_state_with_all_dirs(empty_helix()).await;
    Box::pin(seed_schedules(
        &state,
        vec![interval_schedule(name, "hi"), interval_schedule("a", "hi")],
    ))
    .await;
    let (sid, csrf_cookie, bare_csrf) = insert_session(&state, "999", "mod");
    let app = build_router(state.clone());

    let req = Request::builder()
        .uri(format!("/schedules?edit={}", urlencoding::encode(name)))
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

    let req = Request::builder()
        .method("POST")
        .uri(&action)
        .header(header::COOKIE, cookie_header(&sid, &csrf_cookie))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(interval_form(&bare_csrf, "renamed", "hi")))
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER, "POST {action}");
    let mut names: Vec<_> = state
        .settings
        .load()
        .schedules
        .iter()
        .map(|s| s.name.clone())
        .collect();
    names.sort();
    assert_eq!(
        names,
        ["a", "renamed"],
        "POST {action} must rename {name:?}"
    );
}
