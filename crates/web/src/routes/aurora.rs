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
    Billing, Block, Choice, Evaluation, Mode, Outcome, Priced, Remaining, RunState, Selected,
    Snapshot, decision,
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
    /// The saved one.
    mode: Mode,
    /// Ask before switching to Active.
    confirm_active: bool,
    exposure: Exposure,
    active: ActiveCost,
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
    /// Whether the limits count what Aurora would have done.
    simulated: bool,
    skipped: Vec<(&'static str, u64)>,
    rows: Vec<Row>,
}

struct StatusView {
    label: &'static str,
    hint: String,
    decisions: usize,
    turns: usize,
    messages: Option<u32>,
    cooldown: Option<String>,
    waiting: usize,
}

struct Row {
    time: String,
    result: &'static str,
    /// Memory files she changed.
    writes: usize,
    /// Why nothing was sent.
    reason: Option<&'static str>,
    answer: Option<String>,
    candidates: usize,
    /// `(name, text)`.
    line: Option<(String, String)>,
    removed: bool,
}

/// What Active adds to [`Exposure`] at most.
struct ActiveCost {
    turns_per_hour: usize,
    turns_per_day: usize,
    /// `None` without a daily limit.
    messages_per_day: Option<u32>,
    cooldown_mins: u32,
    /// At the average cost of Aurora's Turns with her current model.
    usd_per_day: Option<String>,
}

impl ActiveCost {
    fn of(settings: &Settings, exposure: &Exposure, turns: Option<&(Priced, Billing)>) -> Self {
        let p = &settings.ai.proactive;
        // Every Turn needs a Decision first.
        let turns_per_hour = p.turns_per_hour.min(exposure.per_hour);
        let turns_per_day = turns_per_hour * 24;
        let model = settings
            .ai
            .by_name(&settings.ai.aurora.profile)
            .map(Priced::from);
        let billing = turns
            .filter(|(priced, _)| Some(priced) == model.as_ref())
            .map(|(_, billing)| billing);
        Self {
            turns_per_hour,
            turns_per_day,
            messages_per_day: Some(p.daily_messages).filter(|n| *n > 0),
            cooldown_mins: p.cooldown_mins,
            usd_per_day: billing.and_then(|billing| usd(billing, turns_per_day)),
        }
    }
}

/// The price of `count` calls at the average so far. `None` without a price.
fn usd(billing: &Billing, count: usize) -> Option<String> {
    (billing.priced > 0).then(|| {
        let average = billing.cost_usd / billing.priced as f64;
        format!("{:.2}", average * count as f64)
    })
}

/// The most a mode can send to the Decision model with the current limits.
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
        // Bytes of SOUL and Watchlist, so at least their characters.
        let chars = settings.ai.memory.soul_bytes
            + settings.ai.memory.watchlist_bytes
            + lines * LINE_CHARS
            + decision::question_chars(p.max_candidates);
        Self {
            per_hour,
            per_day,
            thousand_chars: chars.div_ceil(1000),
            candidates: p.max_candidates,
            context: p.context_messages,
            usd_per_day: usd(billing, per_day),
        }
    }
}

fn state_text(state: RunState, paused: bool, writing: bool) -> (&'static str, &'static str) {
    match state {
        RunState::Disabled => ("Off", "Ordinary chat is not judged."),
        RunState::Suspended => ("Suspended", "!suspend ai is in effect."),
        RunState::NoProfile => (
            "No profile",
            "The decision profile is missing or has no working key.",
        ),
        RunState::Observing | RunState::Active if paused => {
            ("Paused", "Aurora is answering someone who asked her.")
        }
        RunState::Observing => (
            "Observing",
            "New messages are judged. Aurora sends nothing.",
        ),
        RunState::Active if writing => ("Writing", "Aurora is reacting to a message."),
        RunState::Active => (
            "Active",
            "New messages are judged. Aurora may write in chat.",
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
        Outcome::TurnSilent => ("Silent", Some("Aurora had nothing to say")),
        Outcome::TurnFailed => ("Failed", Some("Aurora's own model gave no answer")),
        Outcome::Command => (
            "Not sent",
            Some("Her message could be a command for another bot"),
        ),
        Outcome::CountNotSaved => (
            "Failed",
            Some("The daily count could not be saved, so nothing was sent"),
        ),
        Outcome::Sent => ("Sent", None),
        Outcome::Unconfirmed => (
            "Unclear",
            Some("Twitch did not confirm the message. It counts as sent"),
        ),
        Outcome::Refused => ("Failed", Some("Twitch refused the message")),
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
        writes: evaluation.writes,
        line,
        removed,
    }
}

fn live(snapshot: Snapshot, mode: Mode) -> Live {
    let simulated = mode != Mode::Active;
    Live {
        simulated,
        status: snapshot.status.map(|status| {
            let (label, hint) = match status.limited_until {
                Some(until) if !status.paused => {
                    // Rounded up to the full minute.
                    let until = to_berlin(until + jiff::SignedDuration::from_secs(59));
                    let until = until.strftime("%H:%M");
                    (
                        "Paused",
                        format!("Waiting until {until} because of the provider's limit."),
                    )
                }
                _ => {
                    let (label, hint) = state_text(status.state, status.paused, status.writing);
                    (label, hint.to_owned())
                }
            };
            // Decisions are always real.
            let Remaining {
                turns,
                messages,
                cooldown,
                ..
            } = if simulated {
                status.simulated
            } else {
                status.real
            };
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
            live: live(
                state.proactive.snapshot(),
                state.settings.load().ai.proactive.mode,
            ),
        })
        .map(vary_hx);
    }
    let flash = flash::take(&cookies);
    page(&state, session, StatusCode::OK, flash, None, false).map(vary_hx)
}

fn page(
    state: &WebState,
    session: Session,
    status: StatusCode,
    flash: Option<String>,
    error: Option<String>,
    confirm_active: bool,
) -> Result<Response, WebError> {
    let settings = state.settings.load();
    let snapshot = state.proactive.snapshot();
    let mode = settings.ai.proactive.mode;
    let exposure = Exposure::of(&settings, &snapshot.billing);
    render_with(
        status,
        &PageTpl {
            mode,
            confirm_active,
            active: ActiveCost::of(&settings, &exposure, snapshot.turns.as_ref()),
            exposure,
            live: live(snapshot, mode),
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
    /// `yes` from the page that says what Active does.
    confirm: Option<String>,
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
            false,
        )
    };
    let mode = match form.mode.as_str() {
        "disabled" => Mode::Disabled,
        "observe" => Mode::Observe,
        "active" => Mode::Active,
        _ => return reject(session, "Choose Disabled, Observe or Active.".to_owned()),
    };
    if mode != Mode::Disabled {
        let settings = state.settings.load();
        let profile = &settings.ai.proactive.profile;
        if state.llm.decision_call(&settings, profile).is_err() {
            return reject(
                session,
                "Observe and Active need a decision profile with a working key. The bot owner picks it under Settings, Proactive Aurora.".to_owned(),
            );
        }
        if mode == Mode::Active {
            if state
                .llm
                .resolve_without_fallback(&settings.ai.aurora.profile)
                .is_none()
            {
                return reject(
                    session,
                    "Active needs a working profile for Aurora herself. The bot owner picks it under Settings, Aurora.".to_owned(),
                );
            }
            // Checked here and not by a script, so nobody lets Aurora write by
            // accident.
            let is_on = settings.ai.proactive.mode == Mode::Active;
            if !is_on && form.confirm.as_deref() != Some("yes") {
                drop(settings);
                return page(&state, session, StatusCode::OK, None, None, true);
            }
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
                    Mode::Active => "Active is on. Aurora may now write in chat unasked.",
                    Mode::Disabled => "Proactive Aurora is off.",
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
        let watchlist = "x".repeat(settings.ai.memory.watchlist_bytes);
        let request = decision::request("m", &soul, Some(&watchlist), &batch);
        let largest = serde_json::to_string(&request).unwrap().chars().count();
        let shown = Exposure::of(&settings, &Billing::default()).thousand_chars * 1000;
        assert!(shown >= largest, "{shown} < {largest}");
    }
}
