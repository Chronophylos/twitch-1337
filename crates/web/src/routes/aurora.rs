//! `/aurora` (mod-gated): switch proactive Aurora between Disabled and Observe
//! and see what she decided. Limits and the Decision Profile are owner
//! settings.
//!
//! The page polls `GET /aurora?partial=live` every 10s; htmx requests to it
//! get just the live part, anything else the full page.

use askama::Template;
use axum::Router;
use axum::extract::{Extension, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use serde::Deserialize;
use tower_cookies::Cookies;
use twitch_1337_core::ai::proactive::{
    Billing, Block, Choice, Evaluation, Mode, Outcome, Remaining, RunState, Selected, decision,
};
use twitch_1337_core::settings::{Actor, Settings, SettingsError};
use twitch_1337_core::util::to_berlin;

use crate::auth::csrf;
use crate::auth::session::Session;
use crate::error::{WebError, is_htmx};
use crate::flash;
use crate::nav;
use crate::routes::{render, render_with, vary_hx};
use crate::state::WebState;

/// Longest chat line Twitch accepts, plus time and name.
const LINE_CHARS: usize = 600;

pub fn router() -> Router<WebState> {
    Router::new()
        .route("/aurora", get(show))
        .route("/aurora/mode", post(set_mode))
}

#[derive(Template)]
#[template(path = "aurora/index.html")]
struct PageTpl {
    observing: bool,
    active_stored: bool,
    exposure: Exposure,
    live: Live,
    error: Option<String>,
    user_login: String,
    user_avatar_url: Option<String>,
    csrf: String,
    flash: Option<String>,
    current_page: &'static str,
    is_mod: bool,
    is_broadcaster: bool,
    is_owner: bool,
}

/// The polled part alone.
#[derive(Template)]
#[template(path = "aurora/_live.html")]
struct LiveTpl {
    live: Live,
}

struct Live {
    /// `None` while the task does not run.
    status: Option<StatusView>,
    skipped: Vec<(&'static str, u64)>,
    rows: Vec<Row>,
}

struct StatusView {
    label: &'static str,
    hint: &'static str,
    decisions: usize,
    turns: usize,
    messages: Option<u32>,
    cooldown: Option<String>,
    waiting: usize,
}

struct Row {
    time: String,
    result: &'static str,
    /// Why she would have stayed silent.
    reason: Option<&'static str>,
    answer: Option<String>,
    candidates: usize,
    /// `(name, text)`.
    line: Option<(String, String)>,
    removed: bool,
}

/// The most Observe can send to the provider with the current limits.
struct Exposure {
    per_hour: usize,
    per_day: usize,
    /// Characters of text in one request, in thousands.
    thousand_chars: usize,
    candidates: usize,
    context: usize,
    /// At the average cost the provider reported for this model.
    usd_per_day: Option<String>,
}

impl Exposure {
    fn of(settings: &Settings, billing: &Billing) -> Self {
        let p = &settings.ai.proactive;
        let per_hour = p
            .decisions_per_hour
            .min(3600_usize.div_ceil(p.interval_secs as usize));
        let per_day = per_hour * 24;
        // Aurora's last message may come on top of the context.
        let lines = p.max_candidates + p.context_messages + 1;
        // Bytes of SOUL, so at least its characters.
        let chars = settings.ai.memory.soul_bytes
            + lines * LINE_CHARS
            + decision::question_chars(p.max_candidates);
        Self {
            per_hour,
            per_day,
            thousand_chars: chars.div_ceil(1000),
            candidates: p.max_candidates,
            context: p.context_messages,
            usd_per_day: (billing.priced > 0).then(|| {
                let average = billing.cost_usd / billing.priced as f64;
                format!("{:.2}", average * per_day as f64)
            }),
        }
    }
}

fn state_text(state: RunState, paused: bool) -> (&'static str, &'static str) {
    match state {
        RunState::Disabled => ("Off", "Ordinary chat is not judged."),
        RunState::Suspended => ("Suspended", "!suspend ai is in effect."),
        RunState::NoProfile => (
            "No profile",
            "The decision profile is missing or has no working key.",
        ),
        RunState::Observing if paused => ("Paused", "Aurora is answering someone who asked her."),
        RunState::Observing => (
            "Observing",
            "New messages are judged. Aurora sends nothing.",
        ),
    }
}

fn block_text(block: Block) -> &'static str {
    match block {
        Block::ModeChanged => "The mode was changed",
        Block::Suspended => "!ai was suspended",
        Block::ExplicitTurn => "Someone asked Aurora directly",
        Block::Moderated => "A message was removed or the connection dropped",
        Block::Stale => "The answer came too late",
        Block::FastChat => "Chat was too fast",
        Block::DecisionBudget => "No decisions left this hour",
        Block::TurnBudget => "No turns left this hour",
        Block::Cooldown => "Cooldown",
        Block::DailyLimit => "Daily message limit reached",
    }
}

/// Why no request was made.
fn skip_text(block: Block) -> &'static str {
    match block {
        Block::Stale => "Messages waited too long",
        _ => block_text(block),
    }
}

fn duration_text(left: jiff::SignedDuration) -> Option<String> {
    let secs = left.as_secs();
    match secs {
        ..=0 => None,
        1..60 => Some(format!("{secs}s")),
        _ => Some(format!("{}m", (secs + 59) / 60)),
    }
}

fn row(evaluation: Evaluation) -> Row {
    let (result, reason) = match evaluation.outcome {
        Outcome::WouldSpeak => ("Would speak", None),
        Outcome::Silent => ("Silent", None),
        Outcome::Failed => ("Failed", Some("The request failed")),
        Outcome::Unusable => ("Failed", Some("The answer was not usable")),
        Outcome::Suppressed(block) => ("Suppressed", Some(block_text(block))),
    };
    let (line, removed) = match evaluation.selected {
        Selected::Nothing => (None, false),
        Selected::Removed => (None, true),
        Selected::Line(line) => (Some((line.display_name.clone(), line.text.clone())), false),
    };
    Row {
        time: to_berlin(evaluation.at).strftime("%H:%M:%S").to_string(),
        result,
        reason,
        answer: evaluation.answer.map(|(choice, probability)| {
            let choice = match choice {
                Choice::Speak => "speak",
                Choice::Ignore => "ignore",
                Choice::Uncertain => "uncertain",
            };
            format!("{choice}, {:.0}%", probability * 100.0)
        }),
        candidates: evaluation.candidates,
        line,
        removed,
    }
}

fn live(snapshot: twitch_1337_core::ai::proactive::Snapshot) -> Live {
    Live {
        status: snapshot.status.map(|status| {
            let (label, hint) = state_text(status.state, status.paused);
            // Decisions are really spent; the rest only counts what Aurora
            // would have done.
            let Remaining {
                turns,
                messages,
                cooldown,
                ..
            } = status.simulated;
            StatusView {
                label,
                hint,
                decisions: status.real.decisions,
                turns,
                messages,
                cooldown: duration_text(cooldown),
                waiting: status.waiting,
            }
        }),
        skipped: snapshot
            .skipped
            .into_iter()
            .map(|(block, count)| (skip_text(block), count))
            .collect(),
        rows: snapshot.evaluations.into_iter().map(row).collect(),
    }
}

#[derive(Deserialize)]
struct PageQuery {
    partial: Option<String>,
}

async fn show(
    State(state): State<WebState>,
    Extension(session): Extension<Session>,
    cookies: Cookies,
    headers: HeaderMap,
    Query(q): Query<PageQuery>,
) -> Result<Response, WebError> {
    if q.partial.as_deref() == Some("live") && is_htmx(&headers) {
        // No `flash::take`: a poll must not eat the next page's flash.
        return render(&LiveTpl {
            live: live(state.proactive.snapshot()),
        })
        .map(vary_hx);
    }
    let flash = flash::take(&cookies);
    page(&state, session, StatusCode::OK, flash, None).map(vary_hx)
}

fn page(
    state: &WebState,
    session: Session,
    status: StatusCode,
    flash: Option<String>,
    error: Option<String>,
) -> Result<Response, WebError> {
    let settings = state.settings.load();
    let snapshot = state.proactive.snapshot();
    let mode = settings.ai.proactive.mode;
    render_with(
        status,
        &PageTpl {
            observing: mode == Mode::Observe,
            active_stored: mode == Mode::Active,
            exposure: Exposure::of(&settings, &snapshot.billing),
            live: live(snapshot),
            error,
            csrf: csrf::encode(&session.csrf_value),
            flash,
            current_page: nav::AURORA,
            is_mod: session.is_mod(),
            is_broadcaster: session.is_broadcaster,
            is_owner: matches!(session.role, crate::auth::Role::Owner),
            user_login: session.user_login,
            user_avatar_url: session.avatar_url,
        },
    )
}

#[derive(Deserialize)]
struct ModeForm {
    #[serde(rename = "_csrf")]
    csrf: String,
    mode: String,
}

async fn set_mode(
    State(state): State<WebState>,
    Extension(session): Extension<Session>,
    cookies: Cookies,
    axum::Form(form): axum::Form<ModeForm>,
) -> Result<Response, WebError> {
    if !csrf::verify(&form.csrf, &session.csrf_value) {
        return Err(WebError::CsrfMismatch);
    }
    let reject = |session, message: String| {
        page(
            &state,
            session,
            StatusCode::BAD_REQUEST,
            None,
            Some(message),
        )
    };
    // The only place that writes the mode, so Active is refused here. Settings
    // validation must accept it: a stored one would block every other save.
    let mode = match form.mode.as_str() {
        "disabled" => Mode::Disabled,
        "observe" => Mode::Observe,
        "active" => return reject(session, "Active is not available yet.".to_owned()),
        _ => return reject(session, "Choose Disabled or Observe.".to_owned()),
    };
    if mode == Mode::Observe {
        let settings = state.settings.load();
        let profile = &settings.ai.proactive.profile;
        if state.llm.decision_call(&settings, profile).is_err() {
            return reject(
                session,
                "Observe needs a decision profile with a working key. The bot owner picks it under Settings, Proactive Aurora.".to_owned(),
            );
        }
    }
    let actor = Actor {
        user_id: session.user_id.clone(),
        user_login: session.user_login.clone(),
    };
    let saved = state
        .settings_store
        .apply_with(
            move |o| {
                o.ai.proactive.mode = Some(mode);
                Ok(())
            },
            actor,
        )
        .await;
    match saved {
        Ok(_) => {
            flash::set(
                &cookies,
                match mode {
                    Mode::Observe => "Observe is on.",
                    Mode::Disabled | Mode::Active => "Proactive Aurora is off.",
                },
            );
            Ok(Redirect::to("/aurora").into_response())
        }
        Err(SettingsError::Validation(errors)) => {
            let messages: Vec<_> = errors.into_iter().map(|e| e.message).collect();
            reject(session, format!("Mode not saved: {}.", messages.join("; ")))
        }
        Err(e) => Err(WebError::Internal(eyre::eyre!("settings apply: {e}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::Arc;

    use twitch_1337_core::ai::proactive::{Author, Batch, Line};

    #[test]
    fn exposure_is_capped_by_interval_and_budget() {
        let mut settings = Settings::compiled_defaults();
        let billing = Billing {
            requests: 3,
            priced: 2,
            cost_usd: 0.002,
        };
        for (interval, budget, per_hour) in [(10, 60, 60), (60, 360, 60), (50, 360, 72)] {
            settings.ai.proactive.interval_secs = interval;
            settings.ai.proactive.decisions_per_hour = budget;
            let exposure = Exposure::of(&settings, &billing);
            assert_eq!(exposure.per_hour, per_hour);
        }
        let exposure = Exposure::of(&settings, &billing);
        assert_eq!(exposure.usd_per_day.as_deref(), Some("1.73"));
        let unpriced = Exposure::of(&settings, &Billing::default());
        assert_eq!(unpriced.usd_per_day, None);
    }

    /// The page must not promise less than what a full request can hold.
    #[test]
    fn exposure_covers_the_largest_request() {
        let settings = Settings::compiled_defaults();
        let line = |author| {
            Arc::new(Line {
                at: jiff::Timestamp::now(),
                message_id: None,
                author,
                login: "x".repeat(25),
                display_name: "x".repeat(25),
                text: "💀".repeat(500),
            })
        };
        let p = &settings.ai.proactive;
        let chatter = || line(Author::Chatter { user_id: None });
        let mut context: Vec<_> = (0..p.context_messages).map(|_| chatter()).collect();
        context.push(line(Author::Aurora));
        let batch = Batch {
            context,
            candidates: (0..p.max_candidates).map(|_| chatter()).collect(),
            dropped: 0,
        };
        let soul = "x".repeat(settings.ai.memory.soul_bytes);
        let request = decision::request("m", &soul, None, &batch);
        let largest = serde_json::to_string(&request).unwrap().chars().count();
        let shown = Exposure::of(&settings, &Billing::default()).thousand_chars * 1000;
        assert!(shown >= largest, "{shown} < {largest}");
    }
}
