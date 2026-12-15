//! Owner-only settings page: every dashboard-managed runtime knob.
//!
//! The page reads `state.settings` for the current effective values and
//! `state.settings_store.defaults()` to show the compile-time fallbacks
//! beside each input. Saves go through `SettingsStore::apply`, which
//! validates, atomically persists, swaps the shared handle, and records an
//! audit entry. Per-row reset is client-side: it refills the input with the
//! default and the next save persists it.
//!
//! The form posts dotted settings paths (`cooldowns.ai`), parsed by the
//! knob table (`settings::overrides_from_form`); the page-render template
//! lives in `view`. This module keeps the router, the `save` handler, and
//! `restart`: a graceful stop of the whole bot, which Docker's
//! `restart: always` turns into a restart (outside Docker it only stops).
//!
//! The `twitch` lists `hidden_admins`, `viewer_allowlist` and
//! `emote_usage_deny_list` store user ids (ADR-0021) but the page shows and
//! takes logins: `view` names stored ids, `save` resolves each posted login
//! through Helix. An unknown login is a field error; a Helix failure fails
//! the save.

mod view;

use askama::Template;
use axum::Router;
use axum::extract::{Extension, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use eyre::WrapErr as _;
use serde::Deserialize;
use tower_cookies::Cookies;
use twitch_1337_core::settings::knob::Knobs;
use twitch_1337_core::settings::{
    self, Actor, FieldError, Settings, SettingsError, TwitchOverrides, TwitchRuntime,
};

use crate::auth::Role;
use crate::auth::csrf;
use crate::auth::session::Session;
use crate::error::WebError;
use crate::flash;
use crate::helix::HelixClient;
use crate::routes::render_with;
use crate::state::WebState;
use view::{ShowTpl, show};

pub fn owner_router() -> Router<WebState> {
    Router::new()
        .route("/settings", get(show).post(save))
        .route("/settings/restart", post(restart))
}

/// Seconds before the restarting page reloads `/settings`.
const RELOAD_SECS: u32 = 10;

#[derive(Deserialize)]
struct RestartForm {
    #[serde(rename = "_csrf")]
    csrf: String,
}

#[derive(Template)]
#[template(path = "settings/restarting.html")]
struct RestartingTpl {
    reload_secs: u32,
}

async fn restart(
    State(state): State<WebState>,
    Extension(session): Extension<Session>,
    axum::Form(form): axum::Form<RestartForm>,
) -> Result<Response, WebError> {
    if !csrf::verify(&form.csrf, &session.csrf_value) {
        return Err(WebError::CsrfMismatch);
    }
    tracing::info!(
        target: "twitch_1337_web",
        user_id = %session.user_id,
        action = "restart",
        "Restart requested from dashboard",
    );
    // Graceful shutdown still finishes this in-flight response.
    state.lifecycle.request_graceful_stop();
    let res = render_with(
        axum::http::StatusCode::OK,
        &RestartingTpl {
            reload_secs: RELOAD_SECS,
        },
    )?;
    Ok((
        [(
            axum::http::header::REFRESH,
            format!("{RELOAD_SECS}; url=/settings"),
        )],
        res,
    )
        .into_response())
}

async fn save(
    State(state): State<WebState>,
    Extension(session): Extension<Session>,
    cookies: Cookies,
    axum::Form(pairs): axum::Form<Vec<(String, String)>>,
) -> Result<Response, WebError> {
    let token = pairs
        .iter()
        .find(|(k, _)| k == "_csrf")
        .map(|(_, v)| v.as_str())
        .ok_or(WebError::CsrfMismatch)?;
    if !csrf::verify(token, &session.csrf_value) {
        return Err(WebError::CsrfMismatch);
    }

    let before = (*state.settings.load()).clone();
    let (patch, parse_errors) = settings::overrides_from_form(&pairs);
    if !parse_errors.is_empty() {
        tracing::debug!(
            target: "twitch_1337_web",
            user_id = %session.user_id,
            action = "settings_apply",
            result = "parse",
            error_count = parse_errors.len(),
        );
        let submitted = Settings::resolve_knobs(&before, &patch);
        return render_errors(&state, &session, submitted, parse_errors).await;
    }

    let mut id_patch = patch.clone();
    let unknown =
        resolve_user_ids(state.helix.as_ref(), &before.twitch, &mut id_patch.twitch).await?;
    if !unknown.is_empty() {
        tracing::debug!(
            target: "twitch_1337_web",
            user_id = %session.user_id,
            action = "settings_apply",
            result = "unknown_login",
            error_count = unknown.len(),
        );
        let submitted = Settings::resolve_knobs(&before, &patch);
        return render_errors(&state, &session, submitted, unknown).await;
    }

    let actor = Actor {
        user_id: session.user_id.clone(),
        user_login: session.user_login.clone(),
    };
    match state.settings_store.apply(id_patch, actor).await {
        Ok(after) => {
            let restart = settings::restart_required(&before, &after);
            tracing::info!(
                target: "twitch_1337_web",
                user_id = %session.user_id,
                action = "settings_apply",
                result = "ok",
                restart_required = restart.len(),
            );
            let flash_msg = if restart.is_empty() {
                "Settings saved.".to_string()
            } else {
                format!(
                    "Settings saved. Restart the bot to apply changes to {}",
                    restart.join(", ")
                )
            };
            flash::set(&cookies, &flash_msg);
            Ok(Redirect::to("/settings").into_response())
        }
        Err(SettingsError::Validation(errors)) => {
            tracing::debug!(
                target: "twitch_1337_web",
                user_id = %session.user_id,
                action = "settings_apply",
                result = "validation",
                error_count = errors.len(),
            );
            // Echo every submitted value so the user only fixes the invalid
            // field. Anything not submitted falls back to the *stored*
            // settings, never to compiled defaults: the page posts as one
            // form, so a card rendered at its default would be saved as an
            // explicit "set to default" next time.
            let submitted = Settings::resolve_knobs(&before, &patch);
            render_errors(&state, &session, submitted, errors).await
        }
        Err(e) => Err(WebError::Internal(eyre::eyre!("settings apply: {e}"))),
    }
}

/// Replace the logins posted for the `twitch` user-id lists with user ids.
/// An entry equal to an id already stored in that list is kept, so a pill
/// shown as a raw id (Helix could not name it) round-trips. Unknown logins
/// come back as `twitch.<list>[idx]` field errors.
async fn resolve_user_ids(
    helix: &dyn HelixClient,
    stored: &TwitchRuntime,
    patch: &mut TwitchOverrides,
) -> eyre::Result<Vec<FieldError>> {
    // The page shows stored ids as their current logins, so name them in one
    // batch first; only logins that are new to the lists cost a lookup each.
    let stored_ids: Vec<&str> = [
        &stored.hidden_admins,
        &stored.viewer_allowlist,
        &stored.emote_usage_deny_list,
    ]
    .into_iter()
    .flatten()
    .map(String::as_str)
    .collect();
    let known: std::collections::HashMap<String, String> = if stored_ids.is_empty() {
        std::collections::HashMap::new()
    } else {
        helix
            .fetch_users_by_ids(&stored_ids)
            .await
            .wrap_err("failed to name stored settings user ids")?
            .into_iter()
            .map(|user| (user.login, user.id))
            .collect()
    };
    let mut errors = Vec::new();
    for (name, posted, stored) in [
        (
            "hidden_admins",
            &mut patch.hidden_admins,
            &stored.hidden_admins,
        ),
        (
            "viewer_allowlist",
            &mut patch.viewer_allowlist,
            &stored.viewer_allowlist,
        ),
        (
            "emote_usage_deny_list",
            &mut patch.emote_usage_deny_list,
            &stored.emote_usage_deny_list,
        ),
    ] {
        for (idx, entry) in posted.iter_mut().flatten().enumerate() {
            if stored.contains(entry) {
                continue;
            }
            if let Some(id) = known.get(&entry.to_ascii_lowercase()) {
                entry.clone_from(id);
                continue;
            }
            match helix
                .fetch_user_by_login(entry)
                .await
                .wrap_err("failed to resolve a settings login to a user id")?
            {
                Some(user) => *entry = user.id,
                None => errors.push(FieldError {
                    field: format!("twitch.{name}[{idx}]"),
                    message: "check the spelling of this Twitch login".into(),
                }),
            }
        }
        if let Some(entries) = posted {
            let mut seen = std::collections::HashSet::new();
            entries.retain(|id| seen.insert(id.clone()));
        }
    }
    Ok(errors)
}

async fn render_errors(
    state: &WebState,
    session: &Session,
    mut current: Settings,
    errors: Vec<FieldError>,
) -> Result<Response, WebError> {
    view::show_logins(state.helix.as_ref(), &mut current.twitch).await;
    let defaults = state.settings_store.defaults().clone();
    let recap_parked = view::recap_parked(state).await;
    render_with(
        axum::http::StatusCode::BAD_REQUEST,
        &ShowTpl {
            csrf: csrf::encode(&session.csrf_value),
            flash: None,
            user_login: session.user_login.clone(),
            user_avatar_url: session.avatar_url.clone(),
            current_page: crate::nav::SETTINGS,
            is_mod: session.is_mod(),
            is_broadcaster: session.is_broadcaster,
            is_owner: matches!(session.role, Role::Owner),
            current,
            defaults,
            errors,
            recap_parked,
        },
    )
}
