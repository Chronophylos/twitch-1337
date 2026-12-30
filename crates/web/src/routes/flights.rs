//! `/flights`: the Tracked Flights, and the Volanta watchlist with a button
//! to track a pilot.
//!
//! The page polls `GET /flights?partial=rows` every 15s; htmx requests to it
//! get just the two tables, anything else the full page. Volanta data comes
//! from the [`VolantaHub`](twitch_1337_core::aviation::volanta::VolantaHub)
//! snapshot, so the page never causes a request to Volanta.
//!
//! `POST /flights/volanta` has the rights of `!vol track` and `!vol untrack`:
//! every Viewer may track, whoever tracked a pilot or a Mod may stop it. The
//! form sends the wanted state, so two people pressing at once agree. While
//! `!vol` is suspended in chat, nothing can be changed here either.

use std::time::Duration;

use askama::Template;
use axum::Router;
use axum::extract::{Extension, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use jiff::Timestamp;
use jiff::civil::Date;
use serde::Deserialize;
use tokio::sync::oneshot;
use tower_cookies::Cookies;
use twitch_1337_core::aviation::tracker::{ArrivalProgress, TrackedFlightView, TrackerCommand};
use twitch_1337_core::aviation::volanta::state::{aircraft, flight_number};
use twitch_1337_core::aviation::volanta::{PilotStatus, PilotView, TrackOutcome, UntrackOutcome};
use twitch_1337_core::cooldown::format_cooldown_remaining;
use twitch_1337_core::util::to_berlin;

use crate::auth::csrf;
use crate::auth::session::Session;
use crate::error::{WebError, is_htmx};
use crate::flash;
use crate::nav;
use crate::routes::{render, vary_hx};
use crate::state::WebState;

#[derive(Template)]
#[template(path = "flights/list.html")]
struct ListTpl {
    live: Live,
    user_login: String,
    user_avatar_url: Option<String>,
    csrf: String,
    flash: Option<String>,
    current_page: &'static str,
    is_mod: bool,
    is_broadcaster: bool,
    is_owner: bool,
}

/// Both tables alone, for the 15s poll and after a Volanta toggle.
#[derive(Template)]
#[template(path = "flights/_rows.html")]
struct RowsTpl {
    live: Live,
    csrf: String,
    is_mod: bool,
    is_owner: bool,
    oob: bool,
}

struct Live {
    flights: Vec<FlightRow>,
    aviation_disabled: bool,
    tracker_busy: bool,
    /// `None` while Volanta is off.
    volanta: Option<Vec<PilotRow>>,
    /// `!vol` is suspended in chat, so there are no buttons.
    volanta_suspended: bool,
}

struct FlightRow {
    flight: TrackedFlightView,
    /// Planned departure, or only its date.
    departure: Option<String>,
    /// Why there is no departure time.
    departure_note: Option<&'static str>,
    arrival: Option<Arrival>,
    ping: &'static str,
}

/// Estimated from the last position, so it passes while a flight has no signal.
struct Arrival {
    time: String,
    passed: bool,
}

struct PilotRow {
    name: String,
    number: Option<String>,
    route: Option<String>,
    aircraft: Option<String>,
    status: String,
    position: Option<String>,
    tracked: Option<TrackedBy>,
    /// `None` when this user cannot change anything.
    toggle: Option<Toggle>,
}

struct TrackedBy {
    login: String,
    armed: bool,
}

struct Toggle {
    /// The state the button asks for.
    track: bool,
    label: &'static str,
}

#[derive(Deserialize)]
struct ListQuery {
    partial: Option<String>,
}

pub fn viewer_router() -> Router<WebState> {
    Router::new().route("/flights", get(list))
}

/// Changes a Viewer may make, so it goes outside `viewer_method_guard`.
pub fn viewer_action_router() -> Router<WebState> {
    Router::new().route("/flights/volanta", post(set_volanta_track))
}

pub fn mod_router() -> Router<WebState> {
    Router::new().route("/flights/delete", post(delete))
}

const TRACKER_TIMEOUT: Duration = Duration::from_millis(500);

enum TrackerResult<R> {
    Ok(R),
    Timeout,
    Unavailable,
}

/// Round-trips one tracker command and returns the reply, or a status when
/// aviation is disabled, the channel is closed, or the round trip times out.
/// One deadline covers both the enqueue and the reply, so a saturated tracker
/// queue yields the busy placeholder instead of parking the handler.
async fn tracker_request<R>(
    state: &WebState,
    build_cmd: impl FnOnce(oneshot::Sender<R>) -> TrackerCommand,
) -> TrackerResult<R> {
    let Some(tx) = state.tracker_tx.as_ref() else {
        return TrackerResult::Unavailable;
    };
    let (reply_tx, reply_rx) = oneshot::channel();
    let round_trip = async {
        tx.send(build_cmd(reply_tx)).await.ok()?;
        reply_rx.await.ok()
    };
    match tokio::time::timeout(TRACKER_TIMEOUT, round_trip).await {
        Ok(Some(value)) => TrackerResult::Ok(value),
        Ok(None) => TrackerResult::Unavailable,
        Err(_) => TrackerResult::Timeout,
    }
}

/// Berlin time, with the date unless it is `today`.
fn time_label(at: Timestamp, today: Date) -> String {
    let at = to_berlin(at);
    let format = if at.date() == today {
        "%H:%M"
    } else {
        "%Y-%m-%d %H:%M"
    };
    at.strftime(format).to_string()
}

fn flight_row(flight: TrackedFlightView, now: Timestamp) -> FlightRow {
    let today = to_berlin(now).date();
    let (departure, departure_note) = match (flight.scheduled_departure, flight.flight_date) {
        (Some(at), _) => (Some(time_label(at, today)), None),
        (None, Some(date)) => (
            Some(date.strftime("%Y-%m-%d").to_string()),
            Some(if flight.schedule_checked {
                "no schedule found yet"
            } else {
                "schedule comes on the day"
            }),
        ),
        (None, None) => (None, Some("Departure not known")),
    };
    let ping = match (flight.arrival_ping, flight.arrival) {
        (false, _) => "No arrival ping",
        (true, ArrivalProgress::Ahead) => "Ping on descent and landing",
        (true, ArrivalProgress::Announced) => "Ping on landing",
        (true, ArrivalProgress::Landed) => "Arrival ping sent",
    };
    FlightRow {
        departure,
        departure_note,
        arrival: flight.expected_arrival.map(|at| Arrival {
            time: time_label(at, today),
            passed: at <= now,
        }),
        ping,
        flight,
    }
}

fn pilot_row(view: PilotView, session: &Session) -> PilotRow {
    let (number, origin, destination, aircraft) = match (&view.status, &view.track) {
        (PilotStatus::Flying(f), _) => (
            flight_number(f),
            f.origin_icao.clone(),
            f.destination_icao.clone(),
            aircraft(f),
        ),
        // Out of the feed: the track still knows which flight it was.
        (PilotStatus::NoSignal { .. }, Some(track)) => match &track.flight {
            Some(p) => (
                p.flight_number.clone(),
                p.origin.clone(),
                p.destination.clone(),
                p.aircraft.clone(),
            ),
            None => Default::default(),
        },
        _ => Default::default(),
    };
    let route = match (origin, destination) {
        (Some(o), Some(d)) => Some(format!("{o} → {d}")),
        (Some(o), None) => Some(format!("from {o}")),
        (None, Some(d)) => Some(format!("to {d}")),
        (None, None) => None,
    };
    let mut position = None;
    let status = match &view.status {
        PilotStatus::NoData => "No data yet".to_owned(),
        // Also covers a lookup that failed or has not run.
        PilotStatus::Unresolved => "Name not confirmed on Volanta yet".to_owned(),
        PilotStatus::NoSignal { minutes } => format!("No signal for {minutes} min"),
        PilotStatus::NotFlying => "Not flying".to_owned(),
        PilotStatus::Flying(f) => match &f.position {
            None => "Flying, position not known".to_owned(),
            Some(pos) => {
                let parts: Vec<String> = [(pos.altitude, "ft"), (pos.ground_speed, "kt")]
                    .into_iter()
                    .filter_map(|(value, unit)| {
                        let value = value.filter(|v| v.is_finite())?;
                        Some(format!("{value:.0} {unit}"))
                    })
                    .collect();
                position = (!parts.is_empty()).then(|| parts.join(" · "));
                if pos.on_ground {
                    "On the ground"
                } else {
                    "In the air"
                }
                .to_owned()
            }
        },
    };
    let toggle = match (&view.track, &view.status) {
        (Some(track), _) => (session.is_mod()
            || track.is_owner(&session.user_login, &session.user_id))
        .then_some(Toggle {
            track: false,
            label: "Stop tracking",
        }),
        (None, PilotStatus::Unresolved) => None,
        (None, PilotStatus::Flying(_)) => Some(Toggle {
            track: true,
            label: "Track flight",
        }),
        (None, _) => Some(Toggle {
            track: true,
            label: "Track next flight",
        }),
    };
    PilotRow {
        name: view.name,
        number,
        route,
        aircraft,
        status,
        position,
        tracked: view.track.map(|t| TrackedBy {
            armed: t.flight.is_none(),
            login: t.requested_by,
        }),
        toggle,
    }
}

async fn volanta_suspended(state: &WebState) -> bool {
    state.suspension.is_suspended("vol").await.is_some()
}

async fn live(state: &WebState, session: &Session) -> Live {
    let (flights, tracker_busy) =
        match tracker_request(state, |reply| TrackerCommand::Snapshot { reply }).await {
            TrackerResult::Ok(flights) => (flights, false),
            TrackerResult::Timeout => (Vec::new(), true),
            TrackerResult::Unavailable => (Vec::new(), false),
        };
    let now = state.clock.now();
    let settings = state.settings.load();
    let volanta_suspended = volanta_suspended(state).await;
    let volanta = if settings.volanta.enabled {
        let pilots = state.volanta.pilots(&settings.volanta.pilots, now).await;
        let rows = pilots.into_iter().map(|p| {
            let mut row = pilot_row(p, session);
            row.toggle.take_if(|_| volanta_suspended);
            row
        });
        Some(rows.collect())
    } else {
        None
    };
    Live {
        flights: flights.into_iter().map(|f| flight_row(f, now)).collect(),
        aviation_disabled: state.tracker_tx.is_none(),
        tracker_busy,
        volanta,
        volanta_suspended,
    }
}

async fn rows(state: &WebState, session: &Session) -> Result<Response, WebError> {
    render(&RowsTpl {
        live: live(state, session).await,
        csrf: csrf::encode(&session.csrf_value),
        is_mod: session.is_mod(),
        is_owner: matches!(session.role, crate::auth::Role::Owner),
        oob: true,
    })
}

async fn list(
    State(state): State<WebState>,
    Extension(session): Extension<Session>,
    cookies: Cookies,
    headers: HeaderMap,
    Query(q): Query<ListQuery>,
) -> Result<Response, WebError> {
    if q.partial.as_deref() == Some("rows") && is_htmx(&headers) {
        // No `flash::take` here: a poll must not eat a flash meant for the
        // next full page load.
        return rows(&state, &session).await.map(vary_hx);
    }
    render(&ListTpl {
        live: live(&state, &session).await,
        csrf: csrf::encode(&session.csrf_value),
        is_mod: session.is_mod(),
        is_owner: matches!(session.role, crate::auth::Role::Owner),
        user_avatar_url: session.avatar_url.clone(),
        user_login: session.user_login,
        flash: flash::take(&cookies),
        current_page: nav::FLIGHTS,
        is_broadcaster: session.is_broadcaster,
    })
    .map(vary_hx)
}

#[derive(Deserialize)]
struct VolantaForm {
    #[serde(rename = "_csrf")]
    csrf: String,
    pilot: String,
    /// The wanted state.
    track: bool,
}

async fn set_volanta_track(
    State(state): State<WebState>,
    Extension(session): Extension<Session>,
    cookies: Cookies,
    headers: HeaderMap,
    axum::Form(form): axum::Form<VolantaForm>,
) -> Result<Response, WebError> {
    if !csrf::verify(&form.csrf, &session.csrf_value) {
        return Err(WebError::CsrfMismatch);
    }
    let outcome = apply_volanta_track(&state, &session, &form).await;
    if is_htmx(&headers) {
        return match outcome {
            Ok(_) => rows(&state, &session).await,
            // The toast carries the reason.
            Err(refused) => Ok(refused.into_response()),
        };
    }
    let (Ok(msg) | Err((_, msg))) = outcome;
    flash::set(&cookies, &msg);
    Ok(Redirect::to("/flights").into_response())
}

/// What happened, or why nothing did. A state that already holds is no error.
async fn apply_volanta_track(
    state: &WebState,
    session: &Session,
    form: &VolantaForm,
) -> Result<String, (StatusCode, String)> {
    if volanta_suspended(state).await {
        return Err((
            StatusCode::CONFLICT,
            "!vol is suspended, so Volanta tracking can't be changed right now.".to_owned(),
        ));
    }
    let settings = state.settings.load();
    if !settings.volanta.enabled {
        return Err((StatusCode::CONFLICT, "Volanta tracking is off.".to_owned()));
    }
    let Some(pilot) = settings.volanta.listed(form.pilot.trim()) else {
        return Err((
            StatusCode::NOT_FOUND,
            "This pilot is not on the Volanta watchlist.".to_owned(),
        ));
    };
    if let Err(remaining) = state.volanta_cooldown.try_acquire(&session.user_id).await {
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            format!(
                "Wait {} before you change Volanta tracking again.",
                format_cooldown_remaining(remaining)
            ),
        ));
    }
    let unresolved = || {
        (
            StatusCode::CONFLICT,
            format!("{pilot} is not confirmed on Volanta yet, so there is nothing to track."),
        )
    };
    let (login, id) = (&session.user_login, &session.user_id);
    let (result, outcome) = if form.track {
        match state
            .volanta
            .track(pilot, login, id, state.clock.now())
            .await
        {
            TrackOutcome::Tracking(_) => ("tracking", Ok(format!("Tracking {pilot}'s flight."))),
            TrackOutcome::Armed => (
                "armed",
                Ok(format!(
                    "{pilot} is not flying right now. Their next flight is tracked if it starts within 24 hours."
                )),
            ),
            TrackOutcome::AlreadyTracked { by } => (
                "already_tracked",
                Ok(format!("{pilot} is already tracked by {by}.")),
            ),
            TrackOutcome::Unresolved => ("unresolved", Err(unresolved())),
        }
    } else {
        match state
            .volanta
            .untrack(pilot, login, id, session.is_mod())
            .await
        {
            UntrackOutcome::Removed => ("removed", Ok(format!("Stopped tracking {pilot}."))),
            UntrackOutcome::NotTracked => ("not_tracked", Ok(format!("{pilot} is not tracked."))),
            UntrackOutcome::NotAllowed { by } => (
                "not_allowed",
                Err((
                    StatusCode::FORBIDDEN,
                    format!("Only {by} or a mod can stop tracking {pilot}."),
                )),
            ),
            UntrackOutcome::Unresolved => ("unresolved", Err(unresolved())),
        }
    };
    tracing::info!(
        target: "twitch_1337_web",
        user_id = %session.user_id,
        action = if form.track { "volanta_track" } else { "volanta_untrack" },
        target_id = %pilot,
        result,
    );
    outcome
}

#[derive(Deserialize)]
struct DeleteForm {
    #[serde(rename = "_csrf")]
    csrf: String,
    identifier: String,
}

async fn delete(
    State(state): State<WebState>,
    Extension(session): Extension<Session>,
    cookies: Cookies,
    axum::Form(form): axum::Form<DeleteForm>,
) -> Result<Response, WebError> {
    if !csrf::verify(&form.csrf, &session.csrf_value) {
        return Err(WebError::CsrfMismatch);
    }
    let identifier = form.identifier.trim().to_owned();
    if identifier.is_empty() {
        return Err(WebError::Validation {
            field: "Flight".into(),
            msg: "is missing".into(),
        });
    }
    let delete_result = tracker_request(&state, |reply| TrackerCommand::DeleteFromWeb {
        identifier: identifier.clone(),
        reply,
    })
    .await;
    tracing::info!(
        target: "twitch_1337_web",
        user_id = %session.user_id,
        action = "flight_delete",
        target_id = %identifier,
        result = match &delete_result {
            TrackerResult::Ok(Some(_)) => "ok",
            TrackerResult::Ok(None) => "not_found",
            TrackerResult::Timeout => "timeout",
            TrackerResult::Unavailable => "unavailable",
        },
    );
    let msg = match delete_result {
        TrackerResult::Ok(Some(label)) => format!("Untracked `{label}`."),
        TrackerResult::Ok(None) => format!("`{identifier}` not found."),
        TrackerResult::Timeout => {
            "The flight tracker is busy. Refresh to see whether the flight was untracked."
                .to_owned()
        }
        TrackerResult::Unavailable => "Aviation tracking disabled.".to_owned(),
    };
    flash::set(&cookies, &msg);
    Ok(Redirect::to("/flights").into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    #[test]
    fn a_flight_shows_its_schedule_as_far_as_known() {
        let now = at("2026-12-30T12:00:00Z");
        let row = |departure: Option<&str>, date: Option<&str>, checked: bool| {
            let flight = TrackedFlightView {
                scheduled_departure: departure.map(at),
                flight_date: date.map(|d| d.parse().unwrap()),
                schedule_checked: checked,
                ..TrackedFlightView::default()
            };
            let row = flight_row(flight, now);
            (row.departure, row.departure_note)
        };
        // 23:30 UTC is already tomorrow in Berlin.
        for (departure, shown) in [
            ("2026-12-30T10:00:00Z", "11:00"),
            ("2026-12-29T23:30:00Z", "00:30"),
            ("2026-12-30T23:30:00Z", "2026-12-31 00:30"),
        ] {
            let (time, note) = row(Some(departure), Some("2026-12-31"), true);
            assert_eq!((time.as_deref(), note), (Some(shown), None));
        }

        let (date, waiting) = row(None, Some("2026-12-31"), false);
        assert_eq!(date.as_deref(), Some("2026-12-31"));
        let (_, not_found) = row(None, Some("2026-12-31"), true);
        let (nothing, unknown) = row(None, None, false);
        assert_eq!(nothing, None);
        assert!(waiting.is_some() && not_found.is_some() && unknown.is_some());
        assert_ne!(waiting, not_found, "a failed lookup is not a pending one");

        for (arrival, passed) in [
            ("2026-12-30T12:01:00Z", false),
            ("2026-12-30T11:59:00Z", true),
        ] {
            let flight = TrackedFlightView {
                expected_arrival: Some(at(arrival)),
                ..TrackedFlightView::default()
            };
            let row = flight_row(flight, now);
            assert_eq!(row.arrival.map(|a| a.passed), Some(passed), "{arrival}");
        }
    }
}
