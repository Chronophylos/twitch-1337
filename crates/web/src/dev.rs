//! Dev-only login bypass for local testing.
//!
//! Compiled in only when the `dev-login` Cargo feature is enabled
//! (`cargo run --features dev-login`, or `just dev`). When present,
//! `/_dev/login` mints a signed session for [`DEV_USER_ID`] and redirects
//! to `/pings`, skipping the OAuth round-trip. The bin populates
//! `state.owner` with [`DEV_USER_ID`] at construction time so the
//! owner role-recheck gate admits the session.
//!
//! Also exposes [`StubHelix`] — a zero-network HelixClient impl used by
//! the `web-dev` bin so the dashboard can run from a worktree against
//! shared dev-data without colliding with a real Twitch connection, and
//! [`fill_commands_page`], which gives that bin a `/commands` page.
//!
//! Never compile into a production binary — anyone who can reach the
//! bind addr can mint a moderator session without OAuth.

use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::extract::{Query, State};
use axum::response::Redirect;
use axum::routing::get;
use serde::Deserialize;
use tower_cookies::Cookies;
use twitch_1337_core::ai::viewer_tools::AuroraToolAvailability;
use twitch_1337_core::commands::{CommandCatalog, CommandInfo, CommandKind, Permission};

use crate::auth::routes::issue_session_cookies;
use crate::helix::{HelixClient, HelixUser};
use crate::state::WebState;

pub const DEV_USER_ID: &str = "1337";
pub const DEV_USER_LOGIN: &str = "devmod";

/// Deterministic session id used by `/_dev/login` and the web-dev
/// pre-seed. Fixed so the signed browser cookie survives a server
/// restart without a fresh login round-trip. 64 hex chars.
pub const DEV_SID: &str = "de7de7de7de7de7de7de7de7de7de7de7de7de7de7de7de7de7de7de7de7de7d";
/// Deterministic csrf paired with [`DEV_SID`].
pub const DEV_CSRF: [u8; 32] = [0x42; 32];

/// Identity that both `/_dev/login` and the web-dev pre-seed install.
pub fn dev_new_session() -> crate::auth::session::NewSession {
    crate::auth::session::NewSession {
        user_id: DEV_USER_ID.to_owned(),
        user_login: DEV_USER_LOGIN.to_owned(),
        role: crate::auth::role::Role::Owner,
        avatar_url: None,
        is_broadcaster: false,
        refresh_token: None,
    }
}

pub fn router(state: WebState) -> Router {
    Router::new()
        .route("/_dev/login", get(login))
        .with_state(state)
}

#[derive(Deserialize)]
pub struct DevLoginQuery {
    /// Same-origin path to land on after the session is minted. Anything
    /// not starting with `/` (or starting with `//`) falls back to
    /// `/pings` so the route can't be coerced into open-redirecting.
    next: Option<String>,
}

async fn login(
    State(state): State<WebState>,
    cookies: Cookies,
    Query(q): Query<DevLoginQuery>,
) -> Redirect {
    state
        .sessions
        .insert_with_id(DEV_SID, DEV_CSRF, dev_new_session());
    issue_session_cookies(
        &cookies,
        &state.signed_key,
        DEV_SID.to_owned(),
        &DEV_CSRF,
        false,
    );
    let target = q
        .next
        .as_deref()
        .filter(|p| p.starts_with('/') && !p.starts_with("//"))
        .unwrap_or("/pings");
    Redirect::to(target)
}

/// Zero-network [`HelixClient`] for the `web-dev` bin. User lookups echo
/// the input so `/auth/callback` would round-trip if accidentally exercised.
#[derive(Default)]
pub struct StubHelix;

#[async_trait]
impl HelixClient for StubHelix {
    async fn fetch_user_by_id(&self, id: &str) -> eyre::Result<Option<HelixUser>> {
        Ok(Some(HelixUser {
            id: id.to_owned(),
            login: format!("user{id}"),
            display_name: format!("user{id}"),
            profile_image_url: None,
        }))
    }
    async fn fetch_user_by_login(&self, login: &str) -> eyre::Result<Option<HelixUser>> {
        Ok(Some(HelixUser {
            id: "0".to_owned(),
            login: login.to_owned(),
            display_name: login.to_owned(),
            profile_image_url: None,
        }))
    }
}

/// Fills everything `/commands` renders, since `web-dev` runs no bot: the
/// [`DevCommandCatalog`] fixture, every Aurora tool, and the Rat section
/// (`council.rat.enabled`, in memory only, so dev-data keeps its value until
/// a `/settings` save).
pub fn fill_commands_page(state: &WebState) {
    state.command_catalog.set(Arc::new(DevCommandCatalog)).ok();
    state.aurora_tools.initialize(AuroraToolAvailability::all());
    let mut settings = (*state.settings.load()).clone();
    settings.council.rat.enabled = true;
    state.settings.store(Arc::new(settings));
}

/// Made-up commands for `/commands` layout work, not the real registry
/// (that needs the bot's `Services`). Covers what the page must lay out:
/// several aliases, the Mod badge, a long usage, a long description, pings.
pub struct DevCommandCatalog;

impl CommandCatalog for DevCommandCatalog {
    fn catalog(&self) -> Vec<CommandInfo> {
        let info = |name: &str,
                    aliases: &[&str],
                    kind: CommandKind,
                    permission: Permission,
                    usage: &str,
                    description: &str| CommandInfo {
            name: name.to_owned(),
            aliases: aliases.iter().map(|&a| a.to_owned()).collect(),
            kind,
            permission,
            description: description.to_owned(),
            usage: usage.to_owned(),
        };
        use CommandKind::{Command, Ping};
        use Permission::{Everyone, Moderator};
        vec![
            info(
                "!ai",
                &["@aurora"],
                Command,
                Everyone,
                "!ai <anweisung>",
                "Aurora antwortet im Chat",
            ),
            info(
                "!help",
                &["!hilfe", "!befehle", "!commands", "!h"],
                Command,
                Everyone,
                "!help [befehl]",
                "Zeigt die Beschreibung und Nutzung eines Befehls oder verlinkt diese Seite",
            ),
            info(
                "!flight",
                &["!flug"],
                Command,
                Everyone,
                "!flight <abflug-icao> <ziel-icao> [flugzeugtyp] [reiseflughöhe] [alternate-icao]",
                "Plant einen Flug",
            ),
            info(
                "!feedback",
                &[],
                Command,
                Everyone,
                "!feedback <text>",
                "Schickt Feedback an die Mods. Lange Nachrichten werden gekürzt, Links bleiben erhalten, und die Mods sehen den Absender im Dashboard unter Feedback.",
            ),
            info(
                "!suspend",
                &[],
                Command,
                Moderator,
                "!suspend <command> [dauer]",
                "Command zeitweise stummschalten",
            ),
            info(
                "!unsuspend",
                &[],
                Command,
                Moderator,
                "!unsuspend <command>",
                "Stummschaltung eines Commands aufheben",
            ),
            info(
                "!kaffee",
                &[],
                Ping,
                Everyone,
                "!kaffee",
                "Pingt alle Mitglieder von kaffee",
            ),
            info(
                "!raid",
                &["!raiders"],
                Ping,
                Everyone,
                "!raid",
                "Pingt alle Mitglieder von raid",
            ),
        ]
    }
}
